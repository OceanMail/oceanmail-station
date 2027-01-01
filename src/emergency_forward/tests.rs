use super::*;

const S: Duration = Duration::from_secs(1);
const BOAT: Signer = Signer::Known([1; 8]);
const OTHER: Signer = Signer::Known([2; 8]);

fn id(n: u8) -> Fingerprint {
    [n; 16]
}

fn object(n: u8, signer: Signer, seq: u64, kind: Kind) -> Object {
    Object {
        id: id(n),
        emergency: vec![7],
        signer,
        seq,
        kind,
    }
}

fn hear(e: &mut Engine, at: At, o: Object) -> Vec<Action> {
    e.on(
        at,
        Event::Heard {
            object: o,
            from: Source::Sender,
        },
    )
}

fn engine() -> Engine {
    Engine::new(Policy::default(), 1)
}

/// Poll every second from `from` to `to`, with every pass over at once.
/// Gives the seconds at which a pass went out, and which message it was.
fn passes(
    e: &mut Engine,
    from: u64,
    to: u64,
    may: &mut dyn FnMut(Ask) -> bool,
) -> Vec<(u64, Fingerprint)> {
    let mut out = Vec::new();
    for t in from..to {
        for a in e.poll(S * t as u32, may) {
            if let Action::Forward { id, .. } = a {
                out.push((t, id));
                e.on(S * t as u32, Event::PassOver { id, sent: true });
            }
        }
    }
    out
}

fn yes(_: Ask) -> bool {
    true
}

fn no(_: Ask) -> bool {
    false
}

#[test]
fn a_repeat_starts_nothing_new() {
    let mut e = engine();
    let o = object(1, BOAT, 1, Kind::Report);
    assert_eq!(
        hear(&mut e, S, o.clone()),
        [Action::Notice {
            id: id(1),
            verified: true
        }]
    );
    assert_eq!(hear(&mut e, S * 2, o), []);
    assert_eq!(passes(&mut e, 2, 100, &mut yes).len(), 1);
}

#[test]
fn internet_or_best_reach_goes_first() {
    for seed in 0..50 {
        let due = |internet, best| {
            let mut e = Engine::new(Policy::default(), seed);
            e.on(Duration::ZERO, Event::Internet { up: internet });
            e.set_reach(best, 3);
            hear(&mut e, Duration::ZERO, object(1, BOAT, 1, Kind::Report));
            e.entries[&id(1)].due
        };
        assert!(due(true, false) < S);
        assert!(due(false, true) < S);
        let other = due(false, false);
        assert!(other > S * 5 && other < S * 21, "{other:?}");
    }
}

#[test]
fn many_stations_spread_over_more_slots() {
    let longest = |heard| {
        (0..300)
            .map(|seed| {
                let mut e = Engine::new(Policy::default(), seed);
                e.set_reach(false, heard);
                hear(&mut e, Duration::ZERO, object(1, BOAT, 1, Kind::Report));
                e.entries[&id(1)].due
            })
            .max()
            .unwrap()
    };
    assert!(longest(3) < S * 21);
    assert!(longest(40) > S * 150);
    assert!(longest(4000) < S * 194, "bounded");
}

#[test]
fn repeats_at_growing_intervals_until_a_receipt() {
    let mut e = engine();
    hear(&mut e, Duration::ZERO, object(1, BOAT, 1, Kind::Report));
    let t: Vec<u64> = passes(&mut e, 0, 5000, &mut yes)
        .iter()
        .map(|p| p.0)
        .collect();
    let gaps: Vec<u64> = t.windows(2).map(|w| w[1] - w[0]).collect();
    for (gap, want) in gaps.iter().zip([120, 300, 600, 1200, 1200]) {
        assert!((want..want + 60).contains(gap), "{gaps:?}");
    }
    assert!(gaps.len() >= 5, "{gaps:?}");

    // A receipt that isn't the Wharf's changes nothing; the Wharf's ends it.
    let receipt = |verified| Event::Receipt {
        id: id(1),
        verified,
    };
    assert_eq!(e.on(S * 5000, receipt(false)), []);
    assert_eq!(
        e.on(S * 5000, receipt(true)),
        [Action::Stopped {
            id: id(1),
            why: Stop::Receipt
        }]
    );
    assert_eq!(passes(&mut e, 5000, 9000, &mut yes), []);
}

