// SPDX-License-Identifier: AGPL-3.0-only
//! Session tests over in-memory byte streams. No Mercury, no network.

use super::session::{
    call, respond, CallerConfig, LinkProgress, LinkSignals, OfferRefused, OutItem, ResponderConfig,
    SessionEnd,
};
use super::store::{temp_dir, ItemStore};
use super::wire::{self, CustodyStatus, Hello, OfferEntry, Range, Version, WantEntry};
use super::{OcpConfig, OcpMode};
use std::{collections::HashMap, path::Path, time::Duration};
use tokio::io::{duplex, split};

fn item(len: usize, seed: u8, band: u8) -> OutItem {
    OutItem {
        data: (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect(),
        band,
        sealed: false,
    }
}

/// Run a caller and a responder against each other over a duplex pipe.
async fn pair(
    ccfg: &CallerConfig,
    items: &[OutItem],
    rcfg: &ResponderConfig,
    store: &ItemStore,
) -> (
    super::session::CallerReport,
    super::session::ResponderReport,
) {
    let (a, b) = duplex(4096);
    let (ar, aw) = split(a);
    let (br, bw) = split(b);
    let (c, r) = tokio::join!(
        call(ccfg, items, LinkSignals::default(), ar, aw),
        respond(rcfg, store, LinkSignals::default(), br, bw)
    );
    (c.expect("items accepted"), r)
}

/// Feed `input` to a responder; return its report and the frames it sent.
async fn responder_on_bytes(
    rcfg: &ResponderConfig,
    store: &ItemStore,
    input: &[u8],
) -> (super::session::ResponderReport, Vec<(u8, Vec<u8>)>) {
    let mut out: Vec<u8> = Vec::new();
    let rep = respond(rcfg, store, LinkSignals::default(), input, &mut out).await;
    (rep, frames(&out).await)
}

async fn caller_on_bytes(
    ccfg: &CallerConfig,
    items: &[OutItem],
    input: &[u8],
) -> (super::session::CallerReport, Vec<(u8, Vec<u8>)>) {
    let mut out: Vec<u8> = Vec::new();
    let rep = call(ccfg, items, LinkSignals::default(), input, &mut out)
        .await
        .unwrap();
    (rep, frames(&out).await)
}

async fn frames(mut b: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut v = Vec::new();
    while let Some(f) = wire::read_frame(&mut b).await.unwrap() {
        v.push(f);
    }
    v
}

fn hello(station: &str, band: u8, sealing: bool) -> Vec<u8> {
    Hello {
        versions: wire::SUPPORTED_VERSIONS.to_vec(),
        caps: vec![],
        station: station.into(),
        band,
        sealing,
    }
    .encode()
}

fn last_error(frames: &[(u8, Vec<u8>)]) -> Option<u8> {
    frames
        .iter()
        .rev()
        .find(|(t, _)| *t == wire::ERROR)
        .map(|(_, b)| b[0])
}

fn cleanup(p: &Path) {
    let _ = std::fs::remove_dir_all(p);
}

// --- full sessions -------------------------------------------------------------------

#[tokio::test]
async fn transfer_then_repeat_custody() {
    let dir = temp_dir("sess");
    let store = ItemStore::open(&dir).unwrap();
    let items = vec![item(0, 1, 1), item(5, 2, 1), item(20_000, 3, 1)];
    let ccfg = CallerConfig::new("N0", 1, false);
    let rcfg = ResponderConfig::new("N1", 1, false);

    let (c, r) = pair(&ccfg, &items, &rcfg, &store).await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(r.end, SessionEnd::Complete);
    assert!(c.all_stored(), "{:?}", c.custody);
    assert_eq!(c.version, Some((0, 1)));
    assert_eq!(c.peer_station.as_deref(), Some("N1"));
    assert_eq!(c.item_bytes_sent, 20_005);
    for it in &items {
        let fp = wire::fingerprint(&it.data);
        assert_eq!(store.read_complete(&fp).unwrap(), it.data);
    }

    // Second session: everything is already held, so only custody repeats.
    let (c, r) = pair(&ccfg, &items, &rcfg, &store).await;
    assert!(c.all_stored());
    assert_eq!(c.item_bytes_sent, 0);
    assert_eq!(r.wanted, 0);
    assert!(r.custody_given.iter().all(|e| e.repeat));
    cleanup(&dir);
}

#[tokio::test]
async fn resume_from_partial() {
    let dir = temp_dir("resume");
    let store = ItemStore::open(&dir).unwrap();
    let it = item(30_000, 9, 1);
    let fp = wire::fingerprint(&it.data);
    store.write(&fp, 0, &it.data[..12_345]).unwrap();
    let (c, r) = pair(
        &CallerConfig::new("N0", 1, false),
        std::slice::from_ref(&it),
        &ResponderConfig::new("N1", 1, false),
        &store,
    )
    .await;
    assert!(c.all_stored());
    assert_eq!(c.item_bytes_sent, 30_000 - 12_345);
    assert_eq!(r.end, SessionEnd::Complete);
    assert_eq!(store.read_complete(&fp).unwrap(), it.data);
    cleanup(&dir);
}

#[tokio::test]
async fn late_verify_of_complete_partial() {
    let dir = temp_dir("late");
    let store = ItemStore::open(&dir).unwrap();
    let it = item(1000, 4, 1);
    let fp = wire::fingerprint(&it.data);
    store.write(&fp, 0, &it.data).unwrap();
    let (c, r) = pair(
        &CallerConfig::new("N0", 1, false),
        std::slice::from_ref(&it),
        &ResponderConfig::new("N1", 1, false),
        &store,
    )
    .await;
    assert!(c.all_stored());
    assert_eq!(c.item_bytes_sent, 0);
    assert_eq!(r.wanted, 0);
    cleanup(&dir);
}

#[tokio::test]
async fn corrupt_partial_is_discarded_and_rewanted() {
    let dir = temp_dir("corrupt");
    let store = ItemStore::open(&dir).unwrap();
    let it = item(1000, 4, 1);
    let fp = wire::fingerprint(&it.data);
    store.write(&fp, 0, &[0u8; 1000]).unwrap();
    let (c, _) = pair(
        &CallerConfig::new("N0", 1, false),
        std::slice::from_ref(&it),
        &ResponderConfig::new("N1", 1, false),
        &store,
    )
    .await;
    assert!(c.all_stored());
    assert_eq!(c.item_bytes_sent, 1000);
    cleanup(&dir);
}

#[tokio::test]
async fn duplicate_fingerprints_share_one_transfer() {
    let dir = temp_dir("dup");
    let store = ItemStore::open(&dir).unwrap();
    let a = item(9000, 5, 1);
    let items = vec![a.clone(), item(10, 6, 1), a];
    let (c, r) = pair(
        &CallerConfig::new("N0", 1, false),
        &items,
        &ResponderConfig::new("N1", 1, false),
        &store,
    )
    .await;
    assert!(c.all_stored(), "{:?}", c.custody);
    assert_eq!(c.item_bytes_sent, 9010);
    assert_eq!(r.wanted, 2);
    cleanup(&dir);
}

#[tokio::test]
async fn link_closed_mid_item_keeps_partial() {
    let dir = temp_dir("cut");
    let store = ItemStore::open(&dir).unwrap();
    let it = item(20_000, 7, 1);
    let e = it.entry();
    let mut input = hello("N0", 1, false);
    input.extend(wire::encode_offer(std::slice::from_ref(&e)));
    input.extend(wire::encode_item(0, 0, &it.data[..8192]));
    // then the link drops: half a frame and EOF
    input.extend(&wire::encode_item(0, 8192, &it.data[8192..16384])[..100]);
    let rcfg = ResponderConfig::new("N1", 1, false);
    let (rep, out) = responder_on_bytes(&rcfg, &store, &input).await;
    assert_eq!(rep.end, SessionEnd::LinkClosed { phase: "items" });
    assert_eq!(store.have(&e.fp), 8192);
    // responder answered HELLO + WANT from 0
    assert_eq!(out[0].0, wire::HELLO);
    assert_eq!(
        wire::decode_want(&out[1].1).unwrap(),
        vec![WantEntry {
            index: 0,
            ranges: vec![Range {
                start: 0,
                length: 0
            }]
        }]
    );

    // next session resumes at 8192
    let (c, _) = pair(
        &CallerConfig::new("N0", 1, false),
        std::slice::from_ref(&it),
        &rcfg,
        &store,
    )
    .await;
    assert!(c.all_stored());
    assert_eq!(c.item_bytes_sent, 20_000 - 8192);
    cleanup(&dir);
}

// --- negotiation ---------------------------------------------------------------------

#[tokio::test]
async fn version_and_sealing_mismatch() {
    let dir = temp_dir("neg");
    let store = ItemStore::open(&dir).unwrap();
    let items = vec![item(10, 1, 1)];

    let mut ccfg = CallerConfig::new("N0", 1, false);
    ccfg.versions = vec![Version { major: 9, minor: 9 }];
    let (c, r) = pair(&ccfg, &items, &ResponderConfig::new("N1", 1, false), &store).await;
    assert!(matches!(r.end, SessionEnd::SentError { code: 1, .. }));
    assert!(matches!(c.end, SessionEnd::PeerError { code: 1, .. }));
    assert_eq!(c.custody, vec![None]);

    let (c, r) = pair(
        &CallerConfig::new("N0", 1, true),
        &items,
        &ResponderConfig::new("N1", 1, false),
        &store,
    )
    .await;
    assert!(matches!(r.end, SessionEnd::SentError { code: 2, .. }));
    assert!(matches!(c.end, SessionEnd::PeerError { code: 2, .. }));
    cleanup(&dir);
}

#[tokio::test]
async fn highest_common_version_wins() {
    let ours = [
        Version { major: 0, minor: 1 },
        Version { major: 0, minor: 2 },
    ];
    let theirs = [
        Version { major: 0, minor: 2 },
        Version { major: 0, minor: 1 },
        Version { major: 1, minor: 0 },
    ];
    assert_eq!(
        wire::common_version(&ours, &theirs),
        Some(Version { major: 0, minor: 2 })
    );
    assert_eq!(wire::common_version(&ours, &[]), None);
}

// --- band refusal (ERROR 3) --------------------------------------------------------------

#[tokio::test]
async fn hello_band_refused() {
    let dir = temp_dir("band");
    let store = ItemStore::open(&dir).unwrap();
    let (c, r) = pair(
        &CallerConfig::new("N0", 2, false),
        &[item(10, 1, 2)],
        &ResponderConfig::new("N1", 1, false),
        &store,
    )
    .await;
    assert!(matches!(r.end, SessionEnd::SentError { code: 3, .. }));
    assert!(matches!(c.end, SessionEnd::PeerError { code: 3, .. }));
    assert_eq!(c.custody, vec![None]);
    cleanup(&dir);
}

#[tokio::test]
async fn offer_band_refused() {
    let dir = temp_dir("band2");
    let store = ItemStore::open(&dir).unwrap();
    // session band 1 accepted, one offered item is band 3
    let mut input = hello("N0", 1, false);
    input.extend(wire::encode_offer(&[
        item(10, 1, 1).entry(),
        item(10, 2, 3).entry(),
    ]));
    let (r, out) = responder_on_bytes(&ResponderConfig::new("N1", 1, false), &store, &input).await;
    assert!(matches!(r.end, SessionEnd::SentError { code: 3, .. }));
    assert_eq!(last_error(&out), Some(3));
    assert_eq!(r.wanted, 0);
    cleanup(&dir);
}

#[tokio::test]
async fn several_accepted_bands() {
    let dir = temp_dir("bands");
    let store = ItemStore::open(&dir).unwrap();
    let mut rcfg = ResponderConfig::new("N1", 1, false);
    rcfg.accepted_bands = [true, true, false, true];
    for band in [0u8, 3] {
        let (c, _) = pair(
            &CallerConfig::new("N0", band, false),
            &[item(10, band, band)],
            &rcfg,
            &store,
        )
        .await;
        assert!(c.all_stored(), "band {band}");
    }
    cleanup(&dir);
}

#[tokio::test]
async fn item_outside_session_band() {
    // caller refuses before sending anything
    let mut out: Vec<u8> = Vec::new();
    let r = call(
        &CallerConfig::new("N0", 1, false),
        &[item(10, 1, 1), item(10, 2, 0)],
        LinkSignals::default(),
        &b""[..],
        &mut out,
    )
    .await;
    assert_eq!(r.unwrap_err(), OfferRefused::NotSessionBand(1));
    assert!(out.is_empty());
    // responder answers a mixed OFFER with ERROR 3, even for accepted bands
    let dir = temp_dir("mixed");
    let store = ItemStore::open(&dir).unwrap();
    let mut rcfg = ResponderConfig::new("N1", 1, false);
    rcfg.accepted_bands = [true; 4];
    let mut input = hello("N0", 1, false);
    input.extend(wire::encode_offer(&[
        item(10, 1, 1).entry(),
        item(10, 2, 0).entry(),
    ]));
    let (rep, out) = responder_on_bytes(&rcfg, &store, &input).await;
    assert!(matches!(rep.end, SessionEnd::SentError { code: 3, .. }));
    assert_eq!(last_error(&out), Some(3));
    cleanup(&dir);
}

// --- sealing rule (ADR-014 rule 4) -------------------------------------------------------

#[tokio::test]
async fn caller_refuses_unsealed_band2_in_sealing_deployment() {
    let ccfg = CallerConfig::new("N0", 2, true);
    let mut out: Vec<u8> = Vec::new();
    let r = call(
        &ccfg,
        &[item(10, 1, 2)],
        LinkSignals::default(),
        &b""[..],
        &mut out,
    )
    .await;
    assert_eq!(r.unwrap_err(), OfferRefused::UnsealedPersonalBand(0));
    assert!(out.is_empty(), "nothing goes on the link");
    // sealed is fine; unsealed Band 2 in a non-sealing deployment is fine
    let mut sealed = item(10, 1, 2);
    sealed.sealed = true;
    assert!(super::session::check_items(&ccfg, &[sealed]).is_ok());
    assert!(
        super::session::check_items(&CallerConfig::new("N0", 2, false), &[item(10, 1, 2)]).is_ok()
    );
}

#[tokio::test]
async fn responder_refuses_unsealed_band2_item() {
    let dir = temp_dir("seal");
    let store = ItemStore::open(&dir).unwrap();
    let mut rcfg = ResponderConfig::new("N1", 2, true);
    rcfg.accepted_bands = [false, false, true, false];
    let it = item(10, 1, 2);
    let mut input = hello("N0", 2, true);
    input.extend(wire::encode_offer(&[it.entry()]));
    input.extend(wire::encode_empty(wire::END));
    let (rep, out) = responder_on_bytes(&rcfg, &store, &input).await;
    assert_eq!(rep.end, SessionEnd::Complete);
    assert_eq!(out[1].0, wire::CUSTODY);
    assert_eq!(
        wire::decode_custody(&out[1].1).unwrap(),
        vec![(0, CustodyStatus::Refused)]
    );
    assert_eq!(wire::decode_want(&out[2].1).unwrap(), vec![]);
    cleanup(&dir);
}

// --- bounds checks on the responder (ERROR 4) ----------------------------------------------

async fn responder_error_for(tail: Vec<u8>) -> (SessionEnd, Option<u8>) {
    let dir = temp_dir("bounds");
    let store = ItemStore::open(&dir).unwrap();
    let it = item(100, 1, 1);
    let mut input = hello("N0", 1, false);
    input.extend(wire::encode_offer(&[it.entry()]));
    input.extend(tail);
    let (rep, out) =
        responder_on_bytes(&ResponderConfig::new("N1", 1, false), &store, &input).await;
    cleanup(&dir);
    (rep.end, last_error(&out))
}

#[tokio::test]
async fn responder_bounds() {
    let data = item(100, 1, 1).data;
    // index beyond the OFFER
    let (end, code) = responder_error_for(wire::encode_item(1, 0, &data[..10])).await;
    assert!(matches!(end, SessionEnd::SentError { code: 4, .. }));
    assert_eq!(code, Some(4));
    // huge index
    let (_, code) = responder_error_for(wire::encode_item(u64::MAX, 0, &data[..10])).await;
    assert_eq!(code, Some(4));
    // offset not where the item stands
    let (_, code) = responder_error_for(wire::encode_item(0, 5, &data[5..10])).await;
    assert_eq!(code, Some(4));
    // bytes past the item size
    let mut long = data.clone();
    long.push(0);
    let (_, code) = responder_error_for(wire::encode_item(0, 0, &long)).await;
    assert_eq!(code, Some(4));
    // offset overflow
    let (_, code) = responder_error_for(wire::encode_item(0, u64::MAX, &data[..1])).await;
    assert_eq!(code, Some(4));
    // unknown message type
    let (_, code) = responder_error_for(wire::frame(0x09, b"")).await;
    assert_eq!(code, Some(4));
    // a WANT where ITEMs belong
    let (_, code) = responder_error_for(wire::encode_want(&[])).await;
    assert_eq!(code, Some(4));
    // oversized frame length
    let mut big = vec![wire::ITEM];
    wire::put_varint(&mut big, (wire::MAX_BODY as u64) + 1);
    let (_, code) = responder_error_for(big).await;
    assert_eq!(code, Some(4));
}

#[tokio::test]
async fn responder_rejects_bad_opening() {
    let dir = temp_dir("open");
    let store = ItemStore::open(&dir).unwrap();
    let rcfg = ResponderConfig::new("N1", 1, false);
    // OFFER before HELLO
    let (rep, out) = responder_on_bytes(&rcfg, &store, &wire::encode_offer(&[])).await;
    assert!(matches!(rep.end, SessionEnd::SentError { code: 4, .. }));
    assert_eq!(last_error(&out), Some(4));
    // bad magic
    let mut h = hello("N0", 1, false);
    h[2] = b'X';
    let (_, out) = responder_on_bytes(&rcfg, &store, &h).await;
    assert_eq!(last_error(&out), Some(4));
    // malformed OFFER (trailing byte)
    let mut input = hello("N0", 1, false);
    input.extend(wire::frame(wire::OFFER, &[0, 0]));
    let (_, out) = responder_on_bytes(&rcfg, &store, &input).await;
    assert_eq!(last_error(&out), Some(4));
    // empty input: link closed before hello, nothing sent
    let (rep, out) = responder_on_bytes(&rcfg, &store, &[]).await;
    assert_eq!(rep.end, SessionEnd::LinkClosed { phase: "hello" });
    assert!(out.is_empty());
    cleanup(&dir);
}

#[tokio::test]
async fn responder_answers_python_shaped_session_bytes() {
    // Exactly the bytes the Python prototype's caller sends for one item.
    let dir = temp_dir("pyshape");
    let store = ItemStore::open(&dir).unwrap();
    let data = b"hello world";
    let fp = wire::fingerprint(data);
    let mut input = hello("N0", 1, false);
    input.extend(wire::encode_offer(&[OfferEntry {
        fp,
        size: 11,
        band: 1,
        flags: 0,
    }]));
    input.extend(wire::encode_item(0, 0, data));
    input.extend(wire::encode_empty(wire::END));
    input.extend(wire::encode_empty(wire::BYE));
    let (rep, out) =
        responder_on_bytes(&ResponderConfig::new("N1", 1, false), &store, &input).await;
    assert_eq!(rep.end, SessionEnd::Complete);
    let types: Vec<u8> = out.iter().map(|f| f.0).collect();
    assert_eq!(types, vec![wire::HELLO, wire::WANT, wire::CUSTODY]);
    assert_eq!(out[2].1, vec![1, 0, 0]);
    assert!(store.is_complete(&fp));
    cleanup(&dir);
}

// --- bounds checks on the caller (ERROR 4) ---------------------------------------------------

async fn caller_error_for(after_hello: Vec<u8>) -> (SessionEnd, Option<u8>, u64) {
    let mut input = hello("N1", 1, false);
    input.extend(after_hello);
    let (rep, out) = caller_on_bytes(
        &CallerConfig::new("N0", 1, false),
        &[item(100, 1, 1)],
        &input,
    )
    .await;
    (rep.end, last_error(&out), rep.item_bytes_sent)
}

fn want(index: u64, start: u64, length: u64) -> Vec<u8> {
    wire::encode_want(&[WantEntry {
        index,
        ranges: vec![Range { start, length }],
    }])
}

#[tokio::test]
async fn caller_bounds() {
    let (end, code, sent) = caller_error_for(want(1, 0, 0)).await;
    assert!(matches!(end, SessionEnd::SentError { code: 4, .. }));
    assert_eq!((code, sent), (Some(4), 0));
    assert_eq!(caller_error_for(want(0, 101, 0)).await.1, Some(4));
    assert_eq!(caller_error_for(want(0, 50, 51)).await.1, Some(4));
    assert_eq!(caller_error_for(want(0, 1, u64::MAX)).await.1, Some(4));
    assert_eq!(caller_error_for(want(u64::MAX, 0, 0)).await.1, Some(4));
    // CUSTODY index out of range before WANT
    assert_eq!(
        caller_error_for(wire::encode_custody(&[(3, CustodyStatus::Stored)]))
            .await
            .1,
        Some(4)
    );
    // unknown type
    assert_eq!(caller_error_for(wire::frame(0x0E, b"")).await.1, Some(4));
    // bounded range is honoured exactly
    let mut tail = want(0, 10, 20);
    tail.extend(wire::encode_custody(&[(0, CustodyStatus::Stored)]));
    let (end, code, sent) = caller_error_for(tail).await;
    assert_eq!((end, code, sent), (SessionEnd::Complete, None, 20));
}

#[tokio::test]
async fn caller_requires_distinct_non_overlapping_wants() {
    let a = Range {
        start: 0,
        length: 8,
    };
    let b = Range {
        start: 4,
        length: 4,
    };
    let request = |ranges| WantEntry { index: 0, ranges };
    for entries in [
        vec![request(vec![a]), request(vec![b])],
        vec![request(vec![a, b])],
    ] {
        let (_, code, bytes) = caller_error_for(wire::encode_want(&entries)).await;
        assert_eq!((code, bytes), (Some(4), 0));
    }
}

#[tokio::test]
async fn sealed_band_two_custody_survives_store_reopen_and_relay() {
    let relay_dir = temp_dir("sealed-relay");
    let dest_dir = temp_dir("sealed-dest");
    let mut payload = item(140_000, 17, 2);
    payload.sealed = true;
    let fp = wire::fingerprint(&payload.data);
    let relay = ItemStore::open(&relay_dir).unwrap();
    let (received, _) = pair(
        &CallerConfig::new("N0", 2, true),
        &[payload],
        &ResponderConfig::new("N1", 2, true),
        &relay,
    )
    .await;
    assert!(received.all_stored());
    drop(relay);
    let relay = ItemStore::open(&relay_dir).unwrap();
    let (mut ready, bad) = relay.complete_items().unwrap();
    assert!(bad.is_empty());
    let stored = ready.pop().unwrap();
    assert_eq!((stored.fp, stored.band, stored.sealed), (fp, 2, true));

    let dest = ItemStore::open(&dest_dir).unwrap();
    let (forwarded, _) = pair(
        &CallerConfig::new("N1", 2, true),
        &[OutItem {
            data: stored.data.clone(),
            band: stored.band,
            sealed: stored.sealed,
        }],
        &ResponderConfig::new("N2", 2, true),
        &dest,
    )
    .await;
    assert!(forwarded.all_stored());
    assert_eq!(dest.read_complete(&fp).unwrap(), stored.data);
    assert!(relay.is_complete(&fp));
    cleanup(&relay_dir);
    cleanup(&dest_dir);
}

#[tokio::test]
async fn caller_records_peer_error_and_link_close() {
    let mut input = wire::encode_error(wire::ERR_BAND_REFUSED, "band refused");
    input.extend(b"ignored");
    let (rep, _) =
        caller_on_bytes(&CallerConfig::new("N0", 1, false), &[item(5, 1, 1)], &input).await;
    assert_eq!(
        rep.end,
        SessionEnd::PeerError {
            code: 3,
            reason: "band refused".into()
        }
    );
    // link closes after WANT, before CUSTODY: no custody recorded
    let mut input = hello("N1", 1, false);
    input.extend(want(0, 0, 0));
    let (rep, out) =
        caller_on_bytes(&CallerConfig::new("N0", 1, false), &[item(5, 1, 1)], &input).await;
    assert_eq!(rep.end, SessionEnd::LinkClosed { phase: "custody" });
    assert_eq!(rep.custody, vec![None]);
    let types: Vec<u8> = out.iter().map(|f| f.0).collect();
    assert_eq!(types, vec![wire::HELLO, wire::OFFER, wire::ITEM, wire::END]);
}

// --- guard and link loss --------------------------------------------------------------------

#[tokio::test]
async fn guard_ends_silent_session() {
    let (a, _b) = duplex(1 << 16);
    let (ar, aw) = split(a);
    let mut ccfg = CallerConfig::new("N0", 1, false);
    ccfg.guard = Duration::from_millis(200);
    let t0 = std::time::Instant::now();
    let rep = call(&ccfg, &[item(5, 1, 1)], LinkSignals::default(), ar, aw)
        .await
        .unwrap();
    assert_eq!(rep.end, SessionEnd::GuardTimeout { phase: "hello" });
    assert!(t0.elapsed() >= Duration::from_millis(200));
}

#[tokio::test]
async fn link_progress_holds_the_guard_off() {
    // PR #46 semantics: progress without peer messages keeps the session.
    let (a, _b) = duplex(1 << 16);
    let (ar, aw) = split(a);
    let mut ccfg = CallerConfig::new("N0", 1, false);
    ccfg.guard = Duration::from_millis(300);
    let progress = LinkProgress::new();
    let p2 = progress.clone();
    tokio::spawn(async move {
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            p2.mark();
        }
    });
    let t0 = std::time::Instant::now();
    let rep = call(
        &ccfg,
        &[item(5, 1, 1)],
        LinkSignals {
            progress: Some(progress),
            lost: None,
        },
        ar,
        aw,
    )
    .await
    .unwrap();
    assert!(matches!(rep.end, SessionEnd::GuardTimeout { .. }));
    assert!(
        t0.elapsed() >= Duration::from_millis(1000),
        "guard fired at {:?} despite progress",
        t0.elapsed()
    );
}

