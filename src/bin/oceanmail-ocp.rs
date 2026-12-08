// SPDX-License-Identifier: AGPL-3.0-only
//! `oceanmail-ocp`: run one OCP session (0.1 or 0.2) from the command line.
//!
//! Lab/diagnostic tool, not the mail path. Arguments mirror
//! `lab/s0-sim/ocp.py` so the S0 harness can run either implementation.
//!
//! ```text
//! oceanmail-ocp send   (--tnc-port P --peer B | --stdio) --mycall A
//!                      --queue DIR --sent DIR --state DIR [--band 1] [--sealing 0]
//!                      [--guard-s 900] [--connect-attempts 3] [--tnc-log F]
//!     One caller session. Offers every file in --queue, sends what the peer
//!     wants, records custody in --state/custody-received.jsonl, and moves
//!     items with custody to --sent. Exit 0 when every item got custody,
//!     1 when some did not, 2 link broke / guard / protocol error,
//!     3 no session, 5 ERROR exchange (version, sealing, band).
//!
//!     With --from-store DIR instead of --queue/--sent, offer every verified
//!     item a relay's store holds (spec §5); items stay in the store.
//!
//!     OCP 0.2: with --inbox DIR, also want every item the responder offers
//!     back and store it in DIR (custody given is appended to
//!     --state/custody-given.jsonl). Without --inbox the responder's
//!     manifest is still pulled but nothing is wanted. With --inbox and an
//!     empty queue the call still runs (pull only).
//!
//! Common options: [--max-version 0.1|0.2] (default 0.2: speak up to it)
//!                 [--progress-s 300] (0.2: PROGRESS interval while receiving)
//!
//! oceanmail-ocp recv   --store DIR --station NAME [--band 1] [--sealing 0]
//!                      [--accept-bands 1] [--guard-s 900] [--max-item-bytes N]
//!     One responder session on stdin/stdout (run under
//!     `mercury_tnc.py listen -- oceanmail-ocp recv ...`). Custody given is
//!     appended to DIR/../custody-given.jsonl. OCP 0.2: with --outbox DIR
//!     --outbox-sent DIR2, offer every file in DIR back to the caller and
//!     move those that got custody to DIR2.
//!
//! oceanmail-ocp listen --tnc-port P --store DIR --station NAME [same options as recv]
//!     Responder sessions forever on the Mercury TNC (Rust TNC adapter).
//! ```

