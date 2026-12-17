//! An ST 12-2 timecode generator: one L3 data output of ATC packets in
//! SMPTE 291 data grains, on a soft-rt pull domain at the grain rate. It
//! runs as a singleton, lockstep N or two engines and a witness, chosen
//! per booking, a singleton by default.
//!
//! This is its declaration; `mfdk.descriptor.json` beside this crate is
//! what it declares.

use mfdk::{
    ApplyCtx, Component, Data, Describe, Domain, Exec, Identity, Idx, Mode, Nmos, Out, Profile,
    Rate, Rational, Reject,
};

/// The timecode output.
pub const TC: Out<Data> = Out::new("timecode");
/// The clock domain of the output.
pub const TICK: Domain = Domain::new("tc");

#[derive(mfdk::Parameters, Clone, PartialEq, Debug)]
pub struct Config {
    /// Frame rate of the timecode grid.
    #[mfdk(
        change = breaking,
        default = "50/1",
        rates = ["25/1", "30000/1001", "30/1", "50/1", "60000/1001", "60/1"]
    )]
    pub grain_rate: Rational,
    /// Drop-frame labels (29.97 and 59.94 only).
    #[mfdk(change = breaking, default = false)]
    pub drop_frame: bool,
    /// TAI minus UTC in seconds, for time-of-day mode.
    #[mfdk(change = key, default = 37)]
    pub tai_utc_s: i32,
    /// Local offset from UTC in seconds, for time-of-day mode.
    #[mfdk(change = key, default = 0)]
    pub utc_offset_s: i32,
}

#[derive(mfdk::Commands, Clone, PartialEq, Debug)]
pub enum Cmd {
    /// Free-run from `tc_frames`, frames since midnight, at the apply
    /// point.
    #[mfdk(name = "jam", keys = ["/mode", "/at", "/tc_frames"], affects = [TC])]
    Jam { tc_frames: u32 },
    /// Follow the time of day.
    #[mfdk(name = "time_of_day", keys = ["/mode"], affects = [TC])]
    TimeOfDay {},
    /// Set the user bits of every label.
    #[mfdk(name = "set_user_bits", keys = ["/user_bits"], affects = [TC])]
    SetUserBits { bits: u32 },
}

/// `mode` is 0 for time of day and 1 for free-run; a `u32`, as the C
/// declaration of the same function has no enum.
#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct State {
    pub mode: u32,
    pub at: Idx,
    pub tc_frames: u32,
    pub user_bits: u32,
}

/// What each tick reads: the state, and whether labels drop frames.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Params {
    pub state: State,
    pub drop_frame: bool,
}

#[mfdk::function(name = "tcgen", compute_version = 1)]
pub struct TcGen;

impl Component for TcGen {
    type Config = Config;
    type Command = Cmd;
    type State = State;
    type Params = Params;

    fn describe(d: &mut Describe) {
        d.profile(Profile::per_booking(Mode::Lockstep).witness())
            .replicas(3, 3..=7);
        d.nmos(Nmos::on());
        d.domain(TICK)
            .rate(Rate::param(Config::GRAIN_RATE))
            .execution(Exec::SoftRtPull)
            .compute_us(1_000);
        d.output(TC)
            .domain(TICK)
            .format("video/smpte291")
            .identity(Identity::L3)
            .nmos_sender()
            .anc(&[(0x60, 0x60)]);
    }

    fn reduce(s: &mut State, cmd: &Cmd, ctx: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        match *cmd {
            Cmd::Jam { tc_frames } => {
                let rate = ctx.config().grain_rate;
                let per_day = 86_400 * rate.numerator / rate.denominator.max(1);
                if i64::from(tc_frames) >= per_day {
                    return Err(Reject::new("tc_out_of_range"));
                }
                s.mode = 1;
                s.at = Idx(ctx.index(TICK));
                s.tc_frames = tc_frames;
            }
            Cmd::TimeOfDay {} => s.mode = 0,
            Cmd::SetUserBits { bits } => s.user_bits = bits,
        }
        Ok(())
    }

    fn derive(s: &State, cfg: &Config) -> Params {
        Params {
            state: *s,
            drop_frame: cfg.drop_frame,
        }
    }
}

#[cfg(test)]
mod tests {
    use mfdk::{ApplyCtx, Effect, Function, Idx, Rational, apply};
    use mfdk_time::{Harness, IndexMath, Rate};

