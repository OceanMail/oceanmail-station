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
//!
//! Cuts inside a frame (issue #325): the same checks with a cut after every
//! byte of both directions of a small two-way session. In 0.2 a cut inside
//! an ITEM body keeps the body bytes that got through, and the second
//! session resumes from exactly there.
//!
//! Link cuts in an authenticated 0.3 session (issue #588): the frame
//! boundary cuts again, with lab link keys on both sides and `peer_auth =
//! require`. A tagged frame is one frame, tag included. A 0.3 ITEM is
//! checked whole before its bytes reach the store, so only whole ITEM
//! frames count as delivered. The second session authenticates and moves
//! only the bytes not held. A cut before the caller's first tagged message
//! leaves the responder with no custody and no authenticated record.
//!
//! Damaged authenticated sessions (issue #589): the same kinds of damage,
//! applied in flight to either direction of a 0.3 session with lab link
//! keys and `peer_auth = require` (a 0.3 stream cannot be replayed: each
//! session draws fresh ephemeral keys). Every run must end without a panic,
//! with no false custody and no unverified complete item, and a flipped bit
//! in a tagged ITEM body must end the session with `ERR_AUTH_FAILED`.
//!
//! Small reads (issue #185): a link may hand over bytes in arbitrary small
//! pieces, splitting frame headers and bodies anywhere. A two-way 0.2
//! session is run with each side's reader returning 1..=N bytes per read
//! (seeded), and must end exactly as the unsplit session does.

use super::keydir::{LabKeys, LabMode};
use super::session::{
    call, call_exchange, respond, respond_exchange, CallerConfig, CallerReport, Inbox, LinkSignals,
    OutItem, PeerAuth, PeerAuthStatus, ResponderConfig, ResponderReport, SessionEnd,
};
use super::store::{parse_hex_fp, temp_dir, ItemStore};
use super::wire::{self, CustodyStatus, Hello, Range, WantEntry};
use std::{
    io,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{duplex, split, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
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

/// How long one link-cut session may take. The link-cut tests run on paused
/// tokio time, so this is virtual time: a slow machine does not count
/// against it, only a session that stops making progress (station #540).
const CUT_BOUND: Duration = Duration::from_secs(5);

/// `fut`'s output, or a panic naming `cut` if it has not ended within
/// `limit`.
async fn bounded<T>(
    cut: Option<(Dir, usize)>,
    limit: Duration,
    fut: impl std::future::Future<Output = T>,
) -> T {
    tokio::time::timeout(limit, fut)
        .await
        .unwrap_or_else(|_| panic!("cut {cut:?}: session did not end"))
}

/// Station #540: on paused time a session that is merely slow in wall-clock
/// terms (here it blocks its thread for twice the bound) still ends inside
/// the bound.
#[tokio::test(start_paused = true)]
async fn the_cut_bound_ignores_wall_clock_time() {
    let limit = Duration::from_millis(100);
    let slow = async {
        std::thread::sleep(2 * limit);
        // Then wait on a timer, as a session waits on its peer: the bound
        // is checked while this is pending.
        tokio::time::sleep(Duration::from_millis(1)).await;
        7
    };
    assert_eq!(bounded(None, limit, slow).await, 7);
}

/// Station #540: a session that never ends still fails, naming the cut.
#[tokio::test(start_paused = true)]
#[should_panic(expected = "cut Some((Down, 42)): session did not end")]
async fn a_hung_session_still_fails_naming_the_cut() {
    bounded(
        Some((Dir::Down, 42)),
        CUT_BOUND,
        std::future::pending::<()>(),
    )
    .await;
}

/// The two sides' settings for a link-cut session, and the version it runs
/// at.
struct Cfgs {
    c: CallerConfig,
    r: ResponderConfig,
    /// 0.3: lab link keys on both sides (issue #588).
    auth: bool,
}

impl Cfgs {
    /// Defaults, no link keys: the session runs at 0.2.
    fn v02() -> Self {
        Cfgs {
            c: CallerConfig::new("BOAT", 1, false),
            r: ResponderConfig::new("SHORE", 1, false),
            auth: false,
        }
    }

    /// Lab link keys for N0 (caller) and N1 (responder), each knowing the
    /// other's published key, and `peer_auth = require` on both sides: the
    /// session runs at 0.3 or not at all. Keys are made in `dir`.
    fn v03(dir: &std::path::Path) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        LabKeys::open(dir, "N0", LabMode::Lab, now).unwrap();
        let n1 = LabKeys::open(dir, "N1", LabMode::Lab, now).unwrap();
        let n0 = LabKeys::open(dir, "N0", LabMode::Lab, now).unwrap();
        let mut c = CallerConfig::new("N0", 1, false);
        c.link_keys = Some(n0);
        c.peer = Some("N1".into());
        c.peer_auth = PeerAuth::Require;
        let mut r = ResponderConfig::new("N1", 1, false);
        r.link_keys = Some(n1);
        r.peer_auth = PeerAuth::Require;
        Cfgs { c, r, auth: true }
    }

    fn version(&self) -> (u8, u8) {
        if self.auth {
            (0, 3)
        } else {
            (0, 2)
        }
    }

    /// 0.3: how many frames of `dir` carry no tag (the caller's HELLO and
    /// OFFER, the responder's HELLO). `None` at 0.2: no frame has one.
    fn untagged(&self, dir: Dir) -> Option<usize> {
        self.auth.then_some(match dir {
            Dir::Up => 2,
            Dir::Down => 1,
        })
    }
}

/// One two-way session through a pair of relays. `cut`: stop the link once
/// that many bytes of that direction have been forwarded.
async fn cut_session(
    cfgs: &Cfgs,
    up_items: &[OutItem],
    down_items: &[OutItem],
    cstore: &ItemStore,
    rstore: &ItemStore,
    cut: Option<(Dir, usize)>,
) -> Run {
    let (ccfg, rcfg) = (&cfgs.c, &cfgs.r);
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
                ccfg,
                up_items,
                Some(Inbox::all(cstore)),
                LinkSignals::default(),
                ar,
                aw
            ),
            respond_exchange(
                rcfg,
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
    let (c, r, up, down) = bounded(cut, CUT_BOUND, run).await;
    Run {
        c: c.expect("items accepted"),
        r,
        up,
        down,
    }
}

/// Whole frames of a 0.3 stream (issue #588): (type, body, end offset).
/// The first `untagged` frames and ERROR carry no tag; every other frame is
/// followed by a [`wire::TAG_LEN`]-byte tag, counted in the frame. A frame
/// cut short, tag included, is left out.
fn tagged_frames(stream: &[u8], untagged: usize) -> Vec<(u8, Vec<u8>, usize)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < stream.len() {
        let b = &stream[at..];
        let mut r = wire::Reader::new(&b[1..]);
        let Ok(len) = r.varint() else { break };
        let hdr = b.len() - r.rest().len();
        let tag = if out.len() >= untagged && b[0] != wire::ERROR {
            wire::TAG_LEN
        } else {
            0
        };
        let total = hdr + len as usize + tag;
        if total > b.len() {
            break;
        }
        at += total;
        out.push((b[0], b[hdr..hdr + len as usize].to_vec(), at));
    }
    out
}

