//! The Media Function Development Kit.
//!
//! A function declares its parameters, commands and state as Rust types
//! with the derives [`Parameters`], [`Commands`] and [`State`], names
//! itself with [`function`], and declares the rest in
//! [`Component::describe`]. [`Snapshot`] derives the raw copy of its
//! signal state, the `self` of `process`, which a class-3 donor hands a
//! joiner.
//!
//! `mfdk::test::Harness`, with the `harness` feature that only tests turn
//! on, runs a function offline for its tests; [`golden`] is the golden
//! mode of a function's binary.

pub use mfdk_describe::declare::{
    AsValue, Commands, FlowId, Function, Idx, OutputName, Param, Parameters, Rational, Role,
    SourceId, State, Vocabulary,
};
pub use mfdk_describe::describe::{
    Arch, Audio, Backend, Caps, Card, Component, Data, Describe, Device, Domain, Event, Exec, Expr,
    Extension, FamilyRef, Fill, FlowDef, Geometry, Identity, In, InFamily, InputFlows, Interlace,
    Margin, MetricKind, Mode, Nmos, Out, OutFamily, Plan, Platform, Profile, Rate, Refuse, Scalar,
    StateClass, TelemetryType, UiBundle, Verify, Video,
};
pub use mfdk_describe::envelope::{Envelope, EnvelopeError, EnvelopeWriter};
pub use mfdk_describe::reduce::{ApplyCtx, Effect, EntryPoints, Fault, Reject, apply, derive};
pub use mfdk_describe::signal::{self, Snapshot};
pub use mfdk_describe::tick::{
    InputState, Inputs, Ins, Outcome, Outputs, Outs, Read, Samples, SamplesMut, Source, Tick,
};
pub use mfdk_macros::{Commands, Parameters, Snapshot, State, function};
pub use mfdk_rt::host::Signal;

pub mod golden;
mod offline;
#[cfg(feature = "harness")]
pub mod test;

#[doc(hidden)]
pub mod __private {
    pub use mfdk_describe;
}