#[test]
fn a_receipt_heard_before_the_message_counts() {
    let mut e = engine();
    e.on(
        S,
        Event::Receipt {
            id: id(1),
            verified: true,
        },
    );
    let a = hear(&mut e, S * 2, object(1, BOAT, 1, Kind::Report));
    assert!(a.contains(&Action::Stopped {
        id: id(1),
        why: Stop::Receipt
    }));
    assert_eq!(passes(&mut e, 2, 1000, &mut yes), []);
}

/// Another Station's forward holds and never cancels, and even one that
/// never ends can't hold a pass for longer than the limit.
#[test]
fn another_forward_holds_and_does_not_cancel() {
    let relay = Event::OnAir {
        id: id(1),
        from: Source::Relay,
    };
    let mut e = engine();
    hear(&mut e, Duration::ZERO, object(1, BOAT, 1, Kind::Report));
    e.on(S * 3, relay.clone());
    let first = passes(&mut e, 3, 200, &mut yes)[0].0;
    assert!((3 + 34..3 + 71).contains(&first), "{first}");

    let mut e = engine();
    hear(&mut e, Duration::ZERO, object(1, BOAT, 1, Kind::Report));
    let mut sent = None;
    for t in 1..2500u32 {
        e.on(S * t, relay.clone());
        if !passes(&mut e, t.into(), u64::from(t) + 1, &mut yes).is_empty() {
            sent = Some(t);
            break;
        }
    }
    assert!((1800..1825).contains(&sent.unwrap()), "{sent:?}");
}

/// Busy holds too, but not for traffic that goes on longer than a forward.
#[test]
fn a_busy_channel_holds_for_a_pass_and_not_for_a_session() {
    let first_pass = |busy_until: u32| {
        let mut e = engine();
        hear(&mut e, Duration::ZERO, object(1, BOAT, 1, Kind::Report));
        for t in 0..1000u32 {
            if t < busy_until {
                e.on(S * t, Event::Busy);
            }
            if !passes(&mut e, t.into(), u64::from(t) + 1, &mut yes).is_empty() {
                return t;
            }
        }
        panic!("never sent");
    };
    assert!((115..140).contains(&first_pass(115)));
    assert!((181..205).contains(&first_pass(1000)));
}

#[test]
fn a_window_brings_the_next_repeat_forward() {
    let mut e = engine();
    hear(&mut e, Duration::ZERO, object(1, BOAT, 1, Kind::Report));
    let before = e.entries[&id(1)].due;
    e.on(Duration::ZERO, Event::WindowStart);
    assert_eq!(
        e.entries[&id(1)].due,
        before,
        "the first pass is not for windows"
    );
    let first = passes(&mut e, 0, 30, &mut yes)[0].0;
    e.on(S * 40, Event::WindowStart);
    let second = passes(&mut e, 40, 100, &mut yes)[0].0;
    assert!(second < 40 + 60 && second < first + 120, "{second}");
}

/// The relay lock says no: the helm and the Wharf get it at once, a person
/// is asked once, and a tap lets it go soon after, with its repeats.
#[test]
fn a_refusal_waits_for_a_tap_and_only_the_radio_waits() {
    let mut e = engine();
    e.on(Duration::ZERO, Event::Internet { up: true });
    let a = hear(&mut e, S, object(1, BOAT, 1, Kind::Report));
    assert_eq!(
        a,
        [
            Action::Notice {
                id: id(1),
                verified: true
            },
            Action::HandOff {
                id: id(1),
                verified: true
            }
        ]
    );
    let ask = [Action::AskForTap {
        id: id(1),
        needs: Permission::RelayLock,
    }];
    assert_eq!(e.poll(S, &mut no), ask);
    assert_eq!(passes(&mut e, 1, 4000, &mut no), []);
    assert_eq!(e.poll(S * 4000, &mut no), [], "asked once");
    let t = passes(&mut e, 4000, 4300, &mut yes);
    assert!(t[0].0 <= 4002 && t.len() == 2, "{t:?}");
}

#[test]
fn a_receipt_cancels_what_waits_for_a_tap() {
    let mut e = engine();
    hear(&mut e, S, object(1, BOAT, 1, Kind::Report));
    e.poll(S, &mut no);
    e.on(
        S * 60,
        Event::Receipt {
            id: id(1),
            verified: true,
        },
    );
    assert_eq!(passes(&mut e, 60, 400, &mut yes), []);
}

