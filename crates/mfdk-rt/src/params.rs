//! The params a tick reads, from the reducer to the RT thread.
//!
//! The reducer runs `reduce` and `derive` off RT and pushes each change of
//! the params as a slot naming the first tick it covers. Once every entry
//! with an apply point at or before a tick's start is reduced, it covers
//! that tick. The RT thread takes tick k's params only once they cover k,
//! never older ones. Replaced params go back on a return ring, so the RT
//! thread never frees one; when that ring is full they are leaked.
//!
//! The committed state of each input travels the same way: the reducer
//! pushes a [`Change`] from the first tick it applies to before it covers
//! that tick, so a covered tick finds every change in force at it.

use std::mem;
use std::sync::Arc;

use mfdk_describe::tick::InputState;

use crate::ring::{Consumer, Producer, ring};
use crate::sync::{AtomicU64, Ordering, Padded};

/// The arming window: a slot is pushed only once the first tick it covers
/// starts within this many nanoseconds.
pub const W_ARM_NS: u64 = 1_000_000_000;

/// The slots the RT side holds pending.
pub const PENDING: usize = 256;

/// A change of the params from tick `from` on.
pub struct Slot<P> {
    pub from: u64,
    pub params: Box<P>,
}

/// Input `input`'s committed state from tick `from` on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub from: u64,
    /// The input's position in the lane's inputs.
    pub input: usize,
    pub state: InputState,
    /// The input's committed flow from `from` on, as this replica judged
    /// it ([`crate::accept::judge`]); `None` keeps the one before.
    pub flow: Option<Flow>,
}

/// The flow the set committed for an input, as this replica holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Flow {
    /// This replica holds a definition of the committed digest: its own
    /// flow's, or the one the entry carries. A read of a flow of another
    /// digest is not the set's. `black` is the black grain a black fill
    /// renders from that definition, empty for any other fill.
    Judged { digest: u64, black: Vec<u8> },
    /// This replica holds no definition of the committed digest, so it
    /// cannot tell the input's state: no read of the input is the set's.
    Unjudged,
}

/// Why a slot was not pushed; the slot comes back.
pub enum Refused<P> {
    /// The pending ring is full.
    Busy(Slot<P>),
    /// The slot's first tick starts beyond the arming window.
    NotArmed(Slot<P>),
}

/// Why a change was not pushed; the change comes back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unpushed {
    /// The change ring is full.
    Busy(Change),
    /// The params already cover its first tick, which a replica may have
    /// computed without it: replicas would take it at different ticks.
    Covered(Change),
}

/// What both ends share, each value on a line of its own.
struct Shared {
    /// Every tick below it is covered; the reducer writes it.
    covered: Padded,
    /// Params the RT side leaked; the RT side writes it.
    leaked: Padded,
}

/// The reducer's end.
pub struct Feeder<P> {
    slots: Producer<Slot<P>>,
    changes: Producer<Change>,
    returns: Consumer<Box<P>>,
    shared: Arc<Shared>,
}

/// The RT thread's end.
pub struct Taker<P> {
    slots: Consumer<Slot<P>>,
    changes: Consumer<Change>,
    next_change: Option<Change>,
    returns: Producer<Box<P>>,
    shared: Arc<Shared>,
    next: Option<Slot<P>>,
    current: Option<Box<P>>,
}

/// A feed of params with [`PENDING`] slots and as many returns.
pub fn feed<P>() -> (Feeder<P>, Taker<P>) {
    let (slots_tx, slots_rx) = ring(PENDING);
    let (returns_tx, returns_rx) = ring(PENDING);
    let (changes_tx, changes_rx) = ring(PENDING);
    let shared = Arc::new(Shared {
        covered: Padded(AtomicU64::new(0)),
        leaked: Padded(AtomicU64::new(0)),
    });
    let feeder = Feeder {
        slots: slots_tx,
        changes: changes_tx,
        returns: returns_rx,
        shared: shared.clone(),
    };
    let taker = Taker {
        slots: slots_rx,
        changes: changes_rx,
        next_change: None,
        returns: returns_tx,
        shared,
        next: None,
        current: None,
    };
    (feeder, taker)
}

