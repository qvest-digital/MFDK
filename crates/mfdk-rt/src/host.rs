//! What the hosts share: the signal state a step runs on, a class-3
//! replica's step around it, and the scheduling class of the threads
//! that run it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mfdk_describe::signal::Snapshot;
use mfdk_describe::tick::{Entry, Outcome, Tick};

use crate::donor::Copier;
use crate::handoff::Taker;
use crate::hard::Step;

/// The signal state of a function, the `self` of its `process`, built
/// with `Default` before the first tick. Its `process` calls the entry
/// point `#[mfdk::function]` emits, so a pull loop runs the compiled
/// `process` golden mode runs.
/// On a class-3 replica each hard-rt tick runs through its [`Class3`]
/// ([`Signal::class3`]).
pub struct Signal<F> {
    state: Box<F>,
    class3: Option<Class3<F>>,
}

impl<F: Default> Default for Signal<F> {
    fn default() -> Self {
        Signal {
            state: Box::default(),
            class3: None,
        }
    }
}

impl<F: Entry> Signal<F> {
    pub fn process(&mut self, t: &mut Tick<'_>, p: &F::Params) -> Outcome {
        self.state.mfdk_process(t, p)
    }

    /// The state as a [`Snapshot`], when the function's type derives it.
    pub fn snapshot(&mut self) -> Option<&mut dyn Snapshot> {
        self.state.mfdk_signal()
    }
}

impl<F> Signal<F> {
    /// The signal with its state in a box allocated while the old one
    /// still holds it, so the state lies at another address whatever the
    /// allocator hands out. A state that did not move panics with both
    /// addresses.
    #[doc(hidden)]
    pub fn moved(self) -> Self {
        let from: *const F = &*self.state;
        let state = Box::write(Box::new_uninit(), *self.state);
        let to: *const F = &*state;
        assert!(
            size_of::<F>() == 0 || from != to,
            "the state did not move: {from:p} and {to:p}"
        );
        Signal { state, ..self }
    }
}

impl<F: Default> Signal<F> {
    /// A class-3 replica's state, which runs each tick as
    /// [`Class3Step`] does.
    pub fn class3(class3: Class3<F>) -> Self {
        Signal {
            class3: Some(class3),
            ..Signal::default()
        }
    }
}

impl<F: Entry> Step<F::Params> for Signal<F> {
    fn process(&mut self, tick: u64, t: &mut Tick<'_>, p: &F::Params) -> Outcome {
        match &mut self.class3 {
            Some(class3) => class3.step(&mut self.state, tick, |f| f.mfdk_process(t, p)),
            None => self.state.mfdk_process(t, p),
        }
    }

    fn settled(&mut self, tick: u64, next: u64) {
        if let Some(class3) = &mut self.class3 {
            class3.copy(&mut self.state, tick, next);
        }
    }
}

/// A class-3 replica's tick-thread side of the join: the copy of its
/// signal state a donor makes between two ticks, and the hand-off a
/// joiner takes the replayed state over (`docs/concepts/joins.md`).
///
/// ```text
/// tick k, a reset plan's state for k: take it, close the hand-off
///                     slot -> built, then process
/// tick k, built:      process
/// tick k, not built:  ask the hand-off slot for k: taken -> built, then
///                     process; else Suspect, process not run
/// after tick k:       built: copy the state after k if a request admits
///                     the start of k + 1
/// ```
///
/// Until the hand-off the tick thread still takes each tick's params and
/// drops the slots below it, so the reducer never waits on it.
pub struct Class3<S> {
    pub copier: Copier,
    pub taker: Taker<S>,
    /// The `Default` signal state a reset plan swaps in at its tick, from
    /// the reducer, which drops the state it replaces.
    pub reset: Taker<S>,
    /// The state as a [`Snapshot`]; `None` copies nothing.
    pub snapshot: fn(&mut S) -> Option<&mut dyn Snapshot>,
    /// Whether the state is the set's: from the start on the replica that
    /// started the set, from a reset plan's tick on a replica that held
    /// the plan in time, from the hand-off on a joiner. Read on the tick
    /// thread, and off RT by the contact and the decider.
    pub built: Arc<AtomicBool>,
}

