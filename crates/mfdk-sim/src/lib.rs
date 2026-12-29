//! A deterministic simulation of the contact fence and the apply deadline.
//!
//! Voters run the real [`Contact`] core of `mfdk-replica`, its command
//! timeline ([`Commands`]) and, on the leader, its decisions
//! ([`Leader::decide`]). Everything else is a model driven by one seeded
//! generator on a stepped clock: each voter's TAI clock is true time plus
//! a fixed offset, reports and log messages cross with random delays, and
//! parts of a voter stall. Voter 0 leads the log: it stamps commands at or
//! above a floor that only grows, a majority's store commits them, and
//! followers learn the commit with the next append. A case can script one
//! leader change: the new leader's term opens with an entry without an
//! apply point, and a follower whose log differs drops its entries from
//! there. A leader that is a witness decides nothing.
//!
//! As the runtime's reducer, each engine voter reads a tick's content `w +
//! 2g` before its start: the commands its own log committed by then and
//! does not hold unresolved. A decision that contradicts what it read
//! diverges it. It then withholds until it installs a snapshot, which a
//! case can give it from an engine that is not diverged. The leader names a
//! baseline once every engine is withdrawn or diverged. Each entry records
//! E, the leader's own estimate.
//!
//! Each engine voter decides every tick of one output with the real
//! [`withhold::step`]: it commits a fenced tick that nothing degraded,
//! holds one that an unresolved entry degrades, and commits that one
//! through only on the other voters' statuses. A voter whose clock is not
//! within g withholds, by the contact core's own clock verification, as its
//! reports say. Two clocks each within g of a third are the farthest apart
//! that commit, nearly 2g. A case can cut the reports of one link.
//!
//! A case can have one voter install an engine's snapshot, the leader's
//! where it is one: it takes the state, the commands applied and those
//! still pending, and its contact core settles every entry the snapshot
//! covers. It decides no tick while it installs, then resumes in shadow at
//! that engine's next tick, and withholds each one before the boundary the
//! state it took was reduced through. Every engine hashes its state at each tick as
//! a whole unit, so the installed voter ends shadow on the first unit
//! equal to the committers'.
//!
//! A case can make the component class 3: each engine also folds every
//! tick's state, and the grain it read, into a signal state, which its
//! units and content hash, and which no snapshot holds. The installing
//! voter then takes a core from
//! the donor its contact core names and hands off once a modelled replay
//! caught up, judged at the case's speed under the real join budget. A
//! case can give the joiner's own snapshots a steady period: one that
//! comes due ends the attempt holding the purges, and the model takes it
//! at once. After a replay judged too slow or a snapshot that came due,
//! the voter seeds again when the real `Attempts` say. The model folds the
//! joiner's own states of the ticks since, which equal the donor's because
//! the install restored the product state. It does not run `Replay`: the
//! seed, the apply order, the waits and the purge hold are tested in
//! `mfdk-replica`. A case can have voters depart: each runs the real
//! [`Drain`] from its departure on, and the leader stamps a `Departure`
//! for each one the real departure gate ([`Contact::grant`]) passes, which
//! the voter writes until; a voter that leaves sends, folds and decides
//! nothing from then on. A departing leader hands over by the real
//! [`Silence`]: once an engine voter that does not depart caught up with
//! its log, the model elects the first such one after an election timeout
//! drawn from 300 to 600 ms, and the old leader appends nothing meanwhile;
//! heartbeats back on before then cancel that election. A case can replace
//! each voter that left: after a delay a new incarnation with a fresh id
//! installs the leader's snapshot as above, and the model swaps it into
//! the configuration at every voter at once. A case can give the function
//! an input whose grains it folds into its state, with reads that fail on
//! some voters: such a tick is degraded, and its voter computes other
//! content from then on. The leader then names baselines from the start
//! and judges units, an audio output's units are pages, and an engine can
//! stop for good; another is elected where it led. The run reports every
//! tick two voters committed with different content.
//! A case can stop the input for a while: from then on each engine repeats
//! the last grain it holds as the tick's content, a voter that installs
//! holds none, and the tick's digest is that of the grain, as a lane's is.
//! The engines rank by their number, as under a naming learned in time,
//! and record only the units they commit. No case has both such an outage
//! and an input folded into the state.
//!
//! A case can roll every engine slot to another compatibility key, in a
//! StatefulSet's order. The key enters every tick's content. The leader
//! then names baselines, judges units and grants departures with the real
//! [`Leader`], as an engine does each turn, and reads the revision the roll
//! moves the set to as an engine does. A voter reports ready by the
//! engines' rule, on a tick it committed or withheld for its key alone. A
//! case can send the roll to another key, evict or stop the first
//! replacement, take the API away and silence the leader, each at any time,
//! and roll to a revision that keeps the key. A diverged voter of a roll
//! asks for its resync, leaves as the leader grants it and joins again on
//! the leader's snapshot, and one that leads hands over first.

use std::collections::BTreeMap;

use mfdk_replica::baseline::{PAGE, Splice};
use mfdk_replica::contact::{Contact, Held, PERIOD, Tick, Timing};
use mfdk_replica::depart::{
    self, CLASSIFY_BUDGET, Class, Departure, Drain, Seen, Set, Silence, Step,
};
use mfdk_replica::entry::{
    Body, CANCEL, CommandId, Entry as Logged, Envelope, Late, Receipt, Stamp, When,
};
use mfdk_replica::join::{Attempts, Budget, CoreRequest, Failed, Pace, Retry};
use mfdk_replica::leader::Leader;
use mfdk_replica::report::{Config, Report, Role, UnitRecord, Versions};
use mfdk_replica::stamp::Lead;
use mfdk_replica::state::State;
use mfdk_replica::store::Change;
use mfdk_replica::timeline::{Commands, Reduced};
use mfdk_replica::withhold::{self, Computed, Decision};
use mfdk_replica::{Member, NodeId};
use mfdk_time::{Harness, IndexMath, Rate, WINDOW_NS};
use openraft::{CommittedLeaderId, EntryPayload, LogId, Membership};

pub const MS: u64 = 1_000_000;
const STEP: u64 = 100_000;
/// True time starts here, so no clock offset reaches below zero.
const ORIGIN: u64 = 10_000 * MS;
/// How often a replica's leader names a baseline and judges units.
const TURN: u64 = 100 * MS;

/// splitmix64.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }

    pub fn draw(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `lo..=hi`.
    pub fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.draw() % (hi - lo + 1)
    }
}

/// A part of a voter that can stall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// Sends and folds no reports.
    Contact,
    /// Takes and acknowledges no appends; as leader, stamps and sends
    /// nothing.
    Control,
    /// Hands no commit to the contact core.
    Commit,
    /// Reads no tick.
    Read,
    /// Decides no tick.
    Decide,
    /// Decides no tick and reports none processed, as an engine that starts.
    Start,
    /// Decides no tick and reports that it replays its log.
    Replay,
    /// All of the above, and decides no tick.
    Process,
    /// Its clock steps before each report, so it is not verified.
    Clock,
}

#[derive(Clone, Copy, Debug)]
pub struct Stall {
    pub voter: usize,
    pub part: Part,
    /// From this true time, ms after the start, for `len` ns.
    pub at_ms: u64,
    pub len: u64,
}

/// The reports `from` sends `to` are lost from this true time, ms after
/// the start, for `len` ns.
#[derive(Clone, Copy, Debug)]
pub struct Cut {
    pub from: usize,
    pub to: usize,
    pub at_ms: u64,
    pub len: u64,
}

/// A leader change: from this true time, ms after the start, `voters`
/// take a new term, which the first of them leads. They are a majority of
/// the configuration. While one of them has a log ahead of the first one's,
/// it would refuse its vote, and the election waits.
#[derive(Clone, Debug)]
pub struct Elect {
    pub at_ms: u64,
    pub voters: Vec<usize>,
}

/// From this true time, ms after the start, `voter` installs the leader's
/// snapshot, and decides no tick for `len` ns.
#[derive(Clone, Copy, Debug)]
pub struct Install {
    pub voter: usize,
    pub at_ms: u64,
    pub len: u64,
    /// The engine whose snapshot it takes, the leader's without.
    pub donor: Option<usize>,
}

/// The component is class 3, and how the installing voter's join runs.
#[derive(Clone, Copy, Debug)]
pub struct Class3 {
    /// The joiner takes a core and replays; without, it keeps the signal
    /// state it restarts with.
    pub core: bool,
    /// From the core request to the first replayed tick, in ns.
    pub prepared: u64,
    /// Ticks replayed per tick period, as a fraction.
    pub speed: (u64, u64),
    /// How long an input index stays readable, in ns.
    pub history: u64,
    /// The period of the joiner's own snapshots in true time, in ns, from
    /// the start of the run; `None` for none.
    pub snapshots: Option<u64>,
}

/// From this true time, ms after the start, `voter` departs as `class`.
#[derive(Clone, Copy, Debug)]
pub struct Depart {
    pub voter: usize,
    pub at_ms: u64,
    pub class: Class,
}

/// The input has no grain for the ticks `from..until`. Its last grain,
/// `from - 1`, reached only the voters of `reached`; the others hold the
/// one before.
#[derive(Clone, Debug)]
pub struct Outage {
    pub from: u64,
    pub until: u64,
    pub reached: Vec<usize>,
}

/// The function reads one input and folds every grain of it into its
/// state, so two voters that computed one tick from other grains differ in
/// every later one. The real [`Leader`] names baselines from the
/// start and judges units.
#[derive(Clone, Debug, Default)]
pub struct Input {
    /// The samples per tick of an audio output; a grain without. Its units
    /// are pages of 1024 samples.
    pub block: Option<u64>,
    /// A tick's content is made from its own read alone, as that of a
    /// stateless function. Without, and without [`Case::class3`], an engine
    /// folds in every read: a function wrongly declared stateless.
    pub stateless: bool,
    /// The reads that failed, by voter and tick. A voter computes such a
    /// tick from a fill, degraded, and alike on every voter.
    pub missed: Vec<(usize, u64)>,
    /// The ticks whose result is suspect, by voter and tick: a grain went
    /// bad while the voter used it, so it computed from other bytes than
    /// any peer.
    pub suspect: Vec<(usize, u64)>,
    /// The voters that compute other content with no sign of it, each in these
    /// ticks: two with one number compute the same.
    pub wrong: Vec<(usize, std::ops::Range<u64>, u64)>,
    /// The voters that stop with no departure, and are not replaced, each
    /// from this true time, ms after the start.
    pub crashes: Vec<(usize, u64)>,
}

/// From this true time, ms after the start, `voter` stops with no departure.
/// Nothing happens where it does not run then.
#[derive(Clone, Copy, Debug)]
pub struct Stop {
    pub voter: usize,
    pub at_ms: u64,
    pub back: Option<Back>,
}

/// How an engine that stopped comes back, this many ms later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Back {
    /// Its process starts again on the store it kept. The signal state is lost.
    Store(u64),
    /// A fresh engine takes its slot, in a roll of the revision that goes to.
    Fresh(u64),
}

/// From this true time, ms after the start, every engine slot is replaced
/// by a voter of compatibility key 2, as a StatefulSet does it: a slot at
/// a time, the last one first, and one that is not ready before the rest.
/// Every other time below is in ms from there too.
#[derive(Clone, Copy, Debug)]
pub struct Roll {
    pub at_ms: u64,
    /// From a voter leaving to its replacement's start, and from that one
    /// reporting ready to the next slot's departure, in ms.
    pub replace_ms: u64,
    pub min_ready_ms: u64,
    /// The samples per tick of an audio output; a grain without.
    pub block: Option<u64>,
    /// A higher key has higher versions; every key has the same without.
    pub versions: bool,
    /// Every revision computes under key 1, as one that changes only the
    /// image does.
    pub keeps: bool,
    /// What happens meanwhile, from when on.
    pub then: Option<(u64, Then)>,
    /// From when on the API does not answer: a departure is of class
    /// unknown, and the leader does not learn where the roll goes.
    pub away_ms: Option<u64>,
    /// When the leader falls silent. Another voter is elected.
    pub lost_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    /// The roll goes to this key instead: 1 reverts it.
    To(u8),
    /// The first voter of key 2 is evicted, once it is ready and the
    /// others keep the set's disruption budget.
    Evict,
    /// It stops with no departure, once it is ready, and is not replaced.
    Crash,
}

/// A step of a roll, in [`Outcome::steps`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rolled {
    /// The leader stamped a naming of this key.
    Named(u8),
    /// The leader stamped the `Departure` of this voter.
    Granted(usize),
    /// This voter was elected.
    Elected(usize),
}

/// How long a read of the API waits for its answer.
const API: u64 = 10_000 * MS;

