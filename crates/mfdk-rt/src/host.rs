//! What the hosts share: the signal state a step runs on, and the
//! scheduling class of the threads that run it.

use mfdk_describe::tick::{Entry, Outcome, Tick};

/// The signal state of a function, the `self` of its `process`, built
/// with `Default` before the first tick. Its `process` calls the entry
/// point `#[mfdk::function]` emits, so a pull loop runs the compiled
/// `process` golden mode runs.
#[derive(Debug, Default)]
pub struct Signal<F>(F);

impl<F: Entry> Signal<F> {
    pub fn process(&mut self, t: &mut Tick<'_>, p: &F::Params) -> Outcome {
        self.0.mfdk_process(t, p)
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
