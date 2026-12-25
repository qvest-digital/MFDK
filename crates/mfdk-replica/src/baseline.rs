//! The baseline: the order in which the engine replicas rank, and the
//! compatibility key the set computes under.
//!
//! A held tick commits through on another replica's status only if that
//! replica holds it at a lower rank, so the order decides whose content
//! continues when replicas differ. The leader names the order in a
//! `Baseline` entry; rank 0 is the baseline, and the entry carries its
//! key and versions. A replica of another key computes nothing.
//!
//! ```text
//! candidate: heard, not hanging ([`Contact::hangs`]), clock verified, not
//!            excluded, state built
//! order:     not filling, then ready, then not diverged, then by id
//! key:       another key at the roll's target revision, of versions
//!            equal to or above the baseline's, once enough of its
//!            replicas are ready; else, once the last ready replica of
//!            the baseline's key departs, the key of the ready ones
//!            that stay ([`successor`]); else, once the baseline
//!            stalled or fell silent and nobody commits, the key of the
//!            ones that could ([`stand_in`]); else the baseline's,
//!            while a live voter carries its key and versions; after
//!            DEPARTED without a carrier, the highest live one
//! first:     none named:     a committing replica reporting a key, else
//!                            the top candidate
//!            same key:       the baseline, unless it left, diverged, is
//!                            silent or stalled: then the top committing
//!                            replica, else the top candidate, else, with
//!                            none heard committing, the baseline named
//!                            again; never one diverged or gone;
//!                            from the third naming in a row nobody
//!                            commits after, any other candidate
//!            other key:      the top ready replica of that key
//! naming:    stamped at its floor, later the more in a row nobody
//!            commits after ([`Naming::backoff`]), one in flight until
//!            it is in force, or INFLIGHT past its apply point, when
//!            it is known lost; one naming the baseline again until
//!            then
//! P:         per output, the first switch point at or after the
//!            naming's apply point ([`Splice`])
//! stalled:   its start bound, the end of the first unit from P plus
//!            D + w + L, processed by a counted replica while it did not
//!            process that unit, or withheld for a cause from the apply
//!            point
//! ```
//!
//! [`Contact::hangs`]: crate::contact::Contact::hangs
//!
//! A sole voter commits unnamed. A replica that learned the naming only
//! past its apply deadline ranks after every named one, since the others
//! may have ranked it before it knew. A withdrawn replica the order names
//! resumes at its apply point.
//!
//! The hand-over to a replica the roll brought needs the roll's target:
//! the leader's caller passes it, and every report carries its sender's
//! revision. The one a departure forces needs none, so a roll back to
//! lower versions, or one with no target known, passes the output on as
//! the last replica of the baseline's key leaves. The hand-back from a key
//! that commits nothing needs none either.

use std::collections::BTreeMap;

use mfdk_time::{IndexMath, Rate};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::NodeId;
use crate::report::Versions;

/// The digest of a pod's or a StatefulSet's revision as reports carry it.
/// Every build of a roll takes it alike: the leader compares its own
/// digest of the target with the ones the others report.
pub fn revision_digest(revision: &str) -> u64 {
    let digest = Sha256::digest(revision.as_bytes());
    u64::from_be_bytes(digest[..8].try_into().expect("eight bytes"))
}

/// How long past its apply point a naming not in force stays in flight:
/// then it is known lost, and the leader names again.
pub const INFLIGHT: u64 = 1_000_000_000;

/// How long no live voter may carry the baseline's key and versions
/// before the leader names the highest live ones instead.
pub const DEPARTED: u64 = 3_000_000_000;

/// A committed naming: the rank order, best first, and the key and
/// versions of its first.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Named {
    pub order: Vec<NodeId>,
    pub key: [u8; 32],
    pub versions: Versions,
}

/// What the leader knows of one engine replica.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Candidate {
    pub id: NodeId,
    /// In contact with the leader.
    pub heard: bool,
    pub clock_verified: bool,
    /// Excluded by the operator, or fenced by a clock step.
    pub excluded: bool,
    /// Its function state is built.
    pub built: bool,
    /// Still filling its inputs' history.
    pub filling: bool,
    pub ready: bool,
    /// Its unit hash differed from a committing peer's.
    pub diverged: bool,
    /// A committed verdict agreed with it ([`crate::contact::Contact::verified`]).
    pub verified: bool,
    /// Its hash differed from the baseline's on the last unit the leader
    /// judged, or it was not compared there.
    pub off_base: bool,
    /// It commits its ticks: it processes, is not withdrawn, and computes
    /// under the key of the naming in force.
    pub committing: bool,
    /// Its newest decided tick is committed, also while it is withdrawn: one
    /// whose state is in doubt commits by its rank.
    pub on_air: bool,
    /// The leader holds it silent, and a voter the leader hears relays that
    /// it commits a component that carries state and keeps up.
    pub unheard: bool,
    pub key: Option<[u8; 32]>,
    pub versions: Option<Versions>,
    /// A digest of the revision its pod runs.
    pub revision: Option<u64>,
    /// It reports that it departs.
    pub departing: bool,
}

impl Candidate {
    fn eligible(&self) -> bool {
        self.heard && self.clock_verified && !self.excluded && self.built
    }

    /// Whether it can commit, and goes on to: a key passes only to such
    /// replicas.
    fn stays(&self) -> bool {
        self.eligible() && self.ready && !self.diverged && !self.departing
    }

    /// Whether it could commit under another key than `key` but for a
    /// readiness, a clock or a contact it may only have lost for a moment.
    fn recovers(&self, key: [u8; 32]) -> bool {
        self.key.is_some_and(|k| k != key)
            && self.built
            && !self.excluded
            && !self.diverged
            && !self.departing
    }

    /// Whether it could commit now, though it may depart: one that departs
    /// reports itself not ready, and commits until its `Departure` applies.
    fn commits_yet(&self) -> bool {
        self.stays() || self.departing && self.eligible() && !self.diverged
    }

    /// A fresh incarnation, or one that rebuilt its state, ranks after
    /// every engine a verdict agreed with until one agrees with it too.
    fn rank(&self) -> (bool, bool, bool, bool, NodeId) {
        (
            self.filling,
            !self.ready,
            self.diverged,
            !self.verified,
            self.id,
        )
    }

    /// Whether it computes under `key` and `versions`. One that reports
    /// none, an engine that sets only its config hash, differs from no
    /// key, as in the contact core; it is named only in a set where no
    /// candidate reports a key.
    fn of(&self, (key, versions): ([u8; 32], Versions)) -> bool {
        self.key.is_none_or(|k| k == key) && self.versions.is_none_or(|v| v == versions)
    }
}

/// Whether no engine of `candidates` is heard committing.
fn dark(candidates: &[Candidate]) -> bool {
    !candidates.iter().any(|c| c.heard && c.committing)
}

