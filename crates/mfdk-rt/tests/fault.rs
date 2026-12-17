//! A fault that kills the process with a signal is recorded by the
//! handler, from the slot of the thread the signal arrived on. Each case
//! runs itself again as a child process, which dies.

// Tests run off RT; clippy.toml is for the library.
#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::disallowed_types
)]

use std::hint::black_box;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::{mem, ptr};

use mfdk_rt::fault::{Call, Cause, Record, Recorded, Stage, install};

const CHILD: &str = "MFDK_FAULT_CHILD";

/// The call each child enters on the thread that faults.
fn call() -> Call {
    Call {
        stage: Stage::Process,
        tick: 90,
        last: Some([1; 16]),
        applied: vec![[2; 16]],
        count: 1,
    }
}

/// In a child process: installs the handler for the record at the path
/// `CHILD` names, enters another call on another thread, and runs
/// `fault`, which dies. Returns false in the parent.
fn child(fault: impl FnOnce(&'static Record)) -> bool {
    let Some(path) = std::env::var_os(CHILD) else {
        return false;
    };
    // No core file: the child dies on purpose.
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `none` is a valid rlimit.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) }, 0);
    let (record, _) = Record::open(Path::new(&path)).unwrap();
    let record: &'static Record = Box::leak(Box::new(record));
    install(record).unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut other = record.arm().unwrap();
        let _in_call = other.enter(Stage::Derive, 5, None, &[]);
        tx.send(()).unwrap();
        loop {
            std::thread::park();
        }
    });
    rx.recv().unwrap();
    fault(record);
    unreachable!("the fault kills the process");
}

/// Arms the calling thread and runs `then` inside [`call`].
fn in_call(record: &'static Record, then: impl FnOnce()) {
    let call = call();
    let mut armed = record.arm().unwrap();
    let in_call = armed.enter(call.stage, call.tick, call.last, &call.applied);
    then();
    drop(in_call);
}

/// What a child left behind: the signal it died of, the fault its record
/// holds, and its stderr.
struct Died {
    signal: Option<i32>,
    fault: Option<Recorded>,
    stderr: String,
}

