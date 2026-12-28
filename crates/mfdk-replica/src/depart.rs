//! Departures: how a voter leaves its set on SIGTERM.
//!
//! The voter classifies the departure from the API, or from contact when
//! the API does not answer within [`CLASSIFY_BUDGET`] ([`classify`]).
//! Unless the class ends the instance, a voter that leads hands
//! leadership over first, by silence ([`Silence`]), then asks for a
//! [`Departure`] in its reports. Without a voter to hand over to it leads
//! on, and the gate passes its own `Departure` last. The leader stamps
//! one at its floor, the apply point A, for a gated class only through
//! the departure gate ([`Contact::grant`]). The voter writes until A,
//! withholds from A for the set's skew budget, and leaves ([`Drain`]).
//! [`begin`] starts a departure at SIGTERM and [`drive`] takes its steps.
//!
//! ```text
//! SIGTERM -> classify (500 ms) --stop, all departing----------> leave
//!   | leads, a successor in contact: hand over by silence
//!   v
//! unready, ask for a Departure --gated: the gate, T_gate--> Departure at A
//!   v
//! write until A, withhold from A for the skew budget -> leave, exit 0
//! ```
//!
//! [`Contact::grant`]: crate::contact::Contact::grant

use std::{mem, ptr};

use serde::{Deserialize, Serialize};

use crate::NodeId;
use crate::exchange::{Exchange, tai_now};
use crate::report::Role;

const S: u64 = 1_000_000_000;

/// Blocks SIGTERM, SIGINT and SIGHUP on the calling thread, before any
/// other thread exists, so every thread inherits the mask and only a
/// `sigtimedwait` on the returned set takes them.
pub fn block_signals() -> libc::sigset_t {
    // SAFETY: `set` is initialised by sigemptyset before any other call
    // reads it; pthread_sigmask copies it.
    unsafe {
        let mut set = mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, s);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, ptr::null_mut());
        set
    }
}

/// How long the API read that classifies a departure may take, in ns;
/// past it the departure is [`Class::Unknown`].
pub const CLASSIFY_BUDGET: u64 = S / 2;

/// How long a gated departure waits at the gate, in ns.
pub const T_GATE: u64 = 120 * S;

/// The longest the outputs may take from one switch point to the next, in
/// ns: the last engine of a key writes up to one before it leaves. A set
/// whose outputs take longer does not start.
pub const SWITCH_MAX: u64 = 60 * S;

/// What a departure takes after the gate beside its wait for a switch
/// point, in ns: its class, the [`hand_over`] of its leadership and the
/// leader's [`HOLD`](crate::leader::HOLD), in whole seconds as the grace
/// period is. What rounding up leaves is for the naming and the
/// `Departure` to commit, their lead, and the skew budget.
const HAND_OVER: u64 =
    (CLASSIFY_BUDGET + hand_over(crate::ELECTION_MAX_MS) + crate::leader::HOLD).next_multiple_of(S);

/// How long a voter has after the gate, or after SIGTERM without one, in
/// ns: a wait for the outputs' next switch point and the hand-over. The
/// last engine of sound state waits as long for a resync that takes its
/// state.
pub const DRAIN: u64 = SWITCH_MAX + HAND_OVER;

/// What the grace period keeps past [`DRAIN`], in ns.
pub const MARGIN: u64 = 10 * S;

/// The `terminationGracePeriodSeconds` of every pod of a 2 + W set, in ns:
/// the HelmRelease timeout of 600 s, 25 s for the revert of the templates,
/// 30 s for the remedy's delete, 5 s for the reverted witness's join,
/// [`DRAIN`] and [`MARGIN`].
pub const GRACE_2W: u64 = 660 * S + DRAIN + MARGIN;

/// The `terminationGracePeriodSeconds` of a voter, in ns: [`GRACE_2W`] at
/// 2 + W, else [`T_GATE`], [`DRAIN`] and [`MARGIN`].
///
/// ```
/// use mfdk_replica::depart::grace;
/// assert_eq!(grace(false), 196_000_000_000);
/// assert_eq!(grace(true), 736_000_000_000);
/// ```
pub fn grace(two_plus_w: bool) -> u64 {
    match two_plus_w {
        true => GRACE_2W,
        false => T_GATE + DRAIN + MARGIN,
    }
}

/// Why a voter leaves.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Its pod runs another revision than its StatefulSet's update
    /// revision.
    Roll,
    /// An eviction, a drain or a node shutdown: its revision is current
    /// and its slot stays.
    Eviction,
    /// Its StatefulSet shrinks below its slot.
    ScaleIn,
    /// Its StatefulSet is at zero replicas or being deleted.
    Stop,
    /// Every other engine voter reports departing, none for a roll or a
    /// resync.
    AllDeparting,
    /// The API did not answer within [`CLASSIFY_BUDGET`].
    Unknown,
    /// A diverged engine leaves to join again as a fresh incarnation,
    /// which takes the set's state; its slot stays
    /// ([`Contact::resync`](crate::contact::Contact::resync)).
    Resync,
}

impl Class {
    /// Whether the departure waits at the gate.
    pub fn gated(self) -> bool {
        matches!(self, Class::Roll | Class::Unknown | Class::Resync)
    }

    /// Whether the voter asks for a [`Departure`]: a stop and all
    /// departing end the instance, and nobody is left to hand over to.
    pub fn requests(self) -> bool {
        !matches!(self, Class::Stop | Class::AllDeparting)
    }

    /// Whether a voter that leads hands leadership over first. An unknown
    /// departure does only while another engine produces.
    pub fn hands_over(self, peer_produces: bool) -> bool {
        match self {
            Class::Roll | Class::Eviction | Class::ScaleIn | Class::Resync => true,
            Class::Unknown => peer_produces,
            Class::Stop | Class::AllDeparting => false,
        }
    }
}

/// What the API says of the voter's StatefulSet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Api {
    /// The pod's revision is its StatefulSet's `status.updateRevision`.
    pub current: bool,
    /// The StatefulSet's `spec.replicas`.
    pub replicas: u32,
    /// The pod's ordinal.
    pub ordinal: u32,
    /// The StatefulSet is being deleted.
    pub deleting: bool,
}

