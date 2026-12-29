//! What the jobs of a process share, from the domain's opening on: the
//! configuration, what is derived from it once, and what the process
//! opened. Its methods read the inputs, start the log and judge a flow.

use std::env;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use mfdk_describe::describe::{Component, Ui};
use mfdk_describe::reduce::EntryPoints;
use mfdk_describe::tick::Entry;
use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::{Mismatch, Unresolved, geometry, media};
use mfdk_obs::health::Beat;
use mfdk_obs::log::{events, log};
use mfdk_replica::contact;
use mfdk_replica::kube::Starting;
use mfdk_replica::stamp::start_tick;
use mfdk_rt::accept::judge;
use mfdk_rt::lane::{InputSpec, continuous_rate};
use mfdk_rt::schedule::catch_up_budget;
use mfdk_time::{ClockStatus, Mxl, Rate};
use mxl_sys::Libmxl;
use serde_json::{Value, json};

use crate::exit::Exit;
use crate::{
    ClockDomain, INPUTS_WAIT, PUBLISH, Threads, ahead_ns, arrivals, auth, bounds, fixed,
    floor_source, is05_commands, margin, obs, observer, replica, routes, single, start,
    starting_margin, wait_signal,
};

/// What the jobs of a process read alike.
pub(crate) struct Instance<'a, 'l, F: Component> {
    pub booking: &'a start::Booking<F>,
    pub clock: &'a ClockDomain,
    pub threads: &'a Threads,
    pub signals: &'a libc::sigset_t,
    pub obs: &'static obs::Obs,
    pub libmxl: &'l Libmxl,
    pub domain: &'a Domain<'l>,
    pub math: Mxl<'l>,
    /// The lane's order.
    pub inputs: Vec<InputSpec>,
    /// The configured outputs as declared, the lane's order.
    pub declared: Vec<&'a Value>,
    /// The inputs an output takes its geometry from, the lane's order.
    pub followed: Vec<u16>,
    /// Whether an output is audio.
    pub continuous: bool,
    /// The length of a tick, ns.
    pub tau: u64,
    /// The clock guard, ns.
    pub guard: u64,
    /// How far a raise may take the margin past its starting value, in ns.
    pub raise: u64,
    /// What the arrival observer last saw of each input of a singleton.
    pub single_seen: Mutex<Vec<arrivals::Seen>>,
    /// What `/delivering` serves until the lane runs: every output pending.
    pub undelivered: Value,
    pub domain_id: String,
}

/// Whether the geometry of the declared output `out` follows `spec`.
pub(crate) fn follows(out: &Value, spec: &InputSpec) -> bool {
    out["geometry"]["follow"] == spec.name.as_str()
}

impl<F: Component> Instance<'_, '_, F> {
    /// The start tick of the apply point `at`.
    pub(crate) fn start_tick(&self, at: u64) -> u64 {
        start_tick(&self.math, self.clock.rate, self.clock.block, at)
    }

    /// The starting values the first read of every input gives, which the
    /// bootstrap marker carries: a set's first start, or a singleton's,
    /// held `inputs_pending` while it waits for a flow.
    pub(crate) fn starting_values(&self) -> Result<Starting, Exit> {
        let (obs, domain, math) = (self.obs, self.domain, self.math);
        let (threads, signals) = (self.threads, self.signals);
        let ClockDomain {
            rate, block, depth, ..
        } = *self.clock;
        let deadline = Instant::now() + INPUTS_WAIT;
        let mut signalled = None;
        obs.health.start(0);
        let (m, default_floor) = starting_margin(
            &self.inputs,
            (rate, block, depth, self.guard),
            |flow| domain.flow_def(flow).ok(),
            |absent| {
                obs.health.beat(Beat::Supervisor);
                let absent = absent.iter().map(|n| json!({"name": n, "cause": "absent"}));
                obs.hold_start(Some(obs::Hold::InputsPending(absent.collect())));
                obs.set_lifecycle("held");
                let clock = ClockStatus::read(&math).ok();
                obs.publish_status(false, clock, 0, (threads.strict, threads.require_fifo));
                signalled = wait_signal(signals, PUBLISH);
                signalled.is_none() && Instant::now() < deadline
            },
        );
        obs.hold_start(None);
        if let Some(signal) = signalled {
            let line = format!("signal {signal} in the first read of the inputs");
            log(events::SIGNAL, &line, json!({"signal": signal}));
            return Err(Exit::clean());
        }
        let timing = self.floor(m)?;
        Ok(Starting {
            timing,
            default_floor,
        })
    }

