// SPDX-License-Identifier: AGPL-3.0-only
//! Edge cases mirrored one to one from the Python prototype's
//! `lab/s0-sim/test_ocp.py` (band refusal, bounds checks, malformed framing),
//! so the two implementations answer the same bytes with the same message.
//! Each test names the Python test it mirrors.

use super::session::{
    call, respond, CallerConfig, LinkSignals, OutItem, ResponderConfig, SessionEnd,
};
use super::store::{temp_dir, ItemStore};
use super::wire::{self, CustodyStatus, Hello, Range, Version, WantEntry};

fn hello(station: &str, band: u8, sealing: bool) -> Vec<u8> {
    // The mirrored prototype tests are OCP 0.1 exchanges: the scripted peer
    // speaks 0.1 only, so the session under test settles on 0.1.
    Hello {
        versions: vec![wire::V0_1],
        caps: vec![],
        station: station.into(),
        band,
        sealing,
    }
    .encode()
}

fn out_item(data: &[u8], band: u8) -> OutItem {
    OutItem {
        data: data.to_vec(),
        band,
        sealed: false,
    }
}

fn offer(items: &[&[u8]], band: u8) -> Vec<u8> {
    let entries: Vec<_> = items.iter().map(|d| out_item(d, band).entry()).collect();
    wire::encode_offer(&entries)
}

async fn frames(mut b: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut v = Vec::new();
    while let Ok(Some(f)) = wire::read_frame(&mut b).await {
        v.push(f);
    }
    v
}

fn error_code(out: &[(u8, Vec<u8>)]) -> Option<u8> {
    out.iter()
        .find(|(t, _)| *t == wire::ERROR)
        .map(|(_, b)| b[0])
}

struct Responded {
    end: SessionEnd,
    out: Vec<(u8, Vec<u8>)>,
    store: ItemStore,
    dir: std::path::PathBuf,
}

