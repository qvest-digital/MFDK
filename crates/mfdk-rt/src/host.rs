//! What the hosts share: the signal state a step runs on, a class-3
//! replica's step around it, and the scheduling class of the threads
//! that run it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mfdk_describe::signal::Snapshot;
use mfdk_describe::tick::{Entry, Outcome, Tick};

use crate::donor::Copier;
use crate::handoff::Taker;

/// The signal state of a function, the `self` of its `process`, built
/// with `Default` before the first tick. Its `process` calls the entry
/// point `#[mfdk::function]` emits, so a pull loop runs the compiled
/// `process` golden mode runs.
#[derive(Debug, Default)]
pub struct Signal<F>(F);

impl<F: Entry> Signal<F> {
    pub fn process(&mut self, t: &mut Tick<'_>, p: &F::Params) -> Outcome {
        self.0.mfdk_process(t, p)
    }

    /// The state as a [`Snapshot`], when the function's type derives it.
    pub fn snapshot(&mut self) -> Option<&mut dyn Snapshot> {
        self.0.mfdk_signal()
    }
}

/// A class-3 replica's tick-thread side of the join: the copy of its
/// signal state a donor makes between two ticks, and the hand-off a
/// joiner takes the replayed state over (`docs/concepts/joins.md`).
///
/// ```text
/// tick k, built:      copy the state after k - 1 if a request admits it,
///                     then process
/// tick k, not built:  ask the hand-off slot for k: taken -> built, then
///                     process; else Suspect, process not run
/// ```
///
/// Until the hand-off the tick thread still takes each tick's params and
/// drops the slots below it, so the reducer never waits on it.
pub struct Class3<S> {
    pub copier: Copier,
    pub taker: Taker<S>,
    /// The state as a [`Snapshot`]; `None` copies nothing.
    pub snapshot: fn(&mut S) -> Option<&mut dyn Snapshot>,
    /// Whether the state is the set's: from the start on the replica that
    /// started the set, from the hand-off on a joiner. Read off RT.
    pub built: Arc<AtomicBool>,
}

/// Why a joiner's tick before the hand-off is withheld: it has no state
/// of the set's to run it on.
pub const JOINING: &str = "no state before the hand-off";

impl<S> Class3<S> {
    /// Tick `tick`, which starts at `start`, TAI ns, on `state`:
    /// `process` runs it once the state is the set's. Never waits, and
    /// allocates and frees nothing.
    pub fn step(
        &mut self,
        state: &mut Box<S>,
        tick: u64,
        start: u64,
        process: impl FnOnce(&mut S) -> Outcome,
    ) -> Outcome {
        if self.built.load(Ordering::Relaxed) {
            if let (Some(k0), Some(s)) = (tick.checked_sub(1), (self.snapshot)(state)) {
                self.copier.copy(k0, start, s);
            }
        } else if self.taker.take(tick, state) {
            self.built.store(true, Ordering::Release);
        } else {
            return Outcome::Suspect(JOINING);
        }
        process(state)
    }
}

/// The lowest priority of the default band, the soft-rt clock threads'.
pub const BAND_LOW: i32 = 41;
/// The highest priority of the default band, the contact thread's.
pub const BAND_HIGH: i32 = 49;

/// The SCHED_FIFO priority of the hard-rt tick thread of the domain of
/// rank `rank`, 0 for the shortest period: rate-monotonic, two steps a
/// rank, never below the band.
///
/// ```
/// use mfdk_rt::host::tick_priority;
/// assert_eq!((tick_priority(0), tick_priority(1), tick_priority(9)), (49, 47, 41));
/// ```
pub fn tick_priority(rank: u32) -> i32 {
    let step = rank.saturating_mul(2).min((BAND_HIGH - BAND_LOW) as u32) as i32;
    BAND_HIGH - step
}

/// How the calling thread runs after [`run_fifo`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Fifo(i32),
    /// The kernel refused SCHED_FIFO with this errno; the thread stays
    /// SCHED_OTHER, a degraded step that is reported.
    Other {
        errno: i32,
    },
}

