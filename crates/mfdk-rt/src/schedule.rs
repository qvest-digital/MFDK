//! When each tick of a clock domain runs, commits and is withheld.
//!
//! Tick k of a domain with block B covers the indices `[kB, (k+1)B)` of
//! its rate and ends at `T((k+1)B)`. Every instant of a tick is that end
//! plus durations: the margin M, the compute allowance K, the hold D and
//! the contact window w of a replicated profile, or the compute C and
//! wake jitter J of a singleton.
//!
//! ```text
//! end    due = end + M - X    earliest = due + K    bound            withhold
//!  |--M - X--|------K--------|---------D or C + J--|------w or one tick--|
//! ```

use std::ops::Range;

use mfdk_time::{IndexMath, Rate};

/// The last instant of the timeline: libmxl computes times as `i64`.
const LAST_NS: u64 = i64::MAX as u64;
/// The least wall-clock time the catch-up budget covers, in ns.
const CATCH_UP_FLOOR_NS: u64 = 10_000_000;

/// Whether the domain's ticks are fenced and held across replicas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Singleton,
    Replicated,
}

/// The durations of a domain's ticks, in nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// M: how far behind a tick's end its inputs are read.
    pub margin: u64,
    /// D: how long a replicated tick may take to be fenced after its
    /// earliest commit.
    pub hold: u64,
    /// w: the contact window, the commit-through hold after D.
    pub window: u64,
    /// C: the declared p99.99 compute per tick, at the booked block.
    pub compute: u64,
    /// J: the p99.99 wake jitter.
    pub jitter: u64,
}

/// The instants of one tick, TAI nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Times {
    /// The time of the tick's first index.
    pub start: u64,
    /// The time of the index after the tick's range.
    pub end: u64,
    /// When the tick's inputs are read.
    pub due: u64,
    /// The earliest the tick commits: `due + K`.
    pub earliest: u64,
    /// Computed (and, replicated, fenced) by this instant, the tick is on
    /// time: `due + K + D`, or `due + K + C + J` for a singleton.
    pub bound: u64,
    /// The latest instant of the tick: a replica commits its withhold at
    /// `bound + w`; a singleton still commits a tick late until one tick
    /// past its bound, and fills it then.
    pub withhold: u64,
}

/// What became of a tick computed at a given instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    OnTime,
    /// A singleton past its bound but within one tick of it: committed,
    /// and counted as a deadline miss.
    Late,
    /// Past its last instant: computed and withheld, `withheld(late)`.
    Overrun,
}

/// The next tick to compute at a wake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// Tick k is not due yet; sleep until `due`.
    Wait { tick: u64, due: u64 },
    /// Tick k is due; `behind` later ticks are due too.
    Run { tick: u64, behind: u64 },
    /// More ticks are due than the catch-up budget allows: a replica
    /// resyncs, a singleton resumes per its state class. `newest` is the
    /// last tick due.
    Beyond { tick: u64, newest: u64 },
}

/// The schedule of one clock domain.
#[derive(Debug, Clone, Copy)]
pub struct Schedule<M> {
    math: M,
    rate: Rate,
    block: u64,
    /// K, `(depth - 1)` ticks of the rounded-up tick period.
    allowance: u64,
    tick_ns: u64,
    profile: Profile,
    /// The declared durations, which the write lateness is built from.
    floor: Timing,
    /// The durations in force: the floor, or what [`Schedule::adapt`] set.
    timing: Timing,
    budget: u64,
    /// The most a singleton's margin may rise to: its floor plus the raise
    /// allowance Y, so its write lateness stays within the `W_0 + Y` its
    /// member flows publish.
    ceiling: u64,
    /// X: how far ahead of the clock the domain writes. A tick's due,
    /// earliest commit, bound and withhold are X earlier; its start and
    /// end are not.
    ahead: u64,
}

/// Why a schedule cannot be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The block is 0, or the depth outside 1 or 2.
    Shape,
    /// A duration does not fit the timeline's nanoseconds.
    Overflow,
}

