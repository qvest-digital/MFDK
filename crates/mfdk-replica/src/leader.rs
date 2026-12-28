//! The leader's turn on the write path.
//!
//! Commands a replica received reach the leader's queue through
//! [`Leader::receive`]. Each turn the leader enables the command digests
//! every engine voter announces, stamps the queued commands against the
//! floor P from the contact core's estimate E, and packs them into
//! entries for the caller to append. What the leader refuses never
//! reaches the log.
//!
//! ```text
//! receive -> queue
//! turn:  slack -> Lead      E, P <- Contact
//!        to_enable(enabled, announced) -> EnableCommands entry
//!        per command: too_old? enabled? stamp: too far ahead? too soon
//!        under `late: reject`? expired? has_room? -> Batch
//!        -> entries
//! written(index, entry) -> Lead::stamped
//! depart: Contact::grant -> Departure entries at the floor
//! ```

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use mfdk_time::{IndexMath, W_ARM_NS};

use crate::admission::{Admission, to_enable, too_old};
use crate::baseline::{Current, Naming, Splice, awaits_successor, successor};
use crate::contact::Contact;
use crate::decide::{FaultVerdict, Unresolved, on_fault, unattributed, verdict};
use crate::entry::{
    Batch, Body, CANCEL, CommandDigest, CommandId, Decl, Decls, Entry, Envelope, IS05, IS12, Late,
    Stamp, Verdict, Void, When,
};
use crate::observe::{ClockJudge, Liveness, Observed, retimed};
use crate::stamp::Lead;
use crate::timeline::{Commands, Slot};

/// Whether a followed input's flow of a digest and definition builds the
/// lane.
pub type Passes<'a> = &'a (dyn Fn(u16, u64, &str) -> bool + Sync);

/// How long a lane takes to build at most where no engine reported its
/// build time, before any lane ran: the build lead of a fresh start.
pub const BUILD_NS: u64 = 50_000_000;

/// How long the last engine of the key the log names last is kept from
/// departing for one that could follow it but is not ready, in ns: that one
/// turns ready again within a few ticks of what stalled it.
pub const HOLD: u64 = 1_000_000_000;

/// How long an engine out of contact counts as one that could follow, in
/// ns: a stall ends sooner, and one that is gone holds nothing up longer.
const LAPSE: u64 = 500_000_000;

/// Why the leader refused a command.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Keyed, and received so long ago that its idempotency record could
    /// be retired before it commits.
    IdempotencyExpired,
    /// Its digest is not enabled, and not every engine voter announces it.
    NotEnabled,
    /// The pending set has no room for it.
    ScheduleFull,
    /// Larger than an envelope may be, so no entry holds it.
    TooLarge,
    /// A cancel whose arguments are not a command id.
    Malformed,
    /// Asked for an instant below the earliest the set can make, under
    /// `late: reject`; the earliest is given.
    TooSoon { earliest: u64 },
    /// Asked for an instant further past the stamping floor P than its
    /// declaration allows.
    TooFarAhead,
    /// Its apply point lies past the instant it expires at.
    Expired,
}

/// Why a command handed to the leader got no stamp.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forward {
    /// The leader refused it.
    Refused(Refused),
    /// The replica it reached does not lead, or stopped leading before
    /// its turn stamped it.
    NotLeading,
    /// A singleton took it and ended before it answered: it can have
    /// applied, and can still apply after a restart.
    Unknown,
}

impl Refused {
    /// The code the API answers it with.
    pub fn code(self) -> &'static str {
        match self {
            Refused::IdempotencyExpired => "idempotency_expired",
            Refused::NotEnabled => "command_unavailable",
            Refused::ScheduleFull => "schedule_full",
            Refused::TooLarge => "too_large",
            Refused::Malformed => "malformed",
            Refused::TooSoon { .. } => "too_soon",
            Refused::TooFarAhead => "too_far_ahead",
            Refused::Expired => "expired",
        }
    }
}

/// The refusal a stamp gets under its command's timing: a request further
/// than `max_ahead` past the floor `floor`, one stamped late under
/// `late: reject`, or one applying past its `expires`.
fn refusal(envelope: &Envelope, stamp: &Stamp, floor: u64, max_ahead: u64) -> Option<Refused> {
    if let When::Absolute(t) = envelope.requested
        && t > floor.saturating_add(max_ahead)
    {
        return Some(Refused::TooFarAhead);
    }
    if stamp.late_by > 0 && envelope.late == Late::Reject {
        return Some(Refused::TooSoon {
            earliest: stamp.apply_at,
        });
    }
    if envelope.expires.is_some_and(|x| stamp.apply_at > x) {
        return Some(Refused::Expired);
    }
    None
}

/// What one turn produced: the entries to append in order, and the
/// commands refused.
#[derive(Debug, Default)]
pub struct Turn {
    pub entries: Vec<Entry>,
    pub refused: Vec<(CommandId, Refused)>,
}

pub struct Leader {
    lead: Lead,
    decls: Decls,
    queue: VecDeque<Envelope>,
    term: u64,
    build: u64,
    /// Entries whose decision the caller handed to the log and the log
    /// read does not hold yet: a write past its wait may still append it.
    handed: BTreeSet<u64>,
    /// Commands this leader decided for a fault, by log index and
    /// position, while a fault still falls on them.
    faulted: BTreeSet<(u64, u32)>,
    /// Units judged, while the baseline still reports them.
    judged: BTreeSet<(u16, u64)>,
    /// The engines whose hash equalled the baseline's on the last unit
    /// judged, or, while the set has none, the engines of the first unit
    /// a strict majority agreed on; `None` before one.
    with_base: Option<Vec<crate::NodeId>>,
    /// Whether `with_base` holds the first majority unit judged while
    /// the set has no baseline.
    majority_base: bool,
    naming: Naming,
    /// The departures stamped in this term, of voters the configuration
    /// still names.
    granted: Vec<(crate::NodeId, crate::depart::Class)>,
    /// Since when a departure waits for an engine that may follow it.
    awaiting: Option<u64>,
    /// The liveness votes on the inputs, once [`Leader::inputs`] ran.
    liveness: Option<Liveness>,
    clocks: ClockJudge,
    /// The input, apply point, digest and new count of the building flow
    /// this leader restamped last in its term.
    restamped: Option<(u16, u64, u64, u8)>,
    /// The latest apply point of a followed flow this leader stamped in its
    /// term while the lane was building.
    followed_at: Option<u64>,
    /// The latest apply point an immediate command got: the next one
    /// applies no earlier, though the lead may have fallen since.
    immediate_at: u64,
}

/// Whether `envelope` applies in the order it was accepted in: a command of
/// the function for no instant of its own. The framework's own hold no other
/// up: a cancel may still pass its target, an activation locks its port.
fn in_order(envelope: &Envelope) -> bool {
    envelope.requested == When::Immediate && !envelope.name.starts_with("mfdk.")
}

/// Marks each candidate off base whose hash differed from the baseline's
/// on the last unit judged, `with_base` the engines whose hash equalled it,
/// or that was not compared there; every one before a unit is judged, as
/// a leader that judged none knows no engine that agreed.
fn off_base(candidates: &mut [crate::baseline::Candidate], with_base: Option<&[crate::NodeId]>) {
    for c in candidates {
        c.off_base = with_base.is_none_or(|w| !w.contains(&c.id));
    }
}

/// The entry for the verdict `v` on a unit, or none where it diverges
/// nobody. One that agrees with an engine no committed verdict agreed with
/// yet is committed too: it ranks that engine.
fn unit_verdict(
    contact: &Contact,
    (output, unit): (u16, u64),
    v: crate::verify::Verdict,
    now: u64,
) -> Option<Entry> {
    let verifies = v.agreed.iter().any(|&a| !contact.verified(a));
    let engines = contact.engines();
    (!v.diverged.is_empty() || verifies).then(|| Entry {
        e_ns: contact.estimate(now).unwrap_or(0),
        floor_ns: contact.floor().unwrap_or(0),
        body: Body::UnitVerdict {
            output,
            unit,
            majority: engines <= 2 || 2 * v.agreed.len() > engines,
            diverged: v.diverged,
            agreed: v.agreed,
        },
    })
}

impl Leader {
    /// The write path of a leader stamping with `lead`, and stamping and
    /// deciding commands under `decls`: how far ahead each may lie,
    /// whether it sets or steps, and whether it locks. A command without a
    /// declaration is a `set` 300 s ahead at most.
    pub fn new(lead: Lead, decls: Decls) -> Leader {
        Leader {
            lead,
            decls,
            queue: VecDeque::new(),
            term: 0,
            build: 0,
            faulted: BTreeSet::new(),
            handed: BTreeSet::new(),
            judged: BTreeSet::new(),
            with_base: None,
            majority_base: false,
            naming: Naming::default(),
            granted: Vec::new(),
            awaiting: None,
            liveness: None,
            clocks: ClockJudge::default(),
            restamped: None,
            followed_at: None,
            immediate_at: 0,
        }
    }

    /// Takes up the order of the commands an earlier leader stamped:
    /// `commands` holds every one that committed.
    pub fn resume(&mut self, commands: &Commands) {
        let pending = commands.pending().filter(|(_, e)| in_order(e));
        self.immediate_at = pending.map(|(slot, _)| slot.0).max().unwrap_or(0);
    }

    /// The stamping floor for the estimate `e`, the lead at least that of
    /// the largest values `contact` holds in force or stored from `e` on.
    /// An entry so stamped is in time under the values at its apply point
    /// whatever change, committed or not, lies between.
    fn floor(&mut self, math: &impl IndexMath, contact: &Contact, e: u64) -> u64 {
        self.lead.least(contact.largest_from(e).lead_min());
        self.lead.floor(math, e, contact.floor().unwrap_or(0))
    }

    /// Whether commands wait in the queue for a turn to stamp them.
    pub fn queued(&self) -> bool {
        !self.queue.is_empty()
    }

    /// Drops the queued commands received before `before`, TAI ns, whose
    /// receiving replicas answered them already, and returns their ids.
    pub fn unqueue(&mut self, before: u64) -> Vec<CommandId> {
        let (stale, kept) = std::mem::take(&mut self.queue)
            .into_iter()
            .partition(|e| e.received.tai < before);
        self.queue = kept;
        stale.into_iter().map(|e: Envelope| e.id).collect()
    }

    fn decl(&self, name: &str) -> Decl {
        self.decls.get(name).cloned().unwrap_or_default()
    }

    fn enter(&mut self, term: u64) {
        if term != self.term {
            self.lead.new_term();
            self.term = term;
            self.granted.clear();
            self.awaiting = None;
            self.restamped = None;
            self.followed_at = None;
            self.handed.clear();
        }
    }

    /// Queues a command this replica received, or one forwarded to it,
    /// unless it is larger than an envelope may be.
    pub fn receive(&mut self, envelope: Envelope) -> Result<(), Refused> {
        if crate::entry::size(&envelope) > crate::entry::MAX_ENVELOPE {
            return Err(Refused::TooLarge);
        }
        if envelope.name == CANCEL && envelope.cancels().is_none() {
            return Err(Refused::Malformed);
        }
        self.queue.push_back(envelope);
        Ok(())
    }

