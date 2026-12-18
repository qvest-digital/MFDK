//! The RT halves of the rings, the params feed with its input changes, the
//! hand-off slot, the donor's copy and the writer token make no allocation
//! and no free. Under
//! RealtimeSanitizer (`--cfg mfdk_rtsan`) the same code also makes no
//! blocking call, and an allocation aborts.

// Tests run off RT; clippy.toml is for the library.
#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::disallowed_types
)]

use std::hint::black_box;

use mfdk_describe::signal::restore;
use mfdk_describe::tick::InputState;
use mfdk_rt::donor::donor;
use mfdk_rt::fault::{Record, Stage};
use mfdk_rt::gate::{Counting, rt};
use mfdk_rt::handoff::{Answer, slot};
use mfdk_rt::params::{Change, Flow, Slot, feed};
use mfdk_rt::ring::ring;
use mfdk_rt::token::{Holder, Token};

#[global_allocator]
static ALLOC: Counting = Counting;

#[test]
fn a_ring_pushes_and_pops_without_allocating() {
    let (mut tx, mut rx) = ring::<Box<u32>>(4);
    let boxed = Box::new(7);
    let ((), n) = rt(|| {
        assert!(tx.push(boxed).is_ok());
        assert!(rx.pop().is_some_and(|b| {
            let ok = *b == 7;
            // Handed off, not freed here.
            std::mem::forget(b);
            ok
        }));
        assert!(rx.pop().is_none());
    });
    assert_eq!(n, 0);
}

// Taking params that replace earlier ones hands the earlier ones back on
// the return ring, and an input's change is copied out of its ring: the RT
// side frees nothing.
#[test]
fn taking_params_frees_nothing() {
    let (mut feeder, mut taker) = feed::<Vec<u8>>();
    for (from, len) in [(0, 8), (2, 16)] {
        let slot = Slot {
            from,
            params: Box::new(vec![0; len]),
        };
        assert!(feeder.push(slot, 0, 0).is_ok());
    }
    // A refused flow, with the black grain its definition renders: the
    // tick thread takes it without a copy.
    let absent = Change {
        from: 1,
        input: 0,
        state: InputState::Absent,
        flow: Some(Flow::Judged {
            digest: 1,
            black: vec![0; 8],
        }),
    };
    assert!(feeder.change(absent.clone()).is_ok());
    feeder.cover(3);
    let ((lens, changes), n) = rt(|| {
        let lens = [0, 1, 2].map(|k| taker.take(k).map(Vec::len));
        (lens, [0, 1, 2].map(|k| taker.change(k)))
    });
    assert_eq!(n, 0);
    assert_eq!(lens, [Some(8), Some(8), Some(16)]);
    assert_eq!(changes, [None, Some(absent), None]);
    feeder.reclaim();
}

// The tick thread asks for each tick's state: it keeps an offer for a
// later tick, takes the one for its own tick and hands back the state it
// replaces, and hands back an offer it passed. It frees nothing.
#[test]
fn handing_the_state_over_frees_nothing_on_the_tick_thread() {
    let (mut giver, mut taker) = slot::<Vec<u8>>();
    let mut live = Box::new(vec![0; 8]);
    giver.offer(2, Box::new(vec![2; 16]));
    let (taken, n) = rt(|| [0, 1, 2].map(|k| taker.take(k, &mut live)));
    assert_eq!(n, 0);
    assert_eq!(taken, [false, false, true]);
    assert_eq!(live.len(), 16);
    assert!(matches!(giver.answer(), Some(Answer::Taken(old)) if old.len() == 8));
    giver.offer(4, Box::new(vec![4; 32]));
    let (taken, n) = rt(|| taker.take(5, &mut live));
    assert_eq!(n, 0);
    assert!(!taken);
    assert!(matches!(giver.answer(), Some(Answer::Missed(o)) if o.at == 4));
}

/// The minor page faults the calling thread took so far.
fn minor_faults() -> i64 {
    // SAFETY: a zeroed rusage is valid, and getrusage only writes it.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `usage` is a valid out-pointer for the call.
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut usage) },
        0
    );
    usage.ru_minflt
}

// The tick thread copies a signal state into the donor's buffer of 8 MiB,
// filling it to its last byte; every page the buffer spans was written
// when it was made, which the allocator may place off a page boundary.
// No allocation, no free and no page fault, so the copy costs only its
// bytes.
#[test]
fn the_donors_copy_allocates_nothing_and_takes_no_page_fault() {
    // The list's length and capacity take 16 bytes of the core.
    let len = (8 << 20) - 16;
    let mut state: Vec<u8> = Vec::with_capacity(len);
    state.extend((0..len).map(|i| (i % 251) as u8));
    let (mut donor, mut copier) = donor(8 << 20);
    assert!(donor.request(40));
    let before = minor_faults();
    let ((early, copied), n) = rt(|| (copier.copy(0, 20, &state), copier.copy(1, 40, &state)));
    let faults = minor_faults() - before;
    assert_eq!(n, 0);
    assert_eq!(faults, 0, "the copy faulted pages in");
    assert!(!early && copied);
    let core = donor.copied().unwrap().unwrap();
    assert_eq!(core.bytes.len(), 8 << 20);
    let mut joiner: Vec<u8> = Vec::new();
    restore(&mut joiner, core.bytes).unwrap();
    assert!(joiner == state);
}

// The tick thread enters each call of `process` on its slot of the fault
// record, and leaves it when the call returns.
#[test]
fn entering_a_call_on_the_fault_record_does_not_allocate() {
    let dir = tempfile::tempdir().unwrap();
    let (record, _) = Record::open(&dir.path().join("fault")).unwrap();
    let mut armed = record.arm().unwrap();
    let applied = [[7; 16]; 3];
    let ((), n) = rt(|| drop(armed.enter(Stage::Process, 9, Some([1; 16]), &applied)));
    assert_eq!(n, 0);
}

#[test]
fn a_token_is_claimed_and_released_without_allocating() {
    let token = Token::new(5);
    let (held, n) = rt(|| {
        let held = token.claim(5, Holder::Step);
        token.release(5, Holder::Step);
        held && token.turn() == 6
    });
    assert!(held);
    assert_eq!(n, 0);
}

// The gate itself catches an allocation: counted here, and under
// RealtimeSanitizer an abort of a child process that names it.
#[test]
fn an_allocation_is_caught() {
    if std::env::var_os("MFDK_GATE_CHILD").is_some() {
        rt(|| drop(black_box(vec![1u8; 64])));
        return;
    }
    if cfg!(mfdk_rtsan) {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "an_allocation_is_caught", "--nocapture"])
            .env("MFDK_GATE_CHILD", "1")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{err}");
        assert!(err.contains("RealtimeSanitizer"), "{err}");
    } else {
        let ((), n) = rt(|| drop(black_box(vec![1u8; 64])));
        assert_eq!(n, 2);
    }
}
