// SPDX-License-Identifier: AGPL-3.0-only
//! Inbound OMail objects on the Station: verify, unpack and hold (station
//! #658, slice 3 of #210; gate OCP-13).
//!
//! Lab code, like [`crate::ocp::omail`] and [`crate::ocp::seal`]: the OMail
//! object spec is PROPOSED and the keys are lab-only (rulings R5 and R8 on
//! oceanmail-project#163). `oceanmail-ocp station` uses it only in lab mode
//! with `--omail-lab-keys`.
//!
//! [`ObjectStore::verify`] opens a sealed `mail` object and answers who sent
//! what to whom, or a named [`Refusal`]. The caller applies its delivery
//! policy to that. [`ObjectStore::hold`] then keeps the message in a file of
//! its own until a mailbox takes it, and [`ObjectStore::deliver`] puts it in
//! each recipient's mailbox (slice 4, #659). Nothing here runs `sendmail`.
//! A held message is not in a mailbox yet: only a `delivered` record in
//! `object-delivered.jsonl` says it is.
//!
//! **Names.** A lab key file is named after a Station (`bddy`); an object
//! names Grid names (`bddy.oceanmail.fyi`). All Stations of one Grid share
//! the part after the first dot, so key `kslw` speaks for
//! `kslw.oceanmail.fyi` when our own name is `bddy.oceanmail.fyi`.
//!
//! **Who may say what.** The signature proves which Station made an object,
//! not that its `from` is honest. So a Station may only send from its own
//! Grid name and only use message ids of its own ([`Refusal::NotTheirs`]).
//! The Wharf, if one is named, may send for anyone: mail from the Internet
//! and copies of other Stations' mail come through it (spec §5). Without the
//! rule on ids, a Station could use up another's `msg_id` and have the real
//! message dropped as a duplicate.
//!
//! **Held files.** `DIR/<message>-<fp>.msg`: one line of JSON ([`Held`]),
//! then the RFC 5322 message, mode 0600. `<message>` is a hash of `msg_id`.
//! A file appears whole or not at all.
//!
//! **Duplicates** are judged by `msg_id` and recipient, not by fingerprint:
//! the Wharf's copy of a message is a different object with the same
//! `msg_id` (spec §5 "Identity across routes"). A second object is held only
//! for recipients that no held one names. That happens: a Bcc recipient's
//! copy names only them, and can reach the same boat as the `To` copy.
//!
//! **Mailboxes** (ruling R1 on oceanmail-project#163): one Maildir per
//! account, written by the store itself, `MAILBOXES/<account>/{tmp,new,cur}`.
//! The account is the recipient's login: its local part up to the first
//! `+`, lowercase, as everywhere on the Station. A message gets the
//! same file name in every pass, `omail-<fp>-<recipient key>`, so a pass
//! after a crash finds a file it wrote before (in `new/`, or in `cur/` once
//! a reader has seen it) and does not write it again.
//!
//! **Delivery evidence**, `object-delivered.jsonl`: one record a recipient
//! and held file, written and synced after the mailbox write, with an
//! outcome of `delivered` (in the mailbox; never "read"), `duplicate` (that
//! recipient has this `msg_id` from another object) or `set_aside` (with a
//! reason). The held file goes once each of its recipients is delivered or
//! a duplicate; a `set_aside` recipient is tried again in each pass.

use crate::account_grants::recipient_account;
use crate::ocp::keydir::OmailLabKeys;
use crate::ocp::omail::{Address, OmailError};
use crate::ocp::seal::{self, SealError};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};

/// The first byte of every OMail object: a CBOR array of four. No stage C
/// item starts with it (they start with the text `OCEANMAIL-MAIL`).
const OBJECT_HEAD: u8 = 0x84;

/// The longest first line read back from a held file.
const MAX_HEADER_BYTES: u64 = 1024 * 1024;

