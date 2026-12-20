//! The C fixtures of `tests/fixture/fixture.c`, run through the offline
//! harness: event ports, the signal state, a suspect tick's reason and a
//! pull process that waits.

use std::sync::{Mutex, MutexGuard};

use mfdk::test::{Harness, Synth};
use mfdk::{Data, Envelope, Event, In, Out, Outcome};
use mfdk_c::bindings::{MFDK_ERR_DESCRIBE, mfdk_function};
use mfdk_c::function::CFn;

#[link(name = "mfdk_c_fixture", kind = "static")]
unsafe extern "C" {
    static fx_events: mfdk_function;
    static fx_wait: mfdk_function;
    static fx_wait_hard: mfdk_function;
    static fx_wait_old: mfdk_function;
}

/// One function is declared per process at a time: each test holds this
/// while it holds one.
static ONE: Mutex<()> = Mutex::new(());

/// The process's one function, released when the test ends, a failed one
/// too, so the next test can hold its own.
struct One {
    _lock: MutexGuard<'static, ()>,
}

impl Drop for One {
    fn drop(&mut self) {
        mfdk_c::release();
    }
}

fn one() -> One {
    One {
        _lock: ONE.lock().unwrap_or_else(|e| e.into_inner()),
    }
}

#[test]
fn events_signal_state_and_suspect_reach_the_c_function() {
    let _one = one();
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
}

#[test]
fn a_c_pull_process_that_waits_runs_its_ticks() {
    let _one = one();
    // SAFETY: the fixture's table is a static the C code initialises.
    mfdk_c::hold(unsafe { fx_wait }).expect("fx_wait declares");
    each_tick_writes_its_index();
}

// A table from before minor 6 ends where process_pull begins: the bytes
// past its struct_size are not read, so its ticks run process.
#[test]
fn a_table_sized_before_process_pull_runs_process() {
    let _one = one();
    // SAFETY: the fixture's table is a static the C code initialises,
    // with its struct_size bytes readable.
    let table = unsafe { mfdk_c::decl::read(&raw const fx_wait_old) }.unwrap();
    mfdk_c::hold(table).expect("fx_wait_old declares");
    each_tick_writes_its_index();
}

/// Runs the function held for ticks 0 to 3 and checks each wrote its
/// index.
fn each_tick_writes_its_index() {
    let run = Harness::<CFn>::new().run(0..4);
    for i in 0..4u64 {
        assert_eq!(run.outcome(i), Some(Outcome::Write), "tick {i}");
        let grain = run.data(Out::<Data>::new("out"), i);
        assert_eq!(grain[..8], i.to_le_bytes(), "tick {i}");
    }
}

#[test]
fn process_pull_on_a_hard_rt_domain_is_refused() {
    let _one = one();
    // SAFETY: the fixture's table is a static the C code initialises.
    let refused = mfdk_c::hold(unsafe { fx_wait_hard }).unwrap_err();
    assert_eq!(
        refused,
        (
            MFDK_ERR_DESCRIBE,
            "process_pull runs a soft-rt pull domain only".into()
        )
    );
}
