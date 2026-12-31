//! The params a tick reads, from the reducer to the RT thread.
//!
//! The reducer runs `reduce` and `derive` off RT and pushes each change of
//! the params as a slot naming the first tick it covers. Once every entry
//! with an apply point at or before a tick's start is reduced, it covers
//! that tick. The RT thread takes tick k's params only once they cover k,
//! never older ones. A slot without params halts processing from its
//! tick: each tick it covers is withheld and not processed, until a slot
//! with params. Replaced params go back on a return ring, so the RT
//! thread never frees one; when that ring is full they are leaked.
//!
//! The committed state of each input travels the same way: the reducer
//! pushes a [`Change`] from the first tick it applies to before it covers
//! that tick, so a covered tick finds every change in force at it. So
//! does a replicated set's margin M, as a [`Margin`] from the first tick
//! a timing entry applies to, on a log any thread reads ([`Margins`]),
//! and whether each output is written, on a log of its own ([`Enabled`]).
//!
//! A change can carry the flow the input reads from its tick on, a
//! [`Route`]. The reducer announces the route to the opener as soon as it
//! knows it, so the flow's reader is open when the tick thread swaps it in.

use std::mem;
use std::sync::{Arc, OnceLock};

use mfdk_describe::tick::InputState;
use mfdk_time::Rate;

use crate::ring::{Consumer, Producer, ring};
use crate::sync::{AtomicU64, Ordering, Padded};

pub use mfdk_time::W_ARM_NS;

/// The slots the RT side holds pending.
pub const PENDING: usize = 256;
/// The changes a [`Steps`] log keeps.
const STEPS: usize = 16;

/// A change of the params from tick `from` on; `None` halts processing
/// from there.
pub struct Slot<P> {
    pub from: u64,
    pub params: Option<Box<P>>,
}

/// What the RT side holds for a tick.
#[derive(Debug, PartialEq, Eq)]
pub enum Take<'a, P> {
    /// The params do not cover the tick yet.
    Uncovered,
    /// The reducer halted processing at or before the tick: it is
    /// withheld, never processed with older params.
    Halted,
    Params(&'a P),
}

/// Input `input`'s committed state from tick `from` on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub from: u64,
    /// The input's position in the lane's inputs.
    pub input: usize,
    pub state: InputState,
    /// The input's committed flow from `from` on, as this replica judged
    /// it ([`crate::accept::judge`]); `None` keeps the one before.
    pub flow: Option<Flow>,
    /// The flow the input reads from `from` on; `None` keeps the one
    /// before.
    pub route: Option<Route>,
}

/// The flow an input reads from an instant on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// The apply point of the activation that routed it, TAI ns, the same
    /// on every replica; above 0, which stands for the flow the lane
    /// starts with.
    pub at: u64,
    /// The flow id; `None` closes the input, which then reads nothing.
    pub flow: Option<String>,
}

/// The set's margin M in force from tick `from` on, in ns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Margin {
    pub from: u64,
    pub margin: u64,
}

/// The flow the set committed for an input, as this replica holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Flow {
    /// This replica holds a definition of the committed digest: its own
    /// flow's, or the one the entry carries. A read of a flow of another
    /// digest is not the set's.
    Judged {
        digest: u64,
        /// The definition's sample rate, for an audio input.
        rate: Option<Rate>,
        /// The definition's frame width and height, for a video input.
        frame: Option<(u32, u32)>,
        /// The black grain a black fill renders from the definition, or a
        /// channel's zeros for the longest tick at its rate for a silence;
        /// empty for any other fill.
        fill: Vec<u8>,
    },
    /// This replica holds no definition of the committed digest, so it
    /// cannot tell the input's state: no read of the input is the set's.
    Unjudged,
}

/// Why a slot was not pushed; the slot comes back.
pub enum Refused<P> {
    /// The pending ring is full.
    Busy(Slot<P>),
    /// The slot's first tick starts beyond the arming window.
    NotArmed(Slot<P>),
}

/// Why a change was not pushed; the change comes back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unpushed<C = Change> {
    /// The change ring is full.
    Busy(C),
    /// The params already cover its first tick, which a replica may have
    /// computed without it: replicas would take it at different ticks.
    Covered(C),
}

/// A log of the last [`STEPS`] changes of a value, change j at
/// `j % STEPS` as `(from, value)`: one thread writes it, any reads it.
struct Steps {
    entries: [(AtomicU64, AtomicU64); STEPS],
    /// The changes the writer began to write, then wrote.
    begun: Padded,
    pushed: Padded,
}