/// How long a voter counts as ready past the last tick it was.
const UNREADY: u64 = 5_000 * MS;

/// How often the leader reads the revision the roll moves the set to.
const TARGET: u64 = 500 * MS;

/// A change of timing the leader stamps as the runtime's does: to apply one
/// lead cap past its clock, with its clock as the floor, so an entry logged
/// after it can apply before it.
#[derive(Clone, Copy, Debug)]
pub struct Raise {
    pub at_ms: u64,
    pub to: Timing,
}

/// A baseline the leader names at its floor at this true time, ms after
/// the start: engine voter `first`, before the others.
#[derive(Clone, Copy, Debug)]
pub struct Name {
    pub at_ms: u64,
    pub first: usize,
}

/// A change of the engine voters from the first [`Case::voters`] to the
/// first `to`, through a joint configuration in the log, from this true
/// time, ms after the start. The voters that join run from the start as
/// learners; one that leaves takes no append once the change committed.
#[derive(Clone, Copy, Debug)]
pub struct Resize {
    pub at_ms: u64,
    pub to: usize,
}

/// An input flow the leader observes at this true time, applying at
/// `apply_ms`, both in ms after the start.
#[derive(Clone, Copy, Debug)]
pub struct Flow {
    pub at_ms: u64,
    pub apply_ms: u64,
}

/// A cancel of the command of explicit stamp `of`, stamped at this true
/// time, applying at `apply_ms`, both in ms after the start.
#[derive(Clone, Copy, Debug)]
pub struct Cancel {
    pub at_ms: u64,
    pub of: usize,
    pub apply_ms: u64,
}

#[derive(Clone, Debug)]
pub struct Case {
    pub seed: u64,
    pub voters: usize,
    /// The last voter is a witness: it votes and reports, and decides no
    /// tick.
    pub witness: bool,
    /// Each voter's clock offset, in ns; drawn within g of one voter's when
    /// empty.
    pub offsets: Vec<i64>,
    pub stalls: Vec<Stall>,
    pub cuts: Vec<Cut>,
    pub raises: Vec<Raise>,
    pub name: Option<Name>,
    pub elect: Option<Elect>,
    pub resize: Option<Resize>,
    pub install: Option<Install>,
    pub outage: Option<Outage>,
    pub class3: Option<Class3>,
    /// How long an engine waits between two looks at its ticks, in ns, as
    /// the runtime's decider does.
    pub look: u64,
    pub departs: Vec<Depart>,
    pub stops: Vec<Stop>,
    /// The leader stamps departures with the gate open whatever it finds,
    /// as a leader without the gate would.
    pub no_gate: bool,
    /// No store leads to a timeline that the log did not contradict, as where
    /// its snapshot holds a command dropped later: a diverged engine takes the
    /// state of another.
    pub no_recompute: bool,
    /// A voter that left is replaced this many ms later.
    pub replace_ms: Option<u64>,
    pub input: Option<Input>,
    pub roll: Option<Roll>,
    /// The output has no hash: no unit of it is recorded or compared.
    pub unhashed: bool,
    /// The output's tick rate.
    pub rate: Rate,
    pub timing: Timing,
    /// How long after its due time an engine has computed a tick, in ns.
    pub compute: u64,
    /// How long the run lasts, in ms.
    pub run_ms: u64,
    /// The leader stamps one entry about this often.
    pub every: u64,
    /// The lead above the leader's clock, in whole ticks; the floor
    /// starts from it.
    pub lead_ticks: u64,
    /// Up to this many ticks more for one entry.
    pub extra_ticks: u64,
    /// Explicit stamps, (true ms after the start, apply point ms after the
    /// start), on top of the drawn ones. One off the tick grid applies at
    /// the next tick.
    pub stamps: Vec<(u64, u64)>,
    /// When the leader accepts an immediate command, ns after the start.
    /// Its real write path stamps these, E, lead and slack included.
    pub presses: Vec<u64>,
    pub cancels: Vec<Cancel>,
    /// Flows of one input. A tick's content then holds the flow in force
    /// where it was read.
    pub flows: Vec<Flow>,
    /// A tick's content holds the margin M in force where it was read, as
    /// that of an input whose history the need of M decides on.
    pub margin_shows: bool,
    /// The function faults at this voter on the first explicit stamp.
    pub faults: Option<usize>,
    /// `process` faults at every voter on the first tick from this time on,
    /// in ms after the start, whatever command it applies.
    pub halts_ms: Option<u64>,
    /// Only this voter faults at [`Case::halts_ms`], and stays halted until a
    /// command applies: it does not leave for a resync.
    pub halts_alone: Option<usize>,
    /// The entry of an explicit stamp holds a second command, which applies
    /// at this time, in ms after the start.
    pub second_ms: Option<u64>,
    /// Every command asks to be refused when late: a decision voids it
    /// where it would restamp it.
    pub refuse_late: bool,
    /// Voters whose state diverges, each with when, in ms.
    pub diverge: Vec<(usize, u64)>,
    /// Each voter draws its election timeout once, as openraft does, so
    /// after a hand-over by silence, a witness's included, and after a
    /// crash the voter with the shortest whose election is on leads next.
    /// Without, an engine that may take the lead does, on a timeout drawn
    /// anew. No vote is split and no campaign lost.
    pub drawn_once: bool,
    /// A voter that diverged installs a snapshot this many ms later, from
    /// an engine that is not diverged; without, or while there is none, it
    /// withholds.
    pub resync_ms: Option<u64>,
    /// Each voter snapshots its state every this many entries.
    pub snapshot_every: Option<u64>,
    /// The state shows in no tick's content before this many ms.
    pub hidden_ms: u64,
    /// One-way delay range of every message, in ns.
    pub delay: (u64, u64),
    /// A voter farther away than the others: what every message it sends,
    /// and every one to it, takes longer, in ns.
    pub far: Option<(usize, u64, u64)>,
}

impl Case {
    /// Three engine voters at 50p and NTP timing: the w a set starts with,
    /// g 6, D 10 and M 10 ms, with the lead the set needs and nothing
    /// injected.
    pub fn new(seed: u64) -> Case {
        let timing = Timing {
            w: WINDOW_NS,
            g: 6 * MS,
            d: 10 * MS,
            m: 10 * MS,
            cap: 80 * MS,
        };
        Case {
            seed,
            voters: 3,
            witness: false,
            offsets: vec![],
            stalls: vec![],
            cuts: vec![],
            raises: vec![],
            name: None,
            elect: None,
            resize: None,
            install: None,
            outage: None,
            class3: None,
            look: STEP,
            departs: vec![],
            stops: vec![],
            no_gate: false,
            no_recompute: false,
            replace_ms: None,
            input: None,
            roll: None,
            unhashed: false,
            rate: Rate::new(50, 1).unwrap(),
            timing,
            compute: 0,
            run_ms: 2_000,
            every: 7 * MS,
            lead_ticks: 3,
            extra_ticks: 2,
            stamps: vec![],
            presses: vec![],
            cancels: vec![],
            flows: vec![],
            margin_shows: false,
            faults: None,
            halts_ms: None,
            halts_alone: None,
            second_ms: None,
            refuse_late: false,
            diverge: vec![],
            drawn_once: false,
            resync_ms: None,
            snapshot_every: None,
            hidden_ms: 0,
            delay: (100_000, 600_000),
            far: None,
        }
    }

    /// The length of a tick, to the ns.
    pub fn tau(&self) -> u64 {
        Harness.time_of(self.rate, 1)
    }

    /// The start of tick `i`, the first at or after the start of the run.
    fn start(&self, i: u64) -> u64 {
        Harness.time_of(self.rate, self.index(i))
    }

    /// The digest voter `v` holds tick `i` with. `grain`, the last grain it
    /// read before, becomes the one it holds at `i`.
    fn digest(&self, v: usize, i: u64, grain: &mut Option<u64>) -> u64 {
        if let Some(o) = &self.outage {
            let late = i + 1 == o.from && !o.reached.contains(&v);
            if late || (o.from..o.until).contains(&i) {
                return mix(1, grain.map_or(0, |g| g + 1));
            }
            *grain = Some(i);
        }
        let missed = |o: &Input| o.missed.contains(&(v, i));
        u64::from(self.input.as_ref().is_some_and(missed))
    }

    /// Whether the real leader names baselines from the start on, judges units
    /// and is replaced where it stops.
    fn hands_over(&self) -> bool {
        self.input.is_some() || self.roll.is_some()
    }

    fn block(&self) -> Option<u64> {
        match self.roll {
            Some(r) => r.block,
            None => self.input.as_ref()?.block,
        }
    }

    /// The newest unit that tick `i` completes, and the tick of its first
    /// sample, both counted from the epoch: the tick's own grain, or an
    /// audio page.
    fn completes(&self, i: u64) -> Option<(u64, u64)> {
        let i = self.index(i);
        let Some(block) = self.block() else {
            return Some((i, i));
        };
        let end = (i + 1) * block / PAGE;
        (end * PAGE > i * block).then(|| (end - 1, (end - 1) * PAGE / block))
    }

    /// The index of tick `i` counted from the epoch.
    fn index(&self, i: u64) -> u64 {
        Harness.first_index_from(self.rate, ORIGIN) + i
    }

    /// The start of the first tick at or after `t`, and of the `n`-th past
    /// it.
    fn grid(&self, t: u64, n: u64) -> u64 {
        let at = Harness.first_index_from(self.rate, t);
        Harness.time_of(self.rate, at + n)
    }
}

/// What a run produced. Ticks are counted per engine voter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub committed: u64,
    /// Ticks each voter committed.
    pub committed_by: Vec<u64>,
    /// Ticks committed through on another voter's silence.
    pub through: u64,
    pub withheld: u64,
    /// Ticks withheld from the run's second 100 ms on.
    pub withheld_late: u64,
    /// Entries some voter held unresolved.
    pub unresolved: u64,
    pub entries: u64,
    /// The decisions the leaders appended.
    pub decisions: u64,
    /// Those a leader the model elected appended.
    pub decisions_elected: u64,
    /// How often a voter diverged.
    pub diverged: u64,
    /// Every engine is diverged at the end.
    pub all_diverged: bool,
    /// How often a voter computed its timeline again from its log.
    pub recomputed: u64,
    /// The longest time in ms, the run's start and end included, in which
    /// no engine committed a tick no other had: from one such commit to the
    /// next, when they happened and not the times the ticks stand for.
    pub gap_ms: u64,
    /// (tick, voter, voter) for every tick two voters committed with
    /// different content.
    pub conflicts: Vec<(u64, usize, usize)>,
    /// Class 3: the ticks that ran on another signal state than the one
    /// the output's last committed tick left, or after a tick uncommitted.
    pub jumps: Vec<u64>,
    /// Class 3: each reset of a voter's signal state, and the tick from
    /// which it counts.
    pub resets: Vec<(usize, u64)>,
    /// Each voter's held state of every explicit stamp, in stamp order.
    pub explicit: Vec<Vec<Option<Held>>>,
    /// From each press to the first commit of a tick that shows it, in ns;
    /// `None` for none by the end of the run.
    pub pressed: Vec<Option<u64>>,
    /// Ticks the installing voter committed after its install.
    pub after_install: u64,
    /// Failed attempts after which the joiner reports `replay_too_slow`,
    /// attempts a snapshot of its own cut short, and hand-offs.
    pub too_slow: u64,
    pub cut: u64,
    pub handoffs: u64,
    /// When the last hand-off was, true ms after the start.
    pub handoff_ms: Option<u64>,
    /// Each voter's committed `Departure`'s apply point, ms after the start.
    pub departed_ms: Vec<Option<u64>>,
    /// The start of the last tick each voter committed, ms after the start.
    pub last_ms: Vec<Option<u64>>,
    /// The voters that committed each tick, by tick.
    pub committers: BTreeMap<u64, Vec<usize>>,
    /// The leader at the end, and the elections the model held.
    pub leader: usize,
    pub elections: u64,
    /// When each replacement joined, ms after the start; voters are
    /// numbered in the order they joined.
    pub joined_ms: Vec<Option<u64>>,
    /// The most voters of the configuration gone at once.
    pub gone_at_once: usize,
    /// With an input, the voters that diverged, and the baselines named.
    pub apart: std::collections::BTreeSet<usize>,
    pub namings: usize,
    /// In a roll, the key each tick was first committed under, 1 the old
    /// one, by the tick's index counted from the epoch.
    pub keys: BTreeMap<u64, u8>,
    /// The steps of a roll, each with its true time after the start, in ns.
    pub steps: Vec<(u64, Rolled)>,
}

/// A class-3 join in flight: its attempt seeded and asked at `at`, true
/// time; the core of tick `k0` and its signal, replayed from `from`, once
/// a donor sent it; the ticks replayed when last judged; the attempts
/// that failed.
struct Join {
    request: CoreRequest,
    at: u64,
    core: Option<(u64, u64, u64)>,
    judged: u64,
    attempts: Attempts,
}

