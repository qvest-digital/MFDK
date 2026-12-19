//! The writer token of one output: which thread writes tick k's grain.
//!
//! libmxl keeps unsynchronised state for a writer's open grain, so one
//! thread at a time uses it. The token names the tick and its holder;
//! the step's thread and the clock thread claim it by compare-and-swap,
//! and the holder releases it to the next tick once it committed.

use crate::sync::{AtomicU64, Ordering};

/// Who holds a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Holder {
    /// The thread that runs `process`.
    Step = 1,
    /// The clock thread, which withholds or fills a tick past its bound.
    Clock = 2,
}

/// Both threads write the token, so it sits on a 128-byte line of its own.
#[derive(Debug)]
#[repr(align(128))]
pub struct Token(AtomicU64);

/// Ticks below 2^62 fit the token beside its holder.
fn word(tick: u64, holder: u64) -> Option<u64> {
    Some(tick.checked_mul(4)? | holder)
}

impl Token {
    /// A token free for tick `tick`.
    pub fn new(tick: u64) -> Token {
        Token(AtomicU64::new(word(tick, 0).expect("a tick below 2^62")))
    }

    /// Claims tick `tick` for `holder`; false when another holds it, or
    /// it is not this tick's turn.
    pub fn claim(&self, tick: u64, holder: Holder) -> bool {
        let (Some(free), Some(held)) = (word(tick, 0), word(tick, holder as u64)) else {
            return false;
        };
        self.0
            .compare_exchange(free, held, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    /// Frees the token for tick `tick`, on a lane whose first tick moved
    /// before any thread claimed one.
    pub fn reset(&self, tick: u64) {
        self.0
            .store(word(tick, 0).expect("a tick below 2^62"), Ordering::Release);
    }

    /// The tick whose turn it is, held or free.
    pub fn turn(&self) -> u64 {
        self.0.load(Ordering::Acquire) / 4
    }

    /// Releases tick `tick`, held by `holder`, to the tick after it.
    pub fn release(&self, tick: u64, holder: Holder) {
        let next = tick.checked_add(1).and_then(|t| word(t, 0));
        let held = word(tick, holder as u64);
        if let (Some(next), Some(held)) = (next, held) {
            let _ = self
                .0
                .compare_exchange(held, next, Ordering::Release, Ordering::Relaxed);
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn one_holder_per_tick_and_ticks_in_order() {
        let token = Token::new(5);
        assert!(!token.claim(6, Holder::Step), "not tick 6's turn");
        assert!(token.claim(5, Holder::Step));
        assert!(!token.claim(5, Holder::Clock));
        token.release(5, Holder::Clock);
        assert!(!token.claim(6, Holder::Clock), "the clock does not hold 5");
        token.release(5, Holder::Step);
        assert!(token.claim(6, Holder::Clock));
        assert!(!token.claim(u64::MAX, Holder::Step));
        assert_eq!(token.turn(), 6);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use loom::cell::UnsafeCell;
    use std::sync::Arc;

    // The step and the clock race for one tick: exactly one writes it.
    // The winner's writes to the writer state are seen by the holder of
    // the next tick, which is not joined with it.
    #[test]
    fn exactly_one_thread_claims_a_tick_and_hands_the_writer_on() {
        loom::model(|| {
            let token = Arc::new(Token::new(5));
            // Stands in for libmxl's state of the writer's open grain.
            let writer = Arc::new(UnsafeCell::new(0u64));
            let clock = {
                let (token, writer) = (token.clone(), writer.clone());
                loom::thread::spawn(move || {
                    let won = token.claim(5, Holder::Clock);
                    if won {
                        // SAFETY: the claim makes this thread the holder.
                        writer.with_mut(|w| unsafe { *w = 5 });
                        token.release(5, Holder::Clock);
                    }
                    won
                })
            };
            let step = token.claim(5, Holder::Step);
            if step {
                // SAFETY: the claim makes this thread the holder.
                writer.with_mut(|w| unsafe { *w = 5 });
                token.release(5, Holder::Step);
            }
            while !token.claim(6, Holder::Step) {
                loom::thread::yield_now();
            }
            // SAFETY: the claim of tick 6 makes this thread the holder.
            assert_eq!(writer.with(|w| unsafe { *w }), 5);
            let clock = clock.join().unwrap();
            assert!(step ^ clock);
        });
    }

    // The pull host's clock thread claims whichever tick it reads as each
    // output's turn, while the step claims ticks 5 and 6 on both outputs,
    // all or none: when the clock claimed one first, the step withholds
    // the tick on every output it claimed before it releases them. Each
    // output's ticks are written in order, none skipped, each by one
    // thread.
    #[test]
    fn every_output_writes_every_tick_whoever_claims_it() {
        loom::model(|| {
            let outputs = Arc::new([
                (Token::new(5), UnsafeCell::new(4u64)),
                (Token::new(5), UnsafeCell::new(4u64)),
            ]);
            let write = |(token, writer): &(Token, UnsafeCell<u64>), k: u64, holder| {
                // SAFETY: the caller holds the token for tick k.
                writer.with_mut(|w| unsafe {
                    assert_eq!(*w + 1, k, "tick {k} follows the last one written");
                    *w = k;
                });
                token.release(k, holder);
            };
            let clock = {
                let outputs = outputs.clone();
                loom::thread::spawn(move || {
                    for output in outputs.iter() {
                        let k = output.0.turn();
                        if output.0.claim(k, Holder::Clock) {
                            write(output, k, Holder::Clock);
                        }
                    }
                })
            };
            for k in 5..7 {
                let mut lost = false;
                for (i, output) in outputs.iter().enumerate() {
                    while output.0.turn() < k {
                        loom::thread::yield_now();
                    }
                    let claimed = output.0.claim(k, Holder::Step);
                    if !claimed && !lost {
                        lost = true;
                        for earlier in &outputs[..i] {
                            write(earlier, k, Holder::Step);
                        }
                    } else if claimed && lost {
                        write(output, k, Holder::Step);
                    }
                }
                if !lost {
                    for output in outputs.iter() {
                        write(output, k, Holder::Step);
                    }
                }
            }
            clock.join().unwrap();
            for (_, writer) in outputs.iter() {
                // SAFETY: both threads are done.
                let last = writer.with(|w| unsafe { *w });
                assert!(last == 6 || last == 7);
            }
        });
    }
}
