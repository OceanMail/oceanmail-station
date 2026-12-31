//! The running OCP session, for the status API (station #810, desktop #229).
//!
//! `oceanmail-ocp station` writes one small file, [`FILE_NAME`], in the
//! spool's state directory while a session runs: [`REFRESH`] apart, and
//! removed when the session ends and when the daemon starts. It is a display
//! aid, not a record: it is not synced to disk, nothing reads it to decide
//! anything, and custody is only what `custody-*.jsonl` says.
//!
//! The file can outlive its session (a crash, a power cut). So a reader
//! never takes its presence as a running session: [`read`] gives the figures
//! only while the file is fresh, by [`STALE_AFTER_S`].
//!
//! No callsign, address, fingerprint or subject goes in the file.

use crate::ocp::live::{SessionView, SessionWatch};
use crate::ocp::tnc::TxBacklog;
use crate::ocp_session_usage::Side;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The file in the spool's state directory.
pub const FILE_NAME: &str = "live-session.json";

/// How often the daemon writes the file while a session runs.
pub const REFRESH: Duration = Duration::from_secs(10);

/// A file last written this many seconds ago or more, or that far in the
/// future, is stale: whether a session runs is unknown.
pub const STALE_AFTER_S: i64 = 45;

/// The file is far smaller; a larger one is not ours.
const MAX_FILE_BYTES: u64 = 16 * 1024;

/// Item bytes coming in. See [`crate::ocp::live::Receiving`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receiving {
    pub items: u64,
    pub wanted_bytes: u64,
    pub received_bytes: u64,
    /// Seconds since we asked for them.
    pub elapsed_s: u64,
}

/// Item bytes going out. See [`crate::ocp::live::Sending`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sending {
    pub items: u64,
    pub wanted_bytes: u64,
    /// Handed to the modem, which is not yet on air.
    pub handed_to_modem_bytes: u64,
    /// What the peer said it holds; `null` until it says so.
    pub peer_reported_bytes: Option<u64>,
    /// Seconds since the first of them was due.
    pub elapsed_s: u64,
}

/// One state of the session, as in the file and in the status API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSession {
    /// `placed` or `answered`.
    pub side: String,
    pub started_unix: i64,
    pub updated_unix: i64,
    pub phase: String,
    pub receiving: Option<Receiving>,
    pub sending: Option<Sending>,
    /// The modem's own count of bytes it still holds for the peer, the
    /// session's messages included; `null` when it gave none.
    pub modem_backlog_bytes: Option<u64>,
}

impl LiveSession {
    fn new(
        side: Side,
        started_unix: i64,
        now_unix: i64,
        view: SessionView,
        backlog: Option<u64>,
    ) -> Self {
        LiveSession {
            side: side.as_str().to_string(),
            started_unix,
            updated_unix: now_unix,
            phase: view.phase.to_string(),
            receiving: view.receiving.map(|r| Receiving {
                items: r.items,
                wanted_bytes: r.wanted,
                received_bytes: r.received,
                elapsed_s: r.since.elapsed().as_secs(),
            }),
            sending: view.sending.map(|s| Sending {
                items: s.items,
                wanted_bytes: s.wanted,
                handed_to_modem_bytes: s.handed_to_modem,
                peer_reported_bytes: s.peer_reported,
                elapsed_s: s.since.elapsed().as_secs(),
            }),
            modem_backlog_bytes: backlog,
        }
    }
}

/// What the file says about a session now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveState {
    /// No file: the daemon shows no session.
    None,
    /// A session, by a fresh file.
    Running(LiveSession),
    /// A file that is no longer refreshed: whether a session runs is
    /// unknown, so it carries no figures.
    Stale { updated_unix: i64 },
}

