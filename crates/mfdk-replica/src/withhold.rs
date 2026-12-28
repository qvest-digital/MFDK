//! Per output and tick: commit or withhold.
//!
//! A tick commits no earlier than `due + K`, once it passed the fence and
//! nothing degraded it. A degraded tick is held: it commits through once
//! every other engine voter gave evidence ([`Contact::evidence`]), and is
//! withheld when another committed other content, or at the end of the
//! hold, `due + K + D + w`. A tick not fenced by its commit bound
//! `due + K + D` is withheld. Every withheld tick withdraws the replica on
//! every output; withdrawn, it commits only through on evidence until it
//! resumes: after a whole unit that started past its last withheld tick
//! hashes equal to every peer that committed it
//! ([`Contact::unit_resume`]), or where a committed rank order names it.
//! A unit that hashes otherwise diverges it. A unit decided before any
//! peer that committed it reported it is compared again as their reports
//! arrive ([`Contact::await_unit`]): a tick in shadow is decided at once.
//! Ticks are decided in order, and while one waits the later ones that
//! would be held are reported held already ([`hold_ahead`]).
//! While an engine that is not silent gives no evidence, none of a
//! withdrawn voter waits past the due time of the tick the next naming
//! applies at.
//!
//! A digest covers what a tick read, not the state it ran on. A voter of a
//! component that carries state, which withheld a tick with a digest, a
//! `Suspect` one, one a peer committed under another digest, one it read
//! before it installed a snapshot, or one its runtime names
//! ([`Contact::missed`]), therefore holds its ticks under a digest no peer
//! has ([`Contact::apart`]) until it resumes: it commits through by rank
//! alone, never beside a peer that commits, and goes into shadow once it
//! sees one that did. So does a voter withdrawn for any cause since a rank
//! order names another first ([`Contact::named_other_from`]): that one
//! resumes unverified, unless it hears a peer commit
//! ([`Contact::leaves_naming`]). A tick it held ahead before then went out under a
//! digest its peers may share, so it withholds that one.
//!
//! ```text
//! fenced --(passed, not degraded)--> committed
//! fenced --(passed, degraded)------> held --(evidence)--> committed through
//!                                         --(other digest committed,
//!                                            committed on its silence,
//!                                            end of the hold)--> withheld
//! fenced --(commit bound)----------> withheld
//! ```
//!
//! A replica whose compatibility key differs from the baseline's
//! withholds every tick of an output from the output's first switch point
//! at or after the naming's apply point ([`Computed::boundary`]), so one
//! key's last unit and the next key's first are whole. It decides such a
//! tick as any other and withholds it where it would commit: the key
//! alone does not withdraw it, since it computed under another key, not
//! wrongly, but every other cause does. Nor does it compare its units
//! while mismatched, since its content is not the committed key's. A
//! naming of its own key that names it first lets it commit from that
//! output's switch point; one that names another first puts it in shadow
//! ([`Contact::shadow`]), so it commits again only from a unit equal to
//! the committed one.
//!
//! A voter whose own `Departure` committed withholds every tick from its
//! apply point A on, so it writes until A and its merges read it skipped
//! from there.
//!
//! A tick first looked at past its commit bound is withheld even if it
//! passed the fence: the bound is what lets the others count on it. A
//! replica whose clock is not verified withholds every tick it decides
//! meanwhile: clock accuracy decides when it writes, never what. A tick
//! whose content was read before the voter installed a snapshot is withheld
//! too, and its unit compared with none ([`Contact::outdated`]). A tick
//! halted for a fault in the function's code is withheld at once, and
//! withdraws the replica as every other cause does. So is a tick that may
//! not commit through, once past the fence: no evidence commits it. A held
//! tick keeps the digest it was held with. A tick computed from a state a
//! committed decision contradicted ([`Commands::diverged`]) diverges the
//! voter ([`Contact::diverge`]), which from then withholds every tick it
//! has not decided yet.
//!
//! [`Commands::diverged`]: crate::timeline::Commands::diverged

use crate::contact::{Contact, Evidence, Tick, Timing};
use crate::report::{Ids, Kind};
use crate::verify::Resume;

/// What the caller knows of a tick it computed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Computed {
    pub tick: Tick,
    /// The compute allowance K, in ns.
    pub k: u64,
    /// A digest of the inputs whose read failed or that repeat a grain, and
    /// of the entries applied without their build; 0 when none. With the
    /// commands `reduce` faulted on, as [`Commands::digest`] adds them.
    ///
    /// [`Commands::digest`]: crate::timeline::Commands::digest
    pub digest: u64,
    /// What the tick was read with ([`Commands::read_at`]).
    ///
    /// [`Commands::read_at`]: crate::timeline::Commands::read_at
    pub read: u64,
    /// False for a `Suspect` result or an output missing its writer,
    /// pipeline, encoder or model: such a tick never commits through,
    /// since equal digests of nothing prove nothing.
    pub may_commit_through: bool,
    /// This replica's rank for the tick; 0 ranks first.
    pub rank: u8,
    /// Processing halts at the tick for a fault in the function's code,
    /// as [`Commands::halts`] reads: it was not computed.
    ///
    /// [`Commands::halts`]: crate::timeline::Commands::halts
    pub halted: bool,
    /// The state the tick was computed from diverged, as
    /// [`Commands::diverged`] reads when the tick is stepped.
    ///
    /// [`Commands::diverged`]: crate::timeline::Commands::diverged
    pub diverged: bool,
    /// This replica's clock is verified, as [`Contact::clock_verified`]
    /// reads at the call: within g of a majority, and not fenced by a
    /// clock step since.
    pub clock_verified: bool,
    /// The newest unit of its output the tick completes, `None` when it
    /// completes none.
    pub unit: Option<Unit>,
    /// The start of the latest tick of its output, this one or an earlier
    /// one, where the output may switch keys
    /// ([`crate::baseline::Splice`]): the tick's own start for a grain.
    pub boundary: u64,
}

/// A unit of an output: a grain, numbered by its tick, or an audio page of
/// 1024 samples, numbered by its page index, so a tick that completes two
/// pages completes two units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unit {
    pub index: u64,
    /// The start of the tick that holds the unit's first sample: the
    /// grain's own tick for a grain.
    pub start: u64,
}

impl Unit {
    pub fn at(index: u64, start: u64) -> Unit {
        Unit { index, start }
    }
}

/// What became of a tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Committed,
    /// Committed through on evidence, counting these voters' silence.
    Through(Ids),
    Withheld,
}

/// Which branch of [`step`] decided a tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Branch {
    /// Withheld: the voter departed by the tick's start.
    Departed,
    /// Withheld: another voter committed the tick through on this one's
    /// silence.
    Named,
    /// Withheld: the voter's state diverged.
    Diverged,
    /// Withheld in shadow.
    Shadow,
    /// Withheld: read before the voter installed a snapshot.
    Outdated,
    /// Withheld: the voter's clock is unverified, the tick halted, it may not
    /// commit through, or it was held before the voter missed an earlier one
    /// ([`Contact::missed`]).
    Unproven,
    /// Withheld: first looked at past its commit bound.
    Late,
    /// Committed: in time, with nothing unresolved, by a voter not
    /// withdrawn before it.
    Committed,
    /// Committed through on evidence.
    Through,
    /// Withheld on evidence.
    Evidence,
    /// Withheld: no evidence by the hold end, or, withdrawn, by the due time
    /// of the tick the next naming applies at.
    Expired,
    /// Withheld: committed but for its key or version.
    Mismatch,
    /// Withheld: before the tick from which the voter's memory is the
    /// function's initial one ([`Contact::ask_reset`]).
    Reset,
}

impl Branch {
    pub fn as_str(self) -> &'static str {
        match self {
            Branch::Departed => "departed",
            Branch::Named => "named",
            Branch::Diverged => "diverged",
            Branch::Shadow => "shadow",
            Branch::Outdated => "outdated",
            Branch::Unproven => "unproven",
            Branch::Late => "late",
            Branch::Committed => "committed",
            Branch::Through => "through",
            Branch::Evidence => "evidence",
            Branch::Expired => "expired",
            Branch::Mismatch => "mismatch",
            Branch::Reset => "reset",
        }
    }
}

/// The hold cap of a tick due at `due` with compute allowance `k`, under
/// the `timing` in force at its start: its hold end `due + K + D + w`,
/// kept by the clock offset `2g`. [`step`] keeps the tick's status in the
/// reports until then, so past it on the leader's clock every voter has
/// held or withheld the tick.
pub fn hold_cap(timing: &Timing, due: u64, k: u64) -> u64 {
    due + k + timing.d + timing.w + 2 * timing.g
}

/// What degrades `c` at `now`, with what the tick was read with and this
/// voter's key: 0 when nothing does.
fn degraded(contact: &Contact, c: &Computed, now: u64) -> u64 {
    match c.digest == 0 && !contact.in_doubt(c.tick.start, now) {
        true => 0,
        false => contact.keyed(crate::contact::mix(
            crate::contact::mix(0, c.digest),
            c.read,
        )),
    }
}

/// Why the voter withholds `c` whatever the others' statuses say.
fn cause(contact: &Contact, c: &Computed, now: u64) -> Option<Branch> {
    let t = &c.tick;
    let departed = matches!(contact.departure(), Some((a, true)) if a <= t.start);
    // Held ahead before the voter knew its state may be wrong, the tick was
    // reported under a digest a peer may have committed it on.
    let unmarked = contact.apart() != 0 && contact.held_apart(t) == Some(0);
    let unproven = !c.clock_verified || c.halted || unmarked;
    let causes = [
        (departed, Branch::Departed),
        (contact.named_at(t), Branch::Named),
        (contact.diverged(), Branch::Diverged),
        (contact.shadowed(now), Branch::Shadow),
        (contact.outdated(t.start), Branch::Outdated),
        (unproven, Branch::Unproven),
        (contact.resets_after(t.start), Branch::Reset),
    ];
    causes.into_iter().find(|(w, _)| *w).map(|(_, b)| b)
}

/// Whether `c`, degraded by `digest`, commits without evidence.
fn clean(contact: &Contact, c: &Computed, digest: u64) -> bool {
    digest == 0 && c.may_commit_through && contact.withdrawn().is_none_or(|w| w > c.tick.start)
}

/// Reports `c` held at `now` while an earlier tick of its output still
/// waits, where [`step`] would hold it: so the others have its status by
/// its turn, and ticks shorter than a report's round trip do not queue up
/// behind each other. A tick held commits through or not at all, with the
/// digest and rank it was first held with, so the status stays true
/// whatever the earlier tick's decision does. One that would crowd another
/// tick's status out of the reports waits for its turn.
pub fn hold_ahead(contact: &mut Contact, c: &Computed, now: u64) {
    let t = &c.tick;
    let timing = contact.timing(t.start);
    let from = t.due + c.k;
    if !(from..from + timing.d).contains(&now)
        || c.diverged
        || contact.held(t).is_some()
        || cause(contact, c, now).is_some()
        || !contact.passed(t.start, t.end, t.due, now)
    {
        return;
    }
    let digest = degraded(contact, c, now) ^ contact.apart();
    if !clean(contact, c, digest) && contact.reports_held(t, digest, c.rank) {
        let until = hold_cap(&timing, t.due, c.k);
        contact.set_status(t, Kind::Held, digest, c.rank, Ids::new(), until);
    }
}

/// Whether [`step`], by `branch` at `now`, withheld `c` for the voter's key
/// alone: its join was done by the tick's start, and it would have
/// committed the tick but for its key. In shadow under another key no unit
/// can be compared, so there the tick counts when it was clean and in time
/// and a majority is in contact.
pub fn for_key_alone(contact: &Contact, c: &Computed, branch: Branch, now: u64) -> bool {
    let t = &c.tick;
    contact.joined_by(t.start)
        && match branch {
            Branch::Mismatch => true,
            Branch::Shadow => {
                contact.version_mismatch(c.boundary)
                    && c.clock_verified
                    && !c.halted
                    && c.may_commit_through
                    && degraded(contact, c, now) == 0
                    && now < t.due + c.k + contact.timing(t.start).d
                    && contact.majority_contact(now)
            }
            _ => false,
        }
}

/// Counts the `over` ticks before that of `c`, the first of which started at
/// `from`, as [`step`] counts one it looks at past its bound: the runtime
/// withheld them itself and never hands them over, and a peer can have
/// committed one from another state, on this voter's silence. They are judged
/// here, before the voter decides `c`. Their bad reads the next tick handed
/// over names ([`Contact::misread`]). One that starts where the reducer
/// `halted` was never computed, so the state lacks it, whatever a peer did
/// with it. A function without state commits on.
pub fn passed_over(
    contact: &mut Contact,
    c: &Computed,
    over: u64,
    from: u64,
    now: u64,
    halted: impl Fn(u64) -> bool,
) {
    if contact.stateless() {
        return;
    }
    let (tau, timing) = (c.tick.end - c.tick.start, contact.timing(c.tick.start));
    let hold = hold_cap(&timing, 0, 0);
    // A lane within its budget can withhold any number of ticks in a row. A
    // status is kept for those up to two holds past their time. An older one
    // is in no new report, and an engine silent since can have committed it
    // on other inputs, so it puts the state in doubt.
    let until = hold_cap(&timing, c.tick.due, c.k);
    let near = (until + 2 * hold).saturating_sub(now) / tau;
    if over > near {
        contact.withdraw(from);
        contact.missed(c.tick.end - (near + 1) * tau);
    }
    for back in (1..=over.min(near)).rev() {
        let ago = back * tau;
        let t = Tick {
            index: c.tick.index - back,
            start: if back == over {
                from
            } else {
                c.tick.start - ago
            },
            end: c.tick.end - ago,
            due: c.tick.due - ago,
            ..c.tick
        };
        let until = hold_cap(&contact.timing(t.start), t.due, c.k);
        let (digest, rank) = (contact.apart(), contact.rank(t.start));
        contact.withdraw(t.start);
        if halted(t.start) {
            contact.lacks(t.end);
        }
        if contact.in_doubt(t.start, now) {
            contact.missed(t.end);
        }
        contact.set_status(&t, Kind::Withheld, digest, rank, Ids::new(), until);
    }
    contact.judge_withheld(now);
}

/// Reports `t`, of compute allowance `k`, withheld: the reducer halted it, so
/// no decision follows and nothing commits it. An engine that is withdrawn
/// commits only on what every other did with a tick, so it would wait for as
/// long as this one is halted. Not computed, the tick is missing from this
/// voter's state (`Contact::lacks`).
pub fn halted(contact: &mut Contact, t: &Tick, k: u64) {
    contact.lacks(t.end);
    let until = hold_cap(&contact.timing(t.start), t.due, k);
    let (digest, rank) = (contact.apart(), contact.rank(t.start));
    contact.set_status(t, Kind::Withheld, digest, rank, Ids::new(), until);
}

/// Decides `c` at `now`, or `None` while it waits. A decided tick's status
/// goes to the reports, and the entries held in time up to its start,
/// applied by then, leave the contact core.
pub fn step(contact: &mut Contact, c: &Computed, now: u64) -> Option<Decision> {
    contact.set_contradicted(c.diverged);
    if c.diverged {
        contact.diverge();
        // As an engine without a memory does on every tick.
        contact.ask_first(now);
    }
    let t = &c.tick;
    contact.note_reset(t.start, c.halted);
    let timing = contact.timing(t.start);
    let bound = t.due + c.k + timing.d;
    let hold_end = bound + timing.w;
    // Kept past the hold end by the clock offset 2g, so every other voter
    // still sees it until it has decided the tick.
    let until = hold_cap(&timing, t.due, c.k);
    if now < t.due + c.k {
        return None;
    }
    // A held tick keeps the digest it was computed under: entries this
    // voter learned since, or a decision committed since, change nothing in
    // the content it holds.
    // Its rank stays as well: a peer may have committed on it.
    let held = contact.held(t);
    let rank = contact.held_rank(t).unwrap_or(c.rank);
    // Another voter committed a tick through on this voter's silence:
    // committing since before it, this voter withdraws, and it withholds
    // that tick itself.
    if contact.named(t.output).is_some_and(|k| k <= t.index) && contact.withdrawn().is_none() {
        contact.withdraw(t.start);
    }
    let first = contact.named_from(t.start) && !contact.leaves_naming(t.start, now);
    // It resumes once it knows that no other committed a tick it withheld.
    let told = first && !contact.withheld_untold(t.start, now);
    if first {
        // Deaf, it cannot tell whether another commits: it passes the fence
        // first, which takes reports of a majority. A tick held already can
        // still go to another: only its commit resumes this voter, below.
        if held.is_none() {
            if told && contact.passed(t.start, t.end, t.due, now) {
                contact.ask_reset(t, now);
                contact.resume();
            } else if now < bound {
                return None;
            }
        }
    } else if let Some(at) = contact.named_other_from(t.start) {
        contact.missed_naming(at);
    }
    // A state that may differ from the set's makes equal inputs no evidence
    // of equal content: under a digest of its own, only its rank commits it.
    let apart = contact.held_apart(t).unwrap_or(contact.apart());
    let digest = held.unwrap_or_else(|| degraded(contact, c, now) ^ apart);
    // Withdrawn or in shadow, the voter compares the unit this tick
    // completes with the peers that committed it: equal, it resumes from
    // the next unit's boundary; different, its content is not the set's.
    let shadow = contact.shadow();
    let mismatch = contact.version_mismatch(c.boundary);
    let unit = match c.unit {
        Some(u)
            if (contact.withdrawn().is_some() || shadow)
                && !contact.diverged()
                && !mismatch
                && !contact.outdated(u.start) =>
        {
            Some((u, contact.unit_resume(t, u)))
        }
        _ => None,
    };
    if unit.is_some_and(|(_, r)| r == Resume::Diverged) {
        contact.diverge();
    }
    // Ticks shorter than the hold wait behind each other. Once the tick the
    // next naming applies at is due, the ones a withdrawn voter holds from
    // before it give way: held to their own end, they would make that tick too
    // late here, and leave the engine named first untold what became of them.
    // Only beside an engine whose evidence cannot arrive.
    let gives_way = (contact.named_next(t.start))
        .is_some_and(|at| now >= at + (t.due - t.start) + c.k)
        && contact.engine_untelling(t.end - t.start, now);
    let held = held.is_some();
    let (decision, branch) = if let Some(b) = cause(contact, c, now) {
        (Decision::Withheld, b)
    } else if !held && now >= bound {
        // First looked at past its commit bound: too late to commit,
        // whether or not it passed the fence.
        (Decision::Withheld, Branch::Late)
    } else if !held && !contact.passed(t.start, t.end, t.due, now) {
        return None;
    } else if !held && clean(contact, c, digest) {
        (Decision::Committed, Branch::Committed)
    } else if !c.may_commit_through {
        // Nothing commits it: held, it would keep a peer that ranks lower
        // waiting until its own hold ends.
        (Decision::Withheld, Branch::Unproven)
    } else {
        match contact.evidence(t, digest, rank, now) {
            Evidence::Through(_) if apart != 0 && contact.ask_reset(t, now) => {
                (Decision::Withheld, Branch::Reset)
            }
            Evidence::Through(silence) => {
                if apart != 0 {
                    contact.memory_sound(u64::MAX);
                }
                contact.state_silence(&silence, now);
                (Decision::Through(silence), Branch::Through)
            }
            Evidence::Withhold => (Decision::Withheld, Branch::Evidence),
            Evidence::Wait if now >= hold_end || gives_way => (Decision::Withheld, Branch::Expired),
            Evidence::Wait => {
                contact.set_status(t, Kind::Held, digest, rank, Ids::new(), until);
                return None;
            }
        }
    };
    // Withheld for a cause, the voter withdraws; a tick it would commit
    // but for its key it withholds and stays.
    let (decision, branch) = match decision {
        Decision::Withheld => {
            contact.withdraw(t.start);
            // Its inputs, entries or result were bad, a peer committed the
            // tick from others, or it was read before a snapshot: its state
            // may differ from here on.
            let other = matches!(branch, Branch::Evidence | Branch::Outdated);
            if !c.may_commit_through {
                contact.misread(t.end);
            } else if c.digest != 0 {
                contact.bad_read(t, digest ^ apart, until);
            } else if digest != apart || other {
                contact.missed(t.end);
            } else if c.halted {
                contact.lacks(t.end);
            }
            // Only a unit it computes in shadow can show it equal again.
            if contact.apart() != 0 && contact.committed_by_peer(t) {
                contact.set_shadow(true);
            }
            (Decision::Withheld, branch)
        }
        _ if mismatch => (Decision::Withheld, Branch::Mismatch),
        d => (d, branch),
    };
    contact.set_branch(branch);
    let (kind, silence) = match &decision {
        Decision::Committed => (Kind::Committed, Ids::new()),
        Decision::Through(s) => (Kind::Committed, s.clone()),
        Decision::Withheld => (Kind::Withheld, Ids::new()),
    };
    contact.set_status(t, kind, digest, rank, silence, until);
    if told && kind == Kind::Committed {
        contact.resume_through(t.end);
    }
    // In shadow every tick is withheld; a matching unit resumes the voter
    // all the same, and it commits from the next tick. A unit this voter
    // has not recorded yet, or no peer that committed it has reported, is
    // compared again as records and reports arrive.
    if shadow || decision != Decision::Withheld {
        match unit {
            Some((_, Resume::Resume)) => contact.resume_through(t.end),
            Some((u, Resume::Wait)) => contact.await_unit(t, u),
            _ => {}
        }
    }
    contact.forget_through(t.start);
    Some(decision)
}

