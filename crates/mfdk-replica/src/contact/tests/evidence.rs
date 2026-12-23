//! Splits the silence rule prevents: X passed the fence for a tick with
//! one content while R holds it with another, and R counts X silent or
//! never asks it. Each drives real contact cores and
//! [`crate::withhold::step`] with chosen clocks, lost reports and log
//! changes, and fails without the part of the rule it names.
//!
//! Times are in ms from the tick's end. The fence point is at -8, the tick
//! is due at 10 and can be committed first until 20; a configuration
//! counts until a later one was known committed before -20.

use std::vec::Vec;

use super::late_change::{commits, w};
use super::net::*;
use super::*;

/// X, voter 1, reaches only `near` from just before the fence point, nobody
/// from just after it, and hears nobody once they echoed that.
fn dark(near: &[usize], from: usize, to: usize, ms: i64) -> bool {
    let reaches = ms < -10 || near.contains(&to) && ms < -6;
    from == 0 && !reaches || to == 0 && ms >= -4
}

/// The voter set changes from `from` to `to` on every voter but X, whose
/// log stays behind: the joint configuration, then the new one.
fn left_behind(from: &[NodeId], to: &[NodeId], near: &[usize]) -> Net {
    let mut n = Net::new(5, from, 0);
    let change = |n: &mut Net, ms, t| {
        let others = [1, 2, 3, 4];
        match ms {
            -2 => n.log(&others, &member(2, &[from, to], &[]), false, t),
            2 => {
                n.log(&others, &member(2, &[from, to], &[]), true, t);
                n.log(&others, &member(3, &[to], &[]), false, t);
            }
            _ => {}
        }
    };
    n.run(change, |a, b, ms| dark(near, a, b, ms), |_| 0);
    n
}

// X passes under {1, 2, 3} on 3's echo. 2, 4 and 5 are a majority of the
// new set that never heard X's report: the others count X silent only if a
// majority of the old set does too.
#[test]
fn a_silence_takes_a_majority_of_the_set_before_it_grew() {
    left_behind(C3, C5, &[2]).committed(&[0]);
}

// X passes under {1, ..., 5} on the echoes of 4 and 5, which leave.
#[test]
fn a_silence_takes_a_majority_of_the_set_before_it_shrank() {
    left_behind(C5, C3, &[3, 4]).committed(&[0]);
}

// 2 counts X silent with 4 and 5 before they leave, and commits. X takes
// the change in before it looks at the tick: under {1, 2, 3} alone 3's echo
// would let it pass. 3 no longer hears that the others committed.
#[test]
fn a_voter_passes_by_the_set_a_silence_was_counted_under_before_the_change() {
    let mut n = Net::new(5, C5, 0);
    let change = |n: &mut Net, ms, t| {
        if ms == 14 {
            n.log(&[0, 2], &member(2, &[C5, C3], &[]), true, t);
            n.log(&[0, 2], &member(3, &[C3], &[]), false, t);
        }
    };
    let cut = |a: usize, b: usize, ms| {
        ms >= -12 && (a == 0 && b != 2 || b == 0 && a != 2) || a > 0 && b == 2 && ms >= 12
    };
    n.run(change, cut, |i| if i == 0 { 14 } else { 0 });
    assert!(commits(&n.done[1]), "{:?}", n.done);
    assert!(!commits(&n.done[0]), "SPLIT {:?}", n.done);
}

// 4 commits the tick, then the set shrinks without it. 1, which decides
// later, still asks it.
#[test]
fn an_engine_that_left_is_asked_for_the_ticks_it_may_have_committed() {
    let mut n = Net::new(5, C5, 3);
    let change = |n: &mut Net, ms, t| {
        if ms == 12 {
            n.log(&[0, 1, 2], &member(2, &[C5, C3], &[]), true, t);
            n.log(&[0, 1, 2], &member(3, &[C3], &[]), false, t);
        }
    };
    n.run(change, |_, _, _| false, |i| if i == 0 { 14 } else { 0 });
    n.committed(&[3]);
}