    use super::{Cmd, Config, State, TICK, TcGen};

    const T0: u64 = 1_798_761_600_000_000_000;

    fn config(numerator: i64, denominator: i64) -> Config {
        Config {
            grain_rate: Rational::new(numerator, denominator),
            drop_frame: false,
            tai_utc_s: 37,
            utc_offset_s: 0,
        }
    }

    fn run(cfg: &Config, s: &mut State, cmd: Cmd, at: u64, max: usize) -> Effect {
        let r = cfg.grain_rate;
        let rates = [(TICK, Rate::new(r.numerator, r.denominator).unwrap())];
        let ctx = ApplyCtx::new(cfg, at, None, &rates, &Harness);
        apply::<TcGen>(s, &cmd, &ctx, max).unwrap()
    }

    #[test]
    fn a_jam_takes_effect_from_the_first_grain_at_its_apply_point() {
        for (n, d) in [(25, 1), (50, 1), (60000, 1001), (30000, 1001)] {
            let cfg = config(n, d);
            let rate = Rate::new(n, d).unwrap();
            let at = Harness.time_of(rate, 1_000_000) + 1;
            let mut s = State::default();
            let jam = Cmd::Jam { tc_frames: 10 };
            assert_eq!(run(&cfg, &mut s, jam, at, 1024), Effect::Applied);
            assert_eq!((s.mode, s.at, s.tc_frames), (1, Idx(1_000_001), 10));
        }
    }

    #[test]
    fn a_command_that_changes_nothing_is_unchanged() {
        let cfg = config(50, 1);
        let mut s = State::default();
        let bits = || Cmd::SetUserBits { bits: 7 };
        assert_eq!(run(&cfg, &mut s, bits(), T0, 1024), Effect::Applied);
        assert_eq!(run(&cfg, &mut s, bits(), T0, 1024), Effect::Unchanged);
    }

    #[test]
    fn a_refused_command_leaves_the_state_as_it_was() {
        let cfg = config(50, 1);
        let mut s = State::default();
        let late = Cmd::Jam {
            tc_frames: 86_400 * 50,
        };
        assert_eq!(
            run(&cfg, &mut s, late, T0, 1024),
            Effect::Failed("tc_out_of_range")
        );
        assert_eq!(s, State::default());
    }

    #[test]
    fn a_result_above_the_state_bound_is_state_too_large() {
        let cfg = config(50, 1);
        let mut s = State::default();
        let bits = Cmd::SetUserBits { bits: 7 };
        let effect = run(&cfg, &mut s, bits, T0, 4);
        assert_eq!(effect, Effect::Failed("state_too_large"));
        assert_eq!(s, State::default());
    }

    #[test]
    fn samples_count_the_grains_in_a_span_from_the_apply_point() {
        let s = |n, d, ms| {
            let cfg = config(n, d);
            let rates = [(TICK, Rate::new(n, d).unwrap())];
            ApplyCtx::new(&cfg, T0, None, &rates, &Harness).samples(TICK, ms)
        };
        assert_eq!(s(50, 1, 1000), 50);
        assert_eq!(s(48000, 1, 20), 960);
        assert_eq!(s(60000, 1001, 1001), 60);
    }

    #[test]
    fn the_reduce_entry_point_runs_the_function_reducer() {
        let cfg = config(50, 1);
        let rates = [(TICK, Rate::new(50, 1).unwrap())];
        let ctx = ApplyCtx::new(&cfg, T0, None, &rates, &Harness);
        let mut s = State::default();
        TcGen::mfdk_reduce(&mut s, &Cmd::SetUserBits { bits: 9 }, &ctx).unwrap();
        assert_eq!(s.user_bits, 9);
    }

    #[test]
    fn derive_reads_the_state_and_the_configuration() {
        let mut cfg = config(50, 1);
        cfg.drop_frame = true;
        let p = TcGen::mfdk_derive(&State::default(), &cfg);
        assert!(p.drop_frame);
        assert_eq!(p.state, State::default());
    }

    #[test]
    fn the_function_attribute_names_the_function() {
        assert_eq!(<TcGen as Function>::NAME, "tcgen");
        assert_eq!(<TcGen as Function>::COMPUTE_VERSION, 1);
    }
}
