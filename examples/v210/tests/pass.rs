//! The pass-through in the harness: each grain copied at the frame of its
//! input, and no grain without one.

use mfdk::test::{Harness, Synth};
use mfdk::{
    Component, Envelope, EnvelopeWriter, InputState, Inputs, Outcome, Outputs, Read, Samples,
    SamplesMut, Source, Tick,
};
use mfdk_example_v210::{CLEAN, Pass, SRC, State};

/// The bytes of a v210 line 1920 pixels wide.
const STRIDE: usize = 1920usize.div_ceil(48) * 128;

// The output takes the input's 1920x1080 frame, and every line of every
// grain is the input's: index-stamp's lines differ by grain and by line.
#[test]
fn each_grain_passes_as_it_is_at_the_frame_of_its_input() {
    let run = Harness::<Pass>::new()
        .input(SRC, Synth::IndexStamp)
        .run(0..3);
    for k in 0..3u64 {
        let grain = run.video(CLEAN, k);
        assert_eq!(grain.len(), STRIDE * 1080);
        for (l, line) in grain.as_chunks::<STRIDE>().0.iter().enumerate() {
            let v = ((k + l as u64) % 1024) as u32;
            let word = (v | v << 10 | v << 20).to_le_bytes();
            assert!(
                line.as_chunks::<4>().0.iter().all(|w| *w == word),
                "grain {k} line {l}"
            );
        }
    }
}

// An input that reads nothing gives no grain: the tick is invalid.
#[test]
fn a_missing_input_makes_the_tick_invalid() {
    let run = Harness::<Pass>::new().run(0..1);
    assert_eq!(run.outcome(0), Some(Outcome::Invalid));
}

/// A host whose input reads as an empty fill grain, as a black fill with
/// nothing to render does, and whose output is a frame of `0xff`.
struct EmptyFill(Vec<u8>);

impl Inputs for EmptyFill {
    fn grain(&self, _: &str) -> Read<&[u8]> {
        Read::Filled(&[])
    }

    fn samples(&self, _: &str) -> Read<&dyn Samples> {
        Read::Missing
    }

    fn events(&self, _: &str) -> Read<Envelope<'_>> {
        Read::Missing
    }

    fn state(&self, _: &str) -> InputState {
        InputState::Live
    }

    fn source(&self, _: &str) -> Option<Source<'_>> {
        None
    }
}

impl Outputs for EmptyFill {
    fn grain(&mut self, _: &str) -> &mut [u8] {
        &mut self.0
    }

    fn samples(&mut self, _: &str) -> &mut dyn SamplesMut {
        unimplemented!("no audio output")
    }

    fn events(&mut self, _: &str) -> EnvelopeWriter<'_> {
        unimplemented!("no event output")
    }

    fn grains<'s>(&'s mut self, _: &[&str], _: &mut [&'s mut [u8]]) {}
}

// The runtime lends an empty fill grain when it has nothing to render;
// the harness always renders one. The tick is invalid, with no panic and
// nothing written.
#[test]
fn an_empty_fill_makes_the_tick_invalid() {
    let inputs = EmptyFill(Vec::new());
    let mut outputs = EmptyFill(vec![0xff; STRIDE * 1080]);
    let mut tick = Tick::new(0..1, 0, &inputs, &mut outputs);
    assert_eq!(Pass.process(&mut tick, &State {}), Outcome::Invalid);
    assert!(outputs.0.iter().all(|b| *b == 0xff));
}
