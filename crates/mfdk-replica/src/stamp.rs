//! The leader's stamp: the stamping floor P, the adaptive apply lead L,
//! and each command's apply point.
//!
//! ```text
//! E  the most advanced processed end of a counted engine (Contact::estimate)
//! P  = max(ceil_ref(E) + L, every floor recorded in the log or reported)
//! A  = quantise(P + L_build), or quantise(requested) when not below it
//! ```
//!
//! Apply points lie on the grid of the reference rate. Every conversion
//! between times and indices is libmxl's, through [`IndexMath`]: a number
//! of whole ticks covering a duration is the first index at or after that
//! duration from the epoch.

use std::collections::BTreeMap;

use mfdk_time::{IndexMath, Rate};

use crate::NodeId;
use crate::entry::{Stamp, When};

/// S*: the slack the lead keeps at its 0.01 % quantile, in ns.
pub const TARGET_SLACK: i64 = 2_000_000;

/// The least lead cap, in ns.
pub const CAP_MIN: u64 = 50_000_000;

/// The lead a decision or a command stamped while the lead is capped may
/// take on top, in ns, in whole ticks.
pub const EXTRA_LEAD: u64 = 64_000_000;

const QUANTILE_PPM: u64 = 100;
const BUCKET: i64 = 50_000;
const MINUTE: u64 = 60_000_000_000;
/// The slack history the lead reads, and how long it must allow a lower
/// lead before it falls.
const HISTORY: u64 = 10 * MINUTE;

/// The time `ticks` ticks of `rate` take from the epoch.
fn ns(math: &impl IndexMath, rate: Rate, ticks: u64) -> u64 {
    math.time_of(rate, ticks)
}

/// The whole ticks of `rate` that cover `ns`.
fn ticks(math: &impl IndexMath, rate: Rate, ns: u64) -> u64 {
    math.first_index_from(rate, ns)
}

/// `t` moved to the first instant of the grid of `rate` at or after it.
pub fn quantise(math: &impl IndexMath, rate: Rate, t: u64) -> u64 {
    math.time_of(rate, math.first_index_from(rate, t))
}

/// The first tick of `block` indices at `rate` whose start, the time of
/// its first index, is at or after `at`: where a lane built at the apply
/// point `at` starts, the same on every replica.
pub fn start_tick(math: &impl IndexMath, rate: Rate, block: u64, at: u64) -> u64 {
    math.first_index_from(rate, at).div_ceil(block)
}

/// The adaptive apply lead, in whole ticks of the reference rate.
///
/// It rises at once to keep the 0.01 % quantile of the slack replicas
/// report at or above [`TARGET_SLACK`], up to its cap, and falls by one
/// tick a minute once one tick less would have done so for ten minutes.
/// Each slack sample counts less the lead its entry was stamped with, so a
/// rise does not count the samples before it twice.
pub struct Lead {
    rate: Rate,
    ticks: u64,
    min: u64,
    cap: u64,
    extra: u64,
    /// Per minute, slack less the lead used, by bucket: count and the
    /// replica that reported the last sample there.
    window: BTreeMap<u64, BTreeMap<i64, (u64, NodeId)>>,
    /// The lead of each entry stamped in this term, and when.
    stamped: BTreeMap<u64, (u64, u64)>,
    capped: Option<NodeId>,
    lower_since: Option<u64>,
    fell_at: u64,
}

impl Lead {
    /// The first instant of the reference grid after `t`.
    pub fn after(&self, math: &impl IndexMath, t: u64) -> u64 {
        ns(math, self.rate, ticks(math, self.rate, t + 1))
    }

    /// The lead of a set whose `lead_min`, `c + w + 2g + M`, is given in
    /// ns: at least that, capped at `max(50 ms, lead_min + tau)` and at
    /// least two ticks.
    pub fn new(math: &impl IndexMath, rate: Rate, lead_min: u64) -> Lead {
        let mut lead = Lead {
            rate,
            ticks: 0,
            min: 0,
            cap: 0,
            extra: ticks(math, rate, EXTRA_LEAD),
            window: BTreeMap::new(),
            stamped: BTreeMap::new(),
            capped: None,
            lower_since: None,
            fell_at: 0,
        };
        lead.least(math, lead_min);
        lead
    }

