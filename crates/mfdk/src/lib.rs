//! The Media Function Development Kit.
//!
//! A function declares its parameters, commands and state as Rust types
//! with the derives [`Parameters`], [`Commands`] and [`State`], names
//! itself with [`function`], and declares the rest in
//! [`Component::describe`]. [`Snapshot`] derives the raw copy of its
//! signal state, the `self` of `process`, which a class-3 donor hands a
//! joiner, and [`Telemetry`] a struct that `process` publishes on a
//! [`Topic`].
//!
//! A function's `main` runs it with [`run`] for a hard-rt domain or
//! [`run_pull`] for a soft-rt pull domain; both run golden mode when the
//! first argument is `--mfdk-golden`.
//!
//! [`secret`] gives a key of a secret declared with
//! [`Describe::secret`], as the runtime last read it.
//!
//! `mfdk::test::Harness`, with the `harness` feature that only tests turn
//! on, runs a function offline for its tests; [`golden`] is the golden
//! mode of a function's binary; [`gate`] counts what a hard-rt `process`
//! allocates, for its no-allocation test.

pub use mfdk_describe::declare::{
    AsValue, Commands, FlowId, Function, Idx, NoCommands, OutputName, Param, Parameters, Rational,
    Role, SourceId, State, Vocabulary,
};
pub use mfdk_describe::describe::{
    Arch, Audio, Backend, Caps, Card, Component, Data, Describe, Device, Domain, Event, Exec, Expr,
    Extension, FamilyRef, Fill, FlowDef, Geometry, Identity, In, InFamily, InputFlows, Interlace,
    Margin, Member, MetricKind, Mode, Nmos, Out, OutFamily, Plan, Platform, Port, Profile, Rate,
    Refuse, StateClass, Ui, Verify, Video,
};
pub use mfdk_describe::envelope::{Envelope, EnvelopeError, EnvelopeWriter};
pub use mfdk_describe::ext;
pub use mfdk_describe::reduce::{ApplyCtx, Effect, EntryPoints, Fault, Reject, apply, derive};
pub use mfdk_describe::signal::{self, Snapshot};
pub use mfdk_describe::telemetry::{Telemetry, Topic};
use mfdk_describe::tick::Entry;
pub use mfdk_describe::tick::{
    Counter, Gauge, Histogram, InputRef, InputState, Inputs, Ins, LogEvent, Metric, Outcome,
    OutputRef, Outputs, Outs, Read, Samples, SamplesMut, Source, Tick,
};
pub use mfdk_macros::{Commands, Parameters, Snapshot, State, Telemetry, function, include_ui};
pub use mfdk_rt::gate;
pub use mfdk_rt::host::Signal;
pub use mfdk_rt::lane::Stop;
pub use mfdk_runtime::Pull;
pub use mfdk_runtime::secrets::{Secret, secret};

pub mod golden;
mod offline;
#[cfg(feature = "harness")]
pub mod test;

/// Runs `F`'s hard-rt domain in this process until a SIGTERM, or golden
/// mode with `--mfdk-golden` (see [`mfdk_runtime::run`]).
pub fn run<F>() -> std::process::ExitCode
where
    F: Entry + EntryPoints + Default + Send,
    F::Config: Sync,
    F::Command: Sync,
    F::State: Clone + PartialEq + Send,
    F::Params: Send,
{
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).is_some_and(|a| a == "--mfdk-golden") {
        return golden::main::<F>(args);
    }
    mfdk_runtime::run::<F>(args)
}

/// Runs `F`'s soft-rt pull domain in this process, `body` being the
/// function's loop, until a SIGTERM, or golden mode with `--mfdk-golden`
/// (see [`mfdk_runtime::run_pull`]).
///
/// ```no_run
/// fn main() -> std::process::ExitCode {
///     mfdk::run_pull::<mfdk_example_timecode::TcGen, _>(|pull, signal| loop {
///         let mut tick = pull.next_tick()?;
///         tick.run(|t, p| signal.process(t, p))?;
///         tick.commit();
///     })
/// }
/// ```
pub fn run_pull<F, B>(body: B) -> std::process::ExitCode
where
    F: Entry + EntryPoints + Default + Send,
    F::Config: Sync,
    F::Command: Sync,
    F::State: Clone + PartialEq + Send,
    F::Params: Send,
    B: for<'a, 'd, 'l> FnOnce(&mut Pull<'a, 'd, 'l, F>, &mut Signal<F>) -> Result<(), Stop> + Send,
{
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).is_some_and(|a| a == "--mfdk-golden") {
        return golden::main::<F>(args);
    }
    mfdk_runtime::run_pull::<F, B>(args, body)
}

// Compiles the page's example.
#[cfg(doctest)]
#[doc = include_str!("../../../docs/concepts/telemetry.md")]
struct TelemetryPage;

#[doc(hidden)]
pub mod __private {
    pub use mfdk_describe;
}
