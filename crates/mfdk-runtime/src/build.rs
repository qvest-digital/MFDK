//! The lane's build: the wait for the inputs its outputs follow, the build
//! on their flows, and the lane kept until the record it is built on
//! settles.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Instant;

use mfdk_describe::describe::{Domain, Port};
use mfdk_describe::reduce::EntryPoints;
use mfdk_describe::tick::Entry;
use mfdk_mxl::flow::{Essence, FlowDef, media};
use mfdk_obs::health::Beat;
use mfdk_obs::log::{events, log};
use mfdk_replica::observe::Observed;
use mfdk_replica::witness::Readiness;
use mfdk_rt::clock::ClockSteps;
use mfdk_rt::lane::{Fence, OutputSpec};
use mfdk_rt::params::{PENDING, feed};
use mfdk_rt::ring::{Producer, ring};
use mfdk_rt::schedule::Schedule;
use mfdk_time::{ClockStatus, Mxl, Rate};
use serde_json::json;

use crate::catch::Catch;
use crate::control::{Control, Plane};
use crate::exit::Exit;
use crate::instance::follows;
use crate::reducer::Reducer;
use crate::{
    Built, POLL, PUBLISH, Record, bounds, held_ready, inputs, kept_start, lane, obs, outputs,
    record, recorded, replica, retry_wait, routes, select_first, single, start_bound, unsettled,
    verification_outputs, verifier, wait_signal,
};

/// A lane built, and what runs with it.
pub(crate) struct BuiltLane<'i, 'l, F: Entry + EntryPoints> {
    pub lane: Built<'i, 'l, F::Params, Mxl<'l>>,
    /// The record it is built on, of a lane whose outputs follow inputs.
    pub built: Option<Record>,
    pub first: u64,
    pub reducer: Reducer<'i, F>,
    pub verified: Vec<verifier::Output>,
    pub decider: Option<replica::Decider>,
    pub catch: Option<Catch>,
    pub steps: Arc<ClockSteps>,
    /// Each output's name and flow definition.
    pub sent: Vec<(String, FlowDef)>,
    /// Where the supervisor hands a singleton each tick its lane committed,
    /// for its catch.
    pub reported: Option<Producer<u64>>,
}

/// A lane whose outputs follow inputs builds where the entry applies that
/// applies the last of their flows to pass, alike on every replica. Until
/// then a replica runs its leader and the arrival observer, a singleton its
/// log of one, and no output runs.
pub(crate) struct Build<'a, 'i, 'l, F: Entry + EntryPoints> {
    pub plane: &'a Plane<'a, 'i, 'l, F>,
    pub discrete: &'a [bool],
    pub seed: u64,
    /// What the state is reduced at.
    pub at: (usize, Domain, Rate, u64),
    /// When the process started, on a first start, which is unready while
    /// it waits.
    pub waits: Option<Instant>,
    /// The inputs of a singleton on the default floor.
    pub singleton_default: &'a [String],
    pub schedule: Schedule<Mxl<'l>>,
    /// An established replica's probe stays ready through T_unready
    /// unhealthy, from the hold on.
    pub probe: Readiness,
    pub bound: bounds::Hold,
    /// A build the MXL domain failed, on its record, when, why, and how
    /// often on that record: the start stays held.
    pub failed: Option<(Record, Instant, String, u8)>,
    /// The replica's build failed after the lane started elsewhere: it is
    /// a joiner, held `opening` and unready.
    pub opening: bool,
    /// A lane built past its building entry's deadline, or for a record
    /// that moved while it built, and the definitions it is built for: kept
    /// until the record settles, then started from the record's start tick
    /// where the record's definitions build it, else released.
    pub kept: Option<(Vec<String>, BuiltLane<'i, 'l, F>)>,
}

