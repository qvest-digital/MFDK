//! A deterministic simulation of the contact fence and the apply deadline.
//!
//! Voters run the real [`Contact`] core of `mfdk-replica`. Everything else
//! is a model driven by one seeded generator on a stepped clock: each
//! voter's TAI clock is true time plus a fixed offset, reports and log
//! messages cross with random delays, and parts of a voter stall. Voter 0
//! leads the log: it stamps entries at or above a floor that only grows, a
//! majority's store commits them, and followers learn the commit with the
//! next append or from reports. A case can script one leader change: the
//! new leader's term opens with an entry without an apply point, and a
//! follower whose log differs drops its entries from there.
//!
//! Each engine voter decides every tick of one output with the real
//! [`withhold::step`]: it commits a fenced tick that nothing degraded,
//! holds one that an unresolved entry or an entry missing its body
//! degrades, and commits that one through only on the other voters'
//! statuses. A voter whose clock is not within g withholds. By default a
//! voter's clock counts as within g while its offset from true time is,
//! so offsets reach 2g between voters, the bound the fence must hold to;
//! a case can take the contact core's own clock verification instead. A
//! case can cut the reports of one link.
//!
//! A case can have one voter install the leader's snapshot: it takes the
//! leader's state, the entries the leader applied and those still pending,
//! and its contact core settles every entry the snapshot covers. It decides
//! no tick while it installs, then resumes in shadow at the leader's next
//! tick. Every engine then hashes its state at each tick as a whole unit,
//! so the installed voter ends shadow on the first unit equal to the
//! committers'.
//!
//! A case can make the component class 3: each engine also folds every
//! tick's state into a signal state, which its units and content hash, and
//! which no snapshot holds. The installing voter then takes a core from
//! the donor its contact core names and hands off once a modelled replay
//! caught up, judged at the case's speed under the real join budget. A
//! case can give the joiner's own snapshots a steady period: one that
//! comes due ends the attempt holding the purges, and the model takes it
//! at once. After a replay judged too slow or a snapshot that came due,
//! the voter seeds again when the real `Attempts` say. The model folds
//! the joiner's own states of the ticks since, which equal the donor's
//! because the install restored the product state. It does not run
//! `Replay`: the seed, the apply order, the waits and the purge hold are
//! tested in `mfdk-replica`.
//! The content of a tick is the entries held in time up to it; an
//! unresolved entry is left out. The run reports every tick two voters
//! committed with different content.

use std::collections::BTreeMap;

use mfdk_replica::NodeId;
use mfdk_replica::contact::{Contact, Held, Known, PERIOD, Tick, Timing};
use mfdk_replica::join::{Attempts, Budget, CoreRequest, Failed, Pace, Retry};
use mfdk_replica::report::{Config, Report, Role, UnitRecord};
use mfdk_replica::withhold::{self, Computed, Decision};
use openraft::{CommittedLeaderId, LogId};

pub const MS: u64 = 1_000_000;
const STEP: u64 = 100_000;
/// True time starts here, so no clock offset reaches below zero.
const ORIGIN: u64 = 10_000 * MS;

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
    /// All of the above, and decides no tick.
    Process,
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
/// take a new term, which the first of them leads. The case keeps the
/// election legal: they are a majority, and none has a log ahead of the
/// new leader's.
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

/// A change of timing the leader stamps at its floor.
#[derive(Clone, Copy, Debug)]
pub struct Raise {
    pub at_ms: u64,
    pub to: Timing,
}

#[derive(Clone, Debug)]
pub struct Case {
    pub seed: u64,
    pub voters: usize,
    /// The last voter is a witness: it votes and reports, and decides no
    /// tick.
    pub witness: bool,
    /// Each voter's clock offset, in ns; drawn within g when empty.
    pub offsets: Vec<i64>,
    pub stalls: Vec<Stall>,
    pub cuts: Vec<Cut>,
    pub raises: Vec<Raise>,
    pub elect: Option<Elect>,
    pub install: Option<Install>,
    pub class3: Option<Class3>,
    /// The output's tick and margin M.
    pub tau: u64,
    pub margin: u64,
    pub timing: Timing,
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
    /// start), on top of the drawn ones.
    pub stamps: Vec<(u64, u64)>,
    /// One-way delay range of every message, in ns.
    pub delay: (u64, u64),
    /// Each voter's clock counts as within g by the contact core's clock
    /// verification, not by its offset from true time.
    pub verify_clocks: bool,
}

