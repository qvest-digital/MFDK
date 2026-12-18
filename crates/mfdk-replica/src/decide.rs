//! The leader's decisions on a command: one an engine voter held
//! unresolved, and one engine voters faulted on.
//!
//! An entry some voter holds unresolved applies nowhere until the leader
//! decides each of its commands, in this order:
//!
//! ```text
//! applied by a voter that held it in time  -> Stands
//! its lock released before it applied      -> Void(ActivationLate)
//! asked to be refused when late            -> Void(Late)
//! a later `set` sets an overlapping key    -> Void(Superseded)
//! restamped RESTAMPS_MAX times already     -> Void(Late)
//! otherwise                                -> Restamp at the earliest point
//! ```
//!
//! A command that already shaped some voter's state stands. A later
//! command counts when it is later in the log and applies after the late
//! one's apply point, at or before the point a restamp would give it: a
//! restamp would revert it. Two keys overlap when one is the other or a
//! prefix of it by whole JSON Pointer segments, so a coarse key voids more
//! late commands but never reverts a newer one. Only a command declared
//! `effect = set` counts: a `step` depends on what it applies after, so
//! it voids nothing. A command whose lock was released is never
//! restamped, since a command admitted after the release may set what it
//! sets.
//!
//! A command an engine voter faulted on, in `reduce`, `derive` or
//! `process`, is decided by [`on_fault`] once every live engine voter
//! reported it applied or faulted, or its tick's hold cap passed:
//!
//! ```text
//! no live engine voter faulted on it           -> Stands
//! a majority of engine voters faulted on it,
//!   or no live engine voter applied it         -> Void, by the stage
//! one faulted, every other live one applied it -> Resync the one
//! any other split                              -> Void, by the stage
//! ```
//!
//! A fault is a replica's own report, not a hash verdict, so at two live
//! engines a split of one and one resyncs the one that faulted, whichever
//! of them is the baseline.

use serde::{Deserialize, Serialize};

use crate::NodeId;
use crate::entry::{Late, Verdict, Void};

/// The most restamps for lateness before a command is voided.
pub const RESTAMPS_MAX: u8 = 3;

/// What the leader knows of one command an engine voter held unresolved.
pub struct Unresolved<'a> {
    pub late: Late,
    /// Restamps for lateness so far.
    pub restamps: u8,
    /// Some voter that held it in time processed past its apply point.
    pub applied: bool,
    /// It was scheduled under `lock: scheduled`, and holds no lock now.
    pub released: bool,
    /// The JSON Pointers it sets.
    pub keys: &'a [String],
}

/// The verdict on `c`, given the keys of each later `set` a restamp to
/// `restamp_at` would revert.
pub fn verdict<'a>(
    c: &Unresolved<'_>,
    later: impl Iterator<Item = &'a [String]>,
    restamp_at: u64,
) -> Verdict {
    if c.applied {
        return Verdict::Stands;
    }
    if c.released {
        return Verdict::Void(Void::ActivationLate);
    }
    if c.late == Late::Reject {
        return Verdict::Void(Void::Late);
    }
    let mut later = later;
    let superseded = later.any(|keys| {
        keys.iter()
            .any(|l| c.keys.iter().any(|k| covers(l, k) || covers(k, l)))
    });
    if superseded {
        return Verdict::Void(Void::Superseded);
    }
    if c.restamps >= RESTAMPS_MAX {
        return Verdict::Void(Void::Late);
    }
    Verdict::Restamp {
        apply_ns: restamp_at,
        count: c.restamps + 1,
    }
}

/// Whether setting the JSON Pointer `later` sets everything under `key`:
/// `later` equals it or is a prefix of it by whole segments.
pub fn covers(later: &str, key: &str) -> bool {
    key.strip_prefix(later)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The function a fault was raised in, and the reason of the Void that
/// drops the command for it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    Reduce,
    Derive,
    Process,
}

impl Stage {
    /// The reason of a Void for a fault in this stage, as a refused
    /// command's answer and the voided-command count name it.
    pub fn reason(self) -> &'static str {
        match self {
            Stage::Reduce => "reduce_fault",
            Stage::Derive => "derive_fault",
            Stage::Process => "process_fault",
        }
    }
}

/// What one live engine voter reports of a command some engine voter
/// faulted on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    /// It applied the command and processed past the tick it applies in.
    Applied,
    /// It faulted on the command, or on the tick the command applies in.
    Faulted(Stage),
    /// Neither yet.
    Pending,
}

