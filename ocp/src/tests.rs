// SPDX-License-Identifier: AGPL-3.0-only
//! Session tests over in-memory byte streams. No Mercury, no network.

use super::live::{SessionView, SessionWatch};
use super::session::{
    call, call_exchange, respond, respond_exchange, CallerConfig, Inbox, LinkProgress, LinkSignals,
    OfferRefused, OutItem, ResponderConfig, SessionEnd,
};
use super::store::{temp_dir, ItemStore};
use super::wire::{self, CustodyStatus, Hello, OfferEntry, Range, Version, WantEntry};
use super::{OcpConfig, OcpMode};
use std::{collections::HashMap, path::Path, time::Duration};
use tokio::io::{duplex, split, AsyncReadExt, AsyncWriteExt, DuplexStream};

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

/// A 0.1-only HELLO: the hand-built byte sessions below are 0.1 sessions.
fn hello(station: &str, band: u8, sealing: bool) -> Vec<u8> {
    Hello {
        versions: vec![wire::V0_1],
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
    assert_eq!(c.version, Some((0, 2)));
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
    // Station #788: the same bytes, by item, on both sides.
    let by_fp = std::collections::BTreeMap::from([(fp_hex(&fp), 30_000 - 12_345)]);
    assert_eq!(c.item_bytes_sent_by_fp, by_fp);
    assert_eq!(r.item_bytes_received_by_fp, by_fp);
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
    // Streamed receive: the 94 data bytes of the cut frame (100 bytes less
    // its 6-byte header) are kept too, not only the whole first ITEM.
    assert_eq!(store.have(&e.fp), 8192 + 94);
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
    assert_eq!(c.item_bytes_sent, 20_000 - 8192 - 94);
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
    // an ITEM with no bytes (project #43 rule 6)
    let (_, code) = responder_error_for(wire::encode_item(0, 0, &[])).await;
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
            ..Default::default()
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
            ..Default::default()
        },
        ar,
        aw,
    )
    .await
    .unwrap();
    assert_eq!(rep.end, SessionEnd::LinkClosed { phase: "hello" });
}

/// Station #713: the report carries our TX time from the link's PTT meter,
/// with a keydown still open at the session's end closed there; without a
/// meter it is `None`.
#[tokio::test]
async fn report_carries_tx_time_from_the_ptt_meter() {
    let meter = crate::tnc::PttMeter::new();
    meter.line("PTT ON");
    meter.line("PTT OFF");
    meter.line("PTT ON");
    let (a, _b) = duplex(1 << 16);
    let (ar, aw) = split(a);
    let mut ccfg = CallerConfig::new("N0", 1, false);
    ccfg.guard = Duration::from_millis(300);
    let signals = LinkSignals {
        ptt: Some(meter.clone()),
        ..Default::default()
    };
    let rep = call(&ccfg, &[item(5, 1, 1)], signals, ar, aw)
        .await
        .unwrap();
    assert_eq!(rep.ptt_keydowns, 2);
    let tx = rep.tx_ms.expect("PTT lines seen");
    assert!(
        (300..3000).contains(&tx),
        "open keydown closed at the end: {tx}"
    );
    // The report keeps the count at the session's end; the meter goes on.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(meter.tx_time().tx_ms.unwrap() >= tx + 200);

    let dir = temp_dir("rptt");
    let store = ItemStore::open(&dir).unwrap();
    let (_a, b) = duplex(1 << 16);
    let (br, bw) = split(b);
    let mut rcfg = ResponderConfig::new("N1", 1, false);
    rcfg.idle_guard = Duration::from_millis(100);
    let rep = respond(&rcfg, &store, LinkSignals::default(), br, bw).await;
    assert_eq!((rep.tx_ms, rep.ptt_keydowns), (None, 0));
    let meter = crate::tnc::PttMeter::new();
    meter.line("PTT ON");
    meter.line("PTT OFF");
    let (_a, b) = duplex(1 << 16);
    let (br, bw) = split(b);
    let signals = LinkSignals {
        ptt: Some(meter),
        ..Default::default()
    };
    let rep = respond(&rcfg, &store, signals, br, bw).await;
    assert_eq!(rep.ptt_keydowns, 1);
    assert!(rep.tx_ms.is_some_and(|t| t < 100), "{:?}", rep.tx_ms);
    cleanup(&dir);
}

/// Station #713: a session's report has its own link's figure, closed at
/// that link's DISCONNECTED, even when the next call's ACCEPT and CONNECTED
/// are read before the session reads its meter.
#[tokio::test]
async fn report_keeps_its_link_figure_when_the_next_call_is_read_first() {
    let meter = crate::tnc::PttMeter::new();
    meter.line("PTT ON");
    meter.line("PTT OFF");
    meter.line("CONNECTED TESTB TESTA 2300");
    let m2 = meter.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        for l in [
            "DISCONNECTED",
            "PTT ON",
            "PTT OFF",
            "CONNECTED TESTC TESTA 2300",
        ] {
            m2.line(l);
        }
    });
    let dir = temp_dir("rptt-link");
    let store = ItemStore::open(&dir).unwrap();
    let (_a, b) = duplex(1 << 16);
    let (br, bw) = split(b);
    let mut rcfg = ResponderConfig::new("N1", 1, false);
    rcfg.idle_guard = Duration::from_millis(300);
    let signals = LinkSignals {
        ptt: Some(meter.clone()),
        ..Default::default()
    };
    let rep = respond(&rcfg, &store, signals, br, bw).await;
    assert_eq!(rep.ptt_keydowns, 1, "its own ACCEPT only");
    assert_eq!(meter.tx_time().keydowns, 2, "the meter counted on");
    cleanup(&dir);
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
            ("OCEANMAIL_OCP_PEER_AUTH", "require"),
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

// --- config from the process environment (#222) -----------------------------------------------

/// Serializes every test that reads or writes `OCEANMAIL_OCP*` in the process
/// environment, so parallel tests never see each other's values.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Run `f` with exactly `set` as the process's `OCEANMAIL_OCP*` variables
/// (plus `extra`, which must not start with the prefix), then put the
/// environment back as it was.
fn with_ocp_env<T>(set: &[(&str, &str)], extra: &[(&str, &str)], f: impl FnOnce() -> T) -> T {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    swap_ocp_env(set, extra, f)
}

