//! A replica that a fatal signal in `process` killed restarts halted at
//! the faulted tick while its state is the one the fault was raised on,
//! so it does not fault again; restored from a snapshot past that tick,
//! it restarts unhalted, faults once more and halts on that fault. One
//! that a fatal signal in `reduce` or `derive` killed restarts halted on
//! that call's command and tick, and does not fault again either.
//!
//! Each run is a child process: it restores the snapshot in its
//! directory, halts on the fault record there if it holds one, and runs
//! the reducer and the tick thread's catch from the tick after the
//! snapshot, all entered on one slot of the record, until a call dies of
//! a signal or tick 12.

mod common;

use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use common::function::{Cmd, Config, Counter, commands, commit, enable, timeline};
use mfdk_describe::describe::Domain;
use mfdk_describe::tick::Outcome;
use mfdk_replica::state::State;
use mfdk_rt::fault::Cause;
use mfdk_rt::fault::{Call, Record, Recorded, Stage, install};
use mfdk_rt::halt::HaltView;
use mfdk_rt::params::{PENDING, Take, feed};
use mfdk_rt::ring::ring;
use mfdk_rt::schedule::{Profile, Schedule, Timing};
use mfdk_runtime::catch::Catch;
use mfdk_runtime::reducer::{Reducer, Reduction};
use mfdk_time::{Harness, IndexMath, Rate};

const CHILD: &str = "MFDK_RESTART_CHILD";
const CONFIG: Config = Config { level: 0 };
/// The params `process` dies on.
const FAULTS_ON: u64 = 6;

fn rate() -> Rate {
    Rate::new(50, 1).unwrap()
}

/// The start of tick `k`.
fn t(k: u64) -> u64 {
    Harness.time_of(rate(), k)
}

/// A timeline that set the value to 1 at tick 2, adds 1 at tick 4, sets
/// [`FAULTS_ON`] at tick 5 and adds 1 at tick 9, reduced through tick
/// `through`, as a snapshot. The commands are ids 1 to 4.
fn snapshot(through: u64) -> Vec<u8> {
    snapshot_with(through, Cmd::Set { to: 6 })
}

/// As [`snapshot`], with `at5` the command at tick 5.
fn snapshot_with(through: u64, at5: Cmd) -> Vec<u8> {
    let mut c = timeline();
    commit(&mut c, 1, &enable());
    let cmds = [
        (Cmd::Set { to: 1 }, t(2)),
        (Cmd::Add { by: 1 }, t(4)),
        (at5, t(5)),
        (Cmd::Add { by: 1 }, t(9)),
    ];
    commit(&mut c, 2, &commands(0, 1, &cmds));
    let c = Mutex::new(c);
    let (feeder, _taker) = feed::<u64>();
    let at = (1 << 20, Domain::new("tick"), rate(), 1);
    let (told, _) = ring(1);
    let mut r =
        Reducer::<Counter>::new(&c.lock().unwrap(), &CONFIG, at, &Harness, (feeder, told)).unwrap();
    for k in 0..=through {
        r.step(&c, k, t(k), |_| false, None).unwrap();
    }
    c.into_inner().unwrap().encode()
}

