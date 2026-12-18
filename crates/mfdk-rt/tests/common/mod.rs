//! A virtual clock for a host's threads.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};

use mfdk_rt::clock::Clock;
use mfdk_time::rtsan;

/// A virtual clock that `threads` threads sleep on, such as the pull
/// host's two. It moves only while all of them sleep, to the earliest
/// instant one of them sleeps until, so the time a thread runs or waits
/// for a CPU does not pass on it. Once a thread left, it stands still and
/// a sleep returns at once.
pub struct Lockstep {
    now: AtomicU64,
    threads: usize,
    state: Mutex<State>,
    moved: Condvar,
}

struct State {
    /// The instants the sleeping threads sleep until.
    asleep: Vec<u64>,
    left: bool,
}

impl Lockstep {
    pub fn new(now: u64, threads: usize) -> Self {
        Lockstep {
            now: AtomicU64::new(now),
            threads,
            state: Mutex::new(State {
                // Sized here, so a sleep allocates nothing.
                asleep: Vec::with_capacity(threads),
                left: false,
            }),
            moved: Condvar::new(),
        }
    }
}

impl Clock for Lockstep {
    fn now(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }

    fn sleep_until(&self, t: u64) {
        // The lock and the wait are the test's, not the host's.
        rtsan::allow(|| {
            let mut state = self.state.lock().unwrap();
            state.asleep.push(t);
            while self.now() < t && !state.left {
                let earliest = state.asleep.iter().copied().min().unwrap();
                if state.asleep.len() == self.threads && earliest > self.now() {
                    self.now.store(earliest, Ordering::SeqCst);
                    self.moved.notify_all();
                } else {
                    state = self.moved.wait(state).unwrap();
                }
            }
            let i = state.asleep.iter().position(|&a| a == t).unwrap();
            state.asleep.swap_remove(i);
        });
    }
}

/// Leaves a [`Lockstep`] clock when dropped, however the thread's part
/// ends, so the other threads see the run end.
pub struct Leave<'a>(pub &'a Lockstep);

impl Drop for Leave<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().left = true;
        self.0.moved.notify_all();
    }
}