/// Is this inbound item an OMail object, of any version or kind? What it
/// says otherwise is for [`ObjectStore::verify`].
pub fn is_object(item: &[u8]) -> bool {
    item.first() == Some(&OBJECT_HEAD)
}

/// An OMail `mail` object that passed every check, unpacked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    /// The logical message id, `<32 hex>@<origin Grid name>`.
    pub msg_id: String,
    /// The key name of the Station (or the Wharf) that signed it.
    pub signer: String,
    /// When its sender says it was made, Unix seconds.
    pub created: u64,
    /// Envelope sender.
    pub from: String,
    /// The `To` recipient, then the `Cc` recipients, each once.
    pub rcpts: Vec<String>,
    /// The message's own Message-ID, if the object names one.
    pub rfc_message_id: Option<String>,
    /// The RFC 5322 message.
    pub message: Vec<u8>,
}

/// Why an object is not taken. `Display` is the reason on record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The form, the version, the kind, the signer, the signature or the
    /// seal ([`seal::open`]).
    Seal(SealError),
    /// `dest` is not this Station.
    WrongDest(String),
    /// A Station used an address or a message id that is not its own.
    NotTheirs {
        /// The key name of the signer.
        signer: String,
        /// `from` or `msg_id`.
        field: &'static str,
        /// What it said there.
        value: String,
    },
    /// The body does not unpack, or is over the cap.
    Body(OmailError),
    /// So many recipients that the first line of its held file would be
    /// longer than [`read_held`] reads back: this many bytes.
    TooManyRecipients(usize),
}

impl Refusal {
    /// Not the object's fault: the same bytes may pass later.
    pub fn retry(&self) -> bool {
        matches!(self, Refusal::Body(OmailError::NoMemory))
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Seal(e) => write!(f, "OMail object: {e}"),
            Refusal::WrongDest(d) => write!(f, "OMail object for {d}, not this Station"),
            Refusal::NotTheirs {
                signer,
                field,
                value,
            } => write!(f, "OMail object: {signer} may not sign {field} {value:?}"),
            Refusal::Body(e) => write!(f, "OMail object body: {e}"),
            Refusal::TooManyRecipients(n) => write!(
                f,
                "OMail object: too many recipients to hold ({n} bytes of held header, \
                 at most {MAX_HEADER_BYTES})"
            ),
        }
    }
}

impl std::error::Error for Refusal {}

/// The first line of a held file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    /// Fingerprint (hex) of the object it came in.
    pub fp: String,
    /// See [`Verified::msg_id`].
    pub msg_id: String,
    /// See [`Verified::signer`].
    pub signer: String,
    /// See [`Verified::created`].
    pub created: u64,
    /// Envelope sender.
    pub from: String,
    /// The recipients on this Station it is held for.
    pub rcpts: Vec<String>,
    /// See [`Verified::rfc_message_id`]. Absent in files held before #659.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rfc_message_id: Option<String>,
}

/// What [`ObjectStore::hold`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Held, durably, for these recipients.
    Held(Vec<String>),
    /// This very object was held before (a crash came before the caller
    /// noted it), for these recipients.
    Already(Vec<String>),
    /// Every recipient has the message from the objects with these
    /// fingerprints. Nothing was written.
    Duplicate(Vec<String>),
}

/// The Station's inbound object store.
#[derive(Debug)]
pub struct ObjectStore {
    dir: PathBuf,
    /// Our Grid name, lowercase.
    name: String,
    keys: OmailLabKeys,
    /// The key name whose objects may carry anyone's mail.
    wharf: Option<String>,
    /// Where the Maildirs are: `MAILBOXES/<account>`.
    mailboxes: PathBuf,
}

