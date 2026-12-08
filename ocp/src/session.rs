// SPDX-License-Identifier: AGPL-3.0-only
//! OCP 0.1 session state machines (spec §4), caller and responder.
//!
//! ```text
//! caller    → HELLO, OFFER
//! responder → HELLO, [CUSTODY for items it already holds], WANT
//! caller    → ITEM ... ITEM, END
//! responder → CUSTODY
//! caller    → BYE
//! ```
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

use super::store::ItemStore;
use super::wire::{self, CustodyStatus, Fingerprint, Hello, OfferEntry, Range, Version, WantEntry};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    time::Instant,
};

/// Default session guard, as `ocp.py --guard-s`.
pub const DEFAULT_GUARD: Duration = Duration::from_secs(900);

/// Band that Band 2 sealing applies to (ADR-009).
const PERSONAL_BAND: u8 = 2;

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
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mark(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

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
    PeerError { code: u8, reason: String },
    /// We sent ERROR and closed.
    SentError { code: u8, reason: String },
    /// The link closed mid-session. Partial items are kept.
    LinkClosed { phase: &'static str },
    /// The guard timer ended a stuck session.
    GuardTimeout { phase: &'static str },
    /// Local I/O failure (store or link).
    Io { detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CustodyEvent {
    pub index: u64,
    pub fp: String,
    pub size: u64,
    pub status: CustodyStatus,
    /// Already held complete before this session (spec §4: repairs a custody
    /// slip lost in a broken session).
    pub repeat: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResponderReport {
    pub peer_station: Option<String>,
    pub peer_band: Option<u8>,
    pub version: Option<(u8, u8)>,
    pub offered: usize,
    pub wanted: usize,
    /// Custody records this responder sent, in order.
    pub custody_given: Vec<CustodyEvent>,
    /// (phase, ms since session start): when each phase began, plus "end".
    pub timeline: Vec<(&'static str, u64)>,
    pub end: SessionEnd,
}

#[derive(Debug, Clone, Serialize)]
pub struct CallerReport {
    pub peer_station: Option<String>,
    pub version: Option<(u8, u8)>,
    /// Custody status per offered item, by OFFER index; `None` = no record,
    /// the item stays queued and is offered again next session.
    pub custody: Vec<Option<CustodyStatus>>,
    /// Item bytes framed into ITEM messages this session.
    pub item_bytes_sent: u64,
    /// (phase, ms since session start): when each phase began, plus "end".
    pub timeline: Vec<(&'static str, u64)>,
    pub end: SessionEnd,
}

impl CallerReport {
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
    last_rx: Arc<Mutex<Instant>>,
    phase: Arc<Mutex<&'static str>>,
    started: Instant,
    /// (phase, milliseconds since session start) for each phase entered.
    timeline: Vec<(&'static str, u64)>,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Link<R, W> {
    fn new(r: R, w: W) -> Self {
        Self {
            r,
            w,
            last_rx: Arc::new(Mutex::new(Instant::now())),
            phase: Arc::new(Mutex::new("hello")),
            started: Instant::now(),
            timeline: vec![("hello", 0)],
        }
    }

    fn set_phase(&mut self, p: &'static str) {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner()) = p;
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

    /// Next message. EOF → LinkClosed. A framing error (oversized length,
    /// overlong varint) → ERROR 4. An unknown type → ERROR 4 (0.1 rule).
    async fn recv(&mut self) -> Step<(u8, Vec<u8>)> {
        let got = wire::read_frame(&mut self.r).await;
        *self.last_rx.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        match got {
            Ok(Some((t, body))) => {
                if !wire::is_known_type(t) {
                    return Err(self.fail(wire::ERR_MALFORMED, "unknown message type").await);
                }
                Ok((t, body))
            }
            Ok(None) => Err(Stop(SessionEnd::LinkClosed {
                phase: self.phase(),
            })),
            Err(wire::ReadError::Io(e)) => Err(Stop(SessionEnd::Io {
                detail: e.to_string(),
            })),
            Err(wire::ReadError::Wire(_)) => {
                Err(self.fail(wire::ERR_MALFORMED, "malformed frame").await)
            }
        }
    }

    async fn send(&mut self, bytes: &[u8]) -> Step<()> {
        self.w.write_all(bytes).await.map_err(|e| self.io_stop(e))?;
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
        let _ = self.w.write_all(&wire::encode_error(code, reason)).await;
        let _ = self.w.flush().await;
        Stop(SessionEnd::SentError {
            code,
            reason: reason.to_string(),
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
    peer: &Hello,
) -> Result<Version, (u8, &'static str)> {
    let v = wire::common_version(ours, &peer.versions)
        .ok_or((wire::ERR_NO_COMMON_VERSION, "no common version"))?;
    if peer.sealing != sealing {
        return Err((wire::ERR_SEALING_MISMATCH, "sealing mismatch"));
    }
    Ok(v)
}

// --- responder -------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ResponderConfig {
    pub station: String,
    /// Band announced in our HELLO.
    pub band: u8,
    /// Bands this responder accepts (index = band 0–3).
    pub accepted_bands: [bool; 4],
    /// Fixed deployment setting: Band 2 is sealed (ADR-009). Never negotiated.
    pub sealing: bool,
    /// End the session after this long without a peer message. The Python
    /// prototype's responder has no guard (its TNC adapter waits forever).
    pub idle_guard: Duration,
    pub versions: Vec<Version>,
    /// Largest item this responder will take into its store. A larger item
    /// it does not already hold gets CUSTODY 2 (refused) and is not wanted.
    /// `None` = no limit (the prototype has none). The network-wide message
    /// size limits of ADR-016 are separate and not set here.
    pub max_item_bytes: Option<u64>,
}

impl ResponderConfig {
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
            versions: wire::SUPPORTED_VERSIONS.to_vec(),
            max_item_bytes: None,
        }
    }

    fn accepts(&self, band: u8) -> bool {
        self.accepted_bands
            .get(usize::from(band))
            .copied()
            .unwrap_or(false)
    }
}

/// Run one responder session: read the caller's HELLO and OFFER, want what
/// is not durably held, store ITEM bytes as they arrive, verify, and report
/// custody. Partial items survive a broken session in `store`.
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
    let mut link = Link::new(r, w);
    let mut rep = ResponderReport {
        peer_station: None,
        peer_band: None,
        version: None,
        offered: 0,
        wanted: 0,
        custody_given: Vec::new(),
        timeline: Vec::new(),
        end: SessionEnd::Complete,
    };
    let last_rx = link.last_rx.clone();
    let phase = link.phase.clone();
    let guard = cfg.idle_guard;
    let outcome = tokio::select! {
        r = respond_inner(cfg, store, &mut link, &mut rep) => r,
        p = guard_wait(last_rx, None, guard, phase.clone()) => Err(Stop(SessionEnd::GuardTimeout { phase: p })),
        _ = lost_wait(signals.lost) => Err(Stop(SessionEnd::LinkClosed { phase: current(&phase) })),
    };
    rep.end = match outcome {
        Ok(()) => SessionEnd::Complete,
        Err(Stop(end)) => end,
    };
    link.close().await;
    link.mark("end");
    rep.timeline = std::mem::take(&mut link.timeline);
    rep
}

async fn respond_inner<R, W>(
    cfg: &ResponderConfig,
    store: &ItemStore,
    link: &mut Link<R, W>,
    rep: &mut ResponderReport,
) -> Step<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // HELLO
    let (t, body) = link.recv().await?;
    if t != wire::HELLO {
        return Err(link.fail(wire::ERR_MALFORMED, "expected HELLO").await);
    }
    let peer = match Hello::decode(&body) {
        Ok(h) => h,
        Err(_) => return Err(link.fail(wire::ERR_MALFORMED, "bad HELLO").await),
    };
    rep.peer_station = Some(peer.station.clone());
    rep.peer_band = Some(peer.band);
    let v = match check_hello(&cfg.versions, cfg.sealing, &peer) {
        Ok(v) => v,
        Err((code, why)) => return Err(link.fail(code, why).await),
    };
    rep.version = Some((v.major, v.minor));
    if !cfg.accepts(peer.band) {
        return Err(link.fail(wire::ERR_BAND_REFUSED, "band refused").await);
    }

    // OFFER
    link.set_phase("offer");
    let (t, body) = link.recv().await?;
    if t != wire::OFFER {
        return Err(link.fail(wire::ERR_MALFORMED, "expected OFFER").await);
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

    // Decide per item: already held, refused, or wanted from an offset.
    let mut initial: Vec<(u64, CustodyStatus, bool)> = Vec::new();
    let mut wants: Vec<WantEntry> = Vec::new();
    // index → next expected offset, for wanted items
    let mut expect: HashMap<u64, u64> = HashMap::new();
    // first index of each fingerprint; later duplicates follow its outcome
    let mut first_of: HashMap<Fingerprint, u64> = HashMap::new();
    let mut followers: HashMap<u64, Vec<u64>> = HashMap::new();
    for (i, e) in offer.iter().enumerate() {
        let i = i as u64;
        if let Some(&first) = first_of.get(&e.fp) {
            if e != &offer[first as usize] {
                initial.push((i, CustodyStatus::Refused, false));
                continue;
            }
            followers.entry(first).or_default().push(i);
            continue;
        }
        first_of.insert(e.fp, i);
        // ADR-014 rule 4 / ADR-009: in a sealing deployment an unsealed
        // Band 2 item is never accepted.
        if cfg.sealing && e.band == PERSONAL_BAND && !e.sealed() {
            initial.push((i, CustodyStatus::Refused, false));
            continue;
        }
        if !store.is_complete(&e.fp) && store.have(&e.fp) >= e.size {
            // Every byte arrived but the session broke before verification,
            // or a zero-length item. A mismatch discards and re-wants.
            let st = store.finish_offered(e).map_err(io_stop)?;
            if st == CustodyStatus::Refused || (st == CustodyStatus::Stored && e.size == 0) {
                initial.push((i, st, false));
                continue;
            }
        }
        if store.is_complete(&e.fp) {
            let status = store.confirm_offered(e).map_err(io_stop)?;
            initial.push((i, status, status == CustodyStatus::Stored));
        } else if cfg.max_item_bytes.is_some_and(|max| e.size > max) {
            initial.push((i, CustodyStatus::Refused, false));
        } else {
            let have = store.have(&e.fp);
            expect.insert(i, have);
            wants.push(WantEntry {
                index: i,
                ranges: vec![Range {
                    start: have,
                    length: 0,
                }],
            });
        }
    }
    // Duplicates of an item settled now share its record.
    let settled: Vec<(u64, CustodyStatus, bool)> = initial.clone();
    for (i, st, repeat) in settled {
        for &d in followers.get(&i).into_iter().flatten() {
            initial.push((d, st, repeat));
        }
    }
    initial.sort_by_key(|x| x.0);
    rep.wanted = wants.len();

    let mut out = Hello {
        versions: cfg.versions.clone(),
        caps: vec![],
        station: cfg.station.clone(),
        band: cfg.band,
        sealing: cfg.sealing,
    }
    .encode();
    if !initial.is_empty() {
        let recs: Vec<(u64, CustodyStatus)> = initial.iter().map(|(i, s, _)| (*i, *s)).collect();
        out.extend(wire::encode_custody(&recs));
        for (i, st, repeat) in &initial {
            let e = &offer[*i as usize];
            rep.custody_given.push(CustodyEvent {
                index: *i,
                fp: hex(&e.fp),
                size: e.size,
                status: *st,
                repeat: *repeat,
            });
        }
    }
    out.extend(wire::encode_want(&wants));
    link.send(&out).await?;
    link.flush().await?;

    // ITEM stream until END
    link.set_phase("items");
    let mut done: Vec<(u64, CustodyStatus)> = Vec::new();
    loop {
        let (t, body) = link.recv().await?;
        match t {
            wire::ITEM => {
                let chunk = match wire::decode_item(&body) {
                    Ok(c) => c,
                    Err(_) => return Err(link.fail(wire::ERR_MALFORMED, "bad ITEM").await),
                };
                let Some(next) = expect.get_mut(&chunk.index) else {
                    return Err(link
                        .fail(wire::ERR_MALFORMED, "ITEM index not wanted")
                        .await);
                };
                let e = &offer[chunk.index as usize];
                let end = chunk.offset.checked_add(chunk.data.len() as u64);
                if chunk.offset != *next || end.is_none_or(|end| end > e.size) {
                    return Err(link
                        .fail(wire::ERR_MALFORMED, "ITEM offset out of bounds")
                        .await);
                }
                let end = end.unwrap_or(0);
                if chunk.data.is_empty() {
                    // Same rule as the hardened prototype: an ITEM carries bytes.
                    return Err(link.fail(wire::ERR_MALFORMED, "empty ITEM").await);
                }
                store
                    .write(&e.fp, chunk.offset, chunk.data)
                    .map_err(io_stop)?;
                *next = end;
                if end == e.size {
                    let st = store.finish_offered(e).map_err(io_stop)?;
                    expect.remove(&chunk.index);
                    done.push((chunk.index, st));
                    for &d in followers.get(&chunk.index).into_iter().flatten() {
                        done.push((d, st));
                    }
                }
            }
            wire::END => break,
            wire::ERROR => return Err(peer_error(&body)),
            _ => return Err(link.fail(wire::ERR_MALFORMED, "unexpected message").await),
        }
    }

    // CUSTODY (always sent, possibly empty, as in the prototype)
    link.set_phase("custody");
    link.send(&wire::encode_custody(&done)).await?;
    link.flush().await?;
    for (i, st) in &done {
        let e = &offer[*i as usize];
        rep.custody_given.push(CustodyEvent {
            index: *i,
            fp: hex(&e.fp),
            size: e.size,
            status: *st,
            repeat: false,
        });
    }

    // BYE or link close: either ends the session.
    link.set_phase("bye");
    match link.recv().await {
        Ok(_) | Err(Stop(SessionEnd::LinkClosed { .. })) => Ok(()),
        Err(stop) => Err(stop),
    }
}

fn io_stop(e: std::io::Error) -> Stop {
    Stop(SessionEnd::Io {
        detail: e.to_string(),
    })
}

// --- caller ------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CallerConfig {
    pub station: String,
    /// Band this session serves, announced in HELLO (ADR-014 rule 5).
    pub band: u8,
    pub sealing: bool,
    /// End the session after this long with neither a peer message nor
    /// link progress.
    pub guard: Duration,
    pub versions: Vec<Version>,
}

impl CallerConfig {
    pub fn new(station: impl Into<String>, band: u8, sealing: bool) -> Self {
        Self {
            station: station.into(),
            band,
            sealing,
            guard: DEFAULT_GUARD,
            versions: wire::SUPPORTED_VERSIONS.to_vec(),
        }
    }
}

/// An item to offer: its bytes exactly as sent (compressed, and sealed
/// where Band 2 sealing applies).
#[derive(Debug, Clone)]
pub struct OutItem {
    pub data: Vec<u8>,
    pub band: u8,
    pub sealed: bool,
}

impl OutItem {
    pub fn entry(&self) -> OfferEntry {
        OfferEntry {
            fp: wire::fingerprint(&self.data),
            size: self.data.len() as u64,
            band: self.band,
            flags: if self.sealed { wire::FLAG_SEALED } else { 0 },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfferRefused {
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

/// Run one caller session: offer `items`, send what the peer wants, and
/// record custody per item.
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
    check_items(cfg, items)?;
    let mut link = Link::new(r, w);
    let mut rep = CallerReport {
        peer_station: None,
        version: None,
        custody: vec![None; items.len()],
        item_bytes_sent: 0,
        timeline: Vec::new(),
        end: SessionEnd::Complete,
    };
    if let Some(p) = &signals.progress {
        // the link is up: count that as progress, as the PR #46 adapter does
        p.mark();
    }
    let last_rx = link.last_rx.clone();
    let phase = link.phase.clone();
    let outcome = tokio::select! {
        r = call_inner(cfg, items, &mut link, &mut rep) => r,
        p = guard_wait(last_rx, signals.progress, cfg.guard, phase.clone()) => Err(Stop(SessionEnd::GuardTimeout { phase: p })),
        _ = lost_wait(signals.lost) => Err(Stop(SessionEnd::LinkClosed { phase: current(&phase) })),
    };
    rep.end = match outcome {
        Ok(()) => SessionEnd::Complete,
        Err(Stop(end)) => end,
    };
    link.close().await;
    link.mark("end");
    rep.timeline = std::mem::take(&mut link.timeline);
    Ok(rep)
}

async fn call_inner<R, W>(
    cfg: &CallerConfig,
    items: &[OutItem],
    link: &mut Link<R, W>,
    rep: &mut CallerReport,
) -> Step<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let entries: Vec<OfferEntry> = items.iter().map(OutItem::entry).collect();
    let mut out = Hello {
        versions: cfg.versions.clone(),
        caps: vec![],
        station: cfg.station.clone(),
        band: cfg.band,
        sealing: cfg.sealing,
    }
    .encode();
    out.extend(wire::encode_offer(&entries));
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
    let v = match check_hello(&cfg.versions, cfg.sealing, &peer) {
        Ok(v) => v,
        Err((code, why)) => return Err(link.fail(code, why).await),
    };
    rep.version = Some((v.major, v.minor));

    link.set_phase("want");
    let wants = loop {
        let (t, body) = link.recv().await?;
        match t {
            wire::CUSTODY => record_custody(link, rep, &body).await?,
            wire::WANT => match wire::decode_want(&body) {
                Ok(w) => break w,
                Err(_) => return Err(link.fail(wire::ERR_MALFORMED, "bad WANT").await),
            },
            wire::ERROR => return Err(peer_error(&body)),
            _ => return Err(link.fail(wire::ERR_MALFORMED, "unexpected message").await),
        }
    };
    // Validate all requests before sending any item byte.
    let mut requested = HashSet::new();
    for w in &wants {
        let Some(it) = items
            .get(w.index as usize)
            .filter(|_| w.index < items.len() as u64)
        else {
            return Err(link
                .fail(wire::ERR_MALFORMED, "WANT index out of range")
                .await);
        };
        if !requested.insert(w.index) {
            return Err(link.fail(wire::ERR_MALFORMED, "duplicate WANT index").await);
        }
        let size = it.data.len() as u64;
        let mut spans = Vec::with_capacity(w.ranges.len());
        for r in &w.ranges {
            let ok = r.start <= size
                && (r.length == 0 || r.start.checked_add(r.length).is_some_and(|e| e <= size));
            if !ok {
                return Err(link
                    .fail(wire::ERR_MALFORMED, "WANT range out of bounds")
                    .await);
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
            return Err(link
                .fail(wire::ERR_MALFORMED, "overlapping WANT ranges")
                .await);
        }
    }

    link.set_phase("items");
    // Keep writes coalesced for Mercury while bounding the staging buffer.
    // Send each batch through the normal link path so the session guard
    // can interrupt a stalled transfer.
    const BATCH_BYTES: usize = 64 * 1024;
    let mut burst = Vec::with_capacity(BATCH_BYTES);
    for w in &wants {
        let data = &items[w.index as usize].data;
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
                let frame = wire::encode_item(w.index, o as u64, &data[o..e]);
                if burst.len() + frame.len() > BATCH_BYTES {
                    link.send(&burst).await?;
                    burst.clear();
                }
                burst.extend(frame);
                rep.item_bytes_sent += (e - o) as u64;
                o = e;
            }
        }
    }
    burst.extend(wire::encode_empty(wire::END));
    link.send(&burst).await?;
    link.flush().await?;

    link.set_phase("custody");
    // The guard counts from here, as the prototype resets last_rx after END.
    *link.last_rx.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    let (t, body) = link.recv().await?;
    match t {
        wire::CUSTODY => record_custody(link, rep, &body).await?,
        wire::ERROR => return Err(peer_error(&body)),
        _ => return Err(link.fail(wire::ERR_MALFORMED, "expected CUSTODY").await),
    }
    link.send(&wire::encode_empty(wire::BYE)).await?;
    link.flush().await?;
    Ok(())
}

async fn record_custody<R, W>(
    link: &mut Link<R, W>,
    rep: &mut CallerReport,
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
    // Validate the whole record before applying any of it.
    if recs.iter().any(|(i, _)| *i >= rep.custody.len() as u64) {
        return Err(link
            .fail(wire::ERR_MALFORMED, "CUSTODY index out of range")
            .await);
    }
    for (i, st) in recs {
        rep.custody[i as usize] = Some(st);
    }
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
