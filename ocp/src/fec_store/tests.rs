// SPDX-License-Identifier: AGPL-3.0-only
//! Tests for the durable broadcast shard store (station #378).

use super::*;
use crate::fec::{crc32c, original_count, repair_window, Encoder, FrameError};
use crate::store::temp_dir;
use crate::wire::fingerprint;

const CAP: usize = BROADCAST_ITEM_MAX_BAND0;
const T: usize = 100;
const NOW: u64 = 1_800_000_000;

fn item(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// A frame with its check recomputed after an edit, as a forger would.
fn reseal(mut f: Vec<u8>) -> Vec<u8> {
    let body = f.len() - 4;
    let check = crc32c(&f[..body]);
    f[body..].copy_from_slice(&check.to_be_bytes());
    f
}

/// Delivered items, for `deliver`.
#[derive(Default)]
struct Sink(Vec<Rebuilt>);

impl Sink {
    fn deliver(&mut self) -> impl FnMut(&Rebuilt) -> io::Result<()> + '_ {
        |r| {
            self.0.push(r.clone());
            Ok(())
        }
    }
}

fn open(dir: &Path, cfg: ShardStoreConfig, now: u64, sink: &mut Sink) -> ShardStore {
    ShardStore::open(dir, cfg, now, &mut sink.deliver()).unwrap()
}

fn take(store: &mut ShardStore, frame: &[u8], now: u64, sink: &mut Sink) -> Ingest {
    store.ingest(frame, now, &mut sink.deliver()).unwrap()
}

