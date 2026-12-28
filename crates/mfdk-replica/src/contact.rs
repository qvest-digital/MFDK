//! The contact exchange's core: what a voter learns from the reports it
//! receives and from its own log, whether a tick passed the fence, and the
//! reports it sends.
//!
//! [`Contact`] reads no clock and does no I/O: every call takes `now`, the
//! voter's own TAI time in ns. The contact thread drives it in real time,
//! and the simulation in `mfdk-sim` with a seeded clock. Once built, it does
//! not allocate while the configuration and the number of entries it knows
//! stay within their capacities.

use heapless::Vec as Fixed;
use mfdk_time::IndexMath;
use mfdk_time::window::{Histogram, MEASURED, Window};
use openraft::{EntryPayload, LogId, Membership};
use serde::{Deserialize, Serialize};

use crate::decide::Seen;
use crate::depart::{Class, Departing, Departure};
use crate::observe::{Requirement, required_margin};
use crate::report::{
    Config, Echo, Heard, INPUTS, Ids, InputRecord, Kind, Listed, Names, Own, PortRecord, RUNS,
    Report, Role, Run, SLACK, Silent, Slack, Standing, UNITS, UnitRecord,
};
use crate::store::Change;
use crate::withhold::{Branch, Unit};
use crate::{Member, NodeId};

/// The report period p, in ns.
pub const PERIOD: u64 = 1_000_000;

/// The least w any voter's measurements require
/// ([`Contact::required_w`]), in ns: two periods and 2 ms.
pub const LEAST_WINDOW: u64 = 2 * PERIOD + 2_000_000;

/// How much of the margin a voter is waited for before it is held silent,
/// in ns: a voter held silent in error withholds the ticks due meanwhile.
const PATIENCE: u64 = 2_000_000;

/// How long a peer's record of an NMOS port counts after it arrived, ns.
/// A restart shorter than this is no engine lost to a monitor.
pub const PORT_HELD: u64 = 2_000_000_000;

/// Reports whose send time stays known for echoes: 2 s of periods.
const SENT: usize = 2048;

/// Entries known at once without allocating: the pending set and one
/// report's listing.
const KNOWN: usize = 4096 + crate::report::LISTED;

/// The entries this voter is done with that it keeps to list. A voter that
/// lacks more of them is told that some are left out, so it withholds.
const SETTLED: usize = 1024;

/// The leaders whose last stored entry is kept. A voter that forgot one
/// withholds until its commit index reaches what a peer left out.
const TAILS: usize = 8;

/// Tick statuses held without allocating. A status stays until its
/// `until`, `D + w + 2g` past its tick's `due + K`, so an output keeps
/// `(D + w + 2g) / tau + 1` at most: 29 at the design's values (D 10 ms,
/// w 6 ms, g 6 ms) and 1 ms ticks, so 256 hold eight such outputs. More
/// allocate; none is dropped before its `until`.
const TICKS: usize = 256;

/// The bucket width of the contact measurements, in ns.
const BUCKET: u64 = 50_000;

/// The width of the first buckets of the log-scale arrival windows, in ns:
/// they span 4.096 s, and a requirement past that is alarmed.
const ARRIVAL_BUCKET: u64 = 1_000_000;

/// The clock exchanges kept per peer for its offset estimate.
const EXCHANGES: usize = 128;

/// The rank orders held at once: the first naming of each key a snapshot
/// keeps, and as many reorderings after them.
const ORDERS: usize = 2 * crate::observe::KEYS;

/// The `Departure` entries held at once: one per voter of a joint
/// configuration.
const DEPARTURES: usize = 2 * crate::report::MEMBERS;

/// The timings held: past them the oldest goes once a later one applies.
const TIMINGS: usize = 16;

/// The changes of timing a voter remembers a peer to have.
const TIMED: usize = 4;

/// How long a clock exchange places a peer's clock, on the monotonic clock
/// in ns. The clocks drift apart by less than a step in it.
const PLACED: u64 = 1_000_000_000;

/// How long what this voter told of a peer it dropped is kept for the peer
/// alone, in ns ([`Contact::told_floor`]): past it, a report the peer sent by
/// then has arrived or counts no more ([`plausible`]).
const DROPPED: u64 = 2_000_000_000;

/// The least time between two resets of a voter's memory, in ns
/// ([`Contact::ask_reset`]): with reads missed all the time, the output
/// pauses for one no more often.
pub(crate) const RESET_EVERY: u64 = 60_000_000_000;

/// How long a voter without a memory hears of no engine that has one before it
/// starts from the initial one, in ns ([`Contact::ask_first`]): longer than an
/// engine that stands still for a moment, whose memory is the set's.
const NO_DONOR: u64 = 1_000_000_000;

/// How long past M and the reach of a fence point
/// ([`Contact::fence_reach`]) an earlier configuration is kept once a later one
/// committed, in ns: longer than a tick is held. A tick held longer still
/// is withheld ([`Contact::in_force`]).
const EARLIER: u64 = 1_000_000_000;

/// Whether a report sent at `sent_at` that arrived at `received_at`, each
/// on its own voter's clock, counts for the fence and against a silence.
/// One sent by a clock over 1 s ahead counts for neither: else its sender,
/// once lost, could not be counted silent until the others' clocks reach
/// that time.
fn plausible(sent_at: u64, received_at: u64) -> bool {
    sent_at <= received_at.saturating_add(1_000_000_000)
}

/// The set's timing values, in ns: contact window w, clock guard g, hold
/// D, margin M, and the lead cap.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    pub w: u64,
    pub g: u64,
    pub d: u64,
    pub m: u64,
    pub cap: u64,
}

impl Timing {
    /// The apply guard `w + 2g`: an entry's apply deadline is its apply
    /// point less this.
    pub fn guard(&self) -> u64 {
        self.w + 2 * self.g
    }

    /// The least stamping lead `c + M + w + 2g`.
    pub fn lead_min(&self) -> u64 {
        crate::observe::COMMIT_NS + self.m + self.guard()
    }

    /// Each value the larger of this timing's and `other`'s.
    pub fn max(self, other: Timing) -> Timing {
        Timing {
            w: self.w.max(other.w),
            g: self.g.max(other.g),
            d: self.d.max(other.d),
            m: self.m.max(other.m),
            cap: self.cap.max(other.cap),
        }
    }

    /// A voter not heard for this long is held silent: w + D, and up to
    /// 2 ms of M more. A voter lost just before the fence point of a tick
    /// under this timing is so still held silent by the tick's bound,
    /// `M + D` past its end.
    pub fn silence(&self) -> u64 {
        self.w + self.d + self.m.min(PATIENCE)
    }
}

/// Whether a replica knew an entry's commit by the entry's apply deadline
/// on its own clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    /// Known, not committed here yet, its deadline not yet passed.
    Awaited,
    /// This replica's own log committed it before its deadline. A commit
    /// known from a peer's report alone does not count: the reducer applies
    /// what its own log committed.
    InTime,
    /// Its deadline passed first, or it was first learned at or after it.
    Unresolved,
}

/// An entry with an apply point that this replica knows of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Known {
    pub log_id: LogId<NodeId>,
    pub apply_ns: u64,
    pub held: Held,
    /// Whether this replica stores the entry; one only listed to it does
    /// not.
    pub stored: bool,
    /// The timing the entry changes to, from its apply point.
    pub raise: Option<Timing>,
    /// Whether a peer listed it as a change of timing: not stored here, it
    /// has no `raise` yet.
    pub retimes: bool,
    /// Whether it was restored at a restart with its apply point passed:
    /// it is awaited until its commit is known, past its deadline too.
    pub restored: bool,
}

/// One four-timestamp exchange with a peer: the peer's clock less this
/// voter's, and the round trip less the time the peer held the report,
/// in ns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Exchange {
    offset: i64,
    rtt: u64,
    /// This voter's clock reading when it sent the report.
    at: Option<mfdk_time::Reading>,
}

/// A report this voter sent: its seq, its send time, and the clock reading
/// it was sent on.
#[derive(Clone, Copy)]
struct Sent {
    seq: u64,
    at: u64,
    reading: Option<mfdk_time::Reading>,
}

/// What this voter told of a peer it dropped, and its age then.
#[derive(Clone, Copy)]
struct Dropped {
    id: NodeId,
    heard_through: u64,
    silent_at: u64,
    age: u64,
}

/// A report outside this log can answer a restart vote and identify
/// the configuration of a prospective member, but cannot fence a tick.
struct RestartPeer {
    echo: Echo,
    role: Role,
    config_hash: Option<[u8; 32]>,
}

struct Peer {
    id: NodeId,
    /// The configured slot its `Hello` names.
    slot: Option<String>,
    restart: Option<RestartPeer>,
    last: Option<Report>,
    /// When `last` arrived.
    rx_at: u64,
    /// The highest `sent_at` of a report of the peer that arrived, on the
    /// peer's clock; 0 for none.
    heard_through: u64,
    /// The latest instant at which this voter held the peer silent as it
    /// built a report, or committed a tick through on its silence. It never
    /// falls, also when this voter's clock steps back; 0 for none.
    silent_at: u64,
    /// The highest echo counted as a round trip.
    echoed: u64,
    rtt: Window,
    /// The latest exchanges, oldest first, since the last clock step on
    /// either side.
    exchanges: Fixed<Exchange, EXCHANGES>,
    /// The peer's newest clock step it reported.
    stepped_at: Option<u64>,
    /// The newest changes of timing the peer reported it follows, by their
    /// key in [`Contact::timings`], and when it first did.
    timed: Fixed<((u64, u64), u64), TIMED>,
    /// Its newest record of each NMOS port this voter has too, and when it
    /// arrived.
    ports: Vec<(u64, PortRecord)>,
    /// How far it had processed as it first reported itself diverged, `None`
    /// while it does not: it withholds every later tick.
    diverged_from: Option<u64>,
    /// How far it had processed as a report first showed an entry decided
    /// that it had held unresolved, or [`Peer::unseen`] committed there: the
    /// decision can diverge it on its next tick.
    settling: Option<u64>,
    /// The newest decision its log has yet to commit on an entry no report
    /// showed committed there: it can hold that entry unresolved. At first
    /// what this voter had committed as it entered the peer, which can hold
    /// one.
    unseen: Option<LogId<NodeId>>,
    /// The end of the last tick it told committed that this voter withheld.
    on_air_to: Option<u64>,
}

impl Peer {
    fn silent(&self, now: u64, silence: u64) -> bool {
        self.last.is_none() || self.rx_at + silence <= now
    }
}

/// One tick's status on this voter, as its reports carry it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Status {
    output: u16,
    index: u64,
    kind: Kind,
    digest: u64,
    /// What [`Contact::apart`] was when the status was set.
    apart: u64,
    rank: u8,
    silence: Ids,
    /// Past this instant every other voter has decided the tick.
    until: u64,
    end: u64,
    /// The voter resumed since, so its state is the set's whatever a peer
    /// committed for the tick.
    settled: bool,
    /// The peers whose reports showed that they withheld it.
    told: Ids,
}

/// A tick this voter withheld over a read that failed or repeated a grain,
/// until it is known whether a peer committed it on other inputs.
#[derive(Clone, Debug)]
struct BadRead {
    tick: Tick,
    digest: u64,
    /// Past this instant every other voter has decided the tick.
    until: u64,
    /// The peers that withheld it too.
    withheld: Ids,
}

/// A tick of one output: its index, its range and its due time, TAI ns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tick {
    pub output: u16,
    pub index: u64,
    pub start: u64,
    pub end: u64,
    pub due: u64,
}

/// What the other engine voters' statuses say of a tick this voter holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Evidence {
    /// Every other engine voter gave evidence: it commits through,
    /// counting the silence of these voters.
    Through(Ids),
    /// Another engine voter committed it with another digest, or committed
    /// it through on this voter's silence.
    Withhold,
    /// Not yet.
    Wait,
}

/// A committed rank order: from when it applies, the order, the key and
/// versions of its first, and whether this voter learned it past its
/// deadline.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Order {
    at: u64,
    ids: Ids,
    key: [u8; 32],
    versions: crate::report::Versions,
    late: bool,
}

impl Order {
    fn new(at: u64, named: &crate::baseline::Named, late: bool) -> Order {
        let ids = &named.order[..named.order.len().min(crate::report::MEMBERS * 2)];
        Order {
            at,
            ids: Fixed::from_slice(ids).unwrap_or_default(),
            key: named.key,
            versions: named.versions,
            late,
        }
    }

    /// Whether `other` is the same order at the same apply point, however
    /// this voter learned either.
    fn same(&self, other: &Order) -> bool {
        (self.at, &self.ids, self.key, self.versions)
            == (other.at, &other.ids, other.key, other.versions)
    }

    fn named(&self) -> crate::baseline::Named {
        crate::baseline::Named {
            order: self.ids.to_vec(),
            key: self.key,
            versions: self.versions,
        }
    }
}

/// What the reducer takes into a tick it reads ([`Contact::read`]).
pub struct Read {
    /// Whether the read is noted. If not, the tick must be withheld.
    pub noted: bool,
    /// The index of the last entry known committed.
    pub committed: u64,
    /// The indices of the entries held unresolved.
    pub unresolved: std::vec::Vec<u64>,
    /// The margin M in force at the tick's start.
    pub m: u64,
}

impl Read {
    /// Whether the reducer holds back the commands of the entry at `index`.
    pub fn holds_back(&self, index: u64) -> bool {
        index > self.committed || self.unresolved.contains(&index)
    }
}

/// One voter's side of the contact exchange.
pub struct Contact {
    me: NodeId,
    own: Own,
    /// The timing in force from each (apply point, log index), in order.
    timings: Vec<((u64, u64), Timing)>,
    /// Each value the largest any timing the set entered had, as far as
    /// this voter's log and snapshots tell.
    largest: Timing,
    /// The (apply point, log index) keys whose ticks the reducer may have
    /// read before a lowering took effect there, and the guard until then.
    lowered: Vec<(std::ops::Range<(u64, u64)>, u64)>,
    /// The latest start of a tick the reducer may have read before this
    /// voter installed a snapshot.
    read_before_install: Option<u64>,
    /// The ticks the reducer may have read before an entry that applies there
    /// committed here past its deadline, or a decision that takes a command
    /// back, from the first start to the last: another voter may commit them
    /// with other content.
    doubted: Option<(u64, u64)>,
    /// The last decision this voter stores that takes a command back. It has
    /// no apply point a report could list, so a voter whose log may lack it
    /// is told so as with `unlisted_through`.
    taken_back: Option<LogId<NodeId>>,
    /// The latest start of a tick the reducer read.
    read: Option<u64>,
    config: Config,
    /// The configurations the log held before `config`, oldest first, each
    /// with this voter's age when a later one was known committed: until
    /// then it may still be the set's. The fence and a silence count them
    /// for a while ([`Contact::in_force`]). `u64::MAX` until the age is read
    /// again, so none seems older than it is.
    earlier: Vec<(Config, Option<u64>)>,
    /// The configurations in force up to this age are not all known;
    /// `u64::MAX` as in `earlier`.
    forgotten: Option<u64>,
    /// `CLOCK_MONOTONIC_RAW` as last read ([`Contact::wake`]), in ns: no step
    /// of the TAI clock changes it.
    age: u64,
    /// When the last [`Contact::period`] ran.
    period_at: u64,
    learners: Ids,
    /// How the newest configuration names each addressee's slot, by the
    /// addressee's node id.
    names: Fixed<(NodeId, Names), DEPARTURES>,
    /// The node ids of the other slots of the instance, members or not.
    others: Ids,
    addressees: Ids,
    /// The number of this voter's process.
    process: u64,
    seq: u64,
    /// The seq of the last report sent before this voter's clock last
    /// stepped: an echo of it or of an earlier one spans the step.
    stepped_seq: u64,
    /// The seq and send time of each report sent, by seq modulo the length.
    sent: Box<[Sent; SENT]>,
    /// The first period this voter's clock was verified plus 2g, never
    /// changed after: an earlier process of this voter may have echoed a
    /// report, or stated a silence, up to there.
    started: Option<u64>,
    /// The latest instant told of a peer dropped longer than [`DROPPED`] ago.
    raised: u64,
    dropped: Fixed<Dropped, { crate::report::HEARD }>,
    peers: Vec<Peer>,
    /// How many voters the instance holds, this one included.
    slots: usize,
    /// In (apply point, log index) order.
    known: Vec<Known>,
    /// The stored entries this voter is done with, applied or decided,
    /// kept only to be listed to a voter that has not reported them
    /// committed, in the order of `known`: at most [`SETTLED`]. A period
    /// reads them only for a voter that lacks one.
    settled: Vec<Known>,
    /// This voter cannot list every entry up to this index: a snapshot
    /// stands for them, or `settled` was full. A voter that has not
    /// reported them committed is told so, and withholds until its log
    /// holds this one.
    unlisted_through: Option<LogId<NodeId>>,
    /// No index in `settled` is above it.
    settled_last: u64,
    /// The index every counted voter had committed when `settled` was
    /// last pruned.
    pruned: Option<u64>,
    committed: Option<LogId<NodeId>>,
    /// The last entry this voter's log holds of each of the newest leaders
    /// it stored entries of, in log order.
    tails: Fixed<LogId<NodeId>, TAILS>,
    floor: Option<u64>,
    /// The start of a `Restart` that holds commands: from when this voter
    /// stores one until it or an engine peer it hears reports itself
    /// built at or after that start.
    restart: Option<u64>,
    slack: Fixed<Slack, SLACK>,
    slack_dropped: u64,
    jitter: Window,
    ticks: Vec<Status>,
    /// The function state differs from what the log decided: every tick
    /// is withheld until a resync.
    diverged: bool,
    /// How far it had processed as it diverged, as [`Peer::diverged_from`].
    diverged_from: Option<u64>,
    /// A decision contradicted the command timeline, as the last tick
    /// decided found it: only a resync replaces that state.
    contradicted: bool,
    /// [`Contact::set_halted_alone`].
    halted_alone: bool,
    /// As [`Peer::settling`], of this voter.
    settling: Option<u64>,
    /// The unit and the log index of the committed verdict that diverged
    /// this voter, while it is diverged and a verdict did.
    diverged_by: Option<(u64, u64)>,
    /// The engines a committed verdict agreed with, since the last that
    /// named them diverged or they reported their state unbuilt or
    /// diverged.
    verified: Ids,
    /// The committed rank orders by apply point: the newest, and the first
    /// of each key's before them ([`Contact::forget_order`]).
    baselines: Fixed<Order, ORDERS>,
    /// The newest namings this voter's log holds, committed or not, in log
    /// order ([`Contact::take_naming`]).
    namings: Fixed<(LogId<NodeId>, Order), ORDERS>,
    /// Slack records the other voters reported, for the leader's lead.
    slack_in: Fixed<(NodeId, Slack), { 2 * SLACK }>,
    /// This voter's newest unit hashes, oldest first.
    units: Fixed<UnitRecord, UNITS>,
    /// This voter's newest hashes of units of ticks it withheld in shadow,
    /// oldest first: compared to resume it, and in no report.
    shadow_units: Fixed<UnitRecord, UNITS>,
    /// When this voter's join was seen done: its log applied through the
    /// newest commit it knew.
    joined: Option<u64>,
    /// The log indices of the entries that build the lane while it is
    /// not built: each is held in time only once the lane is built by its
    /// apply deadline.
    building: Vec<u64>,
    /// Per output, the end of the latest tick this voter withheld outside
    /// shadow, or else the start of the first tick of that output it
    /// reported in shadow: a unit of the output that started before it is
    /// not wholly this voter's. Each output keeps its own, since the first
    /// ticks of outputs of different tick lengths start apart; past
    /// [`UNITS`] outputs, one allocates.
    withheld_end: Vec<(u16, u64)>,
    /// The end of the newest tick this voter's state may hold other than
    /// the set's ([`Contact::missed`]), 0 once it resumed: no unit begun
    /// before it, of any output, resumes the voter.
    missed_end: u64,
    /// The end of the newest tick this voter computed from a read that
    /// failed and that did not go on air ([`Contact::misread`]), 0 when its
    /// memory holds none.
    misread_end: u64,
    bad_reads: Vec<BadRead>,
    /// The start of the tick from which this voter's memory is the
    /// function's initial one, until it decides that tick: `u64::MAX` while
    /// asked for ([`Contact::ask_reset`]) and not placed yet.
    reset: Option<u64>,
    /// Since the last reset: a naming that applied before says nothing of
    /// this voter's memory.
    memory_from: u64,
    /// The start of the tick the state was taken at last
    /// ([`Contact::took_state`]).
    taken_at: u64,
    /// When this voter asked for a reset last.
    reset_asked: Option<u64>,
    /// Since when no engine heard of has a memory, this voter included.
    no_donor: Option<u64>,
    /// The state itself is in doubt, not only unproven as one just taken
    /// from a donor is: with no output hashed, only another one ends that.
    lost: bool,
    /// The component carries nothing from tick to tick.
    stateless: bool,
    /// The units this voter, withdrawn or in shadow, decided before it
    /// recorded them or before a peer that committed them reported them,
    /// as (output, tick, unit, committers), oldest first. The committers
    /// are the peers seen committing the tick at the decision or since,
    /// kept because a peer's status of the tick leaves its reports. Each
    /// record and each report folded compares them again.
    awaited: Fixed<(u16, u64, Unit, Ids), UNITS>,
    /// Computing and hashing, committing nothing, until a unit's hash
    /// equals a committed one or a rank order names this voter first. Set
    /// by the caller, by a hand-off of the set's state
    /// ([`Contact::took_state`]), or by a naming of this voter's key that
    /// ends its version mismatch and names another first.
    shadow: bool,
    /// This voter's view of each input, for its reports.
    inputs: Fixed<InputRecord, INPUTS>,
    /// This voter's record of each of its NMOS ports, and the one its next
    /// report carries.
    ports: Vec<PortRecord>,
    port_turn: usize,
    /// How late each of this voter's inputs became readable after its
    /// tick, by input.
    arrivals: Vec<(u16, Window)>,
    /// The last clock reading of [`Contact::wake`] with a narrow bracket.
    reading: Option<mfdk_time::Reading>,
    /// The last reading's bracket was too wide to tell whether the clock
    /// stepped: it is not verified.
    unsure: bool,
    /// The voters the log judged with a clock off the others'.
    clock_out: Ids,
    /// A digest of the revision this voter's pod runs.
    revision: Option<u64>,
    /// What the restart rules read of this voter, for its reports.
    standing: Standing,
    /// This voter departs, for its reports.
    departing: Option<Departing>,
    /// The `Departure` entries this voter's log holds for voters of its
    /// newest configuration, and whether each committed.
    departures: Fixed<(LogId<NodeId>, Departure, bool), DEPARTURES>,
    /// The voters whose scale-in `Departure` committed in this voter's
    /// log, kept once the configuration no longer names them.
    scaled_in: Ids,
    /// The last entry of the newest snapshot this voter's store holds.
    snapshot_index: Option<u64>,
    /// The fault this voter halted on, for its reports.
    fault: Option<crate::report::Fault>,
    /// The branch of [`crate::withhold::step`] that decided a tick last.
    branch: Option<Branch>,
    out: Box<Report>,
}

/// As [`Contact::applied_here`] of the voter that sent `r`. A full
/// unresolved list may leave the entry out, so it counts for nothing.
fn applied_there(r: &Report, index: u64, apply_ns: u64) -> bool {
    r.committed.is_some_and(|c| c.index >= index)
        && r.own.processed.is_some_and(|p| p >= apply_ns)
        && r.unresolved.len() < crate::report::UNRESOLVED
        && !r.unresolved.contains(&index)
}

impl Contact {
    /// A voter `me` of `role`, under `timing` from the start of the log.
    ///
    /// ```
    /// use mfdk_replica::contact::{Contact, Timing};
    /// use mfdk_replica::report::Role;
    /// let timing = Timing { w: 8_000_000, g: 6_000_000, d: 10_000_000, m: 0, cap: 80_000_000 };
    /// let contact = Contact::new(1, Role::Engine, timing);
    /// // With no configuration, no tick passes the fence.
    /// assert!(!contact.passed(0, 20_000_000, 30_000_000, 40_000_000));
    /// ```
    pub fn new(me: NodeId, role: Role, timing: Timing) -> Contact {
        let mut timings = Vec::with_capacity(TIMINGS + 1);
        timings.push(((0, 0), timing));
        Contact {
            me,
            own: Own {
                role,
                ..Own::default()
            },
            timings,
            largest: timing,
            lowered: Vec::new(),
            read_before_install: None,
            doubted: None,
            taken_back: None,
            read: None,
            config: Config::default(),
            earlier: Vec::with_capacity(8),
            forgotten: None,
            age: 0,
            period_at: 0,
            learners: Ids::new(),
            names: Fixed::new(),
            others: Ids::new(),
            addressees: Ids::new(),
            process: 0,
            seq: 0,
            stepped_seq: 0,
            sent: Box::new(
                [Sent {
                    seq: 0,
                    at: 0,
                    reading: None,
                }; SENT],
            ),
            started: None,
            raised: 0,
            dropped: Fixed::new(),
            peers: Vec::with_capacity(crate::report::HEARD),
            slots: 1,
            known: Vec::with_capacity(KNOWN),
            settled: Vec::with_capacity(SETTLED),
            unlisted_through: None,
            tails: Fixed::new(),
            settled_last: 0,
            pruned: None,
            committed: None,
            floor: None,
            restart: None,
            slack: Fixed::new(),
            slack_dropped: 0,
            jitter: Window::new(BUCKET, 0),
            ticks: Vec::with_capacity(TICKS),
            diverged: false,
            diverged_from: None,
            contradicted: false,
            halted_alone: false,
            settling: None,
            diverged_by: None,
            verified: Ids::new(),
            slack_in: Fixed::new(),
            baselines: Fixed::new(),
            namings: Fixed::new(),
            units: Fixed::new(),
            shadow_units: Fixed::new(),
            joined: None,
            building: Vec::new(),
            withheld_end: Vec::with_capacity(UNITS),
            missed_end: 0,
            misread_end: 0,
            bad_reads: Vec::with_capacity(TICKS),
            reset: None,
            memory_from: 0,
            taken_at: 0,
            reset_asked: None,
            no_donor: None,
            lost: false,
            stateless: false,
            awaited: Fixed::new(),
            shadow: false,
            inputs: Fixed::new(),
            ports: Vec::new(),
            port_turn: 0,
            arrivals: Vec::with_capacity(INPUTS),
            reading: None,
            unsure: false,
            clock_out: Ids::new(),
            revision: None,
            standing: Standing::default(),
            departing: None,
            departures: Fixed::new(),
            scaled_in: Ids::new(),
            snapshot_index: None,
            fault: None,
            branch: None,
            out: Box::default(),
        }
    }