    /// The contact timing at the starting margin `m`.
    pub(crate) fn floor(&self, m: u64) -> Result<contact::Timing, Exit> {
        let name = &self.clock.name;
        replica::floor(&self.booking.descriptor, m, self.tau, !self.continuous)
            .ok_or_else(|| Exit::refused(format!("domain {name}: no contact timing")))
    }

    /// A read of every input that waits for no flow, for a `Restart` that
    /// finds no bootstrap marker: an absent input takes the default floor.
    pub(crate) fn read_inputs(&self) -> Option<Starting> {
        let ClockDomain {
            rate, block, depth, ..
        } = *self.clock;
        let read = |flow: &str| self.domain.flow_def(flow).ok();
        let (tick, wait) = ((rate, block, depth, self.guard), |_: &[&str]| false);
        let (m, default_floor) = starting_margin(&self.inputs, tick, read, wait);
        let timing = self.floor(m).ok()?;
        Some(Starting {
            timing,
            default_floor,
        })
    }

    /// The definition of the flow input `input` reads at `now`, while one is
    /// known: a replica's from its log, a singleton's from what it sees of
    /// its inputs.
    pub(crate) fn definition(
        &self,
        r: Option<&replica::Replica>,
        input: u16,
        now: u64,
    ) -> Option<String> {
        match r {
            Some(r) => {
                (r.commands.get().observed().flow_at(input, now)).and_then(|f| f.definition.clone())
            }
            None => (self.single_seen.lock().unwrap_or_else(|e| e.into_inner()))
                .get(usize::from(input))
                .and_then(|s| s.def.clone()),
        }
    }

    /// Sets each input's floor source in `/status`, from the inputs on the
    /// default floor, `singleton` those of a singleton, and the definition
    /// of the flow it reads.
    pub(crate) fn floor_sources(&self, r: Option<&replica::Replica>, singleton: &[String]) {
        let default = match r {
            Some(r) => r.default_floor(),
            None => Some(singleton.to_vec()),
        };
        let now = self.math.now();
        let sources: Vec<Option<&str>> = (0..)
            .zip(&self.inputs)
            .map(|(i, spec)| {
                let def = self.definition(r, i, now);
                let absent = default.as_ref().is_some_and(|d| d.contains(&spec.name));
                floor_source(absent, spec.floor.is_some(), def.as_deref())
            })
            .collect();
        self.obs.set_floor_sources(&sources);
    }

    /// The margin each input needs reading a flow of a definition.
    pub(crate) fn input_floors(&self) -> replica::InputFloor {
        let ClockDomain { rate, block, .. } = *self.clock;
        let (specs, g) = (self.inputs.clone(), self.guard);
        Box::new(move |input, def| {
            let spec = specs.get(usize::from(input));
            spec.map_or_else(Default::default, |spec| {
                replica::input_floor(spec, def, (rate, block), g)
            })
        })
    }

