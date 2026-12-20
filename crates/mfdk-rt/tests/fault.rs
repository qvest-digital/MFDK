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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{OnceLock, mpsc};
use std::{mem, ptr};

use mfdk_rt::fault::{Call, Cause, Record, Recorded, Stage, install};
use mfdk_rt::setup::{self, Thread};

const CHILD: &str = "MFDK_FAULT_CHILD";

/// The call each child enters on the thread that faults.
fn call() -> Call {
    Call {
        stage: Stage::Process,
        tick: 90,
        last: Some([1; 16]),
        applied: vec![[2; 16]],
        count: 1,
        replay: false,
    }
}

/// In a child process: installs the handler for the record at the path
/// `CHILD` names, enters another call on another thread, and runs
/// `fault`, which dies. Returns false in the parent.
fn child(fault: impl FnOnce(&'static Record)) -> bool {
    child_after(|| {}, fault)
}

/// [`child`], with `before` run before the handler is installed.
fn child_after(before: impl FnOnce(), fault: impl FnOnce(&'static Record)) -> bool {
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
    // A child whose handler calls itself without end dies of SIGALRM
    // instead of hanging the case.
    // SAFETY: alarm only schedules the signal.
    unsafe { libc::alarm(60) };
    let (record, _) = Record::open(Path::new(&path)).unwrap();
    let record: &'static Record = Box::leak(Box::new(record));
    before();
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
    code: Option<i32>,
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
        code: out.status.code(),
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

// A SIGSEGV that no access raised is a signal like any other.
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

// An operator's kill can land on a thread running the function's code.
// It is no fault of the call there, so it must not halt a restart at the
// call's tick: the record stays empty, and the signal kills.
#[test]
fn a_signal_another_process_sent_records_nothing() {
    if child(|r| {
        in_call(r, || {
            // SAFETY: getpid and gettid cannot fail. The forked process
            // calls only async-signal-safe functions, then exits.
            unsafe {
                let (pid, tid) = (libc::getpid(), libc::gettid());
                match libc::fork() {
                    0 => {
                        libc::syscall(libc::SYS_tgkill, pid, tid, libc::SIGSEGV);
                        libc::_exit(0);
                    }
                    -1 => panic!("fork failed"),
                    _ => loop {
                        libc::pause();
                    },
                }
            }
        })
    }) {
        return;
    }
    let died = parent("a_signal_another_process_sent_records_nothing");
    assert_eq!(died.signal, Some(libc::SIGSEGV));
    assert_eq!(died.fault, None);
}

// A thread that runs the function's code takes its set-up first, which
// blocks the asynchronous signals. The kernel forces a hardware fault the
// thread blocks to its default action, past the handler; one the set-up
// leaves unblocked is recorded.
#[test]
fn a_hardware_fault_on_a_set_up_thread_records_its_call() {
    if child(|r| {
        let thread = Thread {
            denormal: true,
            cpu: None,
            priority: None,
        };
        setup::thread(&thread, &mut setup::Report::default());
        // SAFETY: an anonymous mapping no access may touch, its result
        // checked; the read faults.
        in_call(r, || unsafe {
            let page = libc::mmap(
                ptr::null_mut(),
                4096,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            assert_ne!(page, libc::MAP_FAILED);
            black_box(page.cast::<u8>().read_volatile());
        })
    }) {
        return;
    }
    let died = parent("a_hardware_fault_on_a_set_up_thread_records_its_call");
    assert_eq!(died.signal, Some(libc::SIGSEGV));
    assert_eq!(died.fault, in_the_call(Cause::Signal(libc::SIGSEGV)));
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

/// An address in the guard page below the calling thread's stack.
fn guard_address() -> usize {
    // SAFETY: pthread_getattr_np initialises `attr`, which is destroyed
    // after the read; each call writes only its out-parameters.
    unsafe {
        let mut attr: libc::pthread_attr_t = mem::zeroed();
        assert_eq!(libc::pthread_getattr_np(libc::pthread_self(), &mut attr), 0);
        let (mut low, mut size) = (ptr::null_mut(), 0);
        assert_eq!(libc::pthread_attr_getstack(&attr, &mut low, &mut size), 0);
        libc::pthread_attr_destroy(&mut attr);
        low.addr() - 1
    }
}

/// Queues SIGSEGV with `code` to the calling thread as a process would,
/// with `addr` in the field the kernel fills for an access.
fn queue_segv_at(code: libc::c_int, addr: usize) {
    // The fields a SIGSEGV's siginfo_t starts with.
    #[repr(C)]
    struct Fault {
        signo: libc::c_int,
        errno: libc::c_int,
        code: libc::c_int,
        addr: *mut libc::c_void,
    }
    // SAFETY: a zeroed siginfo_t is valid, `Fault` is a prefix of it, and
    // the syscall reads the whole of it and queues the signal to this
    // thread.
    unsafe {
        let mut info: libc::siginfo_t = mem::zeroed();
        let fault = ptr::from_mut(&mut info).cast::<Fault>();
        (*fault).signo = libc::SIGSEGV;
        (*fault).code = code;
        (*fault).addr = ptr::without_provenance_mut(addr);
        libc::syscall(
            libc::SYS_rt_tgsigqueueinfo,
            libc::getpid(),
            libc::gettid(),
            libc::SIGSEGV,
            &info,
        );
    }
}

// Only a SIGSEGV the kernel raised for an access is a stack overflow: one
// a process queued carries an address of its choosing, here one in the
// guard page. The code is SI_ASYNCIO, as glibc's AIO queues to its own
// process. Its pid, which here holds part of the address, names the
// process that started the I/O and is not compared, so the signal is
// recorded.
#[test]
fn a_queued_sigsegv_at_a_guard_address_is_no_stack_overflow() {
    if child(|r| in_call(r, || queue_segv_at(libc::SI_ASYNCIO, guard_address()))) {
        return;
    }
    let died = parent("a_queued_sigsegv_at_a_guard_address_is_no_stack_overflow");
    assert_eq!(died.signal, Some(libc::SIGSEGV));
    assert_eq!(died.fault, in_the_call(Cause::Signal(libc::SIGSEGV)));
    assert!(!died.stderr.contains("stack overflow"), "{}", died.stderr);
}

// A POSIX timer the process armed raises its signal with SI_TIMER, whose
// siginfo_t holds the timer's id where a sent signal holds a pid. It is
// the process's own signal, and recorded.
#[test]
fn a_timer_the_process_armed_records_the_call() {
    if child(|r| {
        // SAFETY: a zeroed sigevent and itimerspec are valid; the timer
        // targets this thread, which exists while it waits; pause only
        // waits for the signal.
        in_call(r, || unsafe {
            let mut event: libc::sigevent = mem::zeroed();
            event.sigev_notify = libc::SIGEV_THREAD_ID;
            event.sigev_signo = libc::SIGSEGV;
            event.sigev_notify_thread_id = libc::gettid();
            let mut timer: libc::timer_t = ptr::null_mut();
            assert_eq!(
                libc::timer_create(libc::CLOCK_MONOTONIC, &mut event, &mut timer),
                0
            );
            let mut at: libc::itimerspec = mem::zeroed();
            at.it_value.tv_nsec = 1;
            assert_eq!(libc::timer_settime(timer, 0, &at, ptr::null_mut()), 0);
            loop {
                libc::pause();
            }
        })
    }) {
        return;
    }
    let died = parent("a_timer_the_process_armed_records_the_call");
    assert_eq!(died.signal, Some(libc::SIGSEGV));
    assert_eq!(died.fault, in_the_call(Cause::Signal(libc::SIGSEGV)));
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

/// A handler a process set before `install`: it names itself and exits
/// with 40 plus the signal.
extern "C" fn set_before(sig: libc::c_int) {
    let line = b"the handler set before install\n";
    // SAFETY: write and _exit are async-signal-safe; `line` is valid.
    unsafe {
        libc::write(libc::STDERR_FILENO, line.as_ptr().cast(), line.len());
        libc::_exit(40 + sig);
    }
}

/// Sets `handler`, of the one-argument form, or SIG_IGN, for `sig` with
/// `flags`.
fn set_action(sig: libc::c_int, handler: libc::sighandler_t, flags: libc::c_int) {
    // SAFETY: a zeroed sigaction with a handler of the one-argument form
    // is valid.
    unsafe {
        let mut action: libc::sigaction = mem::zeroed();
        action.sa_sigaction = handler;
        action.sa_flags = flags;
        assert_eq!(libc::sigaction(sig, &action, ptr::null_mut()), 0);
    }
}

fn handle_before(sig: libc::c_int) {
    let handler = set_before as extern "C" fn(libc::c_int) as libc::sighandler_t;
    set_action(sig, handler, 0);
}

fn action(sig: libc::c_int) -> libc::sigaction {
    // SAFETY: a zeroed sigaction is valid for the kernel to write.
    let mut now: libc::sigaction = unsafe { mem::zeroed() };
    // SAFETY: sigaction only writes the current action to `now`.
    assert_eq!(unsafe { libc::sigaction(sig, ptr::null(), &mut now) }, 0);
    now
}

fn taken_by_the_handler_before(died: &Died, sig: libc::c_int) {
    assert_eq!((died.signal, died.code), (None, Some(40 + sig)));
    assert_eq!(died.fault, None);
    assert!(
        died.stderr.contains("the handler set before install"),
        "{}",
        died.stderr
    );
}

// A thread that holds no slot runs none of the function's code, so the
// handler its signal had before install takes it, as without the record.
#[test]
fn a_fault_on_a_thread_without_a_slot_goes_to_the_handler_before() {
    if child_after(
        || handle_before(libc::SIGSEGV),
        // SAFETY: the write faults on purpose.
        |_| unsafe { ptr::null_mut::<u8>().write_volatile(1) },
    ) {
        return;
    }
    let died = parent("a_fault_on_a_thread_without_a_slot_goes_to_the_handler_before");
    taken_by_the_handler_before(&died, libc::SIGSEGV);
}

// A signal a process sent reaches it too.
#[test]
fn a_signal_sent_to_a_thread_without_a_slot_goes_to_the_handler_before() {
    if child_after(
        || handle_before(libc::SIGBUS),
        // SAFETY: raise sends the signal to this thread.
        |_| unsafe {
            libc::raise(libc::SIGBUS);
        },
    ) {
        return;
    }
    let died = parent("a_signal_sent_to_a_thread_without_a_slot_goes_to_the_handler_before");
    taken_by_the_handler_before(&died, libc::SIGBUS);
}

// A thread that holds no slot runs none of the function's code, so the
// action its signal had before install takes it: in a Rust main, std's
// handler, which names the thread whose stack overflowed and aborts.
#[test]
fn a_stack_overflow_on_a_thread_without_a_slot_keeps_stds_message() {
    if child(|_| {
        let overflow = std::thread::Builder::new()
            .name("unarmed".into())
            .stack_size(256 << 10)
            .spawn(|| {
                black_box(deep(0));
            })
            .unwrap();
        let _ = overflow.join();
    }) {
        return;
    }
    let died = parent("a_stack_overflow_on_a_thread_without_a_slot_keeps_stds_message");
    assert_eq!(died.signal, Some(libc::SIGABRT), "{}", died.stderr);
    assert_eq!(died.fault, None);
    let named = died
        .stderr
        .lines()
        .any(|line| line.contains("thread 'unarmed'") && line.contains("has overflowed its stack"));
    assert!(named, "{}", died.stderr);
}

/// A handler set before install that exits with 40 plus the signal while
/// SIGABRT has the default action, and with 1 while it has another.
extern "C" fn sees_abort_at_default(sig: libc::c_int) {
    // SAFETY: a zeroed sigaction is valid for the kernel to write;
    // sigaction and _exit are async-signal-safe.
    unsafe {
        let mut now: libc::sigaction = mem::zeroed();
        libc::sigaction(libc::SIGABRT, ptr::null(), &mut now);
        libc::_exit(if now.sa_sigaction == libc::SIG_DFL {
            40 + sig
        } else {
            1
        });
    }
}

// std's handler ends in abort(), on the alternate stack the signal
// arrived on. If the record's handler took that SIGABRT, its signal frame
// would go below the first, and a stack std sized for one frame cannot
// hold two with AVX-512 state: the kernel kills with SIGSEGV instead. So
// the handler before runs with SIGABRT's action from before install.
#[test]
fn the_handler_before_runs_with_sigabrts_action_from_before() {
    if child_after(
        || {
            let handler = sees_abort_at_default as extern "C" fn(libc::c_int);
            set_action(libc::SIGSEGV, handler as libc::sighandler_t, 0);
        },
        // SAFETY: the write faults on purpose.
        |_| unsafe { ptr::null_mut::<u8>().write_volatile(1) },
    ) {
        return;
    }
    let died = parent("the_handler_before_runs_with_sigabrts_action_from_before");
    let exited = (died.signal, died.code);
    assert_eq!(exited, (None, Some(40 + libc::SIGSEGV)), "{}", died.stderr);
}

/// A handler set before install that raises SIGBUS and returns.
extern "C" fn raises_sigbus(_: libc::c_int) {
    // SAFETY: raise is async-signal-safe.
    unsafe { libc::raise(libc::SIGBUS) };
}

// A handler before that raises another signal passes that one on inside
// its own pass. Once both returned, the record's handler is SIGABRT's
// action again, and a SIGABRT on a thread without a slot goes to its
// action from before install, not back to the record's handler, which
// would call itself until the stack overflowed.
//
// The two passes nest two signal frames and the handlers on one stack.
// Where std's alternate stack is SIGSTKSZ, 8 KiB on x86_64, and a frame
// carries AVX-512 state, they do not fit, and the kernel kills the child
// with SIGSEGV. The child takes the thread's alternate stack away, so
// they nest on the thread's own stack on every CPU.
#[test]
fn a_pass_inside_a_pass_leaves_sigabrt_its_action_from_before() {
    if child_after(
        || {
            let raises = raises_sigbus as extern "C" fn(libc::c_int);
            set_action(libc::SIGSEGV, raises as libc::sighandler_t, 0);
            let returns = returns as extern "C" fn(libc::c_int);
            set_action(libc::SIGBUS, returns as libc::sighandler_t, 0);
        },
        |_| {
            let off = libc::stack_t {
                ss_sp: ptr::null_mut(),
                ss_flags: libc::SS_DISABLE,
                ss_size: 0,
            };
            // SAFETY: sigaltstack only reads `off`.
            assert_eq!(unsafe { libc::sigaltstack(&off, ptr::null_mut()) }, 0);
            // SAFETY: raise sends the signal to this thread.
            unsafe { libc::raise(libc::SIGSEGV) };
            assert_ne!(action(libc::SIGABRT).sa_sigaction, libc::SIG_DFL);
            // SAFETY: as above.
            unsafe { libc::raise(libc::SIGABRT) };
        },
    ) {
        return;
    }
    let died = parent("a_pass_inside_a_pass_leaves_sigabrt_its_action_from_before");
    assert_eq!(died.signal, Some(libc::SIGABRT), "{}", died.stderr);
    assert_eq!(died.fault, None);
    let returned = died
        .stderr
        .matches("the handler set before install returned")
        .count();
    assert_eq!(returned, 1, "{}", died.stderr);
}

/// SIGABRT's action after install: the record's handler.
static ABORT_AFTER: OnceLock<libc::sigaction> = OnceLock::new();

/// A handler set before install that sets [`ABORT_AFTER`] for SIGABRT and
/// returns.
extern "C" fn sets_abort_after(_: libc::c_int) {
    let after = ABORT_AFTER.get().expect("set after install");
    // SAFETY: `after` was read back from the kernel; sigaction is
    // async-signal-safe.
    unsafe { libc::sigaction(libc::SIGABRT, after, ptr::null_mut()) };
}

// A handler before that sets the record's handler for SIGABRT while it
// runs, as a pass on another thread that ended first does, leaves
// SIGABRT its action from before install: kept as the earlier action,
// the record's handler would call itself until the stack overflowed.
#[test]
fn the_records_handler_set_for_sigabrt_in_a_pass_is_not_kept() {
    if child_after(
        || {
            let handler = sets_abort_after as extern "C" fn(libc::c_int);
            set_action(libc::SIGSEGV, handler as libc::sighandler_t, 0);
        },
        |_| {
            assert!(ABORT_AFTER.set(action(libc::SIGABRT)).is_ok());
            // SAFETY: raise sends the signal to this thread.
            unsafe {
                libc::raise(libc::SIGSEGV);
                libc::raise(libc::SIGABRT);
            }
        },
    ) {
        return;
    }
    let died = parent("the_records_handler_set_for_sigabrt_in_a_pass_is_not_kept");
    assert_eq!(died.signal, Some(libc::SIGABRT), "{}", died.stderr);
    assert_eq!(died.fault, None);
}

// A signal a process sent does not come back once the handler before
// returned from it, so the record's handler is set again: a fault on a
// thread holding a slot is still recorded. In a Rust main, std's handler
// takes a sent SIGSEGV, sets the default action and returns.
#[test]
fn a_signal_sent_to_a_thread_without_a_slot_leaves_the_record_armed() {
    if child(|r| {
        // SAFETY: raise sends the signal to this thread.
        unsafe { libc::raise(libc::SIGSEGV) };
        for sig in [libc::SIGSEGV, libc::SIGABRT] {
            assert_ne!(action(sig).sa_sigaction, libc::SIG_DFL, "{sig}");
        }
        // SAFETY: as above.
        in_call(r, || unsafe {
            libc::raise(libc::SIGSEGV);
        });
    }) {
        return;
    }
    let died = parent("a_signal_sent_to_a_thread_without_a_slot_leaves_the_record_armed");
    assert_eq!(died.signal, Some(libc::SIGSEGV), "{}", died.stderr);
    assert_eq!(died.fault, in_the_call(Cause::Signal(libc::SIGSEGV)));
}

// std's handler sets the default action in its own place for a signal it
// does not report, and returns: a second one on a thread without a slot
// dies of it, as without the record.
#[test]
fn the_action_the_handler_before_sets_in_its_place_is_kept() {
    // SAFETY: raise sends the signal to this thread.
    if child(|_| unsafe {
        libc::raise(libc::SIGSEGV);
        libc::raise(libc::SIGSEGV);
    }) {
        return;
    }
    let died = parent("the_action_the_handler_before_sets_in_its_place_is_kept");
    assert_eq!(died.signal, Some(libc::SIGSEGV), "{}", died.stderr);
    assert_eq!(died.fault, None);
}

/// A handler set after install: it names itself and exits with 50 plus
/// the signal.
extern "C" fn set_after(sig: libc::c_int) {
    let line = b"the handler set after install\n";
    // SAFETY: write and _exit are async-signal-safe; `line` is valid.
    unsafe {
        libc::write(libc::STDERR_FILENO, line.as_ptr().cast(), line.len());
        libc::_exit(50 + sig);
    }
}

// A SIGABRT handler set after install stays SIGABRT's action once a
// signal on a thread without a slot was passed on.
#[test]
fn a_sigabrt_handler_set_after_install_stays() {
    if child_after(
        || {
            let returns = returns as extern "C" fn(libc::c_int);
            set_action(libc::SIGSEGV, returns as libc::sighandler_t, 0);
        },
        |_| {
            let handler = set_after as extern "C" fn(libc::c_int);
            set_action(libc::SIGABRT, handler as libc::sighandler_t, 0);
            // SAFETY: raise sends the signal to this thread.
            unsafe {
                libc::raise(libc::SIGSEGV);
                libc::raise(libc::SIGABRT);
            }
        },
    ) {
        return;
    }
    let died = parent("a_sigabrt_handler_set_after_install_stays");
    let exited = (died.signal, died.code);
    assert_eq!(exited, (None, Some(50 + libc::SIGABRT)), "{}", died.stderr);
    assert_eq!(died.fault, None);
}

/// The action [`passes_on`] passes its signal on to.
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// A handler set after install that passes its signal on to the action
/// it replaced, kept in [`NEXT`].
extern "C" fn passes_on(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    // SAFETY: `NEXT` holds a handler of this form, stored before this one
    // was set.
    let next: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
        unsafe { mem::transmute(NEXT.load(Ordering::Acquire)) };
    next(sig, info, ctx);
}

// A handler set after install that passes the signal on to the record's
// handler stays the signal's action: each signal on a thread without a
// slot goes through it to the handler before install.
#[test]
fn a_handler_set_after_install_that_passes_on_stays() {
    if child_after(
        || {
            let returns = returns as extern "C" fn(libc::c_int);
            set_action(libc::SIGSEGV, returns as libc::sighandler_t, 0);
        },
        |_| {
            type Handler = extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void);
            let handler = passes_on as Handler as libc::sighandler_t;
            // SAFETY: zeroed sigactions are valid; `next` is stored before
            // the handler that calls it can run; raise sends the signal to
            // this thread.
            unsafe {
                let mut this: libc::sigaction = mem::zeroed();
                this.sa_sigaction = handler;
                this.sa_flags = libc::SA_SIGINFO;
                let mut next: libc::sigaction = mem::zeroed();
                libc::sigaction(libc::SIGSEGV, ptr::null(), &mut next);
                assert_ne!(next.sa_flags & libc::SA_SIGINFO, 0);
                NEXT.store(next.sa_sigaction, Ordering::Release);
                assert_eq!(libc::sigaction(libc::SIGSEGV, &this, ptr::null_mut()), 0);
                for _ in 0..3 {
                    libc::raise(libc::SIGSEGV);
                }
            }
            assert_eq!(action(libc::SIGSEGV).sa_sigaction, handler);
            std::process::exit(7);
        },
    ) {
        return;
    }
    let died = parent("a_handler_set_after_install_that_passes_on_stays");
    assert_eq!((died.signal, died.code), (None, Some(7)), "{}", died.stderr);
    assert_eq!(died.fault, None);
    let returned = died
        .stderr
        .matches("the handler set before install returned")
        .count();
    assert_eq!(returned, 3, "{}", died.stderr);
}

/// A handler set before install that names itself and returns.
extern "C" fn returns(_: libc::c_int) {
    let line = b"the handler set before install returned\n";
    // SAFETY: write is async-signal-safe; `line` is valid.
    unsafe { libc::write(libc::STDERR_FILENO, line.as_ptr().cast(), line.len()) };
}

// SA_RESETHAND sets the default action as the signal arrives, so the
// handler takes one signal and the next one dies of it.
#[test]
fn a_handler_before_with_sa_resethand_takes_one_signal() {
    if child_after(
        || {
            let handler = returns as extern "C" fn(libc::c_int);
            set_action(
                libc::SIGBUS,
                handler as libc::sighandler_t,
                libc::SA_RESETHAND,
            );
        },
        // SAFETY: raise sends the signal to this thread.
        |_| unsafe {
            libc::raise(libc::SIGBUS);
            libc::raise(libc::SIGBUS);
        },
    ) {
        return;
    }
    let died = parent("a_handler_before_with_sa_resethand_takes_one_signal");
    assert_eq!(died.signal, Some(libc::SIGBUS), "{}", died.stderr);
    assert_eq!(died.fault, None);
    let returned = died
        .stderr
        .matches("the handler set before install returned")
        .count();
    assert_eq!(returned, 1, "{}", died.stderr);
}

/// Sets [`sets_itself_again`] for `sig`, with SA_RESETHAND and SA_NODEFER.
fn set_once(sig: libc::c_int) {
    let handler = sets_itself_again as extern "C" fn(libc::c_int);
    let flags = libc::SA_RESETHAND | libc::SA_NODEFER;
    set_action(sig, handler as libc::sighandler_t, flags);
}

/// A handler that names itself and sets itself again for the next signal.
extern "C" fn sets_itself_again(sig: libc::c_int) {
    returns(sig);
    set_once(sig);
}

// A handler under SA_RESETHAND that sets itself again each time takes
// every signal, however many arrive.
#[test]
fn a_handler_before_that_sets_itself_again_takes_every_signal() {
    if child_after(
        || set_once(libc::SIGBUS),
        |_| {
            for _ in 0..6 {
                // SAFETY: raise sends the signal to this thread.
                unsafe { libc::raise(libc::SIGBUS) };
            }
            std::process::exit(7);
        },
    ) {
        return;
    }
    let died = parent("a_handler_before_that_sets_itself_again_takes_every_signal");
    assert_eq!((died.signal, died.code), (None, Some(7)), "{}", died.stderr);
    assert_eq!(died.fault, None);
    let returned = died
        .stderr
        .matches("the handler set before install returned")
        .count();
    assert_eq!(returned, 6, "{}", died.stderr);
}

// A signal ignored before install that a process sent stays ignored on a
// thread without a slot.
#[test]
fn a_sent_signal_ignored_before_install_stays_ignored() {
    if child_after(
        || set_action(libc::SIGBUS, libc::SIG_IGN, 0),
        |_| {
            // SAFETY: raise sends the signal to this thread.
            unsafe { libc::raise(libc::SIGBUS) };
            std::process::exit(7);
        },
    ) {
        return;
    }
    let died = parent("a_sent_signal_ignored_before_install_stays_ignored");
    assert_eq!((died.signal, died.code), (None, Some(7)), "{}", died.stderr);
    assert_eq!(died.fault, None);
}

/// The step of [`arm_drop_arm`] that found the alternate stack wrong, or
/// 0.
extern "C" fn arm_drop_arm(record: *mut libc::c_void) -> *mut libc::c_void {
    // SAFETY: the creator passes a `&Record` that outlives the thread.
    let record: &Record = unsafe { &*record.cast::<Record>() };
    let disabled = || {
        // SAFETY: a zeroed stack_t is valid.
        let mut now: libc::stack_t = unsafe { mem::zeroed() };
        // SAFETY: sigaltstack only writes the thread's current stack.
        assert_eq!(unsafe { libc::sigaltstack(ptr::null(), &mut now) }, 0);
        now.ss_flags & libc::SS_DISABLE != 0
    };
    let step = if !disabled() {
        1
    } else {
        let armed = record.arm().unwrap();
        if disabled() {
            2
        } else {
            drop(armed);
            if !disabled() {
                3
            } else if record.arm().is_err() {
                4
            } else {
                0
            }
        }
    };
    ptr::without_provenance_mut(step)
}

// The alternate stack arming set up is unmapped when the slot is freed:
// the thread must not keep it as its own, or the next signal on it would
// run on memory no longer mapped.
#[test]
fn freeing_a_slot_takes_down_the_alternate_stack_it_set_up() {
    let dir = tempfile::tempdir().unwrap();
    let (record, _) = Record::open(&dir.path().join("fault")).unwrap();
    let mut step = ptr::null_mut();
    // SAFETY: the thread gets a `&Record` that outlives it, since it is
    // joined before the record drops.
    unsafe {
        let mut thread: libc::pthread_t = 0;
        let arg = ptr::from_ref(&record).cast_mut().cast();
        let none = ptr::null();
        assert_eq!(
            libc::pthread_create(&mut thread, none, arm_drop_arm, arg),
            0
        );
        assert_eq!(libc::pthread_join(thread, &mut step), 0);
    }
    let failed = [
        "",
        "the thread had an alternate stack before arming",
        "arming set up none",
        "freeing the slot left it in place",
        "arming again failed",
    ];
    assert_eq!(step.addr(), 0, "{}", failed[step.addr()]);
}

fn altstack() -> libc::stack_t {
    // SAFETY: a zeroed stack_t is valid.
    let mut now: libc::stack_t = unsafe { mem::zeroed() };
    // SAFETY: sigaltstack only writes the thread's current stack.
    assert_eq!(unsafe { libc::sigaltstack(ptr::null(), &mut now) }, 0);
    now
}

// The kernel's signal frame takes up to AT_MINSIGSTKSZ of an alternate
// stack, and the handler needs room below it. std sizes the stack it gives
// a thread it spawns as the larger of the two, not their sum: arming
// replaces it while the slot is held, and gives it back when it is freed.
#[test]
fn arming_replaces_an_alternate_stack_without_room_for_the_handler() {
    let dir = tempfile::tempdir().unwrap();
    let (record, _) = Record::open(&dir.path().join("fault")).unwrap();
    std::thread::scope(|s| {
        s.spawn(|| {
            let before = altstack();
            assert_eq!(before.ss_flags & libc::SS_DISABLE, 0, "std's");
            // SAFETY: getauxval reads the auxiliary vector.
            let frame = unsafe { libc::getauxval(libc::AT_MINSIGSTKSZ) };
            // Where the kernel does not report AT_MINSIGSTKSZ, std's stack
            // is SIGSTKSZ, no smaller than the room checked for below.
            if frame == 0 {
                return;
            }
            let room = usize::try_from(frame).unwrap() + libc::SIGSTKSZ;
            assert!(before.ss_size < room, "std's: {}", before.ss_size);
            let armed = record.arm().unwrap();
            let during = altstack();
            assert!(during.ss_size >= room, "{} < {room}", during.ss_size);
            drop(armed);
            let after = altstack();
            let same = |s: &libc::stack_t| (s.ss_sp, s.ss_size, s.ss_flags);
            assert_eq!(same(&after), same(&before));
        })
        .join()
        .unwrap();
    });
}
