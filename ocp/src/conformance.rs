// SPDX-License-Identifier: AGPL-3.0-only
//! Edge cases mirrored one to one from the Python prototype's
//! `lab/s0-sim/test_ocp.py` (band refusal, bounds checks, malformed framing),
//! so the two implementations answer the same bytes with the same message.
//! Each test names the Python test it mirrors.
//!
//! The OCP 0.2 section at the end has no Python counterpart (the prototype
//! stays at 0.1): it checks PROGRESS and the two-way exchange against the
//! ERROR codes of `oceanmail-project` `docs/specifications/ocp-draft.md`
//! §4.1 and §7 (station #156).

use super::session::{
    call, respond, respond_exchange, CallerConfig, CallerReport, Inbox, LinkSignals, OutItem,
    ResponderConfig, SessionEnd,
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

// --- OCP 0.2: PROGRESS and two-way exchange (station #156) --------------------------------
//
// Spec: ocp-draft.md §7.1 (PROGRESS: `have` past the item size is ERROR 4;
// at 0.1 PROGRESS is an unknown type), §4.1 rule 6 (a type the negotiated
// version does not define is ERROR 4), §4.1 rule 7 with §7.2 ("all §4 rules
// hold in both directions": a WANT outside the OFFER it answers is ERROR 4
// before any ITEM). Where the spec is silent the test pins the Rust
// behaviour and says so; those gaps are recorded on project #76.

fn hello_v02(station: &str) -> Vec<u8> {
    Hello {
        versions: vec![wire::V0_1, wire::V0_2],
        caps: vec![],
        station: station.into(),
        band: 1,
        sealing: false,
    }
    .encode()
}

fn progress(records: &[(u64, u64)]) -> Vec<u8> {
    wire::encode_progress(records)
}

/// A 0.2 responder's script as the caller sees it: HELLO, then `parts`.
fn reply_v02(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut v = hello_v02("N1");
    for p in parts {
        v.extend(p);
    }
    v
}

async fn call_v02(items: &[&[u8]], input: &[u8]) -> (CallerReport, Vec<(u8, Vec<u8>)>) {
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
    (rep, frames(&out).await)
}

/// Most cases below expect ERROR 4, so each also pins the reason: a case
/// must fail on the frame it names, not on an earlier malformation.
fn caller_sent_error(rep: &CallerReport, out: &[(u8, Vec<u8>)], code: u8, why: &str) {
    assert!(
        matches!(&rep.end, SessionEnd::SentError { code: c, reason } if *c == code && reason == why),
        "end {:?}, want SentError {code} {why:?}",
        rep.end
    );
    assert_eq!(error_code(out), Some(code));
}

fn responder_sent_error(r: &Responded2, code: u8, why: &str) {
    assert!(
        matches!(&r.end, SessionEnd::SentError { code: c, reason } if *c == code && reason == why),
        "end {:?}, want SentError {code} {why:?}",
        r.end
    );
    assert_eq!(error_code(&r.out), Some(code));
}

/// A 0.2 responder session's result, with custody the caller gave for the
/// responder's own items.
struct Responded2 {
    end: SessionEnd,
    out: Vec<(u8, Vec<u8>)>,
    outbound_custody: Vec<Option<CustodyStatus>>,
    dir: std::path::PathBuf,
}

impl Drop for Responded2 {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Run a 0.2 responder that offers `outbound` back to the caller.
async fn respond_v02(input: &[u8], outbound: &[&[u8]]) -> Responded2 {
    let dir = temp_dir("conf2");
    let store = ItemStore::open(&dir).unwrap();
    let cfg = ResponderConfig::new("N1", 1, false);
    let outbound: Vec<OutItem> = outbound.iter().map(|d| out_item(d, 1)).collect();
    let mut out = Vec::new();
    let rep = respond_exchange(
        &cfg,
        Inbox::all(&store),
        &outbound,
        LinkSignals::default(),
        input,
        &mut out,
    )
    .await;
    assert_eq!(rep.version, Some((0, 2)), "session must run at 0.2");
    Responded2 {
        end: rep.end,
        out: frames(&out).await,
        outbound_custody: rep.outbound_custody,
        dir,
    }
}

/// A 0.2 caller's script as the responder sees it: HELLO, an empty
/// OFFER(c), then `parts`.
fn call_script_v02(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut v = hello_v02("N0");
    v.extend(wire::encode_offer(&[]));
    for p in parts {
        v.extend(p);
    }
    v
}

// Sanity: the 0.2 scripts below are well formed, so each error case fails
// only on the frame it names.
#[tokio::test]
async fn test_v02_progress_at_item_end_is_accepted() {
    let d = [b'p'; 10];
    let (rep, out) = call_v02(
        &[&d],
        &reply_v02(&[
            want(0, 0, 0),
            wire::encode_offer(&[]),
            progress(&[(0, 10)]),
            wire::encode_custody(&[(0, CustodyStatus::Stored)]),
            wire::encode_empty(wire::END),
        ]),
    )
    .await;
    assert_eq!(rep.version, Some((0, 2)));
    assert_eq!(rep.end, SessionEnd::Complete);
    assert_eq!(rep.peer_progress, vec![Some(10)]);
    assert_eq!(rep.progress_received, 1);
    assert_eq!(rep.custody, vec![Some(CustodyStatus::Stored)]);
    assert_eq!(error_code(&out), None);
}

/// Spec gap (#76): §7.1 bounds only `have`; it does not say that a
/// PROGRESS index outside the OFFER is ERROR 4. Rust answers ERROR 4, as
/// for every other index outside the OFFER (§4.1 rules 6 and 7).
#[tokio::test]
async fn test_v02_progress_index_outside_offer_error_4() {
    let d = [b'p'; 10];
    let (rep, out) = call_v02(
        &[&d],
        &reply_v02(&[
            want(0, 0, 0),
            wire::encode_offer(&[]),
            progress(&[(5, 1)]),
            wire::encode_custody(&[(0, CustodyStatus::Stored)]),
        ]),
    )
    .await;
    caller_sent_error(&rep, &out, 4, "PROGRESS out of range");
    // PROGRESS is never custody, and the bad record is not kept.
    assert_eq!(rep.custody, vec![None]);
    assert_eq!(rep.peer_progress, vec![None]);
}

/// §7.1: `have` must not exceed the item size (ERROR 4).
#[tokio::test]
async fn test_v02_progress_past_item_end_error_4() {
    let d = [b'p'; 10];
    let (rep, out) = call_v02(
        &[&d],
        &reply_v02(&[
            want(0, 0, 0),
            wire::encode_offer(&[]),
            progress(&[(0, 11)]),
            wire::encode_custody(&[(0, CustodyStatus::Stored)]),
        ]),
    )
    .await;
    caller_sent_error(&rep, &out, 4, "PROGRESS out of range");
    assert_eq!(rep.custody, vec![None]);
    assert_eq!(rep.peer_progress, vec![None]);
}

/// §7.1 and §4.1 rule 6: at 0.1 PROGRESS is an unknown type, ERROR 4.
/// Caller side: the 0.1 responder sends PROGRESS before CUSTODY.
#[tokio::test]
async fn test_v01_session_progress_to_caller_error_4() {
    let d = [b'p'; 10];
    let (rep, out) = call_v02(
        &[&d],
        &reply(&[
            want(0, 0, 0),
            progress(&[(0, 5)]),
            wire::encode_custody(&[(0, CustodyStatus::Stored)]),
        ]),
    )
    .await;
    assert_eq!(rep.version, Some((0, 1)));
    caller_sent_error(&rep, &out, 4, "unknown message type");
    assert_eq!(rep.custody, vec![None]);
}

/// Same rule, responder side: a 0.1 caller sends PROGRESS in its ITEM stream.
#[tokio::test]
async fn test_v01_session_progress_to_responder_error_4() {
    let d = [b'p'; 10];
    let r = respond_default(&session_with(
        &d,
        &[
            wire::encode_item(0, 0, &d[..5]),
            progress(&[(0, 5)]),
            wire::encode_item(0, 5, &d[5..]),
            wire::encode_empty(wire::END),
        ],
    ))
    .await;
    sent_error(&r, 4);
    assert!(
        matches!(&r.end, SessionEnd::SentError { reason, .. } if reason == "unknown message type"),
        "{:?}",
        r.end
    );
    assert_eq!(r.store.have(&wire::fingerprint(&d)), 5);
}

/// Spec gap (#76): §7.2 says the responder's OFFER(r) is always sent,
/// right after its WANT(c), but gives no ERROR code for its absence. Here
/// the responder omits it (CUSTODY(c) comes where OFFER(r) belongs). Rust
/// answers ERROR 4 "expected OFFER" before sending any ITEM.
#[tokio::test]
async fn test_v02_responder_omits_offer_error_4() {
    let d = [b'p'; 10];
    let (rep, out) = call_v02(
        &[&d],
        &reply_v02(&[
            want(0, 0, 0),
            wire::encode_custody(&[(0, CustodyStatus::Stored)]),
            wire::encode_empty(wire::END),
        ]),
    )
    .await;
    caller_sent_error(&rep, &out, 4, "expected OFFER");
    assert!(!types(&out).contains(&wire::ITEM));
    assert_eq!(rep.custody, vec![None]);
}

/// Spec gap (#76), AC 1 "responder OFFER after END": the spec gives no rule
/// for a frame after the responder's END. Rust stops reading after that END
/// (it sends CUSTODY(r) and BYE), so a trailing OFFER is never read and the
/// session completes. This pins today's behaviour; making it ERROR 4 would
/// need a spec decision and a session.rs change.
#[tokio::test]
async fn test_v02_responder_offer_after_end_is_not_read() {
    let d = [b'p'; 10];
    let (rep, out) = call_v02(
        &[&d],
        &reply_v02(&[
            want(0, 0, 0),
            wire::encode_offer(&[]),
            wire::encode_custody(&[(0, CustodyStatus::Stored)]),
            wire::encode_empty(wire::END),
            wire::encode_offer(&[]),
        ]),
    )
    .await;
    assert_eq!(rep.end, SessionEnd::Complete);
    assert_eq!(error_code(&out), None);
    assert_eq!(rep.custody, vec![Some(CustodyStatus::Stored)]);
    assert_eq!(types(&out).last(), Some(&wire::BYE));
}

/// Spec gap (#76), as above: a second OFFER(r) inside the responder's
/// return ITEM stream, before its END. ERROR 4; custody already received
/// for our items is kept.
#[tokio::test]
async fn test_v02_responder_second_offer_in_return_stream_error_4() {
    let d = [b'p'; 10];
    let (rep, out) = call_v02(
        &[&d],
        &reply_v02(&[
            want(0, 0, 0),
            wire::encode_offer(&[]),
            wire::encode_custody(&[(0, CustodyStatus::Stored)]),
            wire::encode_offer(&[]),
            wire::encode_empty(wire::END),
        ]),
    )
    .await;
    caller_sent_error(&rep, &out, 4, "unexpected message");
    assert_eq!(rep.custody, vec![Some(CustodyStatus::Stored)]);
    assert!(!types(&out).contains(&wire::BYE));
}

/// §4.1 rule 7 in the return direction (§7.2): the caller's WANT(r) for an
/// index outside the responder's OFFER(r) is ERROR 4 before any ITEM(r).
#[tokio::test]
async fn test_v02_caller_want_index_outside_responder_offer_error_4() {
    let back = [b'r'; 10];
    let r = respond_v02(
        &call_script_v02(&[want(1, 0, 0), wire::encode_empty(wire::END)]),
        &[&back],
    )
    .await;
    responder_sent_error(&r, 4, "WANT index out of range");
    assert!(!types(&r.out).contains(&wire::ITEM));
}

/// §4.1 rule 7 in the return direction: a WANT(r) range past the item end.
#[tokio::test]
async fn test_v02_caller_want_range_past_responder_item_end_error_4() {
    let back = [b'r'; 10];
    let r = respond_v02(
        &call_script_v02(&[want(0, 5, 6), wire::encode_empty(wire::END)]),
        &[&back],
    )
    .await;
    responder_sent_error(&r, 4, "WANT range out of bounds");
    assert!(!types(&r.out).contains(&wire::ITEM));
}

/// §4.1 rule 7: start equal to the item size (an empty tail) is allowed in
/// the return direction too; no ITEM(r) is sent for it.
#[tokio::test]
async fn test_v02_caller_want_empty_tail_is_accepted() {
    let back = [b'r'; 10];
    let r = respond_v02(
        &call_script_v02(&[
            want(0, 10, 0),
            wire::encode_empty(wire::END),
            wire::encode_custody(&[]),
            wire::encode_empty(wire::BYE),
        ]),
        &[&back],
    )
    .await;
    assert_eq!(r.end, SessionEnd::Complete);
    assert_eq!(error_code(&r.out), None);
    assert!(!types(&r.out).contains(&wire::ITEM));
}

/// Control for the responder PROGRESS cases: `have == size` is accepted,
/// and custody comes only from the CUSTODY that follows.
#[tokio::test]
async fn test_v02_caller_progress_at_responder_item_end_is_accepted() {
    let back = [b'r'; 10];
    let r = respond_v02(
        &call_script_v02(&[
            want(0, 0, 0),
            wire::encode_empty(wire::END),
            progress(&[(0, 10)]),
            wire::encode_custody(&[(0, CustodyStatus::Stored)]),
            wire::encode_empty(wire::BYE),
        ]),
        &[&back],
    )
    .await;
    assert_eq!(r.end, SessionEnd::Complete);
    assert_eq!(error_code(&r.out), None);
    assert_eq!(r.outbound_custody, vec![Some(CustodyStatus::Stored)]);
}

/// §7.1 at the responder, which receives PROGRESS(r) from the caller while
/// it sends the return items: `have` past the item size is ERROR 4.
#[tokio::test]
async fn test_v02_caller_progress_past_responder_item_end_error_4() {
    let back = [b'r'; 10];
    let r = respond_v02(
        &call_script_v02(&[
            want(0, 0, 0),
            wire::encode_empty(wire::END),
            progress(&[(0, 11)]),
            wire::encode_custody(&[(0, CustodyStatus::Stored)]),
        ]),
        &[&back],
    )
    .await;
    responder_sent_error(&r, 4, "PROGRESS out of range");
    // PROGRESS is never custody, and the CUSTODY after it is not read.
    assert_eq!(r.outbound_custody, vec![None]);
}

/// Spec gap (#76), as for the caller: PROGRESS(r) for an index outside
/// the responder's OFFER(r). Rust answers ERROR 4.
#[tokio::test]
async fn test_v02_caller_progress_index_outside_responder_offer_error_4() {
    let back = [b'r'; 10];
    let r = respond_v02(
        &call_script_v02(&[
            want(0, 0, 0),
            wire::encode_empty(wire::END),
            progress(&[(3, 1)]),
            wire::encode_custody(&[(0, CustodyStatus::Stored)]),
        ]),
        &[&back],
    )
    .await;
    responder_sent_error(&r, 4, "PROGRESS out of range");
    assert_eq!(r.outbound_custody, vec![None]);
}

// --- OCP 0.3 session test vectors (station #338) -----------------------------
//
// Four whole 0.3 sessions with fixed link keys and fixed ephemerals, as
// byte transcripts in `ocp/tests/vectors/ocp-0.3-*.hex`, so another
// implementation can check its handshake and per-message tags byte for
// byte (`ocp-draft` §9):
//
// - `clean`: a two-way session; both sides authenticate the other.
// - `bad-tag`: the caller's first tagged message has one tag bit flipped.
// - `reordered`: the caller's first two tagged messages arrive swapped, so
//   the first one is checked against the wrong counter.
// - `replayed-msg1`: the whole clean caller stream is replayed to a
//   responder that picks a new ephemeral. Message 1 verifies (Noise gives
//   it no replay protection), but the first tagged message cannot, so the
//   OFFER never authenticates and no custody record is given.
//
// The `clean` transcript comes from a live session through a recording
// relay. Every case is then reproduced from the file alone: its `C>` bytes
// are fed to a fresh responder, whose output must equal the `R>` bytes;
// for `clean` the `R>` bytes are also fed to a fresh caller, whose output
// must equal the `C>` bytes. Set `OCP_WRITE_VECTORS=1` to rewrite the files
// after a deliberate wire change.

mod vectors_v03 {
    use super::super::auth::FIXED_EPHEMERALS;
    use super::super::keydir::{write_pair, LabKeys, LabMode};
    use super::super::session::{
        call_exchange, respond_exchange, CallerConfig, CallerReport, Inbox, LinkSignals, OutItem,
        PeerAuthStatus, ResponderConfig, ResponderReport, SessionEnd,
    };
    use super::super::store::{temp_dir, ItemStore};
    use super::super::wire;
    use sha2::{Digest, Sha256};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use tokio::io::{duplex, split, AsyncReadExt, AsyncWriteExt};

    const CALLER: &str = "N0";
    const RESPONDER: &str = "N1";
    /// 2100-01-01T00:00:00Z: far enough out that the fixed keys never expire.
    const NOT_AFTER: u64 = 4_102_444_800;
    /// Frames sent before the handshake finishes carry no tag: the
    /// caller's HELLO and OFFER, and the responder's HELLO.
    const CALLER_UNTAGGED: usize = 2;
    const RESPONDER_UNTAGGED: usize = 1;

    /// A fixed 32-byte secret: SHA-256 of a label, so the file says how
    /// each one was made.
    fn fixed(label: &str) -> [u8; 32] {
        Sha256::digest(label.as_bytes()).into()
    }

    const CALLER_STATIC: &str = "ocp-0.3 vector N0 static";
    const RESPONDER_STATIC: &str = "ocp-0.3 vector N1 static";
    const CALLER_EPHEMERAL: &str = "ocp-0.3 vector N0 ephemeral";
    const RESPONDER_EPHEMERAL: &str = "ocp-0.3 vector N1 ephemeral";
    const RESPONDER_EPHEMERAL_2: &str = "ocp-0.3 vector N1 ephemeral 2";

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    fn unhex(s: &str) -> Vec<u8> {
        assert!(s.len().is_multiple_of(2), "odd hex length");
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
            .collect()
    }

    /// The caller's items (600, 0 and 40 bytes; the empty one has no ITEM) and the
    /// responder's return item; the same bytes as the session tests' `item`.
    fn item(len: usize, seed: u8) -> OutItem {
        OutItem {
            data: (0..len)
                .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
                .collect(),
            band: 1,
            sealed: false,
        }
    }

    fn caller_items() -> Vec<OutItem> {
        vec![item(600, 1), item(0, 2), item(40, 3)]
    }

    fn responder_items() -> Vec<OutItem> {
        vec![item(100, 4)]
    }

    /// A temporary directory removed on drop.
    struct Tmp(PathBuf);

    impl Tmp {
        fn new(name: &str) -> Self {
            Tmp(temp_dir(name))
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Both Stations' lab keys from the fixed secrets, in one directory.
    fn keys(dir: &Path) -> (Arc<LabKeys>, Arc<LabKeys>) {
        std::fs::create_dir_all(dir).unwrap();
        write_pair(dir, CALLER, fixed(CALLER_STATIC), NOT_AFTER).unwrap();
        write_pair(dir, RESPONDER, fixed(RESPONDER_STATIC), NOT_AFTER).unwrap();
        let now = 1_800_000_000;
        (
            LabKeys::open(dir, CALLER, LabMode::Lab, now).unwrap(),
            LabKeys::open(dir, RESPONDER, LabMode::Lab, now).unwrap(),
        )
    }

    fn configs(n0: &Arc<LabKeys>, n1: &Arc<LabKeys>) -> (CallerConfig, ResponderConfig) {
        let mut c = CallerConfig::new(CALLER, 1, false);
        c.link_keys = Some(n0.clone());
        c.peer = Some(RESPONDER.into());
        let mut r = ResponderConfig::new(RESPONDER, 1, false);
        r.link_keys = Some(n1.clone());
        (c, r)
    }

    fn set_ephemerals(caller: &str, responder: &str) {
        FIXED_EPHEMERALS.with(|e| e.set((Some(fixed(caller)), Some(fixed(responder)))));
    }

    /// Split a byte stream into OCP frames (type, varint length, body, and
    /// a tag on every frame after the first `untagged` except ERROR).
    fn frames(mut b: &[u8], untagged: usize) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while !b.is_empty() {
            let mut at = 1;
            let mut len = 0usize;
            let mut shift = 0;
            loop {
                let c = b[at];
                at += 1;
                len |= usize::from(c & 0x7f) << shift;
                if c & 0x80 == 0 {
                    break;
                }
                shift += 7;
            }
            let tag = if out.len() >= untagged && b[0] != wire::ERROR {
                wire::TAG_LEN
            } else {
                0
            };
            let end = at + len + tag;
            assert!(end <= b.len(), "truncated frame {}", out.len());
            out.push(b[..end].to_vec());
            b = &b[end..];
        }
        out
    }

    /// One transcript line: who sent it and the frame.
    type Line = (char, Vec<u8>);

    /// A live clean session through a relay that records every frame in
    /// the order it crossed.
    async fn record_clean(dir: &Path) -> (Vec<Line>, CallerReport, ResponderReport) {
        let (n0, n1) = keys(&dir.join("keys"));
        let (ccfg, rcfg) = configs(&n0, &n1);
        let cstore = ItemStore::open(dir.join("c")).unwrap();
        let rstore = ItemStore::open(dir.join("r")).unwrap();
        set_ephemerals(CALLER_EPHEMERAL, RESPONDER_EPHEMERAL);
        let log: Arc<Mutex<Vec<Line>>> = Arc::default();
        let (c_side, c_relay) = duplex(1 << 16);
        let (r_side, r_relay) = duplex(1 << 16);
        let (cr, cw) = split(c_side);
        let (rr, rw) = split(r_side);
        let (c_rel_r, c_rel_w) = split(c_relay);
        let (r_rel_r, r_rel_w) = split(r_relay);
        let items = caller_items();
        let back = responder_items();
        let (c, r, _, _) = tokio::join!(
            call_exchange(
                &ccfg,
                &items,
                Some(Inbox::all(&cstore)),
                LinkSignals::default(),
                cr,
                cw
            ),
            respond_exchange(
                &rcfg,
                Inbox::all(&rstore),
                &back,
                LinkSignals::default(),
                rr,
                rw
            ),
            relay(c_rel_r, r_rel_w, 'C', CALLER_UNTAGGED, log.clone()),
            relay(r_rel_r, c_rel_w, 'R', RESPONDER_UNTAGGED, log.clone()),
        );
        FIXED_EPHEMERALS.with(|e| e.set((None, None)));
        let lines = log.lock().unwrap().clone();
        (lines, c.expect("items accepted"), r)
    }

    async fn relay<R, W>(mut r: R, mut w: W, who: char, untagged: usize, log: Arc<Mutex<Vec<Line>>>)
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let mut n = 0;
        loop {
            let mut f = vec![0u8; 1];
            if r.read_exact(&mut f).await.is_err() {
                break;
            }
            let mut len = 0usize;
            let mut shift = 0;
            loop {
                let mut c = [0u8; 1];
                if r.read_exact(&mut c).await.is_err() {
                    return;
                }
                f.push(c[0]);
                len |= usize::from(c[0] & 0x7f) << shift;
                if c[0] & 0x80 == 0 {
                    break;
                }
                shift += 7;
            }
            let tag = if n >= untagged && f[0] != wire::ERROR {
                wire::TAG_LEN
            } else {
                0
            };
            let mut body = vec![0u8; len + tag];
            if r.read_exact(&mut body).await.is_err() {
                return;
            }
            f.extend(body);
            n += 1;
            log.lock().unwrap().push((who, f.clone()));
            if w.write_all(&f).await.is_err() {
                return;
            }
        }
        let _ = w.shutdown().await;
    }

    /// Feed `input` (the caller's whole stream) to a fresh responder that
    /// uses `ephemeral`; returns its output bytes and report.
    async fn feed_responder(
        dir: &Path,
        input: &[u8],
        ephemeral: &str,
    ) -> (Vec<u8>, ResponderReport) {
        let (n0, n1) = keys(&dir.join("keys"));
        let (_, rcfg) = configs(&n0, &n1);
        let rstore = ItemStore::open(dir.join("r")).unwrap();
        set_ephemerals(CALLER_EPHEMERAL, ephemeral);
        let (mut feed, side) = duplex(1 << 20);
        feed.write_all(input).await.unwrap();
        let (sr, sw) = split(side);
        let back = responder_items();
        let (r, out) = tokio::join!(
            respond_exchange(
                &rcfg,
                Inbox::all(&rstore),
                &back,
                LinkSignals::default(),
                sr,
                sw
            ),
            async {
                let mut out = Vec::new();
                let _ = feed.read_to_end(&mut out).await;
                out
            }
        );
        FIXED_EPHEMERALS.with(|e| e.set((None, None)));
        (out, r)
    }

    /// Feed `input` (the responder's whole stream) to a fresh caller.
    async fn feed_caller(dir: &Path, input: &[u8]) -> (Vec<u8>, CallerReport) {
        let (n0, n1) = keys(&dir.join("keys"));
        let (ccfg, _) = configs(&n0, &n1);
        let cstore = ItemStore::open(dir.join("c")).unwrap();
        set_ephemerals(CALLER_EPHEMERAL, RESPONDER_EPHEMERAL);
        let (mut feed, side) = duplex(1 << 20);
        feed.write_all(input).await.unwrap();
        let (sr, sw) = split(side);
        let items = caller_items();
        let (c, out) = tokio::join!(
            call_exchange(
                &ccfg,
                &items,
                Some(Inbox::all(&cstore)),
                LinkSignals::default(),
                sr,
                sw
            ),
            async {
                let mut out = Vec::new();
                let _ = feed.read_to_end(&mut out).await;
                out
            }
        );
        FIXED_EPHEMERALS.with(|e| e.set((None, None)));
        (out, c.expect("items accepted"))
    }

    fn stream(lines: &[Line], who: char) -> Vec<u8> {
        lines
            .iter()
            .filter(|(w, _)| *w == who)
            .flat_map(|(_, f)| f.clone())
            .collect()
    }

    fn end_word(e: &SessionEnd) -> String {
        match e {
            SessionEnd::Complete => "complete".into(),
            SessionEnd::SentError { code, .. } => format!("sent-error-{code}"),
            SessionEnd::PeerError { code, .. } => format!("peer-error-{code}"),
            other => panic!("unexpected end in a vector: {other}"),
        }
    }

    fn auth_word(a: &PeerAuthStatus) -> &'static str {
        match a {
            PeerAuthStatus::Authenticated { .. } => "authenticated",
            PeerAuthStatus::Unauthenticated => "unauthenticated",
        }
    }

    /// One vector file's text.
    fn render(
        case: &str,
        about: &str,
        responder_ephemeral: &str,
        outcome: &[String],
        lines: &[Line],
    ) -> String {
        let mut s = String::new();
        s.push_str(&format!(
            "# OCP 0.3 session test vector: {case} (oceanmail-station #338).\n\
             # {about}\n\
             # Handshake and tags: ocp-draft section 9, Noise_KK_25519_ChaChaPoly_SHA256.\n\
             # Each secret below is SHA-256 of the quoted label. Lab key files use\n\
             # not_after {NOT_AFTER}. C> is a frame the caller sent, R> one the responder\n\
             # sent, in hex (type, varint length, body, then the 16-byte tag on every\n\
             # frame after the HELLO/OFFER turn except ERROR).\n\
             # Caller items (band 1): 600, 0 and 40 bytes; responder return item: 100\n\
             # bytes; byte i of an item with seed s is (i*31 + s) mod 256, seeds 1-4.\n\
             # Generated by ocp/src/conformance.rs; do not edit by hand.\n"
        ));
        s.push_str(&format!("case {case}\n"));
        s.push_str(&format!("caller_station {CALLER}\n"));
        s.push_str(&format!("responder_station {RESPONDER}\n"));
        for (name, label) in [
            ("caller_static_secret", CALLER_STATIC),
            ("caller_ephemeral_secret", CALLER_EPHEMERAL),
            ("responder_static_secret", RESPONDER_STATIC),
            ("responder_ephemeral_secret", responder_ephemeral),
        ] {
            s.push_str(&format!(
                "{name} {} # SHA-256(\"{label}\")\n",
                hex(&fixed(label))
            ));
        }
        for o in outcome {
            s.push_str(&format!("expect {o}\n"));
        }
        for (who, f) in lines {
            s.push_str(&format!("{who}> {}\n", hex(f)));
        }
        s
    }

    /// The frames of a vector file, by sender.
    fn parse(text: &str) -> Vec<Line> {
        text.lines()
            .filter_map(|l| {
                let (who, rest) = l.split_once("> ")?;
                let who = who.chars().next().filter(|c| *c == 'C' || *c == 'R')?;
                Some((who, unhex(rest.trim())))
            })
            .collect()
    }

    fn vector_path(case: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/vectors")
            .join(format!("ocp-0.3-{case}.hex"))
    }

    /// Compare `text` with the checked-in file (frames by direction and the
    /// header byte for byte), or write it when `OCP_WRITE_VECTORS=1`.
    fn check_file(case: &str, text: &str) {
        let p = vector_path(case);
        if std::env::var("OCP_WRITE_VECTORS").as_deref() == Ok("1") {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            return;
        }
        let have = std::fs::read_to_string(&p)
            .unwrap_or_else(|e| panic!("{}: {e} (OCP_WRITE_VECTORS=1 makes it)", p.display()));
        let header = |t: &str| -> Vec<String> {
            t.lines()
                .filter(|l| !l.starts_with("C> ") && !l.starts_with("R> "))
                .map(str::to_string)
                .collect()
        };
        assert_eq!(header(&have), header(text), "{case}: header differs");
        for who in ['C', 'R'] {
            assert!(
                stream(&parse(&have), who) == stream(&parse(text), who),
                "{case}: {who}> frames differ from {}",
                p.display()
            );
        }
    }

    /// The responder side of a tampered case: feed `input`, expect ERROR 5,
    /// no authentication and no custody record.
    async fn tampered(case: &str, about: &str, input: Vec<Line>, ephemeral: &str) {
        let tmp = Tmp::new(&format!("v03-vec-{case}"));
        let bytes = stream(&input, 'C');
        let (out, r) = feed_responder(&tmp.0, &bytes, ephemeral).await;
        assert!(
            matches!(r.end, SessionEnd::SentError { code: 5, .. }),
            "{case}: responder ended {}",
            r.end
        );
        assert_eq!(r.peer_auth, PeerAuthStatus::Unauthenticated, "{case}");
        assert!(r.custody_given.is_empty(), "{case}: {:?}", r.custody_given);
        let sent = frames(&out, RESPONDER_UNTAGGED);
        assert_eq!(sent.last().map(|f| f[0]), Some(wire::ERROR), "{case}");
        let outcome = vec![format!(
            "responder end={} peer_auth={} custody_records={}",
            end_word(&r.end),
            auth_word(&r.peer_auth),
            r.custody_given.len()
        )];
        let mut lines = input;
        lines.extend(sent.into_iter().map(|f| ('R', f)));
        let text = render(case, about, ephemeral, &outcome, &lines);
        check_file(case, &text);
        // Reproduce from the file alone.
        let tmp2 = Tmp::new(&format!("v03-vec-{case}-2"));
        let from_file = parse(&text);
        let (again, _) = feed_responder(&tmp2.0, &stream(&from_file, 'C'), ephemeral).await;
        assert_eq!(again, stream(&from_file, 'R'), "{case}: not reproduced");
    }

    #[tokio::test]
    async fn ocp_0_3_session_vectors() {
        let tmp = Tmp::new("v03-vec-clean");
        let (lines, c, r) = record_clean(&tmp.0).await;
        assert_eq!(c.end, SessionEnd::Complete, "{}", c.end);
        assert_eq!(r.end, SessionEnd::Complete, "{}", r.end);
        assert_eq!(c.version, Some((0, 3)));
        assert!(matches!(c.peer_auth, PeerAuthStatus::Authenticated { .. }));
        assert!(matches!(r.peer_auth, PeerAuthStatus::Authenticated { .. }));
        assert_eq!(r.custody_given.len(), caller_items().len());
        let outcome = vec![
            format!(
                "caller end={} peer_auth={} custody_records={}",
                end_word(&c.end),
                auth_word(&c.peer_auth),
                c.custody_given.len()
            ),
            format!(
                "responder end={} peer_auth={} custody_records={}",
                end_word(&r.end),
                auth_word(&r.peer_auth),
                r.custody_given.len()
            ),
        ];
        let text = render(
            "clean",
            "A two-way session: both sides authenticate the other and give custody.",
            RESPONDER_EPHEMERAL,
            &outcome,
            &lines,
        );
        check_file("clean", &text);

        // Each side reproduces its half byte for byte from the other half.
        let from_file = parse(&text);
        let (cs, rs) = (stream(&from_file, 'C'), stream(&from_file, 'R'));
        let t1 = Tmp::new("v03-vec-clean-r");
        let (r_out, r2) = feed_responder(&t1.0, &cs, RESPONDER_EPHEMERAL).await;
        assert_eq!(r2.end, SessionEnd::Complete, "{}", r2.end);
        assert!(r_out == rs, "responder output differs from the R> frames");
        let t2 = Tmp::new("v03-vec-clean-c");
        let (c_out, c2) = feed_caller(&t2.0, &rs).await;
        assert_eq!(c2.end, SessionEnd::Complete, "{}", c2.end);
        assert!(c_out == cs, "caller output differs from the C> frames");

        let caller: Vec<Line> = lines.iter().filter(|(w, _)| *w == 'C').cloned().collect();
        assert!(
            caller.len() >= CALLER_UNTAGGED + 2,
            "need two tagged caller frames"
        );
        let first = CALLER_UNTAGGED;

        let mut bad = caller.clone();
        let f = &mut bad[first].1;
        *f.last_mut().unwrap() ^= 0x01;
        tampered(
            "bad-tag",
            "The clean caller stream with the last bit of the first message tag flipped.",
            bad,
            RESPONDER_EPHEMERAL,
        )
        .await;

        let mut swapped = caller.clone();
        swapped.swap(first, first + 1);
        tampered(
            "reordered",
            "The clean caller stream with its first two tagged messages swapped.",
            swapped,
            RESPONDER_EPHEMERAL,
        )
        .await;

        tampered(
            "replayed-msg1",
            "The clean caller stream replayed to a responder with a new ephemeral.",
            caller,
            RESPONDER_EPHEMERAL_2,
        )
        .await;
    }
}
