//! Observations: what the leader enters in the log from the engine
//! voters' report fields, and the state their entries build.
//!
//! The margin M, the contact window w, the clock guard g and the hold D
//! hold one value per set. Each engine voter reports what it requires:
//! the w and M its measurements need and the g its descriptor declares.
//! The leader enters the largest requirement at once, bounded by the
//! checks the set started with, and lowers a value only after the
//! requirement stayed below it for [`STABLE_NS`], never below the floor
//! the descriptor gives. An engine requiring more than the checks allow
//! cannot take part and is alarmed; the others' requirements are entered
//! without it. Input liveness, an input's readable history and its flow
//! definition are aggregates of the same reports. Each takes effect from
//! its entry's apply point.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::NodeId;
use crate::contact::Timing;
use crate::entry::Body;

const MS: u64 = 1_000_000;

/// How long a requirement stays below a value before the value is
/// lowered: the span the p99.99 estimators look back over.
pub const STABLE_NS: u64 = 300_000 * MS;

/// The least time a liveness vote holds before the input changes state.
pub const LIVENESS_HOLD_NS: u64 = 50 * MS;

/// The leader's commit time c in the lead.
pub const COMMIT_NS: u64 = 4 * MS;

/// The resync budget R a joining voter's input history must cover on top
/// of its read window.
pub const RESYNC_NS: u64 = 50 * MS;

/// The longest hold D.
pub const MAX_D_NS: u64 = 10 * MS;

/// The least lead cap.
pub const MIN_CAP_NS: u64 = 50 * MS;

/// What one engine voter's measurements require, or their largest over
/// the voters, in ns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Requirement {
    pub w: u64,
    pub g: u64,
    pub m: u64,
}

impl Requirement {
    fn max(self, o: Requirement) -> Requirement {
        Requirement {
            w: self.w.max(o.w),
            g: self.g.max(o.g),
            m: self.m.max(o.m),
        }
    }

    /// What it adds to the lead, `w + 2g + M`.
    fn lead(self) -> u64 {
        self.w
            .saturating_add(self.g.saturating_mul(2))
            .saturating_add(self.m)
    }
}

/// The timing for w, g and M at tick period `tau`: D is `min(10 ms,
/// tau - w)` for video and 10 ms for audio, and the lead cap is
/// `max(50 ms, lead_min + tau)` in whole ticks and at least two, with
/// `lead_min = c + w + 2g + M`. `None` on overflow or a zero `tau`.
pub fn derive(r: Requirement, tau: u64, video: bool) -> Option<Timing> {
    if tau == 0 {
        return None;
    }
    let d = if video {
        MAX_D_NS.min(tau.saturating_sub(r.w))
    } else {
        MAX_D_NS
    };
    let lead_min = COMMIT_NS
        .checked_add(r.w)?
        .checked_add(r.g.checked_mul(2)?)?
        .checked_add(r.m)?;
    let cap = MIN_CAP_NS.max(lead_min.checked_add(tau)?);
    let ticks = cap.div_ceil(tau).max(2);
    Some(Timing {
        w: r.w,
        g: r.g,
        d,
        m: r.m,
        cap: ticks.checked_mul(tau)?,
    })
}

/// What [`Timings::observe`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Observation {
    /// The timing to enter, when it changes.
    pub to: Option<Timing>,
    /// The engine voters whose requirement fails the set's checks, or has
    /// no timing at all: each cannot take part, and its requirement is
    /// alarmed.
    pub exceeds: Vec<NodeId>,
}

/// The leader's timing observer of one set.
#[derive(Clone, Debug)]
pub struct Timings {
    floor: Requirement,
    tau: u64,
    video: bool,
    /// Since when the requirement has been below the timing in force.
    lower_since: Option<u64>,
}

impl Timings {
    /// `floor` is the initial timing: w from the table, g and M from the
    /// descriptor.
    pub fn new(floor: Requirement, tau: u64, video: bool) -> Timings {
        Timings {
            floor,
            tau,
            video,
            lower_since: None,
        }
    }