#[cfg(test)]
mod tests {
    use heapless::Vec as Fixed;

    use super::*;
    use crate::NodeId;
    use crate::contact::PERIOD;
    use crate::report::{Config, Role};

    const MS: u64 = 1_000_000;
    const T: Timing = Timing {
        w: 8 * MS,
        g: 6 * MS,
        d: 10 * MS,
        m: 0,
        cap: 80 * MS,
    };
    // Tick 0 of a 50p output with M = 10 ms: ends at 20 ms, due at 30 ms,
    // bound at 40 ms, hold end at 48 ms.
    const TICK: Tick = Tick {
        output: 0,
        index: 0,
        start: 0,
        end: 20 * MS,
        due: 30 * MS,
    };
    const BOUND: u64 = 40 * MS;
    const HOLD_END: u64 = 48 * MS;

    fn mesh() -> std::vec::Vec<Contact> {
        mesh_of([Role::Engine; 3])
    }

    fn mesh_of(roles: [Role; 3]) -> std::vec::Vec<Contact> {
        let mut config = Config::default();
        config
            .sets
            .push(Fixed::from_slice(&[1, 2, 3]).unwrap())
            .unwrap();
        (1..)
            .zip(roles)
            .map(|(me, role)| {
                let mut c = Contact::new(me, role, T);
                c.set_config(config.clone(), &[]);
                c.long_verified();
                c
            })
            .collect()
    }

    fn round(cs: &mut [Contact], now: u64, cut: &[(NodeId, NodeId)]) {
        let mut sent = std::vec::Vec::new();
        for (i, c) in cs.iter_mut().enumerate() {
            c.period(now, |to, r| sent.push((i as NodeId + 1, to, r.clone())));
        }
        for (from, to, r) in sent {
            if !cut.contains(&(from, to)) {
                cs[to as usize - 1].fold(&r, now, now);
            }
        }
    }

    fn computed(digest: u64) -> Computed {
        Computed {
            tick: TICK,
            k: 0,
            digest,
            read: 0,
            may_commit_through: true,
            rank: 1,
            halted: false,
            diverged: false,
            clock_verified: true,
            unit: None,
            boundary: TICK.start,
        }
    }

    // Ticks of 1 ms wait behind each other, each up to its hold end 18 ms
    // past its due time. A naming that applies meanwhile resumes the voter
    // at the tick it applies at. Beside an engine that starts or hangs, whose
    // evidence cannot arrive, the ticks before it give way, so it commits in
    // time.
    // Beside one that decides its ticks each waits its hold.
    #[test]
    fn a_naming_resumes_a_voter_beside_an_engine_that_starts_or_hangs() {
        const BAD: u64 = 40;
        const NAMED: u64 = 70;
        let tick = |index: u64| Computed {
            tick: Tick {
                output: 0,
                index,
                start: index * MS,
                end: (index + 1) * MS,
                due: (index + 11) * MS,
            },
            boundary: index * MS,
            ..computed(if index == BAD { 7 } else { 0 })
        };
        type Tells = fn(&mut Contact, u64);
        let cases: [(Tells, bool); 4] = [
            (|c, _| c.set_processed(None, None), true),
            (|c, now| c.replaying(now), true),
            // It hangs.
            (|c, _| c.set_processed(Some(0), None), true),
            (|c, now| c.set_processed(Some(now), None), false),
        ];
        for (case, (tells, resumes)) in cases.into_iter().enumerate() {
            let mut cs = mesh_of([Role::Engine, Role::Engine, Role::Witness]);
            cs[0].set_stateless(true);
            let mut next = 30;
            for now in (0..120 * MS).step_by(MS as usize) {
                if now.is_multiple_of(PERIOD) {
                    cs[0].set_processed(Some(next * MS), None);
                    tells(&mut cs[1], now);
                    round(&mut cs, now, &[]);
                }
                if now == 45 * MS {
                    let order = naming(&[1], 0, NAMED * MS, 7);
                    cs[0].follow(crate::store::Change::Committed(&order), now);
                }
                while step(&mut cs[0], &tick(next), now).is_some() {
                    next += 1;
                }
                for later in next + 1..next + 30 {
                    hold_ahead(&mut cs[0], &tick(later), now);
                }
            }
            assert_eq!(cs[0].withdrawn().is_none(), resumes, "case {case}");
        }
    }

    // A withdrawn voter's held tick gives way once the tick the next naming
    // applies at is due, its compute allowance included, and no earlier: 10 ms
    // before its own hold end here, whichever engine the naming puts first. It
    // waits for that end where the voter is not withdrawn, where the naming
    // applies at this very tick, and where the evidence of the engines may
    // still arrive: only a learner starts, or the third engine trails the
    // second by no more than the tick of 1 ms and 48 ms that one at work can.
    #[test]
    fn a_held_tick_gives_way_only_to_the_naming_after_it() {
        const NAMED: u64 = 70;
        const K: u64 = 5;
        let tick = |index: u64| Computed {
            tick: Tick {
                output: 0,
                index,
                start: index * MS,
                end: (index + 1) * MS,
                due: (index + 11) * MS,
            },
            boundary: index * MS,
            k: K * MS,
            ..computed(0)
        };
        enum Third {
            Starts,
            Learns,
            Trails(u64),
        }
        use Third::{Learns, Starts, Trails};
        for (held, first, withdrawn, third, gives_way) in [
            (60, 1, true, Starts, true),
            (60, 2, true, Starts, true),
            (60, 2, false, Starts, false),
            (NAMED, 1, true, Starts, false),
            (60, 1, true, Learns, false),
            (60, 1, true, Trails(49), false),
            (60, 1, true, Trails(50), true),
        ] {
            let mut cs = mesh();
            if matches!(third, Learns) {
                let mut config = Config::default();
                let set = Fixed::from_slice(&[1, 2]).unwrap();
                config.sets.push(set).unwrap();
                for c in &mut cs {
                    c.set_config(config.clone(), &[3]);
                }
            }
            cs[0].set_stateless(true);
            let mut decided = None;
            for now in (0..120 * MS).step_by(MS as usize) {
                if now.is_multiple_of(PERIOD) {
                    cs[1].set_processed(Some(now), None);
                    if let Trails(by) = third {
                        cs[2].set_processed(Some(now.saturating_sub(by * MS)), None);
                    }
                    round(&mut cs, now, &[]);
                }
                if now == 40 * MS {
                    if withdrawn {
                        cs[0].withdraw(40 * MS);
                    }
                    let order = naming(&[first], 0, NAMED * MS, 7);
                    cs[0].follow(crate::store::Change::Committed(&order), now);
                }
                if now == (held + 11 + K) * MS {
                    let digest = degraded(&cs[0], &tick(held), now);
                    let until = hold_cap(&T, tick(held).tick.due, K * MS);
                    cs[0].set_status(&tick(held).tick, Kind::Held, digest, 1, Ids::new(), until);
                }
                if now >= (held + 11 + K) * MS && decided.is_none() {
                    decided = step(&mut cs[0], &tick(held), now).map(|d| (d, now / MS));
                }
            }
            let end = held + 11 + K + (T.d + T.w) / MS;
            let at = if gives_way { NAMED + 11 + K } else { end };
            let trails = match third {
                Trails(by) => by,
                _ => 0,
            };
            let what = format!("{held} {first} {withdrawn} {trails}");
            assert_eq!(decided, Some((Decision::Withheld, at)), "{what}");
        }
    }

    fn in_contact() -> std::vec::Vec<Contact> {
        let mut cs = mesh();
        for now in (0..TICK.due).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        cs
    }

    #[test]
    fn a_clean_fenced_tick_commits_no_earlier_than_due_plus_k() {
        let mut cs = in_contact();
        let c = Computed {
            k: 20 * MS,
            ..computed(0)
        };
        assert_eq!(step(&mut cs[0], &c, TICK.due), None);
        let at = TICK.due + 20 * MS;
        for now in (TICK.due..=at).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        assert_eq!(step(&mut cs[0], &c, at - 1), None);
        assert_eq!(step(&mut cs[0], &c, at), Some(Decision::Committed));
    }

    // The branch that decided a tick is kept for the runtime's log, so a
    // voter that stops committing shows why; a tick still waiting records
    // none.
    #[test]
    fn the_branch_that_decided_a_tick_is_recorded() {
        let mut cs = in_contact();
        let c = Computed {
            k: 20 * MS,
            ..computed(0)
        };
        let at = TICK.due + 20 * MS;
        for now in (TICK.due..=at).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        assert_eq!(step(&mut cs[0], &c, at), Some(Decision::Committed));
        assert_eq!(cs[0].take_branch(), Some(Branch::Committed));
        assert_eq!(cs[0].take_branch(), None, "taken");
        let mut cs = in_contact();
        for c in cs.iter_mut() {
            assert_eq!(step(c, &computed(7), TICK.due), None);
            assert_eq!(c.take_branch(), None, "held");
        }
        round(&mut cs, TICK.due, &[]);
        for c in cs.iter_mut() {
            assert!(step(c, &computed(7), TICK.due + PERIOD).is_some());
            assert_eq!(c.take_branch(), Some(Branch::Through));
        }
        let mut cs = in_contact();
        let unverified = Computed {
            clock_verified: false,
            ..computed(0)
        };
        assert_eq!(
            step(&mut cs[0], &unverified, TICK.due),
            Some(Decision::Withheld)
        );
        assert_eq!(cs[0].take_branch(), Some(Branch::Unproven));
        let mut cs = in_contact();
        let late = TICK.due + T.d;
        assert_eq!(
            step(&mut cs[1], &computed(0), late),
            Some(Decision::Withheld)
        );
        assert_eq!(cs[1].take_branch(), Some(Branch::Late));
    }

    // Each branch logs by the label the reference lists it under.
    #[test]
    fn each_branch_has_its_label() {
        let labels = [
            (Branch::Departed, "departed"),
            (Branch::Named, "named"),
            (Branch::Diverged, "diverged"),
            (Branch::Shadow, "shadow"),
            (Branch::Outdated, "outdated"),
            (Branch::Unproven, "unproven"),
            (Branch::Late, "late"),
            (Branch::Committed, "committed"),
            (Branch::Through, "through"),
            (Branch::Evidence, "evidence"),
            (Branch::Expired, "expired"),
            (Branch::Mismatch, "mismatch"),
        ];
        for (branch, label) in labels {
            assert_eq!(branch.as_str(), label);
        }
    }

    // Every replica missed the same input: equal digests commit through,
    // so the output continues.
    #[test]
    fn ticks_degraded_alike_commit_through() {
        let mut cs = in_contact();
        let mut now = TICK.due;
        for c in cs.iter_mut() {
            assert_eq!(step(c, &computed(7), now), None, "held first");
        }
        round(&mut cs, now, &[]);
        now += PERIOD;
        let through = Some(Decision::Through(Ids::new()));
        for c in cs.iter_mut() {
            assert_eq!(step(c, &computed(7), now), through);
        }
    }

    // Every replica missed the same input, and the first alone holds an entry
    // unresolved. Read alike, the ticks have one content and commit on each.
    // Where the others applied the entry they have another, and only the
    // first in rank commits.
    #[test]
    fn a_tick_degraded_alike_is_parted_by_what_it_read_not_by_a_doubt() {
        use openraft::{CommittedLeaderId, LogId};

        for (others, commit) in [(0, [true; 3]), (9, [true, false, false])] {
            let mut cs = in_contact();
            let entry = LogId::new(CommittedLeaderId::new(1, 1), 5);
            cs[0].committed(entry, TICK.start, None, TICK.start);
            let doubts: std::vec::Vec<_> = (cs.iter())
                .map(|c| c.in_doubt(TICK.start, TICK.due))
                .collect();
            assert_eq!(doubts, [true, false, false]);
            let mut decided = [const { None }; 3];
            for now in (TICK.due..=HOLD_END).step_by(PERIOD as usize) {
                for (k, c) in cs.iter_mut().enumerate() {
                    let tick = Computed {
                        read: if k == 0 { 0 } else { others },
                        rank: k as u8,
                        ..computed(7)
                    };
                    if decided[k].is_none() {
                        decided[k] = step(c, &tick, now);
                    }
                }
                round(&mut cs, now, &[]);
            }
            let committed = decided.map(|d| d.expect("decided") != Decision::Withheld);
            assert_eq!(committed, commit, "the others read {others}");
        }
    }

    // One replica degraded alone withholds while the others commit, so
    // the tick has one content.
    #[test]
    fn a_tick_degraded_alone_withholds_where_the_others_committed() {
        let mut cs = in_contact();
        assert_eq!(step(&mut cs[0], &computed(7), TICK.due), None);
        for c in &mut cs[1..] {
            assert_eq!(step(c, &computed(0), TICK.due), Some(Decision::Committed));
        }
        round(&mut cs, TICK.due + PERIOD, &[]);
        let decided = step(&mut cs[0], &computed(7), TICK.due + PERIOD);
        assert_eq!(decided, Some(Decision::Withheld));
        assert_eq!(cs[0].withdrawn(), Some(TICK.start));
    }

    // Out of guard, a replica withholds a tick it would commit, and
    // withdraws; the others keep committing.
    #[test]
    fn a_tick_decided_with_the_clock_unverified_is_withheld() {
        let mut cs = in_contact();
        let unverified = Computed {
            clock_verified: false,
            ..computed(0)
        };
        assert_eq!(
            step(&mut cs[0], &unverified, TICK.due),
            Some(Decision::Withheld)
        );
        assert_eq!(cs[0].withdrawn(), Some(TICK.start));
        assert_eq!(
            step(&mut cs[1], &computed(0), TICK.due),
            Some(Decision::Committed)
        );
    }

    #[test]
    fn a_held_tick_without_evidence_is_withheld_at_the_end_of_the_hold() {
        let mut cs = in_contact();
        step(&mut cs[1], &computed(9), TICK.due);
        round(&mut cs, TICK.due, &[]);
        assert_eq!(step(&mut cs[0], &computed(7), TICK.due), None);
        assert_eq!(step(&mut cs[0], &computed(7), HOLD_END - 1), None);
        let decided = step(&mut cs[0], &computed(7), HOLD_END);
        assert_eq!(decided, Some(Decision::Withheld));
    }

    #[test]
    fn a_clean_tick_first_looked_at_past_its_bound_is_withheld() {
        let mut cs = in_contact();
        for now in (TICK.due..=BOUND).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        assert_eq!(
            step(&mut cs[0], &computed(0), BOUND),
            Some(Decision::Withheld)
        );
    }

    // The reports of 1 stop reaching the others at any instant up to its
    // commit. Either it passed the fence and commits, and then the others,
    // which hold the tick degraded, never count it silent; or it did not,
    // and they commit without it. The same where 3 lost them long before 2,
    // so that 2 alone knows better than 3's word.
    #[test]
    fn a_replica_that_passed_the_fence_is_never_counted_silent() {
        let from = (PERIOD..=TICK.due).step_by(PERIOD as usize);
        for (lost_from, first_lost) in from.flat_map(|l| [(l, l), (l, PERIOD)]) {
            let mut cs = mesh();
            let mut decided = [None, None, None];
            for now in (0..=HOLD_END).step_by(PERIOD as usize) {
                let lost: &[_] = match (now >= first_lost, now >= lost_from) {
                    (_, true) => &[(1, 2), (1, 3)],
                    (true, false) => &[(1, 3)],
                    (false, false) => &[],
                };
                for (i, c) in cs.iter_mut().enumerate() {
                    let c_i = computed(if i == 0 { 0 } else { 7 });
                    if decided[i].is_none() {
                        decided[i] = step(c, &c_i, now);
                    }
                }
                round(&mut cs, now, lost);
            }
            let passed = lost_from > TICK.end - T.w;
            let silence = Fixed::from_slice(&[1]).unwrap();
            let (first, others) = match passed {
                true => (Decision::Committed, Decision::Withheld),
                false => (Decision::Withheld, Decision::Through(silence)),
            };
            let expected = [first, others.clone(), others].map(Some);
            assert_eq!(
                decided, expected,
                "lost from {lost_from}, by 3 from {first_lost}"
            );
        }
    }

    /// Tick `i` of a 1 ms output with M = 10 ms.
    fn short(i: u64, digest: u64) -> Computed {
        let start = i * MS;
        Computed {
            tick: Tick {
                output: 0,
                index: i,
                start,
                end: start + MS,
                due: start + 11 * MS,
            },
            boundary: start,
            ..computed(digest)
        }
    }

