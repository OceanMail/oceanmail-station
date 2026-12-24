// SPDX-License-Identifier: AGPL-3.0-only
//! Durable responder-side item store, keyed by content fingerprint.
//!
//! Same on-disk layout as the Python prototype's `Store` (`lab/s0-sim/ocp.py`):
//! a complete, verified item is `<fp hex>`; a partial item is
//! `<fp hex>.part` and survives a broken session, to be resumed from its
//! stored length next time (spec §4). Every write is fsynced before the
//! session moves on, and a completed item is renamed into place and the
//! directory fsynced before custody is reported. Verified Rust receipts also
//! have a `<fp hex>.meta` sidecar containing the accepted band and sealing flag.
//!
//! Metadata is written to a `.<uuid>.meta.tmp` file and hard-linked into
//! place. A process that dies between the two leaves that temp file behind;
//! [`ItemStore::open`] removes such orphans once they are old (station #249).
//!
//! Blocking `std::fs` calls are used on purpose: at HF data rates one fsync
//! per 8 KiB chunk is negligible, and it keeps the durability order obvious.

use super::wire::{fingerprint, CustodyStatus, Fingerprint, OfferEntry};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

/// How old a `.<uuid>.meta.tmp` must be before [`ItemStore::open`] treats it
/// as an orphan (station #249). A live one exists only between its write and
/// its hard link, milliseconds, but several station commands can open the
/// same inbox at once, so a sweep must never take a temp file another process
/// is still using. Anything this old was left by a process that died.
pub const ORPHAN_TMP_AGE: Duration = Duration::from_secs(10 * 60);

/// Whether `name` is a metadata temp file: `.<uuid>.meta.tmp`.
fn is_meta_tmp(name: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|n| n.strip_suffix(".meta.tmp"))
        .is_some_and(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
}