/// Runs case `name` as a child, on a record `before` wrote first.
fn parent_after(name: &str, before: impl FnOnce(&Path)) -> Died {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fault");
    before(&path);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, &path)
        .output()
        .unwrap();
    let (_, fault) = Record::open(&path).unwrap();
    Died {
        signal: out.status.signal(),
        fault,
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn parent(name: &str) -> Died {
    parent_after(name, |_| {})
}

fn in_the_call(cause: Cause) -> Option<Recorded> {
    Some(Recorded {
        cause,
        call: Some(call()),
    })
}

#[test]
fn an_abort_records_the_aborting_threads_call() {
    if child(|r| in_call(r, || std::process::abort())) {
        return;
    }
    let died = parent("an_abort_records_the_aborting_threads_call");
    assert_eq!(died.signal, Some(libc::SIGABRT));
    assert_eq!(died.fault, in_the_call(Cause::Signal(libc::SIGABRT)));
}

// A SIGSEGV that no access raised is no stack overflow, wherever the
// address field points.
#[test]
fn a_segfault_records_the_faulting_threads_call() {
    if child(|r| {
        // SAFETY: raise sends the signal to this thread.
        in_call(r, || unsafe {
            libc::raise(libc::SIGSEGV);
        })
    }) {
        return;
    }
    let died = parent("a_segfault_records_the_faulting_threads_call");
    assert_eq!(died.signal, Some(libc::SIGSEGV));
    assert_eq!(died.fault, in_the_call(Cause::Signal(libc::SIGSEGV)));
    assert!(!died.stderr.contains("stack overflow"), "{}", died.stderr);
}

// After the call returns, the thread runs the runtime's own code: a fault
// there is not the call's, and must not halt a restart at its tick.
#[test]
fn a_signal_after_the_call_returned_records_no_call() {
    if child(|r| {
        let call = call();
        let mut armed = r.arm().unwrap();
        drop(armed.enter(call.stage, call.tick, call.last, &call.applied));
        std::process::abort();
    }) {
        return;
    }
    let died = parent("a_signal_after_the_call_returned_records_no_call");
    assert_eq!(died.signal, Some(libc::SIGABRT));
    let fault = died.fault.unwrap();
    assert_eq!(
        fault,
        Recorded {
            cause: Cause::Signal(libc::SIGABRT),
            call: None
        }
    );
    assert_eq!(fault.halts(call().last), None);
}

// A thread that holds no slot runs no function code the record speaks
// for: its fault leaves the record as it was, and writes no other
// thread's call.
#[test]
fn a_signal_on_a_thread_without_a_slot_leaves_the_record() {
    if child(|_| std::process::abort()) {
        return;
    }
    let died = parent_after(
        "a_signal_on_a_thread_without_a_slot_leaves_the_record",
        |path| {
            let (record, _) = Record::open(path).unwrap();
            let mut armed = record.arm().unwrap();
            armed.enter(Stage::Reduce, 3, None, &[]).write().unwrap();
        },
    );
    assert_eq!(died.signal, Some(libc::SIGABRT));
    let call = died.fault.unwrap().call.unwrap();
    assert_eq!((call.stage, call.tick), (Stage::Reduce, 3));
}

fn deep(n: u64) -> u64 {
    let frame = black_box([n; 64]);
    if black_box(n) == u64::MAX {
        return frame[0];
    }
    deep(n + 1).wrapping_add(frame[1])
}

fn overflowed(died: &Died) {
    assert_eq!(died.signal, Some(libc::SIGSEGV));
    assert_eq!(died.fault, in_the_call(Cause::StackOverflow));
    assert!(
        died.stderr.contains("mfdk: stack overflow in process"),
        "{}",
        died.stderr
    );
}

// The guard page's fault arrives on a stack with no room left: the
// handler runs on the thread's alternate signal stack.
#[test]
fn a_stack_overflow_records_the_overflowing_threads_call() {
    if child(|r| {
        let overflow = std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn(move || {
                in_call(r, || {
                    black_box(deep(0));
                })
            })
            .unwrap();
        let _ = overflow.join();
    }) {
        return;
    }
    overflowed(&parent(
        "a_stack_overflow_records_the_overflowing_threads_call",
    ));
}

extern "C" fn overflow_off_std(record: *mut libc::c_void) -> *mut libc::c_void {
    // SAFETY: the creator passes a `&'static Record`.
    let record: &'static Record = unsafe { &*record.cast::<Record>() };
    // SAFETY: a zeroed stack_t is valid.
    let mut now: libc::stack_t = unsafe { mem::zeroed() };
    // SAFETY: sigaltstack only writes the thread's current stack to `now`.
    assert_eq!(unsafe { libc::sigaltstack(ptr::null(), &mut now) }, 0);
    assert_ne!(now.ss_flags & libc::SS_DISABLE, 0, "an alternate stack");
    in_call(record, || {
        black_box(deep(0));
    });
    ptr::null_mut()
}

// std gives an alternate signal stack only to the threads it spawns, and
// only in a Rust main: a function hosted from C, or any thread made
// without std, has none until arming sets one up.
#[test]
fn a_stack_overflow_on_a_thread_std_did_not_make_is_recorded() {
    if child(|r| {
        // SAFETY: `attr` is initialised before use and outlives the
        // create; the thread gets a `&'static Record` and is joined.
        unsafe {
            let mut attr: libc::pthread_attr_t = mem::zeroed();
            assert_eq!(libc::pthread_attr_init(&mut attr), 0);
            assert_eq!(libc::pthread_attr_setstacksize(&mut attr, 256 << 10), 0);
            let mut thread: libc::pthread_t = 0;
            let arg = ptr::from_ref(r).cast_mut().cast();
            assert_eq!(
                libc::pthread_create(&mut thread, &attr, overflow_off_std, arg),
                0
            );
            libc::pthread_join(thread, ptr::null_mut());
        }
    }) {
        return;
    }
    overflowed(&parent(
        "a_stack_overflow_on_a_thread_std_did_not_make_is_recorded",
    ));
}
