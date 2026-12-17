//! The Media Function Development Kit.
//!
//! A function declares its parameters, commands and state as Rust types
//! with the derives [`Parameters`], [`Commands`] and [`State`], names
//! itself with [`function`], and declares the rest in
//! [`Component::describe`].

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
pub use mfdk_describe::reduce::{ApplyCtx, Effect, EntryPoints, Reject, apply};
pub use mfdk_describe::tick::{
    Inputs, Ins, Outcome, Outputs, Outs, Read, Samples, SamplesMut, Tick,
};
pub use mfdk_macros::{Commands, Parameters, State, function};
pub use mfdk_rt::host::Signal;

#[doc(hidden)]
pub mod __private {
    pub use mfdk_describe;
}
