//! What a voter still lists to one that lacks an entry: once the entry is
//! decided, below a snapshot, and past the entries kept for a voter that is
//! gone. The voter that lacks it commits no tick without it beside a peer
//! that applied it.

use std::vec::Vec;

use super::late_change::{commits, computed, w};
use super::*;
use crate::withhold::{Decision, step};

const TO_3: [(NodeId, NodeId); 2] = [(1, 3), (2, 3)];

/// Each voter's decision on the tick of `tau` at `at`, stepped from `from`
/// on with the links of `cut` down.
fn decide(
    cs: &mut [Contact],
    offsets: [i64; 3],
    (at, tau): (u64, u64),
    from: u64,
    cut: impl Fn(u64) -> Vec<(NodeId, NodeId)>,
) -> [Option<Decision>; 3] {
    let tick = Tick {
        output: 0,
        index: 0,
        start: at,
        end: at + tau,
        due: at + tau + 10 * MS,
    };
    let mut done = [None, None, None];
    for now in (from..at + 60 * MS).step_by(PERIOD as usize) {
        staggered(cs, offsets, now, now + PERIOD, &cut(now));
        for v in 0..3 {
            let now = (now + 900_000).checked_add_signed(offsets[v]).unwrap();
            if done[v].is_none() && now >= tick.due {
                let computed = computed(&cs[v], tick, now);
                done[v] = step(&mut cs[v], &computed, now);
            }
        }
    }
    done
}

// 3's log stalls from before entry 9, and it hears nothing from when its
// peers store 9 until they decided it. 2 commits 9 past its deadline, so the
// leader decides. 3 hears its peers again in time to pass the fence: only
// their listing of 9 keeps it from committing the tick without 9.
#[test]
fn a_decided_entry_is_listed_to_a_voter_that_lacks_it() {
    let (at, nine) = (START + A, id(1, 9));
    let mut cs = mesh(3);
    staggered(&mut cs, [0; 3], at - 60 * MS, at - 24 * MS, &[]);
    for c in &mut cs[..2] {
        c.stored(nine, at, None, at - 23_500_000);
    }
    staggered(&mut cs, [0; 3], at - 23 * MS, at - 21 * MS, &TO_3);
    cs[0].committed(nine, at, None, at - 20_500_000);
    staggered(&mut cs, [0; 3], at - 20 * MS, at - 19 * MS, &TO_3);
    cs[1].committed(nine, at, None, at - 18_500_000);
    assert_eq!(held(&cs[0], nine), Some(Held::InTime));
    assert_eq!(held(&cs[1], nine), Some(Held::Unresolved));
    staggered(&mut cs, [0; 3], at - 18 * MS, at - 16 * MS, &TO_3);
    for c in &mut cs[..2] {
        c.follow(Change::Committed(&decided(10, 9)), at - 15_500_000);
    }
    let done = decide(&mut cs, [0; 3], (at, 20 * MS), at - 15 * MS, |_| vec![]);
    assert_eq!(done[0], Some(Decision::Committed));
    assert_eq!(done[2], Some(Decision::Withheld));
}

