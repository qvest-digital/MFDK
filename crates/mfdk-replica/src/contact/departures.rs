use super::*;
use crate::depart::{Class, Departure};

const MS: u64 = 1_000_000;
const T: Timing = Timing {
    w: 8 * MS,
    g: 6 * MS,
    d: 10 * MS,
    m: 0,
    cap: 80 * MS,
};

/// Voters 1 to 3, `witness` the witness if any, in contact up to
/// `until`, each report from a voter of `cut` lost.
fn mesh(witness: Option<NodeId>) -> std::vec::Vec<Contact> {
    let mut config = Config::default();
    config
        .sets
        .push(Fixed::from_slice(&[1, 2, 3]).unwrap())
        .unwrap();
    (1..=3)
        .map(|me| {
            let role = if Some(me) == witness {
                Role::Witness
            } else {
                Role::Engine
            };
            let mut c = Contact::new(me, role, T);
            c.set_config(config.clone(), &[]);
            c
        })
        .collect()
}

pub(crate) fn exchange(cs: &mut [Contact], now: u64, cut: &[NodeId]) {
    deliver(cs, now, |from, _| !cut.contains(&from));
}

fn deliver(cs: &mut [Contact], now: u64, connected: impl Fn(NodeId, NodeId) -> bool) {
    let mut sent = std::vec::Vec::new();
    for c in cs.iter_mut() {
        c.period(now, |to, r| sent.push((to, r.clone())));
    }
    for (to, r) in sent {
        if connected(r.from, to) {
            cs[to as usize - 1].fold(&r, now, now);
        }
    }
}
fn rounds(cs: &mut [Contact], from: u64, until: u64, cut: &[NodeId]) {
    for now in (from..=until).step_by(PERIOD as usize) {
        exchange(cs, now, cut);
    }
}

fn id(index: u64) -> LogId<NodeId> {
    LogId::new(openraft::CommittedLeaderId::new(1, 1), index)
}

fn departure(voter: NodeId, class: Class) -> Departure {
    Departure {
        voter,
        class,
        apply_ns: 0,
    }
}

pub(super) fn built(cs: &mut [Contact]) {
    let versions = crate::report::Versions::default();
    for c in cs.iter_mut() {
        c.set_identity([0; 32], versions, [0; 32]);
        c.set_built(true, false);
        c.set_processed(Some(MS), None);
    }
}

fn awaiting_resync() -> std::vec::Vec<Contact> {
    let mut cs = mesh(Some(3));
    built(&mut cs);
    rounds(&mut cs, 0, 20 * MS, &[]);
    cs[1].diverge();
    rounds(&mut cs, 22 * MS, 40 * MS, &[]);
    assert!(cs[1].ask_resync(40 * MS));
    rounds(&mut cs, 42 * MS, 60 * MS, &[]);
    cs
}

#[test]
fn resync_waits_for_a_restarted_witness_to_echo_again() {
    let mut cs = awaiting_resync();
    cs[0].hear_restart(
        &Report {
            from: 3,
            ..Report::default()
        },
        61 * MS,
    );
    assert!(cs[0].majority_contact(61 * MS));
    assert!(cs[0].grant(61 * MS, &[]).is_empty());
    rounds(&mut cs, 62 * MS, 66 * MS, &[]);
    assert_eq!(cs[0].grant(66 * MS, &[]), [(2, Class::Resync)]);
}

#[test]
fn resync_waits_for_a_round_trip_to_the_witness() {
    let mut cs = awaiting_resync();
    for now in (62 * MS..=80 * MS).step_by(PERIOD as usize) {
        deliver(&mut cs, now, |from, to| (from, to) != (1, 3));
    }
    assert!(cs[0].majority_contact(80 * MS));
    assert!(cs[0].grant(80 * MS, &[]).is_empty());
    rounds(&mut cs, 82 * MS, 86 * MS, &[]);
    assert_eq!(cs[0].grant(86 * MS, &[]), [(2, Class::Resync)]);
}

#[test]
fn a_roll_waits_for_the_witness_to_echo_again() {
    let mut cs = mesh(Some(3));
    built(&mut cs);
    cs[1].depart(Some(Class::Roll), true);
    rounds(&mut cs, 0, 60 * MS, &[]);
    cs[0].hear_restart(
        &Report {
            from: 3,
            ..Report::default()
        },
        61 * MS,
    );
    assert!(cs[0].grant(61 * MS, &[]).is_empty());
    rounds(&mut cs, 62 * MS, 66 * MS, &[]);
    assert_eq!(cs[0].grant(66 * MS, &[]), [(2, Class::Roll)]);
}

#[test]
fn readiness_waits_for_a_fresh_witness_echo() {
    let mut cs = mesh(Some(3));
    cs[0].set_booked(3);
    cs[0].name(3, "2");
    rounds(&mut cs, 0, 60 * MS, &[2]);
    assert!(cs[0].booked_majority(60 * MS));
    cs[0].hear_restart(
        &Report {
            from: 3,
            ..Report::default()
        },
        61 * MS,
    );
    assert!(!cs[0].booked_majority(61 * MS));
    let now = 62 * MS;
    let (a, others) = cs.split_at_mut(1);
    others[1].period(now, |to, r| {
        if to == 1 {
            let mut r = r.clone();
            r.echo = None;
            a[0].fold(&r, now, now);
        }
    });
    assert!(!cs[0].booked_majority(now));
    rounds(&mut cs, 64 * MS, 68 * MS, &[2]);
    assert!(cs[0].booked_majority(68 * MS));
}

// At 2 + W a diverged engine beside an engine that commits resyncs: the
// witness commits nothing but votes, so with it the set keeps its
// quorum while the engine is gone.
#[test]
fn a_diverged_engine_resyncs_at_2_plus_w() {
    let cs = awaiting_resync();
    assert_eq!(cs[0].grant(60 * MS, &[]), [(2, Class::Resync)]);
}