impl Case {
    /// Three engine voters at 50p and NTP timing: w 8, g 6, D 10 and M 10
    /// ms, with the lead the set needs and nothing injected.
    pub fn new(seed: u64) -> Case {
        let timing = Timing {
            w: 8 * MS,
            g: 6 * MS,
            d: 10 * MS,
            m: 0,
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
            elect: None,
            install: None,
            class3: None,
            tau: 20 * MS,
            margin: 10 * MS,
            timing,
            run_ms: 2_000,
            every: 7 * MS,
            lead_ticks: 3,
            extra_ticks: 2,
            stamps: vec![],
            delay: (100_000, 600_000),
            verify_clocks: false,
        }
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
    /// (tick, voter, voter) for every tick two voters committed with
    /// different content.
    pub conflicts: Vec<(u64, usize, usize)>,
    /// Each voter's held state of every explicit stamp, in stamp order.
    pub explicit: Vec<Vec<Option<Held>>>,
    /// Ticks the installing voter committed after its install.
    pub after_install: u64,
    /// Failed attempts after which the joiner reports `replay_too_slow`,
    /// attempts a snapshot of its own cut short, and hand-offs.
    pub too_slow: u64,
    pub cut: u64,
    pub handoffs: u64,
    /// When the last hand-off was, true ms after the start.
    pub handoff_ms: Option<u64>,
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

#[derive(Clone, Copy)]
struct Entry {
    log_id: LogId<NodeId>,
    /// None for the entry a new term opens with.
    apply: Option<u64>,
    raise: Option<Timing>,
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
    /// Entries folded into the state so far, and its hash.
    state: u64,
    folded: std::collections::BTreeSet<LogId<NodeId>>,
    /// The entries a decided tick left out for want of their body, hashed:
    /// the state lacks them for good, so every later tick is degraded.
    lacking: u64,
    starting: bool,
    /// Entries a snapshot carried that apply later, with their apply
    /// points.
    pending: Vec<(LogId<NodeId>, u64)>,
    /// Decides no tick before this true time.
    installing: u64,
    /// The next tick whose unit it records.
    unit: u64,
    /// Class 3: every tick's state folded in, from the first tick computed.
    signal: u64,
    /// The state of each tick computed while a join runs, by tick.
    states: BTreeMap<u64, u64>,
    join: Option<Join>,
}

impl Voter {
    fn local(&self, t: u64) -> u64 {
        t.checked_add_signed(self.offset).unwrap()
    }

    fn last(&self) -> u64 {
        self.log.keys().next_back().copied().unwrap_or(0)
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
    explicit: Vec<LogId<NodeId>>,
    contents: BTreeMap<u64, (usize, u64)>,
    install: Option<Install>,
    installed: Option<usize>,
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
        self.case
            .stalls
            .iter()
            .filter(|s| s.voter == v && (s.part == part || s.part == Part::Process))
            .map(|s| (ORIGIN + s.at_ms * MS, s.len))
            .find(|&(at, len)| self.t >= at && self.t < at + len)
            .map(|(at, len)| at + len)
    }

    /// The voter of the case's install takes the leader's snapshot once
    /// its time comes: everything the leader's state holds, through the
    /// newest entry it applied or knows committed.
    fn install(&mut self) {
        let Some(i) = self.install else { return };
        if self.t < ORIGIN + i.at_ms * MS {
            return;
        }
        self.install = None;
        let leader = &self.voters[self.leader];
        let newest = leader.folded.iter().map(|id| id.index).max().unwrap_or(0);
        let Some(last) = leader.log.get(&leader.committed.max(newest)) else {
            return;
        };
        let last = last.log_id;
        let pending = leader
            .contact
            .known()
            .iter()
            .filter(|k| k.held == Held::InTime && k.log_id.index <= last.index)
            .filter(|k| !leader.folded.contains(&k.log_id))
            .map(|k| (k.log_id, k.apply_ns))
            .chain(leader.pending.iter().copied())
            .collect();
        let log: Vec<_> = leader
            .log
            .range(..=last.index)
            .map(|(&i, &e)| (i, e))
            .collect();
        let (state, folded, lacking, next_tick) = (
            leader.state,
            leader.folded.clone(),
            leader.lacking,
            leader.next_tick,
        );
        let voter = &mut self.voters[i.voter];
        voter.log.retain(|&k, _| k > last.index);
        voter.log.extend(log);
        voter.committed = voter.committed.max(last.index);
        voter.commits.retain(|e| e.log_id.index > last.index);
        voter.state = state;
        voter.folded = folded;
        voter.lacking = lacking;
        voter.pending = pending;
        voter.next_tick = next_tick;
        voter.unit = next_tick;
        voter.starting = false;
        voter.installing = self.t + i.len;
        voter.contact.installed(last);
        voter.contact.set_shadow(true);
        if self.case.class3.is_some() {
            voter.signal = 0;
        }
        if let Some(c3) = self.case.class3.filter(|c| c.core) {
            voter.contact.set_built(false, false);
            voter.join = Some(Join {
                request: CoreRequest {
                    horizon: ORIGIN + next_tick * self.case.tau,
                },
                at: self.t,
                core: None,
                judged: 0,
                attempts: Attempts::new(c3.history),
            });
        }
        self.installed = Some(i.voter);
    }

    /// The class-3 join of voter `v`: asks the donor its contact core names
    /// for a core, then replays and hands off, or fails as too slow or as
    /// cut short by a snapshot.
    fn join(&mut self, v: usize) {
        let Some(c3) = self.case.class3 else {
            return;
        };
        let tau = self.case.tau;
        let now = self.voters[v].local(self.t);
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
            let next = ORIGIN + donor.next_tick * tau;
            if donor.next_tick > 0 && j.request.admits(next) {
                let core = (donor.next_tick - 1, donor.signal, self.t + c3.prepared);
                self.voters[v].join.as_mut().unwrap().core = Some(core);
            }
            return;
        };
        if self.t < from {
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
            voter.contact.set_built(true, false);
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
            lag: from.saturating_sub(ORIGIN + (k0 + 1) * tau),
            history: c3.history,
        };
        if budget.judge(target, target * tau, elapsed) == Pace::TooSlow {
            self.fail(v, Failed::TooSlow);
        }
    }

    /// Ends voter `v`'s join attempt in `failed`, and seeds the next one
    /// when its attempts say. The model takes a snapshot that came due at
    /// once, so after one the next attempt seeds now.
    fn fail(&mut self, v: usize, failed: Failed) {
        let t = self.t;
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
        let at = self.t + self.rng.range(lo, hi);
        self.sent += 1;
        self.queue.insert((at, self.sent), (from, to, msg));
    }

    fn deliver(&mut self) {
        while let Some(entry) = self.queue.first_entry() {
            if entry.key().0 > self.t {
                return;
            }
            let (from, to, msg) = entry.remove();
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
                                v.contact.truncated(index);
                            }
                            None => {}
                        }
                        v.log.insert(index, e);
                        if let Some(apply) = e.apply {
                            v.contact.stored(e.log_id, apply, e.raise, now);
                        }
                    }
                    let last = v.last();
                    while v.committed < commit.min(last) {
                        v.committed += 1;
                        v.commits.push(v.log[&v.committed]);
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
        let mut acked = self.acked.clone();
        acked.sort_unstable();
        let majority = acked[acked.len() - (acked.len() / 2 + 1)];
        let v = &mut self.voters[self.leader];
        while v.committed < majority {
            v.committed += 1;
            v.commits.push(v.log[&v.committed]);
        }
    }

