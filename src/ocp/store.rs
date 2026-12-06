// SPDX-License-Identifier: AGPL-3.0-only
//! Durable responder-side item store, keyed by content fingerprint.
//!
//! Same on-disk layout as the Python prototype's `Store` (`lab/s0-sim/ocp.py`):
//! a complete, verified item is `<fp hex>`; a partial item is
//! `<fp hex>.part` and survives a broken session, to be resumed from its
//! stored length next time (spec §4). Every write is fsynced before the
//! session moves on, and a completed item is renamed into place and the
//! directory fsynced before custody is reported.
//!
//! Blocking `std::fs` calls are used on purpose: at HF data rates one fsync
//! per 8 KiB chunk is negligible, and it keeps the durability order obvious.

use super::wire::{fingerprint, CustodyStatus, Fingerprint};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

/// Verified items (fingerprint, bytes) and paths that failed verification.
pub type CompleteItems = (Vec<(Fingerprint, Vec<u8>)>, Vec<PathBuf>);

pub struct ItemStore {
    dir: PathBuf,
}

fn hex(fp: &Fingerprint) -> String {
    fp.iter().map(|b| format!("{b:02x}")).collect()
}

impl ItemStore {
    pub fn open(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn complete_path(&self, fp: &Fingerprint) -> PathBuf {
        self.dir.join(hex(fp))
    }

    fn part_path(&self, fp: &Fingerprint) -> PathBuf {
        self.dir.join(format!("{}.part", hex(fp)))
    }

    /// A verified copy is held.
    pub fn is_complete(&self, fp: &Fingerprint) -> bool {
        self.complete_path(fp).is_file()
    }

    /// Bytes of a partial item held durably (0 when none).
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
        f.sync_all()?;
        Ok(())
    }

    /// Verify a partial item of `size` bytes against `fp`. On success it is
    /// renamed into place and the directory fsynced, and only then is
    /// [`CustodyStatus::Stored`] returned. On mismatch the bytes are
    /// discarded.
    pub fn finish(&self, fp: &Fingerprint, size: u64) -> io::Result<CustodyStatus> {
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
        if size == 0 {
            File::create(&part)?.sync_all()?;
        }
        fs::rename(&part, self.complete_path(fp))?;
        File::open(&self.dir)?.sync_all()?;
        Ok(CustodyStatus::Stored)
    }

    /// Read a complete item (for a relay that forwards it as caller).
    pub fn read_complete(&self, fp: &Fingerprint) -> io::Result<Vec<u8>> {
        fs::read(self.complete_path(fp))
    }

    /// Every complete item this store holds custody of, sorted by
    /// fingerprint, each re-verified against its name. A relay offers these
    /// to its next hop (spec §5: the item and its fingerprint are unchanged
    /// end to end). Partial items and files that fail verification are
    /// skipped; the latter are returned in the second list for logging.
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
            if fingerprint(&data) == fp {
                ok.push((fp, data));
            } else {
                bad.push(entry.path());
            }
        }
        ok.sort_by_key(|x| x.0);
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
                s.finish(&fp, d.len() as u64).unwrap(),
                CustodyStatus::Stored
            );
        }
        // a partial and a tampered file are not offered onward
        s.write(&fingerprint(b"partial"), 0, b"par").unwrap();
        fs::write(dir.join(hex(&fingerprint(b"x"))), b"y").unwrap();
        fs::write(dir.join("custody-given.jsonl"), b"{}").unwrap();
        let (ok, bad) = s.complete_items().unwrap();
        let mut want = vec![(fingerprint(a), a.to_vec()), (fingerprint(b), b.to_vec())];
        want.sort_by_key(|x| x.0);
        assert_eq!(ok, want);
        assert_eq!(bad.len(), 1);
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
