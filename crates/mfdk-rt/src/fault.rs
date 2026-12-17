//! The fault record: a fault that kills the process on a thread that runs
//! the function's `reduce`, `derive` or `process`, written before the
//! process exits to a file beside the replica's store, which a container
//! restart keeps.
//!
//! Each thread that runs the function's code arms a slot of the record
//! once. Arming records where the guard page below the thread's stack
//! lies, and gives the thread an alternate signal stack if it has none, so
//! the handler runs after the stack overflowed. Before each call the
//! thread enters it: the stage, the tick, the commands applied in the
//! tick, and the last command applied before them. Entering copies into
//! the slot's fixed buffer and allocates nothing, and the call stays
//! entered until the [`InCall`] it returns drops.
//!
//! ```text
//! start:   Record::open(path) -> the fault an earlier run recorded, if any
//!          install(record)       SIGSEGV SIGBUS SIGILL SIGFPE SIGABRT
//! thread:  record.arm() -> Armed
//! a call:  armed.enter(stage, tick, last, applied) -> InCall
//!          the function's code
//!          InCall drops
//! a panic the caller caught while the InCall lives: in_call.write()
//! a signal, on a thread holding a slot:
//!          in a call      -> the call's fault
//!          outside a call -> a fault of no call
//!          a stack overflow also writes one line to stderr
//!          then the process dies of the signal with its default action
//! a signal, on any other thread: the record is left as it was
//! ```
//!
//! The write is one `pwritev` and one `ftruncate`, with no lock and no
//! allocation, so the handler can make it. [`Recorded::halts`] gives the
//! tick a replica restarting with the record halts at, so a fault that
//! repeats on the same state does not crash-loop the replica.
//!
//! The file holds one record of [`LEN`] bytes, integers little-endian:
//!
//! ```text
//! 0    8         "mfdk-flt"
//! 8    1         stage: 0 no call, 1 reduce, 2 derive, 3 process
//! 9    1         1 when a command applied before the tick
//! 10   8         tick
//! 18   16        the last command applied before the tick
//! 34   4         the commands applied in the tick
//! 38   16 * 64   the first APPLIED of them
//! 1062 1         the signal, 0 for a panic
//! 1063 1         cause: 1 panic, 2 signal, 3 stack overflow
//! 1064 8         FNV-1a 64 over bytes 0 to 1064
//! ```
//!
//! A fault of no call holds zeros in bytes 9 to 1062. A record that is
//! empty, cut short or fails its checksum reads as none.

use std::cell::UnsafeCell;
use std::fs::{File, OpenOptions};
use std::io;
use std::marker::PhantomData;
use std::mem;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicUsize, Ordering, compiler_fence};

/// A command's id as the log carries it.
pub type Id = [u8; 16];

/// The commands of one tick a record names; it counts the rest.
pub const APPLIED: usize = 64;

/// The threads that can arm a record at once: one per thread that runs
/// the function's code.
pub const SLOTS: usize = 4;

/// The bytes of one record.
pub const LEN: usize = SUM + 8;

const MAGIC: &[u8; 8] = b"mfdk-flt";
const IDS: usize = 38;
/// The bytes a call fills.
const BODY: usize = IDS + 16 * APPLIED;
const SUM: usize = BODY + 2;

/// The body of a fault of no call.
static NO_CALL: [u8; BODY] = {
    let mut body = [0; BODY];
    let mut i = 0;
    while i < MAGIC.len() {
        body[i] = MAGIC[i];
        i += 1;
    }
    body
};

/// The function a fault was raised in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Reduce,
    Derive,
    Process,
}

/// What a fault was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// A panic the caller caught, written by [`InCall::write`].
    Panic,
    /// A signal the fault raised on the thread, by number.
    Signal(i32),
    /// A SIGSEGV at an address in the guard page below the thread's
    /// stack: the stack overflowed.
    StackOverflow,
}

/// The call a fault was raised in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub stage: Stage,
    /// The tick the call ran for; for `reduce`, the first tick the
    /// command affects.
    pub tick: u64,
    /// The last command applied before the tick.
    pub last: Option<Id>,
    /// The commands applied in the tick, the first [`APPLIED`] of them;
    /// for `reduce`, the command it ran on.
    pub applied: Vec<Id>,
    /// How many commands `applied` would hold without its bound.
    pub count: u32,
}