    /// What to enter at `now`, from the timing in force `current` (`None`
    /// before the first timing entry, which then enters the floor) and
    /// each engine's requirement `required`
    /// ([`crate::contact::Contact::requirements`]). `fits` holds the checks
    /// the set started with: compute admission, `D + w <= tau` at depth 1,
    /// the audio hold ring, the skew budget and `2g + J_w` within the
    /// merge tolerance.
    ///
    /// The requirements are taken in the order of what they add to the
    /// lead, least first, and each one the checks still allow on top of
    /// those taken counts. Every other engine is listed as exceeding: it
    /// costs its own slot and holds back no raise the others need.
    pub fn observe(
        &mut self,
        current: Option<Timing>,
        required: &[(NodeId, Requirement)],
        fits: impl Fn(&Timing) -> bool,
        now: u64,
    ) -> Observation {
        let derive = |r| derive(r, self.tau, self.video);
        let Some(current) = current else {
            return Observation {
                to: derive(self.floor),
                exceeds: Vec::new(),
            };
        };
        let held = Requirement {
            w: current.w,
            g: current.g,
            m: current.m,
        };
        let mut engines = required.to_vec();
        engines.sort_unstable_by_key(|(v, r)| (r.lead(), *v));
        let mut target = self.floor;
        let mut exceeds = Vec::new();
        for (v, r) in engines {
            let next = target.max(r);
            if derive(held.max(next)).is_some_and(|t| fits(&t)) {
                target = next;
            } else {
                exceeds.push(v);
            }
        }
        exceeds.sort_unstable();
        let raised = held.max(target);
        let to = if raised != held {
            self.lower_since = None;
            derive(raised)
        } else if target == held {
            self.lower_since = None;
            None
        } else {
            let since = *self.lower_since.get_or_insert(now);
            if now.saturating_sub(since) < STABLE_NS {
                None
            } else {
                self.lower_since = None;
                derive(target)
            }
        };
        Observation { to, exceeds }
    }
}

/// The margin floor of an input read from an upstream output, under
/// `margin: auto`, in ns: `W_U + m + q + x + 2 ms`, with `x = 2g + J_w`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Upstream {
    /// The upstream output's published write lateness W_U.
    pub w: u64,
    /// The mirror latency m of a cross-node hop; 0 on the writer's node.
    pub mirror: u64,
    /// The merge publish latency q; 0 for an unmerged output.
    pub publish: u64,
    /// The upstream merge's tolerance, when its merge is ordered.
    pub ordered_tolerance: Option<u64>,
    /// `(Skew_U, tau_U)` for an input that must not degrade.
    pub skew: Option<(u64, u64)>,
}

/// The margin floor of an input read from `u`, for the clock guard `g`
/// and the write jitter `write_jitter`. `None` on overflow.
pub fn margin_floor(u: &Upstream, g: u64, write_jitter: u64) -> Option<u64> {
    let x = g.checked_mul(2)?.checked_add(write_jitter)?;
    let mut m =
        u.w.checked_add(u.mirror)?
            .checked_add(u.publish)?
            .checked_add(x)?
            .checked_add(2 * MS)?;
    if let Some(tol) = u.ordered_tolerance {
        m = m.checked_add(tol)?;
    }
    if let Some((skew, tau)) = u.skew {
        m = m.checked_add(skew.saturating_sub(1).checked_mul(tau)?)?;
    }
    Some(m)
}

/// The margin one engine requires from the largest p99.99 of
/// `readable_at - T(j+1)` over its inputs, each input over its own
/// arrivals: the margin is raised once an arrival exceeds `M - 2 ms`.
pub fn required_margin(arrival_p9999: u64) -> u64 {
    arrival_p9999.saturating_add(2 * MS)
}

/// The leader's liveness observer: an input changes state once the vote
/// for the other state held for the hold time.
#[derive(Clone, Debug)]
pub struct Liveness {
    hold: u64,
    inputs: BTreeMap<u16, (bool, Option<(bool, u64)>)>,
}