    /// Starts the replica's control plane, before the lane: its timing is
    /// the schedule's hold and window. Returns it with the set's starting
    /// timing, or the exit of a start that ended before the log gave it.
    pub(crate) fn start_replica(
        &self,
        r: &start::Replica,
        ui: Option<(Ui, Option<String>)>,
    ) -> Result<(replica::Replica, contact::Timing), Exit> {
        let (booking, obs, domain, math) = (self.booking, self.obs, self.domain, self.math);
        let (threads, signals, continuous) = (self.threads, self.signals, self.continuous);
        let ClockDomain {
            rate,
            block,
            compute,
            ..
        } = *self.clock;
        // Until the log gives one, where this start does not
        // initialise the set.
        let local = margin(&self.inputs, |flow| {
            let def = domain.flow_def(flow).ok()?;
            continuous_rate(&def, rate, block).ok()
        });
        let timing = self.floor(local)?;
        let video = !continuous;
        let setup = replica::Setup {
            replica: r,
            descriptor: &booking.descriptor,
            timing,
            first_read: Box::new(|| self.starting_values()),
            ahead_ns: ahead_ns(&booking.timing),
            followed: self.followed.clone(),
            is05: is05_commands(booking),
            authenticate: auth::authenticator(|n| env::var(n).ok(), &obs.auth)
                .map_err(Exit::refused)?,
            ui,
            fixed: fixed(booking),
            timings: {
                // Schedule::new refuses the overflow.
                let budget = catch_up_budget(rate, block, continuous).unwrap_or(1);
                observer(self.tau, video, budget, self.raise, compute)
            },
            floor: self.input_floors(),
            checks: bounds::Checks::of(&self.declared),
        };
        self.tell_auth_mode();
        let r = replica::Replica::start(setup, |n| env::var(n).ok())?;
        obs.rejoins(&r.store.record().unwrap_or_default().rejoins);
        r.remedy(|n| env::var(n).ok(), replica::REMEDY);
        if r.emptied {
            obs.set_lifecycle("restart_wait");
            log(
                events::REPLICA_RESTART_WAIT,
                "slot 0 started on an empty store after the set started: \
                 waiting for restart empty or to be added, \
                 every tick withheld meanwhile",
                Value::Null,
            );
        }
        // Every start takes the set's starting timing from the log
        // before its schedule and member flows exist; slot 0 starting
        // the set enters it once it initialised the set.
        obs.health.start(0);
        let (since, mut told) = (Instant::now(), VotersWait::default());
        let starting = loop {
            r.read_inputs(|| self.read_inputs());
            if let Some(t) = r.commands.get().observed().starting {
                break t;
            }
            if let Some(exit) = r.stopped() {
                r.stop();
                return Err(exit);
            }
            obs.health.beat(Beat::Supervisor);
            if let Some((line, data)) = told.turn(since.elapsed(), || r.voters_heard(), obs) {
                log(events::REPLICA_START_HELD, &line, data);
            }
            let clock = ClockStatus::read(&math).ok();
            let rt = (threads.strict, threads.require_fifo);
            self.floor_sources(Some(&r), &[]);
            obs.publish_status(false, clock, 0, rt);
            if let Some(signal) = wait_signal(signals, PUBLISH) {
                let line = format!("signal {signal} before the log gave the timing");
                log(events::SIGNAL, &line, json!({"signal": signal}));
                r.stop();
                return Err(Exit::clean());
            }
        };
        obs.hold_start(None);
        Ok((r, starting))
    }

    /// Starts a singleton's log of one at the margin `m`: its journal,
    /// replayed here, and the command API served from it.
    pub(crate) fn start_single(
        &self,
        m: u64,
        tick_rate: Rate,
        ui: Option<(Ui, Option<String>)>,
    ) -> Result<single::Single, Exit> {
        let (booking, obs) = (self.booking, self.obs);
        let timing = self.floor(m)?;
        let start = single::Start {
            descriptor: &booking.descriptor,
            timing,
            tick_rate,
            tau: self.tau,
            config_hash: booking.config_hash,
            followed: self.followed.clone(),
            is05: is05_commands(booking),
            authenticate: auth::authenticator(|n| env::var(n).ok(), &obs.auth)
                .map_err(Exit::refused)?,
            ui,
            fixed: fixed(booking),
        };
        self.tell_auth_mode();
        single::Single::start(start, |n| env::var(n).ok())
    }

    fn tell_auth_mode(&self) {
        let mode = env::var("MFDK_AUTH_MODE").unwrap_or_default();
        self.obs
            .set_auth_mode(if mode.is_empty() { "none" } else { &mode });
    }

