//! The commands the log admitted, in the order they apply.
//!
//! [`Commands`] is the replicated [`State`] of a function's command log.
//! At each commit it runs the admission layer and files every admitted
//! command under (apply point, log index, position in entry). The
//! replica takes commands out through [`Commands::advance`] as its apply
//! deadline passes their apply points, so a command scheduled far ahead
//! holds back none stamped earlier, and records the function's state at
//! that tick boundary in the same step. A snapshot therefore holds the
//! function's state and the commands still to apply to it, both at one
//! boundary.
//!
//! ```text
//! snapshot: SNAPSHOT_FORMAT | config hash | admission | pending |
//!           boundary | function state | restamps | diverged | observed
//! ```
//!
//! A replica refuses a snapshot of another format or another config hash
//! before it writes anything, exit 78.

use crate::observe::Observed;
use std::collections::BTreeMap;

use openraft::LogId;

use crate::admission::{Admission, Admitted, entry_lacking};
use crate::entry::{Body, CommandDigest, CommandId, Entry, Envelope, Verdict, Void};
use crate::state::State;
use crate::store::Store;
use crate::{Error, NodeId};

/// The encoding of a [`Commands`] snapshot this build reads and writes.
pub const SNAPSHOT_FORMAT: u16 = 1;

/// Where a command applies: apply point, log index, position in entry.
pub type Slot = (u64, u64, u32);

/// The command log's state. A snapshot holds the admission state, the
/// commands not yet taken out by [`Commands::advance`], and the function's
/// state as that call left it.
pub struct Commands {
    /// The command digests of this build.
    known: BTreeMap<String, CommandDigest>,
    /// The booking's config hash, which every snapshot carries.
    config_hash: [u8; 32],
    admission: Admission,
    pending: BTreeMap<Slot, Envelope>,
    /// The tick boundary the last [`Commands::advance`] reached, and the
    /// function's state there, as the function encodes it.
    through: u64,
    product: Vec<u8>,
    /// Restamp counts of the commands restamped, by (log index, position)
    /// of their slot.
    restamps: BTreeMap<(u64, u32), u8>,
    /// A decision contradicted what this state already holds.
    diverged: bool,
    observed: Observed,
    /// What admission did with each command since the last
    /// [`Commands::take_outcomes`], by log index. Not part of a snapshot.
    outcomes: Vec<(u64, CommandId, Admitted)>,
}

/// A snapshot's fields after its format and config hash and before the
/// function state, and those after the function state, in the order
/// [`Commands::encode`] writes them. Every reader takes them from here.
type Before = (Admission, BTreeMap<Slot, Envelope>, u64);
type After = (BTreeMap<(u64, u32), u8>, bool, Observed);

fn undecodable(e: postcard::Error) -> Error {
    Error::StateUndecodable(e.to_string())
}

/// A snapshot read up to its function state.
struct Head<'a> {
    config_hash: [u8; 32],
    before: Before,
    /// The bytes from the function state's length on.
    rest: &'a [u8],
}

/// Reads a snapshot up to its function state, refusing one of another
/// format. `None` if `bytes` ends first.
fn head(bytes: &[u8]) -> Result<Option<Head<'_>>, Error> {
    let more = |e| match e {
        postcard::Error::DeserializeUnexpectedEnd => Ok(None),
        e => Err(undecodable(e)),
    };
    let ((format, config_hash), rest) = match postcard::take_from_bytes::<(u16, [u8; 32])>(bytes) {
        Ok(read) => read,
        Err(e) => return more(e),
    };
    if format != SNAPSHOT_FORMAT {
        return Err(Error::StateUndecodable(format!(
            "snapshot format {format}, this build reads {SNAPSHOT_FORMAT}"
        )));
    }
    match postcard::take_from_bytes::<Before>(rest) {
        Ok((before, rest)) => Ok(Some(Head {
            config_hash,
            before,
            rest,
        })),
        Err(e) => more(e),
    }
}

fn whole(bytes: &[u8]) -> Result<Head<'_>, Error> {
    head(bytes)?.ok_or_else(|| undecodable(postcard::Error::DeserializeUnexpectedEnd))
}

