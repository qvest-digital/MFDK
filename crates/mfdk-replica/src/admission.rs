//! The admission layer: what every replica decides about a committed entry
//! at its commit, in log order.
//!
//! The decisions read only the log, so every replica takes the same ones:
//! the highest stamping floor P recorded, the dedup table, the enabled
//! command digests and the scheduled commands. Nothing here reads a clock
//! or an apply deadline.
//!
//! ```text
//! committed entry -> raise P -> retire dedup records -> per command:
//!     digest enabled?  no -> internal error (the receiving replica checked)
//!     key seen?        same payload -> duplicate, other payload -> refused
//!     ahead of P?      scheduled set full -> refused, else scheduled
//!     admitted
//! ```

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::Error;
use crate::entry::{Body, CommandDigest, CommandId, Entry};

/// How long, in stamping-floor time, a dedup record is kept.
pub const RETENTION: u64 = 15 * 60 * 1_000_000_000;

/// The most dedup records kept; past it the oldest go first.
pub const KEYS: usize = 100_000;

/// The most commands scheduled ahead of the stamping floor.
pub const SCHEDULED: usize = 4096;

/// How much younger than [`RETENTION`] a keyed command's receipt must be
/// when the leader orders it: the time an envelope may take from its
/// receipt to its commit.
pub const AGE_GUARD: u64 = 60 * 1_000_000_000;

/// What admission did with one command of a committed entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admitted {
    /// It takes effect at its apply point.
    Yes,
    /// A resend of the command recorded as this id, which stands for it.
    Duplicate(CommandId),
    /// Refused with this code: `idempotency_mismatch` or `schedule_full`.
    Refused(&'static str),
}

type Key = (String, String, String);

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct Record {
    id: CommandId,
    payload: [u8; 32],
    floor: u64,
    seq: u64,
}

/// The admission layer's state. It is part of every snapshot.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Admission {
    floor: u64,
    records: BTreeMap<Key, Record>,
    /// The records' keys, oldest first.
    order: BTreeMap<u64, Key>,
    seq: u64,
    enabled: BTreeMap<String, CommandDigest>,
    /// (apply point, log index, position) of each command admitted ahead
    /// of the highest floor.
    scheduled: BTreeSet<(u64, u64, u32)>,
}

impl Admission {
    /// The highest stamping floor P any committed entry recorded.
    pub fn floor(&self) -> u64 {
        self.floor
    }

    /// The command digests client requests are admitted under. A digest
    /// never leaves the set.
    pub fn enabled(&self) -> &BTreeMap<String, CommandDigest> {
        &self.enabled
    }

    /// Whether a request for `name` under `digest` is admitted; the
    /// receiving replica answers 409 `command_unavailable` otherwise.
    pub fn is_enabled(&self, name: &str, digest: &CommandDigest) -> bool {
        self.enabled.get(name) == Some(digest)
    }

    /// The commands scheduled ahead of the highest floor, in apply-point
    /// order, as (apply point, log index, position in entry).
    pub fn scheduled(&self) -> impl Iterator<Item = &(u64, u64, u32)> {
        self.scheduled.iter()
    }

    /// The first enabled digest `known`, the digests of this build, lacks:
    /// a build that lacks one cannot apply the log and exits 78.
    pub fn lacking(
        &self,
        known: &BTreeMap<String, CommandDigest>,
    ) -> Option<(String, CommandDigest)> {
        lacking(self.enabled.iter(), known)
    }