// An engine with a state it has yet to take from a donor diverges on the
// ticks it processes until it did, and joins without leaving. Halted it
// processes none to take that state at, so it leaves.
#[test]
fn a_diverged_engine_that_is_not_built_resyncs_only_halted_alone() {
    for (halted, alone) in [(false, false), (true, false), (true, true)] {
        let mut cs = mesh(None);
        built(&mut cs);
        cs[1].set_built(false, true);
        cs[1].diverge();
        if halted {
            cs[1].set_halted();
        }
        if alone {
            cs[1].set_halted_alone();
        }
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert_eq!(cs[1].ask_resync(20 * MS), alone);
        rounds(&mut cs, 22 * MS, 40 * MS, &[]);
        let grants = alone.then_some((2, Class::Resync));
        assert_eq!(cs[0].grant(40 * MS, &[]), Vec::from_iter(grants));
    }
}

// An engine not built asked to leave for the fault it halted on. A later
// command ends the halt and it takes a donor's state after all: it has nothing
// to leave for, and the leader grants it nothing.
#[test]
fn an_engine_that_took_a_state_after_all_no_longer_asks_to_leave() {
    for takes in [false, true] {
        let mut cs = mesh(None);
        built(&mut cs);
        cs[1].set_built(false, true);
        cs[1].diverge();
        cs[1].set_halted_alone();
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert!(cs[1].ask_resync(20 * MS));
        if takes {
            cs[1].set_processed(Some(20 * MS), None);
            cs[1].took_state(0);
        }
        rounds(&mut cs, 22 * MS, 40 * MS, &[]);
        let grants = (!takes).then_some((2, Class::Resync));
        assert_eq!(cs[0].grant(40 * MS, &[]), Vec::from_iter(grants));
    }
}

// At N = 3 with engine 2 diverged and engine 1 departing for a roll, the
// roll's Departure commits first, on every voter's view alike, since engine
// 3 keeps a sound state. The resync waits until that slot's new incarnation
// is swapped in: past the gate's bound the roll would leave ungated while
// the resyncing slot was out.
#[test]
fn a_roll_goes_before_a_resync() {
    let mut cs = mesh(None);
    built(&mut cs);
    rounds(&mut cs, 0, 20 * MS, &[]);
    cs[1].diverge();
    rounds(&mut cs, 22 * MS, 40 * MS, &[]);
    assert!(cs[1].ask_resync(40 * MS));
    cs[0].depart(Some(Class::Roll), true);
    rounds(&mut cs, 42 * MS, 60 * MS, &[]);
    assert_eq!(cs[0].grant(60 * MS, &[]), [(1, Class::Roll)]);
    assert_eq!(cs[2].grant(60 * MS, &[]), [(1, Class::Roll)]);
    for c in cs.iter_mut() {
        c.note_departure(id(4), departure(1, Class::Roll), true);
    }
    rounds(&mut cs, 62 * MS, 80 * MS, &[1]);
    assert_eq!(cs[2].grant(80 * MS, &[]), [], "1 is out, not swapped");
    let mut swapped = Config::default();
    swapped
        .sets
        .push(Fixed::from_slice(&[2, 3, 4]).unwrap())
        .unwrap();
    cs.push(Contact::new(4, Role::Engine, T));
    for c in cs.iter_mut() {
        c.set_config(swapped.clone(), &[]);
    }
    built(&mut cs);
    rounds(&mut cs, 82 * MS, 100 * MS, &[1]);
    assert_eq!(cs[2].grant(100 * MS, &[]), [(2, Class::Resync)]);
}

// At N = 3 with two engines diverged, both ask to resync and the gate
// passes one: only that one leaves, at its Departure's apply. The
// other's waits until the first slot's new incarnation is swapped in
// for the old one.
#[test]
fn two_diverged_engines_resync_one_at_a_time() {
    let mut cs = mesh(None);
    built(&mut cs);
    rounds(&mut cs, 0, 20 * MS, &[]);
    cs[1].diverge();
    cs[2].diverge();
    rounds(&mut cs, 22 * MS, 40 * MS, &[]);
    assert!(cs[1].ask_resync(40 * MS) && cs[2].ask_resync(40 * MS));
    assert!(!cs[1].ask_resync(40 * MS), "once");
    rounds(&mut cs, 42 * MS, 60 * MS, &[]);
    assert_eq!(cs[0].grant(60 * MS, &[]), [(2, Class::Resync)]);
    assert_eq!(cs[0].grant(60 * MS, &[(2, Class::Resync)]), []);
    let resync = Departure {
        voter: 2,
        class: Class::Resync,
        apply_ns: 70 * MS,
    };
    for c in cs.iter_mut() {
        c.note_departure(id(4), resync, false);
    }
    assert_eq!(cs[0].grant(60 * MS, &[]), [], "2's is outstanding");
    assert!(!cs[1].resynced(70 * MS), "not committed");
    for c in cs.iter_mut() {
        c.note_departure(id(4), resync, true);
    }
    assert!(!cs[1].resynced(70 * MS - 1), "before its apply");
    assert!(cs[1].resynced(70 * MS) && !cs[2].resynced(70 * MS));
    rounds(&mut cs, 62 * MS, 80 * MS, &[2]);
    assert_eq!(cs[0].grant(80 * MS, &[]), [], "2 is gone, not swapped");
    let mut swapped = Config::default();
    swapped
        .sets
        .push(Fixed::from_slice(&[1, 3, 4]).unwrap())
        .unwrap();
    cs.push(Contact::new(4, Role::Engine, T));
    for c in cs.iter_mut() {
        c.set_config(swapped.clone(), &[]);
    }
    built(&mut cs);
    rounds(&mut cs, 82 * MS, 100 * MS, &[2]);
    assert_eq!(cs[0].grant(100 * MS, &[]), [(3, Class::Resync)]);
}