/// Remove metadata temp files in `dir` at least [`ORPHAN_TMP_AGE`] old
/// (station #249). Best effort throughout: a directory that cannot be
/// listed, or a file that cannot be read or removed, is left for the next
/// open. The sweep never fails [`ItemStore::open`], so a store opens exactly
/// where it did before the sweep existed (Anders's #456 review, N1).
fn sweep_orphan_tmp(dir: &Path) {
    let now = SystemTime::now();
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else { continue };
        if !entry.file_name().to_str().is_some_and(is_meta_tmp) {
            continue;
        }
        let old = entry
            .metadata()
            .ok()
            .filter(|m| m.is_file())
            .and_then(|m| m.modified().ok())
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age >= ORPHAN_TMP_AGE);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Make a rename or a new entry in `dir` durable (station #294).
///
/// Unix: fsync the directory itself, so the entry survives a crash.
/// Windows: a no-op. `File::open` cannot open a directory there ("Access is
/// denied", os error 5), so there is no directory handle to flush. NTFS
/// journals metadata, which keeps a rename consistent after a crash but does
/// not make it durable when the call returns; `MoveFileExW` with
/// `MOVEFILE_WRITE_THROUGH` would, if Windows custody ever carries real mail.
/// Item bytes are still fsynced on every platform before custody is reported.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// One complete item read back by [`ItemStore::complete_items`]: its bytes
/// verified against its fingerprint, with the metadata recorded when custody
/// was given.
#[derive(Debug, PartialEq, Eq)]
pub struct StoredItem {
    /// Content fingerprint; the file name, and checked against `data`.
    pub fp: Fingerprint,
    /// The whole item, exactly as received.
    pub data: Vec<u8>,
    /// Band accepted with the item (0 to 3), from its `.meta` sidecar.
    pub band: u8,
    /// Whether the item was offered sealed, from its `.meta` sidecar.
    pub sealed: bool,
}

/// Verified items and paths that failed payload or metadata verification.
pub type CompleteItems = (Vec<StoredItem>, Vec<PathBuf>);

/// One durable item store directory (the layout is in the module docs).
/// Several handles, also from other processes, may use the same directory:
/// every step is a whole-file rename, a create-new or a hard link, so none
/// of them leaves a half-written complete item.
pub struct ItemStore {
    dir: PathBuf,
    /// Test builds only: `false` skips the fsync after each partial write
    /// (see [`ItemStore::open_unsynced`]). Always fsynced otherwise.
    #[cfg(test)]
    sync_writes: bool,
}

/// Names one durability step for the crash-point test (station #198). In a
/// test child process whose `OCP_STORE_CRASH_AT` is `<step>` or
/// `<step>@<n>`, the process aborts at the first (or `n`th) time it reaches
/// that step, as a kill would. This compiles to nothing outside tests.
#[inline]
fn crash_point(_step: &str) {
    #[cfg(test)]
    tests::maybe_crash(_step);
}

/// Station #251: marks the point where an item is durable and the store
/// is about to answer [`CustodyStatus::Stored`] (bytes and metadata synced,
/// renamed into place, directory synced). Test builds log it with a
/// process-wide sequence number, so a test can check that every CUSTODY
/// Stored left the session after it; this compiles to nothing outside tests.
#[inline]
fn durable(_dir: &Path, _fp: &Fingerprint) {
    #[cfg(test)]
    durability::record(_dir, _fp);
}

/// Test-only log of [`durable`] points (station #251).
#[cfg(test)]
pub(crate) mod durability {
    use super::{Fingerprint, Path, PathBuf};
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    };

    static CLOCK: AtomicU64 = AtomicU64::new(0);
    static LOG: Mutex<Vec<(PathBuf, Fingerprint, u64)>> = Mutex::new(Vec::new());

    /// The next number in one sequence shared by every test in the process.
    pub(crate) fn tick() -> u64 {
        CLOCK.fetch_add(1, Ordering::SeqCst)
    }

    pub(super) fn record(dir: &Path, fp: &Fingerprint) {
        let mut log = LOG.lock().unwrap_or_else(|p| p.into_inner());
        log.push((dir.to_path_buf(), *fp, tick()));
    }

    /// When the store in `dir` made `fp` durable, in order.
    pub(crate) fn times(dir: &Path, fp: &Fingerprint) -> Vec<u64> {
        let log = LOG.lock().unwrap_or_else(|p| p.into_inner());
        log.iter()
            .filter(|(d, f, _)| d == dir && f == fp)
            .map(|(_, _, t)| *t)
            .collect()
    }
}

fn hex(fp: &Fingerprint) -> String {
    fp.iter().map(|b| format!("{b:02x}")).collect()
}

impl ItemStore {
    /// Open (creating if needed) the store in `dir`, and remove orphan
    /// metadata temp files older than [`ORPHAN_TMP_AGE`].
    pub fn open(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        sweep_orphan_tmp(&dir);
        Ok(Self {
            dir,
            #[cfg(test)]
            sync_writes: true,
        })
    }

    /// Test builds only (station #388): a store whose [`Self::write`] skips
    /// its per-write fsync, for session tests that check framing over many
    /// tiny reads, not durability. A byte-at-a-time session writes tens of
    /// thousands of pieces, and each fsync costs milliseconds on Windows.
    /// Verification, renames and directory syncs are unchanged, and the
    /// durability tests use [`Self::open`].
    #[cfg(test)]
    pub(crate) fn open_unsynced(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let mut s = Self::open(dir)?;
        s.sync_writes = false;
        Ok(s)
    }

    #[cfg(test)]
    fn sync_writes(&self) -> bool {
        self.sync_writes
    }

    #[cfg(not(test))]
    fn sync_writes(&self) -> bool {
        true
    }

    /// The store's directory, as passed to [`ItemStore::open`].
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Where the complete item `fp` is, or would be: `<dir>/<fp hex>`. The
    /// path alone says nothing about custody; see [`Self::is_complete`].
    pub fn complete_path(&self, fp: &Fingerprint) -> PathBuf {
        self.dir.join(hex(fp))
    }

