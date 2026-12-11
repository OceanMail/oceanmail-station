// SPDX-License-Identifier: AGPL-3.0-only
//! Randomised robustness checks: valid sessions with random damage (flipped
//! bytes, truncation, inserted or repeated frames) fed to the responder and
//! the caller. Properties checked on every run:
//!
//! - no panic, and the session ends (inputs are finite, so EOF ends it);
//! - if an ERROR is sent it is the last frame;
//! - the responder reports CUSTODY 0 only for items held complete in the
//!   store, and every complete file in the store verifies against its name;
//! - the caller records custody only for indices in its OFFER.
//!
//! Deterministic: a fixed-seed xorshift generator, no new dependencies.
//!
//! Systematic link cuts (issue #157): a two-way 0.2 session is cut after
//! every frame boundary of either direction in turn. Each cut must leave no
//! false custody, keep every ITEM byte that reached the receiver, and let a
//! second session on the same stores finish from those partials.

use super::session::{
    call, call_exchange, respond, respond_exchange, CallerConfig, CallerReport, Inbox, LinkSignals,
    OutItem, ResponderConfig, ResponderReport, SessionEnd,
};
use super::store::{parse_hex_fp, temp_dir, ItemStore};
use super::wire::{self, CustodyStatus, Hello, Range, WantEntry};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{duplex, split, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::watch,
};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

fn hello(station: &str, band: u8) -> Vec<u8> {
    Hello {
        versions: wire::SUPPORTED_VERSIONS.to_vec(),
        caps: vec![],
        station: station.into(),
        band,
        sealing: false,
    }
    .encode()
}

/// Split a byte string into frames (type, len, body) where it parses;
/// whatever is left is one trailing raw piece.
fn split_frames(mut b: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let mut r = wire::Reader::new(&b[1..]);
        let Ok(len) = r.varint() else { break };
        let hdr = b.len() - 1 - r.rest().len() + 1;
        let total = hdr + len as usize;
        if total > b.len() {
            break;
        }
        out.push(b[..total].to_vec());
        b = &b[total..];
    }
    if !b.is_empty() {
        out.push(b.to_vec());
    }
    out
}

fn damage(rng: &mut Rng, clean: &[u8]) -> Vec<u8> {
    let mut frames = split_frames(clean);
    match rng.below(6) {
        0 => {
            // flip a few bytes anywhere
            let mut v = clean.to_vec();
            for _ in 0..1 + rng.below(4) {
                let i = rng.below(v.len());
                v[i] ^= 1 << rng.below(8);
            }
            return v;
        }
        1 => {
            // truncate
            let mut v = clean.to_vec();
            v.truncate(rng.below(v.len()));
            return v;
        }
        2 => {
            // insert a random frame
            let t = [1u8, 2, 3, 4, 5, 6, 7, 0x0F, 0x09][rng.below(9)];
            let n = rng.below(40);
            let body = rng.bytes(n);
            let at = rng.below(frames.len() + 1);
            frames.insert(at, wire::frame(t, &body));
        }
        3 => {
            // repeat a frame
            let i = rng.below(frames.len());
            let f = frames[i].clone();
            frames.insert(i + 1, f);
        }
        4 => {
            // drop a frame
            let i = rng.below(frames.len());
            frames.remove(i);
        }
        _ => {
            // swap two frames
            let i = rng.below(frames.len());
            let j = rng.below(frames.len());
            frames.swap(i, j);
        }
    }
    frames.concat()
}

async fn frames(mut b: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut v = Vec::new();
    while let Ok(Some(f)) = wire::read_frame(&mut b).await {
        v.push(f);
    }
    v
}

fn items(rng: &mut Rng) -> Vec<OutItem> {
    (0..1 + rng.below(3))
        .map(|_| {
            let n = [0usize, 1, 10, 300, 9000][rng.below(5)];
            OutItem {
                data: rng.bytes(n),
                band: 1,
                sealed: false,
            }
        })
        .collect()
}

const RUNS: u64 = 1000;