/// The class of a departure. `api` is `None` when the API did not answer
/// within [`CLASSIFY_BUDGET`]; `all_departing` is
/// [`Contact::all_departing`](crate::contact::Contact::all_departing).
/// A witness classifies against its own StatefulSet, of one replica or
/// none, so it never scales in.
///
/// | class | API, or contact |
/// |---|---|
/// | stop | `spec.replicas` 0, or StatefulSet deleting |
/// | roll | revision not the update revision, ordinal below `spec.replicas` |
/// | all departing | every other engine voter reports departing, none for a roll or a resync |
/// | scale-in | ordinal at or above `spec.replicas` |
/// | eviction | any other answer |
/// | unknown | no answer |
///
/// ```
/// use mfdk_replica::depart::{Api, Class, classify};
/// let api = Api { current: false, replicas: 3, ordinal: 1, deleting: false };
/// assert_eq!(classify(Some(&api), true), Class::Roll);
/// assert_eq!(classify(None, true), Class::AllDeparting);
/// assert_eq!(classify(None, false), Class::Unknown);
/// ```
pub fn classify(api: Option<&Api>, all_departing: bool) -> Class {
    match api {
        Some(a) if a.replicas == 0 || a.deleting => Class::Stop,
        Some(a) if !a.current && a.ordinal < a.replicas => Class::Roll,
        _ if all_departing => Class::AllDeparting,
        Some(a) if a.ordinal >= a.replicas => Class::ScaleIn,
        Some(_) => Class::Eviction,
        None => Class::Unknown,
    }
}

/// What a departing voter reports.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Departing {
    /// `None` while it classifies.
    pub class: Option<Class>,
    /// It waits at the gate; past its bound it no longer does, and the
    /// leader commits its departure without.
    pub gated: bool,
    /// Its log committed its [`Departure`].
    pub committed: bool,
}

/// A `Departure` entry: `voter` writes until `apply_ns`, A, and withholds
/// from there.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Departure {
    pub voter: NodeId,
    pub class: Class,
    pub apply_ns: u64,
}

impl Departure {
    /// Whether this departure is over for its voter, which knows the entry
    /// committed and reports `departing`: a process departs until it
    /// exits, so one that does not started again on the store it departed
    /// with. A resync is asked for by a process that did not depart yet.
    pub fn ended(&self, departing: Option<Departing>) -> bool {
        departing.is_none_or(|d| d.class == Some(Class::Resync) && self.class != Class::Resync)
    }
}

/// The voter's place in its set.
#[derive(Clone, Copy, Debug)]
pub struct Set {
    pub role: Role,
    /// The set runs two engines and a witness.
    pub two_plus_w: bool,
    /// The pod's `terminationGracePeriodSeconds`, in ns. At 2 + W it bounds
    /// a wait for the other StatefulSet's voter.
    pub grace: u64,
    /// The largest skew budget of the set's outputs, in ns.
    pub skew: u64,
}

/// What the voter sees at one step of its departure.
#[derive(Clone, Copy, Debug)]
pub struct Seen {
    pub leads: bool,
    /// Its own [`Departure`]: A, and whether it committed
    /// ([`Contact::departure`](crate::contact::Contact::departure)).
    pub departure: Option<(u64, bool)>,
    /// At 2 + W: a voter of the other StatefulSet, the witness for an
    /// engine, is in contact.
    pub other_set: bool,
    /// A voter may take the leadership over
    /// ([`Contact::has_successor`](crate::contact::Contact::has_successor)).
    pub successor: bool,
}

/// What the voter does now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Hand leadership over by silence
    /// ([`Exchange::hand_over`](crate::exchange::Exchange::hand_over)) and
    /// keep writing.
    HandOver,
    /// Unready, client connections closed with the retry answer; report
    /// departing, `gated` as given, and keep writing.
    Wait { gated: bool },
    /// Write until A, `until`, and withhold from there.
    Write { until: u64 },
    /// Release the writers, leave contact and exit 0; past a deadline the
    /// termination message names the step left unfinished.
    Leave(Option<Unfinished>),
}

/// The step of a departure its deadline cut short: [`DRAIN`] after the
/// gate, or after SIGTERM without one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unfinished {
    HandOver,
    /// Its `Departure` never committed.
    Departure,
    /// It left before A and the skew budget past it.
    Write,
}

impl Unfinished {
    /// The termination message of a voter that left with this step
    /// unfinished.
    ///
    /// ```
    /// use mfdk_replica::depart::Unfinished;
    /// assert_eq!(
    ///     Unfinished::HandOver.message(),
    ///     "departure: the hand-over unfinished by its deadline"
    /// );
    /// ```
    pub fn message(self) -> String {
        format!("departure: {self} unfinished by its deadline")
    }
}

impl std::fmt::Display for Unfinished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Unfinished::HandOver => "the hand-over",
            Unfinished::Departure => "the commit of its Departure",
            Unfinished::Write => "the writes until A and the skew budget past it",
        })
    }
}

/// The departure of one voter from SIGTERM on.
///
/// A voter that leads hands over while a successor is in contact, and
/// asks for its own `Departure` otherwise. A gated departure waits at
/// most [`T_GATE`], then asks to depart ungated and raises
/// `departure_gate_timeout`; the sequence ends within [`DRAIN`] after
/// the gate, or after SIGTERM without one. At 2 + W a roll's gated wait,
/// the witness's and an engine's while the witness is out of contact at
/// `T_gate`, gives up only at the grace less [`DRAIN`] and 10 s instead.
///
/// ```
/// use mfdk_replica::depart::{Class, Drain, Seen, Set, Step, T_GATE};
/// use mfdk_replica::report::Role;
/// let set = Set { role: Role::Engine, two_plus_w: false, grace: 0, skew: 40_000_000 };
/// let mut d = Drain::new(Class::Roll, true, set, 0);
/// let none = Seen { leads: false, departure: None, other_set: true, successor: true };
/// assert_eq!(d.step(none, 1), Step::Wait { gated: true });
/// assert_eq!(d.step(none, T_GATE), Step::Wait { gated: false });
/// assert!(d.timed_out());
/// ```
#[derive(Clone, Debug)]
pub struct Drain {
    class: Class,
    hands_over: bool,
    set: Set,
    sigterm: u64,
    gated: bool,
    /// At 2 + W a roll's wait gives up at the grace bound.
    exempt: bool,
    /// When the gate ended: SIGTERM without one, the commit of the
    /// `Departure`, or the gate's bound.
    gate_end: Option<u64>,
    /// When it first saw its `Departure` committed.
    committed_at: Option<u64>,
    timed_out: bool,
}