// w falls from 12 to 8 ms while 3 hears nothing, 1 ms ticks, clocks 5.5 ms
// apart. 3 keeps w 12 and fences the tick before entry 9 is stored; 1, on
// w 8, holds 9 in time. Only their listing of the decided change keeps 3
// from committing the tick without 9.
#[test]
fn a_decided_lowering_is_listed_to_a_voter_that_lacks_it() {
    let offsets = [-5_500_000, 0, 5_500_000];
    let local = |v: usize, t: u64| t.checked_add_signed(offsets[v]).unwrap();
    let (change, at) = (START + A, START + A + 40 * MS);
    let (seven, nine) = (id(1, 7), id(1, 9));
    let mut cs = mesh(3);
    for c in &mut cs {
        *c = Contact::new(c.me, Role::Engine, w(12));
        c.set_config(config(&[&[1, 2, 3]]), &[]);
    }
    staggered(&mut cs, offsets, change - 80 * MS, change - 32 * MS, &[]);
    cs[1].stored(seven, change, Some(T), local(1, change - 31_400_000));
    cs[0].committed(seven, change, Some(T), local(0, change - 31 * MS));
    staggered(&mut cs, offsets, change - 30 * MS, change - 24 * MS, &TO_3);
    cs[1].committed(seven, change, Some(T), local(1, change - 23_500_000));
    assert_eq!(held(&cs[1], seven), Some(Held::Unresolved));
    staggered(&mut cs, offsets, change - 22 * MS, change - 20 * MS, &TO_3);
    for (v, c) in cs[..2].iter_mut().enumerate() {
        c.follow(
            Change::Committed(&decided(8, 7)),
            local(v, change - 19_500_000),
        );
    }
    staggered(&mut cs, offsets, change - 18 * MS, at - 15 * MS, &[]);
    for (v, c) in cs[..2].iter_mut().enumerate() {
        c.committed(nine, at, None, local(v, at - 14_900_000));
    }
    assert_eq!(held(&cs[0], nine), Some(Held::InTime));
    let deaf = |now| match now < at + 7 * MS {
        true => TO_3.to_vec(),
        false => vec![],
    };
    let done = decide(&mut cs, offsets, (at, MS), at - 14 * MS, deaf);
    assert_eq!(done[0], Some(Decision::Committed));
    assert_eq!(done[2], Some(Decision::Withheld));
}

/// How 2 comes to hold a snapshot through entry 9.
#[derive(Clone, Copy, Debug)]
enum By {
    /// A leader's, installed.
    Install,
    /// Its own store's, on which it restarts: 9 is still in the log.
    Restart,
    /// As `Restart`, with 9 purged from the log.
    Purged,
}

// 1 and 2 commit entry 9 while 3 hears neither. 2 then holds a snapshot
// through 9, and 3 hears 2 alone. 2 cannot list 9, or what else the
// snapshot covers: 3 commits no tick 9 applies to, nor a later one.
#[test]
fn a_voter_behind_a_peers_snapshot_withholds() {
    for by in [By::Install, By::Restart, By::Purged] {
        for after in [0, 10] {
            let applies = START + A + 200 * MS;
            let at = applies + after * 20 * MS;
            let nine = id(1, 9);
            let mut cs = mesh(3);
            staggered(&mut cs, [0; 3], START, START + 40 * MS, &[]);
            for c in &mut cs[..2] {
                c.stored(nine, applies, None, START + 41 * MS);
                c.committed(nine, applies, None, START + 42 * MS);
            }
            let healed = START + 90 * MS + after * 24 * MS;
            let all = [(1, 3), (2, 3), (3, 1), (3, 2)];
            staggered(&mut cs, [0; 3], START + 44 * MS, healed, &all);
            match by {
                By::Install => cs[1].follow(Change::Installed(nine), healed),
                By::Restart | By::Purged => {
                    let mut c = restarted(&cs[1]);
                    c.set_config(config(&[&[1, 2, 3]]), &[]);
                    c.follow(Change::Saved(nine), healed);
                    if matches!(by, By::Restart) {
                        c.follow(Change::Held(&command(9, applies)), healed);
                    }
                    assert_eq!(c.last_committed(), Some(nine));
                    cs[1] = c;
                }
            }
            let one = vec![(1, 3), (3, 1)];
            staggered(&mut cs, [0; 3], healed, at - 16 * MS, &one);
            let from = at - 16 * MS;
            let done = decide(&mut cs, [0; 3], (at, 20 * MS), from, |_| one.clone());
            assert!(commits(&done[0]), "{by:?}: {done:?}");
            assert_eq!(done[2], Some(Decision::Withheld), "{by:?}");
            // Its log caught up, 3 is told nothing any more.
            cs[2].committed(nine, applies, None, at + 60 * MS);
            staggered(&mut cs, [0; 3], at + 60 * MS, at + 66 * MS, &one);
            assert_eq!(told(&mut cs[1], 3, at + 66 * MS), None, "{by:?}");
        }
    }
}

