//! A class-3 replica's side of a join off the tick thread: the donor's
//! answers to core requests, and the joiner's replay
//! (`docs/concepts/joins.md`).

use mfdk_obs::log::{self, events};
use serde_json::{Value, json};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use mfdk_describe::describe::Component;
use mfdk_describe::reduce::EntryPoints;
use mfdk_describe::signal::{Snapshot, restore};
use mfdk_describe::tick::{Entry, Tick};
use mfdk_mxl::domain::Domain;
use mfdk_replica::Error;
use mfdk_replica::admission::Admitted;
use mfdk_replica::decide::Stage;
use mfdk_replica::entry::CommandId;
use mfdk_replica::join::{
    Attempts, Budget, Core, CoreRefused, CoreRequest, Failed, Pace, Replay, Retry,
};
use mfdk_replica::net::CoreCall;
use mfdk_replica::store::Store;
use mfdk_rt::clock::Clock;
use mfdk_rt::donor::{self, Donor};
use mfdk_rt::fault::{self, Armed, Id, Recorded};
use mfdk_rt::halt::Halts;
use mfdk_rt::handoff::{self, Giver, Offer};
use mfdk_rt::host::{Class3, Signal};
use mfdk_rt::lane::ReplayLane;
use mfdk_rt::params::Change;
use mfdk_rt::replay::{self, Attempt, End, Log};
use mfdk_rt::schedule::Schedule;
use mfdk_time::Mxl;
use tokio::sync::mpsc::Receiver;
use tokio::sync::mpsc::error::TryRecvError;

use crate::exit::{self, Exit};
use crate::inputs::{Fit, InputChanges};
use crate::reducer::Reduction;
use crate::replica::Replica;

/// How often the donor looks for a request, and for the tick thread's
/// copy while one is out.
const POLL: Duration = Duration::from_millis(1);

/// A donor with the calls it answers, a joiner's way to the tick thread
/// with the largest state it takes, and a reset plan's.
type HandOver<F> = (
    Option<(Donor, Receiver<CoreCall>)>,
    Option<(Giver<F>, usize)>,
    Option<Giver<F>>,
);

/// Makes `signal` the class-3 one of `replica`, which copies its state for
/// a peer's core request, takes the set's state over where it joins, and
/// swaps the reducer's `Default` state in on a reset plan, all on the tick
/// thread.
pub(crate) fn hand_over<F: Entry + Default>(
    r: &Replica,
    component: &Value,
    signal: &mut Signal<F>,
) -> HandOver<F> {
    let max = component["state"]["signalMaxBytes"].as_u64().unwrap_or(0) as usize;
    let (d, copier) = donor::donor(max);
    let (giver, taker) = handoff::slot();
    let joining = (!r.built.load(Ordering::Acquire)).then_some((giver, max));
    let (plans, reset) = handoff::slot();
    *signal = Signal::class3(Class3 {
        copier,
        taker,
        reset,
        snapshot: F::mfdk_signal,
        built: r.built.clone(),
    });
    let (cores, calls) = tokio::sync::mpsc::channel(1);
    r.donate(cores, max);
    (Some((d, calls)), joining, Some(plans))
}

/// Answers the core requests `calls` brings, one at a time, until `stop`:
/// refused as not built while `built` is false or the tick thread's last
/// tick `halted`, which the joiner retries later or at another donor, else
/// with the copy the
/// tick thread makes through `donor` at the first tick boundary the
/// request's horizon admits, encoded under `compute_version`, or refused
/// as too large for a state above the declared size. A copy asked for is
/// taken even when its joiner gave up, so the buffer is back for the next
/// request.
pub fn donate(
    calls: &mut Receiver<CoreCall>,
    donor: &mut Donor,
    compute_version: u32,
    (built, halted): (&AtomicBool, &AtomicBool),
    stop: &AtomicBool,
) {
    while !stop.load(Ordering::Acquire) {
        let call = match calls.try_recv() {
            Ok(call) => call,
            Err(TryRecvError::Empty) => {
                thread::sleep(POLL);
                continue;
            }
            Err(TryRecvError::Disconnected) => return,
        };
        // A donor halted at a fault copies only once a tick settles
        // unhalted, which may take until a command applies, and never comes
        // where its state lacks a command that stands.
        if !built.load(Ordering::Acquire) || halted.load(Ordering::Acquire) {
            let _ = call.answer.send(Err(CoreRefused::NotBuilt));
            continue;
        }
        // The last call's copy was taken before it was answered, so the
        // buffer is back. A donor that finds it out broke that invariant:
        // its thread ends with exit 70, which the process ends with.
        if !donor.request(call.request.horizon) {
            let broken = Exit::new(exit::INVARIANT, "a donor copies one core at a time");
            std::panic::panic_any(broken);
        }
        let answer = loop {
            if stop.load(Ordering::Acquire) {
                return;
            }
            if let Some(copied) = donor.copied() {
                break match copied {
                    Ok(c) => Ok(Core {
                        k0: c.k0,
                        next: c.next,
                        compute_version,
                        bytes: c.bytes.to_vec(),
                    }),
                    Err(e) => Err(CoreRefused::TooLarge { bytes: e.bytes }),
                };
            }
            thread::sleep(POLL);
        };
        let _ = call.answer.send(answer);
    }
}

