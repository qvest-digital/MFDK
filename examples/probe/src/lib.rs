//! A probe of other writers' flows: a singleton on a 50p hard-rt domain
//! with an input family of video flows and nothing it writes. The
//! runtime's arrival observer times each index of every member as it
//! first becomes readable, so `mfdk_input_commit_lateness_min_seconds`
//! of a member shows the commit window of the flow it reads, below 0
//! for a writer ahead of the clock, and configured with
//! `metrics.inputLatenessHistogram: true` the histogram
//! `mfdk_input_commit_lateness_seconds` beside it. The function computes
//! nothing.
//!
//! `mfdk.descriptor.json` beside this crate is what it declares.

use mfdk::{
    ApplyCtx, Card, Component, Describe, Domain, Exec, InFamily, NoCommands, Outcome, Profile,
    Rate, Reject, StateClass, Tick, Video,
};

/// The flows watched, one member each.
pub const WATCHED: InFamily<Video> = InFamily::new("watched", "^watched-[0-9]{2}$");
/// The clock domain the members are read on.
pub const PROBE: Domain = Domain::new("probe");

#[derive(mfdk::Parameters, Clone, PartialEq, Debug)]
pub struct Config {
    /// The most flows watched.
    #[mfdk(change = breaking, default = 4, range = 1..=64)]
    pub flows: u16,
}

#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct State {}

#[mfdk::function(name = "probe", compute_version = 1)]
#[derive(Default)]
pub struct Probe;

impl Component for Probe {
    type Config = Config;
    type Command = NoCommands;
    type State = State;
    type Params = State;

    fn describe(d: &mut Describe) {
        d.profile(Profile::singleton())
            .state_class(StateClass::Stateless);
        d.domain(PROBE)
            .rate(Rate::lit(50, 1))
            .execution(Exec::HardRt)
            .compute_us(10);
        d.input(WATCHED)
            .formats(["video/v210"])
            .card(Card::param(Config::FLOWS));
    }

    fn reduce(_: &mut State, cmd: &NoCommands, _: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        match *cmd {}
    }

    fn derive(s: &State, _: &Config) -> State {
        *s
    }

    fn process(&mut self, _: &mut Tick<'_>, _: &State) -> Outcome {
        Outcome::Write
    }
}
