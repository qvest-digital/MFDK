//! What the output flows consumers read hold, for a request that waits
//! until its command is on air.
//!
//! ```text
//! singleton: the lane's committed ticks ------------------> OnAir
//! replica:   the flow consumers read, merged from the set's
//!            member flows --head, valid grain--> Observer -> OnAir
//! OnAir --each tick reduced--> the requests waiting on an apply point
//! ```
//!
//! A replica reads the merged flow, not its own commits, so one that is
//! withdrawn answers too, except for audio. A tick every replica withheld
//! is INVALID there and never counts. A withheld audio tick is zeros,
//! which the flow does not tell from silence, so an audio tick counts once
//! the merged flow passed it and this replica committed it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::{Essence, Format};
use mfdk_mxl::read::Reader;
use mfdk_rt::lane::{Fate, Report};
use mfdk_rt::schedule::Schedule;
use mfdk_time::{IndexMath, Rate};

/// How long a flow's head may stand before the flow is opened again: the
/// merged flow may have been created anew.
const STALLED: Duration = Duration::from_millis(200);

/// The settled ticks kept for [`OnAir::settled`]: over 100 ms at any tick
/// period from 0.1 ms, and a command's end is looked up every 10 ms.
const SETTLED: usize = 1024;

/// How far the outputs are on air, as tick starts in TAI ns.
#[derive(Default)]
pub struct OnAir {
    through: AtomicU64,
    committed: AtomicU64,
    /// The start of each of the lane's newest ticks with the function's
    /// result and when it was committed, `None` for a withheld one.
    settled: Mutex<VecDeque<(u64, Option<u64>)>>,
    waiting: AtomicUsize,
}

impl OnAir {
    /// The outputs' flows hold the tick starting at `start`, which every
    /// apply point up to `start` took effect in or before.
    pub fn reached(&self, start: u64) {
        self.through.fetch_max(start, Ordering::AcqRel);
    }

    /// The start of the newest tick known to be on air, 0 for none.
    pub fn through(&self) -> u64 {
        self.through.load(Ordering::Acquire)
    }

    /// Takes from `report` the tick the lane committed with the function's
    /// result. The lane of a `singleton` writes the flows consumers read.
    pub(crate) fn report<M: IndexMath>(
        &self,
        schedule: &Schedule<M>,
        report: &Report,
        singleton: bool,
    ) {
        let Report::Tick {
            tick,
            fate,
            written,
            ..
        } = *report
        else {
            return;
        };
        let written = match fate {
            Fate::Committed | Fate::Late => Some(written),
            Fate::Withheld(_) => None,
            Fate::Invalid | Fate::Filled(_) => return,
        };
        let Some(times) = schedule.times(tick) else {
            return;
        };
        self.settle(times.start, written);
        if written.is_some() {
            self.committed(times.start);
            if singleton {
                self.reached(times.start);
            }
        }
    }

    fn ticks(&self) -> MutexGuard<'_, VecDeque<(u64, Option<u64>)>> {
        self.settled.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The lane committed the tick starting at `start` at `written`, or
    /// withheld it.
    pub(crate) fn settle(&self, start: u64, written: Option<u64>) {
        let mut ticks = self.ticks();
        if ticks.len() == SETTLED {
            ticks.pop_front();
        }
        ticks.push_back((start, written));
    }

    /// When the lane committed the first tick the apply point `at` took
    /// effect in, `Some(None)` where it withheld it; `None` before. The
    /// pull host's two threads report apart, so ticks come out of order.
    pub(crate) fn settled(&self, at: u64) -> Option<Option<u64>> {
        let ticks = self.ticks();
        let from = ticks.iter().filter(|(s, _)| *s >= at);
        from.min_by_key(|(s, _)| *s).map(|(_, w)| *w)
    }

    /// This replica's lane committed the tick starting at `start`.
    fn committed(&self, start: u64) {
        self.committed.fetch_max(start, Ordering::AcqRel);
    }

