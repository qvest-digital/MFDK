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
//! fence's decider never wait on the function's code. The control runtime
//! never runs `reduce`, `derive` or `process`.
//!
//! The live state starts from the state the store's newest snapshot
//! recorded, or from `Default` when the store holds none, and is advanced
//! once per tick boundary from there. A snapshot install, or the restore
//! after a fault Void, replaces the timeline's state; the reducer then
//! loads it and goes on from the tick it reduces next. A tick the timeline
//! halts, or one that starts before the boundary of a state just loaded,
//! gets no params: the tick thread withholds it without processing it.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use mfdk_describe::codec;
use mfdk_describe::declare::{Commands as _, Vocabulary};
use mfdk_describe::describe::{Component, Domain};
use mfdk_describe::reduce::{ApplyCtx, Effect, EntryPoints, apply, derive};
use mfdk_describe::vocab::Type;
use mfdk_replica::decide::Stage;
use mfdk_replica::entry::{Envelope, When};
use mfdk_replica::exchange::tai_now;
use mfdk_replica::timeline::{Commands, Reduced};
use mfdk_rt::params::{Feeder, Refused, Slot, W_ARM_NS};
use mfdk_rt::schedule::Schedule;
use mfdk_time::{IndexMath, Rate};

use crate::exit::Exit;
use crate::replica::Replica;

/// The longest the reducer sleeps before it looks at the stop again.
const POLL: Duration = Duration::from_millis(5);

/// The live state of a function and what reduces it.
pub struct Reducer<'a, F: Component> {
    state: F::State,
    /// The timeline's [`Commands::resets`] the state was loaded at.
    resets: u64,
    /// The boundary of the state loaded last: a tick that starts before
    /// it cannot be computed from it.
    loaded_at: u64,
    config: &'a F::Config,
    /// The state's declared `maxBytes`: a result encoded above it is
    /// refused with `state_too_large`.
    max_bytes: usize,
    rates: [(Domain, Rate); 1],
    math: &'a (dyn IndexMath + Sync),
    /// The argument type of each command, by name.
    args: BTreeMap<String, Type>,
    feeder: Feeder<F::Params>,
    /// The slot not pushed yet.
    next: Option<Slot<F::Params>>,
    /// The params pushed last were derived from the state as it is.
    derived: bool,
    /// The slot pushed last halts processing.
    halted: bool,
}

fn lock(commands: &Mutex<Commands>) -> MutexGuard<'_, Commands> {
    commands.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<'a, F> Reducer<'a, F>