// A voter starts again on the store it departed with, as a container
// restarted in place does: its log commits the Departure its former
// process asked for. It is back at once and withholds nothing for it. Each
// peer takes it as back from its first report that knows the entry
// committed and names no departure, not from one sent before it departed:
// the next roll passes, and so does its own next departure. A diverged one
// that asks for a resync first is back as well.
#[test]
fn a_departed_voter_is_back_once_it_starts_again_on_its_store() {
    for resyncs in [false, true] {
        let mut cs = mesh(None);
        built(&mut cs);
        rounds(&mut cs, 0, 20 * MS, &[]);
        cs[1].depart(Some(Class::Roll), true);
        let config = cs[1].config.clone();
        let commit = |c: &mut Contact| {
            c.note_departure(id(4), departure(2, Class::Roll), true);
            c.note_commit(id(4));
        };
        commit(&mut cs[0]);
        rounds(&mut cs, 22 * MS, 40 * MS, &[2]);
        assert_eq!(
            cs[0].departures.len(),
            1,
            "a report from before it departed"
        );
        commit(&mut cs[1]);
        commit(&mut cs[2]);
        rounds(&mut cs, 42 * MS, 60 * MS, &[]);
        cs[2].depart(Some(Class::Roll), true);
        rounds(&mut cs, 62 * MS, 80 * MS, &[]);
        assert_eq!(cs[1].departure(), Some((0, true)), "it leaves");
        assert_eq!(cs[0].grant(80 * MS, &[]), [], "2 is out");

        cs[1] = Contact::new(2, Role::Engine, T);
        cs[1].set_process(1);
        cs[1].set_config(config, &[]);
        built(&mut cs);
        rounds(&mut cs, 82 * MS, 100 * MS, &[]);
        assert_eq!(cs[0].grant(100 * MS, &[]), [], "2 lacks the entry");
        if resyncs {
            cs[1].depart(Some(Class::Resync), true);
        }
        commit(&mut cs[1]);
        assert_eq!(cs[1].departure(), None);
        rounds(&mut cs, 102 * MS, 120 * MS, &[]);
        assert!(cs.iter().all(|c| c.departures.is_empty()));
        assert_eq!(cs[0].grant(120 * MS, &[]), [(3, Class::Roll)]);
        cs[1].depart(Some(Class::Eviction), false);
        rounds(&mut cs, 122 * MS, 140 * MS, &[]);
        assert!(cs[0].grant(140 * MS, &[]).contains(&(2, Class::Eviction)));
    }
}

// A voter back on the store it departed with departs again before a peer
// heard it back: its reports know the old entry committed and their own
// departure not, so the old entry is over and the new request is stamped,
// at the gate and past its bound.
#[test]
fn a_second_departure_passes_where_the_return_was_not_heard() {
    let mut cs = mesh(None);
    built(&mut cs);
    rounds(&mut cs, 0, 20 * MS, &[]);
    cs[1].depart(Some(Class::Roll), true);
    let commit = |c: &mut Contact| {
        c.note_departure(id(4), departure(2, Class::Roll), true);
        c.note_commit(id(4));
    };
    cs.iter_mut().for_each(commit);
    rounds(&mut cs, 22 * MS, 40 * MS, &[]);
    assert_eq!(cs[0].departures.len(), 1, "it leaves by the entry");

    let config = cs[1].config.clone();
    cs[1] = Contact::new(2, Role::Engine, T);
    cs[1].set_process(1);
    cs[1].set_config(config, &[]);
    commit(&mut cs[1]);
    cs[1].depart(Some(Class::Roll), true);
    rounds(&mut cs, 42 * MS, 60 * MS, &[]);
    assert_eq!(cs[0].grant(60 * MS, &[]), [(2, Class::Roll)]);
    cs[1].depart(Some(Class::Roll), false);
    rounds(&mut cs, 62 * MS, 80 * MS, &[]);
    assert_eq!(cs[0].grant(80 * MS, &[]), [(2, Class::Roll)]);
}

// A leader whose log holds its own former process's Departure, not known
// committed yet, stamps itself no second one: it leaves by that entry.
#[test]
fn a_leader_back_before_its_departure_committed_is_stamped_no_second_one() {
    let mut cs = mesh(None);
    cs[0].note_departure(id(4), departure(1, Class::Roll), false);
    cs[0].depart(Some(Class::Roll), true);
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert_eq!(cs[0].grant(20 * MS, &[]), []);
    cs[0].note_departure(id(4), departure(1, Class::Roll), true);
    assert_eq!(cs[0].departure(), Some((0, true)));
}

// Two roll departures at once: the lower id passes, the other waits
// behind it while the leader's grant, its log or the departing voter's
// report holds it outstanding. An eviction takes no gate.
#[test]
fn the_gate_passes_one_roll_at_a_time_and_an_eviction_at_once() {
    let mut cs = mesh(None);
    cs[1].depart(Some(Class::Roll), true);
    cs[2].depart(Some(Class::Roll), true);
    rounds(&mut cs, 0, 20 * MS, &[]);
    let now = 20 * MS;
    assert_eq!(cs[0].grant(now, &[]), [(2, Class::Roll)]);
    assert_eq!(cs[0].grant(now, &[(2, Class::Roll)]), []);
    cs[0].note_departure(id(4), departure(2, Class::Roll), false);
    assert_eq!(cs[0].grant(now, &[]), []);

    let mut cs = mesh(None);
    cs[1].depart(Some(Class::Roll), true);
    cs[1].note_departure(id(4), departure(2, Class::Roll), true);
    cs[2].depart(Some(Class::Roll), true);
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert_eq!(cs[0].grant(now, &[]), [], "2 reports its own committed");

    cs[2].depart(Some(Class::Eviction), false);
    rounds(&mut cs, 22 * MS, 30 * MS, &[]);
    assert_eq!(cs[0].grant(30 * MS, &[]), [(3, Class::Eviction)]);
}

// An evicted voter is in contact until it left: a roll waits from its
// request on, as it would take the majority with it.
#[test]
fn the_gate_holds_a_roll_while_an_evicted_voter_leaves() {
    let mut cs = mesh(Some(3));
    cs[1].depart(Some(Class::Eviction), false);
    cs[2].depart(Some(Class::Roll), true);
    rounds(&mut cs, 0, 20 * MS, &[]);
    let now = 20 * MS;
    let evicted = (2, Class::Eviction);
    assert_eq!(cs[0].grant(now, &[]), [evicted]);
    assert_eq!(cs[0].grant(now, &[evicted]), []);
    for c in cs.iter_mut() {
        c.note_departure(id(4), departure(2, Class::Eviction), true);
    }
    assert_eq!(cs[0].grant(now, &[]), []);
    let mut swapped = Config::default();
    swapped
        .sets
        .push(Fixed::from_slice(&[1, 3, 4]).unwrap())
        .unwrap();
    cs.push(Contact::new(4, Role::Engine, T));
    for c in cs.iter_mut() {
        c.set_config(swapped.clone(), &[]);
    }
    rounds(&mut cs, 22 * MS, 40 * MS, &[2]);
    assert_eq!(cs[0].grant(40 * MS, &[]), [(3, Class::Roll)], "replaced");
}

