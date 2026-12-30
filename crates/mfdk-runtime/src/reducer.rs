//! The live reducer of a replica: the one thread that runs `reduce` and
//! `derive` on its live state, and the only producer of the params its
//! tick thread reads.
//!
//! ```text
//! log apply (control runtime)      reducer thread                   tick thread
//!   admission, files each    -->   at T(k)'s apply deadline:
//!   admitted command in the        lock: Commands::take(T(k))
//!   timeline (Commands)            by (apply point, log index,
//!                                    position): from_args, apply
//!                                  lock: Commands::record
//!                                  derive, if the state changed,
//!                                    was loaded or a halt ended
//!                                  push Slot { from: k } -------->  take(k)
//!                                    (no params: halted, withheld)  process
//!                                  cover k + 1
//! ```
//!
//! The log's apply and the reducer meet in the replica's command timeline:
//! the log files each admitted command under its apply point, and the
//! reducer takes the commands out once its own apply deadline for a tick's
//! start, `T(k) - (w + 2g)`, has passed. By then the entries that apply
//! at or before `T(k)` are final on this replica: one whose commit it did
//! not know in time is unresolved, and the reducer holds its commands
//! until the leader decides it. The timeline is locked only to take the
//! commands out and to record the state they lead to; `reduce` and
//! `derive` run with it unlocked, so the log's apply, snapshots and the
//! fence's decider never wait on those. `accept`, the function's check of
//! a flow's format, is the one call of its code with the timeline locked,
//! once per new flow. The control runtime
//! never runs `reduce`, `derive` or `process`.
//!
//! The live state starts from the state the store's newest snapshot
//! recorded, or from `Default` when the store holds none, and is advanced
//! once per tick boundary from there. A snapshot install, or the restore
//! after a fault Void, replaces the timeline's state; the reducer then
//! loads it and reduces it again one tick boundary at a time, each at
//! which a command or a Void applies, up to the tick it reduces next, so a
//! fault at a later tick falls on the commands of that tick alone. A tick
//! the timeline halts, or one that starts before the boundary of a state
//! just loaded, gets no params: the tick thread withholds it without
//! processing it. After a fault Void the timeline halts every tick up to
//! the Void's apply point A_v, so the params derived from the restored
//! state take over at A_v's tick.
//!
//! A group a restart empty formed starts at the start tick i its
//! `Restart` entry names: the first tick that starts at or after the
//! entry's apply point. A reducer that knows the entry by its step for i
//! withholds every tick before i and pushes one reset plan at i: the
//! params derived at i and, on a class-3 replica, a `Default` signal
//! state, which the tick thread swaps in at i whether it was built or not
//! ([`mfdk_rt::host::Class3`]). Every replica that reset at i runs from
//! the same state. A reducer that steps i before it knows the entry has
//! passed i and resets nothing: its class-3 replica stays unbuilt and
//! joins like any joiner, by a core from a replica that reset at i.
//!
//! The same plan resets the signal state of one replica in a running group,
//! at the tick just stepped, where its contact core asks for it: no engine
//! it hears holds a state without a misread
//! ([`mfdk_replica::contact::Contact::ask_reset`]), or none holds a state.
//!
//! A replica that restarts with a fault record a fatal signal wrote runs
//! the same reset first, up to the tick boundary before the faulted
//! tick, and halts there when its state applied the command the record
//! names as applied last: only then is it the state the fault was raised
//! on. Before each tick the reducer captures the command applied last and
//! hands it to the tick thread with the commands the tick applies, which
//! the record names for a fatal signal in `process`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use mfdk_describe::codec;
use mfdk_describe::declare::{Commands as _, Vocabulary};
use mfdk_describe::describe::{Component, Domain};
use mfdk_describe::reduce::{ApplyCtx, Effect, EntryPoints, Fault, apply, derive};
use mfdk_describe::timing::SINGLETON_LEAD_NS;
use mfdk_describe::vocab::Type;
use mfdk_obs::log::{self, events};
use mfdk_replica::decide::Stage;
use mfdk_replica::entry::{CommandId, Envelope, When};
use mfdk_replica::exchange::tai_now;
use mfdk_replica::timeline::{Commands, Reduced, Slot as SlotOf};
use mfdk_rt::fault::{self, APPLIED, Armed, Id, Recorded};
use mfdk_rt::handoff::Giver;
use mfdk_rt::params::{Feeder, Margin, Refused, Slot, W_ARM_NS};
use mfdk_rt::ring::Producer;
use mfdk_rt::schedule::{Schedule, Times};
use mfdk_time::{IndexMath, Rate};
use serde_json::json;

use crate::catch::Applied;
use crate::exit::Exit;
use crate::inputs::InputChanges;
use crate::replica::Replica;
use crate::routes;