/// The leader's verdict on a command some engine voter faulted on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultVerdict {
    /// Not yet decided.
    Wait,
    /// It stands, and no live engine voter halts on it.
    Stands,
    /// It stands; the one voter that faulted resyncs from a donor.
    Resync(NodeId),
    /// Voided for a fault in this stage; halted voters skip it.
    Void(Stage),
}

/// The verdict on a command from what each live engine voter reports of
/// it, `seen`, in a set of `engines` engine voters. A voter still pending
/// holds the verdict back until `capped`: its tick's hold cap passed. The
/// stage of a Void is the one most voters faulted in, the earlier stage
/// on a tie.
pub fn on_fault(engines: usize, seen: &[(NodeId, Seen)], capped: bool) -> FaultVerdict {
    let count = |of: &dyn Fn(&Seen) -> bool| seen.iter().filter(|(_, s)| of(s)).count();
    let pending = count(&|s| *s == Seen::Pending);
    if pending > 0 && !capped {
        return FaultVerdict::Wait;
    }
    let applied = count(&|s| *s == Seen::Applied);
    let faulted = count(&|s| matches!(s, Seen::Faulted(_)));
    // max_by_key keeps the last of equal counts: the stages go latest
    // first, so a tie names the earlier.
    let stage = [Stage::Process, Stage::Derive, Stage::Reduce]
        .into_iter()
        .max_by_key(|stage| count(&|s| *s == Seen::Faulted(*stage)))
        .expect("three stages");
    match seen.iter().find(|(_, s)| matches!(s, Seen::Faulted(_))) {
        None => FaultVerdict::Stands,
        Some(_) if faulted > engines / 2 || applied == 0 => FaultVerdict::Void(stage),
        Some((one, _)) if faulted == 1 && pending == 0 => FaultVerdict::Resync(*one),
        Some(_) => FaultVerdict::Void(stage),
    }
}

