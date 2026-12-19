//! A replica's tick thread under a fault in `process`: a panic halts its
//! processing at that tick, with no exit and no fault record, and the
//! thread runs `process` again only where the replica's commands no longer
//! halt it. A fatal signal in `process` is recorded with the call it was
//! raised in: the tick, the command applied last before it and those the
//! tick applied, which the reducer hands the thread over a ring.
//!
//! ```text
//! reducer                                tick thread
//!   last command, then the tick's -->      the latest at or before the
//!   commands, on a change                    tick
//!
//! tick thread                            decider, off RT
//!   halted at the tick? -> skip it         faults ring -> Commands::halt,
//!   enter the call in the fault record       drops the panic's payload
//!   process                                Commands::halt_intervals
//!   a panic: halt here, push the tick        -> HaltView, on a change
//!     and its payload -> faults ring
//!   a skipped or faulted tick -> skips ring -> the fence -> the decider,
//!     which withholds it
//! ```
//!
//! The view the tick thread reads can lag the commands by a publish, so
//! the fence hands the decider every tick the thread skipped, and the
//! decider withholds it whatever the commands say. Such a tick is also
//! [`Outcome::Suspect`], which the lane never commits.

use std::any::Any;
use std::mem;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mfdk_describe::tick::Outcome;
use mfdk_rt::fault::{APPLIED, Armed, Id, InCall, Record, Stage};
use mfdk_rt::halt::{HaltView, Halts};
use mfdk_rt::ring::{Consumer, Producer};

/// What `process` is taken to have returned for a tick the thread skipped
/// or that panicked.
pub const HALTED: Outcome = Outcome::Suspect("halted at a fault");

/// A panic's payload, dropped by the decider off RT.
pub type Payload = Box<dyn Any + Send>;

/// The commands the tick at boundary `start` applies, from the reducer to
/// the tick thread: the one applied last before it, the first [`APPLIED`]
/// it applies and the one it applies last. A later tick that applies none
/// runs after `after`.
#[derive(Clone, Copy)]
pub struct Applied {
    pub start: u64,
    pub last: Option<Id>,
    pub after: Option<Id>,
    pub ids: [Id; APPLIED],
    pub count: usize,
}

impl Default for Applied {
    fn default() -> Applied {
        Applied {
            start: 0,
            last: None,
            after: None,
            ids: [[0; 16]; APPLIED],
            count: 0,
        }
    }
}

impl Applied {
    /// The command applied last before the tick at `start`, at or after
    /// this one's, and those it applies.
    fn at(&self, start: u64) -> (Option<Id>, &[Id]) {
        if start == self.start {
            (self.last, &self.ids[..self.count.min(APPLIED)])
        } else {
            (self.after, &[])
        }
    }
}

/// The tick thread's side of a fault in `process`.
pub struct Catch {
    record: &'static Record,
    view: Arc<HaltView>,
    /// The last whole read of the view.
    last: Halts,
    faults: Producer<(u64, Payload)>,
    skips: Producer<u64>,
    applied: Consumer<Applied>,
    /// The latest of `applied` at or before the tick, and the next one.
    told: Applied,
    next: Option<Applied>,
    /// The tick this thread faulted at, halted here until the decider has
    /// the commands halted there.
    faulted: Option<u64>,
    /// Whether the last call halted its tick, shared with the donor
    /// thread ([`Catch::halted_flag`]).
    halted: Arc<AtomicBool>,
}

