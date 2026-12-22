//! Observations: what the leader enters in the log from the engine
//! voters' report fields, and the state their entries build.
//!
//! The margin M, the contact window w, the clock guard g and the hold D
//! hold one value per set. Each engine voter reports what it requires:
//! the w and M its measurements need and the g its descriptor declares.
//! The leader enters the largest requirement at once, bounded by the
//! checks the set started with, and lowers a value only after the
//! requirement stayed below it for [`STABLE_NS`], never below the floor
//! the descriptor gives, and M by at most the lanes' catch-up budget less
//! one tick an entry. A value past what the checks allow is refused and
//! alarmed; every other requirement is entered without it. Input liveness,
//! an input's readable history and its flow are aggregates of the same
//! reports. Each takes effect from its entry's apply point.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use mfdk_time::longest_window;

use crate::NodeId;
use crate::contact::{Contact, Timing};
use crate::entry::{Body, Entry, Is12, Verdict, size};
use crate::report::InputRecord;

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

/// The most bytes of JSON one IS-12 property value takes.
pub const VALUE_BYTES: usize = 1 << 10;

/// The most bytes the IS-12 values and counter resets encode to, their
/// role paths included.
pub const PROPERTY_BYTES: usize = 32 << 10;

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

    fn min(self, o: Requirement) -> Requirement {
        Requirement {
            w: self.w.min(o.w),
            g: self.g.min(o.g),
            m: self.m.min(o.m),
        }
    }

    /// What it adds to the lead, `w + 2g + M`.
    fn lead(self) -> u64 {
        self.w
            .saturating_add(self.g.saturating_mul(2))
            .saturating_add(self.m)
    }
}

impl From<Timing> for Requirement {
    fn from(t: Timing) -> Requirement {
        Requirement {
            w: t.w,
            g: t.g,
            m: t.m,
        }
    }
}

/// The timing for w, g and M at tick period `tau`: D is `min(10 ms,
/// tau - w)` for video and 10 ms for audio, and the lead cap is
/// `max(50 ms, lead_min + tau)` in whole ticks and at least two, with
/// `lead_min = c + w + 2g + M`. `None` on overflow, a zero `tau` or a w past
/// [`longest_window`]: the engines would first look at ticks past their
/// commit bound, and withhold them.
pub fn derive(r: Requirement, tau: u64, video: bool) -> Option<Timing> {
    if tau == 0 || r.w > longest_window(tau, !video) {
        return None;
    }
    let d = mfdk_time::hold(tau, r.w, !video);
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
    /// The engine voters whose requirement is alarmed: one with a g or M
    /// that fails the set's checks, or has no timing at all, which is not
    /// entered, or with a w past the longest, which enters up to there.
    pub exceeds: Vec<NodeId>,
    /// The raise the requirements ask for moves the write lateness past
    /// the starting one plus the raise allowance: it enters up to there
    /// and the rest is refused (`margin_ceiling`). A floor from the
    /// booking or the default alone enters up to there uncounted. True too
    /// while an engine is listed in `exceeds`.
    pub capped: bool,
}

/// The margin one input's committed flow requires, in ns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Floor {
    pub m: u64,
    /// Taken from the write lateness the upstream publishes in the flow's
    /// definition, not from the booking or the default.
    pub tagged: bool,
}

/// The largest margin the committed input flows require
/// ([`Observed::floors`]), those from an upstream's published write
/// lateness and the others apart, in ns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Floors {
    pub tagged: u64,
    pub untagged: u64,
}

/// The leader's timing observer of one set.
#[derive(Clone, Debug)]
pub struct Timings {
    floor: Requirement,
    tau: u64,
    video: bool,
    /// The most `M + D + w` may reach: its value at the floor plus the
    /// raise allowance Y, so the write lateness `M + K + D + w` stays
    /// within the `W_0 + Y` the member flows publish.
    ceiling: u64,
    /// The most one lowering takes off M, in ns.
    step: u64,
    /// The longest w a requirement enters.
    longest: u64,
    /// Since when the requirement has been below the timing in force, for
    /// w, g and M each.
    lower_since: [Option<u64>; 3],
}

impl Timings {
    /// `floor` is the initial timing: w from the table, g and M from the
    /// descriptor. `budget` is the lanes' catch-up budget in ticks
    /// (`mfdk_rt::schedule::catch_up_budget`), `raise` the raise allowance
    /// Y in ns. `floor` derives a timing at `tau`: a set without one is
    /// refused before it starts.
    pub fn new(floor: Requirement, tau: u64, video: bool, budget: u64, raise: u64) -> Timings {
        let ceiling = derive(floor, tau, video)
            .map_or(0, |t| t.m.saturating_add(t.d).saturating_add(t.w))
            .saturating_add(raise);
        Timings {
            floor,
            tau,
            video,
            ceiling,
            // A lowering of M brings due at once as many ticks as it takes
            // off M, rounded up. On top of a replica already one tick
            // behind they stay within the budget at `budget - 1` whole
            // ticks; at a budget of one tick M is never lowered.
            step: budget.saturating_sub(1).saturating_mul(tau),
            longest: longest_window(tau, !video),
            lower_since: [None; 3],
        }
    }

    /// Lets no raise of w leave less than `needed` ns of a video or data
    /// tick beside it. A w in force that leaves less stands.
    pub fn beside(mut self, needed: u64) -> Timings {
        if self.video {
            self.longest = self.longest.min(self.tau.saturating_sub(needed));
        }
        self
    }

    /// `M + D + w` of `r`, `None` without a timing.
    fn variable(&self, r: Requirement) -> Option<u64> {
        let t = derive(r, self.tau, self.video)?;
        t.m.checked_add(t.d)?.checked_add(t.w)
    }

    /// `raised` within the ceiling: w enters up to it first, then M, each
    /// never below what is in force (`held`), which is within it. A w
    /// short of what the voters need decides ticks before their reports
    /// arrive and withholds them; an M short of an input's arrival fills
    /// its late reads alike on every replica.
    fn within(&self, held: Requirement, raised: Requirement) -> (Requirement, bool) {
        let fits = |r| self.variable(r).is_some_and(|v| v <= self.ceiling);
        if fits(raised) {
            return (raised, false);
        }
        let at = |w| Requirement {
            w,
            m: held.m,
            ..raised
        };
        if fits(at(held.w)) {
            // M + D + w does not fall as w rises, so the largest w that
            // fits is found by halving.
            let (mut lo, mut hi) = (held.w, raised.w.max(held.w));
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                if fits(at(mid)) {
                    lo = mid
                } else {
                    hi = mid - 1
                }
            }
            let at = at(lo);
            let v = self.variable(at).unwrap_or(self.ceiling);
            let m = held.m.saturating_add(self.ceiling - v).min(raised.m);
            return (Requirement { m, ..at }, true);
        }
        (
            Requirement {
                g: raised.g,
                ..held
            },
            true,
        )
    }

    /// What to enter at `now`, from the timing in force `current` (`None`
    /// before the first timing entry, which then enters the floor), each
    /// engine's requirement `required`
    /// ([`crate::contact::Contact::requirements`]) and the margin the
    /// committed input flows require, `floors`: M is raised to them up to
    /// the allowance and never lowered below them. `fits` holds the checks
    /// the set started with: compute admission, `D + w <= tau` at depth 1,
    /// the audio hold ring, the skew budget and `2g + J_w` within the
    /// merge tolerance.
    ///
    /// A w past the longest ([`Timings::beside`]) and the one in force is
    /// taken as the larger of those, and its engine listed as exceeding:
    /// every tick keeps a hold it is decided in.
    ///
    /// The requirements are taken in the order of what they add to the
    /// lead, least first, and each w, g and M the checks still allow on top
    /// of those taken counts. An engine with one they do not is listed as
    /// exceeding: that value alone is refused beyond the one in force, and
    /// it holds back no raise the others need.
    pub fn observe(
        &mut self,
        current: Option<Timing>,
        required: &[(NodeId, Requirement)],
        floors: Floors,
        fits: impl Fn(&Timing) -> bool,
        now: u64,
    ) -> Observation {
        let derive = |r| derive(r, self.tau, self.video);
        let Some(current) = current else {
            return Observation {
                to: derive(self.floor),
                ..Observation::default()
            };
        };
        let held = Requirement {
            w: current.w,
            g: current.g,
            m: current.m,
        };
        let mut engines = required.to_vec();
        engines.sort_unstable_by_key(|(v, r)| (r.lead(), *v));
        let m = |m| Requirement {
            m,
            ..Requirement::default()
        };
        // What counts towards `margin_ceiling`: all but the untagged floors.
        let mut counted = self.floor.max(m(floors.tagged));
        let mut target = counted.max(m(floors.untagged));
        let mut exceeds = Vec::new();
        let longest = self.longest.max(held.w);
        for (v, r) in engines {
            let none = Requirement::default();
            let mut past = r.w > longest;
            for r in [
                Requirement {
                    w: r.w.min(longest),
                    ..none
                },
                Requirement { g: r.g, ..none },
                m(r.m),
            ] {
                let next = target.max(r);
                if derive(held.max(next)).is_some_and(|t| fits(&t)) {
                    target = next;
                    counted = counted.max(r);
                } else {
                    // It still needs what is in force.
                    target = target.max(r.min(held));
                    past = true;
                }
            }
            if past {
                exceeds.push(v);
            }
        }
        exceeds.sort_unstable();
        let (raised, capped) = self.within(held, held.max(target));
        let counted = capped && self.within(held, held.max(counted)).1;
        let to = if raised != held {
            self.lower_since = [None; 3];
            derive(raised)
        } else if target == held || capped {
            self.lower_since = [None; 3];
            None
        } else {
            // M falls by at most `step`; w and g move no tick's due. Each
            // value falls once it stayed below for 300 s, M again after
            // each step; one that cannot fall keeps no wait.
            let m = target.m.max(held.m.saturating_sub(self.step));
            let below = [(held.w, target.w), (held.g, target.g), (held.m, m)];
            let mut to = [held.w, held.g, held.m];
            for ((since, (high, low)), to) in self.lower_since.iter_mut().zip(below).zip(&mut to) {
                *since = (low < high).then(|| since.unwrap_or(now));
                if since.is_some_and(|s| now.saturating_sub(s) >= STABLE_NS) {
                    *since = None;
                    *to = low;
                }
            }
            let [w, g, m] = to;
            let lowered = Requirement { w, g, m };
            if lowered == held {
                None
            } else {
                derive(lowered)
            }
        };
        Observation {
            to,
            capped: counted || !exceeds.is_empty(),
            exceeds,
        }
    }
}