    /// Admits the entry at log index `index`, committed, and returns what
    /// became of each of its commands. A command under a digest that is not
    /// enabled, or an enable that changes an enabled digest, is an internal
    /// error: the receiving replica and the leader refuse both before they
    /// reach the log.
    pub fn admit(
        &mut self,
        index: u64,
        entry: &Entry,
    ) -> Result<Vec<(CommandId, Admitted)>, Error> {
        self.floor = self.floor.max(entry.floor_ns);
        self.retire();
        let floor = self.floor;
        self.scheduled = self.scheduled.split_off(&(floor.saturating_add(1), 0, 0));

        let commands = match &entry.body {
            Body::EnableCommands(digests) => {
                for (name, digest) in digests {
                    match self.enabled.get(name) {
                        Some(d) if d != digest => {
                            return Err(Error::Admission(format!(
                                "an enable changes the digest of {name}"
                            )));
                        }
                        _ => self.enabled.insert(name.clone(), *digest),
                    };
                }
                return Ok(Vec::new());
            }
            Body::Commands(commands) => commands,
        };

        let mut out = Vec::with_capacity(commands.len());
        for (position, (envelope, stamp)) in commands.iter().enumerate() {
            if !self.is_enabled(&envelope.name, &envelope.digest) {
                return Err(Error::Admission(format!(
                    "{} reached the log under a digest that is not enabled",
                    envelope.name
                )));
            }
            let key = envelope
                .idem
                .as_ref()
                .map(|i| ((i.iss.clone(), i.sub.clone(), i.key.clone()), i.payload));
            if let Some((key, payload)) = &key
                && let Some(r) = self.records.get(key)
            {
                let seen = if r.payload == *payload {
                    Admitted::Duplicate(r.id)
                } else {
                    Admitted::Refused("idempotency_mismatch")
                };
                out.push((envelope.id, seen));
                continue;
            }
            if stamp.apply_at > floor {
                if self.scheduled.len() >= SCHEDULED {
                    out.push((envelope.id, Admitted::Refused("schedule_full")));
                    continue;
                }
                self.scheduled
                    .insert((stamp.apply_at, index, position as u32));
            }
            if let Some((key, payload)) = key {
                self.record(key, envelope.id, payload);
            }
            out.push((envelope.id, Admitted::Yes));
        }
        Ok(out)
    }

    fn record(&mut self, key: Key, id: CommandId, payload: [u8; 32]) {
        self.seq += 1;
        let record = Record {
            id,
            payload,
            floor: self.floor,
            seq: self.seq,
        };
        self.order.insert(self.seq, key.clone());
        self.records.insert(key, record);
        self.retire();
    }

    /// Drops the records whose entry's floor lies more than
    /// [`RETENTION`] below the highest, and the oldest past [`KEYS`].
    fn retire(&mut self) {
        let limit = self.floor.saturating_sub(RETENTION);
        while let Some(entry) = self.order.first_entry() {
            let old = self.records[entry.get()].floor < limit;
            if !old && self.records.len() <= KEYS {
                return;
            }
            let key = entry.remove();
            self.records.remove(&key);
        }
    }
}

fn lacking<'a>(
    digests: impl IntoIterator<Item = (&'a String, &'a CommandDigest)>,
    known: &BTreeMap<String, CommandDigest>,
) -> Option<(String, CommandDigest)> {
    digests
        .into_iter()
        .find(|(name, digest)| known.get(*name) != Some(*digest))
        .map(|(name, digest)| (name.clone(), *digest))
}

/// The first digest a committed or stored entry enables or uses that the
/// build lacks. Such an entry is refused before it is stored, and a store
/// holding one is refused at start: no command under a digest the build
/// does not know reaches the reducer.
pub fn entry_lacking(
    entry: &Entry,
    known: &BTreeMap<String, CommandDigest>,
) -> Option<(String, CommandDigest)> {
    match &entry.body {
        Body::EnableCommands(digests) => lacking(digests.iter().map(|(n, d)| (n, d)), known),
        Body::Commands(commands) => {
            lacking(commands.iter().map(|(e, _)| (&e.name, &e.digest)), known)
        }
    }
}

/// Whether the leader refuses a keyed command as `idempotency_expired`:
/// received longer ago than the retention less [`AGE_GUARD`] before E,
/// its record could be retired before it commits.
pub fn too_old(received: u64, estimate: u64) -> bool {
    received.saturating_add(RETENTION - AGE_GUARD) < estimate
}