/// The order to name: the candidates that may be named, best first.
pub fn order(candidates: &[Candidate]) -> Vec<NodeId> {
    let mut named: Vec<_> = candidates.iter().filter(|c| c.eligible()).collect();
    named.sort_by_key(|c| c.rank());
    named.into_iter().map(|c| c.id).collect()
}

/// How many ready replicas a key needs to take the output over from one
/// that others still carry, in a set of `engines`: two from three on, so
/// that no single one carries it, else one.
fn need(engines: usize) -> usize {
    if engines >= 3 { 2 } else { 1 }
}

/// The versions and key of each replica of `candidates` that stays and
/// `takes`, with how many there are of it.
fn keys(
    candidates: &[Candidate],
    takes: impl Fn(&Candidate) -> bool,
) -> BTreeMap<(Versions, [u8; 32]), usize> {
    let mut keys = BTreeMap::new();
    for c in candidates.iter().filter(|c| c.stays() && takes(c)) {
        if let (Some(k), Some(v)) = (c.key, c.versions) {
            *keys.entry((v, k)).or_default() += 1;
        }
    }
    keys
}

/// The key and versions the output passes to because the last ready
/// replica of `key` departs: of the keys whose replicas stay, one with
/// as many as a hand-over needs before one with fewer, then the highest
/// versions. `None` while a ready replica of `key` stays, none departs,
/// or none of another key could commit. `engines` is how many the set has.
pub fn successor(
    candidates: &[Candidate],
    key: [u8; 32],
    engines: usize,
) -> Option<([u8; 32], Versions)> {
    if !last_departs(candidates, key) {
        return None;
    }
    let need = need(engines);
    let others = keys(candidates, |c| c.key != Some(key)).into_iter();
    let ((v, k), _) = others.max_by_key(|&(key, n)| (n >= need, key))?;
    Some((k, v))
}

/// The key and versions that commit in place of `key`, whose replicas
/// commit nothing: of the other keys with a replica that could, one with a
/// replica that stays before one with none, then the one with the most,
/// then the highest versions.
fn stand_in(candidates: &[Candidate], key: [u8; 32]) -> Option<([u8; 32], Versions)> {
    let mut others: BTreeMap<_, (usize, usize)> = BTreeMap::new();
    for c in candidates.iter().filter(|c| c.commits_yet()) {
        if let (Some(k), Some(v)) = (c.key, c.versions)
            && k != key
        {
            let n = others.entry((v, k)).or_default();
            n.0 += usize::from(c.stays());
            n.1 += 1;
        }
    }
    let ((v, k), _) = others.into_iter().max_by_key(|&(key, n)| (n, key))?;
    Some((k, v))
}

/// Whether the last ready replica of `key` departs.
fn last_departs(candidates: &[Candidate], key: [u8; 32]) -> bool {
    let of = |c: &&Candidate| c.key == Some(key);
    !candidates.iter().filter(of).any(|c| c.stays())
        && candidates.iter().filter(of).any(|c| c.heard && c.departing)
}

/// Whether the last ready replica of `key` departs, none of another key
/// could commit, and one of those that `heard` tells were heard lately may
/// again in a moment: it missed a tick, or a few reports.
pub fn awaits_successor(
    candidates: &[Candidate],
    key: [u8; 32],
    heard: impl Fn(NodeId) -> bool,
) -> bool {
    let standby = |c: &Candidate| c.recovers(key) && heard(c.id);
    last_departs(candidates, key) && candidates.iter().any(standby)
}

/// Where one output may switch from one key to another: at every
/// `ticks`-th index at `rate`, the rate of its ticks, counted from index
/// 0. One tick for a grain. For audio, the fewest ticks that end on a
/// page boundary, so that neither key's last or first page is cut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Splice {
    pub output: u16,
    pub rate: Rate,
    pub ticks: u64,
}

/// The samples per channel of an audio page, the unit the merge switches
/// audio at.
pub const PAGE: u64 = 1024;

impl Splice {
    /// The splice of output `output`, whose ticks of `block` indices each
    /// run at `rate`: every tick for a grain, and for audio every
    /// `PAGE / gcd(PAGE, block)` ticks, the fewest that end on a page
    /// boundary counted from index 0.
    pub fn new(output: u16, rate: Rate, block: u64, audio: bool) -> Splice {
        let gcd = |mut a: u64, mut b: u64| {
            while b != 0 {
                (a, b) = (b, a % b);
            }
            a
        };
        let ticks = if audio { PAGE / gcd(PAGE, block) } else { 1 };
        Splice {
            output,
            rate,
            ticks,
        }
    }

    /// The index of the latest switch point at or before tick `index`.
    pub fn switch_at(&self, index: u64) -> u64 {
        index - index % self.ticks.max(1)
    }

    /// The first switch point at or after `t` and the next one, in ns:
    /// the first whole unit from there. `None` on overflow or with
    /// `ticks` 0.
    pub fn first_unit(&self, math: &impl IndexMath, t: u64) -> Option<(u64, u64)> {
        let at = math
            .first_index_from(self.rate, t)
            .checked_next_multiple_of(self.ticks)?;
        let next = at.checked_add(self.ticks)?;
        Some((math.time_of(self.rate, at), math.time_of(self.rate, next)))
    }
}

/// The start bound of a naming whose first whole units end at
/// `unit_end`: past it, D, w and the lead `l`, every counted replica has
/// seen whether the baseline commits. `None` on overflow.
pub fn start_bound(unit_end: u64, d: u64, w: u64, l: u64) -> Option<u64> {
    unit_end.checked_add(d)?.checked_add(w)?.checked_add(l)
}

/// The baseline in force, as the leader judges it.
#[derive(Clone, Copy, Debug)]
pub struct Current<'a> {
    pub named: &'a Named,
    /// It is silent, or another replica committed through on its silence.
    pub silent: bool,
    /// Its start bound lapsed while it committed nothing, or it withheld
    /// for a cause from its P.
    pub stalled: bool,
    /// How many engines the set has, those not heard yet included.
    pub engines: usize,
}

/// The leader's naming state.
#[derive(Default)]
pub struct Naming {
    named: Option<Named>,
    /// When the naming in flight is known lost, [`INFLIGHT`] past its
    /// apply point; `None` once it is in force.
    lost_at: Option<u64>,
    /// When a live voter last carried the baseline's key and versions.
    carried: Option<u64>,
    /// The naming in flight names the baseline in force again, which it
    /// equals before it is in force: it is in flight until known lost.
    again: bool,
    /// The namings in a row made while no engine heard committed.
    unheeded: u32,
}

impl Naming {
    /// How many times its lead the next naming applies past its floor: none
    /// for the first made while no engine heard commits, then 1, 3 and 7.
    /// With every engine in shadow only a naming its first engine learns in
    /// time ends that, and one that learned the last late would learn the
    /// next late too. None either while one of `candidates` commits.
    pub fn backoff(&self, candidates: &[Candidate]) -> u64 {
        match dark(candidates) {
            true => (1 << self.unheeded.min(3)) - 1,
            false => 0,
        }
    }