impl<P> Feeder<P> {
    /// Pushes `slot`, whose first tick starts at TAI `start`, at `now`.
    /// Slots are pushed in tick order, the first starting at or before the
    /// first tick the RT side takes.
    pub fn push(&mut self, slot: Slot<P>, start: u64, now: u64) -> Result<(), Refused<P>> {
        if start > now.saturating_add(W_ARM_NS) {
            return Err(Refused::NotArmed(slot));
        }
        self.slots.push(slot).map_err(Refused::Busy)
    }

    /// Pushes `change`, before the params cover its first tick. Changes
    /// are pushed in tick order.
    pub fn change(&mut self, change: Change) -> Result<(), Unpushed> {
        // Only this end writes `covered`.
        if change.from < self.shared.covered.0.load(Ordering::Relaxed) {
            return Err(Unpushed::Covered(change));
        }
        self.changes.push(change).map_err(Unpushed::Busy)
    }

    /// Declares the params of every tick below `tick` final: every slot
    /// and change covering them is pushed.
    pub fn cover(&mut self, tick: u64) {
        self.shared.covered.0.fetch_max(tick, Ordering::Release);
    }

    /// Drops the params the RT thread replaced.
    pub fn reclaim(&mut self) {
        while self.returns.pop().is_some() {}
    }

    /// Params the RT side leaked because the return ring was full.
    pub fn leaked(&self) -> u64 {
        self.shared.leaked.0.load(Ordering::Relaxed)
    }
}

impl<P> Taker<P> {
    /// The params of tick `k`, or `None` while they do not cover it: tick
    /// k is not covered yet, or no slot pushed starts at or before k.
    pub fn take(&mut self, k: u64) -> Option<&P> {
        if self.shared.covered.0.load(Ordering::Acquire) <= k {
            return None;
        }
        loop {
            if self.next.is_none() {
                self.next = self.slots.pop();
            }
            match self.next.take() {
                Some(slot) if slot.from <= k => {
                    if let Some(old) = self.current.replace(slot.params)
                        && let Err(old) = self.returns.push(old)
                    {
                        // Dropping it here would free on the RT thread;
                        // forgotten, it is never freed.
                        mem::forget(old);
                        self.shared.leaked.0.fetch_add(1, Ordering::Relaxed);
                    }
                }
                later => {
                    self.next = later;
                    break;
                }
            }
        }
        self.current.as_deref()
    }

