use openraft::CommittedLeaderId;

use super::*;

const MS: u64 = 1_000_000;
const T: Timing = Timing {
    w: 8 * MS,
    g: 6 * MS,
    d: 10 * MS,
    m: 0,
    cap: 80 * MS,
};

fn named(ids: &[NodeId]) -> crate::baseline::Named {
    crate::baseline::Named {
        order: ids.to_vec(),
        ..Default::default()
    }
}

fn id(term: u64, index: u64) -> LogId<NodeId> {
    LogId::new(CommittedLeaderId::new(term, 1), index)
}

fn config(sets: &[&[NodeId]]) -> Config {
    let mut c = Config::default();
    for set in sets {
        c.sets.push(Fixed::from_slice(set).unwrap()).unwrap();
    }
    c
}

// A singleton's contact core counts one engine, itself, so a fault on
// a command is a majority of the engines.
#[test]
fn a_contact_of_one_counts_one_engine() {
    assert_eq!(Contact::alone(1, T).engines(), 1);
}

/// Voters 1..=n in one configuration.
/// Names `v` the baseline from 0 in `c`'s view and records a committed
/// verdict that agreed with it: in a set of two engines, a mismatch
/// with it diverges a resuming voter.
fn trust(c: &mut Contact, v: NodeId) {
    let named = crate::baseline::Named {
        order: vec![v],
        key: c.own.key.unwrap_or_default(),
        versions: c.own.versions.unwrap_or_default(),
    };
    let _ = c.baselines.push(Order::new(0, &named, false));
    let _ = c.verified.push(v);
}

fn mesh(n: u64) -> Vec<Contact> {
    let ids: std::vec::Vec<_> = (1..=n).collect();
    (1..=n)
        .map(|me| {
            let mut c = Contact::new(me, Role::Engine, T);
            c.set_config(config(&[&ids]), &[]);
            c
        })
        .collect()
}

/// Every voter reports at `now`; a report crosses unless its link is
/// cut, and arrives at once.
fn round(cs: &mut [Contact], now: u64, cut: &[(NodeId, NodeId)]) {
    let mut sent = std::vec::Vec::new();
    for c in cs.iter_mut() {
        let from = c.me;
        c.period(now, |to, r| sent.push((from, to, r.clone())));
    }
    for (from, to, r) in sent {
        if cut.contains(&(from, to)) || cut.contains(&(to, from)) {
            continue;
        }
        if let Some(c) = cs.iter_mut().find(|c| c.me == to) {
            c.fold(&r, now, now);
        }
    }
}

fn rounds(cs: &mut [Contact], from: u64, to: u64, cut: &[(NodeId, NodeId)]) {
    for now in (from..=to).step_by(PERIOD as usize) {
        round(cs, now, cut);
    }
}

// A diverged, built engine asks to resync while a donor commits on its
// key. The leader commits the resync while the voters it hears other
// than that engine are a majority of every set, another engine of its
// key commits, and every other engine is heard, built and not filling,
// and committing, withdrawn, or diverged and waiting for its own: one
// down, filling or unbuilt holds it, so a resync never takes a second
// engine out at once.
#[test]
fn a_resync_needs_a_quorum_without_the_engine_and_a_donor() {
    let mut cs = mesh(5);
    super::departures::built(&mut cs);
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(!cs[3].ask_resync(20 * MS), "not diverged");
    cs[3].diverge();
    cs[1].diverge();
    cs[2].withdraw(0);
    rounds(&mut cs, 22 * MS, 40 * MS, &[]);
    assert!(cs[3].ask_resync(40 * MS));
    rounds(&mut cs, 42 * MS, 60 * MS, &[]);
    assert_eq!(
        cs[0].grant(60 * MS, &[]),
        [(4, Class::Resync)],
        "3 is withdrawn"
    );
    cs[2].resume();
    rounds(&mut cs, 62 * MS, 80 * MS, &[]);
    assert_eq!(
        cs[0].grant(80 * MS, &[]),
        [(4, Class::Resync)],
        "2 is diverged"
    );
    cs[2].set_built(true, true);
    rounds(&mut cs, 81 * MS, 81 * MS, &[]);
    assert_eq!(cs[0].grant(81 * MS, &[]), [], "3 is filling");
    cs[2].set_built(true, false);
    let five: std::vec::Vec<_> = (1..=4).map(|v| (5, v)).collect();
    rounds(&mut cs, 82 * MS, 100 * MS, &five);
    assert_eq!(cs[0].grant(100 * MS, &[]), [], "5 is down");
    cs[4].set_built(false, false);
    rounds(&mut cs, 102 * MS, 120 * MS, &[]);
    assert_eq!(cs[0].grant(120 * MS, &[]), [], "5 is unbuilt");
    for k in [0, 2, 4] {
        cs[k].set_built(true, false);
        cs[k].diverge();
    }
    rounds(&mut cs, 122 * MS, 140 * MS, &[]);
    assert_eq!(cs[0].grant(140 * MS, &[]), [], "no donor commits");
    cs[3].set_built(false, false);
    assert!(!cs[3].resync(140 * MS), "an unbuilt one joins as it does");
}

// 1, 2 and 3 of five, or 1 and 2 of three, diverge, and 1 leaves for its
// resync and never comes back. The next waits for it up to the gate's bound
// and then goes, where the voters left without it are a majority. In a set
// of three they are not: the sound engine would lose its quorum.
#[test]
fn a_resync_goes_on_past_one_that_never_comes_back() {
    let bound = 70 * MS + crate::depart::T_GATE;
    for (n, passes) in [(5, vec![(2, Class::Resync)]), (3, vec![])] {
        let mut cs = mesh(n);
        super::departures::built(&mut cs);
        rounds(&mut cs, 0, 20 * MS, &[]);
        let diverged = n as usize / 2 + 1;
        for c in &mut cs[..diverged] {
            c.diverge();
        }
        rounds(&mut cs, 22 * MS, 40 * MS, &[]);
        for c in &mut cs[..diverged] {
            assert!(c.ask_resync(40 * MS));
        }
        rounds(&mut cs, 42 * MS, 60 * MS, &[]);
        let last = n as usize - 1;
        assert_eq!(cs[last].grant(60 * MS, &[]), [(1, Class::Resync)]);
        let departure = crate::depart::Departure {
            voter: 1,
            class: Class::Resync,
            apply_ns: 70 * MS,
        };
        for c in &mut cs {
            c.note_departure(id(1, 9), departure, true);
        }
        let gone: std::vec::Vec<_> = (2..=n).map(|v| (1, v)).collect();
        rounds(&mut cs, bound - 40 * MS, bound - PERIOD, &gone);
        let granted = [(1, Class::Resync)];
        assert_eq!(cs[last].grant(bound - 1, &granted), [], "{n}: in its turn");
        rounds(&mut cs, bound, bound, &gone);
        assert_eq!(cs[last].grant(bound, &granted), passes, "{n}");
    }
}

// At N = 3, 2 is diverged and 3 withdrawn by a late tick, so only 1
// commits: 3's mismatch with 1 alone diverges nobody. 2 resyncs beside
// 1 and 3, which keep their stores and votes, and once its fresh
// incarnation commits, 3 resumes on a unit equal to both, so 1 does
// not commit alone from then on.
#[test]
fn a_diverged_engine_resyncs_beside_a_withdrawn_one_which_then_resumes() {
    let mut cs = mesh(3);
    super::departures::built(&mut cs);
    rounds(&mut cs, 0, 20 * MS, &[]);
    cs[1].diverge();
    cs[2].withdraw(0);
    rounds(&mut cs, 22 * MS, 40 * MS, &[]);
    assert!(cs[1].ask_resync(40 * MS));
    rounds(&mut cs, 42 * MS, 60 * MS, &[]);
    assert_eq!(cs[0].grant(60 * MS, &[]), [(2, Class::Resync)]);
    cs[1] = restarted(&cs[1]);
    cs[1].set_config(config(&[&[1, 2, 3]]), &[]);
    super::departures::built(&mut cs[1..2]);
    for c in &mut cs[..2] {
        c.set_status(&TICK, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
        c.record_unit(unit(TICK.index, 5));
    }
    cs[2].await_unit(&TICK, Unit::at(TICK.index, TICK.start));
    round(&mut cs, 62 * MS, &[]);
    cs[2].record_unit(unit(TICK.index, 5));
    rounds(&mut cs, 64 * MS, 80 * MS, &[]);
    assert_eq!(cs[2].withdrawn(), None, "3 resumed");
}

// Amid a roll to another key: 1 commits the key in force, 3 withholds for
// its key alone, and 2, of 3's key, diverged and has no committer of its
// own key. Its resync passes all the same, since it joins again on the
// leader's snapshot, which holds no key's state apart. An engine that is
// down holds it.
#[test]
fn a_resync_passes_while_the_engines_run_two_keys() {
    let mut cs = mesh(3);
    super::departures::built(&mut cs);
    let versions = crate::report::Versions::default();
    for (n, c) in cs.iter_mut().enumerate() {
        c.set_revision(u64::from(n > 0));
        c.follow(Change::Committed(&naming(&[1], 0, 0, 1)), 0);
        if n > 0 {
            c.set_identity([1; 32], versions, [0; 32]);
        }
    }
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(cs[2].version_mismatch(20 * MS) && !cs[0].version_mismatch(20 * MS));
    cs[1].diverge();
    rounds(&mut cs, 22 * MS, 40 * MS, &[]);
    assert!(cs[1].ask_resync(40 * MS));
    rounds(&mut cs, 42 * MS, 60 * MS, &[]);
    assert_eq!(cs[0].grant(60 * MS, &[]), [(2, Class::Resync)]);
    cs[2].set_processed(None, None);
    rounds(&mut cs, 62 * MS, 70 * MS, &[]);
    assert_eq!(cs[0].grant(70 * MS, &[]), [], "3 runs no tick yet");
    cs[2].set_processed(Some(70 * MS), None);
    cs[2].set_built(false, false);
    rounds(&mut cs, 72 * MS, 80 * MS, &[]);
    assert_eq!(cs[0].grant(80 * MS, &[]), [], "3 fills");
}

// 1 and 2 are withdrawn while 3, whose input differs, still commits,
// as when 3 diverged and the others fell behind. Each compares its
// unit with 3's alone and finds it different: one peer is no majority
// of three engines, so neither diverges, resumes or asks a resync, and
// the divergence does not cascade into the engines that are right.
#[test]
fn two_withdrawn_engines_never_resync_on_a_lone_committer_that_differs() {
    let mut cs = mesh(3);
    super::departures::built(&mut cs);
    cs[0].withdraw(0);
    cs[1].withdraw(0);
    cs[2].set_status(&TICK, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
    cs[2].record_unit(unit(TICK.index, 6));
    for c in &mut cs[..2] {
        c.await_unit(&TICK, Unit::at(TICK.index, TICK.start));
    }
    round(&mut cs, 0, &[]);
    for c in &mut cs[..2] {
        c.record_unit(unit(TICK.index, 5));
    }
    rounds(&mut cs, 2 * MS, 20 * MS, &[]);
    for c in &mut cs[..2] {
        assert!(!c.diverged());
        assert_eq!(c.withdrawn(), Some(0));
        assert!(!c.ask_resync(20 * MS));
    }
}

// 1 is in shadow, and its unit differs from that of 2, the only one that
// commits. On air on the set's state, 2 outvotes it. On air by its rank
// alone, its own state in doubt, 2 does not: a naming puts it first before.
#[test]
fn a_lone_engine_on_air_outvotes_one_in_shadow_unless_in_doubt_itself() {
    for in_doubt in [false, true] {
        let mut cs = mesh(3);
        super::departures::built(&mut cs);
        cs[0].set_shadow(true);
        cs[0].set_status(&TICK, Kind::Withheld, 0, 0, Ids::new(), u64::MAX);
        if in_doubt {
            cs[1].missed(1);
        }
        cs[1].set_status(&TICK, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
        cs[1].record_unit(unit(TICK.index, 5));
        cs[0].await_unit(&TICK, Unit::at(TICK.index, TICK.start));
        round(&mut cs, 0, &[]);
        cs[0].record_unit(unit(TICK.index, 6));
        assert_eq!(cs[0].diverged(), !in_doubt);
    }
}

// In a set of two engines the one committing peer outvotes a resuming
// engine only as the baseline in force and once a committed verdict
// agreed with it: a fresh or rebuilt baseline leaves it withdrawn.
#[test]
fn a_two_engine_mismatch_diverges_only_against_a_verified_baseline() {
    for (verified, diverged) in [(false, false), (true, true)] {
        let mut cs = mesh(2);
        trust(&mut cs[0], 2);
        if !verified {
            cs[0].verified.clear();
        }
        cs[1].set_built(true, false);
        cs[0].withdraw(0);
        cs[1].set_status(&TICK, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
        cs[1].record_unit(unit(TICK.index, 5));
        cs[0].await_unit(&TICK, Unit::at(TICK.index, TICK.start));
        round(&mut cs, 0, &[]);
        cs[0].record_unit(unit(TICK.index, 6));
        assert_eq!(cs[0].diverged(), diverged, "{verified}");
        assert_eq!(cs[0].withdrawn(), Some(0), "{verified}");
        let compared = cs[0].unit_resume(&TICK, Unit::at(TICK.index, TICK.start));
        let expect = match diverged {
            true => crate::verify::Resume::Diverged,
            false => crate::verify::Resume::Wait,
        };
        assert_eq!(compared, expect, "{verified}");
    }
}

#[test]
fn a_naming_with_no_baseline_leaves_the_set_unnamed() {
    let mut c = Contact::new(1, Role::Engine, T);
    assert!(!c.unnamed(0), "nothing named yet");
    let none = crate::baseline::Named::default();
    let _ = c.baselines.push(Order::new(0, &none, false));
    assert!(c.unnamed(0) && c.baseline(0).is_none());
    let one = crate::baseline::Named {
        order: vec![2],
        ..none
    };
    let _ = c.baselines.push(Order::new(5, &one, false));
    assert!(!c.unnamed(5));
}

// An engine that reports its state unbuilt, as while it rebuilds, or
// diverged is verified again only by a later verdict.
#[test]
fn an_unbuilt_or_diverged_report_clears_verified() {
    for diverge in [false, true] {
        let mut cs = mesh(2);
        cs[1].set_built(true, false);
        let _ = cs[0].verified.push(2);
        round(&mut cs, 0, &[]);
        assert!(cs[0].verified(2));
        match diverge {
            true => cs[1].diverge(),
            false => cs[1].set_built(false, false),
        }
        round(&mut cs, 2 * MS, &[]);
        assert!(!cs[0].verified(2), "{diverge}");
    }
}

// Engine 0 has no memory. It starts from the initial one once it heard for
// NO_DONOR of no engine that has one or fills one from a copy, directly or
// through another voter, while it hears a majority and no `Restart` is still to
// apply.
#[test]
fn an_engine_without_a_memory_starts_anew_once_no_engine_has_one() {
    let long = NO_DONOR / MS;
    let asks = |donor: [bool; 2], cut: &[(NodeId, NodeId)], restart: Option<u64>, ms: u64| {
        let mut cs = mesh(3);
        super::departures::built(&mut cs);
        cs[0].set_built(false, false);
        cs[1].set_built(donor[0], false);
        cs[1].set_filling(donor[1]);
        cs[2].set_built(false, false);
        cs[0].restart = restart;
        for ms in (0..=ms).step_by(2) {
            round(&mut cs, ms * MS, cut);
            cs[0].ask_first(ms * MS);
        }
        cs[0].place_reset(0)
    };
    let (none, built, fills) = ([false; 2], [true, false], [false, true]);
    assert!(asks(none, &[], None, long + 20));
    assert!(!asks(none, &[], None, long - 20), "too soon");
    for donor in [built, fills] {
        assert!(!asks(donor, &[], None, long + 20), "heard");
        assert!(!asks(donor, &[(2, 1)], None, long + 20), "relayed");
        assert!(asks(donor, &[(2, 1), (2, 3)], None, long + 50), "gone");
    }
    assert!(!asks(none, &[(2, 1), (3, 1)], None, long + 20), "alone");
    assert!(!asks(none, &[], Some(u64::MAX), long + 20), "to apply");
    assert!(asks(none, &[], Some(0), long + 20), "applied");
}
// The second counts anew once a donor is heard again: one silent twice for
// less than that keeps the only memory.
#[test]
fn a_donor_heard_again_restarts_the_second_without_one() {
    let mut cs = mesh(3);
    super::departures::built(&mut cs);
    cs[0].set_built(false, false);
    cs[2].set_built(false, false);
    let cut = [(2, 1), (2, 3)];
    for ms in (0..=1_500).step_by(2) {
        let silent = (100..600).contains(&ms) || ms >= 1_000;
        round(&mut cs, ms * MS, if silent { &cut } else { &[] });
        cs[0].ask_first(ms * MS);
    }
    assert!(!cs[0].place_reset(0));
}

// A diverged engine with no donor committing on its key rebuilds in
// place: built, withdrawn from tick 0 and no longer diverged, so a
// naming may pick it. Beside a donor it rebuilds nothing, an unbuilt
// one joins as it does, and one whose `Departure` is in the log leaves. One
// that waits for it goes on, and asks no more for a resync.
#[test]
fn a_diverged_engine_without_a_donor_rebuilds_in_place() {
    let mut cs = mesh(3);
    super::departures::built(&mut cs);
    cs[0].diverge();
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(!cs[0].rebuild(20 * MS), "beside a donor");
    cs[1].diverge();
    cs[2].diverge();
    cs[0].set_built(false, false);
    rounds(&mut cs, 22 * MS, 40 * MS, &[]);
    assert!(!cs[0].rebuild(40 * MS), "unbuilt");
    cs[0].set_built(true, false);
    assert!(cs[0].rebuild(40 * MS));
    assert!(!cs[0].diverged() && cs[0].withdrawn() == Some(0));
    assert!(cs[0].lost, "its own state is not shown to be the set's");
    assert!(!cs[0].rebuild(40 * MS), "once");
    cs[1].depart(Some(Class::Resync), true);
    let granted = Departure {
        voter: 2,
        class: Class::Resync,
        apply_ns: 50 * MS,
    };
    cs[1].departures.push((id(1, 9), granted, false)).unwrap();
    assert!(!cs[1].rebuild(40 * MS), "it leaves");
    cs[1].departures.clear();
    assert!(cs[1].rebuild(40 * MS) && cs[1].departing.is_none());
    cs[1].diverge();
    cs[1].depart(Some(Class::Roll), true);
    assert!(cs[1].rebuild(40 * MS) && cs[1].departing.is_some());
    cs[2].set_contradicted(true);
    assert!(!cs[2].rebuild(40 * MS), "its timeline contradicts the log");
    cs[2].set_contradicted(false);
    assert!(cs[2].rebuild(40 * MS));
    // The set's state replaces the one a decision contradicted.
    cs[2].set_contradicted(true);
    cs[2].took_state(0);
    cs[2].diverge();
    assert!(cs[2].rebuild(40 * MS));
}

// Entry 9 applies at 100 ms, 2 held it in time and 1 did not. Where 2
// diverged before that point, no tick with the entry went out, and it does
// not stand for 2, whatever diverges 2 again later. Where 2 diverged after
// it, one may have. Once 2 took the set's state, its divergence is over.
#[test]
fn an_engine_that_diverged_before_an_entry_applied_does_not_count() {
    let (a, nine) = (100 * MS, id(1, 9));
    for (diverges, counts) in [(90 * MS, false), (110 * MS, true)] {
        let mut cs = mesh(3);
        super::departures::built(&mut cs);
        cs[1].committed(nine, a, None, 0);
        for now in (0..=120 * MS).step_by(PERIOD as usize) {
            for c in &mut cs {
                c.set_processed(Some(now), None);
            }
            if now >= diverges {
                cs[1].diverge();
            }
            if now == a + PERIOD {
                cs[0].committed(nine, a, None, now);
            }
            rounds(&mut cs, now, now, &[]);
        }
        for c in &cs[..2] {
            assert_eq!(c.applied_by_some(9, a, 120 * MS), counts, "{}", c.me);
        }
        cs[1].took_state(0);
        assert!(cs[1].applied_by_some(9, a, 120 * MS));
    }
}

// A lone voter can have a majority in its current group. Readiness
// requires contact with a majority of the configured voters.
#[test]
fn a_lone_first_voter_is_short_of_a_configured_majority() {
    for configured in [3, 5, 7] {
        for heard in 1..=configured {
            let mut cs = mesh(configured);
            cs.iter_mut()
                .for_each(|c| c.set_booked(configured as usize));
            if heard == 1 {
                cs[0].set_config(config(&[&[1]]), &[]);
            }
            rounds(&mut cs[..heard as usize], 0, 20 * MS, &[]);
            (2..=configured).for_each(|id| cs[0].name(id, &(id - 1).to_string()));
            if heard == 1 {
                assert!(cs[0].majority_contact(20 * MS));
            }
            assert_eq!(
                cs[0].booked_majority(20 * MS),
                2 * heard > configured,
                "{heard} of {configured} heard"
            );
        }
    }
}

// Reports can arrive before admission. Only promotion changes
// whether those same reports count toward initial readiness.
#[test]
fn a_group_of_one_is_not_ready_on_the_learners_it_hears() {
    let mut cs = mesh(3);
    cs.iter_mut().for_each(|c| c.set_booked(3));
    cs[0].set_booking(&[2, 3]);
    cs[0].set_config(config(&[&[1]]), &[]);
    rounds(&mut cs, 0, 20 * MS, &[]);
    (2..=3).for_each(|id| cs[0].name(id, &(id - 1).to_string()));
    assert!(cs[0].majority_contact(20 * MS) && cs[0].in_contact(3, 20 * MS));
    assert!(!cs[0].booked_majority(20 * MS), "before admission");
    cs[0].set_config(config(&[&[1]]), &[2, 3]);
    assert!(!cs[0].booked_majority(20 * MS), "before promotion");
    cs[0].set_config(config(&[&[1, 2, 3]]), &[]);
    assert!(cs[0].booked_majority(20 * MS));
}

/// The next process of `c`'s voter on its store.
fn restarted(c: &Contact) -> Contact {
    let mut next = Contact::new(c.me, c.own.role, T);
    next.set_process(c.process + 1);
    next
}

fn echo(c: &mut Contact, from: NodeId, seq: u64, now: u64) {
    c.period(now, |_, _| {});
    let mut r = report(from, seq, &[], None);
    r.config = c.config.clone();
    r.sent_at = now;
    r.echo = Some(Echo {
        process: 0,
        seq: c.seq(),
        received_at: now,
        silent_at: Some(0),
    });
    c.fold(&r, now, now);
}

// Two incarnations of one slot, both heard within w during a swap,
// count as that slot once: of five configured voters, slot 0 hearing slot 1
// before and after its restart is two, short of a majority, and a
// third slot heard makes it.
#[test]
fn a_slot_heard_in_two_incarnations_counts_once() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.set_booked(5);
    c.set_config(config(&[&[1, 2, 3, 4, 5], &[1, 12, 3, 4, 5]]), &[]);
    echo(&mut c, 2, 1, MS);
    echo(&mut c, 12, 1, 2 * MS);
    c.name(12, "1");
    c.name(2, "1");
    assert!(c.in_contact(2, 2 * MS) && c.in_contact(12, 2 * MS));
    assert!(!c.booked_majority(2 * MS), "slot 1 twice");
    echo(&mut c, 3, 1, 3 * MS);
    c.name(3, "2");
    assert!(c.booked_majority(3 * MS));
}

// Each peer's slot is the one its own `Hello` names: the old
// incarnation of slot 1 accepted after the new one leaves the new one
// counted once the old one falls silent.
#[test]
fn a_new_incarnation_counts_after_the_old_one_is_accepted_again() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.set_booked(5);
    c.set_config(config(&[&[1, 2, 3, 4, 5], &[1, 12, 3, 4, 5]]), &[]);
    echo(&mut c, 12, 1, MS);
    c.name(12, "1");
    echo(&mut c, 2, 1, MS);
    c.name(2, "1");
    let later = 2 * MS + T.silence();
    echo(&mut c, 12, 2, later);
    echo(&mut c, 3, 1, later);
    c.name(3, "2");
    assert!(!c.in_contact(2, later) && c.in_contact(12, later));
    assert!(c.booked_majority(later), "slots 0, 1 and 2 of five");
}

// A core comes from a built engine of the joiner's key and config
// hash, heard and not diverged; a committing one before a withdrawn
// one of a lower id.
#[test]
fn the_donor_is_a_built_engine_of_the_joiners_key_committing_first() {
    let mut cs = mesh(7);
    cs[5] = Contact::new(6, Role::Witness, T);
    cs[5].set_config(config(&[&[1, 2, 3, 4, 5, 6, 7]]), &[]);
    for c in cs.iter_mut() {
        c.set_identity([1; 32], Default::default(), [7; 32]);
        c.set_built(true, false);
        c.set_processed(Some(MS), None);
    }
    cs[0].set_built(false, false);
    cs[1].withdraw(0);
    cs[2].set_identity([2; 32], Default::default(), [7; 32]);
    cs[3].diverge();
    cs[6].set_identity([1; 32], Default::default(), [8; 32]);
    rounds(&mut cs, 0, 10 * MS, &[]);
    assert_eq!(cs[0].donor(10 * MS), Some(5));
    // A witness and an engine of another config hash give none.
    cs[4].set_built(false, false);
    cs[1].set_built(false, false);
    rounds(&mut cs, 12 * MS, 14 * MS, &[]);
    assert_eq!(cs[0].donor(14 * MS), None);
    cs[1].set_built(true, false);
    rounds(&mut cs, 16 * MS, 20 * MS, &[]);
    assert_eq!(cs[0].donor(20 * MS), Some(2), "withdrawn, still built");
    let silent = 20 * MS + T.silence() + PERIOD;
    rounds(&mut cs, 22 * MS, silent, &[(1, 2)]);
    assert_eq!(cs[0].donor(silent), None);
    assert_eq!(
        cs[1].donor(silent),
        None,
        "no other built engine of its key"
    );
}

// Tick 0 of a 50p output with M = 10 ms: ends at 20 ms, due at 30 ms.
const END: u64 = 20 * MS;
const DUE: u64 = 30 * MS;

#[test]
fn a_follower_cut_off_is_fenced_and_the_rest_keep_passing() {
    let mut cs = mesh(3);
    rounds(&mut cs, 0, DUE, &[(3, 1), (3, 2)]);
    let passed: std::vec::Vec<_> = cs.iter().map(|c| c.passed(0, END, DUE, DUE)).collect();
    assert_eq!(passed, [true, true, false]);
}

#[test]
fn only_echoes_of_reports_sent_at_or_after_end_minus_w_count() {
    let mut cs = mesh(3);
    // Every link cut from just before end - w: the last echoes are of
    // reports sent before it.
    let all = [(1, 2), (1, 3), (2, 3)];
    rounds(&mut cs, 0, END - T.w - PERIOD, &[]);
    rounds(&mut cs, END - T.w, DUE, &all);
    assert!(cs.iter().all(|c| !c.passed(0, END, DUE, DUE)));
    // A tick that ends one period earlier passed on the same echoes.
    let end = END - 2 * PERIOD;
    assert!(cs.iter().all(|c| c.passed(0, end, DUE, DUE)));
}

#[test]
fn an_echo_from_a_voter_that_held_this_one_silent_after_due_minus_g_does_not_count() {
    let mut cs = mesh(3);
    rounds(&mut cs, 0, 10 * MS, &[]);
    // 3 is cut off for longer than w + D, so 1 and 2 hold it silent,
    // then heals before the tick ends.
    let away = [(3, 1), (3, 2)];
    rounds(&mut cs, 12 * MS, 12 * MS + T.silence() + PERIOD, &away);
    let back = 12 * MS + T.silence() + 2 * PERIOD;
    rounds(&mut cs, back, back + 10 * MS, &[]);
    let end = back;
    // Silence ended at `back`: a tick due within g after it is not
    // passed on 3, one due later is.
    assert!(!cs[2].passed(0, end, back + T.g, back + 10 * MS));
    assert!(cs[2].passed(0, end, back + T.g + 1, back + 10 * MS));
    assert!(cs[0].passed(0, end, back + T.g, back + 10 * MS));
}

// Every report carries what the restart rules read of its sender.
#[test]
fn a_report_carries_its_senders_standing() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.set_config(config(&[&[1, 2, 3]]), &[]);
    let standing = Standing {
        incarnation_seq: 7,
        group_epoch: Some(9),
        vote: None,
        held: true,
        leads: true,
        leader: true,
    };
    c.set_standing(standing);
    let mut sent = Vec::new();
    c.period(0, |_, r| sent.push(r.standing));
    assert_eq!(sent, [standing; 2]);
}

// A report tells its addressee whether the sender's newest
// configuration names the addressee's incarnation, voter or learner.
#[test]
fn a_report_says_how_the_senders_configuration_names_its_addressee() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.set_config(config(&[&[1, 2]]), &[3]);
    c.set_booking(&[4]);
    c.set_names([(2, Names::This), (3, Names::Another)]);
    let mut sent = Vec::new();
    c.period(0, |to, r| sent.push((to, r.names)));
    sent.sort_by_key(|s| s.0);
    let named = [(2, Names::This), (3, Names::Another), (4, Names::Unnamed)];
    assert_eq!(sent, named);
}

