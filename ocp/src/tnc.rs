// SPDX-License-Identifier: AGPL-3.0-only
//! Byte-stream adapter to Mercury's VARA-style TCP TNC (control port P,
//! data port P+1, on loopback). Rust port of `lab/s0-sim/mercury_tnc.py`,
//! including the Station PR #46 link-progress signal: a falling `BUFFER`
//! value on the control port means the peer's ARQ confirmed bytes.
//!
//! No Mercury change and no Mercury fork (ADR-014 rule 1): this speaks the
//! Mercury's standard (VARA-compatible) TNC interface. Mercury serves one TNC
//! client, so only one OCP process may use a modem at a time.

use super::session::{LinkProgress, LinkSignals, TxTime};
use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    io,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        tcp::{OwnedReadHalf, OwnedWriteHalf},
        TcpStream,
    },
    sync::{mpsc, watch},
    time::{sleep, timeout, Instant},
};

#[derive(Default)]
struct BufferState {
    value: Option<u64>,
    saw_nonzero: bool,
}

/// Reads the TNC's last `BUFFER` line (station #810). The default has seen
/// none.
#[derive(Clone, Default)]
pub struct TxBacklog(Arc<Mutex<BufferState>>);

impl TxBacklog {
    /// Bytes the TNC still held for the peer when it last said so: not yet
    /// confirmed by the peer's ARQ. They include the session's own messages,
    /// not only item bytes. `None` when it sent no `BUFFER` on this link.
    pub fn bytes(&self) -> Option<u64> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).value
    }
}

/// Our own transmit time, summed from Mercury's `PTT ON` and `PTT OFF`
/// control lines (station #713). Mercury sends them on every key and unkey,
/// whether or not it drives a radio. The lines carry no timestamp, so each
/// is timed when it is read here.
///
/// The count covers one attempt. It starts again at `LISTEN ON`, and
/// [`listen`] and [`StationTnc::end_session`] start it right after each
/// session's teardown, without a command, because Mercury may still be
/// listening and a new call's ACCEPT can key before the next `LISTEN ON`
/// goes out. A dial's `CONNECT` does not restart it: a listening Mercury
/// keys only to answer a call, so between that start and our first
/// `CONNECT` the count holds nothing, or an inbound ACCEPT already under
/// way (or one that never connected), which is real airtime and in no
/// other figure. So a caller's CALL keydowns before `CONNECTED` count, as
/// do those of attempts that failed before the one that connected, and a
/// responder's ACCEPT counts. A failed dial's count is returned in
/// [`Dial::Failed`] before its `LISTEN ON` starts the next one. When an
/// inbound call wins the race with our dial ([`Dial::Inbound`]), that
/// session's report keeps our CALL keydowns, counted once.
///
/// The boundary between one session and the next is the `DISCONNECTED`
/// line itself, kept when it is read: a reading after it gives the count
/// at that line, and a restart after the teardown keeps what came after
/// it. So the next call's ACCEPT, which can arrive in the same read as
/// `DISCONNECTED`, before the teardown runs, still counts for that call.
/// A `CONNECTED`, or a `CONNECT` of ours, ends that frozen reading; the
/// teardown restart still subtracts only up to the `DISCONNECTED`, even
/// when the next call has connected before it runs. Each `DISCONNECTED`'s
/// figure and boundary are kept by link until that session's teardown, so
/// a next call that connects and ends before it still has its own (see
/// [`PttState::restart_after_teardown`]). A `PTT ON`
/// still open at `DISCONNECTED` is closed then. A lost line is never
/// guessed: a `PTT OFF` with no `PTT ON` adds a keydown and no time, and a
/// second `PTT ON` adds a keydown and the time is counted from it (the
/// earlier one's `OFF` was lost, so its time is not counted). Both are
/// logged.
#[derive(Debug, Default)]
struct PttState {
    /// A PTT line arrived on this control connection: the TNC reports PTT.
    seen: bool,
    /// When the open keydown began.
    keyed_since: Option<Instant>,
    /// Closed keydowns in this count, in total and per UTC day.
    tx: Keyed,
    /// `PTT ON` lines, and `PTT OFF` lines without one, in this count.
    keydowns: u32,
    /// The count when the link last reported `DISCONNECTED`, while no
    /// `CONNECTED` and no `CONNECT` of ours has followed: the figure of the
    /// session that ended there.
    /// Lines read after it (the next call's ACCEPT can arrive in the same
    /// read) are counted on top, and [`PttState::restart_after_teardown`]
    /// keeps only those.
    at_disconnect: Option<(Keyed, u32, bool)>,
    /// `CONNECTED` lines read on this control connection: names the link a
    /// session runs on (see [`PttMeter::link`]).
    link: u64,
    /// The count at each recent `DISCONNECTED`, by the link it ended,
    /// oldest first: at most [`ENDED_KEPT`]. A session on that link reads
    /// its figure here, whatever was read after it, and its teardown
    /// subtracts it.
    ended: VecDeque<Ended>,
    /// The host's wall clock (Unix ms) at an [`Instant`]: the last line
    /// read, so the UTC day of a keydown is the one it was keyed on
    /// (station #755). `None`: the wall clock now.
    wall: Option<(Instant, i64)>,
}

/// Milliseconds in a UTC day.
const DAY_MS: i64 = 86_400_000;

/// Time keyed (station #713), and the same time per UTC day it was keyed
/// on (station #755): a keydown across midnight is split at it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Keyed {
    total: Duration,
    days: BTreeMap<i64, Duration>,
}

impl Keyed {
    /// Add a keydown of `d` that ended at `end_ms` (Unix ms).
    fn add(&mut self, d: Duration, end_ms: i64) {
        self.total += d;
        for (day, part) in split_days(end_ms, d) {
            *self.days.entry(day).or_default() += part;
        }
    }

    /// Take away `earlier`, a count this one grew from.
    fn sub(&mut self, earlier: &Keyed) {
        self.total = self.total.saturating_sub(earlier.total);
        for (day, part) in &earlier.days {
            if let Some(v) = self.days.get_mut(day) {
                *v = v.saturating_sub(*part);
            }
        }
        self.days.retain(|_, v| !v.is_zero());
    }

    fn ms(&self) -> u64 {
        u64::try_from(self.total.as_millis()).unwrap_or(u64::MAX)
    }

    /// Milliseconds per UTC day, oldest first, adding up to [`Self::ms`]
    /// exactly: the last day takes what rounding left over.
    fn day_ms(&self) -> Vec<(i64, u64)> {
        let total = self.ms();
        let mut sum = 0u64;
        let n = self.days.len();
        let mut out = Vec::with_capacity(n);
        for (i, (day, d)) in self.days.iter().enumerate() {
            let left = total - sum;
            let ms = if i + 1 == n {
                left
            } else {
                u64::try_from(d.as_millis()).unwrap_or(u64::MAX).min(left)
            };
            sum += ms;
            out.push((*day, ms));
        }
        out
    }
}

/// `d`, which ended at `end_ms` (Unix ms), per UTC day, newest first. A
/// part belongs to the day it started in, so one ending at midnight
/// exactly is all on the day before.
fn split_days(end_ms: i64, d: Duration) -> Vec<(i64, Duration)> {
    let mut out = Vec::new();
    let mut left = d;
    let mut end = end_ms;
    while !left.is_zero() {
        let day = end.saturating_sub(1).div_euclid(DAY_MS);
        let start = day.saturating_mul(DAY_MS);
        let room = Duration::from_millis(u64::try_from(end - start).unwrap_or(0));
        let part = if room.is_zero() { left } else { left.min(room) };
        out.push((day, part));
        left -= part;
        end = start;
    }
    out
}

/// The host's wall clock, Unix ms.
fn wall_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// How many links' `DISCONNECTED` counts [`PttState`] keeps. Only calls
/// that connect and end while one session is still tearing down need one.
const ENDED_KEPT: usize = 8;

/// The count at one link's `DISCONNECTED`, in the current count's terms.
#[derive(Debug)]
struct Ended {
    link: u64,
    tx: Keyed,
    keydowns: u32,
    seen: bool,
    /// The session's teardown has not yet subtracted it, and no restart
    /// has dropped it since: [`PttState::restart_after_teardown`] can.
    boundary: bool,
}

impl Ended {
    fn tx_time(&self) -> TxTime {
        tx_time(&self.tx, self.keydowns, self.seen)
    }
}

/// The reading of a count: `tx_ms` only once a PTT line was seen.
fn tx_time(tx: &Keyed, keydowns: u32, seen: bool) -> TxTime {
    TxTime {
        tx_ms: seen.then(|| tx.ms()),
        keydowns,
    }
}

/// [`TxTime::tx_ms`] per UTC day it was keyed on, oldest first, adding up
/// to it exactly; empty when it is `None` (station #755).
pub type TxDays = Vec<(i64, u64)>;

fn tx_days(tx: &Keyed, seen: bool) -> TxDays {
    if seen {
        tx.day_ms()
    } else {
        Vec::new()
    }
}

impl PttState {
    /// Start a new count.
    fn restart(&mut self) {
        self.keyed_since = None;
        self.tx = Keyed::default();
        self.keydowns = 0;
        self.at_disconnect = None;
        for e in &mut self.ended {
            e.boundary = false;
        }
    }

    /// Start a new count after the teardown of the session on `link`: drop
    /// what was counted up to that link's `DISCONNECTED`, and keep what
    /// came after it, an open keydown included. A later call that has
    /// connected, or connected and ended, by then keeps its own count and
    /// figure. Without a `DISCONNECTED` on `link` (the control connection
    /// closed), drop everything.
    fn restart_after_teardown(&mut self, link: u64) {
        let Some(i) = self.ended.iter().position(|e| e.link == link && e.boundary) else {
            self.restart();
            return;
        };
        let (tx, keydowns) = (self.ended[i].tx.clone(), self.ended[i].keydowns);
        for e in self.ended.iter_mut().take(i + 1) {
            e.boundary = false;
        }
        let later = self.ended.len() > i + 1;
        for e in self.ended.iter_mut().skip(i + 1) {
            e.tx.sub(&tx);
            e.keydowns = e.keydowns.saturating_sub(keydowns);
        }
        self.tx.sub(&tx);
        self.keydowns = self.keydowns.saturating_sub(keydowns);
        // A later call's frozen reading stays, less this session's count.
        self.at_disconnect = self
            .at_disconnect
            .take()
            .filter(|_| later)
            .map(|(mut t, k, seen)| {
                t.sub(&tx);
                (t, k.saturating_sub(keydowns), seen)
            });
    }

    /// A command we sent to the TNC.
    fn command(&mut self, cmd: &str) {
        if cmd == "LISTEN ON" {
            self.restart();
        } else if cmd.starts_with("CONNECT ") {
            // A new dial attempt: the session that ended at the last
            // DISCONNECTED is over, and this attempt counts on top.
            self.at_disconnect = None;
        }
    }

    /// A line from the TNC, read at `now`.
    fn line(&mut self, line: &str, now: Instant) {
        match line {
            "PTT ON" => {
                self.seen = true;
                self.keydowns = self.keydowns.saturating_add(1);
                if self.keyed_since.replace(now).is_some() {
                    eprintln!(
                        "[ocp tnc {}] PTT ON while keyed: its PTT OFF was lost; \
                         TX is counted from this PTT ON",
                        ts()
                    );
                }
            }
            "PTT OFF" => {
                self.seen = true;
                match self.keyed_since.take() {
                    Some(t) => {
                        let wall = self.wall_ms(now);
                        self.tx.add(now.saturating_duration_since(t), wall);
                    }
                    None => {
                        self.keydowns = self.keydowns.saturating_add(1);
                        eprintln!(
                            "[ocp tnc {}] PTT OFF without PTT ON: a keydown whose \
                             PTT ON was lost; no TX time counted for it",
                            ts()
                        );
                    }
                }
            }
            "DISCONNECTED" => {
                self.close(now);
                self.at_disconnect = Some((self.tx.clone(), self.keydowns, self.seen));
                // A second DISCONNECTED on one link (no CONNECTED between)
                // replaces the first, as the later end of that link.
                let link = self.link;
                self.ended.retain(|e| e.link != link);
                if self.ended.len() == ENDED_KEPT {
                    self.ended.pop_front();
                }
                self.ended.push_back(Ended {
                    link,
                    tx: self.tx.clone(),
                    keydowns: self.keydowns,
                    seen: self.seen,
                    boundary: true,
                });
            }
            l if l.starts_with("CONNECTED") => {
                self.at_disconnect = None;
                self.link += 1;
            }
            _ => {}
        }
    }

    /// Close an open keydown at `now`.
    fn close(&mut self, now: Instant) {
        if let Some(t) = self.keyed_since.take() {
            let wall = self.wall_ms(now);
            self.tx.add(now.saturating_duration_since(t), wall);
        }
    }

    /// The wall clock (Unix ms) at `now`, from the last line's reading.
    fn wall_ms(&self, now: Instant) -> i64 {
        let Some((at, ms)) = self.wall else {
            return wall_now_ms();
        };
        let ms_of = |d: Duration| i64::try_from(d.as_millis()).unwrap_or(i64::MAX);
        if now >= at {
            ms.saturating_add(ms_of(now - at))
        } else {
            ms.saturating_sub(ms_of(at - now))
        }
    }

    /// The count so far, with an open keydown counted up to `now`. After
    /// a `DISCONNECTED` with no `CONNECTED` since, the count at that
    /// `DISCONNECTED`.
    fn reading(&self, now: Instant) -> (Keyed, u32, bool) {
        if let Some(r) = &self.at_disconnect {
            return r.clone();
        }
        let mut tx = self.tx.clone();
        if let Some(t) = self.keyed_since {
            tx.add(now.saturating_duration_since(t), self.wall_ms(now));
        }
        (tx, self.keydowns, self.seen)
    }

    /// [`Self::reading`] as a [`TxTime`].
    fn at(&self, now: Instant) -> TxTime {
        let (tx, keydowns, seen) = self.reading(now);
        tx_time(&tx, keydowns, seen)
    }

    /// [`Self::at`] and its [`TxDays`], from one reading.
    fn at_by_day(&self, now: Instant) -> (TxTime, TxDays) {
        let (tx, keydowns, seen) = self.reading(now);
        (tx_time(&tx, keydowns, seen), tx_days(&tx, seen))
    }
}

/// A handle on a TNC's PTT count (station #713), for a session to read at
/// its end. See [`Control::tx_time`]. The handle in a session's
/// [`Control::signals`] is pinned to the link of the `CONNECTED` line that
/// started the session.
#[derive(Clone)]
pub struct PttMeter {
    state: Arc<Mutex<PttState>>,
    pinned: Option<u64>,
}

impl std::fmt::Debug for PttMeter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PttMeter").field(&self.tx_time()).finish()
    }
}