    /// The next input change in force at tick `k`, once the params cover
    /// k: every change from k or earlier comes out, in the order pushed.
    pub fn change(&mut self, k: u64) -> Option<Change> {
        if self.shared.covered.0.load(Ordering::Acquire) <= k {
            return None;
        }
        let next = self.next_change.take().or_else(|| self.changes.pop())?;
        if next.from <= k {
            Some(next)
        } else {
            self.next_change = Some(next);
            None
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    fn slot(from: u64, value: u32) -> Slot<u32> {
        Slot {
            from,
            params: Box::new(value),
        }
    }

    #[test]
    fn a_tick_runs_only_with_params_covering_it() {
        let (mut tx, mut rx) = feed();
        assert!(rx.take(0).is_none());
        tx.push(slot(0, 10), 0, 0).ok().unwrap();
        tx.push(slot(5, 50), 0, 0).ok().unwrap();
        assert!(rx.take(0).is_none(), "pushed but not covered");
        tx.cover(5);
        assert_eq!(rx.take(4), Some(&10));
        assert!(rx.take(5).is_none(), "tick 5 is not covered yet");
        tx.cover(6);
        assert_eq!(rx.take(5), Some(&50));
        tx.reclaim();
    }

    // A change waits for the params to cover its tick, and one from a
    // later tick waits for that tick. A change from a tick already covered
    // comes back: a replica may have computed that tick without it.
    #[test]
    fn an_input_change_comes_out_once_its_tick_is_covered() {
        let (mut tx, mut rx) = feed::<u32>();
        let change = |from, state| Change {
            from,
            input: 1,
            state,
            flow: None,
        };
        let down = change(5, InputState::Filled(mfdk_describe::describe::Fill::Black));
        let refused = change(7, InputState::Absent);
        assert!(tx.change(down.clone()).is_ok() && tx.change(refused.clone()).is_ok());
        assert_eq!(rx.change(5), None, "not covered");
        tx.cover(6);
        assert_eq!(rx.change(4), None, "from 5 on");
        assert_eq!(rx.change(5), Some(down));
        assert_eq!(rx.change(5), None);
        tx.cover(8);
        assert_eq!(rx.change(6), None);
        assert_eq!(rx.change(7), Some(refused));
        let behind = change(7, InputState::Live);
        assert_eq!(tx.change(behind.clone()), Err(Unpushed::Covered(behind)));
        let next = change(8, InputState::Live);
        assert!(tx.change(next).is_ok());
        for from in 9..PENDING as u64 + 8 {
            assert!(tx.change(change(from, InputState::Live)).is_ok());
        }
        let full = change(PENDING as u64 + 8, InputState::Live);
        assert_eq!(tx.change(full.clone()), Err(Unpushed::Busy(full)));
    }

    #[test]
    fn a_slot_beyond_the_arming_window_or_a_full_ring_is_refused() {
        let (mut tx, _rx) = feed();
        let late = tx.push(slot(9, 1), W_ARM_NS + 1, 0);
        assert!(matches!(late, Err(Refused::NotArmed(s)) if s.from == 9));
        for i in 0..PENDING as u64 {
            tx.push(slot(i, 0), W_ARM_NS, 0).ok().unwrap();
        }
        assert!(matches!(tx.push(slot(999, 0), 0, 0), Err(Refused::Busy(_))));
    }

    // A replaced value the return ring cannot take is leaked: its
    // destructor never runs, so nothing is freed on the RT thread.
    #[test]
    fn replaced_params_return_to_the_reducer_or_are_leaked() {
        let alive = Arc::new(());
        let (mut tx, mut rx) = feed();
        let mut step = |tx: &mut Feeder<Arc<()>>, i: u64| {
            let slot = Slot {
                from: i,
                params: Box::new(alive.clone()),
            };
            tx.push(slot, 0, 0).ok().unwrap();
            tx.cover(i + 1);
            assert!(rx.take(i).is_some());
            tx.leaked()
        };
        // The first slot replaces nothing; the next PENDING fill the
        // return ring, and one more leaks.
        for i in 0..=PENDING as u64 {
            assert_eq!(step(&mut tx, i), 0);
        }
        assert_eq!(step(&mut tx, PENDING as u64 + 1), 1);
        // Ours, the current one, PENDING returned and the leaked one.
        assert_eq!(Arc::strong_count(&alive), PENDING + 3);
        tx.reclaim();
        assert_eq!(Arc::strong_count(&alive), 3);
        assert_eq!(step(&mut tx, PENDING as u64 + 2), 1);
        assert_eq!(Arc::strong_count(&alive), 4);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;

    // Whatever the interleaving, tick 1 never runs with the params of
    // tick 0 once the reducer covered it.
    #[test]
    fn covered_params_are_never_older_than_the_tick() {
        loom::model(|| {
            let (mut tx, mut rx) = feed::<u32>();
            tx.push(
                Slot {
                    from: 0,
                    params: Box::new(0),
                },
                0,
                0,
            )
            .ok()
            .unwrap();
            tx.cover(1);
            let reducer = loom::thread::spawn(move || {
                tx.push(
                    Slot {
                        from: 1,
                        params: Box::new(1),
                    },
                    0,
                    0,
                )
                .ok()
                .unwrap();
                tx.cover(2);
            });
            assert_eq!(rx.take(0), Some(&0));
            if let Some(p) = rx.take(1) {
                assert_eq!(*p, 1);
            }
            reducer.join().unwrap();
            assert_eq!(rx.take(1), Some(&1));
        });
    }

    // Whatever the interleaving, a tick whose params are covered finds the
    // change the reducer pushed for it before it covered the tick.
    #[test]
    fn a_covered_tick_never_misses_its_change() {
        loom::model(|| {
            let (mut tx, mut rx) = feed::<u32>();
            tx.push(
                Slot {
                    from: 0,
                    params: Box::new(0),
                },
                0,
                0,
            )
            .ok()
            .unwrap();
            tx.cover(1);
            let absent = Change {
                from: 1,
                input: 0,
                state: InputState::Absent,
                flow: None,
            };
            let pushed = absent.clone();
            let reducer = loom::thread::spawn(move || {
                tx.change(pushed).unwrap();
                tx.cover(2);
            });
            assert_eq!(rx.change(0), None);
            let covered = rx.take(1).is_some();
            let taken = rx.change(1);
            if covered {
                assert_eq!(taken, Some(absent.clone()));
            }
            reducer.join().unwrap();
            assert_eq!(taken.or_else(|| rx.change(1)), Some(absent));
            assert_eq!(rx.change(1), None);
        });
    }
}
