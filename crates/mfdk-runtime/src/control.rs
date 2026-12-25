//! The control plane's threads: the arrival observer and the leader, which
//! run while the lane is built and while it runs, and those that run beside
//! the lane.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use mfdk_describe::describe::Component;
use mfdk_describe::reduce::EntryPoints;
use mfdk_describe::tick::Entry;
use mfdk_mxl::flow::FlowDef;
use mfdk_obs::log::{events, log};
use mfdk_replica::baseline::Splice;
use mfdk_replica::contact;
use mfdk_replica::leader::Passes;
use mfdk_replica::net::CoreCall;
use mfdk_rt::donor::Donor;
use mfdk_rt::schedule::Schedule;
use mfdk_rt::setup::Thread;
use mfdk_time::{Mxl, Rate};
use serde_json::json;
use tokio::sync::mpsc;

use crate::exit::Exit;
use crate::instance::Instance;
use crate::on_air::Observer;
use crate::reducer::Reducer;
use crate::verifier::{self, Verifier};
use crate::{
    ARRIVALS, POLL, arrivals, class3, nmos, not_opened, reducer, replica, routes, secrets, single,
    tick_ns,
};

/// A replica's control threads, each running until the stop: one that
/// ends before it stops the replica, as `the <name> thread ended`.
/// Dropped, it sets the stop and joins them, so none outlives a start that
/// failed, the scope raises no panic of theirs again and the process keeps
/// its exit code.
pub(crate) struct Control<'s> {
    stop: &'s AtomicBool,
    pub(crate) threads: Vec<(&'static str, thread::ScopedJoinHandle<'s, ()>)>,
}

impl<'s> Control<'s> {
    pub(crate) fn new(stop: &'s AtomicBool) -> Control<'s> {
        let threads = Vec::new();
        Control { stop, threads }
    }

    /// Runs `body` on a thread named `name`.
    pub(crate) fn spawn<'e>(
        &mut self,
        s: &'s thread::Scope<'s, 'e>,
        name: &'static str,
        body: impl FnOnce() + Send + 's,
    ) -> Result<(), Exit> {
        let h = thread::Builder::new()
            .name(name.into())
            .spawn_scoped(s, body)
            .map_err(|e| Exit::error(format!("the {name} thread: {e}")))?;
        self.threads.push((name, h));
        Ok(())
    }

    /// Whether the thread named `name` runs.
    pub(crate) fn runs(&self, name: &str) -> bool {
        self.threads
            .iter()
            .any(|(n, h)| *n == name && !h.is_finished())
    }

    /// The exit `replica`'s log stopped with, or else, joined, the first
    /// control thread that ended before the stop was set: each runs until
    /// the stop, so one that ended before it panicked, and its ticks would
    /// otherwise be withheld unseen. The exit is the one it panicked with,
    /// if any, else `the <name> thread ended`, 1. Once the lane or a
    /// thread that refused set the stop, the threads end on it, and the
    /// lane's exit names the cause instead. The stop is read after the
    /// threads are looked at, so a thread seen ended with the stop still
    /// unset ended before it.
    pub(crate) fn stopped(&mut self, replica: Option<&replica::Replica>) -> Option<Exit> {
        if let Some(exit) = replica.and_then(replica::Replica::stopped) {
            return Some(exit);
        }
        let at = self.threads.iter().position(|(_, h)| h.is_finished())?;
        if self.stop.load(Ordering::Acquire) {
            return None;
        }
        let (name, h) = self.threads.swap_remove(at);
        // A thread that found an invariant broken panics with its exit.
        let exit = h.join().err().and_then(|p| p.downcast::<Exit>().ok());
        Some(exit.map_or_else(|| Exit::error(format!("the {name} thread ended")), |e| *e))
    }
}

impl Drop for Control<'_> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for (_, h) in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

/// The control plane, from the wait for the lane's inputs to the end: who
/// writes the log, and what the leader and the arrival observer read.
pub(crate) struct Plane<'a, 'i, 'l, F: Component> {
    pub instance: &'i Instance<'i, 'l, F>,
    /// A replica with the set's starting timing.
    pub replica: Option<&'a (replica::Replica, contact::Timing)>,
    pub logged: &'a replica::Live,
    /// What the arrival observer last saw of each input: a replica's, which
    /// its leader and reducer read, or a singleton's, which its input loop
    /// reads.
    pub seen: &'a Mutex<Vec<arrivals::Seen>>,
    /// The leader's copy of the schedule, which gives each tick's instants:
    /// set up as the lane's is, its margin moved to each entry's.
    pub led: Schedule<Mxl<'l>>,
    pub splices: &'a [Splice],
    pub tick_rate: Rate,
    pub passes: Passes<'a>,
}

