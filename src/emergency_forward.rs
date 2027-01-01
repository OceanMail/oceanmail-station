//! Emergency forwarding: when this Station repeats an Emergency message it
//! heard (station #842, slice E6 of #823; ADR-030 decisions 12 to 14,
//! ADR-031).
//!
//! This is the decision half only. It reads no clock, keys no radio and
//! does no I/O: events go in ([`Engine::on`], [`Engine::poll`]), actions
//! come out. Nothing in the daemon calls it yet.
//!
//! **The rules**
//!
//! - A message is known by its fingerprint. Hearing it again starts nothing.
//! - Before its first forward a Station waits a random time, shorter with
//!   Internet or the best reach, and spread wider the more Stations it
//!   hears, so that many of them don't transmit at once.
//! - Hearing another Station forward only **holds** this one's copy. It
//!   goes out after all if no receipt follows. **Only a receipt cancels**
//!   (rule B: 24 of 24 delivered in `lab/s0-sim/grid/relay5.py`; cancelling
//!   on another's forward, rule A, lost the message when that relay could
//!   not reach the destination).
//! - Without a receipt it repeats after 2, 5, 10 and then every 20 minutes,
//!   and at the start of the next rendezvous window.
//! - It stops when the emergency is handled: a person contacted the
//!   authorities, or the boat itself sent a false alarm or a cancel. The
//!   message that says so is itself still forwarded, and a later message
//!   about the same emergency is forwarded again.
//! - The helm notice and the hand-off to the Wharf over the Internet never
//!   wait for anything.
//!
//! **May it go by radio?** The engine has no setting of its own for that.
//! Before every pass it asks the caller ([`Ask`]): for a signer it knows,
//! the relay lock's one answer ([`Permission::RelayLock`]); for an unknown
//! signer, only whether a person tapped for that very message
//! ([`Permission::TapForThisMessage`]), which an Attended setting, a timed
//! tap or a lifted lock doesn't cover (ADR-031 decision 8).
//!
//! **What an unknown or wrong signature can do.** A wrong signature for a
//! known key is dropped. A message from an unknown signer never stops a
//! forward, whatever it says, and can't push out messages from known
//! signers: each kind has its own places.
//!
//! **Limits.** The engine keeps its state in memory; after a restart the
//! Station starts again from what it then hears. It does not pass receipts
//! on, and it has no limit on how far a message travels (open in ADR-030).
//! The tests are a model of the radio channel, not Mercury: UNIT evidence.

use oceanmail_ocp::seal::KeyId;
use oceanmail_ocp::wire::Fingerprint;
use std::collections::BTreeMap;
use std::time::Duration;

/// Time since a start the caller chose, from a clock that never steps back.
pub type At = Duration;

/// The sender's own id for one emergency, the same in all its messages.
/// Ids of different signers are never mixed up: see [`Object::signer`].
pub type EmergencyId = Vec<u8>;

/// Who signed a message, as far as this Station can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signer {
    /// The signature checks out against a key this Station holds.
    Known(KeyId),
    /// The key is not one this Station holds, so nothing in the message is
    /// proven.
    Unknown,
    /// The key is known and the signature is wrong.
    Wrong,
}

/// What a message says, as far as forwarding cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// From the boat in trouble: the first message, and its updates.
    Report,
    /// From anyone: "I am responding".
    Responding,
    /// From anyone: a person has contacted the authorities. Handled.
    AuthoritiesContacted,
    /// From the boat in trouble. Handled.
    FalseAlarm,
    /// From the boat in trouble. Handled.
    Cancel,
    /// A kind this version doesn't know. Forwarded like the others.
    Other,
}

impl Kind {
    /// Kinds only the boat in trouble can send about its own emergency.
    fn is_the_boats(self) -> bool {
        matches!(self, Kind::Report | Kind::FalseAlarm | Kind::Cancel)
    }

    fn ends_it(self) -> bool {
        matches!(
            self,
            Kind::AuthoritiesContacted | Kind::FalseAlarm | Kind::Cancel
        )
    }
}

