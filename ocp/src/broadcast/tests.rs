// SPDX-License-Identifier: AGPL-3.0-only
//! Tests for broadcast receive (station #839). The "Mercury" here is a
//! fake: a socket that writes KISS frames as Mercury's broadcast port
//! hands them over. No RF claim.

use super::*;
use crate::fec::{Encoder, FrameError, ShardFrame};
use crate::wire::fingerprint;
use tokio::{io::AsyncWriteExt, net::TcpListener};

/// Shard size of a 122-byte frame: the most a DATAC3 broadcast message
/// (123 bytes) carries with an even T (`ONE2MANY.md`).
const T: usize = 104;

fn item(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// xorshift64*, fixed seed: every run tests the same orders.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % n as u64) as usize
    }
    fn shuffle<V>(&mut self, v: &mut [V]) {
        for i in (1..v.len()).rev() {
            v.swap(i, self.below(i + 1));
        }
    }
}

/// K originals and `r` repairs of `item`, as frames.
fn frames(item: &[u8], r: usize) -> Vec<Vec<u8>> {
    let enc = Encoder::new(item, T, fec::BROADCAST_ITEM_MAX_BAND0).unwrap();
    let mut all = enc.original_frames();
    all.extend(enc.repair_frames(0, r).unwrap());
    all
}

fn data(frame: &[u8]) -> KissFrame {
    KissFrame {
        cmd: 0x02,
        payload: frame.to_vec(),
    }
}

fn kiss_all(frames: &[KissFrame]) -> Vec<u8> {
    frames
        .iter()
        .flat_map(|f| kiss_encode(f.cmd, &f.payload))
        .collect()
}

fn decode(stream: &[u8], max: usize) -> (Vec<KissFrame>, u64) {
    let mut dec = KissDecoder::new(max);
    let mut out = Vec::new();
    dec.push(stream, &mut out);
    (out, dec.dropped)
}

#[test]
fn kiss_frames_come_back_whole_however_the_stream_is_cut() {
    // Payloads with every byte that needs escaping, at the ends too.
    let sent = vec![
        KissFrame {
            cmd: 0x02,
            payload: vec![FEND, 1, FESC, 2, TFEND, TFESC, FEND],
        },
        KissFrame {
            cmd: 0x00,
            payload: (0..=255).collect(),
        },
        KissFrame {
            cmd: FESC,
            payload: vec![],
        },
    ];
    let mut stream = b"noise before the first FEND".to_vec();
    stream.extend(kiss_all(&sent));
    // Extra FENDs between frames are not frames.
    stream.extend([FEND, FEND]);
    assert_eq!(decode(&stream, MAX_KISS_FRAME), (sent.clone(), 0));
    // Byte by byte, and in uneven pieces.
    for cut in [1, 2, 3, 7, 64] {
        let mut dec = KissDecoder::default();
        let mut out = Vec::new();
        for piece in stream.chunks(cut) {
            dec.push(piece, &mut out);
        }
        assert_eq!(out, sent, "pieces of {cut}");
    }
}

#[test]
fn a_kiss_frame_too_long_or_badly_escaped_is_dropped_whole() {
    let good = KissFrame {
        cmd: 0x02,
        payload: vec![7; 10],
    };
    let mut stream = kiss_encode(0x02, &[9; 100]);
    stream.extend([FEND, 0x02, 1, FESC, 0x41, 2, FEND]);
    // A frame cut off by an escape at its end.
    stream.extend([FEND, 0x02, 1, FESC, FEND]);
    stream.extend(kiss_encode(good.cmd, &good.payload));
    assert_eq!(decode(&stream, 20), (vec![good], 3));
    // At the bound exactly, it is kept.
    let (out, dropped) = decode(&kiss_encode(0x02, &[1; 19]), 20);
    assert_eq!((out.len(), dropped), (1, 0));
}