/// The replay's copy of the commands: those it takes for each tick reduce
/// its own state, and its params are derived from that state, as the live
/// reducer does.
pub struct Reducing<'a, 'r, F: Component> {
    replay: Replay,
    /// The copy's state, loaded from the seed's product.
    reduction: &'a mut Reduction<'r, F>,
    /// The params of the tick advanced to last, if `derive` gave any.
    params: Option<F::Params>,
    /// The params were derived from the state as it is, on a tick not
    /// halted.
    derived: bool,
    /// Whether the commands halt the tick advanced to last.
    halts: bool,
    /// The boundary of the tick advanced to last.
    start: u64,
    /// The copy's [`Replay::resets`] the state was loaded at.
    resets: u64,
    /// The command applied last before the tick advanced to last, and
    /// those that tick applied.
    last: Option<Id>,
    ids: Vec<Id>,
}

impl<'a, 'r, F> Reducing<'a, 'r, F>
where
    F: EntryPoints,
    F::State: Clone + PartialEq,
{
    /// The copy of `replay`'s commands, its state loaded into `reduction`
    /// from the product `replay` was seeded with.
    pub fn new(replay: Replay, reduction: &'a mut Reduction<'r, F>) -> Result<Self, Error> {
        let mut reducing = Reducing {
            resets: replay.resets(),
            replay,
            reduction,
            params: None,
            derived: false,
            halts: false,
            start: 0,
            last: None,
            ids: Vec::new(),
        };
        reducing.load()?;
        Ok(reducing)
    }

    /// Loads the state from the copy's product, as the live reducer does
    /// whenever its timeline replaced it.
    fn load(&mut self) -> Result<(), Error> {
        let loaded = self.reduction.load(self.replay.product().1);
        loaded.map_err(|e| Error::StateUndecodable(e.to_string()))?;
        (self.resets, self.derived) = (self.replay.resets(), false);
        Ok(())
    }

    /// Applies the entries `store` holds through index `through`
    /// ([`Replay::catch_up`]).
    pub fn catch_up(&mut self, store: &Store, through: u64) -> Result<(), Failed> {
        self.replay.catch_up(store, through)
    }

    /// What became of each command in the copy since the last call, in
    /// the order it was recorded ([`Replay::take_outcomes`]).
    pub fn take_outcomes(&mut self) -> Vec<(u64, CommandId, Admitted)> {
        self.replay.take_outcomes()
    }

    /// The params of the tick advanced to last; `None` when the commands
    /// halt it.
    pub fn params(&self) -> Option<&F::Params> {
        self.params.as_ref().filter(|_| !self.halts)
    }

    /// Takes the commands of the tick starting at `start`, as
    /// [`Replay::advance`] does with `live`, `unresolved` and `committed`,
    /// reduces the state with them and derives the params: false while
    /// the tick cannot be taken yet. As on the live reducer, the state is
    /// loaded again once the copy's product was replaced, a halted tick
    /// gets no params, and the next one not halted derives them again.
    /// Each `reduce` and `derive` call is entered on `armed`, if given.
    /// Fails on a replaced product that does not decode ([`Failed::Exit`])
    /// and on a fault in `reduce` or an error in `derive`, which the set
    /// may not share ([`Failed::Fault`]).
    pub fn advance(
        &mut self,
        start: u64,
        live: u64,
        unresolved: impl Fn(u64) -> bool,
        committed: impl FnOnce() -> u64,
        mut armed: Option<&mut Armed<'_>>,
    ) -> Result<bool, Failed> {
        if self.replay.resets() != self.resets {
            self.load().map_err(Failed::Exit)?;
        }
        let last = self.replay.last().map(|id| id.0);
        let (reduction, mut changed, mut faulted) = (&mut *self.reduction, false, false);
        let entered = armed.as_deref_mut().map(|a| (a, start, last));
        let taken = self
            .replay
            .advance(start, live, unresolved, committed, |due| {
                let reduced = reduction.reduce(due, entered);
                changed = reduced.state.is_some();
                faulted = reduced.fault.is_some();
                reduced
            });
        let Some(applied) = taken else {
            return Ok(false);
        };
        if faulted {
            let stage = Stage::Reduce;
            return Err(Failed::Fault { stage, at: start });
        }
        self.last = last;
        self.ids.clear();
        self.ids.extend(applied.iter().map(|(_, e)| e.id.0));
        // The tick thread's own test, over the same commands state.
        let halts = |replay: &Replay| Halts::new(replay.halt_intervals()).halts(start);
        if changed || halts(&self.replay) {
            self.derived = false;
        }
        if !self.derived && !halts(&self.replay) {
            let _call = armed.map(|a| a.enter(fault::Stage::Derive, start, last, &self.ids));
            match self.reduction.derive() {
                Ok(params) => (self.params, self.derived) = (Some(params), true),
                Err(_) => {
                    let stage = Stage::Derive;
                    return Err(Failed::Fault { stage, at: start });
                }
            }
        }
        self.halts = halts(&self.replay);
        self.start = start;
        Ok(true)
    }
}

