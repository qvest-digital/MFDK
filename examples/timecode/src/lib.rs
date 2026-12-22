//! An ST 12-2 timecode generator: one L3 data output of ATC packets in
//! SMPTE 291 data grains, on a soft-rt pull domain at the grain rate. It
//! runs as a singleton, lockstep N or two engines and a witness, chosen
//! per instance, a singleton by default.
//!
//! `mfdk.descriptor.json` beside this crate is what it declares. Each
//! grain holds the label and the user bits, both `u32` little-endian; the
//! ST 12-2 packet framing around them is not written yet.
//!
//! A label HH:MM:SS:FF is written as the number
//! `((HH * 60 + MM) * 60 + SS) * fps + FF`, with `fps` the frame numbers
//! of a second: 30 at 29.97, 60 at 59.94. FF runs over all of them; ST
//! 12-1 counts frame pairs above 30, FF / 2.
//!
//! In time-of-day mode the count starts again at 00:00:00:00 with the
//! first grain at or after each local midnight, above 30 with the first
//! pair of grains, so an even index always starts a pair, as in ST 2059-1.
//! In free-run it goes on from the jam, whose grain starts a pair if its
//! label does.
//!
//! The midnight follows from the grain's index alone, which counts from
//! the TAI epoch, and from `tai_utc_s` and `utc_offset_s`, so every replica
//! writes the same label and no clock is read. At 25, 30, 50 and 60 the
//! label is the time of day. At 29.97 and 59.94 the day has no whole number
//! of frames:
//!
//! - with `drop_frame`, each minute but every tenth skips its first 2
//!   frame numbers, 4 at 59.94, and the label stays within 0.15 s of the
//!   time of day. A day has 2 or 3 frames more than labels, 4 or 6 at
//!   59.94: they are labelled from 00:00:00:00, and midnight starts there
//!   again;
//! - without it, the label falls behind by 3.6 s an hour, and the day ends
//!   at 23:58:33.
//!
//! `drop_frame` changes nothing at the other rates.

use mfdk::{
    ApplyCtx, Component, Data, Describe, Domain, Exec, Identity, Idx, Mode, Nmos, Out, Outcome,
    Profile, Rate, Rational, Reject, Tick,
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

/// What each tick reads: the state and the configuration.
#[derive(Clone, PartialEq, Debug)]
pub struct Params {
    pub state: State,
    pub config: Config,
}

#[mfdk::function(name = "tcgen", compute_version = 2)]
#[derive(Default)]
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
            .compute_us(1_000)
            .ahead_ms(40);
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
                let (fps, drop) = numbering(ctx.config());
                if i128::from(tc_frames) >= frames_per_day(fps, drop) {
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
            config: cfg.clone(),
        }
    }

    fn process(&mut self, t: &mut Tick<'_>, p: &Params) -> Outcome {
        let frames = label(p, t.index());
        let (_, mut outs) = t.split();
        let grain = outs.get_mut(TC);
        grain[..4].copy_from_slice(&frames.to_le_bytes());
        grain[4..8].copy_from_slice(&p.state.user_bits.to_le_bytes());
        Outcome::Write
    }
}

/// The frame numbers of a second, and how many of them each minute but
/// every tenth skips.
fn numbering(cfg: &Config) -> (i128, i128) {
    let (n, d) = rate(cfg);
    let fps = (n + d - 1) / d;
    let drop = if cfg.drop_frame && d == 1001 {
        fps / 15
    } else {
        0
    };
    (fps, drop)
}

fn rate(cfg: &Config) -> (i128, i128) {
    (
        i128::from(cfg.grain_rate.numerator),
        i128::from(cfg.grain_rate.denominator.max(1)),
    )
}

/// The labels from 00:00:00:00 to 23:59:59 and its last frame number.
fn frames_per_day(fps: i128, drop: i128) -> i128 {
    86_400 * fps - (1_440 - 144) * drop
}