    /// Holds the start on output `name`, whose ring bound `bound` is below the
    /// write-ahead `ahead`: serves unready until a signal, and writes nothing.
    pub(crate) fn hold_short_ring(&self, name: &str, bound: u64, ahead: u64) {
        let (obs, math, threads, signals) = (self.obs, self.math, self.threads, self.signals);
        obs.set_lifecycle("starting");
        obs.ring_short();
        log(
            events::REPLICA_START_HELD,
            &format!(
                "output {name}: ring bound {} us below the write-ahead {} us: \
                 not writing until stopped",
                bound / 1000,
                ahead / 1000
            ),
            json!({"reason": "ring_short", "output": name, "ring_ns": bound, "ahead_ns": ahead}),
        );
        // The wait for the inputs can have turned it ready, and a start on
        // a restored marker reaches this hold without having started.
        if obs.health.ready() {
            obs.health.set_ready(false);
            log(events::READINESS, "not ready", json!({"ready": false}));
        }
        obs.health.start(0);
        let signal = loop {
            obs.health.beat(Beat::Supervisor);
            let clock = ClockStatus::read(&math).ok();
            obs.publish_status(false, clock, 0, (threads.strict, threads.require_fifo));
            if let Some(signal) = wait_signal(signals, PUBLISH) {
                break signal;
            }
        };
        log(
            events::SIGNAL,
            &format!("signal {signal} while a short ring held the start"),
            json!({"signal": signal}),
        );
    }

    /// The arrival observer until `stop`. It measures how late each input
    /// becomes readable, for each input's commit window and, on a replica,
    /// for the margin the replica reports it needs; a replica also reports
    /// each flow's digest and history and which inputs it reads; on any
    /// process it keeps what it sees of its inputs in `seen`.
    pub(crate) fn observe(
        &self,
        (replica, logged): (Option<&replica::Replica>, &replica::Live),
        seen: &Mutex<Vec<arrivals::Seen>>,
        stop: &AtomicBool,
    ) {
        let (obs, tau) = (self.obs, self.tau);
        let names: Vec<String> = (self.inputs.iter())
            .map(|spec| routes::command("receiver", &spec.name))
            .collect();
        let routes = |now| {
            let commands = logged.get();
            let route = |name: &String| routes::route_at(commands.observed(), name, now);
            names.iter().map(route).collect()
        };
        let arrival = |input: u16, end, late: i64| {
            obs.input_committed(usize::from(input), end, late);
            if let Some(r) = replica {
                // A margin covers lateness only: an index readable before its
                // end needs none.
                let late = late.max(0) as u64;
                obs.arrival(usize::from(input), late as f64 / tau as f64);
                r.exchange.with(|c, now| c.record_arrival(input, late, now));
            }
        };
        let report = |now: &[arrivals::Seen]| {
            if let Some(r) = replica {
                let records = arrivals::records(now);
                let readable = (0..64)
                    .zip(now)
                    .filter(|(_, s)| s.readable)
                    .fold(0u64, |mask, (i, _)| mask | 1 << i);
                r.exchange.with(|c, _| {
                    c.set_inputs(&records);
                    c.set_readable(readable);
                });
            }
            *seen.lock().unwrap_or_else(|e| e.into_inner()) = now.to_vec();
        };
        let observed = arrivals::observe(
            self.libmxl,
            &self.booking.domain,
            (&self.inputs, routes),
            (self.clock.rate, self.clock.block),
            stop,
            arrival,
            report,
        );
        if let Err(e) = observed {
            log(
                events::ARRIVALS_FAILED,
                &format!("the arrival observer's MXL domain: {e}"),
                Value::Null,
            );
        }
    }
}

/// What a start says while the log gives no timing: past 10 s `/status`
/// holds the voters heard and the number needed, and a log line names them
/// then and once a minute.
struct VotersWait {
    next: Duration,
}

impl Default for VotersWait {
    fn default() -> VotersWait {
        VotersWait {
            next: VotersWait::FIRST,
        }
    }
}

impl VotersWait {
    const FIRST: Duration = Duration::from_secs(10);

    /// The line due `waited` into the wait, and its fields.
    fn turn(
        &mut self,
        waited: Duration,
        voters: impl FnOnce() -> (Vec<String>, usize),
        obs: &obs::Obs,
    ) -> Option<(String, Value)> {
        if waited < VotersWait::FIRST {
            return None;
        }
        let (heard, needed) = voters();
        let line = format!(
            "waiting for the set's log to give the timing: voters heard: {}; needed: {needed}",
            heard.join(", ")
        );
        let data = json!({"reason": "voters_pending", "heard": heard, "needed": needed});
        obs.hold_start(Some(obs::Hold::VotersPending { heard, needed }));
        (waited >= self.next).then(|| {
            self.next = waited + Duration::from_secs(60);
            (line, data)
        })
    }
}