#[derive(Clone)]
struct Entry {
    log_id: LogId<NodeId>,
    /// None for the entry a new term opens with and for a configuration.
    logged: Option<Logged>,
    /// The voter sets of a configuration, and every voter.
    voters: Option<Membership<NodeId, Member>>,
}

impl Entry {
    /// The entry as the store hands it to the contact core.
    fn raw(&self) -> openraft::Entry<mfdk_replica::TypeConfig> {
        openraft::Entry {
            log_id: self.log_id,
            payload: match (&self.logged, &self.voters) {
                (Some(e), _) => EntryPayload::Normal(e.encode().unwrap()),
                (None, Some(m)) => EntryPayload::Membership(m.clone()),
                (None, None) => EntryPayload::Blank,
            },
        }
    }

    fn decides(&self) -> Option<u64> {
        match self.logged.as_ref()?.body {
            Body::Decide { index, .. } => Some(index),
            _ => None,
        }
    }
}

enum Msg {
    Report(Box<Report>),
    Append {
        term: u64,
        entries: Vec<Entry>,
        commit: u64,
    },
    Ack {
        term: u64,
        index: u64,
    },
}

struct Voter {
    contact: Contact,
    offset: i64,
    term: u64,
    next_period: u64,
    /// The newest report of each sender, and its arrival on this clock.
    inbox: BTreeMap<usize, (Box<Report>, u64)>,
    /// Entries stored, by index.
    log: BTreeMap<u64, Entry>,
    /// Commits not yet handed to the contact core.
    commits: Vec<Entry>,
    committed: u64,
    next_tick: u64,
    /// The ticks a halt passed over since the last one decided, and the start
    /// of the first.
    over: (u64, u64),
    /// The ticks before it are decided: an install takes the voter back to
    /// its donor's next tick, but a lane hands no tick over twice.
    decided: u64,
    /// The log as the state machine applied it.
    commands: Commands,
    /// Its newest snapshot, by its last entry.
    snapshot: Option<(u64, Vec<u8>)>,
    /// The last entry applied when a replay of its log came out diverged as
    /// well: the next one is worth a try once it applied another.
    replayed: Option<u64>,
    /// The next tick it reads, and its state after the ticks read so far:
    /// the commands taken, hashed in order.
    next_read: u64,
    state: u64,
    /// The boundary the state installed last was reduced through.
    loaded_at: u64,
    /// [`Commands::resets`] as its state was loaded last.
    resets: u64,
    /// The fault of [`Case::halts_ms`] was raised here.
    faulted: bool,
    /// The state each tick was read with, until it is decided.
    reads: BTreeMap<u64, u64>,
    /// Every entry it held unresolved.
    late: std::collections::BTreeSet<LogId<NodeId>>,
    /// Since when it is diverged, true time.
    diverged_at: Option<u64>,
    /// Decides no tick before this true time.
    installing: u64,
    /// The next tick whose unit it records.
    unit: u64,
    /// The last grain of the input it read, which it repeats.
    grain: Option<u64>,
    /// Class 3: every tick's state folded in, from the first tick computed.
    signal: u64,
    /// The tick a reset of the signal state is placed at.
    reset: Option<u64>,
    /// The input's grains folded in, through the last tick decided.
    fed: u64,
    /// The content of the last ticks it committed, or withheld in shadow,
    /// by index, and which: a unit is recorded once it holds all of its
    /// ticks, all of one kind.
    hashed: BTreeMap<u64, (u64, bool)>,
    /// The state of each tick computed while a join runs, by tick.
    states: BTreeMap<u64, u64>,
    join: Option<Join>,
    drain: Option<Drain>,
    silence: Silence,
    /// Its election is on.
    elects: bool,
    /// How often its process started again.
    process: u64,
    /// It left: it sends, folds and decides nothing more.
    gone: bool,
    /// The revision its pod runs, which numbers the compatibility key it
    /// computes under unless the roll keeps the key.
    key: u8,
    /// It got its SIGTERM.
    leaving: bool,
    /// When it first reported ready, in a roll, and last.
    ready_at: Option<u64>,
    last_ready: u64,
}

impl Voter {
    /// The timeline its store leads to: its snapshot, if it holds one, and its
    /// log above that.
    fn replayed(&self) -> Commands {
        let mut copy = commands();
        let from = match &self.snapshot {
            Some((index, bytes)) => {
                copy.decode(bytes).unwrap();
                index + 1
            }
            None => 0,
        };
        let applied = |e: &(&u64, &Entry)| *e.0 <= self.commands.applied();
        for (_, e) in self.log.range(from..).take_while(applied) {
            let raw = e.raw();
            let body = match &raw.payload {
                EntryPayload::Normal(body) => Some(&body[..]),
                _ => None,
            };
            copy.apply(e.log_id, body).unwrap();
        }
        copy
    }

    fn local(&self, t: u64) -> u64 {
        t.checked_add_signed(self.offset).unwrap()
    }

    /// Runs revision `key` of `roll`, and computes under the key it has
    /// there, with versions under a compute version of the same number.
    fn identify(&mut self, key: u8, roll: Option<Roll>) {
        self.key = key;
        if self.contact.role() == Role::Engine {
            let key = computes(roll, key);
            let versions = Versions {
                compute: u32::from(key) * u32::from(roll.is_some_and(|r| r.versions)),
                ..Versions::default()
            };
            self.contact.set_identity([key; 32], versions, [0; 32]);
            self.contact.set_revision(u64::from(self.key));
        }
    }

    fn last(&self) -> u64 {
        self.log.keys().next_back().copied().unwrap_or(0)
    }

    fn last_id(&self) -> Option<LogId<NodeId>> {
        self.log.values().next_back().map(|e| e.log_id)
    }

    fn note_late(&mut self) {
        let known = self.contact.known().iter();
        let late = known.filter(|k| k.held == Held::Unresolved);
        self.late.extend(late.map(|k| k.log_id));
    }
}

/// The compatibility key of revision `key` of `roll`.
fn computes(roll: Option<Roll>, key: u8) -> u8 {
    if roll.is_some_and(|r| r.keeps) {
        1
    } else {
        key
    }
}

struct Sim<'a> {
    case: &'a Case,
    rng: Rng,
    t: u64,
    voters: Vec<Voter>,
    queue: BTreeMap<(u64, u64), (usize, usize, Msg)>,
    sent: u64,
    leader: usize,
    term: u64,
    elect: Option<Elect>,
    /// The leader's view: what each voter acknowledged.
    acked: Vec<u64>,
    floor: u64,
    next_stamp: u64,
    raises: Vec<Raise>,
    name: Option<Name>,
    explicit: Vec<(LogId<NodeId>, CommandId)>,
    /// A baseline is named from now on.
    named: bool,
    cancels: Vec<Cancel>,
    flows: Vec<Flow>,
    /// The commands stamped so far, which number their ids.
    commands: u64,
    /// The id of each press the leader accepted, and the tick it applied
    /// in.
    presses: Vec<(CommandId, Option<u64>)>,
    /// The leader's core, for its decisions and the presses.
    core: Leader,
    /// Per tick first committed: the voter, the content, and the signal
    /// state it ran on.
    contents: BTreeMap<u64, (usize, u64, u64)>,
    /// When a tick was last first committed, true time.
    aired: u64,
    install: Option<Install>,
    installed: Option<usize>,
    /// The log indices of the configurations a [`Resize`] entered.
    resized: Vec<u64>,
    departs: Vec<Depart>,
    /// The departures this term's leader stamped.
    granted: Vec<(NodeId, Class)>,
    /// The pending election is the hand-over's: heartbeats back on cancel
    /// it.
    succession: bool,
    /// Since when the leader hands over by silence.
    quiet_since: Option<u64>,
    /// The voters of the configuration.
    config: Vec<usize>,
    /// Voters that left, each with the true time its replacement joins and
    /// the revision that runs, `None` for the one the set moves to.
    replacing: Vec<(u64, usize, Option<u8>)>,
    /// Voters that start again on their store, each with the true time.
    starting: Vec<(u64, usize)>,
    /// The key, and the revision, the set moves to, and what the leader
    /// read of it.
    to: u8,
    target: Option<u64>,
    /// What the case's roll still has to happen.
    then: Option<(u64, Then)>,
    /// The leader is silent, and another voter is elected then.
    silent_until: Option<u64>,
    out: Outcome,
}

fn mix(s: u64, x: u64) -> u64 {
    s.wrapping_mul(0x100_0000_01b3) ^ x
}

fn id(term: u64, leader: usize, index: u64) -> LogId<NodeId> {
    LogId::new(CommittedLeaderId::new(term, leader as NodeId + 1), index)
}

