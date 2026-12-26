//! The fault record: a fault that kills the process on a thread that runs
//! the function's `reduce`, `derive` or `process`, written before the
//! process exits to a file beside the replica's store, which a container
//! restart keeps.
//!
//! Each thread that runs the function's code arms a slot of the record
//! once. Arming records where the guard page below the thread's stack
//! lies, and gives the thread an alternate signal stack with room for the
//! kernel's signal frame and the handler, in place of a smaller one until
//! the slot is freed, so the handler runs after the stack overflowed.
//! Before each call the thread enters it: the stage, the tick, the
//! commands applied in the tick, and the last command applied before them.
//! Entering copies into the slot's fixed buffer and allocates nothing, and
//! the call stays entered until the [`InCall`] it returns drops.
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
//!          sent by another process -> nothing written
//!          in a call      -> the call's fault
//!          outside a call -> a fault of no call
//!          a stack overflow also writes one line to stderr
//!          then the process dies of the signal with its default action
//! a signal, on any other thread: the record is left as it was, and the
//!          action the signal had before install takes it
//! ```
//!
//! The write is one `pwritev` and one `ftruncate`, with no lock and no
//! allocation, so the handler can make it; a call's write waits only for
//! a write of no call under way. [`Recorded::halts`] gives the
//! tick a replica restarting with the record halts at, so a fault that
//! repeats on the same state does not crash-loop the replica.
//!
//! The file holds one record of [`LEN`] bytes, integers little-endian:
//!
//! ```text
//! 0    8         "mfdk-flt"
//! 8    1         stage: 0 no call, 1 reduce, 2 derive, 3 process
//! 9    1         flags: bit 0 a command applied before the tick, bit 1
//!                the call is a replay's
//! 10   8         tick
//! 18   16        the last command applied before the tick
//! 34   4         the commands applied in the tick
//! 38   16 * 64   the first APPLIED of them
//! 1062 1         the signal, 0 for a panic
//! 1063 1         cause: 1 panic, 2 signal, 3 stack overflow
//! 1064 1         format: FORMAT
//! 1065 8         FNV-1a 64 over bytes 0 to 1065
//! ```
//!
//! A fault of no call holds zeros in bytes 9 to 1062, and is not written
//! over a call's fault the record holds. A record that is empty, cut
//! short or fails its checksum reads as none. A sound record of another
//! format, or with a flag bit this build does not know, is refused
//! ([`io::ErrorKind::Unsupported`]): a build reads only its own.

use std::cell::UnsafeCell;
use std::fs::{File, OpenOptions};
use std::hint;
use std::io;
use std::marker::PhantomData;
use std::mem;
use std::ops::ControlFlow;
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
const SUM: usize = BODY + 3;
/// The one record format of this build.
pub const FORMAT: u8 = 1;
/// The flag bits of byte 9 this build knows: a command applied before
/// the tick, and a replay's call.
const FLAGS: u8 = 0b11;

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
    /// The call ran on a joiner's replay thread ([`Armed::replaying`]),
    /// not on the live timeline, so it halts nothing on restart.
    pub replay: bool,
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
    /// the faulted call's, when `last` is the one the call names and the
    /// call ran on the live timeline, not on a joiner's replay thread. `last`
    /// is the command applied last by the replica's state reduced up to
    /// the tick boundary before the call's tick, not by the restored
    /// snapshot, which may be older. A replica whose state differs there,
    /// a fault of no call, or one in a replayed call, halts nothing.
    ///
    /// ```
    /// use mfdk_rt::fault::{Call, Cause, Recorded, Stage};
    /// let call = Call {
    ///     stage: Stage::Process,
    ///     tick: 90,
    ///     last: Some([1; 16]),
    ///     applied: vec![],
    ///     count: 0,
    ///     replay: false,
    /// };
    /// let fault = Recorded {
    ///     cause: Cause::Signal(11),
    ///     call: Some(call),
    /// };
    /// assert_eq!(fault.halts(Some([1; 16])), Some(90));
    /// assert_eq!(fault.halts(Some([2; 16])), None);
    /// let mut replayed = fault.clone();
    /// replayed.call.as_mut().unwrap().replay = true;
    /// assert_eq!(replayed.halts(Some([1; 16])), None);
    /// let outside = Recorded {
    ///     cause: Cause::Signal(11),
    ///     call: None,
    /// };
    /// assert_eq!(outside.halts(Some([1; 16])), None);
    /// ```
    pub fn halts(&self, last: Option<Id>) -> Option<u64> {
        self.call
            .as_ref()
            .filter(|call| !call.replay && call.last == last)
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
    /// The file holds a call's fault: one an earlier run left, or one this
    /// run wrote, until [`Record::clear`].
    holds_call: AtomicBool,
    /// Writes of a call's fault under way.
    calls: AtomicUsize,
    /// Writes of a fault of no call, and clears, under way. A call's write
    /// waits for them, so it lands after them.
    others: AtomicUsize,
}