impl ObjectStore {
    /// A store in `dir` (made if missing, mode 0700) for the Station whose
    /// Grid name is `name`. `keys` must be that Station's: its key name is
    /// the first label of `name` ([`key_name`]). The mailboxes are in
    /// `mailboxes` beside `dir` until [`ObjectStore::with_mailboxes`] says
    /// otherwise.
    pub fn open(
        dir: &Path,
        name: &str,
        keys: OmailLabKeys,
        wharf: Option<String>,
    ) -> Result<Self, String> {
        let name = name.to_ascii_lowercase();
        if !keys.station().eq_ignore_ascii_case(key_name(&name)) {
            return Err(format!(
                "OMail keys of {:?} do not fit the Grid name {name}",
                keys.station()
            ));
        }
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        Ok(ObjectStore {
            dir: dir.to_path_buf(),
            name,
            keys,
            wharf,
            mailboxes: dir.with_file_name("mailboxes"),
        })
    }

    /// The same store, delivering to the Maildirs under `dir`.
    pub fn with_mailboxes(mut self, dir: &Path) -> Self {
        self.mailboxes = dir.to_path_buf();
        self
    }

    /// Where the Maildirs are.
    pub fn mailboxes(&self) -> &Path {
        &self.mailboxes
    }

    /// Our Grid name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The Grid name that key name `key` speaks for.
    fn grid_name(&self, key: &str) -> String {
        match self.name.split_once('.') {
            Some((_, grid)) => format!("{key}.{grid}").to_ascii_lowercase(),
            None => key.to_ascii_lowercase(),
        }
    }

    /// Check `item` and unpack it: form, version and kind, signer,
    /// signature and seal ([`seal::open`], in that order), then `dest`, then
    /// that the signer may say `from` and `msg_id`, then the body.
    pub fn verify(&self, item: &[u8]) -> Result<Verified, Refusal> {
        let opened = seal::open(item, self.keys.open_key(), |id| {
            self.keys.signer(id).map(|(_, k)| k)
        })
        .map_err(Refusal::Seal)?;
        let signer = self
            .keys
            .signer(&opened.signer)
            .map(|(s, _)| s.to_string())
            .ok_or(Refusal::Seal(SealError::UnknownSigner(opened.signer)))?;
        let (outer, inner) = (opened.object.outer, opened.object.inner);
        if !outer.dest.eq_ignore_ascii_case(&self.name) {
            return Err(Refusal::WrongDest(outer.dest));
        }
        let id = &inner.msg_id;
        let msg_id = format!("{}@{}", hex(&id.random), id.station.to_ascii_lowercase());
        if self.wharf.as_deref() != Some(signer.as_str()) {
            let theirs = self.grid_name(&signer);
            let from_theirs = match &inner.from {
                Address::Grid(a) => a
                    .rsplit_once('@')
                    .is_some_and(|(_, d)| d.eq_ignore_ascii_case(&theirs)),
                Address::Internet(_) => false,
            };
            let not_theirs = |field, value: &str| Refusal::NotTheirs {
                signer: signer.clone(),
                field,
                value: value.to_string(),
            };
            if !from_theirs {
                return Err(not_theirs("from", text(&inner.from)));
            }
            if !id.station.eq_ignore_ascii_case(&theirs) {
                return Err(not_theirs("msg_id", &msg_id));
            }
        }
        let message = inner.message().map_err(Refusal::Body)?;
        let mut seen = BTreeSet::new();
        let rcpts = std::iter::once(&inner.to)
            .chain(&inner.cc)
            .map(text)
            .filter(|r| seen.insert(r.to_ascii_lowercase()))
            .map(str::to_string)
            .collect();
        let mail = Verified {
            msg_id,
            signer,
            created: inner.created,
            from: text(&inner.from).to_string(),
            rcpts,
            rfc_message_id: inner.rfc_message_id.clone(),
            message,
        };
        // A held file names some of these recipients, never more, so if the
        // header naming all of them fits, every held header does.
        let longest = header_len(&Held::new(&"0".repeat(64), &mail, mail.rcpts.clone()));
        if longest > MAX_HEADER_BYTES as usize {
            return Err(Refusal::TooManyRecipients(longest));
        }
        Ok(mail)
    }

