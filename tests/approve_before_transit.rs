//! #169 AC 7: approve before transit over a real in-process OCP session.
//!
//! The sending Station offers three items; the recipient Station's inbox
//! selects with [`ApprovalSelect`]. Only the approved item moves and gets
//! custody; the waiting and declined items get no custody record and stay
//! on offer. Once the waiting item is approved, a second session pulls it.

use oceanmail_station::delivery_approval::select::ApprovalSelect;
use oceanmail_station::delivery_approval::store;
use oceanmail_station::delivery_approval::{Notice, SizeLimits, WaitReason};
use oceanmail_station::ocp::session::{
    call_exchange, respond_exchange, CallerConfig, CallerReport, Inbox, LinkSignals, OutItem,
    ResponderConfig, ResponderReport, SessionEnd,
};
use oceanmail_station::ocp::store::ItemStore;
use oceanmail_station::ocp::wire::{fingerprint, CustodyStatus, OfferEntry};
use rusqlite::Connection;
use std::path::PathBuf;
use tokio::io::{duplex, split};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "oceanmail-approve-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn item(len: usize, seed: u8) -> OutItem {
    OutItem {
        data: (0..len)
            .map(|i| (i as u8).wrapping_mul(29).wrapping_add(seed))
            .collect(),
        band: 1,
        sealed: false,
    }
}

/// Sender calls the recipient and offers `items`; the recipient takes what
/// `select` wants.
async fn session(
    items: &[OutItem],
    inbox: &ItemStore,
    select: &ApprovalSelect,
) -> (CallerReport, ResponderReport) {
    let ccfg = CallerConfig::new("SENDER", 1, false);
    let rcfg = ResponderConfig::new("RECIPIENT", 1, false);
    let wants = |e: &OfferEntry| select.wants(e);
    let recipient_inbox = Inbox {
        store: inbox,
        select: &wants,
        admit: None,
        check: None,
    };
    let (a, b) = duplex(1 << 16);
    let (ar, aw) = split(a);
    let (br, bw) = split(b);
    let (c, r) = tokio::join!(
        call_exchange(&ccfg, items, None, LinkSignals::default(), ar, aw),
        respond_exchange(&rcfg, recipient_inbox, &[], LinkSignals::default(), br, bw)
    );
    (c.expect("items accepted"), r)
}

#[tokio::test]
async fn only_approved_items_cross_and_a_later_approval_is_pulled_next_session() {
    let dir = temp_dir("db");
    let db = dir.join("station.sqlite3");
    let inbox_dir = temp_dir("inbox");
    let inbox = ItemStore::open(&inbox_dir).unwrap();
    let mut conn = Connection::open(&db).unwrap();
    store::initialize(&conn).unwrap();

    let items = [item(700, 1), item(900, 2), item(500, 3)];
    let fps: Vec<_> = items.iter().map(|i| fingerprint(&i.data)).collect();
    let limits = SizeLimits::default();
    for (it, fp) in items.iter().zip(&fps) {
        let notice = Notice {
            sender: "skipper@other-boat.test".into(),
            message_bytes: it.data.len() as u64,
            attachment_bytes: vec![],
        };
        store::register(
            &mut conn,
            "ann",
            fp,
            &notice,
            &limits,
            WaitReason::Queued,
            100,
        )
        .unwrap();
    }
    store::user_approve(&mut conn, "ann", &fps[0], WaitReason::Queued, "ann", 101).unwrap();
    store::user_decline(&mut conn, "ann", &fps[2], "ann", 102).unwrap();

    let select = ApprovalSelect::new(Connection::open(&db).unwrap());
    let (c, r) = session(&items, &inbox, &select).await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(c.custody, vec![Some(CustodyStatus::Stored), None, None]);
    assert_eq!(r.declined, 2);
    assert_eq!(c.item_bytes_sent, 700);
    assert_eq!(r.custody_given.len(), 1);
    assert!(inbox.is_complete(&fps[0]));
    assert!(!inbox.is_complete(&fps[1]) && inbox.have(&fps[1]) == 0);
    assert!(!inbox.is_complete(&fps[2]) && inbox.have(&fps[2]) == 0);

    // The user approves the waiting item; the next session pulls only it.
    store::user_approve(&mut conn, "ann", &fps[1], WaitReason::Queued, "ann", 200).unwrap();
    let (c, r) = session(&items, &inbox, &select).await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(
        c.custody,
        vec![
            Some(CustodyStatus::Stored),
            Some(CustodyStatus::Stored),
            None
        ]
    );
    assert_eq!(c.item_bytes_sent, 900, "the first item is not sent again");
    assert_eq!(r.declined, 1);
    assert_eq!(inbox.read_complete(&fps[1]).unwrap(), items[1].data);
    assert!(!inbox.is_complete(&fps[2]));

    // Evidence for the declined item: notice, then declined, by the user.
    let trail = store::evidence(&conn, "ann", &fps[2]).unwrap();
    let states: Vec<_> = trail.iter().map(|e| e.to_state.as_str()).collect();
    assert_eq!(states, ["notice_received", "declined"]);
    assert_eq!(trail[1].actor.as_deref(), Some("ann"));

    drop(select);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&inbox_dir);
}

#[tokio::test]
async fn an_offer_at_another_size_is_not_wanted() {
    let dir = temp_dir("size");
    let db = dir.join("station.sqlite3");
    let inbox_dir = temp_dir("size-inbox");
    let inbox = ItemStore::open(&inbox_dir).unwrap();
    let mut conn = Connection::open(&db).unwrap();
    store::initialize(&conn).unwrap();
    let it = item(400, 9);
    let fp = fingerprint(&it.data);
    // The notice declared a smaller message than the bytes offered.
    let notice = Notice {
        sender: "skipper@other-boat.test".into(),
        message_bytes: 300,
        attachment_bytes: vec![],
    };
    store::register(
        &mut conn,
        "ann",
        &fp,
        &notice,
        &SizeLimits::default(),
        WaitReason::Queued,
        1,
    )
    .unwrap();
    store::user_approve(&mut conn, "ann", &fp, WaitReason::Queued, "ann", 2).unwrap();
    let select = ApprovalSelect::new(Connection::open(&db).unwrap());
    let (c, r) = session(std::slice::from_ref(&it), &inbox, &select).await;
    assert_eq!(c.custody, vec![None]);
    assert_eq!((r.declined, c.item_bytes_sent), (1, 0));
    drop(select);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&inbox_dir);
}