/// Read the file in `state_dir`. An error is a fixed text without a path.
pub fn read(state_dir: &Path, now_unix: i64) -> Result<LiveState, &'static str> {
    let file = match std::fs::File::open(state_dir.join(FILE_NAME)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(LiveState::None),
        Err(_) => return Err("the live session file can't be read"),
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "the live session file can't be read")?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err("the live session file is not valid");
    }
    let live: LiveSession =
        serde_json::from_slice(&bytes).map_err(|_| "the live session file is not valid")?;
    // Both ways: a boat's clock can step back when it gets the time.
    if now_unix.abs_diff(live.updated_unix) >= STALE_AFTER_S as u64 {
        return Ok(LiveState::Stale {
            updated_unix: live.updated_unix,
        });
    }
    Ok(LiveState::Running(live))
}

/// Remove a file an earlier run left, and the temporary file a failed
/// rename left beside it. Called when the daemon starts, before any
/// session. A file that is not there is fine.
pub fn clear(state_dir: &Path) -> std::io::Result<()> {
    let file = state_dir.join(FILE_NAME);
    for path in [tmp_path(&file), file] {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// Where [`FILE_NAME`] is written before it is renamed into place.
fn tmp_path(file: &Path) -> PathBuf {
    file.with_extension("json.tmp")
}

struct Writer {
    path: PathBuf,
    side: Side,
    started: Instant,
    watch: SessionWatch,
    backlog: Option<TxBacklog>,
    /// Set once the session ended. Held while the file is written, so no
    /// write can follow the removal.
    ended: Mutex<bool>,
}

impl Writer {
    /// Write the file unless the session ended. `false` when it was not
    /// written.
    fn write(&self) -> bool {
        let ended = self.ended.lock().unwrap_or_else(|e| e.into_inner());
        if *ended {
            return false;
        }
        let now = crate::now_unix();
        // From the time that ran, so a clock set during the session does
        // not leave a start that never was.
        let started = now - i64::try_from(self.started.elapsed().as_secs()).unwrap_or(0);
        let backlog = self.backlog.as_ref().and_then(TxBacklog::bytes);
        let live = LiveSession::new(self.side, started, now, self.watch.view(), backlog);
        // A reader sees the old file or the new one, never half of one.
        let tmp = tmp_path(&self.path);
        let done = serde_json::to_vec(&live)
            .map_err(std::io::Error::other)
            .and_then(|bytes| std::fs::write(&tmp, bytes))
            .and_then(|()| std::fs::rename(&tmp, &self.path));
        // A file it can't refresh goes stale by itself.
        done.is_ok()
    }
}

/// Shows one session for as long as it is held.
pub struct LiveDisplay {
    writer: Arc<Writer>,
    refresh: tokio::task::JoinHandle<()>,
}

impl LiveDisplay {
    /// Show the session `watch` follows, in `state_dir`. Needs a tokio
    /// runtime. `Err` when the first write fails; the session goes on
    /// without a display.
    pub fn start(
        state_dir: &Path,
        side: Side,
        watch: SessionWatch,
        backlog: Option<TxBacklog>,
    ) -> Result<Self, String> {
        let writer = Arc::new(Writer {
            path: state_dir.join(FILE_NAME),
            side,
            started: Instant::now(),
            watch,
            backlog,
            ended: Mutex::new(false),
        });
        if !writer.write() {
            return Err(format!("can't write {}", writer.path.display()));
        }
        let w = writer.clone();
        let refresh = tokio::spawn(async move {
            loop {
                tokio::time::sleep(REFRESH).await;
                // One failed write is no reason to stop: the next may work.
                w.write();
            }
        });
        Ok(LiveDisplay { writer, refresh })
    }
}

impl Drop for LiveDisplay {
    fn drop(&mut self) {
        self.refresh.abort();
        *self.writer.ended.lock().unwrap_or_else(|e| e.into_inner()) = true;
        let _ = std::fs::remove_file(&self.writer.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("oceanmail-live-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn show(d: &Path) -> LiveDisplay {
        LiveDisplay::start(d, Side::Answered, SessionWatch::new(), None).unwrap()
    }

    /// The file is there from the session's start to its end, and a refresh
    /// that was already under way can't bring it back.
    #[tokio::test]
    async fn the_file_lives_as_long_as_the_session() {
        let d = dir("lifetime");
        assert_eq!(read(&d, 1), Ok(LiveState::None));
        let live = show(&d);
        let writer = live.writer.clone();
        let now = crate::now_unix();
        let Ok(LiveState::Running(s)) = read(&d, now) else {
            panic!("{:?}", read(&d, now))
        };
        assert_eq!((s.side.as_str(), s.phase.as_str()), ("answered", "hello"));
        assert_eq!(
            (s.receiving, s.sending, s.modem_backlog_bytes),
            (None, None, None)
        );
        assert!(s.started_unix <= s.updated_unix);
        drop(live);
        assert!(!writer.write(), "the session ended");
        assert_eq!(read(&d, now), Ok(LiveState::None));
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0, "no temp file");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The refresh keeps the file fresh.
    #[tokio::test(start_paused = true)]
    async fn the_file_is_refreshed() {
        let d = dir("refresh");
        let live = show(&d);
        std::fs::remove_file(d.join(FILE_NAME)).unwrap();
        tokio::time::sleep(REFRESH + Duration::from_secs(1)).await;
        assert!(matches!(
            read(&d, crate::now_unix()),
            Ok(LiveState::Running(_))
        ));
        drop(live);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A file nobody refreshes is not a running session, whichever way the
    /// clock moved, and the next daemon start removes it.
    #[tokio::test]
    async fn a_file_left_behind_is_stale() {
        let d = dir("stale");
        let live = show(&d);
        let left = std::fs::read(d.join(FILE_NAME)).unwrap();
        drop(live);
        std::fs::write(d.join(FILE_NAME), &left).unwrap();
        let at = serde_json::from_slice::<LiveSession>(&left)
            .unwrap()
            .updated_unix;
        let stale = Ok(LiveState::Stale { updated_unix: at });
        assert!(matches!(
            read(&d, at + STALE_AFTER_S - 1),
            Ok(LiveState::Running(_))
        ));
        assert_eq!(read(&d, at + STALE_AFTER_S), stale);
        assert_eq!(read(&d, at - STALE_AFTER_S), stale);
        clear(&d).unwrap();
        assert_eq!(read(&d, at), Ok(LiveState::None));
        clear(&d).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Station #834: a temporary file a failed rename left is removed with
    /// the file, alone too, and neither being there is fine.
    #[test]
    fn clear_removes_a_temporary_file_left_behind() {
        let d = dir("tmp-left");
        let tmp = d.join("live-session.json.tmp");
        assert_eq!(tmp, tmp_path(&d.join(FILE_NAME)));
        std::fs::write(&tmp, b"{").unwrap();
        std::fs::write(d.join(FILE_NAME), b"{").unwrap();
        clear(&d).unwrap();
        assert!(!tmp.exists() && !d.join(FILE_NAME).exists());
        std::fs::write(&tmp, b"{").unwrap();
        clear(&d).unwrap();
        assert!(!tmp.exists());
        clear(&d).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Anything else in the file is an error, not "no session".
    #[test]
    fn a_damaged_file_is_an_error() {
        let d = dir("damaged");
        let huge = vec![b' '; MAX_FILE_BYTES as usize + 1];
        for bytes in [&b""[..], b"{}", b"\0\0\0\0", &huge] {
            std::fs::write(d.join(FILE_NAME), bytes).unwrap();
            assert_eq!(read(&d, 1), Err("the live session file is not valid"));
        }
        std::fs::remove_file(d.join(FILE_NAME)).unwrap();
        std::fs::create_dir(d.join(FILE_NAME)).unwrap();
        assert_eq!(read(&d, 1), Err("the live session file can't be read"));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
