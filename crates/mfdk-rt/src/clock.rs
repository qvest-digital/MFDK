//! The clock a host reads and sleeps on: libmxl's TAI clock in a process,
//! and the detection of its steps on a scheduler.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use mfdk_time::{Mxl, Reading, Steps};

/// TAI nanoseconds, and sleeps that a step of that clock does not move.
pub trait Clock: Sync {
    fn now(&self) -> u64;

    /// Sleeps `ns` on a clock that a step of TAI does not move.
    fn sleep(&self, ns: u64);

    /// Sleeps until TAI `t`, and `at_most` ns at most: the time left to
    /// `t` is read at the call and slept with [`Clock::sleep`], so a step
    /// of TAI before or during the sleep lengthens it past neither.
    fn sleep_until(&self, t: u64, at_most: u64) {
        self.sleep(t.saturating_sub(self.now()).min(at_most));
    }
}

impl Clock for Mxl<'_> {
    fn now(&self) -> u64 {
        Mxl::now(self)
    }

    fn sleep(&self, ns: u64) {
        mfdk_time::sleep_monotonic(ns)
    }
}

/// What a scheduler and its control plane share of its clock, without a
/// lock: the clock guard g in force, which the control plane keeps
/// current, the newest step the scheduler detected that the control plane
/// has not taken yet, the steps counted, and the fence a step puts on a
/// replica's ticks until the control plane releases it.
///
/// ```text
/// scheduler wake --Watch--> step at TAI t, count n --ClockSteps--> control plane
///                <--------- g, released n at TAI r ---------------
/// lane: a tick whose earliest commit is before r, or any while released < n,
///       is withheld(clock)
/// ```
#[derive(Debug)]
pub struct ClockSteps {
    g: AtomicU64,
    /// The TAI instant after the newest step not taken yet; 0 for none.
    at: AtomicU64,
    /// The steps detected.
    count: AtomicU64,
    /// The step count the control plane released the fence at, and the
    /// TAI instant it did.
    released: AtomicU64,
    released_at: AtomicU64,
}

impl ClockSteps {
    pub fn new(g: u64) -> ClockSteps {
        ClockSteps {
            g: AtomicU64::new(g),
            at: AtomicU64::new(0),
            count: AtomicU64::new(0),
            released: AtomicU64::new(0),
            released_at: AtomicU64::new(0),
        }
    }

    pub fn set_g(&self, g: u64) {
        self.g.store(g, Ordering::Relaxed);
    }

    /// Hands over a step after which the clock read `at`, and counts it.
    /// The instant is stored before the count, so a control plane that
    /// read a count finds the step it counts.
    pub fn step(&self, at: u64) {
        self.at.store(at.max(1), Ordering::Release);
        self.count.fetch_add(1, Ordering::Release);
    }

    /// The TAI instant after the newest step handed over since the last
    /// take.
    pub fn take(&self) -> Option<u64> {
        Some(self.at.swap(0, Ordering::Acquire)).filter(|&at| at != 0)
    }

    /// The steps detected so far.
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Acquire)
    }

    /// Releases the fence of the first `count` steps at TAI `at`: the
    /// replica is verified again after them. A tick whose earliest commit
    /// comes before `at` stays fenced, and so does one before an earlier
    /// release, which after a backward step can lie later than `at`.
    pub fn release(&self, count: u64, at: u64) {
        self.released_at.fetch_max(at, Ordering::Relaxed);
        self.released.store(count, Ordering::Release);
    }

    /// Whether a step fences a tick that commits no earlier than
    /// `earliest`: a step not released yet, or one released after it.
    ///
    /// ```
    /// use mfdk_rt::clock::ClockSteps;
    /// let steps = ClockSteps::new(6_000_000);
    /// assert!(!steps.fences(100));
    /// steps.step(90);
    /// assert!(steps.fences(100) && steps.fences(200));
    /// steps.release(steps.count(), 150);
    /// assert!(steps.fences(100), "verified again only after its commit");
    /// assert!(!steps.fences(150));
    /// ```
    pub fn fences(&self, earliest: u64) -> bool {
        let released = self.released.load(Ordering::Acquire);
        released < self.count() || self.released_at.load(Ordering::Relaxed) > earliest
    }
}

/// The step detector of a scheduler, the tick thread in hard-rt and the
/// clock thread in soft-rt: each wake reads the clock between two reads of
/// `CLOCK_MONOTONIC`, and a TAI advance that differs from the monotonic one
/// by more than `min(tau, g/2)` plus the wider of the two brackets is a
/// step, counted and handed over to the control plane.
#[derive(Debug)]
pub struct Watch {
    steps: Steps,
    /// The tick length tau, in ns.
    tau: u64,
    shared: Arc<ClockSteps>,
}

