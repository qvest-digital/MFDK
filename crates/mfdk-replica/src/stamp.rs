//! The leader's stamp: the stamping floor P, the adaptive apply lead L,
//! and each command's apply point.
//!
//! ```text
//! E  the most advanced processed end of a counted engine (Contact::estimate)
//! P  = max(quantise(E + L), every floor recorded in the log or reported)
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
/// take on top, in ns.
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

/// The adaptive apply lead, in ns: only the floor it leads to is moved to
/// the grid, so a command waits for the grid once.
///
/// It rises at once to keep the 0.01 % quantile of the slack replicas
/// report at or above [`TARGET_SLACK`], up to its cap, and falls by one
/// tick a minute, no further than that quantile allows, once a lower one
/// would have done so for ten minutes.
/// Each slack sample counts less the lead its entry was stamped with, so a
/// rise does not count the samples before it twice.
pub struct Lead {
    rate: Rate,
    /// One tick of `rate`.
    tau: u64,
    lead: u64,
    min: u64,
    cap: u64,
    /// Per minute, slack less the lead used, by bucket: count and the
    /// replica that reported the last sample there.
    window: BTreeMap<u64, BTreeMap<i64, (u64, NodeId)>>,
    /// The lead of each entry stamped in this term, and when.
    stamped: BTreeMap<u64, (u64, u64)>,
    capped: Option<NodeId>,
    /// The rises not taken yet, by the replica whose slack asked for them.
    raised: BTreeMap<NodeId, u64>,
    lower_since: Option<u64>,
    fell_at: u64,
}

/// The cap of the lead of a set whose least lead is `lead_min` and whose
/// tick is `tau`, in ns.
pub fn cap(lead_min: u64, tau: u64) -> u64 {
    CAP_MIN.max(lead_min + tau)
}

impl Lead {
    /// The first instant of the reference grid after `t`.
    pub fn after(&self, math: &impl IndexMath, t: u64) -> u64 {
        ns(math, self.rate, ticks(math, self.rate, t + 1))
    }

    /// The lead of a set whose `lead_min`, `c + w + 2g + M`, is given in
    /// ns: at least that, capped at `max(50 ms, lead_min + tau)`.
    pub fn new(math: &impl IndexMath, rate: Rate, lead_min: u64) -> Lead {
        let mut lead = Lead {
            rate,
            tau: ns(math, rate, 1),
            lead: 0,
            min: 0,
            cap: 0,
            window: BTreeMap::new(),
            stamped: BTreeMap::new(),
            capped: None,
            raised: BTreeMap::new(),
            lower_since: None,
            fell_at: 0,
        };
        lead.least(lead_min);
        lead
    }

    /// Sets the least lead to `lead_min` in ns, and the cap with it. The
    /// lead rises to it at once and falls towards a lower one a tick a
    /// minute, as it does from its slack.
    pub fn least(&mut self, lead_min: u64) {
        self.min = lead_min;
        self.cap = cap(lead_min, self.tau);
        self.lead = self.lead.max(self.min).min(self.cap);
    }

    /// The lead in ns.
    pub fn ns(&self) -> u64 {
        self.lead
    }

    /// How often the slack of each replica raised the lead since the last
    /// call.
    pub fn take_raises(&mut self) -> BTreeMap<NodeId, u64> {
        std::mem::take(&mut self.raised)
    }

    /// The replica whose slack holds the lead at its cap, if it is there.
    #[cfg(test)]
    pub(crate) fn raised_by(&self) -> Option<NodeId> {
        self.capped
    }

    /// This leader stamped a command of the entry at log index `index`,
    /// with estimate `e` and build lead `build`, at `now`. Its slack counts
    /// less the lead it got beyond the build lead: from E to its apply
    /// point, extra lead and the wait for the grid included. That leaves
    /// what the slack would have been with no lead, so a sample from a
    /// command stamped at the cap with the extra lead still holds the lead
    /// at the cap.
    pub fn stamped(&mut self, index: u64, e: u64, stamp: &Stamp, build: u64, now: u64) {
        let lead = stamp.apply_at.saturating_sub(e + build);
        let first = self.stamped.entry(index).or_insert((lead, now));
        first.0 = first.0.min(lead);
    }

    /// Replica `from` reported the slack of the entry at `index`. Only the
    /// entries this leader stamped in its term count.
    pub fn record(&mut self, from: NodeId, index: u64, slack: i64, now: u64) {
        let Some(&(lead, _)) = self.stamped.get(&index) else {
            return;
        };
        let bucket = (slack - lead as i64).div_euclid(BUCKET);
        let at = self.window.entry(now / MINUTE).or_default();
        let sample = at.entry(bucket).or_insert((0, from));
        *sample = (sample.0 + 1, from);
        let (needed, by) = self.needed();
        let lead = self.lead.max(needed).min(self.cap);
        if lead > self.lead {
            *self.raised.entry(by.unwrap_or(from)).or_default() += 1;
        }
        self.lead = lead;
        self.capped = by.filter(|_| needed > self.cap);
    }

