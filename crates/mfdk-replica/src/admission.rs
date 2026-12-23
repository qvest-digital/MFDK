//! The admission layer: what every replica decides about a committed entry
//! at its commit, in log order.
//!
//! The decisions read only the log, so every replica takes the same ones:
//! the highest stamping floor P and estimate E recorded, the dedup table,
//! the enabled command digests and the pending set. Nothing here reads a
//! clock or an apply deadline.
//!
//! ```text
//! committed entry -> raise P and E -> release the locks P passed ->
//!                    retire dedup records and the pending commands E
//!                    passed -> per command:
//!     a cancel?        key seen -> duplicate; its target pending and
//!                      applying after it -> removed, else too_late
//!     digest enabled?  no -> internal error (the receiving replica checked)
//!     key seen?        same payload -> duplicate, other payload -> refused
//!     a lock on a key it sets, and no preempt? yes -> locked
//!     pending set full?                 yes -> refused
//!     admitted, pending until E passes its apply point; scheduled and
//!     declared `lock: scheduled`, it locks its keys
//! ```
//!
//! A lock names its command's apply point A and releases in log order at
//! the first entry whose stamping floor P passes A: every command
//! admitted from then on applies after it. A decision that restamps the
//! command moves its lock, and one that voids it, or a cancel, clears it.
//!
//! The caps bound the MFDK's part of the state, encoded with keys: 384
//! KiB of dedup records and 256 KiB of pending commands with their locks. A replica's
//! timeline also holds the commands E passed until its own engine takes
//! them out. While the engine lags E by at most one lead, those are at
//! most one more pending set, since every command admitted since then
//! applies at least a lead later. An IS-12 write is never pending: the
//! values written take at most 32 KiB of their own
//! ([`PROPERTY_BYTES`]). 384 + 2 x 256 +
//! 32 KiB leaves 96 KiB of
//! [`MFDK_STATE_MAX`](crate::store::MFDK_STATE_MAX) for the enabled set,
//! the counters and framing. Each further lead of lag allows one more
//! set; past the store bound the store refuses the write with
//! `store_full`, the replica exits 70 and rejoins fresh.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Deserializer, Serialize};

use crate::Error;
use crate::decide::covers;
use crate::entry::{
    Body, CANCEL, CommandDigest, CommandId, Decls, Entry, Envelope, IS05, IS12, Stamp, When, size,
};
use crate::observe::{PROPERTY_BYTES, VALUE_BYTES, activates};
use crate::timeline::{CommandRecord, Fate, Slot};

/// How long, in stamping-floor time, a dedup record is kept past its
/// command's apply point.
pub const RETENTION: u64 = 15 * 60 * 1_000_000_000;

/// The most bytes the dedup records encode to, keys included; past it
/// the oldest go first, those of commands far ahead last.
pub const KEY_BYTES: u64 = 384 << 10;

/// The most bytes of a refusal code a dedup record keeps; one longer is
/// kept as `failed`.
pub const CODE_BYTES: usize = 24;

/// The most bytes the pending commands, admitted and not yet passed by
/// E, add to the state: each envelope with its slot in the timeline, its
/// slot, id and size here, and its lock.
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
        ("codeBytes", CODE_BYTES as u64),
        ("keyBytes", KEY_BYTES),
        ("pendingBytes", PENDING_BYTES),
        ("propertyBytes", PROPERTY_BYTES as u64),
        ("retentionPastApplyNs", RETENTION),
        ("valueBytes", VALUE_BYTES as u64),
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
    /// Refused with this code: `idempotency_mismatch`, `schedule_full`,
    /// or for a cancel `too_late`.
    Refused(&'static str),
    /// Refused `locked`: the command `by`, applying at `at`, locks a key
    /// it sets.
    Locked { by: CommandId, at: u64 },
    /// A cancel that removed the command pending at this slot.
    Cancels(Slot),
}

type Key = (String, String, String);

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct Record {
    id: CommandId,
    payload: [u8; 32],
    /// The floor its retention counts from: its command's apply point, or
    /// the floor the command was admitted or taken off the timeline at.
    since: u64,
    /// What became of the command, so every replica, one started from a
    /// snapshot too, answers for it alike. Its key is the record's.
    command: CommandRecord,
}

/// The dedup records by sequence number, in log order, and each one's
/// sequence number by its key and by its command's id. Only the records
/// are encoded, so a snapshot holds each key once; decoding rebuilds the
/// indices.
#[derive(Serialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(transparent)]
struct Dedup {
    records: BTreeMap<u64, (Key, Record)>,
    #[serde(skip)]
    keys: BTreeMap<Key, u64>,
    #[serde(skip)]
    ids: BTreeMap<CommandId, u64>,
    /// Each record's `since` and sequence number: the order they retire in.
    #[serde(skip)]
    ages: BTreeSet<(u64, u64)>,
}

impl<'de> Deserialize<'de> for Dedup {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let records = BTreeMap::<u64, (Key, Record)>::deserialize(d)?;
        let keys = records.iter().map(|(s, (k, _))| (k.clone(), *s)).collect();
        let ids = records.iter().map(|(s, (_, r))| (r.id, *s)).collect();
        let ages = records.iter().map(|(s, (_, r))| (r.since, *s)).collect();
        Ok(Dedup {
            records,
            keys,
            ids,
            ages,
        })
    }
}

