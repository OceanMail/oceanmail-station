//! Shared helpers for the `oceanmail-ocp station` process tests (station
//! #679): a fake Mercury TNC on loopback (control port P, data port P+1),
//! a fake Mercury pair that joins two Stations (station #741, from #731),
//! the `Station` child wrapper with its log, and a spawn builder. Each test
//! file includes it with `mod support;` and uses what it needs.
#![allow(dead_code)]

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub const BIN: &str = env!("CARGO_BIN_EXE_oceanmail-ocp");

/// How the fake TNC answers a `CONNECT` line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnConnect {
    /// No answer: the dial is left to the Station's own limits.
    Nothing,
    /// `DISCONNECTED`: every call fails at once.
    Disconnected,
    /// No answer to the first `CONNECT`, and `CONNECTED testa peerb` to the
    /// second: a dial that connects only on its second attempt. Any later
    /// one gets `DISCONNECTED`.
    SecondConnects,
    /// `CONNECTED testa peerb`, then the caller's OFFER is read from the
    /// newest data connection (anything left from an earlier session is
    /// skipped) and its fingerprints are passed to the test
    /// ([`FakeTnc::offers`]), then `DISCONNECTED`: every call ends before a
    /// transfer, so the items stay queued (station #760, from band2).
    ReadOffer,
}

/// The fake TNC's settings, from [`FakeTnc::setup`]. The defaults answer
/// `DISCONNECT` and `ABORT` with `DISCONNECTED`, leave `CONNECT` unanswered, and keep
/// every data connection open until the test ends.
#[derive(Clone, Copy, Debug)]
pub struct TncSetup {
    answer_disconnect: bool,
    on_connect: OnConnect,
    hold_data: bool,
    close_at_listen: bool,
    hold_call: bool,
}

impl TncSetup {
    /// Never answer `DISCONNECT` (or `ABORT`), as Mercury can hold
    /// `DISCONNECT` for minutes.
    pub fn hold_disconnect(mut self) -> Self {
        self.answer_disconnect = false;
        self
    }

    pub fn on_connect(mut self, on_connect: OnConnect) -> Self {
        self.on_connect = on_connect;
        self
    }

    /// Hand each data connection to the test without keeping a copy, so it
    /// closes when the test drops it.
    pub fn release_data(mut self) -> Self {
        self.hold_data = false;
        self
    }

    /// Take `MYCALL` and `LISTEN ON`, let the data port connect, then close
    /// both at once, every time ([`FakeTnc::closed`] counts them): a TNC
    /// that accepts and hangs up (station #760, from retention).
    pub fn close_at_listen(mut self) -> Self {
        self.close_at_listen = true;
        self
    }

    /// With [`OnConnect::ReadOffer`]: keep each call up after its OFFER is
    /// read, until the test sends on [`FakeTnc::hang_up`] (or 20 s pass),
    /// then send `DISCONNECTED` (station #834).
    pub fn hold_call(mut self) -> Self {
        self.hold_call = true;
        self
    }