/// The tick at which a majority of `engines` engine voters halted with no
/// command applied in it, from the tick each halted voter reports: the
/// alarm `process_fault_unattributed`, with no command to void.
pub fn unattributed(engines: usize, halted: &[u64]) -> Option<u64> {
    halted
        .iter()
        .copied()
        .find(|t| halted.iter().filter(|h| *h == t).count() > engines / 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(k: &[&str]) -> Vec<String> {
        k.iter().map(|k| k.to_string()).collect()
    }

    fn c(late: Late, restamps: u8, applied: bool, k: &[String]) -> Unresolved<'_> {
        Unresolved {
            late,
            restamps,
            applied,
            released: false,
            keys: k,
        }
    }

    const AT: u64 = 9;

    #[test]
    fn a_command_some_voter_applied_stands_whatever_else_holds() {
        let k = keys(&["/gain"]);
        let later = [keys(&["/gain"])];
        let v = verdict(
            &c(Late::Reject, 3, true, &k),
            later.iter().map(|k| &k[..]),
            AT,
        );
        assert_eq!(v, Verdict::Stands);
    }

    #[test]
    fn the_verdicts_follow_their_order() {
        let k = keys(&["/gain"]);
        let none: [Vec<String>; 0] = [];
        let later = [keys(&["/mute"]), keys(&["/gain"])];
        let of = |c: &Unresolved<'_>, l: &[Vec<String>]| verdict(c, l.iter().map(|k| &k[..]), AT);
        assert_eq!(
            of(&c(Late::Reject, 0, false, &k), &later),
            Verdict::Void(Void::Late)
        );
        let superseded = Verdict::Void(Void::Superseded);
        assert_eq!(of(&c(Late::Earliest, 3, false, &k), &later), superseded);
        assert_eq!(
            of(&c(Late::Earliest, 3, false, &k), &none),
            Verdict::Void(Void::Late)
        );
        let restamp = Verdict::Restamp {
            apply_ns: AT,
            count: 3,
        };
        assert_eq!(of(&c(Late::Earliest, 2, false, &k), &none), restamp);
    }

    // A late command whose lock was released is voided rather than
    // restamped, refused or superseded; one some voter applied stands.
    #[test]
    fn a_late_command_whose_lock_was_released_is_voided_activation_late() {
        let k = keys(&["/route"]);
        let later = [keys(&["/route"])];
        let of = |c: &Unresolved<'_>| verdict(c, later.iter().map(|k| &k[..]), AT);
        let released = |late, applied| Unresolved {
            released: true,
            ..c(late, 0, applied, &k)
        };
        let void = Verdict::Void(Void::ActivationLate);
        assert_eq!(of(&released(Late::Earliest, false)), void);
        assert_eq!(of(&released(Late::Reject, false)), void);
        assert_eq!(Void::ActivationLate.reason(), "activation_late");
        assert_eq!(of(&released(Late::Earliest, true)), Verdict::Stands);
    }

    // A restamp past a later command setting any overlapping key would
    // revert that key, whichever of the two is the coarser.
    #[test]
    fn a_command_is_superseded_by_a_later_one_on_any_overlapping_key() {
        assert!(covers("/a", "/a/b") && covers("/a/b", "/a/b"));
        assert!(!covers("/a/b", "/a") && !covers("/a", "/ab"));
        let of = |own: &[&str], later: &[&str]| {
            let (own, later) = (keys(own), [keys(later)]);
            verdict(
                &c(Late::Earliest, 0, false, &own),
                later.iter().map(|k| &k[..]),
                AT,
            )
        };
        let superseded = Verdict::Void(Void::Superseded);
        assert_eq!(of(&["/a"], &["/a/b"]), superseded, "finer later key");
        assert_eq!(of(&["/a/b"], &["/a"]), superseded, "coarser later key");
        assert_eq!(of(&["/a", "/c"], &["/a"]), superseded, "one key of two");
        assert!(matches!(of(&["/a"], &["/ab"]), Verdict::Restamp { .. }));
        assert!(
            matches!(of(&[], &["/a"]), Verdict::Restamp { .. }),
            "a command without keys"
        );
    }

    use FaultVerdict::{Resync, Stands, Void as Voided, Wait};
    use Seen::{Applied, Faulted, Pending};
    use Stage::{Derive, Process, Reduce};

    // A fault every replica raises alike is the function's, not one
    // replica's: no replica holds a state with the command applied.
    #[test]
    fn a_fault_on_every_engine_voids_the_command_by_its_stage() {
        let all = [
            (1, Faulted(Process)),
            (2, Faulted(Process)),
            (3, Faulted(Process)),
        ];
        assert_eq!(on_fault(3, &all, false), Voided(Process));
        let alone = [(1, Faulted(Reduce))];
        assert_eq!(
            on_fault(3, &alone, true),
            Voided(Reduce),
            "no voter applied it"
        );
    }

    #[test]
    fn one_fault_beside_engines_that_applied_resyncs_the_one() {
        let seen = [(1, Applied), (2, Faulted(Reduce)), (3, Applied)];
        assert_eq!(on_fault(3, &seen, false), Resync(2));
        // Two engines and a witness: the one that faulted resyncs, the
        // baseline too.
        let pair = [(1, Faulted(Derive)), (2, Applied)];
        assert_eq!(on_fault(2, &pair, false), Resync(1));
    }

    #[test]
    fn a_verdict_waits_for_every_live_engine_or_the_hold_cap() {
        let seen = [(1, Faulted(Process)), (2, Pending), (3, Applied)];
        assert_eq!(on_fault(3, &seen, false), Wait);
        assert_eq!(
            on_fault(3, &seen, true),
            Voided(Process),
            "not every other voter applied it"
        );
    }

    #[test]
    fn any_other_split_is_voided() {
        let two = [
            (1, Faulted(Process)),
            (2, Faulted(Process)),
            (3, Applied),
            (4, Applied),
            (5, Applied),
        ];
        assert_eq!(on_fault(5, &two, false), Voided(Process), "two of five");
        let three = [
            (1, Faulted(Derive)),
            (2, Faulted(Derive)),
            (3, Faulted(Derive)),
            (4, Applied),
            (5, Applied),
        ];
        assert_eq!(on_fault(5, &three, false), Voided(Derive), "a majority");
    }

    #[test]
    fn a_command_no_live_engine_faulted_on_stands() {
        let seen = [(1, Applied), (2, Applied)];
        assert_eq!(on_fault(3, &seen, false), Stands);
    }

    #[test]
    fn the_void_names_the_stage_most_voters_faulted_in() {
        let most = [
            (1, Faulted(Process)),
            (2, Faulted(Reduce)),
            (3, Faulted(Process)),
        ];
        assert_eq!(on_fault(3, &most, false), Voided(Process));
        let tie = [(1, Faulted(Process)), (2, Faulted(Derive))];
        assert_eq!(on_fault(2, &tie, false), Voided(Derive));
    }

    #[test]
    fn a_majority_halted_at_one_tick_without_a_command_is_unattributed() {
        assert_eq!(unattributed(3, &[7, 7]), Some(7));
        assert_eq!(unattributed(3, &[7, 8]), None);
        assert_eq!(unattributed(2, &[4]), None, "one of two engines");
        assert_eq!(unattributed(2, &[4, 4]), Some(4));
        assert_eq!(unattributed(5, &[3, 3]), None);
        assert_eq!(unattributed(5, &[3, 9, 3, 3]), Some(3));
    }
}