/// Two boats' crews tap at about the same time: each waits a little at
/// random, and a forward heard meanwhile still holds.
#[test]
fn a_tap_during_another_forward_leaves_room_for_it() {
    let mut e = engine();
    hear(&mut e, S, object(1, BOAT, 1, Kind::Report));
    e.poll(S, &mut no);
    e.on(
        S * 5000,
        Event::OnAir {
            id: id(1),
            from: Source::Relay,
        },
    );
    let t = passes(&mut e, 5001, 5100, &mut yes)[0].0;
    assert!(t >= 5000 + 34, "{t}");
}

/// An unknown signer needs a tap for that message; the relay lock's answer
/// is never asked for. The other setting never uses the radio.
#[test]
fn an_unknown_signer_needs_its_own_tap() {
    let mut e = engine();
    e.on(Duration::ZERO, Event::Internet { up: true });
    let a = hear(&mut e, S, object(1, Signer::Unknown, 1, Kind::Report));
    assert!(a.contains(&Action::Notice {
        id: id(1),
        verified: false
    }));
    assert!(a.contains(&Action::HandOff {
        id: id(1),
        verified: false
    }));
    let mut unlocked = |a: Ask| a.needs == Permission::RelayLock;
    assert_eq!(passes(&mut e, 1, 3000, &mut unlocked), []);
    let mut tapped = |a: Ask| a.needs == Permission::TapForThisMessage && a.id == id(1);
    assert!(!passes(&mut e, 3000, 3100, &mut tapped).is_empty());

    let mut e = Engine::new(
        Policy {
            unknown_signer: UnknownSigner::NoRadio,
            ..Policy::default()
        },
        1,
    );
    let a = hear(&mut e, S, object(1, Signer::Unknown, 1, Kind::Report));
    assert_eq!(a.len(), 1, "still shown");
    assert_eq!(passes(&mut e, 1, 3000, &mut yes), []);
    hear(&mut e, S * 3000, object(2, BOAT, 1, Kind::Report));
    assert!(passes(&mut e, 3000, 3100, &mut yes)
        .iter()
        .all(|p| p.1 == id(2)));
}

#[test]
fn a_wrong_signature_is_dropped() {
    let mut e = engine();
    let a = hear(&mut e, S, object(1, Signer::Wrong, 1, Kind::Report));
    assert_eq!(a, [Action::Dropped { id: id(1) }]);
    assert_eq!(passes(&mut e, 1, 1000, &mut yes), []);
    // And it can't touch the good copy.
    hear(&mut e, S, object(1, BOAT, 1, Kind::Report));
    hear(&mut e, S, object(1, Signer::Wrong, 1, Kind::Cancel));
    assert_eq!(e.entries[&id(1)].object.signer, BOAT);
}

#[test]
fn a_key_that_arrives_later_makes_it_verified() {
    let mut e = engine();
    hear(&mut e, S, object(1, Signer::Unknown, 1, Kind::Report));
    let a = hear(&mut e, S * 9, object(1, BOAT, 1, Kind::Report));
    assert_eq!(
        a,
        [Action::Notice {
            id: id(1),
            verified: true
        }]
    );
    let mut lock = |a: Ask| a.needs == Permission::RelayLock;
    assert!(!passes(&mut e, 9, 200, &mut lock).is_empty());
    hear(&mut e, S * 200, object(1, Signer::Unknown, 1, Kind::Report));
    assert_eq!(e.entries[&id(1)].object.signer, BOAT);
}

fn stopped(a: &[Action], n: u8) -> bool {
    a.contains(&Action::Stopped {
        id: id(n),
        why: Stop::Handled,
    })
}

/// Each way an emergency ends stops what was heard before, still travels
/// itself, and a later message goes again.
#[test]
fn handled_stops_and_a_new_message_starts_again() {
    for (kind, by) in [
        (Kind::AuthoritiesContacted, OTHER),
        (Kind::AuthoritiesContacted, BOAT),
        (Kind::FalseAlarm, BOAT),
        (Kind::Cancel, BOAT),
    ] {
        let mut e = engine();
        hear(&mut e, S, object(1, BOAT, 1, Kind::Report));
        hear(&mut e, S, object(2, OTHER, 1, Kind::Responding));
        let a = hear(&mut e, S * 2, object(3, by, 5, kind));
        assert!(
            stopped(&a, 1) && stopped(&a, 2) && !stopped(&a, 3),
            "{kind:?} {a:?}"
        );
        let went = passes(&mut e, 2, 100, &mut yes);
        assert!(
            went.iter().all(|p| p.1 == id(3)) && !went.is_empty(),
            "{kind:?}"
        );
        hear(&mut e, S * 100, object(4, BOAT, 6, Kind::Report));
        assert!(passes(&mut e, 100, 200, &mut yes)
            .iter()
            .any(|p| p.1 == id(4)));
    }
}

