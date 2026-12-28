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
    // Station #577: a valid version 1 item whose message is over
    // MAX_MAIL_BYTES. The cap bounds decompression only, so this parses and
    // the target accepts it. libFuzzer cuts a seed to its -max_len (1 MiB
    // unless set), so run this one whole: `./mail_item corpus/mail_item/v1-over-max`.
    let mut big = b"From: a@x.test\r\n\r\n".to_vec();
    big.resize(mail_item::MAX_MAIL_BYTES + 1, b'a');
    put(
        &dir,
        "v1-over-max",
        &mail_item::mail_item("a@x.test", &rcpts, &big),
    );
    // message_head (station #710): four bytes of cap, then an item. Each
    // version 1 and version 2 item above at the full cap, at a cap inside
    // its header, and at the exact header length; plus version 2 headers
    // whose empty line ends at the cap and one byte past it.
    let dir = corpus.join("mail_head");
    let head_len = msg.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let items = [
        ("v1", mail_item::mail_item("a@x.test", &rcpts, msg)),
        ("v2", v2.clone()),
        ("v2-truncated-xz", v2[..v2.len() - xz.len() / 2].to_vec()),
    ];
    let with_cap = |cap: usize, item: &[u8]| {
        let mut v = (cap as u32).to_le_bytes().to_vec();
        v.extend_from_slice(item);
        v
    };
    for (name, item) in &items {
        for (tag, cap) in [
            ("max", mail_item::MAX_HEAD_BYTES),
            ("short", 16),
            ("exact", head_len),
        ] {
            put(&dir, &format!("{name}-cap-{tag}"), &with_cap(cap, item));
        }
    }
    for (tag, len) in [("at-cap", 4096), ("past-cap", 4097)] {
        let mut m = vec![b'a'; len - 2];
        m.extend_from_slice(b"\n\nbody\n");
        let xz = mail_item::xz_compress(&m).unwrap();
        let item = mail_item::mail_item_with(mail_item::MAIL_MAGIC_XZ, "a@x.test", &rcpts, &xz);
        put(&dir, &format!("v2-header-{tag}"), &with_cap(4096, &item));
    }
    // Version 2 items whose envelope is bad and whose xz body is whole
    // (station #726): message_head must refuse them as parse_mail_item does.
    let bad_rcpt = vec!["b@y.test".to_string(), "not an address".to_string()];
    let bad_envelopes = [
        (
            "bad-rcpt",
            mail_item::mail_item_with(mail_item::MAIL_MAGIC_XZ, "a@x.test", &bad_rcpt, &xz),
        ),
        (
            "no-rcpt",
            mail_item::mail_item_with(mail_item::MAIL_MAGIC_XZ, "a@x.test", &[], &xz),
        ),
        (
            "bad-sender",
            mail_item::mail_item_with(mail_item::MAIL_MAGIC_XZ, "a b@x.test", &rcpts, &xz),
        ),
    ];
    for (name, item) in &bad_envelopes {
        put(
            &dir,
            &format!("v2-{name}"),
            &with_cap(mail_item::MAX_HEAD_BYTES, item),
        );
    }
    // OMail objects 0.1.0 (station #656): an Ordinary mail object with Cc,
    // an Internet recipient and a Message-ID; an Emergency one with no Cc
    // and no Message-ID; and one with several components.
    let dir = corpus.join("omail");
    {
        use oceanmail_ocp::omail::{
            encode, Address, Class, Component, Compression, MailInner, MailObject, MsgId, Outer,
        };
        let m = b"From: joe@bddy.oceanmail.fyi\r\nTo: clark@kslw.oceanmail.fyi\r\n\r\nHi.\r\n";
        let mut inner = MailInner {
            msg_id: MsgId {
                station: "bddy.oceanmail.fyi".into(),
                random: [7; 16],
            },
            created: 1_798_000_000,
            from: Address::Grid("joe@bddy.oceanmail.fyi".into()),
            to: Address::Grid("clark@kslw.oceanmail.fyi".into()),
            cc: vec![
                Address::Grid("frank@zz9.oceanmail.fyi".into()),
                Address::Internet("herman@example.com".into()),
            ],
            components: vec![Component {
                id: 0,
                media_type: "text/plain".into(),
                size: m.len() as u64,
            }],
            body: Vec::new(),
            compression: Compression::Xz,
            rfc_message_id: Some("<abc@bddy>".into()),
        };
        inner.set_message(m).unwrap();
        // Band 2 is always sealed (station #657): the plain target gets
        // Band 0 objects, and `omail_sealed` gets the same object sealed.
        let emergency = MailObject {
            outer: Outer {
                class: Class::Emergency,
                dest: "wharf.oceanmail.fyi".into(),
            },
            inner: inner.clone(),
        };
        put(&dir, "emergency-cc", &encode(&emergency).unwrap());
        let mut bare = emergency.clone();
        bare.inner.cc.clear();
        bare.inner.rfc_message_id = None;
        put(&dir, "emergency", &encode(&bare).unwrap());
        let mut parts = emergency.clone();
        parts.inner.components = (0..5)
            .map(|id| Component {
                id,
                media_type: "application/octet-stream".into(),
                size: 300_000 * id,
            })
            .collect();
        put(&dir, "components", &encode(&parts).unwrap());

        use oceanmail_ocp::seal::{seal, OpenKey, SignKey};
        use oceanmail_ocp_fuzz::{omail_open_secret, omail_sign_secret};
        let dir = corpus.join("omail_sealed");
        let me = OpenKey::from_secret_bytes(omail_open_secret()).recipient();
        let other = OpenKey::from_secret_bytes([3; 32]).recipient();
        let signer = SignKey::from_secret_bytes(omail_sign_secret());
        let mut ordinary = emergency;
        ordinary.outer.class = Class::Ordinary;
        put(&dir, "one-wrap", &seal(&ordinary, &signer, std::slice::from_ref(&me)).unwrap());
        put(&dir, "two-wraps", &seal(&ordinary, &signer, &[me.clone(), other.clone()]).unwrap());
        put(&dir, "not-ours", &seal(&ordinary, &signer, &[other]).unwrap());
        put(&dir, "components", &{
            let mut p = parts;
            p.outer.class = Class::Ordinary;
            seal(&p, &signer, &[me]).unwrap()
        });
    }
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
    // Shard sequences for the broadcast FEC receiver (station #383). Each
    // record is [ctl][len][frame]; see fuzz_targets/fec_shards.rs. The first
    // byte sets the receiver's partial-item limit.
    let dir = corpus.join("fec_shards");
    let vectors = fec_vectors();
    let v2 = &vectors["V2"];
    // A valid set from the #372 vectors: V2's 20 originals, in order.
    put(&dir, "v2-originals", &shard_records(3, 0, &v2[..20]));
    // V2's original 0 twice (a duplicate), a frame with a bad check (V4),
    // then the V3 repairs: rebuilt from one original and 19 repairs, and
    // the last repair finds the item done (rule 9).
    let mut mixed: Vec<Vec<u8>> = vec![v2[0].clone(), v2[0].clone()];
    mixed.push(vectors["V4-bad"][0].clone());
    mixed.extend(vectors["V3"].iter().cloned());
    put(
        &dir,
        "v2-repairs-dup-badcheck",
        &shard_records(3, 0, &mixed),
    );
    // V2 with V1 (one shard) in the middle, partial limit 1: V1 expires
    // V2's partial and completes, and V2 starts over.
    let mut two = Vec::new();
    for (i, f) in v2[..20].iter().enumerate() {
        two.push(f.clone());
        if i == 3 {
            two.push(vectors["V1"][0].clone());
        }
    }
    put(
        &dir,
        "v1-v2-interleaved-limit-1",
        &shard_records(0, 0, &two),
    );
    // V2's originals with frame 5 forged (V5, rule 8), then the V3
    // repairs, a second set of K that rebuilds it.
    let mut forged = v2[..20].to_vec();
    forged[5] = vectors["V5-forged"][0].clone();
    forged.extend(vectors["V3"].iter().cloned());
    put(
        &dir,
        "v2-forged-then-repairs",
        &shard_records(3, 0, &forged),
    );
    // A one-shard item's highest repair index (rule 5's limit): it sized
    // the decoder's work area (4.2 MB) until station #459, and is now past
    // the receiver's repair window and dropped. Then the last index inside
    // the window, the largest rebuild the receiver still does.
    let one = fec::Encoder::new(b"x", 36, fec::BROADCAST_ITEM_MAX_BAND0).unwrap();
    let hi = fec::repair_limit(1);
    put(
        &dir,
        "k1-highest-repair",
        &shard_records(0, 0, &one.repair_frames(hi - 1, hi).unwrap()),
    );
    let w = fec::repair_window(1, 36, fec::BROADCAST_ITEM_MAX_BAND0);
    put(
        &dir,
        "k1-last-in-window",
        &shard_records(0, 0, &one.repair_frames(w - 1, w).unwrap()),
    );
    // Truncated frames: V2 originals cut short, the last record too.
    let cut: Vec<Vec<u8>> = v2[..4]
        .iter()
        .map(|f| f[..41.min(f.len())].to_vec())
        .collect();
    let mut rec = shard_records(1, 0, &cut);
    rec.extend_from_slice(&[0, 54, 0xB1, 0x88]);
    put(&dir, "truncated", &rec);
    // T = 2 frames (rule 1's smallest shard), resealed by the target.
    let tiny: Vec<Vec<u8>> = (0..8u16)
        .map(|i| {
            let mut f = vec![0xB1, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0x40, 0];
            f.extend_from_slice(&i.to_be_bytes());
            f.extend_from_slice(&[i as u8, 0, 0, 0, 0, 0]);
            f
        })
        .collect();
    put(&dir, "t2-resealed", &shard_records(7, 1, &tiny));
    // Two partial items with a limit of 1: V2's first four originals, then
    // a T = 2 item, which must expire V2's partial.
    let mut two_partials = shard_records(0, 0, &v2[..4]);
    two_partials.extend_from_slice(&shard_records(0, 1, &tiny[..2])[1..]);
    put(&dir, "two-partials-limit-1", &two_partials);
    println!("seed corpus written to {}", corpus.display());
}