    /// The contact core of a singleton: a configuration of one engine,
    /// itself, with no peer.
    pub fn alone(me: NodeId, timing: Timing) -> Contact {
        let mut contact = Contact::new(me, Role::Engine, timing);
        let mut voters = Fixed::new();
        let _ = voters.push(me);
        let mut config = Config::default();
        let _ = config.sets.push(voters);
        contact.set_config(config, &[]);
        contact
    }

    /// The configuration this voter starts from or a snapshot brings, and
    /// its learners, in place of every one before; the log's own follow
    /// through [`Contact::follow`]. The voter reports to every other member
    /// and learner of the newest; excluded from both, it stops reporting. A
    /// peer that is neither leaves, with what was heard of it, so a
    /// replaced member's slot goes to its replacement.
    pub fn set_config(&mut self, config: Config, learners: &[NodeId]) {
        self.earlier.clear();
        self.configure(config, learners);
    }

    fn configure(&mut self, config: Config, learners: &[NodeId]) {
        self.learners = learners
            .iter()
            .copied()
            .take(self.learners.capacity())
            .collect();
        // A voter removed before its A keeps its own, so it still withholds
        // from A and leaves once it committed.
        self.departures
            .retain(|(_, d, _)| d.voter == self.me || config.contains(d.voter));
        self.config = config;
        self.address();
    }

    /// This voter's log holds the configuration `membership` at `id`, after
    /// the ones it held before.
    fn configured(&mut self, id: LogId<NodeId>, membership: &Membership<NodeId, Member>) {
        if self.config.id >= Some(id) {
            return;
        }
        let before = std::mem::take(&mut self.config);
        if before.id.is_some() {
            self.earlier.push((before, None));
        }
        let (config, learners) = config_of(Some(id), membership);
        self.configure(config, &learners);
    }

    /// Takes `age` as this voter's, and as when each configuration replaced
    /// since the last call was.
    fn grow_to(&mut self, age: u64) {
        self.age = self.age.max(age);
        let replaced = self.earlier.iter_mut().filter_map(|(_, u)| u.as_mut());
        for at in replaced.chain(&mut self.forgotten) {
            *at = (*at).min(self.age);
        }
    }

    /// Drops the earlier configurations replaced longer than `keep` ago.
    fn forget_configs(&mut self, keep: u64) {
        let past = self.age.saturating_sub(keep);
        let forgotten = &mut self.forgotten;
        self.earlier.retain(|&(_, until)| {
            let goes = until.is_some_and(|u| u < past);
            if goes {
                *forgotten = until.max(*forgotten);
            }
            !goes
        });
    }

    /// How the newest configuration names each addressee's slot, by the
    /// addressee's node id; an addressee not given is `Unnamed`.
    pub fn set_names(&mut self, names: impl IntoIterator<Item = (NodeId, Names)>) {
        self.names.clear();
        for n in names.into_iter().take(self.names.capacity()) {
            let _ = self.names.push(n);
        }
    }

    /// The node ids of the incarnations running the instance's other slots,
    /// as their `Hello`s name them. The voter reports to each of them as
    /// well, in a configuration or not, so a slot that restarted on an
    /// empty store hears and is heard by the others.
    pub fn set_booking(&mut self, others: &[NodeId]) {
        self.others = others
            .iter()
            .copied()
            .take(self.others.capacity())
            .collect();
        self.address();
    }

    fn address(&mut self) {
        let config = &self.config;
        let named = config.contains(self.me) || self.learners.contains(&self.me);
        let members = config.sets.iter().flatten().chain(&self.learners);
        let mut to = Ids::new();
        for &id in members.filter(|_| named).chain(&self.others) {
            if id != self.me && !to.contains(&id) {
                let _ = to.push(id);
            }
        }
        for i in 0..self.peers.len() {
            if !to.contains(&self.peers[i].id) {
                self.drop_told(i);
            }
        }
        self.peers.retain(|p| to.contains(&p.id));
        for &id in &to {
            self.peer_mut(id);
        }
        self.addressees = to;
    }

    /// Keeps what this voter told of the peer at `i`, which leaves, for a new
    /// entry of it.
    fn drop_told(&mut self, i: usize) {
        let p = &self.peers[i];
        let told = Dropped {
            id: p.id,
            heard_through: p.heard_through,
            silent_at: p.silent_at,
            age: self.age,
        };
        if self.dropped.is_full() {
            let oldest = self.dropped.remove(0);
            self.raise_told(oldest);
        }
        let _ = self.dropped.push(told);
    }

    fn raise_told(&mut self, d: Dropped) {
        self.raised = self.raised.max(d.heard_through).max(d.silent_at);
    }

    /// The instant below which this voter tells no peer how long it heard it
    /// or that it held it silent, since it may not know: an earlier process
    /// of it, or an entry it dropped, did. `None` until its clock was
    /// verified once: it then states no silence, and its echoes count for no
    /// fence.
    fn told_floor(&self) -> Option<u64> {
        Some(self.started?.max(self.raised))
    }

    /// This voter ran long before the test starts.
    #[cfg(test)]
    pub(crate) fn long_verified(&mut self) {
        self.started = Some(0);
    }

    /// This voter departs, of `class` once classified; `gated` while it
    /// waits at the gate. Its reports say so from now on.
    pub fn depart(&mut self, class: Option<Class>, gated: bool) {
        let committed = matches!(self.departure(), Some((_, true)));
        self.departing = Some(Departing {
            class,
            gated,
            committed,
        });
    }

    /// This voter's log holds `departure` at `log_id`, committed or not. Its
    /// own is dropped once committed if a former process asked for it.
    pub fn note_departure(&mut self, log_id: LogId<NodeId>, departure: Departure, committed: bool) {
        match self.departures.iter_mut().find(|(id, ..)| *id == log_id) {
            Some(held) => held.2 |= committed,
            None => {
                if self.departures.is_full() {
                    self.departures.remove(0);
                }
                let _ = self.departures.push((log_id, departure, committed));
            }
        }
        let own = departure.voter == self.me;
        let ended = departure.ended(self.departing);
        if let (true, true, Some(d)) = (committed, own && !ended, self.departing.as_mut()) {
            d.committed = true;
        }
        if committed && departure.class == Class::ScaleIn {
            self.scale_in(departure.voter);
        }
        if own && ended {
            self.departures.retain(|(id, _, c)| *id != log_id || !*c);
        }
    }

    /// Whether `voter`, granted a departure of `class`, last reported
    /// itself back from it ([`Departure::ended`]).
    pub fn back(&self, voter: NodeId, class: Class) -> bool {
        let departure = Departure {
            voter,
            class,
            apply_ns: 0,
        };
        departure.ended(self.departing_of(voter).map(|(d, _)| d))
    }

    /// The voters whose `unknown` `Departure` committed and that did not
    /// scale in: the leader reads the StatefulSet's `spec.replicas` for
    /// them, and [`Contact::scale_in`] each whose slot is at or above it,
    /// so such a `Departure` does not stay outstanding and hold every
    /// later gated one.
    pub fn unclassified(&self) -> Vec<NodeId> {
        (self.departures.iter())
            .filter(|(_, d, committed)| *committed && d.class == Class::Unknown)
            .map(|(_, d, _)| d.voter)
            .filter(|v| !self.scaled_in.contains(v))
            .collect()
    }

    /// `voter` scaled in: it is [`Contact::leaving`] from now on.
    pub fn scale_in(&mut self, voter: NodeId) {
        if !self.scaled_in.contains(&voter) {
            if self.scaled_in.is_full() {
                self.scaled_in.remove(0);
            }
            let _ = self.scaled_in.push(voter);
        }
    }

    /// Whether this voter departs.
    pub fn departs(&self) -> bool {
        self.departing.is_some()
    }

    /// This voter's own `Departure`: its apply point A, and whether it
    /// committed.
    pub fn departure(&self) -> Option<(u64, bool)> {
        self.departures
            .iter()
            .filter(|(_, d, _)| d.voter == self.me)
            .map(|&(_, d, committed)| (d.apply_ns, committed))
            .max_by_key(|&(_, committed)| committed)
    }

    /// The voters whose scale-in `Departure` committed, also once the
    /// configuration no longer names them: the leader removes them with
    /// [`crate::membership::next`] and never adds them back.
    pub fn leaving(&self) -> Vec<NodeId> {
        self.scaled_in.to_vec()
    }

    /// Whether the newest configuration names `voter`.
    pub fn member(&self, voter: NodeId) -> bool {
        self.config.contains(voter)
    }

    /// The voters of the newest configuration, each once.
    fn voters(&self) -> Ids {
        let mut ids = Ids::new();
        for &v in self.config.sets.iter().flatten() {
            if !ids.contains(&v) {
                let _ = ids.push(v);
            }
        }
        ids
    }

    /// Whether every other engine voter of the newest configuration, one
    /// at least, last reported departing, none of them for a roll or a
    /// resync, which come back; with `classed`, one that has not classed
    /// its departure yet, which may be either, does not count.
    pub fn all_departing(&self, classed: bool) -> bool {
        let mut others = self
            .voters()
            .into_iter()
            .filter(|&v| v != self.me)
            .filter_map(|v| self.peer(v)?.last.as_ref())
            .filter(|r| r.own.role == Role::Engine)
            .peekable();
        others.peek().is_some()
            && others.all(|r| match r.departing.map(|d| d.class) {
                Some(Some(class)) => !matches!(class, Class::Roll | Class::Resync),
                unclassed => unclassed.is_some() && !classed,
            })
    }

    /// Whether another engine voter not held silent commits and does not
    /// depart.
    pub fn peer_produces(&self, now: u64) -> bool {
        self.produces(now, |_| true)
    }

    /// Whether another engine commits with a verified clock and reports no
    /// failed start check of its own: beside it, one that fails its own is
    /// held unready.
    pub fn start_held_beside(&self, now: u64) -> bool {
        self.produces(now, |peer| {
            peer.clock_verified && peer.start_check != Some(false)
        })
    }

    fn produces(&self, now: u64, of: impl Fn(&Own) -> bool) -> bool {
        self.peers.iter().any(|p| {
            p.last.as_ref().is_some_and(|r| {
                r.own.role == Role::Engine
                    && r.departing.is_none()
                    && !self.silent(p.id, now)
                    && self.committing(&r.own, now)
                    && of(&r.own)
            })
        })
    }

    /// Whether `voter` may take the leadership over by silence: an engine
    /// voter of the newest configuration, not held silent, that neither
    /// departs nor reports itself diverged. A diverged leader hands over to
    /// one that departs too while no `Departure` of it is in the log: a
    /// diverged engine that resyncs takes the leader's state. So does a
    /// witness where no engine stays, since it stamps no `Departure`.
    pub fn successor(&self, voter: NodeId, now: u64) -> bool {
        let to_departing = || {
            let logged = self.departures.iter().any(|(_, d, _)| d.voter == voter);
            let stays = |&v: &NodeId| self.takes_over(v, false, now);
            let witness = self.own.role == Role::Witness;
            !logged && (self.diverged || witness && !self.voters().iter().any(stays))
        };
        self.takes_over(voter, false, now) || self.takes_over(voter, true, now) && to_departing()
    }

    /// Whether `voter` is an engine voter of the newest configuration, not
    /// held silent or diverged, that departs or does not, as `departs`.
    fn takes_over(&self, voter: NodeId, departs: bool, now: u64) -> bool {
        voter != self.me
            && self.config.contains(voter)
            && !self.silent(voter, now)
            && self.peer(voter).is_some_and(|p| {
                p.last.as_ref().is_some_and(|r| {
                    r.own.role == Role::Engine
                        && r.departing.is_some() == departs
                        && !r.own.diverged
                })
            })
    }

    /// Whether a voter of the newest configuration in the other
    /// StatefulSet of a 2 + W set, of the other role, is in contact: the
    /// witness for an engine, an engine for the witness.
    pub fn other_set(&self, now: u64) -> bool {
        self.voters().iter().any(|&v| {
            self.in_contact(v, now)
                && self
                    .peer(v)
                    .and_then(|p| p.last.as_ref())
                    .is_some_and(|r| r.own.role != self.own.role)
        })
    }

    /// Whether any voter may take the leadership over
    /// ([`Contact::successor`]).
    pub fn has_successor(&self, now: u64) -> bool {
        self.voters().iter().any(|&v| self.successor(v, now))
    }

    /// The departure `voter` last reported directly, and its role; this
    /// voter's own for itself.
    fn departing_of(&self, voter: NodeId) -> Option<(Departing, Role)> {
        if voter == self.me {
            return Some((self.departing?, self.own.role));
        }
        let r = self.peer(voter)?.last.as_ref()?;
        Some((r.departing?, r.own.role))
    }

    /// The departures the leader may stamp at `now`, besides the ones in
    /// its log and `granted`, those it stamped that its log may not hold
    /// yet. Every voter of the newest configuration that asks for one,
    /// itself included, and is not held silent gets it at once when it
    /// is not gated. A gated one waits at the departure gate: it passes
    /// only while no `Departure`, for a resync no gated one, is outstanding,
    /// one the log holds, `granted` or this call names, or a voter reports
    /// committed, for a voter the configuration still names, but for a
    /// resync one of a resync overdue (`Contact::overdue`), and, for a
    /// roll or an unknown one, every voter of the newest
    /// configuration is in contact, for a resync the voters it leaves keep
    /// a quorum beside a donor (`Contact::resync_passes`) and no voter
    /// reports departing for another cause, so a roll goes first. Of several
    /// waiting that pass, the witness passes first, else the lowest id;
    /// the others wait behind it. The leader's own request, gated or
    /// not, waits while another voter's is pending or outstanding, so it
    /// departs last: it keeps the log going for the others' replacements,
    /// and the first of them to join takes the leadership over.
    ///
    /// ```text
    /// ungated ------------------------------------------> granted
    /// gated --(none outstanding; roll, unknown: all in contact;
    ///          resync: a quorum without it, a donor)--> one: witness
    ///                                                    first, then
    ///                                                    lowest id
    /// its own, while another asks or is outstanding ----> waits
    /// ```
    pub fn grant(&self, now: u64, granted: &[(NodeId, Class)]) -> Vec<(NodeId, Class)> {
        let voters = self.voters();
        let logged = |v: NodeId| {
            self.departures.iter().any(|(_, d, _)| d.voter == v) || granted.iter().any(|g| g.0 == v)
        };
        // A voter departing for another cause goes first: a resync waits
        // until its slot is swapped in or removed. Only the last engine with
        // a sound state waits for the resync that takes it, until its gate's
        // bound.
        let waits = |v: NodeId, d: Departing| {
            (d.gated || !d.class.is_some_and(Class::gated)) && !logged(v) && self.last_sound(v, now)
        };
        let departs = voters.iter().any(|&v| {
            self.departing_of(v)
                .is_some_and(|(d, _)| d.class != Some(Class::Resync) && !waits(v, d))
        });
        let mut asking = Vec::new();
        for &v in &voters {
            if v != self.me && self.silent(v, now) {
                continue;
            }
            if let Some((d, role)) = self.departing_of(v)
                && let Some(class) = d.class
                && class.requests()
                && !logged(v)
                && !waits(v, d)
                && !(departs && class == Class::Resync)
            {
                asking.push((v, class, d.gated, role));
            }
        }
        let reported = |v: NodeId| {
            let (d, _) = self.departing_of(v)?;
            Some((v, d.class.filter(|_| d.committed)?))
        };
        let outstanding = |class: Class, out: &[(NodeId, Class)]| {
            (self.departures.iter().map(|(_, d, _)| (d.voter, d.class)))
                .chain(granted.iter().chain(out).copied())
                .chain(voters.iter().filter_map(|&v| reported(v)))
                .any(|(v, c)| match class {
                    Class::Resync => c.gated() && voters.contains(&v) && !self.overdue(v, now),
                    _ => voters.contains(&v),
                })
        };
        if (asking.iter()).any(|a| a.0 != self.me || outstanding(a.1, &[])) {
            asking.retain(|a| a.0 != self.me);
        }
        let mut out: Vec<_> = asking.iter().filter(|a| !a.2).map(|a| (a.0, a.1)).collect();
        let passes = |&(v, class, gated, _): &(NodeId, Class, bool, Role)| {
            gated
                && !outstanding(class, &out)
                && match class {
                    Class::Resync => self.resync_passes(v, now),
                    _ => voters.iter().all(|&v| self.in_contact(v, now)),
                }
        };
        let next =
            (asking.iter().filter(|a| passes(a))).min_by_key(|a| (a.3 != Role::Witness, a.0));
        if let Some(a) = next {
            out.push((a.0, a.1));
        }
        out
    }

    pub fn role(&self) -> Role {
        self.own.role
    }

    pub fn set_ready(&mut self, ready: bool) {
        self.own.ready = ready;
    }

    /// What this voter's reports say of itself.
    pub fn own(&self) -> &Own {
        &self.own
    }

    /// This engine's verdict on its own start check, for its reports.
    pub fn set_start_check(&mut self, passes: bool) {
        self.own.start_check = Some(passes);
    }

    /// How many voters the instance holds, this one included: engines and
    /// the witness.
    pub fn set_booked(&mut self, voters: usize) {
        self.slots = voters;
    }

    /// Names the configured slot `slot` that peer `node`'s own `Hello` names.
    pub fn name(&mut self, node: NodeId, slot: &str) {
        if let Some(p) = self.peer_mut(node)
            && p.slot.as_deref() != Some(slot)
        {
            p.slot = Some(slot.to_owned());
        }
    }

    /// This engine's compatibility key, the versions it is built under and
    /// its config hash, for its reports. A witness sets none.
    pub fn set_identity(
        &mut self,
        key: [u8; 32],
        versions: crate::report::Versions,
        config_hash: [u8; 32],
    ) {
        self.own.key = Some(key);
        self.own.versions = Some(versions);
        self.own.config_hash = Some(config_hash);
    }

    /// This engine's config hash alone, for its reports, without a
    /// compatibility key or versions: [`Contact::version_mismatch`] then
    /// finds no mismatch.
    #[cfg(test)]
    pub(crate) fn set_config_hash(&mut self, config_hash: [u8; 32]) {
        self.own.config_hash = Some(config_hash);
    }

    /// Whether `voter` reports this voter's config hash in the newest
    /// `own` heard of it; a witness, which reports none, by its role. A
    /// voter not heard does not, and none does while this voter has no
    /// config hash.
    pub fn same_config(&self, voter: NodeId) -> bool {
        self.heard(voter).is_some_and(|(_, own)| {
            own.role == Role::Witness
                || (own.config_hash.is_some() && own.config_hash == self.own.config_hash)
        })
    }

    /// Whether `voter`, an engine, reports another config hash than this
    /// voter's, or none, in the newest `own` heard of it: an instance of
    /// the function configured otherwise. A voter not heard and a witness,
    /// which reports none, do not, and none does while this voter has no
    /// config hash.
    pub fn other_config(&self, voter: NodeId) -> bool {
        let Some(mine) = self.own.config_hash else {
            return false;
        };
        if let Some(p) = self.peer(voter).and_then(|p| p.restart.as_ref()) {
            return p.role == Role::Engine && p.config_hash != Some(mine);
        }
        (self.heard(voter))
            .is_some_and(|(_, own)| own.role == Role::Engine && own.config_hash != Some(mine))
    }

    /// Whether a later incarnation `voter` may be swapped in for its
    /// slot's earlier one: once heard, and not configured otherwise.
    pub fn swappable(&self, voter: NodeId) -> bool {
        (self.peer(voter).is_some_and(|p| p.restart.is_some()) || self.heard(voter).is_some())
            && !self.other_config(voter)
    }

    /// A digest of the revision this voter's pod runs, for its reports.
    pub fn set_revision(&mut self, revision: u64) {
        self.revision = Some(revision);
    }

    /// The number of this voter's process, set before its first report
    /// ([`crate::store::Store::process`]).
    pub fn set_process(&mut self, process: u64) {
        self.process = process;
    }

    /// The seq of the latest report it sent.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// What the restart rules read of this voter, for its reports.
    pub fn set_standing(&mut self, standing: Standing) {
        self.standing = standing;
    }

    /// Whether this engine's function state is built, and whether it still
    /// fills its inputs' history. A state not built drops the join
    /// ([`Contact::set_joined`]).
    pub fn set_built(&mut self, built: bool, filling: bool) {
        self.own.built = built;
        self.own.filling = filling;
        if !built {
            self.joined = None;
        }
    }

    /// Whether this engine, its state not built, fills it from a copy of a
    /// donor's it took: the set's memory, also once that donor is gone.
    pub fn set_filling(&mut self, filling: bool) {
        self.own.filling = filling;
    }

    pub(crate) fn stateless(&self) -> bool {
        self.stateless
    }

    /// Whether the component carries nothing from tick to tick, so that no
    /// tick it withheld can make a later one wrong.
    pub fn set_stateless(&mut self, stateless: bool) {
        self.stateless = stateless;
    }

    /// The end of the last tick this engine processed, and its p99.99
    /// build time.
    pub fn set_processed(&mut self, processed: Option<u64>, build_ns: Option<u64>) {
        self.own.processed = processed;
        self.own.build_ns = build_ns;
        self.own.replaying = false;
        self.own.halted = false;
        self.halted_alone = false;
    }

    /// This engine is halted and processes no tick, until
    /// [`Contact::set_processed`].
    pub fn set_halted(&mut self) {
        self.own.halted = true;
    }

    /// The fault this engine halted on is its own alone, and it leaves for it:
    /// also while not built ([`Contact::resync`]), until it processes a tick.
    pub fn set_halted_alone(&mut self) {
        self.halted_alone = true;
    }

    /// Whether a counted engine is halted and none processes: each other
    /// one has processed no tick yet.
    fn all_halted(&self, now: u64) -> bool {
        let mut counted = self.counted_own(now).map(|(_, own)| own);
        counted.clone().any(|own| own.halted)
            && counted.all(|own| own.halted || own.processed.is_none())
    }

    /// This engine replays its log at a start and withholds every tick at
    /// `now`. It takes no command before the leader decided those it holds
    /// unresolved, so what applies up to now is final here and counts as
    /// processed. Until [`Contact::set_processed`] it does not count as
    /// committing, nor as having applied a command another engine faulted on.
    pub fn replaying(&mut self, now: u64) {
        self.own.processed = Some(now);
        self.own.replaying = true;
    }

