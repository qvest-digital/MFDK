//! The live reducer of a replica: the one thread that runs `reduce` and
//! `derive` on its live state, and the only producer of the params its
//! tick thread reads.
//!
//! ```text
//! log apply (control runtime)        reducer thread               tick thread
//!   admission, files each      -->   at T(k)'s apply deadline:
//!   admitted command in the          Commands::advance(T(k))
//!   timeline (Commands)                by (apply point, log index,
//!                                       position): from_args, apply
//!                                    derive, if a command applied
//!                                    push Slot { from: k } -------> take(k)
//!                                    cover k + 1                    process
//!                                    reduced through T(k) (Horizon)
//! ```
//!
//! The log's apply and the reducer meet in the replica's command timeline:
//! the log files each admitted command under its apply point, and the
//! reducer takes the commands out once its own apply deadline for a tick's
//! start, `T(k) - (w + 2g)`, has passed. By then the entries that apply
//! at or before `T(k)` are final on this replica: one whose commit it did
//! not know in time is unresolved, and the reducer holds its commands
//! until the leader decides it. The control runtime never runs `reduce`,
//! `derive` or `process`.
//!
//! The live state starts from the state the store's newest snapshot
//! recorded, or from `Default` when the store holds none, and is advanced
//! once per tick boundary from there.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
use mfdk_rt::params::{Feeder, Slot, W_ARM_NS};
use mfdk_rt::schedule::Schedule;
use mfdk_time::{IndexMath, Rate};

use crate::exit::Exit;
use crate::replica::Replica;

/// The longest the reducer sleeps before it looks at the stop again.
const POLL: Duration = Duration::from_millis(5);

/// The tick boundary the live state is reduced through, read without a
/// lock: the start of the newest tick, TAI ns, at whose apply deadline
/// the reducer took the commands out. Every entry with an apply point at
/// or before it that this replica held in time is applied to the live
/// state.
#[derive(Clone, Debug, Default)]
pub struct Horizon(Arc<AtomicU64>);

impl Horizon {
    /// `None` before the first tick boundary.
    pub fn through(&self) -> Option<u64> {
        Some(self.0.load(Ordering::Acquire)).filter(|t| *t > 0)
    }
}

/// The live state of a function and what reduces it.
pub struct Reducer<'a, F: Component> {
    state: F::State,
    /// The state's encoding, which a tick boundary that applies nothing
    /// records again.
    encoded: Vec<u8>,
    config: &'a F::Config,
    /// The state's declared `maxBytes`: a result encoded above it is
    /// refused with `state_too_large`.
    max_bytes: usize,
    rates: [(Domain, Rate); 1],
    math: &'a (dyn IndexMath + Sync),
    /// The argument type of each command, by name.
    args: BTreeMap<String, Type>,
    feeder: Feeder<F::Params>,
    /// The params not pushed yet.
    next: Option<Slot<F::Params>>,
    horizon: Horizon,
}

