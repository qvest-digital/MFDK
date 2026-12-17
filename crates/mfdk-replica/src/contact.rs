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
use openraft::{EntryPayload, LogId};

use crate::NodeId;
use crate::report::{
    Config, Echo, Heard, Ids, Kind, Listed, Own, RUNS, Report, Role, Run, SLACK, Slack,
};
use crate::store::Change;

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

/// Samples before a measurement counts.
const MEASURED: u64 = 10_000;

/// p99.99, in parts per million.
const P9999: u64 = 999_900;

/// The set's timing values, in ns: contact window w, clock guard g, hold
/// D, and the lead cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    pub w: u64,
    pub g: u64,
    pub d: u64,
    pub cap: u64,
}

impl Timing {
    /// The apply guard `w + 2g`: an entry's apply deadline is its apply
    /// point less this.
    pub fn guard(&self) -> u64 {
        self.w + 2 * self.g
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
    /// Whether its slack was queued for the reports.
    pub slack_sent: bool,
    /// Whether it was restored at a restart with its apply point passed:
    /// it is awaited until its commit is known, past its deadline too.
    pub restored: bool,
}

/// Counts of samples in buckets of 50 us, the last for 12.8 ms and above.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Histogram {
    buckets: [u64; Self::BUCKETS + 1],
    count: u64,
}

impl Default for Histogram {
    fn default() -> Self {
        Histogram {
            buckets: [0; Self::BUCKETS + 1],
            count: 0,
        }
    }
}

impl Histogram {
    const BUCKET: u64 = 50_000;
    const BUCKETS: usize = 256;

    pub fn record(&mut self, ns: u64) {
        let i = ((ns / Self::BUCKET) as usize).min(Self::BUCKETS);
        self.buckets[i] += 1;
        self.count += 1;
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    /// The upper bound of the bucket holding the `ppm` quantile, in ns, and
    /// `u64::MAX` past the last bound.
    pub fn quantile(&self, ppm: u64) -> Option<u64> {
        let rank = (self.count * ppm).div_ceil(1_000_000).max(1);
        let mut seen = 0;
        for (i, n) in self.buckets.iter().enumerate() {
            seen += n;
            if seen >= rank {
                return Some(if i == Self::BUCKETS {
                    u64::MAX
                } else {
                    (i as u64 + 1) * Self::BUCKET
                });
            }
        }
        None
    }
}

/// The contact measurements: the send jitter J_c, and the round trip to
/// each peer by its role.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub jitter: Histogram,
    pub rtt: Fixed<(NodeId, Role, Histogram), { crate::report::HEARD }>,
}