// A voter out of contact closes the gate to a roll, which would leave
// the set without a majority; once it is heard again the roll passes.
#[test]
fn the_gate_holds_a_roll_while_a_voter_is_out_of_contact() {
    let mut cs = mesh(None);
    cs[1].depart(Some(Class::Roll), true);
    rounds(&mut cs, 0, 20 * MS, &[]);
    rounds(&mut cs, 22 * MS, 40 * MS, &[3]);
    assert_eq!(cs[0].grant(40 * MS, &[]), []);
    rounds(&mut cs, 42 * MS, 50 * MS, &[]);
    assert_eq!(cs[0].grant(50 * MS, &[]), [(2, Class::Roll)]);
}

// The leader's own roll waits while another voter's is pending, though
// its id is lower, and passes once it is the only one. Its own eviction,
// which takes no gate, waits for the other's replacement as well.
#[test]
fn the_leaders_own_departure_passes_last() {
    let mut cs = mesh(None);
    cs[0].depart(Some(Class::Roll), true);
    cs[1].depart(Some(Class::Roll), true);
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert_eq!(cs[0].grant(20 * MS, &[]), [(2, Class::Roll)]);
    let mut cs = mesh(None);
    cs[0].depart(Some(Class::Eviction), false);
    cs[1].depart(Some(Class::Roll), true);
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert_eq!(cs[0].grant(20 * MS, &[]), [(2, Class::Roll)]);
    assert_eq!(cs[0].grant(20 * MS, &[(2, Class::Roll)]), []);
    let mut cs = mesh(None);
    cs[0].depart(Some(Class::Roll), true);
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert_eq!(cs[0].grant(20 * MS, &[]), [(1, Class::Roll)]);
}

// At 2 + W a witness's roll passes before an engine's pending with it.
#[test]
fn the_witness_passes_the_gate_first() {
    let mut cs = mesh(Some(3));
    cs[1].depart(Some(Class::Roll), true);
    cs[2].depart(Some(Class::Roll), true);
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert_eq!(cs[0].grant(20 * MS, &[]), [(3, Class::Roll)]);
}

// A stop, all departing and a voter still classifying ask for nothing.
#[test]
fn only_a_classified_departure_that_requests_one_is_granted() {
    for class in [None, Some(Class::Stop), Some(Class::AllDeparting)] {
        let mut cs = mesh(None);
        cs[1].depart(class, false);
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert_eq!(cs[0].grant(20 * MS, &[]), [], "{class:?}");
    }
}

#[test]
fn departures_follow_the_log_and_the_configuration() {
    let mut c = mesh(None).remove(0);
    c.depart(Some(Class::ScaleIn), false);
    c.note_departure(id(4), departure(1, Class::ScaleIn), false);
    c.note_departure(id(5), departure(3, Class::ScaleIn), false);
    assert_eq!(c.departure(), Some((0, false)));
    assert!(c.leaving().is_empty());
    c.note_departure(id(4), departure(1, Class::ScaleIn), true);
    assert_eq!(c.departure(), Some((0, true)));
    assert!(c.departing.unwrap().committed);
    assert_eq!(c.leaving(), [1]);
    c.truncated(5);
    c.note_departure(id(6), departure(2, Class::Roll), false);
    c.installed(id(6), 0);
    assert!(c.departures.iter().all(|(_, d, _)| d.voter == 1));
    // Removed from the configuration, it keeps its own Departure, so it
    // withholds from A and leaves once it committed; another voter's
    // goes. A voter scaled in stays leaving, so no leader adds it back.
    c.note_departure(id(7), departure(3, Class::Roll), true);
    c.note_departure(id(8), departure(6, Class::ScaleIn), true);
    let mut config = Config::default();
    config
        .sets
        .push(Fixed::from_slice(&[2, 4, 5]).unwrap())
        .unwrap();
    c.set_config(config, &[]);
    assert_eq!(c.departure(), Some((0, true)));
    assert!(c.departures.iter().all(|(_, d, _)| d.voter == 1));
    assert_eq!(c.leaving(), [1, 6]);
}

// An unknown departure, its API unread at SIGTERM, that committed is
// the leader's to classify: once it scales the voter in, the voter is
// leaving and no longer unclassified. An uncommitted one is not yet.
#[test]
fn a_committed_unknown_departure_is_classified_by_the_leader() {
    let mut c = mesh(None).remove(0);
    c.note_departure(id(4), departure(2, Class::Unknown), false);
    c.note_departure(id(5), departure(3, Class::Unknown), true);
    assert_eq!(c.unclassified(), [3]);
    c.note_departure(id(4), departure(2, Class::Unknown), true);
    assert_eq!(c.unclassified(), [2, 3]);
    c.scale_in(3);
    assert_eq!(c.unclassified(), [2]);
    assert_eq!(c.leaving(), [3]);
}

// A diverged engine takes the leadership over from nobody: it commits
// nothing, so a set it led would stall.
#[test]
fn a_diverged_engine_is_no_successor() {
    let mut cs = mesh(None);
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(cs[0].successor(2, 20 * MS));
    cs[1].diverge();
    rounds(&mut cs, 22 * MS, 30 * MS, &[]);
    assert!(!cs[0].successor(2, 30 * MS));
    assert!(cs[0].successor(3, 30 * MS));
    // At 2 + W the one test serves a departing engine's hand-over and
    // the witness's alike: neither hands over to a diverged engine.
    let mut cs = mesh(Some(3));
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(cs[0].has_successor(20 * MS) && cs[2].has_successor(20 * MS));
    cs[1].diverge();
    rounds(&mut cs, 22 * MS, 30 * MS, &[]);
    assert!(!cs[0].has_successor(30 * MS), "a departing engine leads on");
    assert!(cs[2].has_successor(30 * MS), "the witness has engine 1");
    cs[0].diverge();
    rounds(&mut cs, 32 * MS, 40 * MS, &[]);
    assert!(!cs[2].has_successor(40 * MS), "the witness leads on");
}