/// The margin floor of an input read from an upstream output, under
/// `margin: auto`, in ns: `W_U + m + q + x + 2 ms`, with `x = 2g + J_w`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Upstream {
    /// The upstream output's published write lateness W_U, negative for
    /// an output written ahead of the clock.
    pub w: i64,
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
/// and the write jitter `write_jitter`, at least 0. `None` on overflow.
pub fn margin_floor(u: &Upstream, g: u64, write_jitter: u64) -> Option<u64> {
    let x = g.checked_mul(2)?.checked_add(write_jitter)?;
    let mut m = u
        .mirror
        .checked_add(u.publish)?
        .checked_add(x)?
        .checked_add(2 * MS)?;
    if let Some(tol) = u.ordered_tolerance {
        m = m.checked_add(tol)?;
    }
    if let Some((skew, tau)) = u.skew {
        m = m.checked_add(skew.saturating_sub(1).checked_mul(tau)?)?;
    }
    let m = i128::from(m) + i128::from(u.w);
    u64::try_from(m.max(0)).ok()
}

/// The margin one engine requires from the largest p99.99 of
/// `readable_at - T(j+1)` over its inputs, each input over its own
/// arrivals: the margin is raised once an arrival exceeds `M - 2 ms`.
pub fn required_margin(arrival_p9999: u64) -> u64 {
    arrival_p9999.saturating_add(2 * MS)
}

/// The leader's liveness observer: an input changes state once the vote
/// for the other state than the committed one held for the hold time.
#[derive(Clone, Debug)]
pub struct Liveness {
    hold: u64,
    /// Per input, the vote against the committed state and since when.
    pending: BTreeMap<u16, (bool, u64)>,
}

impl Liveness {
    /// The hold is 50 ms rounded up to whole ticks of `tau`, at least two.
    pub fn new(tau: u64) -> Liveness {
        let ticks = LIVENESS_HOLD_NS.div_ceil(tau.max(1)).max(2);
        Liveness {
            hold: ticks.saturating_mul(tau),
            pending: BTreeMap::new(),
        }
    }

    /// Takes the vote on `input` at `now` (from
    /// [`crate::contact::Contact::readable_vote`]) against its committed
    /// state `live`; returns the state to enter as [`Body::InputLiveness`]
    /// once the vote for it held, and again each hold after while `live`
    /// is still the other.
    pub fn observe(
        &mut self,
        input: u16,
        live: bool,
        vote: Option<bool>,
        now: u64,
    ) -> Option<bool> {
        let Some(v) = vote.filter(|&v| v != live) else {
            self.pending.remove(&input);
            return None;
        };
        let (to, since) = *self.pending.entry(input).or_insert((v, now));
        if to != v {
            self.pending.insert(input, (v, now));
        } else if now.saturating_sub(since) >= self.hold {
            self.pending.remove(&input);
            return Some(v);
        }
        None
    }
}

/// The value more than half of `voters` hold, each holding one of
/// `values` or none.
pub fn majority(values: &[u64], voters: usize) -> Option<u64> {
    values
        .iter()
        .copied()
        .find(|v| 2 * values.iter().filter(|x| *x == v).count() > voters)
}

/// A read window with two ticks of padding, `(catchup + 2) tau + M + |d|`.
/// Returns `None` on overflow.
pub fn read_window(catchup: u64, tau: u64, m: u64, offset: i64) -> Option<u64> {
    catchup
        .checked_add(2)?
        .checked_mul(tau)?
        .checked_add(m)?
        .checked_add(offset.unsigned_abs())
}

/// An input whose committed history is shorter than a joining voter needs:
/// its read window plus the resync budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryShort {
    pub input: u16,
    /// The history the voter needs, in ns.
    pub need: u64,
    /// The committed history, in ns.
    pub have: u64,
}

/// The readable history of a flow ring of `grain_count` grains: one grain
/// is being written.
pub fn readable_history(grain_count: u64, tau: u64) -> u64 {
    grain_count.saturating_sub(1).saturating_mul(tau)
}

/// How long a clock verdict's cause holds before the leader enters it, and
/// the least time between two entries of one uncommitted verdict.
pub const CLOCK_HOLD_NS: u64 = 1_000 * MS;

/// A clock as [`judge_clocks`] finds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Clock {
    pub(crate) out: bool,
    /// Its offset from the median, and the bound that judged it, in ns.
    pub(crate) offset: i64,
    pub(crate) bound: u64,
}

/// Judges each clock of `offsets`, a voter's offset against any one clock
/// and the most that offset may be wrong by, its exchange's one-way delay.
/// One is out when it lies off the median by more than `max(g, 4 MAD)`
/// wherever within its error each offset lies, so no message delay judges
/// a clock out. One is in when its distance from the median plus its own
/// delay is within g, the rule by which a voter verifies its own clock: the
/// others' delays do not hold a verdict on a clock that verifies itself.
/// A clock that is neither is left out.
fn judge_clocks(offsets: &[(NodeId, i64, u64)], g: u64) -> BTreeMap<NodeId, Clock> {
    let median = |mut v: Vec<i128>| {
        v.sort_unstable();
        v.get(v.len().saturating_sub(1) / 2).copied().unwrap_or(0)
    };
    let at = |o: &(NodeId, i64, u64)| i128::from(o.1);
    let low = |o: &(NodeId, i64, u64)| at(o) - i128::from(o.2);
    let high = |o: &(NodeId, i64, u64)| at(o) + i128::from(o.2);
    let middle = median(offsets.iter().map(at).collect());
    let mad = median(offsets.iter().map(|o| (at(o) - middle).abs()).collect());
    // The true median lies between the medians of the bounds.
    let least = median(offsets.iter().map(low).collect());
    let most = median(offsets.iter().map(high).collect());
    let (g, far) = (i128::from(g), i128::from(g).max(4 * mad));
    let judged = offsets.iter().filter_map(|o| {
        let out = (low(o) - most).max(least - high(o)) > far;
        let within = (at(o) - middle).abs() + i128::from(o.2) <= g;
        let offset = at(o) - middle;
        let clock = Clock {
            out,
            offset: offset.clamp(i64::MIN.into(), i64::MAX.into()) as i64,
            bound: u64::try_from(if out { far } else { g }).unwrap_or(u64::MAX),
        };
        (out || within).then_some((o.0, clock))
    });
    judged.collect()
}

/// The leader's clock verdicts, for an engine and a witness that leads
/// alike.
#[derive(Clone, Debug, Default)]
pub struct ClockJudge {
    /// Per voter, the verdict to enter and since when its cause holds.
    pending: BTreeMap<NodeId, (bool, u64)>,
    /// The verdicts it entered that its state does not show yet, with the
    /// clock it found, none for a voter not measured. One judged out may
    /// still commit, so its voter does not count as in.
    entered: BTreeMap<NodeId, (bool, Option<Clock>)>,
    /// The last turn: after a hold without one, or a step of this voter's
    /// clock back past it, no cause counts as held.
    at: u64,
}

impl ClockJudge {
    /// The verdicts entered that `out` shows committed since the last call,
    /// each once, with the clock found for it.
    pub(crate) fn committed(
        &mut self,
        contact: &Contact,
        out: &BTreeSet<NodeId>,
    ) -> Vec<(NodeId, bool, Option<Clock>)> {
        let mut committed = Vec::new();
        self.entered.retain(|v, (verdict, clock)| {
            let done = out.contains(v) == *verdict;
            if done {
                committed.push((*v, *verdict, *clock));
            }
            !done && (contact.member(*v) || !*verdict)
        });
        committed
    }

    /// One turn at `now` of a leader that has committed an entry of its own
    /// term, `out` the voters its state holds judged out: the
    /// [`Body::ClockVerdict`] entries to append, each once its cause held
    /// for [`CLOCK_HOLD_NS`], and again each hold after while it is not
    /// committed.
    ///
    /// A voter is judged out once its clock lies off the median by more
    /// than `max(g, 4 MAD)`, and only while voters within g of the median
    /// and not judged out, committed or not, are a strict majority of every
    /// set of the newest configuration, so a verdict never takes a majority
    /// out. It is
    /// cleared once back within g of the median, a strict majority with it,
    /// once the configuration no longer names it, and once the voters not
    /// judged out are no strict majority any more. A voter held silent, or
    /// without a full window of exchanges since the last clock step, is not
    /// measured, which neither judges nor clears it.
    pub fn turn(&mut self, contact: &Contact, out: &BTreeSet<NodeId>, now: u64) -> Vec<Entry> {
        if now < self.at || now - self.at >= CLOCK_HOLD_NS {
            self.pending.clear();
        }
        self.at = now;
        let sets = contact.voter_sets();
        if sets.is_empty() {
            self.pending.clear();
            return Vec::new();
        }
        for (voter, verdict, clock) in self.committed(contact, out) {
            tell(voter, verdict, clock);
        }
        let judged = judge_clocks(&contact.clock_offsets(now), contact.timing(now).g);
        let majority = |of: &dyn Fn(NodeId) -> bool| {
            (sets.iter()).all(|s| 2 * s.iter().filter(|&&v| of(v)).count() > s.len())
        };
        let within = |v| judged.get(&v).is_some_and(|c| !c.out);
        let entered = &self.entered;
        let may_judge = majority(&|v| within(v) && !out.contains(&v) && !entered.contains_key(&v));
        let may_clear = majority(&within);
        let outnumbered = !majority(&|v| !out.contains(&v));
        let wanted = |v: NodeId| match out.contains(&v) {
            true => (!contact.member(v) || outnumbered || may_clear && within(v)).then_some(false),
            false => (may_judge && judged.get(&v).is_some_and(|c| c.out)).then_some(true),
        };
        let voters: BTreeSet<NodeId> = judged.keys().chain(out).copied().collect();
        self.pending.retain(|v, _| voters.contains(v));
        let mut entries = Vec::new();
        for voter in voters {
            let Some(verdict) = wanted(voter) else {
                self.pending.remove(&voter);
                continue;
            };
            let held = self.pending.entry(voter).or_insert((verdict, now));
            if held.0 != verdict {
                *held = (verdict, now);
            }
            if now.saturating_sub(held.1) >= CLOCK_HOLD_NS {
                held.1 = now;
                let clock = judged.get(&voter).copied();
                self.entered.insert(voter, (verdict, clock));
                entries.push(Entry {
                    e_ns: contact.estimate(now).unwrap_or(0),
                    floor_ns: contact.floor().unwrap_or(0),
                    body: Body::ClockVerdict {
                        voter,
                        out: verdict,
                    },
                });
            }
        }
        entries
    }
}

/// Logs a clock verdict its leader sees committed.
fn tell(voter: NodeId, out: bool, clock: Option<Clock>) {
    let judged = if out { "judged out" } else { "cleared" };
    let by = clock.map_or("not measured".into(), |c| {
        format!("{} ns off the median, bound {} ns", c.offset, c.bound)
    });
    mfdk_obs::log::log(
        mfdk_obs::log::events::CLOCK_VERDICT,
        &format!("voter {voter}: clock {judged}, {by}"),
        serde_json::json!({
            "voter": voter.to_string(),
            "out": out,
            "offset_ns": clock.map(|c| c.offset),
            "bound_ns": clock.map(|c| c.bound),
        }),
    );
}

