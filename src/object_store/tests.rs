// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use crate::ocp::keydir::LabMode;
use crate::ocp::mail_item::MAX_MAIL_BYTES;
use crate::ocp::omail::{Class, Component, Compression, MailInner, MailObject, MsgId, Outer};
use std::sync::atomic::{AtomicU32, Ordering};

const MSG: &[u8] =
    b"From: joe@bddy.oceanmail.fyi\r\nTo: clark@kslw.oceanmail.fyi\r\n\r\nHello.\r\n";

/// Lab keys of `kslw` (us), `bddy` and `wharf` in one directory.
struct Lab {
    root: PathBuf,
}

impl Lab {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "oceanmail-objects-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let lab = Lab { root };
        for s in ["kslw", "bddy", "wharf"] {
            lab.keys(s);
        }
        lab
    }

    fn keys(&self, station: &str) -> OmailLabKeys {
        OmailLabKeys::open(&self.root.join("keys"), station, LabMode::Lab).unwrap()
    }

    fn store(&self) -> ObjectStore {
        ObjectStore::open(
            &self.root.join("objects"),
            "KSLW.oceanmail.fyi",
            self.keys("kslw"),
            Some("wharf".into()),
        )
        .unwrap()
    }

    fn seal(&self, signer: &str, to: &str, obj: &MailObject) -> Vec<u8> {
        let k = self.keys(signer);
        seal::seal(obj, k.sign_key(), &[k.recipient(to).unwrap()]).unwrap()
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn mail() -> MailObject {
    let mut inner = MailInner {
        msg_id: MsgId {
            station: "bddy.oceanmail.fyi".into(),
            random: [7; 16],
        },
        created: 1_798_000_000,
        from: Address::Grid("joe@bddy.oceanmail.fyi".into()),
        to: Address::Grid("clark@kslw.oceanmail.fyi".into()),
        cc: vec![
            Address::Grid("Clark@KSLW.oceanmail.fyi".into()),
            Address::Internet("herman@example.com".into()),
        ],
        components: vec![Component {
            id: 0,
            media_type: "text/plain".into(),
            size: MSG.len() as u64,
        }],
        body: Vec::new(),
        compression: Compression::Xz,
        rfc_message_id: None,
    };
    inner.set_message(MSG).unwrap();
    MailObject {
        outer: Outer {
            class: Class::Ordinary,
            dest: "kslw.oceanmail.fyi".into(),
        },
        inner,
    }
}

fn rcpts(r: &[&str]) -> Vec<String> {
    r.iter().map(|s| s.to_string()).collect()
}

#[test]
fn a_good_object_is_unpacked() {
    let lab = Lab::new();
    let item = lab.seal("bddy", "kslw", &mail());
    assert!(is_object(&item));
    assert!(!is_object(b"OCEANMAIL-MAIL 2\n"));
    assert!(!is_object(b""));
    let v = lab.store().verify(&item).unwrap();
    assert_eq!(
        v,
        Verified {
            msg_id: format!("{}@bddy.oceanmail.fyi", "07".repeat(16)),
            signer: "bddy".into(),
            created: 1_798_000_000,
            from: "joe@bddy.oceanmail.fyi".into(),
            // The Cc line repeats the To recipient in capitals.
            rcpts: rcpts(&["clark@kslw.oceanmail.fyi", "herman@example.com"]),
            message: MSG.to_vec(),
        }
    );
}

#[test]
fn each_refusal_has_its_own_reason() {
    let lab = Lab::new();
    let store = lab.store();
    let good = lab.seal("bddy", "kslw", &mail());
    let refused = |item: &[u8]| {
        let e = store.verify(item).unwrap_err();
        assert!(!e.retry());
        e
    };

    let mut version = good.clone();
    version[3] = 9; // [ [0, 1], ... ]: the minor version
    assert!(matches!(
        refused(&version),
        Refusal::Seal(SealError::Format(OmailError::UnknownVersion {
            major: 0,
            minor: 9
        }))
    ));

    let mut bent = good.clone();
    let at = bent
        .windows(4)
        .position(|w| w == b"kslw")
        .expect("dest is in the clear");
    bent[at] = b'x';
    assert_eq!(refused(&bent), Refusal::Seal(SealError::BadSignature));

    let mut other = mail();
    other.outer.dest = "zz9.oceanmail.fyi".into();
    let e = refused(&lab.seal("bddy", "kslw", &other));
    assert_eq!(e, Refusal::WrongDest("zz9.oceanmail.fyi".into()));
    assert_eq!(
        e.to_string(),
        "OMail object for zz9.oceanmail.fyi, not this Station"
    );

    assert_eq!(
        refused(&lab.seal("bddy", "wharf", &mail())),
        Refusal::Seal(SealError::NotSealedToUs)
    );

    // A Station whose key file is not in our directory.
    let stranger = Lab::new();
    let k = stranger.keys("bddy");
    let item = seal::seal(
        &mail(),
        k.sign_key(),
        &[lab.keys("kslw").open_key().recipient()],
    )
    .unwrap();
    assert!(matches!(
        refused(&item),
        Refusal::Seal(SealError::UnknownSigner(_))
    ));

    assert!(matches!(
        refused(&good[..good.len() - 1]),
        Refusal::Seal(SealError::Format(_))
    ));

    let mut broken = mail();
    broken.inner.body = b"not xz".to_vec();
    assert!(matches!(
        refused(&lab.seal("bddy", "kslw", &broken)),
        Refusal::Body(OmailError::BadBody(_))
    ));
}

#[test]
fn a_body_over_the_cap_is_refused() {
    use liblzma::stream::{Action, Check, Status, Stream};
    let lab = Lab::new();
    let big = vec![0u8; MAX_MAIL_BYTES + 1];
    let mut s = Stream::new_easy_encoder(0, Check::Crc64).unwrap();
    let mut xz = Vec::with_capacity(1 << 20);
    while s
        .process_vec(&big[s.total_in() as usize..], &mut xz, Action::Finish)
        .unwrap()
        != Status::StreamEnd
    {
        xz.reserve(xz.capacity());
    }
    let mut obj = mail();
    obj.inner.body = xz;
    assert_eq!(
        lab.store().verify(&lab.seal("bddy", "kslw", &obj)),
        Err(Refusal::Body(OmailError::BodyTooLarge(MAX_MAIL_BYTES)))
    );
    assert!(Refusal::Body(OmailError::NoMemory).retry());
}

#[test]
fn a_station_speaks_only_for_itself_and_the_wharf_for_anyone() {
    let lab = Lab::new();
    let store = lab.store();
    let field = |obj: &MailObject| match store.verify(&lab.seal("bddy", "kslw", obj)) {
        Err(Refusal::NotTheirs { signer, field, .. }) => {
            assert_eq!(signer, "bddy");
            field
        }
        x => panic!("{x:?}"),
    };

    let mut neighbour = mail();
    neighbour.inner.from = Address::Grid("ann@zz9.oceanmail.fyi".into());
    assert_eq!(field(&neighbour), "from");
    // The right name in another domain is another Station.
    let mut elsewhere = mail();
    elsewhere.inner.from = Address::Grid("joe@bddy.example.com".into());
    assert_eq!(field(&elsewhere), "from");
    let mut internet = mail();
    internet.inner.from = Address::Internet("joe@bddy.oceanmail.fyi".into());
    assert_eq!(field(&internet), "from");
    let mut id = mail();
    id.inner.msg_id.station = "zz9.oceanmail.fyi".into();
    assert_eq!(field(&id), "msg_id");

    let mut outside = mail();
    outside.inner.from = Address::Internet("ann@example.com".into());
    outside.inner.msg_id.station = "zz9.oceanmail.fyi".into();
    let v = store.verify(&lab.seal("wharf", "kslw", &outside)).unwrap();
    assert_eq!(
        (v.signer.as_str(), v.from.as_str()),
        ("wharf", "ann@example.com")
    );

    // With no Wharf named, a key called `wharf` is a Station like others.
    let plain = ObjectStore::open(
        &lab.root.join("objects"),
        "kslw.oceanmail.fyi",
        lab.keys("kslw"),
        None,
    )
    .unwrap();
    assert!(matches!(
        plain.verify(&lab.seal("wharf", "kslw", &outside)),
        Err(Refusal::NotTheirs { .. })
    ));
}

#[test]
fn a_message_is_held_once_for_each_recipient() {
    let lab = Lab::new();
    let store = lab.store();
    let v = store.verify(&lab.seal("bddy", "kslw", &mail())).unwrap();
    let clark = rcpts(&["clark@kslw.oceanmail.fyi"]);
    assert_eq!(
        store.hold("aa", &v, &clark).unwrap(),
        Outcome::Held(clark.clone())
    );
    // The same object again, as after a crash before the caller's marker.
    assert_eq!(
        store.hold("aa", &v, &clark).unwrap(),
        Outcome::Already(clark.clone())
    );
    // The Wharf's copy: another object, the same message.
    let shout = rcpts(&["Clark@kslw.oceanmail.fyi"]);
    assert_eq!(
        store.hold("bb", &v, &shout).unwrap(),
        Outcome::Duplicate(vec!["aa".into()])
    );
    // A Bcc copy for someone else aboard is not a duplicate for them.
    let both = rcpts(&["clark@kslw.oceanmail.fyi", "lois@kslw.oceanmail.fyi"]);
    assert_eq!(
        store.hold("cc", &v, &both).unwrap(),
        Outcome::Held(rcpts(&["lois@kslw.oceanmail.fyi"]))
    );
    assert_eq!(
        store.hold("dd", &v, &both).unwrap(),
        Outcome::Duplicate(vec!["aa".into(), "cc".into()])
    );

    let files = store.list().unwrap();
    assert_eq!(files.len(), 2);
    let (held, message) = read_held(&files[0]).unwrap();
    assert_eq!(message, MSG);
    assert_eq!(
        held,
        Held {
            fp: "aa".into(),
            msg_id: v.msg_id.clone(),
            signer: "bddy".into(),
            created: v.created,
            from: v.from.clone(),
            rcpts: clark.clone(),
        }
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&files[0]), 0o600);
        assert_eq!(mode(files[0].parent().unwrap()), 0o700);
    }

    // Another message is not touched by any of this.
    let mut second = mail();
    second.inner.msg_id.random = [8; 16];
    let second = store.verify(&lab.seal("bddy", "kslw", &second)).unwrap();
    assert_eq!(
        store.hold("ee", &second, &clark).unwrap(),
        Outcome::Held(clark)
    );
}

