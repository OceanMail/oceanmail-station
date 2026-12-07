// SPDX-License-Identifier: AGPL-3.0-only
//! Randomised robustness checks: valid sessions with random damage (flipped
//! bytes, truncation, inserted or repeated frames) fed to the responder and
//! the caller. Properties checked on every run:
//!
//! - no panic, and the session ends (inputs are finite, so EOF ends it);
//! - if an ERROR is sent it is the last frame;
//! - the responder reports CUSTODY 0 only for items held complete in the
//!   store, and every complete file in the store verifies against its name;
//! - the caller records custody only for indices in its OFFER.
//!
//! Deterministic: a fixed-seed xorshift generator, no new dependencies.

use super::session::{call, respond, CallerConfig, LinkSignals, OutItem, ResponderConfig};
use super::store::{temp_dir, ItemStore};
use super::wire::{self, CustodyStatus, Hello, Range, WantEntry};
use std::time::Duration;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

fn hello(station: &str, band: u8) -> Vec<u8> {
    Hello {
        versions: wire::SUPPORTED_VERSIONS.to_vec(),
        caps: vec![],
        station: station.into(),
        band,
        sealing: false,
    }
    .encode()
}

/// Split a byte string into frames (type, len, body) where it parses;
/// whatever is left is one trailing raw piece.
fn split_frames(mut b: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let mut r = wire::Reader::new(&b[1..]);
        let Ok(len) = r.varint() else { break };
        let hdr = b.len() - 1 - r.rest().len() + 1;
        let total = hdr + len as usize;
        if total > b.len() {
            break;
        }
        out.push(b[..total].to_vec());
        b = &b[total..];
    }
    if !b.is_empty() {
        out.push(b.to_vec());
    }
    out
}

fn damage(rng: &mut Rng, clean: &[u8]) -> Vec<u8> {
    let mut frames = split_frames(clean);
    match rng.below(6) {
        0 => {
            // flip a few bytes anywhere
            let mut v = clean.to_vec();
            for _ in 0..1 + rng.below(4) {
                let i = rng.below(v.len());
                v[i] ^= 1 << rng.below(8);
            }
            return v;
        }
        1 => {
            // truncate
            let mut v = clean.to_vec();
            v.truncate(rng.below(v.len()));
            return v;
        }
        2 => {
            // insert a random frame
            let t = [1u8, 2, 3, 4, 5, 6, 7, 0x0F, 0x09][rng.below(9)];
            let n = rng.below(40);
            let body = rng.bytes(n);
            let at = rng.below(frames.len() + 1);
            frames.insert(at, wire::frame(t, &body));
        }
        3 => {
            // repeat a frame
            let i = rng.below(frames.len());
            let f = frames[i].clone();
            frames.insert(i + 1, f);
        }
        4 => {
            // drop a frame
            let i = rng.below(frames.len());
            frames.remove(i);
        }
        _ => {
            // swap two frames
            let i = rng.below(frames.len());
            let j = rng.below(frames.len());
            frames.swap(i, j);
        }
    }
    frames.concat()
}

async fn frames(mut b: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut v = Vec::new();
    while let Ok(Some(f)) = wire::read_frame(&mut b).await {
        v.push(f);
    }
    v
}

fn items(rng: &mut Rng) -> Vec<OutItem> {
    (0..1 + rng.below(3))
        .map(|_| {
            let n = [0usize, 1, 10, 300, 9000][rng.below(5)];
            OutItem {
                data: rng.bytes(n),
                band: 1,
                sealed: false,
            }
        })
        .collect()
}

const RUNS: u64 = 1000;

#[tokio::test]
async fn responder_survives_damaged_sessions() {
    let mut rng = Rng(0x0CEA_11A1_5EED_0001);
    let cfg = ResponderConfig::new("N1", 1, false);
    for run in 0..RUNS {
        let its = items(&mut rng);
        let mut clean = hello("N0", 1);
        clean.extend(wire::encode_offer(
            &its.iter().map(OutItem::entry).collect::<Vec<_>>(),
        ));
        for (i, it) in its.iter().enumerate() {
            for (k, c) in it.data.chunks(wire::ITEM_CHUNK).enumerate() {
                clean.extend(wire::encode_item(
                    i as u64,
                    (k * wire::ITEM_CHUNK) as u64,
                    c,
                ));
            }
        }
        clean.extend(wire::encode_empty(wire::END));
        clean.extend(wire::encode_empty(wire::BYE));
        let input = damage(&mut rng, &clean);

        let dir = temp_dir("robust-r");
        let store = ItemStore::open(&dir).unwrap();
        let mut out = Vec::new();
        let rep = tokio::time::timeout(
            Duration::from_secs(10),
            respond(
                &cfg,
                &store,
                LinkSignals::default(),
                input.as_slice(),
                &mut out,
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("run {run}: responder did not end"));
        let sent = frames(&out).await;
        if let Some(pos) = sent.iter().position(|f| f.0 == wire::ERROR) {
            assert_eq!(pos, sent.len() - 1, "run {run}: frames after ERROR");
        }
        for ev in &rep.custody_given {
            if ev.status == CustodyStatus::Stored && ev.size > 0 {
                let fp = super::store::parse_hex_fp(&ev.fp).unwrap();
                assert!(
                    store.is_complete(&fp),
                    "run {run}: custody 0 without a stored item"
                );
            }
        }
        let (_, bad) = store.complete_items().unwrap();
        assert!(
            bad.is_empty(),
            "run {run}: unverified complete file {bad:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn caller_survives_damaged_replies() {
    let mut rng = Rng(0x0CEA_11A1_5EED_0002);
    let cfg = CallerConfig::new("N0", 1, false);
    for run in 0..RUNS {
        let its = items(&mut rng);
        let n = its.len();
        let mut clean = hello("N1", 1);
        let wants: Vec<WantEntry> = (0..n)
            .filter(|i| !its[*i].data.is_empty())
            .map(|i| WantEntry {
                index: i as u64,
                ranges: vec![Range {
                    start: 0,
                    length: 0,
                }],
            })
            .collect();
        clean.extend(wire::encode_want(&wants));
        let recs: Vec<(u64, CustodyStatus)> =
            (0..n as u64).map(|i| (i, CustodyStatus::Stored)).collect();
        clean.extend(wire::encode_custody(&recs));
        let input = damage(&mut rng, &clean);

        let mut out = Vec::new();
        let rep = tokio::time::timeout(
            Duration::from_secs(10),
            call(
                &cfg,
                &its,
                LinkSignals::default(),
                input.as_slice(),
                &mut out,
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("run {run}: caller did not end"))
        .expect("items are valid");
        let sent = frames(&out).await;
        if let Some(pos) = sent.iter().position(|f| f.0 == wire::ERROR) {
            assert_eq!(pos, sent.len() - 1, "run {run}: frames after ERROR");
        }
        assert_eq!(rep.custody.len(), n, "run {run}");
    }
}
