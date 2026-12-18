//! The pull host: the function's own thread asks for each tick, runs it
//! and commits it, and a clock thread withholds every tick it does not
//! commit by the tick's last instant.
//!
//! Each output's writer token says which thread writes it. The step
//! claims every output's token for a tick before it runs it and releases
//! them at its commit. A tick whose last instant passes while the step is
//! elsewhere is claimed by the clock thread, which withholds it, so the
//! outputs' heads keep moving whatever the function's thread does. The
//! step still pulls and computes that tick, into scratch slots.
//!
//! ```text
//! function thread               clock thread
//!   next_tick() -> k
//!   run: claim k on every output
//!   process
//!   commit: write, release k
//!   (away past k+1's last instant)
//!                                 claim k+1, withhold, release
//!   next_tick() -> k+1, late
//!   run: process into scratch
//!   commit -> withheld
//! ```
//!
//! A video or data commit sleeps until the tick is committed or withheld.
//! An audio output is refused: its commit would wait for the fence too.
//! Once an output found another writer, by either thread, the next tick
//! is refused with [`Stop::Foreign`].

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;

use mfdk_describe::tick::{Outcome, Tick};
use mfdk_time::IndexMath;

use crate::clock::Clock;
use crate::fpenv;
use crate::lane::{
    Error, Fate, Lane, Output, POLL_NS, Pending, Place, Reason, Report, Stop, TickInputs,
    TickOutputs,
};
use crate::schedule::{Next, Profile, Schedule};
use crate::token::Holder;

/// Runs `body` on this thread with a [`Puller`] over `lane`, and a clock
/// thread beside it until `body` returns or unwinds. The clock thread runs
/// `class` first, to take its scheduling class: SCHED_FIFO at
/// [`crate::host::BAND_LOW`] where granted. A lane with an audio output is
/// refused.
pub fn run<'d, 'l, P, M, C, R>(
    lane: &mut Lane<'d, 'l, P, M>,
    clock: &C,
    stop: &AtomicBool,
    class: impl FnOnce() + Send,
    body: impl FnOnce(&mut Puller<'_, 'd, 'l, P, M, C>) -> R,
) -> Result<R, Error>
where
    M: IndexMath + Copy + Send + Sync,
    C: Clock,
{
    if let Some(output) = lane.outputs.iter().find(|o| o.audio) {
        return Err(Error::PullAudio {
            port: output.name.clone(),
        });
    }
    let done = AtomicBool::new(false);
    let schedule = lane.schedule;
    let margin = Arc::clone(&lane.margin);
    let outputs = Arc::clone(&lane.outputs);
    Ok(thread::scope(|s| {
        s.spawn(|| {
            class();
            guard(&schedule, &margin, &outputs, clock, &done)
        });
        // Set however `body` ends, so the clock thread stops and the scope
        // joins it, and re-raises a panic of `body`.
        let _done = Done(&done);
        body(&mut Puller {
            lane,
            clock,
            stop,
            fault: None,
        })
    }))
}

struct Done<'a>(&'a AtomicBool);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// The clock thread: withholds each output's tick once its last instant
/// passed and nobody claimed it, at the `margin` the lane has in force.
fn guard<M: IndexMath + Copy>(
    schedule: &Schedule<M>,
    margin: &AtomicU64,
    outputs: &[Output<'_, '_>],
    clock: &impl Clock,
    done: &AtomicBool,
) {
    let singleton = schedule.profile() == Profile::Singleton;
    while !done.load(Ordering::Acquire) {
        let mut schedule = *schedule;
        // Raised as far as the lane raised it, which a lane checked.
        let _ = schedule.raise_margin(margin.load(Ordering::Acquire));
        let now = clock.now();
        let mut wake = now.saturating_add(schedule.tick_ns());
        for output in outputs {
            let k = output.token.turn();
            let (Some(times), Some(range)) = (schedule.times(k), schedule.range(k)) else {
                continue;
            };
            if now < times.withhold {
                wake = wake.min(times.withhold);
            } else if output.token.claim(k, Holder::Clock) {
                // SAFETY: this thread holds the output's token for k.
                let w = unsafe { output.writing() };
                let fill = singleton.then_some((output.fill, output.events));
                if w.withhold(k, range, fill).is_err() {
                    output.failed.store(k, Ordering::Relaxed);
                }
                if w.foreign_found() {
                    output.foreign.store(k, Ordering::Relaxed);
                }
                output.token.release(k, Holder::Clock);
                wake = now;
            }
        }
        clock.sleep_until(wake);
    }
}

/// The function thread's handle on a lane.
pub struct Puller<'a, 'd, 'l, P, M, C> {
    lane: &'a mut Lane<'d, 'l, P, M>,
    clock: &'a C,
    stop: &'a AtomicBool,
    /// The tick whose `process` panicked; no tick is handed out after it.
    fault: Option<u64>,
}

