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
//!        per command: too_old? enabled? stamp, has_room? -> Batch
//!        -> entries
//! written(index, entry) -> Lead::stamped
//! ```

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use mfdk_time::IndexMath;

use crate::admission::{Admission, to_enable, too_old};
use crate::contact::Contact;
use crate::decide::{Unresolved, verdict};
use crate::entry::{Batch, Body, CommandDigest, CommandId, Entry, Envelope, Verdict, When};
use crate::stamp::Lead;
use crate::timeline::Commands;

/// Why the leader refused a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    queue: VecDeque<Envelope>,
    term: u64,
    build: u64,
    /// Entries this leader decided that some voter still reports
    /// unresolved.
    decided: BTreeSet<u64>,
    /// Units judged, while the baseline still reports them.
    judged: BTreeSet<(u16, u64)>,
}

impl Leader {
    pub fn new(lead: Lead) -> Leader {
        Leader {
            lead,
            queue: VecDeque::new(),
            term: 0,
            build: 0,
            decided: BTreeSet::new(),
            judged: BTreeSet::new(),
        }
    }

    /// Queues a command this replica received, or one forwarded to it,
    /// unless it is larger than an envelope may be.
    pub fn receive(&mut self, envelope: Envelope) -> Result<(), Refused> {
        if crate::entry::size(&envelope) > crate::entry::MAX_ENVELOPE {
            return Err(Refused::TooLarge);
        }
        self.queue.push_back(envelope);
        Ok(())
    }

    /// One turn at `now`, in term `term`, the next entry going to log
    /// index `next_index`. `announced` holds the `Hello` digests of each
    /// engine voter and learner of the configuration. Without an estimate
    /// E the queue waits.
    #[allow(clippy::too_many_arguments)]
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
        if term != self.term {
            self.lead.new_term();
            self.term = term;
        }
        for (from, s) in contact.take_slack() {
            self.lead.record(math, from, s.log_index, s.slack_ns, now);
        }
        self.lead.advance(math, now);
        let mut turn = Turn::default();
        let Some(e) = contact.estimate(now) else {
            return turn;
        };
        let floor = self.lead.floor(math, e, contact.floor().unwrap_or(0));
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
        let mut batch = Batch::new(e, floor);
        let mut index = next_index + turn.entries.len() as u64;
        let mut position = 0;
        while let Some(envelope) = self.queue.pop_front() {
            let enabled = admission.is_enabled(&envelope.name, &envelope.digest)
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
            let stamp = self
                .lead
                .stamp(math, floor, self.build, requested, false, term);
            // The slot it gets: in this entry, or first in the next.
            let next = !batch.is_empty() && !batch.fits(&envelope, &stamp);
            let slot = if next {
                (stamp.apply_at, index + 1, 0)
            } else {
                (stamp.apply_at, index, position)
            };
            if !admission.has_room(e, &slot, &envelope) {
                turn.refused.push((envelope.id, Refused::ScheduleFull));
                continue;
            }
            if next {
                turn.entries
                    .push(std::mem::replace(&mut batch, Batch::new(e, floor)).finish());
                index += 1;
                position = 0;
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

    /// Decides, at `now`, every entry an engine voter in contact reports
    /// unresolved that this leader has not decided yet: one
    /// [`Body::Decide`] entry each, for the caller to append. `log` holds
    /// this leader's log in order, at least from the lowest index decided;
    /// `keys` names the JSON Pointers a command sets.
    ///
    /// A command this leader has taken out applied here, and one some
    /// voter applied stands; so does one applying at or after the point a
    /// restamp would give it. Any other is decided only once every engine
    /// voter in contact that processes has processed past its apply point,
    /// so none can still apply it there, and an entry only once each of its
    /// commands can be. A command later in this log counts against a
    /// restamp whether or not it committed, or admission took it: that
    /// voids more, never reverts a newer command. Nothing is decided before
    /// an entry of this term committed, so a decision an earlier term
    /// appended is applied to `commands` before this leader decides again.
    #[allow(clippy::too_many_arguments)]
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
        let unresolved = contact.unresolved_anywhere(now);
        self.decided.retain(|i| unresolved.contains(i));
        if contact
            .last_committed()
            .is_none_or(|c| c.leader_id.term != term)
        {
            return Vec::new();
        }
        let Some(e) = contact.estimate(now) else {
            return Vec::new();
        };
        let floor = self.lead.floor(math, e, contact.floor().unwrap_or(0));
        contact.raise_floor(floor);
        let build = contact.build_lead(now);
        let restamp_at = self
            .lead
            .stamp(math, floor, build, When::Immediate, true, term)
            .apply_at;
        let mut entries = Vec::new();
        'entries: for &index in unresolved.difference(&self.decided) {
            let mut verdicts = Vec::new();
            for (slot, envelope) in commands.pending_of(index) {
                let position = slot.2 as usize;
                if verdicts.len() <= position {
                    verdicts.resize(position + 1, Verdict::Stands);
                }
                if contact.applied_by_some(index, slot.0, now) || slot.0 >= restamp_at {
                    continue;
                }
                if !contact.processed_past(slot.0, now) {
                    continue 'entries;
                }
                let own = keys(envelope);
                let later = reverted(log, index, slot.0, restamp_at, &keys);
                let c = Unresolved {
                    late: envelope.late,
                    restamps: commands.restamps(slot),
                    applied: false,
                    keys: &own,
                };
                verdicts[position] = verdict(&c, later.iter().map(|k| &k[..]), restamp_at);
            }
            entries.push(Entry {
                e_ns: e,
                floor_ns: floor,
                body: Body::Decide { index, verdicts },
            });
        }
        for entry in &entries {
            if let Body::Decide { index, .. } = entry.body {
                self.decided.insert(index);
            }
        }
        entries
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
            let Some(v) = crate::verify::verdict(&records, baseline) else {
                continue;
            };
            if v.disagreement {
                alarms.push((output, unit));
            }
            if !v.diverged.is_empty() {
                entries.push(Entry {
                    e_ns: contact.estimate(now).unwrap_or(0),
                    floor_ns: contact.floor().unwrap_or(0),
                    body: Body::UnitVerdict {
                        output,
                        unit,
                        diverged: v.diverged,
                    },
                });
            }
        }
        (entries, alarms)
    }

    /// The caller appended `entry` at log index `index`: its commands'
    /// slack counts towards the lead from now on.
    pub fn written(&mut self, math: &impl IndexMath, index: u64, entry: &Entry, now: u64) {
        if let Body::Commands(commands) = &entry.body {
            for (_, stamp) in commands {
                self.lead
                    .stamped(math, index, entry.e_ns, stamp, self.build, now);
            }
        }
    }

    pub fn lead(&self) -> &Lead {
        &self.lead
    }
}

