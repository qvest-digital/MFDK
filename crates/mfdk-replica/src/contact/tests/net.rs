//! Voters that decide one tick with chosen clocks, lost reports and log
//! changes.

use std::vec::Vec;

use openraft::Membership;

use super::late_change::commits;
use super::*;
use crate::withhold::{Computed, Decision, step};
use crate::{Member, TypeConfig};

pub(super) const E: u64 = START + 200 * MS;
pub(super) const LAST: Tick = ending(E);
pub(super) const C3: &[NodeId] = &[1, 2, 3];
pub(super) const C5: &[NodeId] = &[1, 2, 3, 4, 5];

pub(super) const fn ending(end: u64) -> Tick {
    Tick {
        output: 0,
        index: 7,
        start: end - 20 * MS,
        end,
        due: end + 10 * MS,
    }
}

/// The entry at `index` with the voter sets `sets`.
pub(super) fn member(
    index: u64,
    sets: &[&[NodeId]],
    learners: &[NodeId],
) -> openraft::Entry<TypeConfig> {
    let voters = sets.iter().map(|s| s.iter().copied().collect()).collect();
    let nodes: std::collections::BTreeMap<_, _> = (sets.iter().copied().flatten())
        .chain(learners)
        .map(|&v| (v, Member::default()))
        .collect();
    openraft::Entry {
        log_id: id(1, index),
        payload: EntryPayload::Membership(Membership::new(voters, nodes)),
    }
}

/// Voters by index, voter i + 1 at i, each with a clock offset in ns.
/// Voter `x` computed the tick clean, the others hold it with digest 7.
pub(super) struct Net {
    pub(super) cs: Vec<Contact>,
    pub(super) off: Vec<i64>,
    pub(super) down: Vec<bool>,
    pub(super) done: Vec<Option<Decision>>,
    pub(super) x: usize,
}

impl Net {
    /// `n` voters whose logs hold the voter set `voters` at index 1, the
    /// others its learners.
    pub(super) fn new(n: u64, voters: &[NodeId], x: usize) -> Net {
        let learners: Vec<_> = (1..=n).filter(|v| !voters.contains(v)).collect();
        let first = member(1, &[voters], &learners);
        let core = |v| {
            let mut c = Contact::new(v, Role::Engine, T);
            c.follow(Change::Stored(&first), 0);
            c.follow(Change::Committed(&first), 0);
            c
        };
        let len = n as usize;
        Net {
            cs: (1..=n).map(core).collect(),
            off: vec![0; len],
            down: vec![false; len],
            done: vec![None; len],
            x,
        }
    }

    pub(super) fn clock(&self, i: usize, t: u64) -> u64 {
        t.checked_add_signed(self.off[i]).unwrap()
    }

    /// The logs of `who` store `entry` at `t`, and commit it if `committed`.
    pub(super) fn log(
        &mut self,
        who: &[usize],
        entry: &openraft::Entry<TypeConfig>,
        committed: bool,
        t: u64,
    ) {
        for &i in who {
            let now = self.clock(i, t);
            self.cs[i].follow(Change::Stored(entry), now);
            if committed {
                self.cs[i].follow(Change::Committed(entry), now);
            }
        }
    }

    /// One period at `t`: a report arrives 0.1 ms later unless `cut`.
    pub(super) fn round(&mut self, t: u64, cut: impl Fn(usize, usize) -> bool) {
        let mut sent = Vec::new();
        for i in (0..self.cs.len()).filter(|&i| !self.down[i]) {
            let now = self.clock(i, t);
            self.cs[i].period(now, |to, r| sent.push((i, to as usize - 1, r.clone())));
        }
        for (from, to, r) in sent {
            if to < self.cs.len() && !self.down[to] && !cut(from, to) {
                let at = self.clock(to, t + MS / 10);
                self.cs[to].fold(&r, at, at);
            }
        }
    }

    pub(super) fn computed(&self, i: usize, tick: Tick, now: u64) -> Computed {
        Computed {
            digest: if i == self.x { 0 } else { 7 },
            rank: i as u8,
            ..super::late_change::computed(&self.cs[i], tick, now)
        }
    }

    /// Lets voter `i` decide `tick` at `t`.
    pub(super) fn decide(&mut self, i: usize, tick: Tick, t: u64) {
        let now = self.clock(i, t);
        if self.done[i].is_none() && !self.down[i] {
            let c = self.computed(i, tick, now);
            self.done[i] = step(&mut self.cs[i], &c, now);
        }
    }

    /// Runs up to 60 ms past the tick's end: every period first `at`
    /// changes something, then the reports not `cut` cross, then each voter
    /// decides the tick from `turn` on.
    pub(super) fn run(
        &mut self,
        mut at: impl FnMut(&mut Net, i64, u64),
        cut: impl Fn(usize, usize, i64) -> bool,
        turn: impl Fn(usize) -> i64,
    ) {
        for t in (START..E + 60 * MS).step_by(PERIOD as usize) {
            let ms = (t as i64 - E as i64) / MS as i64;
            at(self, ms, t);
            self.round(t, |from, to| cut(from, to, ms));
            for i in (0..self.cs.len()).filter(|&i| ms >= turn(i)) {
                self.decide(i, LAST, t + MS);
            }
        }
    }

    /// Asserts that exactly `who` committed the tick.
    pub(super) fn committed(&self, who: &[usize]) {
        let did: Vec<_> = (0..self.cs.len())
            .filter(|&i| commits(&self.done[i]))
            .collect();
        assert_eq!(did, who, "{:?}", self.done);
    }
}