    /// Keep `mail` for `rcpts`, those of its recipients that the caller's
    /// policy accepted. `fp` is the hex fingerprint of the object it came
    /// in. On `Ok` the outcome is on disk.
    pub fn hold(&self, fp: &str, mail: &Verified, rcpts: &[String]) -> io::Result<Outcome> {
        let prefix = format!("{}-", message_key(&mail.msg_id));
        let mut have = BTreeSet::new();
        let mut from_fps = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.starts_with(&prefix) || !name.ends_with(".msg") {
                continue;
            }
            let held = read_header(&mut io::BufReader::new(fs::File::open(entry.path())?))?;
            if held.fp == fp {
                // The rename that made it may not have reached the disk.
                sync_dir(&self.dir)?;
                return Ok(Outcome::Already(held.rcpts));
            }
            have.extend(held.rcpts.iter().map(|r| r.to_ascii_lowercase()));
            from_fps.push(held.fp);
        }
        let rcpts: Vec<String> = rcpts
            .iter()
            .filter(|r| !have.contains(&r.to_ascii_lowercase()))
            .cloned()
            .collect();
        if rcpts.is_empty() {
            from_fps.sort();
            return Ok(Outcome::Duplicate(from_fps));
        }
        let held = Held::new(fp, mail, rcpts);
        let mut head = serde_json::to_vec(&held)?;
        head.push(b'\n');
        if head.len() > MAX_HEADER_BYTES as usize {
            // `verify` refuses such mail, so this is not reached.
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "held header longer than it can be read back",
            ));
        }
        // One process writes here, so one name for the unfinished file is
        // enough, and what a crash leaves of it is written over.
        let tmp = self.dir.join(".new");
        let written = private_file(&tmp).and_then(|mut f| {
            f.write_all(&head)?;
            f.write_all(&mail.message)?;
            f.sync_all()
        });
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        fs::rename(&tmp, self.dir.join(format!("{prefix}{fp}.msg")))?;
        sync_dir(&self.dir)?;
        Ok(Outcome::Held(held.rcpts))
    }

    /// The held files, in name order.
    pub fn list(&self) -> io::Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|x| x == "msg") {
                found.push(path);
            }
        }
        found.sort();
        Ok(found)
    }

    /// The fingerprints (hex) of the objects whose messages are held here,
    /// read from the held file names.
    pub fn held_fps(&self) -> io::Result<BTreeSet<String>> {
        let mut fps = BTreeSet::new();
        for path in self.list()? {
            let fp = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.split_once('-'))
                .map(|(_, fp)| fp);
            if let Some(fp) = fp {
                fps.insert(fp.to_string());
            }
        }
        Ok(fps)
    }

    /// Put each held message whose object `ready` names (by hex
    /// fingerprint) in each of its recipients' mailboxes, and record what
    /// happened in `evidence` (`object-delivered.jsonl`). See
    /// [`ObjectStore::deliver_with`].
    pub fn deliver(&self, evidence: &Path, ready: &dyn Fn(&str) -> bool) -> io::Result<Delivered> {
        self.deliver_with(evidence, ready, &mut |_| Ok(()))
    }

    /// As [`ObjectStore::deliver`], with `fault` called at each [`Step`]: an
    /// error from it stops the pass there, as a crash would.
    ///
    /// The caller says which held files are `ready`: the station delivers a
    /// message only once its `held` record is written. For each such held
    /// file, in name order, and each of its recipients without a record for
    /// that file:
    /// - a recipient with a `delivered` record for the same `msg_id` (from
    ///   another object) gets a `duplicate` record and nothing else;
    /// - a recipient that names no account ([`account`]) gets a
    ///   `set_aside` record with the reason, once, and is tried again in
    ///   every later pass: a Station that can deliver it later does;
    /// - otherwise the message goes into the Maildir (`tmp/`, synced, then
    ///   renamed into `new/`, and `new/` synced), and then gets its
    ///   `delivered` record, synced. A file of that name already in `new/`
    ///   or `cur/` is not written again.
    ///
    /// When every recipient of a held file is `delivered` or `duplicate`,
    /// the file goes. While one is `set_aside` it stays, and still counts
    /// against the inbound limits; removing it by hand drops the message
    /// for those left. An I/O error stops the pass; the next one goes on
    /// where it stopped.
    pub fn deliver_with(
        &self,
        evidence: &Path,
        ready: &dyn Fn(&str) -> bool,
        fault: &mut dyn FnMut(Step) -> io::Result<()>,
    ) -> io::Result<Delivered> {
        let mut done = Delivered::default();
        let mut log = None;
        for path in self.list()? {
            // The name says the fingerprint, so a file not ready is not read.
            let named = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.split_once('-'))
                .map(|(_, fp)| fp);
            if !named.is_some_and(ready) {
                continue;
            }
            let (held, message) = read_held(&path)?;
            if !ready(&held.fp) {
                continue;
            }
            let log = match &mut log {
                Some(log) => log,
                None => log.insert(EvidenceLog::read(evidence)?),
            };
            let mut waiting = false;
            for rcpt in &held.rcpts {
                if log.settled(&held.fp, rcpt) {
                    continue;
                }
                let mut rec = json!({
                    "fp": held.fp,
                    "msg_id": held.msg_id,
                    "rcpt": rcpt,
                });
                if let Some(id) = &held.rfc_message_id {
                    rec["message_id"] = json!(id);
                }
                let outcome = if let Some(of) = log.delivered_by(&held.msg_id, rcpt) {
                    rec["of_fp"] = json!(of);
                    "duplicate"
                } else {
                    match account(rcpt, &self.name) {
                        Err(_) if log.aside(&held.fp, rcpt) => {
                            waiting = true;
                            continue;
                        }
                        Err(why) => {
                            rec["reason"] = json!(why);
                            waiting = true;
                            "set_aside"
                        }
                        Ok(name) => {
                            let maildir = self.mailboxes.join(&name);
                            rec["mailbox"] = json!(name);
                            let file = format!("omail-{}-{}", held.fp, rcpt_key(rcpt));
                            match in_maildir(&maildir, &file)? {
                                // Written by an earlier pass, which may have
                                // stopped before it synced the directory: its
                                // name must be durable before the record.
                                Some(dir) => sync_dir(&dir)?,
                                None => {
                                    write_maildir(&maildir, &file, &message)?;
                                    done.written += 1;
                                }
                            }
                            fault(Step::InMailbox)?;
                            "delivered"
                        }
                    }
                };
                rec["outcome"] = json!(outcome);
                rec["at"] = json!(unix_now());
                log.append(rec)?;
                *done.records.entry(outcome).or_default() += 1;
                fault(Step::Recorded)?;
            }
            if waiting {
                continue;
            }
            fs::remove_file(&path)?;
            sync_dir(&self.dir)?;
            done.finished += 1;
        }
        Ok(done)
    }
}

