//! Membership changes: the voter set grows and shrinks by two, so its
//! count stays odd at every step.
//!
//! openraft moves from one voter set to the next through a joint
//! configuration; the contact core counts both halves meanwhile. A
//! learner is promoted only once the set's first timing entry committed,
//! since it fences under the values in force, only once it caught up with
//! the log, and only while it reports the leader's config hash: a replica
//! of another instance never votes. Voters that leave are removed in
//! pairs as they depart.
//!
//! ```text
//! 3 --(two learners caught up)--> joint(3, 5) --> 5
//! 5 --(two voters leaving)------> joint(5, 3) --> 3
//! ```

use std::collections::BTreeSet;

use crate::NodeId;
use crate::report::MEMBERS;

/// What the leader knows of one learner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Learner {
    pub id: NodeId,
    /// Its log holds the leader's commit index.
    pub caught_up: bool,
    /// It reports the leader's config hash.
    pub same_config: bool,
}

/// The voter set to change to from `voters`, towards `target` voters, or
/// `None` while no step can be taken. A step adds the two learners of
/// lowest id that may be promoted, or removes the two voters of `leaving`
/// of lowest id. `timing` says whether the set's first timing entry
/// committed. A target that is even, zero or above the member cap is
/// never reached.
///
/// ```
/// use std::collections::BTreeSet;
/// use mfdk_replica::membership::{Learner, next};
/// let three = BTreeSet::from([1, 2, 3]);
/// let learner = |id| Learner { id, caught_up: true, same_config: true };
/// let to = next(&three, &[learner(5), learner(4)], &[], 5, true);
/// assert_eq!(to, Some(BTreeSet::from([1, 2, 3, 4, 5])));
/// // Before the first timing entry no learner is promoted.
/// assert_eq!(next(&three, &[learner(5), learner(4)], &[], 5, false), None);
/// ```
pub fn next(
    voters: &BTreeSet<NodeId>,
    learners: &[Learner],
    leaving: &[NodeId],
    target: usize,
    timing: bool,
) -> Option<BTreeSet<NodeId>> {
    if target.is_multiple_of(2) || target > MEMBERS {
        return None;
    }
    let mut to = voters.clone();
    if voters.len() < target {
        if !timing {
            return None;
        }
        let mut ready: Vec<NodeId> = learners
            .iter()
            .filter(|l| l.caught_up && l.same_config && !voters.contains(&l.id))
            .map(|l| l.id)
            .collect();
        ready.sort_unstable();
        ready.dedup();
        let [a, b, ..] = ready[..] else {
            return None;
        };
        to.extend([a, b]);
    } else if voters.len() > target {
        let mut gone: Vec<NodeId> = leaving
            .iter()
            .copied()
            .filter(|v| voters.contains(v))
            .collect();
        gone.sort_unstable();
        gone.dedup();
        let [a, b, ..] = gone[..] else {
            return None;
        };
        to.remove(&a);
        to.remove(&b);
    } else {
        return None;
    }
    (!to.len().is_multiple_of(2)).then_some(to)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn learner(id: NodeId) -> Learner {
        Learner {
            id,
            caught_up: true,
            same_config: true,
        }
    }

    #[test]
    fn a_set_grows_by_two_learners_that_caught_up_and_share_the_config() {
        let three = BTreeSet::from([1, 2, 3]);
        let behind = Learner {
            caught_up: false,
            ..learner(4)
        };
        let other = Learner {
            same_config: false,
            ..learner(6)
        };
        assert_eq!(
            next(&three, &[behind, learner(5), other], &[], 5, true),
            None
        );
        let to = next(
            &three,
            &[behind, learner(7), learner(5), other],
            &[],
            7,
            true,
        );
        assert_eq!(to, Some(BTreeSet::from([1, 2, 3, 5, 7])));
    }

    #[test]
    fn a_set_shrinks_by_two_leaving_voters_and_never_to_an_even_count() {
        let five = BTreeSet::from([1, 2, 3, 4, 5]);
        assert_eq!(next(&five, &[], &[5], 3, true), None, "one leaving");
        assert_eq!(
            next(&five, &[], &[5, 4, 9], 3, true),
            Some(BTreeSet::from([1, 2, 3]))
        );
        assert_eq!(next(&five, &[], &[5, 4], 4, true), None, "even");
        assert_eq!(next(&five, &[learner(6)], &[], 5, true), None, "there");
        assert_eq!(
            next(&five, &[learner(6), learner(7)], &[], 9, true),
            None,
            "cap"
        );
    }
}
