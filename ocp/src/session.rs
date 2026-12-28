// SPDX-License-Identifier: AGPL-3.0-only
//! OCP session state machines (spec §4), caller and responder.
//!
//! OCP 0.1 (one way, caller to responder):
//!
//! ```text
//! caller    → HELLO, OFFER
//! responder → HELLO, [CUSTODY for items it already holds], WANT
//! caller    → ITEM ... ITEM, END
//! responder → CUSTODY
//! caller    → BYE
//! ```
//!
//! OCP 0.2 (two way in one call; project issue #42, owner 2026-12-08): both
//! sides send a manifest (OFFER) and a WANT for the items they select, in
//! the same number of radio turnarounds as 0.1. The responder's OFFER is
//! always sent (possibly empty), so a call always pulls the inbound
//! manifest. The receiver of an ITEM stream may send PROGRESS so a long
//! transfer on a poor channel keeps the sender's guard alive.
//!
//! ```text
//! caller    → HELLO, OFFER(c)
//! responder → HELLO, [CUSTODY(c) held], WANT(c), OFFER(r)
//! caller    → [CUSTODY(r) held], WANT(r), ITEM(c) ..., END      ← PROGRESS(c) from responder
//! responder → CUSTODY(c), ITEM(r) ..., END                      ← PROGRESS(r) from caller
//! caller    → CUSTODY(r), BYE
//! ```
//!
//! Received ITEM bytes are written to the store as they arrive, not per
//! whole ITEM message, so a dropped link loses only bytes still in flight
//! (cheaper resume; receiver-local, no wire change, applies to 0.1 too).
//!
//! Both sides run over any ordered, reliable byte stream (Mercury ARQ
//! session, a TCP link in gateway mode, or a pipe in tests). There is no
//! retransmission, windowing or per-message acknowledgement here: in-session
//! reliability belongs to the link (ADR-014 rule 2). Guard timers only end a
//! stuck session; they never cause a resend.
//!
//! Checks beyond the Python prototype (the prototype has none of them yet):
//! - band refusal: a HELLO or OFFER entry for a band the responder does not
//!   accept is answered with ERROR 3 and the session closes;
//! - bounds: WANT/ITEM/CUSTODY indices are checked against the OFFER, and
//!   ranges/offsets against the item size; a violation is answered with
//!   ERROR 4 (malformed) and the session closes;
//! - in 0.1 an unknown message type is an error (spec §2): ERROR 4.
//!
//! OCP 0.3 (ADR-026, station #310) is 0.2 with peer authentication. Each
//! HELLO carries a key id, an ephemeral key and a Noise KK handshake tag
//! ([`wire::HelloAuth`], [`super::auth`]); after the two HELLOs every
//! message except ERROR is followed by a 16-byte tag. A bad tag ends the
//! session with ERROR 5, an unknown or expired peer key with ERROR 6, and
//! nothing is retried. The responder treats the caller's OFFER as
//! unauthenticated until the caller's first tagged message verifies: until
//! then it makes no durable change for the OFFER. It still answers it
//! (CUSTODY for items it already holds, read-only, refusals and WANT), but
//! those records reach [`ResponderReport::custody_given`] only once the
//! OFFER is authenticated. Items it could settle only by writing (all bytes
//! held, zero length, or a held item without recorded metadata) are settled
//! in its final CUSTODY. A [`ResponderConfig::peer`] binds authentication to
//! the station being served (ERROR 6 for a HELLO naming another), and an
//! [`Admit`] callback must hold back what it persists until the report says
//! the peer authenticated.
//! A 0.3 ITEM is checked before its bytes reach the store, so it is read
//! whole instead of streamed (at most [`wire::MAX_BODY`] bytes).

use super::auth::{CallerHandshake, HandshakeMessage, ResponderHandshake, Transport};
use super::keydir::LabKeys;
use super::store::ItemStore;
use super::wire::{
    self, CustodyStatus, Fingerprint, Hello, HelloAuth, OfferEntry, Range, Version, WantEntry,
};
use crate::live::SessionWatch;
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::Instant,
};

/// Default session guard, as `ocp.py --guard-s`.
pub const DEFAULT_GUARD: Duration = Duration::from_secs(900);

/// Band that Band 2 sealing applies to (ADR-009).
const PERSONAL_BAND: u8 = 2;

// --- peer authentication policy (ADR-026 §4-§6, station #311) ------------------

/// First OCP version whose HELLO carries the ADR-026 handshake
/// ([`wire::V0_3`]).
pub const AUTH_VERSION: Version = wire::V0_3;

/// The versions a side lists in its HELLO: its configured versions, without
/// 0.3 and later unless it can authenticate. A side that lists 0.3 must send
/// the handshake fields, or a 0.3 peer ends the session (ADR-026 §4).
fn listed_versions(versions: &[Version], can_auth: bool) -> Vec<Version> {
    versions
        .iter()
        .copied()
        .filter(|v| can_auth || *v < AUTH_VERSION)
        .collect()
}

/// Seconds since the Unix epoch, for link-key expiry.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Deployment setting `peer_auth` (ADR-026 §4).
///
/// A side lists 0.3 only when it has link keys ([`LabKeys`]) and the
/// setting is not `off`; a caller also needs the expected peer
/// ([`CallerConfig::peer`]) and a valid key for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerAuth {
    /// Lab and simulator only: send no ephemeral, run no check.
    Off,
    /// Authenticate when both HELLOs list 0.3; otherwise a 0.2 session
    /// marked unauthenticated. Lab mail only. Default until the S0 cost run
    /// (station #312).
    #[default]
    Prefer,
    /// Refuse any session that does not authenticate: ERROR 1 and close.
    /// Required before any non-lab mail moves over OCP.
    Require,
}

impl std::str::FromStr for PeerAuth {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "off" => Ok(PeerAuth::Off),
            "prefer" => Ok(PeerAuth::Prefer),
            "require" => Ok(PeerAuth::Require),
            other => Err(format!(
                "peer_auth {other:?}: expected off, prefer or require"
            )),
        }
    }
}

impl fmt::Display for PeerAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PeerAuth::Off => "off",
            PeerAuth::Prefer => "prefer",
            PeerAuth::Require => "require",
        })
    }
}

/// What a session proved about its peer, as written into custody records
/// (ADR-026 §6): `authenticated(<key id>)` or `unauthenticated`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PeerAuthStatus {
    /// The 0.3 handshake verified the peer's link key.
    Authenticated {
        /// Key id of the peer's verified link key (ADR-026 §7).
        key_id: String,
    },
    /// No authentication: a 0.1 or 0.2 session, or a 0.3 session that ended
    /// before the peer was verified.
    #[default]
    Unauthenticated,
}

impl fmt::Display for PeerAuthStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PeerAuthStatus::Authenticated { key_id } => write!(f, "authenticated({key_id})"),
            PeerAuthStatus::Unauthenticated => f.write_str("unauthenticated"),
        }
    }
}

impl Serialize for PeerAuthStatus {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl PeerAuthStatus {
    /// Read the `peer_auth` field of a custody record. A record written
    /// before station #311, or one whose field does not parse, reads as
    /// unauthenticated: the trail never claims a check it cannot show.
    pub fn from_record(rec: &serde_json::Value) -> Self {
        rec.get("peer_auth")
            .and_then(|v| v.as_str())
            .and_then(|s| s.strip_prefix("authenticated("))
            .and_then(|s| s.strip_suffix(')'))
            .filter(|id| !id.is_empty() && !id.contains(['(', ')']))
            .map(|id| PeerAuthStatus::Authenticated {
                key_id: id.to_string(),
            })
            .unwrap_or(PeerAuthStatus::Unauthenticated)
    }

