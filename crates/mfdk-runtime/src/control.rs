//! The control plane's threads: the arrival observer and the leader, which
//! run while the lane is built and while it runs, and those that run beside
//! the lane.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use mfdk_describe::describe::Component;
use mfdk_replica::baseline::Splice;
use mfdk_replica::contact;
use mfdk_replica::leader::Passes;
use mfdk_rt::schedule::Schedule;
use mfdk_time::{Mxl, Rate};

use crate::exit::Exit;
use crate::instance::Instance;
use crate::{ARRIVALS, arrivals, replica};

/// A replica's control threads, each running until the stop: one that
/// ends before it stops the replica, as `the <name> thread ended`.
/// Dropped, it sets the stop and joins them, so none outlives a start that
/// failed, the scope raises no panic of theirs again and the process keeps
/// its exit code.
pub(crate) struct Control<'s> {
    stop: &'s AtomicBool,
    pub(crate) threads: Vec<(&'static str, thread::ScopedJoinHandle<'s, ()>)>,
}

impl<'s> Control<'s> {
    pub(crate) fn new(stop: &'s AtomicBool) -> Control<'s> {
        let threads = Vec::new();
        Control { stop, threads }
    }

    /// Runs `body` on a thread named `name`.
    pub(crate) fn spawn<'e>(
        &mut self,
        s: &'s thread::Scope<'s, 'e>,
        name: &'static str,
        body: impl FnOnce() + Send + 's,
    ) -> Result<(), Exit> {
        let h = thread::Builder::new()
            .name(name.into())
            .spawn_scoped(s, body)
            .map_err(|e| Exit::error(format!("the {name} thread: {e}")))?;
        self.threads.push((name, h));
        Ok(())
    }

    /// Whether the thread named `name` runs.
    pub(crate) fn runs(&self, name: &str) -> bool {
        self.threads
            .iter()
            .any(|(n, h)| *n == name && !h.is_finished())
    }

    /// The exit `replica`'s log stopped with, or else, joined, the first
    /// control thread that ended before the stop was set: each runs until
    /// the stop, so one that ended before it panicked, and its ticks would
    /// otherwise be withheld unseen. The exit is the one it panicked with,
    /// if any, else `the <name> thread ended`, 1. Once the lane or a
    /// thread that refused set the stop, the threads end on it, and the
    /// lane's exit names the cause instead. The stop is read after the
    /// threads are looked at, so a thread seen ended with the stop still
    /// unset ended before it.
    pub(crate) fn stopped(&mut self, replica: Option<&replica::Replica>) -> Option<Exit> {
        if let Some(exit) = replica.and_then(replica::Replica::stopped) {
            return Some(exit);
        }
        let at = self.threads.iter().position(|(_, h)| h.is_finished())?;
        if self.stop.load(Ordering::Acquire) {
            return None;
        }
        let (name, h) = self.threads.swap_remove(at);
        // A thread that found an invariant broken panics with its exit.
        let exit = h.join().err().and_then(|p| p.downcast::<Exit>().ok());
        Some(exit.map_or_else(|| Exit::error(format!("the {name} thread ended")), |e| *e))
    }
}

impl Drop for Control<'_> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for (_, h) in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

/// The control plane, from the wait for the lane's inputs to the end: who
/// writes the log, and what the leader and the arrival observer read.
pub(crate) struct Plane<'a, 'i, 'l, F: Component> {
    pub instance: &'i Instance<'i, 'l, F>,
    /// A replica with the set's starting timing.
    pub replica: Option<&'a (replica::Replica, contact::Timing)>,
    pub logged: &'a replica::Live,
    /// What the arrival observer last saw of each input: a replica's, which
    /// its leader and reducer read, or a singleton's, which its input loop
    /// reads.
    pub seen: &'a Mutex<Vec<arrivals::Seen>>,
    /// The leader's copy of the schedule, which gives each tick's instants:
    /// set up as the lane's is, its margin moved to each entry's.
    pub led: Schedule<Mxl<'l>>,
    pub splices: &'a [Splice],
    pub tick_rate: Rate,
    pub passes: Passes<'a>,
}

impl<'a, F: Component> Plane<'a, '_, '_, F> {
    pub(crate) fn replica(&self) -> Option<&'a replica::Replica> {
        self.replica.map(|(r, _)| r)
    }
}

impl<F: Component> Plane<'_, '_, '_, F>
where
    F::Config: Sync,
{
    /// Runs the arrival observer.
    pub(crate) fn arrivals<'s>(
        &'s self,
        s: &'s thread::Scope<'s, '_>,
        control: &mut Control<'s>,
        stop: &'s AtomicBool,
    ) -> Result<(), Exit> {
        control.spawn(s, ARRIVALS, move || {
            (self.instance).observe((self.replica(), self.logged), self.seen, stop)
        })
    }

    /// Runs a replica's leader.
    pub(crate) fn leader<'s>(
        &'s self,
        s: &'s thread::Scope<'s, '_>,
        control: &mut Control<'s>,
        stop: &'s AtomicBool,
    ) -> Result<(), Exit> {
        let Some((r, t)) = self.replica else {
            return Ok(());
        };
        let followed: &[u16] = &self.instance.followed;
        let leading = (self.tick_rate, t.lead_min(), followed, self.passes);
        control.spawn(s, "leader", move || {
            r.lead(&self.led, self.splices, leading, stop)
        })
    }
}
