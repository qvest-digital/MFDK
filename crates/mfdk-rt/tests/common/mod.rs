//! A virtual clock for a host's threads.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use mfdk_rt::clock::Clock;
use mfdk_time::rtsan;

/// A virtual clock that `threads` threads sleep on, such as the pull
/// host's two. It moves only while all of them sleep, to the earliest
/// instant one of them sleeps until, so the time a thread runs or waits
/// for a CPU does not pass on it. Once a thread left, it stands still and
/// a sleep returns at once.
pub struct Lockstep(Arc<Shared>);

struct Shared {
    now: AtomicU64,
    threads: usize,
    state: Mutex<State>,
    moved: Condvar,
}

struct State {
    /// The instants the sleeping threads sleep until.
    asleep: Vec<u64>,
    left: bool,
    /// The threads [`Lockstep::thread`] counted that ended.
    ended: usize,
}

thread_local! {
    static ENDS: Ends = const { Ends(RefCell::new(Vec::new())) };
}

/// The clocks the thread counts on, told as it ends.
struct Ends(RefCell<Vec<Arc<Shared>>>);

impl Drop for Ends {
    fn drop(&mut self) {
        for shared in self.0.take() {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.ended += 1;
            shared.moved.notify_all();
        }
    }
}

impl Lockstep {
    pub fn new(now: u64, threads: usize) -> Self {
        Lockstep(Arc::new(Shared {
            now: AtomicU64::new(now),
            threads,
            state: Mutex::new(State {
                // Sized here, so a sleep allocates nothing.
                asleep: Vec::with_capacity(threads),
                left: false,
                ended: 0,
            }),
            moved: Condvar::new(),
        }))
    }

    /// Counts the end of the calling thread, one of the clock's threads,
    /// however it ends: time then moves without it. A thread that panics
    /// thus fails the test where the others would sleep on, waiting for
    /// it.
    pub fn thread(&self) {
        ENDS.with(|ends| ends.0.borrow_mut().push(self.0.clone()));
    }
}

impl Clock for Lockstep {
    fn now(&self) -> u64 {
        self.0.now.load(Ordering::SeqCst)
    }

    fn sleep(&self, ns: u64) {
        let s = &*self.0;
        // The lock and the wait are the test's, not the host's.
        rtsan::allow(|| {
            let mut state = s.state.lock().unwrap();
            let t = self.now().saturating_add(ns);
            state.asleep.push(t);
            while self.now() < t && !state.left {
                let earliest = state.asleep.iter().copied().min().unwrap();
                if state.asleep.len() + state.ended == s.threads && earliest > self.now() {
                    s.now.store(earliest, Ordering::SeqCst);
                    s.moved.notify_all();
                } else {
                    state = s.moved.wait(state).unwrap();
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
        self.0.0.state.lock().unwrap().left = true;
        self.0.0.moved.notify_all();
    }
}