impl Sim<'_> {
    fn stalled(&self, v: usize, part: Part) -> Option<u64> {
        if self.voters[v].gone {
            return Some(u64::MAX);
        }
        self.case
            .stalls
            .iter()
            .filter(|s| s.voter == v && (s.part == part || s.part == Part::Process))
            .map(|s| (ORIGIN + s.at_ms * MS, s.len))
            .find(|&(at, len)| self.t >= at && self.t < at + len)
            .map(|(at, len)| at + len)
    }

    /// The voter of the case's install takes a snapshot once its time
    /// comes.
    fn install(&mut self) {
        let Some(i) = self.install else { return };
        if self.t < ORIGIN + i.at_ms * MS {
            return;
        }
        if self.install_into(i.voter, i.len, i.donor) {
            self.install = None;
            self.installed = Some(i.voter);
        }
    }

    /// Voter `v` takes the snapshot of the leader, or of another engine
    /// where that is a witness or `v` itself, and decides no tick for `len`
    /// ns. A tick it read before keeps the content read. As the log does, it
    /// takes no snapshot older than what it committed: false then.
    fn install_into(&mut self, v: usize, len: u64, donor: Option<usize>) -> bool {
        let donates = |&u: &usize| {
            let d = &self.voters[u];
            let diverged = d.contact.diverged() || d.commands.diverged();
            u != v && !d.gone && d.contact.role() == Role::Engine && !diverged
        };
        let first = donor.unwrap_or(self.leader);
        let mut donors = std::iter::once(first).chain(self.config.iter().copied());
        // Amid a roll a voter joins on the leader's snapshot alone, which a
        // diverged leader sends as well.
        let donor = match self.case.roll {
            Some(_) => Some(self.leader),
            None => donors.find(donates),
        };
        let Some(donor) = donor else {
            return false;
        };
        let donor = &self.voters[donor];
        let own = self.voters[v].contact.last_committed();
        let Some(last) = donor.contact.last_committed().filter(|l| Some(*l) >= own) else {
            return false;
        };
        let log: Vec<_> = (donor.log.range(..=last.index))
            .map(|(&i, e)| (i, e.clone()))
            .collect();
        // The state is the one at the donor's last boundary, whose tick is
        // read from it. What the donor held for that tick can be older: read
        // before an install of its own.
        let next_read = donor.next_read.saturating_sub(1);
        let reads: Vec<_> = (donor.reads.range(..next_read))
            .map(|(&i, &read)| (i, read))
            .collect();
        let (snapshot, next_tick) = (donor.commands.encode(), donor.next_tick);
        let (state, fed) = (donor.state, donor.fed);
        let voter = &mut self.voters[v];
        let now = voter.local(self.t);
        voter.log.retain(|&k, _| k > last.index);
        voter.log.extend(log);
        voter.committed = voter.committed.max(last.index);
        voter.commits.retain(|e| e.log_id.index > last.index);
        voter.commands.install(&snapshot, Some(last)).unwrap();
        voter.snapshot = Some((last.index, snapshot));
        voter.replayed = None;
        // An engine with signal state takes a snapshot in a new process, as
        // after a resync or a replacement: it has no tick read before, and
        // decides none a second time. One sent to a running engine, which keeps
        // its state and the ticks it read, is not modelled, nor for the install
        // of a case.
        let anew = self.case.class3.is_some_and(|c| c.core);
        if anew {
            voter.reads.clear();
        }
        for (i, read) in reads {
            voter.reads.entry(i).or_insert(read);
        }
        (voter.state, voter.next_read) = (state, next_read);
        voter.loaded_at = voter.commands.product().0;
        voter.fed = fed;
        voter.hashed.clear();
        voter.next_tick = match anew {
            true => next_tick.max(voter.decided),
            false => next_tick,
        };
        voter.unit = voter.next_tick;
        voter.diverged_at = None;
        voter.installing = self.t + len;
        voter.grain = None;
        voter.contact.follow(Change::Installed(last), now);
        voter.contact.restore(voter.commands.observed());
        voter.contact.set_shadow(true);
        if self.case.class3.is_some() {
            voter.signal = 0;
        }
        self.seek_core(v);
        true
    }

    /// Stops the engines whose time came, and brings back those that start
    /// again on their store.
    fn stop(&mut self) {
        for s in &self.case.stops {
            let at = ORIGIN + s.at_ms * MS;
            if self.t == at && s.voter < self.voters.len() && !self.voters[s.voter].gone {
                self.voters[s.voter].gone = true;
                match s.back {
                    Some(Back::Store(after)) => self.starting.push((at + after * MS, s.voter)),
                    Some(Back::Fresh(after)) => {
                        self.replacing.push((at + after * MS, s.voter, None));
                    }
                    None => {}
                }
            }
        }
        while let Some(i) = self.starting.iter().position(|s| self.t >= s.0) {
            let (_, v) = self.starting.remove(i);
            self.start(v);
        }
    }

    /// Engine `v` starts again on its store, as the runtime does: what its log
    /// applied is there, its first tick starts 50 ms later, and one with signal
    /// state is not built.
    fn start(&mut self, v: usize) {
        let mut voter = new_voter(self.case, &mut self.rng, v, Role::Engine);
        let old = &mut self.voters[v];
        voter.offset = old.offset;
        voter.process = old.process + 1;
        voter.contact.set_process(voter.process);
        voter.identify(old.key, self.case.roll);
        voter.contact.set_config(config_of(&self.config), &[]);
        let now = voter.local(self.t);
        voter.next_period = now;
        (voter.term, voter.committed) = (old.term, old.committed);
        let replayed = old.replayed();
        voter.log = std::mem::take(&mut old.log);
        voter.commits = std::mem::take(&mut old.commits);
        let last = old.contact.last_committed();
        voter.commands.install(&replayed.encode(), last).unwrap();
        voter.snapshot = old.snapshot.take();
        voter.contact.restore(voter.commands.observed());
        if let Some(last) = last {
            voter.contact.follow(Change::Installed(last), now);
        }
        for (_, e) in voter.log.range(last.map_or(0, |l| l.index) + 1..) {
            voter.contact.follow(Change::Stored(&e.raw()), now);
        }
        let (through, product) = voter.commands.product();
        voter.state = product.try_into().map_or(0, u64::from_le_bytes);
        voter.loaded_at = through;
        voter.fed = old.fed;
        voter.installing = self.t + 50 * MS;
        let first = Harness.first_index_from(self.case.rate, now + 50 * MS);
        let first = first - self.case.index(0);
        (voter.next_read, voter.next_tick) = (first, first);
        (voter.decided, voter.unit) = (first, first);
        voter.contact.set_shadow(true);
        self.voters[v] = voter;
        self.seek_core(v);
    }

    /// Voter `v` starts without the signal state of the set, and looks for a
    /// donor.
    fn seek_core(&mut self, v: usize) {
        if let Some(c3) = self.case.class3.filter(|c| c.core) {
            let voter = &mut self.voters[v];
            voter.contact.set_built(false, false);
            voter.join = Some(Join {
                request: CoreRequest {
                    horizon: self.case.start(voter.next_tick),
                },
                at: self.t,
                core: None,
                judged: 0,
                attempts: Attempts::new(c3.history),
            });
        }
    }

    /// The class-3 join of voter `v`: asks the donor its contact core names
    /// for a core, then replays and hands off, or fails as too slow or as
    /// cut short by a snapshot.
    fn join(&mut self, v: usize) {
        let Some(c3) = self.case.class3 else {
            return;
        };
        let tau = self.case.tau();
        let now = self.voters[v].local(self.t);
        // A turn of the replica finds the state a reset built.
        let voter = &mut self.voters[v];
        if voter.join.is_none() && !voter.contact.built() && self.t.is_multiple_of(TURN) {
            voter.contact.took_state(0);
        }
        let Some(j) = self.voters[v].join.as_ref().filter(|j| self.t >= j.at) else {
            return;
        };
        // A snapshot of the joiner's own that came due since the attempt
        // seeded ends it.
        if let Some(p) = c3.snapshots
            && (self.t - ORIGIN) / p > (j.at - ORIGIN) / p
        {
            self.out.cut += 1;
            self.fail(v, Failed::SnapshotDue);
            return;
        }
        let Some((k0, core, from)) = j.core else {
            let Some(d) = self.voters[v].contact.donor(now) else {
                return;
            };
            let donor = &self.voters[d as usize - 1];
            let next = self.case.start(donor.next_tick);
            if donor.next_tick > 0 && j.request.admits(next) {
                let core = (donor.next_tick - 1, donor.signal, self.t + c3.prepared);
                self.voters[v].join.as_mut().unwrap().core = Some(core);
                self.voters[v].contact.set_filling(true);
            }
            return;
        };
        // The hand-off waits until the voter asks for a tick past the core's,
        // which it does for one it processes: none before the state installed.
        let next = self.case.start(self.voters[v].next_tick);
        if self.t < from || self.voters[v].next_tick <= k0 || next < self.voters[v].loaded_at {
            return;
        }
        let voter = &mut self.voters[v];
        let elapsed = self.t - from;
        let target = elapsed * c3.speed.0 / (c3.speed.1 * tau);
        let available = voter.next_tick.saturating_sub(k0 + 1);
        if target >= available {
            // The replay holds the signal state after the tick before the
            // next one the voter computes: the hand-off.
            voter.signal = voter
                .states
                .range(k0 + 1..)
                .fold(core, |s, (_, &x)| mix(s, x));
            voter.states.clear();
            voter.join = None;
            voter.contact.took_state(next);
            self.out.handoffs += 1;
            self.out.handoff_ms = Some((self.t - ORIGIN) / MS);
            return;
        }
        // The replay is judged as each tick completes.
        let j = voter.join.as_mut().unwrap();
        if target == j.judged {
            return;
        }
        j.judged = target;
        let budget = Budget {
            prepared: c3.prepared,
            lag: from.saturating_sub(self.case.start(k0 + 1)),
            history: c3.history,
        };
        match budget.judge(target, target * tau, elapsed) {
            Pace::TooSlow => self.fail(v, Failed::TooSlow),
            Pace::Keeping => j.attempts.kept(),
            Pace::Judging => {}
        }
    }

    /// Ends voter `v`'s join attempt in `failed`, and seeds the next one
    /// when its attempts say. The model takes a snapshot that came due at
    /// once, so after one the next attempt seeds now.
    fn fail(&mut self, v: usize, failed: Failed) {
        let t = self.t;
        self.voters[v].contact.set_filling(false);
        let j = self.voters[v].join.as_mut().unwrap();
        let wait = match j.attempts.failed(&failed, j.at, t) {
            Retry::Saved => 0,
            Retry::After(wait) => wait.as_nanos() as u64,
            Retry::Never => unreachable!("{failed:?} retries"),
        };
        if j.attempts.too_slow() {
            self.out.too_slow += 1;
        }
        j.at = t + wait;
        j.core = None;
        j.judged = 0;
    }

    fn send(&mut self, from: usize, to: usize, msg: Msg) {
        let cut = self.case.cuts.iter().any(|c| {
            let at = ORIGIN + c.at_ms * MS;
            (c.from, c.to) == (from, to) && self.t >= at && self.t < at + c.len
        });
        if cut && matches!(msg, Msg::Report(_)) {
            return;
        }
        let (lo, hi) = self.case.delay;
        let farther = match self.case.far {
            Some((v, sends, _)) if v == from => sends,
            Some((v, _, hears)) if v == to => hears,
            _ => 0,
        };
        let at = self.t + self.rng.range(lo, hi) + farther;
        self.sent += 1;
        self.queue.insert((at, self.sent), (from, to, msg));
    }

    fn deliver(&mut self) {
        while let Some(entry) = self.queue.first_entry() {
            if entry.key().0 > self.t {
                return;
            }
            let (from, to, msg) = entry.remove();
            if self.voters[to].gone {
                continue;
            }
            let part = match msg {
                Msg::Report(_) => Part::Process,
                _ => Part::Control,
            };
            if let Some(until) = self.stalled(to, part) {
                self.sent += 1;
                self.queue.insert((until, self.sent), (from, to, msg));
                continue;
            }
            let now = self.voters[to].local(self.t);
            match msg {
                Msg::Report(r) => {
                    self.voters[to].inbox.insert(from, (r, now));
                }
                Msg::Append {
                    term,
                    entries,
                    commit,
                } => {
                    let v = &mut self.voters[to];
                    if term < v.term {
                        continue;
                    }
                    v.term = term;
                    for e in entries {
                        let index = e.log_id.index;
                        match v.log.get(&index) {
                            Some(had) if had.log_id == e.log_id => continue,
                            Some(_) => {
                                v.log.split_off(&index);
                                v.contact.follow(Change::Truncated(index), now);
                            }
                            None => {}
                        }
                        v.contact.follow(Change::Stored(&e.raw()), now);
                        v.log.insert(index, e);
                    }
                    let last = v.last();
                    while v.committed < commit.min(last) {
                        v.committed += 1;
                        v.commits.push(v.log[&v.committed].clone());
                    }
                    self.send(to, from, Msg::Ack { term, index: last });
                }
                Msg::Ack { term, index } => {
                    if term == self.term && to == self.leader {
                        self.acked[from] = self.acked[from].max(index);
                        self.advance_commit();
                    }
                }
            }
        }
    }

    fn advance_commit(&mut self) {
        let mut acked: Vec<u64> = self.config.iter().map(|&v| self.acked[v]).collect();
        acked.sort_unstable();
        let majority = acked[acked.len() - (acked.len() / 2 + 1)];
        let v = &mut self.voters[self.leader];
        let before = v.committed;
        while v.committed < majority {
            v.committed += 1;
            v.commits.push(v.log[&v.committed].clone());
        }
        // The leader tells a new commit at once.
        if self.voters[self.leader].committed > before {
            self.replicate();
        }
    }

    /// Appends an entry to the leader's log.
    fn append(&mut self, logged: Option<Logged>) -> LogId<NodeId> {
        self.log(logged, None)
    }

    fn log(
        &mut self,
        logged: Option<Logged>,
        voters: Option<Membership<NodeId, Member>>,
    ) -> LogId<NodeId> {
        let v = &mut self.voters[self.leader];
        let now = v.local(self.t);
        let index = v.last() + 1;
        let log_id = id(self.term, self.leader, index);
        let e = Entry {
            log_id,
            logged,
            voters,
        };
        if let Some(e) = &e.logged {
            self.floor = self.floor.max(e.floor_ns);
        }
        v.contact.follow(Change::Stored(&e.raw()), now);
        v.log.insert(index, e);
        self.acked[self.leader] = index;
        log_id
    }

    /// The leader's floor now: its lead past its clock, never lower than
    /// before. Where a fault halts every voter, its clock is what it
    /// estimates, as the runtime's leader stamps.
    fn raise_floor(&mut self) -> u64 {
        let now = match self.case.halts_ms {
            Some(_) => ORIGIN.max(self.e_ns() + self.case.timing.m),
            None => self.voters[self.leader].local(self.t),
        };
        let floor = self.case.grid(now, self.case.lead_ticks);
        self.floor = self.floor.max(floor);
        self.floor
    }

    /// E as the leader estimates it now, 0 before any engine it hears
    /// processed a tick.
    fn e_ns(&self) -> u64 {
        let v = &self.voters[self.leader];
        v.contact.estimate(v.local(self.t)).unwrap_or(0)
    }

    /// Stamps a change of timing.
    fn change(&mut self, timing: Timing) {
        let floor_ns = self.voters[self.leader].local(self.t);
        let body = Body::Timing {
            timing,
            apply_ns: floor_ns + self.case.timing.cap.max(timing.cap),
        };
        self.append(Some(Logged {
            e_ns: self.e_ns(),
            floor_ns,
            body,
        }));
        self.out.entries += 1;
        self.replicate();
    }

    /// Names engine voter `first` the baseline at the floor.
    fn name_first(&mut self, first: usize) {
        let mut order = self.config.clone();
        order.retain(|&v| self.voter_role(v) == Role::Engine);
        order.sort_by_key(|&v| v != first);
        let floor_ns = self.raise_floor();
        let body = Body::Baseline {
            order: order.iter().map(|&v| v as NodeId + 1).collect(),
            key: KEY,
            versions: Default::default(),
            apply_ns: floor_ns,
        };
        self.append(Some(Logged {
            e_ns: self.e_ns(),
            floor_ns,
            body,
        }));
        self.replicate();
    }

    /// The next command, or a cancel of `cancels`.
    fn envelope(&mut self, cancels: Option<CommandId>) -> Envelope {
        self.commands += 1;
        Envelope {
            id: CommandId(u128::from(self.commands).to_le_bytes()),
            idem: None,
            principal: Default::default(),
            name: cancels.map_or(SET, |_| CANCEL).into(),
            digest: cancels.map_or(DIGEST, |_| [0; 32]),
            args: cancels.map_or(vec![], |of| of.0.to_vec()),
            requested: When::Immediate,
            late: match self.case.refuse_late {
                true => Late::Reject,
                false => Late::Earliest,
            },
            expires: None,
            preempt: false,
            received: Receipt { replica: 1, tai: 0 },
        }
    }

    /// Observes a flow of the input for `apply_ms`.
    fn flow(&mut self, apply_ms: u64) {
        let apply_ns = self.case.grid(ORIGIN + apply_ms * MS, 0);
        let floor_ns = self.raise_floor();
        self.append(Some(Logged {
            e_ns: self.e_ns(),
            floor_ns,
            body: Body::InputFlow {
                input: 0,
                digest: apply_ns,
                definition: None,
                apply_ns,
            },
        }));
        self.replicate();
    }

    /// The leader accepts the press whose time came and takes a turn, as
    /// the runtime's leader does once a command arrives.
    fn press(&mut self) {
        let envelope = self.envelope(None);
        self.presses.push((envelope.id, None));
        self.core.receive(envelope).unwrap();
        let v = &mut self.voters[self.leader];
        let now = v.local(self.t);
        let (admission, next) = (v.commands.admission(), v.last() + 1);
        let turn = (self.core).turn(
            &Harness,
            &mut v.contact,
            admission,
            &[],
            self.term,
            next,
            now,
        );
        assert!(turn.refused.is_empty(), "{:?}", turn.refused);
        for e in turn.entries {
            let id = self.append(Some(e.clone()));
            self.core.written(id.index, &e, now);
            self.out.entries += 1;
        }
        self.replicate();
    }

    /// The leader's verdicts on the command the function faulted on.
    fn faults(&mut self) {
        let case = self.case;
        let v = &mut self.voters[self.leader];
        let now = v.local(self.t);
        let log: Vec<(u64, Logged)> = (v.log.iter())
            .filter_map(|(&i, e)| Some((i, e.logged.clone()?)))
            .collect();
        let capped = |c: &Contact, a: u64| {
            now >= withhold::hold_cap(&c.timing(a), a + case.tau() + c.timing(a).m, 0)
        };
        let (entries, _) =
            (self.core).faults(&Harness, &mut v.contact, &log, capped, self.term, now);
        for e in entries {
            self.append(Some(e));
            self.replicate();
            self.out.decisions += 1;
        }
    }

    /// Stamps a command, or a cancel of `cancels`, to apply at `apply`, or
    /// at the floor or up to the case's extra ticks past it.
    fn stamp(
        &mut self,
        apply: Option<u64>,
        cancels: Option<CommandId>,
    ) -> (LogId<NodeId>, CommandId) {
        let floor_ns = self.raise_floor();
        let apply_at = match apply {
            Some(at) => self.case.grid(at, 0),
            None => {
                let extra = self.rng.range(0, self.case.extra_ticks);
                self.case.grid(floor_ns, extra)
            }
        };
        let envelope = self.envelope(cancels);
        let id = envelope.id;
        let stamp = Stamp {
            apply_at,
            floor: floor_ns,
            lead: 0,
            late_by: 0,
            term: self.term,
        };
        let mut commands = vec![(envelope, stamp)];
        if let (Some(ms), Some(_), None) = (self.case.second_ms, apply, cancels) {
            let apply_at = self.case.grid(ORIGIN + ms * MS, 0);
            commands.push((self.envelope(None), Stamp { apply_at, ..stamp }));
        }
        let log_id = self.append(Some(Logged {
            e_ns: self.e_ns(),
            floor_ns,
            body: Body::Commands(commands),
        }));
        self.out.entries += 1;
        self.replicate();
        (log_id, id)
    }

    /// The leader decides what an engine voter holds unresolved, as the
    /// runtime's leader does each turn. A witness that leads does not.
    fn decide(&mut self) {
        let v = &mut self.voters[self.leader];
        let now = v.local(self.t);
        let decided: Vec<u64> = v.log.values().filter_map(Entry::decides).collect();
        let open = v.contact.unresolved_anywhere(now);
        if v.contact.role() != Role::Engine || open.iter().all(|i| decided.contains(i)) {
            return;
        }
        let log: Vec<(u64, Logged)> = (v.log.iter())
            .filter_map(|(&i, e)| Some((i, e.logged.clone()?)))
            .collect();
        let entries = self.core.decide(
            &Harness,
            &mut v.contact,
            &v.commands,
            &log,
            |_| vec![],
            self.term,
            now,
        );
        for e in entries {
            self.append(Some(e));
            // Each travels on its own: a tick can be read between the
            // commits of two.
            self.replicate();
            self.out.decisions += 1;
            self.out.decisions_elected += u64::from(self.out.elections > 0);
        }
    }

    /// The leader names a baseline once every engine is withdrawn or
    /// diverged, which only a naming ends, and keeps it named from then on.
    /// Until then the set runs without one. With an input it names, and
    /// judges units, every [`TURN`] once an entry of its term committed.
    fn name(&mut self) {
        let mut engines = (self.config.iter().map(|&v| &self.voters[v].contact))
            .filter(|c| c.role() == Role::Engine);
        let input = self.case.input.is_some();
        self.named |= input || engines.all(|c| c.withdrawn().is_some() || c.diverged());
        let v = &mut self.voters[self.leader];
        let own_term = (v.contact.last_committed()).is_some_and(|c| c.leader_id.term == self.term);
        if !self.named || input && !(own_term && self.t.is_multiple_of(TURN)) {
            return;
        }
        let now = v.local(self.t);
        let splices = [splice(self.case)];
        let named = (self.core).name(&Harness, &mut v.contact, &splices, None, now);
        self.out.namings += usize::from(named.is_some());
        let verdicts = match input {
            true => self.core.judge(&v.contact, now).0,
            false => vec![],
        };
        for entry in named.into_iter().chain(verdicts) {
            self.append(Some(entry));
        }
    }

    /// Voter `v` computes a timeline a decision contradicted again from its
    /// snapshot, if it holds one, and its log, as the reducer's thread does
    /// before it reads the next tick, while no donor commits.
    fn recompute(&mut self, v: usize) {
        let voter = &mut self.voters[v];
        let now = voter.local(self.t);
        if voter.contact.committing_donor(now) {
            voter.commands.faulted_again();
        }
        if self.case.no_recompute
            || !voter.commands.diverged()
            || voter.commands.fault().is_some()
            || voter.replayed == Some(voter.commands.applied())
            || voter.contact.committing_donor(now)
        {
            return;
        }
        let copy = voter.replayed();
        if copy.diverged() {
            voter.replayed = Some(voter.commands.applied());
            return;
        }
        voter.contact.outdate(now);
        voter.commands.retake(copy);
        self.out.recomputed += 1;
    }

    /// Voter `v` reads each tick once its clock is within the apply guard
    /// of the tick's start.
    fn read(&mut self, v: usize) {
        let stalled = |part| self.stalled(v, part).is_some();
        if stalled(Part::Process) || stalled(Part::Read) {
            return;
        }
        let case = self.case;
        let faulty = (case.faults == Some(v)).then(|| self.explicit.first().map(|e| e.1));
        let faulty = faulty.flatten();
        self.recompute(v);
        let voter = &mut self.voters[v];
        let now = voter.local(self.t);
        // As the runtime's reducer: it loads a state the timeline replaced,
        // as where a Void takes back the commands a fault fell on.
        if voter.commands.resets() != voter.resets {
            let (through, product) = voter.commands.product();
            voter.state = product.try_into().map_or(0, u64::from_le_bytes);
            (voter.resets, voter.loaded_at) = (voter.commands.resets(), through);
        }
        loop {
            let start = self.case.start(voter.next_read);
            if now < start - voter.contact.timing(start).guard() {
                return;
            }
            let entries = voter.contact.read(start);
            let (state, presses) = (&mut voter.state, &mut self.presses);
            voter.commands.advance(
                start,
                |index| entries.holds_back(index),
                |due| {
                    let fault = due.iter().position(|(_, e)| Some(e.id) == faulty);
                    for (_, e) in &due[..fault.unwrap_or(due.len())] {
                        *state = mix(*state, u128::from_le_bytes(e.id.0) as u64);
                        if let Some((_, at)) = presses.iter_mut().find(|p| p.0 == e.id) {
                            at.get_or_insert(voter.next_read);
                        }
                    }
                    Reduced {
                        state: (!due.is_empty()).then(|| state.to_le_bytes().to_vec()),
                        fault,
                        ..Reduced::default()
                    }
                },
            );
            let m = voter.contact.timing(start).m;
            voter.commands.read(start, m);
            let observed = voter.commands.observed();
            let mut read = voter.state;
            if !case.flows.is_empty() {
                read = mix(read, observed.flow_at(0, start).map_or(0, |f| f.digest));
            }
            if case.margin_shows {
                read = mix(read, observed.timing_at(start).map_or(0, |t| t.m));
            }
            voter.reads.entry(voter.next_read).or_insert(read);
            // As the runtime's reducer: the first tick not computed yet.
            if voter.contact.place_reset(start) {
                voter.reset = Some(voter.next_read);
                self.out.resets.push((v, voter.next_read));
            }
            voter.next_read += 1;
        }
    }

    /// Voter `v` installs a snapshot once it has been diverged for as long
    /// as the case says.
    fn resync(&mut self, v: usize) {
        let contact = &self.voters[v].contact;
        if !contact.diverged() || !contact.built() {
            return;
        }
        if self.voters[v].diverged_at.is_none() {
            self.voters[v].diverged_at = Some(self.t);
            self.out.diverged += 1;
        }
        let since = self.t - self.voters[v].diverged_at.unwrap();
        if self.case.resync_ms.is_some_and(|ms| since >= ms * MS) {
            self.install_into(v, 40 * MS, None);
        }
    }

    fn replicate(&mut self) {
        let (l, term) = (self.leader, self.term);
        let commit = self.voters[l].committed;
        for to in self.config.clone().into_iter().filter(|&to| to != l) {
            let entries = self.voters[l]
                .log
                .range(self.acked[to] + 1..)
                .map(|(_, e)| e.clone())
                .collect();
            self.send(
                l,
                to,
                Msg::Append {
                    term,
                    entries,
                    commit,
                },
            );
        }
    }

    /// The scripted change of the voters: the joint configuration once its
    /// time came, the new one once that committed.
    fn resize(&mut self) {
        let (Some(r), committed) = (self.case.resize, self.voters[self.leader].committed) else {
            return;
        };
        let set = |n: usize| (1..=n as NodeId).collect();
        let sets = match self.resized[..] {
            [] if self.t >= ORIGIN + r.at_ms * MS => vec![set(self.case.voters), set(r.to)],
            [joint] if committed >= joint => vec![set(r.to)],
            [_, new] if committed >= new => return self.config.truncate(r.to),
            _ => return,
        };
        let nodes: BTreeMap<_, _> = (1..=self.voters.len() as NodeId)
            .map(|v| (v, Member::default()))
            .collect();
        let id = self.log(None, Some(Membership::new(sets, nodes)));
        self.resized.push(id.index);
        self.replicate();
    }

    /// The scripted leader change, once its time came.
    fn elect(&mut self) {
        let newest = |v: usize| self.voters[v].last_id();
        let elected = |e: &mut Elect| {
            let ahead = e.voters.iter().any(|&v| newest(v) > newest(e.voters[0]));
            self.t >= ORIGIN + e.at_ms * MS && !ahead
        };
        let Some(e) = self.elect.take_if(elected) else {
            return;
        };
        self.term += 1;
        self.voters[self.leader]
            .silence
            .observe(false, false, false);
        self.leader = e.voters[0];
        for &v in &e.voters {
            self.voters[v].term = self.term;
        }
        self.acked.fill(0);
        self.append(None);
        self.core = core(self.case);
        self.core.resume(&self.voters[self.leader].commands);
        self.target = None;
        self.granted.clear();
        self.succession = false;
        self.quiet_since = None;
        self.out.elections += 1;
    }

    /// Stamps a `Departure` for each departure the leader's gate passes,
    /// at the floor.
    fn grant(&mut self) {
        if self.case.roll.is_some() {
            return;
        }
        let l = self.leader;
        let now = self.voters[l].local(self.t);
        let grants = if self.case.no_gate {
            let all: Vec<_> = (0..self.voters.len())
                .filter_map(|v| Some((v as NodeId + 1, self.voters[v].drain.as_ref()?.class())))
                .filter(|(v, _)| !self.granted.iter().any(|g| g.0 == *v))
                .collect();
            all
        } else {
            self.voters[l].contact.grant(now, &self.granted)
        };
        for (voter, class) in grants {
            let apply_ns = self.raise_floor();
            let departure = Departure {
                voter,
                class,
                apply_ns,
            };
            self.append(Some(Logged {
                e_ns: self.e_ns(),
                floor_ns: apply_ns,
                body: Body::Departure(departure),
            }));
            self.granted.push((voter, class));
        }
    }

    /// The namings, verdicts and departures of the leader of a roll, once a
    /// turn and once an entry of its term committed.
    fn turn(&mut self) {
        let away = self.away();
        let v = &mut self.voters[self.leader];
        let now = v.local(self.t);
        if self.t.is_multiple_of(TARGET) {
            // A read that waits for its answer leaves the last one.
            self.target = match away {
                _ if !v.contact.mixed_keys(now) => None,
                None => Some(self.to.into()),
                Some(since) => self.target.filter(|_| since < API),
            };
        }
        let own_term = (v.contact.last_committed()).is_some_and(|c| c.leader_id.term == self.term);
        if !self.t.is_multiple_of(TURN) || !own_term {
            return;
        }
        let splices = [splice(self.case)];
        let contact = &mut v.contact;
        let named = (self.core).name(&Harness, contact, &splices, self.target, now);
        let (verdicts, _) = self.core.judge(contact, now);
        let departures = (self.core).depart(&Harness, contact, &splices, self.term, now);
        for entry in named.into_iter().chain(verdicts).chain(departures) {
            let step = match &entry.body {
                Body::Baseline { key, .. } => Some(Rolled::Named(key[0])),
                Body::Departure(d) => Some(Rolled::Granted(d.voter as usize - 1)),
                _ => None,
            };
            let at = self.t - ORIGIN;
            self.out.steps.extend(step.map(|s| (at, s)));
            self.append(Some(entry));
        }
    }

    /// The case's roll: moves the set where it goes, departs the next slot
    /// as the StatefulSet controller does, and makes what else the case
    /// has happen.
    fn roll(&mut self, roll: Roll) {
        let Some(since) = self.t.checked_sub(ORIGIN + roll.at_ms * MS) else {
            return;
        };
        if self.to == 1 && self.then == roll.then {
            self.to = 2;
        }
        if roll.lost_ms.is_some_and(|at| since == at * MS) {
            self.lose();
        }
        let engines = self.config.len() - usize::from(self.case.witness);
        let slots = self.config[..engines].to_vec();
        let up = |sim: &Self, v: usize, for_ms: u64| {
            let voter = &sim.voters[v];
            !voter.gone
                && !voter.leaving
                && sim.t < voter.last_ready + UNREADY
                && voter.ready_at.is_some_and(|at| sim.t >= at + for_ms * MS)
        };
        if let Some((_, then)) = self.then.filter(|(at, _)| since >= at * MS) {
            let new = slots.iter().copied().find(|&v| self.voters[v].key == 2);
            let new = new.filter(|&v| up(self, v, 0));
            let ready = slots.iter().filter(|&&v| up(self, v, 0)).count();
            let budget = match self.case.witness {
                true => 1,
                false => engines / 2 + 1,
            };
            match (then, new) {
                (Then::To(key), _) => self.to = key,
                (Then::Evict, Some(v)) if ready > budget => self.leave(v, Class::Eviction),
                (Then::Crash, Some(v)) => self.voters[v].gone = true,
                _ => return self.replace_next(roll, &slots, up),
            }
            self.then = None;
        }
        self.replace_next(roll, &slots, up);
    }

    /// The controller's step: none while a slot is away; a voter that is
    /// not ready is replaced if its revision is not the roll's, and waited
    /// for otherwise; then the last slot of another revision goes.
    fn replace_next(
        &mut self,
        roll: Roll,
        slots: &[usize],
        up: impl Fn(&Self, usize, u64) -> bool,
    ) {
        if (slots.iter()).any(|&v| self.voters[v].gone || self.voters[v].leaving) {
            return;
        }
        let old = |v: &usize| self.voters[*v].key != self.to;
        let down = |v: &&usize| !up(self, **v, roll.min_ready_ms);
        let next = match slots.iter().rfind(down) {
            Some(v) => Some(v).filter(|v| old(v)),
            None => slots.iter().rfind(|v| old(v)),
        };
        if let Some(&v) = next {
            self.leave(v, Class::Roll);
        }
    }

    /// Voter `v` gets its SIGTERM, and classifies its departure as `class`,
    /// or as unknown once the API did not answer within the budget.
    fn leave(&mut self, v: usize, class: Class) {
        self.voters[v].leaving = true;
        self.voters[v].contact.depart(None, false);
        let (after, class) = match self.away() {
            Some(_) => (CLASSIFY_BUDGET, Class::Unknown),
            None => (0, class),
        };
        self.departs.push(Depart {
            voter: v,
            at_ms: (self.t + after - ORIGIN) / MS,
            class,
        });
    }

    /// For how long the API has not answered.
    fn away(&self) -> Option<u64> {
        let roll = self.case.roll?;
        self.t
            .checked_sub(ORIGIN + (roll.at_ms + roll.away_ms?) * MS)
    }

    /// The leader falls silent: a voter whose log is as new as any is
    /// elected after an election timeout, or once one campaigns
    /// ([`Case::drawn_once`]).
    fn lose(&mut self) {
        self.elect = None;
        self.succession = false;
        let timeout = match self.case.drawn_once {
            true => 0,
            false => self.rng.range(300, 600),
        };
        self.silent_until = Some(self.t + timeout * MS);
    }

    /// Elects after a leader fell silent, an engine that stays before one
    /// that departs or the witness.
    fn succeed(&mut self) {
        if self.silent_until.is_none() && self.voters[self.leader].gone {
            self.lose();
        }
        let Some(at) = self.silent_until.filter(|&at| self.t >= at) else {
            return;
        };
        let campaigns = self.campaigns(at);
        if self.case.drawn_once && campaigns.is_none() {
            return;
        }
        let voters = &self.voters;
        let newest = |v: usize| voters[v].log.values().next_back().map(|e| e.log_id);
        let mut to = self.config.clone();
        to.retain(|&v| !voters[v].gone && v != self.leader);
        let rank = |&v: &usize| {
            let c = &voters[v].contact;
            let first = self.case.drawn_once && campaigns == Some(v);
            (first, newest(v), c.role() == Role::Engine, !c.departs())
        };
        to.sort_by_key(|v| std::cmp::Reverse(rank(v)));
        to.extend((!voters[self.leader].gone).then_some(self.leader));
        // With every voter stopped, nobody is elected yet.
        let Some(&first) = to.first() else { return };
        self.silent_until = None;
        self.out
            .steps
            .push((self.t - ORIGIN, Rolled::Elected(first)));
        self.elect = Some(Elect {
            at_ms: (self.t - ORIGIN) / MS,
            voters: to,
        });
    }

    /// Starts the departures whose time came, and steps every departing
    /// voter's drain: a departing leader goes silent once a successor
    /// caught up, which schedules an election; a voter that leaves is gone,
    /// and replaced if the case says so.
    fn depart(&mut self) {
        let start = self.t - ORIGIN;
        while let Some(i) = self.departs.iter().position(|d| start >= d.at_ms * MS) {
            let d = self.departs.remove(i);
            let set = Set {
                role: self.voter_role(d.voter),
                two_plus_w: self.case.witness,
                grace: depart::grace(self.case.witness),
                skew: 40 * MS,
            };
            let voter = &mut self.voters[d.voter];
            let now = voter.local(self.t);
            let produces = self.case.roll.is_none() || voter.contact.peer_produces(now);
            voter.contact.depart(Some(d.class), d.class.gated());
            voter.drain = Some(Drain::new(d.class, d.class.hands_over(produces), set, now));
        }
        for v in 0..self.voters.len() {
            let leads = v == self.leader && self.silent_until.is_none();
            let voter = &self.voters[v];
            if voter.drain.is_none() || voter.gone {
                continue;
            }
            let now = voter.local(self.t);
            let contact = &voter.contact;
            let successor = contact.has_successor(now);
            let other_set = self.config.iter().any(|&u| {
                self.voters[u].contact.role() != contact.role()
                    && contact.in_contact(u as NodeId + 1, now)
            });
            if leads && voter.drain.as_ref().unwrap().class().hands_over(true) {
                self.voters[v].silence.depart();
                self.hand_over(now);
            }
            let voter = &mut self.voters[v];
            let seen = Seen {
                leads,
                departure: voter.contact.departure(),
                other_set,
                successor,
            };
            let drain = voter.drain.as_mut().unwrap();
            let step = drain.step(seen, now);
            voter.contact.depart(Some(drain.class()), drain.gated());
            if let Some(a) = voter.contact.departure().filter(|d| d.1).map(|d| d.0) {
                self.out.departed_ms[v] = Some((a - ORIGIN) / MS);
            }
            if let Step::Leave(_) = step {
                voter.gone = true;
                let after = self.case.roll.map(|r| r.replace_ms);
                if let Some(after) = after.or(self.case.replace_ms) {
                    self.replacing.push((self.t + after * MS, v, None));
                }
            }
        }
        let gone = self.config.iter().filter(|&&v| self.voters[v].gone);
        self.out.gone_at_once = self.out.gone_at_once.max(gone.count());
    }

    /// The leader hands over by silence once an engine voter that may take
    /// the lead caught up.
    fn hand_over(&mut self, now: u64) {
        let voter = &self.voters[self.leader];
        let (contact, last) = (&voter.contact, voter.last());
        let successor = contact.has_successor(now);
        let caught_up = self.config.iter().copied().find(|&u| {
            let id = u as NodeId + 1;
            self.acked[u] == last && contact.successor(id, now) && contact.in_contact(id, now)
        });
        let silence = &mut self.voters[self.leader].silence;
        let lapsed = silence.lapse(now, depart::hand_over(600));
        let quiet = (silence.observe(true, successor, caught_up.is_some())).or(lapsed);
        if quiet == Some(true) && self.succession {
            self.elect = None;
            self.succession = false;
        }
        if quiet != Some(false) {
            self.quiet_since = None;
            return;
        }
        let since = *self.quiet_since.get_or_insert(self.t);
        if self.elect.is_some() {
            return;
        }
        let to = match self.case.drawn_once {
            true => self.campaigns(since).map(|u| (u, 0)),
            false => caught_up.map(|u| (u, self.rng.range(300, 600))),
        };
        if let Some((u, timeout)) = to {
            self.succession = true;
            let mut voters = vec![u];
            voters.extend(self.config.iter().filter(|&&x| x != u));
            self.elect = Some(Elect {
                at_ms: (self.t - ORIGIN) / MS + timeout,
                voters,
            });
        }
    }

    /// The voter that campaigns by now and wins, the leader silent since
    /// `since`: its election is on, its log as new as any, and the leader
    /// lease and the election timeout it drew at its start passed.
    fn campaigns(&self, since: u64) -> Option<usize> {
        let there = || (self.config.iter().copied()).filter(|&v| !self.voters[v].gone);
        let newest = there().map(|v| self.voters[v].last_id()).max()?;
        let timeout = |v| Rng::new(mix(self.case.seed, v as u64)).range(300, 600);
        there()
            .filter(|&v| v != self.leader && self.voters[v].elects)
            .filter(|&v| self.voters[v].last_id() == newest)
            .map(|v| (since + (600 + timeout(v)) * MS, v))
            .filter(|c| self.t >= c.0)
            .min()
            .map(|c| c.1)
    }

    /// Amid a roll a diverged voter leaves once its resync `Departure`
    /// applies, and a new incarnation of its revision joins; one that leads
    /// hands over first.
    fn rejoin(&mut self, roll: Roll) {
        for v in self.config.clone() {
            let voter = &mut self.voters[v];
            let now = voter.local(self.t);
            if voter.gone {
                continue;
            }
            let diverged = voter.contact.diverged() && voter.contact.committing_donor(now);
            voter.silence.diverge(diverged);
            let last_sound = voter.contact.departs_last_sound(now);
            voter.silence.last_sound(last_sound);
            let leader = Some(self.leader as NodeId + 1);
            voter.silence.follow(leader, now, depart::hand_over(600));
            if let Some(on) = voter.silence.elect() {
                voter.elects = on;
            }
            if voter.leaving {
                continue;
            }
            if v == self.leader {
                if self.silent_until.is_none() {
                    self.hand_over(now);
                }
            } else if voter.contact.resynced(now) {
                voter.gone = true;
                let key = Some(voter.key);
                (self.replacing).push((self.t + roll.replace_ms * MS, v, key));
            }
        }
    }

    /// Replaces each voter that left once its replacement's time came: a
    /// new voter of its role and a fresh id installs the leader's
    /// snapshot, and takes its place in the configuration at every voter.
    fn replace(&mut self) {
        // A joiner is seeded and swapped in by an engine that leads.
        let leader = &self.voters[self.leader];
        let led = !leader.gone && leader.contact.role() == Role::Engine;
        if self.case.roll.is_some() && (!led || self.silent_until.is_some()) {
            return;
        }
        while let Some(i) = self.replacing.iter().position(|r| self.t >= r.0) {
            let (_, old, revision) = self.replacing.remove(i);
            let v = self.voters.len();
            let role = self.voter_role(old);
            let mut voter = new_voter(self.case, &mut self.rng, v, role);
            voter.term = self.term;
            if self.case.roll.is_some() {
                voter.identify(revision.unwrap_or(self.to), self.case.roll);
            }
            self.voters.push(voter);
            self.acked.push(0);
            self.out.committed_by.push(0);
            self.out.departed_ms.push(None);
            self.out.last_ms.push(None);
            self.out.joined_ms.push(Some((self.t - ORIGIN) / MS));
            for slot in &mut self.config {
                if *slot == old {
                    *slot = v;
                }
            }
            let config = config_of(&self.config);
            for &u in &self.config {
                self.voters[u].contact.set_config(config.clone(), &[]);
            }
            self.install_into(v, 50 * MS, None);
        }
    }

    fn voter_role(&self, v: usize) -> mfdk_replica::report::Role {
        self.voters[v].contact.role()
    }

    fn leader(&mut self) {
        if self.stalled(self.leader, Part::Control).is_some() || self.silent_until.is_some() {
            return;
        }
        if self.voters[self.leader].silence.handing_over() {
            if self.t.is_multiple_of(2 * MS) {
                self.replicate();
            }
            return;
        }
        self.grant();
        if self.case.roll.is_some() {
            // A witness names nothing and hands over once an engine holds
            // its log.
            let l = &self.voters[self.leader];
            if l.contact.role() == Role::Witness {
                let (now, last) = (l.local(self.t), l.last());
                let takes =
                    |&v: &usize| self.acked[v] == last && l.contact.successor(v as NodeId + 1, now);
                // Else [`Silence`] hands over, as in its process.
                if !self.case.drawn_once && self.config.iter().any(takes) {
                    self.lose();
                } else if self.t.is_multiple_of(2 * MS) {
                    self.replicate();
                }
                return;
            }
            self.turn();
        }
        let case = self.case;
        let start = self.t - ORIGIN;
        if let Some(i) = self.raises.iter().position(|r| start >= r.at_ms * MS) {
            let r = self.raises.remove(i);
            self.change(r.to);
        }
        if let Some(n) = self.name.take_if(|n| start >= n.at_ms * MS) {
            self.name_first(n.first);
        }
        while let Some(&(at, apply)) = case.stamps.get(self.explicit.len()) {
            if start < at * MS {
                break;
            }
            let stamped = self.stamp(Some(ORIGIN + apply * MS), None);
            self.explicit.push(stamped);
        }
        self.resize();
        while (case.presses.get(self.presses.len())).is_some_and(|&at| start >= at) {
            self.press();
        }
        if let Some(i) = (self.cancels.iter()).position(|c| start >= c.at_ms * MS) {
            let c = self.cancels.remove(i);
            let of = self.explicit[c.of].1;
            self.stamp(Some(ORIGIN + c.apply_ms * MS), Some(of));
        }
        if let Some(i) = self.flows.iter().position(|f| start >= f.at_ms * MS) {
            let f = self.flows.remove(i);
            self.flow(f.apply_ms);
        }
        if self.t.is_multiple_of(MS) {
            if case.faults.is_some() || case.halts_ms.is_some() {
                self.faults();
            }
            self.decide();
            if case.roll.is_none() {
                self.name();
            }
        }
        if self.t >= self.next_stamp {
            self.stamp(None, None);
            self.next_stamp = self.t + self.rng.range(case.every / 2, case.every * 3 / 2);
        }
        if self.t.is_multiple_of(2 * MS) {
            self.replicate();
        }
    }

    fn contact(&mut self, v: usize) {
        let local = self.voters[v].local(self.t);
        if self.stalled(v, Part::Commit).is_none() {
            let voter = &mut self.voters[v];
            for e in std::mem::take(&mut voter.commits) {
                let raw = e.raw();
                let body = match &raw.payload {
                    EntryPayload::Normal(body) => Some(&body[..]),
                    _ => None,
                };
                voter.commands.apply(e.log_id, body).unwrap();
                let held = voter.snapshot.as_ref().map_or(0, |s| s.0);
                let due = (self.case.snapshot_every).is_some_and(|n| e.log_id.index >= held + n);
                if due && voter.commands.sound() {
                    voter.snapshot = Some((e.log_id.index, voter.commands.encode()));
                }
                voter.contact.follow(Change::Committed(&raw), local);
                voter.note_late();
            }
        }
        let voter = &mut self.voters[v];
        let last = voter.log.get(&voter.committed).map(|e| e.log_id);
        if self.t >= voter.installing
            && voter
                .contact
                .known_commit()
                .is_some_and(|k| last >= Some(k))
        {
            voter.contact.set_joined(local);
        }
        if local < self.voters[v].next_period {
            return;
        }
        self.voters[v].next_period += PERIOD;
        if self.stalled(v, Part::Contact).is_some() {
            return;
        }
        let steps = self.stalled(v, Part::Clock).is_some();
        let replays = self.stalled(v, Part::Replay).is_some();
        let starts = self.stalled(v, Part::Start).is_some();
        let voter = &mut self.voters[v];
        for (_, (r, at)) in std::mem::take(&mut voter.inbox) {
            voter.contact.fold(&r, at, local);
        }
        if steps {
            voter.contact.clock_step(local);
        }
        if replays {
            voter.contact.replaying(local);
        }
        if starts {
            voter.contact.set_processed(None, None);
        }
        let mut out = vec![];
        voter.contact.period(local, |to, r| {
            out.push((to as usize - 1, Box::new(r.clone())))
        });
        voter.note_late();
        // As the exchange thread does. A timeline still diverged diverges
        // the voter again on its next tick.
        if voter.contact.rebuild(local) && !voter.commands.diverged() {
            voter.diverged_at = None;
        }
        if self.case.roll.is_some() {
            voter.contact.ask_resync(local);
        }
        for (to, r) in out {
            self.send(v, to, Msg::Report(r));
        }
    }

    fn ticks(&mut self, v: usize) {
        if self.stalled(v, Part::Decide).is_some()
            || self.stalled(v, Part::Replay).is_some()
            || self.stalled(v, Part::Start).is_some()
            || self.t < self.voters[v].installing
            || !(self.t - ORIGIN).is_multiple_of(self.case.look)
        {
            return;
        }
        let case = self.case;
        loop {
            let voter = &mut self.voters[v];
            let now = voter.local(self.t);
            let i = voter.next_tick;
            let (start, end) = (case.start(i), case.start(i + 1));
            let due = end + voter.contact.timing(start).m;
            if now < due + case.compute {
                return;
            }
            let Some(&state) = voter.reads.get(&i) else {
                return;
            };
            let faults = |ms| start >= ORIGIN + ms * MS;
            let here = case.halts_alone.is_none_or(|alone| alone == v);
            if !voter.faulted && here && case.halts_ms.is_some_and(faults) {
                voter.faulted = true;
                voter
                    .commands
                    .halt(mfdk_replica::decide::Stage::Process, start, None);
            }
            voter.contact.set_fault(voter.commands.fault());
            // The runtime's lane hands over no tick the commands halt, and
            // tells that it withholds it.
            if case.halts_ms.is_some() && voter.commands.halts(start) {
                voter.contact.set_halted();
                let tick = Tick {
                    output: 0,
                    index: i,
                    start,
                    end,
                    due,
                };
                withhold::halted(&mut voter.contact, &tick, case.compute);
                if voter.over.0 == 0 {
                    voter.over.1 = start;
                }
                voter.over.0 += 1;
                voter.reads.remove(&i);
                voter.next_tick += 1;
                self.out.withheld += 1;
                continue;
            }
            // As the runtime's decider: the state from before a processed
            // tick goes.
            if !voter.commands.halts(start) {
                voter.commands.processed(start);
            }
            voter.contact.set_processed(Some(end), None);
            let state = match start < ORIGIN + case.hidden_ms * MS {
                true => 0,
                false => state,
            };
            // The tick thread swaps a reset's state in, built or not, and
            // closes the hand-off.
            if voter.reset == Some(i) && voter.join.take().is_some() {
                voter.states.clear();
            }
            let joining = voter.join.is_some();
            let missed = |o: &Input| o.missed.contains(&(v, i));
            let missed = case.input.as_ref().is_some_and(missed);
            let fed = match (&case.input, missed) {
                (None, _) => 0,
                (Some(_), true) => mix(voter.fed, u64::MAX),
                (Some(_), false) => mix(voter.fed, i),
            };
            let digest = case.digest(v, i, &mut voter.grain);
            let grain = voter.grain.map_or(0, |g| g + 1);
            let suspect = |o: &Input| o.suspect.contains(&(v, i));
            let suspect = case.input.as_ref().is_some_and(suspect);
            // What the tick computes from: the commands' state and its read.
            let taken = match (&case.input, &case.outage) {
                (Some(_), _) if suspect => mix(state, u64::MAX - 1 - v as u64),
                (Some(_), _) if missed => mix(state, u64::MAX),
                (Some(_), _) => mix(state, i),
                (_, Some(_)) => mix(state, grain),
                _ => state,
            };
            let before = match voter.reset == Some(i) {
                true => 0,
                false => voter.signal,
            };
            let signal = mix(before, taken);
            let content = match case.input {
                _ if case.class3.is_some() => signal,
                Some(ref o) if o.stateless => taken,
                Some(_) => mix(state, fed),
                None => taken,
            };
            let content = match case.roll {
                Some(_) => mix(content, u64::from(computes(case.roll, voter.key))),
                None => content,
            };
            let wrong = case.input.iter().flat_map(|o| &o.wrong);
            let mut wrong = wrong.filter(|(w, ticks, _)| *w == v && ticks.contains(&i));
            let content = wrong.next().map_or(content, |w| mix(content, w.2));
            let digest = voter.commands.digest(start, digest);
            let absolute = case.index(i);
            let boundary = Harness.time_of(case.rate, splice(case).switch_at(absolute));
            if !case.hands_over() && !case.unhashed && digest == 0 && voter.unit <= i && !joining {
                voter.unit = i + 1;
                voter.contact.record_unit(unit(absolute, content));
            }
            let completed = case.completes(i);
            let rank = |contact: &Contact, start| match case.outage {
                Some(_) => v as u8,
                None => contact.rank(start),
            };
            let computed = Computed {
                tick: Tick {
                    output: 0,
                    index: i,
                    start,
                    end,
                    due,
                },
                k: 0,
                digest,
                read: voter.commands.read_at(start),
                may_commit_through: !suspect && voter.contact.built(),
                rank: rank(&voter.contact, start),
                // As the runtime's reducer: the state installed is past it.
                halted: start < voter.loaded_at || voter.commands.halts(start),
                // As the runtime's decider: without the set's state it diverges.
                diverged: voter.commands.diverged() || !voter.contact.built(),
                clock_verified: voter.contact.clock_verified(now),
                unit: completed
                    .filter(|_| !joining && !case.unhashed)
                    .map(|(u, first)| withhold::Unit::at(u, Harness.time_of(case.rate, first))),
                boundary,
            };
            // As the runtime's decider does with the ticks it was not handed.
            let (over, from) = std::mem::take(&mut voter.over);
            if over > 0 {
                let halts = |t| voter.commands.halts(t);
                withhold::passed_over(&mut voter.contact, &computed, over, from, now, halts);
            }
            // As the runtime's decider does where no output is hashed.
            if case.unhashed && !joining {
                let contact = &mut voter.contact;
                contact.set_joined(now);
                if contact.withdrawn().is_some() && !contact.diverged() {
                    contact.set_shadow(true);
                }
            }
            let decision = match i < voter.decided {
                true => Some(Decision::Withheld),
                false => withhold::step(&mut voter.contact, &computed, now),
            };
            let Some(decision) = decision else {
                // As the runtime's decider does with the ticks it was handed.
                let mut grain = voter.grain;
                for j in voter.reads.range(i + 1..).map(|(&j, _)| j) {
                    let (start, end) = (case.start(j), case.start(j + 1));
                    let due = end + voter.contact.timing(start).m;
                    if now < due + case.compute {
                        break;
                    }
                    let switch = splice(case).switch_at(case.index(j));
                    let later = Computed {
                        tick: Tick {
                            index: j,
                            start,
                            end,
                            due,
                            ..computed.tick
                        },
                        digest: (voter.commands).digest(start, case.digest(v, j, &mut grain)),
                        read: voter.commands.read_at(start),
                        rank: rank(&voter.contact, start),
                        halted: start < voter.loaded_at || voter.commands.halts(start),
                        may_commit_through: true,
                        unit: None,
                        boundary: Harness.time_of(case.rate, switch),
                        ..computed
                    };
                    withhold::hold_ahead(&mut voter.contact, &later, now);
                }
                return;
            };
            let branch = voter.contact.take_branch();
            // The function's state advances at every tick, whatever became
            // of its output.
            if joining {
                voter.states.insert(i, taken);
            } else {
                voter.signal = signal;
            }
            voter.reads.remove(&i);
            voter.next_tick += 1;
            voter.decided = voter.decided.max(i + 1);
            voter.fed = fed;
            if case.unhashed {
                let unit = completed
                    .map(|(u, first)| withhold::Unit::at(u, Harness.time_of(case.rate, first)));
                if decision == Decision::Withheld && !joining {
                    let units = std::iter::once((0, unit));
                    voter.contact.leave_shadow_unverified(now, units);
                }
            } else if case.hands_over() {
                let contact = &mut voter.contact;
                let commits = decision != Decision::Withheld;
                if commits || contact.shadow() && !contact.version_mismatch(start) {
                    voter.hashed.insert(absolute, (content, commits));
                }
                if let Some((u, first)) = completed {
                    let of = |i| voter.hashed.get(&i).filter(|h| h.1 == commits);
                    // Contents are chained by `mix` too, so mixed in bare they
                    // would cancel the memory out of a page of two ticks.
                    let drawn = |i| Some(Rng::new(of(i)?.0).draw());
                    let hash = (first..=absolute).try_fold(0, |h, i| Some(mix(h, drawn(i)?)));
                    match hash {
                        Some(h) if commits => contact.record_unit(unit(u, h)),
                        Some(h) => contact.record_shadow_unit(unit(u, h)),
                        None => {}
                    }
                    voter.hashed = voter.hashed.split_off(&first);
                }
                if contact.diverged() {
                    self.out.apart.insert(v);
                }
                if case.roll.is_some() {
                    let ready = decision != Decision::Withheld
                        || branch
                            .is_some_and(|b| withhold::for_key_alone(contact, &computed, b, now));
                    contact.set_ready(ready);
                    if ready {
                        voter.ready_at.get_or_insert(self.t);
                        voter.last_ready = self.t;
                    }
                }
            }
            if decision == Decision::Withheld {
                self.out.withheld += 1;
                if start >= ORIGIN + 100 * MS {
                    self.out.withheld_late += 1;
                }
                continue;
            }
            if matches!(&decision, Decision::Through(s) if !s.is_empty()) {
                self.out.through += 1;
            }
            if case.outage.is_some() && !case.unhashed && digest != 0 {
                voter.contact.record_unit(unit(absolute, content));
            }
            self.out.committed += 1;
            self.out.committed_by[v] += 1;
            self.out.committers.entry(i).or_default().push(v);
            for (n, (_, applied)) in self.presses.iter().enumerate() {
                if applied.is_some_and(|a| a <= i) {
                    let since = self.t - ORIGIN - case.presses[n];
                    self.out.pressed[n].get_or_insert(since);
                }
            }
            self.out.last_ms[v] = Some((start - ORIGIN) / MS);
            if self.installed == Some(v) {
                self.out.after_install += 1;
            }
            match self.contents.get(&i) {
                Some(&(other, s, _)) if s != content => self.out.conflicts.push((i, other, v)),
                Some(_) => {}
                None => {
                    self.contents.insert(i, (v, content, before));
                    self.out.gap_ms = self.out.gap_ms.max((self.t - self.aired) / MS);
                    self.aired = self.t;
                    if case.roll.is_some() {
                        let key = computes(case.roll, voter.key);
                        self.out.keys.insert(case.index(i), key);
                    }
                }
            }
        }
    }
}

