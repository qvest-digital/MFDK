//! A ring of fixed-size records of which the reader wants the newest: a
//! full one overwrites its oldest, so the writer, a tick thread, never
//! waits, allocates or locks, and never loses the record it writes.
//!
//! ```text
//! writer                               reader
//!   slot n: seq = 2n + 1 (odd)           written (Acquire) = n + 1
//!   time, words                          slot n: seq, time, words, seq:
//!   seq = 2n + 2 (Release)                 2n + 2 twice, else the writer
//!   written = n + 1 (Release)              came round during the read
//! ```
//!
//! The records are words of atomics, so a read the writer overtakes is
//! torn, seen as such and dropped, not a data race.

use std::sync::Arc;

use crate::sync::{AtomicU64, Ordering, Padded, fence};

struct Slot {
    seq: AtomicU64,
    time: AtomicU64,
    words: Box<[AtomicU64]>,
}

struct Shared {
    slots: Box<[Slot]>,
    /// Records written, ever.
    written: Padded,
}

impl Shared {
    /// The slot of record `n`.
    fn slot(&self, n: u64) -> &Slot {
        &self.slots[(n % self.slots.len() as u64) as usize]
    }
}

/// The writing end.
pub struct Writer(Arc<Shared>);

/// The reading end.
pub struct Reader {
    shared: Arc<Shared>,
    /// The records up to the last one taken.
    taken: u64,
    lost: u64,
}

/// A ring of `capacity` records, at least one, of `words` words each.
pub fn latest(capacity: usize, words: usize) -> (Writer, Reader) {
    assert!(capacity > 0, "a ring holds at least one record");
    let slot = || Slot {
        seq: AtomicU64::new(0),
        time: AtomicU64::new(0),
        words: (0..words).map(|_| AtomicU64::new(0)).collect(),
    };
    let shared = Arc::new(Shared {
        slots: (0..capacity).map(|_| slot()).collect(),
        written: Padded(AtomicU64::new(0)),
    });
    let reader = Reader {
        shared: shared.clone(),
        taken: 0,
        lost: 0,
    };
    (Writer(shared), reader)
}

impl Writer {
    /// Writes the record of `time` whose words `word` gives by position,
    /// over the oldest when the ring is full.
    pub fn write(&mut self, time: u64, word: impl Fn(usize) -> u64) {
        // The writer's own store: no other thread writes it.
        let n = self.0.written.0.load(Ordering::Relaxed);
        let slot = self.0.slot(n);
        slot.seq.store(2 * n + 1, Ordering::Relaxed);
        fence(Ordering::Release);
        slot.time.store(time, Ordering::Relaxed);
        for (i, w) in slot.words.iter().enumerate() {
            w.store(word(i), Ordering::Relaxed);
        }
        slot.seq.store(2 * n + 2, Ordering::Release);
        self.0.written.0.store(n + 1, Ordering::Release);
    }
}

impl Reader {
    /// The newest record's time and words, unless it was taken before.
    /// `None` too when the writer came round the ring during the read; a
    /// later call takes the record then newest.
    pub fn take(&mut self) -> Option<(u64, Vec<u64>)> {
        let written = self.shared.written.0.load(Ordering::Acquire);
        let newest = written.checked_sub(1).filter(|_| written > self.taken)?;
        let slot = self.shared.slot(newest);
        let whole = 2 * newest + 2;
        if slot.seq.load(Ordering::Acquire) != whole {
            return None;
        }
        let time = slot.time.load(Ordering::Relaxed);
        let words = slot.words.iter().map(|w| w.load(Ordering::Relaxed));
        let words = words.collect();
        fence(Ordering::Acquire);
        if slot.seq.load(Ordering::Relaxed) != whole {
            return None;
        }
        let held = self.shared.slots.len() as u64;
        self.lost += (written - self.taken).saturating_sub(held);
        self.taken = written;
        Some((time, words))
    }

    /// The records overwritten before a [`Reader::take`] came for them.
    pub fn lost(&self) -> u64 {
        self.lost
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    // The reader takes the newest record once. Those a full ring
    // overwrote are lost and counted, those it still held are not.
    #[test]
    fn a_full_ring_drops_its_oldest_and_counts_them() {
        let (mut tx, mut rx) = latest(3, 2);
        assert_eq!(rx.take(), None);
        let mut write = |n: u64| tx.write(n, |i| 10 * n + i as u64);
        (1..=3).for_each(&mut write);
        assert_eq!((rx.take(), rx.lost()), (Some((3, vec![30, 31])), 0));
        assert_eq!(rx.take(), None, "taken once");
        (4..=8).for_each(&mut write);
        assert_eq!((rx.take(), rx.lost()), (Some((8, vec![80, 81])), 2));
        write(9);
        assert_eq!((rx.take(), rx.lost()), (Some((9, vec![90, 91])), 2));
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;

    // Whatever the interleaving, a record is taken whole or not at all,
    // and the last one is taken once the writer is done.
    #[test]
    fn a_record_is_taken_whole() {
        loom::model(|| {
            let (mut tx, mut rx) = latest(1, 2);
            let writer = loom::thread::spawn(move || {
                for n in 1..=2 {
                    tx.write(n, |_| n);
                }
            });
            // Without it loom runs this read before the writer starts, and
            // in no other order.
            loom::thread::yield_now();
            let first = rx.take();
            if let Some((n, words)) = &first {
                assert_eq!(*words, [*n, *n]);
            }
            writer.join().unwrap();
            let last = rx.take().or(first);
            assert_eq!(last, Some((2, vec![2, 2])));
        });
    }
}