/// The replay's copy of the command log ([`Log`]) over a [`Replay`] of
/// the replica's store.
struct Copy<'a, 'r, F: Component> {
    replica: &'a Replica,
    inputs: InputChanges,
    fit: Fit,
    commands: Reducing<'a, 'r, F>,
    budget: Budget,
    /// Set once the budget judged the replay to keep it.
    kept: &'a Cell<bool>,
}

impl<F> Copy<'_, '_, F>
where
    F: EntryPoints,
    F::State: Clone + PartialEq,
{
    fn prime(
        &mut self,
        tick: (u64, u64),
        history: &mut mfdk_rt::lane::Replayed<'_, '_, '_, '_>,
    ) -> Result<(), Failed> {
        self.commands
            .catch_up(&self.replica.store, self.replica.horizon().1)?;
        let fit = self.update(tick);
        let observed = self.commands.replay.observed();
        self.budget.history =
            history.reach_by(|i, _, local| self.inputs.reach(i, local, observed, tick.1, fit));
        Ok(())
    }

    fn update(&mut self, tick: (u64, u64)) -> Fit {
        update::<F>(
            &mut self.inputs,
            self.replica,
            self.commands.reduction.config,
            self.commands.replay.observed(),
            tick,
            self.fit,
        )
    }
}

impl<F> Log for Copy<'_, '_, F>
where
    F: EntryPoints,
    F::State: Clone + PartialEq,
{
    type Params = F::Params;
    type Failed = Failed;

    fn advance(
        &mut self,
        k: u64,
        start: u64,
        armed: Option<&mut Armed<'_>>,
    ) -> Result<bool, Failed> {
        let r = self.replica;
        let unresolved = r.exchange.with(|c, now| c.unresolved_anywhere(now));
        // A replay takes no tick the live reducer has not reduced through,
        // and none before it holds every entry the live reducer took
        // commands from.
        let (live, applied) = r.horizon();
        self.commands.catch_up(&r.store, applied)?;
        let unresolved = |index| unresolved.contains(&index);
        let advanced = self
            .commands
            .advance(start, live, unresolved, || applied, armed)?;
        if advanced {
            self.update((k, start));
        }
        Ok(advanced)
    }

    fn params(&self) -> &F::Params {
        // A tick whose `derive` faulted halts, and is not processed.
        let params = self.commands.params();
        params.expect("the params of a tick not halted")
    }

    fn applied(&self) -> (Option<Id>, &[Id]) {
        (self.commands.last, &self.commands.ids)
    }

    fn halts(&self) -> bool {
        self.commands.halts
    }

    fn ran(&mut self) {
        let c = &mut self.commands;
        c.replay.ran(c.start);
    }

    fn change(&mut self, _: u64) -> Option<Change> {
        self.inputs.pop()
    }

    fn keeps_pace(&self, ticks: u64, input: u64, wall: u64) -> bool {
        let pace = self.budget.judge(ticks, input, wall);
        if pace == Pace::Keeping {
            self.kept.set(true);
        }
        pace != Pace::TooSlow
    }
}

/// What a class-3 joiner's replay runs on.
pub struct Joiner<'a, 'd, 'l, F: Component> {
    pub replica: &'a Replica,
    pub schedule: &'a Schedule<Mxl<'l>>,
    /// The lane input specs and followed output essences for each attempt.
    pub inputs: InputChanges,
    pub lane: ReplayLane<'d, 'l>,
    /// A libmxl instance of the replay's own on the lane's domain.
    pub domain: &'a Domain<'l>,
    pub giver: Giver<F>,
    /// What reduces the copy's state, loaded anew on each attempt.
    pub reduction: Reduction<'a, F>,
    /// The declared largest signal state.
    pub max: usize,
    /// Holds the start series while the replay is judged too slow.
    pub obs: &'a crate::obs::Obs,
}

/// How one attempt ended, past the copy's failures.
enum Attempted {
    /// The tick thread took the state at this tick.
    Handed(u64),
    Stopped,
    /// No seed yet: the joiner waits for a snapshot.
    Unseeded,
    /// The next tick has no instants on the timeline.
    Timeline,
}