    /// Sets the least lead to `lead_min` in ns, and the cap with it. The
    /// lead rises to it at once and falls towards a lower one a tick a
    /// minute, as it does from its slack.
    pub fn least(&mut self, math: &impl IndexMath, lead_min: u64) {
        self.min = ticks(math, self.rate, lead_min);
        self.cap = ticks(math, self.rate, CAP_MIN).max(self.min + 1).max(2);
        self.ticks = self.ticks.max(self.min).min(self.cap);
    }

    /// The lead in whole ticks.
    pub fn ticks(&self) -> u64 {
        self.ticks
    }

    /// The lead in ns.
    pub fn ns(&self, math: &impl IndexMath) -> u64 {
        ns(math, self.rate, self.ticks)
    }

    /// The replica whose slack holds the lead at its cap, if it is there.
    pub fn raised_by(&self) -> Option<NodeId> {
        self.capped
    }

    /// This leader stamped a command of the entry at log index `index`,
    /// with estimate `e` and build lead `build`, at `now`. Its slack counts
    /// less the lead it got beyond the build lead: from E on the grid to
    /// its apply point, extra lead included. That leaves what the slack
    /// would have been with no lead, so a sample from a command stamped at
    /// the cap with the extra lead still holds the lead at the cap.
    pub fn stamped(
        &mut self,
        math: &impl IndexMath,
        index: u64,
        e: u64,
        stamp: &Stamp,
        build: u64,
        now: u64,
    ) {
        let from = quantise(math, self.rate, e) + build;
        let lead = stamp.apply_at.saturating_sub(from);
        let first = self.stamped.entry(index).or_insert((lead, now));
        first.0 = first.0.min(lead);
    }

    /// Replica `from` reported the slack of the entry at `index`. Only the
    /// entries this leader stamped in its term count.
    pub fn record(
        &mut self,
        math: &impl IndexMath,
        from: NodeId,
        index: u64,
        slack: i64,
        now: u64,
    ) {
        let Some(&(lead, _)) = self.stamped.get(&index) else {
            return;
        };
        let bucket = (slack - lead as i64).div_euclid(BUCKET);
        let at = self.window.entry(now / MINUTE).or_default();
        let sample = at.entry(bucket).or_insert((0, from));
        *sample = (sample.0 + 1, from);
        let (needed, by) = self.needed(math);
        if needed > self.cap {
            self.ticks = self.cap;
            self.capped = by;
        } else if needed > self.ticks {
            self.ticks = needed;
        }
        if needed <= self.cap {
            self.capped = None;
        }
    }

    /// The ticks the window's 0.01 % quantile needs, and who reported it.
    fn needed(&self, math: &impl IndexMath) -> (u64, Option<NodeId>) {
        let mut merged: BTreeMap<i64, (u64, NodeId)> = BTreeMap::new();
        for minute in self.window.values() {
            for (&b, &(n, from)) in minute {
                let m = merged.entry(b).or_insert((0, from));
                *m = (m.0 + n, from);
            }
        }
        let count: u64 = merged.values().map(|(n, _)| n).sum();
        let rank = (count * QUANTILE_PPM).div_ceil(1_000_000).max(1);
        let mut seen = 0;
        for (b, (n, from)) in merged {
            seen += n;
            if seen >= rank {
                // The bucket's lower bound: its samples are at least this.
                let short = TARGET_SLACK - b * BUCKET;
                let needed = ticks(math, self.rate, short.max(0) as u64);
                return (needed.max(self.min), Some(from));
            }
        }
        (self.min, None)
    }