impl<'a, F: Component> Plane<'a, '_, '_, F> {
    pub(crate) fn replica(&self) -> Option<&'a replica::Replica> {
        self.replica.map(|(r, _)| r)
    }
}

impl<F: Component> Plane<'_, '_, '_, F>
where
    F::Config: Sync,
{
    /// Runs the arrival observer.
    pub(crate) fn arrivals<'s>(
        &'s self,
        s: &'s thread::Scope<'s, '_>,
        control: &mut Control<'s>,
        stop: &'s AtomicBool,
    ) -> Result<(), Exit> {
        control.spawn(s, ARRIVALS, move || {
            (self.instance).observe((self.replica(), self.logged), self.seen, stop)
        })
    }

    /// Runs a replica's leader.
    pub(crate) fn leader<'s>(
        &'s self,
        s: &'s thread::Scope<'s, '_>,
        control: &mut Control<'s>,
        stop: &'s AtomicBool,
    ) -> Result<(), Exit> {
        let Some((r, t)) = self.replica else {
            return Ok(());
        };
        let followed: &[u16] = &self.instance.followed;
        let leading = (self.tick_rate, t.lead_min(), followed, self.passes);
        control.spawn(s, "leader", move || {
            r.lead(&self.led, self.splices, leading, stop)
        })
    }
}

/// The lane's run: what its control threads and the supervisor read.
pub(crate) struct Run<'a, 'i, 'l, F: Component> {
    pub plane: &'a Plane<'a, 'i, 'l, F>,
    pub schedule: Schedule<Mxl<'l>>,
    pub verified: &'a [verifier::Output],
    /// Each output's name and flow definition.
    pub sent: &'a [(String, FlowDef)],
    pub nmos: Option<&'a (nmos::Nmos, Arc<nmos::Served>)>,
    /// The margin the lane runs at.
    pub margin: &'a AtomicU64,
    pub stop: &'a AtomicBool,
}

/// What the control threads own while they run.
pub(crate) struct Work<'s, 'j, 'i, 'l, F: Component> {
    pub decider: Option<&'s mut replica::Decider>,
    /// The ticks to hash, and the seed of their hash.
    pub ticks: Receiver<u64>,
    pub seed: u64,
    pub reducer: Reducer<'i, F>,
    pub single: Option<single::Single>,
    /// The lane's first tick, and the highest margin a singleton raises to.
    pub first: u64,
    pub most: u64,
    pub donation: Option<&'s mut (Donor, mpsc::Receiver<CoreCall>)>,
    pub halted: Option<&'s AtomicBool>,
    pub joiner: Option<&'s mut class3::Joiner<'j, 'i, 'l, F>>,
    pub secrets_dir: Option<&'s Path>,
}

