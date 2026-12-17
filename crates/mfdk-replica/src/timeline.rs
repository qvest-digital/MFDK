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

    fn entry(e_ns: u64, floor_ns: u64, commands: Vec<(Envelope, Stamp)>) -> Vec<u8> {
        let entry = Entry {
            e_ns,
            floor_ns,
            body: Body::Commands(commands),
        };
        entry.encode().unwrap()
    }

    /// Applies entries of 256 commands of `args` bytes, carrying `e` and
    /// `floor`, the i-th at `apply(i)`, until one is refused, and returns
    /// how many were admitted.
    fn fill(
        c: &mut Commands,
        index: &mut std::ops::RangeFrom<u64>,
        (e, floor): (u64, u64),
        args: usize,
        apply: impl Fn(u64) -> u64,
    ) -> usize {
        let mut admitted = 0;
        loop {
            let batch = (0..256)
                .map(|i| {
                    let (mut e, stamp) = command(2, None, apply(i));
                    e.args = vec![0; args];
                    (e, stamp)
                })
                .collect();
            let batch = entry(e, floor, batch);
            c.apply(at(index.next().unwrap()), Some(&batch)).unwrap();
            for (_, _, outcome) in c.take_outcomes() {
                if outcome != Admitted::Yes {
                    return admitted;
                }
                admitted += 1;
            }
        }
    }

    // The caps bound the MFDK's part while the replica's engine lags E by
    // up to one lead. A full dedup set, a full pending set E has passed
    // but the engine has not taken out, and a full pending set at the
    // floor and an hour ahead encode to at most 1 MiB for every envelope
    // size. The smallest envelopes fill the most slots; larger ones the
    // most bytes.
    #[test]
    fn a_snapshot_a_lead_behind_with_both_caps_full_fits_the_mfdk_state_bound() {
        use crate::admission::{KEY_BYTES, PENDING_BYTES};
        let lead = 40_000_000;
        let mut largest = 0;
        for args in (0..=256).step_by(8) {
            let mut c = enabled();
            let mut index = 2..;
            // Keyed commands E passed: dedup records, taken out at once.
            for i in 0..600 {
                let key = format!("{i:0900}");
                let one = entry(2 * S, 2 * S, vec![command(1, Some(&key), S)]);
                c.apply(at(index.next().unwrap()), Some(&one)).unwrap();
            }
            assert_eq!(c.due(S).len(), 600);
            c.take_outcomes();
            // A full set at the floor, then entries whose E passes it:
            // admission counts it no more, the engine has yet to take it.
            let floor = 2 * S + lead;
            let passed = fill(&mut c, &mut index, (2 * S, floor), args, |_| floor);
            let e = floor + 1;
            let ahead = |i| if i % 2 == 0 { e + lead } else { 3600 * S };
            let counted = fill(&mut c, &mut index, (e, e + lead), args, ahead);
            assert!(passed > 0 && counted > 0);
            assert_eq!(c.pending.len(), passed + counted);
            let bytes = c.encode().len() as u64;
            assert!(
                bytes <= crate::store::MFDK_STATE_MAX,
                "{bytes} bytes at {args}"
            );
            largest = largest.max(bytes);
        }
        assert!(
            largest > KEY_BYTES + 2 * PENDING_BYTES - (16 << 10),
            "{largest}"
        );
        let mut c = enabled();
        let far = entry(S, S, vec![command(1, Some("k"), 3600 * S)]);
        c.apply(at(2), Some(&far)).unwrap();
        let mut restored = known();
        restored.decode(&c.encode()).unwrap();
        assert_eq!(restored.encode(), c.encode());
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
