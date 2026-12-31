//! The replay thread of a class-3 join: it runs the ticks after the
//! donor's core off the tick thread, and hands the signal state over at
//! the first tick boundary the tick thread has not reached
//! (`docs/concepts/joins.md`).
//!
//! For each tick from `k0 + 1` on, it advances the replay's copy of the
//! command log, which runs `reduce` and `derive` ([`Log`]), reads the
//! tick's inputs from their history by index ([`History`]) and runs
//! `process` on its own signal state, which starts as the core. Its
//! thread runs SCHED_OTHER under the denormal mode, which it takes with
//! [`crate::setup::thread`] before it calls [`run`]; a tick computed
//! without the mode ends the attempt.
//!
//! A read of an index the history no longer holds, aged out of the ring
//! or overwritten by a later index, ends the attempt as `replay_too_slow`
//! at once, and so do a grain that went bad while `process` used it and a
//! replay the copy judges too slow. The reads of
//! the first tick, input index `k0 + 1 - d` at content offset `d`, are
//! checked so before anything else runs. Any other failed read follows
//! the tick thread's rule: an index not there yet is waited for until
//! the tick is due, then the input's fill stands in.
//!
//! The copy also holds each input's committed state and flow, which it
//! hands the history tick by tick as the reducer hands them the tick
//! thread ([`crate::params::Change`]): the core's before the first tick,
//! then each tick's once the copy advanced to it. An input the set took
//! down or refused is not read, as on the tick thread, so its ring bounds
//! nothing.
//!
//! The replay never runs a tick the tick thread would fail apart on, whose
//! state the set's other replicas do not compute: one with an input whose
//! committed flow this replica cannot judge, or whose history flow has
//! another digest than the committed one while the input is live or
//! repeats a grain of it ([`crate::lane`]). Such a tick ends the attempt
//! as [`End::Apart`] before `process` runs it.
//!
//! A panic in `process` is caught and ends the attempt as a fault at
//! that tick; the replay's signal state is dropped with it.
//!
//! Given the thread's slot of the fault record, each `reduce`, `derive`
//! and `process` call is entered on it, as on the reducer and the tick
//! thread, so a fatal signal in one is recorded with the call.

use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mfdk_describe::family::Families;
use mfdk_describe::tick::{InputState, Inputs, Outcome, Outputs, Tick};
use mfdk_mxl::read::{Failure, input_range, settle};
use mfdk_time::{IndexMath, Rate};

use crate::clock::Clock;
use crate::fault::{Armed, Id, Stage};
use crate::fpenv;
use crate::handoff::{Answer, Giver, Offer};
use crate::lane::{InputSpec, POLL_NS, SetFlow};
use crate::params::{Change, Flow};
use crate::schedule::Schedule;

/// The replay's copy of the command log: in a runtime, the replica
/// crate's `Replay`, whose `catch_up` and `advance` take each tick's
/// commands in apply order and run `reduce`, and whose product state
/// `derive` turns into the tick's params.
pub trait Log {
    /// What `process` takes for a tick.
    type Params;
    /// Why the copy ended the attempt.
    type Failed;
    /// Takes the commands of tick `k`, which starts at TAI `start`, and
    /// derives its params: `Ok(false)` while the copy cannot take the tick
    /// yet. Asked again until it answers true, then never again for `k`.
    /// Each `reduce` and `derive` call is entered on `armed`, if given.
    fn advance(
        &mut self,
        k: u64,
        start: u64,
        armed: Option<&mut Armed<'_>>,
    ) -> Result<bool, Self::Failed>;
    /// The params of the tick the copy advanced to last.
    fn params(&self) -> &Self::Params;
    /// The command applied last before the tick the copy advanced to last,
    /// and those that tick applied: what its `process` call is entered
    /// with.
    fn applied(&self) -> (Option<Id>, &[Id]);
    /// Whether the commands halt the tick the copy advanced to last: the
    /// tick thread does not process such a tick, so the replay does not
    /// either.
    fn halts(&self) -> bool;
    /// Takes that `process` ran the tick the copy advanced to last, one it
    /// does not halt. A panic there ends the attempt instead
    /// ([`End::Fault`]).
    fn ran(&mut self);
    /// The next change of an input's committed state in force at tick `k`
    /// that the copy holds, in the order the reducer pushes them
    /// ([`crate::params::Taker::change`]): before the first `advance`,
    /// those of the core's state, and once `advance(k)` answered true,
    /// those of tick `k`.
    fn change(&mut self, k: u64) -> Option<Change>;
    /// Whether a replay that ran `ticks` ticks holding `input` ns of input
    /// in `wall` ns since it started keeps its budget: the replica crate's
    /// `Budget::judge`.
    fn keeps_pace(&self, ticks: u64, input: u64, wall: u64) -> bool;
}

/// The inputs of the replayed ticks, read from each input's flow by
/// index: in a runtime, readers of the flows whose rings hold the
/// history.
pub trait History {
    /// Prepares the tick view of an input that takes its committed fill
    /// without reading the ring. Stateless histories need no preparation.
    fn fill(&mut self, _input: usize, _range: Range<u64>) {}

    /// The rate input `input` is read at from here on, the flow a live one
    /// reads being open: a change can route it to one of another rate.
    fn rate(&mut self, input: usize) -> Rate;

    /// Reads the indices `range` of input `input`, as numbered in
    /// [`Attempt::inputs`], for the tick being replayed. While it reads no
    /// flow of the input, the read fails, as a read without a reader does
    /// on the tick thread.
    fn read(&mut self, input: usize, range: Range<u64>) -> Result<(), Failure>;
    /// Whether a grain read for the tick went bad by `now`, read after
    /// `process`: the state then holds other content than the set's. A
    /// history that keeps what it read has none.
    fn outlived(&self, _math: &impl IndexMath, _now: u64) -> bool {
        false
    }
    /// The digest of the definition of the flow it reads input `input`
    /// from ([`mfdk_mxl::flow::digest`]), `None` while it reads none. The
    /// attempt compares it with the committed flow's on every read.
    fn digest(&self, input: usize) -> Option<u64>;
    /// The tick's inputs as `process` reads them, a failed read with the
    /// input's fill as on the tick thread, and outputs written nowhere.
    fn views(&mut self) -> (&dyn Inputs, &mut dyn Outputs);
    /// The instance's family members, which the replayed ticks' member
    /// handles name as the tick thread's do.
    fn members(&self) -> Arc<Families>;
    /// Takes an input's committed state and flow from the next tick on, as
    /// the tick thread takes them: `views` hands `process` the state, and
    /// the input's fill or failed read as the lane does.
    fn change(&mut self, change: Change);
}