    /// One turn at `now`, in term `term`, the next entry going to log
    /// index `next_index`. `announced` holds the `Hello` digests of each
    /// engine voter and learner of the configuration. Without an estimate
    /// E the queue waits, and so it does while a member or learner reports
    /// another config hash ([`Contact::config_mismatch`]).
    #[expect(
        clippy::too_many_arguments,
        reason = "what one turn reads, each from its own owner"
    )]
    pub fn turn(
        &mut self,
        math: &impl IndexMath,
        contact: &mut Contact,
        admission: &Admission,
        announced: &[&[(String, CommandDigest)]],
        term: u64,
        next_index: u64,
        now: u64,
    ) -> Turn {
        self.enter(term);
        for (from, s) in contact.take_slack() {
            self.lead.record(from, s.log_index, s.slack_ns, now);
        }
        self.lead.advance(now);
        let mut turn = Turn::default();
        let Some(e) = contact.estimate(now) else {
            return turn;
        };
        let floor = self.floor(math, contact, e);
        contact.raise_floor(floor);
        let enable = to_enable(admission.enabled(), announced.iter().copied());
        if !enable.is_empty() {
            turn.entries.push(Entry {
                e_ns: e,
                floor_ns: floor,
                body: Body::EnableCommands(enable.clone()),
            });
        }
        self.build = contact.build_lead(now);
        if contact.config_mismatch(now) || contact.restart_unbuilt(now) {
            return turn;
        }
        let mut batch = Batch::new(e, floor);
        let mut index = next_index + turn.entries.len() as u64;
        let mut position = 0;
        while let Some(envelope) = self.queue.pop_front() {
            let enabled = envelope.name == CANCEL
                || admission.is_enabled(&envelope.name, &envelope.digest)
                || enable.contains(&(envelope.name.clone(), envelope.digest));
            let refused = if envelope.idem.is_some() && too_old(envelope.received.tai, e) {
                Some(Refused::IdempotencyExpired)
            } else if !enabled {
                Some(Refused::NotEnabled)
            } else {
                None
            };
            if let Some(why) = refused {
                turn.refused.push((envelope.id, why));
                continue;
            }
            let requested = envelope.requested;
            // A connection needs its flow opened by then on every replica.
            let build = match envelope.name.starts_with(IS05) {
                true => self.build.max(BUILD_NS),
                false => self.build,
            };
            let mut stamp = self.lead.stamp(math, floor, build, requested, false, term);
            let ordered = in_order(&envelope);
            if ordered {
                stamp.apply_at = stamp.apply_at.max(self.immediate_at);
            }
            let max_ahead = self.decl(&envelope.name).max_ahead;
            if let Some(why) = refusal(&envelope, &stamp, floor, max_ahead) {
                turn.refused.push((envelope.id, why));
                continue;
            }
            // The slot it gets: in this entry, or first in the next.
            let next = !batch.is_empty() && !batch.fits(&envelope, &stamp);
            let slot = if next {
                (stamp.apply_at, index + 1, 0)
            } else {
                (stamp.apply_at, index, position)
            };
            // A cancel takes no room, as it frees its target's, and an
            // IS-12 write none, as it is never pending.
            if ![CANCEL, IS12].contains(&&*envelope.name)
                && !admission.has_room(e, &slot, &envelope)
            {
                turn.refused.push((envelope.id, Refused::ScheduleFull));
                continue;
            }
            if next {
                turn.entries
                    .push(std::mem::replace(&mut batch, Batch::new(e, floor)).finish());
                index += 1;
                position = 0;
            }
            if ordered {
                self.immediate_at = stamp.apply_at;
            }
            if batch.push(envelope, stamp).is_err() {
                unreachable!("an envelope `receive` took fits an empty entry");
            }
            position += 1;
        }
        if !batch.is_empty() {
            turn.entries.push(batch.finish());
        }
        turn
    }

    /// Decides each committed entry an engine voter in contact reports
    /// unresolved that this leader has not decided yet: one
    /// [`Body::Decide`] entry each, for the caller to append. `log` holds
    /// this leader's log in order, at least from the lowest index decided,
    /// and an entry whose decision it holds is not decided again;
    /// `keys` names the JSON Pointers a command sets.
    ///
    /// A command this leader has taken out applied here, and one some
    /// voter applied stands; so does one applying at or after the point a
    /// restamp would give it. Any other is decided only once every engine
    /// voter in contact that processes has processed past its apply point,
    /// or is halted and holds it unresolved, so none can still apply it
    /// there, and an entry only once each of its
    /// commands can be. A fault Void still to take effect on this leader's
    /// timeline is decided the same way, with an engine voter that holds it
    /// unresolved counted as past it, since one its fault halted never
    /// processes past it; it is restamped however often it was late, never
    /// voided. An entry with a command a reported fault falls on
    /// is left to [`Leader::faults`], whether this leader holds it pending
    /// or took it out. A command later in this log counts against a
    /// restamp whether or not it committed, or admission took it: that
    /// voids more, never reverts a newer command. A late `InputFlow` is
    /// decided once every engine voter in contact processed past its apply
    /// point or holds it unresolved; one the build is on is restamped past
    /// the floor by [`W_ARM_NS`] doubled at each restamp, up to 8
    /// [`W_ARM_NS`], or voided superseded where a later `InputFlow` of its
    /// input in this log, committed or not, applies after it and at or
    /// before that point; any other late input observation stands, with no
    /// verdict. Nothing is decided before an entry of this term committed,
    /// so a decision an earlier term
    /// appended is applied to `commands` before this leader decides again.
    #[expect(
        clippy::too_many_arguments,
        reason = "what one turn reads, each from its own owner"
    )]
    pub fn decide(
        &mut self,
        math: &impl IndexMath,
        contact: &mut Contact,
        commands: &Commands,
        log: &[(u64, Entry)],
        keys: impl Fn(&Envelope) -> Vec<String>,
        term: u64,
        now: u64,
    ) -> Vec<Entry> {
        self.enter(term);
        let Some(commit) = contact
            .last_committed()
            .filter(|c| c.leader_id.term == term)
        else {
            return Vec::new();
        };
        // A peer may still report indices from the previous group.
        // Deciding a future index would suppress its real decision.
        let mut unresolved = contact.unresolved_anywhere(now);
        unresolved.retain(|&index| index <= commit.index);
        // While no engine processes a tick, as before a lane that follows
        // inputs starts, the estimate is the clock, as in `inputs`.
        let building = !commands.followed().is_empty();
        let Some(e) = contact.estimate(now).or(building.then_some(now)) else {
            return Vec::new();
        };
        let floor = self.floor(math, contact, e);
        contact.raise_floor(floor);
        let build = contact.build_lead(now);
        let stamp = self
            .lead
            .stamp(math, floor, build, When::Immediate, true, term);
        let restamp_at = stamp.apply_at;
        let void_at = void_stamp(stamp, e);
        let faults = contact.faults(now);
        let placed = placed(log);
        let mut entries = Vec::new();
        let decided = self.decided_indices(log);
        'entries: for &index in unresolved.difference(&decided) {
            // A fault Void stands where some voter took it in time, or at or
            // past the restamp point, and is restamped once none can take
            // it in time. It has no envelope and nothing supersedes it, so
            // it is never voided, however often it was late.
            if let Some((a_v, count)) = commands.void_at(index) {
                let Some(verdict) =
                    void_verdict(contact, index, (a_v, count), now, restamp_at, void_at)
                else {
                    continue;
                };
                entries.push(Entry {
                    e_ns: e,
                    floor_ns: floor,
                    body: Body::Decide {
                        index,
                        verdicts: vec![verdict],
                    },
                });
                continue;
            }
            // A late followed flow the build is on is restamped where the
            // lane will be built, or voided where a later flow of its
            // input committed, which a restamp would revert. Any other
            // late flow stands.
            if let Some((origin, input, digest, at, count)) = flow_at(log, index) {
                let count = count.saturating_add(1);
                let armed = self.armed(math, floor, building_lead(count), term);
                let verdict = if contact.applied_by_some(index, at, now) || at >= restamp_at {
                    None
                } else if !contact.processed_or_holding(index, at, now) {
                    continue;
                } else if !(commands.observed()).built_on(commands.followed(), input, at, digest) {
                    None
                } else if superseded(log, (origin, input, at), armed) {
                    Some(Verdict::Void(Void::Superseded))
                } else {
                    self.restamped = Some((input, at, digest, count));
                    let lead_ns = building_lead(count);
                    mfdk_obs::log::log(
                        mfdk_obs::log::events::REPLICA_BUILD_RESTAMPED,
                        &format!(
                            "restamped the building flow of input {input}: restamp {count}, lead {} ms",
                            lead_ns / 1_000_000
                        ),
                        serde_json::json!({"input": input, "restamps": count, "lead_ns": lead_ns}),
                    );
                    Some(Verdict::Restamp {
                        apply_ns: armed,
                        count,
                    })
                };
                entries.push(Entry {
                    e_ns: e,
                    floor_ns: floor,
                    body: Body::Decide {
                        index,
                        verdicts: verdict.into_iter().collect(),
                    },
                });
                continue;
            }
            // A fault's verdict decides the entry's commands first, whether
            // this leader still holds them pending or took them out.
            let mut commands_of = placed.keys().filter(|s| s.1 == index);
            if commands_of.any(|s| faults.iter().any(|(_, f)| f.covers(s))) {
                continue;
            }
            // A fault's Void in this log that is not applied to `commands` yet
            // takes a command out that is still pending there: a decision
            // now would let it stand.
            let voids = |e: &Entry| {
                matches!(e.body, Body::FaultVerdict { slot, void: Some(_) }
                    if commands.pending_of(index).any(|(s, _)| *s == slot))
            };
            if log.iter().any(|(_, e)| voids(e)) {
                continue;
            }
            let mut verdicts = Vec::new();
            let mut moved = false;
            for (slot, envelope) in commands.pending_of(index) {
                let position = slot.2 as usize;
                if verdicts.len() <= position {
                    verdicts.resize(position + 1, Verdict::Stands);
                }
                // A cancel of another entry that is decided before may take
                // this command out before a decision on it commits, and
                // every replica that did would diverge on one that moves
                // it. A cancel lies past its target in the log, so no two
                // entries wait on each other.
                let claims = |(s, e): (&Slot, &Envelope)| {
                    s.1 != index && s < slot && e.cancels() == Some(envelope.id)
                };
                if commands.pending().any(claims) {
                    continue 'entries;
                }
                // A cancel changes nothing before its target applies. While
                // its target is pending here it did not, so the cancel
                // stands, however late it committed.
                let target = envelope.cancels();
                let holds = target.is_some_and(|t| commands.pending().any(|(_, e)| e.id == t));
                if holds || contact.applied_by_some(index, slot.0, now) || slot.0 >= restamp_at {
                    continue;
                }
                if !contact.processed_past(index, slot.0, now) {
                    continue 'entries;
                }
                if target.is_some() {
                    verdicts[position] = Verdict::Void(Void::TooLate);
                    continue;
                }
                let own = keys(envelope);
                let sets = |e: &Envelope| self.decl(&e.name).set;
                let later = reverted(&placed, index, slot.0, restamp_at, &keys, sets);
                let scheduled = matches!(envelope.requested, When::Absolute(_));
                let c = Unresolved {
                    late: envelope.late,
                    restamps: commands.restamps(slot),
                    released: self.decl(&envelope.name).lock && scheduled && slot.0 < floor,
                    keys: &own,
                };
                verdicts[position] = verdict(&c, later.iter().map(|k| &k[..]), restamp_at);
                moved |=
                    in_order(envelope) && matches!(verdicts[position], Verdict::Restamp { .. });
            }
            if moved {
                self.immediate_at = self.immediate_at.max(restamp_at);
            }
            entries.push(Entry {
                e_ns: e,
                floor_ns: floor,
                body: Body::Decide { index, verdicts },
            });
        }
        entries
    }

    fn decided_indices(&mut self, log: &[(u64, Entry)]) -> BTreeSet<u64> {
        // A decision in this leader's log, committed or not, or handed to
        // it, is not made again; one never handed is. A second decision on
        // one entry would read its moved commands as taken out here.
        let mut decided: BTreeSet<u64> = log
            .iter()
            .filter_map(|(_, e)| match e.body {
                Body::Decide { index, .. } => Some(index),
                _ => None,
            })
            .collect();
        self.handed.retain(|i| !decided.contains(i));
        decided.extend(&self.handed);
        decided
    }
    /// Decides, at `now`, each command a fault falls on that an engine
    /// voter counted at `now` reports ([`Contact::faults`]): one
    /// [`Body::FaultVerdict`] each, for the caller to append, by
    /// [`on_fault`] over what each engine voter reports of it
    /// ([`Contact::seen`]). `log` holds this leader's log in order, at least
    /// from the lowest index a fault falls on; a command it already holds a
    /// verdict on is not decided again. `capped`, given the contact core,
    /// says whether the hold cap ([`crate::withhold::hold_cap`]) of the tick
    /// a command at an apply point applies in has passed. The Voids are
    /// stamped in `term`.
    ///
    /// A Void applies at A_v, stamped as a restamp is, with the lead and the
    /// extra lead of a decision: the replicas the fault halted restore and
    /// resume at that one tick. Every Void of one call takes the same A_v.
    /// Without an estimate E nothing is decided.
    ///
    /// The second element is the tick at which a majority of the engine
    /// voters halted on a fault that falls on no command, if one did: the
    /// alarm `process_fault_unattributed`, with nothing to void.
    pub fn faults(
        &mut self,
        math: &impl IndexMath,
        contact: &mut Contact,
        log: &[(u64, Entry)],
        capped: impl Fn(&Contact, u64) -> bool,
        term: u64,
        now: u64,
    ) -> (Vec<Entry>, Option<u64>) {
        self.enter(term);
        let faults = contact.faults(now);
        let engines = contact.engines();
        let halted: Vec<u64> = faults
            .iter()
            .filter(|(_, f)| f.commands.is_none())
            .map(|(_, f)| f.at)
            .collect();
        let alarm = unattributed(engines, &halted);
        let placed = placed(log);
        let decided: BTreeSet<(u64, u32)> = log
            .iter()
            .filter_map(|(_, e)| match e.body {
                Body::FaultVerdict { slot, .. } => Some((slot.1, slot.2)),
                _ => None,
            })
            .collect();
        let covered: BTreeSet<Slot> = faults
            .iter()
            .filter_map(|(_, f)| f.commands)
            .flat_map(|(first, last)| placed.range(first..=last).map(|(s, _)| *s))
            .collect();
        self.faulted
            .retain(|d| covered.iter().any(|s| (s.1, s.2) == *d));
        let Some(e) = contact.estimate(now).filter(|_| !covered.is_empty()) else {
            return (Vec::new(), alarm);
        };
        let floor = self.floor(math, contact, e);
        contact.raise_floor(floor);
        let build = contact.build_lead(now);
        let stamp = self
            .lead
            .stamp(math, floor, build, When::Immediate, true, self.term);
        // A short stamp holds back this call's Voids only.
        let void_at = void_stamp(stamp, e);
        let mut entries = Vec::new();
        for slot in covered {
            let id = (slot.1, slot.2);
            if decided.contains(&id) || self.faulted.contains(&id) {
                continue;
            }
            let void = match on_fault(engines, &contact.seen(&slot, now), capped(contact, slot.0)) {
                FaultVerdict::Wait => continue,
                FaultVerdict::Void(stage) => match void_at {
                    Some(apply_ns) => Some((stage, apply_ns)),
                    None => continue,
                },
                FaultVerdict::Stands | FaultVerdict::Resync(_) => None,
            };
            self.faulted.insert(id);
            entries.push(Entry {
                e_ns: e,
                floor_ns: floor,
                body: Body::FaultVerdict { slot, void },
            });
        }
        (entries, alarm)
    }

    /// Judges, at `now`, every unit the baseline `baseline` reports once
    /// every engine producing reports it too
    /// ([`Contact::unit_records`]), and returns a [`Body::UnitVerdict`]
    /// for each that diverges a replica ([`crate::verify::verdict`]). The
    /// second element names the units without a strict majority, which
    /// are alarmed.
    pub fn verify(
        &mut self,
        contact: &Contact,
        baseline: crate::NodeId,
        now: u64,
    ) -> (Vec<Entry>, Vec<(u16, u64)>) {
        let theirs: BTreeSet<(u16, u64)> = contact
            .units_by(baseline, now)
            .into_iter()
            .map(|r| (r.output, r.unit))
            .collect();
        self.judged.retain(|u| theirs.contains(u));
        let (mut entries, mut alarms) = (Vec::new(), Vec::new());
        let pending: Vec<_> = theirs.difference(&self.judged).copied().collect();
        for (output, unit) in pending {
            let Some(records) = contact.unit_records(output, unit, now) else {
                continue;
            };
            self.judged.insert((output, unit));
            if let Some((_, b)) = records.iter().find(|(v, _)| *v == baseline) {
                let same = |r: &crate::report::UnitRecord| {
                    r.fingerprint == b.fingerprint && r.hash == b.hash
                };
                let ids = records.iter().filter(|(_, r)| same(r)).map(|(v, _)| *v);
                self.with_base = Some(ids.collect());
                self.majority_base = false;
            }
            let Some(v) = crate::verify::verdict(&records, baseline) else {
                continue;
            };
            if v.disagreement {
                alarms.push((output, unit));
            }
            entries.extend(unit_verdict(contact, (output, unit), v, now));
        }
        (entries, alarms)
    }

    /// The verdicts at `now`: on each unit the baseline reports
    /// ([`Leader::verify`]), or, while the set has no baseline, by strict
    /// majority alone ([`Leader::verify_unnamed`]); none before a naming.
    pub fn judge(&mut self, contact: &Contact, now: u64) -> (Vec<Entry>, Vec<(u16, u64)>) {
        match contact.baseline(now) {
            Some(baseline) => self.verify(contact, baseline, now),
            None if contact.unnamed(now) => (self.verify_unnamed(contact, now), Vec::new()),
            None => Default::default(),
        }
    }

    /// Judges, at `now` while the set has no baseline
    /// ([`Contact::unnamed`]), each unit an engine reports once every
    /// engine producing reports it too, by strict majority of the
    /// configured engines alone ([`crate::verify::majority`]): a unit
    /// without one names nobody. It lasts while the empty naming is in
    /// flight; the next naming is then by rank.
    pub fn verify_unnamed(&mut self, contact: &Contact, now: u64) -> Vec<Entry> {
        let mut units = BTreeSet::new();
        for v in contact.engine_voters().into_iter().chain([contact.me()]) {
            units.extend(contact.units_by(v, now).iter().map(|r| (r.output, r.unit)));
        }
        self.judged.retain(|u| units.contains(u));
        let engines = contact.engines();
        let mut entries = Vec::new();
        let pending: Vec<_> = units.difference(&self.judged).copied().collect();
        for (output, unit) in pending {
            let Some(records) = contact.unit_records(output, unit, now) else {
                continue;
            };
            let Some(v) = crate::verify::majority(&records, engines) else {
                continue;
            };
            self.judged.insert((output, unit));
            if !self.majority_base {
                self.with_base = Some(v.agreed.clone());
                self.majority_base = true;
            }
            entries.extend(unit_verdict(contact, (output, unit), v, now));
        }
        entries
    }

    /// The `Baseline` to append at `now`, if the rank order or the key
    /// changes ([`Naming::name`]). It is stamped at its floor, and applies
    /// there or [`Naming::backoff`] leads later, and no earlier than one
    /// before it; `splices` place each output's P and first unit
    /// for its start bound, and `target` is the digest of the revision a
    /// roll moves the engines to. Without an estimate E nothing is named.
    pub fn name(
        &mut self,
        math: &impl IndexMath,
        contact: &mut Contact,
        splices: &[Splice],
        target: Option<u64>,
        now: u64,
    ) -> Option<Entry> {
        let e = contact.estimate(now)?;
        let floor = self.floor(math, contact, e);
        let lead = self.lead.ns();
        // One that hangs counts as silent: it commits nothing, whatever it
        // reports.
        let tick = |s: &Splice| math.time_of(s.rate, 1) - math.time_of(s.rate, 0);
        let tick = splices.iter().map(tick).max();
        let hangs = |v| tick.is_some_and(|tick| contact.hangs(v, tick, now));
        let current = contact.current(math, splices, lead, now);
        let current = current.as_ref().map(|(named, silent, stalled)| Current {
            named,
            silent: *silent || named.order.first().is_some_and(|&v| hangs(v)),
            stalled: *stalled,
            engines: contact.engines(),
        });
        let mut candidates = contact.candidates(now);
        for c in candidates.iter_mut().filter(|c| hangs(c.id)) {
            (c.heard, c.committing, c.on_air, c.unheard) = (false, false, false, false);
        }
        off_base(&mut candidates, self.with_base.as_deref());
        let wait = self.naming.backoff(&candidates) * lead;
        // An earlier leader's naming can apply past the floor. One logged
        // after it applies no earlier: of two, every engine follows the
        // last logged, and a snapshot keeps them by apply point.
        let least = floor.max(contact.last_naming());
        let apply = self.lead.floor(math, e + wait, least);
        let named = self.naming.name(&candidates, current, target, apply, now)?;
        contact.raise_floor(floor);
        Some(Entry {
            e_ns: e,
            floor_ns: floor,
            body: Body::Baseline {
                order: named.order,
                key: named.key,
                versions: named.versions,
                apply_ns: apply,
            },
        })
    }

    /// The `Departure` entries to append at `now` in term `term`: one for
    /// each departure the gate grants ([`Contact::grant`]), stamped at the
    /// floor. Its apply point A is the floor, or the point the outputs
    /// switch to the key the log names last ([`Contact::switched`]) if
    /// that is later, so a voter that alone commits the old key writes up
    /// to the switch. The last ready engine of the key the log names last
    /// waits while an engine of another key could follow it
    /// ([`successor`]): the log holds that naming before the `Departure`.
    /// While none could but one may again in a moment
    /// ([`awaits_successor`]), it waits up to [`HOLD`].
    /// Every departure waits while the log does not hold a naming of
    /// another key this leader stamped. Without an estimate E nothing is
    /// stamped.
    pub fn depart(
        &mut self,
        math: &impl IndexMath,
        contact: &mut Contact,
        splices: &[Splice],
        term: u64,
        now: u64,
    ) -> Vec<Entry> {
        self.enter(term);
        (self.granted).retain(|&(v, class)| contact.member(v) && !contact.back(v, class));
        let mut grants = contact.grant(now, &self.granted);
        let switched = contact.switched(math, splices);
        if let Some((key, _)) = switched {
            let candidates = contact.candidates(now);
            let of = |v| candidates.iter().any(|c| c.id == v && c.key == Some(key));
            if !grants.iter().any(|g| of(g.0)) {
                self.awaiting = None;
            } else if successor(&candidates, key, contact.engines()).is_some()
                || awaits_successor(&candidates, key, |v| contact.heard_within(v, LAPSE, now))
                    && now < *self.awaiting.get_or_insert(now) + HOLD
            {
                grants.retain(|g| !of(g.0));
            }
        }
        // A naming stamped but not in the log yet would precede the entry.
        let logged = switched.map(|(key, _)| key);
        if self
            .naming
            .in_flight(now)
            .is_some_and(|k| Some(k) != logged)
        {
            grants.clear();
        }
        let Some(e) = contact.estimate(now).filter(|_| !grants.is_empty()) else {
            return Vec::new();
        };
        let floor = self.floor(math, contact, e);
        contact.raise_floor(floor);
        let apply_ns = switched.map_or(floor, |(_, at)| floor.max(at));
        self.granted.extend(&grants);
        grants
            .into_iter()
            .map(|(voter, class)| Entry {
                e_ns: e,
                floor_ns: floor,
                body: Body::Departure(crate::depart::Departure {
                    voter,
                    class,
                    apply_ns,
                }),
            })
            .collect()
    }

    /// The clock verdicts to enter at `now`, `out` the voters the state
    /// holds judged out ([`ClockJudge::turn`]).
    pub fn clocks(
        &mut self,
        contact: &Contact,
        out: &BTreeSet<crate::NodeId>,
        now: u64,
    ) -> Vec<Entry> {
        self.clocks.turn(contact, out, now)
    }

    /// The input observations to enter for `inputs` inputs on ticks of
    /// `tau` ns, stamped like any entry of this leader: `InputLiveness`
    /// once an input's readable vote held against the state in force for
    /// the hold ([`Liveness`]), on the route `route` gives an input at a
    /// tick ([`Commands::route`]) once the clock reached its apply point:
    /// until then the vote is on the flow the input leaves; and
    /// `InputFlow` and `InputHistory` from the engines' input records
    /// ([`Observed::input_entries`]) that were read under that route, `own`
    /// giving this replica's definition of an input's flow of a digest. The
    /// flow of an input in `followed`, which an output takes its geometry
    /// from, is entered only with its definition, and not again while it
    /// waits to apply
    /// unless its flow id or tags changed.
    /// While no build is recorded ([`Observed::built`]) or the recorded
    /// one applies after the floor, it is stamped past the floor by the
    /// lead of the building flow's latest stamp, so that it applies after
    /// that flow, on a tick after the build's apply point and every
    /// followed flow before it, entered or stamped here, so that none is
    /// in force at the start tick an earlier one sets, and only once an
    /// entry of this term committed, so that
    /// a restamp an earlier term appended is applied; otherwise it is
    /// stamped warm, at least [`BUILD_NS`]. While no build is recorded,
    /// one `passes` refuses is entered without its definition. Until the
    /// recorded build applies, the estimate is the clock while no engine
    /// has processed a tick.
    #[expect(
        clippy::too_many_arguments,
        reason = "what one turn reads, each from its own owner"
    )]
    pub fn inputs(
        &mut self,
        math: &impl IndexMath,
        contact: &mut Contact,
        observed: &Observed,
        (inputs, tau, followed, passes): (u16, u64, &[u16], Passes<'_>),
        own: impl Fn(u16, u64) -> Option<String>,
        route: impl Fn(u16, u64) -> u64,
        term: u64,
        now: u64,
    ) -> Vec<Entry> {
        self.enter(term);
        let unbuilt = !followed.is_empty() && observed.built.is_none();
        let early = !followed.is_empty() && (observed.built.as_ref()).is_none_or(|b| b.at > now);
        let Some(e) = contact.estimate(now).or(early.then_some(now)) else {
            return Vec::new();
        };
        let floor = self.floor(math, contact, e);
        let building =
            !followed.is_empty() && (observed.built.as_ref()).is_none_or(|b| b.at > floor);
        let settled = contact
            .last_committed()
            .is_some_and(|c| c.leader_id.term == term);
        let mine = (self.restamped)
            .filter(|&(input, at, digest, _)| observed.built_on(followed, input, at, digest));
        let restamps = observed.restamps(followed).max(mine.map_or(0, |r| r.3));
        let liveness = self.liveness.get_or_insert_with(|| Liveness::new(tau));
        let mut bodies: Vec<Body> = (0..inputs)
            .filter_map(|input| {
                let committed = observed.live_at(input, floor);
                let route = route(input, floor);
                let vote = contact.readable_vote(input, now).filter(|_| route <= now);
                let live = liveness.observe(input, committed, vote, route, now)?;
                Some(Body::InputLiveness {
                    input,
                    live,
                    apply_ns: floor,
                })
            })
            .collect();
        let mut records = contact.input_records(now);
        records.retain(|(_, r)| r.route == route(r.input, floor));
        let build = contact.build_lead(now).max(BUILD_NS);
        let warm = self
            .lead
            .stamp(math, floor, build, When::Immediate, false, term);
        let armed = self.armed(math, floor, building_lead(restamps), term);
        // While building, a followed flow applies after the build's apply
        // point and after every followed flow before it, entered or
        // stamped here, so that none later in the log is in force at the
        // start tick an earlier one sets.
        let flows = followed.iter().filter_map(|i| observed.flow.get(i)?.last());
        let mut latest = (observed.built.iter().map(|b| b.at))
            .chain(flows.map(|&(at, _)| at))
            .chain(self.restamped.map(|r| r.1))
            .chain(self.followed_at)
            .max();
        let entries = observed.input_entries(&records, contact.engines(), own, floor);
        bodies.extend(entries.into_iter().filter_map(|body| match body {
            Body::InputFlow {
                input,
                digest,
                definition,
                ..
            } if followed.contains(&input) => {
                let schedule = observed.flow.get(&input);
                let entered = schedule.and_then(|s| s.last()).map(|(_, f)| f);
                // Refused while the lane is unbuilt, the flow goes in without
                // its definition: it is the input's flow, and the build waits
                // for one that passes.
                let def = definition?;
                let again = entered.is_some_and(|f| {
                    let old = f.definition.as_deref();
                    f.digest == digest && !old.is_some_and(|old| retimed(old, &def))
                });
                if building && !settled {
                    return None;
                }
                let definition = (!unbuilt || passes(input, digest, &def)).then_some(def);
                let apply_ns = match latest {
                    _ if !building => warm.apply_at,
                    Some(at) => armed.max(self.lead.after(math, at)),
                    None => armed,
                };
                // It applies past the floor: an activation between the two
                // routes the input to another flow by then.
                let routed = route(input, apply_ns) == route(input, floor);
                (!again && routed).then(|| {
                    if building {
                        (latest, self.followed_at) = (Some(apply_ns), Some(apply_ns));
                    }
                    Body::InputFlow {
                        input,
                        digest,
                        definition,
                        apply_ns,
                    }
                })
            }
            body => Some(body),
        }));
        if !bodies.is_empty() {
            contact.raise_floor(floor);
        }
        bodies
            .into_iter()
            .map(|body| Entry {
                e_ns: e,
                floor_ns: floor,
                body,
            })
            .collect()
    }

    /// Where a followed flow applies while the lane is building: `lead`
    /// past the floor, so that one input's flows apply in log order.
    fn armed(&self, math: &impl IndexMath, floor: u64, lead: u64, term: u64) -> u64 {
        let armed = (self.lead).stamp(math, floor, lead, When::Immediate, false, term);
        armed.apply_at
    }

    /// The caller hands `entry` to the log: a decision in it is not made
    /// again in this term, whether or not the write returns in time.
    pub fn handing(&mut self, entry: &Entry) {
        if let Body::Decide { index, .. } = entry.body {
            self.handed.insert(index);
        }
    }

    /// The caller appended `entry` at log index `index`: its commands'
    /// slack counts towards the lead from now on.
    pub fn written(&mut self, index: u64, entry: &Entry, now: u64) {
        if let Body::Commands(commands) = &entry.body {
            for (_, stamp) in commands {
                self.lead.stamped(index, entry.e_ns, stamp, self.build, now);
            }
        }
    }

    pub fn lead(&self) -> &Lead {
        &self.lead
    }

    /// [`Lead::take_raises`] of its lead.
    pub fn take_raises(&mut self) -> std::collections::BTreeMap<crate::NodeId, u64> {
        self.lead.take_raises()
    }
}

