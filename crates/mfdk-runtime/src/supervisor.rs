//! The supervisor: what the main thread does at each turn while the lane
//! runs, from its first tick to its end.

use std::env;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::thread::{self, ScopedJoinHandle};
use std::time::{Duration, Instant};

use mfdk_describe::describe::Component;
use mfdk_obs::log::{events, log};
use mfdk_replica::contact;
use mfdk_replica::depart::{Class, Drain, Step, Unfinished};
use mfdk_replica::witness::{self, Readiness};
use mfdk_replica::{Member, NodeId};
use mfdk_rt::clock::ClockSteps;
use mfdk_rt::lane::{Fate, Report, Reports};
use mfdk_rt::ring::Producer;
use mfdk_rt::schedule::{Schedule, Timing};
use mfdk_rt::start::Start;
use mfdk_time::{ClockStatus, Mxl};
use openraft::{LogId, RaftMetrics};
use serde_json::{Value, json};

use crate::control::{Control, Run};
use crate::exit::{CLEAN, Exit};
use crate::{
    ARRIVALS, POLL, PUBLISH, Record, Settled, Standing, T_DRAIN, Unhashed, bounds, class_name,
    commit_edge, commit_lateness, content_offset, departure, drained_out, ext, lane_lifecycle,
    monitor, move_start, nmos, not_opened, obs, probed, recorded, release, replica, role_name,
    routes, start_bound, wait_signal,
};

/// The supervisor's state from turn to turn.
pub(crate) struct Supervisor<'a, 'i, 'l, F: Component> {
    pub run: &'a Run<'a, 'i, 'l, F>,
    pub execution: &'a str,
    pub extensions: &'a mut ext::Started,
    pub reports: Reports,
    /// Where it hands a replica's verifier each committed tick.
    pub committed: Option<SyncSender<u64>>,
    /// Where it hands a singleton's catch each committed tick.
    pub reported: Option<Producer<u64>>,
    pub steps: Arc<ClockSteps>,
    pub singleton_default: &'a [String],
    /// The lane's thread ended, its writers not yet released.
    pub joined: &'a AtomicBool,
    pub start: Arc<Start>,
    /// The first tick no other writer committed.
    pub past: u64,
    /// The record a replica's lane is handed over on.
    pub handed: Option<Option<Record>>,
    pub probe: Readiness,
    pub bound: bounds::Hold,
    /// The lane's schedule, at the margin it runs at.
    pub schedule: Schedule<Mxl<'l>>,
    pub clock_verified: Option<bool>,
    /// The start is held until the lane built on its inputs starts.
    pub building: bool,
    /// Ready past the first start's wait while the lane waited.
    pub was_ready: bool,
    pub lane_ready: bool,
    pub state: State,
}

/// Logs that a singleton raised its margin to `margin` ns for input `name`.
fn margin_raised(name: &str, margin: u64) {
    log(
        events::INPUT_MARGIN,
        &format!(
            "input {name}: margin {} us at its flow's rate",
            margin / 1000
        ),
        json!({"input": name, "margin_ns": margin}),
    );
}

/// What the supervisor did and told so far.
#[derive(Default)]
pub(crate) struct State {
    settled: Settled,
    /// When the lane was asked to stop, and how long its thread and the
    /// release of its writers may take from then.
    term: Option<(Instant, Duration)>,
    was_withdrawn: bool,
    unhashed: Unhashed,
    told_late: u64,
    told_steps: u64,
    /// A commit's margin is taken above the earliest commit in force
    /// less one tick period, set anew, with its least, at each change of
    /// the timing.
    in_force: Option<(Timing, Option<contact::Timing>)>,
    draining: Option<(Drain, Instant)>,
    unready: bool,
    /// The departure's step logged last.
    told: String,
    unfinished: Option<Unfinished>,
    published: Option<Instant>,
}