// The witness stamps no `Departure`, so it hands over to a departing engine
// where none stays, until the log holds that engine's own.
#[test]
fn a_witness_hands_over_to_a_departing_engine_where_none_stays() {
    let mut cs = mesh(Some(3));
    built(&mut cs);
    rounds(&mut cs, 0, 20 * MS, &[]);
    cs[0].depart(Some(Class::Roll), true);
    rounds(&mut cs, 22 * MS, 30 * MS, &[]);
    assert!(!cs[2].successor(1, 30 * MS) && cs[2].successor(2, 30 * MS));
    assert!(!cs[0].departs_last_sound(30 * MS));
    cs[1].diverge();
    rounds(&mut cs, 32 * MS, 40 * MS, &[]);
    assert!(cs[2].successor(1, 40 * MS) && !cs[2].successor(2, 40 * MS));
    assert!(cs[0].departs_last_sound(40 * MS) && !cs[1].departs_last_sound(40 * MS));
    cs[2].note_departure(id(4), departure(1, Class::Roll), false);
    assert!(!cs[2].has_successor(40 * MS));
}

// A sound engine that stays and is one commit ahead of the departing one
// still takes the lead, so the departing one is not to campaign. It is once
// that engine is gone, and no longer once it is back, nor while the departing
// one hears nobody itself: it cannot win, but its campaign would depose the
// leader once it is back in contact.
#[test]
fn a_departing_engine_is_the_last_sound_one_only_while_none_stays() {
    let mut cs = mesh(Some(3));
    built(&mut cs);
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(!cs[0].departs_last_sound(20 * MS), "it stays itself");
    cs[0].depart(Some(Class::Roll), true);
    cs[1].note_commit(id(9));
    rounds(&mut cs, 22 * MS, 30 * MS, &[]);
    assert!(!cs[0].departs_last_sound(30 * MS));
    rounds(&mut cs, 32 * MS, 200 * MS, &[2]);
    assert!(cs[0].departs_last_sound(200 * MS) && cs[2].successor(1, 200 * MS));
    rounds(&mut cs, 202 * MS, 220 * MS, &[]);
    assert!(!cs[0].departs_last_sound(220 * MS));
    rounds(&mut cs, 222 * MS, 400 * MS, &[1, 2, 3]);
    assert!(!cs[0].takes_over(2, false, 400 * MS), "2 is not heard");
    assert!(!cs[0].departs_last_sound(400 * MS), "out of contact itself");
}

#[test]
fn all_departing_successor_and_a_producing_peer_read_the_reports() {
    let mut cs = mesh(None);
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(!cs[0].all_departing(false));
    assert!(cs[0].successor(2, 20 * MS) && !cs[0].successor(1, 20 * MS));
    // Its last echo older than the silence, but its last report not yet, 2
    // stays a successor; held silent, it is none.
    let gap = 20 * MS + T.silence() - PERIOD;
    assert!(!cs[0].in_contact(2, gap) && cs[0].successor(2, gap));
    assert!(!cs[0].successor(2, 20 * MS + T.silence()));
    assert!(cs[0].has_successor(20 * MS));
    cs[1].depart(None, false);
    rounds(&mut cs, 22 * MS, 30 * MS, &[]);
    assert!(
        !cs[0].successor(2, 30 * MS),
        "a departing engine takes nothing over"
    );
    assert!(!cs[0].all_departing(false));
    cs[2].depart(None, false);
    rounds(&mut cs, 32 * MS, 40 * MS, &[]);
    assert!(cs[0].all_departing(false));
    // Not classed yet, either may be a roll.
    assert!(!cs[0].all_departing(true));
    assert!(!cs[0].has_successor(40 * MS));
    assert!(!cs[0].peer_produces(40 * MS));
    // One of them rolls or resyncs: it comes back.
    cs[2].depart(Some(Class::Unknown), true);
    for (at, class, all) in [
        (42 * MS, Class::Unknown, true),
        (52 * MS, Class::Roll, false),
        (62 * MS, Class::Resync, false),
    ] {
        cs[1].depart(Some(class), true);
        rounds(&mut cs, at, at + 8 * MS, &[]);
        assert_eq!(cs[0].all_departing(true), all, "{class:?}");
        assert_eq!(cs[0].all_departing(false), all, "{class:?}");
    }
    // Nor does it count once it is held silent.
    rounds(&mut cs, 72 * MS, 112 * MS, &[2]);
    assert!(cs[0].silent(2, 112 * MS) && !cs[0].all_departing(false));
    // A single voter has nobody departing beside it.
    let mut one = Contact::new(1, Role::Engine, T);
    let mut config = Config::default();
    config.sets.push(Fixed::from_slice(&[1]).unwrap()).unwrap();
    one.set_config(config, &[]);
    assert!(!one.all_departing(false));
}

// At 2 + W an engine's other set is the witness and the witness's an
// engine; one in contact counts. At N no voter has another role.
#[test]
fn the_other_set_is_a_voter_of_the_other_role_in_contact() {
    let mut cs = mesh(Some(3));
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(cs[0].other_set(20 * MS) && cs[2].other_set(20 * MS));
    rounds(&mut cs, 22 * MS, 40 * MS, &[3]);
    assert!(!cs[0].other_set(40 * MS), "the witness out of contact");
    assert!(!cs[2].other_set(40 * MS), "one-way reports from engines");
    let mut n = mesh(None);
    rounds(&mut n, 0, 20 * MS, &[]);
    assert!(!n[0].other_set(20 * MS));
}

#[test]
fn a_producing_peer_commits_and_does_not_depart() {
    let mut cs = mesh(None);
    for c in &mut cs {
        c.set_built(true, false);
        c.set_processed(Some(MS), None);
    }
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(cs[0].peer_produces(20 * MS));
    assert!(!cs[0].peer_produces(20 * MS + T.silence()), "held silent");
    cs[1].withdraw(0);
    cs[2].withdraw(0);
    rounds(&mut cs, 22 * MS, 24 * MS, &[]);
    assert!(!cs[0].peer_produces(24 * MS), "both withhold");
    cs[1].resume();
    cs[2].resume();
    rounds(&mut cs, 26 * MS, 28 * MS, &[]);
    assert!(cs[0].peer_produces(28 * MS));
    cs[1].depart(Some(Class::Unknown), true);
    cs[2].depart(Some(Class::Unknown), true);
    rounds(&mut cs, 30 * MS, 38 * MS, &[]);
    assert!(!cs[0].peer_produces(38 * MS));
}