/// Names in `dir`, sorted.
fn listing(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

/// A log file's records, parsed here independently of the store.
fn log_frames(path: &Path) -> Vec<Vec<u8>> {
    let bytes = fs::read(path).unwrap();
    assert_eq!(&bytes[..8], b"OCPFECS1");
    let mut out = Vec::new();
    let mut off = 24;
    while off < bytes.len() {
        let len = u32::from_be_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
        out.push(bytes[off + 4..off + 4 + len].to_vec());
        off += 4 + len;
    }
    assert_eq!(off, bytes.len(), "no torn record");
    out
}

/// A log file's `born`.
fn log_born(path: &Path) -> u64 {
    u64::from_be_bytes(fs::read(path).unwrap()[8..16].try_into().unwrap())
}

/// The one key file in `store_dir`.
fn key_file(store_dir: &Path) -> PathBuf {
    let names = listing(store_dir);
    assert_eq!(names.len(), 1, "{names:?}");
    store_dir.join(&names[0])
}

fn refuse(_: &Rebuilt) -> io::Result<()> {
    Err(io::Error::other("disk full"))
}

#[test]
fn shards_are_stored_durably_and_removed_once_the_item_is_rebuilt() {
    // AC1 and AC2: 1000 bytes at T = 100 is K = 10.
    let dir = temp_dir("fecstore-k");
    let data = item(1000, 3);
    let enc = Encoder::new(&data, T, CAP).unwrap();
    assert_eq!(enc.k(), 10);
    let frames = enc.original_frames();
    let mut sink = Sink::default();
    let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);

    for (i, f) in frames[..9].iter().enumerate() {
        assert_eq!(
            take(&mut store, f, NOW, &mut sink),
            Ingest::NotYet {
                have: i + 1,
                need: 10
            }
        );
    }
    let file = key_file(&dir);
    assert_eq!(
        file.file_name().unwrap().to_str().unwrap(),
        format!(
            "{}-1000-100.shards",
            fingerprint(&data)[..8]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        )
    );
    // The stored frames are the frames as heard, in arrival order.
    assert_eq!(log_frames(&file), frames[..9]);
    assert_eq!(log_born(&file), NOW);

    let out = take(&mut store, &frames[9], NOW, &mut sink);
    let want = Rebuilt {
        fp: fingerprint(&data),
        data: data.clone(),
    };
    assert_eq!(out, Ingest::Complete(want.clone()));
    assert_eq!(sink.0, [want]);
    assert!(listing(&dir).is_empty(), "shards removed after delivery");
    assert_eq!(store.partials(), 0);
    // Rule 9: later shards of the item are done, and nothing is stored.
    assert_eq!(
        take(&mut store, &frames[0], NOW, &mut sink),
        Ingest::AlreadyDone
    );
    assert!(listing(&dir).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn duplicates_and_bad_frames_are_never_stored() {
    // AC1: a duplicate is ignored, and a frame that fails the check, the
    // cap or the repair window is not written.
    let dir = temp_dir("fecstore-bad");
    let data = item(1000, 4);
    let enc = Encoder::new(&data, T, CAP).unwrap();
    let frames = enc.original_frames();
    let mut sink = Sink::default();
    let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
    take(&mut store, &frames[0], NOW, &mut sink);
    let file = key_file(&dir);

    assert_eq!(
        take(&mut store, &frames[0], NOW, &mut sink),
        Ingest::Duplicate
    );
    let mut bad = frames[1].clone();
    bad[20] ^= 1;
    assert_eq!(
        take(&mut store, &bad, NOW, &mut sink),
        Ingest::Dropped(FrameError::BadCheck)
    );
    assert_eq!(log_frames(&file), [frames[0].clone()]);

    // A whole other item over a small cap leaves no file behind.
    let small = ShardStoreConfig {
        cap: 500,
        ..ShardStoreConfig::default()
    };
    let dir2 = temp_dir("fecstore-cap");
    let mut store2 = open(&dir2, small, NOW, &mut sink);
    assert!(matches!(
        take(&mut store2, &frames[0], NOW, &mut sink),
        Ingest::Dropped(FrameError::OverCap { .. })
    ));
    assert!(listing(&dir2).is_empty());
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&dir2);
}

#[test]
fn shards_from_before_a_restart_count_toward_k() {
    // AC4 in process: drop the store and open the folder again.
    let dir = temp_dir("fecstore-restart");
    let data = item(1000, 5);
    let enc = Encoder::new(&data, T, CAP).unwrap();
    let originals = enc.original_frames();
    let mut sink = Sink::default();
    {
        let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
        for f in &originals[..6] {
            take(&mut store, f, NOW, &mut sink);
        }
    }
    let mut store = open(&dir, ShardStoreConfig::default(), NOW + 60, &mut sink);
    assert_eq!(store.partials(), 1);
    // A shard held before the restart is still a duplicate.
    assert_eq!(
        take(&mut store, &originals[2], NOW + 60, &mut sink),
        Ingest::Duplicate
    );
    // Four repair shards from a later pass finish it.
    let repairs = enc.repair_frames(0, 4).unwrap();
    for (i, f) in repairs.iter().enumerate() {
        let out = take(&mut store, f, NOW + 60, &mut sink);
        if i < 3 {
            assert_eq!(
                out,
                Ingest::NotYet {
                    have: 7 + i,
                    need: 10
                }
            );
        } else {
            assert!(matches!(out, Ingest::Complete(_)), "{out:?}");
        }
    }
    assert_eq!(sink.0.len(), 1);
    assert_eq!(sink.0[0].data, data);
    assert!(listing(&dir).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_forged_shard_before_a_restart_still_costs_only_one_set() {
    // Replay is in arrival order, so rule 8's spent set stays spent.
    let dir = temp_dir("fecstore-forged");
    let data = item(1000, 6);
    let enc = Encoder::new(&data, T, CAP).unwrap();
    let mut originals = enc.original_frames();
    let mut forged = originals[4].clone();
    forged[30] ^= 0x40;
    originals[4] = reseal(forged);
    let mut sink = Sink::default();
    {
        let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
        let mut last = Ingest::Duplicate;
        for f in &originals {
            last = take(&mut store, f, NOW, &mut sink);
        }
        assert_eq!(last, Ingest::Mismatch { have: 10 });
        // Then half of the next set, from a later pass.
        for f in &enc.repair_frames(0, 5).unwrap() {
            take(&mut store, f, NOW, &mut sink);
        }
    }
    // In any other order, the five repairs and five good originals would
    // rebuild the item at open; in arrival order they are half a set.
    let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
    assert!(sink.0.is_empty());
    // An original from the spent set is not taken again.
    assert_eq!(
        take(&mut store, &enc.original_frame(4), NOW, &mut sink),
        Ingest::Duplicate
    );
    let repairs = enc.repair_frames(5, 10).unwrap();
    assert_eq!(
        take(&mut store, &repairs[0], NOW, &mut sink),
        Ingest::NotYet { have: 6, need: 10 }
    );
    let mut last = Ingest::Duplicate;
    for f in &repairs[1..] {
        last = take(&mut store, f, NOW, &mut sink);
    }
    assert!(matches!(last, Ingest::Complete(_)), "{last:?}");
    assert_eq!(sink.0[0].data, data);
    assert!(listing(&dir).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

/// Station #882: a key given up on its first failed set (repair window
/// 0, so no second set can form) has its file removed at once, and the
/// next pass is stored and rebuilt from the start.
#[test]
fn a_key_given_up_early_has_its_file_removed() {
    let dir = temp_dir("fecstore-gaveup");
    let data = item(64, 7);
    let enc = Encoder::new(&data, 2, 64).unwrap();
    assert_eq!((enc.k(), repair_window(enc.k(), 2, 64)), (32, 0));
    let mut originals = enc.original_frames();
    originals[3][14] ^= 1;
    originals[3] = reseal(originals[3].clone());
    let cfg = ShardStoreConfig {
        cap: 64,
        ..ShardStoreConfig::default()
    };
    let mut sink = Sink::default();
    let mut store = open(&dir, cfg, NOW, &mut sink);
    let mut last = Ingest::Duplicate;
    for f in &originals {
        last = take(&mut store, f, NOW, &mut sink);
    }
    assert_eq!(last, Ingest::GaveUp);
    assert!(listing(&dir).is_empty());
    for f in &enc.original_frames() {
        last = take(&mut store, f, NOW, &mut sink);
    }
    assert!(matches!(last, Ingest::Complete(_)), "{last:?}");
    assert_eq!(sink.0[0].data, data);
    assert!(listing(&dir).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn partial_items_expire_after_the_ttl() {
    // AC3, with a one-hour ttl to keep the numbers small.
    let dir = temp_dir("fecstore-ttl");
    let cfg = ShardStoreConfig {
        ttl: Duration::from_secs(3600),
        ..ShardStoreConfig::default()
    };
    let a = Encoder::new(&item(1000, 7), T, CAP)
        .unwrap()
        .original_frames();
    let b = Encoder::new(&item(900, 8), T, CAP)
        .unwrap()
        .original_frames();
    let mut sink = Sink::default();
    let mut store = open(&dir, cfg, NOW, &mut sink);
    take(&mut store, &a[0], NOW, &mut sink);
    take(&mut store, &b[0], NOW + 1800, &mut sink);
    assert_eq!(store.partials(), 2);
    // More shards do not renew the age: it counts from the first shard.
    take(&mut store, &a[1], NOW + 3000, &mut sink);
    assert_eq!(store.expire(NOW + 3599).unwrap(), 0);
    // At the ttl, a goes on the next frame heard; b is younger.
    assert!(matches!(
        take(&mut store, &b[1], NOW + 3600, &mut sink),
        Ingest::NotYet { have: 2, .. }
    ));
    assert_eq!(store.partials(), 1);
    assert_eq!(listing(&dir).len(), 1);
    // A shard of a after expiry starts a new set.
    assert_eq!(
        take(&mut store, &a[0], NOW + 3600, &mut sink),
        Ingest::NotYet { have: 1, need: 10 }
    );
    drop(store);
    // And open expires too: an hour and a half later both are gone.
    let store = open(&dir, cfg, NOW + 1800 + 3600 + 3600, &mut sink);
    assert_eq!(store.partials(), 0);
    assert!(listing(&dir).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_default_ttl_is_a_week() {
    assert_eq!(DEFAULT_PARTIAL_TTL, Duration::from_secs(7 * 24 * 3600));
    assert_eq!(ShardStoreConfig::default().ttl, DEFAULT_PARTIAL_TTL);
    assert_eq!(ShardStoreConfig::default().cap, BROADCAST_ITEM_MAX_BAND0);
    assert_eq!(
        ShardStoreConfig::default().max_partials,
        DEFAULT_MAX_PARTIALS
    );
}

#[test]
fn the_oldest_partial_is_evicted_past_the_limit_and_after_a_restart() {
    let dir = temp_dir("fecstore-evict");
    let cfg = ShardStoreConfig {
        max_partials: 2,
        ..ShardStoreConfig::default()
    };
    let items: Vec<Vec<Vec<u8>>> = (0..3)
        .map(|s| {
            Encoder::new(&item(1000, 10 + s), T, CAP)
                .unwrap()
                .original_frames()
        })
        .collect();
    let mut sink = Sink::default();
    let mut store = open(&dir, cfg, NOW, &mut sink);
    take(&mut store, &items[0][0], NOW, &mut sink);
    take(&mut store, &items[1][0], NOW + 1, &mut sink);
    take(&mut store, &items[2][0], NOW + 2, &mut sink);
    assert_eq!(store.partials(), 2);
    assert_eq!(listing(&dir).len(), 2);
    // Item 0 was evicted: its shard is taken as a new key, evicting item 1.
    assert_eq!(
        take(&mut store, &items[0][1], NOW + 3, &mut sink),
        Ingest::NotYet { have: 1, need: 10 }
    );
    drop(store);
    // A smaller limit at open evicts the oldest that survived.
    let store = open(
        &dir,
        ShardStoreConfig {
            max_partials: 1,
            ..cfg
        },
        NOW + 4,
        &mut sink,
    );
    assert_eq!(store.partials(), 1);
    assert_eq!(log_born(&key_file(&dir)), NOW + 3);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_item_whose_delivery_failed_is_held_and_delivered_later() {
    // Review N1 on #471: held until delivered, never expired.
    let dir = temp_dir("fecstore-deliver");
    let cfg = ShardStoreConfig {
        ttl: Duration::from_secs(3600),
        ..ShardStoreConfig::default()
    };
    let data = item(1000, 9);
    let frames = Encoder::new(&data, T, CAP).unwrap().original_frames();
    let mut sink = Sink::default();
    let mut store = open(&dir, cfg, NOW, &mut sink);
    for f in &frames[..9] {
        take(&mut store, f, NOW, &mut sink);
    }
    assert!(store.ingest(&frames[9], NOW, &mut refuse).is_err());
    assert_eq!((store.partials(), store.held()), (0, 1));
    // The shards stay, the last one included.
    assert_eq!(log_frames(&key_file(&dir)), frames);
    // The receiver has it as done; past the ttl it is still held.
    assert_eq!(
        take(&mut store, &frames[0], NOW + 7200, &mut sink),
        Ingest::AlreadyDone
    );
    assert_eq!(store.held(), 1);
    assert!(store.deliver_pending(&mut refuse).is_err());
    assert_eq!(store.held(), 1);
    assert_eq!(store.deliver_pending(&mut sink.deliver()).unwrap(), 1);
    assert_eq!(sink.0.len(), 1);
    assert_eq!(sink.0[0].data, data);
    assert_eq!(store.held(), 0);
    assert!(listing(&dir).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn eviction_takes_partial_items_before_a_held_one() {
    let dir = temp_dir("fecstore-evict-held");
    let cfg = ShardStoreConfig {
        max_partials: 2,
        ..ShardStoreConfig::default()
    };
    let data = item(1000, 17);
    let frames = Encoder::new(&data, T, CAP).unwrap().original_frames();
    let mut sink = Sink::default();
    let mut store = open(&dir, cfg, NOW, &mut sink);
    for f in &frames[..9] {
        take(&mut store, f, NOW, &mut sink);
    }
    assert!(store.ingest(&frames[9], NOW, &mut refuse).is_err());
    // Three younger partial items: each new one evicts the one before.
    for s in 0..3u8 {
        let f = Encoder::new(&item(900, 50 + s), T, CAP)
            .unwrap()
            .original_frames();
        take(&mut store, &f[0], NOW + 1 + u64::from(s), &mut sink);
        assert_eq!((store.partials(), store.held()), (1, 1));
    }
    assert_eq!(store.deliver_pending(&mut sink.deliver()).unwrap(), 1);
    assert_eq!(sink.0[0].data, data);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_held_item_is_delivered_at_the_next_open() {
    let dir = temp_dir("fecstore-deliver-open");
    let data = item(1000, 13);
    let frames = Encoder::new(&data, T, CAP).unwrap().original_frames();
    let mut sink = Sink::default();
    {
        let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
        for f in &frames[..9] {
            take(&mut store, f, NOW, &mut sink);
        }
        assert!(store.ingest(&frames[9], NOW, &mut refuse).is_err());
    }
    let store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
    assert_eq!(sink.0.len(), 1);
    assert_eq!(sink.0[0].data, data);
    assert_eq!((store.partials(), store.held()), (0, 0));
    assert!(listing(&dir).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_delivery_at_open_holds_that_item_and_loads_the_rest() {
    // Review F2 on #471.
    let dir = temp_dir("fecstore-open-deliver");
    let done = item(1000, 14);
    let done_frames = Encoder::new(&done, T, CAP).unwrap().original_frames();
    let other = Encoder::new(&item(900, 15), T, CAP)
        .unwrap()
        .original_frames();
    let mut sink = Sink::default();
    {
        let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
        for f in &done_frames[..9] {
            take(&mut store, f, NOW, &mut sink);
        }
        take(&mut store, &other[0], NOW + 1, &mut sink);
        assert!(store.ingest(&done_frames[9], NOW, &mut refuse).is_err());
    }
    let mut store = ShardStore::open(&dir, ShardStoreConfig::default(), NOW, &mut refuse).unwrap();
    assert_eq!((store.partials(), store.held()), (1, 1));
    assert_eq!(listing(&dir).len(), 2);
    // The other key loaded: its shard is still held.
    assert_eq!(
        take(&mut store, &other[0], NOW, &mut sink),
        Ingest::Duplicate
    );
    assert_eq!(store.deliver_pending(&mut sink.deliver()).unwrap(), 1);
    assert_eq!(sink.0[0].data, done);
    assert_eq!(listing(&dir).len(), 1);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_first_shard_that_cannot_be_written_is_not_kept_in_memory() {
    // Review F1 on #471: the receiver forgets a key the store could not
    // start, so its partials stay bounded however many fail.
    let dir = temp_dir("fecstore-unwritable");
    let mut sink = Sink::default();
    let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
    for s in 0..20u8 {
        let data = item(1000, 100 + s);
        let frames = Encoder::new(&data, T, CAP).unwrap().original_frames();
        // A folder where the key's file would go makes its rename fail.
        let name = format!(
            "{}-1000-100.shards",
            fingerprint(&data)[..8]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        fs::create_dir_all(dir.join(&name).join("x")).unwrap();
        assert!(store.ingest(&frames[0], NOW, &mut sink.deliver()).is_err());
        assert_eq!(store.rx.partials(), 0);
        assert_eq!(store.partials(), 0);
        assert!(!listing(&dir).iter().any(|n| n.starts_with(".tmp-")));
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_one_shard_item_is_held_when_delivery_and_the_write_both_fail() {
    // Review N2 on #471: K = 1, nothing on disk, still not lost.
    let dir = temp_dir("fecstore-k1");
    let data = item(60, 18);
    let frames = Encoder::new(&data, T, CAP).unwrap().original_frames();
    assert_eq!(frames.len(), 1);
    let name = format!(
        "{}-60-100.shards",
        fingerprint(&data)[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    fs::create_dir_all(dir.join(&name).join("x")).unwrap();
    let mut sink = Sink::default();
    let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
    assert!(store.ingest(&frames[0], NOW, &mut refuse).is_err());
    assert_eq!((store.partials(), store.held()), (0, 1));
    assert_eq!(
        take(&mut store, &frames[0], NOW, &mut sink),
        Ingest::AlreadyDone
    );
    assert_eq!(store.deliver_pending(&mut sink.deliver()).unwrap(), 1);
    assert_eq!(sink.0[0].data, data);
    assert_eq!(store.held(), 0);
    assert!(
        dir.join(&name).is_dir(),
        "the blocker is not ours to remove"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_one_shard_item_held_in_memory_gets_its_log_back_when_heard_again() {
    // Station #793: K = 1, the first write and `deliver` both fail, so the
    // item is held with no file. Storage recovers, the receiver forgets the
    // finished key, and the shard is heard again while `deliver` still
    // fails: that write makes a whole new log, so a restart delivers it.
    let dir = temp_dir("fecstore-k1-again");
    let data = item(60, 19);
    let frames = Encoder::new(&data, T, CAP).unwrap().original_frames();
    assert_eq!(frames.len(), 1);
    let name = format!(
        "{}-60-100.shards",
        fingerprint(&data)[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    fs::create_dir_all(dir.join(&name).join("x")).unwrap();
    let mut sink = Sink::default();
    let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
    assert!(store.ingest(&frames[0], NOW, &mut refuse).is_err());
    assert_eq!((store.partials(), store.held()), (0, 1));

    // Storage recovers.
    fs::remove_dir_all(dir.join(&name)).unwrap();
    // The receiver forgets the oldest finished keys past MAX_DONE.
    for i in 0..=crate::fec::MAX_DONE {
        let other = (i as u64).to_be_bytes();
        let f = Encoder::new(&other, T, CAP).unwrap().original_frames();
        assert!(matches!(store.rx.ingest(&f[0]), Ingest::Complete(_)));
    }

    // Heard again, `deliver` still failing: the item stays held, and its
    // shard is now on disk as a whole log.
    assert!(store.ingest(&frames[0], NOW + 5, &mut refuse).is_err());
    assert_eq!((store.partials(), store.held()), (0, 1));
    assert_eq!(listing(&dir), vec![name.clone()]);
    assert_eq!(log_frames(&dir.join(&name)), vec![frames[0].clone()]);
    assert_eq!(log_born(&dir.join(&name)), NOW, "a held key keeps its age");

    // A restart delivers it.
    drop(store);
    let store = open(&dir, ShardStoreConfig::default(), NOW + 10, &mut sink);
    assert_eq!(sink.0.len(), 1);
    assert_eq!(sink.0[0].data, data);
    assert_eq!((store.partials(), store.held()), (0, 0));
    assert!(listing(&dir).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_receiver_limit_is_a_backstop_one_past_the_store_limit() {
    let cfg = ShardStoreConfig {
        max_partials: 3,
        ..ShardStoreConfig::default()
    };
    assert_eq!(receiver_limit(&cfg), 4);
    let dir = temp_dir("fecstore-rxlimit");
    let mut sink = Sink::default();
    let mut store = open(&dir, cfg, NOW, &mut sink);
    for s in 0..10u8 {
        let f = Encoder::new(&item(1000, 40 + s), T, CAP)
            .unwrap()
            .original_frames();
        take(&mut store, &f[0], NOW + u64::from(s), &mut sink);
        assert!(store.rx.partials() <= 3);
        assert_eq!(store.rx.partials(), store.partials());
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_key_file_stays_under_twelve_times_the_cap() {
    // Review F3 on #471: (K + window) records of T + 22 bytes and a
    // 24-byte header, for every T and sizes where K + window peaks.
    let mut worst = (0, 0);
    for t in (2..=CAP).step_by(2) {
        let mut sizes = vec![CAP];
        for i in 0..16 {
            for s in [t << i, (t << i) + 1] {
                if s <= CAP {
                    sizes.push(s);
                }
            }
        }
        for size in sizes {
            let k = original_count(size, t);
            let bytes = (k + repair_window(k, t, CAP)) * (t + 22) + 24;
            worst = worst.max((bytes, t));
        }
    }
    assert!(worst.0 <= 12 * CAP + 24, "{worst:?}");
    assert_eq!(worst.1, 2);
    // At T = 36 the 16 KiB item is about 7 times the cap.
    let k = original_count(CAP, 36);
    let at36 = (k + repair_window(k, 36, CAP)) * 58 + 24;
    assert!(at36 < 8 * CAP && at36 > 7 * CAP, "{at36}");
}

#[test]
fn open_cuts_torn_and_damaged_records_and_skips_unfinished_files() {
    let dir = temp_dir("fecstore-damaged");
    let data = item(1000, 11);
    let frames = Encoder::new(&data, T, CAP).unwrap().original_frames();
    let other = Encoder::new(&item(800, 16), T, CAP)
        .unwrap()
        .original_frames();
    let mut sink = Sink::default();
    {
        let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
        for f in &frames[..3] {
            take(&mut store, f, NOW, &mut sink);
        }
        take(&mut store, &other[0], NOW, &mut sink);
        take(&mut store, &other[1], NOW, &mut sink);
    }
    let mut names = listing(&dir);
    names.sort_by_key(|n| fs::metadata(dir.join(n)).unwrap().len());
    let (other_file, file) = (dir.join(&names[0]), dir.join(&names[1]));
    // A torn tail: half a record, as a crash mid-append leaves.
    let mut f = OpenOptions::new().append(true).open(&file).unwrap();
    f.write_all(&(frames[3].len() as u32).to_be_bytes())
        .unwrap();
    f.write_all(&frames[3][..40]).unwrap();
    drop(f);
    // A damaged record in the other file: it and what follows are cut.
    let mut bytes = fs::read(&other_file).unwrap();
    let second = 24 + 4 + other[0].len();
    bytes[second + 4 + 20] ^= 1;
    fs::write(&other_file, bytes).unwrap();
    // A temp file, a file with no header, and things that are not ours.
    fs::write(dir.join(".tmp-0011223344556677-500-100.shards"), b"half").unwrap();
    let headless = dir.join("0011223344556677-500-100.shards");
    fs::write(&headless, b"OCPF").unwrap();
    fs::create_dir(dir.join("lost+found")).unwrap();
    fs::write(dir.join("notes.txt"), b"mine").unwrap();

    let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
    assert_eq!(store.partials(), 2);
    assert_eq!(log_frames(&file), frames[..3]);
    assert_eq!(log_frames(&other_file), [other[0].clone()]);
    assert!(!dir.join(".tmp-0011223344556677-500-100.shards").exists());
    assert!(!headless.exists());
    assert!(dir.join("lost+found").exists(), "not ours: left alone");
    assert!(dir.join("notes.txt").exists(), "not ours: left alone");
    // Appends after the cut land on a whole record.
    take(&mut store, &frames[3], NOW, &mut sink);
    assert_eq!(log_frames(&file), frames[..4]);
    // The cut shard is wanted again, so it counts when heard.
    assert_eq!(
        take(&mut store, &other[1], NOW, &mut sink),
        Ingest::NotYet { have: 2, need: 8 }
    );
    let mut last = Ingest::Duplicate;
    for f in &frames {
        last = take(&mut store, f, NOW, &mut sink);
    }
    assert!(matches!(last, Ingest::Complete(_)), "{last:?}");
    let _ = fs::remove_dir_all(&dir);
}

// --- AC4: a real kill -------------------------------------------------------------

#[cfg(unix)]
const KILL_DIR: &str = "OCP_FEC_STORE_KILL_DIR";
#[cfg(unix)]
const KILL_MARK: &str = "OCP-FEC-STORE-SIX-SHARDS-DURABLE";

/// Child of [`kill_and_restart_keeps_the_shards`]: store six shards, then
/// die the way a kill does, with no unwinding and no destructors.
#[cfg(unix)]
#[test]
#[ignore = "run by kill_and_restart_keeps_the_shards in a child process"]
fn kill_child() {
    let Ok(dir) = std::env::var(KILL_DIR) else {
        return;
    };
    let frames = Encoder::new(&item(1000, 12), T, CAP)
        .unwrap()
        .original_frames();
    let mut sink = Sink::default();
    let mut store = open(Path::new(&dir), ShardStoreConfig::default(), NOW, &mut sink);
    for f in &frames[..6] {
        take(&mut store, f, NOW, &mut sink);
    }
    println!("{KILL_MARK}");
    std::process::abort();
}

#[cfg(unix)]
#[test]
fn kill_and_restart_keeps_the_shards() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;

    let dir = temp_dir("fecstore-kill");
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "fec_store::tests::kill_child",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .args(["--test-threads", "1"])
        .env(KILL_DIR, &dir)
        .output()
        .unwrap();
    assert_eq!(out.status.signal(), Some(6), "{:?}", out.status);
    assert!(String::from_utf8_lossy(&out.stdout).contains(KILL_MARK));

    let data = item(1000, 12);
    let enc = Encoder::new(&data, T, CAP).unwrap();
    let mut sink = Sink::default();
    let mut store = open(&dir, ShardStoreConfig::default(), NOW + 3600, &mut sink);
    assert_eq!(store.partials(), 1);
    assert_eq!(log_frames(&key_file(&dir)).len(), 6);
    // Four shards a later pass sends finish the item: the six from before
    // the kill count toward K = 10.
    let mut outs = Vec::new();
    for f in enc.repair_frames(0, 4).unwrap() {
        outs.push(take(&mut store, &f, NOW + 3600, &mut sink));
    }
    assert_eq!(outs[2], Ingest::NotYet { have: 9, need: 10 });
    assert!(matches!(outs[3], Ingest::Complete(_)), "{:?}", outs[3]);
    assert_eq!(sink.0.len(), 1);
    assert_eq!(sink.0[0].fp, fingerprint(&data));
    assert_eq!(sink.0[0].data, data);
    assert!(listing(&dir).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

const SINK_MARK: &str = "OCP-FEC-STORE-IN-SINK";

/// Child of [`a_crash_inside_deliver_rebuilds_the_item_at_the_next_open`]:
/// take all K shards and die inside `deliver`, before the sink commits.
#[cfg(unix)]
#[test]
#[ignore = "run by a_crash_inside_deliver_rebuilds_the_item_at_the_next_open in a child process"]
fn crash_in_sink_child() {
    let Ok(dir) = std::env::var(KILL_DIR) else {
        return;
    };
    let frames = Encoder::new(&item(1000, 13), T, CAP)
        .unwrap()
        .original_frames();
    let mut sink = Sink::default();
    let mut store = open(Path::new(&dir), ShardStoreConfig::default(), NOW, &mut sink);
    for f in &frames[..9] {
        take(&mut store, f, NOW, &mut sink);
    }
    let _ = store.ingest(&frames[9], NOW, &mut |_: &Rebuilt| {
        println!("{SINK_MARK}");
        std::process::abort()
    });
    unreachable!("the sink aborts");
}

/// Station #144: the completing shard is on disk before `deliver` runs, so
/// a crash inside `deliver` (before the sink commits) loses nothing: the
/// next open rebuilds the item from the K stored shards and delivers it.
#[cfg(unix)]
#[test]
fn a_crash_inside_deliver_rebuilds_the_item_at_the_next_open() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;

    let dir = temp_dir("fecstore-sink-crash");
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "fec_store::tests::crash_in_sink_child",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .args(["--test-threads", "1"])
        .env(KILL_DIR, &dir)
        .output()
        .unwrap();
    assert_eq!(out.status.signal(), Some(6), "{:?}", out.status);
    assert!(String::from_utf8_lossy(&out.stdout).contains(SINK_MARK));

    let data = item(1000, 13);
    let frames = Encoder::new(&data, T, CAP).unwrap().original_frames();
    assert_eq!(
        log_frames(&key_file(&dir)),
        frames,
        "all K shards, the completing one included, are on disk"
    );
    let mut sink = Sink::default();
    let store = open(&dir, ShardStoreConfig::default(), NOW + 60, &mut sink);
    assert_eq!(sink.0.len(), 1);
    assert_eq!(sink.0[0].fp, fingerprint(&data));
    assert_eq!(sink.0[0].data, data);
    assert_eq!((store.partials(), store.held()), (0, 0));
    assert!(listing(&dir).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

/// Station #144: a completing shard that cannot be written does not stop
/// the delivery, and a delivered item leaves nothing behind.
#[test]
fn a_completing_shard_that_cannot_be_written_is_still_delivered() {
    let dir = temp_dir("fecstore-complete-unwritable");
    let data = item(60, 19);
    let frames = Encoder::new(&data, T, CAP).unwrap().original_frames();
    assert_eq!(frames.len(), 1);
    let name = format!(
        "{}-60-100.shards",
        fingerprint(&data)[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    fs::create_dir_all(dir.join(&name).join("x")).unwrap();
    let mut sink = Sink::default();
    let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
    assert!(matches!(
        take(&mut store, &frames[0], NOW, &mut sink),
        Ingest::Complete(_)
    ));
    assert_eq!(sink.0.len(), 1);
    assert_eq!(sink.0[0].data, data);
    assert_eq!((store.partials(), store.held()), (0, 0));
    assert_eq!(listing(&dir), [name]);
    let _ = fs::remove_dir_all(&dir);
}
