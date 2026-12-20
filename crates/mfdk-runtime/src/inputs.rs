//! The input changes a replica's reducer hands its tick thread: the
//! state the set's `InputLiveness` and `InputFlow` observations put each
//! input in at a tick's start, the committed flow judged on this replica
//! ([`mfdk_rt::accept::judge`]).
//!
//! ```text
//! observed at T(k), per input:
//!   InputFlow in force -> judge(digest, carried, own) -> refused: Absent
//!   InputHistory in force below the reader's need ----> Absent
//!   InputLiveness down ------------------------------> Filled(fill)
//!   else ---------------------------------------------> Live
//!   state or judged flow differs from the last pushed -> Change { from: k }
//! ```

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use mfdk_describe::describe::{FlowDef, Refuse};
use mfdk_describe::tick::InputState;
use mfdk_mxl::flow::{Essence, lateness};
use mfdk_obs::log::{self, events};
use mfdk_replica::entry::Body;
use mfdk_replica::observe::{Liveness, Observed, RESYNC_NS};
use mfdk_rt::accept::{Judged, Refusal, judge};
use mfdk_rt::lane::InputSpec;
use mfdk_rt::params::{Change, Feeder, Flow, W_ARM_NS};
use mfdk_rt::schedule::Schedule;
use mfdk_time::IndexMath;
use serde_json::json;

use crate::arrivals::{Seen, own, records, span_ns};
use crate::exit::Exit;

/// How often the singleton's input loop looks at the clock.
const POLL: Duration = Duration::from_millis(5);

/// What a reader of an input needs of its flow's readable history
/// besides the input's own terms: the margin M in force, the declared
/// compute C and the catch-up budget, in ns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fit {
    pub m: u64,
    pub compute: u64,
    pub catch_up: u64,
}

impl Fit {
    /// The fit of `schedule`'s lane at the margin `m`.
    pub fn new<M: IndexMath>(schedule: &Schedule<M>, m: u64) -> Fit {
        Fit {
            m,
            compute: schedule.timing().compute,
            catch_up: schedule.budget().saturating_mul(schedule.tick_ns()),
        }
    }

    /// The readable history the reader of `spec` needs,
    /// `M + d + C + catch-up + 50 ms - E_up`: its read lag behind the
    /// input's index, M and the content offset d, the compute, the
    /// catch-up budget and the resync budget, less the upstream's
    /// earliest commit E_up, signed, from the tag of `def`, the flow's
    /// definition, and 0 without it. The head runs E_up ahead of the
    /// clock's index, so a pass-through chain uses up no history.
    pub fn need(&self, spec: &InputSpec, def: Option<&str>) -> u64 {
        let e_up = def.and_then(lateness).map_or(0, |(_, e)| e);
        let lag = [
            span_ns(spec.offset, spec.rate),
            self.compute,
            self.catch_up,
            RESYNC_NS,
        ]
        .into_iter()
        .fold(self.m, u64::saturating_add);
        (i128::from(lag) - i128::from(e_up)).clamp(0, i128::from(u64::MAX)) as u64
    }
}

/// The set's first start's history fit: an input of `specs` whose flow's
/// readable history in ns, which `read` gives with the flow's definition,
/// is short of what its reader needs at `fit` refuses the start, exit 78
/// `history_short`. An input without a flow is not tested.
pub fn history_short(
    specs: &[InputSpec],
    fit: Fit,
    read: impl Fn(&InputSpec) -> Option<(u64, String)>,
) -> Result<(), Exit> {
    for spec in specs {
        let Some((have, def)) = read(spec) else {
            continue;
        };
        let need = fit.need(spec, Some(&def));
        if have < need {
            let e_up = lateness(&def).map_or(0, |(_, e)| e);
            return Err(Exit::refused(format!(
                "history_short: input {}: its flow holds {} us of readable history, \
                 its reader needs {} us at the upstream's earliest commit {} us",
                spec.name,
                have / 1000,
                need / 1000,
                e_up / 1000
            )));
        }
    }
    Ok(())
}

/// Per input, the state and judged flow pushed last; the changes to push.
pub struct InputChanges {
    specs: Vec<InputSpec>,
    last: Vec<(InputState, Option<Flow>)>,
    /// Per input, the committed digest and this replica's judgment of it,
    /// kept once judged: the definition of a digest does not change.
    judged: Vec<Option<(u64, Judged)>>,
    /// Per input, the video essences of the outputs that follow it.
    followed: Vec<Vec<Essence>>,
    /// Per input, whether its history in force was below its need.
    short: Vec<bool>,
    pending: VecDeque<Change>,
}