    pub fn start(self) -> FakeTnc {
        let (ctl, data) = loop {
            let ctl = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = ctl.local_addr().unwrap().port();
            if let Some(next) = port.checked_add(1) {
                if let Ok(data) = TcpListener::bind(("127.0.0.1", next)) {
                    break (ctl, data);
                }
            }
        };
        let port = ctl.local_addr().unwrap().port();
        let hold_data = self.hold_data;
        let (data_tx, data_rx) = mpsc::channel();
        // The newest data connection, kept only for ReadOffer and
        // close_at_listen: a copy kept otherwise would hold the socket open
        // after the test drops it under release_data (Codex P2 on #766).
        let keep_newest = self.on_connect == OnConnect::ReadOffer || self.close_at_listen;
        let newest: Arc<Mutex<Option<TcpStream>>> = Arc::default();
        let newest_in = newest.clone();
        thread::spawn(move || {
            let mut held = Vec::new();
            for s in data.incoming().flatten() {
                if keep_newest {
                    *newest_in.lock().unwrap() = Some(s.try_clone().unwrap());
                }
                if hold_data {
                    let _ = data_tx.send(s.try_clone().unwrap());
                    held.push(s);
                } else {
                    let _ = data_tx.send(s);
                }
            }
        });
        let (ctl_tx, control) = mpsc::channel();
        let (line_tx, lines) = mpsc::channel();
        let (offer_tx, offers) = mpsc::channel();
        let (hang_up, hang_up_rx) = mpsc::channel::<()>();
        let hang_up_rx = Arc::new(Mutex::new(hang_up_rx));
        let closed = Arc::new(AtomicUsize::new(0));
        let closed_by = closed.clone();
        thread::spawn(move || {
            for s in ctl.incoming().flatten() {
                let mut w = s.try_clone().unwrap();
                let _ = ctl_tx.send(s.try_clone().unwrap());
                let line_tx = line_tx.clone();
                let offer_tx = offer_tx.clone();
                let (newest, closed) = (newest.clone(), closed_by.clone());
                let hang_up_rx = hang_up_rx.clone();
                thread::spawn(move || {
                    let mut r = BufReader::new(s);
                    let mut buf = Vec::new();
                    let mut connects = 0;
                    while r
                        .read_until(b'\r', &mut buf)
                        .map(|n| n > 0)
                        .unwrap_or(false)
                    {
                        let line = String::from_utf8_lossy(&buf).trim().to_string();
                        buf.clear();
                        if line.starts_with("CONNECT ") {
                            connects += 1;
                        }
                        let _ = line_tx.send(line.clone());
                        if self.close_at_listen && line == "LISTEN ON" {
                            // The Station opens the data port next: wait
                            // for it (the last one was taken), then shut
                            // both down, with every copy.
                            let t0 = Instant::now();
                            let data = loop {
                                let d = newest.lock().unwrap().take();
                                if d.is_some() || t0.elapsed() > Duration::from_secs(10) {
                                    break d;
                                }
                                thread::sleep(Duration::from_millis(10));
                            };
                            if let Some(d) = data {
                                let _ = d.shutdown(Shutdown::Both);
                            }
                            let _ = w.shutdown(Shutdown::Both);
                            closed.fetch_add(1, Ordering::SeqCst);
                            break;
                        }
                        if self.on_connect == OnConnect::ReadOffer && line.starts_with("CONNECT ") {
                            let _ = w.write_all(b"CONNECTED testa peerb 2300\r");
                            let data = newest
                                .lock()
                                .unwrap()
                                .as_ref()
                                .map(|d| d.try_clone().unwrap());
                            let Some(mut d) = data else {
                                continue;
                            };
                            d.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
                            while let Some((t, body)) = read_frame(&mut d) {
                                if t == oceanmail_ocp::wire::OFFER {
                                    let fps = oceanmail_ocp::wire::decode_offer(&body)
                                        .unwrap()
                                        .iter()
                                        .map(|e| e.fp)
                                        .collect();
                                    let _ = offer_tx.send(fps);
                                    break;
                                }
                            }
                            if self.hold_call {
                                let _ = hang_up_rx
                                    .lock()
                                    .unwrap()
                                    .recv_timeout(Duration::from_secs(20));
                            }
                            let _ = w.write_all(b"DISCONNECTED\r");
                            continue;
                        }
                        let reply = self.reply(&line, connects);
                        let _ = w.write_all(reply);
                    }
                });
            }
        });
        FakeTnc {
            port,
            control,
            data: data_rx,
            lines,
            offers,
            hang_up,
            closed,
        }
    }

    /// The answer to control `line`, the `connects`-th `CONNECT` so far.
    fn reply(&self, line: &str, connects: u32) -> &'static [u8] {
        if line == "DISCONNECT" || line == "ABORT" {
            return if self.answer_disconnect {
                b"DISCONNECTED\r"
            } else {
                b""
            };
        }
        if !line.starts_with("CONNECT ") {
            return b"";
        }
        match (self.on_connect, connects) {
            (OnConnect::Nothing | OnConnect::ReadOffer, _) => b"",
            (OnConnect::SecondConnects, 1) => b"",
            (OnConnect::SecondConnects, 2) => b"CONNECTED testa peerb 2300\r",
            (OnConnect::Disconnected | OnConnect::SecondConnects, _) => b"DISCONNECTED\r",
        }
    }
}