/// What one replay attempt runs on.
pub struct Attempt<'a, M, L, H> {
    pub schedule: &'a Schedule<M>,
    /// The domain's inputs, whose content offsets say with the rates of
    /// [`History::rate`] which indices a tick reads.
    pub inputs: &'a [InputSpec],
    pub log: L,
    pub history: H,
    /// When the replay started, TAI ns: the pace is judged on the wall time
    /// since, so the caller takes the lag it judges by from the same clock
    /// read.
    pub started: u64,
    /// The replay thread's slot of the fault record, which each `reduce`,
    /// `derive` and `process` call is entered on.
    pub armed: Option<&'a mut Armed<'static>>,
}

/// How an attempt ended.
#[derive(Debug, PartialEq, Eq)]
pub enum End<F> {
    /// The tick thread took the state at tick `at`.
    Handed { at: u64 },
    /// `replay_too_slow`: the copy judged the replay too slow, or a read
    /// found its index gone from the history, or a grain went bad in use.
    TooSlow,
    /// The copy ended the attempt.
    Failed(F),
    /// Tick `tick` reads input `input` apart from the set's other
    /// replicas, as the tick thread would: this replica cannot judge the
    /// input's committed flow, or the history reads a flow of another
    /// digest. `process` did not run the tick.
    Apart { tick: u64, input: usize },
    /// Tick `tick` ran without the denormal mode, or `process` changed it.
    Fpenv { tick: u64 },
    /// `process` panicked in the tick at boundary `at`. The set may not
    /// share the fault, so the copy does not go on past it: the attempt
    /// fails and the next one takes a core past it.
    Fault { at: u64 },
    /// Asked to. An offer for tick `out` may still be out: the tick thread
    /// may take it, so before another attempt runs on the same giver the
    /// caller waits for its answer ([`Giver::answer`]), and counts a
    /// `Taken` there as a hand-off at `out`.
    Stopped { out: Option<u64> },
    /// The next tick has no instants on the timeline.
    Timeline,
}

/// Replays the ticks from `core`, the donor's state after tick `k0`
/// offered for tick `k0 + 1`, through `process`, a
/// [`crate::host::Signal`]'s as a rule, until the tick thread takes the
/// state over `giver`, the attempt fails, `stop` is set, or a reset plan
/// closed `giver`.
/// `touch` runs on the state before each offer, off RT: a state's
/// [`mfdk_describe::signal::Snapshot::prefault`] as a rule, so the tick
/// thread that takes it over takes no page fault on it.
pub fn run<M, L, H, S>(
    a: &mut Attempt<'_, M, L, H>,
    core: Offer<S>,
    mut process: impl FnMut(&mut S, &mut Tick<'_>, &L::Params) -> Outcome,
    mut touch: impl FnMut(&mut S),
    giver: &mut Giver<S>,
    clock: &impl Clock,
    stop: &AtomicBool,
) -> End<L::Failed>
where
    M: IndexMath,
    L: Log,
    H: History,
{
    let started = a.started;
    let Offer {
        at: first,
        mut state,
    } = core;
    let Some(range) = a.schedule.range(first) else {
        return End::Timeline;
    };
    let mut reads = vec![(InputState::Live, SetFlow::Open); a.inputs.len()];
    a.take_changes(first, &mut reads);
    // The core's flows may still change with the first tick's commands,
    // so a read apart ends the attempt only at the tick.
    if matches!(a.read(&range, true, &reads), Reads::Aged) {
        return End::TooSlow;
    }
    let (mut k, mut ticks, mut input) = (first, 0, 0);
    loop {
        let (Some(times), Some(range)) = (a.schedule.times(k), a.schedule.range(k)) else {
            return End::Timeline;
        };
        // The state is the one after tick k - 1 until tick k runs.
        let mut advanced = false;
        loop {
            if stop.load(Ordering::Acquire) || giver.closed() {
                return End::Stopped { out: None };
            }
            if giver.asked().is_some_and(|asked| asked < k) {
                touch(&mut state);
                match hand(giver, k, state, clock, stop) {
                    Hand::Taken => return End::Handed { at: k },
                    Hand::Missed(back) => state = back,
                    Hand::Stopped => return End::Stopped { out: Some(k) },
                }
                continue;
            }
            if !advanced {
                match a.log.advance(k, times.start, a.armed.as_deref_mut()) {
                    Ok(true) => {
                        advanced = true;
                        a.take_changes(k, &mut reads);
                    }
                    Ok(false) => {}
                    Err(failed) => return End::Failed(failed),
                }
            }
            if advanced {
                match a.read(&range, clock.now() >= times.due, &reads) {
                    Reads::Settled => break,
                    Reads::Aged => return End::TooSlow,
                    Reads::Apart(input) => return End::Apart { tick: k, input },
                    Reads::Waiting => {}
                }
            }
            clock.sleep(POLL_NS);
        }
        if !a.log.halts() {
            let mode = fpenv::is_set();
            let members = a.history.members();
            let (ins, outs) = a.history.views();
            // A replayed tick has no records: its metric writes and log
            // records are dropped, and not counted.
            let mut tick = Tick::new(range, times.start, ins, outs).with_members(&members);
            let params = a.log.params();
            let (last, ids) = a.log.applied();
            let call = (a.armed.as_deref_mut())
                .map(|armed| armed.enter(Stage::Process, times.start, last, ids));
            let ran = catch_unwind(AssertUnwindSafe(|| {
                process(&mut *state, &mut tick, params);
            }));
            drop(call);
            if ran.is_err() {
                return End::Fault { at: times.start };
            }
            if a.history.outlived(a.schedule.math(), clock.now()) {
                return End::TooSlow;
            }
            a.log.ran();
            if !(mode && fpenv::is_set()) {
                return End::Fpenv { tick: k };
            }
        }
        ticks += 1;
        input += times.end - times.start;
        if !a
            .log
            .keeps_pace(ticks, input, clock.now().saturating_sub(started))
        {
            return End::TooSlow;
        }
        k += 1;
    }
}

enum Reads {
    Settled,
    /// An index is not there yet and the tick is not due.
    Waiting,
    /// An index is gone from the history.
    Aged,
    /// The input reads apart from the set's other replicas.
    Apart(usize),
}

impl<M: IndexMath, L: Log, H: History> Attempt<'_, M, L, H> {
    /// Hands the history the changes in force at tick `k` the copy holds,
    /// and keeps in `reads`, per input, its state and committed flow.
    fn take_changes(&mut self, k: u64, reads: &mut [(InputState, SetFlow)]) {
        while let Some(change) = self.log.change(k) {
            if let Some((state, flow)) = reads.get_mut(change.input) {
                *state = change.state;
                match change.flow {
                    Some(Flow::Unjudged) => *flow = SetFlow::Unjudged,
                    Some(Flow::Judged { digest, .. }) => *flow = SetFlow::Digest(digest),
                    None => {}
                }
            }
            self.history.change(change);
        }
    }

    /// Reads every live input of the tick over `range` of the domain's
    /// rate, the tick being `due` or not, but one that reads apart. An
    /// index gone ends the reads at once; one apart only once every other
    /// input is checked.
    fn read(&mut self, range: &Range<u64>, due: bool, reads: &[(InputState, SetFlow)]) -> Reads {
        let (mut waiting, mut apart) = (false, None);
        for (i, spec) in self.inputs.iter().enumerate() {
            let Some(&(state, flow)) = reads.get(i) else {
                continue;
            };
            let rate = self.history.rate(i);
            if flow.apart(self.history.digest(i), state, spec.fill) {
                apart = apart.or(Some(i));
                continue;
            }
            let indices = input_range(
                self.schedule.math(),
                self.schedule.rate(),
                range.clone(),
                rate,
                spec.format.discrete(),
                spec.offset,
            );
            if state != InputState::Live {
                self.history.fill(i, indices);
                continue;
            }
            match self.history.read(i, indices.clone()) {
                Err(failure) if aged(failure, indices.start) => return Reads::Aged,
                read => waiting |= settle(read, due, true).is_none(),
            }
        }
        if let Some(input) = apart {
            Reads::Apart(input)
        } else if waiting {
            Reads::Waiting
        } else {
            Reads::Settled
        }
    }
}