impl<M: IndexMath> Schedule<M> {
    /// The schedule of a domain at `rate` with `block` indices per tick
    /// and `depth` ticks in flight, at the declared `floor`: M at its
    /// floor, the declared C, and the declared J or 0, with the
    /// [`catch_up_budget`].
    pub fn new(
        math: M,
        rate: Rate,
        block: u64,
        depth: u8,
        continuous: bool,
        profile: Profile,
        floor: Timing,
    ) -> Result<Self, Error> {
        if block == 0 || !(1..=2).contains(&depth) {
            return Err(Error::Shape);
        }
        let tick_ns = tick_ns(rate, block).ok_or(Error::Overflow)?;
        let allowance = tick_ns
            .checked_mul(u64::from(depth) - 1)
            .ok_or(Error::Overflow)?;
        let schedule = Schedule {
            math,
            rate,
            block,
            allowance,
            tick_ns,
            profile,
            floor,
            timing: floor,
            ceiling: u64::MAX,
            ahead: 0,
            budget: catch_up_budget(rate, block, continuous).ok_or(Error::Overflow)?,
        };
        // Every tick's instants are the end plus these durations.
        schedule.span(&floor).ok_or(Error::Overflow)?;
        Ok(schedule)
    }

    /// This schedule with a measured or adapted `margin` and a measured
    /// wake `jitter` in force, neither below the floor. The instants move
    /// with them; the write lateness stays at the floor.
    pub fn adapt(self, margin: u64, jitter: u64) -> Result<Self, Error> {
        let timing = Timing {
            margin: margin.max(self.floor.margin),
            jitter: jitter.max(self.floor.jitter),
            ..self.floor
        };
        self.span(&timing).ok_or(Error::Overflow)?;
        Ok(Schedule { timing, ..self })
    }

    /// Writes `ahead` ns ahead of the clock: a tick's due, earliest commit,
    /// bound and withhold are that much earlier, its start and end are
    /// not, and the write lateness and earliest commit it publishes are
    /// that much lower. A tick commits before its end only where `ahead`
    /// exceeds M + K, M the margin in force.
    pub fn write_ahead(&mut self, ahead: u64) -> Result<(), Error> {
        i64::try_from(ahead).map_err(|_| Error::Overflow)?;
        self.ahead = ahead;
        Ok(())
    }

    /// X, how far ahead of the clock the domain writes.
    pub fn ahead(&self) -> u64 {
        self.ahead
    }

    /// The catch-up budget in ns: the ticks a lane may run behind, each
    /// one tick period.
    pub fn catch_up_ns(&self) -> u64 {
        self.budget.saturating_mul(self.tick_ns)
    }

    /// Lets the margin rise by at most `raise` ns past its floor, the
    /// booking's raise allowance.
    pub fn allow_raise(&mut self, raise: u64) {
        self.ceiling = self.floor.margin.saturating_add(raise);
    }

    /// The most the margin may rise to.
    pub fn margin_ceiling(&self) -> u64 {
        self.ceiling
    }

    /// The durations in force.
    pub fn timing(&self) -> Timing {
        self.timing
    }

    /// Sets the margin in force to `margin`, a singleton's raised one or
    /// a replicated set's. The instants move with it; the write lateness
    /// stays at the floor.
    pub fn set_margin(&mut self, margin: u64) -> Result<(), Error> {
        let timing = Timing {
            margin,
            ..self.timing
        };
        self.span(&timing).ok_or(Error::Overflow)?;
        self.timing = timing;
        Ok(())
    }

    /// The domain's rate.
    pub fn rate(&self) -> Rate {
        self.rate
    }

    /// The indices a tick spans.
    pub fn block(&self) -> u64 {
        self.block
    }

    /// The index math the instants come from.
    pub fn math(&self) -> &M {
        &self.math
    }

    pub fn profile(&self) -> Profile {
        self.profile
    }

    /// The tick period, rounded up to a whole nanosecond.
    pub fn tick_ns(&self) -> u64 {
        self.tick_ns
    }

    /// K, the compute allowance.
    pub fn allowance(&self) -> u64 {
        self.allowance
    }

    /// The ticks a wake may find due beyond the next one before the domain
    /// is beyond its catch-up budget.
    pub fn budget(&self) -> u64 {
        self.budget
    }

    /// The first tick that starts at or after `time`.
    pub fn tick_from(&self, time: u64) -> u64 {
        self.math
            .first_index_from(self.rate, time)
            .div_ceil(self.block)
    }

    /// The indices tick `k` covers, or `None` past the timeline.
    pub fn range(&self, k: u64) -> Option<Range<u64>> {
        let start = k.checked_mul(self.block)?;
        Some(start..start.checked_add(self.block)?)
    }