/// `with_ocp_env` without taking `ENV_LOCK`: the caller holds it.
///
/// Every key it touches is restored to its prior value, or removed if it had
/// none: the `OCEANMAIL_OCP*` keys it clears, and every key in `set` and
/// `extra`. Before station #127 only the prefixed keys were saved, so an
/// inherited value of an `extra` key (or of a `set` key outside the prefix)
/// was lost for later tests. Keys and values need not be Unicode.
fn swap_ocp_env<T>(set: &[(&str, &str)], extra: &[(&str, &str)], f: impl FnOnce() -> T) -> T {
    use std::ffi::OsString;
    let mut touched: Vec<OsString> = std::env::vars_os()
        .map(|(k, _)| k)
        .filter(|k| k.to_str().is_some_and(|k| k.starts_with(super::ENV_MODE)))
        .collect();
    for (k, _) in set.iter().chain(extra) {
        let k = OsString::from(k);
        if !touched.contains(&k) {
            touched.push(k);
        }
    }
    let saved: Vec<(OsString, Option<OsString>)> = touched
        .into_iter()
        .map(|k| {
            let v = std::env::var_os(&k);
            (k, v)
        })
        .collect();
    for (k, v) in &saved {
        if v.is_some() && k.to_str().is_some_and(|k| k.starts_with(super::ENV_MODE)) {
            std::env::remove_var(k);
        }
    }
    for (k, v) in set.iter().chain(extra) {
        std::env::set_var(k, v);
    }
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    for (k, v) in &saved {
        match v {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
    out.unwrap_or_else(|p| std::panic::resume_unwind(p))
}

/// Station #127: values the process already had are back after the helper,
/// for prefixed keys and for `extra` keys alike, and keys it added are gone.
#[test]
fn ocp_env_helper_restores_inherited_values() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let inherited = [
        ("OCEANMAIL_OCP_MYCALL", "INHERITED"),
        ("OCEANMAIL_STORE", "/inherited"),
    ];
    let before: Vec<_> = [
        "OCEANMAIL_OCP_MYCALL",
        "OCEANMAIL_STORE",
        "OCEANMAIL_OC",
        "OCEANMAIL_OCP",
    ]
    .iter()
    .map(|k| (*k, std::env::var_os(k)))
    .collect();
    for (k, v) in inherited {
        std::env::set_var(k, v);
    }
    let seen = swap_ocp_env(
        &[("OCEANMAIL_OCP", "responder")],
        &[("OCEANMAIL_STORE", "/test"), ("OCEANMAIL_OC", "x")],
        || {
            (
                std::env::var("OCEANMAIL_OCP_MYCALL").ok(),
                std::env::var("OCEANMAIL_STORE").unwrap(),
            )
        },
    );
    assert_eq!(
        seen,
        (None, "/test".to_string()),
        "inside: exactly set + extra"
    );
    let after = (
        std::env::var("OCEANMAIL_OCP_MYCALL").ok(),
        std::env::var("OCEANMAIL_STORE").ok(),
        std::env::var_os("OCEANMAIL_OCP"),
        std::env::var_os("OCEANMAIL_OC"),
    );
    let (had_mode, had_oc) = (before[3].1.clone(), before[2].1.clone());
    for (k, v) in before {
        match v {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
    assert_eq!(after.0.as_deref(), Some("INHERITED"));
    assert_eq!(after.1.as_deref(), Some("/inherited"));
    assert_eq!(after.2, had_mode, "a set key goes back to what it was");
    assert_eq!(after.3, had_oc, "an extra key goes back to what it was");
}

#[test]
fn config_from_env_reads_only_ocp_variables() {
    let set = [
        ("OCEANMAIL_OCP", "responder"),
        ("OCEANMAIL_OCP_MYCALL", "N1"),
        ("OCEANMAIL_OCP_SEALING", "1"),
        ("OCEANMAIL_OCP_BAND", "0"),
        ("OCEANMAIL_OCP_ACCEPT_BANDS", "0,3"),
        ("OCEANMAIL_OCP_TNC_PORT", "9100"),
        ("OCEANMAIL_OCP_STORE", "/srv/ocp-store"),
        ("OCEANMAIL_OCP_GUARD_SECONDS", "120"),
        ("OCEANMAIL_OCP_MAX_ITEM_BYTES", "65536"),
        ("OCEANMAIL_OCP_PEER_AUTH", "require"),
    ];
    // Look-alikes outside the prefix: each would change the result (or
    // fail it) if from_env read it.
    let extra = [
        ("X_OCEANMAIL_OCP_BAND", "7"),
        ("OCEANMAIL_OC", "yes"),
        ("OCEANMAIL_STORE", "/elsewhere"),
    ];
    let state = Path::new("/state");
    let from_env = with_ocp_env(&set, &extra, || OcpConfig::from_env(state)).unwrap();
    let from_vars = OcpConfig::from_vars(&vars(&set), state).unwrap();
    assert_eq!(from_env, from_vars);
    assert_eq!(from_env.mode, OcpMode::Responder);
    assert_eq!(from_env.mycall, "N1");
    assert!(from_env.sealing);
    assert_eq!(from_env.band, 0);
    assert_eq!(from_env.accepted_bands, [true, false, false, true]);
    assert_eq!(from_env.tnc_port, 9100);
    assert_eq!(from_env.store_dir, Path::new("/srv/ocp-store"));
    assert_eq!(from_env.guard, Duration::from_secs(120));
    assert_eq!(from_env.max_item_bytes, Some(65536));
    assert_eq!(from_env.peer_auth, PeerAuth::Require);
}

#[test]
fn config_from_env_matches_from_vars_when_off_or_bad() {
    let state = Path::new("/state");
    // Nothing set: off, with the packaged defaults.
    let off = with_ocp_env(&[], &[("OCEANMAIL_OC", "responder")], || {
        OcpConfig::from_env(state)
    })
    .unwrap();
    assert_eq!(off, OcpConfig::from_vars(&HashMap::new(), state).unwrap());
    assert_eq!(off.mode, OcpMode::Off);
    assert_eq!(off.store_dir, Path::new("/state/ocp-store"));
    // A bad value fails closed through from_env with the same error.
    let bad = [("OCEANMAIL_OCP", "yes")];
    let e = with_ocp_env(&bad, &[], || OcpConfig::from_env(state)).unwrap_err();
    assert_eq!(e, OcpConfig::from_vars(&vars(&bad), state).unwrap_err());
}

// --- responder custody log (#222) ---------------------------------------------------------------

fn custody_log_lines(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test]
async fn custody_log_empty_report_writes_nothing() {
    let dir = temp_dir("custody-log-empty");
    let store = ItemStore::open(dir.join("store")).unwrap();
    let (_, rep) = pair(
        &CallerConfig::new("N0", 1, false),
        &[],
        &ResponderConfig::new("N1", 1, false),
        &store,
    )
    .await;
    assert!(rep.custody_given.is_empty());
    let log = dir.join("ocp-custody-given.jsonl");
    super::append_custody_given(&log, &rep).unwrap();
    assert!(!log.exists(), "an empty report must not create the log");
    // An existing log is left byte-for-byte as it was.
    std::fs::write(&log, b"{\"keep\":1}\n").unwrap();
    super::append_custody_given(&log, &rep).unwrap();
    assert_eq!(std::fs::read(&log).unwrap(), b"{\"keep\":1}\n");
}

#[tokio::test]
async fn custody_log_appends_one_line_per_record() {
    let dir = temp_dir("custody-log");
    let store = ItemStore::open(dir.join("store")).unwrap();
    let ccfg = CallerConfig::new("N0", 1, false);
    let rcfg = ResponderConfig::new("N1", 1, false);
    let items = [item(300, 1, 1), item(40, 2, 1)];
    let log = dir.join("ocp-custody-given.jsonl");

    let (_, first) = pair(&ccfg, &items, &rcfg, &store).await;
    assert_eq!(first.custody_given.len(), 2);
    super::append_custody_given(&log, &first).unwrap();
    let after_first = std::fs::read_to_string(&log).unwrap();
    let lines = custody_log_lines(&log);
    assert_eq!(lines.len(), 2);
    for (line, ev) in lines.iter().zip(&first.custody_given) {
        let obj = line.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "direction",
                "fp",
                "impl",
                "peer",
                "peer_auth",
                "repeat",
                "size",
                "status",
                "ts"
            ]
        );
        assert_eq!(line["peer"], "N0");
        // Station #358: the verified size, for the approval store's replay.
        assert_eq!(line["size"], ev.size);
        // ADR-026 §6 (#311): no link keys in this pair, so unauthenticated.
        assert_eq!(line["peer_auth"], "unauthenticated");
        assert_eq!(line["fp"], ev.fp.as_str());
        assert_eq!(line["status"], CustodyStatus::Stored as u8);
        assert_eq!(line["repeat"], false);
        assert_eq!(line["impl"], "rust");
        assert_eq!(line["direction"], "answered");
        assert!(line["ts"].as_f64().unwrap() > 0.0);
    }

    // The same items again: held already, so custody is repeated. The second
    // call appends after the first two lines rather than truncating them.
    let (_, second) = pair(&ccfg, &items, &rcfg, &store).await;
    assert_eq!(second.custody_given.len(), 2);
    super::append_custody_given(&log, &second).unwrap();
    let all = std::fs::read_to_string(&log).unwrap();
    assert!(all.starts_with(&after_first), "first lines kept as written");
    let lines = custody_log_lines(&log);
    assert_eq!(lines.len(), 4);
    for (line, ev) in lines[2..].iter().zip(&second.custody_given) {
        assert_eq!(line["fp"], ev.fp.as_str());
        assert_eq!(line["repeat"], true);
        assert_eq!(line["direction"], "answered");
    }
    assert_eq!(lines[0]["fp"], lines[2]["fp"]);
    assert_eq!(lines[1]["fp"], lines[3]["fp"]);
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

#[tokio::test]
async fn caller_refuses_pulled_items_over_its_size_limit() {
    let (cd, rd) = (temp_dir("maxpull-c"), temp_dir("maxpull-r"));
    let (cstore, rstore) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
    let down = vec![item(100, 1, 1), item(101, 2, 1)];
    let mut ccfg = CallerConfig::new("BOAT", 1, false);
    ccfg.max_item_bytes = Some(100);
    let rcfg = ResponderConfig::new("SHORE", 1, false);

    let (c, r) = exchange(
        &ccfg,
        &[],
        Some(Inbox::all(&cstore)),
        &rcfg,
        Inbox::all(&rstore),
        &down,
    )
    .await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(r.end, SessionEnd::Complete);
    assert_eq!(c.peer_offered, 2);
    assert_eq!(c.wanted_from_peer, 1, "the oversize item is not wanted");
    assert_eq!(
        r.outbound_custody,
        vec![Some(CustodyStatus::Stored), Some(CustodyStatus::Refused)]
    );
    assert_eq!(
        r.item_bytes_sent, 100,
        "no byte of the refused item is sent"
    );
    assert_eq!(
        cstore
            .read_complete(&wire::fingerprint(&down[0].data))
            .unwrap(),
        down[0].data
    );
    assert_eq!(cstore.have(&wire::fingerprint(&down[1].data)), 0);

    // Without the limit the same item transfers.
    let ccfg = CallerConfig::new("BOAT", 1, false);
    let (c, r) = exchange(
        &ccfg,
        &[],
        Some(Inbox::all(&cstore)),
        &rcfg,
        Inbox::all(&rstore),
        &down[1..],
    )
    .await;
    assert_eq!(c.wanted_from_peer, 1);
    assert_eq!(r.outbound_custody, vec![Some(CustodyStatus::Stored)]);
    cleanup(&cd);
    cleanup(&rd);
}

// --- receiver admission check (station #187) -------------------------------------------

#[tokio::test]
async fn admit_refusal_gives_custody_2_on_both_paths_and_writes_nothing() {
    let (cd, rd) = (temp_dir("admit-c"), temp_dir("admit-r"));
    let (cstore, rstore) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
    let up = vec![item(50, 1, 1), item(60, 2, 1)];
    let down = vec![item(70, 3, 1), item(80, 4, 1)];
    // Each side admits only items under 55 / 75 bytes.
    let r_admit = |e: &OfferEntry| e.size < 55;
    let c_admit = |e: &OfferEntry| e.size < 75;
    let (c, r) = exchange(
        &CallerConfig::new("BOAT", 1, false),
        &up,
        Some(Inbox::admitting(&cstore, &c_admit)),
        &ResponderConfig::new("SHORE", 1, false),
        Inbox::admitting(&rstore, &r_admit),
        &down,
    )
    .await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(r.end, SessionEnd::Complete);
    // Responder path: the second item is refused, not wanted, not written.
    assert_eq!(
        c.custody,
        vec![Some(CustodyStatus::Stored), Some(CustodyStatus::Refused)]
    );
    assert_eq!(r.wanted, 1);
    assert_eq!(c.item_bytes_sent, 50);
    assert_eq!(rstore.have(&wire::fingerprint(&up[1].data)), 0);
    assert!(!rstore.is_complete(&wire::fingerprint(&up[1].data)));
    // Caller (0.2 pull) path: the same.
    assert_eq!(c.wanted_from_peer, 1);
    assert_eq!(
        r.outbound_custody,
        vec![Some(CustodyStatus::Stored), Some(CustodyStatus::Refused)]
    );
    assert_eq!(r.item_bytes_sent, 70);
    assert_eq!(cstore.have(&wire::fingerprint(&down[1].data)), 0);
    // Station #788: each way, by item; the refused items moved nothing.
    let one = |data: &[u8], n: u64| {
        std::collections::BTreeMap::from([(fp_hex(&wire::fingerprint(data)), n)])
    };
    assert_eq!(c.item_bytes_sent_by_fp, one(&up[0].data, 50));
    assert_eq!(r.item_bytes_received_by_fp, one(&up[0].data, 50));
    assert_eq!(r.item_bytes_sent_by_fp, one(&down[0].data, 70));
    assert_eq!(c.item_bytes_received_by_fp, one(&down[0].data, 70));
    assert!(!cstore.is_complete(&wire::fingerprint(&down[1].data)));
    // Both refusals are in the custody-given records.
    assert!(r
        .custody_given
        .iter()
        .any(|e| e.size == 60 && e.status == CustodyStatus::Refused));
    assert!(c
        .custody_given
        .iter()
        .any(|e| e.size == 80 && e.status == CustodyStatus::Refused));
    cleanup(&cd);
    cleanup(&rd);
}

#[test]
fn config_max_item_bytes() {
    let mut v = HashMap::new();
    v.insert("OCEANMAIL_OCP".to_string(), "responder".to_string());
    v.insert("OCEANMAIL_OCP_MYCALL".to_string(), "N1".to_string());
    v.insert("OCEANMAIL_OCP_SEALING".to_string(), "0".to_string());
    v.insert("OCEANMAIL_OCP_LAB".to_string(), "1".to_string());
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

// --- OCP 0.2: two-way exchange, PROGRESS ------------------------------------------

/// Caller and responder each with an inbox and outbound items, over a
/// direct duplex pipe.
async fn exchange(
    ccfg: &CallerConfig,
    c_items: &[OutItem],
    c_inbox: Option<Inbox<'_>>,
    rcfg: &ResponderConfig,
    r_inbox: Inbox<'_>,
    r_items: &[OutItem],
) -> (
    super::session::CallerReport,
    super::session::ResponderReport,
) {
    let (a, b) = duplex(1 << 20);
    let (ar, aw) = split(a);
    let (br, bw) = split(b);
    let (c, r) = tokio::join!(
        call_exchange(ccfg, c_items, c_inbox, LinkSignals::default(), ar, aw),
        respond_exchange(rcfg, r_inbox, r_items, LinkSignals::default(), br, bw)
    );
    (c.expect("items accepted"), r)
}

#[tokio::test]
async fn two_way_exchange_in_one_call() {
    let (cd, rd) = (temp_dir("2w-c"), temp_dir("2w-r"));
    let (cstore, rstore) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
    let up = vec![item(12_000, 1, 1), item(10, 2, 1)];
    let down = vec![item(30_000, 3, 1), item(0, 4, 1), item(700, 5, 1)];
    let ccfg = CallerConfig::new("BOAT", 1, false);
    let rcfg = ResponderConfig::new("SHORE", 1, false);

    let (c, r) = exchange(
        &ccfg,
        &up,
        Some(Inbox::all(&cstore)),
        &rcfg,
        Inbox::all(&rstore),
        &down,
    )
    .await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(r.end, SessionEnd::Complete);
    assert_eq!(c.version, Some((0, 2)));
    assert!(c.all_stored(), "{:?}", c.custody);
    assert_eq!(c.peer_offered, 3);
    assert_eq!(
        c.wanted_from_peer, 2,
        "zero-length item settles without a want"
    );
    assert_eq!(r.outbound_offered, vec![0, 1, 2]);
    assert!(r
        .outbound_custody
        .iter()
        .all(|s| *s == Some(CustodyStatus::Stored)));
    assert_eq!(r.item_bytes_sent, 30_700);
    for it in &up {
        assert_eq!(
            rstore.read_complete(&wire::fingerprint(&it.data)).unwrap(),
            it.data
        );
    }
    for it in &down {
        assert_eq!(
            cstore.read_complete(&wire::fingerprint(&it.data)).unwrap(),
            it.data
        );
    }

    // Repeat call: nothing moves either way; custody repeats both ways.
    let (c, r) = exchange(
        &ccfg,
        &up,
        Some(Inbox::all(&cstore)),
        &rcfg,
        Inbox::all(&rstore),
        &down,
    )
    .await;
    assert_eq!((c.item_bytes_sent, r.item_bytes_sent), (0, 0));
    assert!(c.all_stored());
    assert!(r
        .outbound_custody
        .iter()
        .all(|s| *s == Some(CustodyStatus::Stored)));
    assert!(c.custody_given.iter().all(|e| e.repeat));
    cleanup(&cd);
    cleanup(&rd);
}

#[tokio::test]
async fn selection_leaves_items_offered_for_later() {
    let (cd, rd) = (temp_dir("sel-c"), temp_dir("sel-r"));
    let (cstore, rstore) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
    let up = vec![item(100, 1, 1), item(5_000, 2, 1)];
    let down = vec![item(200, 3, 1), item(9_000, 4, 1)];
    // Each side takes only small items now (an auto-approve size rule).
    let small = |e: &OfferEntry| e.size < 1_000;
    let ccfg = CallerConfig::new("BOAT", 1, false);
    let rcfg = ResponderConfig::new("SHORE", 1, false);
    let ci = Inbox {
        store: &cstore,
        select: &small,
        admit: None,
        check: None,
    };
    let ri = Inbox {
        store: &rstore,
        select: &small,
        admit: None,
        check: None,
    };
    let (c, r) = exchange(&ccfg, &up, Some(ci), &rcfg, ri, &down).await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(c.custody, vec![Some(CustodyStatus::Stored), None]);
    assert_eq!(r.declined, 1);
    assert_eq!(c.declined, 1);
    assert_eq!(r.outbound_custody, vec![Some(CustodyStatus::Stored), None]);
    assert_eq!(c.item_bytes_sent, 100);
    assert_eq!(r.item_bytes_sent, 200);
    // No inbox at the caller: the manifest is pulled, nothing is wanted.
    let (c, r) = exchange(&ccfg, &[], None, &rcfg, Inbox::all(&rstore), &down).await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!((c.peer_offered, c.wanted_from_peer, c.declined), (2, 0, 2));
    assert_eq!(r.item_bytes_sent, 0);
    cleanup(&cd);
    cleanup(&rd);
}

#[tokio::test]
async fn zero_one_peer_gets_one_way_session() {
    let (cd, rd) = (temp_dir("v01-c"), temp_dir("v01-r"));
    let (cstore, rstore) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
    let up = vec![item(3_000, 1, 1)];
    let down = vec![item(3_000, 2, 1)];
    let ccfg = CallerConfig::new("BOAT", 1, false);
    let mut rcfg = ResponderConfig::new("SHORE", 1, false);
    rcfg.versions = vec![wire::V0_1];
    let (c, r) = exchange(
        &ccfg,
        &up,
        Some(Inbox::all(&cstore)),
        &rcfg,
        Inbox::all(&rstore),
        &down,
    )
    .await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(r.end, SessionEnd::Complete);
    assert_eq!(c.version, Some((0, 1)));
    assert!(c.all_stored());
    assert!(r.outbound_offered.is_empty());
    assert_eq!(c.peer_offered, 0);
    cleanup(&cd);
    cleanup(&rd);
}

#[tokio::test]
async fn responder_offers_only_session_band_items() {
    let (cd, rd) = (temp_dir("bandback-c"), temp_dir("bandback-r"));
    let (cstore, rstore) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
    let down = vec![item(50, 1, 3), item(60, 2, 1)];
    let ccfg = CallerConfig::new("BOAT", 1, false);
    let mut rcfg = ResponderConfig::new("SHORE", 1, false);
    rcfg.accepted_bands = [false, true, false, true];
    let (c, r) = exchange(
        &ccfg,
        &[],
        Some(Inbox::all(&cstore)),
        &rcfg,
        Inbox::all(&rstore),
        &down,
    )
    .await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(r.outbound_offered, vec![1]);
    assert_eq!(r.outbound_custody, vec![None, Some(CustodyStatus::Stored)]);
    cleanup(&cd);
    cleanup(&rd);
}

/// Copy `from` → `to` in `piece`-byte steps with `delay` between them;
/// stop (closing `to`) after `limit` bytes if given.
fn throttle(
    mut from: tokio::io::ReadHalf<DuplexStream>,
    mut to: tokio::io::WriteHalf<DuplexStream>,
    piece: usize,
    delay: Duration,
    limit: Option<usize>,
) {
    tokio::spawn(async move {
        let mut buf = vec![0u8; piece];
        let mut moved = 0usize;
        loop {
            let want = limit.map_or(piece, |l| piece.min(l - moved));
            if want == 0 {
                break;
            }
            let n = match from.read(&mut buf[..want]).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            if to.write_all(&buf[..n]).await.is_err() {
                break;
            }
            moved += n;
            tokio::time::sleep(delay).await;
        }
        let _ = to.shutdown().await;
    });
}

/// Caller ⇄ responder with the caller→responder direction throttled
/// (a slow channel whose modem buffer accepts everything at once).
async fn slow_uplink(
    ccfg: &CallerConfig,
    items: &[OutItem],
    rcfg: &ResponderConfig,
    store: &ItemStore,
) -> (
    super::session::CallerReport,
    super::session::ResponderReport,
) {
    let (caller_end, mid_a) = duplex(1 << 20);
    let (mid_b, resp_end) = duplex(1 << 20);
    let (ar, aw) = split(caller_end);
    let (ma_r, ma_w) = split(mid_a);
    let (mb_r, mb_w) = split(mid_b);
    let (br, bw) = split(resp_end);
    throttle(ma_r, mb_w, 256, Duration::from_millis(20), None);
    throttle(mb_r, ma_w, 1 << 16, Duration::ZERO, None);
    let (c, r) = tokio::join!(
        call(ccfg, items, LinkSignals::default(), ar, aw),
        respond(rcfg, store, LinkSignals::default(), br, bw)
    );
    (c.expect("items accepted"), r)
}

// On tokio's paused clock: the guard, the PROGRESS interval and the
// throttle all use tokio time, and time moves only when every task waits,
// so a slow or loaded runner cannot stretch a 100 ms PROGRESS gap past the
// 400 ms guard (it flaked on aarch64 and windows-2025 on wall-clock time).
#[tokio::test(start_paused = true)]
async fn progress_keeps_a_slow_transfer_alive() {
    // ~16 KB at 256 B / 20 ms ≈ 1.3 s; the caller's guard is 400 ms and the
    // caller hears nothing from the peer while the items stream.
    let items = vec![item(16_000, 9, 1)];
    let mut ccfg = CallerConfig::new("N0", 1, false);
    ccfg.guard = Duration::from_millis(400);
    let mut rcfg = ResponderConfig::new("N1", 1, false);
    rcfg.progress_every = Duration::from_millis(100);

    // 0.1: no PROGRESS, so the caller's guard cuts the healthy transfer
    // (the S0 poor-channel 77 KB failure, research #10).
    let dir = temp_dir("prog01");
    let store = ItemStore::open(&dir).unwrap();
    let mut c01 = ccfg.clone();
    c01.versions = vec![wire::V0_1];
    let (c, _) = slow_uplink(&c01, &items, &rcfg, &store).await;
    assert_eq!(c.end, SessionEnd::GuardTimeout { phase: "custody" });
    cleanup(&dir);

    // 0.2: PROGRESS refreshes the guard; the item gets custody.
    let dir = temp_dir("prog02");
    let store = ItemStore::open(&dir).unwrap();
    let (c, r) = slow_uplink(&ccfg, &items, &rcfg, &store).await;
    assert_eq!(c.end, SessionEnd::Complete, "{:?}", c.timeline);
    assert!(c.all_stored());
    assert!(r.progress_sent >= 3, "progress_sent {}", r.progress_sent);
    assert_eq!(c.progress_received, r.progress_sent);
    assert!(c.peer_progress[0].is_some_and(|h| h <= 16_000));
    cleanup(&dir);
}

#[tokio::test]
async fn return_direction_drop_resumes_from_streamed_bytes() {
    let (cd, rd) = (temp_dir("rdrop-c"), temp_dir("rdrop-r"));
    let (cstore, rstore) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
    let down = vec![item(20_000, 6, 1)];
    let ccfg = CallerConfig::new("BOAT", 1, false);
    let rcfg = ResponderConfig::new("SHORE", 1, false);

    // Responder → caller path dies after 11,000 bytes.
    let (caller_end, mid_a) = duplex(1 << 20);
    let (mid_b, resp_end) = duplex(1 << 20);
    let (ar, aw) = split(caller_end);
    let (ma_r, ma_w) = split(mid_a);
    let (mb_r, mb_w) = split(mid_b);
    let (br, bw) = split(resp_end);
    throttle(ma_r, mb_w, 1 << 16, Duration::ZERO, None);
    throttle(mb_r, ma_w, 1 << 16, Duration::ZERO, Some(11_000));
    let (c, r) = tokio::join!(
        call_exchange(
            &ccfg,
            &[],
            Some(Inbox::all(&cstore)),
            LinkSignals::default(),
            ar,
            aw
        ),
        respond_exchange(
            &rcfg,
            Inbox::all(&rstore),
            &down,
            LinkSignals::default(),
            br,
            bw
        )
    );
    let c = c.unwrap();
    assert_eq!(
        c.end,
        SessionEnd::LinkClosed {
            phase: "return-items"
        }
    );
    let fp = wire::fingerprint(&down[0].data);
    let kept = cstore.have(&fp);
    // Everything that arrived is kept except frame headers: more than the
    // one whole 8 KiB ITEM a frame-at-a-time receiver would keep.
    assert!(kept > 8192 && kept < 11_000, "kept {kept}");
    // Bytes framed before the drop are still counted (review finding).
    assert!(r.item_bytes_sent > kept, "sent {}", r.item_bytes_sent);

    // Next call resumes from the kept length.
    let (c, r) = exchange(
        &ccfg,
        &[],
        Some(Inbox::all(&cstore)),
        &rcfg,
        Inbox::all(&rstore),
        &down,
    )
    .await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(r.item_bytes_sent, 20_000 - kept);
    assert_eq!(cstore.read_complete(&fp).unwrap(), down[0].data);
    cleanup(&cd);
    cleanup(&rd);
}

#[tokio::test]
async fn frequent_progress_on_small_buffers_does_not_deadlock() {
    // Review finding: PROGRESS written while the peer is still writing
    // ITEMs must not fill the reverse buffer and stall both sides.
    // Unsynced stores: the test is about buffering, and one fsync per small
    // write made it slow on Windows (#388).
    let (cd, rd) = (temp_dir("dl-c"), temp_dir("dl-r"));
    let (cstore, rstore) = (
        ItemStore::open_unsynced(&cd).unwrap(),
        ItemStore::open_unsynced(&rd).unwrap(),
    );
    let up = vec![item(200_000, 1, 1)];
    let down = vec![item(200_000, 2, 1)];
    let mut ccfg = CallerConfig::new("BOAT", 1, false);
    ccfg.progress_every = Duration::ZERO;
    ccfg.guard = Duration::from_secs(5);
    let mut rcfg = ResponderConfig::new("SHORE", 1, false);
    rcfg.progress_every = Duration::ZERO;
    rcfg.idle_guard = Duration::from_secs(5);
    let (a, b) = duplex(64);
    let (ar, aw) = split(a);
    let (br, bw) = split(b);
    let (c, r) = tokio::join!(
        call_exchange(
            &ccfg,
            &up,
            Some(Inbox::all(&cstore)),
            LinkSignals::default(),
            ar,
            aw
        ),
        respond_exchange(
            &rcfg,
            Inbox::all(&rstore),
            &down,
            LinkSignals::default(),
            br,
            bw
        )
    );
    let c = c.unwrap();
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(r.end, SessionEnd::Complete);
    assert!(c.all_stored());
    assert_eq!(r.outbound_custody, vec![Some(CustodyStatus::Stored)]);
    assert!(c.progress_received > 10 && r.progress_received > 10);
    // Each PROGRESS sent is on the timeline, for the S0 turn count (#646).
    let marks = |t: &[(&str, u64)]| t.iter().filter(|(p, _)| *p == "progress").count() as u64;
    assert_eq!(marks(&c.timeline), c.progress_sent);
    assert_eq!(marks(&r.timeline), r.progress_sent);
    cleanup(&cd);
    cleanup(&rd);
}

#[tokio::test]
async fn return_custody_survives_a_cancelled_session() {
    // Review finding: CUSTODY for our return items that arrived before the
    // session was cut must reach the report. The caller already holds the
    // responder's item, says so, then the link is lost.
    let (cd, rd) = (temp_dir("cc-c"), temp_dir("cc-r"));
    let (cstore, rstore) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
    let down = vec![item(300, 2, 1)];
    let ccfg = CallerConfig::new("BOAT", 1, false);
    let rcfg = ResponderConfig::new("SHORE", 1, false);
    let (_, r) = exchange(
        &ccfg,
        &[],
        Some(Inbox::all(&cstore)),
        &rcfg,
        Inbox::all(&rstore),
        &down,
    )
    .await;
    assert_eq!(r.outbound_custody, vec![Some(CustodyStatus::Stored)]);

    // Hand-built caller: HELLO+OFFER(one item), then CUSTODY(r) held +
    // WANT(r) empty, then the start of an ITEM and silence; the guard ends it.
    let it = item(5_000, 9, 1);
    let mut input = Hello {
        versions: vec![wire::V0_2],
        caps: vec![],
        station: "BOAT".into(),
        band: 1,
        sealing: false,
    }
    .encode();
    input.extend(wire::encode_offer(&[it.entry()]));
    input.extend(wire::encode_custody(&[(0, CustodyStatus::Stored)]));
    input.extend(wire::encode_want(&[]));
    input.extend(&wire::encode_item(0, 0, &it.data)[..50]);
    let (mut peer, ours) = duplex(1 << 16);
    peer.write_all(&input).await.unwrap();
    let (or, ow) = split(ours);
    let mut rcfg = rcfg.clone();
    rcfg.idle_guard = Duration::from_millis(200);
    let r = respond_exchange(
        &rcfg,
        Inbox::all(&rstore),
        &down,
        LinkSignals::default(),
        or,
        ow,
    )
    .await;
    assert_eq!(r.end, SessionEnd::GuardTimeout { phase: "items" });
    assert_eq!(r.outbound_custody, vec![Some(CustodyStatus::Stored)]);
    drop(peer);
    cleanup(&cd);
    cleanup(&rd);
}

#[tokio::test]
async fn zero_length_item_with_wrong_fingerprint_is_a_mismatch() {
    let dir = temp_dir("zfp");
    let store = ItemStore::open(&dir).unwrap();
    let bad = OfferEntry {
        fp: [9; 16],
        size: 0,
        band: 1,
        flags: 0,
    };
    let mut input = hello("N0", 1, false);
    input.extend(wire::encode_offer(&[bad]));
    input.extend(wire::encode_empty(wire::END));
    let rcfg = ResponderConfig::new("N1", 1, false);
    let (rep, out) = responder_on_bytes(&rcfg, &store, &input).await;
    assert_eq!(rep.wanted, 0);
    assert_eq!(rep.custody_given[0].status, CustodyStatus::Mismatch);
    assert_eq!(
        wire::decode_custody(&out[1].1).unwrap(),
        vec![(0, CustodyStatus::Mismatch)]
    );
    cleanup(&dir);
}

// --- peer_auth policy (ADR-026 §4-§6, station #311) ------------------------------------

use super::session::{PeerAuth, PeerAuthStatus, AUTH_VERSION, KEY_PINNED_WIRE_REASON};

#[tokio::test]
async fn peer_auth_off_and_prefer_run_unauthenticated_0_2() {
    let dir = temp_dir("pa-prefer");
    let store = ItemStore::open(&dir).unwrap();
    let items = vec![item(10, 1, 1)];
    for (cp, rp) in [
        (PeerAuth::Prefer, PeerAuth::Prefer),
        (PeerAuth::Off, PeerAuth::Prefer),
        (PeerAuth::Prefer, PeerAuth::Off),
    ] {
        let mut ccfg = CallerConfig::new("N0", 1, false);
        ccfg.peer_auth = cp;
        let mut rcfg = ResponderConfig::new("N1", 1, false);
        rcfg.peer_auth = rp;
        let (c, r) = pair(&ccfg, &items, &rcfg, &store).await;
        assert_eq!(c.end, SessionEnd::Complete, "{cp} / {rp}");
        assert_eq!(r.end, SessionEnd::Complete, "{cp} / {rp}");
        assert!(c.all_stored());
        assert_eq!(c.peer_auth, PeerAuthStatus::Unauthenticated);
        assert_eq!(r.peer_auth, PeerAuthStatus::Unauthenticated);
    }
    cleanup(&dir);
}

#[test]
fn peer_auth_default_is_prefer() {
    assert_eq!(PeerAuth::default(), PeerAuth::Prefer);
    assert_eq!(
        CallerConfig::new("N0", 1, false).peer_auth,
        PeerAuth::Prefer
    );
    assert_eq!(
        ResponderConfig::new("N1", 1, false).peer_auth,
        PeerAuth::Prefer
    );
    assert!(wire::SUPPORTED_VERSIONS.contains(&AUTH_VERSION));
}

#[tokio::test]
async fn peer_auth_require_responder_refuses_0_2_caller() {
    let dir = temp_dir("pa-req-r");
    let store = ItemStore::open(&dir).unwrap();
    let items = vec![item(10, 1, 1)];
    let ccfg = CallerConfig::new("N0", 1, false);
    let mut rcfg = ResponderConfig::new("N1", 1, false);
    rcfg.peer_auth = PeerAuth::Require;
    let (c, r) = pair(&ccfg, &items, &rcfg, &store).await;
    assert!(
        matches!(r.end, SessionEnd::SentError { code: 1, .. }),
        "{}",
        r.end
    );
    assert!(
        matches!(c.end, SessionEnd::PeerError { code: 1, .. }),
        "{}",
        c.end
    );
    // Nothing moved: the item stays queued at the caller, no custody.
    assert_eq!(c.custody, vec![None]);
    assert!(r.custody_given.is_empty());
    assert_eq!(c.item_bytes_sent, 0);
    assert!(store
        .read_complete(&wire::fingerprint(&items[0].data))
        .is_err());
    cleanup(&dir);
}

#[tokio::test]
async fn peer_auth_require_caller_refuses_0_2_responder() {
    let dir = temp_dir("pa-req-c");
    let store = ItemStore::open(&dir).unwrap();
    let items = vec![item(10, 1, 1)];
    let mut ccfg = CallerConfig::new("N0", 1, false);
    ccfg.peer_auth = PeerAuth::Require;
    let rcfg = ResponderConfig::new("N1", 1, false);
    let (c, r) = pair(&ccfg, &items, &rcfg, &store).await;
    assert!(
        matches!(c.end, SessionEnd::SentError { code: 1, .. }),
        "{}",
        c.end
    );
    assert!(
        matches!(r.end, SessionEnd::PeerError { code: 1, .. }),
        "{}",
        r.end
    );
    assert_eq!(c.custody, vec![None]);
    assert_eq!(c.item_bytes_sent, 0);
    cleanup(&dir);
}

#[tokio::test]
async fn peer_auth_require_refuses_before_sealing_and_band_checks() {
    // A 0.1 HELLO with the wrong sealing flag and a refused band: `require`
    // answers ERROR 1 (version refusal) first, as ERROR 1 precedes 2 and 3.
    let dir = temp_dir("pa-order");
    let store = ItemStore::open(&dir).unwrap();
    let mut rcfg = ResponderConfig::new("N1", 1, false);
    rcfg.peer_auth = PeerAuth::Require;
    let (rep, out) = responder_on_bytes(&rcfg, &store, &hello("N0", 3, true)).await;
    assert_eq!(last_error(&out), Some(wire::ERR_NO_COMMON_VERSION));
    assert_eq!(rep.peer_auth, PeerAuthStatus::Unauthenticated);
    cleanup(&dir);
}

#[test]
fn peer_auth_parses_and_prints() {
    for p in [PeerAuth::Off, PeerAuth::Prefer, PeerAuth::Require] {
        assert_eq!(p.to_string().parse::<PeerAuth>(), Ok(p));
    }
    assert!("Require".parse::<PeerAuth>().is_err());
    assert!("".parse::<PeerAuth>().is_err());
}

#[test]
fn peer_auth_status_in_records_and_wording() {
    let auth = PeerAuthStatus::Authenticated {
        key_id: "lab-0123456789abcdef".into(),
    };
    let j = serde_json::json!({ "peer_auth": auth });
    assert_eq!(j["peer_auth"], "authenticated(lab-0123456789abcdef)");
    assert_eq!(PeerAuthStatus::from_record(&j), auth);
    let j = serde_json::json!({ "peer_auth": PeerAuthStatus::Unauthenticated });
    assert_eq!(j["peer_auth"], "unauthenticated");
    assert_eq!(
        PeerAuthStatus::from_record(&j),
        PeerAuthStatus::Unauthenticated
    );
    // Records from before #311, and anything that does not parse, read as
    // unauthenticated.
    for rec in [
        serde_json::json!({"peer": "WKRP", "fp": "00", "status": 0}),
        serde_json::json!({"peer_auth": "authenticated()"}),
        serde_json::json!({"peer_auth": "authenticated(a)(b)"}),
        serde_json::json!({"peer_auth": "authenticated"}),
        serde_json::json!({"peer_auth": true}),
    ] {
        assert_eq!(
            PeerAuthStatus::from_record(&rec),
            PeerAuthStatus::Unauthenticated,
            "{rec}"
        );
    }
    assert_eq!(
        auth.custody_accepted_by("WKRP"),
        "custody accepted by WKRP (authenticated)"
    );
    assert_eq!(
        PeerAuthStatus::Unauthenticated.custody_accepted_by("WKRP"),
        "custody accepted by a peer claiming WKRP (not authenticated)"
    );
}

#[tokio::test]
async fn custody_given_log_carries_peer_auth() {
    let dir = temp_dir("pa-log");
    let store = ItemStore::open(&dir).unwrap();
    let items = vec![item(10, 1, 1)];
    let (_, r) = pair(
        &CallerConfig::new("N0", 1, false),
        &items,
        &ResponderConfig::new("N1", 1, false),
        &store,
    )
    .await;
    let log = dir.join("custody-given.jsonl");
    super::append_custody_given(&log, &r).unwrap();
    let text = std::fs::read_to_string(&log).unwrap();
    let rec: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(rec["peer_auth"], "unauthenticated");
    assert_eq!(rec["peer"], "N0");
    cleanup(&dir);
}

#[test]
fn config_peer_auth_and_lab_keys() {
    let p = Path::new("/x");
    let base = [
        ("OCEANMAIL_OCP", "responder"),
        ("OCEANMAIL_OCP_MYCALL", "N1"),
        ("OCEANMAIL_OCP_SEALING", "0"),
    ];
    let with = |extra: &[(&str, &str)]| {
        let mut v: Vec<(&str, &str)> = base.to_vec();
        v.extend_from_slice(extra);
        OcpConfig::from_vars(&vars(&v), p)
    };
    // The default is `prefer`, which starts only in lab mode (#340).
    let c = with(&[("OCEANMAIL_OCP_LAB", "1")]).unwrap();
    assert_eq!(c.peer_auth, PeerAuth::Prefer);
    assert!(c.lab && c.lab_keys.is_none());
    assert!(c.load_lab_keys().unwrap().is_none());
    let c = with(&[("OCEANMAIL_OCP_PEER_AUTH", "require")]).unwrap();
    assert_eq!(c.peer_auth, PeerAuth::Require);
    assert!(!c.lab);
    assert_eq!(c.responder_config().peer_auth, PeerAuth::Require);
    assert!(with(&[("OCEANMAIL_OCP_PEER_AUTH", "yes")]).is_err());
    assert!(with(&[("OCEANMAIL_OCP_LAB", "2")]).is_err());
    // Lab keys outside lab mode fail closed.
    let e = with(&[("OCEANMAIL_OCP_LAB_KEYS", "/tmp/k")]).unwrap_err();
    assert!(e.contains("outside lab mode"), "{e}");
    let dir = temp_dir("pa-cfg");
    let d = dir.to_str().unwrap();
    let c = with(&[("OCEANMAIL_OCP_LAB", "1"), ("OCEANMAIL_OCP_LAB_KEYS", d)]).unwrap();
    let k = c.load_lab_keys().unwrap().expect("keys");
    assert_eq!(k.station(), "N1");
    cleanup(&dir);
}

/// Station #340, ADR-026 §4: with OCP on and lab mode off only `require`
/// is accepted (the default `prefer` included); in lab mode all three are.
/// With OCP off the policy is not checked.
#[test]
fn config_outside_lab_mode_accepts_only_require() {
    let p = Path::new("/x");
    let on = [
        ("OCEANMAIL_OCP", "responder"),
        ("OCEANMAIL_OCP_MYCALL", "N1"),
        ("OCEANMAIL_OCP_SEALING", "0"),
    ];
    let with = |extra: &[(&str, &str)]| {
        let mut v: Vec<(&str, &str)> = on.to_vec();
        v.extend_from_slice(extra);
        OcpConfig::from_vars(&vars(&v), p)
    };
    for lab_off in [&[][..], &[("OCEANMAIL_OCP_LAB", "0")][..]] {
        for policy in [None, Some("off"), Some("prefer")] {
            let mut extra = lab_off.to_vec();
            extra.extend(policy.map(|v| ("OCEANMAIL_OCP_PEER_AUTH", v)));
            let e = with(&extra).unwrap_err();
            let shown = policy.unwrap_or("prefer");
            assert!(
                e.starts_with(&format!(
                    "OCEANMAIL_OCP_PEER_AUTH={shown}: outside lab mode"
                )) && e.contains("require"),
                "{policy:?}: {e}"
            );
        }
        let mut extra = lab_off.to_vec();
        extra.push(("OCEANMAIL_OCP_PEER_AUTH", "require"));
        assert_eq!(with(&extra).unwrap().peer_auth, PeerAuth::Require);
    }
    for (policy, want) in [
        ("off", PeerAuth::Off),
        ("prefer", PeerAuth::Prefer),
        ("require", PeerAuth::Require),
    ] {
        let c = with(&[
            ("OCEANMAIL_OCP_LAB", "1"),
            ("OCEANMAIL_OCP_PEER_AUTH", policy),
        ])
        .unwrap();
        assert!(c.lab);
        assert_eq!(c.peer_auth, want);
    }
    // OCP off: nothing else is checked, whatever the policy says.
    let off = vars(&[("OCEANMAIL_OCP", "off"), ("OCEANMAIL_OCP_PEER_AUTH", "off")]);
    assert_eq!(OcpConfig::from_vars(&off, p).unwrap().mode, OcpMode::Off);
}

// --- OCP 0.3: handshake and per-message tags in whole sessions (ADR-026, #310) -------

use super::keydir::{LabKeys, LabMode};
use super::session::{CallerReport, ResponderReport};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncWrite};

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Lab keys for N0 (caller) and N1 (responder) in one directory, each
/// knowing the other's published key. `n0_made_at` sets when N0's key was
/// made (its validity is one week from then).
fn lab_pair(name: &str, n0_made_at: u64) -> (std::path::PathBuf, Arc<LabKeys>, Arc<LabKeys>) {
    let d = temp_dir(name);
    LabKeys::open(&d, "N0", LabMode::Lab, n0_made_at).unwrap();
    let n1 = LabKeys::open(&d, "N1", LabMode::Lab, now_secs()).unwrap();
    let n0 = LabKeys::open(&d, "N0", LabMode::Lab, now_secs()).unwrap();
    (d, n0, n1)
}

fn auth_cfgs(n0: &Arc<LabKeys>, n1: &Arc<LabKeys>) -> (CallerConfig, ResponderConfig) {
    let mut c = CallerConfig::new("N0", 1, false);
    c.link_keys = Some(n0.clone());
    c.peer = Some("N1".into());
    let mut r = ResponderConfig::new("N1", 1, false);
    r.link_keys = Some(n1.clone());
    (c, r)
}

fn authed(k: &LabKeys) -> PeerAuthStatus {
    PeerAuthStatus::Authenticated {
        key_id: k.key_id().to_string(),
    }
}

/// Which way a frame travels through [`relayed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dir {
    ToResponder,
    ToCaller,
}

/// What a relay hook does with frame `n` (counted from 0 per direction,
/// tag included): the frames to forward in its place.
type Hook = Arc<Mutex<dyn FnMut(Dir, usize, Vec<u8>) -> Vec<Vec<u8>> + Send>>;

/// One frame off a 0.3 link, tag included. The caller's HELLO and OFFER
/// and the responder's HELLO carry no tag; every later frame except ERROR
/// does.
async fn read_raw_frame<R: AsyncRead + Unpin>(r: &mut R, tagged: bool) -> Option<Vec<u8>> {
    let mut f = vec![0u8; 1];
    r.read_exact(&mut f).await.ok()?;
    let mut len = 0u64;
    let mut shift = 0;
    loop {
        let mut c = [0u8; 1];
        r.read_exact(&mut c).await.ok()?;
        f.push(c[0]);
        len |= u64::from(c[0] & 0x7f) << shift;
        if c[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
        // A relay told the wrong tag layout reads a tag as a frame header;
        // fail on that here, not with a multi-terabyte allocation.
        assert!(
            shift <= 63,
            "relay misframed: varint too long, head {f:02x?}"
        );
    }
    assert!(
        len <= wire::MAX_BODY as u64,
        "relay misframed (tags expected: {tagged}): length {len}, head {f:02x?}"
    );
    let mut body = vec![
        0u8;
        len as usize
            + if tagged && f[0] != wire::ERROR {
                wire::TAG_LEN
            } else {
                0
            }
    ];
    r.read_exact(&mut body).await.ok()?;
    f.extend(body);
    Some(f)
}

async fn relay_dir<R, W>(mut r: R, mut w: W, dir: Dir, untagged: usize, hook: Hook)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut n = 0;
    while let Some(f) = read_raw_frame(&mut r, n >= untagged).await {
        let out = (hook.lock().unwrap())(dir, n, f);
        n += 1;
        for o in out {
            if w.write_all(&o).await.is_err() {
                return;
            }
        }
        let _ = w.flush().await;
    }
    // Flush anything the hook held back, then pass the close on.
    let rest = (hook.lock().unwrap())(dir, usize::MAX, Vec::new());
    for o in rest {
        let _ = w.write_all(&o).await;
    }
    let _ = w.shutdown().await;
}

/// A two-way 0.3 session through a relay that `hook` may tamper with.
async fn relayed(
    ccfg: &CallerConfig,
    items: &[OutItem],
    cstore: &ItemStore,
    rcfg: &ResponderConfig,
    rstore: &ItemStore,
    back: &[OutItem],
    hook: Hook,
) -> (CallerReport, ResponderReport) {
    relayed_at(ccfg, items, cstore, rcfg, rstore, back, hook, true).await
}

/// [`relayed`] for a session that runs at 0.3 (`tags`) or below.
#[allow(clippy::too_many_arguments)]
async fn relayed_at(
    ccfg: &CallerConfig,
    items: &[OutItem],
    cstore: &ItemStore,
    rcfg: &ResponderConfig,
    rstore: &ItemStore,
    back: &[OutItem],
    hook: Hook,
    tags: bool,
) -> (CallerReport, ResponderReport) {
    let (to_r, to_c) = if tags {
        (2, 1)
    } else {
        (usize::MAX, usize::MAX)
    };
    let (c_side, c_relay) = duplex(1 << 16);
    let (r_side, r_relay) = duplex(1 << 16);
    let (cr, cw) = split(c_side);
    let (rr, rw) = split(r_side);
    let (c_rel_r, c_rel_w) = split(c_relay);
    let (r_rel_r, r_rel_w) = split(r_relay);
    let (c, r, _, _) = tokio::join!(
        call_exchange(
            ccfg,
            items,
            Some(Inbox::all(cstore)),
            LinkSignals::default(),
            cr,
            cw
        ),
        respond_exchange(
            rcfg,
            Inbox::all(rstore),
            back,
            LinkSignals::default(),
            rr,
            rw
        ),
        relay_dir(c_rel_r, r_rel_w, Dir::ToResponder, to_r, hook.clone()),
        relay_dir(r_rel_r, c_rel_w, Dir::ToCaller, to_c, hook),
    );
    (c.expect("items accepted"), r)
}

fn pass() -> Hook {
    Arc::new(Mutex::new(
        |_: Dir, _: usize, f: Vec<u8>| {
            if f.is_empty() {
                vec![]
            } else {
                vec![f]
            }
        },
    ))
}

fn hook(f: impl FnMut(Dir, usize, Vec<u8>) -> Vec<Vec<u8>> + Send + 'static) -> Hook {
    Arc::new(Mutex::new(f))
}

struct Stores {
    dirs: Vec<std::path::PathBuf>,
    caller: ItemStore,
    responder: ItemStore,
}

fn stores(name: &str) -> Stores {
    let cd = temp_dir(&format!("{name}-c"));
    let rd = temp_dir(&format!("{name}-r"));
    Stores {
        caller: ItemStore::open(&cd).unwrap(),
        responder: ItemStore::open(&rd).unwrap(),
        dirs: vec![cd, rd],
    }
}

impl Drop for Stores {
    fn drop(&mut self) {
        for d in &self.dirs {
            cleanup(d);
        }
    }
}

fn held(store: &ItemStore, it: &OutItem) -> bool {
    store.read_complete(&wire::fingerprint(&it.data)).is_ok()
}

fn assert_auth_failed(c: &CallerReport, r: &ResponderReport) {
    let sent = |e: &SessionEnd| matches!(e, SessionEnd::SentError { code: 5, .. });
    let got = |e: &SessionEnd| matches!(e, SessionEnd::PeerError { code: 5, .. });
    assert!(
        (sent(&c.end) && (got(&r.end) || matches!(r.end, SessionEnd::LinkClosed { .. })))
            || (sent(&r.end) && (got(&c.end) || matches!(c.end, SessionEnd::LinkClosed { .. }))),
        "caller {} / responder {}",
        c.end,
        r.end
    );
}

#[tokio::test]
async fn v0_3_session_authenticates_both_ways() {
    let (kd, n0, n1) = lab_pair("v03-ok", now_secs());
    let (ccfg, rcfg) = auth_cfgs(&n0, &n1);
    let st = stores("v03-ok");
    // Several ITEM messages, a zero-length item and a return item.
    let items = vec![item(20_000, 1, 1), item(0, 0, 1), item(5, 2, 1)];
    let back = vec![item(9_000, 3, 1)];
    let (c, r) = relayed(
        &ccfg,
        &items,
        &st.caller,
        &rcfg,
        &st.responder,
        &back,
        pass(),
    )
    .await;
    assert_eq!(c.end, SessionEnd::Complete, "{}", c.end);
    assert_eq!(r.end, SessionEnd::Complete, "{}", r.end);
    assert_eq!(c.version, Some((0, 3)));
    assert_eq!(r.version, Some((0, 3)));
    assert_eq!(c.peer_auth, authed(&n1));
    assert_eq!(r.peer_auth, authed(&n0));
    assert!(c.all_stored(), "{:?}", c.custody);
    assert_eq!(r.outbound_custody, vec![Some(CustodyStatus::Stored)]);
    assert!(items.iter().all(|it| held(&st.responder, it)));
    assert!(held(&st.caller, &back[0]));
    // The zero-length item is settled in the final CUSTODY, never early.
    let zero = r.custody_given.iter().find(|e| e.index == 1).unwrap();
    assert_eq!(zero.status, CustodyStatus::Stored);
    assert!(!zero.repeat);
    cleanup(&kd);
}

#[tokio::test]
async fn v0_3_side_meets_0_2_side() {
    let (kd, n0, n1) = lab_pair("v03-02", now_secs());
    let items = vec![item(100, 1, 1)];
    // Keys of their own but none for the peer: N0 and N1 in separate
    // directories. Such a side still falls back to 0.2 under `prefer`.
    let lone = temp_dir("v03-02-lone");
    let n0_lone = LabKeys::open(&lone.join("a"), "N0", LabMode::Lab, now_secs()).unwrap();
    let n1_lone = LabKeys::open(&lone.join("b"), "N1", LabMode::Lab, now_secs()).unwrap();
    for (caller_keys, responder_keys) in [(true, false), (false, true)] {
        let (mut ccfg, mut rcfg) = auth_cfgs(&n0_lone, &n1_lone);
        if !caller_keys {
            ccfg.link_keys = None;
        }
        if !responder_keys {
            rcfg.link_keys = None;
        }
        let st = stores("v03-02");
        let (c, r) = relayed_at(
            &ccfg,
            &items,
            &st.caller,
            &rcfg,
            &st.responder,
            &[],
            pass(),
            false,
        )
        .await;
        assert_eq!(c.end, SessionEnd::Complete, "{}", c.end);
        assert_eq!(c.version, Some((0, 2)));
        assert_eq!(c.peer_auth, PeerAuthStatus::Unauthenticated);
        assert_eq!(r.peer_auth, PeerAuthStatus::Unauthenticated);
        assert!(c.all_stored());
    }
    cleanup(&lone);
    // `off` on one side: it sends no ephemeral and runs no check. The other
    // side holds its key, so it refuses the 0.2 session (Q40, ERROR 1);
    // with `off` on both sides the session runs at 0.2.
    for (off_caller, off_responder) in [(true, false), (false, true), (true, true)] {
        let (mut ccfg, mut rcfg) = auth_cfgs(&n0, &n1);
        if off_caller {
            ccfg.peer_auth = PeerAuth::Off;
        }
        if off_responder {
            rcfg.peer_auth = PeerAuth::Off;
        }
        let st = stores("v03-off");
        let (c, r) = relayed_at(
            &ccfg,
            &items,
            &st.caller,
            &rcfg,
            &st.responder,
            &[],
            pass(),
            false,
        )
        .await;
        if off_caller && off_responder {
            assert_eq!(c.version, Some((0, 2)));
            assert_eq!(c.end, SessionEnd::Complete);
        } else {
            let refuser = if off_caller { &r.end } else { &c.end };
            assert!(
                matches!(refuser, SessionEnd::SentError { code: 1, .. }),
                "{refuser}"
            );
            assert_eq!(c.custody, vec![None]);
        }
    }
    cleanup(&kd);
}

#[tokio::test]
async fn v0_3_impostor_caller_and_responder_end_the_session() {
    let (kd, n0, n1) = lab_pair("v03-imp", now_secs());
    // Same names, other keys: impostors of N0 and N1. Each impostor knows
    // the real peer's published key, as anyone could.
    let fake = temp_dir("v03-imp-fake");
    LabKeys::open(&fake, "N0", LabMode::Lab, now_secs()).unwrap();
    LabKeys::open(&fake, "N1", LabMode::Lab, now_secs()).unwrap();
    let fake_n0 = LabKeys::open(&fake, "N0", LabMode::Lab, now_secs()).unwrap();
    let fake_n1 = LabKeys::open(&fake, "N1", LabMode::Lab, now_secs()).unwrap();
    let items = vec![item(50, 1, 1)];
    for impostor_is_caller in [true, false] {
        let (mut ccfg, mut rcfg) = auth_cfgs(&n0, &n1);
        if impostor_is_caller {
            ccfg.link_keys = Some(fake_n0.clone());
        } else {
            rcfg.link_keys = Some(fake_n1.clone());
        }
        let st = stores("v03-imp");
        let (c, r) = relayed(&ccfg, &items, &st.caller, &rcfg, &st.responder, &[], pass()).await;
        // Key ids differ, so the lookup refuses (ERROR 6) before any tag.
        let six = |e: &SessionEnd| {
            matches!(
                e,
                SessionEnd::SentError { code: 6, .. } | SessionEnd::PeerError { code: 6, .. }
            )
        };
        assert!(six(&c.end) && six(&r.end), "{} / {}", c.end, r.end);
        assert_eq!(c.custody, vec![None]);
        assert!(!held(&st.responder, &items[0]));
    }
    // An impostor that copies the real key id but holds another key fails
    // the handshake tag (ERROR 5).
    let st = stores("v03-imp2");
    let (ccfg, rcfg) = auth_cfgs(&fake_n0, &n1);
    let fake_hello_with_real_id = hook({
        let real = n0.key_id().to_string();
        let fake = fake_n0.key_id().to_string();
        move |d, n, mut f| {
            if d == Dir::ToResponder && n == 0 {
                let at = f
                    .windows(fake.len())
                    .position(|w| w == fake.as_bytes())
                    .unwrap();
                f[at..at + real.len()].copy_from_slice(real.as_bytes());
            }
            if f.is_empty() {
                vec![]
            } else {
                vec![f]
            }
        }
    });
    let (c, r) = relayed(
        &ccfg,
        &items,
        &st.caller,
        &rcfg,
        &st.responder,
        &[],
        fake_hello_with_real_id,
    )
    .await;
    assert!(
        matches!(r.end, SessionEnd::SentError { code: 5, .. }),
        "{}",
        r.end
    );
    assert!(
        matches!(c.end, SessionEnd::PeerError { code: 5, .. }),
        "{}",
        c.end
    );
    assert!(!held(&st.responder, &items[0]));
    cleanup(&kd);
    cleanup(&fake);
}

#[tokio::test]
async fn v0_3_unknown_or_expired_peer_key() {
    // N0's key was made long ago and has expired.
    let (kd, n0, n1) = lab_pair("v03-exp", 1_000);
    let (ccfg, rcfg) = auth_cfgs(&n0, &n1);
    let st = stores("v03-exp");
    let items = vec![item(10, 1, 1)];
    let (c, r) = relayed(&ccfg, &items, &st.caller, &rcfg, &st.responder, &[], pass()).await;
    assert!(
        matches!(r.end, SessionEnd::SentError { code: 6, .. }),
        "{}",
        r.end
    );
    assert!(
        matches!(c.end, SessionEnd::PeerError { code: 6, .. }),
        "{}",
        c.end
    );
    assert_eq!(c.custody, vec![None], "the item stays queued");
    cleanup(&kd);
    // The responder has no key for N0 at all.
    let (kd, n0, _) = lab_pair("v03-unk", now_secs());
    let lone = temp_dir("v03-unk-r");
    let n1_alone = LabKeys::open(&lone, "N1", LabMode::Lab, now_secs()).unwrap();
    // The caller must know the real N1 key: copy it in.
    std::fs::copy(lone.join("N1.pub"), kd.join("N1.pub")).unwrap();
    std::fs::remove_file(kd.join("N1.secret")).unwrap();
    let n0 = LabKeys::open(&kd, "N0", LabMode::Lab, now_secs()).unwrap_or(n0);
    let (ccfg, rcfg) = auth_cfgs(&n0, &n1_alone);
    let st = stores("v03-unk");
    let (c, r) = relayed(&ccfg, &items, &st.caller, &rcfg, &st.responder, &[], pass()).await;
    assert!(
        matches!(r.end, SessionEnd::SentError { code: 6, .. }),
        "{}",
        r.end
    );
    assert_eq!(c.custody, vec![None]);
    cleanup(&kd);
    cleanup(&lone);
}

#[tokio::test]
async fn v0_3_hello_without_ephemeral_ends_the_session() {
    let (kd, _, n1) = lab_pair("v03-noe", now_secs());
    let dir = temp_dir("v03-noe-s");
    let store = ItemStore::open(&dir).unwrap();
    let mut rcfg = ResponderConfig::new("N1", 1, false);
    rcfg.link_keys = Some(n1.clone());
    // A HELLO that lists 0.3 but carries no handshake fields.
    let mut input = Hello {
        versions: wire::SUPPORTED_VERSIONS.to_vec(),
        caps: vec![],
        station: "N0".into(),
        band: 1,
        sealing: false,
    }
    .encode();
    input.extend(wire::encode_offer(&[]));
    let (rep, out) = responder_on_bytes(&rcfg, &store, &input).await;
    assert_eq!(last_error(&out), Some(wire::ERR_AUTH_FAILED));
    assert_eq!(rep.peer_auth, PeerAuthStatus::Unauthenticated);
    // Same from the caller's side: a 0.3 responder HELLO without e.
    let (kd2, n0, _) = lab_pair("v03-noe-c", now_secs());
    let mut ccfg = CallerConfig::new("N0", 1, false);
    ccfg.link_keys = Some(n0);
    ccfg.peer = Some("N1".into());
    let mut reply = Hello {
        versions: wire::SUPPORTED_VERSIONS.to_vec(),
        caps: vec![],
        station: "N1".into(),
        band: 1,
        sealing: false,
    }
    .encode();
    reply.extend(wire::encode_want(&[]));
    let (crep, cout) = caller_on_bytes(&ccfg, &[item(5, 1, 1)], &reply).await;
    assert_eq!(last_error(&cout), Some(wire::ERR_AUTH_FAILED));
    assert_eq!(crep.custody, vec![None]);
    cleanup(&dir);
    cleanup(&kd);
    cleanup(&kd2);
}

/// Flip one bit near the end of frame `n` in direction `d` (inside the tag
/// for a tagged frame, so the frame still parses).
fn flip(d0: Dir, n0: usize, back: usize) -> Hook {
    hook(move |d, n, mut f| {
        if d == d0 && n == n0 && !f.is_empty() {
            let i = f.len() - back;
            f[i] ^= 0x01;
        }
        if f.is_empty() {
            vec![]
        } else {
            vec![f]
        }
    })
}

#[tokio::test]
async fn v0_3_altered_messages_end_the_session() {
    let (kd, n0, n1) = lab_pair("v03-alt", now_secs());
    let (ccfg, rcfg) = auth_cfgs(&n0, &n1);
    let items = vec![item(20_000, 1, 1)];
    let back = vec![item(100, 2, 1)];
    // Caller → responder: 0 HELLO, 1 OFFER, 2 WANT(r), 3.. ITEMs.
    // Responder → caller: 0 HELLO, 1 WANT(c), 2 OFFER(r), ...
    let cases = [
        (
            "caller OFFER (message 1 payload)",
            flip(Dir::ToResponder, 1, 1),
        ),
        ("caller HELLO ephemeral", flip(Dir::ToResponder, 0, 30)),
        (
            // Version list entry 0.1 → 0.0: still parses, still 0.3, but
            // the prologue differs.
            "caller HELLO version list",
            hook(|d, n, mut f| {
                if d == Dir::ToResponder && n == 0 {
                    assert_eq!(&f[2..7], b"OCP\x03\x00");
                    f[7] ^= 0x01;
                }
                if f.is_empty() {
                    vec![]
                } else {
                    vec![f]
                }
            }),
        ),
        ("responder HELLO tag", flip(Dir::ToCaller, 0, 1)),
        (
            "responder WANT body",
            flip(Dir::ToCaller, 1, wire::TAG_LEN + 1),
        ),
        ("caller WANT(r) tag", flip(Dir::ToResponder, 2, 1)),
        (
            "ITEM data byte",
            flip(Dir::ToResponder, 3, wire::TAG_LEN + 1),
        ),
    ];
    for (what, h) in cases {
        let st = stores("v03-alt");
        let (c, r) = relayed(&ccfg, &items, &st.caller, &rcfg, &st.responder, &back, h).await;
        assert_auth_failed(&c, &r);
        assert!(!held(&st.responder, &items[0]), "{what}");
        assert!(!held(&st.caller, &back[0]), "{what}");
        assert!(c.custody.iter().all(Option::is_none), "{what}");
        // An altered ITEM is refused before its bytes reach the store.
        assert_eq!(
            st.responder.have(&wire::fingerprint(&items[0].data)),
            0,
            "{what}"
        );
    }
    cleanup(&kd);
}

#[tokio::test]
async fn v0_3_injected_replayed_reordered_and_reflected_messages_end_the_session() {
    let (kd, n0, n1) = lab_pair("v03-inj", now_secs());
    let (ccfg, rcfg) = auth_cfgs(&n0, &n1);
    let items = vec![item(20_000, 1, 1)];
    let back = vec![item(100, 2, 1)];
    type Seen = Arc<Mutex<Vec<(Dir, usize, Vec<u8>)>>>;
    let seen: Seen = Arc::default();
    let rec = |seen: &Seen, d, n, f: &Vec<u8>| {
        seen.lock().unwrap().push((d, n, f.clone()));
    };
    // Injected: an untagged-looking PROGRESS with a made-up tag, to the caller.
    let injected = hook(|d, n, f| {
        if f.is_empty() {
            return vec![];
        }
        if d == Dir::ToCaller && n == 1 {
            let mut x = wire::encode_progress(&[(0, 1)]);
            x.extend([0u8; wire::TAG_LEN]);
            return vec![x, f];
        }
        vec![f]
    });
    // Replayed transport message: the responder's WANT sent twice.
    let replayed = hook(|d, n, f| {
        if d == Dir::ToCaller && n == 1 {
            return vec![f.clone(), f];
        }
        if f.is_empty() {
            vec![]
        } else {
            vec![f]
        }
    });
    // Reordered: the responder's WANT and OFFER(r) swapped.
    let held_back: Arc<Mutex<Option<Vec<u8>>>> = Arc::default();
    let reordered = hook(move |d, n, f| {
        let mut h = held_back.lock().unwrap();
        if d == Dir::ToCaller && n == 1 {
            *h = Some(f);
            return vec![];
        }
        if d == Dir::ToCaller && n == 2 {
            return vec![f, h.take().unwrap()];
        }
        if f.is_empty() {
            return h.take().into_iter().collect();
        }
        vec![f]
    });
    // Reflected: the responder's own WANT sent back to it in place of the
    // caller's WANT(r).
    let s2 = seen.clone();
    let reflected = hook(move |d, n, f| {
        if f.is_empty() {
            return vec![];
        }
        rec(&s2, d, n, &f);
        if d == Dir::ToResponder && n == 2 {
            let mine = s2
                .lock()
                .unwrap()
                .iter()
                .find(|(d, n, _)| *d == Dir::ToCaller && *n == 1)
                .map(|x| x.2.clone())
                .unwrap();
            return vec![mine];
        }
        vec![f]
    });
    for (what, h) in [
        ("injected", injected),
        ("replayed", replayed),
        ("reordered", reordered),
        ("reflected", reflected),
    ] {
        let st = stores("v03-inj");
        let (c, r) = relayed(&ccfg, &items, &st.caller, &rcfg, &st.responder, &back, h).await;
        assert_auth_failed(&c, &r);
        assert!(!held(&st.responder, &items[0]), "{what}");
        assert!(c.custody.iter().all(Option::is_none), "{what}");
    }
    cleanup(&kd);
}

#[tokio::test]
async fn v0_3_replayed_hello_offer_changes_nothing_durable() {
    let (kd, n0, n1) = lab_pair("v03-replay", now_secs());
    let (ccfg, rcfg) = auth_cfgs(&n0, &n1);
    // Record the caller's first flight (HELLO + OFFER) of a real session.
    let zero = item(0, 0, 1);
    let partial = item(300, 7, 1);
    let held = item(200, 8, 1);
    let bare = item(250, 9, 1);
    let refused = item(150, 10, 1);
    let fresh = item(120, 11, 1);
    let items = vec![
        zero.clone(),
        partial.clone(),
        held.clone(),
        bare.clone(),
        refused.clone(),
        fresh.clone(),
    ];
    let first: Arc<Mutex<Vec<u8>>> = Arc::default();
    let f2 = first.clone();
    let st = stores("v03-replay-rec");
    let recorder = hook(move |d, n, f| {
        if d == Dir::ToResponder && n < 2 {
            f2.lock().unwrap().extend_from_slice(&f);
        }
        if f.is_empty() {
            vec![]
        } else {
            vec![f]
        }
    });
    let (c, _) = relayed(
        &ccfg,
        &items,
        &st.caller,
        &rcfg,
        &st.responder,
        &[],
        recorder,
    )
    .await;
    assert_eq!(c.end, SessionEnd::Complete);
    let flight = first.lock().unwrap().clone();

    // Replay it to a responder that holds every byte of `partial` (not yet
    // verified) and nothing of the zero-length item: both would be settled
    // without a transfer, which is a durable change. It holds `held`
    // complete with its metadata (answered read-only), and `bare` complete
    // without metadata (recording it would be a write). Its admission check
    // refuses `refused` and admits `fresh`.
    let dir = temp_dir("v03-replay");
    let store = ItemStore::open(&dir).unwrap();
    let fp = |it: &OutItem| wire::fingerprint(&it.data);
    store.write(&fp(&partial), 0, &partial.data).unwrap();
    store.write(&fp(&held), 0, &held.data).unwrap();
    assert_eq!(
        store.finish_offered(&held.entry()).unwrap(),
        CustodyStatus::Stored
    );
    store.write(&fp(&bare), 0, &bare.data).unwrap();
    assert_eq!(
        store.finish(&fp(&bare), bare.data.len() as u64).unwrap(),
        CustodyStatus::Stored
    );
    assert_eq!(store.peek_offered(&bare.entry()).unwrap(), None);
    let calls: Mutex<Vec<wire::Fingerprint>> = Mutex::default();
    let refuse = fp(&refused);
    let admit = |e: &OfferEntry| {
        calls.lock().unwrap().push(e.fp);
        e.fp != refuse
    };
    for tail in [Vec::new(), {
        let mut x = wire::encode_want(&[]);
        x.extend([7u8; wire::TAG_LEN]);
        x
    }] {
        calls.lock().unwrap().clear();
        let mut input = flight.clone();
        input.extend(tail);
        let mut raw = Vec::new();
        let inbox = Inbox::admitting(&store, &admit);
        let rep = respond_exchange(
            &rcfg,
            inbox,
            &[],
            LinkSignals::default(),
            &input[..],
            &mut raw,
        )
        .await;
        // The responder's HELLO, then tagged frames (ERROR untagged).
        let mut out = Vec::new();
        let mut rd = &raw[..];
        while let Some(f) = read_raw_frame(&mut rd, !out.is_empty()).await {
            out.push((f[0], f));
        }
        assert_eq!(rep.peer_auth, PeerAuthStatus::Unauthenticated);
        // It answered the replay (CUSTODY for `held` and `refused`), but
        // reports no custody record: the integrator persists nothing.
        assert_eq!(out.iter().filter(|(t, _)| *t == wire::CUSTODY).count(), 1);
        assert!(rep.custody_given.is_empty(), "{:?}", rep.custody_given);
        assert!(!store.is_complete(&fp(&partial)));
        assert!(!store.is_complete(&fp(&zero)));
        assert_eq!(store.have(&fp(&partial)), partial.data.len() as u64);
        assert!(store.is_complete(&fp(&held)));
        assert_eq!(
            store.peek_offered(&bare.entry()).unwrap(),
            None,
            "no metadata written for a replay"
        );
        assert!(!store.is_complete(&fp(&fresh)));
        assert_eq!(store.have(&fp(&fresh)), 0);
        // Admission is asked (the WANT depends on it) with the report still
        // unauthenticated: what it records must wait for authentication.
        assert_eq!(*calls.lock().unwrap(), vec![refuse, fp(&fresh)]);
        assert!(
            matches!(
                rep.end,
                SessionEnd::LinkClosed { .. } | SessionEnd::SentError { code: 5, .. }
            ),
            "{}",
            rep.end
        );
    }

    // The same OFFER from the real caller: every record is reported once
    // it authenticates, and the deferred items are settled.
    let (c, r) = relayed_at_inbox(&ccfg, &items, &st.caller, &rcfg, &store, &admit).await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(r.peer_auth, authed(&n0));
    let mut got: Vec<(u64, CustodyStatus)> = r
        .custody_given
        .iter()
        .map(|e| (e.index, e.status))
        .collect();
    got.sort_by_key(|x| x.0);
    assert_eq!(
        got,
        vec![
            (0, CustodyStatus::Stored),
            (1, CustodyStatus::Stored),
            (2, CustodyStatus::Stored),
            (3, CustodyStatus::Stored),
            (4, CustodyStatus::Refused),
            (5, CustodyStatus::Stored),
        ]
    );
    assert_eq!(
        store.peek_offered(&bare.entry()).unwrap(),
        Some(CustodyStatus::Stored)
    );
    cleanup(&dir);
    cleanup(&kd);
}

/// A 0.3 session over a plain pipe, the responder with an admission check.
async fn relayed_at_inbox(
    ccfg: &CallerConfig,
    items: &[OutItem],
    cstore: &ItemStore,
    rcfg: &ResponderConfig,
    rstore: &ItemStore,
    admit: super::session::Admit<'_>,
) -> (CallerReport, ResponderReport) {
    let (a, b) = duplex(1 << 16);
    let (ar, aw) = split(a);
    let (br, bw) = split(b);
    let (c, r) = tokio::join!(
        call_exchange(
            ccfg,
            items,
            Some(Inbox::all(cstore)),
            LinkSignals::default(),
            ar,
            aw
        ),
        respond_exchange(
            rcfg,
            Inbox::admitting(rstore, admit),
            &[],
            LinkSignals::default(),
            br,
            bw
        ),
    );
    (c.expect("items accepted"), r)
}

#[tokio::test]
async fn v0_3_responder_bound_to_the_peer_it_serves() {
    let (kd, n0, n1) = lab_pair("v03-bound", now_secs());
    let (ccfg, mut rcfg) = auth_cfgs(&n0, &n1);
    let items = vec![item(10, 1, 1)];
    // Called as N2 (the TNC callsign that picks the outbox), but the HELLO
    // authenticates N0: ERROR 6, nothing moves.
    rcfg.peer = Some("N2".into());
    let st = stores("v03-bound-other");
    let (c, r) = relayed(&ccfg, &items, &st.caller, &rcfg, &st.responder, &[], pass()).await;
    assert!(
        matches!(r.end, SessionEnd::SentError { code: 6, .. }),
        "{}",
        r.end
    );
    assert!(
        matches!(c.end, SessionEnd::PeerError { code: 6, .. }),
        "{}",
        c.end
    );
    assert_eq!(r.peer_auth, PeerAuthStatus::Unauthenticated);
    assert_eq!(c.custody, vec![None]);
    assert!(!held(&st.responder, &items[0]));
    // Bound to the station the HELLO names: authenticated as usual.
    rcfg.peer = Some("N0".into());
    let st = stores("v03-bound-same");
    let (c, r) = relayed(&ccfg, &items, &st.caller, &rcfg, &st.responder, &[], pass()).await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(r.peer_auth, authed(&n0));
    assert!(held(&st.responder, &items[0]));
    cleanup(&kd);
}

/// Station #373: our own lab key is used as is until `not_after`; after
/// that `open` keeps the old pair aside and makes a fresh one.
#[test]
fn own_lab_key_past_not_after_is_remade() {
    use super::keydir::{pub_path, DEFAULT_VALID_SECS};
    let d = temp_dir("own-key-expiry");
    // 2026-12-01 00:00 UTC
    let made = 1_796_083_200;
    let k = LabKeys::open(&d, "N0", LabMode::Lab, made).unwrap();
    let first = k.own().public_bytes();
    let secret_text = std::fs::read_to_string(d.join("N0.secret")).unwrap();
    // Fresh, and on the last valid second: the same key, nothing moved.
    for now in [made + 1, made + DEFAULT_VALID_SECS] {
        let k = LabKeys::open(&d, "N0", LabMode::Lab, now).unwrap();
        assert_eq!(k.own().public_bytes(), first);
    }
    let names = |d: &Path| {
        let mut v: Vec<String> = std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    };
    assert_eq!(names(&d), ["N0.pub", "N0.secret"]);
    // One second later it is expired: remade, the old pair kept by date.
    let late = made + DEFAULT_VALID_SECS + 1;
    let k = LabKeys::open(&d, "N0", LabMode::Lab, late).unwrap();
    assert_ne!(k.own().public_bytes(), first);
    assert_eq!(
        names(&d),
        [
            "N0.pub",
            "N0.pub.expired-2026-12-08",
            "N0.secret",
            "N0.secret.expired-2026-12-08"
        ]
    );
    assert_eq!(
        std::fs::read_to_string(d.join("N0.secret.expired-2026-12-08")).unwrap(),
        secret_text
    );
    // The new key is valid a week from `late`, and is what a peer sees.
    let peer_dir = temp_dir("own-key-expiry-peer");
    LabKeys::open(&peer_dir, "N1", LabMode::Lab, late).unwrap();
    std::fs::copy(pub_path(&d, "N0"), pub_path(&peer_dir, "N0")).unwrap();
    let n1 = LabKeys::open(&peer_dir, "N1", LabMode::Lab, late).unwrap();
    let seen = n1.peer("N0", late).unwrap();
    assert_eq!(seen.public, k.own().public_bytes());
    assert_eq!(seen.key_id, k.key_id());
    assert_eq!(seen.not_after, late + DEFAULT_VALID_SECS);
    // The kept pair is not taken for a peer key, and a second expiry on the
    // same day takes the next free name.
    let again = late + DEFAULT_VALID_SECS + 1;
    LabKeys::open(&d, "N0", LabMode::Lab, again).unwrap();
    let k3 = LabKeys::open(&d, "N0", LabMode::Lab, again + DEFAULT_VALID_SECS + 1).unwrap();
    assert!(k3.peer("N0", again).is_err());
    let kept: Vec<String> = names(&d)
        .into_iter()
        .filter(|n| n.starts_with("N0.secret.expired-"))
        .collect();
    assert_eq!(kept.len(), 3, "{kept:?}");
    cleanup(&d);
    cleanup(&peer_dir);
}

/// Station #373: two expiries on one UTC day keep both old pairs, and no
/// secret bytes appear in the error a broken expired directory gives.
#[test]
fn own_lab_key_expiry_same_day_and_no_secret_in_errors() {
    use super::keydir::DEFAULT_VALID_SECS;
    let d = temp_dir("own-key-expiry-day");
    let made = 1_796_083_200;
    LabKeys::open(&d, "N0", LabMode::Lab, made).unwrap();
    let late = made + DEFAULT_VALID_SECS + 1;
    LabKeys::open(&d, "N0", LabMode::Lab, late).unwrap();
    // Make the new key expire on the same day by rewriting its not_after
    // (the .pub only; the secret is unchanged and still matches).
    let p = d.join("N0.pub");
    let text = std::fs::read_to_string(&p).unwrap();
    let na = text
        .lines()
        .find_map(|l| l.strip_prefix("not_after "))
        .unwrap()
        .to_string();
    std::fs::write(
        &p,
        text.replace(&format!("not_after {na}"), &format!("not_after {late}")),
    )
    .unwrap();
    let secret = std::fs::read_to_string(d.join("N0.secret")).unwrap();
    let secret = secret
        .lines()
        .find_map(|l| l.strip_prefix("secret "))
        .unwrap()
        .to_string();
    LabKeys::open(&d, "N0", LabMode::Lab, late + 60).unwrap();
    assert!(d.join("N0.secret.expired-2026-12-08").is_file());
    assert!(d.join("N0.secret.expired-2026-12-08.2").is_file());
    assert!(d.join("N0.pub.expired-2026-12-08.2").is_file());
    // A .pub that no longer matches the secret is refused, naming the file
    // and never the secret.
    let other = temp_dir("own-key-expiry-other");
    LabKeys::open(&other, "N0", LabMode::Lab, late).unwrap();
    std::fs::copy(other.join("N0.pub"), d.join("N0.pub")).unwrap();
    let e = LabKeys::open(&d, "N0", LabMode::Lab, late + 120).unwrap_err();
    assert!(e.contains("N0.pub") && e.contains("does not match"), "{e}");
    assert!(!e.contains(&secret), "{e}");
    cleanup(&d);
    cleanup(&other);
}

/// Station #373 (review F1): a crash between the two renames of an expired
/// pair leaves `N0.secret` with only `N0.pub.expired-<date>`. The next
/// start finishes moving the secret aside and makes a fresh pair.
#[test]
fn own_lab_key_retire_interrupted_between_renames_is_finished() {
    use super::keydir::{pub_path, DEFAULT_VALID_SECS};
    let d = temp_dir("own-key-retire-crash");
    let made = 1_796_083_200;
    let k = LabKeys::open(&d, "N0", LabMode::Lab, made).unwrap();
    let secret = std::fs::read_to_string(d.join("N0.secret")).unwrap();
    // The state after the .pub rename only.
    std::fs::rename(pub_path(&d, "N0"), d.join("N0.pub.expired-2026-12-08")).unwrap();
    let late = made + DEFAULT_VALID_SECS + 1;
    let fresh = LabKeys::open(&d, "N0", LabMode::Lab, late).unwrap();
    assert_ne!(fresh.own().public_bytes(), k.own().public_bytes());
    assert_eq!(
        std::fs::read_to_string(d.join("N0.secret.expired-2026-12-08")).unwrap(),
        secret
    );
    assert!(pub_path(&d, "N0").is_file());
    // A secret whose .pub is simply missing (the retired copy next to it
    // holds another key) is not moved aside: its .pub is rebuilt instead
    // (#374) and the same key stays in use.
    let lone = temp_dir("own-key-retire-lone");
    let kl = LabKeys::open(&lone, "N0", LabMode::Lab, now_secs()).unwrap();
    std::fs::remove_file(pub_path(&lone, "N0")).unwrap();
    std::fs::copy(
        d.join("N0.pub.expired-2026-12-08"),
        lone.join("N0.pub.expired-2026-12-08"),
    )
    .unwrap();
    let again = LabKeys::open(&lone, "N0", LabMode::Lab, now_secs()).unwrap();
    assert_eq!(again.own().public_bytes(), kl.own().public_bytes());
    assert!(lone.join("N0.secret").is_file());
    assert!(!lone.join("N0.secret.expired-2026-12-08").exists());
    cleanup(&d);
    cleanup(&lone);
}

/// Station #374: a `NAME.secret` whose `NAME.pub` is missing gets the
/// `.pub` rebuilt from it, with `not_after` a week after the secret was
/// made; a `.pub` that does not match its secret is still refused.
#[test]
fn missing_own_pub_is_rebuilt_from_the_secret() {
    use super::keydir::{pub_path, DEFAULT_VALID_SECS};
    let d = temp_dir("rebuild-pub");
    let k = LabKeys::open(&d, "N0", LabMode::Lab, now_secs()).unwrap();
    let original = std::fs::read_to_string(pub_path(&d, "N0")).unwrap();
    // Pretend the secret was made at a known time (one day ago, whole
    // seconds), then lose the .pub.
    let made = now_secs() - 24 * 3600;
    std::fs::File::options()
        .write(true)
        .open(d.join("N0.secret"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(made))
        .unwrap();
    std::fs::remove_file(pub_path(&d, "N0")).unwrap();
    let again = LabKeys::open(&d, "N0", LabMode::Lab, now_secs()).unwrap();
    assert_eq!(again.own().public_bytes(), k.own().public_bytes());
    assert_eq!(again.key_id(), k.key_id());
    let rebuilt = std::fs::read_to_string(pub_path(&d, "N0")).unwrap();
    let field = |t: &str, f: &str| {
        t.lines()
            .find_map(|l| l.strip_prefix(f))
            .unwrap()
            .to_string()
    };
    for f in ["station ", "key_id ", "public "] {
        assert_eq!(field(&rebuilt, f), field(&original, f), "{f}");
    }
    assert_eq!(
        field(&rebuilt, "not_after "),
        (made + DEFAULT_VALID_SECS).to_string()
    );
    // A peer reading the rebuilt file sees the same key.
    let peer = temp_dir("rebuild-pub-peer");
    LabKeys::open(&peer, "N1", LabMode::Lab, now_secs()).unwrap();
    std::fs::copy(pub_path(&d, "N0"), pub_path(&peer, "N0")).unwrap();
    let n1 = LabKeys::open(&peer, "N1", LabMode::Lab, now_secs()).unwrap();
    assert_eq!(
        n1.peer("N0", now_secs()).unwrap().public,
        k.own().public_bytes()
    );
    // A rebuilt .pub does not extend a key's life: a secret made more than
    // a week ago gets an expired .pub, which the next step remakes (#373).
    std::fs::File::options()
        .write(true)
        .open(d.join("N0.secret"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(made - DEFAULT_VALID_SECS))
        .unwrap();
    std::fs::remove_file(pub_path(&d, "N0")).unwrap();
    let remade = LabKeys::open(&d, "N0", LabMode::Lab, now_secs()).unwrap();
    assert_ne!(remade.own().public_bytes(), k.own().public_bytes());
    cleanup(&d);
    cleanup(&peer);
}

/// Station #374: an own `.pub` that does not match the secret is refused,
/// with its path in the error, and is not rebuilt.
#[test]
fn mismatched_own_pub_is_still_refused() {
    use super::keydir::pub_path;
    let d = temp_dir("mismatch-pub");
    let other = temp_dir("mismatch-pub-other");
    LabKeys::open(&d, "N0", LabMode::Lab, now_secs()).unwrap();
    LabKeys::open(&other, "N0", LabMode::Lab, now_secs()).unwrap();
    std::fs::copy(pub_path(&other, "N0"), pub_path(&d, "N0")).unwrap();
    let before = std::fs::read(pub_path(&d, "N0")).unwrap();
    let e = LabKeys::open(&d, "N0", LabMode::Lab, now_secs()).unwrap_err();
    let p = pub_path(&d, "N0").display().to_string();
    assert!(e.starts_with(&p) && e.contains("does not match"), "{e}");
    assert_eq!(std::fs::read(pub_path(&d, "N0")).unwrap(), before);
    cleanup(&d);
    cleanup(&other);
}

// --- Link-key rotation (station #336, ADR-026 §1 and §5) ------------------------------

/// N0 with key `a`, then rotated to key `b`; N1 holds one `N0.pub` listing
/// both. `a_not_after` overrides `a`'s validity in N1's copy. Returns (N0
/// keys on `a`, N0 keys on `b`, N1 keys, dirs to clean).
fn rotation(
    name: &str,
    a_not_after: Option<u64>,
) -> (
    Arc<LabKeys>,
    Arc<LabKeys>,
    Arc<LabKeys>,
    Vec<std::path::PathBuf>,
) {
    use super::keydir::pub_path;
    let (da, db, d1) = (
        temp_dir(&format!("{name}-a")),
        temp_dir(&format!("{name}-b")),
        temp_dir(&format!("{name}-n1")),
    );
    let now = now_secs();
    LabKeys::open(&da, "N0", LabMode::Lab, now).unwrap();
    LabKeys::open(&db, "N0", LabMode::Lab, now).unwrap();
    LabKeys::open(&d1, "N1", LabMode::Lab, now).unwrap();
    for d in [&da, &db] {
        std::fs::copy(pub_path(&d1, "N1"), pub_path(d, "N1")).unwrap();
    }
    let mut rec_a = std::fs::read_to_string(pub_path(&da, "N0")).unwrap();
    if let Some(t) = a_not_after {
        let old = rec_a
            .lines()
            .find(|l| l.starts_with("not_after "))
            .unwrap()
            .to_string();
        rec_a = rec_a.replace(&old, &format!("not_after {t}"));
    }
    let rec_b = std::fs::read_to_string(pub_path(&db, "N0")).unwrap();
    std::fs::write(pub_path(&d1, "N0"), format!("{rec_a}\n{rec_b}")).unwrap();
    let a = LabKeys::open(&da, "N0", LabMode::Lab, now).unwrap();
    let b = LabKeys::open(&db, "N0", LabMode::Lab, now).unwrap();
    let n1 = LabKeys::open(&d1, "N1", LabMode::Lab, now).unwrap();
    (a, b, n1, vec![da, db, d1])
}

#[tokio::test]
async fn rotation_either_key_id_authenticates_while_valid() {
    let (a, b, n1, dirs) = rotation("rot-both", None);
    assert_ne!(a.key_id(), b.key_id());
    // N1 knows both of N0's keys by id; calling N0 it would use the one
    // valid longest (here the later one, b).
    let now = now_secs();
    assert_eq!(
        n1.peer_key("N0", a.key_id(), now).unwrap().key_id,
        a.key_id()
    );
    assert_eq!(
        n1.peer_key("N0", b.key_id(), now).unwrap().key_id,
        b.key_id()
    );
    assert_eq!(
        n1.peer_key("N0", "lab-0000000000000000", now).unwrap_err(),
        super::keydir::KeyLookup::Unknown
    );
    assert_eq!(n1.peer("N0", now).unwrap().key_id, b.key_id());
    let items = vec![item(40, 1, 1)];
    for n0 in [&a, &b] {
        let (ccfg, mut rcfg) = auth_cfgs(n0, &n1);
        rcfg.peer_auth = PeerAuth::Require;
        let st = stores("rot-both");
        let (c, r) = relayed(&ccfg, &items, &st.caller, &rcfg, &st.responder, &[], pass()).await;
        assert_eq!(c.end, SessionEnd::Complete, "{}", n0.key_id());
        assert_eq!(r.peer_auth, authed(n0));
        assert!(held(&st.responder, &items[0]));
    }
    dirs.iter().for_each(|d| cleanup(d));
}

#[tokio::test]
async fn rotation_expired_key_under_require_is_unknown_and_the_item_stays_queued() {
    // N0's old key `a` expired long ago; `b` is still valid.
    let (a, b, n1, dirs) = rotation("rot-req", Some(1_000));
    let now = now_secs();
    assert_eq!(
        n1.peer_key("N0", a.key_id(), now).unwrap_err(),
        super::keydir::KeyLookup::Expired
    );
    let items = vec![item(40, 2, 1)];
    let (ccfg, mut rcfg) = auth_cfgs(&a, &n1);
    rcfg.peer_auth = PeerAuth::Require;
    let st = stores("rot-req");
    let (c, r) = relayed(&ccfg, &items, &st.caller, &rcfg, &st.responder, &[], pass()).await;
    assert!(
        matches!(&r.end, SessionEnd::SentError { code: 6, .. }),
        "{}",
        r.end
    );
    assert!(
        matches!(&c.end, SessionEnd::PeerError { code: 6, .. }),
        "{}",
        c.end
    );
    assert_eq!(c.custody, vec![None], "the item stays queued");
    assert!(!held(&st.responder, &items[0]));
    assert_eq!(r.peer_auth, PeerAuthStatus::Unauthenticated);
    // The same call on the new key authenticates.
    let (ccfg, _) = auth_cfgs(&b, &n1);
    let st = stores("rot-req-b");
    let (c, r) = relayed(&ccfg, &items, &st.caller, &rcfg, &st.responder, &[], pass()).await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(r.peer_auth, authed(&b));
    dirs.iter().for_each(|d| cleanup(d));
}

#[tokio::test]
async fn rotation_expired_key_under_prefer_moves_nothing() {
    let (a, _b, n1, dirs) = rotation("rot-prefer", Some(1_000));
    let items = vec![item(40, 3, 1)];
    // N0 on its expired key offers 0.3 with its ephemeral: the session
    // ends (ERROR 6), nothing moves (ADR-026 §4).
    let (ccfg, rcfg) = auth_cfgs(&a, &n1);
    assert_eq!(rcfg.peer_auth, PeerAuth::Prefer);
    let st = stores("rot-prefer-e");
    let (c, r) = relayed(&ccfg, &items, &st.caller, &rcfg, &st.responder, &[], pass()).await;
    assert!(
        matches!(&r.end, SessionEnd::SentError { code: 6, .. }),
        "{}",
        r.end
    );
    assert_eq!(c.custody, vec![None]);
    assert!(!held(&st.responder, &items[0]));
    // The same peer offering no 0.3 (no ephemeral): N1 still holds a valid
    // key for N0 (the new one), so the key-pinned refusal (Q40, ADR-026 §4)
    // answers the 0.2 session with ERROR 1 and nothing moves either. An
    // expired key is no way round authentication while a valid one is held.
    let mut ccfg = ccfg;
    ccfg.versions = vec![wire::V0_1, wire::V0_2];
    let st = stores("rot-prefer-02");
    let (c, r) = relayed_at(
        &ccfg,
        &items,
        &st.caller,
        &rcfg,
        &st.responder,
        &[],
        pass(),
        false,
    )
    .await;
    assert!(
        matches!(&c.end, SessionEnd::PeerError { code: 1, .. }),
        "{}",
        c.end
    );
    assert!(
        matches!(&r.end, SessionEnd::SentError { code: 1, .. }),
        "{}",
        r.end
    );
    assert_eq!(r.peer_auth, PeerAuthStatus::Unauthenticated);
    assert_eq!(c.custody, vec![None], "the item stays queued");
    assert!(!held(&st.responder, &items[0]));
    dirs.iter().for_each(|d| cleanup(d));
}

/// Station #336: a `.pub` with two records for one Station loads both; a
/// record for another Station, or a key id listed twice, is refused.
#[test]
fn rotation_pub_file_records_are_checked() {
    use super::keydir::pub_path;
    let (_a, _b, _n1, dirs) = rotation("rot-file", None);
    let d1 = &dirs[2];
    let two = std::fs::read_to_string(pub_path(d1, "N0")).unwrap();
    let first = two.split("\n\n").next().unwrap().to_string();
    // Same key twice.
    std::fs::write(pub_path(d1, "N0"), format!("{first}\n{first}")).unwrap();
    let e = LabKeys::open(d1, "N1", LabMode::Lab, now_secs()).unwrap_err();
    assert!(e.contains("key_id listed twice"), "{e}");
    // A second record naming another station.
    let other = first.replace("station N0", "station N9");
    std::fs::write(pub_path(d1, "N0"), format!("{first}\n{other}")).unwrap();
    let e = LabKeys::open(d1, "N1", LabMode::Lab, now_secs()).unwrap_err();
    assert!(e.contains("file name"), "{e}");
    // Text before the first record.
    std::fs::write(pub_path(d1, "N0"), format!("junk\n{two}")).unwrap();
    assert!(LabKeys::open(d1, "N1", LabMode::Lab, now_secs()).is_err());
    std::fs::write(pub_path(d1, "N0"), &two).unwrap();
    LabKeys::open(d1, "N1", LabMode::Lab, now_secs()).unwrap();
    dirs.iter().for_each(|d| cleanup(d));
}

/// #374 review N1: key files are written to a temp file and hard-linked
/// into place, so no empty or truncated `NAME.pub` (which failed every
/// later start) is ever published. A temp file left by a crash is never
/// read as a peer key, and an existing key file is never written over.
#[test]
fn lab_key_writes_leave_no_partial_key_file() {
    use super::keydir::{pub_path, write_new};
    let d = temp_dir("keys-atomic");
    // Leftovers of a crash before a key file was published: they are never
    // read as keys and do not stop a start.
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("N0.secret.tmp.1.0"), b"half a secr").unwrap();
    std::fs::write(d.join("N0.pub.tmp.1.1"), b"").unwrap();
    std::fs::write(d.join("N9.pub.tmp.1.2"), b"not a key").unwrap();
    let k = LabKeys::open(&d, "N0", LabMode::Lab, now_secs()).unwrap();
    assert!(
        k.peer("N9", now_secs()).is_err(),
        "a temp file is not a peer key"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(d.join("N0.secret"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // Only the three leftovers and the two key files: no temp file of ours.
    let mut names: Vec<String> = std::fs::read_dir(&d)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "N0.pub",
            "N0.pub.tmp.1.1",
            "N0.secret",
            "N0.secret.tmp.1.0",
            "N9.pub.tmp.1.2"
        ]
    );

    // A key file is never written over: the write fails, the file keeps
    // every byte, and no temp file is left (#436 review B1).
    let secret = d.join("N0.secret");
    let before = std::fs::read(&secret).unwrap();
    let e = write_new(&secret, b"another secret", true).unwrap_err();
    assert!(e.contains("N0.secret"), "{e}");
    assert_eq!(std::fs::read(&secret).unwrap(), before);
    assert_eq!(std::fs::read_dir(&d).unwrap().count(), 5);

    // Once the .pub is gone the next start rebuilds the same key.
    std::fs::remove_file(pub_path(&d, "N0")).unwrap();
    let again = LabKeys::open(&d, "N0", LabMode::Lab, now_secs()).unwrap();
    assert_eq!(again.own().public_bytes(), k.own().public_bytes());
    cleanup(&d);
}

/// Two starts of one Station on a fresh key directory at the same moment
/// leave a directory that opens: one start's key is kept whole, never one
/// start's secret beside the other's `.pub` (#436 review B1).
#[test]
fn simultaneous_first_starts_keep_one_whole_key() {
    for round in 0..400 {
        let d = temp_dir(&format!("keys-race-{round}"));
        std::fs::create_dir_all(&d).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let starts: Vec<_> = (0..2)
            .map(|_| {
                let (d, barrier) = (d.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    // One may fail on the other's half-made pair; that is fine.
                    let _ = LabKeys::open(&d, "N0", LabMode::Lab, now_secs());
                })
            })
            .collect();
        for s in starts {
            s.join().unwrap();
        }
        if let Err(e) = LabKeys::open(&d, "N0", LabMode::Lab, now_secs()) {
            panic!("round {round}: the key directory no longer opens: {e}");
        }
        cleanup(&d);
    }
}

// --- Key-pinned refusal under `prefer` (owner-confirmed Q40, ADR-026 §4) -------------

/// A side that lists 0.3 and holds a valid link key for the peer refuses a
/// session negotiated below 0.3 under `prefer` (ERROR 1, nothing moves),
/// whichever side is pinned and on every band. The refusing side's report
/// names the key file; the wire reason does not.
#[tokio::test]
async fn q40_key_pinned_side_refuses_a_session_below_0_3() {
    let (kd, n0, n1) = lab_pair("q40", now_secs());
    for band in [0u8, 1, 2, 3] {
        let items = vec![item(30, band, band)];
        // The pinned side meets a peer that lists 0.2 only (as after 0.3
        // was stripped from its HELLO): caller pinned, then responder.
        for pinned_caller in [true, false] {
            let (mut ccfg, mut rcfg) = auth_cfgs(&n0, &n1);
            ccfg.band = band;
            rcfg.band = band;
            rcfg.accepted_bands = [true; 4];
            assert_eq!(ccfg.peer_auth, PeerAuth::Prefer);
            if pinned_caller {
                rcfg.versions = vec![wire::V0_1, wire::V0_2];
            } else {
                ccfg.versions = vec![wire::V0_1, wire::V0_2];
            }
            let st = stores("q40");
            let (c, r) = relayed_at(
                &ccfg,
                &items,
                &st.caller,
                &rcfg,
                &st.responder,
                &[],
                pass(),
                false,
            )
            .await;
            let (refuser, other) = if pinned_caller {
                (&c.end, &r.end)
            } else {
                (&r.end, &c.end)
            };
            // The local report names the key file; the wire reason does
            // not say which keys are held (station #397).
            match refuser {
                SessionEnd::SentError { code: 1, reason } => {
                    let named = if pinned_caller { "N1.pub" } else { "N0.pub" };
                    assert!(reason.starts_with(KEY_PINNED_WIRE_REASON), "{reason}");
                    assert!(reason.contains(named), "{reason}");
                }
                e => panic!("band {band} pinned_caller {pinned_caller}: {e}"),
            }
            assert_wire_reason_is_generic(other);
            assert_eq!(c.custody, vec![None], "the item stays queued");
            assert!(!held(&st.responder, &items[0]));
        }
    }
    cleanup(&kd);
}

/// The peer of a key-pinned refusal got exactly the generic ERROR 1
/// reason: no key file, no station, nothing about which keys are held.
fn assert_wire_reason_is_generic(end: &SessionEnd) {
    match end {
        SessionEnd::PeerError { code: 1, reason } => {
            assert_eq!(reason, KEY_PINNED_WIRE_REASON);
            for leak in [".pub", "N0", "N1", "key held"] {
                assert!(!reason.contains(leak), "{reason}");
            }
        }
        e => panic!("expected the peer to get ERROR 1, got {e}"),
    }
}

/// A HELLO frame rewritten as a relay that strips 0.3 would: the same
/// station, band and sealing, versions 0.1 and 0.2 only, and no 0.3
/// handshake fields (key id, ephemeral, tag).
fn strip_to_0_2(frame: &[u8]) -> Vec<u8> {
    let mut r = wire::Reader::new(&frame[1..]);
    let len = r.varint().unwrap() as usize;
    let body = &frame[frame.len() - len..];
    let mut h = Hello::decode(body).unwrap();
    assert!(h.versions.contains(&wire::V0_3), "not a 0.3 HELLO");
    h.versions = vec![wire::V0_1, wire::V0_2];
    h.encode()
}

/// The real attack path (Gaeta's #393 note N2): an on-path relay rewrites
/// a genuine 0.3 HELLO, with its key id, ephemeral and tag, into a plain
/// 0.2 HELLO. Whichever direction it rewrites, the side that holds the
/// other's key refuses with ERROR 1 and nothing moves.
#[tokio::test]
async fn q40_relay_that_rewrites_a_0_3_hello_to_0_2_is_refused() {
    let (kd, n0, n1) = lab_pair("q40-relay", now_secs());
    let items = vec![item(30, 7, 1)];
    for toward in [Dir::ToResponder, Dir::ToCaller] {
        let (ccfg, rcfg) = auth_cfgs(&n0, &n1);
        assert_eq!(ccfg.peer_auth, PeerAuth::Prefer);
        assert_eq!(rcfg.peer_auth, PeerAuth::Prefer);
        let st = stores("q40-relay");
        let rewrite = hook(move |d, n, f| {
            if f.is_empty() {
                vec![]
            } else if d == toward && n == 0 {
                vec![strip_to_0_2(&f)]
            } else {
                vec![f]
            }
        });
        let (c, r) = relayed_at(
            &ccfg,
            &items,
            &st.caller,
            &rcfg,
            &st.responder,
            &[],
            rewrite,
            // Both sides start at 0.3, so every frame after the HELLOs
            // except ERROR carries a tag: the relay must expect them.
            true,
        )
        .await;
        // The side that received the rewritten HELLO refuses.
        let (refuser, other, named) = match toward {
            Dir::ToResponder => (&r.end, &c.end, "N0.pub"),
            Dir::ToCaller => (&c.end, &r.end, "N1.pub"),
        };
        match refuser {
            SessionEnd::SentError { code: 1, reason } => {
                assert!(reason.starts_with(KEY_PINNED_WIRE_REASON), "{reason}");
                assert!(reason.contains(named), "{reason}");
            }
            e => panic!("{toward:?}: {e}"),
        }
        assert_wire_reason_is_generic(other);
        assert_ne!(c.version, Some((0, 2)), "{toward:?}");
        assert_eq!(c.custody, vec![None], "the item stays queued");
        assert!(!held(&st.responder, &items[0]));
    }
    cleanup(&kd);
}

/// Caller side of an expired key (ADR-026 Q40): a caller whose copy of the
/// peer's key has expired does not list 0.3 and is not pinned. If the
/// responder's copy of the caller's key has expired too, they run an
/// unauthenticated 0.2 session under `prefer`. If the responder still holds
/// a valid key for the caller, the responder is pinned and refuses.
#[tokio::test]
async fn q40_caller_with_an_expired_key() {
    // Both copies expired: keys made at t=1000, the session runs now.
    let d = temp_dir("q40-cexp");
    LabKeys::open(&d, "N0", LabMode::Lab, 1_000).unwrap();
    let n1 = LabKeys::open(&d, "N1", LabMode::Lab, 1_000).unwrap();
    let n0 = LabKeys::open(&d, "N0", LabMode::Lab, 1_000).unwrap();
    let items = vec![item(30, 8, 1)];
    let (ccfg, rcfg) = auth_cfgs(&n0, &n1);
    let st = stores("q40-cexp");
    let (c, r) = relayed_at(
        &ccfg,
        &items,
        &st.caller,
        &rcfg,
        &st.responder,
        &[],
        pass(),
        false,
    )
    .await;
    assert_eq!(c.end, SessionEnd::Complete, "{}", c.end);
    assert_eq!(c.version, Some((0, 2)));
    assert_eq!(c.peer_auth, PeerAuthStatus::Unauthenticated);
    assert_eq!(r.peer_auth, PeerAuthStatus::Unauthenticated);
    assert!(c.all_stored());
    cleanup(&d);

    // Only the caller's copy expired: N1 made at t=1000 and loaded by N0,
    // then N1 remade (its own key was past not_after) and holding N0's
    // valid key. The responder is pinned to N0 and refuses.
    let d = temp_dir("q40-cexp2");
    LabKeys::open(&d, "N1", LabMode::Lab, 1_000).unwrap();
    let n0 = LabKeys::open(&d, "N0", LabMode::Lab, now_secs()).unwrap();
    let n1 = LabKeys::open(&d, "N1", LabMode::Lab, now_secs()).unwrap();
    let (ccfg, rcfg) = auth_cfgs(&n0, &n1);
    let st = stores("q40-cexp2");
    let (c, r) = relayed_at(
        &ccfg,
        &items,
        &st.caller,
        &rcfg,
        &st.responder,
        &[],
        pass(),
        false,
    )
    .await;
    match &r.end {
        SessionEnd::SentError { code: 1, reason } => assert!(reason.contains("N0.pub"), "{reason}"),
        e => panic!("responder: {e}"),
    }
    assert_wire_reason_is_generic(&c.end);
    assert_eq!(c.custody, vec![None], "the item stays queued");
    assert!(!held(&st.responder, &items[0]));
    cleanup(&d);
}

/// The pin needs a valid key: with the peer's key expired, a `prefer`
/// side still falls back to an unauthenticated 0.2 session, and `off`
/// never pins.
#[tokio::test]
async fn q40_no_pin_without_a_valid_key_or_under_off() {
    // N0's key expired: N1 (responder) is not pinned to N0.
    let (kd, n0, n1) = lab_pair("q40-exp", 1_000);
    let items = vec![item(30, 5, 1)];
    let (mut ccfg, rcfg) = auth_cfgs(&n0, &n1);
    ccfg.versions = vec![wire::V0_1, wire::V0_2];
    let st = stores("q40-exp");
    let (c, r) = relayed_at(
        &ccfg,
        &items,
        &st.caller,
        &rcfg,
        &st.responder,
        &[],
        pass(),
        false,
    )
    .await;
    assert_eq!(c.end, SessionEnd::Complete, "{}", c.end);
    assert_eq!(r.version, Some((0, 2)));
    assert_eq!(r.peer_auth, PeerAuthStatus::Unauthenticated);
    cleanup(&kd);
    // Valid keys both ways, but the pinned side runs `off`: 0.2 session.
    let (kd, n0, n1) = lab_pair("q40-off", now_secs());
    let (mut ccfg, mut rcfg) = auth_cfgs(&n0, &n1);
    rcfg.peer_auth = PeerAuth::Off;
    ccfg.versions = vec![wire::V0_1, wire::V0_2];
    let st = stores("q40-off");
    let (c, _) = relayed_at(
        &ccfg,
        &items,
        &st.caller,
        &rcfg,
        &st.responder,
        &[],
        pass(),
        false,
    )
    .await;
    assert_eq!(c.end, SessionEnd::Complete, "{}", c.end);
    assert_eq!(c.version, Some((0, 2)));
    cleanup(&kd);
}

// --- Receiver content check (station #270) -----------------------------------

/// Station #270: a receiver content check refuses an item it could never
/// deliver with CUSTODY 2 and keeps none of its bytes.
mod content_check {
    use super::*;

    /// Refuses an item whose first byte is 0xBB (`item(_, 0xBB, _)`).
    fn readable(_: &OfferEntry, d: &[u8]) -> bool {
        d.first() != Some(&0xBB)
    }

    fn fp(it: &OutItem) -> wire::Fingerprint {
        wire::fingerprint(&it.data)
    }

    /// Names in `dir` that start with the item's fingerprint: its copy, its
    /// partial and its metadata.
    fn files_for(dir: &Path, it: &OutItem) -> Vec<String> {
        let hex: String = fp(it).iter().map(|b| format!("{b:02x}")).collect();
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(&hex))
            .collect();
        v.sort();
        v
    }

    #[tokio::test]
    async fn unreadable_items_get_custody_2_on_both_paths_and_nothing_is_kept() {
        let (cd, rd) = (temp_dir("chk-c"), temp_dir("chk-r"));
        let (cstore, rstore) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
        // Up: answered by the responder. Down: pulled by the caller at 0.2.
        let up = vec![item(5_000, 1, 1), item(4_000, 0xBB, 1), item(0, 0, 1)];
        let down = vec![item(3_000, 2, 1), item(6_000, 0xBB, 1)];
        let ccfg = CallerConfig::new("BOAT", 1, false);
        let rcfg = ResponderConfig::new("SHORE", 1, false);
        let (c, r) = exchange(
            &ccfg,
            &up,
            Some(Inbox::all(&cstore).checking(&readable)),
            &rcfg,
            Inbox::all(&rstore).checking(&readable),
            &down,
        )
        .await;
        assert_eq!(c.end, SessionEnd::Complete);
        assert_eq!(r.end, SessionEnd::Complete);
        assert_eq!(c.version, Some((0, 2)));
        let (st, rf) = (Some(CustodyStatus::Stored), Some(CustodyStatus::Refused));
        assert_eq!(c.custody, vec![st, rf, st]);
        assert_eq!(r.outbound_custody, vec![st, rf]);
        // The refused items moved in full (the check reads whole items) and
        // left nothing behind: no copy, no partial, no metadata.
        assert_eq!(c.item_bytes_sent, 9_000);
        assert_eq!(r.item_bytes_sent, 9_000);
        for (store, dir, good, bad) in [
            (&rstore, &rd, &up[0], &up[1]),
            (&cstore, &cd, &down[0], &down[1]),
        ] {
            assert!(store.is_complete(&fp(good)));
            assert!(!store.is_complete(&fp(bad)));
            assert_eq!(store.have(&fp(bad)), 0);
            assert_eq!(files_for(dir, bad), Vec::<String>::new());
        }
        let refused = |events: &[super::super::session::CustodyEvent]| -> Vec<u64> {
            events
                .iter()
                .filter(|e| e.status == CustodyStatus::Refused)
                .map(|e| e.index)
                .collect()
        };
        assert_eq!(refused(&r.custody_given), vec![1]);
        assert_eq!(refused(&c.custody_given), vec![1]);

        // The sender kept them, so a later session can try again: with no
        // check (the default) the same items are stored as before #270.
        let (c, r) = exchange(
            &ccfg,
            &up,
            Some(Inbox::all(&cstore)),
            &rcfg,
            Inbox::all(&rstore),
            &down,
        )
        .await;
        assert!(c.all_stored(), "{:?}", c.custody);
        assert_eq!(r.outbound_custody, vec![st, st]);
        assert!(rstore.is_complete(&fp(&up[1])));
        assert!(cstore.is_complete(&fp(&down[1])));
        cleanup(&cd);
        cleanup(&rd);
    }

    #[tokio::test]
    async fn partials_resume_unchanged_and_an_unreadable_one_is_dropped() {
        let (cd, rd) = (temp_dir("chk-pc"), temp_dir("chk-pr"));
        let (cstore, rstore) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
        let good = item(8_000, 3, 1);
        let bad = item(8_000, 0xBB, 1);
        let held_bad = item(2_000, 0xBB, 1);
        // Half of each item arrived in an earlier session; every byte of
        // `held_bad` arrived but was never verified (settled without a
        // transfer).
        rstore.write(&fp(&good), 0, &good.data[..4_000]).unwrap();
        rstore.write(&fp(&bad), 0, &bad.data[..4_000]).unwrap();
        rstore.write(&fp(&held_bad), 0, &held_bad.data).unwrap();
        let up = vec![good.clone(), bad.clone(), held_bad.clone()];
        let ccfg = CallerConfig::new("BOAT", 1, false);
        let rcfg = ResponderConfig::new("SHORE", 1, false);
        let (c, r) = exchange(
            &ccfg,
            &up,
            Some(Inbox::all(&cstore)),
            &rcfg,
            Inbox::all(&rstore).checking(&readable),
            &[],
        )
        .await;
        assert_eq!(c.end, SessionEnd::Complete);
        assert_eq!(r.end, SessionEnd::Complete);
        let (st, rf) = (Some(CustodyStatus::Stored), Some(CustodyStatus::Refused));
        assert_eq!(c.custody, vec![st, rf, rf]);
        // Resume moved only the missing halves; `held_bad` moved nothing.
        assert_eq!(c.item_bytes_sent, 8_000);
        assert!(rstore.is_complete(&fp(&good)));
        for it in [&bad, &held_bad] {
            assert!(!rstore.is_complete(&fp(it)));
            assert_eq!(files_for(&rd, it), Vec::<String>::new());
        }
        cleanup(&cd);
        cleanup(&rd);
    }

    #[tokio::test]
    async fn v0_3_responder_checks_transferred_and_deferred_items() {
        let (kd, n0, n1) = lab_pair("v03-chk", now_secs());
        let (ccfg, rcfg) = auth_cfgs(&n0, &n1);
        let st = stores("v03-chk");
        let good = item(3_000, 4, 1);
        let bad = item(3_000, 0xBB, 1);
        let held_bad = item(1_000, 0xBB, 1);
        // Every byte of `held_bad` is held but unverified: a 0.3 responder
        // settles it only once the OFFER is authenticated.
        st.responder
            .write(&fp(&held_bad), 0, &held_bad.data)
            .unwrap();
        let items = vec![good.clone(), bad.clone(), held_bad.clone()];
        let (a, b) = duplex(1 << 16);
        let (ar, aw) = split(a);
        let (br, bw) = split(b);
        let (c, r) = tokio::join!(
            call_exchange(&ccfg, &items, None, LinkSignals::default(), ar, aw),
            respond_exchange(
                &rcfg,
                Inbox::all(&st.responder).checking(&readable),
                &[],
                LinkSignals::default(),
                br,
                bw
            ),
        );
        let c = c.expect("items accepted");
        assert_eq!(c.version, Some((0, 3)));
        assert_eq!(c.end, SessionEnd::Complete, "{}", c.end);
        assert_eq!(r.end, SessionEnd::Complete, "{}", r.end);
        let (s, rf) = (Some(CustodyStatus::Stored), Some(CustodyStatus::Refused));
        assert_eq!(c.custody, vec![s, rf, rf]);
        assert!(st.responder.is_complete(&fp(&good)));
        for it in [&bad, &held_bad] {
            assert!(!st.responder.is_complete(&fp(it)));
            assert_eq!(st.responder.have(&fp(it)), 0);
        }
        for d in &st.dirs {
            cleanup(d);
        }
        cleanup(&kd);
    }
}

// Station #223: the small store and wire helpers the first coverage report
// (#120) showed at 0%: `ItemStore::complete_fingerprints`, `ItemStore::dir`
// and `wire::type_name`.
mod store_and_wire_helpers {
    use super::super::store::{temp_dir, ItemStore};
    use super::super::wire::{
        self, fingerprint, type_name, BYE, CUSTODY, END, ERROR, HELLO, ITEM, OFFER, PROGRESS, WANT,
    };
    use std::fs;

    /// Store `data` as a complete item the way a session does: write the
    /// partial file, then finish it against its fingerprint.
    fn store_complete(store: &ItemStore, data: &[u8]) -> wire::Fingerprint {
        let fp = fingerprint(data);
        store.write(&fp, 0, data).unwrap();
        assert_eq!(
            store.finish(&fp, data.len() as u64).unwrap(),
            wire::CustodyStatus::Stored
        );
        fp
    }

    fn name_of(store: &ItemStore, fp: &wire::Fingerprint) -> String {
        store
            .complete_path(fp)
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn dir_is_the_directory_the_store_was_opened_on() {
        let d = temp_dir("helpers-dir");
        let store = ItemStore::open(&d).unwrap();
        assert_eq!(store.dir(), d.as_path());
        // Every item path lives directly under it.
        let fp = fingerprint(b"x");
        assert_eq!(store.complete_path(&fp).parent(), Some(store.dir()));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn complete_fingerprints_lists_only_complete_items_sorted() {
        let d = temp_dir("helpers-fps");
        let store = ItemStore::open(&d).unwrap();
        assert!(store.complete_fingerprints().unwrap().is_empty());

        let mut complete: Vec<wire::Fingerprint> = [&b"charlie"[..], b"alpha", b"bravo", b""]
            .into_iter()
            .map(|data| store_complete(&store, data))
            .collect();

        // A partial item (written, never finished) is not complete.
        let partial = fingerprint(b"still arriving");
        store.write(&partial, 0, b"still").unwrap();
        assert!(d
            .join(format!("{}.part", name_of(&store, &partial)))
            .exists());

        // Unrelated entries: metadata and temp files, names that are not
        // exactly 32 lowercase hex digits, and a directory with an item name.
        let some = name_of(&store, &complete[0]);
        fs::write(d.join(format!("{some}.meta")), b"{}").unwrap();
        fs::write(d.join(".0123.meta.tmp"), b"").unwrap();
        fs::write(d.join("notes.txt"), b"").unwrap();
        // Upper case of a name the store does not hold, so a case-insensitive
        // file system (macOS, Windows) cannot fold it onto a real item.
        let upper = name_of(&store, &fingerprint(b"not stored")).to_uppercase();
        assert_ne!(upper, upper.to_lowercase(), "the name has hex letters");
        fs::write(d.join(upper), b"").unwrap();
        fs::write(d.join(&some[..31]), b"").unwrap();
        fs::write(d.join(format!("{some}0")), b"").unwrap();
        fs::write(d.join(format!("{}g", &some[..31])), b"").unwrap();
        let dir_fp = fingerprint(b"a directory, not an item");
        fs::create_dir(d.join(name_of(&store, &dir_fp))).unwrap();

        complete.sort();
        let listed = store.complete_fingerprints().unwrap();
        assert_eq!(
            listed, complete,
            "only the four finished items, in byte order"
        );
        assert!(listed.windows(2).all(|w| w[0] < w[1]));
        assert!(!listed.contains(&partial));
        assert!(!listed.contains(&dir_fp));

        // Finishing the partial item makes it complete.
        store.write(&partial, 5, b" arriving").unwrap();
        assert_eq!(
            store.finish(&partial, 14).unwrap(),
            wire::CustodyStatus::Stored
        );
        complete.push(partial);
        complete.sort();
        assert_eq!(store.complete_fingerprints().unwrap(), complete);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn complete_fingerprints_of_a_missing_directory_is_an_error() {
        let d = temp_dir("helpers-gone");
        let store = ItemStore::open(&d).unwrap();
        fs::remove_dir_all(&d).unwrap();
        assert!(store.complete_fingerprints().is_err());
    }

    #[test]
    fn type_name_names_every_message_type_and_falls_back_to_unknown() {
        let named = [
            (HELLO, "HELLO"),
            (OFFER, "OFFER"),
            (WANT, "WANT"),
            (ITEM, "ITEM"),
            (END, "END"),
            (CUSTODY, "CUSTODY"),
            (BYE, "BYE"),
            (PROGRESS, "PROGRESS"),
            (ERROR, "ERROR"),
        ];
        for (t, name) in named {
            assert_eq!(type_name(t), name, "type {t:#04x}");
        }
        // Every other byte is unknown, including the gaps between the
        // defined types and the top of the range.
        for t in 0..=u8::MAX {
            if !named.iter().any(|(n, _)| *n == t) {
                assert_eq!(type_name(t), "unknown", "type {t:#04x}");
            }
        }
    }
}

// --- CUSTODY Stored only after the item is durable (station #251) ------------

/// Station #251: every CUSTODY Stored a side writes must come after the
/// store made that item durable. The store logs its durable points
/// (`store::durability`, test builds only) and a writer wrapper stamps each
/// CUSTODY frame as it leaves, on one shared sequence.
mod custody_after_durable {
    use super::super::store::durability;
    use super::*;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};
    use tokio::io::AsyncWrite;

    /// CUSTODY frames as they left one side: records, and when.
    type Sent = Arc<Mutex<Vec<(Vec<(u64, CustodyStatus)>, u64)>>>;

    /// Passes bytes through and stamps each CUSTODY frame once its last
    /// byte is written. A frame is type, varint length, body; from frame
    /// `tagged_from` on (0.3: after the HELLO) every frame but ERROR also
    /// carries a [`wire::TAG_LEN`]-byte tag after its body.
    struct Stamp<W> {
        inner: W,
        buf: Vec<u8>,
        sent: Sent,
        frames: usize,
        tagged_from: usize,
    }

    impl<W> Stamp<W> {
        /// Frames below 0.3: never tagged.
        fn untagged(inner: W, sent: Sent) -> Self {
            Self::tagged_from(inner, sent, usize::MAX)
        }

        fn tagged_from(inner: W, sent: Sent, tagged_from: usize) -> Self {
            Stamp {
                inner,
                buf: Vec::new(),
                sent,
                frames: 0,
                tagged_from,
            }
        }
    }

    fn varint(b: &[u8]) -> Option<(u64, usize)> {
        let mut n = 0u64;
        for (k, &x) in b.iter().enumerate().take(10) {
            n |= u64::from(x & 0x7f) << (7 * k);
            if x & 0x80 == 0 {
                return Some((n, k + 1));
            }
        }
        None
    }

    impl<W: AsyncWrite + Unpin> AsyncWrite for Stamp<W> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            data: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let this = &mut *self;
            let r = Pin::new(&mut this.inner).poll_write(cx, data);
            if let Poll::Ready(Ok(n)) = r {
                this.buf.extend_from_slice(&data[..n]);
                while let Some((len, k)) = this.buf.get(1..).and_then(varint) {
                    let body_end = 1 + k + len as usize;
                    let tag = this.frames >= this.tagged_from && this.buf[0] != wire::ERROR;
                    let end = body_end + if tag { wire::TAG_LEN } else { 0 };
                    if this.buf.len() < end {
                        break;
                    }
                    if this.buf[0] == wire::CUSTODY {
                        let recs = wire::decode_custody(&this.buf[1 + k..body_end]).unwrap();
                        let at = durability::tick();
                        this.sent.lock().unwrap().push((recs, at));
                    }
                    this.buf.drain(..end);
                    this.frames += 1;
                }
            }
            r
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// Every Stored record in `sent` names an item of `offered` that
    /// `store` made durable in this session (after `start`) and before the
    /// frame left. An item held from before is confirmed again in the
    /// session (`confirm_offered` syncs the directory), so it counts only
    /// for that later point. Returns how many.
    fn check_stored_after_durable(
        sent: &Sent,
        offered: &[OutItem],
        store: &ItemStore,
        start: u64,
    ) -> usize {
        let mut n = 0;
        for (recs, at) in sent.lock().unwrap().iter() {
            for (i, st) in recs {
                if *st != CustodyStatus::Stored {
                    continue;
                }
                let fp = wire::fingerprint(&offered[*i as usize].data);
                let times = durability::times(store.dir(), &fp);
                assert!(
                    times.iter().any(|t| start < *t && t < at),
                    "CUSTODY Stored for index {i} left at {at}, durable at {times:?} (session from {start})"
                );
                n += 1;
            }
        }
        n
    }

    async fn run(
        ccfg: &CallerConfig,
        up: &[OutItem],
        cstore: &ItemStore,
        rcfg: &ResponderConfig,
        rstore: &ItemStore,
        down: &[OutItem],
    ) -> (CallerReport, ResponderReport, Sent, Sent) {
        let (c_sent, r_sent) = (Sent::default(), Sent::default());
        let (a, b) = duplex(1 << 20);
        let (ar, aw) = split(a);
        let (br, bw) = split(b);
        let aw = Stamp::untagged(aw, c_sent.clone());
        let bw = Stamp::untagged(bw, r_sent.clone());
        let (c, r) = tokio::join!(
            call_exchange(
                ccfg,
                up,
                Some(Inbox::all(cstore)),
                LinkSignals::default(),
                ar,
                aw
            ),
            respond_exchange(
                rcfg,
                Inbox::all(rstore),
                down,
                LinkSignals::default(),
                br,
                bw
            )
        );
        (c.expect("items accepted"), r, c_sent, r_sent)
    }

    #[tokio::test]
    async fn custody_stored_leaves_only_after_the_item_is_durable() {
        for (name, version) in [("cad-02", wire::V0_2), ("cad-01", wire::V0_1)] {
            let st = stores(name);
            let dup = item(500, 4, 1);
            let held = item(300, 2, 1);
            let partial = item(9_000, 3, 1);
            // Several ITEM messages, a zero-length item, an item already
            // held (a repeat claim), a resumed partial and a duplicate.
            let up = vec![
                item(20_000, 1, 1),
                item(0, 0, 1),
                held.clone(),
                partial.clone(),
                dup.clone(),
                dup.clone(),
            ];
            let down = vec![item(15_000, 5, 1), item(10, 6, 1), item(0, 0, 1)];
            let fp = |it: &OutItem| wire::fingerprint(&it.data);
            st.responder.write(&fp(&held), 0, &held.data).unwrap();
            st.responder.finish_offered(&held.entry()).unwrap();
            st.responder
                .write(&fp(&partial), 0, &partial.data[..4_000])
                .unwrap();
            let mut ccfg = CallerConfig::new("BOAT", 1, false);
            let mut rcfg = ResponderConfig::new("SHORE", 1, false);
            ccfg.versions = vec![version];
            rcfg.versions = vec![version];
            let start = durability::tick();
            let (c, r, c_sent, r_sent) =
                run(&ccfg, &up, &st.caller, &rcfg, &st.responder, &down).await;
            // Ordering first, so a CUSTODY sent too early fails here even
            // if the session then breaks.
            let r_claims = check_stored_after_durable(&r_sent, &up, &st.responder, start);
            let c_claims = check_stored_after_durable(&c_sent, &down, &st.caller, start);
            assert_eq!(c.end, SessionEnd::Complete, "{name}");
            assert_eq!(r.end, SessionEnd::Complete, "{name}");
            assert_eq!(c.version, Some((0, version.minor)));
            assert!(c.all_stored(), "{name}: {:?}", c.custody);
            assert_eq!(r_claims, up.len(), "{name}: every up item claimed Stored");
            if version == wire::V0_2 {
                assert!(r
                    .outbound_custody
                    .iter()
                    .all(|s| *s == Some(CustodyStatus::Stored)));
                assert_eq!(
                    c_claims,
                    down.len(),
                    "{name}: every down item claimed Stored"
                );
            } else {
                assert_eq!(c_claims, 0, "{name}: 0.1 is one-way");
            }
            for d in &st.dirs {
                cleanup(d);
            }
        }
    }

    /// A 0.3 responder answers a held item from `peek_offered` while the
    /// OFFER is not yet authenticated (a replayed first flight here). That
    /// CUSTODY Stored must also come after the directory sync, as
    /// `confirm_offered` does: an item renamed in a session that crashed
    /// before `dir-synced` may not be on disk yet.
    #[tokio::test]
    async fn unauthenticated_0_3_answer_for_a_held_item_comes_after_the_sync() {
        let (kd, n0, n1) = lab_pair("cad-03", now_secs());
        let (ccfg, rcfg) = auth_cfgs(&n0, &n1);
        let held = item(200, 8, 1);
        let up = vec![held.clone()];
        // The caller's first flight (HELLO and OFFER), recorded off the link.
        let mut flight = Vec::new();
        let _ = call_exchange(
            &ccfg,
            &up,
            None,
            LinkSignals::default(),
            &b""[..],
            &mut flight,
        )
        .await;
        let dir = temp_dir("cad-03");
        let store = ItemStore::open(&dir).unwrap();
        let fp = wire::fingerprint(&held.data);
        store.write(&fp, 0, &held.data).unwrap();
        assert_eq!(
            store.finish_offered(&held.entry()).unwrap(),
            CustodyStatus::Stored
        );
        let sent = Sent::default();
        let start = durability::tick();
        let rep = respond_exchange(
            &rcfg,
            Inbox::all(&store),
            &[],
            LinkSignals::default(),
            &flight[..],
            Stamp::tagged_from(Vec::new(), sent.clone(), 1),
        )
        .await;
        assert_eq!(rep.version, Some((0, 3)));
        assert_eq!(rep.peer_auth, PeerAuthStatus::Unauthenticated);
        assert_eq!(check_stored_after_durable(&sent, &up, &store, start), 1);
        cleanup(&dir);
        cleanup(&kd);
    }
}

// --- station #339: lab-keygen ------------------------------------------------------------

#[test]
fn keygen_is_lab_only_never_replaces_and_returns_only_the_public_entry() {
    let d = temp_dir("keygen");
    let e = super::keydir::keygen(&d, "N0", LabMode::NotLab, 1000).unwrap_err();
    assert!(e.contains("outside lab mode"), "{e}");
    assert!(!d.join("N0.secret").exists());
    let public = super::keydir::keygen(&d, "N0", LabMode::Lab, 1000).unwrap();
    assert_eq!(public, std::fs::read_to_string(d.join("N0.pub")).unwrap());
    let secret = std::fs::read_to_string(d.join("N0.secret")).unwrap();
    let hex = secret
        .lines()
        .find_map(|l| l.strip_prefix("secret "))
        .unwrap();
    assert!(!public.contains(hex), "the secret is never returned");
    assert!(public.contains("not_after 605800"), "{public}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(d.join("N0.secret"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let e = super::keydir::keygen(&d, "N0", LabMode::Lab, 2000).unwrap_err();
    assert!(e.contains("already exists"), "{e}");
    assert_eq!(public, std::fs::read_to_string(d.join("N0.pub")).unwrap());
    // #443 review B1: a lone N1.pub (a copy, or its secret deleted) is
    // refused before anything is written, so no unmatched pair is left.
    std::fs::write(d.join("N1.pub"), public.replace("station N0", "station N1")).unwrap();
    let e = super::keydir::keygen(&d, "N1", LabMode::Lab, 2000).unwrap_err();
    assert!(e.contains("N1.pub: exists without N1.secret"), "{e}");
    assert!(e.contains("move it aside first"), "{e}");
    assert!(
        !d.join("N1.secret").exists(),
        "no secret beside the lone .pub"
    );
    cleanup(&d);
}

/// #443 review B1, the `LabKeys::open` path: a Station whose own `.pub` is
/// there without its secret refuses to start and writes no secret, so the
/// operator can move the `.pub` aside and start again cleanly.
#[test]
fn lone_own_pub_is_refused_and_no_secret_is_written() {
    let d = temp_dir("lone-pub");
    let public = super::keydir::keygen(&d, "N0", LabMode::Lab, now_secs()).unwrap();
    std::fs::remove_file(d.join("N0.secret")).unwrap();
    let e = LabKeys::open(&d, "N0", LabMode::Lab, now_secs()).unwrap_err();
    assert!(e.contains("N0.pub: exists without N0.secret"), "{e}");
    assert!(!d.join("N0.secret").exists());
    assert_eq!(public, std::fs::read_to_string(d.join("N0.pub")).unwrap());
    // Moved aside, the next start makes a fresh pair that opens.
    std::fs::rename(d.join("N0.pub"), d.join("N0.pub.old")).unwrap();
    LabKeys::open(&d, "N0", LabMode::Lab, now_secs()).unwrap();
    LabKeys::open(&d, "N0", LabMode::Lab, now_secs()).unwrap();
    cleanup(&d);
}

/// Two Stations each make a key with `keygen` on their own machine, swap
/// only the printed public entries, and authenticate at 0.3.
#[tokio::test]
async fn two_stations_set_up_with_keygen_authenticate() {
    let (d0, d1) = (temp_dir("keygen-n0"), temp_dir("keygen-n1"));
    let now = now_secs();
    let p0 = super::keydir::keygen(&d0, "N0", LabMode::Lab, now).unwrap();
    let p1 = super::keydir::keygen(&d1, "N1", LabMode::Lab, now).unwrap();
    std::fs::write(d0.join("N1.pub"), p1).unwrap();
    std::fs::write(d1.join("N0.pub"), p0).unwrap();
    let n0 = LabKeys::open(&d0, "N0", LabMode::Lab, now).unwrap();
    let n1 = LabKeys::open(&d1, "N1", LabMode::Lab, now).unwrap();
    let (ccfg, rcfg) = auth_cfgs(&n0, &n1);
    let st = stores("keygen");
    let items = vec![item(500, 1, 1)];
    let (c, r) = relayed(&ccfg, &items, &st.caller, &rcfg, &st.responder, &[], pass()).await;
    assert_eq!(c.end, SessionEnd::Complete, "{}", c.end);
    assert_eq!(c.version, Some((0, 3)));
    assert_eq!(c.peer_auth, authed(&n1));
    assert_eq!(r.peer_auth, authed(&n0));
    assert!(c.all_stored());
    cleanup(&d0);
    cleanup(&d1);
}

// --- daemon responder: run_responder against a fake TNC (#224) -----------------------

/// A Mercury-like TNC on two loopback ports: control on P, data on P+1.
async fn tnc_ports() -> (tokio::net::TcpListener, tokio::net::TcpListener) {
    loop {
        let control = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = control.local_addr().unwrap().port();
        if let Some(next) = port.checked_add(1) {
            if let Ok(data) = tokio::net::TcpListener::bind(("127.0.0.1", next)).await {
                return (control, data);
            }
        }
    }
}

/// One `\r`-terminated TNC command, without the `\r`.
async fn tnc_cmd<R: tokio::io::AsyncBufRead + Unpin>(control: &mut R) -> String {
    use tokio::io::AsyncBufReadExt;
    let mut line = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(20),
        control.read_until(b'\r', &mut line),
    )
    .await
    .expect("a TNC command in time")
    .unwrap();
    String::from_utf8(line)
        .unwrap()
        .trim_end_matches('\r')
        .to_string()
}

/// The daemon's settings for a responder named N1 on `tnc_port`.
fn daemon_config(store_dir: &Path, tnc_port: u16) -> OcpConfig {
    let mut c = OcpConfig::from_vars(&HashMap::new(), store_dir).unwrap();
    c.mode = OcpMode::Responder;
    c.tnc_port = tnc_port;
    c.mycall = "N1".into();
    c.store_dir = store_dir.to_path_buf();
    c.band = 1;
    c.accepted_bands = [true; 4];
    c
}

#[tokio::test]
async fn run_responder_returns_when_the_store_cannot_open() {
    // AC1: the store directory sits under a regular file, so it cannot be
    // created. The responder gives up before it touches the TNC.
    let dir = temp_dir("resp-nostore");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("not-a-dir");
    std::fs::write(&file, b"x").unwrap();
    let (ctl_l, _data_l) = tnc_ports().await;
    let port = ctl_l.local_addr().unwrap().port();

    let task = tokio::spawn(super::run_responder(daemon_config(
        &file.join("store"),
        port,
    )));
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("run_responder returned")
        .expect("and did not panic");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), ctl_l.accept())
            .await
            .is_err(),
        "no TNC connection without a store"
    );
    cleanup(&dir);
}