    /// Drops history older than ten minutes, clears the cap mark once the
    /// history left needs no more than the cap, and lets the lead fall by
    /// one tick a minute once one tick less has been enough for ten
    /// minutes.
    pub fn advance(&mut self, math: &impl IndexMath, now: u64) {
        let oldest = now.saturating_sub(HISTORY) / MINUTE;
        self.window = self.window.split_off(&oldest);
        let horizon = now.saturating_sub(HISTORY);
        self.stamped.retain(|_, (_, at)| *at >= horizon);
        let (needed, _) = self.needed(math);
        if needed <= self.cap {
            self.capped = None;
        }
        if self.ticks <= self.min || needed >= self.ticks {
            self.lower_since = None;
            return;
        }
        let since = *self.lower_since.get_or_insert(now);
        if now.saturating_sub(since) >= HISTORY && now.saturating_sub(self.fell_at) >= MINUTE {
            self.ticks -= 1;
            self.fell_at = now;
        }
    }

    /// A new term voids the slack history and the cap mark, and keeps the
    /// lead.
    pub fn new_term(&mut self) {
        self.window.clear();
        self.stamped.clear();
        self.capped = None;
        self.lower_since = None;
    }

    /// The stamping floor P for the estimate `e`: E on the grid plus the
    /// lead, never below `highest`, the highest floor this leader holds in
    /// its log, has reported or was reported.
    pub fn floor(&self, math: &impl IndexMath, e: u64, highest: u64) -> u64 {
        let at = math.first_index_from(self.rate, e) + self.ticks;
        ns(math, self.rate, at).max(highest)
    }

    /// The stamp of a command requested for `requested`, against the floor
    /// `floor` and with the build lead `build` for a warm command. A
    /// decision, and every command while the lead is capped, takes the
    /// extra lead on top. A request below the earliest instant gets it,
    /// with how late it is.
    pub fn stamp(
        &self,
        math: &impl IndexMath,
        floor: u64,
        build: u64,
        requested: When,
        decision: bool,
        term: u64,
    ) -> Stamp {
        let extra = if decision || self.capped.is_some() {
            ns(math, self.rate, self.extra)
        } else {
            0
        };
        let earliest = quantise(math, self.rate, floor + build + extra);
        let (apply_at, late_by) = match requested {
            When::Immediate => (earliest, 0),
            When::Absolute(t) => {
                let q = quantise(math, self.rate, t);
                if q >= earliest {
                    (q, 0)
                } else {
                    (earliest, earliest - t)
                }
            }
        };
        Stamp {
            apply_at,
            floor,
            lead: ns(math, self.rate, self.ticks) + build + extra,
            late_by,
            term,
        }
    }
}

#[cfg(test)]
mod tests {
    use mfdk_time::Harness;

    use super::*;

    const MS: u64 = 1_000_000;
    const T0: u64 = 1_798_761_600_000_000_000;

    fn rate(n: i64, d: i64) -> Rate {
        Rate::new(n, d).unwrap()
    }

    fn rates() -> [Rate; 5] {
        [
            rate(25, 1),
            rate(50, 1),
            rate(60000, 1001),
            rate(1000, 1),
            rate(48000, 256),
        ]
    }

    // An apply point on a tick's start starts that tick; one an instant
    // past it, the next. Video ticks are one grain, audio ticks a block.
    #[test]
    fn a_lane_starts_at_the_first_tick_starting_at_or_after_its_apply_point() {
        let audio = [(rate(48000, 1), 48), (rate(48000, 1), 1024)];
        for (r, block) in rates().map(|r| (r, 1)).into_iter().chain(audio) {
            let i = Harness.first_index_from(r, T0).div_ceil(block) + 3;
            let start = Harness.time_of(r, i * block);
            assert_eq!(start_tick(&Harness, r, block, start), i, "{r:?}/{block}");
            assert_eq!(
                start_tick(&Harness, r, block, start - 1),
                i,
                "{r:?}/{block}"
            );
            assert_eq!(
                start_tick(&Harness, r, block, start + 1),
                i + 1,
                "{r:?}/{block}"
            );
        }
    }