/// The log index, input, digest and apply point of the flow the entry at
/// `index` of `log` gives, an `InputFlow` or a decision that restamped
/// one, with how often it was restamped.
fn flow_at(log: &[(u64, Entry)], index: u64) -> Option<(u64, u16, u64, u64, u8)> {
    let i = log.binary_search_by_key(&index, |(i, _)| *i).ok()?;
    match &log[i].1.body {
        &Body::InputFlow {
            input,
            digest,
            apply_ns,
            ..
        } => Some((index, input, digest, apply_ns, 0)),
        Body::Decide {
            index: of,
            verdicts,
        } => match verdicts[..] {
            [Verdict::Restamp { apply_ns, count }] => {
                let (origin, input, digest, ..) = flow_at(log, *of)?;
                Some((origin, input, digest, apply_ns, count))
            }
            _ => None,
        },
        _ => None,
    }
}

/// Whether an `InputFlow` of `input` later in `log` than `origin`,
/// committed or not, applies after `at` and at or before `restamp_at`: a
/// restamp of the flow from `at` would revert it. The decision commits
/// only after every entry before it.
fn superseded(log: &[(u64, Entry)], (origin, input, at): (u64, u16, u64), restamp_at: u64) -> bool {
    log.iter().any(|(i, e)| {
        *i > origin
            && matches!(e.body, Body::InputFlow { input: j, apply_ns: a, .. }
                if j == input && a > at && a <= restamp_at)
    })
}

/// The lead of a building flow's stamp restamped `restamps` times:
/// [`W_ARM_NS`], doubled at each restamp up to 8 [`W_ARM_NS`].
pub fn building_lead(restamps: u8) -> u64 {
    W_ARM_NS << restamps.min(3)
}

/// The keys of each `set` command of `placed` later in the log than index
/// `index` that applies after `a`, at or before `restamp_at`: a restamp of
/// a command at `a` to `restamp_at` would revert it. `sets` says whether a
/// command is a `set`.
fn reverted(
    placed: &BTreeMap<Slot, &Envelope>,
    index: u64,
    a: u64,
    restamp_at: u64,
    keys: impl Fn(&Envelope) -> Vec<String>,
    sets: impl Fn(&Envelope) -> bool,
) -> Vec<Vec<String>> {
    placed
        .iter()
        .filter(|(slot, e)| slot.1 > index && a < slot.0 && slot.0 <= restamp_at && sets(e))
        .map(|(_, envelope)| keys(envelope))
        .collect()
}

/// Each command of `log` at the slot it applies at: a command a decision
/// restamped at its new point and the decision's log position; one a
/// decision voided, or the leader voided for a fault, not at all.
fn placed(log: &[(u64, Entry)]) -> BTreeMap<Slot, &Envelope> {
    let mut placed: BTreeMap<(u64, u32), (u64, &Envelope)> = BTreeMap::new();
    for (at, entry) in log {
        match &entry.body {
            Body::Commands(commands) => {
                for (position, (envelope, stamp)) in commands.iter().enumerate() {
                    placed.insert((*at, position as u32), (stamp.apply_at, envelope));
                }
            }
            Body::Decide {
                index: of,
                verdicts,
            } => {
                for (position, v) in verdicts.iter().enumerate() {
                    let from = (*of, position as u32);
                    match v {
                        Verdict::Stands => {}
                        Verdict::Void(_) => {
                            placed.remove(&from);
                        }
                        Verdict::Restamp { apply_ns, .. } => {
                            if let Some((_, envelope)) = placed.remove(&from) {
                                placed.insert((*at, position as u32), (*apply_ns, envelope));
                            }
                        }
                    }
                }
            }
            Body::FaultVerdict {
                slot,
                void: Some(_),
            } => {
                placed.remove(&(slot.1, slot.2));
            }
            _ => {}
        }
    }
    placed
        .into_iter()
        .map(|((index, position), (a, envelope))| ((a, index, position), envelope))
        .collect()
}

/// A fault Void's apply point A_v from `stamp`, `None` when it lies short
/// of the stamp's lead past the estimate `e`: a replica that resumed on an
/// earlier verdict of the fault takes no tick of its hold before the
/// latest A_v it applied, so a later verdict must commit before the tick
/// at its own A_v on every replica. Such a Void is not written. The index
/// math rounds each instant to the nearest ns, so a stamp counted from the
/// estimate's tick can lie 1 ns short of `e` plus the lead counted apart;
/// that rounding is not short.
fn void_stamp(stamp: Stamp, e: u64) -> Option<u64> {
    (stamp.apply_at.saturating_add(1) >= e.saturating_add(stamp.lead)).then_some(stamp.apply_at)
}

fn void_verdict(
    contact: &Contact,
    index: u64,
    (a_v, count): (u64, u8),
    now: u64,
    restamp_at: u64,
    void_at: Option<u64>,
) -> Option<Verdict> {
    let verdict = if contact.applied_by_some(index, a_v, now) || a_v >= restamp_at {
        Verdict::Stands
    } else if let Some(apply_ns) = void_at
        && contact.processed_or_holding(index, a_v, now)
    {
        Verdict::Restamp {
            apply_ns,
            count: count.saturating_add(1),
        }
    } else {
        return None;
    };
    Some(verdict)
}
#[cfg(test)]
mod tests {
    use mfdk_time::{Harness, Rate};

    use super::*;
    use crate::admission::RETENTION;
    use crate::contact::Timing;
    use crate::entry::{Late, MAX_ENTRY, When};
    use crate::report::Role;

    const MS: u64 = 1_000_000;
    const S: u64 = 1_000 * MS;
    const NOW: u64 = 3_600 * S;

    // A fault Void is written only with an A_v at least its stamp's lead
    // past the estimate, less the 1 ns the index math rounds by, so every
    // replica applies it before it takes the tick at A_v.
    #[test]
    fn a_void_short_of_its_lead_is_not_stamped() {
        let stamp = |apply_at| Stamp {
            apply_at,
            floor: 0,
            lead: 30,
            late_by: 0,
            term: 1,
        };
        assert_eq!(void_stamp(stamp(129), 100), Some(129));
        assert_eq!(void_stamp(stamp(128), 100), None);
    }

    fn leader() -> Leader {
        declared(Decls::new())
    }

    fn declared(decls: Decls) -> Leader {
        let rate = Rate::new(50, 1).unwrap();
        Leader::new(Lead::new(&Harness, rate, 30 * MS), decls)
    }

    fn contact() -> Contact {
        let timing = Timing {
            w: 8 * MS,
            g: 6 * MS,
            d: 10 * MS,
            m: 0,
            cap: 80 * MS,
        };
        let mut c = Contact::new(1, Role::Engine, timing);
        c.set_processed(Some(NOW), None);
        c
    }

    fn envelope(id: u8, key: Option<&str>, received: u64, args: usize) -> Envelope {
        let mut e = crate::admission::tests::envelope(id, key, 0);
        e.args = vec![0; args];
        e.received.tai = received;
        e
    }

    const CUT: &[(String, CommandDigest)] = &[];

    fn cut() -> Vec<(String, CommandDigest)> {
        vec![("cut".into(), [1; 32])]
    }

    // Three engines report unit 40; 3's hash differs. The leader names it
    // once every engine reported, and judges each unit once.
    #[test]
    fn a_unit_verdict_names_the_minority_once() {
        use crate::report::{Config, UnitRecord};
        let timing = contact().timing(0);
        let mut config = Config::default();
        config
            .sets
            .push(heapless::Vec::from_slice(&[1, 2, 3]).unwrap())
            .unwrap();
        let mut cs: Vec<Contact> = (1..=3)
            .map(|me| {
                let mut c = Contact::new(me, Role::Engine, timing);
                c.set_config(config.clone(), &[]);
                c
            })
            .collect();
        let unit = |hash| UnitRecord {
            output: 0,
            unit: 40,
            hash,
            fingerprint: 1,
            whole: true,
        };
        let exchange =
            |cs: &mut Vec<Contact>, now| crate::contact::departures::exchange(cs, now, &[]);
        cs[0].record_unit(unit(5));
        cs[1].record_unit(unit(5));
        exchange(&mut cs, NOW);
        let mut l = leader();
        assert_eq!(l.verify(&cs[0], 1, NOW), (vec![], vec![]), "3 to report");
        cs[2].record_unit(unit(6));
        exchange(&mut cs, NOW + MS);
        let (entries, alarms) = l.verify(&cs[0], 1, NOW + MS);
        let [entry] = &entries[..] else {
            panic!("{entries:?}");
        };
        assert_eq!(
            entry.body,
            Body::UnitVerdict {
                output: 0,
                unit: 40,
                diverged: vec![3],
                agreed: vec![1, 2],
                majority: true,
            }
        );
        assert!(alarms.is_empty());
        assert_eq!(l.verify(&cs[0], 1, NOW + MS), (vec![], vec![]));
        // 2 computed unit 41 under another fingerprint, so only 1 and 3
        // are compared: the baseline's hash wins short of a majority of
        // the three engines, and the verdict says so.
        let other = |hash, fingerprint| UnitRecord {
            unit: 41,
            fingerprint,
            ..unit(hash)
        };
        cs[0].record_unit(other(5, 1));
        cs[1].record_unit(other(5, 2));
        cs[2].record_unit(other(6, 1));
        exchange(&mut cs, NOW + 2 * MS);
        let (entries, _) = l.verify(&cs[0], 1, NOW + 2 * MS);
        let bodies: Vec<_> = entries.into_iter().map(|e| e.body).collect();
        assert_eq!(
            bodies,
            [Body::UnitVerdict {
                output: 0,
                unit: 41,
                diverged: vec![3],
                agreed: vec![1],
                majority: false,
            }]
        );
        assert_eq!(
            l.with_base.as_deref(),
            Some(&[1][..]),
            "3 differs, 2 is not compared"
        );
        // Unit 42 agrees everywhere: it is committed all the same, since no
        // committed verdict agreed with any of them yet.
        let all = |hash| UnitRecord {
            unit: 42,
            ..unit(hash)
        };
        for c in cs.iter_mut() {
            c.record_unit(all(5));
        }
        exchange(&mut cs, NOW + 3 * MS);
        let (entries, _) = l.verify(&cs[0], 1, NOW + 3 * MS);
        let bodies: Vec<_> = entries.into_iter().map(|e| e.body).collect();
        assert_eq!(
            bodies,
            [Body::UnitVerdict {
                output: 0,
                unit: 42,
                diverged: vec![],
                agreed: vec![1, 2, 3],
                majority: true,
            }]
        );
        // With no baseline, unit 43 is judged by majority alone: 2 and 3
        // agree, so 1 is named and 2 and 3 are those the next baseline
        // comes from. Unit 44, two of three compared, names nobody. Unit
        // 47, judged in the same pass, names 3, and the next baseline
        // still comes from the first unit a majority agreed on.
        let more = |at, hash, fingerprint| UnitRecord {
            unit: at,
            fingerprint,
            ..unit(hash)
        };
        cs[0].record_unit(more(43, 6, 1));
        cs[1].record_unit(more(43, 5, 1));
        cs[2].record_unit(more(43, 5, 1));
        cs[0].record_unit(more(44, 5, 1));
        cs[1].record_unit(more(44, 5, 2));
        cs[2].record_unit(more(44, 6, 1));
        cs[0].record_unit(more(47, 5, 1));
        cs[1].record_unit(more(47, 5, 1));
        cs[2].record_unit(more(47, 6, 1));
        exchange(&mut cs, NOW + 4 * MS);
        let bodies: Vec<_> = (l.verify_unnamed(&cs[0], NOW + 4 * MS).into_iter())
            .map(|e| e.body)
            .collect();
        assert_eq!(
            bodies,
            [
                Body::UnitVerdict {
                    output: 0,
                    unit: 43,
                    diverged: vec![1],
                    agreed: vec![2, 3],
                    majority: true,
                },
                Body::UnitVerdict {
                    output: 0,
                    unit: 47,
                    diverged: vec![3],
                    agreed: vec![1, 2],
                    majority: true,
                }
            ]
        );
        assert_eq!(l.with_base.as_deref(), Some(&[2, 3][..]));
        // With nothing named, judge judges nothing; once a committed
        // naming names baseline 1 it judges unit 45 under it, and once one
        // names no baseline it judges unit 46 by majority alone.
        cs[0].record_unit(more(45, 6, 1));
        cs[1].record_unit(more(45, 5, 1));
        cs[2].record_unit(more(45, 5, 1));
        exchange(&mut cs, NOW + 5 * MS);
        let at = NOW + 5 * MS;
        assert_eq!(l.judge(&cs[0], at), (vec![], vec![]), "nothing named");
        let naming = |order: Vec<crate::NodeId>, index| {
            let entry = Entry {
                e_ns: 0,
                floor_ns: 0,
                body: Body::Baseline {
                    order,
                    key: [0; 32],
                    versions: Default::default(),
                    apply_ns: 0,
                },
            };
            openraft::Entry {
                log_id: openraft::LogId::new(openraft::CommittedLeaderId::new(1, 1), index),
                payload: openraft::EntryPayload::Normal(entry.encode().unwrap()),
            }
        };
        cs[0].follow(crate::store::Change::Committed(&naming(vec![1], 8)), at);
        let (entries, _) = l.judge(&cs[0], at);
        let units: Vec<_> = (entries.iter())
            .filter_map(|e| match e.body {
                Body::UnitVerdict { unit, .. } => Some(unit),
                _ => None,
            })
            .collect();
        assert_eq!(units, [44, 45], "44 and 45 under baseline 1");
        cs[0].record_unit(more(46, 6, 1));
        cs[1].record_unit(more(46, 5, 1));
        cs[2].record_unit(more(46, 5, 1));
        exchange(&mut cs, at + MS);
        let at = at + MS;
        cs[0].follow(crate::store::Change::Committed(&naming(vec![], 9)), at);
        let bodies: Vec<_> = (l.judge(&cs[0], at).0.into_iter())
            .map(|e| e.body)
            .collect();
        assert_eq!(
            bodies,
            [Body::UnitVerdict {
                output: 0,
                unit: 46,
                diverged: vec![1],
                agreed: vec![2, 3],
                majority: true,
            }]
        );
    }

    #[test]
    fn off_base_marks_each_engine_the_last_unit_judged_did_not_agree_with() {
        let c = |id| crate::baseline::Candidate {
            id,
            ..Default::default()
        };
        let mut cs = [c(1), c(2), c(3)];
        off_base(&mut cs, None);
        assert!(cs.iter().all(|c| c.off_base), "none judged yet");
        off_base(&mut cs, Some(&[1, 3]));
        assert_eq!(cs.map(|c| c.off_base), [false, true, false]);
    }

    #[test]
    fn without_an_estimate_the_queue_waits() {
        let mut l = leader();
        let mut c = contact();
        c.set_processed(None, None);
        l.receive(envelope(1, None, NOW, 0)).unwrap();
        let a = Admission::default();
        let all = cut();
        let turn = l.turn(&Harness, &mut c, &a, &[&all, &all], 1, 5, NOW);
        assert!(turn.entries.is_empty() && turn.refused.is_empty());
        c.set_processed(Some(NOW), None);
        let turn = l.turn(&Harness, &mut c, &a, &[&all, &all], 1, 5, NOW);
        assert_eq!(turn.entries.len(), 2, "the enable, then the command");
    }

    /// Three engine voters of one configuration, 3 reporting the config
    /// hash `third`, after report exchanges up to `NOW + 10 ms`.
    fn three_hashes(third: [u8; 32]) -> Vec<Contact> {
        three_timed(third, contact().timing(0))
    }

    fn three_timed(third: [u8; 32], timing: Timing) -> Vec<Contact> {
        use crate::report::Config;
        let mut config = Config::default();
        config
            .sets
            .push(heapless::Vec::from_slice(&[1, 2, 3]).unwrap())
            .unwrap();
        let mut cs: Vec<Contact> = (1..=3)
            .map(|me| {
                let mut c = Contact::new(me, Role::Engine, timing);
                c.set_config(config.clone(), &[]);
                c.set_processed(Some(NOW), None);
                c.set_built(true, false);
                c.set_ready(true);
                let hash = if me == 3 { third } else { [7; 32] };
                c.set_identity([1; 32], Default::default(), hash);
                c
            })
            .collect();
        for now in (NOW..=NOW + 10 * MS).step_by(crate::contact::PERIOD as usize) {
            crate::contact::departures::exchange(&mut cs, now, &[]);
        }
        cs
    }

    // While a member reports another config hash the leader orders no
    // client command; the same queue goes out once all agree.
    #[test]
    fn a_member_of_another_config_hash_holds_every_client_command() {
        let a = Admission::default();
        let all = cut();
        let mut cs = three_hashes([9; 32]);
        let mut l = leader();
        l.receive(envelope(1, None, NOW, 0)).unwrap();
        let at = NOW + 10 * MS;
        let turn = l.turn(&Harness, &mut cs[0], &a, &[&all, &all, &all], 1, 5, at);
        let [only] = &turn.entries[..] else {
            panic!("{:?}", turn.entries);
        };
        assert!(matches!(only.body, Body::EnableCommands(_)) && turn.refused.is_empty());
        let mut cs = three_hashes([7; 32]);
        let turn = l.turn(&Harness, &mut cs[0], &a, &[&all, &all, &all], 1, 5, at);
        assert_eq!(turn.entries.len(), 2, "the enable, then the command");
    }

    // With none named, the leader names the top candidate with its key at
    // the floor, and names nothing again while that naming is in flight.
    #[test]
    fn a_naming_is_stamped_at_the_floor_with_the_first_ones_key() {
        let mut cs = three_hashes([7; 32]);
        let mut l = leader();
        let at = NOW + 10 * MS;
        let video = Splice {
            output: 0,
            rate: Rate::new(50, 1).unwrap(),
            ticks: 1,
        };
        let entry = l.name(&Harness, &mut cs[0], &[video], None, at).unwrap();
        let Body::Baseline {
            order,
            key,
            apply_ns,
            ..
        } = entry.body
        else {
            panic!("{entry:?}");
        };
        assert_eq!((order, key), (vec![1, 2, 3], [1; 32]));
        assert_eq!(apply_ns, entry.floor_ns);
        assert!(apply_ns > entry.e_ns);
        assert!(l.name(&Harness, &mut cs[0], &[video], None, at).is_none());
    }