/// Byte offsets of every frame boundary in a clean stream, 0 included.
/// `untagged`: as for [`tagged_frames`], `None` at 0.2.
fn boundaries(stream: &[u8], untagged: Option<usize>) -> Vec<usize> {
    if let Some(u) = untagged {
        let mut at = vec![0];
        at.extend(tagged_frames(stream, u).iter().map(|f| f.2));
        assert_eq!(at.last(), Some(&stream.len()), "stream ends mid-frame");
        return at;
    }
    let fs = split_frames(stream);
    assert_eq!(fs.concat(), stream);
    let mut at = vec![0];
    for f in &fs {
        at.push(at.last().unwrap() + f.len());
    }
    at
}

/// Highest ITEM byte delivered per offered index in `stream`. In 0.2 the
/// receiver writes an ITEM body to the store as it arrives, so a frame cut
/// short counts with the body bytes that got through, once its header,
/// index and offset have. At 0.3 (`untagged` set) an ITEM is checked whole,
/// tag included, before any of it is stored: only whole frames count.
async fn delivered(stream: &[u8], n: usize, untagged: Option<usize>) -> Vec<u64> {
    let mut got = vec![0u64; n];
    if let Some(u) = untagged {
        for (t, body, _) in tagged_frames(stream, u) {
            if t == wire::ITEM {
                let c = wire::decode_item(&body).unwrap();
                let g = &mut got[c.index as usize];
                *g = (*g).max(c.offset + c.data.len() as u64);
            }
        }
        return got;
    }
    for f in split_frames(stream) {
        if f[0] != wire::ITEM {
            continue;
        }
        let mut r = wire::Reader::new(&f[1..]);
        let (Ok(_len), Ok(index), Ok(offset)) = (r.varint(), r.varint(), r.varint()) else {
            continue;
        };
        let end = offset + r.rest().len() as u64;
        let g = &mut got[index as usize];
        *g = (*g).max(end);
    }
    got
}

