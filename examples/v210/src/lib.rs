//! A v210 video pass-through: a hard-rt domain at the grain rate, one
//! input and one output whose geometry follows the input's flow, each
//! grain copied as it is. It runs as a singleton, lockstep N or two
//! engines and a witness, at identity L3, so replicas that compute other
//! pictures are found by their unit hashes.
//!
//! `mfdk.descriptor.json` beside this crate is what it declares.

use mfdk::{
    ApplyCtx, Caps, Component, Describe, Domain, Exec, Fill, Geometry, Identity, In, Mode, Nmos,
    NoCommands, Out, Outcome, Profile, Rate, Rational, Read, Reject, StateClass, Tick, Video,
};

/// The input, v210 up to 1920x1080.
pub const SRC: In<Video> = In::new("src");
/// The output, at the input's frame.
pub const CLEAN: Out<Video> = Out::new("clean");
/// The clock domain of the ports.
pub const VIDEO: Domain = Domain::new("video");

#[derive(mfdk::Parameters, Clone, PartialEq, Debug)]
pub struct Config {
    /// The grain rate of the input and the output.
    #[mfdk(
        change = breaking,
        default = "50/1",
        rates = ["25/1", "30000/1001", "30/1", "50/1", "60000/1001", "60/1"]
    )]
    pub rate: Rational,
}

#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct State {}

#[mfdk::function(name = "v210-pass", compute_version = 1)]
#[derive(Default)]
pub struct Pass;

impl Component for Pass {
    type Config = Config;
    type Command = NoCommands;
    type State = State;
    type Params = State;

    fn describe(d: &mut Describe) {
        d.profile(Profile::per_booking(Mode::Lockstep).witness())
            .replicas(3, 3..=7)
            .state_class(StateClass::Stateless);
        d.nmos(Nmos::on());
        d.domain(VIDEO)
            .rate(Rate::param(Config::RATE))
            .execution(Exec::HardRt)
            // For this copy. Declare the p99.99 mfdk check reports for yours.
            .compute_us(2_000);
        d.input(SRC)
            .formats(["video/v210"])
            .caps(Caps::video(["video/v210"]).frame(1920, 1080))
            .fill(Fill::Black)
            .nmos_receiver();
        d.output(CLEAN)
            .domain(VIDEO)
            .format("video/v210")
            .identity(Identity::L3)
            .nmos_sender()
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
            // A black fill with nothing to render is an empty grain, as is
            // a repeat before the first good one: no picture to pass. With
            // a black fill declared, only the harness reads `Missing`.
            _ => Outcome::Invalid,
        }
    }
}