impl Drop for Responded {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn respond_to(input: &[u8], accept: &[u8]) -> Responded {
    let dir = temp_dir("conf");
    let store = ItemStore::open(&dir).unwrap();
    let mut cfg = ResponderConfig::new("N1", 1, false);
    cfg.accepted_bands = [false; 4];
    for b in accept {
        cfg.accepted_bands[*b as usize] = true;
    }
    let mut out = Vec::new();
    let rep = respond(&cfg, &store, LinkSignals::default(), input, &mut out).await;
    Responded {
        end: rep.end,
        out: frames(&out).await,
        store,
        dir,
    }
}

async fn respond_default(input: &[u8]) -> Responded {
    respond_to(input, &[1]).await
}

fn sent_error(r: &Responded, code: u8) {
    assert!(
        matches!(r.end, SessionEnd::SentError { code: c, .. } if c == code),
        "end {:?}, want SentError {code}",
        r.end
    );
    assert_eq!(error_code(&r.out), Some(code));
}

// --- responder: band (a) ------------------------------------------------------------------

#[tokio::test]
async fn test_hello_band_refused_error_3() {
    let mut input = hello("N0", 2, false);
    input.extend(offer(&[b"z"], 2));
    let r = respond_to(&input, &[0, 1, 3]).await;
    sent_error(&r, 3);
    assert!(!r.out.iter().any(|(t, _)| *t == wire::HELLO));
}

#[tokio::test]
async fn test_offer_item_band_refused_error_3() {
    let mut input = hello("N0", 1, false);
    input.extend(offer(&[b"z"], 2));
    sent_error(&respond_to(&input, &[1]).await, 3);
}

#[tokio::test]
async fn test_offer_item_band_other_than_session_error_3() {
    let mut input = hello("N0", 1, false);
    input.extend(offer(&[b"z"], 3));
    sent_error(&respond_default(&input).await, 3);
}

#[tokio::test]
async fn test_band_out_of_range_is_malformed() {
    let mut input = hello("N0", 7, false);
    input.extend(offer(&[b"z"], 1));
    sent_error(&respond_default(&input).await, 4);
}

#[tokio::test]
async fn test_sealing_mismatch_error_2() {
    let mut input = hello("N0", 1, true);
    input.extend(offer(&[b"z"], 1));
    sent_error(&respond_default(&input).await, 2);
}

#[tokio::test]
async fn test_no_common_version_error_1() {
    let input = Hello {
        versions: vec![Version { major: 9, minor: 9 }],
        caps: vec![],
        station: "N0".into(),
        band: 1,
        sealing: false,
    }
    .encode();
    sent_error(&respond_default(&input).await, 1);
}

// --- responder: bounds (b) ----------------------------------------------------------------

fn session_with(data: &[u8], tail: &[Vec<u8>]) -> Vec<u8> {
    let mut input = hello("N0", 1, false);
    input.extend(offer(&[data], 1));
    for t in tail {
        input.extend(t);
    }
    input
}

#[tokio::test]
async fn test_item_index_outside_offer_error_4() {
    let d = [b'q'; 10];
    let r = respond_default(&session_with(&d, &[wire::encode_item(5, 0, &d)])).await;
    sent_error(&r, 4);
}

#[tokio::test]
async fn test_item_past_end_error_4() {
    let d = [b'q'; 10];
    let r = respond_default(&session_with(&d, &[wire::encode_item(0, 0, &[b'q'; 11])])).await;
    sent_error(&r, 4);
    assert_eq!(r.store.have(&wire::fingerprint(&d)), 0);
}

#[tokio::test]
async fn test_item_wrong_offset_error_4() {
    let d = [b'q'; 10];
    let r = respond_default(&session_with(&d, &[wire::encode_item(0, 4, &d[4..])])).await;
    sent_error(&r, 4);
}

#[tokio::test]
async fn test_item_after_complete_error_4() {
    let d = [b'q'; 10];
    let r = respond_default(&session_with(
        &d,
        &[wire::encode_item(0, 0, &d), wire::encode_item(0, 10, b"q")],
    ))
    .await;
    sent_error(&r, 4);
}

#[tokio::test]
async fn test_empty_item_error_4() {
    let d = [b'q'; 10];
    let r = respond_default(&session_with(&d, &[wire::encode_item(0, 0, b"")])).await;
    sent_error(&r, 4);
}

// --- responder: malformed framing ------------------------------------------------------------

#[tokio::test]
async fn test_truncated_hello_error_4() {
    sent_error(&respond_default(&wire::frame(wire::HELLO, b"OC")).await, 4);
}

#[tokio::test]
async fn test_bad_magic_error_4() {
    let mut body = b"XYZ".to_vec();
    body.extend([1, 0, 1, 0, 0, 1, 0]);
    sent_error(&respond_default(&wire::frame(wire::HELLO, &body)).await, 4);
}

#[tokio::test]
async fn test_unknown_type_error_4() {
    let r = respond_default(&session_with(b"q", &[wire::frame(0x09, b"")])).await;
    sent_error(&r, 4);
}

#[tokio::test]
async fn test_offer_trailing_bytes_error_4() {
    let mut input = hello("N0", 1, false);
    input.extend(wire::frame(wire::OFFER, &[0, 0]));
    sent_error(&respond_default(&input).await, 4);
}

#[tokio::test]
async fn test_length_varint_too_long_error_4() {
    let mut input = vec![wire::HELLO];
    input.extend([0xff; 12]);
    sent_error(&respond_default(&input).await, 4);
}

#[tokio::test]
async fn test_link_closed_mid_item_keeps_partial() {
    let d: Vec<u8> = (0..3000u32).map(|i| (i * 7 % 251) as u8).collect();
    let r = respond_default(&session_with(&d, &[wire::encode_item(0, 0, &d[..1000])])).await;
    assert!(
        matches!(r.end, SessionEnd::LinkClosed { .. }),
        "{:?}",
        r.end
    );
    assert_eq!(error_code(&r.out), None);
    assert_eq!(r.store.have(&wire::fingerprint(&d)), 1000);
}

// --- caller ----------------------------------------------------------------------------------

async fn call_with(
    items: &[&[u8]],
    input: &[u8],
) -> (SessionEnd, Vec<(u8, Vec<u8>)>, Vec<Option<CustodyStatus>>) {
    let items: Vec<OutItem> = items.iter().map(|d| out_item(d, 1)).collect();
    let mut out = Vec::new();
    let rep = call(
        &CallerConfig::new("N0", 1, false),
        &items,
        LinkSignals::default(),
        input,
        &mut out,
    )
    .await
    .unwrap();
    (rep.end, frames(&out).await, rep.custody)
}

fn reply(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut v = hello("N1", 1, false);
    for p in parts {
        v.extend(p);
    }
    v
}

fn want(index: u64, start: u64, length: u64) -> Vec<u8> {
    wire::encode_want(&[WantEntry {
        index,
        ranges: vec![Range { start, length }],
    }])
}

fn types(out: &[(u8, Vec<u8>)]) -> Vec<u8> {
    out.iter().map(|f| f.0).collect()
}

#[tokio::test]
async fn test_happy_path() {
    let d: Vec<u8> = (0..9000u32).map(|i| (i % 253) as u8).collect();
    let (end, out, custody) = call_with(
        &[&d],
        &reply(&[
            want(0, 0, 0),
            wire::encode_custody(&[(0, CustodyStatus::Stored)]),
        ]),
    )
    .await;
    assert_eq!(end, SessionEnd::Complete);
    assert_eq!(custody, vec![Some(CustodyStatus::Stored)]);
    assert_eq!(
        types(&out),
        vec![
            wire::HELLO,
            wire::OFFER,
            wire::ITEM,
            wire::ITEM,
            wire::END,
            wire::BYE
        ]
    );
}

#[tokio::test]
async fn test_want_from_offset() {
    let d: Vec<u8> = (0..1024u32).map(|i| i as u8).collect();
    let (_, out, _) = call_with(&[&d], &reply(&[want(0, 1000, 0)])).await;
    let items: Vec<_> = out
        .iter()
        .filter(|f| f.0 == wire::ITEM)
        .map(|f| f.1.clone())
        .collect();
    let mut expect = vec![0u8];
    wire::put_varint(&mut expect, 1000);
    expect.extend(&d[1000..]);
    assert_eq!(items, vec![expect]);
}

#[tokio::test]
async fn test_want_index_outside_offer_error_4() {
    let (end, out, _) = call_with(&[&[b'd'; 10]], &reply(&[want(1, 0, 0)])).await;
    assert!(matches!(end, SessionEnd::SentError { code: 4, .. }));
    assert_eq!(error_code(&out), Some(4));
    assert!(!types(&out).contains(&wire::ITEM));
}

#[tokio::test]
async fn test_want_start_past_end_error_4() {
    let (_, out, _) = call_with(&[&[b'd'; 10]], &reply(&[want(0, 11, 0)])).await;
    assert_eq!(error_code(&out), Some(4));
}

#[tokio::test]
async fn test_want_length_past_end_error_4() {
    let (_, out, _) = call_with(&[&[b'd'; 10]], &reply(&[want(0, 5, 6)])).await;
    assert_eq!(error_code(&out), Some(4));
}

#[tokio::test]
async fn test_custody_index_outside_offer_error_4() {
    let (_, out, custody) = call_with(
        &[b"d"],
        &reply(&[wire::encode_custody(&[(3, CustodyStatus::Stored)])]),
    )
    .await;
    assert_eq!(error_code(&out), Some(4));
    assert_eq!(custody, vec![None]);
}

#[tokio::test]
async fn test_custody_unknown_status_error_4() {
    let mut bad = vec![1u8, 0, 9];
    bad = wire::frame(wire::CUSTODY, &std::mem::take(&mut bad));
    let (_, out, _) = call_with(&[b"d"], &reply(&[want(0, 0, 0), bad])).await;
    assert_eq!(error_code(&out), Some(4));
}

#[tokio::test]
async fn test_peer_band_error_is_peer_error() {
    let (end, out, _) = call_with(
        &[b"d"],
        &wire::encode_error(wire::ERR_BAND_REFUSED, "band 1 refused"),
    )
    .await;
    assert!(matches!(end, SessionEnd::PeerError { code: 3, .. }));
    assert_eq!(error_code(&out), None);
}

#[tokio::test]
async fn test_peer_sealing_mismatch_sends_error_2() {
    let (end, out, _) = call_with(&[b"d"], &hello("N1", 1, true)).await;
    assert!(matches!(end, SessionEnd::SentError { code: 2, .. }));
    assert_eq!(error_code(&out), Some(2));
}

#[tokio::test]
async fn test_no_session() {
    let (end, _, custody) = call_with(&[b"d"], b"").await;
    assert!(matches!(end, SessionEnd::LinkClosed { .. }));
    assert_eq!(custody, vec![None]);
}