impl Drain {
    /// The departure of a voter of class `class` from SIGTERM at
    /// `sigterm`; `hands_over` is [`Class::hands_over`].
    pub fn new(class: Class, hands_over: bool, set: Set, sigterm: u64) -> Drain {
        let gated = class.gated();
        Drain {
            class,
            hands_over,
            set,
            sigterm,
            gated,
            exempt: class == Class::Roll && set.two_plus_w && set.role == Role::Witness,
            gate_end: (!gated).then_some(sigterm),
            committed_at: None,
            timed_out: false,
        }
    }

    pub fn class(&self) -> Class {
        self.class
    }

    /// Whether it still waits at the gate.
    pub fn gated(&self) -> bool {
        self.gated
    }

    /// Whether the gate's bound passed before its `Departure` committed:
    /// `departure_gate_timeout`.
    pub fn timed_out(&self) -> bool {
        self.timed_out
    }

    /// Classes an unknown departure again while its `Departure` has not
    /// committed: one whose every other engine reports departing by now is
    /// all departing. The engines of a stop get their SIGTERM farther apart
    /// than [`CLASSIFY_BUDGET`], and the first ones would otherwise wait at
    /// the gate for voters that are gone.
    pub fn reclassify(&mut self, all_departing: bool, committed: bool) {
        if self.class == Class::Unknown && all_departing && !committed {
            self.class = Class::AllDeparting;
            self.gated = false;
        }
    }

    /// The step at `now`. Once its `Departure` committed it withholds from
    /// A, or from when it learnt of the commit if that was later, for the
    /// skew budget.
    pub fn step(&mut self, seen: Seen, now: u64) -> Step {
        if !self.class.requests() {
            return Step::Leave(None);
        }
        if let Some((a, true)) = seen.departure {
            let end = *self.gate_end.get_or_insert(now);
            let from = a.max(*self.committed_at.get_or_insert(now));
            return if now >= from.saturating_add(self.set.skew) {
                Step::Leave(None)
            } else if now >= end + DRAIN {
                Step::Leave(Some(Unfinished::Write))
            } else {
                Step::Write { until: a }
            };
        }
        if self.gated {
            if !self.exempt
                && self.class == Class::Roll
                && self.set.two_plus_w
                && !seen.other_set
                && now >= self.sigterm + T_GATE
            {
                self.exempt = true;
            }
            if now >= self.gate_bound() {
                self.gated = false;
                self.timed_out = true;
                self.gate_end = Some(now);
            }
        }
        let bound = match self.gate_end {
            Some(end) => end + DRAIN,
            None => self.gate_bound(),
        };
        if seen.leads && seen.successor && self.hands_over {
            return if now >= bound {
                Step::Leave(Some(Unfinished::HandOver))
            } else {
                Step::HandOver
            };
        }
        if now >= bound {
            return Step::Leave(Some(Unfinished::Departure));
        }
        Step::Wait { gated: self.gated }
    }

    fn gate_bound(&self) -> u64 {
        let exempt = self.set.grace.saturating_sub(DRAIN + MARGIN);
        match (self.exempt, self.set.role) {
            (true, Role::Witness) => self.sigterm + exempt,
            (true, Role::Engine) => self.sigterm + exempt.max(T_GATE),
            (false, _) => self.sigterm + T_GATE,
        }
    }
}

/// The hand-over by silence of one voter. openraft 0.9.26 has no leader
/// transfer, so a leader hands over by going quiet: once a successor, an
/// engine voter that does not depart
/// ([`Contact::successor`](crate::contact::Contact::successor)), in
/// contact matches its last log index, it turns its heartbeats off. An
/// engine whose log is as new can then win the election; at 2 + W the
/// witness may win first and hand over again. A departing engine
/// appends nothing while a successor is there, so one catches up, and
/// turns its election off with its heartbeats, so it cannot win the
/// leadership back. Without a successor it leads on, and the gate passes
/// its own `Departure` after the others'. A witness that leads hands over
/// whenever a successor has caught up, appending nothing from then on.
/// Heartbeats come back on once another leads, or once no successor is
/// left, one held silent counting as gone, until one catches up again.
///
/// A departing voter that leads with no successor left turns its election
/// back on. A successor that lost a campaign while the leader was silent
/// holds a newer term. Once the leader holds it silent, the leader
/// appends again, and the successor may miss those entries. Back in
/// contact, it deposes the leader and cannot win on its older log, so
/// the deposed leader campaigns again. It also does as the last engine
/// whose state is sound: the others have to take that state from a leader
/// that stamps, which no diverged engine beside it and no witness does.
/// Once a sound engine that stays is back, the election goes off again.
///
/// ```text
/// leads, a successor caught up --> silent: heartbeats and election off,
///                                  nothing appended
/// silent, another leads        --> heartbeats on, election stays off
/// leads, no successor left     --> heartbeats on, election on
/// follows, the last sound one  --> election on
/// follows, no longer the last  --> election off again
/// ```
///
/// openraft draws a voter's election timeout once per process, so of two
/// voters the same one always campaigns first. A diverged engine beside a
/// donor therefore keeps its election off for a while from each new leader:
/// two diverged engines would otherwise hand the lead to each other for
/// good, before a sound one ever campaigned. That while is a sixth longer
/// than a hand-over, so where the sound one does not campaign either, the
/// silence of a diverged leader lapses first, at the latest after one more
/// change of leader, and it leads on. Past it the engine campaigns again,
/// since a sound engine behind its log cannot win.
///
/// ```
/// use mfdk_replica::depart::Silence;
/// let mut s = Silence::new(false);
/// assert_eq!(s.observe(true, true, true), None, "an engine leader that stays");
/// s.depart();
/// assert!(s.handing_over());
/// assert_eq!(s.observe(true, true, true), Some(false));
/// assert_eq!(s.elect(), Some(false));
/// assert_eq!(s.observe(true, false, false), Some(true), "no successor left");
/// assert_eq!(s.elect(), Some(true));
/// ```
#[derive(Clone, Copy, Debug)]
pub struct Silence {
    witness: bool,
    departing: bool,
    diverged: bool,
    last_sound: bool,
    silent: bool,
    leads: bool,
    successor: bool,
    /// The election is off as this engine handed over or diverged; it is
    /// on meanwhile as the last sound one.
    off: bool,
    /// The leader last known, and when this voter learned of it.
    leader: Option<(NodeId, u64)>,
    /// That is recent: a diverged engine leaves the election to others.
    yields: bool,
    /// When the silence began, as [`Silence::lapse`] saw.
    since: Option<u64>,
    /// Until when a leader whose silence lapsed leads on.
    retry: u64,
    /// It leads on now: its silence lapsed less than a hand-over ago.
    waits: bool,
    /// Its silence lapsed: the election goes on once.
    lapsed: bool,
}