// 4 joins while the tick waits. 1's log still holds {1, 2, 3} alone, so it
// never asks 4: 4 commits none before every voter asks it.
#[test]
fn an_engine_that_joined_commits_only_once_every_voter_asks_it() {
    let mut n = Net::new(5, C3, 3);
    let change = |n: &mut Net, ms, t| {
        if ms == 12 {
            let others = [1, 2, 3, 4];
            n.log(&others, &member(2, &[C3, C5], &[]), true, t);
            n.log(&others, &member(3, &[C5], &[]), false, t);
        }
    };
    n.run(change, |_, _, _| false, |_| 0);
    assert!(commits(&n.done[0]), "{:?}", n.done);
    assert!(!commits(&n.done[3]), "SPLIT {:?}", n.done);
}

// The set grew 60 ms ago, 1's log holds neither step, and 1 holds the tick:
// it never asks 4, which commits it.
#[test]
fn a_voter_two_configurations_behind_holds_no_tick() {
    let mut n = Net::new(5, C3, 3);
    let others = [1, 2, 3, 4];
    let change = |n: &mut Net, ms, t| match ms {
        -60 => n.log(&others, &member(2, &[C3, C5], &[]), true, t),
        -56 => n.log(&others, &member(3, &[C5], &[]), true, t),
        _ => {}
    };
    n.run(change, |_, _, _| false, |_| 0);
    n.committed(&[3]);
}

// X's clock is 5 ms ahead and 2's 5 ms behind. 4 and 5 echo X's report from
// past its fence point and only then store the change, which 2 knows
// committed at -11 on its own clock, before the tick's fence point.
#[test]
fn a_configuration_counts_2g_past_the_fence_point() {
    let mut n = Net::new(5, C5, 0);
    n.off = vec![5 * MS as i64, -5 * MS as i64, 0, 0, 0];
    let change = |n: &mut Net, ms, t| match ms {
        -8 => n.log(&[1, 2, 3, 4], &member(2, &[C5, C3], &[]), false, t),
        -6 => {
            n.log(&[1, 2], &member(2, &[C5, C3], &[]), true, t);
            n.log(&[1, 2], &member(3, &[C3], &[]), true, t);
        }
        _ => {}
    };
    let cut = |a: usize, b: usize, ms| {
        a == 0 && (ms >= -10 || b < 3 && ms >= -16) || b == 0 && (ms >= -8 || a < 3 && ms >= -16)
    };
    n.run(change, cut, |_| 0);
    assert!(commits(&n.done[0]), "{:?}", n.done);
    assert!(!commits(&n.done[1]), "SPLIT {:?}", n.done);
}

// 2's clock runs 30 ms behind when it learns that the set grew, and steps
// right after. The time it noted lies before the fence point; the change
// came after it.
#[test]
fn a_clock_step_forgets_when_a_configuration_was_replaced() {
    let mut n = Net::new(5, C3, 0);
    n.off[1] = -30 * MS as i64;
    let change = |n: &mut Net, ms, t| match ms {
        -2 => {
            n.log(&[1, 3, 4], &member(2, &[C3, C5], &[]), true, t);
            n.log(&[1, 3, 4], &member(3, &[C5], &[]), true, t);
        }
        0 => {
            n.off[1] = 0;
            n.cs[1].clock_step(t);
        }
        _ => {}
    };
    n.run(change, |a, b, ms| dark(&[2], a, b, ms), |_| 0);
    assert!(n.cs[1].clock_verified(E + 20 * MS), "2 may commit");
    assert!(commits(&n.done[0]), "{:?}", n.done);
    assert!(!commits(&n.done[1]), "SPLIT {:?}", n.done);
}