#[tokio::test]
async fn run_responder_returns_when_lab_link_keys_cannot_load() {
    // The second early return: the store opens, but the lab link keys do
    // not, so the responder stops before it touches the TNC.
    let dir = temp_dir("resp-nokeys");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("not-a-dir");
    std::fs::write(&file, b"x").unwrap();
    let (ctl_l, _data_l) = tnc_ports().await;
    let port = ctl_l.local_addr().unwrap().port();

    // Keys named outside lab mode are refused, and in lab mode a key
    // directory under a regular file cannot be created.
    let mut outside_lab = daemon_config(&dir.join("store-a"), port);
    outside_lab.lab_keys = Some(dir.join("keys"));
    let mut bad_dir = daemon_config(&dir.join("store-b"), port);
    bad_dir.lab = true;
    bad_dir.lab_keys = Some(file.join("keys"));
    for cfg in [outside_lab, bad_dir] {
        assert!(cfg.load_lab_keys().is_err());
        let store_dir = cfg.store_dir.clone();
        tokio::time::timeout(
            Duration::from_secs(10),
            tokio::spawn(super::run_responder(cfg)),
        )
        .await
        .expect("run_responder returned")
        .expect("and did not panic");
        assert!(store_dir.is_dir(), "the store opened first");
    }
    assert!(!dir.join("keys").exists(), "no keys made outside lab mode");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), ctl_l.accept())
            .await
            .is_err(),
        "no TNC connection without link keys"
    );
    cleanup(&dir);
}