/// The longest the reducer sleeps before it looks at the stop again.
const POLL: Duration = Duration::from_millis(5);

/// A function's state, the commands that reduce it and the params derived
/// from it: the live reducer's, and a class-3 replay's copy of it.
pub struct Reduction<'a, F: Component> {
    state: F::State,
    /// The `Default` state, constructed once, before the lane's start tick
    /// is chosen, and held for the reducer's life: a state loaded from an
    /// empty product is a copy of it, so a reset never constructs one on a
    /// running lane. A large `Default` state takes its memory once more.
    default: F::State,
    pub(crate) config: &'a F::Config,
    /// The state's declared `maxBytes`: a result encoded above it is
    /// refused with `state_too_large`.
    max_bytes: usize,
    rates: [(Domain, Rate); 1],
    /// The samples of a tick: a tick boundary is the start of a block.
    block: u64,
    math: &'a (dyn IndexMath + Sync),
    /// The argument type of each command, by name.
    args: BTreeMap<String, Type>,
}

/// The giver of a reset plan's signal state to the tick thread, and the
/// `Default` state it gives, built and touched off RT.
pub type Plans<F> = (Giver<F>, fn() -> Box<F>);

/// An output's IS-05 command, whether it is written at the last tick, and
/// the change to push: the output, the tick it starts at and its value.
type Output = (String, bool, Option<(usize, u64, bool)>);

/// The live state of a function and what reduces it.
pub struct Reducer<'a, F: Component> {
    reduction: Reduction<'a, F>,
    /// The timeline's [`Commands::resets`] the state was loaded at.
    resets: u64,
    /// The boundary of the state loaded last: a tick that starts before
    /// it cannot be computed from it.
    loaded_at: u64,
    feeder: Feeder<F::Params>,
    /// The slot not pushed yet.
    next: Option<Slot<F::Params>>,
    /// The params pushed last were derived from the state as it is.
    derived: bool,
    /// The params [`Reducer::prepare`] derived of the state as loaded,
    /// until a step takes them or the state changes.
    prepared: Option<F::Params>,
    /// The slot pushed last halts processing.
    halted: bool,
    /// The commands each tick applies, to the tick thread.
    applied: Producer<Applied>,
    /// The command the tick thread takes as applied last after what it
    /// was handed.
    told: Option<Id>,
    fingerprint: u64,
    /// The input changes for the tick thread; none until set.
    pub inputs: InputChanges,
    /// Per output of the lane, its IS-05 command, whether it is written at
    /// the last tick, and the change to push.
    outputs: Vec<Output>,
    /// The margin queued last, and its change while not pushed.
    margin: (Option<u64>, Option<Margin>),
    /// On a class-3 replica, its reset plans; none until set.
    pub plans: Option<Plans<F>>,
}

// A batch can apply in parts. Include the position as well as the
// log index, in apply order, with the same byte order on every engine.
fn fingerprint(slots: impl ExactSizeIterator<Item = SlotOf>) -> u64 {
    if slots.len() == 0 {
        return 0;
    }
    let mut hash = xxhash_rust::xxh3::Xxh3::new();
    for (_, index, position) in slots {
        hash.update(&index.to_le_bytes());
        hash.update(&position.to_le_bytes());
    }
    hash.digest()
}

#[test]
fn the_entry_fingerprint_distinguishes_parts_of_a_batch_and_their_order() {
    let a = (1, 2, 0);
    let b = (1, 2, 1);
    let digest = |slots: &[SlotOf]| fingerprint(slots.iter().copied());
    assert_eq!(digest(&[]), 0);
    assert_ne!(digest(&[a]), 0);
    assert_ne!(digest(&[a]), digest(&[b]));
    assert_ne!(digest(&[a]), digest(&[(1, 3, 0)]));
    assert_ne!(digest(&[a, b]), digest(&[b, a]));
}

fn lock(commands: &Mutex<Commands>) -> MutexGuard<'_, Commands> {
    commands.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<'a, F> Reduction<'a, F>
