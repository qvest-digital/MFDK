//! The leader's decision on a command an engine voter held unresolved.
//!
//! An entry some voter holds unresolved applies nowhere until the leader
//! decides each of its commands, in this order:
//!
//! ```text
//! applied by a voter that held it in time  -> Stands
//! asked to be refused when late            -> Void(Late)
//! a later command sets an overlapping key  -> Void(Superseded)
//! restamped RESTAMPS_MAX times already     -> Void(Late)
//! otherwise                                -> Restamp at the earliest point
//! ```
//!
//! A command that already shaped some voter's state stands. A later
//! command counts when it is later in the log and applies after the late
//! one's apply point, at or before the point a restamp would give it: a
//! restamp would revert it. Two keys overlap when one is the other or a
//! prefix of it by whole JSON Pointer segments, so a coarse key voids more
//! late commands but never reverts a newer one. Every command counts as
//! setting the keys it names until commands declare their effect.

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
    /// The JSON Pointers it sets.
    pub keys: &'a [String],
}

/// The verdict on `c`, given the keys of each later command a restamp to
/// `restamp_at` would revert.
pub fn verdict<'a>(
    c: &Unresolved<'_>,
    later: impl Iterator<Item = &'a [String]>,
    restamp_at: u64,
) -> Verdict {
    if c.applied {
        return Verdict::Stands;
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
}