#[tokio::test]
async fn run_responder_takes_one_item_from_an_inbound_session() {
    // AC2: one inbound call over the fake TNC delivers one item. It ends
    // complete in the store with one custody-given line, then the test
    // aborts the daemon task.
    let dir = temp_dir("resp-daemon");
    let store_dir = dir.join("ocp-store");
    let log = dir.join("ocp-custody-given.jsonl");
    let (ctl_l, data_l) = tnc_ports().await;
    let port = ctl_l.local_addr().unwrap().port();
    let it = item(3_000, 7, 1);
    let fp = wire::fingerprint(&it.data);

    let daemon = tokio::spawn(super::run_responder(daemon_config(&store_dir, port)));

    let (c, _) = tokio::time::timeout(Duration::from_secs(20), ctl_l.accept())
        .await
        .expect("the responder dialled the TNC")
        .unwrap();
    let mut control = tokio::io::BufReader::new(c);
    assert_eq!(tnc_cmd(&mut control).await, "MYCALL N1");
    assert_eq!(tnc_cmd(&mut control).await, "LISTEN ON");
    let (data, _) = tokio::time::timeout(Duration::from_secs(20), data_l.accept())
        .await
        .expect("the responder opened the data port")
        .unwrap();

    // A Station calls in: the TNC reports it, and the caller speaks OCP on
    // the data connection.
    control
        .get_mut()
        .write_all(b"CONNECTED N0 N1 2300\r")
        .await
        .unwrap();
    let (r, w) = data.into_split();
    let ccfg = CallerConfig::new("N0", 1, false);
    let rep = tokio::time::timeout(
        Duration::from_secs(20),
        call(
            &ccfg,
            std::slice::from_ref(&it),
            LinkSignals::default(),
            r,
            w,
        ),
    )
    .await
    .expect("the session ended")
    .expect("the item was accepted");
    assert_eq!(rep.end, SessionEnd::Complete);
    assert!(rep.all_stored(), "{:?}", rep.custody);
    assert_eq!(rep.peer_station.as_deref(), Some("N1"));

    // The session handler has returned (and written the log) when the
    // daemon asks the TNC to hang up.
    assert_eq!(tnc_cmd(&mut control).await, "DISCONNECT");
    control
        .get_mut()
        .write_all(b"DISCONNECTED\r")
        .await
        .unwrap();
    // It then opens a fresh data connection for the next call.
    let _next = tokio::time::timeout(Duration::from_secs(20), data_l.accept())
        .await
        .expect("the responder reopened the data port")
        .unwrap();
    daemon.abort();
    assert!(daemon.await.unwrap_err().is_cancelled());

    let store = ItemStore::open(&store_dir).unwrap();
    assert!(store.is_complete(&fp));
    assert_eq!(store.read_complete(&fp).unwrap(), it.data);
    assert_eq!(store.complete_fingerprints().unwrap(), [fp]);

    let text = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "{text}");
    let rec: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    let hex: String = fp.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(rec["fp"], hex);
    assert_eq!(rec["peer"], "N0");
    assert_eq!(rec["direction"], "answered");
    assert_eq!(rec["repeat"], false);
    assert_eq!(rec["status"], CustodyStatus::Stored as u8);
    cleanup(&dir);
}