/// Indices a stream's CUSTODY frames report as stored. `untagged`: as for
/// [`tagged_frames`], `None` at 0.2.
async fn stored_claims(stream: &[u8], untagged: Option<usize>) -> Vec<u64> {
    let mut v = Vec::new();
    let fs = match untagged {
        Some(u) => tagged_frames(stream, u)
            .into_iter()
            .map(|(t, b, _)| (t, b))
            .collect(),
        None => frames(stream).await,
    };
    for (t, body) in fs {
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

/// A clean reference session for `up` and `down`: both streams.
async fn clean_streams(cfgs: &Cfgs, up: &[OutItem], down: &[OutItem]) -> (Vec<u8>, Vec<u8>) {
    let (cd, rd) = (temp_dir("cut0-c"), temp_dir("cut0-r"));
    let (cs, rs) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
    let clean = cut_session(cfgs, up, down, &cs, &rs, None).await;
    assert_eq!(clean.c.version, Some(cfgs.version()));
    assert_eq!(clean.r.version, Some(cfgs.version()));
    assert_eq!(clean.c.end, SessionEnd::Complete);
    assert_eq!(clean.r.end, SessionEnd::Complete);
    assert!(clean.c.all_stored());
    let _ = std::fs::remove_dir_all(&cd);
    let _ = std::fs::remove_dir_all(&rd);
    (clean.up, clean.down)
}

/// What [`check_cut`] saw a cut leave.
struct CutResult {
    /// Items the cut left partial.
    partials: usize,
    /// The cut came before the caller's first tagged message (0.3 only).
    first_flight: bool,
    /// Bytes of each up item the responder kept after the cut.
    kept_up: Vec<u64>,
    /// Bytes of each down item the caller kept after the cut.
    kept_down: Vec<u64>,
}

/// Cut a fresh two-way session at `cut`, check what the cut left, then run
/// a second session on the same stores and check that it completes from
/// the partials.
async fn check_cut(
    cfgs: &Cfgs,
    up: &[OutItem],
    down: &[OutItem],
    clean: &(Vec<u8>, Vec<u8>),
    cut: (Dir, usize),
) -> CutResult {
    let (tu, td) = (cfgs.untagged(Dir::Up), cfgs.untagged(Dir::Down));
    let mut first_flight = false;
    let total = |its: &[OutItem]| its.iter().map(|i| i.data.len() as u64).sum::<u64>();
    let mut partials = 0;
    let (cd, rd) = (temp_dir("cut-c"), temp_dir("cut-r"));
    let (cs, rs) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
    let run = cut_session(cfgs, up, down, &cs, &rs, Some(cut)).await;
    let (stream, sent) = match cut.0 {
        Dir::Up => (&clean.0, &run.up),
        Dir::Down => (&clean.1, &run.down),
    };
    match cfgs.untagged(cut.0) {
        None => assert_eq!(
            sent,
            &stream[..cut.1],
            "cut {cut:?}: relay forwarded other bytes than the clean prefix"
        ),
        // 0.3: each session draws fresh ephemeral keys, so the bytes differ
        // from the clean session's; the frames (type and length) do not.
        Some(u) => {
            assert_eq!(sent.len(), cut.1, "cut {cut:?}: relay forwarded");
            let shape = |b: &[u8]| -> Vec<(u8, usize)> {
                tagged_frames(b, u).iter().map(|f| (f.0, f.2)).collect()
            };
            let (got, want) = (shape(sent), shape(stream));
            assert_eq!(
                got[..],
                want[..got.len()],
                "cut {cut:?}: frames differ from the clean session's"
            );
            // The cut may fall inside a frame (issue #593): the frames that
            // got through end at or before it, and the next one after it.
            let last = got.last().map_or(0, |f| f.1);
            assert!(last <= cut.1, "cut {cut:?}: frame ends at {last}");
            if let Some(next) = want.get(got.len()) {
                assert!(next.1 > cut.1, "cut {cut:?}: whole frame not parsed");
            }
        }
    }

    // No false custody: every Stored claim, on the wire or in a report,
    // is for an item the claimant's store holds complete.
    for i in stored_claims(&run.down, td).await {
        assert!(
            complete(&rs, &up[i as usize]),
            "cut {cut:?}: CUSTODY up {i}"
        );
    }
    for i in stored_claims(&run.up, tu).await {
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

    // Partial bytes kept: exactly the ITEM bytes that got through, including
    // the body bytes of a frame cut short (the receiver stores each piece as
    // it arrives).
    let got_up = delivered(&run.up, up.len(), tu).await;
    let got_down = delivered(&run.down, down.len(), td).await;
    for (its, got, store) in [(up, &got_up, &rs), (down, &got_down, &cs)] {
        for (it, g) in its.iter().zip(got.iter()) {
            let k = kept(store, it);
            assert_eq!(k, *g, "cut {cut:?}: kept {k} of {g} delivered");
            if k > 0 && k < it.data.len() as u64 {
                partials += 1;
            }
        }
    }
    let kept_up: Vec<u64> = up.iter().map(|i| kept(&rs, i)).collect();
    let kept_down: Vec<u64> = down.iter().map(|i| kept(&cs, i)).collect();

    // A second session on the same stores completes, resuming from the
    // partials: only the missing bytes move, so no kept byte is re-sent.
    // 0.3 (issue #588): a cut before the caller's first tagged message (the
    // third frame up, after HELLO and OFFER) leaves the OFFER
    // unauthenticated: the responder has no authenticated record and gives
    // no custody, on the wire or in its report.
    if let Some(u) = tu {
        if tagged_frames(&run.up, u).len() <= u {
            first_flight = true;
            assert_eq!(
                run.r.peer_auth,
                PeerAuthStatus::Unauthenticated,
                "cut {cut:?}: first flight"
            );
            assert!(
                run.r.custody_given.is_empty(),
                "cut {cut:?}: first flight: {:?}",
                run.r.custody_given
            );
            assert!(
                stored_claims(&run.down, td).await.is_empty(),
                "cut {cut:?}: first flight: CUSTODY on the wire"
            );
            assert!(
                up.iter().all(|it| kept(&rs, it) == 0),
                "cut {cut:?}: first flight: bytes stored"
            );
        }
    }

    let again = cut_session(cfgs, up, down, &cs, &rs, None).await;
    assert_eq!(again.c.end, SessionEnd::Complete, "cut {cut:?}");
    assert_eq!(again.r.end, SessionEnd::Complete, "cut {cut:?}");
    assert_eq!(again.c.version, Some(cfgs.version()), "cut {cut:?}");
    if let (Some(ck), Some(rk)) = (&cfgs.c.link_keys, &cfgs.r.link_keys) {
        // Each side authenticated the other's key.
        assert_eq!(
            again.c.peer_auth,
            PeerAuthStatus::Authenticated {
                key_id: rk.key_id().to_string()
            },
            "cut {cut:?}"
        );
        assert_eq!(
            again.r.peer_auth,
            PeerAuthStatus::Authenticated {
                key_id: ck.key_id().to_string()
            },
            "cut {cut:?}"
        );
    }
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
    assert_eq!(
        again.c.item_bytes_sent,
        total(up) - kept_up.iter().sum::<u64>(),
        "cut {cut:?}"
    );
    assert_eq!(
        again.r.item_bytes_sent,
        total(down) - kept_down.iter().sum::<u64>(),
        "cut {cut:?}"
    );
    for it in up {
        assert_eq!(
            rs.read_complete(&wire::fingerprint(&it.data)).unwrap(),
            it.data
        );
    }
    for it in down {
        assert_eq!(
            cs.read_complete(&wire::fingerprint(&it.data)).unwrap(),
            it.data
        );
    }
    let _ = std::fs::remove_dir_all(&cd);
    let _ = std::fs::remove_dir_all(&rd);
    CutResult {
        partials,
        first_flight,
        kept_up,
        kept_down,
    }
}

// Paused tokio time (station #540): the session runs over in-memory pipes,
// so `cut_session`'s bound counts virtual time and a slow runner cannot
// trip it. A real hang leaves the runtime idle, time jumps ahead, and the
// bound still fails naming the cut.
#[tokio::test(start_paused = true)]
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
    let down = vec![mk(&mut rng, 17_000), mk(&mut rng, 9_000)];
    for it in up.iter().chain(&down) {
        assert!(it.data.len() > wire::ITEM_CHUNK, "{} B item", it.data.len());
    }

    // Clean reference session: learn the frame boundaries of each direction.
    let cfgs = Cfgs::v02();
    let clean = clean_streams(&cfgs, &up, &down).await;
    let mut cuts = Vec::new();
    for at in boundaries(&clean.0, None) {
        cuts.push((Dir::Up, at));
    }
    for at in boundaries(&clean.1, None) {
        cuts.push((Dir::Down, at));
    }
    assert!(cuts.len() >= 20, "{} cut points", cuts.len());

    let mut partials = 0;
    for cut in cuts {
        partials += check_cut(&cfgs, &up, &down, &clean, cut).await.partials;
    }
    assert!(partials > 0, "no cut left a partial item");
}

// Issue #588 (gate AUTH-3): the frame boundary cuts in an authenticated 0.3
// session. Paused tokio time, as above.
#[tokio::test(start_paused = true)]
async fn link_cut_at_every_frame_boundary_v03() {
    let mut rng = Rng(0x0CEA_11A1_5EED_0588);
    let mk = |rng: &mut Rng, n| OutItem {
        data: rng.bytes(n),
        band: 1,
        sealed: false,
    };
    // As in the 0.2 test: two items each way, each more than one ITEM chunk.
    let up = vec![mk(&mut rng, 20_000), mk(&mut rng, 9_000)];
    let down = vec![mk(&mut rng, 17_000), mk(&mut rng, 9_000)];
    for it in up.iter().chain(&down) {
        assert!(it.data.len() > wire::ITEM_CHUNK, "{} B item", it.data.len());
    }
    let keys = temp_dir("cut03-keys");
    let cfgs = Cfgs::v03(&keys);

    let clean = clean_streams(&cfgs, &up, &down).await;
    let mut cuts = Vec::new();
    for at in boundaries(&clean.0, cfgs.untagged(Dir::Up)) {
        cuts.push((Dir::Up, at));
    }
    for at in boundaries(&clean.1, cfgs.untagged(Dir::Down)) {
        cuts.push((Dir::Down, at));
    }
    assert!(cuts.len() >= 20, "{} cut points", cuts.len());

    let (mut partials, mut first_flight) = (0, 0);
    for cut in cuts {
        let r = check_cut(&cfgs, &up, &down, &clean, cut).await;
        partials += r.partials;
        first_flight += usize::from(r.first_flight);
    }
    assert!(partials > 0, "no cut left a partial item");
    // At least the up cuts at 0, after HELLO and after OFFER.
    assert!(first_flight >= 3, "{first_flight} first-flight cuts");
    let _ = std::fs::remove_dir_all(&keys);
}

// --- Link cut at every byte inside a frame (issue #325) ----------------------

// Paused tokio time (station #540): the session runs over in-memory pipes,
// so `cut_session`'s bound counts virtual time and a slow runner cannot
// trip it. A real hang leaves the runtime idle, time jumps ahead, and the
// bound still fails naming the cut.
#[tokio::test(start_paused = true)]
async fn link_cut_at_every_byte() {
    let mut rng = Rng(0x0CEA_11A1_5EED_0325);
    let mk = |rng: &mut Rng, n| OutItem {
        data: rng.bytes(n),
        band: 1,
        sealed: false,
    };
    // Small items keep the cut count low. Each way: a multi-byte item, so
    // cuts inside its body leave a partial at every offset, and a 1-byte
    // one; down also an empty one.
    let up = vec![mk(&mut rng, 300), mk(&mut rng, 1)];
    let down = vec![mk(&mut rng, 0), mk(&mut rng, 1), mk(&mut rng, 200)];

    // Cut after every byte of both directions of a clean session: every
    // header, varint and body byte of HELLO, OFFER, WANT, ITEM, PROGRESS,
    // CUSTODY and END. With these items that is 709 cut points, each a cut
    // session and a resumed one.
    let cfgs = Cfgs::v02();
    let clean = clean_streams(&cfgs, &up, &down).await;
    let mut cuts: Vec<(Dir, usize)> = (0..=clean.0.len()).map(|at| (Dir::Up, at)).collect();
    cuts.extend((0..=clean.1.len()).map(|at| (Dir::Down, at)));
    assert_eq!(cuts.len(), 709, "cut points");

    let mut partials = 0;
    for cut in cuts {
        partials += check_cut(&cfgs, &up, &down, &clean, cut).await.partials;
    }
    // Every cut inside a multi-byte body but after its last byte leaves a
    // partial: 299 in the 300 B item up, 199 in the 200 B item down.
    assert!(partials >= 299 + 199, "{partials} partial items");
}

// Issue #593 (gate AUTH-3): the same cuts in an authenticated 0.3 session.
// An ITEM is read whole and its tag checked before any byte is stored, so a
// cut inside a frame, its tag included, keeps nothing of that frame: the
// opposite of 0.2. Paused tokio time, as above.
#[tokio::test(start_paused = true)]
async fn link_cut_at_every_byte_v03() {
    let mut rng = Rng(0x0CEA_11A1_5EED_0593);
    let mk = |rng: &mut Rng, n| OutItem {
        data: rng.bytes(n),
        band: 1,
        sealed: false,
    };
    // The items of the 0.2 test.
    let up = vec![mk(&mut rng, 300), mk(&mut rng, 1)];
    let down = vec![mk(&mut rng, 0), mk(&mut rng, 1), mk(&mut rng, 200)];
    let keys = temp_dir("cutb03-keys");
    let cfgs = Cfgs::v03(&keys);

    let clean = clean_streams(&cfgs, &up, &down).await;
    let mut cuts: Vec<(Dir, usize)> = (0..=clean.0.len()).map(|at| (Dir::Up, at)).collect();
    cuts.extend((0..=clean.1.len()).map(|at| (Dir::Down, at)));

    // ITEM frames of the clean session, each way: (item index, offset of its
    // first byte, frame end). A cut in `end - TAG_LEN..end` has the whole
    // body but not the whole tag.
    let items = |dir: Dir| -> Vec<(usize, u64, usize)> {
        let stream = match dir {
            Dir::Up => &clean.0,
            Dir::Down => &clean.1,
        };
        tagged_frames(stream, cfgs.untagged(dir).unwrap())
            .into_iter()
            .filter(|f| f.0 == wire::ITEM)
            .map(|(_, body, end)| {
                let c = wire::decode_item(&body).unwrap();
                (c.index as usize, c.offset, end)
            })
            .collect()
    };
    let (items_up, items_down) = (items(Dir::Up), items(Dir::Down));
    assert!(!items_up.is_empty() && !items_down.is_empty());

    let (mut first_flight, mut in_tag) = (0, 0);
    for cut in cuts {
        let r = check_cut(&cfgs, &up, &down, &clean, cut).await;
        first_flight += usize::from(r.first_flight);
        // No partials at 0.3: whole frames only, and each item here fits
        // in one.
        assert_eq!(r.partials, 0, "cut {cut:?}");
        let (frames, kept) = match cut.0 {
            Dir::Up => (&items_up, &r.kept_up),
            Dir::Down => (&items_down, &r.kept_down),
        };
        for &(index, offset, end) in frames {
            if (end - wire::TAG_LEN..end).contains(&cut.1) {
                in_tag += 1;
                assert!(
                    kept[index] <= offset,
                    "cut {cut:?} in the tag of item {index}: kept {}",
                    kept[index]
                );
            }
        }
    }
    // Two ITEM frames each way (the empty item sends none), each with a
    // 16-byte tag.
    assert_eq!(in_tag, 4 * wire::TAG_LEN, "cuts inside an ITEM tag");
    assert!(first_flight >= 3, "{first_flight} first-flight cuts");
    let _ = std::fs::remove_dir_all(&keys);
}

// --- Link delivers bytes in arbitrary small pieces (issue #185) -------------

/// Reads and bytes that came through one [`Chunky`] reader.
#[derive(Default)]
struct ReadCount {
    reads: AtomicU64,
    bytes: AtomicU64,
    /// The bytes read, in order, and the stream offset after each read
    /// (issue #594: frame shapes and tag splits at 0.3).
    seen: Mutex<(Vec<u8>, Vec<usize>)>,
}

/// A reader that hands over at most 1..=`max` bytes per read, the limit
/// drawn from a seeded generator. The limit is kept until a read completes,
/// so a pending read does not consume extra draws.
struct Chunky<R> {
    inner: R,
    rng: Rng,
    max: usize,
    limit: usize,
    count: Arc<ReadCount>,
}

impl<R> Chunky<R> {
    fn new(inner: R, seed: u64, max: usize, count: Arc<ReadCount>) -> Self {
        Self {
            inner,
            rng: Rng(seed),
            max: max.max(1),
            limit: 0,
            count,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for Chunky<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.limit == 0 {
            this.limit = 1 + this.rng.below(this.max);
        }
        let n = this.limit.min(buf.remaining());
        let mut part = ReadBuf::new(buf.initialize_unfilled_to(n));
        let res = Pin::new(&mut this.inner).poll_read(cx, &mut part);
        if let Poll::Ready(r) = res {
            let got = part.filled().len();
            if got > 0 {
                this.count.reads.fetch_add(1, Ordering::Relaxed);
                this.count.bytes.fetch_add(got as u64, Ordering::Relaxed);
                let mut seen = this.count.seen.lock().unwrap();
                seen.0.extend_from_slice(part.filled());
                let at = seen.0.len();
                seen.1.push(at);
            }
            buf.advance(got);
            this.limit = 0;
            return Poll::Ready(r);
        }
        Poll::Pending
    }
}

/// How each side's reader splits what the link delivers: `None` reads
/// whole buffers, `Some((seed, max))` reads 1..=`max` bytes at a time.
type Split = Option<(u64, usize)>;

/// Everything a session leaves behind that must not depend on how the
/// link split the bytes.
#[derive(Debug, PartialEq)]
struct Outcome {
    c_version: Option<(u8, u8)>,
    c_end: SessionEnd,
    c_custody: Vec<Option<CustodyStatus>>,
    c_custody_given: Vec<super::session::CustodyEvent>,
    c_item_bytes_sent: u64,
    c_peer_offered: usize,
    c_wanted: usize,
    c_peer_auth: PeerAuthStatus,
    r_version: Option<(u8, u8)>,
    r_end: SessionEnd,
    r_peer_auth: PeerAuthStatus,
    r_custody_given: Vec<super::session::CustodyEvent>,
    r_outbound_custody: Vec<Option<CustodyStatus>>,
    r_item_bytes_sent: u64,
    r_offered: usize,
    r_wanted: usize,
    /// Complete items in each store: (fingerprint, bytes), sorted.
    c_store: Vec<(wire::Fingerprint, Vec<u8>)>,
    r_store: Vec<(wire::Fingerprint, Vec<u8>)>,
}

fn stored(store: &ItemStore) -> Vec<(wire::Fingerprint, Vec<u8>)> {
    let (ok, bad) = store.complete_items().unwrap();
    assert!(bad.is_empty(), "unverified complete file {bad:?}");
    let mut v: Vec<_> = ok.into_iter().map(|i| (i.fp, i.data)).collect();
    v.sort();
    v
}

/// One two-way session over an in-memory link (0.2 or 0.3 as `cfgs` says),
/// each side's reader split as given. Returns the outcome, the PROGRESS frames each side sent
/// (caller, responder) and the per-side read counts. How many PROGRESS
/// frames go out depends on how often a receiver gets to look at its link,
/// so they are not part of the outcome.
async fn split_session(
    cfgs: &Cfgs,
    up_items: &[OutItem],
    down_items: &[OutItem],
    caller_split: Split,
    responder_split: Split,
    progress: Duration,
) -> (Outcome, (u64, u64), Arc<ReadCount>, Arc<ReadCount>) {
    let (cd, rd) = (temp_dir("split-c"), temp_dir("split-r"));
    // Framing over tiny reads is under test here, not durability, so the
    // stores skip their per-write fsync (station #388; the cost on Windows).
    let (cs, rs) = (
        ItemStore::open_unsynced(&cd).unwrap(),
        ItemStore::open_unsynced(&rd).unwrap(),
    );
    let mut ccfg = cfgs.c.clone();
    ccfg.progress_every = progress;
    let mut rcfg = cfgs.r.clone();
    rcfg.progress_every = progress;
    let (a, b) = duplex(1 << 16);
    let (ar, aw) = split(a);
    let (br, bw) = split(b);
    let (cc, rc) = (
        Arc::new(ReadCount::default()),
        Arc::new(ReadCount::default()),
    );
    // Whole reads still go through the wrapper, with a limit above any
    // buffer, so both sides count the same way.
    let wrap = |r, s: Split, count| match s {
        Some((seed, max)) => Chunky::new(r, seed, max, count),
        None => Chunky::new(r, 1, usize::MAX / 2, count),
    };
    let ar = wrap(ar, caller_split, cc.clone());
    let br = wrap(br, responder_split, rc.clone());
    let run = async {
        tokio::join!(
            call_exchange(
                &ccfg,
                up_items,
                Some(Inbox::all(&cs)),
                LinkSignals::default(),
                ar,
                aw
            ),
            respond_exchange(
                &rcfg,
                Inbox::all(&rs),
                down_items,
                LinkSignals::default(),
                br,
                bw
            ),
        )
    };
    // A hang shows as a link that stops moving bytes, so the watchdog is
    // on progress, not on total time: byte-at-a-time reads in a debug
    // build on a loaded CI runner can take many times the local run, and a
    // fixed deadline turned that into a false "did not end". The overall
    // cap only stops a session that keeps moving bytes without ending.
    const STALL: Duration = Duration::from_secs(10);
    const CAP: Duration = Duration::from_secs(300);
    let moved = || cc.bytes.load(Ordering::Relaxed) + rc.bytes.load(Ordering::Relaxed);
    let started = tokio::time::Instant::now();
    let mut run = std::pin::pin!(run);
    let mut last = moved();
    let (c, r) = loop {
        tokio::select! {
            done = &mut run => break done,
            _ = tokio::time::sleep(STALL) => {
                let now = moved();
                assert!(
                    now != last && started.elapsed() < CAP,
                    "split {caller_split:?}/{responder_split:?}: session did not end \
                     ({now} bytes read, none in the last {STALL:?} or over {CAP:?} in all)"
                );
                last = now;
            }
        }
    };
    let c = c.expect("items accepted");
    let progress = (c.progress_sent, r.progress_sent);
    // Each PROGRESS sent is on the timeline (station #646), 0.3 included.
    let marks = |t: &[(&str, u64)]| t.iter().filter(|(p, _)| *p == "progress").count() as u64;
    assert_eq!((marks(&c.timeline), marks(&r.timeline)), progress);
    let out = Outcome {
        c_version: c.version,
        c_end: c.end,
        c_custody: c.custody,
        c_custody_given: c.custody_given,
        c_item_bytes_sent: c.item_bytes_sent,
        c_peer_offered: c.peer_offered,
        c_wanted: c.wanted_from_peer,
        c_peer_auth: c.peer_auth,
        r_version: r.version,
        r_end: r.end,
        r_peer_auth: r.peer_auth,
        r_custody_given: r.custody_given,
        r_outbound_custody: r.outbound_custody,
        r_item_bytes_sent: r.item_bytes_sent,
        r_offered: r.offered,
        r_wanted: r.wanted,
        c_store: stored(&cs),
        r_store: stored(&rs),
    };
    let _ = std::fs::remove_dir_all(&cd);
    let _ = std::fs::remove_dir_all(&rd);
    (out, progress, cc, rc)
}

#[tokio::test]
async fn link_delivers_bytes_in_small_pieces() {
    let mut rng = Rng(0x0CEA_11A1_5EED_0185);
    let mk = |rng: &mut Rng, n| OutItem {
        data: rng.bytes(n),
        band: 1,
        sealed: false,
    };
    // Items each way: more than one ITEM chunk, a short one and a 1-byte
    // one, so splits fall inside headers, varints and bodies of every kind.
    let up = vec![mk(&mut rng, 8_500), mk(&mut rng, 300), mk(&mut rng, 1)];
    let down = vec![mk(&mut rng, 8_300), mk(&mut rng, 9), mk(&mut rng, 1_000)];
    let fps = |its: &[OutItem]| {
        let mut v: Vec<_> = its
            .iter()
            .map(|i| (wire::fingerprint(&i.data), i.data.clone()))
            .collect();
        v.sort();
        v
    };

    // PROGRESS off (the default interval) and on every ITEM, so small
    // PROGRESS frames are split too while ITEMs flow the other way.
    let cfgs = Cfgs::v02();
    for progress in [super::session::DEFAULT_PROGRESS_EVERY, Duration::ZERO] {
        let (clean, _, _, _) = split_session(&cfgs, &up, &down, None, None, progress).await;
        assert_eq!(clean.c_version, Some((0, 2)));
        assert_eq!(clean.r_version, Some((0, 2)));
        assert_eq!(clean.c_end, SessionEnd::Complete);
        assert_eq!(clean.r_end, SessionEnd::Complete);
        assert!(clean
            .c_custody
            .iter()
            .all(|s| *s == Some(CustodyStatus::Stored)));
        assert!(clean
            .r_outbound_custody
            .iter()
            .all(|s| *s == Some(CustodyStatus::Stored)));
        assert_eq!(clean.r_store, fps(&up));
        assert_eq!(clean.c_store, fps(&down));

        let mut seed = 0x185_0000_u64;
        for max in [1usize, 3, 7, 64, 1000] {
            // One side split (each role on its own), then both at once.
            // Byte-at-a-time reads are slow in debug builds, so max 1 and
            // the PROGRESS-on pass run with both sides split only.
            let one_side = max > 1 && progress != Duration::ZERO;
            let sides: &[(bool, bool)] = if one_side {
                &[(true, false), (false, true), (true, true)]
            } else {
                &[(true, true)]
            };
            for &(cs, rs) in sides {
                seed += 1;
                let c_split = cs.then_some((seed, max));
                let r_split = rs.then_some((seed ^ 0xFFFF, max));
                let (got, sent, cc, rc) =
                    split_session(&cfgs, &up, &down, c_split, r_split, progress).await;
                let what = format!("max {max}, caller {c_split:?}, responder {r_split:?}");
                assert_eq!(got, clean, "{what}");
                if progress == Duration::ZERO {
                    assert!(sent.0 > 0 && sent.1 > 0, "{what}: PROGRESS sent {sent:?}");
                } else {
                    assert_eq!(sent, (0, 0), "{what}");
                }
                // The wrapper really split the stream: at least bytes/max
                // reads, and with max 1 every byte was its own read.
                for (on, count) in [(cs, &cc), (rs, &rc)] {
                    let reads = count.reads.load(Ordering::Relaxed);
                    let bytes = count.bytes.load(Ordering::Relaxed);
                    assert!(bytes > 8_500, "{what}: {bytes} bytes read");
                    if on {
                        assert!(reads * max as u64 >= bytes, "{what}");
                        if max == 1 {
                            assert_eq!(reads, bytes, "{what}");
                        }
                    }
                }
            }
        }
    }
}

/// Tags in what one side read (`seen`: bytes and the offset after each
/// read) that a read boundary falls inside, and the frame shapes (type,
/// end) of those bytes. `untagged`: as for [`tagged_frames`].
fn tag_splits(seen: &(Vec<u8>, Vec<usize>), untagged: usize) -> (usize, Vec<(u8, usize)>) {
    let frames = tagged_frames(&seen.0, untagged);
    assert_eq!(
        frames.last().map_or(0, |f| f.2),
        seen.0.len(),
        "read stream ends mid-frame"
    );
    let mut split = 0;
    for (i, f) in frames.iter().enumerate() {
        if i < untagged || f.0 == wire::ERROR {
            continue;
        }
        let tag = f.2 - wire::TAG_LEN..f.2;
        if seen.1.iter().any(|&e| e > tag.start && e < tag.end) {
            split += 1;
        }
    }
    (split, frames.iter().map(|f| (f.0, f.2)).collect())
}

// Issue #594 (gate AUTH-3 / OCP-2): the small-reads test in an
// authenticated 0.3 session. A tag, a HELLO with its handshake fields and a
// whole-read ITEM can each arrive split across reads; the session must end
// as the unsplit one does.
#[tokio::test]
async fn link_delivers_bytes_in_small_pieces_v03() {
    let mut rng = Rng(0x0CEA_11A1_5EED_0594);
    let mk = |rng: &mut Rng, n| OutItem {
        data: rng.bytes(n),
        band: 1,
        sealed: false,
    };
    // As in the 0.2 test: more than one ITEM chunk, a short one and a
    // 1-byte one, each way.
    let up = vec![mk(&mut rng, 8_500), mk(&mut rng, 300), mk(&mut rng, 1)];
    let down = vec![mk(&mut rng, 8_300), mk(&mut rng, 9), mk(&mut rng, 1_000)];
    let fps = |its: &[OutItem]| {
        let mut v: Vec<_> = its
            .iter()
            .map(|i| (wire::fingerprint(&i.data), i.data.clone()))
            .collect();
        v.sort();
        v
    };
    let keys = temp_dir("split03-keys");
    let cfgs = Cfgs::v03(&keys);
    let (Some(ck), Some(rk)) = (&cfgs.c.link_keys, &cfgs.r.link_keys) else {
        unreachable!()
    };
    let (c_auth, r_auth) = (
        PeerAuthStatus::Authenticated {
            key_id: rk.key_id().to_string(),
        },
        PeerAuthStatus::Authenticated {
            key_id: ck.key_id().to_string(),
        },
    );
    // What the caller reads is the down stream, the responder the up one.
    let (td, tu) = (
        cfgs.untagged(Dir::Down).unwrap(),
        cfgs.untagged(Dir::Up).unwrap(),
    );

    let mut tags_split = 0;
    for progress in [super::session::DEFAULT_PROGRESS_EVERY, Duration::ZERO] {
        let (clean, _, ccc, rcc) = split_session(&cfgs, &up, &down, None, None, progress).await;
        assert_eq!(clean.c_version, Some((0, 3)));
        assert_eq!(clean.r_version, Some((0, 3)));
        assert_eq!(clean.c_end, SessionEnd::Complete);
        assert_eq!(clean.r_end, SessionEnd::Complete);
        assert_eq!(clean.c_peer_auth, c_auth);
        assert_eq!(clean.r_peer_auth, r_auth);
        assert!(clean
            .c_custody
            .iter()
            .all(|s| *s == Some(CustodyStatus::Stored)));
        assert!(clean
            .r_outbound_custody
            .iter()
            .all(|s| *s == Some(CustodyStatus::Stored)));
        assert_eq!(clean.r_store, fps(&up));
        assert_eq!(clean.c_store, fps(&down));
        let shape_down = tag_splits(&ccc.seen.lock().unwrap(), td).1;
        let shape_up = tag_splits(&rcc.seen.lock().unwrap(), tu).1;

        let mut seed = 0x594_0000_u64;
        for max in [1usize, 3, 7, 17, 64, 1000] {
            // As in the 0.2 test: one side split, then both, except max 1
            // and the PROGRESS-on pass, which run both sides split only.
            let one_side = max > 1 && progress != Duration::ZERO;
            let sides: &[(bool, bool)] = if one_side {
                &[(true, false), (false, true), (true, true)]
            } else {
                &[(true, true)]
            };
            for &(cs, rs) in sides {
                seed += 1;
                let c_split = cs.then_some((seed, max));
                let r_split = rs.then_some((seed ^ 0xFFFF, max));
                let (got, sent, cc, rc) =
                    split_session(&cfgs, &up, &down, c_split, r_split, progress).await;
                let what = format!("max {max}, caller {c_split:?}, responder {r_split:?}");
                assert_eq!(got, clean, "{what}");
                let (c_tags, got_down) = tag_splits(&cc.seen.lock().unwrap(), td);
                let (r_tags, got_up) = tag_splits(&rc.seen.lock().unwrap(), tu);
                if progress == Duration::ZERO {
                    assert!(sent.0 > 0 && sent.1 > 0, "{what}: PROGRESS sent {sent:?}");
                } else {
                    // Fresh ephemeral keys each session: the bytes differ,
                    // the frames do not. (With PROGRESS on, how many go out
                    // depends on the reads, so only this pass compares.)
                    assert_eq!(sent, (0, 0), "{what}");
                    assert_eq!(got_down, shape_down, "{what}: frames down");
                    assert_eq!(got_up, shape_up, "{what}: frames up");
                }
                tags_split += c_tags + r_tags;
                if max == 1 {
                    // Byte-at-a-time reads split every tag that was read.
                    let tagged = |shape: &[(u8, usize)], untagged: usize| {
                        shape
                            .iter()
                            .skip(untagged)
                            .filter(|f| f.0 != wire::ERROR)
                            .count()
                    };
                    assert_eq!(c_tags, tagged(&got_down, td), "{what}: tags down");
                    assert_eq!(r_tags, tagged(&got_up, tu), "{what}: tags up");
                }
                for (on, count) in [(cs, &cc), (rs, &rc)] {
                    let reads = count.reads.load(Ordering::Relaxed);
                    let bytes = count.bytes.load(Ordering::Relaxed);
                    assert!(bytes > 8_300, "{what}: {bytes} bytes read");
                    if on {
                        assert!(reads * max as u64 >= bytes, "{what}");
                        if max == 1 {
                            assert_eq!(reads, bytes, "{what}");
                        }
                    }
                }
            }
        }
    }
    assert!(tags_split > 0, "no read split a tag");
    let _ = std::fs::remove_dir_all(&keys);
}

// --- Damaged authenticated 0.3 sessions (issue #589) -------------------------

/// Length of the whole frame at the start of `b`, tag included, once all of
/// it is there. Frame `index` of its direction carries a tag unless it is
/// one of the first `untagged` (HELLO, and the caller's OFFER) or ERROR.
fn whole_frame_len(b: &[u8], index: usize, untagged: usize) -> Option<usize> {
    if b.len() < 2 {
        return None;
    }
    let mut r = wire::Reader::new(&b[1..]);
    let len = r.varint().ok()? as usize;
    let hdr = b.len() - r.rest().len();
    let tag = if index >= untagged && b[0] != wire::ERROR {
        wire::TAG_LEN
    } else {
        0
    };
    let total = hdr + len + tag;
    (b.len() >= total).then_some(total)
}

/// One of `damage()`'s kinds, chosen against the shape of a clean stream
/// (its length and frame count) and applied in flight by [`damage_relay`]:
/// a 0.3 stream cannot be replayed, because every session draws fresh
/// ephemeral keys, so the frames are damaged as the sender writes them.
#[derive(Clone, Debug)]
enum Hit {
    /// Flip these bits, at these offsets of the stream.
    Flip(Vec<(usize, u8)>),
    /// Forward this many bytes, then close the direction.
    Truncate(usize),
    /// Send this raw frame before frame `.0` (after the last when `.0` is
    /// the frame count).
    Insert(usize, Vec<u8>),
    /// Send frame `.0` twice.
    Repeat(usize),
    /// Leave frame `.0` out.
    Drop(usize),
    /// Send frame `.1` before frame `.0` (`.0 < .1`).
    Swap(usize, usize),
}

impl Hit {
    fn draw(rng: &mut Rng, len: usize, frames: usize) -> Hit {
        match rng.below(6) {
            0 => Hit::Flip(
                (0..1 + rng.below(4))
                    .map(|_| (rng.below(len), 1u8 << rng.below(8)))
                    .collect(),
            ),
            1 => Hit::Truncate(rng.below(len)),
            2 => {
                let t = [1u8, 2, 3, 4, 5, 6, 7, 0x0F, 0x09][rng.below(9)];
                let n = rng.below(40);
                let body = rng.bytes(n);
                Hit::Insert(rng.below(frames + 1), wire::frame(t, &body))
            }
            3 => Hit::Repeat(rng.below(frames)),
            4 => Hit::Drop(rng.below(frames)),
            _ => {
                let (i, j) = (rng.below(frames), rng.below(frames));
                Hit::Swap(i.min(j), i.max(j))
            }
        }
    }
}

/// Forward `r` to `w` frame by frame, damaged by `hit`; `untagged` as for
/// [`whole_frame_len`]. Stops when either side closes. Returns the
/// (stream offset, length) of every ITEM frame body the sender wrote that
/// went through with a flipped bit: the receiver must refuse it.
async fn damage_relay<R, W>(mut r: R, mut w: W, untagged: usize, hit: Hit) -> Vec<(usize, usize)>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut flipped_items = Vec::new();
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 4096];
    let (mut at, mut index) = (0usize, 0usize);
    let mut held: Option<Vec<u8>> = None;
    let mut inserted = false;
    'link: loop {
        while let Some(n) = whole_frame_len(&buf, index, untagged) {
            let mut f: Vec<u8> = buf.drain(..n).collect();
            let mut out: Vec<Vec<u8>> = Vec::new();
            match &hit {
                Hit::Flip(bits) => {
                    let mut hit_body = false;
                    let mut rd = wire::Reader::new(&f[1..]);
                    let len = rd.varint().unwrap() as usize;
                    let hdr = f.len() - rd.rest().len();
                    for &(pos, bit) in bits {
                        if (at..at + n).contains(&pos) {
                            f[pos - at] ^= bit;
                            hit_body |= (hdr..hdr + len).contains(&(pos - at));
                        }
                    }
                    if hit_body && f[0] == wire::ITEM && index >= untagged {
                        flipped_items.push((at, n));
                    }
                    out.push(f);
                }
                Hit::Truncate(k) if at + n > *k => {
                    let _ = w.write_all(&f[..k - at]).await;
                    break 'link;
                }
                Hit::Insert(k, g) if *k == index => {
                    inserted = true;
                    out.push(g.clone());
                    out.push(f);
                }
                Hit::Repeat(i) if *i == index => {
                    out.push(f.clone());
                    out.push(f);
                }
                Hit::Drop(i) if *i == index => {}
                Hit::Swap(i, j) if *i != *j && *i == index => held = Some(f),
                Hit::Swap(i, j) if *i != *j && *j == index => {
                    out.push(f);
                    out.extend(held.take());
                }
                _ => out.push(f),
            }
            at += n;
            index += 1;
            for f in out {
                if w.write_all(&f).await.is_err() {
                    break 'link;
                }
            }
        }
        let n = r.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            // The sender is done. A frame still held, or a frame to insert
            // after the last one, goes out now.
            let mut tail: Vec<u8> = buf.split_off(0);
            if let Hit::Insert(_, g) = &hit {
                if !inserted {
                    tail.extend_from_slice(g);
                }
            }
            if let Some(f) = held.take() {
                tail.extend(f);
            }
            let _ = w.write_all(&tail).await;
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let _ = w.shutdown().await;
    flipped_items
}

/// How a damaged 0.3 session ended on the side that read the damage.
#[derive(Debug, Default)]
struct Ends {
    complete: u64,
    auth_failed: u64,
    malformed: u64,
    /// Handshake refusals a damaged HELLO can cause (no common version,
    /// sealing, band, unknown key).
    refused: u64,
    peer_error: u64,
    closed_or_guard: u64,
    /// Runs with a flipped bit in a tagged ITEM body.
    flipped_items: u64,
}

/// One two-way 0.3 session with `hit` applied to `dir`. Checks every
/// property of issue #589 and records how the reading side ended.
async fn damaged_auth_run(
    run: u64,
    cfgs: &Cfgs,
    up: &[OutItem],
    down: &[OutItem],
    dir: Dir,
    hit: Hit,
    ends: &mut Ends,
) {
    let (cd, rd) = (temp_dir("dmg3-c"), temp_dir("dmg3-r"));
    let (cs, rs) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
    let (caller_end, mid_a) = duplex(1 << 20);
    let (mid_b, resp_end) = duplex(1 << 20);
    let (ar, aw) = split(caller_end);
    let (ma_r, ma_w) = split(mid_a);
    let (mb_r, mb_w) = split(mid_b);
    let (br, bw) = split(resp_end);
    let what = format!("run {run}: {dir:?} {hit:?}");
    let (up_hit, down_hit) = match dir {
        Dir::Up => (hit, Hit::Flip(vec![])),
        Dir::Down => (Hit::Flip(vec![]), hit),
    };
    let session = async {
        tokio::join!(
            call_exchange(
                &cfgs.c,
                up,
                Some(Inbox::all(&cs)),
                LinkSignals::default(),
                ar,
                aw
            ),
            respond_exchange(
                &cfgs.r,
                Inbox::all(&rs),
                down,
                LinkSignals::default(),
                br,
                bw
            ),
            damage_relay(ma_r, mb_w, 2, up_hit),
            damage_relay(mb_r, ma_w, 1, down_hit),
        )
    };
    let (c, r, flip_up, flip_down) = tokio::time::timeout(CUT_BOUND * 400, session)
        .await
        .unwrap_or_else(|_| panic!("{what}: session did not end"));
    let c = c.expect("items accepted");

    // How the side that read the damage ended.
    let (end, flipped) = match dir {
        Dir::Up => (&r.end, flip_up),
        Dir::Down => (&c.end, flip_down),
    };
    match end {
        SessionEnd::Complete => ends.complete += 1,
        SessionEnd::SentError { code, .. } if *code == wire::ERR_AUTH_FAILED => {
            ends.auth_failed += 1
        }
        SessionEnd::SentError { code, .. } if *code == wire::ERR_MALFORMED => ends.malformed += 1,
        SessionEnd::SentError { code, .. }
            if [
                wire::ERR_NO_COMMON_VERSION,
                wire::ERR_SEALING_MISMATCH,
                wire::ERR_BAND_REFUSED,
                wire::ERR_UNKNOWN_PEER_KEY,
            ]
            .contains(code) =>
        {
            ends.refused += 1
        }
        SessionEnd::PeerError { .. } => ends.peer_error += 1,
        SessionEnd::LinkClosed { .. } | SessionEnd::GuardTimeout { .. } => {
            ends.closed_or_guard += 1
        }
        other => panic!("{what}: ended {other:?}"),
    }
    // A flipped bit in a tagged ITEM body is caught by its tag, before any
    // of it is stored.
    if !flipped.is_empty() {
        ends.flipped_items += 1;
        assert!(
            matches!(end, SessionEnd::SentError { code, .. } if *code == wire::ERR_AUTH_FAILED),
            "{what}: ITEM {flipped:?} with a flipped bit not refused: {end:?}"
        );
    }

    // No false custody: every Stored claim, given or received, is for an
    // item the claimant's store holds complete.
    for (ev, store) in r
        .custody_given
        .iter()
        .map(|e| (e, &rs))
        .chain(c.custody_given.iter().map(|e| (e, &cs)))
    {
        if ev.status == CustodyStatus::Stored {
            let fp = parse_hex_fp(&ev.fp).unwrap();
            assert!(store.is_complete(&fp), "{what}: custody given {ev:?}");
        }
    }
    for (i, s) in c.custody.iter().enumerate() {
        if *s == Some(CustodyStatus::Stored) {
            assert!(complete(&rs, &up[i]), "{what}: caller custody {i}");
        }
    }
    for (i, s) in r.outbound_custody.iter().enumerate() {
        if *s == Some(CustodyStatus::Stored) {
            assert!(complete(&cs, &down[i]), "{what}: responder custody {i}");
        }
    }
    // Neither store holds a complete item under a wrong fingerprint.
    for store in [&cs, &rs] {
        let (_, bad) = store.complete_items().unwrap();
        assert!(bad.is_empty(), "{what}: unverified complete file {bad:?}");
    }
    let _ = std::fs::remove_dir_all(&cd);
    let _ = std::fs::remove_dir_all(&rd);
}

/// Station #589 (gate AUTH-3, OCP-8): the damage of the 0.1/0.2 tests above
/// (flipped bits, truncation, inserted, repeated, dropped and swapped
/// frames), applied to each direction of authenticated 0.3 sessions. Each
/// run draws items and a damage against the shape of a clean session with
/// the same items, then runs a damaged one.
#[tokio::test(start_paused = true)]
async fn damaged_authenticated_sessions_end_without_false_custody() {
    let keys = temp_dir("dmg3-keys");
    let cfgs = Cfgs::v03(&keys);
    let mut rng = Rng(0x0CEA_11A1_5EED_0589);
    let mut ends = [Ends::default(), Ends::default()];
    for run in 0..RUNS {
        let up = items(&mut rng);
        let down = items(&mut rng);

        // The clean session's shape: stream length and frame count each way.
        let (cd, rd) = (temp_dir("dmg3-c0"), temp_dir("dmg3-r0"));
        let (cs, rs) = (ItemStore::open(&cd).unwrap(), ItemStore::open(&rd).unwrap());
        let clean = cut_session(&cfgs, &up, &down, &cs, &rs, None).await;
        assert_eq!(clean.c.version, Some((0, 3)), "run {run}");
        assert_eq!(clean.c.end, SessionEnd::Complete, "run {run}");
        let _ = std::fs::remove_dir_all(&cd);
        let _ = std::fs::remove_dir_all(&rd);
        let count = |b: &[u8], u: usize| {
            let fs = tagged_frames(b, u);
            assert_eq!(
                fs.last().map_or(0, |f| f.2),
                b.len(),
                "run {run}: stream ends mid-frame"
            );
            fs.len()
        };

        let (dir, stream, u, k) = if run % 2 == 0 {
            (Dir::Up, &clean.up, 2, 0)
        } else {
            (Dir::Down, &clean.down, 1, 1)
        };
        let hit = Hit::draw(&mut rng, stream.len(), count(stream, u));
        damaged_auth_run(run, &cfgs, &up, &down, dir, hit, &mut ends[k]).await;
    }
    // The damage was read: many sessions end on a failed tag, on each side,
    // and some flipped bits land in ITEM bodies.
    eprintln!("ends {ends:?}");
    for (side, e) in ["responder", "caller"].iter().zip(&ends) {
        assert!(e.auth_failed > RUNS / 2 / 3, "{side} reading damage: {e:?}");
    }
    let _ = std::fs::remove_dir_all(&keys);
}
