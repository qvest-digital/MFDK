//! A function to hold in a [`Signal`](mfdk_rt::host::Signal).

use mfdk_describe::codec::Error;
use mfdk_describe::declare::{AsValue, Function, NoCommands, Parameters, State, Vocabulary};
use mfdk_describe::describe::{Component, Describe};
use mfdk_describe::reduce::{ApplyCtx, Reject};
use mfdk_describe::tick::{Entry, Outcome, Tick};
use mfdk_describe::vocab::Type;

/// The `process` of a [`Func`] state.
pub trait Process: Default {
    fn process(&mut self, t: &mut Tick<'_>, p: &u8) -> Outcome;
}

/// A function whose signal state is `S`, for a `Signal` to run; it
/// declares nothing.
#[derive(Default)]
pub struct Func<S>(pub S);

impl<S> Function for Func<S> {
    const NAME: &'static str = "held";
    const COMPUTE_VERSION: u32 = 1;
}

impl<S: Process> Component for Func<S> {
    type Config = Nothing;
    type Command = NoCommands;
    type State = Nothing;
    type Params = u8;

    fn describe(_: &mut Describe) {}
    fn reduce(_: &mut Nothing, _: &NoCommands, _: &ApplyCtx<'_, Nothing>) -> Result<(), Reject> {
        Ok(())
    }
    fn derive(_: &Nothing, _: &Nothing) -> u8 {
        0
    }
    fn process(&mut self, t: &mut Tick<'_>, p: &u8) -> Outcome {
        self.0.process(t, p)
    }
}

impl<S: Process> Entry for Func<S> {
    fn mfdk_process(&mut self, t: &mut Tick<'_>, p: &u8) -> Outcome {
        self.0.process(t, p)
    }
}

/// The empty configuration and state.
#[derive(Default)]
pub struct Nothing;

impl AsValue for Nothing {
    fn to_value(&self) -> serde_json::Value {
        serde_json::json!({})
    }
    fn from_value(_: &serde_json::Value) -> Result<Self, Error> {
        Ok(Nothing)
    }
}

impl Vocabulary for Nothing {
    fn ty() -> Type {
        Type::Struct { fields: Vec::new() }
    }
}

impl Parameters for Nothing {}

impl State for Nothing {
    const VERSION: Option<u32> = Some(1);
}
