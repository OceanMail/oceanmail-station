//! `oceanmail-ocp station --state-db` applies each route's ADR-007
//! capacity tier from its measured throughput (station #817): with no
//! fresh sample the tier is unknown and applied as survival, so another
//! Station's mail waits unless it is small; with fresh fast samples the
//! same queue goes whole. Real process against a fake Mercury TNC on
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
    Spawn::new(root, port)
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
        .env("OCEANMAIL_RELAY_LOCK", "off")
        .env("OCEANMAIL_ROUTE_BACKOFF_BASE_SECS", "1")
        .env("OCEANMAIL_ROUTE_BACKOFF_CAP_SECS", "1")
        .env("OCEANMAIL_TIER_PAYLOAD_PCT", "100,100,100,100,100")
        .env("OCEANMAIL_TIER_RELAY_PCT", "100,100,100,100,100")
        .spawn()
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

    // No sample: the tier is unknown and applied as survival. Our own
    // mail goes, and so do another Station's small and stranded items;
    // its fresh large item waits for a better link.
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port);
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
            .contains("tier unknown, survival applied, 1 relay item(s) wait for a better link"),
        "{}",
        s.log()
    );
    drop(s);

    // Fresh fast samples for the route (Tier 4): the same queue goes whole.
    let db = rusqlite::Connection::open(root.join("station.db")).unwrap();
    let at = i64::try_from(now / 1000).unwrap();
    for seq in 1..=2 {
        db.execute(
            "INSERT INTO ocp_route_throughput \
             (peer, seq, delivered_bytes, elapsed_ms, sampled_at_unix) \
             VALUES ('peerb', ?1, 40000, 10000, ?2)",
            [seq, at],
        )
        .unwrap();
    }
    drop(db);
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

    // The samples go stale (here: removed, as a cleared database): back to
    // survival, never to a fast or free route.
    rusqlite::Connection::open(root.join("station.db"))
        .unwrap()
        .execute("DELETE FROM ocp_route_throughput", [])
        .unwrap();
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port);
    assert_eq!(first_offer(&tnc, &names, &s), want, "{}", s.log());
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}