    // A naming whose lead is longer than INFLIGHT, here the 4.004 s of a
    // timing of w 2 s and g 1 s, is in flight until it is in force: the
    // leader names nothing before its apply point, so the contact core,
    // which keeps the newest orders, still holds it there.
    #[test]
    fn a_naming_with_a_long_lead_is_in_force_at_its_apply_point() {
        use openraft::{CommittedLeaderId, EntryPayload, LogId};

        use crate::store::Change;

        let commit = |c: &mut Contact, index, entry: &Entry, now| {
            let entry = openraft::Entry::<crate::TypeConfig> {
                log_id: LogId::new(CommittedLeaderId::new(1, 1), index),
                payload: EntryPayload::Normal(entry.encode().unwrap()),
            };
            c.follow(Change::Committed(&entry), now);
        };
        let rate = Rate::new(50, 1).unwrap();
        let mut l = Leader::new(
            Lead::new(&Harness, rate, 4 * S + 4 * MS),
            Default::default(),
        );
        let video = Splice {
            output: 0,
            rate,
            ticks: 1,
        };
        // Each engine processes up to `now` and hears the others.
        let exchange = |cs: &mut Vec<Contact>, now| {
            let mut sent = Vec::new();
            for c in cs.iter_mut() {
                c.set_processed(Some(now), None);
                c.period(now, |to, r| sent.push((to, r.clone())));
            }
            for (to, r) in sent {
                cs[to as usize - 1].fold(&r, now, now);
            }
        };
        let mut cs = three_hashes([7; 32]);
        let mut now = NOW + 10 * MS;
        let first = l.name(&Harness, &mut cs[0], &[video], None, now).unwrap();
        commit(&mut cs[0], 1, &first, now);
        let Body::Baseline {
            order, apply_ns, ..
        } = first.body
        else {
            panic!("{first:?}");
        };
        let mut namings = 1;
        while now < apply_ns {
            exchange(&mut cs, now);
            if let Some(again) = l.name(&Harness, &mut cs[0], &[video], None, now) {
                namings += 1;
                commit(&mut cs[0], namings, &again, now);
            }
            now += 100 * MS;
        }
        let lead = l.lead().ns();
        let current = cs[0].current(&Harness, &[video], lead, apply_ns);
        assert_eq!(current.map(|(n, ..)| n.order), Some(order));
        assert_eq!(namings, 1, "named again in flight");
    }

    // With every engine withdrawn the first naming applies at its floor and
    // the next, once that one is known lost, a lead past it.
    #[test]
    fn a_second_naming_nobody_heeds_applies_a_lead_past_its_floor() {
        let mut cs = three_hashes([7; 32]);
        let mut l = leader();
        for (at, leads) in [(NOW + 20 * MS, 0), (NOW + 5 * S, 1)] {
            for c in &mut cs {
                c.withdraw(0);
                c.set_processed(Some(at), None);
            }
            for now in (at..=at + 10 * MS).step_by(crate::contact::PERIOD as usize) {
                crate::contact::departures::exchange(&mut cs, now, &[]);
            }
            let at = at + 10 * MS;
            let entry = l.name(&Harness, &mut cs[0], &[], None, at).unwrap();
            let Body::Baseline { apply_ns, .. } = entry.body else {
                panic!("{entry:?}");
            };
            // On the grid of 20 ms, as the floor is.
            let least = entry.e_ns + (1 + leads) * l.lead().ns();
            assert!((least..least + 20 * MS).contains(&apply_ns), "{apply_ns}");
            assert_eq!(apply_ns == entry.floor_ns, leads == 0);
        }
    }