/// A fault as a record holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub cause: Cause,
    /// The call the fault was raised in; `None` for a signal on a thread
    /// that holds a slot while no call is entered on it.
    pub call: Option<Call>,
}

impl Recorded {
    /// The tick a replica restarting with this record starts halted at:
    /// the faulted call's, when `last`, the command its restored state
    /// applied last, is the one the call names. A replica whose state
    /// moved on, or a fault of no call, halts nothing.
    ///
    /// ```
    /// use mfdk_rt::fault::{Call, Cause, Recorded, Stage};
    /// let call = Call {
    ///     stage: Stage::Process,
    ///     tick: 90,
    ///     last: Some([1; 16]),
    ///     applied: vec![],
    ///     count: 0,
    /// };
    /// let fault = Recorded {
    ///     cause: Cause::Signal(11),
    ///     call: Some(call),
    /// };
    /// assert_eq!(fault.halts(Some([1; 16])), Some(90));
    /// assert_eq!(fault.halts(Some([2; 16])), None);
    /// let outside = Recorded {
    ///     cause: Cause::Signal(11),
    ///     call: None,
    /// };
    /// assert_eq!(outside.halts(Some([1; 16])), None);
    /// ```
    pub fn halts(&self, last: Option<Id>) -> Option<u64> {
        self.call
            .as_ref()
            .filter(|call| call.last == last)
            .map(|call| call.tick)
    }
}

/// One thread's slot.
struct Slot {
    /// The kernel thread id of the thread holding the slot; 0 while free.
    tid: AtomicI32,
    /// The addresses at which a fault is a stack overflow of that thread,
    /// `[start, end)`.
    guard: [AtomicUsize; 2],
    /// A call is entered and the buffer holds it whole.
    ready: AtomicBool,
    buf: UnsafeCell<[u8; BODY]>,
}

impl Slot {
    /// The entered call's body, if one is entered. Only for the thread
    /// holding the slot, or a signal handler running on it.
    fn entered(&self) -> Option<&[u8; BODY]> {
        // SAFETY: the buffer is written only by `Armed::enter` on the
        // thread holding the slot, while `ready` is unset.
        self.ready
            .load(Ordering::SeqCst)
            .then(|| unsafe { &*self.buf.get() })
    }
}

/// The fault record of a replica, open for the process's lifetime.
pub struct Record {
    file: File,
    slots: [Slot; SLOTS],
}

// SAFETY: a slot's buffer is written only through the `Armed` of the
// thread that holds the slot, which cannot leave that thread, while
// `ready` is unset, and read only on that thread, by its `InCall` or by a
// signal handler, while `ready` is set.
unsafe impl Sync for Record {}