/// Where [`ObjectStore::deliver_with`] calls its fault hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The message is in one recipient's mailbox; its record is not written.
    InMailbox,
    /// One recipient's record is written and synced.
    Recorded,
}

/// What one [`ObjectStore::deliver`] pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Delivered {
    /// Records written, by outcome.
    pub records: BTreeMap<&'static str, usize>,
    /// Mailbox files written. A file found from an earlier pass is not
    /// counted.
    pub written: usize,
    /// Held files finished and removed.
    pub finished: usize,
}

/// The account a recipient of the Station with Grid name `grid_name` names,
/// by the Station's one rule ([`recipient_account`], station #725): the
/// login is the local part up to the first `+`, lowercased, so
/// `Bob+sails@` goes to `bob`. Refused, with the reason on record, when it
/// names no account, or one whose name could not be a Maildir under the
/// mailbox directory (it starts with a dot: `.` and `..` are account ids
/// there).
pub fn account(rcpt: &str, grid_name: &str) -> Result<String, String> {
    let ours = BTreeSet::from([grid_name.to_ascii_lowercase()]);
    match recipient_account(rcpt, &ours) {
        Some(login) if !login.starts_with('.') => Ok(login),
        _ => Err(format!("no mailbox for {rcpt:?}")),
    }
}

