//! The input changes a replica's reducer hands its tick thread: the
//! state the set's `InputLiveness` and `InputFlow` observations put each
//! input in at a tick's start, the committed flow judged on this replica
//! ([`mfdk_rt::accept::judge`]).
//!
//! ```text
//! observed at T(k), per input:
//!   IS-05 activation in force routes it ------------> Change { route }
//!   routed to no flow -------------------------------> Filled(fill)
//!   InputFlow in force -> judge(digest, carried, own) -> refused: Absent
//!   InputHistory in force below the reader's need ----> Absent
//!   InputLiveness down ------------------------------> Filled(fill)
//!   else ---------------------------------------------> Live
//!   state or judged flow differs from the last pushed -> Change { from: k }
//! ```

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use mfdk_describe::describe::{Fill, FlowDef, Refuse};
use mfdk_describe::tick::InputState;
use mfdk_mxl::flow::{Essence, black, digest, lateness, media};
use mfdk_obs::log::{self, events};
use mfdk_replica::observe::{Observed, RESYNC_NS};
use mfdk_rt::accept::{Judged, Refusal, judge_prepared};
use mfdk_rt::lane::InputSpec;
use mfdk_rt::params::{Change, Feeder, Flow, Route, Unpushed};
use mfdk_rt::schedule::Schedule;
use mfdk_rt::setup;
use mfdk_time::{IndexMath, Rate};
use serde_json::json;

use crate::arrivals::{Seen, span_ns};
use crate::exit::Exit;
use crate::routes;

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

/// Per input, the black grain of its newest flow, rendered before the
/// reducer needs it: rendering one on the reducer's thread can take longer
/// than the lane waits for a tick's params.
#[derive(Default)]
pub struct Fills(Mutex<BTreeMap<u16, (u64, Vec<u8>)>>);

impl Fills {
    /// Renders the grain of input `input`, of `spec`, for its flow's
    /// definition `def`, unless it is held.
    pub fn prepare(&self, input: u16, spec: &InputSpec, def: &str) {
        let digest = digest(def);
        let known = |(d, _): &(u64, _)| *d == digest;
        if spec.fill != Fill::Black || self.held().get(&input).is_some_and(known) {
            return;
        }
        let Some(mut grain) = black(&media(def)) else {
            return;
        };
        // Refused, the lane counts it as it takes the grain.
        setup::prefault_and_lock(&mut grain);
        self.held().insert(input, (digest, grain));
    }

    /// The grain held for input `input`'s flow of `digest`, once.
    pub(crate) fn take(&self, input: u16, digest: u64) -> Option<Vec<u8>> {
        let mut held = self.held();
        held.get(&input).filter(|(d, _)| *d == digest)?;
        held.remove(&input).map(|(_, grain)| grain)
    }

    fn held(&self) -> std::sync::MutexGuard<'_, BTreeMap<u16, (u64, Vec<u8>)>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Per input, the state and judged flow pushed last; the changes to push.
pub struct InputChanges {
    replaying: bool,
    specs: Vec<InputSpec>,
    /// The domain's rate and the indices a tick holds.
    tick: (Rate, u64),
    /// The flow without its fill, which goes with the change.
    last: Vec<(InputState, Option<Flow>)>,
    /// Per input, the committed digest and this replica's judgment of it,
    /// kept once judged: the definition of a digest does not change.
    judged: Vec<Option<(u64, Judged)>>,
    fills: Arc<Fills>,
    /// Per input, the video essences of the outputs that follow it.
    followed: Vec<Vec<Essence>>,
    /// Per input, whether its history in force was below its need.
    short: Vec<bool>,
    pending: VecDeque<Change>,
    /// Per input, its IS-05 command, what it reads at the last tick, and
    /// what the opener knows: the route in force, then those pending.
    commands: Vec<String>,
    routes: Vec<Route>,
    announced: Vec<Vec<Route>>,
    announcements: VecDeque<(usize, Route)>,
}

impl InputChanges {
    /// Inputs `specs`, in the lane's order, each live with no committed
    /// flow, as the lane starts them, of a domain whose `tick` is its rate
    /// and the indices a tick holds.
    pub fn new(specs: Vec<InputSpec>, tick: (Rate, u64)) -> Self {
        let last = vec![(InputState::Live, None); specs.len()];
        let command = |s: &InputSpec| routes::command("receiver", &s.name);
        let configured = |s: &InputSpec| Route {
            at: 0,
            flow: Some(s.flow.clone()),
        };
        let routes: Vec<Route> = specs.iter().map(configured).collect();
        InputChanges {
            replaying: false,
            tick,
            last,
            judged: vec![None; specs.len()],
            fills: Arc::default(),
            followed: vec![Vec::new(); specs.len()],
            short: vec![false; specs.len()],
            commands: specs.iter().map(command).collect(),
            announced: routes.iter().map(|r| vec![r.clone()]).collect(),
            routes,
            announcements: VecDeque::new(),
            specs,
            pending: VecDeque::new(),
        }
    }

