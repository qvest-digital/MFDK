//! The hard-rt host: one thread runs a lane's ticks, from `process` to
//! the commit, and never blocks but in its sleep until the next instant.
//!
//! The thread takes its scheduling class and the denormal mode with
//! [`crate::setup::thread`] before it calls [`run`]. A replica's tick
//! computed without the mode is withheld, and its thread watches the
//! clock for steps at each wake ([`crate::clock::Watch`]). Everything the
//! loop touches was allocated when the lane was built.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};

use mfdk_describe::tick::{Outcome, Tick};
use mfdk_time::IndexMath;

use crate::clock::{self, Clock};
use crate::fpenv;
use crate::lane::{Lane, POLL_NS, Pending, Place, Reason, Report, Stop, TickInputs, TickOutputs};
use crate::params::Take;
use crate::schedule::{Next, Profile};

/// What [`run_step`] runs on the tick thread.
pub trait Step<P> {
    /// Runs tick `tick` on `t` with the tick's params.
    fn process(&mut self, tick: u64, t: &mut Tick<'_>, p: &P) -> Outcome;

    /// Runs when tick `tick`, the last tick computed, has settled,
    /// committed or withheld, before the thread computes another, `next`
    /// being the start of the tick after it, TAI ns. It delays no commit
    /// and counts in no tick's compute, but the next tick computes once it
    /// returns. A lane with a video, data or event output holds one tick at
    /// every depth and computes no tick before the one before it settled,
    /// so this runs after every tick. An audio lane computes the next tick at
    /// its due whether this one settled or not, so this runs after a tick
    /// that settled by then; above depth 1 a tick settles at the earliest
    /// at the next one's due. A tick the reducer halted is not computed,
    /// and this does not run for it. A class-3 donor copies its state here
    /// ([`crate::host::Class3Step`]), at depth 1.
    fn settled(&mut self, tick: u64, next: u64) {
        let _ = (tick, next);
    }
}

/// Runs `lane`'s ticks through `process`, which takes each tick's number
/// beside the tick, a [`crate::host::Signal`]'s as a rule: [`run_step`]
/// with nothing to run between ticks.
#[cfg_attr(mfdk_rtsan, sanitize(realtime = "nonblocking"))]
pub fn run<P, M: IndexMath>(
    lane: &mut Lane<'_, '_, P, M>,
    process: impl FnMut(u64, &mut Tick<'_>, &P) -> Outcome,
    clock: &impl Clock,
    stop: &AtomicBool,
) -> Stop {
    struct Each<F>(F);
    impl<P, F: FnMut(u64, &mut Tick<'_>, &P) -> Outcome> Step<P> for Each<F> {
        fn process(&mut self, tick: u64, t: &mut Tick<'_>, p: &P) -> Outcome {
            (self.0)(tick, t, p)
        }
    }
    run_step(lane, &mut Each(process), clock, stop)
}

/// Runs `lane`'s ticks through `step` until `stop` is set or the lane
/// cannot go on, such as once an output found another writer. Ticks
/// computed and not yet committed when it returns are not written.
#[cfg_attr(mfdk_rtsan, sanitize(realtime = "nonblocking"))]
pub fn run_step<P, M: IndexMath>(
    lane: &mut Lane<'_, '_, P, M>,
    step: &mut impl Step<P>,
    clock: &impl Clock,
    stop: &AtomicBool,
) -> Stop {
    // The last tick computed and the next tick's start, until it settles.
    let mut computed = None;
    loop {
        if stop.load(Ordering::Acquire) {
            return Stop::Stopped;
        }
        let now = clock::wake(lane.watch.as_mut(), clock);
        // No sleep lasts more than a period, so after a backward step of
        // the clock the loop idles a period at a time, settling what is
        // pending, until the next tick is due again.
        let period = lane.schedule.tick_ns();
        settle(lane, now, clock);
        if let Some(stop) = lane.foreign {
            return stop;
        }
        if let Some((tick, next)) = computed
            && lane.pending.front().is_none_or(|p| p.tick > tick)
        {
            computed = None;
            step.settled(tick, next);
            continue;
        }
        lane.follow_margin();
        let next = match lane.schedule.next(lane.next, now) {
            None => return Stop::Timeline,
            Some(next) => next,
        };
        let tick = match next {
            Next::Beyond { tick, newest } => {
                if lane.schedule.profile() == Profile::Replicated {
                    return Stop::Beyond { tick, newest };
                }
                lane.report(Report::Gap {
                    from: tick,
                    to: newest,
                });
                lane.fill_gap(tick, newest, now);
                lane.next = newest;
                lane.unprepared = None;
                continue;
            }
            Next::Wait { due, .. } => {
                let wake = lane.pending_wake(now).map_or(due, |w| w.min(due));
                clock.sleep_until(wake, period);
                continue;
            }
            Next::Run { tick, .. } if lane.begins(tick) => tick,
            Next::Run { .. } => continue,
        };
        // A grain in place stays open until its commit, and an audio block
        // waits in the hold ring, so no more ticks run ahead of their
        // commits than the lane's gate allows.
        if lane.unprepared != Some(tick) && lane.full() {
            if let Some(wake) = lane.pending_wake(now) {
                clock.sleep_until(wake, period);
            }
            continue;
        }
        match compute(lane, step, clock, tick, now) {
            // A tick the reducer halted was not processed: no settle
            // follows it, so a donor copies no state after it.
            Ok(true) if matches!(lane.params.take(tick), Take::Halted) => {}
            Ok(true) => computed = lane.schedule.times(tick).map(|t| (tick, t.end)),
            Ok(false) => {
                let poll = now.saturating_add(POLL_NS);
                let wake = lane.pending_wake(now).map_or(poll, |w| w.min(poll));
                clock.sleep_until(wake, period);
            }
            Err(stop) => return stop,
        }
    }
}

/// Commits or withholds every pending tick whose verdict is in, in order,
/// hands the rest to the fence, and checks each output for another writer.
pub(crate) fn settle<P, M: IndexMath>(lane: &mut Lane<'_, '_, P, M>, now: u64, clock: &impl Clock) {
    while let Some(p) = lane.pending.front().copied() {
        let Some(verdict) = lane.verdict(&p, now) else {
            break;
        };
        lane.pending.pop_front();
        // SAFETY: this thread is the only one using the outputs.
        let fate = lane.apply(&p, &verdict, |o| unsafe { o.writing() });
        lane.report(Report::Tick {
            tick: p.tick,
            fate,
            digest: p.digest,
            written: clock.now(),
        });
    }
    lane.ask(now);
    for output in 0..lane.outputs.len() {
        // SAFETY: as above.
        let w = unsafe { lane.outputs[output].writing() };
        w.check_foreign();
        if w.foreign_found() {
            lane.found_foreign(output, lane.next);
        }
    }
}

/// Runs `step` for due tick `tick` and queues it for its commit. A tick
/// whose params do not cover it at its first wake is queued withheld, and
/// computed into scratch once they do; `Ok(false)` while it waits. A tick
/// the reducer halted is queued withheld and not computed.
fn compute<P, M: IndexMath>(
    lane: &mut Lane<'_, '_, P, M>,
    step: &mut impl Step<P>,
    clock: &impl Clock,
    tick: u64,
    now: u64,
) -> Result<bool, Stop> {
    let (Some(times), Some(range)) = (lane.schedule.times(tick), lane.schedule.range(tick)) else {
        return Err(Stop::Timeline);
    };
    let unprepared = lane.unprepared == Some(tick);
    if !unprepared {
        lane.swap_readers(now);
        lane.prepare(tick, now);
    }
    let place = if unprepared {
        Place::Scratch
    } else {
        lane.place()
    };
    let withheld = |reason| Pending {
        tick,
        times,
        outcome: Outcome::Invalid,
        withheld: Some(reason),
        digest: 0,
        done: now,
    };
    match lane.params.take(tick) {
        Take::Uncovered => {
            if !unprepared {
                lane.unprepared = Some(tick);
                lane.pending.push_back(withheld(Reason::Preparation));
            }
            return Ok(false);
        }
        Take::Halted => {
            lane.commit_inputs(tick);
            lane.next = tick + 1;
            if unprepared {
                lane.unprepared = None;
            } else {
                lane.pending.push_back(withheld(Reason::Halted));
            }
            return Ok(true);
        }
        Take::Params(_) => {}
    }
    lane.commit_inputs(tick);
    let Take::Params(params) = lane.params.take(tick) else {
        unreachable!("params covering the tick");
    };
    let inputs = TickInputs(&lane.inputs);
    let mut outputs = TickOutputs {
        outputs: &lane.outputs,
        scratch: &mut lane.scratch,
        tick,
        place,
    };
    let mut t = Tick::new(range, times.start, &inputs, &mut outputs).with_members(&lane.members);
    if let Some(records) = lane.records.as_deref() {
        t = t.with_records(records);
    }
    let mode = fpenv::is_set();
    let outcome = catch_unwind(AssertUnwindSafe(|| step.process(tick, &mut t, params)))
        .map_err(|_| Stop::Fault { tick })?;
    let mode = mode && fpenv::is_set();
    lane.next = tick + 1;
    if unprepared {
        lane.unprepared = None;
        return Ok(true);
    }
    let digest = lane.digest();
    let replicated = lane.schedule.profile() == Profile::Replicated;
    lane.pending.push_back(Pending {
        tick,
        times,
        outcome,
        withheld: (replicated && !mode).then_some(Reason::Fpenv),
        digest,
        done: clock.now(),
    });
    Ok(true)
}
