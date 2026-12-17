//! The hard-rt host: one thread runs a lane's ticks, from `process` to
//! the commit, and never blocks but in its sleep until the next instant.
//!
//! The thread takes its SCHED_FIFO priority with [`crate::host::run_fifo`]
//! before it calls [`run`]. Everything the loop touches was allocated when
//! the lane was built.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};

use mfdk_describe::tick::{Outcome, Tick};
use mfdk_time::IndexMath;

use crate::clock::Clock;
use crate::lane::{Lane, Pending, Reason, Report, Stop, TickInputs, TickOutputs};
use crate::schedule::{Next, Profile};

/// Runs `lane`'s ticks through `process`, a [`crate::host::Signal`]'s
/// as a rule, until `stop` is set or the lane cannot go on. Ticks
/// computed and not yet committed when it returns are not written.
pub fn run<P, M: IndexMath>(
    lane: &mut Lane<'_, '_, P, M>,
    mut process: impl FnMut(&mut Tick<'_>, &P) -> Outcome,
    clock: &impl Clock,
    stop: &AtomicBool,
) -> Stop {
    loop {
        if stop.load(Ordering::Acquire) {
            return Stop::Stopped;
        }
        let now = clock.now();
        settle(lane, now);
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
                lane.next = newest;
                continue;
            }
            Next::Wait { due, .. } => {
                clock.sleep_until(lane.pending_wake(now).map_or(due, |w| w.min(due)));
                continue;
            }
            Next::Run { tick, .. } => tick,
        };
        // A tick in place holds its grain open until its commit, so no
        // more ticks run ahead of their commits than the depth allows.
        if lane.pending.len() >= usize::from(lane.depth) {
            if let Some(wake) = lane.pending_wake(now) {
                clock.sleep_until(wake);
            }
            continue;
        }
        if let Err(stop) = compute(lane, &mut process, clock, tick, now) {
            return stop;
        }
    }
}

/// Commits or withholds every pending tick whose verdict is in, in order,
/// and checks each output for another writer.
pub(crate) fn settle<P, M: IndexMath>(lane: &mut Lane<'_, '_, P, M>, now: u64) {
    while let Some(p) = lane.pending.front().copied() {
        let Some(verdict) = lane.verdict(&p, now) else {
            break;
        };
        lane.pending.pop_front();
        // SAFETY: this thread is the only one using the outputs.
        let fate = lane.apply(&p, &verdict, |o| Some(unsafe { o.writing() }));
        lane.report(Report::Tick { tick: p.tick, fate });
    }
    for output in 0..lane.outputs.len() {
        // SAFETY: as above.
        if unsafe { lane.outputs[output].writing() }.check_foreign() {
            let tick = lane.next;
            lane.report(Report::Foreign { output, tick });
        }
    }
}

/// Runs `process` for due tick `tick`, or withholds it when its params do
/// not cover it, and queues it for its commit.
fn compute<P, M: IndexMath>(
    lane: &mut Lane<'_, '_, P, M>,
    process: &mut impl FnMut(&mut Tick<'_>, &P) -> Outcome,
    clock: &impl Clock,
    tick: u64,
    now: u64,
) -> Result<(), Stop> {
    let (Some(times), Some(range)) = (lane.schedule.times(tick), lane.schedule.range(tick)) else {
        return Err(Stop::Timeline);
    };
    lane.next = tick + 1;
    lane.swap_readers();
    lane.prepare(tick, now);
    let place = lane.place();
    let Some(params) = lane.params.take(tick) else {
        lane.pending.push_back(Pending {
            tick,
            times,
            outcome: Outcome::Invalid,
            withheld: Some(Reason::Preparation),
            digest: 0,
            done: now,
        });
        return Ok(());
    };
    let inputs = TickInputs(&lane.inputs);
    let mut outputs = TickOutputs {
        outputs: &lane.outputs,
        tick,
        place,
        claim: false,
    };
    let mut t = Tick::new(range, times.start, &inputs, &mut outputs);
    let outcome = catch_unwind(AssertUnwindSafe(|| process(&mut t, params)))
        .map_err(|_| Stop::Fault { tick })?;
    let digest = lane.digest();
    lane.pending.push_back(Pending {
        tick,
        times,
        outcome,
        withheld: None,
        digest,
        done: clock.now(),
    });
    Ok(())
}
