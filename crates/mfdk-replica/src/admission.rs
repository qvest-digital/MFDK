//! The admission layer: what every replica decides about a committed entry
//! at its commit, in log order.
//!
//! The decisions read only the log, so every replica takes the same ones:
//! the highest stamping floor P and estimate E recorded, the dedup table,
//! the enabled command digests and the pending set. Nothing here reads a
//! clock or an apply deadline.
//!
//! ```text
//! committed entry -> raise P and E -> retire dedup records and the
//!                    pending commands E passed -> per command:
//!     digest enabled?  no -> internal error (the receiving replica checked)
//!     key seen?        same payload -> duplicate, other payload -> refused
//!     pending set full?                 yes -> refused
//!     admitted, pending until E passes its apply point
//! ```
//!
//! The caps bound the MFDK's part of the state, encoded with keys: 384
//! KiB of dedup records and 256 KiB of pending commands. A replica's
//! timeline also holds the commands E passed until its own engine takes
//! them out. While the engine lags E by at most one lead, those are at
//! most one more pending set, since every command admitted since then
//! applies at least a lead later. 384 + 2 x 256 KiB leaves 128 KiB of
//! [`MFDK_STATE_MAX`](crate::store::MFDK_STATE_MAX) for the enabled set,
//! the counters and framing. Each further lead of lag allows one more
//! set; past the store bound the store refuses the write with
//! `store_full`, the replica exits 70 and rejoins fresh.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Deserializer, Serialize};

use crate::Error;
use crate::entry::{Body, CommandDigest, CommandId, Entry, Envelope, size};
use crate::timeline::Slot;

/// How long, in stamping-floor time, a dedup record is kept.
pub const RETENTION: u64 = 15 * 60 * 1_000_000_000;

/// The most bytes the dedup records encode to, keys included; past it
/// the oldest go first.
pub const KEY_BYTES: u64 = 384 << 10;

/// The most bytes the pending commands, admitted and not yet passed by
/// E, add to the state: each envelope with its slot in the timeline, and
/// its slot and size here.
pub const PENDING_BYTES: u64 = 256 << 10;

/// How much younger than [`RETENTION`] a keyed command's receipt must be
/// when the leader orders it: the time an envelope may take from its
/// receipt to its commit.
pub const AGE_GUARD: u64 = 60 * 1_000_000_000;

/// The bounds above by name, which enter the compatibility key: replicas
/// that admit commands differently do not run as peers.
pub fn bounds() -> std::collections::BTreeMap<String, u64> {
    [
        ("ageGuardNs", AGE_GUARD),
        ("keyBytes", KEY_BYTES),
        ("pendingBytes", PENDING_BYTES),
        ("retentionNs", RETENTION),
    ]
    .into_iter()
    .map(|(name, bound)| (name.to_owned(), bound))
    .collect()
}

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
}

/// The dedup records by sequence number, oldest first, and each one's
/// sequence number by its key. Only the records are encoded, so a
/// snapshot holds each key once; decoding rebuilds the index.
#[derive(Serialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(transparent)]
struct Dedup {
    records: BTreeMap<u64, (Key, Record)>,
    #[serde(skip)]
    keys: BTreeMap<Key, u64>,
}

impl<'de> Deserialize<'de> for Dedup {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let records = BTreeMap::<u64, (Key, Record)>::deserialize(d)?;
        let keys = records.iter().map(|(s, (k, _))| (k.clone(), *s)).collect();
        Ok(Dedup { records, keys })
    }
}

/// The bytes a record adds to the state.
fn record_size(seq: u64, key: &Key, record: &Record) -> u64 {
    size(&(seq, (key, record))) as u64
}

/// The bytes a pending command at `slot` adds to the state, with
/// `timeline`, the bytes of its slot and envelope in the timeline.
fn pending_size(slot: &Slot, timeline: u64) -> u64 {
    timeline + size(&(slot, timeline)) as u64
}

