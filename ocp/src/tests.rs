// SPDX-License-Identifier: AGPL-3.0-only
//! Session tests over in-memory byte streams. No Mercury, no network.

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

// --- config from the process environment (#222) -----------------------------------------------

/// Serializes every test that reads or writes `OCEANMAIL_OCP*` in the process
/// environment, so parallel tests never see each other's values.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Run `f` with exactly `set` as the process's `OCEANMAIL_OCP*` variables
/// (plus `extra`, which must not start with the prefix), then put the
/// environment back as it was.
fn with_ocp_env<T>(set: &[(&str, &str)], extra: &[(&str, &str)], f: impl FnOnce() -> T) -> T {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let saved: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| k.starts_with(super::ENV_MODE))
        .collect();
    for (k, _) in &saved {
        std::env::remove_var(k);
    }
    for (k, v) in set.iter().chain(extra) {
        std::env::set_var(k, v);
    }
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    for (k, _) in set.iter().chain(extra) {
        std::env::remove_var(k);
    }
    for (k, v) in &saved {
        std::env::set_var(k, v);
    }
    out.unwrap_or_else(|p| std::panic::resume_unwind(p))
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
                "status",
                "ts"
            ]
        );
        assert_eq!(line["peer"], "N0");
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
    };
    let ri = Inbox {
        store: &rstore,
        select: &small,
        admit: None,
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

#[tokio::test]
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
    let (cd, rd) = (temp_dir("dl-c"), temp_dir("dl-r"));
    let (cstore, rstore) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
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

use super::session::{PeerAuth, PeerAuthStatus, AUTH_VERSION};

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
    assert!(
        !wire::SUPPORTED_VERSIONS.contains(&AUTH_VERSION),
        "0.3 lands with #310"
    );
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
    let c = with(&[]).unwrap();
    assert_eq!(c.peer_auth, PeerAuth::Prefer);
    assert!(!c.lab && c.lab_keys.is_none());
    assert!(c.load_lab_keys().unwrap().is_none());
    let c = with(&[("OCEANMAIL_OCP_PEER_AUTH", "require")]).unwrap();
    assert_eq!(c.peer_auth, PeerAuth::Require);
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
