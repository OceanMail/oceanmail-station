//! Station #834 (from #810): `oceanmail-ocp station` shows a call it
//! **places** in `state/live-session.json` with `side: "placed"` while the
//! call runs, and removes the file when the call ends. Real process against
//! a fake Mercury TNC on loopback that connects the call, reads the OFFER,
//! holds the link until the test hangs up, then sends `DISCONNECTED`. No
//! modem, no radio: INTEGRATION evidence, not RF.
mod support;

use std::{
    path::Path,
    time::{Duration, Instant},
};

use oceanmail_station::ocp_live_session::{self, LiveState, FILE_NAME};
use support::{FakeTnc, OnConnect, Spawn};

/// The first live state within `limit` that `want` accepts, or the last
/// one seen.
fn wait_for(state: &Path, limit: Duration, want: impl Fn(&LiveState) -> bool) -> LiveState {
    let end = Instant::now() + limit;
    loop {
        let now = ocp_live_session::read(state, oceanmail_station::now_unix()).unwrap();
        if want(&now) || Instant::now() > end {
            return now;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_placed_call_is_shown_only_while_it_runs() {
    let root =
        std::env::temp_dir().join(format!("oceanmail-ocp-live-placed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("out").join("peerb")).unwrap();
    std::fs::write(
        root.join("out").join("peerb").join("1000000000001-a1"),
        "OCEANMAIL-MAIL 1\nfrom a1@a.test\nrcpt b@b.test\n\nmessage\n",
    )
    .unwrap();
    let tnc = FakeTnc::setup()
        .on_connect(OnConnect::ReadOffer)
        .hold_call()
        .start();
    // A long backoff: after the hang-up the item is still queued, and no
    // second call may start while the test looks for the file's removal.
    let s = Spawn::new(&root, tnc.port)
        .args(["--poll-s", "1", "--pull-s", "0", "--connect-attempts", "1"])
        .args(["--stop-grace-s", "1", "--sendmail", "/bin/false"])
        .args(["--local-domains", "a.test"])
        .env("OCEANMAIL_ROUTE_BACKOFF_BASE_SECS", "600")
        .env("OCEANMAIL_ROUTE_BACKOFF_CAP_SECS", "600")
        .spawn();
    let state = root.join("state");

    // The call is up and has offered its item: the Station placed it.
    tnc.offers
        .recv_timeout(Duration::from_secs(15))
        .unwrap_or_else(|_| panic!("no OFFER\n{}", s.log()));
    let shown = wait_for(&state, Duration::from_secs(5), |l| {
        matches!(l, LiveState::Running(_))
    });
    let LiveState::Running(live) = shown else {
        panic!("the placed call is running: {shown:?}\n{}", s.log());
    };
    assert_eq!(live.side, "placed", "{live:?}");
    let text = std::fs::read_to_string(state.join(FILE_NAME)).unwrap();
    assert!(!text.contains("peerb") && !text.contains("testa"), "{text}");

    // The TNC drops the link: the call ends and the file goes with it.
    tnc.hang_up.send(()).unwrap();
    let after = wait_for(&state, Duration::from_secs(10), |l| *l == LiveState::None);
    assert_eq!(after, LiveState::None, "the call ended\n{}", s.log());
    assert!(!state.join("live-session.json.tmp").exists());
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}