/// One rebuilt Emergency message, its signature already checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Object {
    pub id: Fingerprint,
    pub emergency: EmergencyId,
    pub signer: Signer,
    /// The signer's own count of its messages about this emergency.
    pub seq: u64,
    pub kind: Kind,
}

/// Whose transmission it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The Station that signed it, or the caller can't tell.
    Sender,
    /// Another Station, forwarding it.
    Relay,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A whole message was rebuilt from the air. Also for a repeat.
    Heard { object: Object, from: Source },
    /// Part of a message this Station already has is on the air. The
    /// caller reports it from the first frame on, and again for each later
    /// one, because a pass takes about two minutes and would otherwise be
    /// noticed only at its end.
    OnAir { id: Fingerprint, from: Source },
    /// Someone is transmitting and the caller can't tell what: Mercury's
    /// busy report, again about every second while it lasts. Two forwards
    /// that collide are heard only as this. Without it (`BUSYDETECT` off)
    /// a collision draws more Stations in.
    Busy,
    /// A receipt for `id`. `verified`: its signature is the Wharf's. One
    /// that isn't changes nothing.
    Receipt { id: Fingerprint, verified: bool },
    /// The Wharf answered a hand-off, or it failed. A Wharf that took the
    /// message sends a receipt too, and only that receipt cancels.
    HandedOff { id: Fingerprint, taken: bool },
    /// The Internet came up or went away.
    Internet { up: bool },
    /// A rendezvous window starts.
    WindowStart,
    /// The pass that [`Action::Forward`] asked for is over. `sent` is false
    /// when it never went out, for example because the crew is talking
    /// ([`crate::radio_borrow::before_emergency`]); it is then tried again
    /// soon and doesn't count as a pass.
    PassOver { id: Fingerprint, sent: bool },
}

/// What the caller must answer before a pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    /// "May this item be relayed by radio now?": the relay lock's answer,
    /// from the lock, the Attended setting and the taps.
    RelayLock,
    /// Has a person tapped for this very message? Nothing else counts.
    TapForThisMessage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ask {
    pub id: Fingerprint,
    pub needs: Permission,
}

/// Why forwarding of a message ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// The Wharf has it.
    Receipt,
    /// The emergency is handled.
    Handled,
    /// No receipt came in [`Policy::forward_for`].
    GaveUp,
    /// Too many messages at once: the oldest made room.
    NoRoom,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Show it at the helm now. Given once, and again if a signer that was
    /// unknown becomes known.
    Notice { id: Fingerprint, verified: bool },
    /// Hand it to the Wharf over the Internet now.
    HandOff { id: Fingerprint, verified: bool },
    /// The radio forward waits for a person: ask. Given once per message.
    AskForTap { id: Fingerprint, needs: Permission },
    /// Send one pass. The caller runs the voice check first and answers
    /// with [`Event::PassOver`]. Only one pass is out at a time.
    Forward { id: Fingerprint, pass: u32 },
    /// No more forwards of this message. If its pass is on the air, the
    /// caller may end it.
    Stopped { id: Fingerprint, why: Stop },
    /// A wrong signature for a known key: not kept, for the log.
    Dropped { id: Fingerprint },
}

/// What to do by radio with a message from an unknown signer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownSigner {
    /// Forward it once a person taps for that message (owner Q87).
    AskForTap,
    /// Never forward it.
    NoRadio,
}

/// A random wait: `base` plus a whole number of slots from `slots.0` to
/// `slots.1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wait {
    pub base: Duration,
    pub slots: (u32, u32),
}