impl Liveness {
    /// The hold is 50 ms rounded up to whole ticks of `tau`, at least two.
    pub fn new(tau: u64) -> Liveness {
        let ticks = LIVENESS_HOLD_NS.div_ceil(tau.max(1)).max(2);
        Liveness {
            hold: ticks.saturating_mul(tau),
            inputs: BTreeMap::new(),
        }
    }

    /// Takes the vote on `input` at `now` (from
    /// [`crate::contact::Contact::readable_vote`]); returns the state to
    /// enter as [`Body::InputLiveness`] once it held. Inputs start up.
    pub fn observe(&mut self, input: u16, vote: Option<bool>, now: u64) -> Option<bool> {
        let (live, pending) = self.inputs.entry(input).or_insert((true, None));
        match vote {
            Some(v) if v != *live => {
                let (to, since) = *pending.get_or_insert((v, now));
                if to != v {
                    *pending = Some((v, now));
                } else if now.saturating_sub(since) >= self.hold {
                    *live = v;
                    *pending = None;
                    return Some(v);
                }
            }
            _ => *pending = None,
        }
        None
    }
}

/// The value a strict majority of `values` holds.
pub fn majority(values: &[u64]) -> Option<u64> {
    values
        .iter()
        .copied()
        .find(|v| 2 * values.iter().filter(|x| *x == v).count() > values.len())
}

/// Whether an input's readable history covers a joining voter's read
/// window, `(catchup + 2) tau + M + |d|`, plus the resync budget.
pub fn history_fits(history: u64, catchup: u64, tau: u64, m: u64, offset: i64) -> bool {
    catchup
        .checked_add(2)
        .and_then(|t| t.checked_mul(tau))
        .and_then(|w| w.checked_add(m))
        .and_then(|w| w.checked_add(offset.unsigned_abs()))
        .and_then(|w| w.checked_add(RESYNC_NS))
        .is_some_and(|need| history >= need)
}

/// The readable history of a flow ring of `grain_count` grains: one grain
/// is being written.
pub fn readable_history(grain_count: u64, tau: u64) -> u64 {
    grain_count.saturating_sub(1).saturating_mul(tau)
}

/// The voters whose clock offset lies off the median by more than
/// `max(g, 4 MAD)`; one already `out` stays out until it is back within
/// g of the median. `offsets` are each voter's, against any one clock.
pub fn clock_outliers(
    offsets: &[(NodeId, i64)],
    g: u64,
    out: &BTreeSet<NodeId>,
) -> BTreeSet<NodeId> {
    let median = |v: &mut Vec<i128>| {
        v.sort_unstable();
        v.get(v.len().saturating_sub(1) / 2).copied()
    };
    let mut all: Vec<i128> = offsets.iter().map(|(_, o)| i128::from(*o)).collect();
    let Some(med) = median(&mut all) else {
        return BTreeSet::new();
    };
    let mut dev: Vec<i128> = all.iter().map(|o| (o - med).abs()).collect();
    let mad = median(&mut dev).unwrap_or(0);
    let g = i128::from(g);
    let bound = g.max(4 * mad);
    offsets
        .iter()
        .filter(|(v, o)| {
            let d = (i128::from(*o) - med).abs();
            d > bound || (out.contains(v) && d > g)
        })
        .map(|(v, _)| *v)
        .collect()
}

/// The observations committed so far, as the state holds them.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Observed {
    /// The timing from each apply point on.
    pub timing: Vec<(u64, Timing)>,
    /// Each input's state from each apply point on.
    pub live: BTreeMap<u16, Vec<(u64, bool)>>,
    /// Each input's readable history, in ns.
    pub history: BTreeMap<u16, u64>,
    /// Each input's flow definition.
    pub flow: BTreeMap<u16, String>,
    /// The voters whose clock the leader judged off the others'.
    pub clock_out: BTreeSet<NodeId>,
    /// The engine replicas' rank order from each apply point on, best
    /// first.
    pub baselines: Vec<(u64, crate::baseline::Named)>,
}

