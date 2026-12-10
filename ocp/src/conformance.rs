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