    /// The engines counted at `now`: this voter and every engine it does
    /// not hold silent, by the `own` of each.
    fn counted_own(&self, now: u64) -> impl Iterator<Item = (NodeId, Own)> + Clone + '_ {
        let peers = self.peers.iter().filter_map(move |p| {
            let r = p.last.as_ref()?;
            let engine = r.own.role == Role::Engine && !self.silent(p.id, now);
            engine.then_some((p.id, r.own))
        });
        std::iter::once((self.me, self.own)).chain(peers)
    }

    /// E: the most advanced processed end of the counted engines whose
    /// clock is verified and that no clock verdict judges out, this voter's
    /// by the same rule, each aged by the time since its report arrived. A
    /// processed end is a time on its engine's own clock, so one out of
    /// guard, fenced by a clock step or judged out does not count: a leader
    /// ahead of the others would raise the stamping floor for good. This
    /// voter's own counts all the same while no other does, so that a
    /// leader on its own still stamps, and, once it built its state, while
    /// no other that built its own does, so that the leader stamps past what
    /// the only full state processed while an engine joins.
    ///
    /// While this voter's own counts, E is at least `t - M`, where a tick
    /// that is due at `t` ends, `t` being `now` on the most advanced clock
    /// of this voter and the counted engines: the newest processed end is up
    /// to a tick old, and a command stamped from it, or from a clock behind
    /// an engine's, would have that much less time to reach that engine. Two
    /// verified clocks lie within 2g of each other, so no more is added. M
    /// is the one in force at `t`, so [`largest_from`] counts it from E on
    /// and a floor of E and the least lead stays `c + w + 2g` past `t`,
    /// whatever changes of timing lie between. Where the processed ends
    /// stand still, E runs one lead cap past them, no further, for a
    /// timeline holds what E passed.
    ///
    /// While every counted engine is halted by a fault, `t - M` on the clock
    /// of each stands for its processed end, also where it processed no tick
    /// since it started: their reducers go on and take out what E passes,
    /// and a command stamped in their past would never end the halt. So a
    /// leader whose own clock does not count stamps by its peers'.
    ///
    /// [`largest_from`]: Contact::largest_from
    pub fn estimate(&self, now: u64) -> Option<u64> {
        let halted = self.all_halted(now);
        let m = self.timing(now).m;
        // An engine's end, and where it is halted, its clock `t` less M.
        let end = |own: &Own, t: u64| own.processed.max(halted.then(|| t.saturating_sub(m)));
        let peers = self
            .peers
            .iter()
            .filter(|p| !self.clock_out.contains(&p.id))
            .filter(|p| !self.silent(p.id, now))
            .filter_map(|p| Some((p.id, p.last.as_ref()?, now.saturating_sub(p.rx_at))))
            .filter(|(_, r, _)| r.own.role == Role::Engine && r.own.clock_verified)
            .filter_map(|(id, r, age)| {
                let end = end(&r.own, r.sent_at)?;
                Some((id, end.saturating_add(age), r.own.built))
            });
        let alone = peers.clone().all(|(.., built)| self.own.built && !built);
        let counted = !self.clock_out.contains(&self.me) && self.clock_verified(now);
        let own = end(&self.own, now).filter(|_| counted || alone);
        let e = peers.clone().map(|(_, end, _)| end).max().max(own)?;
        if !counted && !alone {
            return Some(e);
        }
        let offsets = peers.filter_map(|(id, ..)| self.clock_offset(id));
        let ahead = offsets.map(|(o, _)| o).max().unwrap_or(0).max(0) as u64;
        let now = now + ahead.min(2 * self.timing(now).g);
        let t = self.timing(now);
        Some(e.max(now.saturating_sub(t.m).min(e.saturating_add(t.cap))))
    }

    /// Whether every counted engine, this voter included, processed past
    /// `t`, or is halted and holds the entry at `index` unresolved: each has
    /// fixed whether its state applies the entry at `t`. One that processed
    /// no tick yet has not, and neither has a witness.
    pub fn processed_past(&self, index: u64, t: u64, now: u64) -> bool {
        let holds = |id: NodeId| match self.peer(id).and_then(|p| p.last.as_ref()) {
            Some(r) => r.unresolved.contains(&index),
            None => self.unresolved_here().any(|i| i == index),
        };
        self.counted_own(now)
            .all(|(id, own)| own.processed.is_some_and(|p| p >= t) || own.halted && holds(id))
    }

    /// Whether every counted engine, this voter included, processed past
    /// `t` or holds the entry at `index` unresolved: none can still take it
    /// in time. An engine halted by a fault the entry ends does not
    /// process past it while it holds it.
    pub fn processed_or_holding(&self, index: u64, t: u64, now: u64) -> bool {
        let holds = self
            .known
            .iter()
            .any(|k| k.log_id.index == index && k.held == Held::Unresolved);
        let own = holds || self.own.processed.is_some_and(|p| p >= t);
        own && self
            .peers
            .iter()
            .filter(|p| !self.silent(p.id, now))
            .filter_map(|p| p.last.as_ref())
            .filter(|r| r.own.role == Role::Engine)
            .all(|r| r.own.processed.is_some_and(|p| p >= t) || r.unresolved.contains(&index))
    }

    /// L_build: the slowest counted engine's p99.99 build time.
    pub fn build_lead(&self, now: u64) -> u64 {
        self.counted_own(now)
            .filter_map(|(_, own)| own.build_ns)
            .max()
            .unwrap_or(0)
    }

    /// Raises the stamping floor this voter has seen; it never falls.
    pub fn raise_floor(&mut self, floor: u64) {
        self.floor = self.floor.max(Some(floor));
    }

    pub fn floor(&self) -> Option<u64> {
        self.floor
    }

    /// Whether a `Restart` this voter stored holds commands at `now`: no
    /// engine reported itself built at or after its start, neither this
    /// voter nor an engine peer it hears, not held silent. A built report
    /// from before the start is the old group's. A command stamped from
    /// the `Restart`'s append on, before one is built, could apply before
    /// the reset a `Restart` stamped again brings, which drops it after it
    /// was answered, so the leader stamps none until one is built. Once
    /// one is, the `Restart` holds nothing again.
    pub fn restart_unbuilt(&mut self, now: u64) -> bool {
        let Some(start) = self.restart else {
            return false;
        };
        let built = (now >= start && self.own.built)
            || self
                .peers
                .iter()
                .filter(|p| p.rx_at >= start && !self.silent(p.id, now))
                .any(|p| {
                    p.last
                        .as_ref()
                        .is_some_and(|r| r.own.role == Role::Engine && r.own.built)
                });
        if built {
            self.restart = None;
        }
        !built
    }

    /// Queues a slack record for the next period's reports. One that finds
    /// the queue full is dropped and counted.
    pub fn slack(&mut self, slack: Slack) {
        if self.slack.push(slack).is_err() {
            self.slack_dropped += 1;
        }
    }

    /// Takes the slack records the other voters reported since the last
    /// call, with who reported each.
    pub fn take_slack(&mut self) -> std::vec::Vec<(NodeId, Slack)> {
        let taken = self.slack_in.to_vec();
        self.slack_in.clear();
        taken
    }

    /// The slack records dropped because a queue was full.
    pub fn slack_dropped(&self) -> u64 {
        self.slack_dropped
    }

    /// Records how late the period that builds the next reports, starting
    /// at `now`, started.
    pub fn record_jitter(&mut self, ns: u64, now: u64) {
        self.jitter.record(ns, now);
    }

    /// The p99.99 of how late this voter's periods started, `None` until
    /// measured.
    pub fn send_jitter(&self) -> Option<u64> {
        self.jitter.p9999()
    }

    /// Records this voter's hash of a unit for its reports, dropping the
    /// oldest once [`UNITS`] are held, and compares the units it awaits
    /// ([`Contact::await_unit`]) again.
    pub fn record_unit(&mut self, record: UnitRecord) {
        if self.units.is_full() {
            self.units.remove(0);
        }
        let _ = self.units.push(record);
        self.compare_awaited();
    }

    /// Records this voter's hash of a unit of a tick it withheld in
    /// shadow, and compares the units it awaits again. The record is in
    /// no report, so it takes part in no verdict, and it is dropped once
    /// this voter leaves shadow; out of shadow it is not taken. Past
    /// [`UNITS`] the oldest record of a unit not awaited is dropped, and
    /// with every record awaited the new one is: the records of the
    /// awaited units stay until the committers' reports reach them.
    pub fn record_shadow_unit(&mut self, record: UnitRecord) {
        if !self.shadow {
            return;
        }
        if self.shadow_units.is_full() {
            let awaited = |r: &UnitRecord| {
                (self.awaited.iter()).any(|a| a.0 == r.output && a.2.index == r.unit)
            };
            match self.shadow_units.iter().position(|r| !awaited(r)) {
                Some(i) => {
                    self.shadow_units.remove(i);
                }
                None => return,
            }
        }
        let _ = self.shadow_units.push(record);
        self.compare_awaited();
    }

    /// This voter's own record of `unit` of `output`, committed or
    /// withheld in shadow.
    fn own_unit(&self, output: u16, unit: u64) -> Option<&UnitRecord> {
        let of = |u: &&UnitRecord| u.output == output && u.unit == unit;
        self.units
            .iter()
            .find(of)
            .or_else(|| self.shadow_units.iter().find(of))
    }

    /// The record of unit `unit` of `output` from each engine counted at
    /// `now` that has not withdrawn and computes under the key of the
    /// naming in force at `now`, by voter; `None` while one of them has
    /// not reported it. A withdrawn engine, or one of another key,
    /// commits nothing, so its hash takes no part in a verdict, and one
    /// diverged is not named again.
    pub fn unit_records(
        &self,
        output: u16,
        unit: u64,
        now: u64,
    ) -> Option<std::vec::Vec<(NodeId, UnitRecord)>> {
        let of = |r: &&UnitRecord| r.output == output && r.unit == unit;
        let own = (self.own.role == Role::Engine).then_some((self.me, &self.own, &self.units[..]));
        let peers = self
            .peers
            .iter()
            .filter(|p| !self.silent(p.id, now))
            .filter_map(|p| Some((p.id, p.last.as_ref()?)))
            .filter(|(_, r)| r.own.role == Role::Engine)
            .map(|(id, r)| (id, &r.own, &r.units[..]));
        own.into_iter()
            .chain(peers)
            .filter(|(_, own, _)| own.withdrawn.is_none() && !self.other_key(own.key, now))
            .map(|(id, _, units)| Some((id, *units.iter().find(of)?)))
            .collect()
    }

    /// The unit records `voter` holds: this voter's own, or those of its
    /// newest report while it is not held silent.
    pub fn units_by(&self, voter: NodeId, now: u64) -> std::vec::Vec<UnitRecord> {
        if voter == self.me {
            return self.units.to_vec();
        }
        self.peer(voter)
            .filter(|p| !self.silent(p.id, now))
            .and_then(|p| p.last.as_ref())
            .map(|r| r.units.to_vec())
            .unwrap_or_default()
    }

    /// The peers whose newest report carries tick `tick` of `output`
    /// committed.
    fn committers(&self, output: u16, tick: u64) -> Ids {
        let tick = Tick {
            output,
            index: tick,
            start: 0,
            end: 0,
            due: 0,
        };
        let mut ids = Ids::new();
        for p in &self.peers {
            let status = p.last.as_ref().and_then(|r| status_of(r, &tick));
            if status.is_some_and(|s| s.kind == Kind::Committed) {
                let _ = ids.push(p.id);
            }
        }
        ids
    }

    /// The records of unit `unit` of `output` in the newest reports of
    /// `peers`: what a voter withdrawn or in shadow compares its own
    /// record with to resume, `peers` being those that committed the tick
    /// that completes the unit.
    fn records_of<'a>(
        &'a self,
        peers: &'a [NodeId],
        output: u16,
        unit: u64,
    ) -> impl Iterator<Item = &'a UnitRecord> {
        self.peers
            .iter()
            .filter(move |p| peers.contains(&p.id))
            .filter_map(|p| p.last.as_ref())
            .flat_map(|r| r.units.iter())
            .filter(move |u| u.output == output && u.unit == unit)
    }

    /// [`Contact::withheld_end`] of `output`.
    fn withheld_end(&self, output: u16) -> Option<u64> {
        let bound = self.withheld_end.iter().find(|(o, _)| *o == output);
        bound.map(|&(_, e)| e)
    }

    /// What this voter, withdrawn or in shadow, does on `unit`, which
    /// `tick` completes: [`crate::verify::resume`]
    /// on its own record and the records of the peers that committed the
    /// tick. A unit that started before the end of this voter's last
    /// withheld tick waits, and so does one in shadow that started before
    /// the first tick reported there, or any before that tick is reported.
    pub fn unit_resume(&self, tick: &Tick, unit: Unit) -> crate::verify::Resume {
        let committers = self.committers(tick.output, tick.index);
        self.resume_on(tick.output, unit, &committers)
    }

    /// [`Contact::unit_resume`] on the records of `committers`.
    fn resume_on(&self, output: u16, unit: Unit, committers: &[NodeId]) -> crate::verify::Resume {
        match self.compare_on(output, unit, committers) {
            crate::verify::Resume::Diverged if !self.outvoted(output, unit, committers) => {
                crate::verify::Resume::Wait
            }
            r => r,
        }
    }

    /// [`crate::verify::resume`] of this voter's record of `unit` against
    /// the records of `committers`, before [`Contact::outvoted`].
    fn compare_on(&self, output: u16, unit: Unit, committers: &[NodeId]) -> crate::verify::Resume {
        match self.own_unit(output, unit.index) {
            Some(own)
                if unit.start >= self.missed_end
                    && self
                        .withheld_end(output)
                        .map_or(!self.shadow, |e| unit.start >= e) =>
            {
                crate::verify::resume(own, self.records_of(committers, output, unit.index))
            }
            _ => crate::verify::Resume::Wait,
        }
    }

    /// Whether the peers in `committers` that recorded `unit` whole outvote
    /// this voter: they agree with each other and are a strict majority of
    /// the configured engines, or, in a set of two engines, the one is the
    /// baseline in force at the unit and a committed verdict agreed with
    /// it. Short of that a mismatch leaves the voter withdrawn.
    fn outvoted(&self, output: u16, unit: Unit, committers: &[NodeId]) -> bool {
        let peers: std::vec::Vec<(NodeId, u64)> = (self.peers.iter())
            .filter(|p| committers.contains(&p.id))
            .filter_map(|p| {
                let r = p
                    .last
                    .as_ref()?
                    .units
                    .iter()
                    .find(|u| u.output == output && u.unit == unit.index && u.whole)?;
                Some((p.id, r.hash))
            })
            .collect();
        let Some(&(first, hash)) = peers.first() else {
            return false;
        };
        if peers.iter().any(|&(_, h)| h != hash) {
            return false;
        }
        // What is on air is the set's content. A state in shadow is one no
        // unit showed equal to it, so one engine on air outvotes it.
        if self.shadow && !self.stateless && peers.iter().any(|&(id, _)| self.unwithdrawn(id)) {
            return true;
        }
        match self.engines() {
            e if e <= 2 => {
                self.verified(first)
                    && self.baseline_at(unit.start).and_then(|o| o.ids.first()) == Some(&first)
            }
            e => 2 * peers.len() > e,
        }
    }

    /// Whether peer `id` is not withdrawn, by its newest report.
    fn unwithdrawn(&self, id: NodeId) -> bool {
        let last = self.peer(id).and_then(|p| p.last.as_ref());
        last.is_some_and(|r| r.own.withdrawn.is_none())
    }

    /// This voter, withdrawn or in shadow, decided `tick`, which completes
    /// `unit`, while [`Contact::unit_resume`] waited, as it does until this
    /// voter recorded the unit and a peer that committed the tick reported
    /// it. A unit is hashed from what was committed, so only once its tick
    /// is decided, and in shadow a tick is decided at once, before the
    /// committers' reports of it arrive. The unit is kept with the peers
    /// seen committing the tick, and compared again on each record and
    /// each report folded from then on, against the records of every peer
    /// seen committing it by then, until the voter resumes, diverges or
    /// installs a snapshot, or no report can carry it any more: every
    /// peer seen committing it, or with none seen any peer, reports only
    /// newer units of its output. With [`UNITS`] awaited a newer unit
    /// is not kept: the committers' reports carry their newest [`UNITS`]
    /// units, and where those lag this voter's by as many, dropping the
    /// oldest awaited unit for each new one would leave none that a report
    /// reaches. A unit that started before the end of the last withheld
    /// tick, or in shadow before the first tick reported there, is not
    /// kept: that bound never moves earlier, so it would wait for good.
    pub fn await_unit(&mut self, tick: &Tick, unit: Unit) {
        let early = self
            .withheld_end(tick.output)
            .is_some_and(|e| unit.start < e);
        if early || self.awaited.is_full() {
            return;
        }
        let committers = self.committers(tick.output, tick.index);
        let _ = self
            .awaited
            .push((tick.output, tick.index, unit, committers));
    }

    /// Compares every awaited unit with the records of the peers seen
    /// committing it. One that differs diverges this voter, whichever its
    /// place, and only when none differs does one that is equal resume it:
    /// a report that arrives late can carry an equal unit and a newer one
    /// that differs at once. A unit this voter recorded sampled, not
    /// whole, never decides and is dropped, and so is one no report can
    /// carry any more: every peer seen committing it, or with none seen
    /// any peer, reports only newer units of its output.
    fn compare_awaited(&mut self) {
        use crate::verify::Resume;
        let own = self.units.iter().chain(&self.shadow_units);
        let sampled = |&(o, _, u, _): &(u16, u64, Unit, Ids)| {
            own.clone()
                .any(|r| r.output == o && r.unit == u.index && !r.whole)
        };
        let peers = &self.peers;
        let passed = |a: &(u16, u64, Unit, Ids)| {
            let past = |p: &Peer| {
                p.last.as_ref().is_some_and(|r| {
                    let mut of = r.units.iter().filter(|x| x.output == a.0).peekable();
                    of.peek().is_some() && of.all(|x| x.unit > a.2.index)
                })
            };
            match a.3.is_empty() {
                true => peers.iter().any(past),
                false => peers.iter().filter(|p| a.3.contains(&p.id)).all(past),
            }
        };
        self.awaited.retain(|a| !sampled(a) && !passed(a));
        // A unit that differs short of a majority neither diverges the
        // voter nor lets an equal one resume it. Beside an engine that is not
        // withdrawn, a stateless one loses: no verdict names a withdrawn one.
        let (mut resume, mut diverged, mut held) = (None, false, false);
        let mut loses = false;
        for i in 0..self.awaited.len() {
            let (output, tick, unit) = (self.awaited[i].0, self.awaited[i].1, self.awaited[i].2);
            for id in self.committers(output, tick) {
                let seen = &mut self.awaited[i].3;
                if !seen.contains(&id) {
                    let _ = seen.push(id);
                }
            }
            let seen = &self.awaited[i].3;
            match self.compare_on(output, unit, seen) {
                Resume::Resume => {
                    // Its status gone, so are those of the ticks before.
                    let of = |s: &&Status| s.output == output && s.index == tick;
                    let end = self.ticks.iter().find(of).map_or(unit.start, |s| s.end);
                    resume = resume.max(Some(end));
                }
                Resume::Diverged if self.outvoted(output, unit, seen) => diverged = true,
                Resume::Diverged => {
                    held = true;
                    let differs = |p| self.compare_on(output, unit, &[p]) == Resume::Diverged;
                    loses |=
                        self.stateless && seen.iter().any(|&p| self.unwithdrawn(p) && differs(p));
                }
                Resume::Wait => {}
            }
        }
        if diverged {
            self.diverge();
        } else if loses {
            self.loses();
        } else if let Some(end) = resume.filter(|_| !held) {
            self.resume_through(end);
        }
    }

    /// This voter's TAI clock stepped against its monotonic clock at
    /// `now`, on the clock after the step. Every exchange measured so far
    /// is dropped, here and, once the reports carry the step, on every
    /// peer: the voter is clock-unverified until fresh exchanges place it
    /// within g of a majority again.
    pub fn clock_step(&mut self, now: u64) {
        self.own.stepped_at = Some(now);
        self.stepped_seq = self.seq;
        self.own.clock_verified = false;
        for p in &mut self.peers {
            p.exchanges.clear();
        }
    }

    /// The TAI instant after this voter's newest clock step, as its reports
    /// carry it.
    pub fn stepped_at(&self) -> Option<u64> {
        self.own.stepped_at
    }

    /// Takes this voter's clock reading before it decides a tick or builds a
    /// report. TAI moved past `g/2` against the monotonic clock since the
    /// last reading, or since the oldest exchange this voter's clock is
    /// verified with, is a [`Contact::clock_step`] at the reading's TAI
    /// instant: jumps too small to be one add up to one. False for a
    /// reading whose bracket is wider than `g/2`: the clock is not verified
    /// until a narrower one is taken.
    ///
    /// The witness runs no tick, so it forgets the entries applied by then
    /// here, as an engine does at each tick it decides
    /// ([`Contact::forget_through`]).
    pub fn wake(&mut self, reading: mfdk_time::Reading) -> bool {
        self.grow_to(reading.monotonic_before);
        let most = self.timing(reading.tai).g / 2;
        self.unsure = reading.width() > most;
        if self.unsure {
            return false;
        }
        let moved = |at: &mfdk_time::Reading| reading.moved(at) > most;
        let mut stepped = self.reading.as_ref().is_some_and(moved);
        for p in &mut self.peers {
            p.exchanges.retain(|x| {
                x.at.is_none_or(|at| reading.monotonic_before < at.monotonic_before + PLACED)
            });
            stepped |= p.exchanges.iter().filter_map(|x| x.at.as_ref()).any(moved);
        }
        if stepped {
            self.clock_step(reading.tai);
        }
        self.reading = Some(reading);
        if self.own.role == Role::Witness {
            self.forget_through(reading.tai);
        }
        true
    }

    /// The offset of `peer`'s clock against this voter's, from the
    /// exchange of lowest round trip among its last 128, and that
    /// exchange's one-way delay, half its round trip.
    pub fn clock_offset(&self, peer: NodeId) -> Option<(i64, u64)> {
        let p = self.peer(peer)?;
        let best = p.exchanges.iter().min_by_key(|x| x.rtt)?;
        Some((best.offset, best.rtt / 2))
    }

    /// The offset of each voter's clock against this voter's and the most
    /// it may be wrong by ([`Contact::clock_offset`]), for the leader's
    /// clock verdicts: this voter's own, and that of each voter it does not
    /// hold silent and has a full window of exchanges with.
    pub(crate) fn clock_offsets(&self, now: u64) -> std::vec::Vec<(NodeId, i64, u64)> {
        let measured = |v: NodeId| match v == self.me {
            true => Some((v, 0, 0)),
            false => {
                let full = !self.silent(v, now) && self.peer(v)?.exchanges.is_full();
                let (offset, delay) = self.clock_offset(v).filter(|_| full)?;
                Some((v, offset, delay))
            }
        };
        self.voters().into_iter().filter_map(measured).collect()
    }

    /// Whether a committed clock verdict judges `voter` out.
    pub fn clock_out(&self, voter: NodeId) -> bool {
        self.clock_out.contains(&voter)
    }

    /// The sets of voters of the newest configuration, two for a joint one.
    pub(crate) fn voter_sets(&self) -> &[Fixed<NodeId, { crate::report::MEMBERS }>] {
        &self.config.sets
    }

    /// Whether `voter`'s clock lies within g of this voter's: the estimate
    /// plus its one-way delay within g, so that two voters within g of a
    /// third are within 2g of each other whatever the estimate's error.
    /// `None` for a voter held silent or without an exchange.
    pub fn clock_within(&self, voter: NodeId, now: u64) -> Option<bool> {
        let peer = self.peer(voter).filter(|_| !self.silent(voter, now))?;
        Some(self.clock_bound(peer)? <= self.timing(now).g)
    }

    /// The offset bound of `peer`'s clock: the lowest round trip
    /// exchange's offset plus its one-way delay. `None` without an
    /// exchange.
    fn clock_bound(&self, peer: &Peer) -> Option<u64> {
        let (offset, delay) = self.clock_offset(peer.id)?;
        Some(offset.unsigned_abs().saturating_add(delay))
    }

    /// The clock guard this engine's descriptor declares, in ns: the g it
    /// requires of the set. A clock farther from the others leaves this
    /// voter unverified rather than raising g.
    pub fn declare_guard(&mut self, g: u64) {
        self.own.required_g = Some(g);
    }

    /// Records how late input `input` became readable after the end of the
    /// tick that reads it, `readable_at - T(j+1)`, taken at `now`. Each
    /// input has its own window; past [`INPUTS`] inputs, one allocates.
    pub fn record_arrival(&mut self, input: u16, late_ns: u64, now: u64) {
        let i = match self.arrivals.iter().position(|(n, _)| *n == input) {
            Some(i) => i,
            None => {
                let empty = Histogram::log(ARRIVAL_BUCKET);
                self.arrivals.push((input, Window::of(empty, now)));
                self.arrivals.len() - 1
            }
        };
        self.arrivals[i].1.record(late_ns, now);
    }

    /// Sets the window of input `input`, whose indices arrive every
    /// `every` ns, dropping what it held: it keeps each arrival for at
    /// least [`MEASURED`] and a tenth more times `every`, and at least the
    /// 270 s every window keeps, so that an input arriving fewer than
    /// [`MEASURED`] times in 270 s still requires a measured margin. The
    /// tenth, 10^3 arrivals, covers an `every` rounded down, the jitter of
    /// the times arrivals are recorded at, and arrivals never recorded.
    pub fn arrival_period(&mut self, input: u16, every: u64, now: u64) {
        let keep = every.saturating_mul(MEASURED + MEASURED / 10);
        let window = Window::keeping(Histogram::log(ARRIVAL_BUCKET), now, keep);
        match self.arrivals.iter_mut().find(|(n, _)| *n == input) {
            Some((_, w)) => *w = window,
            None => self.arrivals.push((input, window)),
        }
    }

    /// Sets which inputs this voter reads: bit i for input i.
    pub fn set_readable(&mut self, readable: u64) {
        self.own.readable = readable;
    }

    /// Sets this voter's view of its inputs for its reports; past
    /// [`INPUTS`] records are left out.
    pub fn set_inputs(&mut self, inputs: &[InputRecord]) {
        self.inputs = inputs.iter().take(INPUTS).copied().collect();
    }

    /// Sets this voter's record of every NMOS port it has. Each report
    /// carries one, each port's in turn.
    pub fn set_ports(&mut self, records: std::vec::Vec<PortRecord>) {
        for p in &mut self.peers {
            p.ports.reserve(records.len().saturating_sub(p.ports.len()));
        }
        self.ports = records;
    }

    /// The records of this voter's NMOS ports that the other engines
    /// reported within the last [`PORT_HELD`], by voter.
    pub fn port_records(&self, now: u64) -> std::vec::Vec<(NodeId, PortRecord)> {
        let of = |p: &Peer| {
            let fresh = |(at, _): &&(u64, PortRecord)| now.saturating_sub(*at) < PORT_HELD;
            let held = p.ports.iter().filter(fresh);
            let id = p.id;
            held.map(move |(_, r)| (id, r.clone()))
                .collect::<std::vec::Vec<_>>()
        };
        self.peers.iter().flat_map(of).collect()
    }

    /// The timing requirement of each engine counted at `now`, by voter;
    /// a witness requires none.
    pub fn requirements(&self, now: u64) -> std::vec::Vec<(NodeId, Requirement)> {
        self.counted_own(now)
            .filter(|(_, own)| own.role == Role::Engine)
            .map(|(v, own)| {
                let r = Requirement {
                    w: own.required_w.unwrap_or(0),
                    g: own.required_g.unwrap_or(0),
                    m: own.required_m.unwrap_or(0),
                };
                (v, r)
            })
            .collect()
    }

    /// The newest `own` of `voter` in a report from a voter this one does
    /// not hold silent: `voter`'s own, or one relayed in the `heard` list
    /// of another, which holds only voters it did not hold silent. Whether
    /// a report counts goes by its arrival on this voter's clock; which is
    /// newest by `voter`'s send time, on `voter`'s clock alone.
    fn fresh(&self, voter: NodeId, now: u64) -> Option<Own> {
        let reports = self
            .peers
            .iter()
            .filter(|p| !self.silent(p.id, now))
            .filter_map(|p| Some((p.id, p.last.as_ref()?)));
        let mut newest = None;
        for (from, r) in reports {
            let direct = (from == voter).then_some((r.sent_at, r.own));
            let relayed = r.heard.iter().filter(|h| h.voter == voter);
            for (at, own) in direct
                .into_iter()
                .chain(relayed.map(|h| (h.generated_at, h.own)))
            {
                if newest.is_none_or(|(n, _)| at > n) {
                    newest = Some((at, own));
                }
            }
        }
        newest.map(|(_, own)| own)
    }

    /// The liveness vote on input `input` (below 64) at `now`: `Some(false)`
    /// once more than half of the engine voters of every set report it
    /// unreadable, `Some(true)` once more than half report it readable,
    /// each counted over the engines this voter holds a report of from a
    /// voter it does not hold silent, directly or relayed one hop: whether
    /// a report counts goes by its arrival on this voter's clock. An engine
    /// not held counts neither way, so a survivor alone decides while the
    /// other engine of two is gone.
    pub fn readable_vote(&self, input: u16, now: u64) -> Option<bool> {
        let bit = 1u64.checked_shl(u32::from(input))?;
        let own = |v: NodeId| match v == self.me {
            true => Some(self.own),
            false => self.fresh(v, now),
        };
        let mut votes = [true, false].map(|_| !self.config.sets.is_empty());
        for set in &self.config.sets {
            let engines: Fixed<Own, { 2 * crate::report::MEMBERS }> = set
                .iter()
                .filter_map(|&v| own(v))
                .filter(|o| o.role == Role::Engine)
                .collect();
            let readable = engines.iter().filter(|o| o.readable & bit != 0).count();
            let counts = [readable, engines.len() - readable];
            for (vote, n) in votes.iter_mut().zip(counts) {
                *vote &= n > 0 && 2 * n > engines.len();
            }
        }
        match votes {
            [true, _] => Some(true),
            [_, true] => Some(false),
            _ => None,
        }
    }

    /// The input records of the engines counted at `now`, by voter.
    pub fn input_records(&self, now: u64) -> std::vec::Vec<(NodeId, InputRecord)> {
        let own = self.inputs.iter().map(|r| (self.me, *r));
        let peers = self
            .peers
            .iter()
            .filter(|p| !self.silent(p.id, now))
            .filter_map(|p| Some((p.id, p.last.as_ref()?)))
            .filter(|(_, r)| r.own.role == Role::Engine)
            .flat_map(|(id, r)| r.inputs.iter().map(move |i| (id, *i)));
        own.chain(peers).collect()
    }

    /// Whether this voter's clock lies within g of a majority of every set
    /// of its configuration, itself included: of voters it does not hold
    /// silent, by [`Contact::clock_offset`].
    /// A voter produces output only while it is.
    pub fn clock_verified(&self, now: u64) -> bool {
        let within = |v: NodeId| v == self.me || self.clock_within(v, now) == Some(true);
        !self.unsure
            && !self.config.sets.is_empty()
            && self
                .config
                .sets
                .iter()
                .all(|set| 2 * set.iter().filter(|&&v| within(v)).count() > set.len())
    }

    fn timing_at(&self, key: (u64, u64)) -> Timing {
        let i = self.timings.partition_point(|(k, _)| *k <= key);
        self.timings[i.max(1) - 1].1
    }

    /// The timing in force for a tick that starts at `start`.
    pub fn timing(&self, start: u64) -> Timing {
        self.timing_at((start, u64::MAX))
    }

    /// The next apply point after `start` in the timing this engine follows.
    pub fn next_timing(&self, start: u64) -> Option<u64> {
        let i = self.timings.partition_point(|((at, _), _)| *at <= start);
        self.timings.get(i).map(|((at, _), _)| *at)
    }

    /// The largest values in force at any apply point from `e` on, each
    /// on its own: the timing in force at `e`, every later one, and every
    /// change this voter stores and holds not yet in force, committed or
    /// not. The leader stamps with their lead.
    pub fn largest_from(&self, e: u64) -> Timing {
        let later = self
            .timings
            .iter()
            .filter(|((at, _), _)| *at > e)
            .map(|(_, t)| t);
        let stored = self
            .known
            .iter()
            .filter(|k| k.stored && k.apply_ns > e)
            .filter_map(|k| k.raise.as_ref());
        later.chain(stored).fold(self.timing(e), |a, t| a.max(*t))
    }

    /// The guard of an entry at `key` once every change of timing this
    /// voter knows is settled: the one in force there, or the one before a
    /// lowering that settled past the entry's deadline.
    fn guard_at(&self, key: (u64, u64)) -> u64 {
        let i = self.timings.partition_point(|(t, _)| *t < key).max(1) - 1;
        let lowered = self.lowered.iter().filter(|(keys, _)| keys.contains(&key));
        lowered.fold(self.timings[i].1.guard(), |g, (_, old)| g.max(*old))
    }

    /// The apply deadline of `k`: its apply point less its guard. While a
    /// change of timing is not settled, an entry is held in time only by
    /// the earlier of its deadlines before and after that change: this
    /// voter reads the entry under one of the two, its peers may under the
    /// other. `unsettled` is the largest guard of the unsettled changes
    /// before `k`; a change is one itself. A change logged before `k` that
    /// applies after it counts too, settled or not: a peer cut off before
    /// `k` was logged passes the fence of the ticks from that change on by
    /// its timing, and those ticks hold `k`. The log holds every such
    /// change before `k`, so none moves the deadline of a `k` committed.
    fn deadline_under(&self, k: &Known, unsettled: u64) -> u64 {
        let own = k.raise.map_or(0, |t| t.guard());
        let settled = self.timings.iter().map(|(at, t)| (*at, t));
        let known = (self.known.iter()).filter_map(|c| Some((place(c), c.raise.as_ref()?)));
        let after = settled
            .chain(known)
            .filter(|(at, _)| *at > place(k) && at.1 < k.log_id.index)
            .fold(0, |g, (_, t)| g.max(t.guard()));
        let guard = self.guard_at(place(k)).max(unsettled).max(own).max(after);
        k.apply_ns.saturating_sub(guard)
    }

    fn deadline(&self, k: &Known) -> u64 {
        let before = self.known.iter().take_while(|c| place(c) < place(k));
        self.deadline_under(k, before.fold(0, |g, c| g.max(unsettled(c))))
    }

    /// Every awaited entry whose apply deadline is not after `now` becomes
    /// unresolved, but for a restored one, and so does one that builds the
    /// lane while the lane is not built. Each note below calls it first,
    /// so knowledge taken at `now` never counts as taken before a deadline
    /// at or before `now`.
    fn expire(&mut self, now: u64) {
        let mut before = 0;
        for i in 0..self.known.len() {
            let k = self.known[i];
            let awaited = k.held == Held::Awaited && !k.restored;
            let unbuilt = k.held == Held::InTime && self.building.contains(&k.log_id.index);
            if (awaited || unbuilt) && now >= self.deadline_under(&k, before) {
                self.known[i].held = Held::Unresolved;
            }
            before = before.max(unsettled(&k));
        }
    }

    /// The log indices of the entries that build the lane, while this
    /// engine has not built it at `now`, or none once it has: an entry of
    /// them whose deadline passes first is held unresolved.
    pub fn set_building(&mut self, building: Vec<u64>, now: u64) {
        self.building = building;
        self.expire(now);
    }

    fn learn(&mut self, log_id: LogId<NodeId>, apply_ns: u64, now: u64) -> usize {
        if let Some(i) = self.known.iter().position(|k| k.log_id == log_id) {
            return i;
        }
        let mut k = Known {
            log_id,
            apply_ns,
            held: Held::Awaited,
            stored: false,
            raise: None,
            retimes: false,
            restored: false,
        };
        if now >= self.deadline(&k) {
            k.held = Held::Unresolved;
        }
        let key = (apply_ns, log_id.index);
        let i = self
            .known
            .partition_point(|k| (k.apply_ns, k.log_id.index) < key);
        self.known.insert(i, k);
        i
    }

    /// This voter's log committed known entry `i` at `now`. Its slack, the
    /// apply deadline less `now`, is queued for the reports. A restored
    /// entry is held in time only while this voter has processed no tick
    /// since the restart: a tick computed before its commit was known lacks
    /// it. So does a tick the reducer read before, whatever the clock says
    /// now: a step back too small to be noted can put a deadline ahead
    /// again after the read.
    fn committed_at(&mut self, i: usize, now: u64) {
        let deadline = self.deadline(&self.known[i]);
        let k = &mut self.known[i];
        if k.held == Held::Awaited {
            let read = self.read.is_some_and(|r| k.apply_ns <= r);
            k.held = if read || k.restored && self.own.processed.is_some() {
                Held::Unresolved
            } else {
                Held::InTime
            };
        }
        let k = *k;
        let slack = i128::from(deadline) - i128::from(now);
        self.slack(Slack {
            log_index: k.log_id.index,
            slack_ns: slack.clamp(i64::MIN.into(), i64::MAX.into()) as i64,
        });
        self.settle(k.log_id);
        self.take_raise(k.log_id, now);
    }

    /// Drops every other entry known at the index of `id`, which commits
    /// there: none of them can.
    fn settle(&mut self, id: LogId<NodeId>) {
        self.known
            .retain(|k| k.log_id.index != id.index || k.log_id == id);
    }

    /// A raise applies once this replica holds it in time and stores it.
    fn take_raise(&mut self, id: LogId<NodeId>, now: u64) {
        let Some(k) = self.known.iter().find(|k| k.log_id == id) else {
            return;
        };
        if let (Held::InTime, true, Some(t)) = (k.held, k.stored, k.raise) {
            self.insert_timing((k.apply_ns, id.index), t, now);
        }
    }

    /// The timing `t` settled at `now`, in force from `key` on. The reducer
    /// has read every tick up to `now` plus the guard before it, so a
    /// lower guard moves no deadline up to there.
    fn insert_timing(&mut self, key: (u64, u64), t: Timing, now: u64) {
        let i = self.timings.partition_point(|(k, _)| *k < key);
        if self.timings.get(i).is_some_and(|(k, _)| *k == key) {
            return;
        }
        let old = self.timing_at(key).guard();
        let read = (now + old, u64::MAX);
        let end = self
            .timings
            .get(i)
            .map_or(read, |(next, _)| read.min(*next));
        self.lowered.retain(|(keys, _)| keys.end.0 > now);
        if t.guard() < old && key < end {
            self.lowered.push((key..end, old));
        }
        self.timings.insert(i, (key, t));
        self.largest = self.largest.max(t);
        if self.timings.len() > TIMINGS && self.timings[1].0.0 <= now {
            self.timings.remove(0);
        }
    }

    /// The leader decided the entry at `index`. A change of timing always
    /// stands, so a voter that held it unresolved takes it now: with
    /// another w or g than its peers it could commit a tick without an
    /// entry they hold in time, or with one they fenced it without. No
    /// entry is judged again: one logged after the change was held by the
    /// earlier deadline from the start, and every voter that took the
    /// change stores each one logged before it.
    fn take_decided(&mut self, index: u64, now: u64) {
        let decided = self.known.iter().find(|k| k.log_id.index == index);
        if let Some((k, t)) = decided.and_then(|k| Some((k, k.raise?))) {
            self.insert_timing(place(k), t, now);
        }
    }

    /// This voter's log committed the decision `id` on the entry at `of`, or
    /// a snapshot up to `id`, its own `of`, that may hold one. The reports of
    /// a peer that committed the entry and not yet the decision show whether
    /// it holds it unresolved. Any other can have held it unseen.
    fn unsettle(&mut self, of: u64, id: LogId<NodeId>) {
        for p in &mut self.peers {
            let last = p.last.as_ref();
            let through = last.and_then(|r| r.committed);
            if through >= Some(id) {
                p.settling = last.map(|r| r.own.processed.unwrap_or(0));
            } else if through.is_none_or(|c| c.index < of) {
                p.unseen = Some(id);
            }
        }
    }

    /// This voter stored an entry with an apply point. `raise` is the
    /// timing it changes to, if it is a change of timing.
    pub fn stored(
        &mut self,
        log_id: LogId<NodeId>,
        apply_ns: u64,
        raise: Option<Timing>,
        now: u64,
    ) {
        self.expire(now);
        let i = self.learn(log_id, apply_ns, now);
        self.known[i].stored = true;
        self.known[i].raise = raise;
        self.take_raise(log_id, now);
    }

    /// This voter's log committed the naming `id`: its key and order are in
    /// force from its apply point.
    fn take_naming(&mut self, id: LogId<NodeId>) {
        let Some((_, order)) = self.namings.iter().find(|n| n.0 == id) else {
            return;
        };
        let mut known = self.known.iter();
        let late = known.any(|k| k.log_id == id && k.held != Held::InTime);
        let order = Order {
            late,
            ..order.clone()
        };
        // The state this voter restored can hold it already, or it was logged
        // before another for the same apply point: the last logged counts.
        let held = self.baselines.iter().any(|o| o.same(&order));
        self.baselines.retain(|o| !o.same(&order));
        // A naming of this voter's key that ends its mismatch without
        // naming it first puts it in shadow: only the first named commits
        // unverified.
        if !held
            && self.version_mismatch(order.at)
            && self.own.key == Some(order.key)
            && order.ids.first() != Some(&self.me)
        {
            self.shadow = true;
        }
        self.forget_order();
        let i = self.baselines.partition_point(|o| o.at <= order.at);
        let _ = self.baselines.insert(i, order);
    }

    /// This voter's log committed an entry it stores.
    pub fn committed(
        &mut self,
        log_id: LogId<NodeId>,
        apply_ns: u64,
        raise: Option<Timing>,
        now: u64,
    ) {
        self.stored(log_id, apply_ns, raise, now);
        let i = self.learn(log_id, apply_ns, now);
        self.committed_at(i, now);
        self.note_commit(log_id);
    }

    /// This voter's log committed an entry with no apply point.
    pub fn note_commit(&mut self, log_id: LogId<NodeId>) {
        self.settle(log_id);
        self.committed = self.committed.max(Some(log_id));
    }

    /// Takes in a change to this voter's stored log at `now`: a truncation
    /// drops the stored entries it overwrote; a stored command entry raises
    /// the stamping floor to its own and is held from its earliest apply
    /// point; a commit is known from now on, and a committed decision
    /// settles the entry it decides, which stays listed. An entry held at
    /// start at or below the snapshot only raises the floor: the snapshot's
    /// state holds it, and no voter that lacks one of them commits a tick
    /// while this one reports to it. One
    /// above it is listed again, and may still be uncommitted. If its apply
    /// point is not after the restart, it stays awaited until its commit is
    /// known; it counts as held in time then only if this voter processed
    /// no tick since the restart, and as unresolved otherwise. An
    /// installed snapshot settles every entry at or below its last one
    /// ([`Contact::installed`]).
    pub fn follow(&mut self, change: Change<'_>, now: u64) {
        let restored = matches!(change, Change::Restored(_));
        match change {
            Change::Truncated(from) => self.truncated(from),
            Change::Installed(last) => self.installed(last, now),
            Change::Configured(m) => {
                let (config, learners) = config_of(*m.log_id(), m.membership());
                // The log can hold later ones above the snapshot.
                if self.config.id > config.id {
                    self.earlier.retain(|(c, _)| c.id > config.id);
                    self.earlier.insert(0, (config, None));
                } else {
                    self.set_config(config, &learners);
                }
                self.forgotten = Some(u64::MAX);
            }
            Change::Saved(last) => {
                self.snapshot_index = Some(last.index);
                // The snapshot a restart begins on: its entries are
                // committed, and the store no longer holds them all.
                if self.committed.is_none() {
                    self.unlisted_through = Some(last);
                    self.note_commit(last);
                    self.unsettle(last.index, last);
                }
            }
            Change::Held(entry) => {
                self.decode(entry);
            }
            Change::Stored(entry) | Change::Restored(entry) => {
                self.extend(entry.log_id);
                if let EntryPayload::Membership(m) = &entry.payload {
                    self.configured(entry.log_id, m);
                }
                let decoded = self.decode(entry);
                self.naming_in(entry.log_id, decoded.as_ref());
                self.departure_in(entry.log_id, decoded.as_ref(), false);
                if decoded.as_ref().is_some_and(|e| e.body.takes_back()) {
                    self.taken_back = Some(entry.log_id);
                }
                if let Some((a, raise)) = decoded.and_then(|e| e.body.change_at()) {
                    self.stored(entry.log_id, a, raise, now);
                    if restored && a <= now {
                        let i = self.learn(entry.log_id, a, now);
                        self.known[i].held = Held::Awaited;
                        self.known[i].restored = true;
                    }
                }
            }
            Change::Committed(entry) => {
                if let EntryPayload::Membership(_) = entry.payload {
                    for (config, until) in &mut self.earlier {
                        if config.id < Some(entry.log_id) {
                            until.get_or_insert(u64::MAX);
                        }
                    }
                }
                let decoded = self.decode(entry);
                self.naming_in(entry.log_id, decoded.as_ref());
                self.departure_in(entry.log_id, decoded.as_ref(), true);
                let taken = decoded.as_ref().is_some_and(|e| e.body.takes_back());
                match decoded.as_ref().map(|e| &e.body) {
                    Some(crate::entry::Body::Decide { index, .. }) => {
                        self.take_decided(*index, now);
                        if self.unresolved_here().any(|i| i == *index) {
                            self.settling = Some(self.own.processed.unwrap_or(0));
                        }
                        self.unsettle(*index, entry.log_id);
                        self.keep_listed(None, |k| k.log_id.index == *index);
                    }
                    Some(crate::entry::Body::UnitVerdict {
                        unit,
                        diverged,
                        agreed,
                        majority,
                        ..
                    }) => {
                        let config = &self.config;
                        self.verified
                            .retain(|v| !diverged.contains(v) && config.contains(*v));
                        for &a in agreed {
                            if !self.verified.contains(&a) {
                                let _ = self.verified.push(a);
                            }
                        }
                        if diverged.contains(&self.me) {
                            match majority {
                                true if !self.diverged => {
                                    self.diverge();
                                    self.diverged_by = Some((*unit, entry.log_id.index));
                                }
                                true => {}
                                // Its content is not the set's, and no naming
                                // from before the verdict says otherwise.
                                false => {
                                    self.withdraw(0);
                                    self.loses();
                                    let me = Some(&self.me);
                                    let first = self.baselines.iter_mut();
                                    let first = first.filter(|o| o.ids.first() == me);
                                    first.for_each(|o| o.late = true);
                                }
                            }
                        }
                    }
                    Some(crate::entry::Body::ClockVerdict { voter, out }) => {
                        self.clock_out.retain(|v| v != voter);
                        if *out {
                            let _ = self.clock_out.push(*voter);
                        }
                    }
                    _ => {}
                }
                let apply = decoded.as_ref().and_then(|e| e.body.change_at());
                match apply {
                    Some((a, raise)) => self.committed(entry.log_id, a, raise, now),
                    None => self.note_commit(entry.log_id),
                }
                self.take_naming(entry.log_id);
                // The reducer reads an observation once it commits.
                let late = self.known.iter().find(|k| k.log_id == entry.log_id);
                let late = late.filter(|k| k.held == Held::Unresolved);
                if let Some(from) = late.map(|k| k.apply_ns).or(taken.then_some(0)) {
                    // A tick is held for less than `EARLIER` past its start.
                    let open = |(_, to): &(u64, u64)| to.saturating_add(EARLIER) >= now;
                    let before = self.doubted.filter(open).map_or(from, |(f, _)| f);
                    self.doubted = Some((from.min(before), self.read_by(now)));
                }
            }
        }
    }

    fn naming_in(&mut self, log_id: LogId<NodeId>, entry: Option<&crate::entry::Entry>) {
        let Some(crate::entry::Body::Baseline {
            order,
            key,
            versions,
            apply_ns,
        }) = entry.map(|e| &e.body)
        else {
            return;
        };
        let named = crate::baseline::Named {
            order: order.clone(),
            key: *key,
            versions: *versions,
        };
        if self.namings.is_full() {
            self.namings.remove(0);
        }
        let i = self.namings.partition_point(|n| n.0.index < log_id.index);
        let naming = (log_id, Order::new(*apply_ns, &named, false));
        let _ = self.namings.insert(i, naming);
    }

    fn departure_in(
        &mut self,
        log_id: LogId<NodeId>,
        entry: Option<&crate::entry::Entry>,
        committed: bool,
    ) {
        if let Some(crate::entry::Body::Departure(d)) = entry.map(|e| &e.body) {
            self.note_departure(log_id, *d, committed);
        }
    }

    /// Decodes a command entry and raises the stamping floor to its own,
    /// and to a `Restart`'s start: a command stamped while one is pending
    /// applies at its start tick or later, after the reset there.
    fn decode(
        &mut self,
        entry: &openraft::Entry<crate::TypeConfig>,
    ) -> Option<crate::entry::Entry> {
        let EntryPayload::Normal(body) = &entry.payload else {
            return None;
        };
        let e = crate::entry::Entry::decode(body).ok()?;
        self.raise_floor(e.floor_ns);
        if let crate::entry::Body::Restart { start_ns, .. } = e.body {
            self.raise_floor(start_ns);
            self.restart = self.restart.max(Some(start_ns));
        }
        Some(e)
    }

    /// This voter's log dropped its entries from index `from` on, to take a
    /// new leader's. The entries it stored there are no longer listed: a
    /// commit index another voter learns covers only what this log holds.
    /// Called before the entries that replace them are stored or
    /// committed.
    pub fn truncated(&mut self, from: u64) {
        self.known.retain(|k| !(k.stored && k.log_id.index >= from));
        self.departures.retain(|(id, ..)| id.index < from);
        while let [.., before, _] = &self.tails[..]
            && before.index + 1 >= from
        {
            self.tails.pop();
        }
        if let Some(last) = self.tails.last_mut() {
            last.index = last.index.min(from.saturating_sub(1));
        }
        // An earlier decision may be the last now: the whole log stands for it.
        if self.taken_back.is_some_and(|id| id.index >= from) {
            self.taken_back = self.tails.last().copied();
        }
        while self.config.id.is_some_and(|id| id.index >= from)
            && let Some((config, _)) = self.earlier.pop()
        {
            self.config = config;
            self.address();
        }
        self.namings.retain(|n| n.0.index < from);
    }

    /// This voter's log stored `id` as its last entry.
    fn extend(&mut self, id: LogId<NodeId>) {
        match self.tails.last_mut() {
            Some(last) if last.leader_id == id.leader_id => *last = id,
            _ => {
                if self.tails.is_full() {
                    self.tails.remove(0);
                }
                let _ = self.tails.push(id);
            }
        }
    }

    /// Whether this voter lacks nothing of a log up to its entry `id` that
    /// can still commit. Either its commit index reached `id`: what it does
    /// not hold up to there lost its index to another entry. Or it stores an
    /// entry the same leader wrote at or after it, and so all before it. A
    /// later leader's entry alone does not show it: that leader may have
    /// lost to one that kept `id`.
    fn holds(&self, id: LogId<NodeId>) -> bool {
        self.committed.is_some_and(|c| c.index >= id.index)
            || (self.tails.iter()).any(|t| t.leader_id == id.leader_id && t.index >= id.index)
    }

    /// The lowest apply point up to `t` a voter not held silent at `now`
    /// may have left out of its listing: 0 while this voter's log lacks the
    /// entry the other cannot list up to, its `unlisted_min` while the log
    /// lacks the last entry that did not fit. Once the log holds that one,
    /// it stored each entry left out, and holds each by its own deadline.
    fn left_out(&self, t: u64, now: u64) -> Option<u64> {
        let heard = self.peers.iter().filter(|p| !self.silent(p.id, now));
        heard
            .filter_map(|p| p.last.as_ref())
            .filter_map(|r| {
                let through = r.unlisted_through.map(|id| (0, id));
                let mut left = [through, r.unlisted_min].into_iter().flatten();
                left.find(|&(_, id)| !self.holds(id)).map(|(a, _)| a)
            })
            .filter(|&a| a <= t)
            .min()
    }

    /// Takes the timings, clock verdicts and rank orders of `observed`, the
    /// state of a snapshot this voter installed at a join or loaded at a
    /// restart. The entries that committed them lie below the snapshot, so
    /// its log never shows them again. A rank order taken so counts as learned in
    /// time: the voter computed nothing under it before. A `Restart` in it
    /// raises the stamping floor to its start, as decoding the entry does,
    /// so a voter that joined after the entry stamps no command before it.
    ///
    /// It merges, so it may run at any point after the install or the
    /// load: an order this voter already holds, the same order at the same
    /// apply point from an entry it saw commit, keeps the flag that commit
    /// gave it. Like the commit path, it makes room by
    /// `Contact::forget_order`.
    ///
    /// The clock verdicts replace those it held, since the snapshot may
    /// cover the entry that cleared one. The state applies a verdict before
    /// this voter follows its commit, so `observed`, read once the snapshot
    /// is in place, lacks none this voter saw.
    ///
    /// The commands the snapshot's replica held back past their apply point
    /// are unresolved here too, until the leader decides them.
    pub fn restore(&mut self, observed: &crate::observe::Observed) {
        if let Some((_, _, start)) = observed.restarted {
            self.raise_floor(start);
            self.restart = self.restart.max(Some(start));
        }
        let out = observed.clock_out.iter().copied();
        self.clock_out = out.take(self.clock_out.capacity()).collect();
        self.largest = observed
            .largest
            .map_or(self.largest, |t| self.largest.max(t));
        for &(at, timing) in &observed.timing {
            let key = (at, 0);
            match self.timings.binary_search_by_key(&key, |(k, _)| *k) {
                Ok(i) => self.timings[i].1 = timing,
                Err(i) => self.timings.insert(i, (key, timing)),
            }
        }
        // Of two for one apply point the last logged counts. One held that the
        // snapshot lacks was pruned from it, so it was logged before.
        let held = std::mem::take(&mut self.baselines);
        let taken: std::vec::Vec<_> = (observed.baselines.iter())
            .map(|(at, named)| {
                let order = Order::new(*at, named, false);
                (held.iter().find(|o| o.same(&order)).cloned()).unwrap_or(order)
            })
            .collect();
        let pruned = held.iter().filter(|o| !taken.iter().any(|t| t.same(o)));
        let mut orders: std::vec::Vec<_> = pruned.cloned().chain(taken.iter().cloned()).collect();
        orders.sort_by_key(|o| o.at);
        for order in orders {
            self.forget_order();
            let _ = self.baselines.push(order);
        }
        for (&index, &apply_ns) in &observed.held_back {
            if self.known.iter().any(|k| k.log_id.index == index) {
                continue;
            }
            // The leader that wrote it is not known here, and its digest
            // equals no other voter's.
            let k = Known {
                log_id: LogId::new(openraft::CommittedLeaderId::new(0, 0), index),
                apply_ns,
                held: Held::Unresolved,
                stored: false,
                raise: None,
                retimes: false,
                restored: false,
            };
            let i = self.known.partition_point(|c| place(c) < place(&k));
            self.known.insert(i, k);
        }
    }

    /// This voter installed a leader's snapshot through `last`. Every
    /// entry at or below it is settled: applied in the snapshot's state,
    /// or overwritten. None stays awaited or unresolved, but for those the
    /// snapshot's replica held back, which [`Contact::restore`] brings; what
    /// still applies is the snapshot's pending set. This voter never stored
    /// some of them, so it lists none: it tells a voter that has not
    /// reported them committed up to where entries are left out, and that
    /// voter withholds until its log holds them. The ticks its reducer read
    /// before, up to the apply guard past `now`, lack what the snapshot
    /// brought, and nothing unresolved is left to say so: it withholds
    /// them all ([`Contact::outdated`]). The snapshot replaces the function
    /// state, so a voter that diverged no longer is; it stays withdrawn
    /// until it resumes.
    ///
    /// Four things this relies on the caller for:
    /// - the snapshot's state can be past the ticks withheld here, where the
    ///   clock of the replica it came from is ahead: the caller withholds
    ///   each tick that starts before the boundary of that state
    ///   ([`crate::timeline::Commands::product`]), which it cannot compute;
    /// - a snapshot carries no signal state, so a function that keeps one
    ///   reports its state not built ([`Contact::set_built`]) until the
    ///   signal state is handed over; reported built earlier, it may be
    ///   named and resume with the signal state it diverged with;
    /// - a unit that began before the install holds samples computed
    ///   under the old state, and its hash would diverge the voter again;
    ///   the shadow bound may still lie before the install, so the caller
    ///   records no such unit ([`Contact::record_unit`]);
    /// - a caller whose voter computed nothing yet puts it in shadow
    ///   ([`Contact::set_shadow`]): a naming the snapshot carries reaches
    ///   the core through [`Contact::restore`], which sets none. A voter
    ///   that runs on needs none: the ticks withheld here withdraw it.
    pub fn installed(&mut self, last: LogId<NodeId>, now: u64) {
        self.outdate(now);
        self.known.retain(|k| k.log_id.index > last.index);
        self.settled.retain(|k| k.log_id.index > last.index);
        self.unlisted_through = self.unlisted_through.max(Some(last));
        self.departures
            .retain(|(id, _, committed)| *committed || id.index > last.index);
        self.namings.retain(|n| n.0.index > last.index);
        self.note_commit(last);
        self.unsettle(last.index, last);
        self.undiverge();
    }

    /// The latest start of a tick the reducer may have read by `now`, or did
    /// read before the clock stepped back.
    fn read_by(&self, now: u64) -> u64 {
        let guard = self.largest_from(now).guard();
        let lowered = self.lowered.iter().map(|(keys, _)| keys.end.0);
        let read = lowered.chain(self.read);
        read.fold(now.saturating_add(guard), u64::max)
    }

    /// The timeline was replaced at `now`: every tick the reducer read
    /// before, up to the apply guard past `now`, is withheld
    /// ([`Contact::outdated`]).
    pub fn outdate(&mut self, now: u64) {
        self.read_before_install = Some(self.read_by(now));
    }

    /// The reducer reads the tick that starts at `start`: what it takes
    /// into it now. The read is noted, so an entry that applies by then and
    /// commits later is unresolved. While a restored entry awaits its
    /// commit, the reducer still replays the log and takes nothing: the
    /// read is not noted, or that entry would be decided again.
    pub fn read(&mut self, start: u64) -> Read {
        let noted = !(self.known.iter()).any(|k| k.restored && k.held == Held::Awaited);
        if noted {
            self.read = self.read.max(Some(start));
        }
        Read {
            noted,
            committed: self.last_committed().map_or(0, |l| l.index),
            unresolved: self.unresolved_here().collect(),
            m: self.timing(start).m,
        }
    }

    /// Whether the reducer may have read a tick that starts at `start`
    /// before this voter installed its last snapshot.
    pub fn outdated(&self, start: u64) -> bool {
        self.read_before_install.is_some_and(|r| start <= r)
    }

    /// Whether a tick that starts at `start` was read with every entry the
    /// log gives it, as far as is known at `now`: after the last install,
    /// and with none unresolved.
    pub fn read_whole(&self, start: u64, now: u64) -> bool {
        !self.outdated(start) && !self.in_doubt(start, now)
    }

    /// This engine took a signal state replayed to the set's state and
    /// reports it built. Missing its state, the voter diverged on every
    /// tick it decided; with the set's state it no longer is. Its
    /// divergence ends as on an install, and it is withdrawn from tick 0
    /// and in shadow: it commits again once a unit it computed there
    /// equals a committed one, or a rank order names it first
    /// ([`Contact::set_shadow`]). Until then its state counts as one that
    /// may differ ([`Contact::missed`]), and no naming it knew before
    /// resumes it. Its join counts again from the next
    /// [`Contact::set_joined`]: a unit begun before the hand-off holds
    /// samples computed without the state. `at` is the start of the tick the
    /// state was taken at, 0 where a memory reset placed it or none is known:
    /// it lacks no tick before (`Contact::lacks`).
    pub fn took_state(&mut self, at: u64) {
        let reset = self.reset.filter(|&r| r != u64::MAX).unwrap_or(0);
        let reset = reset.max(self.memory_from.saturating_sub(1));
        self.taken_at = self.taken_at.max(at).max(reset);
        // It has the state it asked to leave for.
        if self.departure().is_none() {
            (self.departing).take_if(|d| d.class == Some(Class::Resync));
        }
        self.memory_sound(u64::MAX);
        self.set_built(true, false);
        self.contradicted = false;
        self.undiverge();
        self.missed(1);
        self.lost = false;
        self.withdraw(0);
        self.shadow = true;
        // A naming stamped before it says nothing of this state.
        if !self.stateless {
            self.baselines.iter_mut().for_each(|o| o.late = true);
        }
        self.joined = None;
    }

    /// Whether this voter holds its signal state: reported built at its
    /// start ([`Contact::set_built`]) or since it took the set's state
    /// ([`Contact::took_state`]).
    pub fn built(&self) -> bool {
        self.own.built
    }

    fn undiverge(&mut self) {
        self.diverged = false;
        self.diverged_from = None;
        self.diverged_by = None;
        self.own.diverged = false;
        self.awaited.clear();
    }

    pub(crate) fn hear_restart(&mut self, r: &Report, at: u64) {
        if let Some(p) = self.peer_mut(r.from) {
            p.restart = Some(RestartPeer {
                echo: Echo {
                    process: r.process,
                    seq: r.seq,
                    received_at: at,
                    silent_at: None,
                },
                role: r.own.role,
                config_hash: r.own.config_hash,
            });
        }
    }

    /// Folds a report that arrived at `received_at` into what this voter
    /// knows, judged at the later of `received_at` and `now`. A report not
    /// newer than the sender's last one is ignored. The units this voter
    /// awaits ([`Contact::await_unit`]) are then compared again.
    pub fn fold(&mut self, report: &Report, received_at: u64, now: u64) {
        let now = now.max(received_at);
        self.expire(now);
        if report.from == self.me {
            return;
        }
        let sent = report.echo.and_then(|e| self.sent(&e));
        let stepped_seq = self.stepped_seq;
        let ours =
            (report.port.as_ref()).is_some_and(|n| self.ports.iter().any(|r| r.port == n.port));
        let Some(peer) = self.peer_mut(report.from) else {
            return;
        };
        let newest = peer.last.as_ref().map(|l| (l.process, l.seq));
        if newest >= Some((report.process, report.seq)) {
            return;
        }
        for &slack in &report.slack {
            if self.slack_in.push((report.from, slack)).is_err() {
                self.slack_dropped += 1;
            }
        }
        let Some(peer) = self.peer_mut(report.from) else {
            return;
        };
        // The clock of an earlier process may have been set since.
        if newest.is_some_and(|(process, _)| process != report.process)
            || peer.stepped_at != report.own.stepped_at
        {
            peer.stepped_at = report.own.stepped_at;
            peer.exchanges.clear();
        }
        if let (Some(echo), Some(t1)) = (report.echo, sent)
            && echo.seq > peer.echoed
        {
            // Four timestamps: sent here, received there, sent there,
            // received here.
            let away = received_at.saturating_sub(t1.at);
            let held = report.sent_at.saturating_sub(echo.received_at);
            peer.rtt.record(away.saturating_sub(held), received_at);
            peer.echoed = echo.seq;
            // An exchange counts for the clock only when no step on either
            // side falls inside it, and when its times are consistent: a
            // step back on the peer between its receipt and its send shows
            // as a send before the receipt.
            let after_own = echo.seq > stepped_seq;
            let after_peer = peer.stepped_at.is_none_or(|s| echo.received_at >= s);
            let consistent = report.sent_at >= echo.received_at && held <= away;
            if after_own && after_peer && consistent {
                let offset = (i128::from(echo.received_at) - i128::from(t1.at)
                    + i128::from(report.sent_at)
                    - i128::from(received_at))
                    / 2;
                if peer.exchanges.is_full() {
                    peer.exchanges.remove(0);
                }
                let _ = peer.exchanges.push(Exchange {
                    offset: offset.clamp(i64::MIN.into(), i64::MAX.into()) as i64,
                    rtt: away - held,
                    at: t1.reading,
                });
            }
        }
        peer.restart = None;
        peer.rx_at = received_at;
        if plausible(report.sent_at, received_at) {
            peer.heard_through = peer.heard_through.max(report.sent_at);
        }
        let processed = report.own.processed.unwrap_or(u64::MAX);
        peer.diverged_from = (report.own.diverged).then(|| peer.diverged_from.unwrap_or(processed));
        let seen = peer.unseen.take_if(|d| report.committed >= Some(*d));
        if seen.is_some()
            || peer.last.as_ref().is_some_and(|l| {
                let mut held = l.unresolved.iter();
                held.any(|i| !report.unresolved.contains(i))
            })
        {
            peer.settling = Some(report.own.processed.unwrap_or(0));
        }
        peer.last = Some(report.clone());
        if let Some(new) = &report.port {
            let at = peer.ports.iter().position(|(_, r)| r.port == new.port);
            match at {
                Some(i) => peer.ports[i] = (received_at, new.clone()),
                None if ours && peer.ports.len() < peer.ports.capacity() => {
                    peer.ports.push((received_at, new.clone()))
                }
                None => {}
            }
        }
        self.note_timed(report, received_at);
        let through = report.committed.map_or(0, |c| c.index);
        // One that departs again names no `Departure` committed: the process
        // that departed learns its entry and that it committed at once.
        let again = report.departing.is_some_and(|d| !d.committed);
        self.departures.retain(|(id, d, _)| {
            d.voter != report.from || id.index > through || !(again || d.ended(report.departing))
        });
        if !report.own.built || report.own.diverged {
            self.verified.retain(|v| *v != report.from);
        }

        self.floor = self.floor.max(report.floor);
        let own = self.committed.map(|c| c.index);
        for l in &report.listed {
            // At or below this voter's commit index its log settled what
            // the index holds: an entry it does not know there was
            // overwritten, or applied and forgotten.
            let known = self.known.iter().any(|k| k.log_id == l.log_id);
            if !known && own.is_some_and(|c| l.log_id.index <= c) {
                continue;
            }
            let i = self.learn(l.log_id, l.apply_ns, now);
            self.known[i].retimes = l.retimes;
        }
        self.note_other(report);
        self.note_bad_reads(report);
        self.compare_awaited();
    }

    /// Notes each tick the sender of `report` withheld, or committed under the
    /// same digest as this voter, and the end of the last it committed that
    /// this voter withheld. Such a tick committed under another digest counts
    /// as missed ([`Contact::missed`]): the sender read other inputs, or runs
    /// on another state.
    fn note_other(&mut self, report: &Report) {
        if self.stateless {
            return;
        }
        // What a version made of the tick says nothing of another's state.
        let other_key = report.own.key != self.own.key;
        let from = mix(0, report.from);
        let (mut other, mut on_air_to) = (None, None);
        for s in self.ticks.iter_mut().filter(|s| !s.settled) {
            let of = |r: &&Run| r.output == s.output && (r.from..r.to).contains(&s.index);
            // In doubt itself, only what the two read counts, not whose state
            // is in doubt.
            let same = |r: &Run| match s.apart {
                0 => r.digest == s.digest,
                a => [0, from].contains(&(r.digest ^ s.digest ^ a)),
            };
            let told = report.status.iter().find(of);
            if s.kind == Kind::Withheld && told.is_some_and(|r| r.kind == Kind::Committed) {
                on_air_to = on_air_to.max(Some(s.end));
            }
            match told {
                // What one committed is the set's content of the tick.
                Some(r) if r.kind == Kind::Committed && (other_key || same(r)) => s.settled = true,
                Some(r) if r.kind == Kind::Committed && s.kind == Kind::Withheld => {
                    other = other.max(Some(s.end));
                }
                Some(r) if r.kind == Kind::Withheld && !s.told.contains(&report.from) => {
                    let _ = s.told.push(report.from);
                }
                _ => {}
            }
        }
        if let Some(p) = self.peers.iter_mut().find(|p| p.id == report.from) {
            p.on_air_to = p.on_air_to.max(on_air_to);
        }
        if let Some(end) = other {
            self.missed(end);
        }
    }

    /// Notes which of the newest changes of timing the sender of `report`
    /// follows: its log committed the change, and it holds nothing up to it
    /// unresolved. Of one a snapshot brought, whose index is not known,
    /// that index is at most `unlisted_through`.
    fn note_timed(&mut self, report: &Report, received_at: u64) {
        let through = self.unlisted_through.map_or(0, |id| id.index);
        let follows = |index: u64| {
            report.committed.is_some_and(|c| c.index >= index)
                && report.unresolved.len() < crate::report::UNRESOLVED
                && report.unresolved.iter().all(|&u| u > index)
        };
        let Some(p) = self.peers.iter_mut().find(|p| p.id == report.from) else {
            return;
        };
        for &(key, _) in self.timings.iter().rev().take(TIMED).rev() {
            if key == (0, 0) || p.timed.iter().any(|(k, _)| *k == key) {
                continue;
            }
            if follows(if key.1 == 0 { through } else { key.1 }) {
                if p.timed.is_full() {
                    p.timed.remove(0);
                }
                let _ = p.timed.push((key, report.sent_at.max(received_at)));
            }
        }
    }

    /// The seq of the report of this process that `report` echoes. One of an
    /// earlier process on the same store counts for nothing here.
    pub(crate) fn echoed(&self, report: &Report) -> Option<u64> {
        let echo = report.echo.filter(|e| e.process == self.process);
        echo.map(|e| e.seq)
    }

    /// The report `echo` names, if this process sent it, while it is still
    /// in the ring.
    fn sent(&self, echo: &Echo) -> Option<Sent> {
        let sent = self.sent[echo.seq as usize % SENT];
        (echo.process == self.process && echo.seq > 0 && sent.seq == echo.seq).then_some(sent)
    }

    fn peer(&self, id: NodeId) -> Option<&Peer> {
        self.peers.iter().find(|p| p.id == id)
    }

    fn peer_mut(&mut self, id: NodeId) -> Option<&mut Peer> {
        let i = match self.peers.iter().position(|p| p.id == id) {
            Some(i) => i,
            None if self.peers.len() < self.peers.capacity() => {
                let told = self.dropped.iter().position(|d| d.id == id);
                let told = told.map(|i| self.dropped.remove(i));
                self.peers.push(Peer {
                    id,
                    slot: None,
                    restart: None,
                    last: None,
                    rx_at: 0,
                    heard_through: told.map_or(0, |d| d.heard_through),
                    silent_at: told.map_or(0, |d| d.silent_at),
                    echoed: 0,
                    rtt: Window::new(BUCKET, 0),
                    exchanges: Fixed::new(),
                    stepped_at: None,
                    timed: Fixed::new(),
                    ports: Vec::with_capacity(self.ports.len()),
                    diverged_from: None,
                    settling: None,
                    unseen: self.committed,
                    on_air_to: None,
                });
                self.peers.len() - 1
            }
            None => return None,
        };
        Some(&mut self.peers[i])
    }

    /// Whether this replica holds `voter` silent at `now`.
    pub fn silent(&self, voter: NodeId, now: u64) -> bool {
        let silence = self.timing(now).silence();
        self.peer(voter).is_none_or(|p| p.silent(now, silence))
    }

    // A learner can report the log for catch-up. Only a voter can
    // supply an echo for a quorum, even across a membership change.
    fn voter_echo(&self, voter: NodeId, from: u64) -> Option<Echo> {
        let p = self.peer(voter)?;
        let r = p.last.as_ref()?;
        if p.restart.is_some() || !r.config.contains(voter) {
            return None;
        }
        self.echo(r, from)
    }

    /// The echo `report` carries, if it is of a report this voter sent at
    /// or after `from` and since its newest clock step.
    fn echo(&self, report: &Report, from: u64) -> Option<Echo> {
        report.echo.filter(|e| {
            self.sent(e)
                .is_some_and(|s| s.at >= from && plausible(s.at, e.received_at))
                && e.seq > self.stepped_seq
        })
    }

    /// Whether the newest report of `voter` names a configuration this
    /// voter's log does not hold yet.
    fn names_later(&self, voter: NodeId) -> bool {
        self.peer(voter)
            .and_then(|p| p.last.as_ref())
            .is_some_and(|r| r.config.id > self.config.id)
    }

    /// How long before a tick's end a change of configuration still counts
    /// for it, in ns: 2g before the earliest fence point another voter may
    /// take.
    fn fence_reach(&self) -> u64 {
        let raises = self.known.iter().filter_map(|k| k.raise.as_ref());
        raises.fold(self.largest, |a, t| a.max(*t)).guard()
    }

    /// How long an earlier configuration is kept at `now` once a later one
    /// committed, in ns.
    fn kept(&self, now: u64) -> u64 {
        EARLIER + self.timing(now).m + self.fence_reach()
    }

    /// The configurations of this voter's log a tick that ends at `end`
    /// takes a majority of, judged at `now`: the newest, and each earlier one
    /// until a later one was known committed 2g before the earliest fence
    /// point another voter may take for the tick. `None` when they are not
    /// all known. How long ago that commit was is steady time, taken off the
    /// clock as this decision reads it: a step of the clock between the two,
    /// noted or not, moves the commit along with it.
    fn in_force(&self, end: u64, now: u64) -> Option<impl Iterator<Item = &Config> + Clone> {
        let since = end.saturating_sub(self.fence_reach());
        let age = self.age;
        let counts = move |at: u64| now.saturating_sub(age.saturating_sub(at)) >= since;
        let known = !self.forgotten.is_some_and(counts);
        let earlier = self.earlier.iter();
        let earlier = earlier.filter(move |(_, until)| until.is_none_or(counts));
        known.then(|| earlier.map(|(c, _)| c).chain([&self.config]))
    }

    /// Whether a change of timing that applies by `start` may be missing
    /// here: a peer lists one this voter does not store, or may have left
    /// out an entry.
    fn untold(&self, start: u64, now: u64) -> bool {
        let mut known = self.known.iter().take_while(|k| k.apply_ns <= start);
        known.any(|k| !k.stored && k.retimes) || self.left_out(start, now).is_some()
    }

    /// The highest w and M `voter` may decide a tick from `start` under:
    /// those in force there, those of each change up to there this voter
    /// has not settled, and, back to the newest change `voter` reported by
    /// then that it follows, those before. `None` while this voter lacks a
    /// change.
    fn timing_high(&self, voter: NodeId, start: u64, now: u64) -> Option<(u64, u64)> {
        if self.untold(start, now) {
            return None;
        }
        let timed = self.peer(voter).map_or(&[][..], |p| &p.timed);
        let high = |(w, m): (u64, u64), t: &Timing| (t.w.max(w), t.m.max(m));
        let unsettled = self.known.iter().take_while(|k| k.apply_ns <= start);
        let unsettled = unsettled.filter_map(|k| k.raise.as_ref());
        let mut highest = unsettled.fold((0, 0), high);
        for (key, t) in self.timings.iter().rev() {
            if key.0 > start {
                continue;
            }
            highest = high(highest, t);
            if *key == (0, 0) || timed.iter().any(|(k, at)| k == key && *at <= start) {
                return Some(highest);
            }
            // Of those before one a snapshot brought only the largest are
            // known.
            if key.1 == 0 {
                break;
            }
        }
        Some(high(highest, &self.largest))
    }

    /// Whether the tick from `start` to `end`, due at `due`, passed the
    /// fence: in every set of every configuration in force, a majority, this
    /// voter included, echoed a report it sent at or after `end - w`. An
    /// echo from a voter that held this one silent at or after `due - g`
    /// does not count, nor does one that cannot tell, nor one that names a
    /// configuration this voter's log does not hold yet. This voter has to
    /// be a voter in every one of those sets: the others ask no one else
    /// what it did with the tick.
    ///
    /// A tick that passed is never committed otherwise: no majority can
    /// count this voter silent for it ([`Contact::evidence`]), however late
    /// the commit is written.
    pub fn passed(&self, start: u64, end: u64, due: u64, now: u64) -> bool {
        let t = self.timing(start);
        let from = end.saturating_sub(t.w);
        let void_from = due.saturating_sub(t.g);
        let echoed = |v: NodeId| {
            !self.names_later(v)
                && self
                    .voter_echo(v, from)
                    .is_some_and(|e| e.silent_at.is_some_and(|s| s < void_from))
        };
        let Some(own) = self.in_force(end, now) else {
            return false;
        };
        own.clone().all(|c| !c.sets.is_empty())
            && own.flat_map(|c| &c.sets).all(|set| {
                let yes = set.iter().filter(|&&v| v == self.me || echoed(v)).count();
                set.contains(&self.me) && 2 * yes > set.len()
            })
    }

    /// A majority of every set of this voter's configuration, this voter
    /// included where named, is in contact at `now`
    /// ([`Contact::in_contact`]).
    pub fn majority_contact(&self, now: u64) -> bool {
        let heard = |&&v: &&NodeId| self.in_contact(v, now);
        !self.config.sets.is_empty()
            && (self.config.sets.iter()).all(|set| 2 * set.iter().filter(heard).count() > set.len())
    }

    /// Whether a majority of every set of this voter's configuration, this
    /// voter included, echoed a report sent after `t` on the TAI clock: a quorum that
    /// outlived an incarnation started at `t`.
    pub fn heard_after(&self, t: u64) -> bool {
        let heard = |v: NodeId| v == self.me || self.voter_echo(v, t.saturating_add(1)).is_some();
        !self.config.sets.is_empty()
            && (self.config.sets.iter())
                .all(|set| 2 * set.iter().filter(|&&v| heard(v)).count() > set.len())
    }

    /// Initial readiness requires direct contact at `now` with
    /// a majority of the configured slots. Only current voters count,
    /// including this node if it votes. Reports can arrive before a
    /// peer joins or while it is a learner. Each peer names its slot
    /// in `Hello`, so two voting incarnations of one slot count once.
    pub fn booked_majority(&self, now: u64) -> bool {
        let heard = |p: &Peer| {
            p.slot.is_some() && p.id != self.me && self.member(p.id) && self.in_contact(p.id, now)
        };
        let first = |(i, p): &(usize, &Peer)| {
            heard(p)
                && !self.peers[..*i]
                    .iter()
                    .any(|q| heard(q) && q.slot == p.slot)
        };
        let own = usize::from(self.member(self.me));
        2 * (own + self.peers.iter().enumerate().filter(first).count()) > self.slots
    }

    /// Whether `voter` echoed a report sent less than w ago, or less than
    /// [`Timing::silence`] ago while each of the last 128 exchanges with it
    /// places its clock within g and leaves its echo time to come. A tick
    /// waits for its echoes up to its bound, so beside a voter that far away
    /// this one still commits. The best exchange alone would let one fast
    /// report vouch for a voter whose others come too late. The local voter
    /// always counts where named.
    pub fn in_contact(&self, voter: NodeId, now: u64) -> bool {
        let t = self.timing(now);
        let silence = t.silence();
        let within = |age: u64| {
            let from = now.saturating_add(1).saturating_sub(age);
            self.voter_echo(voter, from).is_some()
        };
        // An echo ages by the round trip, the period the peer answers in and
        // the one until the next; the third is for a report that is late.
        let fits = |x: &Exchange| {
            x.offset.unsigned_abs().saturating_add(x.rtt / 2) <= t.g
                && x.rtt.saturating_add(3 * PERIOD) <= silence
        };
        let steady = || {
            self.peer(voter)
                .is_some_and(|p| p.exchanges.is_full() && p.exchanges.iter().all(fits))
        };
        voter == self.me || within(t.w) || within(silence) && steady()
    }

    /// The newest `own` of `voter` this voter holds, heard directly or
    /// relayed by one hop, and when it was generated.
    pub fn heard(&self, voter: NodeId) -> Option<(u64, Own)> {
        let direct = self
            .peer(voter)
            .and_then(|p| p.last.as_ref())
            .map(|r| (r.sent_at, r.own));
        let relayed = self
            .peers
            .iter()
            .filter_map(|p| p.last.as_ref())
            .flat_map(|r| r.heard.iter())
            .filter(|h| h.voter == voter)
            .map(|h| (h.generated_at, h.own));
        direct.into_iter().chain(relayed).max_by_key(|(at, _)| *at)
    }

    /// Whether another voter may commit the tick that starts at `t` with
    /// other content than this voter read: it holds an entry that applies
    /// by then unresolved, or awaits one past its deadline, a voter it hears
    /// could not list one and this voter's log lacks what was left out, it
    /// stores a decision that takes a command back and does not know it
    /// committed, or it read the tick before such a decision or a late entry
    /// committed here. What it read says whether two voters hold the same ([`crate::timeline::Commands::read`]).
    pub fn in_doubt(&self, t: u64, now: u64) -> bool {
        let mut before = 0;
        self.doubted.is_some_and(|(from, to)| from <= t && t <= to)
            || self.taken_back > self.committed
            || self.left_out(t, now).is_some()
            || self.known.iter().any(|k| {
                let late = k.held == Held::Unresolved
                    || k.held == Held::Awaited && now >= self.deadline_under(k, before);
                before = before.max(unsettled(k));
                late && k.apply_ns <= t
            })
    }

    /// `digest` under this voter's key: two voters of two keys never compute
    /// one digest, since a naming one of them lacks can part them.
    pub(crate) fn keyed(&self, digest: u64) -> u64 {
        let key = self.own.key.unwrap_or_default();
        let words = key.as_chunks().0.iter();
        words.fold(digest, |d, b| mix(d, u64::from_le_bytes(*b)))
    }

    /// Records the branch of [`crate::withhold::step`] that decided a
    /// tick.
    pub fn set_branch(&mut self, branch: Branch) {
        self.branch = Some(branch);
    }

    /// The branch of [`crate::withhold::step`] that decided a tick last,
    /// taken.
    pub fn take_branch(&mut self) -> Option<Branch> {
        self.branch.take()
    }

    /// Counts a tick that ended at `end`, and that this voter withheld, as
    /// one whose result is not the set's: a state carried from tick to tick
    /// can hold it on. The voter is withdrawn from `end` on, no unit begun
    /// before resumes it, and until it resumes no digest of its ticks equals
    /// a peer's ([`Contact::apart`]). Nothing to a stateless component.
    pub fn missed(&mut self, end: u64) {
        if !self.stateless {
            self.withdraw(end);
            self.missed_end = self.missed_end.max(end);
            self.lost = true;
        }
    }

    /// Counts a tick that ended at `end`, and that the reducer halted, as
    /// missed ([`Contact::missed`]): it was not computed, so this voter's state
    /// lacks it, but for one taken since, at a tick that starts by then or
    /// later ([`Contact::took_state`]).
    pub(crate) fn lacks(&mut self, end: u64) {
        if end > self.taken_at {
            self.missed(end);
        }
    }

    /// A comparison showed the content of this withdrawn voter to differ from
    /// the set's: until it resumes no digest of its ticks equals a peer's
    /// ([`Contact::apart`]), with a state or without.
    fn loses(&mut self) {
        self.missed_end = self.missed_end.max(1);
        self.lost = true;
    }

    /// Counts a tick that ended at `end`, computed from a read that failed
    /// or bytes that went bad and not on air, as missed
    /// ([`Contact::missed`]): this voter's memory holds what the read gave.
    pub fn misread(&mut self, end: u64) {
        self.missed(end);
        if !self.stateless {
            self.misread_end = self.misread_end.max(end);
        }
    }

    /// Whether this voter, whose state is in doubt and which no better one
    /// keeps off the air at `now`, resets its memory before it goes on air
    /// with `tick`: its memory holds a misread, and so does that of every
    /// engine it hears. A reset pending counts. At most one in
    /// 60 s: in between the voter goes on with what it has.
    pub fn ask_reset(&mut self, tick: &Tick, now: u64) -> bool {
        let sound = |p: &Peer| {
            let Some(r) = p.last.as_ref() else {
                return false;
            };
            let runs = r.status.iter().filter(|s| s.output == tick.output);
            let newest = runs.max_by_key(|s| s.to);
            r.own.role == Role::Engine
                && r.own.built
                && !r.own.diverged
                && newest.is_none_or(|s| {
                    s.kind == Kind::Committed || [0, mark(p.id, false)].contains(&s.digest)
                })
        };
        self.judge_bad_reads(now, true);
        if self.reset.is_none()
            && self.misread_end != 0
            && (self.reset_asked).is_none_or(|at| now.saturating_sub(at) >= RESET_EVERY)
            && !(self.peers.iter()).any(|p| !self.silent(p.id, now) && sound(p))
        {
            (self.reset, self.reset_asked) = (Some(u64::MAX), Some(now));
        }
        self.reset.is_some()
    }

    /// Asks for the initial memory where this voter has none and, for
    /// [`NO_DONOR`], heard of no engine that has or [fills](Self::set_filling)
    /// one, while a majority hears this voter: the one that held the set's is
    /// gone, and no other can hand it over. A `Restart` still to apply builds
    /// the engines itself.
    pub(crate) fn ask_first(&mut self, now: u64) {
        let has = |(_, o): (NodeId, Own)| o.built || o.filling;
        let none = self.restart.is_none_or(|start| now >= start)
            && self.heard_after(now.saturating_sub(NO_DONOR))
            && !self.counted_own(now).any(has)
            && !self.relayed(now).any(has);
        self.no_donor = none.then(|| self.no_donor.unwrap_or(now));
        if self.reset.is_none() && self.no_donor.is_some_and(|at| now >= at + NO_DONOR) {
            (self.reset, self.reset_asked, self.no_donor) = (Some(u64::MAX), Some(now), None);
        }
    }

    /// Places the reset asked for, if any, at the tick that starts at
    /// `start`, which the reducer reads and the tick thread has not begun:
    /// whether the caller swaps the initial memory in there. No unit begun
    /// before resumes the voter.
    pub fn place_reset(&mut self, start: u64) -> bool {
        let places = self.reset == Some(u64::MAX);
        if places {
            self.reset = Some(start);
            self.missed(start);
        }
        places
    }

    /// Whether a tick that starts at `t` comes before a pending reset.
    pub fn resets_after(&self, t: u64) -> bool {
        self.reset.is_some_and(|r| t < r)
    }

    /// This voter decides the tick that starts at `t`. At the tick of a
    /// reset its memory is the initial one, and no naming applied by then
    /// resumes it; `halted` there, the tick was not computed and the reset
    /// is asked for again.
    pub(crate) fn note_reset(&mut self, t: u64, halted: bool) {
        let Some(r) = self.reset.filter(|&r| t >= r) else {
            return;
        };
        self.reset = halted.then_some(u64::MAX);
        if halted {
            return;
        }
        self.memory_sound(r);
        self.memory_from = r + 1;
    }

    /// The memory this voter has at `end` is the set's, whatever it holds.
    pub(crate) fn memory_sound(&mut self, end: u64) {
        if self.misread_end <= end {
            self.misread_end = 0;
        }
        self.bad_reads.retain(|b| b.tick.end > end);
    }

    /// Counts a withheld `tick`, read as `digest` tells, as missed
    /// ([`Contact::missed`]). It counts as a misread too
    /// ([`Contact::misread`]) unless no peer committed it on other inputs:
    /// filled alike, or never on air, it leaves the memory no worse than
    /// the set's.
    pub(crate) fn bad_read(&mut self, tick: &Tick, digest: u64, until: u64) {
        self.missed(tick.end);
        if !self.stateless {
            self.bad_reads.push(BadRead {
                tick: *tick,
                digest,
                until,
                withheld: Ids::new(),
            });
        }
    }

    fn note_bad_reads(&mut self, report: &Report) {
        if report.own.role != Role::Engine {
            return;
        }
        let from = report.from;
        let mut misread = 0;
        self.bad_reads
            .retain_mut(|b| match status_of(report, &b.tick) {
                Some(r) if r.kind == Kind::Committed => {
                    let own = r.digest ^ b.digest;
                    if ![0, mark(from, false), mark(from, true)].contains(&own) {
                        misread = misread.max(b.tick.end);
                    }
                    false
                }
                Some(r) if r.kind == Kind::Withheld && !b.withheld.contains(&from) => {
                    b.withheld.push(from).is_ok()
                }
                _ => true,
            });
        if misread != 0 {
            self.misread(misread);
        }
    }

    /// Judges the bad reads decided everywhere by `now`, or `all`: one that
    /// some engine may have committed on other inputs is a misread.
    fn judge_bad_reads(&mut self, now: u64, all: bool) {
        let judged = |b: &&BadRead| all || b.until < now;
        let may_be_on_air = |b: &&BadRead| {
            let configs = self.in_force(b.tick.end, now);
            configs.is_none_or(|mut c| {
                c.any(|c| {
                    c.sets.iter().flatten().any(|&v| {
                        let last = self.peer(v).and_then(|p| p.last.as_ref());
                        v != self.me
                            && last.is_none_or(|r| r.own.role != Role::Witness)
                            && !b.withheld.contains(&v)
                            && !self.held_silent(v, &b.tick, now)
                    })
                })
            })
        };
        let bad = self.bad_reads.iter().filter(judged).filter(may_be_on_air);
        let end = bad.map(|b| b.tick.end).max();
        self.bad_reads.retain(|b| !judged(&b));
        if let Some(end) = end {
            self.misread(end);
        }
    }

    /// Counts a naming of another that applied at `at` as missed
    /// ([`Contact::missed`]): that one's state may not be this voter's. A
    /// state in doubt before is no more lost by it.
    pub fn missed_naming(&mut self, at: u64) {
        let lost = self.lost || self.apart() == 0;
        self.missed(at);
        self.lost = lost;
    }

    /// Counts a withheld tick whose status expired by `now` as missed where an
    /// engine did not tell what became of it: that one may have committed it
    /// from other reads.
    fn judge_untold(&mut self, now: u64) {
        let engine = |p: &&Peer| p.last.as_ref().is_none_or(|r| r.own.role == Role::Engine);
        let told = |s: &Status| (self.peers.iter().filter(engine)).all(|p| s.told.contains(&p.id));
        let unheard =
            |s: &&Status| s.until < now && s.kind == Kind::Withheld && !s.settled && !told(s);
        let end = self.ticks.iter().filter(unheard).map(|s| s.end).max();
        if let Some(end) = end.filter(|_| self.apart() == 0) {
            self.missed(end);
        }
    }

    /// Judges at `now` the ticks whose status this voter set only after their
    /// time: against the newest reports, which came before that, and as the
    /// next report would ([`Contact::judge_untold`]).
    pub(crate) fn judge_withheld(&mut self, now: u64) {
        for i in 0..self.peers.len() {
            if let Some(report) = self.peers[i].last.take() {
                self.note_other(&report);
                self.peers[i].last = Some(report);
            }
        }
        self.judge_untold(now);
    }

    /// What a digest of this voter's ticks is combined with (xor) while its
    /// state may differ from the set's since [`Contact::missed`], 0 while
    /// it does not: a digest covers what a tick read, not the state it ran
    /// on. Its value tells the peers whether the memory holds a misread
    /// ([`Contact::ask_reset`]).
    pub fn apart(&self) -> u64 {
        match self.missed_end {
            0 => 0,
            _ => mark(self.me, self.misread_end != 0),
        }
    }

    /// Whether a peer's newest report shows `tick` committed.
    pub fn committed_by_peer(&self, tick: &Tick) -> bool {
        !self.committers(tick.output, tick.index).is_empty()
    }

    /// Records this voter's status of `tick` for its reports until
    /// `until`, replacing an earlier one of the same tick.
    pub fn set_status(
        &mut self,
        tick: &Tick,
        kind: Kind,
        digest: u64,
        rank: u8,
        silence: Ids,
        until: u64,
    ) {
        let status = Status {
            output: tick.output,
            index: tick.index,
            kind,
            digest,
            apart: self.held_apart(tick).unwrap_or(self.apart()),
            rank,
            silence,
            until,
            end: tick.end,
            settled: false,
            told: Ids::new(),
        };
        let bound = self
            .withheld_end
            .iter_mut()
            .find(|(o, _)| *o == tick.output);
        match bound {
            Some((_, e)) if !self.shadow && kind == Kind::Withheld => *e = (*e).max(tick.end),
            Some(_) => {}
            None if self.shadow => self.withheld_end.push((tick.output, tick.start)),
            None if kind == Kind::Withheld => self.withheld_end.push((tick.output, tick.end)),
            None => {}
        }
        let same = |s: &&mut Status| s.output == tick.output && s.index == tick.index;
        match self.ticks.iter_mut().find(same) {
            Some(s) => *s = status,
            None => self.ticks.push(status),
        }
    }

    /// Puts this voter in shadow, or takes it out. In shadow
    /// [`crate::withhold::step`] withholds every tick, and those ticks do
    /// not count against resuming by hash: the first unit whose hash
    /// equals a committed one, or a rank order naming this voter first,
    /// resumes it and ends shadow. Taken out, it drops the units it awaits
    /// ([`Contact::await_unit`]), as every other way out of shadow does.
    pub fn set_shadow(&mut self, shadow: bool) {
        self.shadow = shadow;
        if !shadow {
            self.awaited.clear();
            self.shadow_units.clear();
        }
    }

    pub fn shadow(&self) -> bool {
        self.shadow
    }

    /// Whether shadow keeps this voter from committing at `now`. A state
    /// that may differ from the set's ([`Contact::apart`]) leaves the output
    /// to a peer it hears that committed a tick, or whose state does not:
    /// one that reports a tick under digest 0, or none yet. With none left
    /// it commits through by its rank alone, so the output is not dark until
    /// a naming. A stateless one that lost a comparison always does: it writes
    /// a tick nobody else does.
    pub fn shadowed(&self, now: u64) -> bool {
        let better = |r: &Report| {
            let of = |s: &Run| s.kind == Kind::Committed || s.digest == 0;
            let state = r.own.role == Role::Engine
                && r.own.built
                && !r.own.diverged
                && r.own.clock_verified
                && r.departing.is_none()
                && !self.other_key(r.own.key, now);
            state && (r.status.is_empty() || r.status.iter().any(of))
        };
        self.shadow
            && (self.apart() == 0
                || !self.stateless
                    && (self.peers.iter())
                        .filter(|p| !self.silent(p.id, now))
                        .filter_map(|p| p.last.as_ref())
                        .any(better))
    }

    /// The join of this voter is done at `now`: its log applied through
    /// the newest commit it knew, and its state built
    /// ([`Contact::built`]). The first such call counts.
    pub fn set_joined(&mut self, now: u64) {
        if self.own.built {
            self.joined.get_or_insert(now);
        }
    }

    /// Whether this voter's join was done by `t` ([`Contact::set_joined`]).
    pub fn joined_by(&self, t: u64) -> bool {
        self.joined.is_some_and(|j| t >= j)
    }

    /// Whether this voter's state is established at `t`: its join was
    /// done by then, its state built since, and the naming in force at
    /// `t` names its key.
    pub fn established(&self, t: u64) -> bool {
        self.joined_by(t) && !self.version_mismatch(t)
    }

    /// Ends shadow unverified, as a naming that puts this voter first
    /// does, for a voter none of whose outputs is hashed: once a tick it
    /// withheld there completes `units`, a unit on every output, each
    /// computed whole in shadow and after its state was established
    /// ([`Contact::established`]). A unit is whole in shadow once it
    /// started at or after `Contact::withheld_end` and the last
    /// [`Contact::missed`]. One whose state is lost has no
    /// hash to show its state equal again: it diverges instead, once a peer
    /// commits whose state it can take. Whether it left.
    pub fn leave_shadow_unverified(
        &mut self,
        now: u64,
        mut units: impl Iterator<Item = (u16, Option<Unit>)>,
    ) -> bool {
        let whole = |(o, u): (u16, Option<Unit>)| {
            u.is_some_and(|u| {
                u.start >= self.missed_end
                    && self.withheld_end(o).is_some_and(|e| u.start >= e)
                    && self.established(u.start)
            })
        };
        let whole = self.shadow && units.all(whole);
        let missed = self.lost && !self.stateless;
        if whole && !missed {
            // Nothing compared the state.
            self.resume_through(0);
        } else if whole && self.committing_donor(now) {
            self.diverge();
        }
        whole && !missed
    }

    /// Withdraws this voter from the tick starting at `from` on, every
    /// output alike: from then it commits only through on evidence.
    pub fn withdraw(&mut self, from: u64) {
        self.own.withdrawn = Some(self.own.withdrawn.map_or(from, |w| w.min(from)));
    }

    /// Ends a withdrawal and shadow; a diverged voter stays withdrawn, and
    /// so does one whose memory is reset at a tick to come. Its state is the
    /// set's, whatever a peer committed so far.
    pub fn resume(&mut self) {
        self.resume_through(u64::MAX);
    }

    /// [`Contact::resume`] on a state shown to be the set's at `end`: a tick
    /// that ends later and that a peer committed from other reads still puts
    /// it in doubt.
    pub(crate) fn resume_through(&mut self, end: u64) {
        if !self.diverged && self.reset.is_none() {
            self.own.withdrawn = None;
            self.missed_end = 0;
            self.memory_sound(end);
            self.lost = false;
            let equal = self.ticks.iter_mut().filter(|s| s.end <= end);
            equal.for_each(|s| s.settled = true);
            self.shadow = false;
            self.awaited.clear();
            self.shadow_units.clear();
        }
    }

    /// The function state differs from what the log decided: the voter
    /// withdraws, and withholds every tick it has not decided yet until a
    /// resync replaces its state.
    pub fn diverge(&mut self) {
        self.withdraw(0);
        self.diverged = true;
        let processed = self.own.processed.unwrap_or(u64::MAX);
        self.diverged_from.get_or_insert(processed);
        self.own.diverged = true;
        self.awaited.clear();
        self.shadow_units.clear();
    }

    pub fn diverged(&self) -> bool {
        self.diverged
    }

    /// Whether a committed decision contradicted the timeline the tick
    /// decided last was computed from.
    pub(crate) fn set_contradicted(&mut self, contradicted: bool) {
        self.contradicted = contradicted;
    }

    /// Diverges this voter over a timeline a committed decision
    /// contradicted, without a tick computed from it.
    pub fn contradict(&mut self) {
        self.set_contradicted(true);
        self.diverge();
    }

    /// The unit and the log index of the committed verdict that diverged
    /// this voter, if it is diverged and a verdict did.
    pub fn diverged_by(&self) -> Option<(u64, u64)> {
        self.diverged_by
    }

    pub fn withdrawn(&self) -> Option<u64> {
        self.own.withdrawn
    }

    /// The other engine voters' statuses of `tick`, judged at `now`, for a
    /// voter that holds it with `digest` at `rank`. Each other engine
    /// voter gives evidence when it:
    ///
    /// - withheld the tick;
    /// - holds it at a lower rank, or to a voter whose state may be wrong
    ///   ([`Contact::apart`]) at the same rank under a higher id;
    /// - holds or committed it with an equal digest;
    /// - is silent: a majority of every set of each configuration in force
    ///   for the tick, this voter included, held it silent in reports sent
    ///   at or after the tick's due time, and none of them ever received a
    ///   report it sent at or after the tick's fence point `end - w`.
    ///
    /// Every engine voter of those configurations is asked: the newest one
    /// of this voter's log, and each earlier one a voter whose log lags may
    /// still pass the fence under.
    ///
    /// The last holds only of a voter that did not pass the fence for the
    /// tick: passing takes a majority that echoed such a report, and the
    /// two majorities share a voter. If the report reached that one first,
    /// it never states the silence; if it stated the silence first, its
    /// echo says so and is void.
    ///
    /// That a voter withheld or holds the tick counts only in a report that
    /// echoes one this voter sent at or after the fence point: on a clock
    /// that ran ahead a voter withholds a tick long before that point, and
    /// a process started since may commit it.
    ///
    /// A voter that committed the tick with another digest, or that
    /// committed it through on this voter's silence, makes it withhold.
    /// Being withdrawn is no evidence: a withdrawn voter still commits
    /// through, so only its status shows what it did with the tick.
    pub fn evidence(&self, tick: &Tick, digest: u64, rank: u8, now: u64) -> Evidence {
        let mut silence = Ids::new();
        let mut seen = Ids::new();
        let Some(configs) = self.in_force(tick.end, now) else {
            return Evidence::Wait;
        };
        let from = tick.end.saturating_sub(self.timing(tick.start).w);
        for &v in configs.flat_map(|c| c.sets.iter().flatten()) {
            if v == self.me || seen.contains(&v) {
                continue;
            }
            let _ = seen.push(v);
            let last = self.peer(v).and_then(|p| p.last.as_ref());
            if last.is_some_and(|r| r.own.role == Role::Witness) {
                continue;
            }
            match last.and_then(|r| status_of(r, tick)) {
                Some(run) if run.kind == Kind::Committed => {
                    if run.digest != digest || run.silence.contains(&self.me) {
                        return Evidence::Withhold;
                    }
                    continue;
                }
                Some(run)
                    if last.is_some_and(|r| self.echo(r, from).is_some())
                        && (run.kind == Kind::Withheld
                            || run.digest == digest
                            || run.rank > rank
                            || self.apart() != 0 && run.rank == rank && v > self.me) =>
                {
                    continue;
                }
                _ => {}
            }
            if self.held_silent(v, tick, now) {
                let _ = silence.push(v);
                continue;
            }
            return Evidence::Wait;
        }
        Evidence::Through(silence)
    }

    /// Whether a majority of every set of each configuration in force for
    /// `tick`, this voter included, held `voter` silent in reports sent at
    /// or after its due time and had received none it sent at or after its
    /// fence point. While `voter` may not follow a change of w or M yet,
    /// the later due time and the earlier fence point count, and none does
    /// while this voter cannot tell them.
    fn held_silent(&self, voter: NodeId, tick: &Tick, now: u64) -> bool {
        let Some((w, m)) = self.timing_high(voter, tick.start, now) else {
            return false;
        };
        let from = tick.end.saturating_sub(w);
        let due = tick.due + (m - self.timing(tick.start).m);
        let holds = |v: NodeId| {
            if v == self.me {
                let told = self.peer(voter).zip(self.told_floor());
                return now >= due
                    && self.silent(voter, now)
                    && told.is_some_and(|(p, floor)| p.heard_through.max(floor) < from);
            }
            let last = self.peer(v).and_then(|p| p.last.as_ref());
            last.is_some_and(|r| {
                let stated = |s: &Silent| s.voter == voter && s.heard_through < from;
                r.sent_at >= due && r.silent.iter().any(stated)
            })
        };
        let configs = self.in_force(tick.end, now);
        !self.config.sets.is_empty()
            && configs.is_some_and(|mut c| {
                c.all(|c| {
                    c.sets.iter().all(|set| {
                        let yes = set.iter().filter(|&&v| v != voter && holds(v)).count();
                        2 * yes > set.len()
                    })
                })
            })
    }

    /// This voter commits a tick through at `now` counting the silence of
    /// `voters`: its later echoes to them say so.
    pub(crate) fn state_silence(&mut self, voters: &[NodeId], now: u64) {
        for p in self.peers.iter_mut().filter(|p| voters.contains(&p.id)) {
            p.silent_at = p.silent_at.max(now);
        }
    }

    /// The log indices this voter holds unresolved: entries whose commit
    /// it did not know by their apply deadline. Its reducer applies none
    /// of their commands until the leader decides them.
    pub fn unresolved_here(&self) -> impl Iterator<Item = u64> + '_ {
        let own = self.known.iter().filter(|k| k.held == Held::Unresolved);
        own.map(|k| k.log_id.index)
    }

    /// The log indices this voter or an engine voter in contact holds
    /// unresolved, as far as the reports list them.
    pub fn unresolved_anywhere(&self, now: u64) -> std::collections::BTreeSet<u64> {
        let peers = self.peers.iter().filter(|p| !self.silent(p.id, now));
        let peers = peers
            .filter_map(|p| p.last.as_ref())
            .flat_map(|r| r.unresolved.iter());
        self.unresolved_here().chain(peers.copied()).collect()
    }

    /// Whether this voter or an engine voter in contact committed the
    /// entry at `index`, does not hold it unresolved and processed past
    /// `apply_ns`: its function state holds the entry's commands. A report
    /// whose unresolved list is full counts for nothing, since it may
    /// leave the entry out. Nor does an engine that diverged before
    /// `apply_ns`: it withheld every tick that holds the commands, and an
    /// entry that stood for it would diverge the sound engines that hold it
    /// unresolved, the last one too.
    pub fn applied_by_some(&self, index: u64, apply_ns: u64, now: u64) -> bool {
        let lost = |diverged_from: Option<u64>| diverged_from.is_some_and(|p| p < apply_ns);
        let own = !lost(self.diverged_from) && self.applied_here(index, apply_ns);
        own || self
            .peers
            .iter()
            .filter(|p| !self.silent(p.id, now) && !lost(p.diverged_from))
            .filter_map(|p| p.last.as_ref())
            .any(|r| r.own.role == Role::Engine && applied_there(r, index, apply_ns))
    }

    /// Whether this voter committed the entry at `index` in time and
    /// processed past `apply_ns`.
    fn applied_here(&self, index: u64, apply_ns: u64) -> bool {
        let mut known = self.known.iter();
        self.committed.is_some_and(|c| c.index >= index)
            && self.own.processed.is_some_and(|p| p >= apply_ns)
            && !known.any(|k| k.log_id.index == index && k.held != Held::InTime)
    }

    /// The fault this voter halted on, as
    /// [`Commands::fault`](crate::timeline::Commands::fault) gives it.
    pub fn set_fault(&mut self, fault: Option<crate::report::Fault>) {
        self.fault = fault;
    }

    /// The faults the engine voters counted at `now` halted on, this voter
    /// included, by voter.
    pub fn faults(&self, now: u64) -> std::vec::Vec<(NodeId, crate::report::Fault)> {
        let own = (self.own.role == Role::Engine)
            .then_some(self.fault)
            .flatten()
            .map(|f| (self.me, f));
        let peers = self
            .peers
            .iter()
            .filter(|p| !self.silent(p.id, now))
            .filter_map(|p| Some((p.id, p.last.as_ref()?)))
            .filter(|(_, r)| r.own.role == Role::Engine)
            .filter_map(|(id, r)| Some((id, r.fault?)));
        own.into_iter().chain(peers).collect()
    }

    /// Whether this voter halted at `now` on a fault that falls on no
    /// command and is its own: every other engine in contact processed past
    /// the faulted tick or reports a fault as well, at most half of the
    /// engines halt on one, and another commits. No verdict tells it so.
    pub fn faulted_alone(&self, now: u64) -> bool {
        let Some(own) = self.fault.filter(|f| f.commands.is_none()) else {
            return false;
        };
        let faults = self.faults(now);
        let sound: std::vec::Vec<Own> = (self.counted_own(now))
            .filter(|(id, _)| !faults.iter().any(|(v, _)| v == id))
            .map(|(_, o)| o)
            .collect();
        2 * faults.len() <= self.engines()
            && sound.iter().all(|o| o.processed > Some(own.at))
            && sound.iter().any(|o| self.committing(o, now))
    }

    /// Whether the leader may enter the timing `to` after `from` at `now`:
    /// a lower w or M waits until every engine voter is heard. Voters count
    /// the silence of one that does not follow a lowering by the values
    /// before it ([`Contact::evidence`]), so they would withhold on it for
    /// as long as it stays a voter.
    pub fn may_enter(&self, from: &Timing, to: &Timing, now: u64) -> bool {
        let heard = |&v: &NodeId| {
            let last = self.peer(v).and_then(|p| p.last.as_ref());
            v == self.me
                || !self.silent(v, now)
                || last.is_some_and(|r| r.own.role == Role::Witness)
        };
        (to.w >= from.w && to.m >= from.m) || self.config.sets.iter().flatten().all(heard)
    }

    /// The engine voters of the configuration: every member but those
    /// that report themselves a witness. One never heard counts.
    pub fn engines(&self) -> usize {
        let mut seen = Ids::new();
        for &v in self.config.sets.iter().flatten() {
            let role = match v == self.me {
                true => Some(self.own.role),
                false => self
                    .peer(v)
                    .and_then(|p| p.last.as_ref())
                    .map(|r| r.own.role),
            };
            if role != Some(Role::Witness) && !seen.contains(&v) {
                let _ = seen.push(v);
            }
        }
        seen.len()
    }

    /// What each engine voter counted at `now` reports of the command at
    /// `slot`: faulted on it, applied it ([`Contact::applied_by_some`]'s
    /// test, for that voter alone, and not replaying its log), or neither
    /// yet.
    pub fn seen(&self, slot: &crate::timeline::Slot, now: u64) -> std::vec::Vec<(NodeId, Seen)> {
        let (a, index) = (slot.0, slot.1);
        let own = (self.own.role == Role::Engine).then(|| {
            let applied = !self.own.replaying && self.applied_here(index, a);
            (self.me, self.fault, applied)
        });
        let peers = self
            .peers
            .iter()
            .filter(|p| !self.silent(p.id, now))
            .filter_map(|p| Some((p.id, p.last.as_ref()?)))
            .filter(|(_, r)| r.own.role == Role::Engine)
            .map(|(id, r)| {
                let applied = !r.own.replaying && applied_there(r, index, a);
                (id, r.fault, applied)
            });
        own.into_iter()
            .chain(peers)
            .map(|(id, fault, applied)| {
                let seen = match fault.filter(|f| f.covers(slot)) {
                    Some(f) => Seen::Faulted(f.stage),
                    None if applied => Seen::Applied,
                    None => Seen::Pending,
                };
                (id, seen)
            })
            .collect()
    }

    /// This voter's rank for a tick starting at `t`, under the order
    /// committed last that applies by then; 0 before any. A stateless voter
    /// that lost a comparison ranks after every one that did not.
    pub fn rank(&self, t: u64) -> u8 {
        match self.baseline_at(t) {
            _ if self.stateless && self.apart() != 0 => u8::MAX,
            Some(o) => crate::baseline::rank(&o.ids, self.me, o.late),
            None => 0,
        }
    }

    /// Whether the order that applies at `t` names this voter its
    /// baseline, learned in time, from or after the start of its
    /// withdrawal: it resumes there. A diverged voter never does.
    pub fn named_from(&self, t: u64) -> bool {
        let Some(w) = self.own.withdrawn else {
            return false;
        };
        !self.diverged
            && self
                .baseline_at(t)
                .filter(|o| o.at >= w.max(self.memory_from) && !o.late)
                .is_some_and(|o| o.ids.first() == Some(&self.me))
    }

    /// Whether a committed verdict agreed with `voter` since the last that
    /// named it diverged or it reported its state unbuilt or diverged.
    pub fn verified(&self, voter: NodeId) -> bool {
        self.verified.contains(&voter)
    }

    /// This voter's id.
    pub fn me(&self) -> NodeId {
        self.me
    }

    /// Whether the naming in force at `now` names no baseline: one left
    /// while no other engine agreed with it.
    pub fn unnamed(&self, now: u64) -> bool {
        self.baseline_at(now).is_some_and(|o| o.ids.is_empty())
    }

    /// The baseline of the naming in force at `now`, its first voter.
    pub fn baseline(&self, now: u64) -> Option<NodeId> {
        self.baseline_at(now)?.ids.first().copied()
    }

    /// How far what the newest report of an engine not held silent shows
    /// processed can trail the tick at `t`: it was sent within
    /// [`Timing::silence`] of now, on a clock within 2g, and at its send
    /// every tick past its hold end,
    /// w + D after the instant this voter decides a tick at the earliest,
    /// was processed.
    fn trail(&self, t: u64) -> u64 {
        2 * (self.timing(t).silence() + self.timing(t).g)
    }

    /// Whether this voter, whose component carries state, leaves the naming
    /// in force at `t` that puts it first, as if learned late: at `now` it
    /// hears an engine commit, or a voter it hears relays that one does, that
    /// processed up to `t`, less what the newest report of one not silent can
    /// trail by. That one resumed after the naming was stamped, or the leader
    /// does not hear it, and this voter's state may differ from its. Where
    /// this voter's state is in doubt, one that committed a tick this voter
    /// withheld, that long ago at most, counts too: others resume on its
    /// units.
    pub fn leaves_naming(&mut self, t: u64, now: u64) -> bool {
        let trail = self.trail(t);
        let near = |end: Option<u64>| end.is_some_and(|e| e + trail >= t);
        let commits = |p: &Peer| {
            p.last.as_ref().is_some_and(|r| {
                r.own.role == Role::Engine
                    && (self.committing(&r.own, now) && near(r.own.processed)
                        || self.apart() != 0 && near(p.on_air_to))
            })
        };
        let leaves = !self.stateless
            && ((self.peers.iter())
                .filter(|p| !self.silent(p.id, now))
                .any(commits)
                || (self.relayed(now)).any(|(_, o)| self.committing(&o, now) && near(o.processed)));
        if leaves && let Some(o) = self.baselines.iter_mut().rev().find(|o| o.at <= t) {
            o.late = true;
        }
        leaves
    }

    /// Whether an engine this voter hears processed up to `t`, less what its
    /// report can trail by, and has not told what it did with a tick this
    /// voter withheld. It can have committed that one by its rank, before
    /// the naming in force applied or since. One that replays its log at a
    /// start commits none, and tells of none.
    pub fn withheld_untold(&self, t: u64, now: u64) -> bool {
        let trail = self.trail(t);
        let withheld = |s: &&Status| s.kind == Kind::Withheld && !s.settled;
        let hides = |s: &Status, r: &Report| {
            r.own.role == Role::Engine
                && !r.own.replaying
                && r.own.processed.is_some_and(|p| p + trail >= t)
                && !s.told.contains(&r.from)
        };
        !self.stateless
            && (self.ticks.iter().filter(withheld)).any(|s| {
                (self.peers.iter())
                    .filter(|p| !self.silent(p.id, now))
                    .filter_map(|p| p.last.as_ref())
                    .any(|r| hides(s, r))
            })
    }

    /// The engines this voter holds silent while one it hears, such as the
    /// witness, relays their `own`.
    fn relayed(&self, now: u64) -> impl Iterator<Item = (NodeId, Own)> + '_ {
        (self.peers.iter())
            .filter(move |p| self.silent(p.id, now))
            .filter_map(move |p| Some((p.id, self.fresh(p.id, now)?)))
            .filter(|(_, own)| own.role == Role::Engine)
    }

    /// Whether engine `voter` hangs at `now`: it reports on, or another voter
    /// relays that it does, and processes no more. What it last processed lies
    /// further behind the newest end an engine heard processed than that of one
    /// at work can: a tick of `tick` ns, which it processes as one, its hold
    /// and the age of its report, on a clock within 2g. Heard through another
    /// voter alone, its word can be older still. In a roll that changes the
    /// depth, one at work whose compute allowance is a tick longer than that
    /// engine's can trail by more, at ticks above 32 ms. As for [`Contact::estimate`], an engine whose clock is unverified or
    /// judged out sets no newest end, nor does one that replays its log, which
    /// counts as processed up to now.
    pub fn hangs(&self, voter: NodeId, tick: u64, now: u64) -> bool {
        let sets = |id: NodeId, o: &Own| {
            let verified = match id == self.me {
                true => self.clock_verified(now),
                false => o.clock_verified,
            };
            verified && !o.replaying && !self.clock_out.contains(&id)
        };
        let newest = (self.counted_own(now))
            .filter(|(id, o)| sets(*id, o))
            .filter_map(|(_, o)| o.processed)
            .max();
        let own = match voter == self.me {
            true => Some(self.own),
            false => self.fresh(voter, now),
        };
        let processed = own.and_then(|o| o.processed);
        processed.is_some_and(|p| newest.is_some_and(|n| p + tick + self.trail(now) < n))
    }

    /// Whether an engine voter that is not silent gives no evidence: it is
    /// heard through another voter alone, it decides no tick yet, as it
    /// starts or replays its log, or none any more, as it hangs. A tick
    /// lasts `tick` ns.
    pub(crate) fn engine_untelling(&self, tick: u64, now: u64) -> bool {
        let voters = self.peers.iter().map(|p| p.id).filter(|&v| self.member(v));
        let mut owns = voters.filter_map(|v| Some((v, self.fresh(v, now)?)));
        owns.any(|(v, o)| {
            let undecided = o.replaying || o.processed.is_none() || self.hangs(v, tick, now);
            o.role == Role::Engine && (undecided || self.silent(v, now))
        })
    }

    /// Where the next rank order after `t` applies, for a voter that is
    /// withdrawn, whichever engine it names first: that one resumes only once
    /// it is told what every other did with each tick it withheld
    /// ([`Contact::withheld_untold`]).
    pub(crate) fn named_next(&self, t: u64) -> Option<u64> {
        self.own.withdrawn?;
        self.baselines.iter().map(|o| o.at).find(|&at| at > t)
    }

    /// When the rank order in force at `t` applied, if that was since this
    /// voter withdrew and it names another first. That one commits
    /// unverified, so its state may not be this voter's.
    pub fn named_other_from(&self, t: u64) -> Option<u64> {
        let w = self.own.withdrawn?;
        let o = self.baseline_at(t).filter(|o| o.at >= w)?;
        (*o.ids.first()? != self.me).then_some(o.at)
    }

    /// The latest apply point of the namings this voter knows, 0 for none.
    pub fn last_naming(&self) -> u64 {
        self.baselines.iter().map(|o| o.at).max().unwrap_or(0)
    }

    /// Makes room for one more rank order: the oldest that names the key of
    /// the one before it goes, else the oldest. A tick is of the key in
    /// force at its outputs' last switch point, which with audio lies many
    /// namings back, so the first naming of a key outlives the later ones.
    fn forget_order(&mut self) {
        if self.baselines.is_full() {
            let same = self.baselines.windows(2).position(|o| o[0].key == o[1].key);
            self.baselines.remove(same.map_or(0, |i| i + 1));
        }
    }

    fn baseline_at(&self, t: u64) -> Option<&Order> {
        self.baselines.iter().rev().find(|o| o.at <= t)
    }

    /// Whether `voter` is this one, or reported within `lapse` before `now`.
    pub(crate) fn heard_within(&self, voter: NodeId, lapse: u64, now: u64) -> bool {
        let heard = |p: &Peer| p.last.is_some() && now < p.rx_at + lapse;
        voter == self.me || self.peer(voter).is_some_and(heard)
    }

    /// The engine voters of the newest configuration as the leader sees
    /// them, this voter included, for [`crate::baseline::Naming::name`].
    /// A voter not heard yet is left out.
    pub fn candidates(&self, now: u64) -> Vec<crate::baseline::Candidate> {
        let on_air_unheard =
            |v: NodeId| (self.relayed(now)).any(|(id, o)| id == v && self.committing(&o, now));
        let mut seen = Ids::new();
        let mut out = Vec::new();
        for &v in self.config.sets.iter().flatten() {
            if seen.contains(&v) {
                continue;
            }
            let _ = seen.push(v);
            let (own, revision, heard) = if v == self.me {
                let mut own = self.own;
                own.clock_verified = self.clock_verified(now);
                (own, self.revision, true)
            } else {
                match self.peer(v).and_then(|p| p.last.as_ref()) {
                    Some(r) => (r.own, r.revision, !self.silent(v, now)),
                    None => continue,
                }
            };
            if own.role != Role::Engine {
                continue;
            }
            out.push(crate::baseline::Candidate {
                id: v,
                heard,
                clock_verified: own.clock_verified,
                excluded: self.clock_out.contains(&v),
                built: own.built,
                filling: own.filling,
                ready: own.ready,
                diverged: own.diverged,
                verified: self.verified(v),
                off_base: false,
                committing: self.committing(&own, now),
                on_air: self.on_air(v),
                unheard: !self.stateless && on_air_unheard(v),
                key: own.key,
                versions: own.versions,
                revision,
                departing: self.departing_of(v).is_some(),
            });
        }
        out
    }

    /// Whether an engine voter in contact computes under another key than
    /// the naming in force: only then does a naming need the revision a
    /// roll moves the engines to.
    pub fn mixed_keys(&self, now: u64) -> bool {
        (self.candidates(now).iter()).any(|c| c.heard && self.other_key(c.key, now))
    }

    /// Whether the newest tick `voter` decided is committed, by its index,
    /// as its status or its newest report says.
    fn on_air(&self, voter: NodeId) -> bool {
        let newest = |ticks: &mut dyn Iterator<Item = (u64, Kind)>| {
            let decided = ticks.filter(|(_, k)| *k != Kind::Held);
            decided.max_by_key(|(t, _)| *t).map(|(_, k)| k) == Some(Kind::Committed)
        };
        match voter == self.me {
            true => newest(&mut self.ticks.iter().map(|s| (s.index, s.kind))),
            false => (self.peer(voter).and_then(|p| p.last.as_ref()))
                .is_some_and(|r| newest(&mut r.status.iter().map(|r| (r.to, r.kind)))),
        }
    }

    /// The peer this engine takes a class-3 core from at `now`: an engine
    /// heard and not held silent, of this engine's key and config hash,
    /// built and not diverged; one committing first, then the lowest id.
    /// `None` while no peer qualifies.
    pub fn donor(&self, now: u64) -> Option<NodeId> {
        let key = self.own.key?;
        self.peers
            .iter()
            .filter(|p| !self.silent(p.id, now))
            .filter_map(|p| Some((p.id, p.last.as_ref()?.own)))
            .filter(|(_, o)| {
                o.role == Role::Engine
                    && o.built
                    && !o.diverged
                    && o.key == Some(key)
                    && o.config_hash == self.own.config_hash
            })
            .min_by_key(|(id, o)| (!self.committing(o, now), *id))
            .map(|(id, _)| id)
    }

    /// Whether an engine peer of this voter's config hash commits, of any
    /// key, and no `Departure` of it is in the log: a donor a diverged voter
    /// resyncs beside. It joins on the leader's snapshot, which every key
    /// shares.
    pub fn committing_donor(&self, now: u64) -> bool {
        let leaves = |v| self.departures.iter().any(|(_, d, _)| d.voter == v);
        self.peers.iter().any(|p| {
            p.last.as_ref().is_some_and(|r| {
                r.own.role == Role::Engine
                    && r.own.config_hash == self.own.config_hash
                    && !self.silent(p.id, now)
                    && !leaves(p.id)
                    && self.committing(&r.own, now)
            })
        })
    }

    /// Whether this voter is a departing engine whose state is sound and no
    /// other engine stays that may take the lead: it has to lead then, so
    /// that a diverged engine or a replacement can take that state. By the
    /// rule a witness hands over to it ([`Contact::successor`]), so a sound
    /// peer that stays counts also while its log is ahead. Without contact
    /// to a majority it cannot tell a lost engine from its own lost link.
    pub fn departs_last_sound(&self, now: u64) -> bool {
        let stays = |&v: &NodeId| self.takes_over(v, false, now);
        let sound = self.own.role == Role::Engine && self.own.built && !self.diverged;
        let alone = !self.voters().iter().any(stays);
        self.departs() && sound && alone && self.majority_contact(now)
    }

    /// Whether `voter` departs as the last engine whose state is sound while
    /// one in contact that is not could take that state in a resync: its
    /// departure waits for it. A decision on an entry an engine holds
    /// unresolved, or can hold so unseen ([`Peer::unseen`]), can diverge it,
    /// so that engine is not known to be sound before it processed a tick
    /// with the decision.
    fn last_sound(&self, voter: NodeId, now: u64) -> bool {
        let sound = |o: &Own, held: bool, settling: Option<u64>| {
            let settled = settling.is_none_or(|s| o.processed > Some(s));
            o.role == Role::Engine && o.built && !o.diverged && !held && settled
        };
        // An engine voter in contact, and whether its state is sound.
        let engine = |v: NodeId| match v == self.me {
            true => {
                let held = self.unresolved_here().next().is_some();
                Some((self.own, sound(&self.own, held, self.settling)))
            }
            false => {
                let p = self.peer(v).filter(|_| !self.silent(v, now))?;
                let r = p.last.as_ref()?;
                // What it committed past this voter's log can hold a decision.
                let ahead = r.committed > self.committed;
                let held = !r.unresolved.is_empty() || p.unseen.is_some() || ahead;
                Some((r.own, sound(&r.own, held, p.settling)))
            }
        };
        let others = || (self.voters().into_iter().filter(|&v| v != voter)).filter_map(engine);
        engine(voter).is_some_and(|(o, _)| sound(&o, false, None))
            && !others().any(|(_, sound)| sound)
            && others().any(|(o, _)| o.role == Role::Engine && o.built)
    }

    /// Whether this diverged engine asks to leave and join again as
    /// a fresh incarnation, which takes the set's state: a donor commits
    /// ([`Contact::committing_donor`]), and this one is built, or halted
    /// alone ([`Contact::set_halted_alone`]): an unbuilt one takes a donor's
    /// state at a tick it processes, and a halted one processes none. It
    /// leaves at the
    /// apply of its resync `Departure` ([`Contact::resynced`]), which the
    /// leader commits through the departure gate ([`Contact::grant`]).
    pub fn resync(&self, now: u64) -> bool {
        self.diverged && (self.own.built || self.halted_alone) && self.committing_donor(now)
    }

    /// Whether the leader commits a resync `Departure` of `voter` at `now`:
    /// the voters of the newest configuration other than it that the
    /// leader hears, itself, the witness and diverged voters included,
    /// are a majority of every set, since a diverged voter keeps its store
    /// and its vote; another engine voter commits, of any key; and every
    /// other engine voter is heard, built and not filling, and committing,
    /// withdrawn, or diverged and so waiting for its own resync, or
    /// withholds for its key alone. A withdrawn engine keeps
    /// its store and its vote too, and resumes once the fresh incarnation
    /// commits beside the others. An engine down, unbuilt or filling holds
    /// the resync, but for one that left for its own and is overdue
    /// ([`Contact::overdue`]): the majority alone bounds how many are out.
    fn resync_passes(&self, voter: NodeId, now: u64) -> bool {
        let heard = |v: NodeId| v != voter && self.in_contact(v, now);
        let own = |v: NodeId| match v == self.me {
            true => Some(self.own),
            false => self.peer(v)?.last.as_ref().map(|r| r.own),
        };
        let donor = self.voters().iter().any(|&v| {
            heard(v) && own(v).is_some_and(|o| o.role == Role::Engine && self.committing(&o, now))
        });
        let runs = |v: NodeId| {
            own(v).is_some_and(|o| {
                o.role == Role::Witness
                    || self.overdue(v, now)
                    || (heard(v)
                        && o.built
                        && !o.filling
                        && (o.diverged
                            || o.withdrawn.is_some()
                            || self.committing(&o, now)
                            || o.processed.is_some() && self.other_key(o.key, now)))
            })
        };
        let voters = self.voters();
        donor
            && voters.iter().all(|&v| v == voter || runs(v))
            && !self.config.sets.is_empty()
            && (self.config.sets.iter())
                .all(|set| 2 * set.iter().filter(|&&v| heard(v)).count() > set.len())
    }

    /// Whether `voter` left for a resync and its slot was not swapped within
    /// the gate's bound ([`depart::T_GATE`](crate::depart::T_GATE)): the
    /// next diverged engine no longer waits for it.
    fn overdue(&self, voter: NodeId, now: u64) -> bool {
        self.departures.iter().any(|(_, d, committed)| {
            *committed
                && d.voter == voter
                && d.class == Class::Resync
                && now >= d.apply_ns.saturating_add(crate::depart::T_GATE)
        })
    }

    /// Asks for a resync `Departure` at `now` while [`Contact::resync`]
    /// holds and the voter departs for no other cause. Whether it asked.
    pub fn ask_resync(&mut self, now: u64) -> bool {
        let asks = self.departing.is_none() && self.resync(now);
        if asks {
            self.depart(Some(Class::Resync), true);
        }
        asks
    }

    /// Whether this voter's own resync `Departure` committed and applies
    /// at `now`: it leaves to join again as a fresh incarnation, diverged
    /// or not by then.
    pub fn resynced(&self, now: u64) -> bool {
        self.departures.iter().any(|(_, d, committed)| {
            *committed && d.voter == self.me && d.class == Class::Resync && now >= d.apply_ns
        })
    }

    /// Rebuilds this diverged, built engine in place while no donor commits
    /// ([`Contact::committing_donor`]) and no decision contradicted its
    /// timeline, which a rebuild cannot mend: it takes its own
    /// state as the set's ([`Contact::took_state`]), withdrawn from tick 0
    /// and a naming candidate again, so where every engine is diverged the
    /// set names a baseline again. An unbuilt one joins as it does, and one
    /// whose `Departure` is in the log leaves. Whether it rebuilt.
    pub fn rebuild(&mut self, now: u64) -> bool {
        let rebuilds = self.diverged
            && self.own.built
            && !self.contradicted
            && self.departure().is_none()
            && !self.committing_donor(now);
        if rebuilds {
            self.judge_bad_reads(now, true);
            let misread = self.misread_end;
            self.took_state(0);
            self.missed(1);
            self.misread_end = misread;
        }
        rebuilds
    }

    /// The naming in force at `now`, whether its baseline is silent or
    /// another voter committed through on its silence, and whether it
    /// stalled: it withheld for a cause from its apply point, or a counted
    /// replica processed past its start bound while it did not process
    /// the first whole unit from P. P is, per output of `splices`, the
    /// first switch point at or after the apply point; `lead` is the
    /// apply lead L, in ns. Without an output the bound never lapses.
    pub fn current(
        &self,
        math: &impl IndexMath,
        splices: &[crate::baseline::Splice],
        lead: u64,
        now: u64,
    ) -> Option<(crate::baseline::Named, bool, bool)> {
        let o = self.baseline_at(now)?;
        let base = *o.ids.first()?;
        let own = if base == self.me {
            Some(self.own)
        } else {
            self.peer(base).and_then(|p| p.last.as_ref()).map(|r| r.own)
        };
        let units: Option<std::vec::Vec<_>> = splices
            .iter()
            .map(|s| s.first_unit(math, o.at).map(|u| (s, u)))
            .collect();
        let units = units.unwrap_or_default();
        // A run counts once it reaches P on its output, from a peer not
        // held silent: a departed voter's last report names nothing.
        let from_p = |run: &crate::report::Run| {
            units.iter().any(|(s, (p, _))| {
                s.output == run.output
                    && run
                        .to
                        .checked_sub(1)
                        .is_some_and(|last| math.time_of(s.rate, last) >= *p)
            })
        };
        let named_silent = self
            .peers
            .iter()
            .filter(|p| !self.silent(p.id, now))
            .filter_map(|p| p.last.as_ref())
            .flat_map(|r| r.status.iter())
            .any(|run| run.kind == Kind::Committed && run.silence.contains(&base) && from_p(run));
        let silent = (base != self.me && self.silent(base, now)) || named_silent;
        let timing = self.timing(o.at);
        let unit_end = units.iter().map(|(_, (_, end))| *end).max();
        // A bound past the end of time never lapses. Unlike E, it counts
        // replicas whose clock is unverified: with no clock verified it
        // must still lapse, or nothing renames and the set stays wedged.
        let lapsed = unit_end
            .and_then(|end| crate::baseline::start_bound(end, timing.d, timing.w, lead))
            .is_some_and(|s| {
                self.counted_own(now)
                    .any(|(_, x)| x.processed.is_some_and(|p| p >= s))
            });
        let started = |x: &Own| {
            self.committing(x, now) && unit_end.is_some_and(|e| x.processed.is_some_and(|p| p >= e))
        };
        let stalled = (lapsed && !own.is_some_and(|x| started(&x)))
            || own.is_some_and(|x| x.withdrawn.is_some_and(|w| w >= o.at));
        Some((o.named(), silent, stalled))
    }

    /// Whether a member or learner this voter hears reports a config hash
    /// other than its own: the leader then orders no client command.
    pub fn config_mismatch(&self, now: u64) -> bool {
        let Some(own) = self.own.config_hash else {
            return false;
        };
        self.peers
            .iter()
            .filter(|p| self.addressees.contains(&p.id) && !self.silent(p.id, now))
            .filter_map(|p| p.last.as_ref())
            .any(|r| r.own.config_hash.is_some_and(|h| h != own))
    }

    /// The key this voter's log names last, committed or not, and where
    /// every output of `splices` switched to it: the first switch point at
    /// or after the apply point of the first naming of that key since
    /// another's. `None` before a naming.
    pub fn switched(
        &self,
        math: &impl IndexMath,
        splices: &[crate::baseline::Splice],
    ) -> Option<([u8; 32], u64)> {
        let committed = self.baselines.iter().map(|o| (o.at, o.key));
        let logged = self.namings.iter().map(|(_, o)| (o.at, o.key));
        let mut newest = committed.chain(logged).rev().peekable();
        let key = newest.peek()?.1;
        let (at, _) = newest.take_while(|n| n.1 == key).last()?;
        let points = splices.iter().filter_map(|s| s.first_unit(math, at));
        Some((key, points.map(|p| p.0).max().unwrap_or(at)))
    }

    /// Whether this voter's key differs from the key of the baseline in
    /// force at `t`: it computes nothing then, and every tick it decides
    /// is withheld. A voter that reports no key is never mismatched.
    pub fn version_mismatch(&self, t: u64) -> bool {
        self.other_key(self.own.key, t)
    }

    /// Whether `key` differs from the key of the naming in force at `t`;
    /// no key, or no naming, never does.
    fn other_key(&self, key: Option<[u8; 32]>, t: u64) -> bool {
        key.is_some() && self.baseline_at(t).is_some_and(|o| Some(o.key) != key)
    }

    /// Whether a voter's `own` shows it committing at `now`: built,
    /// processing, not replaying its log at a start, not withdrawn, not
    /// diverged, and of the key of the naming in force.
    fn committing(&self, own: &Own, now: u64) -> bool {
        own.built
            && own.processed.is_some()
            && !own.replaying
            && own.withdrawn.is_none()
            && !own.diverged
            && !self.other_key(own.key, now)
    }

    /// The digest this voter holds `tick` with, fenced and degraded and
    /// waiting for evidence: the one it was computed under, whatever this
    /// voter learned since.
    pub fn held(&self, tick: &Tick) -> Option<u64> {
        self.held_status(tick).map(|s| s.digest)
    }

    /// The rank this voter holds `tick` at: the one it was first held with.
    pub(crate) fn held_rank(&self, tick: &Tick) -> Option<u8> {
        self.held_status(tick).map(|s| s.rank)
    }

    /// The [`Contact::apart`] this voter holds `tick` under: that of when it
    /// was first held.
    pub(crate) fn held_apart(&self, tick: &Tick) -> Option<u64> {
        self.held_status(tick).map(|s| s.apart)
    }

    fn held_status(&self, tick: &Tick) -> Option<&Status> {
        self.ticks
            .iter()
            .find(|s| s.output == tick.output && s.index == tick.index && s.kind == Kind::Held)
    }

    /// Whether the reports have room for `tick`, not reported yet, held
    /// with `digest` at `rank`: it continues the run before it, or the
    /// runs of every output still fit.
    pub(crate) fn reports_held(&mut self, tick: &Tick, digest: u64, rank: u8) -> bool {
        let held = |s: &Status| (s.kind, s.digest, s.rank) == (Kind::Held, digest, rank);
        let before = |s: &Status| s.output == tick.output && s.index + 1 == tick.index;
        if self.ticks.iter().any(|s| before(s) && held(s)) {
            return true;
        }
        self.ticks.sort_unstable_by_key(|s| (s.output, s.index));
        self.ticks.chunk_by(joins).count() < RUNS
    }

    /// Whether another voter committed `tick` through on this voter's
    /// silence.
    pub fn named_at(&self, tick: &Tick) -> bool {
        self.peers
            .iter()
            .filter_map(|p| status_of(p.last.as_ref()?, tick))
            .any(|run| run.kind == Kind::Committed && run.silence.contains(&self.me))
    }

    /// The lowest tick index of `output` another voter committed through
    /// on this voter's silence, as far as its reports still show.
    pub fn named(&self, output: u16) -> Option<u64> {
        self.peers
            .iter()
            .filter_map(|p| p.last.as_ref())
            .flat_map(|r| r.status.iter())
            .filter(|run| {
                run.output == output
                    && run.kind == Kind::Committed
                    && run.silence.contains(&self.me)
            })
            .map(|run| run.from)
            .min()
    }

    /// The entries this voter knows, in (apply point, log index) order,
    /// without those [`Contact::forget_through`] keeps only to list.
    pub fn known(&self) -> &[Known] {
        &self.known
    }

    /// The newest entry this voter's log committed.
    pub fn last_committed(&self) -> Option<LogId<NodeId>> {
        self.committed
    }

    /// The newest commit this voter knows: its own, or one a voter it
    /// heard directly reported.
    pub fn known_commit(&self) -> Option<LogId<NodeId>> {
        let reported = self.peers.iter().filter_map(|p| p.last.as_ref()?.committed);
        reported.chain(self.committed).max()
    }

    /// Whether a log applied through `applied` lacks a commit this voter
    /// knows.
    pub fn behind(&self, applied: Option<LogId<NodeId>>) -> bool {
        self.known_commit() > applied
    }

    /// The last entry of the newest snapshot `voter` reported holding,
    /// read from its own report.
    pub fn snapshot_index(&self, voter: NodeId) -> Option<u64> {
        self.peer(voter)?.last.as_ref()?.snapshot_index
    }

    /// The engine voters of this voter's newest configuration, in either
    /// half of a joint one: every other voter but one whose last report
    /// named [`Role::Witness`]. A voter not heard yet counts as an engine,
    /// as after this voter's restart or before a new incarnation reports.
    pub fn engine_voters(&self) -> std::vec::Vec<NodeId> {
        let mut voters: std::vec::Vec<NodeId> = self
            .config
            .sets
            .iter()
            .flatten()
            .copied()
            .filter(|&v| v != self.me)
            .filter(|&v| {
                self.peer(v)
                    .and_then(|p| p.last.as_ref())
                    .is_none_or(|r| r.own.role != Role::Witness)
            })
            .collect();
        voters.sort_unstable();
        voters.dedup();
        voters
    }

    /// Drops the entries held in time with an apply point up to `t`, once
    /// they are applied and every voter of the configurations this voter's
    /// log holds, this one included, reported a commit index at or above them.
    /// Until then a voter that lags is listed each one: the fence's quorum
    /// intersection needs the echoing voter's report to list what it
    /// stores, whatever this voter has decided. That holds for a silent
    /// voter too: it can come back, hear this voter and pass the fence
    /// before the log reaches it. Past 1024 entries kept so, the
    /// voter is told that some are left out instead.
    pub fn forget_through(&mut self, t: u64) {
        let mut all = self.committed.map(|c| c.index);
        let configs = self.earlier.iter().map(|(c, _)| c).chain([&self.config]);
        for &v in configs.flat_map(|c| c.sets.iter().flatten()) {
            if v != self.me {
                let theirs = self.peer(v).and_then(|p| p.last.as_ref()?.committed);
                all = all.min(theirs.map(|c| c.index));
            }
        }
        let committed = |k: &Known, by: Option<u64>| by.is_some_and(|c| k.log_id.index <= c);
        if self.pruned != all {
            self.pruned = all;
            self.settled.retain(|k| !committed(k, all));
        }
        let own = self.committed.map(|c| c.index);
        self.keep_listed(all, |k| {
            k.held == Held::InTime && k.apply_ns <= t && committed(k, own)
        });
    }

    /// Drops the known entries this voter is `done` with, and keeps each
    /// one it stores and that lies above `all`, the index every voter
    /// reported committed, to be listed. Once full it forgets the one
    /// lowest in the log, which only a voter that far behind lacks.
    fn keep_listed(&mut self, all: Option<u64>, done: impl Fn(&Known) -> bool) {
        let lacked = |k: &Known| all.is_none_or(|c| k.log_id.index > c);
        for k in self
            .known
            .iter()
            .filter(|k| k.stored && done(k) && lacked(k))
        {
            if self.settled.len() == SETTLED {
                let entries = self.settled.iter().enumerate();
                let lowest = entries.min_by_key(|(_, s)| s.log_id.index);
                let i = lowest.map_or(0, |(i, _)| i);
                let left = self.settled.remove(i).log_id;
                self.unlisted_through = self.unlisted_through.max(Some(left));
            }
            let i = self.settled.partition_point(|s| place(s) < place(k));
            self.settled.insert(i, *k);
            self.settled_last = self.settled_last.max(k.log_id.index);
        }
        self.known.retain(|k| !done(k));
    }

    /// The w this voter's measurements require: two periods, the p99.99
    /// round trip to the engine peers in contact, the p99.99 send jitter
    /// and 2 ms, each over the last 300 s and from 10^4 samples. A
    /// witness's round trips never count, and a witness requires none.
    pub fn required_w(&self, now: u64) -> Option<u64> {
        if self.own.role == Role::Witness {
            return None;
        }
        self.measured_w(now)
    }

    /// The w this voter's measurements would require by the rule of
    /// [`Contact::required_w`], whatever its role: a witness is late while
    /// it is above the w in force. `None` until measured.
    pub fn measured_w(&self, now: u64) -> Option<u64> {
        let rtt = self
            .peers
            .iter()
            .filter(|p| !self.silent(p.id, now))
            .filter(|p| p.last.as_ref().is_some_and(|r| r.own.role == Role::Engine))
            .filter_map(|p| p.rtt.p9999())
            .max()?;
        let jitter = self.jitter.p9999()?;
        Some(LEAST_WINDOW.saturating_add(rtt).saturating_add(jitter))
    }

    /// Builds this period's report for every addressee and hands each to
    /// `send`, then drops the slack records they carried. For a caller that
    /// takes no clock reading ([`Contact::wake`]): this voter ages by the
    /// time since its last period, or by one period over a gap of g/2 or
    /// more, which may be a clock step.
    pub fn period(&mut self, now: u64, send: impl FnMut(NodeId, &Report)) {
        let gap = now.checked_sub(self.period_at);
        let gap = gap.filter(|&gap| gap < self.timing(now).g / 2);
        self.period_at = now;
        self.grow_to(self.age + gap.unwrap_or(PERIOD));
        self.exchange_period(now, false, send);
    }

    pub(crate) fn exchange_period(
        &mut self,
        now: u64,
        fresh: bool,
        mut send: impl FnMut(NodeId, &Report),
    ) {
        self.expire(now);
        let keep = self.kept(now);
        self.forget_configs(keep);
        self.seq += 1;
        self.sent[self.seq as usize % SENT] = Sent {
            seq: self.seq,
            at: now,
            reading: self.reading,
        };
        self.jitter.advance(now);
        for p in &mut self.peers {
            p.rtt.advance(now);
        }
        for (_, w) in &mut self.arrivals {
            w.advance(now);
        }
        self.own.clock_verified = self.clock_verified(now);
        if self.own.clock_verified {
            let started = now.saturating_add(2 * self.timing(now).g);
            self.started.get_or_insert(started);
        }
        while let Some(&d) = self.dropped.first()
            && self.age > d.age + DROPPED
        {
            self.dropped.remove(0);
            self.raise_told(d);
        }
        self.own.required_m = self
            .arrivals
            .iter()
            .filter_map(|(_, w)| w.p9999())
            .max()
            .map(required_margin);
        self.own.required_w = self.required_w(now);
        let timing = self.timing(now);
        let silence = timing.silence();
        let window = now.saturating_add(timing.cap + timing.w);

        for p in self.peers.iter_mut().filter(|p| p.silent(now, silence)) {
            p.silent_at = p.silent_at.max(now);
        }
        self.prepare_report(now, silence);
        let told_floor = self.told_floor();
        let out = &mut *self.out;
        for &to in &self.addressees {
            let Some(p) = self.peers.iter().find(|p| p.id == to) else {
                continue;
            };
            let names = self.names.iter().find(|(id, _)| *id == to);
            out.names = names.map_or(Names::Unnamed, |&(_, n)| n);
            out.echo = p.last.as_ref().map(|r| Echo {
                process: r.process,
                seq: r.seq,
                received_at: p.rx_at,
                silent_at: told_floor.map(|f| f.max(p.silent_at)),
            });
            if fresh {
                out.echo = p.restart.as_ref().map(|r| r.echo);
            }
            let above = p.last.as_ref().and_then(|r| r.committed).map(|c| c.index);
            out.listed.clear();
            out.unlisted_min = None;
            let lacks = |k: &&Known| {
                k.stored && k.apply_ns < window && above.is_none_or(|c| k.log_id.index > c)
            };
            // A voter that reported the newest of them needs none.
            let settled = match above.is_some_and(|c| c >= self.settled_last) {
                true => &[][..],
                false => &self.settled[..],
            };
            let mut known = self.known.iter().filter(lacks).peekable();
            let mut settled = settled.iter().filter(lacks).peekable();
            let candidates = std::iter::from_fn(|| match (known.peek(), settled.peek()) {
                (Some(k), Some(s)) if place(s) < place(k) => settled.next(),
                (Some(_), _) => known.next(),
                _ => settled.next(),
            });
            for k in candidates {
                let entry = Listed {
                    log_id: k.log_id,
                    apply_ns: k.apply_ns,
                    retimes: k.raise.is_some(),
                };
                if out.listed.push(entry).is_err() {
                    let (min, last) = out.unlisted_min.unwrap_or((k.apply_ns, k.log_id));
                    out.unlisted_min = Some((min, last.max(k.log_id)));
                }
            }
            out.unlisted_through = (self.unlisted_through.max(self.taken_back))
                .filter(|id| above.is_none_or(|c| c < id.index));
            send(to, out);
        }
        self.slack.clear();
    }
}

