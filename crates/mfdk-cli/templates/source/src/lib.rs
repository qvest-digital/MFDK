//! {{name}}: one data output on a soft-rt pull domain at `grain_rate`,
//! each grain its own index, a `u64` little-endian. No tick needs an
//! earlier one: an index has the same grain after a restart. `mfdk new` wrote
//! it; the defaults it chose, the profile and the rate, are marked provisional.
//!
//! The computation is in the `compute` crate; this crate declares the
//! function and hands each step to it. `mfdk.descriptor.json` beside this
//! crate is what it declares.

use mfdk::{
    ApplyCtx, Component, Data, Describe, Domain, Exec, Identity, Mode, NoCommands, Out, Outcome,
    Profile, Rate, Rational, Reject, Tick,
};

/// The count output.
pub const COUNT: Out<Data> = Out::new("count");
/// The clock domain of the output.
pub const TICK: Domain = Domain::new("tick");

#[derive(mfdk::Parameters, Clone, PartialEq, Debug)]
pub struct Config {
    /// The rate of the output.
    #[mfdk(
        change = breaking,
        default = "50/1",
        provisional,
        rates = [
            "24000/1001", "24/1", "25/1", "30000/1001",
            "30/1", "50/1", "60000/1001", "60/1"
        ]
    )]
    pub grain_rate: Rational,
}

#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct State {}

#[mfdk::function(name = "{{name}}", compute_version = 1)]
#[derive(Default)]
pub struct Generator;

impl Component for Generator {
    type Config = Config;
    type Command = NoCommands;
    type State = State;
    type Params = Config;

    fn describe(d: &mut Describe) {
        d.profile(Profile::per_booking(Mode::Lockstep).provisional().witness())
            .replicas(3, 3..=7);
        d.domain(TICK)
            .rate(Rate::param(Config::GRAIN_RATE))
            .execution(Exec::SoftRtPull)
            .compute_us(100);
        d.output(COUNT)
            .domain(TICK)
            .format("video/smpte291")
            .max_bytes(compute::GRAIN_BYTES as u32)
            .identity(Identity::L3);
    }

    fn reduce(_: &mut State, cmd: &NoCommands, _: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        match *cmd {}
    }

    fn derive(_: &State, cfg: &Config) -> Config {
        cfg.clone()
    }

    fn process(&mut self, t: &mut Tick<'_>, _: &Config) -> Outcome {
        let index = t.index();
        let (_, mut outs) = t.split();
        compute::write(outs.get_mut(COUNT), index);
        Outcome::Write
    }
}