#[test]
fn an_old_report_heard_after_the_cancel_stays_stopped() {
    let mut e = engine();
    hear(&mut e, S, object(3, BOAT, 5, Kind::Cancel));
    let a = hear(&mut e, S * 2, object(1, BOAT, 1, Kind::Report));
    assert!(stopped(&a, 1), "{a:?}");
}

/// Nobody else can call off a boat's emergency: not a stranger with a key
/// of its own, not one that reuses the id, not an unknown signer.
#[test]
fn only_the_boat_itself_can_cancel() {
    for (signer, kind) in [
        (OTHER, Kind::Cancel),
        (OTHER, Kind::FalseAlarm),
        (Signer::Unknown, Kind::Cancel),
        (Signer::Unknown, Kind::AuthoritiesContacted),
    ] {
        let mut e = engine();
        hear(&mut e, S, object(1, BOAT, 1, Kind::Report));
        hear(&mut e, S, object(5, OTHER, 1, Kind::Report));
        hear(&mut e, S, object(2, OTHER, 2, Kind::Responding));
        let a = hear(&mut e, S * 2, object(3, signer, 9, kind));
        assert!(!stopped(&a, 1) && !stopped(&a, 2), "{signer:?} {a:?}");
    }
    // Another emergency of the same boat goes on too.
    let mut e = engine();
    hear(&mut e, S, object(1, BOAT, 1, Kind::Report));
    let mut c = object(3, BOAT, 9, Kind::Cancel);
    c.emergency = vec![8];
    assert!(!stopped(&hear(&mut e, S, c), 1));
}

/// omail-object §12.4: with no report of the id heard, an end can't be
/// checked against the boat's key, so it ends nothing (Gaeta on PR 899).
#[test]
fn no_alert_heard_a_helpers_cancel_ends_nothing() {
    const THIRD: Signer = Signer::Known([3; 8]);
    let mut e = engine();
    hear(&mut e, S, object(2, OTHER, 1, Kind::Responding));
    let a = hear(&mut e, S * 2, object(3, THIRD, 9, Kind::Cancel));
    assert!(!stopped(&a, 2), "{a:?}");
}

/// ...and once the boat's report comes in, the boat's own end counts.
#[test]
fn an_end_heard_before_the_alert_counts_once_the_alert_comes() {
    let mut e = engine();
    hear(&mut e, S, object(2, OTHER, 1, Kind::Responding));
    let a = hear(&mut e, S * 2, object(3, BOAT, 9, Kind::Cancel));
    assert!(!stopped(&a, 2), "{a:?}");
    let a = hear(&mut e, S * 3, object(1, BOAT, 1, Kind::Report));
    assert!(stopped(&a, 1) && stopped(&a, 2), "{a:?}");
    // A stranger's report under the id does not count for the boat.
    let mut e = engine();
    hear(&mut e, S, object(2, OTHER, 1, Kind::Responding));
    hear(&mut e, S * 2, object(3, BOAT, 9, Kind::Cancel));
    let a = hear(&mut e, S * 3, object(5, OTHER, 1, Kind::Report));
    assert!(!stopped(&a, 2), "{a:?}");
}

#[test]
fn an_unsent_pass_is_tried_again_soon_and_not_counted() {
    let mut e = engine();
    hear(&mut e, Duration::ZERO, object(1, BOAT, 1, Kind::Report));
    let mut tries = 0;
    for t in 0..300u32 {
        for a in e.poll(S * t, &mut yes) {
            let Action::Forward { id, pass } = a else {
                panic!("{a:?}")
            };
            assert_eq!(pass, 1);
            tries += 1;
            e.on(S * t, Event::PassOver { id, sent: false });
        }
    }
    assert!((6..=15).contains(&tries), "{tries}");
}

