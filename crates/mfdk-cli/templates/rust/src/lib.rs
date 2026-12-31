//! {{name}}: one data output on a hard-rt domain at 50 grains per second,
//! each grain the number of ticks processed plus the `offset` its
//! commands set, a `u64` little-endian. `mfdk new` wrote it; the defaults
//! it chose, the profile among them, are marked provisional.
//!
//! The computation is in the `compute` crate; this crate declares the
//! function and hands each step to it. `mfdk.descriptor.json` beside this
//! crate is what it declares.

use mfdk::{
    ApplyCtx, Component, Data, Describe, Domain, Exec, Identity, Mode, Out, Outcome, Profile, Rate,
    Reject, StateClass, Tick,
};

/// The count output.
pub const COUNT: Out<Data> = Out::new("count");
/// The clock domain of the output.
pub const TICK: Domain = Domain::new("tick");

#[derive(mfdk::Parameters, Clone, PartialEq, Debug)]
pub struct Config {}

#[derive(mfdk::Commands, Clone, PartialEq, Debug)]
pub enum Cmd {
    /// Add `offset` to every count written from the apply point on.
    #[mfdk(name = "set_offset", keys = ["/offset"])]
    SetOffset { offset: u32 },
}

#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct State {
    pub offset: u32,
}

#[mfdk::function(name = "{{name}}", compute_version = 1)]
#[derive(Default, mfdk::Snapshot)]
pub struct Counter {
    /// The ticks processed.
    pub ticks: u64,
}

impl Component for Counter {
    type Config = Config;
    type Command = Cmd;
    type State = State;
    type Params = State;

    fn describe(d: &mut Describe) {
        d.profile(Profile::per_booking(Mode::Lockstep).provisional().witness())
            .replicas(3, 3..=7)
            .state_class(StateClass::Unbounded)
            .signal_state_max_bytes(64);
        d.domain(TICK)
            .rate(Rate::lit(50, 1))
            .execution(Exec::HardRt)
            .compute_us(100);
        // Every grain commits 4096 bytes; `.max_bytes(n)` makes it n.
        d.output(COUNT)
            .domain(TICK)
            .format("video/smpte291")
            .identity(Identity::L3);
    }

    fn reduce(s: &mut State, cmd: &Cmd, _: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        match *cmd {
            Cmd::SetOffset { offset } => s.offset = offset,
        }
        Ok(())
    }

    fn derive(s: &State, _: &Config) -> State {
        *s
    }

    fn process(&mut self, t: &mut Tick<'_>, p: &State) -> Outcome {
        self.ticks += 1;
        let (_, mut outs) = t.split();
        compute::write(outs.get_mut(COUNT), compute::count(self.ticks, p.offset));
        Outcome::Write
    }
}