#[test]
fn a_voter_outside_every_configuration_stops_reporting() {
    let mut c = Contact::new(4, Role::Engine, T);
    c.set_config(config(&[&[1, 2, 3]]), &[]);
    let mut sent = 0;
    c.period(0, |_, _| sent += 1);
    assert_eq!(sent, 0);
    // A learner reports.
    c.set_config(config(&[&[1, 2, 3]]), &[4]);
    c.period(PERIOD, |_, _| sent += 1);
    assert_eq!(sent, 3);
}

// Every configuration change that replaces a member frees its slot:
// without that, the slots run out after as many replacements as a
// report relays and the newest member is never heard.
#[test]
fn a_replaced_member_leaves_its_slot_to_the_replacement() {
    let mut c = Contact::new(1, Role::Engine, T);
    for round in 0..2 * crate::report::HEARD as u64 {
        let (two, three) = (2 + 2 * round, 3 + 2 * round);
        c.set_config(config(&[&[1, two, three]]), &[]);
        for (seq, from) in [(1, two), (2, three)] {
            c.fold(&report(from, seq, &[], None), MS, MS);
            assert!(c.heard(from).is_some(), "member {from} heard");
        }
    }
    assert_eq!(c.peers.len(), 2);
}

#[test]
fn a_voter_restarted_on_its_store_is_heard_at_once() {
    let mut cs = mesh(3);
    rounds(&mut cs, 0, 100 * MS, &[]);
    // 3 restarts 50 ms later: the same id, a new core. Its clock may have been
    // set meanwhile, so no exchange with the process before places it.
    let back = 150 * MS;
    assert!(!cs[0].peer(3).unwrap().exchanges.is_empty());
    cs[2] = restarted(&cs[2]);
    cs[2].set_config(config(&[&[1, 2, 3]]), &[]);
    // With 1 and 2 cut apart, each needs 3 for a majority.
    round(&mut cs, back, &[(1, 2)]);
    assert!(!cs[0].silent(3, back), "its first report counts");
    assert!(cs[0].peer(3).unwrap().exchanges.is_empty());
    round(&mut cs, back + PERIOD, &[(1, 2)]);
    let end = back + 2 * PERIOD;
    let due = end + 10 * MS;
    assert!(cs[2].passed(0, end, due, back + PERIOD));
    // 3's echo counts for ticks due past what the process before it may
    // have told.
    let now = back + 3 * PERIOD;
    rounds(&mut cs, back + 2 * PERIOD, now, &[(1, 2)]);
    let later = back + 2 * PERIOD + 3 * T.g;
    assert!(!cs[0].passed(0, end, later, now));
    assert!(cs[0].passed(0, end, later + 1, now));
    // An echo of a report of the earlier process is no round trip.
    let longest = |p: &Peer| p.rtt.total().quantile(1_000_000);
    assert!(cs[2].peers.iter().all(|p| longest(p) < Some(MS)));
}

// A leader adds an incarnation only once a quorum was heard after it
// first heard it: after a minority loss the rest keep reporting and
// pass at once; after a majority loss only the leader is heard since.
#[test]
fn a_quorum_heard_after_an_instant_outlived_it() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.set_config(config(&[&[1, 2, 3]]), &[]);
    c.fold(&report(2, 1, &[], None), 10 * MS, 10 * MS);
    assert!(!c.heard_after(20 * MS), "a majority lost before 20");
    c.fold(&report(3, 1, &[], None), 30 * MS, 30 * MS);
    assert!(!c.heard_after(20 * MS), "one-way arrival");
    echo(&mut c, 3, 2, 30 * MS);
    assert!(c.heard_after(20 * MS), "a majority heard since 20");
    assert!(!c.heard_after(30 * MS), "only the leader heard since 30");
}

/// A report from `from` that lists `listed` and knows `committed`.
fn report(
    from: NodeId,
    seq: u64,
    listed: &[(LogId<NodeId>, u64)],
    committed: Option<LogId<NodeId>>,
) -> Report {
    let mut r = Report {
        from,
        seq,
        committed,
        ..Report::default()
    };
    for &(log_id, apply_ns) in listed {
        let retimes = false;
        r.listed
            .push(Listed {
                log_id,
                apply_ns,
                retimes,
            })
            .unwrap();
    }
    r
}

fn held(c: &Contact, log_id: LogId<NodeId>) -> Option<Held> {
    c.known()
        .iter()
        .find(|k| k.log_id == log_id)
        .map(|k| k.held)
}

// An entry at 100 ms has its apply deadline at 100 - w - 2g = 80 ms.
const A: u64 = 100 * MS;
const DEADLINE: u64 = A - 20 * MS;

#[test]
fn a_commit_known_before_the_deadline_holds_the_entry_in_time() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.stored(id(1, 5), A, None, 10 * MS);
    assert_eq!(held(&c, id(1, 5)), Some(Held::Awaited));
    c.committed(id(1, 5), A, None, DEADLINE - 1);
    assert_eq!(held(&c, id(1, 5)), Some(Held::InTime));
    assert!(!c.in_doubt(A, DEADLINE));
}

// An entry that builds the lane is held in time only where the lane
// is built by its deadline, so that the leader decides one no engine
// built on in time.
#[test]
fn a_building_entry_is_in_time_only_with_the_lane_built_by_its_deadline() {
    for built in [false, true] {
        let mut c = Contact::new(1, Role::Engine, T);
        c.stored(id(1, 5), A, None, 10 * MS);
        c.committed(id(1, 5), A, None, 20 * MS);
        c.set_building(vec![5], 20 * MS);
        assert_eq!(held(&c, id(1, 5)), Some(Held::InTime));
        if built {
            c.set_building(Vec::new(), DEADLINE - 1);
        }
        c.period(DEADLINE, |_, _| {});
        let held = held(&c, id(1, 5));
        assert_eq!(
            held,
            Some(if built {
                Held::InTime
            } else {
                Held::Unresolved
            })
        );
        assert_eq!(c.unresolved_here().count(), usize::from(!built));
    }
    // Told after its deadline passed, the entry is held unresolved at
    // once.
    let mut c = Contact::new(1, Role::Engine, T);
    c.committed(id(1, 5), A, None, 20 * MS);
    c.set_building(vec![5], DEADLINE);
    assert_eq!(held(&c, id(1, 5)), Some(Held::Unresolved));
}

#[test]
fn a_commit_known_at_the_deadline_leaves_the_entry_unresolved() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.stored(id(1, 5), A, None, 10 * MS);
    c.committed(id(1, 5), A, None, DEADLINE);
    assert_eq!(held(&c, id(1, 5)), Some(Held::Unresolved));
    assert!(c.in_doubt(A, DEADLINE));
    assert!(!c.in_doubt(A - 1, DEADLINE));
    // Its reducer holds the entry; one held in time it applies.
    c.committed(id(1, 6), A, None, DEADLINE - 1);
    assert_eq!(c.unresolved_here().collect::<Vec<_>>(), [5]);
}

#[test]
fn an_entry_first_learned_after_its_deadline_is_unresolved_with_its_commit() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.fold(
        &report(2, 1, &[(id(1, 5), A)], Some(id(1, 5))),
        DEADLINE + 1,
        DEADLINE + 1,
    );
    assert_eq!(held(&c, id(1, 5)), Some(Held::Unresolved));
}

#[test]
fn a_report_folded_after_it_arrived_is_judged_at_its_arrival() {
    let mut c = Contact::new(1, Role::Engine, T);
    let listing = report(2, 1, &[(id(1, 5), A)], Some(id(1, 5)));
    c.fold(&listing, DEADLINE, DEADLINE - 1);
    assert_eq!(held(&c, id(1, 5)), Some(Held::Unresolved));
}

// The leader never reaches 1. 2 lists the entry and reports it committed
// before the deadline, but 1's reducer applies only what its own log
// committed.
#[test]
fn a_commit_learned_only_from_the_other_follower_leaves_the_entry_unresolved() {
    let mut c = Contact::new(1, Role::Engine, T);
    let listing = report(2, 1, &[(id(1, 5), A)], Some(id(1, 6)));
    c.fold(&listing, DEADLINE - 1, DEADLINE - 1);
    assert_eq!(held(&c, id(1, 5)), Some(Held::Awaited));
    c.period(DEADLINE, |_, _| {});
    assert_eq!(held(&c, id(1, 5)), Some(Held::Unresolved));
    assert!(c.in_doubt(A, DEADLINE));
    // Its own log's commit in time counts, also after the listing.
    let mut c = Contact::new(1, Role::Engine, T);
    c.fold(&listing, 10 * MS, 10 * MS);
    c.committed(id(1, 5), A, None, DEADLINE - 1);
    assert_eq!(held(&c, id(1, 5)), Some(Held::InTime));
}

#[test]
fn the_committed_entry_at_an_index_drops_the_others() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.stored(id(1, 5), A, None, 10 * MS);
    c.committed(id(2, 5), A + MS, None, 20 * MS);
    assert_eq!(held(&c, id(1, 5)), None, "overwritten, never committed");
    assert_eq!(held(&c, id(2, 5)), Some(Held::InTime));
    // A commit with no apply point drops them too.
    c.fold(&report(2, 2, &[(id(2, 6), A)], None), 21 * MS, 21 * MS);
    c.note_commit(id(3, 6));
    assert_eq!(held(&c, id(2, 6)), None);
}

// The old leader 1 stored X at index 5 on itself and on 2, and lost
// it. A new leader's entries overwrite X on 1 from index 5, and 1's
// commit index passes 5 in one step; 2, cut off from the new leader,
// still stores X with a commit index below 5.
#[test]
fn an_entry_the_log_overwrote_is_never_listed_with_a_later_commit() {
    let mut cs = mesh(2);
    // Its apply deadline is at 30 ms.
    let x = id(1, 5);
    for c in &mut cs {
        c.note_commit(id(1, 4));
        c.stored(x, 50 * MS, None, 10 * MS);
    }
    round(&mut cs, 10 * MS, &[]);
    assert_eq!(held(&cs[1], x), Some(Held::Awaited));
    cs[0].truncated(5);
    cs[0].note_commit(id(2, 6));
    rounds(&mut cs, 12 * MS, 20 * MS, &[]);
    assert_eq!(held(&cs[1], x), Some(Held::Awaited), "not committed");
    // 2 still lists x under its stale view of 1's commit index; 1
    // does not learn it again.
    assert_eq!(held(&cs[0], x), None);
}

fn stored_entry(
    log_id: LogId<NodeId>,
    floor_ns: u64,
    apply_at: u64,
) -> openraft::Entry<crate::TypeConfig> {
    use crate::entry::{Body, CommandId, Envelope, Late, Principal, Receipt, Stamp, When};
    let envelope = Envelope {
        id: CommandId([0; 16]),
        idem: None,
        principal: Principal::default(),
        name: "cut".into(),
        digest: [0; 32],
        args: vec![],
        requested: When::Immediate,
        late: Late::Earliest,
        expires: None,
        preempt: false,
        received: Receipt { replica: 1, tai: 0 },
    };
    let stamp = Stamp {
        apply_at,
        floor: floor_ns,
        lead: 0,
        late_by: 0,
        term: 1,
    };
    let body = Body::Commands(vec![(envelope, stamp)]);
    let entry = crate::entry::Entry {
        e_ns: floor_ns,
        floor_ns,
        body,
    };
    openraft::Entry {
        log_id,
        payload: EntryPayload::Normal(entry.encode().unwrap()),
    }
}

// A fault Void carries its apply point A_v, so it is held from there
// like any entry with one: a tick from A_v waits on its commit, and a
// commit known too late leaves it unresolved. A verdict that lets the
// command stand applies at commit.
#[test]
fn a_fault_void_is_held_from_its_apply_point() {
    use crate::decide::Stage;
    use crate::entry::{Body, Entry};
    let verdict = |index, void| {
        let entry = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::FaultVerdict {
                slot: (MS, 2, 0),
                void,
            },
        };
        openraft::Entry::<crate::TypeConfig> {
            log_id: id(1, index),
            payload: EntryPayload::Normal(entry.encode().unwrap()),
        }
    };
    let void = verdict(5, Some((Stage::Process, A)));
    let mut c = Contact::new(1, Role::Engine, T);
    c.follow(Change::Stored(&void), 10 * MS);
    c.follow(Change::Stored(&verdict(6, None)), 10 * MS);
    assert_eq!(held(&c, id(1, 5)), Some(Held::Awaited));
    assert_eq!(held(&c, id(1, 6)), None);
    c.follow(Change::Committed(&void), DEADLINE);
    assert!(c.in_doubt(A, DEADLINE));
}

#[test]
fn a_truncation_drops_the_overwritten_entry_before_its_replacement_is_held() {
    let mut c = Contact::new(1, Role::Engine, T);
    // Stored, never committed: its floor already counts.
    c.follow(Change::Stored(&stored_entry(id(1, 5), 7 * MS, A)), 10 * MS);
    assert_eq!(
        (held(&c, id(1, 5)), c.floor()),
        (Some(Held::Awaited), Some(7 * MS))
    );
    c.follow(Change::Truncated(5), 11 * MS);
    assert_eq!(held(&c, id(1, 5)), None);
    c.follow(Change::Stored(&stored_entry(id(2, 5), 3 * MS, A)), 12 * MS);
    assert_eq!(held(&c, id(2, 5)), Some(Held::Awaited));
    assert_eq!(c.floor(), Some(7 * MS), "the floor never falls");
}

#[test]
fn an_entry_held_at_a_restart_raises_the_floor_and_awaits_nothing() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.follow(Change::Held(&stored_entry(id(1, 5), 9 * MS, A)), 10 * MS);
    assert_eq!((held(&c, id(1, 5)), c.floor()), (None, Some(9 * MS)));
}

// A voter restarted on its store lists what it stores above its
// snapshot, so the storing majority's echo can carry it, and learns
// each commit as the state machine applies it.
#[test]
fn a_stored_entry_is_listed_and_its_commit_followed() {
    let mut cs = mesh(2);
    let e = stored_entry(id(1, 5), 9 * MS, A);
    cs[0].follow(Change::Stored(&e), 10 * MS);
    let mut listed = None;
    // Listed once its apply point is within the cap and w of now.
    cs[0].period(30 * MS, |_, r| listed = Some(r.listed.clone()));
    assert_eq!(listed.unwrap()[0].log_id, id(1, 5));
    cs[0].follow(Change::Committed(&e), DEADLINE - 1);
    assert_eq!(held(&cs[0], id(1, 5)), Some(Held::InTime));
    let blank = openraft::Entry::<crate::TypeConfig> {
        log_id: id(1, 6),
        payload: EntryPayload::Blank,
    };
    cs[0].follow(Change::Committed(&blank), DEADLINE);
    let mut committed = None;
    cs[0].period(DEADLINE, |_, r| committed = r.committed);
    assert_eq!(committed, Some(id(1, 6)));
}

#[test]
fn an_entry_applied_and_forgotten_is_not_learned_again() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.committed(id(1, 5), A, None, 10 * MS);
    c.forget_through(A);
    c.fold(&report(2, 1, &[(id(1, 5), A)], None), 11 * MS, 11 * MS);
    assert_eq!(held(&c, id(1, 5)), None);
    // Above the commit index a listed entry is learned.
    c.fold(&report(2, 2, &[(id(1, 6), A)], None), 12 * MS, 12 * MS);
    assert_eq!(held(&c, id(1, 6)), Some(Held::Awaited));
}

#[test]
fn an_entry_a_peer_could_not_list_holds_ticks_from_its_apply_point() {
    let mut c = mesh(2).remove(0);
    let mut r = report(2, 1, &[], None);
    r.unlisted_min = Some((A, id(1, 9)));
    c.fold(&r, 10 * MS, 10 * MS);
    assert!(c.in_doubt(A, 11 * MS));
    assert!(!c.in_doubt(A - 1, 11 * MS));
    // A later report that lists everything clears it.
    c.fold(&report(2, 2, &[], None), 12 * MS, 12 * MS);
    assert!(!c.in_doubt(A, 13 * MS));
}

#[test]
fn a_full_listing_names_the_lowest_apply_point_left_out() {
    let mut cs = mesh(2);
    for i in 1..=70 {
        cs[0].stored(id(1, i), i * MS, None, 0);
    }
    // The last in the log is not the last to apply. A peer that holds only
    // the log up to the last to apply lacks it.
    cs[0].stored(id(1, 71), 66 * MS, None, 0);
    let mut seen = None;
    cs[0].period(MS, |_, r| seen = Some(r.clone()));
    let r = seen.unwrap();
    assert_eq!(r.listed.len(), 64);
    assert_eq!(r.listed[0].apply_ns, MS);
    assert_eq!(r.unlisted_min, Some((65 * MS, id(1, 71))));
}

#[test]
fn the_stamping_floor_only_grows() {
    let mut cs = mesh(2);
    cs[1].raise_floor(50 * MS);
    round(&mut cs, 0, &[]);
    assert_eq!(cs[0].floor(), Some(50 * MS));
    cs[0].raise_floor(40 * MS);
    cs[1].raise_floor(30 * MS);
    round(&mut cs, PERIOD, &[]);
    assert_eq!(cs[0].floor(), Some(50 * MS));
}

#[test]
fn each_entry_reports_its_slack_once_when_its_commit_is_known() {
    let mut c = mesh(2).remove(0);
    c.stored(id(1, 5), A, None, 10 * MS);
    c.committed(id(1, 5), A, None, DEADLINE - 3 * MS);
    // Late: committed 2 ms past its deadline, and reported so by 2 before.
    let listing = report(2, 1, &[(id(1, 6), A)], Some(id(1, 6)));
    c.fold(&listing, DEADLINE - MS, DEADLINE - MS);
    c.committed(id(1, 6), A, None, DEADLINE + 2 * MS);
    let mut sent = None;
    c.period(DEADLINE + 4 * MS, |_, r| sent = Some(r.slack.clone()));
    let slack: std::vec::Vec<_> = sent
        .unwrap()
        .iter()
        .map(|s| (s.log_index, s.slack_ns))
        .collect();
    assert_eq!(slack, [(5, 3 * MS as i64), (6, -2 * MS as i64)]);
}