/// A fake Mercury TNC on loopback. It passes each control line to the test
/// (`lines`), and hands it each control and data connection.
pub struct FakeTnc {
    pub port: u16,
    pub control: mpsc::Receiver<TcpStream>,
    pub data: mpsc::Receiver<TcpStream>,
    pub lines: mpsc::Receiver<String>,
    /// With [`OnConnect::ReadOffer`]: each call's OFFER, its fingerprints
    /// in offer order.
    pub offers: mpsc::Receiver<Vec<oceanmail_ocp::wire::Fingerprint>>,
    /// With [`TncSetup::hold_call`]: a send ends the call being held.
    pub hang_up: mpsc::Sender<()>,
    /// With [`TncSetup::close_at_listen`]: the control connections closed.
    pub closed: Arc<AtomicUsize>,
}

impl FakeTnc {
    pub fn setup() -> TncSetup {
        TncSetup {
            answer_disconnect: true,
            on_connect: OnConnect::Nothing,
            hold_data: true,
            close_at_listen: false,
            hold_call: false,
        }
    }

    /// The `CONNECT` lines seen within `limit`.
    pub fn connects_within(&self, limit: Duration) -> usize {
        let end = Instant::now() + limit;
        let mut n = 0;
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            match self.lines.recv_timeout(left) {
                Ok(l) if l.starts_with("CONNECT ") => n += 1,
                Ok(_) => continue,
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        n
    }

    /// Wait for the first `CONNECT`; false if none comes within `limit`.
    pub fn first_connect(&self, limit: Duration) -> bool {
        self.wait_line_with(limit, |l| l.starts_with("CONNECT "))
    }

    /// Wait for the control line `want`; false if it doesn't come within
    /// `limit`.
    pub fn wait_line(&self, want: &str, limit: Duration) -> bool {
        self.wait_line_with(limit, |l| l == want)
    }

    fn wait_line_with(&self, limit: Duration, want: impl Fn(&str) -> bool) -> bool {
        let end = Instant::now() + limit;
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            match self.lines.recv_timeout(left) {
                Ok(l) if want(&l) => return true,
                Ok(_) => continue,
                Err(_) => return false,
            }
        }
        false
    }
}