/// Moves the calling thread to SCHED_FIFO at `priority`, or leaves it
/// SCHED_OTHER and says why.
pub fn run_fifo(priority: i32) -> Class {
    let param = libc::sched_param {
        sched_priority: priority,
    };
    // SAFETY: pthread_self names the calling thread, and `param` is a
    // valid sched_param for the call, which only reads it.
    match unsafe { libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param) } {
        0 => Class::Fifo(priority),
        errno => Class::Other { errno },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{donor, handoff};

    fn class3(built: bool) -> (Class3<Vec<u8>>, donor::Donor, handoff::Giver<Vec<u8>>) {
        let (donor, copier) = donor::donor(64);
        let (giver, taker) = handoff::slot();
        let class3 = Class3 {
            copier,
            taker,
            snapshot: |s| Some(s),
            built: Arc::new(AtomicBool::new(built)),
        };
        (class3, donor, giver)
    }

    // A replica whose state is the set's copies it between two ticks for
    // a donor's request, the state after the tick before, then runs the
    // tick.
    #[test]
    fn a_built_replica_copies_its_state_before_the_next_tick() {
        let (mut c, mut donor, _giver) = class3(true);
        let mut state = Box::new(vec![1u8]);
        assert!(donor.request(40));
        let ran = |s: &mut Vec<u8>| {
            s.push(s.len() as u8 + 1);
            Outcome::Write
        };
        assert_eq!(c.step(&mut state, 4, 20, ran), Outcome::Write);
        assert!(donor.copied().is_none(), "tick 4 starts before the horizon");
        assert_eq!(c.step(&mut state, 5, 40, ran), Outcome::Write);
        let copied = donor.copied().unwrap().unwrap();
        let mut held: Vec<u8> = vec![];
        mfdk_describe::signal::restore(&mut held, copied.bytes).unwrap();
        assert_eq!((copied.k0, copied.next, held), (4, 40, vec![1, 2]));
        assert_eq!(*state, [1, 2, 3]);
    }

    // A joiner runs no tick on its own state: each is withheld as this
    // replica's alone until the tick the replay offered its state for,
    // which runs on that state.
    #[test]
    fn a_joiner_runs_ticks_only_from_the_hand_off() {
        let (mut c, mut donor, mut giver) = class3(false);
        assert!(donor.request(0));
        let mut state = Box::new(vec![]);
        let ran = |s: &mut Vec<u8>| {
            s.push(9);
            Outcome::Write
        };
        assert_eq!(c.step(&mut state, 6, 60, ran), Outcome::Suspect(JOINING));
        giver.offer(8, Box::new(vec![7]));
        assert_eq!(c.step(&mut state, 7, 70, ran), Outcome::Suspect(JOINING));
        assert!(!c.built.load(Ordering::Acquire));
        assert_eq!(c.step(&mut state, 8, 80, ran), Outcome::Write);
        assert!(c.built.load(Ordering::Acquire));
        assert_eq!(*state, [7, 9]);
        assert!(matches!(giver.answer(), Some(handoff::Answer::Taken(old)) if old.is_empty()));
        assert!(
            donor.copied().is_none(),
            "nothing copied before the hand-off"
        );
        c.step(&mut state, 9, 90, ran);
        assert_eq!(donor.copied().unwrap().unwrap().k0, 8);
    }

    #[test]
    fn faster_domains_take_higher_priorities_within_the_band() {
        let ranks: Vec<i32> = (0..6).map(tick_priority).collect();
        assert_eq!(ranks, [49, 47, 45, 43, 41, 41]);
        assert_eq!(tick_priority(u32::MAX), BAND_LOW);
    }

    /// The calling thread's policy and priority.
    fn current() -> (i32, i32) {
        let mut policy = 0;
        let mut param = libc::sched_param { sched_priority: 0 };
        // SAFETY: both out-pointers are valid for the call.
        let status =
            unsafe { libc::pthread_getschedparam(libc::pthread_self(), &mut policy, &mut param) };
        assert_eq!(status, 0, "pthread_getschedparam on the calling thread");
        (policy, param.sched_priority)
    }

    // The class reported is the class the thread runs, and FIFO wherever
    // the RT priority limit admits the priority. CI raises the limit, so
    // the FIFO branch runs there.
    #[test]
    fn a_thread_runs_the_class_it_reports() {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is a valid out-pointer for the call.
        let status = unsafe { libc::getrlimit(libc::RLIMIT_RTPRIO, &mut limit) };
        assert_eq!(status, 0, "getrlimit RLIMIT_RTPRIO");
        let priority = tick_priority(0);
        let admitted = limit.rlim_cur >= priority as libc::rlim_t;
        std::thread::spawn(move || match run_fifo(priority) {
            Class::Fifo(p) => assert_eq!(current(), (libc::SCHED_FIFO, p)),
            Class::Other { errno } => {
                assert!(!admitted, "refused within RLIMIT_RTPRIO: errno {errno}");
                assert_eq!(errno, libc::EPERM);
                assert_eq!(current().0, libc::SCHED_OTHER);
            }
        })
        .join()
        .unwrap();
    }
}