where
    F: EntryPoints,
    F::State: Clone + PartialEq,
{
    /// The `Default` state of a function configured with `config`.
    pub fn new(
        config: &'a F::Config,
        (max_bytes, domain, rate, block): (usize, Domain, Rate, u64),
        math: &'a (dyn IndexMath + Sync),
    ) -> Self {
        let args = F::Command::commands()
            .into_iter()
            .map(|c| (c.name.clone(), c.args_type()))
            .collect();
        let default = F::State::default();
        Reduction {
            state: default.clone(),
            default,
            config,
            max_bytes,
            rates: [(domain, rate)],
            block,
            math,
            args,
        }
    }

    /// Loads the state a product recorded, `Default` when it is empty.
    pub fn load(&mut self, product: &[u8]) -> Result<(), codec::Error> {
        self.state = if product.is_empty() {
            self.default.clone()
        } else {
            F::State::decode(product)?
        };
        Ok(())
    }

    /// The params `derive` makes of the state.
    pub fn derive(&self) -> Result<F::Params, Fault> {
        derive::<F>(&self.state, self.config)
    }

    /// Applies `due` in order to the state; a fault stops it at the
    /// command it was raised on. The result carries the state encoded
    /// when a command changed it. With `entered`, a slot of the fault
    /// record, the tick boundary taken through and the command applied
    /// last before it, each call is entered on the slot, so a fatal signal
    /// in `reduce` records the command it was raised on.
    pub fn reduce(
        &mut self,
        due: &[(mfdk_replica::timeline::Slot, Envelope)],
        mut entered: Option<(&mut Armed<'_>, u64, Option<Id>)>,
    ) -> Reduced {
        let mut reduced = Reduced::default();
        let mut changed = false;
        for (i, ((apply_at, _, _), envelope)) in due.iter().enumerate() {
            // An IS-05 command changes the port's connection, which the
            // timeline records, and never the function's state.
            if envelope.name.starts_with(mfdk_replica::entry::IS05) {
                reduced.unchanged.push(i);
                continue;
            }
            // Every replica holds the same bytes, so a command whose
            // arguments do not decode fails alike on each.
            let Some(cmd) = self.command(envelope) else {
                reduced.failed.push((i, "args_invalid"));
                continue;
            };
            let requested_at = match envelope.requested {
                When::Absolute(t) => Some(t),
                When::Immediate => None,
            };
            let ctx = ApplyCtx::new(self.config, *apply_at, requested_at, &self.rates, self.math);
            let _call = (entered.as_mut()).map(|(armed, tick, last)| {
                armed.enter(fault::Stage::Reduce, *tick, *last, &[envelope.id.0])
            });
            match apply::<F>(&mut self.state, &cmd, &ctx, self.max_bytes) {
                Ok(Effect::Applied) => changed = true,
                Ok(Effect::Unchanged) => reduced.unchanged.push(i),
                Ok(Effect::Failed(code)) => reduced.failed.push((i, code)),
                Err(_) => {
                    reduced.fault = Some(i);
                    break;
                }
            }
        }
        if changed {
            // `apply` kept each result only once it encoded, so this
            // encodes.
            reduced.state = self.state.encode().ok();
        }
        reduced
    }

    /// The command `envelope` carries, if its arguments decode as the
    /// declared arguments of a command of its name. The name stands for
    /// the digest the entry recorded: the store refuses an entry whose
    /// command this build does not know under that name and digest
    /// ([`mfdk_replica::timeline::guard`]).
    fn command(&self, envelope: &Envelope) -> Option<F::Command> {
        let args = codec::decode(self.args.get(&envelope.name)?, &envelope.args).ok()?;
        F::Command::from_args(&envelope.name, &args)?.ok()
    }
}

impl<'a, F> Reducer<'a, F>
where
    F: EntryPoints,
    F::State: Clone + PartialEq,
{
    /// The reducer of a live state restored from `commands`' product, the
    /// state the store's newest snapshot recorded, or `Default` when it is
    /// empty, for ticks of `block` samples at `rate`. A stored state that
    /// does not decode refuses the start, exit 78. Its first step derives
    /// the params of its first tick, or takes those [`Reducer::prepare`]
    /// derived when the state has not changed since. The commands each tick applies go on
    /// `applied`; a tick whose push finds it full is told with the next.
    pub fn new(
        commands: &Commands,
        config: &'a F::Config,
        at: (usize, Domain, Rate, u64),
        math: &'a (dyn IndexMath + Sync),
        (feeder, applied): (Feeder<F::Params>, Producer<Applied>),
    ) -> Result<Self, Exit> {
        let tick = (at.2, at.3);
        let mut reducer = Reducer {
            reduction: Reduction::new(config, at, math),
            resets: 0,
            loaded_at: 0,
            feeder,
            next: None,
            derived: false,
            prepared: None,
            halted: false,
            applied,
            told: None,
            fingerprint: 0,
            inputs: InputChanges::new(Vec::new(), tick),
            outputs: Vec::new(),
            margin: (None, None),
            plans: None,
        };
        reducer.load(commands)?;
        Ok(reducer)
    }

    /// Loads and derives before the clock read that selects the first tick.
    pub(crate) fn prepared(
        (commands, record, recorded): (&Commands, &fault::Record, Option<&Recorded>),
        config: &'a F::Config,
        at: (usize, Domain, Rate, u64),
        math: &'a (dyn IndexMath + Sync),
        ring: (Feeder<F::Params>, Producer<Applied>),
    ) -> Result<Self, Exit> {
        let mut armed = record
            .arm()
            .map_err(|e| Exit::error(format!("fault record: {e}")))?;
        let mut reducer = Reducer::new(commands, config, at, math, ring)?;
        if recorded.is_none() {
            // No start tick yet. The state is exactly the loaded product.
            let last = commands.last().map(|id| id.0);
            let _call = armed.enter(fault::Stage::Derive, reducer.loaded_at, last, &[]);
            reducer.prepare();
        }
        Ok(reducer)
    }

    /// Arms the start thread while loading the state and deriving its
    /// params. With a fault on file, restart decides whether to halt
    /// before the first step derives. The clock read follows preparation
    /// so a slow derive delays the start and leaves no tick uncovered.
    pub fn start<M: IndexMath>(
        log: (&Commands, &fault::Record, Option<&Recorded>),
        config: &'a F::Config,
        at: (usize, Domain, Rate, u64),
        math: &'a (dyn IndexMath + Sync),
        ring: (Feeder<F::Params>, Producer<Applied>),
        (schedule, lead): (&Schedule<M>, u64),
        now: impl Fn() -> u64,
    ) -> Result<(Self, u64), Exit> {
        let reducer = Self::prepared(log, config, at, math, ring)?;
        let first = schedule
            .first_tick(now(), lead)
            .ok_or_else(|| Exit::error("no tick on the timeline"))?;
        Ok((reducer, first))
    }

    /// Loads the live state from `commands`' product.
    fn load(&mut self, commands: &Commands) -> Result<(), Exit> {
        let (through, product) = commands.product();
        self.reduction
            .load(product)
            .map_err(|e| Exit::refused(format!("the stored state does not decode: {e}")))?;
        (self.resets, self.loaded_at, self.derived) = (commands.resets(), through, false);
        self.prepared = None;
        Ok(())
    }

    /// Derives the params of the state as loaded, before the lane's start
    /// tick is chosen: the first step takes them unless a command, a reset
    /// or a restore changed the state since, so a slow `derive` delays the
    /// start rather than leaving the first tick uncovered. A `derive` that
    /// faults prepares nothing; the step derives again.
    pub fn prepare(&mut self) {
        self.prepared = self.reduction.derive().ok();
    }

    pub(crate) fn step_live(
        &mut self,
        commands: &crate::replica::Live,
        k: u64,
        start: u64,
        held: impl Fn(u64) -> bool,
        armed: Option<&mut Armed<'_>>,
    ) -> Result<(), Exit> {
        self.step(commands.timeline(), k, start, held, armed)?;
        commands.remember(k, self.fingerprint);
        Ok(())
    }

    /// Reduces through tick `k`, which starts at TAI `start`: takes the
    /// commands `commands` holds with an apply point at or before `start`
    /// out, but those of entries `held` names, applies them in apply order
    /// with the timeline unlocked, records the state, and derives the
    /// params from tick `k` on when the state changed. A tick the timeline
    /// halts gets a slot without params; so does one whose `derive`
    /// faults, which halts the timeline at `k`, and one before the start
    /// tick of a `Restart` the timeline holds, at which the params are
    /// derived again and a class-3 replica's reset plan is offered. A
    /// state the timeline
    /// replaced is loaded and reduced again one tick boundary at a time
    /// before the tick is taken; one that does not decode stops the
    /// reducer, exit 78. Each `reduce` and `derive` call is entered on
    /// `armed`, if given, so a fatal signal in it is recorded with the
    /// tick, the command applied last before it and those it applied.
    pub fn step(
        &mut self,
        commands: &Mutex<Commands>,
        k: u64,
        start: u64,
        held: impl Fn(u64) -> bool,
        mut armed: Option<&mut Armed<'_>>,
    ) -> Result<(), Exit> {
        let (last, applied, halts, restart) = loop {
            self.reset(commands, start, &held, armed.as_deref_mut())?;
            let (last, due, restart) = {
                let mut c = lock(commands);
                if c.resets() != self.resets {
                    continue;
                }
                (c.last(), c.take(start, &held), c.observed().restarted)
            };
            let entered = (armed.as_deref_mut()).map(|a| (a, start, last.map(|id| id.0)));
            let reduced = self.reduction.reduce(&due, entered);
            if reduced.state.is_some() {
                self.derived = false;
                self.prepared = None;
            }
            let mut c = lock(commands);
            if let Some(applied) = c.record(reduced) {
                break (
                    last,
                    applied,
                    c.halts(start) || start < self.loaded_at,
                    restart,
                );
            }
        };
        self.fingerprint = fingerprint(applied.iter().map(|(slot, _)| *slot));
        self.tell(start, last, &applied);
        let i = restart.map(|(_, _, at)| self.tick_from(at));
        let reset = i == Some(k);
        // A plan held for an earlier start tick a restamp moved is never
        // taken: the replica then joins.
        if reset && self.plan_free() {
            self.offer(k);
        }
        let prepared = self.prepared.take();
        let params = if halts || i.is_some_and(|i| k < i) {
            None
        } else if self.derived && !self.halted && !reset {
            return Ok(());
        } else {
            let derived = prepared.map_or_else(
                || {
                    let ids: Vec<Id> = applied.iter().map(|(_, e)| e.id.0).collect();
                    let _call = armed
                        .map(|a| a.enter(fault::Stage::Derive, start, last.map(|id| id.0), &ids));
                    self.reduction.derive()
                },
                Ok,
            );
            match derived {
                Ok(params) => Some(Box::new(params)),
                Err(_) => {
                    let mut c = lock(commands);
                    // A state replaced since is derived again next tick.
                    if c.resets() == self.resets {
                        c.halt(Stage::Derive, start, applied.first().map(|(_, e)| e.id));
                    }
                    None
                }
            }
        };
        self.derived = params.is_some();
        if params.is_some() || !self.halted {
            self.halted = params.is_none();
            self.next = Some(Slot { from: k, params });
        }
        Ok(())
    }

    /// Whether the reset plan offered last, if any, is answered.
    fn plan_free(&mut self) -> bool {
        self.plans.as_mut().is_some_and(|(plans, _)| {
            drop(plans.answer());
            !plans.out()
        })
    }

    /// Offers a reset plan at tick `k`, which its params do not cover yet.
    fn offer(&mut self, k: u64) {
        if let Some((plans, fresh)) = &mut self.plans {
            plans.offer(k, fresh());
        }
    }

    /// Resets the signal state at tick `k`, stepped and not pushed yet,
    /// where `place` says the contact core asked for it
    /// ([`mfdk_replica::contact::Contact::place_reset`]). A halted tick
    /// runs no `process`, so none is placed there.
    pub fn reset_memory(&mut self, k: u64, place: impl FnOnce() -> bool) -> bool {
        let resets = !self.halted && self.plan_free() && place();
        if resets {
            self.offer(k);
        }
        resets
    }

    /// Steps tick `k` without taking a command or moving the state: it
    /// gets a slot without params, so the tick thread withholds it.
    pub fn hold(&mut self, k: u64) {
        if !self.halted {
            self.halted = true;
            self.next = Some(Slot {
                from: k,
                params: None,
            });
        }
    }

    /// The outputs `names`, in the lane's order, each written as the lane
    /// starts it until [`Reducer::connect`] says otherwise.
    pub fn outputs<'n>(&mut self, names: impl Iterator<Item = &'n str>) {
        let output = |name| (routes::command("sender", name), true, None);
        self.outputs = names.map(output).collect();
    }

    /// Queues the set's margin `m` in force at tick `k`, when it is not
    /// the one queued last.
    pub fn margin(&mut self, k: u64, m: u64) {
        if self.margin.0 != Some(m) {
            self.margin = (Some(m), Some(Margin { from: k, margin: m }));
        }
    }

    /// Announces the routes the commands pending on the timeline give the
    /// inputs, and queues each output's writing at tick `k`, which starts at
    /// `start`, where the activation in force changes it.
    pub fn connect(&mut self, commands: &Commands, k: u64, start: u64) {
        let pending = commands
            .pending()
            .map(|(slot, e)| (slot.0, e.name.as_str(), e.args.as_slice()));
        self.inputs.announce(pending);
        for (o, (command, last, change)) in self.outputs.iter_mut().enumerate() {
            let on = routes::written_at(commands.observed(), command, start);
            if on != *last {
                (*last, *change) = (on, Some((o, k, on)));
            }
        }
    }

    /// Pushes the slot of the last step, if any, and the input and margin
    /// changes queued, and covers tick `k`: every params change for ticks
    /// up to `k` is then on the ring. False
    /// while the ring is full or `start`, tick `k`'s start, lies beyond the
    /// arming window at `now`; the call is then repeated.
    pub fn push(&mut self, k: u64, start: u64, now: u64) -> bool {
        self.feeder.reclaim();
        if let Some((plans, _)) = &mut self.plans {
            // The state a plan replaced, freed here, off RT.
            drop(plans.answer());
        }
        if let Some(slot) = self.next.take()
            && let Err(refused) = self.feeder.push(slot, start, now)
        {
            self.next = Some(match refused {
                Refused::Busy(s) | Refused::NotArmed(s) => s,
            });
            return false;
        }
        while let Some((input, route)) = self.inputs.announcement() {
            if !self.feeder.announce(*input, route.clone()) {
                return false;
            }
            self.inputs.announced();
        }
        for (_, _, change) in &mut self.outputs {
            // Refused only once covered, which this tick is not yet.
            if let Some((o, k, on)) = change.take() {
                self.feeder.enable(o, k, on);
            }
        }
        while let Some(change) = self.inputs.next() {
            if self.feeder.change(change.clone()).is_err() {
                return false;
            }
            self.inputs.pushed();
        }
        if let Some(change) = self.margin.1 {
            if self.feeder.margin(change).is_err() {
                return false;
            }
            self.margin.1 = None;
        }
        self.feeder.cover(k + 1);
        true
    }

    /// Params the tick thread leaked because the return ring was full.
    pub fn leaked(&self) -> u64 {
        self.feeder.leaked()
    }

    /// Halts the state restored at start on `fault`, which a fatal signal
    /// recorded before the process exited, when it is the state the fault
    /// was raised on: reduced up to the tick boundary before the faulted
    /// tick, one boundary at a time, it applied the command the record
    /// names as applied last ([`Recorded::halts`]). The halt falls on the
    /// record's stage and tick and the first command the tick applied, so
    /// a restart while the fault awaits its verdict does not fault again.
    /// A state restored from a snapshot past that boundary cannot be
    /// reduced back to it: it halts only if no command applied from the
    /// faulted tick up to the snapshot. Run before the first step, with
    /// the entries `held` names held back and each `reduce` call entered
    /// on `armed`, if given.
    pub fn restart(
        &mut self,
        commands: &Mutex<Commands>,
        fault: &Recorded,
        held: impl Fn(u64) -> bool,
        armed: Option<&mut Armed<'_>>,
    ) -> Result<(), Exit> {
        let Some(call) = &fault.call else {
            return Ok(());
        };
        self.reset(commands, call.tick, &held, armed)?;
        let mut c = lock(commands);
        if fault.halts(c.last().map(|id| id.0)) == Some(call.tick) {
            let stage = match call.stage {
                fault::Stage::Reduce => Stage::Reduce,
                fault::Stage::Derive => Stage::Derive,
                fault::Stage::Process => Stage::Process,
            };
            let first = call.applied.first().map(|id| CommandId(*id));
            c.halt(stage, call.tick, first);
        }
        Ok(())
    }

    /// Loads the timeline's state if it was replaced since, and reduces it
    /// one tick boundary at a time, each at which a command or a fault Void
    /// applies, up to the last boundary before `until`. A take a fault
    /// ahead of the state stops short ends it there.
    fn reset(
        &mut self,
        commands: &Mutex<Commands>,
        until: u64,
        held: &impl Fn(u64) -> bool,
        mut armed: Option<&mut Armed<'_>>,
    ) -> Result<(), Exit> {
        loop {
            let (at, due, last) = {
                let mut c = lock(commands);
                if c.resets() != self.resets {
                    self.load(&c)?;
                }
                let next = c.next_due(c.product().0).map(|t| self.boundary(t));
                let Some(at) = next.filter(|at| *at < until) else {
                    return Ok(());
                };
                (at, c.take(at, held), c.last())
            };
            let entered = armed.as_deref_mut().map(|a| (a, at, last.map(|id| id.0)));
            let reduced = self.reduction.reduce(&due, entered);
            if reduced.state.is_some() {
                self.prepared = None;
            }
            let mut c = lock(commands);
            if c.record(reduced).is_some() && c.product().0 < at {
                return Ok(());
            }
        }
    }

    /// The tick boundary the commands that apply at `t` are taken through:
    /// the start of the first tick that starts at or after it.
    fn boundary(&self, t: u64) -> u64 {
        let (rate, block) = (self.reduction.rates[0].1, self.reduction.block);
        self.reduction.math.time_of(rate, self.tick_from(t) * block)
    }

    /// The first tick that starts at or after `t`.
    fn tick_from(&self, t: u64) -> u64 {
        let (rate, block) = (self.reduction.rates[0].1, self.reduction.block);
        self.reduction
            .math
            .first_index_from(rate, t)
            .div_ceil(block)
    }

    /// Hands the tick thread the command applied last before the tick at
    /// `start` and those `applied` there, unless it applied none and the
    /// thread already takes `last` as the one applied last.
    fn tell(&mut self, start: u64, last: Option<CommandId>, applied: &[(SlotOf, Envelope)]) {
        let last = last.map(|id| id.0);
        if applied.is_empty() && last == self.told {
            return;
        }
        let mut told = Applied {
            start,
            last,
            after: applied.last().map(|(_, e)| e.id.0).or(last),
            count: applied.len(),
            ..Applied::default()
        };
        for (id, (_, e)) in told.ids.iter_mut().zip(applied.iter().take(APPLIED)) {
            *id = e.id.0;
        }
        if self.applied.push(told).is_ok() {
            self.told = told.after;
        }
    }
}