    /// The durations from a tick's end to its due time, earliest commit,
    /// bound and last instant at timing `t`, or `None` past the timeline.
    fn span(&self, t: &Timing) -> Option<[u64; 4]> {
        let due = t.margin;
        let earliest = due.checked_add(self.allowance)?;
        let (bound, last) = match self.profile {
            Profile::Replicated => {
                let bound = earliest.checked_add(t.hold)?;
                (bound, bound.checked_add(t.window)?)
            }
            Profile::Singleton => {
                let bound = earliest.checked_add(t.compute)?.checked_add(t.jitter)?;
                (bound, bound.checked_add(self.tick_ns)?)
            }
        };
        (last <= LAST_NS).then_some([due, earliest, bound, last])
    }

    /// The instants of tick `k`, or `None` past the timeline.
    pub fn times(&self, k: u64) -> Option<Times> {
        let range = self.range(k)?;
        if !on_timeline(self.rate, range.end) {
            return None;
        }
        let start = self.math.time_of(self.rate, range.start);
        let end = self.math.time_of(self.rate, range.end);
        let [due, earliest, bound, withhold] = self.span(&self.timing)?.map(|d| {
            end.checked_add(d)?
                .checked_sub(self.ahead)
                .filter(|t| *t <= LAST_NS)
        });
        Some(Times {
            start,
            end,
            due: due?,
            earliest: earliest?,
            bound: bound?,
            withhold: withhold?,
        })
    }

    /// The first tick of a fresh start at `now` that is due at least
    /// `lead` later, so the readers and writers it needs are built by then.
    pub fn first_tick(&self, now: u64, lead: u64) -> Option<u64> {
        // Due at or after `now + lead`: ending at or after `from`.
        let from = now
            .checked_add(lead)?
            .checked_add(self.ahead)
            .filter(|t| *t <= LAST_NS)?
            .saturating_sub(self.timing.margin);
        let first = self.math.first_index_from(self.rate, from);
        Some(first.div_ceil(self.block).saturating_sub(1))
    }

    /// The tick to compute at `now`, when `tick` is the next one no thread
    /// has computed. Every tick is computed, in order; none is skipped.
    pub fn next(&self, tick: u64, now: u64) -> Option<Next> {
        let due = self.times(tick)?.due;
        if now < due {
            return Some(Next::Wait { tick, due });
        }
        // The last index at or before `now + X - M` ends the newest due
        // tick.
        let ends_by = (now + self.ahead).saturating_sub(self.timing.margin);
        let last = self
            .math
            .first_index_from(self.rate, ends_by.checked_add(1).filter(|t| *t <= LAST_NS)?)
            - 1;
        let newest = (last / self.block).saturating_sub(1).max(tick);
        let behind = newest - tick;
        Some(if behind > self.budget {
            Next::Beyond { tick, newest }
        } else {
            Next::Run { tick, behind }
        })
    }

    /// The fate of a tick whose instants are `times`, done at `done`.
    pub fn fate(&self, times: &Times, done: u64) -> Fate {
        if done <= times.bound {
            Fate::OnTime
        } else if self.profile == Profile::Singleton && done <= times.withhold {
            Fate::Late
        } else {
            Fate::Overrun
        }
    }

    /// The write lateness each output of the domain publishes, built from
    /// the floor alone, so no measured value enters it.
    pub fn lateness(&self) -> Lateness {
        let [_, earliest, bound, withhold] = self.span(&self.floor).expect("checked at new");
        let less_ahead = |d: u64| d as i64 - self.ahead as i64;
        Lateness {
            write: less_ahead(match self.profile {
                Profile::Replicated => withhold,
                Profile::Singleton => bound,
            }),
            earliest: less_ahead(earliest),
        }
    }
}

/// The most a domain may write ahead of the clock on an output whose
/// readable history is `history` ns: what the fit test of a reference
/// reader leaves, `H - max(2 tau, 12 ms) - D - catch-up - x - 50 ms`, at
/// least 0. The reader runs at tick period `tau` with contact window `w`,
/// clock guard `g` and write jitter `jitter`, so D is `min(10 ms, tau -
/// w)` and x `2g + jitter`; `catch_up` is its catch-up budget in ns.
pub fn ring_bound(history: u64, tau: u64, w: u64, g: u64, jitter: u64, catch_up: u64) -> u64 {
    const MS: u64 = 1_000_000;
    let d = (10 * MS).min(tau.saturating_sub(w));
    let x = g.saturating_mul(2).saturating_add(jitter);
    [(2 * tau).max(12 * MS), d, catch_up, x, 50 * MS]
        .into_iter()
        .fold(history, u64::saturating_sub)
}