impl PttMeter {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(PttState::default())),
            pinned: None,
        }
    }

    /// This meter, pinned to `link`: [`PttMeter::link`] then answers that.
    pub(crate) fn on_link(&self, link: u64) -> Self {
        Self {
            state: self.state.clone(),
            pinned: Some(link),
        }
    }

    /// A control line from the TNC, read now.
    pub(crate) fn line(&self, line: &str) {
        let now = Instant::now();
        let mut p = self.lock();
        p.wall = Some((now, wall_now_ms()));
        p.line(line, now);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PttState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Our TX time in the current count, with a keydown still open counted
    /// up to now. `tx_ms` is `None` while no PTT line has arrived on this
    /// control connection.
    pub fn tx_time(&self) -> TxTime {
        self.lock().at(Instant::now())
    }

    /// The session's link: the one this handle is pinned to, else the
    /// latest `CONNECTED` read. A session takes it when it starts and reads
    /// its figure with [`PttMeter::tx_time_on`].
    pub fn link(&self) -> u64 {
        self.pinned.unwrap_or_else(|| self.lock().link)
    }

    /// Our TX time for a session on `link`: the figure at that link's
    /// `DISCONNECTED` once it has been read, even if the next call's lines
    /// (its ACCEPT, its `CONNECTED`) were read after it; otherwise as
    /// [`PttMeter::tx_time`].
    pub fn tx_time_on(&self, link: u64) -> TxTime {
        let p = self.lock();
        match p.ended.iter().rev().find(|e| e.link == link) {
            Some(e) => e.tx_time(),
            None => p.at(Instant::now()),
        }
    }

    /// [`Self::tx_time_on`] and the same figure per UTC day it was keyed
    /// on (station #755), from one reading.
    pub fn tx_time_by_day_on(&self, link: u64) -> (TxTime, TxDays) {
        let p = self.lock();
        match p.ended.iter().rev().find(|e| e.link == link) {
            Some(e) => (e.tx_time(), tx_days(&e.tx, e.seen)),
            None => p.at_by_day(Instant::now()),
        }
    }

    /// [`Self::tx_time`] and the same figure per UTC day (station #755).
    pub fn tx_time_by_day(&self) -> (TxTime, TxDays) {
        self.lock().at_by_day(Instant::now())
    }
}

/// The TNC control connection.
pub struct Control {
    w: OwnedWriteHalf,
    /// Each control line, with the link count after it was read.
    lines: mpsc::UnboundedReceiver<(String, u64)>,
    /// The link of the last `CONNECTED` line taken from `lines`: the one a
    /// session on this control connection runs on (station #713).
    taken_link: u64,
    disc: watch::Receiver<bool>,
    buffer: Arc<Mutex<BufferState>>,
    progress: LinkProgress,
    ptt: PttMeter,
}

/// Wall-clock time for log lines, so adapter events can be lined up with
/// the simulator's and the prototype's logs.
fn ts() -> String {
    let t = time::OffsetDateTime::now_utc();
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        t.hour(),
        t.minute(),
        t.second(),
        t.millisecond()
    )
}

/// The TNC address: loopback, unless `OCEANMAIL_TNC_HOST` names another
/// host (the packaged two-Station lab test reaches a shared lab modem on the
/// Docker host this way). Mercury itself serves one TNC client either way.
fn loopback(port: u16) -> (String, u16) {
    let host = std::env::var("OCEANMAIL_TNC_HOST")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .unwrap_or_else(|| Ipv4Addr::LOCALHOST.to_string());
    (host, port)
}

/// Parse a `BUFFER n` line.
pub fn parse_buffer_line(line: &str) -> Option<u64> {
    line.strip_prefix("BUFFER ")?.trim().parse().ok()
}

impl Control {
    /// Open the TNC control connection on `port` (10 s connect timeout) and
    /// start reading its lines in the background.
    pub async fn connect(port: u16) -> io::Result<Self> {
        let s = timeout(Duration::from_secs(10), TcpStream::connect(loopback(port)))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TNC control connect"))??;
        let (r, w) = s.into_split();
        let (tx, lines) = mpsc::unbounded_channel();
        let (disc_tx, disc) = watch::channel(false);
        let buffer = Arc::new(Mutex::new(BufferState::default()));
        let progress = LinkProgress::new();
        let ptt = PttMeter::new();
        tokio::spawn(read_control(
            r,
            tx,
            disc_tx,
            buffer.clone(),
            progress.clone(),
            ptt.clone(),
        ));
        Ok(Self {
            w,
            lines,
            taken_link: 0,
            disc,
            buffer,
            progress,
            ptt,
        })
    }

    /// Send one TNC command; the trailing `\r` is added here. `LISTEN ON`
    /// starts a new PTT count.
    pub async fn send(&mut self, cmd: &str) -> io::Result<()> {
        self.ptt.lock().command(cmd);
        self.send_keeping_tx_count(cmd).await
    }

    /// [`Control::send`] without starting a new PTT count.
    async fn send_keeping_tx_count(&mut self, cmd: &str) -> io::Result<()> {
        self.w.write_all(format!("{cmd}\r").as_bytes()).await
    }

    /// Our own TX time since the current attempt started, from Mercury's
    /// PTT lines (station #713): see [`PttMeter::tx_time`].
    pub fn tx_time(&self) -> TxTime {
        self.ptt.tx_time()
    }

    /// [`Self::tx_time`] and the same figure per UTC day (station #755).
    pub fn tx_time_by_day(&self) -> (TxTime, TxDays) {
        self.ptt.tx_time_by_day()
    }

    /// Start a new PTT count without sending anything to the TNC: for a
    /// responder that keeps listening between sessions (station #713).
    /// Called after the teardown of the session on the last `CONNECTED`
    /// taken from `lines`.
    pub fn restart_tx_count(&self) {
        self.ptt.lock().restart_after_teardown(self.taken_link);
    }

    /// Wait for a line matching `pred`. `None` on timeout or when the
    /// control connection closed.
    pub async fn wait_line(
        &mut self,
        pred: impl Fn(&str) -> bool,
        limit: Duration,
    ) -> Option<String> {
        let end = Instant::now() + limit;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match timeout(left, self.lines.recv()).await {
                Ok(Some((l, link))) => {
                    self.took(&l, link);
                    if pred(&l) {
                        return Some(l);
                    }
                }
                Ok(None) | Err(_) => return None,
            }
        }
    }

    /// Note the link of a `CONNECTED` line taken from `lines`.
    fn took(&mut self, line: &str, link: u64) {
        if line.starts_with("CONNECTED") {
            self.taken_link = link;
        }
    }

    /// `true` once the TNC reported `DISCONNECTED` or the control
    /// connection closed.
    pub fn disconnected(&self) -> bool {
        *self.disc.borrow()
    }

    /// The TNC's transmit backlog, for a display.
    pub fn tx_backlog(&self) -> TxBacklog {
        TxBacklog(self.buffer.clone())
    }

    /// Link signals for a session on this TNC: ARQ progress (a falling
    /// `BUFFER`), link loss, and our TX time from the PTT lines.
    pub fn signals(&self) -> LinkSignals {
        LinkSignals {
            progress: Some(self.progress.clone()),
            lost: Some(self.disc.clone()),
            preempt: None,
            // The link of the CONNECTED this session was started on, not
            // the latest one read: the reader runs ahead (station #713).
            ptt: Some(self.ptt.on_link(self.taken_link)),
            watch: None,
        }
    }

    async fn wait_disconnected(&mut self, limit: Duration) {
        let mut d = self.disc.clone();
        let _ = timeout(limit, d.wait_for(|v| *v)).await;
    }

    /// Mercury accepts bytes into its TX buffer long before they are on air.
    /// Wait for the buffer to drain (BUFFER 0 after it was non-zero) before
    /// tearing down, then DISCONNECT and wait for DISCONNECTED.
    pub async fn drain_and_disconnect(&mut self, drain_limit: Duration) {
        self.drain_and_hang_up(drain_limit, Hangup::Disconnect)
            .await;
    }

    /// [`Control::drain_and_disconnect`], ending the link with `how`. The
    /// wait for `DISCONNECTED` is [`HANGUP_WAIT`] either way. After an
    /// `ABORT` with no `DISCONNECTED` in [`ABORT_RETRY_AFTER`], `ABORT` is
    /// sent once more, inside Mercury's "ABORT again" window, so that it
    /// stops our `DISCONNECT` frame at once (station #849).
    pub async fn drain_and_hang_up(&mut self, drain_limit: Duration, how: Hangup) {
        self.drain_and_hang_up_within(drain_limit, how, ABORT_RETRY_AFTER, HANGUP_WAIT)
            .await;
    }

    async fn drain_and_hang_up_within(
        &mut self,
        drain_limit: Duration,
        how: Hangup,
        retry_after: Duration,
        wait: Duration,
    ) {
        let t0 = Instant::now();
        let end = t0 + drain_limit;
        while !self.disconnected() && Instant::now() < end {
            let drained = {
                let b = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
                b.saw_nonzero && b.value == Some(0)
            };
            if drained {
                break;
            }
            sleep(Duration::from_millis(500)).await;
        }
        let drained_at = t0.elapsed();
        let mut sent = 0;
        if !self.disconnected() {
            let asked = Instant::now();
            let _ = self.send(how.command()).await;
            sent = 1;
            if how == Hangup::Abort {
                self.wait_disconnected(retry_after.min(wait)).await;
                if !self.disconnected() && asked.elapsed() < wait {
                    eprintln!(
                        "[ocp tnc {}] teardown: no DISCONNECTED {:.1}s after ABORT: ABORT again",
                        ts(),
                        asked.elapsed().as_secs_f64()
                    );
                    let _ = self.send(how.command()).await;
                    sent = 2;
                }
            }
            self.wait_disconnected(wait.saturating_sub(asked.elapsed()))
                .await;
        }
        let command = match sent {
            0 => "none sent".to_string(),
            1 => how.command().to_string(),
            n => format!("{} x{n}", how.command()),
        };
        eprintln!(
            "[ocp tnc {}] teardown: drain {:.1}s, disconnected after {:.1}s ({command})",
            ts(),
            drained_at.as_secs_f64(),
            t0.elapsed().as_secs_f64(),
        );
    }
}

/// How a teardown ends the link with Mercury (station #849).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hangup {
    /// `DISCONNECT`: Mercury first sends everything its ARQ buffer holds,
    /// then reports `DISCONNECTED`. A stop, a lost link and a normal end.
    Disconnect,
    /// `ABORT`: Mercury clears its buffers, cuts the keydown it is in,
    /// sends one `DISCONNECT` frame with no retries so the peer is told, and
    /// reports `DISCONNECTED` at once. A session the radio claim ended.
    Abort,
}

impl Hangup {
    /// The control command.
    pub fn command(self) -> &'static str {
        match self {
            Hangup::Disconnect => "DISCONNECT",
            Hangup::Abort => "ABORT",
        }
    }
}

/// How long a teardown waits for `DISCONNECTED` after its first
/// `DISCONNECT` or `ABORT`, in all.
pub const HANGUP_WAIT: Duration = Duration::from_secs(180);

/// When a teardown sends its second `ABORT`, with no `DISCONNECTED` yet.
/// Mercury v1.9.27 reads an `ABORT` as "ABORT again: our DISCONNECT stops
/// now" only within `ABORT_AGAIN_MS` (30 s, `datalink_arq/arq.c`) of the
/// one that left our `DISCONNECT` frame on the air; later, it is a fresh
/// `ABORT` and the frame plays out. Mercury writes `DISCONNECTED` before it
/// touches the keydown, so a silence this long means it is not answering,
/// and waiting longer buys nothing.
pub const ABORT_RETRY_AFTER: Duration = Duration::from_secs(10);

/// Mercury's `ABORT_AGAIN_MS` at the S0 pin (v1.9.27).
const MERCURY_ABORT_AGAIN: Duration = Duration::from_secs(30);
const _: () = assert!(ABORT_RETRY_AFTER.as_millis() < MERCURY_ABORT_AGAIN.as_millis());

async fn read_control(
    mut r: OwnedReadHalf,
    tx: mpsc::UnboundedSender<(String, u64)>,
    disc: watch::Sender<bool>,
    buffer: Arc<Mutex<BufferState>>,
    progress: LinkProgress,
    ptt: PttMeter,
) {
    let mut pending = String::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = match r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        pending.push_str(&String::from_utf8_lossy(&chunk[..n]).replace('\n', "\r"));
        while let Some(pos) = pending.find('\r') {
            let line = pending[..pos].trim().to_string();
            pending.drain(..=pos);
            if line.is_empty() {
                continue;
            }
            ptt.line(&line);
            if line.starts_with("CONNECTED") {
                *buffer.lock().unwrap_or_else(|e| e.into_inner()) = BufferState::default();
                disc.send_replace(false);
                progress.mark();
            } else if line == "DISCONNECTED" {
                disc.send_replace(true);
            }
            if let Some(v) = parse_buffer_line(&line) {
                let mut b = buffer.lock().unwrap_or_else(|e| e.into_inner());
                if v > 0 {
                    b.saw_nonzero = true;
                }
                // BUFFER falls when the peer confirms bytes: link progress.
                if b.value.is_some_and(|prev| v < prev) {
                    progress.mark();
                }
                b.value = Some(v);
            }
            let link = ptt.link();
            let _ = tx.send((line, link));
        }
    }
    // Control connection gone: treat as link lost.
    ptt.lock().close(Instant::now());
    disc.send_replace(true);
}

async fn connect_data(port: u16) -> io::Result<TcpStream> {
    let data_port = port
        .checked_add(1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "TNC port"))?;
    timeout(
        Duration::from_secs(10),
        TcpStream::connect(loopback(data_port)),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TNC data connect"))?
}

/// How long a fresh data connection is watched for an immediate close.
const REFUSAL_CHECK: Duration = Duration::from_millis(500);

/// Connect to the TNC data port. Mercury accepts and at once closes a data
/// connection it refuses (another client still holds the port), so a
/// connection that reads EOF within `REFUSAL_CHECK` is closed and retried,
/// up to `tries` times, one second apart (same rule as the S0 adapter fix in
/// `mercury_tnc.py`, station PR #56).
async fn open_data_tries(port: u16, tries: u32) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::ConnectionRefused, "TNC data port refused");
    for _ in 0..tries.max(1) {
        match connect_data(port).await {
            Ok(s) => {
                if !refused(&s).await {
                    return Ok(s);
                }
                eprintln!(
                    "[ocp tnc {}] data port refused the connection; retrying",
                    ts()
                );
                drop(s);
            }
            Err(e) => last = e,
        }
        sleep(Duration::from_secs(1)).await;
    }
    Err(last)
}

/// Whether Mercury refused this data connection: it reads EOF (or reset)
/// within `REFUSAL_CHECK`.
async fn refused(s: &TcpStream) -> bool {
    let mut b = [0u8; 1];
    match timeout(REFUSAL_CHECK, s.peek(&mut b)).await {
        Err(_) => false,    // open, nothing to read yet
        Ok(Ok(0)) => true,  // EOF: refused
        Ok(Ok(_)) => false, // data waiting
        Ok(Err(_)) => true, // reset
    }
}

async fn open_data(port: u16) -> io::Result<TcpStream> {
    open_data_tries(port, 60).await
}

/// How [`call`] places an outgoing call. [`CallOptions::new`] gives the
/// prototype's defaults.
#[derive(Debug, Clone)]
pub struct CallOptions {
    /// TNC control port; the data port is `port + 1`.
    pub port: u16,
    /// Our call sign, sent as `MYCALL`.
    pub mycall: String,
    /// The call sign to `CONNECT` to.
    pub peer: String,
    /// `CONNECT` attempts before giving up (at least 1; default 3).
    pub connect_attempts: u32,
    /// How long each attempt waits for `CONNECTED` (default 120 s).
    pub connect_timeout: Duration,
    /// Longest wait for Mercury's TX buffer to drain before disconnecting
    /// (default 2 h); see [`Control::drain_and_disconnect`].
    pub drain_timeout: Duration,
}

impl CallOptions {
    /// Options for calling `peer` as `mycall` on TNC `port`, with the
    /// default attempts and timeouts.
    pub fn new(port: u16, mycall: impl Into<String>, peer: impl Into<String>) -> Self {
        Self {
            port,
            mycall: mycall.into(),
            peer: peer.into(),
            connect_attempts: 3,
            connect_timeout: Duration::from_secs(120),
            drain_timeout: Duration::from_secs(7200),
        }
    }
}

/// An established outgoing Mercury session.
pub struct CallSession {
    /// The TNC control connection.
    pub ctl: Control,
    /// The TNC data connection that carries the OCP session's bytes.
    pub data: TcpStream,
}