#[test]
fn an_unfinished_file_is_not_a_message() {
    let lab = Lab::new();
    let store = lab.store();
    let v = store.verify(&lab.seal("bddy", "kslw", &mail())).unwrap();
    fs::write(lab.root.join("objects/.new"), "half").unwrap();
    assert!(store.list().unwrap().is_empty());
    store.hold("aa", &v, &v.rcpts).unwrap();
    assert_eq!(read_held(&store.list().unwrap()[0]).unwrap().1, MSG);
    assert!(!lab.root.join("objects/.new").exists());
}

#[test]
fn the_keys_must_be_the_stations_own() {
    let lab = Lab::new();
    let e = ObjectStore::open(
        &lab.root.join("objects"),
        "kslw.oceanmail.fyi",
        lab.keys("bddy"),
        None,
    )
    .unwrap_err();
    assert!(e.contains("bddy"), "{e}");
}

#[test]
fn a_recipient_list_too_long_to_hold_is_refused() {
    let lab = Lab::new();
    let store = lab.store();
    let cc = |n: usize| -> Vec<Address> {
        (0..n)
            .map(|i| Address::Internet(format!("reader{i:06}@a-long-example-domain.example")))
            .collect()
    };
    // Just under the line: held, and read back whole.
    let mut obj = mail();
    obj.inner.cc = cc(20_000);
    let v = store.verify(&lab.seal("bddy", "kslw", &obj)).unwrap();
    assert!(
        header_len(&Held::new(&"0".repeat(64), &v, v.rcpts.clone())) <= MAX_HEADER_BYTES as usize
    );
    store.hold(&"ab".repeat(16), &v, &v.rcpts).unwrap();
    let (held, message) = read_held(&store.list().unwrap()[0]).unwrap();
    assert_eq!((held.rcpts, message), (v.rcpts, MSG.to_vec()));
    // Over it: refused, for good.
    obj.inner.cc = cc(30_000);
    let e = store.verify(&lab.seal("bddy", "kslw", &obj)).unwrap_err();
    assert!(matches!(e, Refusal::TooManyRecipients(n) if n > MAX_HEADER_BYTES as usize));
    assert!(!e.retry());
    assert!(e.to_string().contains("too many recipients"));
}