use oceanmail_station::ocp::{
    session::{
        self, CallerConfig, CallerReport, Inbox, LinkSignals, OutItem, ResponderConfig,
        ResponderReport, SessionEnd,
    },
    store::ItemStore,
    tnc, wire,
};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// S0 lab only: `OCEANMAIL_OCP_LAB_WRITE_DELAY_MS` holds each burst this
/// session writes for that long before it reaches the TNC, to imitate the
/// Python prototype's process-and-pump path when measuring how write timing
/// changes Mercury's exchanges. Unset or 0 = no delay. Not read by the
/// Station daemon.
fn lab_write_delay() -> Duration {
    std::env::var("OCEANMAIL_OCP_LAB_WRITE_DELAY_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::ZERO)
}

/// Run one session over `data` (the TNC data socket) with `lab_write_delay`
/// applied to what the session writes, and hand the socket back.
async fn with_lab_delay<T, F, Fut>(data: tokio::net::TcpStream, f: F) -> (T, tokio::net::TcpStream)
where
    F: FnOnce(tokio::net::tcp::OwnedReadHalf, tokio::io::DuplexStream) -> Fut,
    Fut: std::future::Future<Output = (T, tokio::net::tcp::OwnedReadHalf, tokio::io::DuplexStream)>,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let delay = lab_write_delay();
    let (r, mut w) = data.into_split();
    let (ours, mut theirs) = tokio::io::duplex(1 << 16);
    let fwd = tokio::spawn(async move {
        let mut buf = vec![0u8; 1 << 16];
        loop {
            match theirs.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    tokio::time::sleep(delay).await;
                    if w.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        w
    });
    let (out, r, ours) = f(r, ours).await;
    drop(ours);
    let w = fwd.await.expect("forwarder task");
    (out, r.reunite(w).expect("same socket"))
}

fn usage() -> ExitCode {
    eprintln!("usage: oceanmail-ocp send|recv|listen [options]; see the source header");
    ExitCode::from(64)
}

struct Args(HashMap<String, String>, Vec<String>);

impl Args {
    fn parse(argv: &[String]) -> Result<Self, String> {
        let mut kv = HashMap::new();
        let mut flags = Vec::new();
        let mut i = 0;
        while i < argv.len() {
            let a = &argv[i];
            let Some(name) = a.strip_prefix("--") else {
                return Err(format!("unexpected argument {a:?}"));
            };
            if name == "stdio" {
                flags.push(name.to_string());
                i += 1;
                continue;
            }
            let v = argv
                .get(i + 1)
                .ok_or_else(|| format!("--{name} needs a value"))?;
            kv.insert(name.to_string(), v.clone());
            i += 2;
        }
        Ok(Args(kv, flags))
    }
    fn get(&self, k: &str) -> Option<&str> {
        self.0.get(k).map(String::as_str)
    }
    fn req(&self, k: &str) -> Result<&str, String> {
        self.get(k).ok_or_else(|| format!("--{k} is required"))
    }
    fn num<T: std::str::FromStr>(&self, k: &str, default: T) -> Result<T, String> {
        match self.get(k) {
            None => Ok(default),
            Some(v) => v.parse().map_err(|_| format!("--{k}: bad value {v:?}")),
        }
    }
    fn flag(&self, k: &str) -> bool {
        self.1.iter().any(|f| f == k)
    }
    fn band(&self) -> Result<u8, String> {
        let b: u8 = self.num("band", 1)?;
        if b > 3 {
            return Err("--band must be 0-3".into());
        }
        Ok(b)
    }
    fn versions(&self) -> Result<Vec<wire::Version>, String> {
        let max = match self.get("max-version").unwrap_or("0.2") {
            "0.1" => wire::V0_1,
            "0.2" => wire::V0_2,
            v => return Err(format!("--max-version: expected 0.1 or 0.2, got {v:?}")),
        };
        Ok(wire::SUPPORTED_VERSIONS
            .iter()
            .copied()
            .filter(|v| *v <= max)
            .collect())
    }
    fn progress(&self) -> Result<Duration, String> {
        Ok(Duration::from_secs(self.num("progress-s", 300u64)?))
    }
    fn sealing(&self) -> Result<bool, String> {
        match self.get("sealing").unwrap_or("0") {
            "0" => Ok(false),
            "1" => Ok(true),
            v => Err(format!("--sealing: expected 0 or 1, got {v:?}")),
        }
    }
}

fn now() -> f64 {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (d.as_millis() as f64) / 1000.0
}

fn log(role: &str, msg: &str) {
    let t = time::OffsetDateTime::now_utc();
    eprintln!(
        "[ocp-rs {role} {:02}:{:02}:{:02}] {msg}",
        t.hour(),
        t.minute(),
        t.second()
    );
}

fn timeline(t: &[(&'static str, u64)]) -> String {
    t.iter()
        .map(|(p, ms)| format!("{p}@{:.1}s", *ms as f64 / 1000.0))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Append one JSON line and fsync, as the prototype's `jlog`.
fn jlog(path: &Path, mut rec: serde_json::Value) {
    rec["ts"] = serde_json::json!(now());
    let line = format!("{rec}\n");
    let res = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| {
            f.write_all(line.as_bytes())?;
            f.sync_all()
        });
    if let Err(e) = res {
        log("log", &format!("cannot write {}: {e}", path.display()));
    }
}

fn hex(fp: &[u8]) -> String {
    fp.iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let Some(mode) = argv.first() else {
        return usage();
    };
    let args = match Args::parse(&argv[1..]) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("oceanmail-ocp: {e}");
            return usage();
        }
    };
    let res = match mode.as_str() {
        "send" => do_send(&args).await,
        "recv" => do_recv(&args).await,
        "listen" => do_listen(&args).await,
        _ => return usage(),
    };
    match res {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("oceanmail-ocp: {e}");
            ExitCode::from(64)
        }
    }
}

// --- send ------------------------------------------------------------------------------