/// The recipient's part of a mailbox file name.
fn rcpt_key(rcpt: &str) -> String {
    hex(&Sha256::digest(rcpt.to_ascii_lowercase().as_bytes())[..8])
}

/// The directory that holds `file` if it is in the Maildir already: `new/`,
/// or `cur/` with or without the flags a reader adds (`:2,S`).
fn in_maildir(maildir: &Path, file: &str) -> io::Result<Option<PathBuf>> {
    let new = maildir.join("new");
    if new.join(file).exists() {
        return Ok(Some(new));
    }
    let cur = maildir.join("cur");
    let flagged = format!("{file}:");
    match fs::read_dir(&cur) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
        Ok(entries) => {
            for entry in entries {
                let name = entry?.file_name();
                let name = name.to_string_lossy();
                if name == file || name.starts_with(&flagged) {
                    return Ok(Some(cur));
                }
            }
            Ok(None)
        }
    }
}

/// Write `message` into the Maildir as `new/<file>`: whole and synced, or
/// not at all. The Maildir is made if missing, its directories mode 0700.
fn write_maildir(maildir: &Path, file: &str, message: &[u8]) -> io::Result<()> {
    for sub in ["tmp", "new", "cur"] {
        private_dir(&maildir.join(sub))?;
    }
    let tmp = maildir.join("tmp").join(file);
    let written = private_file(&tmp).and_then(|mut f| {
        f.write_all(message)?;
        f.sync_all()
    });
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, maildir.join("new").join(file))?;
    sync_dir(&maildir.join("new"))
}

/// What `object-delivered.jsonl` already says, and appends to it.
struct EvidenceLog {
    path: PathBuf,
    /// (fp, recipient) `delivered` or `duplicate`: nothing more to do.
    settled: BTreeSet<(String, String)>,
    /// (fp, recipient) with a `set_aside` record.
    set_aside: BTreeSet<(String, String)>,
    /// (msg_id, recipient) delivered, and by which fp.
    delivered: BTreeMap<(String, String), String>,
}

impl EvidenceLog {
    /// Read the log. A line that is not a record (a torn last line after a
    /// full disk) is skipped.
    fn read(path: &Path) -> io::Result<Self> {
        let mut log = EvidenceLog {
            path: path.to_path_buf(),
            settled: BTreeSet::new(),
            set_aside: BTreeSet::new(),
            delivered: BTreeMap::new(),
        };
        let text = match fs::read(path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(log),
            Err(e) => return Err(e),
        };
        for line in text.split(|b| *b == b'\n') {
            if let Ok(rec) = serde_json::from_slice::<serde_json::Value>(line) {
                log.note(&rec);
            }
        }
        Ok(log)
    }

    fn note(&mut self, rec: &serde_json::Value) {
        let field = |k: &str| rec.get(k).and_then(|v| v.as_str());
        let (Some(fp), Some(rcpt), Some(outcome)) = (field("fp"), field("rcpt"), field("outcome"))
        else {
            return;
        };
        let rcpt = rcpt.to_ascii_lowercase();
        let key = (fp.to_string(), rcpt.clone());
        match outcome {
            "set_aside" => self.set_aside.insert(key),
            _ => self.settled.insert(key),
        };
        if let (Some(msg_id), "delivered") = (field("msg_id"), outcome) {
            self.delivered
                .entry((msg_id.to_string(), rcpt))
                .or_insert_with(|| fp.to_string());
        }
    }

    fn settled(&self, fp: &str, rcpt: &str) -> bool {
        self.settled
            .contains(&(fp.to_string(), rcpt.to_ascii_lowercase()))
    }

