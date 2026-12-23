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
//! In a lane whose outputs are all audio the step claims no token: it
//! renders each tick into the outputs' hold rings and hands it over at
//! its commit, which returns at once, and the clock thread commits it
//! once its verdict is in, the fence's for a replica, by its last instant.
//! A tick the step withholds itself, late, without params or faulted, or
//! hands out and never runs, is handed over too, so the clock thread
//! reports every tick behind its writes; only a tick the full hand-over
//! ring refuses is reported by the step.
//!
//! ```text
//! function thread               clock thread
//!   next_tick() -> k
//!   run: process into ring k
//!   commit: hand k over  ---->
//!   next_tick() -> k+1            verdict for k: claim, commit, release
//! ```
//!
//! Once the step finds another writer on an output, the next tick is
//! refused with [`Stop::Foreign`]; once the clock thread finds one, the
//! tick after the step's next commit is.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;

use mfdk_describe::tick::{Outcome, Tick};
use mfdk_time::IndexMath;

use crate::clock::{self, Clock, Watch};
use crate::fault::InCall;
use crate::fpenv;
use crate::lane::{
    self, Commits, Fate, Fence, Lane, Output, POLL_NS, Pending, Place, Reason, Report, Stop,
    Verdict,
};
use crate::params::{Margins, Take};
use crate::schedule::{Next, Profile, Schedule};
use crate::token::Holder;

/// Enters each `process` call of the function thread in the fault record,
/// so a fatal signal in it is recorded with the call.
pub trait Enter {
    /// Enters the `process` call of the tick at boundary `start`, until
    /// the returned call drops.
    fn enter(&mut self, start: u64) -> InCall<'_>;
}