fn send_exit(rep: &CallerReport) -> u8 {
    match &rep.end {
        SessionEnd::Complete => {
            if rep.all_stored() {
                0
            } else {
                1
            }
        }
        SessionEnd::LinkClosed { phase: "hello" } if rep.peer_station.is_none() => 3,
        SessionEnd::PeerError { .. } => 5,
        SessionEnd::SentError { code, .. } if *code != 4 => 5,
        _ => 2,
    }
}

async fn do_send(a: &Args) -> Result<u8, String> {
    let mycall = a.req("mycall")?.to_string();
    // --from-store: a relay offers verified items in the selected band
    // (spec §5). Items stay in the store: handing on is never deletion
    // (ADR-005 rejects delete-on-handoff).
    let from_store = a.get("from-store").map(PathBuf::from);
    let queue = match &from_store {
        Some(d) => d.clone(),
        None => PathBuf::from(a.req("queue")?),
    };
    let sent = PathBuf::from(a.get("sent").unwrap_or(""));
    if from_store.is_none() && sent.as_os_str().is_empty() {
        return Err("--sent is required with --queue".into());
    }
    let state = PathBuf::from(a.req("state")?);
    let band = a.band()?;
    let mut cfg = CallerConfig::new(mycall.clone(), band, a.sealing()?);
    cfg.guard = Duration::from_secs(a.num("guard-s", 900u64)?);
    cfg.versions = a.versions()?;
    cfg.progress_every = a.progress()?;
    let inbox_store = match a.get("inbox") {
        Some(d) => Some(ItemStore::open(d).map_err(|e| format!("{d}: {e}"))?),
        None => None,
    };
    let inbox = inbox_store.as_ref().map(Inbox::all);
    fs::create_dir_all(&state).map_err(|e| e.to_string())?;
    let clog = state.join("custody-received.jsonl");

    let mut names: Vec<String> = Vec::new();
    let mut items = Vec::new();
    if let Some(dir) = &from_store {
        let store = ItemStore::open(dir).map_err(|e| e.to_string())?;
        let (ok, bad) = store.complete_items().map_err(|e| e.to_string())?;
        for p in bad {
            log(
                "send",
                &format!(
                    "skipping {}: invalid fingerprint or missing/invalid item metadata",
                    p.display()
                ),
            );
        }
        for item in ok.into_iter().filter(|item| item.band == band) {
            names.push(hex(&item.fp));
            items.push(OutItem {
                data: item.data,
                band: item.band,
                sealed: item.sealed,
            });
        }
    } else {
        (names, items) = read_queue(&queue, band)?;
    }
    if items.is_empty() && inbox.is_none() {
        return Ok(0);
    }
    session::check_items(&cfg, &items).map_err(|e| e.to_string())?;

    let rep = if a.flag("stdio") {
        session::call_exchange(
            &cfg,
            &items,
            inbox,
            LinkSignals::default(),
            tokio::io::stdin(),
            tokio::io::stdout(),
        )
        .await
        .map_err(|e| e.to_string())?
    } else {
        let port: u16 = a.num("tnc-port", 0)?;
        if port == 0 {
            return Err("--tnc-port or --stdio is required".into());
        }
        let mut o = tnc::CallOptions::new(port, mycall.clone(), a.req("peer")?);
        o.connect_attempts = a.num("connect-attempts", 3u32)?;
        let Some(s) = tnc::call(&o).await.map_err(|e| format!("TNC: {e}"))? else {
            log("send", "no session (connect failed)");
            return Ok(3);
        };
        let signals = s.ctl.signals();
        // The data stream stays open until the TNC has disconnected, as in
        // the Python adapter; only then is it dropped.
        let tnc::CallSession { mut ctl, mut data } = s;
        let rep = if lab_write_delay().is_zero() {
            let (r, w) = data.split();
            session::call_exchange(&cfg, &items, inbox, signals, r, w).await
        } else {
            let (rep, d) = with_lab_delay(data, |mut r, mut w| async {
                let rep =
                    session::call_exchange(&cfg, &items, inbox, signals, &mut r, &mut w).await;
                (rep, r, w)
            })
            .await;
            data = d;
            rep
        }
        .map_err(|e| e.to_string())?;
        ctl.drain_and_disconnect(o.drain_timeout).await;
        drop((ctl, data));
        rep
    };

    for (i, st) in rep.custody.iter().enumerate() {
        if let Some(st) = st {
            jlog(
                &clog,
                serde_json::json!({
                    "name": names[i],
                    "fp": hex(&items[i].entry().fp),
                    "status": *st as u8,
                    "impl": "rust",
                }),
            );
        }
    }
    for (i, st) in rep.custody.iter().enumerate() {
        if from_store.is_none() && *st == Some(session_stored()) {
            fs::create_dir_all(&sent).map_err(|e| e.to_string())?;
            let src = queue.join(&names[i]);
            if src.exists() {
                fs::rename(&src, sent.join(&names[i])).map_err(|e| e.to_string())?;
            }
        }
    }
    if !rep.custody_given.is_empty() {
        let glog = state.join("custody-given.jsonl");
        for e in &rep.custody_given {
            jlog(
                &glog,
                serde_json::json!({
                    "peer": rep.peer_station, "fp": e.fp, "status": e.status as u8,
                    "repeat": e.repeat, "impl": "rust", "direction": "pulled",
                }),
            );
        }
    }
    let code = send_exit(&rep);
    log(
        "send",
        &format!(
            "{}: version {:?} custody {}/{} item_bytes={} progress_rx={} | peer_offer={} \
             want={} declined={} pulled_custody={} progress_tx={} rc={code} timeline: {}",
            rep.end,
            rep.version,
            rep.custody
                .iter()
                .filter(|c| **c == Some(session_stored()))
                .count(),
            items.len(),
            rep.item_bytes_sent,
            rep.progress_received,
            rep.peer_offered,
            rep.wanted_from_peer,
            rep.declined,
            rep.custody_given
                .iter()
                .filter(|e| e.status == session_stored())
                .count(),
            rep.progress_sent,
            timeline(&rep.timeline)
        ),
    );
    Ok(code)
}