    /// Status wording for a custody step (ADR-026 §6): "custody accepted by
    /// WKRP (authenticated)" or "custody accepted by a peer claiming WKRP
    /// (not authenticated)".
    pub fn custody_accepted_by(&self, peer: &str) -> String {
        match self {
            PeerAuthStatus::Authenticated { .. } => {
                format!("custody accepted by {peer} (authenticated)")
            }
            PeerAuthStatus::Unauthenticated => {
                format!("custody accepted by a peer claiming {peer} (not authenticated)")
            }
        }
    }
}

/// `peer_auth` check after version negotiation: under `require` a session
/// below [`AUTH_VERSION`] is refused with ERROR 1, before the sealing and
/// band checks (it is a version refusal: nothing both sides accept).
fn check_peer_auth(policy: PeerAuth, v: Version) -> Result<(), (u8, &'static str)> {
    if policy == PeerAuth::Require && v < AUTH_VERSION {
        return Err((
            wire::ERR_NO_COMMON_VERSION,
            "peer_auth require: peer does not authenticate",
        ));
    }
    Ok(())
}

/// The ERROR 1 reason a key-pinned side sends (Q40). It goes to a peer that
/// has not authenticated, so it says nothing about which keys are held
/// (station #397): the key-file hint is only in the local report.
pub const KEY_PINNED_WIRE_REASON: &str = "peer_auth prefer: peer must authenticate (0.3)";

/// Key-pinned refusal (owner-confirmed Q40, ADR-026 §4): a side that lists
/// 0.3 and holds a valid link key for the peer refuses a session negotiated
/// below 0.3 under `prefer` too, on every band, as `require` would (ERROR 1,
/// nothing moves). It closes the downgrade where 0.3 is stripped from both
/// HELLOs. `None` when the session may go on; otherwise the local note,
/// which names the key file. The wire gets [`KEY_PINNED_WIRE_REASON`].
fn check_key_pinned(pinned: Option<&str>, v: Version) -> Option<String> {
    let station = pinned.filter(|_| v < AUTH_VERSION)?;
    Some(format!(
        "link key held for {station} ({station}.pub), peer does not authenticate; \
         remove that key file if {station} no longer runs OCP 0.3"
    ))
}

// --- link progress -------------------------------------------------------------

/// Last time the link itself showed progress (for Mercury: the peer's ARQ
/// confirmed bytes, seen as a falling `BUFFER` on the TNC control port).
///
/// Station PR #46 semantics: the caller's guard ends a session only when it
/// has seen **neither** a peer message **nor** link progress for the guard
/// period. During a long ITEM stream the peer sends nothing until CUSTODY,
/// so a guard on peer messages alone would cut slow but healthy links.
/// Nothing of this goes on the wire.
#[derive(Clone, Default)]
pub struct LinkProgress(Arc<Mutex<Option<Instant>>>);

impl LinkProgress {
    /// A tracker with no progress seen yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record link progress now. The TNC side calls this when the peer's
    /// ARQ confirms bytes.
    pub fn mark(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    /// When progress was last marked; `None` if never.
    pub fn last(&self) -> Option<Instant> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Signals from the link that a session uses besides the data bytes.
#[derive(Clone, Default)]
pub struct LinkSignals {
    /// Marked whenever the peer's ARQ confirms bytes (caller guard).
    pub progress: Option<LinkProgress>,
    /// Becomes `true` when the link reports it is gone (Mercury
    /// `DISCONNECTED`). The session then ends with `LinkClosed`; partial
    /// items and custody already recorded are kept.
    pub lost: Option<tokio::sync::watch::Receiver<bool>>,
    /// Becomes `true` when the Station's scheduler takes the link back
    /// (station #667). The session then ends with `Preempted`: partial
    /// items and custody are kept exactly as for `LinkClosed` (OCP-1,
    /// OCP-2), but the end says the link did not fail.
    pub preempt: Option<tokio::sync::watch::Receiver<bool>>,
    /// Our own TX time from the TNC's PTT lines (station #713), read when
    /// the session ends into the report's `tx_ms` and `ptt_keydowns`.
    pub ptt: Option<crate::tnc::PttMeter>,
    /// Kept up to date with what the session is doing, for a display
    /// (station #810).
    pub watch: Option<SessionWatch>,
}

/// Our own transmit time on the link (station #713): the summed `PTT ON` to
/// `PTT OFF` intervals the TNC reported, and how many keydowns that was.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TxTime {
    /// Milliseconds keyed; `None` when the TNC sent no PTT line on this
    /// control connection (an older Mercury, another TNC, or no TNC).
    pub tx_ms: Option<u64>,
    /// Keydowns seen: `PTT ON` lines, plus `PTT OFF` lines whose `PTT ON`
    /// was lost.
    pub keydowns: u32,
}

impl TxTime {
    /// The TX time of the session on `link` (taken when it started);
    /// `TxTime::default()` without a PTT meter.
    fn of(ptt: &Option<(crate::tnc::PttMeter, u64)>) -> Self {
        ptt.as_ref()
            .map(|(m, link)| m.tx_time_on(*link))
            .unwrap_or_default()
    }
}

async fn lost_wait(lost: Option<tokio::sync::watch::Receiver<bool>>) {
    match lost {
        Some(mut rx) => {
            if rx.wait_for(|v| *v).await.is_err() {
                // sender gone without a disconnect: never fires
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

// --- outcomes ----------------------------------------------------------------

/// How a session ended. Only [`SessionEnd::Complete`] means the full
/// exchange ran; custody is reported per item regardless.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionEnd {
    /// Every step of the exchange ran (some items may still lack custody).
    Complete,
    /// The peer sent ERROR.
    PeerError {
        /// The ERROR code (spec §3).
        code: u8,
        /// The peer's reason text.
        reason: String,
    },
    /// We sent ERROR and closed.
    SentError {
        /// The ERROR code we sent (spec §3).
        code: u8,
        /// The reason text we sent.
        reason: String,
    },
    /// The link closed mid-session (Mercury `DISCONNECTED`, a closed,
    /// broken or reset stream, or [`LinkSignals::lost`]). Partial items are
    /// kept.
    LinkClosed {
        /// The phase the session was in: `hello`, `offer`, `want`, `items`,
        /// `custody`, `return-items`, `return-custody` or `bye` (a caller
        /// has no `offer`, `return-custody` or `bye` phase).
        phase: &'static str,
    },
    /// The guard timer ended a stuck session: no peer message and no link
    /// progress for the guard period.
    GuardTimeout {
        /// The phase the session was in, as for `LinkClosed`.
        phase: &'static str,
    },
    /// The Station's scheduler interrupted the session
    /// ([`LinkSignals::preempt`]). Partial items are kept, as for
    /// `LinkClosed`; it is not a link failure (station #667).
    Preempted {
        /// The phase the session was in, as for `LinkClosed`.
        phase: &'static str,
    },
    /// Local I/O failure: the store, or a link error other than a broken
    /// pipe or a reset (those are `LinkClosed`).
    Io {
        /// The error text.
        detail: String,
    },
}

/// One custody record a receiver gave for an offered item. Custody is only
/// ever given for a whole item: `Stored` means it is verified and durable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CustodyEvent {
    /// The item's index in the peer's OFFER.
    pub index: u64,
    /// The item's fingerprint (first 16 bytes of its SHA-256), in hex.
    pub fp: String,
    /// The item's size in bytes, as offered.
    pub size: u64,
    /// The custody status given.
    pub status: CustodyStatus,
    /// Already held complete before this session (spec §4: repairs a custody
    /// slip lost in a broken session).
    pub repeat: bool,
}

/// What a responder session did, returned by [`respond`] and
/// [`respond_exchange`] however the session ended.
#[derive(Debug, Clone, Serialize)]
pub struct ResponderReport {
    /// The caller's station name from its HELLO; `None` if no HELLO arrived.
    pub peer_station: Option<String>,
    /// The band in the caller's HELLO; `None` if no HELLO arrived.
    pub peer_band: Option<u8>,
    /// The negotiated OCP version (major, minor); `None` if none was agreed.
    pub version: Option<(u8, u8)>,
    /// What this session proved about the peer (ADR-026 §6). Goes into
    /// every custody record of the session.
    pub peer_auth: PeerAuthStatus,
    /// Items in the caller's OFFER.
    pub offered: usize,
    /// Items we wanted from that OFFER (not held complete, selected and
    /// admitted).
    pub wanted: usize,
    /// Custody records this responder sent, in order. At 0.3 the records
    /// sent before the OFFER was authenticated are left out when the
    /// session ends before it is (they may answer a replay).
    pub custody_given: Vec<CustodyEvent>,
    /// Offered items left unwanted by the selection policy (they stay
    /// queued at the sender; no custody record).
    pub declined: usize,
    /// 0.2: our outbound items offered back to the caller (by index into
    /// the outbound list given to [`respond_exchange`]).
    pub outbound_offered: Vec<usize>,
    /// 0.2: custody the caller recorded for our outbound items, by index
    /// into the outbound list; `None` = no record, offer again next call.
    pub outbound_custody: Vec<Option<CustodyStatus>>,
    /// Custody received for our OFFER, by OFFER index (mapped onto
    /// `outbound_custody` when the session ends).
    #[serde(skip)]
    back_custody: Vec<Option<CustodyStatus>>,
    /// Item bytes we framed into ITEM messages (0.2 return direction).
    pub item_bytes_sent: u64,
    /// Item bytes written to our store from the peer's ITEMs this session,
    /// whole items or not (station #667).
    pub item_bytes_received: u64,
    /// `item_bytes_sent` per item, by fingerprint in hex (station #788).
    pub item_bytes_sent_by_fp: BTreeMap<String, u64>,
    /// `item_bytes_received` per item, by fingerprint in hex (station #788).
    pub item_bytes_received_by_fp: BTreeMap<String, u64>,
    /// Changes of message direction this side saw: each run of messages
    /// sent, or received, in a row counts one (station #667). See
    /// [`CallerReport::turns`].
    pub turns: u64,
    /// PROGRESS messages received (0.2 return direction). Diagnostics only,
    /// never custody.
    pub progress_received: u64,
    /// PROGRESS messages sent while receiving the caller's items.
    pub progress_sent: u64,
    /// (phase, ms since session start): when each phase began, plus "end".
    /// Wall-clock time, not time on air.
    pub timeline: Vec<(&'static str, u64)>,
    /// Our own time on air in this attempt, in ms, summed from the TNC's
    /// `PTT ON` / `PTT OFF` lines (station #713). It counts from the
    /// attempt's start, not from `CONNECTED`: a caller's CALL keydowns and a
    /// responder's ACCEPT are in it. A keydown still open at `DISCONNECTED`
    /// or at the session's end is closed there. `None`: the TNC sent no PTT
    /// line on this control connection. `Some(0)` with no keydowns: a
    /// working PTT feed that never keyed. Two limits, not corrected for:
    /// times are when the host read the lines, after Mercury's async queue
    /// (about 0.3 % low in S0), and a PTT line can be lost (see
    /// `ptt_keydowns`).
    pub tx_ms: Option<u64>,
    /// Keydowns in `tx_ms`: `PTT ON` lines, plus any `PTT OFF` whose `PTT
    /// ON` was lost (it adds no time; nothing is guessed).
    pub ptt_keydowns: u32,
    /// How the session ended.
    pub end: SessionEnd,
}

/// What a caller session did, returned by [`call`] and [`call_exchange`]
/// however the session ended.
#[derive(Debug, Clone, Serialize)]
pub struct CallerReport {
    /// The responder's station name from its HELLO; `None` if no HELLO
    /// arrived.
    pub peer_station: Option<String>,
    /// The negotiated OCP version (major, minor); `None` if none was agreed.
    pub version: Option<(u8, u8)>,
    /// What this session proved about the peer (ADR-026 §6).
    pub peer_auth: PeerAuthStatus,
    /// Custody status per offered item, by OFFER index; `None` = no record,
    /// the item stays queued and is offered again next session.
    pub custody: Vec<Option<CustodyStatus>>,
    /// Item bytes framed into ITEM messages this session.
    pub item_bytes_sent: u64,
    /// Item bytes written to our store from the responder's ITEMs this
    /// session (0.2 return direction), whole items or not (station #667).
    pub item_bytes_received: u64,
    /// `item_bytes_sent` per item, by fingerprint in hex (station #788).
    pub item_bytes_sent_by_fp: BTreeMap<String, u64>,
    /// `item_bytes_received` per item, by fingerprint in hex (station #788).
    pub item_bytes_received_by_fp: BTreeMap<String, u64>,
    /// Runs of messages in one direction, as this side saw them (station
    /// #667): the first message sent or received starts one, and so does
    /// every change of direction. On a half-duplex link each run is at most
    /// one radio turn; it is not Mercury's own ARQ turns, so it can differ
    /// from the S0 count taken from the TNC transcripts (gate OCP-5). A
    /// PROGRESS sent while receiving ITEMs is a run of its own here.
    pub turns: u64,
    /// Latest PROGRESS per offered item (bytes the peer holds durably);
    /// diagnostics only, never custody.
    pub peer_progress: Vec<Option<u64>>,
    /// 0.2: the responder's OFFER size, how many we wanted, and how many
    /// the selection policy left for later.
    pub peer_offered: usize,
    /// 0.2: items we wanted from the responder's OFFER.
    pub wanted_from_peer: usize,
    /// 0.2: items in the responder's OFFER that the selection policy left
    /// for later (no custody record; they stay queued there).
    pub declined: usize,
    /// 0.2: custody records we gave for the responder's items.
    pub custody_given: Vec<CustodyEvent>,
    /// PROGRESS messages received for our items. Diagnostics only, never
    /// custody (see `peer_progress`).
    pub progress_received: u64,
    /// 0.2: PROGRESS messages sent while receiving the responder's items.
    pub progress_sent: u64,
    /// (phase, ms since session start): when each phase began, plus "end".
    /// Wall-clock time, not time on air.
    pub timeline: Vec<(&'static str, u64)>,
    /// Our own time on air in this attempt, in ms, summed from the TNC's
    /// `PTT ON` / `PTT OFF` lines (station #713). It counts from the
    /// attempt's start, not from `CONNECTED`: a caller's CALL keydowns and a
    /// responder's ACCEPT are in it. A keydown still open at `DISCONNECTED`
    /// or at the session's end is closed there. `None`: the TNC sent no PTT
    /// line on this control connection. `Some(0)` with no keydowns: a
    /// working PTT feed that never keyed. Two limits, not corrected for:
    /// times are when the host read the lines, after Mercury's async queue
    /// (about 0.3 % low in S0), and a PTT line can be lost (see
    /// `ptt_keydowns`).
    pub tx_ms: Option<u64>,
    /// Keydowns in `tx_ms`: `PTT ON` lines, plus any `PTT OFF` whose `PTT
    /// ON` was lost (it adds no time; nothing is guessed).
    pub ptt_keydowns: u32,
    /// How the session ended.
    pub end: SessionEnd,
}

impl CallerReport {
    /// Whether every offered item got CUSTODY 0 (stored). True for an
    /// empty offer.
    pub fn all_stored(&self) -> bool {
        self.custody
            .iter()
            .all(|c| *c == Some(CustodyStatus::Stored))
    }
}

impl fmt::Display for SessionEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionEnd::Complete => write!(f, "complete"),
            SessionEnd::PeerError { code, reason } => write!(f, "peer ERROR {code} {reason:?}"),
            SessionEnd::SentError { code, reason } => write!(f, "sent ERROR {code} {reason:?}"),
            SessionEnd::LinkClosed { phase } => write!(f, "link closed in phase {phase}"),
            SessionEnd::GuardTimeout { phase } => write!(f, "guard timeout in phase {phase}"),
            SessionEnd::Preempted { phase } => {
                write!(f, "preempted by the scheduler in phase {phase}")
            }
            SessionEnd::Io { detail } => write!(f, "I/O: {detail}"),
        }
    }
}

fn hex(fp: &Fingerprint) -> String {
    fp.iter().map(|b| format!("{b:02x}")).collect()
}

// --- shared I/O helpers ---------------------------------------------------------

/// Internal early exit: the session ends with this outcome.
struct Stop(SessionEnd);

type Step<T> = Result<T, Stop>;

struct Link<R, W> {
    r: R,
    w: W,
    /// Negotiated version; 0.1 until both HELLOs are seen.
    version: Version,
    /// Bytes read from the peer while we were writing (see [`Link::send`]);
    /// every read takes these first.
    rx_buf: std::collections::VecDeque<u8>,
    last_rx: Arc<Mutex<Instant>>,
    last_tx: Instant,
    phase: Arc<Mutex<&'static str>>,
    started: Instant,
    /// (phase, milliseconds since session start) for each phase entered.
    timeline: Vec<(&'static str, u64)>,
    /// 0.3: per-direction keys after the handshake. While set, every message
    /// except ERROR is sent and received with a tag after it.
    auth: Option<Transport>,
    /// Type and length bytes of the message being received, exactly as they
    /// came off the link (a 0.3 tag covers them).
    head: Vec<u8>,
    /// Item bytes written to the store from the peer's ITEMs (station #667).
    item_bytes_received: u64,
    /// The same, per item fingerprint in hex (station #788).
    item_bytes_received_by_fp: BTreeMap<String, u64>,
    /// Runs of messages in one direction (station #667): `last_dir` is the
    /// direction of the last message, `true` for sent.
    turns: u64,
    last_dir: Option<bool>,
    /// The live view a display reads (station #810).
    watch: SessionWatch,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Link<R, W> {
    fn new(r: R, w: W, watch: Option<SessionWatch>) -> Self {
        Self {
            r,
            w,
            version: wire::V0_1,
            rx_buf: std::collections::VecDeque::new(),
            last_rx: Arc::new(Mutex::new(Instant::now())),
            last_tx: Instant::now(),
            phase: Arc::new(Mutex::new("hello")),
            started: Instant::now(),
            timeline: vec![("hello", 0)],
            auth: None,
            head: Vec::with_capacity(11),
            item_bytes_received: 0,
            item_bytes_received_by_fp: BTreeMap::new(),
            turns: 0,
            last_dir: None,
            watch: watch.unwrap_or_default(),
        }
    }

    /// Count a turn when a message goes the other way from the last one.
    fn note_dir(&mut self, sent: bool) {
        if self.last_dir != Some(sent) {
            self.turns += 1;
            self.last_dir = Some(sent);
        }
    }

    /// 0.3: `frame` followed by its tag; unchanged before the handshake or
    /// below 0.3. Frames must be sealed in the order they are sent.
    async fn seal(&mut self, mut frame: Vec<u8>) -> Step<Vec<u8>> {
        let Some(t) = self.auth.as_mut() else {
            return Ok(frame);
        };
        match t.tag(&frame) {
            Ok(tag) => {
                frame.extend_from_slice(&tag);
                Ok(frame)
            }
            Err(e) => Err(self.fail(wire::ERR_AUTH_FAILED, &e.to_string()).await),
        }
    }

    /// 0.3: read the tag after the message just received (`self.head` and
    /// `body`) and check it. ERROR carries no tag.
    async fn check_tag(&mut self, t: u8, body: &[u8]) -> Step<()> {
        if self.auth.is_none() || t == wire::ERROR {
            return Ok(());
        }
        let mut tag = [0u8; wire::TAG_LEN];
        if !self.read_exact_or_eof(&mut tag).await? {
            return Err(self.eof());
        }
        let mut msg = Vec::with_capacity(self.head.len() + body.len());
        msg.extend_from_slice(&self.head);
        msg.extend_from_slice(body);
        let ok = self
            .auth
            .as_mut()
            .is_some_and(|a| a.verify(&msg, &tag).is_ok());
        if ok {
            Ok(())
        } else {
            Err(self.fail(wire::ERR_AUTH_FAILED, "bad message tag").await)
        }
    }

    fn set_phase(&mut self, p: &'static str) {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner()) = p;
        self.watch.phase(p);
        self.mark(p);
    }

    /// Record a timeline point (diagnostics only; nothing goes on the wire).
    fn mark(&mut self, what: &'static str) {
        self.timeline
            .push((what, self.started.elapsed().as_millis() as u64));
    }

    fn phase(&self) -> &'static str {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn touch_rx(&self) {
        *self.last_rx.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    fn eof(&self) -> Stop {
        Stop(SessionEnd::LinkClosed {
            phase: self.phase(),
        })
    }

    /// Fill `buf` from the link; `false` when the link closed first.
    /// Some bytes from the link, taking bytes drained during a send first.
    async fn read_some(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !self.rx_buf.is_empty() {
            let n = buf.len().min(self.rx_buf.len());
            for (d, s) in buf.iter_mut().zip(self.rx_buf.drain(..n)) {
                *d = s;
            }
            return Ok(n);
        }
        self.r.read(buf).await
    }

    async fn read_exact_or_eof(&mut self, buf: &mut [u8]) -> Step<bool> {
        let mut got = 0;
        while got < buf.len() {
            let n = match self.read_some(&mut buf[got..]).await {
                Ok(n) => n,
                Err(e) => return Err(self.io_stop(e)),
            };
            if n == 0 {
                return Ok(false);
            }
            got += n;
            self.touch_rx();
        }
        Ok(true)
    }

    /// One varint from the link; returns (value, bytes read).
    async fn read_varint(&mut self) -> Step<(u64, u64)> {
        let mut v: u64 = 0;
        let mut shift = 0u32;
        let mut n = 0u64;
        loop {
            let mut c = [0u8; 1];
            if !self.read_exact_or_eof(&mut c).await? {
                return Err(self.eof());
            }
            n += 1;
            self.head.push(c[0]);
            let low = u64::from(c[0] & 0x7f);
            if shift == 63 && low > 1 {
                return Err(self.fail(wire::ERR_MALFORMED, "malformed frame").await);
            }
            v |= low << shift;
            if c[0] & 0x80 == 0 {
                return Ok((v, n));
            }
            shift += 7;
            if shift > 63 {
                return Err(self.fail(wire::ERR_MALFORMED, "malformed frame").await);
            }
        }
    }

    /// Message type and body length. EOF → LinkClosed; an oversized length
    /// → ERROR 4; a type the negotiated version does not define → ERROR 4.
    async fn recv_head(&mut self) -> Step<(u8, u64)> {
        let mut t = [0u8; 1];
        if !self.read_exact_or_eof(&mut t).await? {
            return Err(self.eof());
        }
        self.head.clear();
        self.head.push(t[0]);
        self.note_dir(false);
        let (len, _) = self.read_varint().await?;
        if len > wire::MAX_BODY as u64 {
            return Err(self.fail(wire::ERR_MALFORMED, "malformed frame").await);
        }
        if !wire::is_known_type(t[0], self.version) {
            return Err(self.fail(wire::ERR_MALFORMED, "unknown message type").await);
        }
        Ok((t[0], len))
    }

    async fn recv_body(&mut self, len: u64) -> Step<Vec<u8>> {
        let mut body = vec![0u8; len as usize];
        if !self.read_exact_or_eof(&mut body).await? {
            return Err(self.eof());
        }
        Ok(body)
    }

    /// Next whole message; at 0.3 after the handshake, its tag checked.
    async fn recv(&mut self) -> Step<(u8, Vec<u8>)> {
        let (t, len) = self.recv_head().await?;
        let body = self.recv_body(len).await?;
        self.check_tag(t, &body).await?;
        Ok((t, body))
    }

    /// The message just received by [`Link::recv`], as framed on the link.
    fn framed(&self, body: &[u8]) -> Vec<u8> {
        let mut f = self.head.clone();
        f.extend_from_slice(body);
        f
    }

    /// Write `bytes`, reading the peer's bytes into `rx_buf` meanwhile, so a
    /// peer that writes while we write (PROGRESS during an ITEM stream) can
    /// never block on a full reverse buffer and stall both sides.
    async fn send(&mut self, bytes: &[u8]) -> Step<()> {
        enum Ev {
            W(std::io::Result<usize>),
            R(std::io::Result<usize>),
        }
        const RX_BUF_MAX: usize = 1 << 20;
        let mut off = 0;
        let mut tmp = [0u8; 1024];
        let mut rx_open = true;
        if !bytes.is_empty() {
            self.note_dir(true);
        }
        while off < bytes.len() {
            let can_read = rx_open && self.rx_buf.len() < RX_BUF_MAX;
            let ev = tokio::select! {
                r = self.w.write(&bytes[off..]) => Ev::W(r),
                r = self.r.read(&mut tmp), if can_read => Ev::R(r),
            };
            match ev {
                Ev::W(Ok(0)) => return Err(self.io_stop(std::io::ErrorKind::WriteZero.into())),
                Ev::W(Ok(n)) => off += n,
                Ev::W(Err(e)) => return Err(self.io_stop(e)),
                // EOF or a read error: stop draining; the next recv sees it.
                Ev::R(Ok(0)) | Ev::R(Err(_)) => rx_open = false,
                Ev::R(Ok(n)) => {
                    self.rx_buf.extend(&tmp[..n]);
                    self.touch_rx();
                }
            }
        }
        self.last_tx = Instant::now();
        Ok(())
    }

    async fn flush(&mut self) -> Step<()> {
        self.w.flush().await.map_err(|e| self.io_stop(e))
    }

    fn io_stop(&self, e: std::io::Error) -> Stop {
        if matches!(
            e.kind(),
            std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
        ) {
            Stop(SessionEnd::LinkClosed {
                phase: self.phase(),
            })
        } else {
            Stop(SessionEnd::Io {
                detail: e.to_string(),
            })
        }
    }

    /// Send ERROR and end the session. The stream itself is not shut down
    /// here: over Mercury the TNC adapter owns teardown (DISCONNECT after
    /// the TX buffer drains), as in the Python adapter.
    async fn fail(&mut self, code: u8, reason: &str) -> Stop {
        self.note_dir(true);
        let _ = self.w.write_all(&wire::encode_error(code, reason)).await;
        let _ = self.w.flush().await;
        Stop(SessionEnd::SentError {
            code,
            reason: reason.to_string(),
        })
    }

    /// [`Self::fail`] with `wire` on the wire and a longer reason, `wire`
    /// followed by `local`, kept only in this side's report (and so its
    /// log). For detail the peer must not learn (station #397).
    async fn fail_noting(&mut self, code: u8, wire: &str, local: &str) -> Stop {
        self.note_dir(true);
        let _ = self.w.write_all(&wire::encode_error(code, wire)).await;
        let _ = self.w.flush().await;
        Stop(SessionEnd::SentError {
            code,
            reason: format!("{wire}; {local}"),
        })
    }

    async fn close(&mut self) {
        let _ = self.w.flush().await;
    }
}

fn peer_error(body: &[u8]) -> Stop {
    let (code, reason) = wire::decode_error(body).unwrap_or((0, String::new()));
    Stop(SessionEnd::PeerError { code, reason })
}

/// Common HELLO checks for both roles: version, then sealing (spec §4).
fn check_hello(
    ours: &[Version],
    sealing: bool,
    policy: PeerAuth,
    peer: &Hello,
) -> Result<Version, (u8, &'static str)> {
    let v = wire::common_version(ours, &peer.versions)
        .ok_or((wire::ERR_NO_COMMON_VERSION, "no common version"))?;
    check_peer_auth(policy, v)?;
    if peer.sealing != sealing {
        return Err((wire::ERR_SEALING_MISMATCH, "sealing mismatch"));
    }
    Ok(v)
}

// --- selection and planning ------------------------------------------------------

/// Default interval between PROGRESS messages while receiving (0.2): a
/// third of the default guard, so a healthy slow transfer refreshes the
/// sender's guard at least twice per guard period.
pub const DEFAULT_PROGRESS_EVERY: Duration = Duration::from_secs(300);

/// Which offered items to want in this call. ADR-016: a user approves mail
/// before it crosses the grid; an item not (yet) approved is simply not
/// wanted, gets no custody record and stays on offer for a later call.
/// Items already held complete always get their custody record, whatever
/// this returns (that repairs a lost custody slip and moves no bytes).
pub type Select<'a> = &'a (dyn Fn(&OfferEntry) -> bool + Send + Sync);

/// Selection policy that wants every offered item (the 0.1 behaviour).
pub fn want_all(_: &OfferEntry) -> bool {
    true
}

/// Receiver admission check (station #187): called once for each item
/// `select` would want, in offer order, just before it is wanted. `false`
/// refuses it: CUSTODY 2, not wanted, nothing written for it. The caller
/// keeps any running totals (several items in one OFFER add up) and the
/// reason. Items already held complete never reach it.
///
/// A 0.3 responder calls it before the OFFER is authenticated (the OFFER
/// may be a replay, ADR-026 §2): anything it persists must wait until the
/// report says [`PeerAuthStatus::Authenticated`], or be dropped.
pub type Admit<'a> = &'a (dyn Fn(&OfferEntry) -> bool + Send + Sync);

/// Receiver content check (station #270): called with the bytes of an item
/// that has just arrived complete and fingerprint-verified, before its
/// custody record is chosen. `false` refuses it: CUSTODY 2, and the bytes
/// are discarded, so the sender keeps its copy and can retry or bounce. A
/// Station uses it to refuse an item it could never deliver (for example an
/// unknown mail-item version) instead of giving CUSTODY 0 and setting it
/// aside later. Items already held complete are not checked again, and a
/// relay that forwards items it does not read sets none.
pub type Check<'a> = &'a (dyn Fn(&OfferEntry, &[u8]) -> bool + Send + Sync);

/// Where received items go, and which offered items to take.
#[derive(Clone, Copy)]
pub struct Inbox<'a> {
    /// The store received items are written to.
    pub store: &'a ItemStore,
    /// Which offered items to want ([`Select`]).
    pub select: Select<'a>,
    /// `None` admits every selected item (no limits).
    pub admit: Option<Admit<'a>>,
    /// `None` keeps every verified item (no content check).
    pub check: Option<Check<'a>>,
}

impl<'a> Inbox<'a> {
    /// Want every offered item into `store`, with no admission or content
    /// check.
    pub fn all(store: &'a ItemStore) -> Self {
        Self {
            store,
            select: &want_all,
            admit: None,
            check: None,
        }
    }

    /// As `all`, with an admission check (station #187).
    pub fn admitting(store: &'a ItemStore, admit: Admit<'a>) -> Self {
        Self {
            admit: Some(admit),
            ..Self::all(store)
        }
    }

    /// This inbox with a content check (station #270).
    pub fn checking(self, check: Check<'a>) -> Self {
        Self {
            check: Some(check),
            ..self
        }
    }
}

/// The receiving side's answer to one OFFER.
#[derive(Default)]
struct Plan {
    /// Records settled without a transfer: (index, status, repeat).
    initial: Vec<(u64, CustodyStatus, bool)>,
    wants: Vec<WantEntry>,
    /// index → next expected offset, for wanted items.
    expect: HashMap<u64, u64>,
    /// first index of a fingerprint → later duplicate indices.
    followers: HashMap<u64, Vec<u64>>,
    declined: usize,
    /// 0.3 responder: items it could settle without a transfer (every byte
    /// held but not verified, or zero length), left until the OFFER is
    /// authenticated ([`settle_deferred`]). Not wanted, no early record.
    deferred: Vec<u64>,
}

/// Decide per offered item: already held, refused, wanted from an offset,
/// or left for later by `select` (spec §4).
///
/// `defer` (0.3 responder, OFFER not yet authenticated): settling an item
/// that needs no transfer would be a durable change for the OFFER
/// (ADR-026 §2), so such items go to [`Plan::deferred`] instead. That covers
/// every byte held but not verified, a zero-length item, and a held item
/// whose metadata is not yet recorded; a held item that needs no write is
/// answered at once, read-only.
fn plan_wants(
    inbox: Inbox<'_>,
    offer: &[OfferEntry],
    sealing: bool,
    max_item_bytes: Option<u64>,
    defer: bool,
) -> std::io::Result<Plan> {
    let Inbox {
        store,
        select,
        admit,
        check,
    } = inbox;
    let mut p = Plan::default();
    let mut first_of: HashMap<Fingerprint, u64> = HashMap::new();
    for (i, e) in offer.iter().enumerate() {
        let i = i as u64;
        if let Some(&first) = first_of.get(&e.fp) {
            if e != &offer[first as usize] {
                p.initial.push((i, CustodyStatus::Refused, false));
                continue;
            }
            p.followers.entry(first).or_default().push(i);
            continue;
        }
        first_of.insert(e.fp, i);
        // ADR-014 rule 4 / ADR-009: in a sealing deployment an unsealed
        // Band 2 item is never accepted.
        if sealing && e.band == PERSONAL_BAND && !e.sealed() {
            p.initial.push((i, CustodyStatus::Refused, false));
            continue;
        }
        if !store.is_complete(&e.fp) && store.have(&e.fp) >= e.size && defer {
            p.deferred.push(i);
            continue;
        }
        if !store.is_complete(&e.fp) && store.have(&e.fp) >= e.size {
            // Every byte arrived but the session broke before verification,
            // or a zero-length item. A mismatch discards and re-wants.
            let st = store.finish_offered_checked(e, check)?;
            // A zero-length item is settled here either way: CUSTODY 0 only
            // when its fingerprint is that of the empty string, else 1.
            if st == CustodyStatus::Refused || e.size == 0 {
                p.initial.push((i, st, false));
                continue;
            }
        }
        if store.is_complete(&e.fp) {
            let status = if defer {
                match store.peek_offered(e)? {
                    Some(st) => st,
                    None => {
                        p.deferred.push(i);
                        continue;
                    }
                }
            } else {
                store.confirm_offered(e)?
            };
            p.initial.push((i, status, status == CustodyStatus::Stored));
        } else if max_item_bytes.is_some_and(|max| e.size > max) {
            // Over this side's store size limit: refused, never wanted.
            p.initial.push((i, CustodyStatus::Refused, false));
        } else if !select(e) {
            p.declined += 1 + p.followers.get(&i).map_or(0, Vec::len);
        } else if admit.is_some_and(|ok| !ok(e)) {
            // Over a receiver limit (station #187): refused, never wanted.
            p.initial.push((i, CustodyStatus::Refused, false));
        } else {
            let have = store.have(&e.fp);
            p.expect.insert(i, have);
            p.wants.push(WantEntry {
                index: i,
                ranges: vec![Range {
                    start: have,
                    length: 0,
                }],
            });
        }
    }
    // Duplicates of an item settled now share its record.
    let settled: Vec<(u64, CustodyStatus, bool)> = p.initial.clone();
    for (i, st, repeat) in settled {
        for &d in p.followers.get(&i).into_iter().flatten() {
            p.initial.push((d, st, repeat));
        }
    }
    p.initial.sort_by_key(|x| x.0);
    Ok(p)
}

impl Plan {
    /// Tell `watch` what the WANT asks for (station #810).
    fn show(&self, offer: &[OfferEntry], watch: &SessionWatch) {
        // The sizes are the peer's word: they may not add up to a u64.
        let wanted = self.expect.iter().fold(0u64, |sum, (i, have)| {
            sum.saturating_add(offer[*i as usize].size.saturating_sub(*have))
        });
        watch.asked_peer(self.expect.len() as u64, wanted);
    }
}

/// 0.3 responder, once the caller's first tagged message verified: settle
/// the deferred items for the final CUSTODY: verify and store a held but
/// unverified item, or record the metadata of a held one. Records are
/// (index, status, repeat); duplicates share the record.
fn settle_deferred(
    store: &ItemStore,
    check: Option<Check<'_>>,
    offer: &[OfferEntry],
    plan: &Plan,
) -> std::io::Result<Vec<(u64, CustodyStatus, bool)>> {
    let mut out = Vec::new();
    for &i in &plan.deferred {
        let e = &offer[i as usize];
        let (st, repeat) = if store.is_complete(&e.fp) {
            let st = store.confirm_offered(e)?;
            (st, st == CustodyStatus::Stored)
        } else {
            (store.finish_offered_checked(e, check)?, false)
        };
        out.push((i, st, repeat));
        for &d in plan.followers.get(&i).into_iter().flatten() {
            out.push((d, st, repeat));
        }
    }
    Ok(out)
}

fn events(offer: &[OfferEntry], recs: &[(u64, CustodyStatus, bool)]) -> Vec<CustodyEvent> {
    recs.iter()
        .map(|(i, st, repeat)| {
            let e = &offer[*i as usize];
            CustodyEvent {
                index: *i,
                fp: hex(&e.fp),
                size: e.size,
                status: *st,
                repeat: *repeat,
            }
        })
        .collect()
}

/// Piece size for writing a streamed ITEM body to the store.
const STREAM_PIECE: usize = 4096;

/// Receive ITEMs until END, writing bytes to `store` as they arrive. In
/// 0.2, send PROGRESS when `progress_every` has passed since we last sent
/// anything. Returns the custody records for completed items.
async fn receive_items<R, W>(
    link: &mut Link<R, W>,
    store: Option<&ItemStore>,
    check: Option<Check<'_>>,
    offer: &[OfferEntry],
    plan: &mut Plan,
    progress_every: Duration,
    progress_sent: &mut u64,
) -> Step<Vec<(u64, CustodyStatus)>>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut done: Vec<(u64, CustodyStatus)> = Vec::new();
    loop {
        if link.auth.is_some() {
            // 0.3: the tag covers the whole message, so read it whole and
            // check it before any byte reaches the store.
            let (t, body) = link.recv().await?;
            match t {
                wire::ITEM => {
                    let Ok(c) = wire::decode_item(&body) else {
                        return Err(link.fail(wire::ERR_MALFORMED, "bad ITEM").await);
                    };
                    let (Some(&next), Some(store)) = (plan.expect.get(&c.index), store) else {
                        return Err(link
                            .fail(wire::ERR_MALFORMED, "ITEM index not wanted")
                            .await);
                    };
                    let e = &offer[c.index as usize];
                    let end = c.offset.checked_add(c.data.len() as u64);
                    if c.offset != next || end.is_none_or(|end| end > e.size) {
                        return Err(link
                            .fail(wire::ERR_MALFORMED, "ITEM offset out of bounds")
                            .await);
                    }
                    if c.data.is_empty() {
                        return Err(link.fail(wire::ERR_MALFORMED, "empty ITEM").await);
                    }
                    let end = end.unwrap_or(0);
                    store.write(&e.fp, c.offset, c.data).map_err(io_stop)?;
                    link.item_bytes_received += c.data.len() as u64;
                    link.watch.received(link.item_bytes_received);
                    *link
                        .item_bytes_received_by_fp
                        .entry(hex(&e.fp))
                        .or_default() += c.data.len() as u64;
                    plan.expect.insert(c.index, end);
                    if link.last_tx.elapsed() >= progress_every {
                        let f = link.seal(wire::encode_progress(&[(c.index, end)])).await?;
                        link.mark("progress");
                        link.send(&f).await?;
                        link.flush().await?;
                        *progress_sent += 1;
                    }
                    if end == e.size {
                        let st = store.finish_offered_checked(e, check).map_err(io_stop)?;
                        plan.expect.remove(&c.index);
                        done.push((c.index, st));
                        for &d in plan.followers.get(&c.index).into_iter().flatten() {
                            done.push((d, st));
                        }
                    }
                }
                wire::END => return Ok(done),
                wire::ERROR => return Err(peer_error(&body)),
                _ => return Err(link.fail(wire::ERR_MALFORMED, "unexpected message").await),
            }
            continue;
        }
        let (t, len) = link.recv_head().await?;
        match t {
            wire::ITEM => {
                let (index, n1) = link.read_varint().await?;
                let (offset, n2) = link.read_varint().await?;
                let Some(dlen) = len.checked_sub(n1 + n2) else {
                    return Err(link.fail(wire::ERR_MALFORMED, "bad ITEM").await);
                };
                let (Some(&next), Some(store)) = (plan.expect.get(&index), store) else {
                    return Err(link
                        .fail(wire::ERR_MALFORMED, "ITEM index not wanted")
                        .await);
                };
                let e = &offer[index as usize];
                let end = offset.checked_add(dlen);
                if offset != next || end.is_none_or(|end| end > e.size) {
                    return Err(link
                        .fail(wire::ERR_MALFORMED, "ITEM offset out of bounds")
                        .await);
                }
                let end = end.unwrap_or(0);
                if dlen == 0 {
                    // Same rule as the Python prototype (project #43).
                    return Err(link.fail(wire::ERR_MALFORMED, "empty ITEM").await);
                }
                // Stream the body into the store: a link that drops mid-ITEM
                // keeps every byte that arrived.
                let mut buf = vec![0u8; (dlen as usize).min(STREAM_PIECE)];
                let mut at = offset;
                while at < end {
                    let want = ((end - at) as usize).min(buf.len());
                    let n = match link.read_some(&mut buf[..want]).await {
                        Ok(n) => n,
                        Err(er) => return Err(link.io_stop(er)),
                    };
                    if n == 0 {
                        return Err(link.eof());
                    }
                    link.touch_rx();
                    store.write(&e.fp, at, &buf[..n]).map_err(io_stop)?;
                    link.item_bytes_received += n as u64;
                    link.watch.received(link.item_bytes_received);
                    *link
                        .item_bytes_received_by_fp
                        .entry(hex(&e.fp))
                        .or_default() += n as u64;
                    at += n as u64;
                    plan.expect.insert(index, at);
                    if link.version >= wire::V0_2 && link.last_tx.elapsed() >= progress_every {
                        // The send time, for the S0 turn count (station #646).
                        link.mark("progress");
                        link.send(&wire::encode_progress(&[(index, at)])).await?;
                        link.flush().await?;
                        *progress_sent += 1;
                    }
                }
                if end == e.size {
                    let st = store.finish_offered_checked(e, check).map_err(io_stop)?;
                    plan.expect.remove(&index);
                    done.push((index, st));
                    for &d in plan.followers.get(&index).into_iter().flatten() {
                        done.push((d, st));
                    }
                }
            }
            wire::END => {
                link.recv_body(len).await?;
                return Ok(done);
            }
            wire::ERROR => {
                let body = link.recv_body(len).await?;
                return Err(peer_error(&body));
            }
            _ => return Err(link.fail(wire::ERR_MALFORMED, "unexpected message").await),
        }
    }
}

/// Check a WANT against what we offered before any item byte is sent.
fn validate_wants(items: &[&OutItem], wants: &[WantEntry]) -> Result<(), &'static str> {
    let mut requested = HashSet::new();
    for w in wants {
        let Some(it) = items
            .get(w.index as usize)
            .filter(|_| w.index < items.len() as u64)
        else {
            return Err("WANT index out of range");
        };
        if !requested.insert(w.index) {
            return Err("duplicate WANT index");
        }
        let size = it.data.len() as u64;
        let mut spans = Vec::with_capacity(w.ranges.len());
        for r in &w.ranges {
            let ok = r.start <= size
                && (r.length == 0 || r.start.checked_add(r.length).is_some_and(|e| e <= size));
            if !ok {
                return Err("WANT range out of bounds");
            }
            let end = if r.length == 0 {
                size
            } else {
                r.start + r.length
            };
            if r.start < end {
                spans.push((r.start, end));
            }
        }
        spans.sort_unstable();
        if spans.windows(2).any(|pair| pair[0].1 > pair[1].0) {
            return Err("overlapping WANT ranges");
        }
    }
    Ok(())
}

/// Send the wanted ranges as ITEMs, then END (after `prefix`, in the same
/// write burst). `wants` must have passed [`validate_wants`]; `prefix` is
/// already sealed (0.3).
async fn send_wanted<R, W>(
    link: &mut Link<R, W>,
    prefix: Vec<u8>,
    items: &[&OutItem],
    wants: &[WantEntry],
    sent: &mut u64,
    sent_by_fp: &mut BTreeMap<String, u64>,
) -> Step<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // Keep writes coalesced for Mercury while bounding the staging buffer.
    // Send each batch through the normal link path so the session guard
    // can interrupt a stalled transfer.
    const BATCH_BYTES: usize = 64 * 1024;
    let mut burst = prefix;
    let sizes: Vec<u64> = items.iter().map(|it| it.data.len() as u64).collect();
    link.watch.asked_of_us(wants, &sizes);
    for w in wants {
        let data = &items[w.index as usize].data;
        let fp = hex(&items[w.index as usize].entry().fp);
        for r in &w.ranges {
            let start = r.start as usize;
            let end = if r.length == 0 {
                data.len()
            } else {
                (r.start + r.length) as usize
            };
            let mut o = start;
            while o < end {
                let e = end.min(o + wire::ITEM_CHUNK);
                let frame = link
                    .seal(wire::encode_item(w.index, o as u64, &data[o..e]))
                    .await?;
                if burst.len() + frame.len() > BATCH_BYTES {
                    link.send(&burst).await?;
                    link.watch.handed_to_modem(*sent);
                    burst.clear();
                }
                burst.extend(frame);
                *sent += (e - o) as u64;
                *sent_by_fp.entry(fp.clone()).or_default() += (e - o) as u64;
                o = e;
            }
        }
    }
    let end = link.seal(wire::encode_empty(wire::END)).await?;
    burst.extend(end);
    link.send(&burst).await?;
    link.watch.handed_to_modem(*sent);
    link.flush().await?;
    Ok(())
}

/// Apply one CUSTODY message to `custody` (by offer index), validating the
/// whole record first.
async fn apply_custody<R, W>(
    link: &mut Link<R, W>,
    custody: &mut [Option<CustodyStatus>],
    body: &[u8],
) -> Step<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let recs = match wire::decode_custody(body) {
        Ok(r) => r,
        Err(_) => return Err(link.fail(wire::ERR_MALFORMED, "bad CUSTODY").await),
    };
    if recs.iter().any(|(i, _)| *i >= custody.len() as u64) {
        return Err(link
            .fail(wire::ERR_MALFORMED, "CUSTODY index out of range")
            .await);
    }
    for (i, st) in recs {
        custody[i as usize] = Some(st);
        link.watch.peer_custody(i, st);
    }
    Ok(())
}

