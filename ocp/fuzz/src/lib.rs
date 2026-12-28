// SPDX-License-Identifier: AGPL-3.0-only
//! Shared helpers for the OCP fuzz targets (station #119).

use oceanmail_ocp::wire::{self, ReadError, Reader};
use std::sync::OnceLock;

/// One current-thread runtime per fuzz process, with time enabled for the
/// session guards.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("tokio runtime")
    })
}

/// Every complete frame in `bytes`, in order, stopping at end of stream or
/// at the first frame error.
pub async fn frames(mut bytes: &[u8]) -> (Vec<(u8, Vec<u8>)>, Option<ReadError>) {
    let mut out = Vec::new();
    loop {
        match wire::read_frame(&mut bytes).await {
            Ok(Some(f)) => out.push(f),
            Ok(None) => return (out, None),
            Err(e) => return (out, Some(e)),
        }
    }
}

/// The body of one framed message made by an `encode_*` function.
pub fn body_of(framed: &[u8]) -> &[u8] {
    let mut r = Reader::new(&framed[1..]);
    let n = r.varint().expect("encoder wrote a length") as usize;
    let body = r.raw(n).expect("encoder wrote the body");
    r.finish().expect("encoder wrote one frame");
    body
}

/// A fresh, empty item store for one fuzz input. The directory is per
/// process and emptied before each input, so inputs cannot affect each
/// other through the disk.
pub fn fresh_store() -> oceanmail_ocp::store::ItemStore {
    static DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
    let dir = DIR.get_or_init(|| {
        std::env::temp_dir().join(format!("ocp-fuzz-store-{}", std::process::id()))
    });
    let _ = std::fs::remove_dir_all(dir);
    oceanmail_ocp::store::ItemStore::open(dir).expect("store dir")
}

/// The one Band 1 item each session side offers back, so the 0.2 two-way
/// paths (WANT for our offer, ITEM out, CUSTODY in) are reachable.
pub fn outbound() -> Vec<oceanmail_ocp::session::OutItem> {
    vec![oceanmail_ocp::session::OutItem {
        data: b"fuzz outbound item".to_vec(),
        band: 1,
        sealed: false,
    }]
}

/// Check the custody rule on a session's report: every CUSTODY 0 (Stored)
/// this side gave is for an item its store holds complete.
pub fn assert_custody_only_for_complete(
    store: &oceanmail_ocp::store::ItemStore,
    given: &[oceanmail_ocp::session::CustodyEvent],
) {
    use oceanmail_ocp::wire::CustodyStatus;
    for ev in given.iter().filter(|e| e.status == CustodyStatus::Stored) {
        let fp = parse_fp(&ev.fp).expect("custody record names a fingerprint");
        assert!(
            store.is_complete(&fp),
            "CUSTODY 0 for incomplete item {}",
            ev.fp
        );
    }
}