impl<'l, F> Run<'_, '_, 'l, F>
where
    F: Entry + EntryPoints + Default + Send,
    F::Config: Sync,
    F::State: Clone + PartialEq + Send,
    F::Params: Send,
{
    /// Runs the control plane's threads, each until the stop.
    pub(crate) fn spawn<'s, 'j: 's, 'i: 's>(
        &'s self,
        s: &'s thread::Scope<'s, '_>,
        control: &mut Control<'s>,
        work: Work<'s, 'j, 'i, 'l, F>,
    ) -> Result<(), Exit> {
        let (stop, instance, replica) = (self.stop, self.plane.instance, self.plane.replica());
        let math = &instance.math;
        if let Some(decider) = work.decider {
            control.spawn(s, "fence", move || {
                while !stop.load(Ordering::Acquire) {
                    decider.turn(math);
                    decider.wait();
                }
            })?;
        }
        let Work {
            ticks,
            seed,
            reducer,
            single,
            first,
            most,
            ..
        } = work;
        if let Some(r) = replica {
            control.spawn(s, "verifier", move || self.verify(r, &ticks, seed))?;
        }
        control.spawn(s, "reducer", move || {
            self.reduce(reducer, single, first, most)
        })?;
        if let (Some((d, calls)), Some(r), Some(halted)) = (work.donation, replica, work.halted) {
            control.spawn(s, "donor", move || {
                class3::donate(calls, d, F::COMPUTE_VERSION, (&r.built, halted), stop)
            })?;
        }
        if let Some(j) = work.joiner {
            control.spawn(s, "replay", move || self.replay(j))?;
        }
        self.plane.leader(s, control, stop)?;
        if let Some(r) = replica {
            // A grain arrives each index, audio each tick.
            r.exchange.with(|c, now| {
                for (i, spec) in (0..).zip(&instance.inputs) {
                    let every = if spec.format.discrete() {
                        tick_ns(instance.clock.rate, 1)
                    } else {
                        instance.tau
                    };
                    c.arrival_period(i, every, now);
                }
            });
        }
        self.plane.arrivals(s, control, stop)?;
        if let Some(r) = replica.filter(|r| r.path.is_some()) {
            control.spawn(s, "on-air", move || self.watch_on_air(r))?;
        }
        if let Some(dir) = work.secrets_dir {
            control.spawn(s, "secrets", move || self.reload_secrets(dir))?;
        }
        if let Some((n, served)) = self.nmos {
            control.spawn(s, "nmos", move || n.run(replica, self.margin, served, stop))?;
        }
        Ok(())
    }

    /// Hashes each unit the lane committed, read back from the member flows,
    /// for the contact core's reports, until the stop.
    fn verify(&self, r: &replica::Replica, ticks: &Receiver<u64>, seed: u64) {
        let (stop, instance) = (self.stop, self.plane.instance);
        let tick = (instance.clock.rate, instance.clock.block);
        let opened = Verifier::open(instance.domain, self.verified, instance.math, tick, seed);
        let (mut verifier, absent) = opened;
        for (flow, absent) in absent {
            let why = not_opened(&absent);
            log(
                events::VERIFIER_UNOPENED,
                &format!("member flow {flow} does not read back, not hashed: {why}"),
                json!({"flow": flow}),
            );
        }
        while !stop.load(Ordering::Acquire) {
            if let Ok(tick) = ticks.recv_timeout(POLL)
                && !r.commands.verify(tick, &mut verifier, |u| {
                    r.exchange.with(|c, _| c.record_unit(u))
                })
            {
                instance.obs.unhashed();
            }
        }
    }

    /// Reduces the log for each tick from `first` on until the stop, which a
    /// refusal sets: a replica's, or a singleton's, `alone`.
    fn reduce(
        &self,
        reducer: Reducer<'_, F>,
        alone: Option<single::Single>,
        first: u64,
        most: u64,
    ) {
        let (stop, instance) = (self.stop, self.plane.instance);
        let (threads, math) = (instance.threads, &instance.math);
        let (ticks, floor) = (self.schedule, instance.input_floors());
        let t = Thread {
            denormal: true,
            cpu: None,
            priority: None,
        };
        if threads.set_up(&t).is_some() {
            stop.store(true, Ordering::Release);
            return;
        }
        let ran = match (self.plane.replica(), alone) {
            (Some(r), _) => reducer::run(reducer, r, &ticks, first, stop),
            (None, Some(log)) => {
                let ticks = (&ticks, first, self.margin);
                let floors = (&floor, most);
                reducer::run_single(
                    reducer,
                    log,
                    self.plane.seen,
                    ticks,
                    floors,
                    || math.now(),
                    stop,
                )
            }
            (None, None) => Ok(()),
        };
        if let Err(refused) = ran {
            let _ = threads.refused.set(refused);
            stop.store(true, Ordering::Release);
        }
    }

    /// Hands a joiner the set's state over, then waits for the stop.
    fn replay(&self, j: &mut class3::Joiner<'_, '_, 'l, F>) {
        let (stop, instance) = (self.stop, self.plane.instance);
        let (math, threads) = (&instance.math, instance.threads);
        let set_up = Thread {
            denormal: true,
            cpu: None,
            priority: None,
        };
        let joined = match threads.set_up(&set_up) {
            Some(refused) => Err(refused),
            None => class3::join(j, math, stop),
        };
        // A join that ended holds no start series.
        instance.obs.replay_too_slow(false);
        if let Err(exit) = joined {
            let _ = threads.refused.set(exit);
            stop.store(true, Ordering::Release);
        }
        // A control thread runs until the stop.
        while !stop.load(Ordering::Acquire) {
            thread::sleep(POLL);
        }
    }

    /// Reads the flows consumers read, for the requests that wait for
    /// their command to be on air.
    fn watch_on_air(&self, r: &replica::Replica) {
        let instance = self.plane.instance;
        let flows = instance
            .booking
            .outputs
            .iter()
            .zip(self.sent)
            .map(|(b, (name, def))| {
                (
                    b.id.clone(),
                    routes::command("sender", name),
                    def.essence.clone(),
                )
            });
        let mut observer = Observer::new(
            instance.domain,
            self.schedule,
            (instance.clock.rate, instance.clock.block),
            flows,
        );
        while !self.stop.load(Ordering::Acquire) {
            let now = instance.math.now();
            observer.turn(r.commands.on_air(), |command| {
                routes::written_at(r.commands.get().observed(), command, now)
            });
            thread::sleep(POLL);
        }
    }

    /// Reads the secrets again every [`secrets::RELOAD`].
    fn reload_secrets(&self, dir: &Path) {
        let mut next = Instant::now() + secrets::RELOAD;
        while !self.stop.load(Ordering::Acquire) {
            if Instant::now() >= next {
                self.plane.instance.obs.secrets.reload(dir);
                next += secrets::RELOAD;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}