/// Connect to `peer`. `Ok(None)` when every connect attempt failed (no
/// session; the prototype exits 3 for this).
pub async fn call(o: &CallOptions) -> io::Result<Option<CallSession>> {
    let mut ctl = Control::connect(o.port).await?;
    ctl.send(&format!("MYCALL {}", o.mycall)).await?;
    ctl.send("LISTEN OFF").await?;
    // Connect the data port, but check it for a refusal only after CONNECT
    // has gone out: the check waits REFUSAL_CHECK, and holding CONNECT back
    // for it shifts the whole session in time (in S0 that alone changes
    // which fading the session meets). The link handshake takes seconds, so
    // a refused data connection is reopened before CONNECTED.
    let mut data = connect_data(o.port).await?;
    let mut checked = false;
    for attempt in 1..=o.connect_attempts.max(1) {
        ctl.send(&format!("CONNECT {} {}", o.mycall, o.peer))
            .await?;
        if !checked {
            checked = true;
            if refused(&data).await {
                eprintln!(
                    "[ocp tnc {}] data port refused the connection; retrying",
                    ts()
                );
                drop(data);
                data = open_data(o.port).await?;
            }
        }
        let ln = ctl
            .wait_line(
                |l| l.starts_with("CONNECTED") || l == "DISCONNECTED",
                o.connect_timeout,
            )
            .await;
        if ln.as_deref().is_some_and(|l| l.starts_with("CONNECTED")) {
            eprintln!(
                "[ocp tnc {}] {} (attempt {attempt})",
                ts(),
                ln.as_deref().unwrap_or("")
            );
            return Ok(Some(CallSession { ctl, data }));
        }
        eprintln!(
            "[ocp tnc {}] connect attempt {attempt} failed: {ln:?}",
            ts()
        );
    }
    Ok(None)
}