    /// Has the flows read until the guard is dropped.
    pub(crate) fn wait(&self) -> Waiting<'_> {
        self.waiting.fetch_add(1, Ordering::AcqRel);
        Waiting(self)
    }

    /// The requests waiting.
    pub fn waiting(&self) -> usize {
        self.waiting.load(Ordering::Acquire)
    }
}

/// A request waiting for its command to be on air.
pub(crate) struct Waiting<'a>(&'a OnAir);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, Ordering::AcqRel);
    }
}

/// One output flow, as consumers read it.
struct Flow<'d, 'l> {
    id: String,
    /// The IS-05 command that switches the output.
    command: String,
    format: Format,
    /// The reader, its head and when that last moved.
    open: Option<(Reader<'d, 'l>, u64, Instant)>,
    /// The start of a tick this replica committed, until the head of an
    /// audio flow passes it.
    awaited: Option<u64>,
    on_air: u64,
}

/// Reads the output flows of a set while a request waits, off RT. With no
/// request none is open.
pub(crate) struct Observer<'d, 'l, M> {
    domain: &'d Domain<'l>,
    schedule: Schedule<M>,
    rate: Rate,
    block: u64,
    flows: Vec<Flow<'d, 'l>>,
}

impl<'d, 'l, M: IndexMath> Observer<'d, 'l, M> {
    /// `flows` gives each output's flow id, its IS-05 command and essence.
    pub(crate) fn new(
        domain: &'d Domain<'l>,
        schedule: Schedule<M>,
        (rate, block): (Rate, u64),
        flows: impl Iterator<Item = (String, String, Essence)>,
    ) -> Self {
        let flow = |(id, command, essence)| Flow {
            id,
            command,
            format: match essence {
                Essence::Video { .. } => Format::Video,
                Essence::Audio { .. } => Format::Audio,
                Essence::Data { .. } => Format::Data,
            },
            open: None,
            awaited: None,
            on_air: 0,
        };
        Observer {
            domain,
            schedule,
            rate,
            block,
            flows: flows.map(flow).collect(),
        }
    }

    /// Takes what the flows hold into `air` if a request waits: the
    /// oldest of the outputs' newest ticks, over those `written` says are
    /// switched on. With none on, this replica's own commits count.
    pub(crate) fn turn(&mut self, air: &OnAir, written: impl Fn(&str) -> bool) {
        if air.waiting() == 0 {
            for flow in &mut self.flows {
                (flow.open, flow.awaited) = (None, None);
            }
            return;
        }
        let own = air.committed.load(Ordering::Acquire);
        let mut through = None;
        for flow in self.flows.iter_mut().filter(|f| written(&f.command)) {
            flow.read(self.domain, &self.schedule, (self.rate, self.block), own);
            through = Some(through.map_or(flow.on_air, |t: u64| t.min(flow.on_air)));
        }
        air.reached(through.unwrap_or(own));
    }
}

