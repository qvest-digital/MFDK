//! The first tick of a lane and whether it started, in one word.
//!
//! The process hands a lane to its threads before the first tick, and a
//! decision can still move the tick the lane starts at. The step starts
//! the lane by compare-and-swap from "not started at X" to "started at
//! X"; the process moves it by compare-and-swap from "not started at X"
//! to "not started at Y". Whichever swaps first wins: a step that loses
//! starts at Y instead, and a move that loses is too late, the lane
//! having started at X.

use crate::sync::{AtomicU64, Ordering};

/// Set once the lane started; the rest of the word is its first tick.
const STARTED: u64 = 1 << 63;

/// A lane's first tick and whether it started.
#[derive(Debug)]
pub struct Start(AtomicU64);

impl Start {
    /// A lane not started, to start at tick `first`.
    pub fn new(first: u64) -> Start {
        assert!(first < STARTED, "a tick below 2^63");
        Start(AtomicU64::new(first))
    }

    /// Moves the first tick of a lane not started to `first`; false once
    /// the lane started.
    pub fn moved(&self, first: u64) -> bool {
        assert!(first < STARTED, "a tick below 2^63");
        let mut word = self.0.load(Ordering::Acquire);
        loop {
            if word & STARTED != 0 {
                return false;
            }
            match (self.0).compare_exchange(word, first, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(now) => word = now,
            }
        }
    }

    /// Starts the lane at tick `at`, its first tick `from` as the step last
    /// read it, or a later one a singleton skipped to; false when the lane
    /// was moved since, its first tick then [`Start::first`].
    pub fn begin(&self, from: u64, at: u64) -> bool {
        assert!(at < STARTED, "a tick below 2^63");
        (self.0)
            .compare_exchange(from, at | STARTED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// The tick the lane starts or started at.
    pub fn first(&self) -> u64 {
        self.0.load(Ordering::Acquire) & !STARTED
    }

    /// Whether the lane started.
    pub fn started(&self) -> bool {
        self.0.load(Ordering::Acquire) & STARTED != 0
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    // A move just before the step starts the lane wins: the step's swap at
    // the old tick fails and it starts at the new one. A move just after
    // loses, and the lane keeps the tick it started at.
    #[test]
    fn a_move_before_the_start_moves_it_and_one_after_is_refused() {
        let start = Start::new(10);
        assert!(start.moved(20));
        assert!(!start.begin(10, 10), "moved before the start");
        assert_eq!(start.first(), 20);
        assert!(!start.started());
        assert!(start.begin(20, 20));
        assert!(start.started());
        assert!(!start.moved(30), "moved after the start");
        assert_eq!(start.first(), 20);
        assert!(!start.begin(20, 20), "a lane starts once");
        let skipped = Start::new(10);
        assert!(skipped.begin(10, 14), "a singleton skipped to 14");
        assert_eq!(skipped.first(), 14);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use loom::sync::Arc;

    // Whichever thread swaps first wins, in every interleaving: the lane
    // starts at the tick the move left when the move came first, and at
    // the old tick, the move refused, when the start came first.
    #[test]
    fn the_start_and_a_move_agree_on_the_first_tick() {
        loom::model(|| {
            let start = Arc::new(Start::new(10));
            let mover = {
                let start = Arc::clone(&start);
                loom::thread::spawn(move || start.moved(20))
            };
            let mut from = 10;
            let first = loop {
                if start.begin(from, from) {
                    break from;
                }
                from = start.first();
            };
            let moved = mover.join().unwrap();
            assert_eq!(first, if moved { 20 } else { 10 });
            assert_eq!(start.first(), first);
        });
    }
}