#[tokio::test]
async fn responder_survives_damaged_sessions() {
    let mut rng = Rng(0x0CEA_11A1_5EED_0001);
    let cfg = ResponderConfig::new("N1", 1, false);
    for run in 0..RUNS {
        let its = items(&mut rng);
        let mut clean = hello("N0", 1);
        clean.extend(wire::encode_offer(
            &its.iter().map(OutItem::entry).collect::<Vec<_>>(),
        ));
        for (i, it) in its.iter().enumerate() {
            for (k, c) in it.data.chunks(wire::ITEM_CHUNK).enumerate() {
                clean.extend(wire::encode_item(
                    i as u64,
                    (k * wire::ITEM_CHUNK) as u64,
                    c,
                ));
            }
        }
        clean.extend(wire::encode_empty(wire::END));
        clean.extend(wire::encode_empty(wire::BYE));
        let input = damage(&mut rng, &clean);

        let dir = temp_dir("robust-r");
        let store = ItemStore::open(&dir).unwrap();
        let mut out = Vec::new();
        let rep = tokio::time::timeout(
            Duration::from_secs(10),
            respond(
                &cfg,
                &store,
                LinkSignals::default(),
                input.as_slice(),
                &mut out,
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("run {run}: responder did not end"));
        let sent = frames(&out).await;
        if let Some(pos) = sent.iter().position(|f| f.0 == wire::ERROR) {
            assert_eq!(pos, sent.len() - 1, "run {run}: frames after ERROR");
        }
        for ev in &rep.custody_given {
            if ev.status == CustodyStatus::Stored && ev.size > 0 {
                let fp = parse_hex_fp(&ev.fp).unwrap();
                assert!(
                    store.is_complete(&fp),
                    "run {run}: custody 0 without a stored item"
                );
            }
        }
        let (_, bad) = store.complete_items().unwrap();
        assert!(
            bad.is_empty(),
            "run {run}: unverified complete file {bad:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn caller_survives_damaged_replies() {
    let mut rng = Rng(0x0CEA_11A1_5EED_0002);
    let cfg = CallerConfig::new("N0", 1, false);
    for run in 0..RUNS {
        let its = items(&mut rng);
        let n = its.len();
        let mut clean = hello("N1", 1);
        let wants: Vec<WantEntry> = (0..n)
            .filter(|i| !its[*i].data.is_empty())
            .map(|i| WantEntry {
                index: i as u64,
                ranges: vec![Range {
                    start: 0,
                    length: 0,
                }],
            })
            .collect();
        clean.extend(wire::encode_want(&wants));
        let recs: Vec<(u64, CustodyStatus)> =
            (0..n as u64).map(|i| (i, CustodyStatus::Stored)).collect();
        clean.extend(wire::encode_custody(&recs));
        let input = damage(&mut rng, &clean);

        let mut out = Vec::new();
        let rep = tokio::time::timeout(
            Duration::from_secs(10),
            call(
                &cfg,
                &its,
                LinkSignals::default(),
                input.as_slice(),
                &mut out,
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("run {run}: caller did not end"))
        .expect("items are valid");
        let sent = frames(&out).await;
        if let Some(pos) = sent.iter().position(|f| f.0 == wire::ERROR) {
            assert_eq!(pos, sent.len() - 1, "run {run}: frames after ERROR");
        }
        assert_eq!(rep.custody.len(), n, "run {run}");
    }
}

// --- Link cut at every frame boundary (issue #157) ----------------------------

/// Forward bytes from `r` to `w`. With `budget`, forward exactly that many
/// bytes, then cut the whole link: the flag is raised before the last bytes
/// are written, so nothing the peer sends in answer gets through. Either
/// relay stops as soon as the flag is up. Returns the bytes forwarded.
async fn relay<R, W>(
    mut r: R,
    mut w: W,
    budget: Option<usize>,
    cut: Arc<watch::Sender<bool>>,
    mut cut_seen: watch::Receiver<bool>,
) -> Vec<u8>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut log = Vec::new();
    let mut buf = vec![0u8; 4096];
    if budget == Some(0) {
        cut.send_replace(true);
    }
    loop {
        if *cut_seen.borrow() {
            break;
        }
        let want = budget.map_or(buf.len(), |b| (b - log.len()).min(buf.len()));
        let n = tokio::select! {
            biased;
            _ = cut_seen.changed() => break,
            n = r.read(&mut buf[..want]) => n.unwrap_or(0),
        };
        if n == 0 {
            break;
        }
        let last = budget == Some(log.len() + n);
        if last {
            cut.send_replace(true);
        } else if *cut_seen.borrow() {
            break;
        }
        if w.write_all(&buf[..n]).await.is_err() {
            break;
        }
        log.extend_from_slice(&buf[..n]);
        if last {
            break;
        }
    }
    let _ = w.shutdown().await;
    log
}

/// Which stream a cut is counted on.
#[derive(Clone, Copy, Debug)]
enum Dir {
    /// Caller to responder.
    Up,
    /// Responder to caller.
    Down,
}

struct Run {
    c: CallerReport,
    r: ResponderReport,
    up: Vec<u8>,
    down: Vec<u8>,
}

/// One two-way session through a pair of relays. `cut`: stop the link once
/// that many bytes of that direction have been forwarded.
async fn cut_session(
    up_items: &[OutItem],
    down_items: &[OutItem],
    cstore: &ItemStore,
    rstore: &ItemStore,
    cut: Option<(Dir, usize)>,
) -> Run {
    let ccfg = CallerConfig::new("BOAT", 1, false);
    let rcfg = ResponderConfig::new("SHORE", 1, false);
    let (caller_end, mid_a) = duplex(1 << 20);
    let (mid_b, resp_end) = duplex(1 << 20);
    let (ar, aw) = split(caller_end);
    let (ma_r, ma_w) = split(mid_a);
    let (mb_r, mb_w) = split(mid_b);
    let (br, bw) = split(resp_end);
    let (tx, rx) = watch::channel(false);
    let tx = Arc::new(tx);
    let (up_budget, down_budget) = match cut {
        Some((Dir::Up, n)) => (Some(n), None),
        Some((Dir::Down, n)) => (None, Some(n)),
        None => (None, None),
    };
    let run = async {
        tokio::join!(
            call_exchange(
                &ccfg,
                up_items,
                Some(Inbox::all(cstore)),
                LinkSignals::default(),
                ar,
                aw
            ),
            respond_exchange(
                &rcfg,
                Inbox::all(rstore),
                down_items,
                LinkSignals::default(),
                br,
                bw
            ),
            relay(ma_r, mb_w, up_budget, tx.clone(), rx.clone()),
            relay(mb_r, ma_w, down_budget, tx.clone(), rx.clone()),
        )
    };
    let (c, r, up, down) = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap_or_else(|_| panic!("cut {cut:?}: session did not end"));
    Run {
        c: c.expect("items accepted"),
        r,
        up,
        down,
    }
}

/// Byte offsets of every frame boundary in a clean stream, 0 included.
fn boundaries(stream: &[u8]) -> Vec<usize> {
    let fs = split_frames(stream);
    assert_eq!(fs.concat(), stream);
    let mut at = vec![0];
    for f in &fs {
        at.push(at.last().unwrap() + f.len());
    }
    at
}

/// Highest ITEM byte delivered per offered index in `stream`.
async fn delivered(stream: &[u8], n: usize) -> Vec<u64> {
    let mut got = vec![0u64; n];
    for (t, body) in frames(stream).await {
        if t == wire::ITEM {
            let c = wire::decode_item(&body).unwrap();
            let end = c.offset + c.data.len() as u64;
            let g = &mut got[c.index as usize];
            *g = (*g).max(end);
        }
    }
    got
}

/// Indices a stream's CUSTODY frames report as stored.
async fn stored_claims(stream: &[u8]) -> Vec<u64> {
    let mut v = Vec::new();
    for (t, body) in frames(stream).await {
        if t == wire::CUSTODY {
            for (i, s) in wire::decode_custody(&body).unwrap() {
                if s == CustodyStatus::Stored {
                    v.push(i);
                }
            }
        }
    }
    v
}

/// Bytes of `it` held by `store`: all of it once complete, else the partial.
fn kept(store: &ItemStore, it: &OutItem) -> u64 {
    let fp = wire::fingerprint(&it.data);
    if store.is_complete(&fp) {
        it.data.len() as u64
    } else {
        store.have(&fp)
    }
}

fn complete(store: &ItemStore, it: &OutItem) -> bool {
    store.is_complete(&wire::fingerprint(&it.data))
}

#[tokio::test]
async fn link_cut_at_every_frame_boundary() {
    let mut rng = Rng(0x0CEA_11A1_5EED_0157);
    let mk = |rng: &mut Rng, n| OutItem {
        data: rng.bytes(n),
        band: 1,
        sealed: false,
    };
    // Two items each way, each more than one ITEM chunk, so cuts land
    // between chunks of one item and between items.
    let up = vec![mk(&mut rng, 20_000), mk(&mut rng, 9_000)];
    let down = vec![mk(&mut rng, 17_000), mk(&mut rng, 5_000)];
    let total = |its: &[OutItem]| its.iter().map(|i| i.data.len() as u64).sum::<u64>();

    // Clean reference session: learn the frame boundaries of each direction.
    let (cd, rd) = (temp_dir("cut0-c"), temp_dir("cut0-r"));
    let (cs, rs) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
    let clean = cut_session(&up, &down, &cs, &rs, None).await;
    assert_eq!(clean.c.version, Some((0, 2)));
    assert_eq!(clean.c.end, SessionEnd::Complete);
    assert_eq!(clean.r.end, SessionEnd::Complete);
    assert!(clean.c.all_stored());
    let _ = std::fs::remove_dir_all(&cd);
    let _ = std::fs::remove_dir_all(&rd);

    let mut cuts = Vec::new();
    for at in boundaries(&clean.up) {
        cuts.push((Dir::Up, at));
    }
    for at in boundaries(&clean.down) {
        cuts.push((Dir::Down, at));
    }
    assert!(cuts.len() >= 20, "{} cut points", cuts.len());

    let mut partials = 0;
    for cut in cuts {
        let (cd, rd) = (temp_dir("cut-c"), temp_dir("cut-r"));
        let (cs, rs) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
        let run = cut_session(&up, &down, &cs, &rs, Some(cut)).await;
        let stream = match cut.0 {
            Dir::Up => &clean.up,
            Dir::Down => &clean.down,
        };
        assert_eq!(
            match cut.0 {
                Dir::Up => &run.up,
                Dir::Down => &run.down,
            },
            &stream[..cut.1],
            "cut {cut:?}: relay forwarded other bytes than the clean prefix"
        );

        // No false custody: every Stored claim, on the wire or in a report,
        // is for an item the claimant's store holds complete.
        for i in stored_claims(&run.down).await {
            assert!(
                complete(&rs, &up[i as usize]),
                "cut {cut:?}: CUSTODY up {i}"
            );
        }
        for i in stored_claims(&run.up).await {
            assert!(
                complete(&cs, &down[i as usize]),
                "cut {cut:?}: CUSTODY down {i}"
            );
        }
        for (ev, store) in run
            .r
            .custody_given
            .iter()
            .map(|e| (e, &rs))
            .chain(run.c.custody_given.iter().map(|e| (e, &cs)))
        {
            if ev.status == CustodyStatus::Stored {
                let fp = parse_hex_fp(&ev.fp).unwrap();
                assert!(store.is_complete(&fp), "cut {cut:?}: custody given {ev:?}");
            }
        }
        for (i, s) in run.c.custody.iter().enumerate() {
            if *s == Some(CustodyStatus::Stored) {
                assert!(complete(&rs, &up[i]), "cut {cut:?}: caller custody {i}");
            }
        }
        for (i, s) in run.r.outbound_custody.iter().enumerate() {
            if *s == Some(CustodyStatus::Stored) {
                assert!(
                    complete(&cs, &down[i]),
                    "cut {cut:?}: responder custody {i}"
                );
            }
        }

        // Partial bytes kept: exactly the ITEM bytes that got through.
        let got_up = delivered(&run.up, up.len()).await;
        let got_down = delivered(&run.down, down.len()).await;
        for (its, got, store) in [(&up, &got_up, &rs), (&down, &got_down, &cs)] {
            for (it, g) in its.iter().zip(got.iter()) {
                let k = kept(store, it);
                assert_eq!(k, *g, "cut {cut:?}: kept {k} of {g} delivered");
                if k > 0 && k < it.data.len() as u64 {
                    partials += 1;
                }
            }
        }
        let kept_up: u64 = up.iter().map(|i| kept(&rs, i)).sum();
        let kept_down: u64 = down.iter().map(|i| kept(&cs, i)).sum();

        // A second session on the same stores completes, resuming from the
        // partials: only the missing bytes move.
        let again = cut_session(&up, &down, &cs, &rs, None).await;
        assert_eq!(again.c.end, SessionEnd::Complete, "cut {cut:?}");
        assert_eq!(again.r.end, SessionEnd::Complete, "cut {cut:?}");
        assert!(again.c.all_stored(), "cut {cut:?}: {:?}", again.c.custody);
        assert!(
            again
                .r
                .outbound_custody
                .iter()
                .all(|s| *s == Some(CustodyStatus::Stored)),
            "cut {cut:?}: {:?}",
            again.r.outbound_custody
        );
        assert_eq!(again.c.item_bytes_sent, total(&up) - kept_up, "cut {cut:?}");
        assert_eq!(
            again.r.item_bytes_sent,
            total(&down) - kept_down,
            "cut {cut:?}"
        );
        for it in &up {
            assert_eq!(
                rs.read_complete(&wire::fingerprint(&it.data)).unwrap(),
                it.data
            );
        }
        for it in &down {
            assert_eq!(
                cs.read_complete(&wire::fingerprint(&it.data)).unwrap(),
                it.data
            );
        }
        let _ = std::fs::remove_dir_all(&cd);
        let _ = std::fs::remove_dir_all(&rd);
    }
    assert!(partials > 0, "no cut left a partial item");
}
