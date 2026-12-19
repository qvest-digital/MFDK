//! The restart rules: how a set that loses a majority of its voters at
//! once restarts empty from its booking, under a new group epoch.
//!
//! A group is one Raft log and its voters, numbered by an epoch. A
//! replica is in a group while it holds a group epoch, and fresh while it
//! holds none. [`Restart`] is a pure state machine: its owner feeds it,
//! every period, what the replica knows of itself and each slot's latest
//! report received since the slot's contact last broke, writes the
//! restart record it keeps before the next report carries it, and acts
//! on what it returns.
//!
//! ```text
//! rule 2  a fresh replica joins no group below the highest group epoch
//!         heard: the bar
//! rule 3  empty: fresh, or every half of the newest configuration lost
//!         its majority; a joint one also when one half did and every
//!         slot not gone answered since
//! rule 4  an empty engine that heard every other slot proposes an epoch
//!         above every epoch heard; an empty replica votes for the
//!         highest proposal above every epoch heard, only upwards; a
//!         majority of the booking voting a proposal forms the group
//! rule 5  a vote for another's epoch E is a floor: no group below E;
//!         it lapses when that slot runs another incarnation or reports
//!         neither the proposal nor E, and a fresh replica then draws a
//!         fresh incarnation
//! rule 6  a replica in a group that hears a newer group epoch leaves it
//!         and joins fresh
//! ```
//!
//! Rule 1, the quorum, is Raft's. A report's vote counts as heard for
//! rule 4 and the epoch drawn only; rules 2 and 6 act on group epochs
//! alone, a report's `group_epoch` or a refusal's.

use std::collections::BTreeMap;

use crate::contact::PERIOD;
use crate::report::Ballot;
use crate::store::{Floor, RestartRecord};
use crate::{NodeId, epoch_above};

/// The fewest and most report periods a proposal waits to form before
/// its proposer proposes again; the wait is drawn between them.
pub const RETRY_PERIODS: (u64, u64) = (10, 20);

/// A voter a configuration names: its node id, slot and incarnation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Named {
    pub node: NodeId,
    pub slot: String,
    pub incarnation_seq: u64,
}

/// The newest configuration in a replica's log: one voter set, or the old
/// and the new half of a joint one, and whether it is committed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Newest {
    pub halves: Vec<Vec<Named>>,
    pub committed: bool,
}

/// A slot's latest report received since its contact last broke.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Heard {
    pub node: NodeId,
    pub incarnation_seq: u64,
    pub group_epoch: Option<u64>,
    pub vote: Option<Ballot>,
    pub held: bool,
    /// It leads its group.
    pub leads: bool,
    /// Its newest configuration is past the replica's newest one.
    pub past: bool,
    /// The seq of the replica's own report it echoes.
    pub echoes: Option<u64>,
}

/// The replica as it stands this period.
#[derive(Clone, Debug)]
pub struct Me<'a> {
    pub slot: &'a str,
    pub node: NodeId,
    pub incarnation_seq: u64,
    /// An engine; a witness votes but never proposes.
    pub engine: bool,
    pub group: Option<u64>,
    /// It leads its group.
    pub leads: bool,
    pub newest: &'a Newest,
    /// The seq of its report this period.
    pub seq: u64,
}

/// Why a group restarted empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// The proposer or a slot it heard held a group epoch: a majority of
    /// a group's voters lost their stores.
    MajorityLost,
    /// Every slot runs a pod that never held one.
    AllRestarted,
}

impl Cause {
    /// Its name in metrics and logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Cause::MajorityLost => "majority_lost",
            Cause::AllRestarted => "all_restarted",
        }
    }
}

/// The group a proposal formed: every slot of the booking, each by the
/// incarnation the proposer heard it run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Formed {
    pub epoch: u64,
    pub members: Vec<Named>,
    pub cause: Cause,
}

/// What the owner does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// Rule 6: empty the store's Raft records, keeping the restart record
    /// and incarnation, and join fresh.
    Leave,
    /// Rule 5: a floor lapsed while fresh: empty the store and draw a
    /// fresh incarnation.
    Fresh,
    /// Rule 4: empty the store and start a fresh Raft instance under the
    /// epoch, initialised with every member.
    Form(Formed),
}

/// One period's outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    /// Empty by rule 3: it may propose and vote, and reports its vote.
    pub empty: bool,
    pub act: Option<Act>,
}