/// The length of a hand-over by silence in ns, for an
/// `election_timeout_max` of `election_timeout_max_ms`: six of them. A
/// follower campaigns at most two after the last message from a leader,
/// the leader lease and an election timeout, and two later again once it
/// saw a greater log in a lost campaign, so a successor's first campaign
/// comes within four; a fifth covers a second campaign after one lost to
/// a lease or a split vote, and a sixth the vote's round trip and a late
/// timer.
///
/// ```
/// assert_eq!(mfdk_replica::depart::hand_over(600), 3_600_000_000);
/// ```
pub const fn hand_over(election_timeout_max_ms: u64) -> u64 {
    6 * election_timeout_max_ms * 1_000_000
}

impl Silence {
    pub fn new(witness: bool) -> Silence {
        Silence {
            witness,
            departing: false,
            diverged: false,
            last_sound: false,
            silent: false,
            leads: false,
            successor: false,
            off: false,
            leader: None,
            yields: false,
            since: None,
            retry: 0,
            waits: false,
            lapsed: false,
        }
    }

    /// This voter departs: it hands over whenever it leads.
    pub fn depart(&mut self) {
        self.departing = true;
    }

    /// Whether this engine is diverged beside a donor that commits
    /// ([`Contact::committing_donor`](crate::contact::Contact::committing_donor)),
    /// read every period: while it is, it hands over whenever it leads, as
    /// a departing voter does, since it commits nothing and takes no
    /// resync while it leads.
    pub fn diverge(&mut self, diverged: bool) {
        self.diverged = diverged;
    }

    /// Whether this voter departs as the last engine whose state is sound
    /// ([`Contact::departs_last_sound`](crate::contact::Contact::departs_last_sound)),
    /// read every period: while it is, its election stays on.
    pub fn last_sound(&mut self, last: bool) {
        self.last_sound = last;
    }

    /// Takes the leader this voter knows of at `now`, read every period
    /// before [`Silence::elect`]: from each new one on, a diverged engine
    /// leaves the election to others for `hand_over` and a sixth of it.
    pub fn follow(&mut self, leader: Option<NodeId>, now: u64, hand_over: u64) {
        if let Some(id) = leader
            && self.leader.is_none_or(|l| l.0 != id)
        {
            self.leader = Some((id, now));
        }
        // The leader's own silence begins later, once a successor caught up,
        // and has to lapse first. A clock stepped back to before the leader
        // was learned ends the wait.
        self.yields = (self.leader)
            .and_then(|(_, since)| now.checked_sub(since))
            .is_some_and(|d| d < hand_over + hand_over / 6);
    }

    /// Bounds a leader's silence, whatever its cause, read every period
    /// before [`Silence::observe`] at `now`: once it stayed silent for
    /// `hand_over`, the length of a hand-over by silence, and no other
    /// leader deposed it, the silence ends, its election on again, and it
    /// leads on for as long before it hands over anew, so a successor that
    /// never campaigns leaves the set led. The heartbeat setting to apply
    /// then.
    pub fn lapse(&mut self, now: u64, hand_over: u64) -> Option<bool> {
        if !self.silent {
            self.since = None;
            self.waits = now < self.retry;
            return None;
        }
        let since = *self.since.get_or_insert(now);
        if now.saturating_sub(since) < hand_over {
            return None;
        }
        self.silent = false;
        self.since = None;
        self.retry = now + hand_over;
        self.waits = true;
        self.lapsed = true;
        Some(true)
    }

    /// Takes whether this voter leads, whether a successor is there
    /// ([`Contact::has_successor`](crate::contact::Contact::has_successor))
    /// and whether one in contact caught up with it, and returns the
    /// heartbeat setting to apply after the quorum gate's: off every
    /// period while silent, on once when the silence ends.
    pub fn observe(&mut self, leads: bool, successor: bool, caught_up: bool) -> Option<bool> {
        self.leads = leads;
        self.successor = successor;
        let hands_over = (self.departing || self.witness || self.diverged) && !self.waits;
        if self.silent && !(leads && successor && hands_over) {
            self.silent = false;
            return Some(true);
        }
        if leads && caught_up && hands_over {
            self.silent = true;
        }
        self.silent.then_some(false)
    }

    /// Whether a hand-over runs: the quorum gate then leaves the
    /// heartbeats alone, and this voter appends nothing. A departing
    /// leader without a successor leads on.
    pub fn handing_over(&self) -> bool {
        let hands_over = (self.departing || self.diverged) && !self.waits;
        self.silent || (hands_over && self.leads && self.successor)
    }