// A diverged voter resyncs beside any committing peer of its config hash,
// whatever its key, until the peer's `Departure` is in the log.
#[test]
fn a_committing_donor_commits_on_any_key_and_stays() {
    let mut cs = mesh(None);
    let versions = crate::report::Versions::default();
    built(&mut cs);
    cs[2].withdraw(0);
    cs[0].set_identity([1; 32], versions, [0; 32]);
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(cs[0].committing_donor(20 * MS), "another key");
    cs[1].depart(Some(Class::Roll), true);
    rounds(&mut cs, 22 * MS, 30 * MS, &[]);
    assert!(cs[0].committing_donor(30 * MS), "commits until it leaves");
    cs[0].note_departure(id(4), departure(2, Class::Roll), true);
    assert!(!cs[0].committing_donor(30 * MS), "leaves");
    let mut cs = mesh(None);
    built(&mut cs);
    cs[2].withdraw(0);
    cs[0].set_identity([0; 32], versions, [1; 32]);
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(!cs[0].committing_donor(20 * MS), "another config hash");
    cs[0].set_identity([0; 32], versions, [0; 32]);
    assert!(cs[0].committing_donor(20 * MS));
    cs[1].withdraw(0);
    rounds(&mut cs, 22 * MS, 30 * MS, &[]);
    assert!(!cs[0].committing_donor(30 * MS), "built, not committing");
    cs[1].resume();
    rounds(&mut cs, 32 * MS, 40 * MS, &[]);
    assert!(cs[0].committing_donor(40 * MS));
    let silent = 40 * MS + T.silence();
    assert!(!cs[0].committing_donor(silent), "silent");
}

// 1 leads and diverged, and 2, whose state is sound, departs: 1 hands the
// lead to it, or every engine that resyncs would take 1's state. Once the
// log holds its `Departure`, 2 is no successor, and it is none of a leader
// that is sound itself.
#[test]
fn a_diverged_leader_hands_over_to_a_sound_engine_that_departs() {
    let mut cs = mesh(None);
    built(&mut cs);
    cs[1].depart(Some(Class::Roll), true);
    cs[2].diverge();
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(!cs[0].has_successor(20 * MS), "sound itself");
    cs[0].diverge();
    assert!(cs[0].successor(2, 20 * MS) && !cs[0].successor(3, 20 * MS));
    cs[0].note_departure(id(4), departure(2, Class::Roll), false);
    assert!(!cs[0].has_successor(20 * MS), "leaves");
}

// 1 departs in a roll, and 2 and 3 are diverged: with 1 the last sound
// state would leave, so a resync takes it first. Once 4, in 2's place, is sound,
// or once the wait at 1's gate ran out, 1 goes.
#[test]
fn the_last_sound_engine_departs_after_a_resync_took_its_state() {
    let mut cs = mesh(None);
    built(&mut cs);
    rounds(&mut cs, 0, 20 * MS, &[]);
    cs[1].diverge();
    cs[2].diverge();
    rounds(&mut cs, 22 * MS, 40 * MS, &[]);
    assert!(cs[1].ask_resync(40 * MS));
    cs[0].depart(Some(Class::Roll), true);
    rounds(&mut cs, 42 * MS, 60 * MS, &[]);
    assert_eq!(cs[2].grant(60 * MS, &[]), [(2, Class::Resync)]);
    cs[0].depart(Some(Class::Roll), false);
    rounds(&mut cs, 62 * MS, 70 * MS, &[]);
    assert_eq!(cs[2].grant(70 * MS, &[]), [(1, Class::Roll)], "its bound");
    cs[0].depart(Some(Class::Roll), true);
    let mut config = Config::default();
    let ids = Fixed::from_slice(&[1, 3, 4]).unwrap();
    config.sets.push(ids).unwrap();
    cs.push(Contact::new(4, Role::Engine, T));
    for c in cs.iter_mut() {
        c.set_config(config.clone(), &[]);
    }
    built(&mut cs[3..]);
    rounds(&mut cs, 72 * MS, 90 * MS, &[2]);
    assert_eq!(cs[2].grant(90 * MS, &[]), [(1, Class::Roll)], "4 is sound");
}

// 1 is evicted and 3 is diverged. 2 is sound, but silent it counts for
// nothing: it may be gone, and 1 keeps the last sound state 3 can take.
#[test]
fn a_silent_engine_does_not_keep_the_sound_state() {
    let mut cs = mesh(None);
    built(&mut cs);
    cs[0].depart(Some(Class::Eviction), false);
    cs[2].diverge();
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert_eq!(cs[2].grant(20 * MS, &[]), [(1, Class::Eviction)]);
    let silent = 20 * MS + T.silence();
    rounds(&mut cs, 22 * MS, silent, &[2]);
    assert_eq!(cs[2].grant(silent, &[]), []);
}

// The log holds the eviction of 1, the last sound engine: its departure no
// longer waits for a resync, so 2's resync waits for it as for any other,
// or both engines would leave.
#[test]
fn a_resync_waits_for_the_last_sound_engines_logged_departure() {
    let mut cs = mesh(Some(3));
    built(&mut cs[..2]);
    cs[1].diverge();
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(cs[1].ask_resync(20 * MS));
    cs[0].depart(Some(Class::Eviction), false);
    rounds(&mut cs, 22 * MS, 40 * MS, &[]);
    assert_eq!(cs[2].grant(40 * MS, &[]), [(2, Class::Resync)]);
    cs[2].note_departure(id(4), departure(1, Class::Eviction), false);
    assert_eq!(cs[2].grant(40 * MS, &[]), []);
}

