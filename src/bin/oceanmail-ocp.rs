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
//! Common options: [--max-version 0.1|0.2|0.3] (default 0.3: speak up to it;
//!                 0.3 is listed only with --lab-keys, --peer-auth not off,
//!                 and for `send` a --peer whose key is in DIR)
//!                 [--progress-s 300] (0.2: PROGRESS interval while receiving)
//!                 [--peer-auth off|prefer|require] (ADR-026 §4, default prefer;
//!                 also for `station`, which outside lab mode
//!                 (OCEANMAIL_LAB_MODE=1) starts only with require)
//!                 [--lab-keys DIR] (send/recv/listen only: lab link keys,
//!                 made in DIR on first use; refused by `station`)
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
//!
//! Station mail path (packaged `oceanmail-ocp.service`, Postfix `ocp` transport):
//!
//! ```text
//! oceanmail-ocp enqueue [--queue-id ID] SPOOL PEER SENDER RECIPIENT...
//!     Postfix pipe: wrap the message on stdin as an OCP mail item and queue
//!     it atomically in SPOOL/out/PEER. Exit 75 (tempfail) on any I/O error.
//!     --queue-id is Postfix's ${queue_id} (station #113): 1-32 ASCII
//!     letters and digits. It is kept next to the item (`.NAME.qid`) and
//!     copied into the item's `custody-received.jsonl` records, so the
//!     status API can join the Postfix observation to the OCP item. It is
//!     never sent over the air. A missing or malformed value queues the mail
//!     without it (logged), so the evidence join stays empty, never guessed.
//!     With OCP_ENQUEUE_MAX_ITEM_BYTES=N in /etc/default/oceanmail-ocp, an
//!     item larger than N bytes (as queued, after compression: the unit of
//!     --max-item-bytes) is Internet-only (station #640): it exits 69
//!     (unavailable) with status 5.3.4, so Postfix bounces it here instead
//!     of the peer refusing it over the air (station #135), and the reason
//!     goes to SPOOL/state/item-size.jsonl. An item over
//!     OCP_ENQUEUE_WARN_ITEM_BYTES=N is queued with a warning in the same
//!     file. Unset or empty: the named defaults, 256 KiB and 64 KiB; 0: no
//!     limit. A bad value (a trailing `# comment` included) or an
//!     unreadable file exits 75, so Postfix defers the mail. The size check
//!     comes before the SPOOL/out/PEER check: an oversize item bounces even
//!     for an unknown peer, which itself defers (75).
//!
//! oceanmail-ocp station --spool SPOOL --mycall NAME --tnc-port P
//!                       [--poll-s 30] [--pull-s 3600] [--band 1] [--progress-s 300]
//!                       [--connect-attempts 3] [--sendmail /usr/sbin/sendmail]
//!                       [--max-item-bytes N] [--stop-grace-s 30] [--stale-tmp-s 3600]
//!                       [--max-peer-items 500] [--max-peer-bytes 67108864]
//!                       [--max-total-items 2000] [--max-total-bytes 268435456]
//!                       [--min-free-bytes 268435456] [--max-relay-bytes 134217728]
//!                       [--station-conf /etc/oceanmail/station.conf]
//!                       [--local-domains D[,D...]] [--accept-rcpt-domains D[,D...]|*]
//!                       [--peer-senders PEER=D[+D...]|*[,PEER=...]]
//!                       [--approval-db PATH] [--state-db PATH]
//!                       [--relay-retry-s 43200] [--relay-unconfirmed-s 259200]
//!                       [--omail-lab-keys DIR [--omail-wharf NAME]]
//!     The Station's one TNC client. Answers calls from known peers
//!     (a directory SPOOL/out/PEER exists) and calls a peer when it has
//!     queued mail or a pull is due. Every session is OCP 0.2 two-way:
//!     queued items go out, the peer's offered items are pulled into
//!     SPOOL/in, and each new item is handed to Postfix with sendmail.
//!     With --max-item-bytes N, an inbound item larger than N bytes is
//!     refused (CUSTODY 2) and never stored, whether a peer sends it on
//!     its call or offers it back on ours. Unset or 0: no limit.
//!     Inbound spool limits (station #187; 0 turns each off): items held
//!     inbound (in SPOOL/in, not yet handed to Postfix; partial items at
//!     their offered size) per offering peer and in total, by count and
//!     bytes, and a free-disk floor for SPOOL/in. An offered item that
//!     would go over any of them is refused (CUSTODY 2), not wanted, and
//!     recorded with its reason in SPOOL/state/inbound-refused.jsonl.
//!     Nothing already held is deleted to make room.
//!     Delivery policy (fail-closed by default): an item is handed to
//!     Postfix only for recipients in this Station's own mail domain
//!     (`mail_domain=` in --station-conf, or --local-domains) or in
//!     --accept-rcpt-domains (`*`: every recipient), and only when its
//!     envelope sender is one the sending peer may send for (default: any
//!     address outside the Station's own domains; --peer-senders sets the
//!     domains per peer, `*` as peer is the fallback). Other items are set
//!     aside and recorded; see docs/OCP_RUST.md.
//!     An inbound OMail object never goes to Postfix (station #658, lab).
//!     With --omail-lab-keys DIR, in lab mode only, it is verified, opened
//!     and unpacked, and its message is held in SPOOL/objects for local
//!     recipients; --omail-wharf NAME is the key that may send for anyone.
//!     When a check fails the object is set aside. Without the option an
//!     offered object is refused (CUSTODY 2), so the sender keeps it.
//!     With --approval-db PATH (the Station state database), only items
//!     the approval store has approved are wanted; waiting, declined and
//!     unknown items get no WANT and stay on offer (ADR-016, station #345).
//!     Without it (the default) every admitted item is wanted.
//!     With --state-db PATH (the Station state database), each call this
//!     Station places, to send or to pull, is first asked of the durable
//!     route backoff (station #625): a peer whose dial failed, or whose
//!     session ended with nothing stored, is not called again until its
//!     backoff ends (OCEANMAIL_ROUTE_BACKOFF_BASE_SECS doubling to
//!     OCEANMAIL_ROUTE_BACKOFF_CAP_SECS), and a restart keeps it. If the
//!     stored state can't be read back, no calls are placed and inbound
//!     calls are still answered. Without it every due call is placed.
//!     It also saves each session it runs, placed or answered, with the
//!     airtime charged and the item bytes moved per local account, in
//!     ocp_session_usage and ocp_session_account_bytes (station #788).
//!     At start it logs one `effective config:` line with the version,
//!     --mycall, --spool, TNC port, peers (directories under SPOOL/out),
//!     band, poll and pull intervals, --max-item-bytes, --peer-auth, lab
//!     mode, --connect-attempts, and --state-db and --approval-db (their
//!     paths, or off): settings only, no key material (station #132, #680).
//!     On SIGTERM or SIGINT it starts no new call, gives a running session
//!     up to --stop-grace-s seconds to finish, then ends it as a link loss
//!     (custody already settled is recorded; the peer resumes partial items
//!     on the next session), disconnects, logs why and exits 0. A
//!     stop also starts no new hand-off to Postfix; one already running
//!     gets the same grace and is then abandoned and recorded as in
//!     doubt (station #289).
//!     At start it deletes `enqueue` temp files (`.NAME.tmp`) in each
//!     SPOOL/out/PEER older than --stale-tmp-s seconds (default 3600) and
//!     logs a count per peer: a crash between the write and the rename
//!     leaves one behind (station #131). A younger one is left alone, as
//!     `enqueue` may still be writing it. Below 60 is refused (#795).
//!     Relay retention (station #117): at start and every 10 minutes while
//!     idle or reconnecting to the TNC (#708), a relay copy (in
//!     SPOOL/sent/PEER after custody went onward, or still queued in
//!     SPOOL/out/PEER) older than --relay-unconfirmed-s
//!     (default 3 days) is deleted and logged in
//!     SPOOL/state/relay-retention.jsonl. Only the onward copy of a relay
//!     hand-off this Station recorded (same Message-ID, sender and
//!     recipients, no local recipient) is ever deleted; see
//!     docs/OCP_RUST.md.
//!
//! oceanmail-ocp state-check --state-db PATH
//!     Station #644: whether the link's scheduler state in the Station
//!     state database reads back, without changing it (opened read-only).
//!     One line on stdout, then (station #733) one on the airtime ledger:
//!     `airtime: today placed Ns, answered Ns`, `airtime: none yet`,
//!     `airtime: today unknown (REASON)` (the link starts, but today's row
//!     doesn't read back) or `airtime: refused (REASON)`. Exit 0 both read (or nothing stored
//!     yet); 1 the scheduler state can't be read back, so `station
//!     --state-db` places no calls of its own, or the ledger is refused, so
//!     the link does not start; 2 the database can't be opened.
//!     oceanmail-station-doctor runs it when OCP_OPTS names --state-db.
//!
//! oceanmail-ocp mercury-check [MERCURY]   (default /usr/bin/mercury)
//!     Station #205: compare the Mercury binary with the Station's pin
//!     (packaging/mercury-pin.txt: version, git hash and the `mercury -l`
//!     mode table). Exit 0 and one line naming the build when it matches;
//!     exit 1 naming every difference when it does not. The packaged
//!     oceanmail-ocp.service runs it before the link starts.
//! ```
//!
//! An OCP mail item is `OCEANMAIL-MAIL 1\n`, `from <sender>\n`, one
//! `rcpt <address>\n` per recipient, an empty line, then the RFC 5322
//! message. `OCEANMAIL-MAIL 2` (station #111, ADR-014) has the same header
//! and an xz stream of the message in its place; `enqueue` writes it unless
//! it is not smaller than version 1. Custody is not delivery: handing an
//! item to Postfix is logged as `handed_to_postfix` only.

use oceanmail_station::account_grants::{departed_among, recipient_account};
use oceanmail_station::band2_fairness::{AirtimeCost, SelectionPolicy};
use oceanmail_station::capacity_tier::{CapacityTier, ThroughputSample, TierWeights};
use oceanmail_station::delivery_approval::{select::ApprovalSelect, store as approval_store};
use oceanmail_station::lease::LeasePolicy;
use oceanmail_station::object_store::{self, ObjectStore, Outcome};
use oceanmail_station::ocp::keydir::{LabMode, OmailLabKeys};
use oceanmail_station::ocp::{
    live::SessionWatch,
    relay_retention::{
        Action as RetentionAction, Event as RetentionEvent, LogEntry, Origin, RelayRetention,
        RetentionPolicy, Timestamp, WharfConfirmations,
    },
    session::{
        self, CallerConfig, CallerReport, Inbox, LinkSignals, OutItem, ResponderConfig,
        ResponderReport, SessionEnd, TxTime,
    },
    store::ItemStore,
    tnc,
    wire::{self, Fingerprint},
};
use oceanmail_station::ocp_airtime::{
    check_ledger, utc_day, Airtime, AirtimeLedger, CallLease, LedgerCheck, DIAL_ATTEMPT_LIMIT,
    KEEP_DAYS,
};
use oceanmail_station::ocp_live_session::{self, LiveDisplay};
use oceanmail_station::ocp_scheduler::{
    band2_item, check_store, tier_admits, CallGate, CallOutcome, OcpScheduler, SenderClass,
    StoreCheck, TierCost,
};
use oceanmail_station::ocp_session_usage::{
    Direction, Moved, Preempted, SessionUsage, SessionUsageLog, Side as UsageSide,
};
use oceanmail_station::ocp_throughput::{
    sample_of_call, MeasuredRates, Rate, RouteTier, TierRules,
};
use oceanmail_station::relay_lock::{self, Lock, RelayStore, Staffing};
use oceanmail_station::station_policy::{StationPolicy, TierUse};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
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
    eprintln!(
        "usage: oceanmail-ocp send|recv|listen|station|enqueue|mercury-check|state-check [options]; see the source header"
    );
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
    /// `--max-item-bytes N`: store size limit; unset or 0 means no limit.
    fn max_item_bytes(&self) -> Result<Option<u64>, String> {
        Ok(Some(self.num("max-item-bytes", 0u64)?).filter(|n| *n > 0))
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
        // Station #381: 0.3 by default. The session lists 0.3 only when it
        // can authenticate (link keys, `peer_auth` not off, and for a caller
        // the peer's key), so without keys this is the 0.2 of before.
        let max = match self.get("max-version").unwrap_or("0.3") {
            "0.1" => wire::V0_1,
            "0.2" => wire::V0_2,
            "0.3" => wire::V0_3,
            v => {
                return Err(format!(
                    "--max-version: expected 0.1, 0.2 or 0.3, got {v:?}"
                ))
            }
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
    /// `--peer-auth off|prefer|require` (ADR-026 §4); default `prefer`.
    fn peer_auth(&self) -> Result<session::PeerAuth, String> {
        self.get("peer-auth")
            .map_or(Ok(session::PeerAuth::default()), str::parse)
            .map_err(|e| format!("--peer-auth: {e}"))
    }
    /// `--lab-keys DIR`: lab link keys for `station`. `send`, `recv` and
    /// `listen` are lab mode and make throwaway keys in DIR on first use;
    /// the `station` mail path passes `NotLab` and is refused.
    fn lab_keys(
        &self,
        station: &str,
        mode: oceanmail_station::ocp::keydir::LabMode,
    ) -> Result<Option<std::sync::Arc<oceanmail_station::ocp::keydir::LabKeys>>, String> {
        let Some(dir) = self.get("lab-keys") else {
            return Ok(None);
        };
        let now = oceanmail_station::ocp::unix_now();
        oceanmail_station::ocp::keydir::LabKeys::open(Path::new(dir), station, mode, now)
            .map(Some)
            .map_err(|e| format!("--lab-keys: {e}"))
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

/// Append one JSON line and fsync, as the prototype's `jlog`. A failure is
/// logged; callers that must not lose the record use `try_jlog`.
fn jlog(path: &Path, rec: serde_json::Value) {
    let _ = try_jlog(path, rec);
}

/// As `jlog`, and tell the caller whether the record was written. An
/// earlier append that failed part-way (full disk) can leave a line without
/// its end; the record then starts on a new line, so only the torn line is
/// unreadable. An error does not prove that nothing was written: a caller
/// that retries can write the record twice.
fn try_jlog(path: &Path, mut rec: serde_json::Value) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    rec["ts"] = serde_json::json!(now());
    let line = format!("{rec}\n");
    let res = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .and_then(|mut f| {
            let mut last = *b"\n";
            if f.seek(SeekFrom::End(0))? > 0 {
                f.seek(SeekFrom::End(-1))?;
                f.read_exact(&mut last)?;
            }
            if last != *b"\n" {
                f.write_all(b"\n")?;
            }
            f.write_all(line.as_bytes())?;
            f.sync_all()
        });
    if let Err(e) = &res {
        log("log", &format!("cannot write {}: {e}", path.display()));
    }
    res
}

/// The fingerprint a custody record names in hex, or `None` if it is not one.
fn unhex_fp(s: &str) -> Option<wire::Fingerprint> {
    let mut fp = wire::Fingerprint::default();
    if s.len() != fp.len() * 2 || !s.is_ascii() {
        return None;
    }
    for (b, pair) in fp.iter_mut().zip(s.as_bytes().chunks(2)) {
        *b = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(fp)
}

/// Write an empty marker file and make it durable: the file, then the
/// directory that holds its name (station #218 item 2).
fn write_synced(path: &Path, dir: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = fs::File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    fs::File::open(dir)?.sync_all()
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
    if mode == "mercury-check" {
        let mercury = argv.get(1).map_or("/usr/bin/mercury", String::as_str);
        if argv.len() > 2 {
            return usage();
        }
        return match oceanmail_station::mercury_pin::check(std::path::Path::new(mercury)) {
            Ok(line) => {
                println!("{line}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("oceanmail-ocp mercury-check: {e}");
                ExitCode::from(1)
            }
        };
    }
    if mode == "enqueue" {
        // Positional: Postfix expands ${recipient} to one argument each.
        return ExitCode::from(do_enqueue(&argv[1..]));
    }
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
        "station" => do_station(&args).await,
        "state-check" => do_state_check(&args),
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
        // Station #667: the Station's scheduler took the link back. Not
        // broken: partial items are kept and the next call resumes them.
        SessionEnd::Preempted { .. } => 6,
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
    cfg.peer_auth = a.peer_auth()?;
    cfg.link_keys = a.lab_keys(&mycall, LabMode::Lab)?;
    // The Station we call, whose link key the 0.3 handshake needs. With
    // --stdio it is optional: without it the call lists at most 0.2.
    cfg.peer = a.get("peer").map(str::to_string);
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
                    "peer_auth": rep.peer_auth,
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
                    "peer": rep.peer_station, "fp": e.fp, "size": e.size,
                    "status": e.status as u8, "repeat": e.repeat, "impl": "rust",
                    "direction": "pulled",
                    "peer_auth": rep.peer_auth,
                }),
            );
        }
    }
    let code = send_exit(&rep);
    if let Some(note) = auth_note(
        cfg.link_keys.is_some(),
        cfg.peer_auth,
        Side::Caller,
        rep.version,
        &rep.end,
    ) {
        log("send", &note);
    }
    log(
        "send",
        &format!(
            "{}: version {:?} custody {}/{} item_bytes={} progress_rx={} | peer_offer={} \
             want={} declined={} pulled_custody={} progress_tx={} rc={code} tx_ms={} \
             ptt_keydowns={} timeline: {}",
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
            lab_tx_ms(rep.tx_ms),
            rep.ptt_keydowns,
            timeline(&rep.timeline)
        ),
    );
    Ok(code)
}

/// Every visible file in `dir`, sorted, as unsealed items in `band`. The
/// prototype's queue carries no per-item band or sealed flag, as ocp.py.
/// Items offered per session (about 35 bytes of OFFER each).
const MAX_BATCH: usize = 1000;
/// Payload bytes held in memory per session; the first item always goes,
/// so one oversized message still moves (alone) instead of blocking.
const MAX_BATCH_BYTES: u64 = 64 * 1024 * 1024;

fn read_queue(dir: &Path, band: u8) -> Result<(Vec<String>, Vec<OutItem>), String> {
    load_items(dir, queue_names(dir)?, band)
}

/// The visible files in queue `dir`, oldest first (the names start with
/// the time they were queued), at most [`MAX_BATCH`]: one session offers at
/// most that many, so the OFFER stays far below the 1 MiB frame limit; the
/// rest go next call.
fn queue_names(dir: &Path) -> Result<Vec<String>, String> {
    let mut names = all_queue_names(dir)?;
    names.truncate(MAX_BATCH);
    Ok(names)
}

/// Every visible file in queue `dir`, oldest first. The relay lock
/// (station #868) and the tier rule (station #817) filter before the
/// [`MAX_BATCH`] limit, so held mail at the front of a queue never hides
/// the items behind it.
fn all_queue_names(dir: &Path) -> Result<Vec<String>, String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    Ok(names)
}

/// The relay lock as one Station applies it (station #868, ADR-031): the
/// lock from `OCEANMAIL_RELAY_LOCK`, and the Station database that holds
/// the staffing setting and the taps (`--state-db`).
#[derive(Clone, Debug)]
struct RelayGate {
    lock: Lock,
    db: Option<PathBuf>,
}

impl Default for RelayGate {
    /// Off: every queued item goes (tests and lab tools).
    fn default() -> Self {
        RelayGate {
            lock: Lock::Off,
            db: None,
        }
    }
}

/// The relay lock from `OCEANMAIL_RELAY_LOCK` (station #868): `on` or
/// `off`. Unset or empty, it is on, and off in lab mode (ADR-031: lab mode
/// and the simulator run with the lock off).
fn relay_lock_setting(value: Option<std::ffi::OsString>, lab: bool) -> Result<Lock, String> {
    match value.as_ref().map(|v| v.to_str()) {
        None | Some(Some("")) => Ok(if lab { Lock::Off } else { Lock::On }),
        Some(Some(v)) => {
            Lock::parse(v).ok_or_else(|| format!("OCEANMAIL_RELAY_LOCK: {v:?}: expected on or off"))
        }
        Some(None) => Err("OCEANMAIL_RELAY_LOCK: not UTF-8: expected on or off".into()),
    }
}

/// The relay lock for one look at a queue (station #868, ADR-031), when
/// it can hold anything: `None` when the lock is off or someone is aboard
/// (every item goes). Fail-closed: no Station database, one that can't be
/// opened, or a staffing setting that can't be read count as Unattended.
struct RelayCheck {
    lock: Lock,
    staffing: Staffing,
    store: Option<RelayStore>,
}

impl RelayCheck {
    fn open(gate: &RelayGate) -> Option<Self> {
        if gate.lock == Lock::Off {
            return None;
        }
        let store = gate.db.as_deref().and_then(|db| {
            RelayStore::open(db)
                .map_err(|e| log("station", &format!("relay lock: {}: {e}", db.display())))
                .ok()
        });
        let staffing = match store.as_ref().map(RelayStore::staffing) {
            Some(Ok(s)) => s,
            Some(Err(e)) => {
                log("station", &format!("relay lock: staffing: {e}; unattended"));
                Staffing::Unattended
            }
            None => Staffing::Unattended,
        };
        if relay_lock::may_relay(gate.lock, staffing, relay_lock::Path::Radio, false) {
            return None;
        }
        Some(RelayCheck {
            lock: gate.lock,
            staffing,
            store,
        })
    }

    /// Whether the item `name` queued in `dir` for `peer` may go by radio
    /// now: mail from this Station's own accounts always may; carried mail
    /// once it is tapped. An item whose sender can't be read, or whose tap
    /// can't be read, is carried and untapped.
    fn may_go(&self, policy: &DeliveryPolicy, peer: &str, dir: &Path, name: &str) -> bool {
        let own = match queued_envelope(&dir.join(name)) {
            Ok((envelope, _)) => matches!(policy.sender_class(envelope), SenderClass::Local { .. }),
            Err(e) => {
                log("station", &format!("relay lock: {peer}: {e}"));
                false
            }
        };
        if own {
            return true;
        }
        let tapped = match self.store.as_ref().map(|s| s.tapped(peer, name)) {
            Some(Ok(t)) => t,
            Some(Err(e)) => {
                log("station", &format!("relay lock: {peer} {name}: {e}"));
                false
            }
            None => false,
        };
        relay_lock::may_relay(self.lock, self.staffing, relay_lock::Path::Radio, tapped)
    }

    /// [`Self::may_go`], and an item that may not go is recorded as waiting
    /// for a tap (its first time kept). A failed record is logged; the item
    /// is held either way.
    fn may_go_or_hold(
        &mut self,
        policy: &DeliveryPolicy,
        peer: &str,
        dir: &Path,
        name: &str,
        now_unix: i64,
    ) -> bool {
        if self.may_go(policy, peer, dir, name) {
            return true;
        }
        if let Some(s) = self.store.as_mut() {
            if let Err(e) = s.hold(peer, name, now_unix) {
                log("station", &format!("relay lock: {peer} {name}: {e}"));
            }
        }
        false
    }
}

/// Unix seconds now.
fn unix_now_s() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    )
    .unwrap_or(i64::MAX)
}

/// The relay lock's choice among the items queued for `peer` (station
/// #868, ADR-031): of `names` (the whole queue in `dir`, oldest first), at
/// most [`MAX_BATCH`] that may go by radio now ([`RelayCheck::may_go`]).
/// With the lock on and nobody aboard (Unattended), mail this Station
/// carries for another one waits until someone taps it; mail from this
/// Station's own accounts always goes. A held item is recorded as waiting
/// and stays queued: its custody and retries don't change.
fn relay_admit(
    gate: &RelayGate,
    policy: &DeliveryPolicy,
    peer: &str,
    dir: &Path,
    names: Vec<String>,
) -> Vec<String> {
    relay_admit_upto(gate, policy, peer, dir, names, MAX_BATCH)
}

/// [`relay_admit`], keeping at most `limit` names.
fn relay_admit_upto(
    gate: &RelayGate,
    policy: &DeliveryPolicy,
    peer: &str,
    dir: &Path,
    mut names: Vec<String>,
    limit: usize,
) -> Vec<String> {
    let Some(mut check) = RelayCheck::open(gate) else {
        names.truncate(limit);
        return names;
    };
    let now = unix_now_s();
    let mut kept = Vec::new();
    let mut held = 0usize;
    for name in names {
        if kept.len() == limit {
            break;
        }
        if check.may_go_or_hold(policy, peer, dir, &name, now) {
            kept.push(name);
        } else {
            held += 1;
        }
    }
    if held > 0 {
        log(
            "station",
            &format!(
                "relay lock: {peer}: {held} carried item(s) wait for a tap \
                 (lock on, nobody aboard)"
            ),
        );
    }
    kept
}

/// Read the items `names` in queue `dir`, in that order, up to
/// [`MAX_BATCH_BYTES`] in all (the first always goes).
fn load_items(
    dir: &Path,
    mut names: Vec<String>,
    band: u8,
) -> Result<(Vec<String>, Vec<OutItem>), String> {
    let mut total: u64 = 0;
    let mut keep = 0;
    for n in &names {
        let len = fs::metadata(dir.join(n)).map_err(|e| e.to_string())?.len();
        if keep > 0 && total.saturating_add(len) > MAX_BATCH_BYTES {
            break;
        }
        total = total.saturating_add(len);
        keep += 1;
    }
    names.truncate(keep);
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

/// One placed call's Band 2 turn (station #645): the scheduler that charges
/// it, its settings, the scheduler's `now`, the payload budget (the
/// lease's grant after the dial, less the teardown reserve), and the rate
/// the route's items are costed at (station #805).
struct Band2Turn<'a> {
    routes: &'a mut OcpScheduler,
    policy: Band2Policy,
    now: Duration,
    budget: Duration,
    rate: Rate,
    /// The route's capacity tier (station #817), from its fresh samples.
    tier: RouteTier,
}

/// The items one placed call offers `peer`. Without a Band 2 turn (no
/// `--state-db`), the oldest first, as [`read_queue`]. With one, the
/// queue's oldest [`MAX_BATCH`] are the candidates: each is read once for
/// its envelope and scope (D6), and [`OcpScheduler::select_band2`] picks
/// and charges, in the order it would serve them. Items not picked stay
/// queued for the next call. A failed save of the charges offers nothing
/// this call (the session still pulls).
fn select_queue(
    spool: &Spool,
    peer: &str,
    band: u8,
    turn: Option<Band2Turn<'_>>,
) -> Result<(Vec<String>, Vec<OutItem>), String> {
    let dir = spool.out(peer);
    // Station #868: what the relay lock holds is no candidate. With a
    // Band 2 turn the tier gate below filters too, so the relay filter
    // keeps every name and the MAX_BATCH limit applies after both.
    let limit = if turn.is_some() {
        usize::MAX
    } else {
        MAX_BATCH
    };
    let names = relay_admit_upto(
        &spool.relay,
        &spool.policy,
        peer,
        &dir,
        all_queue_names(&dir)?,
        limit,
    );
    let Some(turn) = turn else {
        return load_items(&dir, names, band);
    };
    // What is charged must be what goes: the selection's bytes stay within
    // MAX_BATCH_BYTES, so load_items never drops a charged item (Codex P2
    // on #737). An item whose cost was capped at the budget goes alone.
    let budget = turn.budget.min(batch_bytes_airtime(turn.rate.bps()));
    // Station #817 (ADR-007): the route's tier scales each item's cost,
    // and in survival defers other Stations' mail unless it is small or
    // stranded. An unknown tier is costed as survival, and lets held relay
    // items through to measure the route ([`TierGate`]). The candidates
    // are the oldest MAX_BATCH items the tier lets go.
    let tier_cost = TierCost {
        tier: turn.tier.applied(),
        weights: &turn.policy.tier_weights,
    };
    let mut gate = TierGate::new(turn.tier, &turn.policy.tier_use);
    let now_ms = u64::try_from(now_unix_ms()).unwrap_or(0);
    let mut candidates = Vec::with_capacity(names.len().min(MAX_BATCH));
    let mut deferred = 0usize;
    for (order, name) in names.iter().enumerate() {
        if candidates.len() == MAX_BATCH {
            break;
        }
        let (class, bytes, queued_for) = queued_fact(spool, &dir, name, now_ms)?;
        if !gate.admits(&class, bytes, queued_for) {
            deferred += 1;
            continue;
        }
        candidates.push(band2_item(
            name,
            u32::try_from(order).unwrap_or(u32::MAX),
            &class,
            bytes,
            turn.rate,
            tier_cost,
            budget,
        ));
    }
    let queued = candidates.len() + deferred;
    let selection =
        match turn
            .routes
            .select_band2(&turn.policy.selection, turn.now, candidates, budget)
        {
            Ok(s) => s,
            Err(e) => {
                log(
                    "station",
                    &format!("call {peer}: band 2: {e}; offering nothing this call"),
                );
                return Ok((Vec::new(), Vec::new()));
            }
        };
    log(
        "station",
        &format!(
            "call {peer}: band 2 offers {} of {queued} queued, {}s of {}s payload budget ({}, {}{})",
            selection.selected.len(),
            selection.used.as_secs(),
            budget.as_secs(),
            turn.rate.describe(),
            turn.tier.describe(),
            if deferred > 0 {
                format!(", {deferred} relay item(s) wait for a better link")
            } else {
                String::new()
            }
        ),
    );
    load_items(&dir, selection.selected, band)
}

/// What the tier rule reads of the queued item `name` in `dir`: its
/// sender class, its size, and how long it has been queued at `now_ms`.
fn queued_fact(
    spool: &Spool,
    dir: &Path,
    name: &str,
    now_ms: u64,
) -> Result<(SenderClass, u64, Option<Duration>), String> {
    let (envelope, bytes) = queued_envelope(&dir.join(name))?;
    let queued_for = queued_at_ms(name).map(|at| Duration::from_millis(now_ms.saturating_sub(at)));
    Ok((spool.policy.sender_class(envelope), bytes, queued_for))
}

/// Which queued items, taken oldest first, may go on a placed call to a
/// route in `tier` (station #817): [`tier_admits`] with the applied tier,
/// except that an unknown tier also lets through the oldest items the rule
/// holds, until they carry `min_sample_bytes` (at least one item). A route
/// is unknown when it has no fresh sample of that size, and only a call
/// that moves that much mail makes one: without these items, a route whose
/// queue is relay mail would wait for it to be stranded after every quiet
/// spell (Adama on #880), and one item below the sample size would never
/// measure it (Codex on #880). A measured Tier 0 keeps ADR-007's rule as
/// written.
struct TierGate<'a> {
    tier: RouteTier,
    rules: &'a TierUse,
    /// Bytes of held items an unknown tier still lets through.
    probe_left: u64,
}

impl<'a> TierGate<'a> {
    fn new(tier: RouteTier, rules: &'a TierUse) -> Self {
        let probe_left = match tier {
            RouteTier::Unknown => rules.min_sample_bytes.max(1),
            RouteTier::Measured(_) => 0,
        };
        Self {
            tier,
            rules,
            probe_left,
        }
    }

    fn admits(&mut self, class: &SenderClass, bytes: u64, queued_for: Option<Duration>) -> bool {
        if tier_admits(self.tier.applied(), class, bytes, queued_for, self.rules) {
            return true;
        }
        if self.probe_left == 0 {
            return false;
        }
        self.probe_left = self.probe_left.saturating_sub(bytes.max(1));
        true
    }
}

/// Whether a placed call to `peer` would have mail to offer: any queued
/// item, or with a tier (`--state-db`), any item the [`TierGate`] lets go,
/// however far back in the queue. A queue that can't be read counts as
/// mail, so the call reports it.
fn has_mail_to_offer(spool: &Spool, peer: &str, tier: Option<(RouteTier, &TierUse)>) -> bool {
    // Only a measured Tier 0 holds any item back: any item goes otherwise.
    let Some((tier @ RouteTier::Measured(CapacityTier::Survival), rules)) = tier else {
        return spool.has_mail(peer);
    };
    // Station #868 first: what the relay lock holds places no call, and
    // has_mail records it as waiting for a tap.
    if !spool.has_mail(peer) {
        return false;
    }
    let dir = spool.out(peer);
    let Ok(names) = all_queue_names(&dir) else {
        return true;
    };
    let relay = RelayCheck::open(&spool.relay);
    let now_ms = u64::try_from(now_unix_ms()).unwrap_or(0);
    let mut gate = TierGate::new(tier, rules);
    for name in &names {
        if let Some(check) = &relay {
            if !check.may_go(&spool.policy, peer, &dir, name) {
                continue;
            }
        }
        match queued_fact(spool, &dir, name, now_ms) {
            Ok((class, bytes, queued_for)) => {
                if gate.admits(&class, bytes, queued_for) {
                    return true;
                }
            }
            Err(_) => return true,
        }
    }
    false
}

/// When the queued item `name` was queued, from the Unix milliseconds that
/// start its name ([`queue_item`]); `None` for a name that doesn't.
fn queued_at_ms(name: &str) -> Option<u64> {
    let (ms, _) = name.split_once('-')?;
    (ms.len() == 13 && ms.bytes().all(|b| b.is_ascii_digit()))
        .then(|| ms.parse().ok())
        .flatten()
}

/// The most airtime, in whole ms rounded down, whose estimate at `bps`
/// stays within [`MAX_BATCH_BYTES`]: estimates round up, so items whose
/// costs add up to no more than this hold no more than that many bytes.
fn batch_bytes_airtime(bps: u64) -> Duration {
    let ms = u128::from(MAX_BATCH_BYTES) * 8 * 1000 / u128::from(bps.max(1));
    Duration::from_millis(u64::try_from(ms).unwrap_or(u64::MAX))
}

/// Bytes of a queued item read for its envelope: far more than any real
/// envelope. A longer one is read whole.
const ENVELOPE_READ: u64 = 64 * 1024;

/// The envelope and size of the queued item at `path`, without reading or
/// decompressing its message (Codex P2 on #737): the size is the file's,
/// and only the item's first bytes are read.
fn queued_envelope(path: &Path) -> Result<(Envelope, u64), String> {
    use std::io::Read;
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    let file = fs::File::open(path).map_err(err)?;
    let bytes = file.metadata().map_err(err)?.len();
    let mut head = Vec::new();
    file.take(ENVELOPE_READ)
        .read_to_end(&mut head)
        .map_err(err)?;
    if bytes > ENVELOPE_READ && !head.windows(2).any(|w| w == b"\n\n") {
        head = fs::read(path).map_err(err)?;
    }
    let envelope = match mail_envelope(&head) {
        Ok((sender, rcpts)) => Envelope::Known(sender, rcpts),
        Err(MailItemError::Bad(_)) => Envelope::NotMail,
        Err(MailItemError::Retry(_)) => Envelope::Unclassified,
    };
    Ok((envelope, bytes))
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
    cfg.max_item_bytes = a.max_item_bytes()?;
    cfg.versions = a.versions()?;
    cfg.progress_every = a.progress()?;
    cfg.peer_auth = a.peer_auth()?;
    cfg.link_keys = a.lab_keys(&cfg.station.clone(), LabMode::Lab)?;
    Ok(cfg)
}

/// 0.2 return direction for a responder: `--outbox DIR --outbox-sent DIR2`.
struct Outbox {
    dir: PathBuf,
    sent: PathBuf,
    /// Station mode: where custody the peer gave for an outbound item is
    /// recorded, and that peer (station #553). `None` for lab `recv`/`listen`.
    received: Option<ReceivedLog>,
    /// Station #868: the relay lock on what this answer offers back, and
    /// the delivery policy that tells carried mail from our own. `None`:
    /// every queued item is offered (lab `recv`/`listen`).
    relay: Option<(RelayGate, DeliveryPolicy)>,
}

/// A Station's `custody-received.jsonl` and the peer whose outbox it is.
struct ReceivedLog {
    log: PathBuf,
    peer: String,
}

impl Outbox {
    fn from_args(a: &Args) -> Result<Option<Self>, String> {
        match (a.get("outbox"), a.get("outbox-sent")) {
            (None, None) => Ok(None),
            (Some(d), Some(s)) => Ok(Some(Outbox {
                dir: d.into(),
                sent: s.into(),
                received: None,
                relay: None,
            })),
            _ => Err("--outbox and --outbox-sent go together".into()),
        }
    }

    /// The items this answer offers back: the queue, less what the relay
    /// lock holds (station #868).
    fn queue(&self, band: u8) -> Result<(Vec<String>, Vec<OutItem>), String> {
        let Some((gate, policy)) = &self.relay else {
            return read_queue(&self.dir, band);
        };
        let peer = self.received.as_ref().map_or("", |r| r.peer.as_str());
        let names = relay_admit(gate, policy, peer, &self.dir, all_queue_names(&self.dir)?);
        load_items(&self.dir, names, band)
    }

    /// Run one responder session, offering the outbox back at 0.2.
    async fn respond<R, W>(
        this: Option<&Self>,
        cfg: &ResponderConfig,
        inbox: Inbox<'_>,
        signals: LinkSignals,
        r: R,
        w: W,
    ) -> ResponderReport
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        Self::respond_with_items(this, cfg, inbox, signals, r, w)
            .await
            .0
    }

    /// [`Self::respond`], and the outbound items it offered back, by their
    /// index in the report (station #788: whose mail they are).
    async fn respond_with_items<R, W>(
        this: Option<&Self>,
        cfg: &ResponderConfig,
        inbox: Inbox<'_>,
        signals: LinkSignals,
        r: R,
        w: W,
    ) -> (ResponderReport, Vec<OutItem>)
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let (names, items) = match this.map(|o| o.queue(cfg.band)) {
            Some(Ok(q)) => q,
            Some(Err(e)) => {
                log("recv", &format!("outbox: {e}"));
                (Vec::new(), Vec::new())
            }
            None => (Vec::new(), Vec::new()),
        };
        let rep = session::respond_exchange(cfg, inbox, &items, signals, r, w).await;
        if let Some(o) = this {
            for (i, st) in rep.outbound_custody.iter().enumerate() {
                // Station #553: the peer pulled this item and answered for
                // it; record that as `record_call` does for an item we
                // offered on our call, before its id file goes.
                if let (Some(st), Some(rl)) = (st, &o.received) {
                    jlog(
                        &rl.log,
                        custody_received_record(
                            &rl.peer,
                            &o.dir,
                            &names[i],
                            &items[i],
                            *st,
                            &rep.peer_auth,
                        ),
                    );
                }
                if *st == Some(session_stored()) {
                    let _ = fs::create_dir_all(&o.sent);
                    if let Err(e) = fs::rename(o.dir.join(&names[i]), o.sent.join(&names[i])) {
                        log("recv", &format!("outbox {}: {e}", names[i]));
                    } else {
                        // Station #113: the item left the queue; so does its id.
                        let _ = fs::remove_file(queue_id_file(&o.dir, &names[i]));
                    }
                }
            }
        }
        (rep, items)
    }
}

/// A session's own TX time for the lab summary lines (station #715): the
/// milliseconds, or `none` when the TNC sent no PTT line.
fn lab_tx_ms(tx_ms: Option<u64>) -> String {
    tx_ms.map_or_else(|| "none".into(), |ms| ms.to_string())
}

/// Lab `recv`/`listen`: custody given goes to `--store DIR/../custody-given.jsonl`
/// (the S0 harness reads it there).
fn record_given(store_dir: &Path, rep: &ResponderReport) {
    record_given_at(&store_dir.join("..").join("custody-given.jsonl"), rep);
}

/// Append the custody a responder session gave to `clog` and log the session.
fn record_given_at(clog: &Path, rep: &ResponderReport) {
    if let Err(e) = oceanmail_station::ocp::append_custody_given(clog, rep) {
        log("recv", &format!("cannot write {}: {e}", clog.display()));
    }
    log(
        "recv",
        &format!(
            "peer {:?} ({}) version {:?} offer={} want={} declined={} custody={} tx_ms={} \
             ptt_keydowns={} progress_tx={} | back_offer={} back_custody={} back_bytes={} \
             progress_rx={} end: {} timeline: {}",
            rep.peer_station,
            rep.peer_auth,
            rep.version,
            rep.offered,
            rep.wanted,
            rep.declined,
            rep.custody_given.len(),
            lab_tx_ms(rep.tx_ms),
            rep.ptt_keydowns,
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
        // Station #667: as for `send` (recv itself is never preempted).
        SessionEnd::Preempted { .. } => 6,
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
        Inbox::all(&store),
        LinkSignals::default(),
        tokio::io::stdin(),
        tokio::io::stdout(),
    )
    .await;
    record_given(&dir, &rep);
    if let Some(note) = auth_note(
        cfg.link_keys.is_some(),
        cfg.peer_auth,
        Side::Responder,
        rep.version,
        &rep.end,
    ) {
        log("recv", &note);
    }
    Ok(recv_exit(&rep))
}

/// Which side of the session a note is for: a caller lists 0.3 only with
/// a valid key for the peer, a responder whenever it has its own key.
#[derive(Clone, Copy)]
enum Side {
    Caller,
    Responder,
}

/// Station #381: one line saying why a side with link keys did not
/// authenticate, so a fallback or refusal is never silent. `None` when the
/// session ran at 0.3, when there are no keys, or under `off`.
fn auth_note(
    has_keys: bool,
    policy: session::PeerAuth,
    side: Side,
    version: Option<(u8, u8)>,
    end: &SessionEnd,
) -> Option<String> {
    if !has_keys || policy == session::PeerAuth::Off || version.is_some_and(|v| v >= (0, 3)) {
        return None;
    }
    // ERROR 1 is both a peer_auth refusal (`require`, or Q40 under
    // `prefer`) and a plain no-common-version; every peer_auth reason, ours
    // or the peer's, starts with "peer_auth".
    let error_1 = match end {
        SessionEnd::SentError { code: 1, reason } | SessionEnd::PeerError { code: 1, reason } => {
            Some(reason.starts_with("peer_auth"))
        }
        _ => None,
    };
    Some(match (error_1, version) {
        (Some(true), _) => format!(
            "peer_auth {}: no OCP 0.3 session with this peer, refused with ERROR 1; nothing moved",
            policy
        ),
        (Some(false), _) => format!(
            "peer_auth {}: no common OCP version with this peer (ERROR 1); nothing moved",
            policy
        ),
        (None, Some((maj, min))) => {
            let why = match side {
                Side::Caller => "it did not offer 0.3, or we hold no valid key for it",
                Side::Responder => "it did not offer 0.3",
            };
            format!(
                "peer_auth {}: no OCP 0.3 with this peer ({why}); ran {maj}.{min} unauthenticated",
                policy
            )
        }
        (None, None) => "peer_auth: the session ended before a version was agreed".to_string(),
    })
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
                Outbox::respond(outbox, cfg, Inbox::all(store), signals, r, w).await
            } else {
                let (rep, d) = with_lab_delay(data, |mut r, mut w| async {
                    let rep =
                        Outbox::respond(outbox, cfg, Inbox::all(store), signals, &mut r, &mut w)
                            .await;
                    (rep, r, w)
                })
                .await;
                data = d;
                rep
            };
            record_given(dir, &rep);
            if let Some(note) = auth_note(
                cfg.link_keys.is_some(),
                cfg.peer_auth,
                Side::Responder,
                rep.version,
                &rep.end,
            ) {
                log("listen", &note);
            }
            data
        }
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(0)
}

// --- Station mail path ---------------------------------------------------------------------

// Station #334: the mail-item format moved to the ocp crate so the fuzz
// crate can reach the parser; behaviour unchanged.
use oceanmail_station::ocp::mail_item::{
    addr_ok, mail_envelope, mail_item, mail_item_with, message_head, parse_mail_item, xz_compress,
    MailItemError, MAIL_MAGIC_XZ, MAX_HEAD_BYTES, MAX_MAIL_BYTES,
};
#[cfg(test)]
use oceanmail_station::ocp::mail_item::{
    parse_mail_item_upto, xz_decompress, xz_decompress_head, xz_error, XzError, MAIL_MAGIC,
    MAIL_VERSION_NEWEST,
};

const EX_USAGE: u8 = 64;
const EX_DATAERR: u8 = 65;
const EX_UNAVAILABLE: u8 = 69;
const EX_TEMPFAIL: u8 = 75;

fn valid_peer(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 32
        && p.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !p.starts_with('-')
}

/// The item `enqueue` queues: version 2 (xz) when it is smaller than
/// version 1, otherwise version 1 (Primary's ruling on station #111). The
/// result is a function of the inputs only, so the fingerprint is stable.
/// A compression error falls back to version 1: the mail still goes. A
/// message over `MAX_MAIL_BYTES` also stays version 1, because the
/// delivering Station would set a larger version 2 item aside.
fn compressed_mail_item(sender: &str, rcpts: &[String], message: &[u8]) -> Vec<u8> {
    let v1 = mail_item(sender, rcpts, message);
    if message.len() > MAX_MAIL_BYTES {
        return v1;
    }
    match xz_compress(message) {
        Ok(xz) => {
            let v2 = mail_item_with(MAIL_MAGIC_XZ, sender, rcpts, &xz);
            if v2.len() < v1.len() {
                v2
            } else {
                v1
            }
        }
        Err(e) => {
            log("enqueue", &format!("xz: {e}; queued uncompressed"));
            v1
        }
    }
}

/// Longest Message-ID recorded in spool evidence (RFC 5322 line limit).
const MAX_MESSAGE_ID_BYTES: usize = 998;

/// The RFC 5322 Message-ID of `msg`, for correlating spool evidence with a
/// user's message. Only the header block is read (up to the first empty
/// line): the first `Message-ID` header, name matched case-insensitively,
/// folded lines unfolded, surrounding whitespace trimmed, the value otherwise
/// verbatim. `None` when absent, empty, over `MAX_MESSAGE_ID_BYTES` or not
/// UTF-8. A correlation key only: not authentication, authorization or
/// delivery evidence.
fn message_id(msg: &[u8]) -> Option<String> {
    let mut value: Option<Vec<u8>> = None;
    for line in msg.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            break;
        }
        if matches!(line[0], b' ' | b'\t') {
            // Continuation of the previous header; unfolding drops only the
            // line break.
            if let Some(v) = value.as_mut() {
                v.extend_from_slice(line);
            }
            continue;
        }
        if value.is_some() {
            break;
        }
        if let Some(colon) = line.iter().position(|&b| b == b':') {
            if line[..colon].eq_ignore_ascii_case(b"Message-ID") {
                value = Some(line[colon + 1..].to_vec());
            }
        }
    }
    let value = String::from_utf8(value?).ok()?;
    let value = value.trim();
    if value.is_empty() || value.len() > MAX_MESSAGE_ID_BYTES {
        return None;
    }
    Some(value.to_string())
}

/// Add `message_id` to a spool evidence record when it is known; the field
/// is omitted (not null, not empty) otherwise.
fn with_message_id(mut rec: serde_json::Value, id: Option<String>) -> serde_json::Value {
    if let Some(id) = id {
        rec["message_id"] = serde_json::Value::String(id);
    }
    rec
}

/// Settings file `enqueue` reads. Postfix's pipe runs it without the
/// service's environment, so it reads the file itself (station #135).
const OCP_DEFAULTS: &str = "/etc/default/oceanmail-ocp";
const ENQUEUE_MAX_ITEM_BYTES: &str = "OCP_ENQUEUE_MAX_ITEM_BYTES";
const ENQUEUE_WARN_ITEM_BYTES: &str = "OCP_ENQUEUE_WARN_ITEM_BYTES";

/// Station #640: OCP item size limits, as the owner ruled on 2026-12-11
/// (#344). Bytes as queued, after compression (the unit of
/// `--max-item-bytes`). These are the named defaults, kept here and nowhere
/// else; `/etc/default/oceanmail-ocp` can change each one.
///
/// The default item size: an item up to this is queued with no remark.
const ITEM_DEFAULT_BYTES: u64 = 64 * 1024;
/// An item larger than this is still queued, with a warning
/// (`OCP_ENQUEUE_WARN_ITEM_BYTES`). By default this is the default item
/// size, so the warning band is 64 KiB up to the radio maximum.
const ITEM_WARN_ABOVE_BYTES: u64 = ITEM_DEFAULT_BYTES;
/// The radio maximum (`OCP_ENQUEUE_MAX_ITEM_BYTES`). A larger item is
/// Internet-only: it is never queued for an RF peer.
const ITEM_RADIO_MAX_BYTES: u64 = 256 * 1024;

/// The size limits `enqueue` applies (station #640). `None` turns a limit
/// off (the setting is `0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ItemSizeLimits {
    warn_above: Option<u64>,
    radio_max: Option<u64>,
}

/// Where an item's size falls under [`ItemSizeLimits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemSizeBand {
    /// Up to the warning size: queued.
    Default,
    /// Over the warning size, within the radio maximum: queued, with a
    /// warning.
    Warn { warn_above: u64 },
    /// Over the radio maximum: Internet-only, not queued for an RF peer.
    InternetOnly { radio_max: u64 },
}

impl ItemSizeLimits {
    const DEFAULT: Self = Self {
        warn_above: Some(ITEM_WARN_ABOVE_BYTES),
        radio_max: Some(ITEM_RADIO_MAX_BYTES),
    };

    fn band(&self, size: u64) -> ItemSizeBand {
        match (self.radio_max, self.warn_above) {
            (Some(radio_max), _) if size > radio_max => ItemSizeBand::InternetOnly { radio_max },
            (_, Some(warn_above)) if size > warn_above => ItemSizeBand::Warn { warn_above },
            _ => ItemSizeBand::Default,
        }
    }
}

/// The value of `key` in the text of the settings file: the last assignment
/// wins, comments and blank lines are skipped, and one pair of matching
/// quotes is stripped. `Ok(None)`: unset or empty, so the named default
/// applies (station #640). `Ok(Some(None))`: `0`, the limit is off.
/// Anything else that is not a whole number is an error.
fn enqueue_setting(text: &str, key: &str) -> Result<Option<Option<u64>>, String> {
    let mut val = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == key {
                val = Some(v.trim());
            }
        }
    }
    let Some(v) = val else { return Ok(None) };
    let v = ['"', '\'']
        .iter()
        .find_map(|q| v.strip_prefix(*q).and_then(|r| r.strip_suffix(*q)))
        .unwrap_or(v);
    if v.is_empty() {
        return Ok(None);
    }
    v.parse::<u64>()
        .map(|n| Some(Some(n).filter(|n| *n > 0)))
        .map_err(|_| format!("{key}={v:?}: bad value"))
}

/// The size limits in the text of the settings file: each one unset or
/// empty takes its named default.
fn enqueue_limits(text: &str) -> Result<ItemSizeLimits, String> {
    let d = ItemSizeLimits::DEFAULT;
    Ok(ItemSizeLimits {
        warn_above: enqueue_setting(text, ENQUEUE_WARN_ITEM_BYTES)?.unwrap_or(d.warn_above),
        radio_max: enqueue_setting(text, ENQUEUE_MAX_ITEM_BYTES)?.unwrap_or(d.radio_max),
    })
}

/// Read the enqueue size limits from `path`; a missing file means the named
/// defaults.
fn read_enqueue_limits(path: &Path) -> Result<ItemSizeLimits, String> {
    match fs::read_to_string(path) {
        Ok(text) => enqueue_limits(&text).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ItemSizeLimits::DEFAULT),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Station #640: the item-size record for an item over the warning size or
/// the radio maximum, in `SPOOL/state/item-size.jsonl`. Postfix logs a
/// pipe's output only when it fails, so the warning needs this record to be
/// seen. A record that cannot be written is logged; it never changes what
/// happens to the mail.
#[allow(clippy::too_many_arguments)]
fn record_item_size(
    spool: &str,
    evidence: &str,
    peer: &str,
    sender: &str,
    rcpts: &[String],
    size: u64,
    limit: u64,
    queue_id: Option<&str>,
    msg: &[u8],
) {
    let state = Path::new(spool).join("state");
    let mut rec = serde_json::json!({
        "evidence": evidence,
        "peer": peer,
        "sender": sender,
        "rcpts": rcpts,
        "item_bytes": size,
        "limit_bytes": limit,
    });
    if let Some(q) = queue_id {
        rec["queue_id"] = serde_json::Value::String(q.to_string());
    }
    let rec = with_message_id(rec, message_id(msg));
    if let Err(e) =
        fs::create_dir_all(&state).and_then(|()| try_jlog(&state.join("item-size.jsonl"), rec))
    {
        log(
            "enqueue",
            &format!("{evidence} record for {peer} not written: {e}"),
        );
    }
}

fn do_enqueue(argv: &[String]) -> u8 {
    enqueue_from(
        argv,
        Path::new(OCP_DEFAULTS),
        &mut std::io::stdin(),
        &mut std::io::stderr(),
    )
}

/// `enqueue` with its settings file, input and error output given, so tests
/// can read what Postfix would put in the bounce or the deferral reason.
fn enqueue_from(
    argv: &[String],
    defaults: &Path,
    input: &mut impl std::io::Read,
    err: &mut impl Write,
) -> u8 {
    // Station #113: Postfix's queue id, as `--queue-id ID` before the
    // positionals. Evidence only: a bad value never stops the mail.
    let (queue_id, argv) = match argv {
        [flag, id, rest @ ..] if flag == "--queue-id" => {
            if valid_queue_id(id) {
                (Some(id.as_str()), rest)
            } else {
                log(
                    "enqueue",
                    &format!(
                        "--queue-id {:?} is not a Postfix queue id; queued without it",
                        id
                    ),
                );
                (None, rest)
            }
        }
        _ => (None, argv),
    };
    let [spool, peer, sender, rcpts @ ..] = argv else {
        let _ = writeln!(
            err,
            "usage: oceanmail-ocp enqueue [--queue-id ID] SPOOL PEER SENDER RECIPIENT..."
        );
        return EX_USAGE;
    };
    if !valid_peer(peer) {
        let _ = writeln!(err, "oceanmail-ocp enqueue: bad peer name {peer:?}");
        return EX_USAGE;
    }
    if rcpts.is_empty() || rcpts.iter().any(|r| !addr_ok(r)) {
        let _ = writeln!(err, "oceanmail-ocp enqueue: bad or missing recipient");
        return EX_USAGE;
    }
    let sender = if sender.is_empty() || sender == "MAILER-DAEMON" || !addr_ok(sender) {
        "<>"
    } else {
        sender.as_str()
    };
    // A bad setting is a local fault: defer the mail rather than bounce it.
    let limits = match read_enqueue_limits(defaults) {
        Ok(m) => m,
        Err(e) => {
            let _ = writeln!(err, "oceanmail-ocp enqueue: {e}");
            return EX_TEMPFAIL;
        }
    };
    let mut msg = Vec::new();
    if let Err(e) = input.read_to_end(&mut msg) {
        let _ = writeln!(err, "oceanmail-ocp enqueue: stdin: {e}");
        return EX_TEMPFAIL;
    }
    if msg.is_empty() {
        let _ = writeln!(err, "oceanmail-ocp enqueue: empty message");
        return EX_DATAERR;
    }
    // Compression comes before sealing (ADR-009, ADR-014). Sealing
    // (ADR-022) is not built yet; when it is, it seals this item here,
    // after compression, and the fingerprint covers the sealed bytes.
    let item = compressed_mail_item(sender, rcpts, &msg);
    // Station #640: an item over the radio maximum is Internet-only. The
    // comparison is the responder's --max-item-bytes one: no RF peer would
    // take it, so it is a permanent failure here and Postfix bounces it to
    // the sender with 5.3.4 (pipe(8) takes an enhanced status code at the
    // start of the output over the exit code; sender-mail-status "Too
    // large"). The reason is also kept in `state/item-size.jsonl`.
    //
    // When ADR-022 sealing lands, this check must move after sealing and
    // compare the sealed item: that is what is queued, sent and measured
    // against --max-item-bytes, and sealing adds bytes.
    //
    // It comes before the `out/PEER` check on purpose. The limit is one
    // setting for every peer, so an item over it can never be sent to any
    // peer: bouncing it now is right even when PEER is unknown. An unknown
    // peer is a local fault that adding the peer can fix, so it defers (75)
    // and only reaches mail the size limit lets through.
    let size = item.len() as u64;
    let band = limits.band(size);
    if let ItemSizeBand::InternetOnly { radio_max } = band {
        record_item_size(
            spool,
            "internet_only",
            peer,
            sender,
            rcpts,
            size,
            radio_max,
            queue_id,
            &msg,
        );
        let _ = writeln!(
            err,
            "5.3.4 oceanmail-ocp enqueue: message too large for radio (OCP peer {peer}): \
             {size} bytes as an OCP item, radio maximum {radio_max}; Internet-only"
        );
        return EX_UNAVAILABLE;
    }
    let dir = Path::new(spool).join("out").join(peer);
    if !dir.is_dir() {
        let _ = writeln!(
            err,
            "oceanmail-ocp enqueue: unknown peer {peer} (no {})",
            dir.display()
        );
        return EX_TEMPFAIL;
    }
    match queue_item(&dir, &item, queue_id) {
        Ok(name) => {
            if let ItemSizeBand::Warn { warn_above } = band {
                record_item_size(
                    spool,
                    "size_warning",
                    peer,
                    sender,
                    rcpts,
                    size,
                    warn_above,
                    queue_id,
                    &msg,
                );
                log(
                    "enqueue",
                    &format!(
                        "warning: {name} for {peer} is {size} bytes, over {warn_above} \
                         (queued; radio maximum {})",
                        limits
                            .radio_max
                            .map_or_else(|| "off".to_string(), |m| m.to_string())
                    ),
                );
            }
            log(
                "enqueue",
                &format!(
                    "queued {name} for {peer} ({} bytes){}",
                    item.len(),
                    queue_id
                        .map(|q| format!(", postfix queue id {q}"))
                        .unwrap_or_default()
                ),
            );
            0
        }
        Err(e) => {
            let _ = writeln!(err, "oceanmail-ocp enqueue: {e}");
            EX_TEMPFAIL
        }
    }
}

/// A Postfix queue id as `enqueue` accepts it (station #113): 1 to 32 ASCII
/// letters and digits, which covers the short (hex) and long queue id forms.
fn valid_queue_id(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The file next to queued item `name` that holds its Postfix queue id.
/// A dot name, so `read_queue` never offers it.
fn queue_id_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!(".{name}.qid"))
}

/// The Postfix queue id kept for queued item `name`, if any and well formed.
fn read_queue_id(dir: &Path, name: &str) -> Option<String> {
    let text = fs::read_to_string(queue_id_file(dir, name)).ok()?;
    let id = text.trim_end_matches('\n');
    valid_queue_id(id).then(|| id.to_string())
}

/// Seconds since the epoch at which `enqueue` queued item `name` (the name
/// starts with the milliseconds).
fn enqueued_at_unix(name: &str) -> Option<u64> {
    let ms: u64 = name.split('-').next()?.parse().ok()?;
    Some(ms / 1000)
}

/// Write `item` durably into the queue directory `dir` and return its name.
/// The name is time-ordered, and the fingerprint of the item's bytes as
/// queued (and sent: ocp-draft §2) keeps names unique. With a Postfix queue
/// id, `.NAME.qid` is written first, so an item a call can see always has
/// its id beside it.
fn queue_item(dir: &Path, item: &[u8], queue_id: Option<&str>) -> std::io::Result<String> {
    let fp = oceanmail_station::ocp::wire::fingerprint(item);
    let name = format!(
        "{:013}-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
        &hex(&fp)[..16]
    );
    let tmp = dir.join(format!(".{name}.tmp"));
    let qid = queue_id_file(dir, &name);
    let res = (|| -> std::io::Result<()> {
        if let Some(id) = queue_id {
            let mut q = OpenOptions::new().write(true).create_new(true).open(&qid)?;
            q.write_all(format!("{id}\n").as_bytes())?;
            q.sync_all()?;
        }
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(item)?;
        f.sync_all()?;
        fs::rename(&tmp, dir.join(&name))?;
        fs::File::open(dir)?.sync_all()
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
        if queue_id.is_some() {
            let _ = fs::remove_file(&qid);
        }
    }
    res.map(|()| name)
}

/// Most distinct hand-off errors recorded per item (station #123).
const MAX_HANDOFF_ERRORS: usize = 8;

/// Where `oceanmail-station-setup` records the Station's mail domain.
const STATION_CONF: &str = "/etc/oceanmail/station.conf";

/// A set of mail domains, or every domain (`*`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum DomainSet {
    Any,
    Only(BTreeSet<String>),
}

impl DomainSet {
    fn none() -> Self {
        DomainSet::Only(BTreeSet::new())
    }
    /// `*`, or domains separated by `sep`.
    fn parse(list: &str, sep: char, opt: &str) -> Result<Self, String> {
        if list == "*" {
            return Ok(DomainSet::Any);
        }
        list.split(sep)
            .map(|d| policy_domain(d).ok_or_else(|| format!("--{opt}: bad domain {d:?}")))
            .collect::<Result<_, _>>()
            .map(DomainSet::Only)
    }
    fn contains(&self, domain: &str) -> bool {
        match self {
            DomainSet::Any => true,
            DomainSet::Only(set) => set.contains(domain),
        }
    }
    fn is_empty(&self) -> bool {
        matches!(self, DomainSet::Only(set) if set.is_empty())
    }
}

/// A domain as the delivery policy compares it: lower case, no trailing dot.
fn policy_domain(d: &str) -> Option<String> {
    let d = d.trim().trim_end_matches('.').to_ascii_lowercase();
    let ok = !d.is_empty()
        && d.len() <= 253
        && !d.starts_with(['-', '.'])
        && d.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    ok.then_some(d)
}

/// The domain of an envelope address, as `policy_domain`. `None` for the
/// null sender and for an address without a domain, which Postfix would
/// treat as local.
fn addr_domain(addr: &str) -> Option<String> {
    addr.rsplit_once('@').and_then(|(_, d)| policy_domain(d))
}

/// `mail_domain=` from a `station.conf` (one `key=value` per line).
fn conf_mail_domain(text: &str) -> Option<String> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("mail_domain="))
        .next_back()
        .and_then(|v| policy_domain(v.trim().trim_matches(['"', '\''])))
}

/// Station #134: which inbound OCP mail items `deliver_pending` hands to
/// Postfix. The default is fail-closed: only recipients in this Station's
/// own local domains, and no sender that claims one of them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeliveryPolicy {
    /// This Station's own mail domains (`station.conf` `mail_domain`, or
    /// `--local-domains`).
    local: BTreeSet<String>,
    /// Other recipient domains accepted for relay (`--accept-rcpt-domains`).
    relay: DomainSet,
    /// Sender domains a peer may send for (`--peer-senders`). The key `*`
    /// applies to peers without their own entry. Without any entry a peer
    /// may send for every domain except the local ones.
    peer_senders: HashMap<String, DomainSet>,
}

impl DeliveryPolicy {
    /// Hand everything to Postfix (the behaviour before station #134).
    #[cfg(test)]
    fn accept_all() -> Self {
        DeliveryPolicy {
            local: BTreeSet::new(),
            relay: DomainSet::Any,
            peer_senders: HashMap::from([("*".to_string(), DomainSet::Any)]),
        }
    }

    /// `station` options: `--local-domains D[,D...]` (default: `mail_domain`
    /// from `--station-conf`, default `/etc/oceanmail/station.conf`),
    /// `--accept-rcpt-domains D[,D...]|*` and
    /// `--peer-senders PEER=D[+D...]|*[,PEER=...]`.
    fn from_args(a: &Args) -> Result<Self, String> {
        let local = match a.get("local-domains") {
            Some(list) => match DomainSet::parse(list, ',', "local-domains")? {
                DomainSet::Only(set) => set,
                DomainSet::Any => return Err("--local-domains: `*` is not a domain list".into()),
            },
            None => {
                let explicit = a.get("station-conf");
                let path = explicit.unwrap_or(STATION_CONF);
                let found = fs::read_to_string(path)
                    .map_err(|e| e.to_string())
                    .and_then(|t| conf_mail_domain(&t).ok_or("no valid mail_domain=".to_string()));
                match found {
                    Ok(d) => BTreeSet::from([d]),
                    // Asked for by name: a wrong path is an error. The
                    // default path may be absent (lab runs); the Station
                    // then has no local domain and says so below.
                    Err(e) if explicit.is_some() => {
                        return Err(format!("--station-conf {path}: {e}"))
                    }
                    Err(e) => {
                        log(
                            "station",
                            &format!("{path}: {e}; no local mail domain known"),
                        );
                        BTreeSet::new()
                    }
                }
            }
        };
        let relay = match a.get("accept-rcpt-domains") {
            Some(list) => DomainSet::parse(list, ',', "accept-rcpt-domains")?,
            None => DomainSet::none(),
        };
        let mut peer_senders = HashMap::new();
        for entry in a.get("peer-senders").into_iter().flat_map(|l| l.split(',')) {
            let (peer, domains) = entry
                .split_once('=')
                .filter(|(p, _)| *p == "*" || valid_peer(p))
                .ok_or_else(|| format!("--peer-senders: expected PEER=DOMAINS, got {entry:?}"))?;
            let set = DomainSet::parse(domains, '+', "peer-senders")?;
            if peer_senders.insert(peer.to_string(), set).is_some() {
                return Err(format!("--peer-senders: {peer} is listed twice"));
            }
        }
        Ok(DeliveryPolicy {
            local,
            relay,
            peer_senders,
        })
    }

    /// No recipient can pass: no local domain is known and none is accepted
    /// for relay.
    fn accepts_nothing(&self) -> bool {
        self.local.is_empty() && self.relay.is_empty()
    }

    /// Station #211 (spec §7): is this Station the final destination for at
    /// least one recipient? Such an item is local mail; any other is relay
    /// mail. A recipient without `@` is delivered here by Postfix, so it
    /// counts as local; one whose domain is not valid does not.
    ///
    /// An item with one local recipient is local mail whatever its other
    /// recipients, so it is never refused for the relay share.
    /// Station #645 (Primary's D6 ruling on #21): the Band 2 scope of a
    /// queued item, from its envelope sender. A sender in one of the local
    /// domains is an account of this Station; any other sender with a valid
    /// domain is relay work from that domain's Station. A null sender, a
    /// sender without a valid domain, or an envelope that can't be read has
    /// no account binding. As for recipients, `%` or `!` in the local part
    /// routes elsewhere, so such a sender in a local domain is not a local
    /// account: it has no account binding either.
    fn sender_class(&self, envelope: Envelope) -> SenderClass {
        let Envelope::Known(sender, _) = envelope else {
            return SenderClass::Unbound;
        };
        let Some(domain) = addr_domain(&sender) else {
            return SenderClass::Unbound;
        };
        let local_part = sender.rsplit_once('@').map_or("", |(l, _)| l);
        match (
            self.local.contains(&domain),
            local_part.contains(['%', '!']),
        ) {
            (true, false) => SenderClass::Local {
                account: sender.to_ascii_lowercase(),
            },
            // One of our own domains, routed on elsewhere: neither an
            // account here nor another Station's relay work (N2 on #737).
            (true, true) => SenderClass::Unbound,
            (false, _) => SenderClass::Relay { domain },
        }
    }

    fn has_local_rcpt(&self, rcpts: &[String]) -> bool {
        rcpts.iter().any(|r| {
            // `%` and `!` route the address on elsewhere (see `rcpt_ok`):
            // such a recipient is relay mail, never local mail.
            let local = r.rsplit_once('@').map_or(r.as_str(), |(l, _)| l);
            !local.contains(['%', '!'])
                && (!r.contains('@') || addr_domain(r).is_some_and(|d| self.local.contains(&d)))
        })
    }

    fn rcpt_ok(&self, rcpt: &str) -> bool {
        // `%` and `!` in the local part are routing for Postfix
        // (`allow_percent_hack`, `swap_bangpath`): it may re-route such an
        // address on to another domain. Only "accept everything" lets that
        // through.
        let local = rcpt.rsplit_once('@').map_or(rcpt, |(l, _)| l);
        if local.contains(['%', '!']) {
            return self.relay == DomainSet::Any;
        }
        match addr_domain(rcpt) {
            Some(d) => self.local.contains(&d) || self.relay.contains(&d),
            // No domain: Postfix would deliver it locally under its own
            // name. Only "accept everything" lets that through.
            None => self.relay == DomainSet::Any,
        }
    }

    /// May a peer under `rule` send for `sender`? `None` is the default
    /// rule: every domain except this Station's own.
    fn sender_rule_ok(&self, rule: Option<&DomainSet>, sender: &str) -> bool {
        match (rule, addr_domain(sender)) {
            (Some(DomainSet::Any), _) => true,
            (Some(set), Some(d)) => set.contains(&d),
            (None, Some(d)) => !self.local.contains(&d),
            // No domain: Postfix would read it as a local address.
            (_, None) => false,
        }
    }

    /// Check the envelope sender of an item that `givers` handed over (the
    /// peers recorded for it). The null sender always passes: bounces must
    /// get through. With per-peer entries, one giver that may send for the
    /// address is enough, and an item with no recorded giver fails.
    fn sender_ok(&self, sender: &str, givers: &[String]) -> Result<(), &'static str> {
        if sender == "<>" {
            return Ok(());
        }
        let fallback = self.peer_senders.get("*");
        let named = self.peer_senders.keys().any(|p| p != "*");
        let ok = if !named {
            self.sender_rule_ok(fallback, sender)
        } else if givers.is_empty() {
            return Err("sending peer not recorded");
        } else {
            givers
                .iter()
                .any(|g| self.sender_rule_ok(self.peer_senders.get(g).or(fallback), sender))
        };
        if ok {
            Ok(())
        } else {
            Err("sender not permitted for the sending peer")
        }
    }
}

/// Why a recipient is left out of a hand-off, or an item set aside, when
/// its account has left this Station (owner ruling Q75, station #725).
const DEPARTED_REASON: &str = "account has left this Station";

/// How a hand-off to `sendmail` went wrong. `Refused`: it did not take the
/// message. `InDoubt`: it was killed or lost before it answered, so Postfix
/// may hold the message.
#[derive(Debug)]
enum SendError {
    Refused(String),
    InDoubt(String),
}

struct Spool {
    root: PathBuf,
    sendmail: String,
    policy: DeliveryPolicy,
    /// Station #187: inbound spool limits, checked before each WANT.
    limits: InboundLimits,
    /// "Inbound items are held" has been logged (once, not every pass).
    held_logged: std::sync::atomic::AtomicBool,
    /// `sendmail` is killed after this long (120 s outside tests).
    sendmail_timeout: Duration,
    /// Station #345 (ADR-016, gate OCP-10): with `--approval-db`, the inbox
    /// wants only items the approval store has approved. `None`: approval
    /// off, every admitted item is wanted.
    approval: Option<Approval>,
    /// Owner ruling Q75 (station #725): with `--state-db` (the Station
    /// database), no new mail is handed to Postfix for an account whose
    /// departure time has passed, until a restore. `None`: off.
    departures_db: Option<PathBuf>,
    /// Station #868 (ADR-031): the relay lock on what goes by radio.
    relay: RelayGate,
    /// Station #658 (lab): with `--omail-lab-keys`, where inbound OMail
    /// objects are opened and their messages held. `None`: an object that
    /// arrives is set aside.
    objects: Option<ObjectStore>,
    /// Station #289: the service's stop request. Once a stop is requested,
    /// `deliver_pending` starts no new hand-off, and a running one is
    /// abandoned when the stop grace runs out. `None` (tests, one-shot
    /// modes): hand-offs ignore stops.
    stop: Option<Stop>,
}

/// Approve before transit (`--approval-db`): the selection, and the
/// database the session's progress and custody are recorded in (#358).
struct Approval {
    select: ApprovalSelect,
    db: PathBuf,
    /// A completion may be missing from the store: the custody log is
    /// replayed at the next chance ([`Spool::replay_transit`]). Set at
    /// start-up and after a failed write.
    replay_due: std::sync::atomic::AtomicBool,
}

impl Approval {
    /// Run `f` on a fresh connection to the store (5 s busy timeout) with
    /// the time now.
    fn write(
        &self,
        f: impl FnOnce(&mut rusqlite::Connection, i64) -> Result<usize, String>,
    ) -> Result<usize, String> {
        let now = i64::try_from(oceanmail_station::ocp::unix_now()).unwrap_or(i64::MAX);
        let mut c = rusqlite::Connection::open(&self.db).map_err(|e| e.to_string())?;
        c.busy_timeout(Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        f(&mut c, now)
    }
}

/// Open the approval store for `--approval-db` (station #345). The schema
/// is made if missing, so the Station's own service and this one can start
/// in either order; a database that cannot be opened stops start-up rather
/// than silently wanting everything.
fn approval_select(db: Option<&str>) -> Result<Option<Approval>, String> {
    let Some(db) = db else { return Ok(None) };
    let connection =
        rusqlite::Connection::open(db).map_err(|e| format!("--approval-db {db}: {e}"))?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("--approval-db {db}: {e}"))?;
    approval_store::initialize(&connection).map_err(|e| format!("--approval-db {db}: {e}"))?;
    Ok(Some(Approval {
        select: ApprovalSelect::new(connection),
        db: PathBuf::from(db),
        replay_due: std::sync::atomic::AtomicBool::new(true),
    }))
}

impl Spool {
    /// Station #788: whose mail a session moved. `sent_by_fp` and
    /// `received_by_fp` are the item bytes the session moved, by
    /// fingerprint (hex). An account is the Station's login
    /// ([`recipient_account`]: the local part up to `+`, lowercased). A
    /// sent item counts for its sender's account when the sender is local;
    /// a received item counts in full for each distinct local recipient's
    /// account, read from the item as it is in
    /// `store` now (whole, or the part received so far). Bytes of an item
    /// with no local account, or whose envelope can't be read (relay mail,
    /// a sealed item, a part cut before its envelope ends), count in the
    /// totals only.
    fn moved(
        &self,
        store: &ItemStore,
        out: &[OutItem],
        sent_by_fp: &BTreeMap<String, u64>,
        received_by_fp: &BTreeMap<String, u64>,
    ) -> Moved {
        let mut moved = Moved {
            sent: sent_by_fp.values().sum(),
            received: received_by_fp.values().sum(),
            ..Moved::default()
        };
        // Identical items share a fingerprint and cross once (#789): count
        // each fingerprint's bytes for the first such item only.
        let mut counted = BTreeSet::new();
        for item in out {
            let fp_hex = hex(&item.entry().fp);
            let Some(&bytes) = sent_by_fp.get(&fp_hex) else {
                continue;
            };
            if !counted.insert(fp_hex) {
                continue;
            }
            let envelope = match mail_envelope(&item.data) {
                Ok((sender, rcpts)) => Envelope::Known(sender, rcpts),
                Err(_) => continue,
            };
            // The Station's account: the login, as for departures (N1 on
            // #789), so `bob@` and `bob+tag@` are one account.
            if let SenderClass::Local { account } = self.policy.sender_class(envelope) {
                if let Some(login) = recipient_account(&account, &self.policy.local) {
                    moved.add(&login, Direction::Sent, bytes);
                }
            }
        }
        for (fp_hex, &bytes) in received_by_fp {
            let Some(fp) = unhex_fp(fp_hex) else { continue };
            let complete = store.complete_path(&fp);
            let path = if complete.exists() {
                complete
            } else {
                store.part_path(&fp)
            };
            let Ok((Envelope::Known(_, rcpts), _)) = queued_envelope(&path) else {
                continue;
            };
            let accounts: BTreeSet<String> = rcpts
                .iter()
                .filter_map(|r| recipient_account(r, &self.policy.local))
                .collect();
            for account in accounts {
                moved.add(&account, Direction::Received, bytes);
            }
        }
        moved
    }
}

impl Spool {
    /// As [`Self::wants`], noting each wanted item in `wanted` when approval
    /// is on, so the session's progress can be recorded after it (#358).
    fn wants_noting(
        &self,
        e: &wire::OfferEntry,
        wanted: &std::sync::Mutex<Vec<wire::Fingerprint>>,
    ) -> bool {
        let w = self.wants(e);
        if w && self.approval.is_some() {
            wanted.lock().unwrap_or_else(|p| p.into_inner()).push(e.fp);
        }
        w
    }

    /// The inbox selection: with approval on, only approved items (station
    /// #345); a waiting, declined or unknown item is left on offer.
    fn wants(&self, e: &wire::OfferEntry) -> bool {
        self.approval.as_ref().is_none_or(|a| a.select.wants(e))
    }

    /// Station #358: after a session, record in the approval store how far
    /// each item this session wanted got: bytes durably held, and CUSTODY 0
    /// (stored) given. Every item given CUSTODY 0 is recorded too, wanted or
    /// not: an item whose bytes were all held before this session is
    /// finished without passing the selection. The store skips records that
    /// are not approved or downloading. A failure is logged and changes
    /// nothing else: the custody already given stands, and the completions
    /// are replayed from the custody log ([`Self::replay_transit`]).
    fn record_transit(
        &self,
        store: &ItemStore,
        wanted: &[wire::Fingerprint],
        given: &[session::CustodyEvent],
    ) {
        let Some(approval) = &self.approval else {
            return;
        };
        self.replay_transit();
        // Fingerprint, and the verified size of an item given CUSTODY 0.
        let mut items: Vec<(wire::Fingerprint, Option<u64>)> =
            wanted.iter().map(|fp| (*fp, None)).collect();
        for e in given.iter().filter(|e| e.status == session_stored()) {
            let Some(fp) = unhex_fp(&e.fp) else { continue };
            match items.iter_mut().find(|(f, _)| *f == fp) {
                Some(item) => item.1 = Some(e.size),
                None => items.push((fp, Some(e.size))),
            }
        }
        if items.is_empty() {
            return;
        }
        let result = approval.write(|c, now| {
            let mut changed = 0;
            for (fp, verified) in &items {
                changed += approval_store::record_transit(c, fp, store.have(fp), *verified, now)
                    .map_err(|e| format!("{}: {e}", hex(fp)))?;
            }
            Ok(changed)
        });
        match result {
            Ok(0) => {}
            Ok(n) => log(
                "station",
                &format!("approval store: {n} transit record(s) updated"),
            ),
            Err(e) => {
                approval
                    .replay_due
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                log(
                    "station",
                    &format!("approval store: transit not recorded ({e}); replayed later"),
                );
            }
        }
    }

    /// Station #358: record every CUSTODY 0 in the custody log
    /// (`state/custody-given.jsonl`, durable before the store is written)
    /// as a completion in the approval store, when one is due: at start-up,
    /// and after a transit write failed. Completions already recorded, and
    /// records not approved or downloading, are left as they are, so a
    /// replay can repeat. Records written before #358 carry no size and are
    /// not replayed.
    fn replay_transit(&self) {
        let Some(approval) = &self.approval else {
            return;
        };
        if !approval
            .replay_due
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let mut stored: Vec<(wire::Fingerprint, u64)> = Vec::new();
        let log_path = self.given_log();
        match fs::read_to_string(&log_path) {
            Ok(text) => {
                for line in text.lines() {
                    let Ok(rec) = serde_json::from_str::<serde_json::Value>(line) else {
                        continue;
                    };
                    if rec["status"].as_u64() != Some(u64::from(session_stored() as u8)) {
                        continue;
                    }
                    let (Some(fp), Some(size)) =
                        (rec["fp"].as_str().and_then(unhex_fp), rec["size"].as_u64())
                    else {
                        continue;
                    };
                    if !stored.contains(&(fp, size)) {
                        stored.push((fp, size));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                approval
                    .replay_due
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                log(
                    "station",
                    &format!("approval store: cannot read {}: {e}", log_path.display()),
                );
                return;
            }
        }
        if stored.is_empty() {
            return;
        }
        let result = approval.write(|c, now| {
            let mut changed = 0;
            for (fp, size) in &stored {
                changed += approval_store::record_transit(c, fp, *size, Some(*size), now)
                    .map_err(|e| format!("{}: {e}", hex(fp)))?;
            }
            Ok(changed)
        });
        match result {
            Ok(0) => {}
            Ok(n) => log(
                "station",
                &format!("approval store: {n} completion(s) replayed from the custody log"),
            ),
            Err(e) => {
                approval
                    .replay_due
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                log(
                    "station",
                    &format!("approval store: replay not recorded ({e}); tried again later"),
                );
            }
        }
    }
    fn out(&self, peer: &str) -> PathBuf {
        self.root.join("out").join(peer)
    }
    fn sent(&self, peer: &str) -> PathBuf {
        self.root.join("sent").join(peer)
    }
    fn inbox(&self) -> PathBuf {
        self.root.join("in")
    }
    fn state(&self) -> PathBuf {
        self.root.join("state")
    }
    fn delivered(&self) -> PathBuf {
        self.root.join("delivered")
    }
    /// Station mode: every custody-given record, from the caller path and
    /// the responder path alike, goes here (station #100). Readers such as
    /// the status API look only under `state/`.
    fn given_log(&self) -> PathBuf {
        self.state().join("custody-given.jsonl")
    }

    /// Known peers: one directory per peer under out/.
    fn peers(&self) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(self.root.join("out"))
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| valid_peer(n))
            .collect();
        v.sort();
        v
    }

    /// Whether anything queued for `peer` may go by radio now: the call
    /// loop places a call for it. Station #868: what the relay lock holds
    /// doesn't count, so held carried mail alone never dials the peer
    /// (Tyrol on #870); a pull that is due still does. Each item it passes
    /// over is recorded as waiting for a tap, so the waiting list is right
    /// even when no call is placed (Codex P2 on #870).
    fn has_mail(&self, peer: &str) -> bool {
        let dir = self.out(peer);
        let mut names = fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_type().map(|t| t.is_file()).unwrap_or(false)
                    && !e.file_name().to_string_lossy().starts_with('.')
            })
            .map(|e| e.file_name().to_string_lossy().into_owned());
        match RelayCheck::open(&self.relay) {
            None => names.next().is_some(),
            Some(mut check) => {
                let now = unix_now_s();
                names.any(|n| check.may_go_or_hold(&self.policy, peer, &dir, &n, now))
            }
        }
    }

    /// Station #123: what `deliver_pending` did with an item when it did
    /// not (or may not) hand it to Postfix: `set_aside`, `handoff_failed`
    /// and `handoff_in_doubt` records. Absent in older spools.
    fn exceptions_log(&self) -> PathBuf {
        self.state().join("handoff-exceptions.jsonl")
    }

    /// Set an item aside: it stays in the store (a re-offer is answered
    /// "already stored") and is never handed to Postfix. The marker comes
    /// first, so the record is written once; if the marker cannot be
    /// written, that is logged and the next pass tries again. If the record
    /// cannot be written, the marker is taken back so the next pass writes
    /// it. The record is missing only after a crash between the marker and
    /// the record, or when the marker cannot be taken back either (logged).
    fn set_aside(&self, fp: &str, reason: &str) {
        self.set_aside_with(fp, reason, serde_json::json!({}));
    }

    /// Record once, before the first hand-off attempt, that `rcpts` are
    /// left out of the hand-off for `reason` (`recipients_dropped`).
    /// `delivered/<fp>.<marker>` says the record is written. False: it is
    /// not, and nothing may be handed over yet.
    ///
    /// The marker lists the recipients recorded (station #725, Gaeta's N1
    /// on #773), so a later pass records only ones not yet named: a
    /// recipient is never recorded twice, and one left out on a later pass
    /// is not left out unrecorded. A marker from an older version lists
    /// none and counts as everything recorded, as before.
    fn record_left_out(&self, fp: &str, marker: &str, rcpts: &[String], reason: &str) -> bool {
        let marker = self.delivered().join(format!("{fp}.{marker}"));
        let before = match fs::read(&marker) {
            Ok(b) => match serde_json::from_slice::<Vec<String>>(&b) {
                Ok(listed) => Some(listed),
                Err(_) => return true,
            },
            Err(_) => None,
        };
        let listed = before.clone().unwrap_or_default();
        let new: Vec<String> = rcpts
            .iter()
            .filter(|r| !listed.contains(r))
            .cloned()
            .collect();
        if new.is_empty() {
            return true;
        }
        let mut all = listed;
        all.extend(new.iter().cloned());
        let recorded =
            fs::write(&marker, serde_json::to_vec(&all).unwrap_or_default()).and_then(|()| {
                try_jlog(
                    &self.exceptions_log(),
                    serde_json::json!({"fp": fp, "evidence": "recipients_dropped",
                        "rcpts": new, "reason": reason}),
                )
            });
        if let Err(e) = recorded {
            // Back to what was recorded before, so the next pass tries again.
            let _ = match &before {
                Some(b) => fs::write(&marker, serde_json::to_vec(b).unwrap_or_default()),
                None => fs::remove_file(&marker),
            };
            log(
                "deliver",
                &format!("{fp}: dropped recipients not recorded ({e}); hand-off waits"),
            );
            return false;
        }
        log(
            "deliver",
            &format!("{fp}: will not hand over for {} ({reason})", new.join(",")),
        );
        true
    }

    /// The recipients `delivered/<fp>.<marker>` says were recorded as left
    /// out (empty when there is none, or it is from an older version).
    fn left_out_listed(&self, fp: &str, marker: &str) -> Vec<String> {
        fs::read(self.delivered().join(format!("{fp}.{marker}")))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Owner ruling Q75 (station #725): split `rcpts` into those handed
    /// over and those whose account on this Station has left it (its
    /// departure time has passed and no restore removed it). Without
    /// `--state-db` nobody is left out. An error: the departures cannot be
    /// read.
    ///
    /// A recipient this item already recorded as left out (`recorded`)
    /// stays left out, even after a restore: the record stays true, and
    /// mail left out while the account was away is not brought back.
    fn departed_split(
        &self,
        rcpts: Vec<String>,
        recorded: &[String],
    ) -> Result<(Vec<String>, Vec<String>), String> {
        let Some(db) = &self.departures_db else {
            return Ok((rcpts, Vec::new()));
        };
        let account = |r: &String| recipient_account(r, &self.policy.local);
        let accounts: BTreeSet<String> = rcpts.iter().filter_map(account).collect();
        if accounts.is_empty() {
            return Ok((rcpts, Vec::new()));
        }
        let gone = departed_among(db, &accounts, oceanmail_station::now_unix())
            .map_err(|e| e.to_string())?;
        Ok(rcpts
            .into_iter()
            .partition(|r| !recorded.contains(r) && account(r).is_none_or(|a| !gone.contains(&a))))
    }

    /// As `set_aside`, with more fields for the record (station #134: the
    /// addresses a policy decision was about).
    fn set_aside_with(&self, fp: &str, reason: &str, mut rec: serde_json::Value) {
        log("deliver", &format!("{fp}: {reason}; set aside"));
        let rejected = self.delivered().join(format!("{fp}.rejected"));
        if let Err(e) = fs::write(&rejected, format!("{reason}\n")) {
            log(
                "deliver",
                &format!("{fp}: cannot write set-aside marker ({e}); will retry"),
            );
            return;
        }
        rec["fp"] = serde_json::json!(fp);
        rec["evidence"] = serde_json::json!("set_aside");
        rec["reason"] = serde_json::json!(reason);
        let recorded = try_jlog(&self.exceptions_log(), rec);
        if recorded.is_err() {
            // Without the marker the item is checked, and still not handed
            // over, on the next pass. If the marker cannot be removed
            // either, the item stays set aside without a record.
            if let Err(e) = fs::remove_file(&rejected) {
                log(
                    "deliver",
                    &format!("{fp}: set aside but not recorded; marker stays ({e})"),
                );
            }
        }
    }

    /// Station #134: remember which peer handed over each item it got
    /// custody for, in `delivered/<fp>.from` (one peer name per line), so
    /// the delivery policy can apply that peer's sender rule. `peer` is the
    /// link-level name, the one `out/PEER` is keyed by. It is not
    /// authenticated.
    fn note_givers(&self, peer: &str, given: &[session::CustodyEvent]) {
        for e in given.iter().filter(|e| e.status == session_stored()) {
            if self.delivered().join(&e.fp).exists() {
                continue; // handed over long ago; a repeat custody slip
            }
            let path = self.delivered().join(format!("{}.from", e.fp));
            let seen = fs::read_to_string(&path).unwrap_or_default();
            if seen.lines().any(|l| l == peer) {
                continue;
            }
            let res = fs::create_dir_all(self.delivered())
                .and_then(|()| fs::write(&path, format!("{seen}{peer}\n")));
            if let Err(e2) = res {
                log(
                    "station",
                    &format!("{}: cannot record sending peer ({e2})", e.fp),
                );
            }
        }
    }

    /// Station #187: remember that `peer` offered an item we are about to
    /// want, and its offered size, in `delivered/<fp>.offered` ("PEER SIZE"
    /// per line), so a partial item counts at its offered size and for its
    /// peer until it completes. Written only for items that are wanted, by
    /// `Admission::finish` once the session may commit (station #377).
    fn note_offer(&self, fp: &str, peer: &str, size: u64) {
        let path = self.delivered().join(format!("{fp}.offered"));
        let line = format!("{peer} {size}");
        let seen = fs::read_to_string(&path).unwrap_or_default();
        if seen.lines().any(|l| l == line) {
            return;
        }
        let res = fs::create_dir_all(self.delivered())
            .and_then(|()| fs::write(&path, format!("{seen}{line}\n")));
        if let Err(e) = res {
            log("station", &format!("{fp}: cannot record offer ({e})"));
        }
    }

    /// Station #574: remove `delivered/<fp>.offered` records that no
    /// longer count for anything. `held_inbound` reads them only for an item
    /// still held in `SPOOL/in` and not handed to Postfix, so a record goes
    /// once its item has a `delivered/<fp>` marker, or once `SPOOL/in` holds
    /// neither `<fp>.part` nor `<fp>`. A resumable partial and a complete
    /// item not yet handed over keep theirs. Returns how many were removed;
    /// the count and each failure are logged.
    fn sweep_offer_metadata(&self, store: &ItemStore) -> usize {
        let Ok(entries) = fs::read_dir(self.delivered()) else {
            return 0; // nothing recorded yet
        };
        // Station #658: an OMail object held in the object store is not
        // handed over yet, marker or not, so its peers keep counting.
        let in_objects = match self.objects.as_ref().map(ObjectStore::held_fps) {
            None => BTreeSet::new(),
            Some(Ok(fps)) => fps,
            Some(Err(err)) => {
                log("station", &format!("offer records kept: objects: {err}"));
                return 0;
            }
        };
        let mut removed = 0usize;
        for e in entries.filter_map(|e| e.ok()) {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(fp) = name.strip_suffix(".offered") else {
                continue;
            };
            if fp.len() != 32 || !fp.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                continue;
            }
            // The `.part` first: the store renames `.part` to `<fp>` when the
            // item completes, so checked in this order an item mid-rename is
            // always seen in one of the two places. Only "not found" counts
            // as gone: if `SPOOL/in` cannot be read, the record stays (#582
            // review), since losing it would undercount a surviving partial.
            let in_store = |n: &str| match fs::symlink_metadata(store.dir().join(n)) {
                Ok(m) => Some(m.is_file()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(false),
                Err(_) => None,
            };
            if in_objects.contains(fp) {
                continue;
            }
            let delivered = self.delivered().join(fp).exists();
            if !delivered {
                match (in_store(&format!("{fp}.part")), in_store(fp)) {
                    (Some(false), Some(false)) => {}
                    _ => continue, // held, or the store cannot be read
                }
            }
            match fs::remove_file(e.path()) {
                Ok(()) => removed += 1,
                Err(err) => log(
                    "station",
                    &format!("offer record {}: {err}", e.path().display()),
                ),
            }
        }
        if removed > 0 {
            log(
                "station",
                &format!("removed {removed} offer record(s) of items no longer held"),
            );
        }
        removed
    }

    /// The (peer, offered size) pairs recorded by `note_offer`.
    fn offers(&self, fp: &str) -> Vec<(String, u64)> {
        fs::read_to_string(self.delivered().join(format!("{fp}.offered")))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (p, n) = l.rsplit_once(' ')?;
                Some((p.to_string(), n.parse().ok()?))
            })
            .collect()
    }

    /// Station #187: inbound items refused for a limit, with the reason.
    fn refused_log(&self) -> PathBuf {
        self.state().join("inbound-refused.jsonl")
    }

    /// The peers recorded by `note_givers` for an item.
    fn givers(&self, fp: &str) -> Vec<String> {
        fs::read_to_string(self.delivered().join(format!("{fp}.from")))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    /// Record a hand-off that failed (`handoff_failed`) or whose outcome is
    /// unknown (`handoff_in_doubt`), once per distinct error. The errors
    /// already recorded for the item are kept in `delivered/<fp>.failed`, so
    /// a Postfix outage or a restart does not add a record on every pass.
    /// After `MAX_HANDOFF_ERRORS` distinct errors, further failures are
    /// logged only; an in-doubt outcome is always recorded. Returns whether
    /// the error is in the log, from this call or an earlier one.
    fn record_handoff_error(&self, fp: &str, evidence: &str, error: &str) -> bool {
        let error = error.replace(['\n', '\r'], " ");
        let marker = self.delivered().join(format!("{fp}.failed"));
        let seen = match fs::read_to_string(&marker) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                log(
                    "deliver",
                    &format!("{fp}: cannot read failure marker ({e}); not recorded"),
                );
                return false;
            }
        };
        if seen.lines().any(|l| l == error) {
            return true;
        }
        if evidence == "handoff_failed" && seen.lines().count() >= MAX_HANDOFF_ERRORS {
            return false;
        }
        // Marker first: if it cannot be written, nothing is recorded, so a
        // full disk cannot turn into one record per pass.
        if let Err(e) = fs::write(&marker, format!("{seen}{error}\n")) {
            log(
                "deliver",
                &format!("{fp}: cannot write failure marker ({e}); not recorded"),
            );
            return false;
        }
        let recorded = try_jlog(
            &self.exceptions_log(),
            serde_json::json!({"fp": fp, "evidence": evidence, "error": error}),
        );
        if recorded.is_err() {
            // Take the error back out of the marker so the next failing
            // pass records it. Removing the marker also works on a full
            // disk; the errors it held may then be recorded a second time.
            let restored = if seen.is_empty() {
                fs::remove_file(&marker)
            } else {
                fs::write(&marker, &seen).or_else(|_| fs::remove_file(&marker))
            };
            if let Err(e) = restored {
                log(
                    "deliver",
                    &format!("{fp}: failure not recorded; marker stays ({e})"),
                );
            }
        }
        recorded.is_ok()
    }

    /// Write the `handed_to_postfix` record an item is owed and turn its
    /// `delivered/<fp>.handed` marker into the done marker. If the record
    /// cannot be written, the marker stays and the next pass tries again
    /// without handing the item over a second time. A crash between the
    /// record and the done marker writes the record twice.
    ///
    /// `handed_at` is when the hand-off began: the time of the durable
    /// `.pending` marker, written just before sendmail and kept by the rename
    /// to `.handed`. A record written on a later pass keeps that time, so
    /// relay retention can still tie Postfix's onward copy to this hand-off
    /// (Codex P2 on #624). `ts` stays the time the record was written.
    fn record_handed(&self, fp: &str, sender: &str, rcpts: &[String], msg: &[u8]) {
        let mut rec = serde_json::json!({"fp": fp, "sender": sender, "rcpts": rcpts,
                                         "evidence": "handed_to_postfix"});
        if let Some(at) = fs::metadata(self.delivered().join(format!("{fp}.handed")))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        {
            rec["handed_at"] = serde_json::json!((at.as_millis() as f64) / 1000.0);
        }
        let recorded = try_jlog(
            &self.state().join("handed-to-postfix.jsonl"),
            with_message_id(rec, message_id(msg)),
        );
        if recorded.is_err() {
            log(
                "deliver",
                &format!("{fp}: handed to Postfix but not recorded; record waits"),
            );
            return;
        }
        log(
            "deliver",
            &format!(
                "{fp}: handed_to_postfix from {sender} to {}",
                rcpts.join(",")
            ),
        );
        let handed = self.delivered().join(format!("{fp}.handed"));
        let finished = fs::rename(&handed, self.delivered().join(fp))
            .and_then(|()| fs::File::open(self.delivered())?.sync_all());
        if let Err(e) = finished {
            log(
                "deliver",
                &format!("{fp}: recorded but marker failed ({e}); may be recorded again"),
            );
        }
        // The item is through; its failure history is in the log.
        match fs::remove_file(self.delivered().join(format!("{fp}.failed"))) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => log(
                "deliver",
                &format!("{fp}: cannot remove failure marker ({e})"),
            ),
            _ => {}
        }
    }

    /// Station #658 (slice 3 of #210, lab): take one inbound OMail object
    /// into the object store: verify and unpack it, apply the delivery
    /// policy, and hold the message for delivery. An object that fails any
    /// step is set aside with its reason. `delivered/<fp>` says it is held
    /// or was a duplicate; `SPOOL/state/objects.jsonl` says which.
    fn take_object(&self, fp: &str, data: &[u8]) {
        let Some(objects) = &self.objects else {
            self.set_aside(fp, "OMail object, and this Station has no OMail keys");
            return;
        };
        let mail = match objects.verify(data) {
            Ok(mail) => mail,
            Err(e) if e.retry() => {
                log("deliver", &format!("{fp}: {e}; will retry"));
                return;
            }
            Err(e) => {
                self.set_aside(fp, &e.to_string());
                return;
            }
        };
        let givers = self.givers(fp);
        if let Err(reason) = self.policy.sender_ok(&mail.from, &givers) {
            self.set_aside_with(
                fp,
                reason,
                serde_json::json!({"sender": mail.from, "peers": givers, "msg_id": mail.msg_id}),
            );
            return;
        }
        // The other recipients are the Wharf's to serve (OMail object spec
        // §5), so leaving them out here is not a drop to record.
        let ours: Vec<String> = mail
            .rcpts
            .iter()
            .filter(|r| self.policy.has_local_rcpt(std::slice::from_ref(r)))
            .cloned()
            .collect();
        if ours.is_empty() {
            self.set_aside_with(
                fp,
                "no recipient on this Station",
                serde_json::json!({"rcpts": mail.rcpts, "msg_id": mail.msg_id}),
            );
            return;
        }
        // Owner ruling Q75, as for the Postfix path below.
        let recorded = self.left_out_listed(fp, "departed");
        let (rcpts, departed) = match self.departed_split(ours, &recorded) {
            Ok(split) => split,
            Err(e) => {
                log(
                    "deliver",
                    &format!("{fp}: cannot read departures ({e}); item waits"),
                );
                return;
            }
        };
        if rcpts.is_empty() {
            self.set_aside_with(fp, DEPARTED_REASON, serde_json::json!({"rcpts": departed}));
            return;
        }
        if !departed.is_empty() && !self.record_left_out(fp, "departed", &departed, DEPARTED_REASON)
        {
            return;
        }
        let mut rec = serde_json::json!({"fp": fp, "msg_id": mail.msg_id, "signer": mail.signer});
        match objects.hold(fp, &mail, &rcpts) {
            Ok(Outcome::Held(rcpts) | Outcome::Already(rcpts)) => {
                rec["evidence"] = serde_json::json!("held");
                rec["rcpts"] = serde_json::json!(rcpts);
            }
            Ok(Outcome::Duplicate(of)) => {
                rec["evidence"] = serde_json::json!("duplicate");
                rec["held_fp"] = serde_json::json!(of);
            }
            Err(e) => {
                log("deliver", &format!("{fp}: cannot hold ({e}); will retry"));
                return;
            }
        }
        let evidence = rec["evidence"].clone();
        // The record comes before the marker: without either, the next pass
        // finds the held file again and writes them.
        let done = try_jlog(&self.state().join("objects.jsonl"), rec)
            .and_then(|()| write_synced(&self.delivered().join(fp), &self.delivered(), b""));
        match done {
            Ok(()) => log(
                "deliver",
                &format!("{fp}: OMail object {}", evidence.as_str().unwrap_or("?")),
            ),
            Err(e) => log("deliver", &format!("{fp}: not recorded ({e}); will retry")),
        }
    }

    /// Hand every received item not yet handed over to Postfix. A marker
    /// file per fingerprint keeps the item in the store (so a re-offer is
    /// answered "already stored" instead of delivering twice).
    ///
    /// Station #134: the delivery policy is applied before the hand-off. An
    /// item whose sender the sending peer may not send for, or with no
    /// accepted recipient, is set aside. Recipients that are not accepted
    /// are left out of the hand-off and recorded.
    async fn deliver_pending(&self, store: &ItemStore) {
        use std::sync::atomic::Ordering;
        // Station #574: on every pass, the start-up one included, so offer
        // records of items handed over or gone do not pile up.
        self.sweep_offer_metadata(store);
        if self.policy.accepts_nothing() {
            // Nothing could be handed over, and setting every item aside
            // for what is most likely a missing setting would be hard to
            // undo. Hold them instead: they stay in the store untouched.
            if !self.held_logged.swap(true, Ordering::Relaxed) {
                log(
                    "deliver",
                    "no local mail domain and no accepted recipient domain: inbound items \
                     are held, nothing is handed to Postfix (see --local-domains)",
                );
            }
            return;
        }
        let fps = match store.complete_fingerprints() {
            Ok(x) => x,
            Err(e) => {
                log("deliver", &format!("store: {e}"));
                return;
            }
        };
        if let Err(e) = fs::create_dir_all(self.delivered()) {
            log(
                "deliver",
                &format!("cannot create {} ({e})", self.delivered().display()),
            );
            return;
        }
        // Markers are checked before any payload is read, so the cost per
        // pass is one directory listing plus the pending items only.
        for fp_bytes in fps {
            // Station #289: no new hand-off once a stop is requested, in the
            // start-up, in-session and post-session passes alike. What is
            // left is handed over by the next start.
            if let Some(why) = self.stop.as_ref().and_then(Stop::reason) {
                log(
                    "deliver",
                    &format!("stopping on {why}: remaining hand-offs wait for the next start"),
                );
                return;
            }
            let fp = hex(&fp_bytes);
            let done = self.delivered().join(&fp);
            let rejected = self.delivered().join(format!("{fp}.rejected"));
            if done.exists() || rejected.exists() {
                continue;
            }
            // Handed to Postfix on an earlier pass, record still owed: the
            // item is never handed over or set aside again, whatever the
            // store says now.
            let handed = self.delivered().join(format!("{fp}.handed"));
            if handed.exists() {
                // The record names the stored item's sender, recipients and
                // Message-ID, so it is built only from bytes that still match
                // the fingerprint. Otherwise the record stays owed: no
                // metadata from altered bytes, and no second hand-off.
                let checked = store.read_complete(&fp_bytes).and_then(|d| {
                    if oceanmail_station::ocp::wire::fingerprint(&d) == fp_bytes {
                        Ok(d)
                    } else {
                        Err(std::io::Error::other(
                            "stored bytes no longer match the fingerprint",
                        ))
                    }
                });
                // The record lists the recipients handed over, as the marker
                // wrote them before the hand-off (station #725). A marker
                // from before that lists none: then, as before, the
                // recipients the delivery policy accepts now (station #134).
                let listed = fs::read(&handed)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok())
                    .filter(|r| !r.is_empty());
                match checked.map(|d| {
                    parse_mail_item(&d).map(|(s, r, m)| {
                        let r: Vec<String> = listed.unwrap_or_else(|| {
                            r.into_iter().filter(|x| self.policy.rcpt_ok(x)).collect()
                        });
                        self.record_handed(&fp, &s, &r, &m)
                    })
                }) {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => log("deliver", &format!("{fp}: handed, not recorded: {e}")),
                    Err(e) => log("deliver", &format!("{fp}: handed, not recorded: {e}")),
                }
                continue;
            }
            // A pending marker without a done marker: an earlier hand-off
            // started and its outcome was never recorded (crash or lost
            // marker). Postfix may already hold the message. That is
            // recorded first, before any check below can set the item
            // aside, so an item Postfix may hold never ends as `set_aside`
            // only (station #218 item 1).
            let pending = self.delivered().join(format!("{fp}.pending"));
            if pending.exists() {
                let recorded = try_jlog(
                    &self.exceptions_log(),
                    serde_json::json!({"fp": fp, "evidence": "handoff_in_doubt"}),
                );
                if recorded.is_err() {
                    // The marker is the only trace of the earlier attempt.
                    // Wait for the log before anything can consume it.
                    log(
                        "deliver",
                        &format!("{fp}: in doubt but not recorded; item waits"),
                    );
                    continue;
                }
                log("deliver", &format!("{fp}: earlier hand-off in doubt"));
                // The record is synced, so the marker has done its job.
                // Taking it away keeps a pass that does not hand the item
                // over from recording it again. If it cannot be removed,
                // the next pass records the item once more, which claims
                // no more than the truth.
                if let Err(e) = fs::remove_file(&pending) {
                    log(
                        "deliver",
                        &format!("{fp}: cannot remove progress marker ({e})"),
                    );
                }
            }
            let data = match store.read_complete(&fp_bytes) {
                Ok(d) if oceanmail_station::ocp::wire::fingerprint(&d) == fp_bytes => d,
                Ok(_) => {
                    self.set_aside(&fp, "fingerprint mismatch");
                    continue;
                }
                Err(e) => {
                    log("deliver", &format!("{fp}: {e}"));
                    continue;
                }
            };
            // Station #658: an OMail object goes to the object store, never to
            // Postfix.
            if object_store::is_object(&data) {
                self.take_object(&fp, &data);
                continue;
            }
            let (sender, all_rcpts, msg) = match parse_mail_item(&data) {
                Ok(x) => x,
                Err(MailItemError::Retry(e)) => {
                    log("deliver", &format!("{fp}: {e}; will retry"));
                    continue;
                }
                Err(e) => {
                    self.set_aside(&fp, &format!("not a mail item ({e})"));
                    continue;
                }
            };
            let givers = self.givers(&fp);
            if let Err(reason) = self.policy.sender_ok(&sender, &givers) {
                self.set_aside_with(
                    &fp,
                    reason,
                    serde_json::json!({"sender": sender, "peers": givers}),
                );
                continue;
            }
            let (rcpts, dropped): (Vec<String>, Vec<String>) =
                all_rcpts.into_iter().partition(|r| self.policy.rcpt_ok(r));
            if rcpts.is_empty() {
                self.set_aside_with(
                    &fp,
                    "no accepted recipient",
                    serde_json::json!({"rcpts": dropped}),
                );
                continue;
            }
            // Recipients left out are recorded once, before the hand-off, so
            // the record cannot be lost after it. `delivered/<fp>.dropped`
            // says it is written; without the record nothing is handed over.
            if !dropped.is_empty()
                && !self.record_left_out(&fp, "dropped", &dropped, "recipient domain not accepted")
            {
                continue;
            }
            // Record intent first, durably (station #218 item 2): if
            // progress cannot be recorded, hand nothing to Postfix (no
            // repeated copies on every pass), and a power cut after the
            // hand-off must not lose the marker that says it may have
            // happened.
            // Owner ruling Q75 (station #725): no new mail aboard for an
            // account that has left this Station. Its recipients are left
            // out and recorded; the Server keeps the mail. If the departures
            // cannot be read, nothing is handed over or dropped: the item
            // waits for the next pass.
            let recorded = self.left_out_listed(&fp, "departed");
            let (rcpts, departed) = match self.departed_split(rcpts, &recorded) {
                Ok(split) => split,
                Err(e) => {
                    log(
                        "deliver",
                        &format!("{fp}: cannot read departures ({e}); item waits"),
                    );
                    continue;
                }
            };
            if rcpts.is_empty() {
                self.set_aside_with(&fp, DEPARTED_REASON, serde_json::json!({"rcpts": departed}));
                continue;
            }
            if !departed.is_empty()
                && !self.record_left_out(&fp, "departed", &departed, DEPARTED_REASON)
            {
                continue;
            }
            // The marker lists the recipients handed over, for the record
            // owed if the process ends before it is written.
            let listed = serde_json::to_vec(&rcpts).unwrap_or_default();
            if let Err(e) = write_synced(&pending, &self.delivered(), &listed) {
                log(
                    "deliver",
                    &format!("cannot record delivery progress ({e}); hand-offs paused"),
                );
                return;
            }
            match self.sendmail_until_stopped(&sender, &rcpts, &msg).await {
                Ok(()) => {
                    // Durable before it counts: a lost marker after a power
                    // cut would hand the same message to Postfix again. The
                    // rename needs no disk space; the record that follows
                    // does, and is owed until it is written.
                    let marked = fs::rename(&pending, &handed)
                        .and_then(|()| fs::File::open(self.delivered())?.sync_all());
                    if let Err(e) = marked {
                        log(
                            "deliver",
                            &format!(
                                "{fp}: handed to Postfix but marker failed ({e}); hand-offs paused"
                            ),
                        );
                        return;
                    }
                    self.record_handed(&fp, &sender, &rcpts, &msg);
                }
                Err(SendError::Refused(e)) => {
                    log("deliver", &format!("{fp}: sendmail: {e}; will retry"));
                    self.record_handoff_error(&fp, "handoff_failed", &e);
                    // Postfix did not take the message, so this attempt is
                    // not in doubt and its marker goes, even when the record
                    // could not be written (the next failing pass writes it).
                    // If the marker cannot be removed, the next pass reports
                    // the item as in doubt, which claims less.
                    if let Err(e) = fs::remove_file(&pending) {
                        log(
                            "deliver",
                            &format!("{fp}: cannot remove progress marker ({e})"),
                        );
                    }
                }
                Err(SendError::InDoubt(e)) => {
                    log(
                        "deliver",
                        &format!("{fp}: sendmail: {e}; outcome unknown; will retry"),
                    );
                    // Postfix may hold the message. The marker goes only
                    // once that is in the log; otherwise the next pass finds
                    // it and records the item as in doubt before it retries.
                    if !self.record_handoff_error(&fp, "handoff_in_doubt", &e) {
                        continue;
                    }
                    if let Err(e) = fs::remove_file(&pending) {
                        log(
                            "deliver",
                            &format!("{fp}: cannot remove progress marker ({e})"),
                        );
                    }
                }
            }
        }
    }

    /// `sendmail`, abandoned when a stop is requested and its grace runs
    /// out (station #289). Abandoning drops the run, which kills the child
    /// (`kill_on_drop`); Postfix may already have queued the message, so the
    /// outcome is unknown and the item is recorded as in doubt.
    async fn sendmail_until_stopped(
        &self,
        sender: &str,
        rcpts: &[String],
        msg: &[u8],
    ) -> Result<(), SendError> {
        let Some(stop) = &self.stop else {
            return self.sendmail(sender, rcpts, msg).await;
        };
        let mut stop = stop.clone();
        let grace_over = async move {
            stop.requested().await;
            tokio::time::sleep(stop.remaining()).await;
        };
        tokio::select! {
            r = self.sendmail(sender, rcpts, msg) => r,
            () = grace_over => Err(SendError::InDoubt(
                "stopping: abandoned when the stop grace ran out".into(),
            )),
        }
    }

    async fn sendmail(&self, sender: &str, rcpts: &[String], msg: &[u8]) -> Result<(), SendError> {
        use tokio::io::AsyncWriteExt;
        let mut child = tokio::process::Command::new(&self.sendmail)
            .arg("-oi")
            .arg("-f")
            .arg(sender)
            .args(rcpts)
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| SendError::Refused(e.to_string()))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| SendError::Refused("no stdin".into()))?;
        let msg = msg.to_vec();
        // Only an exit code says what `sendmail` did. Without one (a
        // failed wait, or the timeout, after which the child is killed, or
        // a signal) Postfix may have queued the message: outcome unknown.
        // A failed write is not an outcome yet: `sendmail` may have closed
        // stdin to refuse the message, so stdin is dropped and its exit
        // status decides (station #218 item 3).
        let run = async move {
            let written = stdin.write_all(&msg).await;
            drop(stdin);
            let st = child
                .wait()
                .await
                .map_err(|e| SendError::InDoubt(format!("wait: {e}")))?;
            Ok::<_, SendError>((written, st))
        };
        match tokio::time::timeout(self.sendmail_timeout, run).await {
            Err(_) => Err(SendError::InDoubt("timed out".into())),
            Ok(Err(e)) => Err(e),
            // Killed by a signal: it may have queued the message first.
            Ok(Ok((_, st))) if st.code().is_none() => Err(SendError::InDoubt(format!("{st}"))),
            Ok(Ok((Ok(()), st))) if st.success() => Ok(()),
            // Success without taking the whole message: it may have queued
            // part of it. Claim nothing.
            Ok(Ok((Err(e), st))) if st.success() => {
                Err(SendError::InDoubt(format!("write: {e}; then {st}")))
            }
            Ok(Ok((Ok(()), st))) => Err(SendError::Refused(format!("exit {st}"))),
            Ok(Ok((Err(e), st))) => Err(SendError::Refused(format!("exit {st} (write: {e})"))),
        }
    }
}

// --- Station #187: inbound spool limits ------------------------------------------------------

/// Limits on what the Station holds inbound, checked before each WANT on
/// both the answered (responder) and the pulled (caller) path. An item over
/// any limit gets CUSTODY 2, is not wanted, and has nothing written for it.
/// `0` turns a limit off. Nothing already held is ever deleted to make room.
///
/// "Held" means items in `SPOOL/in` not yet handed to Postfix: complete
/// items without a `delivered/<fp>` marker (set-aside items included, they
/// stay), plus partial items at their offered size (station #124: a resume
/// cannot push the store past a limit). Items already handed over still use
/// disk until retention (#117) removes them; the free-space floor covers
/// that. Per-peer counts use the link-level peer name that offered the item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InboundLimits {
    peer_items: u64,
    peer_bytes: u64,
    total_items: u64,
    total_bytes: u64,
    /// Refuse an item when storing it would leave less than this free on
    /// the file system that holds `SPOOL/in`.
    min_free_bytes: u64,
    /// Station #211 (gate STO-7, OMail object spec §7 "Storage"): bytes of
    /// relay mail held, from all peers. Relay mail is an item with no
    /// recipient in this Station's local domains; it is known only once the
    /// item is complete, so [`Admission::check`] applies this share, not
    /// [`Admission::admit`]. Below `total_bytes`, local mail always keeps
    /// at least `total_bytes - relay_bytes` that relay mail cannot fill.
    relay_bytes: u64,
}

const MIB: u64 = 1 << 20;

impl InboundLimits {
    /// Conservative defaults (station #187 AC1). At HF data rates even the
    /// per-peer byte limit is many hours of airtime, so they bind only when
    /// hand-off to Postfix has stalled or a peer floods the Station.
    const DEFAULT: Self = Self {
        peer_items: 500,
        peer_bytes: 64 * MIB,
        total_items: 2000,
        total_bytes: 256 * MIB,
        min_free_bytes: 256 * MIB,
        // Spec §7: mail space about 2x a month's sendable volume, the relay
        // cap about 1x or 0.5x that. `total_bytes` stands for the 2x, so 1x
        // is half of it. OPEN-12 (d), setting or fixed value, is open: a
        // setting with the 1x default until the owner decides.
        relay_bytes: 128 * MIB,
    };

    #[cfg(test)]
    const OFF: Self = Self {
        peer_items: 0,
        peer_bytes: 0,
        total_items: 0,
        total_bytes: 0,
        min_free_bytes: 0,
        relay_bytes: 0,
    };

    fn from_args(a: &Args) -> Result<Self, String> {
        let d = Self::DEFAULT;
        Self {
            peer_items: a.num("max-peer-items", d.peer_items)?,
            peer_bytes: a.num("max-peer-bytes", d.peer_bytes)?,
            total_items: a.num("max-total-items", d.total_items)?,
            total_bytes: a.num("max-total-bytes", d.total_bytes)?,
            min_free_bytes: a.num("min-free-bytes", d.min_free_bytes)?,
            relay_bytes: a.num("max-relay-bytes", d.relay_bytes)?,
        }
        .checked()
    }

    /// A relay share as large as the whole store would let relay mail
    /// crowd out local mail (spec §7), so start-up refuses it.
    fn checked(self) -> Result<Self, String> {
        if self.total_bytes > 0 && self.relay_bytes >= self.total_bytes {
            return Err(format!(
                "--max-relay-bytes {} must be below --max-total-bytes {}, so local mail \
                 keeps a share relay mail cannot fill (0 turns the relay share off)",
                self.relay_bytes, self.total_bytes
            ));
        }
        Ok(self)
    }

    fn is_off(&self) -> bool {
        *self
            == Self {
                peer_items: 0,
                peer_bytes: 0,
                total_items: 0,
                total_bytes: 0,
                min_free_bytes: 0,
                relay_bytes: 0,
            }
    }
}

/// One held item, as the limits count it.
struct HeldItem {
    /// Bytes counted: the file size of a complete item, the offered size of
    /// a partial one (its bytes so far when no offer was recorded).
    bytes: u64,
    /// Peers that offered it or gave custody of it.
    peers: BTreeSet<String>,
    /// The item is complete in the store (not only a `.part`).
    complete: bool,
}

/// What `SPOOL/in` holds inbound, by fingerprint.
fn held_inbound(spool: &Spool, store: &ItemStore) -> std::io::Result<HashMap<String, HeldItem>> {
    let mut held = HashMap::new();
    // Station #658: an OMail object whose message is held in the object
    // store has its `delivered/` marker, but is not handed over yet, so it
    // still counts until its held file is gone.
    let in_objects = match &spool.objects {
        Some(objects) => objects.held_fps()?,
        None => BTreeSet::new(),
    };
    for entry in fs::read_dir(store.dir())? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let (fp, partial) = match name.strip_suffix(".part") {
            Some(fp) => (fp.to_string(), true),
            None => (name.clone(), false),
        };
        if fp.len() != 32 || !fp.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            continue; // `.meta` sidecars, temp files
        }
        if !entry.file_type()?.is_file() {
            continue;
        }
        if !partial && spool.delivered().join(&fp).exists() && !in_objects.contains(&fp) {
            continue; // handed to Postfix: no longer held for delivery
        }
        let len = entry.metadata()?.len();
        let offers = spool.offers(&fp);
        let bytes = match (partial, offers.iter().map(|(_, s)| *s).max()) {
            (true, Some(offered)) => offered.max(len),
            _ => len,
        };
        let mut peers: BTreeSet<String> = offers.into_iter().map(|(p, _)| p).collect();
        peers.extend(spool.givers(&fp));
        let it = held.entry(fp).or_insert(HeldItem {
            bytes: 0,
            peers: BTreeSet::new(),
            complete: false,
        });
        // A complete item and a stale `.part` of it count once.
        it.bytes = it.bytes.max(bytes);
        it.peers.extend(peers);
        it.complete |= !partial;
    }
    Ok(held)
}

/// Free bytes for an unprivileged writer on the file system holding `dir`.
fn free_bytes(dir: &Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `st` is a valid
    // out-pointer for the duration of the call.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)] // the field types differ by platform
    Ok((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

/// Held items by fingerprint, and free bytes left for `SPOOL/in`.
type HeldView = (HashMap<String, HeldItem>, u64);

/// The running state of one session's admission checks.
struct AdmitState {
    /// `None` until the first check (a session offered nothing new reads
    /// nothing); `Err` when the store or free space could not be read.
    view: Option<Result<HeldView, String>>,
    /// Admitted items (fingerprint, offered size), written by
    /// [`Admission::finish`] as `delivered/<fp>.offered`.
    offered: Vec<(String, u64)>,
    refused: Vec<(String, u64, String)>,
    /// Station #211: relay bytes held, read on the first relay item this
    /// session checks and raised by each relay item it takes; `Err` when
    /// the store could not be read.
    relay_held: Option<Result<u64, String>>,
    /// Station #525: the relay items refused for the relay share before
    /// (`state/relay-refused.json`), read on the first offer this session
    /// checks while the share is on.
    remembered: Option<BTreeSet<String>>,
}

/// Bytes of relay mail the Station holds (station #211), where it sits:
///
/// - inbound in `SPOOL/in`: complete items not yet handed to Postfix whose
///   recipients are all outside the local domains, except `skip`. A partial
///   item is not counted, since its recipients are not known yet; it is
///   checked when it completes.
/// - queued onward in `SPOOL/out/PEER`: items Postfix handed back to the
///   `ocp` transport for the next hop, with no local recipient and a sender
///   outside the local domains. Mail written on this Station (local
///   sender) is local mail, never relay.
/// - kept in `SPOOL/sent/PEER` after custody went onward, until relay
///   retention deletes them (#117): the onward copies of relay hand-offs
///   only ([`scan_sent_relay`], station #664).
///
/// An item that cannot be parsed is not relay mail: it can never be passed
/// on. An item that can't be classified now (the decoder ran out of memory)
/// counts as relay mail until a later pass reads it (station #561), so the
/// cap holds whatever it turns out to be; it is not kept in
/// [`RELAY_CLASSES`].
///
/// Station #520: each item is read and parsed once per process. Its class
/// is kept in [`RELAY_CLASSES`], so a later check lists the directories but
/// reads only items it has not seen.
fn held_relay_bytes(spool: &Spool, store: &ItemStore, skip: &str) -> std::io::Result<u64> {
    held_relay_scan(spool, store, skip).map(|(sum, _)| sum)
}

/// An item's size and whether it is relay mail, for the relay share.
type RelayClass = (u64, bool);

/// The classes of the items each spool held at its last relay share scan,
/// with the local domains they were judged under (station #520). An item
/// does not change once it is complete: `SPOOL/in/<fp>` is named by its
/// fingerprint, and `SPOOL/out/PEER/NAME` appears only by rename when it is
/// written in full. So a class never goes stale while the local domains stay
/// the same. Each scan keeps only the items it saw, so the cache never holds
/// more than the store.
type RelayClasses = BTreeMap<PathBuf, (BTreeSet<String>, HashMap<PathBuf, RelayClass>)>;
static RELAY_CLASSES: std::sync::Mutex<RelayClasses> = std::sync::Mutex::new(BTreeMap::new());

/// As [`held_relay_bytes`], with the number of items read and parsed (not
/// known from an earlier scan).
fn held_relay_scan(spool: &Spool, store: &ItemStore, skip: &str) -> std::io::Result<(u64, usize)> {
    // A copy, so concurrent sessions don't wait on each other's scan.
    let known = RELAY_CLASSES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&spool.root)
        .filter(|(local, _)| *local == spool.policy.local)
        .map(|(_, m)| m.clone())
        .unwrap_or_default();
    let mut seen = HashMap::new();
    let mut parsed = 0;
    let sum = scan_relay(spool, store, skip, &known, &mut seen, &mut parsed)?;
    RELAY_CLASSES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(spool.root.clone(), (spool.policy.local.clone(), seen));
    Ok((sum, parsed))
}

fn scan_relay(
    spool: &Spool,
    store: &ItemStore,
    skip: &str,
    known: &HashMap<PathBuf, RelayClass>,
    seen: &mut HashMap<PathBuf, RelayClass>,
    parsed: &mut usize,
) -> std::io::Result<u64> {
    let mut sum = 0;
    for (fp, it) in held_inbound(spool, store)? {
        if !it.complete {
            continue;
        }
        let path = store.dir().join(&fp);
        if fp == skip {
            if let Some(c) = known.get(&path) {
                seen.insert(path, *c);
            }
            continue;
        }
        let relay = match known.get(&path) {
            Some(&(_, relay)) => relay,
            None => {
                let data = match fs::read(&path) {
                    Ok(d) => d,
                    // Handed over and removed since the listing.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
                *parsed += 1;
                match accounted_envelope(parse_mail_item(&data)) {
                    Envelope::Known(_, rcpts) => !spool.policy.has_local_rcpt(&rcpts),
                    Envelope::NotMail => false,
                    // Counted as relay mail on this pass, and not kept, so
                    // a later pass reads it again (station #561).
                    Envelope::Unclassified => {
                        sum += it.bytes;
                        continue;
                    }
                }
            }
        };
        seen.insert(path, (it.bytes, relay));
        if relay {
            sum += it.bytes;
        }
    }
    // Not `Spool::peers`, which skips what it cannot read: an unreadable
    // queue must fail the check, not count as empty.
    let outs = match fs::read_dir(spool.root.join("out")) {
        Ok(d) => d.collect::<std::io::Result<Vec<_>>>()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    for out in outs {
        if !out.file_type()?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(out.path())? {
            let entry = entry?;
            // `.NAME.tmp`: an `enqueue` still writing, or its leftover.
            if entry.file_name().to_string_lossy().starts_with('.') || !entry.file_type()?.is_file()
            {
                continue;
            }
            let path = entry.path();
            let (len, relay) = match known.get(&path) {
                Some(&c) => c,
                None => {
                    let data = match fs::read(&path) {
                        Ok(d) => d,
                        // Sent and moved since the listing.
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e),
                    };
                    *parsed += 1;
                    let relay = match accounted_envelope(parse_mail_item(&data)) {
                        Envelope::Known(sender, rcpts) => {
                            let local_sender = addr_domain(&sender)
                                .is_some_and(|d| spool.policy.local.contains(&d));
                            !local_sender && !spool.policy.has_local_rcpt(&rcpts)
                        }
                        Envelope::NotMail => false,
                        // As above: counted, not kept (station #561).
                        Envelope::Unclassified => {
                            sum += data.len() as u64;
                            continue;
                        }
                    };
                    (data.len() as u64, relay)
                }
            };
            seen.insert(path, (len, relay));
            if relay {
                sum += len;
            }
        }
    }
    sum += scan_sent_relay(spool, known, seen, parsed)?;
    Ok(sum)
}

/// Relay copies kept in `SPOOL/sent/PEER` after custody went onward
/// (station #664): classified as relay retention classifies them, so only
/// the onward copy of one of this Station's relay hand-offs counts (no local
/// sender or recipient, and a match in `state/handed-to-postfix.jsonl`, see
/// [`relay_match`]). Local mail sent onward never counts. A copy relay
/// retention removes is no longer listed, so its space comes back at the
/// next scan. The hand-off log is read only when a copy not seen before has
/// to be classified.
///
/// A copy is classified once per process, like every other item (#520). A
/// copy classified before its hand-off was recorded (the record could not
/// be written at first) counts as relay mail from the next start.
fn scan_sent_relay(
    spool: &Spool,
    known: &HashMap<PathBuf, RelayClass>,
    seen: &mut HashMap<PathBuf, RelayClass>,
    parsed: &mut usize,
) -> std::io::Result<u64> {
    let peers = match fs::read_dir(spool.root.join("sent")) {
        Ok(d) => d.collect::<std::io::Result<Vec<_>>>()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    let mut hand_offs: Option<HashMap<String, Vec<RelayHandOff>>> = None;
    let mut sum = 0;
    for peer in peers {
        if !peer.file_type()?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(peer.path())? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || !entry.file_type()?.is_file() {
                continue;
            }
            let path = entry.path();
            let (len, relay) = match known.get(&path) {
                Some(&c) => c,
                None => {
                    let data = match fs::read(&path) {
                        Ok(d) => d,
                        // Deleted by relay retention since the listing.
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e),
                    };
                    *parsed += 1;
                    let relay = match parse_mail_item(&data) {
                        Ok((sender, rcpts, msg)) => {
                            let local_sender = addr_domain(&sender)
                                .is_some_and(|d| spool.policy.local.contains(&d));
                            if local_sender || spool.policy.has_local_rcpt(&rcpts) {
                                false
                            } else {
                                if hand_offs.is_none() {
                                    hand_offs = Some(relay_hand_offs(spool)?);
                                }
                                let h = hand_offs.as_ref().expect("just read");
                                enqueued_at_unix(&name).is_some_and(|at| {
                                    relay_match(h, message_id(&msg).as_deref(), &sender, &rcpts, at)
                                        == RelayMatch::Copy
                                })
                            }
                        }
                        Err(MailItemError::Bad(_)) => false,
                        // Counted, not kept (station #561).
                        Err(MailItemError::Retry(_)) => {
                            sum += data.len() as u64;
                            continue;
                        }
                    };
                    (data.len() as u64, relay)
                }
            };
            seen.insert(path, (len, relay));
            if relay {
                sum += len;
            }
        }
    }
    Ok(sum)
}

/// What the relay share knows of an item's envelope.
#[derive(Debug, PartialEq)]
enum Envelope {
    /// Sender and recipients.
    Known(String, Vec<String>),
    /// Not a valid mail item: it can never be passed on, so it is not
    /// relay mail.
    NotMail,
    /// Can't be read now (the decoder ran out of memory, a retryable
    /// failure): it may be relay mail, so the share counts it as relay mail
    /// until a later pass can read it (station #561, Codex P2 on #509).
    Unclassified,
}

/// The envelope of an item, for the relay share.
fn accounted_envelope(
    parsed: Result<oceanmail_station::ocp::mail_item::MailItem<'_>, MailItemError>,
) -> Envelope {
    match parsed {
        Ok((sender, rcpts, _)) => Envelope::Known(sender, rcpts),
        Err(MailItemError::Bad(_)) => Envelope::NotMail,
        Err(MailItemError::Retry(_)) => Envelope::Unclassified,
    }
}

/// The admission check for one session with `peer` (station #187). Several
/// items in one OFFER add up: each admitted item counts for the next.
struct Admission<'a> {
    spool: &'a Spool,
    store: &'a ItemStore,
    peer: String,
    state: std::sync::Mutex<AdmitState>,
}

impl<'a> Admission<'a> {
    fn new(spool: &'a Spool, store: &'a ItemStore, peer: &str) -> Self {
        Self {
            spool,
            store,
            peer: peer.to_string(),
            state: std::sync::Mutex::new(AdmitState {
                view: None,
                offered: Vec::new(),
                refused: Vec::new(),
                relay_held: None,
                remembered: None,
            }),
        }
    }

    /// Station #270: the content check for a received item, once it is
    /// complete and verified and before its custody is chosen. An item this
    /// Station could never deliver (`parse_mail_item` calls it bad: an
    /// unknown `OCEANMAIL-MAIL` version, a bad header, corrupt or oversize
    /// xz) is refused with CUSTODY 2 and its bytes are dropped, so the
    /// sender keeps it; the refusal is recorded by [`Self::finish`] like an
    /// admission refusal. An out-of-memory result may pass on a later try,
    /// so that item is taken and delivery retries it (#226 N2).
    ///
    /// Station #211: a relay item (no recipient in the local domains) that
    /// would take the relay mail held past `--max-relay-bytes` is refused
    /// the same way, so relay mail cannot crowd out local mail. Local mail
    /// is never refused for the relay share.
    ///
    /// Station #561: while the share is on, an item that can't be
    /// classified for lack of memory counts as relay mail: it is taken if
    /// the share has room for it, and refused otherwise with its own reason
    /// (so #525 does not remember it as relay mail). The cap stays a hard
    /// limit; local mail is refused only when the decoder runs out of memory
    /// while the share is full.
    ///
    /// Station #658: an OMail object is taken when this Station has an
    /// object store, which then holds it or sets it aside with a reason.
    /// Without one it is refused as any item that is not mail, so the sender
    /// keeps it. It is never relay mail: the object store passes nothing on.
    fn check(&self, e: &wire::OfferEntry, data: &[u8]) -> bool {
        if self.spool.objects.is_some() && object_store::is_object(data) {
            return true;
        }
        self.check_parsed(e, parse_mail_item(data))
    }

    /// [`Self::check`] on an item already parsed: the seam the tests use to
    /// reach the out-of-memory path.
    fn check_parsed(
        &self,
        e: &wire::OfferEntry,
        parsed: Result<oceanmail_station::ocp::mail_item::MailItem<'_>, MailItemError>,
    ) -> bool {
        let why = match parsed {
            Err(MailItemError::Retry(_)) if self.spool.limits.relay_bytes == 0 => return true,
            Err(MailItemError::Retry(oom)) => match self.relay_share(e, &[]) {
                Ok(()) => return true,
                Err(why) => format!("not classified now ({oom}), counted as relay mail: {why}"),
            },
            Err(MailItemError::Bad(why)) => format!("not a mail item ({why})"),
            Ok((_, rcpts, _)) => match self.relay_share(e, &rcpts) {
                Ok(()) => return true,
                Err(why) => why,
            },
        };
        let fp = hex(&e.fp);
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.offered.retain(|(f, _)| f != &fp);
        st.refused.push((fp, e.size, why));
        false
    }

    /// The relay share check for a complete item with recipients `rcpts`.
    /// `Ok` takes the item and, if it is relay mail, counts it for the next.
    fn relay_share(&self, e: &wire::OfferEntry, rcpts: &[String]) -> Result<(), String> {
        let cap = self.spool.limits.relay_bytes;
        if cap == 0 || self.spool.policy.has_local_rcpt(rcpts) {
            return Ok(());
        }
        let fp = hex(&e.fp);
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let held = st.relay_held.get_or_insert_with(|| {
            held_relay_bytes(self.spool, self.store, &fp)
                .map_err(|e| format!("cannot read the inbound store ({e})"))
        });
        match held {
            Err(why) => Err(why.clone()),
            Ok(n) if *n + e.size > cap => Err(format!("relay share ({cap} bytes)")),
            Ok(n) => {
                *n += e.size;
                Ok(())
            }
        }
    }

    /// `true`: want it (the offer is kept, so [`Self::finish`] can record it
    /// and a partial counts at its offered size). `false`: refuse it with
    /// CUSTODY 2; the reason is kept for [`Self::finish`]. Nothing is
    /// written here: at 0.3 this runs before the OFFER is authenticated.
    fn admit(&self, e: &wire::OfferEntry) -> bool {
        let lim = self.spool.limits;
        if lim.is_off() {
            return true;
        }
        let fp = hex(&e.fp);
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(why) = self.still_no_room(&mut st, e, &fp) {
            st.refused.push((fp, e.size, why));
            return false;
        }
        let view = st.view.get_or_insert_with(|| {
            let held = held_inbound(self.spool, self.store)
                .map_err(|e| format!("cannot read the inbound store ({e})"))?;
            let free = if lim.min_free_bytes > 0 {
                free_bytes(self.store.dir())
                    .map_err(|e| format!("cannot read free disk space ({e})"))?
            } else {
                u64::MAX
            };
            Ok((held, free))
        });
        let verdict = match view {
            Err(why) => Err(why.clone()),
            Ok((held, free)) => {
                let peer = &self.peer;
                // Sizes come from OFFERs (u64, any value): the sums saturate,
                // and a saturated sum is over any byte limit (station #573).
                let (mut pi, mut pb, mut ti, mut tb) = (0u64, 0u64, 0u64, 0u64);
                for it in held.values() {
                    ti += 1;
                    tb = tb.saturating_add(it.bytes);
                    if it.peers.contains(peer) {
                        pi += 1;
                        pb = pb.saturating_add(it.bytes);
                    }
                }
                let prior = held.get(&fp);
                let counted = prior.map_or(0, |it| it.bytes);
                let mine = prior.is_some_and(|it| it.peers.contains(peer));
                // What admitting it adds, at its offered size.
                let add_b = e.size.saturating_sub(counted);
                let (add_ti, add_pi) = (u64::from(prior.is_none()), u64::from(!mine));
                let add_pb = if mine { add_b } else { e.size };
                // Bytes still to arrive, against free space.
                let to_write = e.size.saturating_sub(self.store.have(&e.fp));
                // A sum past u64::MAX is over any limit: refused, never a
                // wrap or a panic (station #573).
                let over = |limit: u64, now: u64, add: u64| {
                    limit > 0 && add > 0 && now.checked_add(add).is_none_or(|sum| sum > limit)
                };
                if over(lim.peer_items, pi, add_pi) {
                    Err(format!("peer item limit ({} items)", lim.peer_items))
                } else if over(lim.peer_bytes, pb, add_pb) {
                    Err(format!("peer byte limit ({} bytes)", lim.peer_bytes))
                } else if over(lim.total_items, ti, add_ti) {
                    Err(format!("total item limit ({} items)", lim.total_items))
                } else if over(lim.total_bytes, tb, add_b) {
                    Err(format!("total byte limit ({} bytes)", lim.total_bytes))
                } else if lim.min_free_bytes > 0
                    && free.saturating_sub(to_write) < lim.min_free_bytes
                {
                    Err(format!("free disk floor ({} bytes)", lim.min_free_bytes))
                } else {
                    *free = free.saturating_sub(to_write);
                    let it = held.entry(fp.clone()).or_insert(HeldItem {
                        bytes: 0,
                        peers: BTreeSet::new(),
                        complete: false,
                    });
                    it.bytes = it.bytes.max(e.size);
                    it.peers.insert(peer.clone());
                    Ok(())
                }
            }
        };
        match verdict {
            Ok(()) => {
                st.offered.push((fp, e.size));
                true
            }
            Err(why) => {
                st.refused.push((fp, e.size, why));
                false
            }
        }
    }

    /// Station #525: the relay share reason for an item refused for it
    /// before, while the share still has no room for its size, so the
    /// sender is refused before WANT and does not send it again only for
    /// [`Self::check`] to drop it. Once the share has room, `None`: the item
    /// is wanted and checked again when it arrives. The item is not counted
    /// here; [`Self::check`] counts it once it is complete. When the share
    /// can't be read, `None` too: the check after arrival decides.
    fn still_no_room(&self, st: &mut AdmitState, e: &wire::OfferEntry, fp: &str) -> Option<String> {
        let cap = self.spool.limits.relay_bytes;
        if cap == 0 {
            return None;
        }
        let mem = st
            .remembered
            .get_or_insert_with(|| read_relay_refused(self.spool).into_iter().collect());
        if !mem.contains(fp) {
            return None;
        }
        let held = st.relay_held.get_or_insert_with(|| {
            held_relay_bytes(self.spool, self.store, fp)
                .map_err(|e| format!("cannot read the inbound store ({e})"))
        });
        match held {
            Ok(n) if n.checked_add(e.size).is_none_or(|sum| sum > cap) => {
                Some(format!("relay share ({cap} bytes)"))
            }
            _ => None,
        }
    }

    /// The line `finish` logs when it drops this session's admission
    /// records, or `None` when there is nothing to drop: a 0.3 session that
    /// ended before its OFFER admitted nothing (station #395).
    fn dropped_note(&self) -> Option<String> {
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.offered.is_empty() && st.refused.is_empty() {
            return None;
        }
        Some(format!(
            "{}: OFFER not authenticated; {} offers and {} refusals not recorded",
            self.peer,
            st.offered.len(),
            st.refused.len()
        ))
    }

    /// After the session: when `commit` (see [`admission_commits`]), record
    /// each admitted offer in `delivered/<fp>.offered` and each refusal (see
    /// [`Self::record_refusals`]). Otherwise write nothing: a 0.3 session
    /// whose OFFER never authenticated may be a replay (station #377).
    fn finish(&self, direction: &str, commit: bool) {
        if !commit {
            if let Some(line) = self.dropped_note() {
                log("station", &line);
            }
            return;
        }
        {
            let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            for (fp, size) in &st.offered {
                self.spool.note_offer(fp, &self.peer, *size);
            }
        }
        self.record_refusals(direction);
        self.remember_relay_refusals();
    }

    /// Station #525: remember this session's relay share refusals in
    /// `state/relay-refused.json`, and forget the remembered items it
    /// wanted (they are checked again when they arrive).
    fn remember_relay_refusals(&self) {
        if self.spool.limits.relay_bytes == 0 {
            return;
        }
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let add: Vec<String> = st
            .refused
            .iter()
            .filter(|(_, _, why)| why.starts_with("relay share ("))
            .map(|(fp, _, _)| fp.clone())
            .collect();
        let forget: Vec<String> = match &st.remembered {
            Some(mem) => st
                .offered
                .iter()
                .filter(|(fp, _)| mem.contains(fp))
                .map(|(fp, _)| fp.clone())
                .collect(),
            None => Vec::new(),
        };
        update_relay_refused(self.spool, &add, &forget);
    }

    /// Log each refusal with its reason and append it to
    /// `state/inbound-refused.jsonl`. The CUSTODY 2 record itself goes to
    /// `state/custody-given.jsonl` with every other custody record.
    fn record_refusals(&self, direction: &str) {
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        for (fp, size, why) in &st.refused {
            log(
                "station",
                &format!("{}: refused {fp} ({size} bytes): {why}", self.peer),
            );
            jlog(
                &self.spool.refused_log(),
                serde_json::json!({"peer": self.peer, "fp": fp, "size": size,
                    "status": 2, "reason": why, "direction": direction}),
            );
        }
    }
}

/// Most relay items remembered as refused for the relay share (station
/// #525); the oldest are forgotten first. A forgotten item is wanted again
/// and refused once more after it arrives, as before #525.
const RELAY_REFUSED_MAX: usize = 512;

/// Serializes the read-change-write of `state/relay-refused.json` between
/// this process's sessions. Another process on the same spool (a manual
/// `call` beside the daemon) is not covered: one of two racing updates can
/// be lost, which costs only a re-send (station #612).
static RELAY_REFUSED_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn relay_refused_path(spool: &Spool) -> PathBuf {
    spool.state().join("relay-refused.json")
}

/// The remembered relay share refusals, oldest first (station #525). Empty
/// when there is no record, it can't be read, or it was written for other
/// local domains: whether an item is relay mail depends on them.
fn read_relay_refused(spool: &Spool) -> Vec<String> {
    let Ok(text) = fs::read_to_string(relay_refused_path(spool)) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    if v["local"] != serde_json::json!(spool.policy.local) {
        return Vec::new();
    }
    v["fps"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|f| f.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Add `add` (as the newest) and drop `forget` from the remembered relay
/// share refusals, keeping at most [`RELAY_REFUSED_MAX`]. The record is
/// replaced whole (write and rename), so a crash leaves the old one or the
/// new one, and `state/` is fsynced after the rename so the new one
/// survives a power cut (station #612). A failed write or directory sync is
/// logged: the memory only saves transfers.
fn update_relay_refused(spool: &Spool, add: &[String], forget: &[String]) {
    if add.is_empty() && forget.is_empty() {
        return;
    }
    let _guard = RELAY_REFUSED_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let before = read_relay_refused(spool);
    let mut fps: Vec<String> = before
        .iter()
        .filter(|f| !forget.contains(f) && !add.contains(f))
        .cloned()
        .collect();
    for f in add {
        if !fps.contains(f) {
            fps.push(f.clone());
        }
    }
    if fps.len() > RELAY_REFUSED_MAX {
        fps.drain(..fps.len() - RELAY_REFUSED_MAX);
    }
    if fps == before {
        return;
    }
    let path = relay_refused_path(spool);
    let rec = serde_json::json!({"local": spool.policy.local, "fps": fps});
    let tmp = spool
        .state()
        .join(format!(".relay-refused.{}.tmp", std::process::id()));
    let res = (|| -> std::io::Result<()> {
        fs::create_dir_all(spool.state())?;
        let mut f = fs::File::create(&tmp)?;
        f.write_all(format!("{rec}\n").as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, &path)
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        log("station", &format!("cannot write {} ({e})", path.display()));
        return;
    }
    // The rename is in place; without this a power cut can bring the old
    // record back.
    if let Err(e) = sync_relay_refused_dir(&spool.state()) {
        log(
            "station",
            &format!(
                "cannot sync {} after writing {} ({e})",
                spool.state().display(),
                path.display()
            ),
        );
    }
}

/// fsync the directory that holds `relay-refused.json`, so its rename is
/// durable (station #612).
fn sync_relay_refused_dir(dir: &Path) -> std::io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// Whether a session's admission records may be written (station #377): at
/// 0.3 only once the peer authenticated, since the OFFER they answer may be
/// a replay until then (ADR-026 §2). Below 0.3 there is nothing to wait for.
fn admission_commits(version: Option<(u8, u8)>, peer_auth: &session::PeerAuthStatus) -> bool {
    match version {
        Some(v) if v >= (0, 3) => {
            matches!(peer_auth, session::PeerAuthStatus::Authenticated { .. })
        }
        _ => true,
    }
}

/// `OCEANMAIL_LAB_MODE` for `station`, read the way the Station daemon reads
/// it (station #188): exactly `1` is lab mode, unset is a normal (packaged)
/// Station, and any other value is a start-up error rather than a guess.
fn station_lab_mode(value: Option<std::ffi::OsString>) -> Result<bool, String> {
    match value {
        None => Ok(false),
        Some(v) if v == "1" => Ok(true),
        Some(v) => Err(format!("OCEANMAIL_LAB_MODE must be 1 or unset, got {v:?}")),
    }
}

/// ADR-026 §4 for the Station mail path (station #278, #340): `off` is lab
/// and simulator only and `prefer` lab mail only, so outside lab mode
/// `station` refuses to start unless `--peer-auth` is `require`. Refusing,
/// not forcing `require`, matches the daemon's responder (#435): a policy
/// the operator did not choose never runs silently.
fn station_peer_auth_allowed(policy: session::PeerAuth, lab: bool) -> Result<(), String> {
    if lab || policy == session::PeerAuth::Require {
        return Ok(());
    }
    Err(format!(
        "--peer-auth {policy}: outside lab mode the Station needs require (ADR-026 §4); \
         set OCP_PEER_AUTH=require in /etc/default/oceanmail-ocp, or OCEANMAIL_LAB_MODE=1 in a lab"
    ))
}

/// Station mode: the responder and caller configuration from the command
/// line. `--max-item-bytes` bounds inbound items in both directions.
fn station_configs(a: &Args, mycall: &str) -> Result<(ResponderConfig, CallerConfig), String> {
    let band = a.band()?;
    let sealing = a.sealing()?;
    let mut rcfg = ResponderConfig::new(mycall, band, sealing);
    rcfg.versions = a.versions()?;
    rcfg.progress_every = a.progress()?;
    rcfg.idle_guard = Duration::from_secs(a.num("guard-s", 900u64)?);
    rcfg.max_item_bytes = a.max_item_bytes()?;
    rcfg.peer_auth = a.peer_auth()?;
    // The mail path is not lab mode: `--lab-keys` is refused here.
    rcfg.link_keys = a.lab_keys(mycall, LabMode::NotLab)?;
    let mut ccfg = CallerConfig::new(mycall, band, sealing);
    ccfg.versions = rcfg.versions.clone();
    ccfg.progress_every = rcfg.progress_every;
    ccfg.guard = rcfg.idle_guard;
    ccfg.max_item_bytes = rcfg.max_item_bytes;
    ccfg.peer_auth = rcfg.peer_auth;
    ccfg.link_keys = rcfg.link_keys.clone();
    Ok((rcfg, ccfg))
}

/// What `oceanmail-ocp station` runs with, for its start-up line
/// (station #132).
struct EffectiveConfig<'a> {
    mycall: &'a str,
    spool: &'a Path,
    tnc_port: u16,
    /// Known peers: the directories under `SPOOL/out`.
    peers: &'a [String],
    band: u8,
    poll: Duration,
    pull_s: u64,
    max_item_bytes: Option<u64>,
    peer_auth: session::PeerAuth,
    lab: bool,
    /// `--connect-attempts`, `--state-db` and `--approval-db` (station #680).
    connect_attempts: u32,
    state_db: Option<&'a Path>,
    approval_db: Option<&'a Path>,
}

/// The start-up line (station #132): settings only, as `key=value` pairs.
/// It names no key, key file or message, so it is safe in the journal.
fn effective_config_line(c: &EffectiveConfig) -> String {
    let peers = if c.peers.is_empty() {
        "none".to_string()
    } else {
        c.peers.join(",")
    };
    format!(
        "effective config: version={} mycall={} spool={:?} tnc_port={} peers={peers} band={} \
         poll_s={} pull_s={} max_item_bytes={} peer_auth={} lab_mode={} connect_attempts={} \
         state_db={} approval_db={}",
        env!("CARGO_PKG_VERSION"),
        c.mycall,
        c.spool.display().to_string(),
        c.tnc_port,
        c.band,
        c.poll.as_secs(),
        c.pull_s,
        c.max_item_bytes
            .map_or_else(|| "off".to_string(), |n| n.to_string()),
        c.peer_auth,
        if c.lab { "on" } else { "off" },
        // The attempts a call makes: `StationTnc::dial` tries at least
        // once, so `--connect-attempts 0` logs 1 (station #703).
        c.connect_attempts.max(1),
        db_setting(c.state_db),
        db_setting(c.approval_db),
    )
}

/// A database option in the start-up line: its path quoted like `spool`,
/// or `off` when not given.
fn db_setting(db: Option<&Path>) -> String {
    db.map_or_else(
        || "off".to_string(),
        |p| format!("{:?}", p.display().to_string()),
    )
}

/// Station #795: the least `--stale-tmp-s` taken, in seconds. A smaller
/// value could let the start-up sweep delete the temp file of an
/// `enqueue` that is still writing it, and Postfix would then defer that
/// mail. An `enqueue` writes one item and renames it, which takes well
/// under a minute.
const MIN_STALE_TMP_S: u64 = 60;

/// `--stale-tmp-s` (default 3600): refused below [`MIN_STALE_TMP_S`].
fn stale_tmp_age(a: &Args) -> Result<Duration, String> {
    let s: u64 = a.num("stale-tmp-s", 3600)?;
    if s < MIN_STALE_TMP_S {
        return Err(format!(
            "--stale-tmp-s {s}: must be at least {MIN_STALE_TMP_S}, or the \
             start-up sweep could delete the temp file of an enqueue that \
             is still running"
        ));
    }
    Ok(Duration::from_secs(s))
}

/// Station #131: delete `enqueue` temp files (`.NAME.tmp`, see
/// `queue_item`) in each `out/PEER` whose mtime is at least `max_age` old.
/// A crash between the write and the rename leaves one behind for good;
/// a younger one may be an `enqueue` still running, so it stays, and so
/// does one dated in the future. Returns (peer, removed) for each peer
/// where anything was removed; each count and each failure is logged.
fn sweep_stale_enqueue_tmp(spool: &Spool, max_age: Duration) -> Vec<(String, usize)> {
    let now = SystemTime::now();
    let mut swept = Vec::new();
    for peer in spool.peers() {
        let dir = spool.out(&peer);
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                log("station", &format!("{}: {e}", dir.display()));
                continue;
            }
        };
        let mut removed = 0usize;
        for e in entries.filter_map(|e| e.ok()) {
            let name = e.file_name().to_string_lossy().into_owned();
            if !(name.starts_with('.') && name.ends_with(".tmp")) {
                continue;
            }
            // Not followed: only a regular file `enqueue` wrote is removed.
            let Ok(md) = fs::symlink_metadata(e.path()) else {
                continue;
            };
            let stale = md.is_file()
                && md
                    .modified()
                    .ok()
                    .and_then(|m| now.duration_since(m).ok())
                    .is_some_and(|age| age >= max_age);
            if !stale {
                continue;
            }
            match fs::remove_file(e.path()) {
                Ok(()) => removed += 1,
                Err(err) => log(
                    "station",
                    &format!("stale enqueue temp {}: {err}", e.path().display()),
                ),
            }
        }
        if removed > 0 {
            log(
                "station",
                &format!("{peer}: removed {removed} stale enqueue temp file(s)"),
            );
            swept.push((peer, removed));
        }
    }
    swept
}

/// Station #117: how often the Station applies relay retention while idle
/// or reconnecting to the TNC (#708).
const RELAY_RETENTION_EVERY: Duration = Duration::from_secs(600);

/// Station #708, lab only: `OCEANMAIL_OCP_LAB_RETENTION_EVERY_MS` shortens
/// [`RELAY_RETENTION_EVERY`] so a process test sees a sweep within seconds.
/// Read only in lab mode; unset, 0 or not a number = the default.
fn relay_retention_every(lab: bool) -> Duration {
    if !lab {
        return RELAY_RETENTION_EVERY;
    }
    std::env::var("OCEANMAIL_OCP_LAB_RETENTION_EVERY_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(RELAY_RETENTION_EVERY)
}

/// Station #708: one timer for relay retention, shared by every path of
/// the station loop that does not hold a radio session: the idle pass, the
/// backoff after the TNC can't be opened, and the reconnect after it
/// closes the connection.
struct RetentionTimer {
    at: Instant,
    every: Duration,
}

impl RetentionTimer {
    /// A timer that is next due `every` from now (the start-up sweep has
    /// just run).
    fn new(every: Duration) -> Self {
        Self {
            at: Instant::now(),
            every,
        }
    }

    /// True once `every` has passed since the last sweep; it then counts
    /// again from now.
    fn due(&mut self) -> bool {
        if self.at.elapsed() < self.every {
            return false;
        }
        self.at = Instant::now();
        true
    }
}

/// Station #117: the relay retention policy from `--relay-retry-s` and
/// `--relay-unconfirmed-s` (defaults 12 h and 3 d, OMail object spec §7,
/// gate STO-4). Refused at start when the limit is not longer than one
/// retry interval (`RetentionPolicy::validate`).
fn relay_retention_policy(a: &Args) -> Result<RetentionPolicy, String> {
    let d = RetentionPolicy::default();
    let policy = RetentionPolicy {
        retry_interval: Duration::from_secs(a.num("relay-retry-s", d.retry_interval.as_secs())?),
        unconfirmed_limit: Duration::from_secs(
            a.num("relay-unconfirmed-s", d.unconfirmed_limit.as_secs())?,
        ),
        young_mail: d.young_mail,
    };
    policy
        .validate()
        .map_err(|e| format!("--relay-retry-s / --relay-unconfirmed-s: {e}"))?;
    Ok(policy)
}

/// Wharf confirmations as the Station receives them today: none. Their
/// format is GRID-6, still open (station #117 criterion 2), so nothing in
/// the Station produces one yet and every relay copy runs to the
/// unconfirmed limit.
struct NoWharfConfirmations;

impl WharfConfirmations for NoWharfConfirmations {
    fn take_confirmed(&mut self) -> Vec<Fingerprint> {
        Vec::new()
    }
}

/// One relay copy found by [`relay_retention_sweep`].
struct RelayCopy {
    peer: String,
    /// `sent`: custody given onward, kept for Wharf confirmation. `out`:
    /// still queued, never handed off.
    place: &'static str,
    name: String,
    path: PathBuf,
    bytes: u64,
    enqueued_at: u64,
    message_id: Option<String>,
}

/// One relay hand-off to Postfix (`state/handed-to-postfix.jsonl`): mail
/// that came in over OCP with no local recipient, so Postfix passed it on.
struct RelayHandOff {
    /// Envelope sender, lowercase.
    sender: String,
    /// Recipients handed over, lowercase.
    rcpts: BTreeSet<String>,
    /// When it was handed over (the record's `handed_at`, or its `ts` when
    /// it has none; Unix seconds).
    at: f64,
}

/// The relay hand-offs this Station made, by Message-ID (Codex P1 on #624).
/// A record with a local recipient is left out: Postfix delivered that one
/// here, so no onward item can be its relay copy.
fn relay_hand_offs(spool: &Spool) -> std::io::Result<HashMap<String, Vec<RelayHandOff>>> {
    let text = match fs::read_to_string(spool.state().join("handed-to-postfix.jsonl")) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let mut map: HashMap<String, Vec<RelayHandOff>> = HashMap::new();
    for v in text
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
    {
        let (Some(id), Some(sender), Some(rcpts), Some(at)) = (
            v["message_id"].as_str(),
            v["sender"].as_str(),
            v["rcpts"].as_array(),
            v["handed_at"].as_f64().or_else(|| v["ts"].as_f64()),
        ) else {
            continue;
        };
        let rcpts: Vec<String> = rcpts
            .iter()
            .filter_map(|r| r.as_str().map(str::to_ascii_lowercase))
            .collect();
        if rcpts.is_empty() || spool.policy.has_local_rcpt(&rcpts) {
            continue;
        }
        map.entry(id.to_string()).or_default().push(RelayHandOff {
            sender: sender.to_ascii_lowercase(),
            rcpts: rcpts.into_iter().collect(),
            at,
        });
    }
    Ok(map)
}

/// How an onward item compares with this Station's relay hand-offs. It is
/// the relay copy of one with the same Message-ID, the same envelope
/// sender, recipients that all were in that hand-off (Postfix may split
/// them by next hop), and queued onward no earlier than the hand-off. A
/// Message-ID alone is only a correlation key: a message written or
/// resubmitted here may reuse one.
#[derive(Debug, PartialEq, Eq)]
enum RelayMatch {
    /// The relay copy of a hand-off: retention applies.
    Copy,
    /// It matches a hand-off by Message-ID, sender and recipients, but was
    /// queued onward before that hand-off's time, so it is kept (station
    /// #634). A record with no `handed_at` written on a later pass is one
    /// way to get here.
    TooEarly,
    /// No hand-off matches it.
    NotACopy,
}

fn relay_match(
    hand_offs: &HashMap<String, Vec<RelayHandOff>>,
    message_id: Option<&str>,
    sender: &str,
    rcpts: &[String],
    enqueued_at: u64,
) -> RelayMatch {
    let Some(list) = message_id.and_then(|id| hand_offs.get(id)) else {
        return RelayMatch::NotACopy;
    };
    let sender = sender.to_ascii_lowercase();
    let mut too_early = false;
    for h in list {
        if h.sender != sender
            || rcpts.is_empty()
            || !rcpts
                .iter()
                .all(|r| h.rcpts.contains(&r.to_ascii_lowercase()))
        {
            continue;
        }
        // `enqueued_at` is whole seconds; the record's time has millis.
        if h.at <= enqueued_at as f64 + 1.0 {
            return RelayMatch::Copy;
        }
        too_early = true;
    }
    if too_early {
        RelayMatch::TooEarly
    } else {
        RelayMatch::NotACopy
    }
}

/// Onward items this process has logged as kept because only the time test
/// failed (station #634): one line per item, not one per sweep.
static KEPT_TOO_EARLY: std::sync::Mutex<BTreeSet<PathBuf>> = std::sync::Mutex::new(BTreeSet::new());

/// Station #117 (gate STO-4, OMail object spec §7): apply relay retention to
/// the relay copies this Station holds for someone else, at time `now`
/// (Unix seconds; tests inject it).
///
/// A relay copy is an item in `SPOOL/sent/PEER` (custody given onward: the
/// hand-off is its `custody-received.jsonl` record, and the copy is kept
/// for Wharf confirmation) or still queued in `SPOOL/out/PEER`. Its 3-day
/// clock starts when Postfix queued it onward (the time in its name). A copy
/// the Wharf confirms is deleted at once and logged `confirmed_at_wharf`;
/// one past the unconfirmed limit is deleted and logged
/// `deleted_unconfirmed`. Each deletion is logged in
/// `state/relay-retention.jsonl` before the file goes, and the log stays.
///
/// Never local mail (criterion 6, a hard rule). An item is deleted only when
/// all of these hold:
/// - the Station knows its local domains (otherwise nothing is swept);
/// - it has no local recipient and its envelope sender is outside the local
///   domains (the relay share's test, #211);
/// - it is the onward copy of a relay hand-off this Station recorded in
///   `handed-to-postfix.jsonl` after receiving it over OCP: same Message-ID,
///   same envelope sender, its recipients all in that hand-off (which had
///   no local recipient), queued no earlier than the hand-off
///   ([`relay_match`]). So mail written or resubmitted here is not taken
///   for relay mail by its Message-ID alone. An item with no Message-ID is
///   kept.
///
/// Retries need nothing from here: the Station offers every queued item at
/// each call, and a peer pulls them at each of its own calls.
fn relay_retention_sweep(
    spool: &Spool,
    policy: &RetentionPolicy,
    wharf: &mut impl WharfConfirmations,
    now: u64,
) -> std::io::Result<Vec<LogEntry>> {
    if spool.policy.local.is_empty() {
        return Ok(Vec::new());
    }
    let mut confirmed = wharf.take_confirmed();
    let limit = policy.unconfirmed_limit.as_secs();
    // Only a copy old enough to expire, or any copy when the Wharf has
    // confirmed something, is read.
    let mut candidates = Vec::new();
    // Peers under out/ and under sent/: a peer removed from out/ may still
    // have relay copies in sent/.
    let mut peers: BTreeSet<String> = spool.peers().into_iter().collect();
    if let Ok(d) = fs::read_dir(spool.root.join("sent")) {
        for e in d.filter_map(|e| e.ok()) {
            if let Ok(n) = e.file_name().into_string() {
                if valid_peer(&n) && e.file_type().is_ok_and(|t| t.is_dir()) {
                    peers.insert(n);
                }
            }
        }
    }
    for peer in peers {
        for (place, dir) in [("sent", spool.sent(&peer)), ("out", spool.out(&peer))] {
            let entries = match fs::read_dir(&dir) {
                Ok(d) => d,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') || !entry.file_type()?.is_file() {
                    continue;
                }
                let Some(enqueued_at) = enqueued_at_unix(&name) else {
                    continue;
                };
                if confirmed.is_empty() && now.saturating_sub(enqueued_at) < limit {
                    continue;
                }
                candidates.push((peer.clone(), place, name, entry.path(), enqueued_at));
            }
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let hand_offs = relay_hand_offs(spool)?;
    // Oldest first, so a fingerprint held twice is timed from its oldest
    // copy whatever the listing order (Athena's nit 1 on #624).
    candidates.sort_by_key(|c| c.4);
    let mut copies: BTreeMap<Fingerprint, Vec<RelayCopy>> = BTreeMap::new();
    let mut retention = RelayRetention::new(*policy).map_err(std::io::Error::other)?;
    for (peer, place, name, path, enqueued_at) in candidates {
        let data = match fs::read(&path) {
            Ok(d) => d,
            // Sent and moved, or deleted, since the listing.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let Some((sender, rcpts, msg)) = (match parse_mail_item(&data) {
            Ok(m) => Some(m),
            Err(MailItemError::Bad(_)) => None,
            Err(MailItemError::Retry(e)) => {
                return Err(std::io::Error::other(format!(
                    "cannot classify {} now ({e})",
                    path.display()
                )))
            }
        }) else {
            continue;
        };
        let local_sender = addr_domain(&sender).is_some_and(|d| spool.policy.local.contains(&d));
        let message_id = message_id(&msg);
        if local_sender || spool.policy.has_local_rcpt(&rcpts) {
            continue;
        }
        match relay_match(
            &hand_offs,
            message_id.as_deref(),
            &sender,
            &rcpts,
            enqueued_at,
        ) {
            RelayMatch::Copy => {}
            RelayMatch::NotACopy => continue,
            RelayMatch::TooEarly => {
                let first = KEPT_TOO_EARLY
                    .lock()
                    .map(|mut k| k.insert(path.clone()))
                    .unwrap_or(false);
                if first {
                    log(
                        "station",
                        &format!(
                            "relay retention: keeping {peer} {place}/{name}: it matches a relay \
                             hand-off by Message-ID, sender and recipients, but was queued \
                             before the hand-off's recorded time"
                        ),
                    );
                }
                continue;
            }
        }
        let fp = oceanmail_station::ocp::wire::fingerprint(&data);
        let received = Timestamp(enqueued_at);
        retention.admit(fp, Origin::Relayed, received);
        if place == "sent" {
            retention.handed_off(fp, &peer, received);
        }
        copies.entry(fp).or_default().push(RelayCopy {
            peer,
            place,
            name,
            path,
            bytes: data.len() as u64,
            enqueued_at,
            message_id,
        });
    }
    // Confirmations for items not held here (or local mail) do nothing.
    confirmed.retain(|fp| copies.contains_key(fp));
    let mut source = FixedConfirmations(confirmed);
    let mut actions = retention.apply_confirmations(&mut source, Timestamp(now));
    actions.extend(
        retention
            .tick(Timestamp(now))
            .into_iter()
            .filter(|a| matches!(a, RetentionAction::Delete(_))),
    );
    let mut done = Vec::new();
    let mut log_dir_synced = false;
    for action in actions {
        let RetentionAction::Delete(fp) = action else {
            continue;
        };
        let Some(entry) = retention
            .log()
            .iter()
            .rev()
            .find(|e| e.mail_fp == fp)
            .cloned()
        else {
            continue;
        };
        let event = match entry.event {
            RetentionEvent::ConfirmedAtWharf => "confirmed_at_wharf",
            RetentionEvent::DeletedUnconfirmed => "deleted_unconfirmed",
            _ => continue,
        };
        for copy in copies.remove(&fp).unwrap_or_default() {
            let rec = with_message_id(
                serde_json::json!({
                    "event": event,
                    "peer": copy.peer,
                    "place": copy.place,
                    "name": copy.name,
                    "fp": hex(&fp),
                    "bytes": copy.bytes,
                    "enqueued_at_unix": copy.enqueued_at,
                    "at_unix": now,
                    "handed_off": copy.place == "sent",
                }),
                copy.message_id.clone(),
            );
            // The record first: a copy is never deleted without it. A crash
            // between the two records it again at the next sweep.
            try_jlog(&spool.state().join("relay-retention.jsonl"), rec)?;
            // The first record of a sweep may have created the log: its
            // directory entry is made durable before any copy goes, so a
            // power cut cannot keep the deletion and lose the log (Codex P2
            // on #624). Once per sweep is enough.
            if !log_dir_synced {
                fs::File::open(spool.state())?.sync_all()?;
                log_dir_synced = true;
            }
            match fs::remove_file(&copy.path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            if copy.place == "out" {
                let dir = spool.out(&copy.peer);
                let _ = fs::remove_file(queue_id_file(&dir, &copy.name));
            }
            if let Some(dir) = copy.path.parent() {
                fs::File::open(dir)?.sync_all()?;
            }
            log(
                "station",
                &format!(
                    "relay retention: {} {} {}/{} ({} bytes, queued {}s ago)",
                    event,
                    copy.peer,
                    copy.place,
                    copy.name,
                    copy.bytes,
                    now.saturating_sub(copy.enqueued_at)
                ),
            );
        }
        done.push(entry);
    }
    Ok(done)
}

/// [`relay_retention_sweep`] now, with its outcome logged. A sweep that
/// fails deletes nothing more and is tried again when the
/// [`RetentionTimer`] is next due.
fn run_relay_retention(
    spool: &Spool,
    policy: &RetentionPolicy,
    wharf: &mut impl WharfConfirmations,
) {
    if spool.policy.local.is_empty() {
        return; // no local domains: nothing can be told apart from local mail
    }
    let now = oceanmail_station::ocp::unix_now();
    if let Err(e) = relay_retention_sweep(spool, policy, wharf, now) {
        log(
            "station",
            &format!("relay retention: not applied now ({e})"),
        );
    }
}

/// Confirmations already taken from the real source, handed to
/// [`RelayRetention::apply_confirmations`].
struct FixedConfirmations(Vec<Fingerprint>);

impl WharfConfirmations for FixedConfirmations {
    fn take_confirmed(&mut self) -> Vec<Fingerprint> {
        std::mem::take(&mut self.0)
    }
}

/// Station #658: the object store of `--omail-lab-keys DIR`, in
/// `SPOOL/objects`. Lab mode only. This Station's Grid name is its one
/// local mail domain, and its key name the first label of that.
/// `--omail-wharf NAME` names the Wharf's key.
fn open_objects(a: &Args, spool: &Spool, lab: bool) -> Result<Option<ObjectStore>, String> {
    let Some(dir) = a.get("omail-lab-keys") else {
        if a.get("omail-wharf").is_some() {
            return Err("--omail-wharf needs --omail-lab-keys".into());
        }
        return Ok(None);
    };
    let mut local = spool.policy.local.iter();
    let (Some(name), None) = (local.next(), local.next()) else {
        return Err(
            "--omail-lab-keys: this Station needs exactly one local mail domain, its Grid name"
                .into(),
        );
    };
    let mode = if lab { LabMode::Lab } else { LabMode::NotLab };
    OmailLabKeys::open(Path::new(dir), object_store::key_name(name), mode)
        .and_then(|keys| {
            let wharf = a.get("omail-wharf").map(str::to_string);
            ObjectStore::open(&spool.root.join("objects"), name, keys, wharf)
        })
        .map(Some)
        .map_err(|e| format!("--omail-lab-keys: {e}"))
}

async fn do_station(a: &Args) -> Result<u8, String> {
    // Before any work, so a stop during start-up is not the default kill.
    let grace = Duration::from_secs(a.num("stop-grace-s", 30u64)?);
    let mut stop = Stop::install(grace).map_err(|e| format!("signal handler: {e}"))?;
    // Before any spool or TNC work: no session below `require` outside lab
    // mode (ADR-026 §4, station #278 / #340).
    let lab = station_lab_mode(std::env::var_os("OCEANMAIL_LAB_MODE"))?;
    // Station #688: the radio claim and its lab hook (SIGUSR1/SIGUSR2).
    stop.claim = RadioClaim::install(lab).map_err(|e| format!("signal handler: {e}"))?;
    let policy = a.peer_auth()?;
    station_peer_auth_allowed(policy, lab)?;
    log(
        "station",
        &format!(
            "peer_auth {policy} ({})",
            if lab { "lab mode" } else { "not lab mode" }
        ),
    );
    let mut spool = Spool {
        root: PathBuf::from(a.req("spool")?),
        sendmail: a
            .get("sendmail")
            .unwrap_or("/usr/sbin/sendmail")
            .to_string(),
        policy: DeliveryPolicy::from_args(a)?,
        limits: InboundLimits::from_args(a)?,
        held_logged: Default::default(),
        sendmail_timeout: Duration::from_secs(120),
        approval: approval_select(a.get("approval-db"))?,
        departures_db: a.get("state-db").map(PathBuf::from),
        relay: RelayGate {
            lock: relay_lock_setting(std::env::var_os("OCEANMAIL_RELAY_LOCK"), lab)?,
            db: a.get("state-db").map(PathBuf::from),
        },
        objects: None,
        stop: Some(stop.clone()),
    };
    log(
        "station",
        &match &spool.departures_db {
            Some(db) => format!(
                "departed accounts: on ({}): no new mail is handed over for an account \
                 that has left this Station",
                db.display()
            ),
            None => "departed accounts: off (no --state-db): mail is handed over for every \
                     accepted recipient"
                .to_string(),
        },
    );
    log(
        "station",
        &match (spool.relay.lock, &spool.relay.db) {
            (Lock::Off, _) => "relay lock: off: carried mail goes by radio without a tap".into(),
            (Lock::On, Some(db)) => format!(
                "relay lock: on ({}): while nobody is aboard, carried mail waits for a tap \
                 before it goes by radio",
                db.display()
            ),
            (Lock::On, None) => "relay lock: on, but no --state-db: nobody can be aboard and \
                                 nothing can be tapped, so carried mail never goes by radio"
                .into(),
        },
    );
    log(
        "station",
        &match a.get("approval-db") {
            Some(db) => {
                format!("approve before transit: on ({db}): only approved items are wanted")
            }
            None => "approve before transit: off (no --approval-db): every admitted item is wanted"
                .to_string(),
        },
    );
    log(
        "station",
        &format!(
            "delivery policy: local domains {:?}, relay {:?}, peer senders {:?}",
            spool.policy.local, spool.policy.relay, spool.policy.peer_senders
        ),
    );
    log(
        "station",
        &format!("inbound limits (0 = off): {:?}", spool.limits),
    );
    let mycall = a.req("mycall")?.to_string();
    let port: u16 = a.num("tnc-port", 0)?;
    if port == 0 {
        return Err("--tnc-port is required".into());
    }
    let poll = Duration::from_secs(a.num("poll-s", 30u64)?.max(1));
    let pull_s: u64 = a.num("pull-s", 3600u64)?;
    let attempts: u32 = a.num("connect-attempts", 3u32)?;
    let stale_tmp = stale_tmp_age(a)?;
    let retention = relay_retention_policy(a)?;
    let (rcfg, ccfg) = station_configs(a, &mycall)?;
    for d in [
        spool.root.join("out"),
        spool.inbox(),
        spool.state(),
        spool.delivered(),
    ] {
        fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    spool.objects = open_objects(a, &spool, lab)?;
    log(
        "station",
        &match &spool.objects {
            Some(o) => format!("OMail objects: held for {} (lab keys)", o.name()),
            None => "OMail objects: refused (no --omail-lab-keys)".to_string(),
        },
    );
    // Station #132: one line with what this service runs with, so the
    // journal shows it without reading the unit and the defaults file.
    log(
        "station",
        &effective_config_line(&EffectiveConfig {
            mycall: &mycall,
            spool: &spool.root,
            tnc_port: port,
            peers: &spool.peers(),
            band: rcfg.band,
            poll,
            pull_s,
            max_item_bytes: rcfg.max_item_bytes,
            peer_auth: policy,
            lab,
            connect_attempts: attempts,
            state_db: a.get("state-db").map(Path::new),
            approval_db: a.get("approval-db").map(Path::new),
        }),
    );
    sweep_stale_enqueue_tmp(&spool, stale_tmp);
    let mut wharf = NoWharfConfirmations;
    let mut retention_timer = RetentionTimer::new(relay_retention_every(lab));
    run_relay_retention(&spool, &retention, &mut wharf);
    let store = ItemStore::open(spool.inbox()).map_err(|e| e.to_string())?;
    // A crash can leave the display of a session that no longer runs.
    if let Err(e) = ocp_live_session::clear(&spool.state()) {
        log("station", &format!("session display: {e}"));
    }
    spool.replay_transit();
    spool.deliver_pending(&store).await;
    // Route admission (station #21 slice 1, #625): with --state-db, every
    // call we place is asked of the durable route backoff first.
    let clock = Instant::now();
    let mut routes = route_admission(a.get("state-db"), clock.elapsed())?;
    // Lease per call and airtime metering (station #21 slice 2, #643).
    let mut airtime = airtime_select(a.get("state-db"))?;
    // The retry time last logged per denied peer, so a backoff is logged
    // once, not at every idle pass.
    let mut denied_logged: HashMap<String, Duration> = HashMap::new();

    // Last call per peer; a pull is due pull_s after it (0 = only with mail).
    let mut last_call: HashMap<String, std::time::Instant> = HashMap::new();
    let mut backoff = Duration::from_secs(1);
    // Station #688: a held radio claim is logged once per hold.
    let mut claim_noted = false;
    'tnc: loop {
        if stop.reason().is_some() {
            break 'tnc;
        }
        let opened = tokio::select! {
            r = tnc::StationTnc::open(port, &mycall) => r,
            _ = stop.requested() => break 'tnc,
        };
        let mut t = match opened {
            Ok(t) => {
                backoff = Duration::from_secs(1);
                t
            }
            Err(e) => {
                log(
                    "station",
                    &format!("TNC: {e}; retry in {}s", backoff.as_secs()),
                );
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = stop.requested() => break 'tnc,
                }
                backoff = (backoff * 2).min(Duration::from_secs(60));
                // Relay retention does not wait for the radio: copies expire
                // on time during a modem outage too (Codex P2 on #624).
                if retention_timer.due() {
                    run_relay_retention(&spool, &retention, &mut wharf);
                }
                continue;
            }
        };
        'session: loop {
            let event = tokio::select! {
                ev = t.next_event(poll) => ev,
                _ = stop.requested() => {
                    // A call that arrived just now is taken down, not left open.
                    if t.pending_inbound().is_some() {
                        stop.disconnect(&mut t, Duration::ZERO).await;
                    }
                    break 'tnc;
                }
            };
            match event {
                tnc::TncEvent::Closed => break 'session,
                tnc::TncEvent::Inbound(peer) => {
                    let (spent, r) =
                        answer(&spool, &rcfg, &store, &mut t, &peer, &mut last_call, &stop).await;
                    meter(airtime.as_ref(), Airtime::Answered, &peer, spent);
                    if r.is_err() {
                        break 'session;
                    }
                }
                tnc::TncEvent::Idle => {
                    // A completion the approval store missed (station #358).
                    spool.replay_transit();
                    // Retry local hand-offs that failed (Postfix down) without
                    // waiting for another radio session. Not while stopping:
                    // the next start does it.
                    if stop.reason().is_none() {
                        spool.deliver_pending(&store).await;
                    }
                    if retention_timer.due() {
                        run_relay_retention(&spool, &retention, &mut wharf);
                    }
                    if let Some(r) = routes.as_mut() {
                        if let Err(e) = r.retry_save(clock.elapsed()) {
                            log("station", &format!("route admission: save failed: {e}"));
                        }
                    }
                    if stop.claim.held() != claim_noted {
                        claim_noted = stop.claim.held();
                        if claim_noted {
                            log(
                                "station",
                                "radio claim held: no calls or answers until it is released",
                            );
                        }
                    }
                    for peer in spool.peers() {
                        if stop.reason().is_some() {
                            break 'tnc;
                        }
                        // Station #688: no new call while the radio is claimed.
                        if stop.claim.held() {
                            break;
                        }
                        let pull_due = pull_s > 0
                            && last_call
                                .get(&peer)
                                .is_none_or(|t0| t0.elapsed() >= Duration::from_secs(pull_s));
                        // Station #817: only mail the route's tier lets go
                        // places a call (Adama on #880).
                        let tier = match (&airtime, routes.as_ref()) {
                            (Some(m), Some(_)) => Some((
                                m.rates.tier(
                                    &peer,
                                    now_unix_ms().div_euclid(1000),
                                    &m.band2.tier_rules,
                                ),
                                &m.band2.tier_use,
                            )),
                            _ => None,
                        };
                        if !pull_due && !has_mail_to_offer(&spool, &peer, tier) {
                            continue;
                        }
                        if !call_admitted(
                            routes.as_ref(),
                            &peer,
                            clock.elapsed(),
                            &mut denied_logged,
                        ) {
                            continue;
                        }
                        last_call.insert(peer.clone(), std::time::Instant::now());
                        // The call's lease starts with the dial, which it
                        // bounds overall: no attempt starts once the grant
                        // is spent (#643). Without --state-db there is none
                        // and each attempt waits DIAL_ATTEMPT_LIMIT, as
                        // before.
                        let placed = Instant::now();
                        let (mut lease, attempt_limit) = match &airtime {
                            Some(m) => {
                                let (l, limit) = CallLease::begin(m.lease);
                                (Some(l), limit)
                            }
                            None => (None, DIAL_ATTEMPT_LIMIT),
                        };
                        let dialled = tokio::select! {
                            d = t.dial_within(
                                &peer,
                                attempts,
                                attempt_limit,
                                lease.as_ref().map(CallLease::dial_budget),
                            ) => d,
                            _ = stop.requested() => {
                                // A CONNECT may be in flight: take it down.
                                stop.disconnect(&mut t, Duration::ZERO).await;
                                let tx = Tx::from(t.ctl.tx_time_by_day());
                                meter(airtime.as_ref(), Airtime::Placed, &peer, Spent::with_tx(placed, tx));
                                break 'tnc;
                            }
                        };
                        // A dial that got no session is charged its own
                        // CALLs, measured when the TNC sends PTT lines
                        // (station #714).
                        match &dialled {
                            Ok(tnc::Dial::Failed(tx)) => meter(
                                airtime.as_ref(),
                                Airtime::Placed,
                                &peer,
                                Spent::with_tx(
                                    placed,
                                    Tx::from((*tx, t.failed_dial_days().to_vec())),
                                ),
                            ),
                            // A failed control write: the dial's count, read
                            // before it, is kept (station #754).
                            Err(_) => meter(
                                airtime.as_ref(),
                                Airtime::Placed,
                                &peer,
                                Spent::with_tx(
                                    placed,
                                    Tx::from((
                                        t.dial_error_tx().unwrap_or_default(),
                                        t.failed_dial_days().to_vec(),
                                    )),
                                ),
                            ),
                            Ok(tnc::Dial::Connected | tnc::Dial::Inbound(_)) => {}
                        }
                        match dialled {
                            Ok(tnc::Dial::Connected) => {}
                            Ok(tnc::Dial::Inbound(caller)) => {
                                // The dial so far was ours. Its CALLs are in
                                // the answered session's PTT count, so they
                                // are charged once, there; without PTT lines
                                // the dial's wall time is charged here.
                                let dial = Spent::since(placed);
                                let (spent, r) = answer(
                                    &spool,
                                    &rcfg,
                                    &store,
                                    &mut t,
                                    &caller,
                                    &mut last_call,
                                    &stop,
                                )
                                .await;
                                if spent.tx.time.tx_ms.is_none() {
                                    meter(airtime.as_ref(), Airtime::Placed, &peer, dial);
                                }
                                meter(airtime.as_ref(), Airtime::Answered, &caller, spent);
                                if r.is_err() {
                                    break 'session;
                                }
                                continue;
                            }
                            Ok(tnc::Dial::Failed(_)) => {
                                let spent = lease
                                    .as_ref()
                                    .is_some_and(|l| placed.elapsed() >= l.dial_budget());
                                log(
                                    "station",
                                    &format!(
                                        "call {peer}: no session{}",
                                        if spent {
                                            " (the dial used up the lease)"
                                        } else {
                                            ""
                                        }
                                    ),
                                );
                                record_call_outcome(
                                    routes.as_mut(),
                                    &peer,
                                    clock.elapsed(),
                                    CallOutcome::DialFailed,
                                );
                                continue;
                            }
                            Err(e) => {
                                log("station", &format!("TNC: {e}"));
                                break 'session;
                            }
                        }
                        // The call's PTT count: its CALLs, the session and
                        // the teardown (station #714).
                        let ptt = link_meter(&t);
                        if stop.reason().is_some() {
                            // Connected just as the stop came: start nothing.
                            stop.disconnect(&mut t, Duration::ZERO).await;
                            meter(
                                airtime.as_ref(),
                                Airtime::Placed,
                                &peer,
                                Spent::with_tx(placed, link_tx(&ptt)),
                            );
                            break 'tnc;
                        }
                        // D5 on #21: a dial that used up the lease starts
                        // no session. The dial's budget makes this rare (a
                        // CONNECTED at the very edge of the grant). The
                        // route connected but carried nothing, so it backs
                        // off as a dial that got no session.
                        let grant = lease.as_mut().map(|l| l.session_grant(placed.elapsed()));
                        let mut moved = None;
                        let ended = if let Some(None) = grant {
                            log(
                                "station",
                                &format!(
                                    "call {peer}: dial took {}s and used up the lease; \
                                     no session, disconnecting",
                                    placed.elapsed().as_secs()
                                ),
                            );
                            record_call_outcome(
                                routes.as_mut(),
                                &peer,
                                clock.elapsed(),
                                CallOutcome::DialFailed,
                            );
                            end_metered(&mut stop, &mut t, Duration::ZERO, &ptt).await
                        } else if stop.claim.held() {
                            // Station #688: a dial already under way when the
                            // radio was claimed finishes its attempt; if it
                            // connects, no session starts. Not the route's
                            // fault, so the outcome is Local.
                            log(
                                "station",
                                &format!(
                                    "call {peer}: connected while the radio is claimed; \
                                     no session, disconnecting (emergency)"
                                ),
                            );
                            record_call_outcome(
                                routes.as_mut(),
                                &peer,
                                clock.elapsed(),
                                CallOutcome::Local,
                            );
                            end_metered(&mut stop, &mut t, Duration::ZERO, &ptt).await
                        } else {
                            // Band 2 (#645): the session's items are picked
                            // within the payload grant less the teardown
                            // reserve, and charged in the state database.
                            let now = clock.elapsed();
                            let band2 = match (grant.flatten(), &airtime, routes.as_mut()) {
                                (Some(grant), Some(m), Some(routes)) => Some(Band2Turn {
                                    routes,
                                    policy: m.band2,
                                    now,
                                    budget: grant.saturating_sub(m.band2.teardown_reserve),
                                    rate: m.rates.rate(&peer, m.band2.estimate_bps),
                                    tier: m.rates.tier(
                                        &peer,
                                        now_unix_ms().div_euclid(1000),
                                        &m.band2.tier_rules,
                                    ),
                                }),
                                _ => None,
                            };
                            let (code, outcome, session, sample) =
                                call_peer(&spool, &ccfg, &store, &peer, &mut t, &stop, band2).await;
                            moved = session;
                            record_throughput(airtime.as_mut(), &peer, sample);
                            log("station", &format!("call {peer}: rc={code}"));
                            record_call_outcome(routes.as_mut(), &peer, clock.elapsed(), outcome);
                            // The 7200 s is the drain bound after the
                            // exchange, not a lease: a session is never cut
                            // (D5).
                            end_metered(&mut stop, &mut t, Duration::from_secs(7200), &ptt).await
                        };
                        let (ended, tx) = ended;
                        let mut spent = Spent::with_tx(placed, tx);
                        spent.ran = moved;
                        if let Some(over) = lease.as_ref().and_then(|l| l.overrun(spent.took)) {
                            log(
                                "station",
                                &format!(
                                    "call {peer}: ran {}s past its lease (metered, not cut)",
                                    over.as_secs()
                                ),
                            );
                        }
                        meter(airtime.as_ref(), Airtime::Placed, &peer, spent);
                        match ended {
                            Ended::Ok => {}
                            Ended::Stopping => break 'tnc,
                            Ended::TncLost(e) => {
                                log("station", &format!("{e}"));
                                break 'session;
                            }
                        }
                        spool.deliver_pending(&store).await;
                    }
                }
            }
        }
        if stop.reason().is_some() {
            break 'tnc;
        }
        log("station", "TNC connection closed; reconnecting");
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = stop.requested() => break 'tnc,
        }
        // A TNC that accepts the control connection and closes it at once
        // never reaches the idle pass: sweep here too (station #708).
        if retention_timer.due() {
            run_relay_retention(&spool, &retention, &mut wharf);
        }
    }
    let why = stop.reason().unwrap_or("stop");
    log(
        "station",
        &format!("stopping on {why}: no new calls; exit 0"),
    );
    Ok(0)
}

/// SIGTERM/SIGINT for Station mode (station #130). After the first signal
/// no new call starts; a running session has `grace` from the signal to
/// finish, after which it sees the link as lost and ends through its
/// normal `LinkClosed` path, so whatever custody it settled is recorded.
#[derive(Clone)]
struct Stop {
    rx: tokio::sync::watch::Receiver<Option<(&'static str, Instant)>>,
    grace: Duration,
    /// The radio claim (station #688). It rides with the stop because
    /// every session and every teardown already takes the stop.
    claim: RadioClaim,
}

/// The Station's radio claim (station #688, ADR-030 decision 15): `true`
/// while the scheduler needs the radio back, for an Emergency frame that
/// must go out while an OCP session holds it. Every session gets it as
/// [`LinkSignals::preempt`], placed calls and answered sessions alike, so
/// a claim ends a running session `Preempted`; its teardown then uses
/// drain 0 and `ABORT` ([`Stop::end_session`], station #849). While the
/// claim is held no new call starts and inbound calls are not answered.
///
/// Whoever sets the claim does so only after the Emergency send path's
/// voice-busy check (ADR-030 decision 15), so a preempt never leads to a
/// transmission over a voice user. The `ABORT` that follows, and the one
/// `DISCONNECT` frame Mercury sends for it, belong to the running session
/// and need no check of their own.
///
/// The only producer so far is a lab hook ([`RadioClaim::install`]).
#[derive(Clone)]
struct RadioClaim {
    rx: tokio::sync::watch::Receiver<bool>,
}

impl RadioClaim {
    /// The lab hook: in lab mode `SIGUSR1` sets the claim and `SIGUSR2`
    /// releases it. Outside lab mode both are ignored (not the default
    /// action, which would end the process) and logged once.
    fn install(lab: bool) -> std::io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        let mut set = signal(SignalKind::user_defined1())?;
        let mut release = signal(SignalKind::user_defined2())?;
        let (tx, rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            let mut warned = false;
            loop {
                let (claim, name) = tokio::select! {
                    s = set.recv() => match s { Some(()) => (true, "SIGUSR1"), None => return },
                    s = release.recv() => match s { Some(()) => (false, "SIGUSR2"), None => return },
                };
                if !lab {
                    if !warned {
                        log(
                            "station",
                            &format!(
                                "radio claim: {name} ignored: the lab hook runs only in lab \
                                 mode (OCEANMAIL_LAB_MODE=1); logged once"
                            ),
                        );
                        warned = true;
                    }
                    continue;
                }
                if tx.send_replace(claim) != claim {
                    log(
                        "station",
                        &if claim {
                            format!("radio claim: set ({name}, lab hook): sessions are preempted, no calls or answers")
                        } else {
                            format!("radio claim: released ({name}, lab hook)")
                        },
                    );
                }
            }
        });
        Ok(Self { rx })
    }

    /// A claim that is never set.
    fn none() -> Self {
        Self {
            rx: tokio::sync::watch::channel(false).1,
        }
    }

    /// A claim that the returned sender sets, with no signal handler
    /// (tests).
    #[cfg(test)]
    fn manual() -> (tokio::sync::watch::Sender<bool>, Self) {
        let (tx, rx) = tokio::sync::watch::channel(false);
        (tx, Self { rx })
    }

    /// Whether the claim is held now.
    fn held(&self) -> bool {
        *self.rx.borrow()
    }

    /// Resolves once the claim is held (at once if it is).
    async fn taken(&self) {
        let mut rx = self.rx.clone();
        if rx.wait_for(|v| *v).await.is_err() {
            // The hook is gone without a claim: never fires.
            std::future::pending::<()>().await;
        }
    }
}

impl Stop {
    fn install(grace: Duration) -> std::io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate())?;
        let mut int = signal(SignalKind::interrupt())?;
        let (tx, rx) = tokio::sync::watch::channel(None);
        tokio::spawn(async move {
            let why = tokio::select! {
                _ = term.recv() => "SIGTERM",
                _ = int.recv() => "SIGINT",
            };
            let _ = tx.send(Some((why, Instant::now())));
            // A second signal means "now": skip the grace, exit non-zero.
            let again = tokio::select! {
                _ = term.recv() => "SIGTERM",
                _ = int.recv() => "SIGINT",
            };
            log("station", &format!("second signal ({again}): exiting now"));
            std::process::exit(1);
        });
        Ok(Self {
            rx,
            grace,
            claim: RadioClaim::none(),
        })
    }

    /// A stop that the returned sender requests, with no signal handler
    /// (tests).
    #[cfg(test)]
    fn manual(
        grace: Duration,
    ) -> (
        tokio::sync::watch::Sender<Option<(&'static str, Instant)>>,
        Self,
    ) {
        let (tx, rx) = tokio::sync::watch::channel(None);
        (
            tx,
            Self {
                rx,
                grace,
                claim: RadioClaim::none(),
            },
        )
    }

    /// Why a stop was requested, if one was.
    fn reason(&self) -> Option<&'static str> {
        self.rx.borrow().map(|(why, _)| why)
    }

    /// Time left until the grace after the stop request runs out (the
    /// whole grace while no stop was requested).
    fn remaining(&self) -> Duration {
        match *self.rx.borrow() {
            Some((_, at)) => (at + self.grace).saturating_duration_since(Instant::now()),
            None => self.grace,
        }
    }

    /// Resolves once a stop is requested.
    async fn requested(&mut self) {
        if self.rx.wait_for(|v| v.is_some()).await.is_err() {
            // The signal task is gone without a signal: never fires.
            std::future::pending::<()>().await;
        }
    }

    /// The session's link signals, with the link reported lost also when
    /// the stop grace runs out.
    fn session_signals(&self, mut link: LinkSignals) -> LinkSignals {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let mercury = link.lost.take();
        let mut stop = self.clone();
        tokio::spawn(async move {
            let mercury_lost = async {
                if let Some(mut m) = mercury {
                    if m.wait_for(|v| *v).await.is_ok() {
                        return;
                    }
                }
                // No link signal, or its sender is gone: never fires.
                std::future::pending::<()>().await
            };
            let grace_over = async {
                stop.requested().await;
                tokio::time::sleep(stop.remaining()).await;
            };
            tokio::select! {
                _ = mercury_lost => {}
                _ = grace_over => {}
                // The session ended and dropped its signals.
                _ = tx.closed() => return,
            }
            let _ = tx.send(true);
        });
        link.lost = Some(rx);
        // Station #688: the radio claim ends the session `Preempted`.
        link.preempt = Some(self.claim.rx.clone());
        link
    }

    /// Take the current session down while stopping: drain for at most
    /// `drain` (capped at what is left of the grace), DISCONNECT, and wait
    /// at most a few more seconds for Mercury to confirm (it may hold
    /// `DISCONNECTED` for minutes).
    ///
    /// The radio claim (station #688) cuts the drain here too: held, or set
    /// while the drain runs, it makes the drain 0. Set while this waits for
    /// `DISCONNECTED` after a `DISCONNECT`, it sends `ABORT` (station #849).
    async fn disconnect(&self, t: &mut tnc::StationTnc, drain: Duration) {
        let mut drain = drain.min(self.remaining());
        loop {
            if self.claim.held() && !drain.is_zero() {
                log("station", "radio claim: teardown with drain 0");
                drain = Duration::ZERO;
            }
            let bound = drain + Duration::from_secs(5);
            let how = self.hangup();
            let claim = self.claim.clone();
            tokio::select! {
                r = tokio::time::timeout(bound, t.ctl.drain_and_hang_up(drain, how)) => {
                    if r.is_err() {
                        log("station", "stopping: no DISCONNECTED confirmation in time");
                    }
                    return;
                }
                // Cut the drain, or the wait for `DISCONNECTED` after a
                // `DISCONNECT` (station #849): go round again, with drain 0
                // and `ABORT`.
                _ = claim.taken(), if how == tnc::Hangup::Disconnect => claim_cuts(drain),
            }
        }
    }

    /// How a teardown ends the link (station #849): `ABORT` while the
    /// radio claim is held, so Mercury drops what its buffer still holds
    /// instead of sending it all first; `DISCONNECT` otherwise (a stop, a
    /// lost link, a normal end).
    fn hangup(&self) -> tnc::Hangup {
        if self.claim.held() {
            tnc::Hangup::Abort
        } else {
            tnc::Hangup::Disconnect
        }
    }

    /// `StationTnc::end_session`, unless a stop is or becomes requested:
    /// then the teardown is cut to [`Stop::disconnect`], so a Mercury that
    /// holds `DISCONNECTED` (or a long drain) cannot outlast the bound.
    ///
    /// While the radio claim is held the drain is 0: `ABORT` at once, with
    /// no wait for Mercury's buffer to empty (stations #688 and #849). A claim
    /// set during a drain cuts it the same way, and so does one set while
    /// the teardown waits for `DISCONNECTED` after a `DISCONNECT`: Mercury
    /// may still be sending its whole buffer then.
    async fn end_session(&mut self, t: &mut tnc::StationTnc, drain: Duration) -> Ended {
        let mut drain = drain;
        while self.reason().is_none() {
            if self.claim.held() && !drain.is_zero() {
                log("station", "radio claim: teardown with drain 0");
                drain = Duration::ZERO;
            }
            let how = self.hangup();
            let claim = self.claim.clone();
            let res = tokio::select! {
                r = t.end_session_with(drain, how) => Some(r),
                _ = self.requested() => None,
                // Cut the drain, or the wait for `DISCONNECTED` after a
                // `DISCONNECT` (station #849): go round again, with drain 0
                // and `ABORT`.
                _ = claim.taken(), if how == tnc::Hangup::Disconnect => {
                    claim_cuts(drain);
                    continue;
                }
            };
            match res {
                Some(Ok(())) => return Ended::Ok,
                Some(Err(e)) => return Ended::TncLost(e),
                None => break,
            }
        }
        self.disconnect(t, drain).await;
        Ended::Stopping
    }
}

/// Log a claim that cut a teardown with drain 0 already (station #849); a
/// drain the claim cuts is logged where the drain is set to 0.
fn claim_cuts(drain: Duration) {
    if drain.is_zero() {
        log(
            "station",
            "radio claim: the wait for DISCONNECTED is cut: ABORT",
        );
    }
}

/// How [`Stop::end_session`] left the TNC.
enum Ended {
    /// Session ended; listening again.
    Ok,
    /// Stopping: the session was taken down; leave the loop.
    Stopping,
    /// The data port could not be reopened.
    TncLost(std::io::Error),
}

/// Record what one answered (responder) session settled in Station mode.
fn record_answer(spool: &Spool, rep: &ResponderReport) {
    record_given_at(&spool.given_log(), rep);
}

/// Answer an inbound session from `peer`: responder with its outbox when it
/// is a known peer, else disconnect at once; then hand off what it stored.
/// Gives the time on the link (session and teardown, not the hand-off,
/// station #643) and `Err` when the TNC is lost.
async fn answer(
    spool: &Spool,
    rcfg: &ResponderConfig,
    store: &ItemStore,
    t: &mut tnc::StationTnc,
    peer: &str,
    last_call: &mut HashMap<String, std::time::Instant>,
    stop: &Stop,
) -> (Spent, Result<(), ()>) {
    let started = Instant::now();
    let (r, tx, moved) = answer_link(spool, rcfg, store, t, peer, last_call, stop).await;
    let mut spent = Spent::with_tx(started, tx);
    spent.ran = moved;
    if r.is_ok() {
        spool.deliver_pending(store).await;
    }
    (spent, r)
}

/// [`answer`] up to the end of the session's teardown, with our TX time
/// on the link (station #714).
async fn answer_link(
    spool: &Spool,
    rcfg: &ResponderConfig,
    store: &ItemStore,
    t: &mut tnc::StationTnc,
    peer: &str,
    last_call: &mut HashMap<String, std::time::Instant>,
    stop: &Stop,
) -> (Result<(), ()>, Tx, Option<Ran>) {
    let mut stop = stop.clone();
    let ptt = link_meter(t);
    let mut moved = None;
    let known = valid_peer(peer) && spool.out(peer).is_dir();
    let drain = if stop.claim.held() {
        // Station #688: the radio is claimed; take the call down unanswered.
        log(
            "station",
            &format!("answer {peer}: not answered: the radio is claimed (emergency)"),
        );
        Duration::ZERO
    } else if !known {
        log(
            "station",
            &format!("refusing call from unknown peer {peer:?}"),
        );
        // Nothing was sent, so there is nothing to drain: disconnect now.
        Duration::ZERO
    } else {
        let outbox = Outbox {
            dir: spool.out(peer),
            sent: spool.sent(peer),
            received: Some(ReceivedLog {
                log: spool.state().join("custody-received.jsonl"),
                peer: peer.to_string(),
            }),
            relay: Some((spool.relay.clone(), spool.policy.clone())),
        };
        let mut signals = stop.session_signals(t.ctl.signals());
        let live = show_session(spool, UsageSide::Answered, &t.ctl, &mut signals);
        let backlog = t.ctl.tx_backlog();
        let data = match t.data() {
            Ok(d) => d,
            Err(e) => {
                log("station", &e.to_string());
                return (Err(()), link_tx(&ptt), None);
            }
        };
        let (r, w) = data.split();
        let adm = Admission::new(spool, store, peer);
        let admit = |e: &wire::OfferEntry| adm.admit(e);
        let check = |e: &wire::OfferEntry, d: &[u8]| adm.check(e, d);
        let wanted = std::sync::Mutex::new(Vec::new());
        let wants = |e: &wire::OfferEntry| spool.wants_noting(e, &wanted);
        let inbox = Inbox {
            select: &wants,
            ..Inbox::admitting(store, &admit).checking(&check)
        };
        // At 0.3 the HELLO must name this callsign: authentication is bound
        // to the peer whose outbox and records this call uses.
        let rcfg = ResponderConfig {
            peer: Some(peer.to_string()),
            ..rcfg.clone()
        };
        let (rep, outbound) =
            Outbox::respond_with_items(Some(&outbox), &rcfg, inbox, signals, r, w).await;
        drop(live);
        let preempted = preempted_at_claim(&rep.end, &backlog);
        if let (SessionEnd::Preempted { phase }, Some(p)) = (&rep.end, &preempted) {
            log("station", &preempted_line("answer", peer, phase, p));
        }
        // Station #788: whose mail the session moved, read before the
        // hand-off can take received items out of the store.
        moved = Some(Ran {
            moved: spool.moved(
                store,
                &outbound,
                &rep.item_bytes_sent_by_fp,
                &rep.item_bytes_received_by_fp,
            ),
            preempted,
        });
        adm.finish("answered", admission_commits(rep.version, &rep.peer_auth));
        record_answer(spool, &rep);
        spool.note_givers(peer, &rep.custody_given);
        let wanted = wanted.into_inner().unwrap_or_else(|p| p.into_inner());
        spool.record_transit(store, &wanted, &rep.custody_given);
        last_call.insert(peer.to_string(), std::time::Instant::now());
        Duration::from_secs(600)
    };
    // Stopping: no reconnect and no hand-off now; the next start hands off
    // what this session stored.
    let (ended, tx) = end_metered(&mut stop, t, drain, &ptt).await;
    let r = match ended {
        Ended::Ok => Ok(()),
        Ended::Stopping => Err(()),
        Ended::TncLost(e) => {
            log("station", &e.to_string());
            Err(())
        }
    };
    (r, tx, moved)
}

/// The log line for a session the radio claim ended (station #688): `what`
/// is `call` (placed) or `answer`. It ends with Mercury's backlog at the
/// claim, `tnc_buffered=N` or `tnc_buffered=unknown` (station #850).
fn preempted_line(what: &str, peer: &str, phase: &str, at_claim: &Preempted) -> String {
    format!(
        "{what} {peer}: preempted by the scheduler in phase {phase} (emergency), {}",
        at_claim.log_field()
    )
}

/// For a session the radio claim ended, Mercury's last `BUFFER` (station
/// #850): the bytes it still held to send. It is read as the session ends
/// on the claim, before the teardown: a moment after the claim, so a
/// `BUFFER` line Mercury sent in between is the one given. `None` for any
/// other end.
fn preempted_at_claim(end: &SessionEnd, backlog: &tnc::TxBacklog) -> Option<Preempted> {
    matches!(end, SessionEnd::Preempted { .. }).then(|| Preempted {
        tnc_buffered: backlog.bytes(),
    })
}

/// What a session that ran leaves for its usage row: the bytes it moved
/// (station #788) and, if the radio claim ended it, the TNC's backlog at
/// the claim (station #850).
struct Ran {
    moved: Moved,
    preempted: Option<Preempted>,
}

/// Show the session `signals` are for in the status API while the returned
/// value is held (station #810). A display that can't be written is logged,
/// and the session runs without it.
fn show_session(
    spool: &Spool,
    side: UsageSide,
    ctl: &tnc::Control,
    signals: &mut LinkSignals,
) -> Option<LiveDisplay> {
    let watch = SessionWatch::new();
    signals.watch = Some(watch.clone());
    match LiveDisplay::start(&spool.state(), side, watch, Some(ctl.tx_backlog())) {
        Ok(live) => Some(live),
        Err(e) => {
            log("station", &format!("session display: {e}"));
            None
        }
    }
}

/// The `custody-received.jsonl` record for outbound item `name` in `queue`
/// (`out/PEER`), which `peer` answered with `st`: on our call (`record_call`)
/// or when the peer called and pulled it (`Outbox::respond`, station #553).
/// One shape for both, so the status API joins either.
fn custody_received_record(
    peer: &str,
    queue: &Path,
    name: &str,
    item: &OutItem,
    st: oceanmail_station::ocp::wire::CustodyStatus,
    peer_auth: &session::PeerAuthStatus,
) -> serde_json::Value {
    // Station #665 (#226 N3): only the header block is decompressed, up to
    // MAX_HEAD_BYTES, not the whole item after every session.
    let id = message_head(&item.data, MAX_HEAD_BYTES)
        .ok()
        .and_then(|head| message_id(&head));
    let mut rec = with_message_id(
        serde_json::json!({"peer": peer, "name": name,
            "fp": hex(&item.entry().fp), "status": st as u8,
            "peer_auth": peer_auth}),
        id,
    );
    // Station #113: the Postfix queue id `enqueue` kept, and when it
    // queued the item, so the status API can join the observation.
    if let Some(qid) = read_queue_id(queue, name) {
        rec["queue_id"] = serde_json::json!(qid);
        if let Some(at) = enqueued_at_unix(name) {
            rec["enqueued_at_unix"] = serde_json::json!(at);
        }
    }
    rec
}

/// Record what one caller session settled: custody received per offered
/// item (moving stored items to sent/), and custody given per pulled item.
fn record_call(
    spool: &Spool,
    peer: &str,
    names: &[String],
    items: &[OutItem],
    rep: &session::CallerReport,
) {
    let queue = spool.out(peer);
    let clog = spool.state().join("custody-received.jsonl");
    for (i, st) in rep.custody.iter().enumerate() {
        if let Some(st) = st {
            jlog(
                &clog,
                custody_received_record(peer, &queue, &names[i], &items[i], *st, &rep.peer_auth),
            );
            if *st == session_stored() {
                let sent = spool.sent(peer);
                let _ = fs::create_dir_all(&sent);
                if let Err(e) = fs::rename(queue.join(&names[i]), sent.join(&names[i])) {
                    log("station", &format!("{}: {e}", names[i]));
                } else {
                    // Recorded above; the item is no longer queued.
                    let _ = fs::remove_file(queue_id_file(&queue, &names[i]));
                }
            }
        }
    }
    spool.note_givers(peer, &rep.custody_given);
    let glog = spool.given_log();
    for e in &rep.custody_given {
        jlog(
            &glog,
            serde_json::json!({"peer": peer, "fp": e.fp, "size": e.size,
                "status": e.status as u8, "repeat": e.repeat, "direction": "pulled",
                "peer_auth": rep.peer_auth}),
        );
    }
}

/// `state-check --state-db PATH` (station #644): one line on whether the
/// link's scheduler state reads back, and one on its airtime ledger
/// (station #733), for `oceanmail-station-doctor`. Read-only. Exit 0 both
/// readable (or nothing stored yet), 1 either refused (no automatic calls,
/// or no start), 2 the database can't be opened.
fn do_state_check(a: &Args) -> Result<u8, String> {
    let db = a.req("state-db")?;
    let scheduler = match check_store(Path::new(db)) {
        Ok(StoreCheck::Readable {
            routes,
            backing_off,
        }) => {
            println!(
                "scheduler state readable: {routes} peer(s) on record, {backing_off} backing off"
            );
            0
        }
        Ok(StoreCheck::NoState) => {
            println!("scheduler state readable: none stored yet");
            0
        }
        Ok(StoreCheck::Refused { reason }) => {
            println!("scheduler state refused: {reason}");
            1
        }
        Err(e) => {
            println!("cannot open {db}: {e}");
            return Ok(2);
        }
    };
    // The airtime ledger (station #733): the link doesn't start on one it
    // refuses, so that is a refusal too.
    let ledger = match check_ledger(Path::new(db), today_utc()) {
        Ok(LedgerCheck::Readable(day)) => {
            println!("airtime: {}", day.summary());
            0
        }
        Ok(LedgerCheck::NoTable) => {
            println!("airtime: none yet");
            0
        }
        Ok(LedgerCheck::Refused { reason }) => {
            println!("airtime: refused ({reason})");
            1
        }
        // The link starts and meters; only today's totals are unknown, as
        // its start-up line says (Codex P2 on #743).
        Ok(LedgerCheck::DayUnreadable { reason }) => {
            println!("airtime: today unknown ({reason})");
            0
        }
        Err(e) => {
            println!("cannot open {db}: {e}");
            return Ok(2);
        }
    };
    Ok(scheduler.max(ledger))
}

/// Open route admission for `--state-db PATH` (station #625). Off without
/// it: every call is placed as before. The backoff values are the
/// `StationPolicy` settings (`OCEANMAIL_ROUTE_BACKOFF_BASE_SECS`,
/// `OCEANMAIL_ROUTE_BACKOFF_CAP_SECS`). A database that can't be opened
/// stops start-up; a store that can't be read back starts with no
/// automatic calls (D2 on #21).
fn route_admission(db: Option<&str>, now: Duration) -> Result<Option<OcpScheduler>, String> {
    let Some(db) = db else {
        log(
            "station",
            "route admission: off (no --state-db): every due call is placed",
        );
        return Ok(None);
    };
    let policy = StationPolicy::from_env().map_err(|e| format!("station policy: {e}"))?;
    let routes = OcpScheduler::open(Path::new(db), policy.route_attempts, now)
        .map_err(|e| format!("--state-db {db}: {e}"))?;
    log("station", &format!("{} ({db})", routes.summary(now)));
    Ok(Some(routes))
}

/// The lease and airtime ledger of `--state-db` (station #643), and the
/// Band 2 settings its calls select with (station #645).
struct Metering {
    ledger: AirtimeLedger,
    /// Per-session account bytes and airtime (station #788).
    sessions: SessionUsageLog,
    /// Each route's measured Band 2 throughput (station #805).
    rates: MeasuredRates,
    lease: LeasePolicy,
    band2: Band2Policy,
}

/// `StationPolicy`'s Band 2 settings for the calls this Station places
/// (station #645, Primary's D4 ruling on #21).
#[derive(Clone, Copy)]
struct Band2Policy {
    selection: SelectionPolicy,
    teardown_reserve: Duration,
    estimate_bps: u64,
    /// Station #817: what counts toward a route's tier, the per-tier cost
    /// multipliers, and the survival relay rule's limits.
    tier_rules: TierRules,
    tier_weights: TierWeights,
    tier_use: TierUse,
}

/// Open the lease per call and the airtime ledger for `--state-db PATH`
/// (station #643). Off without it: calls dial as before and nothing is
/// metered. A database that can't be opened stops start-up.
fn airtime_select(db: Option<&str>) -> Result<Option<Metering>, String> {
    let Some(db) = db else {
        log(
            "station",
            "lease per call: off (no --state-db): no lease, airtime not metered",
        );
        return Ok(None);
    };
    let policy = StationPolicy::from_env().map_err(|e| format!("station policy: {e}"))?;
    let ledger = AirtimeLedger::open(Path::new(db)).map_err(|e| format!("--state-db {db}: {e}"))?;
    // Station #734: the ledger keeps KEEP_DAYS days before today. A failed
    // prune is logged; the link still meters.
    match ledger.prune(today_utc()) {
        Ok(0) => {}
        Ok(n) => log(
            "station",
            &format!("airtime: pruned {n} day(s) older than {KEEP_DAYS} days"),
        ),
        Err(e) => log("station", &format!("airtime: prune failed ({e})")),
    }
    // Station #788: one row per session, kept KEEP_DAYS days as the ledger.
    let (sessions, pruned) = SessionUsageLog::open(Path::new(db), now_unix_ms())
        .map_err(|e| format!("--state-db {db}: {e}"))?;
    if pruned > 0 {
        log(
            "station",
            &format!("session usage: pruned {pruned} session(s) older than {KEEP_DAYS} days"),
        );
    }
    // Station #805: the routes' measured throughput, the last
    // OCEANMAIL_TIER_WINDOW_SAMPLES calls each.
    let rates = MeasuredRates::open(Path::new(db), policy.tier_window_samples)
        .map_err(|e| format!("--state-db {db}: {e}"))?;
    log("station", &rates.summary());
    let today = ledger
        .day(today_utc())
        .map(|d| d.summary())
        .unwrap_or_else(|e| format!("today unknown ({e})"));
    log(
        "station",
        &format!(
            "lease per call: on, {}s per placed call, dial attempts up to {}s; \
             airtime {today} ({db})",
            policy.lease.duration().as_secs(),
            CallLease::begin(policy.lease).1.as_secs()
        ),
    );
    log(
        "station",
        &format!(
            "band 2 selection: on, up to {} item(s) per call, {}s teardown reserve, \
             cost at each route's measured rate, else estimated at {} bit/s",
            policy.band2.max_turns,
            policy.teardown_reserve.as_secs(),
            policy.band2_estimate_bps
        ),
    );
    Ok(Some(Metering {
        ledger,
        sessions,
        rates,
        lease: policy.lease,
        band2: Band2Policy {
            selection: policy.band2,
            teardown_reserve: policy.teardown_reserve,
            estimate_bps: policy.band2_estimate_bps,
            tier_rules: TierRules {
                thresholds: policy.tier_thresholds,
                max_age: policy.tier_use.sample_max_age,
                min_sample_bytes: policy.tier_use.min_sample_bytes,
            },
            tier_weights: policy.tier_weights,
            tier_use: policy.tier_use,
        },
    }))
}

/// Now as Unix milliseconds, for the airtime ledger.
fn now_unix_ms() -> i64 {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    i64::try_from(ms).unwrap_or(i64::MAX)
}

/// Today's UTC day number, for the airtime ledger.
fn today_utc() -> i64 {
    utc_day(now_unix_ms().div_euclid(1000))
}

/// Time on the link and when it ended, taken together at the end of
/// teardown, so a hand-off after it moves neither (station #643), and our
/// own TX time on it from Mercury's PTT lines (station #714).
struct Spent {
    took: Duration,
    ended_unix_ms: i64,
    tx: Tx,
    /// What the session moved, per account (station #788), and its preempt
    /// (station #850); `None` when no session ran (a failed dial, a refused
    /// caller).
    ran: Option<Ran>,
}

/// A reading of our TX time, and the same figure per UTC day it was keyed
/// on (station #755).
#[derive(Clone, Debug, Default)]
struct Tx {
    time: TxTime,
    days: tnc::TxDays,
}

impl From<(TxTime, tnc::TxDays)> for Tx {
    fn from((time, days): (TxTime, tnc::TxDays)) -> Self {
        Tx { time, days }
    }
}

impl Spent {
    /// Wall time only: no PTT count was read.
    fn since(started: Instant) -> Self {
        Self::with_tx(started, Tx::default())
    }

    fn with_tx(started: Instant, tx: Tx) -> Self {
        Spent {
            took: started.elapsed(),
            ended_unix_ms: now_unix_ms(),
            tx,
            ran: None,
        }
    }

    /// What the ledger is charged (station #714): our measured TX time
    /// when the TNC sent PTT lines, else the wall time as an estimate.
    fn cost(&self) -> AirtimeCost {
        match self.tx.time.tx_ms {
            Some(ms) => AirtimeCost::Measured(Duration::from_millis(ms)),
            None => AirtimeCost::Estimated(self.took),
        }
    }
}

/// The PTT count of the link a session runs on (station #714): the
/// meter, pinned to the `CONNECTED` just taken. Read it with [`link_tx`]
/// after the teardown, which gives the count at that link's
/// `DISCONNECTED`: the dial's CALLs or the ACCEPT, the session and the
/// teardown's drain.
fn link_meter(t: &tnc::StationTnc) -> Option<(tnc::PttMeter, u64)> {
    t.ctl.signals().ptt.map(|m| {
        let link = m.link();
        (m, link)
    })
}

fn link_tx(m: &Option<(tnc::PttMeter, u64)>) -> Tx {
    m.as_ref()
        .map(|(m, link)| Tx::from(m.tx_time_by_day_on(*link)))
        .unwrap_or_default()
}

/// [`Stop::end_session`], and the link's TX count at its end: read again
/// after the teardown, which gives the figure at the link's
/// `DISCONNECTED` (the drain included), but never less than the reading
/// before it. Without a `DISCONNECTED` (the TNC was lost, or a stop cut
/// the teardown) the count may have started again, and the reading
/// before the teardown stands.
async fn end_metered(
    stop: &mut Stop,
    t: &mut tnc::StationTnc,
    drain: Duration,
    ptt: &Option<(tnc::PttMeter, u64)>,
) -> (Ended, Tx) {
    let before = link_tx(ptt);
    let ended = stop.end_session(t, drain).await;
    (ended, later_tx(before, link_tx(ptt)))
}

/// The larger of two readings of one link's TX count: it only grows until
/// the link's `DISCONNECTED`. A reading with PTT lines beats one without.
fn later_tx(a: Tx, b: Tx) -> Tx {
    if b.time.tx_ms > a.time.tx_ms {
        b
    } else {
        a
    }
}

/// Add a placed call or answered session to the airtime ledger, and log
/// the day's totals. The charge is our TX time measured from the PTT
/// lines, on the UTC day each part of it was keyed on (station #755), or
/// the wall time when the TNC sent none (station #714), split at UTC
/// midnight by when the call ended; the line says which. A failed save is
/// logged; airtime is never a reason to refuse or cut a call.
fn meter(m: Option<&Metering>, kind: Airtime, peer: &str, spent: Spent) {
    let Some(m) = m else { return };
    let what = match kind {
        Airtime::Placed => "placed call",
        Airtime::Answered => "answered",
    };
    let cost = spent.cost();
    let how = match cost {
        AirtimeCost::Measured(_) => format!(
            "measured TX ({} keydown(s), {}s on the link)",
            spent.tx.time.keydowns,
            spent.took.as_secs()
        ),
        AirtimeCost::Estimated(_) => "estimated from wall time (no PTT lines)".to_string(),
    };
    let added = match cost {
        AirtimeCost::Measured(_) if !spent.tx.days.is_empty() => {
            let days: Vec<(i64, Duration)> = spent
                .tx
                .days
                .iter()
                .map(|(day, ms)| (*day, Duration::from_millis(*ms)))
                .collect();
            m.ledger.add_days(spent.ended_unix_ms, kind, &days)
        }
        _ => m
            .ledger
            .add_ending(spent.ended_unix_ms, kind, cost.duration()),
    };
    match added {
        Ok(saved) => {
            log(
                "station",
                &format!(
                    "airtime: {what} {peer} {}s {how}; {}",
                    cost.duration().as_secs(),
                    saved.today.summary()
                ),
            );
            // Station #757: the addition is saved; the prune is tried
            // again with the next one.
            if let Some(e) = saved.prune_error {
                log("station", &format!("airtime: prune failed ({e})"));
            }
        }
        Err(e) => log(
            "station",
            &format!("airtime: {what} {peer}: save failed: {e}"),
        ),
    }
    // Station #788: the session itself, with the bytes it moved per
    // account, charged the same airtime. Counting only: a failed save is
    // logged and nothing is refused.
    if let Some(Ran { moved, preempted }) = spent.ran {
        let side = match kind {
            Airtime::Placed => UsageSide::Placed,
            Airtime::Answered => UsageSide::Answered,
        };
        let usage = SessionUsage {
            ended_unix_ms: spent.ended_unix_ms,
            peer: peer.to_string(),
            side,
            airtime: cost.duration(),
            airtime_measured: matches!(cost, AirtimeCost::Measured(_)),
            moved,
            preempted,
        };
        match m.sessions.record(&usage) {
            Ok(id) => log(
                "station",
                &format!(
                    "session usage: {what} {peer} #{id}: sent {} B, received {} B, {} account row(s)",
                    usage.moved.sent,
                    usage.moved.received,
                    usage.moved.by_account.len()
                ),
            ),
            Err(e) => log(
                "station",
                &format!("session usage: {what} {peer}: save failed: {e}"),
            ),
        }
    }
}

/// Whether a due call to `peer` may be placed now. A peer backing off is
/// logged once per retry time; with the state unknown nothing is placed
/// (the start-up line already says so).
fn call_admitted(
    routes: Option<&OcpScheduler>,
    peer: &str,
    now: Duration,
    denied_logged: &mut HashMap<String, Duration>,
) -> bool {
    let Some(routes) = routes else { return true };
    match routes.gate(peer, now) {
        CallGate::Admit => {
            denied_logged.remove(peer);
            true
        }
        CallGate::StateUnknown => false,
        CallGate::Deny { retry_not_before } => {
            if denied_logged.get(peer) != Some(&retry_not_before) {
                denied_logged.insert(peer.to_string(), retry_not_before);
                log(
                    "station",
                    &format!(
                        "call {peer}: backing off, retry in {}s",
                        retry_not_before.saturating_sub(now).as_secs()
                    ),
                );
            }
            false
        }
    }
}

/// Record a call's outcome for its route. A failed save is logged; the
/// outcome stays in memory (the stricter state) and is saved again at the
/// next idle pass.
fn record_call_outcome(
    routes: Option<&mut OcpScheduler>,
    peer: &str,
    now: Duration,
    outcome: CallOutcome,
) {
    if let Some(routes) = routes {
        if let Err(e) = routes.record(peer, now, outcome) {
            log("station", &format!("route admission: {peer}: {e}"));
        }
    }
}

/// Save the throughput a placed call measured for its route (station #805).
/// A failed save is logged and the sample dropped: the route keeps its
/// rate (D2 on #21).
fn record_throughput(
    metering: Option<&mut Metering>,
    peer: &str,
    sample: Option<ThroughputSample>,
) {
    let (Some(m), Some(sample)) = (metering, sample) else {
        return;
    };
    if let Err(e) = m.rates.record(peer, sample, now_unix_ms().div_euclid(1000)) {
        log("station", &format!("measured throughput: {peer}: {e}"));
    }
}

/// One caller session on an established link: offer the peer's queue,
/// pull everything it offers back, and the throughput it measured when it
/// handed items over ([`sample_of_call`]).
async fn call_peer(
    spool: &Spool,
    cfg: &CallerConfig,
    store: &ItemStore,
    peer: &str,
    t: &mut tnc::StationTnc,
    stop: &Stop,
    band2: Option<Band2Turn<'_>>,
) -> (u8, CallOutcome, Option<Ran>, Option<ThroughputSample>) {
    let (names, items) = match select_queue(spool, peer, cfg.band, band2) {
        Ok(q) => q,
        Err(e) => {
            log("station", &format!("queue {peer}: {e}"));
            return (64, CallOutcome::Local, None, None);
        }
    };
    if let Err(e) = session::check_items(cfg, &items) {
        log("station", &format!("queue {peer}: {e}"));
        return (64, CallOutcome::Local, None, None);
    }
    let mut signals = stop.session_signals(t.ctl.signals());
    let live = show_session(spool, UsageSide::Placed, &t.ctl, &mut signals);
    let backlog = t.ctl.tx_backlog();
    let Ok(data) = t.data() else {
        return (2, CallOutcome::Local, None, None);
    };
    let (r, w) = data.split();
    let adm = Admission::new(spool, store, peer);
    let admit = |e: &wire::OfferEntry| adm.admit(e);
    let check = |e: &wire::OfferEntry, d: &[u8]| adm.check(e, d);
    let wanted = std::sync::Mutex::new(Vec::new());
    let wants = |e: &wire::OfferEntry| spool.wants_noting(e, &wanted);
    let inbox = Inbox {
        select: &wants,
        ..Inbox::admitting(store, &admit).checking(&check)
    };
    let rep = match session::call_exchange(cfg, &items, Some(inbox), signals, r, w).await {
        Ok(rep) => rep,
        Err(e) => {
            log("station", &format!("call {peer}: {e}"));
            return (2, CallOutcome::Local, None, None);
        }
    };
    drop(live);
    let preempted = preempted_at_claim(&rep.end, &backlog);
    if let (SessionEnd::Preempted { phase }, Some(p)) = (&rep.end, &preempted) {
        log("station", &preempted_line("call", peer, phase, p));
    }
    // Station #788: whose mail the session moved, read before the
    // hand-off can take received items out of the store.
    let moved = spool.moved(
        store,
        &items,
        &rep.item_bytes_sent_by_fp,
        &rep.item_bytes_received_by_fp,
    );
    adm.finish("pulled", admission_commits(rep.version, &rep.peer_auth));
    record_call(spool, peer, &names, &items, &rep);
    let wanted = wanted.into_inner().unwrap_or_else(|p| p.into_inner());
    spool.record_transit(store, &wanted, &rep.custody_given);
    log(
        "station",
        &format!(
            "call {peer}: {} version {:?} custody {}/{} pulled {}",
            rep.end,
            rep.version,
            rep.custody
                .iter()
                .filter(|c| **c == Some(session_stored()))
                .count(),
            items.len(),
            rep.custody_given.len()
        ),
    );
    (
        send_exit(&rep),
        CallOutcome::of_session(&rep),
        Some(Ran { moved, preempted }),
        sample_of_call(&rep),
    )
}

#[cfg(test)]
mod preempted_line_tests {
    use super::*;

    /// Station #850: the preempted line ends with Mercury's backlog at the
    /// claim, or `unknown` when it sent no `BUFFER` on this link.
    #[test]
    fn the_preempted_line_gives_the_backlog_or_unknown() {
        let known = Preempted {
            tnc_buffered: Some(16_671),
        };
        assert_eq!(
            preempted_line("call", "peerb", "custody", &known),
            "call peerb: preempted by the scheduler in phase custody (emergency), \
             tnc_buffered=16671"
        );
        let unknown = Preempted { tnc_buffered: None };
        assert_eq!(
            preempted_line("answer", "peerb", "items", &unknown),
            "answer peerb: preempted by the scheduler in phase items (emergency), \
             tnc_buffered=unknown"
        );
    }

    /// Only a preempted session gets a backlog: any other end has none, so
    /// its usage row says not preempted.
    #[test]
    fn only_a_preempted_end_reads_the_backlog() {
        let ctl_less = tnc::TxBacklog::default();
        assert_eq!(
            preempted_at_claim(&SessionEnd::Preempted { phase: "items" }, &ctl_less),
            Some(Preempted { tnc_buffered: None })
        );
        assert_eq!(preempted_at_claim(&SessionEnd::Complete, &ctl_less), None);
    }
}

#[cfg(test)]
mod mail_item_tests {
    use super::*;

    #[test]
    fn mail_item_round_trip() {
        let item = mail_item(
            "a@x.test",
            &["b@y.test".into(), "c@y.test".into()],
            b"Subject: hi\n\nbody\n\nmore\n",
        );
        let (s, r, m) = parse_mail_item(&item).unwrap();
        assert_eq!(s, "a@x.test");
        assert_eq!(r, vec!["b@y.test", "c@y.test"]);
        assert_eq!(&*m, b"Subject: hi\n\nbody\n\nmore\n");
        let null = mail_item("", &["b@y.test".into()], b"x");
        assert_eq!(parse_mail_item(&null).unwrap().0, "<>");
    }

    #[test]
    fn mail_item_refuses_option_and_shell_syntax() {
        for bad in ["-oQ/tmp", "a b@x", "a@x;rm", "", "a@"] {
            let item = mail_item("a@x.test", &[bad.into()], b"x");
            assert!(parse_mail_item(&item).is_err(), "{bad}");
        }
        assert!(parse_mail_item(b"OCEANMAIL-MAIL 3\nfrom a@x\nrcpt b@y\n\nx").is_err());
        // Version 2 with a body that is not xz.
        assert!(parse_mail_item(b"OCEANMAIL-MAIL 2\nfrom a@x\nrcpt b@y\n\nx").is_err());
        // An unknown keyword (station #248: its exact error).
        assert_eq!(
            parse_err(b"OCEANMAIL-MAIL 1\nfrom a@x\nrcpt b@y\nexec x\n\nx"),
            r#"bad header line "exec x""#
        );
        assert!(parse_mail_item(b"OCEANMAIL-MAIL 1\nfrom -f@x\nrcpt b@y\n\nx").is_err());
    }

    const NOT_ITEM: &str = "not an OCEANMAIL-MAIL 1 or 2 item";

    #[track_caller]
    fn parse_err(item: &[u8]) -> String {
        parse_mail_item(item).unwrap_err().to_string()
    }

    /// Station #129: each malformed version 1 item is refused with its own
    /// error, not just any error.
    #[test]
    fn malformed_mail_items_are_refused_with_the_reason() {
        // Missing header line: the item starts straight with `from`.
        assert_eq!(parse_err(b"from a@x.test\nrcpt b@y.test\n\nx"), NOT_ITEM);
        // Wrong version lines.
        for magic in [
            "OCEANMAIL-MAIL 3",
            "OCEANMAIL-MAIL 0",
            "OCEANMAIL-MAIL",
            "oceanmail-mail 1",
            " OCEANMAIL-MAIL 1",
        ] {
            let item = format!("{magic}\nfrom a@x.test\nrcpt b@y.test\n\nx");
            assert_eq!(parse_err(item.as_bytes()), NOT_ITEM, "{magic:?}");
        }
        // No `from`.
        assert_eq!(
            parse_err(b"OCEANMAIL-MAIL 1\nrcpt b@y.test\n\nx"),
            "no sender"
        );
        // A second `from` is not a header line the format has.
        assert_eq!(
            parse_err(b"OCEANMAIL-MAIL 1\nfrom a@x.test\nfrom c@x.test\nrcpt b@y.test\n\nx"),
            r#"bad header line "from c@x.test""#
        );
        // No `rcpt`.
        assert_eq!(
            parse_err(b"OCEANMAIL-MAIL 1\nfrom a@x.test\n\nx"),
            "no recipients"
        );
        // Missing blank separator: the headers never end.
        assert_eq!(
            parse_err(b"OCEANMAIL-MAIL 1\nfrom a@x.test\nrcpt b@y.test\nx"),
            "no header end"
        );
        assert_eq!(parse_err(b""), "no header end");
        // A header line with no value, or an unknown keyword.
        assert_eq!(
            parse_err(b"OCEANMAIL-MAIL 1\nfrom a@x.test\nrcpt\n\nx"),
            r#"bad header line "rcpt""#
        );
        assert_eq!(
            parse_err(b"OCEANMAIL-MAIL 1\nfrom a@x.test\nrcpt b@y.test\nexec x\n\nx"),
            r#"bad header line "exec x""#
        );
        // `rcpt ` with a trailing space and no value (station #248).
        assert_eq!(
            parse_err(b"OCEANMAIL-MAIL 1\nfrom a@x.test\nrcpt \n\nx"),
            r#"bad recipient """#
        );
        // Missing separator, with a blank line later in the message: the
        // first body line is read as a header line (station #248).
        assert_eq!(
            parse_err(b"OCEANMAIL-MAIL 1\nfrom a@x.test\nrcpt b@y.test\nSubject: hi\n\nbody"),
            r#"bad header line "Subject: hi""#
        );
        // Headers that are not UTF-8.
        assert_eq!(
            parse_err(b"OCEANMAIL-MAIL 1\nfrom a@x.test\nrcpt b\xff@y.test\n\nx"),
            "header not UTF-8"
        );
    }

    /// The only length bound on a header line is the 320-byte address bound
    /// in `addr_ok`: one byte over it is refused, at it is accepted.
    #[test]
    fn header_address_over_the_length_bound_is_refused() {
        let at_bound = format!("{}@y.test", "a".repeat(320 - "@y.test".len()));
        let over = format!("a{at_bound}");
        assert_eq!((at_bound.len(), over.len()), (320, 321));

        let item = mail_item("a@x.test", std::slice::from_ref(&at_bound), b"x");
        assert_eq!(parse_mail_item(&item).unwrap().1, vec![at_bound.clone()]);

        let item = mail_item("a@x.test", std::slice::from_ref(&over), b"x");
        assert_eq!(parse_err(&item), format!("bad recipient {over:?}"));
        let item = mail_item(&over, &["b@y.test".into()], b"x");
        assert_eq!(parse_err(&item), format!("bad sender {over:?}"));
    }

    /// The item format is LF only. An all-CRLF item has no LF LF header end,
    /// and a stray CR in one header line makes that line's address invalid.
    #[test]
    fn crlf_header_lines_are_refused() {
        assert_eq!(
            parse_err(b"OCEANMAIL-MAIL 1\r\nfrom a@x.test\r\nrcpt b@y.test\r\n\r\nx"),
            "no header end"
        );
        assert_eq!(
            parse_err(b"OCEANMAIL-MAIL 1\r\nfrom a@x.test\nrcpt b@y.test\n\nx"),
            NOT_ITEM
        );
        assert_eq!(
            parse_err(b"OCEANMAIL-MAIL 1\nfrom a@x.test\r\nrcpt b@y.test\n\nx"),
            r#"bad sender "a@x.test\r""#
        );
        assert_eq!(
            parse_err(b"OCEANMAIL-MAIL 1\nfrom a@x.test\nrcpt b@y.test\r\n\nx"),
            r#"bad recipient "b@y.test\r""#
        );
        // CRLF inside the message itself is the message's own business.
        let msg = b"Subject: hi\r\n\r\nbody\r\n";
        let item = mail_item("a@x.test", &["b@y.test".into()], msg);
        assert_eq!(&*parse_mail_item(&item).unwrap().2, msg);
    }

    /// The header block ends at the first blank line. A message whose first
    /// line looks like an item header stays message, and adds no recipient.
    #[test]
    fn body_starting_with_header_like_lines_stays_body() {
        let msg = b"rcpt evil@z.test\nfrom evil@z.test\n\nOCEANMAIL-MAIL 1\n";
        let item = mail_item("a@x.test", &["b@y.test".into()], msg);
        let (sender, rcpts, body) = parse_mail_item(&item).unwrap();
        assert_eq!(sender, "a@x.test");
        assert_eq!(rcpts, vec!["b@y.test"]);
        assert_eq!(&*body, msg);
        // An empty message, and one that is only a blank line.
        for msg in [&b""[..], b"\n"] {
            let item = mail_item("a@x.test", &["b@y.test".into()], msg);
            assert_eq!(&*parse_mail_item(&item).unwrap().2, msg);
        }
    }

    /// Deterministic bytes that do not compress (xorshift).
    fn noise(n: usize) -> Vec<u8> {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    fn text_message() -> Vec<u8> {
        let mut m = b"From: a@x.test\r\nTo: b@y.test\r\nMessage-ID: <v2@x.test>\r\n\
                      DKIM-Signature: v=1; a=ed25519-sha256; d=x.test; s=s; b=abc\r\n\
                      Subject: noon report\r\n\r\n"
            .to_vec();
        for i in 0..40 {
            m.extend_from_slice(
                format!("Position report line {i}: all well aboard.\r\n").as_bytes(),
            );
        }
        m
    }

    /// An xz stream at a fast preset, for inputs too large for preset 9 in
    /// a debug build. The decoder does not care which preset made it.
    fn xz_fast(data: &[u8]) -> Vec<u8> {
        use liblzma::stream::{Action, Check, Status, Stream};
        let mut s = Stream::new_easy_encoder(0, Check::Crc64).unwrap();
        let mut out = Vec::with_capacity(data.len() / 100 + 4096);
        loop {
            let consumed = s.total_in() as usize;
            if out.len() == out.capacity() {
                out.reserve(out.capacity());
            }
            if s.process_vec(&data[consumed..], &mut out, Action::Finish)
                .unwrap()
                == Status::StreamEnd
            {
                return out;
            }
        }
    }

    #[test]
    fn xz_round_trip_empty_one_byte_incompressible_and_text() {
        for input in [Vec::new(), b"x".to_vec(), noise(64 * 1024), text_message()] {
            let xz = xz_compress(&input).unwrap();
            assert_eq!(&xz[..6], b"\xfd7zXZ\0", "xz stream magic");
            assert_eq!(&xz[6..8], b"\0\x04", "CRC64 check");
            assert_eq!(xz_decompress(&xz, MAX_MAIL_BYTES).unwrap(), input);
        }
    }

    #[test]
    fn xz_compress_is_deterministic() {
        let m = text_message();
        assert_eq!(xz_compress(&m).unwrap(), xz_compress(&m).unwrap());
        let rcpts = ["b@y.test".to_string()];
        assert_eq!(
            compressed_mail_item("a@x.test", &rcpts, &m),
            compressed_mail_item("a@x.test", &rcpts, &m)
        );
    }

    #[test]
    fn v2_item_round_trip_and_message_id() {
        let m = text_message();
        let rcpts = ["b@y.test".to_string(), "c@y.test".to_string()];
        let item = compressed_mail_item("a@x.test", &rcpts, &m);
        assert!(
            item.starts_with(b"OCEANMAIL-MAIL 2\nfrom a@x.test\nrcpt b@y.test\nrcpt c@y.test\n\n")
        );
        assert!(item.len() < mail_item("a@x.test", &rcpts, &m).len());
        let (s, r, msg) = parse_mail_item(&item).unwrap();
        assert_eq!(s, "a@x.test");
        assert_eq!(r, rcpts);
        assert_eq!(&*msg, &m[..], "headers kept whole, DKIM included");
        assert_eq!(message_id(&msg).as_deref(), Some("<v2@x.test>"));
    }

    #[test]
    fn item_that_does_not_shrink_stays_v1() {
        let rcpts = ["b@y.test".to_string()];
        for m in [b"x".to_vec(), noise(4096)] {
            let item = compressed_mail_item("a@x.test", &rcpts, &m);
            assert_eq!(item, mail_item("a@x.test", &rcpts, &m));
            assert_eq!(&*parse_mail_item(&item).unwrap().2, &m[..]);
        }
    }

    #[test]
    fn message_over_max_mail_bytes_stays_v1_and_delivers() {
        let rcpts = ["b@y.test".to_string()];
        let big = vec![b'a'; MAX_MAIL_BYTES + 1];
        let item = compressed_mail_item("a@x.test", &rcpts, &big);
        assert!(item.starts_with(MAIL_MAGIC.as_bytes()));
        assert_eq!(parse_mail_item(&item).unwrap().2.len(), big.len());
    }

    #[test]
    fn decompression_over_the_bound_is_refused() {
        let zeros = vec![0u8; 1024 * 1024];
        let xz = xz_fast(&zeros);
        assert_eq!(xz_decompress(&xz, zeros.len()).unwrap(), zeros);
        assert!(matches!(
            xz_decompress(&xz, zeros.len() - 1),
            Err(XzError::TooLarge(_))
        ));
        assert!(matches!(xz_decompress(&xz, 0), Err(XzError::TooLarge(0))));
    }

    #[test]
    fn v2_item_over_max_mail_bytes_is_refused() {
        // About 5 KiB on the link, 32 MiB + 1 byte decompressed.
        let bomb = xz_fast(&vec![b'a'; MAX_MAIL_BYTES + 1]);
        assert!(bomb.len() < 64 * 1024);
        let item = mail_item_with(MAIL_MAGIC_XZ, "a@x.test", &["b@y.test".into()], &bomb);
        let e = parse_mail_item(&item).unwrap_err();
        assert!(matches!(e, MailItemError::Bad(_)), "{e}");
        assert!(e.to_string().contains("over 33554432 bytes"), "{e}");
        // Exactly at the bound is fine.
        let max = xz_fast(&vec![b'a'; MAX_MAIL_BYTES]);
        assert_eq!(
            xz_decompress(&max, MAX_MAIL_BYTES).unwrap().len(),
            MAX_MAIL_BYTES
        );
    }

    /// An xz stream of `data` whose LZMA2 dictionary is `dict_size` bytes.
    fn xz_with_dict(data: &[u8], dict_size: u32) -> Vec<u8> {
        use liblzma::stream::{Action, Check, Filters, LzmaOptions, Status, Stream};
        let mut opts = LzmaOptions::new_preset(0).unwrap();
        opts.dict_size(dict_size);
        let mut filters = Filters::new();
        filters.lzma2(&opts);
        let mut s = Stream::new_stream_encoder(&filters, Check::Crc64).unwrap();
        let mut out = Vec::with_capacity(data.len() + 4096);
        loop {
            let consumed = s.total_in() as usize;
            match s
                .process_vec(&data[consumed..], &mut out, Action::Finish)
                .unwrap()
            {
                Status::StreamEnd => return out,
                _ => out.reserve(out.capacity()),
            }
        }
    }

    /// Station #226 N5: a stream whose dictionary needs more than
    /// `XZ_DECODER_MEMLIMIT` is refused as bad, not decoded; one that
    /// fits (preset 9's 64 MiB) decodes.
    #[test]
    fn stream_over_decoder_memlimit_is_bad() {
        let msg = text_message();
        let over = xz_with_dict(&msg, 128 * 1024 * 1024);
        match xz_decompress(&over, MAX_MAIL_BYTES) {
            Err(XzError::Bad(e)) => assert!(e.to_lowercase().contains("memory"), "{e}"),
            other => panic!("expected XzError::Bad, got {other:?}"),
        }
        let item = mail_item_with(MAIL_MAGIC_XZ, "a@x.test", &["b@y.test".into()], &over);
        assert!(matches!(parse_mail_item(&item), Err(MailItemError::Bad(_))));
        let fits = xz_with_dict(&msg, 64 * 1024 * 1024);
        assert_eq!(xz_decompress(&fits, MAX_MAIL_BYTES).unwrap(), msg);
    }

    /// Station #226 N2: only an allocation failure is retryable. The memory
    /// limit and corrupt data stay bad, so those items are still set aside.
    #[test]
    fn allocation_failure_is_retryable_other_errors_are_bad() {
        use liblzma::stream::Error;
        assert_eq!(xz_error(Error::Mem), XzError::NoMemory);
        for e in [Error::MemLimit, Error::Data, Error::Format, Error::Options] {
            assert!(matches!(xz_error(e), XzError::Bad(_)));
        }
        assert!(matches!(
            MailItemError::from(XzError::NoMemory),
            MailItemError::Retry(_)
        ));
        assert!(matches!(
            MailItemError::from(XzError::TooLarge(1)),
            MailItemError::Bad(_)
        ));
        assert!(matches!(
            MailItemError::from(XzError::Bad("x".into())),
            MailItemError::Bad(_)
        ));
    }

    #[test]
    fn corrupt_truncated_or_padded_xz_is_refused() {
        let xz = xz_compress(&text_message()).unwrap();
        let truncated = &xz[..xz.len() - 1];
        assert!(matches!(
            xz_decompress(truncated, MAX_MAIL_BYTES),
            Err(XzError::Bad(_))
        ));
        let mut padded = xz.clone();
        padded.push(0);
        assert!(matches!(
            xz_decompress(&padded, MAX_MAIL_BYTES),
            Err(XzError::Bad(_))
        ));
        let mut flipped = xz.clone();
        let mid = flipped.len() / 2;
        flipped[mid] ^= 0x55;
        assert!(matches!(
            xz_decompress(&flipped, MAX_MAIL_BYTES),
            Err(XzError::Bad(_))
        ));
        assert!(matches!(
            xz_decompress(b"", MAX_MAIL_BYTES),
            Err(XzError::Bad(_))
        ));
    }

    #[test]
    fn queued_name_carries_the_fingerprint_of_the_compressed_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "oceanmail-ocp-queue-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let item = compressed_mail_item("a@x.test", &["b@y.test".into()], &text_message());
        assert!(item.starts_with(MAIL_MAGIC_XZ.as_bytes()));
        let name = queue_item(&dir, &item, None).unwrap();
        let fp = oceanmail_station::ocp::wire::fingerprint(&item);
        assert!(name.ends_with(&format!("-{}", &hex(&fp)[..16])), "{name}");
        assert_eq!(fs::read(dir.join(&name)).unwrap(), item, "queued as sent");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn message_id_present() {
        let m = b"From: a@x.test\r\nMessage-ID: <1@x.test>\r\nSubject: s\r\n\r\nbody\r\n";
        assert_eq!(message_id(m).as_deref(), Some("<1@x.test>"));
        // First one wins; LF-only line ends work too.
        let m = b"Message-ID: <a@x>\nMessage-ID: <b@x>\n\nbody\n";
        assert_eq!(message_id(m).as_deref(), Some("<a@x>"));
    }

    #[test]
    fn message_id_name_case_insensitive() {
        let m = b"message-id:   <low@x.test>  \n\nbody\n";
        assert_eq!(message_id(m).as_deref(), Some("<low@x.test>"));
        let m = b"MESSAGE-ID: <up@x.test>\n\nbody\n";
        assert_eq!(message_id(m).as_deref(), Some("<up@x.test>"));
    }

    #[test]
    fn message_id_folded() {
        let m = b"Subject: s\r\nMessage-ID:\r\n <fold@x.test>\r\nTo: b@y\r\n\r\nbody";
        assert_eq!(message_id(m).as_deref(), Some("<fold@x.test>"));
        // Unfolding keeps the whitespace that starts the continuation line.
        let m = b"Message-ID: <a\n\tb@x>\n\nbody";
        assert_eq!(message_id(m).as_deref(), Some("<a\tb@x>"));
        // A folded line of another header does not extend Message-ID.
        let m = b"Message-ID: <a@x>\nSubject: one\n two\n\nbody";
        assert_eq!(message_id(m).as_deref(), Some("<a@x>"));
    }

    #[test]
    fn message_id_only_in_body_is_not_recorded() {
        let m = b"Subject: s\n\nMessage-ID: <body@x.test>\n";
        assert_eq!(message_id(m), None);
        let m = b"\r\nMessage-ID: <body@x.test>\r\n";
        assert_eq!(message_id(m), None);
    }

    #[test]
    fn message_id_absent_or_empty() {
        assert_eq!(message_id(b"Subject: s\n\nbody\n"), None);
        assert_eq!(message_id(b""), None);
        assert_eq!(message_id(b"Message-ID:   \n\nbody"), None);
        assert_eq!(message_id(b"X-Message-ID: <x@x>\n\nbody"), None);
    }

    #[test]
    fn message_id_over_long_dropped() {
        let ok = format!("<{}@x>", "a".repeat(MAX_MESSAGE_ID_BYTES - 4));
        assert_eq!(ok.len(), MAX_MESSAGE_ID_BYTES);
        let m = format!("Message-ID: {ok}\n\nbody");
        assert_eq!(message_id(m.as_bytes()), Some(ok));
        let long = format!("<{}@x>", "a".repeat(MAX_MESSAGE_ID_BYTES - 3));
        let m = format!("Message-ID: {long}\n\nbody");
        assert_eq!(message_id(m.as_bytes()), None);
    }

    #[test]
    fn message_id_non_utf8_dropped() {
        assert_eq!(message_id(b"Message-ID: <\xff@x>\n\nbody"), None);
        // Non-UTF-8 elsewhere in the headers does not matter.
        let m = b"Subject: \xff\nMessage-ID: <ok@x>\n\nbody";
        assert_eq!(message_id(m).as_deref(), Some("<ok@x>"));
    }

    // Station #665 (#226 N3): the custody record reads the Message-ID from
    // `message_head`, which decompresses only the header block.
    fn v2_item(message: &[u8]) -> Vec<u8> {
        mail_item_with(
            MAIL_MAGIC_XZ,
            "a@x.test",
            &["b@y.test".into()],
            &xz_fast(message),
        )
    }

    #[test]
    fn message_head_gives_the_same_message_id_as_the_whole_item() {
        let messages: [&[u8]; 6] = [
            b"From: a@x.test\r\nMessage-ID: <1@x.test>\r\nSubject: s\r\n\r\nbody\r\n",
            b"Subject: s\r\nMessage-ID:\r\n <fold@x.test>\r\nTo: b@y\r\n\r\nbody",
            b"Subject: no id\n\nMessage-ID: <in-body@x>\n",
            b"Message-ID: <only-headers@x>\nSubject: no body, no empty line",
            b"\r\nMessage-ID: <after-empty-first-line@x>\r\n",
            b"",
        ];
        for m in messages {
            for item in [mail_item("a@x.test", &["b@y.test".into()], m), v2_item(m)] {
                let whole = parse_mail_item(&item).map(|(_, _, msg)| message_id(&msg));
                let head = message_head(&item, MAX_HEAD_BYTES).map(|h| message_id(&h));
                assert_eq!(head, whole, "{:?}", String::from_utf8_lossy(m));
            }
        }
        // The head ends with the empty line, and nothing after it.
        let item = v2_item(b"Message-ID: <a@x>\r\n\r\nbody\r\n");
        assert_eq!(
            &message_head(&item, MAX_HEAD_BYTES).unwrap()[..],
            b"Message-ID: <a@x>\r\n\r\n"
        );
    }

    #[test]
    fn message_head_does_not_decode_the_body() {
        // A body over MAX_MAIL_BYTES: the whole-item parse refuses it, the
        // head decode never gets that far.
        let mut m = b"Message-ID: <big@x.test>\r\nSubject: s\r\n\r\n".to_vec();
        m.resize(MAX_MAIL_BYTES + 1024 * 1024, b'z');
        let item = v2_item(&m);
        assert!(parse_mail_item(&item).is_err());
        let head = message_head(&item, MAX_HEAD_BYTES).unwrap();
        assert_eq!(&head[..], b"Message-ID: <big@x.test>\r\nSubject: s\r\n\r\n");
        assert_eq!(message_id(&head).as_deref(), Some("<big@x.test>"));
        // So the custody record has the Message-ID even for this item.
        let item = OutItem {
            data: item,
            band: 2,
            sealed: false,
        };
        let rec = custody_received_record(
            "P",
            &std::env::temp_dir(),
            "n",
            &item,
            session_stored(),
            &session::PeerAuthStatus::Unauthenticated,
        );
        assert_eq!(rec["message_id"], serde_json::json!("<big@x.test>"));
    }

    #[test]
    fn message_head_stops_at_the_cap() {
        // A header block longer than the cap, with the Message-ID first: no
        // head (and so no message_id), where the whole-item parse finds one.
        let mut m = b"Message-ID: <long@x.test>\n".to_vec();
        while m.len() <= MAX_HEAD_BYTES {
            m.extend_from_slice(b"X-Pad: 0123456789012345678901234567890123456789\n");
        }
        m.extend_from_slice(b"\nbody\n");
        let item = v2_item(&m);
        assert_eq!(
            message_head(&item, MAX_HEAD_BYTES),
            Err(MailItemError::Bad(
                XzError::TooLarge(MAX_HEAD_BYTES).to_string()
            ))
        );
        let (_, _, msg) = parse_mail_item(&item).unwrap();
        assert_eq!(message_id(&msg).as_deref(), Some("<long@x.test>"));
        // A smaller cap cuts sooner.
        let body = &item[item.windows(2).position(|w| w == b"\n\n").unwrap() + 2..];
        assert!(matches!(
            xz_decompress_head(body, 100),
            Err(XzError::TooLarge(100))
        ));
    }

    /// Station #710: a header whose empty line ends exactly at the cap is
    /// returned whole; one byte longer is TooLarge, never an `Ok` head of
    /// cap + 1 bytes (the last decode step can fill one byte past the cap).
    /// Both with more message after the header and with the stream ending
    /// right after it.
    #[test]
    fn message_head_is_never_longer_than_the_cap() {
        for cap in [4usize, 100, 4095, 4096, 4097] {
            for tail in [&b"body\n"[..], b""] {
                for len in [cap - 1, cap, cap + 1] {
                    let mut m = vec![b'a'; len - 2];
                    m.extend_from_slice(b"\n\n");
                    m.extend_from_slice(tail);
                    let item = v2_item(&m);
                    let head = message_head(&item, cap);
                    if len <= cap {
                        assert_eq!(head.as_deref(), Ok(&m[..len]), "cap {cap} len {len}");
                    } else {
                        assert_eq!(
                            head,
                            Err(MailItemError::Bad(XzError::TooLarge(cap).to_string())),
                            "cap {cap} len {len}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn custody_record_without_message_id_for_a_bad_item() {
        let peer_auth = session::PeerAuthStatus::Unauthenticated;
        let dir = std::env::temp_dir().join(format!("ocp-665-{}", std::process::id()));
        let good = v2_item(b"Message-ID: <ok@x>\n\nbody\n");
        // The same item with its xz stream cut inside the header.
        let cut = good[..good.len() - 40].to_vec();
        let garbage = mail_item_with(
            MAIL_MAGIC_XZ,
            "a@x.test",
            &["b@y.test".into()],
            b"not xz at all",
        );
        let bad_envelope = b"OCEANMAIL-MAIL 2\nfrom a@x.test\n\n".to_vec();
        for (data, want) in [
            (good, Some("<ok@x>")),
            (cut, None),
            (garbage, None),
            (bad_envelope, None),
        ] {
            let item = OutItem {
                data,
                band: 2,
                sealed: false,
            };
            let rec = custody_received_record("P", &dir, "n", &item, session_stored(), &peer_auth);
            assert_eq!(
                rec.get("message_id").and_then(|v| v.as_str()),
                want,
                "{rec}"
            );
            assert_eq!(rec["status"], serde_json::json!(session_stored() as u8));
        }
    }

    #[test]
    fn evidence_record_field_omitted_when_unknown() {
        let r = with_message_id(serde_json::json!({"fp": "00"}), None);
        assert!(r.get("message_id").is_none());
        let r = with_message_id(serde_json::json!({"fp": "00"}), Some("<a@x>".into()));
        assert_eq!(r["message_id"], "<a@x>");
        // From a mail item, as the caller path does.
        let item = mail_item("a@x.test", &["b@y.test".into()], b"Message-ID: <i@x>\n\nb");
        let id = parse_mail_item(&item)
            .ok()
            .and_then(|(_, _, m)| message_id(&m));
        assert_eq!(id.as_deref(), Some("<i@x>"));
    }

    #[test]
    fn peer_names() {
        assert!(valid_peer("testb"));
        assert!(!valid_peer("../etc"));
        assert!(!valid_peer("TestB"));
        assert!(!valid_peer(""));
    }

    /// Station #233 (CMP-5): an unknown `OCEANMAIL-MAIL` version, numeric or
    /// not, is refused with the explicit error, even when the rest of the
    /// item is a well-formed version 1 or 2 item.
    #[test]
    fn unknown_mail_versions_are_refused_with_the_reason() {
        let rest = b"\nfrom a@x.test\nrcpt b@y.test\n\n";
        let v1_body = b"Subject: hi\n\nbody\n".to_vec();
        let v2_body = xz_compress(&text_message()).unwrap();
        for magic in [
            "OCEANMAIL-MAIL 3",
            "OCEANMAIL-MAIL 10",
            "OCEANMAIL-MAIL 255",
            "OCEANMAIL-MAIL x",
            "OCEANMAIL-MAIL two",
            "OCEANMAIL-MAIL 2x",
            "OCEANMAIL-MAIL 1.0",
            "OCEANMAIL-MAIL 01",
            "OCEANMAIL-MAIL 02",
            "OCEANMAIL-MAIL -1",
            "OCEANMAIL-MAIL +2",
            "OCEANMAIL-MAIL 2 ",
            "OCEANMAIL-MAIL  2",
            "OCEANMAIL-MAIL\t2",
            "OCEANMAIL-MAIL 2\r",
            "OCEANMAIL-MAIL ２",
        ] {
            for body in [&v1_body, &v2_body] {
                let mut item = magic.as_bytes().to_vec();
                item.extend_from_slice(rest);
                item.extend_from_slice(body);
                assert_eq!(parse_err(&item), NOT_ITEM, "{magic:?}");
            }
        }
    }

    /// Station #233 (CMP-5): a reader that knows version 1 only (builds from
    /// before station #111) refuses a version 2 item with an explicit error
    /// and still reads a version 1 item. The current reader takes both.
    #[test]
    fn v1_only_reader_refuses_v2_and_reads_v1() {
        const V1_ONLY: &str = "not an OCEANMAIL-MAIL 1 item";
        let rcpts = ["b@y.test".to_string()];
        let msg = text_message();
        let v1 = mail_item("a@x.test", &rcpts, &msg);
        let v2 = compressed_mail_item("a@x.test", &rcpts, &msg);
        assert!(v1.starts_with(b"OCEANMAIL-MAIL 1\n"));
        assert!(v2.starts_with(b"OCEANMAIL-MAIL 2\n"));

        assert_eq!(
            parse_mail_item_upto(&v2, 1).unwrap_err(),
            MailItemError::Bad(V1_ONLY.into())
        );
        let (s, r, m) = parse_mail_item_upto(&v1, 1).unwrap();
        assert_eq!(
            (s.as_str(), r.as_slice(), &*m),
            ("a@x.test", &rcpts[..], &msg[..])
        );
        // Unknown versions get the same error from a version 1 reader.
        for magic in ["OCEANMAIL-MAIL 3", "OCEANMAIL-MAIL x"] {
            let item = format!("{magic}\nfrom a@x.test\nrcpt b@y.test\n\nx");
            assert_eq!(
                parse_mail_item_upto(item.as_bytes(), 1).unwrap_err(),
                MailItemError::Bad(V1_ONLY.into()),
                "{magic:?}"
            );
        }

        // The Station reader is the version 2 reader.
        assert_eq!(MAIL_VERSION_NEWEST, 2);
        assert_eq!(&*parse_mail_item(&v2).unwrap().2, &msg[..]);
        assert_eq!(&*parse_mail_item(&v1).unwrap().2, &msg[..]);
    }

    /// Station #233 (CMP-5): items with an unknown version cross the link
    /// in Station mode and are refused at the existing delivery path: set
    /// aside with the explicit error, never handed to Postfix. No change to
    /// `deliver_pending`; this only drives it.
    ///
    /// Custody: this responder has no content check (as for an item held
    /// from before station #270), so the store gives CUSTODY 0 for the
    /// fingerprint-verified bytes and delivery must still set them aside.
    /// In Station mode the check refuses them on the link with CUSTODY 2:
    /// `unreadable_items_get_custody_2_in_station_mode`.
    #[tokio::test]
    async fn unknown_version_items_get_no_hand_off() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let spool = |side: &str, peer: &str| {
            let s = Spool {
                root: std::env::temp_dir().join(format!(
                    "oceanmail-ocp-cmp5-{}-{nanos}-{side}",
                    std::process::id()
                )),
                // Never run: a hand-off writes `delivered/<fp>.pending`
                // before it starts Postfix, and that marker is checked.
                sendmail: "/bin/false".into(),
                policy: DeliveryPolicy::accept_all(),
                held_logged: Default::default(),
                sendmail_timeout: Duration::from_secs(120),
                approval: None,
                departures_db: None,
                relay: RelayGate::default(),
                objects: None,
                stop: None,
                limits: InboundLimits::OFF,
            };
            for d in [s.out(peer), s.inbox(), s.state()] {
                fs::create_dir_all(d).unwrap();
            }
            s
        };
        let a = spool("a", "B");
        let b = spool("b", "A");
        let v3 = b"OCEANMAIL-MAIL 3\nfrom a@a.test\nrcpt b@b.test\n\nhello\n".to_vec();
        let vx = b"OCEANMAIL-MAIL x\nfrom a@a.test\nrcpt b@b.test\n\nhello\n".to_vec();
        fs::write(a.out("B").join("1-v3"), &v3).unwrap();
        fs::write(a.out("B").join("2-vx"), &vx).unwrap();

        let store_b = ItemStore::open(b.inbox()).unwrap();
        let ccfg = CallerConfig::new("A", 1, false);
        let rcfg = ResponderConfig::new("B", 1, false);
        let (names, items) = read_queue(&a.out("B"), ccfg.band).unwrap();
        assert_eq!(names, ["1-v3", "2-vx"]);
        let (x, y) = tokio::io::duplex(1 << 16);
        let (xr, xw) = tokio::io::split(x);
        let (yr, yw) = tokio::io::split(y);
        let (crep, rrep) = tokio::join!(
            session::call_exchange(&ccfg, &items, None, LinkSignals::default(), xr, xw),
            Outbox::respond(
                None,
                &rcfg,
                Inbox::all(&store_b),
                LinkSignals::default(),
                yr,
                yw
            )
        );
        let crep = crep.expect("session completes");
        record_answer(&b, &rrep);
        // No content check: custody is given at the store layer.
        assert_eq!(crep.custody, vec![Some(session_stored()); 2]);

        b.deliver_pending(&store_b).await;
        b.deliver_pending(&store_b).await;

        let fp = |d: &[u8]| hex(&oceanmail_station::ocp::wire::fingerprint(d));
        let recs: Vec<serde_json::Value> = fs::read_to_string(b.exceptions_log())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(recs.len(), 2, "one record per item, not one per pass");
        for item in [&v3, &vx] {
            let fp = fp(item);
            let rec = recs.iter().find(|r| r["fp"] == fp.as_str()).unwrap();
            assert_eq!(rec["evidence"], "set_aside");
            assert_eq!(rec["reason"], format!("not a mail item ({NOT_ITEM})"));
            assert!(b.delivered().join(format!("{fp}.rejected")).is_file());
            assert!(
                !b.delivered().join(format!("{fp}.pending")).exists(),
                "no hand-off started"
            );
            assert!(!b.delivered().join(&fp).exists(), "not delivered");
        }
        assert!(
            !b.state().join("handed-to-postfix.jsonl").exists(),
            "nothing handed to Postfix"
        );
        for s in [&a, &b] {
            let _ = fs::remove_dir_all(&s.root);
        }
    }

    /// Station #270: in Station mode an item the receiver could never
    /// deliver is refused on the link with CUSTODY 2, on the answered path
    /// and on the 0.2 pull path. No bytes, metadata or offer record are
    /// kept, the refusal is logged with its reason, and a readable item in
    /// the same session is stored as before.
    #[tokio::test]
    async fn unreadable_items_get_custody_2_in_station_mode() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let spool = |side: &str, peer: &str| {
            let s = Spool {
                root: std::env::temp_dir().join(format!(
                    "oceanmail-ocp-270-{}-{nanos}-{side}",
                    std::process::id()
                )),
                sendmail: "/bin/false".into(),
                policy: DeliveryPolicy::accept_all(),
                held_logged: Default::default(),
                sendmail_timeout: Duration::from_secs(120),
                approval: None,
                departures_db: None,
                relay: RelayGate::default(),
                objects: None,
                stop: None,
                // The production default: with limits off, `admit` keeps no
                // offers, so the `.offered` check below could not fail.
                limits: InboundLimits::DEFAULT,
            };
            for d in [s.out(peer), s.sent(peer), s.inbox(), s.state()] {
                fs::create_dir_all(d).unwrap();
            }
            s
        };
        let a = spool("a", "B");
        let b = spool("b", "A");
        let v3 = b"OCEANMAIL-MAIL 3\nfrom a@a.test\nrcpt b@b.test\n\nhello\n".to_vec();
        let bad_xz = mail_item_with(MAIL_MAGIC_XZ, "a@a.test", &["b@b.test".into()], b"not xz");
        let good = mail_item("a@a.test", &["b@b.test".into()], b"hello\n");
        // A to B (answered by B): two unreadable items and a readable one.
        fs::write(a.out("B").join("1-v3"), &v3).unwrap();
        fs::write(a.out("B").join("2-badxz"), &bad_xz).unwrap();
        fs::write(a.out("B").join("3-good"), &good).unwrap();
        // B to A (pulled by A at 0.2): one unreadable item.
        let pulled = b"OCEANMAIL-MAIL 1\nfrom b@b.test\n\nno recipient\n".to_vec();
        fs::write(b.out("A").join("1-norcpt"), &pulled).unwrap();

        let (store_a, store_b) = (
            ItemStore::open(a.inbox()).unwrap(),
            ItemStore::open(b.inbox()).unwrap(),
        );
        let ccfg = CallerConfig::new("A", 1, false);
        let rcfg = ResponderConfig::new("B", 1, false);
        let (_, items) = read_queue(&a.out("B"), ccfg.band).unwrap();
        let (adm_a, adm_b) = (
            Admission::new(&a, &store_a, "B"),
            Admission::new(&b, &store_b, "A"),
        );
        let (admit_a, check_a) = (
            |e: &wire::OfferEntry| adm_a.admit(e),
            |e: &wire::OfferEntry, d: &[u8]| adm_a.check(e, d),
        );
        let (admit_b, check_b) = (
            |e: &wire::OfferEntry| adm_b.admit(e),
            |e: &wire::OfferEntry, d: &[u8]| adm_b.check(e, d),
        );
        let outbox_b = Outbox {
            dir: b.out("A"),
            sent: b.sent("A"),
            received: None,
            relay: None,
        };
        let (x, y) = tokio::io::duplex(1 << 16);
        let (xr, xw) = tokio::io::split(x);
        let (yr, yw) = tokio::io::split(y);
        let (crep, rrep) = tokio::join!(
            session::call_exchange(
                &ccfg,
                &items,
                Some(Inbox::admitting(&store_a, &admit_a).checking(&check_a)),
                LinkSignals::default(),
                xr,
                xw
            ),
            Outbox::respond(
                Some(&outbox_b),
                &rcfg,
                Inbox::admitting(&store_b, &admit_b).checking(&check_b),
                LinkSignals::default(),
                yr,
                yw
            )
        );
        let crep = crep.expect("session completes");
        assert_eq!(crep.version, Some((0, 2)));
        adm_a.finish("pulled", admission_commits(crep.version, &crep.peer_auth));
        adm_b.finish("answered", admission_commits(rrep.version, &rrep.peer_auth));
        let refused = Some(oceanmail_station::ocp::wire::CustodyStatus::Refused);
        assert_eq!(crep.custody, vec![refused, refused, Some(session_stored())]);
        assert_eq!(rrep.outbound_custody, vec![refused]);

        let fp = |d: &[u8]| oceanmail_station::ocp::wire::fingerprint(d);
        assert!(store_b.is_complete(&fp(&good)));
        for (s, store, item) in [
            (&b, &store_b, &v3),
            (&b, &store_b, &bad_xz),
            (&a, &store_a, &pulled),
        ] {
            assert!(!store.is_complete(&fp(item)));
            assert_eq!(store.have(&fp(item)), 0, "no partial kept");
            let name = hex(&fp(item));
            let left: Vec<_> = fs::read_dir(s.inbox())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with(&name))
                .collect();
            assert!(left.is_empty(), "{left:?}");
            assert!(!s.delivered().join(format!("{name}.offered")).exists());
        }
        let log = |s: &Spool| -> Vec<serde_json::Value> {
            fs::read_to_string(s.refused_log())
                .unwrap_or_default()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        };
        let (ra, rb) = (log(&a), log(&b));
        assert_eq!(rb.len(), 2, "{rb:?}");
        assert_eq!(ra.len(), 1, "{ra:?}");
        let v3_rec = rb
            .iter()
            .find(|r| r["fp"] == hex(&fp(&v3)).as_str())
            .unwrap();
        assert_eq!(v3_rec["status"], 2);
        assert_eq!(v3_rec["direction"], "answered");
        assert_eq!(
            v3_rec["reason"],
            "not a mail item (not an OCEANMAIL-MAIL 1 or 2 item)"
        );
        assert_eq!(ra[0]["direction"], "pulled");
        assert_eq!(ra[0]["reason"], "not a mail item (no recipients)");
        for s in [&a, &b] {
            let _ = fs::remove_dir_all(&s.root);
        }
    }
}

#[cfg(test)]
mod exit_code_tests {
    use super::*;

    fn report(end: SessionEnd) -> CallerReport {
        CallerReport {
            peer_station: Some("peerb".into()),
            version: Some((0, 2)),
            peer_auth: session::PeerAuthStatus::Unauthenticated,
            custody: vec![None],
            item_bytes_sent: 0,
            item_bytes_received: 0,
            item_bytes_sent_by_fp: Default::default(),
            item_bytes_received_by_fp: Default::default(),
            turns: 0,
            peer_progress: vec![None],
            peer_offered: 0,
            wanted_from_peer: 0,
            declined: 0,
            custody_given: vec![],
            progress_received: 0,
            progress_sent: 0,
            timeline: vec![],
            tx_ms: None,
            ptt_keydowns: 0,
            end,
        }
    }

    /// Station #667: a preempted session is exit 6, never 2 (broken), and
    /// the other codes are unchanged.
    #[test]
    fn a_preempted_session_is_exit_6_not_broken() {
        assert_eq!(
            send_exit(&report(SessionEnd::Preempted { phase: "items" })),
            6
        );
        assert_eq!(
            send_exit(&report(SessionEnd::LinkClosed { phase: "items" })),
            2
        );
        assert_eq!(
            send_exit(&report(SessionEnd::GuardTimeout { phase: "items" })),
            2
        );
        assert_eq!(send_exit(&report(SessionEnd::Complete)), 1);
    }
}

#[cfg(test)]
mod enqueue_size_tests {
    use super::*;

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str, defaults: Option<&str>) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "oceanmail-ocp-enqueue-{}-{nanos}-{tag}",
                std::process::id()
            ));
            fs::create_dir_all(root.join("spool/out/testb")).unwrap();
            if let Some(text) = defaults {
                fs::write(root.join("defaults"), text).unwrap();
            }
            Fixture { root }
        }
        fn enqueue(&self, msg: &[u8]) -> u8 {
            self.enqueue_to("testb", msg).0
        }
        /// Exit code of `enqueue` with these leading arguments.
        fn enqueue_args(&self, lead: &[&str], msg: &[u8]) -> u8 {
            let mut argv: Vec<String> = lead.iter().map(|s| s.to_string()).collect();
            argv.extend(
                [
                    self.root.join("spool").to_str().unwrap(),
                    "testb",
                    "alice@a.test",
                    "bob@b.test",
                ]
                .map(String::from),
            );
            let mut err = Vec::new();
            enqueue_from(&argv, &self.root.join("defaults"), &mut &msg[..], &mut err)
        }
        fn names(&self) -> Vec<String> {
            let mut v: Vec<String> = fs::read_dir(self.root.join("spool/out/testb"))
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            v.sort();
            v
        }
        /// Exit code and what `enqueue` wrote to stderr.
        fn enqueue_to(&self, peer: &str, msg: &[u8]) -> (u8, String) {
            let argv: Vec<String> = [
                self.root.join("spool").to_str().unwrap(),
                peer,
                "alice@a.test",
                "bob@b.test",
            ]
            .map(String::from)
            .to_vec();
            let mut err = Vec::new();
            let code = enqueue_from(&argv, &self.root.join("defaults"), &mut &msg[..], &mut err);
            (code, String::from_utf8(err).unwrap())
        }
        fn queued(&self) -> Vec<Vec<u8>> {
            let mut v: Vec<_> = fs::read_dir(self.root.join("spool/out/testb"))
                .unwrap()
                .map(|e| fs::read(e.unwrap().path()).unwrap())
                .collect();
            v.sort();
            v
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// A message whose item does not shrink much under xz, and its size as
    /// `enqueue` would queue it.
    fn message() -> (Vec<u8>, usize) {
        let mut msg = b"Subject: size test\n\n".to_vec();
        let mut x: u32 = 0x1234_5678;
        for _ in 0..600 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            msg.push(b'a' + (x % 26) as u8);
        }
        let size = compressed_mail_item("alice@a.test", &["bob@b.test".into()], &msg).len();
        (msg, size)
    }

    #[test]
    fn oversize_item_exits_69_and_is_not_queued() {
        let (msg, size) = message();
        let f = Fixture::new(
            "over",
            Some(&format!(
                "# limit\nOCP_ENQUEUE_MAX_ITEM_BYTES={}\n",
                size - 1
            )),
        );
        assert_eq!(f.enqueue(&msg), EX_UNAVAILABLE);
        assert!(f.queued().is_empty());
    }

    #[test]
    fn item_at_the_limit_is_queued() {
        let (msg, size) = message();
        let f = Fixture::new(
            "at",
            Some(&format!("OCP_ENQUEUE_MAX_ITEM_BYTES=\"{size}\"\n")),
        );
        assert_eq!(f.enqueue(&msg), 0);
        assert_eq!(f.queued().len(), 1);
        assert_eq!(f.queued()[0].len(), size);
    }

    #[test]
    fn a_small_item_is_queued_with_any_setting() {
        let (msg, size) = message();
        for (tag, defaults) in [
            ("nofile", None),
            (
                "unset",
                Some("#OCP_ENQUEUE_MAX_ITEM_BYTES=1\nOCP_OPTS=\"--max-item-bytes 1\"\n"),
            ),
            ("zero", Some("OCP_ENQUEUE_MAX_ITEM_BYTES=0\n")),
            ("empty", Some("OCP_ENQUEUE_MAX_ITEM_BYTES=\n")),
        ] {
            let f = Fixture::new(tag, defaults);
            assert_eq!(f.enqueue(&msg), 0, "{tag}");
            assert_eq!(f.queued().len(), 1, "{tag}");
            assert_eq!(f.queued()[0].len(), size, "{tag}");
        }
    }

    #[test]
    fn bad_setting_defers_rather_than_bounces() {
        let (msg, _) = message();
        // A trailing comment is part of the value (the file is not a shell
        // script to `enqueue`), so it is a bad value too: fail closed.
        for key in [ENQUEUE_MAX_ITEM_BYTES, ENQUEUE_WARN_ITEM_BYTES] {
            for bad in ["-1", "10k", "1 2", "\"5", "500 # bytes"] {
                let f = Fixture::new("bad", Some(&format!("{key}={bad}\n")));
                assert_eq!(f.enqueue(&msg), EX_TEMPFAIL, "{key}={bad}");
                assert!(f.queued().is_empty(), "{key}={bad}");
            }
        }
    }

    /// N6: the bounce text Postfix returns to the sender names the peer,
    /// the item size and the limit.
    #[test]
    fn oversize_error_names_peer_size_and_limit() {
        let (msg, size) = message();
        let max = size - 1;
        let f = Fixture::new("text", Some(&format!("OCP_ENQUEUE_MAX_ITEM_BYTES={max}\n")));
        let (code, err) = f.enqueue_to("testb", &msg);
        assert_eq!(code, EX_UNAVAILABLE);
        assert_eq!(
            err,
            format!(
                "5.3.4 oceanmail-ocp enqueue: message too large for radio (OCP peer testb): \
                 {size} bytes as an OCP item, radio maximum {max}; Internet-only\n"
            )
        );
    }

    /// N2: the size check comes before the peer check. An item over the
    /// limit bounces (69) even for an unknown peer; one within it defers
    /// (75) until the peer is added.
    #[test]
    fn size_is_checked_before_the_peer() {
        let (msg, size) = message();
        let f = Fixture::new(
            "order",
            Some(&format!("OCP_ENQUEUE_MAX_ITEM_BYTES={size}\n")),
        );
        let (code, err) = f.enqueue_to("nobody", &msg);
        assert_eq!(code, EX_TEMPFAIL, "{err}");
        assert!(err.contains("unknown peer nobody"), "{err}");

        // Reversed text does not repeat the original, so xz cannot fold it
        // away: the item grows well past the limit.
        let mut big = msg.clone();
        big.extend(msg.iter().rev());
        let (code, err) = f.enqueue_to("nobody", &big);
        assert_eq!(code, EX_UNAVAILABLE, "{err}");
        assert!(
            err.contains("too large for radio (OCP peer nobody)"),
            "{err}"
        );
        assert!(!f.root.join("spool/out/nobody").exists());
    }

    #[test]
    fn last_assignment_wins() {
        assert_eq!(
            enqueue_setting(
                "OCP_ENQUEUE_MAX_ITEM_BYTES=5\n  OCP_ENQUEUE_MAX_ITEM_BYTES = '700' \n",
                ENQUEUE_MAX_ITEM_BYTES
            ),
            Ok(Some(Some(700)))
        );
        assert_eq!(
            enqueue_setting("OCP_ENQUEUE_MAX_ITEM_BYTES_X=5\n", ENQUEUE_MAX_ITEM_BYTES),
            Ok(None)
        );
    }

    /// Station #640, AC 1: the named defaults are the owner's ruling, and
    /// each setting unset or empty takes its default while 0 turns it off.
    #[test]
    fn the_named_defaults_and_their_settings() {
        assert_eq!(ITEM_DEFAULT_BYTES, 65_536);
        assert_eq!(ITEM_WARN_ABOVE_BYTES, ITEM_DEFAULT_BYTES);
        assert_eq!(ITEM_RADIO_MAX_BYTES, 262_144);
        let d = ItemSizeLimits::DEFAULT;
        assert_eq!(d.warn_above, Some(65_536));
        assert_eq!(d.radio_max, Some(262_144));
        for text in [
            "",
            "OCP_ENQUEUE_MAX_ITEM_BYTES=\nOCP_ENQUEUE_WARN_ITEM_BYTES=''\n",
            "#OCP_ENQUEUE_MAX_ITEM_BYTES=0\n",
        ] {
            assert_eq!(enqueue_limits(text), Ok(d), "{text:?}");
        }
        assert_eq!(
            enqueue_limits("OCP_ENQUEUE_MAX_ITEM_BYTES=0\nOCP_ENQUEUE_WARN_ITEM_BYTES=0\n"),
            Ok(ItemSizeLimits {
                warn_above: None,
                radio_max: None
            })
        );
        assert_eq!(
            enqueue_limits("OCP_ENQUEUE_WARN_ITEM_BYTES=1000\nOCP_ENQUEUE_MAX_ITEM_BYTES=2000\n"),
            Ok(ItemSizeLimits {
                warn_above: Some(1000),
                radio_max: Some(2000)
            })
        );
    }

    /// Station #640, AC 4: each band edge under the named defaults.
    #[test]
    fn band_edges() {
        let d = ItemSizeLimits::DEFAULT;
        assert_eq!(d.band(0), ItemSizeBand::Default);
        assert_eq!(d.band(65_536), ItemSizeBand::Default);
        let warn = ItemSizeBand::Warn { warn_above: 65_536 };
        assert_eq!(d.band(65_537), warn);
        assert_eq!(d.band(262_144), warn);
        assert_eq!(
            d.band(262_145),
            ItemSizeBand::InternetOnly { radio_max: 262_144 }
        );
        let off = ItemSizeLimits {
            warn_above: None,
            radio_max: None,
        };
        assert_eq!(off.band(u64::MAX), ItemSizeBand::Default);
        // a warning size at or over the radio maximum leaves no warning band
        let no_band = ItemSizeLimits {
            warn_above: Some(300),
            radio_max: Some(200),
        };
        assert_eq!(no_band.band(200), ItemSizeBand::Default);
        assert_eq!(
            no_band.band(201),
            ItemSizeBand::InternetOnly { radio_max: 200 }
        );
    }

    /// `n` bytes that xz cannot shrink, as a message.
    fn incompressible(n: usize) -> Vec<u8> {
        let mut msg = b"Subject: size band\nMessage-ID: <band@a.test>\n\n".to_vec();
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        while msg.len() < n {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            msg.extend_from_slice(&x.to_le_bytes());
        }
        msg
    }

    fn size_records(f: &Fixture) -> Vec<serde_json::Value> {
        fs::read_to_string(f.root.join("spool/state/item-size.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Station #640, AC 2 and 3, with no settings file (the defaults): an
    /// item within 64 KiB is queued with no record, one over it is queued
    /// with a `size_warning` record, and one over 256 KiB is not queued, is
    /// bounced with 5.3.4 and gets an `internet_only` record.
    #[test]
    fn each_band_under_the_defaults() {
        let f = Fixture::new("bands", None);
        let small = incompressible(60_000);
        let (code, err) = f.enqueue_to("testb", &small);
        assert_eq!(code, 0, "{err}");
        assert!(size_records(&f).is_empty());

        let warn = incompressible(70_000);
        let (code, err) = f.enqueue_to("testb", &warn);
        assert_eq!(code, 0, "{err}");
        assert_eq!(f.queued().len(), 2);
        let recs = size_records(&f);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0]["evidence"], "size_warning");
        assert_eq!(recs[0]["peer"], "testb");
        assert_eq!(recs[0]["limit_bytes"], 65_536);
        assert!(recs[0]["item_bytes"].as_u64().unwrap() > 65_536);
        assert_eq!(recs[0]["message_id"], "<band@a.test>");
        assert_eq!(recs[0]["rcpts"], serde_json::json!(["bob@b.test"]));

        let big = incompressible(300_000);
        let (code, err) = f.enqueue_to("testb", &big);
        assert_eq!(code, EX_UNAVAILABLE);
        assert!(err.starts_with("5.3.4 "), "{err}");
        assert!(err.contains("radio maximum 262144; Internet-only"), "{err}");
        assert_eq!(f.queued().len(), 2, "not queued for the RF peer");
        let recs = size_records(&f);
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[1]["evidence"], "internet_only");
        assert_eq!(recs[1]["limit_bytes"], 262_144);
        assert!(recs[1]["item_bytes"].as_u64().unwrap() > 262_144);
        assert_eq!(recs[1]["sender"], "alice@a.test");
    }

    /// Station #640: the queue id joins the record to Postfix's log, and a
    /// record that cannot be written never changes what happens to the mail.
    #[test]
    fn the_record_has_the_queue_id_and_never_blocks_the_mail() {
        let f = Fixture::new("qid", Some("OCP_ENQUEUE_WARN_ITEM_BYTES=10\n"));
        let (msg, _) = message();
        assert_eq!(f.enqueue_args(&["--queue-id", "4ABC123"], &msg), 0);
        let recs = size_records(&f);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0]["queue_id"], "4ABC123");
        assert_eq!(recs[0]["limit_bytes"], 10);

        let g = Fixture::new("norec", Some("OCP_ENQUEUE_WARN_ITEM_BYTES=10\n"));
        fs::write(g.root.join("spool/state"), b"a file, not a directory").unwrap();
        assert_eq!(g.enqueue(&msg), 0);
        assert_eq!(g.queued().len(), 1);
    }

    /// Station #113: `--queue-id` keeps Postfix's queue id beside the item.
    #[test]
    fn queue_id_is_kept_beside_the_item() {
        let f = Fixture::new("qid", None);
        assert_eq!(
            f.enqueue_args(&["--queue-id", "4F2A1B9C0D"], b"Subject: s\n\nhi\n"),
            0
        );
        let names = f.names();
        assert_eq!(names.len(), 2, "{names:?}");
        let item = names.iter().find(|n| !n.starts_with('.')).unwrap();
        let dir = f.root.join("spool/out/testb");
        assert_eq!(read_queue_id(&dir, item).as_deref(), Some("4F2A1B9C0D"));
        assert!(enqueued_at_unix(item).is_some());
        let _ = fs::remove_dir_all(&f.root);
    }

    /// A long-form queue id is accepted; a malformed one queues the mail
    /// without an id (the evidence join stays empty); a missing value is a
    /// usage error like any other short argument list.
    #[test]
    fn queue_id_forms() {
        assert!(valid_queue_id("4dHsT02ptXzJ7G"));
        assert!(valid_queue_id("ABC123"));
        for bad in ["", "ab-cd", "a b", "x/../y", &"A".repeat(33)] {
            assert!(!valid_queue_id(bad), "{bad:?}");
        }
        let f = Fixture::new("qidbad", None);
        assert_eq!(
            f.enqueue_args(&["--queue-id", "../etc"], b"Subject: s\n\nhi\n"),
            0
        );
        assert_eq!(f.names().len(), 1, "queued, without a .qid file");
        assert_eq!(f.enqueue_args(&["--queue-id"], b""), EX_USAGE);
        let _ = fs::remove_dir_all(&f.root);
    }
}

#[cfg(test)]
mod station_custody_given_tests {
    use super::*;

    fn test_spool(tag: &str, peer: &str) -> Spool {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "oceanmail-ocp-given-{}-{nanos}-{tag}",
            std::process::id()
        ));
        let spool = Spool {
            root,
            sendmail: "/bin/false".into(),
            policy: DeliveryPolicy::accept_all(),
            limits: InboundLimits::OFF,
            held_logged: Default::default(),
            sendmail_timeout: Duration::from_secs(120),
            approval: None,
            departures_db: None,
            relay: RelayGate::default(),
            objects: None,
            stop: None,
        };
        for d in [spool.out(peer), spool.inbox(), spool.state()] {
            fs::create_dir_all(d).unwrap();
        }
        spool
    }

    fn given_records(spool: &Spool) -> Vec<serde_json::Value> {
        fs::read_to_string(spool.given_log())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Station #113: an item `enqueue` queued with a Postfix queue id gets
    /// that id and its enqueue time in its custody-received record, and the
    /// `.NAME.qid` file goes once the item has moved to sent/, on the caller
    /// path and on the responder path (the peer pulled the item).
    #[tokio::test]
    async fn custody_received_records_carry_the_postfix_queue_id() {
        let a = test_spool("qa", "B");
        let b = test_spool("qb", "A");
        let item = mail_item(
            "a@a.test",
            &["b@b.test".into()],
            b"Subject: to B\n\nhello\n",
        );
        let queued = queue_item(&a.out("B"), &item, Some("4F2A1B9C0D")).unwrap();
        assert!(queue_id_file(&a.out("B"), &queued).exists());
        let reply = mail_item(
            "b@b.test",
            &["a@a.test".into()],
            b"Subject: to A\n\nhello\n",
        );
        let pulled = queue_item(&b.out("A"), &reply, Some("7C1D2E3F4A")).unwrap();
        let store_a = ItemStore::open(a.inbox()).unwrap();
        let store_b = ItemStore::open(b.inbox()).unwrap();
        let ccfg = CallerConfig::new("A", 1, false);
        let rcfg = ResponderConfig::new("B", 1, false);
        let (names, items) = read_queue(&a.out("B"), ccfg.band).unwrap();
        assert_eq!(
            names,
            vec![queued.clone()],
            "the .qid file is never offered"
        );
        let outbox = Outbox {
            dir: b.out("A"),
            sent: b.sent("A"),
            received: None,
            relay: None,
        };
        let (x, y) = tokio::io::duplex(1 << 16);
        let (xr, xw) = tokio::io::split(x);
        let (yr, yw) = tokio::io::split(y);
        let (crep, _) = tokio::join!(
            session::call_exchange(
                &ccfg,
                &items,
                Some(Inbox::all(&store_a)),
                LinkSignals::default(),
                xr,
                xw
            ),
            Outbox::respond(
                Some(&outbox),
                &rcfg,
                Inbox::all(&store_b),
                LinkSignals::default(),
                yr,
                yw
            )
        );
        record_call(&a, "B", &names, &items, &crep.expect("item accepted"));
        let received = fs::read_to_string(a.state().join("custody-received.jsonl")).unwrap();
        let rec: serde_json::Value =
            serde_json::from_str(received.lines().next().unwrap()).unwrap();
        assert_eq!(rec["status"], 0);
        assert_eq!(rec["queue_id"], "4F2A1B9C0D");
        assert_eq!(
            rec["enqueued_at_unix"].as_u64(),
            enqueued_at_unix(&queued),
            "{rec}"
        );
        assert!(a.sent("B").join(&queued).exists());
        assert!(!queue_id_file(&a.out("B"), &queued).exists());
        // B's item, pulled by A: moved to B's sent/, and its id file gone.
        assert!(b.sent("A").join(&pulled).exists());
        assert!(!queue_id_file(&b.out("A"), &pulled).exists());
        for spool in [&a, &b] {
            let _ = fs::remove_dir_all(&spool.root);
        }
    }

    /// Station #553: an item a peer pulls from us while we answer its call
    /// gets the same `custody-received.jsonl` record as one we hand over on
    /// our own call (same fields, same order), so it shows in its evidence
    /// trail. Lab `recv`/`listen` (no `received` log) writes none.
    #[tokio::test]
    async fn an_item_the_peer_pulls_gets_a_custody_received_record() {
        let a = test_spool("pa", "B");
        let b = test_spool("pb", "A");
        let reply = mail_item(
            "b@b.test",
            &["a@a.test".into()],
            b"Message-ID: <pulled-553@b.test>\nSubject: to A\n\nhello\n",
        );
        let pulled = queue_item(&b.out("A"), &reply, Some("7C1D2E3F4A")).unwrap();
        let (names_b, items_b) = read_queue(&b.out("A"), 1).unwrap();
        let store_a = ItemStore::open(a.inbox()).unwrap();
        let store_b = ItemStore::open(b.inbox()).unwrap();
        let ccfg = CallerConfig::new("A", 1, false);
        let rcfg = ResponderConfig::new("B", 1, false);
        let outbox = Outbox {
            dir: b.out("A"),
            sent: b.sent("A"),
            received: Some(ReceivedLog {
                log: b.state().join("custody-received.jsonl"),
                peer: "A".into(),
            }),
            relay: None,
        };
        let (x, y) = tokio::io::duplex(1 << 16);
        let (xr, xw) = tokio::io::split(x);
        let (yr, yw) = tokio::io::split(y);
        let (crep, rrep) = tokio::join!(
            session::call_exchange(
                &ccfg,
                &[],
                Some(Inbox::all(&store_a)),
                LinkSignals::default(),
                xr,
                xw
            ),
            Outbox::respond(
                Some(&outbox),
                &rcfg,
                Inbox::all(&store_b),
                LinkSignals::default(),
                yr,
                yw
            )
        );
        assert_eq!(crep.expect("session").custody_given.len(), 1, "A pulled it");
        assert!(b.sent("A").join(&pulled).exists());
        assert!(!queue_id_file(&b.out("A"), &pulled).exists());

        let received = fs::read_to_string(b.state().join("custody-received.jsonl")).unwrap();
        let lines: Vec<&str> = received.lines().collect();
        assert_eq!(lines.len(), 1, "{received}");
        let rec: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        // The record `record_call` would write for this item and answer,
        // field for field and in the same order (`ts` is added by jlog).
        let mut expected = custody_received_record(
            "A",
            &b.out("A"),
            &names_b[0],
            &items_b[0],
            session_stored(),
            &rrep.peer_auth,
        );
        assert!(
            expected.get("queue_id").is_none(),
            "the id file is gone by now"
        );
        expected["queue_id"] = serde_json::json!("7C1D2E3F4A");
        expected["enqueued_at_unix"] = serde_json::json!(enqueued_at_unix(&pulled));
        let keys = |v: &serde_json::Value| -> Vec<String> {
            v.as_object().unwrap().keys().cloned().collect()
        };
        let mut got = rec.clone();
        got.as_object_mut().unwrap().remove("ts");
        assert_eq!(keys(&got), keys(&expected), "{rec}");
        assert_eq!(got, expected);
        assert_eq!(rec["peer"], "A");
        assert_eq!(rec["status"], 0);
        assert_eq!(rec["message_id"], "<pulled-553@b.test>");

        // ... and the evidence trail finds it, by its Message-ID.
        let scan = oceanmail_station::status_api::scan_ocp_spool(&b.state());
        let trail =
            oceanmail_station::status_api::ocp_spool_only_trail(&scan, "<pulled-553@b.test>")
                .expect("a recorded step");
        assert_eq!(
            trail["strongest_recorded_step"], "ocp_custody_received_by_next_hop",
            "{trail}"
        );
        for spool in [&a, &b] {
            let _ = fs::remove_dir_all(&spool.root);
        }
    }

    /// Station #100: one Station-mode exchange with mail in both directions.
    /// The caller pulls an item (caller path) and the responder accepts one
    /// (responder path). Both custody-given records must land in
    /// `state/custody-given.jsonl`, and nothing at the spool root. The
    /// session runs over an in-memory link; `record_call` and `record_answer`
    /// are the calls `call_peer` and `answer` make after a session.
    #[tokio::test]
    async fn station_mode_writes_all_custody_given_under_state() {
        let a = test_spool("a", "B");
        let b = test_spool("b", "A");
        fs::write(
            a.out("B").join("m1"),
            mail_item(
                "a@a.test",
                &["b@b.test".into()],
                b"Subject: to B\n\nhello\n",
            ),
        )
        .unwrap();
        fs::write(
            b.out("A").join("m2"),
            mail_item(
                "b@b.test",
                &["a@a.test".into()],
                b"Subject: to A\n\nhello\n",
            ),
        )
        .unwrap();
        let store_a = ItemStore::open(a.inbox()).unwrap();
        let store_b = ItemStore::open(b.inbox()).unwrap();
        let ccfg = CallerConfig::new("A", 1, false);
        let rcfg = ResponderConfig::new("B", 1, false);
        let (names, items) = read_queue(&a.out("B"), ccfg.band).unwrap();
        let outbox = Outbox {
            dir: b.out("A"),
            sent: b.sent("A"),
            received: None,
            relay: None,
        };

        let (x, y) = tokio::io::duplex(1 << 16);
        let (xr, xw) = tokio::io::split(x);
        let (yr, yw) = tokio::io::split(y);
        let (crep, rrep) = tokio::join!(
            session::call_exchange(
                &ccfg,
                &items,
                Some(Inbox::all(&store_a)),
                LinkSignals::default(),
                xr,
                xw
            ),
            Outbox::respond(
                Some(&outbox),
                &rcfg,
                Inbox::all(&store_b),
                LinkSignals::default(),
                yr,
                yw
            )
        );
        let crep = crep.expect("items accepted");
        assert_eq!(crep.custody_given.len(), 1, "caller pulled one item");
        assert_eq!(rrep.custody_given.len(), 1, "responder accepted one item");

        record_call(&a, "B", &names, &items, &crep);
        record_answer(&b, &rrep);

        let pulled = given_records(&a);
        assert_eq!(pulled.len(), 1);
        assert_eq!(pulled[0]["peer"], "B");
        assert_eq!(pulled[0]["direction"], "pulled");
        let accepted = given_records(&b);
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0]["peer"], "A");
        assert_eq!(accepted[0]["impl"], "rust");
        assert_eq!(accepted[0]["direction"], "answered");
        // Station #311 (ADR-026 §6): every record says what was proved about
        // the peer; no 0.3 session yet, so unauthenticated.
        assert_eq!(pulled[0]["peer_auth"], "unauthenticated");
        assert_eq!(accepted[0]["peer_auth"], "unauthenticated");
        let received = fs::read_to_string(a.state().join("custody-received.jsonl")).unwrap();
        for line in received.lines() {
            let rec: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(rec["peer_auth"], "unauthenticated", "{rec}");
        }
        assert!(!received.is_empty());
        for spool in [&a, &b] {
            assert!(
                !spool.root.join("custody-given.jsonl").exists(),
                "no custody-given log at the spool root"
            );
            let _ = fs::remove_dir_all(&spool.root);
        }
    }

    /// Station #278 / #340: outside lab mode only `require` starts; in lab
    /// mode all three do. `OCEANMAIL_LAB_MODE` is exactly `1` or unset.
    #[test]
    fn station_peer_auth_needs_require_outside_lab_mode() {
        use session::PeerAuth::{Off, Prefer, Require};
        assert_eq!(station_lab_mode(None), Ok(false));
        assert_eq!(station_lab_mode(Some("1".into())), Ok(true));
        for v in ["0", "", "yes", "true"] {
            let e = station_lab_mode(Some(v.into())).unwrap_err();
            assert!(e.contains("OCEANMAIL_LAB_MODE must be 1 or unset"), "{e}");
        }
        for p in [Off, Prefer] {
            let e = station_peer_auth_allowed(p, false).unwrap_err();
            assert!(
                e.starts_with(&format!("--peer-auth {p}: outside lab mode"))
                    && e.contains("require"),
                "{e}"
            );
        }
        assert!(station_peer_auth_allowed(Require, false).is_ok());
        for p in [Off, Prefer, Require] {
            assert!(station_peer_auth_allowed(p, true).is_ok(), "{p}");
        }
    }

    /// Station #311: `--peer-auth` reaches both station configs; the mail
    /// path refuses lab link keys (Primary's ruling, squad-ops #24).
    #[test]
    fn station_peer_auth_and_no_lab_keys() {
        let args = Args::parse(&["--peer-auth".into(), "require".into()]).unwrap();
        let (rcfg, ccfg) = station_configs(&args, "A").unwrap();
        assert_eq!(rcfg.peer_auth, session::PeerAuth::Require);
        assert_eq!(ccfg.peer_auth, session::PeerAuth::Require);
        let none = Args::parse(&[]).unwrap();
        let (rcfg, _) = station_configs(&none, "A").unwrap();
        assert_eq!(rcfg.peer_auth, session::PeerAuth::Prefer);
        let bad = Args::parse(&["--peer-auth".into(), "maybe".into()]).unwrap();
        assert!(station_configs(&bad, "A").is_err());
        let dir = std::env::temp_dir().join(format!("ocp-labkeys-{}", std::process::id()));
        let lab = Args::parse(&["--lab-keys".into(), dir.to_string_lossy().into_owned()]).unwrap();
        let e = station_configs(&lab, "A").unwrap_err();
        assert!(e.contains("outside lab mode"), "{e}");
        assert!(!dir.exists(), "no key made for the mail path");
        // Lab subcommands make throwaway keys on first use.
        let lab = Args::parse(&[
            "--station".into(),
            "B".into(),
            "--lab-keys".into(),
            dir.to_string_lossy().into_owned(),
        ])
        .unwrap();
        let rcfg = responder_config(&lab).unwrap();
        assert_eq!(rcfg.link_keys.as_ref().map(|k| k.station()), Some("B"));
        assert!(dir.join("B.pub").exists() && dir.join("B.secret").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    fn queue_mail(dir: &Path, name: &str, body_len: usize) -> Vec<u8> {
        let mut msg = b"Subject: size test\n\n".to_vec();
        msg.resize(msg.len() + body_len, b'x');
        let item = mail_item("a@a.test", &["b@b.test".into()], &msg);
        fs::write(dir.join(name), &item).unwrap();
        item
    }

    /// Station #110: `station --max-item-bytes` bounds inbound items in both
    /// directions. Each side queues one small and one oversize item. The
    /// responder refuses the oversize item the caller sends, and the caller
    /// refuses the oversize item it is offered back. Neither is stored, and
    /// both stay queued at their sender.
    #[tokio::test]
    async fn station_max_item_bytes_refuses_oversize_in_both_directions() {
        let argv: Vec<String> = ["--max-item-bytes", "400"].map(String::from).to_vec();
        let args = Args::parse(&argv).unwrap();
        let (rcfg, _) = station_configs(&args, "B").unwrap();
        let (_, ccfg) = station_configs(&args, "A").unwrap();
        assert_eq!(rcfg.max_item_bytes, Some(400));
        assert_eq!(ccfg.max_item_bytes, Some(400));

        let a = test_spool("size-a", "B");
        let b = test_spool("size-b", "A");
        let up_small = queue_mail(&a.out("B"), "1-small", 50);
        let up_big = queue_mail(&a.out("B"), "2-big", 1000);
        let down_small = queue_mail(&b.out("A"), "1-small", 60);
        let down_big = queue_mail(&b.out("A"), "2-big", 1100);
        assert!(up_small.len() <= 400 && up_big.len() > 400);
        assert!(down_small.len() <= 400 && down_big.len() > 400);
        let store_a = ItemStore::open(a.inbox()).unwrap();
        let store_b = ItemStore::open(b.inbox()).unwrap();
        let (names, items) = read_queue(&a.out("B"), ccfg.band).unwrap();
        let outbox = Outbox {
            dir: b.out("A"),
            sent: b.sent("A"),
            received: None,
            relay: None,
        };

        let (x, y) = tokio::io::duplex(1 << 16);
        let (xr, xw) = tokio::io::split(x);
        let (yr, yw) = tokio::io::split(y);
        let (crep, rrep) = tokio::join!(
            session::call_exchange(
                &ccfg,
                &items,
                Some(Inbox::all(&store_a)),
                LinkSignals::default(),
                xr,
                xw
            ),
            Outbox::respond(
                Some(&outbox),
                &rcfg,
                Inbox::all(&store_b),
                LinkSignals::default(),
                yr,
                yw
            )
        );
        let crep = crep.expect("items accepted");
        record_call(&a, "B", &names, &items, &crep);
        record_answer(&b, &rrep);

        let refused = oceanmail_station::ocp::wire::CustodyStatus::Refused;
        // Caller to responder: B refused the oversize item A sent.
        assert_eq!(crep.custody, vec![Some(session_stored()), Some(refused)]);
        let fp = oceanmail_station::ocp::wire::fingerprint;
        assert_eq!(store_b.read_complete(&fp(&up_small)).unwrap(), up_small);
        assert_eq!(store_b.have(&fp(&up_big)), 0);
        assert!(a.sent("B").join("1-small").is_file());
        assert!(
            a.out("B").join("2-big").is_file(),
            "refused item stays queued"
        );
        // Responder to caller: A refused the oversize item B offered back.
        assert_eq!(
            rrep.outbound_custody,
            vec![Some(session_stored()), Some(refused)]
        );
        assert_eq!(store_a.read_complete(&fp(&down_small)).unwrap(), down_small);
        assert_eq!(store_a.have(&fp(&down_big)), 0);
        assert!(b.sent("A").join("1-small").is_file());
        assert!(
            b.out("A").join("2-big").is_file(),
            "refused item stays queued"
        );

        // Without the flag there is no limit in either direction.
        let none = Args::parse(&[]).unwrap();
        let (rcfg, ccfg) = station_configs(&none, "A").unwrap();
        assert_eq!(rcfg.max_item_bytes, None);
        assert_eq!(ccfg.max_item_bytes, None);
        for spool in [&a, &b] {
            let _ = fs::remove_dir_all(&spool.root);
        }
    }
}

/// Station #123: what `deliver_pending` records when it does not hand an
/// item to Postfix. `sendmail` is a small shell script.
#[cfg(test)]
mod handoff_evidence_tests {
    use super::*;
    use oceanmail_station::ocp::wire::fingerprint;

    /// One test at a time: each writes a script and then runs it, and a
    /// process forked by another test in between would hold the script open
    /// for writing ("text file busy").
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct Fixture {
        spool: Spool,
        store: ItemStore,
    }

    impl Fixture {
        /// The fixture's `sendmail` limit, as in `oceanmail-ocp station`.
        const SENDMAIL_TIMEOUT: Duration = Duration::from_secs(120);

        /// The fake sendmail reads the message, appends its arguments to
        /// `calls`, and exits with the number in `exit` (0 when absent).
        /// With a `sleep` file it sleeps that many seconds instead.
        /// With a `noread` file it reads nothing and exits at once with the
        /// number in it (station #218 item 3).
        fn new(tag: &str) -> Self {
            Self::with_policy(tag, DeliveryPolicy::accept_all())
        }

        pub(super) fn with_policy(tag: &str, policy: DeliveryPolicy) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "oceanmail-ocp-handoff-{}-{nanos}-{tag}",
                std::process::id()
            ));
            fs::create_dir_all(&root).unwrap();
            let script = root.join("sendmail");
            fs::write(
                &script,
                format!(
                    "#!/bin/sh\n[ -f {0}/noread ] && exit \"$(cat {0}/noread)\"\n\
                     cat >{0}/last\necho \"$@\" >>{0}/calls\n\
                     [ -f {0}/kill ] && kill -KILL $$\n\
                     [ -f {0}/sleep ] && exec sleep \"$(cat {0}/sleep)\"\n\
                     [ -f {0}/exit ] && exit \"$(cat {0}/exit)\"\nexit 0\n",
                    root.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
            let spool = Spool {
                root,
                sendmail: script.to_string_lossy().into_owned(),
                policy,
                limits: InboundLimits::OFF,
                held_logged: Default::default(),
                sendmail_timeout: Self::SENDMAIL_TIMEOUT,
                approval: None,
                departures_db: None,
                relay: RelayGate::default(),
                objects: None,
                stop: None,
            };
            for d in [spool.inbox(), spool.state(), spool.delivered()] {
                fs::create_dir_all(d).unwrap();
            }
            let store = ItemStore::open(spool.inbox()).unwrap();
            Fixture { spool, store }
        }

        /// Put `data` in the inbound store as a complete item.
        fn hold(&self, data: &[u8]) -> String {
            let fp = fingerprint(data);
            self.store.write(&fp, 0, data).unwrap();
            self.store.finish(&fp, data.len() as u64).unwrap();
            hex(&fp)
        }

        fn mail(&self) -> String {
            self.hold(&mail_item(
                "a@a.test",
                &["b@b.test".into()],
                b"Message-ID: <m1@a.test>\n\nhello\n",
            ))
        }

        fn sendmail_exits(&self, code: u8) {
            fs::write(self.spool.root.join("exit"), code.to_string()).unwrap();
        }

        async fn pass(&self) {
            self.spool.deliver_pending(&self.store).await;
        }

        fn jsonl(&self, name: &str) -> Vec<serde_json::Value> {
            fs::read_to_string(self.spool.state().join(name))
                .unwrap_or_default()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }

        fn exceptions(&self) -> Vec<serde_json::Value> {
            self.jsonl("handoff-exceptions.jsonl")
        }

        fn calls(&self) -> usize {
            fs::read_to_string(self.spool.root.join("calls"))
                .unwrap_or_default()
                .lines()
                .count()
        }

        fn marker(&self, name: &str) -> PathBuf {
            self.spool.delivered().join(name)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.spool.root);
        }
    }

    #[tokio::test]
    async fn not_a_mail_item_is_set_aside_with_one_record() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("notmail");
        let fp = f.hold(b"not a mail item\n\nbody");
        f.pass().await;
        f.pass().await;
        let recs = f.exceptions();
        assert_eq!(recs.len(), 1, "one record, not one per pass");
        assert_eq!(recs[0]["fp"], fp);
        assert_eq!(recs[0]["evidence"], "set_aside");
        assert!(recs[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("not a mail item"));
        assert!(recs[0]["ts"].is_number());
        assert!(f.marker(&format!("{fp}.rejected")).is_file());
        assert_eq!(f.calls(), 0, "never handed to Postfix");
        assert!(f.jsonl("handed-to-postfix.jsonl").is_empty());
    }

    #[tokio::test]
    async fn v1_and_v2_items_both_deliver_the_original_message() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("v2");
        let mut msg = b"Message-ID: <m2@a.test>\nSubject: s\n\n".to_vec();
        msg.extend_from_slice(&b"compressible body line\n".repeat(50));
        let v2 = compressed_mail_item("a@a.test", &["b@b.test".into()], &msg);
        assert!(v2.starts_with(MAIL_MAGIC_XZ.as_bytes()));
        let fp2 = f.hold(&v2);
        f.pass().await;
        assert_eq!(f.calls(), 1);
        assert_eq!(
            fs::read(f.spool.root.join("last")).unwrap(),
            msg,
            "decompressed"
        );
        let fp1 = f.mail();
        f.pass().await;
        assert_eq!(f.calls(), 2);
        assert_eq!(
            fs::read(f.spool.root.join("last")).unwrap(),
            b"Message-ID: <m1@a.test>\n\nhello\n"
        );
        let handed = f.jsonl("handed-to-postfix.jsonl");
        assert_eq!(handed.len(), 2);
        assert_eq!(handed[0]["fp"], fp2, "fp over the compressed bytes");
        assert_eq!(handed[0]["message_id"], "<m2@a.test>");
        assert_eq!(handed[1]["fp"], fp1);
        assert_eq!(handed[1]["message_id"], "<m1@a.test>");
        assert!(f.exceptions().is_empty());
    }

    #[tokio::test]
    async fn decompression_bomb_is_set_aside_kept_and_not_delivered() {
        use liblzma::stream::{Action, Check, Status, Stream};
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("bomb");
        let big = vec![0u8; MAX_MAIL_BYTES + 1];
        let mut s = Stream::new_easy_encoder(0, Check::Crc64).unwrap();
        let mut xz = Vec::with_capacity(1 << 20);
        while s
            .process_vec(&big[s.total_in() as usize..], &mut xz, Action::Finish)
            .unwrap()
            != Status::StreamEnd
        {
            xz.reserve(xz.capacity());
        }
        let item = mail_item_with(MAIL_MAGIC_XZ, "a@a.test", &["b@b.test".into()], &xz);
        let fp = f.hold(&item);
        f.pass().await;
        f.pass().await;
        let recs = f.exceptions();
        assert_eq!(recs.len(), 1, "refused and logged once");
        assert_eq!(recs[0]["fp"], fp);
        assert_eq!(recs[0]["evidence"], "set_aside");
        assert!(recs[0]["reason"]
            .as_str()
            .unwrap()
            .contains("over 33554432 bytes"));
        assert_eq!(f.calls(), 0, "not delivered");
        assert!(f.jsonl("handed-to-postfix.jsonl").is_empty());
        let kept = f.store.complete_fingerprints().unwrap();
        assert!(kept.iter().any(|k| hex(k) == fp), "item kept in the store");
    }

    #[tokio::test]
    async fn fingerprint_mismatch_is_set_aside_with_one_record() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("mismatch");
        let fp = f.mail();
        // The stored bytes no longer match the name they are held under.
        fs::write(f.spool.inbox().join(&fp), b"changed on disk").unwrap();
        f.pass().await;
        f.pass().await;
        let recs = f.exceptions();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0]["fp"], fp);
        assert_eq!(recs[0]["evidence"], "set_aside");
        assert_eq!(recs[0]["reason"], "fingerprint mismatch");
        assert_eq!(f.calls(), 0);
    }

    /// Station #218 item 1: an item with a `.pending` marker that is then
    /// set aside is recorded in doubt first, so the evidence never says
    /// only "set aside" for an item Postfix may hold. One record of each,
    /// however many passes.
    #[tokio::test]
    async fn in_doubt_item_that_is_set_aside_is_recorded_in_doubt_first() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("doubt-aside");
        let fp = f.mail();
        fs::write(f.marker(&format!("{fp}.pending")), b"").unwrap();
        fs::write(f.spool.inbox().join(&fp), b"changed on disk").unwrap();
        f.pass().await;
        f.pass().await;
        let recs = f.exceptions();
        assert_eq!(recs.len(), 2, "{recs:?}");
        assert_eq!(recs[0]["fp"], fp);
        assert_eq!(recs[0]["evidence"], "handoff_in_doubt");
        assert_eq!(recs[1]["evidence"], "set_aside");
        assert_eq!(recs[1]["reason"], "fingerprint mismatch");
        assert_eq!(f.calls(), 0);
        assert!(!f.marker(&format!("{fp}.pending")).exists());
    }

    /// Station #218 item 3: a `sendmail` that refuses without reading
    /// stdin, with an item larger than a pipe holds, is `handoff_failed`
    /// (it took nothing), not in doubt.
    #[tokio::test]
    async fn a_sendmail_that_never_reads_stdin_is_refused() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("noread");
        let body = format!("Message-ID: <big@a.test>\n\n{}\n", "x".repeat(256 * 1024));
        let fp = f.hold(&mail_item(
            "a@a.test",
            &["b@b.test".into()],
            body.as_bytes(),
        ));
        fs::write(f.spool.root.join("noread"), "75").unwrap();
        f.pass().await;
        let recs = f.exceptions();
        assert_eq!(recs.len(), 1, "{recs:?}");
        assert_eq!(recs[0]["fp"], fp);
        assert_eq!(recs[0]["evidence"], "handoff_failed");
        assert!(
            recs[0]["error"].as_str().unwrap().contains("75"),
            "{recs:?}"
        );
        assert!(!f.marker(&format!("{fp}.pending")).exists());
        fs::remove_file(f.spool.root.join("noread")).unwrap();
        f.pass().await;
        assert_eq!(f.jsonl("handed-to-postfix.jsonl").len(), 1);
        assert_eq!(f.exceptions().len(), 1, "no in-doubt record");
        assert!(f.marker(&fp).is_file());
    }

    /// A `sendmail` that exits 0 without reading the whole message may
    /// have queued part of it: in doubt, never counted as handed over.
    #[tokio::test]
    async fn a_sendmail_that_succeeds_without_reading_is_in_doubt() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("noread0");
        let body = format!("Message-ID: <big@a.test>\n\n{}\n", "x".repeat(256 * 1024));
        let fp = f.hold(&mail_item(
            "a@a.test",
            &["b@b.test".into()],
            body.as_bytes(),
        ));
        fs::write(f.spool.root.join("noread"), "0").unwrap();
        f.pass().await;
        let recs = f.exceptions();
        assert_eq!(recs.len(), 1, "{recs:?}");
        assert_eq!(recs[0]["evidence"], "handoff_in_doubt");
        assert!(f.jsonl("handed-to-postfix.jsonl").is_empty());
        assert!(!f.marker(&fp).exists());
    }

    /// A set-aside marker that cannot be written: nothing is recorded (the
    /// record would repeat on every pass) and the item is still not handed
    /// over. Once the marker can be written, the record appears.
    #[tokio::test]
    async fn set_aside_marker_failure_is_not_recorded_until_it_succeeds() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("markerfail");
        let fp = f.hold(b"garbage\n\n");
        let marker = f.marker(&format!("{fp}.rejected"));
        // A dangling symlink into a missing directory makes the write fail
        // while `exists()` stays false, also when the tests run as root.
        std::os::unix::fs::symlink(f.spool.root.join("missing/marker"), &marker).unwrap();
        f.pass().await;
        f.pass().await;
        assert!(f.exceptions().is_empty());
        assert_eq!(f.calls(), 0);
        fs::remove_file(&marker).unwrap();
        f.pass().await;
        assert_eq!(f.exceptions().len(), 1);
        assert!(marker.is_file());
    }

    #[tokio::test]
    async fn failed_handoff_is_recorded_once_per_distinct_error() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("failed");
        let fp = f.mail();
        f.sendmail_exits(75);
        for _ in 0..3 {
            f.pass().await;
        }
        let recs = f.exceptions();
        assert_eq!(recs.len(), 1, "one record for three failing passes");
        assert_eq!(recs[0]["fp"], fp);
        assert_eq!(recs[0]["evidence"], "handoff_failed");
        assert!(recs[0]["error"].as_str().unwrap().contains("75"));

        f.sendmail_exits(70);
        f.pass().await;
        f.pass().await;
        f.sendmail_exits(75);
        f.pass().await;
        let recs = f.exceptions();
        assert_eq!(
            recs.len(),
            2,
            "a new error adds one record; a repeat adds none"
        );
        assert!(recs[1]["error"].as_str().unwrap().contains("70"));
        assert_eq!(f.calls(), 6, "every pass retried the hand-off");
        assert!(
            recs.iter().all(|r| r["evidence"] == "handoff_failed"),
            "a failed attempt with a known outcome is not in doubt"
        );
        assert!(!f.marker(&format!("{fp}.pending")).exists());
        assert!(f.jsonl("handed-to-postfix.jsonl").is_empty());

        // Postfix is back: the item is handed over and not dropped.
        f.sendmail_exits(0);
        f.pass().await;
        f.pass().await;
        let handed = f.jsonl("handed-to-postfix.jsonl");
        assert_eq!(handed.len(), 1);
        assert_eq!(handed[0]["fp"], fp);
        assert_eq!(f.calls(), 7);
        assert!(f.marker(&fp).is_file());
        assert!(!f.marker(&format!("{fp}.failed")).exists());
        assert_eq!(f.exceptions().len(), 2);
    }

    #[tokio::test]
    async fn distinct_errors_recorded_per_item_are_bounded() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("bounded");
        f.mail();
        for code in 1..=(MAX_HANDOFF_ERRORS as u8 + 3) {
            f.sendmail_exits(code);
            f.pass().await;
        }
        assert_eq!(f.exceptions().len(), MAX_HANDOFF_ERRORS);
    }

    /// A `.pending` marker without its done marker (a crash between the
    /// hand-off and the rename): reported before the item is handed over
    /// again, and the item is not dropped.
    #[tokio::test]
    async fn pending_marker_without_done_is_reported_in_doubt_then_handed_over() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("indoubt");
        let fp = f.mail();
        fs::write(f.marker(&format!("{fp}.pending")), b"").unwrap();
        f.pass().await;
        f.pass().await;
        let recs = f.exceptions();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0]["fp"], fp);
        assert_eq!(recs[0]["evidence"], "handoff_in_doubt");
        let handed = f.jsonl("handed-to-postfix.jsonl");
        assert_eq!(handed.len(), 1);
        assert_eq!(handed[0]["message_id"], "<m1@a.test>");
        assert!(
            recs[0]["ts"].as_f64().unwrap() <= handed[0]["ts"].as_f64().unwrap(),
            "in doubt is recorded before the new hand-off"
        );
        assert_eq!(f.calls(), 1, "handed over once more, then done");
        assert!(f.marker(&fp).is_file());
        assert!(!f.marker(&format!("{fp}.pending")).exists());
    }

    /// The record cannot be appended (here the log path is a directory):
    /// the markers do not hide the missing record, and it is written once
    /// the log can be appended to again. Nothing is handed over meanwhile
    /// for the set-aside item.
    #[tokio::test]
    async fn a_record_that_could_not_be_written_is_written_later() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("logfail");
        let junk = f.hold(b"junk\n\n");
        let mail = f.mail();
        f.sendmail_exits(75);
        let log_path = f.spool.state().join("handoff-exceptions.jsonl");
        fs::create_dir(&log_path).unwrap();
        f.pass().await;
        f.pass().await;
        assert!(!f.marker(&format!("{junk}.rejected")).exists());
        assert!(!f.marker(&format!("{mail}.failed")).exists());
        assert_eq!(f.calls(), 2, "only the mail item was tried, once per pass");

        fs::remove_dir(&log_path).unwrap();
        f.pass().await;
        f.pass().await;
        let recs = f.exceptions();
        assert_eq!(recs.len(), 2, "each record once");
        assert!(recs
            .iter()
            .any(|r| r["fp"] == junk && r["evidence"] == "set_aside"));
        assert!(recs
            .iter()
            .any(|r| r["fp"] == mail && r["evidence"] == "handoff_failed"));
        assert!(f.marker(&format!("{junk}.rejected")).is_file());
    }

    /// A second error whose record cannot be written does not lose the
    /// first error's place in the marker.
    #[tokio::test]
    async fn an_unrecorded_error_keeps_the_errors_already_recorded() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("logfail2");
        let mail = f.mail();
        f.sendmail_exits(75);
        f.pass().await;
        assert_eq!(f.exceptions().len(), 1);
        let log_path = f.spool.state().join("handoff-exceptions.jsonl");
        let saved = fs::read(&log_path).unwrap();
        fs::remove_file(&log_path).unwrap();
        fs::create_dir(&log_path).unwrap();
        f.sendmail_exits(70);
        f.pass().await;
        fs::remove_dir(&log_path).unwrap();
        fs::write(&log_path, saved).unwrap();
        let marker = fs::read_to_string(f.marker(&format!("{mail}.failed"))).unwrap();
        assert_eq!(
            marker.lines().count(),
            1,
            "the unrecorded error is not kept"
        );
        f.pass().await;
        f.sendmail_exits(75);
        f.pass().await;
        let recs = f.exceptions();
        assert_eq!(
            recs.len(),
            2,
            "70 recorded once it could be; 75 not repeated"
        );
        assert!(recs[1]["error"].as_str().unwrap().contains("70"));
    }

    /// An in-doubt record that cannot be written: the item waits with its
    /// `.pending` marker instead of being handed over without the record.
    #[tokio::test]
    async fn in_doubt_item_waits_until_its_record_can_be_written() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("indoubt-logfail");
        let fp = f.mail();
        fs::write(f.marker(&format!("{fp}.pending")), b"").unwrap();
        let log_path = f.spool.state().join("handoff-exceptions.jsonl");
        fs::create_dir(&log_path).unwrap();
        f.pass().await;
        f.pass().await;
        assert_eq!(f.calls(), 0, "not handed over while the record is missing");
        assert!(f.marker(&format!("{fp}.pending")).is_file());
        fs::remove_dir(&log_path).unwrap();
        f.pass().await;
        let recs = f.exceptions();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0]["evidence"], "handoff_in_doubt");
        assert_eq!(f.calls(), 1);
        assert!(f.marker(&fp).is_file());
    }

    /// The usual path writes none of the new records.
    #[tokio::test]
    async fn clean_handoff_writes_no_exception_record() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("clean");
        f.mail();
        f.pass().await;
        assert_eq!(f.jsonl("handed-to-postfix.jsonl").len(), 1);
        assert!(!f.spool.state().join("handoff-exceptions.jsonl").exists());
    }

    /// Station #134: the delivery policy in front of the Postfix hand-off.
    /// This Station is `b.test`; `testa` and `testc` are peers.
    /// Station #658 (slice 3 of #210): an OMail object goes to the object
    /// store, never to `sendmail`.
    mod omail_objects {
        use super::*;
        use oceanmail_station::object_store::read_held;
        use oceanmail_station::ocp::omail::{
            Address, Class, Component, Compression, MailInner, MailObject, MsgId, Outer,
        };
        use oceanmail_station::ocp::seal;

        const MSG: &[u8] = b"Subject: sealed\n\nhello\n";

        fn policy() -> DeliveryPolicy {
            let argv = ["--local-domains", "b.test"].map(String::from);
            DeliveryPolicy::from_args(&Args::parse(&argv).unwrap()).unwrap()
        }

        fn options(f: &Fixture, opts: &[&str], lab: bool) -> Result<Option<ObjectStore>, String> {
            let keys = f.spool.root.join("keys");
            let mut argv = vec![
                "--omail-lab-keys".to_string(),
                keys.to_string_lossy().into_owned(),
            ];
            argv.extend(opts.iter().map(|s| s.to_string()));
            open_objects(&Args::parse(&argv).unwrap(), &f.spool, lab)
        }

        fn keys(f: &Fixture, station: &str) -> OmailLabKeys {
            OmailLabKeys::open(&f.spool.root.join("keys"), station, LabMode::Lab).unwrap()
        }

        /// Station `b.test`, which knows the keys of `a` and `wharf`.
        fn fixture(tag: &str) -> Fixture {
            let mut f = Fixture::with_policy(tag, policy());
            keys(&f, "a");
            keys(&f, "wharf");
            f.spool.objects = options(&f, &["--omail-wharf", "wharf"], true).unwrap();
            f
        }

        /// A sealed object to `b.test`, signed by `signer`, message id
        /// `id` of `a.test`.
        fn object(f: &Fixture, signer: &str, id: u8, from: &str, rcpts: &[&str]) -> Vec<u8> {
            let address = |a: &&str| match a.ends_with(".test") {
                true => Address::Grid(a.to_string()),
                false => Address::Internet(a.to_string()),
            };
            let mut inner = MailInner {
                msg_id: MsgId {
                    station: "a.test".into(),
                    random: [id; 16],
                },
                created: 1_798_000_000,
                from: address(&from),
                to: address(&rcpts[0]),
                cc: rcpts[1..].iter().map(address).collect(),
                components: vec![Component {
                    id: 0,
                    media_type: "text/plain".into(),
                    size: MSG.len() as u64,
                }],
                body: Vec::new(),
                compression: Compression::Xz,
                rfc_message_id: None,
            };
            inner.set_message(MSG).unwrap();
            let obj = MailObject {
                outer: Outer {
                    class: Class::Ordinary,
                    dest: "b.test".into(),
                },
                inner,
            };
            let k = keys(f, signer);
            seal::seal(&obj, k.sign_key(), &[k.recipient("b").unwrap()]).unwrap()
        }

        fn reason(f: &Fixture, fp: &str) -> String {
            let recs = f.exceptions();
            let of: Vec<_> = recs.iter().filter(|r| r["fp"] == fp).collect();
            assert_eq!(of.len(), 1, "one record for {fp}, not one per pass");
            assert_eq!(of[0]["evidence"], "set_aside");
            assert!(f.marker(&format!("{fp}.rejected")).is_file());
            assert!(!f.marker(fp).exists());
            of[0]["reason"].as_str().unwrap().to_string()
        }

        #[tokio::test]
        async fn an_object_is_held_and_a_stage_c_item_still_goes_to_postfix() {
            let _serial = SERIAL.lock().await;
            let f = fixture("omail-held");
            // carol is another Station's: her copy is the Wharf's to send.
            let sealed = object(&f, "a", 1, "ann@a.test", &["bob@b.test", "carol@c.test"]);
            let fp = f.hold(&sealed);
            let stage_c = f.mail();
            f.pass().await;
            f.pass().await;

            let recs = f.jsonl("objects.jsonl");
            assert_eq!(recs.len(), 1, "one record, not one per pass");
            assert_eq!(recs[0]["fp"], fp);
            assert_eq!(recs[0]["evidence"], "held");
            assert_eq!(recs[0]["signer"], "a");
            assert_eq!(recs[0]["rcpts"], serde_json::json!(["bob@b.test"]));
            assert_eq!(recs[0]["msg_id"], format!("{}@a.test", "01".repeat(16)));
            let files = f.spool.objects.as_ref().unwrap().list().unwrap();
            assert_eq!(files.len(), 1);
            let (held, message) = read_held(&files[0]).unwrap();
            assert_eq!((held.fp, held.from), (fp.clone(), "ann@a.test".into()));
            assert_eq!(message, MSG);

            assert_eq!(f.calls(), 1, "sendmail ran for the stage C item only");
            let handed = f.jsonl("handed-to-postfix.jsonl");
            assert_eq!(handed.len(), 1);
            assert_eq!(handed[0]["fp"], stage_c);
            assert!(f.exceptions().is_empty());
            // Custody is the store's durable copy of the item, still there.
            let kept = f.store.complete_fingerprints().unwrap();
            assert!(kept.iter().any(|k| hex(k) == fp));
            assert!(f.marker(&fp).is_file());
        }

        #[tokio::test]
        async fn the_same_message_by_another_route_is_a_duplicate() {
            let _serial = SERIAL.lock().await;
            let f = fixture("omail-dup");
            let first = f.hold(&object(&f, "a", 1, "ann@a.test", &["bob@b.test"]));
            f.pass().await;
            let again = f.hold(&object(&f, "wharf", 1, "ann@a.test", &["bob@b.test"]));
            f.pass().await;
            f.pass().await;
            let recs = f.jsonl("objects.jsonl");
            assert_eq!(recs.len(), 2);
            assert_eq!(recs[1]["fp"], again);
            assert_eq!(recs[1]["evidence"], "duplicate");
            assert_eq!(recs[1]["held_fp"], serde_json::json!([first]));
            assert!(f.marker(&again).is_file());
            assert_eq!(f.spool.objects.as_ref().unwrap().list().unwrap().len(), 1);
            assert_eq!(f.calls(), 0);
        }

        /// Each check that fails sets the object aside under its own name,
        /// once, and `sendmail` never runs.
        #[tokio::test]
        async fn an_object_that_fails_a_check_is_set_aside() {
            let _serial = SERIAL.lock().await;
            let f = fixture("omail-aside");
            let mut bent = object(&f, "a", 1, "ann@a.test", &["bob@b.test"]);
            *bent.last_mut().unwrap() ^= 1;
            let bent = f.hold(&bent);
            let mut version = object(&f, "a", 2, "ann@a.test", &["bob@b.test"]);
            version[3] = 9;
            let version = f.hold(&version);
            let neighbour = f.hold(&object(&f, "a", 3, "dan@d.test", &["bob@b.test"]));
            let own = f.hold(&object(&f, "wharf", 4, "bob@b.test", &["bob@b.test"]));
            let elsewhere = f.hold(&object(&f, "a", 5, "ann@a.test", &["carol@c.test"]));
            let routed = f.hold(&object(&f, "a", 6, "ann@a.test", &["x%c.test@b.test"]));
            f.pass().await;
            f.pass().await;
            for (fp, why) in [
                (&version, "version"),
                (&neighbour, "a may not sign from \"dan@d.test\""),
                (&own, "sender not permitted for the sending peer"),
                (&elsewhere, "no recipient on this Station"),
                (&routed, "no recipient on this Station"),
            ] {
                let r = reason(&f, fp);
                assert!(r.contains(why), "{r}");
            }
            assert!(reason(&f, &bent).starts_with("OMail object"));
            assert_eq!(f.calls(), 0);
            assert!(f.jsonl("objects.jsonl").is_empty());
            assert!(f.spool.objects.as_ref().unwrap().list().unwrap().is_empty());
        }

        /// Without keys the sender keeps the object (`CUSTODY 2`); one taken
        /// before the keys went is set aside.
        #[tokio::test]
        async fn without_keys_an_object_is_refused_or_set_aside() {
            let _serial = SERIAL.lock().await;
            let mut f = fixture("omail-nokeys");
            let item = object(&f, "a", 1, "ann@a.test", &["bob@b.test"]);
            let entry = wire::OfferEntry {
                fp: fingerprint(&item),
                size: item.len() as u64,
                band: 2,
                flags: wire::FLAG_SEALED,
            };
            let taken = |f: &Fixture| Admission::new(&f.spool, &f.store, "a").check(&entry, &item);
            assert!(taken(&f));
            let store = f.spool.objects.take();
            assert!(!taken(&f));
            let fp = f.hold(&item);
            f.pass().await;
            assert_eq!(
                reason(&f, &fp),
                "OMail object, and this Station has no OMail keys"
            );
            assert_eq!(f.calls(), 0);
            // Released as any set-aside item, once the keys are there.
            f.spool.objects = store;
            fs::remove_file(f.marker(&format!("{fp}.rejected"))).unwrap();
            f.pass().await;
            assert_eq!(f.jsonl("objects.jsonl")[0]["evidence"], "held");
        }

        /// A record that cannot be written: nothing is marked, and the next
        /// pass writes it without holding the message twice.
        #[tokio::test]
        async fn a_held_message_is_recorded_when_the_log_can_be_written() {
            let _serial = SERIAL.lock().await;
            let f = fixture("omail-owed");
            let fp = f.hold(&object(&f, "a", 1, "ann@a.test", &["bob@b.test"]));
            let log_path = f.spool.state().join("objects.jsonl");
            fs::create_dir(&log_path).unwrap();
            f.pass().await;
            assert!(!f.marker(&fp).exists());
            fs::remove_dir(&log_path).unwrap();
            f.pass().await;
            assert!(f.marker(&fp).is_file());
            let recs = f.jsonl("objects.jsonl");
            assert_eq!(recs.len(), 1);
            assert_eq!(recs[0]["evidence"], "held");
            assert_eq!(f.spool.objects.as_ref().unwrap().list().unwrap().len(), 1);
        }

        /// Owner ruling Q75 holds for objects too.
        #[tokio::test]
        async fn an_account_that_has_left_gets_nothing() {
            let _serial = SERIAL.lock().await;
            let mut f = fixture("omail-departed");
            let gone = oceanmail_station::now_unix() - 1;
            super::delivery_policy::departures(&mut f, &[("bob", gone)]);
            let both = f.hold(&object(
                &f,
                "a",
                1,
                "ann@a.test",
                &["bob@b.test", "eve@b.test"],
            ));
            let only = f.hold(&object(&f, "a", 2, "ann@a.test", &["bob@b.test"]));
            f.pass().await;
            let recs = f.jsonl("objects.jsonl");
            assert_eq!(recs.len(), 1);
            assert_eq!(recs[0]["fp"], both);
            assert_eq!(recs[0]["rcpts"], serde_json::json!(["eve@b.test"]));
            assert_eq!(reason(&f, &only), DEPARTED_REASON);
            assert!(f
                .exceptions()
                .iter()
                .any(|r| r["fp"] == both && r["evidence"] == "recipients_dropped"));
        }

        #[test]
        fn the_keys_need_lab_mode_and_one_name() {
            let mut f = Fixture::with_policy("omail-opts", policy());
            assert!(options(&f, &[], false).unwrap_err().contains("lab mode"));
            assert!(!f.spool.root.join("keys").exists(), "nothing was made");
            f.spool.policy.local.insert("c.test".into());
            assert!(options(&f, &[], true).unwrap_err().contains("exactly one"));
            let bare = Args::parse(&["--omail-wharf".into(), "wharf".into()]).unwrap();
            assert!(open_objects(&bare, &f.spool, true).is_err());
            let none = Args::parse(&[]).unwrap();
            assert!(open_objects(&none, &f.spool, false).unwrap().is_none());
        }
    }

    mod delivery_policy {
        use super::*;

        fn policy(opts: &[&str]) -> DeliveryPolicy {
            let mut argv: Vec<String> = ["--local-domains", "b.test"].map(String::from).to_vec();
            argv.extend(opts.iter().map(|s| s.to_string()));
            DeliveryPolicy::from_args(&Args::parse(&argv).unwrap()).unwrap()
        }

        fn item(f: &Fixture, sender: &str, rcpts: &[&str]) -> String {
            let rcpts: Vec<String> = rcpts.iter().map(|r| r.to_string()).collect();
            f.hold(&mail_item(sender, &rcpts, b"Subject: policy\n\nhello\n"))
        }

        /// Station #645 (D6 on #21): a queued item's Band 2 scope comes
        /// from its envelope sender.
        #[test]
        fn band2_sender_class() {
            let p = policy(&[]);
            let known = |sender: &str| {
                p.sender_class(Envelope::Known(sender.into(), vec!["x@c.test".into()]))
            };
            assert_eq!(
                known("Crew@B.test"),
                SenderClass::Local {
                    account: "crew@b.test".into()
                }
            );
            assert_eq!(
                known("someone@c.test"),
                SenderClass::Relay {
                    domain: "c.test".into()
                }
            );
            // One of our domains, routed on elsewhere: no account binding.
            assert_eq!(known("a%c.test@b.test"), SenderClass::Unbound);
            assert_eq!(known("c.test!a@B.test"), SenderClass::Unbound);
            // Another Station's domain stays that Station's relay work.
            assert_eq!(
                known("a%b.test@c.test"),
                SenderClass::Relay {
                    domain: "c.test".into()
                }
            );
            assert_eq!(known("<>"), SenderClass::Unbound);
            assert_eq!(known("crew"), SenderClass::Unbound);
            assert_eq!(p.sender_class(Envelope::NotMail), SenderClass::Unbound);
            assert_eq!(p.sender_class(Envelope::Unclassified), SenderClass::Unbound);
        }

        fn given(f: &Fixture, peer: &str, fp: &str) {
            let e = session::CustodyEvent {
                index: 0,
                fp: fp.to_string(),
                size: 1,
                status: session_stored(),
                repeat: false,
            };
            f.spool.note_givers(peer, &[e]);
        }

        fn last_call(f: &Fixture) -> String {
            fs::read_to_string(f.spool.root.join("calls"))
                .unwrap_or_default()
                .lines()
                .last()
                .unwrap_or_default()
                .to_string()
        }

        fn set_aside(f: &Fixture, fp: &str) -> serde_json::Value {
            let recs = f.exceptions();
            let rec = recs
                .iter()
                .find(|r| r["fp"] == fp)
                .unwrap_or_else(|| panic!("no record for {fp}"));
            assert_eq!(rec["evidence"], "set_aside");
            assert!(f.marker(&format!("{fp}.rejected")).is_file());
            rec.clone()
        }

        /// Default: only recipients in the Station's own domain, from any
        /// sender outside it. Nothing else is configured.
        #[tokio::test]
        async fn default_accepts_only_local_recipients() {
            let _serial = SERIAL.lock().await;
            let f = Fixture::with_policy("pol-default", policy(&[]));
            let local = item(&f, "alice@a.test", &["bob@B.Test"]);
            let relay = item(&f, "alice@a.test", &["x@elsewhere.test"]);
            let bare = item(&f, "alice@a.test", &["root"]);
            f.pass().await;
            f.pass().await;
            let handed = f.jsonl("handed-to-postfix.jsonl");
            assert_eq!(handed.len(), 1, "only the local recipient is handed over");
            assert_eq!(handed[0]["fp"], local);
            assert_eq!(f.calls(), 1);
            assert_eq!(last_call(&f), "-oi -f alice@a.test bob@B.Test");
            for (fp, rcpt) in [(&relay, "x@elsewhere.test"), (&bare, "root")] {
                let rec = set_aside(&f, fp);
                assert_eq!(rec["reason"], "no accepted recipient");
                assert_eq!(rec["rcpts"], serde_json::json!([rcpt]));
            }
            assert_eq!(f.exceptions().len(), 2, "one record each, not one per pass");
        }

        #[tokio::test]
        async fn allow_list_adds_relay_domains_and_star_accepts_all() {
            let _serial = SERIAL.lock().await;
            let f = Fixture::with_policy(
                "pol-allow",
                policy(&["--accept-rcpt-domains", "relay.test,Other.Test."]),
            );
            item(&f, "alice@a.test", &["x@relay.test"]);
            item(&f, "alice@a.test", &["y@other.test"]);
            let no = item(&f, "alice@a.test", &["z@elsewhere.test"]);
            f.pass().await;
            assert_eq!(f.jsonl("handed-to-postfix.jsonl").len(), 2);
            assert_eq!(set_aside(&f, &no)["reason"], "no accepted recipient");

            let f = Fixture::with_policy("pol-star", policy(&["--accept-rcpt-domains", "*"]));
            item(&f, "alice@a.test", &["z@elsewhere.test", "root"]);
            f.pass().await;
            assert_eq!(f.jsonl("handed-to-postfix.jsonl").len(), 1);
            assert_eq!(last_call(&f), "-oi -f alice@a.test z@elsewhere.test root");
            assert!(f.exceptions().is_empty());
        }

        /// Some recipients accepted: the hand-off names only those, and the
        /// others are recorded once.
        #[tokio::test]
        async fn partial_item_is_handed_over_for_accepted_recipients_only() {
            let _serial = SERIAL.lock().await;
            let f = Fixture::with_policy("pol-partial", policy(&[]));
            let fp = item(
                &f,
                "alice@a.test",
                &["bob@b.test", "x@elsewhere.test", "carol@b.test", "root"],
            );
            // The record cannot be written: no hand-off without it.
            let log_path = f.spool.state().join("handoff-exceptions.jsonl");
            fs::create_dir(&log_path).unwrap();
            f.pass().await;
            assert_eq!(f.calls(), 0);
            fs::remove_dir(&log_path).unwrap();
            // Postfix is down for the next passes: the dropped recipients
            // are still recorded once only.
            f.sendmail_exits(75);
            f.pass().await;
            f.pass().await;
            f.sendmail_exits(0);
            f.pass().await;
            f.pass().await;
            assert_eq!(last_call(&f), "-oi -f alice@a.test bob@b.test carol@b.test");
            let handed = f.jsonl("handed-to-postfix.jsonl");
            assert_eq!(handed.len(), 1);
            assert_eq!(
                handed[0]["rcpts"],
                serde_json::json!(["bob@b.test", "carol@b.test"])
            );
            let dropped: Vec<_> = f
                .exceptions()
                .into_iter()
                .filter(|r| r["evidence"] == "recipients_dropped")
                .collect();
            assert_eq!(dropped.len(), 1);
            assert_eq!(dropped[0]["fp"], fp);
            assert_eq!(
                dropped[0]["rcpts"],
                serde_json::json!(["x@elsewhere.test", "root"])
            );
            assert_eq!(dropped[0]["reason"], "recipient domain not accepted");
            assert!(!f.marker(&format!("{fp}.rejected")).exists());
        }

        /// Owner ruling Q75 (station #725): a Station database with the
        /// given departures (account, departure time), for `--state-db`.
        pub(super) fn departures(f: &mut Fixture, rows: &[(&str, i64)]) -> PathBuf {
            let db = f.spool.root.join("station.db");
            let c = rusqlite::Connection::open(&db).unwrap();
            oceanmail_station::account_grants::initialize_account_grant_schema(&c).unwrap();
            for (account, at) in rows {
                c.execute(
                    "INSERT OR REPLACE INTO account_departures\n\
                     (account_id, departure_at_unix, grace_days, set_by, set_at_unix)\n\
                     VALUES (?1, ?2, 7, 'admin', ?2)",
                    rusqlite::params![account, at],
                )
                .unwrap();
            }
            f.spool.departures_db = Some(db.clone());
            db
        }

        fn dropped_for(f: &Fixture, fp: &str) -> Vec<serde_json::Value> {
            f.exceptions()
                .into_iter()
                .filter(|r| r["fp"] == fp && r["evidence"] == "recipients_dropped")
                .collect()
        }

        /// Station #725 AC 2 to 5: after an account's departure time, new
        /// mail for it is not handed to Postfix. The other recipients of
        /// the same item still get it, the left-out one is recorded once
        /// and named in no `handed_to_postfix` record, relay recipients are
        /// untouched, an account whose departure is still ahead gets its
        /// mail, and after a restore new mail is delivered again.
        #[tokio::test]
        async fn no_new_mail_for_an_account_that_has_left() {
            let _serial = SERIAL.lock().await;
            let mut f =
                Fixture::with_policy("pol-departed", policy(&["--accept-rcpt-domains", "c.test"]));
            let now = oceanmail_station::now_unix();
            let db = departures(&mut f, &[("bob", now - 1), ("dave", now + 3600)]);
            // Mixed: bob (left, by a +tag address and in capitals), carol,
            // dave (leaves later) and a relay recipient with bob's login.
            let mixed = item(
                &f,
                "alice@a.test",
                &[
                    "Bob+news@B.test",
                    "carol@b.test",
                    "dave@b.test",
                    "bob@c.test",
                ],
            );
            // Only bob: set aside, nothing handed over.
            let only = item(&f, "alice@a.test", &["bob@b.test"]);
            f.pass().await;
            f.pass().await;
            assert_eq!(f.calls(), 1, "one hand-off: the mixed item");
            assert_eq!(
                last_call(&f),
                "-oi -f alice@a.test carol@b.test dave@b.test bob@c.test"
            );
            let handed = f.jsonl("handed-to-postfix.jsonl");
            assert_eq!(handed.len(), 1);
            assert_eq!(
                handed[0]["rcpts"],
                serde_json::json!(["carol@b.test", "dave@b.test", "bob@c.test"])
            );
            let dropped = dropped_for(&f, &mixed);
            assert_eq!(dropped.len(), 1, "recorded once over two passes");
            assert_eq!(dropped[0]["rcpts"], serde_json::json!(["Bob+news@B.test"]));
            assert_eq!(dropped[0]["reason"], DEPARTED_REASON);
            let aside = set_aside(&f, &only);
            assert_eq!(aside["reason"], DEPARTED_REASON);
            assert_eq!(aside["rcpts"], serde_json::json!(["bob@b.test"]));

            // A restore removes the departure: new mail reaches bob again.
            rusqlite::Connection::open(&db)
                .unwrap()
                .execute(
                    "DELETE FROM account_departures WHERE account_id = 'bob'",
                    [],
                )
                .unwrap();
            // (Another address: the same bytes would be the same item.)
            let after = item(&f, "alice@a.test", &["bob+back@b.test"]);
            f.pass().await;
            assert_eq!(f.calls(), 2);
            assert_eq!(last_call(&f), "-oi -f alice@a.test bob+back@b.test");
            assert!(f.marker(&after).is_file());
            // The item set aside before the restore stays set aside: the
            // Server holds that mail (ADR-015).
            assert!(f.marker(&format!("{only}.rejected")).is_file());
        }

        /// Gaeta's N1 on #773: the split a record was written for holds for
        /// that item. An item not handed over on the pass that recorded bob
        /// keeps bob out after his restore (the record stays true), and
        /// dave, who leaves before the next pass, is recorded then.
        #[tokio::test]
        async fn a_recorded_split_holds_until_the_hand_off() {
            let _serial = SERIAL.lock().await;
            let mut f = Fixture::with_policy("pol-departed-split", policy(&[]));
            let now = oceanmail_station::now_unix();
            let db = departures(&mut f, &[("bob", now - 1)]);
            let fp = item(
                &f,
                "alice@a.test",
                &["bob@b.test", "carol@b.test", "dave@b.test"],
            );
            f.sendmail_exits(75);
            f.pass().await;
            assert_eq!(f.calls(), 1, "tried, refused");
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute("DELETE FROM account_departures", []).unwrap();
            drop(c);
            departures(&mut f, &[("dave", now - 1)]);
            f.sendmail_exits(0);
            f.pass().await;
            f.pass().await;
            assert_eq!(f.calls(), 2);
            assert_eq!(last_call(&f), "-oi -f alice@a.test carol@b.test");
            let handed = f.jsonl("handed-to-postfix.jsonl");
            assert_eq!(handed[0]["rcpts"], serde_json::json!(["carol@b.test"]));
            let dropped = dropped_for(&f, &fp);
            assert_eq!(dropped.len(), 2, "bob once, then dave once");
            assert_eq!(dropped[0]["rcpts"], serde_json::json!(["bob@b.test"]));
            assert_eq!(dropped[1]["rcpts"], serde_json::json!(["dave@b.test"]));
        }

        /// Station #725 AC 6: when the departures cannot be read, an item
        /// for a local recipient is neither handed over nor dropped nor
        /// recorded; it waits and goes on the first pass that can read
        /// them. An item for relay recipients only needs no read.
        #[tokio::test]
        async fn unreadable_departures_hold_the_item_back() {
            let _serial = SERIAL.lock().await;
            let mut f = Fixture::with_policy(
                "pol-departed-unreadable",
                policy(&["--accept-rcpt-domains", "c.test"]),
            );
            let db = f.spool.root.join("not-a-db");
            fs::create_dir(&db).unwrap();
            f.spool.departures_db = Some(db.clone());
            let local = item(&f, "alice@a.test", &["bob@b.test"]);
            let relay = item(&f, "alice@a.test", &["bob@c.test"]);
            f.pass().await;
            assert_eq!(f.calls(), 1, "only the relay item");
            assert_eq!(last_call(&f), "-oi -f alice@a.test bob@c.test");
            assert!(f.marker(&relay).is_file());
            assert!(!f.marker(&local).exists());
            assert!(!f.marker(&format!("{local}.rejected")).exists());
            assert!(f.exceptions().is_empty(), "nothing recorded");
            // A database without the departure table has had no departure.
            fs::remove_dir(&db).unwrap();
            rusqlite::Connection::open(&db).unwrap();
            f.pass().await;
            assert_eq!(f.calls(), 2);
            assert_eq!(last_call(&f), "-oi -f alice@a.test bob@b.test");
            assert!(f.marker(&local).is_file());
        }

        /// Station #725: an owed `handed_to_postfix` record lists the
        /// recipients the marker wrote before the hand-off, not what the
        /// departures say later. Bob had left at the hand-off and is
        /// restored before the record is written: he is still not named.
        #[tokio::test]
        async fn owed_record_lists_the_recipients_handed_over() {
            let _serial = SERIAL.lock().await;
            let mut f = Fixture::with_policy("pol-departed-owed", policy(&[]));
            let now = oceanmail_station::now_unix();
            let db = departures(&mut f, &[("bob", now - 1)]);
            let fp = item(&f, "alice@a.test", &["bob@b.test", "carol@b.test"]);
            let log_path = f.spool.state().join("handed-to-postfix.jsonl");
            fs::create_dir(&log_path).unwrap();
            f.pass().await;
            assert!(f.marker(&format!("{fp}.handed")).is_file());
            fs::remove_dir(&log_path).unwrap();
            rusqlite::Connection::open(&db)
                .unwrap()
                .execute("DELETE FROM account_departures", [])
                .unwrap();
            f.pass().await;
            assert_eq!(f.calls(), 1, "handed over once");
            let handed = f.jsonl("handed-to-postfix.jsonl");
            assert_eq!(handed.len(), 1);
            assert_eq!(handed[0]["rcpts"], serde_json::json!(["carol@b.test"]));
            assert!(f.marker(&fp).is_file());
        }

        /// An owed `handed_to_postfix` record (main's `.handed` path) lists
        /// only the recipients that were handed over, like the first pass.
        #[tokio::test]
        async fn owed_record_lists_only_accepted_recipients() {
            let _serial = SERIAL.lock().await;
            let f = Fixture::with_policy("pol-owed", policy(&[]));
            let fp = item(&f, "alice@a.test", &["bob@b.test", "x@elsewhere.test"]);
            let log_path = f.spool.state().join("handed-to-postfix.jsonl");
            fs::create_dir(&log_path).unwrap();
            f.pass().await;
            assert!(f.marker(&format!("{fp}.handed")).is_file());
            fs::remove_dir(&log_path).unwrap();
            f.pass().await;
            assert_eq!(last_call(&f), "-oi -f alice@a.test bob@b.test");
            let handed = f.jsonl("handed-to-postfix.jsonl");
            assert_eq!(handed.len(), 1);
            assert_eq!(handed[0]["rcpts"], serde_json::json!(["bob@b.test"]));
            assert!(f.marker(&fp).is_file());
        }

        /// A recipient in the Station's own domain whose local part carries
        /// `%` or `!` routing is not accepted unless every recipient is.
        #[tokio::test]
        async fn routed_local_part_is_not_a_local_recipient() {
            let _serial = SERIAL.lock().await;
            let p = policy(&[]);
            for r in ["x%evil.test@b.test", "evil.test!x@b.test", "a!b%c@B.test"] {
                assert!(!p.rcpt_ok(r), "{r}");
            }
            assert!(p.rcpt_ok("x+tag@b.test"));
            assert!(policy(&["--accept-rcpt-domains", "evil.test"]).rcpt_ok("x@evil.test"));
            assert!(!policy(&["--accept-rcpt-domains", "evil.test"]).rcpt_ok("y%z@evil.test"));
            assert!(policy(&["--accept-rcpt-domains", "*"]).rcpt_ok("x%evil.test@b.test"));

            let f = Fixture::with_policy("pol-routed", policy(&[]));
            let all = item(
                &f,
                "alice@a.test",
                &["x%evil.test@b.test", "evil.test!x@b.test"],
            );
            let part = item(&f, "alice@a.test", &["bob@b.test", "x%evil.test@b.test"]);
            f.pass().await;
            assert_eq!(set_aside(&f, &all)["reason"], "no accepted recipient");
            assert_eq!(last_call(&f), "-oi -f alice@a.test bob@b.test");
            let dropped: Vec<_> = f
                .exceptions()
                .into_iter()
                .filter(|r| r["evidence"] == "recipients_dropped")
                .collect();
            assert_eq!(dropped.len(), 1);
            assert_eq!(dropped[0]["fp"], part);
            assert_eq!(
                dropped[0]["rcpts"],
                serde_json::json!(["x%evil.test@b.test"])
            );
        }

        /// Default sender rule: a peer may not send as an address in this
        /// Station's own domain, or as one with no domain. Bounces pass.
        #[tokio::test]
        async fn sender_in_own_domain_is_set_aside_by_default() {
            let _serial = SERIAL.lock().await;
            let f = Fixture::with_policy("pol-sender", policy(&[]));
            let spoof = item(&f, "captain@B.test", &["bob@b.test"]);
            let bare = item(&f, "root", &["bob@b.test"]);
            let bounce = item(&f, "<>", &["bob@b.test"]);
            given(&f, "testa", &spoof);
            f.pass().await;
            f.pass().await;
            let handed = f.jsonl("handed-to-postfix.jsonl");
            assert_eq!(handed.len(), 1);
            assert_eq!(handed[0]["fp"], bounce);
            let rec = set_aside(&f, &spoof);
            assert_eq!(rec["reason"], "sender not permitted for the sending peer");
            assert_eq!(rec["sender"], "captain@B.test");
            assert_eq!(rec["peers"], serde_json::json!(["testa"]));
            assert_eq!(
                set_aside(&f, &bare)["reason"],
                "sender not permitted for the sending peer"
            );
            assert_eq!(f.exceptions().len(), 2);
            assert_eq!(f.calls(), 1);
        }

        /// Per-peer sender domains. `testa` may send for `a.test` only;
        /// `testc` has no entry and keeps the default rule.
        #[tokio::test]
        async fn per_peer_sender_domains() {
            let _serial = SERIAL.lock().await;
            let f = Fixture::with_policy(
                "pol-peer",
                policy(&["--peer-senders", "testa=a.test+a2.test"]),
            );
            let ok = item(&f, "alice@a.test", &["bob@b.test"]);
            let ok2 = item(&f, "alice@A2.test", &["bob@b.test"]);
            let wrong = item(&f, "mallory@c.test", &["bob@b.test"]);
            let other_peer = item(&f, "carol@c.test", &["bob@b.test"]);
            let both = item(&f, "dave@c.test", &["bob@b.test"]);
            let unknown = item(&f, "alice@a.test", &["carol@b.test"]);
            let bounce = item(&f, "<>", &["carol@b.test"]);
            for fp in [&ok, &ok2, &wrong, &both] {
                given(&f, "testa", fp);
            }
            given(&f, "testc", &other_peer);
            given(&f, "testc", &both);
            f.pass().await;
            f.pass().await;
            let handed: Vec<String> = f
                .jsonl("handed-to-postfix.jsonl")
                .iter()
                .map(|r| r["fp"].as_str().unwrap().to_string())
                .collect();
            for fp in [&ok, &ok2, &other_peer, &both, &bounce] {
                assert!(handed.contains(fp), "{fp} should be handed over");
            }
            assert_eq!(handed.len(), 5);
            let rec = set_aside(&f, &wrong);
            assert_eq!(rec["reason"], "sender not permitted for the sending peer");
            assert_eq!(rec["peers"], serde_json::json!(["testa"]));
            assert_eq!(
                set_aside(&f, &unknown)["reason"],
                "sending peer not recorded"
            );
            assert_eq!(f.exceptions().len(), 2);
        }

        /// `*=` sets the rule for peers without their own entry, and `*=*`
        /// together with `--accept-rcpt-domains *` hands everything over.
        #[tokio::test]
        async fn star_peer_entry_is_the_fallback() {
            let _serial = SERIAL.lock().await;
            let f = Fixture::with_policy(
                "pol-fallback",
                policy(&["--peer-senders", "*=a.test,testc=*"]),
            );
            let a_ok = item(&f, "alice@a.test", &["bob@b.test"]);
            let a_no = item(&f, "zed@z.test", &["bob@b.test"]);
            let c_any = item(&f, "captain@b.test", &["bob@b.test"]);
            given(&f, "testa", &a_ok);
            given(&f, "testa", &a_no);
            given(&f, "testc", &c_any);
            f.pass().await;
            assert_eq!(f.jsonl("handed-to-postfix.jsonl").len(), 2);
            set_aside(&f, &a_no);

            // Only a `*` entry: no recorded peer is needed.
            let f = Fixture::with_policy(
                "pol-open",
                policy(&["--peer-senders", "*=*", "--accept-rcpt-domains", "*"]),
            );
            item(&f, "captain@b.test", &["x@elsewhere.test"]);
            item(&f, "root", &["root"]);
            f.pass().await;
            assert_eq!(f.jsonl("handed-to-postfix.jsonl").len(), 2);
            assert!(f.exceptions().is_empty());
        }

        /// No local domain and nothing accepted: items are held, not set
        /// aside, so a missing setting loses no mail.
        #[tokio::test]
        async fn without_any_accepted_domain_items_are_held() {
            let _serial = SERIAL.lock().await;
            let none = DeliveryPolicy {
                local: BTreeSet::new(),
                relay: DomainSet::none(),
                peer_senders: HashMap::new(),
            };
            assert!(none.accepts_nothing());
            let mut f = Fixture::with_policy("pol-held", none);
            let fp = item(&f, "alice@a.test", &["bob@b.test"]);
            let junk = f.hold(b"junk\n\n");
            f.pass().await;
            f.pass().await;
            assert_eq!(f.calls(), 0);
            assert!(f.exceptions().is_empty());
            assert!(fs::read_dir(f.spool.delivered()).unwrap().next().is_none());
            // With a policy, the same store is processed as usual.
            f.spool.policy = policy(&[]);
            f.pass().await;
            assert_eq!(f.jsonl("handed-to-postfix.jsonl")[0]["fp"], fp);
            assert!(f.marker(&format!("{junk}.rejected")).is_file());
        }

        #[test]
        fn givers_are_recorded_once_per_peer_for_stored_items_only() {
            let f = Fixture::with_policy("pol-givers", policy(&[]));
            let fp = "ab".repeat(32);
            given(&f, "testa", &fp);
            given(&f, "testa", &fp);
            given(&f, "testc", &fp);
            assert_eq!(f.spool.givers(&fp), ["testa", "testc"]);
            let refused = session::CustodyEvent {
                index: 0,
                fp: "cd".repeat(32),
                size: 1,
                status: oceanmail_station::ocp::wire::CustodyStatus::Refused,
                repeat: false,
            };
            f.spool.note_givers("testa", std::slice::from_ref(&refused));
            assert!(f.spool.givers(&refused.fp).is_empty());
            // Already handed over: a repeat custody slip adds nothing.
            let done = "ef".repeat(32);
            fs::write(f.marker(&done), b"").unwrap();
            given(&f, "testa", &done);
            assert!(f.spool.givers(&done).is_empty());
        }

        fn parse(argv: &[&str]) -> Result<DeliveryPolicy, String> {
            let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
            DeliveryPolicy::from_args(&Args::parse(&argv).unwrap())
        }

        #[test]
        fn policy_options() {
            let dir = std::env::temp_dir().join(format!(
                "oceanmail-ocp-policy-conf-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&dir).unwrap();
            let conf = dir.join("station.conf");
            fs::write(
                &conf,
                "# setup\ngrid_name=testb\nmail_domain=Boat.Example\n",
            )
            .unwrap();
            let conf = conf.to_str().unwrap();

            // The default: the Station's own domain from station.conf,
            // nothing for relay, no per-peer entry.
            let p = parse(&["--station-conf", conf]).unwrap();
            assert_eq!(p.local, BTreeSet::from(["boat.example".to_string()]));
            assert!(p.relay.is_empty() && p.peer_senders.is_empty());
            assert!(!p.accepts_nothing());
            assert!(p.rcpt_ok("bob@boat.example") && !p.rcpt_ok("bob@localhost"));

            // --local-domains replaces the file.
            let p = parse(&[
                "--station-conf",
                "/nonexistent",
                "--local-domains",
                "x.test,y.test",
            ])
            .unwrap();
            assert_eq!(p.local.len(), 2);

            // A named file that cannot be used is an error, never "accept".
            assert!(parse(&["--station-conf", "/nonexistent/station.conf"]).is_err());
            let empty = dir.join("empty.conf");
            fs::write(&empty, "grid_name=testb\n").unwrap();
            assert!(parse(&["--station-conf", empty.to_str().unwrap()]).is_err());

            for bad in [
                vec!["--local-domains", "*"],
                vec!["--local-domains", "a.test,,b.test"],
                vec!["--local-domains", "a b.test"],
                vec![
                    "--local-domains",
                    "x.test",
                    "--accept-rcpt-domains",
                    "-x.test",
                ],
                vec!["--local-domains", "x.test", "--peer-senders", "testa"],
                vec![
                    "--local-domains",
                    "x.test",
                    "--peer-senders",
                    "TestA=a.test",
                ],
                vec![
                    "--local-domains",
                    "x.test",
                    "--peer-senders",
                    "testa=a.test,testa=b.test",
                ],
                vec!["--local-domains", "x.test", "--peer-senders", "testa="],
            ] {
                assert!(parse(&bad).is_err(), "{bad:?} should be refused");
            }
            let _ = fs::remove_dir_all(&dir);
        }

        #[test]
        fn station_conf_mail_domain() {
            assert_eq!(
                conf_mail_domain("grid_name=a\nmail_domain=a.test\n").as_deref(),
                Some("a.test")
            );
            assert_eq!(
                conf_mail_domain("mail_domain=\"A.Test\"\n").as_deref(),
                Some("a.test")
            );
            assert_eq!(conf_mail_domain("grid_name=a\n"), None);
            assert_eq!(conf_mail_domain("mail_domain=\n"), None);
            assert_eq!(conf_mail_domain("#mail_domain=a.test\n"), None);
        }
    }

    /// Helios B1: `sendmail` took the item but the `handed_to_postfix`
    /// record cannot be written. The item is not handed over again, and the
    /// record is written on a later pass.
    #[tokio::test]
    async fn a_handed_over_item_is_recorded_once_the_log_can_be_written() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("handed-logfail");
        let fp = f.mail();
        let log_path = f.spool.state().join("handed-to-postfix.jsonl");
        fs::create_dir(&log_path).unwrap();
        f.pass().await;
        f.pass().await;
        assert_eq!(f.calls(), 1, "handed over once");
        assert!(f.marker(&format!("{fp}.handed")).is_file());
        assert!(!f.marker(&fp).exists());
        assert!(!f.marker(&format!("{fp}.pending")).exists());
        // The record written later keeps the hand-off's own time, the
        // marker's (Codex P2 on #624): here an hour before the write.
        let began = SystemTime::now() - Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(f.marker(&format!("{fp}.handed")))
            .unwrap()
            .set_modified(began)
            .unwrap();
        fs::remove_dir(&log_path).unwrap();
        f.pass().await;
        f.pass().await;
        let handed = f.jsonl("handed-to-postfix.jsonl");
        assert_eq!(handed.len(), 1);
        assert_eq!(handed[0]["fp"], fp);
        assert_eq!(handed[0]["message_id"], "<m1@a.test>");
        let began = began.duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let at = handed[0]["handed_at"].as_f64().unwrap();
        assert!((at - began).abs() < 0.01, "{at} vs {began}");
        assert!(handed[0]["ts"].as_f64().unwrap() > at + 3000.0);
        assert_eq!(f.calls(), 1);
        assert!(f.marker(&fp).is_file());
        assert!(!f.marker(&format!("{fp}.handed")).exists());
        assert!(f.exceptions().is_empty());
    }

    /// Codex P2 (#189): an owed `handed_to_postfix` record is built only
    /// from stored bytes that still match the fingerprint. Altered bytes
    /// leave the record owed and the item is not handed over again.
    #[tokio::test]
    async fn an_owed_record_waits_while_the_stored_bytes_do_not_match() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("handed-altered");
        let fp = f.mail();
        let log_path = f.spool.state().join("handed-to-postfix.jsonl");
        fs::create_dir(&log_path).unwrap();
        f.pass().await;
        assert!(f.marker(&format!("{fp}.handed")).is_file());
        fs::remove_dir(&log_path).unwrap();
        let stored = f.spool.inbox().join(&fp);
        let original = fs::read(&stored).unwrap();
        fs::write(
            &stored,
            mail_item(
                "x@x.test",
                &["y@y.test".into()],
                b"Message-ID: <other@x.test>\n\nhello\n",
            ),
        )
        .unwrap();
        f.pass().await;
        assert!(f.jsonl("handed-to-postfix.jsonl").is_empty());
        assert!(f.marker(&format!("{fp}.handed")).is_file());
        assert!(!f.marker(&fp).exists());
        assert!(f.exceptions().is_empty(), "not set aside: Postfix has it");
        fs::write(&stored, original).unwrap();
        f.pass().await;
        let handed = f.jsonl("handed-to-postfix.jsonl");
        assert_eq!(handed.len(), 1);
        assert_eq!(handed[0]["message_id"], "<m1@a.test>");
        assert_eq!(handed[0]["sender"], "a@a.test");
        assert_eq!(f.calls(), 1);
        assert!(f.marker(&fp).is_file());
    }

    /// Codex P2 (#189): a `sendmail` killed by a signal may have queued the
    /// message, so it is `handoff_in_doubt`, not `handoff_failed`.
    #[tokio::test]
    async fn a_sendmail_killed_by_a_signal_is_in_doubt() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("signal");
        let fp = f.mail();
        fs::write(f.spool.root.join("kill"), b"").unwrap();
        f.pass().await;
        f.pass().await;
        let recs = f.exceptions();
        assert_eq!(recs.len(), 1, "one record, not one per pass");
        assert_eq!(recs[0]["fp"], fp);
        assert_eq!(recs[0]["evidence"], "handoff_in_doubt");
        assert!(recs[0]["error"].as_str().unwrap().contains("signal"));
        assert!(f.jsonl("handed-to-postfix.jsonl").is_empty());
        fs::remove_file(f.spool.root.join("kill")).unwrap();
        f.pass().await;
        assert_eq!(f.exceptions().len(), 1);
        assert_eq!(f.jsonl("handed-to-postfix.jsonl").len(), 1);
        assert!(f.marker(&fp).is_file());
    }

    /// Helios B2: a killed `sendmail` may have queued the message, so a
    /// timeout is `handoff_in_doubt`, once per item, never `handoff_failed`.
    #[tokio::test]
    async fn a_timed_out_handoff_is_in_doubt_once_then_handed_over() {
        let _serial = SERIAL.lock().await;
        let mut f = Fixture::new("timeout");
        f.spool.sendmail_timeout = Duration::from_millis(300);
        let fp = f.mail();
        fs::write(f.spool.root.join("sleep"), "5").unwrap();
        f.pass().await;
        f.pass().await;
        let recs = f.exceptions();
        assert_eq!(recs.len(), 1, "one record, not one per pass");
        assert_eq!(recs[0]["fp"], fp);
        assert_eq!(recs[0]["evidence"], "handoff_in_doubt");
        assert_eq!(recs[0]["error"], "timed out");
        assert!(!f.marker(&format!("{fp}.pending")).exists());
        assert!(f.jsonl("handed-to-postfix.jsonl").is_empty());
        fs::remove_file(f.spool.root.join("sleep")).unwrap();
        // Station #592: the 300 ms limit is only for the sleeping attempts.
        // The retry must not time out too: on a loaded runner the fake
        // `sendmail` (a shell and its children) can take longer than that.
        f.spool.sendmail_timeout = Fixture::SENDMAIL_TIMEOUT;
        f.pass().await;
        assert_eq!(f.exceptions().len(), 1);
        assert_eq!(f.jsonl("handed-to-postfix.jsonl").len(), 1);
        assert!(f.marker(&fp).is_file());
    }

    /// A timeout whose record cannot be written keeps its `.pending`
    /// marker, so the next pass reports the item before it retries.
    #[tokio::test]
    async fn an_unrecorded_timeout_keeps_the_item_in_doubt() {
        let _serial = SERIAL.lock().await;
        let mut f = Fixture::new("timeout-logfail");
        f.spool.sendmail_timeout = Duration::from_millis(300);
        let fp = f.mail();
        fs::write(f.spool.root.join("sleep"), "5").unwrap();
        let log_path = f.spool.state().join("handoff-exceptions.jsonl");
        fs::create_dir(&log_path).unwrap();
        f.pass().await;
        assert!(f.marker(&format!("{fp}.pending")).is_file());
        // Station #592: the killed attempt logs its call only if the fake
        // `sendmail` got that far within 300 ms, which a loaded runner may
        // not allow, so later counts are taken against this one.
        let first = f.calls();
        assert!(first <= 1);
        fs::remove_file(f.spool.root.join("sleep")).unwrap();
        // As above, the retry gets the normal limit.
        f.spool.sendmail_timeout = Fixture::SENDMAIL_TIMEOUT;
        f.pass().await;
        assert_eq!(f.calls(), first, "waits for the in-doubt record");
        fs::remove_dir(&log_path).unwrap();
        f.pass().await;
        let recs = f.exceptions();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0]["evidence"], "handoff_in_doubt");
        assert_eq!(
            f.calls(),
            first + 1,
            "one retry, once the record is written"
        );
        assert!(f.marker(&fp).is_file());
    }

    /// Helios T1: an in-doubt item whose retry fails is reported once, then
    /// treated as any failed hand-off (its `.pending` marker goes).
    #[tokio::test]
    async fn in_doubt_then_failing_retry_is_reported_once_each() {
        let _serial = SERIAL.lock().await;
        let f = Fixture::new("indoubt-fail");
        let fp = f.mail();
        fs::write(f.marker(&format!("{fp}.pending")), b"").unwrap();
        f.sendmail_exits(75);
        for _ in 0..3 {
            f.pass().await;
        }
        let kinds: Vec<_> = f
            .exceptions()
            .iter()
            .map(|r| r["evidence"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(kinds, ["handoff_in_doubt", "handoff_failed"]);
        assert_eq!(f.calls(), 3);
        assert!(!f.marker(&format!("{fp}.pending")).exists());
        f.sendmail_exits(0);
        f.pass().await;
        assert_eq!(f.jsonl("handed-to-postfix.jsonl").len(), 1);
        assert_eq!(f.exceptions().len(), 2);
        assert_eq!(f.calls(), 4);
    }

    /// Helios T2: a `sendmail` that cannot be started is a failed hand-off.
    #[tokio::test]
    async fn a_sendmail_that_cannot_start_is_recorded_once() {
        let _serial = SERIAL.lock().await;
        let mut f = Fixture::new("nospawn");
        f.spool.sendmail = f.spool.root.join("missing").to_string_lossy().into_owned();
        let fp = f.mail();
        f.pass().await;
        f.pass().await;
        let recs = f.exceptions();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0]["fp"], fp);
        assert_eq!(recs[0]["evidence"], "handoff_failed");
        assert!(!recs[0]["error"].as_str().unwrap().is_empty());
        assert!(!f.marker(&format!("{fp}.pending")).exists());
    }

    /// Roslin N1: a record appended after a torn line starts on its own
    /// line, so only the torn line is unreadable.
    #[test]
    fn a_record_after_a_torn_line_starts_on_a_new_line() {
        let dir = std::env::temp_dir().join(format!(
            "oceanmail-ocp-torn-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log.jsonl");
        fs::write(&path, b"{\"fp\":\"torn").unwrap();
        try_jlog(&path, serde_json::json!({"fp": "a"})).unwrap();
        try_jlog(&path, serde_json::json!({"fp": "b"})).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        for (line, fp) in lines[1..].iter().zip(["a", "b"]) {
            let rec: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(rec["fp"], fp);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Station #688: every session's signals carry the radio claim as
    /// `preempt`, and the stop grace's `lost` stays as it was.
    #[tokio::test]
    async fn session_signals_carry_the_radio_claim() {
        let (_stop_tx, mut stop) = Stop::manual(Duration::from_secs(30));
        let (claim_tx, claim) = RadioClaim::manual();
        stop.claim = claim;
        let signals = stop.session_signals(LinkSignals::default());
        let mut preempt = signals.preempt.expect("preempt is set");
        assert!(!*preempt.borrow());
        assert!(!*signals.lost.as_ref().unwrap().borrow());
        claim_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), preempt.wait_for(|v| *v))
            .await
            .expect("the claim reaches the session")
            .unwrap();
        assert!(stop.claim.held());
        assert!(!*signals.lost.as_ref().unwrap().borrow(), "not a link loss");
    }

    /// Station #289: once a stop is requested, a running hand-off is
    /// abandoned when the grace runs out, not after the 120 s sendmail
    /// timeout. It is recorded as in doubt, and no further item is handed
    /// over on that pass.
    #[tokio::test]
    async fn stop_during_a_slow_sendmail_ends_within_the_grace() {
        let _g = SERIAL.lock().await;
        let mut f = Fixture::new("stop-slow");
        let (tx, stop) = Stop::manual(Duration::from_secs(1));
        f.spool.stop = Some(stop);
        fs::write(f.spool.root.join("sleep"), "60").unwrap();
        let first = f.mail();
        let second = f.hold(&mail_item(
            "a@a.test",
            &["c@b.test".into()],
            b"Message-ID: <m2@a.test>\n\nagain\n",
        ));
        let f = std::sync::Arc::new(f);
        let pass = {
            let f = f.clone();
            tokio::spawn(async move { f.pass().await })
        };
        // Wait until the first hand-off is running.
        let calls = f.spool.root.join("calls");
        let t0 = Instant::now();
        while !calls.exists() {
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "sendmail never started"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let asked = Instant::now();
        tx.send(Some(("SIGTERM", asked))).unwrap();
        tokio::time::timeout(Duration::from_secs(10), pass)
            .await
            .expect("the pass ends soon after the grace")
            .unwrap();
        let took = asked.elapsed();
        assert!(
            took >= Duration::from_millis(900),
            "ended before the grace: {took:?}"
        );
        assert!(took < Duration::from_secs(5), "took {took:?}");

        // One hand-off started; the other item waits for the next start.
        assert_eq!(f.calls(), 1);
        let ex = f.exceptions();
        let doubt: Vec<_> = ex
            .iter()
            .filter(|r| r["evidence"] == "handoff_in_doubt")
            .collect();
        assert_eq!(doubt.len(), 1, "{ex:?}");
        let fp = doubt[0]["fp"].as_str().unwrap().to_string();
        assert!(fp == first || fp == second);
        assert!(
            doubt[0]["error"].as_str().unwrap().contains("stopping"),
            "{ex:?}"
        );
        // Recorded, so the progress marker is gone; nothing counts as handed.
        let d = f.spool.delivered();
        for x in [&first, &second] {
            assert!(!d.join(format!("{x}.pending")).exists());
            assert!(!d.join(format!("{x}.handed")).exists());
            assert!(!d.join(x).exists());
        }
    }

    /// Station #289: a hand-off that ends inside the grace is kept, and no
    /// new one starts after it.
    #[tokio::test]
    async fn stop_lets_the_running_hand_off_finish_and_starts_no_other() {
        let _g = SERIAL.lock().await;
        let mut f = Fixture::new("stop-finish");
        let (tx, stop) = Stop::manual(Duration::from_secs(30));
        f.spool.stop = Some(stop);
        fs::write(f.spool.root.join("sleep"), "1").unwrap();
        let first = f.mail();
        let second = f.hold(&mail_item(
            "a@a.test",
            &["c@b.test".into()],
            b"Message-ID: <m2@a.test>\n\nagain\n",
        ));
        let f = std::sync::Arc::new(f);
        let pass = {
            let f = f.clone();
            tokio::spawn(async move { f.pass().await })
        };
        let calls = f.spool.root.join("calls");
        let t0 = Instant::now();
        while !calls.exists() {
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "sendmail never started"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tx.send(Some(("SIGTERM", Instant::now()))).unwrap();
        tokio::time::timeout(Duration::from_secs(10), pass)
            .await
            .expect("the pass ends after the running hand-off")
            .unwrap();
        assert_eq!(f.calls(), 1);
        let d = f.spool.delivered();
        let handed: Vec<_> = [&first, &second]
            .into_iter()
            .filter(|x| d.join(x).exists() || d.join(format!("{x}.handed")).exists())
            .collect();
        assert_eq!(handed.len(), 1, "exactly the running hand-off is kept");
        assert!(f
            .jsonl("exceptions.jsonl")
            .iter()
            .all(|r| r["evidence"] != "handoff_in_doubt"));
    }

    /// Station #289: a stop requested before a pass (the start-up pass, or
    /// the one after a session) starts no hand-off at all.
    #[tokio::test]
    async fn no_hand_off_starts_once_a_stop_is_requested() {
        let _g = SERIAL.lock().await;
        let mut f = Fixture::new("stop-before");
        let (tx, stop) = Stop::manual(Duration::from_secs(30));
        f.spool.stop = Some(stop);
        let fp = f.mail();
        tx.send(Some(("SIGINT", Instant::now()))).unwrap();
        tokio::time::timeout(Duration::from_secs(5), f.pass())
            .await
            .expect("returns at once");
        assert!(!f.spool.root.join("calls").exists());
        assert!(!f.spool.delivered().join(format!("{fp}.pending")).exists());
        // Without the stop, the next start hands it over.
        f.spool.stop = None;
        f.pass().await;
        assert_eq!(f.calls(), 1);
    }
}

#[cfg(test)]
mod inbound_limits_tests {
    //! Station #187 (with #124 folded in): inbound spool limits.
    use super::*;
    use oceanmail_station::ocp::wire::{fingerprint, CustodyStatus, OfferEntry};

    fn spool(tag: &str, limits: InboundLimits) -> (Spool, ItemStore) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "oceanmail-ocp-limits-{}-{nanos}-{tag}",
            std::process::id()
        ));
        let spool = Spool {
            root,
            sendmail: "/bin/false".into(),
            policy: DeliveryPolicy::accept_all(),
            limits,
            held_logged: Default::default(),
            sendmail_timeout: Duration::from_secs(120),
            approval: None,
            departures_db: None,
            relay: RelayGate::default(),
            objects: None,
            stop: None,
        };
        for d in [spool.inbox(), spool.state(), spool.delivered()] {
            fs::create_dir_all(d).unwrap();
        }
        let store = ItemStore::open(spool.inbox()).unwrap();
        (spool, store)
    }

    fn only(f: impl FnOnce(&mut InboundLimits)) -> InboundLimits {
        let mut l = InboundLimits::OFF;
        f(&mut l);
        l
    }

    fn data(len: usize, seed: u8) -> Vec<u8> {
        (0..len).map(|i| seed.wrapping_add(i as u8)).collect()
    }

    fn entry(d: &[u8]) -> OfferEntry {
        OfferEntry {
            fp: fingerprint(d),
            size: d.len() as u64,
            band: 1,
            flags: 0,
        }
    }

    /// Hold `d` complete, with custody given by `peer`.
    fn hold(spool: &Spool, store: &ItemStore, d: &[u8], peer: &str) {
        let fp = fingerprint(d);
        store.write(&fp, 0, d).unwrap();
        store.finish(&fp, d.len() as u64).unwrap();
        fs::write(
            spool.delivered().join(format!("{}.from", hex(&fp))),
            format!("{peer}\n"),
        )
        .unwrap();
    }

    fn refused(spool: &Spool) -> Vec<serde_json::Value> {
        fs::read_to_string(spool.refused_log())
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn defaults_are_on_and_zero_turns_each_off() {
        let a = Args::parse(&[]).unwrap();
        let l = InboundLimits::from_args(&a).unwrap();
        assert_eq!(l, InboundLimits::DEFAULT);
        assert!(l.peer_items > 0 && l.peer_bytes > 0 && l.total_items > 0);
        assert!(l.total_bytes > 0 && l.min_free_bytes > 0);
        let argv: Vec<String> = [
            "--max-peer-items",
            "0",
            "--max-peer-bytes",
            "0",
            "--max-total-items",
            "0",
            "--max-total-bytes",
            "0",
            "--min-free-bytes",
            "0",
            "--max-relay-bytes",
            "0",
        ]
        .map(String::from)
        .to_vec();
        assert!(InboundLimits::from_args(&Args::parse(&argv).unwrap())
            .unwrap()
            .is_off());
        let bad: Vec<String> = ["--max-peer-items", "x"].map(String::from).to_vec();
        assert!(InboundLimits::from_args(&Args::parse(&bad).unwrap()).is_err());
    }

    /// Station #211 AC 2: the relay share is a setting, on by default at
    /// half the total (spec §7: 2x space, relay cap 1x), and can't be as
    /// large as the total.
    #[test]
    fn relay_share_default_is_half_the_total_and_must_stay_below_it() {
        let d = InboundLimits::DEFAULT;
        assert_eq!(d.relay_bytes * 2, d.total_bytes);
        let parse = |v: &[&str]| {
            let argv: Vec<String> = v.iter().map(|s| s.to_string()).collect();
            InboundLimits::from_args(&Args::parse(&argv).unwrap())
        };
        assert_eq!(
            parse(&["--max-relay-bytes", "1000"]).unwrap().relay_bytes,
            1000
        );
        let err = parse(&["--max-relay-bytes", "268435456"]).unwrap_err();
        assert!(err.contains("--max-relay-bytes"), "{err}");
        assert!(parse(&["--max-total-bytes", "100", "--max-relay-bytes", "99"]).is_ok());
        assert!(parse(&["--max-total-bytes", "0", "--max-relay-bytes", "500"]).is_ok());
        assert!(parse(&["--max-relay-bytes", "0"]).is_ok());
    }

    /// A Station whose local domain is `here.test`.
    fn local_spool(tag: &str, limits: InboundLimits) -> (Spool, ItemStore) {
        let (mut sp, store) = spool(tag, limits);
        let argv: Vec<String> = ["--local-domains", "here.test"].map(String::from).to_vec();
        sp.policy = DeliveryPolicy::from_args(&Args::parse(&argv).unwrap()).unwrap();
        (sp, store)
    }

    fn mail(rcpts: &[&str], body_len: usize) -> Vec<u8> {
        let rcpts: Vec<String> = rcpts.iter().map(|r| r.to_string()).collect();
        let body = vec![b'x'; body_len];
        mail_item("alice@away.test", &rcpts, &body)
    }

    /// Station #211 AC 1: relay mail is held in a capped share and can't
    /// crowd out local mail; local mail is never refused for it.
    #[test]
    fn relay_mail_is_capped_and_local_mail_is_not() {
        let held = mail(&["x@far.test"], 400);
        let cap = held.len() as u64 + 300;
        let (sp, store) = local_spool("relay", only(|l| l.relay_bytes = cap));
        hold(&sp, &store, &held, "P");
        // Local and mixed items: never counted against the share.
        hold(&sp, &store, &mail(&["bob@here.test"], 4000), "P");
        hold(
            &sp,
            &store,
            &mail(&["bob@HERE.test.", "x@far.test"], 4000),
            "P",
        );

        let adm = Admission::new(&sp, &store, "Q");
        let big = mail(&["y@far.test"], 400);
        assert!(big.len() as u64 > 300);
        assert!(adm.admit(&entry(&big)));
        assert!(!adm.check(&entry(&big), &big), "relay over the share");
        let local = mail(&["carol@here.test"], 400);
        assert!(adm.admit(&entry(&local)));
        assert!(adm.check(&entry(&local), &local), "local mail has priority");
        let bare = mail(&["root"], 400);
        assert!(adm.check(&entry(&bare), &bare), "no domain: delivered here");
        // Two small relay items in one session add up.
        let s1 = mail(&["a@far.test"], 150);
        let s2 = mail(&["b@far.test"], 151);
        assert!((s1.len() + s2.len()) as u64 > 300 && s1.len() as u64 <= 300);
        assert!(adm.admit(&entry(&s1)) && adm.admit(&entry(&s2)));
        assert!(adm.check(&entry(&s1), &s1));
        assert!(
            !adm.check(&entry(&s2), &s2),
            "the first counts for the next"
        );
        adm.finish("answered", true);

        let r = refused(&sp);
        assert_eq!(r.len(), 2, "{r:?}");
        for x in &r {
            assert_eq!(x["status"], 2);
            assert_eq!(x["reason"], format!("relay share ({cap} bytes)"));
        }
        let offered = |d: &[u8]| !sp.offers(&hex(&fingerprint(d))).is_empty();
        assert!(!offered(&big) && !offered(&s2), "refused: no offer kept");
        assert!(offered(&local) && offered(&s1));
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Station #525 AC 1-3: an item refused for the relay share is
    /// remembered and refused before WANT while the share has no room for
    /// it, with the same reason; once there is room it is wanted again and
    /// forgotten. The memory is a file, so a new session (or a restarted
    /// Station) uses it.
    #[test]
    fn relay_share_refusal_is_remembered_until_there_is_room() {
        let held = mail(&["x@far.test"], 400);
        let cap = held.len() as u64 + 300;
        let (mut sp, store) = local_spool("relay-mem", only(|l| l.relay_bytes = cap));
        hold(&sp, &store, &held, "P");
        let big = mail(&["y@far.test"], 400);
        let local = mail(&["carol@here.test"], 400);
        let fp = hex(&fingerprint(&big));

        // Refused after arrival, as before #525, and remembered.
        let adm = Admission::new(&sp, &store, "Q");
        assert!(adm.admit(&entry(&big)));
        assert!(!adm.check(&entry(&big), &big));
        adm.finish("answered", true);
        assert_eq!(read_relay_refused(&sp), vec![fp.clone()]);

        // Offered again: refused before WANT, same reason; local mail
        // and other relay items that fit are not affected.
        let small = mail(&["z@far.test"], 10);
        assert!((held.len() + small.len()) as u64 <= cap);
        let adm = Admission::new(&sp, &store, "Q");
        assert!(!adm.admit(&entry(&big)), "remembered: refused before WANT");
        assert!(adm.admit(&entry(&local)));
        assert!(adm.admit(&entry(&small)));
        adm.finish("answered", true);
        let r = refused(&sp);
        assert_eq!(r.len(), 2, "{r:?}");
        for x in &r {
            assert_eq!(x["fp"], fp);
            assert_eq!(x["reason"], format!("relay share ({cap} bytes)"));
        }
        assert_eq!(read_relay_refused(&sp), vec![fp.clone()]);

        // Not committed (0.3 OFFER never authenticated): nothing changes.
        sp.limits.relay_bytes = cap + big.len() as u64;
        let adm = Admission::new(&sp, &store, "Q");
        assert!(adm.admit(&entry(&big)), "the share has room now");
        adm.finish("answered", false);
        assert_eq!(read_relay_refused(&sp), vec![fp.clone()]);

        // Room: wanted again, and forgotten once the session commits.
        let adm = Admission::new(&sp, &store, "Q");
        assert!(adm.admit(&entry(&big)));
        assert!(adm.check(&entry(&big), &big));
        adm.finish("answered", true);
        assert!(read_relay_refused(&sp).is_empty());
        assert_eq!(refused(&sp).len(), 2);
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Station #525 AC 3: the memory is bounded (oldest forgotten first),
    /// and a record written for other local domains is not used.
    #[test]
    fn relay_share_memory_is_bounded_and_tied_to_local_domains() {
        let (mut sp, _store) = local_spool("relay-mem-bound", only(|l| l.relay_bytes = 1000));
        let fps: Vec<String> = (0..RELAY_REFUSED_MAX + 10)
            .map(|i| format!("{i:064x}"))
            .collect();
        update_relay_refused(&sp, &fps[..RELAY_REFUSED_MAX], &[]);
        assert_eq!(read_relay_refused(&sp).len(), RELAY_REFUSED_MAX);
        update_relay_refused(&sp, &fps[RELAY_REFUSED_MAX..], &[]);
        let kept = read_relay_refused(&sp);
        assert_eq!(kept.len(), RELAY_REFUSED_MAX);
        assert_eq!(kept[0], fps[10], "the oldest go first");
        assert_eq!(kept.last(), fps.last());
        // Refused again: moves to the newest, not kept twice.
        update_relay_refused(&sp, &[fps[10].clone()], &[]);
        let kept = read_relay_refused(&sp);
        assert_eq!(
            (kept.len(), kept.last()),
            (RELAY_REFUSED_MAX, Some(&fps[10]))
        );
        update_relay_refused(&sp, &[], &[fps[10].clone()]);
        assert_eq!(read_relay_refused(&sp).len(), RELAY_REFUSED_MAX - 1);
        assert!(!sp.state().read_dir().unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")));

        // Other local domains: an item may be local mail now.
        let argv: Vec<String> = ["--local-domains", "here.test,far.test"]
            .map(String::from)
            .to_vec();
        sp.policy = DeliveryPolicy::from_args(&Args::parse(&argv).unwrap()).unwrap();
        assert!(read_relay_refused(&sp).is_empty());
        // A broken record is no memory, not an error.
        fs::write(relay_refused_path(&sp), "{not json").unwrap();
        assert!(read_relay_refused(&sp).is_empty());
        update_relay_refused(&sp, &[fps[0].clone()], &[]);
        assert_eq!(read_relay_refused(&sp), vec![fps[0].clone()]);
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Station #612: after the rename, `state/` itself is synced; a
    /// directory that can't be opened is an error for the caller to log.
    /// The sync itself can't be observed from here, so the test also shows
    /// that the update it follows ran: the record is in place and reads
    /// back (Athena's nit 1 on #620, station #630).
    #[test]
    fn relay_share_memory_syncs_its_directory() {
        let (sp, _store) = local_spool("relay-mem-sync", only(|l| l.relay_bytes = 1000));
        let fp = format!("{:064x}", 1);
        update_relay_refused(&sp, std::slice::from_ref(&fp), &[]);
        assert!(relay_refused_path(&sp).is_file());
        assert_eq!(read_relay_refused(&sp), vec![fp]);
        assert!(sync_relay_refused_dir(&sp.state()).is_ok());
        assert!(sync_relay_refused_dir(&sp.root.join("no-such-dir")).is_err());
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// What the share counts: complete relay items not yet handed over.
    /// Handed items, partials and unparseable items don't count; with no
    /// local domain known, every item is relay mail.
    #[test]
    fn relay_share_counts_only_held_complete_relay_items() {
        let relay = mail(&["x@far.test"], 400);
        let cap = relay.len() as u64;
        let (sp, store) = local_spool("relayc", only(|l| l.relay_bytes = cap));
        // Handed to Postfix: no longer held.
        hold(&sp, &store, &relay, "P");
        fs::write(sp.delivered().join(hex(&fingerprint(&relay))), "").unwrap();
        // A partial relay item: recipients not known yet.
        let part = mail(&["z@far.test"], 400);
        store.write(&fingerprint(&part), 0, &part[..10]).unwrap();
        // Not a mail item: never passed on.
        hold(&sp, &store, &data(5000, 7), "P");
        let next = mail(&["w@far.test"], 400);
        assert!(next.len() as u64 <= cap);
        let adm = Admission::new(&sp, &store, "P");
        assert!(adm.check(&entry(&next), &next));
        // The item being checked is not counted twice when already stored.
        hold(&sp, &store, &next, "P");
        assert!(Admission::new(&sp, &store, "P").check(&entry(&next), &next));
        let _ = fs::remove_dir_all(&sp.root);

        let (sp, store) = spool("relayn", only(|l| l.relay_bytes = cap));
        hold(&sp, &store, &mail(&["bob@here.test"], 400), "P");
        let any = mail(&["bob@here.test"], 1);
        assert!(!Admission::new(&sp, &store, "P").check(&entry(&any), &any));
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Helios's C1 on #509: a routed recipient (`%` or `!` in the local
    /// part) is relay mail even under a local domain, so it fills the share
    /// and never makes an item local mail.
    #[test]
    fn relay_share_counts_routed_recipients_as_relay_mail() {
        for (n, r) in ["x%far.test@here.test", "far.test!x"]
            .into_iter()
            .enumerate()
        {
            let routed = mail(&[r], 400);
            let cap = routed.len() as u64;
            let (sp, store) = local_spool(&format!("relayr{n}"), only(|l| l.relay_bytes = cap));
            hold(&sp, &store, &routed, "P");
            let next = mail(&["w@far.test"], 1);
            assert!(
                !Admission::new(&sp, &store, "P").check(&entry(&next), &next),
                "{r}: the routed item fills the share"
            );
            let _ = fs::remove_dir_all(&sp.root);

            let (sp, store) = local_spool(&format!("relayq{n}"), only(|l| l.relay_bytes = 1));
            assert!(
                !Admission::new(&sp, &store, "P").check(&entry(&routed), &routed),
                "{r}: a routed item is refused for the share"
            );
            let _ = fs::remove_dir_all(&sp.root);
        }
    }

    /// Station #561 (Codex P2 on #509): an item that can't be classified now
    /// (out of memory) counts as relay mail; a bad item is just not relay
    /// mail.
    #[test]
    fn unclassified_item_counts_as_relay_mail() {
        assert_eq!(
            accounted_envelope(Err(MailItemError::Retry("no memory".into()))),
            Envelope::Unclassified
        );
        assert_eq!(
            accounted_envelope(Err(MailItemError::Bad("x".into()))),
            Envelope::NotMail
        );
        let item = mail(&["a@far.test"], 1);
        assert_eq!(
            accounted_envelope(parse_mail_item(&item)),
            Envelope::Known(
                "alice@away.test".to_string(),
                vec!["a@far.test".to_string()]
            )
        );
    }

    /// Station #561 AC 1-3: an arriving item the decoder can't read for
    /// lack of memory never takes the relay share past its cap. With room,
    /// it is taken and counted as relay mail; without, it is refused with
    /// its own reason (not remembered as relay mail, #525). With the share
    /// off it is taken, as before (#226 N2).
    #[test]
    fn out_of_memory_item_never_takes_the_share_past_its_cap() {
        let oom = || Err(MailItemError::Retry("no memory".into()));
        let held = mail(&["x@far.test"], 400);
        let cap = held.len() as u64 + 300;
        let (mut sp, store) = local_spool("relay-oom", only(|l| l.relay_bytes = cap));
        hold(&sp, &store, &held, "P");

        // Room: taken, and it counts for the next relay item.
        let fits = mail(&["y@far.test"], 150);
        let next = mail(&["z@far.test"], 151);
        assert!((fits.len() + next.len()) as u64 > 300 && fits.len() as u64 <= 300);
        let adm = Admission::new(&sp, &store, "Q");
        assert!(adm.admit(&entry(&fits)) && adm.admit(&entry(&next)));
        assert!(adm.check_parsed(&entry(&fits), oom()), "room: taken");
        assert!(!adm.check(&entry(&next), &next), "it counted as relay mail");
        adm.finish("answered", true);

        // No room: refused, even if it is local mail, with its own reason.
        let local = mail(&["carol@here.test"], 400);
        let adm = Admission::new(&sp, &store, "Q");
        assert!(adm.admit(&entry(&local)));
        assert!(!adm.check_parsed(&entry(&local), oom()), "no room: refused");
        assert!(
            adm.check(&entry(&local), &local),
            "read normally: local mail"
        );
        adm.finish("answered", true);
        let r = refused(&sp);
        assert_eq!(r.len(), 2, "{r:?}");
        let why = r[1]["reason"].as_str().unwrap();
        assert_eq!(r[1]["fp"], hex(&fingerprint(&local)));
        assert!(
            why.starts_with("not classified now (no memory), counted as relay mail: relay share ("),
            "{why}"
        );
        assert_eq!(
            read_relay_refused(&sp),
            vec![hex(&fingerprint(&next))],
            "only the relay item is remembered"
        );

        // Share off: taken, as before.
        sp.limits.relay_bytes = 0;
        let adm = Admission::new(&sp, &store, "Q");
        assert!(adm.check_parsed(&entry(&local), oom()));
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Codex P2 on #509: an unreadable `SPOOL/out` fails the share check
    /// instead of counting as empty. (`Spool::peers` returns no peers for
    /// it, which is what the old loop relied on.)
    #[test]
    fn unreadable_onward_queue_refuses_relay_items() {
        use std::os::unix::fs::PermissionsExt;
        let (sp, store) = local_spool("relayu", only(|l| l.relay_bytes = 1 << 20));
        let out_root = sp.root.join("out");
        fs::create_dir_all(sp.out("next")).unwrap();
        // Search but no read: the peer directory is still reachable, the
        // listing of `SPOOL/out` is not.
        fs::set_permissions(&out_root, fs::Permissions::from_mode(0o100)).unwrap();
        let readable = fs::read_dir(&out_root).is_ok();
        if !readable {
            assert!(sp.peers().is_empty(), "the case Codex flagged");
            let next = mail(&["w@far.test"], 10);
            let adm = Admission::new(&sp, &store, "P");
            assert!(!adm.check(&entry(&next), &next));
            let local = mail(&["bob@here.test"], 10);
            assert!(
                adm.check(&entry(&local), &local),
                "local mail is not checked"
            );
            adm.record_refusals("answered");
            assert!(refused(&sp)[0]["reason"]
                .as_str()
                .unwrap()
                .starts_with("cannot read the inbound store"));
        }
        // As root permissions don't bind and there is nothing to test.
        fs::set_permissions(&out_root, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Station #520 AC 1: the relay share reads and parses each item once.
    /// A later check lists the store but reads only items it has not seen,
    /// so its cost doesn't grow with the number of items held. The class
    /// follows the local domains, and items that leave are forgotten.
    #[test]
    fn relay_share_reads_each_item_once() {
        let (mut sp, store) = local_spool("relay-once", only(|l| l.relay_bytes = 1 << 30));
        let mut relay = 0;
        let mut first = Vec::new();
        for i in 0..40 {
            let d = mail(&[&format!("x{i}@far.test")], 100 + i);
            relay += d.len() as u64;
            hold(&sp, &store, &d, "P");
            first.push(d);
        }
        for i in 0..10 {
            hold(
                &sp,
                &store,
                &mail(&[&format!("b{i}@here.test")], 100 + i),
                "P",
            );
        }
        let out = sp.out("next");
        fs::create_dir_all(&out).unwrap();
        let onward = mail_item("x@away.test", &["y@far.test".to_string()], &[b'x'; 300]);
        fs::write(out.join("1"), &onward).unwrap();
        let mine = mail_item("bob@here.test", &["y@far.test".to_string()], &[b'x'; 300]);
        fs::write(out.join("2"), &mine).unwrap();
        relay += onward.len() as u64;

        assert_eq!(held_relay_scan(&sp, &store, "").unwrap(), (relay, 52));
        assert_eq!(held_relay_scan(&sp, &store, "").unwrap(), (relay, 0));
        // One new item: one read.
        let more = mail(&["z@far.test"], 77);
        hold(&sp, &store, &more, "P");
        relay += more.len() as u64;
        assert_eq!(held_relay_scan(&sp, &store, "").unwrap(), (relay, 1));
        // Handed to Postfix and sent onward: out of the sum, no read.
        let fp0 = hex(&fingerprint(&first[0]));
        fs::write(sp.delivered().join(&fp0), "").unwrap();
        fs::remove_file(out.join("1")).unwrap();
        relay -= (first[0].len() + onward.len()) as u64;
        assert_eq!(held_relay_scan(&sp, &store, "").unwrap(), (relay, 0));
        // `skip` is not counted, and stays known.
        let fp1 = hex(&fingerprint(&first[1]));
        let (skipped, n) = held_relay_scan(&sp, &store, &fp1).unwrap();
        assert_eq!((skipped, n), (relay - first[1].len() as u64, 0));
        assert_eq!(held_relay_scan(&sp, &store, "").unwrap(), (relay, 0));
        // Other local domains: every item is judged again.
        let argv: Vec<String> = ["--local-domains", "here.test,far.test"]
            .map(String::from)
            .to_vec();
        sp.policy = DeliveryPolicy::from_args(&Args::parse(&argv).unwrap()).unwrap();
        assert_eq!(held_relay_scan(&sp, &store, "").unwrap(), (0, 51));
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Six's B1 on #118: relay mail queued onward in `SPOOL/out/PEER`
    /// counts too; mail written here (local sender) and temp files don't.
    #[test]
    fn relay_share_counts_relay_mail_queued_onward() {
        let onward = mail_item("x@away.test", &["y@far.test".to_string()], &[b'x'; 400]);
        let cap = onward.len() as u64 + 300;
        let (sp, store) = local_spool("relayo", only(|l| l.relay_bytes = cap));
        let out = sp.out("next");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("1"), &onward).unwrap();
        let mine = mail_item("bob@here.test", &["y@far.test".to_string()], &[b'x'; 4000]);
        fs::write(out.join("2"), &mine).unwrap();
        fs::write(out.join(".3.tmp"), &onward).unwrap();
        let next = mail(&["w@far.test"], 400);
        assert!(next.len() as u64 > 300 && next.len() as u64 <= cap);
        assert!(
            !Admission::new(&sp, &store, "P").check(&entry(&next), &next),
            "the onward item fills the share"
        );
        fs::remove_file(out.join("1")).unwrap();
        assert!(
            Admission::new(&sp, &store, "P").check(&entry(&next), &next),
            "local-sender and temp files don't count"
        );
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Station #664: the relay copies kept in `SPOOL/sent` after custody
    /// went onward count against the share, classified as relay retention
    /// classifies them; local mail sent onward and a copy with no relay
    /// hand-off do not, and a copy retention removes frees its space.
    #[test]
    fn relay_share_counts_relay_copies_kept_in_sent() {
        let msg = |id: &str| format!("Message-ID: {id}\r\n\r\n{}", "x".repeat(400)).into_bytes();
        let copy = mail_item(
            "a@away.test",
            &["y@far.test".to_string()],
            &msg("<r@away.test>"),
        );
        let cap = copy.len() as u64 + 300;
        let (sp, store) = local_spool("relays", only(|l| l.relay_bytes = cap));
        fs::create_dir_all(sp.state()).unwrap();
        fs::write(
            sp.state().join("handed-to-postfix.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({"fp": "00", "sender": "a@away.test", "rcpts": ["y@far.test"],
                    "evidence": "handed_to_postfix", "message_id": "<r@away.test>",
                    "handed_at": 999_999_990.5, "ts": 999_999_990.6})
            ),
        )
        .unwrap();
        let sent = sp.sent("next");
        fs::create_dir_all(&sent).unwrap();
        fs::write(sent.join("1000000000000-a"), &copy).unwrap();
        // Local mail sent onward, and a copy no relay hand-off matches.
        let big = msg("<l@here.test>").repeat(10);
        fs::write(
            sent.join("1000000000000-b"),
            mail_item("bob@here.test", &["y@far.test".to_string()], &big),
        )
        .unwrap();
        fs::write(
            sent.join("1000000000000-c"),
            mail_item(
                "a@away.test",
                &["y@far.test".to_string()],
                &msg("<other@away.test>").repeat(10),
            ),
        )
        .unwrap();
        fs::write(sent.join(".1000000000000-d.tmp"), &big).unwrap();
        let next = mail(&["w@far.test"], 400);
        assert!(next.len() as u64 > 300 && next.len() as u64 <= cap);
        assert!(
            !Admission::new(&sp, &store, "P").check(&entry(&next), &next),
            "the relay copy in sent/ fills the share"
        );
        // Relay retention deletes the copy.
        fs::remove_file(sent.join("1000000000000-a")).unwrap();
        assert!(
            Admission::new(&sp, &store, "P").check(&entry(&next), &next),
            "local mail, a copy with no hand-off and temp files don't count"
        );
        let _ = fs::remove_dir_all(&sp.root);
    }

    #[test]
    fn under_every_limit_the_item_is_wanted_and_its_offer_recorded() {
        let (sp, store) = spool("under", InboundLimits::DEFAULT);
        hold(&sp, &store, &data(100, 1), "P");
        let d = data(200, 2);
        let adm = Admission::new(&sp, &store, "P");
        assert!(adm.admit(&entry(&d)));
        assert!(
            sp.offers(&hex(&fingerprint(&d))).is_empty(),
            "not before finish"
        );
        adm.finish("answered", true);
        assert_eq!(sp.offers(&hex(&fingerprint(&d))), vec![("P".into(), 200)]);
        assert!(refused(&sp).is_empty());
        let _ = fs::remove_dir_all(&sp.root);
    }

    #[test]
    fn per_peer_limits_refuse_that_peer_only() {
        let (sp, store) = spool("peer", only(|l| l.peer_items = 2));
        hold(&sp, &store, &data(10, 1), "P");
        hold(&sp, &store, &data(10, 2), "P");
        let d = data(10, 3);
        let p = Admission::new(&sp, &store, "P");
        assert!(!p.admit(&entry(&d)), "P holds 2 of 2");
        p.record_refusals("answered");
        let r = refused(&sp);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["peer"], "P");
        assert_eq!(r[0]["status"], 2);
        assert!(r[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("peer item limit"));
        assert!(
            sp.offers(&hex(&fingerprint(&d))).is_empty(),
            "nothing written"
        );
        assert!(
            Admission::new(&sp, &store, "Q").admit(&entry(&d)),
            "Q holds none"
        );
        let _ = fs::remove_dir_all(&sp.root);

        let (sp, store) = spool("peerb", only(|l| l.peer_bytes = 25));
        hold(&sp, &store, &data(20, 1), "P");
        assert!(!Admission::new(&sp, &store, "P").admit(&entry(&data(6, 2))));
        assert!(Admission::new(&sp, &store, "P").admit(&entry(&data(5, 2))));
        let _ = fs::remove_dir_all(&sp.root);
    }

    #[test]
    fn total_limits_count_every_peer() {
        let (sp, store) = spool("total", only(|l| l.total_bytes = 100));
        hold(&sp, &store, &data(60, 1), "P");
        hold(&sp, &store, &data(30, 2), "Q");
        let adm = Admission::new(&sp, &store, "R");
        assert!(!adm.admit(&entry(&data(11, 3))));
        assert!(adm.admit(&entry(&data(10, 4))));
        adm.record_refusals("pulled");
        let r = refused(&sp);
        assert!(r[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("total byte limit"));
        assert_eq!(r[0]["direction"], "pulled");
        let _ = fs::remove_dir_all(&sp.root);

        let (sp, store) = spool("totali", only(|l| l.total_items = 2));
        hold(&sp, &store, &data(1, 1), "P");
        hold(&sp, &store, &data(1, 2), "Q");
        assert!(!Admission::new(&sp, &store, "R").admit(&entry(&data(1, 3))));
        let _ = fs::remove_dir_all(&sp.root);
    }

    #[test]
    fn an_offer_of_u64_max_bytes_is_refused_without_overflow() {
        // Station #573: the held bytes plus a huge offered size must not wrap
        // (or panic in a debug build); the sum is over the limit.
        let huge = |seed: u8| OfferEntry {
            size: u64::MAX,
            ..entry(&data(8, seed))
        };
        for (name, lim) in [
            ("ovf-total", only(|l| l.total_bytes = 100)),
            ("ovf-peer", only(|l| l.peer_bytes = 100)),
        ] {
            let (sp, store) = spool(name, lim);
            hold(&sp, &store, &data(60, 1), "P");
            let adm = Admission::new(&sp, &store, "P");
            assert!(!adm.admit(&huge(2)), "{name}: u64::MAX bytes on top of 60");
            assert!(
                adm.admit(&entry(&data(40, 3))),
                "{name}: the limit still works"
            );
            adm.record_refusals("answered");
            let r = refused(&sp);
            assert_eq!(r.len(), 1, "{name}");
            assert_eq!(r[0]["status"], 2);
            assert!(r[0]["reason"].as_str().unwrap().contains("byte limit"));
            let _ = fs::remove_dir_all(&sp.root);
        }
        // With the byte limits off, huge offers are counted, not summed past
        // u64::MAX: a third one takes the held sum over the top.
        let (sp, store) = spool("ovf-items", only(|l| l.total_items = 10));
        let adm = Admission::new(&sp, &store, "P");
        for seed in 1..=3 {
            assert!(adm.admit(&huge(seed)), "item limit only");
        }
        assert!(adm.admit(&entry(&data(1, 9))), "still under 10 items");
        let _ = fs::remove_dir_all(&sp.root);
    }

    #[test]
    fn items_in_one_offer_add_up() {
        let (sp, store) = spool("addup", only(|l| l.total_items = 2));
        let adm = Admission::new(&sp, &store, "P");
        assert!(adm.admit(&entry(&data(5, 1))));
        assert!(adm.admit(&entry(&data(5, 2))));
        assert!(!adm.admit(&entry(&data(5, 3))));
        let _ = fs::remove_dir_all(&sp.root);
    }

    #[test]
    fn free_disk_floor_refuses_and_a_low_floor_admits() {
        let (sp, store) = spool("floor", only(|l| l.min_free_bytes = u64::MAX / 2));
        let adm = Admission::new(&sp, &store, "P");
        assert!(!adm.admit(&entry(&data(10, 1))));
        adm.record_refusals("answered");
        assert!(refused(&sp)[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("free disk floor"));
        let _ = fs::remove_dir_all(&sp.root);
        let (sp, store) = spool("floorok", only(|l| l.min_free_bytes = 1));
        assert!(Admission::new(&sp, &store, "P").admit(&entry(&data(10, 1))));
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Station #124 AC 2: a partial item counts at its offered size, so a
    /// resume cannot push the store past a limit, and resuming it adds
    /// nothing.
    #[test]
    fn partial_item_counts_at_its_offered_size() {
        let (sp, store) = spool("partial", only(|l| l.total_bytes = 1500));
        let big = data(1000, 1);
        let first = Admission::new(&sp, &store, "P");
        assert!(first.admit(&entry(&big)));
        first.finish("answered", true);
        store.write(&fingerprint(&big), 0, &big[..10]).unwrap(); // the link broke
        let adm = Admission::new(&sp, &store, "Q");
        assert!(!adm.admit(&entry(&data(600, 2))), "1000 + 600 > 1500");
        assert!(adm.admit(&entry(&data(500, 3))), "1000 + 500 = 1500");
        // The resume of the partial adds nothing, even with the store full.
        assert!(Admission::new(&sp, &store, "P").admit(&entry(&big)));
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Station #658 review: an OMail object whose message is held in the
    /// object store has its `delivered/` marker but is not handed over, so
    /// it counts against the limits, for its peer, until its held file goes.
    #[test]
    fn a_held_omail_object_counts_until_its_held_file_goes() {
        let (mut sp, store) = spool("heldobject", only(|l| l.total_items = 100));
        let keys = OmailLabKeys::open(&sp.root.join("keys"), "kslw", LabMode::Lab).unwrap();
        sp.objects = Some(
            ObjectStore::open(&sp.root.join("objects"), "kslw.oceangrid.fyi", keys, None).unwrap(),
        );
        let (object, dup) = (data(10, 1), data(20, 2));
        let adm = Admission::new(&sp, &store, "P");
        for d in [&object, &dup] {
            assert!(adm.admit(&entry(d)));
        }
        adm.finish("answered", true);
        for d in [&object, &dup] {
            let fp = fingerprint(d);
            store.write(&fp, 0, d).unwrap();
            store.finish(&fp, d.len() as u64).unwrap();
            fs::write(sp.delivered().join(hex(&fp)), "").unwrap();
        }
        // `object` was held; `dup` was a duplicate, so nothing of it is.
        let (o, d) = (hex(&fingerprint(&object)), hex(&fingerprint(&dup)));
        let held_file = sp
            .root
            .join("objects")
            .join(format!("{}-{o}.msg", "cd".repeat(16)));
        fs::write(&held_file, "{}\n").unwrap();

        assert_eq!(
            sp.sweep_offer_metadata(&store),
            1,
            "only the duplicate's record"
        );
        let held = held_inbound(&sp, &store).unwrap();
        assert_eq!(held.keys().collect::<Vec<_>>(), [&o]);
        assert_eq!(held[&o].bytes, 10);
        assert!(held[&o].peers.contains("P"));
        assert!(!held.contains_key(&d));

        fs::remove_file(&held_file).unwrap();
        assert!(held_inbound(&sp, &store).unwrap().is_empty());
        assert_eq!(sp.sweep_offer_metadata(&store), 1);
    }

    /// Station #574: an offer record goes once its item is handed to
    /// Postfix or no longer in `SPOOL/in`; a resumable partial and a complete
    /// item not yet handed over keep theirs, so limits still count them.
    #[test]
    fn offer_records_of_items_no_longer_held_are_swept() {
        let (sp, store) = spool("offersweep", only(|l| l.total_items = 100));
        let (partial, held, handed, gone) = (data(1000, 1), data(10, 2), data(10, 3), data(10, 4));
        let adm = Admission::new(&sp, &store, "P");
        for d in [&partial, &held, &handed, &gone] {
            assert!(adm.admit(&entry(d)));
        }
        adm.finish("answered", true);
        let rec = |d: &[u8]| {
            sp.delivered()
                .join(format!("{}.offered", hex(&fingerprint(d))))
        };
        for d in [&partial, &held, &handed, &gone] {
            assert!(rec(d).exists(), "finish wrote one record per admitted item");
        }
        store
            .write(&fingerprint(&partial), 0, &partial[..10])
            .unwrap(); // the link broke
        for d in [&held, &handed] {
            store.write(&fingerprint(d), 0, d).unwrap();
            store.finish(&fingerprint(d), d.len() as u64).unwrap();
        }
        fs::write(sp.delivered().join(hex(&fingerprint(&handed))), "").unwrap();
        // `gone` never got a byte: nothing of it is in SPOOL/in.
        // Neither a name that is not a fingerprint nor another record kind goes.
        let other = [
            sp.delivered().join("notes.offered"),
            sp.delivered()
                .join(format!("{}.from", hex(&fingerprint(&gone)))),
        ];
        for f in &other {
            fs::write(f, "P\n").unwrap();
        }

        assert_eq!(sp.sweep_offer_metadata(&store), 2);
        assert!(
            rec(&partial).exists(),
            "a resumable partial keeps its record"
        );
        assert!(
            rec(&held).exists(),
            "an item not yet handed over keeps its record"
        );
        assert!(!rec(&handed).exists(), "handed to Postfix");
        assert!(!rec(&gone).exists(), "no longer in SPOOL/in");
        for f in &other {
            assert!(f.exists(), "{}", f.display());
        }
        // The partial still counts at its offered size, for its peer.
        let held_items = held_inbound(&sp, &store).unwrap();
        let p = &held_items[&hex(&fingerprint(&partial))];
        assert_eq!(p.bytes, 1000);
        assert!(p.peers.contains("P"));
        assert_eq!(
            sp.sweep_offer_metadata(&store),
            0,
            "a second pass removes nothing"
        );

        // While SPOOL/in cannot be read, nothing more goes, even for an item
        // whose record would go once it can be (#582 review). Here `in` is
        // a plain file for a moment, so every lookup under it fails, and not
        // with "not found".
        let aside = sp.root.join("in-aside");
        fs::rename(store.dir(), &aside).unwrap();
        fs::write(store.dir(), "").unwrap();
        fs::write(rec(&gone), "P 10\n").unwrap();
        assert_eq!(sp.sweep_offer_metadata(&store), 0);
        assert!(rec(&partial).exists() && rec(&gone).exists());
        fs::remove_file(store.dir()).unwrap();
        fs::rename(&aside, store.dir()).unwrap();
        assert_eq!(
            sp.sweep_offer_metadata(&store),
            1,
            "once readable, the orphan goes"
        );
        assert!(rec(&partial).exists());

        // Once the partial is gone too, its record goes.
        fs::remove_file(
            store
                .dir()
                .join(format!("{}.part", hex(&fingerprint(&partial)))),
        )
        .unwrap();
        assert_eq!(sp.sweep_offer_metadata(&store), 1);
        assert!(!rec(&partial).exists());
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Station #574: every delivery pass sweeps, the start-up one included.
    #[tokio::test]
    async fn a_delivery_pass_sweeps_offer_records() {
        let (sp, store) = spool("offerpass", only(|l| l.total_items = 100));
        let gone = data(10, 5);
        let adm = Admission::new(&sp, &store, "P");
        assert!(adm.admit(&entry(&gone)));
        adm.finish("answered", true);
        let rec = sp
            .delivered()
            .join(format!("{}.offered", hex(&fingerprint(&gone))));
        assert!(rec.exists());
        sp.deliver_pending(&store).await;
        assert!(!rec.exists());
        let _ = fs::remove_dir_all(&sp.root);
    }

    #[test]
    fn items_handed_to_postfix_no_longer_count() {
        let (sp, store) = spool("handed", only(|l| l.total_items = 1));
        let d = data(10, 1);
        hold(&sp, &store, &d, "P");
        assert!(!Admission::new(&sp, &store, "P").admit(&entry(&data(10, 2))));
        fs::write(sp.delivered().join(hex(&fingerprint(&d))), "").unwrap();
        assert!(Admission::new(&sp, &store, "P").admit(&entry(&data(10, 2))));
        assert!(
            store.is_complete(&fingerprint(&d)),
            "held items are never deleted"
        );
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Station #124 AC 1 and 3: both the responder (answered) and the
    /// caller (0.2 pull) path refuse an over-limit item with CUSTODY 2,
    /// want none of it, write nothing for it, and the refusal reaches
    /// `state/custody-given.jsonl` like any other CUSTODY 2 record.
    #[tokio::test]
    async fn both_paths_refuse_over_limit_items_with_custody_2() {
        // A calls B. Each holds one item from the other already, limit 1.
        let lim = only(|l| l.peer_items = 1);
        let (a, store_a) = spool("a", lim);
        let (b, store_b) = spool("b", lim);
        hold(&a, &store_a, &data(10, 1), "B");
        hold(&b, &store_b, &data(10, 2), "A");
        for (sp, peer) in [(&a, "B"), (&b, "A")] {
            fs::create_dir_all(sp.out(peer)).unwrap();
        }
        let up = mail_item("a@a.test", &["b@b.test".into()], b"Subject: up\n\nhi\n");
        let down = mail_item("b@b.test", &["a@a.test".into()], b"Subject: down\n\nhi\n");
        fs::write(a.out("B").join("m1"), &up).unwrap();
        fs::write(b.out("A").join("m2"), &down).unwrap();
        let ccfg = CallerConfig::new("A", 1, false);
        let rcfg = ResponderConfig::new("B", 1, false);
        let (names, items) = read_queue(&a.out("B"), ccfg.band).unwrap();
        let outbox = Outbox {
            dir: b.out("A"),
            sent: b.sent("A"),
            received: None,
            relay: None,
        };
        let (adm_a, adm_b) = (
            Admission::new(&a, &store_a, "B"),
            Admission::new(&b, &store_b, "A"),
        );
        let (fa, fb) = (
            |e: &OfferEntry| adm_a.admit(e),
            |e: &OfferEntry| adm_b.admit(e),
        );
        let (x, y) = tokio::io::duplex(1 << 16);
        let (xr, xw) = tokio::io::split(x);
        let (yr, yw) = tokio::io::split(y);
        let (crep, rrep) = tokio::join!(
            session::call_exchange(
                &ccfg,
                &items,
                Some(Inbox::admitting(&store_a, &fa)),
                LinkSignals::default(),
                xr,
                xw
            ),
            Outbox::respond(
                Some(&outbox),
                &rcfg,
                Inbox::admitting(&store_b, &fb),
                LinkSignals::default(),
                yr,
                yw
            )
        );
        let crep = crep.expect("items accepted");
        adm_a.finish("pulled", admission_commits(crep.version, &crep.peer_auth));
        adm_b.finish("answered", admission_commits(rrep.version, &rrep.peer_auth));
        record_call(&a, "B", &names, &items, &crep);
        record_answer(&b, &rrep);

        // Responder path: A's item is refused at B and nothing is written.
        assert_eq!(crep.custody, vec![Some(CustodyStatus::Refused)]);
        assert_eq!(rrep.wanted, 0);
        assert_eq!(crep.item_bytes_sent, 0);
        // Caller path: B's item is refused at A and nothing is written.
        assert_eq!(crep.wanted_from_peer, 0);
        assert_eq!(rrep.outbound_custody, vec![Some(CustodyStatus::Refused)]);
        assert_eq!(rrep.item_bytes_sent, 0);
        for (sp, store, d, peer, dir) in [
            (&a, &store_a, &down, "B", "pulled"),
            (&b, &store_b, &up, "A", "answered"),
        ] {
            let fp = fingerprint(d);
            assert_eq!(store.have(&fp), 0);
            assert!(!store.is_complete(&fp));
            assert!(sp.offers(&hex(&fp)).is_empty());
            let given: Vec<serde_json::Value> = fs::read_to_string(sp.given_log())
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert_eq!(given.len(), 1);
            assert_eq!(given[0]["fp"], hex(&fp));
            assert_eq!(given[0]["status"], 2);
            assert_eq!(given[0]["direction"], dir);
            let r = refused(sp);
            assert_eq!(r.len(), 1);
            assert_eq!(r[0]["peer"], peer);
            assert_eq!(r[0]["fp"], hex(&fp));
            assert_eq!(r[0]["direction"], dir);
        }
        // Nothing already held was touched.
        assert!(store_a.is_complete(&fingerprint(&data(10, 1))));
        assert!(store_b.is_complete(&fingerprint(&data(10, 2))));
        // The refused item stays queued at A for a later call.
        assert!(a.out("B").join("m1").exists());
        for sp in [&a, &b] {
            let _ = fs::remove_dir_all(&sp.root);
        }
    }

    /// Station #377: at 0.3 the admission records (`delivered/<fp>.offered`
    /// and `state/inbound-refused.jsonl`) wait for authentication. A replayed
    /// first flight is admitted and answered, but leaves neither behind; the
    /// same OFFER in a real session that authenticates writes both.
    #[tokio::test]
    async fn admission_records_wait_for_0_3_authentication() {
        use oceanmail_station::ocp::keydir::LabKeys;
        use oceanmail_station::ocp::session::PeerAuthStatus;
        // B admits one item from A and refuses the second (limit 1).
        let lim = only(|l| l.peer_items = 1);
        let (a, _store_a) = spool("auth-a", lim);
        let (b, store_b) = spool("auth-b", lim);
        let kd = b.root.join("keys");
        let now = oceanmail_station::ocp::unix_now();
        LabKeys::open(&kd, "A", LabMode::Lab, now).unwrap();
        let kb = LabKeys::open(&kd, "B", LabMode::Lab, now).unwrap();
        let ka = LabKeys::open(&kd, "A", LabMode::Lab, now).unwrap();
        let mut ccfg = CallerConfig::new("A", 1, false);
        ccfg.link_keys = Some(ka);
        ccfg.peer = Some("B".into());
        let mut rcfg = ResponderConfig::new("B", 1, false);
        rcfg.link_keys = Some(kb);
        rcfg.peer = Some("A".into());
        fs::create_dir_all(a.out("B")).unwrap();
        let one = mail_item("a@a.test", &["b@b.test".into()], b"Subject: 1\n\nhi\n");
        let two = mail_item("a@a.test", &["b@b.test".into()], b"Subject: 2\n\nho\n");
        fs::write(a.out("B").join("m1"), &one).unwrap();
        fs::write(a.out("B").join("m2"), &two).unwrap();
        let (_, items) = read_queue(&a.out("B"), ccfg.band).unwrap();
        let fps: Vec<String> = items.iter().map(|it| hex(&it.entry().fp)).collect();

        // A's first flight (HELLO and OFFER), recorded off the link.
        let mut flight = Vec::new();
        let _ = session::call_exchange(
            &ccfg,
            &items,
            None,
            LinkSignals::default(),
            &b""[..],
            &mut flight,
        )
        .await;
        assert!(!flight.is_empty());

        // Replayed to B: admitted and answered, never authenticated.
        let adm = Admission::new(&b, &store_b, "A");
        let f = |e: &OfferEntry| adm.admit(e);
        let mut sink = Vec::new();
        let rep = Outbox::respond(
            None,
            &rcfg,
            Inbox::admitting(&store_b, &f),
            LinkSignals::default(),
            &flight[..],
            &mut sink,
        )
        .await;
        assert_eq!(rep.version, Some((0, 3)));
        assert_eq!(rep.peer_auth, PeerAuthStatus::Unauthenticated);
        assert_eq!(rep.wanted, 1, "admit ran: one wanted, one refused");
        assert!(!admission_commits(rep.version, &rep.peer_auth));
        // Station #395: something was dropped, so finish logs it.
        assert_eq!(
            adm.dropped_note().as_deref(),
            Some("A: OFFER not authenticated; 1 offers and 1 refusals not recorded")
        );
        adm.finish("answered", admission_commits(rep.version, &rep.peer_auth));
        record_answer(&b, &rep);
        for fp in &fps {
            assert!(b.offers(fp).is_empty(), "no .offered for a replay");
        }
        assert!(refused(&b).is_empty(), "no refusal record for a replay");

        // The real session authenticates, so both records are written.
        let adm = Admission::new(&b, &store_b, "A");
        let f = |e: &OfferEntry| adm.admit(e);
        let (x, y) = tokio::io::duplex(1 << 16);
        let (xr, xw) = tokio::io::split(x);
        let (yr, yw) = tokio::io::split(y);
        let (crep, rrep) = tokio::join!(
            session::call_exchange(&ccfg, &items, None, LinkSignals::default(), xr, xw),
            Outbox::respond(
                None,
                &rcfg,
                Inbox::admitting(&store_b, &f),
                LinkSignals::default(),
                yr,
                yw
            )
        );
        let crep = crep.expect("items accepted");
        assert!(matches!(
            rrep.peer_auth,
            PeerAuthStatus::Authenticated { .. }
        ));
        assert!(admission_commits(rrep.version, &rrep.peer_auth));
        adm.finish("answered", admission_commits(rrep.version, &rrep.peer_auth));
        let stored = crep
            .custody
            .iter()
            .position(|c| *c == Some(CustodyStatus::Stored))
            .expect("one item stored");
        let refused_at = 1 - stored;
        assert_eq!(
            b.offers(&fps[stored]),
            vec![("A".to_string(), items[stored].data.len() as u64)]
        );
        assert!(b.offers(&fps[refused_at]).is_empty());
        let r = refused(&b);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["fp"], fps[refused_at]);
        let _ = fs::remove_dir_all(&a.root);
        let _ = fs::remove_dir_all(&b.root);
    }

    /// Station #395 (#390 review N3): a 0.3 session that ends before its
    /// OFFER admitted nothing, so there is no drop line; nothing is written.
    #[tokio::test]
    async fn a_0_3_session_ended_before_its_offer_logs_no_drop_line() {
        use oceanmail_station::ocp::keydir::LabKeys;
        use oceanmail_station::ocp::session::PeerAuthStatus;
        let (a, _store_a) = spool("noffer-a", InboundLimits::OFF);
        let (b, store_b) = spool("noffer-b", InboundLimits::OFF);
        let kd = b.root.join("keys");
        let now = oceanmail_station::ocp::unix_now();
        LabKeys::open(&kd, "A", LabMode::Lab, now).unwrap();
        let kb = LabKeys::open(&kd, "B", LabMode::Lab, now).unwrap();
        let ka = LabKeys::open(&kd, "A", LabMode::Lab, now).unwrap();
        let mut ccfg = CallerConfig::new("A", 1, false);
        ccfg.link_keys = Some(ka);
        ccfg.peer = Some("B".into());
        let mut rcfg = ResponderConfig::new("B", 1, false);
        rcfg.link_keys = Some(kb);
        rcfg.peer = Some("A".into());
        fs::create_dir_all(a.out("B")).unwrap();
        let one = mail_item("a@a.test", &["b@b.test".into()], b"Subject: 1\n\nhi\n");
        fs::write(a.out("B").join("m1"), &one).unwrap();
        let (_, items) = read_queue(&a.out("B"), ccfg.band).unwrap();
        let fp = hex(&items[0].entry().fp);
        let mut flight = Vec::new();
        let _ = session::call_exchange(
            &ccfg,
            &items,
            None,
            LinkSignals::default(),
            &b""[..],
            &mut flight,
        )
        .await;
        // Only the caller's HELLO reaches B: the link drops before the OFFER.
        let (t, hello) = wire::read_frame(&mut &flight[..])
            .await
            .unwrap()
            .expect("a HELLO frame");
        let hello_len = wire::frame(t, &hello).len();
        let adm = Admission::new(&b, &store_b, "A");
        let f = |e: &OfferEntry| adm.admit(e);
        let mut sink = Vec::new();
        let rep = Outbox::respond(
            None,
            &rcfg,
            Inbox::admitting(&store_b, &f),
            LinkSignals::default(),
            &flight[..hello_len],
            &mut sink,
        )
        .await;
        assert_eq!(rep.version, Some((0, 3)));
        assert_eq!(rep.peer_auth, PeerAuthStatus::Unauthenticated);
        assert!(!admission_commits(rep.version, &rep.peer_auth));
        assert_eq!(adm.dropped_note(), None);
        adm.finish("answered", false);
        assert!(b.offers(&fp).is_empty());
        assert!(refused(&b).is_empty());
        let _ = fs::remove_dir_all(&a.root);
        let _ = fs::remove_dir_all(&b.root);
    }
}

#[cfg(test)]
mod auth_note_tests {
    use super::*;
    use session::PeerAuth::{Off, Prefer, Require};

    fn err(code: u8, reason: &str, sent: bool) -> SessionEnd {
        let reason = reason.to_string();
        if sent {
            SessionEnd::SentError { code, reason }
        } else {
            SessionEnd::PeerError { code, reason }
        }
    }

    #[test]
    fn silent_at_0_3_without_keys_and_under_off() {
        let end = SessionEnd::Complete;
        assert_eq!(
            auth_note(true, Prefer, Side::Caller, Some((0, 3)), &end),
            None
        );
        assert_eq!(
            auth_note(false, Prefer, Side::Caller, Some((0, 2)), &end),
            None
        );
        assert_eq!(
            auth_note(true, Off, Side::Responder, Some((0, 2)), &end),
            None
        );
    }

    /// #408 review N3: a responder lists 0.3 without the caller's key, so
    /// "we hold no valid key for it" is only the caller's reason.
    #[test]
    fn fallback_reason_depends_on_the_side() {
        let end = SessionEnd::Complete;
        let c = auth_note(true, Prefer, Side::Caller, Some((0, 2)), &end).unwrap();
        assert!(c.contains("or we hold no valid key for it"), "{c}");
        let r = auth_note(true, Prefer, Side::Responder, Some((0, 2)), &end).unwrap();
        assert!(r.contains("(it did not offer 0.3)"), "{r}");
        assert!(!r.contains("valid key"), "{r}");
        assert!(r.ends_with("ran 0.2 unauthenticated"), "{r}");
    }

    /// #408 review N3: ERROR 1 is a peer_auth refusal only when its reason
    /// says so; a plain no-common-version (a 0.1-only peer) says that.
    #[test]
    fn error_1_is_labelled_by_its_reason() {
        for (end, version) in [
            (err(1, session::KEY_PINNED_WIRE_REASON, false), Some((0, 2))),
            (
                err(1, "peer_auth require: peer does not authenticate", true),
                Some((0, 2)),
            ),
            (
                err(
                    1,
                    &format!(
                        "{}; link key held for N1 (N1.pub)",
                        session::KEY_PINNED_WIRE_REASON
                    ),
                    true,
                ),
                Some((0, 2)),
            ),
        ] {
            let n = auth_note(true, Require, Side::Responder, version, &end).unwrap();
            assert!(n.contains("refused with ERROR 1; nothing moved"), "{n}");
        }
        for sent in [true, false] {
            let n = auth_note(
                true,
                Prefer,
                Side::Caller,
                None,
                &err(1, "no common version", sent),
            )
            .unwrap();
            assert!(
                n.contains("no common OCP version with this peer (ERROR 1); nothing moved"),
                "{n}"
            );
            assert!(!n.contains("0.3 session"), "{n}");
        }
    }

    #[test]
    fn an_early_end_says_no_version_was_agreed() {
        let end = SessionEnd::LinkClosed { phase: "hello" };
        let n = auth_note(true, Prefer, Side::Caller, None, &end).unwrap();
        assert_eq!(
            n,
            "peer_auth: the session ended before a version was agreed"
        );
    }
}

#[cfg(test)]
mod stale_enqueue_tmp_tests {
    use super::*;

    fn test_spool() -> Spool {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Spool {
            root: std::env::temp_dir().join(format!(
                "oceanmail-ocp-staletmp-{}-{nanos}",
                std::process::id()
            )),
            sendmail: "/bin/false".into(),
            policy: DeliveryPolicy::accept_all(),
            limits: InboundLimits::OFF,
            held_logged: Default::default(),
            sendmail_timeout: Duration::from_secs(120),
            approval: None,
            departures_db: None,
            relay: RelayGate::default(),
            objects: None,
            stop: None,
        }
    }

    fn write_aged(path: &Path, age: Duration) {
        let f = fs::File::create(path).unwrap();
        f.set_modified(SystemTime::now() - age).unwrap();
    }

    /// Station #131: a stale temp file goes, a fresh one (an `enqueue` that
    /// may still be writing) and a queued item stay, per peer.
    #[test]
    fn sweep_removes_only_stale_enqueue_tmp() {
        let spool = test_spool();
        let hour = Duration::from_secs(3600);
        for p in ["alpha", "bravo"] {
            fs::create_dir_all(spool.out(p)).unwrap();
        }
        let a = spool.out("alpha");
        write_aged(&a.join(".0000000000001-aaaa.tmp"), hour * 2);
        write_aged(&a.join(".0000000000002-bbbb.tmp"), hour * 3);
        write_aged(&a.join(".0000000000003-cccc.tmp"), Duration::from_secs(5));
        write_aged(&a.join("0000000000004-dddd"), hour * 5);
        let b = spool.out("bravo");
        write_aged(&b.join(".0000000000005-eeee.tmp"), Duration::ZERO);

        let swept = sweep_stale_enqueue_tmp(&spool, hour);
        assert_eq!(swept, vec![("alpha".to_string(), 2)]);
        let mut left: Vec<String> = fs::read_dir(&a)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, vec![".0000000000003-cccc.tmp", "0000000000004-dddd"]);
        assert!(b.join(".0000000000005-eeee.tmp").exists());

        // A second start finds nothing more to do.
        assert!(sweep_stale_enqueue_tmp(&spool, hour).is_empty());
        fs::remove_dir_all(&spool.root).unwrap();
    }

    /// Station #795: `--stale-tmp-s` below the minimum is refused, so the
    /// sweep can't take a running `enqueue`'s temp file.
    #[test]
    fn stale_tmp_age_has_a_floor() {
        let age = |v: Option<&str>| {
            let argv: Vec<String> = match v {
                Some(v) => vec!["--stale-tmp-s".into(), v.into()],
                None => Vec::new(),
            };
            stale_tmp_age(&Args::parse(&argv).unwrap())
        };
        assert_eq!(age(None), Ok(Duration::from_secs(3600)));
        assert_eq!(age(Some("60")), Ok(Duration::from_secs(60)));
        for v in ["0", "59"] {
            let err = age(Some(v)).unwrap_err();
            assert!(err.contains(&format!("--stale-tmp-s {v}")), "{err}");
            assert!(err.contains("at least 60"), "{err}");
        }
        assert!(age(Some("-1")).unwrap_err().contains("bad value"));
    }
}

/// Station #132: the start-up line.
#[cfg(test)]
mod effective_config_tests {
    use super::*;

    fn config<'a>(spool: &'a Path, peers: &'a [String]) -> EffectiveConfig<'a> {
        EffectiveConfig {
            mycall: "testa",
            spool,
            tnc_port: 8300,
            peers,
            band: 2,
            poll: Duration::from_secs(30),
            pull_s: 3600,
            max_item_bytes: Some(65536),
            peer_auth: session::PeerAuth::Require,
            lab: false,
            connect_attempts: 3,
            state_db: Some(Path::new("/var/lib/oceanmail-station/station.db")),
            approval_db: None,
        }
    }

    #[test]
    fn line_names_every_setting() {
        let spool = Path::new("/var/spool/oceanmail ocp");
        let peers = ["peerb".to_string(), "peerc".to_string()];
        assert_eq!(
            effective_config_line(&config(spool, &peers)),
            format!(
                "effective config: version={} mycall=testa \
                 spool=\"/var/spool/oceanmail ocp\" tnc_port=8300 peers=peerb,peerc band=2 \
                 poll_s=30 pull_s=3600 max_item_bytes=65536 peer_auth=require lab_mode=off \
                 connect_attempts=3 state_db=\"/var/lib/oceanmail-station/station.db\" \
                 approval_db=off",
                env!("CARGO_PKG_VERSION")
            )
        );
    }

    #[test]
    fn no_peers_no_limit_and_lab_mode() {
        let spool = Path::new("/s");
        let mut c = config(spool, &[]);
        c.max_item_bytes = None;
        c.peer_auth = session::PeerAuth::Prefer;
        c.lab = true;
        let line = effective_config_line(&c);
        assert!(line.contains(" peers=none "), "{line}");
        assert!(line.contains(" max_item_bytes=off "), "{line}");
        assert!(line.contains(" peer_auth=prefer lab_mode=on "), "{line}");
    }

    /// Station #680: both databases on and off, and the attempt count.
    #[test]
    fn databases_and_connect_attempts() {
        let spool = Path::new("/s");
        let mut c = config(spool, &[]);
        c.state_db = None;
        c.connect_attempts = 1;
        let line = effective_config_line(&c);
        assert!(
            line.ends_with(" connect_attempts=1 state_db=off approval_db=off"),
            "{line}"
        );
        // Station #703: 0 still dials once, and the line says so.
        c.connect_attempts = 0;
        let line = effective_config_line(&c);
        assert!(line.contains(" connect_attempts=1 state_db="), "{line}");
        c.connect_attempts = 5;
        let line = effective_config_line(&c);
        assert!(line.contains(" connect_attempts=5 state_db="), "{line}");
        c.state_db = Some(Path::new("/var/lib/a b/station.db"));
        c.approval_db = Some(Path::new("/var/lib/a b/station.db"));
        let line = effective_config_line(&c);
        assert!(
            line.ends_with(
                " state_db=\"/var/lib/a b/station.db\" approval_db=\"/var/lib/a b/station.db\""
            ),
            "{line}"
        );
    }
}

/// Station #708: the retention timer shared by the station loop's paths.
#[cfg(test)]
mod retention_timer_tests {
    use super::*;

    #[test]
    fn due_once_per_interval_and_the_lab_value_only_in_lab_mode() {
        let mut t = RetentionTimer::new(Duration::from_millis(50));
        assert!(!t.due(), "the start-up sweep has just run");
        std::thread::sleep(Duration::from_millis(60));
        assert!(t.due());
        assert!(!t.due(), "counts again from the sweep");
        // Outside lab mode the 10 minutes stand, whatever the environment.
        assert_eq!(relay_retention_every(false), RELAY_RETENTION_EVERY);
        assert_eq!(RELAY_RETENTION_EVERY, Duration::from_secs(600));
    }
}

/// Station #117: relay retention wired to the store, with an injected clock.
#[cfg(test)]
mod relay_retention_store_tests {
    use super::*;
    use oceanmail_station::ocp::wire::fingerprint;

    const DAY: u64 = 86_400;
    /// "Now" for every test: far from zero, so ages are easy to read.
    const NOW: u64 = 1_800_000_000;

    fn spool(tag: &str, local: Option<&str>) -> Spool {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "oceanmail-ocp-retention-{}-{nanos}-{tag}",
            std::process::id()
        ));
        let policy = match local {
            Some(d) => {
                let argv: Vec<String> = ["--local-domains", d].map(String::from).to_vec();
                DeliveryPolicy::from_args(&Args::parse(&argv).unwrap()).unwrap()
            }
            None => DeliveryPolicy::accept_all(),
        };
        let spool = Spool {
            root,
            sendmail: "/bin/false".into(),
            policy,
            limits: InboundLimits::OFF,
            held_logged: Default::default(),
            sendmail_timeout: Duration::from_secs(120),
            approval: None,
            departures_db: None,
            relay: RelayGate::default(),
            objects: None,
            stop: None,
        };
        for d in [spool.state(), spool.out("testb"), spool.sent("testb")] {
            fs::create_dir_all(d).unwrap();
        }
        spool
    }

    fn item(sender: &str, rcpt: &str, msgid: Option<&str>) -> Vec<u8> {
        let mut msg = String::new();
        if let Some(id) = msgid {
            msg.push_str(&format!("Message-ID: {id}\r\n"));
        }
        msg.push_str("Subject: relay\r\n\r\nbody\r\n");
        mail_item(sender, &[rcpt.to_string()], msg.as_bytes())
    }

    /// Put `data` in `dir` as if `enqueue` queued it `age` seconds before NOW.
    fn put(dir: &Path, data: &[u8], age: u64) -> String {
        let name = format!(
            "{:013}-{}",
            (NOW - age) * 1000,
            &hex(&fingerprint(data))[..16]
        );
        fs::write(dir.join(&name), data).unwrap();
        name
    }

    /// The Station handed an item to Postfix at `at` (Unix seconds): it came
    /// in over OCP.
    fn handed_as(sp: &Spool, msgid: &str, sender: &str, rcpts: &[&str], at: u64) {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(sp.state().join("handed-to-postfix.jsonl"))
            .unwrap()
            .write_all(
                format!(
                    "{}\n",
                    serde_json::json!({"fp": "00", "sender": sender, "rcpts": rcpts,
                        "evidence": "handed_to_postfix", "message_id": msgid, "ts": at as f64 + 0.25})
                )
                .as_bytes(),
            )
            .unwrap();
    }

    /// A relay hand-off long before NOW, matching `item`'s defaults below.
    fn handed(sp: &Spool, msgid: &str) {
        let rcpt = match msgid {
            "<o1@away.test>" => "y@far.test",
            "<g1@away.test>" => "z@far.test",
            "<l1@away.test>" | "<w2@away.test>" => "bob@here.test",
            _ => "x@far.test",
        };
        let sender = if msgid == "<l2@here.test>" {
            "alice@here.test"
        } else {
            "a@away.test"
        };
        handed_as(sp, msgid, sender, &[rcpt], NOW - 40 * DAY);
    }

    fn records(sp: &Spool) -> Vec<serde_json::Value> {
        fs::read_to_string(sp.state().join("relay-retention.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    struct Wharf(Vec<Fingerprint>);
    impl WharfConfirmations for Wharf {
        fn take_confirmed(&mut self) -> Vec<Fingerprint> {
            std::mem::take(&mut self.0)
        }
    }

    fn sweep(sp: &Spool, wharf: &mut impl WharfConfirmations) -> Vec<LogEntry> {
        relay_retention_sweep(sp, &RetentionPolicy::default(), wharf, NOW).unwrap()
    }

    /// Criteria 1 and 3: a copy handed off onward (in sent/) is kept until
    /// the 3-day limit, then deleted and logged `deleted_unconfirmed`; the
    /// log stays. A queued item that never got custody is treated the same.
    #[test]
    fn relay_copies_are_deleted_after_three_days_unconfirmed() {
        let sp = spool("expiry", Some("here.test"));
        let old_sent = item("a@away.test", "x@far.test", Some("<s1@away.test>"));
        let young_sent = item("a@away.test", "x@far.test", Some("<s2@away.test>"));
        let old_out = item("a@away.test", "y@far.test", Some("<o1@away.test>"));
        for id in ["<s1@away.test>", "<s2@away.test>", "<o1@away.test>"] {
            handed(&sp, id);
        }
        let s1 = put(&sp.sent("testb"), &old_sent, 3 * DAY);
        let s2 = put(&sp.sent("testb"), &young_sent, 3 * DAY - 1);
        let o1 = put(&sp.out("testb"), &old_out, 4 * DAY);
        let qid = queue_id_file(&sp.out("testb"), &o1);
        fs::write(&qid, "ABC123\n").unwrap();

        let done = sweep(&sp, &mut NoWharfConfirmations);
        assert_eq!(done.len(), 2, "{done:?}");
        assert!(!sp.sent("testb").join(&s1).exists());
        assert!(
            sp.sent("testb").join(&s2).exists(),
            "younger than 3 days: kept"
        );
        assert!(!sp.out("testb").join(&o1).exists());
        assert!(!qid.exists(), "the queue id sidecar goes with it");
        let r = records(&sp);
        assert_eq!(r.len(), 2, "{r:?}");
        let by_name = |n: &str| r.iter().find(|x| x["name"] == n).unwrap().clone();
        let a = by_name(&s1);
        assert_eq!(a["event"], "deleted_unconfirmed");
        assert_eq!(a["place"], "sent");
        assert_eq!(a["handed_off"], true);
        assert_eq!(a["peer"], "testb");
        assert_eq!(a["fp"], hex(&fingerprint(&old_sent)));
        assert_eq!(a["message_id"], "<s1@away.test>");
        assert_eq!(a["enqueued_at_unix"], NOW - 3 * DAY);
        assert_eq!(a["at_unix"], NOW);
        let b = by_name(&o1);
        assert_eq!(b["event"], "deleted_unconfirmed");
        assert_eq!(b["place"], "out");
        assert_eq!(b["handed_off"], false);

        // Nothing more to do; the log is kept.
        assert!(sweep(&sp, &mut NoWharfConfirmations).is_empty());
        assert_eq!(records(&sp).len(), 2);

        // A peer removed from out/ still has its relay copies swept.
        let gone = item("a@away.test", "z@far.test", Some("<g1@away.test>"));
        handed(&sp, "<g1@away.test>");
        fs::create_dir_all(sp.sent("gone")).unwrap();
        let g = put(&sp.sent("gone"), &gone, 3 * DAY);
        assert_eq!(sweep(&sp, &mut NoWharfConfirmations).len(), 1);
        assert!(!sp.sent("gone").join(&g).exists());
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Criterion 6, a hard rule: local mail is never deleted, however old.
    /// That covers a local recipient, a local sender, an item with no
    /// Message-ID, one whose Message-ID this Station never handed to Postfix
    /// (written here with an outside sender), and an item that is not a
    /// mail item. With no local domains nothing is swept at all.
    #[test]
    fn local_mail_is_never_deleted() {
        let sp = spool("scope", Some("here.test"));
        let old = 30 * DAY;
        let cases = [
            item("a@away.test", "bob@here.test", Some("<l1@away.test>")),
            item("alice@here.test", "x@far.test", Some("<l2@here.test>")),
            item("a@away.test", "x@far.test", None),
            item("crew@gmail.test", "x@far.test", Some("<l4@gmail.test>")),
            b"not a mail item".to_vec(),
        ];
        handed(&sp, "<l1@away.test>");
        handed(&sp, "<l2@here.test>");
        let mut names = Vec::new();
        for (i, c) in cases.iter().enumerate() {
            let dir = if i % 2 == 0 {
                sp.sent("testb")
            } else {
                sp.out("testb")
            };
            names.push((dir.clone(), put(&dir, c, old)));
        }
        assert!(sweep(&sp, &mut NoWharfConfirmations).is_empty());
        for (dir, n) in &names {
            assert!(dir.join(n).exists(), "{n} must stay");
        }
        assert!(records(&sp).is_empty());

        // A relayed copy, but the Station knows no local domains: kept.
        let blind = spool("blind", None);
        let relayed = item("a@away.test", "x@far.test", Some("<r@away.test>"));
        handed(&blind, "<r@away.test>");
        let n = put(&blind.sent("testb"), &relayed, old);
        assert!(sweep(&blind, &mut NoWharfConfirmations).is_empty());
        assert!(blind.sent("testb").join(&n).exists());
        let _ = fs::remove_dir_all(&sp.root);
        let _ = fs::remove_dir_all(&blind.root);
    }

    /// Criterion 2: a Wharf confirmation deletes the copy at once, even
    /// mid-retry (1 day old), and is logged `confirmed_at_wharf`. A
    /// confirmation for local mail or an unknown item deletes nothing.
    #[test]
    fn wharf_confirmation_deletes_at_once_and_only_relay_copies() {
        let sp = spool("wharf", Some("here.test"));
        let relayed = item("a@away.test", "x@far.test", Some("<w1@away.test>"));
        let local = item("a@away.test", "bob@here.test", Some("<w2@away.test>"));
        handed(&sp, "<w1@away.test>");
        handed(&sp, "<w2@away.test>");
        let n1 = put(&sp.sent("testb"), &relayed, DAY);
        let n2 = put(&sp.sent("testb"), &local, DAY);
        let mut wharf = Wharf(vec![fingerprint(&relayed), fingerprint(&local), [9; 16]]);
        let done = sweep(&sp, &mut wharf);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].event, RetentionEvent::ConfirmedAtWharf);
        assert!(!sp.sent("testb").join(&n1).exists());
        assert!(
            sp.sent("testb").join(&n2).exists(),
            "local mail is never confirmed away"
        );
        let r = records(&sp);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["event"], "confirmed_at_wharf");
        assert_eq!(r[0]["name"], n1);
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Codex P1 on #624: a Message-ID alone does not make an item relay
    /// mail. Kept, however old: the same Message-ID resubmitted to another
    /// recipient or from another sender, one whose hand-off had a local
    /// recipient, and one queued before the hand-off. The real relay copy,
    /// with recipients in a different case and split from a larger
    /// hand-off, goes.
    #[test]
    fn relay_copy_needs_its_own_hand_off_not_just_a_message_id() {
        let sp = spool("provenance", Some("here.test"));
        let old = 10 * DAY;
        let id = "<p@away.test>";
        handed_as(
            &sp,
            id,
            "a@away.test",
            &["x@far.test", "y@other.test"],
            NOW - 20 * DAY,
        );
        // One recipient inside the hand-off and one outside it (Helios'
        // nit 1): every recipient must be in the hand-off.
        let mixed = mail_item(
            "a@away.test",
            &["x@far.test".to_string(), "z@nowhere.test".to_string()],
            format!("Message-ID: {id}\r\nSubject: relay\r\n\r\nbody\r\n").as_bytes(),
        );
        let kept = [
            item("a@away.test", "someone@else.test", Some(id)),
            item("crew@gmail.test", "x@far.test", Some(id)),
            mixed,
        ];
        let mut names = Vec::new();
        for k in &kept {
            names.push(put(&sp.out("testb"), k, old));
        }
        // A hand-off with a local recipient was delivered here, not relayed.
        handed_as(
            &sp,
            "<loc@away.test>",
            "a@away.test",
            &["bob@here.test", "x@far.test"],
            NOW - 20 * DAY,
        );
        names.push(put(
            &sp.out("testb"),
            &item("a@away.test", "x@far.test", Some("<loc@away.test>")),
            old,
        ));
        // Queued before the hand-off it would match.
        handed_as(
            &sp,
            "<late@away.test>",
            "a@away.test",
            &["x@far.test"],
            NOW - old + 5,
        );
        names.push(put(
            &sp.out("testb"),
            &item("a@away.test", "x@far.test", Some("<late@away.test>")),
            old,
        ));
        let copy = item("A@Away.test", "X@FAR.test", Some(id));
        let c = put(&sp.sent("testb"), &copy, old);
        // A record written on a later pass (its `ts` after the copy was
        // queued) still matches by the hand-off's own time, `handed_at`.
        fs::OpenOptions::new()
            .append(true)
            .open(sp.state().join("handed-to-postfix.jsonl"))
            .unwrap()
            .write_all(
                format!(
                    "{}\n",
                    serde_json::json!({"fp": "01", "sender": "a@away.test",
                        "rcpts": ["x@far.test"], "evidence": "handed_to_postfix",
                        "message_id": "<retry@away.test>",
                        "handed_at": (NOW - old - 2) as f64 + 0.5,
                        "ts": (NOW - old + 3600) as f64})
                )
                .as_bytes(),
            )
            .unwrap();
        let r = put(
            &sp.sent("testb"),
            &item("a@away.test", "x@far.test", Some("<retry@away.test>")),
            old,
        );

        let done = sweep(&sp, &mut NoWharfConfirmations);
        assert_eq!(done.len(), 2, "{done:?}");
        assert!(!sp.sent("testb").join(&c).exists());
        assert!(!sp.sent("testb").join(&r).exists());
        for n in &names {
            assert!(sp.out("testb").join(n).exists(), "{n} must stay");
        }
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Station #634: an item that matches a hand-off by Message-ID, sender
    /// and recipients but was queued before the hand-off's time is kept, and
    /// noted (logged) once, not at every sweep.
    #[test]
    fn a_copy_failing_only_the_time_test_is_kept_and_noted_once() {
        let sp = spool("too-early", Some("here.test"));
        let old = 10 * DAY;
        handed_as(
            &sp,
            "<e@away.test>",
            "a@away.test",
            &["x@far.test"],
            NOW - old + 60,
        );
        let early = put(
            &sp.out("testb"),
            &item("a@away.test", "x@far.test", Some("<e@away.test>")),
            old,
        );
        let other = put(
            &sp.out("testb"),
            &item("b@away.test", "x@far.test", Some("<e@away.test>")),
            old,
        );
        let path = sp.out("testb").join(&early);
        let noted = |p: &Path| KEPT_TOO_EARLY.lock().unwrap().contains(p);
        assert!(sweep(&sp, &mut NoWharfConfirmations).is_empty());
        assert!(path.exists());
        assert!(noted(&path), "kept for the time test only: noted");
        assert!(
            !noted(&sp.out("testb").join(&other)),
            "another sender is not a near match"
        );
        assert!(sweep(&sp, &mut NoWharfConfirmations).is_empty());
        assert!(path.exists());
        assert_eq!(
            KEPT_TOO_EARLY
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.starts_with(&sp.root))
                .count(),
            1
        );
        let _ = fs::remove_dir_all(&sp.root);
    }

    /// Criterion 7: the periods are policy values with the STO-4 defaults,
    /// set with --relay-retry-s and --relay-unconfirmed-s; a limit not
    /// longer than one retry is refused at start.
    #[test]
    fn retention_periods_are_policy_values() {
        let args =
            |v: &[&str]| Args::parse(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
        let d = relay_retention_policy(&args(&[])).unwrap();
        assert_eq!(d.retry_interval, Duration::from_secs(12 * 3600));
        assert_eq!(d.unconfirmed_limit, Duration::from_secs(3 * DAY));
        let p = relay_retention_policy(&args(&["--relay-unconfirmed-s", "86400"])).unwrap();
        assert_eq!(p.unconfirmed_limit, Duration::from_secs(DAY));
        assert!(relay_retention_policy(&args(&["--relay-unconfirmed-s", "43200"])).is_err());
        assert!(relay_retention_policy(&args(&["--relay-retry-s", "0"])).is_err());

        // A shorter limit applies to the sweep.
        let sp = spool("policy", Some("here.test"));
        let relayed = item("a@away.test", "x@far.test", Some("<p1@away.test>"));
        handed(&sp, "<p1@away.test>");
        let n = put(&sp.sent("testb"), &relayed, DAY);
        relay_retention_sweep(
            &sp,
            &RetentionPolicy::default(),
            &mut NoWharfConfirmations,
            NOW,
        )
        .unwrap();
        assert!(sp.sent("testb").join(&n).exists());
        relay_retention_sweep(&sp, &p, &mut NoWharfConfirmations, NOW).unwrap();
        assert!(!sp.sent("testb").join(&n).exists());
        let _ = fs::remove_dir_all(&sp.root);
    }
}

#[cfg(test)]
mod band2_queue_tests {
    use super::*;

    /// The [`TierGate`]'s answer for each of `queued`, oldest first.
    fn tier_eligible(
        tier: RouteTier,
        queued: &[(SenderClass, u64, Option<Duration>)],
        rules: &TierUse,
    ) -> Vec<bool> {
        let mut gate = TierGate::new(tier, rules);
        queued
            .iter()
            .map(|(class, bytes, queued_for)| gate.admits(class, *bytes, *queued_for))
            .collect()
    }

    fn tier_use(min_sample_bytes: u64) -> TierUse {
        TierUse {
            sample_max_age: Duration::from_secs(21_600),
            min_sample_bytes,
            survival_small_bytes: 1024,
            survival_stranded: Duration::from_secs(86_400),
        }
    }

    fn relay() -> SenderClass {
        SenderClass::Relay {
            domain: "c.test".into(),
        }
    }

    const FRESH: Option<Duration> = Some(Duration::from_secs(60));

    /// Station #817, Adama on #880: in a measured Tier 0 another Station's
    /// fresh large mail waits; with no fresh sample (unknown) the oldest
    /// such item goes, so the call measures the route.
    #[test]
    fn an_unknown_tier_lets_the_oldest_held_item_through() {
        let rules = tier_use(4096);
        let queued = [
            (SenderClass::Unbound, 9000, FRESH),
            (relay(), 9000, FRESH),
            (relay(), 100, FRESH),
            (relay(), 9000, FRESH),
        ];
        let survival = RouteTier::Measured(CapacityTier::Survival);
        assert_eq!(
            tier_eligible(survival, &queued, &rules),
            [true, false, true, false]
        );
        assert_eq!(
            tier_eligible(RouteTier::Unknown, &queued, &rules),
            [true, true, true, false]
        );
        assert_eq!(
            tier_eligible(RouteTier::Measured(CapacityTier::Severe), &queued, &rules),
            [true; 4]
        );
        // Nothing held: no probe is needed, and none is taken.
        assert_eq!(
            tier_eligible(RouteTier::Unknown, &queued[..1], &rules),
            [true]
        );
    }

    /// Codex P2 on #880: held items below the sample size go together until
    /// they carry `min_sample_bytes`, so the call can make a sample that
    /// counts; one item still goes when the minimum is 0.
    #[test]
    fn an_unknown_tier_probes_with_enough_bytes_for_a_sample() {
        let queued = [
            (relay(), 3000, FRESH),
            (relay(), 3000, FRESH),
            (relay(), 3000, FRESH),
        ];
        assert_eq!(
            tier_eligible(RouteTier::Unknown, &queued, &tier_use(4096)),
            [true, true, false]
        );
        assert_eq!(
            tier_eligible(RouteTier::Unknown, &queued, &tier_use(0)),
            [true, false, false]
        );
        assert_eq!(
            tier_eligible(RouteTier::Unknown, &queued, &tier_use(6001)),
            [true, true, true]
        );
    }

    /// Codex P2 on #737: a queued item's Band 2 envelope and size come
    /// from its first bytes and its metadata; a body that would not even
    /// decompress is never touched, and a long envelope is still read.
    #[test]
    fn queued_envelope_reads_only_the_head() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "oceanmail-ocp-band2q-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let rcpts = vec!["b@b.test".to_string()];
        let junk = vec![b'x'; 3 * ENVELOPE_READ as usize];
        let item = mail_item_with(MAIL_MAGIC_XZ, "a@a.test", &rcpts, &junk);
        fs::write(dir.join("1"), &item).unwrap();
        let (env, bytes) = queued_envelope(&dir.join("1")).unwrap();
        assert_eq!(bytes, item.len() as u64);
        assert!(matches!(env, Envelope::Known(ref s, ref r) if s == "a@a.test" && *r == rcpts));
        // An envelope longer than the first read.
        let many: Vec<String> = (0..8000).map(|i| format!("r{i}@b.test")).collect();
        let item = mail_item("a@a.test", &many, b"hi");
        assert!(item.len() as u64 > ENVELOPE_READ);
        fs::write(dir.join("2"), &item).unwrap();
        let (env, _) = queued_envelope(&dir.join("2")).unwrap();
        assert!(matches!(env, Envelope::Known(_, ref r) if r.len() == 8000));
        fs::write(dir.join("3"), b"not mail").unwrap();
        assert!(matches!(
            queued_envelope(&dir.join("3")).unwrap().0,
            Envelope::NotMail
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Codex P2 on #737: items whose estimates fit the capped budget fit
    /// MAX_BATCH_BYTES, so load_items drops none of them.
    #[test]
    fn batch_bytes_airtime_bounds_the_selection() {
        use oceanmail_station::ocp_scheduler::estimated_airtime;
        for bps in [1, 7, 8, 1000, 9600, 1_000_000, u64::MAX] {
            let cap = batch_bytes_airtime(bps);
            // Estimates round up and the cap rounds down: one byte past the
            // limit never fits, and so neither does any set of items past it.
            assert!(estimated_airtime(MAX_BATCH_BYTES + 1, bps) > cap, "{bps}");
            assert!(bps == u64::MAX || estimated_airtime(MAX_BATCH_BYTES / 2, bps) <= cap);
        }
        assert_eq!(batch_bytes_airtime(0), batch_bytes_airtime(1));
    }

    /// Station #749: at the highest rate the policy accepts, the batch cap
    /// still leaves a placed call real airtime to offer: tens of seconds,
    /// not 0 ms.
    #[test]
    fn batch_bytes_airtime_is_not_zero_at_the_policy_maximum() {
        use oceanmail_station::station_policy::BAND2_ESTIMATE_BPS_MAX;
        let cap = batch_bytes_airtime(BAND2_ESTIMATE_BPS_MAX);
        assert!(cap >= Duration::from_secs(50), "{cap:?}");
        // One byte over the cap at that rate still does not fit, as above.
        use oceanmail_station::ocp_scheduler::estimated_airtime;
        assert!(estimated_airtime(MAX_BATCH_BYTES + 1, BAND2_ESTIMATE_BPS_MAX) > cap);
    }
}

#[cfg(test)]
mod session_moved_tests {
    //! Station #788: whose mail a session moved.
    use super::*;
    use oceanmail_station::ocp::wire::fingerprint;

    /// A Station for `b.test`, with its inbound store.
    fn spool(tag: &str) -> (Spool, ItemStore) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "oceanmail-ocp-moved-{}-{nanos}-{tag}",
            std::process::id()
        ));
        let argv: Vec<String> = ["--local-domains", "b.test"].map(String::from).to_vec();
        let spool = Spool {
            root,
            sendmail: "/bin/false".into(),
            policy: DeliveryPolicy::from_args(&Args::parse(&argv).unwrap()).unwrap(),
            limits: InboundLimits::OFF,
            held_logged: Default::default(),
            sendmail_timeout: Duration::from_secs(120),
            approval: None,
            stop: None,
            departures_db: None,
            relay: RelayGate::default(),
            objects: None,
        };
        fs::create_dir_all(spool.inbox()).unwrap();
        let store = ItemStore::open(spool.inbox()).unwrap();
        (spool, store)
    }

    fn mail(sender: &str, rcpts: &[&str]) -> Vec<u8> {
        let rcpts: Vec<String> = rcpts.iter().map(|r| r.to_string()).collect();
        mail_item(sender, &rcpts, b"Subject: usage\n\nhello\n")
    }

    fn out(data: Vec<u8>) -> OutItem {
        OutItem {
            data,
            band: 1,
            sealed: false,
        }
    }

    #[test]
    fn sent_bytes_go_to_the_local_sender() {
        let (spool, store) = spool("sent");
        let items = vec![
            out(mail("Alice+news@B.test", &["x@c.test"])),
            out(mail("relay@c.test", &["y@d.test"])),
            out(b"not mail".to_vec()),
            // Offered but never sent: not counted.
            out(mail("bob@b.test", &["x@c.test"])),
        ];
        let sent = BTreeMap::from([
            (hex(&items[0].entry().fp), 100),
            (hex(&items[1].entry().fp), 20),
            (hex(&items[2].entry().fp), 3),
        ]);
        let moved = spool.moved(&store, &items, &sent, &BTreeMap::new());
        assert_eq!(moved.sent, 123);
        assert_eq!(moved.received, 0);
        assert_eq!(
            moved.by_account,
            BTreeMap::from([(("alice".to_string(), Direction::Sent), 100)])
        );
        fs::remove_dir_all(&spool.root).ok();
    }

    #[test]
    fn identical_queued_items_count_their_sent_bytes_once() {
        let (spool, store) = spool("sent-twice");
        let data = mail("alice@b.test", &["x@c.test"]);
        let items = vec![out(data.clone()), out(data)];
        let sent = BTreeMap::from([(hex(&items[0].entry().fp), 100)]);
        let moved = spool.moved(&store, &items, &sent, &BTreeMap::new());
        assert_eq!(moved.sent, 100);
        assert_eq!(
            moved.by_account,
            BTreeMap::from([(("alice".to_string(), Direction::Sent), 100)])
        );
        fs::remove_dir_all(&spool.root).ok();
    }

    #[test]
    fn received_bytes_go_to_each_local_recipient_once() {
        let (spool, store) = spool("received");
        // Whole: two local accounts (one named three ways), a domainless
        // local name, a routed address and a relay recipient.
        let whole = mail(
            "x@c.test",
            &[
                "Carol@b.test",
                "carol@B.TEST",
                "carol+list@b.test",
                "dave@b.test",
                "postmaster",
                "eve%f.test@b.test",
                "y@c.test",
            ],
        );
        let whole_fp = fingerprint(&whole);
        store.write(&whole_fp, 0, &whole).unwrap();
        store.finish(&whole_fp, whole.len() as u64).unwrap();
        // Cut by an early end after its envelope: still counted.
        let part = mail("x@c.test", &["frank@b.test"]);
        let part_fp = fingerprint(&part);
        store.write(&part_fp, 0, &part[..part.len() - 3]).unwrap();
        // Cut before its envelope ends, and not in the store at all: in
        // the totals only.
        let cut = mail("x@c.test", &["gina@b.test"]);
        let cut_fp = fingerprint(&cut);
        store.write(&cut_fp, 0, &cut[..4]).unwrap();
        let gone_fp = fingerprint(b"gone");
        let received = BTreeMap::from([
            (hex(&whole_fp), 50),
            (hex(&part_fp), 7),
            (hex(&cut_fp), 4),
            (hex(&gone_fp), 9),
        ]);
        let moved = spool.moved(&store, &[], &BTreeMap::new(), &received);
        assert_eq!(moved.sent, 0);
        assert_eq!(moved.received, 70);
        let r = |a: &str, n| ((a.to_string(), Direction::Received), n);
        assert_eq!(
            moved.by_account,
            BTreeMap::from([
                r("carol", 50),
                r("dave", 50),
                r("frank", 7),
                r("postmaster", 50),
            ])
        );
        fs::remove_dir_all(&spool.root).ok();
    }
}

#[cfg(test)]
mod relay_lock_setting_tests {
    use super::*;

    /// Station #868 (ADR-031): the lock is on unless set off, and off in
    /// lab mode unless set on; any other value stops the start.
    #[test]
    fn the_lock_defaults_on_and_off_in_lab_mode() {
        assert_eq!(relay_lock_setting(None, false), Ok(Lock::On));
        assert_eq!(relay_lock_setting(Some("".into()), false), Ok(Lock::On));
        assert_eq!(relay_lock_setting(None, true), Ok(Lock::Off));
        assert_eq!(relay_lock_setting(Some("on".into()), true), Ok(Lock::On));
        assert_eq!(relay_lock_setting(Some("off".into()), false), Ok(Lock::Off));
        for bad in ["1", "yes", "ON", " on"] {
            let e = relay_lock_setting(Some(bad.into()), false).unwrap_err();
            assert!(e.starts_with("OCEANMAIL_RELAY_LOCK: "), "{e}");
        }
    }
}