impl State {
    /// Logs the ticks `r` committed after the lane withheld them, when
    /// their count rose.
    fn tell_late(&mut self, r: &replica::Replica) {
        let n = r.committed_late.load(Ordering::Relaxed);
        if n > self.told_late {
            log(
                events::REPLICA_COMMITTED_LATE,
                &format!("{n} ticks committed on the contact core after the lane withheld them"),
                json!({"ticks": n}),
            );
            self.told_late = n;
        }
    }

    /// The step of the departure of `r` now, counted and logged, and when
    /// its signal came; `None` while none is under way.
    fn step(
        &mut self,
        r: &replica::Replica,
        nmos: Option<&(nmos::Nmos, Arc<nmos::Served>)>,
        obs: &obs::Obs,
    ) -> Option<(Step, Instant)> {
        let (d, signalled) = self.draining.as_mut()?;
        let (class, waited_out) = (d.class(), d.timed_out());
        let step = r.drain(d);
        // Counted as the wait ends: the process has T_drain left,
        // in which a scrape reads it.
        if d.timed_out() && !waited_out {
            obs.gate_timed_out();
        }
        if d.class() != class {
            departs(d, nmos);
        }
        let line = departure(&step, d.timed_out());
        if line != self.told {
            log(
                events::DEPARTURE_STEP,
                &format!("departure: {line}"),
                Value::Null,
            );
            self.told = line;
        }
        Some((step, *signalled))
    }
}

/// What a replica's log and contact say at a turn; a singleton's clock is
/// verified and it applies no log.
struct Turn {
    verified: bool,
    applying: bool,
    voters: Vec<NodeId>,
    engines: Vec<(NodeId, String)>,
}

