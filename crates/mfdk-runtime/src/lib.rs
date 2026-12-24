//! The process a function runs in: [`run`] for a hard-rt domain, whose
//! tick thread the runtime owns, and [`run_pull`] for a soft-rt pull
//! domain, whose loop the function writes. This version runs the
//! singleton profile of a component, its inputs, outputs and families.
//!
//! ```text
//! main thread                       other threads
//!   --mfdk-describe: print, exit 0
//!   --mfdk-gate: the roll gate, exit 0, 1 or 78
//!   block SIGTERM, SIGINT, SIGHUP
//!   start checks           (exit 78)
//!   RT set-up, open the MXL domain (exit 75), build the lane,
//!   lock memory, open the inputs
//!                                   opener thread
//!                                   tick thread: process each tick, or
//!                                   pull thread: the function's loop
//!   wait for a signal or the lane's end, keep readiness
//!   SIGTERM: unready, stop the lane      the thread ends, the opener stops
//!                                        release the writers: the member
//!                                        flows go
//!   all of it within T_drain, else exit 0
//!   a replica's SIGTERM: classify, hand over, unready, its Departure,
//!   write until A and the skew budget past it, then stop the lane;
//!   the release within 10 s and 1 s before the grace, else exit 0
//!   exit 0, or the lane's code
//! ```
//!
//! `docs/concepts/runtime.md` describes the start checks, the exit codes
//! and the SIGTERM sequence.

pub mod arrivals;
pub mod auth;
pub mod bounds;
pub mod catch;
pub mod class3;
pub mod exit;
pub mod ext;
pub mod inputs;
mod is12;
mod monitor;
pub mod nmos;
pub mod obs;
pub mod on_air;
pub mod reducer;
pub mod replica;
pub mod routes;
pub mod secrets;
pub mod selfcheck;
pub mod single;
pub mod start;
#[cfg(test)]
mod test_support;
pub mod verifier;

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use std::{env, fs, mem, ptr, thread};

use mfdk_describe::declare::Rational;
use mfdk_describe::describe::{Fill, Port};
use mfdk_describe::descriptor::{self, compute_at, hold_refusal, within_half_tick};
use mfdk_describe::reduce::EntryPoints;
use mfdk_describe::tick::{Entry, Outcome, Tick};
use mfdk_mxl::domain::{Absent, Domain, Error as DomainError};
use mfdk_mxl::flow::{
    Essence, FlowDef, Format, Mismatch, Unresolved, check_scan, geometry, lateness, media,
};
use mfdk_mxl::member_flow_id;
use mfdk_obs::health::Beat;
use mfdk_obs::log::{Event, events, log};
use mfdk_replica::baseline::{PAGE, Splice};
use mfdk_replica::depart::{Class, Drain, MARGIN, SWITCH_MAX, Step, Unfinished};
use mfdk_replica::kube::Starting;
use mfdk_replica::leader::{Passes, building_lead};
use mfdk_replica::observe::{Observed, Timings};
use mfdk_replica::report::UNITS;
use mfdk_replica::stamp::start_tick;
use mfdk_replica::witness::Readiness;
use mfdk_rt::accept::judge;
use mfdk_rt::clock::ClockSteps;
use mfdk_rt::fault::{Armed, InCall};
use mfdk_rt::host::{BAND_LOW, Class3, Signal, tick_priority};
use mfdk_rt::lane::{
    Error as LaneError, Fate, Fence, InputSpec, Lane, OpenerEnd, OutputSpec, Report, Reports, Stop,
    continuous_rate,
};
use mfdk_rt::params::{PENDING, Taker, feed};
use mfdk_rt::pull::{self, Puller};
use mfdk_rt::ring::ring;
use mfdk_rt::schedule::{Error as ScheduleError, Profile, Schedule, Timing, catch_up_budget};
use mfdk_rt::setup::{self, Process, Thread};
use mfdk_rt::{donor, handoff, hard, opener};
use mfdk_time::{ClockStatus, IndexMath, Mxl, Rate};
use mxl_sys::monitoring::LIBMXL_MONITORING_PATH;
use mxl_sys::{LIBMXL_PATH, Libmxl};
use serde_json::{Value, json};

use crate::catch::Catch;
use crate::exit::{CLEAN, Exit, FOREIGN_WRITER, UNREACHABLE};
use crate::on_air::Observer;
use crate::reducer::{Reducer, Reduction};
use crate::start::Booked;
use crate::verifier::{Hashed, Verifier};

/// The argument that prints the descriptor and exits.
pub const DESCRIBE: &str = "--mfdk-describe";
/// How long a singleton's SIGTERM may take before the process exits
/// without the steps left, and an extension's drain in any mode.
pub const T_DRAIN: Duration = Duration::from_secs(20);
/// How far ahead of now the first tick is due, so the lane is built
/// before it.
const LEAD_NS: u64 = mfdk_replica::leader::BUILD_NS;
/// How often the main thread looks at the lane between signals.
const POLL: Duration = Duration::from_millis(10);
/// How often the supervisor publishes `/status`, `/delivering` and
/// `/replicas`.
const PUBLISH: Duration = Duration::from_millis(100);
/// What a replica's release after its departure leaves of the grace,
/// counted from the signal: the exit and its termination message land
/// before the kubelet's SIGKILL.
const GRACE_LEFT: Duration = Duration::from_secs(1);
/// The name of the arrival observer's thread.
const ARRIVALS: &str = "arrivals";

/// The pull thread's handle on the lane, with the clock libmxl gives.
pub type Pull<'a, 'd, 'l, F> =
    Puller<'a, 'd, 'l, <F as mfdk_describe::describe::Component>::Params, Mxl<'l>, Mxl<'l>>;

/// Runs `F`'s hard-rt domain: a tick thread calls its `process` for every
/// tick. Golden mode is the facade's.
pub fn run<F>(args: impl IntoIterator<Item = String>) -> std::process::ExitCode
where
    F: Entry + EntryPoints + Default + Send,
    F::Config: Sync,
    F::State: Clone + PartialEq + Send,
    F::Params: Send,
{
    main::<F>(args, "hard-rt", |lane, clock, stop, signal, _, catch| {
        let Some(catch) = catch else {
            return Ok(hard::run_step(lane, signal, clock, stop));
        };
        let armed = arm(&catch)?;
        let mut caught = Caught {
            step: signal,
            catch,
            armed,
        };
        Ok(hard::run_step(lane, &mut caught, clock, stop))
    })
}

/// The calling thread's slot of the fault record `catch` enters its calls
/// in.
fn arm(catch: &Catch) -> Result<Armed<'static>, Exit> {
    catch
        .arm()
        .map_err(|e| Exit::error(format!("fault record: {e}")))
}

/// The pull thread's catch, which enters each of its `process` calls in
/// the fault record on its slot.
struct Entering {
    catch: Catch,
    armed: Armed<'static>,
}

impl pull::Enter for Entering {
    fn enter(&mut self, start: u64) -> InCall<'_> {
        self.catch.enter(&mut self.armed, start)
    }
}

/// A step whose `process` runs under the fault record's catch, and which
/// settles, a class-3 donor's copy among it, only after a tick the catch
/// did not halt.
struct Caught<'a, S> {
    step: &'a mut S,
    catch: Catch,
    armed: Armed<'static>,
}

impl<P, S: hard::Step<P>> hard::Step<P> for Caught<'_, S> {
    fn process(&mut self, tick: u64, t: &mut Tick<'_>, p: &P) -> Outcome {
        let (start, step) = (t.time(), &mut *self.step);
        self.catch
            .call(&mut self.armed, start, || step.process(tick, t, p))
    }

    fn settled(&mut self, tick: u64, next: u64) {
        if !self.catch.halted() {
            self.step.settled(tick, next);
        }
    }
}

/// Runs `F`'s soft-rt pull domain: `body` is the function's loop, on a
/// thread of its own under SCHED_OTHER, handed the lane and the signal
/// state, until it returns. The clock thread beside it takes SCHED_FIFO
/// at the band's lowest priority where `rt.mode` is `capabilities`. The
/// loop ends with the [`Stop`] `next_tick` gave it; `Ok` ends the process
/// clean.
pub fn run_pull<F, B>(args: impl IntoIterator<Item = String>, body: B) -> std::process::ExitCode
where
    F: Entry + EntryPoints + Default + Send,
    F::Config: Sync,
    F::State: Clone + PartialEq + Send,
    F::Params: Send,
    B: for<'a, 'd, 'l> FnOnce(&mut Pull<'a, 'd, 'l, F>, &mut Signal<F>) -> Result<(), Stop> + Send,
{
    main::<F>(
        args,
        "soft-rt-pull",
        move |lane, clock, stop, signal, threads, catch| {
            let class = || {
                if threads.set_up(&threads.clock).is_some() {
                    stop.store(true, Ordering::Release);
                }
            };
            let mut entering = match catch {
                Some(catch) => Some(Entering {
                    armed: arm(&catch)?,
                    catch,
                }),
                None => None,
            };
            let enter = entering.as_mut().map(|e| e as &mut dyn pull::Enter);
            match pull::run_entered(lane, clock, stop, class, enter, |puller| {
                body(puller, signal)
            }) {
                Ok(()) => Ok(Stop::Stopped),
                Err(stop) => Ok(stop),
            }
        },
    )
}

/// A host: runs the lane on the calling thread until it stops, with the
/// set-up of the pull host's clock thread.
type Host<'s, F> = dyn for<'d, 'l> FnOnce(
        &mut Lane<'d, 'l, <F as mfdk_describe::describe::Component>::Params, Mxl<'l>>,
        &Mxl<'l>,
        &AtomicBool,
        &mut Signal<F>,
        &Threads,
        Option<Catch>,
    ) -> Result<Stop, Exit>
    + Send
    + 's;

fn main<'s, F>(
    args: impl IntoIterator<Item = String>,
    execution: &str,
    host: impl for<'d, 'l> FnOnce(
        &mut Lane<'d, 'l, F::Params, Mxl<'l>>,
        &Mxl<'l>,
        &AtomicBool,
        &mut Signal<F>,
        &Threads,
        Option<Catch>,
    ) -> Result<Stop, Exit>
    + Send
    + 's,
) -> std::process::ExitCode
where
    F: Entry + EntryPoints + Default + Send,
    F::Config: Sync,
    F::State: Clone + PartialEq + Send,
    F::Params: Send,
{
    let args: Vec<String> = args.into_iter().collect();
    if args.get(1).map(String::as_str) == Some(mfdk_obs::gate::GATE) {
        return mfdk_obs::gate::main(&args[2..]).into();
    }
    if args.get(1).map(String::as_str) == Some(mfdk_obs::selfcheck::FLAG) {
        return selfcheck::run::<F>().finish();
    }
    if args.get(1).map(String::as_str) == Some(DESCRIBE) {
        return match start::descriptor_bytes::<F>() {
            Ok((_, bytes)) => {
                let mut out = std::io::stdout().lock();
                match out.write_all(&bytes).and_then(|()| out.flush()) {
                    Ok(()) => Exit::clean(),
                    Err(e) => Exit::error(format!("stdout: {e}")),
                }
            }
            Err(e) => e,
        }
        .finish();
    }
    let var = |n| env::var(n).unwrap_or_default();
    mfdk_obs::log::context(&[
        ("function", F::mfdk_name()),
        ("namespace", &var("MFDK_NAMESPACE")),
        ("pod", &var("MFDK_POD_NAME")),
    ]);
    let signals = mfdk_replica::depart::block_signals();
    let host: Box<Host<'s, F>> = Box::new(host);
    supervise::<F>(execution, host, &signals)
        .unwrap_or_else(|e| e)
        .finish()
}

/// The signal of `set` that arrived within `timeout`, if any.
fn wait_signal(set: &libc::sigset_t, timeout: Duration) -> Option<i32> {
    let ts = libc::timespec {
        tv_sec: timeout.as_secs() as libc::time_t,
        tv_nsec: timeout.subsec_nanos().into(),
    };
    // SAFETY: `set` and `ts` are valid for the call; no siginfo is asked
    // for.
    let s = unsafe { libc::sigtimedwait(set, ptr::null_mut(), &ts) };
    (s > 0).then_some(s)
}

/// Whether a singleton is ready at `now`: the tick after `newest`, the
/// newest tick every output wrote, has not passed its last instant, past
/// which the lane writes its fill.
fn ready<M: IndexMath>(schedule: &Schedule<M>, newest: Option<u64>, now: u64) -> bool {
    newest
        .and_then(|k| schedule.times(k + 1))
        .is_some_and(|t| now <= t.withhold)
}

/// What a process reports of its ticks ([`Settled::standing`]).
#[derive(Debug, PartialEq, Eq)]
struct Standing {
    /// Its lane did its part of a tick.
    started: bool,
    /// It does its part of each tick in time.
    ready: bool,
    /// It writes each tick in time.
    at_clock: bool,
}

/// What the lane's reports say of its writes.
#[derive(Debug, Default)]
struct Settled {
    /// The newest tick every output wrote.
    newest: Option<u64>,
    /// The newest tick a write failed at.
    failed: Option<u64>,
}

impl Settled {
    /// The newest tick this process did its part of: written by every
    /// output, or, on a replica, withheld for its key alone, `keyed` being
    /// one past the newest of those ([`replica::Replica::keyed`]).
    fn healthy(&self, keyed: u64) -> Option<u64> {
        self.newest.max(keyed.checked_sub(1))
    }

    /// What the process reports at `now`. `able`: nothing but its ticks
    /// keeps it from being ready.
    fn standing<M: IndexMath>(
        &self,
        schedule: &Schedule<M>,
        keyed: u64,
        able: bool,
        now: u64,
    ) -> Standing {
        let healthy = self.healthy(keyed);
        Standing {
            started: healthy.is_some(),
            ready: able && ready(schedule, healthy, now),
            at_clock: able && ready(schedule, self.newest, now),
        }
    }

    /// Takes one report, and returns the record it is due: the first
    /// failed write of a run of them, or ticks not computed.
    fn take(&mut self, report: Report, outputs: &[Booked]) -> Option<(Event, String)> {
        match report {
            // A tick's failed writes are reported before the tick.
            // The pull host's clock thread reports the ticks it commits
            // apart from the lane's other reports, so they come out of order.
            // A replica's withheld tick is written INVALID.
            Report::Tick { tick, fate, .. }
                if self.failed != Some(tick) && !matches!(fate, Fate::Withheld(_)) =>
            {
                self.newest = self.newest.max(Some(tick));
                None
            }
            Report::WriteFailed { output, tick, .. } => {
                let first = self.failed.is_none_or(|f| f.saturating_add(1) < tick);
                self.failed = Some(tick);
                first.then(|| {
                    let name = &outputs[output].name;
                    let line = format!("output {name}: writing tick {tick} failed");
                    (events::OUTPUT_WRITE_FAILED, line)
                })
            }
            Report::Gap { from, to } => Some((
                events::TICK_GAP,
                format!("ticks {from} to {} were not computed", to.saturating_sub(1)),
            )),
            _ => None,
        }
    }
}

/// The committed ticks the supervisor could not hand the verifier.
#[derive(Default)]
struct Unhashed {
    /// The ticks not queued since the last line.
    count: u64,
    /// When the last line was due.
    told: Option<Instant>,
}

impl Unhashed {
    /// Queues committed tick `tick` for the verifier without blocking,
    /// and counts it when the queue is full.
    fn queue(&mut self, committed: &SyncSender<u64>, tick: u64) {
        if let Err(TrySendError::Full(_)) = committed.try_send(tick) {
            self.count += 1;
            if let Some(obs) = obs::get() {
                obs.unhashed();
            }
        }
    }

    /// The line due on stderr at `now`, at most one a second, with the
    /// ticks not queued since the last.
    fn line(&mut self, now: Instant) -> Option<String> {
        let quiet = self
            .told
            .is_some_and(|at| now.duration_since(at) < Duration::from_secs(1));
        if self.count == 0 || quiet {
            return None;
        }
        self.told = Some(now);
        let n = mem::take(&mut self.count);
        Some(format!(
            "{n} committed ticks not hashed: the verifier fell behind"
        ))
    }
}

/// The set-up of the lane's threads, and what it found.
struct Threads {
    /// `rt.strict`: a degraded step refuses the start.
    strict: bool,
    /// `rt.require: fifo`: not ready while a thread runs without the
    /// SCHED_FIFO it asked for.
    require_fifo: bool,
    /// The pull host's clock thread.
    clock: Thread,
    /// A thread asked for SCHED_FIFO and runs without it.
    fifo_lost: AtomicBool,
    /// The first refusal a thread stops the process with: a degraded step
    /// under `rt.strict`, or a state the reducer cannot load.
    refused: OnceLock<Exit>,
}

impl Threads {
    /// Runs `t`'s set-up on the calling thread and writes its report; the
    /// refusal under `rt.strict` of a degraded step.
    fn set_up(&self, t: &Thread) -> Option<Exit> {
        let mut report = setup::Report::default();
        setup::thread(t, &mut report);
        if let Some(o) = obs::get() {
            o.setup(&report);
        }
        if !report.fifo_held() {
            self.fifo_lost.store(true, Ordering::Release);
        }
        let refused = strict(self.strict, &report)?;
        Some(self.refused.get_or_init(|| refused).clone())
    }

    /// False under `rt.require: fifo` once a thread runs without the
    /// SCHED_FIFO it asked for.
    fn fifo(&self) -> bool {
        !(self.require_fifo && self.fifo_lost.load(Ordering::Acquire))
    }
}

/// The refusal of a start whose set-up `report` has a degraded step, under
/// `rt.strict`.
fn strict(strict: bool, report: &setup::Report) -> Option<Exit> {
    let degraded: Vec<String> = report
        .degraded()
        .map(|(step, why)| format!("{step}: {why}"))
        .collect();
    (strict && !degraded.is_empty()).then(|| {
        Exit::refused(format!(
            "rt.strict: a set-up step degraded: {}",
            degraded.join("; ")
        ))
    })
}

/// The file system types `MFDK_MEMORY_FS` lists, as `statfs` gives them in
/// `f_type`, in decimal and comma separated, that hold their files in
/// memory beside the kernel's own.
fn memory_fs(listed: Option<&str>) -> Result<Vec<u64>, Exit> {
    listed
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| t.parse::<u64>())
        .collect::<Result<_, _>>()
        .map_err(|_| {
            Exit::refused(format!(
                "MFDK_MEMORY_FS {}: not a list of file system types",
                listed.unwrap_or_default()
            ))
        })
}

/// A build: where it applies and the followed definitions it is on.
type Record = (u64, Vec<String>);

/// A revised record can move an unstarted lane on the same definitions
/// only while the build lead and every output's committed indices are safe.
fn move_start(
    on: Option<&Record>,
    now: Option<&Record>,
    start: &mfdk_rt::start::Start,
    first: impl FnOnce(u64) -> Option<u64>,
    past: u64,
    tick: impl FnOnce(u64) -> u64,
) -> Option<u64> {
    let (at, defs) = now?;
    if on?.1 != *defs {
        return None;
    }
    let i = tick(*at);
    (first(i)? == i && i >= past && start.moved(i)).then_some(i)
}

/// The build a replica's log recorded, which a snapshot carries.
fn recorded(observed: &Observed) -> Option<Record> {
    let built = observed.built.as_ref()?;
    let defs = built
        .flows
        .iter()
        .map(|f| f.definition.clone().unwrap_or_default());
    Some((built.at, defs.collect()))
}

/// Whether a process is ready at `now` while a followed input holds its
/// lane unbuilt: past the first start's wait from `waits`, at once on a
/// later start, and a replica only while in majority `contact`, so that
/// an install completes.
fn held_ready(waits: Option<Instant>, now: Instant, contact: bool) -> bool {
    waits.is_none_or(|started| now.duration_since(started) >= INPUTS_WAIT) && contact
}

/// Whether the start check holds the readiness of `replica`'s engine, which
/// is `ready` but for that: its status and metric then name the check, and
/// its log, once.
fn start_bound(
    replica: Option<&(replica::Replica, mfdk_replica::contact::Timing)>,
    hold: &mut bounds::Hold,
    ready: bool,
    obs: &obs::Obs,
) -> bool {
    let Some((r, starting)) = replica else {
        return false;
    };
    let Some(check) = ready.then(|| r.start_check(starting)).flatten() else {
        obs.hold_ready(None);
        return !hold.over;
    };
    let held = hold.holds(check, Instant::now());
    obs.hold_ready(held);
    if let Some(f) = held
        && !std::mem::replace(&mut hold.told, true)
    {
        let line = "guard_tolerance: unready until no other engine commits for 5 s";
        let data = json!({"reason": "start_bound", "check": "guard_tolerance",
                          "required_ns": f.required_ns, "limit_ns": f.limit_ns});
        log(events::REPLICA_START_HELD, line, data);
    }
    held.is_some()
}

/// The record a replica's lane is handed over on, `live` its command
/// state: `taken`, the one the build loop took the lane's start tick
/// from, not the record as it stands by now. A decision applied since may
/// have moved it, and the supervisor reads a move against this one.
fn handed_on(live: Option<&Observed>, taken: &Option<Record>) -> Option<Option<Record>> {
    live.map(|_| taken.clone())
}

/// Whether a replica keeps the lane it built `on`, waiting for the record
/// to settle: the record moved meanwhile, or the replica holds the entry
/// that builds it `unresolved`, built past its deadline.
fn unsettled(on: &Record, record: Option<&Record>, unresolved: bool) -> bool {
    record != Some(on) || unresolved
}

fn select_first<M: IndexMath>(
    engine: Option<&replica::Replica>,
    schedule: &mut Schedule<M>,
    now: u64,
    minimum: u64,
) -> Result<u64, Exit> {
    match engine {
        Some(r) => r.first_tick(schedule, now, minimum),
        None => schedule.first_tick(now, LEAD_NS).map(|k| k.max(minimum)),
    }
    .ok_or_else(|| Exit::error("no tick on the timeline"))
}

/// The start tick of a kept lane built for `defs` on the settled `record`,
/// by `start`, the start tick of an apply point; none where the record's
/// definitions build another lane, which releases the kept one.
fn kept_start(defs: &[String], (at, record): &Record, start: impl Fn(u64) -> u64) -> Option<u64> {
    (defs == record.as_slice()).then(|| start(*at))
}

/// Whether a replica whose build failed `on` the record is a joiner held
/// `opening`: the record's apply point passed `now` and it holds no
/// building entry `unresolved`, so the entry stood and the lane started on
/// the others.
fn opening(record: &Record, failed_on: Option<&Record>, unresolved: bool, now: u64) -> bool {
    !unresolved && now >= record.0 && failed_on == Some(record)
}

/// How long a build that failed `n` times on one record waits before it
/// runs again on it: a singleton's own restamp lead, an `opening`
/// joiner's backoff from 1 s doubling to 30 s, and none for a replica,
/// which builds again once the record moves.
fn retry_wait(singleton: bool, opening: bool, n: u8) -> Option<Duration> {
    const S: u64 = 1_000_000_000;
    match (singleton, opening) {
        (true, _) => Some(Duration::from_nanos(building_lead(n))),
        (false, true) => Some(Duration::from_nanos((S << (n - 1).min(5)).min(30 * S))),
        (false, false) => None,
    }
}