/// The entry `c` tells `to` it cannot list every one up to.
fn told(c: &mut Contact, to: NodeId, now: u64) -> Option<LogId<NodeId>> {
    let mut told = None;
    c.period(now, |v, r| {
        if v == to {
            told = r.unlisted_through;
        }
    });
    told
}

fn command(index: u64, apply_ns: u64) -> openraft::Entry<crate::TypeConfig> {
    let entry = crate::entry::Entry {
        e_ns: 0,
        floor_ns: 0,
        body: crate::entry::Body::InputLiveness {
            input: 0,
            live: true,
            apply_ns,
        },
    };
    openraft::Entry {
        log_id: id(1, index),
        payload: EntryPayload::Normal(entry.encode().unwrap()),
    }
}

// 3 is gone while its peers commit and apply more entries than they keep
// for it, or decide them. What they keep stops growing, and a report lists
// 64. Back before its log caught up, 3 withholds, though every entry it is
// listed applies past the tick; 2, which is not behind, is told nothing.
#[test]
fn entries_past_the_kept_ones_withhold_instead_of_growing() {
    for decide_each in [false, true] {
        let n = SETTLED as u64 + 100;
        let mut cs = mesh(3);
        for i in 1..=n {
            let (index, now) = (2 * i, i * MS);
            for c in &mut cs[..2] {
                let at = match decide_each {
                    true => 2 * n * MS,
                    false => now + 40 * MS,
                };
                c.committed(id(1, index), at, None, now);
                if decide_each {
                    c.follow(Change::Committed(&decided(index + 1, index)), now);
                }
            }
            round(&mut cs, now * 2, &[(1, 3), (2, 3)]);
            for c in &mut cs[..2] {
                c.forget_through(now);
            }
        }
        let at = 2 * n * MS;
        for c in &mut cs[..2] {
            c.forget_through(at - 1);
            assert_eq!(c.settled.len(), SETTLED);
        }
        assert!(cs[0].known().len() < 50);
        round(&mut cs, at, &[]);
        assert!(cs[2].in_doubt(0, at));
        assert!(told(&mut cs[0], 3, at + PERIOD).is_some());
        assert_eq!(told(&mut cs[0], 2, at + 2 * PERIOD), None);
    }
}

// 2 installs a snapshot through entry 9, or restarts on one. 3 stored 9 in
// time, but 2 does not know its commit yet: 3 lags one report, or 2 has not
// heard it since the restart. 3 holds what 2 cannot list, so it commits.
#[test]
fn a_voter_that_stores_what_a_peer_left_out_commits() {
    for restart in [false, true] {
        let (at, nine) = (START + A, id(1, 9));
        let mut cs = mesh(3);
        staggered(&mut cs, [0; 3], at - 60 * MS, at - 32 * MS, &[]);
        for c in &mut cs {
            c.follow(Change::Stored(&command(9, at)), at - 31 * MS);
        }
        for c in &mut cs[..2] {
            c.follow(Change::Committed(&command(9, at)), at - 30_500_000);
        }
        if restart {
            cs[1] = restarted(&cs[1]);
            cs[1].set_config(config(&[&[1, 2, 3]]), &[]);
            cs[1].follow(Change::Saved(nine), at - 30 * MS);
        } else {
            cs[1].follow(Change::Installed(nine), at - 30 * MS);
        }
        // 2 hears nothing from 3, so it tells it so to the end.
        let deaf = [(3, 2)];
        staggered(&mut cs, [0; 3], at - 30 * MS, at - 26 * MS, &deaf);
        cs[2].follow(Change::Committed(&command(9, at)), at - 25_500_000);
        let done = decide(&mut cs, [0; 3], (at, 20 * MS), at - 24 * MS, |_| {
            deaf.to_vec()
        });
        assert_eq!(told(&mut cs[1], 3, at + 62 * MS), Some(nine));
        assert_eq!(done[2], Some(Decision::Committed), "{restart}: {done:?}");
    }
}