/// The restart rules of one replica.
#[derive(Clone, Debug)]
pub struct Restart {
    /// The booking's voter slots.
    booking: Vec<String>,
    record: RestartRecord,
    /// When its own proposal is proposed again, TAI ns.
    retry: Option<u64>,
    /// The seq of its report when it saw a half of its joint
    /// configuration lose its majority.
    lost_at: Option<u64>,
}

impl Restart {
    /// The rules for a replica of the booking whose voter slots are
    /// `booking`, from the restart record its store keeps.
    pub fn new(booking: Vec<String>, record: RestartRecord) -> Restart {
        Restart {
            booking,
            record,
            retry: None,
            lost_at: None,
        }
    }

    /// The restart record, written before a report carries what changed.
    pub fn record(&self) -> &RestartRecord {
        &self.record
    }

    /// The lowest group epoch a fresh replica joins: the highest group
    /// epoch heard (rule 2) and the floor (rule 5).
    pub fn bar(&self) -> u64 {
        self.record.heard_group.max(self.floor())
    }

    /// The floor: no group below it is joined or taken entries from.
    pub fn floor(&self) -> u64 {
        self.record.floor.as_ref().map_or(0, |f| f.ballot.epoch)
    }

    /// The vote its report carries: its vote while it is empty.
    pub fn vote(&self, empty: bool) -> Option<Ballot> {
        self.record.vote.filter(|_| empty)
    }

    /// Notes a group epoch heard in a refusal; in a group below it, the
    /// replica leaves (rule 6).
    pub fn refused(&mut self, me: &Me<'_>, epoch: u64) -> Option<Act> {
        self.hear_group(epoch);
        me.group.is_some_and(|g| epoch > g).then_some(Act::Leave)
    }

    /// The group the replica joined, epoch `epoch`, which it heard.
    pub fn joined(&mut self, epoch: u64) {
        self.hear_group(epoch);
        self.record.held = true;
        self.retry = None;
    }

    /// A fresh incarnation drawn in the same pod: it keeps the epochs
    /// heard and `held`, and has no vote and no floor.
    pub fn fresh(&mut self) {
        self.record.vote = None;
        self.record.floor = None;
        self.retry = None;
    }

    /// One period at `now`, TAI ns: the rules applied to `me` and the
    /// latest report of each slot heard, by slot. `random` draws the
    /// epoch increments and the retry waits.
    pub fn turn(
        &mut self,
        now: u64,
        me: &Me<'_>,
        slots: &BTreeMap<String, Heard>,
        mut random: impl FnMut() -> u64,
    ) -> Turn {
        let others = self.booking.iter().filter(|s| *s != me.slot);
        let heard: Vec<&Heard> = others.filter_map(|s| slots.get(s)).collect();
        for h in heard {
            if let Some(g) = h.group_epoch {
                self.hear_group(g);
            }
            if let Some(v) = h.vote {
                self.record.heard = self.record.heard.max(v.epoch);
            }
        }
        if me.group.is_some_and(|g| self.record.heard_group > g) {
            return Turn {
                empty: false,
                act: Some(Act::Leave),
            };
        }
        if let Some(act) = self.lapse(me, slots) {
            return Turn {
                empty: true,
                act: Some(act),
            };
        }
        let empty = self.empty(me, slots);
        let act = if empty {
            self.vote_for(me, slots);
            self.propose(now, me, slots, &mut random);
            self.form(me, slots)
        } else {
            None
        };
        Turn { empty, act }
    }

    fn hear_group(&mut self, epoch: u64) {
        self.record.heard_group = self.record.heard_group.max(epoch);
        self.record.heard = self.record.heard.max(epoch);
    }

    /// Rule 5: the floor lapses when its slot runs another incarnation or
    /// reports neither the proposal nor its epoch.
    fn lapse(&mut self, me: &Me<'_>, slots: &BTreeMap<String, Heard>) -> Option<Act> {
        let f = self.record.floor.as_ref()?;
        let h = slots.get(&f.slot)?;
        let held = h.node == f.ballot.proposer
            && (h.vote == Some(f.ballot) || h.group_epoch == Some(f.ballot.epoch));
        if held {
            return None;
        }
        self.record.floor = None;
        me.group.is_none().then(|| {
            self.fresh();
            Act::Fresh
        })
    }