impl<F: Entry + EntryPoints> Instance<'_, '_, F> {
    /// Why an input's flow of `digest` and definition `def` does not build
    /// the lane, if it does not: the frame cap, `accept` and each
    /// following output's geometry take it.
    pub(crate) fn refusal(&self, input: u16, digest: u64, def: &str) -> Option<String> {
        let booking = self.booking;
        let ClockDomain { rate, block, .. } = *self.clock;
        let spec = &self.inputs[usize::from(input)];
        let accept = |d: &_| F::accept(&spec.name, d, &booking.config);
        let cap = spec.frame.unwrap_or((u32::MAX, u32::MAX));
        let media = media(def);
        let unfit = |out: &&Value| {
            let format = out["format"].as_str().unwrap_or_default();
            let def = Some((media.as_str(), cap));
            match geometry(&out["geometry"], format, &booking.values, def) {
                Err(Unresolved::Config { field } | Unresolved::Follow(Mismatch { field, .. })) => {
                    Some(field.to_owned())
                }
                Ok(_) => None,
            }
        };
        let judged = judge(spec, (rate, block), digest, Some(def), None, &[], accept);
        let refused = judged.refused.map(|r| r.reason().to_owned());
        refused.or_else(|| {
            self.declared
                .iter()
                .filter(|out| follows(out, spec))
                .find_map(unfit)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{STUCK, Set, start_set};
    use crate::obs::tests::obs;

    // One engine of three, alone, says after 10 s which voters it hears and
    // how many it needs, again a minute later, and in every `/status`
    // between.
    #[test]
    fn a_start_short_of_a_majority_names_the_voters_it_hears() {
        let set = Set::new(3, false);
        let r = set.engine(0, [7; 32]).unwrap();
        let o = obs("lockstep");
        let mut wait = VotersWait::default();
        let mut turn = |s| wait.turn(Duration::from_secs(s), || r.voters_heard(), &o);
        let hold = || {
            o.publish_status(false, None, 0, (false, false));
            let page = (o.health.clone().routes(o.registry.clone()))("/status").unwrap();
            serde_json::from_slice::<Value>(&page.body).unwrap()["startHold"].clone()
        };
        assert_eq!((turn(9), hold()), (None, Value::Null));
        let held = json!({"reason": "voters_pending", "heard": ["0"], "needed": 2});
        let (line, data) = turn(10).unwrap();
        assert!(line.ends_with("voters heard: 0; needed: 2"), "{line}");
        assert_eq!((data, hold()), (held.clone(), held.clone()));
        o.hold_start(None);
        assert_eq!((turn(69), hold()), (None, held));
        assert!(turn(70).is_some());
        r.stop();
    }

    // One of three keeps the set's log and another is away. The third, on
    // an empty store, hears the first, which cannot take it in alone: both
    // name one voter. The first copies its log to the third where it hears
    // it before it holds its quorum lost, and neither count changes by that.
    #[test]
    fn an_engine_on_an_empty_store_does_not_count_itself_beside_a_group() {
        let set = Set::new(3, false);
        let mut replicas = start_set(&set);
        for lost in [2, 1] {
            replicas.remove(lost).stop();
        }
        std::fs::remove_dir_all(set.path("2")).unwrap();
        let fresh = set.engine(2, [7; 32]).unwrap();
        let deadline = Instant::now() + STUCK;
        let names_one = |r: &crate::replica::Replica| {
            while r.voters_heard() != (vec!["0".to_owned()], 2) {
                assert!(Instant::now() < deadline, "{:?}", r.voters_heard());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        names_one(&fresh);
        while replicas[0].exchange.may_lead() {
            assert!(Instant::now() < deadline, "it leads without a quorum");
            std::thread::sleep(Duration::from_millis(5));
        }
        names_one(&fresh);
        names_one(&replicas[0]);
        fresh.stop();
        replicas.remove(0).stop();
    }
}