/// The admission layer's state. It is part of every snapshot.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Admission {
    floor: u64,
    /// The highest estimate E any committed entry recorded.
    e: u64,
    dedup: Dedup,
    seq: u64,
    record_bytes: u64,
    enabled: BTreeMap<String, CommandDigest>,
    /// Each pending command, by slot, with the bytes of its slot and
    /// envelope in the timeline.
    pending: BTreeMap<Slot, u64>,
    /// The bytes the pending commands add to the state.
    pending_bytes: u64,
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

    /// The pending commands in apply order. A command is pending from its
    /// admission until the highest E recorded passes its apply point: by
    /// then, as far as E estimates it, the engine that reported E has
    /// applied it.
    pub fn pending(&self) -> impl Iterator<Item = &Slot> {
        self.pending.keys()
    }

    /// Whether `envelope` at `slot` fits the pending set once an entry
    /// carrying E `e` releases the commands E passes; one that does not
    /// is refused `schedule_full`. The leader asks with the E of the
    /// entry it is building, so a full set drains as E advances.
    pub fn has_room(&self, e: u64, slot: &Slot, envelope: &Envelope) -> bool {
        let passed: u64 = self
            .pending
            .range(..(e, 0, 0))
            .map(|(at, timeline)| pending_size(at, *timeline))
            .sum();
        let added = pending_size(slot, size(&(slot, envelope)) as u64);
        self.pending_bytes - passed + added <= PENDING_BYTES
    }

    /// A decision moved the pending command at `from` to `to`, or voided
    /// it.
    pub(crate) fn decided(&mut self, from: &Slot, to: Option<Slot>) {
        let Some(timeline) = self.pending.remove(from) else {
            return;
        };
        self.pending_bytes -= pending_size(from, timeline);
        if let Some(to) = to {
            self.pending_bytes += pending_size(&to, timeline);
            self.pending.insert(to, timeline);
        }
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
        self.e = self.e.max(entry.e_ns);
        self.retire();
        let pending = self.pending.split_off(&(self.e, 0, 0));
        let passed = std::mem::replace(&mut self.pending, pending);
        for (slot, timeline) in passed {
            self.pending_bytes -= pending_size(&slot, timeline);
        }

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
            _ => return Ok(Vec::new()),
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
                && let Some((_, r)) = self.dedup.keys.get(key).map(|s| &self.dedup.records[s])
            {
                let seen = if r.payload == *payload {
                    Admitted::Duplicate(r.id)
                } else {
                    Admitted::Refused("idempotency_mismatch")
                };
                out.push((envelope.id, seen));
                continue;
            }
            let slot = (stamp.apply_at, index, position as u32);
            if stamp.apply_at >= self.e {
                if !self.has_room(self.e, &slot, envelope) {
                    out.push((envelope.id, Admitted::Refused("schedule_full")));
                    continue;
                }
                let timeline = size(&(slot, envelope)) as u64;
                self.pending.insert(slot, timeline);
                self.pending_bytes += pending_size(&slot, timeline);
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
        };
        self.record_bytes += record_size(self.seq, &key, &record);
        self.dedup.keys.insert(key.clone(), self.seq);
        self.dedup.records.insert(self.seq, (key, record));
        self.retire();
    }

    /// Drops the records whose entry's floor lies more than
    /// [`RETENTION`] below the highest, and the oldest past
    /// [`KEY_BYTES`].
    fn retire(&mut self) {
        let limit = self.floor.saturating_sub(RETENTION);
        while let Some((_, (_, oldest))) = self.dedup.records.first_key_value() {
            let old = oldest.floor < limit;
            if !old && self.record_bytes <= KEY_BYTES {
                return;
            }
            let (seq, (key, r)) = self.dedup.records.pop_first().expect("a first record");
            self.dedup.keys.remove(&key);
            self.record_bytes -= record_size(seq, &key, &r);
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
        _ => None,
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

    /// The lead between E and the floor P.
    const LEAD: u64 = 40_000_000;

    fn stamped(e_ns: u64, floor: u64, cs: Vec<(Envelope, u64)>) -> Entry {
        Entry {
            e_ns,
            floor_ns: floor,
            body: Body::Commands(cs.into_iter().map(|(e, a)| (e, stamp(a))).collect()),
        }
    }

    fn commands(floor: u64, cs: Vec<(Envelope, u64)>) -> Entry {
        stamped(floor.saturating_sub(LEAD), floor, cs)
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

    // An immediate command stamped at the floor is pending as much as one
    // scheduled ahead of it, until E passes its apply point.
    // The smallest commands fill the bytes before 4096 of them are pending.
    #[test]
    fn a_command_is_pending_until_e_passes_it() {
        let mut a = enabled();
        let ahead: Vec<_> = (0..4096)
            .map(|i| (envelope(1, None, 0), 100 * S + i))
            .collect();
        let outcomes = a.admit(2, &commands(S, ahead)).unwrap();
        let admitted = outcomes.iter().filter(|(_, o)| *o == Admitted::Yes).count();
        assert!(admitted < 4096);
        // Each probe is larger than any pending command.
        let probe = |id| {
            let mut e = envelope(id, None, 0);
            e.args = vec![0; 16];
            e
        };
        let one_more = commands(S, vec![(probe(2), 50 * S), (probe(3), S)]);
        let full = Admitted::Refused("schedule_full");
        assert_eq!(
            a.admit(3, &one_more).unwrap(),
            [(CommandId([2; 16]), full), (CommandId([3; 16]), full)]
        );
        // The floor passing them frees nothing; E passing some of them does.
        let floor = stamped(S, 200 * S, vec![(probe(4), 200 * S)]);
        assert_eq!(a.admit(4, &floor).unwrap()[0].1, full);
        let e = stamped(100 * S + 10, 200 * S, vec![(probe(5), 200 * S)]);
        assert_eq!(a.admit(5, &e).unwrap()[0].1, Admitted::Yes);
        assert_eq!(a.pending().count(), admitted - 10 + 1);
    }

    #[test]
    fn the_pending_set_holds_256_kib_with_its_slots() {
        let mut a = enabled();
        let big = |id| {
            let mut e = envelope(id, None, 0);
            e.args = vec![0; 60 << 10];
            (e, 100 * S)
        };
        for i in 0..4 {
            assert_eq!(
                a.admit(2 + i, &commands(S, vec![big(1)])).unwrap()[0].1,
                Admitted::Yes
            );
        }
        let fifth = a.admit(6, &commands(S, vec![big(2)])).unwrap();
        assert_eq!(fifth[0].1, Admitted::Refused("schedule_full"));
        let small = envelope(3, None, 0);
        assert!(
            a.has_room(a.e, &(S, 10, 0), &small),
            "a small one still fits"
        );
        assert!(a.pending_bytes <= PENDING_BYTES);
    }

    // Immediates fill the set; the leader's check before ordering counts
    // the release its own entry's E causes, so later requests are ordered
    // and admitted as E advances. Counted at the recorded E alone, every
    // request would be refused and no entry would raise E.
    #[test]
    fn a_set_full_of_immediates_drains_as_e_advances() {
        let mut a = enabled();
        let sized = |id, bytes| {
            let mut e = envelope(id, None, 0);
            e.args = vec![0; bytes];
            e
        };
        let floor = 10 * S;
        let burst: Vec<_> = (0..300).map(|i| (sized(1, 1 << 10), floor + i)).collect();
        let outcomes = a.admit(2, &commands(floor, burst)).unwrap();
        let admitted = outcomes.iter().filter(|(_, o)| *o == Admitted::Yes).count();
        assert!(admitted < 300, "the burst fills the set");
        let next = sized(2, 2 << 10);
        let (index, later) = (3, floor + 2 * LEAD);
        let slot = (later, index, 0);
        assert!(!a.has_room(a.e, &slot, &next), "full at the recorded E");
        assert!(!a.has_room(floor, &slot, &next), "E has passed none yet");
        let e = floor + 10;
        assert!(a.has_room(e, &slot, &next));
        let entry = stamped(e, later - LEAD, vec![(next, later)]);
        assert_eq!(a.admit(index, &entry).unwrap()[0].1, Admitted::Yes);
        assert_eq!(a.pending().count(), admitted - 10 + 1);
    }

    // The bytes counted are the bytes encoded: the pending commands' in
    // the timeline and here, slots included, and the dedup records', each
    // map's length prefix aside.
    #[test]
    fn the_counted_bytes_are_the_encoded_bytes() {
        let mut a = enabled();
        let mut timeline = BTreeMap::new();
        for i in 0..200u64 {
            let mut e = envelope(i as u8, Some(&format!("k{i}")), 0);
            e.args = vec![0; i as usize];
            let apply_at = 1_000 * S + i * i * 1_000_003;
            let index = 2 + i * 1_000;
            let entry = commands(S + i * S, vec![(e.clone(), apply_at)]);
            assert_eq!(a.admit(index, &entry).unwrap()[0].1, Admitted::Yes);
            timeline.insert((apply_at, index, 0u32), e);
        }
        let encoded = |bytes: Vec<u8>| bytes.len() as u64;
        let prefix = size(&timeline.len()) as u64;
        assert_eq!(
            a.pending_bytes + 2 * prefix,
            encoded(postcard::to_stdvec(&timeline).unwrap())
                + encoded(postcard::to_stdvec(&a.pending).unwrap())
        );
        assert_eq!(
            a.record_bytes + size(&a.dedup.records.len()) as u64,
            encoded(postcard::to_stdvec(&a.dedup).unwrap())
        );
    }

    #[test]
    fn a_decoded_admission_knows_its_keys() {
        let mut a = enabled();
        let first = commands(10 * S, vec![(envelope(1, Some("k"), 7), 11 * S)]);
        a.admit(2, &first).unwrap();
        let mut b: Admission = postcard::from_bytes(&postcard::to_stdvec(&a).unwrap()).unwrap();
        assert_eq!(b, a);
        let resend = commands(12 * S, vec![(envelope(2, Some("k"), 7), 13 * S)]);
        assert!(matches!(
            b.admit(3, &resend).unwrap()[0].1,
            Admitted::Duplicate(_)
        ));
    }

    #[test]
    fn dedup_retires_the_oldest_records_past_384_kib() {
        let mut a = enabled();
        let key = |i: usize| format!("{i:01000}");
        // Applied at once: E is past them, so none is pending.
        for i in 0..600 {
            let one = stamped(2 * S, S, vec![(envelope(1, Some(&key(i)), 0), S)]);
            a.admit(2, &one).unwrap();
        }
        assert!(a.record_bytes <= KEY_BYTES);
        let oldest = stamped(2 * S, S, vec![(envelope(9, Some(&key(0)), 0), S)]);
        assert_eq!(a.admit(3, &oldest).unwrap()[0].1, Admitted::Yes);
        let newest = stamped(2 * S, S, vec![(envelope(9, Some(&key(599)), 0), S)]);
        assert!(matches!(
            a.admit(4, &newest).unwrap()[0].1,
            Admitted::Duplicate(_)
        ));
    }

    #[test]
    fn the_pending_set_is_in_apply_point_then_log_order() {
        let mut a = enabled();
        let e = |i| envelope(i, None, 0);
        a.admit(2, &commands(S, vec![(e(1), 9 * S), (e(2), 5 * S)]))
            .unwrap();
        a.admit(3, &commands(S, vec![(e(3), 5 * S)])).unwrap();
        let order: Vec<_> = a.pending().copied().collect();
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