// SAFETY: a slot's buffer is written only through the `Armed` of the
// thread that holds the slot, which cannot leave that thread, while
// `ready` is unset, and read only on that thread, by its `InCall` or by a
// signal handler, while `ready` is set.
unsafe impl Sync for Record {}

impl Record {
    /// Opens the record at `path`, creating it empty, and reads the fault
    /// an earlier run recorded there. The record is kept until a fault
    /// overwrites it, which a fault of no call does only while it holds no
    /// call's fault, or [`Record::clear`] empties it. A sound record of
    /// another format, or with an unknown flag bit, is
    /// [`io::ErrorKind::Unsupported`].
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
            decode(&buf[..LEN]).map_err(|e| io::Error::new(io::ErrorKind::Unsupported, e))?
        } else {
            None
        };
        let record = Record {
            file,
            holds_call: AtomicBool::new(fault.as_ref().is_some_and(|f| f.call.is_some())),
            calls: AtomicUsize::new(0),
            others: AtomicUsize::new(0),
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
    /// signal stack for the thread unless it has one with room for the
    /// kernel's signal frame and the handler, so the handler can run after
    /// the stack overflowed. Off the per-call path: it allocates.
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
            replay: false,
            _altstack: altstack,
            _thread: PhantomData,
        })
    }

    /// Empties the record, so a later restart starts as usual. A call's
    /// fault written while it runs lands before it or after it, whole.
    ///
    /// Not inside a call entered on the calling thread: a fault in that
    /// call would wait for the clear it interrupted.
    pub fn clear(&self) -> io::Result<()> {
        loop {
            while self.calls.load(Ordering::SeqCst) != 0 {
                hint::spin_loop();
            }
            self.others.fetch_add(1, Ordering::SeqCst);
            if self.calls.load(Ordering::SeqCst) == 0 {
                break;
            }
            self.others.fetch_sub(1, Ordering::SeqCst);
        }
        self.holds_call.store(false, Ordering::SeqCst);
        let cleared = self.file.set_len(0);
        self.others.fetch_sub(1, Ordering::SeqCst);
        cleared
    }

    /// Writes a fault with `body` as its call, or [`NO_CALL`], to the
    /// record. Async-signal-safe: one `pwritev` and one `ftruncate`, and no
    /// lock; a call's write waits only for writes of no call and clears
    /// under way.
    ///
    /// A fault of no call leaves a call's fault in place, one the file
    /// holds or one being written: a replica halted at a call's tick that
    /// then faults in the runtime's own code still halts there on restart,
    /// rather than running the tick again.
    fn write(&self, body: &[u8; BODY], cause: Cause) -> io::Result<()> {
        if body[8] != 0 {
            self.calls.fetch_add(1, Ordering::SeqCst);
            while self.others.load(Ordering::SeqCst) != 0 {
                hint::spin_loop();
            }
            let written = self.put(body, cause);
            if written.is_ok() {
                self.holds_call.store(true, Ordering::SeqCst);
            }
            self.calls.fetch_sub(1, Ordering::SeqCst);
            return written;
        }
        self.others.fetch_add(1, Ordering::SeqCst);
        // `calls` first: a call's write that ends between the two loads
        // has set `holds_call` by then, and one that starts after the
        // first waits for this write.
        let kept = self.calls.load(Ordering::SeqCst) != 0 || self.holds_call.load(Ordering::SeqCst);
        let written = if kept { Ok(()) } else { self.put(body, cause) };
        self.others.fetch_sub(1, Ordering::SeqCst);
        written
    }

    /// Writes one record. Async-signal-safe.
    fn put(&self, body: &[u8; BODY], cause: Cause) -> io::Result<()> {
        let (signal, code) = match cause {
            Cause::Panic => (0, 1),
            Cause::Signal(signal) => (signal, 2),
            Cause::StackOverflow => (libc::SIGSEGV, 3),
        };
        let mut tail = [0; LEN - BODY];
        tail[0] = u8::try_from(signal).unwrap_or(u8::MAX);
        tail[1] = code;
        tail[2] = FORMAT;
        let sum = fnv(fnv(FNV, body), &tail[..3]);
        tail[3..].copy_from_slice(&sum.to_le_bytes());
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
    /// Every call entered is flagged [`Call::replay`].
    replay: bool,
    /// The alternate signal stack `arm` set up; dropped after the slot is
    /// freed.
    _altstack: Option<AltStack>,
    /// The slot belongs to the thread that armed it.
    _thread: PhantomData<*const ()>,
}