// 3 echoes X, restarts on a snapshot with the grown set, and counts what 2,
// 4 and 5 state. The snapshot does not say what came before that set.
#[test]
fn a_snapshot_does_not_tell_the_configurations_before_its_own() {
    let mut n = Net::new(5, C3, 0);
    let change = |n: &mut Net, ms, t| {
        if ms == -2 {
            n.log(&[1, 3, 4], &member(2, &[C3, C5], &[]), true, t);
            n.log(&[1, 3, 4], &member(3, &[C5], &[]), true, t);
            let grown = member(3, &[C5], &[]);
            let EntryPayload::Membership(m) = grown.payload else {
                unreachable!()
            };
            let stored = openraft::StoredMembership::new(Some(grown.log_id), m);
            n.cs[2] = Contact::new(3, Role::Engine, T);
            n.cs[2].follow(Change::Configured(&stored), t);
        }
    };
    n.run(change, |a, b, ms| dark(&[2], a, b, ms), |_| 0);
    assert!(commits(&n.done[0]), "{:?}", n.done);
    assert!(!commits(&n.done[2]), "SPLIT {:?}", n.done);
}

/// The voter sets of each configuration in force at `c` for a tick that
/// ends at `end`.
fn in_force(c: &Contact, end: u64) -> Option<Vec<Vec<Vec<NodeId>>>> {
    let sets = |c: &Config| c.sets.iter().map(|s| s.to_vec()).collect();
    Some(c.in_force(end)?.map(sets).collect())
}

// A configuration counts until a later one was known committed 2g before
// the fence point; one the log drops again leaves the one before in force;
// an old one is not told for longer than a tick is held, and a tick held
// longer still is withheld.
#[test]
fn a_configuration_counts_until_a_later_one_committed() {
    let (old, joint, new) = (
        vec![C5.to_vec()],
        vec![C5.to_vec(), C3.to_vec()],
        vec![C3.to_vec()],
    );
    let mut n = Net::new(1, C5, 0);
    let at = E - 20 * MS;
    n.log(&[0], &member(2, &[C5, C3], &[]), false, START);
    let c = &mut n.cs[0];
    c.period(START + 5_000 * MS, |_, _| {});
    let late = E + 5_000 * MS;
    assert_eq!(
        in_force(c, late),
        Some(vec![old.clone(), joint.clone()]),
        "not committed"
    );
    c.follow(Change::Truncated(2), START);
    assert_eq!(in_force(c, late), Some(vec![old.clone()]));
    let two = member(2, &[C5, C3], &[]);
    let two = openraft::Entry {
        log_id: id(2, 2),
        ..two
    };
    c.follow(Change::Stored(&two), at);
    c.follow(Change::Committed(&two), at);
    c.follow(Change::Stored(&member(9, &[C3], &[])), at);
    assert_eq!(c.config.id, Some(id(2, 2)), "of an older term");
    let three = openraft::Entry {
        log_id: id(2, 3),
        ..member(3, &[C3], &[])
    };
    c.follow(Change::Stored(&three), at);
    assert_eq!(in_force(c, E), Some(vec![old, joint.clone(), new.clone()]));
    assert_eq!(in_force(c, E + 1), Some(vec![joint, new]));
    let keep = c.kept(at) + 4 * MS;
    pass(c, at, keep);
    assert_eq!(in_force(c, E), None);
    assert!(in_force(c, E + 1).is_some());
}

// The log can hold a later configuration than the snapshot it installs.
#[test]
fn a_snapshot_below_the_newest_configuration_leaves_it() {
    let mut n = Net::new(1, C5, 0);
    n.log(&[0], &member(3, &[C5, C3], &[]), false, START);
    let EntryPayload::Membership(m) = member(2, &[C5], &[6]).payload else {
        unreachable!()
    };
    let stored = openraft::StoredMembership::new(Some(id(1, 2)), m);
    let c = &mut n.cs[0];
    c.follow(Change::Configured(&stored), START);
    assert_eq!(c.config.id, Some(id(1, 3)));
    let sets = vec![vec![C5.to_vec()], vec![C5.to_vec(), C3.to_vec()]];
    assert_eq!(in_force(c, E), Some(sets));
}

