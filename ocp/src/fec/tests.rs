// SPDX-License-Identifier: AGPL-3.0-only
//! Tests for the broadcast FEC layer (station #372, ocp-draft §10).

use super::*;
use std::fmt::Write as _;

const CAP: usize = BROADCAST_ITEM_MAX_BAND0;

/// Byte i of a test item with seed s: (i*31 + s) mod 256, as in the 0.3
/// session vectors.
fn item(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// xorshift64*: a small fixed-seed generator, so every run tests the same
/// cases and a failure names its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            v.swap(i, self.below(i + 1));
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// A frame with its check recomputed after an edit, as a forger would.
fn reseal(mut f: Vec<u8>) -> Vec<u8> {
    let body = f.len() - 4;
    let check = crc32c(&f[..body]);
    f[body..].copy_from_slice(&check.to_be_bytes());
    f
}

#[test]
fn crc32c_check_value() {
    // §10.3: crc32c(b"123456789") = 0xE3069283.
    assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    assert_eq!(crc32c(b""), 0);
}

#[test]
fn shard_size_from_frame_length() {
    // §10.3 table: DATAC4, DATAC3, DATAC1, DATAC17.
    for (f, t) in [(54, 36), (126, 108), (510, 492), (1184, 1166), (20, 2)] {
        assert_eq!(shard_size(f), Some(t), "F = {f}");
    }
    // §10.4 rule 1: F < 20 or F − 18 odd.
    for f in [0, 14, 18, 19, 21, 55] {
        assert_eq!(shard_size(f), None, "F = {f}");
    }
    // K for a 16 KiB item, §10.3 table.
    for (t, k) in [(36, 456), (108, 152), (492, 34), (1166, 15)] {
        assert_eq!(original_count(CAP, t), k, "T = {t}");
    }
    // §10.2: 65 024 repair shards for K = 456.
    assert_eq!(repair_limit(456), 65024);
    assert_eq!(repair_limit(1), 65535);
    assert_eq!(repair_limit(32768), 32768);
}

#[test]
fn frame_layout_is_the_spec_table() {
    let data = item(700, 2);
    let enc = Encoder::new(&data, 36, CAP).unwrap();
    assert_eq!(enc.k(), 20);
    let f = enc.original_frame(3);
    assert_eq!(f.len(), 54);
    assert_eq!(f[0], 0xB1);
    assert_eq!(f[1..9], fingerprint(&data)[..8]);
    assert_eq!(f[9..12], [0x00, 0x02, 0xBC]); // 700, u24 big-endian
    assert_eq!(f[12..14], [0x00, 0x03]);
    assert_eq!(f[14..50], data[3 * 36..4 * 36]);
    assert_eq!(f[50..54], crc32c(&f[..50]).to_be_bytes());
    let s = parse_frame(&f).unwrap();
    assert_eq!((s.size, s.index, s.t(), s.k()), (700, 3, 36, 20));
    assert_eq!(s.encode(), f);
    // The last original is padded with zeros: 700 = 19 × 36 + 16.
    let last = parse_frame(&enc.original_frame(19)).unwrap();
    assert_eq!(last.shard[..16], data[684..]);
    assert_eq!(last.shard[16..], [0; 20]);
    // A repair frame carries index K + j.
    let r = enc.repair_frames(4, 5).unwrap();
    assert_eq!(parse_frame(&r[0]).unwrap().index, 24);
}

#[test]
fn parse_applies_rules_one_to_five_in_order() {
    let enc = Encoder::new(&item(700, 2), 36, CAP).unwrap();
    let good = enc.original_frame(0);
    // Rule 1.
    assert_eq!(parse_frame(&good[..19]), Err(FrameError::BadLength(19)));
    assert_eq!(parse_frame(&good[..53]), Err(FrameError::BadLength(53)));
    // Rule 2, before the check is even looked at.
    let mut f = good.clone();
    f[0] = 0xB2;
    assert_eq!(parse_frame(&f), Err(FrameError::NotOurs(0xB2)));
    // Rule 3.
    let mut f = good.clone();
    f[20] ^= 1;
    assert_eq!(parse_frame(&f), Err(FrameError::BadCheck));
    // Rule 4: size 0, and K above 32768 (T = 2, size 65538 → K = 32769).
    let mut f = good.clone();
    f[9..12].copy_from_slice(&[0, 0, 0]);
    assert_eq!(parse_frame(&reseal(f)), Err(FrameError::EmptyItem));
    let big = ShardFrame {
        tag: [0; 8],
        size: 65538,
        index: 0,
        shard: vec![0; 2],
    };
    assert_eq!(
        parse_frame(&big.encode()),
        Err(FrameError::TooManyShards(32769))
    );
    let at_limit = ShardFrame {
        size: 65536,
        ..big.clone()
    };
    assert!(parse_frame(&at_limit.encode()).is_ok());
    // Rule 5: K = 20, so next_power_of_two is 32 and j < 65504.
    let mut f = good.clone();
    f[12..14].copy_from_slice(&(20u16 + 65503).to_be_bytes());
    assert!(parse_frame(&reseal(f)).is_ok());
    let mut f = good;
    f[12..14].copy_from_slice(&(20u16 + 65504).to_be_bytes());
    assert_eq!(
        parse_frame(&reseal(f)),
        Err(FrameError::RepairOutOfRange(65504))
    );
}

#[test]
fn encoder_refuses_what_the_wire_cannot_carry() {
    assert_eq!(
        Encoder::new(b"x", 35, CAP).err(),
        Some(FecError::BadShardSize(35))
    );
    assert_eq!(
        Encoder::new(b"x", 0, CAP).err(),
        Some(FecError::BadShardSize(0))
    );
    assert_eq!(Encoder::new(b"", 36, CAP).err(), Some(FecError::EmptyItem));
    assert_eq!(
        Encoder::new(&item(CAP + 1, 0), 36, CAP).err(),
        Some(FecError::TooLarge {
            size: CAP + 1,
            cap: CAP
        })
    );
    assert!(Encoder::new(&item(CAP, 0), 36, CAP).is_ok());
    assert_eq!(
        Encoder::new(&item(65538, 0), 2, usize::MAX).err(),
        Some(FecError::TooManyShards(32769))
    );
    let enc = Encoder::new(&item(700, 2), 36, CAP).unwrap();
    assert_eq!(
        enc.repair_frames(0, 65505).err(),
        Some(FecError::RepairOutOfRange(65504))
    );
}

/// §10.2: repair shard j is the same bytes whatever recovery count encoded
/// it, so passes can be mixed.
#[test]
fn repair_shards_do_not_depend_on_the_repair_count() {
    for (len, t) in [(1, 36), (70, 36), (700, 36), (CAP, 36), (CAP, 108)] {
        let enc = Encoder::new(&item(len, 5), t, CAP).unwrap();
        let ten = enc.repair_frames(0, 10).unwrap();
        for count in [11, 1000, repair_limit(enc.k())] {
            assert_eq!(
                enc.repair_frames(0, count).unwrap()[..10],
                ten[..],
                "len {len}, T {t}, count {count}"
            );
        }
        assert_eq!(enc.repair_frames(3, 10).unwrap(), ten[3..]);
    }
}

/// Feed `frames` in order; return what the last one did, checking every
/// earlier one was `NotYet` with the right count.
fn feed(rx: &mut Receiver, frames: &[Vec<u8>], k: usize) -> Ingest {
    for (n, f) in frames[..frames.len() - 1].iter().enumerate() {
        assert_eq!(
            rx.ingest(f),
            Ingest::NotYet {
                have: n + 1,
                need: k
            }
        );
    }
    rx.ingest(frames.last().unwrap())
}

#[test]
fn originals_alone_rebuild_without_decoding() {
    let data = item(700, 2);
    let enc = Encoder::new(&data, 36, CAP).unwrap();
    let mut rx = Receiver::new(CAP, DEFAULT_MAX_PARTIALS);
    let Ingest::Complete(r) = feed(&mut rx, &enc.original_frames(), 20) else {
        panic!("not complete");
    };
    assert_eq!(r.data, data);
    assert_eq!(r.fp, fingerprint(&data));
    assert_eq!(rx.partials(), 0);
    // Rule 9: later shards of a rebuilt item are ignored.
    assert_eq!(rx.ingest(&enc.original_frame(0)), Ingest::AlreadyDone);
}

#[test]
fn duplicates_are_ignored_and_the_first_copy_kept() {
    let data = item(100, 9);
    let enc = Encoder::new(&data, 36, CAP).unwrap();
    let mut rx = Receiver::new(CAP, DEFAULT_MAX_PARTIALS);
    let f0 = enc.original_frame(0);
    assert_eq!(rx.ingest(&f0), Ingest::NotYet { have: 1, need: 3 });
    assert_eq!(rx.ingest(&f0), Ingest::Duplicate);
    // A forged second copy of index 0 with a good check is a duplicate too:
    // the first copy stays, so the item still rebuilds right.
    let mut forged = f0.clone();
    forged[14] ^= 0xFF;
    assert_eq!(rx.ingest(&reseal(forged)), Ingest::Duplicate);
    assert_eq!(
        rx.ingest(&enc.original_frame(2)),
        Ingest::NotYet { have: 2, need: 3 }
    );
    let r = &enc.repair_frames(0, 1).unwrap()[0];
    assert_eq!(
        rx.ingest(r),
        Ingest::Complete(Rebuilt {
            fp: fingerprint(&data),
            data
        })
    );
}

#[test]
fn shards_of_different_keys_never_mix() {
    // The same item cut at T = 36 and T = 108 makes two keys.
    let data = item(300, 4);
    let a = Encoder::new(&data, 36, CAP).unwrap();
    let b = Encoder::new(&data, 108, CAP).unwrap();
    let mut rx = Receiver::new(CAP, DEFAULT_MAX_PARTIALS);
    assert_eq!(
        rx.ingest(&a.original_frame(0)),
        Ingest::NotYet { have: 1, need: 9 }
    );
    assert_eq!(
        rx.ingest(&b.original_frame(0)),
        Ingest::NotYet { have: 1, need: 3 }
    );
    assert_eq!(rx.partials(), 2);
}

#[test]
fn over_the_cap_is_dropped_and_not_stored() {
    let enc = Encoder::new(&item(1000, 1), 36, CAP).unwrap();
    let mut rx = Receiver::new(999, DEFAULT_MAX_PARTIALS);
    assert_eq!(
        rx.ingest(&enc.original_frame(0)),
        Ingest::Dropped(FrameError::OverCap {
            size: 1000,
            cap: 999
        })
    );
    assert_eq!(rx.partials(), 0);
}

#[test]
fn the_oldest_partial_is_expired_past_the_limit() {
    let encs: Vec<_> = (0..3)
        .map(|s| Encoder::new(&item(100, s), 36, CAP).unwrap())
        .collect();
    let mut rx = Receiver::new(CAP, 2);
    rx.ingest(&encs[0].original_frame(0));
    rx.ingest(&encs[1].original_frame(0));
    rx.ingest(&encs[2].original_frame(0));
    assert_eq!(rx.partials(), 2);
    // Item 0 was expired, so its shard counts from 1 again.
    assert_eq!(
        rx.ingest(&encs[0].original_frame(1)),
        Ingest::NotYet { have: 1, need: 3 }
    );
}

/// §10.4 rules 7 and 8: a forged shard with a good check spoils a rebuild;
/// the fingerprint check catches it, the bytes are never handed on, and
/// the next K shards, none of them used before, rebuild the item.
#[test]
fn a_forged_shard_is_caught_by_the_fingerprint_and_retried() {
    let data = item(700, 2);
    let enc = Encoder::new(&data, 36, CAP).unwrap();
    let mut frames = enc.original_frames();
    let mut forged = frames[5].clone();
    forged[30] ^= 0x40;
    frames[5] = reseal(forged);
    let mut rx = Receiver::new(CAP, DEFAULT_MAX_PARTIALS);
    assert_eq!(feed(&mut rx, &frames, 20), Ingest::Mismatch { have: 20 });
    // A shard already taken stays out of the next set.
    assert_eq!(rx.ingest(&enc.original_frame(5)), Ingest::Duplicate);
    let repairs = enc.repair_frames(0, 20).unwrap();
    assert_eq!(
        feed(&mut rx, &repairs, 20),
        Ingest::Complete(Rebuilt {
            fp: fingerprint(&data),
            data
        })
    );
}

/// Crashdown's #447 B1: wherever the one forged shard arrives in the
/// first K, even past `MAX_REBUILDS` or last, it spoils that set only and
/// the next K good shards rebuild the item. Originals first, and repairs
/// alone. Then the key is done, not given up.
#[test]
fn one_forged_shard_anywhere_costs_one_set_of_k() {
    let data = item(700, 2);
    let enc = Encoder::new(&data, 36, CAP).unwrap();
    let k = enc.k();
    let repairs = enc.repair_frames(0, 3 * k).unwrap();
    let mut originals_first = enc.original_frames();
    originals_first.extend_from_slice(&repairs[..k]);
    for order in [originals_first, repairs] {
        for pos in [0, 5, MAX_REBUILDS - 1, MAX_REBUILDS, 10, k - 1] {
            let mut frames = order.clone();
            let mut forged = frames[pos].clone();
            forged[FRAME_OVERHEAD - 4] ^= 0x01;
            frames[pos] = reseal(forged);
            let mut rx = Receiver::new(CAP, DEFAULT_MAX_PARTIALS);
            assert_eq!(
                feed(&mut rx, &frames[..k], k),
                Ingest::Mismatch { have: k },
                "pos {pos}"
            );
            assert_eq!(
                feed(&mut rx, &frames[k..2 * k], k),
                Ingest::Complete(Rebuilt {
                    fp: fingerprint(&data),
                    data: data.clone()
                }),
                "pos {pos}"
            );
            assert_eq!(rx.ingest(&frames[pos]), Ingest::AlreadyDone);
        }
    }
}

#[test]
fn rebuilds_are_bounded_and_a_later_pass_starts_over() {
    let data = item(100, 3);
    let enc = Encoder::new(&data, 36, CAP).unwrap();
    let k = enc.k();
    assert_eq!(k, 3);
    // Every frame forged: no set of K can match.
    let frames: Vec<_> = enc
        .original_frames()
        .into_iter()
        .chain(enc.repair_frames(0, MAX_REBUILDS * k - k).unwrap())
        .map(|mut f| {
            f[14] ^= 1;
            reseal(f)
        })
        .collect();
    let mut rx = Receiver::new(CAP, DEFAULT_MAX_PARTIALS);
    let mut out = Vec::new();
    for f in &frames {
        out.push(rx.ingest(f));
    }
    for try_ in 1..MAX_REBUILDS {
        assert_eq!(out[try_ * k - 1], Ingest::Mismatch { have: try_ * k });
    }
    assert_eq!(out[MAX_REBUILDS * k - 1], Ingest::GaveUp);
    assert_eq!(
        out.iter()
            .filter(|o| matches!(o, Ingest::Mismatch { .. } | Ingest::GaveUp))
            .count(),
        MAX_REBUILDS
    );
    assert_eq!(rx.partials(), 0);
    // Not remembered: a later, good pass rebuilds the item.
    assert_eq!(
        feed(&mut rx, &enc.original_frames(), k),
        Ingest::Complete(Rebuilt {
            fp: fingerprint(&data),
            data
        })
    );
}

/// Station #882: with a repair window of 0 (T = 2, so the item rebuilds
/// from its originals only), one bad original leaves no untaken index for
/// a second set. The key is given up on that first failed set instead of
/// waiting, every later shard a duplicate, until it is evicted; the next
/// pass then rebuilds the item.
#[test]
fn a_key_with_no_window_is_given_up_on_its_first_failed_set() {
    let data = item(64, 4);
    let enc = Encoder::new(&data, 2, 64).unwrap();
    let k = enc.k();
    assert_eq!((k, repair_window(k, 2, 64)), (32, 0));
    let mut frames = enc.original_frames();
    frames[7][14] ^= 1;
    frames[7] = reseal(frames[7].clone());
    let mut rx = Receiver::new(64, DEFAULT_MAX_PARTIALS);
    assert_eq!(feed(&mut rx, &frames, k), Ingest::GaveUp);
    assert_eq!(rx.partials(), 0);
    assert_eq!(
        feed(&mut rx, &enc.original_frames(), k),
        Ingest::Complete(Rebuilt {
            fp: fingerprint(&data),
            data
        })
    );
}

/// Station #882: K = 3 and W = 4 leave room for two disjoint sets, not
/// `MAX_REBUILDS`. The second failed set gives the key up; the one
/// untaken index left could never make a third.
#[test]
fn a_key_is_given_up_when_no_new_set_of_k_can_form() {
    let data = item(100, 3);
    let enc = Encoder::new(&data, 36, 100).unwrap();
    let k = enc.k();
    assert_eq!((k, repair_window(k, 36, 100)), (3, 4));
    let forged: Vec<_> = enc
        .original_frames()
        .into_iter()
        .chain(enc.repair_frames(0, 4).unwrap())
        .map(|mut f| {
            f[14] ^= 1;
            reseal(f)
        })
        .collect();
    let mut rx = Receiver::new(100, DEFAULT_MAX_PARTIALS);
    assert_eq!(feed(&mut rx, &forged[..3], k), Ingest::Mismatch { have: 3 });
    assert_eq!(feed(&mut rx, &forged[3..6], k), Ingest::GaveUp);
    assert_eq!(rx.partials(), 0);
    // Not remembered: a later, good pass rebuilds the item.
    assert_eq!(
        feed(&mut rx, &enc.original_frames(), k),
        Ingest::Complete(Rebuilt {
            fp: fingerprint(&data),
            data
        })
    );
}

/// Station #882, the boundary (Gaeta's N1 on #884): with K = 4 and W = 4,
/// a failed set of originals leaves exactly K untaken indices, the
/// repairs. That is still a set, so the key is kept and they rebuild it.
#[test]
fn a_key_with_exactly_k_untaken_indices_left_is_kept() {
    let data = item(120, 5);
    let enc = Encoder::new(&data, 36, 120).unwrap();
    let k = enc.k();
    assert_eq!((k, repair_window(k, 36, 120)), (4, 4));
    let mut originals = enc.original_frames();
    originals[1][14] ^= 1;
    originals[1] = reseal(originals[1].clone());
    let mut rx = Receiver::new(120, DEFAULT_MAX_PARTIALS);
    assert_eq!(feed(&mut rx, &originals, k), Ingest::Mismatch { have: 4 });
    assert_eq!(
        feed(&mut rx, &enc.repair_frames(0, 4).unwrap(), k),
        Ingest::Complete(Rebuilt {
            fp: fingerprint(&data),
            data
        })
    );
}

/// N1: rule 9's memory is bounded; the oldest key is forgotten first.
#[test]
fn rebuilt_keys_are_remembered_up_to_the_limit() {
    let mut rx = Receiver::new(CAP, DEFAULT_MAX_PARTIALS);
    let firsts: Vec<_> = (0..=MAX_DONE)
        .map(|n| {
            let data = (n as u32).to_be_bytes();
            let f = Encoder::new(&data, 36, CAP).unwrap().original_frame(0);
            assert!(matches!(rx.ingest(&f), Ingest::Complete(_)), "item {n}");
            f
        })
        .collect();
    assert!(matches!(rx.ingest(&firsts[0]), Ingest::Complete(_)));
    assert_eq!(rx.ingest(&firsts[2]), Ingest::AlreadyDone);
    assert_eq!(rx.ingest(&firsts[MAX_DONE]), Ingest::AlreadyDone);
}

/// AC 2 and 3: random items up to the cap, random K-subsets of originals
/// and repairs in random order, and corrupted frames mixed in. Each case
/// is `NotYet` until the K-th distinct shard, then the item.
#[test]
fn random_items_rebuild_from_any_k_shards() {
    let mut rng = Rng(0x0CEA_0372);
    for case in 0..40 {
        let len = if case < 3 {
            [1, CAP, 36][case]
        } else {
            1 + rng.below(CAP)
        };
        let t = [36, 108, 492][rng.below(3)];
        let data: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        let enc = Encoder::new(&data, t, CAP).unwrap();
        let k = enc.k();
        // Originals plus up to K repairs, then a random K of them.
        let r = 1 + rng.below(k);
        let mut pool = enc.original_frames();
        pool.extend(enc.repair_frames(0, r).unwrap());
        rng.shuffle(&mut pool);
        pool.truncate(k);
        let mut rx = Receiver::new(CAP, DEFAULT_MAX_PARTIALS);
        for (n, f) in pool.iter().enumerate() {
            // A corrupted copy first: one bit anywhere, always dropped.
            let mut bad = f.clone();
            let bit = rng.below(bad.len() * 8);
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(
                matches!(rx.ingest(&bad), Ingest::Dropped(_)),
                "case {case}: bit {bit} not dropped"
            );
            let got = rx.ingest(f);
            if n + 1 < k {
                assert_eq!(
                    got,
                    Ingest::NotYet {
                        have: n + 1,
                        need: k
                    },
                    "case {case}"
                );
            } else {
                assert_eq!(
                    got,
                    Ingest::Complete(Rebuilt {
                        fp: fingerprint(&data),
                        data: data.clone()
                    }),
                    "case {case}: len {len}, T {t}, K {k}, R {r}"
                );
            }
        }
    }
}

/// Repair shards from far apart passes (high indices, up to the last one
/// inside the receiver's window) mix with originals.
#[test]
fn high_repair_indices_from_later_passes_decode() {
    let data = item(CAP, 7);
    let enc = Encoder::new(&data, 36, CAP).unwrap();
    let k = enc.k();
    let window = repair_window(k, 36, CAP);
    assert!(window > 3 * k, "window {window}, K {k}");
    let late = enc.repair_frames(window - (k - k / 2), window).unwrap();
    let mut rx = Receiver::new(CAP, DEFAULT_MAX_PARTIALS);
    let mut frames: Vec<_> = enc.original_frames()[..k / 2].to_vec();
    frames.extend_from_slice(&late[..k - k / 2]);
    let Ingest::Complete(r) = feed(&mut rx, &frames, k) else {
        panic!("not complete");
    };
    assert_eq!(r.data, data);
}

// ------------------------------------------------------------------ memory

/// Station #459: the repair window is the most repair indices whose
/// rebuild fits [`DECODE_WORK_PER_CAP`] × cap, and one more does not fit.
#[test]
fn repair_window_is_the_decoder_budget() {
    let budget = DECODE_WORK_PER_CAP * CAP;
    // (T, K, window) at the Band 0 cap: the near-cap items of DATAC4,
    // DATAC3 and DATAC1 frames, T = 2 at the cap, and a one-shard item.
    for (t, k, window) in [
        (36, 456, 1536),
        (108, 152, 768),
        (492, 34, 192),
        (2, 8192, 0),
        (2, 1, 2047),
        (36, 1, 2047),
    ] {
        assert_eq!(repair_window(k, t, CAP), window, "T {t}, K {k}");
        assert!(decode_work_bytes(k, window, t) <= budget, "T {t}, K {k}");
        assert!(decode_work_bytes(k, window + 1, t) > budget, "T {t}, K {k}");
    }
    assert_eq!(decode_work_bytes(456, 0, 36), 0);
    assert_eq!(decode_work_bytes(1, 65535, 36), 65536 * 64);
    // Never past rule 5, and nothing for a cap of 0.
    assert_eq!(repair_window(1, 2, usize::MAX), repair_limit(1));
    assert_eq!(repair_window(1, 36, 0), 0);
}

/// Station #459: one repair frame with a high index (4.2 MB of decoder
/// work for a one-byte item before) is dropped before it is stored, and
/// the last index inside the window still rebuilds.
#[test]
fn repairs_past_the_window_are_dropped_not_stored() {
    let enc = Encoder::new(b"x", 36, CAP).unwrap();
    let window = repair_window(1, 36, CAP);
    let hi = repair_limit(1) - 1;
    let mut rx = Receiver::new(CAP, DEFAULT_MAX_PARTIALS);
    for j in [hi, window] {
        assert_eq!(
            rx.ingest(&enc.repair_frames(j, j + 1).unwrap()[0]),
            Ingest::Dropped(FrameError::RepairOverWindow { j, window })
        );
    }
    assert_eq!(rx.partials(), 0);
    let Ingest::Complete(r) = rx.ingest(&enc.repair_frames(window - 1, window).unwrap()[0]) else {
        panic!("the last repair in the window does not rebuild");
    };
    assert_eq!(r.data, b"x");
}

/// Station #459: a 16 KiB item at T = 2 (K = 8192, the smallest shard)
/// still rebuilds from its originals, and its repairs, whose rebuild
/// would need a 1 MiB work area, are dropped. Its heap is measured in
/// `tests/fec_memory.rs`.
#[test]
fn a_t2_item_at_the_cap_rebuilds_from_originals_only() {
    let data = item(CAP, 9);
    let enc = Encoder::new(&data, 2, CAP).unwrap();
    assert_eq!(enc.k(), 8192);
    let mut rx = Receiver::new(CAP, 1);
    assert_eq!(
        rx.ingest(&enc.repair_frames(0, 1).unwrap()[0]),
        Ingest::Dropped(FrameError::RepairOverWindow { j: 0, window: 0 })
    );
    let Ingest::Complete(r) = feed(&mut rx, &enc.original_frames(), 8192) else {
        panic!("not complete");
    };
    assert_eq!(r.data, data);
}

/// Station #145: `parse_shard` borrows the shard bytes from the frame, and
/// `parse_frame` is the same fields with a copy.
#[test]
fn parse_shard_borrows_the_shard_from_the_frame() {
    let f = Encoder::new(&item(100, 5), 36, CAP)
        .unwrap()
        .original_frame(1);
    let s = parse_shard(&f).unwrap();
    assert_eq!(s.shard.as_ptr(), f[14..].as_ptr());
    assert_eq!((s.t(), s.k(), s.index, s.size), (36, 3, 1, 100));
    assert_eq!(s.to_frame(), parse_frame(&f).unwrap());
    assert_eq!(parse_shard(&f[..19]), Err(FrameError::BadLength(19)));
}

/// Station #459: a shard larger than the cap is dropped, since one shard
/// would hold more than a whole item.
#[test]
fn a_shard_above_the_cap_is_dropped() {
    let enc = Encoder::new(&item(10, 3), 102, CAP).unwrap();
    let mut rx = Receiver::new(100, DEFAULT_MAX_PARTIALS);
    assert_eq!(
        rx.ingest(&enc.original_frame(0)),
        Ingest::Dropped(FrameError::ShardOverCap { t: 102, cap: 100 })
    );
    assert_eq!(rx.partials(), 0);
    let mut rx = Receiver::new(102, DEFAULT_MAX_PARTIALS);
    assert!(matches!(
        rx.ingest(&enc.original_frame(0)),
        Ingest::Complete(_)
    ));
}

// ------------------------------------------------------------------ vectors

const VECTORS: &str = include_str!("../../tests/vectors/ocp-0.3-broadcast-fec.hex");

/// The vectors file (§10.6, V1 to V5), as this encoder makes it.
fn vectors_text() -> String {
    let mut s = String::new();
    s.push_str(
        "# OCP 0.3 broadcast FEC test vectors (oceanmail-station #372).\n\
         # ocp-draft section \"OCP 0.3 broadcast FEC\" (station #370), 10.6.\n\
         # Byte i of an item with seed s is (i*31 + s) mod 256. T = 36\n\
         # (DATAC4). Each frame line is one whole shard frame in hex: fmt,\n\
         # tag, size, index, shard, check. Repair shards come from\n\
         # reed-solomon-simd 3.1.0's LowRateEncoder; any library that\n\
         # replaces it must give these bytes.\n\
         # Generated by ocp/src/fec/tests.rs (OCP_WRITE_VECTORS=1); do not\n\
         # edit by hand.\n",
    );
    let v1 = item(1, 1);
    let e1 = Encoder::new(&v1, 36, CAP).unwrap();
    let _ = writeln!(s, "\nvector V1\nitem {}\nt 36\nk 1", hex(&v1));
    let _ = writeln!(s, "frame {}", hex(&e1.original_frame(0)));
    for f in e1.repair_frames(0, 2).unwrap() {
        let _ = writeln!(s, "frame {}", hex(&f));
    }
    let v2 = item(700, 2);
    let e2 = Encoder::new(&v2, 36, CAP).unwrap();
    let _ = writeln!(s, "\nvector V2\nitem {}\nt 36\nk 20", hex(&v2));
    for f in e2.original_frames() {
        let _ = writeln!(s, "frame {}", hex(&f));
    }
    for f in e2.repair_frames(0, 10).unwrap() {
        let _ = writeln!(s, "frame {}", hex(&f));
    }
    let _ = writeln!(
        s,
        "\nvector V3\n# V2 rebuilt from repair shards 10 to 29 only (decoder recovery count 30)."
    );
    for f in e2.repair_frames(10, 30).unwrap() {
        let _ = writeln!(s, "frame {}", hex(&f));
    }
    let mut v4 = e2.original_frame(0);
    v4[14] ^= 0x01;
    let _ = writeln!(
        s,
        "\nvector V4\n# V2 original frame 0 with bit 0 of shard byte 0 flipped: check rejects it.\nbad {}",
        hex(&v4)
    );
    let mut v5 = e2.original_frame(5);
    v5[30] ^= 0x40;
    let _ = writeln!(
        s,
        "\nvector V5\n# V2 originals 0-19 with frame 5 forged (one shard bit, check recomputed):\n\
         # the rebuilt item's fingerprint does not match the tag.\nforged {}",
        hex(&reseal(v5))
    );
    s
}

/// One vector's lines of `key`, hex-decoded.
fn lines(vector: &str, key: &str) -> Vec<Vec<u8>> {
    let mut on = false;
    let mut out = Vec::new();
    for l in VECTORS.lines() {
        if let Some(v) = l.strip_prefix("vector ") {
            on = v == vector;
        } else if on {
            if let Some(h) = l.strip_prefix(&format!("{key} ")) {
                out.push(unhex(h));
            }
        }
    }
    out
}

#[test]
fn vectors_file_is_what_the_encoder_makes() {
    if std::env::var_os("OCP_WRITE_VECTORS").is_some() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/vectors/ocp-0.3-broadcast-fec.hex"
        );
        std::fs::write(path, vectors_text()).unwrap();
        return;
    }
    assert_eq!(VECTORS, vectors_text());
}