impl Armed<'_> {
    /// Flags each call entered on this slot from now on as a joiner's
    /// replay of a call the live timeline ran ([`Call::replay`]).
    pub fn replaying(&mut self) {
        self.replay = true;
    }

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
        encode(buf, (stage, self.replay), tick, last, applied);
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

/// An alternate signal stack `arm` mapped, a guard page below it, and the
/// one the thread had before, which it gets back when this drops.
struct AltStack {
    map: *mut libc::c_void,
    len: usize,
    page: usize,
    before: libc::stack_t,
}

impl AltStack {
    /// Sets up an alternate signal stack for the calling thread, unless the
    /// one it has holds the kernel's signal frame and the handler's.
    ///
    /// The kernel's documentation sizes a stack as `AT_MINSIGSTKSZ`, the
    /// most a signal frame takes on this CPU, plus `SIGSTKSZ` for the
    /// handler. std sizes its own as the larger of the two, so the handler
    /// gets what the frame leaves, which a large register state such as
    /// AVX-512's shrinks.
    fn set_up() -> io::Result<Option<AltStack>> {
        // SAFETY: a zeroed stack_t is valid.
        let mut now: libc::stack_t = unsafe { mem::zeroed() };
        // SAFETY: sigaltstack only writes the thread's current stack to
        // `now`.
        if unsafe { libc::sigaltstack(ptr::null(), &mut now) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let page = page_size();
        // SAFETY: getauxval reads the auxiliary vector; 0 if absent.
        let frame = unsafe { libc::getauxval(libc::AT_MINSIGSTKSZ) };
        let size = (usize::try_from(frame).unwrap_or(0) + libc::SIGSTKSZ).next_multiple_of(page);
        if now.ss_flags & libc::SS_DISABLE == 0 && now.ss_size >= size {
            return Ok(None);
        }
        let len = page + size;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK;
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        // SAFETY: a new anonymous mapping, owned by the returned value.
        let map = unsafe { libc::mmap(ptr::null_mut(), len, prot, flags, -1, 0) };
        if map == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let stack = AltStack {
            map,
            len,
            page,
            before: now,
        };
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
        // `drop` puts the thread's earlier stack back, then unmaps.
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
        // SAFETY: sigaltstack only reads `before` and writes `now`; the
        // stack it names is its owner's, which outlives the slot, and the
        // mapping is unmapped once the thread no longer uses it.
        unsafe {
            let mut now: libc::stack_t = mem::zeroed();
            if libc::sigaltstack(ptr::null(), &mut now) == 0 && now.ss_sp == self.sp() {
                libc::sigaltstack(&self.before, ptr::null_mut());
            }
            libc::munmap(self.map, self.len);
        }
    }
}

fn gettid() -> libc::pid_t {
    // SAFETY: gettid takes no arguments and cannot fail.
    unsafe { libc::gettid() }
}

/// The page size the kernel reports, or 4096 where it reports none.
pub(crate) fn page_size() -> usize {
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

fn encode(buf: &mut [u8; BODY], at: (Stage, bool), tick: u64, last: Option<Id>, applied: &[Id]) {
    let (stage, replay) = at;
    buf[..8].copy_from_slice(MAGIC);
    buf[8] = match stage {
        Stage::Reduce => 1,
        Stage::Derive => 2,
        Stage::Process => 3,
    };
    // Bit 0: `last` is set; bit 1: the call is a replay's.
    buf[9] = u8::from(last.is_some()) | u8::from(replay) << 1;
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

#[expect(
    clippy::disallowed_macros,
    reason = "the record is read at start, off RT"
)]
fn decode(buf: &[u8]) -> Result<Option<Recorded>, String> {
    let word = |at: usize| u64::from_le_bytes(buf[at..at + 8].try_into().expect("8 bytes"));
    if &buf[..8] != MAGIC || word(SUM) != fnv(FNV, &buf[..SUM]) {
        return Ok(None);
    }
    if buf[BODY + 2] != FORMAT {
        let found = buf[BODY + 2];
        return Err(format!(
            "fault record format {found} is not readable; this build reads {FORMAT}"
        ));
    }
    if buf[9] & !FLAGS != 0 {
        return Err(format!(
            "fault record flags {:#04x} hold a bit this build does not know",
            buf[9]
        ));
    }
    Ok(decode_known(buf))
}

/// Decodes a sound record of this build's format.
fn decode_known(buf: &[u8]) -> Option<Recorded> {
    let word = |at: usize| u64::from_le_bytes(buf[at..at + 8].try_into().expect("8 bytes"));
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
        last: (buf[9] & 1 == 1).then(|| id(18)),
        applied: (0..named).map(|i| id(IDS + 16 * i)).collect(),
        count,
        replay: buf[9] & 2 != 0,
    };
    Some(Recorded {
        cause,
        call: Some(call),
    })
}