/// After our END: wait for the peer's CUSTODY, taking PROGRESS (0.2) on
/// the way. PROGRESS only refreshes the guard and is logged; it is never
/// custody.
async fn await_custody<R, W>(
    link: &mut Link<R, W>,
    custody: &mut [Option<CustodyStatus>],
    sizes: &[u64],
    progress: &mut [Option<u64>],
    progress_received: &mut u64,
) -> Step<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // The guard counts from here, as the prototype resets last_rx after END.
    link.touch_rx();
    loop {
        let (t, body) = link.recv().await?;
        match t {
            wire::CUSTODY => return apply_custody(link, custody, &body).await,
            wire::PROGRESS => {
                let recs = match wire::decode_progress(&body) {
                    Ok(r) => r,
                    Err(_) => return Err(link.fail(wire::ERR_MALFORMED, "bad PROGRESS").await),
                };
                if recs
                    .iter()
                    .any(|(i, have)| sizes.get(*i as usize).is_none_or(|s| have > s))
                {
                    return Err(link
                        .fail(wire::ERR_MALFORMED, "PROGRESS out of range")
                        .await);
                }
                for (i, have) in recs {
                    progress[i as usize] = Some(have);
                    link.watch.peer_has(i, have);
                }
                *progress_received += 1;
            }
            wire::ERROR => return Err(peer_error(&body)),
            _ => return Err(link.fail(wire::ERR_MALFORMED, "expected CUSTODY").await),
        }
    }
}

