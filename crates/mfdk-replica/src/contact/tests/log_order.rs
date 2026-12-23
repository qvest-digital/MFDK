//! An entry whose place in time differs from its place in the log. The
//! contact cores run beside the command timelines, so what a tick holds is
//! what its engine reduced: no two engines commit it with different content.

use std::collections::BTreeMap;
use std::vec::Vec;

use super::late_change::{commits, computed, w};
use super::net::*;
use super::*;
use crate::TypeConfig;
use crate::entry::{Body, Entry};
use crate::state::State;
use crate::timeline::{Commands, Reduced};
use crate::withhold::step;

const NAME: &str = "cut";

fn entry(index: u64, body: Body) -> openraft::Entry<TypeConfig> {
    let entry = Entry {
        e_ns: START,
        floor_ns: START,
        body,
    };
    openraft::Entry {
        log_id: id(1, index),
        payload: EntryPayload::Normal(entry.encode().unwrap()),
    }
}

/// Three engines with a timeline each, on ticks of `tau` ns from [`START`].
struct Lanes {
    net: Net,
    commands: Vec<Commands>,
    tau: u64,
    /// The next tick each reads and decides.
    next: Vec<(u64, u64)>,
    /// The commands each took so far, and by the end of each tick it read.
    taken: Vec<Vec<u64>>,
    reads: Vec<BTreeMap<u64, Vec<u64>>>,
    /// What each committed, by tick.
    committed: Vec<BTreeMap<u64, Vec<u64>>>,
}

impl Lanes {
    fn new(from: Timing, tau: u64, off: [i64; 3]) -> Lanes {
        let mut net = Net::new(3, C3, 0);
        net.off = off.to_vec();
        let first = 100 * MS / tau;
        let mut lanes = Lanes {
            net,
            commands: (0..3)
                .map(|_| {
                    let known = BTreeMap::from([(NAME.to_owned(), [0; 32])]);
                    Commands::new(known, [0; 32], Default::default())
                })
                .collect(),
            tau,
            next: vec![(first, first); 3],
            taken: vec![vec![]; 3],
            reads: vec![BTreeMap::new(); 3],
            committed: vec![BTreeMap::new(); 3],
        };
        let enable = Body::EnableCommands(vec![(NAME.to_owned(), [0; 32])]);
        lanes.commit(C3, &entry(2, enable), START - 200 * MS);
        lanes.commit(C3, &change(3, from, START), START - 200 * MS);
        lanes
    }

    /// The logs of voters `who` commit `entry` at `t`.
    fn commit(&mut self, who: &[NodeId], entry: &openraft::Entry<TypeConfig>, t: u64) {
        let EntryPayload::Normal(body) = &entry.payload else {
            unreachable!()
        };
        for i in who.iter().map(|v| *v as usize - 1) {
            self.net.log(&[i], entry, true, t);
            self.commands[i].apply(entry.log_id, Some(body)).unwrap();
        }
    }

    /// Voter `i` reads each tick from its guard ahead of its start on, as
    /// the reducer does, and decides each from its due time on.
    fn turn(&mut self, i: usize, t: u64) {
        let now = self.net.clock(i, t);
        let (c, at) = (&mut self.net.cs[i], |k| START + k * self.tau);
        let (read, decide) = &mut self.next[i];
        while now >= at(*read) - c.timing(at(*read)).guard() {
            let entries = c.read(at(*read));
            let taken = &mut self.taken[i];
            self.commands[i].advance(
                at(*read),
                |index| entries.holds_back(index),
                |due| {
                    taken.extend(due.iter().map(|(slot, _)| slot.1));
                    Reduced::default()
                },
            );
            self.reads[i].insert(*read, taken.clone());
            *read += 1;
        }
        while now >= at(*decide + 1) + 10 * MS {
            let tick = Tick {
                output: 0,
                index: *decide,
                start: at(*decide),
                end: at(*decide + 1),
                due: at(*decide + 1) + 10 * MS,
            };
            let computed = computed(c, tick, now);
            let Some(decision) = step(c, &computed, now) else {
                return;
            };
            if commits(&Some(decision)) {
                self.committed[i].insert(*decide, self.reads[i][decide].clone());
            }
            *decide += 1;
        }
    }

    /// Runs to `until` in steps of 0.1 ms: `at` changes something, then
    /// the reports of a period cross unless they are to or from a voter
    /// `cut`, then every voter reads and decides.
    fn run(
        &mut self,
        until: u64,
        mut at: impl FnMut(&mut Lanes, u64),
        cut: impl Fn(NodeId, u64) -> bool,
    ) {
        for t in (START - 100 * MS..until).step_by(MS as usize / 10) {
            at(self, t);
            if t.is_multiple_of(PERIOD) {
                let cut = |i: usize| cut(i as NodeId + 1, t);
                self.net.round(t, |from, to| cut(from) || cut(to));
            }
            (0..3).for_each(|i| self.turn(i, t));
        }
    }

    /// The ticks two voters committed with different content.
    fn splits(&self) -> Vec<u64> {
        let differ = |k: &u64| {
            let mut by = self.committed.iter().filter_map(|c| c.get(k));
            let first = by.next();
            by.any(|c| Some(c) != first)
        };
        let last = self.next.iter().map(|n| n.1).max().unwrap();
        (0..last).filter(differ).collect()
    }
}

fn change(index: u64, timing: Timing, apply_ns: u64) -> openraft::Entry<TypeConfig> {
    entry(index, Body::Timing { timing, apply_ns })
}

