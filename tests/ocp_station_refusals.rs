//! Gate CMP-5 at I level (station #730): two `oceanmail-ocp station`
//! processes exchange mail over a fake Mercury pair on loopback. The sender
//! queues one readable item and three unreadable ones: an unknown
//! `OCEANMAIL-MAIL` version, a bad header line, and a version 2 body that is
//! not xz. The receiver refuses each unreadable item on the link (station
//! #270): CUSTODY 2, one `inbound-refused.jsonl` record with the reason, and
//! no hand-off to Postfix. The readable item gets CUSTODY 0 and is handed
//! over. The sender records the refusals, keeps the refused items queued and
//! offers them again on its next call, as `docs/OCP_RUST.md` says.
//! No modem, no radio: INTEGRATION evidence only.
mod support;

use std::{
    fs,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use support::{mercury_pair, Spawn, Station};

/// The spool and its record files of a Station from [`spawn`].
trait Spooled {
    fn spool(&self) -> PathBuf;
    fn records(&self, name: &str) -> Vec<serde_json::Value>;
    fn names(&self, dir: &str, peer: &str) -> Vec<String>;
}

impl Spooled for Station {
    fn spool(&self) -> PathBuf {
        self.root().join("spool")
    }

    /// The JSON lines of `state/NAME`.
    fn records(&self, name: &str) -> Vec<serde_json::Value> {
        fs::read_to_string(self.spool().join("state").join(name))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// File names in `spool/DIR/PEER`, without the hidden queue-id files.
    fn names(&self, dir: &str, peer: &str) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(self.spool().join(dir).join(peer))
            .map(|d| {
                d.flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| !n.starts_with('.'))
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }
}

/// `station` as `mycall` with `peer` as its one known peer. `poll_s` sets
/// how often it calls when mail is queued. Peer authentication is off (lab
/// mode), so this tests the item check alone.
fn spawn(tag: &str, mycall: &str, peer: &str, port: u16, poll_s: u32) -> Station {
    let root = std::env::temp_dir().join(format!(
        "oceanmail-ocp-refusals-{tag}-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(root.join("spool").join("out").join(peer)).unwrap();
    // The fake sendmail keeps each message it is handed, numbered.
    let sendmail = root.join("sendmail");
    let handed = root.join("handed");
    fs::create_dir_all(&handed).unwrap();
    fs::write(
        &sendmail,
        format!("#!/bin/sh\ncat >\"{0}/$$\"\nexit 0\n", handed.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&sendmail, fs::Permissions::from_mode(0o755)).unwrap();
    }
    Spawn::station(&root.join("spool"), mycall, port)
        .args(["--poll-s", &poll_s.to_string(), "--pull-s", "0"])
        .args(["--connect-attempts", "1", "--stop-grace-s", "1"])
        .arg("--sendmail")
        .arg(&sendmail)
        .args(["--peer-auth", "off", "--accept-rcpt-domains", "*"])
        .owns_root(&root)
        .spawn()
}

/// Wait up to 60 s for `done`, then fail with both Stations' logs.
fn wait_for(what: &str, a: &Station, b: &Station, done: impl Fn() -> bool) {
    let t0 = Instant::now();
    while !done() {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "timed out waiting for {what}\n--- sender log\n{}\n--- receiver log\n{}",
            a.log(),
            b.log()
        );
        thread::sleep(Duration::from_millis(200));
    }
}

fn header(magic: &str) -> String {
    format!("{magic}\nfrom skipper@testa.test\nrcpt ann@peerb.test\n\n")
}

#[test]
fn unreadable_items_get_custody_2_and_a_refusal_record_between_two_stations() {
    let [port_a, port_b] = mercury_pair();
    let receiver = spawn("rx", "peerb", "testa", port_b, 3600);
    let sender = spawn("tx", "testa", "peerb", port_a, 1);

    // The queue, oldest first: one readable item, then the three kinds of
    // unreadable item the receiver checks for (station #270).
    let readable = format!("{}Subject: ok\n\nhello\n", header("OCEANMAIL-MAIL 1"));
    let unreadable = [
        (
            "unknown version",
            format!("{}hello\n", header("OCEANMAIL-MAIL 9")),
        ),
        (
            "bad header",
            "OCEANMAIL-MAIL 1\nfrom skipper@testa.test\nbogus line\nrcpt ann@peerb.test\n\nhello\n"
                .to_string(),
        ),
        (
            "bad xz",
            format!("{}this is not an xz stream\n", header("OCEANMAIL-MAIL 2")),
        ),
    ];
    let out = sender.spool().join("out").join("peerb");
    fs::write(out.join("1000-readable"), &readable).unwrap();
    for (n, (_, item)) in unreadable.iter().enumerate() {
        fs::write(out.join(format!("100{}-unreadable", n + 1)), item).unwrap();
    }

    // First call: custody for all four, as the sender records it. The
    // sender calls again a second later, and the record files are
    // append-only, so the first call's records are the first lines: the
    // exact checks below look at those only (#731 review).
    let received = || sender.records("custody-received.jsonl");
    wait_for("custody for all four items", &sender, &receiver, || {
        received().len() >= 4
    });
    let first = received()[..4].to_vec();
    let status = |name: &str| -> Vec<u64> {
        first
            .iter()
            .filter(|r| r["name"] == name)
            .map(|r| r["status"].as_u64().unwrap())
            .collect()
    };
    assert_eq!(status("1000-readable"), [0], "{first:?}");
    for n in 1..=3 {
        assert_eq!(status(&format!("100{n}-unreadable")), [2], "{first:?}");
    }

    // The receiver: one refusal record per unreadable item, with the reason.
    wait_for("three refusal records", &sender, &receiver, || {
        receiver.records("inbound-refused.jsonl").len() >= 3
    });
    let refused = receiver.records("inbound-refused.jsonl")[..3].to_vec();
    let mut fps: Vec<&str> = refused.iter().map(|r| r["fp"].as_str().unwrap()).collect();
    fps.sort_unstable();
    fps.dedup();
    assert_eq!(fps.len(), 3, "one record per refused item: {refused:?}");
    for r in &refused {
        assert_eq!(r["peer"], "testa", "{r}");
        assert_eq!(r["status"], 2, "{r}");
        assert_eq!(r["direction"], "answered", "{r}");
        let reason = r["reason"].as_str().unwrap();
        assert!(reason.starts_with("not a mail item"), "{r}");
    }
    // Its custody records agree: CUSTODY 0 for one item, CUSTODY 2 for three.
    wait_for("four custody records given", &sender, &receiver, || {
        receiver.records("custody-given.jsonl").len() >= 4
    });
    let given = receiver.records("custody-given.jsonl")[..4].to_vec();
    let mut statuses: Vec<u64> = given
        .iter()
        .map(|r| r["status"].as_u64().unwrap())
        .collect();
    statuses.sort_unstable();
    assert_eq!(statuses, [0, 2, 2, 2], "{given:?}");

    // Only the readable item reaches the (fake) sendmail.
    let handed = receiver.root().join("handed");
    wait_for("the readable item handed over", &sender, &receiver, || {
        fs::read_dir(&handed).map(|d| d.count()).unwrap_or(0) >= 1
    });
    thread::sleep(Duration::from_secs(1));
    let messages: Vec<String> = fs::read_dir(&handed)
        .unwrap()
        .flatten()
        .map(|e| fs::read_to_string(e.path()).unwrap())
        .collect();
    assert_eq!(
        messages,
        ["Subject: ok\n\nhello\n"],
        "only the readable item"
    );

    // The sender moved the stored item to sent/ and kept the refused ones.
    assert_eq!(sender.names("sent", "peerb"), ["1000-readable"]);
    assert_eq!(
        sender.names("out", "peerb"),
        ["1001-unreadable", "1002-unreadable", "1003-unreadable"]
    );

    // Its next call offers them again, and they are refused again.
    wait_for(
        "a second call refusing them again",
        &sender,
        &receiver,
        || received().iter().filter(|r| r["status"] == 2).count() >= 6,
    );
    assert_eq!(sender.names("sent", "peerb"), ["1000-readable"]);
    assert_eq!(sender.names("out", "peerb").len(), 3);
    // The receiver writes its refusal records when it finishes the
    // session, which can be after the sender has its statuses: wait.
    wait_for("six refusal records", &sender, &receiver, || {
        receiver.records("inbound-refused.jsonl").len() >= 6
    });
    assert_eq!(
        fs::read_dir(&handed).unwrap().count(),
        1,
        "nothing more handed over"
    );
}