    /// Rule 3.
    fn empty(&mut self, me: &Me<'_>, slots: &BTreeMap<String, Heard>) -> bool {
        if me.group.is_none() {
            self.lost_at = None;
            return true;
        }
        let halves = &me.newest.halves;
        let gone = |v: &Named| match v.slot == me.slot {
            true => v.incarnation_seq != me.incarnation_seq,
            false => slots
                .get(&v.slot)
                .is_some_and(|h| h.incarnation_seq > v.incarnation_seq),
        };
        let lost = |half: &Vec<Named>| 2 * half.iter().filter(|v| !gone(v)).count() <= half.len();
        let joint = halves.len() == 2;
        // A leader whose joint configuration is not committed judges by
        // the old half alone.
        let judged = match joint && me.leads && !me.newest.committed {
            true => &halves[..1],
            false => &halves[..],
        };
        if !judged.is_empty() && judged.iter().all(lost) {
            return true;
        }
        if !joint || !halves.iter().any(lost) {
            self.lost_at = None;
            return false;
        }
        let since = *self.lost_at.get_or_insert(me.seq);
        let answered = |v: &Named| {
            slots
                .get(&v.slot)
                .is_some_and(|h| h.echoes.is_some_and(|e| e > since) && !h.past && !h.leads)
        };
        let mut others = halves
            .iter()
            .flatten()
            .filter(|v| v.slot != me.slot && !gone(v));
        !me.leads && others.all(answered)
    }

    /// Rule 4's vote: for the highest proposal heard from its proposer, if
    /// it is above every other epoch heard and above its own vote.
    fn vote_for(&mut self, me: &Me<'_>, slots: &BTreeMap<String, Heard>) {
        // Every epoch heard includes the proposal's own.
        let above = |b: &Ballot| {
            b.epoch >= self.record.heard
                && b.epoch > self.record.heard_group
                && self.record.vote.is_none_or(|v| b.epoch > v.epoch)
        };
        let best = slots
            .iter()
            .filter(|(s, _)| *s != me.slot && self.booking.contains(s))
            .filter_map(|(s, h)| Some((s, h.vote.filter(|v| v.proposer == h.node)?)))
            .filter(|(_, b)| above(b))
            .max_by_key(|(_, b)| b.epoch);
        if let Some((slot, ballot)) = best {
            self.record.vote = Some(ballot);
            self.record.heard = self.record.heard.max(ballot.epoch);
            self.record.floor = Some(Floor {
                ballot,
                slot: slot.clone(),
            });
            self.retry = None;
        }
    }

    /// Rule 4's proposal: an empty engine that heard every other slot and
    /// holds no vote for another's live proposal proposes, and proposes
    /// again once its proposal did not form within the retry wait.
    fn propose(
        &mut self,
        now: u64,
        me: &Me<'_>,
        slots: &BTreeMap<String, Heard>,
        random: &mut impl FnMut() -> u64,
    ) {
        let every = self
            .booking
            .iter()
            .all(|s| s == me.slot || slots.contains_key(s));
        if !me.engine || !every {
            return;
        }
        let live = |v: Ballot| {
            slots
                .values()
                .any(|h| h.node == v.proposer && h.vote == Some(v))
        };
        let own = match self.record.vote {
            Some(v) if v.proposer == me.node => true,
            Some(v) if live(v) => return,
            _ => false,
        };
        let (fewest, most) = RETRY_PERIODS;
        let retry = now + (fewest + random() % (most - fewest + 1)) * PERIOD;
        match self.retry {
            Some(at) if own && now < at => return,
            // An own vote from before a restart waits once more.
            None if own => {
                self.retry = Some(retry);
                return;
            }
            _ => {}
        }
        let epoch = epoch_above(self.record.heard, random());
        self.record.vote = Some(Ballot {
            epoch,
            proposer: me.node,
        });
        self.record.heard = epoch;
        self.retry = Some(retry);
    }