/// The observations of a [`Commands`] snapshot of any config hash: what
/// a witness takes from an engine leader's snapshot. The function state
/// is read in place, never copied.
pub fn observed(bytes: &[u8]) -> Result<Observed, Error> {
    let (_, rest): (&[u8], _) =
        postcard::take_from_bytes(whole(bytes)?.rest).map_err(undecodable)?;
    let (_, _, observed): After = postcard::from_bytes(rest).map_err(undecodable)?;
    Ok(observed)
}

/// The most bytes of a snapshot outside its function state a [`Skim`]
/// keeps: as many as the witness's store holds. The admission caps hold
/// them to [`MFDK_STATE_MAX`](crate::store::MFDK_STATE_MAX) while the
/// sender's engine lags by at most one lead; each further lead of lag
/// adds a pending set.
pub const SKIM_MAX: u64 = crate::witness::BOUND;

/// A [`Commands`] snapshot as it streams in, without its function state.
/// It keeps the bytes before and after the function state, at most
/// [`SKIM_MAX`], and drops the function state's as they arrive, so what
/// it holds never depends on the function's state size. Once the stream
/// is whole, [`Skim::finish`] gives the snapshot with an empty function
/// state. The witness receives an engine leader's snapshot this way
/// ([`State::KEEPS_SNAPSHOT`]).
#[derive(Default)]
pub struct Skim {
    /// The bytes kept; once the function state's length is read, it reads
    /// 0 here.
    kept: Vec<u8>,
    /// Where the function state lies in the stream, once its length is
    /// read.
    dropped: Option<std::ops::Range<u64>>,
    /// How far into the stream the bytes taken reach, and where the next
    /// write goes.
    taken: u64,
    at: u64,
    /// Why the stream cannot be read, once it cannot.
    failed: Option<String>,
}

impl Skim {
    /// Moves where the next write goes. openraft sends a chunk again from
    /// where it sent it before, so bytes below what was taken are passed
    /// over; a position past it leaves a gap, which fails the stream.
    pub fn seek(&mut self, to: u64) {
        if to > self.taken {
            self.fail(format!("a gap from {} to {to}", self.taken));
        }
        self.at = to;
    }

    /// Where the next write goes.
    pub fn position(&self) -> u64 {
        self.at
    }

    /// Takes `bytes` at the position. It never fails here: a stream it
    /// cannot read fails at [`Skim::finish`], so the install is refused.
    pub fn write(&mut self, bytes: &[u8]) {
        let seen = self.taken.saturating_sub(self.at).min(bytes.len() as u64) as usize;
        self.at += bytes.len() as u64;
        if self.failed.is_none() {
            self.take(&bytes[seen..]);
        }
    }

    /// The snapshot with an empty function state, once the stream is whole.
    pub fn finish(self) -> Result<Vec<u8>, Error> {
        if let Some(why) = self.failed {
            return Err(Error::StateUndecodable(why));
        }
        match self.dropped {
            Some(d) if self.taken >= d.end => Ok(self.kept),
            _ => Err(Error::StateUndecodable(
                "the snapshot ends before its function state does".into(),
            )),
        }
    }

    /// Takes the stream's next `bytes`.
    fn take(&mut self, bytes: &[u8]) {
        let from = self.taken;
        self.taken += bytes.len() as u64;
        match &self.dropped {
            Some(d) => {
                let inside = d.end.saturating_sub(from).min(bytes.len() as u64) as usize;
                self.kept.extend_from_slice(&bytes[inside..]);
            }
            None => {
                self.kept.extend_from_slice(bytes);
                self.read_head();
            }
        }
        if self.kept.len() as u64 > SKIM_MAX {
            self.fail(format!(
                "more than {SKIM_MAX} bytes outside the function state"
            ));
        }
    }