impl InputChanges {
    /// Inputs `specs`, in the lane's order, each live with no committed
    /// flow, as the lane starts them.
    pub fn new(specs: Vec<InputSpec>) -> Self {
        let last = vec![(InputState::Live, None); specs.len()];
        InputChanges {
            last,
            judged: vec![None; specs.len()],
            followed: vec![Vec::new(); specs.len()],
            short: vec![false; specs.len()],
            specs,
            pending: VecDeque::new(),
        }
    }

    /// Sets the video essences of the outputs that follow each input, in
    /// the lane's order: a committed flow that changes one is refused.
    pub fn follow(&mut self, followed: Vec<Vec<Essence>>) {
        self.followed = followed;
    }

    /// Queues the change of each input whose state or judged flow at tick
    /// `k`, which starts at `start`, differs from the one pushed last.
    /// `own` is this replica's definition of each input's flow, `accept`
    /// the function's for an input. A committed digest is judged until a
    /// definition of it judges it, and that judgment holds until another
    /// digest is committed. An input whose history in force is below what
    /// its reader needs at `fit` is refused too, alike on every replica
    /// from the committed history and flow, and logged once each time it
    /// becomes so. Returns the refusals of the judgments made.
    pub fn at(
        &mut self,
        observed: &Observed,
        (k, start): (u64, u64),
        own: &[Option<String>],
        accept: impl Fn(&InputSpec, &FlowDef) -> Result<(), Refuse>,
        fit: Fit,
    ) -> Vec<(usize, Refusal)> {
        let mut refusals = Vec::new();
        for (i, spec) in self.specs.iter().enumerate() {
            let Ok(input) = u16::try_from(i) else { break };
            let committed = observed.flow_at(input, start);
            let kept = |(d, j): &(u64, Judged)| {
                committed.is_some_and(|f| f.digest == *d) && j.flow != Flow::Unjudged
            };
            if !self.judged[i].as_ref().is_some_and(kept) {
                self.judged[i] = committed.map(|f| {
                    let own = own.get(i).and_then(Option::as_deref);
                    let followed = &self.followed[i];
                    let carried = f.definition.as_deref();
                    let judged = judge(spec, f.digest, carried, own, followed, |def| {
                        accept(spec, def)
                    });
                    if let Some(r) = &judged.refused {
                        refusals.push((i, r.clone()));
                    }
                    (f.digest, judged)
                });
            }
            let judged = self.judged[i].as_ref().map(|(_, j)| j);
            let def = committed.and_then(|f| f.definition.as_deref());
            let need = fit.need(spec, def);
            let history = observed.history_at(input, start);
            let short = history.filter(|&h| h < need);
            if let Some(o) = crate::obs::get() {
                o.input_history(i, history, def.and_then(lateness).map(|(_, e)| e));
            }
            if short.is_some() && !self.short[i] {
                log::log(
                    events::INPUT_REFUSED,
                    &format!("input {input} does not take its committed flow: history_short"),
                    json!({"input": input, "reason": "history_short", "history_ns": short, "need_ns": need}),
                );
            }
            self.short[i] = short.is_some();
            let state = match (
                judged.is_some_and(|j| j.refused.is_some()) || short.is_some(),
                observed.live_at(input, start),
            ) {
                (true, _) => InputState::Absent,
                (false, false) => InputState::Filled(spec.fill),
                (false, true) => InputState::Live,
            };
            let flow = judged.map(|j| j.flow.clone());
            let (last_state, last_flow) = &mut self.last[i];
            if state == *last_state && flow == *last_flow {
                continue;
            }
            if let Some(o) = crate::obs::get() {
                o.input_change(i, state, k);
            }
            self.pending.push_back(Change {
                from: k,
                input: i,
                state,
                flow: flow.clone().filter(|f| last_flow.as_ref() != Some(f)),
            });
            (*last_state, *last_flow) = (state, flow);
        }
        refusals
    }

    /// The change to push next, until [`InputChanges::pushed`].
    pub fn next(&self) -> Option<&Change> {
        self.pending.front()
    }

    /// The change [`InputChanges::next`] gave is pushed.
    pub fn pushed(&mut self) {
        self.pending.pop_front();
    }
}

