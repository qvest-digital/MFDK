//! The check a set's clock guard is held to, `guard_tolerance`: for an
//! output merged in order, `2g + J_w` stays below the merge's tolerance.
//! The leader enters no raise of the guard past it. An engine that starts
//! and fails it by what it declares runs on unready while another engine
//! commits ([`Hold`]). Where the set's starting timing already fails it, it
//! is no check the set started with, and counts for nobody.

use mfdk_replica::contact::Timing;
use serde_json::Value;
use std::time::{Duration, Instant};

use crate::replica::{J_W, SKEW, skew};

/// What the check reads of a component's outputs.
#[derive(Clone, Copy, Debug)]
pub struct Checks {
    pub merge: Merge,
}

/// The merge of the component's outputs with the least tolerance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Merge {
    /// Every output is merged by first arrival, which has no tolerance.
    FirstArrival,
    /// A near-identical output, whose skew budget grows with the guard.
    Sized,
    /// An audio output at the default skew budget.
    Default,
}

impl Merge {
    /// The merge of the declared `outputs`, as the chart configures it.
    pub fn of(outputs: &[&Value]) -> Merge {
        let merge = |out: &&Value| match (crate::audio_output(out), out["identity"] == "L3") {
            (true, true) => Merge::Default,
            (false, true) => Merge::FirstArrival,
            (_, false) => Merge::Sized,
        };
        let all: Vec<Merge> = outputs.iter().map(merge).collect();
        let least = [Merge::Default, Merge::Sized];
        let least = least.into_iter().find(|m| all.contains(m));
        least.unwrap_or(Merge::FirstArrival)
    }

    fn tolerance(self, start: &Timing) -> Option<u64> {
        match self {
            Merge::FirstArrival => None,
            Merge::Sized => Some(skew(start) / 2),
            Merge::Default => Some(SKEW / 2),
        }
    }
}

/// A guard past the merge's tolerance: the value it requires of the merge
/// and the largest the merge allows, in ns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failed {
    pub required_ns: u64,
    pub limit_ns: u64,
}

impl Checks {
    /// How the guard `g` fails a set that started at `start`, if it does.
    pub fn guard_fails(&self, start: &Timing, g: u64) -> Option<Failed> {
        let limit_ns = self.merge.tolerance(start)?.saturating_sub(1);
        let past = |g: u64| {
            let required_ns = g.saturating_mul(2).saturating_add(J_W);
            (required_ns > limit_ns).then_some(Failed {
                required_ns,
                limit_ns,
            })
        };
        past(g).filter(|_| past(start.g).is_none())
    }

    /// Whether the leader of a set that started at `start` may enter `to`
    /// after `from`. Its own check refuses only what raises the guard: a
    /// leader that fails it at `from` already refuses no other raise.
    pub fn allow(&self, start: &Timing, from: &Timing, to: &Timing) -> bool {
        to.g <= from.g || self.guard_fails(start, to.g).is_none()
    }
}

/// How long an engine a start check holds unready waits, once no other
/// engine committed beside it, before it turns ready all the same: longer
/// than a leader change, so that one gap of its peers' reports ends no
/// hold.
const ALONE: Duration = Duration::from_secs(5);

/// The hold of an engine's readiness by its start check, over for good
/// once it passed it or ran alone for 5 s. The engine votes,
/// computes and commits through it.
#[derive(Default)]
pub struct Hold {
    /// When another engine last committed beside it, or, if none did yet,
    /// when only the check first kept it from ready.
    beside: Option<Instant>,
    polled: Option<Instant>,
    pub over: bool,
    /// Its log names the hold.
    pub told: bool,
}