fn io_stop(e: std::io::Error) -> Stop {
    Stop(SessionEnd::Io {
        detail: e.to_string(),
    })
}

// --- responder -------------------------------------------------------------------

/// Settings for one responder session. [`ResponderConfig::new`] gives the
/// defaults.
#[derive(Debug, Clone)]
pub struct ResponderConfig {
    /// Our station name, announced in our HELLO.
    pub station: String,
    /// Band announced in our HELLO.
    pub band: u8,
    /// Bands this responder accepts (index = band 0–3).
    pub accepted_bands: [bool; 4],
    /// Fixed deployment setting: Band 2 is sealed (ADR-009). Never negotiated.
    pub sealing: bool,
    /// End the session after this long without a peer message or link
    /// progress.
    pub idle_guard: Duration,
    /// 0.2: send PROGRESS at most this often while receiving items.
    pub progress_every: Duration,
    /// OCP versions we offer to speak, highest preferred.
    pub versions: Vec<Version>,
    /// Largest item this responder will take into its store. A larger item
    /// it does not already hold gets CUSTODY 2 (refused) and is not wanted.
    /// `None` = no limit (the prototype has none). The network-wide message
    /// size limits of ADR-016 are separate and not set here.
    pub max_item_bytes: Option<u64>,
    /// ADR-026 §4 policy. Default `prefer`.
    pub peer_auth: PeerAuth,
    /// Lab link keys (ADR-026 §7, [`LabKeys`]); used by the 0.3 handshake.
    pub link_keys: Option<Arc<LabKeys>>,
    /// The station this call is answered for, when the integrator knows it
    /// (the Station: the caller's TNC callsign, which picks the outbox and
    /// the records). At 0.3 a HELLO naming another station gets ERROR 6, so
    /// authentication is bound to the peer being served. `None`: any
    /// station that authenticates.
    pub peer: Option<String>,
}