/// The label of grain `index`: the frames since the jam in free-run, else
/// since local midnight, as the number of their label.
fn label(p: &Params, index: u64) -> u32 {
    let (cfg, s) = (&p.config, &p.state);
    let (fps, drop) = numbering(cfg);
    let frames = if s.mode == 1 {
        i128::from(s.tc_frames) + i128::from(index) - i128::from(s.at.0)
    } else {
        // Exact, in units of 1/n s: a day is no whole number of frames at
        // n/1001.
        let (n, d) = rate(cfg);
        let shift = i128::from(cfg.tai_utc_s) - i128::from(cfg.utc_offset_s);
        // Above 30 the day starts with a pair of grains.
        let unit = if fps > 30 { 2 } else { 1 };
        let (index, second) = (i128::from(index), i128::from(index) % unit);
        let start = (index - second) * d - shift * n;
        start.rem_euclid(86_400 * n) / (unit * d) * unit + second
    };
    let frames = frames.rem_euclid(frames_per_day(fps, drop));
    // Nine minutes in ten drop; the first of the ten is longer by `drop`.
    let (tens, rest) = (
        frames / (600 * fps - 9 * drop),
        frames % (600 * fps - 9 * drop),
    );
    (frames + drop * (9 * tens + (rest - drop) / (60 * fps - drop))) as u32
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
        assert!(p.config.drop_frame);
        assert_eq!(p.state, State::default());
    }

    struct NoInputs;
    impl mfdk::Inputs for NoInputs {
        fn grain(&self, _: &str) -> mfdk::Read<&[u8]> {
            mfdk::Read::Missing
        }
        fn samples(&self, _: &str) -> mfdk::Read<&dyn mfdk::Samples> {
            mfdk::Read::Missing
        }
        fn events(&self, _: &str) -> mfdk::Read<mfdk::Envelope<'_>> {
            mfdk::Read::Missing
        }
        fn state(&self, _: &str) -> mfdk::InputState {
            mfdk::InputState::Live
        }
        fn source(&self, _: &str) -> Option<mfdk::Source<'_>> {
            None
        }
    }
    struct Grain([u8; 4096]);
    impl mfdk::Outputs for Grain {
        fn grain(&mut self, _: &str) -> &mut [u8] {
            &mut self.0
        }
        fn samples(&mut self, _: &str) -> &mut dyn mfdk::SamplesMut {
            unreachable!("the generator has no audio output")
        }
        fn events(&mut self, _: &str) -> mfdk::EnvelopeWriter<'_> {
            unreachable!("the generator has no event output")
        }
        fn grains<'s>(&'s mut self, _: &[&str], _: &mut [&'s mut [u8]]) {
            unreachable!("the generator takes one output")
        }
    }

    fn tick(p: &super::Params, index: u64) -> (u32, u32) {
        let mut grain = Grain([0; 4096]);
        let mut t = mfdk::Tick::new(index..index + 1, 0, &NoInputs, &mut grain);
        let mut signal = mfdk::Signal::<TcGen>::default();
        assert_eq!(signal.process(&mut t, p), mfdk::Outcome::Write);
        let word = |i: usize| u32::from_le_bytes(grain.0[i..i + 4].try_into().unwrap());
        (word(0), word(4))
    }

    #[test]
    fn a_free_run_label_counts_grains_from_the_jam() {
        let cfg = config(50, 1);
        let mut s = State::default();
        let at = Harness.time_of(Rate::new(50, 1).unwrap(), 1_000);
        run(&cfg, &mut s, Cmd::Jam { tc_frames: 10 }, at, 1024);
        s.user_bits = 0xa5;
        let p = TcGen::mfdk_derive(&s, &cfg);
        assert_eq!(tick(&p, 1_000), (10, 0xa5));
        assert_eq!(tick(&p, 1_005), (15, 0xa5));
        // The label wraps at midnight.
        assert_eq!(tick(&p, 1_000 + 86_400 * 50 - 10), (0, 0xa5));
    }

    /// The label of grain `index` as text.
    fn text(p: &super::Params, index: u64) -> String {
        let fps = super::numbering(&p.config).0 as u32;
        let n = tick(p, index).0;
        let (s, ff) = (n / fps, n % fps);
        format!("{:02}:{:02}:{:02}:{ff:02}", s / 3600, s / 60 % 60, s % 60)
    }

    /// The first grain at or after `utc_s`, 37 s behind TAI, above 30 the
    /// first of a pair.
    fn first_at(cfg: &Config, utc_s: u64) -> u64 {
        let (n, d) = (
            cfg.grain_rate.numerator as u64,
            cfg.grain_rate.denominator as u64,
        );
        let unit = if n > 30 * d { 2 } else { 1 };
        ((utc_s + 37) * n).div_ceil(unit * d) * unit
    }

    // Labels at frames counted from the first grain of 2027-01-01 UTC, and
    // of the last grain of that day.
    #[test]
    fn a_time_of_day_label_counts_from_midnight() {
        const DAY: u64 = T0 / 1_000_000_000;
        type Case = (i64, i64, bool, &'static [(u64, &'static str)], &'static str);
        let cases: [Case; 7] = [
            (
                25,
                1,
                false,
                &[(1_499, "00:00:59:24"), (1_500, "00:01:00:00")],
                "23:59:59:24",
            ),
            (
                50,
                1,
                true,
                &[(2_999, "00:00:59:49"), (3_000, "00:01:00:00")],
                "23:59:59:49",
            ),
            (
                30,
                1,
                true,
                &[(1_799, "00:00:59:29"), (1_800, "00:01:00:00")],
                "23:59:59:29",
            ),
            (
                30_000,
                1_001,
                false,
                &[(1_800, "00:01:00:00"), (1_294_705, "11:59:16:25")],
                "23:58:33:20",
            ),
            (
                30_000,
                1_001,
                true,
                &[
                    (1_799, "00:00:59:29"),
                    (1_800, "00:01:00:02"),
                    (3_597, "00:01:59:29"),
                    (3_598, "00:02:00:02"),
                    (17_981, "00:09:59:29"),
                    (17_982, "00:10:00:00"),
                    (17_984, "00:10:00:02"),
                    (1_294_705, "12:00:00:01"),
                    (2_589_407, "23:59:59:29"),
                    (2_589_408, "00:00:00:00"),
                ],
                "00:00:00:02",
            ),
            (
                60_000,
                1_001,
                false,
                &[(3_600, "00:01:00:00"), (2_589_410, "11:59:16:50")],
                "23:58:33:41",
            ),
            (
                60_000,
                1_001,
                true,
                &[
                    (3_599, "00:00:59:59"),
                    (3_600, "00:01:00:04"),
                    (35_963, "00:09:59:59"),
                    (35_964, "00:10:00:00"),
                    (2_589_410, "12:00:00:02"),
                    (5_178_815, "23:59:59:59"),
                    (5_178_816, "00:00:00:00"),
                ],
                "00:00:00:05",
            ),
        ];
        for (n, d, drop_frame, labels, last) in cases {
            let mut cfg = config(n, d);
            cfg.drop_frame = drop_frame;
            let p = TcGen::mfdk_derive(&State::default(), &cfg);
            let (first, next) = (first_at(&cfg, DAY), first_at(&cfg, DAY + 86_400));
            for &(frames, label) in [(0, "00:00:00:00")].iter().chain(labels) {
                assert_eq!(text(&p, first + frames), label, "{n}/{d} {drop_frame}");
            }
            assert_eq!(text(&p, next - 1), last, "{n}/{d} {drop_frame}");
            assert_eq!(text(&p, next), "00:00:00:00", "{n}/{d} {drop_frame}");
            // An hour east, local midnight is an hour earlier.
            cfg.utc_offset_s = 3_600;
            let east = TcGen::mfdk_derive(&State::default(), &cfg);
            let midnight = first_at(&cfg, DAY - 3_600);
            assert_eq!(text(&east, midnight), "00:00:00:00", "{n}/{d}");
        }
    }

    // ST 12-1 gives a pair of frames one label above 30, and ST 2059-1
    // counts the pairs from the epoch. At 59.94 the first grain after
    // midnight is the second of a pair on about half of the days.
    #[test]
    fn a_day_starts_with_a_pair_of_grains_above_30() {
        for drop_frame in [false, true] {
            let mut cfg = config(60_000, 1_001);
            cfg.drop_frame = drop_frame;
            let p = TcGen::mfdk_derive(&State::default(), &cfg);
            let mut second = 0;
            for day in 0..4 {
                let utc_s = T0 / 1_000_000_000 + 86_400 * day;
                second += ((utc_s + 37) * 60_000).div_ceil(1_001) % 2;
                let start = first_at(&cfg, utc_s);
                assert_eq!(text(&p, start), "00:00:00:00");
                for pair in start / 2 - 5..start / 2 + 5 {
                    let n = tick(&p, 2 * pair).0;
                    assert_eq!((n % 2, tick(&p, 2 * pair + 1).0), (0, n + 1), "{pair}");
                }
            }
            assert_ne!(second, 0, "no midnight inside a pair");
        }
    }

    // A free-run day is the labels of 24 hours, not 24 hours of frames.
    #[test]
    fn a_free_run_label_wraps_after_its_last_label() {
        for (n, drop_frame, frames) in [
            (30_000, false, 2_592_000),
            (30_000, true, 2_589_408),
            (60_000, false, 5_184_000),
            (60_000, true, 5_178_816),
        ] {
            let mut cfg = config(n, 1_001);
            cfg.drop_frame = drop_frame;
            let mut s = State::default();
            let past = Cmd::Jam { tc_frames: frames };
            let refused = run(&cfg, &mut s, past, T0, 1024);
            assert_eq!(refused, Effect::Failed("tc_out_of_range"));
            let last = Cmd::Jam {
                tc_frames: frames - 1,
            };
            assert_eq!(run(&cfg, &mut s, last, T0, 1024), Effect::Applied);
            let p = TcGen::mfdk_derive(&s, &cfg);
            let ff = if n == 30_000 { 29 } else { 59 };
            assert_eq!(text(&p, s.at.0), format!("23:59:59:{ff}"));
            assert_eq!(text(&p, s.at.0 + 1), "00:00:00:00");
        }
    }

    #[test]
    fn the_function_attribute_names_the_function() {
        assert_eq!(<TcGen as Function>::NAME, "tcgen");
        assert_eq!(<TcGen as Function>::COMPUTE_VERSION, 2);
    }
}
