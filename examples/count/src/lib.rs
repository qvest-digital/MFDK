//! A tick counter: one data output on a hard-rt domain at 50 grains per
//! second, each grain the number of ticks the function processed plus the
//! `offset` its commands set, a `u64` little-endian. The count is signal
//! state the function's `self` holds, unbounded in class, so a replica
//! that joins a running set takes it by replay from a donor's copy. It
//! runs as a singleton by default and offers lockstep N.
//!
//! `mfdk.descriptor.json` beside this crate is what it declares.

use mfdk::{
    ApplyCtx, Component, Data, Describe, Domain, Exec, Identity, Mode, Nmos, Out, Outcome, Profile,
    Rate, Reject, StateClass, Tick,
};

/// The count output.
pub const COUNT: Out<Data> = Out::new("count");
/// The clock domain of the output.
pub const TICK: Domain = Domain::new("count");

#[derive(mfdk::Parameters, Clone, PartialEq, Debug)]
pub struct Config {}

#[derive(mfdk::Commands, Clone, PartialEq, Debug)]
pub enum Cmd {
    /// Add `offset` to every count written from the apply point on.
    #[mfdk(name = "set_offset", keys = ["/offset"], affects = [COUNT])]
    SetOffset { offset: u32 },
}

#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct State {
    pub offset: u32,
}

#[mfdk::function(name = "count", compute_version = 1)]
#[derive(Default, mfdk::Snapshot)]
pub struct Count {
    /// The ticks processed.
    pub ticks: u64,
}

impl Component for Count {
    type Config = Config;
    type Command = Cmd;
    type State = State;
    type Params = State;

    fn describe(d: &mut Describe) {
        d.profile(Profile::per_booking(Mode::Lockstep))
            .replicas(3, 3..=7)
            .state_class(StateClass::Unbounded)
            .signal_state_max_bytes(64);
        d.nmos(Nmos::on());
        d.domain(TICK)
            .rate(Rate::lit(50, 1))
            .execution(Exec::HardRt)
            .compute_us(100);
        d.output(COUNT)
            .domain(TICK)
            .format("video/smpte291")
            .identity(Identity::L3)
            .nmos_sender()
            .anc(&[(0x60, 0x60)]);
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
        let count = self.ticks + u64::from(p.offset);
        let (_, mut outs) = t.split();
        outs.get_mut(COUNT)[..8].copy_from_slice(&count.to_le_bytes());
        Outcome::Write
    }
}