impl<'a, F> Reducer<'a, F>
where
    F: EntryPoints,
    F::State: Clone + PartialEq,
{
    /// The reducer of a live state restored from `product`, the encoded
    /// state the store's newest snapshot recorded, or `Default` when it is
    /// empty, with the params derived from it to be pushed from tick
    /// `first`. A stored state that does not decode refuses the start,
    /// exit 78.
    pub fn new(
        product: &[u8],
        config: &'a F::Config,
        (max_bytes, domain, rate): (usize, Domain, Rate),
        math: &'a (dyn IndexMath + Sync),
        feeder: Feeder<F::Params>,
        first: u64,
    ) -> Result<Self, Exit> {
        let state = if product.is_empty() {
            F::State::default()
        } else {
            F::State::decode(product)
                .map_err(|e| Exit::refused(format!("the stored state does not decode: {e}")))?
        };
        let params = derive::<F>(&state, config)
            .map_err(|e| Exit::error(format!("derive faulted on the restored state: {e:?}")))?;
        let args = F::Command::commands()
            .into_iter()
            .map(|c| (c.name.clone(), c.args_type()))
            .collect();
        Ok(Reducer {
            state,
            encoded: product.to_vec(),
            config,
            max_bytes,
            rates: [(domain, rate)],
            math,
            args,
            feeder,
            next: Some(Slot {
                from: first,
                params: Box::new(params),
            }),
            horizon: Horizon::default(),
        })
    }

    /// The handle other threads read the reduced-through boundary from.
    pub fn horizon(&self) -> Horizon {
        self.horizon.clone()
    }

    /// Reduces through tick `k`, which starts at TAI `start`: takes the
    /// commands `commands` holds with an apply point at or before `start`
    /// out, but those of entries `held` names, applies them in apply order
    /// and derives the params from tick `k` on if one changed the state.
    /// A fault in `derive` halts processing at `k`: no params are pushed
    /// for it.
    pub fn step(
        &mut self,
        commands: &mut Commands,
        k: u64,
        start: u64,
        held: impl Fn(u64) -> bool,
    ) {
        let mut changed = false;
        let due = commands.advance(start, held, |due| self.reduce(due, &mut changed));
        self.horizon.0.store(start, Ordering::Release);
        if !changed {
            return;
        }
        match derive::<F>(&self.state, self.config) {
            Ok(params) => {
                self.next = Some(Slot {
                    from: k,
                    params: Box::new(params),
                })
            }
            Err(_) => commands.halt(Stage::Derive, start, due.first().map(|(_, e)| e.id)),
        }
    }

    /// Pushes the params derived last, if any, and covers tick `k`: every
    /// params change for ticks up to `k` is then on the ring. False while
    /// the ring is full or `start`, tick `k`'s start, lies beyond the
    /// arming window at `now`; the call is then repeated.
    pub fn push(&mut self, k: u64, start: u64, now: u64) -> bool {
        self.feeder.reclaim();
        if let Some(slot) = self.next.take()
            && let Err(refused) = self.feeder.push(slot, start, now)
        {
            self.next = Some(match refused {
                mfdk_rt::params::Refused::Busy(s) | mfdk_rt::params::Refused::NotArmed(s) => s,
            });
            return false;
        }
        self.feeder.cover(k + 1);
        true
    }

    /// Applies `due` in order to the live state and returns its encoding,
    /// as [`Commands::advance`] records it; a fault stops it at the command
    /// it was raised on. `changed` is set once a command changed the state.
    fn reduce(
        &mut self,
        due: &[(mfdk_replica::timeline::Slot, Envelope)],
        changed: &mut bool,
    ) -> Reduced {
        for (i, ((apply_at, _, _), envelope)) in due.iter().enumerate() {
            // A command whose arguments do not decode is refused alike on
            // every replica: they hold the same bytes.
            let Some(cmd) = self.command(envelope) else {
                continue;
            };
            let requested_at = match envelope.requested {
                When::Absolute(t) => Some(t),
                When::Immediate => None,
            };
            let ctx = ApplyCtx::new(self.config, *apply_at, requested_at, &self.rates, self.math);
            match apply::<F>(&mut self.state, &cmd, &ctx, self.max_bytes) {
                Ok(Effect::Applied) => *changed = true,
                Ok(Effect::Unchanged | Effect::Failed(_)) => {}
                Err(_) => {
                    self.encode(*changed);
                    return Reduced {
                        state: self.encoded.clone(),
                        fault: Some(i),
                    };
                }
            }
        }
        self.encode(*changed);
        self.encoded.clone().into()
    }

    /// Encodes the state again once it `changed`. `apply` encoded each
    /// applied result within its bound, so this encodes.
    fn encode(&mut self, changed: bool) {
        if changed && let Ok(bytes) = self.state.encode() {
            self.encoded = bytes;
        }
    }

    /// The command `envelope` carries, if its arguments decode as the
    /// declared arguments of a command of its name.
    fn command(&self, envelope: &Envelope) -> Option<F::Command> {
        let args = codec::decode(self.args.get(&envelope.name)?, &envelope.args).ok()?;
        F::Command::from_args(&envelope.name, &args)?.ok()
    }
}

/// Runs `reducer` on `replica`'s command timeline from tick `first` of
/// `schedule` until `stop`: each tick is reduced once this replica's apply
/// deadline for its start has passed and its start lies within the arming
/// window, so its params can go on the ring at once. The entries held then
/// are those this replica holds unresolved and those committed after the
/// deadline, which the contact core will hold unresolved.
///
/// Timing entries change the contact core's timing, and so each later
/// deadline; the lane's schedule does not follow them here.
pub fn run<F, M>(
    mut reducer: Reducer<'_, F>,
    replica: &Replica,
    schedule: &Schedule<M>,
    first: u64,
    stop: &AtomicBool,
) where
    F: EntryPoints,
    F::State: Clone + PartialEq,
    M: IndexMath,
{
    for k in first.. {
        let Some(start) = schedule.times(k).map(|t| t.start) else {
            return;
        };
        let (committed, unresolved) = loop {
            if stop.load(Ordering::Acquire) {
                return;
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
        reducer.step(&mut replica.commands.get(), k, start, held);
        while !reducer.push(k, start, tai_now()) {
            if stop.load(Ordering::Acquire) {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