    /// Where the partial item `fp` is, while it is being received:
    /// `<dir>/<fp hex>.part`.
    pub fn part_path(&self, fp: &Fingerprint) -> PathBuf {
        self.dir.join(format!("{}.part", hex(fp)))
    }

    fn metadata_path(&self, fp: &Fingerprint) -> PathBuf {
        self.dir.join(format!("{}.meta", hex(fp)))
    }

    fn metadata(&self, fp: &Fingerprint) -> io::Result<[u8; 2]> {
        let mut bytes = Vec::new();
        File::open(self.metadata_path(fp))?
            .take(3)
            .read_to_end(&mut bytes)?;
        match bytes.as_slice() {
            &[band @ 0..=3, sealed @ 0..=1] => Ok([band, sealed]),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid item metadata",
            )),
        }
    }

    /// Publish a complete metadata record without replacing any prior
    /// classification. The directory is synced before custody is reported.
    fn record_metadata(&self, e: &OfferEntry) -> io::Result<bool> {
        let expected = [e.band, u8::from(e.sealed())];
        match self.metadata(&e.fp) {
            Ok(metadata) => return Ok(metadata == expected),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let tmp = self.dir.join(format!(".{}.meta.tmp", uuid::Uuid::new_v4()));
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        let publish = (|| -> io::Result<()> {
            file.write_all(&expected)?;
            file.sync_all()?;
            crash_point("meta-synced");
            fs::hard_link(&tmp, self.metadata_path(&e.fp))?;
            crash_point("meta-linked");
            Ok(())
        })();
        let _ = fs::remove_file(tmp);
        match publish {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                Ok(self.metadata(&e.fp)? == expected)
            }
            Err(err) => Err(err),
        }
    }

    /// Validate custody against the offer. Payloads from an older store
    /// acquire metadata only when reoffered with matching bytes and size.
    pub(crate) fn confirm_offered(&self, e: &OfferEntry) -> io::Result<CustodyStatus> {
        if fs::metadata(self.complete_path(&e.fp))?.len() != e.size {
            return Ok(CustodyStatus::Mismatch);
        }
        match self.metadata(&e.fp) {
            Ok(metadata) if metadata != [e.band, u8::from(e.sealed())] => {
                return Ok(CustodyStatus::Refused)
            }
            Ok(_) => {
                sync_dir(&self.dir)?;
                durable(&self.dir, &e.fp);
                return Ok(CustodyStatus::Stored);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        if fingerprint(&self.read_complete(&e.fp)?) != e.fp {
            return Ok(CustodyStatus::Mismatch);
        }
        if !self.record_metadata(e)? {
            return Ok(CustodyStatus::Refused);
        }
        sync_dir(&self.dir)?;
        durable(&self.dir, &e.fp);
        Ok(CustodyStatus::Stored)
    }

    /// [`confirm_offered`](Self::confirm_offered) without writing: the
    /// status it would give, or `None` when it would first have to record the
    /// item's metadata (a held item that has none). For a 0.3 responder
    /// before the OFFER is authenticated (ADR-026 §2). Before answering
    /// Stored it syncs the directory, as `confirm_offered` does: the item may
    /// have been renamed in a session that crashed before its directory sync.
    /// The sync writes nothing the peer chose.
    pub(crate) fn peek_offered(&self, e: &OfferEntry) -> io::Result<Option<CustodyStatus>> {
        if fs::metadata(self.complete_path(&e.fp))?.len() != e.size {
            return Ok(Some(CustodyStatus::Mismatch));
        }
        match self.metadata(&e.fp) {
            Ok(metadata) if metadata != [e.band, u8::from(e.sealed())] => {
                Ok(Some(CustodyStatus::Refused))
            }
            Ok(_) => {
                sync_dir(&self.dir)?;
                durable(&self.dir, &e.fp);
                Ok(Some(CustodyStatus::Stored))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    #[cfg(test)]
    pub(crate) fn finish_offered(&self, e: &OfferEntry) -> io::Result<CustodyStatus> {
        self.finish_item(&e.fp, e.size, Some(e), None)
    }

    /// As [`finish_offered`](Self::finish_offered), and once the bytes are
    /// verified `check` reads them before anything is published: `false`
    /// discards the bytes and gives [`CustodyStatus::Refused`], so no copy,
    /// metadata or custody is kept (station #270). `None` is `finish_offered`.
    pub(crate) fn finish_offered_checked(
        &self,
        e: &OfferEntry,
        check: Option<crate::session::Check<'_>>,
    ) -> io::Result<CustodyStatus> {
        self.finish_item(&e.fp, e.size, Some(e), check)
    }

    /// A verified copy is held: `<fp hex>` exists. Only [`Self::finish`] (or
    /// the session's offered variant) puts it there, after checking the
    /// bytes against `fp` and fsyncing them. On Unix the rename is durable
    /// once the directory is fsynced, which happens before custody `Stored`
    /// is reported. So `true` right after a crash may name an item whose
    /// custody was never reported; a later OFFER of it gets `Stored` again
    /// after the directory sync, without the bytes being re-sent.
    pub fn is_complete(&self, fp: &Fingerprint) -> bool {
        self.complete_path(fp).is_file()
    }

    /// Bytes of a partial item held durably (0 when none): the resume offset
    /// for its next ITEM. Each [`Self::write`] is fsynced before it returns,
    /// so this length survives a crash. It is not custody.
    pub fn have(&self, fp: &Fingerprint) -> u64 {
        fs::metadata(self.part_path(fp))
            .map(|m| m.len())
            .unwrap_or(0)
    }

    /// Write `data` at `offset` of the partial item and fsync. `offset` must
    /// not leave a gap; anything past the written end is cut, as in the
    /// prototype, so a stale tail never survives a resume.
    pub fn write(&self, fp: &Fingerprint, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.part_path(fp))?;
        let len = f.metadata()?.len();
        if offset > len {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "gap in item"));
        }
        f.seek(SeekFrom::Start(offset))?;
        f.write_all(data)?;
        f.set_len(offset + data.len() as u64)?;
        crash_point("written");
        if self.sync_writes() {
            f.sync_all()?;
        }
        crash_point("synced");
        Ok(())
    }

    /// Verify a partial item of `size` bytes against `fp`. On success it is
    /// renamed into place and the directory fsynced, and only then is
    /// [`CustodyStatus::Stored`] returned. On mismatch the bytes are
    /// discarded.
    pub fn finish(&self, fp: &Fingerprint, size: u64) -> io::Result<CustodyStatus> {
        self.finish_item(fp, size, None, None)
    }

    fn finish_item(
        &self,
        fp: &Fingerprint,
        size: u64,
        offer: Option<&OfferEntry>,
        check: Option<crate::session::Check<'_>>,
    ) -> io::Result<CustodyStatus> {
        let part = self.part_path(fp);
        let mut data = Vec::new();
        match File::open(&part) {
            Ok(mut f) => {
                f.read_to_end(&mut data)?;
            }
            // A zero-length item never gets an ITEM message, so it may have
            // no partial file at all.
            Err(e) if e.kind() == io::ErrorKind::NotFound && size == 0 => {}
            Err(e) => return Err(e),
        }
        if data.len() as u64 != size || fingerprint(&data) != *fp {
            let _ = fs::remove_file(&part);
            return Ok(CustodyStatus::Mismatch);
        }
        crash_point("verified");
        if let (Some(e), Some(check)) = (offer, check) {
            if !check(e, &data) {
                let _ = fs::remove_file(&part);
                return Ok(CustodyStatus::Refused);
            }
        }
        if size == 0 {
            File::create(&part)?.sync_all()?;
        }
        if let Some(e) = offer {
            if !self.record_metadata(e)? {
                return Ok(CustodyStatus::Refused);
            }
        }
        fs::rename(&part, self.complete_path(fp))?;
        crash_point("renamed");
        sync_dir(&self.dir)?;
        crash_point("dir-synced");
        durable(&self.dir, fp);
        Ok(CustodyStatus::Stored)
    }

    /// Read a complete item (for a relay that forwards it as caller).
    pub fn read_complete(&self, fp: &Fingerprint) -> io::Result<Vec<u8>> {
        fs::read(self.complete_path(fp))
    }

    /// Fingerprints of the complete items, sorted, without reading them
    /// (callers that track their own progress read only what they need).
    pub fn complete_fingerprints(&self) -> io::Result<Vec<Fingerprint>> {
        let mut v = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let Some(fp) = entry.file_name().to_str().and_then(parse_hex_fp) else {
                continue;
            };
            if entry.file_type()?.is_file() {
                v.push(fp);
            }
        }
        v.sort();
        Ok(v)
    }

    /// Every complete item this store holds custody of, sorted by
    /// fingerprint, each re-verified against its name. A relay offers these
    /// to its next hop (spec §5: the item and its fingerprint are unchanged
    /// end to end). Partial items and files that fail verification are
    /// skipped. Files with missing or invalid metadata are also skipped.
    /// The second list contains paths that could not be verified.
    pub fn complete_items(&self) -> io::Result<CompleteItems> {
        let mut ok = Vec::new();
        let mut bad = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(fp) = parse_hex_fp(&name) else {
                continue;
            };
            if !entry.file_type()?.is_file() {
                continue;
            }
            let data = fs::read(entry.path())?;
            if fingerprint(&data) != fp {
                bad.push(entry.path());
                continue;
            }
            match self.metadata(&fp) {
                Ok([band, sealed]) => ok.push(StoredItem {
                    fp,
                    data,
                    band,
                    sealed: sealed != 0,
                }),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::NotFound
                    ) =>
                {
                    bad.push(entry.path());
                }
                Err(e) => return Err(e),
            }
        }
        ok.sort_by_key(|x| x.fp);
        Ok((ok, bad))
    }
}