impl<'d, 'l, P, M: IndexMath, C: Clock> Puller<'_, 'd, 'l, P, M, C> {
    /// Sleeps until the next tick is due and returns it: every tick, in
    /// index order. A singleton beyond its catch-up budget resumes at the
    /// newest due tick and reports the gap; a replica stops.
    pub fn next_tick(&mut self) -> Result<PullTick<'_, 'd, 'l, P, M, C>, Stop> {
        if let Some(tick) = self.fault {
            return Err(Stop::Fault { tick });
        }
        if let Some(stop) = self.lane.foreign {
            return Err(stop);
        }
        let tick = loop {
            if self.stop.load(Ordering::Acquire) {
                return Err(Stop::Stopped);
            }
            let lane = &mut *self.lane;
            match lane.schedule.next(lane.next, self.clock.now()) {
                None => return Err(Stop::Timeline),
                Some(Next::Wait { due, .. }) => self.clock.sleep_until(due),
                Some(Next::Beyond { tick, newest }) => {
                    if lane.schedule.profile() == Profile::Replicated {
                        return Err(Stop::Beyond { tick, newest });
                    }
                    lane.report(Report::Gap {
                        from: tick,
                        to: newest,
                    });
                    lane.next = newest;
                }
                Some(Next::Run { tick, .. }) => break tick,
            }
        };
        self.lane.next = tick + 1;
        let now = self.clock.now();
        let late = self
            .lane
            .schedule
            .times(tick)
            .is_some_and(|t| t.withhold <= now);
        Ok(PullTick {
            lane: &mut *self.lane,
            clock: self.clock,
            stop: self.stop,
            fault: &mut self.fault,
            tick,
            late,
            held: false,
            pending: None,
            finished: false,
        })
    }
}

/// A due tick of a pull host, to run and commit.
pub struct PullTick<'p, 'd, 'l, P, M: IndexMath, C: Clock> {
    lane: &'p mut Lane<'d, 'l, P, M>,
    clock: &'p C,
    stop: &'p AtomicBool,
    fault: &'p mut Option<u64>,
    tick: u64,
    late: bool,
    /// The step holds every output's token for the tick.
    held: bool,
    /// The tick as it ran.
    pending: Option<Pending>,
    finished: bool,
}