/// Runs `reducer` on `replica`'s command timeline from tick `first` of
/// `schedule` until `stop`: each tick is reduced once this replica's apply
/// deadline for its start has passed and its start lies within the arming
/// window, so its slot can go on the ring at once. The entries held then
/// are those this replica holds unresolved and those committed after the
/// deadline, which the contact core will hold unresolved. Stops with the
/// exit of a state it could not load.
///
/// A replica that started with a fault record first waits until its log
/// follows a leader and applied the newest commit a voter it heard
/// reported, so the commands the faulted tick applied are in its timeline,
/// and then halts on the record ([`Reducer::restart`]). The thread arms
/// a slot of the replica's fault record and enters each `reduce` and
/// `derive` call on it.
///
/// Until the log a replica starts with is replayed, applied through the
/// newest commit known and with no command held back, each tick is
/// withheld and the state stays where it started. A command committed
/// before the start is learned past its apply deadline, so it is held
/// until the leader decides it: a state reduced past its apply point by
/// then would lack it, and diverge once it stands.
/// One a pending cancel that is not held takes out first does not count:
/// the leader decides it only once its own reducer took that cancel.
///
/// A timeline a decision contradicted while no donor commits is computed
/// again from the store before the next tick is read
/// (`Replica::recompute`), and that tick's step then applies the
/// commands since the snapshot again. The ticks due
/// meanwhile are not covered, so the lane withholds them.
///
/// Timing entries change the contact core's timing, and so each later
/// deadline. The margin M in force at each tick's start goes to the
/// lane before the tick is covered, so its due time follows M from the
/// tick a timing entry applies to.
pub fn run<F, M>(
    mut reducer: Reducer<'_, F>,
    replica: &Replica,
    schedule: &Schedule<M>,
    first: u64,
    stop: &AtomicBool,
) -> Result<(), Exit>
where
    F: EntryPoints,
    F::State: Clone + PartialEq,
    M: IndexMath,
{
    let record = replica.record.arm();
    let mut armed = record.map_err(|e| Exit::error(format!("fault record: {e}")))?;
    if let Some(fault) = &replica.recorded {
        let (committed, unresolved) = loop {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            let (leader, applied) = {
                let m = replica.raft.metrics();
                let m = m.borrow();
                (m.current_leader.is_some(), m.last_applied)
            };
            let caught_up = replica.exchange.with(|c, _| {
                let caught_up = c.known_commit().is_some_and(|k| applied >= Some(k));
                (leader && caught_up).then(|| {
                    (
                        c.last_committed().map_or(0, |l| l.index),
                        c.unresolved_here().collect::<Vec<_>>(),
                    )
                })
            });
            match caught_up {
                Some(caught_up) => break caught_up,
                None => std::thread::sleep(POLL),
            }
        };
        let held = |index: u64| index > committed || unresolved.contains(&index);
        reducer.restart(replica.commands.timeline(), fault, held, Some(&mut armed))?;
    }
    let mut replayed = false;
    let mut tried = None;
    for k in first.. {
        let Some(start) = schedule.times(k).map(|t| t.start) else {
            return Ok(());
        };
        if replayed {
            replica.recompute(&mut tried)?;
        }
        let read = loop {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            let ready = replica.exchange.with(|c, now| {
                let timing = c.timing(start);
                let at = start.saturating_sub(timing.guard().min(W_ARM_NS));
                if now < at {
                    return Err(at - now);
                }
                Ok(c.read(start))
            });
            match ready {
                Ok(ready) => break ready,
                Err(wait) => std::thread::sleep(POLL.min(Duration::from_nanos(wait))),
            }
        };
        let held = |index: u64| read.holds_back(index);
        // A peer that replays its own log reports each commit as it applies
        // it, so the newest one reported can lie below an entry of the kept
        // log that the set committed. The read is noted once none awaits
        // its commit.
        let caught_up = replayed
            || read.noted && {
                let applied = replica.raft.metrics().borrow().last_applied;
                (replica.exchange).with(|c, _| c.known_commit().is_some_and(|k| applied >= Some(k)))
            };
        // An entry stored but not committed here can be held already.
        replayed = replayed
            || caught_up
                && read.unresolved.iter().all(|i| *i <= read.committed)
                && !replica.commands.get().awaits(held);
        if replayed {
            reducer.step_live(&replica.commands, k, start, held, Some(&mut armed))?;
        } else {
            reducer.hold(k);
            // The leader decides a command no engine applied once every
            // engine it hears processed past it, and a tick withheld here
            // is never counted so. Reported before the known commits are
            // applied, it would leave an entry of the kept log unresolved
            // that the set applied before.
            if caught_up {
                replica.exchange.with(|c, now| c.replaying(now));
            }
        }
        if reducer.reset_memory(k, || replica.exchange.with(|c, _| c.place_reset(start))) {
            if let Some(o) = crate::obs::get() {
                o.memory_reset();
            }
            log::log(
                events::REPLICA_MEMORY_RESET,
                &format!(
                    "the signal state is the initial one from tick {k}: no engine heard holds a sound one"
                ),
                json!({"tick": k}),
            );
        }
        let own: Vec<Option<String>> = (replica.seen.lock())
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|s| s.def.clone())
            .collect();
        let config = reducer.reduction.config;
        let mut commands = replica.commands.get();
        commands.read(start, read.m);
        let observed = commands.observed();
        let m = observed
            .timing_at(start)
            .map_or(schedule.timing().margin, |t| t.m);
        let refusals = reducer.inputs.at(
            observed,
            (k, start),
            &own,
            |spec, def| F::accept(&spec.name, def, config),
            crate::inputs::Fit::new(schedule, m),
        );
        crate::inputs::log_refusals(refusals);
        reducer.connect(&commands, k, start);
        drop(commands);
        reducer.margin(k, read.m);
        while !reducer.push(k, start, tai_now()) {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    Ok(())
}

/// A singleton's tick loop from tick `first` until `stop`: when tick `k`
/// starts by `clock`, or [`SINGLETON_LEAD_NS`] before it is due where that is
/// earlier, the log of one takes what `seen` holds of the inputs and the
/// commands that arrived, the state is reduced through `k` and its params
/// and input changes pushed. An immediate command applies after the tick
/// being reduced, so each instant earlier is one more it waits. The lead
/// is what `reduce` and `derive` may take: past it the
/// lane fills the tick, and computes it once its params are there.
/// The lane's margin in force is `margin`; the floors of the committed
/// flows raise it, up to the starting one and the raise allowance as the
/// ceiling allows, and nothing lowers it.
///
/// The thread arms a slot of the log's fault record and enters each
/// `reduce` and `derive` call on it. A singleton that started with a fault record halts
/// on it before the first tick ([`Reducer::restart`]); its own leader then
/// journals the fault Void.
pub fn run_single<F, M>(
    mut reducer: Reducer<'_, F>,
    mut log: crate::single::Single,
    seen: &Mutex<Vec<crate::arrivals::Seen>>,
    (schedule, first, margin): (&Schedule<M>, u64, &AtomicU64),
    (floor, most): (&crate::replica::InputFloor, u64),
    clock: impl Fn() -> u64,
    stop: &AtomicBool,
) -> Result<(), Exit>
where
    F: EntryPoints,
    F::State: Clone + PartialEq,
    M: IndexMath,
{
    let mut armed = (log.record.arm()).map_err(|e| Exit::error(format!("fault record: {e}")))?;
    if let Some(fault) = &log.recorded {
        reducer.restart(log.commands.timeline(), fault, |_| false, Some(&mut armed))?;
    }
    let mut capped = false;
    for k in first.. {
        let Some(Times { start, due, .. }) = schedule.times(k) else {
            return Ok(());
        };
        let at = start.min(due.saturating_sub(SINGLETON_LEAD_NS));
        loop {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            match at.checked_sub(clock()) {
                Some(wait) if wait > 0 => std::thread::sleep(POLL.min(Duration::from_nanos(wait))),
                _ => break,
            }
        }
        log.caught(|k| schedule.times(k).map(|t| t.start));
        let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        log.observe(&seen, clock(), start)?;
        log.turn(schedule.math(), start, clock())?;
        let timeline = log.commands.timeline();
        reducer.step(timeline, k, start, |_| false, Some(&mut armed))?;
        let own: Vec<Option<String>> = seen.iter().map(|s| s.def.clone()).collect();
        let config = reducer.reduction.config;
        let observed = log.observed();
        let floors = observed.floors(start, floor);
        // The lane reports an untagged floor past the ceiling as it opens
        // the flow.
        let past = floors.tagged > most;
        if past
            && !capped
            && let Some(o) = crate::obs::get()
        {
            o.margin_ceiling();
        }
        capped = past;
        let held = margin.load(Ordering::Acquire);
        let m = floors.tagged.max(floors.untagged).min(most).max(held);
        if m > held {
            reducer.margin(k, m);
        }
        let fit = crate::inputs::Fit::new(schedule, m);
        let refusals = reducer.inputs.at(
            &observed,
            (k, start),
            &own,
            |spec, def| F::accept(&spec.name, def, config),
            fit,
        );
        crate::inputs::log_refusals(refusals);
        reducer.connect(&log.commands.get(), k, start);
        while !reducer.push(k, start, clock()) {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    Ok(())
}
