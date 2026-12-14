// SPDX-License-Identifier: AGPL-3.0-only
//! Write the seed corpus for every fuzz target into `corpus/<target>/`
//! (station #119, AC 2). Seeds come from the same encoders and the same
//! caller/responder sessions the unit tests use: each session runs over an
//! in-memory pipe, and the bytes each side sent become the other side's
//! seed. Run from `ocp/fuzz`: `cargo run --example seeds`.

use oceanmail_ocp::session::{
    call_exchange, respond_exchange, CallerConfig, Inbox, LinkSignals, OutItem, ResponderConfig,
};
use oceanmail_ocp::store::ItemStore;
use oceanmail_ocp::wire::{self, CustodyStatus, Hello, OfferEntry, Range, WantEntry};
use oceanmail_ocp::{fec, mail_item};
use oceanmail_ocp_fuzz::body_of;
use std::{
    fs, io,
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tokio::io::{duplex, split, AsyncWrite};

/// Forward writes to `inner` and keep a copy of every byte written.
struct Tee<W> {
    inner: W,
    seen: Arc<Mutex<Vec<u8>>>,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for Tee<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = r {
            self.seen.lock().unwrap().extend_from_slice(&buf[..n]);
        }
        r
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

fn item(len: usize, seed: u8) -> OutItem {
    OutItem {
        data: (0..len)
            .map(|i| (i as u8).wrapping_mul(31) ^ seed)
            .collect(),
        band: 1,
        sealed: false,
    }
}

/// Run one caller/responder session; return (caller's bytes, responder's
/// bytes).
async fn session(
    ccfg: &CallerConfig,
    items: &[OutItem],
    rcfg: &ResponderConfig,
    back: &[OutItem],
    tag: &str,
) -> (Vec<u8>, Vec<u8>) {
    let base = std::env::temp_dir().join(format!("ocp-seeds-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let rstore = ItemStore::open(base.join("r")).unwrap();
    let cstore = ItemStore::open(base.join("c")).unwrap();
    let (a, b) = duplex(1 << 16);
    let (ar, aw) = split(a);
    let (br, bw) = split(b);
    let from_caller = Arc::new(Mutex::new(Vec::new()));
    let from_responder = Arc::new(Mutex::new(Vec::new()));
    let aw = Tee {
        inner: aw,
        seen: from_caller.clone(),
    };
    let bw = Tee {
        inner: bw,
        seen: from_responder.clone(),
    };
    let (c, _r) = tokio::join!(
        call_exchange(
            ccfg,
            items,
            Some(Inbox::all(&cstore)),
            LinkSignals::default(),
            ar,
            aw
        ),
        respond_exchange(
            rcfg,
            Inbox::all(&rstore),
            back,
            LinkSignals::default(),
            br,
            bw
        ),
    );
    c.unwrap();
    let _ = fs::remove_dir_all(&base);
    let c = from_caller.lock().unwrap().clone();
    let r = from_responder.lock().unwrap().clone();
    (c, r)
}

fn put(dir: &Path, name: &str, bytes: &[u8]) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join(name), bytes).unwrap();
}

fn main() {
    let corpus = Path::new("corpus");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();

    // Sessions, as in the unit tests: 0.2 two-way, 0.1 one-way, a
    // multi-chunk item, and an empty item.
    let items = vec![item(0, 1), item(5, 2), item(20_000, 3)];
    let back = vec![item(7, 4)];
    let mut v01 = CallerConfig::new("N0", 1, false);
    v01.versions = vec![wire::V0_1];
    let cases = [
        (
            "v02-two-way",
            CallerConfig::new("N0", 1, false),
            items.clone(),
            back.clone(),
        ),
        (
            "v02-one-way",
            CallerConfig::new("N0", 1, false),
            items.clone(),
            vec![],
        ),
        ("v01", v01, items.clone(), vec![]),
        (
            "v02-empty",
            CallerConfig::new("N0", 1, false),
            vec![],
            back.clone(),
        ),
    ];
    for (tag, ccfg, items, back) in cases {
        let rcfg = ResponderConfig::new("N1", 1, false);
        let (c, r) = rt.block_on(session(&ccfg, &items, &rcfg, &back, tag));
        put(&corpus.join("responder"), tag, &c);
        put(&corpus.join("caller"), tag, &r);
        put(&corpus.join("frame"), &format!("{tag}-caller"), &c);
        put(&corpus.join("frame"), &format!("{tag}-responder"), &r);
    }

    // Message bodies, as the wire unit tests build them.
    let hello = Hello {
        versions: wire::SUPPORTED_VERSIONS.to_vec(),
        caps: vec![1, 300],
        station: "N1".into(),
        band: 2,
        sealing: true,
    };
    put(&corpus.join("hello"), "v01-v02", body_of(&hello.encode()));
    // 0.3 (station #310): key id, ephemeral and handshake tag after `sealing`.
    let hashed = wire::HelloAuth::hashed(&hello, "lab-0123456789abcdef");
    let v03 = wire::HelloAuth::encode(
        &hashed,
        &[0x42; wire::EPHEMERAL_LEN],
        &[0x17; wire::TAG_LEN],
    );
    put(&corpus.join("hello"), "v03-auth", body_of(&v03));
    let offer = [
        OfferEntry {
            fp: wire::fingerprint(b"a"),
            size: 1,
            band: 1,
            flags: 0,
        },
        OfferEntry {
            fp: wire::fingerprint(b"sealed"),
            size: 6,
            band: 2,
            flags: wire::FLAG_SEALED,
        },
    ];
    put(
        &corpus.join("offer"),
        "two",
        body_of(&wire::encode_offer(&offer)),
    );
    put(
        &corpus.join("offer"),
        "none",
        body_of(&wire::encode_offer(&[])),
    );
    let want = [
        WantEntry {
            index: 0,
            ranges: vec![],
        },
        WantEntry {
            index: 3,
            ranges: vec![
                Range {
                    start: 0,
                    length: 10,
                },
                Range {
                    start: 100,
                    length: 1 << 20,
                },
            ],
        },
    ];
    put(
        &corpus.join("want"),
        "two",
        body_of(&wire::encode_want(&want)),
    );
    let custody = [
        (0, CustodyStatus::Stored),
        (1, CustodyStatus::Mismatch),
        (2, CustodyStatus::Refused),
    ];
    put(
        &corpus.join("custody"),
        "three",
        body_of(&wire::encode_custody(&custody)),
    );
    // 0.3 (station #335): a two-way session with lab link keys. The caller's
    // bytes seed responder case 0 whole and case 1 after its first flight
    // (HELLO and OFFER, both untagged); the responder's bytes seed caller
    // case 2. Both HELLO bodies seed `auth_hello`.
    let (ccfg, rcfg) = oceanmail_ocp_fuzz::auth_configs();
    let (c, r) = rt.block_on(session(&ccfg, &items, &rcfg, &back, "v03"));
    let auth = corpus.join("auth_session");
    put(&auth, "v03-responder", &[&[0u8][..], &c].concat());
    let (first, _) = rt.block_on(oceanmail_ocp_fuzz::frames(&c));
    let flight: usize = first
        .iter()
        .take(2)
        .map(|(_, body)| wire::frame(0, body).len())
        .sum();
    put(&auth, "v03-tagged", &[&[1u8][..], &c[flight..]].concat());
    put(&auth, "v03-caller", &[&[2u8][..], &r].concat());
    put(&corpus.join("frame"), "v03-caller", &c);
    let (rf, _) = rt.block_on(oceanmail_ocp_fuzz::frames(&r));
    put(&corpus.join("auth_hello"), "v03-caller-hello", &first[0].1);
    put(&corpus.join("auth_hello"), "v03-responder-hello", &rf[0].1);
    put(&corpus.join("auth_hello"), "v03-fixed", body_of(&v03));
    // Mail items (station #334): version 1, version 2 (xz), a null sender,
    // a truncated xz body, and a small version 2 item whose message is over
    // MAX_MAIL_BYTES (a decompression bomb the parser must refuse).
    let rcpts = vec!["b@y.test".to_string(), "c@y.test".to_string()];
    let msg = b"From: a@x.test\r\nTo: b@y.test\r\nSubject: seed\r\n\r\nHello, hello, hello.\r\n";
    let dir = corpus.join("mail_item");
    put(&dir, "v1", &mail_item::mail_item("a@x.test", &rcpts, msg));
    put(
        &dir,
        "v1-null-sender",
        &mail_item::mail_item("", &rcpts, msg),
    );
    let xz = mail_item::xz_compress(msg).unwrap();
    let v2 = mail_item::mail_item_with(mail_item::MAIL_MAGIC_XZ, "a@x.test", &rcpts, &xz);
    put(&dir, "v2", &v2);
    put(&dir, "v2-truncated-xz", &v2[..v2.len() - xz.len() / 2]);
    let bomb = mail_item::xz_compress(&vec![b'a'; mail_item::MAX_MAIL_BYTES + 1]).unwrap();
    put(
        &dir,
        "v2-bomb",
        &mail_item::mail_item_with(mail_item::MAIL_MAGIC_XZ, "a@x.test", &rcpts, &bomb),
    );
    // Broadcast FEC shard frames (station #372): an original and a repair
    // frame at T = 36 (DATAC4), a one-shard item, the last (padded)
    // original, a DATAC3 frame, and a frame whose check is wrong.
    let dir = corpus.join("fec_frame");
    let data: Vec<u8> = (0..700)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(2))
        .collect();
    let enc = fec::Encoder::new(&data, 36, fec::BROADCAST_ITEM_MAX_BAND0).unwrap();
    put(&dir, "datac4-original-0", &enc.original_frame(0));
    put(
        &dir,
        "datac4-original-last",
        &enc.original_frame(enc.k() - 1),
    );
    put(
        &dir,
        "datac4-repair-3",
        &enc.repair_frames(3, 4).unwrap()[0],
    );
    let one = fec::Encoder::new(b"x", 36, fec::BROADCAST_ITEM_MAX_BAND0).unwrap();
    put(&dir, "k1-original", &one.original_frame(0));
    let c3 = fec::Encoder::new(&data, 108, fec::BROADCAST_ITEM_MAX_BAND0).unwrap();
    put(&dir, "datac3-repair-0", &c3.repair_frames(0, 1).unwrap()[0]);
    let mut bad = enc.original_frame(1);
    bad[20] ^= 1;
    put(&dir, "bad-check", &bad);
    println!("seed corpus written to {}", corpus.display());
}