/// Every number of the engine. [`Policy::default`] is the one place with
/// the values; all of them are tuning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    pub unknown_signer: UnknownSigner,
    /// Long enough to hear that another Station started in the slot before.
    pub slot: Duration,
    /// Added at random to every wait, so that equal slots still differ.
    pub jitter: Duration,
    /// First forward, with Internet or the best reach.
    pub first_wait_near: Wait,
    /// First forward, everyone else.
    pub first_wait: Wait,
    /// With more Stations heard than `first_wait` or `hold_wait` has slots,
    /// the last slot grows to their number, at most to this.
    pub most_slots: u32,
    /// After another Station's forward: time for a receipt to come back.
    pub hold_wait: Wait,
    /// A pass is never held longer than this past its time.
    pub hold_limit: Duration,
    /// A channel that stays busy for longer than this carries something
    /// else than a forward, and holds nothing any more: an Emergency
    /// doesn't wait for other traffic.
    pub busy_limit: Duration,
    /// From the end of one pass to the next. The last one repeats.
    pub repeat_after: Vec<Duration>,
    /// Added to `repeat_after`, and the wait after a window starts.
    pub repeat_wait: Wait,
    /// After a pass that could not go out.
    pub retry_pass: Wait,
    /// A pass with no answer after this long counts as not sent.
    pub pass_limit: Duration,
    /// Time between hand-offs the Wharf did not take.
    pub retry_hand_off: Duration,
    /// Without a receipt, forwarding ends this long after it was heard.
    pub forward_for: Duration,
    /// A message is remembered this long, so that hearing it again doesn't
    /// start it again. At least `forward_for`.
    pub remember_for: Duration,
    /// Messages kept from known signers, from unknown ones, and receipts
    /// for messages not heard: each has this many places.
    pub places: usize,
}