/// The keys of each command later in `log` than index `index` that applies
/// after `a`, at or before `restamp_at`: a restamp of a command at `a` to
/// `restamp_at` would revert it. A command a decision restamped counts at
/// its new point and the decision's log position; one it voided does not.
fn reverted(
    log: &[(u64, Entry)],
    index: u64,
    a: u64,
    restamp_at: u64,
    keys: impl Fn(&Envelope) -> Vec<String>,
) -> Vec<Vec<String>> {
    // Each command by its log position and position in entry.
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
            Body::EnableCommands(_) | Body::Baseline { .. } | Body::UnitVerdict { .. } => {}
        }
    }
    placed
        .range((index + 1, 0)..)
        .filter(|(_, (point, _))| a < *point && *point <= restamp_at)
        .map(|(_, (_, envelope))| keys(envelope))
        .collect()
}

#[cfg(test)]
mod tests {
    use mfdk_time::{Harness, Rate};

    use super::*;
    use crate::admission::RETENTION;
    use crate::contact::Timing;
    use crate::entry::{Idem, Late, MAX_ENTRY, Principal, Receipt, When};
    use crate::report::Role;

    const MS: u64 = 1_000_000;
    const S: u64 = 1_000 * MS;
    const NOW: u64 = 3_600 * S;

    fn leader() -> Leader {
        let rate = Rate::new(50, 1).unwrap();
        Leader::new(Lead::new(&Harness, rate, 30 * MS))
    }

    fn contact() -> Contact {
        let timing = Timing {
            w: 8 * MS,
            g: 6 * MS,
            d: 10 * MS,
            cap: 80 * MS,
        };
        let mut c = Contact::new(1, Role::Engine, timing);
        c.set_processed(Some(NOW), None);
        c
    }

    fn envelope(id: u8, key: Option<&str>, received: u64, args: usize) -> Envelope {
        Envelope {
            id: CommandId([id; 16]),
            idem: key.map(|k| Idem {
                iss: "iss".into(),
                sub: "sub".into(),
                key: k.into(),
                payload: [0; 32],
            }),
            principal: Principal::default(),
            name: "cut".into(),
            digest: [1; 32],
            args: vec![0; args],
            requested: When::Immediate,
            late: Late::Earliest,
            expires: None,
            received: Receipt {
                replica: 1,
                tai: received,
            },
        }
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
        let exchange = |cs: &mut Vec<Contact>, now| {
            let mut sent = Vec::new();
            for c in cs.iter_mut() {
                c.period(now, |to, r| sent.push((to, r.clone())));
            }
            for (to, r) in sent {
                cs[to as usize - 1].fold(&r, now, now);
            }
        };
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
                diverged: vec![3]
            }
        );
        assert!(alarms.is_empty());
        assert_eq!(l.verify(&cs[0], 1, NOW + MS), (vec![], vec![]));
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
        let mut commands = Commands::new(cut().into_iter().collect());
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
        let mut decide =
            |c: &mut Contact| l.decide(&Harness, c, &commands, &log, |_| vec![], 1, NOW);
        assert!(decide(&mut c).is_empty(), "nobody processed past it yet");
        c.set_processed(Some(NOW + 20 * MS), None);
        let decided = decide(&mut c);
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
        assert!(decide(&mut c).is_empty(), "decided once");

        commands
            .apply(id(3), Some(&decision.encode().unwrap()))
            .unwrap();
        let moved: Vec<_> = commands.pending_of(3).map(|(s, _)| *s).collect();
        assert_eq!(moved, [(apply_ns, 3, 0)]);
        assert_eq!(commands.restamps(&moved[0]), 1);
        c.follow(Change::Committed(&raft(3, decision)), NOW + 20 * MS);
        assert!(!c.known().iter().any(|k| k.log_id.index == 2));
        assert!(c.unresolved_anywhere(NOW).is_empty());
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
        let reverted = reverted(&log, 2, a, r, ids);
        assert_eq!(reverted, [vec!["/4".to_string()]]);
    }

    #[test]
    fn an_envelope_too_large_for_an_entry_is_refused_on_receipt() {
        let mut l = leader();
        let large = envelope(1, None, NOW, crate::entry::MAX_ENVELOPE);
        assert_eq!(l.receive(large), Err(Refused::TooLarge));
    }
}
