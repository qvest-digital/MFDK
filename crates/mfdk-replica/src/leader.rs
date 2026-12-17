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

use std::collections::VecDeque;

use mfdk_time::IndexMath;

use crate::admission::{Admission, to_enable, too_old};
use crate::contact::Contact;
use crate::entry::{Batch, Body, CommandDigest, CommandId, Entry, Envelope};
use crate::stamp::Lead;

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
}

impl Leader {
    pub fn new(lead: Lead) -> Leader {
        Leader {
            lead,
            queue: VecDeque::new(),
            term: 0,
            build: 0,
        }
    }

    /// Queues a command this replica received, or one forwarded to it.
    pub fn receive(&mut self, envelope: Envelope) {
        self.queue.push_back(envelope);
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
            if !admission.has_room(e, &(stamp.apply_at, index, position), &envelope) {
                turn.refused.push((envelope.id, Refused::ScheduleFull));
                continue;
            }
            if let Err(full) = batch.push(envelope, stamp) {
                turn.entries.push(batch.finish());
                index += 1;
                batch = Batch::new(e, floor);
                let (envelope, stamp) = *full;
                if batch.push(envelope, stamp).is_err() {
                    unreachable!("one envelope fits an entry");
                }
                position = 0;
            }
            position += 1;
        }
        if !batch.is_empty() {
            turn.entries.push(batch.finish());
        }
        turn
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

    #[test]
    fn without_an_estimate_the_queue_waits() {
        let mut l = leader();
        let mut c = contact();
        c.set_processed(None, None);
        l.receive(envelope(1, None, NOW, 0));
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
        l.receive(envelope(1, None, NOW, 0));
        let all = cut();
        let turn = l.turn(&Harness, &mut c, &a, &[&all, CUT], 1, 5, NOW);
        assert!(turn.entries.is_empty());
        assert_eq!(turn.refused, [(CommandId([1; 16]), Refused::NotEnabled)]);
        l.receive(envelope(2, None, NOW, 0));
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
        l.receive(envelope(1, Some("k"), NOW - RETENTION, 0));
        l.receive(envelope(2, None, NOW - RETENTION, 0));
        let turn = l.turn(&Harness, &mut c, &Admission::default(), &[&all], 1, 5, NOW);
        let refused = [(CommandId([1; 16]), Refused::IdempotencyExpired)];
        assert_eq!(turn.refused, refused);
        assert_eq!(turn.entries.len(), 2);
    }

    #[test]
    fn commands_beyond_one_entry_go_into_the_next() {
        let mut l = leader();
        let mut c = contact();
        let all = cut();
        for id in 0..3 {
            l.receive(envelope(id, None, NOW, MAX_ENTRY / 3));
        }
        let turn = l.turn(&Harness, &mut c, &Admission::default(), &[&all], 1, 5, NOW);
        let sizes: Vec<_> = turn.entries[1..]
            .iter()
            .map(|e| match &e.body {
                Body::Commands(c) => c.len(),
                Body::EnableCommands(_) => 0,
            })
            .collect();
        assert_eq!(sizes, [2, 1]);
    }
}
