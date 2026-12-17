//! The baseline: the order in which the engine replicas rank.
//!
//! A held tick commits through on another replica's status only if that
//! replica holds it at a lower rank, so the order decides whose content
//! continues when replicas differ. The leader names the order in a
//! `Baseline` entry; rank 0 is the baseline.
//!
//! ```text
//! candidate: heard, clock verified, not excluded, state built
//! order:     not filling, then ready, then not diverged, then by id
//! naming:    on a change of order, one naming in flight at a time
//! apply at:  no earlier than P + one unit + D + w + L
//! ```
//!
//! A replica that learned the naming only past its apply deadline ranks
//! after every named one, since the others may have ranked it before it
//! knew. A withdrawn replica the order names resumes at its apply point.

use crate::NodeId;

/// How long a naming stays in flight before the leader names again.
pub const INFLIGHT: u64 = 1_000_000_000;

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
}

/// The order to name: the candidates that may be named, best first.
pub fn order(candidates: &[Candidate]) -> Vec<NodeId> {
    let mut named: Vec<_> = candidates
        .iter()
        .filter(|c| c.heard && c.clock_verified && !c.excluded && c.built)
        .collect();
    named.sort_by_key(|c| (c.filling, !c.ready, c.diverged, c.id));
    named.into_iter().map(|c| c.id).collect()
}

/// The earliest apply point of a naming: past the floor `p`, one unit, D,
/// w and the lead `l`, so every replica applies it at a unit boundary it
/// has not computed yet.
pub fn start_bound(p: u64, unit: u64, d: u64, w: u64, l: u64) -> u64 {
    p + unit + d + w + l
}

/// The leader's naming state.
#[derive(Default)]
pub struct Naming {
    named: Vec<NodeId>,
    sent: Option<u64>,
}

impl Naming {
    /// The order to name at `now`, if it differs from the last named one
    /// and no naming is in flight.
    pub fn next(&mut self, order: Vec<NodeId>, now: u64) -> Option<Vec<NodeId>> {
        let in_flight = self.sent.is_some_and(|at| now < at + INFLIGHT);
        if order.is_empty() || order == self.named || in_flight {
            return None;
        }
        self.named = order.clone();
        self.sent = Some(now);
        Some(order)
    }

    /// The naming committed: the next may follow at once.
    pub fn committed(&mut self) {
        self.sent = None;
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

    fn ready(id: NodeId) -> Candidate {
        Candidate {
            id,
            heard: true,
            clock_verified: true,
            built: true,
            ready: true,
            ..Candidate::default()
        }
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
    fn a_changed_order_is_named_once_the_last_naming_left_flight() {
        let mut n = Naming::default();
        assert_eq!(n.next(vec![1, 2], 0), Some(vec![1, 2]));
        assert_eq!(n.next(vec![1, 2], INFLIGHT), None, "unchanged");
        assert_eq!(n.next(vec![2, 1], INFLIGHT - 1), None, "in flight");
        assert_eq!(n.next(vec![2, 1], INFLIGHT), Some(vec![2, 1]));
        n.committed();
        assert_eq!(n.next(vec![1, 2], INFLIGHT + 1), Some(vec![1, 2]));
        assert_eq!(n.next(vec![], 9 * INFLIGHT), None, "nobody to name");
    }

    #[test]
    fn a_replica_not_named_or_named_late_ranks_after_every_named_one() {
        let order = [3, 1, 2];
        assert_eq!([rank(&order, 3, false), rank(&order, 2, false)], [0, 2]);
        assert_eq!(rank(&order, 3, true), 3);
        assert_eq!(rank(&order, 4, false), 3);
        assert_eq!(start_bound(10, 20, 3, 2, 5), 40);
    }
}