/// AC 1: shards in any order give the item, by its fingerprint.
#[test]
fn shards_in_any_order_give_the_item() {
    let mut rng = Rng(839);
    for (len, seed) in [
        (1, 1),
        (T, 2),
        (2048, 3),
        (fec::BROADCAST_ITEM_MAX_BAND0, 4),
    ] {
        let it = item(len, seed);
        let mut all = frames(&it, 4);
        rng.shuffle(&mut all);
        let mut rx = BroadcastRx::new(Limits::default());
        let now = Instant::now();
        let mut got = None;
        for f in &all {
            match rx.frame(&data(f), now).unwrap() {
                Ingest::Complete(r) => {
                    assert!(got.is_none(), "one item");
                    got = Some(r);
                }
                Ingest::NotYet { .. } | Ingest::AlreadyDone => {}
                other => panic!("{other:?}"),
            }
        }
        let got = got.expect("rebuilt");
        assert_eq!((got.fp, got.data), (fingerprint(&it), it));
        assert_eq!((rx.counts.items, rx.partials()), (1, 0));
        assert!(rx.born.is_empty());
    }
}

/// AC 1: up to the repair count lost, wherever the losses fall.
#[test]
fn losses_up_to_the_repair_count_still_give_the_item() {
    let mut rng = Rng(8391);
    let it = item(2048, 5);
    let r = 10;
    for round in 0..20 {
        let mut all = frames(&it, r);
        rng.shuffle(&mut all);
        all.truncate(all.len() - r);
        let mut rx = BroadcastRx::new(Limits::default());
        let last = all
            .iter()
            .map(|f| rx.frame(&data(f), Instant::now()).unwrap())
            .last()
            .unwrap();
        assert!(
            matches!(last, Ingest::Complete(ref x) if x.data == it),
            "round {round}"
        );
    }
    // One loss more than that: no item, and nothing wrong said.
    let mut all = frames(&it, r);
    all.truncate(all.len() - r - 1);
    let mut rx = BroadcastRx::new(Limits::default());
    for f in &all {
        let got = rx.frame(&data(f), Instant::now()).unwrap();
        assert!(matches!(got, Ingest::NotYet { .. }), "{got:?}");
    }
    assert_eq!((rx.counts.items, rx.partials()), (0, 1));
}

/// AC 1: a forged shard, with a good CRC, is caught by the fingerprint:
/// its set of K is thrown away, and the item comes from the others.
#[test]
fn a_forged_shard_is_caught_by_the_fingerprint() {
    let it = item(2048, 6);
    let all = frames(&it, 30);
    let mut forged = fec::parse_frame(&all[0]).unwrap();
    forged.shard[0] ^= 0xFF;
    let forged: ShardFrame = forged;
    let mut rx = BroadcastRx::new(Limits::default());
    let now = Instant::now();
    let mut seen = vec![rx.frame(&data(&forged.encode()), now).unwrap()];
    for f in &all[1..] {
        let got = rx.frame(&data(f), now).unwrap();
        let done = matches!(got, Ingest::Complete(_));
        seen.push(got);
        if done {
            break;
        }
    }
    assert!(seen.iter().any(|s| matches!(s, Ingest::Mismatch { .. })));
    assert!(matches!(seen.last(), Some(Ingest::Complete(r)) if r.data == it));
    // A forged item (a whole set of K) never matches the tag of another:
    // without the right bytes, nothing is handed on.
    let other = item(2048, 7);
    let mut rx = BroadcastRx::new(Limits::default());
    for f in frames(&other, 0) {
        let mut s = fec::parse_frame(&f).unwrap();
        s.tag = fingerprint(&it)[..8].try_into().unwrap();
        let got = rx.frame(&data(&s.encode()), now).unwrap();
        assert!(!matches!(got, Ingest::Complete(_)));
    }
    assert_eq!(rx.counts.items, 0);
}