/// Whether a failed read of `index` found it gone from the history: aged
/// out of the ring, or its slot holding a later index.
fn aged(failure: Failure, index: u64) -> bool {
    match failure {
        Failure::TooLate => true,
        Failure::Stale { found } => found > index,
        _ => false,
    }
}

enum Hand<S> {
    Taken,
    Missed(Box<S>),
    Stopped,
}

/// Offers `state` for tick `at` and waits for the tick thread's answer.
fn hand<S>(
    giver: &mut Giver<S>,
    at: u64,
    state: Box<S>,
    clock: &impl Clock,
    stop: &AtomicBool,
) -> Hand<S> {
    giver.offer(at, state);
    loop {
        match giver.answer() {
            Some(Answer::Taken(replaced)) => {
                drop(replaced);
                return Hand::Taken;
            }
            Some(Answer::Missed(offer)) => return Hand::Missed(offer.state),
            None if stop.load(Ordering::Acquire) || giver.closed() => return Hand::Stopped,
            None => clock.sleep(POLL_NS),
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::thread;
    use std::time::Duration;

    use mfdk_describe::describe::{Fill, In, InFamily, Video};
    use mfdk_describe::envelope::{Envelope, EnvelopeWriter};
    use mfdk_describe::tick::{InputState, Read, Samples, SamplesMut, Source};
    use mfdk_mxl::flow::Format;
    use mfdk_time::Harness;

    use super::*;
    use crate::handoff::slot;
    use crate::schedule::{Profile, Timing};

    const MS: u64 = 1_000_000;
    const TICK: u64 = 20 * MS;
    const IN: In<Video> = In::new("in");
    /// A family whose one member is input 0.
    const INS: InFamily<Video> = InFamily::new("ins", "in*");

    fn schedule() -> Schedule<Harness> {
        let timing = Timing {
            margin: 10 * MS,
            hold: 10 * MS,
            window: 8 * MS,
            compute: 2 * MS,
            jitter: 0,
        };
        let rate = Rate::new(50, 1).unwrap();
        Schedule::new(Harness, rate, 1, 1, false, Profile::Replicated, timing).unwrap()
    }

    fn due(k: u64) -> u64 {
        schedule().times(k).unwrap().due
    }

    fn input(offset: u64) -> InputSpec {
        InputSpec {
            name: "in".into(),
            flow: String::new(),
            format: Format::Video,
            events: false,
            rate: Rate::new(50, 1).unwrap(),
            offset,
            floor: None,
            fill: Fill::Empty,
            constant: vec![],
            channels: 0,
            formats: vec![],
            frame: None,
        }
    }

    /// TAI ns, which a sleep moves on by the time slept when it
    /// `jumps`, and otherwise only the test moves.
    struct Clocked {
        now: AtomicU64,
        jumps: bool,
    }

    fn clocked(now: u64, jumps: bool) -> Clocked {
        Clocked {
            now: AtomicU64::new(now),
            jumps,
        }
    }

    impl Clock for Clocked {
        fn now(&self) -> u64 {
            self.now.load(Ordering::SeqCst)
        }

        fn sleep(&self, ns: u64) {
            if self.jumps {
                self.now.fetch_add(ns, Ordering::SeqCst);
            } else {
                thread::sleep(Duration::from_micros(50));
            }
        }
    }

    /// A copy that cannot take each tick in `waits` once per entry, fails
    /// at tick `fails`, halts the ticks in `halts`, and judges the replay
    /// too slow from `slow` ticks. It records the ticks `process` ran.
    #[derive(Default)]
    struct Script {
        advanced: Vec<u64>,
        waits: Vec<u64>,
        fails: Option<u64>,
        halts: Vec<u64>,
        ran: Vec<u64>,
        slow: Option<u64>,
        judged: RefCell<Vec<(u64, u64, u64)>>,
        params: u64,
        /// What the copy says each tick's `process` call is entered with.
        last: Option<Id>,
        ids: Vec<Id>,
        /// Input changes, in the order pushed.
        changes: Vec<Change>,
    }

    impl Log for Script {
        type Params = u64;
        type Failed = u64;

        fn advance(&mut self, k: u64, _: u64, _: Option<&mut Armed<'_>>) -> Result<bool, u64> {
            self.advanced.push(k);
            if self.fails == Some(k) {
                return Err(k);
            }
            if let Some(i) = self.waits.iter().position(|&w| w == k) {
                self.waits.remove(i);
                return Ok(false);
            }
            self.params = k;
            Ok(true)
        }

        fn params(&self) -> &u64 {
            &self.params
        }

        fn applied(&self) -> (Option<Id>, &[Id]) {
            (self.last, &self.ids)
        }

        fn halts(&self) -> bool {
            let k = self.params;
            self.halts.contains(&k)
        }

        fn ran(&mut self) {
            self.ran.push(self.params);
        }

        fn change(&mut self, k: u64) -> Option<Change> {
            let due = self.changes.first().is_some_and(|c| c.from <= k);
            due.then(|| self.changes.remove(0))
        }

        fn keeps_pace(&self, ticks: u64, input: u64, wall: u64) -> bool {
            self.judged.borrow_mut().push((ticks, input, wall));
            self.slow.is_none_or(|n| ticks < n)
        }
    }

    /// Histories of grains that hold indices `oldest..=head`, but for a
    /// read of `fails.0`, which fails with `fails.1`, in flows of digest
    /// `digest`. Input 0's grain is its index.
    struct Ring {
        oldest: u64,
        head: Arc<AtomicU64>,
        fails: Option<(u64, Failure)>,
        digest: Option<u64>,
        /// From when on a grain read is bad.
        gone: u64,
        reads: Vec<(usize, Range<u64>)>,
        got: Got,
        scratch: Scratch,
        /// The changes taken, each with the reads made before it.
        changes: Vec<(usize, Change)>,
        members: Arc<Families>,
    }

    fn ring(oldest: u64, head: u64) -> Ring {
        Ring {
            oldest,
            head: Arc::new(AtomicU64::new(head)),
            fails: None,
            digest: Some(1),
            gone: u64::MAX,
            reads: Vec::new(),
            got: Got(None, InputState::Live),
            scratch: Scratch,
            changes: Vec::new(),
            members: Arc::new(Families {
                inputs: [("ins".into(), vec!["in".into()])].into(),
                outputs: Default::default(),
            }),
        }
    }

    /// Input 0's grain and state.
    struct Got(Option<[u8; 8]>, InputState);

    impl Inputs for Got {
        fn grain(&self, _: &str) -> Read<&[u8]> {
            match &self.0 {
                Some(bytes) if self.1 == InputState::Live => Read::Ready(bytes),
                _ => Read::Missing,
            }
        }

        fn samples(&self, _: &str) -> Read<&dyn Samples> {
            Read::Missing
        }

        fn events(&self, _: &str) -> Read<Envelope<'_>> {
            Read::Missing
        }

        fn state(&self, _: &str) -> InputState {
            self.1
        }

        fn source(&self, _: &str) -> Option<Source<'_>> {
            None
        }
    }

    struct Scratch;

    impl Outputs for Scratch {
        fn grain(&mut self, _: &str) -> &mut [u8] {
            &mut []
        }

        fn samples(&mut self, _: &str) -> &mut dyn SamplesMut {
            unimplemented!("no audio output")
        }

        fn events(&mut self, _: &str) -> EnvelopeWriter<'_> {
            unimplemented!("no event output")
        }

        fn grains<'s>(&'s mut self, _: &[&str], _: &mut [&'s mut [u8]]) {}
    }

    impl History for Ring {
        fn read(&mut self, input: usize, range: Range<u64>) -> Result<(), Failure> {
            self.reads.push((input, range.clone()));
            let index = range.start;
            let read = match self.fails {
                Some((at, failure)) if at == index => Err(failure),
                _ if index < self.oldest => Err(Failure::TooLate),
                _ if index > self.head.load(Ordering::SeqCst) => Err(Failure::TooEarly),
                _ => Ok(()),
            };
            if input == 0 {
                self.got.0 = read.ok().map(|()| index.to_le_bytes());
            }
            read
        }

        fn rate(&mut self, _: usize) -> Rate {
            Rate::new(50, 1).unwrap()
        }

        fn outlived(&self, _: &impl IndexMath, now: u64) -> bool {
            now >= self.gone
        }

        fn digest(&self, _: usize) -> Option<u64> {
            self.digest
        }

        fn views(&mut self) -> (&dyn Inputs, &mut dyn Outputs) {
            (&self.got, &mut self.scratch)
        }

        fn members(&self) -> Arc<Families> {
            self.members.clone()
        }

        fn change(&mut self, change: Change) {
            if change.input == 0 {
                self.got.1 = change.state;
                if change.state != InputState::Live {
                    self.got.0 = None;
                }
            }
            self.changes.push((self.reads.len(), change));
        }
    }

    /// A tick and the grain of input 0 it read, through the member that
    /// names it.
    type Seen = (u64, Option<u64>);

    fn seen(t: &mut Tick<'_>) -> Seen {
        let k = t.index();
        let got = match t.split().0.get(INS.at(0)) {
            Read::Ready(bytes) => Some(u64::from_le_bytes(bytes.try_into().unwrap())),
            _ => None,
        };
        (k, got)
    }

    /// Runs an attempt from tick `first` on this thread, under the
    /// denormal mode, and returns how it ended and the ticks `process` ran.
    fn replay(
        inputs: &[InputSpec],
        log: Script,
        history: Ring,
        first: u64,
        clock: &Clocked,
    ) -> (End<u64>, Vec<Seen>, Script, Ring) {
        fpenv::set();
        let s = schedule();
        let mut a = Attempt {
            schedule: &s,
            inputs,
            log,
            history,
            started: 0,
            armed: None,
        };
        let (mut giver, _taker) = slot();
        let mut ran = Vec::new();
        let core = Offer {
            at: first,
            state: Box::new(()),
        };
        let process = |_: &mut (), t: &mut Tick<'_>, _: &u64| {
            ran.push(seen(t));
            Outcome::Write
        };
        let end = run(
            &mut a,
            core,
            process,
            |_| {},
            &mut giver,
            clock,
            &AtomicBool::new(false),
        );
        (end, ran, a.log, a.history)
    }

    fn fails(at: u64) -> Script {
        Script {
            fails: Some(at),
            ..Script::default()
        }
    }

    // Before the first replayed tick k0 + 1, its reads are checked: input
    // index k0 + 1 - d at content offset d. One aged out of the history
    // ends the attempt as replay_too_slow before the copy advances or
    // `process` runs.
    #[test]
    fn the_first_ticks_reads_are_checked_before_anything_runs() {
        let inputs = [input(3), input(0)];
        let clock = clocked(due(100), true);
        let (end, ran, log, history) = replay(&inputs, fails(13), ring(9, 100), 11, &clock);
        assert_eq!(end, End::TooSlow);
        assert_eq!(history.reads, [(0, 8..9)]);
        assert!(log.advanced.is_empty());
        assert!(ran.is_empty());

        let (end, ran, log, history) = replay(&inputs, fails(13), ring(8, 100), 11, &clock);
        assert_eq!(end, End::Failed(13));
        assert_eq!(history.reads[..2], [(0, 8..9), (1, 11..12)]);
        assert_eq!(log.advanced, [11, 12, 13]);
        assert_eq!(ran, [(11, Some(8)), (12, Some(9))]);
    }

    // A replayed tick names the instance's members as the tick thread's
    // does: without them, the member that names input 0 reads nothing.
    #[test]
    fn a_replayed_tick_reaches_the_instances_members() {
        let inputs = [input(0)];
        let clock = clocked(due(100), true);
        let (_, ran, ..) = replay(&inputs, fails(13), ring(0, 100), 11, &clock);
        assert_eq!(ran, [(11, Some(11)), (12, Some(12))]);
        let mut history = ring(0, 100);
        history.members = Arc::default();
        let (_, ran, ..) = replay(&inputs, fails(13), history, 11, &clock);
        assert_eq!(ran, [(11, None), (12, None)]);
    }

    // A grain good when it was read and bad once `process` returned leaves
    // a state the set does not hold: the attempt ends before the next tick.
    #[test]
    fn a_grain_gone_while_it_is_used_is_replay_too_slow() {
        let clock = clocked(due(100), true);
        let mut history = ring(0, 100);
        history.gone = due(100);
        let (end, ran, ..) = replay(&[input(0)], fails(16), history, 11, &clock);
        assert_eq!((end, ran), (End::TooSlow, vec![(11, Some(11))]));
    }

    // A read whose index aged out of the ring, or whose slot holds a later
    // index, ends the attempt as replay_too_slow. A slot holding an
    // earlier index is a failed read like any other: the fill stands in.
    #[test]
    fn a_read_gone_from_the_history_is_replay_too_slow() {
        let inputs = [input(0)];
        let clock = clocked(due(100), true);
        let gone = [Failure::TooLate, Failure::Stale { found: 14 + 64 }];
        for failure in gone {
            let mut history = ring(0, 100);
            history.fails = Some((14, failure));
            let (end, ran, ..) = replay(&inputs, fails(16), history, 11, &clock);
            assert_eq!(end, End::TooSlow, "{failure:?}");
            assert_eq!(ran, [(11, Some(11)), (12, Some(12)), (13, Some(13))]);
        }
        let mut history = ring(0, 100);
        history.fails = Some((14, Failure::Stale { found: 13 }));
        let (end, ran, ..) = replay(&inputs, fails(16), history, 11, &clock);
        assert_eq!(end, End::Failed(16));
        assert_eq!(ran[3], (14, None));
        assert_eq!(ran.len(), 5);
    }

    // An index not in the ring yet is waited for until its tick is due,
    // as on the tick thread, and then the fill stands in.
    #[test]
    fn a_read_not_there_yet_waits_until_the_tick_is_due() {
        let clock = clocked(due(11), true);
        let (end, ran, ..) = replay(&[input(0)], fails(13), ring(0, 11), 11, &clock);
        assert_eq!(end, End::Failed(13));
        assert_eq!(ran, [(11, Some(11)), (12, None)]);
        let now = clock.now();
        assert!(due(12) <= now && now < due(12) + POLL_NS, "{now}");
    }

    // A copy that cannot take a tick yet is asked again, and the tick runs
    // once it advanced; a copy that fails ends the attempt.
    #[test]
    fn the_replay_waits_for_its_copy_and_ends_with_its_failure() {
        let log = Script {
            waits: vec![12, 12],
            ..fails(13)
        };
        let clock = clocked(due(100), true);
        let (end, ran, log, _) = replay(&[input(0)], log, ring(0, 100), 11, &clock);
        assert_eq!(end, End::Failed(13));
        assert_eq!(log.advanced, [11, 12, 12, 12, 13]);
        assert_eq!(ran, [(11, Some(11)), (12, Some(12))]);
    }

    // A tick the commands halt is not processed on the tick thread, so the
    // replay reads its inputs and keeps pace through it but does not run
    // `process`: the state it hands on is the set's.
    #[test]
    fn a_tick_the_commands_halt_is_not_processed() {
        let log = Script {
            halts: vec![12, 13],
            ..fails(15)
        };
        let clock = clocked(due(100), true);
        let (end, ran, log, _) = replay(&[input(0)], log, ring(0, 100), 11, &clock);
        assert_eq!(end, End::Failed(15));
        assert_eq!(log.advanced, [11, 12, 13, 14, 15]);
        assert_eq!(ran, [(11, Some(11)), (14, Some(14))]);
        assert_eq!(log.judged.borrow().len(), 4);
    }

    /// TAI ns, which a sleep moves on by the time slept before it runs
    /// `sleep`, and which panics past 1000 sleeps, so an attempt that never
    /// ends fails its test.
    struct Driven<F> {
        now: AtomicU64,
        sleeps: AtomicU64,
        sleep: F,
    }

    fn driven<F: Fn() + Sync>(now: u64, sleep: F) -> Driven<F> {
        Driven {
            now: AtomicU64::new(now),
            sleeps: AtomicU64::new(0),
            sleep,
        }
    }

    impl<F: Fn() + Sync> Clock for Driven<F> {
        fn now(&self) -> u64 {
            self.now.load(Ordering::SeqCst)
        }

        fn sleep(&self, ns: u64) {
            assert!(
                self.sleeps.fetch_add(1, Ordering::SeqCst) < 1000,
                "never ends"
            );
            self.now.fetch_add(ns, Ordering::SeqCst);
            (self.sleep)();
        }
    }

    // A stop while an offer is out ends the attempt with the offer's tick,
    // and the tick thread still takes the offer there; a stop with none
    // out ends it with none, and offers nothing.
    #[test]
    fn a_stop_leaves_the_offer_out_for_the_tick_thread() {
        fpenv::set();
        let s = schedule();
        let stop = AtomicBool::new(false);
        let clock = driven(due(100), || stop.store(true, Ordering::Release));
        let inputs = [input(0)];
        let mut a = Attempt {
            schedule: &s,
            inputs: &inputs,
            log: Script::default(),
            history: ring(0, 100),
            started: 0,
            armed: None,
        };
        let (mut giver, mut taker) = slot();
        let mut live = Box::new(0u64);
        assert!(!taker.take(10, &mut live));
        let process = |_: &mut u64, _: &mut Tick<'_>, _: &u64| Outcome::Write;
        let core = Offer {
            at: 11,
            state: Box::new(11),
        };
        let end = run(&mut a, core, process, |_| {}, &mut giver, &clock, &stop);
        assert_eq!(end, End::Stopped { out: Some(11) });
        assert!(a.log.advanced.is_empty());
        assert!(giver.answer().is_none());
        assert!(taker.take(11, &mut live));
        assert_eq!(*live, 11);
        assert!(matches!(giver.answer(), Some(Answer::Taken(old)) if *old == 0));
        let core = Offer {
            at: 12,
            state: Box::new(12),
        };
        let end = run(&mut a, core, process, |_| {}, &mut giver, &clock, &stop);
        assert_eq!(end, End::Stopped { out: None });
        assert!(!taker.take(12, &mut live), "nothing offered");
    }

    // A reset plan closed the hand-off: the replay ends at once and
    // replays nothing, since no state it offered would be taken.
    #[test]
    fn a_closed_hand_off_ends_the_replay() {
        fpenv::set();
        let s = schedule();
        let stop = AtomicBool::new(false);
        let clock = driven(due(100), || stop.store(true, Ordering::Release));
        let inputs = [input(0)];
        let mut a = Attempt {
            schedule: &s,
            inputs: &inputs,
            log: Script::default(),
            history: ring(0, 100),
            started: 0,
            armed: None,
        };
        let (mut giver, mut taker) = slot();
        let mut live = Box::new(0u64);
        assert!(!taker.take(10, &mut live));
        taker.close();
        let process = |_: &mut u64, _: &mut Tick<'_>, _: &u64| Outcome::Write;
        let core = Offer {
            at: 11,
            state: Box::new(11),
        };
        let end = run(&mut a, core, process, |_| {}, &mut giver, &clock, &stop);
        assert_eq!(end, End::Stopped { out: None });
        assert!(a.log.advanced.is_empty());
        assert!(giver.answer().is_none());
    }

    // The tick thread passes the offer for tick 11, asking for 12 while
    // it is out: the state comes back, the replay runs 11 and 12 on it
    // and offers 13, which the tick thread takes.
    #[test]
    fn an_offer_the_tick_thread_passed_comes_back_and_the_replay_goes_on() {
        fpenv::set();
        let s = schedule();
        let (mut giver, taker) = slot();
        let taker = std::sync::Mutex::new((taker, Box::new(Vec::new()), 11));
        assert!(!taker.lock().unwrap().0.take(10, &mut Box::new(Vec::new())));
        let handed = AtomicU64::new(0);
        let clock = driven(due(100), || {
            let (taker, live, k) = &mut *taker.lock().unwrap();
            *k += 1;
            if taker.take(*k, live) {
                handed.store(*k, Ordering::SeqCst);
            }
        });
        let inputs = [input(0)];
        let mut a = Attempt {
            schedule: &s,
            inputs: &inputs,
            log: Script::default(),
            history: ring(0, 100),
            started: 0,
            armed: None,
        };
        let core = Offer {
            at: 11,
            state: Box::new(Vec::new()),
        };
        let process = |state: &mut Vec<Seen>, t: &mut Tick<'_>, _: &u64| {
            state.push(seen(t));
            Outcome::Write
        };
        let stop = AtomicBool::new(false);
        let end = run(&mut a, core, process, |_| {}, &mut giver, &clock, &stop);
        assert_eq!(end, End::Handed { at: 13 });
        assert_eq!(handed.load(Ordering::SeqCst), 13);
        assert_eq!(a.log.advanced, [11, 12]);
        let live = &taker.lock().unwrap().1;
        assert_eq!(**live, [(11, Some(11)), (12, Some(12))]);
    }

    // After every tick the copy judges the replay by the ticks run, the
    // input time they hold and the wall time since the replay started,
    // the instant the caller read when it took the lag, 2 ms before the
    // replay thread reached its first tick.
    #[test]
    fn the_copy_judges_the_pace_after_every_tick() {
        fpenv::set();
        let s = schedule();
        let clock = clocked(due(100), true);
        let log = Script {
            slow: Some(3),
            ..fails(20)
        };
        let inputs = [input(0)];
        let mut a = Attempt {
            schedule: &s,
            inputs: &inputs,
            log,
            history: ring(0, 100),
            started: clock.now() - 2 * MS,
            armed: None,
        };
        let (mut giver, _taker) = slot();
        let core = Offer {
            at: 11,
            state: Box::new(()),
        };
        let process = |_: &mut (), _: &mut Tick<'_>, _: &u64| {
            clock.now.fetch_add(5 * MS, Ordering::SeqCst);
            Outcome::Write
        };
        let stop = AtomicBool::new(false);
        let end = run(&mut a, core, process, |_| {}, &mut giver, &clock, &stop);
        assert_eq!(end, End::TooSlow);
        let judged = a.log.judged.into_inner();
        assert_eq!(
            judged,
            [
                (1, TICK, 7 * MS),
                (2, 2 * TICK, 12 * MS),
                (3, 3 * TICK, 17 * MS)
            ]
        );
    }

    // A tick run without the denormal mode, or one `process` left
    // changed, would hand over a state the other replicas do not hold.
    #[test]
    fn a_tick_without_the_denormal_mode_ends_the_attempt() {
        fpenv::set();
        let s = schedule();
        let clock = clocked(due(100), true);
        let inputs = [input(0)];
        let mut a = Attempt {
            schedule: &s,
            inputs: &inputs,
            log: fails(20),
            history: ring(0, 100),
            started: 0,
            armed: None,
        };
        let stop = AtomicBool::new(false);
        let (mut giver, _taker) = slot();
        let core = |at| Offer {
            at,
            state: Box::new(()),
        };
        let clears = |_: &mut (), t: &mut Tick<'_>, _: &u64| {
            if t.index() == 12 {
                fpenv::clear();
            }
            Outcome::Write
        };
        let end = run(&mut a, core(11), clears, |_| {}, &mut giver, &clock, &stop);
        assert_eq!(end, End::Fpenv { tick: 12 });
        let keeps = |_: &mut (), _: &mut Tick<'_>, _: &u64| Outcome::Write;
        let end = run(&mut a, core(13), keeps, |_| {}, &mut giver, &clock, &stop);
        assert_eq!(end, End::Fpenv { tick: 13 });
    }

    // A panic in `process` on the replay thread fails the attempt at that
    // tick: the set may not share the fault, so the copy does not go on
    // with the state the panic left, and the next attempt starts past it.
    #[test]
    fn a_panic_in_a_replayed_process_fails_the_attempt() {
        fpenv::set();
        let s = schedule();
        let clock = clocked(due(100), true);
        let inputs = [input(0)];
        let mut a = Attempt {
            schedule: &s,
            inputs: &inputs,
            log: fails(17),
            history: ring(0, 100),
            started: 0,
            armed: None,
        };
        let (mut giver, _taker) = slot();
        let core = Offer {
            at: 11,
            state: Box::new(0u64),
        };
        let mut seen = Vec::new();
        let counts = |n: &mut u64, t: &mut Tick<'_>, _: &u64| {
            *n += 1;
            seen.push(t.index());
            assert_ne!(t.index(), 13, "process faults at 13");
            Outcome::Write
        };
        let stop = AtomicBool::new(false);
        let end = run(&mut a, core, counts, |_| {}, &mut giver, &clock, &stop);
        let at = s.times(13).unwrap().start;
        assert_eq!(end, End::Fault { at });
        assert_eq!(seen, [11, 12, 13]);
        assert_eq!(a.log.ran, [11, 12]);
    }

    // The replay runs off the tick thread, which takes the state after the
    // tick before its own. The tick thread asks for tick 20, then passes
    // 21 as one that asked just before an offer for 21 arrived, so that
    // offer comes back and the replay goes on from it.
    #[test]
    fn the_tick_thread_takes_the_state_after_the_tick_before_its_own() {
        let s = schedule();
        let clock = clocked(due(20), false);
        let history = ring(0, 20);
        let head = history.head.clone();
        let (mut giver, mut taker) = slot();
        let mut live = Box::new(Vec::new());
        assert!(!taker.take(20, &mut live));
        let stop = AtomicBool::new(false);
        let inputs = [input(0)];
        let (end, handed) = thread::scope(|scope| {
            let replay = scope.spawn(|| {
                fpenv::set();
                let mut a = Attempt {
                    schedule: &s,
                    inputs: &inputs,
                    log: Script::default(),
                    history,
                    started: 0,
                    armed: None,
                };
                let core = Offer {
                    at: 11,
                    state: Box::new(Vec::new()),
                };
                let process = |state: &mut Vec<Seen>, t: &mut Tick<'_>, _: &u64| {
                    state.push(seen(t));
                    Outcome::Write
                };
                run(&mut a, core, process, |_| {}, &mut giver, &clock, &stop)
            });
            thread::sleep(Duration::from_millis(20));
            let mut k = 21;
            let handed = loop {
                k += 1;
                head.store(k, Ordering::SeqCst);
                clock.now.store(due(k), Ordering::SeqCst);
                if taker.take(k, &mut live) {
                    break Some(k);
                }
                if k > 5000 {
                    stop.store(true, Ordering::Release);
                    break None;
                }
                thread::sleep(Duration::from_millis(1));
            };
            (replay.join().unwrap(), handed)
        });
        let at = handed.expect("handed over");
        assert_eq!(end, End::Handed { at });
        assert!(at > 21);
        let replayed: Vec<Seen> = (11..at).map(|t| (t, Some(t))).collect();
        assert_eq!(*live, replayed);
    }

    // The copy hands the history each input's committed state as the
    // tick thread takes it: the core's before the first tick's reads, and
    // each tick's before its reads. Input 1, which the set refused before
    // the core, is never read, so its index 8, aged out of the ring, does
    // not end the attempt; input 0 is not read while refused, and
    // `process` sees its state.
    #[test]
    fn the_replay_hands_over_the_committed_input_states() {
        let change = |from, input, state, flow| Change {
            from,
            input,
            state,
            flow,
            route: None,
        };
        let absent = InputState::Absent;
        let live = InputState::Live;
        let changes = vec![
            change(11, 1, absent, None),
            change(12, 0, absent, None),
            change(13, 0, live, None),
            change(
                15,
                0,
                live,
                Some(Flow::Judged {
                    digest: 1,
                    rate: None,
                    frame: None,
                    fill: vec![],
                }),
            ),
        ];
        let log = Script {
            changes,
            ..fails(16)
        };
        fpenv::set();
        let s = schedule();
        let inputs = [input(0), input(3)];
        let mut a = Attempt {
            schedule: &s,
            inputs: &inputs,
            log,
            history: ring(9, 100),
            started: 0,
            armed: None,
        };
        let clock = clocked(due(100), true);
        let (mut giver, _taker) = slot();
        let mut ran = Vec::new();
        let process = |_: &mut (), t: &mut Tick<'_>, _: &u64| {
            let state = t.split().0.input_state(IN);
            ran.push((seen(t), state));
            Outcome::Write
        };
        let core = Offer {
            at: 11,
            state: Box::new(()),
        };
        let stop = AtomicBool::new(false);
        let end = run(&mut a, core, process, |_| {}, &mut giver, &clock, &stop);
        assert_eq!(end, End::Failed(16));
        assert_eq!(
            ran,
            [
                ((11, Some(11)), live),
                ((12, None), absent),
                ((13, Some(13)), live),
                ((14, Some(14)), live),
                ((15, Some(15)), live),
            ]
        );
        let reads: Vec<_> = a.history.reads.iter().map(|(i, r)| (*i, r.start)).collect();
        assert_eq!(reads, [(0, 11), (0, 11), (0, 13), (0, 14), (0, 15)]);
        let taken: Vec<_> = a
            .history
            .changes
            .iter()
            .map(|(n, c)| (*n, c.from))
            .collect();
        assert_eq!(taken, [(0, 11), (2, 12), (2, 13), (4, 15)]);
    }

    // The tick thread fails apart on every read of an input whose
    // committed flow this replica cannot judge, where the set's other
    // replicas read the committed flow. The replay ends the attempt at the
    // first tick under it, whatever the input's state, before `process`
    // runs that tick on the input's fill.
    #[test]
    fn an_input_this_replica_cannot_judge_ends_the_attempt() {
        for state in [InputState::Live, InputState::Absent] {
            let unjudged = Change {
                from: 13,
                input: 1,
                state,
                flow: Some(Flow::Unjudged),
                route: None,
            };
            let log = Script {
                changes: vec![unjudged],
                ..fails(15)
            };
            let clock = clocked(due(100), true);
            let (end, ran, log, _) = replay(&[input(0), input(0)], log, ring(0, 100), 11, &clock);
            assert_eq!(end, End::Apart { tick: 13, input: 1 }, "{state:?}");
            assert_eq!(ran, [(11, Some(11)), (12, Some(12))]);
            assert_eq!(log.advanced, [11, 12, 13]);
        }
    }

    // The tick thread fails apart on a read of a flow of another digest
    // than the committed one, of a live input or a repeat of one in any
    // state. The replay ends the attempt at the first tick under that
    // flow, before `process` runs it and without reading the input. A
    // flow of the committed digest, no flow read, and a flow of another
    // digest whose input is not read and does not repeat run on.
    #[test]
    fn a_history_flow_of_another_digest_ends_the_attempt() {
        let attempt = |digest, state, fill| {
            let committed = Change {
                from: 13,
                input: 0,
                state,
                flow: Some(Flow::Judged {
                    digest: 8,
                    rate: None,
                    frame: None,
                    fill: vec![],
                }),
                route: None,
            };
            let log = Script {
                changes: vec![committed],
                ..fails(15)
            };
            let mut history = ring(0, 100);
            history.digest = digest;
            let inputs = [InputSpec { fill, ..input(0) }];
            let clock = clocked(due(100), true);
            let (end, ran, _, history) = replay(&inputs, log, history, 11, &clock);
            (end, ran.len(), history.reads.len())
        };
        let (live, absent) = (InputState::Live, InputState::Absent);
        let apart = End::Apart { tick: 13, input: 0 };
        assert_eq!(attempt(Some(7), live, Fill::Empty), (apart, 2, 3));
        let apart = End::Apart { tick: 13, input: 0 };
        assert_eq!(attempt(Some(7), absent, Fill::Repeat), (apart, 2, 3));
        assert_eq!(attempt(Some(8), live, Fill::Empty), (End::Failed(15), 4, 5));
        assert_eq!(attempt(None, live, Fill::Empty), (End::Failed(15), 4, 5));
        assert_eq!(
            attempt(Some(7), absent, Fill::Empty),
            (End::Failed(15), 4, 3)
        );
    }

    #[test]
    fn only_an_index_gone_or_overwritten_by_a_later_one_is_aged() {
        assert!(aged(Failure::TooLate, 5));
        assert!(aged(Failure::Stale { found: 6 }, 5));
        assert!(!aged(Failure::Stale { found: 4 }, 5));
        assert!(!aged(Failure::TooEarly, 5));
        assert!(!aged(Failure::Late, 5));
    }

    /// Set in the child runs of the crash test: the directory of its fault
    /// record, and the tick its restart's core is past.
    const CHILD: &str = "MFDK_REPLAY_CHILD";
    const PAST: &str = "MFDK_REPLAY_PAST";
    /// The command the copy applied last before tick 13, and the one 13
    /// applies.
    const LAST: Id = [1; 16];
    const APPLIES: Id = [2; 16];

    /// Replays ticks 11 to 14 with the thread's slot of the record in the
    /// child's directory, from a core at tick 11 or past the tick `PAST`
    /// names; `process` aborts at tick 13.
    fn crash(dir: &str) {
        let (record, _) = crate::fault::Record::open(&std::path::Path::new(dir).join("fault"))
            .expect("the record opens");
        let record: &'static crate::fault::Record = Box::leak(Box::new(record));
        crate::fault::install(record).expect("the handler installs");
        let mut armed = record.arm().expect("a slot");
        armed.replaying();
        fpenv::set();
        let s = schedule();
        let inputs = [input(0)];
        let past = std::env::var(PAST).ok().map(|k| k.parse::<u64>().unwrap());
        let log = Script {
            last: Some(LAST),
            ids: vec![APPLIES],
            ..fails(15)
        };
        let mut a = Attempt {
            schedule: &s,
            inputs: &inputs,
            log,
            history: ring(0, 100),
            started: 0,
            armed: Some(&mut armed),
        };
        let (mut giver, _taker) = slot();
        let core = Offer {
            at: past.map_or(11, |k| k + 1),
            state: Box::new(()),
        };
        let at = s.times(13).unwrap().start;
        let process = |_: &mut (), t: &mut Tick<'_>, _: &u64| {
            if t.time() == at {
                std::process::abort();
            }
            Outcome::Write
        };
        let clock = clocked(due(100), true);
        let stop = AtomicBool::new(false);
        let end = run(&mut a, core, process, |_| {}, &mut giver, &clock, &stop);
        assert_eq!(end, End::Failed(15));
    }

    // The replay thread enters each `process` call in the fault record, so
    // a fatal signal in one is recorded with its tick and the commands the
    // copy applied before and in it, flagged a replay's. The record halts
    // nothing ([`crate::fault::Recorded::halts`]): the next attempt starts
    // from a core past its tick, so the replay does not die of it again.
    #[test]
    fn a_crash_in_a_replayed_process_is_recorded_and_the_next_attempt_starts_past_it() {
        use std::os::unix::process::ExitStatusExt;
        if let Ok(dir) = std::env::var(CHILD) {
            return crash(&dir);
        }
        let name = "replay::tests::a_crash_in_a_replayed_process_is_recorded_and_the_next_attempt_starts_past_it";
        let dir = tempfile::tempdir().unwrap();
        let child = |past: Option<u64>| {
            let mut c = std::process::Command::new(std::env::current_exe().unwrap());
            c.args(["--exact", name, "--nocapture"])
                .env(CHILD, dir.path());
            if let Some(k) = past {
                c.env(PAST, k.to_string());
            }
            c.output().unwrap()
        };
        let out = child(None);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.signal(), Some(libc::SIGABRT), "{stderr}");
        let (_, recorded) = crate::fault::Record::open(&dir.path().join("fault")).unwrap();
        let recorded = recorded.expect("the crash is recorded");
        let call = recorded.call.as_ref().expect("the record names the call");
        let at = schedule().times(13).unwrap().start;
        assert_eq!((call.stage, call.tick), (Stage::Process, at));
        assert_eq!((call.last, &call.applied[..]), (Some(LAST), &[APPLIES][..]));
        assert!(call.replay);
        assert_eq!(recorded.halts(Some(LAST)), None);
        let k = (11..15).find(|&k| schedule().times(k).unwrap().start == call.tick);
        let out = child(k);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "the restart runs on: {stderr}");
    }
}