pub(crate) fn parse_hex_fp(name: &str) -> Option<Fingerprint> {
    if name.len() != 32 || !name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut fp = [0u8; 16];
    for (i, out) in fp.iter_mut().enumerate() {
        *out = u8::from_str_radix(&name[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(fp)
}

#[cfg(test)]
pub(crate) fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ocp-test-{tag}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&d).unwrap();
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const CRASH_AT: &str = "OCP_STORE_CRASH_AT";
    const CRASH_DIR: &str = "OCP_STORE_CRASH_DIR";
    #[cfg(unix)]
    const CHILD: &str = "store::tests::crash_point_child";
    /// Printed by the child only after the store returned `Stored`, the one
    /// result a responder turns into CUSTODY 0. Every crash point is inside
    /// `finish_offered`, so checking for it cannot fail by construction; the
    /// evidence is the restart checks.
    const CUSTODY_MARK: &str = "OCP-STORE-CUSTODY-STORED";
    const ITEM: &[u8] = b"crash-point item, written in two chunks";

    static HITS: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn maybe_crash(step: &str) {
        let Ok(want) = std::env::var(CRASH_AT) else {
            return;
        };
        let want_full = want.clone();
        let (name, nth) = match want.split_once('@') {
            Some((name, n)) => (name.to_owned(), n.parse().unwrap()),
            None => (want, 1),
        };
        if name == step && HITS.fetch_add(1, Ordering::SeqCst) + 1 == nth {
            // Ties the signal to the step, and makes a stray exported
            // OCP_STORE_CRASH_AT easy to spot.
            eprintln!("crash-point:{want_full}");
            std::process::abort();
        }
    }

    fn crash_offer() -> OfferEntry {
        OfferEntry {
            fp: fingerprint(ITEM),
            size: ITEM.len() as u64,
            band: 2,
            flags: super::super::wire::FLAG_SEALED,
        }
    }

    /// The store directory's names, sorted.
    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Set `path`'s modification time to `age` ago.
    fn backdate(path: &Path, age: Duration) {
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }

    /// The responder side of one item, as `session` drives the store: two
    /// ITEM chunks, then verification and custody. Run only as a child of
    /// `crash_points_never_leave_custody_for_an_incomplete_item`.
    #[test]
    #[ignore = "child process of the crash-point test"]
    fn crash_point_child() {
        let Ok(dir) = std::env::var(CRASH_DIR) else {
            return;
        };
        let store = ItemStore::open(dir).unwrap();
        let e = crash_offer();
        let half = ITEM.len() / 2;
        store.write(&e.fp, 0, &ITEM[..half]).unwrap();
        store.write(&e.fp, half as u64, &ITEM[half..]).unwrap();
        if store.finish_offered(&e).unwrap() == CustodyStatus::Stored {
            println!("{CUSTODY_MARK}");
        }
    }

    /// Station #198 (pre-RF gate G-1, row OCP-1). Kill the responder at
    /// every store step and check that custody is never reported for an
    /// incomplete item and that a restart resumes cleanly. A process abort
    /// loses no data the kernel already holds, so this proves the ordering
    /// of the store's steps, not power-loss durability. Evidence: STATIC / UNIT.
    #[cfg(unix)]
    #[test]
    fn crash_points_never_leave_custody_for_an_incomplete_item() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::Command;

        let half = (ITEM.len() / 2) as u64;
        let full = ITEM.len() as u64;
        // (crash point, whether the item is complete under its final name
        // when the process dies there, the partial bytes held if not, and
        // whether a metadata temp file is left behind)
        let points = [
            ("written", false, half, false),
            ("synced", false, half, false),
            ("written@2", false, full, false),
            ("synced@2", false, full, false),
            ("verified", false, full, false),
            ("meta-synced", false, full, true),
            ("meta-linked", false, full, true),
            ("renamed", true, 0, false),
            ("dir-synced", true, 0, false),
        ];
        let e = crash_offer();
        let final_listing = vec![hex(&e.fp), format!("{}.meta", hex(&e.fp))];
        for (point, complete, held, orphan) in points {
            let dir = temp_dir("crash");
            let out = Command::new(std::env::current_exe().unwrap())
                .args([CHILD, "--exact", "--ignored", "--nocapture"])
                .args(["--test-threads", "1"])
                .env(CRASH_AT, point)
                .env(CRASH_DIR, &dir)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert_eq!(
                out.status.signal(),
                Some(6),
                "{point}: the child must die at the crash point: {:?}",
                out.status
            );
            assert!(
                String::from_utf8_lossy(&out.stderr).contains(&format!("crash-point:{point}\n")),
                "{point}: the child died somewhere else"
            );
            assert!(
                !stdout.contains(CUSTODY_MARK),
                "{point}: custody reported before the crash"
            );

            // Station #249: a death between writing the metadata temp file
            // and removing it leaves an orphan. Age it past ORPHAN_TMP_AGE,
            // as a restart some time later would find it.
            let tmps: Vec<String> = listing(&dir)
                .into_iter()
                .filter(|n| is_meta_tmp(n))
                .collect();
            assert_eq!(!tmps.is_empty(), orphan, "{point}: {tmps:?}");
            for t in &tmps {
                backdate(&dir.join(t), ORPHAN_TMP_AGE + Duration::from_secs(1));
            }

            // Restart: a fresh store over the same directory.
            let store = ItemStore::open(&dir).unwrap();
            assert!(
                listing(&dir).iter().all(|n| !is_meta_tmp(n)),
                "{point}: orphan temp file survived open: {:?}",
                listing(&dir)
            );
            assert_eq!(store.is_complete(&e.fp), complete, "{point}");
            if complete {
                // Anything under the final name is the whole, verified item.
                assert_eq!(store.read_complete(&e.fp).unwrap(), ITEM, "{point}");
            } else {
                // A partial item is a clean prefix to resume from, holding
                // exactly what was written before the crash.
                assert_eq!(store.have(&e.fp), held, "{point}");
                let part = fs::read(store.part_path(&e.fp)).unwrap();
                assert_eq!(part, &ITEM[..held as usize], "{point}");
            }

            // Resume as `session` does: confirm a complete item, finish a
            // full partial one, or write the rest and finish.
            let status = if store.is_complete(&e.fp) {
                store.confirm_offered(&e).unwrap()
            } else {
                let have = store.have(&e.fp);
                if have < e.size {
                    store.write(&e.fp, have, &ITEM[have as usize..]).unwrap();
                }
                store.finish_offered(&e).unwrap()
            };
            assert_eq!(status, CustodyStatus::Stored, "{point}");
            let (items, bad) = store.complete_items().unwrap();
            assert!(bad.is_empty(), "{point}: {bad:?}");
            assert_eq!(
                items,
                vec![StoredItem {
                    fp: e.fp,
                    data: ITEM.to_vec(),
                    band: 2,
                    sealed: true,
                }],
                "{point}"
            );
            assert_eq!(store.have(&e.fp), 0, "{point}: partial left behind");
            // Exactly the item and its metadata: no partial, no temp file.
            assert_eq!(listing(&dir), final_listing, "{point}");
            fs::remove_dir_all(dir).unwrap();
        }

        // Control: with no crash point the child reports custody.
        let dir = temp_dir("crash-none");
        let out = Command::new(std::env::current_exe().unwrap())
            .args([CHILD, "--exact", "--ignored", "--nocapture"])
            .env(CRASH_DIR, &dir)
            .env_remove(CRASH_AT)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains(CUSTODY_MARK));
        let store = ItemStore::open(&dir).unwrap();
        let (items, bad) = store.complete_items().unwrap();
        assert!(bad.is_empty(), "{bad:?}");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].data, ITEM);
        assert_eq!(listing(&dir), final_listing);
        fs::remove_dir_all(dir).unwrap();
    }

    /// Station #249: `open` removes orphan metadata temp files once they are
    /// `ORPHAN_TMP_AGE` old, and leaves a fresh one (another process may be
    /// about to link it) and every other name alone.
    #[test]
    fn open_sweeps_only_old_metadata_temp_files() {
        let dir = temp_dir("sweep");
        let old = format!(".{}.meta.tmp", uuid::Uuid::new_v4());
        let fresh = format!(".{}.meta.tmp", uuid::Uuid::new_v4());
        let others = [
            "0011.meta".to_owned(),
            "x.meta.tmp".to_owned(),
            ".not-a-uuid-at-all-not-a-uuid-at-all.meta.tmp".to_owned(),
            format!("{}.meta.tmp", uuid::Uuid::new_v4()),
            format!(".{}.part", uuid::Uuid::new_v4()),
        ];
        for name in [&old, &fresh].into_iter().chain(&others) {
            fs::write(dir.join(name), b"\x02\x01").unwrap();
            backdate(&dir.join(name), ORPHAN_TMP_AGE + Duration::from_secs(60));
        }
        backdate(&dir.join(&fresh), ORPHAN_TMP_AGE - Duration::from_secs(60));
        // An old temp *directory* is not a file and is left alone too.
        let subdir = format!(".{}.meta.tmp", uuid::Uuid::new_v4());
        fs::create_dir(dir.join(&subdir)).unwrap();

        ItemStore::open(&dir).unwrap();
        let mut want: Vec<String> = others.to_vec();
        want.push(fresh.clone());
        want.push(subdir);
        want.sort();
        assert_eq!(listing(&dir), want);
        assert!(is_meta_tmp(&old) && is_meta_tmp(&fresh));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn write_resume_finish() {
        let dir = temp_dir("store");
        let s = ItemStore::open(&dir).unwrap();
        let data = b"0123456789";
        let fp = fingerprint(data);
        assert_eq!(s.have(&fp), 0);
        s.write(&fp, 0, &data[..4]).unwrap();
        assert_eq!(s.have(&fp), 4);
        assert!(s.write(&fp, 6, &data[6..]).is_err(), "gap must be refused");
        s.write(&fp, 4, &data[4..]).unwrap();
        assert!(!s.is_complete(&fp));
        assert_eq!(s.finish(&fp, 10).unwrap(), CustodyStatus::Stored);
        assert!(s.is_complete(&fp));
        assert_eq!(s.read_complete(&fp).unwrap(), data);
        // layout matches the Python prototype
        assert!(dir.join("84d89877f0d4041efb6bf91a16f0248f").is_file());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mismatch_discards() {
        let dir = temp_dir("store-mm");
        let s = ItemStore::open(&dir).unwrap();
        let fp = fingerprint(b"abc");
        s.write(&fp, 0, b"abd").unwrap();
        assert_eq!(s.finish(&fp, 3).unwrap(), CustodyStatus::Mismatch);
        assert_eq!(s.have(&fp), 0);
        assert!(!s.is_complete(&fp));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn complete_items_for_forwarding() {
        let dir = temp_dir("store-fwd");
        let s = ItemStore::open(&dir).unwrap();
        let a = b"first item";
        let b = b"second";
        for d in [&a[..], &b[..]] {
            let fp = fingerprint(d);
            s.write(&fp, 0, d).unwrap();
            assert_eq!(
                s.finish_offered(&OfferEntry {
                    fp,
                    size: d.len() as u64,
                    band: 2,
                    flags: super::super::wire::FLAG_SEALED
                })
                .unwrap(),
                CustodyStatus::Stored
            );
        }
        // a partial and a tampered file are not offered onward
        s.write(&fingerprint(b"partial"), 0, b"par").unwrap();
        fs::write(dir.join(hex(&fingerprint(b"x"))), b"y").unwrap();
        fs::write(dir.join("custody-given.jsonl"), b"{}").unwrap();
        let (ok, bad) = s.complete_items().unwrap();
        let mut want: Vec<_> = [&a[..], &b[..]]
            .into_iter()
            .map(|d| StoredItem {
                fp: fingerprint(d),
                data: d.to_vec(),
                band: 2,
                sealed: true,
            })
            .collect();
        want.sort_by_key(|x| x.fp);
        assert_eq!(ok, want);
        assert_eq!(bad.len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_payload_keeps_its_bytes_and_requires_metadata_for_relay() {
        let dir = temp_dir("legacy");
        let store = ItemStore::open(&dir).unwrap();
        let data = b"existing payload";
        let fp = fingerprint(data);
        store.write(&fp, 0, data).unwrap();
        assert_eq!(
            store.finish(&fp, data.len() as u64).unwrap(),
            CustodyStatus::Stored
        );
        assert!(store.complete_items().unwrap().0.is_empty());

        let mut offer = OfferEntry {
            fp,
            size: data.len() as u64,
            band: 1,
            flags: 0,
        };
        assert_eq!(
            store.confirm_offered(&offer).unwrap(),
            CustodyStatus::Stored
        );
        offer.band = 3;
        assert_eq!(
            store.confirm_offered(&offer).unwrap(),
            CustodyStatus::Refused
        );
        let (items, bad) = store.complete_items().unwrap();
        assert!(bad.is_empty());
        assert_eq!((items[0].band, items[0].sealed), (1, false));
        assert_eq!(items[0].data, data);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn empty_item() {
        let dir = temp_dir("store-empty");
        let s = ItemStore::open(&dir).unwrap();
        let fp = fingerprint(b"");
        assert_eq!(s.finish(&fp, 0).unwrap(), CustodyStatus::Stored);
        assert!(s.is_complete(&fp));
        fs::remove_dir_all(dir).unwrap();
    }
}