impl Steps {
    fn new() -> Self {
        Steps {
            entries: std::array::from_fn(|_| (AtomicU64::new(0), AtomicU64::new(0))),
            begun: Padded(AtomicU64::new(0)),
            pushed: Padded(AtomicU64::new(0)),
        }
    }

    /// The value of the last change from `k` or earlier, `None` without
    /// one in the log.
    fn at(&self, k: u64) -> Option<u64> {
        let pushed = self.pushed.0.load(Ordering::Acquire);
        for j in (pushed.saturating_sub(STEPS as u64)..pushed).rev() {
            let (from, value) = &self.entries[j as usize % STEPS];
            let (from, value) = (from.load(Ordering::Acquire), value.load(Ordering::Acquire));
            // Read after both, it tells whether the reducer began to
            // overwrite them meanwhile. Reaching that takes STEPS newer
            // changes, each past the tick asked for; the reader then goes
            // by the value the lane started with.
            if self.begun.0.load(Ordering::Acquire) > j + STEPS as u64 {
                return None;
            }
            if from <= k {
                return Some(value);
            }
        }
        None
    }

    /// Writes the next change, overwriting the oldest.
    fn push(&self, from: u64, value: u64) {
        let j = self.pushed.0.load(Ordering::Relaxed);
        self.begun.0.store(j + 1, Ordering::Relaxed);
        let entry = &self.entries[j as usize % STEPS];
        entry.0.store(from, Ordering::Release);
        entry.1.store(value, Ordering::Release);
        self.pushed.0.store(j + 1, Ordering::Release);
    }
}

/// What both ends share, each value on a line of its own.
struct Shared {
    /// Every tick below it is covered; the reducer writes it.
    covered: Padded,
    /// Params the RT side leaked; the RT side writes it.
    leaked: Padded,
    /// The margin changes, which the reducer writes.
    margins: Steps,
    /// Per output, whether it is written, which the reducer writes; set
    /// once by the lane.
    enabled: OnceLock<Vec<Steps>>,
}

/// Whether an output is written, tick by tick, for any thread that writes
/// it.
pub struct Enabled(Arc<Shared>, usize);

impl Enabled {
    /// Whether tick `k` is written: as the last change from `k` or earlier
    /// says, and with none, true.
    pub fn at(&self, k: u64) -> bool {
        let steps = self.0.enabled.get().and_then(|e| e.get(self.1));
        steps.and_then(|s| s.at(k)) != Some(0)
    }
}

/// The margin changes of a feed, for a thread beside the RT one: a pull
/// host's clock thread.
pub struct Margins(Arc<Shared>);

impl Margins {
    /// The margin from the last change from tick `k` or earlier, covered
    /// or not; `None` without one.
    pub fn at(&self, k: u64) -> Option<u64> {
        self.0.margins.at(k)
    }
}

/// The reducer's end.
pub struct Feeder<P> {
    slots: Producer<Slot<P>>,
    changes: Producer<Change>,
    routes: Producer<(usize, Route)>,
    returns: Consumer<Box<P>>,
    unlocked: Arc<std::sync::atomic::AtomicU64>,
    shared: Arc<Shared>,
}

/// The RT thread's end.
pub struct Taker<P> {
    slots: Consumer<Slot<P>>,
    changes: Consumer<Change>,
    next_change: Option<Change>,
    /// The announced routes, until the lane hands them to its opener.
    pub(crate) routes: Option<Consumer<(usize, Route)>>,
    returns: Producer<Box<P>>,
    /// The locks of a change's fill refused; the lane counts its own
    /// buffers' here too.
    pub(crate) unlocked: Arc<std::sync::atomic::AtomicU64>,
    shared: Arc<Shared>,
    next: Option<Slot<P>>,
    current: Option<Box<P>>,
    /// The slot in force halts processing.
    halted: bool,
}

/// A feed of params with [`PENDING`] slots and as many returns.
pub fn feed<P>() -> (Feeder<P>, Taker<P>) {
    let (slots_tx, slots_rx) = ring(PENDING);
    let (returns_tx, returns_rx) = ring(PENDING);
    let (changes_tx, changes_rx) = ring(PENDING);
    let (routes_tx, routes_rx) = ring(PENDING);
    let shared = Arc::new(Shared {
        covered: Padded(AtomicU64::new(0)),
        leaked: Padded(AtomicU64::new(0)),
        margins: Steps::new(),
        enabled: OnceLock::new(),
    });
    let unlocked = Arc::<std::sync::atomic::AtomicU64>::default();
    let feeder = Feeder {
        slots: slots_tx,
        changes: changes_tx,
        routes: routes_tx,
        returns: returns_rx,
        unlocked: unlocked.clone(),
        shared: shared.clone(),
    };
    let taker = Taker {
        slots: slots_rx,
        changes: changes_rx,
        next_change: None,
        routes: Some(routes_rx),
        returns: returns_tx,
        unlocked,
        shared,
        next: None,
        current: None,
        halted: false,
    };
    (feeder, taker)
}

