//! The harness on audio and video ports: synthesised inputs, outputs laid
//! out by their geometry, and the rows they give.

use mfdk::golden;
use mfdk::test::{Harness, Synth};
use mfdk::{
    ApplyCtx, Audio, Caps, Component, Describe, Domain, EntryPoints, Exec, Expr, Function,
    Geometry, In, Interlace, Out, Outcome, Profile, Rate, Read, Reject, Tick, Video,
};
use mfdk_describe::tick::Entry;

const MIC: In<Audio> = In::new("mic");
const HALF: Out<Audio> = Out::new("half");
const SRC: In<Video> = In::new("src");
const CLEAN: Out<Video> = Out::new("clean");
const D: Domain = Domain::new("d");

#[derive(mfdk::Parameters, Clone)]
pub struct Config {
    /// The audio output's channel count.
    #[mfdk(change = breaking, default = 2, range = 1..=2)]
    pub channels: u16,
}

#[derive(mfdk::Commands, Clone)]
pub enum Cmd {
    #[mfdk(name = "set", keys = ["/on"], affects = [HALF])]
    Set { on: bool },
}

#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct St {
    pub on: bool,
}

// `#[mfdk::function]` would add a test of a committed descriptor, which
// this crate has none of, so the entry points are spelled out.
macro_rules! entry_points {
    ($name:ident) => {
        impl Function for $name {
            const NAME: &'static str = "media";
            const COMPUTE_VERSION: u32 = 1;
        }

        impl Entry for $name {
            fn mfdk_process(&mut self, t: &mut Tick<'_>, p: &St) -> Outcome {
                Component::process(self, t, p)
            }
        }

        impl EntryPoints for $name {
            fn run_reduce(s: &mut St, cmd: &Cmd, ctx: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
                <$name as Component>::reduce(s, cmd, ctx)
            }

            fn run_derive(s: &St, cfg: &Config) -> St {
                <$name as Component>::derive(s, cfg)
            }
        }
    };
}

/// Halves each sample of its input on every channel of its output.
#[derive(Default)]
pub struct Halver;
entry_points!(Halver);

impl Component for Halver {
    type Config = Config;
    type Command = Cmd;
    type State = St;
    type Params = St;

    fn describe(d: &mut Describe) {
        d.profile(Profile::singleton());
        d.domain(D)
            .rate(Rate::lit(48_000, 1))
            .block(48u32)
            .execution(Exec::HardRt)
            .compute_us(100);
        d.input(MIC)
            .formats(["audio/float32"])
            .caps(Caps::audio(["audio/float32"]).channels(2));
        d.output(HALF)
            .domain(D)
            .format("audio/float32")
            .geometry(Geometry::audio(Expr::param(Config::CHANNELS)));
    }

    fn reduce(s: &mut St, cmd: &Cmd, _: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        let Cmd::Set { on } = *cmd;
        s.on = on;
        Ok(())
    }

    fn derive(s: &St, _: &Config) -> St {
        *s
    }

    fn process(&mut self, t: &mut Tick<'_>, _: &St) -> Outcome {
        let (ins, mut outs) = t.split();
        let Read::Ready(mic) = ins.samples(MIC) else {
            return Outcome::Invalid;
        };
        let half = outs.samples(HALF);
        for c in 0..half.channels() {
            // A channel comes in two fragments where a ring wraps.
            let [a, b] = mic.channel(c);
            let mic = a.as_chunks::<4>().0.iter().chain(b.as_chunks::<4>().0);
            let [a, b] = half.channel(c);
            let half = a.as_chunks_mut::<4>().0.iter_mut();
            for (o, i) in half.chain(b.as_chunks_mut::<4>().0).zip(mic) {
                *o = (f32::from_le_bytes(*i) / 2.0).to_le_bytes();
            }
        }
        Outcome::Write
    }
}

/// Halves only each channel's first fragment, as a function that
/// ignores a ring's wrap does.
#[derive(Default)]
pub struct FirstOnly;
entry_points!(FirstOnly);