// Entry 9 reaches 2 too late, and 1, which departs, held it in time. The
// decision on it may diverge 2, which shows on the next tick 2 processes:
// until then 1 may be the last engine of sound state. 2's log commits the
// decision as the leader's does, or 50 ms later and ticks further on.
#[test]
fn an_engine_departs_once_the_other_processed_a_tick_with_a_decision() {
    for late in [0, 50 * MS] {
        let mut cs = mesh(Some(3));
        built(&mut cs[..2]);
        cs[0].depart(Some(Class::Roll), true);
        let mut asked = |at: u64, processed: u64, what: &str, grants: &[(NodeId, Class)]| {
            for (k, c) in cs.iter_mut().enumerate() {
                let behind = if k == 1 { late } else { 0 };
                if at == 20 * MS {
                    c.committed(id(9), 50 * MS, None, at + k as u64 % 2 * 40 * MS);
                }
                if at == 80 * MS + behind {
                    c.follow(Change::Committed(&super::tests::decided(10, 9)), at);
                }
            }
            cs[1].set_processed(Some(processed), None);
            rounds(&mut cs, at, at + 10 * MS, &[]);
            assert_eq!(cs[2].grant(at + 10 * MS, &[]), grants, "{late}, {what}");
        };
        let roll = [(1, Class::Roll)];
        asked(0, MS, "in step", &roll);
        asked(20 * MS, 20 * MS, "undecided", &[]);
        asked(80 * MS, 79 * MS, "decided at the leader", &[]);
        if late > 0 {
            asked(100 * MS, 110 * MS, "2 processed on without it", &[]);
            asked(130 * MS, 128 * MS, "decided at 2", &[]);
        }
        asked(150 * MS, 148 * MS, "2 processed a tick with it", &roll);
    }
}

// 2 loses its log and its contact while entry 9 is decided, and processes
// on. Its log brings 9 and the decision at once, so no report of 2 shows 9
// unresolved: 1 still waits for 2's next tick. The leader, 3, has the
// decision from its log, in a snapshot it installs or restarts on, before
// it knows its peers or after, or commits it only after 2. The leader hears
// 2 again as its log returns, or before. 2 processes a tick 3 ms after its
// start: the report it sends then lets 1 go.
#[test]
fn an_engine_departs_once_the_other_caught_up_and_processed_a_tick() {
    for (how, heard, learns, granted) in [
        ("log", 120 * MS, 90 * MS, (123 * MS, Some(121 * MS))),
        ("heard", 90 * MS, 90 * MS, (123 * MS, Some(121 * MS))),
        ("snapshot", 120 * MS, 90 * MS, (123 * MS, Some(121 * MS))),
        ("restart", 120 * MS, 90 * MS, (123 * MS, Some(121 * MS))),
        ("no peers", 120 * MS, 90 * MS, (123 * MS, Some(121 * MS))),
        ("late", 120 * MS, 140 * MS, (143 * MS, Some(141 * MS))),
    ] {
        let mut cs = mesh(Some(3));
        built(&mut cs[..2]);
        let mut first = None;
        for now in (0..=200 * MS).step_by(PERIOD as usize) {
            for (k, c) in cs.iter_mut().enumerate() {
                if k == 2 && ["snapshot", "heard", "restart", "no peers"].contains(&how) {
                    if now == learns && how == "no peers" {
                        let config = c.config.clone();
                        *c = Contact::new(3, Role::Witness, T);
                        c.set_process(1);
                        c.follow(Change::Saved(id(10)), now);
                        c.set_config(config, &[]);
                    } else if now == learns && how == "restart" {
                        c.follow(Change::Saved(id(10)), now);
                    } else if now == learns {
                        c.installed(id(10), now);
                    }
                    continue;
                }
                let (stored, decided) =
                    [(20 * MS, 90 * MS), (120 * MS, 120 * MS), (20 * MS, learns)][k];
                if now == stored {
                    c.committed(id(9), 60 * MS, None, now);
                }
                if now == decided {
                    c.follow(Change::Committed(&super::tests::decided(10, 9)), now);
                }
                if k < 2 {
                    let end = now.saturating_sub(3 * MS) / (20 * MS) * 20 * MS + MS;
                    c.set_processed(Some(end), None);
                }
            }
            if now == 100 * MS {
                cs[0].depart(Some(Class::Roll), true);
            }
            // 1 tells 2 of entry 9, so 2 hears 1 no sooner than its log.
            deliver(&mut cs, now, |from, to| {
                let until = if from.min(to) == 1 { 120 * MS } else { heard };
                (from != 2 && to != 2) || !(20 * MS..until).contains(&now)
            });
            if first.is_none() && cs[2].grant(now, &[]) == [(1, Class::Roll)] {
                first = Some((now, cs[1].own.processed));
            }
        }
        assert_eq!(first, Some(granted), "{how}");
    }
}

// 2 reported entry 9 committed and held it in time, so a decision on it
// that 2's log lacks still cannot diverge 2: under steady decisions one is
// always under way, and 1 does not wait for it.
#[test]
fn a_decision_on_a_command_held_in_time_holds_no_departure() {
    let mut cs = mesh(Some(3));
    built(&mut cs[..2]);
    cs[0].depart(Some(Class::Roll), true);
    for c in &mut cs {
        c.committed(id(9), 100 * MS, None, 0);
    }
    rounds(&mut cs, 0, 20 * MS, &[]);
    cs[2].follow(Change::Committed(&super::tests::decided(10, 9)), 22 * MS);
    rounds(&mut cs, 22 * MS, 30 * MS, &[]);
    assert_eq!(cs[2].grant(30 * MS, &[]), [(1, Class::Roll)]);
}

// A roll's committed departure explains the missing engine until its slot's
// next incarnation is swapped in, and SPARED at most; no other departure
// does, nor that of the witness.
#[test]
fn a_departed_slot_is_spared_until_its_swap() {
    let engine = |v| v != 3;
    let spared = |voter, class, committed| {
        let mut c = mesh(Some(3)).remove(0);
        let d = Departure {
            apply_ns: 100 * MS,
            ..departure(voter, class)
        };
        c.note_departure(id(4), d, committed);
        c
    };
    for (class, one) in [
        (Class::Roll, true),
        (Class::Unknown, true),
        (Class::Resync, false),
        (Class::Eviction, false),
    ] {
        let c = spared(2, class, true);
        assert_eq!(c.roll_departed(engine, 0), one, "{class:?}");
        assert_eq!(c.roll_departed(engine, 100 * MS + SPARED - 1), one);
        assert!(!c.roll_departed(engine, 100 * MS + SPARED), "{class:?}");
        assert!(!spared(2, class, false).roll_departed(engine, 0));
        assert!(!spared(3, class, true).roll_departed(engine, 0), "witness");
    }
    let mut c = spared(2, Class::Roll, true);
    let mut swapped = Config::default();
    let set = Fixed::from_slice(&[1, 4, 3]).unwrap();
    swapped.sets.push(set).unwrap();
    c.set_config(swapped, &[]);
    assert!(!c.roll_departed(engine, 0), "swapped in");
}