/// The record the signal handler writes to.
static INSTALLED: AtomicPtr<Record> = AtomicPtr::new(ptr::null_mut());

/// The actions each of [`SIGNALS`] has had for a thread that holds no
/// slot: the one before [`install`], then each a handler set in its own
/// place. The one set last counts. An action set again takes the entry
/// that holds it, so a handler under SA_RESETHAND that sets itself again
/// each time uses two, its own and the default action; an action new past
/// [`ACTIONS`] entries is dropped.
/// An entry is written once, before it is published, so the handler reads
/// one without a lock.
struct Before {
    actions: [[UnsafeCell<libc::sigaction>; ACTIONS]; SIGNALS.len()],
    /// The entries written whole.
    written: [[AtomicBool; ACTIONS]; SIGNALS.len()],
    /// The next entry to write.
    taken: [AtomicUsize; SIGNALS.len()],
    /// One past the entry that counts; 0 while none does.
    latest: [AtomicUsize; SIGNALS.len()],
    /// The action before install had SA_RESTART, which the handler takes
    /// on, so a call it interrupts restarts as it would have.
    restart: [AtomicBool; SIGNALS.len()],
}

/// The actions [`Before`] keeps per signal.
const ACTIONS: usize = 4;

// SAFETY: an entry is written only by the `set` that took it, before
// `written` and `latest` publish it, and read only once published.
unsafe impl Sync for Before {}

static BEFORE: Before = Before {
    // SAFETY: a zeroed sigaction is valid.
    actions: [const { [const { UnsafeCell::new(unsafe { mem::zeroed() }) }; ACTIONS] };
        SIGNALS.len()],
    written: [const { [const { AtomicBool::new(false) }; ACTIONS] }; SIGNALS.len()],
    taken: [const { AtomicUsize::new(0) }; SIGNALS.len()],
    latest: [const { AtomicUsize::new(0) }; SIGNALS.len()],
    restart: [const { AtomicBool::new(false) }; SIGNALS.len()],
};

impl Before {
    /// The action of `SIGNALS[i]` that counts. Async-signal-safe.
    fn get(&self, i: usize) -> Option<libc::sigaction> {
        let latest = self.latest[i].load(Ordering::Acquire);
        // SAFETY: `latest` names an entry written whole and never again.
        latest
            .checked_sub(1)
            .map(|at| unsafe { *self.actions[i][at].get() })
    }

    /// Makes `to` the action of `SIGNALS[i]` that counts, in the entry
    /// that holds it or a new one, unless [`ACTIONS`] are taken.
    /// Async-signal-safe.
    fn set(&self, i: usize, to: libc::sigaction) {
        let held = (0..ACTIONS).find(|&at| {
            // SAFETY: an entry marked written is written whole and never
            // again.
            self.written[i][at].load(Ordering::Acquire)
                && same(unsafe { &*self.actions[i][at].get() }, &to)
        });
        let at = match held {
            Some(at) => at,
            None => {
                let at = self.taken[i].fetch_add(1, Ordering::Relaxed);
                if at >= ACTIONS {
                    return;
                }
                // SAFETY: `at` is this call's alone, and unpublished.
                unsafe { *self.actions[i][at].get() = to };
                self.written[i][at].store(true, Ordering::Release);
                at
            }
        };
        self.latest[i].store(at + 1, Ordering::Release);
    }
}

/// Whether `a` and `b` call the same handler with the same flags and mask.
/// The mask counts for the kernel's 64 signals only: glibc fills the rest
/// of a mask it reads back from memory it never set.
fn same(a: &libc::sigaction, b: &libc::sigaction) -> bool {
    // SAFETY: sigismember only reads the mask, and 1 to 64 are signals.
    let has = |action: &libc::sigaction, sig| unsafe { libc::sigismember(&action.sa_mask, sig) };
    (a.sa_sigaction, a.sa_flags) == (b.sa_sigaction, b.sa_flags)
        && (1..=64).all(|sig| has(a, sig) == has(b, sig))
}