impl Component for FirstOnly {
    type Config = Config;
    type Command = Cmd;
    type State = St;
    type Params = St;

    fn describe(d: &mut Describe) {
        Halver::describe(d);
    }

    fn reduce(s: &mut St, cmd: &Cmd, ctx: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        Halver::reduce(s, cmd, ctx)
    }

    fn derive(s: &St, cfg: &Config) -> St {
        Halver::derive(s, cfg)
    }

    fn process(&mut self, t: &mut Tick<'_>, _: &St) -> Outcome {
        let (ins, mut outs) = t.split();
        let Read::Ready(mic) = ins.samples(MIC) else {
            return Outcome::Invalid;
        };
        let half = outs.samples(HALF);
        for c in 0..half.channels() {
            let ([out, _], [mic, _]) = (half.channel(c), mic.channel(c));
            for (o, i) in out
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(mic.as_chunks::<4>().0)
            {
                *o = (f32::from_le_bytes(*i) / 2.0).to_le_bytes();
            }
        }
        Outcome::Write
    }
}

/// Halves each channel fragment by fragment, the input's first into the
/// output's first, as a function that takes both rings to wrap alike
/// does.
#[derive(Default)]
pub struct Paired;
entry_points!(Paired);

impl Component for Paired {
    type Config = Config;
    type Command = Cmd;
    type State = St;
    type Params = St;

    fn describe(d: &mut Describe) {
        Halver::describe(d);
    }

    fn reduce(s: &mut St, cmd: &Cmd, ctx: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        Halver::reduce(s, cmd, ctx)
    }

    fn derive(s: &St, cfg: &Config) -> St {
        Halver::derive(s, cfg)
    }

    fn process(&mut self, t: &mut Tick<'_>, _: &St) -> Outcome {
        let (ins, mut outs) = t.split();
        let Read::Ready(mic) = ins.samples(MIC) else {
            return Outcome::Invalid;
        };
        let half = outs.samples(HALF);
        for c in 0..half.channels() {
            for (out, mic) in half.channel(c).into_iter().zip(mic.channel(c)) {
                for (o, i) in out
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(mic.as_chunks::<4>().0)
                {
                    *o = (f32::from_le_bytes(*i) / 2.0).to_le_bytes();
                }
            }
        }
        Outcome::Write
    }
}

/// Copies its input to an output that follows the input's geometry.
#[derive(Default)]
pub struct Pass;
entry_points!(Pass);

impl Component for Pass {
    type Config = Config;
    type Command = Cmd;
    type State = St;
    type Params = St;

    fn describe(d: &mut Describe) {
        d.profile(Profile::singleton());
        d.domain(D)
            .rate(Rate::lit(50, 1))
            .execution(Exec::HardRt)
            .compute_us(1_000);
        d.input(SRC)
            .formats(["video/v210"])
            .caps(Caps::video(["video/v210"]).frame(96, 4));
        d.output(CLEAN)
            .domain(D)
            .format("video/v210")
            .geometry(Geometry::follow(SRC));
    }

    fn reduce(s: &mut St, cmd: &Cmd, _: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        let Cmd::Set { on } = *cmd;
        s.on = on;
        Ok(())
    }

    fn derive(s: &St, _: &Config) -> St {
        *s
    }

    fn process(&mut self, t: &mut Tick<'_>, _: &St) -> Outcome {
        let (ins, mut outs) = t.split();
        let Read::Ready(src) = ins.get(SRC) else {
            return Outcome::Invalid;
        };
        outs.get_mut(CLEAN).copy_from_slice(src);
        Outcome::Write
    }
}