    // Two engines are left, and every tick waits for the other's status,
    // which takes a report. Reports arrive every 2 ms and ticks end every
    // 1 ms: held only in turn, the ticks would queue up until they are late.
    #[test]
    fn ticks_shorter_than_a_report_period_commit_through_in_time() {
        let mut cs = mesh();
        let mut next = [40; 3];
        let last = 400;
        for ms in 0..last + 11 {
            let now = ms * MS;
            for v in 0..2 {
                while let c = short(next[v], 7)
                    && let Some(d) = step(&mut cs[v], &c, now)
                {
                    let through = matches!(d, Decision::Through(_));
                    assert!(through, "{v}, tick {}: {d:?}", next[v]);
                    next[v] += 1;
                }
                for i in next[v] + 1..next[v] + 32 {
                    hold_ahead(&mut cs[v], &short(i, 7), now);
                }
            }
            if ms % 2 == 0 {
                round(&mut cs, now, &[(3, 1), (3, 2)]);
            }
        }
        assert!(next[..2].iter().all(|&n| n + 5 > last), "{next:?}");
    }

    // Held ahead is what a turn would hold: not a clean tick, not one
    // before its due time or past its bound, not one withheld for a cause.
    // It keeps its digest and rank to its turn.
    #[test]
    fn a_tick_is_held_ahead_only_where_its_turn_would_hold_it() {
        let clean = computed(0);
        let missed = computed(7);
        let unverified = Computed {
            clock_verified: false,
            ..missed
        };
        let halted = Computed {
            halted: true,
            ..missed
        };
        for (c, now, held) in [
            (missed, TICK.due, true),
            (clean, TICK.due, false),
            (missed, TICK.due - 1, false),
            (missed, BOUND, false),
            (unverified, TICK.due, false),
            (halted, TICK.due, false),
        ] {
            let mut cs = in_contact();
            hold_ahead(&mut cs[0], &c, now);
            assert_eq!(cs[0].held(&TICK).is_some(), held, "{c:?}");
        }
        let mut cs = in_contact();
        cs[0].withdraw(0);
        hold_ahead(&mut cs[0], &clean, TICK.due);
        assert_eq!(cs[0].held(&TICK), Some(0), "withdrawn");
        let other = Computed {
            rank: 0,
            ..computed(9)
        };
        assert_eq!(step(&mut cs[0], &other, TICK.due), None);
        assert_eq!(cs[0].held(&TICK), Some(0));
        assert_eq!(cs[0].held_rank(&TICK), Some(1));
    }

    // Digests that alternate take a run each. Once the reports are full,
    // no tick held ahead pushes out the oldest, which the others wait for.
    #[test]
    fn a_tick_held_ahead_crowds_no_other_out_of_the_reports() {
        let mut cs = mesh();
        for now in (0..50 * MS).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        let now = 49 * MS;
        let oldest = now / MS - 11 - 9;
        // Two outputs of ten due ticks each: 20 runs for 16 places.
        for i in oldest..oldest + 10 {
            for output in 0..2 {
                let mut c = short(i, 1 + i % 2);
                c.tick.output = output;
                hold_ahead(&mut cs[0], &c, now);
            }
        }
        let mut runs = std::vec::Vec::new();
        cs[0].period(now, |_, r| runs = r.status.to_vec());
        assert_eq!(runs.len(), crate::report::RUNS);
        for output in 0..2 {
            let mut of = runs.iter().filter(|r| r.output == output);
            assert!(of.any(|r| r.from == oldest), "output {output}");
        }
    }

    #[test]
    fn a_suspect_tick_never_commits_through() {
        let mut cs = in_contact();
        for c in &mut cs[1..] {
            step(c, &computed(7), TICK.due);
        }
        round(&mut cs, TICK.due, &[]);
        let suspect = Computed {
            may_commit_through: false,
            ..computed(7)
        };
        let equal = cs[0].evidence(&TICK, degraded(&cs[0], &computed(7), TICK.due), 1, TICK.due);
        assert_eq!(equal, Evidence::Through(Ids::new()));
        // At once, so no peer waits for it.
        assert_eq!(
            step(&mut cs[0], &suspect, TICK.due),
            Some(Decision::Withheld)
        );
    }

    #[test]
    fn a_tick_not_fenced_by_its_commit_bound_is_withheld_and_withdraws() {
        let mut cs = mesh();
        let cut = [(2, 1), (3, 1)];
        for now in (0..TICK.due).step_by(PERIOD as usize) {
            round(&mut cs, now, &cut);
        }
        assert_eq!(step(&mut cs[0], &computed(0), BOUND - 1), None);
        assert_eq!(
            step(&mut cs[0], &computed(0), BOUND),
            Some(Decision::Withheld)
        );
        assert_eq!(cs[0].withdrawn(), Some(0));
    }

    // Withdrawn, a clean tick waits for the others' statuses, and commits
    // as a commit through; resumed, it commits at once again.
    #[test]
    fn a_withdrawn_replica_commits_only_through_until_resumed() {
        let mut cs = in_contact();
        cs[0].withdraw(0);
        assert_eq!(step(&mut cs[0], &computed(0), TICK.due), None);
        for c in &mut cs[1..] {
            step(c, &computed(0), TICK.due);
        }
        round(&mut cs, TICK.due + PERIOD, &[]);
        let through = Some(Decision::Through(Ids::new()));
        assert_eq!(step(&mut cs[0], &computed(0), TICK.due + PERIOD), through);
        cs[0].resume();
        let next = Computed {
            tick: Tick {
                index: 1,
                start: 20 * MS,
                end: 40 * MS,
                due: 50 * MS,
                ..TICK
            },
            ..computed(0)
        };
        for now in (TICK.due + 2 * PERIOD..=50 * MS).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        assert_eq!(step(&mut cs[0], &next, 50 * MS), Some(Decision::Committed));
    }

    // 1 withheld tick 0 with its clock unverified, so it withdrew. Tick 1
    // completes a whole unit, which 2 and 3 commit with hash 5: 1 commits
    // it through and resumes with hash 5, diverges with another, and stays
    // withdrawn on a unit that started before tick 0 ended.
    #[test]
    fn a_withdrawn_replica_resumes_on_a_whole_unit_equal_to_the_committers() {
        use crate::report::UnitRecord;
        let through = Some(Decision::Through(Ids::new()));
        let cases = [
            (5, 20 * MS, through.clone(), Some(None)),
            (6, 20 * MS, Some(Decision::Withheld), None),
            (5, 10 * MS, through, Some(Some(0))),
        ];
        for (hash, unit_start, decided, withdrawn) in cases {
            let mut cs = in_contact();
            let unverified = Computed {
                clock_verified: false,
                ..computed(0)
            };
            step(&mut cs[0], &unverified, TICK.due);
            let next = Computed {
                tick: Tick {
                    index: 1,
                    start: 20 * MS,
                    end: 40 * MS,
                    due: 50 * MS,
                    ..TICK
                },
                unit: Some(Unit::at(1, unit_start)),
                ..computed(0)
            };
            let record = |hash| UnitRecord {
                output: 0,
                unit: 1,
                hash,
                fingerprint: 1,
                whole: true,
            };
            cs[0].record_unit(record(hash));
            for c in &mut cs[1..] {
                c.record_unit(record(5));
            }
            for now in (TICK.due..=50 * MS).step_by(PERIOD as usize) {
                round(&mut cs, now, &[]);
            }
            for c in &mut cs[1..] {
                assert_eq!(step(c, &next, 50 * MS), Some(Decision::Committed));
            }
            round(&mut cs, 50 * MS + PERIOD, &[]);
            assert_eq!(step(&mut cs[0], &next, 50 * MS + PERIOD), decided);
            assert_eq!(cs[0].diverged(), withdrawn.is_none());
            if let Some(w) = withdrawn {
                assert_eq!(cs[0].withdrawn(), w);
            }
        }
    }

    // 1 is in shadow: it withholds tick 0, clean as it is, and tick 1,
    // whose whole unit 2 and 3 commit with hash 5. Its own hash 5 resumes
    // it and ends shadow, so tick 2 commits at once.
    #[test]
    fn a_shadow_replica_withholds_until_a_unit_matches() {
        use crate::report::UnitRecord;
        let mut cs = in_contact();
        cs[0].set_shadow(true);
        assert_eq!(
            step(&mut cs[0], &computed(0), TICK.due),
            Some(Decision::Withheld)
        );
        let tick = |index: u64| Tick {
            index,
            start: index * 20 * MS,
            end: (index + 1) * 20 * MS,
            due: (index + 1) * 20 * MS + 10 * MS,
            ..TICK
        };
        let next = Computed {
            tick: tick(1),
            unit: Some(Unit::at(1, 20 * MS)),
            ..computed(0)
        };
        for c in cs.iter_mut() {
            c.record_unit(UnitRecord {
                output: 0,
                unit: 1,
                hash: 5,
                fingerprint: 1,
                whole: true,
            });
        }
        for now in (TICK.due..=50 * MS).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        for c in &mut cs[1..] {
            assert_eq!(step(c, &next, 50 * MS), Some(Decision::Committed));
        }
        round(&mut cs, 50 * MS + PERIOD, &[]);
        assert_eq!(
            step(&mut cs[0], &next, 50 * MS + PERIOD),
            Some(Decision::Withheld)
        );
        assert!(!cs[0].shadow());
        assert_eq!(cs[0].withdrawn(), None);
        for now in (50 * MS + 2 * PERIOD..=70 * MS).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        let last = Computed {
            tick: tick(2),
            ..computed(0)
        };
        assert_eq!(step(&mut cs[0], &last, 70 * MS), Some(Decision::Committed));
    }

    // 1, which keeps no state, lost a comparison without a majority, and 3 is
    // away. Beside 2 it withholds clean ticks, also where a naming from before
    // the verdict puts it first. Tick 3, which 2 withholds, it writes itself.
    // From tick 4 on it computes what 2 does, and comes back once no report
    // carries a unit that differed.
    #[test]
    fn the_loser_of_a_comparison_commits_nothing_beside_another() {
        use crate::report::{UNITS, UnitRecord};
        let tick = |index: u64| Computed {
            tick: Tick {
                index,
                start: index * 20 * MS,
                end: (index + 1) * 20 * MS,
                due: (index + 1) * 20 * MS + 10 * MS,
                ..TICK
            },
            unit: Some(Unit::at(index, index * 20 * MS)),
            boundary: index * 20 * MS,
            ..computed(0)
        };
        let away = [(3, 1), (3, 2), (1, 3), (2, 3)];
        for named in [false, true] {
            let mut cs = in_contact();
            cs[0].set_stateless(true);
            cs[1].set_stateless(true);
            if named {
                let order = naming(&[1, 2, 3], 0, 0, 4);
                cs[0].follow(crate::store::Change::Committed(&order), 0);
            }
            crate::contact::tests::lose(&mut cs[0]);
            let mut now = TICK.due + PERIOD;
            let mut out = std::vec::Vec::new();
            for index in 1..=4 + UNITS as u64 {
                let c = tick(index);
                while now < c.tick.due {
                    round(&mut cs, now, &away);
                    now += PERIOD;
                }
                let record = |hash| UnitRecord {
                    output: 0,
                    unit: index,
                    hash,
                    fingerprint: 1,
                    whole: true,
                };
                // 2 withholds tick 3 for its clock, and commits through after.
                let clock_verified = index != 3;
                let own = Computed {
                    rank: cs[0].rank(c.tick.start),
                    ..c
                };
                let other = Computed {
                    clock_verified,
                    ..c
                };
                let mut decided = [None, None];
                while decided.contains(&None) {
                    if decided[1].is_none() {
                        decided[1] = step(&mut cs[1], &other, now);
                        if matches!(&decided[1], Some(d) if *d != Decision::Withheld) {
                            cs[1].record_unit(record(5));
                        }
                    }
                    if decided[0].is_none() {
                        decided[0] = step(&mut cs[0], &own, now);
                        let hash = if index < 4 { 6 } else { 5 };
                        match &decided[0] {
                            Some(Decision::Withheld) => cs[0].record_shadow_unit(record(hash)),
                            Some(_) => cs[0].record_unit(record(hash)),
                            None => {}
                        }
                    }
                    round(&mut cs, now, &away);
                    now += PERIOD;
                }
                out.push(decided.map(|d| d != Some(Decision::Withheld)));
            }
            let lost = [false, true];
            assert_eq!(out[..4], [lost, lost, [true, false], lost], "{named}");
            assert_eq!(out.last(), Some(&[true, true]), "{named}");
        }
    }

    // A committed decision contradicts the state a tick was computed from:
    // the engine never takes that state for the set's, though nobody else
    // commits. One that a verdict diverged does.
    #[test]
    fn an_engine_a_decision_contradicted_does_not_rebuild() {
        for diverged in [true, false] {
            let mut c = Contact::alone(1, T);
            c.set_built(true, false);
            c.diverge();
            let tick = Computed {
                diverged,
                ..computed(0)
            };
            assert_eq!(step(&mut c, &tick, HOLD_END), Some(Decision::Withheld));
            assert_eq!(c.rebuild(HOLD_END), !diverged);
        }
    }

    // 1 joins: missing its state it diverges on tick 0, then takes the
    // set's state by hand-off. No rank order names it, while 2 and 3
    // commit. It decides tick 1 at once, as in shadow, and the reports of
    // 2 and 3 arrive only after its hold end, too late to commit it
    // through on evidence. The hash of the unit it computed there equals
    // theirs, which resumes it, and it commits tick 2.
    #[test]
    fn a_joiner_resumes_on_a_matching_unit_beside_committers_unnamed() {
        use crate::report::UnitRecord;
        let mut cs = in_contact();
        cs[0].set_built(false, false);
        let missing = Computed {
            diverged: true,
            ..computed(0)
        };
        assert_eq!(
            step(&mut cs[0], &missing, TICK.due),
            Some(Decision::Withheld)
        );
        cs[0].took_state(0);
        assert!(!cs[0].diverged());
        let tick = |index: u64| Tick {
            index,
            start: index * 20 * MS,
            end: (index + 1) * 20 * MS,
            due: (index + 1) * 20 * MS + 10 * MS,
            ..TICK
        };
        let next = Computed {
            tick: tick(1),
            unit: Some(Unit::at(1, 20 * MS)),
            ..computed(0)
        };
        let hashed = UnitRecord {
            output: 0,
            unit: 1,
            hash: 5,
            fingerprint: 1,
            whole: true,
        };
        for now in (TICK.due..=50 * MS).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        for c in &mut cs[1..] {
            assert_eq!(step(c, &next, 50 * MS), Some(Decision::Committed));
            c.record_unit(hashed);
        }
        // Stepped as the decider steps an open tick, at its due time and
        // at its hold end, while the reports of 2 and 3 do not reach it.
        let hold_end = 50 * MS + HOLD_END - TICK.due;
        let late = [(2, 1), (3, 1)];
        let mut decided = step(&mut cs[0], &next, 50 * MS);
        for now in (50 * MS + PERIOD..=hold_end).step_by(PERIOD as usize) {
            round(&mut cs, now, &late);
        }
        decided = decided.or_else(|| step(&mut cs[0], &next, hold_end));
        assert_eq!(decided, Some(Decision::Withheld));
        cs[0].record_shadow_unit(hashed);
        for now in (hold_end + PERIOD..=76 * MS).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        assert_eq!(cs[0].baseline(76 * MS), None, "named by no order");
        assert!(!cs[0].shadow());
        assert_eq!(cs[0].withdrawn(), None);
        let last = Computed {
            tick: tick(2),
            ..computed(0)
        };
        assert_eq!(step(&mut cs[0], &last, 76 * MS), Some(Decision::Committed));
    }

    // 1 joins and takes the set's state, and decides each tick at once in
    // shadow, recording its own unit of it. 2 and 3 commit every tick on
    // time, and at tick k record the unit `recorded(k)` names, if any; their
    // units equal 1's. The tick at which 1 left shadow, if it did by
    // `ticks`.
    fn joiner_beside(recorded: impl Fn(u64) -> Option<u64>, ticks: u64) -> Option<u64> {
        use crate::report::UnitRecord;
        let mut cs = in_contact();
        for c in &mut cs {
            c.set_built(true, false);
        }
        cs[0].set_built(false, false);
        let missing = Computed {
            diverged: true,
            ..computed(0)
        };
        assert_eq!(
            step(&mut cs[0], &missing, TICK.due),
            Some(Decision::Withheld)
        );
        cs[0].took_state(0);
        let tick = |index: u64| Tick {
            index,
            start: index * 20 * MS,
            end: (index + 1) * 20 * MS,
            due: (index + 1) * 20 * MS + 10 * MS,
            ..TICK
        };
        let unit = |index: u64| UnitRecord {
            output: 0,
            unit: index,
            hash: 100 + index,
            fingerprint: 1,
            whole: true,
        };
        let mut now = TICK.due;
        for k in 1..=ticks {
            let t = tick(k);
            for at in (now..t.due + 2 * MS).step_by(PERIOD as usize) {
                round(&mut cs, at, &[]);
            }
            now = t.due + 2 * MS;
            let c = Computed {
                tick: t,
                unit: Some(Unit::at(k, t.start)),
                ..computed(0)
            };
            for p in &mut cs[1..] {
                assert_eq!(step(p, &c, now), Some(Decision::Committed), "tick {k}");
                if let Some(u) = recorded(k) {
                    p.record_unit(unit(u));
                }
            }
            if !cs[0].shadow() {
                return Some(k);
            }
            assert_eq!(step(&mut cs[0], &c, now), Some(Decision::Withheld));
            cs[0].record_shadow_unit(unit(k));
        }
        None
    }

    // 2 and 3 hash each tick LAG ticks late, so the newest units their
    // reports carry are LAG behind the newest 1 awaits: 1 resumes once
    // their reports reach a unit it still awaits, at any lag.
    #[test]
    fn a_joiner_resumes_beside_committers_whose_units_lag_its_own() {
        const LAG: u64 = crate::report::UNITS as u64 + 4;
        let resumed = joiner_beside(|k| k.checked_sub(LAG).filter(|&u| u > 0), 4 * LAG);
        assert!(resumed.is_some(), "still in shadow after {} ticks", 4 * LAG);
    }

    // 2 and 3 record no unit of the first FROM ticks, so the units 1
    // awaits first are in no report: once their reports carry only newer
    // units, 1 drops those and resumes on a later one.
    #[test]
    fn a_joiner_resumes_past_units_no_committer_reports() {
        const FROM: u64 = crate::report::UNITS as u64 + 4;
        let resumed = joiner_beside(|k| (k > FROM).then_some(k), 4 * FROM);
        assert!(resumed.is_some_and(|k| k > FROM), "{resumed:?}");
    }

