//! A change of timing some voters learn late, and a snapshot a voter
//! installs late. No two voters may commit a tick with different content.

use std::vec::Vec;

use super::*;
use crate::withhold::{Computed, Decision, step};

pub(super) fn computed(c: &Contact, tick: Tick, now: u64) -> Computed {
    Computed {
        tick,
        k: 0,
        digest: 0,
        may_commit_through: true,
        rank: c.me() as u8,
        halted: false,
        diverged: false,
        clock_verified: c.clock_verified(now),
        unit: None,
        boundary: tick.start,
    }
}

pub(super) fn commits(d: &Option<Decision>) -> bool {
    matches!(d, Some(Decision::Committed | Decision::Through(_)))
}

pub(super) fn w(ms: u64) -> Timing {
    Timing { w: ms * MS, ..T }
}

// w falls from 12 to 8 ms, and 2 learns it late. Its reducer reads the
// tick 24 ms ahead, without entry 9. The decision commits 22 ms ahead,
// which moves the deadline of 9 to 20 ms ahead, and 9 commits between. 2
// already read the tick, so it cannot hold 9 in time.
#[test]
fn a_lowering_decided_past_an_entrys_old_deadline_leaves_it_there() {
    let (change, at) = (START + A, START + A + 10 * MS);
    let nine = id(1, 9);
    let mut cs = mesh(3);
    for c in &mut cs {
        *c = Contact::new(c.me, Role::Engine, w(12));
        c.set_config(config(&[&[1, 2, 3]]), &[]);
    }
    rounds(&mut cs, at - 80 * MS, at - 50 * MS, &[]);
    for i in [0, 2] {
        cs[i].committed(id(1, 7), change, Some(T), at - 50 * MS);
    }
    rounds(&mut cs, at - 48 * MS, at - 26 * MS, &[(1, 2), (2, 3)]);
    cs[1].committed(id(1, 7), change, Some(T), at - 25 * MS);
    assert_eq!(cs[1].timing(at).guard(), 24 * MS);
    for c in &mut cs {
        c.follow(Change::Committed(&decided(8, 7)), at - 22 * MS);
    }
    for c in &mut cs {
        c.committed(nine, at, None, at - 21 * MS);
    }
    assert_eq!(held(&cs[0], nine), Some(Held::InTime));
    assert_eq!(held(&cs[1], nine), Some(Held::Unresolved));
    let tick = Tick {
        output: 0,
        index: 0,
        start: at,
        end: at + 20 * MS,
        due: at + 30 * MS,
    };
    let mut done = [None, None, None];
    for now in (at - 20 * MS..at + 60 * MS).step_by(PERIOD as usize) {
        round(&mut cs, now, &[]);
        for (c, d) in cs.iter_mut().zip(&mut done) {
            if d.is_none() {
                let computed = computed(c, tick, now);
                *d = step(c, &computed, now);
            }
        }
    }
    assert_eq!([0, 1, 2].map(|i| commits(&done[i])), [true, false, true]);
}

