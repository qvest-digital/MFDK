//! A function with commands for the reducer's tests, and the log entries
//! that carry them.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use mfdk::{ApplyCtx, Component, Data, Describe, EntryPoints, Function, Out, Reject, Topic};
use mfdk_describe::codec;
use mfdk_describe::declare::Commands as _;
use mfdk_replica::entry::{
    Body, CommandId, Entry, Envelope, Late, Principal, Receipt, Stamp, When,
};
use mfdk_replica::timeline::Commands;
use openraft::{CommittedLeaderId, LogId};

const OUT: Out<Data> = Out::new("out");
/// What `process` publishes at each tick.
#[derive(Clone, Copy, mfdk::Telemetry)]
pub struct Meters {
    pub peak: [f32; 2],
    pub clips: u32,
}
pub const METERS: Topic<Meters> = Topic::new("meters");
/// The digest every command of [`Counter`] is enabled under.
pub const DIGEST: [u8; 32] = [9; 32];

#[derive(mfdk::Parameters, Clone)]
pub struct Config {
    #[mfdk(change = key, default = 0)]
    pub level: u8,
}

#[derive(mfdk::Commands, Clone)]
pub enum Cmd {
    #[mfdk(name = "set", keys = ["/value"], affects = [OUT])]
    Set { to: u32 },
    #[mfdk(name = "add", keys = ["/value"], affects = [OUT])]
    Add { by: u32 },
    /// Waits in `reduce` at [`REDUCE`] for `at` 0, at [`RETAKE`] for 2 and
    /// at [`REORDER`] for 7, panics in `reduce` for 3, aborts the process
    /// in `reduce` for 5, leaves a state whose `derive` aborts it for 6,
    /// and for any other one whose `derive` waits at [`DERIVE`].
    #[mfdk(name = "park", keys = ["/value"], affects = [OUT])]
    Park { at: u32 },
}

/// The state a `park` leaves for `derive` to wait on.
const PARKED: u64 = u32::MAX as u64 - 1;
/// The state a `park` leaves for `derive` to abort the process on.
const ABORTS: u64 = u32::MAX as u64 - 4;

/// Where a `park` command waits, until the test opens it.
pub struct Gate {
    parked: AtomicUsize,
    open: AtomicBool,
}

pub static REDUCE: Gate = Gate::new();
pub static DERIVE: Gate = Gate::new();
pub static RETAKE: Gate = Gate::new();
pub static REORDER: Gate = Gate::new();

impl Gate {
    const fn new() -> Gate {
        Gate {
            parked: AtomicUsize::new(0),
            open: AtomicBool::new(false),
        }
    }

    /// Waits until the gate opens, or 60 s, which ends a stuck test.
    fn wait(&self) {
        self.parked.fetch_add(1, Ordering::AcqRel);
        let end = Instant::now() + Duration::from_secs(60);
        while !self.open.load(Ordering::Acquire) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// How many calls wait or waited here.
    pub fn parked(&self) -> usize {
        self.parked.load(Ordering::Acquire)
    }

    /// Opens the gate once dropped, also by a failed assertion.
    pub fn opener(&'static self) -> impl Drop {
        struct Opener(&'static Gate);
        impl Drop for Opener {
            fn drop(&mut self) {
                self.0.open.store(true, Ordering::Release);
            }
        }
        Opener(self)
    }
}

#[derive(mfdk::State, Clone, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct St {
    #[mfdk(default = constructed())]
    pub value: u64,
}

thread_local! {
    static CONSTRUCTED: Cell<u32> = const { Cell::new(0) };
    static DERIVED: Cell<u32> = const { Cell::new(0) };
}

/// Counts a `Default` [`St`] constructed on this thread.
fn constructed() -> u64 {
    CONSTRUCTED.set(CONSTRUCTED.get() + 1);
    0
}

/// The `Default` [`St`]s constructed on this thread so far.
#[allow(dead_code)]
pub fn defaults() -> u32 {
    CONSTRUCTED.get()
}

/// The `derive` calls made on this thread so far.
#[allow(dead_code)]
pub fn derives() -> u32 {
    DERIVED.get()
}

/// Its params are its state's value; `derive` faults on `u32::MAX`.
/// `park` waits at a [`Gate`].
#[derive(Default)]
pub struct Counter {
    /// Its signal state, where a test's `process` keeps one.
    pub sum: u64,
}

impl Function for Counter {
    const NAME: &'static str = "counter";
    const COMPUTE_VERSION: u32 = 1;
}

impl Component for Counter {
    type Config = Config;
    type Command = Cmd;
    type State = St;
    type Params = u64;