/// Records for the `fec_shards` target: a first byte for the partial-item
/// limit, then `[ctl][len][frame]` for each frame (`len` over 255 sets
/// `ctl` bit 2).
fn shard_records(limit: u8, ctl: u8, frames: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![limit];
    for f in frames {
        assert!(f.len() < 512, "a record carries at most 511 bytes");
        out.push(ctl | if f.len() > 255 { 4 } else { 0 });
        out.push((f.len() % 256) as u8);
        out.extend_from_slice(f);
    }
    out
}

/// The #372 test vectors' frames, by vector, from the committed file:
/// `frame` lines under "V2" and so on, `forged` and `bad` lines under
/// "V5-forged" and "V4-bad".
fn fec_vectors() -> std::collections::HashMap<String, Vec<Vec<u8>>> {
    let text = include_str!("../../tests/vectors/ocp-0.3-broadcast-fec.hex");
    let mut out: std::collections::HashMap<String, Vec<Vec<u8>>> = Default::default();
    let mut vector = "";
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("vector ") {
            vector = v.trim();
            continue;
        }
        let Some((kind, hex)) = line.split_once(' ') else {
            continue;
        };
        let group = match kind {
            "frame" => vector.to_string(),
            "forged" | "bad" => format!("{vector}-{kind}"),
            _ => continue,
        };
        let bytes = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        out.entry(group).or_default().push(bytes);
    }
    out
}