// --- session report for the scheduler (station #667) ---------------------------

#[tokio::test]
async fn two_way_session_reports_bytes_received_and_five_turns() {
    let (cd, rd) = (temp_dir("667-2w-c"), temp_dir("667-2w-r"));
    let (cstore, rstore) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
    let up = vec![item(12_000, 1, 1), item(10, 2, 1)];
    let down = vec![item(30_000, 3, 1), item(700, 5, 1)];
    let ccfg = CallerConfig::new("BOAT", 1, false);
    let rcfg = ResponderConfig::new("SHORE", 1, false);
    let (c, r) = exchange(
        &ccfg,
        &up,
        Some(Inbox::all(&cstore)),
        &rcfg,
        Inbox::all(&rstore),
        &down,
    )
    .await;
    assert_eq!(
        (c.end.clone(), r.end.clone()),
        (SessionEnd::Complete, SessionEnd::Complete)
    );
    // Each side's received count is the other side's sent count.
    assert_eq!((c.item_bytes_sent, r.item_bytes_received), (12_010, 12_010));
    assert_eq!((r.item_bytes_sent, c.item_bytes_received), (30_700, 30_700));
    // ocp-draft §7.2: a whole 0.2 two-way session is five turnarounds,
    // and both sides see the same runs.
    assert_eq!(
        (c.turns, r.turns),
        (5, 5),
        "{:?} {:?}",
        c.timeline,
        r.timeline
    );

    // Nothing left to move: no bytes either way, the same five runs.
    let (c, r) = exchange(
        &ccfg,
        &up,
        Some(Inbox::all(&cstore)),
        &rcfg,
        Inbox::all(&rstore),
        &down,
    )
    .await;
    assert_eq!((c.item_bytes_received, r.item_bytes_received), (0, 0));
    assert_eq!((c.turns, r.turns), (5, 5));
    cleanup(&cd);
    cleanup(&rd);
}