// The fence covers what a majority echoed: with every report heard it
// trails by a period, with one of two peers gone it goes on, and with both
// gone it stays where it was.
#[test]
fn the_fence_covers_what_a_majority_echoed() {
    let mut cs = mesh(None);
    assert_eq!(cs[0].covered(0), None, "no echo yet");
    rounds(&mut cs, 0, 20 * MS, &[]);
    let through = cs[0].covered(20 * MS).unwrap();
    assert!(
        (20 * MS - 2 * PERIOD..20 * MS).contains(&through),
        "{through}"
    );
    rounds(&mut cs, 20 * MS + PERIOD, 40 * MS, &[3]);
    assert!(cs[0].covered(40 * MS).unwrap() >= 40 * MS - 2 * PERIOD);
    let before = cs[0].covered(40 * MS);
    rounds(&mut cs, 40 * MS + PERIOD, 44 * MS, &[2, 3]);
    assert_eq!(cs[0].covered(44 * MS), before);
}

// Each set of a joint configuration needs its own majority, and a voter
// that reports a configuration this one does not hold yet counts in none.
#[test]
fn the_fence_covers_what_every_set_in_force_echoed() {
    let heard = || {
        let mut cs = mesh(None);
        rounds(&mut cs, 0, 20 * MS, &[]);
        cs
    };
    let later = |second: [NodeId; 3]| {
        let mut c = Config {
            id: Some(id(9)),
            ..Config::default()
        };
        for set in [[1, 2, 3], second] {
            c.sets.push(Fixed::from_slice(&set).unwrap()).unwrap();
        }
        c
    };
    let mut cs = heard();
    assert!(cs[0].covered(20 * MS).is_some());
    cs[0].set_config(later([1, 4, 5]), &[]);
    assert_eq!(cs[0].covered(20 * MS), None, "4 and 5 echoed nothing");

    let mut cs = heard();
    for c in &mut cs[1..] {
        c.set_config(later([1, 2, 3]), &[]);
    }
    rounds(&mut cs, 20 * MS + PERIOD, 30 * MS, &[]);
    assert_eq!(cs[0].covered(30 * MS), None, "both name a later one");
}

// An engine's series read its place in the set: the lag goes on growing
// once the evidence is gone, and each mismatch has its reason.
#[test]
fn an_engines_series_follow_its_contact() {
    let registry = mfdk_obs::metrics::Registry::new();
    let mut series = crate::series::Voter::register(&registry, &["0".into(), "1".into()], 50 * MS);
    let mut read = |c: &Contact, now| {
        series.sample(c, Some(3), now);
        let page = registry.render();
        move |name: &str| -> f64 {
            let line = page.lines().find_map(|l| l.strip_prefix(name));
            line.unwrap_or_else(|| panic!("no {name}"))
                .trim()
                .parse()
                .unwrap()
        }
    };
    const LAG: &str = "mfdk_replica_fence_lag_seconds ";
    let mismatch = |of: &dyn Fn(&str) -> f64| {
        ["key", "version", "config"]
            .map(|r| of(&format!("mfdk_replica_compat_mismatch{{reason=\"{r}\"}} ")))
    };
    let mut cs = mesh(Some(3));
    assert!(read(&cs[0], 0)(LAG).is_nan());
    built(&mut cs);
    cs[1].set_processed(Some(MS), Some(7 * MS));
    rounds(&mut cs, 0, 20 * MS, &[]);
    let at = read(&cs[0], 20 * MS);
    let lag = at(LAG);
    assert!((0.0..=0.004).contains(&lag), "{lag}");
    assert_eq!(at("mfdk_command_build_lead_seconds "), 0.007);
    // The least lead of T is above 50 ms less a tick.
    let cap = (T.lead_min() + 50 * MS) as f64 / 1e9;
    assert_eq!(at("mfdk_replica_apply_lead_cap_seconds "), cap);
    assert!(at("mfdk_replica_apply_lead_seconds ").is_nan(), "no leader");
    assert_eq!(at("mfdk_replica_roll_departed "), 0.0);
    assert_eq!(mismatch(&at), [0.0; 3]);
    // Nothing echoes from here on.
    let later = read(&mesh(Some(3))[0], 1020 * MS)(LAG);
    assert!((later - lag - 1.0).abs() < 1e-9, "{later}");

    cs[1].set_config_hash([9; 32]);
    let roll = departure(2, Class::Roll);
    cs[0].note_departure(id(4), roll, true);
    rounds(&mut cs, 20 * MS + PERIOD, 30 * MS, &[]);
    let at = read(&cs[0], 30 * MS);
    assert_eq!(at("mfdk_replica_roll_departed "), 1.0);
    assert_eq!(mismatch(&at), [0.0, 0.0, 1.0]);

    // Named under another key; then under this engine's, of other versions.
    let mut named = |at, key, content| {
        let versions = crate::report::Versions {
            content,
            ..Default::default()
        };
        let order = vec![1, 2];
        let named = crate::baseline::Named {
            order,
            key,
            versions,
        };
        let _ = cs[0].baselines.push(Order::new(at, &named, false));
        mismatch(&read(&cs[0], 30 * MS))
    };
    assert_eq!(named(1, [5; 32], 0), [1.0, 0.0, 1.0]);
    assert_eq!(named(2, [0; 32], 7), [0.0, 1.0, 1.0]);
}

// A voter that starts on its log is behind from the first report that
// names a newer commit, its own log's included, until it applied that one.
#[test]
fn a_log_is_behind_the_newest_commit_a_peer_reports() {
    let mut cs = mesh(None);
    assert!(!cs[0].behind(None), "no commit known");
    let blank = openraft::Entry::<crate::TypeConfig> {
        log_id: id(6),
        payload: openraft::EntryPayload::Blank,
    };
    cs[1].follow(Change::Committed(&blank), 0);
    assert!(!cs[0].behind(None), "not reported yet");
    rounds(&mut cs, 0, 20 * MS, &[]);
    assert!(cs[0].behind(None));
    assert!(cs[0].behind(Some(id(5))));
    assert!(!cs[0].behind(Some(id(6))));
}