/// Why a joiner's tick before the hand-off is withheld: it has no state
/// of the set's to run it on.
pub const JOINING: &str = "no state before the hand-off";

impl<S> Class3<S> {
    /// Tick `tick` on `state`: `process` runs it once the state is the
    /// set's. A reset plan's state for `tick` replaces `state`, built or
    /// not, and closes the hand-off, so no replay begun before the plan
    /// hands one over. Never waits, and allocates and frees nothing.
    pub fn step(
        &mut self,
        state: &mut Box<S>,
        tick: u64,
        process: impl FnOnce(&mut S) -> Outcome,
    ) -> Outcome {
        if self.reset.take(tick, state) {
            self.taker.close();
            self.built.store(true, Ordering::Release);
        } else if !self.built.load(Ordering::Relaxed) {
            if !self.taker.take(tick, state) {
                return Outcome::Suspect(JOINING);
            }
            self.built.store(true, Ordering::Release);
        }
        process(state)
    }

    /// Copies `state`, the state after tick `k0`, for a donor's request
    /// whose horizon `next`, the start of tick `k0 + 1`, reached, once the
    /// state is the set's. Run once tick `k0` has settled
    /// ([`Step::settled`]), so the copy delays no commit of tick `k0`; tick
    /// `k0 + 1` computes from its end, within its latency bound for a copy
    /// admission bounds
    /// ([`mfdk_describe::descriptor::Admission::check_copy`]). Allocates
    /// and frees nothing.
    pub fn copy(&mut self, state: &mut S, k0: u64, next: u64) {
        if self.built.load(Ordering::Relaxed)
            && let Some(s) = (self.snapshot)(state)
        {
            self.copier.copy(k0, next, s);
        }
    }
}

/// A class-3 replica's ticks on its signal state for
/// [`crate::hard::run_step`]: [`Class3::step`] runs each tick through
/// `process`, and [`Class3::copy`] runs after it.
pub struct Class3Step<S, F> {
    pub class3: Class3<S>,
    pub state: Box<S>,
    pub process: F,
}