impl Record {
    /// Opens the record at `path`, creating it empty, and reads the fault
    /// an earlier run recorded there. The record is kept until a fault
    /// overwrites it or [`Record::clear`] empties it.
    pub fn open(path: &Path) -> io::Result<(Record, Option<Recorded>)> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let mut buf = [0; LEN + 1];
        let mut read = 0;
        while read < buf.len() {
            match file.read_at(&mut buf[read..], read as u64)? {
                0 => break,
                n => read += n,
            }
        }
        let fault = if read == LEN {
            decode(&buf[..LEN])
        } else {
            None
        };
        let record = Record {
            file,
            slots: [const {
                Slot {
                    tid: AtomicI32::new(0),
                    guard: [AtomicUsize::new(0), AtomicUsize::new(0)],
                    ready: AtomicBool::new(false),
                    buf: UnsafeCell::new([0; BODY]),
                }
            }; SLOTS],
        };
        Ok((record, fault))
    }

    /// Gives the calling thread a slot until the handle drops. Records the
    /// guard page below the thread's stack, and sets up an alternate
    /// signal stack for the thread if it has none, so the handler can run
    /// after the stack overflowed. Off the per-call path: it allocates.
    ///
    /// Fails when every slot is held, and when the thread holds one
    /// already: the handler writes a thread's one slot.
    pub fn arm(&self) -> io::Result<Armed<'_>> {
        let tid = gettid();
        if self
            .slots
            .iter()
            .any(|s| s.tid.load(Ordering::Acquire) == tid)
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the thread holds a slot of the fault record",
            ));
        }
        let guard = guard_page()?;
        // Dropped again if no slot is free.
        let altstack = AltStack::set_up()?;
        let slot = self
            .slots
            .iter()
            .position(|s| {
                s.tid
                    .compare_exchange(0, tid, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::ResourceBusy,
                    "every slot of the fault record is held",
                )
            })?;
        for (to, at) in self.slots[slot].guard.iter().zip(guard) {
            to.store(at, Ordering::Relaxed);
        }
        Ok(Armed {
            record: self,
            slot,
            _altstack: altstack,
            _thread: PhantomData,
        })
    }

    /// Empties the record, so a later restart starts as usual.
    pub fn clear(&self) -> io::Result<()> {
        self.file.set_len(0)
    }

    /// Writes a fault with `body` as its call, or [`NO_CALL`], to the
    /// record. Async-signal-safe: one `pwritev` and one `ftruncate`.
    fn write(&self, body: &[u8; BODY], cause: Cause) -> io::Result<()> {
        let (signal, code) = match cause {
            Cause::Panic => (0, 1),
            Cause::Signal(signal) => (signal, 2),
            Cause::StackOverflow => (libc::SIGSEGV, 3),
        };
        let mut tail = [0; LEN - BODY];
        tail[0] = u8::try_from(signal).unwrap_or(u8::MAX);
        tail[1] = code;
        let sum = fnv(fnv(FNV, body), &tail[..2]);
        tail[2..].copy_from_slice(&sum.to_le_bytes());
        let iov = [
            libc::iovec {
                iov_base: body.as_ptr().cast_mut().cast(),
                iov_len: BODY,
            },
            libc::iovec {
                iov_base: tail.as_mut_ptr().cast(),
                iov_len: tail.len(),
            },
        ];
        let fd = self.file.as_raw_fd();
        // SAFETY: both buffers are valid for their lengths, and the file
        // descriptor stays open as long as `self`.
        let n = unsafe { libc::pwritev(fd, iov.as_ptr(), 2, 0) };
        match usize::try_from(n) {
            Err(_) => return Err(io::Error::last_os_error()),
            Ok(LEN) => {}
            Ok(_) => return Err(io::ErrorKind::WriteZero.into()),
        }
        // A longer file would read as none.
        // SAFETY: as above; ftruncate is async-signal-safe.
        if unsafe { libc::ftruncate(fd, LEN as libc::off_t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// A thread's slot of a [`Record`].
pub struct Armed<'r> {
    record: &'r Record,
    slot: usize,
    /// The alternate signal stack `arm` set up; dropped after the slot is
    /// freed.
    _altstack: Option<AltStack>,
    /// The slot belongs to the thread that armed it.
    _thread: PhantomData<*const ()>,
}

impl Armed<'_> {
    /// Enters the call about to run: `stage` for `tick`, after `last`,
    /// with the commands `applied` in the tick, until the returned
    /// [`InCall`] drops. Allocates nothing.
    pub fn enter(
        &mut self,
        stage: Stage,
        tick: u64,
        last: Option<Id>,
        applied: &[Id],
    ) -> InCall<'_> {
        let slot = &self.record.slots[self.slot];
        slot.ready.store(false, Ordering::SeqCst);
        // The handler runs on this thread: no write to the buffer moves
        // above the store.
        compiler_fence(Ordering::SeqCst);
        // SAFETY: only this thread writes the buffer, and a handler that
        // interrupts the write finds `ready` unset and leaves it alone.
        let buf = unsafe { &mut *slot.buf.get() };
        encode(buf, stage, tick, last, applied);
        slot.ready.store(true, Ordering::SeqCst);
        InCall {
            record: self.record,
            slot: self.slot,
            _thread: PhantomData,
        }
    }
}