/// The signals a fault in the function's code raises on its thread.
pub const SIGNALS: [libc::c_int; 5] = [
    libc::SIGSEGV,
    libc::SIGBUS,
    libc::SIGILL,
    libc::SIGFPE,
    libc::SIGABRT,
];

/// SIGABRT's place in [`SIGNALS`].
const ABORT: usize = 4;

/// Sets the handler of [`SIGNALS`]. On a thread holding a slot it writes
/// the entered call's fault, or a fault of no call outside one, and a
/// line to stderr for a stack overflow; the process then dies of the
/// signal with its default action.
///
/// On any other thread it writes nothing and passes the signal to the
/// action it had before, such as the handler std sets in a Rust `main` to
/// name a thread whose stack overflowed. A handler is called in its form,
/// with its mask, SA_NODEFER and SA_RESETHAND, on the stack this one runs
/// on; SA_RESTART is the one the action had at install. A signal ignored
/// before is ignored, unless the kernel raised it for a fault, which
/// kills; the default action kills. If the handler returns, this one is
/// set again for the signal, so the record stays armed, and an action the
/// handler set in its own place, as std's sets the default one, is what
/// such a thread gets from then on. While it runs, SIGABRT has its action
/// from before install, on every thread. A handler set after install
/// stays: SIGABRT's, and one that takes the signal on to this one.
///
/// The handler runs on the thread's alternate signal stack, which
/// [`Record::arm`] sizes for it on a thread holding a slot. A thread
/// without one keeps the stack it has: std's is the larger of `SIGSTKSZ`
/// and `AT_MINSIGSTKSZ`. A handler from before install that raises
/// another of [`SIGNALS`] there nests a second pass, with a second signal
/// frame, on that stack. std's does not hold two frames with AVX-512
/// state besides the handlers, and the kernel then kills the process with
/// SIGSEGV. No record is lost: a thread holding a slot never passes a
/// signal on.
///
/// A signal another process sent is no fault of the call it interrupts:
/// on a thread holding a slot it is not written, and the process dies of
/// its default action.
pub fn install(record: &'static Record) -> io::Result<()> {
    INSTALLED.store(ptr::from_ref(record).cast_mut(), Ordering::Release);
    for (i, sig) in SIGNALS.into_iter().enumerate() {
        // SAFETY: a zeroed sigaction is valid for the kernel to write.
        let mut before: libc::sigaction = unsafe { mem::zeroed() };
        // SAFETY: sigaction only writes the current action to `before`.
        if unsafe { libc::sigaction(sig, ptr::null(), &mut before) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // A second install finds its own handler, which it leaves.
        if before.sa_sigaction == ours(i).sa_sigaction {
            continue;
        }
        let restart = before.sa_flags & libc::SA_RESTART != 0;
        BEFORE.restart[i].store(restart, Ordering::Release);
        BEFORE.set(i, before);
        // SAFETY: the action is valid.
        if unsafe { libc::sigaction(sig, &ours(i), ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The action [`install`] sets for `SIGNALS[i]`.
fn ours(i: usize) -> libc::sigaction {
    // SAFETY: a zeroed sigaction is valid, and its mask is emptied below.
    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    action.sa_sigaction = on_fault
        as extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void)
        as libc::sighandler_t;
    // No SA_RESETHAND: a second thread faulting while the first one
    // writes runs the handler too.
    action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
    if BEFORE.restart[i].load(Ordering::Acquire) {
        action.sa_flags |= libc::SA_RESTART;
    }
    // SAFETY: sigemptyset writes only the mask.
    unsafe { libc::sigemptyset(&mut action.sa_mask) };
    action
}

fn default_action() -> libc::sigaction {
    // SAFETY: a zeroed sigaction is valid, and is SIG_DFL with no flags.
    unsafe { mem::zeroed() }
}

/// Passes a signal on a thread that holds no slot to the action
/// `SIGNALS[i]` has for such a thread, as the kernel would have. Returns
/// false for the default action, which the caller takes.
///
/// The handler runs on the alternate stack below this frame and
/// `on_fault`'s, so the two keep only what the call needs: `prepare` and
/// `set_again` hold the actions, in frames gone while it runs.
fn pass_on(i: usize, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) -> bool {
    let pass = match prepare(i, info) {
        ControlFlow::Continue(pass) => pass,
        ControlFlow::Break(passed) => return passed,
    };
    let sig = SIGNALS[i];
    // SAFETY: the handler is of the form its flags name, and gets what the
    // kernel would have passed it.
    unsafe {
        if pass.siginfo {
            let handler: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                mem::transmute(pass.handler);
            handler(sig, info, ctx);
        } else {
            let handler: extern "C" fn(libc::c_int) = mem::transmute(pass.handler);
            handler(sig);
        }
    }
    if pass.again {
        set_again(i, |left| left.sa_sigaction != ours(i).sa_sigaction);
    }
    // Passes on two threads can both find this handler SIGABRT's action,
    // and the first to end sets it back: kept as the earlier action, it
    // would call itself until the stack overflowed.
    if let Some(abort) = pass.abort {
        set_again(ABORT, |left| {
            left.sa_sigaction != ours(ABORT).sa_sigaction
                && (left.sa_sigaction, left.sa_flags) != abort
        });
    }
    true
}

/// The handler `pass_on` calls; whether this handler was the signal's
/// action as it arrived, so it is set again; and SIGABRT's action while
/// the handler runs, if this handler was SIGABRT's and gave way to it.
struct Pass {
    handler: libc::sighandler_t,
    siginfo: bool,
    again: bool,
    abort: Option<(libc::sighandler_t, libc::c_int)>,
}

/// Whether this handler is the action of `SIGNALS[i]`. Async-signal-safe.
fn is_ours(i: usize) -> bool {
    // SAFETY: a zeroed sigaction is valid for the kernel to write.
    let mut now: libc::sigaction = unsafe { mem::zeroed() };
    // SAFETY: sigaction only writes the current action to `now`.
    unsafe { libc::sigaction(SIGNALS[i], ptr::null(), &mut now) };
    now.sa_sigaction == ours(i).sa_sigaction
}

/// Readies the call of the handler `SIGNALS[i]` has for a thread without a
/// slot: SIGABRT's action and the mask as the kernel would have set them.
/// Breaks with what `pass_on` returns for any other action: false for the
/// default one, and for an ignored signal the kernel raised for a fault,
/// which kills even so.
///
/// Where a handler set after install is the action, of the signal or of
/// SIGABRT, it stays: one that took the signal on to this handler, kept as
/// the earlier action, would call itself until the stack overflowed.
#[inline(never)]
fn prepare(i: usize, info: *mut libc::siginfo_t) -> ControlFlow<bool, Pass> {
    let sig = SIGNALS[i];
    let Some(action) = BEFORE.get(i) else {
        return ControlFlow::Break(false);
    };
    match action.sa_sigaction {
        libc::SIG_DFL => return ControlFlow::Break(false),
        // SAFETY: with SA_SIGINFO the kernel passes a valid siginfo_t.
        libc::SIG_IGN => return ControlFlow::Break(unsafe { (*info).si_code } <= 0),
        _ => {}
    }
    if action.sa_flags & libc::SA_RESETHAND != 0 {
        BEFORE.set(i, default_action());
    }
    // A handler such as std's ends the process with abort(). Its SIGABRT
    // would put a second signal frame on this alternate stack if this
    // handler took it. std's stack does not hold two with AVX-512 state
    // besides the handlers, and the kernel then kills with SIGSEGV.
    let abort =
        (i != ABORT && is_ours(ABORT)).then(|| BEFORE.get(ABORT).unwrap_or_else(default_action));
    // SAFETY: zeroed sigset_t are valid; each call writes only what it is
    // passed. The mask stays until the handler returns: the kernel sets
    // the interrupted one again as this handler returns.
    unsafe {
        if let Some(abort) = &abort {
            libc::sigaction(libc::SIGABRT, abort, ptr::null_mut());
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &action.sa_mask, ptr::null_mut());
        if action.sa_flags & libc::SA_NODEFER != 0 && libc::sigismember(&action.sa_mask, sig) == 0 {
            let mut this: libc::sigset_t = mem::zeroed();
            libc::sigemptyset(&mut this);
            libc::sigaddset(&mut this, sig);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &this, ptr::null_mut());
        }
    }
    ControlFlow::Continue(Pass {
        handler: action.sa_sigaction,
        siginfo: action.sa_flags & libc::SA_SIGINFO != 0,
        again: is_ours(i),
        abort: abort.map(|abort| (abort.sa_sigaction, abort.sa_flags)),
    })
}

/// Sets this handler for `SIGNALS[i]` again, and keeps the action it
/// replaces for threads without a slot where `moved` says a handler set
/// it.
#[inline(never)]
fn set_again(i: usize, moved: impl FnOnce(&libc::sigaction) -> bool) {
    // SAFETY: a zeroed sigaction is valid for the kernel to write.
    let mut left: libc::sigaction = unsafe { mem::zeroed() };
    // SAFETY: the action is valid; sigaction is async-signal-safe.
    unsafe { libc::sigaction(SIGNALS[i], &ours(i), &mut left) };
    if moved(&left) {
        BEFORE.set(i, left);
    }
}

/// Writes the fault a signal on a thread holding `slot` raised, and a line
/// to stderr for a stack overflow.
#[inline(never)]
fn record_fault(record: &Record, slot: &Slot, sig: libc::c_int, info: *mut libc::siginfo_t) {
    // SAFETY: with SA_SIGINFO the kernel passes a valid siginfo_t.
    let (code, addr) = unsafe { ((*info).si_code, (*info).si_addr().addr()) };
    let [start, end] = slot.guard.each_ref().map(|at| at.load(Ordering::Relaxed));
    // A positive code: the kernel raised the signal for an access
    // at `addr`. A process can queue such a code only to itself.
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

/// Whether another process sent the signal, with `kill`, `tgkill` or
/// `sigqueue`: these codes carry the pid of the process that sent the
/// signal, and a signal the process sends itself, by `raise` and `abort`
/// as well, carries its own. Every other code reads as the process's
/// own: a fault the kernel raised, a source the process armed, or a
/// negative code other than `SI_TKILL`, such as `SI_TIMER`, that any
/// process allowed to signal this one queued with a pid of its choosing.
/// No pid is compared for these: `SI_ASYNCIO` holds the pid of the
/// process that started the I/O, and `SI_MESGQ` that of the process that
/// sent the message, often another one, so comparing it would drop a
/// notification the process armed. Async-signal-safe.
fn sent_from_outside(info: *mut libc::siginfo_t) -> bool {
    // SAFETY: with SA_SIGINFO the kernel passes a valid siginfo_t, which
    // holds a pid for these three codes; getpid cannot fail.
    unsafe {
        matches!(
            (*info).si_code,
            libc::SI_USER | libc::SI_TKILL | libc::SI_QUEUE
        ) && (*info).si_pid() != libc::getpid()
    }
}

extern "C" fn on_fault(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    let record = INSTALLED.load(Ordering::Acquire);
    // SAFETY: `install` stored a `&'static Record`.
    let record = unsafe { record.as_ref() };
    let tid = gettid();
    let held = record.and_then(|record| {
        let slot = record
            .slots
            .iter()
            .find(|s| s.tid.load(Ordering::Acquire) == tid);
        slot.map(|slot| (record, slot))
    });
    match held {
        // The action the signal had decides, as it would have without
        // this handler: std's names a thread whose stack overflowed.
        None => {
            if let Some(i) = SIGNALS.iter().position(|s| *s == sig)
                && pass_on(i, info, ctx)
            {
                return;
            }
        }
        // No fault of the call: a restart must not halt at its tick.
        Some(_) if sent_from_outside(info) => {}
        Some((record, slot)) => record_fault(record, slot, sig, info),
    }
    // The default action, then the signal again: it stays blocked while
    // the handler runs, and arrives as the handler returns.
    // SAFETY: the action is valid; sigaction and raise are
    // async-signal-safe.
    unsafe {
        libc::sigaction(sig, &default_action(), ptr::null_mut());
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

    // A sound record of another format or with a flag bit this build does
    // not know is refused, not read as none or with the bit ignored: an
    // older build rolled back to must not misread a newer record.
    #[test]
    fn a_record_of_another_format_or_an_unknown_flag_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fault");
        let (record, _) = Record::open(&path).unwrap();
        let mut armed = record.arm().unwrap();
        armed.enter(Stage::Process, 77, None, &[]).write().unwrap();
        let written = std::fs::read(&path).unwrap();
        for (at, value) in [(BODY + 2, FORMAT + 1), (9, 0b100)] {
            let mut bytes = written.clone();
            bytes[at] = value;
            let sum = fnv(FNV, &bytes[..SUM]);
            bytes[SUM..].copy_from_slice(&sum.to_le_bytes());
            std::fs::write(&path, &bytes).unwrap();
            let refused = Record::open(&path).err().expect("refused");
            assert_eq!(refused.kind(), io::ErrorKind::Unsupported, "{refused}");
        }
        std::fs::write(&path, &written).unwrap();
        assert!(reopen(&path).is_some(), "the record as written reads");
    }

    // A replay thread's call reads back flagged, beside its `last`, and so
    // halts nothing.
    #[test]
    fn a_replaying_slot_flags_each_call_it_enters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fault");
        let (record, _) = Record::open(&path).unwrap();
        let mut armed = record.arm().unwrap();
        armed.replaying();
        let entered = armed.enter(Stage::Process, 77, Some([9; 16]), &[]);
        entered.write().unwrap();
        let fault = reopen(&path).unwrap();
        let call = fault.call.as_ref().unwrap();
        assert!(call.replay);
        assert_eq!(call.last, Some([9; 16]));
        assert_eq!(fault.halts(Some([9; 16])), None);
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
            replay: false,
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

    // A replica halted at a call's tick that then faults in the runtime's
    // own code must still halt there on restart, not run the tick again.
    #[test]
    fn a_fault_of_no_call_keeps_a_calls_fault() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fault");
        let abort = Cause::Signal(libc::SIGABRT);
        let (record, _) = Record::open(&path).unwrap();
        record.write(&NO_CALL, abort).unwrap();
        assert_eq!(reopen(&path).unwrap().call, None, "an empty record");
        let mut armed = record.arm().unwrap();
        armed.enter(Stage::Process, 9, None, &[]).write().unwrap();
        record.write(&NO_CALL, abort).unwrap();
        assert_eq!(reopen(&path).unwrap().cause, Cause::Panic, "this run's");
        drop(armed);

        let (restarted, _) = Record::open(&path).unwrap();
        restarted.write(&NO_CALL, abort).unwrap();
        assert_eq!(reopen(&path).unwrap().cause, Cause::Panic, "a run before");
        restarted.clear().unwrap();
        restarted.write(&NO_CALL, abort).unwrap();
        assert_eq!(reopen(&path).unwrap().call, None, "cleared");
    }

    // Two slot threads faulting at once, one in a call and one outside:
    // the record keeps the call's fault whichever write starts first.
    #[test]
    fn a_fault_of_no_call_racing_a_calls_fault_keeps_the_call() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fault");
        let (record, _) = Record::open(&path).unwrap();
        for round in 0..200 {
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                s.spawn(|| {
                    let mut armed = record.arm().unwrap();
                    let call = armed.enter(Stage::Process, round, None, &[]);
                    start.wait();
                    call.write().unwrap();
                });
                start.wait();
                record
                    .write(&NO_CALL, Cause::Signal(libc::SIGABRT))
                    .unwrap();
            });
            let fault = reopen(&path).unwrap();
            assert_eq!(fault.cause, Cause::Panic, "round {round}");
            record.clear().unwrap();
        }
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

    /// Fills the stack below the caller's frame with `fill`.
    #[inline(never)]
    fn dirty(fill: u8) {
        hint::black_box([fill; 4096]);
    }

    /// The action of `sig`, read back from below a stack holding `fill`.
    #[inline(never)]
    fn read_back(sig: libc::c_int, fill: u8) -> libc::sigaction {
        dirty(fill);
        // SAFETY: a zeroed sigaction is valid for the kernel to write.
        let mut now: libc::sigaction = unsafe { mem::zeroed() };
        // SAFETY: sigaction only writes the current action to `now`.
        assert_eq!(unsafe { libc::sigaction(sig, ptr::null(), &mut now) }, 0);
        now
    }

    // install keeps an action it reads back, and the handler reads back an
    // action set again on another stack. glibc fills a read-back's mask
    // past the kernel's signals from whatever that stack held, so with the
    // whole mask compared the same action could take a new entry each time.
    #[test]
    fn an_action_read_back_twice_is_the_same() {
        // SAFETY: a zeroed sigaction is valid; the set calls write only
        // the mask; the action ignores a signal nothing sends.
        let before = unsafe {
            let mut set: libc::sigaction = mem::zeroed();
            set.sa_sigaction = libc::SIG_IGN;
            set.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut set.sa_mask);
            libc::sigaddset(&mut set.sa_mask, libc::SIGUSR1);
            let mut before: libc::sigaction = mem::zeroed();
            assert_eq!(libc::sigaction(libc::SIGUSR2, &set, &mut before), 0);
            before
        };
        let first = read_back(libc::SIGUSR2, 0x00);
        let again = read_back(libc::SIGUSR2, 0xff);
        assert!(same(&first, &again));
        let mut other = again;
        // SAFETY: sigaddset writes only the mask.
        unsafe { libc::sigaddset(&mut other.sa_mask, libc::SIGUSR2) };
        assert!(!same(&first, &other));
        // SAFETY: `before` was read back from the kernel.
        assert_eq!(
            unsafe { libc::sigaction(libc::SIGUSR2, &before, ptr::null_mut()) },
            0
        );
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