impl<S, P, F> Step<P> for Class3Step<S, F>
where
    F: FnMut(&mut S, &mut Tick<'_>, &P) -> Outcome,
{
    fn process(&mut self, tick: u64, t: &mut Tick<'_>, p: &P) -> Outcome {
        let process = &mut self.process;
        self.class3
            .step(&mut self.state, tick, |s| process(s, t, p))
    }

    fn settled(&mut self, tick: u64, next: u64) {
        self.class3.copy(&mut self.state, tick, next);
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

    // Golden mode's perturbation runs the state at another address on
    // every tick, with its content unchanged.
    #[test]
    fn a_moved_signal_holds_its_state_elsewhere() {
        let mut signal = Signal::<u64>::default();
        *signal.state = 7;
        let from: *const u64 = &*signal.state;
        let signal = signal.moved();
        assert_ne!(from, &*signal.state as *const u64);
        assert_eq!(*signal.state, 7);
    }

    // A zero-sized state has no address of its own, so it moves without
    // the check that it lies elsewhere.
    #[test]
    fn a_moved_signal_of_a_zero_sized_state_does_not_panic() {
        let signal = Signal::<()>::default();
        let _ = signal.moved();
    }

    type Givers = (handoff::Giver<Vec<u8>>, handoff::Giver<Vec<u8>>);

    /// A class-3 step, its donor, and the givers of its hand-off and of
    /// its reset plans.
    fn class3(built: bool) -> (Class3<Vec<u8>>, donor::Donor, Givers) {
        let (donor, copier) = donor::donor(64);
        let (giver, taker) = handoff::slot();
        let (plans, reset) = handoff::slot();
        let class3 = Class3 {
            copier,
            taker,
            reset,
            snapshot: |s| Some(s),
            built: Arc::new(AtomicBool::new(built)),
        };
        (class3, donor, (giver, plans))
    }

    // A replica whose state is the set's copies it after a tick for a
    // donor's request whose horizon the next tick's start reached: the
    // state after that tick, before the next one runs.
    #[test]
    fn a_built_replica_copies_its_state_after_the_tick_before_the_horizon() {
        let (mut c, mut donor, _giver) = class3(true);
        let mut state = Box::new(vec![1u8]);
        assert!(donor.request(40));
        let ran = |s: &mut Vec<u8>| {
            s.push(s.len() as u8 + 1);
            Outcome::Write
        };
        assert_eq!(c.step(&mut state, 3, ran), Outcome::Write);
        c.copy(&mut state, 3, 20);
        assert!(donor.copied().is_none(), "tick 4 starts before the horizon");
        assert_eq!(c.step(&mut state, 4, ran), Outcome::Write);
        c.copy(&mut state, 4, 40);
        let copied = donor.copied().unwrap().unwrap();
        let mut held: Vec<u8> = vec![];
        mfdk_describe::signal::restore(&mut held, copied.bytes).unwrap();
        assert_eq!((copied.k0, copied.next, held), (4, 40, vec![1, 2, 3]));
        assert_eq!(c.step(&mut state, 5, ran), Outcome::Write);
        assert_eq!(*state, [1, 2, 3, 4]);
    }

    // A joiner runs no tick on its own state and copies none: each tick is
    // withheld as this replica's alone until the tick the replay offered
    // its state for, which runs on that state.
    #[test]
    fn a_joiner_runs_ticks_only_from_the_hand_off() {
        let (mut c, mut donor, (mut giver, _)) = class3(false);
        assert!(donor.request(0));
        let mut state = Box::new(vec![]);
        let ran = |s: &mut Vec<u8>| {
            s.push(9);
            Outcome::Write
        };
        assert_eq!(c.step(&mut state, 6, ran), Outcome::Suspect(JOINING));
        c.copy(&mut state, 6, 70);
        giver.offer(8, Box::new(vec![7]));
        assert_eq!(c.step(&mut state, 7, ran), Outcome::Suspect(JOINING));
        c.copy(&mut state, 7, 80);
        assert!(!c.built.load(Ordering::Acquire));
        assert!(
            donor.copied().is_none(),
            "nothing copied before the hand-off"
        );
        assert_eq!(c.step(&mut state, 8, ran), Outcome::Write);
        assert!(c.built.load(Ordering::Acquire));
        assert_eq!(*state, [7, 9]);
        assert!(matches!(giver.answer(), Some(handoff::Answer::Taken(old)) if old.is_empty()));
        c.copy(&mut state, 8, 90);
        assert_eq!(donor.copied().unwrap().unwrap().k0, 8);
    }

    // A reset plan's state replaces the one a replica runs on at the
    // plan's tick, built or not: a replica built from its start and a
    // joiner both run that tick on the plan's state alone, and a replay
    // begun before it hands nothing over.
    #[test]
    fn a_reset_plan_swaps_in_its_state_at_its_tick_built_or_not() {
        let ran = |s: &mut Vec<u8>| {
            s.push(9);
            Outcome::Write
        };
        for built in [true, false] {
            let (mut c, _donor, (giver, mut plans)) = class3(built);
            let mut state = Box::new(vec![1]);
            plans.offer(8, Box::new(vec![]));
            let before = c.step(&mut state, 7, ran);
            assert_eq!(before == Outcome::Write, built, "{built}");
            assert_eq!(c.step(&mut state, 8, ran), Outcome::Write, "{built}");
            assert_eq!(*state, [9], "{built}");
            assert!(c.built.load(Ordering::Acquire), "{built}");
            assert!(matches!(plans.answer(), Some(handoff::Answer::Taken(_))));
            assert!(giver.closed(), "{built}");
        }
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