impl Hold {
    /// The failure that holds the engine, ready but for it, at `now`:
    /// `check` gives it and whether another engine commits beside this
    /// one, `None` once it passed.
    pub fn holds(&mut self, check: Option<(Failed, bool)>, now: Instant) -> Option<Failed> {
        let past = |at: Instant| now.duration_since(at) >= ALONE;
        // Time in which it was unready for another cause is no time alone.
        if check.is_some_and(|(_, beside)| beside) || self.polled.is_none_or(past) {
            self.beside = Some(now);
        }
        self.polled = Some(now);
        self.over |= check.is_none() || self.beside.is_some_and(past);
        check.map(|(failed, _)| failed).filter(|_| !self.over)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mfdk_replica::observe::{Floors, Requirement, STABLE_NS, Timings, derive};
    use serde_json::json;

    const MS: u64 = 1_000_000;
    const START: Timing = Timing {
        w: 8 * MS,
        g: 6 * MS,
        d: 10 * MS,
        m: 0,
        cap: 80 * MS,
    };

    // An audio merge tolerates 20 ms, a guard below 9.9 ms; an L2 output's
    // skew budget is sized by the guard the set started with.
    #[test]
    fn the_guard_stays_within_the_merge_tolerance() {
        let audio = json!({"geometry": {"channels": 2}, "identity": "L3"});
        let exact = json!({"geometry": {}, "identity": "L3"});
        let near = json!({"geometry": {}, "identity": "L2"});
        assert_eq!(Merge::of(&[&exact]), Merge::FirstArrival);
        assert_eq!(Merge::of(&[&exact, &near]), Merge::Sized);
        assert_eq!(Merge::of(&[&near, &audio]), Merge::Default);
        let of = |output| Checks {
            merge: Merge::of(&[output]),
        };
        let fails = |output, g| of(output).guard_fails(&START, g).map(|f| f.required_ns);
        assert_eq!(fails(&exact, 60 * MS), None);
        assert_eq!(fails(&audio, 9 * MS), None);
        assert_eq!(fails(&audio, 10 * MS), Some(20_200_000));
        assert_eq!(fails(&near, 14 * MS), None);
        assert_eq!(fails(&near, 15 * MS), Some(30_200_000));
        let start = Timing {
            g: 10 * MS,
            ..START
        };
        assert_eq!(of(&audio).guard_fails(&start, 12 * MS), None);
    }

    // w = 12 ms and g = 12 ms are in force and two engines require them.
    // The leader fails both, by a compute of 11 ms and an audio output: it
    // still raises M for the others, and past the 300 s after which a value
    // nobody requires is lowered, w and g stand, also for one that requires
    // more than it lets in.
    #[test]
    fn a_leader_failing_at_the_timing_in_force_serves_the_others() {
        let start = Requirement::from(START);
        let mut timings = Timings::new(start, 20 * MS, true, 1, 50 * MS).beside(11 * MS);
        let checks = Checks {
            merge: Merge::Default,
        };
        let needs = |w, g, m| Requirement { w, g, m };
        let mut at = |from: Timing, r, now| {
            let fits = |to: &Timing| checks.allow(&START, &from, to);
            let required = [(1, start), (2, r), (3, r)];
            let seen = timings.observe(Some(from), &required, Floors::default(), fits, now);
            (seen.to, seen.capped)
        };
        let force = derive(needs(12 * MS, 12 * MS, 0), 20 * MS, true).unwrap();
        let raised = derive(needs(12 * MS, 12 * MS, 10 * MS), 20 * MS, true).unwrap();
        assert_eq!(at(force, raised.into(), 0), (Some(raised), false));
        let more = needs(13 * MS, 13 * MS, 10 * MS);
        for (r, capped) in [(raised.into(), false), (more, true)] {
            for now in [1, 1 + 2 * STABLE_NS] {
                assert_eq!(at(raised, r, now), (None, capped));
            }
        }
    }

    // Held while another commits, over for good 5 s after the last did or
    // at once on a pass; once over it names no failure.
    #[test]
    fn a_hold_ends_once_and_for_good() {
        let failed = Failed {
            required_ns: 2,
            limit_ns: 1,
        };
        let (beside, alone) = (Some((failed, true)), Some((failed, false)));
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut hold = Hold::default();
        assert_eq!(hold.holds(alone, at(100)), Some(failed));
        assert_eq!(hold.holds(beside, at(104)), Some(failed));
        let unpolled = hold.holds(alone, at(114));
        assert_eq!(unpolled, Some(failed), "not polled for 10 s");
        assert_eq!(hold.holds(alone, at(118)), Some(failed));
        assert_eq!(hold.holds(alone, at(119)), None);
        assert_eq!(hold.holds(beside, at(120)), None, "no second hold");
        let mut passed = Hold::default();
        assert_eq!(passed.holds(None, start), None);
        assert_eq!(passed.holds(beside, start), None);
    }
}