/// One framed OCP message from `r`: type, varint length, body.
pub fn read_frame(r: &mut impl Read) -> Option<(u8, Vec<u8>)> {
    let mut t = [0u8; 1];
    r.read_exact(&mut t).ok()?;
    let mut len: u64 = 0;
    let mut shift = 0;
    loop {
        let mut c = [0u8; 1];
        r.read_exact(&mut c).ok()?;
        len |= u64::from(c[0] & 0x7f) << shift;
        if c[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    let mut body = vec![0u8; usize::try_from(len).ok()?];
    r.read_exact(&mut body).ok()?;
    Some((t[0], body))
}

/// A loopback port nobody listens on (it was free a moment ago).
pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A running `oceanmail-ocp station`. Its stderr is collected in `log`.
/// Dropped, it is killed, and its spool root is removed if it owns one.
pub struct Station {
    pub child: Child,
    stderr: Arc<Mutex<String>>,
    reader: Option<JoinHandle<()>>,
    root: Option<PathBuf>,
}

impl Station {
    /// Everything the station has written to stderr so far.
    pub fn log(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    /// Wait until the log holds `want`; false after `limit`.
    pub fn wait_log(&self, want: &str, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        while Instant::now() < end {
            if self.log().contains(want) {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// The spool root this station removes when dropped, if any.
    pub fn root(&self) -> &Path {
        self.root.as_deref().expect("a station that owns its root")
    }

    /// Send SIGTERM.
    pub fn sigterm(&self) {
        let ok = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap()
            .success();
        assert!(ok, "kill -TERM");
    }

    /// Wait for exit; return the status, how long it took and the whole
    /// stderr. Fails the test if the station is still running after
    /// `limit`.
    pub fn wait_exit(&mut self, limit: Duration) -> (ExitStatus, Duration, String) {
        let t0 = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                if let Some(reader) = self.reader.take() {
                    let _ = reader.join();
                }
                return (status, t0.elapsed(), self.log());
            }
            assert!(
                t0.elapsed() < limit,
                "station ignored SIGTERM for {limit:?}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Kill the station and keep its spool root, for a restart on it.
    pub fn kill_keeping_root(mut self) {
        self.root = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Station {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(root) = &self.root {
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

// ------------------------------------------------------- fake Mercury pair

/// One Station's end of the fake Mercury pair: its control writer and its
/// newest idle data connection.
#[derive(Default)]
struct Side {
    ctl: Option<TcpStream>,
    data: Option<TcpStream>,
    /// The last `LISTEN` was `OFF`: calls to this side fail.
    deaf: bool,
}

/// The two data connections of the link in progress, if any.
type Live = Arc<Mutex<Option<(TcpStream, TcpStream)>>>;

/// Two fake Mercury TNCs joined back to back: a `CONNECT` on one side
/// answers `CONNECTED` on both and joins their data connections, or
/// `DISCONNECTED` when the other side doesn't listen (`LISTEN OFF`); a
/// `DISCONNECT` on either ends the link and answers `DISCONNECTED` on both.
/// Bytes a side writes are reported to it as `BUFFER n` then `BUFFER 0`, so
/// a Station's teardown sees its buffer drain and does not wait out its
/// drain limit. Returns each side's control port (data port = control + 1).
pub fn mercury_pair() -> [u16; 2] {
    let sides: Arc<[Mutex<Side>; 2]> = Arc::new([Mutex::default(), Mutex::default()]);
    let live: Live = Arc::new(Mutex::new(None));
    let mut ports = [0u16; 2];
    for (i, port) in ports.iter_mut().enumerate() {
        let (ctl, data) = loop {
            let ctl = TcpListener::bind("127.0.0.1:0").unwrap();
            let p = ctl.local_addr().unwrap().port();
            if let Some(next) = p.checked_add(1) {
                if let Ok(data) = TcpListener::bind(("127.0.0.1", next)) {
                    break (ctl, data);
                }
            }
        };
        *port = ctl.local_addr().unwrap().port();
        let s = sides.clone();
        thread::spawn(move || {
            for d in data.incoming().flatten() {
                s[i].lock().unwrap().data = Some(d);
            }
        });
        let (s, live) = (sides.clone(), live.clone());
        thread::spawn(move || {
            for c in ctl.incoming().flatten() {
                s[i].lock().unwrap().ctl = Some(c.try_clone().unwrap());
                let (s, live) = (s.clone(), live.clone());
                thread::spawn(move || control(i, c, s, live));
            }
        });
    }
    ports
}

fn say(sides: &[Mutex<Side>; 2], i: usize, line: &str) {
    if let Some(c) = sides[i].lock().unwrap().ctl.as_mut() {
        let _ = c.write_all(format!("{line}\r").as_bytes());
    }
}

/// Side `i`'s control connection: act on the commands its Station sends.
fn control(i: usize, c: TcpStream, sides: Arc<[Mutex<Side>; 2]>, live: Live) {
    let mut r = BufReader::new(c);
    let mut buf = Vec::new();
    while r
        .read_until(b'\r', &mut buf)
        .map(|n| n > 0)
        .unwrap_or(false)
    {
        let line = String::from_utf8_lossy(&buf).trim().to_string();
        buf.clear();
        if let Some(on) = line.strip_prefix("LISTEN ") {
            sides[i].lock().unwrap().deaf = on == "OFF";
        } else if let Some(rest) = line.strip_prefix("CONNECT ") {
            // A Station between two calls is deaf only for a moment.
            let t0 = Instant::now();
            while sides[1 - i].lock().unwrap().deaf && t0.elapsed() < Duration::from_secs(1) {
                thread::sleep(Duration::from_millis(50));
            }
            if sides[1 - i].lock().unwrap().deaf {
                say(&sides, i, "DISCONNECTED");
                continue;
            }
            // Wait for both Stations' data connections (each reopens its
            // own after a session).
            let t0 = Instant::now();
            let pair = loop {
                let a = sides[i].lock().unwrap().data.take();
                let b = sides[1 - i].lock().unwrap().data.take();
                match (a, b) {
                    (Some(a), Some(b)) => break Some((a, b)),
                    (a, b) => {
                        if let Some(a) = a {
                            sides[i].lock().unwrap().data = Some(a);
                        }
                        if let Some(b) = b {
                            sides[1 - i].lock().unwrap().data = Some(b);
                        }
                        if t0.elapsed() > Duration::from_secs(10) {
                            break None;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            };
            let Some((a, b)) = pair else {
                say(&sides, i, "DISCONNECTED");
                continue;
            };
            *live.lock().unwrap() = Some((a.try_clone().unwrap(), b.try_clone().unwrap()));
            say(&sides, i, &format!("CONNECTED {rest} 2300"));
            say(&sides, 1 - i, &format!("CONNECTED {rest} 2300"));
            pump(
                a.try_clone().unwrap(),
                b.try_clone().unwrap(),
                i,
                sides.clone(),
            );
            pump(b, a, 1 - i, sides.clone());
        } else if line == "DISCONNECT" {
            if let Some((a, b)) = live.lock().unwrap().take() {
                let _ = a.shutdown(Shutdown::Both);
                let _ = b.shutdown(Shutdown::Both);
                say(&sides, 1 - i, "DISCONNECTED");
            }
            say(&sides, i, "DISCONNECTED");
        }
    }
}

/// Copy what side `from` writes to the other side, reporting each chunk to
/// side `from` as a buffer that fills and drains.
fn pump(mut src: TcpStream, mut dst: TcpStream, from: usize, sides: Arc<[Mutex<Side>; 2]>) {
    thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match src.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if dst.write_all(&chunk[..n]).is_err() {
                        break;
                    }
                    say(&sides, from, &format!("BUFFER {n}"));
                    say(&sides, from, "BUFFER 0");
                }
            }
        }
    });
}

/// Builds an `oceanmail-ocp station` run: `--spool`, `--mycall testa` and
/// `--tnc-port`, lab mode, and no `OCEANMAIL_TNC_HOST`. Everything else is
/// the test's.
pub struct Spawn {
    cmd: Command,
    root: Option<PathBuf>,
}

impl Spawn {
    pub fn new(spool: &Path, port: u16) -> Self {
        Self::station(spool, "testa", port)
    }

    /// [`Spawn::new`] as `mycall`, for a test with two Stations.
    pub fn station(spool: &Path, mycall: &str, port: u16) -> Self {
        let mut cmd = Command::new(BIN);
        cmd.args(["station", "--spool"])
            .arg(spool)
            .args(["--mycall", mycall, "--tnc-port"])
            .arg(port.to_string())
            .env("OCEANMAIL_LAB_MODE", "1")
            .env_remove("OCEANMAIL_TNC_HOST");
        Spawn { cmd, root: None }
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        self.cmd.args(args);
        self
    }

    pub fn arg(mut self, arg: impl AsRef<std::ffi::OsStr>) -> Self {
        self.cmd.arg(arg);
        self
    }

    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.cmd.env(key, value);
        self
    }

    pub fn env_remove(mut self, key: &str) -> Self {
        self.cmd.env_remove(key);
        self
    }

    /// Remove `root` when the station is dropped.
    pub fn owns_root(mut self, root: &Path) -> Self {
        self.root = Some(root.to_path_buf());
        self
    }

    pub fn spawn(mut self) -> Station {
        let mut child = self
            .cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = Arc::new(Mutex::new(String::new()));
        let sink = stderr.clone();
        let mut pipe = child.stderr.take().unwrap();
        let reader = thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
        Station {
            child,
            stderr,
            reader: Some(reader),
            root: self.root,
        }
    }
}
