//! The tick boundaries a replica's processing halts at, published by its
//! decider off RT and read by its tick thread without a lock: a sequence
//! lock over at most two intervals `[from, to)`.
//!
//! ```text
//! decider                              tick thread
//!   seq + 1 (odd)                        seq (Acquire)
//!   bounds                               bounds
//!   seq + 2 (even, Release)              seq again: equal and even, else
//!   taken (Release)                      the read is torn
//! ```
//!
//! The decider publishes only a change, so a read is torn only while a
//! publish is under way. The tick thread makes one attempt per read and
//! keeps the last whole one; it never waits for the decider.

use crate::sync::{AtomicU64, Ordering, fence};

/// At most two intervals of tick boundaries, `[from, to)` each.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Halts([u64; 4]);

impl Halts {
    /// The intervals `intervals`, `None` for an empty one.
    pub fn new(intervals: [Option<(u64, u64)>; 2]) -> Halts {
        let [(a, b), (c, d)] = intervals.map(|i| i.unwrap_or((0, 0)));
        Halts([a, b, c, d])
    }

    /// Whether processing halts at the tick at boundary `t`.
    pub fn halts(&self, t: u64) -> bool {
        let [a, b, c, d] = self.0;
        (a..b).contains(&t) || (c..d).contains(&t)
    }
}

/// The halt one decider publishes and one tick thread reads. Both threads
/// touch it, so it sits on a 128-byte line of its own.
#[derive(Debug, Default)]
#[repr(align(128))]
pub struct HaltView {
    seq: AtomicU64,
    bounds: [AtomicU64; 4],
    /// One past the newest faulted tick the decider halted at; 0 before
    /// the first.
    taken: AtomicU64,
}

impl HaltView {
    /// Publishes `halts` unless it is what the view holds, then records
    /// that the decider halted at the faulted tick `taken`, if it took one
    /// in. One writer.
    pub fn publish(&self, halts: Halts, taken: Option<u64>) {
        // The writer's own stores: no other thread writes them.
        let now = self.bounds.each_ref().map(|b| b.load(Ordering::Relaxed));
        if now != halts.0 {
            let seq = self.seq.load(Ordering::Relaxed);
            self.seq.store(seq + 1, Ordering::Relaxed);
            fence(Ordering::Release);
            for (b, v) in self.bounds.iter().zip(halts.0) {
                b.store(v, Ordering::Relaxed);
            }
            self.seq.store(seq + 2, Ordering::Release);
        }
        if let Some(t) = taken {
            self.taken.fetch_max(t.saturating_add(1), Ordering::Release);
        }
    }

    /// The halt as last published, or `None` when a publish was under way
    /// during the read. One attempt, wait-free.
    pub fn read(&self) -> Option<Halts> {
        let seq = self.seq.load(Ordering::Acquire);
        let bounds = self.bounds.each_ref().map(|b| b.load(Ordering::Relaxed));
        fence(Ordering::Acquire);
        (seq.is_multiple_of(2) && self.seq.load(Ordering::Relaxed) == seq).then_some(Halts(bounds))
    }

    /// Whether the decider halted at the faulted tick `at`. Once it did, a
    /// whole [`HaltView::read`] made after this call holds that halt or a
    /// later one.
    pub fn took(&self, at: u64) -> bool {
        self.taken.load(Ordering::Acquire) > at
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn a_read_holds_the_last_publish_and_the_take_stays() {
        let view = HaltView::default();
        assert_eq!(view.read(), Some(Halts::default()));
        assert!(!view.took(0));
        view.publish(Halts::new([Some((5, 9)), None]), Some(5));
        let h = view.read().unwrap();
        assert!(h.halts(5) && h.halts(8) && !h.halts(9) && !h.halts(4));
        assert!(view.took(5) && !view.took(6));
        view.publish(Halts::new([None, Some((5, u64::MAX))]), None);
        let h = view.read().unwrap();
        assert!(h.halts(u64::MAX - 1) && !h.halts(4));
        assert!(view.took(5), "taken in stays");
    }

    // An unchanged halt is not published again: the sequence stays even
    // and unmoved, so a reader is never torn by it.
    #[test]
    fn an_unchanged_halt_is_not_published_again() {
        let view = HaltView::default();
        let h = Halts::new([Some((5, 9)), None]);
        view.publish(h, None);
        let seq = view.seq.load(Ordering::Relaxed);
        view.publish(h, Some(5));
        assert_eq!(view.seq.load(Ordering::Relaxed), seq);
        assert!(view.took(5));
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use std::sync::Arc;

    // Whatever the interleaving, one read sees a whole publish or none:
    // never one interval's start with another's end. Once the decider took
    // the fault in, a whole read holds the halt it published with it.
    #[test]
    fn a_read_sees_a_whole_publish_or_none() {
        loom::model(|| {
            let view = Arc::new(HaltView::default());
            let first = Halts::new([Some((5, 9)), None]);
            let second = Halts::new([Some((5, 7)), Some((9, u64::MAX))]);
            let decider = {
                let view = view.clone();
                loom::thread::spawn(move || {
                    view.publish(first, Some(5));
                    view.publish(second, None);
                })
            };
            let took = view.took(5);
            if let Some(h) = view.read() {
                assert!(h == first || h == second || (!took && h == Halts::default()));
            }
            decider.join().unwrap();
        });
    }
}