/// The guard `k` changes to while it is a change of timing not settled,
/// else 0.
fn unsettled(k: &Known) -> u64 {
    match k.raise {
        Some(t) if k.held != Held::InTime => t.guard(),
        _ => 0,
    }
}

/// `membership` at `id` as the reports carry it, and its learners. One past
/// a report's capacity keeps no set, and passes no fence.
fn config_of(id: Option<LogId<NodeId>>, membership: &Membership<NodeId, Member>) -> (Config, Ids) {
    let mut config = Config {
        id,
        ..Config::default()
    };
    let fits = membership.get_joint_config().iter().all(|set| {
        let mut members = Fixed::new();
        set.iter().all(|&id| members.push(id).is_ok()) && config.sets.push(members).is_ok()
    });
    if !fits {
        config.sets.clear();
    }
    let learners = membership.learner_ids().take(Ids::new().capacity());
    (config, learners.collect())
}

/// Where an entry sorts: by apply point, then log index.
fn place(k: &Known) -> (u64, u64) {
    (k.apply_ns, k.log_id.index)
}

/// Sorts the tick statuses by output and index and joins consecutive equal
/// ones into runs. The report takes each output's newest run, then each
/// one's next newest, and so on until [`RUNS`]: one output's runs never
/// crowd out another's, whatever their rates.
fn runs(ticks: &mut [Status], out: &mut heapless::Vec<Run, RUNS>) {
    ticks.sort_unstable_by_key(|s| (s.output, s.index));
    out.clear();
    for depth in 0..RUNS {
        let mut any = false;
        for output in ticks.chunk_by(|a, b| a.output == b.output) {
            if let Some(run) = nth_newest_run(output, depth) {
                any = true;
                if out.push(run).is_err() {
                    return;
                }
            }
        }
        if !any {
            return;
        }
    }
}