/// The exit of a lane whose host returned `ended` and whose output
/// `found` another writer, if any: a find of the pull host's clock thread
/// can come after the loop returned `Ok`, and decides the exit.
fn exit(
    ended: Result<Stop, Exit>,
    found: Option<Stop>,
    foreign: impl FnOnce(usize) -> DomainError,
) -> Exit {
    match (ended, found) {
        (_, Some(Stop::Foreign { output, .. })) | (Ok(Stop::Foreign { output, .. }), _) => {
            Exit::new(FOREIGN_WRITER, foreign(output).to_string())
        }
        (Ok(Stop::Stopped), _) => Exit::clean(),
        (Ok(Stop::Fault { tick }), _) => Exit::error(format!("process panicked at tick {tick}")),
        (Ok(Stop::Timeline), _) => Exit::error("the next tick has no instants on the timeline"),
        (Ok(Stop::Beyond { tick, newest }), _) => Exit::error(format!(
            "tick {tick} is beyond the catch-up budget, the newest due being {newest}"
        )),
        (Err(e), _) => e,
    }
}

/// Refuses a booking whose block of `block` samples is longer than the
/// longest write libmxl takes on an audio output, `found` by the lane:
/// half the output's ring. Every write of it would fail.
fn overlong(outputs: &[Booked], block: u64, found: Option<(usize, u64)>) -> Result<(), Exit> {
    match found {
        Some((output, longest)) => Err(Exit::refused(format!(
            "output {}: a block of {block} samples exceeds the {longest} libmxl writes \
             at once, half its flow's ring",
            outputs[output].name
        ))),
        None => Ok(()),
    }
}

/// A lane built, with its reports and the end its opener takes.
type Built<'d, 'l, P, M> = (Lane<'d, 'l, P, M>, Reports, OpenerEnd<'d, 'l>);
/// An output's write lateness and earliest commit, and each input's port
/// and content offset.
type TimingRecord = ((i64, i64), Vec<(String, u64)>);

/// The timing record each output's member flow is created with. The
/// definition is written once, so it carries the write lateness at the
/// starting values plus the raise allowance `raise`, which stays true for
/// the booking's life, the starting E, and each input's content offset.
/// `None` past the timeline.
fn record(
    lateness: mfdk_rt::schedule::Lateness,
    raise: u64,
    inputs: &[InputSpec],
) -> Option<TimingRecord> {
    let write = lateness.write.checked_add(i64::try_from(raise).ok()?)?;
    let shifts = inputs.iter().map(|i| (i.name.clone(), i.offset)).collect();
    Some(((write, lateness.earliest), shifts))
}

/// The first output, of `histories` ns readable each, whose ring bound is
/// below the write-ahead of `schedule`, and that bound: a reference reader
/// at the domain's tick period, with the table's w, the clock guard
/// `guard` and the writer jitter J_w, reads further behind the clock than
/// the ring holds.
fn ring_short<M: IndexMath>(
    schedule: &Schedule<M>,
    guard: u64,
    histories: &[u64],
) -> Option<(usize, u64)> {
    histories.iter().enumerate().find_map(|(o, history)| {
        let reader = schedule.reader(mfdk_time::WINDOW_NS, guard, replica::J_W);
        let bound = mfdk_rt::schedule::ring_bound(*history, reader);
        (schedule.ahead() > bound).then_some((o, bound))
    })
}

/// The end of a tick `report` says was committed, T(i+1), and how long
/// after it the tick's outputs were written, in ns.
fn commit_lateness<M: IndexMath>(schedule: &Schedule<M>, report: &Report) -> Option<(u64, i64)> {
    let Report::Tick {
        tick,
        fate: Fate::Committed | Fate::Late | Fate::Invalid,
        written,
        ..
    } = *report
    else {
        return None;
    };
    let end = schedule.times(tick)?.end;
    Some((end, written as i64 - end as i64))
}

/// The earliest commit at margin `m` less one tick period, in ns:
/// `M + K - X - tau`, K read from the schedule's tick at `now` and X the
/// write-ahead in force.
fn commit_edge<M: IndexMath>(schedule: &Schedule<M>, m: u64, now: u64) -> i64 {
    let k = schedule
        .times(schedule.tick_from(now))
        .map_or(0, |t| t.earliest - t.due);
    m as i64 + k as i64 - schedule.ahead() as i64 - schedule.tick_ns() as i64
}

/// The lane of a booking from tick `first`, at `depth`, of `block`
/// indices a tick, or the refusal of the booking where it cannot run:
/// one [`lane_refused`] maps, or an audio output whose block is longer
/// than libmxl writes at once. The refusal comes with whether it
/// [`rebuilds`].
fn lane<'d, 'l, P, M: IndexMath>(
    domain: &'d Domain<'l>,
    schedule: Schedule<M>,
    (depth, first, block): (u8, u64, u64),
    params: Taker<P>,
    inputs: Vec<InputSpec>,
    (outputs, booked): (Vec<OutputSpec>, &[Booked]),
    fence: Option<Box<dyn Fence + Send>>,
) -> Result<Built<'d, 'l, P, M>, (bool, Exit)> {
    let built = Lane::build(
        domain, schedule, depth, first, params, inputs, outputs, fence,
    );
    let built = built.map_err(|e| (rebuilds(&e), lane_refused(e)))?;
    overlong(booked, block, built.0.overlong()).map_err(|e| (false, e))?;
    Ok(built)
}

/// Whether a lane that builds on its followed inputs builds again after
/// refusal `e` rather than exit: a refusal of the definitions the inputs
/// give, which a later definition can clear. A static fault exits.
fn rebuilds(e: &LaneError) -> bool {
    match e {
        LaneError::Output(e) => matches!(
            e,
            DomainError::Definition { .. } | DomainError::Layout { .. }
        ),
        LaneError::Fill { .. } | LaneError::Frame { .. } => true,
        LaneError::NoFence => false,
    }
}

/// The exit of a lane that cannot be built or run.
fn lane_refused(e: LaneError) -> Exit {
    match e {
        LaneError::Output(e) => Exit::new(e.exit_code(), e.to_string()),
        LaneError::Fill { port, .. } => Exit::refused(format!(
            "port {port}: its fill cannot be rendered for its flow"
        )),
        LaneError::Frame { port } => Exit::refused(format!(
            "input {port}: a frame cap on an input that is not video"
        )),
        LaneError::NoFence => Exit::refused("a replicated profile without a fence"),
    }
}

/// The one clock domain of a booking, at the booking's values.
#[derive(Debug)]
struct ClockDomain {
    name: String,
    rate: Rate,
    block: u64,
    depth: u8,
    /// C(B): the declared `computeUs`, which is at the largest block,
    /// scaled to the booked block.
    compute: u64,
    compute_us: u32,
    block_max: u64,
}

/// The configured write-ahead in nanoseconds, zero when absent.
fn ahead_ns(timing: &Value) -> u64 {
    timing["aheadMs"]
        .as_u64()
        .unwrap_or(0)
        .saturating_mul(1_000_000)
}

/// The leader's observer of raises ([`Timings::new`]). Every raise of w
/// leaves a tick its declared `compute` and the least hold to decide it in
/// on top. At depth 1 every tick computes within its hold. Above it the
/// compute has K, but a tick behind one held to its last instant,
/// `due + K + D + w`, starts that late.
fn observer(tau: u64, video: bool, budget: u64, raise: u64, compute: u64) -> replica::Observer {
    let needed = compute.saturating_add(mfdk_time::MIN_HOLD_NS);
    Box::new(move |floor| Timings::new(floor, tau, video, budget, raise).beside(needed))
}