impl Default for Policy {
    fn default() -> Self {
        let s = Duration::from_secs;
        let min = |m: u64| Duration::from_secs(m * 60);
        let slots = |base, a, b| Wait {
            base,
            slots: (a, b),
        };
        Policy {
            unknown_signer: UnknownSigner::AskForTap,
            // One 3.8 s frame and the turnaround, as in relay5.py.
            slot: Duration::from_millis(4800),
            jitter: Duration::from_millis(400),
            first_wait_near: slots(Duration::from_millis(500), 0, 0),
            first_wait: slots(Duration::from_millis(500), 1, 4),
            most_slots: 40,
            hold_wait: slots(s(30), 1, 8),
            hold_limit: min(30),
            busy_limit: min(3),
            repeat_after: vec![min(2), min(5), min(10), min(20)],
            repeat_wait: slots(Duration::ZERO, 0, 12),
            retry_pass: slots(s(20), 0, 4),
            pass_limit: min(10),
            retry_hand_off: min(1),
            forward_for: min(24 * 60),
            remember_for: min(7 * 24 * 60),
            places: 256,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HandOff {
    /// Not handed over; not before this time.
    Wanted(At),
    Out,
    Done,
}

#[derive(Clone, Debug)]
struct Entry {
    object: Object,
    heard: At,
    /// Order of arrival: what an [`Kind::AuthoritiesContacted`] covers.
    order: u64,
    /// `None`: forwarding goes on.
    stopped: Option<Stop>,
    /// When the next pass may go, holds included.
    due: At,
    /// When it would go without holds.
    wanted: At,
    /// Passes that went out.
    passes: u32,
    /// The pass on its way since then.
    out: Option<At>,
    /// The last answer was no.
    refused: bool,
    asked: bool,
    hand_off: HandOff,
}

impl Entry {
    fn verified(&self) -> bool {
        matches!(self.object.signer, Signer::Known(_))
    }
}

/// The forward decisions of one Station.
#[derive(Debug)]
pub struct Engine {
    policy: Policy,
    random: u64,
    internet: bool,
    best_reach: bool,
    stations_heard: u32,
    entries: BTreeMap<Fingerprint, Entry>,
    /// Receipts for messages this Station hasn't heard.
    receipts: BTreeMap<Fingerprint, At>,
    arrivals: u64,
    /// The busy spell going on: its start and the last report.
    busy: Option<(At, At)>,
}

impl Engine {
    /// `seed` must differ between Stations, or their random waits don't.
    pub fn new(policy: Policy, seed: u64) -> Self {
        Engine {
            policy,
            random: seed,
            internet: false,
            best_reach: false,
            stations_heard: 0,
            entries: BTreeMap::new(),
            receipts: BTreeMap::new(),
            arrivals: 0,
            busy: None,
        }
    }

    /// What this Station knows of its surroundings: how many others it
    /// heard lately, and whether it has the best reach among them.
    pub fn set_reach(&mut self, best_reach: bool, stations_heard: u32) {
        self.best_reach = best_reach;
        self.stations_heard = stations_heard;
    }

    /// Take one event.
    pub fn on(&mut self, now: At, event: Event) -> Vec<Action> {
        let mut out = Vec::new();
        match event {
            Event::Heard { object, from } => self.heard(now, object, from, &mut out),
            Event::OnAir { id, from } => self.on_air(now, &id, from),
            Event::Busy => {
                let (since, last) = self.busy.unwrap_or((now, now));
                let since = if now > last + self.policy.slot {
                    now
                } else {
                    since
                };
                self.busy = Some((since, now));
                if now > since + self.policy.busy_limit {
                    return out; // no forward lasts this long
                }
                let ids: Vec<Fingerprint> = self.entries.keys().copied().collect();
                for id in ids {
                    self.on_air(now, &id, Source::Sender);
                }
            }
            Event::Receipt {
                verified: false, ..
            } => {}
            Event::Receipt { id, verified: true } => match self.entries.get_mut(&id) {
                Some(e) => stop(e, Stop::Receipt, &mut out),
                None => {
                    self.receipts.entry(id).or_insert(now);
                    while self.receipts.len() > self.policy.places {
                        let oldest = self.receipts.iter().min_by_key(|(_, at)| **at);
                        let oldest = *oldest.expect("not empty").0;
                        self.receipts.remove(&oldest);
                    }
                }
            },
            Event::HandedOff { id, taken } => {
                let next = now + self.policy.retry_hand_off;
                if let Some(e) = self.entries.get_mut(&id) {
                    if e.hand_off == HandOff::Out {
                        e.hand_off = if taken {
                            HandOff::Done
                        } else {
                            HandOff::Wanted(next)
                        };
                    }
                }
            }
            Event::Internet { up } => {
                if up && !self.internet {
                    for e in self.entries.values_mut() {
                        if let HandOff::Wanted(at) = &mut e.hand_off {
                            *at = (*at).min(now);
                        }
                    }
                }
                self.internet = up;
                self.hand_off(now, &mut out);
            }
            Event::WindowStart => {
                let ids: Vec<Fingerprint> = self
                    .entries
                    .iter()
                    // Before its first pass a message doesn't wait for a
                    // window, and a hold isn't cut short.
                    .filter(|(_, e)| {
                        e.stopped.is_none() && e.out.is_none() && e.passes > 0 && e.due == e.wanted
                    })
                    .map(|(id, _)| *id)
                    .collect();
                for id in ids {
                    let at = now + self.draw(self.policy.repeat_wait);
                    let e = self.entries.get_mut(&id).expect("listed above");
                    e.wanted = e.wanted.min(at);
                    e.due = e.wanted;
                }
            }
            Event::PassOver { id, sent } => self.pass_over(now, &id, sent),
        }
        out
    }

    /// Everything that is due at `now`. `may` answers [`Ask`]. Call it after
    /// each event, when a tap or the Attended setting changes, and at
    /// [`Engine::next_due`].
    pub fn poll(&mut self, now: At, may: &mut dyn FnMut(Ask) -> bool) -> Vec<Action> {
        let mut out = Vec::new();
        self.forget(now);
        for e in self.entries.values_mut() {
            if now >= e.heard + self.policy.forward_for {
                stop(e, Stop::GaveUp, &mut out);
            }
        }
        self.hand_off(now, &mut out);

        let late: Vec<Fingerprint> = self
            .entries
            .iter()
            .filter(|(_, e)| e.out.is_some_and(|t| now >= t + self.policy.pass_limit))
            .map(|(id, _)| *id)
            .collect();
        for id in late {
            self.pass_over(now, &id, false);
        }

        let live: Vec<Fingerprint> = self
            .entries
            .iter()
            .filter(|(_, e)| e.stopped.is_none() && e.out.is_none())
            .map(|(id, _)| *id)
            .collect();
        let mut ready: Vec<(bool, At, u64, Fingerprint)> = Vec::new();
        for id in live {
            let verified = self.entries[&id].verified();
            let needs = if verified {
                Permission::RelayLock
            } else if self.policy.unknown_signer == UnknownSigner::AskForTap {
                Permission::TapForThisMessage
            } else {
                continue;
            };
            let yes = may(Ask { id, needs });
            let was_refused = self.entries[&id].refused;
            // A person just agreed. Others may have at the same moment, and
            // the time it waited for is long past: wait a little at random.
            let after_tap = (yes && was_refused).then(|| now + self.first_wait());
            let e = self.entries.get_mut(&id).expect("listed above");
            e.refused = !yes;
            if !yes {
                if !e.asked {
                    e.asked = true;
                    out.push(Action::AskForTap { id, needs });
                }
                continue;
            }
            if let Some(at) = after_tap {
                if e.due < at {
                    e.due = at;
                    e.wanted = at;
                }
            }
            if e.due <= now {
                ready.push((!verified, e.due, e.order, id));
            }
        }
        // One radio: one pass at a time, known signers first.
        if self.entries.values().all(|e| e.out.is_none()) {
            if let Some((_, _, _, id)) = ready.into_iter().min() {
                let e = self.entries.get_mut(&id).expect("listed above");
                e.out = Some(now);
                out.push(Action::Forward {
                    id,
                    pass: e.passes + 1,
                });
            }
        }
        out
    }

    /// When [`Engine::poll`] has something to do next, if no event comes
    /// first. A message that waits for a person has no time of its own.
    pub fn next_due(&self) -> Option<At> {
        let busy = self.entries.values().any(|e| e.out.is_some());
        self.entries
            .values()
            .flat_map(|e| {
                let live = e.stopped.is_none();
                [
                    e.out.map(|t| t + self.policy.pass_limit),
                    (live && !busy && !e.refused && self.radio_ever(e)).then_some(e.due),
                    live.then(|| e.heard + self.policy.forward_for),
                    match e.hand_off {
                        HandOff::Wanted(at) if self.internet => Some(at),
                        _ => None,
                    },
                ]
            })
            .flatten()
            .min()
    }

    fn radio_ever(&self, e: &Entry) -> bool {
        e.verified() || self.policy.unknown_signer == UnknownSigner::AskForTap
    }

    fn heard(&mut self, now: At, object: Object, from: Source, out: &mut Vec<Action>) {
        let id = object.id;
        if object.signer == Signer::Wrong {
            out.push(Action::Dropped { id });
            return;
        }
        if let Some(e) = self.entries.get_mut(&id) {
            // The key may have arrived since. A known signer never becomes
            // unknown again.
            if !e.verified() && matches!(object.signer, Signer::Known(_)) {
                e.object = object;
                e.asked = false;
                out.push(Action::Notice { id, verified: true });
                self.apply_end(&id, out);
                self.make_room(&id, out);
            }
            self.on_air(now, &id, from);
            return;
        }

        let verified = matches!(object.signer, Signer::Known(_));
        let wait = match from {
            Source::Sender => self.first_wait(),
            // Somebody is forwarding it already.
            Source::Relay => self.spread(self.policy.hold_wait),
        };
        self.arrivals += 1;
        let has_receipt = self.receipts.remove(&id).is_some();
        self.entries.insert(
            id,
            Entry {
                object,
                heard: now,
                order: self.arrivals,
                stopped: None,
                due: now + wait,
                wanted: now + wait,
                passes: 0,
                out: None,
                refused: false,
                asked: false,
                hand_off: HandOff::Wanted(now),
            },
        );
        out.push(Action::Notice { id, verified });
        self.make_room(&id, out);
        self.hand_off(now, out);
        if has_receipt {
            let e = self.entries.get_mut(&id).expect("just put in");
            stop(e, Stop::Receipt, out);
        }
        self.apply_end(&id, out);
    }

    /// Another transmission of a message this Station has: keep out of its
    /// way, and after a relay's, leave time for a receipt.
    fn on_air(&mut self, now: At, id: &Fingerprint, from: Source) {
        let wait = self.spread(match from {
            Source::Relay => self.policy.hold_wait,
            Source::Sender => self.policy.first_wait,
        });
        let limit = self.policy.hold_limit;
        if let Some(e) = self.entries.get_mut(id) {
            if e.out.is_none() {
                // While it waits for a person, no pass is being held up.
                let from = if e.refused { now } else { e.wanted };
                e.due = e.due.max((now + wait).min(from + limit));
            }
        }
    }

    fn pass_over(&mut self, now: At, id: &Fingerprint, sent: bool) {
        let Some(e) = self.entries.get(id) else {
            return;
        };
        if e.out.is_none() {
            return;
        }
        let passes = e.passes + u32::from(sent);
        let wait = if sent {
            let repeat = &self.policy.repeat_after;
            let n = (passes as usize - 1).min(repeat.len().saturating_sub(1));
            let after = repeat.get(n).copied().unwrap_or(self.policy.forward_for);
            after + self.draw(self.policy.repeat_wait)
        } else {
            self.draw(self.policy.retry_pass)
        };
        let e = self.entries.get_mut(id).expect("looked up above");
        e.out = None;
        e.passes = passes;
        e.wanted = now + wait;
        e.due = e.wanted;
    }

    /// Hand over what the Wharf doesn't have yet. Also when the emergency
    /// is handled or the radio may not be used: this never waits.
    fn hand_off(&mut self, now: At, out: &mut Vec<Action>) {
        if !self.internet {
            return;
        }
        for (id, e) in &mut self.entries {
            if e.stopped == Some(Stop::Receipt) {
                continue; // the Wharf has it
            }
            if matches!(e.hand_off, HandOff::Wanted(at) if at <= now) {
                e.hand_off = HandOff::Out;
                out.push(Action::HandOff {
                    id: *id,
                    verified: e.verified(),
                });
            }
        }
    }

    /// `id` just came in, or its signer just became known: stop what it
    /// ends, or stop `id` itself when the boat had ended it before.
    fn apply_end(&mut self, id: &Fingerprint, out: &mut Vec<Action>) {
        let new = self.entries[id].clone();
        let Signer::Known(signer) = new.object.signer else {
            return; // proves nothing, so it ends nothing
        };
        let same = |e: &Entry| e.object.emergency == new.object.emergency && e.verified();
        let by = |e: &Entry, k: KeyId| e.object.signer == Signer::Known(k);
        let boat_ended = |e: &Entry| e.object.kind.ends_it() && e.object.kind.is_the_boats();

        if new.object.kind.is_the_boats() {
            // Out of order: an older message of a boat that has ended it.
            let ended = self.entries.values().any(|e| {
                same(e) && by(e, signer) && boat_ended(e) && e.object.seq > new.object.seq
            });
            if ended {
                let e = self.entries.get_mut(id).expect("present");
                stop(e, Stop::Handled, out);
            }
            if ended && new.object.kind == Kind::Report {
                // Its end may have come before any report of this id, when
                // it could end nothing (below). Now it can: apply it again.
                // An end is not a report, so this goes one level deep.
                let ends: Vec<Fingerprint> = self
                    .entries
                    .values()
                    .filter(|e| same(e) && by(e, signer) && boat_ended(e))
                    .map(|e| e.object.id)
                    .collect();
                for end in ends {
                    self.apply_end(&end, out);
                }
                return;
            }
        }
        if !new.object.kind.ends_it() {
            return;
        }
        // Everyone who reported this emergency id. Ids are the senders' own,
        // so a stranger reusing one must not silence the boat that has it.
        // With no report heard, the end can't be checked against the boat's
        // key, so it ends nothing (omail-object §12.4) until a report comes.
        let mut reports = self
            .entries
            .values()
            .filter(|e| same(e) && e.object.kind == Kind::Report)
            .peekable();
        let all_ended = reports.peek().is_some()
            && reports.all(|r| {
                self.entries
                    .values()
                    .any(|e| same(e) && boat_ended(e) && e.object.signer == r.object.signer)
            });
        for e in self.entries.values_mut() {
            if !same(e) || e.object.id == *id {
                continue;
            }
            let covered = if new.object.kind == Kind::AuthoritiesContacted {
                // The messages that say it is over still travel.
                !e.object.kind.ends_it() && e.order < new.order
            } else if e.object.kind.is_the_boats() {
                by(e, signer) && e.object.seq < new.object.seq
            } else {
                e.object.kind != Kind::AuthoritiesContacted && all_ended && e.order < new.order
            };
            if covered {
                stop(e, Stop::Handled, out);
            }
        }
    }

    /// Drop what is over its time.
    fn forget(&mut self, now: At) {
        let keep = self.policy.remember_for.max(self.policy.forward_for);
        self.entries
            .retain(|_, e| now < e.heard + keep || e.stopped.is_none() || e.out.is_some());
        self.receipts.retain(|_, at| now < *at + keep);
    }

    /// Keep to the places for `new`'s kind of signer. Finished messages go
    /// first, then the oldest; never `new` itself, and never the message
    /// whose pass is on the air: the one-pass-at-a-time rule reads it, so
    /// dropping it would let a second pass start while the radio sends.
    /// That one message may take a place more than `places` until its pass
    /// is over.
    fn make_room(&mut self, new: &Fingerprint, out: &mut Vec<Action>) {
        let verified = self.entries[new].verified();
        while self
            .entries
            .values()
            .filter(|e| e.verified() == verified)
            .count()
            > self.policy.places.max(1)
        {
            let Some(gone) = self
                .entries
                .iter()
                .filter(|(id, e)| e.verified() == verified && *id != new && e.out.is_none())
                .min_by_key(|(_, e)| (e.stopped.is_none(), e.order))
                .map(|(id, _)| *id)
            else {
                return; // only the message on the air is left to drop
            };
            let mut e = self.entries.remove(&gone).expect("listed above");
            stop(&mut e, Stop::NoRoom, out);
        }
    }

    fn first_wait(&mut self) -> Duration {
        if self.internet || self.best_reach {
            return self.draw(self.policy.first_wait_near);
        }
        self.spread(self.policy.first_wait)
    }

    /// A wait over at least as many slots as Stations are heard.
    fn spread(&mut self, mut wait: Wait) -> Duration {
        let many = self.stations_heard.min(self.policy.most_slots);
        wait.slots.1 = wait.slots.1.max(many);
        self.draw(wait)
    }

    fn draw(&mut self, wait: Wait) -> Duration {
        let (a, b) = wait.slots;
        let span = u64::from(b.saturating_sub(a)) + 1;
        let slots = a + (self.next_random() % span) as u32;
        let jitter_ms = self.policy.jitter.as_millis() as u64 + 1;
        let jitter = Duration::from_millis(self.next_random() % jitter_ms);
        wait.base + self.policy.slot * slots + jitter
    }

    /// SplitMix64. It spreads Stations out; it protects nothing.
    fn next_random(&mut self) -> u64 {
        self.random = self.random.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.random;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// End forwarding, once.
fn stop(e: &mut Entry, why: Stop, out: &mut Vec<Action>) {
    if e.stopped.is_none() {
        e.stopped = Some(why);
        out.push(Action::Stopped {
            id: e.object.id,
            why,
        });
    }
}

#[cfg(test)]
mod tests;
