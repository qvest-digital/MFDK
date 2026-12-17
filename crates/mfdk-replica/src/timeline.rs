//! The commands the log admitted, in the order they apply.
//!
//! [`Commands`] is the replicated [`State`] of a function's command log.
//! At each commit it runs the admission layer and files every admitted
//! command under (apply point, log index, position in entry). The
//! replica takes commands out through [`Commands::due`] as its apply
//! deadline passes their apply points, so a command scheduled far ahead
//! holds back none stamped earlier.

use std::collections::BTreeMap;

use openraft::LogId;

use crate::admission::{Admission, Admitted, entry_lacking};
use crate::entry::{Body, CommandDigest, CommandId, Entry, Envelope};
use crate::state::State;
use crate::store::Store;
use crate::{Error, NodeId};

/// Where a command applies: apply point, log index, position in entry.
pub type Slot = (u64, u64, u32);

/// The command log's state. A snapshot holds the admission state and the
/// commands not yet taken out by [`Commands::due`].
pub struct Commands {
    /// The command digests of this build.
    known: BTreeMap<String, CommandDigest>,
    admission: Admission,
    pending: BTreeMap<Slot, Envelope>,
    /// What admission did with each command since the last
    /// [`Commands::take_outcomes`], by log index. Not part of a snapshot.
    outcomes: Vec<(u64, CommandId, Admitted)>,
}

/// Refuses, with exit 78, every entry `store` holds or later stores that
/// enables or uses a command digest outside `known`.
pub fn guard(store: &Store, known: BTreeMap<String, CommandDigest>) -> Result<(), Error> {
    store.guard(
        move |body| match entry_lacking(&Entry::decode(body)?, &known) {
            Some((command, _)) => Err(Error::UnknownDigest { command }),
            None => Ok(()),
        },
    )
}

impl Commands {
    /// An empty command log for a build that knows the commands `known`.
    pub fn new(known: BTreeMap<String, CommandDigest>) -> Commands {
        Commands {
            known,
            admission: Admission::default(),
            pending: BTreeMap::new(),
            outcomes: Vec::new(),
        }
    }

    pub fn admission(&self) -> &Admission {
        &self.admission
    }

    /// The admitted commands whose apply point is at or before `through`,
    /// in apply order, taken out of the timeline.
    pub fn due(&mut self, through: u64) -> Vec<(Slot, Envelope)> {
        let later = self.pending.split_off(&(through.saturating_add(1), 0, 0));
        std::mem::replace(&mut self.pending, later)
            .into_iter()
            .collect()
    }

    /// What admission did with each command committed since the last
    /// call, in log order.
    pub fn take_outcomes(&mut self) -> Vec<(u64, CommandId, Admitted)> {
        std::mem::take(&mut self.outcomes)
    }
}

impl State for Commands {
    fn apply(&mut self, log_id: LogId<NodeId>, body: Option<&[u8]>) -> Result<(), Error> {
        let Some(body) = body else {
            return Ok(());
        };
        let entry = Entry::decode(body)?;
        if let Some((command, _)) = entry_lacking(&entry, &self.known) {
            return Err(Error::UnknownDigest { command });
        }
        let index = log_id.index;
        let outcomes = self.admission.admit(index, &entry)?;
        if let Body::Commands(commands) = entry.body {
            for (position, ((envelope, stamp), (id, admitted))) in
                commands.into_iter().zip(outcomes).enumerate()
            {
                if admitted == Admitted::Yes {
                    let slot = (stamp.apply_at, index, position as u32);
                    self.pending.insert(slot, envelope);
                }
                self.outcomes.push((index, id, admitted));
            }
        }
        Ok(())
    }

    fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(&(&self.admission, &self.pending)).expect("the state encodes")
    }

    fn decode(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let (admission, pending): (Admission, _) =
            postcard::from_bytes(bytes).map_err(|e| Error::StateUndecodable(e.to_string()))?;
        if let Some((command, _)) = admission.lacking(&self.known) {
            return Err(Error::UnknownDigest { command });
        }
        self.admission = admission;
        self.pending = pending;
        self.outcomes.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use openraft::CommittedLeaderId;

    use super::*;
    use crate::entry::{Idem, Late, Principal, Receipt, Stamp, When};

    const S: u64 = 1_000_000_000;

    fn at(index: u64) -> LogId<NodeId> {
        LogId::new(CommittedLeaderId::new(1, 1), index)
    }

    fn command(id: u8, key: Option<&str>, apply_at: u64) -> (Envelope, Stamp) {
        let envelope = Envelope {
            id: CommandId([id; 16]),
            idem: key.map(|k| Idem {
                iss: "iss".into(),
                sub: "sub".into(),
                key: k.into(),
                payload: [0; 32],
            }),
            principal: Principal::default(),
            name: "cut".into(),
            digest: [1; 32],
            args: vec![id],
            requested: When::Immediate,
            late: Late::Earliest,
            expires: None,
            received: Receipt { replica: 1, tai: 0 },
        };
        let stamp = Stamp {
            apply_at,
            floor: S,
            lead: 0,
            late_by: 0,
            term: 1,
        };
        (envelope, stamp)
    }

    fn body(body: Body) -> Vec<u8> {
        let entry = Entry {
            e_ns: S,
            floor_ns: S,
            body,
        };
        entry.encode().unwrap()
    }

    fn known() -> Commands {
        Commands::new(BTreeMap::from([("cut".into(), [1; 32])]))
    }

    fn enabled() -> Commands {
        let mut c = known();
        let enable = body(Body::EnableCommands(vec![("cut".into(), [1; 32])]));
        c.apply(at(1), Some(&enable)).unwrap();
        c
    }

    #[test]
    fn a_far_future_command_holds_back_none_stamped_after_it() {
        let mut c = enabled();
        let far = body(Body::Commands(vec![command(1, None, 3600 * S)]));
        let near = body(Body::Commands(vec![
            command(2, None, 2 * S),
            command(3, None, 2 * S),
        ]));
        c.apply(at(2), Some(&far)).unwrap();
        c.apply(at(3), Some(&near)).unwrap();
        let due: Vec<_> = c.due(2 * S).into_iter().map(|(s, e)| (s, e.id)).collect();
        assert_eq!(
            due,
            [
                ((2 * S, 3, 0), CommandId([2; 16])),
                ((2 * S, 3, 1), CommandId([3; 16]))
            ]
        );
        assert!(c.due(3599 * S).is_empty());
        assert_eq!(c.due(3600 * S).len(), 1);
    }

    #[test]
    fn a_duplicate_or_refused_command_never_reaches_the_timeline() {
        let mut c = enabled();
        let first = body(Body::Commands(vec![command(1, Some("k"), 2 * S)]));
        let resend = body(Body::Commands(vec![command(2, Some("k"), 2 * S)]));
        c.apply(at(2), Some(&first)).unwrap();
        c.apply(at(3), Some(&resend)).unwrap();
        assert_eq!(c.due(u64::MAX).len(), 1);
        assert_eq!(
            c.take_outcomes(),
            [
                (2, CommandId([1; 16]), Admitted::Yes),
                (
                    3,
                    CommandId([2; 16]),
                    Admitted::Duplicate(CommandId([1; 16]))
                )
            ]
        );
    }

    #[test]
    fn a_snapshot_carries_admission_and_the_timeline() {
        let mut c = enabled();
        let first = body(Body::Commands(vec![command(1, Some("k"), 9 * S)]));
        c.apply(at(2), Some(&first)).unwrap();
        let mut restored = known();
        restored.decode(&c.encode()).unwrap();
        let resend = body(Body::Commands(vec![command(2, Some("k"), 9 * S)]));
        restored.apply(at(3), Some(&resend)).unwrap();
        assert!(matches!(
            restored.take_outcomes()[..],
            [(3, _, Admitted::Duplicate(_))]
        ));
        assert_eq!(restored.due(9 * S).len(), 1);
    }

    #[test]
    fn a_snapshot_enabling_a_digest_the_build_lacks_is_refused() {
        let mut other = Commands::new(BTreeMap::from([("cut".into(), [2; 32])]));
        let err = other.decode(&enabled().encode()).unwrap_err();
        assert_eq!(err.exit_code(), 78);
    }

    #[test]
    fn an_entry_another_build_wrote_stops_the_log() {
        let mut c = enabled();
        let err = c.apply(at(2), Some(&[0xff, 0xff, 0xff])).unwrap_err();
        assert_eq!(err.exit_code(), 78);
    }

    #[test]
    fn an_entry_needing_a_digest_the_build_lacks_stops_the_log_at_apply() {
        let mut other = Commands::new(BTreeMap::from([("cut".into(), [2; 32])]));
        let enable = body(Body::EnableCommands(vec![("cut".into(), [1; 32])]));
        let err = other.apply(at(1), Some(&enable)).unwrap_err();
        assert_eq!(err.exit_code(), 78);
        assert!(other.admission().enabled().is_empty());
    }
}
