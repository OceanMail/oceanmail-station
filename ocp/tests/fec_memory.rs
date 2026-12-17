//! Station #459: the heap a broadcast FEC [`Receiver`] holds and allocates
//! for one item is bounded by its item cap, whatever a sender sends. A
//! counting allocator measures it. This file is its own test binary with
//! one test, so nothing else allocates while it measures.

use oceanmail_ocp::fec::{
    repair_limit, repair_window, Encoder, Ingest, Receiver, BROADCAST_ITEM_MAX_BAND0 as CAP,
    DECODE_WORK_PER_CAP,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(n: usize) {
    let now = LIVE.fetch_add(n, Relaxed) + n;
    PEAK.fetch_max(now, Relaxed);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            grew(l.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            grew(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        LIVE.fetch_sub(l.size(), Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            // Old and new may both be live while the block moves.
            grew(new);
            LIVE.fetch_sub(l.size(), Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const KIB: usize = 1024;

/// Heap one partial item may hold: its shards (K × T, under the cap plus
/// T), their indices (2 × K, at most the cap plus 2) and the taken-index
/// bits, plus a fixed allowance for the map entry.
const PER_PARTIAL: usize = 2 * CAP + 4 * KIB;

/// Extra heap while one frame is handled: the decoder work area (at most
/// `DECODE_WORK_PER_CAP` × cap), the rebuilt item (under the cap plus T)
/// and the parsed frame, plus a fixed allowance for the decoder's own
/// bookkeeping.
const PER_FRAME: usize = DECODE_WORK_PER_CAP * CAP + 2 * CAP + 16 * KIB;

fn item(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i * 31) as u8 ^ seed).collect()
}

/// Heap held now, from `base`.
fn held(base: usize) -> usize {
    LIVE.load(Relaxed).saturating_sub(base)
}

/// Ingest one frame; return what it did and the peak heap, from `base`,
/// while it was handled.
fn ingest(rx: &mut Receiver, frame: &[u8], base: usize) -> (Ingest, usize) {
    PEAK.store(LIVE.load(Relaxed), Relaxed);
    let got = rx.ingest(frame);
    (got, PEAK.load(Relaxed).saturating_sub(base))
}

#[test]
fn receiver_heap_is_bounded_by_the_cap() {
    // reed-solomon-simd builds its tables on first use and keeps them for
    // the life of the process: not the receiver's to bound.
    let warm = Encoder::new(b"warm up", 36, CAP).unwrap();
    let mut rx = Receiver::new(CAP, 1);
    assert!(matches!(
        rx.ingest(&warm.repair_frames(0, 1).unwrap()[0]),
        Ingest::Complete(_)
    ));
    drop(rx);

    // 1. T = 2 at the cap: K = 8192 shards of 2 bytes (328 KB before).
    let data = item(CAP, 1);
    let enc = Encoder::new(&data, 2, CAP).unwrap();
    let frames = enc.original_frames();
    let base = LIVE.load(Relaxed);
    let mut rx = Receiver::new(CAP, 1);
    for f in &frames[..8191] {
        let (got, peak) = ingest(&mut rx, f, base);
        assert!(matches!(got, Ingest::NotYet { .. }));
        assert!(peak <= PER_PARTIAL + PER_FRAME, "peak {peak}");
    }
    let h = held(base);
    eprintln!("T = 2, K = 8192: {h} B held after 8191 shards");
    assert!(h <= PER_PARTIAL, "T = 2 partial holds {h} B");
    let (got, peak) = ingest(&mut rx, &frames[8191], base);
    eprintln!("T = 2, K = 8192: {peak} B peak for the last shard");
    assert!(peak <= PER_PARTIAL + PER_FRAME, "peak {peak}");
    let Ingest::Complete(r) = got else {
        panic!("not complete")
    };
    assert_eq!(r.data, data);
    drop((r, rx));
    assert!(held(base) <= KIB, "{} B left", held(base));

    // 2. One high-index repair frame for a one-byte item (a 4.2 MB decoder
    //    work area before): dropped, nothing kept.
    let one = Encoder::new(b"x", 36, CAP).unwrap();
    let hi = repair_limit(1) - 1;
    let forged = one.repair_frames(hi, hi + 1).unwrap();
    let base = LIVE.load(Relaxed);
    let mut rx = Receiver::new(CAP, 1);
    let (got, peak) = ingest(&mut rx, &forged[0], base);
    assert!(matches!(got, Ingest::Dropped(_)), "{got:?}");
    eprintln!("one repair frame at j = {hi}: {peak} B peak");
    assert!(peak <= 2 * KIB, "peak {peak}");
    drop(rx);

    // 3. The worst rebuild inside the window: K − 1 originals, then the
    //    highest repair index the window allows, for the smallest and the
    //    largest item at each T.
    for t in [2, 36, 108, 492] {
        for size in [1, CAP] {
            let data = item(size, 2);
            let enc = Encoder::new(&data, t, CAP).unwrap();
            let k = enc.k();
            let window = repair_window(k, t, CAP);
            if window == 0 {
                continue;
            }
            let last = enc.repair_frames(window - 1, window).unwrap();
            let originals = enc.original_frames();
            let base = LIVE.load(Relaxed);
            let mut rx = Receiver::new(CAP, 1);
            for f in &originals[..k - 1] {
                rx.ingest(f);
            }
            let (got, peak) = ingest(&mut rx, &last[0], base);
            eprintln!(
                "T = {t}, size {size}, K = {k}, j = {}: {peak} B peak",
                window - 1
            );
            assert!(
                peak <= PER_PARTIAL + PER_FRAME,
                "T {t}, size {size}: peak {peak}"
            );
            let Ingest::Complete(r) = got else {
                panic!("T {t}, size {size}: not complete")
            };
            assert_eq!(r.data, data);
        }
    }

    // 4. A full receiver of forged T = 2 keys at the cap, one frame each.
    let base = LIVE.load(Relaxed);
    let max = 100;
    let mut rx = Receiver::new(CAP, max);
    for n in 0..2 * max {
        let mut data = item(CAP, 3);
        data[..8].copy_from_slice(&(n as u64).to_be_bytes());
        let f = Encoder::new(&data, 2, CAP).unwrap().original_frame(0);
        rx.ingest(&f);
    }
    let h = held(base);
    eprintln!("{max} partials at T = 2: {h} B held");
    assert_eq!(rx.partials(), max);
    assert!(h <= max * PER_PARTIAL, "{max} partials hold {h} B");
    drop(rx);

    // 5. Station #145: frames over a small receiver's cap, by item size and
    //    by shard size, are dropped without copying their shard bytes.
    let small = 64 * KIB;
    let big_item = Encoder::new(&item(small + 1, 4), 492, small + 1)
        .unwrap()
        .original_frame(0);
    let big_shard = Encoder::new(&item(10, 5), small + 2, small + 2)
        .unwrap()
        .original_frame(0);
    let mut rx = Receiver::new(small, 1);
    for (what, f) in [("item", &big_item), ("shard", &big_shard)] {
        // From the heap just before this frame: the test harness's capture
        // of the line below allocates too.
        let base = LIVE.load(Relaxed);
        let (got, peak) = ingest(&mut rx, f, base);
        assert!(matches!(got, Ingest::Dropped(_)), "{what}: {got:?}");
        eprintln!("over the cap by {what}: {peak} B peak");
        assert_eq!(peak, 0, "over the cap by {what}: {peak} B allocated");
    }
}