/// Resolves the single clock domain and checks its execution mode against the entry point.
fn clock_domain(descriptor: &Value, values: &Value, execution: &str) -> Result<ClockDomain, Exit> {
    let domains = descriptor["components"][0]["domains"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let [(name, d)] = &domains.into_iter().collect::<Vec<_>>()[..] else {
        return Err(Exit::refused(
            "the component declares no single clock domain",
        ));
    };
    let declared = d["execution"].as_str().unwrap_or_default();
    if declared != execution {
        return Err(Exit::refused(format!(
            "domain {name} is {declared}, which this entry point does not run: \
             mfdk::run runs hard-rt, mfdk::run_pull soft-rt-pull"
        )));
    }
    let param =
        |p: &serde_json::Map<String, Value>| p["param"].as_str().unwrap_or_default().to_owned();
    let number = |v: &Value| match v {
        Value::Object(p) => values[param(p)].as_u64(),
        n => n.as_u64(),
    };
    // The largest value of a count: the literal, or the top of the range
    // its parameter declares.
    let largest = |v: &Value| match v {
        Value::Object(p) => descriptor["parameters"][param(p)]
            .as_object()
            .and_then(|p| p.values().find_map(|kind| kind["range"][1].as_u64())),
        n => n.as_u64(),
    };
    let rate = match (&d["rate"]["lit"], &d["rate"]["param"]) {
        (Value::Array(lit), _) => {
            Rate::new(lit[0].as_i64().unwrap_or(0), lit[1].as_i64().unwrap_or(0))
        }
        (_, Value::String(p)) => Rate::new(
            values[p]["numerator"].as_i64().unwrap_or(0),
            values[p]["denominator"].as_i64().unwrap_or(0),
        ),
        _ => None,
    }
    .ok_or_else(|| Exit::refused(format!("domain {name} has no rate")))?;
    let block = number(&d["block"])
        .filter(|b| *b > 0)
        .ok_or_else(|| Exit::refused(format!("domain {name} has no block")))?;
    let block_max = largest(&d["block"])
        .filter(|m| *m >= block)
        .ok_or_else(|| {
            Exit::refused(format!(
                "domain {name} declares no largest block at or above {block}"
            ))
        })?;
    let compute_us = d["computeUs"]
        .as_u64()
        .and_then(|c| u32::try_from(c).ok())
        .ok_or_else(|| Exit::refused(format!("domain {name} declares no computeUs")))?;
    let depth = number(&d["depth"])
        .and_then(|n| u8::try_from(n).ok())
        .unwrap_or(1);
    Ok(ClockDomain {
        name: name.clone(),
        rate,
        block,
        depth,
        // At most computeUs in ns, the booked block being at most the
        // largest.
        compute: u64::try_from(compute_at(compute_us, block, block_max)).unwrap_or(u64::MAX),
        compute_us,
        block_max,
    })
}

/// Ends the process once `bound` passed after the lane was asked to stop,
/// with exit 0 and a termination message naming the step left, and the
/// step of a departure `left` unfinished before it. `_exit` runs neither
/// atexit handlers nor libmxl's static destructors, which a thread still
/// inside libmxl could crash in.
fn drained_out(
    execution: &str,
    joined: bool,
    released: bool,
    bound: Duration,
    left: Option<Unfinished>,
) -> ! {
    let message = drained_message(execution, joined, released, bound, left);
    let _ = Exit::new(CLEAN, message).finish();
    // SAFETY: _exit takes an integer and ends the process.
    unsafe { libc::_exit(0) }
}

/// The step left: the `execution` thread's end until it `joined`, the
/// release of the lane's writers until they were `released`, then the
/// arrival observer's end.
fn drained_message(
    execution: &str,
    joined: bool,
    released: bool,
    bound: Duration,
    left: Option<Unfinished>,
) -> String {
    let step = if released {
        format!("the {ARRIVALS} thread did not stop")
    } else if joined {
        "the lane did not release its writers".to_owned()
    } else {
        format!("the {execution} thread did not stop")
    };
    let drain = format!("drain: {step} within {bound:?}");
    match left {
        Some(left) => format!("{}; {drain}", left.message()),
        None => drain,
    }
}

/// How long the release after a departure's `Leave` at `now` may take:
/// `MARGIN`, ending [`GRACE_LEFT`] before `grace` ns past `signalled` at
/// the latest.
fn release(grace: u64, signalled: Instant, now: Instant) -> Duration {
    let end = signalled + Duration::from_nanos(grace).saturating_sub(GRACE_LEFT);
    Duration::from_nanos(MARGIN).min(end.saturating_duration_since(now))
}

fn supervise<F>(
    execution: &str,
    host: Box<Host<'_, F>>,
    signals: &libc::sigset_t,
) -> Result<Exit, Exit>
where
    F: Entry + EntryPoints + Default + Send,
    F::Config: Sync,
    F::State: Clone + PartialEq + Send,
    F::Params: Send,
{
    let started = Instant::now();
    let booking = start::check::<F>(|n| env::var(n).ok(), |p| fs::read(p))?;
    let ports = start::port_names(&booking.inputs, &booking.outputs);
    supervise_booked(execution, host, signals, started, booking)
        .map(|e| start::name_ports(e, &ports))
        .map_err(|e| start::name_ports(e, &ports))
}

fn supervise_booked<F>(
    execution: &str,
    host: Box<Host<'_, F>>,
    signals: &libc::sigset_t,
    started: Instant,
    booking: start::Booking<F>,
) -> Result<Exit, Exit>
where
    F: Entry + EntryPoints + Default + Send,
    F::Config: Sync,
    F::State: Clone + PartialEq + Send,
    F::Params: Send,
{
    let key = match &booking.replica {
        Some(r) => r.key,
        None => start::identity(&booking.descriptor, &booking.values, &booking.pins)?.0,
    };
    let profile = match &booking.replica {
        None => "singleton",
        Some(r) if r.witness => "2w",
        Some(_) => "lockstep",
    };
    let component = &booking.descriptor["components"][0];
    let clock = clock_domain(&booking.descriptor, &booking.values, execution)?;
    let ClockDomain {
        ref name,
        rate,
        block,
        depth,
        compute,
        compute_us,
        block_max,
    } = clock;
    redundant_unbounded(
        &booking.descriptor,
        booking.replica.as_ref(),
        (rate, block, depth),
        (compute_us, block_max),
    )?;
    redundant_hold(&booking.descriptor, booking.replica.as_ref(), &clock)?;
    // The extensions provision before any real-time set-up, so the memory
    // lock holds what they allocate.
    let mut extensions = ext::start(&start::extensions::<F>(), &ext::DEADLINES)?;
    let hard_rt = execution == "hard-rt";
    let capabilities = component["rt"]["mode"] == "capabilities";
    let memory_fs = memory_fs(env::var("MFDK_MEMORY_FS").ok().as_deref())?;
    let priority = if hard_rt { tick_priority(0) } else { BAND_LOW };
    let threads = Threads {
        strict: component["rt"]["strict"] == true,
        require_fifo: component["rt"]["require"] == "fifo",
        clock: Thread {
            denormal: false,
            cpu: None,
            priority: capabilities.then_some(BAND_LOW),
        },
        fifo_lost: AtomicBool::new(false),
        refused: OnceLock::new(),
    };
    // SAFETY: the path holds the domain runtime's libmxl, whose
    // initialisers need nothing from the caller.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.map_err(|e| Exit::error(e.to_string()))?;
    let var = |name: &str| env::var(name).ok();
    let monitoring = monitor::needed(&booking.descriptor, var, LIBMXL_MONITORING_PATH)?;
    // Once libmxl is loaded, so that the build info names the one the
    // process mapped.
    let obs = obs::start(
        &obs::Booking {
            descriptor: &booking.descriptor,
            profile,
            slot: booking.replica.as_ref().map_or(0, |r| r.slot),
            key: key.iter().map(|b| format!("{b:02x}")).collect(),
            config_hash: (booking.replica.as_ref())
                .map(|r| r.config_hash.iter().map(|b| format!("{b:02x}")).collect()),
            peers: match &booking.replica {
                Some(r) => {
                    let list = env::var("MFDK_PEERS").unwrap_or_default();
                    let peers = replica::peers(&list, &r.slot.to_string())?;
                    peers.into_iter().map(|p| p.slot).collect()
                }
                None => Vec::new(),
            },
            inputs: booking.inputs.iter().map(|b| b.name.as_str()).collect(),
            outputs: booking.outputs.iter().map(|b| b.name.as_str()).collect(),
            input_histogram: booking.input_histogram,
            tick_ns: tick_ns(rate, block),
        },
        env::var("MFDK_OPS_LISTEN").ok().as_deref(),
    )
    .map_err(Exit::refused)?;
    // Read before the function's code runs, and every RELOAD after.
    let secrets_dir = match obs.secrets.is_empty() {
        true => None,
        false => {
            let dir = env::var("MFDK_SECRETS").map_err(|_| {
                Exit::refused("MFDK_SECRETS is not set; the function declares secrets")
            })?;
            obs.secrets.reload(Path::new(&dir));
            Some(dir)
        }
    };
    // Built before RT set-up, so that the memory lock holds what it
    // allocates.
    let mut signal = Signal::<F>::default();
    let (report, cpus) = setup::process(&Process {
        capabilities,
        priority,
        hard_rt: usize::from(hard_rt),
        domain: &booking.domain,
        memory_fs: &memory_fs,
    });
    obs.setup(&report);
    // Before the build, which creates the member flows.
    if let Some(refused) = strict(threads.strict, &report) {
        return Err(refused);
    }

    let domain = Domain::open(&libmxl, &booking.domain)
        .map_err(|e| Exit::new(UNREACHABLE, format!("MXL domain: {e}")))?;
    domain
        .collect_stale()
        .map_err(|e| Exit::new(e.exit_code(), e.to_string()))?;
    let math = Mxl::new(&libmxl);
    let constant = |port: Port<'_>| F::constant(port, &booking.config);
    let inputs = inputs(
        &booking.descriptor,
        &booking.timing,
        &booking.inputs,
        rate,
        |input| booking.plan.entry(input),
        constant,
    )?;
    // What the arrival observer polls, the lane's order.
    let watched = inputs.clone();
    // The booked outputs as declared, and the inputs an output takes its
    // geometry from, the lane's order.
    let declared: Vec<&Value> = booking
        .outputs
        .iter()
        .map(|b| &component["outputs"][b.entry])
        .collect();
    for (b, out) in booking.outputs.iter().zip(&declared) {
        let (member, preference) = match &booking.replica {
            Some(r) => (member_flow_id(&b.id, r.slot), descriptor::preference(out)),
            None => (b.id.clone(), ""),
        };
        let identity = out["identity"].as_str().unwrap_or_default();
        obs.output_writes(&b.name, (&member, &b.id), (identity, preference));
    }
    let follows = |out: &Value, spec: &InputSpec| out["geometry"]["follow"] == spec.name.as_str();
    let followed: Vec<u16> = (0..)
        .zip(&inputs)
        .filter(|(_, spec)| declared.iter().any(|out| follows(out, spec)))
        .map(|(i, _)| i)
        .collect();
    let continuous = declared.iter().copied().any(audio_output);
    let tau = tick_ns(rate, block);
    let guard = replica::guard(&booking.descriptor);
    // Every output is pending until the lane runs, from before the first
    // read and the wait for the log's starting timing on.
    let undelivered: Vec<Value> = booking
        .outputs
        .iter()
        .map(|o| json!({"name": o.name, "pending": true}))
        .collect();
    let undelivered = json!({ "outputs": undelivered });
    obs.health.publish("/delivering", undelivered.clone());
    // The first read of every input, held `inputs_pending` while it waits
    // for a flow: a set's first start, or a singleton's start.
    let first_read = || {
        let deadline = Instant::now() + INPUTS_WAIT;
        let mut signalled = None;
        obs.health.start(0);
        let read = starting_margin(
            &inputs,
            &followed,
            (rate, block, guard),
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
        match signalled {
            Some(signal) => {
                let line = format!("signal {signal} in the first read of the inputs");
                log(events::SIGNAL, &line, json!({"signal": signal}));
                Err(Exit::clean())
            }
            None => Ok(read),
        }
    };
    // A read of every input that waits for no flow, for a `Restart` that
    // finds no bootstrap marker: an absent input takes the default floor.
    let read_inputs = || {
        let read = |flow: &str| domain.flow_def(flow).ok();
        let (rbg, wait) = ((rate, block, guard), |_: &[&str]| false);
        let (m, default_floor) = starting_margin(&inputs, &followed, rbg, read, wait);
        let timing = replica::floor(&booking.descriptor, m, tau, !continuous)?;
        Some(Starting {
            timing,
            default_floor,
        })
    };
    // Each input's floor source in `/status`, from the default-floor
    // inputs and the definition of the flow it reads: a replica's from
    // its log, a singleton's from what it sees of its inputs.
    let single_seen = std::sync::Mutex::<Vec<arrivals::Seen>>::default();
    let domain_id = nmos::domain_id(&booking.domain).unwrap_or_default();
    let definition = |r: Option<&replica::Replica>, input: u16, now: u64| match r {
        Some(r) => {
            (r.commands.get().observed().flow_at(input, now)).and_then(|f| f.definition.clone())
        }
        None => (single_seen.lock().unwrap_or_else(|e| e.into_inner()))
            .get(usize::from(input))
            .and_then(|s| s.def.clone()),
    };
    let floor_sources = |r: Option<&replica::Replica>, singleton: &[String]| {
        let default = match r {
            Some(r) => r.default_floor(),
            None => Some(singleton.to_vec()),
        };
        let now = math.now();
        let sources: Vec<Option<&str>> = (0..)
            .zip(&inputs)
            .map(|(i, spec)| {
                let def = definition(r, i, now);
                let absent = default.as_ref().is_some_and(|d| d.contains(&spec.name));
                floor_source(absent, spec.floor.is_some(), def.as_deref())
            })
            .collect();
        obs.set_floor_sources(&sources);
    };
    // The margin each input needs reading a flow of a definition.
    let input_floors = || -> replica::InputFloor {
        let (specs, g) = (inputs.clone(), replica::guard(&booking.descriptor));
        Box::new(move |input, def| {
            let spec = specs.get(usize::from(input));
            spec.map_or_else(Default::default, |spec| {
                replica::input_floor(spec, def, (rate, block), g)
            })
        })
    };
    // The booking's raise allowance Y.
    let raise = booking.timing["raiseMs"].as_u64().unwrap_or(0) * 1_000_000;
    // The replica's control plane, before the lane: its timing is the
    // schedule's hold and window.
    let no_timing = || Exit::refused(format!("domain {name}: no contact timing"));
    // The starting values a first read gives, which the bootstrap marker
    // carries.
    let starting_values = || {
        let (m, default_floor) = first_read()?;
        let timing =
            replica::floor(&booking.descriptor, m, tau, !continuous).ok_or_else(no_timing)?;
        Ok(Starting {
            timing,
            default_floor,
        })
    };
    let ui = start::ui::<F>();
    let replica = match &booking.replica {
        Some(r) => {
            // Until the log gives one, where this start does not
            // initialise the set.
            let local = margin(&inputs, |flow| {
                let def = domain.flow_def(flow).ok()?;
                continuous_rate(&def, rate, block).ok()
            });
            let timing = replica::floor(&booking.descriptor, local, tau, !continuous)
                .ok_or_else(no_timing)?;
            let video = !continuous;
            let setup = replica::Setup {
                replica: r,
                descriptor: &booking.descriptor,
                timing,
                first_read: Box::new(starting_values),
                ahead_ns: ahead_ns(&booking.timing),
                followed: followed.clone(),
                is05: is05_commands(&booking),
                authenticate: auth::authenticator(|n| env::var(n).ok(), &obs.auth)
                    .map_err(Exit::refused)?,
                ui: ui.clone(),
                fixed: fixed(&booking),
                timings: {
                    // Schedule::new refuses the overflow.
                    let budget = catch_up_budget(rate, block, continuous).unwrap_or(1);
                    observer(tau, video, budget, raise, compute)
                },
                floor: input_floors(),
                checks: bounds::Checks::of(&declared),
            };
            let mode = env::var("MFDK_AUTH_MODE").unwrap_or_default();
            obs.set_auth_mode(if mode.is_empty() { "none" } else { &mode });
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
            let starting = loop {
                r.read_inputs(read_inputs);
                if let Some(t) = r.commands.get().observed().starting {
                    break t;
                }
                if let Some(exit) = r.stopped() {
                    r.stop();
                    return Ok(exit);
                }
                obs.health.beat(Beat::Supervisor);
                let clock = ClockStatus::read(&math).ok();
                let rt = (threads.strict, threads.require_fifo);
                floor_sources(Some(&r), &[]);
                obs.publish_status(false, clock, 0, rt);
                if let Some(signal) = wait_signal(signals, PUBLISH) {
                    let line = format!("signal {signal} before the log gave the timing");
                    log(events::SIGNAL, &line, json!({"signal": signal}));
                    r.stop();
                    return Ok(Exit::clean());
                }
            };
            Some((r, starting))
        }
        None => None,
    };
    // A singleton's replacement takes its starting values from the
    // bootstrap marker, as a replica's later start takes them from the log.
    let (m, singleton_default, singleton_first) = match &replica {
        Some((_, t)) => (t.m, Vec::new(), false),
        None => {
            let (s, first) = replica::singleton_starting(starting_values, |n| env::var(n).ok())?;
            (s.timing.m, s.default_floor, first)
        }
    };
    // A class-3 replica copies its state for a peer's core request, a
    // joiner takes the set's state over, and a reset plan swaps the
    // reducer's `Default` state in, all on the tick thread. The donor's
    // buffer is made before the memory lock.
    let (mut donation, mut joining, mut plans) = (None, None, None);
    if let Some((r, _)) = &replica
        && component["state"]["class"] == "unbounded"
    {
        let max = component["state"]["signalMaxBytes"].as_u64().unwrap_or(0) as usize;
        let (d, copier) = donor::donor(max);
        let (giver, taker) = handoff::slot();
        if !r.built.load(Ordering::Acquire) {
            joining = Some((giver, max));
        }
        let (giver, reset) = handoff::slot();
        plans = Some(giver);
        signal = Signal::class3(Class3 {
            copier,
            taker,
            reset,
            snapshot: F::mfdk_signal,
            built: r.built.clone(),
        });
        let (cores, calls) = tokio::sync::mpsc::channel(1);
        r.donate(cores, max);
        donation = Some((d, calls));
    }
    let timing = Timing {
        margin: m,
        hold: replica.as_ref().map_or(0, |(_, t)| t.d),
        window: replica.as_ref().map_or(0, |(_, t)| t.w),
        compute,
        jitter: 0,
    };
    let profile = match replica {
        Some(_) => Profile::Replicated,
        None => Profile::Singleton,
    };
    let ahead = ahead_ns(&booking.timing);
    let mut schedule = clock.schedule(math, continuous, profile, timing, raise, ahead)?;
    obs.write_ahead(ahead);
    let (tick_rate, discrete, splices) =
        output_timing(name, rate, block, &declared, replica.is_some())?;
    // The leader's copy, which gives each tick's instants: set up as the
    // lane's is, its margin moved to each entry's.
    let led = schedule;
    let seen_store = replica.as_ref().map_or(&single_seen, |(r, _)| &r.seen);
    // A singleton's log of one: its journal, replayed here, and the command
    // API served from it.
    let mut single = match &replica {
        Some(_) => None,
        None => {
            let timing = replica::floor(&booking.descriptor, m, tau, !continuous)
                .ok_or_else(|| Exit::refused(format!("domain {name}: no contact timing")))?;
            // No peer to wait for: no window, no clock skew, no hold.
            let timing = mfdk_replica::contact::Timing {
                w: 0,
                g: 0,
                d: 0,
                ..timing
            };
            let start = single::Start {
                descriptor: &booking.descriptor,
                timing,
                tick_rate,
                tau,
                config_hash: booking.config_hash,
                followed: followed.clone(),
                is05: is05_commands(&booking),
                authenticate: auth::authenticator(|n| env::var(n).ok(), &obs.auth)
                    .map_err(Exit::refused)?,
                ui,
                fixed: fixed(&booking),
            };
            let mode = env::var("MFDK_AUTH_MODE").unwrap_or_default();
            obs.set_auth_mode(if mode.is_empty() { "none" } else { &mode });
            Some(single::Single::start(start, |n| env::var(n).ok())?)
        }
    };
    let logged = (replica.as_ref().map(|(r, _)| &r.commands))
        .or(single.as_ref().map(|s| &s.commands))
        .cloned()
        .ok_or_else(|| Exit::error("no log of one"))?;
    // A lane whose outputs follow inputs builds where the entry applies
    // that applies the last of their flows to pass, alike on every
    // replica. Until then a replica runs its leader and the arrival
    // observer, a singleton its log of one, and no output runs.
    // Why an input's flow of `digest` and definition `def` does not build
    // the lane, if it does not: the frame cap, `accept` and each
    // following output's geometry take it.
    let refusal = |input: u16, digest: u64, def: &str| {
        let spec = &watched[usize::from(input)];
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
            declared
                .iter()
                .filter(|out| follows(out, spec))
                .find_map(unfit)
        })
    };
    let passes = |input: u16, digest: u64, def: &str| refusal(input, digest, def).is_none();
    // The set's first start refuses an input whose flow holds less history
    // than its reader needs at the starting M; any other start, a joiner
    // on an empty store included, refuses it from the log, as `Absent`:
    // exiting, a joiner would only start again into the same refusal.
    if replica.as_ref().is_none_or(|(r, _)| r.starts) {
        let m = replica.as_ref().map_or(m, |(_, t)| t.m);
        inputs::history_short(&inputs, inputs::Fit::new(&schedule, m), |spec| {
            let (reader, at, def) = mfdk_rt::lane::reader(&domain, spec, rate, block).ok()?;
            Some((arrivals::span_ns(reader.depth()?, at), def))
        })?;
    }
    let seed = booking.replica.as_ref().map_or(0, |r| {
        u64::from_le_bytes(r.config_hash[..8].try_into().expect("eight bytes"))
    });
    // A build the MXL domain failed, on its record, when, why, and how
    // often on that record: the start stays held.
    let mut failed: Option<(Record, Instant, String, u8)> = None;
    // The replica's build failed after the lane started elsewhere: it is
    // a joiner, held `opening` and unready.
    let mut opening = false;
    // A lane built past its building entry's deadline, or for a record
    // that moved while it built, and the definitions it is built for: kept
    // until the record settles, then started from the record's start tick
    // where the record's definitions build it, else released.
    let mut kept: Option<(Vec<String>, _)> = None;
    // Where the supervisor hands a singleton each tick its lane committed,
    // for the catch of the lane built last.
    let mut reported = None;
    // An established replica's probe stays ready through T_unready
    // unhealthy, from the hold on.
    let mut probe = Readiness::default();
    let mut bound = bounds::Hold::default();
    // What the state is reduced at, and a joiner's replay copy of the
    // state, constructed before any start tick is chosen as the live
    // reducer's is.
    let at = {
        let max_bytes = replica::state_max(component)? as usize;
        let domain = mfdk_describe::describe::Domain::new(Box::leak(name.clone().into()));
        (max_bytes, domain, rate, block)
    };
    let replay = joining
        .as_ref()
        .map(|_| Reduction::new(&booking.config, at, &math));
    // Each output's name and flow definition, of the lane built last.
    let mut sent: Vec<(String, mfdk_mxl::flow::FlowDef)> = Vec::new();
    let (mut built_lane, built, first, mut reducer, verified, mut decider, catch, halted, steps) = loop {
        let built = if followed.is_empty() {
            None
        } else {
            // A process holding its start has started: its liveness counts
            // the supervisor's heartbeat from now, and no tick's yet.
            obs.health.start(0);
            let waits = match (&replica, &single) {
                (Some((r, _)), _) => r.first_start,
                (None, Some(s)) => singleton_first && s.first_start,
                (None, None) => singleton_first,
            };
            let waits = waits.then_some(started);
            let wait = AtomicBool::new(false);
            let built = thread::scope(|s| {
                let mut control = Control::new(&wait);
                let (path, watched, libmxl, wait) =
                    (booking.domain.as_path(), &watched, &libmxl, &wait);
                let (r, logged) = (replica.as_ref(), &logged);
                control.spawn(s, ARRIVALS, move || {
                    let (at, r) = ((rate, block, tau), (r.map(|(r, _)| r), logged));
                    observe(libmxl, path, watched, at, r, obs, seen_store, wait)
                })?;
                if let Some((r, t)) = r {
                    let (led, splices, followed) = (&led, &splices, &followed);
                    let leading: (_, _, &[u16], Passes<'_>) =
                        (tick_rate, t.lead_min(), followed, &passes);
                    control.spawn(s, "leader", move || r.lead(led, splices, leading, wait))?;
                }
                let owned = |(at, defs): (u64, Vec<&str>)| {
                    (at, defs.into_iter().map(str::to_owned).collect::<Vec<_>>())
                };
                let (mut told, mut published) = (Vec::new(), None::<Instant>);
                let built = loop {
                    if let Some(signal) = wait_signal(signals, POLL) {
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
                            inputs::build_at(&observed, &followed, passes).map(owned)
                        }
                    };
                    let recorded = built.is_some();
                    if let Some(built) = built {
                        // A replica builds only where it holds no entry that
                        // builds the lane unresolved: the leader decides one
                        // no engine built on in time, and the lane builds on
                        // the record that decision leaves.
                        let unresolved = r.is_some_and(|(r, _)| {
                            let building = r.commands.get().observed().building(&followed);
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
                        opening =
                            r.is_some() && self::opening(&built, failed_on, unresolved, math.now());
                        let again = failed.as_ref().is_none_or(|(on, when, _, n)| {
                            let wait = retry_wait(r.is_none(), opening, *n);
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
                    let input_specs = (watched.as_slice(), followed.as_slice());
                    let mut pending =
                        |o: &Observed| inputs::pending(o, input_specs, &seen, refusal, &mut told);
                    let pending = match r {
                        Some((r, _)) => pending(r.commands.get().observed()),
                        None => {
                            pending(&single.as_ref().expect("a singleton has its log").observed())
                        }
                    };
                    obs.hold_start(Some(match &failed {
                        _ if !recorded => obs::Hold::InputsPending(pending),
                        Some((_, _, why, _)) if opening => obs::Hold::Opening(why.clone()),
                        failed => obs::Hold::LaneBuilding(failed.as_ref().map(|f| f.2.clone())),
                    }));
                    obs.health.publish("/delivering", undelivered.clone());
                    let (majority, booked) = r.map_or((true, true), |(r, _)| {
                        r.exchange
                            .with(|c, at| (c.majority_contact(at), c.booked_majority(at)))
                    });
                    let held = !opening && held_ready(waits, Instant::now(), majority);
                    let bound = start_bound(r, &mut bound, held, obs);
                    let ready = probe.observe(held && booked && !bound, held, math.now());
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
                    floor_sources(r.map(|(r, _)| r), &singleton_default);
                    obs.publish_status(obs.health.ready(), clock, 0, rt);
                };
                wait.store(true, Ordering::Release);
                if !opening {
                    let why = failed.as_ref().map(|f| f.2.clone());
                    obs.hold_start(Some(obs::Hold::LaneBuilding(why)));
                }
                built
            });
            match built {
                Ok(built) => Some(built),
                Err(exit) => {
                    if let Some((r, _)) = replica {
                        r.stop();
                    }
                    return Ok(with_extensions(exit, extensions.stop()));
                }
            }
        };
        let start = |at| start_tick(&math, rate, block, at);
        let engine = replica.as_ref().map(|(r, _)| r);
        if let Some((defs, bundle)) = kept.take()
            && let Some(i) = built
                .as_ref()
                .and_then(|record| kept_start(&defs, record, start))
        {
            let (lane, _, _, reducer, verified, decider, catch, halted, steps) = bundle;
            let first = select_first(engine, &mut schedule, math.now(), i)?;
            log(
                events::OUTPUT_BUILT,
                &format!("the lane built is kept for tick {i}, from tick {first}"),
                json!({"tick": i, "first": first}),
            );
            break (
                lane, built, first, reducer, verified, decider, catch, halted, steps,
            );
        }
        // A followed output's geometry is that of its input's flow where the
        // lane builds, from the definition's media alone, as every replica
        // judges a flow ([`judge`]).
        let defs: Option<Vec<String>> = built
            .as_ref()
            .map(|(_, defs)| defs.iter().map(|d| media(d)).collect());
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
                let following = outputs.iter().zip(&declared);
                let following = following.filter(|(_, out)| follows(out, spec));
                following.map(|(o, _)| o.def.essence.clone()).collect()
            })
            .collect();
        let (published, shifts) = record(schedule.lateness(), raise, &inputs)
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
            let (commands, record, recorded) = match (&replica, &single) {
                (Some((r, _)), _) => (r.commands.get(), r.record, r.recorded.as_ref()),
                (None, Some(s)) => (s.commands.get(), s.record, s.recorded.as_ref()),
                (None, None) => return Err(Exit::error("no log of one")),
            };
            let ring = (feeder, told);
            let mut reducer = Reducer::<F>::prepared(
                (&commands, record, recorded),
                &booking.config,
                at,
                &math,
                ring,
            )?;
            reducer.inputs = inputs::InputChanges::new(watched.clone(), (rate, block));
            reducer.inputs.follow(essences);
            reducer
        };
        let now = math.now();
        let minimum = built.as_ref().map(|(at, _)| start(*at));
        let first = select_first(engine, &mut schedule, now, minimum.unwrap_or(0))?;
        reducer.outputs(outputs.iter().map(|o| o.name.as_str()));
        let routed = {
            let start = schedule.times(first).map_or(now, |t| t.start);
            reducer.inputs.start(logged.get().observed(), start)
        };
        if let Some(i) = minimum {
            log(
                events::OUTPUT_BUILT,
                &format!("the lane builds on its followed inputs at tick {i}, from tick {first}"),
                json!({"tick": i, "first": first}),
            );
        }
        let verified = verification_outputs(&outputs, &booking.outputs, component);
        let (fence, decider, catch) = match &replica {
            Some((r, _)) => {
                let hashed = verified.iter().map(|o| o.hashed).collect();
                let shadow = verifier::Shadow::new(hashed, seed, rate);
                let (fence, mut decider, catch) =
                    replica::fence(r, splices.clone(), discrete.clone(), block, applied, shadow);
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
        let halted = catch.as_ref().map(Catch::halted_flag);
        // A replica's fence counts the steps its scheduler detects; a
        // singleton's lane counts them here.
        let steps = fence
            .as_ref()
            .and_then(|f| f.clock())
            .unwrap_or_else(|| Arc::new(ClockSteps::new(replica::guard(&booking.descriptor))));
        sent = outputs
            .iter()
            .map(|o| (o.name.clone(), o.def.clone()))
            .collect();
        let lane = lane(
            &domain,
            schedule,
            (depth, first, block),
            taker,
            routed,
            (outputs, &booking.outputs),
            fence,
        );
        match (lane, built) {
            (Ok(lane), built) => {
                let bundle = (
                    lane,
                    built.clone(),
                    first,
                    reducer,
                    verified,
                    decider,
                    catch,
                    halted,
                    steps,
                );
                // Built past the building entry's deadline, the replica
                // holds the entry unresolved for the leader's decision.
                let unsettled = replica
                    .as_ref()
                    .zip(built.as_ref())
                    .is_some_and(|((r, _), on)| {
                        let (record, building) = {
                            let commands = r.commands.get();
                            let observed = commands.observed();
                            (recorded(observed), observed.building(&followed))
                        };
                        let unresolved = r
                            .exchange
                            .with(|c, _| c.unresolved_here().any(|i| building.contains(&i)));
                        unsettled(on, record.as_ref(), unresolved)
                    });
                match built {
                    Some((_, defs)) if unsettled => {
                        (failed, kept) = (None, Some((defs, bundle)));
                    }
                    _ => break bundle,
                }
            }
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
                obs.hold_start(Some(if opening {
                    obs::Hold::Opening(why)
                } else {
                    obs::Hold::LaneBuilding(Some(why))
                }));
                let n = failed
                    .filter(|f| f.0 == on)
                    .map_or(1, |f| f.3.saturating_add(1));
                failed = Some((on, Instant::now(), e.message, n));
            }
            (Err((_, e)), _) => return Err(e),
        }
    };
    if let Some((r, _)) = &replica {
        r.exchange.with(|c, now| c.set_building(Vec::new(), now));
    }
    // The member flows' write lateness and earliest commit come from the
    // set's starting timing, or a singleton's starting margin.
    let base = replica.as_ref().map_or(
        mfdk_replica::contact::Timing {
            w: 0,
            g: 0,
            d: 0,
            m,
            cap: 0,
        },
        |(_, t)| *t,
    );
    let path = (replica.as_ref().and_then(|(r, _)| r.path.clone()))
        .or_else(|| single.as_ref().and_then(|s| s.path.clone()));
    let link = match (&replica, &single) {
        (Some((r, _)), _) => Some((r.commands.clone(), r.is12.clone())),
        (None, Some(s)) => Some((s.commands.clone(), s.is12.clone())),
        (None, None) => None,
    };
    let rings = sent.iter().map(|(_, def)| domain.flow_bytes(&def.id));
    obs.rings(rings.sum(), mfdk_obs::cgroup::ROOT);
    let nmos = nmos_node(
        &booking,
        &sent,
        (raise, base),
        (rate, block),
        (replica.as_ref().map(|(r, _)| r), path, input_floors()),
        link,
        (monitoring, &watched),
    )?;
    let live = replica.as_ref().map(|(r, _)| r.commands.get());
    let mut handed = handed_on(live.as_deref().map(|c| c.observed()), &built);
    drop(live);
    // A kept lane can cross a timing change before the record settles.
    built_lane.0.set_margin(schedule.timing().margin);
    // A flow taken over from a writer still ahead of the first tick is
    // written from past that writer's head.
    let past = built_lane.0.past_heads(first);
    if past > first {
        log(
            events::OUTPUT_TAKEN_OVER,
            &format!(
                "an output's flow holds commits from another writer up to before tick {past}: \
                 the lane starts there, not at tick {first}"
            ),
            json!({"tick": first, "first": past}),
        );
    }
    let first = past;
    built_lane.0.start_at(first);
    let start = built_lane.0.start();
    reducer.plans = plans.map(|g| (g, class3::fresh::<F> as fn() -> Box<F>));
    let replay_schedule = schedule;
    let (lane, mut reports, opener_end) = built_lane;
    let mut lane = lane.with_members(booking.members.clone());
    // Written ahead, every output's ring must hold what a reference reader
    // reads behind the clock; where one does not, nothing is written.
    if ahead > 0 {
        // Every output runs at the domain's rate.
        let histories: Vec<u64> = (lane.depths().into_iter())
            .map(|n| math.time_of(rate, n) - math.time_of(rate, 0))
            .collect();
        let guard = replica::guard(&booking.descriptor);
        if let Some((o, bound)) = ring_short(&replay_schedule, guard, &histories) {
            let name = &booking.outputs[o].name;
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
            extensions.stop()?;
            return Ok(Exit::clean());
        }
    }
    // The lane's own buffers are written, then locked. The inputs open
    // after the lock, so it holds none of their flows' mappings, and each
    // input's readable history is mapped as it opens.
    lane.watch(steps.clone());
    lane.records(obs.records(&booking.descriptor).map_err(Exit::refused)?);
    let margin_in_force = lane.margin_in_force();
    lane.prefault();
    let mut locked = setup::Report::default();
    setup::lock(&mut locked);
    obs.setup(&locked);
    if let Some(refused) = strict(threads.strict, &locked) {
        return Err(refused);
    }
    lane.open_inputs(&domain);
    // A joiner's replay reads the inputs through a libmxl instance of its
    // own: an instance holds one reader per flow.
    let replay_domain = match joining {
        Some(_) => Some(
            Domain::open(&libmxl, &booking.domain)
                .map_err(|e| Exit::new(UNREACHABLE, format!("MXL domain: {e}")))?,
        ),
        None => None,
    };
    let mut joiner = match (joining, &replay_domain, &replica, replay) {
        (Some((giver, max)), Some(domain), Some((r, _)), Some(reduction)) => Some(class3::Joiner {
            replica: r,
            schedule: &replay_schedule,
            lane: lane.replay(),
            inputs: reducer.inputs.replay(),
            domain,
            giver,
            reduction,
            max,
            obs,
        }),
        _ => None,
    };

    let stop = AtomicBool::new(false);
    let joined = AtomicBool::new(false);
    let function_thread = Thread {
        denormal: true,
        cpu: cpus
            .as_ref()
            .and_then(|c| c.rt.first().copied())
            .filter(|_| hard_rt),
        priority: hard_rt.then_some(priority),
    };
    // What the arrival observer last saw of each input: a replica's, which
    // its leader and reducer read, or a singleton's, which its input loop
    // reads.
    let ended = thread::scope(|s| {
        // The control plane's threads, each until the stop.
        let mut control = Control::new(&stop);
        if let Some(decider) = decider.as_mut() {
            let (stop, math) = (&stop, &math);
            let spawned = control.spawn(s, "fence", move || {
                while !stop.load(Ordering::Acquire) {
                    decider.turn(math);
                    decider.wait();
                }
            });
            if let Err(e) = spawned {
                return e;
            }
        }
        // The verifier hashes each unit the lane committed, read back
        // from the member flows, for the contact core's reports. The
        // hand-off holds the ticks of as many units as a report carries,
        // an audio page spanning PAGE / block ticks; a tick committed while
        // it is full is not hashed, and counted.
        let span = if continuous { PAGE.div_ceil(block) } else { 1 };
        let (committed, ticks) = std::sync::mpsc::sync_channel(UNITS * span as usize);
        let committed = replica.as_ref().map(|_| committed);
        if let Some((r, _)) = &replica {
            let (stop, domain, verified) = (&stop, &domain, &verified);
            let spawned = control.spawn(s, "verifier", move || {
                let opened = Verifier::open(domain, verified, math, (rate, block), seed);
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
                        obs.unhashed();
                    }
                }
            });
            if let Err(e) = spawned {
                return e;
            }
        }
        {
            let (stop, threads, ticks) = (&stop, &threads, schedule);
            let alone = single.take();
            let replica = replica.as_ref().map(|(r, _)| r);
            let seen = seen_store;
            let margin = &*margin_in_force;
            let (floor, most) = (input_floors(), base.m.saturating_add(raise));
            let spawned = control.spawn(s, "reducer", move || {
                let t = Thread {
                    denormal: true,
                    cpu: None,
                    priority: None,
                };
                if threads.set_up(&t).is_some() {
                    stop.store(true, Ordering::Release);
                    return;
                }
                let ran = match (replica, alone) {
                    (Some(r), _) => reducer::run(reducer, r, &ticks, first, stop),
                    (None, Some(log)) => {
                        let ticks = (&ticks, first, margin);
                        let floors = (&floor, most);
                        reducer::run_single(reducer, log, seen, ticks, floors, || math.now(), stop)
                    }
                    (None, None) => Ok(()),
                };
                if let Err(refused) = ran {
                    let _ = threads.refused.set(refused);
                    stop.store(true, Ordering::Release);
                }
            });
            if let Err(e) = spawned {
                return e;
            }
        }
        if let (Some((d, calls)), Some((r, _)), Some(halted)) =
            (donation.as_mut(), &replica, &halted)
        {
            let (stop, built) = (&stop, &r.built);
            let spawned = control.spawn(s, "donor", move || {
                class3::donate(calls, d, F::COMPUTE_VERSION, (built, halted), stop)
            });
            if let Err(e) = spawned {
                return e;
            }
        }
        if let Some(j) = joiner.as_mut() {
            let (stop, math, threads) = (&stop, &math, &threads);
            let spawned = control.spawn(s, "replay", move || {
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
                obs.replay_too_slow(false);
                if let Err(exit) = joined {
                    let _ = threads.refused.set(exit);
                    stop.store(true, Ordering::Release);
                }
                // A control thread runs until the stop.
                while !stop.load(Ordering::Acquire) {
                    thread::sleep(POLL);
                }
            });
            if let Err(e) = spawned {
                return e;
            }
        }
        if let Some((r, t)) = &replica {
            let lead_min = t.lead_min();
            let (stop, splices, followed, passes) = (&stop, &splices, &followed, &passes);
            let spawned = control.spawn(s, "leader", move || {
                r.lead(&led, splices, (tick_rate, lead_min, followed, passes), stop)
            });
            if let Err(e) = spawned {
                return e;
            }
        }
        // The arrival observer measures how late each input becomes
        // readable, for the margin a replica reports it needs, and sees
        // the flow each input reads.
        if let Some((r, _)) = &replica {
            // A grain arrives each index, audio each tick.
            r.exchange.with(|c, now| {
                for (i, spec) in (0..).zip(&watched) {
                    let every = if spec.format.discrete() {
                        tick_ns(rate, 1)
                    } else {
                        tau
                    };
                    c.arrival_period(i, every, now);
                }
            });
        }
        {
            let (stop, libmxl, watched) = (&stop, &libmxl, &watched);
            let path = booking.domain.as_path();
            let r = (replica.as_ref().map(|(r, _)| r), &logged);
            let spawned = control.spawn(s, ARRIVALS, move || {
                observe(
                    libmxl,
                    path,
                    watched,
                    (rate, block, tau),
                    r,
                    obs,
                    seen_store,
                    stop,
                )
            });
            if let Err(e) = spawned {
                return e;
            }
        }
        // Reads the flows consumers read, for the requests that wait for
        // their command to be on air.
        if let Some((r, _)) = replica.as_ref().filter(|(r, _)| r.path.is_some()) {
            let flows = booking.outputs.iter().zip(&sent).map(|(b, (name, def))| {
                (
                    b.id.clone(),
                    routes::command("sender", name),
                    def.essence.clone(),
                )
            });
            let mut observer = Observer::new(&domain, schedule, (rate, block), flows);
            let (stop, math) = (&stop, &math);
            let spawned = control.spawn(s, "on-air", move || {
                while !stop.load(Ordering::Acquire) {
                    let now = math.now();
                    observer.turn(r.commands.on_air(), |command| {
                        routes::written_at(r.commands.get().observed(), command, now)
                    });
                    thread::sleep(POLL);
                }
            });
            if let Err(e) = spawned {
                return e;
            }
        }
        if let Some(dir) = &secrets_dir {
            let (stop, dir) = (&stop, Path::new(dir));
            let spawned = control.spawn(s, "secrets", move || {
                let mut next = Instant::now() + secrets::RELOAD;
                while !stop.load(Ordering::Acquire) {
                    if Instant::now() >= next {
                        obs.secrets.reload(dir);
                        next += secrets::RELOAD;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            });
            if let Err(e) = spawned {
                return e;
            }
        }
        if let Some((n, served)) = &nmos {
            let (stop, r) = (&stop, replica.as_ref().map(|(r, _)| r));
            let margin = &*margin_in_force;
            let spawned = control.spawn(s, "nmos", move || n.run(r, margin, served, stop));
            if let Err(e) = spawned {
                return e;
            }
        }
        // The lane's threads, then the release of its writers: from a
        // signal on, all of it within T_drain.
        let lane_end = s.spawn(|| {
            let ended = thread::scope(|s| {
                s.spawn(|| opener::run(opener_end, &stop));
                let ended = s
                    .spawn(|| {
                        if let Some(refused) = threads.set_up(&function_thread) {
                            return refused;
                        }
                        let ended = host(&mut lane, &math, &stop, &mut signal, &threads, catch);
                        let ended = exit(ended, lane.found(), |output| lane.foreign_writer(output));
                        threads.refused.get().cloned().unwrap_or(ended)
                    })
                    .join()
                    .unwrap_or_else(|_| Exit::error(format!("the {execution} thread panicked")));
                joined.store(true, Ordering::Release);
                stop.store(true, Ordering::Release);
                ended
            });
            // Dropping the lane releases its writers, and the member flows
            // go.
            drop(lane);
            ended
        });
        let mut settled = Settled::default();
        let monitors = (nmos.as_ref()).and_then(|(n, _)| n.monitors.clone());
        let mut clock_verified = replica.as_ref().map(|_| true);
        let mut building = built.is_some();
        // Ready past the first start's wait while the lane waited.
        let (mut was_ready, mut lane_ready) = (obs.health.ready(), obs.health.ready());
        // What /readyz answers is logged on a change; the lane's own
        // readiness, less the start check's hold, is told to the set's
        // peers, whose order of baselines ranks a ready replica first.
        let mut report_ready = |ready: bool, is_ready: bool| {
            if ready != was_ready {
                let msg = if ready { "ready" } else { "not ready" };
                log(events::READINESS, msg, json!({"ready": ready}));
                was_ready = ready;
            }
            if is_ready != lane_ready {
                lane_ready = is_ready;
                if let Some((r, _)) = &replica {
                    r.exchange.with(|c, _| c.set_ready(is_ready));
                }
            }
        };
        // When the lane was asked to stop, and how long its thread and the
        // release of its writers may take from then.
        let mut term: Option<(Instant, Duration)> = None;
        let mut was_withdrawn = false;
        let mut unhashed = Unhashed::default();
        let late = replica.as_ref().map(|(r, _)| r.committed_late.clone());
        let mut told_late = 0;
        let mut told_steps = 0;
        // A commit's margin is taken above the earliest commit in force
        // less one tick period, set anew, with its least, at each change of
        // the timing.
        let mut in_force = None;
        let mut draining: Option<(Drain, Instant)> = None;
        let departs = |d: &Drain| {
            // Only a stop of the whole set takes the Node off the registry;
            // a roll keeps it.
            if let (Some((n, _)), Class::Stop | Class::AllDeparting) = (&nmos, d.class()) {
                n.delete();
            }
            let gate = if d.gated() { ", gated" } else { "" };
            let class = class_name(d.class());
            log(
                events::DEPARTURE_CLASS,
                &format!("departing: {class}{gate}"),
                json!({"class": class, "gated": d.gated()}),
            );
        };
        let (mut unready, mut told, mut unfinished) = (false, String::new(), None);
        let mut published: Option<Instant> = None;
        obs.health.start((8 * tau).max(1_000_000_000));
        // Once the lane was asked to stop, the arrival observer ends within
        // the same bound.
        while !lane_end.is_finished() || term.is_some() && control.runs(ARRIVALS) {
            // A revised record can move only an unstarted lane on the same
            // definitions. Even with enough build lead, a tick below the
            // takeover limit would reopen committed data. The replica
            // diverges if it cannot adopt the revision.
            if let (Some((r, _)), Some(on)) = (&replica, &handed)
                && let now = recorded(r.commands.get().observed())
                && now != *on
            {
                let mut candidate = replay_schedule;
                let to = move_start(
                    on.as_ref(),
                    now.as_ref(),
                    &start,
                    |i| r.first_tick(&mut candidate, math.now(), i),
                    past,
                    |at| start_tick(&math, rate, block, at),
                );
                if let Some(i) = to {
                    log(
                        events::OUTPUT_BUILT,
                        &format!("the lane handed over starts at tick {i}"),
                        json!({"tick": i, "first": i}),
                    );
                    handed = Some(now);
                } else {
                    log(
                        events::REPLICA_START_MOVED,
                        "the record moved after the lane started, to a start tick too soon \
                         to start at, or onto other definitions: diverged",
                        json!({"at": on.as_ref().map(|r| r.0), "moved_to": now.map(|r| r.0)}),
                    );
                    r.exchange.with(|c, _| c.diverge());
                    handed = None;
                }
            }
            if let Some((at, bound)) = term {
                if Instant::now().duration_since(at) > bound {
                    let joined = joined.load(Ordering::Acquire);
                    let released = lane_end.is_finished();
                    drained_out(execution, joined, released, bound, unfinished);
                }
                thread::sleep(POLL);
                continue;
            }
            if let Some(stopped) = control.stopped(replica.as_ref().map(|(r, _)| r)) {
                stop.store(true, Ordering::Release);
                let _ = lane_end.join();
                return threads.refused.get().cloned().unwrap_or(stopped);
            }
            if let (Some((d, signalled)), Some((r, _))) = (draining.as_mut(), &replica) {
                let (class, waited_out) = (d.class(), d.timed_out());
                let step = r.drain(d);
                // Counted as the wait ends: the process has T_drain left,
                // in which a scrape reads it.
                if d.timed_out() && !waited_out {
                    obs.gate_timed_out();
                }
                if d.class() != class {
                    departs(d);
                }
                let line = departure(&step, d.timed_out());
                if line != told {
                    log(
                        events::DEPARTURE_STEP,
                        &format!("departure: {line}"),
                        Value::Null,
                    );
                    told = line;
                }
                match step {
                    Step::HandOver => {}
                    Step::Wait { .. } | Step::Write { .. } => {
                        unready = true;
                        obs.health.drain();
                    }
                    Step::Leave(left) => {
                        obs.health.drain();
                        report_ready(false, false);
                        unfinished = left;
                        stop.store(true, Ordering::Release);
                        let now = Instant::now();
                        term = Some((now, release(r.departure.grace, *signalled, now)));
                        continue;
                    }
                }
                thread::sleep(POLL);
            } else if let Some(signal) = wait_signal(signals, POLL) {
                let signalled = Instant::now();
                log(
                    events::SIGNAL,
                    &format!("signal {signal}, draining"),
                    json!({"signal": signal}),
                );
                obs.set_lifecycle("draining");
                extensions.drain("signal", T_DRAIN);
                match &replica {
                    Some((r, _)) => {
                        let d = r.depart(|n| env::var(n).ok(), r.departure);
                        departs(&d);
                        draining = Some((d, signalled));
                    }
                    None => {
                        obs.health.drain();
                        report_ready(false, false);
                        // The last page, as the loop publishes no more.
                        let clock = ClockStatus::read(&math).ok();
                        let rt = (threads.strict, threads.require_fifo);
                        obs.publish_status(false, clock, steps.count(), rt);
                        stop.store(true, Ordering::Release);
                        term = Some((Instant::now(), T_DRAIN));
                    }
                }
                continue;
            }
            // Read before the reports, so that a tick reported by `now`
            // counts.
            let now = math.now();
            if let Some(m) = &monitors {
                m.follow(logged.get().observed());
            }
            while let Some(report) = reports.pop() {
                if let (
                    Some(c),
                    Report::Tick {
                        tick,
                        fate: Fate::Committed,
                        ..
                    },
                ) = (&committed, report)
                {
                    unhashed.queue(c, tick);
                }
                logged
                    .on_air()
                    .report(&schedule, &report, replica.is_none());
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
                ) = (&mut reported, report)
                {
                    let _ = r.push(tick);
                }
                if let Report::Foreign { output, .. } = report {
                    verified[output].foreign.store(true, Ordering::Release);
                }
                if let Report::Margin { input, margin } = report {
                    let name = &booking.inputs[input].name;
                    log(
                        events::INPUT_MARGIN,
                        &format!(
                            "input {name}: margin {} us at its flow's rate",
                            margin / 1000
                        ),
                        json!({"input": name, "margin_ns": margin}),
                    );
                }
                obs.report(&report);
                if let Some(m) = &monitors {
                    m.report(
                        &report,
                        &schedule,
                        || obs.input_filled(),
                        now,
                        clock_verified,
                    );
                }
                if let Some((event, line)) = settled.take(report, &booking.outputs) {
                    log(event, &line, Value::Null);
                }
            }
            if let Some(line) = unhashed.line(Instant::now()) {
                log(events::VERIFIER_BEHIND, &line, Value::Null);
            }
            if let Some(n) = late.as_ref().map(|l| l.load(Ordering::Relaxed))
                && n > told_late
            {
                log(
                    events::REPLICA_COMMITTED_LATE,
                    &format!(
                        "{n} ticks committed on the contact core after the lane withheld them"
                    ),
                    json!({"ticks": n}),
                );
                told_late = n;
            }
            let stepped = steps.count();
            if stepped > told_steps {
                log(
                    events::CLOCK_STEPPED,
                    &format!("the clock stepped, {stepped} steps so far"),
                    json!({"steps": stepped}),
                );
                told_steps = stepped;
            }
            while let Some((input, absent)) = reports.refused() {
                let name = &booking.inputs[input].name;
                log(
                    events::INPUT_UNOPENED,
                    &format!("input {name}: {}", not_opened(&absent)),
                    json!({"input": name}),
                );
            }
            // The lane moved it, past no overflow, and a report saying so
            // may be dropped.
            let _ = schedule.set_margin(margin_in_force.load(Ordering::Acquire));
            let timing = (
                schedule.timing(),
                replica
                    .as_ref()
                    .map(|(r, _)| r.exchange.with(|c, at| c.timing(at))),
            );
            if in_force != Some(timing) {
                // A replica's margin is the replicated one in force.
                let m = timing.1.map_or(timing.0.margin, |t| t.m);
                obs.timing_changed(commit_edge(&schedule, m, math.now()));
            }
            in_force = Some(timing);
            let mut verified = true;
            let mut applying = false;
            let mut voters = Vec::new();
            let mut engines = Vec::new();
            let mut configuration = Value::Null;
            if let Some((r, _)) = &replica {
                r.read_inputs(read_inputs);
                let withdrawn = r.exchange.with(|c, _| c.withdrawn().is_some());
                if withdrawn != was_withdrawn {
                    let msg = if withdrawn { "withdrawn" } else { "resumed" };
                    log(
                        events::REPLICA_WITHDRAWAL,
                        msg,
                        json!({"withdrawn": withdrawn}),
                    );
                    was_withdrawn = withdrawn;
                }
                let m = r.raft.metrics().borrow().clone();
                let config = m.membership_config.membership();
                voters = config.voter_ids().collect::<Vec<_>>();
                engines = (config.nodes())
                    .filter(|(id, n)| n.slot != mfdk_replica::witness::SLOT && voters.contains(id))
                    .map(|(id, n)| (*id, n.slot.clone()))
                    .collect();
                let halves = config
                    .get_joint_config()
                    .iter()
                    .map(|half| half.iter().map(|id| id.to_string()).collect::<Vec<_>>());
                let learners = config.learner_ids().map(|id| id.to_string());
                configuration = json!({
                    "halves": halves.collect::<Vec<_>>(),
                    "learners": learners.collect::<Vec<_>>(),
                    "committed": m.last_applied >= *m.membership_config.log_id(),
                });
                let sample = r.exchange.with(|c, at| obs::ReplicaSample {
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
                        let offset = ClockStatus::read(&math).map_or(0, |c| c.kernel_tai_offset_s);
                        (cause.as_str(), at as f64 / 1e9 - f64::from(offset))
                    }),
                    raise_refused: r.raise_refused.load(Ordering::Relaxed),
                    raise_capped: r.raise_capped.load(Ordering::Relaxed),
                });
                verified = sample.verified;
                applying = (r.exchange).with(|c, _| c.behind(m.last_applied));
                obs.replica(sample);
                let mut nodes = config.nodes();
                let witness = nodes.find(|(_, n)| n.slot == mfdk_replica::witness::SLOT);
                obs.contact(&r.exchange, witness.map(|(id, _)| *id));
                obs.store(&r.store);
                obs.membership(configuration.clone());
            }
            clock_verified = replica.as_ref().map(|_| verified);
            if let Some(m) = &monitors {
                m.turn(schedule.tick_ns(), now, clock_verified);
                if let Some((r, _)) = &replica {
                    m.share(now, &engines, |own| {
                        r.exchange.with(|c, at| {
                            c.set_ports(own);
                            (c.me(), c.port_records(at))
                        })
                    });
                }
            }
            let clock = ClockStatus::read(&math).ok();
            obs.sample(obs::Sample {
                steps: stepped,
                dropped: reports.dropped(),
                unlocked: reports.unlocked(),
                leaked: reports.leaked(),
                kernel_tai: clock.map(|c| c.kernel_tai_offset_s),
            });
            let keyed = (replica.as_ref()).map_or(0, |(r, _)| r.keyed.load(Ordering::Acquire));
            // Its connections name the domain, so a port serves none before
            // the domain's id is read.
            let connects = (nmos.as_ref()).is_none_or(|(n, _)| n.domain_read());
            let able = !unready && connects && threads.fifo();
            let standing = settled.standing(&schedule, keyed, able, now);
            // A built lane starts once every output wrote its first tick,
            // or withheld it for the replica's key alone.
            if building && standing.started {
                building = false;
                obs.hold_start(None);
            }
            let is_ready = standing.ready;
            let (majority, booked) = (replica.as_ref()).map_or((true, true), |(r, _)| {
                r.exchange
                    .with(|c, at| (c.majority_contact(at), c.booked_majority(at)))
            });
            // The start check holds the readiness the probe and the peers
            // see, not the lane: it commits on.
            let free = is_ready && !start_bound(replica.as_ref(), &mut bound, is_ready, obs);
            let probed = probed(&mut probe, free, majority, booked, now);
            // Published before a change is logged: /readyz, unready while
            // draining, answers as the last readiness line says.
            obs.health.set_ready(probed);
            report_ready(obs.health.ready(), free);
            let current = obs.lifecycle();
            let member = current == Some("restart_wait")
                && replica
                    .as_ref()
                    .is_some_and(|(r, _)| r.exchange.with(|c, _| c.member(r.id)));
            obs.set_lifecycle(lane_lifecycle(
                current,
                member,
                is_ready,
                was_withdrawn,
                verified,
                applying,
            ));
            if published.is_none_or(|at| at.elapsed() >= PUBLISH) {
                published = Some(Instant::now());
                let rt = (threads.strict, threads.require_fifo);
                floor_sources(replica.as_ref().map(|(r, _)| r), &singleton_default);
                for (i, spec) in (0..).zip(&inputs) {
                    let command = routes::command("receiver", &spec.name);
                    let route = routes::route_at(logged.get().observed(), &command, now);
                    let flow = route.map_or_else(|| Some(spec.flow.clone()), |r| r.flow);
                    let def = definition(replica.as_ref().map(|(r, _)| r), i, now);
                    let offset = content_offset(spec, def.as_deref(), (rate, block));
                    let reads = flow.map(|flow| (flow, domain_id.clone()));
                    obs.input_reads(usize::from(i), reads, offset);
                }
                obs.publish_status(obs.health.ready(), clock, stepped, rt);
                let outputs: Vec<Value> = (0..)
                    .zip(&booking.outputs)
                    .map(|(i, o)| {
                        let command = routes::command("sender", &o.name);
                        let on = routes::written_at(logged.get().observed(), &command, now);
                        obs.output_off(i, !on);
                        json!({"name": o.name, "newestWritten": settled.newest.filter(|_| on),
                               "atClock": standing.at_clock, "disabled": !on})
                    })
                    .collect();
                obs.health
                    .publish("/delivering", json!({ "outputs": outputs }));
                if let Some((r, _)) = &replica {
                    let set = r.exchange.with(|c, at| {
                        voters
                            .iter()
                            .map(|&id| {
                                let heard = c.heard(id).map(|(sent, own)| {
                                    json!({
                                        "agoNs": at.saturating_sub(sent),
                                        "role": format!("{:?}", own.role).to_lowercase(),
                                        "ready": own.ready,
                                        "withdrawn": own.withdrawn.is_some(),
                                        "clockVerified": own.clock_verified,
                                        "diverged": own.diverged,
                                    })
                                });
                                json!({
                                    "id": id.to_string(),
                                    "self": id == r.id,
                                    "direct": c.in_contact(id, at),
                                    "clockOut": c.clock_out(id),
                                    "heard": heard,
                                })
                            })
                            .collect::<Vec<_>>()
                    });
                    let ready = obs.health.ready();
                    obs.health.publish(
                        "/replicas",
                        json!({
                            "ready": ready,
                            "voters": set,
                            "configuration": configuration,
                            "unheard": r.exchange.unheard(),
                        }),
                    );
                }
            }
        }
        let ended = lane_end
            .join()
            .unwrap_or_else(|_| Exit::error("the lane's release panicked"));
        match unfinished {
            Some(left) if ended.code == CLEAN => Exit::new(CLEAN, left.message()),
            _ => ended,
        }
    });
    if let Some((r, _)) = replica {
        r.stop();
    }
    Ok(with_extensions(ended, extensions.stop()))
}