    // As in a live run, 1 decides tick 1 in shadow before 2 and 3 commit
    // it, so no committer's unit is there to compare. Their reports,
    // arriving after, resume 1 when its unit equals theirs, and tick 2
    // commits. A unit that differs diverges 1; one begun before its first
    // tick in shadow leaves it there.
    #[test]
    fn a_shadow_replica_resumes_when_the_committers_reports_arrive() {
        use crate::report::UnitRecord;
        let cases = [
            (5, 20 * MS, Decision::Committed, false, false),
            (6, 20 * MS, Decision::Withheld, true, true),
            (5, 10 * MS, Decision::Withheld, true, false),
        ];
        for (hash, unit_start, decided, shadow, diverged) in cases {
            let mut cs = in_contact();
            cs[0].set_shadow(true);
            let record = |hash| UnitRecord {
                output: 0,
                unit: 1,
                hash,
                fingerprint: 1,
                whole: true,
            };
            cs[0].record_unit(record(hash));
            for c in &mut cs[1..] {
                c.record_unit(record(5));
            }
            for now in (TICK.due..=50 * MS).step_by(PERIOD as usize) {
                round(&mut cs, now, &[]);
            }
            let next = Computed {
                unit: Some(Unit::at(1, unit_start)),
                ..at_tick(1)
            };
            assert_eq!(step(&mut cs[0], &next, 50 * MS), Some(Decision::Withheld));
            for c in &mut cs[1..] {
                assert_eq!(step(c, &next, 50 * MS), Some(Decision::Committed));
            }
            assert!(cs[0].shadow(), "no committer reported the unit yet");
            for now in (50 * MS + PERIOD..=70 * MS).step_by(PERIOD as usize) {
                round(&mut cs, now, &[]);
            }
            let unit = (hash, unit_start);
            assert_eq!(
                step(&mut cs[0], &at_tick(2), 70 * MS),
                Some(decided),
                "{unit:?}"
            );
            assert_eq!(cs[0].shadow(), shadow, "{unit:?}");
            assert_eq!(cs[0].diverged(), diverged, "{unit:?}");
        }
    }

    // The reports of 2 and 3 to 1 are held up across ticks 1 and 2, so the
    // first to arrive carries both ticks committed and both units. 1's
    // unit 1 equals theirs and its unit 2 does not, as at the onset of a
    // divergence: the equal older unit does not resume it, it diverges and
    // withholds tick 3.
    #[test]
    fn a_shadow_replica_diverges_on_a_newer_unit_reported_with_an_equal_one() {
        use crate::report::UnitRecord;
        let record = |unit, hash| UnitRecord {
            output: 0,
            unit,
            hash,
            fingerprint: 1,
            whole: true,
        };
        let mut cs = in_contact();
        cs[0].set_shadow(true);
        for (unit, hash) in [(1, 5), (2, 6)] {
            cs[0].record_unit(record(unit, hash));
            for c in &mut cs[1..] {
                c.record_unit(record(unit, 5));
            }
        }
        for now in (TICK.due..=50 * MS).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        let cut: [(NodeId, NodeId); 2] = [(2, 1), (3, 1)];
        for (index, cut) in [(1, &cut[..]), (2, &[][..])] {
            let tick = Computed {
                unit: Some(Unit::at(index, index * 20 * MS)),
                ..at_tick(index)
            };
            let due = tick.tick.due;
            assert_eq!(step(&mut cs[0], &tick, due), Some(Decision::Withheld));
            for c in &mut cs[1..] {
                assert_eq!(step(c, &tick, due), Some(Decision::Committed));
            }
            for now in (due + PERIOD..=due + 20 * MS).step_by(PERIOD as usize) {
                round(&mut cs, now, cut);
            }
        }
        assert!(cs[0].diverged());
        assert_eq!(
            step(&mut cs[0], &at_tick(3), at_tick(3).tick.due),
            Some(Decision::Withheld)
        );
    }

    // 2 and 3 committed tick 0 through on 1's silence while 1, cut off
    // from them, committed it too. Hearing of it, 1 withdraws.
    #[test]
    fn a_commit_through_on_this_replicas_silence_withdraws_it() {
        let mut cs = in_contact();
        let mut silent = Ids::new();
        silent.push(1).unwrap();
        for c in &mut cs[1..] {
            c.set_status(&TICK, Kind::Committed, 7, 0, silent.clone(), u64::MAX);
        }
        round(&mut cs, TICK.due, &[]);
        let next = Computed {
            tick: Tick { index: 1, ..TICK },
            ..computed(0)
        };
        assert_eq!(
            step(&mut cs[0], &computed(0), TICK.due),
            Some(Decision::Withheld)
        );
        assert_eq!(cs[0].withdrawn(), Some(0));
        assert_ne!(step(&mut cs[0], &next, TICK.due), Some(Decision::Committed));
    }

    use crate::contact::tests::naming;
    fn at_tick(index: u64) -> Computed {
        Computed {
            tick: Tick {
                index,
                start: index * 20 * MS,
                end: (index + 1) * 20 * MS,
                due: (index + 1) * 20 * MS + 10 * MS,
                ..TICK
            },
            boundary: index * 20 * MS,
            ..computed(0)
        }
    }

    // A shadow voter that a rank order learned in time names first ends
    // shadow where the order applies, with no unit compared.
    #[test]
    fn a_rank_order_naming_a_shadow_voter_first_ends_its_shadow() {
        use crate::store::Change;
        let mut cs = in_contact();
        cs[0].set_shadow(true);
        assert_eq!(
            step(&mut cs[0], &at_tick(0), TICK.due),
            Some(Decision::Withheld)
        );
        cs[0].follow(Change::Committed(&naming(&[1], 0, 40 * MS, 7)), 0);
        step(&mut cs[0], &at_tick(1), at_tick(1).tick.due);
        assert!(cs[0].shadow(), "the order applies from tick 2");
        for now in (TICK.due..=70 * MS).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        step(&mut cs[0], &at_tick(2), 70 * MS);
        assert!(!cs[0].shadow());
        assert_eq!(cs[0].withdrawn(), None);
    }

    // Engine 1 is named first and deaf when tick 2 is due, so it does not
    // know that 2 commits by its rank. It waits, and once the reports are
    // back it stays out beside 2. With nobody committing it resumes, and one
    // that stays deaf withholds the tick as late.
    #[test]
    fn an_engine_named_first_while_deaf_resumes_only_once_it_hears_the_others() {
        use crate::store::Change;
        let c = at_tick(2);
        let (due, back) = (c.tick.due, c.tick.due + 3 * PERIOD);
        for (commits, heard, decision) in [
            (true, true, None),
            (false, true, Some(Decision::Committed)),
            (true, false, Some(Decision::Withheld)),
        ] {
            let mut cs = in_contact();
            for e in &mut cs {
                e.set_built(true, false);
            }
            cs[0].missed(1);
            cs[0].follow(Change::Committed(&naming(&[1], 0, 40 * MS, 7)), 0);
            if !commits {
                cs[1..].iter_mut().for_each(|e| e.withdraw(0));
            }
            for now in (TICK.due..due).step_by(PERIOD as usize) {
                round(&mut cs, now, &[(2, 1), (3, 1)]);
            }
            assert_eq!(step(&mut cs[0], &c, due), None, "deaf");
            assert_ne!(cs[0].apart(), 0, "deaf, its state stays in doubt");
            for e in &mut cs {
                e.set_processed(Some(c.tick.end), None);
            }
            if heard {
                for now in (due..=back).step_by(PERIOD as usize) {
                    round(&mut cs, now, &[]);
                }
            }
            let now = if heard { back } else { due + T.d };
            assert_eq!(step(&mut cs[0], &c, now), decision, "{commits} {heard}");
            assert_eq!(cs[0].apart() != 0, commits, "{commits} {heard}");
        }
    }

    // Engine 1, named first from tick 2 on, withheld that tick, and engine 2
    // commits it by its rank just before engine 1 decides tick 3. Engine 1
    // waits for what the others did with tick 2: it stays out beside engine
    // 2, and resumes where both withheld it.
    #[test]
    fn an_engine_named_first_that_withheld_a_tick_waits_for_word_of_it() {
        use crate::store::Change;
        let (before, c) = (at_tick(2).tick, at_tick(3));
        let (due, told) = (c.tick.due, c.tick.due + PERIOD);
        for (kind, decision) in [
            (Kind::Committed, None),
            (Kind::Withheld, Some(Decision::Committed)),
        ] {
            let mut cs = in_contact();
            for e in &mut cs {
                e.set_built(true, false);
                e.missed(1);
                e.set_processed(Some(before.start), None);
            }
            cs[0].follow(Change::Committed(&naming(&[1], 0, 40 * MS, 7)), 0);
            let status = |c: &mut Contact, kind| {
                c.set_status(&before, kind, c.apart(), 0, Ids::new(), u64::MAX);
            };
            status(&mut cs[0], Kind::Withheld);
            for now in (TICK.due..=due).step_by(PERIOD as usize) {
                round(&mut cs, now, &[]);
            }
            assert_eq!(step(&mut cs[0], &c, due), None, "{kind:?}: not told");
            assert_ne!(cs[0].apart(), 0, "{kind:?}");
            status(&mut cs[1], kind);
            status(&mut cs[2], Kind::Withheld);
            round(&mut cs, told, &[]);
            assert_eq!(step(&mut cs[0], &c, told), decision, "{kind:?}");
            assert_eq!(cs[0].apart() == 0, decision.is_some(), "{kind:?}");
        }
    }

    // It waits for word of a tick withheld before that naming applied too: its
    // commit can be under way. It waits for none of an engine that is silent
    // or that hangs: neither commits any more.
    #[test]
    fn an_engine_named_first_waits_for_no_word_that_cannot_come() {
        use crate::store::Change;
        let c = at_tick(3);
        for (withheld, second, processed, decision) in [
            (2, "heard", 40 * MS, None),
            (1, "heard", 40 * MS, None),
            (2, "hung", 0, Some(Decision::Committed)),
            (2, "silent", 40 * MS, Some(Decision::Committed)),
        ] {
            let mut cs = in_contact();
            let before = at_tick(withheld).tick;
            for e in &mut cs {
                e.set_built(true, false);
                e.missed(1);
                e.set_processed(Some(40 * MS), None);
            }
            cs[1].set_processed(Some(processed), None);
            cs[0].follow(Change::Committed(&naming(&[1], 0, 40 * MS, 7)), 0);
            for i in [0, 2] {
                let apart = cs[i].apart();
                cs[i].set_status(&before, Kind::Withheld, apart, 0, Ids::new(), u64::MAX);
            }
            for now in (TICK.due..=c.tick.due).step_by(PERIOD as usize) {
                let silent = second == "silent" && now > TICK.due + PERIOD;
                round(&mut cs, now, if silent { &[(2, 1)] } else { &[] });
            }
            let case = format!("{withheld} {second}");
            assert_eq!(step(&mut cs[0], &c, c.tick.due), decision, "{case}");
        }
    }

    // Engine 2 is halted and computes no tick. Engine 1 was late with one and
    // withdrew, so it commits only on what every other engine did with a
    // tick. Told that 2 withheld each, it comes back beside engine 3, which
    // commits, with a state and without. Beside a witness nobody else
    // commits: it writes every tick from then on. Untold, it is out for as
    // long as 2 is halted.
    #[test]
    fn an_engine_late_once_comes_back_beside_a_halted_one() {
        const LATE: u64 = 3;
        for (third, stateless, tells) in [
            (Role::Engine, true, true),
            (Role::Engine, false, true),
            (Role::Witness, true, true),
            (Role::Witness, false, true),
            (Role::Engine, false, false),
            (Role::Witness, false, false),
        ] {
            let mut cs = mesh_of([Role::Engine, Role::Engine, third]);
            cs.iter_mut().for_each(|c| c.set_stateless(stateless));
            let mut next = [0u64; 3];
            let mut written = 0;
            for now in (0..600 * MS).step_by(PERIOD as usize) {
                for v in 0..3 {
                    let c = at_tick(next[v]);
                    if v == 2 && third == Role::Witness || now < c.tick.due {
                        continue;
                    }
                    if v == 1 {
                        cs[1].set_halted();
                        if tells {
                            halted(&mut cs[1], &c.tick, c.k);
                        }
                        next[1] += 1;
                        continue;
                    }
                    if v == 0 && next[0] == LATE && now < c.tick.due + T.d {
                        continue;
                    }
                    cs[v].set_processed(Some(c.tick.end), None);
                    let unit = Unit::at(c.tick.index, c.tick.start);
                    let c = Computed {
                        unit: Some(unit),
                        ..c
                    };
                    let Some(decision) = step(&mut cs[v], &c, now) else {
                        continue;
                    };
                    if decision != Decision::Withheld {
                        written += u64::from(v == 0 && next[0] > LATE);
                        cs[v].record_unit(crate::report::UnitRecord {
                            output: 0,
                            unit: c.tick.index,
                            hash: 5,
                            fingerprint: 1,
                            whole: true,
                        });
                    }
                    next[v] += 1;
                }
                round(&mut cs, now, &[]);
            }
            let case = format!("{third:?} {stateless} {tells}");
            let after = next[0] - LATE - 1;
            assert!(after > 20, "{case}");
            assert_eq!(written, if tells { after } else { 0 }, "{case}");
            let back = tells && third == Role::Engine;
            assert_eq!(cs[0].withdrawn().is_none(), back, "{case}");
        }
    }

    // Engine 2 took its state at tick 1 and hashes no output. It learns only
    // then that tick 0 was halted: the state lacks nothing, and it leaves
    // shadow. A tick halted after the hand-off is missing from the state, which
    // no hash can show equal: it diverges.
    #[test]
    fn a_tick_halted_before_the_state_was_taken_puts_it_in_no_doubt() {
        for (at, way) in [0, 1].into_iter().flat_map(|t| [(t, 0), (t, 1), (t, 2)]) {
            let case = format!("tick {at}, way {way}");
            let mut cs = mesh();
            for c in &mut cs {
                c.set_stateless(false);
                c.set_built(true, false);
            }
            cs[1].set_built(false, true);
            cs[1].took_state(at_tick(1).tick.start);
            let mut left = false;
            for i in 0..12 {
                let c = at_tick(i);
                let now = c.tick.due + 20 * MS;
                for now in (c.tick.due..now).step_by(PERIOD as usize) {
                    for v in [0, 2] {
                        cs[v].set_processed(Some(c.tick.end), None);
                        let until = now + 100 * MS;
                        cs[v].set_status(&c.tick, Kind::Committed, 0, 1, Ids::new(), until);
                    }
                    round(&mut cs, now, &[]);
                }
                if i == at {
                    let handed = Computed { halted: true, ..c };
                    match way {
                        0 => halted(&mut cs[1], &c.tick, 0),
                        1 => {
                            let next = at_tick(i + 1);
                            passed_over(&mut cs[1], &next, 1, c.tick.start, now, |_| true);
                        }
                        _ => assert!(step(&mut cs[1], &handed, now).is_some(), "{case}"),
                    }
                }
                if i == 0 {
                    cs[1].set_joined(c.tick.end);
                }
                if i == 0 || i == at {
                    continue;
                }
                cs[1].set_processed(Some(c.tick.end), None);
                step(&mut cs[1], &c, now);
                let unit = Some(Unit::at(i, c.tick.start));
                left |= cs[1].leave_shadow_unverified(now, std::iter::once((0, unit)));
            }
            assert_eq!(left, at == 0, "{case}");
            assert_eq!(cs[1].diverged(), at == 1, "{case}");
        }
    }

    // Engine 2 alone computes nothing at tick 9, which the others commit: its
    // state lacks the tick, so from there on its content is not theirs. It
    // commits none of it, whether its lane told of the tick, did not, or
    // handed it over, and it diverges on the first unit it compares. Without
    // a state it lacks nothing and commits again.
    #[test]
    fn an_engine_commits_nothing_on_a_state_that_lacks_a_halted_tick() {
        const HALTED: u64 = 9;
        let ways = ["told", "untold", "handed over"];
        for (way, stateless) in ways.into_iter().flat_map(|w| [(w, false), (w, true)]) {
            let case = format!("{way}, stateless {stateless}");
            let mut cs = mesh();
            for c in &mut cs {
                c.set_stateless(stateless);
                c.set_built(true, false);
            }
            let (mut next, mut over, mut written) = ([0u64; 3], 0, 0);
            for now in (0..600 * MS).step_by(PERIOD as usize) {
                for v in 0..3 {
                    let c = at_tick(next[v]);
                    if now < c.tick.due {
                        continue;
                    }
                    let halts = v == 1 && next[v] == HALTED;
                    if halts && way != "handed over" {
                        cs[v].set_halted();
                        if way == "told" {
                            halted(&mut cs[v], &c.tick, c.k);
                        }
                        (over, next[v]) = (1, next[v] + 1);
                        continue;
                    }
                    cs[v].set_processed(Some(c.tick.end), None);
                    let c = Computed {
                        unit: Some(Unit::at(c.tick.index, c.tick.start)),
                        halted: halts,
                        ..c
                    };
                    if v == 1 && over > 0 {
                        let from = at_tick(HALTED).tick.start;
                        // Told, the report alone has to do.
                        let halts = |t| way == "untold" && t == from;
                        passed_over(&mut cs[v], &c, over, from, now, halts);
                        over = 0;
                    }
                    let lacks = v == 1 && next[v] > HALTED && !stateless;
                    let Some(decision) = step(&mut cs[v], &c, now) else {
                        continue;
                    };
                    if v == 1 && next[v] >= HALTED && decision != Decision::Withheld {
                        written += 1;
                    }
                    // As the runtime hashes a unit: on air, or withheld in shadow.
                    let unit = crate::report::UnitRecord {
                        output: 0,
                        unit: c.tick.index,
                        hash: 5 + u64::from(lacks),
                        fingerprint: 1,
                        whole: true,
                    };
                    if decision != Decision::Withheld {
                        cs[v].record_unit(unit);
                    } else if cs[v].shadow() && !halts {
                        cs[v].record_shadow_unit(unit);
                    }
                    next[v] += 1;
                }
                round(&mut cs, now, &[]);
            }
            assert_eq!(written > 0, stateless, "{case}: {written} written");
            assert_eq!(cs[1].diverged(), !stateless, "{case}");
            assert!(cs[0].withdrawn().is_none(), "{case}");
        }
    }

    // Engine 1 read a tick its runtime withheld without a command that is
    // unresolved: its state may lack what the others' holds.
    #[test]
    fn a_tick_passed_over_under_an_unresolved_command_puts_the_state_in_doubt() {
        use openraft::{CommittedLeaderId, LogId};
        for (at, doubted) in [(20 * MS, true), (60 * MS, false)] {
            let mut cs = in_contact();
            cs[0].set_stateless(false);
            let id = LogId::new(CommittedLeaderId::new(1, 1), 5);
            cs[0].committed(id, at, None, at);
            passed_over(&mut cs[0], &at_tick(3), 1, 40 * MS, 0, |_| false);
            assert_eq!(cs[0].apart() != 0, doubted, "{at}");
        }
    }

    /// Tick `index` of 1 ms.
    fn at_ms(index: u64) -> Computed {
        let start = index * MS;
        let tick = Tick {
            index,
            start,
            end: start + MS,
            due: start + 11 * MS,
            ..TICK
        };
        Computed {
            tick,
            boundary: start,
            ..computed(0)
        }
    }

    /// Engine 1 of three that carry state, each of the other two having
    /// reported by `now` what `told` says it did with each tick of `ticks`.
    fn told_by_all(ticks: &[Tick], told: impl Fn(u64) -> Option<(Kind, u64)>, now: u64) -> Contact {
        let mut cs = in_contact();
        cs[0].set_stateless(false);
        for e in &mut cs[1..] {
            for t in ticks {
                if let Some((kind, digest)) = told(t.index) {
                    e.set_status(t, kind, digest, 0, Ids::new(), u64::MAX);
                }
            }
        }
        for now in (now - 20 * MS..=now).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        cs.remove(0)
    }

