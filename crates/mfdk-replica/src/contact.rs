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
use openraft::{EntryPayload, LogId};
use serde::{Deserialize, Serialize};

use crate::NodeId;
use crate::decide::Seen;
use crate::depart::{Class, Departing, Departure};
use crate::observe::{Requirement, required_margin};
use crate::report::{
    Config, Echo, Heard, INPUTS, Ids, InputRecord, Kind, Listed, Names, Own, RUNS, Report, Role,
    Run, SLACK, Slack, Standing, UNITS, UnitRecord,
};
use crate::store::Change;
use crate::withhold::{Branch, Unit};

/// The report period p, in ns.
pub const PERIOD: u64 = 2_000_000;

/// Reports whose send time stays known for echoes: 2 s of periods.
const SENT: usize = 1024;

/// Entries known at once without allocating: the pending set and one
/// report's listing.
const KNOWN: usize = 4096 + crate::report::LISTED;

/// Tick statuses held without allocating. A status stays until its
/// `until`, `D + w + 2g` past its tick's `due + K`, so an output keeps
/// `(D + w + 2g) / tau + 1` at most: 31 at the design's values (D 10 ms,
/// w 8 ms, g 6 ms) and 1 ms ticks, so 256 hold eight such outputs. More
/// allocate; none is dropped before its `until`.
const TICKS: usize = 256;

/// The bucket width of the contact measurements, in ns.
const BUCKET: u64 = 50_000;

/// The width of the first buckets of the log-scale arrival windows, in ns:
/// they span 4.096 s, and a requirement past that is alarmed.
const ARRIVAL_BUCKET: u64 = 1_000_000;

/// The clock exchanges kept per peer for its offset estimate.
const EXCHANGES: usize = 64;

/// The `Departure` entries held at once: one per voter of a joint
/// configuration.
const DEPARTURES: usize = 2 * crate::report::MEMBERS;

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

    /// A voter not heard for this long is held silent.
    pub fn silence(&self) -> u64 {
        self.w + self.d
    }
}

/// Whether a replica knew an entry's commit by the entry's apply deadline
/// on its own clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    /// Known, its commit not yet, its deadline not yet passed.
    Awaited,
    /// Its commit was known before its deadline.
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
    /// When this replica first knew its commit, on its own clock; its
    /// slack was queued for the reports then.
    pub committed_ns: Option<u64>,
    /// Whether it was restored at a restart with its apply point passed:
    /// it is awaited until its commit is known, past its deadline too.
    pub restored: bool,
}

/// The contact measurements over their window: the send jitter J_c, and
/// the round trip to each peer by its role.
#[derive(Clone, Debug)]
pub struct Stats {
    pub jitter: Histogram,
    pub rtt: Fixed<(NodeId, Role, Histogram), { crate::report::HEARD }>,
}

impl Default for Stats {
    fn default() -> Self {
        Stats {
            jitter: Histogram::new(BUCKET),
            rtt: Fixed::new(),
        }
    }
}

/// One four-timestamp exchange with a peer: the peer's clock less this
/// voter's, and the round trip less the time the peer held the report,
/// in ns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Exchange {
    offset: i64,
    rtt: u64,
}

struct Peer {
    id: NodeId,
    /// The booked slot its `Hello` names.
    slot: Option<String>,
    last: Option<Report>,
    /// When `last` arrived.
    rx_at: u64,
    /// The latest instant this replica held the peer silent, once it was
    /// heard again.
    silent_until: Option<u64>,
    /// The highest echo counted as a round trip.
    echoed: u64,
    rtt: Window,
    /// The latest exchanges, oldest first, since the last clock step on
    /// either side.
    exchanges: Fixed<Exchange, EXCHANGES>,
    /// The peer's newest clock step it reported.
    stepped_at: Option<u64>,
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
    rank: u8,
    silence: Ids,
    /// Past this instant every other voter has decided the tick.
    until: u64,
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

    fn named(&self) -> crate::baseline::Named {
        crate::baseline::Named {
            order: self.ids.to_vec(),
            key: self.key,
            versions: self.versions,
        }
    }
}

/// One voter's side of the contact exchange.
pub struct Contact {
    me: NodeId,
    own: Own,
    /// The timing in force from each (apply point, log index), in order.
    timings: Vec<((u64, u64), Timing)>,
    config: Config,
    learners: Ids,
    /// How the newest configuration names each addressee's slot, by the
    /// addressee's node id.
    names: Fixed<(NodeId, Names), DEPARTURES>,
    /// The node ids of the other slots of the booking, members or not.
    booking: Ids,
    addressees: Ids,
    seq: u64,
    /// The seq of the last report sent before this voter's clock last
    /// stepped: an echo of it or of an earlier one spans the step.
    stepped_seq: u64,
    /// The seq and send time of each report sent, by seq modulo the length.
    sent: Box<[(u64, u64); SENT]>,
    peers: Vec<Peer>,
    /// How many voters the booking holds, this one included.
    booked: usize,
    /// In (apply point, log index) order.
    known: Vec<Known>,
    committed: Option<LogId<NodeId>>,
    floor: Option<u64>,
    /// The start of a `Restart` that holds commands: from when this voter
    /// stores one until it or an engine peer it hears reports itself
    /// built at or after that start.
    restart: Option<u64>,
    estimate: Option<u64>,
    slack: Fixed<Slack, SLACK>,
    slack_dropped: u64,
    jitter: Window,
    ticks: Vec<Status>,
    /// The function state differs from what the log decided: every tick
    /// is withheld until a resync.
    diverged: bool,
    /// The unit and the log index of the committed verdict that diverged
    /// this voter, while it is diverged and a verdict did.
    diverged_by: Option<(u64, u64)>,
    /// The engines a committed verdict agreed with, since the last that
    /// named them diverged or they reported their state unbuilt or
    /// diverged.
    verified: Ids,
    /// The committed rank orders, oldest first.
    baselines: Fixed<Order, 4>,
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
    /// How late each of this voter's inputs became readable after its
    /// tick, by input.
    arrivals: Vec<(u16, Window)>,
    /// The step detector of this voter's clock, [`Contact::wake`].
    steps: mfdk_time::Steps,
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