#[tokio::test]
async fn interrupted_session_counts_the_bytes_it_stored() {
    // The responder→caller path dies after 11,000 bytes (as in
    // return_direction_drop_resumes_from_streamed_bytes).
    let (cd, rd) = (temp_dir("667-cut-c"), temp_dir("667-cut-r"));
    let (cstore, rstore) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
    let down = vec![item(20_000, 6, 1)];
    let (caller_end, mid_a) = duplex(1 << 20);
    let (mid_b, resp_end) = duplex(1 << 20);
    let (ar, aw) = split(caller_end);
    let (ma_r, ma_w) = split(mid_a);
    let (mb_r, mb_w) = split(mid_b);
    let (br, bw) = split(resp_end);
    throttle(ma_r, mb_w, 1 << 16, Duration::ZERO, None);
    throttle(mb_r, ma_w, 1 << 16, Duration::ZERO, Some(11_000));
    let (ccfg, rcfg) = (
        CallerConfig::new("BOAT", 1, false),
        ResponderConfig::new("SHORE", 1, false),
    );
    let (c, _) = tokio::join!(
        call_exchange(
            &ccfg,
            &[],
            Some(Inbox::all(&cstore)),
            LinkSignals::default(),
            ar,
            aw
        ),
        respond_exchange(
            &rcfg,
            Inbox::all(&rstore),
            &down,
            LinkSignals::default(),
            br,
            bw
        )
    );
    let c = c.unwrap();
    assert!(matches!(c.end, SessionEnd::LinkClosed { .. }));
    let kept = cstore.have(&wire::fingerprint(&down[0].data));
    assert!(kept > 0);
    assert_eq!(c.item_bytes_received, kept, "a partial item counts too");
    cleanup(&cd);
    cleanup(&rd);
}