impl<F: Component> Supervisor<'_, '_, '_, F> {
    /// Supervises the lane until it ended, and gives its exit.
    pub(crate) fn run(
        &mut self,
        control: &mut Control<'_>,
        lane_end: ScopedJoinHandle<'_, Exit>,
    ) -> Exit {
        let instance = self.run.plane.instance;
        instance
            .obs
            .health
            .start((8 * instance.tau).max(1_000_000_000));
        // Once the lane was asked to stop, the arrival observer ends within
        // the same bound.
        while !lane_end.is_finished() || self.state.term.is_some() && control.runs(ARRIVALS) {
            self.follow_record();
            if let Some((at, bound)) = self.state.term {
                if Instant::now().duration_since(at) > bound {
                    let joined = self.joined.load(Ordering::Acquire);
                    let released = lane_end.is_finished();
                    drained_out(
                        self.execution,
                        joined,
                        released,
                        bound,
                        self.state.unfinished,
                    );
                }
                thread::sleep(POLL);
                continue;
            }
            if let Some(stopped) = control.stopped(self.run.plane.replica()) {
                self.run.stop.store(true, Ordering::Release);
                let _ = lane_end.join();
                return instance.threads.refused.get().cloned().unwrap_or(stopped);
            }
            let left = match self.state.draining {
                Some(_) => self.depart(),
                None => self.signalled(),
            };
            if !left {
                self.turn();
            }
        }
        let ended = lane_end
            .join()
            .unwrap_or_else(|_| Exit::error("the lane's release panicked"));
        match self.state.unfinished {
            Some(left) if ended.code == CLEAN => Exit::new(CLEAN, left.message()),
            _ => ended,
        }
    }

    fn follow_record(&mut self) {
        let instance = self.run.plane.instance;
        let math = &instance.math;
        let Some((r, _)) = self.run.plane.replica else {
            return;
        };
        let mut candidate = self.run.schedule;
        follow_record(
            &r.commands,
            &mut self.handed,
            |on, now| {
                move_start(
                    on,
                    now,
                    &self.start,
                    |i| r.first_tick(&mut candidate, math.now(), i),
                    self.past,
                    |at| instance.start_tick(at),
                )
            },
            || r.exchange.with(|c, _| c.diverge()),
        );
    }

    /// Takes the departure's step, and returns whether it left: the lane is
    /// asked to stop.
    fn depart(&mut self) -> bool {
        let obs = self.run.plane.instance.obs;
        let Some(r) = self.run.plane.replica() else {
            return false;
        };
        let Some((step, signalled)) = self.state.step(r, self.run.nmos, obs) else {
            return false;
        };
        match step {
            Step::HandOver => {}
            Step::Wait { .. } | Step::Write { .. } => {
                self.state.unready = true;
                obs.health.drain();
            }
            Step::Leave(left) => {
                obs.health.drain();
                self.report_ready(false, false);
                self.state.unfinished = left;
                self.run.stop.store(true, Ordering::Release);
                let now = Instant::now();
                self.state.term = Some((now, release(r.departure.grace, signalled, now)));
                return true;
            }
        }
        thread::sleep(POLL);
        false
    }

    /// Waits for a signal, which starts the drain, and returns whether one
    /// came.
    fn signalled(&mut self) -> bool {
        let instance = self.run.plane.instance;
        let (obs, math, threads) = (instance.obs, &instance.math, instance.threads);
        let Some(signal) = wait_signal(instance.signals, POLL) else {
            return false;
        };
        let signalled = Instant::now();
        log(
            events::SIGNAL,
            &format!("signal {signal}, draining"),
            json!({"signal": signal}),
        );
        obs.set_lifecycle("draining");
        self.extensions.drain("signal", T_DRAIN);
        match self.run.plane.replica() {
            Some(r) => {
                let d = r.depart(|n| env::var(n).ok(), r.departure);
                departs(&d, self.run.nmos);
                self.state.draining = Some((d, signalled));
            }
            None => {
                obs.health.drain();
                self.report_ready(false, false);
                // The last page, as the loop publishes no more.
                let clock = ClockStatus::read(math).ok();
                let rt = (threads.strict, threads.require_fifo);
                obs.publish_status(false, clock, self.steps.count(), rt);
                self.run.stop.store(true, Ordering::Release);
                self.state.term = Some((Instant::now(), T_DRAIN));
            }
        }
        true
    }

    /// What /readyz answers is logged on a change; the lane's own
    /// readiness, less the start check's hold, is told to the set's
    /// peers, whose order of baselines ranks a ready replica first.
    /// `ready` is what /readyz answers, `is_ready` the lane's own.
    fn report_ready(&mut self, ready: bool, is_ready: bool) {
        if ready != self.was_ready {
            let msg = if ready { "ready" } else { "not ready" };
            log(events::READINESS, msg, json!({"ready": ready}));
            self.was_ready = ready;
        }
        if is_ready != self.lane_ready {
            self.lane_ready = is_ready;
            if let Some((r, _)) = self.run.plane.replica {
                r.exchange.with(|c, _| c.set_ready(is_ready));
            }
        }
    }

    fn turn(&mut self) {
        let instance = self.run.plane.instance;
        let (obs, math) = (instance.obs, &instance.math);
        // Read before the reports, so that a tick reported by `now`
        // counts.
        let now = math.now();
        self.take_reports(now);
        let stepped = self.tell_counts();
        self.follow_timing();
        let set = self.follow_set();
        self.clock_verified = self.run.plane.replica().map(|_| set.verified);
        self.monitor(now, &set.engines);
        let clock = ClockStatus::read(math).ok();
        obs.sample(obs::Sample {
            steps: stepped,
            lane: self.reports.counts(),
            kernel_tai: clock.map(|c| c.kernel_tai_offset_s),
        });
        let standing = self.stand(now, &set);
        if self
            .state
            .published
            .is_none_or(|at| at.elapsed() >= PUBLISH)
        {
            self.state.published = Some(Instant::now());
            self.publish(now, clock, stepped, &standing, &set);
        }
    }

    /// Takes the lane's reports since the last turn.
    fn take_reports(&mut self, now: u64) {
        let (run, instance) = (self.run, self.run.plane.instance);
        let (booking, obs, logged) = (instance.booking, instance.obs, run.plane.logged);
        let (monitors, schedule) = (monitors(run.nmos), self.schedule);
        if let Some(m) = monitors {
            m.follow(logged.get().observed());
        }
        while let Some(report) = self.reports.pop() {
            if let (
                Some(c),
                Report::Tick {
                    tick,
                    fate: Fate::Committed,
                    ..
                },
            ) = (&self.committed, report)
            {
                self.state.unhashed.queue(c, tick);
            }
            logged
                .on_air()
                .report(&schedule, &report, run.plane.replica.is_none());
            if let Some((end, lateness)) = commit_lateness(&schedule, &report) {
                obs.committed(end, lateness);
            }
            if let (
                Some(r),
                Report::Tick {
                    tick,
                    fate: Fate::Committed,
                    ..
                },
            ) = (&mut self.reported, report)
            {
                let _ = r.push(tick);
            }
            if let Report::Foreign { output, .. } = report {
                run.verified[output].foreign.store(true, Ordering::Release);
            }
            if let Report::Margin { input, margin } = report {
                margin_raised(&booking.inputs[input].name, margin);
            }
            obs.report(&report);
            if let Some(m) = monitors {
                m.report(
                    &report,
                    &schedule,
                    || obs.input_filled(),
                    now,
                    self.clock_verified,
                );
            }
            if let Some((event, line)) = self.state.settled.take(report, &booking.outputs) {
                log(event, &line, Value::Null);
            }
        }
    }

    /// Logs the counts that rose and the inputs that did not open since the
    /// last turn, and returns the clock's steps so far.
    fn tell_counts(&mut self) -> u64 {
        let booking = self.run.plane.instance.booking;
        self.state.unhashed.tell(Instant::now());
        if let Some(r) = self.run.plane.replica() {
            self.state.tell_late(r);
        }
        let stepped = self.steps.count();
        if stepped > self.state.told_steps {
            log(
                events::CLOCK_STEPPED,
                &format!("the clock stepped, {stepped} steps so far"),
                json!({"steps": stepped}),
            );
            self.state.told_steps = stepped;
        }
        while let Some((input, absent)) = self.reports.refused() {
            let name = &booking.inputs[input].name;
            log(
                events::INPUT_UNOPENED,
                &format!("input {name}: {}", not_opened(&absent)),
                json!({"input": name}),
            );
        }
        stepped
    }

    /// Follows the margin and the timing in force.
    fn follow_timing(&mut self) {
        let instance = self.run.plane.instance;
        // The lane moved it, past no overflow, and a report saying so
        // may be dropped.
        let _ = self
            .schedule
            .set_margin(self.run.margin.load(Ordering::Acquire));
        let timing = (
            self.schedule.timing(),
            self.run
                .plane
                .replica()
                .map(|r| r.exchange.with(|c, at| c.timing(at))),
        );
        if self.state.in_force != Some(timing) {
            // A replica's margin is the replicated one in force.
            let m = timing.1.map_or(timing.0.margin, |t| t.m);
            instance
                .obs
                .timing_changed(commit_edge(&self.schedule, m, instance.math.now()));
        }
        self.state.in_force = Some(timing);
    }

    /// Follows a replica's log and contact, and exports what they say.
    fn follow_set(&mut self) -> Turn {
        let instance = self.run.plane.instance;
        let obs = instance.obs;
        let Some(r) = self.run.plane.replica() else {
            return Turn {
                verified: true,
                applying: false,
                voters: Vec::new(),
                engines: Vec::new(),
            };
        };
        r.read_inputs(|| instance.read_inputs());
        let withdrawn = r.exchange.with(|c, _| c.withdrawn().is_some());
        if withdrawn != self.state.was_withdrawn {
            let msg = if withdrawn { "withdrawn" } else { "resumed" };
            log(
                events::REPLICA_WITHDRAWAL,
                msg,
                json!({"withdrawn": withdrawn}),
            );
            self.state.was_withdrawn = withdrawn;
        }
        let m = r.raft.metrics().borrow().clone();
        let config = m.membership_config.membership();
        let voters = config.voter_ids().collect::<Vec<_>>();
        let engines = (config.nodes())
            .filter(|(id, n)| n.slot != witness::SLOT && voters.contains(id))
            .map(|(id, n)| (*id, n.slot.clone()))
            .collect();
        let sample = replica_sample(r, &m, || {
            ClockStatus::read(&instance.math).map_or(0, |c| c.kernel_tai_offset_s)
        });
        let verified = sample.verified;
        let applying = applying(r, m.last_applied);
        obs.replica(sample);
        let mut nodes = config.nodes();
        let seat = nodes.find(|(_, n)| n.slot == witness::SLOT);
        obs.contact(&r.exchange, seat.map(|(id, _)| *id));
        obs.store(&r.store);
        Turn {
            verified,
            applying,
            voters,
            engines,
        }
    }

    /// Turns the monitors, and shares an engine's with the others.
    fn monitor(&self, now: u64, engines: &[(NodeId, String)]) {
        let clock_verified = self.clock_verified;
        if let Some(m) = monitors(self.run.nmos) {
            m.turn(self.schedule.tick_ns(), now, clock_verified);
            if let Some((r, _)) = self.run.plane.replica {
                m.share(now, engines, |own| {
                    r.exchange.with(|c, at| {
                        c.set_ports(own);
                        (c.me(), c.port_records(at))
                    })
                });
            }
        }
    }

    /// What the process reports of its ticks at `now`: its readiness and
    /// lifecycle, set and told.
    fn stand(&mut self, now: u64, set: &Turn) -> Standing {
        let (plane, instance) = (self.run.plane, self.run.plane.instance);
        let (obs, replica) = (instance.obs, plane.replica);
        let keyed = replica.map_or(0, |(r, _)| r.keyed.load(Ordering::Acquire));
        // Its connections name the domain, so a port serves none before
        // the domain's id is read.
        let connects = self.run.nmos.is_none_or(|(n, _)| n.domain_read());
        let able = !self.state.unready && connects && instance.threads.fifo();
        let standing = self
            .state
            .settled
            .standing(&self.schedule, keyed, able, now);
        // A built lane starts once every output wrote its first tick,
        // or withheld it for the replica's key alone.
        if self.building && standing.started {
            self.building = false;
            obs.hold_start(None);
        }
        let is_ready = standing.ready;
        let (majority, configured) = replica.map_or((true, true), |(r, _)| {
            r.exchange
                .with(|c, at| (c.majority_contact(at), c.booked_majority(at)))
        });
        // The start check holds the readiness the probe and the peers
        // see, not the lane: it commits on.
        let free = is_ready && !start_bound(replica, &mut self.bound, is_ready, obs);
        let probed = probed(&mut self.probe, free, majority, configured, now);
        // Published before a change is logged: /readyz, unready while
        // draining, answers as the last readiness line says.
        obs.health.set_ready(probed);
        self.report_ready(obs.health.ready(), free);
        let current = obs.lifecycle();
        let member = current == Some("restart_wait")
            && replica.is_some_and(|(r, _)| r.exchange.with(|c, _| c.member(r.id)));
        obs.set_lifecycle(lane_lifecycle(
            current,
            member,
            is_ready,
            self.state.was_withdrawn,
            set.verified,
            set.applying,
        ));
        standing
    }

    /// Publishes `/status`, `/delivering` and `/replicas`.
    fn publish(
        &self,
        now: u64,
        clock: Option<ClockStatus>,
        stepped: u64,
        standing: &Standing,
        set: &Turn,
    ) {
        let (plane, instance) = (self.run.plane, self.run.plane.instance);
        let (obs, threads, booking) = (instance.obs, instance.threads, instance.booking);
        let (rate, block) = (instance.clock.rate, instance.clock.block);
        let (logged, replica) = (plane.logged, plane.replica());
        let rt = (threads.strict, threads.require_fifo);
        instance.floor_sources(replica, self.singleton_default);
        for (i, spec) in (0..).zip(&instance.inputs) {
            let command = routes::command("receiver", &spec.name);
            let route = routes::route_at(logged.get().observed(), &command, now);
            let flow = route.map_or_else(|| Some(spec.flow.clone()), |r| r.flow);
            let def = instance.definition(replica, i, now);
            let offset = content_offset(spec, def.as_deref(), (rate, block));
            let reads = flow.map(|flow| (flow, instance.domain_id.clone()));
            obs.input_reads(usize::from(i), reads, offset);
        }
        let configuration = replica.map(configuration);
        if let Some(c) = &configuration {
            obs.membership(c.clone());
        }
        obs.publish_status(obs.health.ready(), clock, stepped, rt);
        let outputs: Vec<Value> = (0..)
            .zip(&booking.outputs)
            .map(|(i, o)| {
                let command = routes::command("sender", &o.name);
                let on = routes::written_at(logged.get().observed(), &command, now);
                obs.output_off(i, !on);
                json!({"name": o.name, "newestWritten": self.state.settled.newest.filter(|_| on),
                       "atClock": standing.at_clock, "disabled": !on})
            })
            .collect();
        obs.health
            .publish("/delivering", json!({ "outputs": outputs }));
        if let Some(r) = replica {
            let heard =
                (r.exchange).with(|c, at| mfdk_replica::series::voters(c, r.id, &set.voters, at));
            let ready = obs.health.ready();
            obs.health.publish(
                "/replicas",
                json!({
                    "ready": ready,
                    "voters": heard,
                    "configuration": configuration,
                    "unheard": r.exchange.unheard(),
                }),
            );
        }
    }
}