// 4 started, and heard nothing from X, before 3, which it replaces, had
// echoed X's report and stopped. A silence takes a majority of 1, 2 and 3.
#[test]
fn a_replacement_that_ran_beside_its_predecessor_states_no_silence_for_it() {
    let mut n = Net::new(4, C3, 0);
    let to: &[NodeId] = &[1, 2, 4];
    let change = |n: &mut Net, ms, t| match ms {
        0 => n.down[2] = true,
        2 => n.log(&[1, 3], &member(2, &[C3, to], &[]), true, t),
        4 => n.log(&[1, 3], &member(3, &[to], &[]), true, t),
        _ => {}
    };
    let cut = |a: usize, b: usize, ms| {
        a + b == 3 && (a == 0 || b == 0)
            || a == 0 && (b == 1 && ms >= -10 || b == 2 && ms >= -4)
            || b == 0 && a == 1 && ms >= -2
    };
    n.run(change, cut, |_| 0);
    assert!(commits(&n.done[0]), "{:?}", n.done);
    assert!(!commits(&n.done[1]), "SPLIT {:?}", n.done);
}

// Every voter lives and holds the tick alike while 4 and 5 leave. The
// others still hear what the two did with it, and commit it.
#[test]
fn a_shrink_with_every_voter_alive_loses_no_held_tick() {
    let mut n = Net::new(5, C5, usize::MAX);
    let change = |n: &mut Net, ms, t| match ms {
        -2 => n.log(&[0, 1, 2, 3, 4], &member(2, &[C5, C3], &[]), true, t),
        2 => n.log(&[0, 1, 2], &member(3, &[C3], &[]), true, t),
        _ => {}
    };
    n.run(change, |_, _, _| false, |_| 0);
    n.committed(&[0, 1, 2]);
}

/// Lets `ns` pass at `c`, a report every period, from `from` on its clock.
fn pass(c: &mut Contact, from: u64, ns: u64) -> u64 {
    for t in (from..from + ns).step_by(PERIOD as usize) {
        c.period(t, |_, _| {});
    }
    from + ns
}

// A clock step moves when a configuration was replaced along with the
// clock, however far it steps, how often, and however many reports leave on
// the new clock before the step is noted: the configurations before stay in
// force as long as without it, g/2 + 2 ms at most longer a step.
#[test]
fn a_clock_step_moves_when_a_configuration_was_replaced() {
    let wide = Timing {
        w: 2_000 * MS,
        g: 1_000 * MS,
        ..T
    };
    let (both, newest) = (
        Some(vec![vec![C5.to_vec()], vec![C3.to_vec()]]),
        Some(vec![vec![C3.to_vec()]]),
    );
    for timing in [T, wide] {
        let reach = timing.w + 2 * timing.g;
        for step in [-30_000, -600, 600, 30_000_i64] {
            let mut c = Contact::new(1, Role::Engine, timing);
            for (index, set) in [(1, C5), (2, C3)] {
                let entry = member(index, &[set], &[]);
                c.follow(Change::Stored(&entry), 100_000 * MS);
                c.follow(Change::Committed(&entry), 100_000 * MS);
            }
            let mut t = pass(&mut c, 100_000 * MS, 100 * MS);
            for unnoted in [0, 6 * MS] {
                t = t.checked_add_signed(step * MS as i64).unwrap();
                t = pass(&mut c, t, unnoted);
                c.clock_step(t);
            }
            let replaced = t - 106 * MS;
            assert_eq!(in_force(&c, replaced + reach), both, "{step} ms");
            let longer = timing.g / 2 + 3 * MS;
            assert_eq!(in_force(&c, replaced + reach + longer), newest);
            // Dropped by now, and out of reach on any clock.
            let keep = c.kept(t) + 10 * MS;
            t = pass(&mut c, t, keep);
            assert!(c.earlier.is_empty());
            assert_eq!(in_force(&c, replaced + reach), None);
            c.clock_step(t - 30_000 * MS);
            assert_eq!(in_force(&c, t - 30_000 * MS), newest, "{step} ms");
        }
    }
}