    fn describe(_: &mut Describe) {}

    fn reduce(s: &mut St, cmd: &Cmd, _: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        match cmd {
            Cmd::Set { to } => s.value = u64::from(*to),
            Cmd::Add { by } => s.value += u64::from(*by),
            Cmd::Park { at: 0 } => REDUCE.wait(),
            Cmd::Park { at: 2 } => RETAKE.wait(),
            Cmd::Park { at: 3 } => panic!("reduce faults on park 3"),
            Cmd::Park { at: 5 } => std::process::abort(),
            Cmd::Park { at: 6 } => s.value = ABORTS,
            Cmd::Park { at: 7 } => REORDER.wait(),
            Cmd::Park { .. } => s.value = PARKED,
        }
        Ok(())
    }

    fn derive(s: &St, _: &Config) -> u64 {
        DERIVED.set(DERIVED.get() + 1);
        assert_ne!(s.value, u64::from(u32::MAX), "derive faults on u32::MAX");
        if s.value == PARKED {
            DERIVE.wait();
        }
        if s.value == ABORTS {
            std::process::abort();
        }
        s.value
    }

    fn process(&mut self, t: &mut mfdk::Tick<'_>, _: &u64) -> mfdk::Outcome {
        t.telemetry(METERS).publish(&Meters {
            peak: [0.5, 0.25],
            clips: 3,
        });
        mfdk::Outcome::Write
    }
}

impl EntryPoints for Counter {
    fn run_reduce(s: &mut St, cmd: &Cmd, ctx: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        Counter::reduce(s, cmd, ctx)
    }

    fn run_derive(s: &St, cfg: &Config) -> u64 {
        Counter::derive(s, cfg)
    }
}

/// The names and digests the log enables.
pub fn known() -> BTreeMap<String, [u8; 32]> {
    let names = ["set", "add", "park"];
    names.into_iter().map(|n| (n.into(), DIGEST)).collect()
}

/// The entry that enables every command.
pub fn enable() -> Entry {
    let names = known().into_iter().collect();
    entry(0, Body::EnableCommands(names))
}

/// An entry stamped at `floor` holding `cmds`, each applying at its
/// instant, in term `term`.
pub fn commands(floor: u64, term: u64, cmds: &[(Cmd, u64)]) -> Entry {
    let body = cmds.iter().zip(1u8..).map(|((cmd, apply_at), id)| {
        let decl = Cmd::commands().into_iter().find(|c| c.name == cmd.name());
        let args = codec::encode(&decl.unwrap().args_type(), &cmd.args()).unwrap();
        let envelope = Envelope {
            id: CommandId([id; 16]),
            idem: None,
            principal: Principal::default(),
            name: cmd.name().into(),
            digest: DIGEST,
            args,
            requested: When::Immediate,
            late: Late::Earliest,
            expires: None,
            preempt: false,
            received: Receipt { replica: 1, tai: 0 },
        };
        let stamp = Stamp {
            apply_at: *apply_at,
            floor,
            lead: 0,
            late_by: 0,
            term,
        };
        (envelope, stamp)
    });
    entry(floor, Body::Commands(body.collect()))
}

pub fn entry(floor: u64, body: Body) -> Entry {
    Entry {
        e_ns: floor,
        floor_ns: floor,
        body,
    }
}

/// An empty command timeline of this function.
pub fn timeline() -> Commands {
    Commands::new(known(), [0; 32], Default::default())
}

/// Applies `entry` at log index `index` to `c`.
pub fn commit(c: &mut Commands, index: u64, entry: &Entry) {
    use mfdk_replica::state::State;
    let at = LogId::new(CommittedLeaderId::new(1, 1), index);
    c.apply(at, Some(&entry.encode().unwrap())).unwrap();
}