#[tokio::test]
async fn preempt_ends_session_as_preempted() {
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
            preempt: Some(rx),
            ..Default::default()
        },
        ar,
        aw,
    )
    .await
    .unwrap();
    assert_eq!(rep.end, SessionEnd::Preempted { phase: "hello" });
    assert_eq!(
        rep.end.to_string(),
        "preempted by the scheduler in phase hello"
    );
}

/// A preempted session keeps what arrived, gives no custody for the
/// partial item, and the next call resumes from the stored offset
/// (OCP-1, OCP-2), at 0.2 and at 0.3.
async fn preempted_mid_item_resumes(
    name: &str,
    ccfg: CallerConfig,
    rcfg: ResponderConfig,
    after: Duration,
) {
    let dir = temp_dir(name);
    let store = ItemStore::open(&dir).unwrap();
    let it = item(16_000, 9, 1);
    let fp = wire::fingerprint(&it.data);
    // The uplink is slow (256 B / 20 ms); the scheduler takes the link
    // back from the responder `after`, mid-item.
    let (caller_end, mid_a) = duplex(1 << 20);
    let (mid_b, resp_end) = duplex(1 << 20);
    let (ar, aw) = split(caller_end);
    let (ma_r, ma_w) = split(mid_a);
    let (mb_r, mb_w) = split(mid_b);
    let (br, bw) = split(resp_end);
    throttle(ma_r, mb_w, 256, Duration::from_millis(20), None);
    throttle(mb_r, ma_w, 1 << 16, Duration::ZERO, None);
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        tokio::time::sleep(after).await;
        tx.send_replace(true);
        tokio::time::sleep(Duration::from_secs(60)).await;
    });
    let signals = LinkSignals {
        preempt: Some(rx),
        ..Default::default()
    };
    let (c, r) = tokio::join!(
        call(
            &ccfg,
            std::slice::from_ref(&it),
            LinkSignals::default(),
            ar,
            aw
        ),
        respond(&rcfg, &store, signals, br, bw)
    );
    let c = c.unwrap();
    assert_eq!(
        r.end,
        SessionEnd::Preempted { phase: "items" },
        "{:?}",
        r.timeline
    );
    assert!(r.custody_given.is_empty(), "{:?}", r.custody_given);
    assert_eq!(c.custody, vec![None], "no custody for a partial item");
    let kept = store.have(&fp);
    assert!(kept > 0 && kept < 16_000, "kept {kept}");
    assert_eq!(r.item_bytes_received, kept);
    assert!(!store.is_complete(&fp));

    // Next call: only the bytes not held are sent.
    let (c, r) = pair(&ccfg, std::slice::from_ref(&it), &rcfg, &store).await;
    assert!(c.all_stored());
    assert_eq!(c.item_bytes_sent, 16_000 - kept);
    assert_eq!(r.item_bytes_received, 16_000 - kept);
    assert_eq!(store.read_complete(&fp).unwrap(), it.data);
    cleanup(&dir);
}