    // The reports that tell what became of a tick passed over can be in
    // before it is counted, and its time can be past: both are judged before
    // the next tick is decided. Tick 2 expires at 100 ms.
    #[test]
    fn a_tick_passed_over_is_judged_at_once() {
        let committed = |digest| Some((Kind::Committed, digest));
        let withheld = Some((Kind::Withheld, 0));
        for (told, now, doubted) in [
            (committed(7), 90 * MS, true),
            (committed(0), 90 * MS, false),
            (withheld, 90 * MS, false),
            (None, 90 * MS, false),
            (committed(7), 101 * MS, true),
            (committed(0), 101 * MS, false),
            (withheld, 101 * MS, false),
            (None, 101 * MS, true),
        ] {
            let mut c = told_by_all(&[at_tick(2).tick], |_| told, now);
            passed_over(&mut c, &at_tick(3), 1, 40 * MS, now, |_| false);
            assert_eq!(c.apart() != 0, doubted, "{told:?} {now}");
        }
    }

    // Engine 1 stood still over 90 ticks of 1 ms and
    // over a naming of engine 2 that applied as they began. It is withdrawn
    // from the first on, so it takes the next tick for one after a naming of
    // another, on whose digest it does not commit.
    #[test]
    fn a_naming_during_a_long_stand_puts_the_state_in_doubt() {
        use crate::store::Change;
        let ticks: std::vec::Vec<_> = (200..=290).map(|i| at_ms(i).tick).collect();
        let (c, from) = (at_ms(290), 200 * MS - 7);
        for (at, doubted) in [(from, true), (from - 1, false)] {
            let now = c.tick.due;
            let told = |i| match i < 290 {
                true => Some((Kind::Withheld, 0)),
                false => Some((Kind::Committed, 0)),
            };
            let mut e = told_by_all(&ticks, told, now);
            e.follow(Change::Committed(&naming(&[2], 0, at, 7)), 0);
            // At a fractional rate the start counted back can be off.
            passed_over(&mut e, &c, 90, from, now, |_| false);
            assert_eq!(e.withdrawn(), Some(from));
            assert_eq!(e.apart(), 0, "told of every tick");
            let through = matches!(step(&mut e, &c, now), Some(Decision::Through(_)));
            assert_eq!((through, e.apart() != 0), (!doubted, doubted), "{at}");
        }
    }

    // Of the ticks of a stand, one of long ago can be the one a peer
    // committed from another state, and the newest the only one it never told
    // of.
    #[test]
    fn each_tick_of_a_stand_a_report_can_tell_of_counts() {
        let ticks: std::vec::Vec<_> = (1..=80).map(|i| at_ms(i).tick).collect();
        let (c, withheld) = (at_ms(81), (Kind::Withheld, 0));
        for other in [None, Some(1), Some(5), Some(30), Some(80)] {
            let told = |i| match Some(i) == other {
                true => Some((Kind::Committed, 7)),
                false => Some(withheld),
            };
            let mut e = told_by_all(&ticks, told, c.tick.due);
            passed_over(&mut e, &c, 80, MS, c.tick.due, |_| false);
            assert_eq!(e.apart() != 0, other.is_some(), "{other:?}");
        }
        let c = at_ms(61);
        for last in [59, 60] {
            let late = c.tick.due + 30 * MS;
            let told = |i| (i <= last).then_some(withheld);
            let mut e = told_by_all(&ticks[..60], told, late);
            passed_over(&mut e, &c, 60, MS, late, |_| false);
            assert_eq!(e.apart() != 0, last < 60, "{last}");
        }
    }

    // Engine 2 told that it committed the first ticks alike and fell silent.
    // It may have committed tick 20 from another read, and engine 3, which
    // withheld that one, no longer reports it. A stand too long to keep a
    // status of each tick puts the state in doubt for those it leaves out,
    // also where each engine told of every tick.
    #[test]
    fn a_tick_a_long_stand_leaves_out_puts_the_state_in_doubt() {
        for upto in [60, 300] {
            let c = at_ms(upto + 1);
            let now = c.tick.due;
            let mut cs = in_contact();
            cs[0].set_stateless(false);
            cs[1].set_status(&at_ms(1).tick, Kind::Committed, 0, 0, Ids::new(), u64::MAX);
            for i in 1..=upto + 1 {
                let kind = match i {
                    20 => Kind::Withheld,
                    _ => Kind::Committed,
                };
                cs[2].set_status(&at_ms(i).tick, kind, 0, 0, Ids::new(), u64::MAX);
            }
            round(&mut cs, 32 * MS, &[]);
            for t in (34 * MS..=now).step_by(PERIOD as usize) {
                round(&mut cs, t, &[(2, 1), (2, 3)]);
            }
            passed_over(&mut cs[0], &c, upto, MS, now, |_| false);
            assert_ne!(cs[0].apart(), 0, "{upto}");
        }
        let ticks: std::vec::Vec<_> = (1..=91).map(|i| at_ms(i).tick).collect();
        for (over, doubted) in [(90, false), (91, true)] {
            let c = at_ms(over + 1);
            let mut e = told_by_all(&ticks, |_| Some((Kind::Withheld, 0)), c.tick.due);
            passed_over(&mut e, &c, over, MS - 7, c.tick.due, |_| false);
            assert_eq!(e.apart() != 0, doubted, "{over}");
            assert_eq!(e.withdrawn(), Some(MS - 7), "{over}");
        }
    }

    // The status of a tick passed over tells the peers under its own index
    // that it was withheld, and that the state it was computed from is in
    // doubt: read as sound, it would keep them from a reset.
    #[test]
    fn a_tick_passed_over_is_reported_withheld_and_apart() {
        for doubted in [false, true] {
            let now = 119 * MS;
            let mut c = told_by_all(&[], |_| None, now);
            if doubted {
                c.misread(1);
            }
            let apart = c.apart();
            passed_over(&mut c, &at_tick(5), 2, 60 * MS, now, |_| false);
            let mut runs = std::vec::Vec::new();
            c.period(now, |_, r| runs = r.status.to_vec());
            let [run] = &runs[..] else {
                panic!("{runs:?}");
            };
            let told = (run.from, run.to, run.kind, run.digest);
            assert_eq!(told, (3, 5, Kind::Withheld, apart));
        }
    }

    // The naming that ends a mismatch puts an engine it does not name first in
    // shadow once: committed again above a state that holds it, it does not
    // put back one that left shadow since.
    #[test]
    fn a_naming_held_already_puts_no_engine_in_shadow_again() {
        use crate::store::Change;
        let mut cs = in_contact();
        cs[0].set_identity([7; 32], Default::default(), [0; 32]);
        cs[0].follow(Change::Committed(&naming(&[2], 1, 20 * MS, 1)), 0);
        cs[0].follow(Change::Committed(&naming(&[2], 7, 40 * MS, 2)), 0);
        assert!(cs[0].shadow());
        cs[0].set_shadow(false);
        cs[0].follow(Change::Committed(&naming(&[2], 7, 40 * MS, 2)), 0);
        assert!(!cs[0].shadow());
    }

    // Engine 1 stood still over tick 2, which its runtime withheld without a
    // step. Engine 2 may have committed it on that silence, so engine 1 stays
    // out of tick 3 until engine 2 tells, also where every state missed a read
    // and a naming puts engine 1 first. Without state it commits.
    #[test]
    fn a_tick_passed_over_counts_as_one_withheld() {
        use crate::store::Change;
        let c = at_tick(3);
        for (stateless, named, over, decision) in [
            (false, false, true, None),
            (false, true, true, None),
            (false, true, false, Some(Decision::Committed)),
            (true, false, true, Some(Decision::Committed)),
            (false, false, false, Some(Decision::Committed)),
        ] {
            let mut cs = in_contact();
            for e in &mut cs {
                e.set_built(true, false);
                e.set_processed(Some(60 * MS), None);
            }
            cs[0].set_stateless(stateless);
            if named {
                for e in &mut cs {
                    e.missed(1);
                    e.follow(Change::Committed(&naming(&[1], 0, 40 * MS, 7)), 0);
                }
            }
            if over {
                passed_over(&mut cs[0], &c, 1, 40 * MS, 0, |_| false);
            }
            for now in (TICK.due..=c.tick.due).step_by(PERIOD as usize) {
                round(&mut cs, now, &[]);
            }
            let case = format!("{stateless} {named} {over}");
            assert_eq!(step(&mut cs[0], &c, c.tick.due), decision, "{case}");
        }
    }

    // A naming from before a state was taken says nothing of that state, so
    // only one that comes later ends its shadow.
    #[test]
    fn a_naming_known_before_a_state_was_taken_does_not_end_its_shadow() {
        use crate::store::Change;
        for (known_before, shadow) in [(true, true), (false, false)] {
            let mut cs = in_contact();
            let order = naming(&[1], 0, 40 * MS, 7);
            if known_before {
                cs[0].follow(Change::Committed(&order), 0);
                cs[0].took_state(0);
            } else {
                cs[0].took_state(0);
                cs[0].follow(Change::Committed(&order), 0);
            }
            for now in (TICK.due..=70 * MS).step_by(PERIOD as usize) {
                round(&mut cs, now, &[]);
            }
            step(&mut cs[0], &at_tick(2), 70 * MS);
            assert_eq!(cs[0].shadow(), shadow, "known before: {known_before}");
        }
    }

    // A voter whose key differs from the baseline's withholds every tick
    // of an output from the output's first switch point at or after the
    // naming's apply point, without withdrawing, and commits again from
    // a naming of its own key. A tick past the apply point but before its
    // output's switch point, as inside an audio page, still commits.
    #[test]
    fn a_voter_of_another_key_withholds_from_its_outputs_switch_point() {
        use crate::store::Change;
        let mut cs = mismatched();
        for now in (TICK.due..=80 * MS).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        let inside = Computed {
            boundary: 20 * MS,
            ..at_tick(2)
        };
        let due = inside.tick.due;
        assert_eq!(step(&mut cs[0], &inside, due), Some(Decision::Committed));
        let k3 = at_tick(3);
        assert_eq!(step(&mut cs[0], &k3, k3.tick.due), Some(Decision::Withheld));
        assert_eq!(cs[0].withdrawn(), None);
        cs[0].follow(Change::Committed(&naming(&[1], 1, 100 * MS, 8)), 0);
        for now in (80 * MS..=140 * MS).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        let k5 = at_tick(5);
        assert_eq!(
            step(&mut cs[0], &k5, k5.tick.due),
            Some(Decision::Committed)
        );
    }

    /// Voter 1, of key 1, under a naming of key 2 from 40 ms, in contact
    /// with the others, which report no key.
    fn mismatched() -> std::vec::Vec<Contact> {
        use crate::store::Change;
        let mut cs = in_contact();
        cs[0].set_identity([1; 32], Default::default(), [0; 32]);
        for c in &mut cs {
            c.follow(Change::Committed(&naming(&[2], 2, 40 * MS, 7)), 0);
        }
        cs
    }

    // The key alone withholds a tick without withdrawing the voter; every
    // other cause withdraws it as it would any voter: a tick first looked
    // at past its commit bound, one decided with the clock unverified, and
    // one degraded with no evidence by the end of its hold.
    #[test]
    fn a_voter_of_another_key_withdraws_for_every_other_cause() {
        let k3 = at_tick(3);
        let due = k3.tick.due;
        let bound = due + T.d;
        let unverified = Computed {
            clock_verified: false,
            ..k3
        };
        let degraded = Computed { digest: 7, ..k3 };
        let cases: [(&str, &Computed, &[u64]); 4] = [
            ("the key alone", &k3, &[due]),
            ("late", &k3, &[bound]),
            ("clock unverified", &unverified, &[due]),
            ("degraded", &degraded, &[due, bound + T.w]),
        ];
        for (why, c, at) in cases {
            let mut cs = mismatched();
            for now in (TICK.due..=*at.last().unwrap()).step_by(PERIOD as usize) {
                round(&mut cs, now, &[]);
            }
            let decided: std::vec::Vec<_> =
                at.iter().map(|&now| step(&mut cs[0], c, now)).collect();
            assert_eq!(decided.last(), Some(&Some(Decision::Withheld)), "{why}");
            let withdrawn = cs[0].withdrawn().is_some();
            assert_eq!(withdrawn, why != "the key alone", "{why}");
        }
    }

    // A naming of its own key that names another first puts a voter of
    // another key in shadow: it withholds from where that naming applies
    // and commits again only after a unit equal to the baseline's. Its
    // first, the unit of tick 5, started where it entered shadow, so it
    // counts once the baseline's report of it arrives.
    #[test]
    fn a_voter_named_second_for_its_key_resumes_through_shadow() {
        use crate::report::UnitRecord;
        use crate::store::Change;
        let mut cs = mismatched();
        for c in &mut cs {
            c.follow(Change::Committed(&naming(&[3, 1], 1, 100 * MS, 8)), 0);
        }
        assert!(cs[0].shadow());
        let mut done = TICK.due;
        let mut decided = std::vec::Vec::new();
        for i in 5..=7 {
            let k = Computed {
                unit: Some(Unit::at(i, i * 20 * MS)),
                ..at_tick(i)
            };
            for now in (done..=k.tick.due).step_by(PERIOD as usize) {
                round(&mut cs, now, &[]);
            }
            done = k.tick.due;
            for c in &mut cs {
                c.record_unit(UnitRecord {
                    output: 0,
                    unit: i,
                    hash: 9,
                    fingerprint: 0,
                    whole: true,
                });
            }
            let baseline = step(&mut cs[2], &k, done);
            assert_eq!(baseline, Some(Decision::Committed), "tick {i}");
            round(&mut cs, done, &[]);
            decided.push(step(&mut cs[0], &k, done));
        }
        let (w, c) = (Some(Decision::Withheld), Some(Decision::Committed));
        assert_eq!(decided, [w, c.clone(), c]);
    }

    // A voter with no hashed output, named second for its key, enters
    // shadow when the naming commits, while its key is still not the one
    // in force, and leaves it unverified at the first whole unit it
    // computes once established: at the naming's apply point once its
    // join is done, or at its join, whichever comes later. It commits
    // from the next tick.
    #[test]
    fn an_unverified_voter_named_second_leaves_shadow_once_established() {
        use crate::store::Change;
        // The naming applies at tick 5; the join is done at tick 5 or 6.
        for (joined, leaves) in [(0, 5), (6 * 20 * MS, 6)] {
            let mut cs = mismatched();
            for c in &mut cs {
                c.set_built(true, false);
            }
            cs[0].took_state(0);
            cs[0].set_joined(joined);
            for c in &mut cs {
                c.follow(Change::Committed(&naming(&[3, 1], 1, 100 * MS, 8)), 0);
            }
            assert!(cs[0].shadow());
            let mut done = TICK.due;
            let mut decided = std::vec::Vec::new();
            for i in 3..=leaves + 1 {
                let k = at_tick(i);
                for now in (done..=k.tick.due).step_by(PERIOD as usize) {
                    round(&mut cs, now, &[]);
                }
                done = k.tick.due;
                let baseline = step(&mut cs[2], &k, done);
                assert_eq!(baseline, Some(Decision::Committed), "tick {i}");
                round(&mut cs, done, &[]);
                let d = step(&mut cs[0], &k, done);
                if d == Some(Decision::Withheld) {
                    let unit = Some(Unit::at(i, k.tick.start));
                    cs[0].leave_shadow_unverified(done, [(0, unit)].into_iter());
                }
                decided.push((i, d, cs[0].shadow()));
            }
            let (w, c) = (Some(Decision::Withheld), Some(Decision::Committed));
            let want: std::vec::Vec<_> = (3..=leaves + 1)
                .map(|i| match i {
                    i if i < leaves => (i, w.clone(), true),
                    i if i == leaves => (i, w.clone(), false),
                    i => (i, c.clone(), false),
                })
                .collect();
            assert_eq!(decided, want, "joined at {joined}");
        }
    }