// 2 runs on and installs a snapshot after its reducer read the tick,
// without entry 9. The snapshot covers 9, or it brings w down from 12 to 8
// ms, which puts the deadline of 9 after the read, and 9 commits in between.
// Either way nothing unresolved is left on 2, and 1 and 3 commit the tick
// with 9: 2 withholds it. It read no tick from the next on.
#[test]
fn a_tick_read_before_an_install_is_withheld() {
    for lowers in [false, true] {
        let at = START + 2 * A;
        let nine = id(1, 9);
        let mut cs = mesh(3);
        if lowers {
            cs[1] = Contact::new(2, Role::Engine, w(12));
            cs[1].set_config(config(&[&[1, 2, 3]]), &[]);
        }
        rounds(&mut cs, at - 90 * MS, at - 26 * MS, &[]);
        let commit = |c: &mut Contact| c.committed(nine, at, None, at - 21 * MS);
        if lowers {
            cs[1].follow(Change::Installed(id(1, 8)), at - 23 * MS);
            cs[1].restore(&crate::observe::Observed {
                timing: vec![(START, T)],
                ..Default::default()
            });
            cs.iter_mut().for_each(commit);
            assert_eq!(held(&cs[1], nine), Some(Held::InTime));
        } else {
            commit(&mut cs[0]);
            commit(&mut cs[2]);
            rounds(&mut cs, at - 20 * MS, at - 14 * MS, &[]);
            assert_eq!(held(&cs[1], nine), Some(Held::Unresolved));
            cs[1].follow(Change::Installed(nine), at - 13 * MS);
        }
        assert_eq!(cs[1].unresolved_digest(at, at), 0);
        assert!(cs[1].outdated(at) && !cs[1].outdated(at + 20 * MS));
        assert!(!cs[1].read_whole(at, at) && cs[1].read_whole(at + 20 * MS, at));
        let tick = Tick {
            output: 0,
            index: 0,
            start: at,
            end: at + 20 * MS,
            due: at + 30 * MS,
        };
        let mut done = [None, None, None];
        for now in (at - 12 * MS..at + 60 * MS).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
            for (c, d) in cs.iter_mut().zip(&mut done) {
                if d.is_none() {
                    let computed = computed(c, tick, now);
                    *d = step(c, &computed, now);
                }
            }
        }
        assert_eq!([0, 1, 2].map(|i| commits(&done[i])), [true, false, true]);
    }
}

// The replica whose snapshot 2 installs held entry 7 back. 2 holds it
// unresolved too, so the ticks from its apply point on are degraded, until
// the leader decides it. Its digest equals no other voter's.
#[test]
fn an_entry_a_snapshot_held_back_is_unresolved_until_decided() {
    let (at, now) = (START + A, START + A + 10 * MS);
    // Read after the install.
    let later = now + 100 * MS;
    let mut digests = vec![];
    for me in [2, 3] {
        let mut c = Contact::new(me, Role::Engine, T);
        c.set_config(config(&[&[1, 2, 3]]), &[]);
        c.follow(Change::Installed(id(1, 8)), now);
        let observed = crate::observe::Observed {
            held_back: [(7, at)].into(),
            ..Default::default()
        };
        for _ in 0..2 {
            c.restore(&observed);
            assert_eq!(c.unresolved_here().collect::<Vec<_>>(), [7]);
        }
        digests.push(c.unresolved_digest(at, now));
        assert_eq!(c.unresolved_digest(at - 1, now), 0);
        assert!(!c.outdated(later) && !c.read_whole(later, now));
        c.follow(Change::Committed(&decided(9, 7)), now);
        assert_eq!(c.unresolved_here().count(), 0);
        assert_eq!(c.unresolved_digest(at, now), 0);
        assert!(c.read_whole(later, now));
    }
    assert!(digests[0] != 0 && digests[1] != 0 && digests[0] != digests[1]);
}

// w falls from 12 to 8 ms, and the change is learned only after it applies:
// the reducer has read under the old guard, 24 ms ahead. An install right
// after withholds those ticks too, not only the 20 ms the new guard reads.
#[test]
fn an_install_after_a_lowering_withholds_what_the_old_guard_read() {
    let mut c = Contact::new(2, Role::Engine, w(12));
    c.set_config(config(&[&[1, 2, 3]]), &[]);
    let (change, learned) = (START + A, START + A + MS);
    c.committed(id(1, 7), change, Some(w(8)), learned);
    c.follow(Change::Committed(&decided(8, 7)), learned);
    assert_eq!(c.timing(learned + MS), w(8));
    c.follow(Change::Installed(id(1, 8)), learned + MS);
    assert!(c.outdated(learned + 24 * MS));
    assert!(!c.outdated(learned + 24 * MS + 1));
}