/// [`run_entered`] with no call entered in the fault record.
pub fn run<'d, 'l, P, M, C, R>(
    lane: &mut Lane<'d, 'l, P, M>,
    clock: &C,
    stop: &AtomicBool,
    class: impl FnOnce() + Send,
    body: impl FnOnce(&mut Puller<'_, 'd, 'l, P, M, C>) -> R,
) -> R
where
    M: IndexMath + Copy + Send + Sync,
    C: Clock,
{
    run_entered(lane, clock, stop, class, None, body)
}

/// Runs `body` on this thread with a [`Puller`] over `lane`, and a clock
/// thread beside it until `body` returns or unwinds. Each `process` call
/// is entered on `enter`, if given. The clock thread runs
/// `class` first, to take its scheduling class: SCHED_FIFO at
/// [`crate::host::BAND_LOW`] where granted. In a lane whose outputs are
/// all audio the clock thread commits the ticks, and takes the lane's fence
/// while it runs. A replica's clock thread watches the clock for steps at
/// each wake ([`Watch`]).
pub fn run_entered<'d, 'l, P, M, C, R>(
    lane: &mut Lane<'d, 'l, P, M>,
    clock: &C,
    stop: &AtomicBool,
    class: impl FnOnce() + Send,
    enter: Option<&mut dyn Enter>,
    body: impl FnOnce(&mut Puller<'_, 'd, 'l, P, M, C>) -> R,
) -> R
where
    M: IndexMath + Copy + Send + Sync,
    C: Clock,
{
    let done = AtomicBool::new(false);
    let schedule = lane.schedule;
    let margin = MarginAt {
        log: lane.params.margins(),
        start: (schedule.profile() == Profile::Replicated).then(|| schedule.timing().margin),
        lane: Arc::clone(&lane.margin),
        raised: Arc::clone(&lane.raised),
    };
    let outputs = Arc::clone(&lane.outputs);
    let start = Arc::clone(&lane.start);
    let mut commits = if lane.audio {
        lane.commits.take()
    } else {
        None
    };
    // Taken only for the clock thread's commits: in a lane with a video or
    // data output the step asks the fence.
    let mut fence = commits.as_ref().and_then(|_| lane.fence.take());
    // The clock thread is the scheduler: its wakes watch the clock.
    let mut watch = lane.watch.take();
    let ended = thread::scope(|s| {
        s.spawn(|| {
            class();
            // The lane's ticks run from its first, which the process moves
            // until the step starts the lane and which the tokens name.
            while !start.started() && !done.load(Ordering::Acquire) {
                clock.sleep(schedule.tick_ns() / 8);
            }
            let watch = watch.as_mut();
            match commits.as_mut() {
                Some(commits) => commit(
                    &schedule, &margin, &outputs, commits, &mut fence, watch, clock, &done,
                ),
                None => guard(&schedule, &margin, &outputs, watch, clock, &done),
            }
        });
        // Set however `body` ends, so the clock thread stops and the scope
        // joins it, and re-raises a panic of `body`.
        let _done = Done(&done);
        body(&mut Puller {
            lane,
            clock,
            stop,
            fault: None,
            enter: enter.map(|e| e as &mut dyn Enter),
        })
    });
    lane.commits = lane.commits.take().or(commits);
    lane.fence = lane.fence.take().or(fence);
    lane.watch = lane.watch.take().or(watch);
    ended
}

struct Done<'a>(&'a AtomicBool);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// The margin a clock thread times tick k at: the one the params carry
/// for k, from the tick its timing entry applies to; before the first, a
/// replica's M at the start and a singleton's own. Never below the one an
/// opened input raised a singleton to, as the lane computes no tick
/// earlier.
struct MarginAt {
    log: Margins,
    start: Option<u64>,
    lane: Arc<AtomicU64>,
    raised: Arc<AtomicU64>,
}

impl MarginAt {
    fn at(&self, k: u64) -> u64 {
        (self.log.at(k).or(self.start))
            .unwrap_or_else(|| self.lane.load(Ordering::Acquire))
            .max(self.raised.load(Ordering::Acquire))
    }
}

/// The clock thread: withholds each output's tick once its last instant
/// passed and nobody claimed it, at the margin in force at that tick.
#[cfg_attr(mfdk_rtsan, sanitize(realtime = "nonblocking"))]
fn guard<M: IndexMath + Copy>(
    schedule: &Schedule<M>,
    margin: &MarginAt,
    outputs: &[Output<'_, '_>],
    mut watch: Option<&mut Watch>,
    clock: &impl Clock,
    done: &AtomicBool,
) {
    let singleton = schedule.profile() == Profile::Singleton;
    while !done.load(Ordering::Acquire) {
        let now = clock::wake(watch.as_deref_mut(), clock);
        let mut wake = u64::MAX;
        for output in outputs {
            let k = output.token.turn();
            let mut schedule = *schedule;
            // An M past the timeline keeps the schedule's.
            let _ = schedule.set_margin(margin.at(k));
            let (Some(times), Some(range)) = (schedule.times(k), schedule.range(k)) else {
                continue;
            };
            if now < times.withhold {
                wake = wake.min(times.withhold);
            } else if output.token.claim(k, Holder::Clock) {
                // SAFETY: this thread holds the output's token for k.
                let w = unsafe { output.writing() };
                let fill = singleton.then_some((output.fill, output.events));
                if let Err(e) = w.withhold(k, range, fill) {
                    output.failed_status.store(e.status(), Ordering::Relaxed);
                    output.failed.store(k, Ordering::Release);
                }
                if w.foreign_found() {
                    output.foreign.store(k, Ordering::Relaxed);
                }
                output.token.release(k, Holder::Clock);
                wake = now;
            }
        }
        clock.sleep_until(wake, schedule.tick_ns());
    }
}

/// The clock thread of a lane whose outputs are all audio, at the margin
/// in force at each tick: it commits each tick the step handed over once
/// its verdict is in, withholds each tick nobody handed over by its last
/// instant, and reports what became of every tick handed over.
#[cfg_attr(mfdk_rtsan, sanitize(realtime = "nonblocking"))]
#[expect(
    clippy::too_many_arguments,
    reason = "a struct for them would have this one use"
)]
fn commit<M: IndexMath + Copy>(
    schedule: &Schedule<M>,
    margin: &MarginAt,
    outputs: &[Output<'_, '_>],
    commits: &mut Commits,
    fence: &mut Option<Box<dyn Fence + Send>>,
    mut watch: Option<&mut Watch>,
    clock: &impl Clock,
    done: &AtomicBool,
) {
    let singleton = schedule.profile() == Profile::Singleton;
    while !done.load(Ordering::Acquire) {
        let now = clock::wake(watch.as_deref_mut(), clock);
        // Every output's token passes on this thread alone, together.
        let k = outputs[0].token.turn();
        let mut schedule = *schedule;
        // An M past the timeline keeps the schedule's.
        let _ = schedule.set_margin(margin.at(k));
        commits.take();
        let front = commits.taken.front().copied();
        let (Some(times), Some(range)) = (schedule.times(k), schedule.range(k)) else {
            clock.sleep(schedule.tick_ns());
            continue;
        };
        let verdict = match front {
            // Withheld here before the step handed it over.
            Some(p) if p.tick < k => {
                let fenced = fence
                    .as_deref()
                    .is_some_and(|f| f.clock_fenced(p.times.earliest));
                commits.report(Report::Tick {
                    tick: p.tick,
                    fate: withheld(&schedule, p.withheld.unwrap_or(Reason::Late), fenced),
                    digest: p.digest,
                    written: clock.now(),
                });
                commits.taken.pop_front();
                continue;
            }
            Some(p) if p.tick == k => {
                let fence = fence.as_deref_mut().map(|f| f as &mut dyn Fence);
                lane::verdict(schedule.profile(), schedule.allowance(), fence, &p, now)
            }
            _ => {
                let fenced = fence
                    .as_deref()
                    .is_some_and(|f| f.clock_fenced(times.earliest));
                let reason = lane::clocked(Reason::Late, fenced);
                (now >= times.withhold).then_some(Verdict::Withhold(reason))
            }
        };
        let Some(verdict) = verdict else {
            if let Some(fence) = fence.as_deref_mut() {
                let asked = &mut commits.asked;
                lane::ask(schedule.allowance(), fence, &commits.taken, asked, now);
            }
            let wake = match front {
                Some(p) if p.tick == k => lane::wake(&p, now),
                Some(_) => times.withhold,
                None if now < times.earliest => times.earliest,
                None => now.saturating_add(POLL_NS).min(times.withhold),
            };
            // A period at most, so a backward step idles a period at a time.
            clock.sleep_until(wake, schedule.tick_ns());
            continue;
        };
        for (i, output) in outputs.iter().enumerate() {
            if !output.token.claim(k, Holder::Clock) {
                continue;
            }
            // SAFETY: this thread holds the output's token for k, and with
            // it tick k's block, which the step handed over or never took.
            let w = unsafe { output.writing() };
            let shown = fence.as_deref_mut().map(|f| f as &mut dyn Fence);
            lane::show_withheld(shown, i, output, w, k, &verdict);
            // On the ring of the tick's own report, ahead of it.
            if let Err(e) = lane::write(output, w, k, range.clone(), &verdict, singleton) {
                commits.report(Report::WriteFailed {
                    output: i,
                    tick: k,
                    status: e.status(),
                });
            }
            if w.foreign_found() {
                output.foreign.store(k, Ordering::Relaxed);
            }
            output.token.release(k, Holder::Clock);
        }
        if let Some(p) = front.filter(|p| p.tick == k) {
            commits.taken.pop_front();
            commits.report(Report::Tick {
                tick: k,
                fate: lane::fate(&verdict, singleton),
                digest: p.digest,
                written: clock.now(),
            });
        }
    }
}

