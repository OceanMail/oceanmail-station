//! Station #688 (ADR-030 decision 15): the radio claim. A claim ends a
//! running session `Preempted`, placed or answered, with drain 0 and the
//! partial kept, so the next session resumes from it (OCP-2). While the
//! claim is held no call is placed and no inbound call is answered. The
//! producer here is the lab hook: SIGUSR1 sets the claim, SIGUSR2 releases
//! it, only in lab mode. Real process against a fake Mercury TNC that never
//! reports `BUFFER`, so a teardown that drained would wait out its limit
//! (600 s or more); the test plays the peer by hand. No modem, no radio.
mod support;

use std::{
    io::Write,
    net::TcpStream,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use oceanmail_ocp::wire::{self, Hello, OfferEntry, ITEM_CHUNK, V0_1, V0_2};
use oceanmail_station::ocp_session_usage::{Preempted, SessionUsageLog};
use support::{read_frame, FakeTnc, Spawn, Station};

/// The fake peer's item: three ITEM chunks and a bit.
fn big_item() -> Vec<u8> {
    (0..3 * ITEM_CHUNK + 1000)
        .map(|i| (i * 7 + i / 13) as u8)
        .collect()
}

fn fp_hex(data: &[u8]) -> String {
    wire::fingerprint(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The station's partial of `item` in its inbox store: its size, 0 when
/// there is none.
fn partial(root: &Path, item: &[u8]) -> u64 {
    let part = root.join("in").join(format!("{}.part", fp_hex(item)));
    std::fs::metadata(part).map_or(0, |m| m.len())
}

fn wait_partial(s: &Station, item: &[u8], want: u64) {
    let end = Instant::now() + Duration::from_secs(10);
    while partial(s.root(), item) != want {
        assert!(
            Instant::now() < end,
            "partial {} bytes, want {want}\n{}",
            partial(s.root(), item),
            s.log()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn kill(s: &Station, sig: &str) {
    let ok = Command::new("kill")
        .args([sig, &s.child.id().to_string()])
        .status()
        .unwrap()
        .success();
    assert!(ok, "kill {sig}");
}

/// The station's spool root for `tag`, with `peerb` a known peer. With
/// `queued`, one item waits in its queue.
fn root(tag: &str, port: u16, queued: bool) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "oceanmail-ocp-claim-{}-{tag}-{port}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let out = root.join("out").join("peerb");
    std::fs::create_dir_all(&out).unwrap();
    if queued {
        queue_m1(&root);
    }
    root
}

fn queue_m1(root: &Path) {
    std::fs::write(
        root.join("out/peerb/m1"),
        b"OCEANMAIL-MAIL 1\nfrom a@a.test\nto b@b.test\n\nhi\n",
    )
    .unwrap();
}

/// A lab-mode station that calls `peerb` every second while it has mail
/// (`--poll-s 1`), or never (`calls` false).
fn spawn(root: &Path, port: u16, calls: bool) -> Station {
    let poll = if calls { "1" } else { "3600" };
    Spawn::new(root, port)
        .args(["--poll-s", poll, "--pull-s", "0", "--stop-grace-s", "2"])
        .args(["--sendmail", "/bin/false"])
        .owns_root(root)
        .spawn()
}

fn hello(band: u8) -> Vec<u8> {
    Hello {
        versions: vec![V0_1, V0_2],
        caps: vec![],
        station: "peerb".into(),
        band,
        sealing: false,
    }
    .encode()
}

fn entry(item: &[u8], band: u8) -> OfferEntry {
    OfferEntry {
        fp: wire::fingerprint(item),
        size: item.len() as u64,
        band,
        flags: 0,
    }
}

/// The first two ITEM chunks of `item` (index 0): 16,384 bytes.
fn two_chunks(item: &[u8]) -> Vec<u8> {
    let mut out = wire::encode_item(0, 0, &item[..ITEM_CHUNK]);
    out.extend(wire::encode_item(
        0,
        ITEM_CHUNK as u64,
        &item[ITEM_CHUNK..2 * ITEM_CHUNK],
    ));
    out
}

/// Read frames from the station until one of type `want`; its body.
fn read_until(data: &mut TcpStream, want: u8, s: &Station) -> Vec<u8> {
    loop {
        match read_frame(data) {
            Some((t, body)) if t == want => return body,
            Some(_) => continue,
            None => panic!("no {} from the station\n{}", wire::type_name(want), s.log()),
        }
    }
}

/// The start of the first range the station's WANT names for index 0.
fn want_start(body: &[u8]) -> Option<u64> {
    wire::decode_want(body)
        .unwrap()
        .into_iter()
        .find(|w| w.index == 0)
        .and_then(|w| w.ranges.first().map(|r| r.start))
}

fn next_data(tnc: &FakeTnc) -> TcpStream {
    let d = tnc
        .data
        .recv_timeout(Duration::from_secs(10))
        .expect("station opened its data connection");
    d.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    d
}

/// Set the claim and check the session went down at once: `ABORT`
/// (station #849) within a few seconds (a drain would wait 600 s or more
/// for a `BUFFER 0` this TNC never sends), with no `DISCONNECT`, and the
/// log line naming the phase.
fn preempt(s: &Station, tnc: &FakeTnc, line: &str) {
    while tnc.lines.try_recv().is_ok() {}
    let t0 = Instant::now();
    kill(s, "-USR1");
    assert_eq!(
        hang_up(tnc, Duration::from_secs(5)).as_deref(),
        Some("ABORT"),
        "the claim ends the session with ABORT\n{}",
        s.log()
    );
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert!(
        s.wait_log(line, Duration::from_secs(5)),
        "{line}\n{}",
        s.log()
    );
    assert!(
        s.wait_log("teardown: drain 0.0s", Duration::from_secs(5)),
        "{}",
        s.log()
    );
    assert!(
        tnc.wait_line("LISTEN ON", Duration::from_secs(10)),
        "listening again\n{}",
        s.log()
    );
}

/// The next `DISCONNECT` or `ABORT` the TNC reads within `limit`.
fn hang_up(tnc: &FakeTnc, limit: Duration) -> Option<String> {
    let end = Instant::now() + limit;
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        match tnc.lines.recv_timeout(left) {
            Ok(l) if l == "DISCONNECT" || l == "ABORT" => return Some(l),
            Ok(_) => continue,
            Err(_) => return None,
        }
    }
    None
}

fn release(s: &Station) {
    kill(s, "-USR2");
    assert!(
        s.wait_log("radio claim: released (SIGUSR2", Duration::from_secs(5)),
        "{}",
        s.log()
    );
}

/// AC1: a placed call is preempted while the peer's item comes in (the
/// station's own partial is made in `return-items`). The partial is kept,
/// no call goes out while the claim is held, and after release the next
/// call's WANT resumes at the stored offset. Station #850: the preempted
/// line and the session's usage row give Mercury's last `BUFFER` at the
/// claim.
#[test]
fn a_placed_call_preempted_mid_items_keeps_its_partial_and_resumes() {
    let tnc = FakeTnc::setup().start();
    let root = root("placed", tnc.port, true);
    let db = root.join("station.db");
    let s = Spawn::new(&root, tnc.port)
        .args(["--poll-s", "1", "--pull-s", "0", "--stop-grace-s", "2"])
        .args(["--sendmail", "/bin/false"])
        .arg("--state-db")
        .arg(&db)
        .owns_root(&root)
        .spawn();
    let item = big_item();
    let mut ctl = tnc.control.recv_timeout(Duration::from_secs(20)).unwrap();
    let mut data = next_data(&tnc);

    // Session 1: peerb (the test) answers, offers the item and sends two
    // of its chunks, then nothing more.
    assert!(tnc.first_connect(Duration::from_secs(20)), "{}", s.log());
    ctl.write_all(b"CONNECTED testa peerb 2300\r").unwrap();
    let theirs = Hello::decode(&read_until(&mut data, wire::HELLO, &s)).unwrap();
    read_until(&mut data, wire::OFFER, &s);
    let mut flight = hello(theirs.band);
    flight.extend(wire::encode_want(&[]));
    flight.extend(wire::encode_offer(&[entry(&item, theirs.band)]));
    data.write_all(&flight).unwrap();
    let want = read_until(&mut data, wire::WANT, &s);
    assert_eq!(want_start(&want), Some(0), "{}", s.log());
    read_until(&mut data, wire::END, &s);
    let mut flight = wire::encode_custody(&[]);
    flight.extend(two_chunks(&item));
    data.write_all(&flight).unwrap();
    wait_partial(&s, &item, 2 * ITEM_CHUNK as u64);
    // Mercury still holds bytes of ours (the station's CUSTODY and more).
    ctl.write_all(b"BUFFER 4321\r").unwrap();
    thread::sleep(Duration::from_millis(300));

    preempt(
        &s,
        &tnc,
        "call peerb: preempted by the scheduler in phase return-items (emergency), \
         tnc_buffered=4321",
    );
    assert_eq!(partial(s.root(), &item), 2 * ITEM_CHUNK as u64, "kept");
    assert!(
        s.wait_log("session usage: placed call peerb #", Duration::from_secs(5)),
        "{}",
        s.log()
    );
    let now = 1_000 * i64::try_from(std::time::UNIX_EPOCH.elapsed().unwrap().as_secs()).unwrap();
    let (usage, _) = SessionUsageLog::open(&db, now).unwrap();
    let rows = usage.sessions().unwrap();
    assert_eq!(rows.len(), 1, "{}", s.log());
    assert_eq!(
        rows[0].1.preempted,
        Some(Preempted {
            tnc_buffered: Some(4321)
        })
    );
    drop(usage);
    // Held: the station would call every second; it does not.
    assert_eq!(
        tnc.connects_within(Duration::from_secs(3)),
        0,
        "{}",
        s.log()
    );
    assert!(s.log().contains("radio claim held: no calls or answers"));

    // Session 2, after release: the WANT names the stored offset.
    release(&s);
    let mut data = next_data(&tnc);
    assert!(tnc.first_connect(Duration::from_secs(10)), "{}", s.log());
    ctl.write_all(b"CONNECTED testa peerb 2300\r").unwrap();
    read_until(&mut data, wire::OFFER, &s);
    let mut flight = hello(theirs.band);
    flight.extend(wire::encode_want(&[]));
    flight.extend(wire::encode_offer(&[entry(&item, theirs.band)]));
    data.write_all(&flight).unwrap();
    let want = read_until(&mut data, wire::WANT, &s);
    assert_eq!(
        want_start(&want),
        Some(2 * ITEM_CHUNK as u64),
        "resumed at the stored offset\n{}",
        s.log()
    );
}

/// The caller's first flight (HELLO and OFFER of `item`) on a new session,
/// and the station's WANT for it.
fn call_in(tnc: &FakeTnc, ctl: &mut TcpStream, item: &[u8], s: &Station) -> (TcpStream, Vec<u8>) {
    let mut data = next_data(tnc);
    ctl.write_all(b"CONNECTED peerb testa 2300\r").unwrap();
    let mut flight = hello(1);
    flight.extend(wire::encode_offer(&[entry(item, 1)]));
    data.write_all(&flight).unwrap();
    let want = read_until(&mut data, wire::WANT, s);
    read_until(&mut data, wire::OFFER, s);
    (data, want)
}

/// AC2: the same for an answered session, preempted in `items`.
#[test]
fn an_answered_session_preempted_mid_items_keeps_its_partial_and_resumes() {
    let tnc = FakeTnc::setup().start();
    let root = root("answered", tnc.port, true);
    let s = spawn(&root, tnc.port, false);
    let item = big_item();
    assert!(tnc.wait_line("LISTEN ON", Duration::from_secs(20)));
    let mut ctl = tnc.control.recv_timeout(Duration::from_secs(5)).unwrap();

    let (mut data, want) = call_in(&tnc, &mut ctl, &item, &s);
    assert_eq!(want_start(&want), Some(0), "{}", s.log());
    // Our answer to its OFFER (none wanted), then two chunks.
    let mut flight = wire::encode_want(&[]);
    flight.extend(two_chunks(&item));
    data.write_all(&flight).unwrap();
    wait_partial(&s, &item, 2 * ITEM_CHUNK as u64);

    // Station #850: Mercury sent no BUFFER on this link.
    preempt(
        &s,
        &tnc,
        "answer peerb: preempted by the scheduler in phase items (emergency), \
         tnc_buffered=unknown",
    );
    assert_eq!(partial(s.root(), &item), 2 * ITEM_CHUNK as u64, "kept");

    release(&s);
    let (_data, want) = call_in(&tnc, &mut ctl, &item, &s);
    assert_eq!(
        want_start(&want),
        Some(2 * ITEM_CHUNK as u64),
        "resumed at the stored offset\n{}",
        s.log()
    );
}

/// AC3: a claim held at the top of the loop: no call is placed and an
/// inbound call is taken down unanswered (no HELLO) until release; then
/// the call goes out.
#[test]
fn a_held_claim_blocks_calls_and_answers_until_release() {
    let tnc = FakeTnc::setup().start();
    // No mail yet, so no call before the claim is set.
    let root = root("held", tnc.port, false);
    let s = spawn(&root, tnc.port, true);
    assert!(tnc.wait_line("LISTEN ON", Duration::from_secs(20)));
    let mut ctl = tnc.control.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut data = next_data(&tnc);
    kill(&s, "-USR1");
    assert!(
        s.wait_log(
            "radio claim: set (SIGUSR1, lab hook)",
            Duration::from_secs(5)
        ),
        "{}",
        s.log()
    );
    queue_m1(&root);
    assert_eq!(
        tnc.connects_within(Duration::from_secs(3)),
        0,
        "{}",
        s.log()
    );

    // An inbound call is not answered.
    while tnc.lines.try_recv().is_ok() {}
    ctl.write_all(b"CONNECTED peerb testa 2300\r").unwrap();
    let mut flight = hello(1);
    flight.extend(wire::encode_offer(&[]));
    data.write_all(&flight).unwrap();
    assert_eq!(
        hang_up(&tnc, Duration::from_secs(5)).as_deref(),
        Some("ABORT"),
        "{}",
        s.log()
    );
    assert!(
        s.wait_log(
            "answer peerb: not answered: the radio is claimed (emergency)",
            Duration::from_secs(5)
        ),
        "{}",
        s.log()
    );
    data.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    assert!(read_frame(&mut data).is_none(), "the station answered");
    assert_eq!(
        tnc.connects_within(Duration::from_secs(2)),
        0,
        "{}",
        s.log()
    );

    release(&s);
    assert!(tnc.first_connect(Duration::from_secs(10)), "{}", s.log());
}

/// AC4: outside lab mode the hook is refused: SIGUSR1 neither ends the
/// process (its default action) nor sets a claim, and is logged once; the
/// station still calls.
#[test]
fn the_hook_is_refused_outside_lab_mode() {
    let tnc = FakeTnc::setup().start();
    let root = root("notlab", tnc.port, false);
    let s = Spawn::new(&root, tnc.port)
        .args(["--poll-s", "1", "--pull-s", "0", "--stop-grace-s", "2"])
        .args(["--sendmail", "/bin/false", "--peer-auth", "require"])
        .env_remove("OCEANMAIL_LAB_MODE")
        // Outside lab mode the relay lock is on (station #868), and m1 is
        // carried mail; this test is about the hook, so the lock is off.
        .env("OCEANMAIL_RELAY_LOCK", "off")
        .owns_root(&root)
        .spawn();
    assert!(tnc.wait_line("LISTEN ON", Duration::from_secs(20)));
    for sig in ["-USR1", "-USR1", "-USR2"] {
        kill(&s, sig);
        thread::sleep(Duration::from_millis(200));
    }
    let ignored = "radio claim: SIGUSR1 ignored: the lab hook runs only in lab mode";
    assert!(s.wait_log(ignored, Duration::from_secs(5)), "{}", s.log());
    queue_m1(&root);
    assert!(tnc.first_connect(Duration::from_secs(10)), "{}", s.log());
    let mut s = s;
    assert!(s.child.try_wait().unwrap().is_none(), "still running");
    let log = s.log();
    assert_eq!(log.matches("ignored: the lab hook").count(), 1, "{log}");
    assert!(!log.contains("radio claim: set"), "{log}");
}

/// An answered session from `peerb` that runs to its end: nothing offered
/// either way. Returns once the station sent its last frame (END after its
/// CUSTODY); its teardown then drains, and this TNC never sends `BUFFER`.
fn complete_session(tnc: &FakeTnc, ctl: &mut TcpStream, s: &Station) -> TcpStream {
    let mut data = next_data(tnc);
    ctl.write_all(b"CONNECTED peerb testa 2300\r").unwrap();
    let mut flight = hello(1);
    flight.extend(wire::encode_offer(&[]));
    data.write_all(&flight).unwrap();
    read_until(&mut data, wire::OFFER, s);
    let mut flight = wire::encode_want(&[]);
    flight.extend(wire::encode_empty(wire::END));
    flight.extend(wire::encode_custody(&[]));
    flight.extend(wire::encode_empty(wire::BYE));
    data.write_all(&flight).unwrap();
    read_until(&mut data, wire::CUSTODY, s);
    read_until(&mut data, wire::END, s);
    data
}

/// Set the claim while a teardown drains: `ABORT` within 5 s.
fn claim_cuts_the_drain(s: &Station, tnc: &FakeTnc) {
    // Draining: no DISCONNECT or ABORT yet.
    while tnc.lines.try_recv().is_ok() {}
    assert_eq!(
        hang_up(tnc, Duration::from_secs(1)),
        None,
        "the teardown did not drain\n{}",
        s.log()
    );
    let t0 = Instant::now();
    kill(s, "-USR1");
    assert_eq!(
        hang_up(tnc, Duration::from_secs(5)).as_deref(),
        Some("ABORT"),
        "the claim did not cut the drain with ABORT\n{}",
        s.log()
    );
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert!(
        s.wait_log("radio claim: teardown with drain 0", Duration::from_secs(5)),
        "{}",
        s.log()
    );
    assert!(
        !s.log().contains("preempted by the scheduler"),
        "the session itself ended before the claim\n{}",
        s.log()
    );
}

/// Review of #824 (P2): a claim set while a normal teardown drains cuts
/// the drain (600 s for an answered session, 7200 s for a placed call).
#[test]
fn a_claim_during_a_teardown_drain_disconnects_at_once() {
    let tnc = FakeTnc::setup().start();
    let root = root("drain", tnc.port, false);
    let s = spawn(&root, tnc.port, false);
    assert!(tnc.wait_line("LISTEN ON", Duration::from_secs(20)));
    let mut ctl = tnc.control.recv_timeout(Duration::from_secs(5)).unwrap();
    let _data = complete_session(&tnc, &mut ctl, &s);
    claim_cuts_the_drain(&s, &tnc);
    assert!(
        tnc.wait_line("LISTEN ON", Duration::from_secs(10)),
        "listening again\n{}",
        s.log()
    );
}

/// Codex P2 on #824: a stop that lands during the drain hands it to the
/// stop's own teardown (drain up to the grace); a claim set after that
/// still cuts it.
#[test]
fn a_claim_during_a_stop_drain_disconnects_at_once() {
    let tnc = FakeTnc::setup().start();
    let root = root("stopdrain", tnc.port, false);
    let mut s = Spawn::new(&root, tnc.port)
        .args(["--poll-s", "3600", "--pull-s", "0", "--stop-grace-s", "60"])
        .args(["--sendmail", "/bin/false"])
        .owns_root(&root)
        .spawn();
    assert!(tnc.wait_line("LISTEN ON", Duration::from_secs(20)));
    let mut ctl = tnc.control.recv_timeout(Duration::from_secs(5)).unwrap();
    let _data = complete_session(&tnc, &mut ctl, &s);
    thread::sleep(Duration::from_millis(300));
    s.sigterm();
    claim_cuts_the_drain(&s, &tnc);
    let (status, took, err) = s.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{status}\n{err}");
    assert!(took < Duration::from_secs(10), "{took:?}\n{err}");
}

/// Station #849: a stop with no claim keeps `DISCONNECT`, so Mercury still
/// sends what it holds; `ABORT` is only for the claim.
#[test]
fn a_stop_without_the_claim_disconnects() {
    let tnc = FakeTnc::setup().start();
    let root = root("stopplain", tnc.port, false);
    let mut s = Spawn::new(&root, tnc.port)
        .args(["--poll-s", "3600", "--pull-s", "0", "--stop-grace-s", "2"])
        .args(["--sendmail", "/bin/false"])
        .owns_root(&root)
        .spawn();
    assert!(tnc.wait_line("LISTEN ON", Duration::from_secs(20)));
    let mut ctl = tnc.control.recv_timeout(Duration::from_secs(5)).unwrap();
    let _data = complete_session(&tnc, &mut ctl, &s);
    while tnc.lines.try_recv().is_ok() {}
    s.sigterm();
    let (status, _, err) = s.wait_exit(Duration::from_secs(15));
    assert!(status.success(), "{status}\n{err}");
    assert_eq!(
        hang_up(&tnc, Duration::from_secs(1)).as_deref(),
        Some("DISCONNECT"),
        "{err}"
    );
    assert_eq!(hang_up(&tnc, Duration::from_secs(1)), None, "{err}");
}

/// Review of #852 (Cally, item 2): a claim set while a teardown that
/// already sent `DISCONNECT` (drain 0, here an unknown peer refused) waits
/// for `DISCONNECTED` cuts that wait with `ABORT`. Mercury may be sending
/// its whole buffer then, which is the #690 case.
#[test]
fn a_claim_during_the_wait_for_disconnected_aborts() {
    let tnc = FakeTnc::setup().hold_disconnect().start();
    let root = root("heldwait", tnc.port, false);
    let s = spawn(&root, tnc.port, false);
    assert!(tnc.wait_line("LISTEN ON", Duration::from_secs(20)));
    let mut ctl = tnc.control.recv_timeout(Duration::from_secs(5)).unwrap();
    ctl.write_all(b"CONNECTED stranger testa 2300\r").unwrap();
    assert_eq!(
        hang_up(&tnc, Duration::from_secs(10)).as_deref(),
        Some("DISCONNECT"),
        "an unknown peer refused with DISCONNECT\n{}",
        s.log()
    );
    // Held: no DISCONNECTED comes, and nothing else is sent.
    assert_eq!(hang_up(&tnc, Duration::from_secs(1)), None, "{}", s.log());
    let t0 = Instant::now();
    kill(&s, "-USR1");
    assert_eq!(
        hang_up(&tnc, Duration::from_secs(5)).as_deref(),
        Some("ABORT"),
        "the claim cuts the wait with ABORT\n{}",
        s.log()
    );
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert!(
        s.wait_log(
            "radio claim: the wait for DISCONNECTED is cut: ABORT",
            Duration::from_secs(5)
        ),
        "{}",
        s.log()
    );
}