#[test]
fn a_slack_record_that_finds_the_queue_full_is_counted() {
    let mut c = mesh(2).remove(0);
    for i in 0..=SLACK as u64 {
        c.committed(id(1, 5 + i), A, None, DEADLINE - 3 * MS);
    }
    assert_eq!(c.slack_dropped(), 1);
    let mut sent = 0;
    c.period(DEADLINE, |_, r| sent = r.slack.len());
    assert_eq!(sent, SLACK);
}

#[test]
fn e_is_the_most_advanced_counted_processed_end_aged_on_the_own_clock() {
    let mut cs = mesh(3);
    cs[0].set_processed(Some(100 * MS), Some(MS));
    cs[1].set_processed(Some(104 * MS), Some(30 * MS));
    cs[2].set_processed(Some(90 * MS), None);
    // Two rounds measure the clocks, the third reports them verified.
    for _ in 0..3 {
        round(&mut cs, 0, &[]);
    }
    assert_eq!(cs[0].estimate(3 * MS), Some(107 * MS));
    assert_eq!(cs[0].build_lead(3 * MS), 30 * MS);
    // 2 silent: no longer counted.
    assert_eq!(cs[0].estimate(T.silence()), Some(100 * MS));
    assert_eq!(cs[0].build_lead(T.silence()), MS);
}

#[test]
fn a_raise_takes_effect_at_its_apply_point_once_held_in_time() {
    let raised = Timing { w: 12 * MS, ..T };
    let mut c = Contact::new(1, Role::Engine, T);
    c.stored(id(1, 7), A, Some(raised), MS);
    // Before its commit is known, an entry after it is judged under the
    // old guard.
    c.stored(id(1, 8), A + 10 * MS, None, MS);
    assert_eq!(c.timing(A).w, T.w);
    c.committed(id(1, 7), A, Some(raised), 2 * MS);
    assert_eq!(c.timing(A - 1).w, T.w);
    assert_eq!(c.timing(A).w, raised.w);
    // Entry 8's deadline moved from 90 to 86 ms; an entry at A logged
    // before the raise keeps the old one.
    c.stored(id(1, 6), A, None, 2 * MS);
    c.committed(id(1, 6), A, None, 79 * MS);
    assert_eq!(held(&c, id(1, 6)), Some(Held::InTime));
    c.committed(id(1, 8), A + 10 * MS, None, 87 * MS);
    assert_eq!(held(&c, id(1, 8)), Some(Held::Unresolved));
}

// A change of w at A, 100 ms, between 8 and 12 ms with g 6 ms: its
// deadlines are 80 ms under 8 and 76 ms under 12. Either way it moves,
// a commit known by 76 ms holds it in time and one known at 76 ms
// leaves it unresolved, so it never takes effect there.
#[test]
fn a_change_of_timing_is_held_by_the_earlier_of_its_deadlines() {
    let wide = Timing { w: 12 * MS, ..T };
    for (from, to) in [(T, wide), (wide, T)] {
        for (at, held_as, w) in [
            (76 * MS - 1, Held::InTime, to.w),
            (76 * MS, Held::Unresolved, from.w),
        ] {
            let mut c = Contact::new(1, Role::Engine, from);
            c.stored(id(1, 7), A, Some(to), MS);
            c.committed(id(1, 7), A, Some(to), at);
            assert_eq!(held(&c, id(1, 7)), Some(held_as), "{from:?} {at}");
            assert_eq!(c.timing(A).w, w, "{from:?} {at}");
        }
    }
}

/// The committed entry at `index` that decides the entry at `of`, with no
/// verdict: one that carries no command stands.
pub(super) fn decided(index: u64, of: u64) -> openraft::Entry<crate::TypeConfig> {
    with_verdicts(index, of, vec![])
}

/// Entry `index` decides the entry at `of` with `verdicts`.
fn with_verdicts(
    index: u64,
    of: u64,
    verdicts: Vec<crate::entry::Verdict>,
) -> openraft::Entry<crate::TypeConfig> {
    use crate::entry::{Body, Entry};
    let entry = Entry {
        e_ns: 0,
        floor_ns: 0,
        body: Body::Decide {
            index: of,
            verdicts,
        },
    };
    openraft::Entry {
        log_id: id(1, index),
        payload: EntryPayload::Normal(entry.encode().unwrap()),
    }
}

// The change at 100 ms reaches this voter's log at 300 ms, after its
// deadline. It stands, so the voter runs at it from its apply point on
// once the decision commits, as the voters that held it in time do.
#[test]
fn a_change_learned_late_takes_effect_once_its_decision_commits() {
    let wide = Timing { w: 12 * MS, ..T };
    for (from, to) in [(T, wide), (wide, T)] {
        let mut c = Contact::new(1, Role::Engine, from);
        c.committed(id(1, 7), A, Some(to), 3 * A);
        assert_eq!(c.timing(3 * A), from, "undecided");
        assert!(c.in_doubt(A, 3 * A));
        c.follow(Change::Committed(&decided(8, 7)), 3 * A);
        assert_eq!((c.timing(A - 1), c.timing(A)), (from, to));
        assert!(!c.in_doubt(u64::MAX, 3 * A));
        // An entry that changes no timing, and one held in time, whose
        // change is in force already, leave the values as they are.
        c.committed(id(1, 9), 5 * A, Some(from), 3 * A);
        c.committed(id(1, 10), 5 * A, None, 3 * A);
        c.follow(Change::Committed(&decided(11, 10)), 3 * A);
        c.follow(Change::Committed(&decided(12, 9)), 3 * A);
        assert_eq!((c.timing(5 * A - 1), c.timing(5 * A)), (to, from));
    }
}

// Until the raise is decided, an entry logged after it is held in time only
// by its deadline under the raise, 176 ms of 200. The decision changes
// nothing for it, also when its tick was decided meanwhile.
#[test]
fn an_entry_after_a_change_learned_late_is_judged_by_the_earlier_deadline() {
    let raised = Timing { w: 12 * MS, ..T };
    for (known, held_as) in [(176 * MS - 1, Held::InTime), (176 * MS, Held::Unresolved)] {
        let mut c = mesh(2).remove(0);
        c.committed(id(1, 7), A, Some(raised), 90 * MS);
        c.committed(id(1, 8), 2 * A, None, known);
        assert_eq!(held(&c, id(1, 8)), Some(held_as), "{known}");
        c.follow(Change::Committed(&decided(9, 7)), 2 * A);
        assert_eq!(held(&c, id(1, 8)), Some(held_as), "{known}");
        assert!(!c.diverged());
    }
}

/// Steps three voters whose clocks read true time plus `offsets`, voter 3
/// 0.2 ms before voter 2 and 0.4 ms before voter 1 in each period, over
/// true time `from..to`. A report takes 0.1 ms, and one `cut` names is lost.
fn staggered(cs: &mut [Contact], offsets: [i64; 3], from: u64, to: u64, cut: &[(NodeId, NodeId)]) {
    let local = |i: usize, t: u64| t.checked_add_signed(offsets[i]).unwrap();
    for t in (from..to).step_by(PERIOD as usize) {
        for (i, after) in [(2, 0), (1, 200_000), (0, 400_000)] {
            let mut sent = std::vec::Vec::new();
            cs[i].period(local(i, t + after), |to, r| sent.push((to, r.clone())));
            for (to, r) in sent {
                if !cut.contains(&(i as NodeId + 1, to)) {
                    let at = local(to as usize - 1, t + after + 100_000);
                    cs[to as usize - 1].fold(&r, at, at);
                }
            }
        }
    }
}

// 1 ms ticks, w changing between 8 and 12 ms at 1100 ms, and entry 9 at
// 1200 ms, which 1 stores only 14.9 ms ahead, its log stalled. 2 stores it
// 0.1 ms later and, 5.5 ms slow, knows its commit 20.1 ms ahead: in time
// under the narrow guard, 20 ms, and late under the wide one, 24 ms. 3 is
// 5.5 ms fast and hears nothing from 15 ms ahead until it decides the
// tick. By then 2 had echoed its report sent 10.9 ms before the tick, and
// that echo passes the tick, which ends at 1201 ms, under the wide w and
// not under the narrow one.
//
// So were 2 on the narrow guard and 3 on the wide w, 2 would commit the
// tick with 9 and 3 without. Either one learned the change late here.
#[test]
fn a_voter_that_learned_a_change_late_never_commits_other_content() {
    use crate::withhold::{Computed, Decision, step};
    let wide = Timing { w: 12 * MS, ..T };
    let offsets = [0, -5_500_000, 5_500_000];
    let local = |i: usize, t: u64| t.checked_add_signed(offsets[i]).unwrap();
    let (change, at) = (START + A, START + 2 * A);
    let nine = id(1, 9);
    for (from, to, late) in [(T, wide, 1), (wide, T, 2)] {
        let mut cs: Vec<Contact> = (1..=3)
            .map(|me| {
                let mut c = Contact::new(me, Role::Engine, from);
                c.set_config(config(&[&[1, 2, 3]]), &[]);
                c
            })
            .collect();
        for (i, c) in cs.iter_mut().enumerate() {
            let known = if i == late { change } else { START };
            c.committed(id(1, 7), change, Some(to), known);
            c.follow(Change::Committed(&decided(8, 7)), change);
        }
        staggered(&mut cs, offsets, at - 86_400_000, at - 14_400_000, &[]);
        cs[0].stored(nine, at, None, at - 14_900_000);
        cs[1].stored(nine, at, None, local(1, at - 14_800_000));
        cs[0].committed(nine, at, None, at - 14_700_000);
        cs[1].committed(nine, at, None, local(1, at - 14_600_000));
        let tick = Tick {
            output: 0,
            index: 0,
            start: at,
            end: at + MS,
            due: at + 11 * MS,
        };
        let decide = |c: &mut Contact, now: u64| {
            let computed = Computed {
                tick,
                k: 0,
                digest: 0,
                read: 0,
                may_commit_through: true,
                rank: 0,
                halted: false,
                diverged: false,
                clock_verified: c.clock_verified(now),
                unit: None,
                boundary: at,
            };
            step(c, &computed, now)
        };
        // 3 decides the tick at its due time on its clock, 5.5 ms ahead of
        // 1's, and 2 on its own.
        let deaf = [(1, 3), (2, 3)];
        staggered(&mut cs, offsets, at - 14_400_000, at + 5_600_000, &deaf);
        let without = decide(&mut cs[2], local(2, at + 5_600_000));
        assert_eq!(held(&cs[2], nine), None, "3 never heard of 9");
        staggered(&mut cs, offsets, at + 5_600_000, at + 16_600_000, &[]);
        let with = decide(&mut cs[1], local(1, at + 16_600_000));
        let split = without == Some(Decision::Committed) && with == Some(Decision::Committed);
        assert!(!split, "w {} -> {}: two contents", from.w, to.w);
        // The voter on time decides as it would beside no late one.
        match late {
            1 => assert_eq!(without, Some(Decision::Committed)),
            _ => assert_eq!(with, Some(Decision::Committed)),
        }
    }
}

// 2 learned the raise at 1100 ms late, so it holds entry 9, at 1200 ms, by
// its deadline under the raise, as 1 does: unresolved on both, applied by
// neither. 3 is silent. Both commit the tick through without 9, whenever
// the decision on the raise commits, and neither diverges.
#[test]
fn an_entry_after_an_undecided_change_is_applied_by_no_voter_that_knew_it_late() {
    use crate::withhold::{Computed, Decision, step};
    let raised = Timing { w: 12 * MS, ..T };
    let (change, at) = (START + A, START + 2 * A);
    let nine = id(1, 9);
    for decided_at in [at - 20 * MS, at - 20 * MS - 1] {
        let mut cs = mesh(3);
        for (i, c) in cs.iter_mut().enumerate() {
            let known = if i == 1 { change } else { START };
            c.committed(id(1, 7), change, Some(raised), known);
        }
        let apart = [(3, 1), (3, 2)];
        rounds(&mut cs, at - 80 * MS, at - 22 * MS, &apart);
        cs[0].committed(nine, at, None, at - 22 * MS);
        cs[1].committed(nine, at, None, at - 22 * MS);
        assert_eq!(held(&cs[0], nine), Some(Held::Unresolved));
        assert_eq!(held(&cs[1], nine), Some(Held::Unresolved));
        cs[1].follow(Change::Committed(&decided(10, 7)), decided_at);
        assert_eq!(held(&cs[1], nine), Some(Held::Unresolved));
        assert!(!cs[1].diverged(), "{decided_at}");
        let tick = Tick {
            output: 0,
            index: 0,
            start: at,
            end: at + 20 * MS,
            due: at + 30 * MS,
        };
        let mut done = [None, None];
        for now in (at - 18 * MS..at + 60 * MS).step_by(PERIOD as usize) {
            round(&mut cs, now, &apart);
            for (c, done) in cs.iter_mut().zip(&mut done) {
                let computed = Computed {
                    tick,
                    k: 0,
                    digest: 0,
                    read: 0,
                    may_commit_through: true,
                    rank: 0,
                    halted: false,
                    diverged: false,
                    clock_verified: true,
                    unit: None,
                    boundary: at,
                };
                if done.is_none() {
                    *done = step(c, &computed, now);
                }
            }
        }
        let through = |d: &Option<Decision>| matches!(d, Some(Decision::Through(_)));
        assert!(done.iter().all(through), "{done:?}");
    }
}

// The leader stamps with the largest values in force at any apply
// point from E on: a change stored and not committed counts from E up
// to its apply point, one in force before E does not.
#[test]
fn the_largest_timing_from_e_counts_every_change_ahead_committed_or_not() {
    let low = Timing { m: 0, ..T };
    let high = Timing { m: 40 * MS, ..T };
    let mut c = Contact::new(1, Role::Engine, high);
    c.stored(id(1, 7), A, Some(low), MS);
    assert_eq!(c.largest_from(A - 1).m, high.m, "a lowering ahead");
    c.committed(id(1, 7), A, Some(low), 2 * MS);
    assert_eq!(c.largest_from(A - 1).m, high.m, "in force at E");
    assert_eq!(c.largest_from(A).m, low.m, "E at the lowering");
    c.stored(id(1, 8), 2 * A, Some(high), 3 * MS);
    assert_eq!(c.largest_from(A).m, high.m, "a raise not committed");
    assert_eq!(
        c.largest_from(2 * A - 1).lead_min(),
        crate::observe::COMMIT_NS + high.m + high.guard()
    );
}

// The least lead covers the leader's commit, 4 ms, never the
// function's compute time: a function declaring 500 us still gets
// c + M + w + 2g.
#[test]
fn the_least_lead_is_the_commit_time_not_the_compute_time() {
    let t = Timing { m: MS, ..T };
    assert_eq!(t.lead_min(), 25 * MS);
}

#[test]
fn a_voter_heard_only_through_another_is_relayed_one_hop() {
    let mut cs = mesh(3);
    cs[2].set_ready(true);
    rounds(&mut cs, 0, 4 * PERIOD, &[(1, 3)]);
    let (at, own) = cs[0].heard(3).expect("relayed by 2");
    assert!(own.ready && at > 0);
    // 2 relays what it heard from 3 directly, never a relay of its own.
    let mut relayed = None;
    cs[1].period(5 * PERIOD, |to, r| {
        if to == 3 {
            relayed = Some(
                r.heard
                    .iter()
                    .map(|h| h.voter)
                    .collect::<std::vec::Vec<_>>(),
            );
        }
    });
    assert_eq!(relayed.unwrap(), [1, 3]);
}

/// Rounds in which voter i's clock reads true time plus `offsets[i]`
/// and every report takes `delay`.
fn skewed(cs: &mut [Contact], offsets: &[i64], from: u64, to: u64, delay: u64) {
    let local = |i: usize, t: u64| t.checked_add_signed(offsets[i]).unwrap();
    for t in (from..to).step_by(PERIOD as usize) {
        let mut sent = std::vec::Vec::new();
        for (i, c) in cs.iter_mut().enumerate() {
            c.period(local(i, t), |to, r| sent.push((to as usize - 1, r.clone())));
        }
        for (to, r) in sent {
            // One without an offset is down.
            if to < offsets.len() {
                let at = local(to, t + delay);
                cs[to].fold(&r, at, at);
            }
        }
    }
}

/// A set whose clocks are skewed and the leader that judges them, each
/// entry it makes committed at once unless `lost`.
struct Judged {
    cs: std::vec::Vec<Contact>,
    judge: crate::observe::ClockJudge,
    out: std::collections::BTreeSet<NodeId>,
    now: u64,
    delay: u64,
    lost: bool,
}

impl Judged {
    fn new(voters: u64) -> Judged {
        Judged {
            cs: mesh(voters),
            judge: Default::default(),
            out: Default::default(),
            now: START,
            delay: 100_000,
            lost: false,
        }
    }

    /// Runs `ms` with voter i's clock `offsets[i]` off and voter `leader`
    /// taking a turn each 100 ms, and returns the verdicts, as the time
    /// into the run in ms, the voter and whether it is out. Never may the
    /// voters judged out leave the others without a strict majority.
    fn run(
        &mut self,
        leader: usize,
        offsets: &[i64],
        ms: u64,
    ) -> std::vec::Vec<(u64, NodeId, bool)> {
        let (from, mut told) = (self.now, std::vec::Vec::new());
        while self.now < from + ms * MS {
            let to = self.now + 100 * MS;
            skewed(
                &mut self.cs[..offsets.len()],
                offsets,
                self.now,
                to,
                self.delay,
            );
            self.now = to;
            let own = to.checked_add_signed(offsets[leader]).unwrap();
            for e in self.judge.turn(&self.cs[leader], &self.out, own) {
                let crate::entry::Body::ClockVerdict { voter, out } = e.body else {
                    panic!("{e:?}");
                };
                told.push(((to - from) / MS, voter, out));
                match out {
                    _ if self.lost => false,
                    true => self.out.insert(voter),
                    false => self.out.remove(&voter),
                };
            }
            assert!(self.lost || 2 * self.out.len() < self.cs.len());
        }
        told
    }
}

const OFF: i64 = 20 * MS as i64;

// Voter 3's clock is 20 ms off, past g of 6 ms. Whoever leads, an engine,
// a witness or voter 3 itself, judges it out once that held for 1 s from
// the first full window of exchanges, once, and clears it once back
// within g for as long.
#[test]
fn the_leader_judges_a_clock_out_and_clears_it_once() {
    for (leader, role) in [(0, Role::Engine), (0, Role::Witness), (2, Role::Engine)] {
        let mut s = Judged::new(3);
        s.cs[leader].own.role = role;
        assert_eq!(s.run(leader, &[0, 0, OFF], 5_000), [(1_200, 3, true)]);
        // Its step back drops the exchanges, so a new window fills first.
        s.cs[2].clock_step(s.now);
        let cleared = s.run(leader, &[0; 3], 5_000);
        assert_eq!(cleared.len(), 1, "{cleared:?}");
        assert_eq!((cleared[0].1, cleared[0].2), (3, false));
        assert!(cleared[0].0 >= 1_200, "{cleared:?}");
    }
}

// The leader tells each verdict once, when its state shows it, with the
// clock it judged; one not committed yet is not told.
#[test]
fn a_committed_verdict_is_told_once_with_its_clock() {
    let mut s = Judged::new(3);
    let (none, out) = (Default::default(), [3].into());
    assert_eq!(s.run(0, &[0, 0, OFF], 1_200), [(1_200, 3, true)]);
    assert_eq!(s.judge.committed(&s.cs[0], &none), []);
    let clock = |out, offset| crate::observe::Clock {
        out,
        offset,
        bound: T.g,
    };
    let told = s.judge.committed(&s.cs[0], &out);
    assert_eq!(told, [(3, true, Some(clock(true, OFF)))]);
    assert_eq!(s.judge.committed(&s.cs[0], &out), []);
    s.cs[2].clock_step(s.now);
    assert_eq!(s.run(0, &[0; 3], 1_200), [(1_200, 3, false)]);
    let told = s.judge.committed(&s.cs[0], &none);
    assert_eq!(told, [(3, false, Some(clock(false, 0)))]);
}

// A verdict that does not commit is entered again a hold later, not at
// each turn.
#[test]
fn a_verdict_not_committed_is_entered_again_each_hold() {
    let mut s = Judged::new(3);
    s.lost = true;
    let told = s.run(0, &[0, 0, OFF], 3_500);
    assert_eq!(told, [1_200, 2_200, 3_200].map(|at| (at, 3, true)));
}

// A clock that swings 50 us about g, less than the exchange's delay, is
// neither judged out nor, once out, cleared; one that is past g for less
// than the hold at a time is not judged out either.
#[test]
fn a_clock_at_the_threshold_does_not_flap() {
    let g = T.g as i64;
    for out in [false, true] {
        let mut s = Judged::new(3);
        s.out = out.then_some(3).into_iter().collect();
        for i in 0..40 {
            let off = g + [-50_000, 50_000][i % 2];
            assert_eq!(s.run(0, &[0, 0, off], 100), [], "out {out}");
        }
    }
    let mut s = Judged::new(3);
    for i in 0..10 {
        assert_eq!(s.run(0, &[0, 0, [OFF, 0][i % 2]], 800), []);
    }
}

// No verdict without a strict majority that agrees: two voters apart,
// three voters each off the others, and one of three silent. The off
// clock is then unverified by its own check.
#[test]
fn no_clock_is_judged_without_a_majority_that_agrees() {
    assert_eq!(Judged::new(2).run(0, &[0, OFF], 3_000), []);
    assert_eq!(Judged::new(3).run(0, &[0, OFF, -OFF], 3_000), []);
    assert_eq!(Judged::new(3).run(0, &[0, OFF], 3_000), []);
}

// Two of five go out, a minority. When a third joins them, those three
// are the majority: the two are cleared first and only then the other two
// judged out, so a majority is in at every step (asserted in `run`).
#[test]
fn a_majority_is_never_judged_out() {
    let mut s = Judged::new(5);
    let told = s.run(0, &[0, 0, 0, OFF, OFF], 3_000);
    assert_eq!(told, [(1_200, 4, true), (1_200, 5, true)]);
    let told = s.run(0, &[0, 0, OFF, OFF, OFF], 6_000);
    let voters: std::vec::Vec<_> = told.iter().map(|t| (t.1, t.2)).collect();
    assert_eq!(voters, [(4, false), (5, false), (1, true), (2, true)]);
}

// Verdicts on 4 and 5 do not commit yet while 3 joins them and the three
// become the majority. The two may still commit, so 1 and 2 are not judged
// out beside them.
#[test]
fn verdicts_not_committed_yet_count_towards_the_minority() {
    let mut s = Judged::new(5);
    s.lost = true;
    let told = s.run(0, &[0, 0, 0, OFF, OFF], 1_500);
    assert_eq!(told, [(1_200, 4, true), (1_200, 5, true)]);
    assert_eq!(s.run(0, &[0, 0, OFF, OFF, OFF], 5_000), []);
}

// A voter judged out that goes silent is not measured: its verdict stands,
// and a cause held before a gap in the turns counts for nothing after it.
#[test]
fn silence_neither_judges_nor_clears() {
    let mut s = Judged::new(3);
    assert_eq!(s.run(0, &[0, 0, OFF], 900), []);
    s.now += 2_000 * MS;
    let told = s.run(0, &[0, 0, OFF], 3_000);
    assert_eq!(told.len(), 1);
    assert!(told[0].0 >= 1_000, "{told:?}");
    assert_eq!(s.run(0, &[0, 0], 5_000), []);
    assert_eq!(s.out, [3].into());
}