/// AC 1: the count limit drops the oldest partial item.
#[test]
fn the_count_limit_drops_the_oldest_partial_item() {
    let limits = Limits {
        max_partials: 2,
        ..Limits::default()
    };
    let mut rx = BroadcastRx::new(limits);
    let now = Instant::now();
    let items: Vec<_> = (0..3).map(|s| item(1024, 10 + s)).collect();
    let all: Vec<_> = items.iter().map(|it| frames(it, 0)).collect();
    // The first shard of each: three partial items, room for two.
    for f in &all {
        rx.frame(&data(&f[0]), now).unwrap();
    }
    assert_eq!(rx.partials(), 2);
    assert!(rx.born.len() <= 2, "age records follow the receiver");
    // The two kept items are whole with their rest.
    for f in all[1..].iter().flat_map(|f| &f[1..]) {
        rx.frame(&data(f), now).unwrap();
    }
    assert_eq!(rx.counts.items, 2);
    // The oldest lost its shard 0: its rest alone is one short.
    for f in &all[0][1..] {
        rx.frame(&data(f), now).unwrap();
    }
    assert_eq!((rx.counts.items, rx.partials()), (2, 1));
}

/// AC 1: the age limit drops a partial item, so a much later pass starts
/// over, and a fresh one is kept.
#[test]
fn the_age_limit_drops_an_old_partial_item() {
    let limits = Limits {
        max_age: Duration::from_secs(600),
        ..Limits::default()
    };
    let mut rx = BroadcastRx::new(limits);
    let t0 = Instant::now();
    let (old, fresh) = (frames(&item(1024, 20), 0), frames(&item(1024, 21), 0));
    rx.frame(&data(&old[0]), t0).unwrap();
    rx.frame(&data(&fresh[0]), t0 + Duration::from_secs(300))
        .unwrap();
    assert_eq!(rx.expire(t0 + Duration::from_secs(599)), 0);
    assert_eq!(rx.expire(t0 + Duration::from_secs(600)), 1);
    assert_eq!((rx.partials(), rx.counts.expired), (1, 1));
    // The old item's rest alone is one short: its shard 0 went with it.
    let later = t0 + Duration::from_secs(601);
    for f in &old[1..] {
        rx.frame(&data(f), later).unwrap();
    }
    for f in &fresh[1..] {
        rx.frame(&data(f), later).unwrap();
    }
    assert_eq!(rx.counts.items, 1);
    // A shard itself expires what is old before it is taken.
    let much_later = later + Duration::from_secs(600);
    rx.frame(&data(&frames(&item(1024, 22), 0)[0]), much_later)
        .unwrap();
    assert_eq!((rx.partials(), rx.counts.expired), (1, 2));
}

/// #847 review (Tyrol): an item the count limit pushed out starts its age
/// again on its next pass, even when the key that pushed it out was whole
/// at once (K = 1).
#[test]
fn an_evicted_item_starts_its_age_again() {
    let limits = Limits {
        max_partials: 2,
        max_age: Duration::from_secs(600),
        ..Limits::default()
    };
    let mut rx = BroadcastRx::new(limits);
    let t0 = Instant::now();
    let (a, b) = (frames(&item(1024, 30), 0), frames(&item(1024, 31), 0));
    let c = frames(&item(50, 32), 0);
    assert_eq!(c.len(), 1, "K = 1");
    rx.frame(&data(&a[0]), t0).unwrap();
    rx.frame(&data(&b[0]), t0 + Duration::from_secs(10))
        .unwrap();
    // A is pushed out; C is whole at once.
    let got = rx.frame(&data(&c[0]), t0 + Duration::from_secs(20));
    assert!(matches!(got, Some(Ingest::Complete(_))));
    assert_eq!((rx.partials(), rx.born.len()), (1, 1));
    // A again, 500 s later: its age counts from now.
    rx.frame(&data(&a[1]), t0 + Duration::from_secs(500))
        .unwrap();
    assert_eq!(rx.expire(t0 + Duration::from_secs(600)), 0);
    assert_eq!(rx.expire(t0 + Duration::from_secs(610)), 1, "only B");
    assert_eq!(rx.partials(), 1);
    assert_eq!(rx.expire(t0 + Duration::from_secs(1100)), 1, "A, 600 s on");
}