    pub(crate) fn replay(&self) -> Self {
        let mut copy = Self::new(self.specs.clone(), self.tick);
        copy.follow(self.followed.clone());
        copy.routes = self.routes.clone();
        copy.replaying = true;
        copy
    }

    /// The inputs as the lane starts them at `start`: each on the flow the
    /// activation in force there routes it to, an empty id for none.
    pub fn start(&mut self, observed: &Observed, start: u64) -> Vec<InputSpec> {
        let mut specs = self.specs.clone();
        for (i, spec) in specs.iter_mut().enumerate() {
            if let Some(route) = routes::route_at(observed, &self.commands[i], start) {
                spec.flow = route.flow.clone().unwrap_or_default();
                self.routes[i].flow = route.flow;
                self.announced[i] = vec![self.routes[i].clone()];
            }
        }
        specs
    }

    /// Queues for the opener the flow of each activation `pending`, the
    /// commands committed and not applied as `(apply point, name, arguments)`, so it is
    /// open at its tick. Once one was cancelled, the route in force goes
    /// first, which takes back every flow opened for a later one, then those
    /// still pending.
    pub fn announce<'e>(&mut self, pending: impl Iterator<Item = (u64, &'e str, &'e [u8])>) {
        let mut wanted: Vec<_> = self.routes.iter().map(|r| vec![r.clone()]).collect();
        for (at, name, args) in pending {
            let input = self.commands.iter().position(|c| c == name);
            if let Some(i) = input
                && let Some(route) = routes::activates(at, args)
                && route.flow != self.routes[i].flow
            {
                wanted[i].push(route);
            }
        }
        for (i, wanted) in wanted.into_iter().enumerate() {
            let told = &mut self.announced[i];
            // Routes left by the ones in force since.
            told.retain(|r| r.at >= wanted[0].at);
            let known = match wanted.starts_with(told) {
                true => told.len(),
                false => 0,
            };
            let news = wanted[known..].iter().map(|r| (i, r.clone()));
            self.announcements.extend(news);
            *told = wanted;
        }
    }

    /// The route to announce next, taken by
    /// [`InputChanges::announced`].
    pub fn announcement(&self) -> Option<&(usize, Route)> {
        self.announcements.front()
    }

    /// The route [`InputChanges::announcement`] gave is announced.
    pub fn announced(&mut self) {
        self.announcements.pop_front();
    }

    /// Takes the black grains `fills` holds instead of rendering them, and
    /// has it hold those of the flows `observed` has in force.
    pub fn prepared(&mut self, fills: Arc<Fills>, observed: &Observed) {
        for (input, spec) in (0..).zip(&self.specs) {
            let flow = observed.flow.get(&input).and_then(|f| f.last());
            if let Some(def) = flow.and_then(|(_, f)| f.definition.as_deref()) {
                fills.prepare(input, spec, def);
            }
        }
        self.fills = fills;
    }

    /// Pushes the queued changes to `feeder`; false once one is refused,
    /// which stays queued.
    pub(crate) fn hand_over<P>(&mut self, feeder: &mut Feeder<P>) -> bool {
        while let Some(change) = self.pending.pop_front() {
            if let Err(Unpushed::Busy(c) | Unpushed::Covered(c)) = feeder.change(change) {
                self.pending.push_front(c);
                return false;
            }
        }
        true
    }