fn keep<T>(schedule: &mut Vec<(u64, T)>, at: u64, value: T) {
    let i = schedule.partition_point(|(a, _)| *a <= at);
    schedule.insert(i, (at, value));
}

/// Drops the changes no tick from `through` on reads: each whose successor
/// applies at or before `through`.
fn prune<T>(schedule: &mut Vec<(u64, T)>, through: u64) {
    let i = schedule.partition_point(|(a, _)| *a <= through);
    schedule.drain(..i.saturating_sub(1));
}

fn at<T: Copy>(schedule: &[(u64, T)], t: u64) -> Option<T> {
    let i = schedule.partition_point(|(a, _)| *a <= t);
    i.checked_sub(1).map(|i| schedule[i].1)
}

impl Observed {
    /// Records `body` if it is an observation, a clock verdict or a rank
    /// order.
    pub fn apply(&mut self, body: &Body) {
        match body {
            Body::Timing { timing, apply_ns } => keep(&mut self.timing, *apply_ns, *timing),
            Body::InputLiveness {
                input,
                live,
                apply_ns,
            } => keep(self.live.entry(*input).or_default(), *apply_ns, *live),
            Body::InputHistory {
                input, history_ns, ..
            } => {
                self.history.insert(*input, *history_ns);
            }
            Body::InputFlow {
                input, definition, ..
            } => {
                self.flow.insert(*input, definition.clone());
            }
            Body::ClockVerdict { voter, out: true } => {
                self.clock_out.insert(*voter);
            }
            Body::ClockVerdict { voter, out: false } => {
                self.clock_out.remove(voter);
            }
            Body::Baseline {
                order,
                key,
                versions,
                apply_ns,
            } => {
                let named = crate::baseline::Named {
                    order: order.clone(),
                    key: *key,
                    versions: *versions,
                };
                keep(&mut self.baselines, *apply_ns, named);
            }
            _ => {}
        }
    }

    /// The timing for a tick that starts at `t`.
    pub fn timing_at(&self, t: u64) -> Option<Timing> {
        at(&self.timing, t)
    }

    /// Whether `input` is up for a tick that starts at `t`: from an
    /// entry's apply point on, a down input's fill is state.
    pub fn live_at(&self, input: u16, t: u64) -> bool {
        self.live.get(&input).and_then(|s| at(s, t)).unwrap_or(true)
    }