/// Logs each refusal [`InputChanges::at`] returns.
pub fn log_refusals(refusals: Vec<(usize, Refusal)>) {
    for (input, refusal) in refusals {
        log::log(
            events::INPUT_REFUSED,
            &format!(
                "input {input} does not take its committed flow: {}",
                refusal.reason()
            ),
            json!({"input": input, "reason": refusal.reason()}),
        );
    }
}

/// Where a lane whose outputs follow the inputs `followed` builds, read
/// from the committed observations `observed`: at the first apply point of
/// a followed input's flow from which each followed input's flow in force
/// carries a definition that `passes`, given the input and the flow's
/// digest, with those definitions in the order
/// of `followed`. `None` while a followed input has no such flow. Every
/// replica reads the same point from the same committed entries.
pub fn build_at<'o>(
    observed: &'o Observed,
    followed: &[u16],
    passes: impl Fn(u16, u64, &str) -> bool,
) -> Option<(u64, Vec<&'o str>)> {
    let mut points: Vec<u64> = followed
        .iter()
        .filter_map(|input| observed.flow.get(input))
        .flatten()
        .map(|(at, _)| *at)
        .collect();
    points.sort_unstable();
    points.into_iter().find_map(|at| {
        let defs = followed.iter().map(|&input| {
            let flow = observed.flow_at(input, at)?;
            let def = flow.definition.as_deref()?;
            passes(input, flow.digest, def).then_some(def)
        });
        Some((at, defs.collect::<Option<Vec<_>>>()?))
    })
}

/// The followed inputs that hold the lane unbuilt, by the committed
/// observations `observed`, each with why from what this replica `seen`:
/// no flow read here, `absent`; its flow refused, `refused` with the
/// `refusal` reason, logged once per input and flow in `told`; or read here
/// and taken, yet not committed with its definition, `unentered`, as when
/// the leader cannot read it.
pub fn pending(
    observed: &Observed,
    (inputs, followed): (&[InputSpec], &[u16]),
    seen: &[Seen],
    refusal: impl Fn(u16, u64, &str) -> Option<String>,
    told: &mut Vec<(u16, u64)>,
) -> Vec<serde_json::Value> {
    let entered = |input| {
        let last = observed.flow.get(input).and_then(|f| f.last());
        last.is_some_and(|(_, f)| f.definition.is_some())
    };
    let why = |&input: &u16| {
        let name = &inputs[usize::from(input)].name;
        let Some(def) = seen.get(usize::from(input)).and_then(|s| s.def.as_deref()) else {
            return json!({"name": name, "cause": "absent"});
        };
        let digest = mfdk_mxl::flow::digest(def);
        let Some(reason) = refusal(input, digest, def) else {
            return json!({"name": name, "cause": "unentered"});
        };
        if !told.contains(&(input, digest)) {
            told.push((input, digest));
            log::log(
                events::INPUT_REFUSED,
                &format!("input {name} holds the lane unbuilt: its flow is refused: {reason}"),
                json!({"input": input, "reason": reason}),
            );
        }
        json!({"name": name, "cause": "refused", "reason": reason})
    };
    followed.iter().filter(|i| !entered(i)).map(why).collect()
}

/// A singleton's log of one: it appends what it observes of its own
/// inputs, applies it with [`Observed::apply`] as a replica applies what
/// its set committed, and judges it as a replica does. An entry applies
/// once appended, with no quorum to wait for.
pub struct LogOfOne {
    observed: Observed,
    liveness: Liveness,
    changes: InputChanges,
}

impl LogOfOne {
    /// Inputs `specs`, in the lane's order, on ticks of `tau` ns.
    pub fn new(specs: Vec<InputSpec>, tau: u64) -> Self {
        LogOfOne {
            observed: Observed::default(),
            liveness: Liveness::new(tau),
            changes: InputChanges::new(specs),
        }
    }

    /// [`InputChanges::follow`].
    pub fn follow(&mut self, followed: Vec<Vec<Essence>>) {
        self.changes.follow(followed);
    }

    /// The observations applied so far.
    pub fn observed(&self) -> &Observed {
        &self.observed
    }