    /// The election setting a departing voter applies after
    /// [`Silence::observe`]: off while silent, on while it leads with no
    /// successor left or is the last sound engine, off after a silence
    /// while another leads, and `None`, as it is, otherwise. A diverged
    /// engine's is off while it is silent and while it leaves the election
    /// to others ([`Silence::follow`]), then on again. Any other voter keeps
    /// its election.
    pub fn elect(&mut self) -> Option<bool> {
        let alone = self.leads && !self.successor;
        if std::mem::take(&mut self.lapsed) {
            self.off = false;
            return Some(true);
        }
        if self.departing {
            self.off = self.silent || self.off && !alone;
            if self.silent || alone || self.last_sound {
                return Some(!self.silent);
            }
            return (self.off && !self.leads).then_some(false);
        }
        if self.diverged && (self.silent || self.yields && !self.leads) {
            self.off = true;
            return Some(false);
        }
        std::mem::take(&mut self.off).then_some(true)
    }
}

/// Starts the departure of the voter of `exchange` at SIGTERM, now: it
/// reports departing at once, unclassified, while `api` reads the API,
/// then classifies from its answer within [`CLASSIFY_BUDGET`], or without
/// one from contact once the budget ran out, so that every voter that got
/// its SIGTERM at the same time reports departing by then. It reports the
/// class.
pub async fn begin(
    exchange: &Exchange,
    api: impl std::future::Future<Output = Option<Api>>,
    set: Set,
) -> Drain {
    let sigterm = tai_now();
    exchange.with(|c, _| c.depart(None, false));
    let budget = tokio::time::Instant::now() + std::time::Duration::from_nanos(CLASSIFY_BUDGET);
    let api = tokio::time::timeout_at(budget, api).await.ok().flatten();
    if api.is_none() {
        tokio::time::sleep_until(budget).await;
    }
    exchange.with(|c, now| {
        let class = classify(api.as_ref(), c.all_departing(false));
        let drain = Drain::new(class, class.hands_over(c.peer_produces(now)), set, sigterm);
        c.depart(Some(class), drain.gated());
        drain
    })
}