#[test]
fn one_pass_at_a_time_and_a_lost_answer_does_not_block() {
    let mut e = engine();
    hear(
        &mut e,
        Duration::ZERO,
        object(1, Signer::Unknown, 1, Kind::Report),
    );
    hear(&mut e, Duration::ZERO, object(2, BOAT, 1, Kind::Report));
    let first = e.poll(S * 60, &mut yes);
    assert_eq!(first, [Action::Forward { id: id(2), pass: 1 }]);
    assert_eq!(e.poll(S * 61, &mut yes), []);
    assert_eq!(e.next_due(), Some(S * 660));
    assert_eq!(
        e.poll(S * 660, &mut yes),
        [Action::Forward { id: id(1), pass: 1 }]
    );
}

#[test]
fn the_hand_off_is_repeated_until_taken() {
    let mut e = engine();
    hear(&mut e, S, object(1, BOAT, 1, Kind::Report));
    let hand_off = [Action::HandOff {
        id: id(1),
        verified: true,
    }];
    let over = |taken| Event::HandedOff { id: id(1), taken };
    assert_eq!(e.on(S * 10, Event::Internet { up: true }), hand_off);
    e.on(S * 11, over(false));
    assert_eq!(e.poll(S * 12, &mut no).len(), 1, "only the ask");
    assert_eq!(e.poll(S * 71, &mut no), hand_off);
    e.on(S * 72, over(true));
    assert_eq!(e.poll(S * 500, &mut no), []);
    assert_eq!(e.entries[&id(1)].stopped, None, "only a receipt cancels");
}

#[test]
fn it_gives_up_and_remembers() {
    let p = Policy::default();
    let mut e = engine();
    let o = object(1, BOAT, 1, Kind::Report);
    hear(&mut e, Duration::ZERO, o.clone());
    let end = p.forward_for;
    assert_eq!(
        e.poll(end, &mut yes),
        [Action::Stopped {
            id: id(1),
            why: Stop::GaveUp
        }]
    );
    assert_eq!(hear(&mut e, end + S, o.clone()), [], "still remembered");
    e.poll(p.remember_for, &mut yes);
    assert_eq!(hear(&mut e, p.remember_for, o).len(), 1, "forgotten");
}

/// A flood from unknown signers fills only their own places.
#[test]
fn unknown_signers_cannot_push_out_known_ones() {
    let mut e = Engine::new(
        Policy {
            places: 3,
            ..Policy::default()
        },
        1,
    );
    hear(&mut e, S, object(1, BOAT, 1, Kind::Report));
    for n in 10..60 {
        hear(&mut e, S, object(n, Signer::Unknown, 1, Kind::Report));
        e.on(
            S,
            Event::Receipt {
                id: id(n + 100),
                verified: true,
            },
        );
    }
    assert!(e.entries.contains_key(&id(1)));
    assert_eq!(e.entries.len(), 4);
    assert_eq!(e.receipts.len(), 3);
}

/// Making room never drops the message whose pass is on the air: the
/// one-pass-at-a-time rule depends on it.
#[test]
fn making_room_keeps_the_pass_on_the_air() {
    let mut e = Engine::new(
        Policy {
            places: 1,
            ..Policy::default()
        },
        1,
    );
    e.on(Duration::ZERO, Event::Internet { up: true });
    hear(&mut e, Duration::ZERO, object(1, BOAT, 1, Kind::Report));
    let first: Vec<Action> = (0..10).flat_map(|t| e.poll(S * t, &mut yes)).collect();
    assert!(first.contains(&Action::Forward { id: id(1), pass: 1 }));

    // A second message from another boat comes in while that pass is out.
    let other = Object {
        emergency: vec![8],
        ..object(2, OTHER, 1, Kind::Report)
    };
    let heard = hear(&mut e, S * 10, other);
    assert!(!heard.iter().any(|a| matches!(a, Action::Stopped { .. })));
    let during: Vec<Action> = (10..60).flat_map(|t| e.poll(S * t, &mut yes)).collect();
    assert!(
        !during.iter().any(|a| matches!(a, Action::Forward { .. })),
        "a second pass while the first is on the air: {during:?}"
    );

    // Once the pass is over, the older message makes room as before.
    e.on(
        S * 60,
        Event::PassOver {
            id: id(1),
            sent: true,
        },
    );
    let next = hear(
        &mut e,
        S * 61,
        Object {
            emergency: vec![9],
            ..object(3, OTHER, 1, Kind::Report)
        },
    );
    assert!(next.contains(&Action::Stopped {
        id: id(1),
        why: Stop::NoRoom
    }));
    assert!(next.contains(&Action::Stopped {
        id: id(2),
        why: Stop::NoRoom
    }));
    assert_eq!(e.entries.len(), 1);
}

