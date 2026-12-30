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
        .with_mailboxes(&self.mailboxes())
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
            rfc_message_id: None,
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
            rfc_message_id: None,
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

// ------------------------------------------------------------ delivery (#659)

impl Lab {
    fn mailboxes(&self) -> PathBuf {
        self.root.join("mailboxes")
    }

    fn evidence(&self) -> PathBuf {
        self.root.join("object-delivered.jsonl")
    }

    fn records(&self) -> Vec<serde_json::Value> {
        fs::read_to_string(self.evidence())
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// The files in `account`'s Maildir `sub` directory.
    fn maildir(&self, account: &str, sub: &str) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.mailboxes().join(account).join(sub))
            .map(|d| {
                d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    /// Hold a message with id byte `id` for `to` as object `fp`.
    fn held(&self, store: &ObjectStore, fp: &str, id: u8, to: &[&str]) -> Verified {
        let mut m = mail();
        m.inner.msg_id.random = [id; 16];
        m.inner.rfc_message_id = Some(format!("<m{id}@bddy>"));
        let v = store.verify(&self.seal("bddy", "kslw", &m)).unwrap();
        store.hold(fp, &v, &rcpts(to)).unwrap();
        v
    }
}

fn pass(lab: &Lab, store: &ObjectStore) -> Delivered {
    store.deliver(&lab.evidence(), &|_| true).unwrap()
}

#[test]
fn each_recipient_gets_the_message_once_and_a_record() {
    let lab = Lab::new();
    let store = lab.store();
    let v = lab.held(
        &store,
        "aa",
        1,
        &["clark@kslw.oceanmail.fyi", "Lois@kslw.oceanmail.fyi"],
    );
    let done = pass(&lab, &store);
    assert_eq!(done.written, 2);
    assert_eq!(done.finished, 1);
    assert_eq!(done.records["delivered"], 2);
    for account in ["clark", "lois"] {
        let new = lab.maildir(account, "new");
        assert_eq!(new.len(), 1, "{account}");
        assert!(new[0].starts_with("omail-aa-"));
        let path = lab.mailboxes().join(account).join("new").join(&new[0]);
        assert_eq!(fs::read(&path).unwrap(), MSG);
        assert!(lab.maildir(account, "tmp").is_empty());
        assert!(lab.mailboxes().join(account).join("cur").is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
        }
    }
    let recs = lab.records();
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0]["fp"], "aa");
    assert_eq!(recs[0]["msg_id"], v.msg_id);
    assert_eq!(recs[0]["message_id"], "<m1@bddy>");
    assert_eq!(recs[0]["rcpt"], "clark@kslw.oceanmail.fyi");
    assert_eq!(recs[0]["mailbox"], "clark");
    assert_eq!(recs[0]["outcome"], "delivered");
    assert!(recs[0]["at"].as_u64().unwrap() > 1_700_000_000);
    assert_eq!(recs[1]["mailbox"], "lois");
    // The held file is gone, so another pass does nothing.
    assert!(store.list().unwrap().is_empty());
    assert_eq!(pass(&lab, &store), Delivered::default());
    assert_eq!(lab.records().len(), 2);
}

/// AC 1: a crash at any step between two recipients, or between one's
/// mailbox write and its record, delivers neither twice nor zero times.
#[test]
fn a_crash_at_any_step_delivers_each_once() {
    let to = ["clark@kslw.oceanmail.fyi", "lois@kslw.oceanmail.fyi"];
    // Each step of the pass, in order: (step, how many times seen before).
    let steps = [
        (Step::InMailbox, 0),
        (Step::Recorded, 0),
        (Step::InMailbox, 1),
        (Step::Recorded, 1),
    ];
    for (at, nth) in steps {
        let lab = Lab::new();
        let store = lab.store();
        lab.held(&store, "aa", 1, &to);
        let mut seen = 0;
        let crashed = store.deliver_with(&lab.evidence(), &|_| true, &mut |s| {
            if s == at {
                seen += 1;
                if seen > nth {
                    return Err(io::Error::other("crash"));
                }
            }
            Ok(())
        });
        assert!(crashed.is_err(), "{at:?} {nth}");
        // A new process: a new store on the same directories.
        let store = lab.store();
        pass(&lab, &store);
        assert!(store.list().unwrap().is_empty(), "{at:?} {nth}");
        for account in ["clark", "lois"] {
            assert_eq!(
                lab.maildir(account, "new").len(),
                1,
                "{at:?} {nth} {account}"
            );
        }
        let recs = lab.records();
        assert_eq!(recs.len(), 2, "{at:?} {nth}: one record a recipient");
        assert!(recs.iter().all(|r| r["outcome"] == "delivered"));
    }
}