/// Whether `s` continues the run of the status `p` before it.
fn joins(p: &Status, s: &Status) -> bool {
    (p.output, p.index + 1) == (s.output, s.index)
        && (p.kind, p.digest, p.rank, &p.silence) == (s.kind, s.digest, s.rank, &s.silence)
}

/// The `n`-th newest run of one output's statuses, sorted by index.
fn nth_newest_run(statuses: &[Status], n: usize) -> Option<Run> {
    let mut to = statuses.len();
    for k in 0.. {
        if to == 0 {
            return None;
        }
        let mut from = to - 1;
        while from > 0 && joins(&statuses[from - 1], &statuses[from]) {
            from -= 1;
        }
        if k == n {
            let s = &statuses[from];
            return Some(Run {
                output: s.output,
                from: s.index,
                to: statuses[to - 1].index + 1,
                kind: s.kind,
                digest: s.digest,
                rank: s.rank,
                silence: s.silence.clone(),
            });
        }
        to = from;
    }
    None
}

/// The run of `report` that covers `tick`, if it still carries one.
fn status_of<'a>(report: &'a Report, tick: &Tick) -> Option<&'a Run> {
    report
        .status
        .iter()
        .find(|r| r.output == tick.output && r.from <= tick.index && tick.index < r.to)
}