/// Joins: attempts until the tick thread takes the replayed state, then
/// marks the replica built. Ends at `stop`, once a reset plan closed the
/// hand-off ([`mfdk_rt::handoff::Taker::close`]), or on an end no attempt
/// retries: `Err` with the exit of a copy that refused an entry, `Ok`
/// for a core refused for good, after which the replica stays unbuilt.
pub fn join<F>(
    j: &mut Joiner<'_, '_, '_, F>,
    clock: &impl Clock,
    stop: &AtomicBool,
) -> Result<(), Exit>
where
    F: Entry + EntryPoints + Default,
    F::State: Clone + PartialEq,
{
    let mut attempts = Attempts::new(history(j, clock.now()));
    let record = j.replica.record.arm();
    let mut armed = record.map_err(|e| Exit::error(format!("fault record: {e}")))?;
    armed.replaying();
    let mut wait = Duration::ZERO;
    let mut too_slow = false;
    // The boundary of the tick the last attempt's copy faulted in.
    let mut faulted = None;
    let mut waits = None;
    loop {
        if !pause(wait, stop) || j.giver.closed() {
            return Ok(());
        }
        wait = POLL;
        let requested = clock.now();
        let kept = Cell::new(false);
        let attempted = logged_attempt(&mut waits, log::logger(), || {
            attempt(j, requested, faulted, &kept, &mut armed, clock, stop)
        });
        j.replica.exchange.with(|c, _| c.set_filling(false));
        if let Some(outcome) = resync(&attempted) {
            j.obs.resynced(outcome);
        }
        let failed = match attempted {
            Ok(Attempted::Handed(at)) => {
                let start = j.schedule.times(at).map_or(0, |t| t.start);
                j.replica.exchange.with(|c, _| c.took_state(start));
                log::log(
                    events::REPLICA_JOINED,
                    &format!("joined, the replayed state taken at tick {at}"),
                    json!({"tick": at}),
                );
                return Ok(());
            }
            Ok(Attempted::Stopped) => return Ok(()),
            Ok(Attempted::Unseeded) => continue,
            Ok(Attempted::Timeline) => return Err(Exit::error("no replayed tick on the timeline")),
            Err(failed) => failed,
        };
        if let Failed::Fault { stage, at } = failed {
            faulted = Some(at);
            let stage = stage.as_str();
            let tick = j.schedule.tick_from(at);
            log::log(
                events::REPLICA_REPLAY_FAULT,
                &format!(
                    "the replay faulted in {stage} at tick {tick}; the next attempt starts past it"
                ),
                json!({"stage": stage, "tick": tick}),
            );
        }
        if kept.get() {
            attempts.kept();
        }
        let snapshot = matches!(failed, Failed::SnapshotDue);
        // An input whose flow opened since the join began bounds it now.
        attempts.set_history(history(j, clock.now()));
        let retry = attempts.failed(&failed, requested, clock.now());
        tell_too_slow(&attempts, &mut too_slow, j.obs);
        match retry {
            Retry::Saved => {}
            Retry::After(after) => wait = after,
            Retry::Never => return given_up(failed),
        }
        // An attempt seeded before the store saved the snapshot that came
        // due would fail at its first append.
        while snapshot && j.replica.store.snapshot_due() {
            if !pause(POLL, stop) {
                return Ok(());
            }
        }
    }
}

/// Exports and logs whether the join's replay is too slow, when that is no
/// longer what `told` holds.
fn tell_too_slow(attempts: &Attempts, told: &mut bool, obs: &crate::obs::Obs) {
    let too_slow = attempts.too_slow();
    if too_slow == *told {
        return;
    }
    *told = too_slow;
    obs.replay_too_slow(too_slow);
    log::log(
        events::REPLICA_REPLAY_TOO_SLOW,
        &format!("replay_too_slow {too_slow}"),
        json!({"too_slow": too_slow}),
    );
}

/// What a join attempt waits on before it tries again.
#[derive(PartialEq)]
enum Waits {
    /// A seed: [`Attempted::Unseeded`].
    Seed,
    /// The end of a failure of this kind.
    Failed(std::mem::Discriminant<Failed>),
}

/// Report the first wait and each change of cause, never a terminal end.
fn logged_attempt(
    last: &mut Option<Waits>,
    logger: &log::Logger,
    run: impl FnOnce() -> Result<Attempted, Failed>,
) -> Result<Attempted, Failed> {
    let result = run();
    let cause = match &result {
        Ok(Attempted::Unseeded) => Waits::Seed,
        Err(f) if f.retries() => Waits::Failed(std::mem::discriminant(f)),
        _ => return result,
    };
    if last.as_ref() != Some(&cause) {
        let why = match &result {
            Err(f) => format!("{f:?}"),
            Ok(_) => {
                "the store holds no snapshot to replay from and not the log from its start".into()
            }
        };
        logger.log(
            events::REPLICA_JOIN_WAIT,
            &format!("join waits: {why}"),
            json!({"cause": why}),
        );
        *last = Some(cause);
    }
    result
}

