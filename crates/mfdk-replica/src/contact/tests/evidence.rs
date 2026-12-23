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

/// X's clock is 5 ms ahead and 2's 5 ms behind. 4 and 5 echo X's report from
/// past its fence point and only then store the change, which 2 knows
/// committed at -11 on its own clock, before the tick's fence point.
///
/// With `late`, 2's clock is 30 ms further behind until it steps at -4: 2
/// takes the step only `late.0` ms after, at the instant it took place if
/// `late.1` and else at its clock by then, and decides in that same round.
fn left_out_at_the_fence(late: Option<(i64, bool)>) -> Net {
    let mut n = Net::new(5, C5, 0);
    let behind = if late.is_some() { -35 } else { -5 };
    n.cs[1].long_verified();
    n.off = vec![5 * MS as i64, behind * MS as i64, 0, 0, 0];
    let mut stepped = 0;
    let change = |n: &mut Net, ms, t| {
        match ms {
            -8 => n.log(&[1, 2, 3, 4], &member(2, &[C5, C3], &[]), false, t),
            -6 => {
                n.log(&[1, 2], &member(2, &[C5, C3], &[]), true, t);
                n.log(&[1, 2], &member(3, &[C3], &[]), true, t);
            }
            -4 => {
                n.off[1] = -5 * MS as i64;
                stepped = n.clock(1, t);
            }
            _ => {}
        }
        if let Some((delay, noted)) = late
            && ms == -4 + delay
        {
            let now = n.clock(1, t);
            n.cs[1].clock_step(if noted { stepped } else { now });
        }
    };
    let cut = |a: usize, b: usize, ms| {
        a == 0 && (ms >= -10 || b < 3 && ms >= -16) || b == 0 && (ms >= -8 || a < 3 && ms >= -16)
    };
    let turn = late.map_or(0, |(delay, _)| delay - 4);
    n.run(change, cut, |i| if i == 1 { turn } else { 0 });
    n
}

#[test]
fn a_configuration_counts_2g_past_the_fence_point() {
    let n = left_out_at_the_fence(None);
    assert!(commits(&n.done[0]), "{:?}", n.done);
    assert!(!commits(&n.done[1]), "SPLIT {:?}", n.done);
}

// A decision can run many ms after a clock step, or after the step was
// noted. The age of the change is taken off the clock the decision reads,
// so neither delay shortens how long the five count.
#[test]
fn a_step_taken_late_leaves_a_replaced_configuration_in_force() {
    let mut split = Vec::new();
    for late in (0..=20).step_by(2).flat_map(|d| [(d, false), (d, true)]) {
        let n = left_out_at_the_fence(Some(late));
        assert!(commits(&n.done[0]), "{late:?} {:?}", n.done);
        if commits(&n.done[1]) {
            split.push(late);
        }
    }
    assert!(split.is_empty(), "SPLIT (delay in ms, noted) {split:?}");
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
            n.cs[2] = restarted(&n.cs[2]);
            n.cs[2].follow(Change::Configured(&stored), t);
        }
    };
    n.run(change, |a, b, ms| dark(&[2], a, b, ms), |_| 0);
    assert!(commits(&n.done[0]), "{:?}", n.done);
    assert!(!commits(&n.done[2]), "SPLIT {:?}", n.done);
}

/// The voter sets of each configuration in force at `c` for a tick that
/// ends at `end`, judged at `now`.
fn in_force(c: &Contact, end: u64, now: u64) -> Option<Vec<Vec<Vec<NodeId>>>> {
    let sets = |c: &Config| c.sets.iter().map(|s| s.to_vec()).collect();
    Some(c.in_force(end, now)?.map(sets).collect())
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
        in_force(c, late, late),
        Some(vec![old.clone(), joint.clone()]),
        "not committed"
    );
    c.follow(Change::Truncated(2), START);
    assert_eq!(in_force(c, late, late), Some(vec![old.clone()]));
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
    c.period(at, |_, _| {});
    let three = vec![old, joint.clone(), new.clone()];
    assert_eq!(in_force(c, E, at), Some(three));
    assert_eq!(in_force(c, E + 1, at), Some(vec![joint, new]));
    let keep = c.kept(at) + 4 * MS;
    let now = pass(c, at, keep);
    assert_eq!(in_force(c, E, now), None);
    assert!(in_force(c, E + 1, now).is_some());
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
    c.period(START, |_, _| {});
    assert_eq!(c.config.id, Some(id(1, 3)));
    let sets = vec![vec![C5.to_vec()], vec![C5.to_vec(), C3.to_vec()]];
    assert_eq!(in_force(c, E, START), Some(sets));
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
    for t in (from..=from + ns).step_by(PERIOD as usize) {
        c.period(t, |_, _| {});
    }
    from + ns
}

/// A voter whose log went from C5 to C3, both committed, the second
/// `gap` after the reading (`mono`, `tai`) of its clock.
fn replaced(timing: Timing, mono: u64, tai: u64, gap: u64) -> Contact {
    let mut c = Contact::new(1, Role::Engine, timing);
    for (index, set, at) in [(1, C5, tai), (2, C3, tai + gap)] {
        let entry = member(index, &[set], &[]);
        c.follow(Change::Stored(&entry), at);
        c.follow(Change::Committed(&entry), at);
        if index == 1 {
            c.wake(reading(mono, tai, 0));
        }
    }
    c
}