// w rises, and entry 6, logged after the raise, applies one tick before it.
// 2's clock is 11 ms behind 3's. 3 is cut from the reports and the log just
// before 6 is stored. It withholds the ticks before the raise, whose fence
// it does not pass by the narrow w, and entry 5 names it the baseline from
// the raise on: it passes the fence of that tick by the wide w and commits
// it. 2 commits 6 just ahead of its deadline under the narrow w. Judged by
// that alone, 2 would commit the tick with 6 and 3 without.
#[test]
fn an_entry_logged_after_a_raise_and_applying_before_it_splits_no_tick() {
    for (to, tau) in [(25, 1), (25, 5), (60, 20)] {
        let tau = tau * MS;
        let raise = START + 200 * MS;
        let apply = raise - tau;
        let mut lanes = Lanes::new(T, tau, [0, -5_500_000, 5_500_000]);
        let named = Body::Baseline {
            order: vec![3, 1, 2],
            key: Default::default(),
            versions: Default::default(),
            apply_ns: raise,
        };
        let six = stored_entry(id(1, 6), START, apply);
        let known = apply - T.guard() + 5_400_000;
        let at = |lanes: &mut Lanes, t| match t {
            START => {
                lanes.commit(C3, &change(4, w(to), raise), t);
                lanes.commit(C3, &entry(5, named.clone()), t);
            }
            _ if t == known => lanes.commit(&[1, 2], &six, t),
            _ => {}
        };
        lanes.run(raise + tau + 40 * MS, at, |v, t| v == 3 && t >= known);
        assert_eq!(lanes.splits(), [0; 0], "w {to}, ticks of {tau} ns");
        let tick = 200 * MS / tau;
        assert!(lanes.committed[2].contains_key(&tick), "3 passed the fence");
        assert!(!lanes.committed[1].contains_key(&tick), "2 holds 6 late");
        assert!(
            lanes.committed[1].contains_key(&(tick - 2)),
            "2 commits up to 6"
        );
    }
}

// A snapshot holds the raise at 200 ms, which the log above it never shows.
// An entry logged after the snapshot that applies at 100 ms is judged by it.
#[test]
fn an_entry_above_a_snapshot_is_judged_by_a_later_raise_the_snapshot_holds() {
    for (now, held_as) in [(76 * MS - 1, Held::InTime), (76 * MS, Held::Unresolved)] {
        let mut c = Contact::new(1, Role::Engine, T);
        c.installed(id(1, 7), MS);
        c.restore(&crate::observe::Observed {
            timing: vec![(2 * A, w(12))],
            ..Default::default()
        });
        let entry = id(1, 8);
        c.committed(entry, A, None, now);
        assert_eq!(held(&c, entry), Some(held_as), "{now}");
    }
}

// w rises at 200 ms. An entry at 100 ms logged before the raise keeps the
// narrow deadline, 80 ms; one logged after it is held by the wide one, 76
// ms, whether the raise is settled or not.
#[test]
fn an_entry_logged_after_a_raise_is_judged_by_it_wherever_it_applies() {
    for settled in [true, false] {
        for (index, deadline) in [(6, 80 * MS), (8, 76 * MS)] {
            for (now, held_as) in [(deadline - 1, Held::InTime), (deadline, Held::Unresolved)] {
                let mut c = Contact::new(1, Role::Engine, T);
                let entry = id(1, index);
                if index < 7 {
                    c.stored(entry, A, None, MS);
                }
                c.stored(id(1, 7), 2 * A, Some(w(12)), MS);
                if settled {
                    c.committed(id(1, 7), 2 * A, Some(w(12)), MS);
                }
                c.committed(entry, A, None, now);
                assert_eq!(held(&c, entry), Some(held_as), "{index} {settled}");
            }
        }
    }
}

// 2 reads the tick at 200 ms at its deadline, 20 ms ahead. Then its clock
// steps back by 3 ms, no more than half of g, so no step is noted, and entry
// 4 commits with the deadline ahead on that clock again. 3, 3 ms behind
// from the start, takes 4 in and commits the tick with it: 2, which read it
// without, withholds it.
#[test]
fn an_entry_that_commits_after_its_tick_was_read_is_not_in_time() {
    let tau = 20 * MS;
    let apply = START + 200 * MS;
    let mut lanes = Lanes::new(T, tau, [0, 0, -3_000_000]);
    let four = stored_entry(id(1, 4), START, apply);
    let read = apply - T.guard();
    let at = |lanes: &mut Lanes, t| {
        if t == read + MS / 10 {
            lanes.net.off[1] = -3_000_000;
        }
        if t == read + MS {
            lanes.commit(C3, &four, t);
        }
    };
    lanes.run(apply + tau + 40 * MS, at, |_, _| false);
    assert_eq!(lanes.splits(), [0; 0]);
    let committed = |i: usize| lanes.committed[i].get(&10);
    assert_eq!(committed(2), Some(&vec![4]));
    assert_eq!(committed(1), None);
}

// A start finds entry 5 in its log, applied before. A read before its commit
// is known takes nothing and is not noted, so the entry is still held in
// time once it commits; the next read takes it.
#[test]
fn a_read_while_a_restored_entry_awaits_its_commit_is_not_noted() {
    let mut c = Contact::new(1, Role::Engine, T);
    let e = stored_entry(id(1, 5), 0, 50 * MS);
    c.follow(Change::Restored(&e), 100 * MS);
    assert!(!c.read(120 * MS).noted);
    c.follow(Change::Committed(&e), 101 * MS);
    assert_eq!(held(&c, id(1, 5)), Some(Held::InTime));
    let entries = c.read(121 * MS);
    assert!(entries.noted && !entries.holds_back(5));
}