    /// Once the bytes before the function state and its length are in,
    /// sets the length to 0 and takes what arrived past it again.
    fn read_head(&mut self) {
        let (len_at, state_at, len) = match head(&self.kept) {
            Ok(None) => return,
            Err(e) => return self.fail(e),
            Ok(Some(Head { rest, .. })) => match postcard::take_from_bytes::<usize>(rest) {
                Ok((len, past)) => (
                    self.kept.len() - rest.len(),
                    self.kept.len() - past.len(),
                    len as u64,
                ),
                Err(postcard::Error::DeserializeUnexpectedEnd) => return,
                Err(e) => return self.fail(undecodable(e)),
            },
        };
        let past = self.kept.split_off(state_at);
        self.kept.truncate(len_at);
        self.kept.push(0);
        let start = state_at as u64;
        self.taken = start;
        self.dropped = Some(start..start + len);
        self.take(&past);
    }

    fn fail(&mut self, why: impl std::fmt::Display) {
        self.failed.get_or_insert(why.to_string());
        self.kept = Vec::new();
    }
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
    /// An empty command log for a build that knows the commands `known`,
    /// of a booking whose config hash is `config_hash`.
    pub fn new(known: BTreeMap<String, CommandDigest>, config_hash: [u8; 32]) -> Commands {
        Commands {
            known,
            config_hash,
            admission: Admission::default(),
            pending: BTreeMap::new(),
            through: 0,
            product: Vec::new(),
            restamps: BTreeMap::new(),
            diverged: false,
            observed: Observed::default(),
            outcomes: Vec::new(),
        }
    }

    /// The observations and clock verdicts committed so far.
    pub fn observed(&self) -> &Observed {
        &self.observed
    }

    pub fn admission(&self) -> &Admission {
        &self.admission
    }

    /// Takes out the admitted commands whose apply point is at or before
    /// `through`, in apply order, and hands them to `reduce`, which applies
    /// them to the function's state and returns it encoded. Both happen in
    /// one call, so a snapshot never holds a state without the commands
    /// that led to it, or the commands twice. A command of an entry
    /// `unresolved` names by log index stays until the leader decides it:
    /// a tick from its apply point is computed without it.
    pub fn advance(
        &mut self,
        through: u64,
        unresolved: impl Fn(u64) -> bool,
        reduce: impl FnOnce(&[(Slot, Envelope)]) -> Vec<u8>,
    ) -> Vec<(Slot, Envelope)> {
        let mut later = self.pending.split_off(&(through.saturating_add(1), 0, 0));
        let mut due = Vec::new();
        for (slot, envelope) in std::mem::take(&mut self.pending) {
            if unresolved(slot.1) {
                later.insert(slot, envelope);
            } else {
                due.push((slot, envelope));
            }
        }
        self.pending = later;
        self.product = reduce(&due);
        self.through = self.through.max(through);
        self.observed.prune(self.through);
        due
    }

    /// The slots of the pending commands that apply at or before `t`.
    pub(crate) fn due_through(&self, t: u64) -> impl Iterator<Item = &Slot> {
        self.pending
            .range(..=(t, u64::MAX, u32::MAX))
            .map(|(s, _)| s)
    }

    /// The pending commands of the entry at log index `index`, by position.
    pub fn pending_of(&self, index: u64) -> impl Iterator<Item = (&Slot, &Envelope)> {
        self.pending.iter().filter(move |(s, _)| s.1 == index)
    }

    /// Applies the decision the entry at `index` holds on the commands of
    /// the entry at `of`. A restamped command moves to its new apply point
    /// under `index`, so its slot follows the entry that placed it there;
    /// a voided one leaves the timeline with its outcome.
    ///
    /// The leader restamps or voids only commands it has not taken out
    /// itself, and all replicas admit alike, so one no longer pending here
    /// was taken out and applied: this state diverged. So did it when a
    /// command stands that this replica held back past its apply point.
    fn decide(&mut self, index: u64, of: u64, verdicts: &[Verdict]) {
        let slots: Vec<Slot> = self.pending_of(of).map(|(s, _)| *s).collect();
        let taken = verdicts.iter().enumerate().any(|(position, v)| {
            *v != Verdict::Stands && !slots.iter().any(|s| s.2 as usize == position)
        });
        self.diverged |= taken;
        for slot in slots {
            let verdict = verdicts.get(slot.2 as usize).unwrap_or(&Verdict::Stands);
            let to = match *verdict {
                Verdict::Stands => {
                    self.diverged |= slot.0 <= self.through;
                    continue;
                }
                Verdict::Restamp { apply_ns, count } => {
                    self.restamps.insert((index, slot.2), count);
                    Some((apply_ns, index, slot.2))
                }
                Verdict::Void(why) => {
                    let code = match why {
                        Void::Late => "command_late",
                        Void::Superseded => "superseded",
                    };
                    let id = self.pending[&slot].id;
                    self.outcomes.push((of, id, Admitted::Refused(code)));
                    None
                }
            };
            let envelope = self.pending.remove(&slot).expect("listed above");
            self.restamps.remove(&(slot.1, slot.2));
            self.admission.decided(&slot, to);
            if let Some(to) = to {
                self.pending.insert(to, envelope);
            }
        }
    }