fn monitors(nmos: Option<&(nmos::Nmos, Arc<nmos::Served>)>) -> Option<&monitor::Monitors> {
    nmos.and_then(|(n, _)| n.monitors.as_deref())
}

/// Whether `r`, whose log is applied through `applied`, knows of a newer
/// commit.
fn applying(r: &replica::Replica, applied: Option<LogId<NodeId>>) -> bool {
    r.exchange.with(|c, _| c.behind(applied))
}

/// The newest configuration of `r`'s set, as `/replicas` and `/status`
/// carry it.
fn configuration(r: &replica::Replica) -> Value {
    let m = r.raft.metrics().borrow().clone();
    let config = m.membership_config.membership();
    let halves = (config.get_joint_config().iter())
        .map(|half| half.iter().map(|id| id.to_string()).collect::<Vec<_>>());
    let learners = config.learner_ids().map(|id| id.to_string());
    json!({
        "halves": halves.collect::<Vec<_>>(),
        "learners": learners.collect::<Vec<_>>(),
        "committed": m.last_applied >= *m.membership_config.log_id(),
    })
}

/// Logs the departure's class and gate, and takes the Node off the registry
/// where the whole set stops.
fn departs(d: &Drain, nmos: Option<&(nmos::Nmos, Arc<nmos::Served>)>) {
    // Only a stop of the whole set takes the Node off the registry;
    // a roll keeps it.
    if let (Some((n, _)), Class::Stop | Class::AllDeparting) = (nmos, d.class()) {
        n.delete();
    }
    let gate = if d.gated() { ", gated" } else { "" };
    let class = class_name(d.class());
    log(
        events::DEPARTURE_CLASS,
        &format!("departing: {class}{gate}"),
        json!({"class": class, "gated": d.gated()}),
    );
}