fn both() -> Option<Vec<Vec<Vec<NodeId>>>> {
    Some(vec![vec![C5.to_vec()], vec![C3.to_vec()]])
}

fn newest() -> Option<Vec<Vec<Vec<NodeId>>>> {
    Some(vec![vec![C3.to_vec()]])
}

// A clock step moves when a configuration was replaced along with the
// clock, however far it steps and how often: the configurations before stay
// in force exactly as long as without it.
#[test]
fn a_clock_step_moves_when_a_configuration_was_replaced() {
    let wide = Timing {
        w: 2_000 * MS,
        g: 1_000 * MS,
        ..T
    };
    for timing in [T, wide] {
        for step in [-30_000, -600, 600, 30_000_i64] {
            let (mut mono, mut tai) = (7 * MS, 100_000 * MS);
            let mut c = replaced(timing, mono, tai, 0);
            c.wake(reading(mono, tai, 0));
            for _ in 0..2 {
                mono += 50 * MS;
                tai = (tai + 50 * MS)
                    .checked_add_signed(step * MS as i64)
                    .unwrap();
                c.wake(reading(mono, tai, 0));
            }
            let last = tai - 100 * MS + timing.guard();
            assert_eq!(in_force(&c, last, tai), both(), "{step} ms");
            assert_eq!(in_force(&c, last + 1, tai), newest(), "{step} ms");
            // Dropped by now, and out of reach on any clock.
            let keep = c.kept(tai) + 10 * MS;
            c.wake(reading(mono + keep, tai + keep, 0));
            c.exchange_period(tai + keep, false, |_, _| {});
            assert!(c.earlier.is_empty());
            assert_eq!(in_force(&c, last, tai + keep), None);
            let back = tai + keep - 30_000 * MS;
            c.wake(reading(mono + keep, back, 0));
            assert_eq!(in_force(&c, back, back), newest(), "{step} ms");
        }
    }
}

// A configuration is replaced between two readings of the clock, which a
// starved host takes only now and then. It counts as replaced at the later
// one: taken for the earlier, it would leave force too soon by the gap.
#[test]
fn a_configuration_replaced_between_two_readings_counts_from_the_later() {
    for gap in [1, 3, 900, 30_000].map(|ms| ms * MS) {
        let (mono, tai) = (7 * MS, 100_000 * MS);
        let mut c = replaced(T, mono, tai, gap);
        let at = tai + gap;
        assert_eq!(in_force(&c, at + T.guard(), at), both(), "gap {gap}");
        c.wake(reading(mono + gap, at, 0));
        // 30 s on, the clock stepped back 5 s.
        let now = at + 25_000 * MS;
        c.wake(reading(mono + gap + 30_000 * MS, now, 0));
        let last = now - 30_000 * MS + T.guard();
        assert_eq!(in_force(&c, last, now), both(), "gap {gap}");
        assert_eq!(in_force(&c, last + 1, now), newest(), "gap {gap}");
    }
}

// A voter keeps an earlier configuration for a while only. A tick it could
// still judge before is withheld once the one it needs is gone.
#[test]
fn a_tick_decided_after_its_configuration_was_dropped_passes_no_fence() {
    let mut n = Net::new(5, C5, 0);
    let change = |n: &mut Net, ms, t| {
        if ms == -4 {
            n.log(&[0, 1, 2, 3, 4], &member(2, &[C5, C3], &[]), true, t);
            n.log(&[0, 1, 2, 3, 4], &member(3, &[C3], &[]), true, t);
        }
    };
    n.run(change, |_, _, _| false, |_| 0);
    assert!(commits(&n.done[0]), "{:?}", n.done);
    let passed = |n: &Net, now| n.cs[0].passed(LAST.start, LAST.end, LAST.due, now);
    let mut t = E + 60 * MS;
    let gone = E + n.cs[0].kept(E) + 2 * PERIOD;
    while t < gone {
        assert!(passed(&n, t) || n.cs[0].earlier.is_empty(), "{t}");
        n.round(t, |_, _| false);
        t += PERIOD;
    }
    assert!(n.cs[0].earlier.is_empty());
    assert!(!passed(&n, t));
}

// The set shrinks from five to three. 3 never learns of it, 2 is gone and
// so are 4 and 5, which left: 1 and 3 are a majority of the three, the only
// configuration still in force. That 3 names the five holds up nothing.
#[test]
fn a_voter_whose_log_is_stuck_holds_no_old_configuration_in_force() {
    let mut n = Net::new(5, C5, 0);
    let change = |n: &mut Net, ms, t| match ms {
        -120 => {
            n.log(&[0, 1], &member(2, &[C5, C3], &[]), true, t);
            n.log(&[0, 1], &member(3, &[C3], &[]), true, t);
        }
        -80 => (n.down[1], n.down[3], n.down[4]) = (true, true, true),
        _ => {}
    };
    n.run(change, |_, _, _| false, |_| 0);
    n.committed(&[0]);
    assert!(n.cs[0].majority_contact(E + 60 * MS));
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
        let past = at + 2 * MS + T.guard() + 1;
        assert_eq!(
            in_force(&c, past, at + 2 * MS),
            Some(vec![vec![set.to_vec()]])
        );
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
            n.cs[0] = restarted(&n.cs[0]);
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
    c.forget_through(late);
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
    let now = pass(&mut c, START, m);
    assert_eq!(in_force(&c, START, now), both());
}