/// The process's exit once the lane `ended` and its extensions stopped: a
/// failure of theirs only where the lane's end names none.
fn with_extensions(ended: Exit, extensions: Result<(), Exit>) -> Exit {
    match extensions {
        Err(e) if ended.code == CLEAN => e,
        _ => ended,
    }
}

/// The arrival observer until `stop`. It measures how late each input
/// becomes readable, for each input's commit window and, on a replica,
/// for the margin the replica reports it needs; a replica also reports
/// each flow's digest and history and which inputs it reads; on any
/// process it keeps what it sees of its inputs in `seen`.
#[allow(clippy::too_many_arguments)]
fn observe(
    libmxl: &Libmxl,
    path: &std::path::Path,
    watched: &[InputSpec],
    (rate, block, tau): (Rate, u64, u64),
    (replica, logged): (Option<&replica::Replica>, &replica::Live),
    obs: &obs::Obs,
    seen: &std::sync::Mutex<Vec<arrivals::Seen>>,
    stop: &AtomicBool,
) {
    let names: Vec<String> = (watched.iter())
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
        libmxl,
        path,
        (watched, routes),
        (rate, block),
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

/// A replica's control threads, each running until the stop: one that
/// ends before it stops the replica, as `the <name> thread ended`.
/// Dropped, it sets the stop and joins them, so none outlives a start that
/// failed, the scope raises no panic of theirs again and the process keeps
/// its exit code.
struct Control<'s> {
    stop: &'s AtomicBool,
    threads: Vec<(&'static str, thread::ScopedJoinHandle<'s, ()>)>,
}