#[tokio::test(start_paused = true)]
async fn preempted_mid_item_resumes_at_0_2() {
    preempted_mid_item_resumes(
        "667-pre-02",
        CallerConfig::new("N0", 1, false),
        ResponderConfig::new("N1", 1, false),
        Duration::from_millis(300),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn preempted_mid_item_resumes_at_0_3() {
    let (d, n0, n1) = lab_pair("667-pre-03-keys", now_secs());
    let (ccfg, rcfg) = auth_cfgs(&n0, &n1);
    // 0.3 stores only whole, verified ITEMs (8 KiB here): wait for one.
    preempted_mid_item_resumes("667-pre-03", ccfg, rcfg, Duration::from_millis(1000)).await;
    cleanup(&d);
}

/// A fingerprint in lowercase hex, as the reports' `_by_fp` maps key it.
fn fp_hex(fp: &wire::Fingerprint) -> String {
    fp.iter().map(|b| format!("{b:02x}")).collect()
}

// --- the live view (station #810) ----------------------------------------------

/// A slow uplink of `items`, with both ends' views read every 50 ms.
async fn watched_uplink(
    items: &[OutItem],
    store: &ItemStore,
) -> (Vec<SessionView>, Vec<SessionView>) {
    let (caller_end, mid_a) = duplex(1 << 20);
    let (mid_b, resp_end) = duplex(1 << 20);
    let (ar, aw) = split(caller_end);
    let (ma_r, ma_w) = split(mid_a);
    let (mb_r, mb_w) = split(mid_b);
    let (br, bw) = split(resp_end);
    throttle(ma_r, mb_w, 256, Duration::from_millis(20), None);
    throttle(mb_r, ma_w, 1 << 16, Duration::ZERO, None);
    let ccfg = CallerConfig::new("N0", 1, false);
    let mut rcfg = ResponderConfig::new("N1", 1, false);
    rcfg.progress_every = Duration::from_millis(100);
    let (cw, rw) = (SessionWatch::new(), SessionWatch::new());
    let signals = |w: &SessionWatch| LinkSignals {
        watch: Some(w.clone()),
        ..Default::default()
    };
    let (mut cv, mut rv) = (vec![cw.view()], vec![rw.view()]);
    let session = async {
        tokio::join!(
            call(&ccfg, items, signals(&cw), ar, aw),
            respond(&rcfg, store, signals(&rw), br, bw)
        )
    };
    tokio::pin!(session);
    let (c, r) = loop {
        tokio::select! {
            done = &mut session => break done,
            _ = tokio::time::sleep(Duration::from_millis(50)) => {
                cv.push(cw.view());
                rv.push(rw.view());
            }
        }
    };
    let c = c.unwrap();
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(r.end, SessionEnd::Complete);
    cv.push(cw.view());
    rv.push(rw.view());
    (cv, rv)
}

/// Station #810: while items cross a slow link, the receiver's view counts
/// what arrived, and the sender's keeps the three figures apart: asked for,
/// handed to the modem (at once, here) and reported by the peer.
#[tokio::test(start_paused = true)]
async fn the_live_view_follows_a_transfer_from_both_ends() {
    let dir = temp_dir("live");
    let store = ItemStore::open(&dir).unwrap();
    let items = [item(16_000, 9, 1), item(500, 3, 1)];
    let (cv, rv) = watched_uplink(&items, &store).await;
    assert_eq!(
        (cv[0].phase, cv[0].sending, cv[0].receiving),
        ("hello", None, None)
    );

    let sent: Vec<_> = cv.iter().filter_map(|v| v.sending).collect();
    assert!(sent.iter().all(|s| (s.items, s.wanted) == (2, 16_500)));
    // The modem has it all long before the peer reports any of it.
    assert!(sent
        .iter()
        .any(|s| s.handed_to_modem == 16_500 && s.peer_reported.is_none()));
    let reports: Vec<u64> = sent.iter().filter_map(|s| s.peer_reported).collect();
    assert!(
        reports.iter().any(|b| (1..16_000).contains(b)),
        "{reports:?}"
    );
    assert!(reports.windows(2).all(|w| w[0] <= w[1]), "{reports:?}");
    assert_eq!(reports.last(), Some(&16_500), "by CUSTODY");
    assert!(
        cv.iter().all(|v| v.receiving.is_none()),
        "nothing was offered back"
    );

    let got: Vec<_> = rv.iter().filter_map(|v| v.receiving).collect();
    assert!(got.iter().all(|r| (r.items, r.wanted) == (2, 16_500)));
    assert!(got.iter().any(|r| (1..16_000).contains(&r.received)));
    assert!(got.windows(2).all(|w| w[0].received <= w[1].received));
    assert_eq!(got.last().unwrap().received, 16_500);
    assert!(rv.iter().all(|v| v.sending.is_none()));
    assert!(rv.iter().any(|v| v.phase == "items"));
    assert_eq!(rv.last().unwrap().phase, "bye");
    cleanup(&dir);
}

/// An item continued from an earlier session counts only what was missing,
/// at both ends, and an item the receiver holds counts nothing.
#[tokio::test(start_paused = true)]
async fn the_live_view_counts_a_continued_item_from_where_it_was() {
    let dir = temp_dir("live-resume");
    let store = ItemStore::open(&dir).unwrap();
    let (partial, held) = (item(16_000, 9, 1), item(500, 3, 1));
    store
        .write(&wire::fingerprint(&partial.data), 0, &partial.data[..6_000])
        .unwrap();
    watched_uplink(std::slice::from_ref(&held), &store).await;
    let (cv, rv) = watched_uplink(&[held, partial], &store).await;
    let s = cv.last().unwrap().sending.unwrap();
    assert_eq!(
        (s.items, s.wanted, s.handed_to_modem, s.peer_reported),
        (1, 10_000, 10_000, Some(10_000))
    );
    assert!(cv
        .iter()
        .filter_map(|v| v.sending?.peer_reported)
        .all(|b| b <= 10_000));
    let r = rv.last().unwrap().receiving.unwrap();
    assert_eq!((r.items, r.wanted, r.received), (1, 10_000, 10_000));
    cleanup(&dir);
}

/// Offered sizes are the peer's word and may not add up to a u64.
#[tokio::test]
async fn the_live_view_survives_absurd_offered_sizes() {
    let dir = temp_dir("live-huge");
    let store = ItemStore::open(&dir).unwrap();
    let entry = |seed: u8| OfferEntry {
        size: u64::MAX - 1,
        ..item(5, seed, 1).entry()
    };
    let mut input = hello("N0", 1, false);
    input.extend(wire::encode_offer(&[entry(1), entry(2)]));
    let mut out: Vec<u8> = Vec::new();
    let watch = SessionWatch::new();
    let signals = LinkSignals {
        watch: Some(watch.clone()),
        ..Default::default()
    };
    let rcfg = ResponderConfig::new("N1", 1, false);
    respond(&rcfg, &store, signals, &input[..], &mut out).await;
    assert_eq!(watch.view().receiving.unwrap().wanted, u64::MAX);
    cleanup(&dir);
}