// A configuration is replaced just before a report period that runs late.
// The whole gap, up to g/2, counts as time since: a clock step must not
// take that for time the configuration was already out of force.
#[test]
fn a_clock_step_shortens_no_configuration_by_a_late_period() {
    for g in [6, 10, 20, 50, 200] {
        let timing = Timing { g: g * MS, ..T };
        let mut c = Contact::new(1, Role::Engine, timing);
        let follow = |c: &mut Contact, index, set, t| {
            let entry = member(index, &[set], &[]);
            c.follow(Change::Stored(&entry), t);
            c.follow(Change::Committed(&entry), t);
        };
        follow(&mut c, 1, C5, START);
        c.period(START, |_, _| {});
        let late = START + g * MS / 2 - 1;
        follow(&mut c, 2, C3, late);
        c.period(late, |_, _| {});
        let stepped = late + 30_000 * MS;
        c.clock_step(stepped);
        let both = Some(vec![vec![C5.to_vec()], vec![C3.to_vec()]]);
        assert_eq!(in_force(&c, stepped + timing.guard()), both, "g {g} ms");
    }
}

// A starved host runs a report period only now and then. The time between
// two still counts, so a step brings back no configuration replaced long ago.
#[test]
fn a_clock_step_counts_the_periods_that_did_not_run() {
    let mut c = Contact::new(1, Role::Engine, w(250));
    for (index, set) in [(1, C5), (2, C3)] {
        let entry = member(index, &[set], &[]);
        c.follow(Change::Stored(&entry), START);
        c.follow(Change::Committed(&entry), START);
    }
    c.period(START, |_, _| {});
    let gap = T.g / 2 - 1;
    let after = START + 100 * gap;
    for t in (START..=after).step_by(gap as usize) {
        c.period(t, |_, _| {});
    }
    let stepped = after + 30_000 * MS;
    c.clock_step(stepped);
    assert_eq!(in_force(&c, stepped), Some(vec![vec![C3.to_vec()]]));
}

// Every change, however many, leaves the next tick past its reach to the
// newest configuration alone.
#[test]
fn earlier_configurations_drop_out_after_every_change() {
    let mut c = Contact::new(1, Role::Engine, T);
    for index in 1..=40 {
        let set = if index % 2 == 0 { C3 } else { C5 };
        let at = START + index * 100 * MS;
        let entry = member(index, &[set], &[]);
        c.follow(Change::Stored(&entry), at);
        c.follow(Change::Committed(&entry), at + MS);
        c.period(at + 2 * MS, |_, _| {});
        let past = at + 2 * MS + T.w + 2 * T.g;
        assert_eq!(in_force(&c, past), Some(vec![vec![set.to_vec()]]));
    }
    pass(&mut c, START + 5_000 * MS, 2_000 * MS);
    assert!(c.earlier.is_empty());
}