/// A message read before the pass after a crash has moved to `cur/` with
/// flags; it is not written again.
#[test]
fn a_message_a_reader_has_seen_is_not_written_again() {
    let lab = Lab::new();
    let store = lab.store();
    lab.held(&store, "aa", 1, &["clark@kslw.oceanmail.fyi"]);
    let crashed = store.deliver_with(&lab.evidence(), &|_| true, &mut |s| match s {
        Step::InMailbox => Err(io::Error::other("crash")),
        Step::Recorded => Ok(()),
    });
    assert!(crashed.is_err());
    assert!(
        lab.records().is_empty(),
        "no record claims more than happened"
    );
    let dir = lab.mailboxes().join("clark");
    let name = lab.maildir("clark", "new").remove(0);
    fs::rename(
        dir.join("new").join(&name),
        dir.join("cur").join(format!("{name}:2,S")),
    )
    .unwrap();
    let done = pass(&lab, &store);
    assert_eq!((done.written, done.records["delivered"]), (0, 1));
    assert!(lab.maildir("clark", "new").is_empty());
    assert_eq!(lab.maildir("clark", "cur").len(), 1);
}

/// The Wharf's copy of a message held after the first was delivered (so
/// `hold` no longer sees it) is a duplicate for the recipient who has it,
/// and delivered to one who does not.
#[test]
fn the_same_message_again_is_a_duplicate_for_who_has_it() {
    let lab = Lab::new();
    let store = lab.store();
    lab.held(&store, "aa", 1, &["clark@kslw.oceanmail.fyi"]);
    pass(&lab, &store);
    lab.held(
        &store,
        "bb",
        1,
        &["Clark@kslw.oceanmail.fyi", "lois@kslw.oceanmail.fyi"],
    );
    let done = pass(&lab, &store);
    assert_eq!(done.records["duplicate"], 1);
    assert_eq!(done.records["delivered"], 1);
    assert_eq!(lab.maildir("clark", "new").len(), 1);
    assert_eq!(lab.maildir("lois", "new").len(), 1);
    let recs = lab.records();
    assert_eq!(recs[1]["outcome"], "duplicate");
    assert_eq!(recs[1]["fp"], "bb");
    assert_eq!(recs[1]["of_fp"], "aa");
    assert!(recs[1].get("mailbox").is_none());
}

#[test]
fn only_a_ready_message_is_delivered() {
    let lab = Lab::new();
    let store = lab.store();
    lab.held(&store, "aa", 1, &["clark@kslw.oceanmail.fyi"]);
    lab.held(&store, "bb", 2, &["clark@kslw.oceanmail.fyi"]);
    let done = store.deliver(&lab.evidence(), &|fp| fp == "bb").unwrap();
    assert_eq!((done.written, done.finished), (1, 1));
    let left = store.list().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(read_held(&left[0]).unwrap().0.fp, "aa");
    assert!(store.deliver(&lab.evidence(), &|_| false).unwrap() == Delivered::default());
}

#[test]
fn a_recipient_goes_to_its_login() {
    let us = "kslw.oceanmail.fyi";
    assert_eq!(account("Bob+Sails@KSLW.oceanmail.fyi", us).unwrap(), "bob");
    assert_eq!(
        account("clark.kent@kslw.oceanmail.fyi", us).unwrap(),
        "clark.kent"
    );
    for bad in ["../x", ".hidden", "..", ".", "a/b", "", "+tag", "caf\u{e9}"] {
        assert!(
            account(&format!("{bad}@kslw.oceanmail.fyi"), us).is_err(),
            "{bad:?}"
        );
    }
    assert!(account("bob@bddy.oceanmail.fyi", us).is_err(), "not ours");

    let lab = Lab::new();
    let store = lab.store();
    lab.held(&store, "aa", 1, &["bob+sails@kslw.oceanmail.fyi"]);
    pass(&lab, &store);
    assert_eq!(lab.maildir("bob", "new").len(), 1);
    assert!(!lab.mailboxes().join("bob+sails").exists());
    let recs = lab.records();
    assert_eq!(recs[0]["mailbox"], "bob");
    assert_eq!(recs[0]["rcpt"], "bob+sails@kslw.oceanmail.fyi");
}