    /// Rule 4's forming: a majority of the booking's slots votes for its
    /// own proposal, and every slot is heard.
    fn form(&mut self, me: &Me<'_>, slots: &BTreeMap<String, Heard>) -> Option<Act> {
        let vote = self.record.vote.filter(|v| v.proposer == me.node)?;
        let mut members = Vec::new();
        let mut votes = 0;
        for slot in &self.booking {
            if slot == me.slot {
                votes += 1;
                members.push(Named {
                    node: me.node,
                    slot: slot.clone(),
                    incarnation_seq: me.incarnation_seq,
                });
                continue;
            }
            let h = slots.get(slot)?;
            votes += usize::from(h.vote == Some(vote));
            members.push(Named {
                node: h.node,
                slot: slot.clone(),
                incarnation_seq: h.incarnation_seq,
            });
        }
        if 2 * votes <= self.booking.len() {
            return None;
        }
        let held = me.group.is_some()
            || self.record.held
            || members
                .iter()
                .filter_map(|m| slots.get(&m.slot).filter(|_| m.slot != me.slot))
                .any(|h| h.group_epoch.is_some() || h.held);
        let cause = match held {
            true => Cause::MajorityLost,
            false => Cause::AllRestarted,
        };
        self.retry = None;
        Some(Act::Form(Formed {
            epoch: vote.epoch,
            members,
            cause,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{Epochs, Kind};
    use crate::node_id;

    fn node(slot: &str, seq: u64) -> NodeId {
        node_id("c", slot, seq)
    }

    fn named(slot: &str, seq: u64) -> Named {
        Named {
            node: node(slot, seq),
            slot: slot.into(),
            incarnation_seq: seq,
        }
    }

    fn heard(slot: &str, seq: u64) -> Heard {
        Heard {
            node: node(slot, seq),
            incarnation_seq: seq,
            ..Heard::default()
        }
    }

    fn slots<const N: usize>(heard: [(&str, Heard); N]) -> BTreeMap<String, Heard> {
        heard.map(|(s, h)| (s.to_owned(), h)).into()
    }

    fn rules(booking: &[&str]) -> Restart {
        let booking = booking.iter().map(|s| s.to_string()).collect();
        Restart::new(booking, RestartRecord::default())
    }

    /// Slot `slot` at incarnation 1, in group `group` under `newest`.
    fn me<'a>(slot: &'a str, group: Option<u64>, newest: &'a Newest) -> Me<'a> {
        Me {
            slot,
            node: node(slot, 1),
            incarnation_seq: 1,
            engine: slot != "w",
            group,
            leads: false,
            newest,
            seq: 100,
        }
    }

    fn config(halves: &[&[(&str, u64)]]) -> Newest {
        let half = |h: &[(&str, u64)]| h.iter().map(|&(s, n)| named(s, n)).collect();
        Newest {
            halves: halves.iter().map(|h| half(h)).collect(),
            committed: true,
        }
    }

    fn ballot(slot: &str, seq: u64, epoch: u64) -> Ballot {
        Ballot {
            epoch,
            proposer: node(slot, seq),
        }
    }

    /// A random draw that is always `r`.
    fn fixed(r: u64) -> impl FnMut() -> u64 {
        move || r
    }

    // Rule 1: a group forms only on a majority of the booking's slots,
    // so a minority never forms one: at five slots two votes form
    // nothing, three do.
    #[test]
    fn rule_1_a_group_forms_only_on_a_majority_of_the_booking() {
        let booking = ["0", "1", "2", "3", "4"];
        let mut r = rules(&booking);
        let none = Newest::default();
        let me = me("0", None, &none);
        let mut s = slots(booking.map(|b| (b, heard(b, 1))));
        s.remove("0");
        let turn = r.turn(0, &me, &s, fixed(4));
        assert_eq!(
            turn,
            Turn {
                empty: true,
                act: None
            }
        );
        let own = r.record().vote.unwrap();
        assert_eq!(own, ballot("0", 1, 5));
        s.get_mut("1").unwrap().vote = Some(own);
        assert_eq!(r.turn(1, &me, &s, fixed(4)).act, None, "two of five");
        s.get_mut("2").unwrap().vote = Some(own);
        let Some(Act::Form(formed)) = r.turn(2, &me, &s, fixed(4)).act else {
            panic!("three of five form a group");
        };
        assert_eq!(formed.epoch, 5);
        assert_eq!(formed.members, booking.map(|b| named(b, 1)));
    }

    // Rule 2: a fresh replica joins no group below the highest group
    // epoch it heard, in a report or a refusal; an epoch heard only in a
    // vote raises no bar.
    #[test]
    fn rule_2_a_fresh_replica_joins_no_group_below_the_highest_heard() {
        let mut r = rules(&["0", "1", "w"]);
        let none = Newest::default();
        let me = me("1", None, &none);
        let mut zero = heard("0", 1);
        zero.group_epoch = Some(7);
        // A vote relayed for a proposer the replica does not hear.
        let mut w = heard("w", 1);
        w.vote = Some(ballot("0", 9, 40));
        r.turn(0, &me, &slots([("0", zero), ("w", w)]), fixed(0));
        assert_eq!(r.bar(), 7);
        assert_eq!(r.refused(&me, 9), None, "fresh: nothing to leave");
        assert_eq!(r.bar(), 9);
        let epochs = Epochs::default();
        epochs.set(None, r.bar(), r.floor());
        assert!(!epochs.admit(Kind::Call, 1, 8).unwrap());
        assert!(epochs.admit(Kind::Call, 1, 9).unwrap());
    }

    // Rule 3: a fresh replica is empty.
    #[test]
    fn rule_3_a_fresh_replica_is_empty() {
        let mut r = rules(&["0", "1", "w"]);
        let none = Newest::default();
        assert!(
            r.turn(0, &me("w", None, &none), &BTreeMap::new(), fixed(0))
                .empty
        );
    }

    // Rule 3, in a group: a replica in a group is empty once its newest
    // configuration lost its majority. At 2 + W one lost engine leaves
    // the witness's configuration a majority; two lost leave none, and
    // only then may the witness vote: without this part a witness that
    // holds a group epoch could never vote, and the set would stall.
    #[test]
    fn rule_3_a_replica_in_a_group_is_empty_once_its_configuration_lost_its_majority() {
        let mut r = rules(&["0", "1", "w"]);
        let newest = config(&[&[("0", 1), ("1", 1), ("w", 1)]]);
        let me = me("w", Some(5), &newest);
        let one = slots([("0", heard("0", 2)), ("1", heard("1", 1))]);
        assert!(!r.turn(0, &me, &one, fixed(0)).empty);
        let two = slots([("0", heard("0", 2)), ("1", heard("1", 2))]);
        assert!(r.turn(1, &me, &two, fixed(0)).empty);
    }

    // Rule 3: a slot is gone only when heard running a later incarnation
    // than the one named. Heard at the named one, or at an earlier one,
    // or not heard at all, it still counts.
    #[test]
    fn rule_3_a_slot_is_gone_only_on_a_later_incarnation() {
        let newest = config(&[&[("0", 5), ("1", 5), ("2", 1)]]);
        let me = me("2", Some(5), &newest);
        for (zero, one, empty) in [
            (Some(5), Some(5), false),
            (Some(4), Some(3), false),
            (None, None, false),
            (Some(6), None, false),
            (Some(6), Some(9), true),
        ] {
            let mut r = rules(&["0", "1", "2"]);
            let mut s = BTreeMap::new();
            for (slot, seq) in [("0", zero), ("1", one)] {
                if let Some(seq) = seq {
                    s.insert(slot.to_owned(), heard(slot, seq));
                }
            }
            assert_eq!(
                r.turn(0, &me, &s, fixed(0)).empty,
                empty,
                "{zero:?} {one:?}"
            );
        }
    }

    // Rule 3, every half and the own slot: a joint configuration is lost
    // only when every half lost its majority, and the replica's own slot
    // is gone when the configuration names another incarnation of it.
    // Without both, a replica of a joint configuration either never
    // counts itself empty or does while one half still holds a quorum.
    #[test]
    fn rule_3_every_half_of_a_joint_configuration_counts_and_the_own_slot_with_it() {
        let newest = config(&[
            &[("0", 1), ("1", 1), ("2", 1)],
            &[("0", 1), ("1", 1), ("2", 2)],
        ]);
        let mut me = me("0", Some(5), &newest);
        // Slot 1 gone: the old half keeps 0 and 2 at 1, the new one 0
        // and 2 at 2 as far as heard.
        let one = slots([("1", heard("1", 3)), ("2", heard("2", 2))]);
        let mut r = rules(&["0", "1", "2"]);
        assert!(!r.turn(0, &me, &one, fixed(0)).empty, "the new half holds");
        // The replica runs another incarnation of slot 0 than both
        // halves name: each half keeps one voter of three.
        me.incarnation_seq = 2;
        let mut r = rules(&["0", "1", "2"]);
        assert!(r.turn(0, &me, &one, fixed(0)).empty);
    }

    // Rule 3, a leader of an uncommitted joint configuration judges by
    // the old half alone: the new half's voters may not hold the
    // configuration yet, so their survival keeps nothing alive.
    #[test]
    fn rule_3_a_leader_of_an_uncommitted_joint_configuration_judges_by_the_old_half() {
        let mut newest = config(&[
            &[("0", 1), ("1", 1), ("2", 1)],
            &[("0", 1), ("3", 1), ("4", 1)],
        ]);
        newest.committed = false;
        let mut me = me("0", Some(5), &newest);
        me.leads = true;
        let s = slots([
            ("1", heard("1", 2)),
            ("2", heard("2", 2)),
            ("3", heard("3", 1)),
            ("4", heard("4", 1)),
        ]);
        let mut r = rules(&["0", "1", "2", "3", "4"]);
        assert!(r.turn(0, &me, &s, fixed(0)).empty);
        let mut committed = newest.clone();
        committed.committed = true;
        let me = Me {
            newest: &committed,
            ..me
        };
        let mut r = rules(&["0", "1", "2", "3", "4"]);
        assert!(!r.turn(0, &me, &s, fixed(0)).empty, "judged by both halves");
    }

    // Rule 3, joint addition: a replica whose joint configuration lost one
    // half is empty only once it does not lead and every slot not gone
    // answered a report it sent after it saw the half lost, reporting
    // neither a configuration past the joint one nor leading. A late
    // report, answering one from before, does not count.
    #[test]
    fn rule_3_a_joint_configuration_with_a_half_lost_waits_for_every_slot_to_answer() {
        let newest = config(&[
            &[("0", 1), ("1", 1), ("2", 1)],
            &[("0", 1), ("2", 1), ("3", 1)],
        ]);
        let me0 = me("0", Some(5), &newest);
        let three = |echo| {
            let mut h = heard("3", 1);
            h.echoes = Some(echo);
            h
        };
        // Slot 1 gone and slot 2 heard at a later incarnation: the old
        // half keeps 0 alone, the new one 0 and 3.
        let s = |three: Heard| slots([("1", heard("1", 2)), ("2", heard("2", 2)), ("3", three)]);
        let held = slots([("1", heard("1", 1)), ("2", heard("2", 1)), ("3", three(1))]);
        let mut r = rules(&["0", "1", "2", "3"]);
        assert!(!r.turn(0, &me0, &held, fixed(0)).empty, "nothing lost");
        // Slot 0's report 100 is the first after it saw the half lost.
        assert!(!r.turn(1, &me0, &s(three(1)), fixed(0)).empty);
        let me1 = Me {
            seq: 102,
            ..me0.clone()
        };
        let late = r.turn(2, &me1, &s(three(100)), fixed(0));
        assert!(!late.empty, "an answer to a report from before");
        assert!(r.turn(3, &me1, &s(three(101)), fixed(0)).empty);
        let mut past = three(101);
        past.past = true;
        assert!(!r.turn(4, &me1, &s(past), fixed(0)).empty);
        let mut leads = three(101);
        leads.leads = true;
        assert!(!r.turn(5, &me1, &s(leads), fixed(0)).empty);
        let leader = Me {
            leads: true,
            ..me1.clone()
        };
        assert!(!r.turn(6, &leader, &s(three(101)), fixed(0)).empty);
    }

    // Rule 4, every slot heard: an empty engine proposes only once it
    // heard every other slot of the booking, and a witness never does.
    // A proposal made before slot 1 is heard could form an epoch below
    // the one slot 1 holds.
    #[test]
    fn rule_4_an_engine_proposes_only_after_hearing_every_other_slot() {
        let none = Newest::default();
        let mut r = rules(&["0", "1", "w"]);
        let me0 = me("0", None, &none);
        let mut one = heard("1", 1);
        one.group_epoch = Some(30);
        r.turn(0, &me0, &slots([("w", heard("w", 1))]), fixed(7));
        assert_eq!(r.record().vote, None);
        r.turn(
            1,
            &me0,
            &slots([("w", heard("w", 1)), ("1", one.clone())]),
            fixed(7),
        );
        assert_eq!(r.record().vote, Some(ballot("0", 1, 38)), "above 30");
        let mut w = rules(&["0", "1", "w"]);
        let all = slots([("0", heard("0", 1)), ("1", heard("1", 1))]);
        w.turn(0, &me("w", None, &none), &all, fixed(7));
        assert_eq!(w.record().vote, None, "a witness never proposes");
    }

    // Rule 4, only above every epoch heard and only upwards: a replica
    // votes for a proposal heard from its proposer only if it is above
    // every other epoch heard, group or vote, and above its own vote. A
    // vote at or below an epoch heard could form a group a newer one
    // already passed.
    #[test]
    fn rule_4_a_replica_votes_only_above_every_epoch_heard_and_upwards() {
        let none = Newest::default();
        let mut r = rules(&["0", "1", "w"]);
        let me = me("w", None, &none);
        let proposing = |slot, epoch| {
            let mut h = heard(slot, 1);
            h.vote = Some(ballot(slot, 1, epoch));
            h
        };
        let mut one = heard("1", 1);
        one.group_epoch = Some(10);
        r.turn(
            0,
            &me,
            &slots([("0", proposing("0", 9)), ("1", one)]),
            fixed(0),
        );
        assert_eq!(r.record().vote, None, "below a group epoch heard");
        let relayed = |slot, epoch| {
            let mut h = heard(slot, 1);
            h.vote = Some(ballot("2", 1, epoch));
            h
        };
        let s = slots([("0", proposing("0", 12)), ("1", relayed("1", 14))]);
        r.turn(1, &me, &s, fixed(0));
        assert_eq!(r.record().vote, None, "below a vote heard");
        r.turn(
            2,
            &me,
            &slots([("0", proposing("0", 20)), ("1", proposing("1", 16))]),
            fixed(0),
        );
        assert_eq!(r.record().vote, Some(ballot("0", 1, 20)), "the highest");
        r.turn(
            3,
            &me,
            &slots([("0", proposing("0", 20)), ("1", proposing("1", 18))]),
            fixed(0),
        );
        assert_eq!(r.record().vote, Some(ballot("0", 1, 20)), "never down");
        r.turn(
            4,
            &me,
            &slots([("0", proposing("0", 20)), ("1", proposing("1", 25))]),
            fixed(0),
        );
        assert_eq!(r.record().vote, Some(ballot("1", 1, 25)), "upwards");
        // A replica in a group that holds its majority votes for nothing.
        let mut r = rules(&["0", "1", "w"]);
        let newest = config(&[&[("0", 1), ("1", 1), ("w", 1)]]);
        let held = Me {
            group: Some(5),
            newest: &newest,
            ..me
        };
        let turn = r.turn(0, &held, &slots([("0", proposing("0", 30))]), fixed(0));
        assert_eq!((turn.empty, r.record().vote), (false, None));
    }

    // Rule 4, forming: once a majority of the booking votes for its
    // proposal, the proposer forms a group of every slot by the
    // incarnation it heard; the cause is majority_lost when it or a slot
    // it heard held a group epoch, else all_restarted. A proposal that
    // does not form within its wait is proposed again above every epoch
    // heard.
    #[test]
    fn rule_4_a_proposal_forms_the_booking_or_is_proposed_again() {
        let none = Newest::default();
        let me0 = me("0", None, &none);
        let voting = |slot: &str, seq, vote| {
            let mut h = heard(slot, seq);
            h.vote = vote;
            h
        };
        let mut r = rules(&["0", "1", "w"]);
        r.turn(
            0,
            &me0,
            &slots([("1", heard("1", 3)), ("w", heard("w", 2))]),
            fixed(0),
        );
        let own = r.record().vote.unwrap();
        let s = slots([("1", voting("1", 3, Some(own))), ("w", heard("w", 2))]);
        let Some(Act::Form(formed)) = r.turn(1, &me0, &s, fixed(0)).act else {
            panic!("two of three form");
        };
        let members = vec![named("0", 1), named("1", 3), named("w", 2)];
        let all = Formed {
            epoch: own.epoch,
            members,
            cause: Cause::AllRestarted,
        };
        assert_eq!(formed, all);
        let mut held = heard("w", 2);
        held.held = true;
        let s = slots([("1", voting("1", 3, Some(own))), ("w", held)]);
        let Some(Act::Form(formed)) = r.turn(2, &me0, &s, fixed(0)).act else {
            panic!("two of three form");
        };
        assert_eq!(formed.cause, Cause::MajorityLost);

        let mut r = rules(&["0", "1", "w"]);
        let s = slots([("1", heard("1", 3)), ("w", heard("w", 2))]);
        r.turn(0, &me0, &s, fixed(0));
        let first = r.record().vote.unwrap();
        let wait = RETRY_PERIODS.0 * PERIOD;
        r.turn(wait - 1, &me0, &s, fixed(0));
        assert_eq!(r.record().vote, Some(first), "within the wait");
        r.turn(wait, &me0, &s, fixed(0));
        let again = r.record().vote.unwrap();
        assert!(again.epoch > first.epoch, "{again:?} {first:?}");
    }

    // Rule 5, the floor: a vote for another's epoch E bars the voter from
    // groups below E, through joining E and leaving a group by rule 6.
    // Without it, a voter of a formed group could still be taken into the
    // older one and give it a quorum.
    #[test]
    fn rule_5_a_vote_for_another_bars_every_group_below_it() {
        let none = Newest::default();
        let mut r = rules(&["0", "1", "w"]);
        let me = me("w", None, &none);
        let mut zero = heard("0", 1);
        zero.vote = Some(ballot("0", 1, 9));
        r.turn(0, &me, &slots([("0", zero.clone())]), fixed(0));
        assert_eq!(r.floor(), 9);
        assert_eq!(r.bar(), 9);
        r.joined(9);
        let newest = config(&[&[("0", 1), ("1", 1), ("w", 1)]]);
        let in9 = Me {
            group: Some(9),
            newest: &newest,
            ..me.clone()
        };
        zero.group_epoch = Some(9);
        assert_eq!(r.turn(1, &in9, &slots([("0", zero)]), fixed(0)).act, None);
        assert_eq!(r.floor(), 9, "kept in the group voted for");
        assert_eq!(r.refused(&in9, 11), Some(Act::Leave));
        assert_eq!(r.floor(), 9, "kept through a rule-6 drop");
    }

    // Rule 5, entries: a voter in a group below its floor takes none of
    // that group's entries, so a group formed above cannot be outvoted
    // by the one below.
    #[test]
    fn rule_5_the_floor_refuses_a_lower_groups_entries() {
        let record = RestartRecord {
            floor: Some(Floor {
                ballot: ballot("0", 1, 9),
                slot: "0".into(),
            }),
            ..RestartRecord::default()
        };
        let r = Restart::new(vec!["0".into(), "1".into(), "w".into()], record);
        let epochs = Epochs::default();
        epochs.set(Some(5), r.bar(), r.floor());
        assert!(!epochs.admit(Kind::Call, 1, 5).unwrap());
        epochs.set(Some(9), r.bar(), r.floor());
        assert!(epochs.admit(Kind::Call, 1, 9).unwrap());
    }

    // Rule 5, lapse: the floor lapses when its slot runs another
    // incarnation or reports neither the proposal nor its epoch; while
    // fresh, the replica then draws a fresh incarnation, which no formed
    // group names. A slot not heard, or reporting the epoch, keeps it.
    #[test]
    fn rule_5_a_floor_lapses_into_a_fresh_incarnation() {
        let none = Newest::default();
        let me = me("w", None, &none);
        let voted = || {
            let mut r = rules(&["0", "1", "w"]);
            let mut zero = heard("0", 1);
            zero.vote = Some(ballot("0", 1, 9));
            r.turn(0, &me, &slots([("0", zero)]), fixed(0));
            assert_eq!(r.floor(), 9);
            r
        };
        let mut r = voted();
        assert_eq!(
            r.turn(1, &me, &BTreeMap::new(), fixed(0)).act,
            None,
            "not heard"
        );
        let mut formed = heard("0", 1);
        formed.group_epoch = Some(9);
        assert_eq!(r.turn(2, &me, &slots([("0", formed)]), fixed(0)).act, None);
        assert_eq!(r.floor(), 9);
        for zero in [heard("0", 2), heard("0", 1)] {
            let mut r = voted();
            let turn = r.turn(1, &me, &slots([("0", zero)]), fixed(0));
            assert_eq!(turn.act, Some(Act::Fresh));
            assert_eq!((r.floor(), r.record().vote), (0, None));
            assert_eq!(r.record().heard, 9, "the epoch heard stays");
        }
        let mut r = voted();
        r.joined(9);
        let newest = config(&[&[("0", 1), ("1", 1), ("w", 1)]]);
        let in9 = Me {
            group: Some(9),
            newest: &newest,
            ..me.clone()
        };
        assert_eq!(
            r.turn(1, &in9, &slots([("0", heard("0", 2))]), fixed(0))
                .act,
            None
        );
        assert_eq!(r.floor(), 0, "in a group it lapses alone");
    }

    // Rule 6: a replica in a group that hears a newer group epoch, in a
    // report or a refusal, leaves it and joins fresh, keeping the highest
    // epoch heard; an epoch heard only in a vote never makes it leave,
    // so a replaced pod's proposal never empties a group that holds a
    // quorum.
    #[test]
    fn rule_6_a_newer_group_epoch_leaves_the_group_and_a_vote_never_does() {
        let newest = config(&[&[("0", 1), ("1", 1), ("w", 1)]]);
        let me = me("w", Some(5), &newest);
        let mut r = rules(&["0", "1", "w"]);
        let mut zero = heard("0", 1);
        zero.vote = Some(ballot("0", 1, 50));
        assert_eq!(r.turn(0, &me, &slots([("0", zero)]), fixed(0)).act, None);
        assert_eq!(r.refused(&me, 3), None, "an older epoch");
        let mut one = heard("1", 1);
        one.group_epoch = Some(7);
        assert_eq!(
            r.turn(1, &me, &slots([("1", one)]), fixed(0)).act,
            Some(Act::Leave)
        );
        assert_eq!(r.record().heard, 50);
        let mut r = rules(&["0", "1", "w"]);
        assert_eq!(r.refused(&me, 7), Some(Act::Leave));
        assert_eq!((r.record().heard, r.bar()), (7, 7));
    }
}