impl<'s> Control<'s> {
    fn new(stop: &'s AtomicBool) -> Control<'s> {
        let threads = Vec::new();
        Control { stop, threads }
    }

    /// Runs `body` on a thread named `name`.
    fn spawn<'e>(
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
    fn runs(&self, name: &str) -> bool {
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
    fn stopped(&mut self, replica: Option<&replica::Replica>) -> Option<Exit> {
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

/// A departure's class as its line on stderr names it.
fn role_name(state: openraft::ServerState) -> &'static str {
    use openraft::ServerState;
    match state {
        ServerState::Leader => "leader",
        ServerState::Follower => "follower",
        ServerState::Candidate => "candidate",
        ServerState::Learner => "learner",
        ServerState::Shutdown => "shutdown",
    }
}

/// With NMOS IS-04 on, its configuration with the function's ports, whose
/// member flows include the raise allowance `raise` and were built from the
/// timing `base`, and the documents the Node API answers, which it serves
/// from here on. With IS-12 on, `monitoring` monitors them; `inputs` are
/// the lane's.
fn nmos_node<F: mfdk_describe::describe::Component>(
    instance: &start::Booking<F>,
    outputs: &[(String, mfdk_mxl::flow::FlowDef)],
    (raise, base): (u64, mfdk_replica::contact::Timing),
    rate: (Rate, u64),
    (replica, path, floor): (
        Option<&replica::Replica>,
        Option<replica::api::Path>,
        replica::InputFloor,
    ),
    link: Option<(replica::Live, Option<replica::api::Is12Submit>)>,
    (monitoring, inputs): (Option<mxl_sys::monitoring::LibmxlMonitoring>, &[InputSpec]),
) -> Result<Option<(nmos::Nmos, Arc<nmos::Served>)>, Exit> {
    let started = mfdk_replica::exchange::tai_now();
    let Some(mut n) = nmos::Nmos::from_env(&instance.descriptor, |v| env::var(v).ok(), started)?
    else {
        return Ok(None);
    };
    (n.raise, n.base) = (raise, base);
    let ports = &instance.descriptor["components"][0];
    for b in &instance.outputs {
        let flow = outputs.iter().find(|(name, _)| *name == b.name);
        if let (Some(o), "sender") = (
            flow,
            ports["outputs"][b.entry]["nmos"].as_str().unwrap_or(""),
        ) {
            n.senders.push(mfdk_nmos::Sender {
                name: b.name.clone(),
                flow: o.1.clone(),
                subscription: Default::default(),
            });
        }
    }
    for b in &instance.inputs {
        let port = &ports["inputs"][b.entry];
        if port["nmos"] == "receiver" {
            let key = port["name"].as_str().unwrap_or_default();
            let offset = instance.timing["inputs"][key]["offset"]
                .as_u64()
                .unwrap_or(0);
            let mut receiver = nmos::receiver(&b.name, port, instance.plan.entry(key).as_ref())
                .ok_or_else(|| {
                    Exit::refused(format!(
                        "invalid receiver constraints or group for {}",
                        b.name
                    ))
                })?;
            receiver.read_lateness_ns = base.m as i64 - ahead_ns(&instance.timing) as i64;
            receiver.offset = offset;
            n.receivers.push(receiver);
        }
    }
    if let Some(series) = obs::get().and_then(|o| o.nmos.clone()) {
        n.series = series;
    }
    let connection = path
        .filter(|_| instance.descriptor["nmos"]["is05"] == true)
        .map(|path| {
            let (ports, caps) = connection_ports(&n, instance);
            let published = (n.senders.first()).and_then(|s| Some(s.flow.lateness?.0));
            let ceiling = nmos::Ceiling {
                base,
                raise,
                published: published.unwrap_or_default(),
                floor,
            };
            let inputs = (instance.inputs.iter())
                .map(|b| routes::command("receiver", &b.name))
                .collect();
            let mut connect = nmos::Connect::new(
                path,
                instance.domain.clone(),
                caps,
                inputs,
                rate,
                ceiling,
                ports,
            );
            connect.series = n.series.clone();
            Arc::new(connect)
        });
    n.connection = connection.clone();
    let connection = connection.map(|c| mfdk_nmos::connection::routes(c.ports.clone(), c));
    let d = &instance.descriptor;
    let mut upgrade = None;
    if let (Some(monitoring), Some((commands, submit))) = (monitoring, link) {
        let receivers: Vec<_> = n.receivers.iter().map(|r| r.name.clone()).collect();
        let senders: Vec<_> = n.senders.iter().map(|s| s.name.clone()).collect();
        let workers: Vec<String> =
            serde_json::from_value(d["nmos"]["workers"].clone()).unwrap_or_default();
        let revision = d["function"]["computeVersion"].to_string();
        let function = (
            d["function"]["name"].as_str().unwrap_or_default(),
            &*revision,
        );
        let ports = (&receivers[..], &senders[..]);
        let device = mfdk_nmos::device::Device::new(&n.ids, &n.label, function, ports, &workers);
        let device = Arc::new(device);
        let series = |port: &str, sender| {
            let o = obs::get();
            o.map_or_else(Default::default, |o| {
                monitor::series(&o.registry, port, sender)
            })
        };
        let position = |b: &[Booked], name: &str| b.iter().position(|b| b.name == name);
        let receivers = receivers.iter().filter_map(|name| {
            let index = position(&instance.inputs, name)?;
            Some(monitor::Monitored {
                name: name.clone(),
                sender: false,
                index,
                samples: inputs.get(index)?.format == Format::Audio,
                flow: Some(instance.inputs[index].id.clone()).filter(|id| !id.is_empty()),
                command: routes::command("receiver", name),
                series: series(name, false),
            })
        });
        let senders = n.senders.iter().filter_map(|s| {
            Some(monitor::Monitored {
                name: s.name.clone(),
                sender: true,
                index: position(&instance.outputs, &s.name)?,
                samples: matches!(s.flow.essence, Essence::Audio { .. }),
                flow: Some(s.flow.id.clone()),
                command: routes::command("sender", &s.name),
                series: series(&s.name, true),
            })
        });
        let ports = receivers.chain(senders).collect();
        let domain = instance.domain.clone();
        let monitors = monitor::Monitors::new(monitoring, ports, domain, replica.is_none());
        let monitors = Arc::new(monitors.map_err(Exit::refused)?);
        let link = is12::Link {
            device: device.clone(),
            commands,
            submit,
            monitors: monitors.clone(),
        };
        n.monitors = Some(monitors);
        let take = mfdk_nmos::device::upgrade(device.clone(), Arc::new(link));
        upgrade = Some(Arc::new(take) as Arc<mfdk_obs::ops::Upgrade>);
        n.device = Some(device);
    }
    let served = Arc::new(Mutex::new(n.resources(replica)));
    let listen = env::var("MFDK_NMOS_LISTEN").unwrap_or_else(|_| format!("0.0.0.0:{}", nmos::PORT));
    nmos::listen(&listen, Arc::clone(&served), connection, upgrade)?;
    Ok(Some((n, served)))
}

/// The IS-05 commands of the instance's NMOS ports, none while IS-04 is
/// off for want of an instance name.
fn is05_commands<F: mfdk_describe::describe::Component>(
    booking: &start::Booking<F>,
) -> Vec<String> {
    fn ports(b: &[Booked]) -> Vec<(&str, usize)> {
        b.iter().map(|b| (b.name.as_str(), b.entry)).collect()
    }
    if env::var("MFDK_NMOS_INSTANCE").is_ok_and(|v| !v.is_empty()) {
        let (outputs, inputs) = (ports(&booking.outputs), ports(&booking.inputs));
        return nmos::is05_commands(&booking.descriptor, outputs.into_iter(), inputs.into_iter());
    }
    Vec::new()
}

/// The IS-05 ports of `n`, each with the flow configured for it, and
/// each receiver's caps, by its IS-05 command.
type Caps = std::collections::BTreeMap<String, mfdk_nmos::caps::Constraints>;
fn connection_ports<F: mfdk_describe::describe::Component>(
    n: &nmos::Nmos,
    instance: &start::Booking<F>,
) -> (Vec<mfdk_nmos::connection::Port>, Caps) {
    use mfdk_nmos::connection::{Port, Role};
    let flow = |b: &[Booked], name: &str| {
        let id = b.iter().find(|b| b.name == name).map(|b| b.id.clone());
        id.filter(|id| !id.is_empty())
    };
    use routes::command;
    let senders = n.senders.iter().map(|s| Port {
        role: Role::Sender,
        id: n.ids.id(&["sender", "mxl", &s.name]),
        command: command("sender", &s.name),
        flow: flow(&instance.outputs, &s.name),
    });
    let receivers = n.receivers.iter().map(|r| Port {
        role: Role::Receiver,
        id: n.ids.id(&["receiver", "mxl", &r.name]),
        command: command("receiver", &r.name),
        flow: flow(&instance.inputs, &r.name),
    });
    let caps = n
        .receivers
        .iter()
        .map(|r| (command("receiver", &r.name), r.caps.clone()));
    (senders.chain(receivers).collect(), caps.collect())
}

fn class_name(class: Class) -> &'static str {
    match class {
        Class::Roll => "roll",
        Class::Eviction => "eviction",
        Class::ScaleIn => "scale-in",
        Class::Stop => "stop",
        Class::AllDeparting => "all departing",
        Class::Unknown => "unknown",
        Class::Resync => "resync",
    }
}

/// The line a departure's step writes to stderr as it changes;
/// `timed_out` is `departure_gate_timeout`.
fn departure(step: &Step, timed_out: bool) -> String {
    let timeout = if timed_out {
        ", departure_gate_timeout"
    } else {
        ""
    };
    match step {
        Step::HandOver => format!("handing the leadership over{timeout}"),
        Step::Wait { gated: true } => "waiting at the gate".into(),
        Step::Wait { gated: false } => format!("waiting for its Departure{timeout}"),
        Step::Write { until } => format!("its Departure committed, writing until {until}"),
        Step::Leave(None) => "leaving".into(),
        Step::Leave(Some(left)) => format!("leaving, {left} unfinished"),
    }
}

/// What the API's view of `booking` holds beside the state: the values
/// of its key- and breaking-class parameters, and its ports, each input
/// with the fill it declares or null.
fn fixed<F: mfdk_describe::describe::Component>(
    booking: &start::Booking<F>,
) -> replica::api::Fixed {
    let d = &booking.descriptor;
    let class = |name: &str| d["parameters"][name]["change"].as_str();
    let config = booking.values.as_object().map(|values| {
        values
            .iter()
            .filter(|(name, _)| matches!(class(name), Some("key" | "breaking")))
            .map(|(name, v)| (name.clone(), v.clone()))
            .collect::<serde_json::Map<_, _>>()
    });
    let component = &d["components"][0];
    let fill = |b: &Booked| component["inputs"][b.entry]["fill"]["default"].clone();
    replica::api::Fixed {
        config: config.map_or(Value::Null, Value::Object),
        inputs: booking
            .inputs
            .iter()
            .map(|b| (b.name.clone(), fill(b)))
            .collect(),
        outputs: booking.outputs.iter().map(|b| b.name.clone()).collect(),
    }
}

/// The length of a tick of `block` indices at `rate`, in ns.
pub(crate) fn tick_ns(rate: Rate, block: u64) -> u64 {
    let ns = u128::from(block) * 1_000_000_000 * u128::from(rate.denominator().unsigned_abs());
    u64::try_from(ns / u128::from(rate.numerator().unsigned_abs().max(1))).unwrap_or(u64::MAX)
}

/// Refuses a redundant booking of an `unbounded` component as `mfdk check`
/// does: one whose domain is above depth 1, where a donor's copy would
/// wait for a tick to settle before the next one computes, which comes
/// at the earliest at the next one's due; and one whose compute at the
/// booked block exceeds half its tick ([`within_half_tick`]), `declared`
/// being `computeUs` and the largest block: a joiner replays the log at
/// twice real time or more on a thread that is not RT. A singleton is
/// never refused for either.
fn redundant_unbounded(
    descriptor: &Value,
    replica: Option<&start::Replica>,
    (rate, block, depth): (Rate, u64, u8),
    declared: (u32, u64),
) -> Result<(), Exit> {
    let unbounded = descriptor["components"][0]["state"]["class"] == "unbounded";
    if replica.is_none() || !unbounded {
        return Ok(());
    }
    if depth > 1 {
        return Err(Exit::refused(format!(
            "depth_exceeds_one: an unbounded component in lockstep or 2 + W runs at depth 1, \
             not {depth}"
        )));
    }
    let (compute_us, block_max) = declared;
    let rational = Rational::new(rate.numerator(), rate.denominator());
    if within_half_tick(compute_us, block_max, rational, block) != Some(true) {
        return Err(Exit::refused(format!(
            "compute_exceeds_half_tick: {compute_us} us at block {block_max} exceeds half \
             the tick at block {block} and rate {}/{}",
            rate.numerator(),
            rate.denominator()
        )));
    }
    Ok(())
}

/// Refuses a redundant start whose compute leaves no time to decide a tick
/// in, as `mfdk check` does ([`hold_refusal`]). A singleton decides none.
fn redundant_hold(
    descriptor: &Value,
    replica: Option<&start::Replica>,
    clock: &ClockDomain,
) -> Result<(), Exit> {
    let outputs = descriptor["components"][0]["outputs"].as_array();
    let continuous = outputs.is_some_and(|o| o.iter().any(audio_output));
    let rate = Rational::new(clock.rate.numerator(), clock.rate.denominator());
    let refusal = || {
        hold_refusal(
            clock.compute_us,
            clock.block_max,
            clock.depth,
            continuous,
            rate,
            clock.block,
        )
    };
    replica
        .and_then(|_| refusal())
        .map_or(Ok(()), |why| Err(Exit::refused(why)))
}

/// The fill a port's descriptor entry declares as its default; a
/// constant fill takes its content from `constant`.
fn fill(entry: &Value, constant: impl FnOnce() -> Vec<u8>) -> (Fill, Vec<u8>) {
    match entry["fill"]["default"].as_str() {
        Some("black") => (Fill::Black, Vec::new()),
        Some("silence") => (Fill::Silence, Vec::new()),
        Some("empty") => (Fill::Empty, Vec::new()),
        Some("repeat") => (Fill::Repeat, Vec::new()),
        Some("constant") => (Fill::Constant, constant()),
        _ => (Fill::None, Vec::new()),
    }
}

/// Each direction has its own set, filled as the expanded ports are read.
fn port_hint(
    port: &Value,
    name: &str,
    hints: &mut std::collections::BTreeSet<String>,
) -> Result<String, Exit> {
    let hint = mfdk_nmos::caps::hint(port, name)
        .ok_or_else(|| Exit::refused(format!("invalid group for {name}")))?;
    if !port["nmos"].is_null() && !hints.insert(hint.clone()) {
        return Err(Exit::refused(format!(
            "duplicate {} group hint {hint}",
            port["nmos"]
        )));
    }
    Ok(hint)
}

/// The output specs of a booking: each booked output's flow, a family
/// member's from its family's entry, the member of engine slot `slot` or
/// that of a singleton, which no merge reads, its geometry resolved from
/// the booking's config, or for a geometry that follows an input from the
/// definition and frame cap `committed` gives for it; `constant` gives a
/// constant fill's content.
fn outputs<'c>(
    descriptor: &Value,
    values: &Value,
    booked: &[Booked],
    slot: Option<u32>,
    rate: Rate,
    constant: impl Fn(Port<'_>) -> Vec<u8>,
    committed: impl Fn(&str) -> Option<(&'c str, (u32, u32))>,
) -> Result<Vec<OutputSpec>, Exit> {
    let function = descriptor["function"]["name"].as_str().unwrap_or_default();
    let declared = &descriptor["components"][0]["outputs"];
    let mut hints = std::collections::BTreeSet::new();
    let mut specs = Vec::new();
    for Booked { name, id, entry } in booked {
        let out = &declared[entry];
        let refused = |why: String| Exit::refused(format!("output {name}: {why}"));
        let bytes = |k: &str| out[k].as_u64().and_then(|n| u16::try_from(n).ok());
        let max_bytes = out["maxBytes"].as_u64().and_then(|n| u32::try_from(n).ok());
        let format = out["format"].as_str().unwrap_or_default();
        let followed = |out: &Value| out["geometry"]["follow"].as_str().and_then(&committed);
        let (essence, events) = match out["kind"].as_str() {
            Some("data") => (
                Essence::Data {
                    max_bytes: max_bytes.unwrap_or(4096),
                },
                None,
            ),
            Some("event") => (
                Essence::Data {
                    max_bytes: max_bytes.unwrap_or(4096),
                },
                Some((
                    bytes("capacity").unwrap_or(0),
                    bytes("maxEventBytes").unwrap_or(0),
                )),
            ),
            _ => (
                geometry(&out["geometry"], format, values, followed(out)).map_err(|e| {
                    refused(match e {
                        Unresolved::Config { field } => format!("geometry: no valid {field}"),
                        Unresolved::Follow(m) => format!("geometry: {m}"),
                    })
                })?,
                None,
            ),
        };
        check_scan(&essence, rate).map_err(|m| refused(format!("geometry: {m}")))?;
        let (fill, constant) = fill(out, || constant(Port::Output(name)));
        specs.push(OutputSpec {
            name: name.clone(),
            def: FlowDef {
                id: slot.map_or_else(|| id.clone(), |slot| member_flow_id(id, slot)),
                label: format!("{function} {name}"),
                group_hint: port_hint(out, name, &mut hints)?,
                lateness: None,
                its_shift: Vec::new(),
                ordered_merge: slot.is_some() && descriptor::preference(out) == "Ordered",
                rate,
                essence,
            },
            fill,
            constant,
            events,
        });
    }
    Ok(specs)
}

/// Why the opener did not open an input's flow, for the log.
fn not_opened(absent: &Absent) -> String {
    match absent {
        Absent::NotFound => "its flow is gone".into(),
        Absent::Replaced => "its flow was created again".into(),
        Absent::Mismatch(m) => format!("its flow is not opened: {m}"),
        Absent::Mxl { call, status } => format!("its flow is not opened: {call}: status {status}"),
    }
}

/// The input specs of a booking: each booked input's flow, a family
/// member's from its family's entry, read at the domain's `rate`; the lane
/// reads a continuous input at its flow's sample rate, taken each time it
/// opens the flow. Its caps are the entry's, or `planned` for one declared
/// `caps_from_plan`, and its content offset and margin floor the booked
/// `timing.inputs.<entry>` keys, defaulting to the declared ones;
/// `constant` gives a constant fill's content. A silence fill needs the
/// caps' channel count, the channels it hands `process`.
fn inputs(
    descriptor: &Value,
    timing: &Value,
    booked: &[Booked],
    rate: Rate,
    planned: impl Fn(&str) -> Option<Value>,
    constant: impl Fn(Port<'_>) -> Vec<u8>,
) -> Result<Vec<InputSpec>, Exit> {
    let declared = &descriptor["components"][0]["inputs"];
    let mut hints = std::collections::BTreeSet::new();
    booked
        .iter()
        .map(|Booked { name, id, entry }| {
            let input = &declared[entry];
            if input["nmos"] == "receiver" {
                port_hint(input, name, &mut hints)?;
            }
            let keys = &timing["inputs"][input["name"].as_str().unwrap_or_default()];
            let caps = match &input["caps"] {
                Value::String(_) => planned(input["name"].as_str().unwrap_or_default()),
                caps => Some(caps.clone()),
            }
            .unwrap_or_default();
            let count = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok());
            let kind = input["kind"].as_str().unwrap_or_default();
            let format = match kind {
                "video" => Format::Video,
                "audio" => Format::Audio,
                _ => Format::Data,
            };
            let (fill, constant) = fill(input, || constant(Port::Input(name)));
            let channels = count(&caps["channels"]).map_or(0, |c| c as usize);
            if fill == Fill::Silence && channels == 0 {
                return Err(Exit::refused(format!(
                    "input {name}: a silence fill without a channel count in its caps"
                )));
            }
            Ok(InputSpec {
                name: name.clone(),
                flow: id.clone(),
                format,
                events: kind == "event",
                rate,
                offset: keys["offset"].as_u64().unwrap_or(0),
                floor: keys["floorMs"]
                    .as_u64()
                    .map(|ms| ms.saturating_mul(1_000_000)),
                fill,
                constant,
                channels,
                formats: (caps["formats"].as_array().into_iter().flatten())
                    .filter_map(|f| f.as_str().map(str::to_owned))
                    .collect(),
                frame: count(&caps["frame"]["width"]).zip(count(&caps["frame"]["height"])),
            })
        })
        .collect()
}

/// The first start's wait: how long a first read waits for the inputs'
/// flows, and a followed input holds readiness.
const INPUTS_WAIT: Duration = Duration::from_secs(120);

/// The starting margin: the largest floor of the inputs at clock guard `g`
/// ([`replica::input_floor`]), each from its flow's definition as `read`
/// gives it, and the names of the inputs on the default floor. While some
/// are not there, `wait` waits with their names and returns false once the
/// wait is over; a followed input still absent then takes no floor, as the
/// lane waits for it, and any other the default floor, its configured one
/// or `max(2 periods, 12 ms)`.
fn starting_margin(
    inputs: &[InputSpec],
    followed: &[u16],
    (rate, block, g): (Rate, u64, u64),
    read: impl Fn(&str) -> Option<String>,
    mut wait: impl FnMut(&[&str]) -> bool,
) -> (u64, Vec<String>) {
    loop {
        let defs: Vec<Option<String>> = inputs.iter().map(|spec| read(&spec.flow)).collect();
        let absent: Vec<&str> = (inputs.iter().zip(&defs))
            .filter(|(_, def)| def.is_none())
            .map(|(spec, _)| spec.name.as_str())
            .collect();
        if absent.is_empty() || !wait(&absent) {
            let floored = (0..)
                .zip(inputs.iter().zip(&defs))
                .filter(|(i, (_, def))| def.is_some() || !followed.contains(i));
            let m = (floored.clone())
                .map(|(_, (spec, def))| {
                    replica::input_floor(spec, def.as_deref(), (rate, block), g).m
                })
                .max()
                .unwrap_or(0);
            let default = floored.filter(|(_, (_, def))| def.is_none());
            return (m, default.map(|(_, (spec, _))| spec.name.clone()).collect());
        }
    }
}

/// The content offset of `spec` in seconds, `None` while the definition
/// `def` of a continuous input's flow, whose rate it counts in, is unknown.
fn content_offset(spec: &InputSpec, def: Option<&str>, tick: (Rate, u64)) -> Option<f64> {
    let rate = match spec.format.discrete() {
        true => spec.rate,
        false => mfdk_rt::lane::continuous_rate(def?, tick.0, tick.1).ok()?,
    };
    Some(spec.offset as f64 * rate.denominator() as f64 / rate.numerator() as f64)
}

/// An input's floor source: for one `absent` at the end of the set's
/// first read, `configured` where its floor is `configured`, else
/// `default`; for any other `flow` or `untagged` as the definition `def`
/// of the flow it reads carries the upstream's write lateness or not, and
/// none while no flow is known.
fn floor_source(absent: bool, configured: bool, def: Option<&str>) -> Option<&'static str> {
    match (absent, def.map(lateness)) {
        (true, _) if configured => Some("configured"),
        (true, _) => Some("default"),
        (false, Some(Some(_))) => Some("flow"),
        (false, Some(None)) => Some("untagged"),
        (false, None) => None,
    }
}

/// The margin a replica's contact core holds until its log gives the
/// set's: the largest margin its inputs need ([`InputSpec::margin`]), a
/// discrete input at the domain's rate and a continuous one at the rate
/// `flow_rate` gives its flow, there at start; 0 without inputs.
fn margin(inputs: &[InputSpec], flow_rate: impl Fn(&str) -> Option<Rate>) -> u64 {
    inputs
        .iter()
        .filter_map(|spec| {
            let rate = if spec.format.discrete() {
                Some(spec.rate)
            } else {
                flow_rate(&spec.flow)
            };
            rate.map(|rate| spec.margin(rate))
        })
        .max()
        .unwrap_or(0)
}

/// A process's `/readyz`: ready once it was ready and, a replica, in
/// contact with a majority of the booked voters, and from then on until it
/// was unhealthy, not ready or, a replica, out of majority contact, for
/// T_unready.
fn probed(probe: &mut Readiness, ready: bool, majority: bool, booked: bool, now: u64) -> bool {
    probe.observe(ready && booked, ready && majority, now)
}

fn lane_lifecycle(
    current: Option<&str>,
    member: bool,
    ready: bool,
    withdrawn: bool,
    verified: bool,
    applying: bool,
) -> &'static str {
    match current {
        Some("draining") => "draining",
        Some("restart_wait") if !member => "restart_wait",
        _ if ready => "producing",
        _ if withdrawn => "fence_held",
        _ if !verified => "clock_unverified",
        _ if applying => "applying",
        _ => "starting",
    }
}

fn audio_output(out: &Value) -> bool {
    out["geometry"].get("channels").is_some()
}

fn output_timing(
    name: &str,
    rate: Rate,
    block: u64,
    declared: &[&Value],
    replicated: bool,
) -> Result<(Rate, Vec<bool>, Vec<Splice>), Exit> {
    let tick_rate = Rate::new(rate.numerator(), rate.denominator() * block as i64)
        .ok_or_else(|| Exit::refused(format!("domain {name}: no tick rate at block {block}")))?;
    let discrete: Vec<bool> = declared.iter().map(|out| !audio_output(out)).collect();
    // An audio output switches keys on a page boundary, a grain output at
    // every tick: the fence decides each tick by them, and the leader
    // names a baseline by them.
    // A tick commits on every output or on none, so all switch where the
    // output with the fewest switch points does: a page boundary is a
    // grain's start too.
    let mut splices: Vec<Splice> = (0..)
        .zip(&discrete)
        .map(|(output, grain)| Splice::new(output, tick_rate, block, !grain))
        .collect();
    let ticks = splices.iter().map(|s| s.ticks).max().unwrap_or(1);
    splices.iter_mut().for_each(|s| s.ticks = ticks);
    // Of audio in blocks of `b` samples, from one switch point to the next.
    let spacing = |b: u64| tick_ns(rate, b * Splice::new(0, rate, b, true).ticks);
    if replicated && tick_ns(tick_rate, ticks) > SWITCH_MAX {
        let works = |b: &u64| spacing(*b) <= SWITCH_MAX;
        let below = (1..block).rev().find(works);
        let above = (block + 1..=block.next_multiple_of(PAGE)).find(works);
        let nearest: Vec<String> = (below.iter().chain(&above))
            .map(|b| format!("{b} samples, every {} ms", spacing(*b) / 1_000_000))
            .collect();
        return Err(Exit::refused(format!(
            "domain {name}: a block of {block} samples lets a replica take the output over only \
             every {} ms, where one starts on a page of {PAGE}; at most {} ms. The nearest \
             sizes that do: {}",
            spacing(block) / 1_000_000,
            SWITCH_MAX / 1_000_000,
            nearest.join("; ")
        )));
    }
    Ok((tick_rate, discrete, splices))
}

fn verification_outputs(
    outputs: &[OutputSpec],
    ports: &[start::Booked],
    component: &Value,
) -> Vec<verifier::Output> {
    // What the verifier reads back of each member flow, the lane's order.
    outputs
        .iter()
        .zip(ports)
        .map(|(o, b)| verifier::Output {
            flow: o.def.id.clone(),
            hashed: Hashed::of(&o.def.essence, &component["outputs"][b.entry]),
            foreign: AtomicBool::new(false),
        })
        .collect()
}

impl ClockDomain {
    fn schedule<M: IndexMath>(
        &self,
        math: M,
        continuous: bool,
        profile: Profile,
        timing: Timing,
        raise: u64,
        ahead: u64,
    ) -> Result<Schedule<M>, Exit> {
        let ClockDomain {
            ref name,
            rate,
            block,
            depth,
            ..
        } = *self;
        let mut schedule = Schedule::new(math, rate, block, depth, continuous, profile, timing)
            .map_err(|e| {
                Exit::refused(match e {
                    ScheduleError::Shape => format!("domain {name}: no schedule at depth {depth}"),
                    ScheduleError::Overflow => {
                        format!("domain {name}: a tick of block {block} does not fit the timeline")
                    }
                })
            })?;
        schedule.allow_raise(raise);
        // A singleton writes ahead of the clock by the configured aheadMs, within
        // the declared maximum and fixed for its life; the start check refused
        // one for a replica.

        schedule
            .write_ahead(ahead)
            .map_err(|_| Exit::refused(format!("domain {name}: write-ahead past the timeline")))?;
        Ok(schedule)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn restart_wait_ends_on_membership_even_before_readiness() {
        let waiting = Some("restart_wait");
        assert_eq!(
            lane_lifecycle(waiting, false, true, false, true, true),
            "restart_wait"
        );
        assert_eq!(
            lane_lifecycle(waiting, true, false, false, true, false),
            "starting"
        );
        assert_eq!(
            lane_lifecycle(waiting, true, true, false, true, false),
            "producing"
        );
        assert_eq!(
            lane_lifecycle(Some("draining"), true, true, false, true, true),
            "draining"
        );
    }

    // A replica behind the newest commit it knows says so while it is
    // neither ready nor held back by its clock or a withdrawal.
    #[test]
    fn a_start_behind_the_log_is_applying() {
        let state = |ready, withdrawn, verified, applying| {
            lane_lifecycle(Some("starting"), true, ready, withdrawn, verified, applying)
        };
        assert_eq!(state(false, false, true, true), "applying");
        assert_eq!(state(false, false, true, false), "starting");
        assert_eq!(state(true, false, true, true), "producing");
        assert_eq!(state(false, true, true, true), "fence_held");
        assert_eq!(state(false, false, false, true), "clock_unverified");
    }

    #[test]
    fn a_revised_record_can_move_to_the_takeover_limit_but_no_earlier() {
        let on = (120, vec!["flow".to_owned()]);
        for ahead in [0, 20_000_000] {
            let mut schedule = singleton(1_000_000);
            schedule.write_ahead(ahead).unwrap();
            let fresh = schedule.first_tick(1_770_000_000, LEAD_NS);
            assert_eq!(fresh, Some(if ahead == 0 { 90 } else { 91 }));
            for (at, expected) in [(99, None), (100, Some(100))] {
                let start = mfdk_rt::start::Start::new(on.0);
                let now = (at, on.1.clone());
                assert_eq!(
                    move_start(
                        Some(&on),
                        Some(&now),
                        &start,
                        |i| select_first(None, &mut schedule, 1_770_000_000, i).ok(),
                        100,
                        |i| i
                    ),
                    expected
                );
                assert_eq!(start.first(), expected.unwrap_or(on.0));
                assert!(!start.started());
            }
        }
    }

    // A Restart's start lies past the booking's write-ahead, which the
    // resolved timing gives in ms: 5 s of it is past what a u32 of ns
    // holds, and the largest a u32 of ms allows still converts.
    #[test]
    fn the_booked_write_ahead_reaches_the_replica_in_ns() {
        assert_eq!(ahead_ns(&json!({"raiseMs": 1})), 0);
        assert_eq!(ahead_ns(&json!({"aheadMs": 0})), 0);
        assert_eq!(ahead_ns(&json!({"aheadMs": 40})), 40_000_000);
        assert_eq!(ahead_ns(&json!({"aheadMs": 5000})), 5_000_000_000);
        let most = u64::from(u32::MAX);
        assert_eq!(ahead_ns(&json!({"aheadMs": most})), most * 1_000_000);
    }

    use mfdk_replica::observe::{Floors, Requirement, derive};
    use mfdk_rt::halt::{HaltView, Halts};
    use mfdk_rt::ring::ring;
    use mfdk_time::Harness;
    use serde_json::json;

    // At 25/1 an engine requires a w of a whole tick. It enters up to the
    // compute and the least hold, 2.25 ms, short of the tick, so a tick that
    // computes within its hold still has time to be decided.
    #[test]
    fn a_raised_window_leaves_the_compute_and_the_least_hold() {
        const MS: u64 = 1_000_000;
        let tau = 40 * MS;
        let floor = Requirement {
            w: 8 * MS,
            g: 6 * MS,
            m: 0,
        };
        let raised = |compute| {
            let all = [(1, Requirement { w: tau, ..floor })];
            let from = derive(floor, tau, true);
            let seen = observer(tau, true, 1, 50 * MS, compute)(floor).observe(
                from,
                &all,
                Floors::default(),
                |_| true,
                0,
            );
            tau - seen.to.unwrap().w
        };
        assert_eq!(raised(0), 2_250_000);
        assert_eq!(raised(4 * MS), 6_250_000);
    }

    // A control thread that could not be started ends the start with the
    // others already running: dropped, the control plane stops them.
    #[test]
    fn a_dropped_control_plane_stops_its_threads() {
        let stop = AtomicBool::new(false);
        thread::scope(|s| {
            let mut control = Control::new(&stop);
            let stop = &stop;
            let (done, ended) = std::sync::mpsc::channel();
            control
                .spawn(s, "looping", move || {
                    let until = Instant::now() + Duration::from_secs(5);
                    while !stop.load(Ordering::Acquire) && Instant::now() < until {
                        thread::sleep(POLL);
                    }
                    done.send(stop.load(Ordering::Acquire)).unwrap();
                })
                .unwrap();
            drop(control);
            assert!(ended.recv().unwrap(), "joined without a stop");
        });
    }

    // The code that ended the lane outlives a stop hook that failed, which
    // names the exit of a clean end alone.
    #[test]
    fn a_failed_extension_stop_keeps_the_exit_of_the_lane() {
        let failed = || Err(Exit::error("extension a: stop"));
        let lane = Exit::new(FOREIGN_WRITER, "another writer");
        assert_eq!(with_extensions(lane, failed()).code, FOREIGN_WRITER);
        assert_eq!(with_extensions(Exit::clean(), failed()).code, 1);
        assert_eq!(with_extensions(Exit::clean(), Ok(())).code, CLEAN);
    }

    // A replica's /readyz turns ready only in contact with a majority of
    // the booked voters, and is held through T_unready once established: a
    // lost majority or a not ready turn shorter than that keeps it in the
    // Service, a longer one takes it out, and one healthy turn restarts
    // the count. A singleton's is its readiness as it stands.
    #[test]
    fn a_replicas_readiness_holds_through_t_unready() {
        let t = mfdk_replica::witness::T_UNREADY_NS;
        let mut p = Readiness::default();
        assert!(
            !probed(&mut p, false, true, true, 0),
            "not ready before its first ready"
        );
        assert!(!probed(&mut p, false, false, true, 1));
        assert!(
            !probed(&mut p, true, true, false, 2),
            "a group of one, short of a majority of the booked voters"
        );
        assert!(probed(&mut p, true, true, true, 2));
        assert!(probed(&mut p, true, true, false, 3), "established");
        assert!(probed(&mut p, true, false, true, 3), "majority lost at 3");
        assert!(probed(&mut p, false, false, true, 3 + t - 1));
        assert!(
            !probed(&mut p, true, false, true, 3 + t),
            "T_unready unhealthy"
        );
        assert!(probed(&mut p, true, true, true, 4 + t), "healthy again");
        assert!(
            probed(&mut p, false, true, true, 5 + t),
            "not ready at 5 + t"
        );
        assert!(!probed(&mut p, true, false, true, 5 + 2 * t));
    }

    fn singleton(compute: u64) -> Schedule<Harness> {
        let timing = Timing {
            margin: 0,
            hold: 0,
            window: 0,
            compute,
            jitter: 0,
        };
        let rate = Rate::new(50, 1).unwrap();
        Schedule::new(Harness, rate, 1, 1, false, Profile::Singleton, timing).unwrap()
    }

    #[test]
    fn a_singleton_waits_for_both_the_definition_and_the_build_lead() {
        const MS: u64 = 1_000_000;
        let rate = Rate::new(5, 1).unwrap();
        let timing = singleton(0).timing();
        let mut schedule =
            Schedule::new(Harness, rate, 1, 1, false, Profile::Singleton, timing).unwrap();
        let k = 10;
        let start = Harness.time_of(rate, k);
        let minimum = start_tick(&Harness, rate, 1, start + 10 * MS);
        assert_eq!(minimum, k + 1);
        // Tick k clears the lead but starts before the definition applies.
        let mut first = |now| select_first(None, &mut schedule, now, minimum).unwrap();
        assert_eq!(first(start + 20 * MS), k + 1);
        // With only 20 ms left in the next tick, the lead wins.
        assert_eq!(first(start + 380 * MS), k + 2);
    }

    // The release after a departure's Leave has MARGIN, cut short so it
    // ends a second before the grace: a departure that ran to its
    // bounds, 186 s at a 196 s grace, exits by 195 s, before the
    // kubelet's SIGKILL.
    #[test]
    fn a_departures_release_ends_before_the_grace() {
        let s = Duration::from_secs;
        let at = Instant::now();
        let grace = mfdk_replica::depart::grace(false);
        assert_eq!(release(grace, at, at + s(5)), s(10));
        assert_eq!(release(grace, at, at + s(186)), s(9));
        assert_eq!(release(grace, at, at + s(196)), Duration::ZERO);
    }

    // A release past its bound names the step of the departure a
    // deadline cut short before it, too, and once the lane released its
    // writers, the arrival observer.
    #[test]
    fn a_release_past_its_bound_names_the_unfinished_departure() {
        let s = Duration::from_secs;
        let m = drained_message("tick", true, false, s(9), Some(Unfinished::Write));
        let write = "the writes until A and the skew budget past it";
        assert_eq!(
            m,
            format!(
                "departure: {write} unfinished by its deadline; \
                 drain: the lane did not release its writers within 9s"
            )
        );
        let m = drained_message("tick", false, false, s(20), None);
        assert_eq!(m, "drain: the tick thread did not stop within 20s");
        let m = drained_message("tick", true, true, s(10), None);
        assert_eq!(m, "drain: the arrivals thread did not stop within 10s");
    }

    // A singleton is ready while the tick after its newest written one has
    // not passed its last instant: past it the lane fills that tick, and
    // the head falls more than a tick behind the clock.
    #[test]
    fn a_singleton_is_ready_within_one_tick_of_the_clock() {
        let s = singleton(1_000_000);
        let last = s.times(11).unwrap().withhold;
        assert!(!ready(&s, None, 0));
        assert!(ready(&s, Some(10), last));
        assert!(!ready(&s, Some(10), last + 1));
        assert!(ready(&s, Some(11), last + 1));
    }

    // The supervisor never waits on the verifier: a committed tick that
    // finds the queue full is dropped and counted, and the count is
    // logged at most once a second, so an overloaded verifier cannot
    // flood stderr every 10 ms loop.
    #[test]
    fn a_tick_the_verifier_has_no_room_for_is_counted_and_told_once_a_second() {
        let descriptor = json!({"function": {"name": "f", "computeVersion": 1}});
        let booking = obs::Booking {
            descriptor: &descriptor,
            profile: "lockstep",
            slot: 0,
            key: String::new(),
            config_hash: None,
            peers: vec![],
            inputs: vec![],
            outputs: vec!["out"],
            input_histogram: false,
            tick_ns: 20_000_000,
        };
        let obs = obs::start(&booking, Some("127.0.0.1:0")).unwrap();
        let (committed, ticks) = std::sync::mpsc::sync_channel(2);
        let mut unhashed = Unhashed::default();
        for tick in 0..5 {
            unhashed.queue(&committed, tick);
        }
        assert_eq!(ticks.try_iter().collect::<Vec<_>>(), [0, 1]);
        let at = Instant::now();
        let line = |n: u64| {
            Some(format!(
                "{n} committed ticks not hashed: the verifier fell behind"
            ))
        };
        assert_eq!(unhashed.line(at), line(3));
        let counted = "\nmfdk_replica_unhashed_ticks_total 3\n";
        assert!(obs.registry.render().contains(counted));
        for tick in 5..8 {
            unhashed.queue(&committed, tick);
        }
        assert_eq!(ticks.try_iter().collect::<Vec<_>>(), [5, 6]);
        assert_eq!(unhashed.line(at + Duration::from_millis(990)), None);
        unhashed.queue(&committed, 8);
        unhashed.queue(&committed, 9);
        unhashed.queue(&committed, 10);
        assert_eq!(unhashed.line(at + Duration::from_secs(1)), line(2));
        assert_eq!(unhashed.line(at + Duration::from_secs(3)), None);
    }

    // A tick counts once every output wrote it: a failed write leaves the
    // head where it was, and only the first of a run of them is logged.
    #[test]
    fn a_failed_write_leaves_its_tick_unwritten() {
        let outputs = [Booked {
            name: "out".into(),
            id: "f".into(),
            entry: 0,
        }];
        let mut settled = Settled::default();
        let tick = |tick| Report::Tick {
            tick,
            fate: mfdk_rt::lane::Fate::Committed,
            digest: 0,
            written: 0,
        };
        let failed = |tick| Report::WriteFailed {
            output: 0,
            tick,
            status: 1,
        };
        assert_eq!(settled.take(tick(5), &outputs), None);
        assert_eq!(
            settled.take(failed(6), &outputs),
            Some((
                events::OUTPUT_WRITE_FAILED,
                "output out: writing tick 6 failed".into()
            ))
        );
        assert_eq!(settled.take(tick(6), &outputs), None);
        assert_eq!(settled.newest, Some(5));
        assert_eq!(settled.take(failed(7), &outputs), None);
        settled.take(tick(7), &outputs);
        settled.take(tick(8), &outputs);
        assert_eq!(settled.newest, Some(8));
        assert!(settled.take(failed(10), &outputs).is_some());
        assert_eq!(
            settled.take(Report::Gap { from: 11, to: 14 }, &outputs),
            Some((events::TICK_GAP, "ticks 11 to 13 were not computed".into()))
        );
    }

    // A control-plane thread that ends before the stop, as a panic in the
    // fence's decider ends it, ends the process with exit 1 instead of
    // leaving every tick withheld. Its panic is joined, not raised again,
    // and so is that of one that panics after the stop.
    #[test]
    fn a_control_thread_that_ends_ends_the_process() {
        let stop = AtomicBool::new(false);
        let exit = thread::scope(|s| {
            let mut control = Control::new(&stop);
            let spin = || {
                while !stop.load(Ordering::Acquire) {
                    thread::yield_now()
                }
            };
            let leader = move || {
                spin();
                panic!("the leader, after the stop");
            };
            control.spawn(s, "leader", leader).unwrap();
            control.spawn(s, "fence", || panic!("the decider")).unwrap();
            let exit = loop {
                if let Some(exit) = control.stopped(None) {
                    break exit;
                }
                thread::yield_now();
            };
            stop.store(true, Ordering::Release);
            exit
        });
        assert_eq!(exit.code, crate::exit::ERROR);
        assert_eq!(exit.message, "the fence thread ended");
    }

    // A control thread that finds an invariant broken panics with its
    // exit, which the process ends with.
    #[test]
    fn a_control_thread_that_panics_with_an_exit_ends_the_process_with_it() {
        let stop = AtomicBool::new(false);
        let exit = thread::scope(|s| {
            let mut control = Control::new(&stop);
            let broken = || std::panic::panic_any(Exit::new(crate::exit::INVARIANT, "broken"));
            control.spawn(s, "donor", broken).unwrap();
            // The deadline only ends a stuck test.
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if let Some(exit) = control.stopped(None) {
                    break exit;
                }
                assert!(Instant::now() < deadline, "the thread runs on");
                thread::yield_now();
            }
        });
        assert_eq!((exit.code, exit.message.as_str()), (70, "broken"));
    }