    /// The key of the naming in flight at `now`.
    pub fn in_flight(&self, now: u64) -> Option<[u8; 32]> {
        let named = self.named.as_ref()?;
        self.lost_at.filter(|&at| now < at).map(|_| named.key)
    }

    /// The naming to stamp at `now` for the apply point `apply`, if it
    /// differs from the baseline in force and none is in flight.
    /// `candidates` are the engine voters of the newest configuration;
    /// `current` is the baseline in force; `target` the digest of the
    /// revision a roll moves the engines to.
    pub fn name(
        &mut self,
        candidates: &[Candidate],
        current: Option<Current<'_>>,
        target: Option<u64>,
        apply: u64,
        now: u64,
    ) -> Option<Named> {
        if !self.again && current.is_some_and(|c| Some(c.named) == self.named.as_ref()) {
            self.lost_at = None;
        }
        if current.is_none() && candidates.len() <= 1 {
            return None;
        }
        let dark = dark(candidates);
        if !dark {
            self.unheeded = 0;
        }
        let target = self.target(candidates, current, target, now);
        // A keyless one is named only in a set where none reports a key,
        // so no naming carries a key nobody computes under.
        let keyed = candidates.iter().any(|c| c.key.is_some());
        let pool = {
            let mut pool: Vec<&Candidate> = candidates
                .iter()
                .filter(|c| c.eligible())
                .filter(|c| !keyed || c.key.is_some())
                .filter(|c| target.is_none_or(|t| c.of(t)))
                .collect();
            pool.sort_by_key(|c| c.rank());
            pool
        };
        let committing = |c: &&&Candidate| c.committing && !c.diverged;
        let mut again = false;
        let first = match current {
            None => pool
                .iter()
                .filter(committing)
                .find(|c| c.key.is_some())
                .or_else(|| pool.iter().find(committing))
                .or(pool.first()),
            Some(cur) if target == Some((cur.named.key, cur.named.versions)) => {
                let base = cur.named.order.first();
                let kept = pool
                    .iter()
                    .find(|c| Some(&c.id) == base)
                    .filter(|c| !c.diverged && !cur.silent && !cur.stalled);
                // A baseline that left, fell silent or stalled passes to an
                // engine that agreed with it on the last unit judged; one
                // that diverged passes by rank, as none agreed with it.
                let base_diverged = (candidates.iter()).any(|c| Some(&c.id) == base && c.diverged);
                // Nor does agreement count once nobody committed after two
                // namings: the baseline may diverge again after each.
                let any = base_diverged || dark && self.unheeded >= 2;
                // Nobody commits and the baseline will not: with no other
                // candidate it is named again, since only a naming newer
                // than a voter's withdrawal resumes it.
                again = kept.is_none() && dark;
                // The one on air by its rank keeps the output, so its
                // content does not change again with the naming.
                let on_air = || {
                    pool.iter()
                        .filter(|_| dark)
                        .find(|c| c.on_air && !c.diverged)
                };
                kept.or_else(on_air)
                    .or_else(|| {
                        let others =
                            (pool.iter()).filter(|c| Some(&c.id) != base && (any || !c.off_base));
                        let mut others = others.peekable();
                        let top = others.peek().copied();
                        others.find(committing).or(top)
                    })
                    .or_else(|| {
                        pool.iter()
                            .find(|c| Some(&c.id) == base && !c.diverged)
                            .filter(|_| again)
                    })
            }
            Some(_) => {
                (pool.iter().find(|c| c.stays())).or_else(|| pool.iter().find(|c| c.commits_yet()))
            }
        };
        // An engine only another voter hears commits on: one that does not
        // commit, named first beside it, would commit another state.
        let same_key = current.is_none_or(|c| target == Some((c.named.key, c.named.versions)));
        let resumes = first.is_some_and(|c| !c.committing);
        if same_key && resumes && candidates.iter().any(|c| c.unheard) {
            return None;
        }
        let named = match (first, current) {
            (Some(first), _) => {
                let mut order = vec![first.id];
                order.extend(pool.iter().map(|c| c.id).filter(|&id| id != first.id));
                Named {
                    order,
                    key: first.key.unwrap_or_default(),
                    versions: first.versions.unwrap_or_default(),
                }
            }
            // A baseline that left while every other engine of its key is
            // off base, none having agreed with it: the
            // set has none, and judges by strict majority alone until a
            // unit one agrees on names the next from that majority.
            (None, Some(cur))
                if target == Some((cur.named.key, cur.named.versions))
                    && (pool.iter()).any(|c| cur.named.order.first() != Some(&c.id)) =>
            {
                Named {
                    order: Vec::new(),
                    ..cur.named.clone()
                }
            }
            _ => return None,
        };
        let unchanged = Some(&named) == current.map(|c| c.named);
        if (unchanged && !again) || self.in_flight(now).is_some() {
            return None;
        }
        self.again = unchanged;
        self.unheeded += u32::from(dark);
        self.named = Some(named.clone());
        self.lost_at = Some(apply.saturating_add(INFLIGHT));
        Some(named)
    }

    /// The key and versions the next naming is for: `None`, any, while
    /// none is named.
    fn target(
        &mut self,
        candidates: &[Candidate],
        current: Option<Current<'_>>,
        revision: Option<u64>,
        now: u64,
    ) -> Option<([u8; 32], Versions)> {
        let Current {
            named: cur,
            silent,
            stalled,
            engines,
        } = current?;
        let carriers = candidates
            .iter()
            .any(|c| c.heard && c.key == Some(cur.key) && c.versions == Some(cur.versions));
        let carried = *self.carried.insert(match self.carried {
            Some(at) if !carriers => at,
            _ => now,
        });
        // The hand-over: another key at the roll's target revision, of
        // versions equal to or above the baseline's, once enough of its
        // replicas are ready.
        let need = need(engines);
        let ready = keys(candidates, |c| {
            c.revision.is_some()
                && c.revision == revision
                && c.key != Some(cur.key)
                && c.versions >= Some(cur.versions)
        });
        if let Some(((v, k), _)) = ready.iter().rev().find(|(_, n)| **n >= need) {
            return Some((*k, *v));
        }
        if let Some(next) = successor(candidates, cur.key, engines) {
            return Some(next);
        }
        let commits = candidates.iter().any(|c| c.heard && c.committing);
        if (silent || stalled)
            && !commits
            && let Some(other) = stand_in(candidates, cur.key)
        {
            return Some(other);
        }
        if now.saturating_sub(carried) < DEPARTED {
            return Some((cur.key, cur.versions));
        }
        let highest = candidates
            .iter()
            .filter(|c| c.eligible())
            .filter_map(|c| Some((c.versions?, c.key?)))
            .max();
        Some(highest.map_or((cur.key, cur.versions), |(v, k)| (k, v)))
    }
}

