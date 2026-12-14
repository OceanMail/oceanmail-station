// SPDX-License-Identifier: AGPL-3.0-only
//! OCP 0.3 broadcast FEC receiver and decoder over arbitrary shard sets
//! (station #383, ocp-draft §10.4; gate OCP-8). Broadcast shards come from
//! anyone in radio range, so one receiver is fed a whole sequence of frames:
//! wrong lengths, duplicate and out-of-range indices, mixed item keys,
//! truncated frames, and frames resealed with a good check so they get past
//! rule 3 and reach the decoder.
//!
//! Input: one byte that sets the receiver's partial-item limit (1 to 8),
//! then records `[ctl][len][len bytes]` until the input ends (a short last
//! record is a truncated frame). `ctl` bit 0 reseals the frame (check
//! recomputed), bit 1 sets `fmt` to 0xB1, and bit 2 adds 256 to `len`, so a
//! frame can be as long as DATAC1's 510 bytes.
//!
//! Checked on every frame:
//! - no panic;
//! - a `Complete` item has the frame's `size`, its fingerprint is the one
//!   reported, and it starts with the frame's `tag` (rules 7 and 8);
//! - the receiver keeps at most its partial-item limit;
//! - memory: a counting allocator bounds the heap the receiver holds after
//!   each frame, and the peak while it handles one (see `held_bound` and
//!   `peak_bound`).
#![no_main]

use libfuzzer_sys::fuzz_target;
use oceanmail_ocp::fec::{
    crc32c, parse_frame, Encoder, Ingest, Receiver, BROADCAST_ITEM_MAX_BAND0 as CAP, MAX_DONE,
    SHARD_FMT,
};
use oceanmail_ocp::wire::fingerprint;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// Counts the bytes the process has asked for and not yet freed, and the
/// highest that count reached since the last [`reset_peak`].
struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(n: usize) {
    let now = LIVE.fetch_add(n, Relaxed) + n;
    PEAK.fetch_max(now, Relaxed);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            grew(l.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = System.alloc_zeroed(l);
        if !p.is_null() {
            grew(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l);
        LIVE.fetch_sub(l.size(), Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        // A realloc that moves the block holds old and new at once, so the
        // peak counts both before the old size is given back.
        let q = System.realloc(p, l, new);
        if !q.is_null() {
            grew(new);
            LIVE.fetch_sub(l.size(), Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn reset_peak() -> usize {
    let now = LIVE.load(Relaxed);
    PEAK.store(now, Relaxed);
    now
}

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

/// Most frames one input feeds, so one input stays fast.
const MAX_FRAMES: usize = 512;

/// Heap one partial item may hold. Today the worst case is the smallest
/// shard (T = 2, rule 1): a 16 KiB item is K = 8192 shards of 2 bytes, each
/// its own allocation and a 32-byte `(u16, Vec<u8>)` entry (up to 2× for
/// `Vec` growth, 512 KiB), and the `held` index set reaches every index a
/// key can have (65 536 `u16`s, about 400 KiB). Measured at T = 2: about
/// 330 KiB for one set of K, so 20× the cap. That this is not "the cap plus
/// a fixed overhead" is a receiver finding, station #459; this
/// bound is what the receiver keeps today, so the target catches growth past
/// it (a leak, a lost expiry), and it tightens when the receiver changes.
const PER_PARTIAL: usize = MIB;

/// Heap the rule 9 memory may hold: [`MAX_DONE`] item keys (24 bytes) in a
/// set and in an order queue, with growth room.
const DONE: usize = MAX_DONE * 24 * 6;

/// Small fixed structures: the partials map and the receiver itself.
const FIXED: usize = 64 * KIB;

/// Heap the receiver may hold between frames.
fn held_bound(max_partials: usize) -> usize {
    max_partials * PER_PARTIAL + DONE + FIXED
}

/// Extra heap allowed while the receiver handles one frame of shard size
/// `t`, on top of [`held_bound`]. A rebuild that uses a repair shard sizes the
/// decoder by the highest repair index j it holds (recovery count j + 1), and
/// reed-solomon-simd works on shards rounded up to 64 bytes, so the work area
/// is about (j + 1) × round64(T) and j can be up to 65 535 − K (rule 5):
/// 4 MiB at T = 2 or 36, 8 MiB at T = 108, 32 MiB at T = 492, from one frame.
/// Measured: 4.2 MiB for a one-shard item (K = 1) and its repair j = 65 534.
/// Also station #459. The item itself (at most the cap) and a
/// copy of the set are inside the 1 MiB margin.
fn peak_extra(t: usize) -> usize {
    65_536 * t.div_ceil(64) * 64 * 5 / 4 + MIB
}

/// Rebuild one item from a repair shard, once per process, before anything
/// is measured. reed-solomon-simd builds its lookup tables (several MiB) on
/// first use and keeps them for the life of the process; they are not the
/// receiver's to bound.
fn warm_up() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let enc = Encoder::new(b"warm up", 36, CAP).expect("small item");
        let repair = enc.repair_frames(0, 1).expect("one repair");
        let mut rx = Receiver::new(CAP, 1);
        assert!(matches!(rx.ingest(&repair[0]), Ingest::Complete(_)));
    });
}

fn reseal(f: &mut [u8]) {
    if f.len() >= 4 {
        let body = f.len() - 4;
        let check = crc32c(&f[..body]);
        f[body..].copy_from_slice(&check.to_be_bytes());
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&first, mut rest)) = data.split_first() else {
        return;
    };
    warm_up();
    let max_partials = 1 + usize::from(first % 8);
    let mut frame: Vec<u8> = Vec::with_capacity(512);
    let mut rx = Receiver::new(CAP, max_partials);
    let base = LIVE.load(Relaxed);
    let held = held_bound(max_partials);

    for _ in 0..MAX_FRAMES {
        let [ctl, len, tail @ ..] = rest else {
            break;
        };
        let len = usize::from(*len) + if ctl & 4 != 0 { 256 } else { 0 };
        let take = len.min(tail.len());
        frame.clear();
        frame.extend_from_slice(&tail[..take]);
        rest = &tail[take..];
        if ctl & 2 != 0 && !frame.is_empty() {
            frame[0] = SHARD_FMT;
        }
        if ctl & 1 != 0 {
            reseal(&mut frame);
        }
        let parsed = parse_frame(&frame).ok();
        let t = parsed.as_ref().map_or(0, |s| s.shard.len());

        let before = reset_peak();
        let now = before.saturating_sub(base);
        assert!(
            now <= held,
            "receiver holds {now} B before a frame, bound {held} B"
        );
        let got = rx.ingest(&frame);
        let peak = PEAK.load(Relaxed).saturating_sub(base);
        assert!(
            peak <= held + peak_extra(t),
            "one frame (T = {t}) took the heap to {peak} B, bound {} B",
            held + peak_extra(t)
        );
        assert!(rx.partials() <= max_partials);

        if let Ingest::Complete(item) = &got {
            let s = parsed.expect("a frame that completes an item parses");
            assert_eq!(item.data.len(), s.size, "rebuilt item has the frame's size");
            assert!(item.data.len() <= CAP);
            assert_eq!(
                fingerprint(&item.data),
                item.fp,
                "reported fingerprint is the item's"
            );
            assert_eq!(item.fp[..8], s.tag, "item matches the frame's tag");
        }
        drop(got);
        if rest.is_empty() {
            break;
        }
    }
    drop(rx);
    // Nothing the receiver made outlives it.
    assert!(LIVE.load(Relaxed) <= base + FIXED);
});