/// The command every stamp sends, and its digest.
const SET: &str = "set";
const DIGEST: [u8; 32] = [1; 32];

/// The compatibility key every engine voter reports.
const KEY: [u8; 32] = [1; 32];

/// A command timeline before the first entry, with [`SET`] enabled.
fn commands() -> Commands {
    let known = BTreeMap::from([(SET.to_owned(), DIGEST)]);
    let mut c = Commands::new(known, [0; 32], Default::default());
    let enable = Logged {
        e_ns: 0,
        floor_ns: 0,
        body: Body::EnableCommands(vec![(SET.to_owned(), DIGEST)]),
    };
    c.apply(id(0, 0, 0), Some(&enable.encode().unwrap()))
        .unwrap();
    c
}

/// The leader's core at the start of a term, with the case's lead: no
/// slack is reported to it that would raise its own. The lead keeps its
/// distance to the least one where the case raises the timing.
fn core(case: &Case) -> Leader {
    let first = case.timing.lead_min();
    if !case.presses.is_empty() {
        let lead = Lead::new(&Harness, case.rate, first);
        return Leader::new(lead, Default::default());
    }
    let raised = case.raises.iter().map(|r| r.to.lead_min());
    let above = (case.lead_ticks * case.tau()).saturating_sub(first);
    let least = raised.fold(first, u64::max) + above;
    let lead = Lead::new(&Harness, case.rate, least);
    Leader::new(lead, Default::default())
}