struct Peer {
    id: NodeId,
    last: Option<Report>,
    /// When `last` arrived.
    rx_at: u64,
    /// The latest instant this replica held the peer silent, once it was
    /// heard again.
    silent_until: Option<u64>,
    /// The highest echo counted as a round trip.
    echoed: u64,
    rtt: Histogram,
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

/// One voter's side of the contact exchange.
pub struct Contact {
    me: NodeId,
    own: Own,
    /// The timing in force from each (apply point, log index), in order.
    timings: Vec<((u64, u64), Timing)>,
    config: Config,
    addressees: Ids,
    seq: u64,
    /// The seq and send time of each report sent, by seq modulo the length.
    sent: Box<[(u64, u64); SENT]>,
    peers: Vec<Peer>,
    /// In (apply point, log index) order.
    known: Vec<Known>,
    committed: Option<LogId<NodeId>>,
    floor: Option<u64>,
    estimate: Option<u64>,
    slack: Fixed<Slack, SLACK>,
    slack_dropped: u64,
    jitter: Histogram,
    ticks: Vec<Status>,
    /// The function state differs from what the log decided: every tick
    /// is withheld until a resync.
    diverged: bool,
    /// The committed rank orders, oldest first: from when each applies,
    /// the order, and whether this voter learned it past its deadline.
    baselines: Fixed<(u64, Ids, bool), 4>,
    /// Slack records the other voters reported, for the leader's lead.
    slack_in: Fixed<(NodeId, Slack), { 2 * SLACK }>,
    out: Box<Report>,
}

impl Contact {
    /// A voter `me` of `role`, under `timing` from the start of the log.
    ///
    /// ```
    /// use mfdk_replica::contact::{Contact, Timing};
    /// use mfdk_replica::report::Role;
    /// let timing = Timing { w: 8_000_000, g: 6_000_000, d: 10_000_000, cap: 80_000_000 };
    /// let contact = Contact::new(1, Role::Engine, timing);
    /// // With no configuration, no tick passes the fence.
    /// assert!(!contact.passed(0, 20_000_000, 30_000_000, 40_000_000));
    /// ```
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
            addressees: Ids::new(),
            seq: 0,
            sent: Box::new([(0, 0); SENT]),
            peers: Vec::with_capacity(crate::report::HEARD),
            known: Vec::with_capacity(KNOWN),
            committed: None,
            floor: None,
            estimate: None,
            slack: Fixed::new(),
            slack_dropped: 0,
            jitter: Histogram::default(),
            ticks: Vec::with_capacity(TICKS),
            diverged: false,
            slack_in: Fixed::new(),
            baselines: Fixed::new(),
            out: Box::default(),
        }
    }

    /// The newest configuration in this voter's log, and its learners. The
    /// voter reports to every other member and learner; excluded from
    /// both, it stops reporting.
    pub fn set_config(&mut self, config: Config, learners: &[NodeId]) {
        let mut to = Ids::new();
        let members = config.sets.iter().flatten().chain(learners);
        for &id in members {
            if id != self.me && !to.contains(&id) {
                let _ = to.push(id);
            }
        }
        if !config.contains(self.me) && !learners.contains(&self.me) {
            to.clear();
        }
        for &id in &to {
            self.peer_mut(id);
        }
        self.addressees = to;
        self.config = config;
    }

    pub fn set_ready(&mut self, ready: bool) {
        self.own.ready = ready;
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
    /// not hold silent, by the `own` of each, with the age of a peer's on
    /// this voter's clock.
    fn counted_own(&self, now: u64) -> impl Iterator<Item = (Own, u64)> + '_ {
        let peers = self.peers.iter().filter_map(move |p| {
            let r = p.last.as_ref()?;
            let engine = r.own.role == Role::Engine && !self.silent(p.id, now);
            engine.then_some((r.own, now.saturating_sub(p.rx_at)))
        });
        std::iter::once((self.own, 0)).chain(peers)
    }

    /// E: the most advanced processed end of a counted engine, each aged by
    /// the time since its report arrived. Only this voter's clock enters
    /// it, so the leader's clock offset does not move it.
    pub fn estimate(&self, now: u64) -> Option<u64> {
        self.counted_own(now)
            .filter_map(|(own, age)| own.processed.map(|p| p.saturating_add(age)))
            .max()
    }

    /// Whether every counted engine, this voter included, processed past
    /// `t`: each has fixed whether its state applies an entry at `t`. One
    /// that processed no tick yet has not, and neither has a witness.
    pub fn processed_past(&self, t: u64, now: u64) -> bool {
        self.counted_own(now)
            .all(|(own, _)| own.processed.is_some_and(|p| p >= t))
    }

    /// L_build: the slowest counted engine's p99.99 build time.
    pub fn build_lead(&self, now: u64) -> u64 {
        self.counted_own(now)
            .filter_map(|(own, _)| own.build_ns)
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

    /// Records how late the period that builds the next reports started.
    pub fn record_jitter(&mut self, ns: u64) {
        self.jitter.record(ns);
    }

    fn timing_at(&self, key: (u64, u64)) -> Timing {
        let i = self.timings.partition_point(|(k, _)| *k <= key);
        self.timings[i.max(1) - 1].1
    }

    /// The timing in force for a tick that starts at `start`.
    pub fn timing(&self, start: u64) -> Timing {
        self.timing_at((start, u64::MAX))
    }

    fn deadline(&self, k: &Known) -> u64 {
        let guard = self.timing_at((k.apply_ns, k.log_id.index)).guard();
        k.apply_ns.saturating_sub(guard)
    }

    /// Every awaited entry whose apply deadline is not after `now` becomes
    /// unresolved, but for a restored one. Each note below calls it first,
    /// so knowledge taken at `now` never counts as taken before a deadline
    /// at or before `now`.
    fn expire(&mut self, now: u64) {
        for i in 0..self.known.len() {
            let k = self.known[i];
            if k.held == Held::Awaited && !k.restored && now >= self.deadline(&k) {
                self.known[i].held = Held::Unresolved;
            }
        }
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
            slack_sent: false,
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
        if !self.known[i].slack_sent {
            self.known[i].slack_sent = true;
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
        self.known[i].stored = true;
        self.known[i].raise = raise;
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
    /// no tick since the restart, and as unresolved otherwise.
    pub fn follow(&mut self, change: Change<'_>, now: u64) {
        match change {
            Change::Truncated(from) => self.truncated(from),
            Change::Held(entry) => {
                self.decode(entry);
            }
            Change::Stored(entry) => {
                if let Some(a) = self.decode(entry).and_then(|e| e.body.apply_min()) {
                    self.stored(entry.log_id, a, None, now);
                }
            }
            Change::Restored(entry) => {
                if let Some(a) = self.decode(entry).and_then(|e| e.body.apply_min()) {
                    self.stored(entry.log_id, a, None, now);
                    if a <= now {
                        let i = self.learn(entry.log_id, a, now);
                        self.known[i].held = Held::Awaited;
                        self.known[i].restored = true;
                    }
                }
            }
            Change::Committed(entry) => {
                let decoded = self.decode(entry);
                if let Some(crate::entry::Body::Decide { index, .. }) =
                    decoded.as_ref().map(|e| &e.body)
                {
                    self.known.retain(|k| k.log_id.index != *index);
                }
                let apply = decoded.as_ref().and_then(|e| e.body.apply_min());
                match apply {
                    Some(a) => self.committed(entry.log_id, a, None, now),
                    None => self.note_commit(entry.log_id),
                }
                if let Some(crate::entry::Body::Baseline { order, apply_ns }) =
                    decoded.map(|e| e.body)
                {
                    let late = self
                        .known
                        .iter()
                        .any(|k| k.log_id == entry.log_id && k.held != Held::InTime);
                    if self.baselines.is_full() {
                        self.baselines.remove(0);
                    }
                    let order =
                        Fixed::from_slice(&order[..order.len().min(crate::report::MEMBERS * 2)]);
                    let _ = self
                        .baselines
                        .push((apply_ns, order.unwrap_or_default(), late));
                }
            }
        }
    }

    /// Decodes a command entry and raises the stamping floor to its own.
    fn decode(
        &mut self,
        entry: &openraft::Entry<crate::TypeConfig>,
    ) -> Option<crate::entry::Entry> {
        let EntryPayload::Normal(body) = &entry.payload else {
            return None;
        };
        let e = crate::entry::Entry::decode(body).ok()?;
        self.raise_floor(e.floor_ns);
        Some(e)
    }

    /// This voter's log dropped its entries from index `from` on, to take a
    /// new leader's. The entries it stored there are no longer listed: a
    /// commit index another voter learns covers only what this log holds.
    /// Called before the entries that replace them are stored or
    /// committed.
    pub fn truncated(&mut self, from: u64) {
        self.known.retain(|k| !(k.stored && k.log_id.index >= from));
    }

    /// Folds a report that arrived at `received_at` into what this voter
    /// knows, judged at the later of `received_at` and `now`. A report not
    /// newer than the sender's last one is ignored.
    pub fn fold(&mut self, report: &Report, received_at: u64, now: u64) {
        let now = now.max(received_at);
        self.expire(now);
        if report.from == self.me {
            return;
        }
        let silence = self.timing(now).silence();
        let sent_at = self.sent_at(report.echo.map_or(0, |e| e.seq));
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
        if let (Some(echo), Some(t1)) = (report.echo, sent_at)
            && echo.seq > peer.echoed
        {
            // Four timestamps: sent here, received there, sent there,
            // received here.
            let away = received_at.saturating_sub(t1);
            let held = report.sent_at.saturating_sub(echo.received_at);
            peer.rtt.record(away.saturating_sub(held));
            peer.echoed = echo.seq;
        }
        peer.rx_at = received_at;
        peer.last = Some(report.clone());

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
                    last: None,
                    rx_at: 0,
                    silent_until: None,
                    echoed: 0,
                    rtt: Histogram::default(),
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
        let w = self.timing(now).w;
        let heard = |v: NodeId| {
            v == self.me
                || self
                    .peer(v)
                    .is_some_and(|p| p.last.is_some() && p.rx_at + w > now)
        };
        !self.config.sets.is_empty()
            && self
                .config
                .sets
                .iter()
                .all(|set| 2 * set.iter().filter(|&&v| heard(v)).count() > set.len())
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
        let same = |s: &&mut Status| s.output == tick.output && s.index == tick.index;
        match self.ticks.iter_mut().find(same) {
            Some(s) => *s = status,
            None => self.ticks.push(status),
        }
    }

    /// Withdraws this voter from the tick starting at `from` on, every
    /// output alike: from then it commits only through on evidence.
    pub fn withdraw(&mut self, from: u64) {
        self.own.withdrawn = Some(self.own.withdrawn.map_or(from, |w| w.min(from)));
    }

    /// Ends a withdrawal, at a unit boundary the caller chose; a diverged
    /// voter stays withdrawn.
    pub fn resume(&mut self) {
        if !self.diverged {
            self.own.withdrawn = None;
        }
    }

    /// The function state differs from what the log decided: the voter
    /// withdraws, and withholds every tick it has not decided yet until a
    /// resync replaces its state.
    pub fn diverge(&mut self) {
        self.withdraw(0);
        self.diverged = true;
    }

    pub fn diverged(&self) -> bool {
        self.diverged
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

    /// This voter's rank for a tick starting at `t`, under the order
    /// committed last that applies by then; 0 before any.
    pub fn rank(&self, t: u64) -> u8 {
        match self.baseline_at(t) {
            Some((_, order, late)) => crate::baseline::rank(order, self.me, *late),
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
            && self.baseline_at(t).is_some_and(|(at, order, late)| {
                *at >= w && !late && order.first() == Some(&self.me)
            })
    }

    fn baseline_at(&self, t: u64) -> Option<&(u64, Ids, bool)> {
        self.baselines.iter().rev().find(|(at, _, _)| *at <= t)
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
    /// and 2 ms. A witness's round trips never count, and a witness
    /// requires none.
    pub fn required_w(&self, now: u64) -> Option<u64> {
        if self.own.role == Role::Witness || self.jitter.count() < MEASURED {
            return None;
        }
        let rtt = self
            .peers
            .iter()
            .filter(|p| !self.silent(p.id, now) && p.rtt.count() >= MEASURED)
            .filter(|p| p.last.as_ref().is_some_and(|r| r.own.role == Role::Engine))
            .filter_map(|p| p.rtt.quantile(P9999))
            .max()?;
        let jitter = self.jitter.quantile(P9999)?;
        Some(
            (2 * PERIOD + 2_000_000)
                .saturating_add(rtt)
                .saturating_add(jitter),
        )
    }

    pub fn stats(&self, into: &mut Stats) {
        into.jitter.clone_from(&self.jitter);
        into.rtt.clear();
        for p in &self.peers {
            let role = p.last.as_ref().map_or(Role::Engine, |r| r.own.role);
            if into.rtt.push((p.id, role, Histogram::default())).is_ok() {
                into.rtt.last_mut().unwrap().2.clone_from(&p.rtt);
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
        let required_w = self.required_w(now);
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
        out.own = Own {
            required_w,
            ..self.own
        };
        out.unresolved.clear();
        for k in self.known.iter().filter(|k| k.held == Held::Unresolved) {
            if out.unresolved.push(k.log_id.index).is_err() {
                break;
            }
        }
        self.ticks.retain(|s| s.until >= now);
        runs(&mut self.ticks, &mut out.status);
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
        cap: 80 * MS,
    };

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

    /// Voters 1..=n in one configuration.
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

    #[test]
    fn a_commit_known_at_the_deadline_leaves_the_entry_unresolved() {
        let mut c = Contact::new(1, Role::Engine, T);
        c.stored(id(1, 5), A, None, 10 * MS);
        c.committed(id(1, 5), A, None, DEADLINE);
        assert_eq!(held(&c, id(1, 5)), Some(Held::Unresolved));
        assert!(c.unresolved_through(A, DEADLINE));
        assert!(!c.unresolved_through(A - 1, DEADLINE));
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
        round(&mut cs, 0, &[]);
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

    /// `rtt` round trips from 1 to a peer of `role`, and as many periods of
    /// jitter.
    fn measured(role: Role, rtt: u64) -> Contact {
        let mut c = Contact::new(1, Role::Engine, T);
        c.set_config(config(&[&[1, 2, 3]]), &[]);
        for i in 0..MEASURED {
            let now = i * PERIOD;
            c.record_jitter(0);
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
        let now = MEASURED * PERIOD;
        let fast = measured(Role::Engine, 100_000).required_w(now).unwrap();
        assert_eq!(fast, 2 * PERIOD + 2 * MS + 150_000 + 50_000);
        let slow = 5 * MS;
        let raised = measured(Role::Engine, slow).required_w(now).unwrap();
        assert_eq!(raised, 2 * PERIOD + 2 * MS + slow + 50_000 + 50_000);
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

    #[test]
    fn a_histogram_quantile_is_its_bucket_bound() {
        let mut h = Histogram::default();
        assert_eq!(h.quantile(P9999), None);
        for _ in 0..9_999 {
            h.record(10_000);
        }
        h.record(20 * MS);
        assert_eq!(h.quantile(P9999), Some(50_000));
        h.record(20 * MS);
        assert_eq!(h.quantile(P9999), Some(u64::MAX));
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