/// The outcome an attempt counts under; one that waits for its seed or is
/// stopped has none.
fn resync(attempted: &Result<Attempted, Failed>) -> Option<&'static str> {
    match attempted {
        Ok(Attempted::Handed(_)) => Some("completed"),
        Ok(Attempted::Stopped | Attempted::Unseeded) => None,
        Ok(Attempted::Timeline) | Err(_) => Some("failed"),
    }
}

/// How a join that retries no more ends: the process exits with the code
/// of an error in the replicated timeline, which every replica meets
/// alike; a core refused for good leaves this replica unbuilt.
fn given_up(failed: Failed) -> Result<(), Exit> {
    match failed {
        Failed::Exit(e) => Err(Exit::new(e.exit_code(), e.to_string())),
        failed => {
            log::log(
                events::REPLICA_CORE_REFUSED,
                &format!("core refused for good ({failed:?}): not built"),
                Value::Null,
            );
            Ok(())
        }
    }
}

/// Sleeps `wait` in steps of [`POLL`]; false once `stop` is set.
fn pause(wait: Duration, stop: &AtomicBool) -> bool {
    let until = std::time::Instant::now() + wait;
    loop {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return true;
        }
        thread::sleep(left.min(POLL));
    }
}

fn update<F: EntryPoints>(
    inputs: &mut InputChanges,
    replica: &Replica,
    config: &F::Config,
    observed: &mfdk_replica::observe::Observed,
    tick: (u64, u64),
    mut fit: Fit,
) -> Fit {
    fit.m = observed.timing_at(tick.1).map_or(fit.m, |t| t.m);
    let own: Vec<_> = replica
        .seen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|s| s.def.clone())
        .collect();
    inputs.at(
        observed,
        tick,
        &own,
        |spec, def| F::accept(&spec.name, def, config),
        fit,
    );
    fit
}

fn history<F: EntryPoints>(j: &mut Joiner<'_, '_, '_, F>, now: u64) -> u64 {
    let fit = Fit::new(j.schedule, j.schedule.timing().margin);
    let observed = j.replica.commands.get().observed().clone();
    let mut inputs = j.inputs.replay();
    let fit = update::<F>(
        &mut inputs,
        j.replica,
        j.reduction.config,
        &observed,
        (0, now),
        fit,
    );
    j.lane
        .history(j.domain)
        .reach_by(|i, _, local| inputs.reach(i, local, &observed, now, fit))
}

/// The core `replay` asks a donor for. After a crash an earlier run's
/// replay thread recorded, `recorded`, or a fault an earlier attempt's
/// copy caught at boundary `faulted`, the horizon is past that tick, so
/// the copy starts after it and does not run it again; it takes its halts
/// from the log and the core, as its donor does.
pub fn core_request(
    replay: &Replay,
    recorded: Option<&Recorded>,
    faulted: Option<u64>,
) -> CoreRequest {
    let mut request = replay.request();
    let call = recorded.and_then(|f| f.call.as_ref());
    let crashed = call.filter(|c| c.replay).map(|c| c.tick);
    for at in [crashed, faulted].into_iter().flatten() {
        request.horizon = request.horizon.max(at + 1);
    }
    request
}

/// One attempt: seeds, takes a core, installs it on a fresh `Default`
/// state, and replays from the tick after it. `kept` is set once the
/// replay was judged to keep its budget.
fn attempt<F>(
    j: &mut Joiner<'_, '_, '_, F>,
    requested: u64,
    faulted: Option<u64>,
    kept: &Cell<bool>,
    armed: &mut Armed<'static>,
    clock: &impl Clock,
    stop: &AtomicBool,
) -> Result<Attempted, Failed>
where
    F: Entry + EntryPoints + Default,
    F::State: Clone + PartialEq,
{
    let Some(replay) = j.replica.seed().map_err(Failed::Exit)? else {
        return Ok(Attempted::Unseeded);
    };
    // A seed whose state does not decode fails before a donor copies.
    let request = core_request(&replay, j.replica.recorded.as_ref(), faulted);
    let commands = Reducing::new(replay, &mut j.reduction).map_err(Failed::Exit)?;
    let core = j.replica.core(request, j.max, stop)?;
    j.replica.exchange.with(|c, _| c.set_filling(true));
    core.check(F::COMPUTE_VERSION)?;
    let state = install(&core.bytes, F::mfdk_signal)?;
    let started = clock.now();
    let inputs = j.lane.inputs().to_vec();
    let fit = Fit::new(j.schedule, j.schedule.timing().margin);
    let mut replayed = j.lane.history(j.domain);
    let mut log = Copy {
        replica: j.replica,
        inputs: j.inputs.replay(),
        fit,
        commands,
        budget: Budget {
            prepared: started.saturating_sub(requested),
            lag: started.saturating_sub(core.next),
            history: u64::MAX,
        },
        kept,
    };
    log.prime((core.k0 + 1, core.next), &mut replayed)?;
    let mut a = Attempt {
        schedule: j.schedule,
        inputs: &inputs,
        log,
        history: replayed,
        started,
        armed: Some(armed),
    };
    let offer = Offer {
        at: core.k0 + 1,
        state,
    };
    let process = |f: &mut F, t: &mut Tick<'_>, p: &F::Params| f.mfdk_process(t, p);
    ended(replay::run(
        &mut a,
        offer,
        process,
        |state| {
            if let Some(s) = F::mfdk_signal(state) {
                s.prefault();
            }
        },
        &mut j.giver,
        clock,
        stop,
    ))
}