/// Where the case's output may switch keys.
fn splice(case: &Case) -> Splice {
    let block = case.block();
    Splice::new(0, case.rate, block.unwrap_or(1), block.is_some())
}

/// The record of a tick as one whole unit.
fn unit(unit: u64, hash: u64) -> UnitRecord {
    UnitRecord {
        output: 0,
        unit,
        hash,
        fingerprint: 0,
        whole: true,
    }
}

/// The configuration of the voters `voters`.
fn config_of(voters: &[usize]) -> Config {
    let ids = voters.iter().map(|&v| v as NodeId + 1);
    let mut config = Config::default();
    config.sets.push(heapless::Vec::from_iter(ids)).unwrap();
    config
}

/// Voter `v` of `role`, its clock offset, unless the case gives it, 0 for
/// one voter and for the others drawn within g less 1 ms, for the delay, of
/// that one: each verifies its clock with it, and two can be nearly 2g apart.
fn new_voter(case: &Case, rng: &mut Rng, v: usize, role: Role) -> Voter {
    let mut contact = Contact::new(v as NodeId + 1, role, case.timing);
    if role == Role::Engine {
        contact.set_built(true, false);
        contact.set_stateless(case.class3.is_none());
    }
    let g = case.timing.g;
    let offset = case.offsets.get(v).copied().unwrap_or_else(|| {
        let drawn = rng.range(0, 2 * (g - MS)) as i64 - (g - MS) as i64;
        let middle = v == case.seed as usize % case.voters;
        if middle { 0 } else { drawn }
    });
    let local = ORIGIN.checked_add_signed(offset).unwrap();
    let mut voter = Voter {
        contact,
        offset,
        term: 1,
        next_period: local + rng.range(0, PERIOD - 1),
        inbox: BTreeMap::new(),
        log: BTreeMap::new(),
        commits: vec![],
        committed: 0,
        next_tick: 0,
        over: (0, 0),
        decided: 0,
        commands: commands(),
        snapshot: None,
        replayed: None,
        next_read: 0,
        state: 0,
        reads: BTreeMap::new(),
        late: Default::default(),
        diverged_at: None,
        installing: 0,
        loaded_at: 0,
        resets: 0,
        faulted: false,
        unit: 0,
        grain: None,
        signal: 0,
        reset: None,
        fed: 0,
        hashed: BTreeMap::new(),
        states: BTreeMap::new(),
        join: None,
        drain: None,
        silence: Silence::new(case.drawn_once && role == Role::Witness),
        elects: true,
        process: 0,
        gone: false,
        key: 1,
        leaving: false,
        ready_at: None,
        last_ready: 0,
    };
    voter.identify(1, case.roll);
    voter
}