impl ResponderConfig {
    /// A responder for `station` that announces and accepts only `band`,
    /// with the default guard and PROGRESS interval, every supported
    /// version, no item size limit, `prefer` peer authentication and no
    /// link keys.
    pub fn new(station: impl Into<String>, band: u8, sealing: bool) -> Self {
        let mut accepted_bands = [false; 4];
        if let Some(b) = accepted_bands.get_mut(usize::from(band)) {
            *b = true;
        }
        Self {
            station: station.into(),
            band,
            accepted_bands,
            sealing,
            idle_guard: DEFAULT_GUARD,
            progress_every: DEFAULT_PROGRESS_EVERY,
            versions: wire::SUPPORTED_VERSIONS.to_vec(),
            max_item_bytes: None,
            peer_auth: PeerAuth::default(),
            link_keys: None,
            peer: None,
        }
    }

    fn accepts(&self, band: u8) -> bool {
        self.accepted_bands
            .get(usize::from(band))
            .copied()
            .unwrap_or(false)
    }
}

/// One-way responder (0.1 behaviour at any version): want every offered
/// item not durably held, and offer nothing back.
pub async fn respond<R, W>(
    cfg: &ResponderConfig,
    store: &ItemStore,
    signals: LinkSignals,
    r: R,
    w: W,
) -> ResponderReport
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    respond_exchange(cfg, Inbox::all(store), &[], signals, r, w).await
}

