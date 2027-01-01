//! Outbound OCP items that still wait in `SPOOL/out/PEER`, by the Postfix
//! queue id `oceanmail-ocp enqueue` keeps beside each one (`.NAME.qid`,
//! station #113). Read-only and bounded.
//!
//! A waiting item has not been confirmed by the next hop: the link moves an
//! item out of `out/` only after the peer reports stored custody. An item
//! that is gone from here says nothing by itself.
//!
//! A caller that also reads the custody log must read this first. An item
//! confirmed in between then shows in both, and custody wins; the other way
//! round it could show in neither.

use crate::ocp::mail_item::{message_head, message_id, MAX_HEAD_BYTES};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Most directory entries read per request, over all peers. Past it the scan
/// is unknown, never a shorter list.
pub const MAX_ENTRIES: usize = 20_000;
/// Longest item read for its Message-ID. Larger than the radio maximum
/// (256 KiB); a longer one waits with its Message-ID unknown.
pub const MAX_ITEM_BYTES: u64 = 1024 * 1024;
const MAX_QID_BYTES: u64 = 64;

/// One waiting item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingItem {
    /// When `enqueue` queued it (from the item's name), whole seconds.
    pub enqueued_at_unix: i64,
    path: PathBuf,
}

impl WaitingItem {
    /// The Message-ID in the item's own header, a correlation key only.
    /// `None` when it has none, or the item can't be read (it may just have
    /// left the queue).
    pub fn message_id(&self) -> Option<String> {
        let file = std::fs::File::open(&self.path).ok()?;
        let mut item = Vec::new();
        file.take(MAX_ITEM_BYTES + 1).read_to_end(&mut item).ok()?;
        if item.len() as u64 > MAX_ITEM_BYTES {
            return None;
        }
        message_id(&message_head(&item, MAX_HEAD_BYTES).ok()?)
    }
}

/// Every waiting item that has a queue id, by queue id. Postfix reuses queue
/// ids, and one message can wait for several peers, so each has a list.
#[derive(Debug, Default)]
pub struct WaitingItems(HashMap<String, Vec<WaitingItem>>);

impl WaitingItems {
    pub fn with_queue_id(&self, queue_id: &str) -> &[WaitingItem] {
        self.0.get(queue_id).map_or(&[], Vec::as_slice)
    }
}

/// `None` when `out/` or any peer's queue can't be read in full: whether an
/// item waits is then unknown.
pub fn scan(state_dir: &Path) -> Option<WaitingItems> {
    scan_bounded(state_dir, MAX_ENTRIES)
}

fn scan_bounded(state_dir: &Path, max_entries: usize) -> Option<WaitingItems> {
    let out = crate::status_api::ocp_spool_root(state_dir)?.join("out");
    let mut items = WaitingItems::default();
    let mut left = max_entries;
    for peer in std::fs::read_dir(out).ok()? {
        let peer = peer.ok()?;
        if !peer.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        for entry in std::fs::read_dir(peer.path()).ok()? {
            left = left.checked_sub(1)?;
            let entry = entry.ok()?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            // A dot name is enqueue's own (`.NAME.tmp`, `.NAME.qid`).
            if name.starts_with('.') || !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let Some(enqueued_at_unix) = enqueued_at_unix(&name) else {
                continue;
            };
            let Some(queue_id) = read_queue_id(&peer.path().join(format!(".{name}.qid"))) else {
                continue;
            };
            items.0.entry(queue_id).or_default().push(WaitingItem {
                enqueued_at_unix,
                path: entry.path(),
            });
        }
    }
    Some(items)
}

/// `enqueue` names an item `<milliseconds>-<fingerprint start>`.
fn enqueued_at_unix(name: &str) -> Option<i64> {
    let ms: i64 = name.split_once('-')?.0.parse().ok()?;
    Some(ms / 1000)
}

fn read_queue_id(path: &Path) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_QID_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    let id = text.trim_end_matches('\n');
    (!id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocp::mail_item::{mail_item, mail_item_with, xz_compress, MAIL_MAGIC_XZ};
    use std::fs;

    fn spool() -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("oceanmail-waiting-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("state")).unwrap();
        fs::create_dir_all(root.join("out/boat2")).unwrap();
        let state = root.join("state");
        (root, state)
    }

    #[test]
    fn finds_items_by_queue_id_and_reads_their_message_id() {
        let (root, state) = spool();
        let out = root.join("out/boat2");
        let rcpts = ["bob@b.test".to_string()];
        let msg = b"Subject: s\nMessage-ID: <w@a.test>\n\nbody\n";
        fs::write(
            out.join("1700000005123-aa"),
            mail_item("a@a.test", &rcpts, msg),
        )
        .unwrap();
        fs::write(out.join(".1700000005123-aa.qid"), "ABC123\n").unwrap();
        let xz = xz_compress(msg).unwrap();
        fs::create_dir_all(root.join("out/boat3")).unwrap();
        let other = root.join("out/boat3");
        fs::write(
            other.join("1700000006000-bb"),
            mail_item_with(MAIL_MAGIC_XZ, "a@a.test", &rcpts, &xz),
        )
        .unwrap();
        fs::write(other.join(".1700000006000-bb.qid"), "ABC123\n").unwrap();
        // No queue id, a bad one, an id file without its item, enqueue's
        // temporary file and a name without a time: none of them is listed.
        fs::write(out.join("1700000007000-cc"), b"x").unwrap();
        fs::write(out.join("1700000008000-dd"), b"x").unwrap();
        fs::write(out.join(".1700000008000-dd.qid"), "../x\n").unwrap();
        fs::write(out.join(".1700000009000-ee.qid"), "GONE1\n").unwrap();
        fs::write(out.join(".1700000009000-ff.tmp"), b"x").unwrap();
        fs::write(out.join("note"), b"x").unwrap();

        let items = scan(&state).unwrap();
        let mut found: Vec<_> = items
            .with_queue_id("ABC123")
            .iter()
            .map(|i| (i.enqueued_at_unix, i.message_id()))
            .collect();
        found.sort();
        let id = Some("<w@a.test>".to_string());
        assert_eq!(found, [(1_700_000_005, id.clone()), (1_700_000_006, id)]);
        assert!(items.with_queue_id("GONE1").is_empty());
        assert_eq!(items.0.len(), 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn an_unreadable_or_too_long_queue_is_unknown_not_empty() {
        let (root, state) = spool();
        assert!(scan(&state).unwrap().0.is_empty());
        fs::write(root.join("out/boat2/1700000005123-aa"), b"x").unwrap();
        fs::write(root.join("out/boat2/.1700000005123-aa.qid"), "A1\n").unwrap();
        assert!(scan_bounded(&state, 1).is_none());
        assert!(scan_bounded(&state, 2).is_some());
        fs::remove_dir_all(root.join("out")).unwrap();
        assert!(scan(&state).is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn an_item_that_left_the_queue_has_no_message_id() {
        let gone = WaitingItem {
            enqueued_at_unix: 1,
            path: PathBuf::from("/nonexistent/item"),
        };
        assert_eq!(gone.message_id(), None);
    }
}