    pub fn new(me: NodeId, role: Role, timing: Timing) -> Contact {
        let mut timings = Vec::with_capacity(16);
        timings.push(((0, 0), timing));
        Contact {
            me,
            own: Own {
                role,
                ..Own::default()
            },
            timings,
            config: Config::default(),
            learners: Ids::new(),
            names: Fixed::new(),
            booking: Ids::new(),
            addressees: Ids::new(),
            seq: 0,
            stepped_seq: 0,
            sent: Box::new([(0, 0); SENT]),
            peers: Vec::with_capacity(crate::report::HEARD),
            booked: 1,
            known: Vec::with_capacity(KNOWN),
            committed: None,
            floor: None,
            restart: None,
            estimate: None,
            slack: Fixed::new(),
            slack_dropped: 0,
            jitter: Window::new(BUCKET, 0),
            ticks: Vec::with_capacity(TICKS),
            diverged: false,
            diverged_by: None,
            verified: Ids::new(),
            slack_in: Fixed::new(),
            baselines: Fixed::new(),
            units: Fixed::new(),
            shadow_units: Fixed::new(),
            joined: None,
            building: Vec::new(),
            withheld_end: Vec::with_capacity(UNITS),
            awaited: Fixed::new(),
            shadow: false,
            inputs: Fixed::new(),
            arrivals: Vec::with_capacity(INPUTS),
            steps: mfdk_time::Steps::default(),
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

    /// The newest configuration in this voter's log, and its learners. The
    /// voter reports to every other member and learner; excluded from
    /// both, it stops reporting. A peer that is neither leaves, with what
    /// was heard of it, so a replaced member's slot goes to its
    /// replacement.
    pub fn set_config(&mut self, config: Config, learners: &[NodeId]) {
        self.learners = learners
            .iter()
            .copied()
            .take(self.learners.capacity())
            .collect();
        self.address(&config);
        // A voter removed before its A keeps its own, so it still withholds
        // from A and leaves once it committed.
        self.departures
            .retain(|(_, d, _)| d.voter == self.me || config.contains(d.voter));
        self.config = config;
    }

    /// How the newest configuration names each addressee's slot, by the
    /// addressee's node id; an addressee not given is `Unnamed`.
    pub fn set_names(&mut self, names: impl IntoIterator<Item = (NodeId, Names)>) {
        self.names.clear();
        for n in names.into_iter().take(self.names.capacity()) {
            let _ = self.names.push(n);
        }
    }

    /// The node ids of the incarnations running the booking's other slots,
    /// as their `Hello`s name them. The voter reports to each of them as
    /// well, in a configuration or not, so a slot that restarted on an
    /// empty store hears and is heard by the others.
    pub fn set_booking(&mut self, booking: &[NodeId]) {
        self.booking = booking
            .iter()
            .copied()
            .take(self.booking.capacity())
            .collect();
        let config = std::mem::take(&mut self.config);
        self.address(&config);
        self.config = config;
    }

    fn address(&mut self, config: &Config) {
        let mut to = Ids::new();
        let members = config.sets.iter().flatten().chain(&self.learners);
        for &id in members {
            if id != self.me && !to.contains(&id) {
                let _ = to.push(id);
            }
        }
        if !config.contains(self.me) && !self.learners.contains(&self.me) {
            to.clear();
        }
        for &id in &self.booking {
            if id != self.me && !to.contains(&id) {
                let _ = to.push(id);
            }
        }
        self.peers.retain(|p| to.contains(&p.id));
        for &id in &to {
            self.peer_mut(id);
        }
        self.addressees = to;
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

    /// This voter's log holds `departure` at `log_id`, committed or not.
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
        if let (true, true, Some(d)) = (
            committed,
            departure.voter == self.me,
            self.departing.as_mut(),
        ) {
            d.committed = true;
        }
        if committed && departure.class == Class::ScaleIn {
            self.scale_in(departure.voter);
        }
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
    /// at least, last reported departing.
    pub fn all_departing(&self) -> bool {
        let mut others = self
            .voters()
            .into_iter()
            .filter(|&v| v != self.me)
            .filter_map(|v| self.peer(v)?.last.as_ref())
            .filter(|r| r.own.role == Role::Engine)
            .peekable();
        others.peek().is_some() && others.all(|r| r.departing.is_some())
    }

    /// Whether another engine voter not held silent commits and does not
    /// depart.
    pub fn peer_produces(&self, now: u64) -> bool {
        self.peers.iter().any(|p| {
            p.last.as_ref().is_some_and(|r| {
                r.own.role == Role::Engine
                    && r.departing.is_none()
                    && !self.silent(p.id, now)
                    && self.committing(&r.own, now)
            })
        })
    }

    /// Whether `voter` may take the leadership over by silence: an engine
    /// voter of the newest configuration, not held silent, that neither
    /// departs nor reports itself diverged.
    pub fn successor(&self, voter: NodeId, now: u64) -> bool {
        voter != self.me
            && self.config.contains(voter)
            && !self.silent(voter, now)
            && self.peer(voter).is_some_and(|p| {
                p.last.as_ref().is_some_and(|r| {
                    r.own.role == Role::Engine && r.departing.is_none() && !r.own.diverged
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
    /// only while no gated `Departure` is outstanding, one the log holds or
    /// a voter reports committed for a voter the configuration still
    /// names, and, for a roll or an unknown one, every voter of the newest
    /// configuration is in contact, for a resync the voters it leaves keep
    /// a quorum beside a donor (`Contact::resync_passes`) and no voter
    /// reports departing for another cause, so a roll goes first. Of several
    /// waiting that pass, the witness passes first, else the lowest id;
    /// the others wait behind it. The leader's own request waits while
    /// another voter's is pending, so it departs last: it keeps the log
    /// going for the others' replacements, and the first of them to join
    /// takes the leadership over.
    ///
    /// ```text
    /// ungated ------------------------------------------> granted
    /// gated --(none outstanding; roll, unknown: all in contact;
    ///          resync: a quorum without it, a donor)--> one: witness
    ///                                                    first, then
    ///                                                    lowest id
    /// its own, while another asks ----------------------> waits
    /// ```
    pub fn grant(&self, now: u64, granted: &[(NodeId, Class)]) -> Vec<(NodeId, Class)> {
        let voters = self.voters();
        let logged = |v: NodeId| {
            self.departures.iter().any(|(_, d, _)| d.voter == v) || granted.iter().any(|g| g.0 == v)
        };
        // A voter departing for another cause goes first: a resync waits
        // until its slot is swapped in or removed.
        let departs = voters.iter().any(|&v| {
            self.departing_of(v)
                .is_some_and(|(d, _)| d.class != Some(Class::Resync))
        });
        let mut asking = Vec::new();
        for &v in &voters {
            if v != self.me && self.silent(v, now) {
                continue;
            }
            if let Some((
                Departing {
                    class: Some(class),
                    gated,
                    ..
                },
                role,
            )) = self.departing_of(v)
                && class.requests()
                && !logged(v)
                && !(departs && class == Class::Resync)
            {
                asking.push((v, class, gated, role));
            }
        }
        if asking.iter().any(|a| a.0 != self.me) {
            asking.retain(|a| a.0 != self.me);
        }
        let mut out: Vec<_> = asking.iter().filter(|a| !a.2).map(|a| (a.0, a.1)).collect();
        let reported = |v: NodeId| {
            self.departing_of(v)
                .is_some_and(|(d, _)| d.committed && d.class.is_some_and(Class::gated))
        };
        let outstanding = self
            .departures
            .iter()
            .map(|(_, d, _)| (d.voter, d.class))
            .chain(granted.iter().copied())
            .any(|(v, c)| c.gated() && voters.contains(&v))
            || voters.iter().any(|&v| reported(v));
        let passes = |&(v, class, gated, _): &(NodeId, Class, bool, Role)| {
            gated
                && !outstanding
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

    /// How many voters the booking holds, this one included: engines and
    /// the witness.
    pub fn set_booked(&mut self, voters: usize) {
        self.booked = voters;
    }

    /// Names the booked slot `slot` that peer `node`'s own `Hello` names.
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
    pub fn set_config_hash(&mut self, config_hash: [u8; 32]) {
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
        (self.heard(voter))
            .is_some_and(|(_, own)| own.role == Role::Engine && own.config_hash != Some(mine))
    }

    /// Whether a later incarnation `voter` may be swapped in for its
    /// slot's earlier one: once heard, and not configured otherwise.
    pub fn swappable(&self, voter: NodeId) -> bool {
        self.heard(voter).is_some() && !self.other_config(voter)
    }

    /// A digest of the revision this voter's pod runs, for its reports.
    pub fn set_revision(&mut self, revision: u64) {
        self.revision = Some(revision);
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

    pub fn set_estimate(&mut self, estimate: Option<u64>) {
        self.estimate = estimate;
    }

    /// The end of the last tick this engine processed, and its p99.99
    /// build time.
    pub fn set_processed(&mut self, processed: Option<u64>, build_ns: Option<u64>) {
        self.own.processed = processed;
        self.own.build_ns = build_ns;
    }

    /// The engines counted at `now`: this voter and every engine it does
    /// not hold silent, by the `own` of each.
    fn counted_own(&self, now: u64) -> impl Iterator<Item = (NodeId, Own)> + '_ {
        let peers = self.peers.iter().filter_map(move |p| {
            let r = p.last.as_ref()?;
            let engine = r.own.role == Role::Engine && !self.silent(p.id, now);
            engine.then_some((p.id, r.own))
        });
        std::iter::once((self.me, self.own)).chain(peers)
    }

    /// E: the most advanced processed end of this voter and of each
    /// counted engine whose clock is verified, each aged by the time since
    /// its report arrived. A peer's processed end is a time on its own
    /// clock, so one out of guard or fenced by a clock step does not count;
    /// the leader's clock offset does not move E, since only this voter's
    /// clock ages it.
    pub fn estimate(&self, now: u64) -> Option<u64> {
        let peers = self
            .peers
            .iter()
            .filter(|p| !self.clock_out.contains(&p.id))
            .filter(|p| !self.silent(p.id, now))
            .filter_map(|p| Some((p.last.as_ref()?.own, now.saturating_sub(p.rx_at))))
            .filter(|(own, _)| own.role == Role::Engine && own.clock_verified);
        std::iter::once((self.own, 0))
            .chain(peers)
            .filter_map(|(own, age)| own.processed.map(|p| p.saturating_add(age)))
            .max()
    }

    /// Whether every counted engine, this voter included, processed past
    /// `t`: each has fixed whether its state applies an entry at `t`. One
    /// that processed no tick yet has not, and neither has a witness.
    pub fn processed_past(&self, t: u64, now: u64) -> bool {
        self.counted_own(now)
            .all(|(_, own)| own.processed.is_some_and(|p| p >= t))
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
                if self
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
        match self.engines() {
            e if e <= 2 => {
                self.verified(first)
                    && self.baseline_at(unit.start).and_then(|o| o.ids.first()) == Some(&first)
            }
            e => 2 * peers.len() > e,
        }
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
        // voter nor lets an equal one resume it.
        let (mut resume, mut diverged, mut held) = (false, false, false);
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
                Resume::Resume => resume = true,
                Resume::Diverged if self.outvoted(output, unit, seen) => diverged = true,
                Resume::Diverged => held = true,
                Resume::Wait => {}
            }
        }
        if diverged {
            self.diverge();
        } else if resume && !held {
            self.resume();
        }
    }

    /// The kernel's TAI offset on this voter's node, in whole seconds. A
    /// peer counts towards this voter's clock majority only at the same
    /// offset.
    pub fn set_tai_offset(&mut self, seconds: i32) {
        self.own.tai_offset_s = seconds;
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

    /// Takes the clock reading of a wake of the witness's contact thread:
    /// the witness runs no tick, so a step of TAI against the monotonic
    /// clock past `g/2` is a [`Contact::clock_step`] at the reading's TAI
    /// instant. An engine's scheduler detects its steps.
    pub fn wake(&mut self, reading: mfdk_time::Reading) {
        let g = self.timing(reading.tai).g;
        if self.steps.wake(reading, g / 2).is_some() {
            self.clock_step(reading.tai);
        }
    }

    /// The offset of `peer`'s clock against this voter's, from the
    /// exchange of lowest round trip among its last 64, and that
    /// exchange's one-way delay, half its round trip.
    pub fn clock_offset(&self, peer: NodeId) -> Option<(i64, u64)> {
        let p = self.peer(peer)?;
        let best = p.exchanges.iter().min_by_key(|x| x.rtt)?;
        Some((best.offset, best.rtt / 2))
    }

    /// Whether `peer`'s clock lies within g of this voter's: the estimate
    /// plus its one-way delay within g, so that two voters within g of a
    /// third are within 2g of each other whatever the estimate's error.
    fn within_guard(&self, peer: &Peer, now: u64) -> bool {
        self.clock_bound(peer)
            .is_some_and(|b| b <= self.timing(now).g)
    }

    /// The offset bound of `peer`'s clock: the lowest round trip
    /// exchange's offset plus its one-way delay. `None` without an
    /// exchange or at another kernel TAI offset.
    fn clock_bound(&self, peer: &Peer) -> Option<u64> {
        let same_offset = peer
            .last
            .as_ref()
            .is_some_and(|r| r.own.tai_offset_s == self.own.tai_offset_s);
        let best = peer.exchanges.iter().min_by_key(|x| x.rtt)?;
        same_offset.then(|| best.offset.unsigned_abs().saturating_add(best.rtt / 2))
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

    /// Sets the voters the log judged with a clock off the others', as a
    /// state restored from a snapshot holds them.
    pub fn set_clock_out(&mut self, out: impl IntoIterator<Item = NodeId>) {
        self.clock_out = out.into_iter().take(self.clock_out.capacity()).collect();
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
    /// silent, at its own kernel TAI offset, by [`Contact::clock_offset`].
    /// A voter produces output only while it is.
    pub fn clock_verified(&self, now: u64) -> bool {
        let within = |v: NodeId| {
            v == self.me
                || !self.silent(v, now) && self.peer(v).is_some_and(|p| self.within_guard(p, now))
        };
        !self.config.sets.is_empty()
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
        later.chain(stored).fold(self.timing(e), |a, t| Timing {
            w: a.w.max(t.w),
            g: a.g.max(t.g),
            d: a.d.max(t.d),
            m: a.m.max(t.m),
            cap: a.cap.max(t.cap),
        })
    }

    /// An entry's apply deadline: its apply point less the guard in force
    /// there. A change of timing is held only by the earlier of its
    /// deadlines under the values before it and after it, whichever way it
    /// moves them.
    fn deadline(&self, k: &Known) -> u64 {
        let key = (k.apply_ns, k.log_id.index);
        let before = self.timings[self.timings.partition_point(|(t, _)| *t < key).max(1) - 1]
            .1
            .guard();
        let guard = k.raise.map_or(before, |t| before.max(t.guard()));
        k.apply_ns.saturating_sub(guard)
    }

    /// Every awaited entry whose apply deadline is not after `now` becomes
    /// unresolved, but for a restored one, and so does one that builds the
    /// lane while the lane is not built. Each note below calls it first,
    /// so knowledge taken at `now` never counts as taken before a deadline
    /// at or before `now`.
    fn expire(&mut self, now: u64) {
        for i in 0..self.known.len() {
            let k = self.known[i];
            let awaited = k.held == Held::Awaited && !k.restored;
            let unbuilt = k.held == Held::InTime && self.building.contains(&k.log_id.index);
            if (awaited || unbuilt) && now >= self.deadline(&k) {
                self.known[i].held = Held::Unresolved;
            }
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
            committed_ns: None,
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

    /// The commit of known entry `i` is known at `now`. The first time, its
    /// slack, the apply deadline less `now`, is queued for the reports. A
    /// restored entry is held in time only while this voter has processed
    /// no tick since the restart: a tick computed before its commit was
    /// known lacks it.
    fn committed_at(&mut self, i: usize, now: u64) {
        let k = &mut self.known[i];
        if k.held == Held::Awaited {
            k.held = if k.restored && self.own.processed.is_some() {
                Held::Unresolved
            } else {
                Held::InTime
            };
        }
        if self.known[i].committed_ns.is_none() {
            self.known[i].committed_ns = Some(now);
            let k = self.known[i];
            let slack = self.deadline(&k) as i128 - now as i128;
            self.slack(Slack {
                log_index: k.log_id.index,
                slack_ns: slack.clamp(i64::MIN.into(), i64::MAX.into()) as i64,
                stamp_ns: k.apply_ns,
            });
        }
        let id = self.known[i].log_id;
        self.settle(id);
        self.take_raise(id);
    }

    /// Drops every other entry known at the index of `id`, which commits
    /// there: none of them can.
    fn settle(&mut self, id: LogId<NodeId>) {
        self.known
            .retain(|k| k.log_id.index != id.index || k.log_id == id);
    }

    /// A raise applies once this replica holds it in time and stores it.
    fn take_raise(&mut self, id: LogId<NodeId>) {
        let Some(k) = self.known.iter().find(|k| k.log_id == id) else {
            return;
        };
        if let (Held::InTime, true, Some(t)) = (k.held, k.stored, k.raise) {
            let key = (k.apply_ns, id.index);
            let i = self.timings.partition_point(|(k, _)| *k < key);
            if self.timings.get(i).is_none_or(|(k, _)| *k != key) {
                self.timings.insert(i, (key, t));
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
        let k = &mut self.known[i];
        k.stored = true;
        k.raise = raise;
        // A commit known from a listing before the entry was stored was
        // judged without its change; under the earlier deadline it may be
        // late.
        let k = *k;
        if k.held == Held::InTime && k.committed_ns.is_some_and(|at| at >= self.deadline(&k)) {
            self.known[i].held = Held::Unresolved;
        }
        self.take_raise(log_id);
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
    /// settles the entry it decides. An entry held at start at or below
    /// the snapshot only raises the floor: it is applied already. One
    /// above it is listed again, and may still be uncommitted. If its apply
    /// point is not after the restart, it stays awaited until its commit is
    /// known; it counts as held in time then only if this voter processed
    /// no tick since the restart, and as unresolved otherwise. An
    /// installed snapshot settles every entry at or below its last one
    /// ([`Contact::installed`]).
    pub fn follow(&mut self, change: Change<'_>, now: u64) {
        match change {
            Change::Truncated(from) => self.truncated(from),
            Change::Installed(last) => self.installed(last),
            Change::Saved(last) => self.snapshot_index = Some(last.index),
            Change::Held(entry) => {
                self.decode(entry);
            }
            Change::Stored(entry) => {
                let decoded = self.decode(entry);
                self.departure_in(entry.log_id, decoded.as_ref(), false);
                if let Some((a, raise)) = decoded.and_then(|e| e.body.change_at()) {
                    self.stored(entry.log_id, a, raise, now);
                }
            }
            Change::Restored(entry) => {
                let decoded = self.decode(entry);
                self.departure_in(entry.log_id, decoded.as_ref(), false);
                if let Some((a, raise)) = decoded.and_then(|e| e.body.change_at()) {
                    self.stored(entry.log_id, a, raise, now);
                    if a <= now {
                        let i = self.learn(entry.log_id, a, now);
                        self.known[i].held = Held::Awaited;
                        self.known[i].restored = true;
                    }
                }
            }
            Change::Committed(entry) => {
                let decoded = self.decode(entry);
                self.departure_in(entry.log_id, decoded.as_ref(), true);
                match decoded.as_ref().map(|e| &e.body) {
                    Some(crate::entry::Body::Decide { index, .. }) => {
                        self.known.retain(|k| k.log_id.index != *index);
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
                                false => self.withdraw(0),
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
                if let Some(crate::entry::Body::Baseline {
                    order,
                    key,
                    versions,
                    apply_ns,
                }) = decoded.map(|e| e.body)
                {
                    let late = self
                        .known
                        .iter()
                        .any(|k| k.log_id == entry.log_id && k.held != Held::InTime);
                    // A naming of this voter's key that ends its mismatch
                    // without naming it first puts it in shadow: only the
                    // first named commits unverified.
                    if self.version_mismatch(apply_ns)
                        && self.own.key == Some(key)
                        && order.first() != Some(&self.me)
                    {
                        self.shadow = true;
                    }
                    if self.baselines.is_full() {
                        self.baselines.remove(0);
                    }
                    let named = crate::baseline::Named {
                        order,
                        key,
                        versions,
                    };
                    let _ = self.baselines.push(Order::new(apply_ns, &named, late));
                }
            }
        }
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
    }

    /// Takes the timings and rank orders of `observed`, the state of a
    /// snapshot this voter installed at a join or loaded at a restart.
    /// The entries that committed them lie below the snapshot, so its log
    /// never shows them again. A rank order taken so counts as learned in
    /// time: the voter computed nothing under it before. A `Restart` in it
    /// raises the stamping floor to its start, as decoding the entry does,
    /// so a voter that joined after the entry stamps no command before it.
    ///
    /// It merges, so it may run at any point after the install or the
    /// load: an order this voter already holds, the same order at the same
    /// apply point from an entry it saw commit, keeps the flag that commit
    /// gave it. Like the commit path, it keeps the newest four orders,
    /// which can drop the one in force at the snapshot's boundary.
    pub fn restore(&mut self, observed: &crate::observe::Observed) {
        if let Some((_, _, start)) = observed.restarted {
            self.raise_floor(start);
            self.restart = self.restart.max(Some(start));
        }
        for &(at, timing) in &observed.timing {
            let key = (at, 0);
            match self.timings.binary_search_by_key(&key, |(k, _)| *k) {
                Ok(i) => self.timings[i].1 = timing,
                Err(i) => self.timings.insert(i, (key, timing)),
            }
        }
        for (at, named) in &observed.baselines {
            let order = Order::new(*at, named, false);
            if self.baselines.iter().any(|o| {
                Order {
                    late: false,
                    ..o.clone()
                } == order
            }) {
                continue;
            }
            let mut i = self.baselines.partition_point(|o| o.at <= *at);
            if self.baselines.is_full() {
                if i == 0 {
                    continue;
                }
                self.baselines.remove(0);
                i -= 1;
            }
            let _ = self.baselines.insert(i, order);
        }
    }

    /// This voter installed a leader's snapshot through `last`. Every
    /// entry at or below it is settled: applied in the snapshot's state,
    /// or overwritten. None stays awaited, listed or unresolved, so none
    /// degrades a tick from then on; what still applies is the snapshot's
    /// pending set. The snapshot replaces the function state, so a voter
    /// that diverged no longer is; it stays withdrawn until it resumes.
    ///
    /// Three things this relies on the caller for:
    /// - a snapshot carries no signal state, so a function that keeps one
    ///   reports its state not built ([`Contact::set_built`]) until the
    ///   signal state is handed over; reported built earlier, it may be
    ///   named and resume with the signal state it diverged with;
    /// - a unit that began before the install holds samples computed
    ///   under the old state, and its hash would diverge the voter again;
    ///   the shadow bound may still lie before the install, so the caller
    ///   records no such unit ([`Contact::record_unit`]);
    /// - the caller puts the voter in shadow ([`Contact::set_shadow`]): a
    ///   naming the snapshot carries reaches the core through
    ///   [`Contact::restore`], which sets none.
    pub fn installed(&mut self, last: LogId<NodeId>) {
        self.known.retain(|k| k.log_id.index > last.index);
        self.departures
            .retain(|(id, _, committed)| *committed || id.index > last.index);
        self.note_commit(last);
        self.undiverge();
    }

    /// This engine took a signal state replayed to the set's state and
    /// reports it built. Missing its state, the voter diverged on every
    /// tick it decided; with the set's state it no longer is. Its
    /// divergence ends as on an install, and it is withdrawn from tick 0
    /// and in shadow: it commits again once a unit it computed there
    /// equals a committed one, or a rank order names it first
    /// ([`Contact::set_shadow`]). Its join counts again from the next
    /// [`Contact::set_joined`]: a unit begun before the hand-off holds
    /// samples computed without the state.
    pub fn took_state(&mut self) {
        self.set_built(true, false);
        self.undiverge();
        self.withdraw(0);
        self.shadow = true;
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
        self.diverged_by = None;
        self.own.diverged = false;
        self.awaited.clear();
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
        let silence = self.timing(now).silence();
        let sent_at = self.sent_at(report.echo.map_or(0, |e| e.seq));
        let stepped_seq = self.stepped_seq;
        let Some(peer) = self.peer_mut(report.from) else {
            return;
        };
        if peer.last.as_ref().is_some_and(|l| l.seq >= report.seq) {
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
        if peer.silent(received_at, silence) {
            peer.silent_until = Some(received_at);
        }
        if peer.stepped_at != report.own.stepped_at {
            peer.stepped_at = report.own.stepped_at;
            peer.exchanges.clear();
        }
        if let (Some(echo), Some(t1)) = (report.echo, sent_at)
            && echo.seq > peer.echoed
        {
            // Four timestamps: sent here, received there, sent there,
            // received here.
            let away = received_at.saturating_sub(t1);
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
                let offset = (i128::from(echo.received_at) - i128::from(t1)
                    + i128::from(report.sent_at)
                    - i128::from(received_at))
                    / 2;
                if peer.exchanges.is_full() {
                    peer.exchanges.remove(0);
                }
                let _ = peer.exchanges.push(Exchange {
                    offset: offset.clamp(i64::MIN.into(), i64::MAX.into()) as i64,
                    rtt: away - held,
                });
            }
        }
        peer.rx_at = received_at;
        peer.last = Some(report.clone());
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
            if report.committed.is_some_and(|c| c.index >= l.log_id.index) {
                self.committed_at(i, now);
            }
        }
        self.compare_awaited();
    }

    /// When this core sent report `seq`, while it is still in the ring; a
    /// seq of an earlier process on the same store is not.
    fn sent_at(&self, seq: u64) -> Option<u64> {
        let (sent, at) = self.sent[seq as usize % SENT];
        (seq > 0 && sent == seq).then_some(at)
    }

    fn peer(&self, id: NodeId) -> Option<&Peer> {
        self.peers.iter().find(|p| p.id == id)
    }

    fn peer_mut(&mut self, id: NodeId) -> Option<&mut Peer> {
        let i = match self.peers.iter().position(|p| p.id == id) {
            Some(i) => i,
            None if self.peers.len() < self.peers.capacity() => {
                self.peers.push(Peer {
                    id,
                    slot: None,
                    last: None,
                    rx_at: 0,
                    silent_until: None,
                    echoed: 0,
                    rtt: Window::new(BUCKET, 0),
                    exchanges: Fixed::new(),
                    stepped_at: None,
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

    /// The configurations the fence counts at `now`: this voter's own and
    /// every one named by a voter it does not hold silent and that is a
    /// member of one already counted.
    fn counted(&self, now: u64) -> Fixed<&Config, { crate::report::HEARD + 1 }> {
        let mut counted: Fixed<&Config, { crate::report::HEARD + 1 }> = Fixed::new();
        let _ = counted.push(&self.config);
        loop {
            let mut grew = false;
            for p in &self.peers {
                let Some(r) = &p.last else { continue };
                if self.silent(p.id, now)
                    || !counted.iter().any(|c| c.contains(p.id))
                    || counted.iter().any(|c| **c == r.config)
                {
                    continue;
                }
                grew |= counted.push(&r.config).is_ok();
            }
            if !grew {
                return counted;
            }
        }
    }

    /// Whether the tick from `start` to `end`, due at `due`, passed the
    /// fence: in every set of every counted configuration, a majority, this
    /// voter included, echoed a report it sent at or after `end - w`. An
    /// echo from a voter that held this one silent at or after `due - g`
    /// does not count.
    pub fn passed(&self, start: u64, end: u64, due: u64, now: u64) -> bool {
        let t = self.timing(start);
        let from = end.saturating_sub(t.w);
        let void_from = due.saturating_sub(t.g);
        let echoed = |v: NodeId| {
            let echo = self.peer(v).and_then(|p| p.last.as_ref()?.echo);
            echo.is_some_and(|e| {
                self.sent_at(e.seq).is_some_and(|s| s >= from)
                    && e.silent_at.is_none_or(|s| s < void_from)
            })
        };
        let counted = self.counted(now);
        let sets = || counted.iter().flat_map(|c| c.sets.iter());
        sets().next().is_some()
            && sets().all(|set| {
                let yes = set.iter().filter(|&&v| v == self.me || echoed(v)).count();
                2 * yes > set.len()
            })
    }

    /// Whether every set of this voter's configuration has a majority, this
    /// voter included, heard directly within w of `now`.
    pub fn majority_contact(&self, now: u64) -> bool {
        !self.config.sets.is_empty()
            && self
                .config
                .sets
                .iter()
                .all(|set| 2 * set.iter().filter(|&&v| self.in_contact(v, now)).count() > set.len())
    }

    /// Whether a majority of every set of this voter's configuration, this
    /// voter included, was heard after `t`, on the TAI clock: a quorum that
    /// outlived an incarnation started at `t`.
    pub fn heard_after(&self, t: u64) -> bool {
        let heard = |v: NodeId| {
            v == self.me
                || self
                    .peer(v)
                    .is_some_and(|p| p.last.is_some() && p.rx_at > t)
        };
        !self.config.sets.is_empty()
            && (self.config.sets.iter())
                .all(|set| 2 * set.iter().filter(|&&v| heard(v)).count() > set.len())
    }

    /// Initial readiness requires direct contact within w of `now` with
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
        2 * (own + self.peers.iter().enumerate().filter(first).count()) > self.booked
    }

    /// Whether this voter heard `voter` directly within w of `now`; itself
    /// always.
    pub fn in_contact(&self, voter: NodeId, now: u64) -> bool {
        let w = self.timing(now).w;
        voter == self.me
            || self
                .peer(voter)
                .is_some_and(|p| p.last.is_some() && p.rx_at + w > now)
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

    /// Whether a tick holding apply points up to `t` is degraded at `now`
    /// by an entry this voter cannot resolve: one unresolved, or one a
    /// voter it hears could not list.
    pub fn unresolved_through(&self, t: u64, now: u64) -> bool {
        self.known
            .iter()
            .any(|k| k.held == Held::Unresolved && k.apply_ns <= t)
            || self.peers.iter().any(|p| {
                !self.silent(p.id, now)
                    && p.last
                        .as_ref()
                        .and_then(|r| r.unlisted_min)
                        .is_some_and(|a| a <= t)
            })
    }

    /// A digest of the entries that degrade a tick holding apply points up
    /// to `t` at `now`: those unresolved or still awaited past their
    /// deadline, and the lowest apply point a peer in contact left
    /// unlisted; 0 when none does. Replicas that hold the same entries unresolved
    /// compute the same digest.
    pub fn unresolved_digest(&self, t: u64, now: u64) -> u64 {
        let mut digest = 0;
        for k in &self.known {
            let late =
                k.held == Held::Unresolved || k.held == Held::Awaited && now >= self.deadline(k);
            if late && k.apply_ns <= t {
                digest = mix(digest, k.log_id.index);
            }
        }
        let unlisted = self.peers.iter().filter_map(|p| {
            let r = p.last.as_ref()?;
            (!self.silent(p.id, now)).then_some(r.unlisted_min?)
        });
        if let Some(a) = unlisted.filter(|&a| a <= t).min() {
            digest = mix(digest ^ 1, a);
        }
        digest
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
            rank,
            silence,
            until,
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

    /// The join of this voter is done at `now`: its log applied through
    /// the newest commit it knew, and its state built
    /// ([`Contact::built`]). The first such call counts.
    pub fn set_joined(&mut self, now: u64) {
        if self.own.built {
            self.joined.get_or_insert(now);
        }
    }

    /// Whether this voter's state is established at `t`: its join was
    /// done by then, its state built since, and the naming in force at
    /// `t` names its key.
    pub fn established(&self, t: u64) -> bool {
        self.joined.is_some_and(|j| t >= j) && !self.version_mismatch(t)
    }

    /// Ends shadow unverified, as a naming that puts this voter first
    /// does, for a voter none of whose outputs is hashed: once a tick it
    /// withheld there completes `units`, a unit on every output, each
    /// computed whole in shadow and after its state was established
    /// ([`Contact::established`]). A unit is whole in shadow once it
    /// started at or after `Contact::withheld_end`. Whether it left.
    pub fn leave_shadow_unverified(
        &mut self,
        mut units: impl Iterator<Item = (u16, Option<Unit>)>,
    ) -> bool {
        let whole = |(o, u): (u16, Option<Unit>)| {
            u.is_some_and(|u| {
                self.withheld_end(o).is_some_and(|e| u.start >= e) && self.established(u.start)
            })
        };
        let leave = self.shadow && units.all(whole);
        if leave {
            self.resume();
        }
        leave
    }

    /// Withdraws this voter from the tick starting at `from` on, every
    /// output alike: from then it commits only through on evidence.
    pub fn withdraw(&mut self, from: u64) {
        self.own.withdrawn = Some(self.own.withdrawn.map_or(from, |w| w.min(from)));
    }

    /// Ends a withdrawal and shadow; a diverged voter stays withdrawn.
    pub fn resume(&mut self) {
        if !self.diverged {
            self.own.withdrawn = None;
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
        self.own.diverged = true;
        self.awaited.clear();
        self.shadow_units.clear();
    }

    pub fn diverged(&self) -> bool {
        self.diverged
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
    /// - holds it at a lower rank;
    /// - holds or committed it with an equal digest;
    /// - is silent: a majority of every set of this voter's configuration,
    ///   this voter included, held it silent in reports sent at or after
    ///   the tick's due time.
    ///
    /// A voter that committed the tick with another digest, or that
    /// committed it through on this voter's silence, makes it withhold.
    /// Being withdrawn is no evidence: a withdrawn voter still commits
    /// through, so only its status shows what it did with the tick.
    pub fn evidence(&self, tick: &Tick, digest: u64, rank: u8, now: u64) -> Evidence {
        let mut silence = Ids::new();
        let mut seen = Ids::new();
        for &v in self.config.sets.iter().flatten() {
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
                Some(run) if run.kind == Kind::Withheld => continue,
                Some(run) if run.digest == digest || run.rank > rank => continue,
                _ => {}
            }
            if self.held_silent(v, tick.due, now) {
                let _ = silence.push(v);
                continue;
            }
            return Evidence::Wait;
        }
        Evidence::Through(silence)
    }

    /// Whether a majority of every set of this voter's configuration, this
    /// voter included, held `voter` silent in reports sent at or after
    /// `due`.
    fn held_silent(&self, voter: NodeId, due: u64, now: u64) -> bool {
        let holds = |v: NodeId| {
            if v == self.me {
                return now >= due && self.silent(voter, now);
            }
            let last = self.peer(v).and_then(|p| p.last.as_ref());
            last.is_some_and(|r| r.sent_at >= due && r.silent.contains(&voter))
        };
        !self.config.sets.is_empty()
            && self.config.sets.iter().all(|set| {
                let yes = set.iter().filter(|&&v| v != voter && holds(v)).count();
                2 * yes > set.len()
            })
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
        let own = self.known.iter().filter(|k| k.held == Held::Unresolved);
        let peers = self.peers.iter().filter(|p| !self.silent(p.id, now));
        let peers = peers
            .filter_map(|p| p.last.as_ref())
            .flat_map(|r| r.unresolved.iter());
        own.map(|k| k.log_id.index).chain(peers.copied()).collect()
    }

    /// Whether this voter or an engine voter in contact committed the
    /// entry at `index`, does not hold it unresolved and processed past
    /// `apply_ns`: its function state holds the entry's commands. A report
    /// whose unresolved list is full counts for nothing, since it may
    /// leave the entry out.
    pub fn applied_by_some(&self, index: u64, apply_ns: u64, now: u64) -> bool {
        let own = self.committed.is_some_and(|c| c.index >= index)
            && self.own.processed.is_some_and(|p| p >= apply_ns)
            && !self
                .known
                .iter()
                .any(|k| k.log_id.index == index && k.held != Held::InTime);
        own || self
            .peers
            .iter()
            .filter(|p| !self.silent(p.id, now))
            .filter_map(|p| p.last.as_ref())
            .any(|r| {
                r.own.role == Role::Engine
                    && r.committed.is_some_and(|c| c.index >= index)
                    && r.own.processed.is_some_and(|p| p >= apply_ns)
                    && r.unresolved.len() < crate::report::UNRESOLVED
                    && !r.unresolved.contains(&index)
            })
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
    /// test, for that voter alone), or neither yet.
    pub fn seen(&self, slot: &crate::timeline::Slot, now: u64) -> std::vec::Vec<(NodeId, Seen)> {
        let (a, index) = (slot.0, slot.1);
        let own = (self.own.role == Role::Engine).then(|| {
            let applied = self.committed.is_some_and(|c| c.index >= index)
                && self.own.processed.is_some_and(|p| p >= a)
                && !self
                    .known
                    .iter()
                    .any(|k| k.log_id.index == index && k.held != Held::InTime);
            (self.me, self.fault, applied)
        });
        let peers = self
            .peers
            .iter()
            .filter(|p| !self.silent(p.id, now))
            .filter_map(|p| Some((p.id, p.last.as_ref()?)))
            .filter(|(_, r)| r.own.role == Role::Engine)
            .map(|(id, r)| {
                let applied = r.committed.is_some_and(|c| c.index >= index)
                    && r.own.processed.is_some_and(|p| p >= a)
                    && r.unresolved.len() < crate::report::UNRESOLVED
                    && !r.unresolved.contains(&index);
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
    /// committed last that applies by then; 0 before any.
    pub fn rank(&self, t: u64) -> u8 {
        match self.baseline_at(t) {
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
                .is_some_and(|o| o.at >= w && !o.late && o.ids.first() == Some(&self.me))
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

    fn baseline_at(&self, t: u64) -> Option<&Order> {
        self.baselines.iter().rev().find(|o| o.at <= t)
    }

    /// The engine voters of the newest configuration as the leader sees
    /// them, this voter included, for [`crate::baseline::Naming::name`].
    /// A voter not heard yet is left out.
    pub fn candidates(&self, now: u64) -> Vec<crate::baseline::Candidate> {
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
                key: own.key,
                versions: own.versions,
                revision,
            });
        }
        out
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

    /// Whether a [`Contact::donor`] commits and does not depart: a donor
    /// of this voter's key a diverged voter resyncs from.
    pub fn committing_donor(&self, now: u64) -> bool {
        self.donor(now)
            .and_then(|d| self.peer(d)?.last.as_ref())
            .is_some_and(|r| r.departing.is_none() && self.committing(&r.own, now))
    }

    /// Whether this diverged, built engine asks to leave and join again as
    /// a fresh incarnation, which takes the set's state from a donor: one
    /// commits on its key ([`Contact::committing_donor`]). It leaves at the
    /// apply of its resync `Departure` ([`Contact::resynced`]), which the
    /// leader commits through the departure gate ([`Contact::grant`]).
    pub fn resync(&self, now: u64) -> bool {
        self.diverged && self.own.built && self.committing_donor(now)
    }

    /// Whether the leader commits a resync `Departure` of `voter` at `now`:
    /// the voters of the newest configuration other than it that the
    /// leader hears, itself, the witness and diverged voters included,
    /// are a majority of every set, since a diverged voter keeps its store
    /// and its vote; another engine voter of its key commits; every other
    /// engine voter is heard, built and not filling, and committing,
    /// withdrawn, or diverged and so waiting for its own resync; and every
    /// engine voter that reports a revision reports the same one, so no
    /// resync lands between the steps of a roll. A withdrawn engine keeps
    /// its store and its vote too, and resumes once the fresh incarnation
    /// commits beside the others. An engine down, unbuilt or filling holds
    /// the resync, so a resync never takes a second engine out of a set
    /// already short of one.
    fn resync_passes(&self, voter: NodeId, now: u64) -> bool {
        let heard = |v: NodeId| v != voter && (v == self.me || self.in_contact(v, now));
        let own = |v: NodeId| match v == self.me {
            true => Some(self.own),
            false => self.peer(v)?.last.as_ref().map(|r| r.own),
        };
        let key = own(voter).and_then(|o| o.key);
        let donor = self.voters().iter().any(|&v| {
            heard(v)
                && own(v).is_some_and(|o| {
                    o.role == Role::Engine
                        && key.is_some()
                        && o.key == key
                        && self.committing(&o, now)
                })
        });
        let runs = |v: NodeId| {
            own(v).is_some_and(|o| {
                o.role == Role::Witness
                    || (heard(v)
                        && o.built
                        && !o.filling
                        && (o.diverged || o.withdrawn.is_some() || self.committing(&o, now)))
            })
        };
        let revision = |v: NodeId| match v == self.me {
            true => self.revision,
            false => self.peer(v)?.last.as_ref()?.revision,
        };
        let voters = self.voters();
        let mut revisions = (voters.iter())
            .filter(|&&v| own(v).is_some_and(|o| o.role == Role::Engine))
            .filter_map(|&v| revision(v));
        let one_revision = revisions.next().is_none_or(|r| revisions.all(|o| o == r));
        donor
            && one_revision
            && voters.iter().all(|&v| v == voter || runs(v))
            && !self.config.sets.is_empty()
            && (self.config.sets.iter())
                .all(|set| 2 * set.iter().filter(|&&v| heard(v)).count() > set.len())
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

    /// Rebuilds this diverged, built engine in place while no donor
    /// commits on its key ([`Contact::committing_donor`]): it takes its own
    /// state as the set's ([`Contact::took_state`]), withdrawn from tick 0
    /// and a naming candidate again, so where every engine is diverged the
    /// set names a baseline again. An unbuilt one joins as it does, and one
    /// that departs leaves. Whether it rebuilt.
    pub fn rebuild(&mut self, now: u64) -> bool {
        let rebuilds = self.diverged
            && self.own.built
            && self.departing.is_none()
            && !self.committing_donor(now);
        if rebuilds {
            self.took_state();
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
    /// processing, not withdrawn, not diverged, and of the key of the
    /// naming in force.
    fn committing(&self, own: &Own, now: u64) -> bool {
        own.built
            && own.processed.is_some()
            && own.withdrawn.is_none()
            && !own.diverged
            && !self.other_key(own.key, now)
    }

    /// The digest this voter holds `tick` with, fenced and degraded and
    /// waiting for evidence: the one it was computed under, whatever this
    /// voter learned since.
    pub fn held(&self, tick: &Tick) -> Option<u64> {
        self.ticks
            .iter()
            .find(|s| s.output == tick.output && s.index == tick.index && s.kind == Kind::Held)
            .map(|s| s.digest)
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

    /// The entries this voter knows, in (apply point, log index) order.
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
    /// they are applied and every voter of the configurations counted at
    /// `now`, this one included, reported a commit index at or above them.
    /// Until then a voter that lags is listed each one: the fence's quorum
    /// intersection needs the echoing voter's report to list what it
    /// stores, whatever this voter has decided.
    pub fn forget_through(&mut self, t: u64, now: u64) {
        let mut all = self.committed.map(|c| c.index);
        for &v in self
            .counted(now)
            .iter()
            .flat_map(|c| c.sets.iter().flatten())
        {
            if v != self.me {
                let theirs = self.peer(v).and_then(|p| p.last.as_ref()?.committed);
                all = all.min(theirs.map(|c| c.index));
            }
        }
        self.known.retain(|k| {
            !(k.held == Held::InTime && k.apply_ns <= t && all.is_some_and(|c| k.log_id.index <= c))
        });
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
        Some(
            (2 * PERIOD + 2_000_000)
                .saturating_add(rtt)
                .saturating_add(jitter),
        )
    }

    pub fn stats(&self, into: &mut Stats) {
        into.jitter.clone_from(self.jitter.total());
        into.rtt.clear();
        for p in &self.peers {
            let role = p.last.as_ref().map_or(Role::Engine, |r| r.own.role);
            if into.rtt.push((p.id, role, Histogram::new(BUCKET))).is_ok() {
                into.rtt.last_mut().unwrap().2.clone_from(p.rtt.total());
            }
        }
    }

    /// Builds this period's report for every addressee and hands each to
    /// `send`, then drops the slack records they carried.
    pub fn period(&mut self, now: u64, mut send: impl FnMut(NodeId, &Report)) {
        self.expire(now);
        // The periods on the TAI clock, so a voter restarted on its store
        // numbers its reports above those of its earlier process.
        self.seq = (self.seq + 1).max(now / PERIOD + 1);
        self.sent[self.seq as usize % SENT] = (self.seq, now);
        self.jitter.advance(now);
        for p in &mut self.peers {
            p.rtt.advance(now);
        }
        for (_, w) in &mut self.arrivals {
            w.advance(now);
        }
        self.own.clock_verified = self.clock_verified(now);
        self.own.required_m = self
            .arrivals
            .iter()
            .filter_map(|(_, w)| w.p9999())
            .max()
            .map(required_margin);
        self.own.required_w = self.required_w(now);
        let silence = self.timing(now).silence();
        let cap = self.timing(now);
        let window = now.saturating_add(cap.cap + cap.w);

        let out = &mut *self.out;
        out.from = self.me;
        out.seq = self.seq;
        out.sent_at = now;
        out.committed = self.committed;
        out.config.clone_from(&self.config);
        out.estimate = self.estimate;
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
        out.silent.clear();
        out.heard.clear();
        for p in &self.peers {
            if p.silent(now, silence) {
                let _ = out.silent.push(p.id);
            } else if let Some(r) = &p.last {
                let _ = out.heard.push(Heard {
                    voter: p.id,
                    generated_at: r.sent_at,
                    own: r.own,
                });
            }
        }

        for &to in &self.addressees {
            let Some(p) = self.peers.iter().find(|p| p.id == to) else {
                continue;
            };
            let names = self.names.iter().find(|(id, _)| *id == to);
            out.names = names.map_or(Names::Unnamed, |&(_, n)| n);
            out.echo = p.last.as_ref().map(|r| Echo {
                seq: r.seq,
                received_at: p.rx_at,
                silent_at: if p.silent(now, silence) {
                    Some(now)
                } else {
                    p.silent_until
                },
            });
            let above = p.last.as_ref().and_then(|r| r.committed).map(|c| c.index);
            out.listed.clear();
            out.unlisted_min = None;
            let candidates = self.known.iter().filter(|k| {
                k.stored && k.apply_ns < window && above.is_none_or(|c| k.log_id.index > c)
            });
            for k in candidates {
                let entry = Listed {
                    log_id: k.log_id,
                    apply_ns: k.apply_ns,
                };
                if out.listed.push(entry).is_err() {
                    out.unlisted_min = Some(k.apply_ns);
                    break;
                }
            }
            send(to, out);
        }
        self.slack.clear();
    }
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

/// The `n`-th newest run of one output's statuses, sorted by index.
fn nth_newest_run(statuses: &[Status], n: usize) -> Option<Run> {
    let joins = |p: &Status, s: &Status| {
        p.index + 1 == s.index
            && (p.kind, p.digest, p.rank, &p.silence) == (s.kind, s.digest, s.rank, &s.silence)
    };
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
mod tests {
    use openraft::CommittedLeaderId;

    use super::*;

    const MS: u64 = 1_000_000;
    const T: Timing = Timing {
        w: 8 * MS,
        g: 6 * MS,
        d: 10 * MS,
        m: 0,
        cap: 80 * MS,
    };

    fn named(ids: &[NodeId]) -> crate::baseline::Named {
        crate::baseline::Named {
            order: ids.to_vec(),
            ..Default::default()
        }
    }

    fn id(term: u64, index: u64) -> LogId<NodeId> {
        LogId::new(CommittedLeaderId::new(term, 1), index)
    }

    fn config(sets: &[&[NodeId]]) -> Config {
        let mut c = Config::default();
        for set in sets {
            c.sets.push(Fixed::from_slice(set).unwrap()).unwrap();
        }
        c
    }

    // A singleton's contact core counts one engine, itself, so a fault on
    // a command is a majority of the engines.
    #[test]
    fn a_contact_of_one_counts_one_engine() {
        assert_eq!(Contact::alone(1, T).engines(), 1);
    }

    /// Voters 1..=n in one configuration.
    /// Names `v` the baseline from 0 in `c`'s view and records a committed
    /// verdict that agreed with it: in a set of two engines, a mismatch
    /// with it diverges a resuming voter.
    fn trust(c: &mut Contact, v: NodeId) {
        let named = crate::baseline::Named {
            order: vec![v],
            key: c.own.key.unwrap_or_default(),
            versions: c.own.versions.unwrap_or_default(),
        };
        let _ = c.baselines.push(Order::new(0, &named, false));
        let _ = c.verified.push(v);
    }

    fn mesh(n: u64) -> Vec<Contact> {
        let ids: std::vec::Vec<_> = (1..=n).collect();
        (1..=n)
            .map(|me| {
                let mut c = Contact::new(me, Role::Engine, T);
                c.set_config(config(&[&ids]), &[]);
                c
            })
            .collect()
    }

    /// Every voter reports at `now`; a report crosses unless its link is
    /// cut, and arrives at once.
    fn round(cs: &mut [Contact], now: u64, cut: &[(NodeId, NodeId)]) {
        let mut sent = std::vec::Vec::new();
        for c in cs.iter_mut() {
            let from = c.me;
            c.period(now, |to, r| sent.push((from, to, r.clone())));
        }
        for (from, to, r) in sent {
            if cut.contains(&(from, to)) || cut.contains(&(to, from)) {
                continue;
            }
            if let Some(c) = cs.iter_mut().find(|c| c.me == to) {
                c.fold(&r, now, now);
            }
        }
    }

    fn rounds(cs: &mut [Contact], from: u64, to: u64, cut: &[(NodeId, NodeId)]) {
        for now in (from..=to).step_by(PERIOD as usize) {
            round(cs, now, cut);
        }
    }

    // A diverged, built engine asks to resync while a donor commits on its
    // key. The leader commits the resync while the voters it hears other
    // than that engine are a majority of every set, another engine of its
    // key commits, and every other engine is heard, built and not filling,
    // and committing, withdrawn, or diverged and waiting for its own: one
    // down, filling or unbuilt holds it, so a resync never takes a second
    // engine out at once.
    #[test]
    fn a_resync_needs_a_quorum_without_the_engine_and_a_donor() {
        let mut cs = mesh(5);
        let versions = crate::report::Versions::default();
        for c in cs.iter_mut() {
            c.set_identity([0; 32], versions, [0; 32]);
            c.set_built(true, false);
            c.set_processed(Some(MS), None);
        }
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert!(!cs[3].ask_resync(20 * MS), "not diverged");
        cs[3].diverge();
        cs[1].diverge();
        cs[2].withdraw(0);
        rounds(&mut cs, 22 * MS, 40 * MS, &[]);
        assert!(cs[3].ask_resync(40 * MS));
        rounds(&mut cs, 42 * MS, 60 * MS, &[]);
        assert_eq!(
            cs[0].grant(60 * MS, &[]),
            [(4, Class::Resync)],
            "3 is withdrawn"
        );
        cs[2].resume();
        rounds(&mut cs, 62 * MS, 80 * MS, &[]);
        assert_eq!(
            cs[0].grant(80 * MS, &[]),
            [(4, Class::Resync)],
            "2 is diverged"
        );
        cs[2].set_built(true, true);
        rounds(&mut cs, 81 * MS, 81 * MS, &[]);
        assert_eq!(cs[0].grant(81 * MS, &[]), [], "3 is filling");
        cs[2].set_built(true, false);
        let five: std::vec::Vec<_> = (1..=4).map(|v| (5, v)).collect();
        rounds(&mut cs, 82 * MS, 100 * MS, &five);
        assert_eq!(cs[0].grant(100 * MS, &[]), [], "5 is down");
        cs[4].set_built(false, false);
        rounds(&mut cs, 102 * MS, 120 * MS, &[]);
        assert_eq!(cs[0].grant(120 * MS, &[]), [], "5 is unbuilt");
        for k in [0, 2, 4] {
            cs[k].set_built(true, false);
            cs[k].diverge();
        }
        rounds(&mut cs, 122 * MS, 140 * MS, &[]);
        assert_eq!(cs[0].grant(140 * MS, &[]), [], "no donor commits");
        cs[3].set_built(false, false);
        assert!(!cs[3].resync(140 * MS), "an unbuilt one joins as it does");
    }

    // At N = 3, 2 is diverged and 3 withdrawn by a late tick, so only 1
    // commits: 3's mismatch with 1 alone diverges nobody. 2 resyncs beside
    // 1 and 3, which keep their stores and votes, and once its fresh
    // incarnation commits, 3 resumes on a unit equal to both, so 1 does
    // not commit alone from then on.
    #[test]
    fn a_diverged_engine_resyncs_beside_a_withdrawn_one_which_then_resumes() {
        let mut cs = mesh(3);
        let versions = crate::report::Versions::default();
        let start = |c: &mut Contact| {
            c.set_identity([0; 32], versions, [0; 32]);
            c.set_built(true, false);
            c.set_processed(Some(MS), None);
        };
        cs.iter_mut().for_each(start);
        rounds(&mut cs, 0, 20 * MS, &[]);
        cs[1].diverge();
        cs[2].withdraw(0);
        rounds(&mut cs, 22 * MS, 40 * MS, &[]);
        assert!(cs[1].ask_resync(40 * MS));
        rounds(&mut cs, 42 * MS, 60 * MS, &[]);
        assert_eq!(cs[0].grant(60 * MS, &[]), [(2, Class::Resync)]);
        cs[1] = Contact::new(2, Role::Engine, T);
        cs[1].set_config(config(&[&[1, 2, 3]]), &[]);
        start(&mut cs[1]);
        for c in &mut cs[..2] {
            c.set_status(&TICK, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
            c.record_unit(unit(TICK.index, 5));
        }
        cs[2].await_unit(&TICK, Unit::at(TICK.index, TICK.start));
        round(&mut cs, 62 * MS, &[]);
        cs[2].record_unit(unit(TICK.index, 5));
        rounds(&mut cs, 64 * MS, 80 * MS, &[]);
        assert_eq!(cs[2].withdrawn(), None, "3 resumed");
    }

    // A roll replaces the engines one step at a time, and between two
    // steps the replaced ones report the new revision: the leader commits
    // no resync then, so a step does not land beside one. An engine that
    // reports no revision passes, and the witness, of another
    // StatefulSet, is left out.
    #[test]
    fn a_resync_waits_for_the_engines_to_roll() {
        let mut cs = mesh(3);
        let versions = crate::report::Versions::default();
        for c in cs.iter_mut() {
            c.set_identity([0; 32], versions, [0; 32]);
            c.set_built(true, false);
            c.set_processed(Some(MS), None);
        }
        cs[0].set_revision(1);
        cs[1].set_revision(1);
        rounds(&mut cs, 0, 20 * MS, &[]);
        cs[1].diverge();
        rounds(&mut cs, 22 * MS, 40 * MS, &[]);
        assert!(cs[1].ask_resync(40 * MS));
        rounds(&mut cs, 42 * MS, 60 * MS, &[]);
        let resync = [(2, Class::Resync)];
        assert_eq!(cs[0].grant(60 * MS, &[]), resync, "3 reports none");
        cs[2].set_revision(2);
        rounds(&mut cs, 62 * MS, 80 * MS, &[]);
        assert_eq!(cs[0].grant(80 * MS, &[]), [], "the engines roll");
        cs[0].set_revision(2);
        cs[1].set_revision(2);
        rounds(&mut cs, 82 * MS, 100 * MS, &[]);
        assert_eq!(cs[0].grant(100 * MS, &[]), resync, "the roll is done");
        let mut w = Contact::new(3, Role::Witness, T);
        w.set_config(config(&[&[1, 2, 3]]), &[]);
        w.set_revision(3);
        cs[2] = w;
        rounds(&mut cs, 102 * MS, 120 * MS, &[]);
        assert_eq!(
            cs[0].grant(120 * MS, &[]),
            resync,
            "the witness is left out"
        );
    }

    // 1 and 2 are withdrawn while 3, whose input differs, still commits,
    // as when 3 diverged and the others fell behind. Each compares its
    // unit with 3's alone and finds it different: one peer is no majority
    // of three engines, so neither diverges, resumes or asks a resync, and
    // the divergence does not cascade into the engines that are right.
    #[test]
    fn two_withdrawn_engines_never_resync_on_a_lone_committer_that_differs() {
        let mut cs = mesh(3);
        let versions = crate::report::Versions::default();
        for c in cs.iter_mut() {
            c.set_identity([0; 32], versions, [0; 32]);
            c.set_built(true, false);
            c.set_processed(Some(MS), None);
        }
        cs[0].withdraw(0);
        cs[1].withdraw(0);
        cs[2].set_status(&TICK, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
        cs[2].record_unit(unit(TICK.index, 6));
        for c in &mut cs[..2] {
            c.await_unit(&TICK, Unit::at(TICK.index, TICK.start));
        }
        round(&mut cs, 0, &[]);
        for c in &mut cs[..2] {
            c.record_unit(unit(TICK.index, 5));
        }
        rounds(&mut cs, 2 * MS, 20 * MS, &[]);
        for c in &mut cs[..2] {
            assert!(!c.diverged());
            assert_eq!(c.withdrawn(), Some(0));
            assert!(!c.ask_resync(20 * MS));
        }
    }

    // In a set of two engines the one committing peer outvotes a resuming
    // engine only as the baseline in force and once a committed verdict
    // agreed with it: a fresh or rebuilt baseline leaves it withdrawn.
    #[test]
    fn a_two_engine_mismatch_diverges_only_against_a_verified_baseline() {
        for (verified, diverged) in [(false, false), (true, true)] {
            let mut cs = mesh(2);
            trust(&mut cs[0], 2);
            if !verified {
                cs[0].verified.clear();
            }
            cs[1].set_built(true, false);
            cs[0].withdraw(0);
            cs[1].set_status(&TICK, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
            cs[1].record_unit(unit(TICK.index, 5));
            cs[0].await_unit(&TICK, Unit::at(TICK.index, TICK.start));
            round(&mut cs, 0, &[]);
            cs[0].record_unit(unit(TICK.index, 6));
            assert_eq!(cs[0].diverged(), diverged, "{verified}");
            assert_eq!(cs[0].withdrawn(), Some(0), "{verified}");
            let compared = cs[0].unit_resume(&TICK, Unit::at(TICK.index, TICK.start));
            let expect = match diverged {
                true => crate::verify::Resume::Diverged,
                false => crate::verify::Resume::Wait,
            };
            assert_eq!(compared, expect, "{verified}");
        }
    }

    #[test]
    fn a_naming_with_no_baseline_leaves_the_set_unnamed() {
        let mut c = Contact::new(1, Role::Engine, T);
        assert!(!c.unnamed(0), "nothing named yet");
        let none = crate::baseline::Named::default();
        let _ = c.baselines.push(Order::new(0, &none, false));
        assert!(c.unnamed(0) && c.baseline(0).is_none());
        let one = crate::baseline::Named {
            order: vec![2],
            ..none
        };
        let _ = c.baselines.push(Order::new(5, &one, false));
        assert!(!c.unnamed(5));
    }

    // An engine that reports its state unbuilt, as while it rebuilds, or
    // diverged is verified again only by a later verdict.
    #[test]
    fn an_unbuilt_or_diverged_report_clears_verified() {
        for diverge in [false, true] {
            let mut cs = mesh(2);
            cs[1].set_built(true, false);
            let _ = cs[0].verified.push(2);
            round(&mut cs, 0, &[]);
            assert!(cs[0].verified(2));
            match diverge {
                true => cs[1].diverge(),
                false => cs[1].set_built(false, false),
            }
            round(&mut cs, 2 * MS, &[]);
            assert!(!cs[0].verified(2), "{diverge}");
        }
    }

    // A diverged engine with no donor committing on its key rebuilds in
    // place: built, withdrawn from tick 0 and no longer diverged, so a
    // naming may pick it. Beside a donor it rebuilds nothing, an unbuilt
    // one joins as it does, and one that departs leaves.
    #[test]
    fn a_diverged_engine_without_a_donor_rebuilds_in_place() {
        let mut cs = mesh(3);
        let versions = crate::report::Versions::default();
        for c in cs.iter_mut() {
            c.set_identity([0; 32], versions, [0; 32]);
            c.set_built(true, false);
            c.set_processed(Some(MS), None);
        }
        cs[0].diverge();
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert!(!cs[0].rebuild(20 * MS), "beside a donor");
        cs[1].diverge();
        cs[2].diverge();
        cs[0].set_built(false, false);
        rounds(&mut cs, 22 * MS, 40 * MS, &[]);
        assert!(!cs[0].rebuild(40 * MS), "unbuilt");
        cs[0].set_built(true, false);
        assert!(cs[0].rebuild(40 * MS));
        assert!(!cs[0].diverged() && cs[0].withdrawn() == Some(0));
        assert!(!cs[0].rebuild(40 * MS), "once");
        cs[1].depart(Some(Class::Resync), true);
        assert!(!cs[1].rebuild(40 * MS), "it leaves");
        assert!(cs[2].rebuild(40 * MS));
    }

    // A voter turns ready only in contact with a majority of the booked
    // voters. Slot 0 in a group of one is in majority contact of that
    // configuration and short of the booking's, at three voters (N = 3 or
    // 2 + W) and at five; a second voter heard makes two of three, and
    // five need three.
    #[test]
    fn a_lone_first_voter_is_short_of_a_booked_majority() {
        for booked in [3, 5] {
            for heard in 1..=booked {
                let mut cs = mesh(booked);
                cs.iter_mut().for_each(|c| c.set_booked(booked as usize));
                if heard == 1 {
                    cs[0].set_config(config(&[&[1]]), &[]);
                }
                rounds(&mut cs[..heard as usize], 0, 20 * MS, &[]);
                (2..=booked).for_each(|id| cs[0].name(id, &(id - 1).to_string()));
                if heard == 1 {
                    assert!(cs[0].majority_contact(20 * MS));
                }
                assert_eq!(
                    cs[0].booked_majority(20 * MS),
                    2 * heard > booked,
                    "{heard} of {booked} heard"
                );
            }
        }
    }

    // Reports can arrive before admission. Only promotion changes
    // whether those same reports count toward initial readiness.
    #[test]
    fn a_group_of_one_is_not_ready_on_the_learners_it_hears() {
        let mut cs = mesh(3);
        cs.iter_mut().for_each(|c| c.set_booked(3));
        cs[0].set_booking(&[2, 3]);
        cs[0].set_config(config(&[&[1]]), &[]);
        rounds(&mut cs, 0, 20 * MS, &[]);
        (2..=3).for_each(|id| cs[0].name(id, &(id - 1).to_string()));
        assert!(cs[0].majority_contact(20 * MS) && cs[0].in_contact(3, 20 * MS));
        assert!(!cs[0].booked_majority(20 * MS), "before admission");
        cs[0].set_config(config(&[&[1]]), &[2, 3]);
        assert!(!cs[0].booked_majority(20 * MS), "before promotion");
        cs[0].set_config(config(&[&[1, 2, 3]]), &[]);
        assert!(cs[0].booked_majority(20 * MS));
    }

    // Two incarnations of one slot, both heard within w during a swap,
    // count as that slot once: of five booked voters, slot 0 hearing slot 1
    // before and after its restart is two, short of a majority, and a
    // third slot heard makes it.
    #[test]
    fn a_slot_heard_in_two_incarnations_counts_once() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.set_booked(5);
        c.set_config(config(&[&[1, 2, 3, 4, 5], &[1, 12, 3, 4, 5]]), &[]);
        c.fold(&report(2, 1, &[], None), MS, MS);
        c.fold(&report(12, 1, &[], None), 2 * MS, 2 * MS);
        c.name(12, "1");
        c.name(2, "1");
        assert!(c.in_contact(2, 2 * MS) && c.in_contact(12, 2 * MS));
        assert!(!c.booked_majority(2 * MS), "slot 1 twice");
        c.fold(&report(3, 1, &[], None), 3 * MS, 3 * MS);
        c.name(3, "2");
        assert!(c.booked_majority(3 * MS));
    }

    // Each peer's slot is the one its own `Hello` names: the old
    // incarnation of slot 1 accepted after the new one leaves the new one
    // counted once the old one falls silent.
    #[test]
    fn a_new_incarnation_counts_after_the_old_one_is_accepted_again() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.set_booked(5);
        c.set_config(config(&[&[1, 2, 3, 4, 5], &[1, 12, 3, 4, 5]]), &[]);
        c.fold(&report(12, 1, &[], None), MS, MS);
        c.name(12, "1");
        c.fold(&report(2, 1, &[], None), MS, MS);
        c.name(2, "1");
        let later = 2 * MS + T.w;
        c.fold(&report(12, 2, &[], None), later, later);
        c.fold(&report(3, 1, &[], None), later, later);
        c.name(3, "2");
        assert!(!c.in_contact(2, later) && c.in_contact(12, later));
        assert!(c.booked_majority(later), "slots 0, 1 and 2 of five");
    }

    // A core comes from a built engine of the joiner's key and config
    // hash, heard and not diverged; a committing one before a withdrawn
    // one of a lower id.
    #[test]
    fn the_donor_is_a_built_engine_of_the_joiners_key_committing_first() {
        let mut cs = mesh(7);
        cs[5] = Contact::new(6, Role::Witness, T);
        cs[5].set_config(config(&[&[1, 2, 3, 4, 5, 6, 7]]), &[]);
        for c in cs.iter_mut() {
            c.set_identity([1; 32], Default::default(), [7; 32]);
            c.set_built(true, false);
            c.set_processed(Some(MS), None);
        }
        cs[0].set_built(false, false);
        cs[1].withdraw(0);
        cs[2].set_identity([2; 32], Default::default(), [7; 32]);
        cs[3].diverge();
        cs[6].set_identity([1; 32], Default::default(), [8; 32]);
        rounds(&mut cs, 0, 10 * MS, &[]);
        assert_eq!(cs[0].donor(10 * MS), Some(5));
        // A witness and an engine of another config hash give none.
        cs[4].set_built(false, false);
        cs[1].set_built(false, false);
        rounds(&mut cs, 12 * MS, 14 * MS, &[]);
        assert_eq!(cs[0].donor(14 * MS), None);
        cs[1].set_built(true, false);
        rounds(&mut cs, 16 * MS, 20 * MS, &[]);
        assert_eq!(cs[0].donor(20 * MS), Some(2), "withdrawn, still built");
        let silent = 20 * MS + T.silence() + PERIOD;
        rounds(&mut cs, 22 * MS, silent, &[(1, 2)]);
        assert_eq!(cs[0].donor(silent), None);
        assert_eq!(
            cs[1].donor(silent),
            None,
            "no other built engine of its key"
        );
    }

    // Tick 0 of a 50p output with M = 10 ms: ends at 20 ms, due at 30 ms.
    const END: u64 = 20 * MS;
    const DUE: u64 = 30 * MS;

    #[test]
    fn a_follower_cut_off_is_fenced_and_the_rest_keep_passing() {
        let mut cs = mesh(3);
        rounds(&mut cs, 0, DUE, &[(3, 1), (3, 2)]);
        let passed: std::vec::Vec<_> = cs.iter().map(|c| c.passed(0, END, DUE, DUE)).collect();
        assert_eq!(passed, [true, true, false]);
    }

    #[test]
    fn only_echoes_of_reports_sent_at_or_after_end_minus_w_count() {
        let mut cs = mesh(3);
        // Every link cut from just before end - w: the last echoes are of
        // reports sent before it.
        let all = [(1, 2), (1, 3), (2, 3)];
        rounds(&mut cs, 0, END - T.w - PERIOD, &[]);
        rounds(&mut cs, END - T.w, DUE, &all);
        assert!(cs.iter().all(|c| !c.passed(0, END, DUE, DUE)));
        // A tick that ends one period earlier passed on the same echoes.
        let end = END - 2 * PERIOD;
        assert!(cs.iter().all(|c| c.passed(0, end, DUE, DUE)));
    }

    #[test]
    fn an_echo_from_a_voter_that_held_this_one_silent_after_due_minus_g_does_not_count() {
        let mut cs = mesh(3);
        rounds(&mut cs, 0, 10 * MS, &[]);
        // 3 is cut off for longer than w + D, so 1 and 2 hold it silent,
        // then heals before the tick ends.
        let away = [(3, 1), (3, 2)];
        rounds(&mut cs, 12 * MS, 12 * MS + T.silence() + PERIOD, &away);
        let back = 12 * MS + T.silence() + 2 * PERIOD;
        rounds(&mut cs, back, back + 10 * MS, &[]);
        let end = back;
        // Silence ended at `back`: a tick due within g after it is not
        // passed on 3, one due later is.
        assert!(!cs[2].passed(0, end, back + T.g, back + 10 * MS));
        assert!(cs[2].passed(0, end, back + T.g + 1, back + 10 * MS));
        assert!(cs[0].passed(0, end, back + T.g, back + 10 * MS));
    }

    #[test]
    fn a_configuration_named_by_a_voter_heard_is_counted_too() {
        // 1 has not stored the joint configuration that adds 4 and 5; 2 has.
        let mut cs = mesh(3);
        let joint = config(&[&[1, 2, 3], &[1, 2, 3, 4, 5]]);
        cs[1].set_config(joint.clone(), &[]);
        rounds(&mut cs, 0, DUE, &[]);
        // No echo from 4 or 5: {1, 2, 3} of five is a majority, but 1
        // counts the new set only through 2's report.
        assert!(cs[0].passed(0, END, DUE, DUE));
        let mut cs4 = mesh(3);
        cs4[1].set_config(joint, &[]);
        rounds(&mut cs4, 0, DUE, &[(1, 3)]);
        // Echoes from {1, 2} only: a majority of {1, 2, 3}, not of the
        // five.
        assert!(!cs4[0].passed(0, END, DUE, DUE));
    }

    #[test]
    fn a_configuration_named_only_by_a_silent_voter_does_not_constrain() {
        let mut cs = mesh(3);
        cs[2].set_config(config(&[&[1, 2, 3], &[3, 4, 5]]), &[]);
        rounds(&mut cs, 0, 2 * PERIOD, &[]);
        rounds(&mut cs, 3 * PERIOD, DUE + T.silence(), &[(3, 1), (3, 2)]);
        let now = DUE + T.silence();
        assert!(cs[0].silent(3, now));
        let end = now - 2 * PERIOD;
        assert!(cs[0].passed(0, end, now, now));
    }

    // Every report carries what the restart rules read of its sender.
    #[test]
    fn a_report_carries_its_senders_standing() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.set_config(config(&[&[1, 2, 3]]), &[]);
        let standing = Standing {
            incarnation_seq: 7,
            group_epoch: Some(9),
            vote: None,
            held: true,
            leads: true,
            leader: true,
        };
        c.set_standing(standing);
        let mut sent = Vec::new();
        c.period(0, |_, r| sent.push(r.standing));
        assert_eq!(sent, [standing; 2]);
    }

    // A report tells its addressee whether the sender's newest
    // configuration names the addressee's incarnation, voter or learner.
    #[test]
    fn a_report_says_how_the_senders_configuration_names_its_addressee() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.set_config(config(&[&[1, 2]]), &[3]);
        c.set_booking(&[4]);
        c.set_names([(2, Names::This), (3, Names::Another)]);
        let mut sent = Vec::new();
        c.period(0, |to, r| sent.push((to, r.names)));
        sent.sort_by_key(|s| s.0);
        let named = [(2, Names::This), (3, Names::Another), (4, Names::Unnamed)];
        assert_eq!(sent, named);
    }

    #[test]
    fn a_voter_outside_every_configuration_stops_reporting() {
        let mut c = Contact::new(4, Role::Engine, T);
        c.set_config(config(&[&[1, 2, 3]]), &[]);
        let mut sent = 0;
        c.period(0, |_, _| sent += 1);
        assert_eq!(sent, 0);
        // A learner reports.
        c.set_config(config(&[&[1, 2, 3]]), &[4]);
        c.period(PERIOD, |_, _| sent += 1);
        assert_eq!(sent, 3);
    }

    // Every configuration change that replaces a member frees its slot:
    // without that, the slots run out after as many replacements as a
    // report relays and the newest member is never heard.
    #[test]
    fn a_replaced_member_leaves_its_slot_to_the_replacement() {
        let mut c = Contact::new(1, Role::Engine, T);
        for round in 0..2 * crate::report::HEARD as u64 {
            let (two, three) = (2 + 2 * round, 3 + 2 * round);
            c.set_config(config(&[&[1, two, three]]), &[]);
            for (seq, from) in [(1, two), (2, three)] {
                c.fold(&report(from, seq, &[], None), MS, MS);
                assert!(c.heard(from).is_some(), "member {from} heard");
            }
        }
        assert_eq!(c.peers.len(), 2);
    }

    #[test]
    fn a_voter_restarted_on_its_store_is_heard_at_once() {
        let mut cs = mesh(3);
        rounds(&mut cs, 0, 100 * MS, &[]);
        // 3 restarts 50 ms later: the same id, a new core.
        let back = 150 * MS;
        cs[2] = Contact::new(3, Role::Engine, T);
        cs[2].set_config(config(&[&[1, 2, 3]]), &[]);
        // With 1 and 2 cut apart, each needs 3 for a majority.
        round(&mut cs, back, &[(1, 2)]);
        assert!(!cs[0].silent(3, back), "its first report counts");
        round(&mut cs, back + PERIOD, &[(1, 2)]);
        let end = back + 2 * PERIOD;
        let due = end + 10 * MS;
        assert!(cs[2].passed(0, end, due, back + PERIOD));
        assert!(cs[0].passed(0, end, due, back + PERIOD));
        // An echo of a report of the earlier process is no round trip.
        let mut stats = Stats::default();
        cs[2].stats(&mut stats);
        let longest = |h: &Histogram| h.quantile(1_000_000);
        assert!(stats.rtt.iter().all(|(_, _, h)| longest(h) < Some(MS)));
    }

    // A leader adds an incarnation only once a quorum was heard after it
    // first heard it: after a minority loss the rest keep reporting and
    // pass at once; after a majority loss only the leader is heard since.
    #[test]
    fn a_quorum_heard_after_an_instant_outlived_it() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.set_config(config(&[&[1, 2, 3]]), &[]);
        c.fold(&report(2, 1, &[], None), 10 * MS, 10 * MS);
        assert!(!c.heard_after(20 * MS), "a majority lost before 20");
        c.fold(&report(3, 1, &[], None), 30 * MS, 30 * MS);
        assert!(c.heard_after(20 * MS), "a majority heard since 20");
        assert!(!c.heard_after(30 * MS), "only the leader heard since 30");
    }

    /// A report from `from` that lists `listed` and knows `committed`.
    fn report(
        from: NodeId,
        seq: u64,
        listed: &[(LogId<NodeId>, u64)],
        committed: Option<LogId<NodeId>>,
    ) -> Report {
        let mut r = Report {
            from,
            seq,
            committed,
            ..Report::default()
        };
        for &(log_id, apply_ns) in listed {
            r.listed.push(Listed { log_id, apply_ns }).unwrap();
        }
        r
    }

    fn held(c: &Contact, log_id: LogId<NodeId>) -> Option<Held> {
        c.known()
            .iter()
            .find(|k| k.log_id == log_id)
            .map(|k| k.held)
    }

    // An entry at 100 ms has its apply deadline at 100 - w - 2g = 80 ms.
    const A: u64 = 100 * MS;
    const DEADLINE: u64 = A - 20 * MS;

    #[test]
    fn a_commit_known_before_the_deadline_holds_the_entry_in_time() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.stored(id(1, 5), A, None, 10 * MS);
        assert_eq!(held(&c, id(1, 5)), Some(Held::Awaited));
        c.committed(id(1, 5), A, None, DEADLINE - 1);
        assert_eq!(held(&c, id(1, 5)), Some(Held::InTime));
        assert!(!c.unresolved_through(A, DEADLINE));
    }

    // An entry that builds the lane is held in time only where the lane
    // is built by its deadline, so that the leader decides one no engine
    // built on in time.
    #[test]
    fn a_building_entry_is_in_time_only_with_the_lane_built_by_its_deadline() {
        for built in [false, true] {
            let mut c = Contact::new(1, Role::Engine, T);
            c.stored(id(1, 5), A, None, 10 * MS);
            c.committed(id(1, 5), A, None, 20 * MS);
            c.set_building(vec![5], 20 * MS);
            assert_eq!(held(&c, id(1, 5)), Some(Held::InTime));
            if built {
                c.set_building(Vec::new(), DEADLINE - 1);
            }
            c.period(DEADLINE, |_, _| {});
            let held = held(&c, id(1, 5));
            assert_eq!(
                held,
                Some(if built {
                    Held::InTime
                } else {
                    Held::Unresolved
                })
            );
            assert_eq!(c.unresolved_here().count(), usize::from(!built));
        }
        // Told after its deadline passed, the entry is held unresolved at
        // once.
        let mut c = Contact::new(1, Role::Engine, T);
        c.committed(id(1, 5), A, None, 20 * MS);
        c.set_building(vec![5], DEADLINE);
        assert_eq!(held(&c, id(1, 5)), Some(Held::Unresolved));
    }

    #[test]
    fn a_commit_known_at_the_deadline_leaves_the_entry_unresolved() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.stored(id(1, 5), A, None, 10 * MS);
        c.committed(id(1, 5), A, None, DEADLINE);
        assert_eq!(held(&c, id(1, 5)), Some(Held::Unresolved));
        assert!(c.unresolved_through(A, DEADLINE));
        assert!(!c.unresolved_through(A - 1, DEADLINE));
        // Its reducer holds the entry; one held in time it applies.
        c.committed(id(1, 6), A, None, DEADLINE - 1);
        assert_eq!(c.unresolved_here().collect::<Vec<_>>(), [5]);
    }

    #[test]
    fn an_entry_first_learned_after_its_deadline_is_unresolved_with_its_commit() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.fold(
            &report(2, 1, &[(id(1, 5), A)], Some(id(1, 5))),
            DEADLINE + 1,
            DEADLINE + 1,
        );
        assert_eq!(held(&c, id(1, 5)), Some(Held::Unresolved));
    }

    #[test]
    fn a_report_folded_after_it_arrived_is_judged_at_its_arrival() {
        let mut c = Contact::new(1, Role::Engine, T);
        let listing = report(2, 1, &[(id(1, 5), A)], Some(id(1, 5)));
        c.fold(&listing, DEADLINE, DEADLINE - 1);
        assert_eq!(held(&c, id(1, 5)), Some(Held::Unresolved));
    }

    #[test]
    fn a_commit_learned_only_from_the_other_follower_counts_by_the_deadline() {
        // The leader never reaches 1; 2 lists the entry and knows it
        // committed.
        let mut early = Contact::new(1, Role::Engine, T);
        let listing = report(2, 1, &[(id(1, 5), A)], Some(id(1, 6)));
        early.fold(&listing, DEADLINE - 1, DEADLINE - 1);
        assert_eq!(held(&early, id(1, 5)), Some(Held::InTime));

        // Listed in time, its commit learned from 2 only after the deadline.
        let mut late = Contact::new(1, Role::Engine, T);
        late.fold(
            &report(2, 1, &[(id(1, 5), A)], Some(id(1, 4))),
            10 * MS,
            10 * MS,
        );
        assert_eq!(held(&late, id(1, 5)), Some(Held::Awaited));
        late.fold(
            &report(2, 2, &[(id(1, 5), A)], Some(id(1, 5))),
            DEADLINE,
            DEADLINE,
        );
        assert_eq!(held(&late, id(1, 5)), Some(Held::Unresolved));
    }

    #[test]
    fn the_committed_entry_at_an_index_drops_the_others() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.stored(id(1, 5), A, None, 10 * MS);
        c.fold(
            &report(2, 1, &[(id(2, 5), A + MS)], Some(id(2, 5))),
            20 * MS,
            20 * MS,
        );
        assert_eq!(held(&c, id(1, 5)), None, "overwritten, never committed");
        assert_eq!(held(&c, id(2, 5)), Some(Held::InTime));
        // A commit with no apply point drops them too.
        c.fold(&report(2, 2, &[(id(2, 6), A)], None), 21 * MS, 21 * MS);
        c.note_commit(id(3, 6));
        assert_eq!(held(&c, id(2, 6)), None);
    }

    // The old leader 1 stored X at index 5 on itself and on 2, and lost
    // it. A new leader's entries overwrite X on 1 from index 5, and 1's
    // commit index passes 5 in one step; 2, cut off from the new leader,
    // still stores X with a commit index below 5.
    #[test]
    fn an_entry_the_log_overwrote_is_never_listed_with_a_later_commit() {
        let mut cs = mesh(2);
        // Its apply deadline is at 30 ms.
        let x = id(1, 5);
        for c in &mut cs {
            c.note_commit(id(1, 4));
            c.stored(x, 50 * MS, None, 10 * MS);
        }
        round(&mut cs, 10 * MS, &[]);
        assert_eq!(held(&cs[1], x), Some(Held::Awaited));
        cs[0].truncated(5);
        cs[0].note_commit(id(2, 6));
        rounds(&mut cs, 12 * MS, 20 * MS, &[]);
        assert_eq!(held(&cs[1], x), Some(Held::Awaited), "not committed");
        // 2 still lists x under its stale view of 1's commit index; 1
        // does not learn it again.
        assert_eq!(held(&cs[0], x), None);
    }

    fn stored_entry(
        log_id: LogId<NodeId>,
        floor_ns: u64,
        apply_at: u64,
    ) -> openraft::Entry<crate::TypeConfig> {
        use crate::entry::{Body, CommandId, Envelope, Late, Principal, Receipt, Stamp, When};
        let envelope = Envelope {
            id: CommandId([0; 16]),
            idem: None,
            principal: Principal::default(),
            name: "cut".into(),
            digest: [0; 32],
            args: vec![],
            requested: When::Immediate,
            late: Late::Earliest,
            expires: None,
            preempt: false,
            received: Receipt { replica: 1, tai: 0 },
        };
        let stamp = Stamp {
            apply_at,
            floor: floor_ns,
            lead: 0,
            late_by: 0,
            term: 1,
        };
        let body = Body::Commands(vec![(envelope, stamp)]);
        let entry = crate::entry::Entry {
            e_ns: floor_ns,
            floor_ns,
            body,
        };
        openraft::Entry {
            log_id,
            payload: EntryPayload::Normal(entry.encode().unwrap()),
        }
    }

    // A fault Void carries its apply point A_v, so it is held from there
    // like any entry with one: a tick from A_v waits on its commit, and a
    // commit known too late leaves it unresolved. A verdict that lets the
    // command stand applies at commit.
    #[test]
    fn a_fault_void_is_held_from_its_apply_point() {
        use crate::decide::Stage;
        use crate::entry::{Body, Entry};
        let verdict = |index, void| {
            let entry = Entry {
                e_ns: 0,
                floor_ns: 0,
                body: Body::FaultVerdict {
                    slot: (MS, 2, 0),
                    void,
                },
            };
            openraft::Entry::<crate::TypeConfig> {
                log_id: id(1, index),
                payload: EntryPayload::Normal(entry.encode().unwrap()),
            }
        };
        let void = verdict(5, Some((Stage::Process, A)));
        let mut c = Contact::new(1, Role::Engine, T);
        c.follow(Change::Stored(&void), 10 * MS);
        c.follow(Change::Stored(&verdict(6, None)), 10 * MS);
        assert_eq!(held(&c, id(1, 5)), Some(Held::Awaited));
        assert_eq!(held(&c, id(1, 6)), None);
        c.follow(Change::Committed(&void), DEADLINE);
        assert!(c.unresolved_through(A, DEADLINE));
    }

    #[test]
    fn a_truncation_drops_the_overwritten_entry_before_its_replacement_is_held() {
        let mut c = Contact::new(1, Role::Engine, T);
        // Stored, never committed: its floor already counts.
        c.follow(Change::Stored(&stored_entry(id(1, 5), 7 * MS, A)), 10 * MS);
        assert_eq!(
            (held(&c, id(1, 5)), c.floor()),
            (Some(Held::Awaited), Some(7 * MS))
        );
        c.follow(Change::Truncated(5), 11 * MS);
        assert_eq!(held(&c, id(1, 5)), None);
        c.follow(Change::Stored(&stored_entry(id(2, 5), 3 * MS, A)), 12 * MS);
        assert_eq!(held(&c, id(2, 5)), Some(Held::Awaited));
        assert_eq!(c.floor(), Some(7 * MS), "the floor never falls");
    }

    #[test]
    fn an_entry_held_at_a_restart_raises_the_floor_and_awaits_nothing() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.follow(Change::Held(&stored_entry(id(1, 5), 9 * MS, A)), 10 * MS);
        assert_eq!((held(&c, id(1, 5)), c.floor()), (None, Some(9 * MS)));
    }

    // A voter restarted on its store lists what it stores above its
    // snapshot, so the storing majority's echo can carry it, and learns
    // each commit as the state machine applies it.
    #[test]
    fn a_stored_entry_is_listed_and_its_commit_followed() {
        let mut cs = mesh(2);
        let e = stored_entry(id(1, 5), 9 * MS, A);
        cs[0].follow(Change::Stored(&e), 10 * MS);
        let mut listed = None;
        // Listed once its apply point is within the cap and w of now.
        cs[0].period(30 * MS, |_, r| listed = Some(r.listed.clone()));
        assert_eq!(listed.unwrap()[0].log_id, id(1, 5));
        cs[0].follow(Change::Committed(&e), DEADLINE - 1);
        assert_eq!(held(&cs[0], id(1, 5)), Some(Held::InTime));
        let blank = openraft::Entry::<crate::TypeConfig> {
            log_id: id(1, 6),
            payload: EntryPayload::Blank,
        };
        cs[0].follow(Change::Committed(&blank), DEADLINE);
        let mut committed = None;
        cs[0].period(DEADLINE, |_, r| committed = r.committed);
        assert_eq!(committed, Some(id(1, 6)));
    }

    #[test]
    fn an_entry_applied_and_forgotten_is_not_learned_again() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.committed(id(1, 5), A, None, 10 * MS);
        c.forget_through(A, 11 * MS);
        c.fold(&report(2, 1, &[(id(1, 5), A)], None), 11 * MS, 11 * MS);
        assert_eq!(held(&c, id(1, 5)), None);
        // Above the commit index a listed entry is learned.
        c.fold(&report(2, 2, &[(id(1, 6), A)], None), 12 * MS, 12 * MS);
        assert_eq!(held(&c, id(1, 6)), Some(Held::Awaited));
    }

    #[test]
    fn an_entry_a_peer_could_not_list_holds_ticks_from_its_apply_point() {
        let mut c = mesh(2).remove(0);
        let mut r = report(2, 1, &[], None);
        r.unlisted_min = Some(A);
        c.fold(&r, 10 * MS, 10 * MS);
        assert!(c.unresolved_through(A, 11 * MS));
        assert!(!c.unresolved_through(A - 1, 11 * MS));
        // A later report that lists everything clears it.
        c.fold(&report(2, 2, &[], None), 12 * MS, 12 * MS);
        assert!(!c.unresolved_through(A, 13 * MS));
    }

    #[test]
    fn a_full_listing_names_the_lowest_apply_point_left_out() {
        let mut cs = mesh(2);
        for i in 1..=70 {
            cs[0].stored(id(1, i), i * MS, None, 0);
        }
        let mut seen = None;
        cs[0].period(MS, |_, r| seen = Some(r.clone()));
        let r = seen.unwrap();
        assert_eq!(r.listed.len(), 64);
        assert_eq!(r.listed[0].apply_ns, MS);
        assert_eq!(r.unlisted_min, Some(65 * MS));
    }

    #[test]
    fn the_stamping_floor_only_grows() {
        let mut cs = mesh(2);
        cs[1].raise_floor(50 * MS);
        round(&mut cs, 0, &[]);
        assert_eq!(cs[0].floor(), Some(50 * MS));
        cs[0].raise_floor(40 * MS);
        cs[1].raise_floor(30 * MS);
        round(&mut cs, PERIOD, &[]);
        assert_eq!(cs[0].floor(), Some(50 * MS));
    }

    #[test]
    fn each_entry_reports_its_slack_once_when_its_commit_is_known() {
        let mut c = mesh(2).remove(0);
        c.stored(id(1, 5), A, None, 10 * MS);
        c.committed(id(1, 5), A, None, DEADLINE - 3 * MS);
        // Late: learned committed 2 ms past its deadline.
        c.fold(
            &report(2, 1, &[(id(1, 6), A)], Some(id(1, 6))),
            DEADLINE + 2 * MS,
            DEADLINE + 2 * MS,
        );
        c.fold(
            &report(2, 2, &[(id(1, 6), A)], Some(id(1, 6))),
            DEADLINE + 3 * MS,
            DEADLINE + 3 * MS,
        );
        let mut sent = None;
        c.period(DEADLINE + 4 * MS, |_, r| sent = Some(r.slack.clone()));
        let slack: std::vec::Vec<_> = sent
            .unwrap()
            .iter()
            .map(|s| (s.log_index, s.slack_ns))
            .collect();
        assert_eq!(slack, [(5, 3 * MS as i64), (6, -2 * MS as i64)]);
    }

    #[test]
    fn a_slack_record_that_finds_the_queue_full_is_counted() {
        let mut c = mesh(2).remove(0);
        for i in 0..=SLACK as u64 {
            c.committed(id(1, 5 + i), A, None, DEADLINE - 3 * MS);
        }
        assert_eq!(c.slack_dropped(), 1);
        let mut sent = 0;
        c.period(DEADLINE, |_, r| sent = r.slack.len());
        assert_eq!(sent, SLACK);
    }

    #[test]
    fn e_is_the_most_advanced_counted_processed_end_aged_on_the_own_clock() {
        let mut cs = mesh(3);
        cs[0].set_processed(Some(100 * MS), Some(MS));
        cs[1].set_processed(Some(104 * MS), Some(30 * MS));
        cs[2].set_processed(Some(90 * MS), None);
        // Two rounds measure the clocks, the third reports them verified.
        for _ in 0..3 {
            round(&mut cs, 0, &[]);
        }
        assert_eq!(cs[0].estimate(3 * MS), Some(107 * MS));
        assert_eq!(cs[0].build_lead(3 * MS), 30 * MS);
        // 2 silent: no longer counted.
        assert_eq!(cs[0].estimate(T.silence()), Some(100 * MS));
        assert_eq!(cs[0].build_lead(T.silence()), MS);
    }

    #[test]
    fn a_raise_takes_effect_at_its_apply_point_once_held_in_time() {
        let raised = Timing { w: 12 * MS, ..T };
        let mut c = Contact::new(1, Role::Engine, T);
        c.stored(id(1, 7), A, Some(raised), MS);
        // Before its commit is known, an entry after it is judged under the
        // old guard.
        c.stored(id(1, 8), A + 10 * MS, None, MS);
        assert_eq!(c.timing(A).w, T.w);
        c.committed(id(1, 7), A, Some(raised), 2 * MS);
        assert_eq!(c.timing(A - 1).w, T.w);
        assert_eq!(c.timing(A).w, raised.w);
        // Entry 8's deadline moved from 90 to 86 ms; an entry at A logged
        // before the raise keeps the old one.
        c.stored(id(1, 6), A, None, 2 * MS);
        c.committed(id(1, 6), A, None, 79 * MS);
        assert_eq!(held(&c, id(1, 6)), Some(Held::InTime));
        c.committed(id(1, 8), A + 10 * MS, None, 87 * MS);
        assert_eq!(held(&c, id(1, 8)), Some(Held::Unresolved));
    }

    // A change of w at A, 100 ms, between 8 and 12 ms with g 6 ms: its
    // deadlines are 80 ms under 8 and 76 ms under 12. Either way it moves,
    // a commit known by 76 ms holds it in time and one known at 76 ms
    // leaves it unresolved, so it never takes effect there.
    #[test]
    fn a_change_of_timing_is_held_by_the_earlier_of_its_deadlines() {
        let wide = Timing { w: 12 * MS, ..T };
        for (from, to) in [(T, wide), (wide, T)] {
            for (at, held_as, w) in [
                (76 * MS - 1, Held::InTime, to.w),
                (76 * MS, Held::Unresolved, from.w),
            ] {
                let mut c = Contact::new(1, Role::Engine, from);
                c.stored(id(1, 7), A, Some(to), MS);
                c.committed(id(1, 7), A, Some(to), at);
                assert_eq!(held(&c, id(1, 7)), Some(held_as), "{from:?} {at}");
                assert_eq!(c.timing(A).w, w, "{from:?} {at}");
            }
        }
    }

    // A change's commit learned from a peer's listing before this voter
    // stores it is judged without the change; once stored, a commit known
    // between its two deadlines, 77 ms, is late and the change not taken.
    #[test]
    fn a_change_listed_before_it_is_stored_is_judged_again_by_the_earlier_deadline() {
        let raised = Timing { w: 12 * MS, ..T };
        let mut c = Contact::new(1, Role::Engine, T);
        let listing = report(2, 1, &[(id(1, 7), A)], Some(id(1, 7)));
        c.fold(&listing, 77 * MS, 77 * MS);
        assert_eq!(held(&c, id(1, 7)), Some(Held::InTime));
        c.stored(id(1, 7), A, Some(raised), 78 * MS);
        assert_eq!(held(&c, id(1, 7)), Some(Held::Unresolved));
        assert_eq!(c.timing(A).w, T.w);
    }

    // The leader stamps with the largest values in force at any apply
    // point from E on: a change stored and not committed counts from E up
    // to its apply point, one in force before E does not.
    #[test]
    fn the_largest_timing_from_e_counts_every_change_ahead_committed_or_not() {
        let low = Timing { m: 0, ..T };
        let high = Timing { m: 40 * MS, ..T };
        let mut c = Contact::new(1, Role::Engine, high);
        c.stored(id(1, 7), A, Some(low), MS);
        assert_eq!(c.largest_from(A - 1).m, high.m, "a lowering ahead");
        c.committed(id(1, 7), A, Some(low), 2 * MS);
        assert_eq!(c.largest_from(A - 1).m, high.m, "in force at E");
        assert_eq!(c.largest_from(A).m, low.m, "E at the lowering");
        c.stored(id(1, 8), 2 * A, Some(high), 3 * MS);
        assert_eq!(c.largest_from(A).m, high.m, "a raise not committed");
        assert_eq!(
            c.largest_from(2 * A - 1).lead_min(),
            crate::observe::COMMIT_NS + high.m + high.guard()
        );
    }

    // The least lead covers the leader's commit, 4 ms, never the
    // function's compute time: a function declaring 500 us still gets
    // c + M + w + 2g.
    #[test]
    fn the_least_lead_is_the_commit_time_not_the_compute_time() {
        let t = Timing { m: MS, ..T };
        assert_eq!(t.lead_min(), 25 * MS);
    }

    #[test]
    fn a_voter_heard_only_through_another_is_relayed_one_hop() {
        let mut cs = mesh(3);
        cs[2].set_ready(true);
        rounds(&mut cs, 0, 4 * PERIOD, &[(1, 3)]);
        let (at, own) = cs[0].heard(3).expect("relayed by 2");
        assert!(own.ready && at > 0);
        // 2 relays what it heard from 3 directly, never a relay of its own.
        let mut relayed = None;
        cs[1].period(5 * PERIOD, |to, r| {
            if to == 3 {
                relayed = Some(
                    r.heard
                        .iter()
                        .map(|h| h.voter)
                        .collect::<std::vec::Vec<_>>(),
                );
            }
        });
        assert_eq!(relayed.unwrap(), [1, 3]);
    }

    /// Rounds in which voter i's clock reads true time plus `offsets[i]`
    /// and every report takes `delay`.
    fn skewed(cs: &mut [Contact], offsets: &[i64], from: u64, to: u64, delay: u64) {
        let local = |i: usize, t: u64| t.checked_add_signed(offsets[i]).unwrap();
        for t in (from..to).step_by(PERIOD as usize) {
            let mut sent = std::vec::Vec::new();
            for (i, c) in cs.iter_mut().enumerate() {
                c.period(local(i, t), |to, r| sent.push((to as usize - 1, r.clone())));
            }
            for (to, r) in sent {
                let at = local(to, t + delay);
                cs[to].fold(&r, at, at);
            }
        }
    }

    const START: u64 = 1_000 * MS;

    // g is 6 ms: 0 and 4 ms are within it, 0 and 8 ms are not, so the
    // middle voter is within g of all and each outer one of a majority.
    // At 7 ms and -7 ms, 0 is within g of nobody and 7 of nobody.
    #[test]
    fn a_clock_within_g_of_a_majority_is_verified() {
        let mut cs = mesh(3);
        let offsets = [0, 4 * MS as i64, 8 * MS as i64];
        skewed(&mut cs, &offsets, START, START + 10 * PERIOD, 100_000);
        let at = |i: usize| START + 10 * PERIOD + offsets[i] as u64;
        assert!((0..3).all(|i| cs[i].clock_verified(at(i))));
        let (offset, delay) = cs[0].clock_offset(3).unwrap();
        assert_eq!((offset, delay), (8 * MS as i64, 100_000));

        let mut cs = mesh(3);
        let offsets = [0, 7 * MS as i64, -7 * MS as i64];
        skewed(&mut cs, &offsets, START, START + 10 * PERIOD, 100_000);
        let at = |i: usize| {
            (START + 10 * PERIOD)
                .checked_add_signed(offsets[i])
                .unwrap()
        };
        assert!((0..3).all(|i| !cs[i].clock_verified(at(i))));
    }

    // Within g by its estimate, but not once the exchange's one-way delay
    // is added: 5.5 ms plus 0.6 ms is past 6 ms.
    #[test]
    fn the_one_way_delay_counts_against_the_guard() {
        let mut cs = mesh(2);
        let offsets = [0, 5_500_000];
        skewed(&mut cs, &offsets, START, START + 10 * PERIOD, 600_000);
        assert!(!cs[0].clock_verified(START + 10 * PERIOD));
        let mut cs = mesh(2);
        skewed(&mut cs, &offsets, START, START + 10 * PERIOD, 400_000);
        assert!(cs[0].clock_verified(START + 10 * PERIOD));
    }

    // A step drops every exchange on both sides: the stepped voter is
    // unverified until fresh exchanges place it again, and so is a peer
    // that needs it for its majority.
    #[test]
    fn a_clock_step_drops_the_exchanges_on_every_side() {
        let mut cs = mesh(2);
        let end = START + 10 * PERIOD;
        skewed(&mut cs, &[0, 0], START, end, 100_000);
        assert!(cs[0].clock_verified(end) && cs[1].clock_verified(end));
        cs[1].clock_step(end);
        assert!(!cs[1].clock_verified(end));
        assert!(cs[1].clock_offset(1).is_none());
        skewed(&mut cs, &[0, 0], end, end + PERIOD, 100_000);
        assert!(cs[0].clock_offset(2).is_none(), "the peer dropped them");
        skewed(&mut cs, &[0, 0], end + PERIOD, end + 4 * PERIOD, 100_000);
        assert!(cs[0].clock_verified(end + 4 * PERIOD));
        assert!(cs[1].clock_verified(end + 4 * PERIOD));
    }

    // A step that leaves a voter's clock more than g from every peer, ahead
    // or behind, keeps it unverified for as long as the offset lasts, far
    // past the 64 exchanges an estimate draws on: each fresh exchange
    // places it outside g. Back within g after a second step, it verifies.
    #[test]
    fn a_step_past_g_keeps_the_voter_unverified_while_it_lasts() {
        let past = (T.g + MS) as i64;
        for off in [past, -past] {
            let mut cs = mesh(3);
            let end = START + 10 * PERIOD;
            skewed(&mut cs, &[0, 0, 0], START, end, 100_000);
            assert!(cs[1].clock_verified(end));
            let local = |t: u64| t.checked_add_signed(off).unwrap();
            cs[1].clock_step(local(end));
            let back = end + 200 * PERIOD;
            for t in (end..back).step_by(PERIOD as usize) {
                skewed(&mut cs, &[0, off, 0], t, t + PERIOD, 100_000);
                let at = local(t + PERIOD);
                assert!(!cs[1].clock_verified(at), "{off} ns off at {t}");
            }
            assert!(cs[1].clock_offset(1).is_some(), "fresh exchanges");
            cs[1].clock_step(back);
            skewed(&mut cs, &[0, 0, 0], back, back + 4 * PERIOD, 100_000);
            assert!(cs[1].clock_verified(back + 4 * PERIOD), "{off} ns back");
        }
    }

    // The witness's contact thread runs the step detector at each wake:
    // TAI moving 10 ms against the monotonic clock between two wakes is a
    // step, which drops the exchanges; the same advance on both clocks is
    // none.
    #[test]
    fn a_wake_across_a_clock_step_drops_the_exchanges() {
        let at = |mono: u64, tai: u64| mfdk_time::Reading {
            monotonic_before: mono,
            tai,
            monotonic_after: mono + 1_000,
        };
        let end = START + 10 * PERIOD;
        for (jump, stepped) in [(0, false), (10 * MS, true)] {
            let mut cs = mesh(2);
            skewed(&mut cs, &[0, 0], START, end, 100_000);
            cs[1].wake(at(0, end - PERIOD));
            cs[1].wake(at(PERIOD, end + jump));
            assert_eq!(cs[1].clock_offset(1).is_none(), stepped, "{jump}");
            assert_eq!(cs[1].clock_verified(end), !stepped, "{jump}");
        }
    }

    // A clock steps back while a report is in flight: the stepped voter's
    // report left before its step, or the peer received before its step.
    // Either exchange would place the peer closer than it is.
    #[test]
    fn an_exchange_across_a_backward_step_counts_on_neither_side() {
        let end = START + 10 * PERIOD;
        let send = |c: &mut Contact, now| {
            let mut out = None;
            c.period(now, |_, r| out = Some(r.clone()));
            out.unwrap()
        };
        // 1 steps back 2 ms; its report takes 1.5 ms each way.
        let mut cs = mesh(2);
        skewed(&mut cs, &[0, 0], START, end, 100_000);
        let r = send(&mut cs[0], end);
        cs[1].fold(&r, end + 1_500_000, end + 1_500_000);
        cs[0].clock_step(end + 500_000 - 2 * MS);
        let r = send(&mut cs[1], end + 1_500_000);
        cs[0].fold(&r, end + MS, end + MS);
        assert_eq!(cs[0].clock_offset(2), None);
        // 2 steps back 10 ms after receiving and sends 0.8 ms later.
        let mut cs = mesh(2);
        skewed(&mut cs, &[0, 0], START, end, 100_000);
        let r = send(&mut cs[0], end);
        cs[1].fold(&r, end + 100_000, end + 100_000);
        cs[1].clock_step(end + 200_000 - 10 * MS);
        let r = send(&mut cs[1], end + MS - 10 * MS);
        cs[0].fold(&r, end + 1_200_000, end + 1_200_000);
        assert_eq!(cs[0].clock_offset(2), None);
    }

    // However close its clock reads, a peer at another kernel TAI offset
    // is not within g.
    #[test]
    fn a_peer_at_another_tai_offset_is_not_within_g() {
        let mut cs = mesh(2);
        cs[1].set_tai_offset(37);
        skewed(&mut cs, &[0, 0], START, START + 10 * PERIOD, 100_000);
        assert!(!cs[0].clock_verified(START + 10 * PERIOD));
        cs[0].set_tai_offset(37);
        assert!(cs[0].clock_verified(START + 10 * PERIOD));
    }

    #[test]
    fn e_counts_only_engines_whose_clock_is_verified() {
        let mut cs = mesh(3);
        cs[0].set_processed(Some(100 * MS), None);
        cs[1].set_processed(Some(104 * MS), None);
        cs[2].set_processed(Some(90 * MS), None);
        let offsets = [0, 13 * MS as i64, 0];
        skewed(&mut cs, &offsets, START, START + 5 * PERIOD, 100_000);
        let now = START + 5 * PERIOD;
        assert_eq!(cs[0].estimate(now), Some(100 * MS));
        let mut cs = mesh(3);
        cs[1].set_processed(Some(104 * MS), None);
        skewed(&mut cs, &[0, 0, 0], START, START + 5 * PERIOD, 100_000);
        assert_eq!(cs[0].estimate(now), Some(104 * MS + PERIOD - 100_000));
    }

    fn unit(unit: u64, hash: u64) -> UnitRecord {
        UnitRecord {
            output: 0,
            unit,
            hash,
            fingerprint: 1,
            whole: true,
        }
    }

    // A unit is judged only once every engine producing reported it; one
    // that withdrew is left out, so a diverged replica is not named again.
    #[test]
    fn a_unit_waits_for_every_engine_producing() {
        let mut cs = mesh(3);
        cs[0].record_unit(unit(40, 5));
        cs[1].record_unit(unit(40, 5));
        round(&mut cs, 0, &[]);
        assert_eq!(cs[0].unit_records(0, 40, 0), None);
        cs[2].withdraw(0);
        round(&mut cs, PERIOD, &[]);
        let records = cs[0].unit_records(0, 40, PERIOD).unwrap();
        assert_eq!(records, [(1, unit(40, 5)), (2, unit(40, 5))]);
        cs[2].record_unit(unit(40, 5));
        round(&mut cs, 2 * PERIOD, &[]);
        assert!(cs[0].committers(0, 40).is_empty());
    }

    #[test]
    fn the_oldest_unit_record_leaves_first() {
        let mut c = Contact::new(1, Role::Engine, T);
        for u in 0..=UNITS as u64 {
            c.record_unit(unit(u, u));
        }
        assert_eq!(c.units_by(1, 0).len(), UNITS);
        assert_eq!(c.units_by(1, 0)[0].unit, 1);
    }

    // A verdict short of a majority of the configured engines, as when
    // two of three were compared, withdraws the engine it names instead:
    // it may resume on a later unit and never resyncs on it. The engines
    // it agreed with are verified, the one it named is not.
    #[test]
    fn a_verdict_without_a_majority_withdraws_the_engine_it_names() {
        let entry = crate::entry::Entry {
            e_ns: 0,
            floor_ns: 0,
            body: crate::entry::Body::UnitVerdict {
                output: 0,
                unit: 40,
                diverged: vec![1],
                agreed: vec![2],
                majority: false,
            },
        };
        let entry = openraft::Entry {
            log_id: id(1, 5),
            payload: EntryPayload::Normal(entry.encode().unwrap()),
        };
        let mut cs = mesh(3);
        let _ = cs[0].verified.push(1);
        cs[0].follow(Change::Committed(&entry), MS);
        assert!(!cs[0].diverged());
        assert_eq!(cs[0].withdrawn(), Some(0));
        assert!(cs[0].verified(2) && !cs[0].verified(1));
    }

    #[test]
    fn a_committed_unit_verdict_naming_this_voter_diverges_it() {
        let verdict = |unit, index, diverged: std::vec::Vec<NodeId>| {
            let entry = crate::entry::Entry {
                e_ns: 0,
                floor_ns: 0,
                body: crate::entry::Body::UnitVerdict {
                    output: 0,
                    unit,
                    diverged,
                    agreed: vec![],
                    majority: true,
                },
            };
            openraft::Entry {
                log_id: id(1, index),
                payload: EntryPayload::Normal(entry.encode().unwrap()),
            }
        };
        let mut c = Contact::new(1, Role::Engine, T);
        c.follow(Change::Committed(&verdict(40, 5, vec![2])), MS);
        assert!(!c.diverged());
        c.follow(Change::Committed(&verdict(41, 6, vec![1, 3])), MS);
        assert!(c.diverged() && c.withdrawn() == Some(0));
        // The verdict that diverged it is the one its log line names, and
        // a later one names the same divergence.
        assert_eq!(c.diverged_by(), Some((41, 6)));
        c.follow(Change::Committed(&verdict(42, 7, vec![1])), MS);
        assert_eq!(c.diverged_by(), Some((41, 6)));
        c.took_state();
        assert!(!c.diverged() && c.diverged_by().is_none());
    }

    // Each engine declares g = 2 ms; 3's clock drifted 8 ms off the
    // others'. It requires the g it declares, so it stays unverified
    // instead of raising the set's g to its offset.
    #[test]
    fn an_engine_requires_the_g_it_declares_however_far_its_clock_is() {
        let mut cs = mesh(3);
        for c in &mut cs {
            c.declare_guard(2 * MS);
        }
        let offsets = [0, 0, 8 * MS as i64];
        skewed(&mut cs, &offsets, START, START + 10 * PERIOD, 100_000);
        let now = START + 10 * PERIOD;
        let g: std::vec::Vec<_> = cs[0]
            .requirements(now)
            .iter()
            .map(|(v, r)| (*v, r.g))
            .collect();
        assert_eq!(g, [(1, 2 * MS), (2, 2 * MS), (3, 2 * MS)]);
        assert!(!cs[2].clock_verified(now + 8 * MS));
    }

    fn margin_timings() -> crate::observe::Timings {
        let floor = Requirement {
            w: 8 * MS,
            g: 2 * MS,
            m: 4 * MS,
        };
        crate::observe::Timings::new(floor, 20 * MS, true, 1, 50 * MS)
    }

    // An input readable 29.5 ms after its tick, as one read from a
    // replicated upstream is: the margin it requires is 32 ms, and the
    // leader raises M to it. One later than the arrival windows span is
    // alarmed.
    #[test]
    fn a_late_input_raises_the_margin() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.set_config(config(&[&[1]]), &[]);
        for i in 0..mfdk_time::window::MEASURED {
            c.record_arrival(0, 29_500_000, i * 10_000);
        }
        let now = mfdk_time::window::MEASURED * 10_000;
        c.period(now, |_, _| {});
        let required = c.requirements(now);
        assert_eq!(required[0].1.m, 32 * MS);
        let current = crate::observe::derive(Requirement::default(), 20 * MS, true);
        let seen = margin_timings().observe(
            current,
            &required,
            crate::observe::Floors::default(),
            |_| true,
            now,
        );
        assert_eq!(seen.to.map(|t| t.m), Some(32 * MS));

        for i in 0..mfdk_time::window::MEASURED {
            let late = if i < 2 { 5_000_000_000 } else { MS };
            c.record_arrival(1, late, now + i);
        }
        c.period(now + MS, |_, _| {});
        let required = c.requirements(now + MS);
        let seen = margin_timings().observe(
            current,
            &required,
            crate::observe::Floors::default(),
            |_| true,
            now,
        );
        assert_eq!(seen.exceeds, [1]);
    }

    // Input 1 is late on 2 of its own 10^4 arrivals, past its p99.99;
    // pooled with input 0's 10^4 punctual ones, they would sit at 1 in 10^4
    // and leave M alone.
    #[test]
    fn each_input_counts_its_own_arrivals() {
        let mut c = Contact::new(1, Role::Engine, T);
        for i in 0..mfdk_time::window::MEASURED {
            c.record_arrival(0, MS, i);
            let late = if i < 2 { 29_500_000 } else { MS };
            c.record_arrival(1, late, i);
        }
        c.period(mfdk_time::window::MEASURED, |_, _| {});
        let own = c.requirements(mfdk_time::window::MEASURED);
        assert_eq!(own[0].1.m, 32 * MS);
    }

    // A 25p input arrives fewer times in 270 s than a window needs to
    // count as measured. Its window keeps longer than 10^4 arrivals take,
    // so from the 10^4th on every period reports the margin it requires.
    #[test]
    fn a_25p_input_requires_a_measured_margin() {
        let mut c = Contact::new(1, Role::Engine, T);
        let every = 40 * MS;
        c.arrival_period(0, every, 0);
        for i in 0..20_000 {
            let now = i * every;
            c.record_arrival(0, 29_500_000, now);
            if i + 1 >= MEASURED && i % 100 == 0 {
                c.period(now, |_, _| {});
                assert_eq!(c.requirements(now)[0].1.m, 32 * MS, "arrival {i}");
            }
        }
    }

    // A 29.97p period is no whole number of ns, so the one the window is
    // set with is rounded down; each arrival is recorded up to 1 ms after
    // it became readable, and one is never recorded. From the 10^4th
    // arrival recorded on, every report still requires a measured margin.
    #[test]
    fn a_2997p_input_stays_measured_through_jitter_and_a_missed_arrival() {
        let mut c = Contact::new(1, Role::Engine, T);
        let end = |i: u64| i * 1_001_000_000_000 / 30_000;
        c.arrival_period(0, end(1), 0);
        let (late, missed) = (29_500_000, 12_345);
        let mut recorded = 0;
        let mut report = 0;
        for i in 0..25_000u64 {
            let jitter = (i.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32) % MS;
            let at = end(i + 1) + late + jitter;
            while report < at {
                if recorded >= MEASURED {
                    c.period(report, |_, _| {});
                    let m = c.requirements(report)[0].1.m;
                    assert_eq!(m, 32 * MS, "arrival {i}, report at {report}");
                }
                report += PERIOD;
            }
            if i != missed {
                c.record_arrival(0, late, at);
                recorded += 1;
            }
        }
    }

    // 2's clock runs 30 ms behind, beyond the silence time of 18 ms, yet
    // its reports arrive every period: it counts, and with 3 it takes the
    // input down.
    #[test]
    fn an_engine_heard_counts_whatever_its_clock_reads() {
        let mut cs = mesh(3);
        cs[0].set_readable(1);
        let offsets = [0, -30 * MS as i64, 0];
        skewed(&mut cs, &offsets, START, START + 5 * PERIOD, 100_000);
        assert_eq!(cs[0].readable_vote(0, START + 5 * PERIOD), Some(false));
    }

    // Three engines read input 2; two stop reading it, the vote is down,
    // and the leader's liveness takes it down after the hold. Once two
    // read it again it comes back up.
    #[test]
    fn an_input_unreadable_on_a_majority_goes_down_and_comes_back_up() {
        let mut cs = mesh(3);
        for c in &mut cs {
            c.set_readable(0b100);
        }
        round(&mut cs, 0, &[]);
        assert_eq!(cs[0].readable_vote(2, 0), Some(true));
        assert_eq!(cs[0].readable_vote(64, 0), None);
        let mut live = crate::observe::Liveness::new(20 * MS);
        cs[1].set_readable(0);
        round(&mut cs, PERIOD, &[]);
        assert_eq!(cs[0].readable_vote(2, PERIOD), Some(true), "one of three");
        cs[2].set_readable(0);
        let mut down = None;
        for t in (2 * PERIOD..100 * MS).step_by(PERIOD as usize) {
            round(&mut cs, t, &[]);
            if let Some(to) = live.observe(2, true, cs[0].readable_vote(2, t), t) {
                down = Some((to, t));
                break;
            }
        }
        assert_eq!(down, Some((false, 2 * PERIOD + 60 * MS)));
        cs[1].set_readable(0b100);
        let mut up = None;
        for t in (100 * MS..200 * MS).step_by(PERIOD as usize) {
            round(&mut cs, t, &[]);
            up = up.or(live
                .observe(2, false, cs[0].readable_vote(2, t), t)
                .map(|to| (to, t)));
        }
        assert_eq!(up, Some((true, 160 * MS)));
    }

    // Two engines and a witness: with the other engine gone, the survivor
    // alone takes the input down.
    #[test]
    fn a_survivor_of_two_engines_decides_alone() {
        let mut cs = mesh(3);
        cs[2] = Contact::new(3, Role::Witness, T);
        cs[2].set_config(config(&[&[1, 2, 3]]), &[]);
        cs[0].set_readable(0);
        cs[1].set_readable(1);
        round(&mut cs, 0, &[]);
        assert_eq!(cs[0].readable_vote(0, 0), None, "one of two each way");
        let gone = T.silence() + PERIOD;
        round(&mut cs, gone, &[(1, 2), (2, 1), (2, 3), (3, 2)]);
        assert_eq!(cs[0].readable_vote(0, gone), Some(false));
    }

    // A clock verdict on 2 takes it out of E; one clearing it brings it
    // back.
    #[test]
    fn a_voter_judged_off_the_clocks_leaves_e() {
        let verdict = |out| {
            let entry = crate::entry::Entry {
                e_ns: 0,
                floor_ns: 0,
                body: crate::entry::Body::ClockVerdict { voter: 2, out },
            };
            openraft::Entry {
                log_id: id(1, 5),
                payload: EntryPayload::Normal(entry.encode().unwrap()),
            }
        };
        let mut cs = mesh(2);
        cs[1].set_processed(Some(104 * MS), None);
        skewed(&mut cs, &[0, 0], START, START + 5 * PERIOD, 100_000);
        let now = START + 5 * PERIOD;
        assert_eq!(cs[0].estimate(now), Some(104 * MS + PERIOD - 100_000));
        cs[0].follow(Change::Committed(&verdict(true)), now);
        assert_eq!(cs[0].estimate(now), None);
        cs[0].follow(Change::Committed(&verdict(false)), now);
        assert!(cs[0].estimate(now).is_some());
    }

    // A timing entry held in time changes the timing from its apply point.
    #[test]
    fn a_timing_entry_changes_the_timing_from_its_apply_point() {
        let raised = Timing { w: 12 * MS, ..T };
        let entry = crate::entry::Entry {
            e_ns: 0,
            floor_ns: 0,
            body: crate::entry::Body::Timing {
                timing: raised,
                apply_ns: A,
            },
        };
        let entry = openraft::Entry {
            log_id: id(1, 7),
            payload: EntryPayload::Normal(entry.encode().unwrap()),
        };
        let mut c = Contact::new(1, Role::Engine, T);
        c.follow(Change::Stored(&entry), MS);
        c.follow(Change::Committed(&entry), 2 * MS);
        assert_eq!(c.next_timing(A - 1), Some(A));
        assert_eq!(c.next_timing(A), None);
        assert_eq!((c.timing(A - 1), c.timing(A)), (T, raised));
    }

    #[test]
    fn input_records_travel_in_reports() {
        let mut cs = mesh(2);
        let record = InputRecord {
            input: 1,
            history_ns: 140 * MS,
            flow: 9,
        };
        cs[1].set_inputs(&[record]);
        round(&mut cs, 0, &[]);
        assert_eq!(cs[0].input_records(0), [(2, record)]);
    }

    /// `rtt` round trips from 1 to a peer of `role`, and as many periods of
    /// jitter.
    fn measured(role: Role, rtt: u64) -> Contact {
        let mut c = Contact::new(1, Role::Engine, T);
        c.set_config(config(&[&[1, 2, 3]]), &[]);
        for i in 0..mfdk_time::window::MEASURED {
            let now = i * PERIOD;
            c.record_jitter(0, now);
            c.period(now, |_, _| {});
            let mut r = report(2, i + 1, &[], None);
            r.own.role = role;
            r.sent_at = now + MS;
            r.echo = Some(Echo {
                seq: i + 1,
                received_at: now + MS,
                silent_at: None,
            });
            c.fold(&r, now + rtt, now + rtt);
        }
        c
    }

    #[test]
    fn a_slow_witness_leaves_the_required_w_alone() {
        let now = mfdk_time::window::MEASURED * PERIOD;
        let fast = measured(Role::Engine, 100_000).required_w(now).unwrap();
        assert_eq!(fast, 2 * PERIOD + 2 * MS + 150_000 + 50_000);
        let slow = 5 * MS;
        let mut c = measured(Role::Engine, slow);
        let raised = c.required_w(now).unwrap();
        assert_eq!(raised, 2 * PERIOD + 2 * MS + slow + 50_000 + 50_000);
        c.period(now, |_, _| {});
        assert_eq!(
            c.requirements(now)[0],
            (
                1,
                Requirement {
                    w: raised,
                    ..Requirement::default()
                }
            )
        );
        assert_eq!(
            measured(Role::Witness, slow).required_w(now),
            None,
            "no engine peer measured"
        );
    }

    const TICK: Tick = Tick {
        output: 0,
        index: 1,
        start: 0,
        end: END,
        due: DUE,
    };

    fn status(c: &mut Contact, kind: Kind, digest: u64, rank: u8, silence: &[NodeId]) {
        let silence = Fixed::from_slice(silence).unwrap();
        c.set_status(&TICK, kind, digest, rank, silence, u64::MAX);
    }

    // A shadow voter reports its ticks withheld, so its peers commit
    // through on that, but they do not hold back its own resume: the
    // first unit whose hash equals a committed one resumes it.
    #[test]
    fn a_shadow_voter_resumes_on_its_first_matching_unit() {
        let mut cs = mesh(2);
        let own = unit(TICK.index, 5);
        status(&mut cs[1], Kind::Committed, 0, 0, &[]);
        cs[1].record_unit(own);
        cs[0].set_shadow(true);
        status(&mut cs[0], Kind::Withheld, 0, 1, &[]);
        cs[0].record_unit(own);
        round(&mut cs, 0, &[]);
        assert_eq!(
            cs[0].unit_resume(&TICK, Unit::at(TICK.index, TICK.start)),
            crate::verify::Resume::Resume
        );
        // Outside shadow the same withheld tick waits.
        cs[0].set_shadow(false);
        status(&mut cs[0], Kind::Withheld, 0, 1, &[]);
        assert_eq!(
            cs[0].unit_resume(&TICK, Unit::at(TICK.index, TICK.start)),
            crate::verify::Resume::Wait
        );
    }

    // A voter in shadow with no hashed output leaves it at a unit that
    // started at or after the first tick of its output reported there,
    // once established: not before that tick is reported, not on a unit
    // begun before it, not before its join is done, and not outside
    // shadow.
    #[test]
    fn an_unverified_voter_leaves_shadow_at_a_unit_whole_there_once_joined() {
        let mut cs = mesh(1);
        let c = &mut cs[0];
        c.set_built(true, false);
        let first = Tick {
            start: 5 * MS,
            ..TICK
        };
        let at = |start| [(0, Some(Unit::at(0, start)))].into_iter();
        c.set_shadow(true);
        assert!(!c.leave_shadow_unverified(at(first.start)), "none reported");
        c.set_status(&first, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
        assert!(
            !c.leave_shadow_unverified(at(first.start - 1)),
            "begun before"
        );
        assert!(!c.leave_shadow_unverified([(1, Some(Unit::at(0, first.start)))].into_iter()));
        assert!(
            !c.leave_shadow_unverified([(0, None)].into_iter()),
            "no unit"
        );
        c.set_joined(first.start + 1);
        assert!(
            !c.leave_shadow_unverified(at(first.start)),
            "before the join"
        );
        assert!(c.shadow());
        assert!(c.leave_shadow_unverified(at(first.start + 1)));
        assert!(!c.shadow());
        assert!(
            !c.leave_shadow_unverified(at(first.start + 1)),
            "outside shadow"
        );
    }

    // A voter's join counts only once its state is built, and a hand-off
    // of the set's state starts it again: a unit begun before the hand-off
    // holds samples computed without that state, so it does not take the
    // voter out of shadow unverified, whether the voter joined missing its
    // state or joined built and took the set's state since. A unit begun
    // at the join after the hand-off does.
    #[test]
    fn an_unverified_voter_leaves_shadow_on_no_unit_begun_before_a_hand_off() {
        let first = Tick {
            start: 5 * MS,
            ..TICK
        };
        let at = |start| [(0, Some(Unit::at(0, start)))].into_iter();
        for missing in [true, false] {
            let mut cs = mesh(1);
            let c = &mut cs[0];
            c.set_shadow(true);
            c.set_status(&first, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
            c.set_built(!missing, false);
            c.set_joined(first.start);
            if missing {
                assert!(
                    !c.leave_shadow_unverified(at(first.start)),
                    "joined missing its state"
                );
            }
            c.took_state();
            c.set_joined(first.start + 2 * MS);
            assert!(
                !c.leave_shadow_unverified(at(first.start + MS)),
                "begun before the hand-off, missing {missing}"
            );
            assert!(c.leave_shadow_unverified(at(first.start + 2 * MS)));
        }
        // A state no longer built drops the join.
        let mut cs = mesh(1);
        let c = &mut cs[0];
        c.set_built(true, false);
        c.set_joined(first.start);
        assert!(c.established(first.start));
        c.set_built(false, false);
        assert!(!c.established(first.start));
    }

    // A joiner whose outputs are all L2 hashes nothing, so it leaves the
    // shadow its hand-off put it in unverified: at its first unit that
    // started past the last tick it withheld before the hand-off, once
    // its join is done again since. Not at a unit begun before, and not
    // before that join.
    #[test]
    fn an_unverified_joiner_leaves_shadow_at_its_first_whole_unit_once_joined() {
        let mut cs = mesh(1);
        let c = &mut cs[0];
        let at = |start| [(0, Some(Unit::at(0, start)))].into_iter();
        c.set_built(false, false);
        c.diverge();
        c.set_status(&TICK, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
        c.took_state();
        assert!(c.shadow(), "a hand-off puts it in shadow");
        c.set_joined(TICK.end + MS);
        assert!(!c.leave_shadow_unverified(at(TICK.start)), "begun before");
        assert!(!c.leave_shadow_unverified(at(TICK.end)), "before the join");
        assert!(c.leave_shadow_unverified(at(TICK.end + MS)));
        assert!(!c.shadow());
        assert_eq!(c.withdrawn(), None);
    }

    // A hash of a tick withheld in shadow is compared to resume the voter
    // and carried in no report, so once the voter resumes no verdict
    // counts it: a unit of a tick it withheld, whose committers differ,
    // waits for the voter's record rather than taking its hash as the
    // majority.
    #[test]
    fn a_unit_withheld_in_shadow_counts_in_no_verdict() {
        let mut cs = mesh(3);
        for c in &mut cs[..2] {
            status(c, Kind::Committed, 0, 0, &[]);
        }
        cs[0].record_unit(unit(TICK.index, 1));
        cs[1].record_unit(unit(TICK.index, 2));
        cs[2].set_shadow(true);
        cs[2].record_shadow_unit(unit(TICK.index, 2));
        cs[2].resume();
        cs[2].record_shadow_unit(unit(TICK.index + 1, 2));
        round(&mut cs, 0, &[]);
        assert_eq!(cs[0].unit_records(0, TICK.index, 0), None);
        assert!(cs[2].units_by(3, 0).is_empty());
    }

    // A joiner in shadow starts mid-unit: an audio page spans many ticks,
    // and one that began before the joiner's first tick holds samples it
    // did not compute, so its hash differs from the committed one without
    // the state differing. Such a unit waits; one that began at the first
    // tick is compared.
    #[test]
    fn a_shadow_voter_waits_on_a_unit_begun_before_its_first_tick() {
        use crate::verify::Resume;
        let mut cs = mesh(2);
        trust(&mut cs[0], 2);
        cs[1].set_built(true, false);
        status(&mut cs[1], Kind::Committed, 0, 0, &[]);
        cs[1].record_unit(unit(TICK.index, 5));
        cs[0].set_shadow(true);
        cs[0].record_unit(unit(TICK.index, 6));
        round(&mut cs, 0, &[]);
        let first = Tick {
            start: 5 * MS,
            ..TICK
        };
        assert_eq!(
            cs[0].unit_resume(&first, Unit::at(first.index, first.start)),
            Resume::Wait
        );
        cs[0].set_status(&first, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
        assert_eq!(
            cs[0].unit_resume(&first, Unit::at(first.index, TICK.start)),
            Resume::Wait
        );
        assert_eq!(
            cs[0].unit_resume(&first, Unit::at(first.index, first.start)),
            Resume::Diverged
        );
    }

    // An audio tick longer than a page completes two: tick 3 of 1920
    // samples completes pages 5 and 6. Each is its own unit, so the
    // withdrawn voter compares page 6 with page 6 alone, and a peer's
    // page 5 that differs from it decides nothing.
    #[test]
    fn a_tick_that_completes_two_pages_compares_each_on_its_own() {
        use crate::verify::Resume;
        let mut cs = mesh(2);
        trust(&mut cs[0], 2);
        cs[1].set_built(true, false);
        let tick = Tick { index: 3, ..TICK };
        cs[0].withdraw(0);
        cs[1].set_status(&tick, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
        cs[1].record_unit(unit(5, 7));
        cs[1].record_unit(unit(6, 5));
        cs[0].record_unit(unit(6, 5));
        round(&mut cs, 0, &[]);
        let page = Unit::at(6, tick.start);
        assert_eq!(cs[0].unit_resume(&tick, page), Resume::Resume);
        cs[1].record_unit(unit(6, 6));
        round(&mut cs, 0, &[]);
        assert_eq!(cs[0].unit_resume(&tick, page), Resume::Diverged);
    }

    // Every output keeps its withheld bound, the seventeenth too: a unit
    // of it that began before its last withheld tick ended waits, and one
    // that began after resumes.
    #[test]
    fn a_withheld_bound_holds_past_sixteen_outputs() {
        use crate::verify::Resume;
        let mut cs = mesh(2);
        let last = Tick { output: 16, ..TICK };
        cs[0].withdraw(0);
        for output in 0..=16 {
            let tick = Tick { output, ..TICK };
            cs[0].set_status(&tick, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
        }
        cs[1].set_status(&last, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
        let record = UnitRecord {
            output: 16,
            ..unit(TICK.index, 5)
        };
        cs[1].record_unit(record);
        cs[0].record_unit(record);
        round(&mut cs, 0, &[]);
        let begun = |start| cs[0].unit_resume(&last, Unit::at(TICK.index, start));
        assert_eq!(begun(TICK.start), Resume::Wait);
        assert_eq!(begun(TICK.end), Resume::Resume);
    }

    // The shadow bound is each output's own. A joiner's first tick of a
    // long-tick output reported first starts before its first tick of a
    // short-tick one; a unit of the second output that began in between
    // holds samples the joiner did not compute and waits.
    #[test]
    fn a_shadow_voter_waits_on_each_outputs_own_first_tick() {
        use crate::verify::Resume;
        let mut cs = mesh(2);
        trust(&mut cs[0], 2);
        cs[1].set_built(true, false);
        let audio = |t: Tick| Tick { output: 1, ..t };
        status(&mut cs[1], Kind::Committed, 0, 0, &[]);
        cs[1].set_status(&audio(TICK), Kind::Committed, 0, 0, Ids::new(), u64::MAX);
        cs[1].record_unit(UnitRecord {
            output: 1,
            ..unit(TICK.index, 5)
        });
        cs[0].set_shadow(true);
        cs[0].record_unit(UnitRecord {
            output: 1,
            ..unit(TICK.index, 6)
        });
        round(&mut cs, 0, &[]);
        cs[0].set_status(&TICK, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
        let first = audio(Tick {
            start: 5 * MS,
            ..TICK
        });
        assert_eq!(
            cs[0].unit_resume(&first, Unit::at(first.index, TICK.start)),
            Resume::Wait
        );
        cs[0].set_status(&first, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
        assert_eq!(
            cs[0].unit_resume(&first, Unit::at(first.index, TICK.start)),
            Resume::Wait
        );
        assert_eq!(
            cs[0].unit_resume(&first, Unit::at(first.index, first.start)),
            Resume::Diverged
        );
    }

    const SECOND: Tick = Tick {
        index: 2,
        start: END,
        end: 2 * END,
        due: DUE + END,
        ..TICK
    };

    // A report that arrives late carries two ticks committed and the units
    // of both, which the withdrawn voter awaits. A unit that differs
    // diverges it, older or newer than an equal one: the newer is how the
    // onset of a divergence looks. Only when both are equal does it resume.
    #[test]
    fn an_awaited_unit_that_differs_outweighs_an_equal_one_in_one_report() {
        for (hashes, diverged) in [([5, 6], true), ([6, 5], true), ([5, 5], false)] {
            let mut cs = mesh(2);
            trust(&mut cs[0], 2);
            cs[1].set_built(true, false);
            cs[0].withdraw(0);
            for (tick, hash) in [TICK, SECOND].iter().zip(hashes) {
                cs[1].set_status(tick, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
                cs[1].record_unit(unit(tick.index, 5));
                cs[0].record_unit(unit(tick.index, hash));
                cs[0].await_unit(tick, Unit::at(tick.index, tick.start));
            }
            round(&mut cs, 0, &[]);
            assert_eq!(cs[0].diverged(), diverged, "{hashes:?}");
            assert_eq!(cs[0].withdrawn(), diverged.then_some(0), "{hashes:?}");
        }
    }

    // A unit is hashed from what was committed, so the withdrawn voter
    // records its own after deciding the tick, and after the committer's
    // report arrived: its record alone decides then, equal resuming it and
    // different diverging it. A unit it records sampled never decides and
    // is no longer awaited.
    #[test]
    fn a_unit_recorded_after_its_tick_is_decided_resumes_the_voter() {
        for (hash, diverged) in [(5, false), (6, true)] {
            let mut cs = mesh(2);
            trust(&mut cs[0], 2);
            cs[1].set_built(true, false);
            cs[0].withdraw(0);
            cs[1].set_status(&TICK, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
            cs[1].record_unit(unit(TICK.index, 5));
            cs[0].await_unit(&TICK, Unit::at(TICK.index, TICK.start));
            round(&mut cs, 0, &[]);
            assert_eq!(cs[0].withdrawn(), Some(0), "no record of its own yet");
            cs[0].record_unit(unit(TICK.index, hash));
            assert_eq!(cs[0].diverged(), diverged, "{hash}");
            assert_eq!(cs[0].withdrawn(), diverged.then_some(0), "{hash}");
        }
        let mut c = Contact::new(1, Role::Engine, T);
        c.withdraw(0);
        c.await_unit(&TICK, Unit::at(TICK.index, TICK.start));
        c.record_unit(UnitRecord {
            whole: false,
            ..unit(TICK.index, 5)
        });
        assert!(c.awaited.is_empty());
    }

    // A peer's status of a tick leaves its reports at the status's end,
    // and the voter's own record of a unit can land later than that. The
    // peer seen committing the tick when the voter decided it still
    // counts: its record decides the unit, equal resuming the voter and
    // different diverging it.
    #[test]
    fn a_unit_recorded_after_the_committers_status_ended_resumes_the_voter() {
        let until = 10 * MS;
        for (hash, diverged) in [(5, false), (6, true)] {
            let mut cs = mesh(2);
            trust(&mut cs[0], 2);
            cs[1].set_built(true, false);
            cs[0].withdraw(0);
            cs[1].set_status(&TICK, Kind::Committed, 0, 0, Ids::new(), until);
            round(&mut cs, 0, &[]);
            cs[0].await_unit(&TICK, Unit::at(TICK.index, TICK.start));
            cs[1].record_unit(unit(TICK.index, 5));
            round(&mut cs, until + 1, &[]);
            assert!(cs[0].committers(0, TICK.index).is_empty(), "status ended");
            assert_eq!(cs[0].withdrawn(), Some(0), "no record of its own yet");
            cs[0].record_unit(unit(TICK.index, hash));
            assert_eq!(cs[0].diverged(), diverged, "{hash}");
            assert_eq!(cs[0].withdrawn(), diverged.then_some(0), "{hash}");
        }
    }

    // The end of the last withheld tick only moves later, so a unit that
    // started before it never decides and is not awaited.
    #[test]
    fn a_unit_begun_before_the_last_withheld_tick_is_not_awaited() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.withdraw(0);
        c.set_status(&TICK, Kind::Withheld, 0, 1, Ids::new(), u64::MAX);
        for tick in [TICK, SECOND] {
            c.record_unit(unit(tick.index, 5));
            c.await_unit(&tick, Unit::at(tick.index, tick.start));
        }
        let awaited: std::vec::Vec<_> = c.awaited.iter().map(|a| (a.0, a.1, a.2)).collect();
        assert_eq!(
            awaited,
            [(0, SECOND.index, Unit::at(SECOND.index, SECOND.start))]
        );
    }

    // The units awaited were decided in a shadow or a withdrawal the voter
    // has left, or under a state an install replaced: every way out drops
    // them, so no report folded later compares them.
    #[test]
    fn every_way_out_of_shadow_drops_the_awaited_units() {
        let exits: [fn(&mut Contact); 4] = [
            Contact::resume,
            Contact::diverge,
            |c| c.installed(id(1, 9)),
            |c| c.set_shadow(false),
        ];
        for (exit, name) in exits
            .into_iter()
            .zip(["resume", "diverge", "install", "set_shadow"])
        {
            let mut c = Contact::new(1, Role::Engine, T);
            c.set_shadow(true);
            c.record_unit(unit(TICK.index, 5));
            c.await_unit(&TICK, Unit::at(TICK.index, TICK.start));
            assert_eq!(c.awaited.len(), 1, "{name}");
            exit(&mut c);
            assert!(c.awaited.is_empty(), "{name}");
        }
    }

    // Voter 1 holds the tick with digest 7 at rank 1; 2 and 3 report.
    fn judged(two: (Kind, u64, u8), three: (Kind, u64, u8)) -> Evidence {
        let mut cs = mesh(3);
        status(&mut cs[1], two.0, two.1, two.2, &[]);
        status(&mut cs[2], three.0, three.1, three.2, &[]);
        round(&mut cs, DUE, &[]);
        cs[0].evidence(&TICK, 7, 1, DUE)
    }

    #[test]
    fn a_held_tick_commits_through_on_each_kind_of_evidence() {
        use Kind::{Committed, Held, Withheld};
        let none = Evidence::Through(Ids::new());
        assert_eq!(judged((Withheld, 0, 0), (Held, 7, 0)), none);
        assert_eq!(judged((Committed, 7, 0), (Held, 9, 2)), none);
        assert_eq!(judged((Held, 9, 2), (Withheld, 9, 2)), none);
        // Held with another digest at a higher rank: no evidence yet.
        assert_eq!(judged((Held, 9, 0), (Withheld, 0, 0)), Evidence::Wait);
        // Nor at the same rank: a voter gives evidence only to one it
        // ranks before.
        assert_eq!(judged((Held, 9, 1), (Withheld, 0, 0)), Evidence::Wait);
        // Committed with another digest withholds that tick.
        assert_eq!(
            judged((Committed, 0, 0), (Withheld, 0, 0)),
            Evidence::Withhold
        );
    }

    // A withdrawn voter commits through on evidence too, so its
    // withdrawal says nothing of the tick: only its status does.
    #[test]
    fn a_withdrawn_voter_without_a_status_is_no_evidence() {
        let mut cs = mesh(3);
        status(&mut cs[2], Kind::Withheld, 0, 0, &[]);
        cs[1].withdraw(0);
        cs[1].set_processed(Some(END), None);
        round(&mut cs, DUE, &[]);
        assert_eq!(cs[0].evidence(&TICK, 7, 1, DUE), Evidence::Wait);
        status(&mut cs[1], Kind::Committed, 9, 2, &[]);
        round(&mut cs, DUE + PERIOD, &[]);
        assert_eq!(
            cs[0].evidence(&TICK, 7, 1, DUE + PERIOD),
            Evidence::Withhold
        );
    }

    // 3 is gone. Silence counts once a majority, 1 included, held it
    // silent in reports sent at or after the tick's due time.
    #[test]
    fn silence_counts_from_a_majority_of_reports_at_or_after_the_due_time() {
        let mut cs = mesh(3);
        rounds(&mut cs, 0, 2 * PERIOD, &[]);
        status(&mut cs[1], Kind::Held, 7, 2, &[]);
        let away = [(3, 1), (3, 2)];
        let silent_from = 2 * PERIOD + T.silence();
        let due = silent_from + 4 * PERIOD;
        let tick = Tick { due, ..TICK };
        rounds(&mut cs, 3 * PERIOD, due - PERIOD, &away);
        // Both hold 3 silent, but 2's last report predates the due time.
        assert_eq!(cs[0].evidence(&tick, 7, 1, due), Evidence::Wait);
        round(&mut cs, due, &away);
        let three = Fixed::from_slice(&[3]).unwrap();
        assert_eq!(cs[0].evidence(&tick, 7, 1, due), Evidence::Through(three));
    }

    // 1 alone holds 3 silent: 2 still hears 3, so it is no silence.
    #[test]
    fn silence_held_by_this_voter_alone_is_no_evidence() {
        let mut cs = mesh(3);
        rounds(&mut cs, 0, 2 * PERIOD, &[]);
        status(&mut cs[1], Kind::Held, 7, 2, &[]);
        let due = 2 * PERIOD + T.silence() + 4 * PERIOD;
        let tick = Tick { due, ..TICK };
        rounds(&mut cs, 3 * PERIOD, due, &[(3, 1)]);
        assert!(cs[0].silent(3, due));
        assert_eq!(cs[0].evidence(&tick, 7, 1, due), Evidence::Wait);
    }

    #[test]
    fn a_commit_through_on_this_voters_silence_withholds_and_names_it() {
        let mut cs = mesh(3);
        status(&mut cs[1], Kind::Committed, 7, 0, &[1]);
        status(&mut cs[2], Kind::Held, 7, 2, &[]);
        round(&mut cs, DUE, &[]);
        assert_eq!(cs[0].evidence(&TICK, 7, 1, DUE), Evidence::Withhold);
        assert_eq!(cs[0].named(0), Some(TICK.index));
        assert_eq!(cs[2].named(0), None);
    }

    #[test]
    fn statuses_travel_as_runs_and_unresolved_entries_by_index() {
        let mut c = mesh(2).remove(0);
        let tick = |output, index| Tick {
            output,
            index,
            ..TICK
        };
        let mut set = |output, index, kind, digest| {
            c.set_status(&tick(output, index), kind, digest, 0, Ids::new(), u64::MAX)
        };
        for i in 0..4 {
            set(0, i, Kind::Committed, 0);
        }
        set(0, 4, Kind::Held, 7);
        set(1, 2, Kind::Withheld, 0);
        // A later status of a tick replaces the earlier one.
        set(0, 4, Kind::Committed, 0);
        c.stored(id(1, 5), A, None, 10 * MS);
        c.committed(id(1, 5), A, None, DEADLINE);
        let mut sent = None;
        c.period(DEADLINE, |_, r| sent = Some(r.clone()));
        let r = sent.unwrap();
        let runs: std::vec::Vec<_> = r.status.iter().map(|s| (s.output, s.from, s.to)).collect();
        assert_eq!(runs, [(0, 0, 5), (1, 2, 3)]);
        assert_eq!(r.unresolved[..], [5]);
    }

    #[test]
    fn the_unresolved_digest_is_equal_for_equal_unresolved_entries() {
        let mut a = mesh(2).remove(0);
        let mut b = mesh(2).remove(1);
        assert_eq!(a.unresolved_digest(A, DEADLINE), 0);
        for c in [&mut a, &mut b] {
            c.stored(id(1, 5), A, None, 10 * MS);
            c.committed(id(1, 5), A, None, DEADLINE);
        }
        let d = a.unresolved_digest(A, DEADLINE);
        assert_ne!(d, 0);
        assert_eq!(d, b.unresolved_digest(A, DEADLINE));
        b.stored(id(1, 6), A, None, 10 * MS);
        b.committed(id(1, 6), A, None, DEADLINE);
        assert_ne!(d, b.unresolved_digest(A, DEADLINE));
        assert_eq!(b.unresolved_digest(A - 1, DEADLINE), 0);
    }

    // A 50p output beside a 1 ms one whose status changes every tick: more
    // statuses than the record preallocates, more runs than a report
    // carries. The slow output's status stays in every report until its
    // `until`, then leaves.
    #[test]
    fn a_slow_outputs_status_stays_in_the_reports_until_its_until() {
        let mut c = mesh(2).remove(0);
        let video = Tick {
            output: 0,
            index: 100,
            ..TICK
        };
        c.set_status(&video, Kind::Committed, 0, 0, Ids::new(), 40 * MS);
        for i in 0..2 * TICKS as u64 {
            let audio = Tick {
                output: 1,
                index: 2_000 + i,
                ..TICK
            };
            c.set_status(&audio, Kind::Committed, i % 2, 0, Ids::new(), 40 * MS);
        }
        let mut sent = None;
        c.period(40 * MS, |_, r| sent = Some(r.status.clone()));
        let runs = sent.take().unwrap();
        assert_eq!(runs.len(), RUNS);
        assert!(
            runs.iter().any(|r| (r.output, r.from) == (0, 100)),
            "{runs:?}"
        );
        c.period(40 * MS + 1, |_, r| sent = Some(r.status.clone()));
        assert!(sent.unwrap().is_empty());
    }

    // 1 applied entry 5 and decided the tick holding it; 2's commit index
    // is below 5, so 1 keeps listing it to 2 until 2 reports it committed.
    #[test]
    fn an_applied_entry_stays_listed_to_a_voter_whose_commit_is_below_it() {
        let mut cs = mesh(2);
        cs[0].stored(id(1, 5), A, None, 10 * MS);
        cs[0].committed(id(1, 5), A, None, 10 * MS);
        cs[1].note_commit(id(1, 4));
        round(&mut cs, 30 * MS, &[]);
        cs[0].forget_through(A, 30 * MS);
        let mut listed = None;
        cs[0].period(32 * MS, |_, r| listed = Some(r.listed.clone()));
        assert_eq!(listed.unwrap()[0].log_id, id(1, 5));
        cs[1].note_commit(id(1, 5));
        round(&mut cs, 34 * MS, &[]);
        cs[0].forget_through(A, 34 * MS);
        assert_eq!(held(&cs[0], id(1, 5)), None);
    }

    // Restarted at 100 ms on a store holding entry 5 above its snapshot,
    // applied at 50 ms, its commit known before this voter processed a
    // tick: replay applies it before the first, so it degrades none. One
    // applying after the restart whose deadline passed is unresolved as
    // ever.
    #[test]
    fn an_entry_restored_above_the_snapshot_and_applied_before_the_restart_degrades_nothing() {
        let mut c = Contact::new(1, Role::Engine, T);
        let now = 100 * MS;
        c.follow(Change::Restored(&stored_entry(id(1, 5), 0, 50 * MS)), now);
        c.follow(Change::Restored(&stored_entry(id(1, 6), 0, now + MS)), now);
        c.follow(Change::Committed(&stored_entry(id(1, 5), 0, 50 * MS)), now);
        assert_eq!(held(&c, id(1, 5)), Some(Held::InTime));
        assert_eq!(c.unresolved_digest(now, now), 0);
        assert_eq!(held(&c, id(1, 6)), Some(Held::Unresolved));
        let mut listed = None;
        c.set_config(config(&[&[1, 2]]), &[]);
        c.period(now, |_, r| listed = Some(r.listed.clone()));
        assert_eq!(listed.unwrap().len(), 2, "both listed");
    }

    // The same store, entry 5 not yet committed. Until its commit is known
    // it is awaited, past its deadline too, and degrades every tick; once
    // this voter processed a tick that lacks it, its commit leaves it
    // unresolved.
    #[test]
    fn a_restored_entry_committed_after_a_tick_was_processed_is_unresolved() {
        let mut c = Contact::new(1, Role::Engine, T);
        let now = 100 * MS;
        let e = stored_entry(id(1, 5), 0, 50 * MS);
        c.follow(Change::Restored(&e), now);
        c.period(now + 20 * MS, |_, _| {});
        assert_eq!(held(&c, id(1, 5)), Some(Held::Awaited));
        assert_ne!(c.unresolved_digest(now, now + 20 * MS), 0);
        c.set_processed(Some(now + 20 * MS), None);
        c.follow(Change::Committed(&e), now + 30 * MS);
        assert_eq!(held(&c, id(1, 5)), Some(Held::Unresolved));
    }

    // A restored entry a leader's snapshot covers never commits in this
    // log: the snapshot replaces it. Without the install it stays awaited
    // and degrades every later tick.
    #[test]
    fn an_installed_snapshot_settles_the_entries_it_covers() {
        let mut c = Contact::new(1, Role::Engine, T);
        let now = 100 * MS;
        let covered = stored_entry(id(1, 5), 0, 50 * MS);
        let above = stored_entry(id(1, 7), 0, 400 * MS);
        c.follow(Change::Restored(&covered), now);
        c.follow(Change::Stored(&above), now);
        assert_ne!(c.unresolved_digest(now, now + 20 * MS), 0);
        c.follow(Change::Installed(id(1, 6)), now + 10 * MS);
        assert_eq!(held(&c, id(1, 5)), None);
        assert_eq!(c.unresolved_digest(now, now + 20 * MS), 0);
        assert_eq!(held(&c, id(1, 7)), Some(Held::Awaited));
        assert_eq!(c.last_committed(), Some(id(1, 6)));
    }

    // A joiner learns the rank order and the timing from the snapshot it
    // installs; without them it ranks first under every order and keeps
    // the timing it started with.
    #[test]
    fn a_restored_snapshot_gives_the_rank_order_and_the_timing() {
        let raised = Timing { w: 12 * MS, ..T };
        let observed = crate::observe::Observed {
            timing: vec![(50 * MS, raised)],
            baselines: vec![(40 * MS, named(&[3, 1, 2])), (90 * MS, named(&[2, 3, 1]))],
            ..Default::default()
        };
        let mut c = Contact::new(1, Role::Engine, T);
        assert_eq!(c.rank(60 * MS), 0);
        c.restore(&observed);
        assert_eq!(
            [c.rank(30 * MS), c.rank(60 * MS), c.rank(90 * MS)],
            [0, 1, 2]
        );
        assert_eq!([c.timing(40 * MS), c.timing(50 * MS)], [T, raised]);
    }

    // A voter that joined by a snapshot cut after a `Restart` never
    // decodes the entry: the restored state raises its stamping floor to
    // the start, so as leader it stamps no command before the start tick.
    #[test]
    fn a_restored_restart_raises_the_stamping_floor_to_its_start() {
        let observed = crate::observe::Observed {
            restarted: Some((crate::restart::Cause::MajorityLost, 0, 500 * MS)),
            ..Default::default()
        };
        let mut c = Contact::new(1, Role::Engine, T);
        c.restore(&observed);
        assert_eq!(c.floor(), Some(500 * MS));
    }

    // A restored `Restart` holds the leader's commands, before its start
    // and after it, until an engine peer it hears reports itself built.
    #[test]
    fn a_restored_restart_holds_until_an_engine_peer_reports_itself_built() {
        let observed = crate::observe::Observed {
            restarted: Some((crate::restart::Cause::MajorityLost, 0, 500 * MS)),
            ..Default::default()
        };
        let mut c = Contact::new(1, Role::Engine, T);
        c.set_config(config(&[&[1, 2, 3]]), &[]);
        c.restore(&observed);
        assert!(c.restart_unbuilt(400 * MS), "before its start");
        assert!(c.restart_unbuilt(600 * MS), "after it");
        let built = |seq| {
            let mut r = report(2, seq, &[], None);
            r.own.role = Role::Engine;
            r.own.built = true;
            r
        };
        // The old group's engine, built before the start.
        c.fold(&built(1), 400 * MS, 400 * MS);
        assert!(c.restart_unbuilt(400 * MS), "built before the start");
        c.set_built(true, false);
        assert!(c.restart_unbuilt(450 * MS), "this voter, before the start");
        c.set_built(false, false);
        c.fold(&built(2), 600 * MS, 600 * MS);
        assert!(!c.restart_unbuilt(600 * MS), "an engine peer built since");
    }

    // An order committed above the snapshot reaches the core before the
    // caller may get to restore. Learned past its deadline, it ranks this
    // voter last, and a restore that holds the same order keeps that.
    #[test]
    fn a_restore_after_a_late_commit_keeps_the_order_late() {
        use crate::entry::{Body, Entry};
        const AT: u64 = 90 * MS;
        let order = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::Baseline {
                order: vec![2, 1, 3],
                key: [0; 32],
                versions: Default::default(),
                apply_ns: AT,
            },
        };
        let raft = openraft::Entry::<crate::TypeConfig> {
            log_id: id(1, 7),
            payload: EntryPayload::Normal(order.encode().unwrap()),
        };
        let mut c = Contact::new(1, Role::Engine, T);
        c.follow(Change::Committed(&raft), AT);
        assert_eq!(c.rank(AT), 3, "learned late");
        c.restore(&crate::observe::Observed {
            baselines: vec![(40 * MS, named(&[1, 2, 3])), (AT, named(&[2, 1, 3]))],
            ..Default::default()
        });
        assert_eq!([c.rank(40 * MS), c.rank(AT)], [0, 3]);
    }

    // A snapshot replaces the function state: a diverged voter installing
    // one is no longer diverged, and stays withdrawn until it resumes.
    #[test]
    fn installing_a_snapshot_ends_a_divergence() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.diverge();
        c.installed(id(1, 9));
        assert!(!c.diverged());
        assert_eq!(c.withdrawn(), Some(0));
        c.resume();
        assert_eq!(c.withdrawn(), None);
    }

    // A joiner missing its signal state diverges on each tick it decides.
    // Taking the set's state replayed ends that and withdraws the voter,
    // whether or not it decided a tick before: it resumes on a matching
    // unit as after an install.
    #[test]
    fn taking_a_replayed_state_ends_a_divergence() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.set_built(false, false);
        c.diverge();
        c.took_state();
        assert!(!c.diverged());
        assert!(c.built() && !c.own.diverged);
        assert_eq!(c.withdrawn(), Some(0));
        c.resume();
        assert_eq!(c.withdrawn(), None);
        let mut c = Contact::new(1, Role::Engine, T);
        c.set_built(false, false);
        c.took_state();
        assert_eq!(c.withdrawn(), Some(0));
    }

    // A divergence found after the hand-off is the voter's own and stays:
    // taking the state ends only the one its missing state caused.
    #[test]
    fn a_divergence_after_taking_the_state_is_kept() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.set_built(false, false);
        c.took_state();
        c.diverge();
        c.resume();
        assert!(c.diverged());
        assert_eq!(c.withdrawn(), Some(0));
    }

    // Six orders restored into four slots: the newest four stay, and an
    // order older than all four held is skipped, whichever comes first.
    #[test]
    fn a_restore_past_four_orders_keeps_the_newest_four() {
        let mut c = Contact::new(1, Role::Engine, T);
        let orders: Vec<_> = (1..=6u64).map(|i| (i * 10 * MS, named(&[i, 1]))).collect();
        c.restore(&crate::observe::Observed {
            baselines: orders.clone(),
            ..Default::default()
        });
        let ranks = |c: &Contact| (1..=6u64).map(|i| c.rank(i * 10 * MS)).collect::<Vec<_>>();
        // Before 30 ms no order held applies: rank 0.
        assert_eq!(ranks(&c), [0, 0, 1, 1, 1, 1]);
        let mut late_first = Contact::new(1, Role::Engine, T);
        let newest: Vec<_> = orders[2..].to_vec();
        late_first.restore(&crate::observe::Observed {
            baselines: newest,
            ..Default::default()
        });
        late_first.restore(&crate::observe::Observed {
            baselines: orders[..2].to_vec(),
            ..Default::default()
        });
        assert_eq!(ranks(&late_first), ranks(&c));
        assert_eq!(c.baselines.len(), 4);
        assert_eq!(c.baselines[0].at, 30 * MS);
    }

    fn keyed(order: &[NodeId], key: u8, at: u64) -> openraft::Entry<crate::TypeConfig> {
        use crate::entry::{Body, Entry};
        let e = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::Baseline {
                order: order.to_vec(),
                key: [key; 32],
                versions: Default::default(),
                apply_ns: at,
            },
        };
        openraft::Entry {
            log_id: id(1, at / MS),
            payload: EntryPayload::Normal(e.encode().unwrap()),
        }
    }

    // A voter of another key than the baseline's is mismatched from the
    // naming's apply point; a naming of its own key ends that.
    #[test]
    fn a_voter_is_mismatched_while_the_baseline_has_another_key() {
        let mut c = Contact::new(1, Role::Engine, T);
        assert!(!c.version_mismatch(0), "no key, no mismatch");
        c.set_identity([1; 32], Default::default(), [7; 32]);
        c.follow(Change::Committed(&keyed(&[2, 1], 2, 40 * MS)), 0);
        assert!(!c.version_mismatch(40 * MS - 1));
        assert!(c.version_mismatch(40 * MS));
        c.follow(Change::Committed(&keyed(&[1, 2], 1, 80 * MS)), 0);
        assert!(!c.version_mismatch(80 * MS));
    }

    // The leader orders no client command while a member reports another
    // config hash; a silent one counts for nothing.
    #[test]
    fn a_member_reporting_another_config_hash_is_a_mismatch_while_heard() {
        let mut cs = mesh(3);
        for (i, c) in cs.iter_mut().enumerate() {
            let hash = if i == 2 { [9; 32] } else { [7; 32] };
            c.set_identity([1; 32], Default::default(), hash);
        }
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert!(cs[0].config_mismatch(20 * MS));
        assert!(!cs[0].config_mismatch(200 * MS), "silent");
        let mut same = mesh(3);
        for c in &mut same {
            c.set_identity([1; 32], Default::default(), [7; 32]);
        }
        rounds(&mut same, 0, 20 * MS, &[]);
        assert!(!same[0].config_mismatch(20 * MS));
    }

    // A learner is judged by its own report: one of another config hash,
    // or one not heard, does not report the leader's; a witness reports
    // none and is judged by its role.
    #[test]
    fn each_voter_is_judged_by_the_config_hash_it_reports() {
        let mut cs = mesh(3);
        cs[0].set_config_hash([7; 32]);
        cs[1].set_config_hash([7; 32]);
        cs[2].set_config_hash([9; 32]);
        assert!(!cs[0].same_config(3), "not heard");
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert!(cs[0].same_config(2));
        assert!(!cs[0].same_config(3));
        let mut witnessed = mesh(3);
        witnessed[0].set_config_hash([7; 32]);
        witnessed[2] = Contact::new(3, Role::Witness, T);
        witnessed[2].set_config(config(&[&[1, 2, 3]]), &[]);
        rounds(&mut witnessed, 0, 20 * MS, &[]);
        assert!(witnessed[0].same_config(3));
        assert!(!witnessed[0].same_config(2), "no config hash reported");
    }

    // Only a voter heard reporting a config hash, other than the one this
    // voter has, is configured otherwise: one of the same hash, a witness,
    // one not heard, and any while this voter has none, are not.
    #[test]
    fn only_a_heard_voter_of_another_config_hash_is_configured_otherwise() {
        let mut cs = mesh(3);
        cs[0].set_config_hash([7; 32]);
        cs[1].set_config_hash([7; 32]);
        cs[2].set_config_hash([9; 32]);
        assert!(!cs[0].other_config(3), "not heard");
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert!(!cs[0].other_config(2));
        assert!(cs[0].other_config(3));
        let mut unset = mesh(2);
        unset[1].set_config_hash([9; 32]);
        rounds(&mut unset, 0, 20 * MS, &[]);
        assert!(!unset[0].other_config(2), "no config hash of its own");
        let mut none = mesh(2);
        none[0].set_config_hash([7; 32]);
        rounds(&mut none, 0, 20 * MS, &[]);
        assert!(none[0].other_config(2), "an engine reporting none");
        let mut witnessed = mesh(3);
        witnessed[0].set_config_hash([7; 32]);
        witnessed[2] = Contact::new(3, Role::Witness, T);
        witnessed[2].set_config(config(&[&[1, 2, 3]]), &[]);
        rounds(&mut witnessed, 0, 20 * MS, &[]);
        assert!(!witnessed[0].other_config(3), "a witness reports none");
    }

    // A leader asked to swap a slot's later incarnation in before it heard
    // that incarnation's report waits for it: only the report says whether
    // the incarnation is configured as the leader is.
    #[test]
    fn a_later_incarnation_is_swappable_once_heard_with_the_leaders_hash() {
        let mut cs = mesh(3);
        cs[0].set_config_hash([7; 32]);
        cs[1].set_config_hash([7; 32]);
        cs[2].set_config_hash([9; 32]);
        assert!(!cs[0].swappable(2), "not heard yet");
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert!(cs[0].swappable(2));
        assert!(!cs[0].swappable(3), "another config hash");
        let mut witnessed = mesh(3);
        witnessed[0].set_config_hash([7; 32]);
        witnessed[2] = Contact::new(3, Role::Witness, T);
        witnessed[2].set_config(config(&[&[1, 2, 3]]), &[]);
        rounds(&mut witnessed, 0, 20 * MS, &[]);
        assert!(witnessed[0].swappable(3), "a witness");
    }

    const VIDEO: crate::baseline::Splice = crate::baseline::Splice {
        output: 0,
        rate: match mfdk_time::Rate::new(50, 1) {
            Some(r) => r,
            None => panic!(),
        },
        ticks: 1,
    };

    // A named baseline that withholds from the naming's apply point, or
    // has not processed its first unit from P once a counted replica
    // processed past its start bound, is stalled; one that commits is
    // not. P is the first grain at or after the apply point, here 20 ms
    // for a naming at 10 ms, so the bound is 40 + D + w + L = 98 ms.
    #[test]
    fn a_baseline_committing_nothing_past_its_start_bound_is_stalled() {
        const AT: u64 = 10 * MS;
        let math = mfdk_time::Harness;
        let lead = 40 * MS;
        let bound = 40 * MS + T.d + T.w + lead;
        let current = |c: &Contact, now| c.current(&math, &[VIDEO], lead, now).unwrap();
        let named_set = || {
            let mut cs = mesh(3);
            for c in &mut cs {
                c.set_built(true, false);
                c.follow(Change::Committed(&keyed(&[2, 1, 3], 1, AT)), 0);
            }
            cs
        };
        let mut cs = named_set();
        cs[1].set_processed(Some(bound - 1), None);
        rounds(&mut cs, 0, 20 * MS, &[]);
        let (named, silent, stalled) = current(&cs[0], 20 * MS);
        assert_eq!(
            (named.order, silent, stalled),
            (vec![2, 1, 3], false, false)
        );
        // The baseline withdrew at the apply point: withheld for a cause.
        cs[1].withdraw(AT);
        rounds(&mut cs, 22 * MS, 40 * MS, &[]);
        assert!(current(&cs[0], 40 * MS).2);
        // The leader processed past the start bound while the baseline
        // processed nothing; the apply point plus one unit, D, w and L
        // is not the bound.
        let mut cs = named_set();
        cs[0].set_processed(Some(AT + 20 * MS + T.d + T.w + lead), None);
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert!(!current(&cs[0], 20 * MS).2);
        cs[0].set_processed(Some(bound), None);
        assert!(current(&cs[0], 20 * MS).2);
        // A baseline whose ticks stopped before P while it still reports
        // does not count as committing.
        cs[1].set_processed(Some(AT), None);
        rounds(&mut cs, 22 * MS, 40 * MS, &[]);
        assert!(current(&cs[0], 40 * MS).2, "stuck");
        cs[1].set_processed(Some(bound), None);
        rounds(&mut cs, 42 * MS, 60 * MS, &[]);
        assert!(!current(&cs[0], 60 * MS).2, "it commits");
        let candidates = cs[0].candidates(60 * MS);
        assert_eq!(
            candidates.iter().map(|c| c.id).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert!(candidates[1].committing && !candidates[2].committing);
    }

    // The start bound lapses on any counted replica's processed end,
    // whatever its clock: with every clock unverified, so that nobody
    // commits, the baseline still stalls.
    #[test]
    fn a_start_bound_lapses_with_every_clock_unverified() {
        const AT: u64 = 10 * MS;
        let math = mfdk_time::Harness;
        let lead = 40 * MS;
        let bound = 40 * MS + T.d + T.w + lead;
        let mut cs = mesh(3);
        for c in &mut cs {
            c.set_built(true, false);
            c.follow(Change::Committed(&keyed(&[2, 1, 3], 1, AT)), 0);
        }
        rounds(&mut cs, 0, 20 * MS, &[]);
        let unverified = |cs: &mut [Contact], now| {
            for c in cs.iter_mut() {
                c.clock_step(now);
            }
            round(cs, now + PERIOD, &[]);
            assert!(cs.iter().all(|c| !c.clock_verified(now + PERIOD)));
        };
        let stalled = |c: &Contact, now| c.current(&math, &[VIDEO], lead, now).unwrap().2;
        cs[2].set_processed(Some(bound - 1), None);
        unverified(&mut cs, 20 * MS);
        assert!(!stalled(&cs[0], 20 * MS + PERIOD), "not past the bound");
        cs[2].set_processed(Some(bound), None);
        unverified(&mut cs, 30 * MS);
        assert!(stalled(&cs[0], 30 * MS + PERIOD));
    }

    // A committed run naming the baseline's silence counts while its
    // sender is heard and the run reaches P; a run from before P, or the
    // last report of a voter now held silent, renames nothing.
    #[test]
    fn only_a_heard_peers_run_from_p_names_the_baseline_silent() {
        let math = mfdk_time::Harness;
        let mut cs = mesh(3);
        for c in &mut cs {
            c.follow(Change::Committed(&keyed(&[1, 2, 3], 1, 40 * MS)), 0);
        }
        let tick = |index: u64| Tick {
            output: 0,
            index,
            start: index * 20 * MS,
            end: (index + 1) * 20 * MS,
            due: (index + 1) * 20 * MS + 10 * MS,
        };
        let on_silence_of_1 = || Ids::from_slice(&[1]).unwrap();
        let silent = |c: &Contact, now| c.current(&math, &[VIDEO], 0, now).unwrap().1;
        cs[1].set_status(&tick(1), Kind::Committed, 0, 1, on_silence_of_1(), u64::MAX);
        rounds(&mut cs, 0, 40 * MS, &[]);
        assert!(!silent(&cs[2], 40 * MS), "tick 1 starts before P");
        cs[1].set_status(&tick(2), Kind::Committed, 0, 1, on_silence_of_1(), u64::MAX);
        rounds(&mut cs, 42 * MS, 60 * MS, &[]);
        assert!(silent(&cs[2], 60 * MS));
        let gone = [(2, 1), (2, 3), (1, 2), (3, 2)];
        rounds(&mut cs, 62 * MS, 300 * MS, &gone);
        assert!(!silent(&cs[2], 300 * MS), "2 departed");
    }

    // An engine that processed no tick yet can still apply an entry at any
    // point, and a witness fixes none.
    #[test]
    fn an_engine_that_processed_no_tick_is_past_no_point() {
        let mut cs = mesh(2);
        cs[0].set_processed(Some(A), None);
        round(&mut cs, 0, &[]);
        assert!(!cs[0].processed_past(A, 0), "2 processed nothing");
        cs[1].set_processed(Some(A), None);
        round(&mut cs, PERIOD, &[]);
        assert!(cs[0].processed_past(A, PERIOD));
        let witness = Contact::new(3, Role::Witness, T);
        assert!(!witness.processed_past(0, 0));
    }
}

#[cfg(test)]
mod departures {
    use super::*;
    use crate::depart::{Class, Departure};

    const MS: u64 = 1_000_000;
    const T: Timing = Timing {
        w: 8 * MS,
        g: 6 * MS,
        d: 10 * MS,
        m: 0,
        cap: 80 * MS,
    };

    /// Voters 1 to 3, `witness` the witness if any, in contact up to
    /// `until`, each report from a voter of `cut` lost.
    fn mesh(witness: Option<NodeId>) -> std::vec::Vec<Contact> {
        let mut config = Config::default();
        config
            .sets
            .push(Fixed::from_slice(&[1, 2, 3]).unwrap())
            .unwrap();
        (1..=3)
            .map(|me| {
                let role = if Some(me) == witness {
                    Role::Witness
                } else {
                    Role::Engine
                };
                let mut c = Contact::new(me, role, T);
                c.set_config(config.clone(), &[]);
                c
            })
            .collect()
    }

    fn rounds(cs: &mut [Contact], from: u64, until: u64, cut: &[NodeId]) {
        for now in (from..=until).step_by(PERIOD as usize) {
            let mut sent = std::vec::Vec::new();
            for c in cs.iter_mut() {
                c.period(now, |to, r| sent.push((to, r.clone())));
            }
            for (to, r) in sent {
                if !cut.contains(&r.from) {
                    cs[to as usize - 1].fold(&r, now, now);
                }
            }
        }
    }

    fn id(index: u64) -> LogId<NodeId> {
        LogId::new(openraft::CommittedLeaderId::new(1, 1), index)
    }

    fn departure(voter: NodeId, class: Class) -> Departure {
        Departure {
            voter,
            class,
            apply_ns: 0,
        }
    }

    fn built(cs: &mut [Contact]) {
        let versions = crate::report::Versions::default();
        for c in cs.iter_mut() {
            c.set_identity([0; 32], versions, [0; 32]);
            c.set_built(true, false);
            c.set_processed(Some(MS), None);
        }
    }

    // At 2 + W a diverged engine beside an engine that commits resyncs: the
    // witness commits nothing but votes, so with it the set keeps its
    // quorum while the engine is gone.
    #[test]
    fn a_diverged_engine_resyncs_at_2_plus_w() {
        let mut cs = mesh(Some(3));
        built(&mut cs);
        rounds(&mut cs, 0, 20 * MS, &[]);
        cs[1].diverge();
        rounds(&mut cs, 22 * MS, 40 * MS, &[]);
        assert!(cs[1].ask_resync(40 * MS));
        rounds(&mut cs, 42 * MS, 60 * MS, &[]);
        assert_eq!(cs[0].grant(60 * MS, &[]), [(2, Class::Resync)]);
    }

    // At 2 + W with engine 2 diverged and engine 1 departing for a roll,
    // the roll's Departure commits first, on the leader's view and the
    // witness's alike, and the resync waits until that slot's new
    // incarnation is swapped in: past the gate's bound the roll would
    // leave ungated while the resyncing slot was out.
    #[test]
    fn a_roll_goes_before_a_resync() {
        let mut cs = mesh(Some(3));
        built(&mut cs);
        rounds(&mut cs, 0, 20 * MS, &[]);
        cs[1].diverge();
        rounds(&mut cs, 22 * MS, 40 * MS, &[]);
        assert!(cs[1].ask_resync(40 * MS));
        cs[0].depart(Some(Class::Roll), true);
        rounds(&mut cs, 42 * MS, 60 * MS, &[]);
        assert_eq!(cs[0].grant(60 * MS, &[]), [(1, Class::Roll)]);
        assert_eq!(cs[2].grant(60 * MS, &[]), [(1, Class::Roll)]);
        for c in cs.iter_mut() {
            c.note_departure(id(4), departure(1, Class::Roll), true);
        }
        rounds(&mut cs, 62 * MS, 80 * MS, &[1]);
        assert_eq!(cs[2].grant(80 * MS, &[]), [], "1 is out, not swapped");
        let mut swapped = Config::default();
        swapped
            .sets
            .push(Fixed::from_slice(&[2, 3, 4]).unwrap())
            .unwrap();
        cs.push(Contact::new(4, Role::Engine, T));
        for c in cs.iter_mut() {
            c.set_config(swapped.clone(), &[]);
        }
        built(&mut cs);
        rounds(&mut cs, 82 * MS, 100 * MS, &[1]);
        assert_eq!(cs[2].grant(100 * MS, &[]), [(2, Class::Resync)]);
    }

    // At N = 3 with two engines diverged, both ask to resync and the gate
    // passes one: only that one leaves, at its Departure's apply. The
    // other's waits until the first slot's new incarnation is swapped in
    // for the old one.
    #[test]
    fn two_diverged_engines_resync_one_at_a_time() {
        let mut cs = mesh(None);
        built(&mut cs);
        rounds(&mut cs, 0, 20 * MS, &[]);
        cs[1].diverge();
        cs[2].diverge();
        rounds(&mut cs, 22 * MS, 40 * MS, &[]);
        assert!(cs[1].ask_resync(40 * MS) && cs[2].ask_resync(40 * MS));
        assert!(!cs[1].ask_resync(40 * MS), "once");
        rounds(&mut cs, 42 * MS, 60 * MS, &[]);
        assert_eq!(cs[0].grant(60 * MS, &[]), [(2, Class::Resync)]);
        assert_eq!(cs[0].grant(60 * MS, &[(2, Class::Resync)]), []);
        let resync = Departure {
            voter: 2,
            class: Class::Resync,
            apply_ns: 70 * MS,
        };
        for c in cs.iter_mut() {
            c.note_departure(id(4), resync, false);
        }
        assert_eq!(cs[0].grant(60 * MS, &[]), [], "2's is outstanding");
        assert!(!cs[1].resynced(70 * MS), "not committed");
        for c in cs.iter_mut() {
            c.note_departure(id(4), resync, true);
        }
        assert!(!cs[1].resynced(70 * MS - 1), "before its apply");
        assert!(cs[1].resynced(70 * MS) && !cs[2].resynced(70 * MS));
        rounds(&mut cs, 62 * MS, 80 * MS, &[2]);
        assert_eq!(cs[0].grant(80 * MS, &[]), [], "2 is gone, not swapped");
        let mut swapped = Config::default();
        swapped
            .sets
            .push(Fixed::from_slice(&[1, 3, 4]).unwrap())
            .unwrap();
        cs.push(Contact::new(4, Role::Engine, T));
        for c in cs.iter_mut() {
            c.set_config(swapped.clone(), &[]);
        }
        built(&mut cs);
        rounds(&mut cs, 82 * MS, 100 * MS, &[2]);
        assert_eq!(cs[0].grant(100 * MS, &[]), [(3, Class::Resync)]);
    }

    // Two roll departures at once: the lower id passes, the other waits
    // behind it while the leader's grant, its log or the departing voter's
    // report holds it outstanding. An eviction takes no gate.
    #[test]
    fn the_gate_passes_one_roll_at_a_time_and_an_eviction_at_once() {
        let mut cs = mesh(None);
        cs[1].depart(Some(Class::Roll), true);
        cs[2].depart(Some(Class::Roll), true);
        rounds(&mut cs, 0, 20 * MS, &[]);
        let now = 20 * MS;
        assert_eq!(cs[0].grant(now, &[]), [(2, Class::Roll)]);
        assert_eq!(cs[0].grant(now, &[(2, Class::Roll)]), []);
        cs[0].note_departure(id(4), departure(2, Class::Roll), false);
        assert_eq!(cs[0].grant(now, &[]), []);

        let mut cs = mesh(None);
        cs[1].depart(Some(Class::Roll), true);
        cs[1].note_departure(id(4), departure(2, Class::Roll), true);
        cs[2].depart(Some(Class::Roll), true);
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert_eq!(cs[0].grant(now, &[]), [], "2 reports its own committed");

        cs[2].depart(Some(Class::Eviction), false);
        rounds(&mut cs, 22 * MS, 30 * MS, &[]);
        assert_eq!(cs[0].grant(30 * MS, &[]), [(3, Class::Eviction)]);
    }

    // A voter out of contact closes the gate to a roll, which would leave
    // the set without a majority; once it is heard again the roll passes.
    #[test]
    fn the_gate_holds_a_roll_while_a_voter_is_out_of_contact() {
        let mut cs = mesh(None);
        cs[1].depart(Some(Class::Roll), true);
        rounds(&mut cs, 0, 20 * MS, &[]);
        rounds(&mut cs, 22 * MS, 40 * MS, &[3]);
        assert_eq!(cs[0].grant(40 * MS, &[]), []);
        rounds(&mut cs, 42 * MS, 50 * MS, &[]);
        assert_eq!(cs[0].grant(50 * MS, &[]), [(2, Class::Roll)]);
    }

    // The leader's own roll waits while another voter's is pending, though
    // its id is lower, and passes once it is the only one.
    #[test]
    fn the_leaders_own_departure_passes_last() {
        let mut cs = mesh(None);
        cs[0].depart(Some(Class::Roll), true);
        cs[1].depart(Some(Class::Roll), true);
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert_eq!(cs[0].grant(20 * MS, &[]), [(2, Class::Roll)]);
        let mut cs = mesh(None);
        cs[0].depart(Some(Class::Eviction), false);
        cs[1].depart(Some(Class::Roll), true);
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert_eq!(cs[0].grant(20 * MS, &[]), [(2, Class::Roll)]);
        let mut cs = mesh(None);
        cs[0].depart(Some(Class::Roll), true);
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert_eq!(cs[0].grant(20 * MS, &[]), [(1, Class::Roll)]);
    }

    // At 2 + W a witness's roll passes before an engine's pending with it.
    #[test]
    fn the_witness_passes_the_gate_first() {
        let mut cs = mesh(Some(3));
        cs[1].depart(Some(Class::Roll), true);
        cs[2].depart(Some(Class::Roll), true);
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert_eq!(cs[0].grant(20 * MS, &[]), [(3, Class::Roll)]);
    }

    // A stop, all departing and a voter still classifying ask for nothing.
    #[test]
    fn only_a_classified_departure_that_requests_one_is_granted() {
        for class in [None, Some(Class::Stop), Some(Class::AllDeparting)] {
            let mut cs = mesh(None);
            cs[1].depart(class, false);
            rounds(&mut cs, 0, 20 * MS, &[]);
            assert_eq!(cs[0].grant(20 * MS, &[]), [], "{class:?}");
        }
    }

    #[test]
    fn departures_follow_the_log_and_the_configuration() {
        let mut c = mesh(None).remove(0);
        c.depart(Some(Class::ScaleIn), false);
        c.note_departure(id(4), departure(1, Class::ScaleIn), false);
        c.note_departure(id(5), departure(3, Class::ScaleIn), false);
        assert_eq!(c.departure(), Some((0, false)));
        assert!(c.leaving().is_empty());
        c.note_departure(id(4), departure(1, Class::ScaleIn), true);
        assert_eq!(c.departure(), Some((0, true)));
        assert!(c.departing.unwrap().committed);
        assert_eq!(c.leaving(), [1]);
        c.truncated(5);
        c.note_departure(id(6), departure(2, Class::Roll), false);
        c.installed(id(6));
        assert!(c.departures.iter().all(|(_, d, _)| d.voter == 1));
        // Removed from the configuration, it keeps its own Departure, so it
        // withholds from A and leaves once it committed; another voter's
        // goes. A voter scaled in stays leaving, so no leader adds it back.
        c.note_departure(id(7), departure(3, Class::Roll), true);
        c.note_departure(id(8), departure(6, Class::ScaleIn), true);
        let mut config = Config::default();
        config
            .sets
            .push(Fixed::from_slice(&[2, 4, 5]).unwrap())
            .unwrap();
        c.set_config(config, &[]);
        assert_eq!(c.departure(), Some((0, true)));
        assert!(c.departures.iter().all(|(_, d, _)| d.voter == 1));
        assert_eq!(c.leaving(), [1, 6]);
    }

    // An unknown departure, its API unread at SIGTERM, that committed is
    // the leader's to classify: once it scales the voter in, the voter is
    // leaving and no longer unclassified. An uncommitted one is not yet.
    #[test]
    fn a_committed_unknown_departure_is_classified_by_the_leader() {
        let mut c = mesh(None).remove(0);
        c.note_departure(id(4), departure(2, Class::Unknown), false);
        c.note_departure(id(5), departure(3, Class::Unknown), true);
        assert_eq!(c.unclassified(), [3]);
        c.note_departure(id(4), departure(2, Class::Unknown), true);
        assert_eq!(c.unclassified(), [2, 3]);
        c.scale_in(3);
        assert_eq!(c.unclassified(), [2]);
        assert_eq!(c.leaving(), [3]);
    }

    // A diverged engine takes the leadership over from nobody: it commits
    // nothing, so a set it led would stall.
    #[test]
    fn a_diverged_engine_is_no_successor() {
        let mut cs = mesh(None);
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert!(cs[0].successor(2, 20 * MS));
        cs[1].diverge();
        rounds(&mut cs, 22 * MS, 30 * MS, &[]);
        assert!(!cs[0].successor(2, 30 * MS));
        assert!(cs[0].successor(3, 30 * MS));
        // At 2 + W the one test serves a departing engine's hand-over and
        // the witness's alike: neither hands over to a diverged engine.
        let mut cs = mesh(Some(3));
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert!(cs[0].has_successor(20 * MS) && cs[2].has_successor(20 * MS));
        cs[1].diverge();
        rounds(&mut cs, 22 * MS, 30 * MS, &[]);
        assert!(!cs[0].has_successor(30 * MS), "a departing engine leads on");
        assert!(cs[2].has_successor(30 * MS), "the witness has engine 1");
        cs[0].diverge();
        rounds(&mut cs, 32 * MS, 40 * MS, &[]);
        assert!(!cs[2].has_successor(40 * MS), "the witness leads on");
    }

    #[test]
    fn all_departing_successor_and_a_producing_peer_read_the_reports() {
        let mut cs = mesh(None);
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert!(!cs[0].all_departing());
        assert!(cs[0].successor(2, 20 * MS) && !cs[0].successor(1, 20 * MS));
        // Unheard for longer than w but not yet held silent, 2 stays a
        // successor; held silent, it is none.
        let gap = 20 * MS + T.w + 2 * PERIOD;
        assert!(!cs[0].in_contact(2, gap) && cs[0].successor(2, gap));
        assert!(!cs[0].successor(2, 20 * MS + T.silence()));
        assert!(cs[0].has_successor(20 * MS));
        cs[1].depart(None, false);
        rounds(&mut cs, 22 * MS, 30 * MS, &[]);
        assert!(
            !cs[0].successor(2, 30 * MS),
            "a departing engine takes nothing over"
        );
        assert!(!cs[0].all_departing());
        cs[2].depart(None, false);
        rounds(&mut cs, 32 * MS, 40 * MS, &[]);
        assert!(cs[0].all_departing());
        assert!(!cs[0].has_successor(40 * MS));
        assert!(!cs[0].peer_produces(40 * MS));
        // A single voter has nobody departing beside it.
        let mut one = Contact::new(1, Role::Engine, T);
        let mut config = Config::default();
        config.sets.push(Fixed::from_slice(&[1]).unwrap()).unwrap();
        one.set_config(config, &[]);
        assert!(!one.all_departing());
    }

    // At 2 + W an engine's other set is the witness and the witness's an
    // engine; one heard within w counts. At N no voter has another role.
    #[test]
    fn the_other_set_is_a_voter_of_the_other_role_in_contact() {
        let mut cs = mesh(Some(3));
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert!(cs[0].other_set(20 * MS) && cs[2].other_set(20 * MS));
        rounds(&mut cs, 22 * MS, 40 * MS, &[3]);
        assert!(!cs[0].other_set(40 * MS), "the witness out of contact");
        assert!(cs[2].other_set(40 * MS), "the engines still heard");
        let mut n = mesh(None);
        rounds(&mut n, 0, 20 * MS, &[]);
        assert!(!n[0].other_set(20 * MS));
    }

    #[test]
    fn a_producing_peer_commits_and_does_not_depart() {
        let mut cs = mesh(None);
        for c in &mut cs {
            c.set_built(true, false);
            c.set_processed(Some(MS), None);
        }
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert!(cs[0].peer_produces(20 * MS));
        cs[1].depart(Some(Class::Unknown), true);
        cs[2].depart(Some(Class::Unknown), true);
        rounds(&mut cs, 22 * MS, 30 * MS, &[]);
        assert!(!cs[0].peer_produces(30 * MS));
    }

    // A diverged voter resyncs from a peer committing on its own key: one
    // of another key holds a state of another build.
    #[test]
    fn a_committing_donor_commits_on_this_voters_key() {
        let mut cs = mesh(None);
        let versions = crate::report::Versions::default();
        for c in &mut cs {
            c.set_identity([0; 32], versions, [0; 32]);
            c.set_built(true, false);
            c.set_processed(Some(MS), None);
        }
        rounds(&mut cs, 0, 20 * MS, &[]);
        assert!(cs[0].committing_donor(20 * MS));
        cs[0].set_identity([1; 32], versions, [0; 32]);
        rounds(&mut cs, 22 * MS, 30 * MS, &[]);
        assert!(!cs[0].committing_donor(30 * MS), "another key");
        cs[1].set_identity([1; 32], versions, [0; 32]);
        rounds(&mut cs, 32 * MS, 40 * MS, &[]);
        assert!(cs[0].committing_donor(40 * MS));
        cs[1].withdraw(0);
        rounds(&mut cs, 42 * MS, 50 * MS, &[]);
        assert!(!cs[0].committing_donor(50 * MS), "built, not committing");
    }
}