impl<P> Feeder<P> {
    /// Pushes `slot`, whose first tick starts at TAI `start`, at `now`.
    /// Slots are pushed in tick order, the first starting at or before the
    /// first tick the RT side takes.
    pub fn push(&mut self, slot: Slot<P>, start: u64, now: u64) -> Result<(), Refused<P>> {
        if start > now.saturating_add(W_ARM_NS) {
            return Err(Refused::NotArmed(slot));
        }
        self.slots.push(slot).map_err(Refused::Busy)
    }

    /// Pushes `change`, before the params cover its first tick. Changes
    /// are pushed in tick order. The fill it carries is written once and
    /// locked, as the tick thread hands it to `process`; a lock refused is
    /// counted.
    #[expect(clippy::result_large_err, reason = "the caller keeps the change")]
    pub fn change(&mut self, mut change: Change) -> Result<(), Unpushed> {
        // Only this end writes `covered`.
        if change.from < self.shared.covered.0.load(Ordering::Relaxed) {
            return Err(Unpushed::Covered(change));
        }
        if let Some(Flow::Judged { fill, .. }) = &mut change.flow
            && !crate::setup::prefault_and_lock(fill)
        {
            self.unlocked.fetch_add(1, Ordering::Relaxed);
        }
        self.changes.push(change).map_err(Unpushed::Busy)
    }

    /// Pushes the margin `change` on the log, as [`Feeder::change`] does
    /// an input's change, never `Busy`: the log overwrites its oldest.
    pub fn margin(&mut self, change: Margin) -> Result<(), Unpushed<Margin>> {
        let s = &self.shared;
        // Only this end writes `covered` and the log.
        if change.from < s.covered.0.load(Ordering::Relaxed) {
            return Err(Unpushed::Covered(change));
        }
        s.margins.push(change.from, change.margin);
        Ok(())
    }

    /// Tells the opener that input `input` is to read `route`, so it opens
    /// the flow ahead of the [`Change`] that swaps it in; a route without
    /// a flow drops what was opened ahead. Every route is announced before
    /// its change is pushed. False while the ring is full.
    pub fn announce(&mut self, input: usize, route: Route) -> bool {
        self.routes.push((input, route)).is_ok()
    }

    /// Writes output `output` or not from tick `from` on, before the params
    /// cover it. Only a change is pushed. False when they cover it already
    /// or no lane runs the feed yet.
    pub fn enable(&mut self, output: usize, from: u64, on: bool) -> bool {
        // Only this end writes `covered` and the log.
        if from < self.shared.covered.0.load(Ordering::Relaxed) {
            return false;
        }
        let Some(steps) = self.shared.enabled.get().and_then(|e| e.get(output)) else {
            return false;
        };
        steps.push(from, u64::from(on));
        true
    }

    /// Declares the params of every tick below `tick` final: every slot
    /// and change covering them is pushed.
    pub fn cover(&mut self, tick: u64) {
        self.shared.covered.0.fetch_max(tick, Ordering::Release);
    }

    /// Drops the params the RT thread replaced.
    pub fn reclaim(&mut self) {
        while self.returns.pop().is_some() {}
    }

    /// Params the RT side leaked because the return ring was full.
    pub fn leaked(&self) -> u64 {
        self.shared.leaked.0.load(Ordering::Relaxed)
    }
}