    /// The lead the window's 0.01 % quantile needs, and who reported it.
    fn needed(&self) -> (u64, Option<NodeId>) {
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
                return (self.min.max(short.max(0) as u64), Some(from));
            }
        }
        (self.min, None)
    }

    /// Drops history older than ten minutes, clears the cap mark once the
    /// history left needs no more than the cap, and lets the lead fall by
    /// one tick a minute, or to what is needed, once less has been enough
    /// for ten minutes.
    pub fn advance(&mut self, now: u64) {
        let oldest = now.saturating_sub(HISTORY) / MINUTE;
        self.window = self.window.split_off(&oldest);
        let horizon = now.saturating_sub(HISTORY);
        self.stamped.retain(|_, (_, at)| *at >= horizon);
        let (needed, _) = self.needed();
        if needed <= self.cap {
            self.capped = None;
        }
        if needed >= self.lead {
            self.lower_since = None;
            return;
        }
        let since = *self.lower_since.get_or_insert(now);
        if now.saturating_sub(since) >= HISTORY && now.saturating_sub(self.fell_at) >= MINUTE {
            self.lead = needed.max(self.lead.saturating_sub(self.tau));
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

    /// The stamping floor P for the estimate `e`: E plus the lead, on the
    /// grid, never below `highest`, the highest floor this leader holds in
    /// its log, has reported or was reported.
    pub fn floor(&self, math: &impl IndexMath, e: u64, highest: u64) -> u64 {
        quantise(math, self.rate, e + self.lead).max(highest)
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
        let extra = match decision || self.capped.is_some() {
            true => EXTRA_LEAD,
            false => 0,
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
            lead: self.lead + build + extra,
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

    // One entry stored 60 ms late raises the lead to its cap, and it stays
    // there until the entry left the history and a lower lead would have
    // done for as long again.
    #[test]
    fn one_late_entry_holds_the_lead_at_its_cap_for_over_twenty_minutes() {
        let mut l = Lead::new(&Harness, rate(50, 1), 30 * MS);
        let on_time = |l: &mut Lead, index, now| {
            let stamp = l.stamp(
                &Harness,
                l.floor(&Harness, now, 0),
                0,
                When::Immediate,
                false,
                1,
            );
            l.stamped(index, now, &stamp, 0, now);
            // Stored 20 ms after its stamp, it has the rest as slack.
            (stamp.apply_at - now) as i64 - 20 * MS as i64
        };
        on_time(&mut l, 0, T0);
        l.record(2, 0, -60 * MS as i64, T0);
        let cap = l.cap;
        assert_eq!(l.ns(), cap);
        let mut fell = None;
        for s in 1..3_600 {
            let now = T0 + s * 1_000 * MS;
            let slack = on_time(&mut l, s, now);
            l.record(2, s, slack, now);
            l.advance(now);
            if l.ns() < cap && fell.is_none() {
                fell = Some(s / 60);
            }
        }
        assert_eq!(fell, Some(21), "minutes");
    }

    // At 50 fps a least lead of 64 ms has a cap of 84 ms; lowered to 24 ms,
    // the cap is 50 ms and the lead falls to it at once.
    #[test]
    fn the_least_lead_moves_the_lead_and_its_cap() {
        let mut lead = Lead::new(&Harness, rate(50, 1), 24 * MS);
        assert_eq!(lead.ns(), 24 * MS);
        lead.least(64 * MS);
        assert_eq!((lead.ns(), lead.cap), (64 * MS, 84 * MS));
        lead.least(24 * MS);
        assert_eq!(lead.ns(), 50 * MS);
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

    // A least lead of 59.2 ms at 25p, from an E 21 ms into a tick: the
    // floor is the grid instant 80 ms from that tick's start. E and the
    // lead moved to the grid apart would give the one 120 ms from it.
    #[test]
    fn the_floor_waits_for_the_grid_once() {
        for r in rates() {
            let tau = Harness.time_of(r, 1);
            let lead = Lead::new(&Harness, r, 59_200_000);
            for e in (0..40).map(|k| T0 + k * MS) {
                let ahead = lead.floor(&Harness, e, 0) - e;
                assert!((59_200_000..59_200_001 + tau).contains(&ahead), "{r:?}");
            }
        }
        let lead = Lead::new(&Harness, rate(25, 1), 59_200_000);
        assert_eq!(lead.floor(&Harness, T0 + 20 * MS, 0), T0 + 80 * MS);
    }

    #[test]
    fn the_lead_is_capped_at_50_ms_or_one_tick_over_its_minimum() {
        let at = |r, min| Lead::new(&Harness, r, min).cap;
        assert_eq!(at(rate(1000, 1), 34 * MS), 50 * MS);
        assert_eq!(at(rate(50, 1), 30 * MS), 50 * MS);
        assert_eq!(at(rate(25, 1), 30 * MS), 70 * MS);
        assert_eq!(at(rate(1000, 1), 70 * MS), 71 * MS);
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
        l.stamped(index, T0, &s, build, now);
        s
    }

    /// A lead at 50p from 30 ms, with entry 1 stamped 40 ms from E, where
    /// the grid moves it.
    fn fifty() -> Lead {
        let mut l = Lead::new(&Harness, rate(50, 1), 30 * MS);
        assert_eq!(stamp_into(&mut l, 1, 0, 0).apply_at, T0 + 40 * MS);
        l
    }

    #[test]
    fn the_lead_rises_at_once_by_the_slack_short_of_the_target() {
        let mut l = fifty();
        // 1 ms of slack at 40 ms from E, 1 ms short: 41 ms.
        l.record(3, 1, MS as i64, 0);
        assert_eq!((l.ns(), l.raised_by()), (41 * MS, None));
        // An entry of another term counts for nothing.
        l.record(3, 9, -50 * MS as i64, 0);
        assert_eq!(l.ns(), 41 * MS);
        // More slack than that raises nothing; less does, for its replica.
        l.record(2, 1, 5 * MS as i64, 0);
        l.record(2, 1, 0, 0);
        assert_eq!(l.ns(), 42 * MS);
        assert_eq!(l.take_raises(), BTreeMap::from([(2, 1), (3, 1)]));
        assert!(l.take_raises().is_empty(), "taken");
    }

    #[test]
    fn a_lead_held_at_its_cap_names_the_replica_that_holds_it_there() {
        let mut l = fifty();
        l.record(3, 1, -30 * MS as i64, 0);
        assert_eq!((l.ns(), l.raised_by()), (50 * MS, Some(3)));
        // Capped, commands take the extra lead.
        let s = l.stamp(&Harness, T0, 0, When::Immediate, false, 1);
        assert_eq!(s.apply_at, T0 + 80 * MS);
        assert_eq!(l.floor(&Harness, T0, 0), T0 + 60 * MS);
        // The replica stays as slow: a command stamped at the cap with the
        // extra lead, 140 ms from E, has 70 ms more slack and keeps the
        // lead at the cap once the first sample left the window.
        let s = stamp_into(&mut l, 2, 0, 10 * MINUTE);
        assert_eq!(s.apply_at, T0 + 140 * MS);
        l.advance(11 * MINUTE);
        l.record(3, 2, 70 * MS as i64, 11 * MINUTE);
        assert_eq!((l.ns(), l.raised_by()), (50 * MS, Some(3)));
        // A new term clears the mark and the history, and keeps the lead.
        l.new_term();
        assert_eq!((l.ns(), l.raised_by()), (50 * MS, None));
    }

    #[test]
    fn the_cap_mark_clears_once_its_sample_leaves_the_window() {
        let mut l = fifty();
        l.record(3, 1, -30 * MS as i64, 0);
        l.advance(10 * MINUTE);
        assert_eq!(l.raised_by(), Some(3), "still in the window");
        l.advance(11 * MINUTE);
        assert_eq!(l.raised_by(), None);
        let s = l.stamp(&Harness, T0, 0, When::Immediate, false, 1);
        assert_eq!(s.apply_at, T0, "no extra lead once quiet");
    }

    #[test]
    fn the_lead_falls_one_tick_a_minute_after_ten_minutes_of_room() {
        let mut l = fifty();
        l.record(3, 1, MS as i64, 0);
        assert_eq!(l.ns(), 41 * MS);
        // Past ten minutes the late sample leaves the window.
        let mut now = 0;
        while now <= 21 * MINUTE {
            l.advance(now);
            now += MINUTE / 2;
        }
        assert_eq!(l.ns(), 30 * MS, "back at its minimum, never below");
        let mut l = fifty();
        l.record(3, 1, MS as i64, 0);
        l.advance(11 * MINUTE);
        l.advance(15 * MINUTE);
        assert_eq!(l.ns(), 41 * MS, "room for only four minutes");
        l.advance(5 * MINUTE);
        assert_eq!(l.ns(), 41 * MS, "the clock stepped back");
    }
}
