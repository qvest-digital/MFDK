//! A device fault reaches the tick's outcome: the tick the stub device
//! fails is `Suspect` with the device's reason and writes nothing, and the
//! ticks around it write what the device computed.

use mfdk::Outcome;
use mfdk::test::Harness;
use mfdk_example_stubdev::{Cmd, OUT, StubDev};

#[test]
fn a_device_fault_makes_its_tick_suspect() {
    let mut h = Harness::<StubDev>::new();
    h.command_at(0, Cmd::FaultEvery { every: 5 });
    let run = h.run(0..10);
    for index in 0..10 {
        if index % 5 == 4 {
            assert_eq!(
                run.outcome(index),
                Some(Outcome::Suspect("stub device fault"))
            );
        } else {
            assert_eq!(run.outcome(index), Some(Outcome::Write), "tick {index}");
            assert_eq!(run.data(OUT, index)[..8], index.to_le_bytes());
        }
    }
}