/// In a child process: the run this file's header describes. Returns
/// false in the parent.
fn child() -> bool {
    let Some(dir) = std::env::var_os(CHILD) else {
        return false;
    };
    let dir = Path::new(&dir);
    // No core file: the child may die on purpose.
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `none` is a valid rlimit.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) }, 0);
    // A stuck child dies of SIGALRM instead of hanging the case.
    // SAFETY: alarm only schedules the signal.
    unsafe { libc::alarm(60) };
    let (record, recorded) = Record::open(&dir.join("fault")).unwrap();
    let record: &'static Record = Box::leak(Box::new(record));
    install(record).unwrap();
    let mut c = timeline();
    c.decode(&std::fs::read(dir.join("snapshot")).unwrap())
        .unwrap();
    let first = (0..).find(|k| t(*k) > c.product().0).unwrap();
    let c = Mutex::new(c);
    let (feeder, mut taker) = feed::<u64>();
    let (told, applied) = ring(PENDING);
    let at = (1 << 20, Domain::new("tick"), rate(), 1);
    let timing = Timing {
        margin: 0,
        hold: 0,
        window: 0,
        compute: 0,
        jitter: 0,
    };
    let schedule = Schedule::new(Harness, rate(), 1, 1, false, Profile::Singleton, timing).unwrap();
    let (mut r, first) = Reducer::<Counter>::start(
        (&c.lock().unwrap(), record, recorded.as_ref()),
        &CONFIG,
        at,
        &Harness,
        (feeder, told),
        (&schedule, 0),
        || t(first + 1),
    )
    .unwrap();
    let (faults, _) = ring(4);
    let (skips, _) = ring(64);
    let view = Arc::new(HaltView::default());
    let mut catch = Catch::new(record, view, (faults, skips), applied);
    let mut armed = catch.arm().unwrap();
    if let Some(fault) = &recorded {
        r.restart(&c, fault, |_| false, Some(&mut armed)).unwrap();
    }
    if recorded
        .as_ref()
        .and_then(|f| f.call.as_ref())
        .is_some_and(|call| call.stage == Stage::Derive && call.count == 0)
    {
        assert!(c.lock().unwrap().halts(t(first)));
    }
    for k in first..12 {
        r.step(&c, k, t(k), |_| false, Some(&mut armed)).unwrap();
        assert!(r.push(k, t(k), t(k)));
        if let Take::Params(&p) = taker.take(k) {
            catch.call(&mut armed, t(k), || {
                if p == FAULTS_ON {
                    // SAFETY: raise only sends the signal; the handler
                    // records the call and the default action ends the
                    // process.
                    unsafe { libc::raise(libc::SIGSEGV) };
                }
                Outcome::Write
            });
        }
    }
    std::process::exit(0);
}

/// How a run of case `name` on `snapshot` in `dir` ended: the signal it
/// died of, and the fault the record then holds.
fn restart(name: &str, dir: &Path, snapshot: &[u8]) -> (Option<i32>, Option<Recorded>) {
    std::fs::write(dir.join("snapshot"), snapshot).unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, dir)
        .output()
        .unwrap();
    let ended = out.status.signal();
    if ended.is_none() {
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    (ended, Record::open(&dir.join("fault")).unwrap().1)
}

/// A fault in `process` at tick `tick`, after command `last`, in a tick
/// that applied `applied`.
fn fault(tick: u64, last: u8, applied: &[u8]) -> Option<Recorded> {
    fault_in(Stage::Process, libc::SIGSEGV, (tick, last, applied))
}

/// A fault in `stage` of the signal `signal`, at tick `tick`, after
/// command `last`, in a call that applied `applied`.
fn fault_in(
    stage: Stage,
    signal: i32,
    (tick, last, applied): (u64, u8, &[u8]),
) -> Option<Recorded> {
    Some(Recorded {
        cause: Cause::Signal(signal),
        call: Some(Call {
            stage,
            tick: t(tick),
            last: Some([last; 16]),
            applied: applied.iter().map(|id| [*id; 16]).collect(),
            count: applied.len() as u32,
            replay: false,
        }),
    })
}

// Commands apply between the snapshot at tick 3 and the fault at tick 5:
// the restart reduces the state through them to the boundary before tick
// 5, finds the command the record names as applied last, and halts at
// tick 5, so it runs `process` again only from tick 9, where the next
// command applies.
#[test]
fn a_restart_halts_at_the_fault_of_its_state_and_does_not_fault_again() {
    if child() {
        return;
    }
    let name = "a_restart_halts_at_the_fault_of_its_state_and_does_not_fault_again";
    let dir = tempfile::tempdir().unwrap();
    let before = snapshot(3);
    let died = restart(name, dir.path(), &before);
    assert_eq!(died, (Some(libc::SIGSEGV), fault(5, 2, &[3])));
    let restarted = restart(name, dir.path(), &before);
    assert_eq!(restarted, (None, fault(5, 2, &[3])));
}