// 3 took over the log of a set that applied more entries than a report
// lists, and its peers cannot reach it yet: it lists them the whole log.
// They hold every entry it left out, so they commit without its word. One
// whose log lacks the last entry withholds.
#[test]
fn a_full_listing_of_entries_the_log_holds_degrades_no_tick() {
    let n = crate::report::LISTED as u64 + 6;
    for lacks in [false, true] {
        let at = START + n * 20 * MS + A;
        let mut cs = mesh(3);
        for i in 1..=n {
            let now = START + i * 20 * MS;
            let applies = now + 60 * MS;
            for (v, c) in cs.iter_mut().enumerate() {
                if !(lacks && v == 1 && i == n) {
                    c.follow(Change::Stored(&command(i, applies)), now);
                    c.follow(Change::Committed(&command(i, applies)), now);
                }
            }
        }
        staggered(&mut cs, [0; 3], at - 60 * MS, at - 16 * MS, &TO_3);
        let done = decide(&mut cs, [0; 3], (at, 20 * MS), at - 16 * MS, |_| {
            TO_3.to_vec()
        });
        assert_eq!(done[0], Some(Decision::Committed), "{lacks}");
        let second = match lacks {
            true => Decision::Withheld,
            false => Decision::Committed,
        };
        assert_eq!(done[1], Some(second), "{lacks}");
    }
}

// The mark on entry 9 of leader 1 counts until the log holds that very
// entry: not one it lost to a truncation, nor another leader's at its index
// or past it. So does the last entry left out of a full listing.
#[test]
fn a_mark_counts_until_the_log_holds_its_entry() {
    let degraded = |log: &dyn Fn(&mut Contact)| {
        let [through, min] = [false, true].map(|full| {
            let mut c = mesh(3).remove(0);
            log(&mut c);
            let mut r = report(2, 1, &[], None);
            match full {
                true => r.unlisted_min = Some((A, id(1, 9))),
                false => r.unlisted_through = Some(id(1, 9)),
            }
            c.fold(&r, A, A);
            c.in_doubt(A, A)
        });
        assert_eq!(through, min);
        through
    };
    fn entry(term: u64, index: u64) -> openraft::Entry<crate::TypeConfig> {
        openraft::Entry {
            log_id: id(term, index),
            payload: EntryPayload::Blank,
        }
    }
    let store = |c: &mut Contact, ids: &[(u64, u64)]| {
        for &(term, index) in ids {
            c.follow(Change::Stored(&entry(term, index)), 0);
        }
    };
    assert!(degraded(&|_| ()));
    assert!(degraded(&|c| store(c, &[(1, 7), (1, 8)])));
    assert!(!degraded(&|c| store(c, &[(1, 8), (1, 9)])));
    assert!(!degraded(&|c| store(c, &[(1, 9), (2, 10)])));
    assert!(degraded(&|c| store(c, &[(1, 8), (2, 9), (2, 10)])));
    for from in [8, 9] {
        assert!(degraded(&|c| {
            store(c, &[(1, 7), (1, 8), (1, 9), (2, 10)]);
            c.follow(Change::Truncated(from), 0);
            store(c, &[(3, from), (3, from + 1)]);
        }));
    }
    assert!(!degraded(&|c| {
        store(c, &[(1, 9), (2, 10), (2, 11)]);
        c.follow(Change::Truncated(10), 0);
    }));
    assert!(degraded(&|c| c.follow(Change::Installed(id(1, 8)), 0)));
    assert!(!degraded(&|c| c.follow(Change::Installed(id(2, 12)), 0)));
    assert!(!degraded(&|c| {
        c.follow(Change::Saved(id(1, 8)), 0);
        c.follow(Change::Restored(&entry(1, 9)), 0);
    }));
}

// Entry 9 reached 3 past its apply deadline. 3 stores what 2 left out, but
// read its ticks without it: it holds 9 unresolved and withholds.
#[test]
fn an_entry_left_out_and_stored_late_still_degrades() {
    let mut c = mesh(3).remove(0);
    c.follow(Change::Stored(&command(9, A)), DEADLINE);
    let mut r = report(2, 1, &[], None);
    r.unlisted_through = Some(id(1, 9));
    c.fold(&r, DEADLINE, DEADLINE);
    assert!(c.in_doubt(A, A));
    assert!(!c.in_doubt(A - 1, A));
}