/// A `Default` signal state, touched once off RT, so the tick thread that
/// takes it over in a reset plan takes no page fault on it.
pub fn fresh<F: Entry + Default>() -> Box<F> {
    let mut state = Box::<F>::default();
    if let Some(s) = F::mfdk_signal(&mut state) {
        s.prefault();
    }
    state
}

/// A core's state on a fresh `Default`, which `restore` partly overwrites
/// when it refuses the bytes, so the next attempt starts on another.
fn install<S: Default>(
    bytes: &[u8],
    snapshot: fn(&mut S) -> Option<&mut dyn Snapshot>,
) -> Result<Box<S>, Failed> {
    let mut state = Box::<S>::default();
    let signal = snapshot(&mut state).ok_or(Failed::Refused)?;
    restore(signal, bytes).map_err(|_| Failed::Refused)?;
    Ok(state)
}

/// How a replay's end goes on: a hand-off or a stop ends the join, every
/// other end fails the attempt.
fn ended(end: End<Failed>) -> Result<Attempted, Failed> {
    match end {
        End::Handed { at } => Ok(Attempted::Handed(at)),
        // The process is stopping, or a reset plan closed the giver: no
        // attempt follows on it.
        End::Stopped { .. } => Ok(Attempted::Stopped),
        End::TooSlow => Err(Failed::TooSlow),
        End::Failed(failed) => Err(failed),
        End::Apart { tick, input } => Err(Failed::Apart { tick, input }),
        End::Fpenv { tick } => Err(Failed::Fpenv { tick }),
        End::Fault { at } => Err(Failed::Fault {
            stage: Stage::Process,
            at,
        }),
        End::Timeline => Ok(Attempted::Timeline),
    }
}

#[cfg(test)]
mod tests {
    use crate::common::logged::logged;
    use crate::obs::tests::{obs, value};
    use std::time::Instant;

    use mfdk_replica::join::CoreRequest;
    use mfdk_rt::donor::{Copier, donor};
    use tokio::sync::{mpsc, oneshot};

    use super::*;

    /// A donor thread over `max` bytes, `built` or not, with the tick
    /// thread's end of its copies.
    fn running(
        max: usize,
        built: bool,
        test: impl FnOnce(&mpsc::Sender<CoreCall>, &mut Copier, &AtomicBool),
    ) {
        let (mut d, mut copier) = donor(max);
        let (cores, mut calls) = mpsc::channel(1);
        let (built, stop) = (AtomicBool::new(built), AtomicBool::new(false));
        let halted = AtomicBool::new(false);
        thread::scope(|s| {
            s.spawn(|| donate(&mut calls, &mut d, 7, (&built, &halted), &stop));
            // Set on the way out, also of a failed test, so the scope ends.
            let _stop = Stopping(&stop);
            test(&cores, &mut copier, &halted);
        });
    }