/// Following [`Engine::next_due`] alone misses nothing.
#[test]
fn next_due_is_when_something_happens() {
    let mut e = engine();
    assert_eq!(e.next_due(), None);
    hear(&mut e, Duration::ZERO, object(1, BOAT, 1, Kind::Report));
    let (mut sent, mut steps) = (0, 0);
    let mut last = Duration::ZERO;
    while let Some(t) = e.next_due() {
        assert!(t >= last, "{t:?} {last:?}");
        last = t;
        steps += 1;
        assert!(steps < 500, "no progress at {t:?}");
        for a in e.poll(t, &mut yes) {
            if let Action::Forward { id, .. } = a {
                sent += 1;
                e.on(t, Event::PassOver { id, sent: true });
            }
        }
    }
    assert!((60..80).contains(&sent), "{sent} in a day");
}

// --- The relay5.py cases -------------------------------------------------

/// One Station of the model. The sender says it once; the destination
/// answers each copy it gets with a receipt.
struct Net {
    engines: Vec<Engine>,
    /// `hears[a][b]`: a hears b.
    hears: Vec<Vec<bool>>,
    /// The relays the destination hears, and that hear its receipt.
    near_destination: Vec<bool>,
}

struct Outcome {
    delivered: Option<u32>,
    transmissions: usize,
}

/// Run the model in steps of 0.1 s. A pass takes `pass` tenths, a receipt
/// `receipt`. A receiver loses what overlaps with another signal it hears,
/// or with its own; a listener that gets a clean start reports the pass
/// from its first frame (3.8 s) on. `cancel_on_forward` is rule A.
// Stations are numbered: an index is both a listener and a sender.
#[allow(clippy::needless_range_loop)]
fn run(mut net: Net, pass: u32, receipt: u32, limit_s: u32, cancel_on_forward: bool) -> Outcome {
    const FRAME: u32 = 38;
    #[derive(Clone)]
    struct Tx {
        from: usize,
        start: u32,
        end: u32,
        /// Per receiver: still clean.
        clean: Vec<bool>,
    }
    let n = net.engines.len();
    let destination = n; // its index as a receiver and a sender
    let links = |to: usize, from: usize, net: &Net| match (to == destination, from == destination) {
        (true, true) => false,
        (true, false) => net.near_destination[from],
        (false, true) => net.near_destination[to],
        (false, false) => net.hears[to][from],
    };
    let at = |t: u32| Duration::from_millis(u64::from(t) * 100);
    let o = object(1, BOAT, 1, Kind::Report);
    for e in &mut net.engines {
        hear(e, Duration::ZERO, o.clone());
    }
    let mut air: Vec<Tx> = Vec::new();
    let mut delivered = None;
    let mut answer: Option<u32> = None;
    let mut transmissions = 0;
    let mut cancelled = vec![false; n];
    for t in 1..limit_s * 10 {
        if delivered.is_some_and(|d| t > d + 3000) {
            break; // long enough to see who still transmits
        }
        // Ends first, then starts.
        let (over, still): (Vec<Tx>, Vec<Tx>) = air.into_iter().partition(|x| x.end <= t);
        air = still;
        for x in over {
            for to in 0..=n {
                if !x.clean[to] {
                    continue;
                }
                if to == destination {
                    delivered.get_or_insert(t);
                    answer = Some(t + 8);
                } else if x.from == destination {
                    net.engines[to].on(
                        at(t),
                        Event::Receipt {
                            id: id(1),
                            verified: true,
                        },
                    );
                } else {
                    cancelled[to] |= cancel_on_forward;
                    net.engines[to].on(
                        at(t),
                        Event::Heard {
                            object: o.clone(),
                            from: Source::Relay,
                        },
                    );
                }
            }
            if x.from != destination {
                net.engines[x.from].on(
                    at(t),
                    Event::PassOver {
                        id: id(1),
                        sent: true,
                    },
                );
            }
        }
        for x in &air {
            if t > x.start && (t - x.start) % 10 == 0 {
                for to in 0..n {
                    if to != x.from && links(to, x.from, &net) {
                        net.engines[to].on(at(t), Event::Busy);
                    }
                }
            }
            if x.from == destination || t <= x.start || (t - x.start) % FRAME != 0 {
                continue;
            }
            for to in 0..n {
                if x.clean[to] {
                    cancelled[to] |= cancel_on_forward;
                    net.engines[to].on(
                        at(t),
                        Event::OnAir {
                            id: id(1),
                            from: Source::Relay,
                        },
                    );
                }
            }
        }
        let mut starts = Vec::new();
        for (i, e) in net.engines.iter_mut().enumerate() {
            let may = !cancelled[i];
            for a in e.poll(at(t), &mut |_| may) {
                if matches!(a, Action::Forward { .. }) {
                    starts.push((i, pass));
                }
            }
        }
        if answer == Some(t) {
            answer = None;
            starts.push((destination, receipt));
        }
        for (from, length) in starts {
            transmissions += 1;
            let mut clean: Vec<bool> = (0..=n)
                .map(|to| to != from && links(to, from, &net))
                .collect();
            for x in &mut air {
                for to in 0..=n {
                    let both = links(to, from, &net) && links(to, x.from, &net);
                    if both || to == from || to == x.from {
                        x.clean[to] = false;
                        clean[to] = false;
                    }
                }
            }
            air.push(Tx {
                from,
                start: t,
                end: t + length,
                clean,
            });
        }
    }
    Outcome {
        delivered,
        transmissions,
    }
}