// Voter 3 falls silent before its cause held: the window it left behind
// neither judges it out nor clears it, and back again, its cause counts
// from then on.
#[test]
fn a_silent_voter_is_not_measured_by_the_window_it_left() {
    for (out, off) in [(false, OFF), (true, 0)] {
        let mut s = Judged::new(3);
        s.out = out.then_some(3).into_iter().collect();
        assert_eq!(s.run(0, &[0, 0, off], 800), []);
        assert_eq!(s.run(0, &[0, 0], 3_000), [], "out {out}");
        let told = s.run(0, &[0, 0, off], 2_000);
        assert_eq!(told, [(1_100, 3, !out)], "out {out}");
    }
}

// Two engines and a witness at g 1 ms: engine 1 is judged out, engine 3 is
// lost and the witness, 2, leads, 0.9 ms one way from engine 1. Its clock
// back, engine 1 verifies itself, so the verdict ends and a naming may name
// it, though the delay counted twice is past g.
#[test]
fn a_sole_engine_that_verifies_itself_is_cleared() {
    let timing = Timing { g: MS, ..T };
    let mut s = Judged::new(3);
    let roles = [Role::Engine, Role::Witness, Role::Engine];
    for (c, (id, role)) in s.cs.iter_mut().zip((1..).zip(roles)) {
        *c = Contact::new(id, role, timing);
        c.set_config(config(&[&[1, 2, 3]]), &[]);
    }
    s.delay = 900_000;
    assert_eq!(s.run(1, &[OFF, 0, 0], 2_000), [(1_200, 1, true)]);
    s.cs[0].clock_step(s.now);
    assert_eq!(s.run(1, &[0, 0], 3_000), [(1_200, 1, false)]);
    assert!(s.cs[0].clock_verified(s.now));
}

// A new leader reads the verdicts from its state: it repeats none, holds a
// cause from its own first turn, and clears what the last one judged.
#[test]
fn a_new_leader_takes_the_verdicts_over() {
    let mut s = Judged::new(3);
    assert_eq!(s.run(0, &[0, 0, OFF], 2_000).len(), 1);
    s.judge = Default::default();
    assert_eq!(s.run(1, &[0, 0, OFF], 3_000), []);
    s.cs[2].clock_step(s.now);
    let told = s.run(1, &[0; 3], 5_000);
    assert_eq!((told.len(), told[0].1, told[0].2), (1, 3, false));
}

// A voter that left the configuration is cleared, unheard as it is, and so
// is one the others no longer outnumber, however far off its clock is.
#[test]
fn a_verdict_ends_with_its_voter_or_its_majority() {
    for (left, voters) in [([1, 2], [0, 0]), ([1, 3], [0, OFF])] {
        let mut s = Judged::new(3);
        assert_eq!(s.run(0, &[0, 0, OFF], 2_000).len(), 1);
        s.lost = true;
        s.cs[0].set_config(config(&[&left]), &[]);
        let offsets = [0, 0, voters[1]];
        let told = s.run(0, &offsets, 1_500);
        assert_eq!(told, [(1_100, 3, false)], "{left:?}");
        s.out.clear();
        assert_eq!(s.run(0, &offsets, 3_000), [], "{left:?}");
    }
}

const START: u64 = 1_000 * MS;

// g is 6 ms: 0 and 4 ms are within it, 0 and 8 ms are not, so the
// middle voter is within g of all and each outer one of a majority.
// At 7 ms and -7 ms, 0 is within g of nobody and 7 of nobody.
#[test]
fn a_clock_within_g_of_a_majority_is_verified() {
    let mut cs = mesh(3);
    let offsets = [0, 4 * MS as i64, 8 * MS as i64];
    skewed(&mut cs, &offsets, START, START + 10 * PERIOD, 100_000);
    let at = |i: usize| START + 10 * PERIOD + offsets[i] as u64;
    assert!((0..3).all(|i| cs[i].clock_verified(at(i))));
    let (offset, delay) = cs[0].clock_offset(3).unwrap();
    assert_eq!((offset, delay), (8 * MS as i64, 100_000));

    let mut cs = mesh(3);
    let offsets = [0, 7 * MS as i64, -7 * MS as i64];
    skewed(&mut cs, &offsets, START, START + 10 * PERIOD, 100_000);
    let at = |i: usize| {
        (START + 10 * PERIOD)
            .checked_add_signed(offsets[i])
            .unwrap()
    };
    assert!((0..3).all(|i| !cs[i].clock_verified(at(i))));
}

// Two voters 8 ms apart do not verify each other at g of 6 ms, though each
// is verified by the others halfway between. In a set of three both turn
// unverified once the third is gone; of five, any one can go.
#[test]
fn a_pair_apart_costs_three_voters_their_spare_and_not_five() {
    for (offsets, spare) in [(&[0, 8, 4][..], false), (&[0, 8, 4, 4, 4], true)] {
        let offsets: std::vec::Vec<i64> = offsets.iter().map(|o| o * MS as i64).collect();
        let mut cs = mesh(offsets.len() as u64);
        let end = START + 10 * PERIOD;
        skewed(&mut cs, &offsets, START, end, 100_000);
        let at = |i: usize, t: u64| t.checked_add_signed(offsets[i]).unwrap();
        assert!((0..offsets.len()).all(|i| cs[i].clock_verified(at(i, end))));
        assert_eq!(cs[0].clock_within(2, end), Some(false));
        assert_eq!(cs[1].clock_within(1, at(1, end)), Some(false));
        assert_eq!(cs[0].clock_within(3, end), Some(true));
        // The page the roll gate reads says the same.
        let page = crate::series::voters(&cs[0], 1, &[1, 2, 3], end);
        let within: std::vec::Vec<_> = page.iter().map(|v| &v["clockWithin"]).collect();
        assert_eq!(within, [true, false, true]);
        let later = end + 100 * PERIOD;
        let left = &offsets[..offsets.len() - 1];
        skewed(&mut cs[..left.len()], left, end, later, 100_000);
        assert_eq!(cs[0].clock_within(offsets.len() as u64, later), None);
        let verified = [0, 1].map(|i| cs[i].clock_verified(at(i, later)));
        assert_eq!(verified, [spare; 2], "{offsets:?}");
    }
}

// Within g by its estimate, but not once the exchange's one-way delay
// is added: 5.5 ms plus 0.6 ms is past 6 ms.
#[test]
fn the_one_way_delay_counts_against_the_guard() {
    let mut cs = mesh(2);
    let offsets = [0, 5_500_000];
    skewed(&mut cs, &offsets, START, START + 10 * PERIOD, 600_000);
    assert!(!cs[0].clock_verified(START + 10 * PERIOD));
    assert_eq!(cs[0].clock_within(2, START + 10 * PERIOD), Some(false));
    let mut cs = mesh(2);
    skewed(&mut cs, &offsets, START, START + 10 * PERIOD, 400_000);
    assert!(cs[0].clock_verified(START + 10 * PERIOD));
}

// A step drops every exchange on both sides: the stepped voter is
// unverified until fresh exchanges place it again, and so is a peer
// that needs it for its majority.
#[test]
fn a_clock_step_drops_the_exchanges_on_every_side() {
    let mut cs = mesh(2);
    let end = START + 10 * PERIOD;
    skewed(&mut cs, &[0, 0], START, end, 100_000);
    assert!(cs[0].clock_verified(end) && cs[1].clock_verified(end));
    cs[1].clock_step(end);
    assert!(!cs[1].clock_verified(end));
    assert!(cs[1].clock_offset(1).is_none());
    skewed(&mut cs, &[0, 0], end, end + PERIOD, 100_000);
    assert!(cs[0].clock_offset(2).is_none(), "the peer dropped them");
    skewed(&mut cs, &[0, 0], end + PERIOD, end + 4 * PERIOD, 100_000);
    assert!(cs[0].clock_verified(end + 4 * PERIOD));
    assert!(cs[1].clock_verified(end + 4 * PERIOD));
}

// A step that leaves a voter's clock more than g from every peer, ahead
// or behind, keeps it unverified for as long as the offset lasts, far
// past the 128 exchanges an estimate draws on: each fresh exchange
// places it outside g. Back within g after a second step, it verifies.
#[test]
fn a_step_past_g_keeps_the_voter_unverified_while_it_lasts() {
    let past = (T.g + MS) as i64;
    for off in [past, -past] {
        let mut cs = mesh(3);
        let end = START + 10 * PERIOD;
        skewed(&mut cs, &[0, 0, 0], START, end, 100_000);
        assert!(cs[1].clock_verified(end));
        let local = |t: u64| t.checked_add_signed(off).unwrap();
        cs[1].clock_step(local(end));
        let back = end + 200 * PERIOD;
        for t in (end..back).step_by(PERIOD as usize) {
            skewed(&mut cs, &[0, off, 0], t, t + PERIOD, 100_000);
            let at = local(t + PERIOD);
            assert!(!cs[1].clock_verified(at), "{off} ns off at {t}");
        }
        assert!(cs[1].clock_offset(1).is_some(), "fresh exchanges");
        cs[1].clock_step(back);
        skewed(&mut cs, &[0, 0, 0], back, back + 4 * PERIOD, 100_000);
        assert!(cs[1].clock_verified(back + 4 * PERIOD), "{off} ns back");
    }
}

/// A reading `width` ns wide.
fn reading(monotonic_before: u64, tai: u64, width: u64) -> mfdk_time::Reading {
    mfdk_time::Reading {
        monotonic_before,
        tai,
        monotonic_after: monotonic_before + width,
    }
}

// TAI jumps 2 ms ahead of the monotonic clock in each period, less than g/2.
// Against the oldest exchange the clock is verified with the jumps add up to
// a step. A clock that runs 500 ppm fast for a minute never steps: an
// exchange places a peer for 1 s, also one whose echoes stopped.
#[test]
fn jumps_too_small_for_a_step_add_up() {
    let run = |fast: &dyn Fn(u64) -> u64, periods: u64| {
        let mut cs = mesh(3);
        for i in 0..periods {
            let mono = i * PERIOD;
            let now = START + mono + fast(mono);
            for c in &mut cs {
                c.wake(reading(mono, now, 1_000));
            }
            let late = i > 1_000;
            round(&mut cs, now, if late { &[(1, 3)] } else { &[] });
        }
        cs[0].stepped_at().is_some()
    };
    let jump = |mono: u64| (mono / PERIOD).saturating_sub(10) * 2 * MS;
    assert!(!run(&jump, 12));
    assert!(run(&jump, 13));
    assert!(!run(&|mono| mono / 2_000, 30_000));
}

// The clock steps while its reading is preempted: the reading cannot tell,
// so the clock is not verified until the next narrow one, which shows it.
#[test]
fn a_reading_too_wide_to_tell_a_step_unverifies_the_clock() {
    let end = START + 10 * PERIOD;
    for step in [0, 15 * MS] {
        let mut cs = mesh(2);
        skewed(&mut cs, &[0, 0], START, end, 100_000);
        assert!(cs[1].wake(reading(0, end, 1_000)) && cs[1].clock_verified(end));
        assert!(!cs[1].wake(reading(MS, end + MS, 15 * MS)));
        assert!(!cs[1].clock_verified(end + MS));
        assert!(cs[1].wake(reading(20 * MS, end + 20 * MS - step, 1_000)));
        assert_eq!(cs[1].stepped_at().is_some(), step > 0);
        assert_eq!(cs[1].clock_offset(1).is_some(), step == 0);
    }
}

// The clock steps back between the exchange that verifies it for the first
// time and the next report. Unnoted, the instant from which this process
// states a silence would lie before what the one before it echoed.
#[test]
fn a_step_before_the_first_verified_report_starts_nothing() {
    let mut cs = mesh(2);
    let end = START + 2 * PERIOD;
    skewed(&mut cs, &[0, 0], START, end, 100_000);
    cs[1].wake(reading(0, end, 1_000));
    assert!(cs[1].clock_verified(end) && cs[1].started.is_none());
    cs[1].wake(reading(PERIOD, end + PERIOD - 20 * MS, 1_000));
    cs[1].period(end + PERIOD - 20 * MS, |_, _| {});
    assert_eq!(cs[1].started, None);
}

// The contact thread takes a clock reading at each wake: TAI moving 10 ms
// against the monotonic clock between two wakes is a step, which drops the
// exchanges; the same advance on both clocks is none.
#[test]
fn a_wake_across_a_clock_step_drops_the_exchanges() {
    let at = |mono, tai| reading(mono, tai, 1_000);
    let end = START + 10 * PERIOD;
    for (jump, stepped) in [(0, false), (10 * MS, true)] {
        let mut cs = mesh(2);
        skewed(&mut cs, &[0, 0], START, end, 100_000);
        cs[1].wake(at(0, end - PERIOD));
        cs[1].wake(at(PERIOD, end + jump));
        assert_eq!(cs[1].clock_offset(1).is_none(), stepped, "{jump}");
        assert_eq!(cs[1].clock_verified(end), !stepped, "{jump}");
    }
}

// A clock steps back while a report is in flight: the stepped voter's
// report left before its step, or the peer received before its step.
// Either exchange would place the peer closer than it is.
#[test]
fn an_exchange_across_a_backward_step_counts_on_neither_side() {
    let end = START + 10 * PERIOD;
    let send = |c: &mut Contact, now| {
        let mut out = None;
        c.period(now, |_, r| out = Some(r.clone()));
        out.unwrap()
    };
    // 1 steps back 2 ms; its report takes 1.5 ms each way.
    let mut cs = mesh(2);
    skewed(&mut cs, &[0, 0], START, end, 100_000);
    let r = send(&mut cs[0], end);
    cs[1].fold(&r, end + 1_500_000, end + 1_500_000);
    cs[0].clock_step(end + 500_000 - 2 * MS);
    let r = send(&mut cs[1], end + 1_500_000);
    cs[0].fold(&r, end + MS, end + MS);
    assert_eq!(cs[0].clock_offset(2), None);
    // 2 steps back 10 ms after receiving and sends 0.8 ms later.
    let mut cs = mesh(2);
    skewed(&mut cs, &[0, 0], START, end, 100_000);
    let r = send(&mut cs[0], end);
    cs[1].fold(&r, end + 100_000, end + 100_000);
    cs[1].clock_step(end + 200_000 - 10 * MS);
    let r = send(&mut cs[1], end + MS - 10 * MS);
    cs[0].fold(&r, end + 1_200_000, end + 1_200_000);
    assert_eq!(cs[0].clock_offset(2), None);
}

#[test]
fn e_counts_only_engines_whose_clock_is_verified() {
    let mut cs = mesh(3);
    cs[0].set_processed(Some(START + 100 * MS), None);
    cs[1].set_processed(Some(START + 104 * MS), None);
    cs[2].set_processed(Some(START + 90 * MS), None);
    let offsets = [0, 13 * MS as i64, 0];
    skewed(&mut cs, &offsets, START, START + 5 * PERIOD, 100_000);
    let now = START + 5 * PERIOD;
    assert_eq!(cs[0].estimate(now), Some(START + 100 * MS));
    let mut cs = mesh(3);
    cs[1].set_processed(Some(START + 104 * MS), None);
    skewed(&mut cs, &[0, 0, 0], START, START + 5 * PERIOD, 100_000);
    assert_eq!(
        cs[0].estimate(now),
        Some(START + 104 * MS + PERIOD - 100_000)
    );
}

fn unit(unit: u64, hash: u64) -> UnitRecord {
    UnitRecord {
        output: 0,
        unit,
        hash,
        fingerprint: 1,
        whole: true,
    }
}

// A unit is judged only once every engine producing reported it; one
// that withdrew is left out, so a diverged replica is not named again.
#[test]
fn a_unit_waits_for_every_engine_producing() {
    let mut cs = mesh(3);
    cs[0].record_unit(unit(40, 5));
    cs[1].record_unit(unit(40, 5));
    round(&mut cs, 0, &[]);
    assert_eq!(cs[0].unit_records(0, 40, 0), None);
    cs[2].withdraw(0);
    round(&mut cs, PERIOD, &[]);
    let records = cs[0].unit_records(0, 40, PERIOD).unwrap();
    assert_eq!(records, [(1, unit(40, 5)), (2, unit(40, 5))]);
    cs[2].record_unit(unit(40, 5));
    round(&mut cs, 2 * PERIOD, &[]);
    assert!(cs[0].committers(0, 40).is_empty());
}

#[test]
fn the_oldest_unit_record_leaves_first() {
    let mut c = Contact::new(1, Role::Engine, T);
    for u in 0..=UNITS as u64 {
        c.record_unit(unit(u, u));
    }
    assert_eq!(c.units_by(1, 0).len(), UNITS);
    assert_eq!(c.units_by(1, 0)[0].unit, 1);
}

// A verdict short of a majority of the configured engines, as when
// two of three were compared, withdraws the engine it names instead:
// it may resume on a later unit and never resyncs on it. The engines
// it agreed with are verified, the one it named is not.
#[test]
fn a_verdict_without_a_majority_withdraws_the_engine_it_names() {
    for stateless in [false, true] {
        let mut cs = mesh(3);
        cs[0].set_stateless(stateless);
        let _ = cs[0].verified.push(1);
        lose(&mut cs[0]);
        assert!(!cs[0].diverged());
        assert_eq!(cs[0].withdrawn(), Some(0));
        assert_ne!(cs[0].apart(), 0, "its content is in doubt: {stateless}");
        assert!(cs[0].verified(2) && !cs[0].verified(1));
    }
}

/// Commits a verdict that names voter 1 against 2 and has no majority.
pub(crate) fn lose(c: &mut Contact) {
    let entry = crate::entry::Entry {
        e_ns: 0,
        floor_ns: 0,
        body: crate::entry::Body::UnitVerdict {
            output: 0,
            unit: 40,
            diverged: vec![1],
            agreed: vec![2],
            majority: false,
        },
    };
    let entry = openraft::Entry {
        log_id: id(1, 5),
        payload: EntryPayload::Normal(entry.encode().unwrap()),
    };
    c.follow(Change::Committed(&entry), MS);
}

#[test]
fn a_committed_unit_verdict_naming_this_voter_diverges_it() {
    let verdict = |unit, index, diverged: std::vec::Vec<NodeId>| {
        let entry = crate::entry::Entry {
            e_ns: 0,
            floor_ns: 0,
            body: crate::entry::Body::UnitVerdict {
                output: 0,
                unit,
                diverged,
                agreed: vec![],
                majority: true,
            },
        };
        openraft::Entry {
            log_id: id(1, index),
            payload: EntryPayload::Normal(entry.encode().unwrap()),
        }
    };
    let mut c = Contact::new(1, Role::Engine, T);
    c.follow(Change::Committed(&verdict(40, 5, vec![2])), MS);
    assert!(!c.diverged());
    c.follow(Change::Committed(&verdict(41, 6, vec![1, 3])), MS);
    assert!(c.diverged() && c.withdrawn() == Some(0));
    // The verdict that diverged it is the one its log line names, and
    // a later one names the same divergence.
    assert_eq!(c.diverged_by(), Some((41, 6)));
    c.follow(Change::Committed(&verdict(42, 7, vec![1])), MS);
    assert_eq!(c.diverged_by(), Some((41, 6)));
    c.took_state(0);
    assert!(!c.diverged() && c.diverged_by().is_none());
}

// Each engine declares g = 2 ms; 3's clock drifted 8 ms off the
// others'. It requires the g it declares, so it stays unverified
// instead of raising the set's g to its offset.
#[test]
fn an_engine_requires_the_g_it_declares_however_far_its_clock_is() {
    let mut cs = mesh(3);
    for c in &mut cs {
        c.declare_guard(2 * MS);
    }
    let offsets = [0, 0, 8 * MS as i64];
    skewed(&mut cs, &offsets, START, START + 10 * PERIOD, 100_000);
    let now = START + 10 * PERIOD;
    let g: std::vec::Vec<_> = cs[0]
        .requirements(now)
        .iter()
        .map(|(v, r)| (*v, r.g))
        .collect();
    assert_eq!(g, [(1, 2 * MS), (2, 2 * MS), (3, 2 * MS)]);
    assert!(!cs[2].clock_verified(now + 8 * MS));
}

fn margin_timings() -> crate::observe::Timings {
    let floor = Requirement {
        w: 8 * MS,
        g: 2 * MS,
        m: 4 * MS,
    };
    crate::observe::Timings::new(floor, 20 * MS, true, 1, 50 * MS)
}

// An input readable 29.5 ms after its tick, as one read from a
// replicated upstream is: the margin it requires is 32 ms, and the
// leader raises M to it. One later than the arrival windows span is
// alarmed.
#[test]
fn a_late_input_raises_the_margin() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.set_config(config(&[&[1]]), &[]);
    for i in 0..mfdk_time::window::MEASURED {
        c.record_arrival(0, 29_500_000, i * 10_000);
    }
    let now = mfdk_time::window::MEASURED * 10_000;
    c.period(now, |_, _| {});
    let required = c.requirements(now);
    assert_eq!(required[0].1.m, 32 * MS);
    let current = crate::observe::derive(Requirement::default(), 20 * MS, true);
    let seen = margin_timings().observe(
        current,
        &required,
        crate::observe::Floors::default(),
        |_| true,
        now,
    );
    assert_eq!(seen.to.map(|t| t.m), Some(32 * MS));

    for i in 0..mfdk_time::window::MEASURED {
        let late = if i < 2 { 5_000_000_000 } else { MS };
        c.record_arrival(1, late, now + i);
    }
    c.period(now + MS, |_, _| {});
    let required = c.requirements(now + MS);
    let seen = margin_timings().observe(
        current,
        &required,
        crate::observe::Floors::default(),
        |_| true,
        now,
    );
    assert_eq!(seen.exceeds, [1]);
}

// Input 1 is late on 2 of its own 10^4 arrivals, past its p99.99;
// pooled with input 0's 10^4 punctual ones, they would sit at 1 in 10^4
// and leave M alone.
#[test]
fn each_input_counts_its_own_arrivals() {
    let mut c = Contact::new(1, Role::Engine, T);
    for i in 0..mfdk_time::window::MEASURED {
        c.record_arrival(0, MS, i);
        let late = if i < 2 { 29_500_000 } else { MS };
        c.record_arrival(1, late, i);
    }
    c.period(mfdk_time::window::MEASURED, |_, _| {});
    let own = c.requirements(mfdk_time::window::MEASURED);
    assert_eq!(own[0].1.m, 32 * MS);
}

// A 25p input arrives fewer times in 270 s than a window needs to
// count as measured. Its window keeps longer than 10^4 arrivals take,
// so from the 10^4th on every period reports the margin it requires.
#[test]
fn a_25p_input_requires_a_measured_margin() {
    let mut c = Contact::new(1, Role::Engine, T);
    let every = 40 * MS;
    c.arrival_period(0, every, 0);
    for i in 0..20_000 {
        let now = i * every;
        c.record_arrival(0, 29_500_000, now);
        if i + 1 >= MEASURED && i % 100 == 0 {
            c.period(now, |_, _| {});
            assert_eq!(c.requirements(now)[0].1.m, 32 * MS, "arrival {i}");
        }
    }
}