/// How long after a tick's end its output becomes readable at the
/// declared floor, in nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lateness {
    /// W: `M + K + D + w - X` for a replica, the commit bound and the
    /// commit-through hold; `M + K + C + J - X` for a singleton. Negative
    /// when the domain writes further ahead than that.
    pub write: i64,
    /// E: `M + K - X`, the earliest an on-time member commits.
    pub earliest: i64,
}

/// How many ticks a domain at `rate` with `block` indices per tick may run
/// behind before it is beyond its catch-up budget: two for a continuous
/// domain, audio, one for a discrete one, video and data, and either as
/// many as cover 10 ms where that is more. `None` on overflow.
pub fn catch_up_budget(rate: Rate, block: u64, continuous: bool) -> Option<u64> {
    let ticks = CATCH_UP_FLOOR_NS.div_ceil(tick_ns(rate, block)?);
    Some(ticks.max(if continuous { 2 } else { 1 }))
}

/// The period of a tick of `block` indices at `rate`, rounded up to a whole
/// nanosecond.
pub(crate) fn tick_ns(rate: Rate, block: u64) -> Option<u64> {
    let n = u128::from(rate.numerator().unsigned_abs());
    let ns = u128::from(block)
        .checked_mul(1_000_000_000)?
        .checked_mul(u128::from(rate.denominator().unsigned_abs()))?;
    u64::try_from(ns.div_ceil(n)).ok()
}