/// Every visible file in `dir`, sorted, as unsealed items in `band`. The
/// prototype's queue carries no per-item band or sealed flag, as ocp.py.
fn read_queue(dir: &Path, band: u8) -> Result<(Vec<String>, Vec<OutItem>), String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    let mut items = Vec::with_capacity(names.len());
    for n in &names {
        let data = fs::read(dir.join(n)).map_err(|e| e.to_string())?;
        items.push(OutItem {
            data,
            band,
            sealed: false,
        });
    }
    Ok((names, items))
}

fn session_stored() -> oceanmail_station::ocp::wire::CustodyStatus {
    oceanmail_station::ocp::wire::CustodyStatus::Stored
}

// --- recv / listen ------------------------------------------------------------------------

fn responder_config(a: &Args) -> Result<ResponderConfig, String> {
    let band = a.band()?;
    let mut cfg = ResponderConfig::new(a.req("station")?, band, a.sealing()?);
    if let Some(list) = a.get("accept-bands") {
        let mut acc = [false; 4];
        for p in list.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let b: usize = p
                .parse()
                .ok()
                .filter(|b| *b <= 3)
                .ok_or_else(|| format!("--accept-bands: bad band {p:?}"))?;
            acc[b] = true;
        }
        cfg.accepted_bands = acc;
    }
    cfg.idle_guard = Duration::from_secs(a.num("guard-s", 900u64)?);
    if a.get("max-item-bytes").is_some() {
        cfg.max_item_bytes = Some(a.num("max-item-bytes", 0u64)?).filter(|n| *n > 0);
    }
    cfg.versions = a.versions()?;
    cfg.progress_every = a.progress()?;
    Ok(cfg)
}

/// 0.2 return direction for a responder: `--outbox DIR --outbox-sent DIR2`.
struct Outbox {
    dir: PathBuf,
    sent: PathBuf,
}

impl Outbox {
    fn from_args(a: &Args) -> Result<Option<Self>, String> {
        match (a.get("outbox"), a.get("outbox-sent")) {
            (None, None) => Ok(None),
            (Some(d), Some(s)) => Ok(Some(Outbox {
                dir: d.into(),
                sent: s.into(),
            })),
            _ => Err("--outbox and --outbox-sent go together".into()),
        }
    }