/// R1, R2 and R3 of `relay5.py`: R3 wrongly believes it has the best reach,
/// so it goes first, and it can't reach the destination.
fn relay5(seed: u64, relays_hear_each_other: bool) -> Net {
    let mut engines: Vec<Engine> = (0..3)
        .map(|i| Engine::new(Policy::default(), seed * 1000 + i))
        .collect();
    engines[2].set_reach(true, 3);
    let hears = if relays_hear_each_other {
        vec![
            vec![false, true, true],
            vec![true, false, true],
            vec![true, true, false],
        ]
    } else {
        // R1 and R3 only.
        vec![
            vec![false, false, true],
            vec![false, false, false],
            vec![true, false, false],
        ]
    };
    Net {
        engines,
        hears,
        near_destination: vec![true, true, false],
    }
}

/// Rule B delivers in every `relay5.py` case, with its one-frame message
/// and with a whole FEC pass (115 s). Rule A in the same model loses it
/// when the relays hear each other, as the simulator did.
#[test]
fn relay5_rule_b_always_delivers() {
    for hear in [true, false] {
        for seed in 0..100 {
            for (pass, receipt) in [(38, 38), (1150, 250)] {
                let r = run(relay5(seed, hear), pass, receipt, 3600, false);
                let at = r
                    .delivered
                    .unwrap_or_else(|| panic!("lost: hear={hear} seed={seed} pass={pass}"));
                assert!(at < 30 * 600, "hear={hear} seed={seed} pass={pass}: {at}");
                assert!(r.transmissions < 20, "{}", r.transmissions);
            }
        }
    }
    let lost = (0..20)
        .filter(|s| {
            run(relay5(*s, true), 38, 38, 3600, true)
                .delivered
                .is_none()
        })
        .count();
    assert_eq!(lost, 20, "the model shows what rule A does wrong");
}

/// Forty Stations that all hear each other (ADR-030 decision 14): it gets
/// through, with few of them transmitting.
#[test]
fn forty_stations_do_not_storm() {
    let (mut worst, mut total) = (0, 0);
    for seed in 0..20u64 {
        let mut engines: Vec<Engine> = (0..40)
            .map(|i| Engine::new(Policy::default(), seed * 1000 + i))
            .collect();
        for e in &mut engines {
            e.set_reach(false, 40);
        }
        let net = Net {
            engines,
            hears: (0..40).map(|a| (0..40).map(|b| a != b).collect()).collect(),
            near_destination: vec![true; 40],
        };
        let r = run(net, 1150, 250, 1800, false);
        assert!(r.delivered.is_some(), "seed {seed}");
        worst = worst.max(r.transmissions);
        total += r.transmissions;
    }
    assert!(
        worst <= 10 && total <= 20 * 5,
        "{worst} transmissions at worst, {total} in 20 runs"
    );
}