impl Drop for Armed<'_> {
    fn drop(&mut self) {
        let slot = &self.record.slots[self.slot];
        slot.ready.store(false, Ordering::SeqCst);
        for at in &slot.guard {
            at.store(0, Ordering::Relaxed);
        }
        slot.tid.store(0, Ordering::Release);
    }
}

/// A call entered on a thread's slot, until it drops.
#[must_use = "the call is entered only until the InCall drops"]
pub struct InCall<'a> {
    record: &'a Record,
    slot: usize,
    _thread: PhantomData<*const ()>,
}

impl InCall<'_> {
    /// Writes the call's fault, a panic the caller caught, to the record.
    pub fn write(&self) -> io::Result<()> {
        let buf = self.record.slots[self.slot].buf.get();
        // SAFETY: the call stays entered while `self` lives, so no write
        // to the buffer is under way.
        self.record.write(unsafe { &*buf }, Cause::Panic)
    }
}

impl Drop for InCall<'_> {
    fn drop(&mut self) {
        self.record.slots[self.slot]
            .ready
            .store(false, Ordering::SeqCst);
        // Code after the call runs, and faults, with the call left.
        compiler_fence(Ordering::SeqCst);
    }
}

/// An alternate signal stack `arm` mapped, a guard page below it.
struct AltStack {
    map: *mut libc::c_void,
    len: usize,
    page: usize,
}

