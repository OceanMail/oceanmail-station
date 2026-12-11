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