impl<'d, 'l> Flow<'d, 'l> {
    fn read<M: IndexMath>(
        &mut self,
        domain: &'d Domain<'l>,
        schedule: &Schedule<M>,
        (rate, block): (Rate, u64),
        own: u64,
    ) {
        if self.open.is_none() {
            let reader = domain.reader(&self.id, self.format, rate).ok();
            self.open = reader.map(|r| (r, 0, Instant::now()));
        }
        let Some((reader, last, moved)) = &mut self.open else {
            return;
        };
        let head = match reader.head() {
            Ok(head) if head != *last || moved.elapsed() < STALLED => head,
            _ => {
                self.open = None;
                return;
            }
        };
        if head != *last {
            (*last, *moved) = (head, Instant::now());
        }
        let start = |tick| schedule.times(tick).map(|t| t.start);
        if self.format.discrete() {
            // The newest grain may still be written slice by slice.
            let mut newest = [Some(head), head.checked_sub(1)].into_iter().flatten();
            let held = newest.find(|&k| reader.grain(k).is_ok()).and_then(start);
            self.on_air = self.on_air.max(held.unwrap_or(0));
        } else {
            let passed = (head / block).checked_sub(1).and_then(start);
            let awaited = *self.awaited.get_or_insert(own);
            if passed.is_some_and(|p| awaited <= p) {
                self.on_air = self.on_air.max(awaited);
                self.awaited = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Dir, libmxl};
    use crate::verifier::tests::{def, video};
    use mfdk_mxl::flow::Scan;
    use mfdk_rt::lane::Reason;
    use mfdk_rt::schedule::{Profile, Timing};
    use mfdk_time::{Harness, Mxl};

    fn schedule<M: IndexMath>(math: M, rate: Rate, block: u64) -> Schedule<M> {
        let timing = Timing {
            margin: 0,
            hold: 0,
            window: 0,
            compute: 0,
            jitter: 0,
        };
        let continuous = block > 1;
        Schedule::new(math, rate, block, 1, continuous, Profile::Singleton, timing).unwrap()
    }

    // Only a tick that carries the function's result counts, in time or
    // late: neither a fill nor a tick withheld or INVALID. A replica's own
    // commit is not on air by itself. A command shows in the first such tick
    // from its apply point on, at the instant the lane wrote it, unless the
    // lane withheld one before; only the newest ticks are kept.
    #[test]
    fn a_tick_counts_once_the_lane_committed_its_result() {
        let schedule = schedule(Harness, Rate::new(50, 1).unwrap(), 1);
        let first = 89_938_080_000;
        let start = |k| schedule.times(k).unwrap().start;
        let (alone, member) = (OnAir::default(), OnAir::default());
        for (tick, fate, through) in [
            (first, Fate::Committed, first),
            (first + 1, Fate::Filled(Reason::Late), first),
            (first + 2, Fate::Withheld(Reason::Late), first),
            (first + 3, Fate::Invalid, first),
            (first + 4, Fate::Late, first + 4),
        ] {
            let report = Report::Tick {
                tick,
                fate,
                digest: 0,
                written: tick - first,
            };
            alone.report(&schedule, &report, true);
            member.report(&schedule, &report, false);
            assert_eq!(alone.through(), start(through), "{fate:?}");
            assert_eq!(member.committed.load(Ordering::Acquire), start(through));
            assert_eq!(member.through(), 0);
        }
        let settled = [0, 1, 3, 5].map(|k| member.settled(start(first + k)));
        assert_eq!(settled, [Some(Some(0)), Some(None), Some(Some(4)), None]);
        member.settle(start(first + 7), Some(7));
        member.settle(start(first + 6), None);
        assert_eq!(member.settled(start(first + 6)), Some(None));
        for k in 0..SETTLED as u64 {
            member.settle(start(first + 5 + k), None);
        }
        assert_eq!(member.settled(0), Some(None));
        assert_eq!(member.ticks().len(), SETTLED);
    }

    // A flow created anew after its writer went away is read from there
    // on, though the reader of the old one still opens and stands still.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_flow_created_anew_is_read_again() {
        let libmxl = libmxl();
        let dir = Dir::new("on-air", "anew");
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let rate = Rate::new(50, 1).unwrap();
        let schedule = schedule(Mxl::new(&libmxl), rate, 1);
        let flow = def(0, rate, Essence::Data { max_bytes: 16 });
        let flows = [(flow.id.clone(), "a".to_owned(), flow.essence.clone())];
        let mut observer = Observer::new(&domain, schedule, (rate, 1), flows.into_iter());
        let start = |k| schedule.times(k).unwrap().start;
        let first = 89_938_080_000;
        let air = OnAir::default();
        let _waiting = air.wait();
        let mut w = domain.grain_writer(&flow).unwrap();
        w.open(first).unwrap().commit().unwrap();
        observer.turn(&air, |_| true);
        assert_eq!(air.through(), start(first));

        drop(w);
        let _ = std::fs::remove_dir_all(domain.flow_path(&flow.id));
        let mut w = domain.grain_writer(&flow).unwrap();
        w.open(first + 1).unwrap().commit().unwrap();
        observer.turn(&air, |_| true);
        assert_eq!(air.through(), start(first), "the old flow is still open");
        std::thread::sleep(STALLED);
        // One turn lets go of the old flow, the next opens the new one.
        observer.turn(&air, |_| true);
        observer.turn(&air, |_| true);
        assert_eq!(air.through(), start(first + 1));
    }

    // The slower of two outputs says how far both are on air. A grain
    // withheld by every replica is INVALID and does not count, an output
    // switched off holds nothing up, and with none on the replica's own
    // commits count. No flow is open while nothing waits, and one not
    // there yet is opened once it is.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn grains_are_on_air_once_every_output_holds_a_valid_one() {
        let libmxl = libmxl();
        let dir = Dir::new("on-air", "grains");
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let rate = Rate::new(50, 1).unwrap();
        let schedule = schedule(Mxl::new(&libmxl), rate, 1);
        let defs = [
            video(rate, 0, 4, Scan::Progressive),
            def(1, rate, Essence::Data { max_bytes: 16 }),
        ];
        let flows = defs.iter().zip(["a", "b"]);
        let flows = flows.map(|(d, c)| (d.id.clone(), c.to_owned(), d.essence.clone()));
        let mut observer = Observer::new(&domain, schedule, (rate, 1), flows);
        let start = |k| schedule.times(k).unwrap().start;
        let first = 89_938_080_000;
        let air = OnAir::default();
        let mut a = domain.grain_writer(&defs[0]).unwrap();
        a.open(first).unwrap().commit().unwrap();
        observer.turn(&air, |_| true);
        assert!(observer.flows.iter().all(|f| f.open.is_none()));

        let waiting = air.wait();
        observer.turn(&air, |_| true);
        assert_eq!(air.through(), 0, "the second flow is not there");
        let mut b = domain.grain_writer(&defs[1]).unwrap();
        b.open(first).unwrap().commit().unwrap();
        a.open(first + 1).unwrap().commit().unwrap();
        observer.turn(&air, |_| true);
        assert_eq!(air.through(), start(first));
        for k in 1..4 {
            b.write_invalid(first + k).unwrap();
        }
        observer.turn(&air, |_| true);
        assert_eq!(air.through(), start(first), "withheld");
        observer.turn(&air, |c| c == "a");
        assert_eq!(air.through(), start(first + 1));
        air.committed(start(first + 9));
        observer.turn(&air, |_| false);
        assert_eq!(air.through(), start(first + 9));

        drop(waiting);
        observer.turn(&air, |_| true);
        assert!(observer.flows.iter().all(|f| f.open.is_none()));
    }