/// The function thread's handle on a lane.
pub struct Puller<'a, 'd, 'l, P, M, C> {
    lane: &'a mut Lane<'d, 'l, P, M>,
    clock: &'a C,
    stop: &'a AtomicBool,
    /// The tick whose `process` panicked; no tick is handed out after it.
    fault: Option<u64>,
    enter: Option<&'a mut dyn Enter>,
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
            let now = self.clock.now();
            lane.follow_margin();
            match lane.schedule.next(lane.next, now) {
                None => return Err(Stop::Timeline),
                // A period at most, so a backward step idles a period at a
                // time.
                Some(Next::Wait { due, .. }) => {
                    self.clock.sleep_until(due, lane.schedule.tick_ns())
                }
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
                Some(Next::Run { tick, .. }) if lane.begins(tick) => break tick,
                Some(Next::Run { .. }) => {}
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
            enter: self.enter.as_mut().map(|e| &mut **e as &mut dyn Enter),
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
    enter: Option<&'p mut dyn Enter>,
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
    /// into scratch once they arrive. A tick the reducer halted is
    /// withheld and does not run. A late tick, or one the clock thread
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
        let mut halted = matches!(self.lane.params.take(tick), Take::Halted);
        if matches!(self.lane.params.take(tick), Take::Uncovered) {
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
                suspect: self.lane.suspect,
            });
            match self.await_params()? {
                Some(h) => halted = h,
                None => return Ok(()),
            }
        } else if !halted && withheld.is_none() && self.lane.audio {
            // Ring k is free once every output's ring passed tick k - len.
            let free = |o: &Output<'_, '_>| tick < o.token.turn().saturating_add(o.ring());
            if !self.lane.outputs.iter().all(free) {
                withheld = Some(Reason::Late);
            }
        } else if !halted && withheld.is_none() {
            self.held = self.claim();
            if !self.held {
                withheld = Some(Reason::Late);
            }
        }
        if halted {
            // Withheld unprocessed, its outputs unclaimed, as above.
            self.lane.commit_inputs(tick);
            self.pending = Some(Pending {
                tick,
                times,
                outcome: Outcome::Invalid,
                withheld: withheld.or(Some(Reason::Halted)),
                digest: 0,
                done: now,
                suspect: self.lane.suspect,
            });
            return Ok(());
        }
        let lane = &mut *self.lane;
        let place = if withheld.is_some() {
            Place::Scratch
        } else {
            lane.place()
        };
        let (mode, call, result) = lane.with_tick(tick, range, times.start, place, |t, params| {
            let mode = fpenv::is_set();
            let call = self.enter.as_mut().map(|e| e.enter(times.start));
            let result = catch_unwind(AssertUnwindSafe(|| process(t, params)));
            (mode, call, result)
        });
        // Recorded as a fatal signal is, so the restart halts here.
        if let (Err(_), Some(call)) = (&result, &call)
            && let Err(e) = call.write()
        {
            unrecorded(tick, &e);
        }
        drop(call);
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
            suspect: lane.suspect,
        };
        let result = match result {
            Ok(outcome) => {
                // One that waited for its params ran past the wait.
                if pending.withheld != Some(Reason::Preparation) {
                    lane.ran(tick, &times, now, pending.done);
                }
                (pending.digest, pending.outcome) = lane.digest(tick, outcome, self.clock);
                pending.suspect = lane.suspect;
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

    /// Waits until the params cover the tick: whether the reducer halted
    /// it once they do, `None` when a singleton passed its catch-up budget
    /// and resumed past it.
    fn await_params(&mut self) -> Result<Option<bool>, Stop> {
        let lane = &mut *self.lane;
        let tick = self.tick;
        while matches!(lane.params.take(tick), Take::Uncovered) {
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
                return Ok(None);
            }
            self.clock.sleep(POLL_NS.min(lane.schedule.tick_ns()));
        }
        Ok(Some(matches!(lane.params.take(tick), Take::Halted)))
    }

    /// Claims every output's token for the tick, once the clock thread
    /// wrote the earlier ticks it owes; true when the step holds them all.
    /// A token the clock thread claimed first means the tick passed its
    /// last instant: the step withholds it on every output it claimed and
    /// releases them, so no output moves on without the tick written.
    fn claim(&mut self) -> bool {
        let tick = self.tick;
        let outputs = Arc::clone(&self.lane.outputs);
        let poll = POLL_NS.min(self.lane.schedule.tick_ns());
        let mut lost = false;
        for (i, output) in outputs.iter().enumerate() {
            while output.token.turn() < tick {
                self.clock.sleep(poll);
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
        if let Err(e) = w.withhold(self.tick, range, fill) {
            lane.report(Report::WriteFailed {
                output: i,
                tick: self.tick,
                status: e.status(),
            });
        }
        if w.foreign_found() {
            lane.found_foreign(i, self.tick);
        }
        output.token.release(self.tick, Holder::Step);
    }

    /// Sleeps until the tick's commit is decided, writes it and releases
    /// its outputs, and returns what became of it. A tick the step does not
    /// hold, late or never run, is the clock thread's to withhold. A tick
    /// of an audio lane, rendered into its hold rings, withheld or never
    /// run, is handed to the clock thread at once, `None`: its fate is
    /// reported once it is written.
    pub fn commit(mut self) -> Option<Fate> {
        self.finish()
    }

    fn finish(&mut self) -> Option<Fate> {
        self.finished = true;
        let lane = &mut *self.lane;
        let mut pending = self.pending.take();
        let mut handed = false;
        if pending.is_none() && lane.audio {
            // Never run: withheld late, as the clock thread withholds a
            // tick it gets no verdict for.
            pending = lane.schedule.times(self.tick).map(|times| Pending {
                tick: self.tick,
                times,
                outcome: Outcome::Invalid,
                withheld: Some(Reason::Late),
                digest: 0,
                done: self.clock.now(),
                suspect: lane.suspect,
            });
        }
        // Rendered into the hold rings, withheld or never run: the clock
        // thread writes it and reports it behind its writes, on one ring.
        if let Some(p) = pending.filter(|_| lane.audio) {
            match lane.handed.push(p) {
                Ok(()) => (pending, handed) = (None, true),
                Err(p) => {
                    pending = Some(Pending {
                        withheld: p.withheld.or(Some(Reason::Late)),
                        ..p
                    })
                }
            }
        }
        let settled = match pending {
            None if handed => None,
            Some(p) if self.held => {
                let verdict = loop {
                    let now = self.clock.now();
                    if let Some(verdict) = lane.verdict(&p, now) {
                        break verdict;
                    }
                    let period = lane.schedule.tick_ns();
                    self.clock.sleep_until(lane::wake(&p, now), period);
                };
                // SAFETY: the step holds every output's token for the tick.
                let fate = lane.apply(&p, &verdict, |o| unsafe { o.writing() });
                for output in lane.outputs.iter() {
                    output.token.release(p.tick, Holder::Step);
                }
                Some((fate, p.digest))
            }
            Some(p) => {
                let fenced = lane.clock_fenced(p.times.earliest);
                let reason = p.withheld.unwrap_or(Reason::Late);
                Some((withheld(&lane.schedule, reason, fenced), p.digest))
            }
            None => {
                let times = lane.schedule.times(self.tick);
                let fenced = times.is_some_and(|t| lane.clock_fenced(t.earliest));
                Some((withheld(&lane.schedule, Reason::Late, fenced), 0))
            }
        };
        let outputs = Arc::clone(&lane.outputs);
        for (output, o) in outputs.iter().enumerate() {
            let tick = o.failed.swap(u64::MAX, Ordering::Acquire);
            if tick != u64::MAX {
                let status = o.failed_status.load(Ordering::Relaxed);
                lane.report(Report::WriteFailed {
                    output,
                    tick,
                    status,
                });
            }
            let tick = o.foreign.swap(u64::MAX, Ordering::Relaxed);
            if tick != u64::MAX {
                lane.found_foreign(output, tick);
            }
        }
        let (fate, digest) = settled?;
        lane.report(Report::Tick {
            tick: self.tick,
            fate,
            digest,
            written: self.clock.now(),
        });
        Some(fate)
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

/// Says the record of a panic in tick `tick` was not written, so the
/// restart runs the tick again: once, as the host exits on the fault.
#[cold]
#[expect(clippy::disallowed_macros, reason = "the host exits after the fault")]
fn unrecorded(tick: u64, e: &std::io::Error) {
    eprintln!("mfdk: the panic in tick {tick} was not recorded: {e}");
}

/// The fate of a tick the runtime withheld for `reason`, a replica's for
/// the clock where `fenced` ([`lane::clocked`]).
fn withheld<M: IndexMath>(schedule: &Schedule<M>, reason: Reason, fenced: bool) -> Fate {
    match schedule.profile() {
        Profile::Singleton => Fate::Filled(reason),
        Profile::Replicated => Fate::Withheld(lane::clocked(reason, fenced)),
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use mfdk_describe::describe::Fill;
    use mfdk_mxl::domain::Domain;
    use mfdk_mxl::flow::{Essence, FlowDef, Scan};
    use mfdk_mxl::member_flow_id;
    use mfdk_time::{Mxl, Rate};

    use super::*;
    use crate::lane::OutputSpec;
    use crate::params::{Margin, Slot, feed};
    use crate::schedule::Timing;

    const MS: u64 = 1_000_000;

    /// A clock that stands at an instant past the due time and short of
    /// the last one.
    struct Fixed(u64);

    impl Clock for Fixed {
        fn now(&self) -> u64 {
            self.0
        }

        fn sleep(&self, _: u64) {}
    }

    // The clock thread took the tick on the second output first, so the
    // step withholds it on the one it holds. The block there is longer than
    // libmxl writes at once, and the failed write is reported with its
    // status.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    #[allow(clippy::disallowed_methods, reason = "off RT")]
    fn a_failed_write_of_a_tick_the_step_withholds_carries_its_status() {
        let runtime = std::env::var("MFDK_DOMAIN_RUNTIME").unwrap();
        // SAFETY: the path names libmxl, whose initialisers need nothing
        // from the caller.
        let libmxl = unsafe { mxl_sys::Libmxl::new(format!("{runtime}/lib/libmxl.so.1")) }.unwrap();
        let dir = tempfile::tempdir_in("/dev/shm").unwrap();
        let domain = Domain::open(&libmxl, dir.path()).unwrap();
        let math = Mxl::new(&libmxl);
        let audio = Rate::new(48000, 1).unwrap();
        let timing = Timing {
            margin: 10 * MS,
            hold: 10 * MS,
            window: 8 * MS,
            compute: 2 * MS,
            jitter: 0,
        };
        let profile = Profile::Singleton;
        let schedule = Schedule::new(math, audio, 48000, 1, true, profile, timing).unwrap();
        let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
        let times = schedule.times(first).unwrap();
        let (mut feeder, taker) = feed::<u8>();
        let slot = Slot {
            from: first,
            params: Some(Box::new(1)),
        };
        assert!(feeder.push(slot, times.start, times.start).is_ok());
        feeder.cover(u64::MAX);
        let output = |name: &str, rate, essence| OutputSpec {
            name: name.into(),
            def: FlowDef {
                id: member_flow_id("6a1f0c2e-9d3b-4e5a-8f7c-1b2d3e4f5a6b", name.len() as u32),
                label: "test".into(),
                group_hint: format!("test:{name}"),
                lateness: None,
                its_shift: Vec::new(),
                ordered_merge: false,
                rate,
                essence,
            },
            fill: Fill::None,
            constant: vec![],
            events: None,
        };
        let picture = Essence::Video {
            media_type: "video/v210".into(),
            width: 64,
            height: 4,
            scan: Scan::Progressive,
            colorspace: "BT709".into(),
            transfer: "SDR".into(),
        };
        let outputs = vec![
            output("sound", audio, Essence::Audio { channels: 1 }),
            output("picture", Rate::new(50, 1).unwrap(), picture),
        ];
        let (mut lane, mut reports, _opener) =
            Lane::new(&domain, schedule, 1, first, taker, vec![], outputs, None).unwrap();
        assert!(lane.begins(first));
        assert!(lane.outputs[1].token.claim(first, Holder::Clock));
        let (clock, stop) = (Fixed(times.earliest), AtomicBool::new(false));
        let mut puller = Puller {
            lane: &mut lane,
            clock: &clock,
            stop: &stop,
            fault: None,
            enter: None,
        };
        let mut tick = puller.next_tick().unwrap();
        tick.run(|_, _| Outcome::Write).unwrap();
        let failed = Report::WriteFailed {
            output: 0,
            tick: first,
            status: mxl_sys::MXL_ERR_INVALID_ARG,
        };
        assert_eq!(reports.pop(), Some(failed));
    }

    // An input that opened raised a singleton's margin past the one its
    // log holds from tick 3: timed at the log's, the clock thread would
    // withhold every tick before the lane computes it.
    #[test]
    fn the_clock_thread_times_no_tick_below_the_raised_margin() {
        let (mut feeder, taker) = feed::<u8>();
        let logged = |from, margin| Margin { from, margin };
        assert!(feeder.margin(logged(3, 60)).is_ok());
        assert!(feeder.margin(logged(5, 120)).is_ok());
        feeder.cover(10);
        let margin = MarginAt {
            log: taker.margins(),
            start: None,
            lane: Arc::new(AtomicU64::new(110)),
            raised: Arc::new(AtomicU64::new(110)),
        };
        assert_eq!([2, 3, 4, 5].map(|k| margin.at(k)), [110, 110, 110, 120]);
        margin.raised.store(0, Ordering::Release);
        assert_eq!([2, 3].map(|k| margin.at(k)), [110, 60]);
    }
}