    // A voter of another key than the naming's, joined and in shadow as a
    // fresh one is: a tick counts as withheld for its key alone only while
    // nothing else would have withheld it. The naming of its own key ends
    // that: in shadow it then has a unit to prove.
    #[test]
    fn only_a_clean_tick_in_time_is_withheld_for_the_key_alone() {
        const LATER: Tick = Tick {
            index: 5,
            start: 100 * MS,
            end: 120 * MS,
            due: 130 * MS,
            ..TICK
        };
        type Case = (&'static str, bool, fn(&mut Contact, &mut Computed) -> u64);
        let cases: [Case; 12] = [
            ("clean", true, |_, _| LATER.due),
            ("out of shadow", true, |c, _| {
                c.set_shadow(false);
                LATER.due
            }),
            ("late", false, |_, _| LATER.due + T.d),
            ("an input unread", false, |_, c| {
                c.digest = 7;
                LATER.due
            }),
            ("an entry learned late", false, |c, _| {
                let late = naming(&[2], 1, LATER.start, 9);
                c.follow(crate::store::Change::Committed(&late), LATER.due);
                LATER.due
            }),
            ("suspect", false, |_, c| {
                c.may_commit_through = false;
                LATER.due
            }),
            ("halted", false, |_, c| {
                c.halted = true;
                LATER.due
            }),
            ("clock", false, |_, c| {
                c.clock_verified = false;
                LATER.due
            }),
            ("diverged", false, |_, c| {
                c.diverged = true;
                LATER.due
            }),
            ("not joined", false, |c, _| {
                c.set_built(false, false);
                LATER.due
            }),
            ("no majority", false, |c, _| {
                *c = Contact::new(1, Role::Engine, T);
                c.set_identity([2; 32], Default::default(), [0; 32]);
                c.set_built(true, false);
                c.set_joined(0);
                c.set_shadow(true);
                c.follow(
                    crate::store::Change::Committed(&naming(&[2], 1, 40 * MS, 1)),
                    0,
                );
                LATER.due
            }),
            ("a naming of its key", false, |c, _| {
                c.follow(
                    crate::store::Change::Committed(&naming(&[2], 2, LATER.start, 2)),
                    0,
                );
                LATER.due
            }),
        ];
        for (what, alone, change) in cases {
            let mut cs = mesh();
            for (i, c) in cs.iter_mut().enumerate() {
                let key = if i == 0 { 2 } else { 1 };
                c.set_identity([key; 32], Default::default(), [0; 32]);
                c.set_built(true, false);
                c.set_joined(0);
                let first = naming(&[2], 1, 40 * MS, 1);
                c.follow(crate::store::Change::Committed(&first), 0);
            }
            cs[0].set_shadow(true);
            for now in (0..=LATER.due).step_by(PERIOD as usize) {
                round(&mut cs, now, &[]);
            }
            let mut c = Computed {
                tick: LATER,
                boundary: LATER.start,
                ..computed(0)
            };
            let now = change(&mut cs[0], &mut c);
            // The set stays in contact until then.
            for now in (LATER.due..=now).step_by(PERIOD as usize).skip(1) {
                round(&mut cs, now, &[]);
            }
            assert_eq!(
                step(&mut cs[0], &c, now),
                Some(Decision::Withheld),
                "{what}"
            );
            let branch = cs[0].take_branch().unwrap();
            assert_eq!(for_key_alone(&cs[0], &c, branch, now), alone, "{what}");
        }
    }

    // An engine of the old key, an engine of the new one and a witness. The
    // old key's log lags: reports alone tell it that the naming committed,
    // in time or past the deadline. The new key's log commits it in time or
    // late. The tick at the naming's apply point has one content: held
    // late by both, the same entry gives each key a digest of its own.
    #[test]
    fn a_log_that_lags_past_a_naming_leaves_one_key_to_a_tick() {
        use crate::store::Change;
        const LATER: Tick = Tick {
            index: 5,
            start: 100 * MS,
            end: 120 * MS,
            due: 130 * MS,
            ..TICK
        };
        let to = naming(&[2], 2, LATER.start, 2);
        let (in_time, late) = (12 * MS, 90 * MS);
        for (old, new) in [
            (in_time, in_time),
            (in_time, late),
            (late, in_time),
            (late, late),
        ] {
            let mut cs = mesh();
            cs[2] = Contact::new(3, Role::Witness, T);
            let mut config = Config::default();
            let voters = Fixed::from_slice(&[1, 2, 3]).unwrap();
            config.sets.push(voters).unwrap();
            cs[2].set_config(config, &[]);
            for (i, c) in cs.iter_mut().enumerate() {
                if i < 2 {
                    c.set_identity([i as u8 + 1; 32], Default::default(), [0; 32]);
                }
                c.follow(Change::Committed(&naming(&[1], 1, 40 * MS, 1)), 0);
                if i > 0 {
                    c.follow(Change::Stored(&to), 10 * MS);
                }
            }
            let mut decided = [None, None];
            for now in (10 * MS..=LATER.due + 40 * MS).step_by(PERIOD as usize) {
                if now == in_time {
                    cs[2].follow(Change::Committed(&to), now);
                }
                if now == new {
                    cs[1].follow(Change::Committed(&to), now);
                }
                // The witness's reports tell each engine of the commit.
                let cut = [(3, 1), (3, 2)];
                let cut: std::vec::Vec<_> = (cut.into_iter().zip([old, new]))
                    .filter(|(_, from)| now < *from)
                    .map(|(link, _)| link)
                    .collect();
                round(&mut cs, now, &cut);
                for v in 0..2 {
                    let c = Computed {
                        tick: LATER,
                        boundary: LATER.start,
                        rank: cs[v].rank(LATER.start),
                        ..computed(0)
                    };
                    if decided[v].is_none() {
                        decided[v] = step(&mut cs[v], &c, now);
                    }
                }
            }
            let commits = decided.iter().flatten();
            let commits = commits.filter(|d| **d != Decision::Withheld).count();
            assert_eq!(commits, 1, "known at {old}, {new}: {decided:?}");
        }
    }

    /// Three voters under a naming of key 1, the third of key 2, which a
    /// second naming in every log at `now` puts in force. Returns the
    /// voters, that naming's apply point and `now`.
    fn handed_over() -> (std::vec::Vec<Contact>, u64, u64) {
        use crate::store::Change;
        let mut cs = mesh();
        for (c, key) in cs.iter_mut().zip([1, 1, 2]) {
            c.set_identity([key; 32], Default::default(), [0; 32]);
            c.set_built(true, false);
            c.set_ready(true);
            c.follow(Change::Committed(&naming(&[1], 1, 40 * MS, 1)), 0);
        }
        let (now, at) = (50 * MS, 100 * MS);
        for t in (0..=now).step_by(PERIOD as usize) {
            for c in &mut cs {
                c.set_processed((t >= TICK.due).then_some(t), None);
            }
            round(&mut cs, t, &[]);
        }
        for c in &mut cs {
            c.follow(Change::Committed(&naming(&[3], 2, at, 2)), now);
        }
        (cs, at, now)
    }

    /// Runs exchanges from `from` to the time tick `i` is decided at, within
    /// its commit bound once they passed the fence, and returns that time.
    fn exchange_to(cs: &mut [Contact], from: u64, i: u64) -> u64 {
        let decide_at = at_tick(i).tick.due + 4 * MS;
        for t in (from..=decide_at).step_by(PERIOD as usize) {
            round(cs, t, &[]);
        }
        decide_at
    }

    // A roll that changes the key but no version: after a naming of the new
    // key every tick is committed by one key, the old one up to the switch
    // point and the new one from it.
    #[test]
    fn an_equal_versions_roll_hands_over_with_no_tick_withheld() {
        let (mut cs, at, now) = handed_over();
        let mut done = now;
        for i in 2..at / (20 * MS) + 4 {
            let k = at_tick(i);
            done = exchange_to(&mut cs, done, i);
            let decided: std::vec::Vec<_> = cs.iter_mut().map(|c| step(c, &k, done)).collect();
            let committed = |d: &Option<Decision>| d == &Some(Decision::Committed);
            let new = k.tick.start >= at;
            assert_eq!(
                decided.iter().map(committed).collect::<std::vec::Vec<_>>(),
                [!new, !new, new],
                "tick {i}"
            );
        }
    }

    // After the hand-over the voters of the old key commit nothing: the
    // leader counts them as not committing, and their units, hashed under
    // the old key, take no part in a verdict. Two of them would outvote
    // the new baseline and diverge it.
    #[test]
    fn the_old_keys_units_never_diverge_the_new_baseline() {
        use mfdk_time::{Harness, Rate};

        use crate::leader::Leader;
        use crate::report::UnitRecord;
        use crate::stamp::Lead;
        use crate::store::Change;
        let (mut cs, at, now) = handed_over();
        let first = at.div_ceil(20 * MS);
        let mut done = now;
        for i in 2..=first {
            let k = at_tick(i);
            done = exchange_to(&mut cs, done, i);
            for (c, key) in cs.iter_mut().zip([1, 1, 2]) {
                c.record_unit(UnitRecord {
                    output: 0,
                    unit: i,
                    hash: key,
                    fingerprint: 0,
                    whole: true,
                });
                step(c, &k, done);
            }
        }
        let next = first + 1;
        done = exchange_to(&mut cs, done, next);
        let committing: std::vec::Vec<_> = cs[0]
            .candidates(done)
            .iter()
            .map(|c| c.committing)
            .collect();
        assert_eq!(committing, [false, false, true]);
        let rate = Rate::new(50, 1).unwrap();
        let mut leader = Leader::new(Lead::new(&Harness, rate, 30 * MS), Default::default());
        let (verdicts, _) = leader.verify(&cs[0], 3, done);
        for (index, v) in (3..).zip(&verdicts) {
            let raft = openraft::Entry {
                log_id: openraft::LogId::new(openraft::CommittedLeaderId::new(1, 1), index),
                payload: openraft::EntryPayload::Normal(v.encode().unwrap()),
            };
            for c in &mut cs {
                c.follow(Change::Committed(&raft), done);
            }
        }
        assert_eq!(
            step(&mut cs[2], &at_tick(next), done),
            Some(Decision::Committed),
            "{verdicts:?}"
        );
    }

    // Ticks of 1 ms wait behind each other, each up to its hold end 18 ms
    // past its due time. A naming that applies meanwhile resumes the voter
    // at the tick it applies at: the ones before it, which nobody gives
    // evidence for, are withheld by then, and it commits in time. So it is
    // where engine 2 is heard through engine 3 alone; otherwise its evidence
    // may still arrive, and each tick waits its hold.
    #[test]
    fn a_naming_resumes_a_voter_behind_a_queue_of_short_ticks() {
        use crate::store::Change;
        const BAD: u64 = 40;
        const NAMED: u64 = 70;
        let tick = |index: u64| Computed {
            tick: Tick {
                output: 0,
                index,
                start: index * MS,
                end: (index + 1) * MS,
                due: (index + 11) * MS,
            },
            boundary: index * MS,
            ..computed(if index == BAD { 7 } else { 0 })
        };
        for cut in [&[(2, 1)][..], &[]] {
            let mut cs = mesh_of([Role::Engine, Role::Engine, Role::Witness]);
            cs[0].set_stateless(true);
            let (mut next, mut withheld) = (30, vec![]);
            for now in (0..120 * MS).step_by(MS as usize) {
                if now.is_multiple_of(PERIOD) {
                    cs[1].set_processed(Some(now), None);
                    round(&mut cs, now, cut);
                }
                if now == 45 * MS {
                    let order = naming(&[1], 0, NAMED * MS, 7);
                    cs[0].follow(Change::Committed(&order), now);
                }
                while let Some(d) = step(&mut cs[0], &tick(next), now) {
                    if d == Decision::Withheld {
                        withheld.push(next);
                    }
                    next += 1;
                }
                for later in next + 1..next + 30 {
                    hold_ahead(&mut cs[0], &tick(later), now);
                }
            }
            let through = (BAD..NAMED).collect::<std::vec::Vec<_>>();
            assert_eq!(
                withheld == through,
                !cut.is_empty(),
                "{cut:?}: {withheld:?}"
            );
            assert_eq!(cs[0].withdrawn().is_none(), !cut.is_empty(), "{cut:?}");
        }
    }

    // An order committed in time and naming a withdrawn replica its
    // baseline resumes it where the order applies; one naming it second,
    // or learned past its deadline, resumes nothing.
    #[test]
    fn a_rank_order_naming_a_withdrawn_replica_resumes_it_where_it_applies() {
        use openraft::{CommittedLeaderId, EntryPayload, LogId};

        use crate::entry::{Body, Entry};
        use crate::store::Change;

        const AT: u64 = 40 * MS;
        let mut cs = in_contact();
        let order = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::Baseline {
                order: vec![1, 2, 3],
                key: [0; 32],
                versions: Default::default(),
                apply_ns: AT,
            },
        };
        let raft = openraft::Entry::<crate::TypeConfig> {
            log_id: LogId::new(CommittedLeaderId::new(1, 1), 7),
            payload: EntryPayload::Normal(order.encode().unwrap()),
        };
        for (c, now) in [(0, 0), (1, 0), (2, AT)] {
            cs[c].withdraw(0);
            cs[c].follow(Change::Committed(&raft), now);
        }
        assert_eq!(
            [cs[0].rank(AT - 1), cs[0].rank(AT), cs[1].rank(AT)],
            [0, 0, 1]
        );
        assert_eq!(cs[2].rank(AT), 3, "learned late");
        let tick = |index: u64| Computed {
            tick: Tick {
                index,
                start: index * 20 * MS,
                end: (index + 1) * 20 * MS,
                due: (index + 1) * 20 * MS + 10 * MS,
                ..TICK
            },
            ..computed(0)
        };
        assert_eq!(step(&mut cs[0], &tick(0), TICK.due), None, "withdrawn");
        for now in (TICK.due..=70 * MS).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        assert_eq!(
            step(&mut cs[0], &tick(2), 70 * MS),
            Some(Decision::Committed)
        );
        assert_eq!(cs[0].withdrawn(), None);
        for (c, why) in [(1, "named second"), (2, "learned late")] {
            assert_ne!(
                step(&mut cs[c], &tick(2), 70 * MS),
                Some(Decision::Committed),
                "{why}"
            );
            assert_eq!(cs[c].withdrawn(), Some(0), "{why}");
        }
    }