/// Run one responder session. Receive the caller's items selected by
/// `inbox.select` into `inbox.store`; at 0.2, also offer `outbound` (those
/// in the session band) back to the caller in the same call. Partial items
/// survive a broken session in the store.
///
/// Phases, as named in the report's `timeline` and in an end's `phase`:
/// `hello` (reading the caller's HELLO), `offer` (reading its OFFER and
/// sending our HELLO, WANT and, at 0.2 and later, our own OFFER), `want`
/// (0.2 and later: the caller's answer to our OFFER), `items` (the
/// caller's ITEMs), `custody`; then, at 0.2 and later, `return-items` and
/// `return-custody` (even when the caller wanted none of `outbound`); and
/// `bye`. The timeline also holds marks that are not phases: `progress`
/// for each PROGRESS sent, and `end`.
///
/// How the session ended is the report's [`SessionEnd`]: `Complete` when
/// every step ran; `PeerError` or `SentError` after an ERROR either way; `LinkClosed` when the stream closes or
/// [`LinkSignals::lost`] fires; `Preempted` when [`LinkSignals::preempt`]
/// fires; `GuardTimeout` after the guard period with no peer message and
/// no link progress; `Io` on a local store failure or a link I/O error
/// other than a broken pipe or reset (those end as `LinkClosed`). Custody
/// already exchanged and partial items in the store are kept in every
/// case, and the next session resumes from what the store holds (OCP-2).
pub async fn respond_exchange<R, W>(
    cfg: &ResponderConfig,
    inbox: Inbox<'_>,
    outbound: &[OutItem],
    signals: LinkSignals,
    r: R,
    w: W,
) -> ResponderReport
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut link = Link::new(r, w, signals.watch.clone());
    let mut rep = ResponderReport {
        peer_station: None,
        peer_band: None,
        version: None,
        peer_auth: PeerAuthStatus::Unauthenticated,
        offered: 0,
        wanted: 0,
        custody_given: Vec::new(),
        declined: 0,
        outbound_offered: Vec::new(),
        outbound_custody: vec![None; outbound.len()],
        back_custody: Vec::new(),
        item_bytes_sent: 0,
        item_bytes_received: 0,
        item_bytes_sent_by_fp: BTreeMap::new(),
        item_bytes_received_by_fp: BTreeMap::new(),
        turns: 0,
        progress_received: 0,
        progress_sent: 0,
        timeline: Vec::new(),
        tx_ms: None,
        ptt_keydowns: 0,
        end: SessionEnd::Complete,
    };
    // The link this session runs on, so its report reads that link's
    // figure even if the next call is read before it ends (station #713).
    let ptt = signals.ptt.clone().map(|m| {
        let link = m.link();
        (m, link)
    });
    let last_rx = link.last_rx.clone();
    let phase = link.phase.clone();
    let guard = cfg.idle_guard;
    let outcome = tokio::select! {
        r = respond_inner(cfg, inbox, outbound, &mut link, &mut rep) => r,
        p = guard_wait(last_rx, signals.progress, guard, phase.clone()) => Err(Stop(SessionEnd::GuardTimeout { phase: p })),
        _ = lost_wait(signals.lost) => Err(Stop(SessionEnd::LinkClosed { phase: current(&phase) })),
        _ = lost_wait(signals.preempt) => Err(Stop(SessionEnd::Preempted { phase: current(&phase) })),
    };
    settle_back(&mut rep);
    rep.end = match outcome {
        Ok(()) => SessionEnd::Complete,
        Err(Stop(end)) => end,
    };
    link.close().await;
    link.mark("end");
    let tx = TxTime::of(&ptt);
    (rep.tx_ms, rep.ptt_keydowns) = (tx.tx_ms, tx.keydowns);
    rep.timeline = std::mem::take(&mut link.timeline);
    rep.item_bytes_received = link.item_bytes_received;
    rep.item_bytes_received_by_fp = std::mem::take(&mut link.item_bytes_received_by_fp);
    rep.turns = link.turns;
    rep
}

async fn respond_inner<R, W>(
    cfg: &ResponderConfig,
    inbox: Inbox<'_>,
    outbound: &[OutItem],
    link: &mut Link<R, W>,
    rep: &mut ResponderReport,
) -> Step<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // HELLO
    let (t, hello_body) = link.recv().await?;
    match t {
        wire::HELLO => {}
        wire::ERROR => return Err(peer_error(&hello_body)),
        _ => return Err(link.fail(wire::ERR_MALFORMED, "expected HELLO").await),
    }
    let peer = match Hello::decode(&hello_body) {
        Ok(h) => h,
        Err(_) => return Err(link.fail(wire::ERR_MALFORMED, "bad HELLO").await),
    };
    rep.peer_station = Some(peer.station.clone());
    rep.peer_band = Some(peer.band);
    let keys = cfg
        .link_keys
        .as_ref()
        .filter(|_| cfg.peer_auth != PeerAuth::Off);
    let versions = listed_versions(&cfg.versions, keys.is_some());
    let v = match check_hello(&versions, cfg.sealing, cfg.peer_auth, &peer) {
        Ok(v) => v,
        Err((code, why)) => return Err(link.fail(code, why).await),
    };
    // Q40: pinned when we list 0.3 and hold a valid key for the peer: the
    // station we serve if the integrator named it, else the one the HELLO
    // names.
    let caller = cfg.peer.as_deref().unwrap_or(&peer.station);
    let pinned = keys
        .filter(|k| versions.contains(&AUTH_VERSION) && k.peer(caller, unix_now()).is_ok())
        .map(|_| caller);
    if let Some(note) = check_key_pinned(pinned, v) {
        return Err(link
            .fail_noting(wire::ERR_NO_COMMON_VERSION, KEY_PINNED_WIRE_REASON, &note)
            .await);
    }
    rep.version = Some((v.major, v.minor));
    link.version = v;
    // 0.3: the caller's handshake fields and its link key (ADR-026 §2, §5).
    let mut caller_auth = None;
    if let (true, Some(keys)) = (v >= AUTH_VERSION, keys) {
        let ext = match HelloAuth::decode(&hello_body) {
            Ok(Some(x)) => x,
            Ok(None) => {
                return Err(link
                    .fail(wire::ERR_AUTH_FAILED, "peer sent no ephemeral")
                    .await)
            }
            Err(_) => return Err(link.fail(wire::ERR_MALFORMED, "bad HELLO").await),
        };
        if cfg.peer.as_ref().is_some_and(|p| *p != peer.station) {
            return Err(link
                .fail(
                    wire::ERR_UNKNOWN_PEER_KEY,
                    "HELLO station is not the peer called",
                )
                .await);
        }
        // By the key id the HELLO names: during a rotation either of the
        // peer's keys authenticates while it is valid (station #336).
        let key = match keys.peer_key(&peer.station, &ext.key_id, unix_now()) {
            Ok(k) => k.public,
            Err(why) => {
                return Err(link
                    .fail(wire::ERR_UNKNOWN_PEER_KEY, &why.to_string())
                    .await)
            }
        };
        caller_auth = Some((keys, ext, key));
    }
    if !cfg.accepts(peer.band) {
        return Err(link.fail(wire::ERR_BAND_REFUSED, "band refused").await);
    }

    // OFFER
    link.set_phase("offer");
    let (t, body) = link.recv().await?;
    if t != wire::OFFER {
        return Err(link.fail(wire::ERR_MALFORMED, "expected OFFER").await);
    }
    // 0.3: KK message 1, over the caller's HELLO (without e and tag) and this OFFER.
    // The OFFER is still unauthenticated after this (replayable).
    let mut handshake = None;
    if let Some((keys, ext, key)) = &caller_auth {
        let hashed = &hello_body[..hello_body.len() - wire::EPHEMERAL_LEN - wire::TAG_LEN];
        let msg1 = HandshakeMessage {
            ephemeral: ext.ephemeral,
            tag: ext.tag,
        };
        match ResponderHandshake::accept(keys.own(), key, hashed, &link.framed(&body), &msg1) {
            Ok(h) => handshake = Some((h, ext.key_id.clone())),
            Err(e) => return Err(link.fail(wire::ERR_AUTH_FAILED, &e.to_string()).await),
        }
    }
    let offer = match wire::decode_offer(&body) {
        Ok(o) => o,
        Err(_) => return Err(link.fail(wire::ERR_MALFORMED, "bad OFFER").await),
    };
    // An item outside the session's band, or in a band we do not accept,
    // refuses the whole session (same rule as the prototype, station PR #48).
    if offer
        .iter()
        .any(|e| e.band != peer.band || !cfg.accepts(e.band))
    {
        return Err(link.fail(wire::ERR_BAND_REFUSED, "band refused").await);
    }
    rep.offered = offer.len();
    let mut plan = plan_wants(
        inbox,
        &offer,
        cfg.sealing,
        cfg.max_item_bytes,
        handshake.is_some(),
    )
    .map_err(io_stop)?;
    rep.wanted = plan.wants.len();
    rep.declined = plan.declined;

    let hello = Hello {
        versions,
        caps: vec![],
        station: cfg.station.clone(),
        band: cfg.band,
        sealing: cfg.sealing,
    };
    let mut caller_key_id = None;
    let mut out = match (handshake, &caller_auth) {
        (Some((hs, key_id)), Some((keys, _, _))) => {
            // KK message 2 over our HELLO (without e and tag); Split() keys tag
            // everything after it.
            let hashed = HelloAuth::hashed(&hello, keys.key_id());
            let (transport, msg2) = match hs.reply(&hashed) {
                Ok(x) => x,
                Err(e) => return Err(link.fail(wire::ERR_AUTH_FAILED, &e.to_string()).await),
            };
            link.auth = Some(transport);
            caller_key_id = Some(key_id);
            HelloAuth::encode(&hashed, &msg2.ephemeral, &msg2.tag)
        }
        _ => hello.encode(),
    };
    if !plan.initial.is_empty() {
        let recs: Vec<(u64, CustodyStatus)> =
            plan.initial.iter().map(|(i, s, _)| (*i, *s)).collect();
        out.extend(link.seal(wire::encode_custody(&recs)).await?);
        // 0.3: the OFFER may be a replay until the caller's first tagged
        // message verifies, so the report gets these records only then
        // (ADR-026 §2); a session that ends first reports none.
        if caller_key_id.is_none() {
            rep.custody_given.extend(events(&offer, &plan.initial));
        }
    }
    out.extend(link.seal(wire::encode_want(&plan.wants)).await?);
    // 0.2: our manifest for the caller, always sent (possibly empty). Only
    // items in the session band travel; the rest wait for a call in theirs.
    let mut back: Vec<&OutItem> = Vec::new();
    if v >= wire::V0_2 {
        for (i, it) in outbound.iter().enumerate() {
            let ok =
                it.band == peer.band && !(cfg.sealing && it.band == PERSONAL_BAND && !it.sealed);
            if ok {
                rep.outbound_offered.push(i);
                back.push(it);
            }
        }
        let entries: Vec<OfferEntry> = back.iter().map(|it| it.entry()).collect();
        out.extend(link.seal(wire::encode_offer(&entries)).await?);
    }
    link.send(&out).await?;
    link.flush().await?;
    plan.show(&offer, &link.watch);

    rep.back_custody = vec![None; back.len()];
    let mut back_wants = Vec::new();
    if v >= wire::V0_2 {
        // The caller's answer to our OFFER comes before its items.
        link.set_phase("want");
        back_wants = loop {
            let (t, body) = link.recv().await?;
            if let (true, Some(key_id)) = (t != wire::ERROR, caller_key_id.take()) {
                // The caller's first message after Split() verified: the
                // OFFER is authenticated (ADR-026 §2), not a replay.
                rep.peer_auth = PeerAuthStatus::Authenticated { key_id };
                rep.custody_given.extend(events(&offer, &plan.initial));
            }
            match t {
                wire::CUSTODY => apply_custody(link, &mut rep.back_custody, &body).await?,
                wire::WANT => match wire::decode_want(&body) {
                    Ok(w) => break w,
                    Err(_) => return Err(link.fail(wire::ERR_MALFORMED, "bad WANT").await),
                },
                wire::ERROR => return Err(peer_error(&body)),
                _ => return Err(link.fail(wire::ERR_MALFORMED, "unexpected message").await),
            }
        };
        if let Err(why) = validate_wants(&back, &back_wants) {
            return Err(link.fail(wire::ERR_MALFORMED, why).await);
        }
    }
    // 0.3: now that the OFFER is authenticated, settle what was deferred.
    let settled = settle_deferred(inbox.store, inbox.check, &offer, &plan).map_err(io_stop)?;

    // ITEM stream until END
    link.set_phase("items");
    let done = receive_items(
        link,
        Some(inbox.store),
        inbox.check,
        &offer,
        &mut plan,
        cfg.progress_every,
        &mut rep.progress_sent,
    )
    .await;
    let done = done?;
    let mut recs = settled;
    recs.extend(done.iter().map(|(i, s)| (*i, *s, false)));

    // CUSTODY (always sent, possibly empty, as in the prototype)
    link.set_phase("custody");
    let done: Vec<(u64, CustodyStatus)> = recs.iter().map(|(i, s, _)| (*i, *s)).collect();
    let custody = link.seal(wire::encode_custody(&done)).await?;
    rep.custody_given.extend(events(&offer, &recs));

    if v >= wire::V0_2 {
        // Roles swap in the same call: our items follow our CUSTODY.
        link.set_phase("return-items");
        send_wanted(
            link,
            custody,
            &back,
            &back_wants,
            &mut rep.item_bytes_sent,
            &mut rep.item_bytes_sent_by_fp,
        )
        .await?;
        link.set_phase("return-custody");
        let sizes: Vec<u64> = back.iter().map(|it| it.data.len() as u64).collect();
        let mut progress = vec![None; back.len()];
        await_custody(
            link,
            &mut rep.back_custody,
            &sizes,
            &mut progress,
            &mut rep.progress_received,
        )
        .await?;
    } else {
        link.send(&custody).await?;
        link.flush().await?;
    }

    // BYE or link close: either ends the session.
    link.set_phase("bye");
    match link.recv().await {
        Ok(_) | Err(Stop(SessionEnd::LinkClosed { .. })) => Ok(()),
        Err(stop) => Err(stop),
    }
}