// w rose from 8 to 60 ms and falls back by an entry that commits only past
// its apply point. 4 passes under 60 on the echoes of 3 and 5, which only
// then store the lowering and the change that leaves 4 out. 1 restarts on a
// snapshot of both: it never asks 4, and only the snapshot can tell it how
// far back 4's fence point lies.
#[test]
fn a_snapshot_tells_the_highest_w_another_voter_may_follow() {
    let mut n = Net::new(5, C5, 3);
    let mut observed = crate::observe::Observed::default();
    let raised = (id(1, 2), START + 60 * MS, w(60));
    let lowered = (id(1, 3), START + 120 * MS, T);
    for (_, apply_ns, timing) in [raised, lowered] {
        observed.apply(&crate::entry::Body::Timing { timing, apply_ns });
    }
    observed.prune(E - 60 * MS);
    assert_eq!(observed.timing, [(lowered.1, T)]);
    for c in &mut n.cs {
        c.committed(raised.0, raised.1, Some(raised.2), START);
    }
    let (joint, new) = (member(4, &[C5, C3], &[]), member(5, &[C3], &[]));
    let change = |n: &mut Net, ms, t| {
        if ms == -54 {
            for i in [1, 2, 4] {
                n.cs[i].committed(lowered.0, lowered.1, Some(lowered.2), t);
            }
            for entry in [&joint, &new] {
                n.log(&[1, 2, 4], entry, true, t);
            }
            let EntryPayload::Membership(m) = new.payload.clone() else {
                unreachable!()
            };
            let stored = openraft::StoredMembership::new(Some(new.log_id), m);
            n.cs[0] = Contact::new(1, Role::Engine, T);
            n.cs[0].follow(Change::Installed(new.log_id), t);
            n.cs[0].follow(Change::Configured(&stored), t);
            n.cs[0].restore(&observed);
        }
    };
    let cut = |a, b, ms| a == 3 && ms >= -56 || b == 3 && ms >= -54;
    n.run(change, cut, |_| 0);
    assert!(commits(&n.done[3]), "{:?}", n.done);
    assert!(!commits(&n.done[0]), "SPLIT {:?}", n.done);
}

// 1, which leaves, passes on 2's echo alone. 2 then takes the change in: it
// still holds what it heard from 1, so it does not count 1 silent with 3.
#[test]
fn a_voter_keeps_what_it_heard_from_an_engine_that_left() {
    let mut n = Net::new(4, C3, 0);
    let to: &[NodeId] = &[2, 3, 4];
    let change = |n: &mut Net, ms, t| {
        if ms == -2 {
            n.log(&[1, 2, 3], &member(2, &[C3, to], &[]), true, t);
            n.log(&[1, 2, 3], &member(3, &[to], &[]), true, t);
        }
    };
    n.run(change, |a, b, ms| dark(&[1], a, b, ms), |_| 0);
    n.committed(&[0]);
}

// Another voter may still follow the largest w a change ever set, or one
// this voter stores but does not know committed: its fence point lies that
// far back.
#[test]
fn a_fence_point_reaches_back_by_the_largest_timing_another_voter_may_follow() {
    let mut c = Net::new(1, C5, 0).cs.remove(0);
    c.committed(id(1, 2), START + 60 * MS, Some(w(60)), START);
    c.committed(id(1, 3), START + 120 * MS, Some(T), START);
    let late = START + 5_000 * MS;
    c.note_commit(id(1, 3));
    c.forget_through(late, late);
    assert!(c.known().is_empty());
    assert_eq!(c.timing(late), T);
    assert_eq!(c.fence_reach(), w(60).guard());
    c.stored(id(1, 4), late + E, Some(w(90)), late);
    assert_eq!(c.fence_reach(), w(90).guard());
}

// A tick waits for its inputs up to M: with an M of 3 s it is decided 3 s
// after its fence point, and the configuration before a change still counts.
#[test]
fn an_earlier_configuration_is_kept_past_a_long_m() {
    let mut c = Net::new(1, C5, 0).cs.remove(0);
    let m = 3_000 * MS;
    c.committed(id(1, 2), START, Some(Timing { m, ..T }), START - 100 * MS);
    let new = member(3, &[C3], &[]);
    c.follow(Change::Stored(&new), START);
    c.follow(Change::Committed(&new), START);
    pass(&mut c, START, m);
    let both = vec![vec![C5.to_vec()], vec![C3.to_vec()]];
    assert_eq!(in_force(&c, START), Some(both));
}
