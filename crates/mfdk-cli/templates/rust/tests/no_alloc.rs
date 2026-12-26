//! The RT gates of `process`, which `mfdk check` runs: it allocates and
//! frees nothing, and under RealtimeSanitizer makes no blocking call.
//! `soak`, which `mfdk check` runs optimised, times it per tick.

use std::time::Instant;

use mfdk::gate::{Counting, rt};
use mfdk::{
    Envelope, EnvelopeWriter, InputState, Inputs, Outcome, Outputs, Read, Samples, SamplesMut,
    Signal, Source, Tick,
};

use {{crate}}::{Counter, State};

#[global_allocator]
static ALLOC: Counting = Counting;

/// The counter has no input. A function that gets one is fed content here:
/// with `Read::Missing` the gates would pass without running its reads.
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
struct Grain([u8; 8]);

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

/// The tick of `block` starting at `index`.
fn tick(signal: &mut Signal<Counter>, grain: &mut Grain, index: u64, block: u64) -> Outcome {
    let params = State { offset: 7 };
    let mut t = Tick::new(index..index + block, 0, &NoInputs, grain);
    signal.process(&mut t, &params)
}

#[test]
fn process_allocates_nothing() {
    let mut signal = Signal::<Counter>::default();
    let mut grain = Grain([0; 8]);
    for index in [0, 1, 1 << 40] {
        let (outcome, n) = rt(|| tick(&mut signal, &mut grain, index, 1));
        assert_eq!(outcome, Outcome::Write);
        assert_eq!(n, 0, "allocations and frees at index {index}");
    }
}

/// Writes to `MFDK_SOAK`, for each block of `MFDK_SOAK_BLOCKS`, a line of
/// the block and the nanoseconds each tick's `process` took.
#[test]
#[ignore = "mfdk check runs it optimised"]
fn soak() {
    const TICKS: u64 = 100_000;
    let path = std::env::var("MFDK_SOAK").expect("MFDK_SOAK names the file to write");
    let blocks = std::env::var("MFDK_SOAK_BLOCKS").expect("MFDK_SOAK_BLOCKS lists the blocks");
    let mut signal = Signal::<Counter>::default();
    let mut grain = Grain([0; 8]);
    let mut out = String::new();
    for block in blocks.split(',') {
        let block: u64 = block.parse().expect("a block");
        let mut ns = Vec::with_capacity(TICKS as usize);
        for i in 0..TICKS {
            let start = Instant::now();
            tick(&mut signal, &mut grain, i * block, block);
            ns.push(start.elapsed().as_nanos());
        }
        let ns: Vec<String> = ns.iter().map(u128::to_string).collect();
        out += &format!("{block} {}\n", ns.join(" "));
    }
    std::fs::write(path, out).expect("the soak's samples written");
}