#[test]
fn vectors_decode_as_the_spec_says() {
    // V1: K = 1, and each of its three frames alone rebuilds the item.
    let v1 = lines("V1", "item").remove(0);
    let f1 = lines("V1", "frame");
    assert_eq!(f1.len(), 3);
    for f in &f1 {
        let mut rx = Receiver::new(CAP, DEFAULT_MAX_PARTIALS);
        let Ingest::Complete(r) = rx.ingest(f) else {
            panic!("V1 frame alone");
        };
        assert_eq!(r.data, v1);
    }
    // V2: 20 originals and 10 repairs.
    let v2 = lines("V2", "item").remove(0);
    let f2 = lines("V2", "frame");
    assert_eq!(f2.len(), 30);
    // V3: repair shards 10 to 29 alone.
    let f3 = lines("V3", "frame");
    assert_eq!(f3.len(), 20);
    let mut rx = Receiver::new(CAP, DEFAULT_MAX_PARTIALS);
    let Ingest::Complete(r) = feed(&mut rx, &f3, 20) else {
        panic!("V3");
    };
    assert_eq!(r.data, v2);
    // V3's first ten repair shards are V2's repair frames 10.. : the same
    // bytes whatever the recovery count (V2 used 10, V3 30).
    assert_eq!(
        parse_frame(&f3[0]).unwrap().index,
        20 + 10,
        "V3 starts at repair 10"
    );
    // V4: check rejects it.
    let v4 = lines("V4", "bad").remove(0);
    assert_eq!(parse_frame(&v4), Err(FrameError::BadCheck));
    // V5: the forged frame parses, and the rebuild is refused.
    let v5 = lines("V5", "forged").remove(0);
    assert!(parse_frame(&v5).is_ok());
    let mut frames = f2[..20].to_vec();
    frames[5] = v5;
    let mut rx = Receiver::new(CAP, DEFAULT_MAX_PARTIALS);
    assert_eq!(feed(&mut rx, &frames, 20), Ingest::Mismatch { have: 20 });
}