    pub(crate) fn pop(&mut self) -> Option<Change> {
        self.pending.pop_front()
    }

    /// The shorter of this reader's ring and the history in force.
    /// An input the set fills consumes no replay history.
    pub(crate) fn reach(
        &self,
        i: usize,
        local: Option<u64>,
        observed: &Observed,
        start: u64,
        fit: Fit,
    ) -> u64 {
        if self.last[i].0 != InputState::Live {
            return u64::MAX;
        }
        let input = i as u16;
        let def = observed
            .flow_at(input, start)
            .and_then(|f| f.definition.as_deref());
        let window = fit.need(&self.specs[i], def).saturating_sub(RESYNC_NS);
        local
            .into_iter()
            .chain(observed.history_at(input, start))
            .min()
            .map_or(u64::MAX, |span| span.saturating_sub(window))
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
    /// becomes so. An activation that routes an input to another flow, or to
    /// none, changes it at the first tick from its apply point on. Returns
    /// the refusals of the judgments made.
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
            let route = routes::route_at(observed, &self.commands[i], start);
            let route = route.unwrap_or_else(|| Route {
                at: start,
                flow: Some(spec.flow.clone()),
            });
            // One to the flow it reads already changes nothing.
            let route = (route.flow != self.routes[i].flow).then(|| {
                self.routes[i] = route.clone();
                route
            });
            let closed = self.routes[i].flow.is_none();
            let committed = observed.flow_at(input, start);
            let kept = |(d, j): &(u64, Judged)| {
                committed.is_some_and(|f| f.digest == *d) && j.flow != Flow::Unjudged
            };
            let mut fill = Vec::new();
            if !self.judged[i].as_ref().is_some_and(kept) {
                self.judged[i] = committed.map(|f| {
                    let own = own.get(i).and_then(Option::as_deref);
                    let followed = &self.followed[i];
                    let carried = f.definition.as_deref();
                    let prepared = self.fills.take(input, f.digest);
                    let mut judged = judge_prepared(
                        spec,
                        self.tick,
                        f.digest,
                        (carried, own),
                        followed,
                        prepared,
                        |def| accept(spec, def),
                    );
                    if let Flow::Judged { fill: f, .. } = &mut judged.flow {
                        fill = std::mem::take(f);
                    }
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
            if !self.replaying
                && let Some(o) = crate::obs::get()
            {
                o.input_history(i, history, def.and_then(lateness).map(|(_, e)| e));
            }
            if !self.replaying && short.is_some() && !self.short[i] {
                log::log(
                    events::INPUT_REFUSED,
                    &format!("input {input} does not take its committed flow: history_short"),
                    json!({"input": input, "reason": "history_short", "history_ns": short, "need_ns": need}),
                );
            }
            self.short[i] = short.is_some();
            let state = match (
                closed,
                judged.is_some_and(|j| j.refused.is_some()) || short.is_some(),
                observed.live_at(input, start),
            ) {
                (true, ..) | (_, false, false) => InputState::Filled(spec.fill),
                (_, true, _) => InputState::Absent,
                (_, false, true) => InputState::Live,
            };
            let flow = judged.map(|j| j.flow.clone());
            let (last_state, last_flow) = &mut self.last[i];
            if state == *last_state && flow == *last_flow && route.is_none() {
                continue;
            }
            if !self.replaying
                && let Some(o) = crate::obs::get()
            {
                o.input_change(i, state, closed, k);
            }
            let mut change = flow.clone().filter(|f| last_flow.as_ref() != Some(f));
            if let Some(Flow::Judged { fill: taken, .. }) = &mut change {
                *taken = fill;
            }
            self.pending.push_back(Change {
                from: k,
                input: i,
                state,
                flow: change,
                route,
            });
            (*last_state, *last_flow) = (state, flow);
        }
        refusals
    }

    /// The change to push next.
    pub fn next(&self) -> Option<&Change> {
        self.pending.front()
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
/// no flow here, `absent`; its flow refused, `refused` with why it was not
/// opened or the `refusal` reason, logged once per input and flow in `told`; or read here
/// and taken, yet not committed with its definition, `unentered`, as when
/// the leader cannot read it.
pub fn pending(
    observed: &Observed,
    (inputs, followed): (&[InputSpec], &[u16]),
    seen: &[Seen],
    refusal: impl Fn(u16, u64, &str) -> Option<String>,
    told: &mut Vec<(u16, u64)>,
) -> Vec<serde_json::Value> {
    // A set's leader enters a refused flow without its definition, a
    // singleton with it.
    let entered = |&input: &u16| {
        let last = observed.flow.get(&input).and_then(|f| f.last());
        last.is_some_and(|(_, f)| {
            let def = f.definition.as_deref();
            def.is_some_and(|def| refusal(input, f.digest, def).is_none())
        })
    };
    let why = |&input: &u16| {
        let name = &inputs[usize::from(input)].name;
        let seen = seen.get(usize::from(input));
        let def = seen.and_then(|s| s.def.as_deref());
        let mismatch = seen.and_then(|s| s.mismatch.as_deref());
        let Some(told_of) = def.or(mismatch) else {
            return json!({"name": name, "cause": "absent"});
        };
        let digest = mfdk_mxl::flow::digest(told_of);
        let reason = match def {
            Some(def) => refusal(input, digest, def),
            None => mismatch.map(str::to_owned),
        };
        let Some(reason) = reason else {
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
    followed.iter().filter(|&i| !entered(i)).map(why).collect()
}

#[cfg(test)]
mod tests {
    use crate::common::logged::logged;
    use mfdk_describe::describe::Fill;
    use mfdk_mxl::flow::{Format, digest};

    use mfdk_replica::entry::Body;

    use super::*;
    use mfdk_rt::accept::judge;

    // A followed input holds the lane while it has no committed flow with
    // its definition, and the hold says why from what this replica reads:
    // no flow, a refused one, logged once, one the set has not entered, or
    // one not opened, with both rates.
    #[test]
    fn a_pending_followed_input_says_why_it_holds_the_lane() {
        if let Some(log) =
            logged("inputs::tests::a_pending_followed_input_says_why_it_holds_the_lane")
        {
            let refused = |input, name, reason| {
                let msg =
                    format!("input {name} holds the lane unbuilt: its flow is refused: {reason}");
                json!({"msg": msg, "input": input, "reason": reason})
            };
            let slow = "grain_rate is 50/1, expected 25/1";
            let told = [refused(1, "wide", "width"), refused(4, "slow", slow)];
            assert_eq!(log.of("input.refused"), told);
            return;
        }
        use mfdk_replica::observe::Flow as Entered;
        const RATES: &str = "grain_rate is 50/1, expected 25/1";
        let inputs = ["in", "wide", "gone", "unread", "slow"].map(spec);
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
        let seen = |def: Option<&str>| Seen {
            def: def.map(Into::into),
            ..Seen::default()
        };
        let seen = [
            seen(Some("a")),
            seen(Some("wide")),
            seen(None),
            seen(Some("b")),
            Seen {
                mismatch: Some(RATES.into()),
                ..Seen::default()
            },
        ];
        let refusal = |_, _, d: &str| (d == "wide").then(|| "width".to_owned());
        let mut told = Vec::new();
        // A set's leader enters the refused flow without its definition, a
        // singleton with it.
        for wide in [None, Some("wide")] {
            observed.flow.insert(1, entered(wide));
            let held = pending(
                &observed,
                (&inputs, &[0, 1, 2, 3, 4]),
                &seen,
                refusal,
                &mut told,
            );
            let want = [
                json!({"name": "wide", "cause": "refused", "reason": "width"}),
                json!({"name": "gone", "cause": "absent"}),
                json!({"name": "unread", "cause": "unentered"}),
                json!({"name": "slow", "cause": "refused", "reason": RATES}),
            ];
            assert_eq!(held, want);
        }
        let logged = [(1, digest("wide")), (4, digest(RATES))];
        assert_eq!(told, logged, "logged once");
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
            formats: vec![],
            frame: None,
        }
    }

    fn def(width: u32) -> String {
        json!({"media_type": "video/v210", "frame_width": width, "frame_height": 2,
            "interlace_mode": "progressive", "colorspace": "BT709"})
        .to_string()
    }

    const MS: u64 = 1_000_000;

    fn tick() -> (Rate, u64) {
        (Rate::new(50, 1).unwrap(), 1)
    }

    fn takes(_: &InputSpec, _: &FlowDef) -> Result<(), Refuse> {
        Ok(())
    }

    fn changes(inputs: &mut InputChanges) -> Vec<Change> {
        let mut changes = Vec::new();
        while let Some(c) = inputs.pop() {
            changes.push(c);
        }
        changes
    }

    // The black grain of the flow in force, rendered as the lane is built, is
    // the very buffer the lane gets: the reducer neither renders nor copies one. Without one
    // held, or for another flow, it renders the grain itself.
    #[test]
    fn a_prepared_black_grain_is_handed_over_as_it_is() {
        use mfdk_replica::observe::Flow as Entered;
        let fills = Arc::new(Fills::default());
        let mut inputs = InputChanges::new(vec![spec("in")], tick());
        let mut observed = Observed::default();
        let enter = |observed: &mut Observed, k, width| {
            let definition = Some(def(width));
            let digest = digest(&def(width));
            let entry = (k * 20 * MS, Entered { digest, definition });
            observed.flow.entry(0).or_default().push(entry);
        };
        enter(&mut observed, 1, 48);
        inputs.prepared(fills.clone(), &observed);
        let held = fills.held()[&0].1.as_ptr();
        for (k, width) in [(1, 48), (2, 96)] {
            if k == 2 {
                enter(&mut observed, k, width);
            }
            let at = (k, k * 20 * MS);
            inputs.at(&observed, at, &[None], takes, Default::default());
            let Some(Flow::Judged { fill, .. }) = inputs.pop().unwrap().flow else {
                panic!("not judged");
            };
            assert_eq!(fill, black(&def(width)).unwrap());
            assert!(k > 1 || fill.as_ptr() == held, "rendered or copied");
            assert_eq!(fills.held().is_empty(), k == 1, "handed over once");
            // Held again for a lane built anew, and then of another flow.
            fills.prepare(0, &spec("in"), &def(48));
        }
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
        let mut inputs = InputChanges::new(vec![spec("in")], tick());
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
            route: None,
        };
        assert_eq!(at(2, 100), [change(2, InputState::Filled(Fill::Black))]);
        assert_eq!(at(3, 200), []);
        assert_eq!(at(4, 300), [change(4, InputState::Live)]);
        assert_eq!(at(5, 400), []);
    }

    /// The arguments that activate an input's `enable` and flow `id`.
    fn args(enable: bool, id: &str) -> Vec<u8> {
        let params = json!({"master_enable": enable, "transport_params": [{"mxl_flow_id": id}]});
        let activation = json!({"mode": "activate_immediate"});
        let args = json!({"params": params, "activation": activation, "input": 0});
        args.to_string().into()
    }

    // An activation routes its input at the first tick from its apply
    // point on, one that names the flow in use changes nothing, and one
    // that disables the input closes it to its fill. Enabled again it is
    // live at that activation's tick, though the set saw the input down
    // while it was closed.
    #[test]
    fn an_activation_routes_its_input_at_its_tick() {
        let rx = "mfdk.is05.receiver.in";
        let configured = spec("in").flow;
        let mut observed = Observed::default();
        observed.activate(rx, &args(true, &configured), 100);
        observed.activate(rx, &args(true, "b"), 200);
        observed.activate(rx, &args(false, "b"), 300);
        observed.apply(&Body::InputLiveness {
            input: 0,
            live: false,
            apply_ns: 350,
        });
        observed.activate(rx, &args(true, "b"), 500);
        let mut inputs = InputChanges::new(vec![spec("in")], tick());
        let mut at = |k, start| {
            inputs.at(&observed, (k, start), &[None], takes, Fit::default());
            let change = changes(&mut inputs);
            change.into_iter().map(|c| (c.state, c.route)).next()
        };
        let to = |at, flow: Option<&str>| {
            let flow = flow.map(str::to_owned);
            Some(Route { at, flow })
        };
        assert_eq!(at(1, 100), None, "the flow in use");
        assert_eq!(at(2, 199), None);
        assert_eq!(at(3, 210), Some((InputState::Live, to(200, Some("b")))));
        let fill = InputState::Filled(Fill::Black);
        assert_eq!(at(4, 300), Some((fill, to(300, None))));
        assert_eq!(at(5, 400), None);
        assert_eq!(at(6, 500), Some((InputState::Live, to(500, Some("b")))));
        // A process that starts later starts on the flow then in force.
        let mut late = InputChanges::new(vec![spec("in")], tick());
        assert_eq!(late.start(&observed, 250)[0].flow, "b");
        late.at(&observed, (1, 250), &[None], takes, Fit::default());
        assert_eq!(changes(&mut late), []);
        assert_eq!(late.start(&observed, 310)[0].flow, "");
    }

    // A replica that starts while an audio input is closed opens no flow
    // for it, and takes the silence of the flow the set committed last with
    // its first tick, as the others hold it. An entry without the
    // definition leaves it unable to judge that flow, so it reads apart.
    #[test]
    fn a_replica_started_on_a_closed_input_takes_the_sets_silence() {
        let rx = "mfdk.is05.receiver.in";
        let def = json!({"format": "urn:x-nmos:format:audio", "channel_count": 2,
            "sample_rate": {"numerator": 48_000}})
        .to_string();
        let audio = InputSpec {
            format: Format::Audio,
            fill: Fill::Silence,
            channels: 2,
            ..spec("in")
        };
        let judged = Flow::Judged {
            digest: digest(&def),
            rate: Rate::new(48_000, 1),
            frame: None,
            fill: vec![0; 961 * 4],
        };
        for (definition, want) in [(Some(def.clone()), judged), (None, Flow::Unjudged)] {
            let mut observed = Observed::default();
            observed.apply(&Body::InputFlow {
                input: 0,
                digest: digest(&def),
                definition,
                apply_ns: 100,
            });
            observed.activate(rx, &args(false, "flow"), 200);
            let mut late = InputChanges::new(vec![audio.clone()], tick());
            assert_eq!(late.start(&observed, 300)[0].flow, "");
            late.at(&observed, (9, 300), &[None], takes, Fit::default());
            let change = Change {
                from: 9,
                input: 0,
                state: InputState::Filled(Fill::Silence),
                flow: Some(want),
                route: None,
            };
            assert_eq!(changes(&mut late), [change]);
        }
    }

    // The opener is told the flow of a pending activation once, before it
    // applies; a cancel takes it back with the route in force, and one
    // that only stages, or keeps the flow, is not told.
    #[test]
    fn a_pending_activation_is_announced_and_a_cancelled_one_taken_back() {
        let mut inputs = InputChanges::new(vec![spec("in")], tick());
        let mut told = |pending: Option<&[u8]>| {
            inputs.announce(
                pending
                    .map(|a| (900, "mfdk.is05.receiver.in", a))
                    .into_iter(),
            );
            let told = inputs.announcement().cloned();
            inputs.announced();
            told
        };
        let to = |at, flow: String| {
            (
                0,
                Route {
                    at,
                    flow: Some(flow),
                },
            )
        };
        let staged = br#"{"params": {}, "activation": null}"#;
        assert_eq!(told(Some(staged)), None);
        assert_eq!(told(Some(&args(true, &spec("in").flow))), None);
        let next = args(true, "b");
        assert_eq!(told(Some(&next)), Some(to(900, "b".into())));
        assert_eq!(told(Some(&next)), None);
        assert_eq!(told(None), Some(to(0, spec("in").flow)));
        assert_eq!(told(None), None);
    }

    // An activation cancelled while the next one is pending already, with
    // no tick in between, is taken back before the next one is announced.
    // One that applied is not: its successor alone is news.
    #[test]
    fn an_activation_cancelled_under_a_later_one_is_taken_back() {
        let rx = "mfdk.is05.receiver.in";
        let next = args(true, "b");
        let mut inputs = InputChanges::new(vec![spec("in")], tick());
        let told = |inputs: &mut InputChanges, pending: &[u64]| {
            inputs.announce(pending.iter().map(|at| (*at, rx, &next[..])));
            let told: Vec<u64> = inputs.announcements.drain(..).map(|(_, r)| r.at).collect();
            told
        };
        assert_eq!(told(&mut inputs, &[900]), [900]);
        assert_eq!(told(&mut inputs, &[900, 1000]), [1000]);
        assert_eq!(told(&mut inputs, &[1000]), [0, 1000]);
        assert_eq!(told(&mut inputs, &[1000]), [0u64; 0]);
        let mut observed = Observed::default();
        observed.activate(rx, &next, 1000);
        inputs.at(&observed, (1, 1000), &[None], takes, Fit::default());
        assert_eq!(told(&mut inputs, &[]), [0u64; 0]);
    }

    // A committed flow is judged once on the definition the entry carries
    // or else the replica's own: an input whose `accept` refuses it is
    // absent and its refusal reported once, and a flow neither carries is
    // taken unjudged.
    #[test]
    fn a_committed_flow_is_judged_and_a_refused_one_leaves_the_input_absent() {
        if let Some(log) = logged(
            "inputs::tests::a_committed_flow_is_judged_and_a_refused_one_leaves_the_input_absent",
        ) {
            let msg = "input 1 does not take its committed flow: odd_frame_width";
            let refused = json!({"msg": msg, "input": 1, "reason": "odd_frame_width"});
            assert_eq!(log.of("input.refused"), [refused]);
            return;
        }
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
        let mut inputs = InputChanges::new(specs.clone(), tick());
        let refusals = inputs.at(
            &observed,
            (2, 100),
            &[None, None, None],
            accept,
            Fit::default(),
        );
        let judged = judge(&specs[0], tick(), digest(&d), Some(&d), None, &[], |_| {
            Ok(())
        });
        let refused = Refusal::Accept(Refuse::new("odd_frame_width"));
        assert_eq!(refusals, [(1, refused)]);
        log_refusals(refusals);
        let change = |input, state, flow| Change {
            from: 2,
            input,
            state,
            flow: Some(flow),
            route: None,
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
        let mut inputs = InputChanges::new(specs, tick());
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
        let mut inputs = InputChanges::new(vec![spec("picky")], tick());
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
        let judged = |d: &str| {
            judge(
                &spec("picky"),
                tick(),
                digest(d),
                Some(d),
                None,
                &[],
                |_| Ok(()),
            )
        };
        let absent = |from, d: &str| Change {
            from,
            input: 0,
            state: InputState::Absent,
            flow: Some(judged(d).flow),
            route: None,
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

    #[test]
    fn replay_fills_a_short_input_and_bounds_a_live_one_by_both_histories() {
        let mut observed = Observed::default();
        for (history_ns, apply_ns) in [(59 * MS, 100), (90 * MS, 200)] {
            observed.apply(&Body::InputHistory {
                input: 0,
                history_ns,
                apply_ns,
            });
        }
        let mut inputs = InputChanges::new(vec![spec("in")], tick()).replay();
        let fit = Fit {
            m: 10 * MS,
            ..Fit::default()
        };
        inputs.at(&observed, (1, 100), &[None], takes, fit);
        assert_eq!(inputs.pop().unwrap().state, InputState::Absent);
        assert_eq!(
            inputs.reach(0, Some(40 * MS), &observed, 100, fit),
            u64::MAX
        );
        inputs.at(&observed, (2, 200), &[None], takes, fit);
        assert_eq!(inputs.pop().unwrap().state, InputState::Live);
        assert_eq!(
            inputs.reach(0, Some(120 * MS), &observed, 200, fit),
            80 * MS
        );
        assert_eq!(inputs.reach(0, Some(70 * MS), &observed, 200, fit), 60 * MS);
        assert_eq!(inputs.reach(0, None, &observed, 200, fit), 80 * MS);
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
        let mut inputs = InputChanges::new(vec![spec("in")], tick());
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
        let judged = judge(&spec("in"), tick(), digest(&d), Some(&d), None, &[], |_| {
            Ok(())
        });
        let change = |from, state, flow| Change {
            from,
            input: 0,
            state,
            flow,
            route: None,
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
}