/// A recipient set aside is recorded once, keeps the held file, and is
/// tried again in every pass; the others are delivered meanwhile.
#[test]
fn a_recipient_with_no_mailbox_is_set_aside_and_tried_again() {
    let lab = Lab::new();
    let store = lab.store();
    lab.held(
        &store,
        "aa",
        1,
        &["..@kslw.oceanmail.fyi", "clark@kslw.oceanmail.fyi"],
    );
    let done = pass(&lab, &store);
    assert_eq!(done.records["set_aside"], 1);
    assert_eq!(done.records["delivered"], 1);
    assert_eq!(done.finished, 0);
    let recs = lab.records();
    assert_eq!(recs[0]["outcome"], "set_aside");
    assert_eq!(
        recs[0]["reason"],
        "no mailbox for \"..@kslw.oceanmail.fyi\""
    );
    assert!(recs[0].get("mailbox").is_none());
    assert_eq!(store.list().unwrap().len(), 1, "the held file stays");
    // Nothing new in the next pass: no second record, no second copy.
    assert_eq!(pass(&lab, &store), Delivered::default());
    assert_eq!(lab.records().len(), 2);
    assert_eq!(lab.maildir("clark", "new").len(), 1);
    assert!(fs::read_dir(lab.mailboxes()).unwrap().count() == 1);
}

/// A `set_aside` record does not end a recipient: one that can be delivered
/// now (an older Station set it aside) is, and then the held file goes.
#[test]
fn a_recipient_set_aside_before_is_delivered_when_it_can_be() {
    let lab = Lab::new();
    let store = lab.store();
    lab.held(&store, "aa", 1, &["clark@kslw.oceanmail.fyi"]);
    fs::write(
        lab.evidence(),
        "{\"fp\":\"aa\",\"rcpt\":\"clark@kslw.oceanmail.fyi\",\"outcome\":\"set_aside\",\"at\":1}\n",
    )
    .unwrap();
    let done = pass(&lab, &store);
    assert_eq!((done.records["delivered"], done.finished), (1, 1));
    assert_eq!(lab.maildir("clark", "new").len(), 1);
    assert!(store.list().unwrap().is_empty());
}

/// Every directory the store makes for a new Maildir is there, mode 0700,
/// whatever was missing (the parents' entries are synced as they are made).
#[test]
fn a_new_maildir_is_made_whole() {
    let lab = Lab::new();
    let store = lab
        .store()
        .with_mailboxes(&lab.root.join("deep/er/mailboxes"));
    lab.held(&store, "aa", 1, &["clark@kslw.oceanmail.fyi"]);
    store.deliver(&lab.evidence(), &|_| true).unwrap();
    let maildir = lab.root.join("deep/er/mailboxes/clark");
    for sub in ["tmp", "new", "cur"] {
        assert!(maildir.join(sub).is_dir(), "{sub}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&lab.root.join("deep")), 0o700);
        assert_eq!(mode(&maildir), 0o700);
    }
}

/// A torn last line (full disk) is ended before the next record, so only it
/// is lost; and a file held before #659 has no `rfc_message_id`.
#[test]
fn a_torn_line_and_an_old_held_file_are_read() {
    let lab = Lab::new();
    let store = lab.store();
    let v = lab.held(&store, "aa", 1, &["clark@kslw.oceanmail.fyi"]);
    let path = store.list().unwrap().remove(0);
    let (mut held, message) = read_held(&path).unwrap();
    held.rfc_message_id = None;
    let mut old = serde_json::to_vec(&held).unwrap();
    assert!(!String::from_utf8_lossy(&old).contains("rfc_message_id"));
    old.push(b'\n');
    old.extend_from_slice(&message);
    fs::write(&path, old).unwrap();
    fs::write(lab.evidence(), b"{\"fp\":\"zz\",\"rc").unwrap();
    pass(&lab, &store);
    let text = fs::read_to_string(lab.evidence()).unwrap();
    let rec: serde_json::Value = serde_json::from_str(text.lines().nth(1).unwrap()).unwrap();
    assert_eq!(rec["msg_id"], v.msg_id);
    assert_eq!(rec["outcome"], "delivered");
    assert!(rec.get("message_id").is_none());
}

/// Codex on #860: a file found from an earlier pass is named with the
/// directory it is in, `new/` or `cur/`, which the pass syncs before the
/// record (the earlier pass may have stopped between rename and sync).
#[test]
fn a_file_found_again_names_its_directory() {
    let lab = Lab::new();
    let maildir = lab.mailboxes().join("clark");
    assert_eq!(in_maildir(&maildir, "omail-aa-01").unwrap(), None);
    write_maildir(&maildir, "omail-aa-01", MSG).unwrap();
    assert_eq!(
        in_maildir(&maildir, "omail-aa-01").unwrap(),
        Some(maildir.join("new"))
    );
    fs::rename(
        maildir.join("new/omail-aa-01"),
        maildir.join("cur/omail-aa-01:2,S"),
    )
    .unwrap();
    assert_eq!(
        in_maildir(&maildir, "omail-aa-01").unwrap(),
        Some(maildir.join("cur"))
    );
    assert_eq!(
        in_maildir(&maildir, "omail-aa-0").unwrap(),
        None,
        "a prefix is not the file"
    );
}
