// SPDX-License-Identifier: AGPL-3.0-only
//! Tests for broadcast send (station #840). The "Mercury" is two byte
//! buffers: what the sender writes to its control and broadcast ports.
//! No RF claim.

use super::*;
use crate::broadcast::{BroadcastRx, KissDecoder, KissFrame, Limits};
use crate::fec::{parse_frame, Ingest, BROADCAST_ITEM_MAX_BAND0};
use crate::wire::fingerprint;
use std::ffi::OsString;
use std::time::Instant;

/// The shard size of the #823 S0 runs: 104-byte shards in a 122-byte frame.
const T: usize = 104;

fn item(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(29).wrapping_add(7))
        .collect()
}

fn lab() -> LabOnly {
    LabOnly::from_env(Some(OsString::from("1").as_os_str())).unwrap()
}

fn indices(frames: &[Vec<u8>]) -> Vec<usize> {
    frames
        .iter()
        .map(|f| usize::from(parse_frame(f).unwrap().index))
        .collect()
}

#[test]
fn only_lab_mode_exactly_1_may_send() {
    for v in [None, Some("0"), Some("true"), Some("1 "), Some("")] {
        let v = v.map(OsString::from);
        assert!(
            matches!(LabOnly::from_env(v.as_deref()), Err(SendError::NotLab)),
            "{v:?} must be refused"
        );
    }
    lab();
}

#[test]
fn the_first_pass_sends_originals_then_new_repairs_and_later_passes_new_repairs() {
    // 2 KiB: K = 20 at T = 104, the #823 Emergency size.
    let mut c = Carousel::new(&item(2048), T, BROADCAST_ITEM_MAX_BAND0).unwrap();
    let k = c.k();
    assert_eq!(k, 20);
    let p0 = c.next_pass(10);
    assert_eq!(indices(&p0), (0..k + 10).collect::<Vec<_>>());
    let p1 = c.next_pass(10);
    assert_eq!(indices(&p1), (k + 10..k + 20).collect::<Vec<_>>());
    let p2 = c.next_pass(5);
    assert_eq!(indices(&p2), (k + 20..k + 25).collect::<Vec<_>>());
    assert_eq!(c.passes(), 3);
    // Every frame of one item carries the same tag, size and T.
    let f0 = parse_frame(&p0[0]).unwrap();
    for f in p0.iter().chain(&p1).chain(&p2) {
        let f = parse_frame(f).unwrap();
        assert_eq!((f.tag, f.size, f.shard.len()), (f0.tag, 2048, T));
    }
}

#[test]
fn repair_indices_stay_below_the_window_and_wrap_to_0() {
    let mut c = Carousel::new(&item(2048), T, BROADCAST_ITEM_MAX_BAND0).unwrap();
    let (k, w) = (c.k(), c.window());
    assert_eq!(w, fec::repair_window(k, T, BROADCAST_ITEM_MAX_BAND0));
    assert!(w > 0);
    c.next_pass(0);
    let all = c.next_pass(w + 3);
    let got = indices(&all);
    let want: Vec<usize> = (0..w).chain(0..3).map(|j| k + j).collect();
    assert_eq!(got, want);
    assert!(got.iter().all(|&i| i - k < w));
}

#[test]
fn a_t_whose_window_is_0_is_refused() {
    // T = 2 near the cap: K = 8192, and one repair would need a 1 MiB work
    // area (fec::repair_window).
    assert!(matches!(
        Carousel::new(&item(16 * 1024), 2, BROADCAST_ITEM_MAX_BAND0),
        Err(SendError::NoRepairWindow { k: 8192, t: 2 })
    ));
    assert!(matches!(
        Carousel::new(&item(16 * 1024 + 1), T, BROADCAST_ITEM_MAX_BAND0),
        Err(SendError::Fec(FecError::TooLarge { .. }))
    ));
}

#[test]
fn a_call_sign_that_could_break_the_control_line_is_refused() {
    for bad in ["", "TOO-LONG-CALLSIGN", "A B", "A\rLISTEN OFF", "Ä"] {
        assert!(
            matches!(
                Sender::new(lab(), Vec::new(), Vec::new(), bad, 2300),
                Err(SendError::BadCall(_))
            ),
            "{bad:?}"
        );
    }
}

#[tokio::test]
async fn a_pass_is_one_cqframe_then_its_frames_as_kiss_data_in_order() {
    let mut c = Carousel::new(&item(2048), T, BROADCAST_ITEM_MAX_BAND0).unwrap();
    let frames = c.next_pass(10);
    let mut s = Sender::new(lab(), Vec::new(), Vec::new(), "KT6ABC", 2300).unwrap();
    s.send_pass(&frames).await.unwrap();
    let more = c.next_pass(4);
    s.send_pass(&more).await.unwrap();
    let (ctl, bc) = s.into_inner();
    assert_eq!(ctl, b"CQFRAME KT6ABC 2300\rCQFRAME KT6ABC 2300\r");
    let mut dec = KissDecoder::default();
    let mut out: Vec<KissFrame> = Vec::new();
    dec.push(&bc, &mut out);
    assert!(out.iter().all(|f| f.cmd == KISS_DATA));
    let sent: Vec<Vec<u8>> = frames.iter().chain(&more).cloned().collect();
    assert_eq!(
        out.iter().map(|f| f.payload.clone()).collect::<Vec<_>>(),
        sent
    );
}

#[tokio::test]
async fn a_listener_that_lost_half_the_first_pass_rebuilds_with_the_second() {
    let data = item(2048);
    let mut c = Carousel::new(&data, T, BROADCAST_ITEM_MAX_BAND0).unwrap();
    let mut s = Sender::new(lab(), Vec::new(), Vec::new(), "KT6ABC", 2300).unwrap();
    let p0 = c.next_pass(10);
    let p1 = c.next_pass(10);
    s.send_pass(&p0).await.unwrap();
    s.send_pass(&p1).await.unwrap();
    let (_, bc) = s.into_inner();
    let mut dec = KissDecoder::default();
    let mut out = Vec::new();
    dec.push(&bc, &mut out);
    // Lose every second frame of the first pass: 15 of its 30 frames are
    // heard, fewer than K = 20, so 5 must come from the second pass.
    let heard: Vec<_> = out
        .iter()
        .enumerate()
        .filter(|(i, _)| *i >= p0.len() || i % 2 != 0)
        .map(|(_, f)| f)
        .collect();
    let mut rx = BroadcastRx::new(Limits::default());
    let now = Instant::now();
    let mut rebuilt = None;
    for (i, f) in heard.iter().enumerate() {
        if let Some(Ingest::Complete(r)) = rx.frame(f, now) {
            rebuilt = Some((i, r));
            break;
        }
    }
    let (i, r) = rebuilt.expect("rebuilt");
    assert_eq!(i, 15 + 4, "the 5th frame of the second pass completes it");
    assert_eq!(r.data, data);
    assert_eq!(r.fp, fingerprint(&data));
}