/// The digests to enable next: each digest every one of `announced`, the
/// `Hello` digests of each engine voter and learner of the current
/// configuration, holds and the set has not enabled. The witness
/// announces none and is not one of them. With nobody announcing, nothing
/// is enabled.
pub fn to_enable<'a>(
    enabled: &BTreeMap<String, CommandDigest>,
    mut announced: impl Iterator<Item = &'a [(String, CommandDigest)]>,
) -> Vec<(String, CommandDigest)> {
    let Some(first) = announced.next() else {
        return Vec::new();
    };
    let mut common: BTreeSet<&(String, CommandDigest)> = first.iter().collect();
    for digests in announced {
        common.retain(|d| digests.contains(d));
    }
    common
        .into_iter()
        .filter(|(name, _)| !enabled.contains_key(name))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::{Envelope, Idem, Late, Principal, Receipt, Stamp, When};

    const S: u64 = 1_000_000_000;

    fn envelope(id: u8, key: Option<&str>, payload: u8) -> Envelope {
        Envelope {
            id: CommandId([id; 16]),
            idem: key.map(|k| Idem {
                iss: "iss".into(),
                sub: "sub".into(),
                key: k.into(),
                payload: [payload; 32],
            }),
            principal: Principal::default(),
            name: "cut".into(),
            digest: [1; 32],
            args: vec![],
            requested: When::Immediate,
            late: Late::Earliest,
            expires: None,
            received: Receipt { replica: 1, tai: 0 },
        }
    }

    fn stamp(apply_at: u64) -> Stamp {
        Stamp {
            apply_at,
            floor: 0,
            lead: 0,
            late_by: 0,
            term: 1,
        }
    }

    fn commands(floor: u64, cs: Vec<(Envelope, u64)>) -> Entry {
        Entry {
            e_ns: floor,
            floor_ns: floor,
            body: Body::Commands(cs.into_iter().map(|(e, a)| (e, stamp(a))).collect()),
        }
    }

    fn enabled() -> Admission {
        let mut a = Admission::default();
        let enable = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::EnableCommands(vec![("cut".into(), [1; 32])]),
        };
        a.admit(1, &enable).unwrap();
        a
    }

    #[test]
    fn a_resend_under_one_key_is_admitted_once() {
        let mut a = enabled();
        let first = commands(10 * S, vec![(envelope(1, Some("k"), 7), 11 * S)]);
        assert_eq!(
            a.admit(2, &first).unwrap(),
            [(CommandId([1; 16]), Admitted::Yes)]
        );
        let resend = commands(12 * S, vec![(envelope(2, Some("k"), 7), 13 * S)]);
        assert_eq!(
            a.admit(3, &resend).unwrap(),
            [(CommandId([2; 16]), Admitted::Duplicate(CommandId([1; 16])))]
        );
        let other = commands(12 * S, vec![(envelope(3, Some("k"), 8), 13 * S)]);
        assert_eq!(
            a.admit(4, &other).unwrap(),
            [(
                CommandId([3; 16]),
                Admitted::Refused("idempotency_mismatch")
            )]
        );
        // Without a key nothing is deduplicated.
        let unkeyed = commands(12 * S, vec![(envelope(4, None, 7), 13 * S)]);
        assert_eq!(a.admit(5, &unkeyed).unwrap()[0].1, Admitted::Yes);
    }

    // Retention counts in stamping-floor time, not in apply points: an
    // entry scheduled far ahead retires nothing, and the record of an
    // entry stamped 15 min below the highest floor is gone.
    #[test]
    fn retention_counts_in_the_stamping_floor_not_in_apply_points() {
        let mut a = enabled();
        a.admit(2, &commands(S, vec![(envelope(1, Some("k"), 7), 2 * S)]))
            .unwrap();
        let far = commands(2 * S, vec![(envelope(2, None, 0), 2 * S + 2 * RETENTION)]);
        a.admit(3, &far).unwrap();
        let resend = commands(3 * S, vec![(envelope(3, Some("k"), 7), 4 * S)]);
        assert!(matches!(
            a.admit(4, &resend).unwrap()[0].1,
            Admitted::Duplicate(_)
        ));
        let later = S + RETENTION + 1;
        let again = commands(later, vec![(envelope(4, Some("k"), 7), later + S)]);
        assert_eq!(a.admit(5, &again).unwrap()[0].1, Admitted::Yes);
    }

    #[test]
    fn past_the_key_cap_the_oldest_record_goes_first() {
        let mut a = enabled();
        for i in 0..=KEYS {
            let key = format!("k{i}");
            a.admit(
                2 + i as u64,
                &commands(S, vec![(envelope(1, Some(&key), 0), S)]),
            )
            .unwrap();
        }
        assert_eq!(a.records.len(), KEYS);
        let oldest = commands(S, vec![(envelope(9, Some("k0"), 0), S)]);
        assert_eq!(a.admit(0, &oldest).unwrap()[0].1, Admitted::Yes);
        let kept = commands(S, vec![(envelope(9, Some("k2"), 0), S)]);
        assert!(matches!(
            a.admit(0, &kept).unwrap()[0].1,
            Admitted::Duplicate(_)
        ));
    }

    #[test]
    fn the_scheduled_set_holds_4096_ahead_of_the_floor() {
        let mut a = enabled();
        let ahead: Vec<_> = (0..SCHEDULED as u64)
            .map(|i| (envelope(1, None, 0), 100 * S + i))
            .collect();
        a.admit(2, &commands(S, ahead)).unwrap();
        let one_more = commands(
            S,
            vec![(envelope(2, None, 0), 50 * S), (envelope(3, None, 0), S)],
        );
        // One more ahead is refused; one at the floor is not scheduled.
        assert_eq!(
            a.admit(3, &one_more).unwrap(),
            [
                (CommandId([2; 16]), Admitted::Refused("schedule_full")),
                (CommandId([3; 16]), Admitted::Yes)
            ]
        );
        // Once the floor passes some of them, room comes back.
        let later = commands(100 * S + 9, vec![(envelope(4, None, 0), 200 * S)]);
        assert_eq!(a.admit(4, &later).unwrap()[0].1, Admitted::Yes);
        assert_eq!(a.scheduled().count(), SCHEDULED - 10 + 1);
    }

    #[test]
    fn the_scheduled_set_is_in_apply_point_then_log_order() {
        let mut a = enabled();
        let e = |i| envelope(i, None, 0);
        a.admit(2, &commands(S, vec![(e(1), 9 * S), (e(2), 5 * S)]))
            .unwrap();
        a.admit(3, &commands(S, vec![(e(3), 5 * S)])).unwrap();
        let order: Vec<_> = a.scheduled().copied().collect();
        assert_eq!(order, [(5 * S, 2, 1), (5 * S, 3, 0), (9 * S, 2, 0)]);
    }

    #[test]
    fn a_digest_not_enabled_at_commit_is_an_internal_error() {
        let mut a = Admission::default();
        let err = a
            .admit(1, &commands(S, vec![(envelope(1, None, 0), S)]))
            .unwrap_err();
        assert_eq!(err.exit_code(), 70);
        let mut a = enabled();
        let change = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::EnableCommands(vec![("cut".into(), [2; 32])]),
        };
        assert_eq!(a.admit(2, &change).unwrap_err().exit_code(), 70);
    }

    #[test]
    fn an_enabled_digest_the_build_lacks_is_found() {
        let a = enabled();
        let mut known = BTreeMap::from([("cut".to_string(), [1; 32])]);
        assert_eq!(a.lacking(&known), None);
        known.insert("cut".into(), [2; 32]);
        assert_eq!(a.lacking(&known), Some(("cut".into(), [1; 32])));
        let using = commands(S, vec![(envelope(1, None, 0), S)]);
        assert_eq!(entry_lacking(&using, &known), Some(("cut".into(), [1; 32])));
    }

    #[test]
    fn a_digest_is_enabled_once_every_engine_and_learner_announces_it() {
        let d = |n: &str, b: u8| (n.to_string(), [b; 32]);
        let enabled = BTreeMap::from([d("cut", 1)]);
        // Both halves of a joint configuration: an old engine lacks
        // "fade", every one has "mix".
        let old = [d("cut", 1), d("mix", 3)];
        let new = [d("cut", 1), d("mix", 3), d("fade", 4)];
        let all = [&old[..], &new[..], &new[..], &new[..]];
        assert_eq!(to_enable(&enabled, all.into_iter()), [d("mix", 3)]);
        let rolled = [&new[..], &new[..]];
        assert_eq!(
            to_enable(&enabled, rolled.into_iter()),
            [d("fade", 4), d("mix", 3)]
        );
        // Another digest under an enabled name is never enabled.
        let changed = [d("cut", 9)];
        assert!(to_enable(&enabled, [&changed[..]].into_iter()).is_empty());
        assert!(to_enable(&enabled, std::iter::empty()).is_empty());
    }

    #[test]
    fn a_keyed_command_received_too_long_before_e_is_refused() {
        let e = 2 * RETENTION;
        assert!(!too_old(e - (RETENTION - AGE_GUARD), e));
        assert!(too_old(e - (RETENTION - AGE_GUARD) - 1, e));
    }
}