/// Copies the halves of its input that each of `$takes` names, taking its
/// output once for each, leaves the rest of the grain as it was lent, and
/// calls the tick `$outcome`.
macro_rules! halves {
    ($name:ident, $takes:expr, $outcome:expr) => {
        #[derive(Default)]
        pub struct $name;
        entry_points!($name);

        impl Component for $name {
            type Config = Config;
            type Command = Cmd;
            type State = St;
            type Params = St;

            fn describe(d: &mut Describe) {
                Pass::describe(d);
            }

            fn reduce(s: &mut St, cmd: &Cmd, ctx: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
                Pass::reduce(s, cmd, ctx)
            }

            fn derive(s: &St, cfg: &Config) -> St {
                Pass::derive(s, cfg)
            }

            fn process(&mut self, t: &mut Tick<'_>, _: &St) -> Outcome {
                let (ins, mut outs) = t.split();
                let Read::Ready(src) = ins.get(SRC) else {
                    return Outcome::Invalid;
                };
                let half = src.len() / 2;
                for (from, to) in $takes {
                    let part = from * half..to * half;
                    outs.get_mut(CLEAN)[part.clone()].copy_from_slice(&src[part]);
                }
                $outcome
            }
        }
    };
}
halves!(TopHalf, [(0, 1)], Outcome::Write);
halves!(TopHalfInvalid, [(0, 1)], Outcome::Invalid);
halves!(TopHalfSuspect, [(0, 1)], Outcome::Suspect("half"));
halves!(OneTake, [(0, 2)], Outcome::Write);
halves!(TwoTakes, [(0, 1), (1, 2)], Outcome::Write);

fn floats(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks(4)
        .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
        .collect()
}

// An audio input reads `index-stamp@1` on the channels its caps hold, and
// an audio output takes the channel count its geometry gives at the
// booking's parameters.
#[test]
fn an_audio_output_holds_a_tick_of_samples_on_each_channel_of_its_geometry() {
    let run = Harness::<Halver>::new()
        .input(MIC, Synth::IndexStamp)
        .run(0..96);
    let half = floats(run.audio(HALF, 48));
    assert_eq!(half.len(), 2 * 48);
    let stamp = |n: u64, c: u64| ((n * (c + 1) % 65536) as f32 / 65536.0 - 0.5) / 2.0;
    assert_eq!(half[0], stamp(48, 0));
    assert_eq!(half[47], stamp(95, 0));
    assert_eq!(half[48], stamp(48, 1));

    let one = Harness::<Halver>::with_config(Config { channels: 1 })
        .input(MIC, Synth::IndexStamp)
        .run(0..48);
    assert_eq!(
        floats(run.audio(HALF, 0))[..48],
        floats(one.audio(HALF, 0))[..]
    );
}

/// An interlaced component of no input, whose domain runs at `$rate`.
macro_rules! interlaced {
    ($name:ident, $rate:literal) => {
        #[derive(Default)]
        pub struct $name;
        entry_points!($name);

        impl Component for $name {
            type Config = Config;
            type Command = Cmd;
            type State = St;
            type Params = St;

            fn describe(d: &mut Describe) {
                d.profile(Profile::singleton());
                d.domain(D)
                    .rate(Rate::lit($rate, 1))
                    .execution(Exec::HardRt)
                    .compute_us(1_000);
                let geometry = Geometry::video(Expr::lit(96), Expr::lit(4));
                d.output(CLEAN)
                    .domain(D)
                    .format("video/v210")
                    .geometry(geometry.interlace(Interlace::Tff));
            }

            fn reduce(_: &mut St, _: &Cmd, _: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
                Ok(())
            }

            fn derive(s: &St, _: &Config) -> St {
                *s
            }

            fn process(&mut self, t: &mut Tick<'_>, _: &St) -> Outcome {
                t.split().1.get_mut(CLEAN).fill(0x40);
                Outcome::Write
            }
        }
    };
}
interlaced!(Fields, 50);
interlaced!(Frames, 25);

// An interlaced output's grain is one field, half the frame's lines, and
// its domain runs at the field rate; at the frame rate golden mode refuses
// it as an engine does.
#[test]
fn an_interlaced_output_holds_a_field_at_the_field_rate() {
    let run = Harness::<Fields>::new().run(0..3);
    assert_eq!(run.video(CLEAN, 2).len(), 2 * 256);
    const TICKS: &[u8] = br#"{"range": [0, 10]}"#;
    golden::row::<Fields>("fields", TICKS, &mfdk_time::Harness).unwrap();
    let err = golden::row::<Frames>("frames", TICKS, &mfdk_time::Harness).unwrap_err();
    assert!(
        err.to_string().contains("expected 50/1 or 60000/1001"),
        "{err}"
    );
}