    /// Drops the changes that no tick from `through` on reads: the state
    /// computes no earlier tick.
    pub fn prune(&mut self, through: u64) {
        prune(&mut self.timing, through);
        prune(&mut self.baselines, through);
        for s in self.live.values_mut() {
            prune(s, through);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAU: u64 = 20 * MS;
    const FLOOR: Requirement = Requirement {
        w: 8 * MS,
        g: 2 * MS,
        m: 4 * MS,
    };

    // c + w + 2g + M = 4 + 8 + 4 + 4 = 20 ms, plus tau 40, below 50: the
    // cap is 50 ms in whole ticks, 60 ms.
    #[test]
    fn d_and_the_cap_follow_w_g_and_m() {
        let t = derive(FLOOR, TAU, true).unwrap();
        assert_eq!((t.d, t.cap), (10 * MS, 60 * MS));
        let wide = Requirement {
            w: 15 * MS,
            ..FLOOR
        };
        assert_eq!(derive(wide, TAU, true).unwrap().d, 5 * MS);
        assert_eq!(derive(wide, TAU, false).unwrap().d, 10 * MS);
        let late = Requirement {
            m: 40 * MS,
            ..FLOOR
        };
        assert_eq!(derive(late, TAU, true).unwrap().cap, 80 * MS);
        let fast = derive(Requirement::default(), MS, false).unwrap();
        assert_eq!(fast.cap, 50 * MS);
        assert_eq!(derive(FLOOR, 0, true), None);
    }

    #[test]
    fn the_first_timing_is_the_floor() {
        let mut t = Timings::new(FLOOR, TAU, true);
        let first = t.observe(None, &[], |_| true, 0);
        assert_eq!(first.to, derive(FLOOR, TAU, true));
    }

    // A raise enters at once; a lower requirement enters only after it
    // held for 300 s, and never below the floor.
    #[test]
    fn a_raise_enters_at_once_and_a_lowering_after_300_s() {
        let mut t = Timings::new(FLOOR, TAU, true);
        let current = derive(FLOOR, TAU, true).unwrap();
        let high = [(
            1,
            Requirement {
                w: 12 * MS,
                ..FLOOR
            },
        )];
        let raised = t.observe(Some(current), &high, |_| true, 0).to.unwrap();
        assert_eq!(raised.w, 12 * MS);
        let low = [(1, Requirement { w: MS, ..FLOOR })];
        let unchanged = Observation::default();
        assert_eq!(t.observe(Some(raised), &low, |_| true, MS), unchanged);
        let before = MS + STABLE_NS - 1;
        assert_eq!(t.observe(Some(raised), &low, |_| true, before), unchanged);
        let after = MS + STABLE_NS;
        let lowered = t.observe(Some(raised), &low, |_| true, after);
        assert_eq!(lowered.to, Some(current));
    }

    #[test]
    fn a_raise_past_the_checks_is_refused_and_alarmed() {
        let mut t = Timings::new(FLOOR, TAU, true);
        let current = derive(FLOOR, TAU, true).unwrap();
        let high = [(2, Requirement { g: 9 * MS, ..FLOOR })];
        let fits = |t: &Timing| 2 * t.g < 10 * MS;
        let refused = Observation {
            to: None,
            exceeds: vec![2],
        };
        assert_eq!(t.observe(Some(current), &high, fits, 0), refused);
        // No timing at all: a margin past the arrival windows' span.
        let unbounded = [(
            2,
            Requirement {
                m: u64::MAX,
                ..FLOOR
            },
        )];
        assert_eq!(t.observe(Some(current), &unbounded, |_| true, 0), refused);
    }

    // 1 requires w = 12 ms, which fits, 3 requires 30 ms, which does not:
    // w rises to 12 ms, and only 3 is alarmed.
    #[test]
    fn an_engine_past_the_checks_costs_only_its_own_slot() {
        let mut t = Timings::new(FLOOR, TAU, true);
        let current = derive(FLOOR, TAU, true).unwrap();
        let fits = |t: &Timing| t.w <= 20 * MS;
        let required = [
            (
                3,
                Requirement {
                    w: 30 * MS,
                    ..FLOOR
                },
            ),
            (
                1,
                Requirement {
                    w: 12 * MS,
                    ..FLOOR
                },
            ),
            (2, FLOOR),
        ];
        let seen = t.observe(Some(current), &required, fits, 0);
        assert_eq!(seen.to.map(|t| t.w), Some(12 * MS));
        assert_eq!(seen.exceeds, [3]);
    }

    // W_U 50 + m 1 + q 2 + 2g 4 + J_w 0.2 + 2 = 59.2 ms; an ordered merge
    // adds its tolerance, an input that must not degrade (Skew - 1) tau.
    #[test]
    fn the_margin_floor_sums_its_terms() {
        let mut u = Upstream {
            w: 50 * MS,
            mirror: MS,
            publish: 2 * MS,
            ..Upstream::default()
        };
        assert_eq!(margin_floor(&u, 2 * MS, MS / 5), Some(59 * MS + MS / 5));
        u.ordered_tolerance = Some(20 * MS);
        u.skew = Some((3, TAU));
        assert_eq!(margin_floor(&u, 2 * MS, MS / 5), Some(119 * MS + MS / 5));
        assert_eq!(required_margin(30 * MS), 32 * MS);
    }

    // At 50p the hold is 60 ms, three ticks; at 10p two ticks, 200 ms.
    #[test]
    fn an_input_changes_state_once_the_vote_held() {
        let mut l = Liveness::new(TAU);
        assert_eq!(l.observe(0, Some(false), 0), None);
        assert_eq!(l.observe(0, Some(false), 59 * MS), None);
        assert_eq!(l.observe(0, Some(false), 60 * MS), Some(false));
        assert_eq!(l.observe(0, Some(true), 80 * MS), None);
        assert_eq!(l.observe(0, None, 100 * MS), None, "no vote resets");
        assert_eq!(l.observe(0, Some(true), 120 * MS), None);
        assert_eq!(l.observe(0, Some(true), 180 * MS), Some(true));
        assert_eq!(Liveness::new(100 * MS).hold, 200 * MS);
    }

    #[test]
    fn a_join_needs_history_for_its_window_and_the_resync_budget() {
        // (1 + 2) 20 + 30 + 5 + 50 = 145 ms.
        let need = 145 * MS;
        assert!(history_fits(need, 1, TAU, 30 * MS, -5 * MS as i64));
        assert!(!history_fits(need - 1, 1, TAU, 30 * MS, 5 * MS as i64));
        assert_eq!(readable_history(8, TAU), 140 * MS);
    }

    #[test]
    fn a_majority_needs_more_than_half() {
        assert_eq!(majority(&[1, 1, 2]), Some(1));
        assert_eq!(majority(&[1, 2]), None);
        assert_eq!(majority(&[]), None);
    }

    // Offsets 0, 1, 2 and 30 ms: median 1, MAD 1, so the bound is 4 MAD,
    // 4 ms. 30 is out; back at 5 it stays out, past g; at 2 it is in
    // again.
    #[test]
    fn a_clock_off_the_median_is_out_until_back_within_g() {
        let g = 3 * MS;
        let at = |far: i64| [(1, 0), (2, MS as i64), (3, 2 * MS as i64), (4, far)];
        let out = clock_outliers(&at(30 * MS as i64), g, &BTreeSet::new());
        assert_eq!(out, BTreeSet::from([4]));
        assert_eq!(clock_outliers(&at(5 * MS as i64), g, &out), out);
        assert!(clock_outliers(&at(5 * MS as i64), g, &BTreeSet::new()).is_empty());
        assert!(clock_outliers(&at(2 * MS as i64), g, &out).is_empty());
    }

    #[test]
    fn observations_apply_from_their_apply_point() {
        let mut o = Observed::default();
        o.apply(&Body::InputLiveness {
            input: 3,
            live: false,
            apply_ns: 100,
        });
        assert!(o.live_at(3, 99) && !o.live_at(3, 100) && o.live_at(2, 100));
        let t = derive(FLOOR, TAU, true).unwrap();
        o.apply(&Body::Timing {
            timing: t,
            apply_ns: 50,
        });
        assert_eq!((o.timing_at(49), o.timing_at(50)), (None, Some(t)));
        o.apply(&Body::ClockVerdict {
            voter: 2,
            out: true,
        });
        o.apply(&Body::ClockVerdict {
            voter: 3,
            out: true,
        });
        o.apply(&Body::ClockVerdict {
            voter: 2,
            out: false,
        });
        assert_eq!(o.clock_out, BTreeSet::from([3]));
    }

    // Five changes ahead of every tick still to compute all stay; once the
    // state is through a later one, those before it go.
    #[test]
    fn a_change_stays_until_no_tick_still_to_compute_reads_it() {
        let mut o = Observed::default();
        for i in 1..=5 {
            o.apply(&Body::InputLiveness {
                input: 3,
                live: i % 2 == 0,
                apply_ns: 100 * i,
            });
        }
        o.prune(50);
        assert_eq!(o.live[&3].len(), 5);
        assert!(!o.live_at(3, 100) && o.live_at(3, 299) && !o.live_at(3, 500));
        o.prune(350);
        assert_eq!(o.live[&3].len(), 3);
        assert!(!o.live_at(3, 350) && o.live_at(3, 400));
    }
}