    // At 50 fps a least lead of 64 ms is four ticks under a cap of five;
    // lowered to 24 ms, the cap is the 50 ms floor of three ticks, and the
    // lead falls to it at once.
    #[test]
    fn the_least_lead_moves_the_lead_and_its_cap() {
        let r = rate(50, 1);
        let mut lead = Lead::new(&Harness, r, 24 * MS);
        assert_eq!(lead.ticks(), 2);
        lead.least(&Harness, 64 * MS);
        assert_eq!(lead.ticks(), 4);
        lead.least(&Harness, 24 * MS);
        assert_eq!(lead.ticks(), 3);
    }

    #[test]
    fn every_apply_point_lies_on_the_reference_grid_at_or_after_the_floor() {
        for r in rates() {
            let lead = Lead::new(&Harness, r, 30 * MS);
            for e in [T0, T0 + 1, T0 + 7_777_777, T0 + 16_683_333] {
                let floor = lead.floor(&Harness, e, 0);
                for when in [When::Immediate, When::Absolute(e + 400 * MS)] {
                    let s = lead.stamp(&Harness, floor, 0, when, false, 1);
                    let k = Harness.index_at(r, s.apply_at);
                    assert_eq!(Harness.time_of(r, k), s.apply_at, "{r:?} {e}");
                    assert!(s.apply_at >= floor);
                }
            }
        }
    }

    #[test]
    fn the_lead_is_whole_ticks_capped_at_50_ms_or_one_tick_over_its_minimum() {
        let at = |r, min| {
            let l = Lead::new(&Harness, r, min);
            (l.ticks, l.cap)
        };
        // 50p: 30 ms is 2 ticks, the cap 3 ticks (60 ms).
        assert_eq!(at(rate(50, 1), 30 * MS), (2, 3));
        // 25p: 30 ms is 1 tick, the cap 2 ticks (80 ms).
        assert_eq!(at(rate(25, 1), 30 * MS), (1, 2));
        // 1 ms audio blocks: 34 ms is 34 ticks, the cap 50.
        assert_eq!(at(rate(1000, 1), 34 * MS), (34, 50));
        // A minimum above 50 ms: one tick over it.
        assert_eq!(at(rate(1000, 1), 70 * MS), (70, 71));
    }

    #[test]
    fn the_floor_never_falls_below_one_recorded_or_reported() {
        let r = rate(50, 1);
        let lead = Lead::new(&Harness, r, 30 * MS);
        let floor = lead.floor(&Harness, T0, 0);
        assert_eq!(floor, T0 + 40 * MS);
        // A new leader whose E stepped back stamps at the highest floor.
        assert_eq!(lead.floor(&Harness, T0 - 100 * MS, floor), floor);
        let s = lead.stamp(&Harness, floor, 0, When::Immediate, false, 2);
        assert_eq!((s.apply_at, s.floor, s.term), (floor, floor, 2));
    }

    #[test]
    fn a_request_below_the_earliest_instant_takes_it_and_says_how_late() {
        let r = rate(50, 1);
        let lead = Lead::new(&Harness, r, 30 * MS);
        let floor = T0 + 40 * MS;
        let late = lead.stamp(&Harness, floor, 0, When::Absolute(T0 + 5 * MS), false, 1);
        assert_eq!((late.apply_at, late.late_by), (floor, 35 * MS));
        let ahead = lead.stamp(&Harness, floor, 0, When::Absolute(T0 + 301 * MS), false, 1);
        assert_eq!((ahead.apply_at, ahead.late_by), (T0 + 320 * MS, 0));
        // A warm command waits for the build lead; a decision takes 64 ms
        // more, four 50p ticks.
        let warm = lead.stamp(&Harness, floor, 25 * MS, When::Immediate, false, 1);
        assert_eq!(warm.apply_at, floor + 40 * MS);
        let decision = lead.stamp(&Harness, floor, 0, When::Immediate, true, 1);
        assert_eq!(decision.apply_at, floor + 80 * MS);
    }