/// Entry 10 drops the command of entry 9.
fn dropped() -> openraft::Entry<crate::TypeConfig> {
    use crate::entry::{Verdict, Void};
    with_verdicts(10, 9, vec![Verdict::Void(Void::Late)])
}

// The reducer read the ticks up to A without 9, and a voter that lacks the
// decision may commit them with it. The first tick read after the decision
// committed is clean again.
#[test]
fn an_entry_taken_back_degrades_the_ticks_read_before_the_decision() {
    let now = A - 10 * MS;
    let mut c = Contact::new(1, Role::Engine, T);
    c.committed(id(1, 9), now, None, now);
    assert!(c.in_doubt(now, now));
    c.follow(Change::Stored(&dropped()), now);
    c.follow(Change::Committed(&dropped()), now);
    let read = now + T.guard();
    for t in [now, read] {
        assert!(c.in_doubt(t, now));
    }
    assert!(!c.in_doubt(read + 1, now));
    assert!(c.unresolved_here().next().is_none(), "decided");
}

// This voter applied 9 in time. From when it stores the decision that drops
// 9 until that commits or is overwritten, no tick of it is clean.
#[test]
fn a_stored_decision_against_an_applied_entry_degrades_every_tick() {
    use crate::entry::{Verdict, Void};
    let mut c = Contact::new(1, Role::Engine, T);
    c.committed(id(1, 9), A, None, 0);
    c.follow(Change::Stored(&with_verdicts(10, 9, vec![])), 0);
    assert!(!c.in_doubt(A, 0), "nothing taken back");
    c.follow(Change::Truncated(10), 0);
    c.follow(Change::Stored(&dropped()), 0);
    assert!(c.in_doubt(A, 0));
    c.follow(Change::Truncated(10), 0);
    assert!(!c.in_doubt(A, 0));
    // Of two stored, the earlier one stays in the log.
    c.follow(Change::Stored(&dropped()), 0);
    let later = with_verdicts(11, 8, vec![Verdict::Void(Void::Late)]);
    c.follow(Change::Stored(&later), 0);
    c.follow(Change::Truncated(11), 0);
    assert!(c.in_doubt(A, 0));
}

// 1 stores the decision that drops 9, 2 restarted on it, and 3, which applied
// 9, lacks it.
// 3 hears of it from their reports and commits nothing until its log holds it.
#[test]
fn a_voter_is_told_of_a_decision_that_takes_an_entry_back() {
    let (at, nine) = (START + A, id(1, 9));
    let mut cs = mesh(3);
    staggered(&mut cs, [0; 3], at - 60 * MS, at - 50 * MS, &[]);
    for c in &mut cs {
        c.committed(nine, at, None, at - 50 * MS);
    }
    staggered(&mut cs, [0; 3], at - 50 * MS, at - 40 * MS, &[]);
    assert!(!cs[2].in_doubt(at, at - 40 * MS));
    cs[0].follow(Change::Stored(&dropped()), at - 40 * MS);
    cs[1].follow(Change::Restored(&dropped()), at - 40 * MS);
    staggered(&mut cs, [0; 3], at - 40 * MS, at - 38 * MS, &[(1, 3)]);
    assert!(cs[2].in_doubt(at, at - 38 * MS), "2 says so");
    staggered(&mut cs, [0; 3], at - 40 * MS, at - 30 * MS, &[]);
    assert!(cs[2].in_doubt(at, at - 30 * MS));
}