impl<P> Taker<P> {
    /// What tick `k` runs with: [`Take::Uncovered`] while tick k is not
    /// covered yet, or no slot pushed starts at or before k.
    pub fn take(&mut self, k: u64) -> Take<'_, P> {
        if self.shared.covered.0.load(Ordering::Acquire) <= k {
            return Take::Uncovered;
        }
        loop {
            if self.next.is_none() {
                self.next = self.slots.pop();
            }
            match self.next.take() {
                Some(Slot { from, params }) if from <= k => {
                    self.halted = params.is_none();
                    if let Some(params) = params
                        && let Some(old) = self.current.replace(params)
                        && let Err(old) = self.returns.push(old)
                    {
                        // Dropping it here would free on the RT thread;
                        // forgotten, it is never freed.
                        mem::forget(old);
                        self.shared.leaked.0.fetch_add(1, Ordering::Relaxed);
                    }
                }
                later => {
                    self.next = later;
                    break;
                }
            }
        }
        match self.current.as_deref() {
            _ if self.halted => Take::Halted,
            Some(p) => Take::Params(p),
            None => Take::Uncovered,
        }
    }

    /// The next input change in force at tick `k`, once the params cover
    /// k: every change from k or earlier comes out, in the order pushed.
    pub fn change(&mut self, k: u64) -> Option<Change> {
        if self.shared.covered.0.load(Ordering::Acquire) <= k {
            return None;
        }
        let next = self.next_change.take().or_else(|| self.changes.pop())?;
        if next.from <= k {
            Some(next)
        } else {
            self.next_change = Some(next);
            None
        }
    }

    /// The margin in force at tick `k` once the params cover k, from the
    /// last change from k or earlier; `None` without one.
    pub fn margin(&self, k: u64) -> Option<u64> {
        if self.shared.covered.0.load(Ordering::Acquire) <= k {
            return None;
        }
        self.shared.margins.at(k)
    }

    /// The logs of whether each of the lane's `n` outputs is written.
    pub fn outputs(&self, n: usize) -> impl Iterator<Item = Enabled> + use<P> {
        let shared = self.shared.clone();
        let _ = shared.enabled.set((0..n).map(|_| Steps::new()).collect());
        (0..n).map(move |i| Enabled(shared.clone(), i))
    }

    /// The margin changes, for a thread beside this one.
    pub fn margins(&self) -> Margins {
        Margins(self.shared.clone())
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    // Whether an output is written is asked for the tick written, which
    // any thread may do behind or ahead of the changes: a tick before a
    // change keeps what held then. An output without a change is written,
    // and a change the params already cover is refused.
    #[test]
    fn an_output_is_written_as_the_last_change_before_the_tick_says() {
        let (mut feeder, taker) = feed::<()>();
        assert!(!feeder.enable(0, 1, false), "no lane runs the feed");
        let on: Vec<Enabled> = taker.outputs(2).collect();
        assert!(feeder.enable(0, 5, false));
        assert!(feeder.enable(0, 8, true));
        let at = |o: usize| [4, 5, 7, 8].map(|k| on[o].at(k));
        assert_eq!(at(0), [true, false, false, true]);
        assert_eq!(at(1), [true; 4]);
        feeder.cover(9);
        assert!(!feeder.enable(1, 8, false));
        assert!(!feeder.enable(2, 9, false), "no such output");
    }

    // The tick thread reads a fill that came with a change, so its pages
    // are mapped before the change is pushed, not at that tick.
    #[test]
    fn a_changes_fill_is_in_memory_before_its_tick() {
        const LEN: usize = 8 << 20;
        let resident = |fill: &[u8]| {
            // SAFETY: sysconf takes a name and touches no memory.
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
            let from = fill.as_ptr().addr().next_multiple_of(page) - fill.as_ptr().addr();
            let len = (fill.len() - from) / page * page;
            let mut pages = vec![0u8; len / page];
            let start = fill[from..].as_ptr().cast_mut().cast();
            // SAFETY: the range is mapped, as `fill`'s, and `pages` has a
            // byte for each of its pages.
            let r = unsafe { libc::mincore(start, len, pages.as_mut_ptr().cast()) };
            assert_eq!(r, 0);
            pages.iter().filter(|p| **p & 1 == 1).count() * 100 / pages.len()
        };
        let fill = vec![0; LEN];
        assert!(resident(&fill) < 100, "mapped by its allocation");
        let (mut tx, mut rx) = feed::<u32>();
        let change = Change {
            from: 1,
            input: 0,
            state: InputState::Live,
            flow: Some(Flow::Judged {
                digest: 1,
                rate: None,
                frame: None,
                fill,
            }),
            route: None,
        };
        assert!(tx.change(change).is_ok());
        tx.cover(2);
        let Some(Flow::Judged { fill, .. }) = rx.change(1).unwrap().flow else {
            panic!("the change carries its flow");
        };
        assert_eq!(resident(&fill), 100);
    }

    fn slot(from: u64, value: u32) -> Slot<u32> {
        Slot {
            from,
            params: Some(Box::new(value)),
        }
    }

    #[test]
    fn a_tick_runs_only_with_params_covering_it() {
        let (mut tx, mut rx) = feed();
        assert_eq!(rx.take(0), Take::Uncovered);
        tx.push(slot(0, 10), 0, 0).ok().unwrap();
        tx.push(slot(5, 50), 0, 0).ok().unwrap();
        assert_eq!(rx.take(0), Take::Uncovered, "pushed but not covered");
        tx.cover(5);
        assert_eq!(rx.take(4), Take::Params(&10));
        assert_eq!(rx.take(5), Take::Uncovered, "tick 5 is not covered yet");
        tx.cover(6);
        assert_eq!(rx.take(5), Take::Params(&50));
        tx.reclaim();
    }

    // A slot without params halts every tick it covers, whatever params
    // the RT side held before; the next slot with params resumes.
    #[test]
    fn a_halt_withholds_its_ticks_until_params_follow() {
        let (mut tx, mut rx) = feed();
        tx.push(slot(0, 10), 0, 0).ok().unwrap();
        let halt = Slot {
            from: 2,
            params: None,
        };
        tx.push(halt, 0, 0).ok().unwrap();
        tx.push(slot(4, 40), 0, 0).ok().unwrap();
        tx.cover(5);
        let taken: Vec<_> = (0..5)
            .map(|k| match rx.take(k) {
                Take::Params(p) => Some(*p),
                Take::Halted => None,
                Take::Uncovered => panic!("tick {k} is covered"),
            })
            .collect();
        assert_eq!(taken, [Some(10), Some(10), None, None, Some(40)]);
    }

    // A change waits for the params to cover its tick, and one from a
    // later tick waits for that tick. A change from a tick already covered
    // comes back: a replica may have computed that tick without it.
    #[test]
    fn an_input_change_comes_out_once_its_tick_is_covered() {
        let (mut tx, mut rx) = feed::<u32>();
        let change = |from, state| Change {
            from,
            input: 1,
            state,
            flow: None,
            route: None,
        };
        let down = change(5, InputState::Filled(mfdk_describe::describe::Fill::Black));
        let refused = change(7, InputState::Absent);
        assert!(tx.change(down.clone()).is_ok() && tx.change(refused.clone()).is_ok());
        assert_eq!(rx.change(5), None, "not covered");
        tx.cover(6);
        assert_eq!(rx.change(4), None, "from 5 on");
        assert_eq!(rx.change(5), Some(down));
        assert_eq!(rx.change(5), None);
        tx.cover(8);
        assert_eq!(rx.change(6), None);
        assert_eq!(rx.change(7), Some(refused));
        let behind = change(7, InputState::Live);
        assert_eq!(tx.change(behind.clone()), Err(Unpushed::Covered(behind)));
        let next = change(8, InputState::Live);
        assert!(tx.change(next).is_ok());
        for from in 9..PENDING as u64 + 8 {
            assert!(tx.change(change(from, InputState::Live)).is_ok());
        }
        let full = change(PENDING as u64 + 8, InputState::Live);
        assert_eq!(tx.change(full.clone()), Err(Unpushed::Busy(full)));
    }

    // A margin change waits for the params to cover its tick; a tick takes
    // the last one from it or earlier, and one from a tick already covered
    // comes back. The clock thread's view reads them covered or not, and
    // each tick its own, whatever ticks were asked before.
    #[test]
    fn a_margin_change_comes_out_once_its_tick_is_covered() {
        let (mut tx, rx) = feed::<u32>();
        let clock = rx.margins();
        let margin = |from, margin| Margin { from, margin };
        for change in [margin(3, 30), margin(4, 40), margin(6, 20)] {
            assert!(tx.margin(change).is_ok());
        }
        assert_eq!(rx.margin(4), None, "not covered");
        assert_eq!(clock.at(6), Some(20));
        tx.cover(5);
        assert_eq!(rx.margin(2), None, "from 3 on");
        assert_eq!(rx.margin(4), Some(40));
        assert_eq!(rx.margin(3), Some(30));
        tx.cover(7);
        assert_eq!(rx.margin(5), Some(40));
        assert_eq!(rx.margin(6), Some(20));
        assert_eq!(clock.at(5), Some(40));
        let behind = margin(6, 10);
        assert_eq!(tx.margin(behind), Err(Unpushed::Covered(behind)));
    }

    // The log keeps the last 16 changes: a tick before all of them finds
    // none, the ticks they cover find theirs.
    #[test]
    fn the_margin_log_keeps_its_last_changes() {
        let (mut tx, rx) = feed::<u32>();
        for from in 1..=STEPS as u64 + 1 {
            assert!(
                tx.margin(Margin {
                    from,
                    margin: from * 10
                })
                .is_ok()
            );
        }
        tx.cover(u64::MAX);
        assert_eq!(rx.margin(1), None, "overwritten");
        assert_eq!(rx.margin(2), Some(20));
        assert_eq!(rx.margin(u64::MAX - 1), Some(170));
    }

    #[test]
    fn a_slot_beyond_the_arming_window_or_a_full_ring_is_refused() {
        let (mut tx, _rx) = feed();
        let late = tx.push(slot(9, 1), W_ARM_NS + 1, 0);
        assert!(matches!(late, Err(Refused::NotArmed(s)) if s.from == 9));
        for i in 0..PENDING as u64 {
            tx.push(slot(i, 0), W_ARM_NS, 0).ok().unwrap();
        }
        assert!(matches!(tx.push(slot(999, 0), 0, 0), Err(Refused::Busy(_))));
    }

    // A replaced value the return ring cannot take is leaked: its
    // destructor never runs, so nothing is freed on the RT thread.
    #[test]
    fn replaced_params_return_to_the_reducer_or_are_leaked() {
        let alive = Arc::new(());
        let (mut tx, mut rx) = feed();
        let mut step = |tx: &mut Feeder<Arc<()>>, i: u64| {
            let slot = Slot {
                from: i,
                params: Some(Box::new(alive.clone())),
            };
            tx.push(slot, 0, 0).ok().unwrap();
            tx.cover(i + 1);
            assert!(matches!(rx.take(i), Take::Params(_)));
            tx.leaked()
        };
        // The first slot replaces nothing; the next PENDING fill the
        // return ring, and one more leaks.
        for i in 0..=PENDING as u64 {
            assert_eq!(step(&mut tx, i), 0);
        }
        assert_eq!(step(&mut tx, PENDING as u64 + 1), 1);
        // Ours, the current one, PENDING returned and the leaked one.
        assert_eq!(Arc::strong_count(&alive), PENDING + 3);
        tx.reclaim();
        assert_eq!(Arc::strong_count(&alive), 3);
        assert_eq!(step(&mut tx, PENDING as u64 + 2), 1);
        assert_eq!(Arc::strong_count(&alive), 4);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;

    // Whatever the interleaving, tick 1 never runs with the params of
    // tick 0 once the reducer covered it.
    #[test]
    fn covered_params_are_never_older_than_the_tick() {
        loom::model(|| {
            let (mut tx, mut rx) = feed::<u32>();
            tx.push(
                Slot {
                    from: 0,
                    params: Some(Box::new(0)),
                },
                0,
                0,
            )
            .ok()
            .unwrap();
            tx.cover(1);
            let reducer = loom::thread::spawn(move || {
                tx.push(
                    Slot {
                        from: 1,
                        params: Some(Box::new(1)),
                    },
                    0,
                    0,
                )
                .ok()
                .unwrap();
                tx.cover(2);
            });
            assert_eq!(rx.take(0), Take::Params(&0));
            if let Take::Params(p) = rx.take(1) {
                assert_eq!(*p, 1);
            }
            reducer.join().unwrap();
            assert_eq!(rx.take(1), Take::Params(&1));
        });
    }

    // Whatever the interleaving, a tick whose params are covered finds the
    // change the reducer pushed for it before it covered the tick.
    #[test]
    fn a_covered_tick_never_misses_its_change() {
        loom::model(|| {
            let (mut tx, mut rx) = feed::<u32>();
            tx.push(
                Slot {
                    from: 0,
                    params: Some(Box::new(0)),
                },
                0,
                0,
            )
            .ok()
            .unwrap();
            tx.cover(1);
            let absent = Change {
                from: 1,
                input: 0,
                state: InputState::Absent,
                flow: None,
                route: None,
            };
            let pushed = absent.clone();
            let reducer = loom::thread::spawn(move || {
                tx.change(pushed).unwrap();
                tx.cover(2);
            });
            assert_eq!(rx.change(0), None);
            let covered = rx.take(1) != Take::Uncovered;
            let taken = rx.change(1);
            if covered {
                assert_eq!(taken, Some(absent.clone()));
            }
            reducer.join().unwrap();
            assert_eq!(taken.or_else(|| rx.change(1)), Some(absent));
            assert_eq!(rx.change(1), None);
        });
    }
}