    /// Whether a committed decision contradicted what this state already
    /// holds: a command it applied was restamped or voided, or one it held
    /// back past its apply point stands. The replica then withholds until a
    /// resync replaces the state.
    pub fn diverged(&self) -> bool {
        self.diverged
    }

    /// How often the command at `slot` was restamped for lateness.
    pub fn restamps(&self, slot: &Slot) -> u8 {
        self.restamps.get(&(slot.1, slot.2)).copied().unwrap_or(0)
    }

    /// The tick boundary the function's state was last recorded at, and
    /// that state as the function encoded it; empty before the first.
    pub fn product(&self) -> (u64, &[u8]) {
        (self.through, &self.product)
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
        match entry.body {
            Body::Commands(commands) => {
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
            Body::Decide {
                index: of,
                verdicts,
            } => self.decide(index, of, &verdicts),
            body => self.observed.apply(&body),
        }
        Ok(())
    }

    fn encode(&self) -> Vec<u8> {
        let state = (
            SNAPSHOT_FORMAT,
            &self.config_hash,
            &self.admission,
            &self.pending,
            self.through,
            &self.product,
            &self.restamps,
            self.diverged,
            &self.observed,
        );
        postcard::to_stdvec(&state).expect("the state encodes")
    }

    fn decode(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let Head {
            config_hash,
            before: (admission, pending, through),
            rest,
        } = whole(bytes)?;
        if config_hash != self.config_hash {
            return Err(Error::ConfigHash { of: "snapshot" });
        }
        let (product, rest): (Vec<u8>, _) = postcard::take_from_bytes(rest).map_err(undecodable)?;
        let (restamps, diverged, observed): After =
            postcard::from_bytes(rest).map_err(undecodable)?;
        if let Some((command, _)) = admission.lacking(&self.known) {
            return Err(Error::UnknownDigest { command });
        }
        self.admission = admission;
        self.pending = pending;
        self.through = through;
        self.product = product;
        self.restamps = restamps;
        self.diverged = diverged;
        self.observed = observed;
        self.outcomes.clear();
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use openraft::CommittedLeaderId;

    use super::*;
    use crate::entry::{Idem, Late, Principal, Receipt, Stamp, When};

    const S: u64 = 1_000_000_000;

    pub(crate) fn at(index: u64) -> LogId<NodeId> {
        LogId::new(CommittedLeaderId::new(1, 1), index)
    }

    pub(crate) fn command(id: u8, key: Option<&str>, apply_at: u64) -> (Envelope, Stamp) {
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

    pub(crate) fn body(body: Body) -> Vec<u8> {
        let entry = Entry {
            e_ns: S,
            floor_ns: S,
            body,
        };
        entry.encode().unwrap()
    }

    pub(crate) fn known() -> Commands {
        Commands::new(BTreeMap::from([("cut".into(), [1; 32])]), [0; 32])
    }

    pub(crate) fn enabled() -> Commands {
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
        let due: Vec<_> = c
            .advance(2 * S, |_| false, |_| vec![])
            .into_iter()
            .map(|(s, e)| (s, e.id))
            .collect();
        assert_eq!(
            due,
            [
                ((2 * S, 3, 0), CommandId([2; 16])),
                ((2 * S, 3, 1), CommandId([3; 16]))
            ]
        );
        assert!(c.advance(3599 * S, |_| false, |_| vec![]).is_empty());
        assert_eq!(c.advance(3600 * S, |_| false, |_| vec![]).len(), 1);
    }

    #[test]
    fn a_duplicate_or_refused_command_never_reaches_the_timeline() {
        let mut c = enabled();
        let first = body(Body::Commands(vec![command(1, Some("k"), 2 * S)]));
        let resend = body(Body::Commands(vec![command(2, Some("k"), 2 * S)]));
        c.apply(at(2), Some(&first)).unwrap();
        c.apply(at(3), Some(&resend)).unwrap();
        assert_eq!(c.advance(u64::MAX, |_| false, |_| vec![]).len(), 1);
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
        assert_eq!(restored.advance(9 * S, |_| false, |_| vec![]).len(), 1);
    }

    // A replica restored from a snapshot reads the inputs down that the
    // log took down before it.
    #[test]
    fn a_snapshot_carries_the_observations() {
        let mut c = enabled();
        let down = body(Body::InputLiveness {
            input: 1,
            live: false,
            apply_ns: 9 * S,
        });
        c.apply(at(2), Some(&down)).unwrap();
        assert!(c.take_outcomes().is_empty());
        let mut restored = known();
        restored.decode(&c.encode()).unwrap();
        assert!(!restored.observed().live_at(1, 9 * S));
        assert_eq!(restored.observed(), c.observed());
    }

    // Once the state is through the later of two liveness changes, the
    // earlier one is read by no tick still to compute and leaves it.
    #[test]
    fn advancing_drops_the_observations_no_tick_reads() {
        let mut c = enabled();
        for (i, (live, apply_ns)) in [(false, 9 * S), (true, 10 * S)].into_iter().enumerate() {
            let change = body(Body::InputLiveness {
                input: 1,
                live,
                apply_ns,
            });
            c.apply(at(2 + i as u64), Some(&change)).unwrap();
        }
        c.advance(9 * S, |_| false, |_| vec![]);
        assert_eq!(c.observed().live[&1].len(), 2);
        c.advance(10 * S, |_| false, |_| vec![]);
        assert_eq!(c.observed().live[&1], [(10 * S, true)]);
    }

    // The function's state and the commands still to apply to it are
    // recorded at one boundary: a replica restored from the snapshot
    // applies each command once.
    #[test]
    fn a_snapshot_holds_the_function_state_at_the_last_boundary() {
        let mut c = enabled();
        let two = body(Body::Commands(vec![
            command(1, None, 2 * S),
            command(2, None, 3 * S),
        ]));
        c.apply(at(2), Some(&two)).unwrap();
        let applied = c.advance(
            2 * S,
            |_| false,
            |due| {
                assert_eq!(due.len(), 1);
                b"one applied".to_vec()
            },
        );
        assert_eq!(applied[0].1.id, CommandId([1; 16]));
        let mut restored = known();
        restored.decode(&c.encode()).unwrap();
        assert_eq!(restored.product(), (2 * S, &b"one applied"[..]));
        let rest = restored.advance(3 * S, |_| false, |_| b"two".to_vec());
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].1.id, CommandId([2; 16]));
    }

    // An entry this replica holds unresolved is not applied at its apply
    // point; it waits for the leader's decision.
    #[test]
    fn an_unresolved_entry_stays_for_its_decision() {
        let mut c = enabled();
        c.apply(
            at(2),
            Some(&body(Body::Commands(vec![command(1, None, S)]))),
        )
        .unwrap();
        c.apply(
            at(3),
            Some(&body(Body::Commands(vec![command(2, None, S)]))),
        )
        .unwrap();
        let due = c.advance(2 * S, |index| index == 2, |_| vec![]);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].0, (S, 3, 0));
        assert_eq!(c.advance(2 * S, |_| false, |_| vec![]).len(), 1);
    }

    // Entries 2 and 3 apply at S; this replica takes out 2 and holds 3
    // back as unresolved. Restamping 3 or letting a not yet reached
    // command stand agrees with this state; restamping 2, which it
    // applied, or letting 3 stand, which it held back past S, does not.
    #[test]
    fn a_decision_contradicting_what_this_state_holds_diverges_it() {
        let restamp = Verdict::Restamp {
            apply_ns: 3 * S,
            count: 1,
        };
        let decided = |of, verdict| {
            let mut c = enabled();
            for (index, id) in [(2, 1), (3, 2)] {
                let one = body(Body::Commands(vec![command(id, None, S)]));
                c.apply(at(index), Some(&one)).unwrap();
            }
            let far = body(Body::Commands(vec![command(3, None, 9 * S)]));
            c.apply(at(4), Some(&far)).unwrap();
            c.advance(2 * S, |index| index == 3, |_| vec![]);
            let decide = body(Body::Decide {
                index: of,
                verdicts: vec![verdict],
            });
            c.apply(at(5), Some(&decide)).unwrap();
            c.diverged()
        };
        assert!(!decided(3, restamp), "held back, restamped");
        assert!(!decided(4, Verdict::Stands), "not reached yet");
        assert!(decided(2, restamp), "applied, restamped");
        assert!(decided(2, Verdict::Void(Void::Late)), "applied, voided");
        assert!(decided(3, Verdict::Stands), "held back past its point");
    }

    #[test]
    fn a_snapshot_enabling_a_digest_the_build_lacks_is_refused() {
        let mut other = Commands::new(BTreeMap::from([("cut".into(), [2; 32])]), [0; 32]);
        let err = other.decode(&enabled().encode()).unwrap_err();
        assert_eq!(err.exit_code(), 78);
    }

    // A snapshot carries the booking's config hash and its own format: a
    // joiner of another booking, or a build that reads another format,
    // refuses it before writing anything.
    #[test]
    fn a_snapshot_of_another_config_hash_or_format_is_refused() {
        let snapshot = enabled().encode();
        let mut other = Commands::new(BTreeMap::from([("cut".into(), [1; 32])]), [9; 32]);
        let err = other.decode(&snapshot).unwrap_err();
        assert!(
            matches!(err, Error::ConfigHash { of: "snapshot" }),
            "{err:?}"
        );
        assert_eq!(err.exit_code(), 78);

        let mut later = snapshot.clone();
        later[0] = SNAPSHOT_FORMAT as u8 + 1;
        let err = known().decode(&later).unwrap_err();
        assert!(matches!(err, Error::StateUndecodable(_)), "{err:?}");
        assert!(known().decode(&snapshot).is_ok());
    }

    // The rank orders travel in the snapshot, the one in force at the
    // boundary and every later one, so a joiner ranks as the set does.
    #[test]
    fn a_snapshot_keeps_the_rank_order_in_force_and_later_ones() {
        let mut c = enabled();
        let orders = [
            (vec![1, 2, 3], S),
            (vec![2, 1, 3], 2 * S),
            (vec![3, 2, 1], 4 * S),
        ];
        for (index, (order, apply_ns)) in (2..).zip(orders) {
            let b = body(Body::Baseline {
                order,
                key: [0; 32],
                versions: Default::default(),
                apply_ns,
            });
            c.apply(at(index), Some(&b)).unwrap();
        }
        c.advance(3 * S, |_| false, |_| Vec::new());
        let mut joiner = known();
        joiner.decode(&c.encode()).unwrap();
        assert_eq!(
            joiner.observed().baselines,
            [(2 * S, vec![2, 1, 3]), (4 * S, vec![3, 2, 1])].map(|(at, order)| {
                let named = crate::baseline::Named {
                    order,
                    ..Default::default()
                };
                (at, named)
            })
        );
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
            assert_eq!(c.advance(S, |_| false, |_| vec![]).len(), 600);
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
        let mut other = Commands::new(BTreeMap::from([("cut".into(), [2; 32])]), [0; 32]);
        let enable = body(Body::EnableCommands(vec![("cut".into(), [1; 32])]));
        let err = other.apply(at(1), Some(&enable)).unwrap_err();
        assert_eq!(err.exit_code(), 78);
        assert!(other.admission().enabled().is_empty());
    }

    /// A command log with a timing change, a pending command and the
    /// function state `product`.
    fn with_product(product: &[u8]) -> Commands {
        let mut c = enabled();
        let timing = crate::contact::Timing {
            w: 30_000_000,
            g: 9_000_000,
            d: 12_000_000,
            m: 0,
            cap: 70_000_000,
        };
        let change = body(Body::Timing {
            timing,
            apply_ns: 5 * S,
        });
        c.apply(at(2), Some(&change)).unwrap();
        let later = body(Body::Commands(vec![command(1, Some("k"), 9 * S)]));
        c.apply(at(3), Some(&later)).unwrap();
        c.advance(2 * S, |_| false, |_| product.to_vec());
        c
    }

    // A witness reads the timing of an engine snapshot without knowing
    // its config hash; a field added to the snapshot breaks this read too.
    #[test]
    fn the_observations_read_from_a_snapshot_are_the_ones_it_was_built_with() {
        let c = with_product(b"function state");
        assert!(!c.observed().timing.is_empty());
        assert_eq!(observed(&c.encode()).unwrap(), *c.observed());
        let mut later = c.encode();
        later[0] = SNAPSHOT_FORMAT as u8 + 1;
        assert_eq!(observed(&later).unwrap_err().exit_code(), 78);
    }

    fn skim(writes: &[&[u8]]) -> Result<Vec<u8>, Error> {
        let mut skim = Skim::default();
        for w in writes {
            skim.write(w);
        }
        skim.finish()
    }

    // However the stream is cut into writes, a skim keeps the snapshot
    // with an empty function state, which decodes to the same state but
    // for the function state.
    #[test]
    fn a_skim_keeps_the_snapshot_without_its_function_state_however_it_is_cut() {
        let c = with_product(&[0x5a; 300]);
        let stream = c.encode();
        let stripped = with_product(&[]).encode();
        assert!(stripped.len() + 300 < stream.len());
        for cut in 0..=stream.len() {
            let (a, b) = stream.split_at(cut);
            assert_eq!(skim(&[a, b]).unwrap(), stripped, "cut at {cut}");
        }
        let bytes: Vec<&[u8]> = stream.chunks(1).collect();
        assert_eq!(skim(&bytes).unwrap(), stripped);
        let mut restored = known();
        restored.decode(&stripped).unwrap();
        assert_eq!(restored.observed(), c.observed());
        assert_eq!(restored.product(), (2 * S, &[][..]));
    }

    // openraft sends a chunk again from where it sent it before, after a
    // lost answer or from the start after a mismatch; the skim takes each
    // byte once. A write past what it took leaves a gap and fails it.
    #[test]
    fn a_skim_takes_a_chunk_sent_again_once_and_fails_on_a_gap() {
        let stream = with_product(&[0x5a; 300]).encode();
        let stripped = with_product(&[]).encode();
        let (a, b) = stream.split_at(stream.len() / 2);

        let mut again = Skim::default();
        again.write(a);
        again.seek(0);
        again.write(a);
        again.seek(10);
        again.write(&stream[10..]);
        assert_eq!(again.position(), stream.len() as u64);
        assert_eq!(again.finish().unwrap(), stripped);

        let mut gap = Skim::default();
        gap.write(a);
        gap.seek(a.len() as u64 + 1);
        gap.write(&b[1..]);
        assert_eq!(gap.finish().unwrap_err().exit_code(), 78);
    }

    #[test]
    fn a_skim_refuses_a_stream_it_cannot_read_whole() {
        let stream = with_product(&[0x5a; 300]).encode();
        let inside = stream.len() - 200;
        assert_eq!(skim(&[&stream[..inside]]).unwrap_err().exit_code(), 78);
        let mut later = stream.clone();
        later[0] = SNAPSHOT_FORMAT as u8 + 1;
        assert_eq!(skim(&[&later]).unwrap_err().exit_code(), 78);
        assert_eq!(skim(&[b"\xff\xff\xff\xff"]).unwrap_err().exit_code(), 78);
    }
}