/// The bytes a record counts: as it encodes, with its fate counted as the
/// largest one. A fate comes from each engine's processing at its own
/// pace, so counting it as it is would retire keys at different entries
/// on different engines.
fn record_size(seq: u64, key: &Key, record: &Record) -> u64 {
    let largest = Some(Fate::Refused("_".repeat(CODE_BYTES)));
    (size(&(seq, (key, record))) - size(&record.command.fate) + size(&largest)) as u64
}

/// The bytes a pending command at `slot` adds to the state, with
/// `timeline`, the bytes of its slot and envelope in the timeline.
fn pending_size(slot: &Slot, id: &CommandId, timeline: u64) -> u64 {
    timeline + size(&(slot, (id, timeline))) as u64
}

/// The bytes a lock adds to the state.
fn lock_size(slot: &Slot, lock: &(CommandId, Vec<String>)) -> u64 {
    size(&(slot, lock)) as u64
}

/// A target a cancel took once E passed the cancel: its slot, id and
/// timeline bytes.
type Released = (Slot, CommandId, u64);

/// The bytes a released target still holds in the state.
fn released_size((slot, id, timeline): &Released) -> u64 {
    pending_size(slot, id, *timeline)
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
    /// Each pending command, by slot, with its id and the bytes of its
    /// slot and envelope in the timeline.
    pending: BTreeMap<Slot, (CommandId, u64)>,
    /// The locks held, by the slot of the command that holds each, with
    /// its id and the keys it locks.
    locks: BTreeMap<Slot, (CommandId, Vec<String>)>,
    /// Each cancel that took a pending target, by the cancel's slot,
    /// with the target's id. The target stays pending and locked until E
    /// passes the cancel's slot, so a cancel voided before then leaves it
    /// scheduled.
    claims: BTreeMap<Slot, CommandId>,
    /// Each target a claim released, by the cancel's slot, kept with its
    /// bytes until E passes the target's own slot: the timeline holds it
    /// while the cancel is unresolved. Its lock went with the release.
    released: BTreeMap<Slot, Released>,
    /// The bytes the pending commands, the locks and the released targets
    /// add to the state.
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

    /// The record of the keyed command `id`, while its key is kept.
    pub fn record_of(&self, id: CommandId) -> Option<CommandRecord> {
        let (key, r) = &self.dedup.records[self.dedup.ids.get(&id)?];
        Some(keyed(key, &r.command))
    }

    /// The record of every keyed command whose key is kept, oldest first.
    pub fn records(&self) -> impl Iterator<Item = (CommandId, CommandRecord)> + '_ {
        let records = self.dedup.records.values();
        records.map(|(key, r)| (r.id, keyed(key, &r.command)))
    }

    /// Records what became of the keyed command `id`.
    pub(crate) fn settle(&mut self, id: CommandId, fate: Fate) {
        let fate = match fate {
            Fate::Refused(code) if code.len() > CODE_BYTES => Fate::Refused("failed".into()),
            fate => fate,
        };
        if let Some(seq) = self.dedup.ids.get(&id)
            && let Some((_, r)) = self.dedup.records.get_mut(seq)
        {
            r.command.fate = Some(fate);
        }
    }

    /// A decision moved the keyed command `id` to `at`.
    pub(crate) fn restamped(&mut self, id: CommandId, at: u64) {
        self.revise(id, at, |command| command.restamp(at));
    }

    /// Changes the record of the keyed command `id`, its retention counted
    /// from `since` on.
    fn revise(&mut self, id: CommandId, since: u64, change: impl FnOnce(&mut CommandRecord)) {
        let Some(&seq) = self.dedup.ids.get(&id) else {
            return;
        };
        let (key, r) = self.dedup.records.get_mut(&seq).expect("indexed");
        let before = record_size(seq, key, r);
        self.dedup.ages.remove(&(r.since, seq));
        r.since = since;
        self.dedup.ages.insert((since, seq));
        change(&mut r.command);
        self.record_bytes = self.record_bytes - before + record_size(seq, key, r);
    }

    /// The pending commands in apply order. A command is pending from its
    /// admission until the highest E recorded passes its apply point: by
    /// then, as far as E estimates it, the engine that reported E has
    /// applied it.
    pub fn pending(&self) -> impl Iterator<Item = &Slot> {
        self.pending.keys()
    }

    /// The pending command `id`, at its slot.
    pub fn pending_slot(&self, id: CommandId) -> Option<Slot> {
        self.pending
            .iter()
            .find(|(_, (i, _))| *i == id)
            .map(|(s, _)| *s)
    }

    /// The lock that refuses a command setting `keys`, if one does: the
    /// command holding it, and its slot.
    pub fn locked(&self, keys: &[String]) -> Option<(CommandId, Slot)> {
        self.locks
            .iter()
            .find(|(_, (_, held))| {
                held.iter()
                    .any(|h| keys.iter().any(|k| covers(h, k) || covers(k, h)))
            })
            .map(|(slot, (id, _))| (*id, *slot))
    }

    /// Whether the command at `slot` holds a lock.
    #[cfg(test)]
    pub(crate) fn holds_lock(&self, slot: &Slot) -> bool {
        self.locks.contains_key(slot)
    }

    /// Whether `envelope` at `slot` fits the pending set once an entry
    /// carrying E `e` releases the commands E passes; one that does not
    /// is refused `schedule_full`. The leader asks with the E of the
    /// entry it is building, so a full set drains as E advances.
    pub fn has_room(&self, e: u64, slot: &Slot, envelope: &Envelope) -> bool {
        self.has_room_for(e, slot, envelope, 0)
    }

    /// As [`Admission::has_room`], with `lock` more bytes for the lock the
    /// command takes.
    fn has_room_for(&self, e: u64, slot: &Slot, envelope: &Envelope, lock: u64) -> bool {
        let passed: u64 = self
            .pending
            .range(..(e, 0, 0))
            .map(|(at, (id, timeline))| pending_size(at, id, *timeline))
            .chain(
                self.released
                    .values()
                    .filter(|r| r.0 < (e, 0, 0))
                    .map(released_size),
            )
            .sum();
        let added = pending_size(slot, &envelope.id, size(&(slot, envelope)) as u64);
        self.pending_bytes - passed + added + lock <= PENDING_BYTES
    }

    /// A decision moved the pending command at `from` to `to`, or voided
    /// it. A voided cancel no longer claims its target, which stays pending
    /// unless E passed the cancel.
    pub(crate) fn decided(&mut self, from: &Slot, to: Option<Slot>) {
        self.claims.remove(from);
        let lock = self.locks.remove(from);
        if let Some(lock) = &lock {
            self.pending_bytes -= lock_size(from, lock);
        }
        let Some((id, timeline)) = self.pending.remove(from) else {
            return;
        };
        self.pending_bytes -= pending_size(from, &id, timeline);
        if let Some(to) = to {
            self.pending_bytes += pending_size(&to, &id, timeline);
            self.pending.insert(to, (id, timeline));
            if let Some(lock) = lock {
                self.pending_bytes += lock_size(&to, &lock);
                self.locks.insert(to, lock);
            }
        } else {
            self.revise(id, self.floor, |_| ());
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
    /// became of each of its commands; `decls` gives the keys and the lock
    /// of each. A command under a digest that is not enabled, or an enable
    /// that changes an enabled digest, is an internal error: the receiving
    /// replica and the leader refuse both before they reach the log.
    pub fn admit(
        &mut self,
        index: u64,
        entry: &Entry,
        decls: &Decls,
    ) -> Result<Vec<(CommandId, Admitted)>, Error> {
        self.floor = self.floor.max(entry.floor_ns);
        self.e = self.e.max(entry.e_ns);
        let held = self.locks.split_off(&(self.floor, 0, 0));
        for (slot, lock) in std::mem::replace(&mut self.locks, held) {
            self.pending_bytes -= lock_size(&slot, &lock);
        }
        self.retire();
        // A cancel E passed has taken effect: its target leaves, and is
        // kept aside until E passes it too.
        let claims = self.claims.split_off(&(self.e, 0, 0));
        for (cancel, target) in std::mem::replace(&mut self.claims, claims) {
            if let Some(slot) = self.pending_slot(target) {
                let (id, timeline) = self.pending.remove(&slot).expect("found above");
                if let Some(lock) = self.locks.remove(&slot) {
                    self.pending_bytes -= lock_size(&slot, &lock);
                }
                self.released.insert(cancel, (slot, id, timeline));
                self.revise(id, self.floor, |_| ());
            }
        }
        let e = (self.e, 0, 0);
        let mut freed = 0;
        self.released.retain(|_, r| {
            let keep = r.0 >= e;
            if !keep {
                freed += released_size(r);
            }
            keep
        });
        self.pending_bytes -= freed;
        let pending = self.pending.split_off(&(self.e, 0, 0));
        let passed = std::mem::replace(&mut self.pending, pending);
        for (slot, (id, timeline)) in passed {
            self.pending_bytes -= pending_size(&slot, &id, timeline);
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
            let slot = (stamp.apply_at, index, position as u32);
            let seen = self.seen(envelope);
            if envelope.name == CANCEL && envelope.cancels().is_none() {
                out.push((envelope.id, Admitted::Refused("malformed")));
                continue;
            }
            if let Some(target) = envelope.cancels() {
                let outcome = match seen {
                    Some(seen) => seen,
                    None => match self.pending_slot(target).filter(|t| *t > slot) {
                        Some(t) => {
                            self.claims.insert(slot, target);
                            Admitted::Cancels(t)
                        }
                        None => Admitted::Refused("too_late"),
                    },
                };
                if matches!(outcome, Admitted::Cancels(_)) {
                    self.record_key(index, envelope, stamp);
                }
                out.push((envelope.id, outcome));
                continue;
            }
            if !self.is_enabled(&envelope.name, &envelope.digest) {
                return Err(Error::Admission(format!(
                    "{} reached the log under a digest that is not enabled",
                    envelope.name
                )));
            }
            if let Some(seen) = seen {
                out.push((envelope.id, seen));
                continue;
            }
            let decl = decls.get(&envelope.name);
            let keys = decl.map_or(&[][..], |d| &d.keys[..]);
            if !envelope.preempt
                && let Some((by, at)) = self.locked(keys)
            {
                out.push((envelope.id, Admitted::Locked { by, at: at.0 }));
                continue;
            }
            // Scheduled, it locks until P passes its apply point, and an
            // IS-05 activation also when it is immediate.
            let locks = matches!(envelope.requested, When::Absolute(_))
                || (envelope.name.starts_with(IS05) && activates(&envelope.args));
            let lock = (decl.is_some_and(|d| d.lock) && locks && stamp.apply_at >= self.floor)
                .then(|| (envelope.id, keys.to_vec()));
            // An IS-12 write applies at its commit and is never pending.
            if stamp.apply_at >= self.e && envelope.name != IS12 {
                let lock_bytes = lock.as_ref().map_or(0, |l| lock_size(&slot, l));
                if !self.has_room_for(self.e, &slot, envelope, lock_bytes) {
                    out.push((envelope.id, Admitted::Refused("schedule_full")));
                    continue;
                }
                let timeline = size(&(slot, envelope)) as u64;
                self.pending.insert(slot, (envelope.id, timeline));
                self.pending_bytes += pending_size(&slot, &envelope.id, timeline);
                if let Some(lock) = lock {
                    self.pending_bytes += lock_bytes;
                    self.locks.insert(slot, lock);
                }
            }
            self.record_key(index, envelope, stamp);
            out.push((envelope.id, Admitted::Yes));
        }
        Ok(out)
    }

    /// What a resend under a key already recorded gets: the record it
    /// stands for, or a refusal for another payload.
    fn seen(&self, envelope: &Envelope) -> Option<Admitted> {
        let i = envelope.idem.as_ref()?;
        let key = (i.iss.clone(), i.sub.clone(), i.key.clone());
        let (_, r) = &self.dedup.records[self.dedup.keys.get(&key)?];
        Some(if r.payload == i.payload {
            Admitted::Duplicate(r.id)
        } else {
            Admitted::Refused("idempotency_mismatch")
        })
    }

    fn record_key(&mut self, index: u64, envelope: &Envelope, stamp: &Stamp) {
        if let Some(i) = &envelope.idem {
            let key = (i.iss.clone(), i.sub.clone(), i.key.clone());
            let command = CommandRecord {
                key: None,
                ..CommandRecord::new(index, envelope, stamp)
            };
            self.record(key, envelope.id, i.payload, command);
        }
    }

    fn record(&mut self, key: Key, id: CommandId, payload: [u8; 32], command: CommandRecord) {
        self.seq += 1;
        let record = Record {
            id,
            payload,
            since: self.floor.max(command.apply_at),
            command,
        };
        self.record_bytes += record_size(self.seq, &key, &record);
        self.dedup.keys.insert(key.clone(), self.seq);
        self.dedup.ids.insert(id, self.seq);
        self.dedup.ages.insert((record.since, self.seq));
        self.dedup.records.insert(self.seq, (key, record));
        self.retire();
    }

    /// Drops the records whose retention began more than [`RETENTION`]
    /// below the highest floor, and the oldest past [`KEY_BYTES`]. A
    /// command far ahead goes last, and the records of a full pending set,
    /// at most [`PENDING_BYTES`] of commands, fit.
    fn retire(&mut self) {
        let limit = self.floor.saturating_sub(RETENTION);
        while let Some(&(since, seq)) = self.dedup.ages.first() {
            if since >= limit && self.record_bytes <= KEY_BYTES {
                return;
            }
            self.dedup.ages.pop_first();
            let (key, r) = self.dedup.records.remove(&seq).expect("indexed");
            self.dedup.keys.remove(&key);
            self.dedup.ids.remove(&r.id);
            self.record_bytes -= record_size(seq, &key, &r);
        }
    }
}

/// `command` with the key it is kept under.
fn keyed(key: &Key, command: &CommandRecord) -> CommandRecord {
    CommandRecord {
        key: Some(key.2.clone()),
        ..command.clone()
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
        Body::Commands(commands) => lacking(
            commands
                .iter()
                .filter(|(e, _)| e.name != CANCEL)
                .map(|(e, _)| (&e.name, &e.digest)),
            known,
        ),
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
pub(crate) mod tests {
    use super::*;
    const NONE: Decls = Decls::new();
    use crate::entry::{Envelope, Idem, Late, Principal, Receipt, Stamp, When};

    // Engines that refuse IS-12 writes at different sizes hold different
    // values, so the bounds are among those a peer must share.
    #[test]
    fn the_is12_bounds_enter_the_compatibility_key() {
        let bounds = bounds();
        assert_eq!(bounds["propertyBytes"], PROPERTY_BYTES as u64);
        assert_eq!(bounds["valueBytes"], VALUE_BYTES as u64);
    }

    const S: u64 = 1_000_000_000;

    pub(crate) fn envelope(id: u8, key: Option<&str>, payload: u8) -> Envelope {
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
            preempt: false,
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
        a.admit(1, &enable, &NONE).unwrap();
        a
    }

    #[test]
    fn a_resend_under_one_key_is_admitted_once() {
        let mut a = enabled();
        let first = commands(10 * S, vec![(envelope(1, Some("k"), 7), 11 * S)]);
        assert_eq!(
            a.admit(2, &first, &NONE).unwrap(),
            [(CommandId([1; 16]), Admitted::Yes)]
        );
        let resend = commands(12 * S, vec![(envelope(2, Some("k"), 7), 13 * S)]);
        assert_eq!(
            a.admit(3, &resend, &NONE).unwrap(),
            [(CommandId([2; 16]), Admitted::Duplicate(CommandId([1; 16])))]
        );
        let other = commands(12 * S, vec![(envelope(3, Some("k"), 8), 13 * S)]);
        assert_eq!(
            a.admit(4, &other, &NONE).unwrap(),
            [(
                CommandId([3; 16]),
                Admitted::Refused("idempotency_mismatch")
            )]
        );
        // Without a key nothing is deduplicated.
        let unkeyed = commands(12 * S, vec![(envelope(4, None, 7), 13 * S)]);
        assert_eq!(a.admit(5, &unkeyed, &NONE).unwrap()[0].1, Admitted::Yes);
    }

    // Retention counts in stamping-floor time: an entry scheduled far
    // ahead retires nothing, and the record of a command is gone once the
    // floor is 15 min past its apply point.
    #[test]
    fn retention_counts_the_stamping_floor_past_the_apply_point() {
        let mut a = enabled();
        a.admit(
            2,
            &commands(S, vec![(envelope(1, Some("k"), 7), 2 * S)]),
            &NONE,
        )
        .unwrap();
        let far = commands(2 * S, vec![(envelope(2, None, 0), 2 * S + 2 * RETENTION)]);
        a.admit(3, &far, &NONE).unwrap();
        let resend = commands(3 * S, vec![(envelope(3, Some("k"), 7), 4 * S)]);
        assert!(matches!(
            a.admit(4, &resend, &NONE).unwrap()[0].1,
            Admitted::Duplicate(_)
        ));
        let later = 2 * S + RETENTION + 1;
        let again = commands(later, vec![(envelope(4, Some("k"), 7), later + S)]);
        assert_eq!(a.admit(5, &again, &NONE).unwrap()[0].1, Admitted::Yes);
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
        let outcomes = a.admit(2, &commands(S, ahead), &NONE).unwrap();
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
            a.admit(3, &one_more, &NONE).unwrap(),
            [(CommandId([2; 16]), full), (CommandId([3; 16]), full)]
        );
        // The floor passing them frees nothing; E passing some of them does.
        let floor = stamped(S, 200 * S, vec![(probe(4), 200 * S)]);
        assert_eq!(a.admit(4, &floor, &NONE).unwrap()[0].1, full);
        let e = stamped(100 * S + 10, 200 * S, vec![(probe(5), 200 * S)]);
        assert_eq!(a.admit(5, &e, &NONE).unwrap()[0].1, Admitted::Yes);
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
                a.admit(2 + i, &commands(S, vec![big(1)]), &NONE).unwrap()[0].1,
                Admitted::Yes
            );
        }
        let fifth = a.admit(6, &commands(S, vec![big(2)]), &NONE).unwrap();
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
        let outcomes = a.admit(2, &commands(floor, burst), &NONE).unwrap();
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
        assert_eq!(a.admit(index, &entry, &NONE).unwrap()[0].1, Admitted::Yes);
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
            assert_eq!(a.admit(index, &entry, &NONE).unwrap()[0].1, Admitted::Yes);
            timeline.insert((apply_at, index, 0u32), e);
        }
        let encoded = |bytes: Vec<u8>| bytes.len() as u64;
        let prefix = size(&timeline.len()) as u64;
        assert_eq!(
            a.pending_bytes + 2 * prefix,
            encoded(postcard::to_stdvec(&timeline).unwrap())
                + encoded(postcard::to_stdvec(&a.pending).unwrap())
        );
        // Each record counts its fate as the largest one, whatever it
        // holds, so a fate set leaves the count as it is.
        let largest = Some(Fate::Refused("_".repeat(CODE_BYTES)));
        let reserve = (size(&largest) - size(&None::<Fate>)) as u64;
        let counted = a.record_bytes;
        let unfated = encoded(postcard::to_stdvec(&a.dedup).unwrap());
        assert_eq!(
            counted + size(&a.dedup.records.len()) as u64,
            unfated + 200 * reserve
        );
        let id = |i: u64| CommandId([i as u8; 16]);
        a.settle(id(1), Fate::Refused("a".repeat(CODE_BYTES)));
        a.settle(id(2), Fate::Refused("a".repeat(CODE_BYTES + 1)));
        assert_eq!(a.record_bytes, counted);
        let fated = encoded(postcard::to_stdvec(&a.dedup).unwrap());
        assert_eq!(
            fated,
            unfated + reserve + size(&Some(Fate::Refused("failed".into()))) as u64 - 1
        );
        assert_eq!(
            a.record_of(id(2)).unwrap().fate,
            Some(Fate::Refused("failed".into()))
        );
    }

    #[test]
    fn a_decoded_admission_knows_its_keys() {
        let mut a = enabled();
        let first = commands(10 * S, vec![(envelope(1, Some("k"), 7), 11 * S)]);
        a.admit(2, &first, &NONE).unwrap();
        let mut b: Admission = postcard::from_bytes(&postcard::to_stdvec(&a).unwrap()).unwrap();
        assert_eq!(b, a);
        let resend = commands(12 * S, vec![(envelope(2, Some("k"), 7), 13 * S)]);
        assert!(matches!(
            b.admit(3, &resend, &NONE).unwrap()[0].1,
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
            a.admit(2, &one, &NONE).unwrap();
        }
        assert!(a.record_bytes <= KEY_BYTES);
        let oldest = stamped(2 * S, S, vec![(envelope(9, Some(&key(0)), 0), S)]);
        assert_eq!(a.admit(3, &oldest, &NONE).unwrap()[0].1, Admitted::Yes);
        let newest = stamped(2 * S, S, vec![(envelope(9, Some(&key(599)), 0), S)]);
        assert!(matches!(
            a.admit(4, &newest, &NONE).unwrap()[0].1,
            Admitted::Duplicate(_)
        ));
    }

    // A full pending set far ahead keeps every record while a full history
    // passes, and the records stay within their bound. Cancelled, the
    // commands are history like any other and make room.
    #[test]
    fn a_full_history_leaves_the_records_of_pending_commands() {
        let mut a = enabled();
        let far = 1200 * S;
        let id = |i: u64| CommandId((1 + u128::from(i)).to_be_bytes());
        let mut index = 2;
        let mut admit = |a: &mut Admission, i, key: String, floor, at| {
            let mut e = envelope(0, Some(&key), 0);
            e.id = id(i);
            index += 1;
            a.admit(index, &commands(floor, vec![(e, at)]), &NONE)
                .unwrap()[0]
                .1
        };
        let mut count = 0;
        while admit(&mut a, count, format!("{count:x}"), S, far) == Admitted::Yes {
            count += 1;
        }
        assert!(count > 1000, "{count}");
        let history = |a: &mut Admission,
                       admit: &mut dyn FnMut(&mut Admission, u64, String, u64, u64) -> Admitted,
                       from: u64| {
            for i in from..from + 600 {
                let floor = S + i * LEAD;
                // E is past it, so the full pending set has room.
                let key = format!("{i:01000}");
                let admitted = admit(a, 1 << 20 | i, key, floor, floor - LEAD - 1);
                assert_eq!(admitted, Admitted::Yes);
                assert!(a.record_bytes <= KEY_BYTES);
            }
        };
        history(&mut a, &mut admit, 1);
        assert!((0..count).all(|i| a.record_of(id(i)).is_some()));
        assert!(a.record_of(id(1 << 20 | 1)).is_none());
        assert!(a.record_of(id(1 << 20 | 600)).is_some());
        let slots: Vec<_> = a.pending().copied().collect();
        for slot in slots {
            a.decided(&slot, None);
        }
        history(&mut a, &mut admit, 601);
        assert!((0..count).all(|i| a.record_of(id(i)).is_none()));
    }

    #[test]
    fn the_pending_set_is_in_apply_point_then_log_order() {
        let mut a = enabled();
        let e = |i| envelope(i, None, 0);
        a.admit(2, &commands(S, vec![(e(1), 9 * S), (e(2), 5 * S)]), &NONE)
            .unwrap();
        a.admit(3, &commands(S, vec![(e(3), 5 * S)]), &NONE)
            .unwrap();
        let order: Vec<_> = a.pending().copied().collect();
        assert_eq!(order, [(5 * S, 2, 1), (5 * S, 3, 0), (9 * S, 2, 0)]);
    }

    #[test]
    fn a_digest_not_enabled_at_commit_is_an_internal_error() {
        let mut a = Admission::default();
        let err = a
            .admit(1, &commands(S, vec![(envelope(1, None, 0), S)]), &NONE)
            .unwrap_err();
        assert_eq!(err.exit_code(), 70);
        let mut a = enabled();
        let change = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::EnableCommands(vec![("cut".into(), [2; 32])]),
        };
        assert_eq!(a.admit(2, &change, &NONE).unwrap_err().exit_code(), 70);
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

    /// `cut` locks `/program` when scheduled.
    fn locking() -> Decls {
        let cut = crate::entry::Decl {
            keys: vec!["/program".into()],
            lock: true,
            ..Default::default()
        };
        let mix = crate::entry::Decl {
            keys: vec!["/program/mix".into()],
            ..Default::default()
        };
        Decls::from([("cut".to_string(), cut), ("mix".to_string(), mix)])
    }

    /// `name` with id `id`, scheduled for `at` or immediate.
    fn named(id: u8, name: &str, at: Option<u64>) -> Envelope {
        let mut e = envelope(id, None, 0);
        e.name = name.into();
        if let Some(at) = at {
            e.requested = When::Absolute(at);
        }
        e
    }

    fn cancel(id: u8, target: u8) -> Envelope {
        let mut e = envelope(id, None, 0);
        e.name = CANCEL.into();
        e.digest = [0; 32];
        e.args = vec![target; 16];
        e
    }

    fn enabled_both(decls: &Decls) -> Admission {
        let mut a = Admission::default();
        let enable = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::EnableCommands(vec![("cut".into(), [1; 32]), ("mix".into(), [1; 32])]),
        };
        a.admit(1, &enable, decls).unwrap();
        a
    }

    // A scheduled command declared `lock: scheduled` refuses every other
    // command on an overlapping key until P passes its apply point; a
    // preempting one and an immediate one of its own kind are judged
    // alike, the preempting one admitted.
    #[test]
    fn a_scheduled_lock_refuses_overlapping_commands_until_p_passes_it() {
        let d = locking();
        let mut a = enabled_both(&d);
        let at = 20 * S;
        let first = commands(10 * S, vec![(named(1, "cut", Some(at)), at)]);
        assert_eq!(a.admit(2, &first, &d).unwrap()[0].1, Admitted::Yes);
        let locked = Admitted::Locked {
            by: CommandId([1; 16]),
            at,
        };
        let finer = commands(11 * S, vec![(named(2, "mix", None), 11 * S)]);
        assert_eq!(a.admit(3, &finer, &d).unwrap()[0].1, locked);
        let mut preempt = named(3, "cut", None);
        preempt.preempt = true;
        let preempting = commands(11 * S, vec![(preempt, 11 * S)]);
        assert_eq!(a.admit(4, &preempting, &d).unwrap()[0].1, Admitted::Yes);
        // P at A holds the lock, P past A releases it.
        let at_a = commands(at, vec![(named(5, "mix", None), at)]);
        assert_eq!(a.admit(5, &at_a, &d).unwrap()[0].1, locked);
        let past = commands(at + 1, vec![(named(6, "mix", None), at + 1)]);
        assert_eq!(a.admit(6, &past, &d).unwrap()[0].1, Admitted::Yes);
        assert!(!a.holds_lock(&(at, 2, 0)));
    }

    // An immediate command locks nothing, and without the declaration
    // nothing locks.
    #[test]
    fn only_a_scheduled_command_declared_so_locks() {
        let d = locking();
        let mut a = enabled_both(&d);
        let now = commands(10 * S, vec![(named(1, "cut", None), 10 * S)]);
        a.admit(2, &now, &d).unwrap();
        assert!(!a.holds_lock(&(10 * S, 2, 0)));
        let mut a = enabled_both(&NONE);
        let at = 20 * S;
        let later = commands(10 * S, vec![(named(1, "cut", Some(at)), at)]);
        a.admit(2, &later, &NONE).unwrap();
        assert!(!a.holds_lock(&(at, 2, 0)));
    }

    // An immediate IS-05 activation locks its port until it applies, on
    // every replica alike; a PATCH that stages alone does not.
    #[test]
    fn an_immediate_is05_activation_locks_and_staging_does_not() {
        let name = format!("{IS05}sender.out");
        let port = crate::entry::Decl {
            keys: vec![name.clone()],
            lock: true,
            ..Default::default()
        };
        let d = Decls::from([(name.clone(), port)]);
        let mut a = Admission::default();
        let enable = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::EnableCommands(vec![(name.clone(), [1; 32])]),
        };
        a.admit(1, &enable, &d).unwrap();
        let patch = |id: u8, activation: &str| {
            let mut e = named(id, &name, None);
            e.args = format!(r#"{{"params":{{}},"activation":{activation}}}"#).into_bytes();
            e
        };
        let staged = commands(10 * S, vec![(patch(1, "null"), 11 * S)]);
        assert_eq!(a.admit(2, &staged, &d).unwrap()[0].1, Admitted::Yes);
        let now = r#"{"mode":"activate_immediate"}"#;
        let active = commands(10 * S, vec![(patch(2, now), 11 * S)]);
        assert_eq!(a.admit(3, &active, &d).unwrap()[0].1, Admitted::Yes);
        let again = commands(10 * S, vec![(patch(3, "null"), 11 * S)]);
        let locked = Admitted::Locked {
            by: CommandId([2; 16]),
            at: 11 * S,
        };
        assert_eq!(a.admit(4, &again, &d).unwrap()[0].1, locked);
    }

    // A restamp moves the lock with its command, a void clears it.
    #[test]
    fn a_decision_moves_or_clears_the_lock() {
        let d = locking();
        let mut a = enabled_both(&d);
        let at = 20 * S;
        let first = commands(10 * S, vec![(named(1, "cut", Some(at)), at)]);
        a.admit(2, &first, &d).unwrap();
        let moved = (30 * S, 9, 0);
        a.decided(&(at, 2, 0), Some(moved));
        assert!(a.holds_lock(&moved) && !a.holds_lock(&(at, 2, 0)));
        let probe = commands(25 * S, vec![(named(2, "mix", None), 25 * S)]);
        assert!(matches!(
            a.admit(3, &probe, &d).unwrap()[0].1,
            Admitted::Locked { at, .. } if at == 30 * S
        ));
        a.decided(&moved, None);
        let probe = commands(25 * S, vec![(named(3, "mix", None), 25 * S)]);
        assert_eq!(a.admit(4, &probe, &d).unwrap()[0].1, Admitted::Yes);
    }

    // A cancel applying before its target removes it and its lock once E
    // passes the cancel; one at or after it, or for a command not
    // pending, is too late.
    #[test]
    fn a_cancel_removes_a_target_applying_after_it_and_no_other() {
        let d = locking();
        let mut a = enabled_both(&d);
        let at = 20 * S;
        let first = commands(10 * S, vec![(named(1, "cut", Some(at)), at)]);
        a.admit(2, &first, &d).unwrap();
        let late = commands(at, vec![(cancel(2, 1), at)]);
        let too_late = Admitted::Refused("too_late");
        assert_eq!(a.admit(3, &late, &d).unwrap()[0].1, too_late);
        let early = commands(11 * S, vec![(cancel(3, 1), 11 * S)]);
        assert_eq!(
            a.admit(4, &early, &d).unwrap()[0].1,
            Admitted::Cancels((at, 2, 0))
        );
        assert_eq!(a.pending_slot(CommandId([1; 16])), Some((at, 2, 0)));
        let probe = commands(12 * S, vec![(named(4, "mix", None), 12 * S)]);
        assert_eq!(a.admit(5, &probe, &d).unwrap()[0].1, Admitted::Yes);
        assert_eq!(a.pending_slot(CommandId([1; 16])), None);
        let again = commands(12 * S, vec![(cancel(5, 1), 12 * S)]);
        assert_eq!(a.admit(6, &again, &d).unwrap()[0].1, too_late);
    }

    // E passing a late cancel releases its target and the target's lock, so
    // a command replacing the target before its time is admitted. The target
    // counts in the pending bytes until E passes it too, whatever became of
    // the cancel. One dropped before E passed it leaves the target.
    #[test]
    fn a_released_target_counts_until_e_passes_it() {
        let d = locking();
        let (c, t) = (3 * S, 5 * S);
        let target = CommandId([1; 16]);
        for early in [false, true] {
            let mut a = enabled_both(&d);
            let first = stamped(S, S, vec![(named(1, "cut", Some(t)), t)]);
            a.admit(2, &first, &d).unwrap();
            let held = a.pending_bytes;
            let cancelling = stamped(S, S, vec![(cancel(2, 1), c)]);
            let took = a.admit(3, &cancelling, &d).unwrap()[0].1;
            assert_eq!(took, Admitted::Cancels((t, 2, 0)));
            if early {
                a.decided(&(c, 3, 0), None);
            }
            a.admit(4, &stamped(4 * S, S, vec![]), &d).unwrap();
            assert_eq!(a.pending_slot(target).is_some(), early);
            assert_eq!(a.holds_lock(&(t, 2, 0)), early);
            a.decided(&(c, 3, 0), None);
            assert!(a.pending_bytes > 0 && a.pending_bytes <= held);
            let replace = stamped(4 * S, S, vec![(named(9, "cut", Some(t)), t)]);
            let admitted = a.admit(5, &replace, &d).unwrap()[0].1;
            assert_eq!(admitted == Admitted::Yes, !early);
            a.admit(6, &stamped(t + 1, t + 1, vec![]), &d).unwrap();
            assert!(a.released.is_empty());
            assert_eq!(a.pending_bytes, 0);
        }
    }

    // Locks count in the pending bytes as they encode.
    #[test]
    fn locks_count_in_the_pending_bytes() {
        let d = locking();
        let mut a = enabled_both(&d);
        let mut timeline = BTreeMap::new();
        for i in 0..20u64 {
            let at = 100 * S + i;
            // Each locks, preempting the one before.
            let mut e = named(i as u8, "cut", Some(at));
            e.preempt = true;
            let entry = commands(S + i, vec![(e.clone(), at)]);
            assert_eq!(a.admit(2 + i, &entry, &d).unwrap()[0].1, Admitted::Yes);
            timeline.insert((at, 2 + i, 0u32), e);
        }
        assert_eq!(a.locks.len(), 20);
        let encoded = |bytes: Vec<u8>| bytes.len() as u64;
        let prefix = size(&timeline.len()) as u64;
        assert_eq!(
            a.pending_bytes + 3 * prefix,
            encoded(postcard::to_stdvec(&timeline).unwrap())
                + encoded(postcard::to_stdvec(&a.pending).unwrap())
                + encoded(postcard::to_stdvec(&a.locks).unwrap())
        );
    }

    #[test]
    fn a_keyed_command_received_too_long_before_e_is_refused() {
        let e = 2 * RETENTION;
        assert!(!too_old(e - (RETENTION - AGE_GUARD), e));
        assert!(too_old(e - (RETENTION - AGE_GUARD) - 1, e));
    }
}