    /// Appends and applies the observations of `seen`, taken at `now`, to
    /// apply at `start`: `InputLiveness` once an input's readability held
    /// against its state for the hold, `InputFlow` and `InputHistory` as a
    /// set of one engine enters them.
    pub fn observe(&mut self, seen: &[Seen], now: u64, start: u64) {
        let mut entries: Vec<Body> = (0..)
            .zip(seen)
            .filter_map(|(input, s)| {
                let live = self.observed.live_at(input, start);
                let live = self.liveness.observe(input, live, Some(s.readable), now)?;
                Some(Body::InputLiveness {
                    input,
                    live,
                    apply_ns: start,
                })
            })
            .collect();
        let records: Vec<_> = records(seen).into_iter().map(|r| (0, r)).collect();
        let own = |input, digest| own(seen, input, digest);
        entries.extend(self.observed.input_entries(&records, 1, own, start));
        for entry in &entries {
            self.observed.apply(entry);
        }
    }

    /// [`LogOfOne::observe`] at tick `k`, which starts at `start`. Queues
    /// the input changes the observations make ([`InputChanges::at`]) and
    /// returns the new refusals.
    pub fn append(
        &mut self,
        seen: &[Seen],
        now: u64,
        (k, start): (u64, u64),
        accept: impl Fn(&InputSpec, &FlowDef) -> Result<(), Refuse>,
        fit: Fit,
    ) -> Vec<(usize, Refusal)> {
        self.observe(seen, now, start);
        let own: Vec<Option<String>> = seen.iter().map(|s| s.def.clone()).collect();
        self.changes
            .at(&self.observed, (k, start), &own, accept, fit)
    }
}

/// A singleton's input loop, from tick `first` until `stop`: once tick
/// k is within [`W_ARM_NS`] of its start by `clock`, appends what `seen`
/// holds to `log`, pushes the input changes it queued and covers k. The
/// lane's margin in force is `margin`.
pub fn run<P, M: IndexMath>(
    mut log: LogOfOne,
    mut feeder: Feeder<P>,
    seen: &Mutex<Vec<Seen>>,
    (schedule, first, margin): (&Schedule<M>, u64, &AtomicU64),
    accept: impl Fn(&InputSpec, &FlowDef) -> Result<(), Refuse>,
    clock: impl Fn() -> u64,
    stop: &AtomicBool,
) {
    for k in first.. {
        let Some(start) = schedule.times(k).map(|t| t.start) else {
            return;
        };
        let at = start.saturating_sub(W_ARM_NS);
        loop {
            if stop.load(Ordering::Acquire) {
                return;
            }
            match at.checked_sub(clock()) {
                Some(wait) if wait > 0 => thread::sleep(POLL.min(Duration::from_nanos(wait))),
                _ => break,
            }
        }
        let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let fit = Fit::new(schedule, margin.load(Ordering::Acquire));
        log_refusals(log.append(&seen, clock(), (k, start), &accept, fit));
        while let Some(change) = log.changes.next() {
            // Only a full ring refuses it: k is not covered yet.
            if feeder.change(change.clone()).is_err() {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                thread::sleep(POLL);
                continue;
            }
            log.changes.pushed();
        }
        feeder.cover(k + 1);
    }
}

#[cfg(test)]
mod tests {
    use mfdk_describe::describe::Fill;
    use mfdk_mxl::flow::{Format, digest};
    use std::sync::atomic::AtomicU64;
    use std::time::Instant;

    use mfdk_rt::params::{Slot, Take, Taker, feed};
    use mfdk_rt::schedule::{Profile, Timing};
    use mfdk_time::{Harness, Rate};

    use super::*;

    // A followed input holds the lane while it has no committed flow with
    // its definition, and the hold says why from what this replica reads:
    // no flow, a refused one, logged once, or one the set has not entered.
    #[test]
    fn a_pending_followed_input_says_why_it_holds_the_lane() {
        use mfdk_replica::observe::Flow as Entered;
        let inputs = ["in", "wide", "gone", "unread"].map(spec);
        let entered = |definition: Option<&str>| {
            let definition = definition.map(Into::into);
            vec![(
                1,
                Entered {
                    digest: 1,
                    definition,
                },
            )]
        };
        let mut observed = Observed::default();
        observed.flow.insert(0, entered(Some("a")));
        observed.flow.insert(1, entered(None));
        let seen = |def: Option<&str>| Seen {
            def: def.map(Into::into),
            ..Seen::default()
        };
        let seen = [
            seen(Some("a")),
            seen(Some("wide")),
            seen(None),
            seen(Some("b")),
        ];
        let refusal = |_, _, d: &str| (d == "wide").then(|| "width".to_owned());
        let mut told = Vec::new();
        for _ in 0..2 {
            let held = pending(
                &observed,
                (&inputs, &[0, 1, 2, 3]),
                &seen,
                refusal,
                &mut told,
            );
            let want = [
                json!({"name": "wide", "cause": "refused", "reason": "width"}),
                json!({"name": "gone", "cause": "absent"}),
                json!({"name": "unread", "cause": "unentered"}),
            ];
            assert_eq!(held, want);
        }
        assert_eq!(told, [(1, digest("wide"))], "logged once");
    }