    // A donor copies its state once a tick has settled. Inside a halt
    // after a panic the state is not the one the set goes on with, and a
    // joiner's replay could not see the halt, so the donor copies nothing
    // until a tick settles the catch did not halt.
    #[test]
    fn a_donor_inside_a_halt_copies_only_once_a_tick_settles_unhalted() {
        struct Settles(Vec<u64>);
        impl hard::Step<()> for Settles {
            fn process(&mut self, _: u64, _: &mut Tick<'_>, _: &()) -> Outcome {
                Outcome::Write
            }
            fn settled(&mut self, tick: u64, _: u64) {
                self.0.push(tick);
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let record = crate::test_support::fault_record(dir.path());
        let view = Arc::new(HaltView::default());
        let (faults, _faults) = ring(4);
        let (skips, _skips) = ring(8);
        let (_applied, applied) = ring(1);
        let catch = Catch::new(record, view.clone(), (faults, skips), applied);
        let armed = catch.arm().unwrap();
        let mut step = Settles(Vec::new());
        let mut caught = Caught {
            step: &mut step,
            catch,
            armed,
        };
        view.publish(Halts::new([Some((20, 40)), None]), None);
        for (tick, start) in (1..).zip([10, 20, 30, 40]) {
            let Caught { catch, armed, .. } = &mut caught;
            catch.call(armed, start, || Outcome::Write);
            hard::Step::<()>::settled(&mut caught, tick, tick + 1);
        }
        assert_eq!(step.0, [1, 4]);
    }

    // The lane sets the stop when it exits on its own, as past its
    // catch-up budget, and the control threads end on it. None of them is
    // named, so the process exits with the lane's reason.
    #[test]
    fn a_control_thread_that_ends_on_the_lanes_stop_is_not_the_cause() {
        let stop = AtomicBool::new(false);
        thread::scope(|s| {
            let mut control = Control::new(&stop);
            let fence = || {
                while !stop.load(Ordering::Acquire) {
                    thread::yield_now()
                }
            };
            control.spawn(s, "fence", fence).unwrap();
            stop.store(true, Ordering::Release);
            // The deadline only ends a stuck test.
            let deadline = Instant::now() + Duration::from_secs(30);
            while !control.threads.iter().all(|(_, h)| h.is_finished()) {
                assert!(Instant::now() < deadline, "the thread runs on");
                thread::yield_now();
            }
            assert!(control.stopped(None).is_none());
        });
    }

    // The lane a booking runs on refuses an audio block longer than half
    // its flow's ring, which libmxl refuses every write of, and takes one
    // that fits.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_lane_of_an_audio_block_over_half_its_ring_is_refused() {
        const MS: u64 = 1_000_000;
        let runtime = env::var_os("MFDK_DOMAIN_RUNTIME").expect("a runtime prefix");
        let runtime = std::path::PathBuf::from(runtime);
        // SAFETY: the path names libmxl, whose initialisers need nothing
        // from the caller.
        let libmxl = unsafe { Libmxl::new(runtime.join("lib/libmxl.so.1")) }.unwrap();
        let dir = format!("/dev/shm/mfdk-runtime-{}-overlong", std::process::id());
        let math = Mxl::new(&libmxl);
        let rate = Rate::new(48000, 1).unwrap();
        let output = || OutputSpec {
            name: "out".into(),
            def: FlowDef {
                id: member_flow_id("6a0f6c1e-0d3b-4c38-9d43-1f2e6d1a7b5c", 0),
                label: "out".into(),
                group_hint: "out:audio".into(),
                lateness: None,
                its_shift: Vec::new(),
                ordered_merge: true,
                rate,
                essence: Essence::Audio { channels: 1 },
            },
            fill: Fill::None,
            constant: vec![],
            events: None,
        };
        let built = |block| {
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let domain = Domain::open(&libmxl, std::path::Path::new(&dir)).unwrap();
            let timing = Timing {
                margin: 10 * MS,
                hold: 10 * MS,
                window: 8 * MS,
                compute: 2 * MS,
                jitter: 0,
            };
            let profile = Profile::Singleton;
            let schedule = Schedule::new(math, rate, block, 1, true, profile, timing).unwrap();
            let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
            let (_feeder, taker) = feed::<u8>();
            let outputs = (vec![output()], &[booked("out", 0)][..]);
            let lane = lane(
                &domain,
                schedule,
                (1, first, block),
                taker,
                vec![],
                outputs,
                None,
            );
            let refused = lane.err();
            let _ = fs::remove_dir_all(&dir);
            refused.map(|(rebuilds, e)| {
                assert!(!rebuilds, "a block longer than libmxl writes is static");
                e
            })
        };
        assert!(built(480).is_none());
        let e = built(48000).expect("refused");
        assert_eq!(e.code, crate::exit::REFUSED);
        assert!(
            e.message
                .starts_with("output out: a block of 48000 samples")
        );
    }

    // An audio block longer than half its flow's ring fails every write
    // libmxl is asked for, so the booking is refused.
    #[test]
    fn an_audio_block_over_half_its_ring_is_refused() {
        let outputs = [booked("out", 0)];
        assert!(overlong(&outputs, 9600, None).is_ok());
        let e = overlong(&outputs, 9601, Some((0, 9600))).unwrap_err();
        assert_eq!(e.code, crate::exit::REFUSED);
        assert!(
            e.message.starts_with("output out: a block of 9601 samples"),
            "{}",
            e.message
        );
    }

    // The pull host's clock thread reports the ticks it commits on a ring
    // of its own, drained after the lane's: an older tick reported after a
    // newer one leaves the newest written tick where it is.
    #[test]
    fn a_tick_reported_late_does_not_move_the_head_back() {
        let outputs = [Booked {
            name: "out".into(),
            id: "f".into(),
            entry: 0,
        }];
        let mut settled = Settled::default();
        for tick in [8, 7] {
            let report = Report::Tick {
                tick,
                fate: mfdk_rt::lane::Fate::Committed,
                digest: 0,
                written: 0,
            };
            assert_eq!(settled.take(report, &outputs), None);
        }
        assert_eq!(settled.newest, Some(8));
    }

    /// A descriptor with one hard-rt domain at 48000/1 whose block is the
    /// parameter `block`, 48 to 1024, computing 10 ms at 1024.
    fn audio() -> Value {
        json!({
            "parameters": {"block": {
                "change": "breaking", "default": 48, "u16": {"range": [48, 1024]},
            }},
            "components": [{"domains": {"mix": {
                "rate": {"lit": [48000, 1]}, "block": {"param": "block"},
                "execution": "hard-rt", "depth": 1, "computeUs": 10_000,
            }}}],
        })
    }

    // computeUs is the compute at the largest block. A function booked at
    // a smaller one takes it scaled, rounded up: its bound and withhold,
    // and the W its flows publish, are those of the booked block.
    #[test]
    fn compute_scales_to_the_booked_block() {
        let d = audio();
        let at = |block: u64| {
            clock_domain(&d, &json!({"block": block}), "hard-rt")
                .unwrap()
                .compute
        };
        assert_eq!(at(1024), 10_000_000);
        assert_eq!(at(48), 468_750);
        assert_eq!(at(100), 976_563);
        let c = clock_domain(&d, &json!({"block": 48}), "hard-rt").unwrap();
        let timing = Timing {
            margin: 0,
            hold: 0,
            window: 0,
            compute: c.compute,
            jitter: 0,
        };
        let s = Schedule::new(
            Harness,
            c.rate,
            c.block,
            c.depth,
            true,
            Profile::Singleton,
            timing,
        )
        .unwrap();
        let w = s.lateness();
        assert_eq!(w.write - w.earliest, 468_750);
        let mut literal = audio();
        literal["components"][0]["domains"]["mix"]["block"] = json!(48);
        let c = clock_domain(&literal, &json!({}), "hard-rt").unwrap();
        assert_eq!((c.block, c.compute), (48, 10_000_000));
    }

    // Each entry point runs one execution: mfdk::run_pull refuses a hard-rt
    // domain, whose tick thread the runtime owns.
    #[test]
    fn an_entry_point_refuses_the_other_execution() {
        let refused = clock_domain(&audio(), &json!({"block": 48}), "soft-rt-pull")
            .err()
            .unwrap();
        assert_eq!(refused.code, exit::REFUSED);
        assert!(
            refused.message.starts_with("domain mix is hard-rt"),
            "{}",
            refused.message
        );
        let mut two = audio();
        two["components"][0]["domains"]["other"] = two["components"][0]["domains"]["mix"].clone();
        let refused = clock_domain(&two, &json!({"block": 48}), "hard-rt")
            .err()
            .unwrap();
        assert_eq!(refused.code, exit::REFUSED);
    }

    fn threads(strict: bool, require_fifo: bool) -> Threads {
        Threads {
            strict,
            require_fifo,
            clock: Thread {
                denormal: false,
                cpu: None,
                priority: None,
            },
            fifo_lost: AtomicBool::new(false),
            refused: OnceLock::new(),
        }
    }

    // rt.strict refuses a start whose set-up degraded a step, naming each;
    // without it a degraded step only reports.
    #[test]
    fn strict_refuses_a_degraded_set_up() {
        use mfdk_rt::setup::{Report, Step};
        let report = Report {
            steps: vec![
                ("stack", Step::Active("512 KiB".into())),
                ("swap", Step::Degraded("1 swap areas on".into())),
                ("cpus", Step::Off("auto".into())),
                ("mlock", Step::Degraded("EPERM".into())),
            ],
        };
        let refused = strict(true, &report).unwrap();
        assert_eq!(refused.code, exit::REFUSED);
        assert_eq!(
            refused.message,
            "rt.strict: a set-up step degraded: swap: 1 swap areas on; mlock: EPERM"
        );
        assert_eq!(strict(false, &report), None);
        let fine = Report {
            steps: vec![("stack", Step::Active("512 KiB".into()))],
        };
        assert_eq!(strict(true, &fine), None);
    }

    // A thread's own set-up is refused under rt.strict once a step of it
    // degrades, and the first refusal is the one the process exits with.
    #[test]
    fn a_strict_thread_set_up_keeps_its_first_refusal() {
        let t = threads(true, false);
        let pinned = Thread {
            denormal: false,
            cpu: Some(usize::MAX),
            priority: None,
        };
        let refused = thread::scope(|s| s.spawn(|| t.set_up(&pinned)).join().unwrap()).unwrap();
        assert!(refused.message.contains("pin: cpu"), "{}", refused.message);
        assert_eq!(t.refused.get(), Some(&refused));
        let lax = threads(false, false);
        assert_eq!(
            thread::scope(|s| s.spawn(|| lax.set_up(&pinned)).join().unwrap()),
            None
        );
    }

    // A thread's set-up records whether it holds the SCHED_FIFO it asked
    // for, which rt.require: fifo reads. Priority 99 lies above the
    // RLIMIT_RTPRIO CI grants, so there it runs without.
    #[test]
    fn a_thread_set_up_records_a_refused_fifo() {
        let t = threads(false, true);
        let fifo = Thread {
            denormal: false,
            cpu: None,
            priority: Some(99),
        };
        let held = thread::scope(|s| {
            s.spawn(|| {
                assert_eq!(t.set_up(&fifo), None);
                // SAFETY: sched_getscheduler reads the calling thread's
                // policy.
                unsafe { libc::sched_getscheduler(0) == libc::SCHED_FIFO }
            })
            .join()
            .unwrap()
        });
        assert_eq!(t.fifo(), held);
    }

    // Under rt.require: fifo a thread without the SCHED_FIFO it asked for
    // leaves the function unready; without it, it only reports.
    #[test]
    fn require_fifo_keeps_a_thread_without_fifo_unready() {
        for (require, ready) in [(true, false), (false, true)] {
            let t = threads(false, require);
            assert!(t.fifo());
            t.fifo_lost.store(true, Ordering::Release);
            assert_eq!(t.fifo(), ready);
        }
    }

    // A lane built on the record as it stands, its entry in time here,
    // runs; one built past the entry's deadline, or for a record that
    // moved, is kept. The settled record keeps it on the same
    // definitions, from that record's start tick, and releases it on
    // other ones.
    #[test]
    fn a_built_lane_is_kept_until_the_record_settles_then_reused_or_rebuilt() {
        let record = |at: u64, defs: &[&str]| (at, defs.iter().map(|d| d.to_string()).collect());
        let on: super::Record = record(10, &["1080p"]);
        assert!(!unsettled(&on, Some(&on), false));
        assert!(unsettled(&on, Some(&on), true), "built late");
        assert!(
            unsettled(&on, Some(&record(20, &["1080p"])), false),
            "restamped"
        );
        assert!(
            unsettled(&on, Some(&record(10, &["720p"])), false),
            "re-pointed"
        );
        assert!(unsettled(&on, None, false), "voided");
        let start = |at| at / 10;
        assert_eq!(kept_start(&on.1, &record(30, &["1080p"]), start), Some(3));
        assert_eq!(kept_start(&on.1, &record(30, &["720p"]), start), None);
        assert_eq!(
            kept_start(&on.1, &record(30, &["1080p", "720p"]), start),
            None
        );
    }

    // A restamp applied after the build loop took the lane's start tick
    // moves the live record; the lane is handed over on the record its
    // start tick came from, so the supervisor sees the move.
    #[test]
    fn a_lane_is_handed_over_on_the_record_its_start_tick_came_from() {
        use mfdk_replica::entry::{Body, Verdict};
        let followed = [0];
        let mut live = Observed::default();
        live.apply(&Body::InputFlow {
            input: 0,
            digest: 7,
            definition: Some("1080p".into()),
            apply_ns: 10,
        });
        live.entered(1, 0, 10, 7);
        live.record_build(&followed);
        let taken = recorded(&live);
        assert_eq!(taken.as_ref().map(|r| r.0), Some(10));
        let restamp = Verdict::Restamp {
            apply_ns: 20,
            count: 2,
        };
        assert!(live.decide_flow(1, 2, Some(&restamp), &followed));
        assert_eq!(recorded(&live).map(|r| r.0), Some(20), "restamped");
        assert_eq!(handed_on(Some(&live), &taken), Some(taken.clone()));
        assert_eq!(handed_on(None, &taken), None);
    }

    // A followed build refused for the definitions its inputs give builds
    // again, since a later definition can clear it; a static fault exits
    // with its code, so it fails loudly rather than holding the start.
    #[test]
    fn a_static_fault_on_a_followed_build_exits_with_its_code() {
        let flow = || "f".to_string();
        let mismatch = Mismatch {
            field: "grain_count",
            expected: "4".into(),
            found: "8".into(),
        };
        let port = || "in".to_string();
        let cases = [
            (
                LaneError::Output(DomainError::Definition {
                    flow: flow(),
                    fields: vec![],
                }),
                true,
                78,
            ),
            (
                LaneError::Output(DomainError::Layout {
                    flow: flow(),
                    mismatch,
                }),
                true,
                78,
            ),
            (
                LaneError::Fill {
                    port: port(),
                    fill: Fill::Black,
                },
                true,
                78,
            ),
            (LaneError::Frame { port: port() }, true, 78),
            (LaneError::NoFence, false, 78),
            (
                LaneError::Output(DomainError::SecondWriter { flow: flow() }),
                false,
                70,
            ),
            (
                LaneError::Output(DomainError::ForeignWriter { flow: flow() }),
                false,
                73,
            ),
            (
                LaneError::Output(DomainError::Instance { domain: "d".into() }),
                false,
                1,
            ),
            (
                LaneError::Output(DomainError::Staging { flow: flow() }),
                false,
                1,
            ),
            (
                LaneError::Output(DomainError::Mxl {
                    call: "mxlCreateFlowWriter",
                    status: 3,
                }),
                false,
                1,
            ),
        ];
        for (e, again, code) in cases {
            assert_eq!(super::rebuilds(&e), again, "{e:?}");
            assert_eq!(super::lane_refused(e).code, code);
        }
    }

    // A replica whose build failed is held opening once the record's apply
    // point passed and it holds no building entry unresolved, and builds
    // again with backoff from 1 s doubling to 30 s. A singleton waits its
    // own restamp lead, 2, 4, then 8 W_arm; any other replica waits for
    // the record to move.
    #[test]
    fn a_failed_build_runs_again_after_its_wait() {
        let record: super::Record = (10, vec!["1080p".to_string()]);
        let other: super::Record = (20, record.1.clone());
        assert!(opening(&record, Some(&record), false, 10));
        assert!(
            !opening(&record, Some(&record), false, 9),
            "before the apply point"
        );
        assert!(!opening(&record, Some(&record), true, 10), "unresolved");
        assert!(
            !opening(&record, Some(&other), false, 30),
            "failed on another record"
        );
        assert!(!opening(&record, None, false, 10), "not failed");
        let waits = |singleton, opening| (1..=7).map(move |n| retry_wait(singleton, opening, n));
        let secs = |s: [u64; 7]| s.map(|s| Some(Duration::from_secs(s)));
        assert!(waits(false, true).eq(secs([1, 2, 4, 8, 16, 30, 30])));
        assert!(waits(true, false).eq(secs([2, 4, 8, 8, 8, 8, 8])));
        assert!(waits(true, true).eq(secs([2, 4, 8, 8, 8, 8, 8])));
        assert!(waits(false, false).eq([None; 7]));
    }

    // A process whose lane waits for a followed input turns ready once
    // the first start's 120 s have passed, at once on a later start, a
    // replica only while in majority contact.
    #[test]
    fn a_held_start_is_ready_after_120_s_in_contact() {
        let started = Instant::now();
        let at = |s| started + Duration::from_secs(s);
        let first = Some(started);
        assert!(!held_ready(first, at(0), true));
        assert!(!held_ready(first, at(120) - Duration::from_nanos(1), true));
        assert!(held_ready(first, at(120), true));
        assert!(!held_ready(first, at(121), false));
        assert!(held_ready(None, at(0), true));
        assert!(!held_ready(None, at(0), false));
    }

    // MFDK_MEMORY_FS lists further memory file system types in decimal;
    // anything else refuses the start.
    #[test]
    fn memory_fs_types_are_read_from_the_chart() {
        assert_eq!(memory_fs(None).unwrap(), Vec::<u64>::new());
        assert_eq!(memory_fs(Some("")).unwrap(), Vec::<u64>::new());
        assert_eq!(
            memory_fs(Some("305419896, 16914836")).unwrap(),
            [305_419_896, 16_914_836]
        );
        let e = memory_fs(Some("0x1234")).unwrap_err();
        assert_eq!(e.code, exit::REFUSED);
        assert!(
            e.message.starts_with("MFDK_MEMORY_FS 0x1234"),
            "{}",
            e.message
        );
    }

    /// A descriptor at 50/1 with a literal video input, an event input and
    /// an audio input family whose caps `plan` gives, and a literal data
    /// output beside a data output family.
    fn ported() -> Value {
        json!({
            "function": {"name": "fn"},
            "components": [{
                "inputs": [
                    {"name": "src", "kind": "video", "caps": {"formats": ["video/v210"],
                        "frame": {"width": 1920, "height": 1080}},
                     "offset": {"initial": 2}, "margin": {"floorMs": 50},
                     "fill": {"options": ["black", "constant"], "default": "constant"}},
                    {"name": "cues", "kind": "event", "caps": {"formats": ["application/x"]},
                     "offset": {"initial": 0}, "margin": "auto"},
                    {"name": "mics", "kind": "audio", "caps": "plan", "namePattern": "^mic-[0-9]$",
                     "offset": {"initial": 0}, "margin": "auto",
                     "fill": {"options": ["silence"], "default": "silence"}},
                ],
                "outputs": [
                    {"name": "out", "kind": "data", "maxBytes": 64,
                     "fill": {"options": ["repeat"], "default": "repeat"}},
                    {"name": "aux", "kind": "data", "maxBytes": 32, "namePattern": "^aux-[0-9]$",
                     "fill": {"options": ["constant"], "default": "constant"}},
                ],
            }],
        })
    }

    fn booked(name: &str, entry: usize) -> Booked {
        Booked {
            name: name.into(),
            id: format!("{name}-flow"),
            entry,
        }
    }

    fn content(port: Port<'_>) -> Vec<u8> {
        match port {
            Port::Input(name) => name.as_bytes().to_vec(),
            Port::Output(name) => [b"out:", name.as_bytes()].concat(),
        }
    }

    /// The timing keys of a booking of `d` that sets none.
    fn resolved(d: &Value) -> Value {
        mfdk_describe::timing::resolve(d, &Value::Null).unwrap()
    }

    fn planned(name: &str) -> Option<Value> {
        assert_eq!(name, "mics");
        Some(json!({"formats": ["audio/float32"], "channels": 2}))
    }

    /// Every flow at 48 kHz.
    fn khz48(_: &str) -> Option<Rate> {
        Rate::new(48_000, 1)
    }

    // Each booked input takes its entry's kind, offset, margin floor,
    // default fill and caps, a family member its family's, planned caps
    // from plan; a constant fill takes the function's content for that
    // port.
    #[test]
    fn inputs_take_their_entry_and_their_plan() {
        let rate = Rate::new(50, 1).unwrap();
        let booked = [booked("src", 0), booked("cues", 1), booked("mic-1", 2)];
        let specs = inputs(
            &ported(),
            &resolved(&ported()),
            &booked,
            rate,
            planned,
            content,
        )
        .unwrap();
        let src = &specs[0];
        assert_eq!((src.name.as_str(), src.flow.as_str()), ("src", "src-flow"));
        assert_eq!(
            (src.format, src.events, src.offset),
            (Format::Video, false, 2)
        );
        assert_eq!((src.fill, &src.constant[..]), (Fill::Constant, &b"src"[..]));
        assert_eq!((src.frame, src.rate), (Some((1920, 1080)), rate));
        assert_eq!(src.formats, ["video/v210"]);
        assert_eq!(src.floor, Some(50_000_000));
        // The booked keys replace the declared offset and floor.
        let mut keys = resolved(&ported());
        keys["inputs"]["src"] = json!({"offset": 1, "floorMs": 30});
        keys["inputs"]["mics"]["floorMs"] = json!(9);
        let booked = inputs(&ported(), &keys, &booked, rate, planned, content).unwrap();
        assert_eq!((booked[0].offset, booked[0].floor), (1, Some(30_000_000)));
        assert_eq!(booked[2].floor, Some(9_000_000));
        let cues = &specs[1];
        assert_eq!(
            (cues.format, cues.events, cues.fill),
            (Format::Data, true, Fill::None)
        );
        let mic = &specs[2];
        assert_eq!((mic.name.as_str(), mic.format), ("mic-1", Format::Audio));
        assert_eq!(
            (mic.fill, mic.channels, mic.frame),
            (Fill::Silence, 2, None)
        );
        assert!(mic.constant.is_empty());
        assert_eq!((cues.floor, mic.floor), (None, None));
    }

    // A silence fill hands process zeros on each channel, so an audio
    // input that fills with silence and gives no channel count refuses
    // the start.
    #[test]
    fn a_silence_fill_without_channels_is_refused() {
        let rate = Rate::new(50, 1).unwrap();
        let no_channels = |_: &str| Some(json!({"formats": ["audio/float32"]}));
        let refused = inputs(
            &ported(),
            &resolved(&ported()),
            &[booked("mic-0", 2)],
            rate,
            no_channels,
            content,
        )
        .unwrap_err();
        assert_eq!(refused.code, exit::REFUSED);
        assert_eq!(
            refused.message,
            "input mic-0: a silence fill without a channel count in its caps"
        );
    }

    #[test]
    fn group_roles_are_unique_per_direction_after_expansion() {
        let mut family =
            json!({"namePattern":"^mic-[0-9]$","kind":"audio","group":"mix","nmos":"receiver"});
        let sender = json!({"kind":"audio","group":"mix","role":"Audio","nmos":"sender"});
        for names in [["mic-1", "mic-2"], ["mic-2", "mic-1"]] {
            let mut receivers = std::collections::BTreeSet::new();
            let mut senders = std::collections::BTreeSet::new();
            let first = port_hint(&family, names[0], &mut receivers).unwrap();
            assert_eq!(port_hint(&sender, "main", &mut senders).unwrap(), first);
            assert!(port_hint(&family, names[1], &mut receivers).is_err());
            assert!(port_hint(&sender, "aux", &mut senders).is_err());
            family["role"] = json!("Audio");
        }
    }

    // An output family's members are outputs of the family's entry, each
    // on its own flow; every output takes its declared default fill.
    #[test]
    fn output_members_take_their_family_entry() {
        let rate = Rate::new(50, 1).unwrap();
        let booked = [booked("out", 0), booked("aux-0", 1), booked("aux-1", 1)];
        let specs = outputs(&ported(), &json!({}), &booked, None, rate, content, |_| {
            None
        })
        .unwrap();
        let names: Vec<_> = specs
            .iter()
            .map(|o| (o.name.as_str(), o.def.id.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("out", "out-flow"),
                ("aux-0", "aux-0-flow"),
                ("aux-1", "aux-1-flow")
            ]
        );
        assert_eq!(specs[0].fill, Fill::Repeat);
        assert_eq!(specs[0].def.essence, Essence::Data { max_bytes: 64 });
        assert_eq!(
            (specs[2].fill, &specs[2].constant[..]),
            (Fill::Constant, &b"out:aux-1"[..])
        );
        assert_eq!(specs[2].def.essence, Essence::Data { max_bytes: 32 });
        assert_eq!(
            (
                specs[1].def.label.as_str(),
                specs[1].def.group_hint.as_str()
            ),
            ("fn aux-0", "aux-0:Data")
        );
    }

    // An interlaced output runs at the field rate: a domain at the frame
    // rate, or at one libmxl takes no interlaced video at, is refused with
    // the rates it takes, before a flow is created.
    #[test]
    fn an_interlaced_output_needs_a_field_rate() {
        let mut d = ported();
        let out = &mut d["components"][0]["outputs"][0];
        out["kind"] = json!("video");
        out["format"] = json!("video/v210");
        out["geometry"] = json!({"width": 1920, "height": 1080, "interlace": "tff",
            "colorspace": "BT709", "transfer": "SDR"});
        let specs = |num, den| {
            let rate = Rate::new(num, den).unwrap();
            outputs(
                &d,
                &json!({}),
                &[booked("out", 0)],
                None,
                rate,
                content,
                |_| None,
            )
        };
        assert!(specs(50, 1).is_ok() && specs(60_000, 1001).is_ok());
        let refused = specs(25, 1).unwrap_err();
        assert_eq!(
            refused.message,
            "output out: geometry: grain_rate is 25/1, expected 50/1 or 60000/1001 fields a second"
        );
        assert!(specs(60, 1).is_err());
    }

    // An L3 video or data output is merged from the first member to
    // arrive, any other in order, and a singleton's by nothing: a reader
    // that counted the merge tolerance there would read 20 ms late.
    #[test]
    fn an_output_flow_says_whether_its_merge_is_ordered() {
        let rate = Rate::new(50, 1).unwrap();
        let ordered = |identity: &str, slot| {
            let mut d = ported();
            d["components"][0]["outputs"][0]["identity"] = identity.into();
            let booked = [booked("out", 0)];
            let specs = outputs(&d, &json!({}), &booked, slot, rate, content, |_| None).unwrap();
            mfdk_mxl::flow::ordered_merge(&specs[0].def.to_json())
        };
        assert!(!ordered("L3", Some(1)));
        assert!(ordered("L2", Some(1)));
        assert!(!ordered("L2", None));
    }

    // The member flows publish the write lateness at the starting values
    // plus the raise allowance, the starting E, and each input's offset,
    // a family member's under its own port name.
    #[test]
    fn the_member_flows_publish_the_allowance_and_each_offset() {
        let rate = Rate::new(50, 1).unwrap();
        let mut keys = resolved(&ported());
        keys["inputs"]["src"]["offset"] = json!(3);
        let booked = [booked("src", 0), booked("mic-1", 2)];
        let specs = inputs(&ported(), &keys, &booked, rate, planned, content).unwrap();
        let lateness = mfdk_rt::schedule::Lateness {
            write: 30_000_000,
            earliest: 10_000_000,
        };
        let (tags, shifts) = record(lateness, 1_000_000, &specs).unwrap();
        assert_eq!(tags, (31_000_000, 10_000_000));
        assert_eq!(shifts, [("src".to_owned(), 3), ("mic-1".to_owned(), 0)]);
        assert_eq!(record(lateness, u64::MAX, &specs), None);
    }

    // A discrete input's offset counts in its grains, a continuous one's
    // in the samples of its flow, so it has no length before the flow is
    // known.
    #[test]
    fn a_content_offset_counts_in_the_rate_the_input_reads_at() {
        let tick = (Rate::new(30_000, 1001).unwrap(), 1);
        let spec = |format| InputSpec {
            name: "in".into(),
            flow: "in".into(),
            format,
            events: false,
            rate: tick.0,
            offset: 480,
            floor: None,
            fill: Fill::Repeat,
            constant: vec![],
            channels: 1,
            formats: vec![],
            frame: None,
        };
        assert_eq!(
            content_offset(&spec(Format::Data), None, tick),
            Some(16.016)
        );
        let sound = spec(Format::Audio);
        assert_eq!(content_offset(&sound, None, tick), None);
        let def = FlowDef {
            id: "62f5ff9a-ea32-52b7-a860-675db9301c2d".into(),
            label: "up".into(),
            group_hint: "up:out".into(),
            lateness: None,
            its_shift: vec![],
            ordered_merge: false,
            rate: Rate::new(48_000, 1).unwrap(),
            essence: Essence::Audio { channels: 1 },
        };
        assert_eq!(
            content_offset(&sound, Some(&def.to_json()), tick),
            Some(0.01)
        );
    }

    // The first read takes each input's floor from its flow: it reads
    // again while one is absent, and once the wait is over a followed
    // input still absent takes no floor and any other its default, two
    // periods of its rate and at least 12 ms, named among the inputs on
    // the default floor. A tagged flow counts the
    // upstream's write lateness, here 30 ms plus 2g + J_w + 2 ms and the
    // ordered-merge tolerance, and a flow written 50 ms ahead none. A
    // configured floor takes the place of the default alone.
    #[test]
    fn the_first_read_waits_for_each_flow_and_takes_its_floor() {
        const MS: u64 = 1_000_000;
        let spec = |name: &str, rate| InputSpec {
            name: name.into(),
            flow: name.into(),
            format: Format::Data,
            events: false,
            rate,
            offset: 0,
            floor: None,
            fill: Fill::Repeat,
            constant: vec![],
            channels: 1,
            formats: vec![],
            frame: None,
        };
        let def = |rate, w: i64| {
            FlowDef {
                id: "62f5ff9a-ea32-52b7-a860-675db9301c2d".into(),
                label: "up".into(),
                group_hint: "up:out".into(),
                lateness: Some((w, 0)),
                its_shift: vec![],
                ordered_merge: true,
                rate,
                essence: Essence::Data { max_bytes: 64 },
            }
            .to_json()
        };
        let g = replica::G_NS;
        for (n, w, followed, floor, want) in [
            (5, 30, true, None, 64_200_000),
            (5, -50, true, None, 0),
            (5, -50, false, None, 400 * MS),
            (5, -50, false, Some(90 * MS), 90 * MS),
            (120, 30, true, None, 64_200_000),
            (120, -50, true, None, 0),
            (120, -50, false, None, 16_666_666),
            (120, -50, false, Some(90 * MS), 90 * MS),
            (120, 30, false, Some(50 * MS), 64_200_000),
        ] {
            let rate = Rate::new(n, 1).unwrap();
            let specs = ["a", "b"].map(|name| InputSpec {
                floor,
                ..spec(name, rate)
            });
            let followed: &[u16] = if followed { &[1] } else { &[] };
            let (reads, mut waited) = (std::cell::Cell::new(0), Vec::new());
            let read =
                |flow: &str| (flow == "a" && reads.get() >= 2).then(|| def(rate, w * MS as i64));
            let (m, default) = starting_margin(&specs, followed, (rate, 1, g), read, |absent| {
                waited.push(absent.join(","));
                reads.set(reads.get() + 1);
                reads.get() < 4
            });
            assert_eq!(m, want, "{n}/1, W {w} ms");
            // `b` is absent at the end: on the default floor unless followed.
            let want: &[&str] = if followed.is_empty() { &["b"] } else { &[] };
            assert_eq!(default, want, "{n}/1");
            assert_eq!(waited, ["a,b", "a,b", "b", "b"], "{n}/1");
        }
    }

    // An input absent at the end of the first read names the floor it took
    // then for the instance's life, whatever flow it reads later: the
    // configured one, which raises no alert, or the default; any other
    // names whether its flow carries the upstream's write lateness, and
    // none before a flow is known.
    #[test]
    fn an_input_names_where_its_floor_comes_from() {
        let def = |lateness| {
            FlowDef {
                id: "62f5ff9a-ea32-52b7-a860-675db9301c2d".into(),
                label: "up".into(),
                group_hint: "up:out".into(),
                lateness,
                its_shift: vec![],
                ordered_merge: true,
                rate: Rate::new(50, 1).unwrap(),
                essence: Essence::Data { max_bytes: 64 },
            }
            .to_json()
        };
        let (tagged, untagged) = (def(Some((30_000_000, 0))), def(None));
        assert_eq!(floor_source(true, false, Some(&tagged)), Some("default"));
        assert_eq!(floor_source(true, false, None), Some("default"));
        assert_eq!(floor_source(true, true, Some(&tagged)), Some("configured"));
        assert_eq!(floor_source(true, true, None), Some("configured"));
        for configured in [false, true] {
            assert_eq!(floor_source(false, configured, Some(&tagged)), Some("flow"));
            assert_eq!(
                floor_source(false, configured, Some(&untagged)),
                Some("untagged")
            );
            assert_eq!(floor_source(false, configured, None), None);
        }
    }

    // A domain written X ahead commits each tick X earlier against its
    // end, and the edge the commit margin is taken above moves with it: a
    // commit at the earliest instant sits one tick period above the edge
    // at any X.
    #[test]
    fn the_commit_edge_follows_the_write_ahead() {
        const MS: u64 = 1_000_000;
        for x in [0, 30 * MS] {
            let mut s = singleton(0);
            s.write_ahead(x).unwrap();
            let published = s.lateness();
            let before = s.times(50).unwrap();
            s.set_margin(20 * MS).unwrap();
            let t = s.times(50).unwrap();
            assert_eq!(t.due, t.end + 20 * MS - x);
            assert_eq!(t.earliest, before.earliest + 20 * MS);
            assert_eq!(t.bound, before.bound + 20 * MS);
            assert_eq!(t.withhold, before.withhold + 20 * MS);
            assert_eq!(s.lateness(), published);
            assert_eq!(
                select_first(None, &mut s, t.start, 0).unwrap(),
                if x == 0 { 51 } else { 52 }
            );
            assert!(matches!(
                s.next(50, t.due + 20 * MS),
                Some(mfdk_rt::schedule::Next::Run { behind: 1, .. })
            ));
            let edge = commit_edge(&s, s.timing().margin, t.start);
            let earliest = t.earliest as i64 - t.end as i64;
            assert_eq!(earliest - edge, s.tick_ns() as i64, "X {x}");
        }
    }

    // At 50p, 180 ms readable leaves 47.8 ms to write ahead: 47.8 ms
    // starts, 48 ms holds on the first output too short, and a 1 ms guard
    // leaves 10 ms more.
    #[test]
    fn a_start_holds_on_the_first_ring_too_short_for_its_write_ahead() {
        const MS: u64 = 1_000_000;
        let mut s = singleton(0);
        let us = 1000;
        let rings = [200 * MS, 180 * MS];
        s.write_ahead(47_800 * us).unwrap();
        assert_eq!(ring_short(&s, 6 * MS, &rings), None);
        s.write_ahead(48 * MS).unwrap();
        assert_eq!(ring_short(&s, 6 * MS, &rings), Some((1, 47_800 * us)));
        assert_eq!(ring_short(&s, MS, &rings), None);
    }

    // A singleton's margin is its largest input floor less the input's
    // offset: floorMs as declared, auto two periods and at least 12 ms,
    // each period one index at the input's rate, an audio input's its
    // flow's. An audio input whose flow is absent at start adds nothing:
    // at the domain's 50/1 it would add two 20 ms periods.
    #[test]
    fn the_margin_is_the_largest_input_floor_past_its_offset() {
        let mut d = ported();
        let at = |d: &Value, rate: Rate, booked: &[Booked]| {
            let specs = inputs(d, &resolved(d), booked, rate, planned, content).unwrap();
            margin(&specs, khz48)
        };
        let fifty = Rate::new(50, 1).unwrap();
        // 50 ms less 2 grains of 20 ms.
        assert_eq!(at(&d, fifty, &[booked("src", 0)]), 10_000_000);
        assert_eq!(at(&d, fifty, &[booked("cues", 1)]), 40_000_000);
        assert_eq!(
            at(&d, fifty, &[booked("src", 0), booked("cues", 1)]),
            40_000_000
        );
        assert_eq!(at(&d, fifty, &[booked("mic-0", 2)]), 12_000_000);
        // 12 ms less 480 samples of the 48 kHz flow, on a 50/1 domain.
        d["components"][0]["inputs"][2]["offset"]["initial"] = json!(480);
        assert_eq!(at(&d, fifty, &[booked("mic-0", 2)]), 2_000_000);
        assert_eq!(at(&d, fifty, &[]), 0);
        let mic = inputs(
            &ported(),
            &resolved(&ported()),
            &[booked("mic-0", 2)],
            fifty,
            planned,
            content,
        )
        .unwrap();
        assert_eq!(margin(&mic, |_| None), 0);
    }

    // A replica's withheld tick is written INVALID, so it does not count as
    // written: readiness stays with the newest committed tick.
    #[test]
    fn a_withheld_tick_is_not_written() {
        let outputs = [booked("out", 0)];
        let mut settled = Settled::default();
        let tick = |tick, fate| Report::Tick {
            tick,
            fate,
            digest: 0,
            written: 0,
        };
        settled.take(tick(4, Fate::Committed), &outputs);
        let withheld = Fate::Withheld(mfdk_rt::lane::Reason::Fence);
        settled.take(tick(5, withheld), &outputs);
        assert_eq!(settled.newest, Some(4));
        // Nor is one withheld for the replica's key alone, which keeps the
        // replica ready all the same.
        assert_eq!(settled.healthy(0), Some(4));
        assert_eq!(settled.healthy(6), Some(5));
        assert_eq!(settled.healthy(3), Some(4));
        assert_eq!(settled.newest, Some(4));
    }

    // A replica of the key a roll moves to writes nothing until its key is
    // named, and the roll goes on only once it is ready: ticks withheld for
    // its key alone start and keep it. It reports nothing written.
    #[test]
    fn a_replica_that_withholds_for_its_key_is_ready_and_delivers_nothing() {
        let schedule = singleton(0);
        let in_time = schedule.times(6).unwrap().withhold;
        let standing = |newest, keyed, able, now| {
            let settled = Settled {
                newest,
                failed: None,
            };
            let s = settled.standing(&schedule, keyed, able, now);
            [s.started, s.ready, s.at_clock]
        };
        assert_eq!(standing(None, 0, true, in_time), [false; 3]);
        assert_eq!(standing(None, 6, true, in_time), [true, true, false]);
        assert_eq!(standing(Some(2), 6, true, in_time), [true, true, false]);
        assert_eq!(standing(Some(5), 0, true, in_time), [true; 3]);
        assert_eq!(standing(Some(5), 0, false, in_time), [true, false, false]);
        assert_eq!(standing(None, 6, true, in_time + 1), [true, false, false]);
    }

    // A tick commits on every output or on none: a grain output that
    // switched keys before the audio beside it would leave ticks neither
    // key's replicas commit.
    #[test]
    fn every_output_switches_keys_at_the_audio_pages() {
        let audio = json!({"geometry": {"channels": 2}});
        let grain = json!({"geometry": {}});
        let ticks = |declared: &[&Value]| {
            let rate = Rate::new(48000, 1).unwrap();
            let (.., splices) = output_timing("d", rate, 960, declared, true).unwrap();
            splices.iter().map(|s| s.ticks).collect::<Vec<_>>()
        };
        assert_eq!(ticks(&[&grain, &audio]), [16, 16]);
        assert_eq!(ticks(&[&grain]), [1]);
    }

    // An odd block starts on a page every 1024 ticks: of 2813 samples at
    // 48 kHz every 60.01 s, longer than the grace lets a departing replica
    // wait for it. The blocks of a film or video frame at 48 and 44.1 kHz
    // start one sooner. A singleton hands nothing over.
    #[test]
    fn a_replica_refuses_blocks_that_rarely_start_a_page() {
        let audio = json!({"geometry": {"channels": 2}});
        let grain = json!({"geometry": {}});
        let refused = |hz, block, declared: &Value, replicated| {
            let rate = Rate::new(hz, 1).unwrap();
            output_timing("d", rate, block, &[declared], replicated).err()
        };
        let text = refused(48000, 2813, &audio, true).unwrap().message;
        for part in [
            "a block of 2813 samples",
            "every 60010 ms",
            "at most 60000 ms",
            "2812 samples, every 14997 ms; 2814 samples, every 30016 ms",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        for (hz, block) in [(48000, 1001), (48000, 2002), (44100, 735), (44100, 1470)] {
            assert!(refused(hz, block, &audio, true).is_none(), "{block}");
        }
        assert!(refused(48000, 2813, &audio, false).is_none());
        assert!(refused(48000, 2813, &grain, true).is_none());
    }

    // At 50/1 a tick is 20 ms: an unbounded component computing more than
    // 10 ms is refused in lockstep and 2 + W alike, never as a singleton,
    // and a bounded one never. At 48 kHz in blocks of up to 48, 500 us at
    // block 48 is exactly half the tick at block 16, though C(B) and the
    // tick do not divide in ns: admitted, as `mfdk check` admits it.
    #[test]
    fn a_redundant_unbounded_booking_computes_within_half_a_tick() {
        let fifty = Rate::new(50, 1).unwrap();
        let audio = Rate::new(48_000, 1).unwrap();
        assert_eq!(tick_ns(fifty, 1), 20_000_000);
        for (class, witness, rate, block, declared, refused) in [
            ("unbounded", false, fifty, 1, (10_001, 1), true),
            ("unbounded", true, fifty, 1, (10_001, 1), true),
            ("unbounded", false, fifty, 1, (10_000, 1), false),
            ("bounded", true, fifty, 1, (19_000, 1), false),
            ("unbounded", false, audio, 16, (500, 48), false),
            ("unbounded", true, audio, 16, (501, 48), true),
        ] {
            let replica = start::Replica {
                witness,
                engines: if witness { 2 } else { 3 },
                slot: 0,
                config_hash: [0; 32],
                key: [0; 32],
                versions: Default::default(),
            };
            let d = json!({"components": [{"state": {"class": class}}]});
            let booked = (rate, block, 1);
            let e = redundant_unbounded(&d, Some(&replica), booked, declared).err();
            assert_eq!(e.is_some(), refused, "{class} {witness} {declared:?}");
            if let Some(e) = e {
                assert_eq!(e.code, exit::REFUSED);
                assert!(
                    e.message.starts_with("compute_exceeds_half_tick"),
                    "{}",
                    e.message
                );
            }
            assert!(redundant_unbounded(&d, None, booked, declared).is_ok());
        }
    }

    // A set whose compute leaves less than 2.25 ms of the hold would commit
    // few ticks or none: it does not start, in lockstep and 2 + W alike. A
    // singleton does. Audio of 20 ms blocks holds a tick 10 ms as 50/1 does.
    #[test]
    fn a_set_that_cannot_decide_its_ticks_is_refused() {
        let video = json!({"geometry": {}});
        let audio = json!({"geometry": {"channels": 2}});
        for (output, rate, block, most) in [
            (&video, (25, 1), 1, 7_750),
            (&video, (50, 1), 1, 7_750),
            (&video, (60_000, 1_001), 1, 7_750),
            (&video, (80, 1), 1, 4_250),
            (&audio, (48_000, 1), 960, 7_750),
            (&audio, (48_000, 1), 48, 7_750),
        ] {
            let d = json!({"components": [{"outputs": [output]}]});
            for (over, witness) in [(0, false), (0, true), (1, false), (1, true)] {
                let clock = ClockDomain {
                    name: "d".into(),
                    rate: Rate::new(rate.0, rate.1).unwrap(),
                    block,
                    depth: 1,
                    compute: 0,
                    compute_us: most + over,
                    block_max: block,
                };
                let replica = start::Replica {
                    witness,
                    engines: if witness { 2 } else { 3 },
                    slot: 0,
                    config_hash: [0; 32],
                    key: [0; 32],
                    versions: Default::default(),
                };
                let e = redundant_hold(&d, Some(&replica), &clock).err();
                assert_eq!(e.is_some(), over == 1, "{rate:?} {block} {over}");
                if let Some(e) = e {
                    assert_eq!(e.code, exit::REFUSED);
                    let most = format!("computeUs is at most {most} there");
                    assert!(e.message.ends_with(&most), "{}", e.message);
                }
                assert!(redundant_hold(&d, None, &clock).is_ok());
            }
        }
    }

    // A donor copies once a tick settled and before the next one computes,
    // and above depth 1 a tick settles at the earliest at the next one's
    // due: an unbounded component is refused there in lockstep and 2 + W
    // alike, never as a singleton, and a bounded one never.
    #[test]
    fn a_redundant_unbounded_booking_runs_at_depth_1() {
        let fifty = Rate::new(50, 1).unwrap();
        for (class, witness, depth, refused) in [
            ("unbounded", false, 2, true),
            ("unbounded", true, 3, true),
            ("unbounded", false, 1, false),
            ("bounded", true, 2, false),
        ] {
            let replica = start::Replica {
                witness,
                engines: if witness { 2 } else { 3 },
                slot: 0,
                config_hash: [0; 32],
                key: [0; 32],
                versions: Default::default(),
            };
            let d = json!({"components": [{"state": {"class": class}}]});
            let booked = (fifty, 1, depth);
            let e = redundant_unbounded(&d, Some(&replica), booked, (1_000, 1)).err();
            assert_eq!(e.is_some(), refused, "{class} {witness} {depth}");
            if let Some(e) = e {
                assert_eq!(e.code, exit::REFUSED);
                assert!(e.message.starts_with("depth_exceeds_one"), "{}", e.message);
            }
            assert!(redundant_unbounded(&d, None, booked, (1_000, 1)).is_ok());
        }
    }

    // The pull host's clock thread can find another writer after the loop
    // returned Ok: that find decides the exit, 73.
    #[test]
    fn a_foreign_writer_found_after_the_loop_returned_exits_73() {
        let foreign = |output| DomainError::ForeignWriter {
            flow: format!("flow-{output}"),
        };
        let found = Some(Stop::Foreign { output: 1, tick: 9 });
        let e = exit(Ok(Stop::Stopped), found, foreign);
        assert_eq!(e.code, FOREIGN_WRITER);
        assert!(e.message.contains("flow-1"), "{}", e.message);
        assert_eq!(exit(Err(Exit::refused("x")), found, foreign).code, 73);
        assert_eq!(exit(Ok(Stop::Stopped), None, foreign), Exit::clean());
        assert_eq!(exit(Ok(Stop::Fault { tick: 3 }), None, foreign).code, 1);
    }
}

#[cfg(test)]
extern crate self as mfdk_runtime;
#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod common;
