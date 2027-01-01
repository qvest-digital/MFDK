//! `process` allocates and frees nothing, and each grain follows from its
//! index alone.

use mfdk::gate::{Counting, rt};
use mfdk::{
    Envelope, EnvelopeWriter, InputState, Inputs, Outcome, Outputs, Rational, Read, Samples,
    SamplesMut, Signal, Source, Tick,
};

use {{crate}}::{Config, Generator};

#[global_allocator]
static ALLOC: Counting = Counting;

/// Without an input nothing reads this.
struct NoInputs;

impl Inputs for NoInputs {
    fn grain(&self, _: &str) -> Read<&[u8]> {
        unreachable!("no input")
    }
    fn samples(&self, _: &str) -> Read<&dyn Samples> {
        unreachable!("no input")
    }
    fn events(&self, _: &str) -> Read<Envelope<'_>> {
        unreachable!("no input")
    }
    fn state(&self, _: &str) -> InputState {
        unreachable!("no input")
    }
    fn source(&self, _: &str) -> Option<Source<'_>> {
        unreachable!("no input")
    }
}

/// The count output's grain.
struct Grain([u8; compute::GRAIN_BYTES]);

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
    let params = Config {
        grain_rate: Rational::new(50, 1),
    };
    let mut signal = Signal::<Generator>::default();
    let mut grain = Grain([0; compute::GRAIN_BYTES]);
    for index in [1 << 40, 0, 1] {
        let (outcome, n) = rt(|| {
            let mut t = Tick::new(index..index + 1, 0, &NoInputs, &mut grain);
            signal.process(&mut t, &params)
        });
        assert_eq!(outcome, Outcome::Write);
        assert_eq!(n, 0, "allocations and frees at index {index}");
        assert_eq!(grain.0, index.to_le_bytes());
    }
}