    fn spec(name: &str) -> InputSpec {
        InputSpec {
            name: name.into(),
            flow: "flow".into(),
            format: Format::Video,
            events: false,
            rate: Rate::new(50, 1).unwrap(),
            offset: 0,
            floor: None,
            fill: Fill::Black,
            constant: vec![],
            channels: 0,
            frame: None,
        }
    }

    fn def(width: u32) -> String {
        json!({"media_type": "video/v210", "frame_width": width, "frame_height": 2,
            "interlace_mode": "progressive", "colorspace": "BT709"})
        .to_string()
    }

    const MS: u64 = 1_000_000;

    /// Stops the input loop when dropped, so a failed assertion ends it.
    struct Stop<'a>(&'a AtomicBool);

    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    fn takes(_: &InputSpec, _: &FlowDef) -> Result<(), Refuse> {
        Ok(())
    }

    fn changes(inputs: &mut InputChanges) -> Vec<Change> {
        let mut changes = Vec::new();
        while let Some(c) = inputs.next() {
            changes.push(c.clone());
            inputs.pushed();
        }
        changes
    }

    // An input committed down is filled from the first tick that starts at
    // or after the entry's apply point, and live again from the one at or
    // after the entry that brings it back up; ticks between change
    // nothing.
    #[test]
    fn an_input_taken_down_is_filled_and_brought_back_up_is_live() {
        let mut observed = Observed::default();
        let liveness = |live, apply_ns| Body::InputLiveness {
            input: 0,
            live,
            apply_ns,
        };
        observed.apply(&liveness(false, 100));
        observed.apply(&liveness(true, 300));
        let mut inputs = InputChanges::new(vec![spec("in")]);
        let mut at = |k, start| {
            let refusals = inputs.at(&observed, (k, start), &[None], takes, Fit::default());
            assert_eq!(refusals, []);
            changes(&mut inputs)
        };
        assert_eq!(at(1, 50), []);
        let change = |from, state| Change {
            from,
            input: 0,
            state,
            flow: None,
        };
        assert_eq!(at(2, 100), [change(2, InputState::Filled(Fill::Black))]);
        assert_eq!(at(3, 200), []);
        assert_eq!(at(4, 300), [change(4, InputState::Live)]);
        assert_eq!(at(5, 400), []);
    }

    // A committed flow is judged once on the definition the entry carries
    // or else the replica's own: an input whose `accept` refuses it is
    // absent and its refusal reported once, and a flow neither carries is
    // taken unjudged.
    #[test]
    fn a_committed_flow_is_judged_and_a_refused_one_leaves_the_input_absent() {
        let d = def(48);
        let mut observed = Observed::default();
        for (input, definition) in [(0, Some(d.clone())), (1, Some(d.clone())), (2, None)] {
            observed.apply(&Body::InputFlow {
                input,
                digest: digest(&d),
                definition,
                apply_ns: 100,
            });
        }
        let specs = vec![spec("in"), spec("picky"), spec("far")];
        let accept = |s: &InputSpec, _: &FlowDef| match s.name.as_str() {
            "picky" => Err(Refuse::new("odd_frame_width")),
            _ => Ok(()),
        };
        let mut inputs = InputChanges::new(specs.clone());
        let refusals = inputs.at(
            &observed,
            (2, 100),
            &[None, None, None],
            accept,
            Fit::default(),
        );
        let judged = judge(&specs[0], digest(&d), Some(&d), None, &[], |_| Ok(()));
        let refused = Refusal::Accept(Refuse::new("odd_frame_width"));
        assert_eq!(refusals, [(1, refused)]);
        let change = |input, state, flow| Change {
            from: 2,
            input,
            state,
            flow: Some(flow),
        };
        assert_eq!(
            changes(&mut inputs),
            [
                change(0, InputState::Live, judged.flow.clone()),
                change(1, InputState::Absent, judged.flow.clone()),
                change(2, InputState::Live, Flow::Unjudged),
            ]
        );
        assert_eq!(
            inputs.at(
                &observed,
                (3, 200),
                &[None, None, None],
                accept,
                Fit::default()
            ),
            []
        );
        assert_eq!(changes(&mut inputs), []);
        // The replica's own flow of the committed digest judges it.
        let mut inputs = InputChanges::new(specs);
        let own = [None, None, Some(d.clone())];
        inputs.at(&observed, (2, 100), &own, accept, Fit::default());
        assert_eq!(changes(&mut inputs)[2].flow, Some(judged.flow));
    }

    // A committed flow judged on the replica's own definition keeps its
    // judgment once that definition is gone or back, so the input's state
    // changes only with another committed flow; each refused flow is
    // reported once, the next one too while the input is already absent.
    #[test]
    fn a_judgment_holds_until_another_flow_is_committed() {
        let (d48, d96) = (def(48), def(96));
        let mut observed = Observed::default();
        let flow = |d: &str, definition, apply_ns| Body::InputFlow {
            input: 0,
            digest: digest(d),
            definition,
            apply_ns,
        };
        observed.apply(&flow(&d48, None, 100));
        observed.apply(&flow(&d96, Some(d96.clone()), 500));
        let refuse = |_: &InputSpec, _: &FlowDef| Err(Refuse::new("odd_frame_width"));
        let refused = Refusal::Accept(Refuse::new("odd_frame_width"));
        let mut inputs = InputChanges::new(vec![spec("picky")]);
        let mut at = |k, own: Option<&String>| {
            let refusals = inputs.at(
                &observed,
                (k, k * 100),
                &[own.cloned()],
                refuse,
                Fit::default(),
            );
            (refusals, changes(&mut inputs))
        };
        let judged = |d: &str| judge(&spec("picky"), digest(d), Some(d), None, &[], |_| Ok(()));
        let absent = |from, d: &str| Change {
            from,
            input: 0,
            state: InputState::Absent,
            flow: Some(judged(d).flow),
        };
        assert_eq!(
            at(1, Some(&d48)),
            (vec![(0, refused.clone())], vec![absent(1, &d48)])
        );
        assert_eq!(at(2, None), (vec![], vec![]));
        assert_eq!(at(3, Some(&d48)), (vec![], vec![]));
        assert_eq!(at(5, None), (vec![(0, refused)], vec![absent(5, &d96)]));
    }

    // The lane builds where the entry applies that gives the last followed
    // input a flow that passes: two inputs arriving apart build at the
    // second's apply point, a refused definition is missing as no flow
    // is, and a passing flow that a refused one replaced before the other
    // input arrived holds the build until a passing one applies again.
    #[test]
    fn a_lane_builds_where_the_last_followed_inputs_flow_to_pass_applies() {
        let (d48, d96, odd) = (def(48), def(96), def(97));
        let flow = |input, d: &str, apply_ns| Body::InputFlow {
            input,
            digest: digest(d),
            definition: Some(d.to_owned()),
            apply_ns,
        };
        let passes = |_, digest_of: u64, d: &str| digest_of == digest(d) && d != odd.as_str();
        let mut observed = Observed::default();
        observed.apply(&flow(0, &d48, 100));
        assert_eq!(build_at(&observed, &[0, 1], passes), None);
        observed.apply(&flow(1, &odd, 200));
        assert_eq!(build_at(&observed, &[0, 1], passes), None);
        observed.apply(&flow(1, &d96, 300));
        let built = Some((300, vec![d48.as_str(), d96.as_str()]));
        assert_eq!(build_at(&observed, &[0, 1], passes), built);
        assert_eq!(
            build_at(&observed, &[0], passes),
            Some((100, vec![d48.as_str()]))
        );

        let mut replaced = Observed::default();
        replaced.apply(&flow(0, &d48, 100));
        replaced.apply(&flow(0, &odd, 200));
        replaced.apply(&flow(1, &d96, 300));
        assert_eq!(build_at(&replaced, &[0, 1], passes), None);
        replaced.apply(&flow(0, &d48, 400));
        let built = Some((400, vec![d48.as_str(), d96.as_str()]));
        assert_eq!(build_at(&replaced, &[0, 1], passes), built);
    }

    // A committed flow without its definition builds nothing: no replica
    // could take a followed geometry from it.
    #[test]
    fn a_followed_inputs_flow_without_its_definition_builds_nothing() {
        let mut observed = Observed::default();
        observed.apply(&Body::InputFlow {
            input: 0,
            digest: digest(&def(48)),
            definition: None,
            apply_ns: 100,
        });
        assert_eq!(build_at(&observed, &[0], |_, _, _| true), None);
    }

    // A singleton applies what it observes of its inputs as it appends
    // it: the flow it reads at once, judged on its own definition, and the
    // input down once it was seen unreadable for the hold, up again once
    // seen readable for the hold, each from the tick it applies at.
    #[test]
    fn a_singleton_applies_its_own_observations_as_it_appends_them() {
        let d = def(48);
        let mut log = LogOfOne::new(vec![spec("in")], 20 * MS);
        let seen = |readable| {
            [Seen {
                def: Some(d.clone()),
                history_ns: 180 * MS,
                readable,
            }]
        };
        let mut append = |readable, now, k| {
            let refusals = log.append(
                &seen(readable),
                now,
                (k, k * 20 * MS),
                takes,
                Fit::default(),
            );
            assert_eq!(refusals, []);
            changes(&mut log.changes)
        };
        let judged = judge(&spec("in"), digest(&d), Some(&d), None, &[], |_| Ok(()));
        let change = |from, state, flow| Change {
            from,
            input: 0,
            state,
            flow,
        };
        let live = InputState::Live;
        assert_eq!(append(false, 0, 1), [change(1, live, Some(judged.flow))]);
        assert_eq!(append(false, 59 * MS, 2), []);
        let filled = InputState::Filled(Fill::Black);
        assert_eq!(append(false, 60 * MS, 3), [change(3, filled, None)]);
        assert_eq!(append(true, 80 * MS, 4), []);
        assert_eq!(append(true, 139 * MS, 5), []);
        assert_eq!(append(true, 140 * MS, 6), [change(6, live, None)]);
    }

    /// A definition carrying the upstream's write lateness and earliest
    /// commit `e` ns.
    fn tagged(e: i64) -> String {
        json!({"media_type": "video/v210", "frame_width": 48, "frame_height": 2,
            "interlace_mode": "progressive", "colorspace": "BT709",
            "tags": {"urn:x-mfdk:write-lateness-ns": ["48000000"],
                "urn:x-mfdk:earliest-commit-ns": [e.to_string()]}})
        .to_string()
    }

    // A reader needs its read lag, M and the content offset, the compute,
    // the catch-up budget and the 50 ms resync budget, less the upstream's
    // earliest commit: an upstream written ahead of the clock needs more,
    // and one without the tag counts 0.
    #[test]
    fn a_reader_needs_its_lag_and_budgets_less_the_upstreams_earliest_commit() {
        let fit = Fit {
            m: 20 * MS,
            compute: 9 * MS,
            catch_up: 20 * MS,
        };
        let one_back = InputSpec {
            offset: 1,
            ..spec("in")
        };
        let ms = MS as i64;
        assert_eq!(fit.need(&spec("in"), None), 99 * MS);
        assert_eq!(fit.need(&one_back, None), 119 * MS);
        assert_eq!(fit.need(&spec("in"), Some(&tagged(30 * ms))), 69 * MS);
        assert_eq!(fit.need(&spec("in"), Some(&tagged(-10 * ms))), 109 * MS);
        assert_eq!(fit.need(&spec("in"), Some(&tagged(200 * ms))), 0);
        assert_eq!(fit.need(&spec("in"), Some(&def(48))), 99 * MS);
    }

    // The first start refuses the first input whose flow's history is
    // short of its reader's need, naming the input and both figures; an
    // input without a flow, or whose history fits, passes.
    #[test]
    fn a_first_start_refuses_an_input_whose_history_is_short() {
        let fit = Fit {
            m: 20 * MS,
            compute: 9 * MS,
            catch_up: 20 * MS,
        };
        let specs = [spec("gone"), spec("fits"), spec("short")];
        let read = |history: u64| {
            move |s: &InputSpec| match s.name.as_str() {
                "gone" => None,
                "fits" => Some((69 * MS, tagged(30 * MS as i64))),
                _ => Some((history, tagged(30 * MS as i64))),
            }
        };
        assert_eq!(history_short(&specs, fit, read(69 * MS)), Ok(()));
        let refused = history_short(&specs, fit, read(68 * MS)).unwrap_err();
        assert_eq!(refused.code, 78);
        assert_eq!(
            refused.message,
            "history_short: input short: its flow holds 68000 us of readable history, \
             its reader needs 69000 us at the upstream's earliest commit 30000 us"
        );
    }

    // An input whose committed history falls below what its reader needs
    // at the M in force is refused from the tick that history applies to,
    // and reads again once it fits: a lower M fits the same history, and
    // so does a longer one.
    #[test]
    fn an_input_whose_history_stops_fitting_is_refused_until_it_fits() {
        let d = tagged(30 * MS as i64);
        let mut observed = Observed::default();
        observed.apply(&Body::InputFlow {
            input: 0,
            digest: digest(&d),
            definition: Some(d.clone()),
            apply_ns: 100,
        });
        for (history_ns, apply_ns) in [(180 * MS, 100), (60 * MS, 300), (180 * MS, 500)] {
            observed.apply(&Body::InputHistory {
                input: 0,
                history_ns,
                apply_ns,
            });
        }
        let mut inputs = InputChanges::new(vec![spec("in")]);
        let mut at = |k, start, m| {
            let fit = Fit {
                m,
                compute: 9 * MS,
                catch_up: 20 * MS,
            };
            let refusals = inputs.at(&observed, (k, start), &[None], takes, fit);
            assert_eq!(refusals, []);
            changes(&mut inputs)
        };
        let judged = judge(&spec("in"), digest(&d), Some(&d), None, &[], |_| Ok(()));
        let change = |from, state, flow| Change {
            from,
            input: 0,
            state,
            flow,
        };
        // 69 ms needed at M = 20 ms, 59 ms at M = 10 ms.
        let live = InputState::Live;
        assert_eq!(at(2, 100, 20 * MS), [change(2, live, Some(judged.flow))]);
        assert_eq!(at(3, 300, 20 * MS), [change(3, InputState::Absent, None)]);
        assert_eq!(at(4, 400, 20 * MS), []);
        assert_eq!(at(5, 400, 10 * MS), [change(5, live, None)]);
        assert_eq!(at(6, 400, 20 * MS), [change(6, InputState::Absent, None)]);
        assert_eq!(at(7, 500, 20 * MS), [change(7, live, None)]);
    }

    // A singleton's input loop covers each tick once its clock is within
    // the arming window of the tick's start, and none before; a change it
    // pushes is in force from the tick it was appended for. The deadline
    // only ends a stuck test.
    #[test]
    fn a_singletons_input_loop_covers_each_tick_within_the_arming_window() {
        let timing = Timing {
            margin: 0,
            hold: 0,
            window: 0,
            compute: 0,
            jitter: 0,
        };
        let rate = Rate::new(50, 1).unwrap();
        let schedule = Schedule::new(Harness, rate, 1, 1, false, Profile::Singleton, timing);
        let schedule = schedule.unwrap();
        let (mut feeder, mut taker) = feed::<u32>();
        let slot = Slot {
            from: 0,
            params: Some(Box::new(7)),
        };
        assert!(feeder.push(slot, 0, 0).is_ok());
        let unreadable = Seen {
            readable: false,
            ..Seen::default()
        };
        let seen = Mutex::new(vec![unreadable]);
        let (clock, stop) = (AtomicU64::new(0), AtomicBool::new(false));
        let deadline = Instant::now() + Duration::from_secs(20);
        let covered = |taker: &mut Taker<u32>, k| loop {
            if taker.take(k) == Take::Params(&7) {
                break;
            }
            assert!(Instant::now() < deadline, "tick {k} was not covered");
            thread::sleep(Duration::from_millis(1));
        };
        thread::scope(|s| {
            let _stop = Stop(&stop);
            let (seen, schedule, clock, stop) = (&seen, &schedule, &clock, &stop);
            let log = LogOfOne::new(vec![spec("in")], 20 * MS);
            let now = move || clock.load(Ordering::Acquire);
            s.spawn(move || {
                run(
                    log,
                    feeder,
                    seen,
                    (schedule, 0, &AtomicU64::new(0)),
                    takes,
                    now,
                    stop,
                )
            });
            // Tick 50 starts 1 s in, tick 51 20 ms after.
            covered(&mut taker, 50);
            assert_eq!(taker.take(51), Take::Uncovered);
            clock.store(60 * MS, Ordering::Release);
            covered(&mut taker, 53);
        });
        assert_eq!(taker.take(54), Take::Uncovered);
        assert_eq!(taker.change(50), None);
        let down = Change {
            from: 51,
            input: 0,
            state: InputState::Filled(Fill::Black),
            flow: None,
        };
        assert_eq!(taker.change(51), Some(down));
    }
}