// A video output that follows its input takes the frame of the flow the
// harness synthesises at the input's frame cap: 96 pixels in two 128-byte
// groups a line, four lines.
#[test]
fn a_followed_v210_output_takes_the_frame_of_its_input() {
    let run = Harness::<Pass>::new()
        .input(SRC, Synth::IndexStamp)
        .run(0..3);
    let clean = run.video(CLEAN, 2);
    assert_eq!(clean.len(), 4 * 256);
    let word = |line: usize| u32::from_le_bytes(clean[line * 256..][..4].try_into().unwrap());
    assert_eq!(word(0), 2 | 2 << 10 | 2 << 20);
    assert_eq!(word(3), 5 | 5 << 10 | 5 << 20);
    assert_ne!(run.hashes(), Harness::<Pass>::new().run(0..3).hashes());
}

const AUDIO: &[u8] = br#"{"range": [0, 480], "inputs": {"mic": "index-stamp@1"}}"#;
const VIDEO: &[u8] = br#"{"range": [0, 10], "inputs": {"src": "index-stamp@1"}}"#;

// The perturbed run lends each audio channel in two fragments, split at a
// sample that varies by tick, and places every grain off a page: a
// function that reads its ports whole hashes alike in both runs.
#[test]
fn audio_and_video_rows_hash_alike_when_perturbed() {
    golden::row::<Halver>("audio", AUDIO, &mfdk_time::Harness).unwrap();
    golden::row::<Pass>("video", VIDEO, &mfdk_time::Harness).unwrap();
}

// A function that reads and writes only each channel's first fragment
// hashes otherwise in the perturbed run, so its row is refused.
#[test]
fn a_function_reading_only_the_first_fragment_is_refused() {
    let err = golden::row::<FirstOnly>("first", AUDIO, &mfdk_time::Harness).unwrap_err();
    assert!(matches!(err, golden::Error::Determinism(_)), "{err}");
}

// The perturbed run cuts an input's channels and an output's at points
// of their own, as two rings wrap: a function that pairs the input's
// fragments with the output's by position hashes otherwise, so its row
// is refused.
#[test]
fn a_function_pairing_input_and_output_fragments_is_refused() {
    let err = golden::row::<Paired>("paired", AUDIO, &mfdk_time::Harness).unwrap_err();
    assert!(matches!(err, golden::Error::Determinism(_)), "{err}");
}

// A video grain is lent with the bytes an earlier tick left there, which
// differ between replicas: a function that commits a grain it wrote only
// half of is refused, even on a single tick. A tick committed invalid or
// withheld carries no bytes, so what it left unwritten does not matter.
#[test]
fn a_function_committing_unwritten_video_bytes_is_refused() {
    let one = br#"{"range": [0, 1], "inputs": {"src": "index-stamp@1"}}"#;
    for scenario in [VIDEO, one] {
        let err = golden::row::<TopHalf>("half", scenario, &mfdk_time::Harness).unwrap_err();
        assert!(matches!(err, golden::Error::Determinism(_)), "{err}");
    }
    golden::row::<TopHalfInvalid>("half", VIDEO, &mfdk_time::Harness).unwrap();
    golden::row::<TopHalfSuspect>("half", VIDEO, &mfdk_time::Harness).unwrap();
}

// As in the lane, a second take in a tick finds what the first wrote.
#[test]
fn a_video_grain_written_in_two_takes_gives_the_row_of_one() {
    let row = golden::row::<TwoTakes>("takes", VIDEO, &mfdk_time::Harness).unwrap();
    let one = golden::row::<OneTake>("takes", VIDEO, &mfdk_time::Harness).unwrap();
    assert_eq!(row, one);
}