/// The rank of `id` under `order`: its position, or after every named
/// replica when not named or when it learned the naming late.
pub fn rank(order: &[NodeId], id: NodeId, late: bool) -> u8 {
    let last = order.len().min(u8::MAX as usize) as u8;
    match order.iter().position(|&n| n == id) {
        Some(at) if !late => at.min(u8::MAX as usize) as u8,
        _ => last,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const K1: [u8; 32] = [1; 32];
    const K2: [u8; 32] = [2; 32];
    const V1: Versions = Versions {
        content: 1,
        compute: 1,
        derivation: 1,
    };
    const V2: Versions = Versions { compute: 2, ..V1 };
    /// The revisions before and after a roll.
    const R1: u64 = 11;
    const R2: u64 = 12;
    const MS: u64 = 1_000_000;

    // Pods of two builds compare it within one roll, so it never changes.
    #[test]
    fn a_revisions_digest_is_the_start_of_its_sha256() {
        assert_eq!(revision_digest("abc"), 0xba78_16bf_8f01_cfea);
    }

    fn ready(id: NodeId) -> Candidate {
        Candidate {
            id,
            heard: true,
            clock_verified: true,
            built: true,
            ready: true,
            key: Some(K1),
            versions: Some(V1),
            revision: Some(R1),
            ..Candidate::default()
        }
    }

    fn committing(id: NodeId) -> Candidate {
        Candidate {
            committing: true,
            ..ready(id)
        }
    }

    fn newer(id: NodeId) -> Candidate {
        Candidate {
            key: Some(K2),
            versions: Some(V2),
            revision: Some(R2),
            ..ready(id)
        }
    }

    fn named(order: &[NodeId], key: [u8; 32], versions: Versions) -> Named {
        Named {
            order: order.to_vec(),
            key,
            versions,
        }
    }

    fn current(named: &Named) -> Current<'_> {
        Current {
            named,
            silent: false,
            stalled: false,
            engines: 3,
        }
    }

    // With every state in doubt one engine commits by its rank. Named, it
    // keeps the output, so the content does not change a second time. Any
    // other stays out beside it, so it is named however many namings brought
    // no commit before.
    #[test]
    fn an_engine_on_air_by_rank_is_named_in_place_of_a_lost_baseline() {
        let order = named(&[1, 2, 3], K1, V1);
        let lost = Current {
            silent: true,
            ..current(&order)
        };
        let on_air = Candidate {
            on_air: true,
            ..ready(3)
        };
        for (unheeded, first) in [(0, 3), (2, 3)] {
            let mut naming = Naming {
                unheeded,
                ..Naming::default()
            };
            let set = [ready(2), on_air];
            let n = naming.name(&set, Some(lost), None, 0, 0).unwrap();
            assert_eq!(n.order[0], first, "{unheeded} unheeded");
        }
        // One that commits on a state in no doubt goes before it.
        let set = [Candidate { id: 2, ..on_air }, committing(3)];
        let n = Naming::default().name(&set, Some(lost), None, 0, 0);
        assert_eq!(n.unwrap().order[0], 3);
    }

    #[test]
    fn only_heard_verified_built_replicas_are_named_and_the_order_ranks_them() {
        let unheard = Candidate {
            heard: false,
            ..ready(1)
        };
        let unverified = Candidate {
            clock_verified: false,
            ..ready(2)
        };
        let excluded = Candidate {
            excluded: true,
            ..ready(3)
        };
        let unbuilt = Candidate {
            built: false,
            ..ready(4)
        };
        let filling = Candidate {
            filling: true,
            ..ready(5)
        };
        let not_ready = Candidate {
            ready: false,
            ..ready(6)
        };
        let diverged = Candidate {
            diverged: true,
            ..ready(7)
        };
        let all = [
            filling,
            diverged,
            not_ready,
            ready(9),
            ready(8),
            unheard,
            unverified,
            excluded,
            unbuilt,
        ];
        assert_eq!(order(&all), [8, 9, 7, 6, 5]);
    }

    #[test]
    fn a_replica_not_named_or_named_late_ranks_after_every_named_one() {
        let order = [3, 1, 2];
        assert_eq!([rank(&order, 3, false), rank(&order, 2, false)], [0, 2]);
        assert_eq!(rank(&order, 3, true), 3);
        assert_eq!(rank(&order, 4, false), 3);
    }

    // An apply point off the grid starts the first unit at the next switch
    // point: the next grain, or for audio the next tick that starts a
    // page, here every 64 ticks of 48 samples at 48 kHz.
    #[test]
    fn the_first_unit_starts_at_the_switch_point_at_or_after_the_apply_point() {
        let math = mfdk_time::Harness;
        let video = Splice {
            output: 0,
            rate: Rate::new(50, 1).unwrap(),
            ticks: 1,
        };
        assert_eq!(video.first_unit(&math, 10 * MS), Some((20 * MS, 40 * MS)));
        assert_eq!(video.first_unit(&math, 20 * MS), Some((20 * MS, 40 * MS)));
        let audio = Splice {
            output: 1,
            rate: Rate::new(1000, 1).unwrap(),
            ticks: 64,
        };
        assert_eq!(audio.first_unit(&math, 1), Some((64 * MS, 128 * MS)));
        assert_eq!(Splice { ticks: 0, ..audio }.first_unit(&math, 1), None);
    }

    // An audio output switches every tick whose start is a page boundary:
    // 48 samples a tick, every 64th; 1000, every 128th; a whole page or
    // more, every tick. A grain output switches every tick.
    #[test]
    fn an_audio_output_switches_on_page_boundaries() {
        let rate = Rate::new(1000, 1).unwrap();
        let ticks = |block, audio| Splice::new(0, rate, block, audio).ticks;
        assert_eq!(
            [
                ticks(48, true),
                ticks(1000, true),
                ticks(1024, true),
                ticks(2048, true)
            ],
            [64, 128, 1, 1]
        );
        assert_eq!(ticks(48, false), 1);
        let audio = Splice::new(0, rate, 48, true);
        assert_eq!([audio.switch_at(130), audio.switch_at(128)], [128, 128]);
        assert_eq!(Splice::new(0, rate, 48, false).switch_at(130), 130);
    }

    #[test]
    fn the_start_bound_adds_d_w_and_the_lead_to_the_unit_end_and_refuses_overflow() {
        assert_eq!(start_bound(30, 3, 2, 5), Some(40));
        assert_eq!(start_bound(u64::MAX - 9, 3, 2, 5), None);
    }

    // A fresh incarnation draws a NodeId of its own, which can be the
    // lowest. Until a committed verdict agrees with it, it ranks after
    // every engine one agreed with and takes the baseline from none of
    // them, named afresh or in place of a lost baseline; once one agrees,
    // the lowest id goes first again.
    #[test]
    fn a_fresh_incarnation_ranks_after_verified_engines() {
        let running = Candidate {
            verified: true,
            ..committing(9)
        };
        let unverified = committing(1);
        let lost = named(&[5, 9, 1], K1, V1);
        let lost = Current {
            silent: true,
            ..current(&lost)
        };
        for (fresh, first) in [
            (unverified, 9),
            (
                Candidate {
                    verified: true,
                    ..unverified
                },
                1,
            ),
        ] {
            let set = [fresh, running];
            let afresh = Naming::default().name(&set, None, None, 0, 0);
            assert_eq!(afresh.map(|n| n.order[0]), Some(first), "{fresh:?}");
            let replaced = Naming::default().name(&set, Some(lost), None, 0, 0);
            assert_eq!(replaced.map(|n| n.order[0]), Some(first), "{fresh:?}");
        }
    }

    // The baseline 1 falls silent while 2, next by id, computes on an
    // input that differs: 2's hash did not equal 1's on the last unit
    // judged, so the baseline passes to 3, which agreed with 1. A diverged
    // baseline passes by rank as before, since none agreed with it.
    #[test]
    fn a_lost_baseline_passes_to_an_engine_that_agreed_with_it() {
        let agreed = |id| Candidate {
            verified: true,
            ..committing(id)
        };
        let two = Candidate {
            off_base: true,
            ..agreed(2)
        };
        let order = named(&[1, 2, 3], K1, V1);
        let silent = Current {
            silent: true,
            ..current(&order)
        };
        let set = [agreed(1), two, agreed(3)];
        let n = Naming::default().name(&set, Some(silent), None, 0, 0);
        assert_eq!(n.map(|n| n.order[0]), Some(3));
        let diverged = Candidate {
            diverged: true,
            ..agreed(1)
        };
        let set = [diverged, two, agreed(3)];
        let n = Naming::default().name(&set, Some(current(&order)), None, 0, 0);
        assert_eq!(n.map(|n| n.order[0]), Some(2));
    }

    // The baseline 1 falls silent while 2 and 3 are both off base: the set
    // keeps no silent baseline in force but names none. Once a unit a
    // strict majority agreed on clears 2 and 3, the next naming takes its
    // baseline from them.
    #[test]
    fn a_lost_baseline_none_agreed_with_leaves_the_set_without_one() {
        let off = |id| Candidate {
            verified: true,
            off_base: true,
            ..committing(id)
        };
        let order = named(&[1, 2, 3], K1, V1);
        let silent = Current {
            silent: true,
            ..current(&order)
        };
        let base = Candidate {
            off_base: false,
            ..off(1)
        };
        let none = Naming::default().name(&[base, off(2), off(3)], Some(silent), None, 0, 0);
        assert_eq!(none, Some(named(&[], K1, V1)));
        let none = none.unwrap();
        let agreed = |id| Candidate {
            off_base: false,
            ..off(id)
        };
        let set = [agreed(2), agreed(3)];
        let next = Naming::default().name(&set, Some(current(&none)), None, 0, 0);
        assert_eq!(next.map(|n| n.order[0]), Some(2));
    }

    #[test]
    fn a_sole_voter_commits_unnamed() {
        assert_eq!(
            Naming::default().name(&[committing(1)], None, None, 0, 0),
            None
        );
    }

    #[test]
    fn with_none_committing_the_top_candidate_is_named_with_its_key() {
        let not_ready = Candidate {
            ready: false,
            ..ready(1)
        };
        let n = Naming::default().name(&[not_ready, ready(3), ready(2)], None, None, 0, 0);
        assert_eq!(n, Some(named(&[2, 3, 1], K1, V1)));
    }

    #[test]
    fn with_none_named_a_committing_replica_that_reports_a_key_is_named() {
        let keyless = Candidate {
            key: None,
            ..committing(1)
        };
        let n = Naming::default().name(&[keyless, ready(2), committing(3)], None, None, 0, 0);
        assert_eq!(n.map(|n| n.order), Some(vec![3, 2]));
        let none = Candidate {
            key: None,
            ..ready(1)
        };
        let n = Naming::default().name(&[none, keyless_of(2)], None, None, 0, 0);
        assert_eq!(n.map(|n| n.order), Some(vec![2, 1]), "any when none does");
    }

    // A naming carries its first's key. A keyless replica in a set where
    // another reports a key is not named, first or later, with or without
    // a naming in force, so no naming carries the key [0; 32] that every
    // keyed replica would then mismatch.
    #[test]
    fn a_keyless_replica_beside_a_keyed_one_is_not_named() {
        let mixed = [keyless_of(1), ready(2), keyless_of(3)];
        let first = Naming::default().name(&mixed, None, None, 0, 0).unwrap();
        assert_eq!(first, named(&[2], K1, V1));
        let base = named(&[1, 2], K1, V1);
        let stalled = Current {
            stalled: true,
            ..current(&base)
        };
        let to = Naming::default().name(&mixed, Some(stalled), None, 0, 0);
        assert_eq!(to, Some(named(&[2], K1, V1)));
    }

    fn keyless_of(id: NodeId) -> Candidate {
        Candidate {
            key: None,
            ..committing(id)
        }
    }

    // A replica that reports no key differs from no naming's key, as in
    // the contact core, so a naming of keyless replicas is followed by
    // another when its baseline stalls.
    #[test]
    fn keyless_replicas_are_of_the_key_their_naming_carries() {
        let keyless = |id| Candidate {
            versions: None,
            ..keyless_of(id)
        };
        let both = [keyless(1), keyless(2)];
        let first = Naming::default().name(&both, None, None, 0, 0).unwrap();
        assert_eq!(first, named(&[1, 2], [0; 32], Versions::default()));
        let stalled = Current {
            stalled: true,
            ..current(&first)
        };
        let to = Naming::default().name(&both, Some(stalled), None, 0, 0);
        assert_eq!(to.map(|n| n.order), Some(vec![2, 1]));
    }

    #[test]
    fn a_baseline_that_commits_is_kept_and_one_that_stops_is_renamed() {
        let all = [committing(1), committing(2), committing(3)];
        let base = named(&[1, 2, 3], K1, V1);
        let mut n = Naming::default();
        assert_eq!(n.name(&all, Some(current(&base)), None, 0, 0), None, "kept");
        for stop in [
            Current {
                silent: true,
                ..current(&base)
            },
            Current {
                stalled: true,
                ..current(&base)
            },
        ] {
            let mut n = Naming::default();
            let to = n.name(&all, Some(stop), None, 0, 0).map(|n| n.order);
            assert_eq!(to, Some(vec![2, 1, 3]));
        }
        let diverged = Candidate {
            diverged: true,
            ..committing(1)
        };
        let to = Naming::default().name(
            &[diverged, ready(2), committing(3)],
            Some(current(&base)),
            None,
            0,
            0,
        );
        assert_eq!(
            to.map(|n| n.order),
            Some(vec![3, 2, 1]),
            "a committing one first"
        );
        let gone = Naming::default().name(&[ready(2), ready(3)], Some(current(&base)), None, 0, 0);
        assert_eq!(gone.map(|n| n.order), Some(vec![2, 3]), "the top candidate");
    }

    // A naming is in flight until it is in force, however long its lead:
    // the leader names nothing else before its apply point, and names
    // again only once it is known lost, INFLIGHT past that point.
    #[test]
    fn one_naming_is_in_flight_until_it_is_in_force_or_known_lost() {
        let base = named(&[1, 2, 3], K1, V1);
        let stalled = Current {
            stalled: true,
            ..current(&base)
        };
        let all = [committing(1), committing(2), committing(3)];
        let lead = 4 * INFLIGHT;
        let mut n = Naming::default();
        let first = n.name(&all, Some(stalled), None, lead, 0).unwrap();
        assert_eq!(first.order, [2, 1, 3]);
        let quiet = [committing(1), ready(2), committing(3)];
        for now in [INFLIGHT, lead - 1, lead + INFLIGHT - 1] {
            let again = n.name(&quiet, Some(stalled), None, now + lead, now);
            assert_eq!(again, None, "in flight at {now}");
        }
        let lost = lead + INFLIGHT;
        let again = n.name(&quiet, Some(stalled), None, lost + lead, lost);
        let again = again.expect("lost, so named again");
        assert_eq!(again.order, [3, 1, 2]);
        // In force: the next naming may follow at once.
        let renamed = Current {
            stalled: true,
            ..current(&again)
        };
        let next = n
            .name(&quiet, Some(renamed), None, lost + 2 * lead, lost + 1)
            .map(|n| n.order);
        assert_eq!(next, Some(vec![1, 2, 3]));
        assert_eq!(
            n.name(&[], Some(renamed), None, 9 * lead, 9 * INFLIGHT),
            None,
            "nobody to name"
        );
    }

    // With nobody committing, a stalled baseline that is the only
    // candidate is named again, unchanged, since only a naming newer than
    // its withdrawal resumes it. Not while one commits, nor while the
    // baseline is about to.
    #[test]
    fn with_nobody_committing_a_stalled_sole_baseline_is_named_again() {
        let base = named(&[1], K1, V1);
        let stalled = Current {
            stalled: true,
            ..current(&base)
        };
        let again = Naming::default().name(&[ready(1)], Some(stalled), None, 0, 0);
        assert_eq!(again, Some(base.clone()));
        let elsewhere = Candidate {
            clock_verified: false,
            ..committing(2)
        };
        let committed = Naming::default().name(&[ready(1), elsewhere], Some(stalled), None, 0, 0);
        assert_eq!(committed, None, "one commits");
        let silent = Candidate {
            heard: false,
            ..committing(2)
        };
        let again = Naming::default().name(&[ready(1), silent], Some(stalled), None, 0, 0);
        assert_eq!(again, Some(base.clone()), "its last report says committing");
        let kept = Naming::default().name(&[ready(1)], Some(current(&base)), None, 0, 0);
        assert_eq!(kept, None, "about to commit");
        let other = Naming::default().name(&[ready(1), ready(2)], Some(stalled), None, 0, 0);
        assert_eq!(other.map(|n| n.order), Some(vec![2, 1]), "another first");
    }

    // The leader 1 withdrew and holds 2 silent, but hears from another voter
    // that 2 commits. It names no engine that does not commit, not 1 again
    // and not 1 in place of 2, until 2 stops; one that commits it does name.
    #[test]
    fn an_engine_heard_to_commit_through_another_voter_holds_a_naming_back() {
        let two = |unheard| Candidate {
            heard: false,
            unheard,
            ..committing(2)
        };
        for order in [[1, 2], [2, 1]] {
            let base = named(&order, K1, V1);
            let lost = Current {
                stalled: true,
                silent: order[0] == 2,
                ..current(&base)
            };
            for (set, first) in [
                ([ready(1), two(true)], None),
                ([ready(1), two(false)], Some(1)),
                ([committing(3), two(true)], Some(3)),
            ] {
                let to = Naming::default().name(&set, Some(lost), None, 0, 0);
                assert_eq!(to.map(|n| n.order[0]), first, "{order:?} {set:?}");
            }
        }
        // A roll to another key hands over all the same.
        let base = named(&[2, 1], K1, V1);
        let two_engines = Current {
            engines: 2,
            ..current(&base)
        };
        let set = [newer(3), two(true)];
        let to = Naming::default().name(&set, Some(two_engines), Some(R2), 0, 0);
        assert_eq!(to, Some(named(&[3], K2, V2)));
    }

    // The baseline 1 stalls without diverging while 2 and 3 are off base
    // and nobody commits: neither agreed with it, so neither takes over,
    // and 1 is named again rather than the set left without a baseline,
    // since only a naming newer than its withdrawal resumes it.
    #[test]
    fn with_nobody_committing_a_stalled_base_beside_off_base_ones_is_named_again() {
        let off = |id| Candidate {
            off_base: true,
            ..ready(id)
        };
        let order = named(&[1, 2, 3], K1, V1);
        let stalled = Current {
            stalled: true,
            ..current(&order)
        };
        let set = [ready(1), off(2), off(3)];
        let again = Naming::default().name(&set, Some(stalled), None, 0, 0);
        assert_eq!(again, Some(order));
    }

    // A baseline that commits after none of its namings, as one that diverges
    // again after each, passes to an off-base candidate at the third.
    #[test]
    fn a_baseline_named_again_in_vain_passes_to_an_off_base_one() {
        let off = |id| Candidate {
            off_base: true,
            ..ready(id)
        };
        let order = named(&[1, 2, 3], K1, V1);
        let stalled = Current {
            stalled: true,
            ..current(&order)
        };
        let set = [ready(1), off(2), off(3)];
        let mut n = Naming::default();
        for (k, first) in (1..).zip([1, 1, 2]) {
            let now = 2 * k * INFLIGHT;
            let to = n.name(&set, Some(stalled), None, now, now).unwrap();
            assert_eq!(to.order[0], first, "naming {k}");
        }
    }

    // A wedged baseline that ranks top, heard but processing nothing, does
    // not starve a working candidate: with nobody committing the other
    // is named first, kept once it commits, and named first again each
    // time it is lost; the wedged one is never named first while another
    // is eligible.
    #[test]
    fn a_wedged_top_baseline_does_not_starve_a_working_one() {
        let base = named(&[1, 2], K1, V1);
        let stalled = |named| Current {
            stalled: true,
            ..current(named)
        };
        let mut n = Naming::default();
        let to = n.name(&[ready(1), ready(2)], Some(stalled(&base)), None, 0, 0);
        let to = to.expect("named");
        assert_eq!(to.order, [2, 1]);
        let kept = n.name(&[ready(1), committing(2)], Some(current(&to)), None, 1, 1);
        assert_eq!(kept, None, "kept");
        for k in 1..6 {
            let now = 2 * k * INFLIGHT;
            let again = n.name(&[ready(1), ready(2)], Some(stalled(&base)), None, now, now);
            assert_eq!(again.map(|n| n.order), Some(vec![2, 1]), "at {now}");
        }
    }

    // Each naming made while nobody commits applies later than the one
    // before it, up to a bound, and one commit seen starts over.
    #[test]
    fn a_naming_nobody_heeds_is_followed_by_one_with_a_longer_lead() {
        let base = named(&[1], K1, V1);
        let stalled = Current {
            stalled: true,
            ..current(&base)
        };
        let mut n = Naming::default();
        for (k, leads) in (1..).zip([0, 1, 3, 7, 7]) {
            assert_eq!(n.backoff(&[ready(1)]), leads);
            let now = 2 * k * INFLIGHT;
            assert!(n.name(&[ready(1)], Some(stalled), None, now, now).is_some());
        }
        assert_eq!(n.backoff(&[committing(1)]), 0, "at once");
        let now = 20 * INFLIGHT;
        let heard = [ready(1), committing(2)];
        assert!(n.name(&heard, Some(stalled), None, now, now).is_some());
        assert_eq!(n.backoff(&[ready(1)]), 0);
    }

    // A naming of the baseline again equals the one in force from the
    // start, so it is in flight until INFLIGHT past its apply point and
    // only then named once more.
    #[test]
    fn a_naming_of_the_baseline_again_is_in_flight_until_known_lost() {
        let base = named(&[1], K1, V1);
        let stalled = Current {
            stalled: true,
            ..current(&base)
        };
        let mut n = Naming::default();
        let apply = 4 * INFLIGHT;
        assert!(n.name(&[ready(1)], Some(stalled), None, apply, 0).is_some());
        for now in [1, apply, apply + INFLIGHT - 1] {
            let again = n.name(&[ready(1)], Some(stalled), None, now + apply, now);
            assert_eq!(again, None, "in flight at {now}");
        }
        let lost = apply + INFLIGHT;
        let again = n.name(&[ready(1)], Some(stalled), None, lost + apply, lost);
        assert_eq!(again, Some(base));
    }

    #[test]
    fn a_ready_replica_at_the_target_of_higher_versions_takes_over_with_its_key_alone() {
        // Two engines beside a witness: one ready replica is all there is.
        let base = named(&[1], K1, V1);
        let two = Current {
            engines: 2,
            ..current(&base)
        };
        let not_ready = Candidate {
            ready: false,
            ..newer(3)
        };
        let to = |set: &[Candidate], cur, target| {
            let n = Naming::default().name(set, Some(cur), target, 0, 0);
            n.map(|n| (n.order, n.key))
        };
        let k1 = |order: &[NodeId]| Some((order.to_vec(), K1));
        assert_eq!(to(&[committing(1), not_ready], two, Some(R2)), None);
        assert_eq!(to(&[committing(1), newer(3)], two, None), None, "no target");
        let taken = to(&[committing(1), newer(3)], two, Some(R2));
        assert_eq!(taken, Some((vec![3], K2)));
        // From three engines on two of the new key must be ready, so that
        // one that turns out not to commit is not the only one.
        let base = named(&[1, 2], K1, V1);
        let one = [committing(1), committing(2), newer(3)];
        assert_eq!(to(&one, current(&base), Some(R2)), None);
        let both = [committing(1), newer(2), newer(3)];
        let taken = to(&both, current(&base), Some(R2));
        assert_eq!(taken, Some((vec![2, 3], K2)));
        let base = named(&[1, 2, 4, 5], K1, V1);
        let five = [
            committing(1),
            committing(2),
            committing(4),
            committing(5),
            newer(3),
        ];
        let cur = Current {
            engines: 5,
            ..current(&base)
        };
        assert_eq!(to(&five, cur, Some(R2)), None);
        // The replacement of the fifth is not heard yet: it counts too.
        let four = [five[0], five[1], five[2], five[4]];
        assert_eq!(
            to(&four, cur, Some(R2)),
            k1(&[1, 2, 4]),
            "one of four heard"
        );
        let five = [
            committing(1),
            committing(2),
            committing(4),
            newer(5),
            newer(3),
        ];
        assert_eq!(to(&five, cur, Some(R2)), Some((vec![3, 5], K2)));
    }

    // A roll that changes the key but no version: each old replica is
    // replaced by one of the new key at the target revision. The second
    // ready one has the new key named, so its naming is in force before
    // the last old replica leaves, and an old one never takes the baseline
    // back.
    #[test]
    fn an_equal_versions_roll_names_the_new_key_before_the_last_old_replica_leaves() {
        let k2 = |id| Candidate {
            key: Some(K2),
            revision: Some(R2),
            ..ready(id)
        };
        let base = named(&[1, 2], K1, V1);
        let mut n = Naming::default();
        let step = [committing(1), committing(2), k2(13)];
        assert_eq!(n.name(&step, Some(current(&base)), Some(R2), 0, 0), None);
        let base = named(&[1], K1, V1);
        let joining = Candidate {
            ready: false,
            ..k2(12)
        };
        let step = [committing(1), joining, k2(13)];
        assert_eq!(n.name(&step, Some(current(&base)), Some(R2), 0, 0), None);
        let step = [committing(1), k2(12), k2(13)];
        let to = n.name(&step, Some(current(&base)), Some(R2), 0, MS);
        let handed = named(&[12, 13], K2, V1);
        assert_eq!(to, Some(handed.clone()));
        // The roll goes on: every later naming keeps the new key first.
        let mut in_force = handed;
        let rest: [&[Candidate]; 2] = [&[committing(1), k2(12), k2(13)], &[k2(11), k2(12), k2(13)]];
        for (i, step) in rest.iter().enumerate() {
            let now = (i as u64 + 2) * DEPARTED;
            if let Some(next) = n.name(step, Some(current(&in_force)), Some(R2), 0, now) {
                assert_eq!((next.order[0], next.key), (12, K2), "{i}");
                in_force = next;
            }
        }
        assert_eq!(in_force, named(&[12, 11, 13], K2, V1));
    }

    // A set without a baseline, which can neither stall nor fall silent,
    // loses every replica of its key: a ready one of another is named once
    // that lasted DEPARTED.
    #[test]
    fn a_key_without_a_baseline_passes_on_after_departed() {
        let base = named(&[], K1, V1);
        let gone = current(&base);
        let k2 = |id| Candidate {
            key: Some(K2),
            ..ready(id)
        };
        let mut n = Naming::default();
        let left = [k2(2), k2(3)];
        assert_eq!(n.name(&left, Some(gone), None, 0, 0), None);
        assert_eq!(n.name(&left, Some(gone), None, 0, DEPARTED - 1), None);
        let to = n.name(&left, Some(gone), None, 0, DEPARTED);
        assert_eq!(to, Some(named(&[2, 3], K2, V1)));
    }

    // The last ready replica of the baseline's key departs: the output
    // passes at once to the ready ones of another key, of lower versions
    // and with no target known, and not to one that is not ready or
    // departs too. While one of its key stays, or none could follow, the
    // key stays.
    #[test]
    fn the_last_ready_replica_of_a_key_passes_the_output_on_as_it_departs() {
        let base = named(&[3], K2, V2);
        let to = |set: &[Candidate]| {
            let n = Naming::default().name(set, Some(current(&base)), None, 0, 0);
            n.map(|n| (n.order, n.key))
        };
        let gone = |c| Candidate {
            departing: true,
            ..c
        };
        let unready = |c| Candidate { ready: false, ..c };
        let last = gone(newer(3));
        assert_eq!(to(&[ready(1), ready(2), newer(3)]), None, "none departs");
        let all = [ready(1), unready(ready(2)), last];
        assert_eq!(to(&all), Some((vec![1, 2], K1)));
        assert_eq!(to(&[ready(1), newer(2), last]), Some((vec![3, 2], K2)));
        let joining = [ready(1), unready(newer(2)), last];
        assert_eq!(to(&joining), Some((vec![1], K1)), "the other of its key");
        let none = [gone(ready(1)), unready(ready(2)), last];
        assert_eq!(successor(&none, K2, 3), None);
        // It may commit yet: the baseline's silence decides, not this.
        let unheard = Candidate {
            heard: false,
            ..last
        };
        assert_eq!(to(&[ready(1), ready(2), unheard]), None, "out of contact");
    }

    // Of two keys that could follow, from three engines on one with two
    // ready replicas goes before one with a single one, then the highest
    // versions.
    #[test]
    fn the_output_passes_to_a_key_with_two_ready_replicas_first() {
        let k3 = |id| Candidate {
            key: Some([3; 32]),
            versions: Some(Versions { compute: 3, ..V1 }),
            ..ready(id)
        };
        let last = Candidate {
            departing: true,
            ..newer(5)
        };
        let of = |set: &[Candidate]| successor(set, K2, 5).map(|(k, _)| k[0]);
        assert_eq!(of(&[ready(1), ready(2), ready(3), k3(4), last]), Some(1));
        assert_eq!(of(&[ready(1), ready(2), k3(3), k3(4), last]), Some(3));
        assert_eq!(of(&[ready(1), k3(4), last]), Some(3));
    }

    // The last ready replica of the key in force departs, and the one of
    // another key is not ready. The departure waits for it only where it
    // could commit once it is ready again.
    #[test]
    fn a_departure_awaits_only_an_engine_that_could_commit_again() {
        let last = Candidate {
            departing: true,
            ..newer(3)
        };
        let lapsed = Candidate {
            ready: false,
            ..ready(1)
        };
        let awaits = |c| awaits_successor(&[c, last], K2, |_| true);
        assert!(awaits(lapsed));
        assert!(!awaits_successor(&[lapsed, last], K2, |_| false), "gone");
        let never = [
            ("of the same key", newer(1)),
            ("unbuilt", ready(1)),
            ("excluded", ready(1)),
            ("diverged", ready(1)),
            ("departing", ready(1)),
        ];
        for (what, c) in never {
            let c = Candidate {
                ready: false,
                built: what != "unbuilt",
                excluded: what == "excluded",
                diverged: what == "diverged",
                departing: what == "departing",
                ..c
            };
            assert!(!awaits(c), "{what}");
        }
    }

    /// The baseline in force stalled: it, and all of its key, commit nothing.
    fn stalled(named: &Named) -> Current<'_> {
        Current {
            stalled: true,
            ..current(named)
        }
    }

    // The new key took the output over and commits nothing, its replicas
    // heard and ready, or diverged, or gone: the output goes back at once to
    // the replicas that could commit, of lower versions too and one that
    // departs last of all. Not while one of the key in force commits.
    #[test]
    fn a_key_that_commits_nothing_gives_the_output_back() {
        let base = named(&[3], K2, V2);
        let to = |set: &[Candidate], cur| {
            let n = Naming::default().name(set, Some(cur), Some(R2), 0, 0);
            n.map(|n| (n.order, n.key))
        };
        let gone = |c| Candidate {
            departing: true,
            ready: false,
            ..c
        };
        let diverged = Candidate {
            diverged: true,
            ..newer(3)
        };
        let silent = Current {
            silent: true,
            ..current(&base)
        };
        let back = |order: &[NodeId]| Some((order.to_vec(), K1));
        let shadow = [ready(1), ready(2), newer(3)];
        assert_eq!(to(&shadow, stalled(&base)), back(&[1, 2]));
        assert_eq!(to(&[ready(1), diverged], stalled(&base)), back(&[1]));
        assert_eq!(to(&[ready(1), ready(2)], silent), back(&[1, 2]));
        assert_eq!(to(&[gone(ready(1)), diverged], stalled(&base)), back(&[1]));
        let stays = [gone(ready(1)), ready(2), diverged];
        assert_eq!(to(&stays, stalled(&base)).unwrap().0[0], 2);
        // One that stays goes first, also where the departing one still
        // reports itself ready, and where another key has more replicas.
        let leaves = |c| Candidate {
            departing: true,
            ..c
        };
        let stays = [leaves(ready(1)), ready(2), diverged];
        assert_eq!(to(&stays, stalled(&base)).unwrap().0[0], 2);
        let k3 = |id| Candidate {
            key: Some([3; 32]),
            versions: Some(Versions { compute: 3, ..V1 }),
            ..gone(ready(id))
        };
        let more = [ready(1), k3(2), k3(4), diverged];
        assert_eq!(to(&more, stalled(&base)), back(&[1]));
        assert_eq!(to(&shadow, current(&base)), None, "about to commit");
        let runs = Candidate {
            committing: true,
            ..newer(4)
        };
        let named = to(&[ready(1), ready(2), newer(3), runs], stalled(&base));
        assert_eq!(named, Some((vec![4, 3], K2)), "another of its key does");
    }

    // The roll's target is unknown, or lower: while a replica of the key in
    // force commits, a ready one of lower versions takes nothing over.
    #[test]
    fn lower_versions_take_nothing_over_while_the_key_in_force_is_carried() {
        let base = named(&[3], K2, V2);
        let set = [ready(1), ready(2), newer(3)];
        for target in [None, Some(R1)] {
            let to = Naming::default().name(&set, Some(current(&base)), target, 0, 0);
            assert_eq!(to, None);
        }
    }
}