    /// Stamps an immediate command at E = T0 into entry `index`.
    fn stamp_into(l: &mut Lead, index: u64, build: u64, now: u64) -> Stamp {
        let floor = l.floor(&Harness, T0, 0);
        let s = l.stamp(&Harness, floor, build, When::Immediate, false, 1);
        l.stamped(&Harness, index, T0, &s, build, now);
        s
    }

    /// A lead at 50p from 30 ms, with entry 1 stamped under 2 ticks.
    fn fifty() -> Lead {
        let mut l = Lead::new(&Harness, rate(50, 1), 30 * MS);
        assert_eq!(stamp_into(&mut l, 1, 0, 0).lead, 40 * MS);
        l
    }

    #[test]
    fn the_lead_rises_at_once_by_the_slack_short_of_the_target() {
        let mut l = fifty();
        // 1 ms of slack, 1 ms short: one tick more.
        l.record(&Harness, 3, 1, MS as i64, 0);
        assert_eq!((l.ticks(), l.raised_by()), (3, None));
        // An entry of another term counts for nothing.
        l.record(&Harness, 3, 9, -50 * MS as i64, 0);
        assert_eq!(l.ticks(), 3);
    }

    #[test]
    fn a_lead_held_at_its_cap_names_the_replica_that_holds_it_there() {
        let mut l = fifty();
        l.record(&Harness, 3, 1, -30 * MS as i64, 0);
        assert_eq!((l.ticks(), l.raised_by()), (3, Some(3)));
        // Capped, commands take the extra lead.
        let s = l.stamp(&Harness, T0, 0, When::Immediate, false, 1);
        assert_eq!(s.apply_at, T0 + 80 * MS);
        assert_eq!(l.floor(&Harness, T0, 0), T0 + 60 * MS);
        // The replica stays as slow: a command stamped at the cap with the
        // extra lead, 140 ms from E, has 70 ms more slack and keeps the
        // lead at the cap once the first sample left the window.
        let s = stamp_into(&mut l, 2, 0, 10 * MINUTE);
        assert_eq!(s.apply_at, T0 + 140 * MS);
        l.advance(&Harness, 11 * MINUTE);
        l.record(&Harness, 3, 2, 70 * MS as i64, 11 * MINUTE);
        assert_eq!((l.ticks(), l.raised_by()), (3, Some(3)));
        // A new term clears the mark and the history, and keeps the lead.
        l.new_term();
        assert_eq!((l.ticks(), l.raised_by()), (3, None));
    }

    #[test]
    fn the_cap_mark_clears_once_its_sample_leaves_the_window() {
        let mut l = fifty();
        l.record(&Harness, 3, 1, -30 * MS as i64, 0);
        l.advance(&Harness, 10 * MINUTE);
        assert_eq!(l.raised_by(), Some(3), "still in the window");
        l.advance(&Harness, 11 * MINUTE);
        assert_eq!(l.raised_by(), None);
        let s = l.stamp(&Harness, T0, 0, When::Immediate, false, 1);
        assert_eq!(s.apply_at, T0, "no extra lead once quiet");
    }

    #[test]
    fn the_lead_falls_one_tick_a_minute_after_ten_minutes_of_room() {
        let mut l = fifty();
        l.record(&Harness, 3, 1, MS as i64, 0);
        assert_eq!(l.ticks(), 3);
        // Past ten minutes the late sample leaves the window.
        let mut now = 0;
        while now <= 21 * MINUTE {
            l.advance(&Harness, now);
            now += MINUTE / 2;
        }
        assert_eq!(l.ticks(), 2, "back at its minimum, never below");
        let mut l = fifty();
        l.record(&Harness, 3, 1, MS as i64, 0);
        l.advance(&Harness, 11 * MINUTE);
        l.advance(&Harness, 15 * MINUTE);
        assert_eq!(l.ticks(), 3, "room for only four minutes");
        l.advance(&Harness, 5 * MINUTE);
        assert_eq!(l.ticks(), 3, "the clock stepped back");
    }
}