    // A withheld audio tick is zeros the flow does not tell apart, so the
    // flow passing a tick says nothing unless this replica committed it.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn audio_is_on_air_once_the_flow_passed_a_committed_tick() {
        let libmxl = libmxl();
        let dir = Dir::new("on-air", "audio");
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let (rate, block) = (Rate::new(48_000, 1).unwrap(), 480);
        let schedule = schedule(Mxl::new(&libmxl), rate, block);
        let flow = def(0, rate, Essence::Audio { channels: 2 });
        let flows = [(flow.id.clone(), "a".to_owned(), flow.essence.clone())];
        let mut observer = Observer::new(&domain, schedule, (rate, block), flows.into_iter());
        let start = |k| schedule.times(k).unwrap().start;
        let first = 170_000_000;
        let air = OnAir::default();
        let _waiting = air.wait();
        let mut w = domain.sample_writer(&flow).unwrap();
        let mut write = |k: u64| w.write_zeros(k * block..(k + 1) * block).unwrap();
        write(first);
        observer.turn(&air, |_| true);
        assert_eq!(air.through(), 0, "nothing committed");
        air.committed(start(first + 1));
        observer.turn(&air, |_| true);
        assert_eq!(air.through(), 0, "committed, not in the flow yet");
        write(first + 1);
        observer.turn(&air, |_| true);
        assert_eq!(air.through(), start(first + 1));
        write(first + 2);
        observer.turn(&air, |_| true);
        assert_eq!(air.through(), start(first + 1), "the next one is withheld");
    }
}