impl Watch {
    pub fn new(tau: u64, shared: Arc<ClockSteps>) -> Watch {
        Watch {
            steps: Steps::default(),
            tau,
            shared,
        }
    }

    /// Takes the reading of a wake.
    ///
    /// ```
    /// use std::sync::Arc;
    /// use mfdk_rt::clock::{ClockSteps, Watch};
    /// use mfdk_time::Reading;
    /// let at = |mono: u64, tai: u64| Reading {
    ///     monotonic_before: mono,
    ///     tai,
    ///     monotonic_after: mono + 1_000,
    /// };
    /// // 1 ms ticks and g 6 ms: the allowance is 1 ms.
    /// let shared = Arc::new(ClockSteps::new(6_000_000));
    /// let mut watch = Watch::new(1_000_000, shared.clone());
    /// watch.take(at(0, 50_000_000));
    /// watch.take(at(1_000_000, 53_000_000));
    /// assert_eq!(shared.take(), Some(53_000_000));
    /// ```
    pub fn take(&mut self, reading: Reading) {
        let g = self.shared.g.load(Ordering::Relaxed);
        if self.steps.wake(reading, self.tau.min(g / 2)).is_some() {
            self.shared.step(reading.tai);
        }
    }

    /// Reads `clock` at a wake and takes the reading: its TAI instant.
    pub fn read(&mut self, clock: &impl Clock) -> u64 {
        match Reading::around(|| clock.now()) {
            Ok(reading) => {
                self.take(reading);
                reading.tai
            }
            Err(_) => clock.now(),
        }
    }
}

/// The instant of a scheduler's wake: `clock` read through `watch` where
/// the lane has one.
pub(crate) fn wake(watch: Option<&mut Watch>, clock: &impl Clock) -> u64 {
    match watch {
        Some(watch) => watch.read(clock),
        None => clock.now(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    /// A reading at `mono` on the monotonic clock and `tai` on TAI, its
    /// bracket 10 us wide.
    fn at(mono: u64, tai: u64) -> Reading {
        Reading {
            monotonic_before: mono,
            tai,
            monotonic_after: mono + 10_000,
        }
    }

    /// Whether TAI moving `jump` ns ahead of the monotonic clock between
    /// two wakes is a step for ticks of `tau` under clock guard `g`.
    fn stepped(tau: u64, g: u64, jump: u64) -> bool {
        let shared = Arc::new(ClockSteps::new(g));
        let mut watch = Watch::new(tau, shared.clone());
        watch.take(at(0, 100 * MS));
        watch.take(at(tau, 100 * MS + tau + jump));
        shared.take().is_some()
    }

    // The allowance is min(tau, g/2). At 1 ms audio ticks and g 6 ms a 2 ms
    // step counts, which g/2 alone would let pass; at 20 ms video ticks
    // the allowance is g/2, 3 ms.
    #[test]
    fn a_step_counts_past_the_tick_or_half_the_guard() {
        assert!(stepped(MS, 6 * MS, 2 * MS));
        assert!(!stepped(MS, 6 * MS, MS / 2));
        assert!(!stepped(20 * MS, 6 * MS, 2 * MS));
        assert!(stepped(20 * MS, 6 * MS, 4 * MS));
    }

    // g follows the control plane: raised to 10 ms, a 4 ms step at 20 ms
    // ticks is within g/2. A step is taken once.
    #[test]
    fn the_allowance_follows_the_guard_in_force() {
        let shared = Arc::new(ClockSteps::new(6 * MS));
        let mut watch = Watch::new(20 * MS, shared.clone());
        watch.take(at(0, 100 * MS));
        shared.set_g(10 * MS);
        watch.take(at(20 * MS, 124 * MS));
        assert_eq!(shared.take(), None);
        shared.set_g(6 * MS);
        watch.take(at(40 * MS, 148 * MS));
        assert_eq!(shared.take(), Some(148 * MS));
        assert_eq!(shared.take(), None);
    }

    // A release after a backward step reads an instant before the last
    // one: a tick the last release fenced stays fenced.
    #[test]
    fn a_release_never_moves_back() {
        let steps = ClockSteps::new(6 * MS);
        steps.step(100 * MS);
        steps.release(steps.count(), 150 * MS);
        steps.step(50 * MS);
        steps.release(steps.count(), 120 * MS);
        assert!(!steps.fences(u64::MAX), "both steps released");
        assert!(steps.fences(130 * MS));
        assert!(!steps.fences(150 * MS));
    }
}