    // An earlier leader's naming applies several leads past the floor when
    // another leader names. Were the later one to apply first, an engine
    // that followed the log would keep to it, and one restored from a
    // snapshot, which holds namings by apply point, would turn to the
    // earlier one at its apply point.
    #[test]
    fn a_new_leaders_naming_applies_no_earlier_than_the_one_pending() {
        use openraft::{CommittedLeaderId, EntryPayload, LogId};
        const PENDING: u64 = NOW + 500 * MS;
        let mut cs = three_hashes([7; 32]);
        let at = NOW + 10 * MS;
        let naming = |order: &[crate::NodeId], apply_ns| Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::Baseline {
                order: order.to_vec(),
                key: [1; 32],
                versions: Default::default(),
                apply_ns,
            },
        };
        let raft = |index, entry: &Entry| openraft::Entry::<crate::TypeConfig> {
            log_id: LogId::new(CommittedLeaderId::new(1, 1), index),
            payload: EntryPayload::Normal(entry.encode().unwrap()),
        };
        let follow = |c: &mut Contact, index, entry: &Entry| {
            c.follow(crate::store::Change::Committed(&raft(index, entry)), at);
        };
        let pending = [(&[2, 3, 1], PENDING - 1), (&[3, 2, 1], PENDING)];
        let pending = pending.map(|(order, at)| naming(order, at));
        follow(&mut cs[0], 1, &pending[0]);
        follow(&mut cs[0], 2, &pending[1]);
        let next = leader()
            .name(&Harness, &mut cs[0], &[], None, at)
            .expect("nothing is in force yet");
        assert!(next.floor_ns < PENDING, "commands do not wait");
        assert_eq!(cs[0].floor(), Some(next.floor_ns));
        follow(&mut cs[0], 3, &next);
        let mut state = crate::observe::Observed::default();
        for e in pending.iter().chain([&next]) {
            state.apply(&e.body);
        }
        cs[1].restore(&state);
        let late = 2 * PENDING;
        assert_eq!(cs[0].baseline(late), Some(1));
        assert_eq!(cs[1].baseline(late), Some(1));
        // Nor before the floor, where that is the later one.
        cs[2].raise_floor(PENDING);
        let entry = leader().name(&Harness, &mut cs[2], &[], None, at).unwrap();
        assert!(entry.floor_ns >= PENDING);
        assert_eq!(entry.body.apply_min(), Some(entry.floor_ns));
    }

    // Engine 1 is the baseline and the leader, and falls silent. Engine
    // 2's fresh leader has judged no unit, so it knows no engine that
    // agreed with the baseline: it names none first, and the set judges by
    // majority. Only once that naming is out of flight does the leader name
    // a committing engine by rank, so that a difference ends.
    #[test]
    fn a_fresh_leader_names_no_baseline_for_a_lost_one() {
        use crate::store::Change;
        use openraft::{CommittedLeaderId, EntryPayload, LogId};

        let video = Splice {
            output: 0,
            rate: Rate::new(50, 1).unwrap(),
            ticks: 1,
        };
        // Each engine of `from` processes up to `now` and hears the others.
        let exchange = |cs: &mut Vec<Contact>, from: &[usize], now| {
            let mut sent = Vec::new();
            for &i in from {
                cs[i].set_processed(Some(now), None);
                cs[i].period(now, |to, r| sent.push((to as usize - 1, r.clone())));
            }
            for (to, r) in sent.into_iter().filter(|(to, _)| from.contains(to)) {
                cs[to].fold(&r, now, now);
            }
        };
        let mut cs = three_hashes([7; 32]);
        let mut now = NOW + 10 * MS;
        let first = leader()
            .name(&Harness, &mut cs[0], &[video], None, now)
            .unwrap();
        let entry = openraft::Entry::<crate::TypeConfig> {
            log_id: LogId::new(CommittedLeaderId::new(1, 1), 1),
            payload: EntryPayload::Normal(first.encode().unwrap()),
        };
        for c in cs.iter_mut() {
            c.follow(Change::Committed(&entry), now);
        }
        let Body::Baseline {
            order, apply_ns, ..
        } = first.body
        else {
            panic!("{first:?}");
        };
        assert_eq!(order, [1, 2, 3]);
        while now <= apply_ns {
            exchange(&mut cs, &[0, 1, 2], now);
            now += crate::contact::PERIOD;
        }
        let mut l = leader();
        let lead = l.lead().ns();
        let silent = |c: &Contact, now| {
            c.current(&Harness, &[video], lead, now)
                .is_some_and(|(_, s, _)| s)
        };
        while !silent(&cs[1], now) {
            assert!(now < apply_ns + 60 * S, "engine 1 never fell silent");
            exchange(&mut cs, &[1, 2], now);
            now += crate::contact::PERIOD;
        }
        let next = l.name(&Harness, &mut cs[1], &[video], None, now).unwrap();
        let Body::Baseline { order, .. } = next.body else {
            panic!("{next:?}");
        };
        assert_eq!(order, Vec::<crate::NodeId>::new(), "named by rank");
    }

    // The baseline, engine 2, hangs, though it reports that it commits. The
    // leader names past it, to an engine of its key, or, where every other is
    // of another key as in a roll, to that key. At work it stays named.
    #[test]
    fn a_baseline_that_hangs_passes_to_an_engine_at_work() {
        use crate::contact::tests::naming;
        use crate::store::Change;
        let video = Splice {
            output: 0,
            rate: Rate::new(50, 1).unwrap(),
            ticks: 1,
        };
        for (others, hangs) in [([1; 32], true), ([2; 32], true), ([2; 32], false)] {
            let mut cs = three_hashes([7; 32]);
            for c in &mut cs {
                let old = naming(&[2], 1, NOW - 100 * MS, 1);
                c.follow(Change::Committed(&old), NOW - 200 * MS);
            }
            for i in [0, 2] {
                cs[i].set_identity(others, Default::default(), [7; 32]);
            }
            let at = NOW + 200 * MS;
            for now in (NOW + 12 * MS..=at).step_by(crate::contact::PERIOD as usize) {
                for (i, c) in cs.iter_mut().enumerate() {
                    if i != 1 || !hangs {
                        c.set_processed(Some(now), None);
                    }
                }
                crate::contact::departures::exchange(&mut cs, now, &[]);
            }
            let mut l = leader();
            l.with_base = Some(vec![1, 2, 3]);
            let named = l.name(&Harness, &mut cs[0], &[video], None, at);
            let named = named.map(|e| match e.body {
                Body::Baseline { order, key, .. } => (order, key),
                body => panic!("{body:?}"),
            });
            assert_eq!(named, hangs.then(|| (vec![1, 3], others)), "{others:?}");
        }
    }

    // A digest every voter announces is enabled in an entry before the
    // commands under it; one only some announce is not, and its commands
    // are refused.
    #[test]
    fn a_turn_enables_what_every_voter_announces_before_stamping() {
        let mut l = leader();
        let mut c = contact();
        let a = Admission::default();
        l.receive(envelope(1, None, NOW, 0)).unwrap();
        let all = cut();
        let turn = l.turn(&Harness, &mut c, &a, &[&all, CUT], 1, 5, NOW);
        assert!(turn.entries.is_empty());
        assert_eq!(turn.refused, [(CommandId([1; 16]), Refused::NotEnabled)]);
        l.receive(envelope(2, None, NOW, 0)).unwrap();
        let turn = l.turn(&Harness, &mut c, &a, &[&all, &all], 1, 5, NOW);
        assert_eq!(turn.entries[0].body, Body::EnableCommands(cut()));
        let Body::Commands(commands) = &turn.entries[1].body else {
            panic!("{:?}", turn.entries[1]);
        };
        let floor = turn.entries[1].floor_ns;
        assert_eq!(c.floor(), Some(floor));
        assert!(commands[0].1.apply_at >= floor && floor > NOW);
    }

    // A build without IS-12 announces no IS-12 digest, so while it is a
    // voter an IS-12 write is refused and never reaches the log it could
    // not apply.
    #[test]
    fn an_is12_write_waits_for_every_voter_to_announce_it() {
        use crate::entry::is12_digest;
        let mut l = leader();
        let mut c = contact();
        let a = Admission::default();
        let write = |id| {
            let mut e = envelope(id, None, NOW, 0);
            (e.name, e.digest) = (IS12.into(), is12_digest());
            e
        };
        let new = [(IS12.to_owned(), is12_digest())];
        l.receive(write(1)).unwrap();
        let turn = l.turn(&Harness, &mut c, &a, &[&new, &[]], 1, 5, NOW);
        assert!(turn.entries.is_empty());
        assert_eq!(turn.refused, [(CommandId([1; 16]), Refused::NotEnabled)]);
        l.receive(write(2)).unwrap();
        let turn = l.turn(&Harness, &mut c, &a, &[&new, &new], 1, 5, NOW);
        assert_eq!(turn.entries[0].body, Body::EnableCommands(new.to_vec()));
        assert!(matches!(&turn.entries[1].body, Body::Commands(w) if w[0].0.name == IS12));
    }

    /// A contact that stored a `Restart` starting at `start`, and an
    /// admission that enables `cut`.
    fn restarted(start: u64) -> (Contact, Admission) {
        use openraft::{CommittedLeaderId, EntryPayload, LogId};

        use crate::store::Change;

        let mut c = contact();
        let mut a = Admission::default();
        let enable = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::EnableCommands(cut()),
        };
        a.admit(1, &enable, &Decls::new()).unwrap();
        let restart = Entry {
            e_ns: NOW,
            floor_ns: NOW,
            body: Body::Restart {
                timing: Timing {
                    w: 8 * MS,
                    g: 6 * MS,
                    d: 10 * MS,
                    m: 0,
                    cap: 80 * MS,
                },
                start_ns: start,
                formed_ns: 0,
                cause: crate::restart::Cause::MajorityLost,
            },
        };
        let stored = openraft::Entry::<crate::TypeConfig> {
            log_id: LogId::new(CommittedLeaderId::new(1, 1), 2),
            payload: EntryPayload::Normal(restart.encode().unwrap()),
        };
        c.follow(Change::Stored(&stored), NOW);
        c.set_built(false, false);
        (c, a)
    }

    fn commands(turn: &Turn) -> Vec<CommandId> {
        turn.entries
            .iter()
            .filter_map(|e| match &e.body {
                Body::Commands(commands) => Some(commands.iter().map(|(e, _)| e.id)),
                _ => None,
            })
            .flatten()
            .collect()
    }

    // From a `Restart`'s append the leader stamps no command until an
    // engine reports itself built: one stamped before, while the
    // `Restart` is pending or after its start passed, could apply before
    // the reset a `Restart` stamped again brings, which drops it after it
    // was answered. A built report from before the start is the old
    // group's. Once one is built since, it is stamped as usual, from the
    // start on.
    #[test]
    fn a_command_waits_from_a_restarts_append_until_an_engine_is_built() {
        for start in [NOW + 500 * MS, NOW - 500 * MS] {
            let mut l = leader();
            let (mut c, a) = restarted(start);
            l.receive(envelope(1, None, NOW, 0)).unwrap();
            let all = cut();
            let turn = l.turn(&Harness, &mut c, &a, &[&all], 1, 3, NOW);
            assert!(
                commands(&turn).is_empty(),
                "{start}: before an engine is built"
            );
            c.set_built(true, false);
            if start > NOW {
                let turn = l.turn(&Harness, &mut c, &a, &[&all], 1, 3, NOW);
                assert!(
                    commands(&turn).is_empty(),
                    "{start}: built before its start"
                );
            }
            let at = start.max(NOW);
            let turn = l.turn(&Harness, &mut c, &a, &[&all], 1, 3, at);
            let Some(Body::Commands(stamped)) = turn.entries.iter().map(|e| &e.body).next_back()
            else {
                panic!("{start}: held once an engine is built");
            };
            assert!(stamped[0].1.apply_at >= start, "{start}");
        }
    }

    // A command held so waits in the queue as one in a leaderless window
    // does: past the bound it is unqueued, and its receiving replica
    // answers it not applied. Its resend with the same key, once an engine
    // is built, is the one stamped.
    #[test]
    fn a_held_command_is_unqueued_and_its_resend_stamped_once() {
        let mut l = leader();
        let (mut c, a) = restarted(NOW + 500 * MS);
        l.receive(envelope(1, Some("k"), NOW, 0)).unwrap();
        let all = cut();
        let turn = l.turn(&Harness, &mut c, &a, &[&all], 1, 3, NOW);
        assert!(commands(&turn).is_empty());
        assert_eq!(l.unqueue(NOW + 1), [CommandId([1; 16])], "unqueued");
        c.set_built(true, false);
        let start = NOW + 500 * MS;
        l.receive(envelope(2, Some("k"), start + MS, 0)).unwrap();
        let turn = l.turn(&Harness, &mut c, &a, &[&all], 1, 3, start + 2 * MS);
        assert_eq!(commands(&turn), [CommandId([2; 16])], "stamped once");
    }

    // A command is stamped with the lead of the largest values in force at
    // any apply point from E on. At 50 fps the lead of c + w + 2g, 24 ms,
    // is two ticks; a raise of M to 40 ms, stored and not committed, makes
    // it four at once, and a lowering from there keeps four until E
    // passes its apply point.
    #[test]
    fn a_command_is_stamped_with_the_lead_of_the_largest_timing_ahead() {
        use openraft::{CommittedLeaderId, LogId};

        let low = contact().timing(0);
        let high = crate::contact::Timing { m: 40 * MS, ..low };
        let rate = Rate::new(50, 1).unwrap();
        let floor = |from: crate::contact::Timing, to| {
            let mut l = Leader::new(Lead::new(&Harness, rate, from.lead_min()), Decls::new());
            let mut c = Contact::new(1, Role::Engine, from);
            c.set_processed(Some(NOW), None);
            if let Some(to) = to {
                let id = LogId::new(CommittedLeaderId::new(1, 1), 4);
                c.stored(id, NOW + S, Some(to), NOW);
            }
            l.receive(envelope(1, None, NOW, 0)).unwrap();
            let all = cut();
            let a = Admission::default();
            let turn = l.turn(&Harness, &mut c, &a, &[&all, &all], 1, 5, NOW);
            let commands = turn
                .entries
                .iter()
                .find(|e| matches!(e.body, Body::Commands(_)));
            commands.expect("a command stamped").floor_ns - NOW
        };
        assert_eq!(floor(low, None), 40 * MS);
        assert_eq!(floor(low, Some(high)), 80 * MS);
        assert_eq!(floor(high, Some(low)), 80 * MS);
    }

    // Each apply mode against the command's timing: immediate at the
    // earliest, late at the earliest with how late, or refused under
    // `late: reject` with the earliest; too far past P by the declared
    // bound; past its expiry. A cancel is stamped under no digest.
    #[test]
    fn a_turn_stamps_each_mode_under_the_commands_timing() {
        let day = Decl {
            max_ahead: 86_400 * S,
            ..Decl::default()
        };
        let mut l = declared(Decls::from([("far".to_string(), day)]));
        let mut c = contact();
        let mut a = Admission::default();
        let all = vec![("cut".to_string(), [1; 32]), ("far".to_string(), [1; 32])];
        let enable = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::EnableCommands(all.clone()),
        };
        a.admit(1, &enable, &Decls::new()).unwrap();
        let at = |id, t: u64, late| {
            let mut e = envelope(id, None, NOW, 0);
            e.requested = When::Absolute(t);
            e.late = late;
            e
        };
        let floor = NOW + 40 * MS;
        let ahead = floor + 300 * S;
        l.receive(envelope(1, None, NOW, 0)).unwrap();
        l.receive(at(2, NOW, Late::Earliest)).unwrap();
        l.receive(at(3, NOW, Late::Reject)).unwrap();
        l.receive(at(4, ahead, Late::Earliest)).unwrap();
        l.receive(at(5, ahead + MS, Late::Earliest)).unwrap();
        let mut far = at(6, ahead + MS, Late::Earliest);
        far.name = "far".into();
        l.receive(far).unwrap();
        let mut expiring = at(7, floor + 200 * MS, Late::Earliest);
        expiring.expires = Some(floor + 100 * MS);
        l.receive(expiring).unwrap();
        let mut cancel = envelope(8, None, NOW, 0);
        cancel.name = CANCEL.into();
        cancel.digest = [0; 32];
        cancel.args = vec![4; 16];
        l.receive(cancel).unwrap();
        let turn = l.turn(&Harness, &mut c, &a, &[&all], 1, 5, NOW);
        assert_eq!(turn.entries[0].floor_ns, floor);
        let id = |n| CommandId([n; 16]);
        assert_eq!(
            turn.refused,
            [
                (id(3), Refused::TooSoon { earliest: floor }),
                (id(5), Refused::TooFarAhead),
                (id(7), Refused::Expired),
            ]
        );
        let Body::Commands(stamped) = &turn.entries[0].body else {
            panic!("{:?}", turn.entries[0]);
        };
        let got: Vec<_> = stamped
            .iter()
            .map(|(e, s)| (e.id.0[0], s.apply_at, s.late_by))
            .collect();
        assert_eq!(
            got,
            [
                (1, floor, 0),
                (2, floor, 40 * MS),
                (4, ahead, 0),
                (6, ahead + 20 * MS, 0),
                (8, floor, 0),
            ]
        );
        assert_eq!(Refused::TooSoon { earliest: 0 }.code(), "too_soon");
    }

    // The lead is at its cap for a stall, so the first command takes the
    // extra lead, and back 2 s after the worst sample, while the first is
    // still to apply. The next immediate command applies with it, after it
    // in the log; a cancel, an activation and a command for an instant of
    // its own do not wait for it. Nor does a new leader pass it.
    #[test]
    fn an_immediate_command_never_applies_before_the_one_accepted_before_it() {
        use openraft::{CommittedLeaderId, LogId};

        use crate::state::State;

        let port = format!("{IS05}receiver.in");
        let all = vec![("cut".to_string(), [1; 32]), (port.clone(), [1; 32])];
        let enable = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::EnableCommands(all.clone()),
        };
        let known = all.iter().cloned().collect();
        let mut commands = Commands::new(known, [0; 32], Default::default());
        let store = |commands: &mut Commands, index, e: &Entry| {
            let id = LogId::new(CommittedLeaderId::new(1, 1), index);
            commands.apply(id, Some(&e.encode().unwrap())).unwrap();
        };
        store(&mut commands, 1, &enable);
        let (mut l, mut c) = (leader(), contact());
        let turn = |l: &mut Leader, c: &mut Contact, commands: &Commands, now, es: Vec<_>| {
            c.set_processed(Some(now), None);
            es.into_iter().for_each(|e| l.receive(e).unwrap());
            let a = commands.admission();
            let turn = l.turn(&Harness, c, a, &[&all], 1, 2, now);
            assert!(turn.refused.is_empty(), "{:?}", turn.refused);
            turn.entries.into_iter().next().unwrap()
        };
        let applies = |e: &Entry| match &e.body {
            Body::Commands(stamped) => stamped.iter().map(|(_, s)| s.apply_at).collect::<Vec<_>>(),
            body => panic!("{body:?}"),
        };
        let first = turn(
            &mut l,
            &mut c,
            &commands,
            NOW,
            vec![envelope(1, None, NOW, 0)],
        );
        l.written(2, &first, NOW);
        l.lead.record(2, 2, -50 * MS as i64, NOW);
        let now = NOW + 1_990 * MS;
        let raised = turn(
            &mut l,
            &mut c,
            &commands,
            now,
            vec![envelope(2, None, now, 0)],
        );
        let at = applies(&raised)[0];
        store(&mut commands, 2, &raised);
        let now = NOW + 2_000 * MS;
        let next = || {
            let mut cancel = envelope(4, None, now, 0);
            (cancel.name, cancel.digest) = (CANCEL.into(), [0; 32]);
            cancel.args = vec![2; 16];
            let mut port_on = envelope(5, None, now, 0);
            port_on.name = port.clone();
            let mut timed = envelope(6, None, now, 0);
            timed.requested = When::Absolute(at - 20 * MS);
            vec![envelope(3, None, now, 0), cancel, port_on, timed]
        };
        let same = turn(&mut l, &mut c, &commands, now, next());
        assert_eq!(l.lead.raised_by(), None, "the extra lead went");
        // A command for an instant far ahead holds none up, nor does an
        // earlier one take the place of the latest.
        let mut others = raised.clone();
        let Body::Commands(stamped) = &mut others.body else {
            unreachable!()
        };
        let mut far = stamped[0].clone();
        (far.0.id, far.0.requested) = (
            envelope(8, None, NOW, 0).id,
            When::Absolute(at + 60_000 * MS),
        );
        far.1.apply_at = at + 60_000 * MS;
        stamped[0].0.id = envelope(9, None, NOW, 0).id;
        stamped[0].1.apply_at = at - 20 * MS;
        stamped.push(far.clone());
        store(&mut commands, 3, &others);
        let mut new = leader();
        new.resume(&commands);
        let other = turn(&mut new, &mut c, &commands, now, next());
        for entry in [same, other] {
            let got = applies(&entry);
            assert_eq!(got[0], at, "{got:?}");
            assert!(got[1..].iter().all(|a| *a < at), "{got:?} before {at}");
        }
        // Once it applied, a command takes the earliest instant again.
        let later = turn(
            &mut l,
            &mut c,
            &commands,
            at,
            vec![far.0, envelope(7, None, at, 0)],
        );
        assert_eq!(applies(&later), [far.1.apply_at, later.floor_ns]);
    }

    // An immediate activation applies a build lead after the floor, where
    // every replica has its flow open; a command that opens none applies at
    // the floor.
    #[test]
    fn a_connection_is_stamped_a_build_lead_past_its_floor() {
        let name = format!("{IS05}receiver.in");
        let mut l = leader();
        let mut c = contact();
        let all = vec![("cut".to_string(), [1; 32]), (name.clone(), [1; 32])];
        let enable = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::EnableCommands(all.clone()),
        };
        let mut a = Admission::default();
        a.admit(1, &enable, &Decls::new()).unwrap();
        l.receive(envelope(1, None, NOW, 0)).unwrap();
        let mut connect = envelope(2, None, NOW, 0);
        connect.name = name;
        connect.args = br#"{"params":{},"activation":{"mode":"activate_immediate"}}"#.to_vec();
        l.receive(connect).unwrap();
        let turn = l.turn(&Harness, &mut c, &a, &[&all], 1, 5, NOW);
        let Body::Commands(stamped) = &turn.entries[0].body else {
            panic!("{:?}", turn.entries[0]);
        };
        let floor = turn.entries[0].floor_ns;
        assert_eq!(stamped[0].1.apply_at, floor);
        assert!(stamped[1].1.apply_at >= floor + BUILD_NS, "{stamped:?}");
    }

    #[test]
    fn a_keyed_command_received_too_long_before_e_is_refused() {
        let mut l = leader();
        let mut c = contact();
        let all = cut();
        l.receive(envelope(1, Some("k"), NOW - RETENTION, 0))
            .unwrap();
        l.receive(envelope(2, None, NOW - RETENTION, 0)).unwrap();
        let turn = l.turn(&Harness, &mut c, &Admission::default(), &[&all], 1, 5, NOW);
        let refused = [(CommandId([1; 16]), Refused::IdempotencyExpired)];
        assert_eq!(turn.refused, refused);
        assert_eq!(turn.entries.len(), 2);
    }

    // A command its receiving replica gave up on leaves the queue before a
    // turn could stamp it.
    #[test]
    fn a_command_received_too_long_ago_is_unqueued() {
        let mut leader = leader();
        leader.receive(envelope(1, None, 5, 0)).unwrap();
        leader.receive(envelope(2, None, 10, 0)).unwrap();
        assert_eq!(leader.unqueue(10), [CommandId([1; 16])]);
        assert!(leader.queued());
        assert_eq!(leader.unqueue(u64::MAX), [CommandId([2; 16])]);
        assert!(!leader.queued());
    }

    // A cancel whose arguments are not a command id never reaches the log.
    // A full set still takes a cancel, which frees room, while it refuses
    // a command `schedule_full`. It also takes an IS-12 write, which is
    // never pending.
    #[test]
    fn a_full_set_takes_a_cancel_and_a_malformed_one_is_refused() {
        let mut l = leader();
        let mut c = contact();
        let mut a = Admission::default();
        let enable = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::EnableCommands(cut()),
        };
        a.admit(1, &enable, &Decls::new()).unwrap();
        let mut index = 2;
        let far = NOW + 3600 * S;
        let small = envelope(101, None, NOW, 0);
        while a.has_room(NOW, &(far, index, 0), &small) {
            let big = envelope(9, None, NOW, 60_000);
            let args = if a.has_room(NOW, &(far, index, 0), &big) {
                60_000
            } else {
                0
            };
            let mut batch = Batch::new(0, 0);
            let stamp = crate::entry::Stamp {
                apply_at: far,
                floor: 0,
                lead: 0,
                late_by: 0,
                term: 1,
            };
            batch
                .push(envelope(index as u8, None, NOW, args), stamp)
                .unwrap();
            a.admit(index, &batch.finish(), &Decls::new()).unwrap();
            index += 1;
        }
        let cancel = |args| {
            let mut e = envelope(100, None, NOW, 0);
            (e.name, e.digest, e.args) = (CANCEL.into(), [0; 32], args);
            e
        };
        assert_eq!(l.receive(cancel(vec![2; 3])), Err(Refused::Malformed));
        l.receive(envelope(101, None, NOW, 0)).unwrap();
        l.receive(cancel(vec![2; 16])).unwrap();
        let mut write = envelope(102, None, NOW, 0);
        (write.name, write.digest) = (IS12.into(), crate::entry::is12_digest());
        l.receive(write).unwrap();
        let mut all = cut();
        all.push((IS12.to_owned(), crate::entry::is12_digest()));
        let turn = l.turn(&Harness, &mut c, &a, &[&all], 1, index, NOW);
        let refused = (CommandId([101; 16]), Refused::ScheduleFull);
        assert_eq!(turn.refused, [refused]);
        let stamped = turn.entries.iter().flat_map(|e| match &e.body {
            Body::Commands(commands) => commands.iter().map(|(e, _)| e.id).collect(),
            _ => Vec::new(),
        });
        assert_eq!(
            stamped.collect::<Vec<_>>(),
            [CommandId([100; 16]), CommandId([102; 16])]
        );
    }

    // The leader decides a late command by its declaration. One that
    // locks and was scheduled is voided `activation_late` once the
    // decision's floor passed it, which released its lock. One that a
    // later `set` on its key reverts is voided `superseded`, while a later
    // `step` leaves it to be restamped. A late cancel whose target is
    // still to apply stands.
    #[test]
    fn a_late_command_is_decided_by_its_declaration() {
        use openraft::{CommittedLeaderId, EntryPayload, LogId};

        use crate::entry::Void;
        use crate::report::Report;
        use crate::state::State;
        use crate::store::Change;

        let id = |index| LogId::new(CommittedLeaderId::new(1, 1), index);
        let verdicts = |later_sets: bool, applied: bool| {
            let keyed = |key: &str, lock, set| Decl {
                keys: vec![key.into()],
                set,
                lock,
                ..Decl::default()
            };
            let decls = Decls::from([
                ("lk".to_string(), keyed("/l", true, true)),
                ("cut".to_string(), keyed("/k", false, true)),
                ("later".to_string(), keyed("/k", false, later_sets)),
            ]);
            let names = ["lk", "cut", "later", "free"];
            let digests: Vec<_> = names.iter().map(|n| (n.to_string(), [1; 32])).collect();
            let mut commands =
                Commands::new(digests.iter().cloned().collect(), [0; 32], decls.clone());
            let mut l = declared(decls);
            let mut c = contact();
            let at = NOW + 20 * MS;
            let stamped = |envelopes: Vec<Envelope>, apply_at| {
                let mut batch = Batch::new(NOW, NOW);
                for e in envelopes {
                    let stamp = crate::entry::Stamp {
                        apply_at,
                        floor: NOW,
                        lead: 0,
                        late_by: 0,
                        term: 1,
                    };
                    batch.push(e, stamp).unwrap();
                }
                batch.finish()
            };
            let named = |id, name: &str| {
                let mut e = envelope(id, None, NOW, 0);
                e.name = name.into();
                e
            };
            let mut locked = named(1, "lk");
            locked.requested = When::Absolute(at);
            let mut cancel = named(3, CANCEL);
            (cancel.digest, cancel.args) = ([0; 32], vec![5; 16]);
            let log = [
                (
                    1,
                    Entry {
                        e_ns: NOW,
                        floor_ns: NOW,
                        body: Body::EnableCommands(digests),
                    },
                ),
                (2, stamped(vec![named(5, "free")], at + 100 * MS)),
                (3, stamped(vec![locked, named(2, "cut"), cancel], at)),
                (4, stamped(vec![named(4, "later")], at + MS)),
            ];
            for (index, entry) in &log {
                commands
                    .apply(id(*index), Some(&entry.encode().unwrap()))
                    .unwrap();
            }
            let raft = openraft::Entry::<crate::TypeConfig> {
                log_id: id(3),
                payload: EntryPayload::Normal(log[2].1.encode().unwrap()),
            };
            c.follow(Change::Committed(&raft), at);
            c.set_processed(Some(at + 10 * MS), None);
            let keys = |e: &Envelope| match e.name.as_str() {
                "lk" => vec!["/l".to_string()],
                CANCEL => vec![],
                _ => vec!["/k".to_string()],
            };
            if applied {
                let mut r = Report {
                    from: 2,
                    seq: 1,
                    committed: Some(id(3)),
                    ..Report::default()
                };
                r.own.processed = Some(at);
                c.fold(&r, NOW, NOW);
            }
            let decided = l.decide(&Harness, &mut c, &commands, &log, keys, 1, NOW);
            let [decision] = &decided[..] else {
                panic!("{decided:?}");
            };
            assert!(at < decision.floor_ns, "the floor passed the lock");
            let Body::Decide { index: 3, verdicts } = &decision.body else {
                panic!("{decision:?}");
            };
            let restamped = |v: &Verdict| matches!(v, Verdict::Restamp { .. });
            let kinds: Vec<_> = verdicts
                .iter()
                .map(|v| if restamped(v) { None } else { Some(*v) })
                .collect();
            kinds
        };
        let void = |why| Some(Verdict::Void(why));
        let stands = Some(Verdict::Stands);
        assert_eq!(
            verdicts(true, false),
            [void(Void::ActivationLate), void(Void::Superseded), stands]
        );
        assert_eq!(
            verdicts(false, false),
            [void(Void::ActivationLate), None, stands]
        );
        assert_eq!(verdicts(true, true), [stands; 3], "2 applied them");
    }

    // Every engine is halted by a fault and holds a late command. None
    // processes past its apply point, so holding it is enough to decide it:
    // it moves to a point ahead of the clock, however long they are halted.
    // One halted that does not say it holds the command may have taken it.
    #[test]
    fn a_late_command_every_halted_engine_holds_is_restamped() {
        use openraft::{CommittedLeaderId, EntryPayload, LogId};

        use crate::report::Report;
        use crate::state::State;
        use crate::store::Change;

        let id = |index| LogId::new(CommittedLeaderId::new(1, 1), index);
        for after in [S, 10 * S, 60 * S] {
            for holds in [true, false] {
                let now = NOW + after;
                let digests = vec![("free".to_string(), [1; 32])];
                let known = digests.iter().cloned().collect();
                let mut commands = Commands::new(known, [0; 32], Default::default());
                let mut e = envelope(5, None, now, 0);
                e.name = "free".into();
                let stamp = Stamp {
                    apply_at: now - 100 * MS,
                    floor: NOW,
                    lead: 0,
                    late_by: 0,
                    term: 1,
                };
                let mut batch = Batch::new(NOW, NOW);
                batch.push(e, stamp).unwrap();
                let enable = Entry {
                    e_ns: NOW,
                    floor_ns: NOW,
                    body: Body::EnableCommands(digests),
                };
                let log = [(1, enable), (2, batch.finish())];
                for (index, entry) in &log {
                    let bytes = entry.encode().unwrap();
                    commands.apply(id(*index), Some(&bytes)).unwrap();
                }
                let raft = openraft::Entry::<crate::TypeConfig> {
                    log_id: id(2),
                    payload: EntryPayload::Normal(log[1].1.encode().unwrap()),
                };
                let mut c = contact();
                c.follow(Change::Committed(&raft), now);
                c.set_halted();
                let mut r = Report {
                    from: 2,
                    seq: 1,
                    committed: Some(id(2)),
                    ..Report::default()
                };
                (r.own.processed, r.own.halted) = (Some(NOW), true);
                if holds {
                    r.unresolved.push(2).unwrap();
                }
                c.fold(&r, now, now);
                let decided =
                    leader().decide(&Harness, &mut c, &commands, &log, |_| vec![], 1, now);
                let points: Vec<_> = decided.iter().map(|e| &e.body).collect();
                match points[..] {
                    [Body::Decide { index: 2, verdicts }] if holds => assert!(
                        matches!(verdicts[..], [Verdict::Restamp { apply_ns, .. }] if apply_ns > now),
                        "{verdicts:?}"
                    ),
                    ref none => assert!(none.is_empty() && !holds, "{none:?}"),
                }
            }
        }
    }

    // A late cancel stands at once while its target is pending here,
    // wherever the target lies, also where the cancel asks to be refused
    // when late. Once the target left the timeline, the cancel is dropped,
    // but not before every engine processed past it: until then one can
    // still take it in time.
    #[test]
    fn a_late_cancel_stands_unless_its_target_is_gone() {
        use openraft::{CommittedLeaderId, EntryPayload, LogId};

        use crate::state::State;
        use crate::store::Change;

        let id = |index| LogId::new(CommittedLeaderId::new(1, 1), index);
        let at = NOW + 20 * MS;
        let verdict = |processed: u64, target: u64, gone: bool| {
            let mut commands =
                Commands::new(cut().into_iter().collect(), [0; 32], Default::default());
            let enable = Entry {
                e_ns: 0,
                floor_ns: 0,
                body: Body::EnableCommands(cut()),
            };
            let one = |e: Envelope, apply_at| {
                let mut batch = Batch::new(NOW, NOW);
                let stamp = crate::entry::Stamp {
                    apply_at,
                    floor: NOW,
                    lead: 0,
                    late_by: 0,
                    term: 1,
                };
                batch.push(e, stamp).unwrap();
                batch.finish()
            };
            let mut cancel = envelope(3, None, NOW, 0);
            (cancel.name, cancel.digest, cancel.args) = (CANCEL.into(), [0; 32], vec![5; 16]);
            cancel.late = crate::entry::Late::Reject;
            let log = [
                (1, enable),
                (2, one(envelope(5, None, NOW, 0), target)),
                (3, one(cancel, at)),
            ];
            for (index, entry) in &log {
                let bytes = entry.encode().unwrap();
                commands.apply(id(*index), Some(&bytes)).unwrap();
            }
            if gone {
                commands.pending.remove(&(target, 2, 0));
            }
            let raft = openraft::Entry::<crate::TypeConfig> {
                log_id: id(3),
                payload: EntryPayload::Normal(log[2].1.encode().unwrap()),
            };
            let mut c = contact();
            c.follow(Change::Committed(&raft), at);
            c.set_processed(Some(processed), None);
            let decided = leader().decide(&Harness, &mut c, &commands, &log, |_| vec![], 1, NOW);
            decided.first().map(|d| match &d.body {
                Body::Decide { index: 3, verdicts } => verdicts[0],
                body => panic!("{body:?}"),
            })
        };
        for target in [at + MS, at + S] {
            for processed in [at - MS, at, at + 10 * MS] {
                let verdict = verdict(processed, target, false);
                assert_eq!(verdict, Some(Verdict::Stands), "{processed} {target}");
            }
        }
        let dropped = Verdict::Void(crate::entry::Void::TooLate);
        assert_eq!(verdict(at - MS, at + MS, true), None);
        assert_eq!(verdict(at, at + MS, true), Some(dropped));
    }

    #[test]
    fn a_restart_cannot_decide_a_future_index_from_an_old_report() {
        use crate::report::{Config, Report};
        use openraft::{CommittedLeaderId, LogId};

        let mut c = contact();
        let mut config = Config::default();
        config
            .sets
            .push(heapless::Vec::from_slice(&[1, 2]).unwrap())
            .unwrap();
        c.set_config(config, &[]);
        let id = |index| LogId::new(CommittedLeaderId::new(1, 1), index);
        c.note_commit(id(4));
        // A peer still reports the old group's indices while the new
        // group starts its log again.
        let mut report = Report {
            from: 2,
            seq: 1,
            ..Report::default()
        };
        report.unresolved.push(8).unwrap();
        c.fold(&report, NOW, NOW);
        assert!(c.unresolved_anywhere(NOW).contains(&8));
        let commands = Commands::new(cut().into_iter().collect(), [0; 32], Default::default());
        let mut l = leader();
        let mut decide =
            |c: &mut Contact| l.decide(&Harness, c, &commands, &[], |_| vec![], 1, NOW);
        assert!(decide(&mut c).is_empty());
        // When the new log reaches 8, a late commit needs its own decision.
        c.committed(id(8), NOW, None, NOW);
        assert!(matches!(
            decide(&mut c).as_slice(),
            [Entry {
                body: Body::Decide { index: 8, .. },
                ..
            }]
        ));
    }

    // An entry this voter holds unresolved and nobody applied is decided
    // once every engine processed past its apply point, not before: its
    // command is restamped with the extra lead, the decision moves it in
    // the timeline, and its commit settles the entry in the contact core.
    #[test]
    fn an_unresolved_entry_is_decided_once_and_settled_by_its_commit() {
        use openraft::{CommittedLeaderId, EntryPayload, LogId};

        use crate::state::State;
        use crate::store::Change;

        let id = |index| LogId::new(CommittedLeaderId::new(1, 1), index);
        let raft = |index, entry: &Entry| openraft::Entry::<crate::TypeConfig> {
            log_id: id(index),
            payload: EntryPayload::Normal(entry.encode().unwrap()),
        };
        let mut l = leader();
        let mut c = contact();
        let mut commands = Commands::new(cut().into_iter().collect(), [0; 32], Default::default());
        let enable = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::EnableCommands(cut()),
        };
        let mut command = Batch::new(NOW, NOW);
        let stamp = crate::entry::Stamp {
            apply_at: NOW + 20 * MS,
            floor: NOW,
            lead: 0,
            late_by: 0,
            term: 1,
        };
        command.push(envelope(1, None, NOW, 0), stamp).unwrap();
        let command = command.finish();
        for (index, entry) in [(1, &enable), (2, &command)] {
            commands
                .apply(id(index), Some(&entry.encode().unwrap()))
                .unwrap();
        }
        // Its commit is known only past its deadline.
        c.follow(Change::Committed(&raft(2, &command)), NOW + 20 * MS);
        let log = [(1, enable.clone()), (2, command.clone())];
        let mut decide = |c: &mut Contact, commands: &Commands| {
            l.decide(&Harness, c, commands, &log, |_| vec![], 1, NOW)
        };
        assert!(
            decide(&mut c, &commands).is_empty(),
            "nobody processed past it yet"
        );
        c.set_processed(Some(NOW + 20 * MS), None);
        // A fault that falls on it leaves it to the fault's verdict, also on
        // a leader that took it out of its own timeline.
        let slot = (NOW + 20 * MS, 2, 0);
        c.set_fault(Some(crate::report::Fault {
            stage: crate::decide::Stage::Process,
            at: slot.0,
            commands: Some((slot, slot)),
        }));
        assert!(decide(&mut c, &commands).is_empty(), "a fault falls on it");
        let mut taken = Commands::new(cut().into_iter().collect(), [0; 32], Default::default());
        for (index, entry) in [(1, &enable), (2, &command)] {
            taken
                .apply(id(index), Some(&entry.encode().unwrap()))
                .unwrap();
        }
        assert_eq!(taken.advance(slot.0, |_| false, |_| vec![]).len(), 1);
        assert!(decide(&mut c, &taken).is_empty(), "taken out here");
        c.set_fault(None);
        let decided = decide(&mut c, &commands);
        let [decision] = &decided[..] else {
            panic!("{decided:?}");
        };
        let Body::Decide { index: 2, verdicts } = &decision.body else {
            panic!("{decision:?}");
        };
        let [Verdict::Restamp { apply_ns, count: 1 }] = verdicts[..] else {
            panic!("{verdicts:?}");
        };
        assert!(apply_ns >= decision.floor_ns + crate::stamp::EXTRA_LEAD);
        // A command stamped after the decision applies no earlier than the
        // one it moved.
        let mut after = leader();
        after.decide(&Harness, &mut c, &commands, &log, |_| vec![], 1, NOW);
        after.receive(envelope(9, None, NOW, 0)).unwrap();
        let turn = after.turn(&Harness, &mut c, commands.admission(), &[], 1, 4, NOW);
        assert_eq!(turn.entries[0].body.apply_min(), Some(apply_ns));
        // A decision the log does not hold, as one whose write stopped or
        // failed, is made again; one it holds is not.
        assert_eq!(decide(&mut c, &commands), decided, "not written");
        // A fault's Void in the log that `commands` has not applied takes the
        // command out first.
        let void = Entry {
            e_ns: NOW,
            floor_ns: NOW,
            body: Body::FaultVerdict {
                slot,
                void: Some((crate::decide::Stage::Process, NOW + 90 * MS)),
            },
        };
        let voided = [log[0].clone(), log[1].clone(), (3, void)];
        let waits = l.decide(&Harness, &mut c, &commands, &voided, |_| vec![], 1, NOW);
        assert!(waits.is_empty(), "{waits:?}");
        l.handing(decision);
        let held = l.decide(&Harness, &mut c, &commands, &log, |_| vec![], 1, NOW);
        assert!(held.is_empty(), "handed, its write still out");
        let log = [log[0].clone(), log[1].clone(), (3, decision.clone())];
        let again = l.decide(&Harness, &mut c, &commands, &log, |_| vec![], 1, NOW);
        assert!(again.is_empty(), "decided once");
        // A handed write that fails leaves its entry handed for the rest of
        // its term, in which this replica no longer leads: a write fails
        // only once it does not. A later term decides the entry again,
        // unless that leader's log holds the decision, committed or not.
        let mut c2 = contact();
        c2.follow(Change::Committed(&raft(2, &command)), NOW + 20 * MS);
        c2.set_processed(Some(NOW + 20 * MS), None);
        let unwritten = &log[..2];
        l.handing(decision);
        let held = l.decide(&Harness, &mut c2, &commands, unwritten, |_| vec![], 1, NOW);
        assert!(held.is_empty(), "handed for its term");
        c2.note_commit(LogId::new(CommittedLeaderId::new(2, 1), 4));
        let next = leader().decide(&Harness, &mut c2, &commands, &log, |_| vec![], 2, NOW);
        assert!(next.is_empty(), "an earlier term's decision in the log");
        let again = l.decide(&Harness, &mut c2, &commands, unwritten, |_| vec![], 2, NOW);
        assert!(
            matches!(
                &again[..],
                [Entry {
                    body: Body::Decide { index: 2, .. },
                    ..
                }]
            ),
            "{again:?}"
        );

        commands
            .apply(id(3), Some(&decision.encode().unwrap()))
            .unwrap();
        let moved: Vec<_> = commands.pending_of(3).map(|(s, _)| *s).collect();
        assert_eq!(moved, [(apply_ns, 3, 0)]);
        assert_eq!(commands.restamps(&moved[0]), 1);
        c.follow(Change::Committed(&raft(3, decision)), NOW + 20 * MS);
        assert!(c.unresolved_here().all(|i| i != 2));
        assert!(c.unresolved_anywhere(NOW).is_empty());
        assert!(c.applied_by_some(2, NOW, NOW), "settled, as before");
    }

    // A target and its cancel that every voter learned past their
    // deadlines: the cancel stands, and the decision on the target waits
    // until the cancel took it out, or a replica that took it out before
    // would diverge on the restamp. Each timeline cancels the target,
    // whether it held the cancel back or took it in time.
    #[test]
    fn a_late_target_waits_for_its_late_cancel() {
        use openraft::{CommittedLeaderId, EntryPayload, LogId};

        use crate::state::State;
        use crate::store::Change;

        let id = |index| LogId::new(CommittedLeaderId::new(1, 1), index);
        let command = |id: u8, name: &str, apply_at| {
            let mut e = envelope(id, None, NOW, 0);
            if name == CANCEL {
                (e.name, e.digest, e.args) = (CANCEL.into(), [0; 32], vec![1; 16]);
            }
            let stamp = Stamp {
                apply_at,
                floor: NOW,
                lead: 0,
                late_by: 0,
                term: 1,
            };
            let mut batch = Batch::new(NOW, NOW);
            batch.push(e, stamp).unwrap();
            batch.finish()
        };
        let enable = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::EnableCommands(cut()),
        };
        // The contact cores stand at NOW + 10 ms, past both deadlines.
        let (at, learned) = (NOW + 20 * MS, NOW + 10 * MS);
        let log = [
            (1, enable),
            (2, command(1, "cut", at + MS)),
            (3, command(2, CANCEL, at)),
        ];
        let mut cs = three_hashes([7; 32]);
        for c in &mut cs {
            for (index, entry) in &log {
                let raft = openraft::Entry::<crate::TypeConfig> {
                    log_id: id(*index),
                    payload: EntryPayload::Normal(entry.encode().unwrap()),
                };
                c.follow(Change::Committed(&raft), learned);
            }
            c.set_processed(Some(at + MS), None);
        }
        let period = crate::contact::PERIOD;
        for now in [learned + period, learned + 2 * period] {
            crate::contact::departures::exchange(&mut cs, now, &[]);
        }
        let start = || {
            let mut c = Commands::new(cut().into_iter().collect(), [0; 32], Default::default());
            for (index, entry) in &log {
                c.apply(id(*index), Some(&entry.encode().unwrap())).unwrap();
            }
            c
        };
        let now = learned + 2 * period;
        let decided = leader().decide(&Harness, &mut cs[0], &start(), &log, |_| vec![], 1, now);
        let [decision] = &decided[..] else {
            panic!("{decided:?}");
        };
        let Body::Decide { index: 3, verdicts } = &decision.body else {
            panic!("{decision:?}");
        };
        assert_eq!(verdicts[..], [Verdict::Stands]);
        let decision = decision.encode().unwrap();
        for contact in &cs {
            let mut unresolved: Vec<_> = contact.unresolved_here().collect();
            unresolved.sort_unstable();
            assert_eq!(unresolved, [2, 3]);
            let mut held = start();
            let due = held.advance(at + MS, |i| unresolved.contains(&i), |_| vec![]);
            assert!(due.is_empty(), "{due:?}");
            held.apply(id(4), Some(&decision)).unwrap();
            held.advance(at + 2 * MS, |i| i == 2, |_| vec![]);
            let mut taken = start();
            taken.advance(at + MS, |i| i == 2, |_| vec![]);
            taken.apply(id(4), Some(&decision)).unwrap();
            for c in [held, taken] {
                assert_eq!(c.pending().count(), 0, "the target is cancelled");
                assert!(!c.diverged());
            }
        }
    }

    // A followed flow the lane cannot build on goes in without its
    // definition while the lane is unbuilt, stamped W_arm past the floor
    // as every followed flow then is, so the build waits instead of
    // taking an earlier flow the source has left: input 0's flow A
    // passes, B does not, input 1 arrives and nothing builds; A again,
    // and it builds on A and input 1's flow.
    #[test]
    fn a_refused_followed_flow_holds_the_build_until_one_passes() {
        use crate::observe::{Flow, Observed};
        use crate::report::InputRecord;

        let record = |input, flow| InputRecord {
            input,
            history_ns: 40 * MS,
            flow,
            route: 0,
        };
        let def = |flow| ["A", "B", "C"][flow as usize - 1].to_string();
        let mut cs = three_hashes([7; 32]);
        cs[0].note_commit(openraft::LogId::new(
            openraft::CommittedLeaderId::new(1, 1),
            1,
        ));
        let mut l = leader();
        let mut observed = Observed::default();
        let period = crate::contact::PERIOD as usize;
        let mut run = |cs: &mut [Contact], observed: &mut Observed, from, records: &[_]| {
            for c in cs.iter_mut() {
                c.set_processed(None, Some(30 * MS));
                c.set_inputs(records);
            }
            for now in (from..from + 60 * MS).step_by(period) {
                crate::contact::departures::exchange(cs, now, &[]);
                let passes: Passes<'_> = &|_, _, d| d != "B";
                let followed = (2, 20 * MS, &[0, 1][..], passes);
                for e in l.inputs(
                    &Harness,
                    &mut cs[0],
                    observed,
                    followed,
                    |_, f| Some(def(f)),
                    |_, _| 0,
                    1,
                    now,
                ) {
                    // Unbuilt, a followed flow applies W_arm past the floor.
                    if let Body::InputFlow { apply_ns, .. } = e.body
                        && observed.built.is_none()
                    {
                        assert!(apply_ns >= e.floor_ns + W_ARM_NS, "{e:?}");
                    }
                    observed.apply(&e.body);
                    observed.record_build(&[0, 1]);
                }
            }
        };
        run(&mut cs, &mut observed, NOW + 12 * MS, &[record(0, 1)]);
        run(&mut cs, &mut observed, NOW + 72 * MS, &[record(0, 2)]);
        run(
            &mut cs,
            &mut observed,
            NOW + 132 * MS,
            &[record(0, 2), record(1, 3)],
        );
        let last = |o: &Observed, input| o.flow[&input].last().unwrap().1.clone();
        let refused = Flow {
            digest: 2,
            definition: None,
        };
        assert_eq!(last(&observed, 0), refused);
        assert_eq!(observed.built, None, "nothing builds on a refused flow");
        run(
            &mut cs,
            &mut observed,
            NOW + 192 * MS,
            &[record(0, 1), record(1, 3)],
        );
        let built = observed.built.clone().expect("built once A passes again");
        assert_eq!(built.at, observed.flow[&0].last().unwrap().0);
        assert_eq!(built.flows, [last(&observed, 0), last(&observed, 1)]);
        assert_eq!(built.flows[0].definition.as_deref(), Some("A"));
    }

    // An input observation has an apply point as a command has: committed
    // past a replica's deadline, that replica holds it unresolved and its
    // fence's digest for each tick from the apply point on differs from
    // the peers', so it publishes none of them. The leader decides it with
    // no verdict, as there is no command to restamp, and the decision's
    // commit settles it.
    #[test]
    fn a_late_input_observation_is_withheld_until_an_empty_decision_settles_it() {
        use openraft::{CommittedLeaderId, EntryPayload, LogId};

        use crate::store::Change;

        let id = |index| LogId::new(CommittedLeaderId::new(1, 1), index);
        let raft = |index, entry: &Entry| openraft::Entry::<crate::TypeConfig> {
            log_id: id(index),
            payload: EntryPayload::Normal(entry.encode().unwrap()),
        };
        let mut l = leader();
        let mut c = contact();
        let commands = Commands::new(cut().into_iter().collect(), [0; 32], Default::default());
        let apply = NOW + 20 * MS;
        let flow = Entry {
            e_ns: NOW,
            floor_ns: NOW,
            body: Body::InputFlow {
                input: 0,
                digest: 99,
                definition: None,
                apply_ns: apply,
            },
        };
        // Its commit is known only past its deadline.
        c.follow(Change::Stored(&raft(1, &flow)), NOW);
        c.follow(Change::Committed(&raft(1, &flow)), apply);
        assert!(!c.in_doubt(apply - 1, apply));
        assert!(c.in_doubt(apply, apply));
        c.set_processed(Some(apply), None);
        let log = [(1, flow.clone())];
        let decided = l.decide(&Harness, &mut c, &commands, &log, |_| vec![], 1, NOW);
        let [decision] = &decided[..] else {
            panic!("{decided:?}");
        };
        assert_eq!(
            decision.body,
            Body::Decide {
                index: 1,
                verdicts: vec![]
            }
        );
        c.follow(Change::Committed(&raft(2, decision)), apply);
        assert!(c.in_doubt(apply, apply), "read without it");
        let next = apply + c.timing(apply).guard() + 1;
        assert!(!c.in_doubt(next, apply));
    }

    // A building flow every engine voter learned past its deadline is
    // restamped past the floor, where the lane will be built, by W_arm
    // doubled at each restamp up to 8 W_arm. Where a later flow of its
    // input is in the log, committed or not, applying after it and before
    // that point, a restamp would revert that flow, so it is voided
    // superseded instead. An engine that holds it unresolved and has
    // processed no tick, as one whose build was refused, cannot take it in
    // time either, so it is decided the same. An engine that started built
    // still reports its state built throughout: the build record is the
    // replicated state's.
    #[test]
    fn a_late_building_flow_is_restamped_or_superseded() {
        use openraft::{CommittedLeaderId, EntryPayload, LogId};

        use crate::state::State;
        use crate::store::Change;

        let id = |index| LogId::new(CommittedLeaderId::new(1, 1), index);
        let raft = |index, entry: &Entry| openraft::Entry::<crate::TypeConfig> {
            log_id: id(index),
            payload: EntryPayload::Normal(entry.encode().unwrap()),
        };
        let apply = NOW + 20 * MS;
        let flow = |digest, apply_ns| Entry {
            e_ns: NOW,
            floor_ns: NOW,
            body: Body::InputFlow {
                input: 0,
                digest,
                definition: Some(format!("{digest}")),
                apply_ns,
            },
        };
        let restamped = |count| Entry {
            e_ns: NOW,
            floor_ns: NOW,
            body: Body::Decide {
                index: 1,
                verdicts: vec![Verdict::Restamp {
                    apply_ns: apply + 10 * MS,
                    count,
                }],
            },
        };
        let (building, later) = (flow(1, apply), flow(2, apply + 100 * MS));
        // Whether a later flow is in the log and committed, how often the
        // building flow was restamped before, whether the engine processed
        // a tick, and the verdict's count and lead, none for superseded.
        let cases = [
            (None, 0, true, Some((1, 2 * W_ARM_NS))),
            (None, 0, false, Some((1, 2 * W_ARM_NS))),
            (Some(true), 0, true, None),
            (Some(false), 0, true, None),
            (None, 2, true, Some((3, 8 * W_ARM_NS))),
            (None, 5, true, Some((6, 8 * W_ARM_NS))),
        ];
        for (later_committed, before, processing, verdict) in cases {
            let mut l = leader();
            let mut c = contact();
            c.set_built(true, false);
            let mut commands =
                Commands::new(cut().into_iter().collect(), [0; 32], Default::default());
            commands.follow(vec![0]);
            let mut log = vec![(1, building.clone())];
            if before > 0 {
                log.push((2, restamped(before)));
            }
            let late = log.len() as u64;
            for (index, e) in &log {
                let bytes = e.encode().unwrap();
                commands.apply(id(*index), Some(&bytes)).unwrap();
                c.follow(Change::Committed(&raft(*index, e)), apply);
            }
            if let Some(committed) = later_committed {
                let index = late + 1;
                if committed {
                    let bytes = later.encode().unwrap();
                    commands.apply(id(index), Some(&bytes)).unwrap();
                    c.follow(Change::Committed(&raft(index, &later)), apply);
                }
                log.push((index, later.clone()));
            }
            let built = commands.observed().built.as_ref().unwrap().at;
            assert_eq!(built, if before > 0 { apply + 10 * MS } else { apply });
            if processing {
                c.set_processed(Some(built), None);
            }
            let decided = l.decide(&Harness, &mut c, &commands, &log, |_| vec![], 1, NOW);
            let [decision] = &decided[..] else {
                panic!("{decided:?}");
            };
            let Body::Decide { index, verdicts } = &decision.body else {
                panic!("{decision:?}");
            };
            assert_eq!(*index, late);
            let next = log.last().unwrap().0 + 1;
            c.follow(Change::Committed(&raft(next, decision)), apply);
            assert!(c.built());
            match (&verdicts[..], verdict) {
                ([Verdict::Void(Void::Superseded)], None) => {}
                ([Verdict::Restamp { apply_ns, count }], Some((n, lead))) => {
                    assert_eq!(*count, n);
                    let floor = decision.floor_ns;
                    assert!((floor + lead..floor + lead + 100 * MS).contains(apply_ns));
                }
                _ => panic!("{verdicts:?}, expected {verdict:?}"),
            }
        }
    }

    // Every engine voter's fault on a tick the Void ends halts it short of
    // A_v, and each learned the Void past its deadline and holds it
    // unresolved: none can take it in time, so the leader restamps it,
    // once. While a peer short of A_v does not hold it, that peer may
    // still take it in time and the leader waits. Where a peer took it and
    // processed past A_v, its state applied the Void, so it stands.
    #[test]
    fn a_void_every_halted_voter_holds_unresolved_is_restamped() {
        use openraft::{CommittedLeaderId, EntryPayload, LogId};

        use crate::report::{Config, Report};
        use crate::state::State;
        use crate::store::Change;

        let id = LogId::new(CommittedLeaderId::new(1, 1), 3);
        let a_v = NOW;
        let void = Entry {
            e_ns: NOW,
            floor_ns: NOW,
            body: Body::FaultVerdict {
                slot: (NOW - 20 * MS, 2, 0),
                void: Some((crate::decide::Stage::Process, a_v)),
            },
        };
        let mut commands = Commands::new(cut().into_iter().collect(), [0; 32], Default::default());
        commands.apply(id, Some(&void.encode().unwrap())).unwrap();
        let raft = openraft::Entry::<crate::TypeConfig> {
            log_id: id,
            payload: EntryPayload::Normal(void.encode().unwrap()),
        };
        // This voter, short of A_v, holds the Void unresolved; voter 2 is
        // its peer.
        let holding = || {
            let mut c = contact();
            let mut config = Config::default();
            config
                .sets
                .push(heapless::Vec::from_slice(&[1, 2]).unwrap())
                .unwrap();
            c.set_config(config, &[]);
            c.set_processed(Some(NOW - 40 * MS), None);
            c.follow(Change::Committed(&raft), a_v);
            c
        };
        let peer = |seq, processed, unresolved: &[u64]| {
            let mut r = Report {
                from: 2,
                seq,
                committed: Some(id),
                ..Report::default()
            };
            r.own.processed = Some(processed);
            for &index in unresolved {
                r.unresolved.push(index).unwrap();
            }
            r
        };
        let log = [(3, void)];
        let verdicts = |decided: Vec<Entry>| match &decided[..] {
            [
                Entry {
                    body: Body::Decide { index: 3, verdicts },
                    ..
                },
            ] => verdicts.clone(),
            _ => panic!("{decided:?}"),
        };

        let mut c = holding();
        let mut l = leader();
        let mut decide =
            |c: &mut Contact| l.decide(&Harness, c, &commands, &log, |_| vec![], 1, NOW);
        c.fold(&peer(1, NOW - 40 * MS, &[]), NOW, NOW);
        assert!(decide(&mut c).is_empty(), "2 may still take it in time");
        c.fold(&peer(2, NOW - 40 * MS, &[3]), NOW, NOW);
        let decided = decide(&mut c);
        let restamped = verdicts(decided.clone());
        assert!(
            matches!(restamped[..], [Verdict::Restamp { apply_ns, count: 1 }] if apply_ns > a_v),
            "{restamped:?}"
        );
        assert_eq!(decide(&mut c), decided, "not written");
        let written = [log[0].clone(), (4, decided[0].clone())];
        let again = l.decide(&Harness, &mut c, &commands, &written, |_| vec![], 1, NOW);
        assert!(again.is_empty(), "decided once");

        let mut c = holding();
        c.fold(&peer(1, NOW, &[]), NOW, NOW);
        let decided = leader().decide(&Harness, &mut c, &commands, &log, |_| vec![], 1, NOW);
        assert_eq!(verdicts(decided), [Verdict::Stands], "2 applied it");
    }

    // Without an estimate E there is no apply point to stamp a Void with:
    // a fault on a command waits for one.
    #[test]
    fn a_fault_waits_for_an_estimate() {
        let mut c = contact();
        c.set_processed(None, None);
        let slot = (NOW, 2, 0);
        c.set_fault(Some(crate::report::Fault {
            stage: crate::decide::Stage::Process,
            at: NOW,
            commands: Some((slot, slot)),
        }));
        let mut batch = Batch::new(NOW, NOW);
        let stamp = crate::entry::Stamp {
            apply_at: NOW,
            floor: NOW,
            lead: 0,
            late_by: 0,
            term: 1,
        };
        batch.push(envelope(1, None, NOW, 0), stamp).unwrap();
        let log = [(2, batch.finish())];
        let mut l = leader();
        let (entries, alarm) = l.faults(&Harness, &mut c, &log, |_, _| true, 1, NOW);
        assert!(entries.is_empty() && alarm.is_none());
        c.set_processed(Some(NOW), None);
        let (entries, _) = l.faults(&Harness, &mut c, &log, |_, _| true, 1, NOW);
        assert_eq!(entries.len(), 1, "decided once E is known");
    }

    // A fault on a command halts every engine, and the leader's own clock
    // does not count. The Void is stamped at once by the clock of an engine
    // whose does, ahead of it, however long they are halted.
    #[test]
    fn a_leader_whose_clock_does_not_count_voids_what_halted_every_engine() {
        for after in [5 * MS, 60 * S] {
            let mut c = contact();
            c.set_built(true, false);
            let slot = (NOW, 2, 0);
            let fault = Some(crate::report::Fault {
                stage: crate::decide::Stage::Process,
                at: NOW,
                commands: Some((slot, slot)),
            });
            c.set_fault(fault);
            c.set_halted();
            // The leader's clock is 1 s behind.
            let (theirs, now) = (NOW + after, NOW + after - S);
            let mut r = crate::report::Report {
                from: 2,
                seq: 1,
                sent_at: theirs,
                fault,
                ..Default::default()
            };
            (r.own.processed, r.own.halted) = (Some(NOW), true);
            (r.own.built, r.own.clock_verified) = (true, true);
            c.fold(&r, now, now);
            assert!(!c.clock_verified(now));
            let mut batch = Batch::new(NOW, NOW);
            let stamp = crate::entry::Stamp {
                apply_at: NOW,
                floor: NOW,
                lead: 0,
                late_by: 0,
                term: 1,
            };
            batch.push(envelope(1, None, NOW, 0), stamp).unwrap();
            let log = [(2, batch.finish())];
            let (entries, _) = leader().faults(&Harness, &mut c, &log, |_, _| true, 1, now);
            let bodies: Vec<_> = entries.iter().map(|e| &e.body).collect();
            assert!(
                matches!(bodies[..], [Body::FaultVerdict { void: Some((_, a_v)), .. }] if *a_v > theirs),
                "{bodies:?}"
            );
        }
    }

    // At 48000/1024 a tick is no whole number of ns, and the index math
    // rounds each instant to the nearest one: a stamp the lead past an
    // estimate on the grid can lie 1 ns short of the estimate plus the
    // lead counted apart. A fault's Void is written at every estimate.
    #[test]
    fn a_void_is_stamped_at_every_estimate_on_a_rounding_grid() {
        use mfdk_time::IndexMath;
        let rate = Rate::new(48000, 1024).unwrap();
        let first = Harness.first_index_from(rate, NOW);
        for i in first..first + 3 {
            let e = Harness.time_of(rate, i);
            let mut c = contact();
            c.set_processed(Some(e), None);
            let slot = (e, 2, 0);
            c.set_fault(Some(crate::report::Fault {
                stage: crate::decide::Stage::Process,
                at: e,
                commands: Some((slot, slot)),
            }));
            let mut batch = Batch::new(e, e);
            let stamp = crate::entry::Stamp {
                apply_at: e,
                floor: e,
                lead: 0,
                late_by: 0,
                term: 1,
            };
            batch.push(envelope(1, None, e, 0), stamp).unwrap();
            let log = [(2, batch.finish())];
            let mut l = Leader::new(Lead::new(&Harness, rate, 30 * MS), Default::default());
            let (entries, _) = l.faults(&Harness, &mut c, &log, |_, _| true, 1, e);
            assert_eq!(entries.len(), 1, "estimate at index {i}");
        }
    }

    // A leader whose first call in a new term decides faults enters that
    // term, so its next stamp does not read the slack history and the cap
    // mark of the term before.
    #[test]
    fn deciding_faults_enters_the_term() {
        let mut l = leader();
        l.enter(1);
        let _ = l.faults(&Harness, &mut contact(), &[], |_, _| false, 2, NOW);
        assert_eq!(l.term, 2);
    }

    // A majority of the engine voters halted at a tick that applied no
    // command: nothing to void, and the alarm names the tick.
    #[test]
    fn a_majority_halted_on_no_command_is_unattributed() {
        let mut c = contact();
        let mut config = crate::report::Config::default();
        let one = heapless::Vec::from_slice(&[1]).unwrap();
        config.sets.push(one).unwrap();
        c.set_config(config, &[]);
        c.set_fault(Some(crate::report::Fault {
            stage: crate::decide::Stage::Process,
            at: NOW,
            commands: None,
        }));
        let (entries, alarm) = leader().faults(&Harness, &mut c, &[], |_, _| false, 1, NOW);
        assert!(entries.is_empty());
        assert_eq!(alarm, Some(NOW));
    }

    #[test]
    fn commands_beyond_one_entry_go_into_the_next() {
        let mut l = leader();
        let mut c = contact();
        let all = cut();
        for id in 0..3 {
            l.receive(envelope(id, None, NOW, MAX_ENTRY / 3)).unwrap();
        }
        let turn = l.turn(&Harness, &mut c, &Admission::default(), &[&all], 1, 5, NOW);
        let sizes: Vec<_> = turn.entries[1..]
            .iter()
            .map(|e| match &e.body {
                Body::Commands(c) => c.len(),
                _ => 0,
            })
            .collect();
        assert_eq!(sizes, [2, 1]);
    }

    fn commands_entry(stamps: &[(u8, u64)]) -> Entry {
        let mut batch = Batch::new(NOW, NOW);
        for &(id, apply_at) in stamps {
            let stamp = crate::entry::Stamp {
                apply_at,
                floor: NOW,
                lead: 0,
                late_by: 0,
                term: 1,
            };
            batch.push(envelope(id, None, NOW, 0), stamp).unwrap();
        }
        batch.finish()
    }

    // A command later in the log counts against a restamp at its point
    // there: one a decision restamped counts at its new point, one it
    // voided does not, one applying at or before the late one's point, or
    // after the restamp point, does not.
    #[test]
    fn a_restamp_reverts_the_commands_later_in_the_log_up_to_its_point() {
        let a = NOW + 20 * MS;
        let r = NOW + 100 * MS;
        let log = [
            (2, commands_entry(&[(1, a)])),
            (
                3,
                commands_entry(&[(2, a), (3, a + MS), (4, r + MS), (5, a + MS)]),
            ),
            (
                4,
                Entry {
                    e_ns: 0,
                    floor_ns: 0,
                    body: Body::Decide {
                        index: 3,
                        verdicts: vec![
                            Verdict::Stands,
                            Verdict::Restamp {
                                apply_ns: r + MS,
                                count: 1,
                            },
                            Verdict::Restamp {
                                apply_ns: r,
                                count: 1,
                            },
                            Verdict::Void(crate::entry::Void::Late),
                        ],
                    },
                },
            ),
        ];
        let ids = |e: &Envelope| vec![format!("/{}", e.id.0[0])];
        let set = reverted(&placed(&log), 2, a, r, ids, |_| true);
        assert_eq!(set, [vec!["/4".to_string()]]);
        // A step there voids nothing: only a later `set` would be reverted.
        let step = reverted(&placed(&log), 2, a, r, ids, |e| e.id.0[0] != 4);
        assert!(step.is_empty());
    }

    // Two voters ask to roll: the leader stamps the one the gate passes at
    // its floor, its apply point, and not the other while it stamped one
    // its log does not hold yet.
    #[test]
    fn a_granted_departure_is_stamped_at_the_floor_one_roll_at_a_time() {
        use crate::depart::{Class, Departure};
        let mut cs = three_hashes([7; 32]);
        cs[1].depart(Some(Class::Roll), true);
        cs[2].depart(Some(Class::Roll), true);
        let at = NOW + 20 * MS;
        for now in (NOW + 12 * MS..=at).step_by(crate::contact::PERIOD as usize) {
            crate::contact::departures::exchange(&mut cs, now, &[]);
        }
        let mut l = leader();
        let entries = l.depart(&Harness, &mut cs[0], &[], 1, at);
        let [entry] = &entries[..] else {
            panic!("{entries:?}");
        };
        let departure = Departure {
            voter: 2,
            class: Class::Roll,
            apply_ns: entry.floor_ns,
        };
        assert_eq!(entry.body, Body::Departure(departure));
        assert!(entry.floor_ns > entry.e_ns);
        assert!(l.depart(&Harness, &mut cs[0], &[], 1, at).is_empty());
        // 2 started again and reports no departure: it holds the gate for
        // no other, and its next departure is stamped in the same term.
        cs[1] = three_hashes([7; 32]).remove(1);
        let mut now = at;
        let mut rounds = |cs: &mut Vec<Contact>| {
            for _ in 0..10 {
                now += crate::contact::PERIOD;
                crate::contact::departures::exchange(cs, now, &[]);
            }
            now
        };
        let voter = |entries: &[Entry]| match entries {
            [
                Entry {
                    body: Body::Departure(d),
                    ..
                },
            ] => d.voter,
            _ => panic!("{entries:?}"),
        };
        let now = rounds(&mut cs);
        assert_eq!(voter(&l.depart(&Harness, &mut cs[0], &[], 1, now)), 3);
        cs[1].depart(Some(Class::Eviction), false);
        let now = rounds(&mut cs);
        assert_eq!(voter(&l.depart(&Harness, &mut cs[0], &[], 1, now)), 2);
    }

    // The leader hands the output over to the key of engines 2 and 3, and 2
    // departs before that naming is in the log. Its departure waits: its
    // apply point has to follow the switch point the naming sets.
    #[test]
    fn a_departure_waits_for_the_naming_in_flight() {
        use crate::contact::tests::naming;
        use crate::depart::Class;
        use crate::store::Change;
        let mut cs = three_hashes([7; 32]);
        for c in &mut cs[1..] {
            c.set_identity([2; 32], Default::default(), [7; 32]);
            c.set_revision(2);
        }
        for c in &mut cs {
            c.set_ready(true);
            c.follow(Change::Committed(&naming(&[1], 1, NOW, 1)), NOW - 100 * MS);
        }
        let talk = |cs: &mut [Contact], from: u64, to: u64| {
            for now in (from..=to).step_by(crate::contact::PERIOD as usize) {
                crate::contact::departures::exchange(cs, now, &[]);
            }
        };
        let (stamped, asked) = (NOW + 20 * MS, NOW + 30 * MS);
        talk(&mut cs, NOW + 12 * MS, stamped);
        let mut l = leader();
        let named = l.name(&Harness, &mut cs[0], &[], Some(2), stamped).unwrap();
        assert!(matches!(named.body, Body::Baseline { key, .. } if key == [2; 32]));
        cs[1].depart(Some(Class::Eviction), false);
        talk(&mut cs, stamped + 2 * MS, asked);
        assert!(!cs[0].grant(asked, &[]).is_empty(), "it asks");
        assert_eq!(l.depart(&Harness, &mut cs[0], &[], 1, asked), []);
    }

    // Engine 2 alone computes under the key the log names last, and asks to
    // depart as engine 3, the only one that could follow, is not ready. One
    // that may be again in a moment holds the departure up to HOLD, one out
    // of contact up to LAPSE, and one that is not built, which cannot follow
    // soon, not at all. A request it took back 300 ms before counts no time,
    // nor does one made in a term this leader led before.
    #[test]
    fn a_departure_waits_a_bounded_time_for_an_engine_that_may_follow() {
        use crate::contact::tests::naming;
        use crate::depart::Class;
        use crate::store::Change;
        let (early, asked) = (NOW + 20 * MS, NOW + 320 * MS);
        let step = 10 * MS;
        for (what, built, cut, wait, leads_again) in [
            ("not ready", true, &[][..], HOLD, false),
            ("silent", true, &[3][..], LAPSE, false),
            ("not built", false, &[], 0, false),
            ("not ready, led again", true, &[], HOLD, true),
        ] {
            let mut cs = three_hashes([7; 32]);
            cs[1].set_identity([2; 32], Default::default(), [7; 32]);
            for c in &mut cs {
                c.follow(Change::Committed(&naming(&[2], 2, NOW, 1)), NOW - 100 * MS);
            }
            cs[0].set_built(false, false);
            cs[2].set_built(built, false);
            cs[2].set_ready(false);
            let mut l = leader();
            let mut granted = None;
            for now in (NOW + 12 * MS..asked + 2 * HOLD).step_by(crate::contact::PERIOD as usize) {
                let cut = if now > asked { cut } else { &[] };
                let asks = now <= early || now + step > asked;
                cs[1].depart(asks.then_some(Class::Eviction), false);
                crate::contact::departures::exchange(&mut cs, now, cut);
                let leads = built && (now <= early || !leads_again) || now >= asked;
                let term = 1 + u64::from(leads_again && now >= asked);
                if (now - NOW).is_multiple_of(step)
                    && leads
                    && !l.depart(&Harness, &mut cs[0], &[], term, now).is_empty()
                {
                    granted = now.checked_sub(asked);
                    break;
                }
            }
            let granted = granted.expect(what);
            assert!((wait..=wait + step).contains(&granted), "{what}: {granted}");
        }
    }

    // A new leader finds engine 2, the last of the key the log names, withdrawn
    // and asking to depart, and engine 3, the only one that could follow, not
    // ready. It names 2 again, which stays in flight past HOLD, and 3 turns
    // ready meanwhile. The departure waits past HOLD for the naming of 3's
    // key: before it, the output would have no engine until 3 is named.
    #[test]
    fn a_departure_waits_past_the_hold_for_a_ready_engine_not_named_yet() {
        use crate::contact::tests::naming;
        use crate::depart::Class;
        use crate::store::Change;
        let mut cs = three_hashes([7; 32]);
        cs[1].set_identity([2; 32], Default::default(), [7; 32]);
        for c in &mut cs {
            c.follow(Change::Committed(&naming(&[2], 2, NOW, 1)), NOW - 100 * MS);
        }
        cs[0].set_built(false, false);
        cs[2].set_ready(false);
        cs[1].withdraw(NOW);
        cs[1].depart(Some(Class::Eviction), false);
        let mut l = leader();
        let mut namings = vec![];
        let led = NOW + 20 * MS;
        for now in (NOW + 12 * MS..led + 2 * HOLD).step_by(crate::contact::PERIOD as usize) {
            cs[2].set_ready(now >= led + HOLD / 2);
            for c in &mut cs {
                c.set_processed(Some(now), None);
            }
            crate::contact::departures::exchange(&mut cs, now, &[]);
            // The runtime's leader takes a turn every 100 ms.
            if now < led || !(now - led).is_multiple_of(100 * MS) {
                continue;
            }
            if let Some(entry) = l.name(&Harness, &mut cs[0], &[], None, now) {
                let Body::Baseline {
                    order,
                    key,
                    apply_ns,
                    ..
                } = entry.body
                else {
                    panic!("{entry:?}");
                };
                namings.push((now - led, key[0]));
                let logged = naming(&order, key[0], apply_ns, 1 + namings.len() as u64);
                for c in &mut cs {
                    c.follow(Change::Stored(&logged), now);
                    c.follow(Change::Committed(&logged), now);
                }
                cs[1].resume();
            }
            if !l.depart(&Harness, &mut cs[0], &[], 1, now).is_empty() {
                let keys: Vec<_> = namings.iter().map(|n| n.1).collect();
                let at = now - led;
                assert_eq!(keys, [2, 1], "departs after {at} ns, named {namings:?}");
                assert!(at > HOLD, "within the hold: {at}");
                return;
            }
        }
        panic!("never departed, named {namings:?}");
    }

    // Engine 2 alone computes under the key the log names last, and departs:
    // its departure waits until the log holds a naming of the others' key,
    // and then applies where the outputs switch to it. A new leader, which
    // stamped nothing itself, finds both in its log.
    #[test]
    fn the_last_engine_of_a_key_departs_once_the_log_names_another() {
        use crate::contact::tests::naming;
        use crate::depart::Class;
        use crate::store::Change;
        let mut cs = three_hashes([7; 32]);
        cs[1].set_identity([2; 32], Default::default(), [7; 32]);
        for c in &mut cs {
            c.set_ready(true);
            c.follow(Change::Committed(&naming(&[2], 2, NOW, 1)), NOW - 100 * MS);
        }
        cs[1].depart(Some(Class::Roll), true);
        let at = NOW + 20 * MS;
        for now in (NOW + 12 * MS..=at).step_by(crate::contact::PERIOD as usize) {
            crate::contact::departures::exchange(&mut cs, now, &[]);
        }
        let audio = [Splice::new(0, Rate::new(50, 1).unwrap(), 960, true)];
        let mut l = leader();
        assert!(l.depart(&Harness, &mut cs[0], &audio, 1, at).is_empty());
        let named = l.name(&Harness, &mut cs[0], &audio, None, at).unwrap();
        let Body::Baseline { key, .. } = named.body else {
            panic!("{named:?}");
        };
        assert_eq!(key, [1; 32]);
        assert!(l.depart(&Harness, &mut cs[0], &audio, 1, at).is_empty());
        let logged = openraft::Entry::<crate::TypeConfig> {
            log_id: openraft::LogId::new(openraft::CommittedLeaderId::new(1, 1), 2),
            payload: openraft::EntryPayload::Normal(named.encode().unwrap()),
        };
        cs[0].follow(Change::Stored(&logged), at);
        let (_, switch) = cs[0].switched(&Harness, &audio).unwrap();
        assert!(switch > named.floor_ns);
        let entries = leader().depart(&Harness, &mut cs[0], &audio, 1, at);
        let [Body::Departure(d)] = entries.iter().map(|e| e.body.clone()).collect::<Vec<_>>()[..]
        else {
            panic!("{entries:?}");
        };
        assert_eq!((d.voter, d.apply_ns), (2, switch));
        for c in &mut cs {
            c.follow(Change::Committed(&logged), at);
        }
        // Past the switch it applies at its floor, as any other.
        let late = switch + 100 * MS;
        for now in (at + 2 * MS..=late).step_by(crate::contact::PERIOD as usize) {
            for c in &mut cs {
                c.set_processed(Some(now), None);
            }
            crate::contact::departures::exchange(&mut cs, now, &[]);
        }
        let entries = leader().depart(&Harness, &mut cs[0], &audio, 1, late);
        assert_eq!(entries.len(), 1);
        let Body::Departure(d) = &entries[0].body else {
            panic!("{entries:?}");
        };
        assert_eq!(d.apply_ns, entries[0].floor_ns);
        assert!(d.apply_ns > late);
    }

    // Engines that read input 0's flow but report it unreadable: the
    // leader enters the flow, with its own definition, and the least
    // history at once, and takes the input down once the vote held, each
    // at the floor it stamps with. What is in force is not entered again.
    #[test]
    fn the_leader_enters_the_engines_input_observations_at_its_floor() {
        use crate::observe::Observed;
        use crate::report::InputRecord;
        let mut cs = three_hashes([7; 32]);
        for (c, history_ns) in cs.iter_mut().zip([40 * MS, 30 * MS, 50 * MS]) {
            c.set_readable(0);
            c.set_inputs(&[InputRecord {
                input: 0,
                history_ns,
                flow: 99,
                route: 0,
            }]);
        }
        let own = |input: u16, digest: u64| (input, digest) == (0, 99);
        let own = |input, digest| own(input, digest).then(|| "def".to_string());
        let mut l = leader();
        let mut observed = Observed::default();
        let mut entered = Vec::new();
        let period = crate::contact::PERIOD as usize;
        for now in (NOW + 12 * MS..=NOW + 200 * MS).step_by(period) {
            crate::contact::departures::exchange(&mut cs, now, &[]);
            for e in l.inputs(
                &Harness,
                &mut cs[0],
                &observed,
                (1, 20 * MS, &[], &|_, _, _| true),
                own,
                |_, _| 0,
                1,
                now,
            ) {
                assert!(e.floor_ns > e.e_ns);
                observed.apply(&e.body);
                entered.push((now, e));
            }
        }
        let [(t0, history), (t1, flow), (t2, down)] = &entered[..] else {
            panic!("{entered:?}");
        };
        assert_eq!(
            history.body,
            Body::InputHistory {
                input: 0,
                history_ns: 30 * MS,
                apply_ns: history.floor_ns
            }
        );
        assert_eq!(
            flow.body,
            Body::InputFlow {
                input: 0,
                digest: 99,
                definition: Some("def".into()),
                apply_ns: flow.floor_ns
            }
        );
        assert_eq!(
            down.body,
            Body::InputLiveness {
                input: 0,
                live: false,
                apply_ns: down.floor_ns
            }
        );
        assert_eq!(t0, t1);
        assert!(t2 - t0 >= 60 * MS, "the hold at 50p is three ticks");
    }

    /// A switch of input 0 among three engines at 50p whose leader observes
    /// the inputs once in 100 ms.
    #[derive(Clone, Copy, Debug)]
    struct Switch {
        /// When in those 100 ms, in ms.
        phase: u64,
        /// How long before the command is stamped the input closes, in ms.
        closed: u64,
        /// The activation's mode.
        mode: &'static str,
        /// The input's new flow is there.
        opens: bool,
        /// Another engine leads right after the stamp.
        moved: bool,
        /// The leader holds the command unresolved.
        held: bool,
        /// w + 2g, in ms.
        ahead: u64,
        /// How long after an apply point an engine reads its new route, in
        /// ms.
        lag: u64,
        /// When, from the stamp, the flow the input leaves gets the digest
        /// 11 and a history of 20 ms, in ms. Before, and on the new route,
        /// they are 10 and 200 ms.
        changes: i64,
        /// An output follows the input, and the lane is built.
        followed: bool,
    }

    const SWITCH: Switch = Switch {
        phase: 0,
        closed: 0,
        mode: "activate_immediate",
        opens: true,
        moved: false,
        held: false,
        ahead: 20,
        lag: 2,
        changes: i64::MAX,
        followed: false,
    };

    /// An input as a tick reads it: up, its flow's digest and its history
    /// in ms.
    type Input = (bool, Option<u64>, Option<u64>);

    /// Runs `s` and returns the apply point and, by engine, the input as
    /// each tick up to 400 ms after the stamp and the lead reads it.
    fn switched(s: Switch) -> (u64, [BTreeMap<u64, Input>; 3]) {
        use crate::report::InputRecord;
        use crate::state::State;
        const P: u64 = crate::contact::PERIOD;
        let ahead = s.ahead * MS;
        let id = |i| openraft::LogId::new(openraft::CommittedLeaderId::new(1, 1), i);
        let name = format!("{IS05}receiver.in");
        let known = vec![(name.clone(), [1; 32])];
        let timing = Timing {
            w: ahead - 12 * MS,
            g: 6 * MS,
            cap: 4 * ahead,
            ..contact().timing(0)
        };
        let mut cs = three_timed([7; 32], timing);
        let mut engines: Vec<Commands> = (cs.iter())
            .map(|_| Commands::new(known.iter().cloned().collect(), [0; 32], Decls::new()))
            .collect();
        let mut log = vec![Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::EnableCommands(known.clone()),
        }];
        let (mut l, mut led, mut applied) = (leader(), 0, 0);
        let (sent, mut at) = (NOW + 300 * MS, u64::MAX);
        let mut up: [BTreeMap<u64, Input>; 3] = Default::default();
        for now in (NOW + 12 * MS..=sent + ahead + 380 * MS).step_by(P as usize) {
            for (i, entry) in log.iter().enumerate().skip(applied) {
                for c in &mut engines {
                    let i = i as u64 + 1;
                    c.apply(id(i), Some(&entry.encode().unwrap())).unwrap();
                }
            }
            applied = log.len();
            let since = (now as i64 - sent as i64) / MS as i64;
            for (c, engine) in cs.iter_mut().zip(&engines) {
                let port = engine.observed().connections.get(&name);
                let active = port.and_then(|p| p.active_at(now - s.lag * MS));
                let route = active.map_or(0, |a| a.0);
                let open = now < sent - s.closed * MS || s.opens && route == at;
                let (flow, history) = match route != at && since >= s.changes {
                    true => (11, 20),
                    false => (10, 200),
                };
                c.set_inputs(&[InputRecord {
                    input: 0,
                    history_ns: history * MS,
                    flow,
                    route,
                }]);
                c.set_readable(open.into());
                c.set_processed(Some(now / (20 * MS) * (20 * MS)), None);
            }
            crate::contact::departures::exchange(&mut cs, now, &[]);
            // The reducer takes a tick's commands w + 2g before it, and
            // records them once it reduced them.
            for (i, (c, up)) in engines.iter_mut().zip(&mut up).enumerate() {
                if now % (20 * MS) == 0 {
                    c.take(now + ahead, |_| s.held && i == led);
                } else if now % (20 * MS) == 2 * P {
                    c.record(vec![].into());
                    let tick = now - 2 * P + ahead;
                    let o = c.observed();
                    let flow = o.flow_at(0, tick).map(|f| f.digest);
                    let history = o.history_at(0, tick).map(|h| h / MS);
                    up.insert(tick, (o.live_at(0, tick), flow, history));
                }
            }
            let mut entries = Vec::new();
            if now == sent {
                let mut e = envelope(2, None, now, 0);
                let args =
                    serde_json::json!({"params": {}, "activation": {"mode": s.mode}, "input": 0});
                (e.name, e.args) = (name.clone(), args.to_string().into());
                if s.mode == "activate_scheduled_absolute" {
                    e.requested = When::Absolute(now + 60 * S);
                }
                l.receive(e).unwrap();
                let admission = engines[led].admission();
                let turn = l.turn(&Harness, &mut cs[led], admission, &[&known], 1, 2, now);
                let [
                    Entry {
                        body: Body::Commands(c),
                        ..
                    },
                ] = &turn.entries[..]
                else {
                    panic!("{:?}", turn.refused);
                };
                at = c[0].1.apply_at;
                entries = turn.entries;
            } else if s.moved && now == sent + 2 * P {
                (l, led) = (leader(), 1);
                l.resume(&engines[led]);
            }
            if now % (100 * MS) == s.phase * MS {
                let commands = &engines[led];
                let mut observed = commands.observed().clone();
                let followed: &[u16] = if s.followed { &[0] } else { &[] };
                if s.followed {
                    let flow = crate::observe::Flow {
                        digest: 10,
                        definition: Some("{}".into()),
                    };
                    observed.built = Some(crate::observe::Built {
                        at: 1,
                        flows: vec![flow],
                    });
                }
                let turn = l.inputs(
                    &Harness,
                    &mut cs[led],
                    &observed,
                    (1, 20 * MS, followed, &|_, _, _| true),
                    |_, d| s.followed.then(|| format!("{{\"id\":\"{d}\"}}")),
                    |_, at| commands.route(&name, at),
                    1 + led as u64,
                    now,
                );
                // Once the switch is in the log, the flow it leaves is not
                // entered for the route after it.
                for e in turn.iter().filter(|_| now > sent) {
                    if let Body::InputFlow {
                        digest: 11,
                        apply_ns,
                        ..
                    } = e.body
                    {
                        assert!(apply_ns < at, "{apply_ns} past {at}: {s:?}");
                    }
                }
                entries.extend(turn);
            }
            log.extend(entries);
        }
        (at, up)
    }

    // An input whose flow ended is switched to one that is there: what the
    // engines reported of the old flow never takes it down on the new
    // route, whenever the leader's turns fall, however far ahead of the
    // clock it stamps and whichever engine leads, and every engine holds
    // the same state.
    #[test]
    fn an_input_closed_as_it_is_switched_is_up_on_its_new_route() {
        let mut down = Vec::new();
        for (phase, closed) in (0..25).flat_map(|p| (0..=12).map(move |c| (4 * p, 20 * c))) {
            for (moved, ahead) in [(false, 20), (true, 20), (false, 200)] {
                let s = Switch {
                    phase,
                    closed,
                    moved,
                    ahead,
                    ..SWITCH
                };
                let (at, up) = switched(s);
                if up[0].range(at..).any(|(_, i)| !i.0) {
                    down.push((phase, closed, moved, ahead));
                }
                assert!(up[1] == up[0] && up[2] == up[0], "{up:?}");
            }
        }
        assert!(down.is_empty(), "{} down: {down:?}", down.len());
    }

    // A switch holds back no more than that: an input closed on its new
    // route goes down after the hold, also while the leader holds the
    // switch unresolved, and one whose switch is a minute ahead goes down
    // on the route it has.
    #[test]
    fn a_closed_input_goes_down_beside_its_switch() {
        for phase in (0..100).step_by(10) {
            let s = Switch {
                phase,
                opens: false,
                ..SWITCH
            };
            for held in [false, true] {
                let (at, up) = switched(Switch { held, ..s });
                assert!(!up[1][&(at + 280 * MS)].0, "{phase} {held}");
            }
            let mode = "activate_scheduled_absolute";
            let (at, up) = switched(Switch { mode, ..s });
            assert!(at > NOW + 60 * S);
            assert!(!up[0][&(NOW + 700 * MS)].0, "{phase}");
        }
    }

    // The flow an input leaves changes its format and its history shortly
    // before the switch, to a flow of the format and history it had: what
    // the engines read under the old route is not entered for the new one,
    // however late they read the new one.
    #[test]
    fn a_flow_that_changes_as_it_is_left_is_not_entered_for_the_next() {
        // By lag: the switches, and those with a wrong flow or history.
        let mut seen = BTreeMap::<u64, [u32; 3]>::new();
        for (phase, changes) in (0..13).flat_map(|p| (-15..=4).map(move |c| (8 * p, 20 * c))) {
            for lag in [2, 15, 40] {
                let s = Switch {
                    phase,
                    changes,
                    lag,
                    ..SWITCH
                };
                let (at, up) = switched(s);
                assert!(up[1] == up[0] && up[2] == up[0], "{up:?}");
                // Entered before the switch, the change is the state of the
                // old route.
                if up[0][&(at - 20 * MS)] != (true, Some(10), Some(200)) {
                    continue;
                }
                let wrong = |f: fn(&Input) -> bool| u32::from(up[0].range(at..).any(|(_, i)| f(i)));
                let [cases, flows, histories] = seen.entry(lag).or_default();
                *cases += 1;
                *flows += wrong(|i| i.1 != Some(10));
                *histories += wrong(|i| i.2 != Some(200));
            }
        }
        assert!(
            seen.len() == 3 && seen.values().all(|n| n[0] > 40 && n[1..] == [0, 0]),
            "{seen:?}"
        );
    }

    // The flow of an input an output follows applies a build past the floor,
    // so a switch can fall between the two. `switched` asserts that no turn
    // after the switch enters the old flow there. The new flow's format is in
    // force soon after, also where the old one's was entered before.
    #[test]
    fn a_followed_flow_is_not_entered_past_the_switch_that_leaves_it() {
        for (phase, changes) in (0..13).flat_map(|p| (-15..=4).map(move |c| (8 * p, 20 * c))) {
            for lag in [2, 15, 40] {
                let s = Switch {
                    phase,
                    changes,
                    lag,
                    followed: true,
                    ..SWITCH
                };
                let (at, up) = switched(s);
                assert_eq!(up[0][&(at + 280 * MS)].1, Some(10), "{s:?}");
            }
        }
    }

    // A switch holds back no more than that: a change is entered on the
    // route it is read under, with a switch a minute ahead as well, and the
    // new flow's format and history soon after the switch.
    #[test]
    fn a_flow_is_entered_on_the_route_it_is_read_under() {
        for phase in (0..100).step_by(4) {
            let s = Switch {
                phase,
                changes: -250,
                lag: 15,
                ..SWITCH
            };
            let (at, up) = switched(s);
            assert_eq!(up[0][&(at - 20 * MS)], (true, Some(11), Some(20)));
            assert_eq!(up[0][&(at + 160 * MS)], (true, Some(10), Some(200)));
            let mode = "activate_scheduled_absolute";
            let (_, up) = switched(Switch { mode, ..s });
            assert_eq!(up[0][&(NOW + 300 * MS)], (true, Some(11), Some(20)));
        }
    }

    // A followed input's flow builds the lane where it applies: the leader
    // enters it only with its definition, once an entry of its term
    // committed, so that every replica builds by then, and once. While the
    // lane is building it applies after the building flow's latest stamp,
    // committed or this leader's own: with no build recorded or one ahead
    // of the floor W_arm past the floor, and after a restamp by its lead.
    // It applies on a tick after the build's apply point however far ahead
    // that lies, after a later flow of the building input, which the
    // decision can make the building flow, and after a followed flow this
    // leader stamped and has not seen committed, so that no flow later in
    // the log is in force at the start tick an earlier one sets.
    #[test]
    fn a_followed_inputs_flow_is_entered_after_the_building_flow() {
        use openraft::{CommittedLeaderId, LogId};

        use crate::observe::Observed;
        use crate::report::InputRecord;

        // Stamped at NOW, the building flow applies W_arm on, or after two
        // restamps 4 W_arm on.
        let (armed, restamped_to) = (NOW + W_ARM_NS, NOW + 4 * W_ARM_NS);
        let (ahead, stamped) = (NOW + 2 * W_ARM_NS, NOW + 3 * W_ARM_NS);
        // The building flow's apply point and restamps, the count this
        // leader restamped it to, where it stamped a followed flow, where
        // a later flow of the building input applies, and where the new
        // flow applies at the earliest past its floor, or absolutely.
        let cases = [
            (None, None, None, None, W_ARM_NS, 0),
            (Some((armed, 0)), None, None, None, W_ARM_NS, armed + 1),
            (
                Some((restamped_to, 2)),
                None,
                None,
                None,
                0,
                restamped_to + 1,
            ),
            (Some((armed, 0)), Some(2), None, None, 4 * W_ARM_NS, 0),
            (Some((ahead, 0)), None, None, None, W_ARM_NS, ahead + 1),
            (
                Some((armed, 0)),
                None,
                Some(stamped),
                None,
                W_ARM_NS,
                stamped + 1,
            ),
            (
                Some((armed, 0)),
                None,
                None,
                Some(stamped),
                W_ARM_NS,
                stamped + 1,
            ),
        ];
        for (built, mine, followed_at, later, past_floor, at_least) in cases {
            let mut cs = three_hashes([7; 32]);
            for c in cs.iter_mut() {
                c.set_processed(None, Some(30 * MS));
                c.set_inputs(&[InputRecord {
                    input: 0,
                    history_ns: 40 * MS,
                    flow: 99,
                    route: 0,
                }]);
            }
            let mut l = leader();
            let mut observed = Observed::default();
            if let Some((at, restamps)) = built {
                let before = if restamps > 0 { NOW } else { at };
                observed.apply(&Body::InputFlow {
                    input: 0,
                    digest: 1,
                    definition: Some("1".into()),
                    apply_ns: before,
                });
                observed.entered(1, 0, before, 1);
                observed.record_build(&[0]);
                if restamps > 0 {
                    let restamp = Verdict::Restamp {
                        apply_ns: at,
                        count: restamps,
                    };
                    assert!(observed.decide_flow(1, 2, Some(&restamp), &[0]));
                }
                assert_eq!(observed.built.as_ref().unwrap().at, at);
                l.enter(1);
                l.restamped = mine.map(|count| (0, at, 1, count));
                l.followed_at = followed_at;
                if let Some(later) = later {
                    observed.apply(&Body::InputFlow {
                        input: 0,
                        digest: 2,
                        definition: Some("2".into()),
                        apply_ns: later,
                    });
                }
            }
            let mut entered = Vec::new();
            let period = crate::contact::PERIOD as usize;
            for now in (NOW + 12 * MS..=NOW + 200 * MS).step_by(period) {
                // This term's first entry commits after the flow is read.
                if now == NOW + 150 * MS {
                    cs[0].note_commit(LogId::new(CommittedLeaderId::new(1, 1), 1));
                }
                crate::contact::departures::exchange(&mut cs, now, &[]);
                // Until 100 ms on, this replica reads another flow.
                let own = |_, _| (now >= NOW + 100 * MS).then(|| "def".to_string());
                for e in l.inputs(
                    &Harness,
                    &mut cs[0],
                    &observed,
                    (1, 20 * MS, &[0], &|_, _, _| true),
                    own,
                    |_, _| 0,
                    1,
                    now,
                ) {
                    if let Body::InputFlow { digest: 99, .. } = e.body {
                        observed.apply(&e.body);
                        entered.push((now, e));
                    }
                }
            }
            let [(at, flow)] = &entered[..] else {
                panic!("{built:?} {mine:?}: {entered:?}");
            };
            assert!(*at >= NOW + 150 * MS, "{at}");
            let Body::InputFlow {
                definition,
                apply_ns,
                ..
            } = &flow.body
            else {
                unreachable!()
            };
            assert_eq!(definition.as_deref(), Some("def"));
            assert!(
                *apply_ns >= flow.floor_ns + past_floor.max(30 * MS),
                "{apply_ns}"
            );
            assert!(*apply_ns >= at_least, "{apply_ns}");
        }
    }

    // Once the lane is built, a followed input's flow is stamped warm, a
    // build lead after its floor, with no term's commit awaited. The same
    // flow with another timing in its tags is entered once more.
    #[test]
    fn a_followed_inputs_flow_is_entered_warm_once_built() {
        use crate::observe::Observed;
        use crate::report::InputRecord;
        let mut cs = three_hashes([7; 32]);
        for c in cs.iter_mut() {
            c.set_processed(Some(NOW), Some(30 * MS));
            c.set_inputs(&[InputRecord {
                input: 0,
                history_ns: 40 * MS,
                flow: 99,
                route: 0,
            }]);
        }
        let mut l = leader();
        let mut observed = Observed::default();
        observed.apply(&Body::InputFlow {
            input: 0,
            digest: 1,
            definition: Some("1".into()),
            apply_ns: NOW,
        });
        observed.record_build(&[0]);
        let mut entered = Vec::new();
        let period = crate::contact::PERIOD as usize;
        for now in (NOW + 12 * MS..=NOW + 200 * MS).step_by(period) {
            crate::contact::departures::exchange(&mut cs, now, &[]);
            let retagged = now >= NOW + 150 * MS;
            let own = |_, _| Some(format!(r#"{{"tags": {retagged}}}"#));
            for e in l.inputs(
                &Harness,
                &mut cs[0],
                &observed,
                (1, 20 * MS, &[0], &|_, _, _| true),
                own,
                |_, _| 0,
                1,
                now,
            ) {
                if let Body::InputFlow { digest: 99, .. } = e.body {
                    observed.apply(&e.body);
                    entered.push(e);
                }
            }
        }
        assert_eq!(entered.len(), 2, "{entered:?}");
        for flow in entered {
            let Body::InputFlow { apply_ns, .. } = flow.body else {
                unreachable!()
            };
            let floor = flow.floor_ns;
            assert!(
                (floor + 30 * MS..floor + W_ARM_NS).contains(&apply_ns),
                "{apply_ns}"
            );
        }
    }

    #[test]
    fn an_envelope_too_large_for_an_entry_is_refused_on_receipt() {
        let mut l = leader();
        let large = envelope(1, None, NOW, crate::entry::MAX_ENVELOPE);
        assert_eq!(l.receive(large), Err(Refused::TooLarge));
    }
}