// A 29.97p period is no whole number of ns, so the one the window is
// set with is rounded down; each arrival is recorded up to 1 ms after
// it became readable, and one is never recorded. From the 10^4th
// arrival recorded on, every report still requires a measured margin.
#[test]
fn a_2997p_input_stays_measured_through_jitter_and_a_missed_arrival() {
    let mut c = Contact::new(1, Role::Engine, T);
    let end = |i: u64| i * 1_001_000_000_000 / 30_000;
    c.arrival_period(0, end(1), 0);
    let (late, missed) = (29_500_000, 12_345);
    let mut recorded = 0;
    let mut report = 0;
    for i in 0..25_000u64 {
        let jitter = (i.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32) % MS;
        let at = end(i + 1) + late + jitter;
        while report < at {
            if recorded >= MEASURED {
                c.period(report, |_, _| {});
                let m = c.requirements(report)[0].1.m;
                assert_eq!(m, 32 * MS, "arrival {i}, report at {report}");
            }
            report += PERIOD;
        }
        if i != missed {
            c.record_arrival(0, late, at);
            recorded += 1;
        }
    }
}

// Counted in report periods, these stand for a time: the sent reports an
// echo can still name, the exchanges a clock estimate draws on, and the wait
// before an empty engine proposes again.
#[test]
fn what_is_counted_in_periods_keeps_its_time() {
    let ms = |periods: u64| periods * PERIOD / MS;
    assert_eq!((ms(SENT as u64), ms(EXCHANGES as u64)), (2_048, 128));
    let (fewest, most) = crate::restart::RETRY_PERIODS;
    assert_eq!((ms(fewest), ms(most)), (20, 40));
}

// 2's clock runs 30 ms behind, beyond the silence time of 18 ms, yet
// its reports arrive every period: it counts, and with 3 it takes the
// input down.
#[test]
fn an_engine_heard_counts_whatever_its_clock_reads() {
    let mut cs = mesh(3);
    cs[0].set_readable(1);
    let offsets = [0, -30 * MS as i64, 0];
    skewed(&mut cs, &offsets, START, START + 5 * PERIOD, 100_000);
    assert_eq!(cs[0].readable_vote(0, START + 5 * PERIOD), Some(false));
}

// Three engines read input 2; two stop reading it, the vote is down,
// and the leader's liveness takes it down after the hold. Once two
// read it again it comes back up.
#[test]
fn an_input_unreadable_on_a_majority_goes_down_and_comes_back_up() {
    let mut cs = mesh(3);
    for c in &mut cs {
        c.set_readable(0b100);
    }
    round(&mut cs, 0, &[]);
    assert_eq!(cs[0].readable_vote(2, 0), Some(true));
    assert_eq!(cs[0].readable_vote(64, 0), None);
    let mut live = crate::observe::Liveness::new(20 * MS);
    cs[1].set_readable(0);
    round(&mut cs, PERIOD, &[]);
    assert_eq!(cs[0].readable_vote(2, PERIOD), Some(true), "one of three");
    cs[2].set_readable(0);
    let mut down = None;
    for t in (2 * PERIOD..100 * MS).step_by(PERIOD as usize) {
        round(&mut cs, t, &[]);
        if let Some(to) = live.observe(2, true, cs[0].readable_vote(2, t), 0, t) {
            down = Some((to, t));
            break;
        }
    }
    assert_eq!(down, Some((false, 2 * PERIOD + 60 * MS)));
    cs[1].set_readable(0b100);
    let mut up = None;
    for t in (100 * MS..200 * MS).step_by(PERIOD as usize) {
        round(&mut cs, t, &[]);
        up = up.or(live
            .observe(2, false, cs[0].readable_vote(2, t), 0, t)
            .map(|to| (to, t)));
    }
    assert_eq!(up, Some((true, 160 * MS)));
}

// Two engines and a witness: with the other engine gone, the survivor
// alone takes the input down.
#[test]
fn a_survivor_of_two_engines_decides_alone() {
    let mut cs = mesh(3);
    cs[2] = Contact::new(3, Role::Witness, T);
    cs[2].set_config(config(&[&[1, 2, 3]]), &[]);
    cs[0].set_readable(0);
    cs[1].set_readable(1);
    round(&mut cs, 0, &[]);
    assert_eq!(cs[0].readable_vote(0, 0), None, "one of two each way");
    let gone = T.silence() + PERIOD;
    round(&mut cs, gone, &[(1, 2), (2, 1), (2, 3), (3, 2)]);
    assert_eq!(cs[0].readable_vote(0, gone), Some(false));
}

// A clock verdict on 2 takes it out of E; one clearing it brings it
// back.
#[test]
fn a_voter_judged_off_the_clocks_leaves_e() {
    let verdict = |out| {
        let entry = crate::entry::Entry {
            e_ns: 0,
            floor_ns: 0,
            body: crate::entry::Body::ClockVerdict { voter: 2, out },
        };
        openraft::Entry {
            log_id: id(1, 5),
            payload: EntryPayload::Normal(entry.encode().unwrap()),
        }
    };
    let mut cs = mesh(2);
    cs[1].set_processed(Some(START + 104 * MS), None);
    skewed(&mut cs, &[0, 0], START, START + 5 * PERIOD, 100_000);
    let now = START + 5 * PERIOD;
    assert_eq!(
        cs[0].estimate(now),
        Some(START + 104 * MS + PERIOD - 100_000)
    );
    cs[0].follow(Change::Committed(&verdict(true)), now);
    assert_eq!(cs[0].estimate(now), None);
    cs[0].follow(Change::Committed(&verdict(false)), now);
    assert!(cs[0].estimate(now).is_some());
}

// The leader's clock runs 20 ms ahead, so its processed end lies 20 ms past
// the others'. E follows theirs while the leader is unverified or judged
// out, and takes its own end while it is neither, while no other counts, or,
// built, while no other that is built counts: a joiner's end says nothing of
// what the only full state processed.
#[test]
fn the_leaders_own_end_counts_only_while_its_clock_does() {
    let now = START + 5 * PERIOD;
    let theirs = START + 104 * MS + PERIOD - 100_000;
    let own = START + 124 * MS;
    let with = |off: i64, built: bool| {
        let mut cs = mesh(3);
        cs[0].set_processed(Some(own), None);
        cs[1].set_processed(Some(START + 104 * MS), None);
        cs[1].set_built(built, false);
        skewed(&mut cs, &[off, 0, 0], START, now, 100_000);
        cs
    };
    let ahead = now + OFF as u64;
    let mut joining = with(OFF, false);
    assert_eq!(joining[0].estimate(ahead), Some(theirs), "neither is built");
    joining[0].set_built(true, false);
    assert_eq!(joining[0].estimate(ahead), Some(own), "a joiner alone");
    let mut cs = with(OFF, true);
    cs[0].set_built(true, false);
    assert!(!cs[0].clock_verified(ahead));
    assert_eq!(cs[0].estimate(ahead), Some(theirs));
    let alone = ahead + T.silence();
    assert_eq!(cs[0].estimate(alone), Some(own), "no other counts");

    cs = with(0, true);
    cs[0].set_built(true, false);
    assert_eq!(cs[0].estimate(now), Some(own));
    cs[0].restore(&crate::observe::Observed {
        clock_out: [1].into(),
        ..Default::default()
    });
    assert!(cs[0].clock_verified(now));
    assert_eq!(cs[0].estimate(now), Some(theirs));
}

// The leader alone has its state built, so its end counts though its clock
// runs up to 1 s behind the engines' and is unverified. E is ahead of its
// own clock's by 2g at most, the furthest two verified clocks lie apart.
#[test]
fn a_clock_far_behind_adds_no_more_than_two_verified_ones_lie_apart() {
    let now = START + 100 * PERIOD;
    let t = Timing { m: 30 * MS, ..T };
    for off in [0, 5 * MS as i64, 1_000 * MS as i64] {
        let mut cs: std::vec::Vec<Contact> = (1..=3)
            .map(|me| Contact::new(me, Role::Engine, t))
            .collect();
        for (i, c) in cs.iter_mut().enumerate() {
            c.set_config(config(&[&[1, 2, 3]]), &[]);
            c.set_built(i == 0, false);
            c.set_processed(Some(now - 40 * MS), None);
        }
        skewed(&mut cs, &[0, off, off], START, now, 100_000);
        let ahead = cs[0].estimate(now).unwrap() - (now - t.m);
        assert!(ahead <= 2 * t.g, "clock {off} ns behind: {ahead} ns");
        assert_eq!(ahead > 0, off > 0, "clock {off} ns behind");
    }
}

// The engines' last end is 70 ms old when the next tick is due after
// another 40 ms, at 25 ticks a second. E is where the tick due now ends, so
// a floor stays c + w + 2g ahead of the clock over a raise and a lowering
// of M. A leader whose own end does not count adds nothing of its own, and
// a halted set's E stops at the lead cap past its end.
#[test]
fn e_is_no_older_than_the_margin() {
    let now = START + 5 * PERIOD;
    let small = Timing { m: 30 * MS, ..T };
    let large = Timing { m: 60 * MS, ..T };
    let at = |from: Timing, change: Option<(u64, Timing)>, off: i64, end: u64| {
        let mut cs: std::vec::Vec<Contact> = (1..=3)
            .map(|me| Contact::new(me, Role::Engine, from))
            .collect();
        for c in &mut cs {
            c.set_config(config(&[&[1, 2, 3]]), &[]);
        }
        cs[0].set_processed(Some(end), None);
        cs[1].set_processed(Some(end), None);
        if let Some((apply, to)) = change {
            cs[0].stored(id(1, 7), apply, Some(to), 0);
            cs[0].committed(id(1, 7), apply, Some(to), 0);
        }
        skewed(&mut cs, &[off, 0, 0], START, now, 100_000);
        let now = now.saturating_add_signed(off);
        let e = cs[0].estimate(now).unwrap();
        (e, e + cs[0].largest_from(e).lead_min())
    };
    let ahead = crate::observe::COMMIT_NS + T.guard();
    let end = now - 70 * MS;
    assert_eq!(at(small, None, 0, end), (now - small.m, now + ahead));
    for (from, to) in [(small, large), (large, small)] {
        for back in [10, 45, 65] {
            let (_, floor) = at(from, Some((now - back * MS, to)), 0, end);
            assert!(floor >= now + ahead, "{from:?} {back}: {floor}");
        }
    }
    let theirs = end + PERIOD - 100_000;
    assert_eq!(at(small, None, OFF, end).0, theirs, "its clock is off");
    let halted = now - 1_000 * MS;
    let (e, _) = at(small, None, 0, halted);
    assert_eq!(e, halted + PERIOD - 100_000 + T.cap);
}

// Engines a fault halted process no tick to estimate from. While all of
// them are halted E follows the clock, also where they restarted on the
// fault and processed none, and that of the others where the leader's own
// does not count. One that processes, or hangs, holds it to the
// ends.
#[test]
fn e_follows_the_clock_while_every_engine_is_halted() {
    let now = START + 5 * PERIOD;
    let m = 30 * MS;
    let e = |engines: [(Option<u64>, bool); 3], off: i64| {
        let mut cs: std::vec::Vec<Contact> = (1..=3)
            .map(|me| Contact::new(me, Role::Engine, Timing { m, ..T }))
            .collect();
        for (c, (processed, halted)) in cs.iter_mut().zip(engines) {
            c.set_config(config(&[&[1, 2, 3]]), &[]);
            c.set_processed(processed, None);
            if halted {
                c.set_halted();
            }
        }
        skewed(&mut cs, &[off, 0, 0], START, now, 100_000);
        cs[0].estimate(now.saturating_add_signed(off))
    };
    let old = Some(now - 1_000 * MS);
    let capped = Some(now - 1_000 * MS + PERIOD - 100_000 + T.cap);
    assert_eq!(e([(old, true); 3], 0), Some(now - m));
    assert_eq!(e([(None, true); 3], 0), Some(now - m));
    let joins = [(old, true), (None, true), (None, false)];
    assert_eq!(e(joins, 0), Some(now - m));
    assert_eq!(e([(old, true), (old, true), (old, false)], 0), capped);
    assert_eq!(e([(None, false); 3], 0), None);
    let theirs = Some(now - m - 100_000);
    assert_eq!(e([(old, true); 3], OFF), theirs, "sent the delay before");
    assert_eq!(e([(None, true); 3], OFF), theirs);
}

// A tick is due first on the most advanced clock: E is where that tick
// ends, so an engine ahead of the leader has as long to take a command as
// one at its clock. A clock behind the leader's adds nothing, nor does one
// that is not verified.
#[test]
fn e_follows_the_most_advanced_clock() {
    let now = START + 5 * PERIOD;
    let m = 30 * MS;
    let e = |offsets: [i64; 3]| {
        let mut cs: std::vec::Vec<Contact> = (1..=3)
            .map(|me| Contact::new(me, Role::Engine, Timing { m, ..T }))
            .collect();
        for c in &mut cs {
            c.set_config(config(&[&[1, 2, 3]]), &[]);
            c.set_processed(Some(now - 70 * MS), None);
        }
        skewed(&mut cs, &offsets, START, now, 100_000);
        cs[0].estimate(now)
    };
    let ms = MS as i64;
    assert_eq!(e([0, 0, 0]), Some(now - m));
    assert_eq!(e([0, 5 * ms, -3 * ms]), Some(now + 5 * MS - m));
    assert_eq!(e([0, -5 * ms, -3 * ms]), Some(now - m));
    assert_eq!(e([0, OFF, 0]), Some(now - m), "its clock is off");
}

// A timing entry held in time changes the timing from its apply point.
#[test]
fn a_timing_entry_changes_the_timing_from_its_apply_point() {
    let raised = Timing { w: 12 * MS, ..T };
    let entry = crate::entry::Entry {
        e_ns: 0,
        floor_ns: 0,
        body: crate::entry::Body::Timing {
            timing: raised,
            apply_ns: A,
        },
    };
    let entry = openraft::Entry {
        log_id: id(1, 7),
        payload: EntryPayload::Normal(entry.encode().unwrap()),
    };
    let mut c = Contact::new(1, Role::Engine, T);
    c.follow(Change::Stored(&entry), MS);
    c.follow(Change::Committed(&entry), 2 * MS);
    assert_eq!(c.next_timing(A - 1), Some(A));
    assert_eq!(c.next_timing(A), None);
    assert_eq!((c.timing(A - 1), c.timing(A)), (T, raised));
}

#[test]
fn input_records_travel_in_reports() {
    let mut cs = mesh(2);
    let record = InputRecord {
        input: 1,
        history_ns: 140 * MS,
        flow: 9,
        route: 7,
    };
    cs[1].set_inputs(&[record]);
    round(&mut cs, 0, &[]);
    assert_eq!(cs[0].input_records(0), [(2, record)]);
}

// A voter lost just before a tick's fence point, w before its end, is held
// silent by the tick's bound, M + D past it, whatever M is. With 2 ms of M
// or more that leaves a stalled voter 2 ms longer to report again.
#[test]
fn a_silence_takes_up_to_2_ms_of_the_margin() {
    let at = |m| Timing {
        w: 6 * MS,
        g: 6 * MS,
        d: 10 * MS,
        m,
        cap: 80 * MS,
    };
    let of = [0, MS, 2 * MS, 33 * MS].map(|m| at(m).silence());
    assert_eq!(of, [16 * MS, 17 * MS, 18 * MS, 18 * MS]);
}

// A report carries one port's record, each port's in turn. A voter holds a
// peer's newest of each port it has itself, for two seconds past the last
// one that arrived.
#[test]
fn port_records_travel_one_a_report_and_expire() {
    let mut cs = mesh(2);
    let record = |port, count| PortRecord {
        port,
        counts: [count, 0, 0],
        ..PortRecord::default()
    };
    cs[0].set_ports(vec![record(7, 0), record(8, 0)]);
    cs[1].set_ports(vec![record(7, 1), record(8, 2), record(9, 3)]);
    let held = |cs: &[Contact], now| {
        let mut held = cs[0].port_records(now);
        held.sort_by_key(|(_, r)| r.port);
        held
    };
    round(&mut cs, 0, &[]);
    assert!(held(&cs, 0).len() < 2);
    for i in 1..3 {
        round(&mut cs, i * PERIOD, &[]);
    }
    assert_eq!(
        held(&cs, 2 * PERIOD),
        [(2, record(7, 1)), (2, record(8, 2))]
    );
    cs[1].set_ports(vec![record(7, 4), record(8, 5), record(9, 6)]);
    for i in 3..6 {
        round(&mut cs, i * PERIOD, &[]);
    }
    let now = 5 * PERIOD;
    assert_eq!(held(&cs, now), [(2, record(7, 4)), (2, record(8, 5))]);
    assert_eq!(held(&cs, now + PORT_HELD), []);
}

/// `rtt` round trips from 1 to a peer of `role`, and as many periods of
/// jitter.
fn measured(role: Role, rtt: u64) -> Contact {
    let mut c = Contact::new(1, Role::Engine, T);
    c.set_config(config(&[&[1, 2, 3]]), &[]);
    for i in 0..mfdk_time::window::MEASURED {
        let now = i * PERIOD;
        c.record_jitter(0, now);
        c.period(now, |_, _| {});
        let mut r = report(2, i + 1, &[], None);
        r.own.role = role;
        r.sent_at = now + MS;
        r.echo = Some(Echo {
            process: 0,
            seq: i + 1,
            received_at: now + MS,
            silent_at: Some(0),
        });
        c.fold(&r, now + rtt, now + rtt);
    }
    c
}

#[test]
fn a_slow_witness_leaves_the_required_w_alone() {
    let now = mfdk_time::window::MEASURED * PERIOD;
    let fast = measured(Role::Engine, 100_000).required_w(now).unwrap();
    assert_eq!(fast, 4 * MS + 150_000 + 50_000);
    let slow = 5 * MS;
    let mut c = measured(Role::Engine, slow);
    let raised = c.required_w(now).unwrap();
    assert_eq!(raised, 4 * MS + slow + 50_000 + 50_000);
    c.period(now, |_, _| {});
    assert_eq!(
        c.requirements(now)[0],
        (
            1,
            Requirement {
                w: raised,
                ..Requirement::default()
            }
        )
    );
    assert_eq!(
        measured(Role::Witness, slow).required_w(now),
        None,
        "no engine peer measured"
    );
}

const TICK: Tick = Tick {
    output: 0,
    index: 1,
    start: 0,
    end: END,
    due: DUE,
};

fn status(c: &mut Contact, kind: Kind, digest: u64, rank: u8, silence: &[NodeId]) {
    let silence = Fixed::from_slice(silence).unwrap();
    c.set_status(&TICK, kind, digest, rank, silence, u64::MAX);
}

// A shadow voter reports its ticks withheld, so its peers commit
// through on that, but they do not hold back its own resume: the
// first unit whose hash equals a committed one resumes it.
#[test]
fn a_shadow_voter_resumes_on_its_first_matching_unit() {
    let mut cs = mesh(2);
    let own = unit(TICK.index, 5);
    status(&mut cs[1], Kind::Committed, 0, 0, &[]);
    cs[1].record_unit(own);
    cs[0].set_shadow(true);
    status(&mut cs[0], Kind::Withheld, 0, 1, &[]);
    cs[0].record_unit(own);
    round(&mut cs, 0, &[]);
    assert_eq!(
        cs[0].unit_resume(&TICK, Unit::at(TICK.index, TICK.start)),
        crate::verify::Resume::Resume
    );
    // Outside shadow the same withheld tick waits.
    cs[0].set_shadow(false);
    status(&mut cs[0], Kind::Withheld, 0, 1, &[]);
    assert_eq!(
        cs[0].unit_resume(&TICK, Unit::at(TICK.index, TICK.start)),
        crate::verify::Resume::Wait
    );
}

// A unit begun before a memory was reset mixes two of them, such as an audio
// page over that tick: it neither resumes the voter nor diverges it.
#[test]
fn a_unit_begun_before_a_reset_is_compared_with_none() {
    let mut cs = mesh(2);
    let next = Tick {
        index: 2,
        start: END,
        end: 2 * END,
        due: END + DUE,
        ..TICK
    };
    cs[0].misread(1);
    cs[0].set_shadow(true);
    for (c, kind) in cs.iter_mut().zip([Kind::Withheld, Kind::Committed]) {
        c.set_status(&next, kind, c.apart(), 0, Fixed::new(), u64::MAX);
        c.record_unit(unit(next.index, 5));
    }
    round(&mut cs, 0, &[]);
    let compared = |c: &Contact| c.unit_resume(&next, Unit::at(next.index, next.start));
    assert_eq!(compared(&cs[0]), crate::verify::Resume::Resume);
    // By then the peer is silent, and none without a misread is heard.
    assert!(cs[0].ask_reset(&next, 1_000 * DUE) && cs[0].place_reset(next.end));
    assert_eq!(compared(&cs[0]), crate::verify::Resume::Wait);
}

