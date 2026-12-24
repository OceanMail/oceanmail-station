//! Station #278 / #340, ADR-026 §4: `oceanmail-ocp station` (the packaged
//! mail path) starts outside lab mode only with `--peer-auth require`; with
//! `OCEANMAIL_LAB_MODE=1` `off`, `prefer` and `require` all start. Real
//! process, pointed at a TNC port nobody listens on (it keeps retrying).
mod support;

use std::{
    thread::sleep,
    time::{Duration, Instant},
};

use support::{free_port, Spawn, Station};

/// `station` with `policy` (`None`: no `--peer-auth`, the default) and
/// `lab` as `OCEANMAIL_LAB_MODE` (`None`: unset). It owns its spool root.
fn spawn(policy: Option<&str>, lab: Option<&str>) -> Station {
    let root = std::env::temp_dir().join(format!(
        "oceanmail-ocp-station-auth-{}",
        uuid::Uuid::new_v4()
    ));
    let mut cmd = Spawn::new(&root, free_port())
        .args(["--poll-s", "3600", "--pull-s", "0", "--stop-grace-s", "1"])
        .args(["--sendmail", "/bin/false"]);
    if let Some(p) = policy {
        cmd = cmd.args(["--peer-auth", p]);
    }
    cmd = cmd.env_remove("OCEANMAIL_LAB_MODE");
    if let Some(l) = lab {
        cmd = cmd.env("OCEANMAIL_LAB_MODE", l);
    }
    cmd.owns_root(&root).spawn()
}

/// The whole stderr of a station that has exited.
fn stderr_of(s: &mut Station) -> String {
    s.wait_exit(Duration::from_secs(5)).2
}

/// Starts: still running after a second, with the spool made (work began).
fn assert_starts(policy: Option<&str>, lab: Option<&str>) {
    let mut s = spawn(policy, lab);
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        if let Some(status) = s.child.try_wait().unwrap() {
            let err = stderr_of(&mut s);
            panic!("{policy:?} lab {lab:?}: exited ({status}) instead of starting: {err}");
        }
        sleep(Duration::from_millis(25));
    }
    assert!(
        s.root().join("out").is_dir(),
        "{policy:?} lab {lab:?}: running but the spool was not made"
    );
}

/// Refuses: exits non-zero before touching the spool, naming the policy.
fn assert_refused(policy: Option<&str>, lab: Option<&str>, shown: &str) {
    let mut s = spawn(policy, lab);
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = s.child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "{policy:?} lab {lab:?}: was accepted"
        );
        sleep(Duration::from_millis(25));
    };
    assert!(
        !status.success(),
        "{policy:?} lab {lab:?}: must fail start-up"
    );
    let err = stderr_of(&mut s);
    assert!(err.contains(shown), "{policy:?} lab {lab:?}: {err}");
    assert!(
        !s.root().exists(),
        "{policy:?} lab {lab:?}: refused after making the spool"
    );
}

#[test]
fn outside_lab_mode_only_require_starts_station() {
    let why = |p: &str| format!("--peer-auth {p}: outside lab mode the Station needs require");
    // The command-line default is `prefer`.
    assert_refused(None, None, &why("prefer"));
    assert_refused(Some("off"), None, &why("off"));
    assert_refused(Some("prefer"), None, &why("prefer"));
    assert_starts(Some("require"), None);
}

#[test]
fn in_lab_mode_every_peer_auth_policy_starts_station() {
    for p in ["off", "prefer", "require"] {
        assert_starts(Some(p), Some("1"));
    }
    assert_starts(None, Some("1"));
}

#[test]
fn a_lab_mode_other_than_1_is_a_start_up_error() {
    // Not a guess either way, even with `require`.
    for v in ["0", "yes"] {
        assert_refused(
            Some("require"),
            Some(v),
            "OCEANMAIL_LAB_MODE must be 1 or unset",
        );
    }
}
