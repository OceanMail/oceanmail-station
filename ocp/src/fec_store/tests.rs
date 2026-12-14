// SPDX-License-Identifier: AGPL-3.0-only
//! Tests for the durable broadcast shard store (station #378).

use super::*;
use crate::fec::{crc32c, Encoder, FrameError};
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

fn frame_files(dir: &Path) -> usize {
    listing(dir)
        .iter()
        .filter(|n| n.ends_with(".frame"))
        .count()
}

/// The one key folder in `store_dir`.
fn key_folder(store_dir: &Path) -> PathBuf {
    let names = listing(store_dir);
    assert_eq!(names.len(), 1, "{names:?}");
    store_dir.join(&names[0])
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
    let folder = key_folder(&dir);
    assert_eq!(
        folder.file_name().unwrap().to_str().unwrap(),
        format!(
            "{}-1000-100",
            fingerprint(&data)[..8]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        )
    );
    assert_eq!(frame_files(&folder), 9);
    assert_eq!(
        fs::read_to_string(folder.join("born")).unwrap(),
        NOW.to_string()
    );
    // The stored frame is the frame as heard.
    let first = listing(&folder)[0].clone();
    assert_eq!(fs::read(folder.join(first)).unwrap(), frames[0]);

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
    let folder = key_folder(&dir);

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
    assert_eq!(frame_files(&folder), 1);

    // A whole other item over a small cap leaves no folder behind.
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
    let folder = key_folder(&dir);
    assert_eq!(
        fs::read_to_string(folder.join("born")).unwrap(),
        (NOW + 3).to_string()
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_item_whose_delivery_failed_is_delivered_at_the_next_open() {
    let dir = temp_dir("fecstore-deliver");
    let data = item(1000, 9);
    let frames = Encoder::new(&data, T, CAP).unwrap().original_frames();
    let mut sink = Sink::default();
    {
        let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
        for f in &frames[..9] {
            take(&mut store, f, NOW, &mut sink);
        }
        let mut refuse = |_: &Rebuilt| -> io::Result<()> { Err(io::Error::other("disk full")) };
        assert!(store.ingest(&frames[9], NOW, &mut refuse).is_err());
        // The shards stay, the last one included.
        assert_eq!(frame_files(&key_folder(&dir)), 10);
    }
    let store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
    assert_eq!(sink.0.len(), 1);
    assert_eq!(sink.0[0].data, data);
    assert_eq!(store.partials(), 0);
    assert!(listing(&dir).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn open_skips_damaged_and_unfinished_files() {
    let dir = temp_dir("fecstore-damaged");
    let data = item(1000, 11);
    let frames = Encoder::new(&data, T, CAP).unwrap().original_frames();
    let mut sink = Sink::default();
    {
        let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
        for f in &frames[..3] {
            take(&mut store, f, NOW, &mut sink);
        }
    }
    let folder = key_folder(&dir);
    // Damage one stored frame, leave a temp file, a folder with no `born`
    // and a folder that is not ours.
    let victim = folder.join(&listing(&folder)[1]);
    let mut bytes = fs::read(&victim).unwrap();
    bytes[20] ^= 1;
    fs::write(&victim, bytes).unwrap();
    fs::write(folder.join(".tmp-00000000000000ff.frame"), b"half").unwrap();
    let unborn = dir.join("0011223344556677-500-100");
    fs::create_dir(&unborn).unwrap();
    fs::create_dir(dir.join("lost+found")).unwrap();

    let mut store = open(&dir, ShardStoreConfig::default(), NOW, &mut sink);
    assert_eq!(store.partials(), 1);
    assert!(!victim.exists(), "a frame that fails its check is deleted");
    assert!(!folder.join(".tmp-00000000000000ff.frame").exists());
    assert!(!unborn.exists());
    assert!(dir.join("lost+found").exists(), "not ours: left alone");
    assert_eq!(frame_files(&folder), 2);
    // The damaged shard is wanted again, so it counts when heard.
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
    assert_eq!(frame_files(&key_folder(&dir)), 6);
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