impl AltStack {
    /// Sets up an alternate signal stack for the calling thread, if it has
    /// none, sized as std sizes its own: at least `SIGSTKSZ` and the
    /// kernel's minimum for a signal frame on this CPU.
    fn set_up() -> io::Result<Option<AltStack>> {
        // SAFETY: a zeroed stack_t is valid.
        let mut now: libc::stack_t = unsafe { mem::zeroed() };
        // SAFETY: sigaltstack only writes the thread's current stack to
        // `now`.
        if unsafe { libc::sigaltstack(ptr::null(), &mut now) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if now.ss_flags & libc::SS_DISABLE == 0 {
            return Ok(None);
        }
        let page = page_size();
        // SAFETY: getauxval reads the auxiliary vector; 0 if absent.
        let min = unsafe { libc::getauxval(libc::AT_MINSIGSTKSZ) };
        let size = libc::SIGSTKSZ
            .max(usize::try_from(min).unwrap_or(0))
            .next_multiple_of(page);
        let len = page + size;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK;
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        // SAFETY: a new anonymous mapping, owned by the returned value.
        let map = unsafe { libc::mmap(ptr::null_mut(), len, prot, flags, -1, 0) };
        if map == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let stack = AltStack { map, len, page };
        // SAFETY: the first page of the mapping above.
        if unsafe { libc::mprotect(map, page, libc::PROT_NONE) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let new = libc::stack_t {
            ss_sp: stack.sp(),
            ss_flags: 0,
            ss_size: size,
        };
        // SAFETY: the stack lies in the mapping, which outlives its use:
        // `drop` disables it before unmapping.
        if unsafe { libc::sigaltstack(&new, ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(stack))
    }

    fn sp(&self) -> *mut libc::c_void {
        self.map.wrapping_byte_add(self.page)
    }
}

impl Drop for AltStack {
    fn drop(&mut self) {
        // SAFETY: sigaltstack only reads `off` and writes `now`, and the
        // mapping is unmapped once the thread no longer uses it.
        unsafe {
            let mut now: libc::stack_t = mem::zeroed();
            if libc::sigaltstack(ptr::null(), &mut now) == 0 && now.ss_sp == self.sp() {
                let off = libc::stack_t {
                    ss_sp: ptr::null_mut(),
                    ss_flags: libc::SS_DISABLE,
                    ss_size: 0,
                };
                libc::sigaltstack(&off, ptr::null_mut());
            }
            libc::munmap(self.map, self.len);
        }
    }
}

fn gettid() -> libc::pid_t {
    // SAFETY: gettid takes no arguments and cannot fail.
    unsafe { libc::gettid() }
}

fn page_size() -> usize {
    // SAFETY: getauxval reads the auxiliary vector; 0 if absent.
    let page = unsafe { libc::getauxval(libc::AT_PAGESZ) };
    usize::try_from(page)
        .ok()
        .filter(|page| *page > 0)
        .unwrap_or(4096)
}

/// The addresses at which a fault is a stack overflow of the calling
/// thread: a guard below the low end of its stack and a guard above it,
/// the range std's handler matches, since glibc before 2.27 counted the
/// guard into the stack it reports. A thread that reports no guard takes
/// a page.
fn guard_page() -> io::Result<[usize; 2]> {
    // SAFETY: pthread_getattr_np initialises `attr`, which is destroyed
    // after the reads below; each writes only its out-parameter.
    unsafe {
        let mut attr: libc::pthread_attr_t = mem::zeroed();
        let e = libc::pthread_getattr_np(libc::pthread_self(), &mut attr);
        if e != 0 {
            return Err(io::Error::from_raw_os_error(e));
        }
        let mut guard = 0;
        let mut low = ptr::null_mut();
        let mut size = 0;
        let e = match libc::pthread_attr_getguardsize(&attr, &mut guard) {
            0 => libc::pthread_attr_getstack(&attr, &mut low, &mut size),
            e => e,
        };
        libc::pthread_attr_destroy(&mut attr);
        if e != 0 {
            return Err(io::Error::from_raw_os_error(e));
        }
        let guard = if guard == 0 { page_size() } else { guard };
        let low = low.addr();
        Ok([low.saturating_sub(guard), low.saturating_add(guard)])
    }
}

const FNV: u64 = 0xcbf2_9ce4_8422_2325;

fn fnv(from: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(from, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn encode(buf: &mut [u8; BODY], stage: Stage, tick: u64, last: Option<Id>, applied: &[Id]) {
    buf[..8].copy_from_slice(MAGIC);
    buf[8] = match stage {
        Stage::Reduce => 1,
        Stage::Derive => 2,
        Stage::Process => 3,
    };
    buf[9] = u8::from(last.is_some());
    buf[10..18].copy_from_slice(&tick.to_le_bytes());
    buf[18..34].copy_from_slice(&last.unwrap_or_default());
    let count = u32::try_from(applied.len()).unwrap_or(u32::MAX);
    buf[34..38].copy_from_slice(&count.to_le_bytes());
    let ids = &mut buf[IDS..BODY];
    ids.fill(0);
    for (to, id) in ids.as_chunks_mut::<16>().0.iter_mut().zip(applied) {
        *to = *id;
    }
}

fn decode(buf: &[u8]) -> Option<Recorded> {
    let word = |at: usize| u64::from_le_bytes(buf[at..at + 8].try_into().expect("8 bytes"));
    if &buf[..8] != MAGIC || word(SUM) != fnv(FNV, &buf[..SUM]) {
        return None;
    }
    let cause = match (buf[BODY + 1], buf[BODY]) {
        (1, 0) => Cause::Panic,
        (2, signal) if signal != 0 => Cause::Signal(i32::from(signal)),
        (3, _) => Cause::StackOverflow,
        _ => return None,
    };
    let stage = match buf[8] {
        0 => return Some(Recorded { cause, call: None }),
        1 => Stage::Reduce,
        2 => Stage::Derive,
        3 => Stage::Process,
        _ => return None,
    };
    let id = |at: usize| -> Id { buf[at..at + 16].try_into().expect("16 bytes") };
    let count = u32::from_le_bytes(buf[34..38].try_into().expect("4 bytes"));
    let named = usize::try_from(count).map_or(APPLIED, |c| c.min(APPLIED));
    let call = Call {
        stage,
        tick: word(10),
        last: (buf[9] == 1).then(|| id(18)),
        applied: (0..named).map(|i| id(IDS + 16 * i)).collect(),
        count,
    };
    Some(Recorded {
        cause,
        call: Some(call),
    })
}

/// The record the signal handler writes to.
static INSTALLED: AtomicPtr<Record> = AtomicPtr::new(ptr::null_mut());

/// The signals a fault in the function's code raises on its thread.
pub const SIGNALS: [libc::c_int; 5] = [
    libc::SIGSEGV,
    libc::SIGBUS,
    libc::SIGILL,
    libc::SIGFPE,
    libc::SIGABRT,
];

/// Sets the handler of [`SIGNALS`]. On a thread holding a slot it writes
/// the entered call's fault, or a fault of no call outside one, and a
/// line to stderr for a stack overflow; on any other thread it writes
/// nothing. The process then dies of the signal with its default action.
/// The handler runs on the thread's alternate signal stack, which
/// [`Record::arm`] makes sure the thread has.
pub fn install(record: &'static Record) -> io::Result<()> {
    INSTALLED.store(ptr::from_ref(record).cast_mut(), Ordering::Release);
    for sig in SIGNALS {
        // SAFETY: a zeroed sigaction is valid, and every field the call
        // reads is set below.
        let mut action: libc::sigaction = unsafe { mem::zeroed() };
        action.sa_sigaction = on_fault
            as extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void)
            as libc::sighandler_t;
        // No SA_RESETHAND: a second thread faulting while the first one
        // writes runs the handler too.
        action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
        // SAFETY: `action` is valid, and its mask is set before it is used.
        let set = unsafe {
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(sig, &action, ptr::null_mut())
        };
        if set != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

extern "C" fn on_fault(sig: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    let record = INSTALLED.load(Ordering::Acquire);
    // SAFETY: `install` stored a `&'static Record`.
    if let Some(record) = unsafe { record.as_ref() } {
        let tid = gettid();
        if let Some(slot) = record
            .slots
            .iter()
            .find(|s| s.tid.load(Ordering::Acquire) == tid)
        {
            // SAFETY: with SA_SIGINFO the kernel passes a valid siginfo_t.
            let (code, addr) = unsafe { ((*info).si_code, (*info).si_addr().addr()) };
            let [start, end] = slot.guard.each_ref().map(|at| at.load(Ordering::Relaxed));
            // A positive code: the kernel raised the signal for an access
            // at `addr`, not a process with kill or raise.
            let overflow = sig == libc::SIGSEGV && code > 0 && (start..end).contains(&addr);
            let cause = if overflow {
                Cause::StackOverflow
            } else {
                Cause::Signal(sig)
            };
            let body = slot.entered().unwrap_or(&NO_CALL);
            let _ = record.write(body, cause);
            if overflow {
                let line: &[u8] = match body[8] {
                    1 => b"mfdk: stack overflow in reduce\n",
                    2 => b"mfdk: stack overflow in derive\n",
                    3 => b"mfdk: stack overflow in process\n",
                    _ => b"mfdk: stack overflow outside the function's code\n",
                };
                // SAFETY: write is async-signal-safe, and `line` is valid
                // for its length.
                unsafe { libc::write(libc::STDERR_FILENO, line.as_ptr().cast(), line.len()) };
            }
        }
    }
    // The default action, then the signal again: it stays blocked while
    // the handler runs, and arrives as the handler returns.
    // SAFETY: a zeroed sigaction with SIG_DFL is valid; sigaction and
    // raise are async-signal-safe.
    unsafe {
        let mut default: libc::sigaction = mem::zeroed();
        default.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(sig, &default, ptr::null_mut());
        libc::raise(sig);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(n: u8) -> Vec<Id> {
        (0..n).map(|i| [i; 16]).collect()
    }

    fn reopen(path: &Path) -> Option<Recorded> {
        Record::open(path).unwrap().1
    }

    #[test]
    fn a_written_fault_reads_back_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fault");
        let (record, none) = Record::open(&path).unwrap();
        assert_eq!(none, None);
        let mut armed = record.arm().unwrap();
        armed
            .enter(Stage::Derive, 77, Some([9; 16]), &ids(2))
            .write()
            .unwrap();
        let call = Call {
            stage: Stage::Derive,
            tick: 77,
            last: Some([9; 16]),
            applied: ids(2),
            count: 2,
        };
        let fault = Recorded {
            cause: Cause::Panic,
            call: Some(call),
        };
        assert_eq!(reopen(&path), Some(fault));

        armed.enter(Stage::Process, 78, None, &[]).write().unwrap();
        let fault = reopen(&path).unwrap();
        let call = fault.call.as_ref().unwrap();
        assert_eq!(
            (call.stage, call.tick, call.last),
            (Stage::Process, 78, None)
        );
        assert_eq!(fault.halts(None), Some(78));
    }

    // Entering is all a tick that does not fault costs: the record on
    // disk stays the earlier run's until a fault writes.
    #[test]
    fn an_entered_call_is_written_only_on_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fault");
        let (record, _) = Record::open(&path).unwrap();
        let mut armed = record.arm().unwrap();
        let call = armed.enter(Stage::Process, 5, None, &[]);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0, "entered only");
        call.write().unwrap();
        assert!(reopen(&path).is_some(), "written");
        record.clear().unwrap();
        assert_eq!(reopen(&path), None);
    }

    #[test]
    fn a_tick_of_more_commands_names_the_first_and_counts_all() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fault");
        let (record, _) = Record::open(&path).unwrap();
        let mut armed = record.arm().unwrap();
        armed
            .enter(Stage::Process, 1, None, &ids(70))
            .write()
            .unwrap();
        let call = reopen(&path).unwrap().call.unwrap();
        assert_eq!(call.count, 70);
        assert_eq!(call.applied, ids(APPLIED as u8));
    }

    // A write the process did not finish, or bytes of another kind, must
    // not halt a replica at a tick nothing faulted on.
    #[test]
    fn a_record_cut_short_or_altered_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fault");
        let (record, _) = Record::open(&path).unwrap();
        let mut armed = record.arm().unwrap();
        armed
            .enter(Stage::Reduce, 3, Some([4; 16]), &ids(1))
            .write()
            .unwrap();
        let whole = std::fs::read(&path).unwrap();
        assert!(reopen(&path).is_some());

        std::fs::write(&path, &whole[..LEN - 1]).unwrap();
        assert_eq!(reopen(&path), None, "cut short");
        let mut longer = whole.clone();
        longer.push(0);
        std::fs::write(&path, &longer).unwrap();
        assert_eq!(reopen(&path), None, "longer");
        let mut flipped = whole.clone();
        flipped[10] ^= 1;
        std::fs::write(&path, &flipped).unwrap();
        assert_eq!(reopen(&path), None, "checksum");
        for (at, byte, what) in [(8, 4, "unknown stage"), (BODY + 1, 4, "unknown cause")] {
            let mut altered = whole.clone();
            altered[at] = byte;
            let sum = fnv(FNV, &altered[..SUM]).to_le_bytes();
            altered[SUM..].copy_from_slice(&sum);
            std::fs::write(&path, &altered).unwrap();
            assert_eq!(reopen(&path), None, "{what}");
        }
    }

    // A file longer than a record reads as none, so a write that left it
    // longer would hide every later fault.
    #[test]
    fn a_write_cuts_a_longer_file_to_one_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fault");
        std::fs::write(&path, [0; LEN + 10]).unwrap();
        let (record, _) = Record::open(&path).unwrap();
        let mut armed = record.arm().unwrap();
        armed.enter(Stage::Process, 2, None, &[]).write().unwrap();
        assert!(reopen(&path).is_some());
    }

    #[test]
    fn each_thread_holds_one_slot_until_its_handle_drops() {
        let dir = tempfile::tempdir().unwrap();
        let (record, _) = Record::open(&dir.path().join("fault")).unwrap();
        let held = record.arm().unwrap();
        let again = record.arm().map(drop).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);
        let all = std::sync::Barrier::new(SLOTS);
        let done = std::sync::Barrier::new(SLOTS);
        std::thread::scope(|s| {
            for _ in 1..SLOTS {
                s.spawn(|| {
                    let held = record.arm().unwrap();
                    all.wait();
                    done.wait();
                    drop(held);
                });
            }
            all.wait();
            let full = std::thread::scope(|s| s.spawn(|| record.arm().map(drop)).join());
            assert_eq!(
                full.unwrap().unwrap_err().kind(),
                io::ErrorKind::ResourceBusy
            );
            done.wait();
        });
        drop(held);
        let free = std::thread::scope(|s| s.spawn(|| record.arm().is_ok()).join());
        assert!(free.unwrap());
    }
}
