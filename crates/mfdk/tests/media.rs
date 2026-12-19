//! The harness on audio and video ports: synthesised inputs, outputs laid
//! out by their geometry, and the rows they give.

use mfdk::test::{Harness, Synth};
use mfdk::{
    ApplyCtx, Audio, Caps, Component, Describe, Domain, EntryPoints, Exec, Expr, Function,
    Geometry, In, Out, Outcome, Profile, Rate, Read, Reject, Tick, Video,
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
            let [out, _] = half.channel(c);
            let [mic, _] = mic.channel(c);
            for (o, i) in out.chunks_mut(4).zip(mic.chunks(4)) {
                let v = f32::from_le_bytes(i.try_into().unwrap()) / 2.0;
                o.copy_from_slice(&v.to_le_bytes());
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
