//! `oceanmail-ocp station --state-db` picks the items a placed call offers
//! with Band 2 fairness (station #645, slice 3 of #21): each queued item's
//! scope is its sender's account, the charges are saved in the state
//! database, and a restart keeps them. Real process against a fake Mercury
//! TNC on loopback (control port P, data port P+1) that connects every
//! call, reads the caller's HELLO and OFFER, and hangs up. No modem, no
//! radio: INTEGRATION evidence, not RF.
mod support;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use oceanmail_ocp::wire;
use support::{FakeTnc, OnConnect, Spawn, Station};

/// Fake TNC: every `CONNECT` gets `CONNECTED`; the caller's OFFER is read
/// from the data port and its fingerprints passed to the test, then the
/// link is dropped (`DISCONNECTED`), so the items stay queued.
fn fake_tnc() -> FakeTnc {
    FakeTnc::setup().on_connect(OnConnect::ReadOffer).start()
}

/// A spool whose queue for `peerb` holds one item per `(name, sender)`,
/// each to `b@b.test`. Returns the root and each item's name by its
/// fingerprint.
fn spool(tag: &str, items: &[(&str, &str)]) -> (PathBuf, HashMap<wire::Fingerprint, String>) {
    let root =
        std::env::temp_dir().join(format!("oceanmail-ocp-band2-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("out").join("peerb")).unwrap();
    let names = items
        .iter()
        .map(|(name, sender)| {
            (
                wire::fingerprint(&queue(&root, name, sender)),
                name.to_string(),
            )
        })
        .collect();
    (root, names)
}

/// Queue one item for `peerb` from `sender`; its bytes.
fn queue(root: &Path, name: &str, sender: &str) -> Vec<u8> {
    let item = format!("OCEANMAIL-MAIL 1\nfrom {sender}\nrcpt b@b.test\n\nmessage {name}\n");
    std::fs::write(root.join("out").join("peerb").join(name), &item).unwrap();
    item.into_bytes()
}

/// `station` with `--state-db`, `a.test` as its local domain, a poll every
/// second and a 1 s route backoff, so a dropped call is retried soon. Band 2
/// estimates at 8 bit/s: an item of about 55 bytes costs about 55 s, so a
/// charge outlasts the test's few seconds of decay. `max_turns` items per
/// call at most.
fn spawn(root: &Path, port: u16, max_turns: u32) -> Station {
    Spawn::new(root, port)
        .args(["--poll-s", "1", "--pull-s", "0", "--connect-attempts", "1"])
        .args(["--stop-grace-s", "1", "--sendmail", "/bin/false"])
        .args(["--local-domains", "a.test"])
        .arg("--state-db")
        .arg(root.join("station.db"))
        .env_remove("OCEANMAIL_LEASE_SECS")
        .env_remove("OCEANMAIL_LEASE_CONTROL_CAP_SECS")
        .env_remove("OCEANMAIL_LEASE_TEARDOWN_RESERVE_SECS")
        .env_remove("OCEANMAIL_BAND2_LOCAL_WEIGHT")
        .env_remove("OCEANMAIL_BAND2_RELAY_WEIGHT")
        .env("OCEANMAIL_ROUTE_BACKOFF_BASE_SECS", "1")
        .env("OCEANMAIL_ROUTE_BACKOFF_CAP_SECS", "1")
        .env("OCEANMAIL_BAND2_ESTIMATE_BPS", "8")
        .env("OCEANMAIL_BAND2_MAX_TURNS", &max_turns.to_string())
        // Station #817: with no throughput sample the route's tier is
        // unknown and applied as survival, which multiplies each item's
        // cost. These tests are about fairness, so the tier costs are flat.
        .env("OCEANMAIL_TIER_PAYLOAD_PCT", "100,100,100,100,100")
        .env("OCEANMAIL_TIER_RELAY_PCT", "100,100,100,100,100")
        .spawn()
}

/// The names of the items in the first OFFER within 15 s, in offer order.
fn first_offer(
    offers: &mpsc::Receiver<Vec<wire::Fingerprint>>,
    names: &HashMap<wire::Fingerprint, String>,
    s: &Station,
) -> Vec<String> {
    let fps = offers
        .recv_timeout(Duration::from_secs(15))
        .unwrap_or_else(|_| panic!("no OFFER\n{}", s.log()));
    fps.iter()
        .map(|fp| names.get(fp).cloned().unwrap_or_else(|| "?".into()))
        .collect()
}

/// `(identity, usage_nanos)` per Band 2 scope in the state database.
fn charges(db: &Path) -> Vec<(String, String)> {
    let c = rusqlite::Connection::open(db).unwrap();
    let mut stmt = c
        .prepare(
            "SELECT scope_identity, usage_nanos FROM scheduler_fairness_usage \
             ORDER BY scope_identity",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    rows
}

/// Two accounts with a backlog share one call: the older account's mail
/// does not go first in a block, as it would oldest first.
#[test]
fn two_accounts_with_backlog_share_a_call() {
    let (root, names) = spool(
        "share",
        &[
            ("1000000000001-a1", "a1@a.test"),
            ("1000000000002-a1", "a1@a.test"),
            ("1000000000003-a1", "a1@a.test"),
            ("1000000000004-a2", "a2@a.test"),
            ("1000000000005-a2", "A2@a.test"),
            ("1000000000006-a2", "a2@a.test"),
        ],
    );
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port, 4);
    let offered = first_offer(&tnc.offers, &names, &s);
    // Equal usage at first: a1 goes first (the tie-break), then each turn
    // goes to the account with less airtime charged. Oldest first would be
    // a1, a1, a1, a2.
    assert_eq!(
        offered,
        [
            "1000000000001-a1",
            "1000000000004-a2",
            "1000000000002-a1",
            "1000000000005-a2"
        ],
        "{}",
        s.log()
    );
    for want in [
        "band 2 selection: on, up to 4 item(s) per call, 30s teardown reserve",
        "call peerb: band 2 offers 4 of 6 queued",
    ] {
        // The station writes a line before the reader thread takes it from
        // the pipe (B1 on #737): wait for it.
        assert!(s.wait_log(want, Duration::from_secs(10)), "{}", s.log());
    }
    drop(s);
    // Both accounts were charged, in the state database, one scope each
    // however the address was spelt.
    let charged = charges(&root.join("station.db"));
    let ids: Vec<&str> = charged.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["a1@a.test", "a2@a.test"], "{charged:?}");
    // Nothing was sent: every item is still queued.
    assert_eq!(
        std::fs::read_dir(root.join("out").join("peerb"))
            .unwrap()
            .filter(|e| !e
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with('.'))
            .count(),
        6
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The charges are saved: after a restart, the account served last time
/// waits for the one that was not, though its mail is older.
#[test]
fn a_restart_keeps_the_charges() {
    let (root, names) = spool(
        "restart",
        &[
            ("1000000000001-a1", "a1@a.test"),
            ("1000000000002-a1", "a1@a.test"),
            ("1000000000003-a2", "a2@a.test"),
        ],
    );
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port, 1);
    assert_eq!(
        first_offer(&tnc.offers, &names, &s),
        ["1000000000001-a1"],
        "{}",
        s.log()
    );
    drop(s);
    assert!(
        charges(&root.join("station.db"))
            .iter()
            .any(|(id, _)| id == "a1@a.test"),
        "a1's charge is saved"
    );

    // A new process on the same database. A fresh ledger would tie and
    // serve a1 again (its mail is oldest); the kept charge serves a2.
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port, 1);
    let offered = first_offer(&tnc.offers, &names, &s);
    assert_eq!(offered, ["1000000000003-a2"], "{}", s.log());
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}
