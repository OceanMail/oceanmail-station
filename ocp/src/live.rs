//! What a running session is doing, for a display (station #810).
//!
//! A [`SessionWatch`] in [`LinkSignals`](crate::session::LinkSignals) is
//! updated by the session while it runs; anyone holding a clone can read it
//! at any time. It is diagnostics only: nothing of it goes on the wire, no
//! decision is taken from it, and custody is only what the reports say.

use crate::wire::{CustodyStatus, WantEntry};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Item bytes the peer sends us in this session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Receiving {
    /// When we asked for them.
    pub since: Instant,
    /// Items we asked for.
    pub items: u64,
    /// Item bytes we asked for. An item continued from an earlier session
    /// counts only what was still missing.
    pub wanted: u64,
    /// Of those, the bytes that arrived.
    pub received: u64,
}

/// Item bytes we send the peer in this session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sending {
    /// When the first of them was due.
    pub since: Instant,
    /// Items the peer asked for.
    pub items: u64,
    /// Item bytes the peer asked for, counted as in [`Receiving::wanted`].
    pub wanted: u64,
    /// Of those, the bytes handed to the modem. The modem takes bytes long
    /// before they are on air: this is neither sent nor received.
    pub handed_to_modem: u64,
    /// Of those, the bytes the peer said it holds, in PROGRESS or CUSTODY.
    /// `None` until it says so.
    pub peer_reported: Option<u64>,
}

/// The state of a session at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionView {
    /// The session's phase, as in the report's timeline.
    pub phase: &'static str,
    /// `None` until we asked for items; also when we asked for none.
    pub receiving: Option<Receiving>,
    /// `None` until the peer asked for items; also when it asked for none.
    pub sending: Option<Sending>,
}

#[derive(Debug)]
struct Inner {
    view: SessionView,
    /// Per wanted index: the byte ranges asked of us, `start..end`.
    asked: HashMap<u64, Vec<(u64, u64)>>,
    /// Per wanted index: the asked bytes the peer said it holds.
    held: HashMap<u64, u64>,
}

/// A live view of one session. Clones share it.
#[derive(Debug, Clone)]
pub struct SessionWatch(Arc<Mutex<Inner>>);

impl Default for SessionWatch {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionWatch {
    /// A view of a session that has not begun.
    pub fn new() -> Self {
        SessionWatch(Arc::new(Mutex::new(Inner {
            view: SessionView {
                phase: "hello",
                receiving: None,
                sending: None,
            },
            asked: HashMap::new(),
            held: HashMap::new(),
        })))
    }

    /// The session as it is now.
    pub fn view(&self) -> SessionView {
        self.lock().view
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn phase(&self, phase: &'static str) {
        self.lock().view.phase = phase;
    }

    /// We asked for `items` items with `wanted` bytes missing in all.
    pub(crate) fn asked_peer(&self, items: u64, wanted: u64) {
        if items > 0 {
            self.lock().view.receiving = Some(Receiving {
                since: Instant::now(),
                items,
                wanted,
                received: 0,
            });
        }
    }

    pub(crate) fn received(&self, total: u64) {
        if let Some(r) = self.lock().view.receiving.as_mut() {
            r.received = total;
        }
    }

    /// The peer asked for `wants` (validated) of items of these `sizes`.
    pub(crate) fn asked_of_us(&self, wants: &[WantEntry], sizes: &[u64]) {
        if wants.is_empty() {
            return;
        }
        let mut inner = self.lock();
        let mut wanted = 0;
        for w in wants {
            let size = sizes.get(w.index as usize).copied().unwrap_or(0);
            let spans: Vec<(u64, u64)> = w
                .ranges
                .iter()
                .map(|r| match r.length {
                    0 => (r.start, size),
                    n => (r.start, r.start.saturating_add(n)),
                })
                .collect();
            wanted += held_of(&spans, u64::MAX);
            inner.asked.insert(w.index, spans);
        }
        inner.view.sending = Some(Sending {
            since: Instant::now(),
            items: wants.len() as u64,
            wanted,
            handed_to_modem: 0,
            peer_reported: None,
        });
    }

    pub(crate) fn handed_to_modem(&self, total: u64) {
        if let Some(s) = self.lock().view.sending.as_mut() {
            s.handed_to_modem = total;
        }
    }

    /// The peer's PROGRESS: it holds the first `have` bytes of item `index`.
    pub(crate) fn peer_has(&self, index: u64, have: u64) {
        let mut inner = self.lock();
        let Some(held) = inner.asked.get(&index).map(|spans| held_of(spans, have)) else {
            return;
        };
        inner.held.insert(index, held);
        let sum = inner.held.values().sum();
        if let Some(s) = inner.view.sending.as_mut() {
            s.peer_reported = Some(sum);
        }
    }

    /// The peer's CUSTODY for item `index`. Only a stored item is held.
    pub(crate) fn peer_custody(&self, index: u64, status: CustodyStatus) {
        self.peer_has(
            index,
            match status {
                CustodyStatus::Stored => u64::MAX,
                CustodyStatus::Mismatch | CustodyStatus::Refused => 0,
            },
        );
    }
}

/// The bytes of `spans` below offset `have`.
fn held_of(spans: &[(u64, u64)], have: u64) -> u64 {
    spans
        .iter()
        .map(|(start, end)| have.min(*end).saturating_sub(*start))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Range;

    /// What the peer refused or found damaged is not held, whatever it had
    /// reported before; an item we were not asked for never counts.
    #[test]
    fn only_asked_bytes_the_peer_holds_count() {
        let w = SessionWatch::new();
        w.peer_custody(0, CustodyStatus::Stored);
        assert_eq!(w.view().sending, None, "nothing was asked of us");
        let want = |index, ranges: &[(u64, u64)]| WantEntry {
            index,
            ranges: ranges
                .iter()
                .map(|&(start, length)| Range { start, length })
                .collect(),
        };
        w.asked_of_us(
            &[want(1, &[(0, 10), (50, 0)]), want(2, &[(0, 0)])],
            &[7, 100, 30],
        );
        let held = || w.view().sending.unwrap().peer_reported;
        assert_eq!(w.view().sending.unwrap().wanted, 90);
        assert_eq!(held(), None);
        w.peer_has(0, 7);
        assert_eq!(held(), None, "index 0 was not wanted");
        w.peer_has(1, 60);
        assert_eq!(held(), Some(20));
        w.peer_has(2, 30);
        assert_eq!(held(), Some(50));
        w.peer_custody(1, CustodyStatus::Stored);
        w.peer_custody(2, CustodyStatus::Mismatch);
        assert_eq!(held(), Some(60));
        w.peer_custody(1, CustodyStatus::Refused);
        assert_eq!(held(), Some(0));
    }
}
