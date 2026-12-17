//! A wait-free single-producer single-consumer ring of fixed capacity.
//!
//! Both ends are made once, before the RT thread's first tick; push and
//! pop never allocate, lock or block. A full ring hands the value back to
//! the producer, which retries (control to RT) or counts and drops it (RT
//! to control).

use std::mem::MaybeUninit;
use std::sync::Arc;

use crate::sync::{AtomicU64, Ordering, Padded, UnsafeCell};

/// The two indices sit on lines of their own, so the ends share none.
struct Shared<T> {
    slots: Box<[UnsafeCell<MaybeUninit<T>>]>,
    /// Values pushed, ever; written by the producer only.
    tail: Padded,
    /// Values popped, ever; written by the consumer only.
    head: Padded,
}

// SAFETY: a slot is written by the producer only while it is free and read
// by the consumer only once the producer published it with a Release store
// of `tail`, which the consumer reads with Acquire; it is freed by a
// Release store of `head`, which the producer reads with Acquire. So no
// slot is accessed by both ends at once, and values move between threads.
unsafe impl<T: Send> Sync for Shared<T> {}
// SAFETY: as for Sync.
unsafe impl<T: Send> Send for Shared<T> {}

/// The producing end.
pub struct Producer<T>(Arc<Shared<T>>);
/// The consuming end.
pub struct Consumer<T>(Arc<Shared<T>>);

/// A ring of `capacity` values, at least one.
pub fn ring<T>(capacity: usize) -> (Producer<T>, Consumer<T>) {
    assert!(capacity > 0, "a ring holds at least one value");
    let slots = (0..capacity)
        .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
        .collect();
    let shared = Arc::new(Shared {
        slots,
        tail: Padded(AtomicU64::new(0)),
        head: Padded(AtomicU64::new(0)),
    });
    (Producer(shared.clone()), Consumer(shared))
}

impl<T> Shared<T> {
    fn slot(&self, position: u64) -> &UnsafeCell<MaybeUninit<T>> {
        // A u64 count of values never wraps: 2^64 pushes outlast any run.
        &self.slots[(position % self.slots.len() as u64) as usize]
    }
}

impl<T> Producer<T> {
    /// Pushes `value`, or hands it back when the ring is full.
    pub fn push(&mut self, value: T) -> Result<(), T> {
        let s = &*self.0;
        let tail = s.tail.0.load(Ordering::Relaxed);
        let head = s.head.0.load(Ordering::Acquire);
        if tail - head == s.slots.len() as u64 {
            return Err(value);
        }
        // SAFETY: the slot at `tail` is free: the consumer popped every
        // position below `head`, and `tail - head` is below the capacity.
        s.slot(tail).with_mut(|p| unsafe { (*p).write(value) });
        s.tail.0.store(tail + 1, Ordering::Release);
        Ok(())
    }
}

impl<T> Consumer<T> {
    /// Pops the oldest value, or `None` when the ring is empty.
    pub fn pop(&mut self) -> Option<T> {
        let s = &*self.0;
        let head = s.head.0.load(Ordering::Relaxed);
        if head == s.tail.0.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: the producer wrote the slot at `head` before its Release
        // store of a tail above `head`, which the load above acquired.
        let value = s
            .slot(head)
            .with_mut(|p| unsafe { (*p).assume_init_read() });
        s.head.0.store(head + 1, Ordering::Release);
        Some(value)
    }
}

impl<T> Drop for Shared<T> {
    fn drop(&mut self) {
        // Both ends are gone, so nothing races these loads.
        let head = self.head.0.load(Ordering::Relaxed);
        let tail = self.tail.0.load(Ordering::Relaxed);
        for position in head..tail {
            // SAFETY: positions from head to tail hold values pushed and
            // never popped, and this is the only access left.
            self.slot(position)
                .with_mut(|p| unsafe { (*p).assume_init_drop() });
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn a_full_ring_hands_the_value_back_and_order_is_kept() {
        let (mut tx, mut rx) = ring(2);
        assert_eq!(tx.push(1), Ok(()));
        assert_eq!(tx.push(2), Ok(()));
        assert_eq!(tx.push(3), Err(3));
        assert_eq!(rx.pop(), Some(1));
        assert_eq!(tx.push(3), Ok(()));
        assert_eq!((rx.pop(), rx.pop(), rx.pop()), (Some(2), Some(3), None));
    }

    #[test]
    fn values_left_in_the_ring_are_dropped_with_it() {
        let value = Arc::new(());
        let (mut tx, rx) = ring(4);
        tx.push(value.clone()).unwrap();
        tx.push(value.clone()).unwrap();
        drop((tx, rx));
        assert_eq!(Arc::strong_count(&value), 1);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;

    // Every value pushed is popped once, in order, across every
    // interleaving of the two ends and a ring that fills.
    #[test]
    fn values_cross_the_ring_once_and_in_order() {
        loom::model(|| {
            let (mut tx, mut rx) = ring(2);
            let producer = loom::thread::spawn(move || {
                for i in 0..3u32 {
                    let mut v = Box::new(i);
                    while let Err(back) = tx.push(v) {
                        v = back;
                        loom::thread::yield_now();
                    }
                }
            });
            let mut seen = Vec::new();
            while seen.len() < 3 {
                match rx.pop() {
                    Some(v) => seen.push(*v),
                    None => loom::thread::yield_now(),
                }
            }
            producer.join().unwrap();
            assert_eq!(seen, [0, 1, 2]);
        });
    }
}