// A voter in shadow with no hashed output leaves it at a unit that
// started at or after the first tick of its output reported there,
// once established: not before that tick is reported, not on a unit
// begun before it, not before its join is done, and not outside
// shadow.
#[test]
fn an_unverified_voter_leaves_shadow_at_a_unit_whole_there_once_joined() {
    let mut cs = mesh(1);
    let c = &mut cs[0];
    c.set_built(true, false);
    let first = Tick {
        start: 5 * MS,
        ..TICK
    };
    let at = |start| [(0, Some(Unit::at(0, start)))].into_iter();
    c.set_shadow(true);
    assert!(
        !c.leave_shadow_unverified(0, at(first.start)),
        "none reported"
    );
    c.set_status(&first, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
    assert!(
        !c.leave_shadow_unverified(0, at(first.start - 1)),
        "begun before"
    );
    assert!(!c.leave_shadow_unverified(0, [(1, Some(Unit::at(0, first.start)))].into_iter()));
    assert!(
        !c.leave_shadow_unverified(0, [(0, None)].into_iter()),
        "no unit"
    );
    c.set_joined(first.start + 1);
    assert!(
        !c.leave_shadow_unverified(0, at(first.start)),
        "before the join"
    );
    assert!(c.shadow());
    assert!(c.leave_shadow_unverified(0, at(first.start + 1)));
    assert!(!c.shadow());
    assert!(
        !c.leave_shadow_unverified(0, at(first.start + 1)),
        "outside shadow"
    );
}

// A voter's join counts only once its state is built, and a hand-off
// of the set's state starts it again: a unit begun before the hand-off
// holds samples computed without that state, so it does not take the
// voter out of shadow unverified, whether the voter joined missing its
// state or joined built and took the set's state since. A unit begun
// at the join after the hand-off does.
#[test]
fn an_unverified_voter_leaves_shadow_on_no_unit_begun_before_a_hand_off() {
    let first = Tick {
        start: 5 * MS,
        ..TICK
    };
    let at = |start| [(0, Some(Unit::at(0, start)))].into_iter();
    for missing in [true, false] {
        let mut cs = mesh(1);
        let c = &mut cs[0];
        c.set_shadow(true);
        c.set_status(&first, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
        c.set_built(!missing, false);
        c.set_joined(first.start);
        if missing {
            assert!(
                !c.leave_shadow_unverified(0, at(first.start)),
                "joined missing its state"
            );
        }
        c.took_state(0);
        c.set_joined(first.start + 2 * MS);
        assert!(
            !c.leave_shadow_unverified(0, at(first.start + MS)),
            "begun before the hand-off, missing {missing}"
        );
        assert!(c.leave_shadow_unverified(0, at(first.start + 2 * MS)));
    }
    // A state no longer built drops the join.
    let mut cs = mesh(1);
    let c = &mut cs[0];
    c.set_built(true, false);
    c.set_joined(first.start);
    assert!(c.established(first.start));
    c.set_built(false, false);
    assert!(!c.established(first.start));
}

// A joiner whose outputs are all L2 hashes nothing, so it leaves the
// shadow its hand-off put it in unverified: at its first unit that
// started past the last tick it withheld before the hand-off, once
// its join is done again since. Not at a unit begun before, and not
// before that join.
#[test]
fn an_unverified_joiner_leaves_shadow_at_its_first_whole_unit_once_joined() {
    let mut cs = mesh(1);
    let c = &mut cs[0];
    let at = |start| [(0, Some(Unit::at(0, start)))].into_iter();
    c.set_built(false, false);
    c.diverge();
    c.set_status(&TICK, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
    c.took_state(0);
    assert!(c.shadow(), "a hand-off puts it in shadow");
    c.set_joined(TICK.end + MS);
    assert!(
        !c.leave_shadow_unverified(0, at(TICK.start)),
        "begun before"
    );
    assert!(
        !c.leave_shadow_unverified(0, at(TICK.end)),
        "before the join"
    );
    assert!(c.leave_shadow_unverified(0, at(TICK.end + MS)));
    assert!(!c.shadow());
    assert_eq!(c.withdrawn(), None);
}

// Already in shadow, a voter told of a bad tick never leaves it unverified:
// after a unit begun past that tick it diverges, to take the state of a
// peer that commits. One that just took a state leaves.
#[test]
fn an_unverified_voter_told_of_a_bad_tick_takes_the_state_of_a_committer() {
    let at = |start| [(0, Some(Unit::at(0, start)))].into_iter();
    for (commits, taken) in [(true, false), (false, false), (true, true)] {
        let mut cs = mesh(2);
        for c in &mut cs {
            c.set_identity([1; 32], Default::default(), [0; 32]);
            c.set_built(true, false);
        }
        if commits {
            cs[1].set_processed(Some(TICK.end), None);
        }
        let mut sent = vec![];
        cs[1].period(TICK.due, |to, r| sent.push((to, r.clone())));
        let c = &mut cs[0];
        for (_, r) in sent.iter().filter(|(to, _)| *to == 1) {
            c.fold(r, TICK.due, TICK.due);
        }
        c.set_shadow(true);
        c.missed(TICK.end);
        if taken {
            c.took_state(0);
        }
        c.set_joined(0);
        c.set_status(&TICK, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
        let case = format!("{commits} {taken}");
        if !taken {
            assert!(!c.leave_shadow_unverified(TICK.due, at(TICK.start)));
            assert!(!c.diverged(), "{case}: begun before");
        }
        let left = c.leave_shadow_unverified(TICK.due, at(TICK.end));
        assert_eq!((left, c.diverged()), (taken, commits && !taken), "{case}");
        // No unit was compared, so a tick it withheld still counts.
        if left {
            let now = TICK.due + PERIOD;
            cs[1].set_status(&TICK, Kind::Committed, 7, 0, Ids::new(), u64::MAX);
            round(&mut cs, now, &[]);
            assert_ne!(cs[0].apart(), 0, "{case}");
        }
    }
}

// A hash of a tick withheld in shadow is compared to resume the voter
// and carried in no report, so once the voter resumes no verdict
// counts it: a unit of a tick it withheld, whose committers differ,
// waits for the voter's record rather than taking its hash as the
// majority.
#[test]
fn a_unit_withheld_in_shadow_counts_in_no_verdict() {
    let mut cs = mesh(3);
    for c in &mut cs[..2] {
        status(c, Kind::Committed, 0, 0, &[]);
    }
    cs[0].record_unit(unit(TICK.index, 1));
    cs[1].record_unit(unit(TICK.index, 2));
    cs[2].set_shadow(true);
    cs[2].record_shadow_unit(unit(TICK.index, 2));
    cs[2].resume();
    cs[2].record_shadow_unit(unit(TICK.index + 1, 2));
    round(&mut cs, 0, &[]);
    assert_eq!(cs[0].unit_records(0, TICK.index, 0), None);
    assert!(cs[2].units_by(3, 0).is_empty());
}

// A joiner in shadow starts mid-unit: an audio page spans many ticks,
// and one that began before the joiner's first tick holds samples it
// did not compute, so its hash differs from the committed one without
// the state differing. Such a unit waits; one that began at the first
// tick is compared.
#[test]
fn a_shadow_voter_waits_on_a_unit_begun_before_its_first_tick() {
    use crate::verify::Resume;
    let mut cs = mesh(2);
    trust(&mut cs[0], 2);
    cs[1].set_built(true, false);
    status(&mut cs[1], Kind::Committed, 0, 0, &[]);
    cs[1].record_unit(unit(TICK.index, 5));
    cs[0].set_shadow(true);
    cs[0].record_unit(unit(TICK.index, 6));
    round(&mut cs, 0, &[]);
    let first = Tick {
        start: 5 * MS,
        ..TICK
    };
    assert_eq!(
        cs[0].unit_resume(&first, Unit::at(first.index, first.start)),
        Resume::Wait
    );
    cs[0].set_status(&first, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
    assert_eq!(
        cs[0].unit_resume(&first, Unit::at(first.index, TICK.start)),
        Resume::Wait
    );
    assert_eq!(
        cs[0].unit_resume(&first, Unit::at(first.index, first.start)),
        Resume::Diverged
    );
}

// An audio tick longer than a page completes two: tick 3 of 1920
// samples completes pages 5 and 6. Each is its own unit, so the
// withdrawn voter compares page 6 with page 6 alone, and a peer's
// page 5 that differs from it decides nothing.
#[test]
fn a_tick_that_completes_two_pages_compares_each_on_its_own() {
    use crate::verify::Resume;
    let mut cs = mesh(2);
    trust(&mut cs[0], 2);
    cs[1].set_built(true, false);
    let tick = Tick { index: 3, ..TICK };
    cs[0].withdraw(0);
    cs[1].set_status(&tick, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
    cs[1].record_unit(unit(5, 7));
    cs[1].record_unit(unit(6, 5));
    cs[0].record_unit(unit(6, 5));
    round(&mut cs, 0, &[]);
    let page = Unit::at(6, tick.start);
    assert_eq!(cs[0].unit_resume(&tick, page), Resume::Resume);
    cs[1].record_unit(unit(6, 6));
    round(&mut cs, 0, &[]);
    assert_eq!(cs[0].unit_resume(&tick, page), Resume::Diverged);
}

// Every output keeps its withheld bound, the seventeenth too: a unit
// of it that began before its last withheld tick ended waits, and one
// that began after resumes.
#[test]
fn a_withheld_bound_holds_past_sixteen_outputs() {
    use crate::verify::Resume;
    let mut cs = mesh(2);
    let last = Tick { output: 16, ..TICK };
    cs[0].withdraw(0);
    for output in 0..=16 {
        let tick = Tick { output, ..TICK };
        cs[0].set_status(&tick, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
    }
    cs[1].set_status(&last, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
    let record = UnitRecord {
        output: 16,
        ..unit(TICK.index, 5)
    };
    cs[1].record_unit(record);
    cs[0].record_unit(record);
    round(&mut cs, 0, &[]);
    let begun = |start| cs[0].unit_resume(&last, Unit::at(TICK.index, start));
    assert_eq!(begun(TICK.start), Resume::Wait);
    assert_eq!(begun(TICK.end), Resume::Resume);
}

// The shadow bound is each output's own. A joiner's first tick of a
// long-tick output reported first starts before its first tick of a
// short-tick one; a unit of the second output that began in between
// holds samples the joiner did not compute and waits.
#[test]
fn a_shadow_voter_waits_on_each_outputs_own_first_tick() {
    use crate::verify::Resume;
    let mut cs = mesh(2);
    trust(&mut cs[0], 2);
    cs[1].set_built(true, false);
    let audio = |t: Tick| Tick { output: 1, ..t };
    status(&mut cs[1], Kind::Committed, 0, 0, &[]);
    cs[1].set_status(&audio(TICK), Kind::Committed, 0, 0, Ids::new(), u64::MAX);
    cs[1].record_unit(UnitRecord {
        output: 1,
        ..unit(TICK.index, 5)
    });
    cs[0].set_shadow(true);
    cs[0].record_unit(UnitRecord {
        output: 1,
        ..unit(TICK.index, 6)
    });
    round(&mut cs, 0, &[]);
    cs[0].set_status(&TICK, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
    let first = audio(Tick {
        start: 5 * MS,
        ..TICK
    });
    assert_eq!(
        cs[0].unit_resume(&first, Unit::at(first.index, TICK.start)),
        Resume::Wait
    );
    cs[0].set_status(&first, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
    assert_eq!(
        cs[0].unit_resume(&first, Unit::at(first.index, TICK.start)),
        Resume::Wait
    );
    assert_eq!(
        cs[0].unit_resume(&first, Unit::at(first.index, first.start)),
        Resume::Diverged
    );
}

const SECOND: Tick = Tick {
    index: 2,
    start: END,
    end: 2 * END,
    due: DUE + END,
    ..TICK
};

// A report that arrives late carries two ticks committed and the units
// of both, which the withdrawn voter awaits. A unit that differs
// diverges it, older or newer than an equal one: the newer is how the
// onset of a divergence looks. Only when both are equal does it resume.
#[test]
fn an_awaited_unit_that_differs_outweighs_an_equal_one_in_one_report() {
    for (hashes, diverged) in [([5, 6], true), ([6, 5], true), ([5, 5], false)] {
        let mut cs = mesh(2);
        trust(&mut cs[0], 2);
        cs[1].set_built(true, false);
        cs[0].withdraw(0);
        for (tick, hash) in [TICK, SECOND].iter().zip(hashes) {
            cs[1].set_status(tick, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
            cs[1].record_unit(unit(tick.index, 5));
            cs[0].record_unit(unit(tick.index, hash));
            cs[0].await_unit(tick, Unit::at(tick.index, tick.start));
        }
        round(&mut cs, 0, &[]);
        assert_eq!(cs[0].diverged(), diverged, "{hashes:?}");
        assert_eq!(cs[0].withdrawn(), diverged.then_some(0), "{hashes:?}");
    }
}

// A unit is hashed from what was committed, so the withdrawn voter
// records its own after deciding the tick, and after the committer's
// report arrived: its record alone decides then, equal resuming it and
// different diverging it. A unit it records sampled never decides and
// is no longer awaited.
#[test]
fn a_unit_recorded_after_its_tick_is_decided_resumes_the_voter() {
    for (hash, diverged) in [(5, false), (6, true)] {
        let mut cs = mesh(2);
        trust(&mut cs[0], 2);
        cs[1].set_built(true, false);
        cs[0].withdraw(0);
        cs[1].set_status(&TICK, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
        cs[1].record_unit(unit(TICK.index, 5));
        cs[0].await_unit(&TICK, Unit::at(TICK.index, TICK.start));
        round(&mut cs, 0, &[]);
        assert_eq!(cs[0].withdrawn(), Some(0), "no record of its own yet");
        cs[0].record_unit(unit(TICK.index, hash));
        assert_eq!(cs[0].diverged(), diverged, "{hash}");
        assert_eq!(cs[0].withdrawn(), diverged.then_some(0), "{hash}");
    }
    let mut c = Contact::new(1, Role::Engine, T);
    c.withdraw(0);
    c.await_unit(&TICK, Unit::at(TICK.index, TICK.start));
    c.record_unit(UnitRecord {
        whole: false,
        ..unit(TICK.index, 5)
    });
    assert!(c.awaited.is_empty());
}

// A peer's status of a tick leaves its reports at the status's end,
// and the voter's own record of a unit can land later than that. The
// peer seen committing the tick when the voter decided it still
// counts: its record decides the unit, equal resuming the voter and
// different diverging it.
#[test]
fn a_unit_recorded_after_the_committers_status_ended_resumes_the_voter() {
    let until = 10 * MS;
    for (hash, diverged) in [(5, false), (6, true)] {
        let mut cs = mesh(2);
        trust(&mut cs[0], 2);
        cs[1].set_built(true, false);
        cs[0].withdraw(0);
        cs[1].set_status(&TICK, Kind::Committed, 0, 0, Ids::new(), until);
        round(&mut cs, 0, &[]);
        cs[0].await_unit(&TICK, Unit::at(TICK.index, TICK.start));
        cs[1].record_unit(unit(TICK.index, 5));
        round(&mut cs, until + 1, &[]);
        assert!(cs[0].committers(0, TICK.index).is_empty(), "status ended");
        assert_eq!(cs[0].withdrawn(), Some(0), "no record of its own yet");
        cs[0].record_unit(unit(TICK.index, hash));
        assert_eq!(cs[0].diverged(), diverged, "{hash}");
        assert_eq!(cs[0].withdrawn(), diverged.then_some(0), "{hash}");
    }
}

// The end of the last withheld tick only moves later, so a unit that
// started before it never decides and is not awaited.
#[test]
fn a_unit_begun_before_the_last_withheld_tick_is_not_awaited() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.withdraw(0);
    c.set_status(&TICK, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
    for tick in [TICK, SECOND] {
        c.record_unit(unit(tick.index, 5));
        c.await_unit(&tick, Unit::at(tick.index, tick.start));
    }
    let awaited: std::vec::Vec<_> = c.awaited.iter().map(|a| (a.0, a.1, a.2)).collect();
    assert_eq!(
        awaited,
        [(0, SECOND.index, Unit::at(SECOND.index, SECOND.start))]
    );
}

// The units awaited were decided in a shadow or a withdrawal the voter
// has left, or under a state an install replaced: every way out drops
// them, so no report folded later compares them.
#[test]
fn every_way_out_of_shadow_drops_the_awaited_units() {
    let exits: [fn(&mut Contact); 4] = [
        Contact::resume,
        Contact::diverge,
        |c| c.installed(id(1, 9), 0),
        |c| c.set_shadow(false),
    ];
    for (exit, name) in exits
        .into_iter()
        .zip(["resume", "diverge", "install", "set_shadow"])
    {
        let mut c = Contact::new(1, Role::Engine, T);
        c.set_shadow(true);
        c.record_unit(unit(TICK.index, 5));
        c.await_unit(&TICK, Unit::at(TICK.index, TICK.start));
        assert_eq!(c.awaited.len(), 1, "{name}");
        exit(&mut c);
        assert!(c.awaited.is_empty(), "{name}");
    }
}

// Voter 1 holds the tick with digest 7 at rank 1; 2 and 3 report.
fn judged(two: (Kind, u64, u8), three: (Kind, u64, u8)) -> Evidence {
    let mut cs = mesh(3);
    status(&mut cs[1], two.0, two.1, two.2, &[]);
    status(&mut cs[2], three.0, three.1, three.2, &[]);
    // The second report echoes the first, sent past the fence point.
    rounds(&mut cs, DUE - PERIOD, DUE, &[]);
    cs[0].evidence(&TICK, 7, 1, DUE)
}

#[test]
fn a_held_tick_commits_through_on_each_kind_of_evidence() {
    use Kind::{Committed, Held, Withheld};
    let none = Evidence::Through(Ids::new());
    assert_eq!(judged((Withheld, 0, 0), (Held, 7, 0)), none);
    assert_eq!(judged((Committed, 7, 0), (Held, 9, 2)), none);
    assert_eq!(judged((Held, 9, 2), (Withheld, 9, 2)), none);
    // Held with another digest at a higher rank: no evidence yet.
    assert_eq!(judged((Held, 9, 0), (Withheld, 0, 0)), Evidence::Wait);
    // Nor at the same rank: a voter gives evidence only to one it
    // ranks before.
    assert_eq!(judged((Held, 9, 1), (Withheld, 0, 0)), Evidence::Wait);
    // Committed with another digest withholds that tick.
    assert_eq!(
        judged((Committed, 0, 0), (Withheld, 0, 0)),
        Evidence::Withhold
    );
}

// A withdrawn voter commits through on evidence too, so its
// withdrawal says nothing of the tick: only its status does.
#[test]
fn a_withdrawn_voter_without_a_status_is_no_evidence() {
    let mut cs = mesh(3);
    status(&mut cs[2], Kind::Withheld, 0, 0, &[]);
    cs[1].withdraw(0);
    cs[1].set_processed(Some(END), None);
    round(&mut cs, DUE, &[]);
    assert_eq!(cs[0].evidence(&TICK, 7, 1, DUE), Evidence::Wait);
    status(&mut cs[1], Kind::Committed, 9, 2, &[]);
    round(&mut cs, DUE + PERIOD, &[]);
    assert_eq!(
        cs[0].evidence(&TICK, 7, 1, DUE + PERIOD),
        Evidence::Withhold
    );
}

// 3 is gone. Silence counts once a majority, 1 included, held it
// silent in reports sent at or after the tick's due time.
#[test]
fn silence_counts_from_a_majority_of_reports_at_or_after_the_due_time() {
    let mut cs = mesh(3);
    cs.iter_mut().for_each(Contact::long_verified);
    rounds(&mut cs, 0, 2 * PERIOD, &[]);
    status(&mut cs[1], Kind::Held, 7, 2, &[]);
    let away = [(3, 1), (3, 2)];
    let silent_from = 2 * PERIOD + T.silence();
    let due = silent_from + 4 * PERIOD;
    let tick = Tick { due, ..TICK };
    rounds(&mut cs, 3 * PERIOD, due - PERIOD, &away);
    // Both hold 3 silent, but 2's last report predates the due time.
    assert_eq!(cs[0].evidence(&tick, 7, 1, due), Evidence::Wait);
    round(&mut cs, due, &away);
    let three = Fixed::from_slice(&[3]).unwrap();
    assert_eq!(cs[0].evidence(&tick, 7, 1, due), Evidence::Through(three));
}

// 1 alone holds 3 silent: 2 still hears 3, so it is no silence.
#[test]
fn silence_held_by_this_voter_alone_is_no_evidence() {
    let mut cs = mesh(3);
    rounds(&mut cs, 0, 2 * PERIOD, &[]);
    status(&mut cs[1], Kind::Held, 7, 2, &[]);
    let due = 2 * PERIOD + T.silence() + 4 * PERIOD;
    let tick = Tick { due, ..TICK };
    rounds(&mut cs, 3 * PERIOD, due, &[(3, 1)]);
    assert!(cs[0].silent(3, due));
    assert_eq!(cs[0].evidence(&tick, 7, 1, due), Evidence::Wait);
}

// 1 commits a tick through on 3's silence, and a report of 3 that had
// arrived before is folded only then: 1's echo of it is void for the tick.
#[test]
fn an_echo_repeats_a_silence_counted_before_the_report_was_folded() {
    let mut cs = mesh(3);
    rounds(&mut cs, 0, 2 * PERIOD, &[]);
    let counted = 2 * PERIOD + T.silence();
    assert!(cs[0].silent(3, counted));
    cs[0].state_silence(&[3], counted);
    let mut late = None;
    cs[2].period(counted - 1, |to, r| {
        late = (to == 1).then(|| r.clone()).or(late.take())
    });
    cs[0].fold(&late.unwrap(), counted - 1, counted);
    let mut echo = None;
    cs[0].period(counted + 1, |to, r| {
        echo = (to == 3).then_some(r.echo).flatten().or(echo)
    });
    assert_eq!(echo.unwrap().silent_at, Some(counted));
}

// A voter that has just started cannot know what its earlier process
// echoed: it states no silence until its clock is verified, and then none
// for a tick whose fence point lies within 2g.
#[test]
fn a_voter_states_a_silence_only_past_what_an_earlier_process_echoed() {
    let mut cs = mesh(3);
    let away = [(3, 1), (3, 2)];
    let mut stated = std::vec::Vec::new();
    for now in (0..5 * PERIOD).step_by(PERIOD as usize) {
        round(&mut cs, now, &away);
        let r = cs[0].peer(2).unwrap().last.as_ref().unwrap();
        stated.extend(r.silent.iter().map(|s| (now, s.voter, s.heard_through)));
    }
    let (first, _, through) = stated[0];
    assert!(first > 0, "no exchange yet, so no verified clock");
    assert_eq!(through, first + 2 * T.g);
    assert!(stated.iter().all(|s| (s.1, s.2) == (3, through)));
}

// w and M change at the tick's start. Until 3 reports that it follows the
// change, it may have decided the tick under the values before or after it,
// however long ago that was: 1 counts its silence by the larger of each,
// and not at all while it only has the change listed.
#[test]
fn a_silence_counts_by_the_larger_timing_around_a_change() {
    let mut c = mesh(3).remove(0);
    for (w, m) in [(T.w + 4 * MS, 5 * MS), (T.w - 4 * MS, 0)] {
        let mut c = mesh(3).remove(0);
        c.timings[0].1.m = 2 * MS;
        let old = c.timing(0);
        let high = Some((w.max(old.w), m.max(old.m)));
        let to = Timing { w, m, ..old };
        c.stored(id(1, 5), A, Some(to), 0);
        assert_eq!(c.timing_high(3, A, A), high, "not settled");
        let before = Some((old.w, old.m));
        assert_eq!(c.timing_high(3, A - 1, A), before, "before it");
        c.take_decided(5, A);
        c.known.clear();
        let mut three = mesh(3).remove(2);
        let mut tell = |c: &mut Contact, now| {
            let mut sent = None;
            three.period(now, |to, r| {
                sent = (to == 1).then(|| r.clone()).or(sent.take())
            });
            c.fold(&sent.unwrap(), now, now);
            three.note_commit(id(1, 5));
        };
        tell(&mut c, A);
        let late = A + 60_000 * MS;
        assert_eq!(c.timing_high(3, late, late), high, "not committed there");
        tell(&mut c, A + MS);
        assert_eq!(c.timing_high(3, late, late), Some((w, m)), "followed");
        assert_eq!(c.timing_high(3, A, late), high, "not yet at the tick");
        assert_eq!(c.timing_high(2, late, late), high, "2 told nothing");
    }
    let mut peer = mesh(3).remove(1);
    peer.stored(id(1, 5), A, Some(Timing { w: 12 * MS, ..T }), 0);
    let mut listed = None;
    peer.period(20 * MS, |to, r| {
        listed = (to == 1).then(|| r.clone()).or(listed.take())
    });
    c.fold(&listed.unwrap(), 20 * MS, 20 * MS);
    assert_eq!(c.timing_high(3, A, 20 * MS), None);
    assert_eq!(c.timing_high(3, A - 1, 20 * MS), Some((T.w, T.m)));
}

#[test]
fn a_commit_through_on_this_voters_silence_withholds_and_names_it() {
    let mut cs = mesh(3);
    status(&mut cs[1], Kind::Committed, 7, 0, &[1]);
    status(&mut cs[2], Kind::Held, 7, 2, &[]);
    round(&mut cs, DUE, &[]);
    assert_eq!(cs[0].evidence(&TICK, 7, 1, DUE), Evidence::Withhold);
    assert_eq!(cs[0].named(0), Some(TICK.index));
    assert_eq!(cs[2].named(0), None);
}

#[test]
fn statuses_travel_as_runs_and_unresolved_entries_by_index() {
    let mut c = mesh(2).remove(0);
    let tick = |output, index| Tick {
        output,
        index,
        ..TICK
    };
    let mut set = |output, index, kind, digest| {
        c.set_status(&tick(output, index), kind, digest, 0, Ids::new(), u64::MAX)
    };
    for i in 0..4 {
        set(0, i, Kind::Committed, 0);
    }
    set(0, 4, Kind::Held, 7);
    set(1, 2, Kind::Withheld, 0);
    // A later status of a tick replaces the earlier one.
    set(0, 4, Kind::Committed, 0);
    c.stored(id(1, 5), A, None, 10 * MS);
    c.committed(id(1, 5), A, None, DEADLINE);
    let mut sent = None;
    c.period(DEADLINE, |_, r| sent = Some(r.clone()));
    let r = sent.unwrap();
    let runs: std::vec::Vec<_> = r.status.iter().map(|s| (s.output, s.from, s.to)).collect();
    assert_eq!(runs, [(0, 0, 5), (1, 2, 3)]);
    assert_eq!(r.unresolved[..], [5]);
}

#[test]
fn a_tick_is_in_doubt_from_the_apply_point_of_an_unresolved_entry() {
    let mut c = mesh(2).remove(0);
    assert!(!c.in_doubt(A, DEADLINE));
    c.stored(id(1, 5), A, None, 10 * MS);
    c.committed(id(1, 5), A, None, DEADLINE);
    assert!(c.in_doubt(A, DEADLINE));
    assert!(!c.in_doubt(A - 1, DEADLINE));
}

// A 50p output beside a 1 ms one whose status changes every tick: more
// statuses than the record preallocates, more runs than a report
// carries. The slow output's status stays in every report until its
// `until`, then leaves.
#[test]
fn a_slow_outputs_status_stays_in_the_reports_until_its_until() {
    let mut c = mesh(2).remove(0);
    let video = Tick {
        output: 0,
        index: 100,
        ..TICK
    };
    c.set_status(&video, Kind::Committed, 0, 0, Ids::new(), 40 * MS);
    for i in 0..2 * TICKS as u64 {
        let audio = Tick {
            output: 1,
            index: 2_000 + i,
            ..TICK
        };
        c.set_status(&audio, Kind::Committed, i % 2, 0, Ids::new(), 40 * MS);
    }
    let mut sent = None;
    c.period(40 * MS, |_, r| sent = Some(r.status.clone()));
    let runs = sent.take().unwrap();
    assert_eq!(runs.len(), RUNS);
    assert!(
        runs.iter().any(|r| (r.output, r.from) == (0, 100)),
        "{runs:?}"
    );
    c.period(40 * MS + 1, |_, r| sent = Some(r.status.clone()));
    assert!(sent.unwrap().is_empty());
}

// 1 applied entry 5 and decided the tick holding it; 2's commit index
// is below 5, so 1 keeps listing it to 2 until 2 reports it committed.
#[test]
fn an_applied_entry_stays_listed_to_a_voter_whose_commit_is_below_it() {
    let mut cs = mesh(2);
    cs[0].stored(id(1, 5), A, None, 10 * MS);
    cs[0].committed(id(1, 5), A, None, 10 * MS);
    cs[1].note_commit(id(1, 4));
    round(&mut cs, 30 * MS, &[]);
    cs[0].forget_through(A);
    let mut listed = None;
    cs[0].period(32 * MS, |_, r| listed = Some(r.listed.clone()));
    assert_eq!(listed.unwrap()[0].log_id, id(1, 5));
    cs[1].note_commit(id(1, 5));
    round(&mut cs, 34 * MS, &[]);
    cs[0].forget_through(A);
    assert_eq!(held(&cs[0], id(1, 5)), None);
}

// Restarted at 100 ms on a store holding entry 5 above its snapshot,
// applied at 50 ms, its commit known before this voter processed a
// tick: replay applies it before the first, so it degrades none. One
// applying after the restart whose deadline passed is unresolved as
// ever.
#[test]
fn an_entry_restored_above_the_snapshot_and_applied_before_the_restart_degrades_nothing() {
    let mut c = Contact::new(1, Role::Engine, T);
    let now = 100 * MS;
    c.follow(Change::Restored(&stored_entry(id(1, 5), 0, 50 * MS)), now);
    c.follow(Change::Restored(&stored_entry(id(1, 6), 0, now + MS)), now);
    c.follow(Change::Committed(&stored_entry(id(1, 5), 0, 50 * MS)), now);
    assert_eq!(held(&c, id(1, 5)), Some(Held::InTime));
    assert!(!c.in_doubt(now, now));
    assert_eq!(held(&c, id(1, 6)), Some(Held::Unresolved));
    let mut listed = None;
    c.set_config(config(&[&[1, 2]]), &[]);
    c.period(now, |_, r| listed = Some(r.listed.clone()));
    assert_eq!(listed.unwrap().len(), 2, "both listed");
}

// The same store, a peer listing entry 5 as committed before this log
// commits it: it is held in time all the same, as this voter processed no
// tick.
#[test]
fn a_restored_entry_a_peer_lists_as_committed_first_is_held_in_time() {
    let mut cs = mesh(2);
    let now = 100 * MS;
    let e = stored_entry(id(1, 5), 0, 50 * MS);
    for c in &mut cs {
        c.follow(Change::Restored(&e), now);
    }
    cs[1].follow(Change::Committed(&e), now);
    round(&mut cs, now, &[]);
    cs[0].follow(Change::Committed(&e), now + PERIOD);
    assert_eq!(held(&cs[0], id(1, 5)), Some(Held::InTime));
}

// The same store, entry 5 not yet committed. Until its commit is known
// it is awaited, past its deadline too, and degrades every tick; once
// this voter processed a tick that lacks it, its commit leaves it
// unresolved.
#[test]
fn a_restored_entry_committed_after_a_tick_was_processed_is_unresolved() {
    let mut c = Contact::new(1, Role::Engine, T);
    let now = 100 * MS;
    let e = stored_entry(id(1, 5), 0, 50 * MS);
    c.follow(Change::Restored(&e), now);
    c.period(now + 20 * MS, |_, _| {});
    assert_eq!(held(&c, id(1, 5)), Some(Held::Awaited));
    assert!(c.in_doubt(now, now + 20 * MS));
    c.set_processed(Some(now + 20 * MS), None);
    c.follow(Change::Committed(&e), now + 30 * MS);
    assert_eq!(held(&c, id(1, 5)), Some(Held::Unresolved));
}

// A restored entry a leader's snapshot covers never commits in this
// log: the snapshot replaces it. Without the install it stays awaited
// and degrades every later tick.
#[test]
fn an_installed_snapshot_settles_the_entries_it_covers() {
    let mut c = Contact::new(1, Role::Engine, T);
    let now = 100 * MS;
    let covered = stored_entry(id(1, 5), 0, 50 * MS);
    let above = stored_entry(id(1, 7), 0, 400 * MS);
    c.follow(Change::Restored(&covered), now);
    c.follow(Change::Stored(&above), now);
    assert!(c.in_doubt(now, now + 20 * MS));
    c.follow(Change::Installed(id(1, 6)), now + 10 * MS);
    assert_eq!(held(&c, id(1, 5)), None);
    assert!(!c.in_doubt(now, now + 20 * MS));
    assert_eq!(held(&c, id(1, 7)), Some(Held::Awaited));
    assert_eq!(c.last_committed(), Some(id(1, 6)));
}

// A joiner learns the rank order and the timing from the snapshot it
// installs; without them it ranks first under every order and keeps
// the timing it started with.
#[test]
fn a_restored_snapshot_gives_the_rank_order_and_the_timing() {
    let raised = Timing { w: 12 * MS, ..T };
    let observed = crate::observe::Observed {
        timing: vec![(50 * MS, raised)],
        baselines: vec![(40 * MS, named(&[3, 1, 2])), (90 * MS, named(&[2, 3, 1]))],
        ..Default::default()
    };
    let mut c = Contact::new(1, Role::Engine, T);
    assert_eq!(c.rank(60 * MS), 0);
    c.restore(&observed);
    assert_eq!(
        [c.rank(30 * MS), c.rank(60 * MS), c.rank(90 * MS)],
        [0, 1, 2]
    );
    assert_eq!([c.timing(40 * MS), c.timing(50 * MS)], [T, raised]);
}

// The verdicts below a snapshot are in its state alone: one judging 2
// out keeps 2 out of E and out of the naming, and one clearing it, which
// the snapshot also covers, counts 2 again.
#[test]
fn a_restored_snapshot_gives_the_clock_verdicts() {
    let mut cs = mesh(2);
    cs[1].set_processed(Some(104 * MS), None);
    skewed(&mut cs, &[0, 0], START, START + 5 * PERIOD, 100_000);
    let now = START + 5 * PERIOD;
    let excluded = |c: &Contact| {
        let all = c.candidates(now);
        all.iter().find(|c| c.id == 2).unwrap().excluded
    };
    assert!(cs[0].estimate(now).is_some());
    cs[0].restore(&crate::observe::Observed {
        clock_out: [2].into(),
        ..Default::default()
    });
    assert_eq!(cs[0].estimate(now), None);
    assert!(excluded(&cs[0]));
    cs[0].restore(&crate::observe::Observed::default());
    assert!(cs[0].estimate(now).is_some());
    assert!(!excluded(&cs[0]));
}

// A voter that joined by a snapshot cut after a `Restart` never
// decodes the entry: the restored state raises its stamping floor to
// the start, so as leader it stamps no command before the start tick.
#[test]
fn a_restored_restart_raises_the_stamping_floor_to_its_start() {
    let observed = crate::observe::Observed {
        restarted: Some((crate::restart::Cause::MajorityLost, 0, 500 * MS)),
        ..Default::default()
    };
    let mut c = Contact::new(1, Role::Engine, T);
    c.restore(&observed);
    assert_eq!(c.floor(), Some(500 * MS));
}

// A restored `Restart` holds the leader's commands, before its start
// and after it, until an engine peer it hears reports itself built.
#[test]
fn a_restored_restart_holds_until_an_engine_peer_reports_itself_built() {
    let observed = crate::observe::Observed {
        restarted: Some((crate::restart::Cause::MajorityLost, 0, 500 * MS)),
        ..Default::default()
    };
    let mut c = Contact::new(1, Role::Engine, T);
    c.set_config(config(&[&[1, 2, 3]]), &[]);
    c.restore(&observed);
    assert!(c.restart_unbuilt(400 * MS), "before its start");
    assert!(c.restart_unbuilt(600 * MS), "after it");
    let built = |seq| {
        let mut r = report(2, seq, &[], None);
        r.own.role = Role::Engine;
        r.own.built = true;
        r
    };
    // The old group's engine, built before the start.
    c.fold(&built(1), 400 * MS, 400 * MS);
    assert!(c.restart_unbuilt(400 * MS), "built before the start");
    c.set_built(true, false);
    assert!(c.restart_unbuilt(450 * MS), "this voter, before the start");
    c.set_built(false, false);
    c.fold(&built(2), 600 * MS, 600 * MS);
    assert!(!c.restart_unbuilt(600 * MS), "an engine peer built since");
}

// An order committed above the snapshot reaches the core before the
// caller may get to restore. Learned past its deadline, it ranks this
// voter last, and a restore that holds the same order keeps that.
#[test]
fn a_restore_after_a_late_commit_keeps_the_order_late() {
    use crate::entry::{Body, Entry};
    const AT: u64 = 90 * MS;
    let order = Entry {
        e_ns: 0,
        floor_ns: 0,
        body: Body::Baseline {
            order: vec![2, 1, 3],
            key: [0; 32],
            versions: Default::default(),
            apply_ns: AT,
        },
    };
    let raft = openraft::Entry::<crate::TypeConfig> {
        log_id: id(1, 7),
        payload: EntryPayload::Normal(order.encode().unwrap()),
    };
    let mut c = Contact::new(1, Role::Engine, T);
    c.follow(Change::Committed(&raft), AT);
    assert_eq!(c.rank(AT), 3, "learned late");
    c.restore(&crate::observe::Observed {
        baselines: vec![(40 * MS, named(&[1, 2, 3])), (AT, named(&[2, 1, 3]))],
        ..Default::default()
    });
    assert_eq!([c.rank(40 * MS), c.rank(AT)], [0, 3]);
}

// A snapshot replaces the function state: a diverged voter installing
// one is no longer diverged, and stays withdrawn until it resumes.
#[test]
fn installing_a_snapshot_ends_a_divergence() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.diverge();
    c.installed(id(1, 9), 0);
    assert!(!c.diverged());
    assert_eq!(c.withdrawn(), Some(0));
    c.resume();
    assert_eq!(c.withdrawn(), None);
}

// A joiner missing its signal state diverges on each tick it decides.
// Taking the set's state replayed ends that and withdraws the voter,
// whether or not it decided a tick before: it resumes on a matching
// unit as after an install.
#[test]
fn taking_a_replayed_state_ends_a_divergence() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.set_built(false, false);
    c.diverge();
    c.took_state(0);
    assert!(!c.diverged());
    assert!(c.built() && !c.own.diverged);
    assert_eq!(c.withdrawn(), Some(0));
    c.resume();
    assert_eq!(c.withdrawn(), None);
    let mut c = Contact::new(1, Role::Engine, T);
    c.set_built(false, false);
    c.took_state(0);
    assert_eq!(c.withdrawn(), Some(0));
}

// A divergence found after the hand-off is the voter's own and stays:
// taking the state ends only the one its missing state caused.
#[test]
fn a_divergence_after_taking_the_state_is_kept() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.set_built(false, false);
    c.took_state(0);
    c.diverge();
    c.resume();
    assert!(c.diverged());
    assert_eq!(c.withdrawn(), Some(0));
}

// Four orders more than there are slots, by a restore and by commits: the first
// naming of each key stays, since a tick is of the key at its outputs'
// last switch point, which can lie before them all; the newest orders
// stay too. The key a voter is of then never becomes unknown.
#[test]
fn a_full_list_of_orders_keeps_the_first_naming_of_each_key() {
    let key = |i: u64| if i < 3 { 1 } else { 2 };
    let last = ORDERS as u64 + 4;
    let entries: Vec<_> = (1..=last)
        .map(|i| naming(&[i, 1], key(i), i * 100 * MS, i))
        .collect();
    let mut committed = Contact::new(1, Role::Engine, T);
    for e in &entries {
        committed.follow(Change::Stored(e), 0);
        committed.follow(Change::Committed(e), 0);
    }
    let orders = (1..=last).map(|i| {
        let named = crate::baseline::Named {
            key: [key(i); 32],
            ..named(&[i, 1])
        };
        (i * 100 * MS, named)
    });
    let mut restored = Contact::new(1, Role::Engine, T);
    restored.restore(&crate::observe::Observed {
        baselines: orders.collect(),
        ..Default::default()
    });
    for mut c in [committed, restored] {
        let at: Vec<_> = c.baselines.iter().map(|o| o.at / (100 * MS)).collect();
        assert_eq!(at, [1, 3].into_iter().chain(7..=last).collect::<Vec<_>>());
        c.set_identity([2; 32], Default::default(), [0; 32]);
        assert!(c.version_mismatch(299 * MS) && !c.version_mismatch(300 * MS));
    }
}

// A snapshot can bring a naming older than all of a full list. It pushes
// none of them out: each names a key the ticks since are of.
#[test]
fn a_full_list_of_orders_takes_no_older_one() {
    let mut c = Contact::new(1, Role::Engine, T);
    for i in 2..=ORDERS as u64 + 1 {
        c.follow(
            Change::Committed(&naming(&[1], i as u8, i * 100 * MS, i)),
            0,
        );
    }
    let before = c.baselines.clone();
    c.restore(&crate::observe::Observed {
        baselines: vec![(100 * MS, named(&[1]))],
        ..Default::default()
    });
    assert_eq!(c.baselines, before);
}

// The key the log names last, and where the outputs switched to it: at the
// switch point from the first naming of that key on, whatever reorders it
// later. A naming counts from its storing, and no longer once a new leader
// truncates it.
#[test]
fn the_switch_to_the_key_named_last_follows_from_the_log() {
    let rate = mfdk_time::Rate::new(50, 1).unwrap();
    let audio = [crate::baseline::Splice::new(0, rate, 960, true)];
    let switched = |c: &Contact| c.switched(&mfdk_time::Harness, &audio);
    let mut c = Contact::new(1, Role::Engine, T);
    assert_eq!(switched(&c), None);
    let first = naming(&[2], 1, 40 * MS, 1);
    c.follow(Change::Stored(&first), 0);
    c.follow(Change::Committed(&first), 0);
    let other = naming(&[1], 2, 330 * MS, 2);
    c.follow(Change::Stored(&other), 0);
    assert_eq!(switched(&c), Some(([2; 32], 640 * MS)));
    c.follow(Change::Truncated(2), 0);
    assert_eq!(switched(&c), Some(([1; 32], 320 * MS)));
    c.follow(Change::Stored(&other), 0);
    c.follow(Change::Committed(&other), 0);
    c.follow(Change::Stored(&naming(&[3, 1], 2, 700 * MS, 3)), 0);
    assert_eq!(switched(&c), Some(([2; 32], 640 * MS)));
}

// Voter 1 computes under key 1 and hears from a peer that a naming of key 2
// committed, which its own log does not say. It cannot tell which key a
// tick from the apply point on is of, so from the naming's deadline on it
// holds each as degraded: whether it stores the naming, only hears of it,
// or restarted with it. Its own log's commit in time puts key 2 in force.
#[test]
fn a_naming_only_reports_call_committed_degrades_its_ticks() {
    let (entry, at) = (naming(&[2], 2, 40 * MS, 9), 40 * MS);
    let mut listing = report(2, 1, &[(id(1, 9), at)], Some(id(1, 9)));
    listing.own.role = Role::Engine;
    let deadline = at - T.guard();
    for stored in [false, true] {
        let mut c = Contact::new(1, Role::Engine, T);
        c.set_config(config(&[&[1, 2, 3]]), &[]);
        c.set_identity([1; 32], Default::default(), [0; 32]);
        c.follow(Change::Committed(&naming(&[1], 1, 30 * MS, 1)), 0);
        if stored {
            c.follow(Change::Stored(&entry), 0);
        }
        c.fold(&listing, MS, MS);
        assert!(!c.version_mismatch(at), "its log did not commit it");
        assert!(!c.in_doubt(at, deadline - 1));
        assert!(!c.in_doubt(at - 1, deadline));
        assert!(c.in_doubt(at, deadline));
        c.follow(Change::Committed(&entry), deadline - 1);
        assert!(!c.version_mismatch(at - 1) && c.version_mismatch(at));
        assert!(!c.in_doubt(at, deadline));
    }

    let mut c = Contact::new(1, Role::Engine, T);
    c.set_config(config(&[&[1, 2, 3]]), &[]);
    c.set_identity([1; 32], Default::default(), [0; 32]);
    c.follow(Change::Restored(&entry), 50 * MS);
    c.fold(&listing, 51 * MS, 51 * MS);
    assert!(c.in_doubt(52 * MS, 52 * MS), "restored");
}

// A voter that installs a snapshot past a naming its log only stored holds
// the snapshot's: that naming was overwritten, or is in it.
#[test]
fn an_installed_snapshot_settles_the_namings_below_it() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.follow(Change::Stored(&naming(&[2], 2, 40 * MS, 10)), 0);
    c.installed(id(2, 20), 0);
    let named = crate::baseline::Named {
        key: [1; 32],
        ..named(&[1])
    };
    c.restore(&crate::observe::Observed {
        baselines: vec![(60 * MS, named)],
        ..Default::default()
    });
    let switched = c.switched(&mfdk_time::Harness, &[]);
    assert_eq!(switched, Some(([1; 32], 60 * MS)));
}

// However many namings the log holds that never committed, the newest is
// the one it names last.
#[test]
fn a_full_list_of_stored_namings_drops_the_oldest() {
    let mut c = Contact::new(1, Role::Engine, T);
    let last = ORDERS as u64 + 1;
    for i in 1..=last {
        c.follow(Change::Stored(&naming(&[i], i as u8, i * 100 * MS, i)), 0);
    }
    let switched = c.switched(&mfdk_time::Harness, &[]);
    assert_eq!(switched, Some(([last as u8; 32], last * 100 * MS)));
}

pub(crate) fn naming(
    order: &[NodeId],
    key: u8,
    at: u64,
    index: u64,
) -> openraft::Entry<crate::TypeConfig> {
    use crate::entry::{Body, Entry};
    let e = Entry {
        e_ns: 0,
        floor_ns: 0,
        body: Body::Baseline {
            order: order.to_vec(),
            key: [key; 32],
            versions: Default::default(),
            apply_ns: at,
        },
    };
    openraft::Entry {
        log_id: id(1, index),
        payload: EntryPayload::Normal(e.encode().unwrap()),
    }
}

// Three leaders name one after another for the apply point of the first:
// engine 3, then 1, then 3 again. An engine that followed the log and one
// restored from a snapshot, pruned or not, both take the last.
#[test]
fn a_naming_logged_again_for_one_apply_point_counts_last() {
    let at = 40 * MS;
    let mut followed = Contact::new(1, Role::Engine, T);
    let mut state = crate::observe::Observed::default();
    for (index, order) in [[3, 1, 2], [1, 2, 3], [3, 1, 2]].iter().enumerate() {
        let entry = naming(order, 7, at, index as u64 + 1);
        followed.follow(Change::Committed(&entry), 0);
        let EntryPayload::Normal(body) = &entry.payload else {
            panic!("{entry:?}");
        };
        state.apply(&crate::entry::Entry::decode(body).unwrap().body);
    }
    for pruned in [false, true] {
        if pruned {
            state.prune(at);
        }
        let mut restored = Contact::new(2, Role::Engine, T);
        restored.restore(&state);
        assert_eq!(restored.baseline(at), Some(3), "pruned {pruned}");
    }
    assert_eq!(followed.baseline(at), Some(3));
    // One that followed the first two alone takes the last from a snapshot
    // that lost them.
    let mut behind = Contact::new(2, Role::Engine, T);
    for (index, order) in [[3, 1, 2], [1, 2, 3]].iter().enumerate() {
        let entry = naming(order, 7, at, index as u64 + 1);
        behind.follow(Change::Committed(&entry), 0);
    }
    assert_eq!(behind.baseline(at), Some(1));
    behind.restore(&state);
    assert_eq!(behind.baseline(at), Some(3));
}

fn keyed(order: &[NodeId], key: u8, at: u64) -> openraft::Entry<crate::TypeConfig> {
    naming(order, key, at, at / MS)
}
// A voter of another key than the baseline's is mismatched from the
// naming's apply point; a naming of its own key ends that.
#[test]
fn a_voter_is_mismatched_while_the_baseline_has_another_key() {
    let mut c = Contact::new(1, Role::Engine, T);
    assert!(!c.version_mismatch(0), "no key, no mismatch");
    c.set_identity([1; 32], Default::default(), [7; 32]);
    c.follow(Change::Committed(&keyed(&[2, 1], 2, 40 * MS)), 0);
    assert!(!c.version_mismatch(40 * MS - 1));
    assert!(c.version_mismatch(40 * MS));
    c.follow(Change::Committed(&keyed(&[1, 2], 1, 80 * MS)), 0);
    assert!(!c.version_mismatch(80 * MS));
}

// The leader orders no client command while a member reports another
// config hash; a silent one counts for nothing.
#[test]
fn a_member_reporting_another_config_hash_is_a_mismatch_while_heard() {
    let mut cs = mesh(3);
    for (i, c) in cs.iter_mut().enumerate() {
        let hash = if i == 2 { [9; 32] } else { [7; 32] };
        c.set_identity([1; 32], Default::default(), hash);
    }
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(cs[0].config_mismatch(20 * MS));
    assert!(!cs[0].config_mismatch(200 * MS), "silent");
    let mut same = mesh(3);
    for c in &mut same {
        c.set_identity([1; 32], Default::default(), [7; 32]);
    }
    rounds(&mut same, 0, 20 * MS, &[]);
    assert!(!same[0].config_mismatch(20 * MS));
}

// A learner is judged by its own report: one of another config hash,
// or one not heard, does not report the leader's; a witness reports
// none and is judged by its role.
#[test]
fn each_voter_is_judged_by_the_config_hash_it_reports() {
    let mut cs = mesh(3);
    cs[0].set_config_hash([7; 32]);
    cs[1].set_config_hash([7; 32]);
    cs[2].set_config_hash([9; 32]);
    assert!(!cs[0].same_config(3), "not heard");
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(cs[0].same_config(2));
    assert!(!cs[0].same_config(3));
    let mut witnessed = mesh(3);
    witnessed[0].set_config_hash([7; 32]);
    witnessed[2] = Contact::new(3, Role::Witness, T);
    witnessed[2].set_config(config(&[&[1, 2, 3]]), &[]);
    rounds(&mut witnessed, 0, 20 * MS, &[]);
    assert!(witnessed[0].same_config(3));
    assert!(!witnessed[0].same_config(2), "no config hash reported");
}

// Only a voter heard reporting a config hash, other than the one this
// voter has, is configured otherwise: one of the same hash, a witness,
// one not heard, and any while this voter has none, are not.
#[test]
fn only_a_heard_voter_of_another_config_hash_is_configured_otherwise() {
    let mut cs = mesh(3);
    cs[0].set_config_hash([7; 32]);
    cs[1].set_config_hash([7; 32]);
    cs[2].set_config_hash([9; 32]);
    assert!(!cs[0].other_config(3), "not heard");
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(!cs[0].other_config(2));
    assert!(cs[0].other_config(3));
    let mut unset = mesh(2);
    unset[1].set_config_hash([9; 32]);
    rounds(&mut unset, 0, 20 * MS, &[]);
    assert!(!unset[0].other_config(2), "no config hash of its own");
    let mut none = mesh(2);
    none[0].set_config_hash([7; 32]);
    rounds(&mut none, 0, 20 * MS, &[]);
    assert!(none[0].other_config(2), "an engine reporting none");
    let mut witnessed = mesh(3);
    witnessed[0].set_config_hash([7; 32]);
    witnessed[2] = Contact::new(3, Role::Witness, T);
    witnessed[2].set_config(config(&[&[1, 2, 3]]), &[]);
    rounds(&mut witnessed, 0, 20 * MS, &[]);
    assert!(!witnessed[0].other_config(3), "a witness reports none");
}

// A leader asked to swap a slot's later incarnation in before it heard
// that incarnation's report waits for it: only the report says whether
// the incarnation is configured as the leader is.
#[test]
fn a_later_incarnation_is_swappable_once_heard_with_the_leaders_hash() {
    let mut cs = mesh(3);
    cs[0].set_config_hash([7; 32]);
    cs[1].set_config_hash([7; 32]);
    cs[2].set_config_hash([9; 32]);
    assert!(!cs[0].swappable(2), "not heard yet");
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(cs[0].swappable(2));
    assert!(!cs[0].swappable(3), "another config hash");
    let mut witnessed = mesh(3);
    witnessed[0].set_config_hash([7; 32]);
    witnessed[2] = Contact::new(3, Role::Witness, T);
    witnessed[2].set_config(config(&[&[1, 2, 3]]), &[]);
    rounds(&mut witnessed, 0, 20 * MS, &[]);
    assert!(witnessed[0].swappable(3), "a witness");
}

const VIDEO: crate::baseline::Splice = crate::baseline::Splice {
    output: 0,
    rate: match mfdk_time::Rate::new(50, 1) {
        Some(r) => r,
        None => panic!(),
    },
    ticks: 1,
};

// A named baseline that withholds from the naming's apply point, or
// has not processed its first unit from P once a counted replica
// processed past its start bound, is stalled; one that commits is
// not. P is the first grain at or after the apply point, here 20 ms
// for a naming at 10 ms, so the bound is 40 + D + w + L = 98 ms.
#[test]
fn a_baseline_committing_nothing_past_its_start_bound_is_stalled() {
    const AT: u64 = 10 * MS;
    let math = mfdk_time::Harness;
    let lead = 40 * MS;
    let bound = 40 * MS + T.d + T.w + lead;
    let current = |c: &Contact, now| c.current(&math, &[VIDEO], lead, now).unwrap();
    let named_set = || {
        let mut cs = mesh(3);
        for c in &mut cs {
            c.set_built(true, false);
            c.follow(Change::Committed(&keyed(&[2, 1, 3], 1, AT)), 0);
        }
        cs
    };
    let mut cs = named_set();
    cs[1].set_processed(Some(bound - 1), None);
    rounds(&mut cs, 0, 20 * MS, &[]);
    let (named, silent, stalled) = current(&cs[0], 20 * MS);
    assert_eq!(
        (named.order, silent, stalled),
        (vec![2, 1, 3], false, false)
    );
    // The baseline withdrew at the apply point: withheld for a cause.
    cs[1].withdraw(AT);
    rounds(&mut cs, 22 * MS, 40 * MS, &[]);
    assert!(current(&cs[0], 40 * MS).2);
    // The leader processed past the start bound while the baseline
    // processed nothing; the apply point plus one unit, D, w and L
    // is not the bound.
    let mut cs = named_set();
    cs[0].set_processed(Some(AT + 20 * MS + T.d + T.w + lead), None);
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(!current(&cs[0], 20 * MS).2);
    cs[0].set_processed(Some(bound), None);
    assert!(current(&cs[0], 20 * MS).2);
    // A baseline whose ticks stopped before P while it still reports
    // does not count as committing.
    cs[1].set_processed(Some(AT), None);
    rounds(&mut cs, 22 * MS, 40 * MS, &[]);
    assert!(current(&cs[0], 40 * MS).2, "stuck");
    cs[1].set_processed(Some(bound), None);
    rounds(&mut cs, 42 * MS, 60 * MS, &[]);
    assert!(!current(&cs[0], 60 * MS).2, "it commits");
    let candidates = cs[0].candidates(60 * MS);
    assert_eq!(
        candidates.iter().map(|c| c.id).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert!(candidates[1].committing && !candidates[2].committing);
}

// An engine hangs once what it processed lies further behind the newest end
// processed than a whole tick, a hold and the age of a report take, on
// clocks 2g apart, at every tick length. It is judged alike where it is
// heard, relayed, or this voter itself. An engine that replays its log, or
// whose clock is unverified or judged out, sets no newest end, nor does this
// voter while its own clock is unverified: a leader whose clock ran ahead
// would take every engine at work for one that hangs.
#[test]
fn an_engine_hangs_once_it_trails_by_more_than_one_at_work_can() {
    const NOW: u64 = 100 * MS;
    for tick in [MS, 5 * MS, 20 * MS, 41_708_333] {
        let most = tick + 2 * (T.w + T.d + T.g);
        for cut in [&[][..], &[(1, 2)]] {
            for (hung, newest) in [(1, 0), (0, 1)] {
                for (behind, hangs) in [(0, false), (most, false), (most + 1, true)] {
                    let mut cs = mesh(3);
                    cs[newest].set_processed(Some(NOW), None);
                    cs[hung].set_processed(Some(NOW - behind), None);
                    rounds(&mut cs, 0, NOW, cut);
                    // A peer that is silent sets no newest end either.
                    let hangs = hangs && (cut.is_empty() || newest == 0);
                    let voter = hung as NodeId + 1;
                    let what = format!("{tick} {cut:?} {voter} {behind}");
                    assert_eq!(cs[0].hangs(voter, tick, NOW), hangs, "{what}");
                }
            }
        }
    }
    let ahead = |edit: &dyn Fn(&mut [Contact])| {
        let mut cs = mesh(3);
        for c in &mut cs[..2] {
            c.set_processed(Some(NOW), None);
        }
        cs[2].set_processed(Some(NOW + 1_000 * MS), None);
        rounds(&mut cs, 0, NOW, &[]);
        edit(&mut cs);
        cs[0].hangs(2, MS, NOW)
    };
    assert!(ahead(&|_| ()));
    assert!(!ahead(&|cs| {
        cs[2].replaying(NOW + 1_000 * MS);
        round(cs, NOW, &[]);
    }));
    assert!(!ahead(&|cs| {
        cs[2].clock_step(NOW);
        round(cs, NOW, &[]);
    }));
    assert!(!ahead(&|cs| cs[0].clock_out.push(3).unwrap()));

    for steps in [false, true] {
        let mut cs = mesh(3);
        cs[0].set_processed(Some(NOW + 1_000 * MS), None);
        cs[1].set_processed(Some(NOW), None);
        rounds(&mut cs, 0, NOW, &[]);
        if steps {
            cs[0].clock_step(NOW);
        }
        assert_eq!(cs[0].hangs(2, MS, NOW), !steps);
    }
}

// The leader heeds that another voter relays an engine on air only where the
// function keeps state: without, two engines commit one content.
#[test]
fn a_relayed_commit_counts_for_a_function_with_state_alone() {
    for stateless in [false, true] {
        let mut cs = mesh(3);
        for c in &mut cs {
            c.set_stateless(stateless);
            c.set_built(true, false);
            c.set_processed(Some(60 * MS), None);
        }
        round(&mut cs, 0, &[]);
        rounds(&mut cs, PERIOD, 60 * MS, &[(1, 2)]);
        let all = cs[0].candidates(60 * MS);
        let unheard = all.iter().map(|c| c.unheard).collect::<std::vec::Vec<_>>();
        assert_eq!(unheard, [false, !stateless, false]);
    }
}

// The start bound lapses on any counted replica's processed end,
// whatever its clock: with every clock unverified, so that nobody
// commits, the baseline still stalls.
#[test]
fn a_start_bound_lapses_with_every_clock_unverified() {
    const AT: u64 = 10 * MS;
    let math = mfdk_time::Harness;
    let lead = 40 * MS;
    let bound = 40 * MS + T.d + T.w + lead;
    let mut cs = mesh(3);
    for c in &mut cs {
        c.set_built(true, false);
        c.follow(Change::Committed(&keyed(&[2, 1, 3], 1, AT)), 0);
    }
    rounds(&mut cs, 0, 20 * MS, &[]);
    let unverified = |cs: &mut [Contact], now| {
        for c in cs.iter_mut() {
            c.clock_step(now);
        }
        round(cs, now + PERIOD, &[]);
        assert!(cs.iter().all(|c| !c.clock_verified(now + PERIOD)));
    };
    let stalled = |c: &Contact, now| c.current(&math, &[VIDEO], lead, now).unwrap().2;
    cs[2].set_processed(Some(bound - 1), None);
    unverified(&mut cs, 20 * MS);
    assert!(!stalled(&cs[0], 20 * MS + PERIOD), "not past the bound");
    cs[2].set_processed(Some(bound), None);
    unverified(&mut cs, 30 * MS);
    assert!(stalled(&cs[0], 30 * MS + PERIOD));
}

// A committed run naming the baseline's silence counts while its
// sender is heard and the run reaches P; a run from before P, or the
// last report of a voter now held silent, renames nothing.
#[test]
fn only_a_heard_peers_run_from_p_names_the_baseline_silent() {
    let math = mfdk_time::Harness;
    let mut cs = mesh(3);
    for c in &mut cs {
        c.follow(Change::Committed(&keyed(&[1, 2, 3], 1, 40 * MS)), 0);
    }
    let tick = |index: u64| Tick {
        output: 0,
        index,
        start: index * 20 * MS,
        end: (index + 1) * 20 * MS,
        due: (index + 1) * 20 * MS + 10 * MS,
    };
    let on_silence_of_1 = || Ids::from_slice(&[1]).unwrap();
    let silent = |c: &Contact, now| c.current(&math, &[VIDEO], 0, now).unwrap().1;
    cs[1].set_status(&tick(1), Kind::Committed, 0, 1, on_silence_of_1(), u64::MAX);
    rounds(&mut cs, 0, 40 * MS, &[]);
    assert!(!silent(&cs[2], 40 * MS), "tick 1 starts before P");
    cs[1].set_status(&tick(2), Kind::Committed, 0, 1, on_silence_of_1(), u64::MAX);
    rounds(&mut cs, 42 * MS, 60 * MS, &[]);
    assert!(silent(&cs[2], 60 * MS));
    let gone = [(2, 1), (2, 3), (1, 2), (3, 2)];
    rounds(&mut cs, 62 * MS, 300 * MS, &gone);
    assert!(!silent(&cs[2], 300 * MS), "2 departed");
}

// An engine that processed no tick yet can still apply an entry at any
// point, and a witness fixes none.
#[test]
fn an_engine_that_processed_no_tick_is_past_no_point() {
    let mut cs = mesh(2);
    cs[0].set_processed(Some(A), None);
    round(&mut cs, 0, &[]);
    assert!(!cs[0].processed_past(1, A, 0), "2 processed nothing");
    cs[1].set_processed(Some(A), None);
    round(&mut cs, PERIOD, &[]);
    assert!(cs[0].processed_past(1, A, PERIOD));
    let witness = Contact::new(3, Role::Witness, T);
    assert!(!witness.processed_past(1, 0, 0));
}

/// 1 and 2 of three voters, 3 never heard, having committed, applied and
/// decided `n` entries, one per ms, reporting to each other as they go.
fn without_the_third(n: u64) -> Vec<Contact> {
    let mut cs = mesh(3);
    cs.pop();
    for i in 1..=n {
        let (at, now) = (i * MS, i * MS);
        for c in &mut cs {
            c.stored(id(1, i), at + 40 * MS, None, now);
            c.committed(id(1, i), at + 40 * MS, None, now);
        }
        if i % 2 == 0 {
            round(&mut cs, now, &[(1, 3), (2, 3)]);
        }
        for c in &mut cs {
            c.forget_through(at);
        }
    }
    cs
}

// The newest entries stay kept for a voter that is gone, and it is told
// that some are left out. The entries every other voter is done with are
// not among those each period walks.
#[test]
fn entries_kept_for_a_voter_that_is_gone_leave_the_walked_ones() {
    let n = 2_000;
    let mut cs = without_the_third(n);
    let walked = cs[0].known().len();
    assert!(walked < 50, "{walked}");
    let mut to = std::collections::BTreeMap::new();
    cs[0].period((n + 2) * MS, |v, r| {
        let listed: std::vec::Vec<_> = r.listed.iter().map(|l| l.log_id.index).collect();
        to.insert(v, (listed, r.unlisted_through));
    });
    assert!(to[&2].0.is_empty(), "2 reported each committed");
    assert_eq!(cs[0].settled.len(), SETTLED);
    let first = cs[0].settled[0].log_id.index;
    let listed: std::vec::Vec<u64> = (first..first + 64).collect();
    assert_eq!(to[&3], (listed, Some(id(1, first - 1))));
    // 3 returns with all but the last ten committed: those alone are
    // listed, and once it has those too none is kept.
    for (seq, commit, left) in [(1, n - 10, 10), (2, n, 0)] {
        let now = (n + 100) * MS;
        cs[0].fold(&report(3, seq, &[], Some(id(1, commit))), now, now);
        cs[0].forget_through(now);
        let mut listed = 0;
        cs[0].period(now, |v, r| {
            if v == 3 {
                listed = r.listed.len();
            }
        });
        assert_eq!((listed, cs[0].settled.len()), (left, left));
    }
}

// An entry unresolved here applies before the ones kept for 3: it is
// listed first, and left out it is the lowest apply point left out.
#[test]
fn entries_kept_and_walked_are_listed_together_in_apply_order() {
    let mut cs = without_the_third(200);
    cs[0].stored(id(1, 201), 10 * MS, None, 300 * MS);
    let mut listed = std::vec::Vec::new();
    cs[0].period(300 * MS, |v, r| {
        if v == 3 {
            listed = r.listed.iter().map(|l| l.apply_ns).collect();
        }
    });
    assert_eq!(listed[0], 10 * MS);
    assert!(listed.is_sorted());
}

// A witness decides no tick, so its wake forgets what every voter
// committed; else it would keep each entry of its uptime.
#[test]
fn a_witness_forgets_what_every_voter_committed() {
    let mut cs = mesh(2);
    cs[0] = Contact::new(1, Role::Witness, T);
    cs[0].set_config(config(&[&[1, 2]]), &[]);
    let wake = |c: &mut Contact, at: u64| {
        c.wake(reading(at, at, 0));
    };
    cs[0].committed(id(1, 5), A, None, 10 * MS);
    wake(&mut cs[0], A);
    let listed = |c: &mut Contact, at| {
        let mut n = 0;
        c.period(at, |_, r| n = r.listed.len());
        n
    };
    assert_eq!(listed(&mut cs[0], A), 1, "2 has not reported it");
    cs[1].note_commit(id(1, 5));
    round(&mut cs, A + MS, &[]);
    wake(&mut cs[0], A + 2 * MS);
    assert_eq!((cs[0].known().len(), cs[0].settled.len()), (0, 0));
}

// An engine that replays its log at a start is past the commands it
// holds, so the leader can decide them. It writes nothing yet: it takes
// over from no engine that leaves, and it can still fault on a command
// another engine faulted on, so no verdict takes it as applied.
#[test]
fn a_replaying_engine_neither_commits_nor_applied_a_command() {
    let mut cs = mesh(2);
    for c in &mut cs {
        c.set_built(true, false);
        c.committed(id(1, 5), A, None, 0);
        c.replaying(A);
    }
    let slot = (A, 5, 0);
    let read = |c: &Contact, now| {
        assert!(c.processed_past(1, A, now));
        let (all, seen) = (c.candidates(now), c.seen(&slot, now));
        (
            c.peer_produces(now),
            [all[0].committing, all[1].committing],
            [seen[0].1, seen[1].1],
        )
    };
    use crate::decide::Seen::{Applied, Pending};
    round(&mut cs, A, &[]);
    assert_eq!(read(&cs[0], A), (false, [false; 2], [Pending; 2]));
    for c in &mut cs {
        c.set_processed(Some(A), None);
    }
    let now = A + PERIOD;
    round(&mut cs, now, &[]);
    assert_eq!(read(&cs[0], now), (true, [true; 2], [Applied; 2]));
}

// A failed start check holds an engine beside one that commits and reports
// no failure of its own.
#[test]
fn a_start_check_holds_beside_what_the_other_engine_reports_of_itself() {
    for (peer, held) in [(Some(true), true), (None, true), (Some(false), false)] {
        let mut cs = mesh(2);
        super::departures::built(&mut cs);
        cs[0].set_start_check(false);
        if let Some(passes) = peer {
            cs[1].set_start_check(passes);
        }
        let end = START + 10 * PERIOD;
        skewed(&mut cs, &[0, 0], START, end, 100_000);
        assert_eq!(cs[0].start_held_beside(end), held, "{peer:?}");
    }
}

// An engine that fails its start check stays held through its own replay
// of the log, and the replay hides its failure from no peer. A peer that
// replays commits nothing, so it holds no other, and is not taken for one
// that failed: it holds again once it processed a tick.
#[test]
fn a_replay_at_the_start_and_a_failed_start_check_stay_apart() {
    let mut cs = mesh(2);
    super::departures::built(&mut cs);
    cs[0].set_start_check(false);
    let mut from = START;
    let mut run = |cs: &mut Vec<Contact>| {
        let end = from + 10 * PERIOD;
        skewed(cs, &[0, 0], from, end, 100_000);
        from = end + PERIOD;
        let failed = |c: &Contact| c.peers[0].last.as_ref().unwrap().own.start_check;
        assert_eq!((failed(&cs[1]), failed(&cs[0])), (Some(false), None));
        (cs[0].start_held_beside(end), cs[1].peer_produces(end))
    };
    cs[0].replaying(START);
    assert_eq!(run(&mut cs), (true, false));
    cs[1].replaying(START);
    assert_eq!(run(&mut cs), (false, false));
    cs[1].set_processed(Some(START), None);
    assert_eq!(run(&mut cs), (true, false));
    cs[0].set_processed(Some(START), None);
    assert_eq!(run(&mut cs), (true, true));
}

// An engine whose clock lies outside g withholds every tick: it holds no
// other engine unready.
#[test]
fn an_unverified_clock_holds_no_start_check() {
    let mut cs = mesh(3);
    super::departures::built(&mut cs);
    let off = (T.g + MS) as i64;
    let end = START + 10 * PERIOD;
    skewed(&mut cs, &[0, 0, 0], START, end, 100_000);
    cs[0].set_start_check(false);
    assert!(cs[0].start_held_beside(end));
    let local = |t: u64| t.checked_add_signed(off).unwrap();
    cs[1].clock_step(local(end));
    cs[2].depart(Some(crate::depart::Class::Eviction), false);
    let to = end + 200 * PERIOD;
    skewed(&mut cs, &[0, off, 0], end, to, 100_000);
    assert!(!cs[1].clock_verified(local(to)));
    assert!(cs[0].peer_produces(to) && !cs[0].start_held_beside(to));
}

mod evidence;
mod far;
mod late_change;
mod listed;
mod log_order;
mod net;
mod returns;
mod silence;

// Every tick of a stand is compared with every status held, so a stand of
// 10 s at ticks of 1 ms keeps only those a report can tell of.
#[test]
fn a_long_stand_keeps_few_statuses() {
    let tick = Tick {
        output: 0,
        index: 10_001,
        start: 10_001 * MS,
        end: 10_002 * MS,
        due: 10_012 * MS,
    };
    let c = crate::withhold::Computed {
        tick,
        k: 0,
        digest: 0,
        read: 0,
        may_commit_through: true,
        rank: 0,
        halted: false,
        diverged: false,
        clock_verified: true,
        unit: None,
        boundary: tick.start,
    };
    let mut e = Contact::alone(1, T);
    e.set_stateless(false);
    crate::withhold::passed_over(&mut e, &c, 10_000, MS, tick.due, |_| false);
    assert_eq!(e.withdrawn(), Some(MS));
    // Three holds of 30 ms; the doubt is of the newest tick left out, and
    // tells of no bad read.
    assert_eq!(e.ticks.len(), 90);
    assert_eq!((e.missed_end, e.misread_end), (9_911 * MS, 0));
    // So late that no status is kept.
    let mut e = Contact::alone(1, T);
    e.set_stateless(false);
    crate::withhold::passed_over(&mut e, &c, 1, 10_000 * MS, tick.due + 1_000 * MS, |_| false);
    assert_eq!(e.ticks.len(), 0);
    assert_eq!(e.missed_end, tick.start);
}

// Engines fault on one tick, on no command, and reach it up to 60 ms
// apart. One takes the fault for its own only once every other engine is
// past the tick or faulted too, at most half of them halted and another
// commits: never while one still has the tick before it.
#[test]
fn a_shared_fault_is_no_engines_own_however_far_apart_they_reach_it() {
    let tick = |k: u64| k * 20 * MS;
    let at = tick(10);
    let sets = (2..=5).flat_map(|n| (1..=n).map(move |halts| (n, halts)));
    for (n, halts) in sets {
        for ahead in 0..n {
            let mut cs = mesh(n);
            super::departures::built(&mut cs);
            for k in 1..20 {
                for (v, c) in (0..n).zip(&mut cs) {
                    // The engine `ahead` runs 60 ms before the others.
                    let start = tick(if v == ahead { k + 3 } else { k });
                    if v < halts && start >= at {
                        c.set_fault(Some(crate::report::Fault {
                            stage: crate::decide::Stage::Process,
                            at,
                            commands: None,
                        }));
                        c.withdraw(at);
                    } else {
                        c.set_processed(Some(start + 20 * MS), None);
                    }
                }
                rounds(&mut cs, tick(k), tick(k) + 18 * MS, &[]);
                let alone = |v: u64| cs[v as usize].faulted_alone(tick(k) + 18 * MS);
                let own = 2 * halts <= n && tick(k) >= at;
                for v in 0..n {
                    let what = format!("{v} of {halts} of {n}, {ahead} ahead, tick {k}");
                    assert_eq!(alone(v), own && v < halts, "{what}");
                }
            }
        }
    }
}