    /// Run one responder session, offering the outbox back at 0.2.
    async fn respond<R, W>(
        this: Option<&Self>,
        cfg: &ResponderConfig,
        store: &ItemStore,
        signals: LinkSignals,
        r: R,
        w: W,
    ) -> ResponderReport
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let (names, items) = match this.map(|o| read_queue(&o.dir, cfg.band)) {
            Some(Ok(q)) => q,
            Some(Err(e)) => {
                log("recv", &format!("outbox: {e}"));
                (Vec::new(), Vec::new())
            }
            None => (Vec::new(), Vec::new()),
        };
        let rep = session::respond_exchange(cfg, Inbox::all(store), &items, signals, r, w).await;
        if let Some(o) = this {
            for (i, st) in rep.outbound_custody.iter().enumerate() {
                if *st == Some(session_stored()) {
                    let _ = fs::create_dir_all(&o.sent);
                    if let Err(e) = fs::rename(o.dir.join(&names[i]), o.sent.join(&names[i])) {
                        log("recv", &format!("outbox {}: {e}", names[i]));
                    }
                }
            }
        }
        rep
    }
}

fn record_given(store_dir: &Path, rep: &ResponderReport) {
    let clog = store_dir.join("..").join("custody-given.jsonl");
    if let Err(e) = oceanmail_station::ocp::append_custody_given(&clog, rep) {
        log("recv", &format!("cannot write {}: {e}", clog.display()));
    }
    log(
        "recv",
        &format!(
            "peer {:?} version {:?} offer={} want={} declined={} custody={} progress_tx={} | \
             back_offer={} back_custody={} back_bytes={} progress_rx={} end: {} timeline: {}",
            rep.peer_station,
            rep.version,
            rep.offered,
            rep.wanted,
            rep.declined,
            rep.custody_given.len(),
            rep.progress_sent,
            rep.outbound_offered.len(),
            rep.outbound_custody
                .iter()
                .filter(|c| **c == Some(session_stored()))
                .count(),
            rep.item_bytes_sent,
            rep.progress_received,
            rep.end,
            timeline(&rep.timeline)
        ),
    );
}

fn recv_exit(rep: &ResponderReport) -> u8 {
    match &rep.end {
        SessionEnd::Complete => 0,
        SessionEnd::LinkClosed { .. } | SessionEnd::GuardTimeout { .. } => 2,
        SessionEnd::SentError { code: 4, .. } => 4,
        SessionEnd::SentError { .. } | SessionEnd::PeerError { .. } => 5,
        SessionEnd::Io { .. } => 4,
    }
}

async fn do_recv(a: &Args) -> Result<u8, String> {
    let cfg = responder_config(a)?;
    let dir = PathBuf::from(a.req("store")?);
    let store = ItemStore::open(&dir).map_err(|e| e.to_string())?;
    let outbox = Outbox::from_args(a)?;
    let rep = Outbox::respond(
        outbox.as_ref(),
        &cfg,
        &store,
        LinkSignals::default(),
        tokio::io::stdin(),
        tokio::io::stdout(),
    )
    .await;
    record_given(&dir, &rep);
    Ok(recv_exit(&rep))
}

async fn do_listen(a: &Args) -> Result<u8, String> {
    let cfg = responder_config(a)?;
    let dir = PathBuf::from(a.req("store")?);
    let store = ItemStore::open(&dir).map_err(|e| e.to_string())?;
    let port: u16 = a.num("tnc-port", 0)?;
    if port == 0 {
        return Err("--tnc-port is required".into());
    }
    let outbox = Outbox::from_args(a)?;
    let station = cfg.station.clone();
    tnc::listen(port, &station, |data, signals| {
        let (cfg, store, dir, outbox) = (&cfg, &store, &dir, outbox.as_ref());
        async move {
            let mut data = data;
            let rep = if lab_write_delay().is_zero() {
                let (r, w) = data.split();
                Outbox::respond(outbox, cfg, store, signals, r, w).await
            } else {
                let (rep, d) = with_lab_delay(data, |mut r, mut w| async {
                    let rep = Outbox::respond(outbox, cfg, store, signals, &mut r, &mut w).await;
                    (rep, r, w)
                })
                .await;
                data = d;
                rep
            };
            record_given(dir, &rep);
            data
        }
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(0)
}