/// What the control plane of `r` says, `m` being its log's metrics.
fn replica_sample(
    r: &replica::Replica,
    m: &RaftMetrics<NodeId, Member>,
    tai_offset: impl FnOnce() -> i32,
) -> obs::ReplicaSample {
    r.exchange.with(|c, at| obs::ReplicaSample {
        role: role_name(m.state),
        term: m.current_term,
        commit: c.last_committed().map_or(0, |l| l.index),
        applied: m.last_applied.map_or(0, |l| l.index),
        verified: c.clock_verified(at),
        guard_ns: c.timing(at).g,
        diverged: c.diverged(),
        committed_late: r.committed_late.load(Ordering::Relaxed),
        restarted: r.commands.get().observed().restarted.map(|(cause, at, _)| {
            // Unix seconds: the TAI instant less the kernel's
            // TAI offset in force.
            let offset = tai_offset();
            (cause.as_str(), at as f64 / 1e9 - f64::from(offset))
        }),
        raise_refused: r.raise_refused.load(Ordering::Relaxed),
        raise_capped: r.raise_capped.load(Ordering::Relaxed),
    })
}

/// A revised record can move only an unstarted lane on the same
/// definitions, from `handed` by `to`. Even with enough build lead, a tick
/// below the takeover limit would reopen committed data. The replica
/// diverges if it cannot adopt the revision.
///
/// `to` and `diverge` ask for the exchange, whose holders wait for the
/// commands: they run with the commands free.
fn follow_record(
    commands: &replica::Live,
    handed: &mut Option<Option<Record>>,
    to: impl FnOnce(Option<&Record>, Option<&Record>) -> Option<u64>,
    diverge: impl FnOnce(),
) {
    let Some(on) = handed else { return };
    // In a condition the guard would live through its body.
    let now = recorded(commands.get().observed());
    if now == *on {
        return;
    }
    if let Some(i) = to(on.as_ref(), now.as_ref()) {
        log(
            events::OUTPUT_BUILT,
            &format!("the lane handed over starts at tick {i}"),
            json!({"tick": i, "first": i}),
        );
        *handed = Some(now);
    } else {
        log(
            events::REPLICA_START_MOVED,
            "the record moved after the lane started, to a start tick too soon \
             to start at, or onto other definitions: diverged",
            json!({"at": on.as_ref().map(|r| r.0), "moved_to": now.map(|r| r.0)}),
        );
        diverge();
        *handed = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::Set;
    use crate::common::logged::logged;
    use crate::obs::tests::{obs, value};
    use mfdk_replica::depart::T_GATE;
    use mfdk_replica::exchange::tai_now;
    use openraft::CommittedLeaderId;

    /// Slot 0 of a set of three, alone.
    fn engine() -> (Set, replica::Replica) {
        let set = Set::new(3, false);
        let r = set.engine(0, [7; 32]).unwrap();
        (set, r)
    }

    // The exchange is asked for with the commands free: the leader holds it
    // and asks for them.
    #[test]
    fn the_exchange_is_never_asked_for_while_the_commands_are_held() {
        if let Some(log) =
            logged("supervisor::tests::the_exchange_is_never_asked_for_while_the_commands_are_held")
        {
            let msg = "the record moved after the lane started, to a start tick too soon \
                       to start at, or onto other definitions: diverged";
            let moved = json!({"msg": msg, "at": 1, "moved_to": null});
            assert_eq!(log.of("replica.start_moved"), [moved]);
            return;
        }
        let (_set, r) = engine();
        let free = || r.commands.timeline().try_lock().is_ok();
        // Its log records no build yet.
        let stale = Some((1, Vec::new()));
        for moves in [Some(7), None] {
            let (mut handed, mut asked) = (Some(stale.clone()), Vec::new());
            let mut diverged = false;
            let to = |_: Option<&Record>, _: Option<&Record>| {
                asked.push(free());
                moves
            };
            follow_record(&r.commands, &mut handed, to, || diverged = free());
            assert_eq!(asked, [true]);
            assert_eq!(diverged, moves.is_none());
            assert_eq!(handed, moves.map(|_| None));
        }
        r.stop();
    }

    // A replica that knows of a commit its log has not applied exports so. In
    // a running engine that lasts for milliseconds, or it withdraws.
    #[test]
    fn a_replica_behind_the_log_exports_applying() {
        let (_set, r) = engine();
        let o = obs("lockstep");
        let exported = || {
            let behind = applying(&r, r.raft.metrics().borrow().last_applied);
            o.set_lifecycle(lane_lifecycle(None, true, false, false, true, behind));
            let text = o.registry.render();
            ["starting", "applying"]
                .map(|s| value(&text, &format!("mfdk_lifecycle_state{{state=\"{s}\"}}")))
        };
        assert_eq!(exported(), [1.0, 0.0]);
        let newer = LogId::new(CommittedLeaderId::new(1, r.id), 100);
        r.exchange.with(|c, _| c.note_commit(newer));
        assert_eq!(exported(), [0.0, 1.0]);
        r.stop();
    }

    // What the replica counts reaches the series of its own name.
    #[test]
    fn a_replicas_counts_reach_their_series() {
        let (_set, r) = engine();
        let o = obs("lockstep");
        let export = || {
            let m = r.raft.metrics().borrow().clone();
            o.replica(replica_sample(&r, &m, || 37));
            let text = o.registry.render();
            [
                "mfdk_replica_diverged{output=\"out\"}",
                "mfdk_replica_committed_late_total",
                "mfdk_replica_raise_refused_total{field=\"margin_ceiling\"}",
                "mfdk_replica_raise_capped{field=\"margin_ceiling\"}",
            ]
            .map(|series| value(&text, series))
        };
        assert_eq!(export(), [0.0; 4]);
        r.committed_late.store(6, Ordering::Relaxed);
        assert_eq!(export(), [0.0, 6.0, 0.0, 0.0]);
        r.raise_refused.store(2, Ordering::Relaxed);
        assert_eq!(export(), [0.0, 6.0, 2.0, 0.0]);
        r.raise_capped.store(true, Ordering::Relaxed);
        assert_eq!(export(), [0.0, 6.0, 2.0, 1.0]);
        // Built, it would rebuild in place within a report period.
        r.exchange.with(|c, _| {
            c.set_built(false, false);
            c.diverge();
        });
        assert_eq!(export(), [1.0, 6.0, 2.0, 1.0]);
        // Reading a count leaves it to count on.
        r.committed_late.fetch_add(1, Ordering::Relaxed);
        r.raise_refused.fetch_add(1, Ordering::Relaxed);
        assert_eq!(export(), [1.0, 7.0, 3.0, 1.0]);
        r.stop();
    }

    // A count of late commits is told when it rose, not each turn.
    #[test]
    fn late_commits_are_told_when_their_count_rises() {
        if let Some(log) = logged("supervisor::tests::late_commits_are_told_when_their_count_rises")
        {
            let told = [2, 5].map(|n| {
                let msg =
                    format!("{n} ticks committed on the contact core after the lane withheld them");
                json!({"msg": msg, "ticks": n})
            });
            assert_eq!(log.of("replica.committed_late"), told);
            return;
        }
        let (_set, r) = engine();
        let mut state = State::default();
        for n in [0, 2, 2, 5, 5] {
            r.committed_late.store(n, Ordering::Relaxed);
            state.tell_late(&r);
        }
        r.stop();
    }

    #[test]
    fn a_raised_margin_is_told_with_its_input() {
        if let Some(log) = logged("supervisor::tests::a_raised_margin_is_told_with_its_input") {
            let msg = "input cam: margin 1500 us at its flow's rate";
            let raised = json!({"msg": msg, "input": "cam", "margin_ns": 1_500_900});
            assert_eq!(log.of("input.margin"), [raised]);
            return;
        }
        margin_raised("cam", 1_500_900);
    }

    // A gate that ends at its bound counts once, at the step that ends it.
    #[test]
    fn a_departure_past_its_gate_counts_one_timeout() {
        let (_set, r) = engine();
        let o = obs("lockstep");
        let timeouts = || {
            let text = o.registry.render();
            value(&text, "mfdk_replica_departure_gate_timeouts_total")
        };
        let signalled = Instant::now();
        let since = |at| State {
            draining: Some((Drain::new(Class::Roll, false, r.departure, at), signalled)),
            ..State::default()
        };
        let step = since(tai_now()).step(&r, None, &o);
        assert_eq!(step, Some((Step::Wait { gated: true }, signalled)));
        assert_eq!(timeouts(), 0.0);
        let mut late = since(tai_now() - T_GATE);
        for _ in 0..2 {
            let step = late.step(&r, None, &o);
            assert_eq!(step, Some((Step::Wait { gated: false }, signalled)));
            assert_eq!(timeouts(), 1.0);
        }
        r.stop();
    }
}
