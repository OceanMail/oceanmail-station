//! `oceanmail-ocp station --state-db` applies each route's ADR-007
//! capacity tier from its measured throughput (station #817): in a
//! measured Tier 0 another Station's mail waits unless it is small or
//! stranded, and mail that waits places no call; with no fresh sample the
//! tier is unknown, so the oldest held item goes to measure the route; with
//! fresh fast samples the same queue goes whole. Real process against a fake Mercury TNC on
//! loopback that connects every call, reads the OFFER and hangs up. No
//! modem, no radio: INTEGRATION evidence, not RF.
mod support;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

use oceanmail_ocp::wire;
use support::{FakeTnc, OnConnect, Spawn, Station};

fn fake_tnc() -> FakeTnc {
    FakeTnc::setup().on_connect(OnConnect::ReadOffer).start()
}

/// A spool whose queue for `peerb` holds one item per `(name, sender,
/// body bytes)`. Returns the root and each item's name by fingerprint.
fn spool(
    tag: &str,
    items: &[(&str, &str, usize)],
) -> (PathBuf, HashMap<wire::Fingerprint, String>) {
    let root =
        std::env::temp_dir().join(format!("oceanmail-ocp-tier-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("out").join("peerb")).unwrap();
    let names = items
        .iter()
        .map(|(name, sender, size)| {
            let item = format!(
                "OCEANMAIL-MAIL 1\nfrom {sender}\nrcpt b@b.test\n\n{}\n",
                "x".repeat(*size)
            );
            std::fs::write(root.join("out").join("peerb").join(name), &item).unwrap();
            (wire::fingerprint(item.as_bytes()), name.to_string())
        })
        .collect();
    (root, names)
}

/// `station` with `--state-db` and `a.test` as its local domain; a poll
/// every second. Tier costs are flat, so only eligibility differs.
fn spawn(root: &Path, port: u16) -> Station {
    spawn_with(root, port, &[])
}

/// [`spawn`] with more settings in the environment.
fn spawn_with(root: &Path, port: u16, env: &[(&str, &str)]) -> Station {
    let mut spawn = Spawn::new(root, port)
        .args(["--poll-s", "1", "--pull-s", "0", "--connect-attempts", "1"])
        .args(["--stop-grace-s", "1", "--sendmail", "/bin/false"])
        .args(["--local-domains", "a.test"])
        .arg("--state-db")
        .arg(root.join("station.db"))
        .env_remove("OCEANMAIL_LEASE_SECS")
        .env_remove("OCEANMAIL_LEASE_TEARDOWN_RESERVE_SECS")
        .env_remove("OCEANMAIL_TIER_SAMPLE_MAX_AGE_SECS")
        .env_remove("OCEANMAIL_TIER_MIN_SAMPLE_BYTES")
        .env_remove("OCEANMAIL_TIER_SURVIVAL_SMALL_BYTES")
        .env_remove("OCEANMAIL_TIER_SURVIVAL_STRANDED_SECS")
        .env_remove("OCEANMAIL_TIER_MIN_BPS")
        .env("OCEANMAIL_RELAY_LOCK", "off")
        .env("OCEANMAIL_ROUTE_BACKOFF_BASE_SECS", "1")
        .env("OCEANMAIL_ROUTE_BACKOFF_CAP_SECS", "1")
        .env("OCEANMAIL_TIER_PAYLOAD_PCT", "100,100,100,100,100")
        .env("OCEANMAIL_TIER_RELAY_PCT", "100,100,100,100,100");
    for (k, v) in env {
        spawn = spawn.env(k, v);
    }
    spawn.spawn()
}

fn first_offer(
    tnc: &FakeTnc,
    names: &HashMap<wire::Fingerprint, String>,
    s: &Station,
) -> Vec<String> {
    let fps = tnc
        .offers
        .recv_timeout(Duration::from_secs(15))
        .unwrap_or_else(|_| panic!("no OFFER\n{}", s.log()));
    let mut offered: Vec<String> = fps
        .iter()
        .map(|fp| names.get(fp).cloned().unwrap_or_else(|| "?".into()))
        .collect();
    offered.sort();
    offered
}

/// Two fresh samples of 40000 bytes in 10 s (32000 bit/s) for `peerb`.
fn fast_samples(root: &Path, now_ms: u128) {
    let db = rusqlite::Connection::open(root.join("station.db")).unwrap();
    let at = i64::try_from(now_ms / 1000).unwrap();
    for seq in 1..=2 {
        db.execute(
            "INSERT INTO ocp_route_throughput \
             (peer, seq, delivered_bytes, elapsed_ms, sampled_at_unix) \
             VALUES ('peerb', ?1, 40000, 10000, ?2)",
            [seq, at],
        )
        .unwrap();
    }
}

/// Tier thresholds above the fast samples: those measure Tier 0, with a
/// rate fast enough that the whole queue fits the budget.
const TIER_0: (&str, &str) = ("OCEANMAIL_TIER_MIN_BPS", "40000,50000,60000,70000");

fn now_ms() -> u128 {
    std::time::UNIX_EPOCH.elapsed().unwrap().as_millis()
}

#[test]
fn survival_holds_large_relay_mail_until_the_route_measures_fast() {
    let now = now_ms();
    let own = format!("{:013}-own", now - 3);
    let relay = format!("{:013}-relay", now - 2);
    let small = format!("{:013}-small", now - 1);
    // Queued in 2001: stranded, so it goes even in survival.
    let stranded = "1000000000001-stranded".to_string();
    let (root, names) = spool(
        "survival",
        &[
            (&own, "a1@a.test", 3000),
            (&relay, "x@c.test", 3000),
            (&small, "x@c.test", 100),
            (&stranded, "y@d.test", 3000),
        ],
    );
    let mut all = vec![own.clone(), relay.clone(), small.clone(), stranded.clone()];
    all.sort();

    // No sample: the tier is unknown, costed as survival, and the oldest
    // item survival would hold goes too, so the call measures the route.
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port);
    assert_eq!(first_offer(&tnc, &names, &s), all, "{}", s.log());
    assert!(
        s.wait_log("band 2 offers 4 of 4 queued", Duration::from_secs(10)),
        "{}",
        s.log()
    );
    assert!(
        s.log().contains("tier unknown, survival applied)"),
        "{}",
        s.log()
    );
    drop(s);

    // Fresh samples that measure Tier 0: our own mail goes, and so do
    // another Station's small and stranded items; its fresh large item
    // waits for a better link.
    fast_samples(&root, now);
    let tnc = fake_tnc();
    let s = spawn_with(&root, tnc.port, &[TIER_0]);
    let mut want = vec![own.clone(), small.clone(), stranded.clone()];
    want.sort();
    assert_eq!(first_offer(&tnc, &names, &s), want, "{}", s.log());
    assert!(
        s.wait_log("band 2 offers 3 of 4 queued", Duration::from_secs(10)),
        "{}",
        s.log()
    );
    assert!(
        s.log()
            .contains("tier 0, 1 relay item(s) wait for a better link"),
        "{}",
        s.log()
    );
    drop(s);

    // The same samples under ADR-007's thresholds are Tier 4: the queue
    // goes whole.
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port);
    assert_eq!(first_offer(&tnc, &names, &s), all, "{}", s.log());
    assert!(
        s.wait_log("band 2 offers 4 of 4 queued", Duration::from_secs(10)),
        "{}",
        s.log()
    );
    assert!(
        s.log().contains("(measured 32000 bit/s, tier 4)"),
        "{}",
        s.log()
    );
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

/// Adama on #880: mail that waits must not place calls. A queue of only
/// another Station's fresh large mail: with no sample (unknown tier), a
/// call offers its oldest item alone, to measure the route; on a route
/// measured at Tier 0 it places no call over several polls.
#[test]
fn held_relay_mail_places_no_call_and_an_unknown_route_is_probed() {
    let now = now_ms();
    let older = format!("{:013}-older", now - 3);
    let middle = format!("{:013}-middle", now - 2);
    let newer = format!("{:013}-newer", now - 1);
    let (root, names) = spool(
        "relay-only",
        &[
            (&older, "x@c.test", 3000),
            (&middle, "y@d.test", 3000),
            (&newer, "z@d.test", 3000),
        ],
    );
    // No sample: one call offers the oldest items until they carry the
    // 4096 bytes a sample needs, here two, to measure the route (the fake
    // TNC hangs up, so no sample is made).
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port);
    let mut want = vec![older.clone(), middle.clone()];
    want.sort();
    assert_eq!(first_offer(&tnc, &names, &s), want, "{}", s.log());
    assert!(
        s.wait_log("band 2 offers 2 of 3 queued", Duration::from_secs(10)),
        "{}",
        s.log()
    );
    drop(s);

    // Measured Tier 0: nothing may go, so no call over several polls.
    fast_samples(&root, now);
    let tnc = fake_tnc();
    let s = spawn_with(&root, tnc.port, &[TIER_0]);
    assert!(
        s.wait_log("route admission: on", Duration::from_secs(10)),
        "{}",
        s.log()
    );
    assert_eq!(
        tnc.connects_within(Duration::from_secs(5)),
        0,
        "{}",
        s.log()
    );
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

/// Codex on #880: held relay mail fills the queue's first MAX_BATCH (1000)
/// names, and this Station's own mail is behind it. On a route measured at
/// Tier 0, the own item still places a call and is offered.
#[test]
fn held_relay_mail_does_not_hide_the_mail_behind_it() {
    let now = now_ms();
    let relay: Vec<String> = (0..1001u128)
        .map(|i| format!("{:013}-relay{i:04}", now - 5000 + i))
        .collect();
    let own = format!("{:013}-own", now - 1);
    let mut items: Vec<(&str, &str, usize)> = relay
        .iter()
        .map(|name| (name.as_str(), "x@c.test", 1100))
        .collect();
    items.push((&own, "a1@a.test", 100));
    let (root, names) = spool("behind", &items);
    // The database exists once the station has run; then the samples.
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port);
    let _ = first_offer(&tnc, &names, &s);
    drop(s);
    fast_samples(&root, now);

    let tnc = fake_tnc();
    let s = spawn_with(&root, tnc.port, &[TIER_0]);
    assert_eq!(
        first_offer(&tnc, &names, &s),
        vec![own.clone()],
        "{}",
        s.log()
    );
    assert!(
        s.wait_log("band 2 offers 1 of 1002 queued", Duration::from_secs(10)),
        "{}",
        s.log()
    );
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

/// Station #868 with #817: the relay lock filters first, then the tier.
/// On a route measured at Tier 0, a small carried item is one the tier
/// lets go, but with the lock on and nobody aboard it waits for a tap, so
/// it places no call.
#[test]
fn what_the_relay_lock_holds_places_no_call_even_when_the_tier_admits_it() {
    let now = now_ms();
    let small = format!("{:013}-small", now - 1);
    let (root, _names) = spool("lock-and-tier", &[(&small, "x@c.test", 100)]);
    // The database exists once the station has run; then the samples.
    let tnc = fake_tnc();
    let s = spawn_with(&root, tnc.port, &[("OCEANMAIL_RELAY_LOCK", "off")]);
    assert!(
        s.wait_log("route admission: on", Duration::from_secs(10)),
        "{}",
        s.log()
    );
    drop(s);
    fast_samples(&root, now);

    let tnc = fake_tnc();
    let s = spawn_with(&root, tnc.port, &[TIER_0, ("OCEANMAIL_RELAY_LOCK", "on")]);
    assert!(
        s.wait_log("relay lock: on (", Duration::from_secs(10)),
        "{}",
        s.log()
    );
    assert_eq!(
        tnc.connects_within(Duration::from_secs(5)),
        0,
        "{}",
        s.log()
    );
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}