impl Catch {
    /// The catch of a tick thread that enters its calls in `record`, reads
    /// the halt from `view` and the commands each tick applies from
    /// `applied`, and hands its faults and skipped ticks to the decider.
    pub fn new(
        record: &'static Record,
        view: Arc<HaltView>,
        (faults, skips): (Producer<(u64, Payload)>, Producer<u64>),
        applied: Consumer<Applied>,
    ) -> Catch {
        Catch {
            record,
            view,
            last: Halts::default(),
            faults,
            skips,
            applied,
            told: Applied::default(),
            next: None,
            faulted: None,
            halted: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The record's slot for the calling thread, the tick thread.
    pub fn arm(&self) -> std::io::Result<Armed<'static>> {
        self.record.arm()
    }

    /// Runs `process` for the tick at boundary `start`, entered as a call
    /// on `armed`, so a fatal signal in it is recorded, unless processing
    /// halts there: then `process` does not run and the tick is
    /// [`HALTED`]. A panic in `process` halts processing at `start`, with
    /// no exit; the decider learns of it through the faults ring. Either
    /// way the tick goes on the skips ring for the fence. Allocates nothing
    /// but on a panic, and frees nothing.
    pub fn call(
        &mut self,
        armed: &mut Armed<'_>,
        start: u64,
        process: impl FnOnce() -> Outcome,
    ) -> Outcome {
        self.take_applied(start);
        if !self.halts(start) {
            let in_call = self.enter(armed, start);
            let caught = catch_unwind(AssertUnwindSafe(process));
            drop(in_call);
            match caught {
                Ok(outcome) => {
                    self.halted.store(false, Ordering::Release);
                    return outcome;
                }
                Err(payload) => {
                    self.faulted = Some(start);
                    // The latch lets `process` run again only after the
                    // decider took this fault, so at most one is in the
                    // ring. A lost one would halt here for good.
                    let pushed = self.faults.push((start, payload));
                    debug_assert!(pushed.is_ok(), "a second fault in the ring");
                    if let Err(lost) = pushed {
                        mem::forget(lost);
                    }
                }
            }
        }
        // A full ring drops the newest skip. The lane withholds that tick
        // all the same, as HALTED is Suspect, but the decider is not told:
        // where the commands no longer halt the tick, it takes it as
        // processed. The ring holds 64 skips and each fence ask takes off
        // those up to its tick, so it fills only once 64 skipped ticks in
        // a row reach no fence ask.
        let _ = self.skips.push(start);
        self.halted.store(true, Ordering::Release);
        HALTED
    }

    /// Enters the `process` call of the tick at boundary `start` on
    /// `armed`, with the commands the reducer told the thread of for it,
    /// until the returned call drops. Allocates nothing.
    pub fn enter<'a>(&mut self, armed: &'a mut Armed<'_>, start: u64) -> InCall<'a> {
        self.take_applied(start);
        let (last, ids) = self.told.at(start);
        armed.enter(Stage::Process, start, last, ids)
    }

    /// Takes what the reducer told of the ticks up to `start` off the
    /// ring, so it never fills while ticks halt.
    fn take_applied(&mut self, start: u64) {
        while let Some(applied) = self.next.take().or_else(|| self.applied.pop()) {
            if applied.start > start {
                self.next = Some(applied);
                break;
            }
            self.told = applied;
        }
    }

    /// Whether the last [`Catch::call`] halted its tick: a panic, or the
    /// commands halt there. The state is then none a donor copies.
    pub fn halted(&self) -> bool {
        self.halted.load(Ordering::Acquire)
    }

    /// What [`Catch::halted`] reads, for a thread beside the tick thread:
    /// a donor answers no core request while it is set.
    pub fn halted_flag(&self) -> Arc<AtomicBool> {
        self.halted.clone()
    }

    /// Whether processing halts at `start`: halted since this thread's
    /// fault until the decider took it in and a whole read shows its halt,
    /// else as the last whole read of the view says.
    fn halts(&mut self, start: u64) -> bool {
        // Before the read: a take seen here is in any whole read after it.
        let took = self.faulted.is_some_and(|at| self.view.took(at));
        let read = self.view.read();
        if let Some(halts) = read {
            self.last = halts;
        }
        if self.faulted.is_some() {
            if !took || read.is_none() {
                return true;
            }
            self.faulted = None;
        }
        self.last.halts(start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mfdk_rt::ring::ring;

    // A panic halts the thread at its tick at once: no later tick runs
    // `process` before the decider took the fault in, whatever the view
    // said before. Once the commands halt from that tick and retry at a
    // later one, the thread runs `process` there again. Every tick it did
    // not run goes to the fence, and the panic writes no record.
    #[test]
    fn a_panic_halts_processing_at_its_tick_until_the_commands_resume_it() {
        let dir = tempfile::tempdir().unwrap();
        let (record, _) = Record::open(&dir.path().join("fault")).unwrap();
        let record: &'static Record = Box::leak(Box::new(record));
        let view = Arc::new(HaltView::default());
        let (tx, mut rx) = ring(4);
        let (skip, mut skips) = ring(8);
        let (_applied, applied) = ring(1);
        let mut catch = Catch::new(record, view.clone(), (tx, skip), applied);
        let mut armed = catch.arm().unwrap();
        let ran = std::cell::Cell::new(0);
        let mut tick = |catch: &mut Catch, start: u64, panics: bool| {
            catch.call(&mut armed, start, || {
                ran.set(ran.get() + 1);
                assert!(!panics, "the function's own panic");
                Outcome::Write
            })
        };
        assert_eq!(tick(&mut catch, 10, false), Outcome::Write);
        assert_eq!(tick(&mut catch, 20, true), HALTED);
        assert_eq!(rx.pop().map(|(at, _)| at), Some(20));
        assert_eq!(tick(&mut catch, 30, false), HALTED);
        assert_eq!(ran.get(), 2, "halted before the decider knew");
        assert_eq!(Record::open(&dir.path().join("fault")).unwrap().1, None);

        view.publish(Halts::new([Some((20, 40)), None]), Some(20));
        assert_eq!(tick(&mut catch, 30, false), HALTED);
        assert_eq!(tick(&mut catch, 40, false), Outcome::Write);
        assert_eq!(ran.get(), 3);
        let skipped: Vec<u64> = std::iter::from_fn(|| skips.pop()).collect();
        assert_eq!(skipped, [20, 30, 30]);
    }
}