// w rises from 8 to 20 ms, 1 ms ticks, 2 slow by 5.5 ms and late to learn
// it, 3 fast by 5.5 ms and deaf. 3 commits ticks without entry 9, then
// reports its commit, so every voter has 9 and 2 may forget it before the
// raise is decided, 20.2 ms past the tick. 2 commits none of those ticks
// with 9, before the decision or after it.
#[test]
fn an_entry_every_voter_committed_before_the_decision_splits_no_tick() {
    let offsets = [0, -5_500_000, 5_500_000];
    let local = |i: usize, t: u64| t.checked_add_signed(offsets[i]).unwrap();
    let (change, at) = (START + A, START + 2 * A);
    let nine = id(1, 9);
    let mut cs = mesh(3);
    for (i, c) in cs.iter_mut().enumerate() {
        let known = if i == 1 { change } else { START };
        c.committed(id(1, 7), change, Some(w(20)), known);
    }
    staggered(&mut cs, offsets, at - 86_400_000, at - 14_400_000, &[]);
    cs[0].stored(nine, at, None, at - 14_900_000);
    cs[1].stored(nine, at, None, local(1, at - 14_800_000));
    cs[0].committed(nine, at, None, at - 14_700_000);
    cs[1].committed(nine, at, None, local(1, at - 14_600_000));
    let mut fate: Vec<[Option<Decision>; 3]> = vec![[None, None, None]; 9];
    let (mut learned, mut told) = (false, false);
    for p in 0..26u64 {
        let t = at - 14_400_000 + p * PERIOD;
        let deaf: &[(NodeId, NodeId)] = if learned { &[] } else { &[(1, 3), (2, 3)] };
        staggered(&mut cs, offsets, t, t + PERIOD, deaf);
        for t in (0..4).map(|q| t + 600_000 + q * 500_000) {
            for v in 0..3 {
                let now = local(v, t);
                for k in 0..9u64 {
                    let tick = Tick {
                        output: 0,
                        index: k,
                        start: at + k * MS,
                        end: at + (k + 1) * MS,
                        due: at + (k + 11) * MS,
                    };
                    if fate[k as usize][v].is_none() && now >= tick.due {
                        let computed = computed(&cs[v], tick, now);
                        fate[k as usize][v] = step(&mut cs[v], &computed, now);
                    }
                }
            }
            if !learned && fate[8][2].is_some() {
                assert_eq!(held(&cs[2], nine), None);
                cs[2].committed(nine, at, None, local(2, t));
                learned = true;
            }
            if !told && t >= at + 20_200_000 {
                cs[1].follow(Change::Committed(&decided(10, 7)), local(1, t));
                told = true;
            }
        }
    }
    assert!(fate.iter().any(|f| commits(&f[2])), "{fate:?}");
    let split = |f: &[Option<Decision>; 3]| commits(&f[1]) && commits(&f[2]);
    assert!(!fate.iter().any(split), "3 without 9, 2 with it: {fate:?}");
}

// The one engine left beside the witness learns its own raise late. No peer
// can commit the tick with other content, and it neither diverges nor
// stops: it commits the tick through without the late entry.
#[test]
fn a_lone_engine_that_learned_its_raise_late_commits_on() {
    let (change, at) = (START + A, START + A + 10 * MS);
    let nine = id(1, 9);
    let mut cs = mesh(3);
    cs[2] = Contact::new(3, Role::Witness, T);
    cs[2].set_config(config(&[&[1, 2, 3]]), &[]);
    cs[0].set_built(true, false);
    let cut = [(2, 1), (2, 3)];
    rounds(&mut cs, at - 80 * MS, at - 26 * MS, &cut);
    for c in [0, 2] {
        cs[c].committed(id(1, 7), change, Some(w(12)), at - 25 * MS);
        cs[c].committed(nine, at, None, at - 22 * MS);
    }
    assert_eq!(held(&cs[0], nine), Some(Held::Unresolved));
    for c in [0, 2] {
        cs[c].follow(Change::Committed(&decided(10, 7)), at - 18 * MS);
    }
    let tick = Tick {
        output: 0,
        index: 0,
        start: at,
        end: at + 20 * MS,
        due: at + 30 * MS,
    };
    let mut done = None;
    for now in (at - 18 * MS..at + 60 * MS).step_by(PERIOD as usize) {
        round(&mut cs, now, &cut);
        if done.is_none() {
            let computed = computed(&cs[0], tick, now);
            done = step(&mut cs[0], &computed, now);
        }
    }
    assert!(matches!(done, Some(Decision::Through(_))), "{done:?}");
    assert!(!cs[0].diverged());
}