/// What the `fec_frame` fuzz target does, over its committed seeds and a
/// burst of random and mutated frames, so a stable `cargo test` catches a
/// panic or a round-trip break before the nightly fuzz job does.
#[test]
fn fuzz_target_body_holds_on_seeds_and_random_frames() {
    fn body(data: &[u8]) {
        if let Ok(shard) = parse_frame(data) {
            assert_eq!(shard.encode(), data);
        }
        let mut rx = Receiver::new(CAP, 4);
        let _ = rx.ingest(data);
    }
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/fuzz/corpus/fec_frame");
    let mut seeds = 0;
    for e in std::fs::read_dir(dir).unwrap() {
        body(&std::fs::read(e.unwrap().path()).unwrap());
        seeds += 1;
    }
    assert!(seeds >= 6);
    let enc = Encoder::new(&item(700, 2), 36, CAP).unwrap();
    let good = enc.original_frame(0);
    let mut rng = Rng(0xF0CC_0372);
    for _ in 0..20_000 {
        let len = rng.below(80);
        let mut f: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        body(&f);
        // A real frame with random header bytes, resealed so it parses as
        // far as the size, index and repair-range rules.
        f = good.clone();
        for _ in 0..1 + rng.below(3) {
            let at = rng.below(14);
            f[at] = rng.next() as u8;
        }
        body(&reseal(f));
    }
}