/// An input's committed flow.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Flow {
    /// The digest of the definition a strict majority of the engine voters
    /// reads.
    pub digest: u64,
    /// The definition, when the leader that entered it read that flow.
    pub definition: Option<String>,
}

/// The observations committed so far, as the state holds them.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Observed {
    /// The timing from each apply point on.
    pub timing: Vec<(u64, Timing)>,
    /// The timing the set started with: the first timing entry, or the
    /// latest `Restart`'s, which enters it again. Never pruned: the
    /// member flows publish their write lateness and earliest commit from
    /// it, and a replica that starts later takes it.
    pub starting: Option<Timing>,
    /// Each value the largest any timing entered had. Never pruned: a
    /// voter whose log lags may still decide ticks under a timing that a
    /// later one replaced long ago.
    pub largest: Option<Timing>,
    /// Each input's state from each apply point on.
    pub live: BTreeMap<u16, Vec<(u64, bool)>>,
    /// Each input's readable history, in ns, from each apply point on.
    pub history: BTreeMap<u16, Vec<(u64, u64)>>,
    /// Each input's flow from each apply point on.
    pub flow: BTreeMap<u16, Vec<(u64, Flow)>>,
    /// The voters whose clock the leader judged off the others'.
    pub clock_out: BTreeSet<NodeId>,
    /// The engine replicas' rank order from each apply point on, best
    /// first.
    pub baselines: Vec<(u64, crate::baseline::Named)>,
    /// The restart empty that formed the group, if one did: why, when its
    /// proposer formed it and the instant its engines start from, in ns.
    pub restarted: Option<(crate::restart::Cause, u64, u64)>,
    /// The lane's build on its followed inputs, once recorded. Never
    /// pruned: a replica that starts later builds on it, whatever flows
    /// were entered since. A decision on the entry that gave it moves it.
    pub built: Option<Built>,
    /// The input, apply point and digest of the flow each `InputFlow`
    /// entry gave, and how often a decision restamped it, by log index of
    /// its latest stamp, kept while its flow is: a decision on a late one
    /// moves or drops that flow.
    pub entered: BTreeMap<u64, (u16, u64, u64, u8)>,
    /// The apply points of the command entries this replica held back past
    /// them, unresolved, by log index: as of its last tick read, and those
    /// an entry has put behind that tick since. The function state lacks
    /// them: a replica that takes this snapshot holds them back too, until
    /// the leader decides each.
    pub held_back: BTreeMap<u64, u64>,
    /// The NMOS registrar's ordinal and pod address, and the TAI stamp
    /// of the entry that named it, later than every earlier one's.
    pub registrar: Option<(u32, String, u64)>,
    /// What a registrar last recorded as registered: `None` until one
    /// records it or a second registrar is named, which may succeed one
    /// that registered without recording it, so it heartbeats first.
    pub registered: Option<Vec<(String, String, String)>>,
    /// What IS-05 commands made of each NMOS port, by command name.
    pub connections: BTreeMap<String, Connection>,
    /// The IS-12 property values written, by the object's role path, the
    /// property's level and its index, as JSON. With `resets` they encode
    /// to at most [`PROPERTY_BYTES`].
    pub properties: BTreeMap<(Vec<String>, u16, u16), String>,
    /// The stamp E of the entry that last reset each IS-12 monitor's
    /// counters, by its role path.
    pub resets: BTreeMap<Vec<String>, u64>,
}

/// How long before the tick reduced through the activation then in force is
/// kept: past the arming window, the most a reducer runs ahead of the clock.
const ACTIVE_NS: u64 = mfdk_time::W_ARM_NS + mfdk_time::W_ARM_NS / 2;

/// What IS-05 commands made of an NMOS port: the staged parameters of the
/// last one admitted, set at its commit, and from each apply point on the
/// parameters and the activation of one applied there, each the JSON the
/// command carries.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Connection {
    pub staged: Option<String>,
    pub active: Vec<(u64, (String, String))>,
}

/// A port's activations: each one's apply point, params and activation.
type Active = Vec<(u64, (String, String))>;

/// The activations in force and scheduled at a tick, and the liveness of
/// each input, which an activation raises.
pub(crate) struct Activations {
    active: BTreeMap<String, Active>,
    live: BTreeMap<u16, Vec<(u64, bool)>>,
}

impl Connection {
    /// The parameters and activation in force at `t`, with their apply
    /// point.
    pub fn active_at(&self, t: u64) -> Option<(u64, &(String, String))> {
        let i = self.active.partition_point(|(a, _)| *a <= t);
        i.checked_sub(1)
            .map(|i| (self.active[i].0, &self.active[i].1))
    }
}

/// The parameters and the activation of an IS-05 command's arguments, and
/// the input it connects.
fn is05_args(args: &[u8]) -> Option<(String, serde_json::Value, Option<u16>)> {
    let mut v: serde_json::Value = serde_json::from_slice(args).ok()?;
    let params = v.get("params").filter(|p| p.is_object())?.to_string();
    let input = v["input"].as_u64().and_then(|i| i.try_into().ok());
    Some((params, v["activation"].take(), input))
}

/// Whether the IS-05 command of the arguments `args` activates what is
/// staged, at once or later, rather than staging alone.
pub(crate) fn activates(args: &[u8]) -> bool {
    is05_args(args).is_some_and(|(_, a, _)| a.is_object())
}

/// A lane's build on its followed inputs: the apply point of the entry
/// that gave the last of them a flow, and each one's flow there, in the
/// order of the followed inputs.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Built {
    pub at: u64,
    pub flows: Vec<Flow>,
}