where
    F: EntryPoints,
    F::State: Clone + PartialEq,
{
    /// The reducer of a live state restored from `commands`' product, the
    /// state the store's newest snapshot recorded, or `Default` when it is
    /// empty. A stored state that does not decode refuses the start, exit
    /// 78. Its first step derives the params of its first tick.
    pub fn new(
        commands: &Commands,
        config: &'a F::Config,
        (max_bytes, domain, rate): (usize, Domain, Rate),
        math: &'a (dyn IndexMath + Sync),
        feeder: Feeder<F::Params>,
    ) -> Result<Self, Exit> {
        let args = F::Command::commands()
            .into_iter()
            .map(|c| (c.name.clone(), c.args_type()))
            .collect();
        let mut reducer = Reducer {
            state: F::State::default(),
            resets: 0,
            loaded_at: 0,
            config,
            max_bytes,
            rates: [(domain, rate)],
            math,
            args,
            feeder,
            next: None,
            derived: false,
            halted: false,
        };
        reducer.load(commands)?;
        Ok(reducer)
    }

    /// Loads the live state from `commands`' product.
    fn load(&mut self, commands: &Commands) -> Result<(), Exit> {
        let (through, product) = commands.product();
        self.state = if product.is_empty() {
            F::State::default()
        } else {
            F::State::decode(product)
                .map_err(|e| Exit::refused(format!("the stored state does not decode: {e}")))?
        };
        (self.resets, self.loaded_at, self.derived) = (commands.resets(), through, false);
        Ok(())
    }

    /// Reduces through tick `k`, which starts at TAI `start`: takes the
    /// commands `commands` holds with an apply point at or before `start`
    /// out, but those of entries `held` names, applies them in apply order
    /// with the timeline unlocked, records the state, and derives the
    /// params from tick `k` on when the state changed. A tick the timeline
    /// halts gets a slot without params; so does one whose `derive`
    /// faults, which halts the timeline at `k`. A state the timeline
    /// replaced meanwhile is loaded, and the tick taken again; one that
    /// does not decode stops the reducer, exit 78.
    pub fn step(
        &mut self,
        commands: &Mutex<Commands>,
        k: u64,
        start: u64,
        held: impl Fn(u64) -> bool,
    ) -> Result<(), Exit> {
        let (applied, halts) = loop {
            let due = {
                let mut c = lock(commands);
                if c.resets() != self.resets {
                    self.load(&c)?;
                }
                c.take(start, &held)
            };
            let reduced = self.reduce(&due);
            let mut c = lock(commands);
            if let Some(applied) = c.record(reduced) {
                break (applied, c.halts(start) || start < self.loaded_at);
            }
        };
        let params = if halts {
            None
        } else if self.derived && !self.halted {
            return Ok(());
        } else {
            match derive::<F>(&self.state, self.config) {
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

    /// Pushes the slot of the last step, if any, and covers tick `k`:
    /// every params change for ticks up to `k` is then on the ring. False
    /// while the ring is full or `start`, tick `k`'s start, lies beyond the
    /// arming window at `now`; the call is then repeated.
    pub fn push(&mut self, k: u64, start: u64, now: u64) -> bool {
        self.feeder.reclaim();
        if let Some(slot) = self.next.take()
            && let Err(refused) = self.feeder.push(slot, start, now)
        {
            self.next = Some(match refused {
                Refused::Busy(s) | Refused::NotArmed(s) => s,
            });
            return false;
        }
        self.feeder.cover(k + 1);
        true
    }

    /// Params the tick thread leaked because the return ring was full.
    pub fn leaked(&self) -> u64 {
        self.feeder.leaked()
    }

    /// Applies `due` in order to the live state; a fault stops it at the
    /// command it was raised on.
    fn reduce(&mut self, due: &[(mfdk_replica::timeline::Slot, Envelope)]) -> Reduced {
        let mut reduced = Reduced::default();
        let mut changed = false;
        for (i, ((apply_at, _, _), envelope)) in due.iter().enumerate() {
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
            match apply::<F>(&mut self.state, &cmd, &ctx, self.max_bytes) {
                Ok(Effect::Applied) => changed = true,
                Ok(Effect::Unchanged) => {}
                Ok(Effect::Failed(code)) => reduced.failed.push((i, code)),
                Err(_) => {
                    reduced.fault = Some(i);
                    break;
                }
            }
        }
        if changed {
            self.derived = false;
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

/// Runs `reducer` on `replica`'s command timeline from tick `first` of
/// `schedule` until `stop`: each tick is reduced once this replica's apply
/// deadline for its start has passed and its start lies within the arming
/// window, so its slot can go on the ring at once. The entries held then
/// are those this replica holds unresolved and those committed after the
/// deadline, which the contact core will hold unresolved. Stops with the
/// exit of a state it could not load.
///
/// Timing entries change the contact core's timing, and so each later
/// deadline; the lane's schedule does not follow them here.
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
    for k in first.. {
        let Some(start) = schedule.times(k).map(|t| t.start) else {
            return Ok(());
        };
        let (committed, unresolved) = loop {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            let ready = replica.exchange.with(|c, now| {
                let at = start.saturating_sub(c.timing(start).guard().min(W_ARM_NS));
                match now.checked_sub(at) {
                    Some(_) => Ok((
                        c.last_committed().map_or(0, |l| l.index),
                        c.unresolved_here().collect::<Vec<_>>(),
                    )),
                    None => Err(at - now),
                }
            });
            match ready {
                Ok(ready) => break ready,
                Err(wait) => std::thread::sleep(POLL.min(Duration::from_nanos(wait))),
            }
        };
        let held = |index: u64| index > committed || unresolved.contains(&index);
        reducer.step(replica.commands.timeline(), k, start, held)?;
        while !reducer.push(k, start, tai_now()) {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    Ok(())
}