/// Listen for inbound sessions forever, running `handler` on each one's
/// data stream. Mirrors `mercury_tnc.py listen`: a fresh data connection
/// per session, reconnect to the TNC when the control port closes.
pub async fn listen<F, Fut>(port: u16, mycall: &str, mut handler: F) -> io::Result<()>
where
    F: FnMut(TcpStream, LinkSignals) -> Fut,
    // The handler hands the data stream back, so it stays open until the
    // TNC has disconnected (as the Python adapter does).
    Fut: Future<Output = TcpStream>,
{
    // Retry the TNC with backoff (1 s doubling to 60 s) while it is absent.
    let mut backoff = Duration::from_secs(1);
    loop {
        let session = async {
            let mut ctl = Control::connect(port).await?;
            ctl.send(&format!("MYCALL {mycall}")).await?;
            ctl.send("LISTEN ON").await?;
            let mut data = open_data(port).await?;
            eprintln!(
                "[ocp tnc {}] listening on TNC port {port} as {mycall}",
                ts()
            );
            loop {
                let Some(ln) = ctl
                    .wait_line(
                        |l| l.starts_with("CONNECTED"),
                        Duration::from_secs(u64::MAX / 4),
                    )
                    .await
                else {
                    break;
                };
                eprintln!("[ocp tnc {}] {ln}", ts());
                let old = handler(data, ctl.signals()).await;
                if !ctl.disconnected() {
                    let _ = ctl.send("DISCONNECT").await;
                    ctl.wait_disconnected(Duration::from_secs(120)).await;
                }
                drop(old);
                // The next inbound session's count starts here, with no
                // LISTEN ON sent (station #713): its ACCEPT keydown counts,
                // this session's keydowns don't.
                ctl.restart_tx_count();
                // Mercury may refuse a new data connection until it has
                // dropped the old one; open_data retries that.
                match open_data(port).await {
                    Ok(d) => data = d,
                    Err(e) => {
                        eprintln!("[ocp tnc {}] could not reopen the data port: {e}", ts());
                        break;
                    }
                }
            }
            Ok::<(), io::Error>(())
        };
        match session.await {
            Ok(()) => backoff = Duration::from_secs(1),
            Err(e) => {
                eprintln!(
                    "[ocp tnc {}] TNC connection: {e}; retry in {}s",
                    ts(),
                    backoff.as_secs()
                );
            }
        }
        sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}

/// How long a cancelled dial attempt waits for `DISCONNECTED` (station #643).
const DIAL_CANCEL_WAIT: Duration = Duration::from_secs(2);

/// Outcome of [`StationTnc::dial`].
#[derive(Debug, PartialEq, Eq)]
pub enum Dial {
    /// The call was answered; the session is ready.
    Connected,
    /// Another station's call arrived first; carries its call sign.
    Inbound(String),
    /// Every attempt failed; no session. Carries the dial's own TX time
    /// from the PTT lines (station #713), read before `dial` listens again:
    /// the CALLs of a failed dial are airtime too.
    Failed(TxTime),
}

/// What [`StationTnc::next_event`] saw.
#[derive(Debug, PartialEq, Eq)]
pub enum TncEvent {
    /// A peer connected to us; carries its call sign from the `CONNECTED`
    /// line (the token that is not our own).
    Inbound(String),
    /// Nothing happened within the wait.
    Idle,
    /// The TNC control connection closed.
    Closed,
}

/// The peer named on a `CONNECTED a b [bw]` line: the call sign that is
/// not `mycall` (case-insensitive), lowercased as Grid names are (ADR-011).
/// `None` when the line names no other. A digits-only token is the
/// bandwidth, never a call sign, so `CONNECTED a  2300` (empty peer field,
/// #751) names no other.
pub fn connected_peer(line: &str, mycall: &str) -> Option<String> {
    let mut t = line.split_whitespace();
    if t.next() != Some("CONNECTED") {
        return None;
    }
    let (a, b) = (t.next()?, t.next());
    [Some(a), b]
        .into_iter()
        .flatten()
        .filter(|c| !c.bytes().all(|x| x.is_ascii_digit()))
        .find(|c| !c.eq_ignore_ascii_case(mycall))
        .map(str::to_ascii_lowercase)
}

/// One Station's single TNC client that both answers and places calls
/// (Mercury serves one TNC client). Every
/// session gets a fresh data connection.
pub struct StationTnc {
    port: u16,
    mycall: String,
    /// The TNC control connection.
    pub ctl: Control,
    data: Option<TcpStream>,
    /// The TX count of the last dial that ended with an I/O error (station
    /// #754): see [`StationTnc::dial_error_tx`].
    dial_error_tx: Option<TxTime>,
    /// The per-UTC-day split of the last dial's count that got no session,
    /// [`Dial::Failed`] or an I/O error (station #755): see
    /// [`Self::failed_dial_days`].
    failed_dial_days: TxDays,
    /// Whether the Station answers calls now (station #878); asked before
    /// every `LISTEN ON`.
    may_listen: MayListen,
    /// What the TNC was last told.
    listening: bool,
}

/// See [`StationTnc::open_with`].
pub type MayListen = Box<dyn Fn() -> bool + Send + Sync>;

impl StationTnc {
    /// Connect, set MYCALL, LISTEN ON and open the data port.
    pub async fn open(port: u16, mycall: &str) -> io::Result<Self> {
        Self::open_with(port, mycall, Box::new(|| true)).await
    }

    /// [`Self::open`] for a Station that may not always answer calls
    /// (station #878): where it would say `LISTEN ON` it says `LISTEN OFF`
    /// while `may_listen` gives false. Mercury accepts a call by itself when
    /// it listens, so this is the only way not to transmit an answer.
    /// [`Self::update_listening`] follows a change between sessions.
    pub async fn open_with(port: u16, mycall: &str, may_listen: MayListen) -> io::Result<Self> {
        let mut ctl = Control::connect(port).await?;
        ctl.send(&format!("MYCALL {mycall}")).await?;
        let listening = may_listen();
        ctl.send(listen_command(listening)).await?;
        let data = open_data(port).await?;
        eprintln!(
            "[ocp tnc {}] Station on TNC port {port} as {mycall}: {}",
            ts(),
            if listening {
                "listening"
            } else {
                "not answering calls"
            }
        );
        Ok(Self {
            port,
            mycall: mycall.to_string(),
            ctl,
            data: Some(data),
            dial_error_tx: None,
            failed_dial_days: TxDays::new(),
            may_listen,
            listening,
        })
    }

    /// Tell the TNC when `may_listen` has changed its answer since. Gives
    /// whether the Station listens now. Between sessions only.
    pub async fn update_listening(&mut self) -> io::Result<bool> {
        let now = (self.may_listen)();
        if now != self.listening {
            self.listening = now;
            // A call that just came in keeps its PTT count.
            self.ctl.send_keeping_tx_count(listen_command(now)).await?;
        }
        Ok(now)
    }

    /// `LISTEN ON`, or `LISTEN OFF` while the Station may not answer. Either
    /// starts a new PTT count.
    async fn listen(&mut self) -> io::Result<()> {
        self.listening = (self.may_listen)();
        if !self.listening {
            self.ctl.restart_tx_count();
        }
        self.ctl.send(listen_command(self.listening)).await
    }

    /// Wait up to `limit` for an inbound session.
    pub async fn next_event(&mut self, limit: Duration) -> TncEvent {
        let mycall = self.mycall.clone();
        match self
            .ctl
            .wait_line(|l| l.starts_with("CONNECTED"), limit)
            .await
        {
            Some(l) => {
                eprintln!("[ocp tnc {}] inbound {l}", ts());
                TncEvent::Inbound(connected_peer(&l, &mycall).unwrap_or_default())
            }
            None if self.ctl.lines.is_closed() => TncEvent::Closed,
            None => TncEvent::Idle,
        }
    }

    /// An inbound `CONNECTED` already queued on the control port (a peer
    /// called while this side was busy), without waiting.
    pub fn pending_inbound(&mut self) -> Option<String> {
        while let Ok((l, link)) = self.ctl.lines.try_recv() {
            self.ctl.took(&l, link);
            if l.starts_with("CONNECTED") {
                eprintln!("[ocp tnc {}] inbound (queued) {l}", ts());
                return Some(connected_peer(&l, &self.mycall).unwrap_or_default());
            }
        }
        None
    }

    /// Place a call to `peer`. A `CONNECTED` that names another station is
    /// an inbound call that won the race, and is reported as such. A last
    /// attempt that timed out with no answer is cancelled before the Station
    /// listens again (station #716), as in [`Self::dial_within`].
    pub async fn dial(&mut self, peer: &str, attempts: u32, limit: Duration) -> io::Result<Dial> {
        self.dial_within(peer, attempts, limit, None).await
    }

    /// [`Self::dial`] within an overall `budget` from its start (station
    /// #643, the call's lease): each attempt waits at most the smaller of
    /// `limit` and the budget left, and no attempt starts once the budget
    /// is spent. An attempt still outstanding at the end, because the last
    /// attempt timed out or the budget ran out, is cancelled (`DISCONNECT`),
    /// with or without a budget (station #716). A `CONNECTED` for `peer` that
    /// arrives late is taken down too, so the late link is never answered as
    /// an inbound call. A `CONNECTED` from another station during the cancel
    /// is an inbound call that won the race, and is returned as
    /// [`Dial::Inbound`].
    ///
    /// When it ends with an I/O error (a control write failed), the dial's
    /// TX count, read before any write that would start a new count, is
    /// kept for [`StationTnc::dial_error_tx`] (station #754).
    pub async fn dial_within(
        &mut self,
        peer: &str,
        attempts: u32,
        limit: Duration,
        budget: Option<Duration>,
    ) -> io::Result<Dial> {
        self.dial_error_tx = None;
        let mut before_listen = None;
        let dialled = self
            .dial_attempts(peer, attempts, limit, budget, &mut before_listen)
            .await;
        if dialled.is_err() {
            // Only the final `LISTEN ON` starts a new count, before its
            // write: a failure there keeps the reading taken before it.
            // Any earlier failure leaves the count as it was.
            let (tx, days) = before_listen.unwrap_or_else(|| self.ctl.tx_time_by_day());
            self.dial_error_tx = Some(tx);
            self.failed_dial_days = days;
        }
        dialled
    }

    /// Our TX time in the last [`StationTnc::dial_within`] that ended with
    /// an I/O error: its CALLs and any cancel, from the PTT lines (`tx_ms`
    /// is `None` without them). `None` after a dial that did not fail, or
    /// before any dial.
    pub fn dial_error_tx(&self) -> Option<TxTime> {
        self.dial_error_tx
    }

    /// [`StationTnc::dial_within`]'s attempts. `before_listen` gets the TX
    /// count read just before the final `LISTEN ON`.
    async fn dial_attempts(
        &mut self,
        peer: &str,
        attempts: u32,
        limit: Duration,
        budget: Option<Duration>,
        before_listen: &mut Option<(TxTime, TxDays)>,
    ) -> io::Result<Dial> {
        let started = Instant::now();
        if let Some(p) = self.pending_inbound() {
            return Ok(Dial::Inbound(p));
        }
        self.ctl.send("LISTEN OFF").await?;
        // An attempt that timed out with no answer may still connect.
        let mut outstanding = false;
        for attempt in 1..=attempts.max(1) {
            let left = budget.map(|b| b.saturating_sub(started.elapsed()));
            if left.is_some_and(|l| l.is_zero()) {
                eprintln!(
                    "[ocp tnc {}] connect {peer}: dial budget spent before attempt {attempt}",
                    ts()
                );
                break;
            }
            let limit = left.map_or(limit, |l| limit.min(l));
            self.ctl
                .send(&format!("CONNECT {} {peer}", self.mycall))
                .await?;
            let ln = self
                .ctl
                .wait_line(|l| l.starts_with("CONNECTED") || l == "DISCONNECTED", limit)
                .await;
            if let Some(l) = ln.as_deref().filter(|l| l.starts_with("CONNECTED")) {
                eprintln!("[ocp tnc {}] {l} (attempt {attempt})", ts());
                // A line naming no call sign but ours is taken as the link
                // we dialled, never as an inbound call from "" (#747).
                if let Some(other) = self.other_station(l, peer) {
                    return Ok(Dial::Inbound(other));
                }
                return Ok(Dial::Connected);
            }
            eprintln!(
                "[ocp tnc {}] connect {peer} attempt {attempt}: {ln:?}",
                ts()
            );
            outstanding = ln.is_none();
            if self.ctl.lines.is_closed() {
                break;
            }
        }
        if outstanding && !self.ctl.lines.is_closed() {
            if let Some(other) = self.cancel_dial(peer).await? {
                return Ok(Dial::Inbound(other));
            }
        }
        // Read the dial's TX, its cancel included, before LISTEN ON starts a
        // new count.
        let (tx, days) = self.ctl.tx_time_by_day();
        self.failed_dial_days = days.clone();
        *before_listen = Some((tx, days));
        self.listen().await?;
        Ok(Dial::Failed(tx))
    }

    /// The count of the last dial that got no session, a [`Dial::Failed`]
    /// or an I/O error ([`Self::dial_error_tx`]), per UTC day it was keyed
    /// on, adding up to its `tx_ms` (station #755). Empty before one, or
    /// when it had no PTT figure.
    pub fn failed_dial_days(&self) -> &[(i64, u64)] {
        &self.failed_dial_days
    }

    /// The call sign of another station on a `CONNECTED` line seen while
    /// dialling `peer`: an inbound call that won the race. `None` when the
    /// line names `peer`, or no call sign but ours (#747): that line is the
    /// dialled link.
    fn other_station(&self, line: &str, peer: &str) -> Option<String> {
        connected_peer(line, &self.mycall).filter(|o| !o.eq_ignore_ascii_case(peer))
    }

    /// Cancel an attempt that got no answer: send `DISCONNECT` and wait
    /// (bounded) for `DISCONNECTED`. A `CONNECTED` for `peer` that arrives
    /// meanwhile is the late link: it is taken down too. A `CONNECTED` from
    /// another station is an inbound call that won the race (Codex P2 on
    /// #677): it is kept, and its call sign is returned.
    async fn cancel_dial(&mut self, peer: &str) -> io::Result<Option<String>> {
        self.ctl.send("DISCONNECT").await?;
        let mut late = false;
        loop {
            let ln = self
                .ctl
                .wait_line(
                    |l| l.starts_with("CONNECTED") || l == "DISCONNECTED",
                    DIAL_CANCEL_WAIT,
                )
                .await;
            let Some(l) = ln.filter(|l| l.starts_with("CONNECTED")) else {
                return Ok(None);
            };
            if let Some(other) = self.other_station(&l, peer) {
                eprintln!(
                    "[ocp tnc {}] {l} while cancelling the call to {peer}: inbound",
                    ts()
                );
                return Ok(Some(other));
            }
            if late {
                // A second CONNECTED for the same peer: stop here, bounded.
                return Ok(None);
            }
            late = true;
            eprintln!(
                "[ocp tnc {}] {l}: connect {peer}: connected after the dial ended; disconnecting",
                ts()
            );
            self.ctl.send("DISCONNECT").await?;
        }
    }

    /// The data stream of the current session.
    pub fn data(&mut self) -> io::Result<&mut TcpStream> {
        self.data
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no TNC data port"))
    }

    /// End the current session: let Mercury drain its buffer (up to
    /// `drain_limit`), DISCONNECT, open a fresh data connection and listen
    /// again. An error means the data port could not be reopened.
    pub async fn end_session(&mut self, drain_limit: Duration) -> io::Result<()> {
        self.end_session_with(drain_limit, Hangup::Disconnect).await
    }

    /// [`StationTnc::end_session`], ending the link with `how`.
    pub async fn end_session_with(&mut self, drain_limit: Duration, how: Hangup) -> io::Result<()> {
        self.ctl.drain_and_hang_up(drain_limit, how).await;
        // The next attempt's PTT count starts here, before the data port is
        // reopened: after an inbound session Mercury is still listening, and
        // a call that arrives meanwhile keys its ACCEPT before our LISTEN ON
        // below, which therefore keeps the count (station #713).
        self.ctl.restart_tx_count();
        drop(self.data.take());
        // open_data retries while Mercury still refuses (holds the old one).
        self.data = Some(open_data(self.port).await?);
        self.listening = (self.may_listen)();
        self.ctl
            .send_keeping_tx_count(listen_command(self.listening))
            .await
    }
}

fn listen_command(on: bool) -> &'static str {
    if on {
        "LISTEN ON"
    } else {
        "LISTEN OFF"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn connected_line_names_the_peer() {
        assert_eq!(
            connected_peer("CONNECTED testb testa 2300", "testa").as_deref(),
            Some("testb")
        );
        assert_eq!(
            connected_peer("CONNECTED TESTA testb 2300", "testa").as_deref(),
            Some("testb")
        );
        assert_eq!(connected_peer("CONNECTED testa", "testa"), None);
        assert_eq!(connected_peer("BUFFER 0", "testa"), None);
    }

    #[test]
    fn buffer_lines() {
        assert_eq!(parse_buffer_line("BUFFER 9000"), Some(9000));
        assert_eq!(parse_buffer_line("BUFFER x"), None);
        assert_eq!(parse_buffer_line("CONNECTED A B 2300"), None);
    }

    #[test]
    fn buffer_lines_reject_malformed_and_other_case() {
        // Whitespace after the value is trimmed; anything else is refused.
        assert_eq!(parse_buffer_line("BUFFER 0"), Some(0));
        assert_eq!(parse_buffer_line("BUFFER  12 "), Some(12));
        assert_eq!(
            parse_buffer_line("BUFFER 18446744073709551615"),
            Some(u64::MAX)
        );
        for line in [
            "BUFFER",
            "BUFFER ",
            "BUFFER -1",
            "BUFFER 1.5",
            "BUFFER 12 34",
            "BUFFER 18446744073709551616",
            "BUFFER\t12",
            "BUFFERS 12",
            " BUFFER 12",
            "buffer 12",
            "Buffer 12",
            "",
        ] {
            assert_eq!(parse_buffer_line(line), None, "{line:?}");
        }
    }

    #[test]
    fn connected_lines_malformed_mixed_case_and_other_callsigns() {
        // Not a CONNECTED line: the keyword is case-sensitive and whole.
        for line in [
            "",
            "CONNECTED",
            "connected testb testa 2300",
            "Connected testb testa 2300",
            "CONNECTEDX TESTB TESTA 2300",
            "DISCONNECTED",
            "PENDING",
            "CONNECTED TESTA  2300",
            "CONNECTED 2300",
        ] {
            assert_eq!(connected_peer(line, "testa"), None, "{line:?}");
        }
        // Our own call sign matches in any case; the peer comes back
        // lowercased whatever case it arrived in.
        assert_eq!(
            connected_peer("CONNECTED TeStA TESTB 2300", "tEsTa").as_deref(),
            Some("testb")
        );
        assert_eq!(
            connected_peer("CONNECTED TestB testa 500", "TESTA").as_deref(),
            Some("testb")
        );
        // Runs of spaces and tabs separate tokens like one space.
        assert_eq!(
            connected_peer("CONNECTED  testa\tTESTB   2300", "testa").as_deref(),
            Some("testb")
        );
        // Only our own call sign, once or twice: no peer.
        assert_eq!(connected_peer("CONNECTED TESTA TESTA 2300", "testa"), None);
        // A single call sign that is not ours is the peer.
        assert_eq!(
            connected_peer("CONNECTED TESTB", "testa").as_deref(),
            Some("testb")
        );
        // Neither call sign is ours: the first other call sign is reported.
        assert_eq!(
            connected_peer("CONNECTED testc testb 2300", "testa").as_deref(),
            Some("testc")
        );
        // A prefix or suffix of our call sign is another station.
        assert_eq!(
            connected_peer("CONNECTED testa1 testa 2300", "testa").as_deref(),
            Some("testa1")
        );
        assert_eq!(
            connected_peer("CONNECTED test testa 2300", "testa").as_deref(),
            Some("test")
        );
    }

    async fn fake_tnc_ports() -> (TcpListener, TcpListener) {
        loop {
            let control = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = control.local_addr().unwrap().port();
            if let Some(next) = port.checked_add(1) {
                if let Ok(data) = TcpListener::bind(("127.0.0.1", next)).await {
                    return (control, data);
                }
            }
        }
    }

    #[tokio::test]
    async fn call_preserves_disconnect_queued_after_connected() {
        let (ctl_l, data_l) = fake_tnc_ports().await;
        let port = ctl_l.local_addr().unwrap().port();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let fake = tokio::spawn(async move {
            let (c, _) = ctl_l.accept().await.unwrap();
            let (_data, _) = data_l.accept().await.unwrap();
            let mut control = tokio::io::BufReader::new(c);
            for _ in 0..3 {
                let mut line = Vec::new();
                tokio::io::AsyncBufReadExt::read_until(&mut control, b'\r', &mut line)
                    .await
                    .unwrap();
            }
            control
                .get_mut()
                .write_all(b"CONNECTED A B 2300\rDISCONNECTED\rBUFFER 10\r")
                .await
                .unwrap();
            stop_rx.await.unwrap();
        });
        let mut options = CallOptions::new(port, "A", "B");
        options.connect_timeout = Duration::from_secs(5);
        let mut session = call(&options).await.unwrap().expect("observed CONNECTED");
        // BUFFER follows DISCONNECTED on the control stream. Once it has
        // been processed, the reader has observed the disconnect as well.
        session
            .ctl
            .wait_line(|line| line == "BUFFER 10", Duration::from_secs(5))
            .await
            .expect("buffer notification");
        assert!(session.ctl.disconnected());
        stop_tx.send(()).unwrap();
        fake.await.unwrap();
    }

    /// Fake TNC on two loopback ports: control answers CONNECT with
    /// CONNECTED, then reports BUFFER 0, 9000, 9000, 4000, 0.
    #[tokio::test]
    async fn call_against_fake_tnc_marks_progress_on_falling_buffer() {
        let (ctl_l, data_l) = fake_tnc_ports().await;
        let port = ctl_l.local_addr().unwrap().port();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let fake = tokio::spawn(async move {
            let (mut c, _) = ctl_l.accept().await.unwrap();
            let (_d, _) = data_l.accept().await.unwrap();
            let mut got = String::new();
            let mut buf = [0u8; 256];
            while !got.contains("CONNECT A B\r") {
                let n = c.read(&mut buf).await.unwrap();
                got.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
            assert!(got.starts_with("MYCALL A\rLISTEN OFF\r"));
            c.write_all(b"CONNECTED A B 2300\r").await.unwrap();
            go_rx.await.unwrap();
            c.write_all(b"BUFFER 0\rBUFFER 9000\r").await.unwrap();
            sleep(Duration::from_millis(50)).await;
            c.write_all(b"BUFFER 9000\r").await.unwrap();
            sleep(Duration::from_millis(50)).await;
            c.write_all(b"BUFFER 4000\rBUFFER 0\r").await.unwrap();
            // expect DISCONNECT, answer DISCONNECTED
            let mut got = String::new();
            while !got.contains("DISCONNECT\r") {
                let n = c.read(&mut buf).await.unwrap();
                got.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
            c.write_all(b"DISCONNECTED\r").await.unwrap();
        });
        let mut o = CallOptions::new(port, "A", "B");
        o.connect_timeout = Duration::from_secs(5);
        let mut s = call(&o).await.unwrap().expect("connected");
        let p = s.ctl.progress.clone();
        let at_connect = p.last().expect("marked on connect");
        go_tx.send(()).unwrap();
        // wait for the falling BUFFER to be seen
        let deadline = Instant::now() + Duration::from_secs(5);
        while p.last() == Some(at_connect) && Instant::now() < deadline {
            sleep(Duration::from_millis(20)).await;
        }
        assert!(
            p.last().unwrap() > at_connect,
            "falling BUFFER marks progress"
        );
        s.ctl.drain_and_disconnect(Duration::from_secs(5)).await;
        assert!(s.ctl.disconnected());
        fake.await.unwrap();
    }

    /// A data port that accepts and at once closes the first two
    /// connections (Mercury refusing while an old client holds it) and keeps
    /// the third: open_data retries past the refusals.
    #[tokio::test]
    async fn open_data_retries_a_refused_connection() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port() - 1;
        let fake = tokio::spawn(async move {
            for _ in 0..2 {
                let (s, _) = l.accept().await.unwrap();
                drop(s);
            }
            let (s, _) = l.accept().await.unwrap();
            sleep(Duration::from_secs(3)).await;
            drop(s);
        });
        let s = open_data_tries(port, 5)
            .await
            .expect("third connection kept");
        let mut b = [0u8; 1];
        assert!(
            timeout(Duration::from_millis(200), s.peek(&mut b))
                .await
                .is_err(),
            "kept connection is open"
        );
        drop(s);
        fake.await.unwrap();
    }

    /// A fake Station TNC on two loopback ports. The control side answers
    /// the n-th `CONNECT` with `replies[n]` (an empty reply, or a missing
    /// one, means silence) and returns every command it read once the
    /// client hangs up. The data connection is held open, so `open_data`
    /// keeps it.
    async fn fake_station(
        replies: Vec<&'static str>,
    ) -> (u16, tokio::task::JoinHandle<Vec<String>>) {
        let (ctl_l, data_l) = fake_tnc_ports().await;
        let port = ctl_l.local_addr().unwrap().port();
        let fake = tokio::spawn(async move {
            let (c, _) = ctl_l.accept().await.unwrap();
            let (_data, _) = data_l.accept().await.unwrap();
            let mut control = tokio::io::BufReader::new(c);
            let mut replies = replies.into_iter();
            let mut log = Vec::new();
            loop {
                let mut line = Vec::new();
                let n = tokio::io::AsyncBufReadExt::read_until(&mut control, b'\r', &mut line)
                    .await
                    .unwrap_or(0);
                if n == 0 {
                    return log;
                }
                let cmd = String::from_utf8_lossy(&line)
                    .trim_end_matches('\r')
                    .to_string();
                if cmd.starts_with("CONNECT ") {
                    let reply = replies.next().unwrap_or("");
                    if !reply.is_empty() {
                        control.get_mut().write_all(reply.as_bytes()).await.unwrap();
                    }
                }
                log.push(cmd);
            }
        });
        (port, fake)
    }

    fn connects(log: &[String]) -> usize {
        log.iter().filter(|c| c.starts_with("CONNECT ")).count()
    }

    /// Every attempt ends in DISCONNECTED: `dial` sends exactly `attempts`
    /// CONNECTs, then listens again and reports `Failed`.
    #[tokio::test]
    async fn dial_stops_after_attempts() {
        let (port, fake) = fake_station(vec!["DISCONNECTED\r"; 5]).await;
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        let got = tnc.dial("TESTB", 3, Duration::from_secs(5)).await.unwrap();
        assert!(matches!(got, Dial::Failed(_)), "{got:?}");
        drop(tnc);
        let log = fake.await.unwrap();
        assert_eq!(
            log,
            [
                "MYCALL TESTA",
                "LISTEN ON",
                "LISTEN OFF",
                "CONNECT TESTA TESTB",
                "CONNECT TESTA TESTB",
                "CONNECT TESTA TESTB",
                "LISTEN ON",
            ]
        );
    }

    /// Station #878: a Station that may not answer says `LISTEN OFF` where
    /// it would say `LISTEN ON`, at start and after a dial, and
    /// `update_listening` tells the TNC only when the answer changes.
    #[tokio::test]
    async fn listen_follows_may_listen() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let (port, fake) = fake_station(vec!["DISCONNECTED\r"; 2]).await;
        let open = Arc::new(AtomicBool::new(false));
        let may = open.clone();
        let mut tnc =
            StationTnc::open_with(port, "TESTA", Box::new(move || may.load(Ordering::SeqCst)))
                .await
                .unwrap();
        assert!(
            !tnc.update_listening().await.unwrap(),
            "no change: nothing sent"
        );
        open.store(true, Ordering::SeqCst);
        assert!(tnc.update_listening().await.unwrap());
        assert!(
            tnc.update_listening().await.unwrap(),
            "no change: nothing sent"
        );
        tnc.dial("TESTB", 1, Duration::from_secs(5)).await.unwrap();
        open.store(false, Ordering::SeqCst);
        tnc.dial("TESTB", 1, Duration::from_secs(5)).await.unwrap();
        assert!(!tnc.update_listening().await.unwrap(), "already told");
        drop(tnc);
        let log = fake.await.unwrap();
        assert_eq!(
            log,
            [
                "MYCALL TESTA",
                "LISTEN OFF",
                "LISTEN ON",
                "LISTEN OFF",
                "CONNECT TESTA TESTB",
                "LISTEN ON",
                "LISTEN OFF",
                "CONNECT TESTA TESTB",
                "LISTEN OFF",
            ]
        );
    }

    /// Station #754: a dial whose control connection is reset after our
    /// CALL keyed ends with an I/O error, and the dial's TX count, read
    /// before the `LISTEN ON` whose write fails, is kept for
    /// `dial_error_tx`.
    #[tokio::test]
    async fn a_dial_that_fails_on_a_write_keeps_its_tx_count() {
        let (ctl_l, data_l) = fake_tnc_ports().await;
        let port = ctl_l.local_addr().unwrap().port();
        let fake = tokio::spawn(async move {
            let (c, _) = ctl_l.accept().await.unwrap();
            let (_data, _) = data_l.accept().await.unwrap();
            let mut control = tokio::io::BufReader::new(c);
            loop {
                let mut line = Vec::new();
                let n = tokio::io::AsyncBufReadExt::read_until(&mut control, b'\r', &mut line)
                    .await
                    .unwrap_or(0);
                if n == 0 {
                    return;
                }
                if line.starts_with(b"CONNECT ") {
                    // Our CALL keys for 300 ms, then the TNC goes away
                    // with a reset, so the next write fails.
                    let c = control.get_mut();
                    c.write_all(b"PTT ON\r").await.unwrap();
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    c.write_all(b"PTT OFF\r").await.unwrap();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    // A zero linger turns the drop into a reset. Tokio
                    // deprecates set_linger because a non-zero linger
                    // blocks on drop; zero does not.
                    #[allow(deprecated)]
                    c.set_linger(Some(Duration::ZERO)).unwrap();
                    return;
                }
            }
        });
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        assert_eq!(tnc.dial_error_tx(), None, "no dial yet");
        let got = tnc.dial("TESTB", 3, Duration::from_secs(5)).await;
        fake.await.unwrap();
        assert!(got.is_err(), "the LISTEN ON write fails: {got:?}");
        let tx = tnc.dial_error_tx().expect("kept for the failed dial");
        assert_eq!(tx.keydowns, 1);
        let ms = tx.tx_ms.expect("PTT lines seen");
        assert!((250..1000).contains(&ms), "{ms} ms");
        // Its per-day split is kept with it (station #755).
        let days = tnc.failed_dial_days();
        assert!(!days.is_empty());
        assert_eq!(days.iter().map(|(_, m)| m).sum::<u64>(), ms);
    }

    /// `attempts` of 0 still makes one attempt.
    #[tokio::test]
    async fn dial_with_zero_attempts_tries_once() {
        let (port, fake) = fake_station(vec!["DISCONNECTED\r"; 3]).await;
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        let got = tnc.dial("TESTB", 0, Duration::from_secs(5)).await.unwrap();
        assert!(matches!(got, Dial::Failed(_)), "{got:?}");
        drop(tnc);
        assert_eq!(connects(&fake.await.unwrap()), 1);
    }

    /// The TNC never answers: each attempt waits `limit` and no longer, so
    /// two attempts take about two limits, not the 120 s default. The last
    /// attempt is then cancelled (station #716); this fake never confirms,
    /// so the cancel waits its bound.
    #[tokio::test]
    async fn dial_honours_limit_per_attempt() {
        let (port, fake) = fake_station(vec![]).await;
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        let limit = Duration::from_millis(300);
        let t0 = Instant::now();
        let got = tnc.dial("TESTB", 2, limit).await.unwrap();
        let took = t0.elapsed();
        assert!(matches!(got, Dial::Failed(_)), "{got:?}");
        assert!(took >= limit * 2, "returned early: {took:?}");
        assert!(
            took < Duration::from_secs(3) + DIAL_CANCEL_WAIT,
            "ignored limit: {took:?}"
        );
        drop(tnc);
        let log = fake.await.unwrap();
        assert_eq!(connects(&log), 2);
        assert_eq!(
            log.iter()
                .rev()
                .take(2)
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["LISTEN ON", "DISCONNECT"]
        );
    }

    /// Station #643: an overall budget shorter than the attempts. The
    /// second attempt waits only the budget left, and no third starts.
    #[tokio::test]
    async fn dial_within_stops_when_the_budget_is_spent() {
        let (port, fake) = fake_station(vec![]).await;
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        let t0 = Instant::now();
        let got = tnc
            .dial_within(
                "TESTB",
                3,
                Duration::from_millis(300),
                Some(Duration::from_millis(450)),
            )
            .await
            .unwrap();
        let took = t0.elapsed();
        assert!(matches!(got, Dial::Failed(_)), "{got:?}");
        assert!(
            took >= Duration::from_millis(450),
            "returned early: {took:?}"
        );
        // The second attempt is cancelled; this fake never confirms, so
        // the cancel waits its bound.
        assert!(
            took < Duration::from_millis(850) + DIAL_CANCEL_WAIT,
            "outran the budget: {took:?}"
        );
        drop(tnc);
        let log = fake.await.unwrap();
        assert_eq!(connects(&log), 2);
        assert_eq!(
            log.iter()
                .rev()
                .take(2)
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["LISTEN ON", "DISCONNECT"]
        );
    }

    /// Station #643 (Codex P2 on #677): a CONNECTED that arrives after the
    /// budget is taken down, not left to be answered as an inbound call.
    #[tokio::test]
    async fn a_connect_after_the_budget_is_taken_down() {
        let (ctl_l, data_l) = fake_tnc_ports().await;
        let port = ctl_l.local_addr().unwrap().port();
        let fake = tokio::spawn(async move {
            let (c, _) = ctl_l.accept().await.unwrap();
            let (_data, _) = data_l.accept().await.unwrap();
            let mut control = tokio::io::BufReader::new(c);
            let mut log = Vec::new();
            loop {
                let mut line = Vec::new();
                let n = tokio::io::AsyncBufReadExt::read_until(&mut control, b'\r', &mut line)
                    .await
                    .unwrap_or(0);
                if n == 0 {
                    return log;
                }
                let cmd = String::from_utf8_lossy(&line)
                    .trim_end_matches('\r')
                    .to_string();
                if cmd.starts_with("CONNECT ") {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    control
                        .get_mut()
                        .write_all(b"CONNECTED TESTA TESTB 2300\r")
                        .await
                        .unwrap();
                } else if cmd == "DISCONNECT" {
                    control
                        .get_mut()
                        .write_all(b"DISCONNECTED\r")
                        .await
                        .unwrap();
                }
                log.push(cmd);
            }
        });
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        let got = tnc
            .dial_within(
                "TESTB",
                3,
                Duration::from_secs(5),
                Some(Duration::from_millis(200)),
            )
            .await
            .unwrap();
        assert!(matches!(got, Dial::Failed(_)), "{got:?}");
        assert_eq!(tnc.pending_inbound(), None, "the late link is not inbound");
        drop(tnc);
        let log = fake.await.unwrap();
        assert_eq!(connects(&log), 1);
        assert_eq!(
            log.iter().filter(|c| *c == "DISCONNECT").count(),
            2,
            "{log:?}"
        );
        assert_eq!(log.last().map(String::as_str), Some("LISTEN ON"));
    }

    /// A fake Station TNC that answers each `CONNECT` with `on_connect`
    /// after `delay` and each `DISCONNECT` with `on_disconnect` at once (an
    /// empty reply means silence). Returns every command it read once the
    /// client hangs up.
    async fn fake_dialer(
        on_connect: &'static str,
        delay: Duration,
        on_disconnect: &'static str,
    ) -> (u16, tokio::task::JoinHandle<Vec<String>>) {
        let (ctl_l, data_l) = fake_tnc_ports().await;
        let port = ctl_l.local_addr().unwrap().port();
        let fake = tokio::spawn(async move {
            let (c, _) = ctl_l.accept().await.unwrap();
            let (_data, _) = data_l.accept().await.unwrap();
            let (mut rd, wr) = c.into_split();
            let wr = std::sync::Arc::new(tokio::sync::Mutex::new(wr));
            let mut log = Vec::new();
            let mut buf = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                let n = tokio::io::AsyncReadExt::read(&mut rd, &mut byte)
                    .await
                    .unwrap_or(0);
                if n == 0 {
                    return log;
                }
                if byte[0] != b'\r' {
                    buf.push(byte[0]);
                    continue;
                }
                let cmd = String::from_utf8_lossy(&buf).to_string();
                buf.clear();
                let reply = if cmd.starts_with("CONNECT ") {
                    on_connect
                } else if cmd == "DISCONNECT" {
                    on_disconnect
                } else {
                    ""
                };
                if !reply.is_empty() {
                    let wait = if cmd.starts_with("CONNECT ") {
                        delay
                    } else {
                        Duration::ZERO
                    };
                    let wr = wr.clone();
                    tokio::spawn(async move {
                        sleep(wait).await;
                        let _ = wr.lock().await.write_all(reply.as_bytes()).await;
                    });
                }
                log.push(cmd);
            }
        });
        (port, fake)
    }

    /// Station #716: with no budget, the last attempt timed out and its
    /// CONNECTED arrives late. The plain `dial` cancels the attempt and takes
    /// the late link down, so it is not answered as an inbound call.
    #[tokio::test]
    async fn a_late_connect_after_the_last_attempt_is_taken_down() {
        let (port, fake) = fake_dialer(
            "CONNECTED TESTA TESTB 2300\r",
            Duration::from_millis(400),
            "",
        )
        .await;
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        let got = tnc
            .dial("TESTB", 1, Duration::from_millis(200))
            .await
            .unwrap();
        assert!(matches!(got, Dial::Failed(_)), "{got:?}");
        assert_eq!(tnc.pending_inbound(), None, "the late link is not inbound");
        drop(tnc);
        let log = fake.await.unwrap();
        assert_eq!(connects(&log), 1);
        assert_eq!(
            log.iter().filter(|c| *c == "DISCONNECT").count(),
            2,
            "{log:?}"
        );
        assert_eq!(log.last().map(String::as_str), Some("LISTEN ON"));
    }

    /// Station #716 (Codex P2 on #677): while the unanswered last attempt
    /// is cancelled, another station's call connects. That call won the
    /// race: `dial` reports it as inbound and does not take it down.
    #[tokio::test]
    async fn another_stations_connect_during_the_cancel_is_inbound() {
        let (port, fake) = fake_dialer("", Duration::ZERO, "CONNECTED TESTA TESTC 2300\r").await;
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        let got = tnc
            .dial("TESTB", 1, Duration::from_millis(200))
            .await
            .unwrap();
        assert_eq!(got, Dial::Inbound("testc".into()));
        drop(tnc);
        let log = fake.await.unwrap();
        assert_eq!(
            log.iter().filter(|c| *c == "DISCONNECT").count(),
            1,
            "the inbound link is kept: {log:?}"
        );
        assert_ne!(log.last().map(String::as_str), Some("LISTEN ON"));
    }

    /// The same race under a budget (`dial_within`, station #643).
    #[tokio::test]
    async fn another_stations_connect_during_a_budget_cancel_is_inbound() {
        let (port, fake) = fake_dialer("", Duration::ZERO, "CONNECTED TESTC TESTA 2300\r").await;
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        let got = tnc
            .dial_within(
                "TESTB",
                3,
                Duration::from_secs(5),
                Some(Duration::from_millis(200)),
            )
            .await
            .unwrap();
        assert_eq!(got, Dial::Inbound("testc".into()));
        drop(tnc);
        let log = fake.await.unwrap();
        assert_eq!(connects(&log), 1);
        assert_eq!(log.iter().filter(|c| *c == "DISCONNECT").count(), 1);
    }

    /// Station #747: a CONNECTED line that names no call sign but ours,
    /// answering our CONNECT, is the link we dialled, never an inbound call
    /// from a peer with an empty name.
    #[tokio::test]
    async fn a_connected_line_without_a_peer_is_the_dialled_link() {
        for line in [
            "CONNECTED TESTA\r",
            "CONNECTED\r",
            "CONNECTED TESTA TESTA 2300\r",
            "CONNECTED TESTA  2300\r",
        ] {
            let (port, fake) = fake_station(vec![line]).await;
            let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
            let got = tnc.dial("TESTB", 1, Duration::from_secs(5)).await.unwrap();
            assert_eq!(got, Dial::Connected, "{line:?}");
            drop(tnc);
            let log = fake.await.unwrap();
            assert_eq!(connects(&log), 1, "{line:?}");
            assert!(!log.iter().any(|c| c == "DISCONNECT"), "{line:?}: {log:?}");
        }
    }

    /// Station #747: during the cancel of an unanswered last attempt, a
    /// CONNECTED line that names no call sign but ours is the late link:
    /// it is taken down, not answered as an inbound call.
    #[tokio::test]
    async fn a_connected_line_without_a_peer_during_the_cancel_is_taken_down() {
        for line in ["CONNECTED TESTA\r", "CONNECTED TESTA  2300\r"] {
            let (port, fake) = fake_dialer("", Duration::ZERO, line).await;
            let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
            let got = tnc
                .dial("TESTB", 1, Duration::from_millis(200))
                .await
                .unwrap();
            assert!(matches!(got, Dial::Failed(_)), "{line:?}: {got:?}");
            assert_eq!(tnc.pending_inbound(), None, "{line:?}: not inbound");
            drop(tnc);
            let log = fake.await.unwrap();
            assert_eq!(
                log.iter().filter(|c| *c == "DISCONNECT").count(),
                2,
                "{line:?}: {log:?}"
            );
            assert_eq!(log.last().map(String::as_str), Some("LISTEN ON"));
        }
    }

    /// Lines that are neither CONNECTED nor DISCONNECTED (BUFFER, PENDING,
    /// a lowercase `connected`) don't end an attempt; the attempt still
    /// times out at `limit`.
    #[tokio::test]
    async fn dial_ignores_other_lines_until_limit() {
        let (port, fake) =
            fake_station(vec!["PENDING\rBUFFER 0\rconnected TESTA TESTB 2300\r"]).await;
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        let limit = Duration::from_millis(300);
        let t0 = Instant::now();
        let got = tnc.dial("TESTB", 1, limit).await.unwrap();
        assert!(matches!(got, Dial::Failed(_)), "{got:?}");
        assert!(t0.elapsed() >= limit);
        drop(tnc);
        assert_eq!(connects(&fake.await.unwrap()), 1);
    }

    /// A failed first attempt is retried; CONNECTED on the second ends the
    /// dial at once, without LISTEN ON. The peer matches in any case.
    #[tokio::test]
    async fn dial_connects_on_a_later_attempt() {
        let (port, fake) =
            fake_station(vec!["DISCONNECTED\r", "CONNECTED testa testb 2300\r"]).await;
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        let got = tnc.dial("TESTB", 3, Duration::from_secs(5)).await.unwrap();
        assert_eq!(got, Dial::Connected);
        drop(tnc);
        let log = fake.await.unwrap();
        assert_eq!(connects(&log), 2);
        assert_eq!(log.last().map(String::as_str), Some("CONNECT TESTA TESTB"));
    }

    /// CONNECTED naming a third station during the dial is an inbound call
    /// that won the race: reported as `Inbound`, not retried.
    #[tokio::test]
    async fn dial_reports_another_callsign_as_inbound() {
        let (port, fake) = fake_station(vec!["CONNECTED TESTC TESTA 2300\r"]).await;
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        let got = tnc.dial("TESTB", 3, Duration::from_secs(5)).await.unwrap();
        assert_eq!(got, Dial::Inbound("testc".into()));
        drop(tnc);
        assert_eq!(connects(&fake.await.unwrap()), 1);
    }

    /// The control connection closes mid-dial: `dial` returns at once
    /// (Ok or a write error) instead of waiting out `limit` on each of its
    /// attempts.
    #[tokio::test]
    async fn dial_stops_when_control_closes() {
        let (ctl_l, data_l) = fake_tnc_ports().await;
        let port = ctl_l.local_addr().unwrap().port();
        let fake = tokio::spawn(async move {
            let (c, _) = ctl_l.accept().await.unwrap();
            let (_data, _) = data_l.accept().await.unwrap();
            let mut control = tokio::io::BufReader::new(c);
            let mut connects = 0;
            loop {
                let mut line = Vec::new();
                let n = tokio::io::AsyncBufReadExt::read_until(&mut control, b'\r', &mut line)
                    .await
                    .unwrap();
                if n == 0 {
                    // The Station closed the control port first.
                    return connects;
                }
                if line.starts_with(b"CONNECT ") {
                    connects += 1;
                    // Hang up the control port without an answer.
                    return connects;
                }
            }
        });
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        let t0 = Instant::now();
        let got = tnc.dial("TESTB", 5, Duration::from_secs(5)).await;
        assert!(t0.elapsed() < Duration::from_secs(5), "kept dialling");
        assert!(!matches!(got, Ok(Dial::Connected)), "{got:?}");
        // Station #720: bounded, so a dial that returns before sending
        // CONNECT fails here instead of hanging on the fake peer.
        let connects = tokio::time::timeout(Duration::from_secs(5), fake)
            .await
            .expect("the fake TNC never saw CONNECT: dial returned without dialling")
            .unwrap();
        assert_eq!(connects, 1);
    }

    /// An inbound CONNECTED already queued before the dial wins: `dial`
    /// returns it without sending LISTEN OFF or CONNECT.
    #[tokio::test]
    async fn dial_returns_a_queued_inbound_call_first() {
        let (ctl_l, data_l) = fake_tnc_ports().await;
        let port = ctl_l.local_addr().unwrap().port();
        let (queued_tx, queued_rx) = tokio::sync::oneshot::channel::<()>();
        let fake = tokio::spawn(async move {
            let (c, _) = ctl_l.accept().await.unwrap();
            let (_data, _) = data_l.accept().await.unwrap();
            let mut control = tokio::io::BufReader::new(c);
            control
                .get_mut()
                .write_all(b"CONNECTED TESTC TESTA 2300\rBUFFER 0\r")
                .await
                .unwrap();
            queued_tx.send(()).unwrap();
            let mut log = Vec::new();
            loop {
                let mut line = Vec::new();
                let n = tokio::io::AsyncBufReadExt::read_until(&mut control, b'\r', &mut line)
                    .await
                    .unwrap_or(0);
                if n == 0 {
                    return log;
                }
                log.push(
                    String::from_utf8_lossy(&line)
                        .trim_end_matches('\r')
                        .to_string(),
                );
            }
        });
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        queued_rx.await.unwrap();
        // Wait until the control reader has queued both lines. (wait_line
        // would discard them, so poll the queue length instead.)
        let deadline = Instant::now() + Duration::from_secs(5);
        while tnc.ctl.lines.len() < 2 {
            assert!(Instant::now() < deadline, "lines never queued");
            sleep(Duration::from_millis(10)).await;
        }
        let got = tnc.dial("TESTB", 3, Duration::from_secs(5)).await.unwrap();
        assert_eq!(got, Dial::Inbound("testc".into()));
        drop(tnc);
        assert_eq!(fake.await.unwrap(), ["MYCALL TESTA", "LISTEN ON"]);
    }

    /// What [`fake_drainer`] saw: every control command, and how many data
    /// connections it accepted.
    struct DrainLog {
        commands: Vec<String>,
        data_accepts: usize,
    }

    /// A fake Station TNC for session teardown. Once the client listens, it
    /// reports `CONNECTED` and then `report` (BUFFER lines). It answers
    /// `DISCONNECT` and `ABORT` with `DISCONNECTED`, accepts fresh data connections, and
    /// stops when the client hangs up the control port. With `hang_up`,
    /// it closes the control connection instead, once the test fires it,
    /// and then only accepts data connections for a few seconds.
    async fn fake_drainer(
        report: &'static str,
        hang_up: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> (u16, tokio::task::JoinHandle<DrainLog>) {
        let (ctl_l, data_l) = fake_tnc_ports().await;
        let port = ctl_l.local_addr().unwrap().port();
        let fake = tokio::spawn(async move {
            let (c, _) = ctl_l.accept().await.unwrap();
            let mut held = vec![data_l.accept().await.unwrap().0];
            let mut control = tokio::io::BufReader::new(c);
            let mut log = DrainLog {
                commands: Vec::new(),
                data_accepts: 1,
            };
            let mut reported = false;
            loop {
                if reported {
                    if let Some(hang_up) = hang_up {
                        hang_up.await.unwrap();
                        drop(control);
                        while let Ok(Ok((d, _))) =
                            timeout(Duration::from_secs(3), data_l.accept()).await
                        {
                            held.push(d);
                            log.data_accepts += 1;
                        }
                        return log;
                    }
                }
                let mut line = Vec::new();
                tokio::select! {
                    n = tokio::io::AsyncBufReadExt::read_until(&mut control, b'\r', &mut line) => {
                        if n.unwrap_or(0) == 0 {
                            return log;
                        }
                        let cmd = String::from_utf8_lossy(&line).trim_end_matches('\r').to_string();
                        if cmd == "LISTEN ON" && !reported {
                            let w = control.get_mut();
                            w.write_all(b"CONNECTED TESTB TESTA 2300\r").await.unwrap();
                            w.write_all(report.as_bytes()).await.unwrap();
                            reported = true;
                        } else if cmd == "DISCONNECT" || cmd == "ABORT" {
                            control.get_mut().write_all(b"DISCONNECTED\r").await.unwrap();
                        }
                        log.commands.push(cmd);
                    }
                    d = data_l.accept() => {
                        held.push(d.unwrap().0);
                        log.data_accepts += 1;
                    }
                }
            }
        });
        (port, fake)
    }

    /// Open a Station on the fake and wait until it has seen `last`, the
    /// final line the fake reports.
    async fn open_reported(port: u16, last: &str) -> StationTnc {
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        tnc.ctl
            .wait_line(|l| l == last, Duration::from_secs(5))
            .await
            .expect("fake reported its lines");
        tnc
    }

    /// The buffer never empties (it stays at 9000, or it reads 0 without
    /// ever having been non-zero): `drain_and_disconnect` gives up at
    /// `drain_limit`, plus at most one 500 ms poll, then disconnects. (A
    /// limit counted twice would overrun the margin.)
    #[tokio::test]
    async fn drain_and_disconnect_stops_at_the_drain_limit() {
        for report in ["BUFFER 9000\r", "BUFFER 0\r"] {
            let (port, fake) = fake_drainer(report, None).await;
            let mut tnc = open_reported(port, report.trim_end()).await;
            let limit = Duration::from_secs(2);
            let t0 = Instant::now();
            tnc.ctl.drain_and_disconnect(limit).await;
            let took = t0.elapsed();
            assert!(took >= limit, "{report:?}: returned early: {took:?}");
            assert!(
                took < limit + Duration::from_millis(1200),
                "{report:?}: overran the drain limit: {took:?}"
            );
            assert!(tnc.ctl.disconnected(), "{report:?}");
            drop(tnc);
            let log = fake.await.unwrap();
            assert_eq!(
                log.commands.last().map(String::as_str),
                Some("DISCONNECT"),
                "{report:?}"
            );
        }
    }

    /// Station #849: `ABORT` ends the link with no drain wait, and one
    /// `ABORT` is enough when Mercury answers it.
    #[tokio::test]
    async fn an_abort_hangs_up_at_once() {
        let (port, fake) = fake_drainer("BUFFER 9000\r", None).await;
        let mut tnc = open_reported(port, "BUFFER 9000").await;
        let t0 = Instant::now();
        tnc.end_session_with(Duration::ZERO, Hangup::Abort)
            .await
            .expect("data port reopened");
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        drop(tnc);
        assert_eq!(
            fake.await.unwrap().commands,
            ["MYCALL TESTA", "LISTEN ON", "ABORT", "LISTEN ON"]
        );
    }

    /// A fake Station TNC that answers nothing and returns each command it
    /// read with the time it read it, once the client hangs up.
    async fn fake_silent() -> (u16, tokio::task::JoinHandle<Vec<(Instant, String)>>) {
        let (ctl_l, data_l) = fake_tnc_ports().await;
        let port = ctl_l.local_addr().unwrap().port();
        let fake = tokio::spawn(async move {
            let (c, _) = ctl_l.accept().await.unwrap();
            let (_data, _) = data_l.accept().await.unwrap();
            let mut control = tokio::io::BufReader::new(c);
            let mut log = Vec::new();
            loop {
                let mut line = Vec::new();
                let n = tokio::io::AsyncBufReadExt::read_until(&mut control, b'\r', &mut line)
                    .await
                    .unwrap_or(0);
                if n == 0 {
                    return log;
                }
                let cmd = String::from_utf8_lossy(&line)
                    .trim_end_matches('\r')
                    .to_string();
                log.push((Instant::now(), cmd));
            }
        });
        (port, fake)
    }

    /// Station #849, review of #852: no `DISCONNECTED` after an `ABORT`:
    /// one more `ABORT` after `retry_after`, inside Mercury's 30 s "ABORT
    /// again" window, and the whole wait is still `wait`. A `DISCONNECT`
    /// that goes unanswered is not sent again.
    #[tokio::test]
    async fn an_unanswered_abort_is_sent_once_more() {
        assert!(ABORT_RETRY_AFTER < MERCURY_ABORT_AGAIN);
        assert!(ABORT_RETRY_AFTER < HANGUP_WAIT);
        let (retry_after, wait) = (Duration::from_millis(300), Duration::from_secs(1));
        for (how, sent) in [(Hangup::Abort, 2), (Hangup::Disconnect, 1)] {
            let (port, fake) = fake_silent().await;
            let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
            let t0 = Instant::now();
            tnc.ctl
                .drain_and_hang_up_within(Duration::ZERO, how, retry_after, wait)
                .await;
            let took = t0.elapsed();
            assert!(took >= wait, "{how:?}: returned early: {took:?}");
            assert!(
                took < wait + Duration::from_millis(500),
                "{how:?}: {took:?}"
            );
            drop(tnc);
            let log = fake.await.unwrap();
            let at: Vec<Instant> = log
                .iter()
                .filter(|(_, c)| c == how.command())
                .map(|(t, _)| *t)
                .collect();
            assert_eq!(at.len(), sent, "{how:?}: {log:?}");
            assert_eq!(log.len(), 2 + sent, "{how:?}: {log:?}");
            if let [first, second] = at[..] {
                let gap = second - first;
                assert!(gap >= retry_after, "{gap:?}");
                assert!(gap < retry_after + Duration::from_millis(300), "{gap:?}");
            }
        }
    }

    /// A buffer that fills and drains ends the wait early, well before
    /// the limit.
    #[tokio::test]
    async fn drain_and_disconnect_returns_once_drained() {
        let (port, fake) = fake_drainer("BUFFER 9000\rBUFFER 0\r", None).await;
        let mut tnc = open_reported(port, "BUFFER 0").await;
        let t0 = Instant::now();
        tnc.ctl.drain_and_disconnect(Duration::from_secs(30)).await;
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        assert!(tnc.ctl.disconnected());
        drop(tnc);
        assert_eq!(
            fake.await.unwrap().commands.last().map(String::as_str),
            Some("DISCONNECT")
        );
    }

    /// `end_session` with a buffer that never empties: back within the
    /// drain limit plus a margin (one poll, the DISCONNECT round trip and
    /// the new data port's 500 ms refusal check), on a fresh data
    /// connection, listening again.
    #[tokio::test]
    async fn end_session_stops_at_the_drain_limit() {
        let (port, fake) = fake_drainer("BUFFER 9000\r", None).await;
        let mut tnc = open_reported(port, "BUFFER 9000").await;
        let limit = Duration::from_secs(2);
        let t0 = Instant::now();
        tnc.end_session(limit).await.expect("data port reopened");
        let took = t0.elapsed();
        assert!(took >= limit, "returned early: {took:?}");
        assert!(
            took < limit + Duration::from_secs(2),
            "overran the drain limit: {took:?}"
        );
        assert!(tnc.data().is_ok());
        drop(tnc);
        let log = fake.await.unwrap();
        assert_eq!(log.data_accepts, 2, "a fresh data connection");
        assert_eq!(
            log.commands,
            ["MYCALL TESTA", "LISTEN ON", "DISCONNECT", "LISTEN ON"]
        );
    }

    /// The TNC drops the control connection mid-session:
    /// `drain_and_disconnect` sees the link as lost and returns at once,
    /// without waiting out the drain limit or the 180 s DISCONNECTED wait.
    #[tokio::test]
    async fn drain_and_disconnect_returns_when_control_drops() {
        let (hang_up, hang_up_rx) = tokio::sync::oneshot::channel();
        let (port, fake) = fake_drainer("BUFFER 9000\r", Some(hang_up_rx)).await;
        let mut tnc = open_reported(port, "BUFFER 9000").await;
        hang_up.send(()).unwrap();
        let mut lost = tnc.ctl.disc.clone();
        timeout(Duration::from_secs(5), lost.wait_for(|v| *v))
            .await
            .expect("control loss seen")
            .unwrap();
        let t0 = Instant::now();
        tnc.ctl.drain_and_disconnect(Duration::from_secs(30)).await;
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        assert!(tnc.ctl.disconnected());
        drop(tnc);
        fake.await.unwrap();
    }

    /// The same for `end_session`: it returns promptly, without panicking.
    /// Reopening the data port works, and the final LISTEN ON goes to a
    /// closed control port, so the result may be either Ok or an error.
    #[tokio::test]
    async fn end_session_returns_when_control_drops() {
        let (hang_up, hang_up_rx) = tokio::sync::oneshot::channel();
        let (port, fake) = fake_drainer("BUFFER 9000\r", Some(hang_up_rx)).await;
        let mut tnc = open_reported(port, "BUFFER 9000").await;
        hang_up.send(()).unwrap();
        let mut lost = tnc.ctl.disc.clone();
        timeout(Duration::from_secs(5), lost.wait_for(|v| *v))
            .await
            .expect("control loss seen")
            .unwrap();
        let t0 = Instant::now();
        let _ = tnc.end_session(Duration::from_secs(30)).await;
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
        drop(tnc);
        assert_eq!(fake.await.unwrap().data_accepts, 2);
    }

    #[tokio::test]
    async fn open_data_gives_up_after_tries() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port() - 1;
        let fake = tokio::spawn(async move {
            let mut n = 0;
            while let Ok(Ok((s, _))) = timeout(Duration::from_secs(6), l.accept()).await {
                drop(s);
                n += 1;
            }
            n
        });
        assert!(open_data_tries(port, 2).await.is_err());
        assert_eq!(fake.await.unwrap(), 2);
    }

    // --- Inbound path (station #221): `StationTnc::open`, `next_event`,
    // `pending_inbound`, `data`, `Control::signals` and `listen`, against a
    // fake TNC on two loopback ports. Mercury's control lines end in `\r`.

    /// One `\r`-terminated command from the client, or `None` at EOF.
    async fn read_cmd(control: &mut tokio::io::BufReader<tokio::net::TcpStream>) -> Option<String> {
        let mut line = Vec::new();
        let n = tokio::io::AsyncBufReadExt::read_until(control, b'\r', &mut line)
            .await
            .unwrap_or(0);
        (n > 0).then(|| {
            String::from_utf8_lossy(&line)
                .trim_end_matches('\r')
                .to_string()
        })
    }

    /// `open` sends MYCALL and LISTEN ON and holds a data connection;
    /// `next_event` is `Idle` after `limit` with nothing on the control
    /// port, `Inbound` with the peer on CONNECTED, and `Closed` once the TNC
    /// hangs up. The session's signals see the DISCONNECTED.
    #[tokio::test]
    async fn station_tnc_waits_for_an_inbound_session() {
        let (ctl_l, data_l) = fake_tnc_ports().await;
        let port = ctl_l.local_addr().unwrap().port();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let (end_tx, end_rx) = tokio::sync::oneshot::channel::<()>();
        let fake = tokio::spawn(async move {
            let (c, _) = ctl_l.accept().await.unwrap();
            let (mut data, _) = data_l.accept().await.unwrap();
            let mut control = tokio::io::BufReader::new(c);
            let opened = [
                read_cmd(&mut control).await.unwrap(),
                read_cmd(&mut control).await.unwrap(),
            ];
            go_rx.await.unwrap();
            control
                .get_mut()
                .write_all(b"BUFFER 0\rCONNECTED TESTB TESTA 2300\r")
                .await
                .unwrap();
            let mut got = [0u8; 5];
            data.read_exact(&mut got).await.unwrap();
            control
                .get_mut()
                .write_all(b"DISCONNECTED\r")
                .await
                .unwrap();
            end_rx.await.unwrap();
            // Hang up the control port.
            (opened, got)
        });

        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        let signals = tnc.ctl.signals();
        let mut lost = signals.lost.clone().expect("a lost signal");
        assert!(signals.progress.is_some());
        assert!(!*lost.borrow());

        let t0 = Instant::now();
        assert_eq!(
            tnc.next_event(Duration::from_millis(200)).await,
            TncEvent::Idle
        );
        assert!(t0.elapsed() >= Duration::from_millis(200));
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());

        go_tx.send(()).unwrap();
        assert_eq!(
            tnc.next_event(Duration::from_secs(5)).await,
            TncEvent::Inbound("testb".into())
        );
        tnc.data().unwrap().write_all(b"hello").await.unwrap();
        timeout(Duration::from_secs(5), lost.wait_for(|v| *v))
            .await
            .expect("DISCONNECTED seen on the session's signals")
            .unwrap();

        end_tx.send(()).unwrap();
        let (opened, got) = fake.await.unwrap();
        assert_eq!(opened, ["MYCALL TESTA", "LISTEN ON"]);
        assert_eq!(&got, b"hello");
        assert_eq!(
            tnc.next_event(Duration::from_secs(5)).await,
            TncEvent::Closed
        );
    }

    /// A CONNECTED that arrived while this side was busy is reported by
    /// `pending_inbound` without waiting, once; other lines before it are
    /// skipped, and with nothing queued it answers `None` at once.
    #[tokio::test]
    async fn pending_inbound_reports_a_queued_connected_without_waiting() {
        let (ctl_l, data_l) = fake_tnc_ports().await;
        let port = ctl_l.local_addr().unwrap().port();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let fake = tokio::spawn(async move {
            let (c, _) = ctl_l.accept().await.unwrap();
            let (_data, _) = data_l.accept().await.unwrap();
            let mut control = tokio::io::BufReader::new(c);
            read_cmd(&mut control).await.unwrap();
            read_cmd(&mut control).await.unwrap();
            go_rx.await.unwrap();
            control
                .get_mut()
                .write_all(b"BUFFER 0\rCONNECTED testc TESTA 2300\r")
                .await
                .unwrap();
            // Hold the connection until the client is done.
            while read_cmd(&mut control).await.is_some() {}
        });

        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        let t0 = Instant::now();
        assert_eq!(tnc.pending_inbound(), None);
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "{:?}",
            t0.elapsed()
        );

        go_tx.send(()).unwrap();
        // The reader task queues both lines; poll without blocking.
        let mut seen = None;
        for _ in 0..500 {
            seen = tnc.pending_inbound();
            if seen.is_some() {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(seen.as_deref(), Some("testc"));
        assert_eq!(tnc.pending_inbound(), None, "reported once");
        drop(tnc);
        fake.await.unwrap();
    }

    /// `listen` runs the handler once per inbound session, with that
    /// session's data stream and signals, sends DISCONNECT when the peer has
    /// not, opens a fresh data connection for the next session, and
    /// reconnects to the TNC after the control port closes. Stopped after
    /// two sessions on two control connections.
    #[tokio::test]
    async fn listen_runs_each_session_and_reconnects_after_the_control_port_closes() {
        let (ctl_l, data_l) = fake_tnc_ports().await;
        let port = ctl_l.local_addr().unwrap().port();
        let fake = tokio::spawn(async move {
            let mut log = Vec::new();
            for round in 1..=2u8 {
                let (c, _) = ctl_l.accept().await.unwrap();
                let (mut data, _) = data_l.accept().await.unwrap();
                let mut control = tokio::io::BufReader::new(c);
                log.push(read_cmd(&mut control).await.unwrap());
                log.push(read_cmd(&mut control).await.unwrap());
                control
                    .get_mut()
                    .write_all(format!("CONNECTED PEER{round} TESTA 2300\r").as_bytes())
                    .await
                    .unwrap();
                let mut got = [0u8; 2];
                data.read_exact(&mut got).await.unwrap();
                log.push(String::from_utf8_lossy(&got).into_owned());
                // The peer stays: listen hangs up itself.
                log.push(read_cmd(&mut control).await.unwrap());
                control
                    .get_mut()
                    .write_all(b"DISCONNECTED\r")
                    .await
                    .unwrap();
                // A fresh data connection for the next session.
                let (_next, _) = data_l.accept().await.unwrap();
                log.push(format!("data {round}"));
                // Then the TNC goes away: listen must come back.
                drop(control);
                drop(data);
                sleep(Duration::from_millis(600)).await;
            }
            log
        });

        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
        let listener = tokio::spawn(listen(port, "TESTA", move |mut data, signals| {
            let seen_tx = seen_tx.clone();
            async move {
                assert!(signals.lost.is_some() && signals.progress.is_some());
                assert!(!*signals.lost.as_ref().unwrap().borrow(), "a live session");
                seen_tx.send(()).unwrap();
                data.write_all(b"ok").await.unwrap();
                data
            }
        }));

        for _ in 0..2 {
            timeout(Duration::from_secs(20), seen_rx.recv())
                .await
                .expect("a session reached the handler")
                .unwrap();
        }
        let log = timeout(Duration::from_secs(20), fake)
            .await
            .expect("fake TNC finished")
            .unwrap();
        listener.abort();
        assert_eq!(
            log,
            [
                "MYCALL TESTA",
                "LISTEN ON",
                "ok",
                "DISCONNECT",
                "data 1",
                "MYCALL TESTA",
                "LISTEN ON",
                "ok",
                "DISCONNECT",
                "data 2",
            ]
        );
        assert!(seen_rx.try_recv().is_err(), "exactly two sessions");
    }

    // --- PTT count (station #713) -------------------------------------------

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn feed(p: &mut PttState, t0: Instant, lines: &[(u64, &str)]) {
        for (at, l) in lines {
            p.line(l, t0 + ms(*at));
        }
    }

    /// ON→OFF intervals add up; an open keydown counts up to the reading
    /// and is not closed by it.
    #[test]
    fn ptt_sums_keydowns_and_counts_an_open_one_to_the_reading() {
        let t0 = Instant::now();
        let mut p = PttState::default();
        feed(
            &mut p,
            t0,
            &[
                (0, "PTT ON"),
                (300, "PTT OFF"),
                (500, "PTT ON"),
                (700, "PTT OFF"),
                (900, "PTT ON"),
            ],
        );
        let at = |n| p.at(t0 + ms(n));
        assert_eq!(
            at(1000),
            TxTime {
                tx_ms: Some(600),
                keydowns: 3
            }
        );
        assert_eq!(
            at(1400),
            TxTime {
                tx_ms: Some(1000),
                keydowns: 3
            }
        );
    }

    /// DISCONNECTED closes an open keydown at that time.
    #[test]
    fn ptt_open_at_disconnected_is_closed_there() {
        let t0 = Instant::now();
        let mut p = PttState::default();
        feed(&mut p, t0, &[(0, "PTT ON"), (250, "DISCONNECTED")]);
        assert_eq!(
            p.at(t0 + ms(5000)),
            TxTime {
                tx_ms: Some(250),
                keydowns: 1
            }
        );
    }

    /// A second ON counts from itself (the earlier keydown's OFF was lost and
    /// its time is not guessed); an OFF without ON is a keydown with no time.
    #[test]
    fn ptt_lost_lines_are_counted_from_the_line_we_have() {
        let t0 = Instant::now();
        let mut p = PttState::default();
        feed(
            &mut p,
            t0,
            &[
                (0, "PTT ON"),
                (1000, "PTT ON"),
                (1200, "PTT OFF"),
                (1500, "PTT OFF"),
            ],
        );
        assert_eq!(
            p.at(t0 + ms(2000)),
            TxTime {
                tx_ms: Some(200),
                keydowns: 3
            }
        );
    }

    /// No PTT line on the connection is `None`; a working feed with nothing
    /// keyed in this count is `Some(0)`.
    #[test]
    fn ptt_none_without_lines_and_zero_for_a_feed_that_never_keyed() {
        let t0 = Instant::now();
        let mut p = PttState::default();
        feed(&mut p, t0, &[(0, "BUFFER 0"), (10, "CONNECTED A B 2300")]);
        assert_eq!(
            p.at(t0 + ms(100)),
            TxTime {
                tx_ms: None,
                keydowns: 0
            }
        );
        feed(&mut p, t0, &[(200, "PTT ON"), (300, "PTT OFF")]);
        p.command("LISTEN ON");
        assert_eq!(
            p.at(t0 + ms(400)),
            TxTime {
                tx_ms: Some(0),
                keydowns: 0
            }
        );
    }

    /// LISTEN ON starts a new count; a dial's CONNECTs keep counting, so the
    /// CALLs of every attempt are in it (failed attempts are airtime too).
    #[test]
    fn ptt_count_starts_at_listen_on_and_a_dial_keeps_counting() {
        let t0 = Instant::now();
        let mut p = PttState::default();
        feed(&mut p, t0, &[(0, "PTT ON"), (100, "PTT OFF")]);
        p.command("MYCALL A");
        p.command("LISTEN ON");
        p.command("LISTEN OFF");
        p.command("CONNECT A B");
        feed(
            &mut p,
            t0,
            &[(200, "PTT ON"), (300, "PTT OFF"), (400, "DISCONNECTED")],
        );
        p.command("CONNECT A B");
        feed(&mut p, t0, &[(500, "PTT ON"), (550, "PTT OFF")]);
        assert_eq!(
            p.at(t0 + ms(600)),
            TxTime {
                tx_ms: Some(150),
                keydowns: 2
            }
        );
        p.command("LISTEN ON");
        assert_eq!(
            p.at(t0 + ms(600)),
            TxTime {
                tx_ms: Some(0),
                keydowns: 0
            }
        );
    }

    /// An inbound ACCEPT already keying when we start a dial (no CONNECTED
    /// yet) is kept, open keydown included: the dial's CONNECT does not
    /// restart the count, and the inbound session that wins the race
    /// reports it.
    #[test]
    fn ptt_dial_keeps_an_inbound_accept_under_way() {
        let t0 = Instant::now();
        let mut p = PttState::default();
        p.command("LISTEN ON");
        feed(&mut p, t0, &[(0, "PTT ON")]);
        p.command("LISTEN OFF");
        p.command("CONNECT A B");
        feed(&mut p, t0, &[(80, "PTT OFF"), (90, "CONNECTED C A 2300")]);
        assert_eq!(
            p.at(t0 + ms(100)),
            TxTime {
                tx_ms: Some(80),
                keydowns: 1
            }
        );
    }

    /// The boundary is the DISCONNECTED line: a reading after it gives the
    /// ended session's figure, and a teardown restart keeps what came after
    /// it (the next call's ACCEPT, open keydown included). CONNECTED, or a
    /// CONNECT of ours, lifts it.
    #[test]
    fn ptt_disconnected_is_the_boundary_for_the_next_count() {
        let t0 = Instant::now();
        let mut p = PttState::default();
        p.command("LISTEN ON");
        feed(
            &mut p,
            t0,
            &[(0, "PTT ON"), (100, "PTT OFF"), (150, "CONNECTED B A 2300")],
        );
        feed(
            &mut p,
            t0,
            &[(200, "PTT ON"), (300, "DISCONNECTED"), (310, "PTT ON")],
        );
        let ended = TxTime {
            tx_ms: Some(200),
            keydowns: 2,
        };
        assert_eq!(p.at(t0 + ms(500)), ended);
        p.restart_after_teardown(1);
        assert_eq!(
            p.at(t0 + ms(500)),
            TxTime {
                tx_ms: Some(190),
                keydowns: 1
            }
        );
        // An inbound CONNECTED after a DISCONNECTED counts on from the total.
        let mut p = PttState::default();
        feed(
            &mut p,
            t0,
            &[(0, "PTT ON"), (50, "PTT OFF"), (60, "DISCONNECTED")],
        );
        feed(&mut p, t0, &[(100, "PTT ON"), (150, "PTT OFF")]);
        assert_eq!(p.at(t0 + ms(200)).tx_ms, Some(50));
        feed(&mut p, t0, &[(200, "CONNECTED A B 2300")]);
        assert_eq!(
            p.at(t0 + ms(300)),
            TxTime {
                tx_ms: Some(100),
                keydowns: 2
            }
        );
        // The teardown still subtracts only up to that DISCONNECTED, even
        // though the next call has connected since (Codex, #721).
        p.restart_after_teardown(0);
        assert_eq!(
            p.at(t0 + ms(300)),
            TxTime {
                tx_ms: Some(50),
                keydowns: 1
            }
        );
        // Without a DISCONNECTED since, a teardown restart drops everything.
        p.restart_after_teardown(1);
        assert_eq!(p.at(t0 + ms(300)).keydowns, 0);
    }

    /// A UTC midnight, as Unix ms: day 20_000's start.
    const MIDNIGHT: i64 = 20_000 * DAY_MS;

    /// A count whose `t0` is `before` ms ahead of [`MIDNIGHT`] on the
    /// wall clock (station #755).
    fn at_midnight(t0: Instant, before: i64) -> PttState {
        PttState {
            wall: Some((t0, MIDNIGHT - before)),
            ..PttState::default()
        }
    }

    /// Station #755: each keydown goes on the UTC day it was keyed on, one
    /// across midnight is split at it, and the days add up to `tx_ms`.
    #[test]
    fn ptt_time_is_split_by_the_utc_day_it_was_keyed_on() {
        let t0 = Instant::now();
        let mut p = at_midnight(t0, 1_000);
        feed(
            &mut p,
            t0,
            &[
                (0, "PTT ON"),
                (400, "PTT OFF"),
                (800, "PTT ON"),
                (1_300, "PTT OFF"),
                (1_500, "PTT ON"),
                (1_600, "PTT OFF"),
            ],
        );
        let (tx, days) = p.at_by_day(t0 + ms(2_000));
        assert_eq!(tx.tx_ms, Some(1_000));
        assert_eq!(days, vec![(19_999, 600), (20_000, 400)]);
        // An open keydown is split too, up to the reading.
        feed(&mut p, t0, &[(1_700, "PTT ON")]);
        let (tx, days) = p.at_by_day(t0 + ms(1_900));
        assert_eq!(tx.tx_ms, Some(1_200));
        assert_eq!(days, vec![(19_999, 600), (20_000, 600)]);
        // The figure is the same as without the split.
        assert_eq!(p.at(t0 + ms(1_900)), tx);
    }

    /// No PTT line: no days. A keydown ending at midnight exactly is all
    /// on the day before; one over two midnights covers three days.
    #[test]
    fn ptt_days_edges() {
        let t0 = Instant::now();
        let p = at_midnight(t0, 0);
        assert_eq!(p.at_by_day(t0), (TxTime::default(), Vec::new()));
        assert_eq!(split_days(MIDNIGHT, ms(300)), vec![(19_999, ms(300))]);
        assert_eq!(
            split_days(MIDNIGHT + 100, ms(DAY_MS as u64 + 300)),
            vec![
                (20_000, ms(100)),
                (19_999, ms(DAY_MS as u64)),
                (19_998, ms(200))
            ]
        );
        assert!(split_days(MIDNIGHT, Duration::ZERO).is_empty());
        // Days add up to the total exactly, whatever the rounding.
        let mut k = Keyed::default();
        k.add(Duration::from_micros(1_600), MIDNIGHT + 1);
        assert_eq!(k.ms(), 1);
        assert_eq!(k.day_ms().iter().map(|(_, m)| m).sum::<u64>(), 1);
    }

    /// A teardown subtracts its session's count day by day, and a later
    /// call's figure keeps its own days (station #755).
    #[test]
    fn a_teardown_subtracts_its_count_per_day() {
        let t0 = Instant::now();
        let mut p = at_midnight(t0, 1_000);
        p.command("LISTEN ON");
        feed(
            &mut p,
            t0,
            &[
                (0, "CONNECTED B A 2300"),
                (600, "PTT ON"),
                (1_200, "PTT OFF"),
                (1_300, "DISCONNECTED"),
                (1_400, "CONNECTED C A 2300"),
                (1_500, "PTT ON"),
                (1_700, "PTT OFF"),
                (1_800, "DISCONNECTED"),
            ],
        );
        let days = |p: &PttState, link| {
            let e = p.ended.iter().find(|e| e.link == link).unwrap();
            tx_days(&e.tx, e.seen)
        };
        assert_eq!(days(&p, 1), vec![(19_999, 400), (20_000, 200)]);
        p.restart_after_teardown(1);
        assert_eq!(
            days(&p, 1),
            vec![(19_999, 400), (20_000, 200)],
            "B keeps its figure"
        );
        assert_eq!(
            days(&p, 2),
            vec![(20_000, 200)],
            "C's alone, after B's teardown"
        );
        assert_eq!(p.at_by_day(t0 + ms(2_000)).1, vec![(20_000, 200)]);
        p.restart_after_teardown(2);
        assert_eq!(p.at_by_day(t0 + ms(2_000)).1, Vec::new());
    }

    /// B's DISCONNECTED, then C's whole call, are read before B's teardown:
    /// B and C each keep their own figure, B's teardown subtracts only B's
    /// count, and C's teardown then only C's (Codex, #721).
    #[test]
    fn a_later_call_that_ends_before_the_teardown_keeps_its_own_count() {
        let t0 = Instant::now();
        let mut p = PttState::default();
        p.command("LISTEN ON");
        feed(
            &mut p,
            t0,
            &[
                (0, "CONNECTED B A 2300"),
                (10, "PTT ON"),
                (110, "PTT OFF"),
                (120, "DISCONNECTED"),
                (200, "CONNECTED C A 2300"),
                (210, "PTT ON"),
                (260, "PTT OFF"),
                (270, "DISCONNECTED"),
                (300, "PTT ON"),
            ],
        );
        let figure = |p: &PttState, link| {
            p.ended
                .iter()
                .rev()
                .find(|e| e.link == link)
                .map(Ended::tx_time)
        };
        let b = TxTime {
            tx_ms: Some(100),
            keydowns: 1,
        };
        let c = TxTime {
            tx_ms: Some(50),
            keydowns: 1,
        };
        assert_eq!(figure(&p, 1), Some(b), "C's end does not replace B's");
        p.restart_after_teardown(1);
        assert_eq!(figure(&p, 1), Some(b), "B's figure stays readable");
        // C's session runs after B's teardown, and reads C's figure alone.
        assert_eq!(figure(&p, 2), Some(c), "C's figure is not B's plus C's");
        assert_eq!(p.at(t0 + ms(400)), c, "C's reading is frozen at its end");
        p.restart_after_teardown(2);
        assert_eq!(
            p.at(t0 + ms(400)),
            TxTime {
                tx_ms: Some(100),
                keydowns: 1
            },
            "the next call's open keydown only"
        );
        // Each boundary is used once: a second teardown restarts in full.
        p.restart_after_teardown(2);
        assert_eq!(p.at(t0 + ms(400)).keydowns, 0);
    }

    /// A session reads its own link's figure at that link's DISCONNECTED,
    /// even when the next call's ACCEPT and CONNECTED were read before it
    /// reads (Codex, #721).
    #[test]
    fn a_session_reads_the_figure_its_link_ended_with() {
        let meter = PttMeter::new();
        meter.line("PTT ON");
        meter.line("PTT OFF");
        meter.line("CONNECTED B A 2300");
        let link = meter.link();
        meter.line("PTT ON");
        meter.line("PTT OFF");
        assert_eq!(
            meter.tx_time_on(link).keydowns,
            2,
            "live while the link is up"
        );
        meter.line("DISCONNECTED");
        meter.line("PTT ON");
        meter.line("PTT OFF");
        meter.line("CONNECTED C A 2300");
        assert_eq!(meter.tx_time().keydowns, 3, "the meter counts on");
        let ended = meter.tx_time_on(link);
        assert_eq!(ended.keydowns, 2, "the ended session's figure");
        assert!(ended.tx_ms.is_some());
        // The next session, on the next link, reads live.
        assert_eq!(meter.tx_time_on(meter.link()).keydowns, 3);
    }

    /// One step of a [`fake_ptt`] script.
    enum Step {
        Say(&'static str),
        Wait(u64),
    }

    /// A fake TNC that plays `script` on its control port when the client
    /// first sends `trigger`, answers DISCONNECT with DISCONNECTED, holds
    /// the data connection, and stops when the client hangs up.
    async fn fake_ptt(
        trigger: &'static str,
        script: Vec<Step>,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let (ctl_l, data_l) = fake_tnc_ports().await;
        let port = ctl_l.local_addr().unwrap().port();
        let fake = tokio::spawn(async move {
            let (c, _) = ctl_l.accept().await.unwrap();
            let _data = data_l.accept().await.unwrap();
            let mut control = tokio::io::BufReader::new(c);
            let mut script = Some(script);
            while let Some(cmd) = read_cmd(&mut control).await {
                if cmd.starts_with(trigger) {
                    for step in script.take().unwrap_or_default() {
                        match step {
                            Step::Say(l) => {
                                control.get_mut().write_all(l.as_bytes()).await.unwrap()
                            }
                            Step::Wait(n) => sleep(ms(n)).await,
                        }
                    }
                } else if cmd == "DISCONNECT" {
                    control
                        .get_mut()
                        .write_all(b"DISCONNECTED\r")
                        .await
                        .unwrap();
                }
            }
        });
        (port, fake)
    }

    fn tx_ms(c: &Control) -> u64 {
        c.tx_time().tx_ms.expect("PTT lines were seen")
    }

    /// A caller: the CALL keydown before CONNECTED counts (the count starts
    /// at CONNECT), and a keydown still open is counted up to the reading.
    #[tokio::test]
    async fn caller_counts_ptt_from_connect_including_the_call() {
        use Step::*;
        let (port, fake) = fake_ptt(
            "CONNECT ",
            vec![
                Say("PTT ON\r"),
                Wait(300),
                Say("PTT OFF\rCONNECTED A B 2300\r"),
                Wait(100),
                Say("PTT ON\rBUFFER 1\r"),
            ],
        )
        .await;
        let mut o = CallOptions::new(port, "A", "B");
        o.connect_timeout = Duration::from_secs(5);
        let mut s = call(&o).await.unwrap().expect("connected");
        s.ctl
            .wait_line(|l| l == "BUFFER 1", Duration::from_secs(5))
            .await
            .expect("fake reported its lines");
        sleep(ms(300)).await;
        let t = tx_ms(&s.ctl);
        assert_eq!(s.ctl.tx_time().keydowns, 2);
        assert!((500..3000).contains(&t), "CALL 300 ms + open 300 ms: {t}");
        drop(s);
        fake.await.unwrap();
    }

    /// A responder: the ACCEPT keydown before CONNECTED counts (LISTEN ON is
    /// the floor), a double ON counts from the second, an OFF without ON
    /// adds a keydown and no time, and DISCONNECTED closes an open keydown.
    /// The session's signals carry the same count.
    #[tokio::test]
    async fn responder_counts_ptt_from_listen_on_and_handles_lost_lines() {
        use Step::*;
        let (port, fake) = fake_ptt(
            "LISTEN ON",
            vec![
                Say("PTT ON\r"),
                Wait(300),
                Say("PTT OFF\rCONNECTED TESTB TESTA 2300\rPTT ON\r"),
                Wait(1500),
                Say("PTT ON\r"),
                Wait(200),
                Say("PTT OFF\rPTT OFF\rPTT ON\r"),
                Wait(200),
                Say("DISCONNECTED\rBUFFER 1\r"),
            ],
        )
        .await;
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        tnc.ctl
            .wait_line(|l| l == "BUFFER 1", Duration::from_secs(10))
            .await
            .expect("fake reported its lines");
        let signals = tnc.ctl.signals();
        sleep(ms(500)).await;
        let t = tx_ms(&tnc.ctl);
        // ACCEPT 300 + second ON 200 + open-at-DISCONNECTED 200; the 1500 ms
        // of the ON whose OFF was lost is not counted, nor anything after
        // DISCONNECTED.
        assert!((600..1400).contains(&t), "{t}");
        assert_eq!(tnc.ctl.tx_time().keydowns, 5);
        assert_eq!(signals.ptt.expect("meter").tx_time(), tnc.ctl.tx_time());
        drop(tnc);
        fake.await.unwrap();
    }

    /// A dial whose CALLs key and never connect returns its TX in
    /// `Dial::Failed`, read before its LISTEN ON starts a new count.
    #[tokio::test]
    async fn failed_dial_returns_its_tx() {
        let (port, fake) = fake_station(vec!["PTT ON\rPTT OFF\rDISCONNECTED\r"; 2]).await;
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        let got = tnc.dial("TESTB", 2, Duration::from_secs(5)).await.unwrap();
        let Dial::Failed(tx) = got else {
            panic!("{got:?}")
        };
        assert_eq!(tx.keydowns, 2, "both attempts' CALLs");
        assert!(tx.tx_ms.is_some());
        // LISTEN ON then started a new count.
        assert_eq!(
            tnc.ctl.tx_time(),
            TxTime {
                tx_ms: Some(0),
                keydowns: 0
            }
        );
        drop(tnc);
        fake.await.unwrap();
    }

    /// `listen` with two inbound sessions on one control connection: each
    /// report counts only its own keydowns, ACCEPT included, and not the
    /// first session's teardown.
    #[tokio::test]
    async fn listen_starts_a_new_tx_count_for_each_inbound_session() {
        let (ctl_l, data_l) = fake_tnc_ports().await;
        let port = ctl_l.local_addr().unwrap().port();
        let fake = tokio::spawn(async move {
            let (c, _) = ctl_l.accept().await.unwrap();
            let mut held = vec![data_l.accept().await.unwrap().0];
            let mut control = tokio::io::BufReader::new(c);
            assert_eq!(read_cmd(&mut control).await.unwrap(), "MYCALL TESTA");
            assert_eq!(read_cmd(&mut control).await.unwrap(), "LISTEN ON");
            let w = control.get_mut();
            w.write_all(b"PTT ON\rPTT OFF\rCONNECTED TESTB TESTA 2300\rPTT ON\rPTT OFF\r")
                .await
                .unwrap();
            assert_eq!(read_cmd(&mut control).await.unwrap(), "DISCONNECT");
            // The DISCONNECT frame keys too: part of the first session.
            let w = control.get_mut();
            // The next call's ACCEPT comes in the same read as DISCONNECTED:
            // the count's boundary is that line, not the teardown.
            w.write_all(b"PTT ON\rPTT OFF\rDISCONNECTED\rPTT ON\rPTT OFF\r")
                .await
                .unwrap();
            held.push(data_l.accept().await.unwrap().0);
            let w = control.get_mut();
            w.write_all(b"CONNECTED TESTC TESTA 2300\r").await.unwrap();
            assert_eq!(read_cmd(&mut control).await.unwrap(), "DISCONNECT");
            control
                .get_mut()
                .write_all(b"DISCONNECTED\r")
                .await
                .unwrap();
            // Hold on until the test stops.
            std::future::pending::<()>().await;
        });
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
        let listener = tokio::spawn(listen(port, "TESTA", move |data, signals| {
            let seen_tx = seen_tx.clone();
            async move {
                sleep(ms(300)).await;
                seen_tx.send(signals.ptt.expect("meter").tx_time()).unwrap();
                data
            }
        }));
        let mut keydowns = Vec::new();
        for _ in 0..2 {
            let tx = timeout(Duration::from_secs(20), seen_rx.recv())
                .await
                .expect("a session reached the handler")
                .unwrap();
            assert!(tx.tx_ms.is_some());
            keydowns.push(tx.keydowns);
        }
        listener.abort();
        let _ = listener.await;
        assert_eq!(keydowns, [2, 1], "ACCEPT + one, then ACCEPT only");
        fake.abort();
    }

    /// A call that arrives while `end_session` reopens the data port keys
    /// its ACCEPT before our LISTEN ON: the new count keeps it, and has
    /// none of the ended session's keydowns.
    #[tokio::test]
    async fn end_session_keeps_an_accept_keyed_while_the_data_port_reopens() {
        use Step::*;
        // The ACCEPT keys during the reopen, or arrives in the same read as
        // DISCONNECTED (before the teardown resumes), with its PTT OFF later.
        for same_read in [false, true] {
            let script = if same_read {
                vec![
                    Say("PTT ON\rPTT OFF\rDISCONNECTED\rPTT ON\r"),
                    Wait(250),
                    Say("PTT OFF\rBUFFER 1\r"),
                ]
            } else {
                vec![
                    Say("PTT ON\rPTT OFF\rDISCONNECTED\r"),
                    // Inside open_data's 500 ms refusal check.
                    Wait(250),
                    Say("PTT ON\rPTT OFF\rBUFFER 1\r"),
                ]
            };
            let (port, fake) = fake_ptt("DISCONNECT", script).await;
            let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
            tnc.ctl.ptt.line("PTT ON");
            tnc.ctl.ptt.line("PTT OFF");
            tnc.end_session(ms(200)).await.expect("data port reopened");
            tnc.ctl
                .wait_line(|l| l == "BUFFER 1", Duration::from_secs(5))
                .await
                .expect("fake reported its lines");
            let tx = tnc.ctl.tx_time();
            assert_eq!(tx.keydowns, 1, "the new call's ACCEPT only ({same_read})");
            if same_read {
                let t = tx.tx_ms.unwrap();
                assert!(t >= 200, "the ACCEPT keeps its start time: {t}");
            }
            drop(tnc);
            fake.await.unwrap();
        }
    }

    /// The reader runs ahead of the Station: B's call, its DISCONNECTED and
    /// C's call are all read before the Station takes B's CONNECTED. B's
    /// session is pinned to B's link and reads B's figure (Codex, #721).
    #[tokio::test]
    async fn a_session_is_pinned_to_the_connected_it_was_started_on() {
        use Step::*;
        let (port, fake) = fake_ptt(
            "LISTEN ON",
            vec![Say(
                "PTT ON\rPTT OFF\rCONNECTED TESTB TESTA 2300\rDISCONNECTED\r\
                 PTT ON\rPTT OFF\rCONNECTED TESTC TESTA 2300\r",
            )],
        )
        .await;
        let mut tnc = StationTnc::open(port, "TESTA").await.unwrap();
        // Let the reader take every line before the Station looks.
        sleep(ms(300)).await;
        assert_eq!(
            tnc.next_event(ms(100)).await,
            TncEvent::Inbound("testb".into())
        );
        let b = tnc.ctl.signals().ptt.expect("meter");
        assert_eq!(b.tx_time_on(b.link()).keydowns, 1, "B's ACCEPT only");
        assert_eq!(
            tnc.next_event(ms(100)).await,
            TncEvent::Inbound("testc".into())
        );
        let c = tnc.ctl.signals().ptt.expect("meter");
        assert_eq!(c.tx_time_on(c.link()).keydowns, 2, "C's link is live");
        drop(tnc);
        fake.await.unwrap();
    }

    /// A TNC that sends no PTT line: `None` and no keydowns.
    #[tokio::test]
    async fn no_ptt_lines_is_none() {
        let (port, fake) = fake_drainer("BUFFER 9000\rBUFFER 0\r", None).await;
        let tnc = open_reported(port, "BUFFER 0").await;
        assert_eq!(
            tnc.ctl.tx_time(),
            TxTime {
                tx_ms: None,
                keydowns: 0
            }
        );
        drop(tnc);
        fake.await.unwrap();
    }
}
