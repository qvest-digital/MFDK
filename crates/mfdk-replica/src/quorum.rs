//! The leader's quorum gate. openraft 0.9.26 keeps a leader that no quorum
//! acknowledges, so the MFDK gates it instead of stepping it down: past
//! the election timeout without a quorum's acknowledgement the leader
//! stamps and appends nothing, answers forwarded writes with the retry
//! answer, gives up the registrar role and stops its heartbeats, so the
//! others elect within the leader lease plus one election timeout. Its
//! heartbeats come back at the start of every term it leads, and once the
//! contact exchange shows majority contact again.

use openraft::ServerState;

use crate::Raft;

/// Feeds `raft`'s metrics and the contact exchange's `majority_contact` to
/// `gate`, and applies the heartbeat setting it returns. `now_ms` is a
/// monotonic clock.
pub fn check(gate: &mut CheckQuorum, raft: &Raft, majority_contact: bool, now_ms: u64) {
    let observed = {
        let metrics = raft.metrics();
        let m = metrics.borrow();
        Observed {
            leader: m.state == ServerState::Leader,
            term: m.current_term,
            quorum_ack_ms: m.millis_since_quorum_ack,
            majority_contact,
            now_ms,
        }
    };
    if let Some(on) = gate.observe(observed) {
        raft.runtime_config().heartbeat(on);
    }
}

/// What the gate reads each period.
#[derive(Clone, Copy, Debug)]
pub struct Observed {
    pub leader: bool,
    pub term: u64,
    /// openraft's `millis_since_quorum_ack`; `None` before a quorum first
    /// acknowledged the term.
    pub quorum_ack_ms: Option<u64>,
    pub majority_contact: bool,
    /// A monotonic clock, in ms.
    pub now_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gate {
    Open,
    /// Heartbeats off.
    Shut,
    /// Heartbeats on again; open once a quorum acknowledges.
    Reopening,
}

/// The gate of one voter.
///
/// ```
/// use mfdk_replica::quorum::{CheckQuorum, Observed};
/// let mut gate = CheckQuorum::new(300);
/// let at = |now_ms, ack| Observed {
///     leader: true, term: 2, quorum_ack_ms: Some(ack), majority_contact: false, now_ms,
/// };
/// assert_eq!(gate.observe(at(0, 0)), None);
/// assert!(gate.may_lead());
/// // No quorum for longer than the election timeout: heartbeats off.
/// assert_eq!(gate.observe(at(301, 301)), Some(false));
/// assert!(!gate.may_lead());
/// ```
#[derive(Debug)]
pub struct CheckQuorum {
    timeout_ms: u64,
    gate: Gate,
    term: u64,
    /// When this voter first saw itself lead `term`.
    since_ms: u64,
    handing_over: bool,
}

impl CheckQuorum {
    /// `timeout_ms` is the minimum election timeout.
    pub fn new(timeout_ms: u64) -> CheckQuorum {
        CheckQuorum {
            timeout_ms,
            gate: Gate::Open,
            term: 0,
            since_ms: 0,
            handing_over: false,
        }
    }

    /// While a hand-over by silence runs, the gate leaves the heartbeats
    /// to it.
    pub fn hand_over(&mut self, running: bool) {
        self.handing_over = running;
    }

    /// Whether this voter leads within its quorum: it may stamp, append,
    /// answer forwarded writes and hold the registrar role.
    pub fn may_lead(&self) -> bool {
        self.gate == Gate::Open && !self.handing_over && self.term != 0
    }

    /// Takes one observation and returns the heartbeat setting to apply,
    /// when it changes.
    pub fn observe(&mut self, o: Observed) -> Option<bool> {
        if !o.leader {
            self.term = 0;
            return None;
        }
        let mut heartbeat = None;
        if o.term != self.term {
            if self.gate != Gate::Open {
                heartbeat = Some(true);
            }
            self.gate = Gate::Open;
            self.term = o.term;
            self.since_ms = o.now_ms;
        }
        if self.handing_over {
            return heartbeat;
        }
        let age = o
            .quorum_ack_ms
            .unwrap_or(o.now_ms.saturating_sub(self.since_ms));
        let cut_off = age > self.timeout_ms;
        let (gate, change) = match self.gate {
            Gate::Open if cut_off => (Gate::Shut, Some(false)),
            Gate::Shut if o.majority_contact => (Gate::Reopening, Some(true)),
            Gate::Reopening if !o.majority_contact => (Gate::Shut, Some(false)),
            Gate::Reopening if !cut_off => (Gate::Open, None),
            same => (same, None),
        };
        self.gate = gate;
        change.or(heartbeat)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn led(term: u64, now_ms: u64, ack: Option<u64>, contact: bool) -> Observed {
        Observed {
            leader: true,
            term,
            quorum_ack_ms: ack,
            majority_contact: contact,
            now_ms,
        }
    }

    #[test]
    fn a_leader_within_its_quorum_keeps_leading() {
        let mut gate = CheckQuorum::new(300);
        for now in (0..10_000).step_by(100) {
            assert_eq!(gate.observe(led(1, now, Some(100), true)), None);
            assert!(gate.may_lead());
        }
    }

    #[test]
    fn a_leader_never_acknowledged_is_timed_from_its_term_start() {
        let mut gate = CheckQuorum::new(300);
        assert_eq!(gate.observe(led(1, 1000, None, false)), None);
        assert_eq!(gate.observe(led(1, 1300, None, false)), None);
        assert_eq!(gate.observe(led(1, 1301, None, false)), Some(false));
        assert!(!gate.may_lead());
    }

    #[test]
    fn majority_contact_turns_heartbeats_back_on_until_a_quorum_acknowledges() {
        let mut gate = CheckQuorum::new(300);
        assert_eq!(gate.observe(led(1, 0, Some(400), false)), Some(false));
        assert_eq!(gate.observe(led(1, 100, Some(500), false)), None);
        assert_eq!(gate.observe(led(1, 200, Some(600), true)), Some(true));
        // Still unacknowledged: heartbeats stay on, nothing is stamped.
        assert_eq!(gate.observe(led(1, 300, Some(700), true)), None);
        assert!(!gate.may_lead());
        // Contact lost again before any acknowledgement.
        assert_eq!(gate.observe(led(1, 400, Some(800), false)), Some(false));
        assert_eq!(gate.observe(led(1, 500, Some(900), true)), Some(true));
        assert_eq!(gate.observe(led(1, 600, Some(50), true)), None);
        assert!(gate.may_lead());
    }

    #[test]
    fn heartbeats_come_back_at_the_next_term_it_leads() {
        let mut gate = CheckQuorum::new(300);
        assert_eq!(gate.observe(led(1, 0, Some(400), false)), Some(false));
        let follower = Observed {
            leader: false,
            ..led(2, 100, None, false)
        };
        assert_eq!(gate.observe(follower), None);
        assert!(!gate.may_lead());
        assert_eq!(gate.observe(led(3, 200, None, false)), Some(true));
        assert!(gate.may_lead());
    }

    #[test]
    fn a_hand_over_by_silence_keeps_the_gate_off_the_heartbeats() {
        let mut gate = CheckQuorum::new(300);
        gate.hand_over(true);
        assert_eq!(gate.observe(led(1, 0, Some(10_000), false)), None);
        assert!(!gate.may_lead());
        gate.hand_over(false);
        assert_eq!(gate.observe(led(1, 100, Some(10_100), false)), Some(false));
    }
}