/// Map custody for our offered-back items onto the outbound list. Run
/// after the session future ends, however it ended (also when the guard or
/// a link loss cancelled it), so no received record is lost.
fn settle_back(rep: &mut ResponderReport) {
    for (k, st) in rep.back_custody.iter().enumerate() {
        if let Some(&i) = rep.outbound_offered.get(k) {
            rep.outbound_custody[i] = *st;
        }
    }
}

// --- caller ------------------------------------------------------------------------

/// Settings for one caller session. [`CallerConfig::new`] gives the
/// defaults.
#[derive(Debug, Clone)]
pub struct CallerConfig {
    /// Our station name, announced in our HELLO.
    pub station: String,
    /// Band this session serves, announced in HELLO (ADR-014 rule 5).
    pub band: u8,
    /// Fixed deployment setting: Band 2 is sealed (ADR-009). Never
    /// negotiated; [`check_items`] refuses an unsealed Band 2 item.
    pub sealing: bool,
    /// End the session after this long with neither a peer message nor
    /// link progress.
    pub guard: Duration,
    /// 0.2: send PROGRESS at most this often while receiving items.
    pub progress_every: Duration,
    /// OCP versions we offer to speak, highest preferred.
    pub versions: Vec<Version>,
    /// 0.2: largest item this caller pulls into its inbox. A larger item
    /// the peer offers that is not already held gets CUSTODY 2 (refused)
    /// and is not wanted, as on the responder side. `None` = no limit.
    pub max_item_bytes: Option<u64>,
    /// ADR-026 §4 policy. Default `prefer`.
    pub peer_auth: PeerAuth,
    /// Lab link keys (ADR-026 §7, [`LabKeys`]); used by the 0.3 handshake.
    pub link_keys: Option<Arc<LabKeys>>,
    /// 0.3: the Station being called. KK needs the responder's link key
    /// before the first message, so the caller lists 0.3 only when this is
    /// set and `link_keys` holds a valid key for it; the responder's HELLO
    /// must then name this Station and that key id.
    pub peer: Option<String>,
}

impl CallerConfig {
    /// A caller for `station` in `band`, with the default guard and
    /// PROGRESS interval, every supported version, no item size limit,
    /// `prefer` peer authentication, no link keys and no named peer.
    pub fn new(station: impl Into<String>, band: u8, sealing: bool) -> Self {
        Self {
            station: station.into(),
            band,
            sealing,
            guard: DEFAULT_GUARD,
            progress_every: DEFAULT_PROGRESS_EVERY,
            versions: wire::SUPPORTED_VERSIONS.to_vec(),
            max_item_bytes: None,
            peer_auth: PeerAuth::default(),
            link_keys: None,
            peer: None,
        }
    }
}

/// An item to offer: its bytes exactly as sent (compressed, and sealed
/// where Band 2 sealing applies).
#[derive(Debug, Clone)]
pub struct OutItem {
    /// The item bytes; the fingerprint and size are taken from them.
    pub data: Vec<u8>,
    /// The item's band (0-3). It must be the session's band.
    pub band: u8,
    /// Whether the bytes are sealed (sets the OFFER's sealed flag).
    pub sealed: bool,
}

impl OutItem {
    /// The item's OFFER entry: fingerprint, size, band and flags.
    pub fn entry(&self) -> OfferEntry {
        OfferEntry {
            fp: wire::fingerprint(&self.data),
            size: self.data.len() as u64,
            band: self.band,
            flags: if self.sealed { wire::FLAG_SEALED } else { 0 },
        }
    }
}

/// Why [`check_items`] refused to offer the items; each variant carries the
/// index of the first item at fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfferRefused {
    /// The item's band is not 0-3.
    BandOutOfRange(usize),
    /// Every item travels in the session's band (the band in our HELLO);
    /// a responder refuses a mixed OFFER with ERROR 3.
    NotSessionBand(usize),
    /// ADR-014 rule 4: in a sealing deployment the framing refuses to send
    /// an unsealed Band 2 item. No fallback to clear.
    UnsealedPersonalBand(usize),
}

impl fmt::Display for OfferRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OfferRefused::BandOutOfRange(i) => write!(f, "item {i}: band out of range"),
            OfferRefused::NotSessionBand(i) => write!(f, "item {i}: not in the session band"),
            OfferRefused::UnsealedPersonalBand(i) => {
                write!(f, "item {i}: unsealed Band 2 item in a sealing deployment")
            }
        }
    }
}

impl std::error::Error for OfferRefused {}

/// Check items before any byte goes on the link.
pub fn check_items(cfg: &CallerConfig, items: &[OutItem]) -> Result<(), OfferRefused> {
    for (i, it) in items.iter().enumerate() {
        if it.band > 3 {
            return Err(OfferRefused::BandOutOfRange(i));
        }
        if it.band != cfg.band {
            return Err(OfferRefused::NotSessionBand(i));
        }
        if cfg.sealing && it.band == PERSONAL_BAND && !it.sealed {
            return Err(OfferRefused::UnsealedPersonalBand(i));
        }
    }
    Ok(())
}

/// One-way caller: offer `items`, send what the peer wants, and record
/// custody per item. At 0.2 the responder's manifest is still pulled and
/// logged, but nothing is wanted from it.
pub async fn call<R, W>(
    cfg: &CallerConfig,
    items: &[OutItem],
    signals: LinkSignals,
    r: R,
    w: W,
) -> Result<CallerReport, OfferRefused>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    call_exchange(cfg, items, None, signals, r, w).await
}