#[tokio::test]
async fn link_lost_ends_session() {
    let (a, _b) = duplex(1 << 16);
    let (ar, aw) = split(a);
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        tx.send_replace(true);
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let rep = call(
        &CallerConfig::new("N0", 1, false),
        &[item(5, 1, 1)],
        LinkSignals {
            progress: None,
            lost: Some(rx),
        },
        ar,
        aw,
    )
    .await
    .unwrap();
    assert_eq!(rep.end, SessionEnd::LinkClosed { phase: "hello" });
}

#[tokio::test]
async fn responder_idle_guard() {
    let dir = temp_dir("rguard");
    let store = ItemStore::open(&dir).unwrap();
    let (_a, b) = duplex(1 << 16);
    let (br, bw) = split(b);
    let mut rcfg = ResponderConfig::new("N1", 1, false);
    rcfg.idle_guard = Duration::from_millis(100);
    let rep = respond(&rcfg, &store, LinkSignals::default(), br, bw).await;
    assert_eq!(rep.end, SessionEnd::GuardTimeout { phase: "hello" });
    cleanup(&dir);
}

// --- config switch -----------------------------------------------------------------------------

fn vars(kv: &[(&str, &str)]) -> HashMap<String, String> {
    kv.iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn config_is_off_by_default() {
    let c = OcpConfig::from_vars(&HashMap::new(), Path::new("/var/lib/x")).unwrap();
    assert_eq!(c.mode, OcpMode::Off);
    let c = OcpConfig::from_vars(&vars(&[("OCEANMAIL_OCP", "off")]), Path::new("/x")).unwrap();
    assert_eq!(c.mode, OcpMode::Off);
}

#[test]
fn config_fails_closed() {
    let p = Path::new("/x");
    assert!(OcpConfig::from_vars(&vars(&[("OCEANMAIL_OCP", "yes")]), p).is_err());
    // on, but sealing not stated: refused, never defaulted
    assert!(OcpConfig::from_vars(
        &vars(&[
            ("OCEANMAIL_OCP", "responder"),
            ("OCEANMAIL_OCP_MYCALL", "N1")
        ]),
        p
    )
    .is_err());
    assert!(OcpConfig::from_vars(
        &vars(&[
            ("OCEANMAIL_OCP", "responder"),
            ("OCEANMAIL_OCP_SEALING", "0")
        ]),
        p
    )
    .is_err());
    assert!(OcpConfig::from_vars(&vars(&[("OCEANMAIL_OCP_BAND", "4")]), p).is_err());
    assert!(OcpConfig::from_vars(&vars(&[("OCEANMAIL_OCP_ACCEPT_BANDS", "1,7")]), p).is_err());
}

#[test]
fn config_responder() {
    let c = OcpConfig::from_vars(
        &vars(&[
            ("OCEANMAIL_OCP", "responder"),
            ("OCEANMAIL_OCP_MYCALL", "N1"),
            ("OCEANMAIL_OCP_SEALING", "1"),
            ("OCEANMAIL_OCP_ACCEPT_BANDS", "0, 1,3"),
            ("OCEANMAIL_OCP_TNC_PORT", "9000"),
        ]),
        Path::new("/state"),
    )
    .unwrap();
    assert_eq!(c.mode, OcpMode::Responder);
    assert_eq!(c.accepted_bands, [true, true, false, true]);
    assert!(c.sealing);
    assert_eq!(c.tnc_port, 9000);
    assert_eq!(c.store_dir, Path::new("/state/ocp-store"));
    let r = c.responder_config();
    assert_eq!(r.band, 1);
    assert_eq!(r.accepted_bands, [true, true, false, true]);
}

// --- store size limit ------------------------------------------------------------------------

#[tokio::test]
async fn responder_refuses_items_over_its_size_limit() {
    let dir = temp_dir("maxsize");
    let store = ItemStore::open(&dir).unwrap();
    let mut rcfg = ResponderConfig::new("N1", 1, false);
    rcfg.max_item_bytes = Some(100);
    let items = vec![item(100, 1, 1), item(101, 2, 1)];
    let (c, r) = pair(&CallerConfig::new("N0", 1, false), &items, &rcfg, &store).await;
    assert_eq!(r.end, SessionEnd::Complete);
    assert_eq!(
        c.custody,
        vec![Some(CustodyStatus::Stored), Some(CustodyStatus::Refused)]
    );
    assert_eq!(c.item_bytes_sent, 100);
    assert_eq!(store.have(&wire::fingerprint(&items[1].data)), 0);
    // An item already held complete still gets custody after the limit drops.
    rcfg.max_item_bytes = Some(10);
    let (c, _) = pair(
        &CallerConfig::new("N0", 1, false),
        &items[..1],
        &rcfg,
        &store,
    )
    .await;
    assert_eq!(c.custody, vec![Some(CustodyStatus::Stored)]);
    assert_eq!(c.item_bytes_sent, 0);
    cleanup(&dir);
}

#[test]
fn config_max_item_bytes() {
    let mut v = HashMap::new();
    v.insert("OCEANMAIL_OCP".to_string(), "responder".to_string());
    v.insert("OCEANMAIL_OCP_MYCALL".to_string(), "N1".to_string());
    v.insert("OCEANMAIL_OCP_SEALING".to_string(), "0".to_string());
    let c = OcpConfig::from_vars(&v, Path::new("/x")).unwrap();
    assert_eq!(c.max_item_bytes, None);
    v.insert(
        "OCEANMAIL_OCP_MAX_ITEM_BYTES".to_string(),
        "65536".to_string(),
    );
    let c = OcpConfig::from_vars(&v, Path::new("/x")).unwrap();
    assert_eq!(c.responder_config().max_item_bytes, Some(65536));
    for bad in ["0", "-1", "lots"] {
        v.insert("OCEANMAIL_OCP_MAX_ITEM_BYTES".to_string(), bad.to_string());
        assert!(OcpConfig::from_vars(&v, Path::new("/x")).is_err(), "{bad}");
    }
}