/// What voter `id` marks the digests of its ticks with while its state is
/// in doubt ([`Contact::apart`]), `misread` where its memory holds one. No
/// two marks are near each other or 0, so none turns one digest into another
/// that differs in a few bits.
pub(crate) fn mark(id: NodeId, misread: bool) -> u64 {
    match mix(0, id) {
        sound if misread => mix(sound, 1),
        sound => sound,
    }
}

/// FNV-1a over the bytes of `value`, continuing from `digest`; never 0
/// once anything is mixed in.
pub(crate) fn mix(digest: u64, value: u64) -> u64 {
    let mut h = if digest == 0 {
        0xcbf2_9ce4_8422_2325
    } else {
        digest
    };
    for b in value.to_le_bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    h.max(1)
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
pub(crate) mod departures;

impl Contact {
    fn prepare_report(&mut self, now: u64, silence: u64) {
        self.judge_bad_reads(now, false);
        self.judge_untold(now);
        let out = &mut *self.out;
        out.from = self.me;
        out.process = self.process;
        out.seq = self.seq;
        out.sent_at = now;
        out.committed = self.committed;
        out.config.clone_from(&self.config);
        out.floor = self.floor;
        out.slack.clone_from(&self.slack);
        out.own = self.own;
        out.revision = self.revision;
        out.standing = self.standing;
        out.departing = self.departing;
        out.snapshot_index = self.snapshot_index;
        out.fault = self.fault;
        out.unresolved.clear();
        for k in self.known.iter().filter(|k| k.held == Held::Unresolved) {
            if out.unresolved.push(k.log_id.index).is_err() {
                break;
            }
        }
        self.ticks.retain(|s| s.until >= now);
        runs(&mut self.ticks, &mut out.status);
        out.units.clone_from(&self.units);
        out.inputs.clone_from(&self.inputs);
        self.port_turn = (self.port_turn + 1) % self.ports.len().max(1);
        out.port = self.ports.get(self.port_turn).cloned();
        out.silent.clear();
        out.heard.clear();
        let told_floor = self.told_floor().filter(|_| self.own.clock_verified);
        let out = &mut *self.out;
        for p in &self.peers {
            if p.silent(now, silence) {
                if let Some(floor) = told_floor {
                    let heard_through = p.heard_through.max(floor);
                    let _ = out.silent.push(Silent {
                        voter: p.id,
                        heard_through,
                    });
                }
            } else if let Some(r) = &p.last {
                let _ = out.heard.push(Heard {
                    voter: p.id,
                    generated_at: r.sent_at,
                    own: r.own,
                });
            }
        }
    }

    /// The p99.99 of the round trips of this voter's reports to `peer`
    /// over their window, in ns: what [`Contact::measured_w`] takes the
    /// largest of. `None` until measured.
    pub fn round_trip(&self, peer: NodeId) -> Option<u64> {
        self.peer(peer)?.rtt.p9999()
    }

    /// The newest instant the evidence of the fence covers at `now`
    /// ([`Contact::passed`]): in every set of every configuration in force
    /// a majority, this voter included, echoed a report it sent at or after
    /// it. `None` without such a majority, or where this voter is no voter.
    pub fn covered(&self, now: u64) -> Option<u64> {
        let sent = |v: NodeId| {
            if v == self.me {
                return Some(now);
            }
            let echo = self.voter_echo(v, 0).filter(|_| !self.names_later(v))?;
            Some(self.sent(&echo)?.at)
        };
        let of_set = |set: &Fixed<NodeId, { crate::report::MEMBERS }>| {
            let through =
                |t: &u64| 2 * set.iter().filter(|&&v| sent(v) >= Some(*t)).count() > set.len();
            let at = set.iter().filter_map(|&v| sent(v)).filter(through).max();
            at.filter(|_| set.contains(&self.me))
        };
        let sets = self.in_force(now, now)?.flat_map(|c| &c.sets);
        sets.map(of_set).min().flatten()
    }

    /// Whether the slot of a voter `engine` holds for is spared at `now`: its
    /// roll or unknown `Departure` committed, the newest configuration still
    /// names it, and the departure applied less than [`SPARED`] ago.
    pub fn roll_departed(&self, engine: impl Fn(NodeId) -> bool, now: u64) -> bool {
        self.departures.iter().any(|(_, d, committed)| {
            *committed
                && matches!(d.class, Class::Roll | Class::Unknown)
                && self.config.contains(d.voter)
                && engine(d.voter)
                && now < d.apply_ns.saturating_add(SPARED)
        })
    }

    /// Whether the versions this voter's key is built under differ from
    /// those of the naming in force at `t`; without either they do not.
    pub fn other_versions(&self, t: u64) -> bool {
        let named = self.baseline_at(t).map(|o| o.versions);
        self.own.versions.is_some() && named.is_some() && self.own.versions != named
    }
}

/// How long after its apply point a roll's departure explains the missing
/// engine, in ns: a replacement that takes longer is missed.
pub const SPARED: u64 = 300_000_000_000;