// A snapshot past the faulted tick holds the command the fault fell on
// applied, and cannot be reduced back to the boundary before it: the
// restart runs unhalted and faults once more, at its first tick. That
// fault falls on the restored state, so the next restart halts on it.
#[test]
fn a_restart_from_a_snapshot_past_the_fault_faults_once_more_then_halts() {
    if child() {
        return;
    }
    let name = "a_restart_from_a_snapshot_past_the_fault_faults_once_more_then_halts";
    let dir = tempfile::tempdir().unwrap();
    let died = restart(name, dir.path(), &snapshot(3));
    assert_eq!(died, (Some(libc::SIGSEGV), fault(5, 2, &[3])));
    let past = snapshot(7);
    let again = restart(name, dir.path(), &past);
    assert_eq!(again, (Some(libc::SIGSEGV), fault(8, 3, &[])));
    let restarted = restart(name, dir.path(), &past);
    assert_eq!(restarted, (None, fault(8, 3, &[])));
}

// `reduce` aborts the process on the command at tick 5, which the record
// names: the restart reduces up to the boundary before it, holds the
// command back and halts there, so it runs on to tick 12, where the
// command at tick 9 has applied.
#[test]
fn a_restart_holds_back_the_command_reduce_died_on() {
    if child() {
        return;
    }
    let name = "a_restart_holds_back_the_command_reduce_died_on";
    let dir = tempfile::tempdir().unwrap();
    let before = snapshot_with(3, Cmd::Park { at: 5 });
    let reduce = fault_in(Stage::Reduce, libc::SIGABRT, (5, 2, &[3]));
    let died = restart(name, dir.path(), &before);
    assert_eq!(died, (Some(libc::SIGABRT), reduce.clone()));
    let restarted = restart(name, dir.path(), &before);
    assert_eq!(restarted, (None, reduce));
}

// `derive` aborts the process on the state the command at tick 5 left:
// the record names the tick and its command, and the restart halts at
// that tick without deriving there, so it runs on to tick 12.
#[test]
fn a_restart_halts_at_the_tick_derive_died_at() {
    if child() {
        return;
    }
    let name = "a_restart_halts_at_the_tick_derive_died_at";
    let dir = tempfile::tempdir().unwrap();
    let before = snapshot_with(3, Cmd::Park { at: 6 });
    let derive = fault_in(Stage::Derive, libc::SIGABRT, (5, 2, &[3]));
    let died = restart(name, dir.path(), &before);
    assert_eq!(died, (Some(libc::SIGABRT), derive.clone()));
    let restarted = restart(name, dir.path(), &before);
    assert_eq!(restarted, (None, derive));
}

// A new derive can crash on a state an earlier version saved. Build
// the snapshot without deriving, then start twice on that same state.
#[test]
fn a_restart_halts_on_a_crash_deriving_the_loaded_state() {
    if child() {
        return;
    }
    let name = "a_restart_halts_on_a_crash_deriving_the_loaded_state";
    let dir = tempfile::tempdir().unwrap();
    let mut c = timeline();
    commit(&mut c, 1, &enable());
    commit(&mut c, 2, &commands(0, 1, &[(Cmd::Park { at: 6 }, t(2))]));
    let at = (1 << 20, Domain::new("tick"), rate(), 1);
    let mut reduction = Reduction::<Counter>::new(&CONFIG, at, &Harness);
    let due = c.take(t(2), |_| false);
    c.record(reduction.reduce(&due, None)).unwrap();
    let snapshot = c.encode();
    let fault = fault_in(Stage::Derive, libc::SIGABRT, (2, 1, &[]));
    assert_eq!(
        restart(name, dir.path(), &snapshot),
        (Some(libc::SIGABRT), fault.clone())
    );
    assert_eq!(restart(name, dir.path(), &snapshot), (None, fault));
}