    fn stamp(&mut self, apply: Option<u64>, raise: Option<Timing>) -> LogId<NodeId> {
        let case = self.case;
        let l = self.leader;
        let v = &self.voters[l];
        let now = v.local(self.t);
        let tick = case.tau;
        let lead = case.lead_ticks * tick;
        let floor = (now.div_ceil(tick) * tick + lead).max(self.floor);
        self.floor = floor;
        let apply = apply.unwrap_or_else(|| {
            if raise.is_some() {
                floor
            } else {
                floor + self.rng.range(0, case.extra_ticks) * tick
            }
        });
        let index = self.voters[l].last() + 1;
        let e = Entry {
            log_id: id(self.term, l, index),
            apply: Some(apply),
            raise,
        };
        let v = &mut self.voters[l];
        v.log.insert(index, e);
        v.contact.raise_floor(floor);
        v.contact.stored(e.log_id, apply, raise, now);
        self.acked[l] = index;
        self.out.entries += 1;
        self.replicate();
        e.log_id
    }

    fn replicate(&mut self) {
        let (l, term) = (self.leader, self.term);
        let commit = self.voters[l].committed;
        for to in (0..self.voters.len()).filter(|&to| to != l) {
            let entries = self.voters[l]
                .log
                .range(self.acked[to] + 1..)
                .map(|(_, e)| *e)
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

    /// The scripted leader change, once its time came.
    fn elect(&mut self) {
        let Some(e) = self.elect.take_if(|e| self.t >= ORIGIN + e.at_ms * MS) else {
            return;
        };
        self.term += 1;
        self.leader = e.voters[0];
        for &v in &e.voters {
            self.voters[v].term = self.term;
        }
        let v = &mut self.voters[self.leader];
        let index = v.last() + 1;
        let opening = Entry {
            log_id: id(self.term, self.leader, index),
            apply: None,
            raise: None,
        };
        v.log.insert(index, opening);
        self.acked.fill(0);
        self.acked[self.leader] = index;
    }

    fn leader(&mut self) {
        if self.stalled(self.leader, Part::Control).is_some() {
            return;
        }
        let case = self.case;
        let start = self.t - ORIGIN;
        if let Some(i) = self.raises.iter().position(|r| start >= r.at_ms * MS) {
            let r = self.raises.remove(i);
            self.stamp(None, Some(r.to));
        }
        while let Some(&(at, apply)) = case.stamps.get(self.explicit.len()) {
            if start < at * MS {
                break;
            }
            let log_id = self.stamp(Some(ORIGIN + apply * MS), None);
            self.explicit.push(log_id);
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
                match e.apply {
                    Some(apply) => voter.contact.committed(e.log_id, apply, e.raise, local),
                    None => voter.contact.note_commit(e.log_id),
                }
            }
        }
        if local < self.voters[v].next_period {
            return;
        }
        self.voters[v].next_period += PERIOD;
        if self.stalled(v, Part::Contact).is_some() {
            return;
        }
        let voter = &mut self.voters[v];
        for (_, (r, at)) in std::mem::take(&mut voter.inbox) {
            voter.contact.fold(&r, at, local);
        }
        let mut out = vec![];
        voter.contact.period(local, |to, r| {
            out.push((to as usize - 1, Box::new(r.clone())))
        });
        for (to, r) in out {
            self.send(v, to, Msg::Report(r));
        }
    }

    fn ticks(&mut self, v: usize) {
        if self.stalled(v, Part::Process).is_some() || self.t < self.voters[v].installing {
            return;
        }
        let case = self.case;
        loop {
            let voter = &mut self.voters[v];
            let now = voter.local(self.t);
            let i = voter.next_tick;
            let start = ORIGIN + i * case.tau;
            let end = start + case.tau;
            if now < end + case.margin {
                return;
            }
            if voter.starting && voter.contact.timing(start) != case.timing {
                voter.starting = false;
            }
            // The core keeps an applied entry until every voter reports it
            // committed: each folds into the state once.
            let folded = &voter.folded;
            let up_to = |k: &&Known| {
                k.apply_ns <= start && k.held == Held::InTime && !folded.contains(&k.log_id)
            };
            let known = voter.contact.known().iter().filter(up_to);
            let carried = voter
                .pending
                .iter()
                .filter(|(id, at)| *at <= start && !folded.contains(id))
                .map(|(id, _)| *id);
            let mut taken: Vec<LogId<NodeId>> = known.clone().map(|k| k.log_id).collect();
            taken.extend(carried.clone());
            let missing = known
                .clone()
                .filter(|k| !k.stored)
                .fold(voter.lacking, |d, k| {
                    d.wrapping_mul(0x100_0000_01b3) ^ k.log_id.index
                });
            let mut applied: Vec<u64> =
                known.filter(|k| k.stored).map(|k| k.log_id.index).collect();
            applied.extend(carried.map(|id| id.index));
            applied.sort_unstable();
            let state = applied.iter().fold(voter.state, |s, &index| {
                s.wrapping_mul(0x100_0000_01b3) ^ index
            });
            let units = case.install.is_some();
            let joining = voter.join.is_some();
            let signal = mix(voter.signal, state);
            let content = if case.class3.is_some() { signal } else { state };
            if units && voter.unit <= i && !joining {
                voter.unit = i + 1;
                voter.contact.record_unit(UnitRecord {
                    output: 0,
                    unit: i,
                    hash: content,
                    fingerprint: 0,
                    whole: true,
                });
            }
            let computed = Computed {
                tick: Tick {
                    output: 0,
                    index: i,
                    start,
                    end,
                    due: end + case.margin,
                },
                k: 0,
                digest: missing,
                may_commit_through: true,
                rank: 0,
                diverged: false,
                clock_verified: if case.verify_clocks {
                    voter.contact.clock_verified(now)
                } else {
                    !voter.starting
                },
                unit_start: (units && !joining).then_some(start),
                boundary: start,
            };
            let Some(decision) = withhold::step(&mut voter.contact, &computed, now) else {
                return;
            };
            // The function's state advances at every tick, whatever became
            // of its output.
            voter.state = state;
            if joining {
                voter.states.insert(i, state);
            } else {
                voter.signal = signal;
            }
            voter.lacking = missing;
            voter.folded.extend(taken);
            voter.next_tick += 1;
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
            self.out.committed += 1;
            self.out.committed_by[v] += 1;
            if self.installed == Some(v) {
                self.out.after_install += 1;
            }
            match self.contents.get(&i) {
                Some(&(other, s)) if s != content => self.out.conflicts.push((i, other, v)),
                Some(_) => {}
                None => {
                    self.contents.insert(i, (v, content));
                }
            }
        }
    }
}

/// Runs `case` and returns what it produced. The same case always
/// produces the same outcome.
pub fn run(case: &Case) -> Outcome {
    let mut rng = Rng::new(case.seed);
    let ids: Vec<NodeId> = (1..=case.voters as NodeId).collect();
    let mut config = Config::default();
    config
        .sets
        .push(heapless::Vec::from_slice(&ids).unwrap())
        .unwrap();
    let engines = case.voters - usize::from(case.witness);
    let voters = (0..case.voters)
        .map(|i| {
            let role = if i < engines {
                Role::Engine
            } else {
                Role::Witness
            };
            let mut contact = Contact::new(ids[i], role, case.timing);
            contact.set_config(config.clone(), &[]);
            if role == Role::Engine {
                contact.set_identity([1; 32], Default::default(), [0; 32]);
                contact.set_built(true, false);
            }
            let g = case.timing.g;
            let offset = case
                .offsets
                .get(i)
                .copied()
                .unwrap_or_else(|| rng.range(0, 2 * g) as i64 - g as i64);
            let local = ORIGIN.checked_add_signed(offset).unwrap();
            Voter {
                contact,
                offset,
                term: 1,
                next_period: local + rng.range(0, PERIOD - 1),
                inbox: BTreeMap::new(),
                log: BTreeMap::new(),
                commits: vec![],
                committed: 0,
                next_tick: 0,
                state: 0,
                folded: std::collections::BTreeSet::new(),
                lacking: 0,
                starting: false,
                pending: vec![],
                installing: 0,
                unit: 0,
                signal: 0,
                states: BTreeMap::new(),
                join: None,
            }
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
        acked: vec![0; case.voters],
        floor: 0,
        next_stamp: ORIGIN,
        raises: case.raises.clone(),
        explicit: vec![],
        contents: BTreeMap::new(),
        install: case.install,
        installed: None,
        out: Outcome {
            committed_by: vec![0; case.voters],
            ..Outcome::default()
        },
    };
    for v in &mut sim.voters {
        v.starting = v.offset.unsigned_abs() > case.timing.g;
    }
    let end = ORIGIN + case.run_ms * MS;
    while sim.t < end {
        sim.elect();
        sim.install();
        sim.deliver();
        sim.leader();
        for v in 0..case.voters {
            sim.contact(v);
        }
        for v in 0..engines {
            sim.join(v);
            sim.ticks(v);
        }
        sim.t += STEP;
    }
    let mut unresolved = std::collections::BTreeSet::new();
    for v in &sim.voters {
        for k in v.contact.known() {
            if k.held == Held::Unresolved {
                unresolved.insert(k.log_id.index);
            }
        }
        let held = |id| {
            let k = v.contact.known().iter().find(|k| k.log_id == id);
            k.map(|k| k.held).or(v
                .log
                .get(&id.index)
                .is_some_and(|e| e.log_id == id)
                .then_some(Held::InTime))
        };
        sim.out
            .explicit
            .push(sim.explicit.iter().map(|&id| held(id)).collect());
    }
    sim.out.unresolved = unresolved.len() as u64;
    sim.out
}