/// Whether the flow definitions `a` and `b` of one digest differ in what
/// that digest leaves out and a reader's timing depends on: the flow id, or
/// the tags, which carry the write lateness and how members are merged.
pub(crate) fn retimed(a: &str, b: &str) -> bool {
    let read = |def| {
        let def: Option<serde_json::Value> = serde_json::from_str(def).ok();
        def.map(|d| (d["id"].clone(), d["tags"].clone()))
    };
    a != b && read(a) != read(b)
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

fn at<T>(schedule: &[(u64, T)], t: u64) -> Option<&T> {
    let i = schedule.partition_point(|(a, _)| *a <= t);
    i.checked_sub(1).map(|i| &schedule[i].1)
}

impl Observed {
    /// Stages the parameters the IS-05 command `name` carries in `args`,
    /// at its admission. Arguments that do not decode change nothing, on
    /// every replica alike.
    pub fn stage(&mut self, name: &str, args: &[u8]) {
        if let Some((params, ..)) = is05_args(args) {
            self.connections.entry(name.into()).or_default().staged = Some(params);
        }
    }

    /// Makes active, from `at` on, the parameters the IS-05 command `name`
    /// carries in `args` when it asks for an activation; one that only
    /// stages changes nothing. The `input` a receiver's arguments name is up
    /// from `at` on: what was observed of the flow it leaves says nothing
    /// of the one it reads from there. Returns that input, when the entry
    /// that says so was made here.
    pub fn activate(&mut self, name: &str, args: &[u8], at: u64) -> Option<u16> {
        let mut raised = None;
        if let Some((params, activation, input)) = is05_args(args).filter(|(_, a, _)| a.is_object())
        {
            let active = &mut self.connections.entry(name.into()).or_default().active;
            // A restore after a fault applies it again at the same point.
            active.retain(|(a, _)| *a != at);
            keep(active, at, (params, activation.to_string()));
            let live = input.and_then(|i| self.live.get_mut(&i));
            // An observation that applies there stands, whichever of the
            // two a replica applies first.
            if let Some(live) = live.filter(|l| l.iter().all(|(a, _)| *a != at)) {
                keep(live, at, true);
                raised = input;
            }
        }
        raised
    }

    /// What [`Observed::activate`] writes, to undo it by.
    pub(crate) fn activations(&self) -> Activations {
        let active = |(name, c): (&String, &Connection)| (name.clone(), c.active.clone());
        Activations {
            active: self.connections.iter().map(active).collect(),
            live: self.live.clone(),
        }
    }

    /// Undoes every activation since `before` was taken, which raised the
    /// inputs `raised` at their apply points: a fault voided them. What was
    /// staged and observed since stays, as neither follows from them.
    pub(crate) fn undo(&mut self, mut before: Activations, raised: &[(u16, u64)]) {
        for (name, c) in &mut self.connections {
            c.active = before.active.remove(name).unwrap_or_default();
        }
        for (input, at) in raised {
            let live = self.live.entry(*input).or_default();
            if let Some(i) = live.iter().position(|e| *e == (*at, true)) {
                live.remove(i);
            }
        }
        // Those from before that were pruned meanwhile are in force again.
        for (input, earlier) in before.live {
            let live = self.live.entry(input).or_default();
            let since = std::mem::replace(live, earlier);
            for (at, on) in since {
                if !live.contains(&(at, on)) {
                    keep(live, at, on);
                }
            }
        }
    }

    /// Applies the IS-12 write in `args` of an entry stamped `e_ns`, and
    /// says whether it changed what is held. A write past [`VALUE_BYTES`]
    /// or [`PROPERTY_BYTES`] is refused with its code and changes nothing.
    /// Whether the object exists is not asked: engines of two releases
    /// hold two models.
    pub fn is12(&mut self, args: &[u8], e_ns: u64) -> Result<bool, &'static str> {
        match postcard::from_bytes(args).map_err(|_| "malformed")? {
            Is12::Set {
                path,
                property: (level, index),
                value,
            } => {
                if value.len() > VALUE_BYTES {
                    return Err("too_large");
                }
                let key = (path, level, index);
                let old = self.properties.insert(key.clone(), value);
                if self.is12_full() {
                    match old {
                        Some(old) => self.properties.insert(key, old),
                        None => self.properties.remove(&key),
                    };
                    return Err("too_large");
                }
                Ok(old.as_ref() != self.properties.get(&key))
            }
            Is12::Reset { path } => {
                let old = self.resets.insert(path.clone(), e_ns);
                if self.is12_full() {
                    match old {
                        Some(old) => self.resets.insert(path, old),
                        None => self.resets.remove(&path),
                    };
                    return Err("too_large");
                }
                Ok(true)
            }
        }
    }

    fn is12_full(&self) -> bool {
        size(&(&self.properties, &self.resets)) > PROPERTY_BYTES
    }

    /// Records the registrar a `Registrar` entry stamped `e_ns` names.
    /// Its stamp is raised past the previous registrar's, so the
    /// documents' versions never go back across a takeover.
    pub fn registrar(&mut self, ordinal: u32, pod_ip: String, e_ns: u64) {
        let after = self.registrar.as_ref().map_or(0, |(_, _, at)| at + 1);
        if self.registrar.is_some() {
            self.registered.get_or_insert_default();
        }
        self.registrar = Some((ordinal, pod_ip, e_ns.max(after)));
    }

    fn enter(&mut self, at: u64, timing: Timing) {
        keep(&mut self.timing, at, timing);
        self.largest = Some(self.largest.map_or(timing, |t| t.max(timing)));
    }

    /// Records `body` if it is an observation, a clock verdict or a rank
    /// order.
    pub fn apply(&mut self, body: &Body) {
        match body {
            Body::Timing { timing, apply_ns } => {
                self.starting.get_or_insert(*timing);
                self.enter(*apply_ns, *timing);
            }
            Body::Restart {
                timing,
                start_ns,
                formed_ns,
                cause,
            } => {
                self.starting = Some(*timing);
                self.enter(*start_ns, *timing);
                self.restarted = Some((*cause, *formed_ns, *start_ns));
            }
            Body::InputLiveness {
                input,
                live,
                apply_ns,
            } => keep(self.live.entry(*input).or_default(), *apply_ns, *live),
            Body::InputHistory {
                input,
                history_ns,
                apply_ns,
            } => keep(
                self.history.entry(*input).or_default(),
                *apply_ns,
                *history_ns,
            ),
            Body::InputFlow {
                input,
                digest,
                definition,
                apply_ns,
            } => {
                let flow = Flow {
                    digest: *digest,
                    definition: definition.clone(),
                };
                keep(self.flow.entry(*input).or_default(), *apply_ns, flow);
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
        at(&self.timing, t).copied()
    }

    /// Whether `input` is up for a tick that starts at `t`: from an
    /// entry's apply point on, a down input's fill is state.
    pub fn live_at(&self, input: u16, t: u64) -> bool {
        self.live
            .get(&input)
            .and_then(|s| at(s, t))
            .is_none_or(|l| *l)
    }

    /// The readable history of `input`'s flow, in ns, for a tick that
    /// starts at `t`, once one was committed.
    pub fn history_at(&self, input: u16, t: u64) -> Option<u64> {
        self.history.get(&input).and_then(|s| at(s, t)).copied()
    }

    /// The flow `input` reads for a tick that starts at `t`, once one was
    /// committed.
    pub fn flow_at(&self, input: u16, t: u64) -> Option<&Flow> {
        self.flow.get(&input).and_then(|s| at(s, t))
    }

    /// The largest margin `floor` gives an input's committed flow, of
    /// the flow in force at `t` and those scheduled after it: a flow
    /// another replaced by `t` counts no more. `floor` reads the flow's
    /// definition where the entry carried one, so every replica computes
    /// it alike from the log.
    pub fn floors(&self, t: u64, floor: impl Fn(u16, Option<&str>) -> Floor) -> Floors {
        let mut floors = Floors::default();
        for (&input, schedule) in &self.flow {
            let from = schedule.partition_point(|(a, _)| *a <= t).saturating_sub(1);
            for (_, flow) in &schedule[from..] {
                let f = floor(input, flow.definition.as_deref());
                let to = match f.tagged {
                    true => &mut floors.tagged,
                    false => &mut floors.untagged,
                };
                *to = (*to).max(f.m);
            }
        }
        floors
    }

    /// The input observations the leader enters at `apply_ns`, from the
    /// engines' input records ([`crate::contact::Contact::input_records`])
    /// when `engines` engine voters are counted:
    ///
    /// - `InputHistory` where the least history over the records differs
    ///   from the one in force at `apply_ns`;
    /// - `InputFlow` where a strict majority of the counted engines reads a
    ///   flow other than the one in force at `apply_ns`. `own` gives the
    ///   leader's definition of an input when its own flow has the digest
    ///   asked for; without it the entry carries the digest alone. A flow
    ///   of the same digest is entered again when `own` gives one of
    ///   another id or other tags than the one in force, as its write
    ///   lateness or its merge can differ and the margin floor with them,
    ///   or the one in force has none: a replica that starts while the
    ///   input is closed has the fill from the entry alone.
    ///
    /// Each engine votes once per input: records of one engine that name
    /// two flows count for neither. A value scheduled past `apply_ns` is
    /// compared once it is in force.
    pub fn input_entries(
        &self,
        records: &[(NodeId, InputRecord)],
        engines: usize,
        own: impl Fn(u16, u64) -> Option<String>,
        apply_ns: u64,
    ) -> Vec<Body> {
        // Per input and engine: the least history and the one digest.
        let mut votes: BTreeMap<(u16, NodeId), (u64, Option<u64>)> = BTreeMap::new();
        for (voter, r) in records {
            votes
                .entry((r.input, *voter))
                .and_modify(|(h, d)| {
                    *h = (*h).min(r.history_ns);
                    *d = d.filter(|d| *d == r.flow);
                })
                .or_insert((r.history_ns, Some(r.flow)));
        }
        let inputs: BTreeSet<u16> = votes.keys().map(|(input, _)| *input).collect();
        let mut entries = Vec::new();
        for input in inputs {
            let of = || {
                votes
                    .range((input, 0)..=(input, NodeId::MAX))
                    .map(|(_, v)| v)
            };
            let last_history = self.history.get(&input).and_then(|s| at(s, apply_ns));
            let least = of().map(|(h, _)| *h).min();
            if let Some(history_ns) = least.filter(|h| last_history != Some(h)) {
                entries.push(Body::InputHistory {
                    input,
                    history_ns,
                    apply_ns,
                });
            }
            let digests: Vec<u64> = of().filter_map(|(_, d)| *d).collect();
            let last = self.flow_at(input, apply_ns);
            let changed = |d: &u64| {
                last.is_none_or(|f| {
                    f.digest != *d
                        || own(input, *d).is_some_and(|new| {
                            (f.definition.as_deref()).is_none_or(|old| retimed(old, &new))
                        })
                })
            };
            if let Some(digest) = majority(&digests, engines).filter(changed) {
                entries.push(Body::InputFlow {
                    input,
                    digest,
                    definition: own(input, digest),
                    apply_ns,
                });
            }
        }
        entries
    }

    /// Checks the supplied windows against committed histories at `t`.
    /// Returns the least spare history, or the first input short of its
    /// window plus the resync budget. Unknown histories impose no bound.
    /// The runtime checks each input separately so a short input can
    /// take its declared fill while the others replay.
    pub fn join_history(
        &self,
        t: u64,
        windows: impl IntoIterator<Item = (u16, u64)>,
    ) -> Result<u64, HistoryShort> {
        let mut least = u64::MAX;
        for (input, window) in windows {
            let Some(have) = self.history_at(input, t) else {
                continue;
            };
            // A window too large to add the budget to needs more than any
            // history holds.
            let need = window.checked_add(RESYNC_NS);
            if need.is_none_or(|n| have < n) {
                let need = need.unwrap_or(u64::MAX);
                return Err(HistoryShort { input, need, have });
            }
            least = least.min(have - window);
        }
        Ok(least)
    }

    /// The `InputFlow` entry at log `index` gave `input` the flow of
    /// `digest` from `apply_ns`.
    pub fn entered(&mut self, index: u64, input: u16, apply_ns: u64, digest: u64) {
        self.entered.insert(index, (input, apply_ns, digest, 0));
    }

    /// Whether the build is on the flow of `digest` that `input`, one of
    /// `followed`, reads from `at`.
    pub fn built_on(&self, followed: &[u16], input: u16, at: u64, digest: u64) -> bool {
        let position = followed.iter().position(|&f| f == input);
        let on = |b: &Built| b.at == at && position.is_some_and(|p| b.flows[p].digest == digest);
        self.built.as_ref().is_some_and(on)
    }

    /// How often a decision restamped the flow the build is on, of an
    /// input in `followed`.
    pub fn restamps(&self, followed: &[u16]) -> u8 {
        let on = |&&(input, at, digest, _): &&(u16, u64, u64, u8)| {
            self.built_on(followed, input, at, digest)
        };
        (self.entered.values().filter(on))
            .map(|e| e.3)
            .max()
            .unwrap_or(0)
    }

    /// The log indices of the `InputFlow` entries the build is on, of the
    /// inputs `followed` take: those that build the lane.
    pub fn building(&self, followed: &[u16]) -> Vec<u64> {
        let on = |(_, &(input, at, digest, _))| self.built_on(followed, input, at, digest);
        self.entered
            .iter()
            .filter(|e| on(*e))
            .map(|(&i, _)| i)
            .collect()
    }

    /// The leader's decision, entered at log `index`, on the `InputFlow`
    /// entry at log index `of`, false if `of` entered no flow kept here.
    /// A restamp moves the flow to its new apply point, the decision
    /// entry's from then on, and a void drops it. Where the build was on
    /// that flow, a restamp moves the build to its apply point, and a void
    /// records it anew on `followed`.
    pub fn decide_flow(
        &mut self,
        of: u64,
        index: u64,
        verdict: Option<&Verdict>,
        followed: &[u16],
    ) -> bool {
        let Some(&(input, at, digest, _)) = self.entered.get(&of) else {
            return false;
        };
        let to = match verdict {
            Some(&Verdict::Restamp { apply_ns, count }) => Some((apply_ns, count)),
            Some(Verdict::Void(_)) => None,
            _ => return true,
        };
        let schedule = self.flow.entry(input).or_default();
        let Some(i) = schedule
            .iter()
            .position(|(a, f)| *a == at && f.digest == digest)
        else {
            return true;
        };
        let (_, flow) = schedule.remove(i);
        self.entered.remove(&of);
        if let Some((to, count)) = to {
            keep(schedule, to, flow);
            self.entered.insert(index, (input, to, digest, count));
        }
        if self.built_on(followed, input, at, digest) {
            let flows = |to| {
                (followed.iter().map(|&i| self.flow_at(i, to).cloned())).collect::<Option<Vec<_>>>()
            };
            let built = to.and_then(|(to, _)| Some((to, flows(to)?)));
            self.built = built.map(|(at, flows)| Built { at, flows });
        }
        self.record_build(followed);
        true
    }

    /// Records the build once each input in `followed` has a flow with its
    /// definition: at the latest of their apply points, as the entries
    /// that gave them apply in log order. The leader enters a followed
    /// flow that does not pass without its definition, so the first
    /// record is the build. A later flow does not move it. The build is
    /// on each input's flow in force at its apply point, so a flow entered
    /// later that applies there or before it, after the flow the build
    /// is on, takes that input's place.
    pub fn record_build(&mut self, followed: &[u16]) {
        if followed.is_empty() {
            return;
        }
        if let Some(b) = &self.built {
            // A flow pruned past keeps its place: none applied since.
            let flows = (followed.iter().zip(&b.flows))
                .map(|(&input, kept)| self.flow_at(input, b.at).unwrap_or(kept).clone())
                .collect();
            self.built = Some(Built { at: b.at, flows });
            return;
        }
        let last = |input| {
            self.flow
                .get(input)?
                .last()
                .filter(|(_, f)| f.definition.is_some())
        };
        let Some(lasts) = followed.iter().map(last).collect::<Option<Vec<_>>>() else {
            return;
        };
        self.built = Some(Built {
            at: lasts.iter().map(|(at, _)| *at).max().unwrap_or(0),
            flows: lasts.into_iter().map(|(_, f)| f.clone()).collect(),
        });
    }

    /// Drops the changes that no tick from `through` on reads: the state
    /// computes no earlier tick.
    pub fn prune(&mut self, through: u64) {
        prune(&mut self.timing, through);
        prune(&mut self.baselines, through);
        for s in self.live.values_mut() {
            prune(s, through);
        }
        for s in self.flow.values_mut() {
            prune(s, through);
        }
        for s in self.history.values_mut() {
            prune(s, through);
        }
        for c in self.connections.values_mut() {
            // Served by the clock, which a singleton reduces ahead of.
            prune(&mut c.active, through.saturating_sub(ACTIVE_NS));
        }
        let flow = &self.flow;
        self.entered.retain(|_, (input, at, digest, _)| {
            let kept = |(a, f): &(u64, Flow)| a == at && f.digest == *digest;
            flow.get(input).is_some_and(|s| s.iter().any(kept))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A restore after a fault applies an activation again at its apply
    // point: the port holds it once, as a replica that never faulted does.
    #[test]
    fn an_activation_applied_again_at_its_point_is_kept_once() {
        let mut o = Observed::default();
        let args = br#"{"params":{},"activation":{"mode":"m"},"input":0}"#;
        o.activate("p", args, 5);
        let once = o.clone();
        o.activate("p", args, 5);
        assert_eq!(o.connections["p"].active.len(), 1);
        assert_eq!(o.connections, once.connections);
    }

    const TAU: u64 = 20 * MS;
    const FLOOR: Requirement = Requirement {
        w: 8 * MS,
        g: 2 * MS,
        m: 4 * MS,
    };
    /// The raise allowance.
    const Y: u64 = 10 * MS;

    // The values, resets and their paths together stay within the bound,
    // whatever is written: a write past it is refused and leaves what was
    // held, a new object's and a longer value's alike, while one that
    // shrinks a value is taken and makes room.
    #[test]
    fn is12_writes_stay_within_their_bound() {
        let mut o = Observed::default();
        let path = |i: usize| vec!["root".to_owned(), format!("worker-{i:04}")];
        let set = |i, n: usize| {
            postcard::to_stdvec(&Is12::Set {
                path: path(i),
                property: (1, 6),
                value: "1".repeat(n),
            })
            .unwrap()
        };
        let reset = |i| postcard::to_stdvec(&Is12::Reset { path: path(i) }).unwrap();
        let held = (0..1000)
            .take_while(|i| o.is12(&set(*i, 500), 1).is_ok())
            .count();
        let resets = (0..1000)
            .take_while(|i| o.is12(&reset(*i), 1).is_ok())
            .count();
        assert!(held > 50 && resets > 0, "{held} {resets}");
        assert!(size(&(&o.properties, &o.resets)) <= PROPERTY_BYTES);
        let full = o.clone();
        assert_eq!(o.is12(&set(held, 500), 2), Err("too_large"));
        assert_eq!(o.is12(&set(0, VALUE_BYTES), 2), Err("too_large"));
        assert_eq!(o.is12(&reset(resets), 2), Err("too_large"));
        assert_eq!(o.is12(&reset(resets)[..3], 2), Err("malformed"));
        assert_eq!(o, full);
        assert_eq!(o.is12(&set(0, 1), 2), Ok(true));
        assert_eq!(o.is12(&set(0, 1), 2), Ok(false));
        assert_eq!(o.is12(&reset(resets), 2), Ok(true));
    }

    // At the floor M + D + w is 4 + 10 + 8 = 22 ms, so the allowance lets
    // it reach 32 ms. A raise past that enters up to it, w first: the set
    // runs on at the capped values, never held. A w raise shrinks D, so
    // with w at 17 ms (D 3 ms) M reaches 12 ms. Once capped nothing more
    // enters, and a requirement within the allowance enters whole.
    #[test]
    fn a_raise_past_the_allowance_enters_up_to_it() {
        let mut t = Timings::new(FLOOR, TAU, true, 1, Y);
        let current = derive(FLOOR, TAU, true).unwrap();
        let late = |r: Requirement| [(1, r)];
        let m = t.observe(
            Some(current),
            &late(Requirement {
                m: 20 * MS,
                ..FLOOR
            }),
            Floors::default(),
            |_| true,
            0,
        );
        assert!(m.capped);
        assert_eq!(m.to.map(|t| (t.m, t.w)), Some((14 * MS, 8 * MS)));
        let both = Requirement {
            w: 17 * MS,
            m: 20 * MS,
            ..FLOOR
        };
        let wm = t.observe(Some(current), &late(both), Floors::default(), |_| true, 0);
        assert_eq!(
            wm.to.map(|t| (t.m, t.d, t.w)),
            Some((12 * MS, 3 * MS, 17 * MS))
        );
        let at_cap = t.observe(wm.to, &late(both), Floors::default(), |_| true, 0);
        assert_eq!((at_cap.to, at_cap.capped), (None, true));
        let within = t.observe(
            Some(current),
            &late(Requirement {
                m: 14 * MS,
                ..FLOOR
            }),
            Floors::default(),
            |_| true,
            0,
        );
        assert_eq!(
            (within.to.map(|t| t.m), within.capped),
            (Some(14 * MS), false)
        );
    }

    // At a 60 ms tick D stays 10 ms, so a w raise costs its whole size:
    // with M + D + w at 22 ms and the allowance at 32 ms, w enters up to
    // 18 ms and M stays, though M alone would have fitted 10 ms more.
    #[test]
    fn a_raise_enters_w_before_m() {
        let tau = 60 * MS;
        let mut t = Timings::new(FLOOR, tau, true, 1, Y);
        let current = derive(FLOOR, tau, true).unwrap();
        let both = Requirement {
            w: 30 * MS,
            m: 20 * MS,
            ..FLOOR
        };
        let o = t.observe(Some(current), &[(1, both)], Floors::default(), |_| true, 0);
        assert!(o.capped);
        assert_eq!(o.to.map(|t| (t.m, t.w)), Some((4 * MS, 18 * MS)));
    }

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

    // A w that leaves a video tick less than the least hold enters up to the
    // longest that leaves it, whether it was measured just above or past the
    // tick, and its engine is alarmed. The allowance does not stop such a w
    // where D + w is a whole tick from the start, as at 60 Hz and above.
    #[test]
    fn a_window_past_the_longest_enters_up_to_it() {
        for tau in [40 * MS, 20 * MS, 16_683_333, 8_333_333] {
            let floor = Requirement {
                w: mfdk_time::starting_window(tau, false),
                ..FLOOR
            };
            let current = derive(floor, tau, true).unwrap();
            let longest = tau - mfdk_time::MIN_HOLD_NS;
            let raise = |w| {
                let mut t = Timings::new(floor, tau, true, 1, 50 * MS);
                let high = [(1, floor), (2, Requirement { w, ..floor })];
                let seen = t.observe(Some(current), &high, Floors::default(), |_| true, 0);
                let in_force = seen.to.unwrap_or(current);
                ((in_force.w, in_force.d), seen.exceeds, seen.capped)
            };
            let entered = (longest, mfdk_time::MIN_HOLD_NS);
            assert_eq!(raise(longest), (entered, vec![], false));
            for w in [longest + 1, tau - 1, tau, tau + 4 * MS] {
                assert_eq!(raise(w), (entered, vec![2], true));
            }
            let past = Requirement {
                w: longest + 1,
                ..floor
            };
            assert_eq!(derive(past, tau, true), None);
            assert_eq!(derive(past, tau, false).unwrap().d, 10 * MS);
        }
    }

    #[test]
    fn the_first_timing_is_the_floor() {
        let mut t = Timings::new(FLOOR, TAU, true, 1, Y);
        let first = t.observe(None, &[], Floors::default(), |_| true, 0);
        assert_eq!(first.to, derive(FLOOR, TAU, true));
    }

    // A raise enters at once; a lower requirement enters only after it
    // held for 300 s, and never below the floor.
    #[test]
    fn a_raise_enters_at_once_and_a_lowering_after_300_s() {
        let mut t = Timings::new(FLOOR, TAU, true, 1, Y);
        let current = derive(FLOOR, TAU, true).unwrap();
        let high = [(
            1,
            Requirement {
                w: 12 * MS,
                ..FLOOR
            },
        )];
        let raised = t
            .observe(Some(current), &high, Floors::default(), |_| true, 0)
            .to
            .unwrap();
        assert_eq!(raised.w, 12 * MS);
        let low = [(1, Requirement { w: MS, ..FLOOR })];
        let unchanged = Observation::default();
        assert_eq!(
            t.observe(Some(raised), &low, Floors::default(), |_| true, MS),
            unchanged
        );
        let before = MS + STABLE_NS - 1;
        assert_eq!(
            t.observe(Some(raised), &low, Floors::default(), |_| true, before),
            unchanged
        );
        let after = MS + STABLE_NS;
        let lowered = t.observe(Some(raised), &low, Floors::default(), |_| true, after);
        assert_eq!(lowered.to, Some(current));
    }

    // A lowering of M enters in steps of the catch-up budget less one
    // tick, each after the requirement held below it for 300 s: a lane
    // computes the ticks a lowering brings due at once back to back, and
    // on top of a replica already one tick behind they stay within its
    // budget. Video at 100/1 and below has a budget of one tick, so M is
    // never lowered there; audio at ticks of 200 ms falls one tick a step,
    // at 1 ms ticks nine.
    #[test]
    fn a_lowering_of_the_margin_keeps_a_lagging_lane_within_its_budget() {
        use mfdk_rt::schedule::catch_up_budget;
        use mfdk_time::Rate;
        let rows = [
            // rate, block, video, the steps M falls by in ticks
            ((5, 1), 1, true, &[][..]),
            ((50, 1), 1, true, &[]),
            ((120, 1), 1, true, &[1, 1, 1, 1, 1, 1]),
            ((48000, 1), 9600, false, &[1, 1, 1, 1, 1, 1]),
            ((48000, 1), 48, false, &[9, 9, 9, 9, 9, 9]),
        ];
        for ((n, d), block, video, steps) in rows {
            let rate = Rate::new(n, d).unwrap();
            let budget = catch_up_budget(rate, block, !video).unwrap();
            let tau = 1_000_000_000 * d as u64 * block / n as u64;
            let floor = Requirement { w: 0, g: 0, m: MS };
            let mut t = Timings::new(floor, tau, video, budget, 1_000_000 * MS);
            let start = derive(floor, tau, video).unwrap();
            let high = [(
                1,
                Requirement {
                    m: MS + 54 * tau + tau / 2,
                    ..floor
                },
            )];
            let mut current = t
                .observe(Some(start), &high, Floors::default(), |_| true, 0)
                .to
                .unwrap();
            let mut fell = Vec::new();
            for k in 1..=6 {
                let mut at = |now| {
                    t.observe(
                        Some(current),
                        &[(1, floor)],
                        Floors::default(),
                        |_| true,
                        now,
                    )
                    .to
                };
                assert_eq!(at((k - 1) * 2 * STABLE_NS + 1), None, "{n}/{d}");
                let Some(to) = at((k - 1) * 2 * STABLE_NS + 1 + STABLE_NS) else {
                    continue;
                };
                let ticks = (current.m - to.m).div_ceil(tau);
                assert!(
                    ticks < budget,
                    "{n}/{d}: {ticks} ticks at once on one behind"
                );
                fell.push((current.m - to.m) / tau);
                current = to;
            }
            assert_eq!(fell, steps, "{n}/{d}, budget {budget}");
        }
    }

    // With a budget of one tick M never falls, so an M below the timing
    // in force alone keeps no wait: once w is back, a later fall of w
    // enters 300 s after it, not at once on the time M spent below.
    #[test]
    fn a_margin_that_cannot_fall_keeps_no_wait_for_w() {
        let floor = Requirement { w: 0, g: 0, m: MS };
        let tau = 20 * MS;
        let mut t = Timings::new(floor, tau, true, 1, 1_000_000 * MS);
        let start = derive(floor, tau, true).unwrap();
        let high = [(
            1,
            Requirement {
                w: 5 * MS,
                g: 0,
                m: MS + 3 * tau,
            },
        )];
        let current = t
            .observe(Some(start), &high, Floors::default(), |_| true, 0)
            .to
            .unwrap();
        let mut at = |r: Requirement, now| {
            t.observe(Some(current), &[(1, r)], Floors::default(), |_| true, now)
                .to
        };
        let m_only = Requirement {
            w: current.w,
            g: current.g,
            m: MS,
        };
        assert_eq!(at(floor, 1), None);
        assert_eq!(at(m_only, 2), None);
        assert_eq!(at(m_only, 2 + 2 * STABLE_NS), None);
        let dropped = 3 + 2 * STABLE_NS;
        assert_eq!(at(floor, dropped), None, "w fell at once");
        assert_eq!(at(floor, dropped + STABLE_NS - 1), None);
        let lowered = at(floor, dropped + STABLE_NS).expect("w falls after 300 s");
        assert!(
            lowered.w < current.w && lowered.m == current.m,
            "{lowered:?}"
        );
    }

    // Each value waits its own 300 s below the timing in force: one that
    // fell later, or came back to it meanwhile, falls no sooner on the
    // time another spent below.
    #[test]
    fn each_value_waits_its_own_300_s() {
        let floor = Requirement { w: 0, g: 0, m: MS };
        let (tau, s, sec) = (20 * MS, STABLE_NS, 1000 * MS);
        let mut t = Timings::new(floor, tau, true, 2, 1_000_000 * MS);
        let start = derive(floor, tau, true).unwrap();
        let high = Requirement {
            w: 5 * MS,
            g: 2 * MS,
            m: MS + 3 * tau,
        };
        let current = t
            .observe(Some(start), &[(1, high)], Floors::default(), |_| true, 0)
            .to
            .unwrap();
        assert!(current.w > 0 && current.g > 0 && current.m > MS + tau);
        // Which of w, g and M an entry lowers.
        let mut at = |r: Requirement, now| {
            t.observe(Some(current), &[(1, r)], Floors::default(), |_| true, now)
                .to
                .map(|to| (to.w < current.w, to.g < current.g, to.m < current.m))
        };
        let held = Requirement {
            w: current.w,
            g: current.g,
            m: current.m,
        };
        let (w, g, m) = (
            Some((true, false, false)),
            Some((false, true, false)),
            Some((false, false, true)),
        );
        // M below first, w 1 s later, g 2 s later: each falls 300 s after
        // it dropped, alone.
        assert_eq!(at(Requirement { m: MS, ..held }, 0), None);
        assert_eq!(
            at(
                Requirement {
                    w: 0,
                    m: MS,
                    ..held
                },
                sec
            ),
            None
        );
        assert_eq!(at(floor, 2 * sec), None);
        assert_eq!(at(floor, s - 1), None);
        assert_eq!(at(floor, s), m);
        assert_eq!(at(floor, sec + s - 1), None);
        assert_eq!(at(floor, sec + s), w);
        assert_eq!(at(floor, 2 * sec + s), g);
        // The other way round: g, then w 1 s later, then M 2 s later.
        let t0 = 3 * s;
        assert_eq!(at(held, t0 - 1), None);
        assert_eq!(at(Requirement { g: 0, ..held }, t0), None);
        assert_eq!(at(Requirement { g: 0, w: 0, ..held }, t0 + sec), None);
        assert_eq!(at(floor, t0 + 2 * sec), None);
        assert_eq!(at(floor, t0 + s), g);
        assert_eq!(at(floor, t0 + sec + s), w);
        assert_eq!(at(floor, t0 + 2 * sec + s), m);
        // w and g come back while M waits: M falls on its own wait, w and g
        // only 300 s after they fell again.
        let t0 = 6 * s;
        assert_eq!(at(held, t0 - 1), None);
        assert_eq!(at(floor, t0), None);
        assert_eq!(at(Requirement { m: MS, ..held }, t0 + s / 3), None);
        assert_eq!(at(floor, t0 + s / 2), None);
        assert_eq!(at(floor, t0 + s), m);
        assert_eq!(at(floor, t0 + s / 2 + s - 1), None);
        assert_eq!(at(floor, t0 + s / 2 + s), Some((true, true, false)));
    }

    #[test]
    fn a_raise_past_the_checks_is_refused_and_alarmed() {
        let mut t = Timings::new(FLOOR, TAU, true, 1, Y);
        let current = derive(FLOOR, TAU, true).unwrap();
        let high = [(2, Requirement { g: 9 * MS, ..FLOOR })];
        let fits = |t: &Timing| 2 * t.g < 10 * MS;
        let refused = Observation {
            to: None,
            exceeds: vec![2],
            capped: true,
        };
        assert_eq!(
            t.observe(Some(current), &high, Floors::default(), fits, 0),
            refused
        );
        // No timing at all: a margin past the arrival windows' span.
        let unbounded = [(
            2,
            Requirement {
                m: u64::MAX,
                ..FLOOR
            },
        )];
        assert_eq!(
            t.observe(Some(current), &unbounded, Floors::default(), |_| true, 0),
            refused
        );
    }

    // 1 requires w = 12 ms, which fits, 3 requires 30 ms, which does not:
    // w rises to 12 ms, and only 3 is alarmed.
    #[test]
    fn an_engine_past_the_checks_costs_only_its_own_slot() {
        let mut t = Timings::new(FLOOR, TAU, true, 1, Y);
        let current = derive(FLOOR, TAU, true).unwrap();
        let fits = |t: &Timing| t.w <= 16 * MS;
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
        let seen = t.observe(Some(current), &required, Floors::default(), fits, 0);
        assert_eq!(seen.to.map(|t| t.w), Some(12 * MS));
        assert_eq!(seen.exceeds, [3]);
    }

    // At 50/1 12 ms needed beside w leave it 8 ms of the tick and 11 ms
    // 9 ms. 1 ms leaves no more than the least hold does, and 13 ms, more
    // than the starting w left, that starting w. A longer requirement enters
    // up to there. A w in force past it stands while an engine requires it.
    // An audio hold takes nothing from w.
    #[test]
    fn a_window_enters_up_to_what_is_needed_beside_it() {
        let floor = Requirement { w: 8 * MS, ..FLOOR };
        let raised = |(needed, video), from, w| {
            let mut t = Timings::new(floor, TAU, video, 1, 50 * MS).beside(needed * MS);
            let current = derive(Requirement { w: from, ..floor }, TAU, video).unwrap();
            let high = [(1, Requirement { w, ..floor })];
            let seen = t.observe(Some(current), &high, Floors::default(), |_| true, 0);
            (seen.to.unwrap_or(current).w, seen.capped)
        };
        for (domain, longest) in [
            ((12, true), 8 * MS),
            ((11, true), 9 * MS),
            ((1, true), TAU - mfdk_time::MIN_HOLD_NS),
            ((13, true), 8 * MS),
        ] {
            for (w, capped) in [(longest, false), (longest + 1, true), (30 * MS, true)] {
                assert_eq!(raised(domain, 8 * MS, w), (longest, capped), "{domain:?}");
            }
        }
        assert_eq!(raised((11, true), 12 * MS, 12 * MS), (12 * MS, false));
        assert_eq!(raised((11, true), 12 * MS, 13 * MS), (12 * MS, true));
        assert_eq!(raised((11, false), 8 * MS, 30 * MS), (30 * MS, false));
    }

    // Every engine requires g = 12 ms, past the 10 ms a merge allows, and
    // M = 10 ms for a late input: M rises, g does not.
    #[test]
    fn an_engine_past_a_check_keeps_the_margin_it_requires() {
        let mut t = Timings::new(FLOOR, TAU, true, 1, 40 * MS);
        let current = derive(FLOOR, TAU, true);
        let fits = |t: &Timing| t.g <= 10 * MS;
        let r = Requirement {
            g: 12 * MS,
            m: 10 * MS,
            ..FLOOR
        };
        let required = [(1, r), (2, r), (3, r)];
        let seen = t.observe(current, &required, Floors::default(), fits, 0);
        let raised = seen.to.unwrap();
        assert_eq!((raised.g, raised.m), (FLOOR.g, 10 * MS));
        assert_eq!((seen.exceeds, seen.capped), (vec![1, 2, 3], true));
    }

    // At the floor M + D + w is 22 ms and the allowance lets it reach
    // 32 ms, so M may rise to 14 ms. A committed flow's floor raises M at
    // once, up to there: past it the rest is refused and counted when the
    // floor is the upstream's published write lateness, uncounted when it
    // is the booking's or the default.
    #[test]
    fn a_committed_input_flow_raises_m_to_its_floor_up_to_the_allowance() {
        let mut t = Timings::new(FLOOR, TAU, true, 1, Y);
        let current = derive(FLOOR, TAU, true).unwrap();
        let mut seen = |floors| t.observe(Some(current), &[(1, FLOOR)], floors, |_| true, 0);
        let tagged = |m| Floors {
            tagged: m,
            untagged: 0,
        };
        let within = seen(tagged(12 * MS));
        assert_eq!(
            (within.to.map(|t| t.m), within.capped),
            (Some(12 * MS), false)
        );
        let past = seen(tagged(20 * MS));
        assert_eq!((past.to.map(|t| t.m), past.capped), (Some(14 * MS), true));
        let untagged = seen(Floors {
            tagged: 0,
            untagged: 20 * MS,
        });
        assert_eq!(
            (untagged.to.map(|t| t.m), untagged.capped),
            (Some(14 * MS), false)
        );
        let both = seen(Floors {
            tagged: 20 * MS,
            untagged: 20 * MS,
        });
        assert!(both.capped);
    }

    // An engine's arrival raised M to 13 ms; once every engine needs only
    // the floor for 300 s M is lowered, but not below a committed flow's
    // floor of 9 ms, and a floor at the M in force cancels the lowering.
    // Audio ticks of 20 ms lower M a tick a step.
    #[test]
    fn a_lowering_stops_at_the_floor_of_a_committed_flow() {
        let mut t = Timings::new(FLOOR, TAU, false, 2, Y);
        let current = derive(FLOOR, TAU, false).unwrap();
        let late = [(
            1,
            Requirement {
                m: 13 * MS,
                ..FLOOR
            },
        )];
        let raised = t.observe(Some(current), &late, Floors::default(), |_| true, 0);
        let raised = raised.to.unwrap();
        let floors = |m| Floors {
            tagged: m,
            untagged: 0,
        };
        let mut lower = |m, now| {
            t.observe(Some(raised), &[(1, FLOOR)], floors(m), |_| true, now)
                .to
        };
        assert_eq!(lower(9 * MS, MS), None);
        let lowered = lower(9 * MS, MS + STABLE_NS).map(|t| t.m);
        assert_eq!(lowered, Some(9 * MS));
        assert_eq!(lower(13 * MS, 2 * MS), None);
        assert_eq!(lower(13 * MS, 2 * MS + STABLE_NS), None, "cancelled");
    }

    // The flow in force and one scheduled after it count, and a flow
    // entered with its digest alone reaches the rule without a
    // definition. A switch to a flow publishing a lower write lateness
    // drops the floor from its apply point on, and with it the bound a
    // lowering stops at: M raised to 50 ms for the first flow is lowered
    // to the new flow's 20 ms once the requirement stayed below for 300 s,
    // in one step at audio ticks of 120 ms.
    #[test]
    fn a_switch_to_a_lower_flow_drops_the_floor_from_its_apply_point() {
        let mut o = Observed::default();
        let flow = |input, definition: Option<&str>, apply_ns| Body::InputFlow {
            input,
            digest: 1,
            definition: definition.map(str::to_owned),
            apply_ns,
        };
        o.apply(&flow(0, Some("50"), 0));
        o.apply(&flow(0, Some("20"), 10 * MS));
        o.apply(&flow(1, None, 0));
        o.apply(&flow(2, Some("untagged"), 0));
        let rule = |input: u16, def: Option<&str>| match def.map(str::parse::<u64>) {
            Some(Ok(ms)) => Floor {
                m: ms * MS,
                tagged: true,
            },
            Some(Err(_)) => Floor {
                m: 7 * MS,
                tagged: false,
            },
            None => Floor {
                m: u64::from(input) * MS,
                tagged: false,
            },
        };
        let before = Floors {
            tagged: 50 * MS,
            untagged: 7 * MS,
        };
        assert_eq!(o.floors(0, rule), before);
        assert_eq!(o.floors(10 * MS - 1, rule), before, "scheduled");
        assert_eq!(o.floors(10 * MS, rule).tagged, 20 * MS, "switched");

        let tau = 120 * MS;
        let mut t = Timings::new(FLOOR, tau, false, 2, 100 * MS);
        let current = derive(FLOOR, tau, false).unwrap();
        let mut seen = |at, now| {
            t.observe(
                Some(current),
                &[(1, FLOOR)],
                o.floors(at, rule),
                |_| true,
                now,
            )
            .to
        };
        let raised = seen(0, 0).unwrap();
        assert_eq!(raised.m, 50 * MS);
        let mut t = Timings::new(FLOOR, tau, false, 2, 100 * MS);
        let mut lower = |at, now| {
            t.observe(
                Some(raised),
                &[(1, FLOOR)],
                o.floors(at, rule),
                |_| true,
                now,
            )
            .to
        };
        assert_eq!(lower(5 * MS, 5 * MS), None);
        assert_eq!(lower(5 * MS, 5 * MS + STABLE_NS), None, "held by 50 ms");
        assert_eq!(lower(10 * MS, 10 * MS), None);
        let lowered = lower(10 * MS, 10 * MS + STABLE_NS).map(|t| t.m);
        assert_eq!(lowered, Some(20 * MS));
    }

    // W_U 50 + m 1 + q 2 + 2g 4 + J_w 0.2 + 2 = 59.2 ms; an ordered merge
    // adds its tolerance, an input that must not degrade (Skew - 1) tau.
    #[test]
    fn the_margin_floor_sums_its_terms() {
        let mut u = Upstream {
            w: 50_000_000,
            mirror: MS,
            publish: 2 * MS,
            ..Upstream::default()
        };
        assert_eq!(margin_floor(&u, 2 * MS, MS / 5), Some(59 * MS + MS / 5));
        // An upstream written ahead publishes a negative W, which lowers
        // the floor, never below 0.
        let ahead = |w| margin_floor(&Upstream { w, ..u }, 2 * MS, MS / 5);
        assert_eq!(ahead(-5_000_000), Some(4 * MS + MS / 5));
        assert_eq!(ahead(-20_000_000), Some(0));
        u.ordered_tolerance = Some(20 * MS);
        u.skew = Some((3, TAU));
        assert_eq!(margin_floor(&u, 2 * MS, MS / 5), Some(119 * MS + MS / 5));
        assert_eq!(required_margin(30 * MS), 32 * MS);
    }

    // At 50p the hold is 60 ms, three ticks; at 10p two ticks, 200 ms.
    #[test]
    fn an_input_changes_state_once_the_vote_held() {
        let mut l = Liveness::new(TAU);
        assert_eq!(l.observe(0, true, Some(false), 0), None);
        assert_eq!(l.observe(0, true, Some(false), 59 * MS), None);
        assert_eq!(l.observe(0, true, Some(false), 60 * MS), Some(false));
        // Not committed yet: entered again a hold later.
        assert_eq!(l.observe(0, true, Some(false), 80 * MS), None);
        assert_eq!(l.observe(0, true, Some(false), 140 * MS), Some(false));
        assert_eq!(l.observe(0, false, Some(true), 150 * MS), None);
        assert_eq!(l.observe(0, false, None, 170 * MS), None, "no vote resets");
        assert_eq!(l.observe(0, false, Some(true), 190 * MS), None);
        assert_eq!(l.observe(0, false, Some(true), 249 * MS), None);
        assert_eq!(l.observe(0, false, Some(true), 250 * MS), Some(true));
        // A vote for the committed state resets.
        assert_eq!(l.observe(1, true, Some(false), 0), None);
        assert_eq!(l.observe(1, true, Some(true), 30 * MS), None);
        assert_eq!(l.observe(1, true, Some(false), 40 * MS), None);
        assert_eq!(l.observe(1, true, Some(false), 99 * MS), None);
        assert_eq!(l.observe(1, true, Some(false), 100 * MS), Some(false));
        assert_eq!(Liveness::new(100 * MS).hold, 200 * MS);
    }

    fn record(input: u16, history_ns: u64, flow: u64) -> InputRecord {
        InputRecord {
            input,
            history_ns,
            flow,
        }
    }

    fn history(input: u16, history_ns: u64) -> Body {
        history_at(input, history_ns, 0)
    }

    fn history_at(input: u16, history_ns: u64, apply_ns: u64) -> Body {
        Body::InputHistory {
            input,
            history_ns,
            apply_ns,
        }
    }

    fn flow(input: u16, digest: u64, definition: Option<&str>, apply_ns: u64) -> Body {
        Body::InputFlow {
            input,
            digest,
            definition: definition.map(str::to_owned),
            apply_ns,
        }
    }

    // The window at catch-up 1, 50p, M 30 ms and d -5 ms is (1 + 2) 20 +
    // 30 + 5 = 95 ms; a join needs it and 50 ms more. Input 2's 160 ms
    // leaves the most, input 1's 145 ms the least: 50 ms. Below 145 ms the
    // join is refused, naming 145 ms; an input never reported bounds
    // nothing.
    #[test]
    fn a_join_needs_history_for_its_window_and_the_resync_budget() {
        let window = read_window(1, TAU, 30 * MS, -5 * MS as i64).unwrap();
        assert_eq!(window, 95 * MS);
        assert_eq!(read_window(u64::MAX, TAU, 0, 0), None);
        assert_eq!(readable_history(8, TAU), 140 * MS);
        let mut o = Observed::default();
        assert_eq!(o.join_history(0, [(1, window)]), Ok(u64::MAX));
        o.apply(&history(1, 145 * MS));
        o.apply(&history(2, 160 * MS));
        assert_eq!(o.join_history(0, [(1, window), (2, window)]), Ok(50 * MS));
        o.apply(&history(1, 145 * MS - 1));
        let short = HistoryShort {
            input: 1,
            need: 145 * MS,
            have: 145 * MS - 1,
        };
        assert_eq!(o.join_history(0, [(2, window), (1, window)]), Err(short));
        assert_eq!(o.join_history(0, [(2, window), (3, window)]), Ok(65 * MS));
    }

    // An activation brings its input up at its apply point, as what was
    // seen of the flow it leaves says nothing of the next; an observation
    // that applies at that very point stands, in whichever order a replica
    // applies the two. An input never seen down gets no entry.
    #[test]
    fn an_activation_brings_its_input_up_unless_seen_down_there() {
        let args = br#"{"params": {}, "activation": {"mode": "x"}, "input": 3}"#;
        let down = |apply_ns| Body::InputLiveness {
            input: 3,
            live: false,
            apply_ns,
        };
        let mut o = Observed::default();
        o.activate("mfdk.is05.receiver.in", args, 50);
        assert!(o.live.is_empty());
        o.apply(&down(100));
        o.activate("mfdk.is05.receiver.in", args, 200);
        assert!(!o.live_at(3, 199) && o.live_at(3, 200));
        let mut other = o.clone();
        o.apply(&down(300));
        o.activate("mfdk.is05.receiver.in", args, 300);
        other.activate("mfdk.is05.receiver.in", args, 300);
        other.apply(&down(300));
        assert!(!o.live_at(3, 300) && !other.live_at(3, 300));
    }

    // A flow of the digest in force is entered again once the leader reads
    // one of another id or other tags, as its timing can differ, and not for
    // a definition that differs in anything else.
    #[test]
    fn a_flow_of_the_same_digest_and_another_timing_is_entered_again() {
        let records = [(1, record(1, 140 * MS, 7))];
        let mut o = Observed::default();
        o.apply(&history(1, 140 * MS));
        o.apply(&flow(1, 7, Some(r#"{"id": "a"}"#), 0));
        let entries = |def: &str| o.input_entries(&records, 1, |_, _| Some(def.into()), 9);
        assert_eq!(entries(r#"{"id": "a", "label": "x"}"#), []);
        let b = r#"{"id": "b"}"#;
        assert_eq!(entries(b), [flow(1, 7, Some(b), 9)]);
        let tagged = r#"{"id": "a", "tags": {"t": ["1"]}}"#;
        assert_eq!(entries(tagged), [flow(1, 7, Some(tagged), 9)]);
    }

    // Three engines counted: input 1's flow 7 is read by two, a majority,
    // and input 2's flows by one each, none. The history is the least
    // over the engines, and the leader, reading flow 7, attaches its
    // definition.
    #[test]
    fn the_leader_enters_the_least_history_and_the_majority_flow() {
        let records = [
            (1, record(1, 140 * MS, 7)),
            (2, record(1, 120 * MS, 7)),
            (3, record(1, 160 * MS, 8)),
            (1, record(2, 140 * MS, 5)),
            (2, record(2, 140 * MS, 6)),
        ];
        let own = |input, digest| (input == 1 && digest == 7).then(|| "seven".to_owned());
        let o = Observed::default();
        assert_eq!(
            o.input_entries(&records, 3, own, 9),
            [
                Body::InputHistory {
                    input: 1,
                    history_ns: 120 * MS,
                    apply_ns: 9
                },
                flow(1, 7, Some("seven"), 9),
                Body::InputHistory {
                    input: 2,
                    history_ns: 140 * MS,
                    apply_ns: 9
                },
            ]
        );
        // An engine counted without a record of input 1 keeps flow 7 from
        // a majority of four.
        let none: [Body; 1] = [Body::InputHistory {
            input: 1,
            history_ns: 120 * MS,
            apply_ns: 9,
        }];
        assert_eq!(o.input_entries(&records[..3], 4, own, 9), none);
    }

    // The leader reading another flow than the majority's enters the
    // majority's digest alone. Once committed, the same values enter
    // nothing until the leader has the flow's definition, which enters
    // once; a new majority flow enters again.
    #[test]
    fn an_input_observation_enters_only_a_change() {
        let records = [(1, record(1, 140 * MS, 7)), (2, record(1, 140 * MS, 7))];
        let mut o = Observed::default();
        let entries = o.input_entries(&records, 3, |_, _| None, 9);
        assert_eq!(entries[1], flow(1, 7, None, 9));
        for e in &entries {
            o.apply(e);
        }
        assert!(o.input_entries(&records, 3, |_, _| None, 10).is_empty());
        let own = |_, _| Some("seven".to_owned());
        let entries = o.input_entries(&records, 3, own, 10);
        assert_eq!(entries, [flow(1, 7, Some("seven"), 10)]);
        o.apply(&entries[0]);
        assert!(o.input_entries(&records, 3, own, 11).is_empty());
        let moved = [(1, record(1, 140 * MS, 8)), (2, record(1, 140 * MS, 8))];
        let entries = o.input_entries(&moved, 3, |_, _| None, 11);
        assert_eq!(entries, [flow(1, 8, None, 11)]);
    }

    // One engine votes once per input: two records of flow 7 from engine
    // 1 make no majority of three, and engine 1 naming flows 7 and 8
    // counts for neither, so engine 2 alone holds 7.
    #[test]
    fn an_engine_votes_once_per_input() {
        let o = Observed::default();
        let twice = [(1, record(1, 140 * MS, 7)), (1, record(1, 140 * MS, 7))];
        let flows = |records: &[(NodeId, InputRecord)]| {
            let entries = o.input_entries(records, 3, |_, _| None, 9);
            entries
                .into_iter()
                .filter(|e| matches!(e, Body::InputFlow { .. }))
                .count()
        };
        assert_eq!(flows(&twice), 0);
        let torn = [
            (1, record(1, 140 * MS, 7)),
            (1, record(1, 130 * MS, 8)),
            (2, record(1, 140 * MS, 7)),
        ];
        assert_eq!(flows(&torn), 0);
        assert_eq!(flows(&[torn[0], torn[2]]), 1);
        let least = o.input_entries(&torn, 3, |_, _| None, 9);
        assert_eq!(least, [history_at(1, 130 * MS, 9)]);
    }

    // A window too large to add the resync budget to needs more than any
    // history holds.
    #[test]
    fn a_window_past_64_bits_refuses_the_join() {
        let mut o = Observed::default();
        o.apply(&history(1, u64::MAX));
        let short = HistoryShort {
            input: 1,
            need: u64::MAX,
            have: u64::MAX,
        };
        assert_eq!(o.join_history(0, [(1, u64::MAX)]), Err(short));
        assert_eq!(
            o.join_history(0, [(1, u64::MAX - RESYNC_NS)]),
            Ok(RESYNC_NS)
        );
    }

    // A larger history admits a join only from its apply point: before
    // it, the smaller one in force refuses a window of 120 ms.
    #[test]
    fn a_history_applies_from_its_apply_point() {
        let mut o = Observed::default();
        o.apply(&history(1, 145 * MS));
        o.apply(&history_at(1, 200 * MS, 100));
        let window = [(1, 120 * MS)];
        let short = HistoryShort {
            input: 1,
            need: 170 * MS,
            have: 145 * MS,
        };
        assert_eq!(o.join_history(99, window), Err(short));
        assert_eq!(o.join_history(100, window), Ok(80 * MS));
        o.prune(150);
        assert_eq!(o.history[&1], [(100, 200 * MS)]);
    }

    // The leader compares with the flow in force at its apply point, in
    // whatever order the schedule was committed: flow 7 in force at 400
    // enters nothing although 8 is scheduled from 500, and from 500 on
    // the majority's 7 is entered again.
    #[test]
    fn the_flow_in_force_is_the_one_compared() {
        let mut o = Observed::default();
        o.apply(&flow(1, 8, None, 500));
        o.apply(&flow(1, 7, None, 300));
        let of = |d| [(1, record(1, 140 * MS, d)), (2, record(1, 140 * MS, d))];
        let flows = |d, at| {
            let entries = o.input_entries(&of(d), 3, |_, _| None, at);
            entries
                .into_iter()
                .filter(|e| matches!(e, Body::InputFlow { .. }))
                .collect::<Vec<_>>()
        };
        assert_eq!(flows(7, 400), []);
        assert_eq!(flows(8, 400), [flow(1, 8, None, 400)]);
        assert_eq!(flows(7, 600), [flow(1, 7, None, 600)]);
        assert_eq!(flows(8, 600), []);
    }

    // A flow applies from its apply point, and a prune keeps the one in
    // force.
    #[test]
    fn a_flow_applies_from_its_apply_point() {
        let mut o = Observed::default();
        o.apply(&flow(1, 7, Some("seven"), 100));
        o.apply(&flow(1, 8, None, 200));
        assert_eq!(o.flow_at(1, 99), None);
        assert_eq!(o.flow_at(1, 100).map(|f| f.digest), Some(7));
        let eight = Flow {
            digest: 8,
            definition: None,
        };
        assert_eq!(o.flow_at(1, 200), Some(&eight));
        assert_eq!(o.flow_at(2, 200), None);
        o.prune(150);
        assert_eq!(o.flow[&1].len(), 2);
        o.prune(250);
        assert_eq!(o.flow[&1], [(200, eight)]);
    }

    // A voter that holds no value counts against every value.
    #[test]
    fn a_majority_needs_more_than_half_of_the_voters() {
        assert_eq!(majority(&[1, 1, 2], 3), Some(1));
        assert_eq!(majority(&[1, 1], 3), Some(1));
        assert_eq!(majority(&[1, 1], 4), None);
        assert_eq!(majority(&[1, 2], 2), None);
        assert_eq!(majority(&[], 0), None);
    }

    // Offsets 0, 1, 2 and 30 ms at g 3: median 1, MAD 1, so the bound is
    // 4 MAD, 4 ms. 30 is off; 5 is neither off nor within g; 2 is within.
    #[test]
    fn a_clock_is_off_past_4_mad_and_within_at_g() {
        let of = |far: i64, delay: u64| {
            let at = |v, o: i64| (v, o * MS as i64, delay);
            judge_clocks(&[at(1, 0), at(2, 1), at(3, 2), at(4, far)], 3 * MS)
        };
        let far = |o, delay| of(o, delay).get(&4).map(|c| c.out);
        assert_eq!(of(30, 0).values().filter(|c| c.out).count(), 1);
        assert_eq!(
            [30, 5, 2].map(|o| far(o, 0)),
            [Some(true), None, Some(false)]
        );
        // An offset wrong by its delay, and a median wrong by its own, can
        // each hide a clock that is not off and one that is not within g.
        assert_eq!([7, 8].map(|o| far(o, MS)), [None, Some(true)]);
        assert_eq!([2, 4].map(|o| far(o, MS)), [Some(false), None]);
        // A true clock whose reports take 20 ms one way and none the other.
        let slow = [(1, 0, 0), (2, 0, 0), (3, 10 * MS as i64, 10 * MS)];
        assert_eq!(judge_clocks(&slow, 3 * MS).get(&3), None);
        let found = of(-30, 0)[&4];
        assert_eq!((found.offset, found.bound), (-30 * MS as i64, 4 * MS));
        assert!(judge_clocks(&[], 3 * MS).is_empty());
    }

    // A group a restart empty formed takes its first timing from the
    // `Restart` entry, from the start on, and keeps why and when it
    // formed for its gauge and its alert.
    #[test]
    fn a_restart_is_the_first_timing_from_its_start() {
        let mut o = Observed::default();
        let t = derive(FLOOR, TAU, true).unwrap();
        let cause = crate::restart::Cause::MajorityLost;
        o.apply(&Body::Restart {
            timing: t,
            start_ns: 80,
            formed_ns: 20,
            cause,
        });
        assert_eq!((o.timing_at(79), o.timing_at(80)), (None, Some(t)));
        assert_eq!(o.restarted, Some((cause, 20, 80)));
    }

    // The set's starting timing is the first one entered: a raise and the
    // pruning of the first leave it, so a replica that starts after both
    // publishes what the first members did. A `Restart` enters it again.
    #[test]
    fn the_starting_timing_outlives_a_raise_and_its_pruning() {
        let mut o = Observed::default();
        let first = derive(FLOOR, TAU, true).unwrap();
        let raised = derive(
            Requirement {
                m: 30 * MS,
                ..FLOOR
            },
            TAU,
            true,
        )
        .unwrap();
        for (timing, apply_ns) in [(first, 50), (raised, 100)] {
            o.apply(&Body::Timing { timing, apply_ns });
        }
        o.prune(150);
        assert_eq!(o.timing, vec![(100, raised)]);
        assert_eq!(o.starting, Some(first));
        o.apply(&Body::Restart {
            timing: raised,
            start_ns: 200,
            formed_ns: 180,
            cause: crate::restart::Cause::MajorityLost,
        });
        assert_eq!(o.starting, Some(raised));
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
