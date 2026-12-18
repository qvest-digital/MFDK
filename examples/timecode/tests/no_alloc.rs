//! The generator's `process`, its RT entry point, makes no allocation and
//! no free in either mode. Under RealtimeSanitizer (`--cfg mfdk_rtsan`) it
//! also makes no blocking call.

use mfdk::{
    Envelope, EnvelopeWriter, InputState, Inputs, Outcome, Outputs, Read, Samples, SamplesMut,
    Signal, Source, Tick,
};
use mfdk_example_timecode::{Config, Params, State, TcGen};
use mfdk_rt::gate::{Counting, rt};

#[global_allocator]
static ALLOC: Counting = Counting;

struct NoInputs;

impl Inputs for NoInputs {
    fn grain(&self, _: &str) -> Read<&[u8]> {
        Read::Missing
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

struct Grain([u8; 64]);

impl Outputs for Grain {
    fn grain(&mut self, _: &str) -> &mut [u8] {
        &mut self.0
    }
    fn samples(&mut self, _: &str) -> &mut dyn SamplesMut {
        unreachable!("no audio output")
    }
    fn events(&mut self, _: &str) -> EnvelopeWriter<'_> {
        unreachable!("no event output")
    }
    fn grains<'s>(&'s mut self, _: &[&str], _: &mut [&'s mut [u8]]) {
        unreachable!("one output")
    }
}

#[test]
fn process_allocates_nothing() {
    let config = Config {
        grain_rate: mfdk::Rational {
            numerator: 50,
            denominator: 1,
        },
        drop_frame: false,
        tai_utc_s: 37,
        utc_offset_s: 0,
    };
    let mut signal = Signal::<TcGen>::default();
    let mut grain = Grain([0; 64]);
    for mode in [0, 1] {
        let params = Params {
            state: State {
                mode,
                ..State::default()
            },
            config: config.clone(),
        };
        for index in [0, 1, 4_319_999, 4_320_000] {
            let (outcome, n) = rt(|| {
                let mut t = Tick::new(
                    index..index + 1,
                    1_798_761_600_000_000_000,
                    &NoInputs,
                    &mut grain,
                );
                signal.process(&mut t, &params)
            });
            assert_eq!(outcome, Outcome::Write);
            assert_eq!(n, 0, "mode {mode} index {index}");
        }
    }
}