/// Runs `case` and returns what it produced. The same case always
/// produces the same outcome.
pub fn run(case: &Case) -> Outcome {
    assert!(
        case.outage.is_none() || case.input.is_none(),
        "an outage and an input folded into the state in one case"
    );
    assert!(
        case.roll.is_none() || case.outage.is_none(),
        "a roll and an outage in one case"
    );
    let mut rng = Rng::new(case.seed);
    let count = case.voters.max(case.resize.map_or(0, |r| r.to));
    let members: Vec<usize> = (0..count).collect();
    let mut config = config_of(&members[..case.voters]);
    config.id = case.resize.map(|_| id(0, 0, 0));
    let learners: Vec<_> = (case.voters..count).map(|v| v as NodeId + 1).collect();
    let engines = case.voters - usize::from(case.witness);
    let voters = (0..count)
        .map(|v| {
            let role = if v < engines || v >= case.voters {
                Role::Engine
            } else {
                Role::Witness
            };
            let mut voter = new_voter(case, &mut rng, v, role);
            voter.contact.set_config(config.clone(), &learners);
            voter
        })
        .collect();
    let mut sim = Sim {
        case,
        rng,
        t: ORIGIN,
        voters,
        queue: BTreeMap::new(),
        sent: 0,
        leader: 0,
        term: 1,
        elect: case.elect.clone(),
        acked: vec![0; count],
        floor: 0,
        next_stamp: ORIGIN,
        raises: case.raises.clone(),
        name: case.name,
        explicit: vec![],
        named: false,
        cancels: case.cancels.clone(),
        flows: case.flows.clone(),
        commands: 0,
        presses: vec![],
        core: core(case),
        contents: BTreeMap::new(),
        aired: ORIGIN,
        install: case.install,
        installed: None,
        resized: vec![],
        departs: case.departs.clone(),
        granted: vec![],
        succession: false,
        quiet_since: None,
        config: members,
        replacing: vec![],
        starting: vec![],
        to: 1,
        target: None,
        then: case.roll.and_then(|r| r.then),
        silent_until: None,
        out: Outcome {
            committed_by: vec![0; count],
            departed_ms: vec![None; count],
            last_ms: vec![None; count],
            joined_ms: vec![None; count],
            pressed: vec![None; case.presses.len()],
            ..Outcome::default()
        },
    };
    let end = ORIGIN + case.run_ms * MS;
    while sim.t < end {
        for &(v, at_ms) in case.input.iter().flat_map(|i| &i.crashes) {
            sim.voters[v].gone |= sim.t >= ORIGIN + at_ms * MS;
        }
        for &(v, at_ms) in &case.diverge {
            if sim.t == ORIGIN + at_ms * MS {
                sim.voters[v].contact.diverge();
            }
        }
        sim.stop();
        if case.hands_over() || sim.voters[sim.leader].gone {
            sim.succeed();
        }
        if let Some(roll) = case.roll {
            sim.roll(roll);
        }
        sim.elect();
        sim.install();
        sim.depart();
        if let Some(roll) = case.roll {
            sim.rejoin(roll);
        }
        sim.replace();
        sim.deliver();
        sim.leader();
        for v in 0..sim.voters.len() {
            sim.contact(v);
        }
        for v in 0..sim.voters.len() {
            if sim.voters[v].contact.role() == Role::Engine {
                sim.resync(v);
                sim.read(v);
                sim.join(v);
                sim.ticks(v);
            }
        }
        sim.t += STEP;
    }
    let mut unresolved = std::collections::BTreeSet::new();
    for v in &sim.voters {
        unresolved.extend(v.late.iter().map(|id| id.index));
        // An entry decided or applied by every voter is no longer known.
        let held = |id: LogId<NodeId>| {
            let known = v.contact.known().iter().find(|k| k.log_id == id);
            let stored = v.log.get(&id.index).is_some_and(|e| e.log_id == id);
            match v.late.contains(&id) {
                true => Some(Held::Unresolved),
                false => known.map(|k| k.held).or(stored.then_some(Held::InTime)),
            }
        };
        sim.out
            .explicit
            .push(sim.explicit.iter().map(|&(id, _)| held(id)).collect());
    }
    sim.out.unresolved = unresolved.len() as u64;
    let engines = || (sim.voters.iter()).filter(|v| v.contact.role() == Role::Engine);
    sim.out.all_diverged = engines().all(|v| v.contact.diverged() || v.commands.diverged());
    sim.out.gap_ms = sim.out.gap_ms.max((end - sim.aired) / MS);
    if case.class3.is_some() {
        let ticks = || sim.contents.iter();
        let jumps = ticks()
            .zip(ticks().skip(1))
            .filter(|((i, a), (j, b))| *i + 1 != **j || a.1 != b.2);
        sim.out.jumps = jumps.map(|(_, (&j, _))| j).collect();
    }
    sim.out.leader = sim.leader;
    sim.out
}