/// Whether the time of `index` at `rate` is on the timeline. The exact
/// time is checked, so a rounded time past it is refused too.
fn on_timeline(rate: Rate, index: u64) -> bool {
    let n = u128::from(rate.numerator().unsigned_abs());
    let d = u128::from(rate.denominator().unsigned_abs());
    u128::from(index)
        .checked_mul(d * 1_000_000_000)
        .is_some_and(|t| t <= u128::from(LAST_NS) * n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mfdk_time::Harness;

    const MS: u64 = 1_000_000;
    /// An instant of the current epoch's magnitude.
    const NOW: u64 = 1_798_761_600_000_000_000;

    fn rate(n: i64, d: i64) -> Rate {
        Rate::new(n, d).unwrap()
    }

    fn timing() -> Timing {
        Timing {
            margin: 10 * MS,
            hold: 10 * MS,
            window: 8 * MS,
            compute: 2 * MS,
            jitter: 0,
        }
    }

    fn schedule(r: Rate, block: u64, depth: u8, profile: Profile) -> Schedule<Harness> {
        let continuous = block > 1;
        Schedule::new(Harness, r, block, depth, continuous, profile, timing()).unwrap()
    }

    // 25p, 59.94p and 48 kHz at depth 1 and 2: K is (depth - 1) ticks,
    // and every instant follows from the tick's end.
    #[test]
    fn instants_per_rate_and_depth() {
        let rows = [
            // rate, block, depth, K
            ((25, 1), 1, 1, 0),
            ((25, 1), 1, 2, 40 * MS),
            ((60000, 1001), 1, 2, 16_683_334),
            ((48000, 1), 48, 1, 0),
            ((48000, 1), 256, 2, 5_333_334),
        ];
        for ((n, d), block, depth, k) in rows {
            let r = rate(n, d);
            for profile in [Profile::Singleton, Profile::Replicated] {
                let s = schedule(r, block, depth, profile);
                assert_eq!(s.allowance(), k, "{n}/{d} depth {depth}");
                let tick = s.first_tick(NOW, 0).unwrap();
                let t = s.times(tick).unwrap();
                let range = s.range(tick).unwrap();
                assert_eq!(t.start, Harness.time_of(r, range.start));
                assert_eq!(t.end, Harness.time_of(r, range.end));
                assert_eq!(t.due, t.end + 10 * MS);
                assert_eq!(t.earliest, t.due + k);
                let (bound, last) = match profile {
                    Profile::Replicated => (t.earliest + 10 * MS, t.earliest + 18 * MS),
                    Profile::Singleton => {
                        let bound = t.earliest + 2 * MS;
                        (bound, bound + s.tick_ns)
                    }
                };
                assert_eq!((t.bound, t.withhold), (bound, last), "{n}/{d} {profile:?}");
            }
        }
    }

    // A time at a tick's start is that tick's; one a nanosecond past it is
    // the next tick's, at 48 kHz in blocks of 480 as at 30000/1001.
    #[test]
    fn the_tick_from_a_time_starts_at_or_after_it() {
        for (r, block) in [(rate(48000, 1), 480), (rate(30000, 1001), 1)] {
            let s = schedule(r, block, 1, Profile::Replicated);
            let start = s.times(7).unwrap().start;
            assert_eq!(s.tick_from(start), 7);
            assert_eq!(s.tick_from(start + 1), 8);
            assert_eq!(s.tick_from(start - 1), 7);
        }
    }

    #[test]
    fn write_lateness_is_the_bound_or_the_hold_past_the_end() {
        let r = rate(50, 1);
        let replica = schedule(r, 1, 2, Profile::Replicated).lateness();
        assert_eq!(replica.write, ((10 + 20 + 10 + 8) * MS) as i64);
        assert_eq!(replica.earliest, ((10 + 20) * MS) as i64);
        let single = schedule(r, 1, 1, Profile::Singleton).lateness();
        let ms = MS as i64;
        assert_eq!((single.write, single.earliest), (12 * ms, 10 * ms));
    }

    // A reference reader at 50p (w 8 ms, g 6 ms, jitter 0.2 ms, one tick
    // of catch-up) on libmxl's 200 ms, 9 grains readable, leaves 47.8 ms
    // to write ahead, 57.8 ms with a 1 ms guard. At 25p the 160 ms it
    // reads leaves nothing.
    #[test]
    fn the_ring_bound_is_what_a_reference_readers_fit_leaves() {
        let us = MS / 1000;
        let fifty = schedule(rate(50, 1), 1, 1, Profile::Singleton);
        let tau = fifty.tick_ns();
        let bound = |g| ring_bound(180 * MS, tau, 8 * MS, g, 200 * us, fifty.catch_up_ns());
        assert_eq!(bound(6 * MS), 47_800 * us);
        assert_eq!(bound(MS), 57_800 * us);
        let slow = schedule(rate(25, 1), 1, 1, Profile::Singleton);
        let at25 = ring_bound(
            160 * MS,
            slow.tick_ns(),
            8 * MS,
            6 * MS,
            200 * us,
            slow.catch_up_ns(),
        );
        assert_eq!(at25, 0);
    }

    // Written 15 ms ahead, past M + K = 10 ms, a tick's due, earliest
    // commit, bound and withhold are 15 ms earlier and its start and end
    // are not, the tick due at a given instant is that much later on the
    // timeline, and the earliest commit falls 5 ms before the grain's end.
    #[test]
    fn writing_ahead_moves_due_earliest_bound_and_withhold_by_x() {
        let s = schedule(rate(50, 1), 1, 1, Profile::Singleton);
        let mut ahead = s;
        ahead.write_ahead(15 * MS).unwrap();
        let k = s.first_tick(NOW, 0).unwrap();
        let (t, a) = (s.times(k).unwrap(), ahead.times(k).unwrap());
        assert_eq!((a.start, a.end), (t.start, t.end));
        for (moved, at) in [(a.due, t.due), (a.earliest, t.earliest), (a.bound, t.bound)] {
            assert_eq!(moved + 15 * MS, at);
        }
        assert_eq!(a.withhold + 15 * MS, t.withhold);
        let ms = MS as i64;
        let l = ahead.lateness();
        assert_eq!((l.write, l.earliest), (-3 * ms, -5 * ms));
        // At its earlier due time tick k runs ahead, and waits in real time.
        assert_eq!(ahead.next(k, a.due), Some(Next::Run { tick: k, behind: 0 }));
        assert_eq!(
            s.next(k, a.due),
            Some(Next::Wait {
                tick: k,
                due: t.due
            })
        );
        // A fresh start runs the first tick due at or after now.
        let first = ahead.first_tick(NOW, 0).unwrap();
        assert!(ahead.times(first).unwrap().due >= NOW);
        assert!(ahead.times(first - 1).unwrap().due < NOW);
        assert_eq!(ahead.write_ahead(u64::MAX), Err(Error::Overflow));
    }

    // The flow tags carry the floor, and every replica writes the same
    // document whatever it measured.
    #[test]
    fn measured_values_move_the_instants_never_the_write_lateness() {
        for profile in [Profile::Singleton, Profile::Replicated] {
            let s = schedule(rate(50, 1), 1, 2, profile);
            let k = s.first_tick(NOW, 0).unwrap();
            let t = s.times(k).unwrap();
            let m = s.adapt(15 * MS, 3 * MS).unwrap();
            assert_eq!(m.lateness(), s.lateness(), "{profile:?}");
            let moved = m.times(k).unwrap();
            assert_eq!(moved.due, t.due + 5 * MS);
            let jitter = match profile {
                Profile::Singleton => 3 * MS,
                Profile::Replicated => 0,
            };
            assert_eq!(moved.bound, t.bound + 5 * MS + jitter);
        }
        let s = schedule(rate(50, 1), 1, 1, Profile::Singleton);
        let k = s.first_tick(NOW, 0).unwrap();
        assert_eq!(
            s.adapt(0, 0).unwrap().times(k),
            s.times(k),
            "below the floor"
        );
        assert_eq!(s.adapt(u64::MAX, 0).unwrap_err(), Error::Overflow);
    }

    // A margin set higher or lower moves every instant from the due time on
    // by the difference and keeps the write lateness; one past the
    // timeline leaves the schedule as it was.
    #[test]
    fn a_set_margin_moves_the_instants_either_way() {
        let mut s = schedule(rate(50, 1), 1, 1, Profile::Singleton);
        let k = s.first_tick(NOW, 0).unwrap();
        let t = s.times(k).unwrap();
        s.set_margin(25 * MS).unwrap();
        let raised = s.times(k).unwrap();
        assert_eq!(
            s.lateness(),
            schedule(rate(50, 1), 1, 1, Profile::Singleton).lateness()
        );
        assert_eq!(
            (raised.due, raised.withhold),
            (t.due + 15 * MS, t.withhold + 15 * MS)
        );
        s.set_margin(4 * MS).unwrap();
        let lowered = s.times(k).unwrap();
        assert_eq!(
            (lowered.due, lowered.withhold),
            (t.due - 6 * MS, t.withhold - 6 * MS)
        );
        assert_eq!(s.set_margin(u64::MAX), Err(Error::Overflow));
        assert_eq!(s.times(k), Some(lowered));
    }

    // libmxl's times are i64 nanoseconds: a tick with an instant past
    // them has no times.
    #[test]
    fn an_instant_past_the_timeline_is_none() {
        let s = schedule(rate(50, 1), 1, 1, Profile::Singleton);
        // A tick ends 20 ms after its start; its last instant is 32 ms
        // after its end.
        let k = (LAST_NS - 32 * MS) / (20 * MS) - 1;
        assert!(s.times(k).unwrap().withhold <= LAST_NS);
        assert_eq!(s.times(k + 1), None);
        assert_eq!(s.times(u64::MAX / 4), None);
        assert_eq!(s.first_tick(LAST_NS, 1), None);
    }

    #[test]
    fn the_first_tick_is_the_first_due_after_the_lead() {
        for (n, d, block) in [(50, 1, 1), (60000, 1001, 1), (48000, 1, 256)] {
            let s = schedule(rate(n, d), block, 1, Profile::Singleton);
            let k = s.first_tick(NOW, 30 * MS).unwrap();
            assert!(s.times(k).unwrap().due >= NOW + 30 * MS);
            assert!(s.times(k - 1).unwrap().due < NOW + 30 * MS);
        }
    }

    #[test]
    fn a_wake_runs_every_due_tick_in_order_within_the_budget() {
        let video = schedule(rate(50, 1), 1, 1, Profile::Replicated);
        let k = video.first_tick(NOW, 0).unwrap();
        let due = video.times(k).unwrap().due;
        assert_eq!(video.next(k, due - 1), Some(Next::Wait { tick: k, due }));
        assert_eq!(video.next(k, due), Some(Next::Run { tick: k, behind: 0 }));
        let one = due + 20 * MS;
        assert_eq!(video.next(k, one), Some(Next::Run { tick: k, behind: 1 }));
        let two = due + 40 * MS;
        let beyond = Next::Beyond {
            tick: k,
            newest: k + 2,
        };
        assert_eq!(video.next(k, two), Some(beyond));
        // Audio may run two ticks behind.
        let audio = schedule(rate(48000, 1), 256, 1, Profile::Replicated);
        let k = audio.first_tick(NOW, 0).unwrap();
        let due = audio.times(k).unwrap().due;
        let two = audio.times(k + 2).unwrap().due;
        assert_eq!(audio.next(k, two), Some(Next::Run { tick: k, behind: 2 }));
        let three = audio.times(k + 3).unwrap().due;
        let beyond = Next::Beyond {
            tick: k,
            newest: k + 3,
        };
        assert_eq!(audio.next(k, three), Some(beyond));
        assert!(matches!(
            audio.next(k, due),
            Some(Next::Run { behind: 0, .. })
        ));
    }

    // The budget covers at least 10 ms: at 1 ms blocks a wake 5 ms past
    // the next tick's due runs it, one 11 ms past it is beyond the budget.
    #[test]
    fn the_catch_up_budget_covers_10_ms() {
        let budget = |r, block| schedule(r, block, 1, Profile::Replicated).budget();
        assert_eq!(budget(rate(48000, 1), 48), 10);
        assert_eq!(budget(rate(44100, 1), 44), 11, "a tick under 1 ms");
        assert_eq!(budget(rate(48000, 1), 256), 2);
        assert_eq!(budget(rate(48000, 1), 1024), 2);
        assert_eq!(budget(rate(60000, 1001), 1), 1);
        assert_eq!(budget(rate(50, 1), 1), 1);
        let s = schedule(rate(48000, 1), 48, 1, Profile::Replicated);
        let k = s.first_tick(NOW, 0).unwrap();
        let due = s.times(k).unwrap().due;
        assert_eq!(
            s.next(k, due + 5 * MS),
            Some(Next::Run { tick: k, behind: 5 })
        );
        assert_eq!(
            s.next(k, due + 10 * MS),
            Some(Next::Run {
                tick: k,
                behind: 10
            })
        );
        let beyond = Next::Beyond {
            tick: k,
            newest: k + 11,
        };
        assert_eq!(s.next(k, due + 11 * MS), Some(beyond));
    }

    #[test]
    fn a_tick_past_its_bound_is_late_for_a_singleton_and_withheld_for_a_replica() {
        let r = rate(50, 1);
        for (profile, late) in [
            (Profile::Singleton, Fate::Late),
            (Profile::Replicated, Fate::Overrun),
        ] {
            let s = schedule(r, 1, 1, profile);
            let t = s.times(s.first_tick(NOW, 0).unwrap()).unwrap();
            assert_eq!(s.fate(&t, t.bound), Fate::OnTime);
            assert_eq!(s.fate(&t, t.bound + 1), late);
            assert_eq!(s.fate(&t, t.withhold + 1), Fate::Overrun);
        }
    }

    // A schedule takes depth 1 or 2 only, on either profile.
    #[test]
    fn depth_3_has_no_schedule() {
        let r = rate(50, 1);
        for profile in [Profile::Singleton, Profile::Replicated] {
            let new = |depth| Schedule::new(Harness, r, 1, depth, false, profile, timing());
            assert!(new(2).is_ok());
            assert_eq!(new(3).unwrap_err(), Error::Shape);
        }
    }

    #[test]
    fn a_shape_or_duration_off_the_timeline_is_refused() {
        let r = rate(50, 1);
        let new =
            |block, depth, t| Schedule::new(Harness, r, block, depth, false, Profile::Singleton, t);
        assert_eq!(new(0, 1, timing()).unwrap_err(), Error::Shape);
        assert_eq!(new(1, 4, timing()).unwrap_err(), Error::Shape);
        assert_eq!(new(1, 0, timing()).unwrap_err(), Error::Shape);
        let huge = Timing {
            margin: u64::MAX,
            ..timing()
        };
        assert_eq!(new(1, 1, huge).unwrap_err(), Error::Overflow);
        let past = Timing {
            margin: LAST_NS,
            ..timing()
        };
        assert_eq!(new(1, 1, past).unwrap_err(), Error::Overflow);
        let s = new(1, 1, timing()).unwrap();
        assert_eq!(s.range(u64::MAX), None);
    }
}