// A flow stands when its decision is empty, and the reducer read ticks
// without it up to its commit: those stay in doubt.
#[test]
fn a_flow_that_stands_degrades_the_ticks_read_without_it() {
    use crate::entry::{Body, Entry};
    let flow = |index, apply_ns| {
        let flow = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::InputFlow {
                input: 0,
                digest: 7,
                definition: None,
                apply_ns,
            },
        };
        openraft::Entry {
            log_id: id(1, index),
            payload: openraft::EntryPayload::Normal(flow.encode().unwrap()),
        }
    };
    let entry = flow(9, A);
    let now = A - 10 * MS;
    let mut c = Contact::new(1, Role::Engine, T);
    c.follow(Change::Stored(&entry), now);
    c.follow(Change::Committed(&entry), now);
    assert!(c.in_doubt(A, now));
    let later = A + 5 * MS;
    c.follow(Change::Committed(&with_verdicts(10, 9, vec![])), later);
    assert!(c.in_doubt(now + T.guard(), later));
    assert!(!c.in_doubt(now + T.guard() + 1, later));
    // Much later another one: the ticks before its apply point are clean.
    let at = A + 10 * EARLIER;
    c.follow(Change::Stored(&flow(11, at)), at);
    c.follow(Change::Committed(&flow(11, at)), at);
    assert!(c.in_doubt(at, at) && !c.in_doubt(at - 1, at));
}

// Entry 9 holds two commands. A fault's Void takes one, and the decision lets
// the other stand: the ticks read before still lack the first. Without the
// Void they lack nothing a voter not diverged has.
#[test]
fn an_entry_a_fault_took_one_command_of_degrades_the_ticks_read_before() {
    use crate::entry::Verdict;
    let now = A - 10 * MS;
    for void in [true, false] {
        let mut c = Contact::new(1, Role::Engine, T);
        c.committed(id(1, 9), now, None, now);
        assert!(c.in_doubt(now, now));
        if void {
            c.follow(Change::Committed(&voided(now)), now);
        }
        let stand = with_verdicts(11, 9, vec![Verdict::Stands; 2]);
        c.follow(Change::Committed(&stand), now);
        assert_eq!(c.in_doubt(now, now), void);
        assert!(!c.in_doubt(now + T.guard() + 1, now));
    }
}

/// A fault's Void of the first command of entry 9, which applies at `at`.
fn voided(at: u64) -> openraft::Entry<crate::TypeConfig> {
    use crate::entry::{Body, Entry};
    let void = Entry {
        e_ns: 0,
        floor_ns: 0,
        body: Body::FaultVerdict {
            slot: (at, 9, 0),
            void: Some((crate::decide::Stage::Reduce, A + 500 * MS)),
        },
    };
    openraft::Entry {
        log_id: id(1, 10),
        payload: openraft::EntryPayload::Normal(void.encode().unwrap()),
    }
}

// This voter held 9 in time, or took a snapshot that holds it pending, and its
// reducer is late: it reads the ticks from A on once a decision or a fault's
// Void took 9 back, and others committed them with it.
#[test]
fn a_command_taken_back_before_it_was_read_degrades_the_ticks_read_late() {
    let now = A - 10 * MS;
    let last = now + T.guard();
    for by in [dropped(), voided(A)] {
        for snapshot in [false, true] {
            let mut c = Contact::new(1, Role::Engine, T);
            c.committed(id(1, 9), A, None, 0);
            if snapshot {
                c.follow(Change::Installed(id(1, 9)), 0);
            }
            assert!(!c.in_doubt(last, now));
            c.follow(Change::Committed(&by), now);
            assert!(c.in_doubt(last, now) && !c.in_doubt(last + 1, now));
        }
    }
    let mut c = Contact::new(1, Role::Engine, T);
    c.committed(id(1, 9), A, None, 0);
    c.follow(Change::Committed(&with_verdicts(10, 9, vec![])), now);
    assert!(!c.in_doubt(A, now), "nothing taken back");
}

// The reducer read a tick, then the clock stepped back by less than is noted:
// the tick lies past the apply guard now, and still lacks what the decision
// took back or the snapshot brought.
#[test]
fn a_tick_read_before_the_clock_stepped_back_counts_as_read() {
    let now = A - 10 * MS;
    let read = now + T.guard() + MS;
    let mut c = Contact::new(1, Role::Engine, T);
    c.committed(id(1, 9), now, None, now);
    c.read(read);
    c.follow(Change::Committed(&dropped()), now);
    assert!(c.in_doubt(read, now) && !c.in_doubt(read + 1, now));
    let mut c = Contact::new(1, Role::Engine, T);
    c.read(read);
    c.follow(Change::Installed(id(1, 9)), now);
    assert!(c.outdated(read) && !c.outdated(read + 1));
}