impl<P, M: IndexMath, C: Clock> PullTick<'_, '_, '_, P, M, C> {
    pub fn index(&self) -> u64 {
        self.tick
    }

    /// The tick was past its last instant when it was handed out: the
    /// clock thread withholds it, and `process` computes it into scratch.
    pub fn is_late(&self) -> bool {
        self.late
    }

    /// Runs `process` over the tick's views and params, once. A tick runs
    /// only with params covering it: without them it is withheld, and runs
    /// into scratch once they arrive. A late tick, or one the clock thread
    /// claimed first, runs into scratch too. Fails when `stop` is set or
    /// the domain is beyond its catch-up budget while it waits for params,
    /// and when `process` panics; the tick is then withheld.
    pub fn run(&mut self, process: impl FnOnce(&mut Tick<'_>, &P) -> Outcome) -> Result<(), Stop> {
        if self.pending.is_some() {
            return Ok(());
        }
        let tick = self.tick;
        let times = self.lane.schedule.times(tick).expect("a tick with times");
        let range = self.lane.schedule.range(tick).expect("a tick with times");
        let now = self.clock.now();
        self.lane.swap_readers(now);
        self.lane.prepare(tick, now);
        let mut withheld = self.late.then_some(Reason::Late);
        if self.lane.params.take(tick).is_none() {
            // The outputs stay unclaimed: the clock thread withholds the
            // tick at its last instant.
            withheld = withheld.or(Some(Reason::Preparation));
            self.pending = Some(Pending {
                tick,
                times,
                outcome: Outcome::Invalid,
                withheld,
                digest: 0,
                done: now,
            });
            if !self.await_params()? {
                return Ok(());
            }
        } else if withheld.is_none() {
            self.held = self.claim();
            if !self.held {
                withheld = Some(Reason::Late);
            }
        }
        let lane = &mut *self.lane;
        let place = if withheld.is_some() {
            Place::Scratch
        } else {
            lane.place()
        };
        lane.commit_inputs(tick);
        let params = lane.params.take(tick).expect("params covering the tick");
        let inputs = TickInputs(&lane.inputs);
        let mut outputs = TickOutputs {
            outputs: &lane.outputs,
            scratch: &mut lane.scratch,
            tick,
            place,
        };
        let mut t = Tick::new(range, times.start, &inputs, &mut outputs);
        let mode = fpenv::is_set();
        let result = catch_unwind(AssertUnwindSafe(|| process(&mut t, params)));
        if !(mode && fpenv::is_set()) && lane.schedule.profile() == Profile::Replicated {
            withheld = withheld.or(Some(Reason::Fpenv));
        }
        let mut pending = Pending {
            tick,
            times,
            outcome: Outcome::Invalid,
            withheld,
            digest: 0,
            done: self.clock.now(),
        };
        let result = match result {
            Ok(outcome) => {
                pending.outcome = outcome;
                pending.digest = lane.digest();
                Ok(())
            }
            Err(_) => {
                pending.withheld = Some(Reason::Fault);
                *self.fault = Some(tick);
                Err(Stop::Fault { tick })
            }
        };
        self.pending = Some(pending);
        result
    }

    /// Waits until the params cover the tick: true once they do, false
    /// when a singleton passed its catch-up budget and resumed past it.
    fn await_params(&mut self) -> Result<bool, Stop> {
        let lane = &mut *self.lane;
        let tick = self.tick;
        while lane.params.take(tick).is_none() {
            if self.stop.load(Ordering::Acquire) {
                return Err(Stop::Stopped);
            }
            let now = self.clock.now();
            if let Some(Next::Beyond { newest, .. }) = lane.schedule.next(tick, now) {
                if lane.schedule.profile() == Profile::Replicated {
                    return Err(Stop::Beyond { tick, newest });
                }
                lane.report(Report::Gap {
                    from: tick,
                    to: newest,
                });
                lane.next = newest;
                return Ok(false);
            }
            self.clock.sleep_until(now.saturating_add(POLL_NS));
        }
        Ok(true)
    }

    /// Claims every output's token for the tick, once the clock thread
    /// wrote the earlier ticks it owes; true when the step holds them all.
    /// A token the clock thread claimed first means the tick passed its
    /// last instant: the step withholds it on every output it claimed and
    /// releases them, so no output moves on without the tick written.
    fn claim(&mut self) -> bool {
        let tick = self.tick;
        let outputs = Arc::clone(&self.lane.outputs);
        let mut lost = false;
        for (i, output) in outputs.iter().enumerate() {
            while output.token.turn() < tick {
                self.clock
                    .sleep_until(self.clock.now().saturating_add(POLL_NS));
            }
            let claimed = output.token.claim(tick, Holder::Step);
            if !claimed && !lost {
                lost = true;
                for (j, earlier) in outputs[..i].iter().enumerate() {
                    self.withhold(j, earlier);
                }
            } else if claimed && lost {
                self.withhold(i, output);
            }
        }
        !lost
    }

    /// Withholds the tick on output `i`, whose token the step holds, and
    /// releases it.
    fn withhold(&mut self, i: usize, output: &Output<'_, '_>) {
        let lane = &mut *self.lane;
        let range = lane.schedule.range(self.tick).expect("a tick with times");
        let singleton = lane.schedule.profile() == Profile::Singleton;
        // SAFETY: the step holds the output's token for the tick.
        let w = unsafe { output.writing() };
        let fill = singleton.then_some((output.fill, output.events));
        if w.withhold(self.tick, range, fill).is_err() {
            lane.report(Report::WriteFailed {
                output: i,
                tick: self.tick,
            });
        }
        if w.foreign_found() {
            lane.found_foreign(i, self.tick);
        }
        output.token.release(self.tick, Holder::Step);
    }

    /// Sleeps until the tick's commit is decided, writes it and releases
    /// its outputs, and returns what became of it. A tick the step does not
    /// hold, late or never run, is the clock thread's to withhold.
    pub fn commit(mut self) -> Fate {
        self.finish()
    }

    fn finish(&mut self) -> Fate {
        self.finished = true;
        let lane = &mut *self.lane;
        let (fate, digest) = match self.pending.take() {
            Some(p) if self.held => {
                let verdict = loop {
                    let now = self.clock.now();
                    if let Some(verdict) = lane.verdict(&p, now) {
                        break verdict;
                    }
                    self.clock.sleep_until(lane.wake(&p, now));
                };
                // SAFETY: the step holds every output's token for the tick.
                let fate = lane.apply(&p, &verdict, |o| unsafe { o.writing() });
                for output in lane.outputs.iter() {
                    output.token.release(p.tick, Holder::Step);
                }
                (fate, p.digest)
            }
            Some(p) => (
                withheld(&lane.schedule, p.withheld.unwrap_or(Reason::Late)),
                p.digest,
            ),
            None => (withheld(&lane.schedule, Reason::Late), 0),
        };
        let outputs = Arc::clone(&lane.outputs);
        for (output, o) in outputs.iter().enumerate() {
            let tick = o.failed.swap(u64::MAX, Ordering::Relaxed);
            if tick != u64::MAX {
                lane.report(Report::WriteFailed { output, tick });
            }
            let tick = o.foreign.swap(u64::MAX, Ordering::Relaxed);
            if tick != u64::MAX {
                lane.found_foreign(output, tick);
            }
        }
        lane.report(Report::Tick {
            tick: self.tick,
            fate,
            digest,
        });
        fate
    }
}

impl<P, M: IndexMath, C: Clock> Drop for PullTick<'_, '_, '_, P, M, C> {
    /// A tick dropped uncommitted is committed, so its outputs' tokens
    /// move on, and reported.
    fn drop(&mut self) {
        if !self.finished {
            self.finish();
        }
    }
}

/// The fate of a tick the runtime withheld for `reason`.
fn withheld<M: IndexMath>(schedule: &Schedule<M>, reason: Reason) -> Fate {
    match schedule.profile() {
        Profile::Singleton => Fate::Filled(reason),
        Profile::Replicated => Fate::Withheld(reason),
    }
}