    // 1 holds tick 0 for an entry it learned committed past its deadline.
    // The decision on that entry then commits, and the others commit the
    // tick with it applied. The content 1 holds lacks the entry, so it
    // keeps the digest it held the tick with and withholds.
    #[test]
    fn a_held_tick_keeps_its_digest_once_a_decision_settles_its_entry() {
        use openraft::{CommittedLeaderId, EntryPayload, LogId};

        use crate::entry::{Body, Entry};
        use crate::store::Change;

        let id = |index| LogId::new(CommittedLeaderId::new(1, 1), index);
        let mut cs = in_contact();
        cs[0].committed(id(5), TICK.start, None, TICK.start);
        assert_eq!(step(&mut cs[0], &computed(0), TICK.due), None, "held");
        let decide = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::Decide {
                index: 5,
                verdicts: vec![],
            },
        };
        let raft = openraft::Entry::<crate::TypeConfig> {
            log_id: id(6),
            payload: EntryPayload::Normal(decide.encode().unwrap()),
        };
        cs[0].follow(Change::Committed(&raft), TICK.due);
        let next = TICK.due + cs[0].timing(TICK.start).guard() + 1;
        assert!(!cs[0].in_doubt(next, TICK.due));
        for c in &mut cs[1..] {
            assert_eq!(step(c, &computed(0), TICK.due), Some(Decision::Committed));
        }
        round(&mut cs, TICK.due + PERIOD, &[]);
        assert_eq!(
            step(&mut cs[0], &computed(0), TICK.due + PERIOD),
            Some(Decision::Withheld)
        );
    }

    #[test]
    fn a_diverged_replica_withholds_every_tick_until_a_resync() {
        let mut cs = in_contact();
        cs[0].diverge();
        assert_eq!(
            step(&mut cs[0], &computed(0), TICK.due),
            Some(Decision::Withheld)
        );
        cs[0].resume();
        assert_eq!(cs[0].withdrawn(), Some(0), "no resume");
    }

    // A tick halted for a fault was not computed: withheld at once, clean
    // and fenced as it is, and the replica withdraws.
    #[test]
    fn a_halted_tick_is_withheld_and_withdraws_the_replica() {
        let mut cs = in_contact();
        let halted = Computed {
            halted: true,
            ..computed(0)
        };
        let decided = step(&mut cs[0], &halted, TICK.due);
        assert_eq!(decided, Some(Decision::Withheld));
        assert_eq!(cs[0].withdrawn(), Some(TICK.start));
        let mut cs = in_contact();
        let decided = step(&mut cs[0], &computed(0), TICK.due);
        assert_eq!(decided, Some(Decision::Committed));
    }

    // A committed decision restamps a command this replica already took
    // out and applied. The next tick it computes from that state, clean and
    // fenced, diverges it: it withholds that tick and every later one.
    #[test]
    fn a_tick_computed_from_a_diverged_state_diverges_the_replica() {
        use std::collections::BTreeMap;

        use openraft::{CommittedLeaderId, LogId};

        use crate::entry::{Body, Entry, Stamp, Verdict};
        use crate::state::State;
        use crate::timeline::Commands;

        let body = |body| {
            Entry {
                e_ns: 0,
                floor_ns: 0,
                body,
            }
            .encode()
            .unwrap()
        };
        let envelope = crate::admission::tests::envelope(1, None, 0);
        let stamp = Stamp {
            apply_at: TICK.start,
            floor: 0,
            lead: 0,
            late_by: 0,
            term: 1,
        };
        let decide = Body::Decide {
            index: 2,
            verdicts: vec![Verdict::Restamp {
                apply_ns: TICK.end,
                count: 1,
            }],
        };
        let mut commands = Commands::new(
            BTreeMap::from([("cut".into(), [1; 32])]),
            [0; 32],
            Default::default(),
        );
        let id = |index| LogId::new(CommittedLeaderId::new(1, 1), index);
        let enable = Body::EnableCommands(vec![("cut".into(), [1; 32])]);
        commands.apply(id(1), Some(&body(enable))).unwrap();
        let command = Body::Commands(vec![(envelope, stamp)]);
        commands.apply(id(2), Some(&body(command))).unwrap();
        assert_eq!(commands.advance(TICK.start, |_| false, |_| vec![]).len(), 1);
        commands.apply(id(3), Some(&body(decide))).unwrap();

        let mut cs = in_contact();
        let c = Computed {
            diverged: commands.diverged(),
            ..computed(0)
        };
        assert_eq!(step(&mut cs[0], &c, TICK.due), Some(Decision::Withheld));
        assert!(cs[0].diverged());
        let next = Computed {
            tick: Tick { index: 1, ..TICK },
            ..computed(0)
        };
        assert_eq!(step(&mut cs[0], &next, TICK.due), Some(Decision::Withheld));
    }

    // A voter whose own Departure committed writes until A: a tick before
    // A commits, a tick from A is withheld. A Departure not committed yet
    // changes nothing.
    #[test]
    fn a_departing_voter_withholds_from_its_departures_apply_point() {
        use crate::depart::{Class, Departure};
        let id = openraft::LogId::new(openraft::CommittedLeaderId::new(1, 1), 5);
        let cases = [
            (TICK.end, true, Decision::Committed),
            (TICK.start, false, Decision::Committed),
            (TICK.start, true, Decision::Withheld),
        ];
        for (a, committed, decision) in cases {
            let mut cs = in_contact();
            let d = Departure {
                voter: 1,
                class: Class::Roll,
                apply_ns: a,
            };
            cs[0].depart(Some(Class::Roll), true);
            cs[0].note_departure(id, d, committed);
            let decided = step(&mut cs[0], &computed(0), TICK.due);
            assert_eq!(decided, Some(decision), "{a} {committed}");
        }
        // Started again on the store it departed with, it commits: the
        // Departure was its former process's.
        let mut cs = in_contact();
        let d = Departure {
            voter: 1,
            class: Class::Roll,
            apply_ns: TICK.start,
        };
        cs[0].note_departure(id, d, true);
        let decided = step(&mut cs[0], &computed(0), TICK.due);
        assert_eq!(decided, Some(Decision::Committed), "started again");
    }

    /// How tick 1, which leaves engine 1 a state its peers do not hold,
    /// ended there.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Bad {
        /// Its lane withheld the tick, and the next one told of it.
        Told,
        /// A failed read, handed to the fence in time.
        Failed,
        /// A suspect result, handed to the fence in time.
        Suspect,
        /// As `Told`, on an engine withdrawn before it over a good tick:
        /// it holds ticks ahead while the one before the bad one waits for
        /// the committers' reports.
        Withdrawn,
        /// As `Failed`, with no peer's report of the tick before it expired.
        Unheard,
        /// As `Failed`, in shadow, while the good unit before it waits for
        /// the committers' reports.
        Shadow,
        /// Suspect on every engine, each with other bytes.
        Everywhere,
        /// As `Everywhere`, with no rank order in force.
        Unranked,
        /// A failed read committed through by rank, its peers withdrawn.
        Outranked,
        /// As `Told` and as `Suspect`, but the bytes were the right ones.
        ToldRight,
        SuspectRight,
    }

    /// Three engines at `rate` whose content is a state that folds what
    /// each tick read, or with `stateless` what the tick read alone. In
    /// tick 1 engine 1 read a fill. 1 s and 10 ticks, one report round
    /// every period. One unit a second is hashed whole, or `all` of them.
    /// Per tick, who committed what.
    fn folded(
        bad: Bad,
        (num, den): (u64, u64),
        all: bool,
        stateless: bool,
    ) -> std::vec::Vec<std::vec::Vec<(NodeId, u64)>> {
        use crate::report::UnitRecord;
        let start = |i: u64| i * 1_000 * MS * den / num;
        let second = num.div_ceil(den);
        let ticks = second + 10;
        let mut cs = mesh();
        for c in &mut cs {
            c.set_built(true, false);
            c.set_stateless(stateless);
        }
        cs[0].set_shadow(bad == Bad::Shadow);
        if bad == Bad::Withdrawn {
            cs[0].withdraw(0);
        }
        let (mut state, mut next) = ([0u64; 3], [0u64; 3]);
        let mut reset = [None; 3];
        let mut out = vec![vec![]; ticks as usize];
        let everywhere = matches!(bad, Bad::Everywhere | Bad::Unranked);
        let suspect = everywhere || matches!(bad, Bad::Suspect | Bad::SuspectRight);
        let right = matches!(bad, Bad::ToldRight | Bad::SuspectRight);
        let told = matches!(bad, Bad::Told | Bad::ToldRight | Bad::Withdrawn);
        // Tick 1 is due 10 ms after its end and expires 18 ms later.
        let deaf = match bad {
            Bad::Unheard => start(1)..start(2) + 30 * MS,
            Bad::Shadow => start(1)..start(2) + 12 * MS,
            Bad::Withdrawn => start(1) + 11 * MS..start(2) + 16 * MS,
            _ => 0..0,
        };
        for now in (0..start(ticks) + 40 * MS).step_by(PERIOD as usize) {
            let cut: &[_] = match deaf.contains(&now) {
                true => &[(2, 1), (3, 1)],
                false => &[],
            };
            round(&mut cs, now, cut);
            for i in 0..3 {
                let wrong = |index| index == 1 && (i == 0 || everywhere);
                let computed = |index| Computed {
                    tick: Tick {
                        index,
                        start: start(index),
                        end: start(index + 1),
                        due: start(index + 1) + 10 * MS,
                        ..TICK
                    },
                    digest: if wrong(index) && !suspect { 7 } else { 0 },
                    may_commit_through: !(wrong(index) && suspect),
                    rank: if bad == Bad::Unranked { 0 } else { i as u8 },
                    unit: Some(Unit::at(index, start(index))),
                    boundary: start(index),
                    ..computed(0)
                };
                while next[i] < ticks && now >= start(next[i] + 1) + 10 * MS {
                    let (index, wrong) = (next[i], wrong(next[i]));
                    let read = if wrong && !right {
                        90 + i as u64
                    } else {
                        index + 1
                    };
                    let fresh = stateless || reset[i] == Some(index);
                    let folded = crate::contact::mix(if fresh { 0 } else { state[i] }, read);
                    if wrong && told {
                        (state[i], next[i]) = (folded, 2);
                        continue;
                    }
                    if index == 2 && i == 0 && told {
                        cs[0].missed(start(2));
                    }
                    if index == 1 && i > 0 && bad == Bad::Outranked {
                        cs[i].withdraw(start(1));
                    }
                    cs[i].set_processed(Some(start(index + 1)), None);
                    let decided = step(&mut cs[i], &computed(index), now);
                    // The reducer reads each tick before it starts.
                    let read = (index..).find(|&k| start(k) > now).unwrap();
                    if cs[i].place_reset(start(read)) {
                        assert_eq!(reset[i].replace(read), None, "one reset");
                    }
                    let Some(d) = decided else {
                        let handed = |l: &u64| !(told && i == 0 && *l == 1);
                        for later in (index + 1..ticks.min(index + 32)).filter(handed) {
                            hold_ahead(&mut cs[i], &computed(later), now);
                        }
                        break;
                    };
                    (state[i], next[i]) = (folded, index + 1);
                    let unit = UnitRecord {
                        output: 0,
                        unit: index,
                        hash: folded,
                        fingerprint: 1,
                        whole: all || index.is_multiple_of(second),
                    };
                    if d != Decision::Withheld {
                        cs[i].record_unit(unit);
                        out[index as usize].push((i as NodeId + 1, folded));
                    } else if !wrong {
                        cs[i].record_shadow_unit(unit);
                    }
                }
            }
        }
        assert_eq!(next, [ticks; 3]);
        out
    }

    const RATES: [(u64, u64); 3] = [(25, 1), (50, 1), (60_000, 1_001)];

    /// No tick goes out with two contents, and with one engine apart both
    /// others commit every tick. Of ticks of 1 ms, 18 are due while a bad
    /// one waits for its hold end, and their engine is late for some.
    fn no_split(bad: Bad) {
        for rate in RATES.into_iter().chain([(1_000, 1)]) {
            for all in [true, false] {
                let ticks = folded(bad, rate, all, false);
                for (tick, out) in ticks.iter().enumerate() {
                    let least = match bad {
                        // Dark until the first tick on a fresh memory.
                        Bad::Everywhere | Bad::Unranked if (1..5).contains(&tick) => 0,
                        Bad::Everywhere | Bad::Unranked if rate.0 == 1_000 && tick < 40 => 0,
                        Bad::Everywhere | Bad::Unranked | Bad::Outranked => 1,
                        _ => 2,
                    };
                    assert!(out.len() >= least, "{bad:?} {rate:?} tick {tick}: {out:?}");
                    assert!(
                        out.iter().all(|c| c.1 == out[0].1),
                        "{bad:?} {rate:?} {all}: tick {tick} split: {out:x?}"
                    );
                }
                // With every memory holding a misread, the first one back on
                // air starts from the initial one, and else none does.
                let back = (2..).find(|&t: &usize| !ticks[t].is_empty()).unwrap();
                let initial = crate::contact::mix(0, back as u64 + 1);
                let everywhere = matches!(bad, Bad::Everywhere | Bad::Unranked);
                assert_eq!(ticks[back][0].1 == initial, everywhere, "{bad:?} {rate:?}");
            }
        }
    }

    // An engine whose state holds a fill its peers did not take never
    // commits beside them, though every later tick of it reads what theirs
    // read, whichever way its bad tick ended.
    #[test]
    fn a_state_apart_after_a_tick_it_was_told_of_commits_nothing() {
        no_split(Bad::Told);
    }

    #[test]
    fn a_state_apart_after_a_failed_read_commits_nothing() {
        no_split(Bad::Failed);
    }

    #[test]
    fn a_state_apart_after_a_suspect_tick_commits_nothing() {
        no_split(Bad::Suspect);
    }

    // A tick held ahead before the engine knew of its bad one was reported
    // under the peers' digest, on which they may have committed it.
    #[test]
    fn a_state_apart_commits_no_tick_it_held_ahead_of_the_bad_one() {
        no_split(Bad::Withdrawn);
    }

    #[test]
    fn a_state_apart_commits_nothing_though_no_peer_was_heard_to_commit() {
        no_split(Bad::Unheard);
    }

    #[test]
    fn a_unit_from_before_the_bad_tick_resumes_no_state_apart() {
        no_split(Bad::Shadow);
    }

    // A tick read before a snapshot lacks what the snapshot brought, though
    // no digest says so: a state carried on keeps that.
    #[test]
    fn a_tick_read_before_a_snapshot_leaves_the_state_apart() {
        for stateless in [false, true] {
            let mut cs = in_contact();
            let c = &mut cs[0];
            c.set_stateless(stateless);
            c.installed(openraft::LogId::default(), TICK.due);
            assert_eq!(step(c, &computed(0), TICK.due), Some(Decision::Withheld));
            assert_eq!(c.take_branch(), Some(Branch::Outdated));
            assert_eq!(c.apart() == 0, stateless);
        }
    }

    // Held ahead by an engine in doubt, a tick carries the digest no peer
    // has. One held ahead before the doubt keeps the digest peers may have
    // counted on, and is withheld.
    #[test]
    fn a_tick_held_ahead_never_counts_as_equal_to_a_state_apart() {
        for before in [false, true] {
            let mut cs = in_contact();
            for c in &mut cs {
                c.withdraw(0);
            }
            if before {
                hold_ahead(&mut cs[2], &computed(0), TICK.due);
            }
            cs[2].missed(TICK.end);
            for c in &mut cs {
                hold_ahead(c, &computed(0), TICK.due);
            }
            let digest = if before { 0 } else { cs[2].apart() };
            assert_eq!(cs[2].held(&TICK), Some(digest));
            round(&mut cs, TICK.due, &[]);
            let decided = step(&mut cs[2], &computed(0), TICK.due + PERIOD);
            assert_eq!(decided, before.then_some(Decision::Withheld));
        }
    }

    // A naming resumes the engine it puts first unverified, from shadow too.
    // An engine withdrawn over good ticks reads what that one reads, so only
    // a digest of its own keeps it from committing another state beside it.
    #[test]
    fn a_naming_of_another_puts_a_withdrawn_engine_with_a_state_in_doubt() {
        use crate::entry::{Body, Entry};
        use crate::store::Change;
        let tick = Tick {
            index: 1,
            start: 20 * MS,
            end: 40 * MS,
            due: 50 * MS,
            ..TICK
        };
        for (stateless, first, withdrawn, doubt) in [
            (false, 1, tick.start, true),
            (true, 1, tick.start, false),
            (false, 3, tick.start, false),
            (false, 1, tick.end, false),
        ] {
            let order = Entry {
                e_ns: 0,
                floor_ns: 0,
                body: Body::Baseline {
                    order: vec![first, 2],
                    key: [0; 32],
                    versions: Default::default(),
                    apply_ns: tick.start,
                },
            };
            let raft = openraft::Entry::<crate::TypeConfig> {
                log_id: openraft::LogId::new(openraft::CommittedLeaderId::new(1, 1), 7),
                payload: openraft::EntryPayload::Normal(order.encode().unwrap()),
            };
            let mut cs = in_contact();
            let c = &mut cs[2];
            c.set_stateless(stateless);
            c.withdraw(withdrawn);
            c.follow(Change::Committed(&raft), 0);
            let computed = Computed {
                tick,
                ..computed(0)
            };
            step(c, &computed, tick.due);
            assert_eq!(c.apart() != 0, doubt, "{stateless} {first} {withdrawn}");
        }
    }

    // A naming is stamped while no engine commits, and one can resume on a
    // unit before it applies. The engine named first then stays in shadow,
    // since it would commit another state beside that one: a peer that
    // withdrew, hangs or is silent, or a stateless component, holds it back
    // from nothing. One that only another voter hears counts as well.
    #[test]
    fn an_engine_named_first_stays_in_shadow_beside_a_peer_that_commits() {
        let at = 60 * MS;
        let tick = Tick {
            index: 3,
            start: at,
            end: 80 * MS,
            due: 90 * MS,
            ..TICK
        };
        let first = TICK.due + PERIOD;
        // Short ticks wait for their decision, so a report trails them.
        let trailing = at - 2 * (T.silence() + T.g);
        for (stateless, processed, withdrawn, heard, relayed, resumes) in [
            (false, Some(at), None, tick.due, true, false),
            (true, Some(at), None, tick.due, true, true),
            (false, Some(trailing), None, tick.due, true, false),
            (false, Some(trailing - 1), None, tick.due, true, true),
            (false, Some(at), Some(at), tick.due, true, true),
            (false, Some(at), None, first, false, true),
            (false, Some(trailing), None, first, true, false),
            (false, Some(trailing - 1), None, first, true, true),
            (true, Some(at), None, first, true, true),
            (false, Some(at), Some(at), first, true, true),
        ] {
            let mut cs = in_contact();
            cs[0].set_built(true, false);
            cs[0].set_processed(processed, None);
            if let Some(w) = withdrawn {
                cs[0].withdraw(w);
            }
            for now in (TICK.due..=tick.due).step_by(PERIOD as usize) {
                let cut = [(1, 3), (1, 2)];
                let cut = &cut[..1 + usize::from(!relayed)];
                round(&mut cs, now, if now > heard { cut } else { &[] });
            }
            let c = &mut cs[2];
            c.set_stateless(stateless);
            c.withdraw(at);
            c.set_shadow(true);
            for (order, at, index) in [([1, 2, 3], 0, 6), ([3, 1, 2], at, 7)] {
                let named = crate::contact::tests::naming(&order, 0, at, index);
                c.follow(crate::store::Change::Committed(&named), 0);
            }
            let computed = Computed {
                tick,
                ..computed(0)
            };
            step(c, &computed, tick.due);
            let case = format!("{stateless} {processed:?} {withdrawn:?} {heard} {relayed}");
            assert_eq!(!c.shadow(), resumes, "{case}");
            // Nor does it resume there once the peer stops.
            assert!(!c.named_from(at), "{case}");
        }
    }

    // Engine 1 holds tick 2 in doubt as a naming that puts it first applies.
    // The tick can still go to another, so engine 1 stays in doubt until it
    // commits it through, and beyond where it does not, or where engine 2 did
    // not tell yet what became of tick 1, which engine 1 withheld.
    #[test]
    fn a_tick_held_before_a_naming_resumes_its_first_engine_only_by_its_commit() {
        use crate::store::Change;
        let c = at_tick(2);
        for (others, before, decision) in [
            (
                Kind::Withheld,
                Kind::Withheld,
                Decision::Through(Ids::new()),
            ),
            (Kind::Withheld, Kind::Held, Decision::Through(Ids::new())),
            (Kind::Held, Kind::Withheld, Decision::Withheld),
        ] {
            let mut cs = in_contact();
            for e in &mut cs {
                e.set_built(true, false);
                e.missed(1);
                e.set_processed(Some(c.tick.start), None);
            }
            let earlier = at_tick(1).tick;
            for (e, kind) in cs.iter_mut().zip([Kind::Withheld, before, Kind::Withheld]) {
                let apart = e.apart();
                e.set_status(&earlier, kind, apart, 0, Ids::new(), u64::MAX);
            }
            for now in (TICK.due..c.tick.due).step_by(PERIOD as usize) {
                round(&mut cs, now, &[]);
            }
            assert_eq!(step(&mut cs[0], &c, c.tick.due), None);
            cs[0].follow(Change::Committed(&naming(&[1], 0, 40 * MS, 7)), 0);
            assert_eq!(step(&mut cs[0], &c, c.tick.due), None, "held");
            assert_ne!(cs[0].apart(), 0, "{others:?}: not resumed on a held tick");
            for e in &mut cs[1..] {
                e.set_status(&c.tick, others, e.apart(), 0, Ids::new(), u64::MAX);
            }
            cs[2].set_status(&c.tick, Kind::Withheld, 0, 0, Ids::new(), u64::MAX);
            // Engine 2 holds it at a better rank than the one engine 1 held
            // it at, and the word of its commit is still under way.
            let end = c.tick.due + T.d + T.w;
            let mut last = None;
            for now in (c.tick.due + PERIOD..=end).step_by(PERIOD as usize) {
                round(&mut cs, now, &[]);
                last = last.or_else(|| step(&mut cs[0], &c, now));
            }
            assert_eq!(last, Some(decision), "{others:?}");
            let over = (others, before) == (Kind::Withheld, Kind::Withheld);
            assert_eq!(cs[0].apart() == 0, over, "{others:?} {before:?}");
        }
    }

    // Engine 1 keeps the output by its rank, withdrawn as its state is in
    // doubt, and others resume on its units. Engine 3, named first before
    // that, stays out beside it while its own state is in doubt too: also
    // between two long ticks, where no report tells of one, and where the
    // report that tells of the commit tells that engine 1 withheld the next.
    // A commit longer ago than a report can trail does not count.
    #[test]
    fn an_engine_named_first_stays_out_beside_one_on_air_by_rank() {
        for (kind, then, in_doubt, leaves) in [
            (Kind::Committed, "on", true, true),
            (Kind::Committed, "between ticks", true, true),
            (Kind::Committed, "stood down", true, true),
            (Kind::Committed, "long ago", true, false),
            (Kind::Withheld, "on", true, false),
            (Kind::Committed, "on", false, false),
        ] {
            let mut cs = in_contact();
            for c in &mut cs {
                c.set_built(true, false);
            }
            let mut now = TICK.due + PERIOD;
            cs[0].set_processed(Some(TICK.end), None);
            cs[0].missed(1);
            cs[0].set_status(&TICK, kind, 7, 0, Ids::new(), now);
            cs[2].set_status(&TICK, Kind::Withheld, 7, 0, Ids::new(), u64::MAX);
            if then == "stood down" {
                let next = at_tick(1).tick;
                cs[0].set_status(&next, Kind::Withheld, 7, 0, Ids::new(), u64::MAX);
            }
            round(&mut cs, now, &[]);
            if then == "between ticks" {
                now += PERIOD;
                round(&mut cs, now, &[]);
            }
            if in_doubt {
                cs[2].missed(1);
            }
            let trail = 2 * (T.w + T.d + T.g);
            let t = TICK.end + if then == "long ago" { trail + 1 } else { 0 };
            let left = cs[2].leaves_naming(t, now);
            assert_eq!(left, leaves, "{kind:?} {then} {in_doubt}");
        }
    }

    // Engine 3 withheld a clean tick for another cause. Reports that show it
    // committed under another digest put its state in doubt, one under the
    // same digest does not, nor any about a tick from before it resumed.
    #[test]
    fn a_tick_a_peer_committed_from_other_reads_puts_the_state_in_doubt() {
        for (digest, resumed, stateless, doubt) in [
            (7, false, false, true),
            (0, false, false, false),
            (7, true, false, false),
            (7, false, true, false),
        ] {
            let mut cs = in_contact();
            cs[2].set_stateless(stateless);
            let status = |c: &mut Contact, kind, digest| {
                c.set_status(&TICK, kind, digest, 0, Ids::new(), u64::MAX);
            };
            status(&mut cs[2], Kind::Withheld, 0);
            cs[2].withdraw(TICK.start);
            if resumed {
                cs[2].resume();
            }
            status(&mut cs[0], Kind::Committed, digest);
            // What another peer that withheld it says changes nothing.
            status(&mut cs[1], Kind::Withheld, 0);
            round(&mut cs, TICK.due + PERIOD, &[(1, 3)]);
            round(&mut cs, TICK.due + 2 * PERIOD, &[]);
            let case = format!("{digest} {resumed} {stateless}");
            assert_eq!(cs[2].apart() != 0, doubt, "{case}");
        }
    }

    // Engine 3 withheld a tick for a command it holds unresolved, and engine 1
    // committed it from other commands. That puts the state of engine 3 in
    // doubt, but no reset cures it: only a read that failed counts as misread.
    #[test]
    fn a_tick_in_doubt_for_its_commands_alone_is_no_misread() {
        use openraft::{CommittedLeaderId, LogId};
        let mut bad = in_contact().remove(2);
        bad.set_stateless(false);
        bad.misread(1);
        for (digest, misread) in [(0, false), (5, true)] {
            let mut cs = in_contact();
            cs[2].set_stateless(false);
            let id = LogId::new(CommittedLeaderId::new(1, 1), 5);
            cs[2].committed(id, TICK.start, None, TICK.start);
            let late = TICK.due + cs[2].timing(TICK.start).d;
            let decided = step(&mut cs[2], &computed(digest), late);
            assert_eq!(decided, Some(Decision::Withheld));
            cs[0].set_status(&TICK, Kind::Committed, 7, 0, Ids::new(), u64::MAX);
            for k in 1..=2 {
                round(&mut cs, late + k * PERIOD, &[]);
            }
            assert_ne!(cs[2].apart(), 0, "{digest}");
            assert_eq!(cs[2].apart() == bad.apart(), misread, "{digest}");
        }
    }

    // Engine 3 is in shadow over a doubt. One that withheld a clean tick keeps
    // it there only while it can commit itself: not under another key, as in
    // a roll, nor while it departs or its clock is not verified.
    #[test]
    fn an_engine_that_cannot_commit_keeps_no_other_in_shadow() {
        for (peer, kept) in [
            ("able", true),
            ("other key", false),
            ("clock out", false),
            ("departing", false),
        ] {
            let mut cs = in_contact();
            for (i, c) in cs.iter_mut().enumerate() {
                let key = 1 + u8::from(i == 0 && peer == "other key");
                c.set_identity([key; 32], Default::default(), [0; 32]);
                c.set_built(true, false);
            }
            if peer == "clock out" {
                cs[0].clock_step(TICK.due);
            }
            if peer == "departing" {
                cs[0].depart(Some(crate::depart::Class::Eviction), false);
            }
            for (i, digest) in [(0, 0), (1, 8)] {
                cs[i].set_status(&TICK, Kind::Withheld, digest, 0, Ids::new(), u64::MAX);
            }
            let now = TICK.due + PERIOD;
            round(&mut cs, now, &[]);
            let order = naming(&[2], 1, 0, 1);
            cs[2].follow(crate::store::Change::Committed(&order), now);
            cs[2].missed(TICK.end);
            cs[2].set_shadow(true);
            assert_eq!(cs[2].shadowed(now), kept, "{peer}");
        }
    }

    // In a roll engine 3 waits under a new key, and engine 1 commits a bad
    // read under the old one. That says nothing of the state of engine 3.
    #[test]
    fn a_tick_committed_under_another_key_leaves_the_state_as_it_is() {
        for (key, doubt) in [(1, true), (2, false)] {
            let mut cs = in_contact();
            for (i, c) in cs.iter_mut().enumerate() {
                let key = if i == 2 { key } else { 1 };
                c.set_identity([key; 32], Default::default(), [0; 32]);
                c.set_built(true, false);
            }
            cs[2].set_status(&TICK, Kind::Withheld, 0, 0, Ids::new(), u64::MAX);
            cs[0].set_status(&TICK, Kind::Committed, 7, 0, Ids::new(), u64::MAX);
            round(&mut cs, TICK.due + PERIOD, &[]);
            assert_eq!(cs[2].apart() != 0, doubt, "key {key}");
        }
    }

    // Engine 3 in shadow withheld two ticks, the second read well. A unit
    // shows its state equal after the first. Engine 1 committed the second
    // from another read, so engine 3 is in doubt again, and it is not where
    // engine 1 read the same, in doubt itself or not.
    #[test]
    fn a_bad_read_on_air_after_the_unit_compared_puts_the_state_in_doubt() {
        let doubt = |c: &Contact| c.apart();
        for (bad, peer_in_doubt) in [(true, false), (true, true), (false, false), (false, true)] {
            let mut cs = in_contact();
            for c in &mut cs {
                c.set_built(true, false);
            }
            cs[2].missed(1);
            cs[2].set_shadow(true);
            if peer_in_doubt {
                cs[0].missed(1);
            }
            let (own, peer) = (doubt(&cs[2]), doubt(&cs[0]));
            let next = at_tick(2).tick;
            for t in [&TICK, &next] {
                cs[2].set_status(t, Kind::Withheld, own, 0, Ids::new(), u64::MAX);
            }
            cs[0].set_status(&TICK, Kind::Committed, peer, 0, Ids::new(), u64::MAX);
            let digest = peer ^ if bad { 7 } else { 0 };
            cs[0].set_status(&next, Kind::Committed, digest, 0, Ids::new(), u64::MAX);
            cs[2].resume_through(TICK.end);
            assert_eq!(doubt(&cs[2]), 0);
            for k in 1..=2 {
                round(&mut cs, next.due + k * PERIOD, &[]);
            }
            assert_eq!(doubt(&cs[2]) != 0, bad, "bad {bad}, {peer_in_doubt}");
        }
    }

    // Engine 3 withheld a tick. A peer that committed it under the same digest
    // shows its state is the set's, and so do all others together where each
    // withheld it. Without the word of one by the time the tick leaves the
    // reports, that one may have committed it from other reads.
    #[test]
    fn a_withheld_tick_a_peer_did_not_tell_of_puts_the_state_in_doubt() {
        let until = hold_cap(&T, TICK.due, 0);
        let (committed, withheld) = (Some(Kind::Committed), Some(Kind::Withheld));
        for (first, second, witness, doubt) in [
            (committed, None, false, false),
            (withheld, withheld, false, false),
            (withheld, None, true, false),
            (withheld, None, false, true),
            (withheld, Some(Kind::Held), false, true),
            (None, None, false, true),
        ] {
            let other = if witness { Role::Witness } else { Role::Engine };
            let mut cs = mesh_of([Role::Engine, other, Role::Engine]);
            for now in (0..TICK.due).step_by(PERIOD as usize) {
                round(&mut cs, now, &[]);
            }
            cs[2].set_status(&TICK, Kind::Withheld, 0, 0, Ids::new(), until);
            cs[2].withdraw(TICK.start);
            for (i, kind) in [first, second].into_iter().enumerate() {
                if let Some(kind) = kind {
                    cs[i].set_status(&TICK, kind, 0, 0, Ids::new(), until);
                }
            }
            round(&mut cs, until, &[]);
            let case = format!("{first:?} {second:?} {witness}");
            assert_eq!(cs[2].apart(), 0, "{case}: still in the reports");
            round(&mut cs, until + PERIOD, &[]);
            assert_eq!(cs[2].apart() != 0, doubt, "{case}");
        }
    }

    // An engine in shadow over a bad tick leaves the output to a peer that
    // commits, and to one whose state is not in doubt. Beside peers in doubt
    // too, or silent, it commits through by its rank, with no naming.
    #[test]
    fn a_state_in_doubt_leaves_shadow_only_while_no_better_one_is_heard() {
        for (kind, digest, heard, shadowed) in [
            (Kind::Committed, 7, true, true),
            (Kind::Withheld, 0, true, true),
            (Kind::Withheld, 7, true, false),
            (Kind::Committed, 7, false, false),
        ] {
            let mut cs = in_contact();
            for c in &mut cs {
                c.set_built(true, false);
            }
            cs[0].set_status(&TICK, kind, digest, 0, Ids::new(), u64::MAX);
            cs[1].set_status(&TICK, Kind::Withheld, 8, 0, Ids::new(), u64::MAX);
            let from = TICK.due + PERIOD;
            round(&mut cs, from, &[]);
            let c = &mut cs[2];
            c.missed(TICK.end);
            c.set_shadow(true);
            let now = from + if heard { 0 } else { T.silence() + 1 };
            let case = format!("{kind:?} {digest} {heard}");
            assert_eq!(c.shadowed(now), shadowed, "{case}");
        }
    }

    // The mark alone puts no engine back in doubt: a clean tick held under
    // it that expires after the engine resumed leaves the state as it is.
    #[test]
    fn a_tick_held_in_doubt_that_expires_after_a_resume_brings_no_doubt() {
        let mut cs = in_contact();
        let c = &mut cs[2];
        c.missed(TICK.end);
        assert_eq!(step(c, &computed(0), TICK.due), None);
        c.resume();
        assert_eq!(step(c, &computed(0), TICK.due + PERIOD), None);
        let decided = step(c, &computed(0), HOLD_END);
        assert_eq!(decided, Some(Decision::Withheld));
        assert_eq!(c.take_branch(), Some(Branch::Expired));
        assert_eq!(c.apart(), 0);
    }

    // Before any rank order every rank is 0. Of two engines that hold a tick
    // at one rank, the lower id commits it if its state is in doubt, on a
    // report that echoes one it sent past the fence point.
    #[test]
    fn at_equal_ranks_a_state_apart_commits_before_higher_ids_only() {
        let through = Evidence::Through(Ids::new());
        for (me, apart, deaf, expected) in [
            (0, true, false, through),
            (0, false, false, Evidence::Wait),
            (0, true, true, Evidence::Wait),
            (1, true, false, Evidence::Wait),
        ] {
            let mut cs = mesh();
            let mut now = 0;
            while now <= TICK.due {
                let cut = deaf && now >= TICK.end - T.w;
                round(&mut cs, now, if cut { &[(1, 2), (1, 3)] } else { &[] });
                now += PERIOD;
            }
            for c in &mut cs {
                c.set_status(&TICK, Kind::Held, 7, 1, Ids::new(), u64::MAX);
            }
            round(&mut cs, now, if deaf { &[(1, 2), (1, 3)] } else { &[] });
            if apart {
                cs[me].missed(TICK.end);
            }
            let evidence = cs[me].evidence(&TICK, 9, 1, now);
            assert_eq!(evidence, expected, "{me} {apart} {deaf}");
        }
    }

    // With every state apart, one engine commits by its rank and the others
    // follow none of it: the set stays on air without a split.
    #[test]
    fn of_states_all_apart_the_first_ranked_commits_alone() {
        no_split(Bad::Everywhere);
        no_split(Bad::Unranked);
    }

    // Engine 1 withheld a tick over a failed read. It resets its memory only
    // where no engine it hears has one without a misread, once per
    // [`RESET_EVERY`], and until the tick placed it neither commits nor
    // resumes.
    #[test]
    fn a_memory_is_reset_only_where_every_one_heard_holds_a_misread() {
        use crate::contact::RESET_EVERY;
        let peer = |c: &mut Contact, misread: bool| {
            if misread {
                c.misread(TICK.end);
            }
            c.set_status(&TICK, Kind::Withheld, c.apart(), 0, Ids::new(), u64::MAX);
        };
        for (second, third, doubted, resets) in [
            (true, true, false, true),
            (true, false, false, false),
            // In doubt, but over no read of its own.
            (true, false, true, false),
        ] {
            let mut cs = in_contact();
            for c in &mut cs {
                c.set_built(true, false);
            }
            peer(&mut cs[1], second);
            if doubted {
                cs[2].missed(TICK.end);
            }
            peer(&mut cs[2], third);
            cs[0].misread(TICK.end);
            let now = TICK.due + PERIOD;
            round(&mut cs, now, &[]);
            let c = &mut cs[0];
            let case = format!("{second} {third} {doubted}");
            assert_eq!(c.ask_reset(&TICK, now), resets, "{case}");
            if !resets {
                assert!(!c.place_reset(TICK.end), "{case}");
                continue;
            }
            assert!(c.place_reset(TICK.end) && !c.place_reset(TICK.end + MS));
            c.resume();
            assert!(c.withdrawn().is_some(), "not before the reset");
            assert!(c.resets_after(TICK.start) && !c.resets_after(TICK.end));
            // Not computed there, it is placed again.
            c.note_reset(TICK.end, true);
            assert!(c.place_reset(TICK.end + 20 * MS));
            // Withheld at once, so no peer waits for its word on the tick.
            let next = at_tick(1);
            let decided = step(c, &next, next.tick.due);
            assert_eq!(decided, Some(Decision::Withheld), "{case}");
            c.note_reset(TICK.end + 20 * MS, false);
            assert!(!c.resets_after(0));
            c.misread(TICK.end + 40 * MS);
            assert!(!c.ask_reset(&TICK, now + RESET_EVERY - 1), "too soon");
            assert!(c.ask_reset(&TICK, now + RESET_EVERY));
        }
    }

    // The memory of an engine on air is the set's, whatever it holds. One that
    // still joins has none.
    #[test]
    fn an_engine_on_air_keeps_a_peer_from_a_reset_and_one_that_joins_does_not() {
        use crate::contact::mark;
        for (kind, digest, built, resets) in [
            (Kind::Committed, mark(2, true), true, false),
            (Kind::Withheld, 0, false, true),
        ] {
            let mut cs = in_contact();
            for c in &mut cs {
                c.set_built(true, false);
                c.misread(1);
            }
            cs[1].set_built(built, false);
            cs[1].set_status(&TICK, kind, digest, 0, Ids::new(), u64::MAX);
            cs[2].set_status(
                &TICK,
                Kind::Withheld,
                mark(3, true),
                0,
                Ids::new(),
                u64::MAX,
            );
            let now = TICK.due + PERIOD;
            round(&mut cs, now, &[]);
            assert_eq!(cs[0].ask_reset(&TICK, now), resets, "{kind:?}");
        }
    }

    // Engine 1 withheld a tick over a failed read. Its memory holds a misread
    // where a peer committed the tick from another read, or may have.
    #[test]
    fn a_failed_read_is_a_misread_unless_no_peer_committed_it_otherwise() {
        use crate::contact::mark;
        use Kind::{Committed, Held, Withheld};
        for (second, third, misread) in [
            // Never on air.
            ((Withheld, 0), (Withheld, 7), false),
            // On air from the same fill, by one in doubt or not.
            ((Committed, 9), (Withheld, 0), false),
            ((Committed, 9 ^ mark(2, false)), (Held, 0), false),
            ((Committed, 9 ^ mark(2, true)), (Held, 0), false),
            ((Committed, 0), (Withheld, 0), true),
            ((Committed, 7), (Withheld, 0), true),
            // No word of what became of it.
            ((Withheld, 0), (Held, 0), true),
        ] {
            for left in [false, true] {
                let mut cs = in_contact();
                let until = TICK.due + PERIOD;
                for (c, (kind, digest)) in cs[1..].iter_mut().zip([second, third]) {
                    c.set_status(&TICK, kind, digest, 0, Ids::new(), u64::MAX);
                }
                cs[0].bad_read(&TICK, 9, until);
                assert_eq!(cs[0].apart(), mark(1, false));
                round(&mut cs, until, &[]);
                // It left the reports, or the engine is about to go on air.
                if left {
                    cs[0].period(until + 1, |_, _| ());
                } else {
                    cs[0].ask_reset(&TICK, until);
                }
                let case = format!("{second:?} {third:?} {left}");
                assert_eq!(cs[0].apart(), mark(1, misread), "{case}");
            }
        }
    }

    // A memory holds a misread until it is the set's: resumed on, taken from a
    // donor, or on air. Another doubt later is over no misread then. One
    // rebuilt in place is as it was.
    #[test]
    fn a_misread_is_forgotten_once_the_memory_is_the_sets() {
        use crate::contact::mark;
        let next = at_tick(1);
        let misread_after = |event: &dyn Fn(&mut Contact), read: &dyn Fn(&mut Contact)| {
            let mut cs = in_contact();
            for c in &mut cs {
                c.set_built(true, false);
            }
            read(&mut cs[0]);
            for c in &mut cs[1..] {
                c.set_status(&next.tick, Kind::Withheld, 0, 0, Ids::new(), u64::MAX);
            }
            for now in (TICK.due..=next.tick.due).step_by(PERIOD as usize) {
                round(&mut cs, now, &[]);
            }
            event(&mut cs[0]);
            cs[0].missed(next.tick.end);
            cs[0].apart() == mark(1, true)
        };
        let misread = |c: &mut Contact| c.misread(1);
        let failed = |c: &mut Contact| c.bad_read(&TICK, 9, u64::MAX);
        let rebuilt = |c: &mut Contact| {
            c.diverge();
            assert!(c.rebuild(next.tick.due));
        };
        assert!(misread_after(&|_| (), &misread));
        assert!(!misread_after(&|c| c.resume(), &misread));
        assert!(!misread_after(&|c| c.took_state(0), &misread));
        assert!(misread_after(&rebuilt, &misread));
        assert!(misread_after(&rebuilt, &failed), "judged before");
    }

    // Reads fail again within 60 s of a reset: the engine goes on air with the
    // memory it has, which is the set's from then on and never reset for them.
    #[test]
    fn a_misread_taken_on_air_resets_nothing_later() {
        use crate::contact::RESET_EVERY;
        let mut cs = in_contact();
        for c in &mut cs {
            c.set_built(true, false);
            c.misread(1);
            c.set_status(&TICK, Kind::Withheld, c.apart(), 0, Ids::new(), u64::MAX);
        }
        let now = TICK.due + PERIOD;
        round(&mut cs, now, &[]);
        assert!(cs[0].ask_reset(&TICK, now) && cs[0].place_reset(TICK.end));
        cs[0].note_reset(TICK.end, false);
        assert_eq!(cs[0].apart(), crate::contact::mark(1, false));
        cs[0].misread(1);
        let next = at_tick(1);
        for c in &mut cs[1..] {
            c.set_status(
                &next.tick,
                Kind::Withheld,
                c.apart(),
                0,
                Ids::new(),
                u64::MAX,
            );
        }
        for now in (now + PERIOD..=next.tick.due).step_by(PERIOD as usize) {
            round(&mut cs, now, &[]);
        }
        let decided = step(&mut cs[0], &next, next.tick.due);
        assert_eq!(decided, Some(Decision::Through(Ids::new())));
        assert!(!cs[0].ask_reset(&next.tick, now + RESET_EVERY));
    }

    // A naming that applied by the tick of a reset says nothing of the memory
    // the engine has from there.
    #[test]
    fn a_naming_applied_by_a_reset_resumes_no_engine_after_it() {
        let reset = 60 * MS;
        for (at, resumes) in [(40 * MS, false), (reset + 1, true)] {
            let mut cs = in_contact();
            let c = &mut cs[0];
            c.set_built(true, false);
            c.misread(1);
            let order = naming(&[1], 0, at, 7);
            c.follow(crate::store::Change::Committed(&order), 0);
            assert!(c.named_from(reset + 1));
            // By then it hears no engine without a misread.
            let alone = TICK.due + 1_000 * MS;
            assert!(c.ask_reset(&TICK, alone) && c.place_reset(reset));
            c.note_reset(reset, false);
            assert_eq!(c.named_from(reset + 1), resumes, "{at}");
        }
    }

    // Two engines that withheld a tick their peer committed from a fill do not
    // hold its state, and commit nothing beside it.
    #[test]
    fn a_state_apart_from_that_of_a_lone_committer_commits_nothing() {
        no_split(Bad::Outranked);
    }

    // An engine whose bad tick left its state right shows it by the first
    // whole unit begun after that tick, and commits again.
    #[test]
    fn an_engine_whose_state_is_right_after_all_commits_again() {
        for bad in [Bad::ToldRight, Bad::SuspectRight] {
            for rate in RATES {
                for all in [true, false] {
                    let ticks = folded(bad, rate, all, false);
                    let whole = if all {
                        3
                    } else {
                        rate.0.div_ceil(rate.1) as usize
                    };
                    for (tick, out) in ticks.iter().enumerate() {
                        let settled = tick < 1 || tick > whole + 2;
                        let expected = if settled { 3 } else { 2 };
                        assert!(
                            out.len() >= expected,
                            "{bad:?} {rate:?} {all} {tick}: {out:?}"
                        );
                        assert!(out.iter().all(|c| c.1 == out[0].1), "{bad:?}: {out:?}");
                    }
                }
            }
        }
    }

    // A component that carries nothing computes the next tick as its peers
    // do, so its engine commits every tick but the bad one.
    #[test]
    fn a_stateless_engine_withholds_its_bad_tick_alone() {
        for bad in [Bad::Told, Bad::Failed, Bad::Suspect] {
            for rate in RATES {
                let ticks = folded(bad, rate, false, true);
                for (tick, out) in ticks.iter().enumerate() {
                    let expected = if tick == 1 { 2 } else { 3 };
                    assert_eq!(out.len(), expected, "{bad:?} {rate:?} tick {tick}");
                    assert!(out.iter().all(|c| c.1 == out[0].1), "{bad:?} {out:?}");
                }
            }
        }
    }
}