/// Run one caller session. Offer `items`, send what the peer wants and
/// record custody; at 0.2, also pull the responder's manifest and receive
/// the items `inbox.select` picks into `inbox.store` (no inbox: want none).
///
/// Phases, as named in the report's `timeline` and in an end's `phase`:
/// `hello` (our HELLO and OFFER, until the responder's HELLO), `want`
/// (until its WANT), `items` (our ITEMs), `custody`, and at 0.2 and later
/// `return-items` while the responder's items come in. The timeline also
/// holds marks that are not phases: `progress` for each PROGRESS sent, and
/// `end`. The items are
/// checked with [`check_items`] before any byte is sent (`Err` then); the
/// session does not dial, so the stream must already be connected.
///
/// How the session ended is the report's [`SessionEnd`]: `Complete` when
/// every step ran; `PeerError` or `SentError` after an ERROR either way; `LinkClosed` when the stream closes or
/// [`LinkSignals::lost`] fires; `Preempted` when [`LinkSignals::preempt`]
/// fires; `GuardTimeout` after the guard period with no peer message and
/// no link progress; `Io` on a local store failure or a link I/O error
/// other than a broken pipe or reset (those end as `LinkClosed`). Custody
/// already exchanged and partial items in the store are kept in every
/// case, and the next session resumes from what the store holds (OCP-2).
pub async fn call_exchange<R, W>(
    cfg: &CallerConfig,
    items: &[OutItem],
    inbox: Option<Inbox<'_>>,
    signals: LinkSignals,
    r: R,
    w: W,
) -> Result<CallerReport, OfferRefused>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    check_items(cfg, items)?;
    let mut link = Link::new(r, w, signals.watch.clone());
    let mut rep = CallerReport {
        peer_station: None,
        version: None,
        peer_auth: PeerAuthStatus::Unauthenticated,
        custody: vec![None; items.len()],
        item_bytes_sent: 0,
        item_bytes_received: 0,
        item_bytes_sent_by_fp: BTreeMap::new(),
        item_bytes_received_by_fp: BTreeMap::new(),
        turns: 0,
        peer_progress: vec![None; items.len()],
        peer_offered: 0,
        wanted_from_peer: 0,
        declined: 0,
        custody_given: Vec::new(),
        progress_received: 0,
        progress_sent: 0,
        timeline: Vec::new(),
        tx_ms: None,
        ptt_keydowns: 0,
        end: SessionEnd::Complete,
    };
    if let Some(p) = &signals.progress {
        // the link is up: count that as progress, as the PR #46 adapter does
        p.mark();
    }
    // The link this session runs on, so its report reads that link's
    // figure even if the next call is read before it ends (station #713).
    let ptt = signals.ptt.clone().map(|m| {
        let link = m.link();
        (m, link)
    });
    let last_rx = link.last_rx.clone();
    let phase = link.phase.clone();
    let outcome = tokio::select! {
        r = call_inner(cfg, items, inbox, &mut link, &mut rep) => r,
        p = guard_wait(last_rx, signals.progress, cfg.guard, phase.clone()) => Err(Stop(SessionEnd::GuardTimeout { phase: p })),
        _ = lost_wait(signals.lost) => Err(Stop(SessionEnd::LinkClosed { phase: current(&phase) })),
        _ = lost_wait(signals.preempt) => Err(Stop(SessionEnd::Preempted { phase: current(&phase) })),
    };
    rep.end = match outcome {
        Ok(()) => SessionEnd::Complete,
        Err(Stop(end)) => end,
    };
    link.close().await;
    link.mark("end");
    let tx = TxTime::of(&ptt);
    (rep.tx_ms, rep.ptt_keydowns) = (tx.tx_ms, tx.keydowns);
    rep.timeline = std::mem::take(&mut link.timeline);
    rep.item_bytes_received = link.item_bytes_received;
    rep.item_bytes_received_by_fp = std::mem::take(&mut link.item_bytes_received_by_fp);
    rep.turns = link.turns;
    Ok(rep)
}

async fn call_inner<R, W>(
    cfg: &CallerConfig,
    items: &[OutItem],
    inbox: Option<Inbox<'_>>,
    link: &mut Link<R, W>,
    rep: &mut CallerReport,
) -> Step<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let entries: Vec<OfferEntry> = items.iter().map(OutItem::entry).collect();
    // 0.3 only with our keys and a valid key for the Station we call.
    let auth = match (&cfg.link_keys, &cfg.peer) {
        (Some(keys), Some(peer)) if cfg.peer_auth != PeerAuth::Off => keys
            .peer(peer, unix_now())
            .ok()
            .map(|k| (keys, peer, k.clone())),
        _ => None,
    };
    let hello = Hello {
        versions: listed_versions(&cfg.versions, auth.is_some()),
        caps: vec![],
        station: cfg.station.clone(),
        band: cfg.band,
        sealing: cfg.sealing,
    };
    let offer_frame = wire::encode_offer(&entries);
    let mut handshake = None;
    let mut out = match &auth {
        Some((keys, _, peer_key)) if hello.versions.contains(&AUTH_VERSION) => {
            // KK message 1: our HELLO (without e and tag) as prologue, the OFFER
            // mixed in; e and the payload tag ride in the HELLO.
            let hashed = HelloAuth::hashed(&hello, keys.key_id());
            match CallerHandshake::start(keys.own(), &peer_key.public, &hashed, &offer_frame) {
                Ok((hs, msg1)) => {
                    handshake = Some(hs);
                    HelloAuth::encode(&hashed, &msg1.ephemeral, &msg1.tag)
                }
                Err(e) => return Err(link.fail(wire::ERR_AUTH_FAILED, &e.to_string()).await),
            }
        }
        _ => hello.encode(),
    };
    out.extend(offer_frame);
    link.send(&out).await?;
    link.flush().await?;

    let (t, body) = link.recv().await?;
    match t {
        wire::HELLO => {}
        wire::ERROR => return Err(peer_error(&body)),
        _ => return Err(link.fail(wire::ERR_MALFORMED, "expected HELLO").await),
    }
    let peer = match Hello::decode(&body) {
        Ok(h) => h,
        Err(_) => return Err(link.fail(wire::ERR_MALFORMED, "bad HELLO").await),
    };
    rep.peer_station = Some(peer.station.clone());
    let v = match check_hello(&hello.versions, cfg.sealing, cfg.peer_auth, &peer) {
        Ok(v) => v,
        Err((code, why)) => return Err(link.fail(code, why).await),
    };
    // Q40: we listed 0.3 because we hold a valid key for the peer we call.
    let pinned = auth
        .as_ref()
        .filter(|_| hello.versions.contains(&AUTH_VERSION))
        .map(|(_, p, _)| p.as_str());
    if let Some(note) = check_key_pinned(pinned, v) {
        return Err(link
            .fail_noting(wire::ERR_NO_COMMON_VERSION, KEY_PINNED_WIRE_REASON, &note)
            .await);
    }
    rep.version = Some((v.major, v.minor));
    link.version = v;
    // 0.3: KK message 2 proves the responder holds the key we looked up.
    if let (true, Some(hs), Some((_, expected, peer_key))) = (v >= AUTH_VERSION, handshake, &auth) {
        let ext = match HelloAuth::decode(&body) {
            Ok(Some(x)) => x,
            Ok(None) => {
                return Err(link
                    .fail(wire::ERR_AUTH_FAILED, "peer sent no ephemeral")
                    .await)
            }
            Err(_) => return Err(link.fail(wire::ERR_MALFORMED, "bad HELLO").await),
        };
        if peer.station != **expected || ext.key_id != peer_key.key_id {
            return Err(link
                .fail(wire::ERR_UNKNOWN_PEER_KEY, "unknown peer key")
                .await);
        }
        let hashed = &body[..body.len() - wire::EPHEMERAL_LEN - wire::TAG_LEN];
        let msg2 = HandshakeMessage {
            ephemeral: ext.ephemeral,
            tag: ext.tag,
        };
        match hs.finish(hashed, &msg2) {
            Ok(t) => link.auth = Some(t),
            Err(e) => return Err(link.fail(wire::ERR_AUTH_FAILED, &e.to_string()).await),
        }
        rep.peer_auth = PeerAuthStatus::Authenticated { key_id: ext.key_id };
    }

    link.set_phase("want");
    let wants = loop {
        let (t, body) = link.recv().await?;
        match t {
            wire::CUSTODY => apply_custody(link, &mut rep.custody, &body).await?,
            wire::WANT => match wire::decode_want(&body) {
                Ok(w) => break w,
                Err(_) => return Err(link.fail(wire::ERR_MALFORMED, "bad WANT").await),
            },
            wire::ERROR => return Err(peer_error(&body)),
            _ => return Err(link.fail(wire::ERR_MALFORMED, "unexpected message").await),
        }
    };
    let refs: Vec<&OutItem> = items.iter().collect();
    // Validate all requests before sending any item byte.
    if let Err(why) = validate_wants(&refs, &wants) {
        return Err(link.fail(wire::ERR_MALFORMED, why).await);
    }

    // 0.2: the responder's manifest is always pulled; answer it in the
    // same turn as our items.
    let mut prefix = Vec::new();
    let mut back: Option<(Vec<OfferEntry>, Plan)> = None;
    if v >= wire::V0_2 {
        let (t, body) = link.recv().await?;
        let offer = match t {
            wire::OFFER => match wire::decode_offer(&body) {
                Ok(o) => o,
                Err(_) => return Err(link.fail(wire::ERR_MALFORMED, "bad OFFER").await),
            },
            wire::ERROR => return Err(peer_error(&body)),
            _ => return Err(link.fail(wire::ERR_MALFORMED, "expected OFFER").await),
        };
        if offer.iter().any(|e| e.band != cfg.band) {
            return Err(link.fail(wire::ERR_BAND_REFUSED, "band refused").await);
        }
        rep.peer_offered = offer.len();
        let plan = match inbox {
            Some(ib) => {
                plan_wants(ib, &offer, cfg.sealing, cfg.max_item_bytes, false).map_err(io_stop)?
            }
            None => Plan {
                declined: offer.len(),
                ..Plan::default()
            },
        };
        rep.wanted_from_peer = plan.wants.len();
        plan.show(&offer, &link.watch);
        rep.declined = plan.declined;
        if !plan.initial.is_empty() {
            let recs: Vec<(u64, CustodyStatus)> =
                plan.initial.iter().map(|(i, s, _)| (*i, *s)).collect();
            prefix.extend(link.seal(wire::encode_custody(&recs)).await?);
            rep.custody_given.extend(events(&offer, &plan.initial));
        }
        prefix.extend(link.seal(wire::encode_want(&plan.wants)).await?);
        back = Some((offer, plan));
    }

    link.set_phase("items");
    send_wanted(
        link,
        prefix,
        &refs,
        &wants,
        &mut rep.item_bytes_sent,
        &mut rep.item_bytes_sent_by_fp,
    )
    .await?;

    link.set_phase("custody");
    let sizes: Vec<u64> = items.iter().map(|it| it.data.len() as u64).collect();
    await_custody(
        link,
        &mut rep.custody,
        &sizes,
        &mut rep.peer_progress,
        &mut rep.progress_received,
    )
    .await?;

    let mut bye = Vec::new();
    if let Some((offer, mut plan)) = back {
        // Roles swap: the responder's items follow its CUSTODY.
        link.set_phase("return-items");
        let done = receive_items(
            link,
            inbox.map(|ib| ib.store),
            inbox.and_then(|ib| ib.check),
            &offer,
            &mut plan,
            cfg.progress_every,
            &mut rep.progress_sent,
        )
        .await?;
        bye.extend(link.seal(wire::encode_custody(&done)).await?);
        let recs: Vec<(u64, CustodyStatus, bool)> =
            done.iter().map(|(i, s)| (*i, *s, false)).collect();
        rep.custody_given.extend(events(&offer, &recs));
    }
    bye.extend(link.seal(wire::encode_empty(wire::BYE)).await?);
    link.send(&bye).await?;
    link.flush().await?;
    Ok(())
}

fn current(phase: &Arc<Mutex<&'static str>>) -> &'static str {
    *phase.lock().unwrap_or_else(|e| e.into_inner())
}

/// Resolves with the phase name once neither a peer message nor link
/// progress has been seen for `guard`.
async fn guard_wait(
    last_rx: Arc<Mutex<Instant>>,
    progress: Option<LinkProgress>,
    guard: Duration,
    phase: Arc<Mutex<&'static str>>,
) -> &'static str {
    loop {
        let rx = *last_rx.lock().unwrap_or_else(|e| e.into_inner());
        let last = match progress.as_ref().and_then(LinkProgress::last) {
            Some(p) if p > rx => p,
            _ => rx,
        };
        let deadline = last + guard;
        if Instant::now() >= deadline {
            return current(&phase);
        }
        tokio::time::sleep_until(deadline).await;
    }
}