    struct Stopping<'a>(&'a AtomicBool);

    impl Drop for Stopping<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    /// Asks for a core with the horizon of tick `k0 + 1`'s start, 10 ns a
    /// tick, and runs the boundary after tick `k0`, copying `state`, until
    /// the answer comes.
    fn ask(
        cores: &mpsc::Sender<CoreCall>,
        copier: &mut Copier,
        k0: u64,
        state: &Vec<u32>,
    ) -> Result<Core, CoreRefused> {
        let next = (k0 + 1) * 10;
        let (answer, mut rx) = oneshot::channel();
        let request = CoreRequest { horizon: next };
        cores.blocking_send(CoreCall { request, answer }).unwrap();
        let stuck = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(Instant::now() < stuck, "no answer");
            copier.copy(k0, next, state);
            match rx.try_recv() {
                Ok(answer) => return answer,
                Err(oneshot::error::TryRecvError::Empty) => thread::sleep(POLL),
                Err(e) => panic!("{e}"),
            }
        }
    }

    // The core is the tick thread's copy at the boundary the request
    // admits, under the donor's compute version; the next request is
    // answered again, on the same buffer.
    #[test]
    fn a_core_is_the_copy_at_the_requested_horizon() {
        running(64, true, |cores, copier, _| {
            let state = vec![3, 1, 4];
            let core = ask(cores, copier, 2, &state).unwrap();
            assert_eq!((core.k0, core.next, core.compute_version), (2, 30, 7));
            let mut restored: Vec<u32> = Vec::new();
            mfdk_describe::signal::restore(&mut restored, &core.bytes).unwrap();
            assert_eq!(restored, state);
            assert!(ask(cores, copier, 0, &state).is_ok());
        });
    }

    // A donor copies one core at a time, and the last call's copy was
    // taken before it was answered. A donor that finds its buffer out on a
    // request broke that invariant, and its thread ends with exit 70.
    #[test]
    fn a_donor_whose_buffer_is_out_ends_with_exit_70() {
        let (mut d, _copier) = donor(64);
        assert!(d.request(10));
        let (cores, mut calls) = mpsc::channel(1);
        let (built, halted, stop) = (
            AtomicBool::new(true),
            AtomicBool::new(false),
            AtomicBool::new(false),
        );
        let (answer, _answered) = oneshot::channel();
        let request = CoreRequest { horizon: 10 };
        cores.blocking_send(CoreCall { request, answer }).unwrap();
        let ended = thread::scope(|s| {
            let h = s.spawn(|| donate(&mut calls, &mut d, 7, (&built, &halted), &stop));
            // The deadline only ends a stuck test.
            let deadline = Instant::now() + Duration::from_secs(30);
            while !h.is_finished() && Instant::now() < deadline {
                thread::sleep(POLL);
            }
            stop.store(true, Ordering::Release);
            h.join()
        });
        let exit = ended.unwrap_err().downcast::<Exit>().unwrap();
        assert_eq!(exit.code, exit::INVARIANT);
    }

    // A donor whose last tick halted at a fault refuses for now rather
    // than hold the joiner until a tick settles unhalted; it answers
    // again once one does.
    #[test]
    fn a_donor_halted_at_a_fault_refuses_until_a_tick_settles_unhalted() {
        running(64, true, |cores, copier, halted| {
            halted.store(true, Ordering::Release);
            let refused = ask(cores, copier, 0, &vec![1]);
            assert!(matches!(refused, Err(CoreRefused::NotBuilt)), "{refused:?}");
            halted.store(false, Ordering::Release);
            assert!(ask(cores, copier, 0, &vec![1]).is_ok());
        });
    }

    // A replica whose state is not the set's has no core to give.
    #[test]
    fn a_replica_not_built_refuses() {
        running(64, false, |cores, copier, _| {
            let refused = ask(cores, copier, 0, &vec![1]);
            assert!(matches!(refused, Err(CoreRefused::NotBuilt)), "{refused:?}");
        });
    }

    // A state above the declared size is refused with its size, and the
    // donor answers the next request.
    #[test]
    fn a_state_above_the_declared_size_is_refused_as_too_large() {
        running(32, true, |cores, copier, _| {
            let large = vec![0u32; 64];
            let refused = ask(cores, copier, 0, &large);
            assert!(matches!(refused, Err(CoreRefused::TooLarge { bytes }) if bytes > 32));
            let again = ask(cores, copier, 0, &vec![1]);
            assert!(again.is_ok(), "{again:?}");
        });
    }

    // A core installs on a fresh state; bytes that do not decode, or a
    // state that copies nothing, refuse the core for good.
    #[test]
    fn a_core_installs_on_a_fresh_state_or_is_refused() {
        let mut bytes = [0; 64];
        let n = mfdk_describe::signal::copy(&vec![5u32, 6], &mut bytes).unwrap();
        fn some(s: &mut Vec<u32>) -> Option<&mut dyn Snapshot> {
            Some(s)
        }
        fn none(_: &mut Vec<u32>) -> Option<&mut dyn Snapshot> {
            None
        }
        assert_eq!(*install(&bytes[..n], some).unwrap(), [5, 6]);
        let short = install(&bytes[..n - 1], some);
        assert!(matches!(short, Err(Failed::Refused)));
        assert!(matches!(install(&bytes[..n], none), Err(Failed::Refused)));
    }

    // A hand-off and a stop end the join; every other end of the replay
    // fails the attempt as the joiner's backoff counts it.
    #[test]
    fn each_end_of_a_replay_goes_on_as_the_join_counts_it() {
        assert!(matches!(
            ended(End::Handed { at: 9 }),
            Ok(Attempted::Handed(9))
        ));
        assert!(matches!(
            ended(End::Stopped { out: Some(9) }),
            Ok(Attempted::Stopped)
        ));
        assert!(matches!(ended(End::Timeline), Ok(Attempted::Timeline)));
        assert!(matches!(ended(End::TooSlow), Err(Failed::TooSlow)));
        assert!(matches!(
            ended(End::Failed(Failed::NoCore)),
            Err(Failed::NoCore)
        ));
        let apart = ended(End::Apart { tick: 3, input: 1 });
        assert!(matches!(apart, Err(Failed::Apart { tick: 3, input: 1 })));
        assert!(matches!(
            ended(End::Fpenv { tick: 4 }),
            Err(Failed::Fpenv { tick: 4 })
        ));
    }

    // A replay that meets an entry this binary cannot read exits with the
    // error's code, as a start on the same log does: 78 for an entry it
    // cannot read, 70 for an admission the log broke. A refused core does
    // not end the process.
    #[test]
    fn a_join_that_gives_up_exits_only_on_a_timeline_error() {
        if let Some(log) =
            logged("class3::tests::a_join_that_gives_up_exits_only_on_a_timeline_error")
        {
            let refused = json!({"msg": "core refused for good (Refused): not built"});
            assert_eq!(log.of("replica.core_refused"), [refused]);
            return;
        }
        let digest = mfdk_replica::Error::UnknownDigest {
            command: "set".into(),
        };
        let exit = given_up(Failed::Exit(digest)).unwrap_err();
        assert_eq!(exit.code, 78);
        let admission = mfdk_replica::Error::Admission("a slot of another key".into());
        let exit = given_up(Failed::Exit(admission)).unwrap_err();
        assert_eq!(exit.code, 70);
        assert!(given_up(Failed::Refused).is_ok());
    }

    // A replay is told too slow once, and told again when an attempt that
    // kept pace then failed.
    #[test]
    fn a_replay_is_told_too_slow_as_that_changes() {
        if let Some(log) = logged("class3::tests::a_replay_is_told_too_slow_as_that_changes") {
            let told = [
                json!({"msg": "replay_too_slow true", "too_slow": true}),
                json!({"msg": "replay_too_slow false", "too_slow": false}),
            ];
            assert_eq!(log.of("replica.replay_too_slow"), told);
            return;
        }
        let o = obs("lockstep");
        let mut attempts = Attempts::new(u64::MAX);
        let mut told = false;
        let mut after = |failed, kept| {
            if kept {
                attempts.kept();
            }
            attempts.failed(&failed, 0, 1);
            tell_too_slow(&attempts, &mut told, &o);
            value(
                &o.registry.render(),
                "mfdk_replica_start_held{reason=\"replay_too_slow\"}",
            )
        };
        assert_eq!(after(Failed::NoCore, false), 0.0);
        assert_eq!(after(Failed::TooSlow, false), 1.0);
        assert_eq!(after(Failed::TooSlow, false), 1.0);
        assert_eq!(after(Failed::NoCore, true), 0.0);
    }

    // A resync counts once it is over: neither a wait for the seed nor the
    // process's stop is one.
    #[test]
    fn a_resync_counts_by_how_its_attempt_ended() {
        assert_eq!(resync(&Ok(Attempted::Handed(9))), Some("completed"));
        assert_eq!(resync(&Err(Failed::TooSlow)), Some("failed"));
        assert_eq!(resync(&Ok(Attempted::Timeline)), Some("failed"));
        assert_eq!(resync(&Ok(Attempted::Unseeded)), None);
        assert_eq!(resync(&Ok(Attempted::Stopped)), None);
    }

    // A join that keeps failing alike logs its cause once, and again each
    // time the cause changes.
    #[test]
    fn a_join_logs_what_it_waits_on_once_per_change() {
        let mut last = None;
        let file = tempfile::NamedTempFile::new().unwrap();
        let logger = log::Logger::new(Box::new(file.reopen().unwrap()));
        for result in [
            Ok(Attempted::Unseeded),
            Ok(Attempted::Unseeded),
            Err(Failed::NoCore),
            Err(Failed::NoCore),
            Err(Failed::Fpenv { tick: 3 }),
            Err(Failed::Fpenv { tick: 4 }),
            Ok(Attempted::Unseeded),
            Err(Failed::Refused),
        ] {
            let _ = logged_attempt(&mut last, &logger, || result);
        }
        let lines = std::fs::read_to_string(file.path()).unwrap();
        let records: Vec<Value> = lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 4, "{lines}");
        assert!(
            records
                .iter()
                .all(|r| r["event"] == "replica.join_wait" && r["level"] == "warn")
        );
        assert!(
            records[0]["cause"]
                .as_str()
                .unwrap()
                .contains("no snapshot")
        );
        assert_eq!(records[1]["cause"], "NoCore");
        assert_eq!(records[2]["cause"], "Fpenv { tick: 3 }");
        assert_eq!(records[3]["cause"], records[0]["cause"]);
    }
}

#[cfg(test)]
#[path = "replay_test.rs"]
mod replay_test;