#[test]
fn station_messages_and_other_frames_are_not_ocp() {
    let mut rx = BroadcastRx::new(Limits::default());
    let shard = frames(&item(10, 1), 0).remove(0);
    let now = Instant::now();
    for (cmd, payload) in [
        (CMD_MODEM_FRAME, shard.clone()),
        (0x04, shard.clone()),
        (0x02, b"EMERG MOB 55.34N 131.64W".to_vec()),
        (0x02, vec![]),
    ] {
        assert!(rx.frame(&KissFrame { cmd, payload }, now).is_none());
    }
    assert_eq!(rx.counts.not_ocp, 4);
    // Standard KISS and VARA framing carry OCP frames as well as CMD_DATA.
    for cmd in [0x00, 0x01] {
        let got = rx.frame(
            &KissFrame {
                cmd,
                payload: shard.clone(),
            },
            now,
        );
        assert!(matches!(
            got,
            Some(Ingest::Complete(_) | Ingest::AlreadyDone)
        ));
    }
    // A damaged OCP frame is a dropped shard, counted.
    let mut bad = shard;
    bad[20] ^= 1;
    let got = rx.frame(&data(&bad), now);
    assert_eq!(got, Some(Ingest::Dropped(FrameError::BadCheck)));
    assert_eq!(rx.counts.dropped, 1);
}

/// A fake Mercury broadcast port: each connection gets `stream`, written
/// in uneven pieces, then the port closes.
async fn fake_mercury(stream: Vec<u8>) -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        for piece in stream.chunks(37) {
            s.write_all(piece).await.unwrap();
            s.flush().await.unwrap();
        }
    });
    port
}

/// AC 1, end to end over a socket: two items' shards mixed with station
/// messages and noise, in any order, one shard of each lost.
#[tokio::test]
async fn a_listener_gives_each_item_from_the_broadcast_port() {
    let (a, b) = (item(2048, 30), item(500, 31));
    let mut heard: Vec<KissFrame> = frames(&a, 3)[1..]
        .iter()
        .chain(&frames(&b, 2)[1..])
        .map(|f| data(f))
        .collect();
    heard.push(KissFrame {
        cmd: CMD_MODEM_FRAME,
        payload: b"\xe0STATION STA".to_vec(),
    });
    heard.push(KissFrame {
        cmd: 0x02,
        payload: b"EMERG MOB".to_vec(),
    });
    Rng(8392).shuffle(&mut heard);
    let mut stream = kiss_all(&heard);
    // A repeat of one shard after the item is whole changes nothing.
    stream.extend(kiss_encode(0x02, &frames(&a, 0)[3]));
    let port = fake_mercury(stream).await;

    let mut listener = Listener::connect(port, Limits::default()).await.unwrap();
    let mut got = Vec::new();
    while let Some(item) = listener.next_item().await.unwrap() {
        got.push(item);
    }
    got.sort_by_key(|r| r.data.len());
    assert_eq!(got.len(), 2);
    assert_eq!((got[0].fp, &got[0].data), (fingerprint(&b), &b));
    assert_eq!((got[1].fp, &got[1].data), (fingerprint(&a), &a));
    let counts = listener.counts();
    assert_eq!((counts.items, counts.not_ocp, counts.dropped), (2, 2, 0));
    assert_eq!(listener.partials(), 0);
}

#[tokio::test]
async fn a_closed_port_ends_the_listener() {
    let port = fake_mercury(Vec::new()).await;
    let mut listener = Listener::connect(port, Limits::default()).await.unwrap();
    assert_eq!(listener.next_item().await.unwrap(), None);
}

#[test]
fn a_cq_heard_line_gives_the_call_sign() {
    assert_eq!(
        cq_heard("CQFRAME KT6ABC 2300\r"),
        Some(CqHeard {
            call: "KT6ABC".into(),
            bandwidth: "2300".into()
        })
    );
    assert_eq!(
        cq_heard("CQFRAME VE7XYZ/MM-15 500").map(|c| c.call),
        Some("VE7XYZ/MM-15".into())
    );
    for line in [
        "CQFRAME",
        "CQFRAME KT6ABC",
        "CQFRAME KT6ABC 2300 extra",
        "CQFRAME KT6ABC wide",
        "CQFRAME ABCDEFGHIJKLMNOP 2300",
        "CQFRAME K T6 2300",
        "MONITOR DATAC16 CQ FROM=KT6ABC BW=2300 SNR=3.0",
        "PENDING",
    ] {
        assert_eq!(cq_heard(line), None, "{line}");
    }
}