impl<'i, 'l, F> Build<'_, 'i, 'l, F>
where
    F: Entry + EntryPoints,
    F::Config: Sync,
    F::State: Clone + PartialEq,
{
    /// The lane, built and settled, or the exit of a wait that ended;
    /// `Err` refuses the start. `single` is a singleton's log.
    pub(crate) fn lane(
        &mut self,
        single: &mut Option<single::Single>,
    ) -> Result<Result<BuiltLane<'i, 'l, F>, Exit>, Exit> {
        let instance = self.plane.instance;
        loop {
            let built = if instance.followed.is_empty() {
                None
            } else {
                match self.wait(single) {
                    Ok(built) => Some(built),
                    Err(exit) => return Ok(Err(exit)),
                }
            };
            if let Some((defs, mut lane)) = self.kept.take()
                && let Some(i) = built
                    .as_ref()
                    .and_then(|record| kept_start(&defs, record, |at| instance.start_tick(at)))
            {
                let now = instance.math.now();
                let first = select_first(self.plane.replica(), &mut self.schedule, now, i)?;
                log(
                    events::OUTPUT_BUILT,
                    &format!("the lane built is kept for tick {i}, from tick {first}"),
                    json!({"tick": i, "first": first}),
                );
                (lane.built, lane.first) = (built, first);
                return Ok(Ok(lane));
            }
            match (self.build(built.as_ref(), single)?, built) {
                (Ok(lane), Some(on)) if self.unsettled(&on) => {
                    (self.failed, self.kept) = (None, Some((on.1, lane)));
                }
                (Ok(lane), _) => return Ok(Ok(lane)),
                // A lane that builds on its followed inputs refused for their
                // definitions, a member flow held with another definition
                // included: the process does not exit, so a later definition
                // clears it.
                (Err((true, e)), Some(on)) => {
                    log(
                        events::OUTPUT_BUILD_FAILED,
                        &format!("the lane did not build: {}", e.message),
                        json!({"tick": on.0, "error": e.message}),
                    );
                    let why = e.message.clone();
                    instance.obs.hold_start(Some(if self.opening {
                        obs::Hold::Opening(why)
                    } else {
                        obs::Hold::LaneBuilding(Some(why))
                    }));
                    let n = self
                        .failed
                        .take()
                        .filter(|f| f.0 == on)
                        .map_or(1, |f| f.3.saturating_add(1));
                    self.failed = Some((on, Instant::now(), e.message, n));
                }
                (Err((_, e)), _) => return Err(e),
            }
        }
    }

    /// Waits for the record the lane builds on, holding the start, and
    /// returns the exit of a wait that ended before it.
    fn wait(&mut self, single: &mut Option<single::Single>) -> Result<Record, Exit> {
        let (plane, waits) = (self.plane, self.waits);
        let (instance, seen_store, r) = (plane.instance, plane.seen, plane.replica);
        let (obs, math, threads) = (instance.obs, instance.math, instance.threads);
        let (failed, kept) = (&self.failed, &self.kept);
        let followed = &instance.followed;
        // A process holding its start has started: its liveness counts
        // the supervisor's heartbeat from now, and no tick's yet.
        obs.health.start(0);
        let wait = AtomicBool::new(false);
        thread::scope(|s| {
            let mut control = Control::new(&wait);
            plane.arrivals(s, &mut control, &wait)?;
            plane.leader(s, &mut control, &wait)?;
            let owned = |(at, defs): (u64, Vec<&str>)| {
                (at, defs.into_iter().map(str::to_owned).collect::<Vec<_>>())
            };
            let (mut told, mut published) = (Vec::new(), None::<Instant>);
            let built = loop {
                if let Some(signal) = wait_signal(instance.signals, POLL) {
                    let line = format!("signal {signal} before the lane was built");
                    log(events::SIGNAL, &line, json!({"signal": signal}));
                    break Err(Exit::clean());
                }
                if let Some(exit) = control.stopped(r.map(|(r, _)| r)) {
                    break Err(exit);
                }
                obs.health.beat(Beat::Supervisor);
                let built = match r {
                    Some((r, _)) => recorded(r.commands.get().observed()),
                    None => {
                        let seen = seen_store.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        let now = math.now();
                        let log = single.as_mut().expect("a singleton has its log");
                        if let Err(e) = log.observe(&seen, now, now) {
                            break Err(e);
                        }
                        let observed = log.observed();
                        inputs::build_at(&observed, followed, plane.passes).map(owned)
                    }
                };
                let recorded = built.is_some();
                if let Some(built) = built {
                    // A replica builds only where it holds no entry that
                    // builds the lane unresolved: the leader decides one
                    // no engine built on in time, and the lane builds on
                    // the record that decision leaves.
                    let unresolved = r.is_some_and(|(r, _)| {
                        let building = r.commands.get().observed().building(followed);
                        // The kept lane is built for the record.
                        let kept = kept.as_ref().is_some_and(|(defs, _)| *defs == built.1);
                        let waits = if kept { Vec::new() } else { building.clone() };
                        r.exchange.with(|c, now| {
                            c.set_building(waits, now);
                            c.unresolved_here().any(|i| building.contains(&i))
                        })
                    });
                    // A failed build runs again where the record moved,
                    // a decision's restamp the retry. A singleton, its
                    // own leader, restamps it as a leader does; a joiner
                    // whose entry stood, the lane started elsewhere,
                    // creates the refused flow again with backoff.
                    let failed_on = failed.as_ref().map(|f| &f.0);
                    self.opening =
                        r.is_some() && crate::opening(&built, failed_on, unresolved, math.now());
                    let again = failed.as_ref().is_none_or(|(on, when, _, n)| {
                        let wait = retry_wait(r.is_none(), self.opening, *n);
                        *on != built || wait.is_some_and(|wait| when.elapsed() >= wait)
                    });
                    if !unresolved && again {
                        break Ok(built);
                    }
                }
                if published.is_some_and(|at| at.elapsed() < PUBLISH) {
                    continue;
                }
                published = Some(Instant::now());
                let seen = seen_store.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let input_specs = (instance.inputs.as_slice(), followed.as_slice());
                let refusal = |input, digest, def: &str| instance.refusal(input, digest, def);
                let mut pending =
                    |o: &Observed| inputs::pending(o, input_specs, &seen, refusal, &mut told);
                obs.hold_start(Some(match failed {
                    _ if !recorded => obs::Hold::InputsPending(match r {
                        Some((r, _)) => pending(r.commands.get().observed()),
                        None => {
                            pending(&single.as_ref().expect("a singleton has its log").observed())
                        }
                    }),
                    Some((_, _, why, _)) if self.opening => obs::Hold::Opening(why.clone()),
                    failed => obs::Hold::LaneBuilding(failed.as_ref().map(|f| f.2.clone())),
                }));
                obs.health
                    .publish("/delivering", instance.undelivered.clone());
                let (majority, configured) = r.map_or((true, true), |(r, _)| {
                    r.exchange
                        .with(|c, at| (c.majority_contact(at), c.booked_majority(at)))
                });
                let held = !self.opening && held_ready(waits, Instant::now(), majority);
                let bound = start_bound(r, &mut self.bound, held, obs);
                let ready = self
                    .probe
                    .observe(held && configured && !bound, held, math.now());
                obs.set_lifecycle("held");
                if ready != obs.health.ready() {
                    obs.health.set_ready(ready);
                    let msg = if ready { "ready" } else { "not ready" };
                    log(events::READINESS, msg, json!({"ready": ready}));
                    if let Some((r, _)) = r {
                        r.exchange.with(|c, _| c.set_ready(ready));
                    }
                }
                let clock = ClockStatus::read(&math).ok();
                let rt = (threads.strict, threads.require_fifo);
                instance.floor_sources(r.map(|(r, _)| r), self.singleton_default);
                obs.publish_status(obs.health.ready(), clock, 0, rt);
            };
            wait.store(true, Ordering::Release);
            if !self.opening {
                let why = failed.as_ref().map(|f| f.2.clone());
                obs.hold_start(Some(obs::Hold::LaneBuilding(why)));
            }
            built
        })
    }

    /// Builds the lane for `built`, the record its outputs follow, or
    /// returns why it cannot run, with whether it builds again
    /// ([`crate::rebuilds`]); `Err` refuses the start.
    fn build(
        &mut self,
        built: Option<&Record>,
        single: &mut Option<single::Single>,
    ) -> Result<Result<BuiltLane<'i, 'l, F>, (bool, Exit)>, Exit> {
        let (instance, replica) = (self.plane.instance, self.plane.replica());
        let (booking, declared, watched) = (instance.booking, &instance.declared, &instance.inputs);
        let (rate, block, followed) = (
            instance.clock.rate,
            instance.clock.block,
            &instance.followed,
        );
        let component = &booking.descriptor["components"][0];
        let constant = |port: Port<'_>| F::constant(port, &booking.config);
        // A followed output's geometry is that of its input's flow where the
        // lane builds, from the definition's media alone, as every replica
        // judges a flow ([`Instance::refusal`]).
        let defs: Option<Vec<String>> =
            built.map(|(_, defs)| defs.iter().map(|d| media(d)).collect());
        let committed = |input: &str| {
            let k = followed
                .iter()
                .position(|&i| watched[usize::from(i)].name == input)?;
            let cap = watched[usize::from(followed[k])].frame;
            Some((
                defs.as_ref()?[k].as_str(),
                cap.unwrap_or((u32::MAX, u32::MAX)),
            ))
        };
        let outputs = outputs(
            &booking.descriptor,
            &booking.values,
            &booking.outputs,
            booking.replica.as_ref().map(|r| r.slot),
            rate,
            constant,
            committed,
        )?;
        // The essences of the outputs that follow each input, which its later
        // flows keep.
        let essences: Vec<Vec<Essence>> = watched
            .iter()
            .map(|spec| {
                let following = outputs.iter().zip(declared);
                let following = following.filter(|(_, out)| follows(out, spec));
                following.map(|(o, _)| o.def.essence.clone()).collect()
            })
            .collect();
        let (published, shifts) = record(self.schedule.lateness(), instance.raise, watched)
            .ok_or_else(|| Exit::refused("a write lateness past the timeline"))?;
        let outputs: Vec<OutputSpec> = outputs
            .into_iter()
            .map(|mut o| {
                o.def.lateness = Some(published);
                o.def.its_shift = shifts.clone();
                o
            })
            .collect();
        let (feeder, taker) = feed();
        // The commands each tick applies, from a replica's reducer to the
        // fault record its tick thread enters each call in.
        let (told, applied) = ring(PENDING);
        // The reducer pushes the params of each tick from the live state of
        // the timeline: a replica's, which its set's log applies to, or a
        // singleton's, which its journal does. Constructed, and the params of
        // its state derived, before the start tick is chosen, a state that
        // takes long to construct or derive delays the start rather than
        // making the ticks then due late.
        let mut reducer = {
            let (commands, record, recorded) = match (replica, &*single) {
                (Some(r), _) => (r.commands.get(), r.record, r.recorded.as_ref()),
                (None, Some(s)) => (s.commands.get(), s.record, s.recorded.as_ref()),
                (None, None) => return Err(Exit::error("no log of one")),
            };
            let ring = (feeder, told);
            let mut reducer = Reducer::<F>::prepared(
                (&commands, record, recorded),
                &booking.config,
                self.at,
                &instance.math,
                ring,
            )?;
            reducer.inputs = inputs::InputChanges::new(watched.clone(), (rate, block));
            reducer.inputs.follow(essences);
            let observed = commands.observed();
            for (input, spec) in (0..).zip(watched.iter()) {
                let flow = observed.flow.get(&input).and_then(|f| f.last());
                if let Some(def) = flow.and_then(|(_, f)| f.definition.as_deref()) {
                    instance.fills.prepare(input, spec, def);
                }
            }
            reducer.inputs.prepared(instance.fills.clone());
            reducer
        };
        let now = instance.math.now();
        let minimum = built.map(|(at, _)| instance.start_tick(*at));
        let first = select_first(replica, &mut self.schedule, now, minimum.unwrap_or(0))?;
        reducer.outputs(outputs.iter().map(|o| o.name.as_str()));
        let routed = {
            let start = self.schedule.times(first).map_or(now, |t| t.start);
            reducer
                .inputs
                .start(self.plane.logged.get().observed(), start)
        };
        if let Some(i) = minimum {
            log(
                events::OUTPUT_BUILT,
                &format!("the lane builds on its followed inputs at tick {i}, from tick {first}"),
                json!({"tick": i, "first": first}),
            );
        }
        let verified = verification_outputs(&outputs, &booking.outputs, component);
        let mut reported = None;
        let (fence, decider, catch) = match replica {
            Some(r) => {
                let hashed = verified.iter().map(|o| o.hashed).collect();
                let shadow = verifier::Shadow::new(hashed, self.seed, rate);
                let (fence, mut decider, catch) = replica::fence(
                    r,
                    self.plane.splices.to_vec(),
                    self.discrete.to_vec(),
                    block,
                    applied,
                    shadow,
                );
                let senders = outputs.iter().map(|o| routes::command("sender", &o.name));
                decider.senders(senders.collect());
                (
                    Some(Box::new(fence) as Box<dyn Fence + Send>),
                    Some(decider),
                    Some(catch),
                )
            }
            None => {
                let alone = single.as_mut().expect("a singleton has its log");
                let (catch, committed) = alone.catch(applied);
                reported = Some(committed);
                (None, None, Some(catch))
            }
        };
        // A replica's fence counts the steps its scheduler detects; a
        // singleton's lane counts them here.
        let steps = fence
            .as_ref()
            .and_then(|f| f.clock())
            .unwrap_or_else(|| Arc::new(ClockSteps::new(instance.guard)));
        let sent = outputs
            .iter()
            .map(|o| (o.name.clone(), o.def.clone()))
            .collect();
        let lane = lane(
            instance.domain,
            self.schedule,
            (instance.clock.depth, first, block),
            taker,
            routed,
            (outputs, &booking.outputs),
            fence,
        );
        Ok(lane.map(|lane| BuiltLane {
            lane,
            built: built.cloned(),
            first,
            reducer,
            verified,
            decider,
            catch,
            steps,
            sent,
            reported,
        }))
    }

    /// Whether the replica keeps the lane built `on` ([`unsettled`]): built
    /// past the building entry's deadline, it holds the entry unresolved for
    /// the leader's decision.
    fn unsettled(&self, on: &Record) -> bool {
        self.plane.replica().is_some_and(|r| {
            let (record, building) = {
                let commands = r.commands.get();
                let observed = commands.observed();
                (
                    recorded(observed),
                    observed.building(&self.plane.instance.followed),
                )
            };
            let unresolved = r
                .exchange
                .with(|c, _| c.unresolved_here().any(|i| building.contains(&i)));
            unsettled(on, record.as_ref(), unresolved)
        })
    }
}
