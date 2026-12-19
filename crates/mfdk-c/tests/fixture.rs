//! The C fixtures of `tests/fixture/fixture.c`, run through the offline
//! harness: event ports, the signal state and a suspect tick's reason.

use mfdk::test::{Harness, Synth};
use mfdk::{Data, Envelope, Event, In, Out, Outcome};
use mfdk_c::bindings::mfdk_function;
use mfdk_c::function::CFn;

#[link(name = "mfdk_c_fixture", kind = "static")]
unsafe extern "C" {
    static fx_events: mfdk_function;
}

#[test]
fn events_signal_state_and_suspect_reach_the_c_function() {
    // SAFETY: the fixture's table is a static the C code initialises.
    mfdk_c::hold(unsafe { fx_events }).expect("fx_events declares");
    let run = Harness::<CFn>::new()
        .input(In::<Event>::new("in"), Synth::IndexStamp)
        .run(0..10);
    for i in 0..10u64 {
        let want = if i % 5 == 3 {
            Outcome::Suspect("every fifth")
        } else {
            Outcome::Write
        };
        assert_eq!(run.outcome(i), Some(want), "tick {i}");
        let grain = run.data(Out::<Data>::new("out"), i);
        let events: Vec<&[u8]> = Envelope::read(grain).unwrap().events().collect();
        let mut first = i.to_le_bytes().to_vec();
        // The signal state counts the ticks, the first one 1.
        first.extend((i + 1).to_le_bytes());
        if i == 4 {
            // An output process wrote no event to carries an empty
            // envelope.
            assert!(events.is_empty());
        } else {
            assert_eq!(events, [&first[..], b"x"], "tick {i}");
        }
    }
    mfdk_c::release();
}