fn parse_fp(hex: &str) -> Option<oceanmail_ocp::wire::Fingerprint> {
    let mut fp = [0u8; 16];
    if hex.len() != 32 {
        return None;
    }
    for (i, out) in fp.iter_mut().enumerate() {
        *out = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(fp)
}

/// Fixed lab link keys for the 0.3 targets: (station, secret, public,
/// key id). Throwaway, published here on purpose, and lab-only (`LabKeys`
/// refuses them outside lab mode); each secret is SHA-256 of
/// `oceanmail-ocp fuzz lab key <station>`. Fixed so that a recorded 0.3
/// seed carries the key ids and handshake this process expects, whichever
/// process recorded it (#417 review N2). Never copy these keys to a lab Station:
/// anyone can read the secrets here.
const FIXED_KEYS: [(&str, &str, &str, &str); 2] = [
    (
        "N0",
        "458e16292bfff2779cdb07e1abb54322b9ec6f66eb65fa149b1c1affa43f9de4",
        "5ec1cd33b0a4912ba68eeb712fa40af0c23414854190803283a5359113997506",
        "lab-3dc1bcd856bb54c2",
    ),
    (
        "N1",
        "8b7515dd352a268210dd3182bb545bbca6128c6c0a84d84fa2098a4c97255ac8",
        "56d1a0f09e4b4c581f49aac4d3742e2768bfbd26123f9640c27b973bd048db11",
        "lab-1348f425c049f912",
    ),
];

/// Write [`FIXED_KEYS`] into `dir` in the lab key file format, valid until
/// 2100, secrets mode 0600.
fn write_fixed_keys(dir: &std::path::Path) {
    use std::io::Write;
    std::fs::create_dir_all(dir).expect("lab key dir");
    for (station, secret, public, key_id) in FIXED_KEYS {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        o.open(dir.join(format!("{station}.secret")))
            .and_then(|mut f| {
                write!(
                    f,
                    "oceanmail-ocp lab link secret 1\nstation {station}\nsecret {secret}\n"
                )
            })
            .expect("lab secret");
        std::fs::write(
            dir.join(format!("{station}.pub")),
            format!(
                "oceanmail-ocp lab link key 1\nstation {station}\nkey_id {key_id}\n\
                 public {public}\nnot_after 4102444800\n"
            ),
        )
        .expect("lab pub");
    }
}

/// Lab link keys for N0 (caller) and N1 (responder), each knowing the
/// other's published key (station #335). The keys are [`FIXED_KEYS`],
/// written once per fuzz process to `<temp dir>/ocp-fuzz-keys-<pid>`, so
/// seeds recorded by the `seeds` example (another process) still authenticate.
pub fn lab_keys() -> &'static (
    std::sync::Arc<oceanmail_ocp::keydir::LabKeys>,
    std::sync::Arc<oceanmail_ocp::keydir::LabKeys>,
) {
    use oceanmail_ocp::keydir::{LabKeys, LabMode};
    static KEYS: OnceLock<(std::sync::Arc<LabKeys>, std::sync::Arc<LabKeys>)> = OnceLock::new();
    KEYS.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("ocp-fuzz-keys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_fixed_keys(&dir);
        let now = unix_now();
        let n0 = LabKeys::open(&dir, "N0", LabMode::Lab, now).expect("N0 lab key");
        let n1 = LabKeys::open(&dir, "N1", LabMode::Lab, now).expect("N1 lab key");
        assert_eq!(n0.key_id(), FIXED_KEYS[0].3, "fixed N0 key");
        assert_eq!(n1.key_id(), FIXED_KEYS[1].3, "fixed N1 key");
        (n0, n1)
    })
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 0.3 caller (N0) and responder (N1) configurations over [`lab_keys`].
pub fn auth_configs() -> (
    oceanmail_ocp::session::CallerConfig,
    oceanmail_ocp::session::ResponderConfig,
) {
    let (n0, n1) = lab_keys();
    let mut c = oceanmail_ocp::session::CallerConfig::new("N0", 1, false);
    c.link_keys = Some(n0.clone());
    c.peer = Some("N1".into());
    let mut r = oceanmail_ocp::session::ResponderConfig::new("N1", 1, false);
    r.link_keys = Some(n1.clone());
    (c, r)
}

/// A real 0.3 caller's first flight (HELLO with key id, ephemeral and
/// handshake tag, then OFFER of [`outbound`]) under this process's keys,
/// recorded once. A responder accepts it, so what follows it reaches the
/// tagged-message path.
pub fn first_flight() -> &'static [u8] {
    static FLIGHT: OnceLock<Vec<u8>> = OnceLock::new();
    FLIGHT.get_or_init(|| {
        let (ccfg, _) = auth_configs();
        let mut out = Vec::new();
        let none: &[u8] = &[];
        let _ = runtime().block_on(oceanmail_ocp::session::call_exchange(
            &ccfg,
            &outbound(),
            None,
            oceanmail_ocp::session::LinkSignals::default(),
            none,
            &mut out,
        ));
        out
    })
}

/// The fixed lab encryption secret the `omail_sealed` target opens with,
/// and its seeds are sealed to.
pub fn omail_open_secret() -> [u8; 32] {
    let mut s = [0x5a; 32];
    s[0] = 1;
    s
}

/// The fixed lab signing secret of the `omail_sealed` seeds.
pub fn omail_sign_secret() -> [u8; 32] {
    let mut s = [0xa5; 32];
    s[0] = 2;
    s
}
