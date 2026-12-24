//! The v210 pass-through with a state that takes `SLOW_BUILD_MS`
//! milliseconds to construct, as the state of a function that loads a
//! model does: an engine started with it builds its lane that much later.
//! With `GUARD_MS` its output is near-identical, which the merge takes in
//! order, and its descriptor declares that clock guard.

use std::time::Duration;

use mfdk::{
    ApplyCtx, Caps, Component, Describe, Exec, Fill, Geometry, Identity, Mode, NoCommands, Outcome,
    Profile, Rate, Read, Reject, StateClass, Tick,
};
use mfdk_example_v210::{CLEAN, Config, Pass, SRC, VIDEO};

/// A model that takes `SLOW_BUILD_MS` to load.
#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
pub enum Model {
    Loaded,
}

impl Default for Model {
    fn default() -> Model {
        let ms = std::env::var("SLOW_BUILD_MS").map_or(0, |ms| ms.parse().unwrap());
        std::thread::sleep(Duration::from_millis(ms));
        Model::Loaded
    }
}

#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct State {
    pub model: Model,
}

#[mfdk::function(name = "v210-slow-build", compute_version = 1)]
#[derive(Default)]
pub struct Slow;

impl Component for Slow {
    type Config = Config;
    type Command = NoCommands;
    type State = State;
    type Params = State;

    fn describe(d: &mut Describe) {
        let Ok(ms) = std::env::var("GUARD_MS") else {
            return Pass::describe(d);
        };
        d.clock_guard_ms(ms.parse().unwrap());
        d.profile(Profile::per_booking(Mode::Lockstep).witness())
            .replicas(3, 3..=7)
            .state_class(StateClass::Stateless);
        d.domain(VIDEO)
            .rate(Rate::param(Config::RATE))
            .execution(Exec::HardRt)
            .compute_us(2_000);
        d.input(SRC)
            .formats(["video/v210"])
            .caps(Caps::video(["video/v210"]).frame(1920, 1080))
            .fill(Fill::Black);
        d.output(CLEAN)
            .domain(VIDEO)
            .format("video/v210")
            .identity(Identity::L2)
            .geometry(Geometry::follow(SRC));
    }

    fn reduce(_: &mut State, cmd: &NoCommands, _: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        match *cmd {}
    }

    fn derive(s: &State, _: &Config) -> State {
        *s
    }

    fn process(&mut self, t: &mut Tick<'_>, _: &State) -> Outcome {
        let (ins, mut outs) = t.split();
        let out = outs.get_mut(CLEAN);
        match ins.get(SRC) {
            Read::Ready(grain) | Read::Filled(grain) if grain.len() == out.len() => {
                out.copy_from_slice(grain);
                Outcome::Write
            }
            _ => Outcome::Invalid,
        }
    }
}