/// The step of `drain` now, for the voter of `raft` and `exchange`, taken:
/// a hand-over turns the voter's silence on, and its reports say whether
/// it still waits at the gate.
pub fn drive(drain: &mut Drain, raft: &crate::Raft, exchange: &Exchange) -> Step {
    let leads = raft.metrics().borrow().state == openraft::ServerState::Leader;
    let step = exchange.with(|c, now| {
        let seen = Seen {
            leads,
            departure: c.departure(),
            other_set: c.other_set(now),
            successor: c.has_successor(now),
        };
        let committed = seen.departure.is_some_and(|(_, committed)| committed);
        drain.reclassify(c.all_departing(true), committed);
        let step = drain.step(seen, now);
        c.depart(Some(drain.class()), drain.gated());
        step
    });
    if step == Step::HandOver {
        exchange.hand_over();
    }
    step
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    // On a thread of its own, since the mask stays on the thread that
    // blocks.
    #[test]
    fn block_signals_masks_and_returns_the_three_termination_signals() {
        std::thread::spawn(|| {
            let set = block_signals();
            // SAFETY: `mask` is initialised by pthread_sigmask, which reads
            // no set when the new set is null.
            let mask = unsafe {
                let mut mask = mem::zeroed::<libc::sigset_t>();
                libc::pthread_sigmask(libc::SIG_BLOCK, ptr::null(), &mut mask);
                mask
            };
            for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                // SAFETY: both sets are initialised.
                unsafe {
                    assert_eq!(libc::sigismember(&set, s), 1, "set: {s}");
                    assert_eq!(libc::sigismember(&mask, s), 1, "mask: {s}");
                }
            }
            // SAFETY: as above.
            assert_eq!(unsafe { libc::sigismember(&mask, libc::SIGUSR1) }, 0);
        })
        .join()
        .unwrap();
    }

    // The first engine of a set stopped at once whose API does not answer
    // classes unknown before its peers report. Once they do it leaves
    // instead of waiting out the gate; a roll goes on waiting, and so does
    // an unknown departure that committed.
    #[test]
    fn an_unknown_departure_leaves_once_every_engine_departs() {
        let set = Set {
            role: Role::Engine,
            two_plus_w: false,
            grace: grace(false),
            skew: 40 * MS,
        };
        let seen = Seen {
            leads: false,
            departure: None,
            other_set: false,
            successor: false,
        };
        let mut d = Drain::new(Class::Unknown, false, set, 0);
        d.reclassify(false, false);
        assert_eq!(d.step(seen, S), Step::Wait { gated: true });
        d.reclassify(true, false);
        assert_eq!(d.step(seen, S), Step::Leave(None));
        assert_eq!(d.class(), Class::AllDeparting);
        assert!(!d.gated() && !d.timed_out());
        for (class, committed) in [(Class::Roll, false), (Class::Unknown, true)] {
            let mut d = Drain::new(class, false, set, 0);
            d.reclassify(true, committed);
            assert_eq!(d.step(seen, S), Step::Wait { gated: true });
        }
    }

    fn api(current: bool, replicas: u32, ordinal: u32, deleting: bool) -> Api {
        Api {
            current,
            replicas,
            ordinal,
            deleting,
        }
    }

    #[test]
    fn the_api_classifies_before_contact_and_contact_before_unknown() {
        let cases = [
            (Some(api(false, 0, 1, false)), true, Class::Stop),
            (Some(api(true, 3, 1, true)), false, Class::Stop),
            (Some(api(false, 3, 1, false)), true, Class::Roll),
            (Some(api(true, 3, 1, false)), true, Class::AllDeparting),
            (Some(api(true, 1, 1, false)), false, Class::ScaleIn),
            // An upgrade to fewer engines that also changes the pod template.
            (Some(api(false, 3, 3, false)), false, Class::ScaleIn),
            (Some(api(true, 3, 1, false)), false, Class::Eviction),
            (None, true, Class::AllDeparting),
            (None, false, Class::Unknown),
        ];
        for (api, all, class) in cases {
            assert_eq!(classify(api.as_ref(), all), class, "{api:?} {all}");
        }
    }

    #[test]
    fn a_roll_or_unknown_is_gated_and_only_a_stop_or_all_departing_asks_for_nothing() {
        use Class::*;
        let all = [Roll, Eviction, ScaleIn, Stop, AllDeparting, Unknown];
        let gated: Vec<_> = all.iter().filter(|c| c.gated()).collect();
        assert_eq!(gated, [&Roll, &Unknown]);
        let silent: Vec<_> = all.iter().filter(|c| !c.requests()).collect();
        assert_eq!(silent, [&Stop, &AllDeparting]);
        assert!(Unknown.hands_over(true) && !Unknown.hands_over(false));
        assert!(Eviction.hands_over(false) && !Stop.hands_over(true));
    }

    // The chart's pods get the grace the departure counts on.
    #[test]
    fn the_chart_renders_the_grace() {
        let pods = include_str!("../../../chart/mfdk-chart/templates/_pod.tpl");
        let [n, w] = [grace(false), grace(true)].map(|g| g / S);
        let engine = format!("terminationGracePeriodSeconds: {{{{ ternary 30 (ternary {w} {n} ");
        let witness = format!("terminationGracePeriodSeconds: {w}\n");
        assert!(
            pods.contains(&engine) && pods.contains(&witness),
            "{n}, {w}"
        );
    }

    fn set(role: Role, two_plus_w: bool) -> Set {
        Set {
            role,
            two_plus_w,
            grace: GRACE_2W,
            skew: 40 * MS,
        }
    }

    fn seen(leads: bool, departure: Option<(u64, bool)>) -> Seen {
        Seen {
            leads,
            departure,
            other_set: true,
            successor: true,
        }
    }

    // A leader hands over first, then waits ungated, writes until A and
    // leaves once the skew budget past A passed.
    #[test]
    fn an_eviction_hands_over_waits_and_writes_until_a() {
        let mut d = Drain::new(Class::Eviction, true, set(Role::Engine, false), 0);
        assert_eq!(d.step(seen(true, None), MS), Step::HandOver);
        assert_eq!(
            d.step(seen(false, None), 2 * MS),
            Step::Wait { gated: false }
        );
        let a = 100 * MS;
        let at = Some((a, false));
        assert_eq!(d.step(seen(false, at), 3 * MS), Step::Wait { gated: false });
        let at = Some((a, true));
        assert_eq!(d.step(seen(false, at), 4 * MS), Step::Write { until: a });
        assert_eq!(
            d.step(seen(false, at), a + 39 * MS),
            Step::Write { until: a }
        );
        assert_eq!(d.step(seen(false, at), a + 40 * MS), Step::Leave(None));
        assert!(!d.timed_out());
    }

    // A leader without a successor leads on and asks for its Departure;
    // once a successor is in contact it hands over.
    #[test]
    fn a_leader_without_a_successor_asks_for_its_departure() {
        let mut d = Drain::new(Class::Roll, true, set(Role::Engine, false), 0);
        let alone = Seen {
            successor: false,
            ..seen(true, None)
        };
        assert_eq!(d.step(alone, MS), Step::Wait { gated: true });
        assert_eq!(d.step(seen(true, None), 2 * MS), Step::HandOver);
        let a = 100 * MS;
        let at = Some((a, true));
        let alone = Seen {
            successor: false,
            ..seen(true, at)
        };
        assert_eq!(d.step(alone, 3 * MS), Step::Write { until: a });
        assert_eq!(d.step(alone, a + 40 * MS), Step::Leave(None));
    }

    // A voter that learns of its commit past A + skew withholds from then
    // for the skew budget, so the merges read it skipped.
    #[test]
    fn a_commit_seen_late_withholds_for_the_skew_budget_from_then() {
        let mut d = Drain::new(Class::Eviction, true, set(Role::Engine, false), 0);
        let a = 100 * MS;
        let at = seen(false, Some((a, true)));
        let late = a + 100 * MS;
        assert_eq!(d.step(at, late), Step::Write { until: a });
        assert_eq!(d.step(at, late + 39 * MS), Step::Write { until: a });
        assert_eq!(d.step(at, late + 40 * MS), Step::Leave(None));
    }

    #[test]
    fn a_stop_or_all_departing_leaves_at_once() {
        for class in [Class::Stop, Class::AllDeparting] {
            let mut d = Drain::new(class, false, set(Role::Engine, false), 0);
            assert_eq!(d.step(seen(true, None), 0), Step::Leave(None));
        }
    }

    // Ungated, everything ends within the drain from SIGTERM.
    #[test]
    fn an_ungated_departure_ends_within_its_drain_of_sigterm() {
        let mut d = Drain::new(Class::Eviction, true, set(Role::Engine, false), S);
        assert_eq!(d.step(seen(true, None), S + DRAIN - 1), Step::HandOver);
        let left = Step::Leave(Some(Unfinished::HandOver));
        assert_eq!(d.step(seen(true, None), S + DRAIN), left);
        let mut d = Drain::new(Class::ScaleIn, true, set(Role::Engine, false), S);
        let left = Step::Leave(Some(Unfinished::Departure));
        assert_eq!(d.step(seen(false, None), S + DRAIN), left);
    }

    // Past T_gate it asks to depart ungated, then has the drain for the
    // commit and the writes.
    #[test]
    fn a_roll_gives_up_the_gate_at_t_gate_and_ends_its_drain_after() {
        let mut d = Drain::new(Class::Roll, true, set(Role::Engine, false), 0);
        let none = seen(false, None);
        assert_eq!(d.step(none, T_GATE - 1), Step::Wait { gated: true });
        assert_eq!(d.step(none, T_GATE), Step::Wait { gated: false });
        assert!(d.timed_out());
        let a = T_GATE + DRAIN - MS;
        let at = Some((a, true));
        let cut = Step::Leave(Some(Unfinished::Write));
        assert_eq!(d.step(seen(false, at), T_GATE + DRAIN), cut);
        // A commit in time is written until A.
        let mut d = Drain::new(Class::Roll, true, set(Role::Engine, false), 0);
        let at = Some((T_GATE + 10 * MS, true));
        let write = Step::Write {
            until: T_GATE + 10 * MS,
        };
        assert_eq!(d.step(seen(false, at), T_GATE - 1), write);
        assert_eq!(d.step(seen(false, at), T_GATE + 20 * MS), write);
        assert!(!d.timed_out());
    }

    // At 2 + W the witness has no T_gate, and an engine whose wait finds the
    // witness out of contact at T_gate waits on to the grace bound, 660 s.
    #[test]
    fn at_2_plus_w_a_wait_for_the_other_set_gives_up_only_at_the_grace_bound() {
        let grace_bound = 660 * S;
        let mut w = Drain::new(Class::Roll, true, set(Role::Witness, true), 0);
        let none = seen(false, None);
        assert_eq!(w.step(none, T_GATE), Step::Wait { gated: true });
        assert_eq!(w.step(none, grace_bound), Step::Wait { gated: false });

        let mut e = Drain::new(Class::Roll, true, set(Role::Engine, true), 0);
        let away = Seen {
            other_set: false,
            ..none
        };
        assert_eq!(e.step(away, T_GATE), Step::Wait { gated: true });
        // Once exempt it stays so, the witness back or not.
        assert_eq!(e.step(none, T_GATE + S), Step::Wait { gated: true });
        assert_eq!(e.step(none, grace_bound), Step::Wait { gated: false });

        // The witness in contact at T_gate: no exemption.
        let mut e = Drain::new(Class::Roll, true, set(Role::Engine, true), 0);
        assert_eq!(e.step(none, T_GATE), Step::Wait { gated: false });
        // At N the witness's absence means nothing.
        let mut e = Drain::new(Class::Roll, true, set(Role::Engine, false), 0);
        assert_eq!(e.step(away, T_GATE), Step::Wait { gated: false });
        // An unknown departure is gated but never exempt.
        let mut w = Drain::new(Class::Unknown, false, set(Role::Witness, true), 0);
        assert_eq!(w.step(away, T_GATE), Step::Wait { gated: false });
        let mut e = Drain::new(Class::Unknown, false, set(Role::Engine, true), 0);
        assert_eq!(e.step(away, T_GATE), Step::Wait { gated: false });
    }

    #[test]
    fn a_departing_leader_appends_nothing_and_goes_silent_once_a_successor_caught_up() {
        let mut s = Silence::new(false);
        s.depart();
        assert_eq!(s.observe(true, true, false), None);
        assert!(
            s.handing_over(),
            "it appends nothing while a successor is there"
        );
        assert_eq!(s.observe(true, true, true), Some(false));
        assert_eq!(
            s.observe(true, true, true),
            Some(false),
            "asserted each period"
        );
        // Out of contact for a period but not held silent: it stays silent.
        assert_eq!(s.observe(true, true, false), Some(false));
        // No successor left: heartbeats on, and it leads on, appending.
        assert_eq!(s.observe(true, false, false), Some(true));
        assert!(!s.handing_over());
        assert_eq!(s.observe(true, false, false), None);
        assert_eq!(s.observe(true, true, true), Some(false));
        assert_eq!(s.observe(false, false, false), Some(true), "another leads");
        assert!(!s.handing_over());
    }

    // A diverged leader beside a committing donor hands over as a
    // departing one does, its election off while silent, since it commits
    // nothing and takes no resync while it leads. Once another leads it
    // elects again, and once it no longer diverges its silence ends.
    #[test]
    fn a_diverged_leader_hands_over_by_silence() {
        let mut s = Silence::new(false);
        s.diverge(true);
        assert_eq!(s.observe(true, true, false), None);
        assert!(s.handing_over(), "it appends nothing");
        assert_eq!(s.elect(), None);
        assert_eq!(s.observe(true, true, true), Some(false));
        assert_eq!(s.elect(), Some(false), "silent");
        assert_eq!(s.observe(false, true, false), Some(true), "another leads");
        assert_eq!(s.elect(), Some(true));
        assert_eq!(s.elect(), None, "once");
        assert_eq!(s.observe(true, true, true), Some(false), "it won again");
        assert_eq!(s.elect(), Some(false));
        s.diverge(false);
        assert_eq!(s.observe(true, true, true), Some(true), "resynced");
        assert!(!s.handing_over());
        assert_eq!(s.elect(), Some(true));
        assert_eq!(s.observe(true, true, true), None, "it leads on");
    }

    // A diverged engine leaves the election to others for a hand-over and a
    // sixth from each new leader, one it deposed or not, so another diverged
    // one that wins in between does not hand the lead back to it. It elects
    // again past that, as a leader, once it no longer diverges, and once its
    // clock stepped back.
    #[test]
    fn a_diverged_engine_leaves_the_election_to_others_after_each_new_leader() {
        let h = hand_over(crate::config().election_timeout_max);
        let wait = h + h / 6;
        let mut s = Silence::new(false);
        s.diverge(true);
        let at = |s: &mut Silence, leader, now| {
            s.follow(leader, now, h);
            s.observe(leader == Some(1), true, false);
            s.elect()
        };
        assert_eq!(at(&mut s, Some(2), 0), Some(false));
        assert_eq!(at(&mut s, None, S), Some(false), "2 is silent");
        assert_eq!(at(&mut s, Some(3), 2 * S), Some(false), "anew");
        assert_eq!(at(&mut s, Some(3), 2 * S + wait - 1), Some(false));
        assert_eq!(at(&mut s, Some(3), 2 * S + wait), Some(true));
        assert_eq!(at(&mut s, Some(3), 3 * S + wait), None);
        assert_eq!(at(&mut s, Some(2), 10 * S), Some(false));
        assert_eq!(at(&mut s, Some(1), 11 * S), Some(true), "it leads");
        assert_eq!(at(&mut s, Some(2), 12 * S), Some(false));
        assert_eq!(at(&mut s, Some(2), 11 * S), Some(true), "stepped back");
        assert_eq!(at(&mut s, Some(3), 12 * S), Some(false));
        s.diverge(false);
        assert_eq!(at(&mut s, Some(2), 13 * S), Some(true), "sound again");
        assert_eq!(at(&mut s, Some(3), 14 * S), None);
    }

    // Two diverged engines beside a sound one that departs: it is a
    // successor, but its election stays off. The leader falls silent once
    // the successor caught up, so its silence lapses later than a hand-over
    // from its win. The other one's election is still off by then:
    // otherwise it campaigns first, and the two hand the lead to each other.
    #[test]
    fn a_diverged_leaders_silence_lapses_before_another_diverged_one_campaigns() {
        let h = hand_over(crate::config().election_timeout_max);
        let (mut leader, mut other) = (Silence::new(false), Silence::new(false));
        leader.diverge(true);
        other.diverge(true);
        for now in (0..2 * h).step_by(crate::contact::PERIOD as usize) {
            leader.follow(Some(1), now, h);
            other.follow(Some(1), now, h);
            let lapsed = leader.lapse(now, h);
            leader.observe(true, true, now >= 100 * MS);
            other.observe(false, true, false);
            assert_ne!(other.elect(), Some(true), "it campaigns at {now}");
            if lapsed == Some(true) {
                return assert!(!leader.handing_over(), "it leads on");
            }
        }
        panic!("the silence never lapsed");
    }

    // A successor that never campaigns gets the diverged leader back: its
    // silence ends after a hand-over's length, the election on again, and
    // it leads on, appending, for as long before it hands over anew.
    #[test]
    fn a_diverged_leaders_silence_lapses_after_a_hand_over() {
        let h = hand_over(crate::config().election_timeout_max);
        assert_eq!(h, 3_600 * MS);
        let mut s = Silence::new(false);
        s.diverge(true);
        assert_eq!(s.lapse(0, h), None);
        assert_eq!(s.observe(true, true, true), Some(false));
        assert_eq!(s.elect(), Some(false));
        assert_eq!(s.lapse(100 * MS, h), None, "the silence begins");
        assert_eq!(s.lapse(100 * MS + h - 1, h), None);
        assert_eq!(s.observe(true, true, true), Some(false));
        assert_eq!(s.lapse(100 * MS + h, h), Some(true), "it leads again");
        assert_eq!(s.observe(true, true, true), None);
        assert!(!s.handing_over(), "it appends");
        assert_eq!(s.elect(), Some(true));
        assert_eq!(s.lapse(100 * MS + 2 * h - 1, h), None);
        assert_eq!(s.observe(true, true, true), None, "for a hand-over");
        assert_eq!(s.lapse(100 * MS + 2 * h, h), None);
        assert_eq!(s.observe(true, true, true), Some(false), "anew");
    }

    // The bound holds for every cause of a silence: a departing leader and
    // the witness whose successor never campaigns lead again within a
    // hand-over, the election on, and hand over anew after as long.
    #[test]
    fn a_departing_or_witness_leaders_silence_lapses_after_a_hand_over() {
        let h = hand_over(crate::config().election_timeout_max);
        let mut departing = Silence::new(false);
        departing.depart();
        for s in [&mut departing, &mut Silence::new(true)] {
            assert_eq!(s.observe(true, true, true), Some(false));
            assert_eq!(s.lapse(0, h), None, "the silence begins");
            assert_eq!(s.lapse(h - 1, h), None);
            assert_eq!(s.observe(true, true, true), Some(false));
            assert_eq!(s.lapse(h, h), Some(true), "it leads again");
            assert_eq!(s.observe(true, true, true), None);
            assert!(!s.handing_over(), "it appends");
            assert_eq!(s.elect(), Some(true));
            assert_eq!(s.lapse(2 * h - 1, h), None);
            assert_eq!(s.observe(true, true, true), None);
            assert_eq!(s.lapse(2 * h, h), None);
            assert_eq!(s.observe(true, true, true), Some(false), "anew");
        }
    }

    // Its election goes off with the heartbeats and stays off once another
    // leads. While it leads with no successor left it is on, and it stays
    // on when a successor comes back behind its log: that successor may
    // hold a newer term from a lost campaign, depose it and not win.
    #[test]
    fn a_departing_leader_elects_again_while_it_leads_without_a_successor() {
        let mut s = Silence::new(false);
        s.depart();
        s.observe(true, true, false);
        assert_eq!(s.elect(), None, "it leads and hands over");
        s.observe(true, true, true);
        assert_eq!(s.elect(), Some(false), "silent");
        s.observe(true, false, false);
        s.last_sound(true);
        assert_eq!(s.elect(), Some(true), "no successor left");
        s.observe(true, true, false);
        s.last_sound(false);
        assert_eq!(s.elect(), None, "a successor back, behind its log");
        s.observe(false, true, false);
        assert_eq!(s.elect(), None, "deposed");
        s.observe(true, true, true);
        assert_eq!(s.elect(), Some(false));
        s.observe(false, true, false);
        assert_eq!(s.elect(), Some(false), "another leads");
        s.last_sound(true);
        s.observe(false, false, false);
        assert_eq!(s.elect(), Some(true), "no other engine stays");
        s.last_sound(false);
        s.observe(false, true, false);
        assert_eq!(s.elect(), Some(false), "one that stays is back");
        // A voter that does not depart keeps its election, a witness
        // that hands over included.
        let mut w = Silence::new(true);
        w.observe(true, true, true);
        assert_eq!(w.elect(), None);
        w.observe(true, false, false);
        assert_eq!(w.elect(), None);
    }

    // Without a successor a departing leader keeps leading, so the gate
    // still passes the others' departures and the quorum gate still runs.
    #[test]
    fn a_departing_leader_without_a_successor_leads_on() {
        let mut s = Silence::new(false);
        s.depart();
        assert_eq!(s.observe(true, false, false), None);
        assert!(!s.handing_over());
    }

    #[test]
    fn a_witness_leader_hands_over_once_an_engine_caught_up_and_leads_on_until_then() {
        let mut s = Silence::new(true);
        assert_eq!(s.observe(true, true, false), None);
        assert!(!s.handing_over(), "it appends until an engine caught up");
        assert_eq!(s.observe(true, true, true), Some(false));
        assert!(s.handing_over());
        assert_eq!(s.observe(false, false, false), Some(true));
        assert!(!s.handing_over());
        // An engine leader that does not depart never goes silent.
        let mut e = Silence::new(false);
        assert_eq!(e.observe(true, true, true), None);
        assert!(!e.handing_over());
    }
}