    fn aside(&self, fp: &str, rcpt: &str) -> bool {
        self.set_aside
            .contains(&(fp.to_string(), rcpt.to_ascii_lowercase()))
    }

    fn delivered_by(&self, msg_id: &str, rcpt: &str) -> Option<&str> {
        self.delivered
            .get(&(msg_id.to_string(), rcpt.to_ascii_lowercase()))
            .map(String::as_str)
    }

    /// Append `rec` as one line and sync it. A torn line left by an earlier
    /// failed append is ended first, so only that line is unreadable.
    fn append(&mut self, rec: serde_json::Value) -> io::Result<()> {
        let new = !self.path.exists();
        let mut f = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.path)?;
        if new {
            // The log's name must be durable before a record in it counts.
            if let Some(dir) = self.path.parent() {
                sync_dir(dir)?;
            }
        }
        let len = f.metadata()?.len();
        let mut line = Vec::new();
        if len > 0 {
            use std::io::{Seek, SeekFrom};
            let mut last = [0u8];
            f.seek(SeekFrom::Start(len - 1))?;
            f.read_exact(&mut last)?;
            if last[0] != b'\n' {
                line.push(b'\n');
            }
        }
        serde_json::to_writer(&mut line, &rec)?;
        line.push(b'\n');
        f.write_all(&line)?;
        f.sync_all()?;
        self.note(&rec);
        Ok(())
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Make `dir` and any missing parent, mode 0700, and sync the parent of
/// each one made, so its name survives a power loss.
fn private_dir(dir: &Path) -> io::Result<()> {
    match fs::metadata(dir) {
        Ok(m) if m.is_dir() => return Ok(()),
        _ => {}
    }
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        private_dir(parent)?;
    }
    let mut b = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    match b.create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => return Ok(()),
        r => r?,
    }
    match dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => sync_dir(parent),
        None => Ok(()),
    }
}

/// Read a held file back: who it is for, and the message.
pub fn read_held(path: &Path) -> io::Result<(Held, Vec<u8>)> {
    let mut r = io::BufReader::new(fs::File::open(path)?);
    let held = read_header(&mut r)?;
    let mut message = Vec::new();
    r.read_to_end(&mut message)?;
    Ok((held, message))
}

/// The lab key name of the Station with Grid name `grid_name`: its first
/// label.
pub fn key_name(grid_name: &str) -> &str {
    grid_name.split('.').next().unwrap_or(grid_name)
}

impl Held {
    fn new(fp: &str, mail: &Verified, rcpts: Vec<String>) -> Self {
        Held {
            fp: fp.to_string(),
            msg_id: mail.msg_id.clone(),
            signer: mail.signer.clone(),
            created: mail.created,
            from: mail.from.clone(),
            rcpts,
            rfc_message_id: mail.rfc_message_id.clone(),
        }
    }
}

/// The length of `held`'s first line, newline included.
fn header_len(held: &Held) -> usize {
    serde_json::to_vec(held).map_or(usize::MAX, |v| v.len() + 1)
}

fn read_header(r: &mut impl BufRead) -> io::Result<Held> {
    let mut line = Vec::new();
    r.by_ref()
        .take(MAX_HEADER_BYTES)
        .read_until(b'\n', &mut line)?;
    Ok(serde_json::from_slice(&line)?)
}

/// An address as text, without its Grid or Internet tag.
fn text(a: &Address) -> &str {
    match a {
        Address::Grid(s) | Address::Internet(s) => s,
    }
}

/// A file name for a message id: a Grid name can be longer than a file name
/// may be.
fn message_key(msg_id: &str) -> String {
    hex(&Sha256::digest(msg_id.as_bytes())[..16])
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Create or empty `path`, readable by the owner only.
fn private_file(path: &Path) -> io::Result<fs::File> {
    let mut o = fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

#[cfg(test)]
mod tests;
