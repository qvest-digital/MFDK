//! The commands the log admitted, in the order they apply.
//!
//! [`Commands`] is the replicated [`State`] of a function's command log.
//! At each commit it runs the admission layer and files every admitted
//! command under (apply point, log index, position in entry). The
//! replica takes commands out through [`Commands::take`] as its apply
//! deadline passes their apply points, so a command scheduled far ahead
//! holds back none stamped earlier, applies them without holding the
//! timeline, and records the function's state at that tick boundary
//! through [`Commands::record`]. A snapshot taken between the two holds
//! the commands taken as still pending, with the state before them, so it
//! always holds the function's state and the commands still to apply to
//! it, both at one boundary.
//!
//! ```text
//! snapshot: SNAPSHOT_FORMAT | config hash | admission | pending |
//!           boundary | function state | last applied | restamps |
//!           fault Voids | diverged | observed | changed | unapplied |
//!           commands applied | commands faulted on
//! ```
//!
//! A replica refuses a snapshot of another format or another config hash
//! before it writes anything, exit 78.
//!
//! A fault in the function's code halts the replica's processing at the
//! tick it was raised for, and it reports the fault until the leader's
//! verdict on each command the fault falls on commits ([`Commands::fault`]).
//! A `reduce` fault falls on the command it was raised on, which is held
//! back; a `derive` or `process` fault on the commands its tick applied.
//! The state from before each tick's commands is kept until the tick is
//! processed, or past that while a fault falls on the tick, so a Void
//! restores it. A Void applies at its apply point A_v: processing halts
//! until the tick at A_v, also on a replica that retried, so every replica
//! that faulted alike resumes at that tick on equal state. A replica that
//! learned a Void past its apply deadline holds it unresolved, as any
//! entry, and halts until the leader's decision on it:
//!
//! ```text
//! fault at tick t --> halted at t, reported
//!   a command applies at a later tick u --> processing retries at u
//!   a Void for every command it falls on, at A_v:
//!     reduce            --> the command leaves
//!     derive, process   --> the state from before t, the commands
//!                           applied since pending again
//!     then              --> halted from t
//!       held in time    --> until A_v, resumed there
//!       held unresolved --> restamped: until the new A_v, resumed there
//!                           stands:    diverged
//!   any of them stands --> diverged
//!   it falls on no command, a later tick processed --> resumed
//! ```

use crate::observe::{self, Activations, Observed};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use openraft::LogId;
use serde::{Deserialize, Serialize};

use crate::admission::{Admission, Admitted, KEY_BYTES, RETENTION, entry_lacking};
use crate::contact::mix;
use crate::decide::Stage;
use crate::entry::{
    Body, CANCEL, CommandDigest, CommandId, Decls, Entry, Envelope, IS05, IS12, Stamp, Verdict,
    When,
};
use crate::report::Fault;
use crate::state::State;
use crate::store::Store;
use crate::{Error, NodeId};

/// The encoding of a [`Commands`] snapshot this build reads and writes.
pub const SNAPSHOT_FORMAT: u16 = 14;

/// How long what a tick was read with is kept, in ns: longer than a tick is
/// read ahead and held.
const READ_NS: u64 = 2_000_000_000;

/// How many IS-12 writes a replica keeps the records of. A session reads
/// its write's once it applied, and has one write under way.
const IS12_RECORDS: usize = 1024;

/// Where a command applies: apply point, log index, position in entry.
pub type Slot = (u64, u64, u32);

/// The command log's state. A snapshot holds the admission state, the
/// commands no [`Commands::record`] has taken out yet, and the function's
/// state as the last one left it.
pub struct Commands {
    /// The command digests of this build.
    known: BTreeMap<String, CommandDigest>,
    /// The declarations of this build's commands, which admission reads.
    decls: Decls,
    /// The instance's config hash, which every snapshot carries.
    config_hash: [u8; 32],
    admission: Admission,
    pub(crate) pending: BTreeMap<Slot, Envelope>,
    /// The tick boundary the last [`Commands::record`] reached, and the
    /// function's state there, as the function encodes it.
    through: u64,
    product: Vec<u8>,
    /// The apply point of the last command that changed that state, or
    /// of the last fault Void, 0 before any.
    changed: u64,
    /// The targets of cancels pending in the snapshot installed last that
    /// had left without applying: a snapshot carries no keyless records.
    gone: BTreeSet<CommandId>,
    /// Each change since [`Commands::take_changes`], kept from
    /// [`Commands::keep_changes`] on.
    changes: Vec<Change>,
    keeping: bool,
    /// The id of the last command applied to that state.
    last: Option<CommandId>,
    /// Every command applied to that state, in order, by log index and
    /// position.
    applied_all: u64,
    /// What each tick read lately was read with, from the first tick on
    /// that differs from the one before ([`Commands::read`]).
    reads: Vec<(u64, u64)>,
    /// Restamp counts of the commands restamped, by (log index, position)
    /// of their slot.
    restamps: BTreeMap<(u64, u32), u8>,
    /// The fault Voids still to take effect, by the log index they apply
    /// under, at their apply point A_v, with how often they were
    /// restamped. One takes effect at the [`Commands::record`] of a take
    /// that reaches A_v, unless this replica holds it unresolved; the
    /// leader then restamps it or lets it stand.
    voids: BTreeMap<u64, (u64, u8)>,
    /// A decision contradicted what this state already holds.
    diverged: bool,
    observed: Observed,
    /// The inputs an output takes its geometry from, whose flows build the
    /// lane ([`Observed::record_build`]).
    followed: Vec<u16>,
    /// What became of each command since the last
    /// [`Commands::take_outcomes`], by log index: admission's answer, and
    /// a refusal by a decision or at the apply point. Not part of a
    /// snapshot, nor is anything below.
    outcomes: Vec<(u64, CommandId, Admitted)>,
    /// What became of admitted commands since, not yet taken.
    settled: Vec<(CommandId, Settled)>,
    /// Whether outcomes and settled commands are kept for a taker; without
    /// one, they are dropped as they come.
    keep: bool,
    /// What this replica's log and timeline say of each keyless command
    /// admission took. It is kept while the command waits, then as long
    /// as admission keeps idempotency keys: `record_order` holds those
    /// that ended, oldest first by the floor then.
    records: BTreeMap<CommandId, CommandRecord>,
    record_order: VecDeque<(u64, CommandId)>,
    record_bytes: u64,
    /// The IS-12 writes whose records are kept, oldest first.
    is12_order: VecDeque<CommandId>,
    /// What [`Commands::take`] handed out and [`Commands::record`] has not
    /// recorded yet.
    flight: Option<Flight>,
    /// How often the function's state was replaced other than by
    /// [`Commands::record`]: by a snapshot install, or by the restore after
    /// a fault Void. The reducer reloads its live state from
    /// [`Commands::product`] when it changed.
    resets: u64,
    /// The log index of the entry applied last, or of the last entry of
    /// the snapshot installed since.
    applied: u64,
    /// The log index of the last entry of the snapshot installed last.
    installed: u64,
    /// The state from before each tick that applied commands, oldest
    /// first, until the tick is processed or a fault on it is decided.
    kept: Vec<Kept>,
    /// The fault that awaits the leader's verdict.
    fault: Option<Halt>,
    /// The commands this replica's faults fell on that stand, until
    /// another replica's state replaces this one
    /// ([`Commands::faulted_again`]).
    stood: BTreeSet<Slot>,
    /// The commands a fault verdict let stand before this replica recorded
    /// them, as a log replayed at a start holds them. `reduce`
    /// faulting on one here gets no verdict any more
    /// ([`Commands::lacks`]).
    upheld: BTreeSet<Slot>,
    /// The pending entries decided to stand: none is held back again, also
    /// while the contact core has yet to hear of the decision.
    stands: BTreeSet<u64>,
    /// The entries the replica of the snapshot installed held back: each
    /// stays so until the leader decides it, as one that stands or by
    /// taking it off its slot.
    taken_over: BTreeSet<u64>,
    /// The commands `reduce` faulted on, held back until a verdict.
    held: BTreeSet<Slot>,
    /// Processing halts from the first tick boundary, and retries from the
    /// second: the first a command applied at after the fault.
    halt: Option<(u64, Option<u64>)>,
    /// The hold after the Voids that ended a fault; a later fault's
    /// Voids extend it while it still halts processing.
    hold: Option<Hold>,
    /// The highest tick boundary processed, as [`Commands::processed`]
    /// reports it.
    processed: u64,
    /// The Voids for a fault of commands this replica had applied.
    reversals: u64,
    /// The highest boundary processed before [`Commands::retake`]: the
    /// commands applied again up to it keep no state from before them, and
    /// of their changes the last alone.
    retaken: u64,
    /// What becomes of the commands is counted here from this TAI instant
    /// on, so a log replayed after a restart counts nothing again: what an
    /// entry decides by the log's floor, a command by its apply point.
    series: Option<(crate::series::Timeline, u64)>,
}

/// The commands a take handed out, until they are recorded.
struct Flight {
    /// The tick boundary they were taken through.
    through: u64,
    due: Vec<(Slot, Envelope)>,
    /// Those whose apply point lies past their `expires`: they leave
    /// without applying.
    expired: Vec<(Slot, Envelope)>,
    /// The fault Voids whose apply point the take reached, by log index.
    voids: Vec<u64>,
    /// The cancels the take reached, each with its target when that
    /// applies after it; the reducer runs neither.
    cancels: Vec<Cancel>,
}

/// A cancel at its slot, and its target, when it removes one.
type Cancel = ((Slot, Envelope), Option<(Slot, Envelope)>);

/// What a tick's commands change, from before them.
struct Prior {
    through: u64,
    product: Vec<u8>,
    last: Option<CommandId>,
    applied_all: u64,
    changed: u64,
    activations: Activations,
}

/// The state from before the commands of the tick at `through`.
struct Kept {
    through: u64,
    /// What was before them; `None` for a tick after one a fault awaiting
    /// its verdict falls on, whose Void restores the earlier state.
    before: Option<Prior>,
    /// The inputs an activation of the tick raised, at its apply point.
    raised: Vec<(u16, u64)>,
    taken: Vec<(Slot, Envelope)>,
}

/// A fault this replica raised, until the leader's verdict on each
/// command it falls on commits.
struct Halt {
    stage: Stage,
    /// The tick boundary it was raised for.
    at: u64,
    /// The commands it falls on that await their verdict, by slot: the one
    /// `reduce` faulted on, or those the tick applied.
    awaited: Vec<Slot>,
    /// Those voided so far.
    voided: Vec<Slot>,
    /// Their Voids, by the log index each applies under, at its apply
    /// point A_v.
    voids: Vec<(u64, u64)>,
}

/// Processing halts from the earliest faulted tick's boundary `from` until
/// the tick at `until`, the latest apply point A_v of the Voids that ended
/// the faults, and past it while this replica holds one of them
/// unresolved.
struct Hold {
    from: u64,
    until: u64,
    /// Those Voids still to take effect, by log index.
    voids: Vec<u64>,
}

impl Halt {
    /// Whether `slot` lies between the first and the last command the
    /// fault falls on.
    fn spans(&self, slot: &Slot) -> bool {
        let all = || self.awaited.iter().chain(&self.voided);
        all().min().is_some_and(|first| first <= slot)
            && all().max().is_some_and(|last| slot <= last)
    }
}

/// A change of the view's inputs a record passed: of the state, at the
/// apply point of the last command that changed it or of a fault Void,
/// of an input's liveness, or of a sender by its activation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// The boundary: the apply point of a command that changed the state,
    /// of a fault Void, of a change of an input's liveness, or of a
    /// sender's activation.
    pub at: u64,
    /// The state there.
    pub state: Vec<u8>,
    /// Each input's liveness there, of those observed by then.
    pub live: BTreeMap<u16, bool>,
    /// What [`Observed::ports_at`] gives there.
    pub ports: BTreeMap<String, String>,
    /// The commands that applied there, in order.
    pub applied: Vec<CommandId>,
}

/// The changes of a record from the boundary `from`, exclusive, through
/// `through`: one at the apply point `moved` names, with the commands it
/// applied, one at each change of an input's liveness and one at the
/// apply point of each Void or sender's activation in `others`, each with
/// the state then, `prior` before that apply point and `after` from it.
fn changes_of(
    observed: &Observed,
    (from, through): (u64, u64),
    prior: &[u8],
    after: &[u8],
    others: &[u64],
    moved: Option<(u64, Vec<CommandId>)>,
) -> Vec<Change> {
    let mut at: Vec<u64> = observed.live.values().flatten().map(|(t, _)| *t).collect();
    at.retain(|t| from < *t && *t <= through);
    at.extend(others);
    at.extend(moved.as_ref().map(|(a, _)| *a));
    at.sort_unstable();
    at.dedup();
    at.into_iter()
        .map(|x| {
            let live = observed.live.iter().filter_map(|(input, changes)| {
                let up = changes.iter().rev().find(|(t, _)| *t <= x)?.1;
                Some((*input, up))
            });
            let (state, applied) = match &moved {
                Some((a, ids)) if *a == x => (after, ids.clone()),
                Some((a, _)) if *a < x => (after, Vec::new()),
                _ => (prior, Vec::new()),
            };
            Change {
                at: x,
                state: state.to_vec(),
                live: live.collect(),
                ports: observed.ports_at(x),
                applied,
            }
        })
        .collect()
}

/// What `reduce` made of the commands [`Commands::take`] handed out: the
/// function's state after them, as the function encodes it, or `None`
/// when none changed it; the position of the command it faulted on, if
/// one did, where a fault stops it, so the state holds the commands before
/// it; and the commands before that which every replica refuses alike,
/// by position, with the code: refused by `reduce`, a result the state's
/// bounds refuse, or arguments that do not decode as the command's
/// declared type.
#[derive(Default)]
pub struct Reduced {
    pub state: Option<Vec<u8>>,
    pub fault: Option<usize>,
    pub failed: Vec<(usize, &'static str)>,
    /// The commands that left the state as it was, by position.
    pub unchanged: Vec<usize>,
}

/// What the log and timeline say of a command admission took. A keyed
/// command's record is part of admission's state and of every snapshot;
/// a keyless one's is this replica's own.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CommandRecord {
    /// The log index of the entry that carried it.
    pub index: u64,
    pub name: String,
    pub requested: When,
    /// The idempotency key it was sent under; admission keeps it once,
    /// with the key's record.
    #[serde(skip)]
    pub key: Option<String>,
    /// Its apply point, moved by each restamp.
    pub apply_at: u64,
    /// How late it was stamped, grown by each restamp.
    pub late_by: u64,
    /// The lead it was stamped with.
    pub lead: u64,
    pub restamps: u32,
    /// What became of it; `None` while it waits.
    pub fate: Option<Fate>,
}

impl CommandRecord {
    /// The record of `envelope`, admitted at log index `index` with
    /// `stamp`.
    pub(crate) fn new(index: u64, envelope: &Envelope, stamp: &Stamp) -> CommandRecord {
        CommandRecord {
            index,
            name: envelope.name.clone(),
            requested: envelope.requested,
            key: envelope.idem.as_ref().map(|i| i.key.clone()),
            apply_at: stamp.apply_at,
            late_by: stamp.late_by,
            lead: stamp.lead,
            restamps: 0,
            fate: None,
        }
    }

    /// A decision moved it to `at`.
    pub(crate) fn restamp(&mut self, at: u64) {
        self.late_by += at.saturating_sub(self.apply_at);
        self.apply_at = at;
        self.restamps += 1;
    }

    /// The bytes it holds, for the bound on all of them.
    fn bytes(&self) -> u64 {
        64 + self.name.len() as u64 + self.key.as_ref().map_or(0, |k| k.len() as u64)
    }
}

/// What became of an admitted command. A cancel that took its target
/// out is `Applied`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum Fate {
    Applied,
    Unchanged,
    /// Refused by a decision or at its apply point, with the code.
    Refused(String),
}

/// What became of an admitted command after admission, short of a
/// refusal, which is an outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settled {
    /// The reducer applied it and the state changed.
    Applied,
    /// The reducer applied it and the state stayed as it was.
    Unchanged,
    /// A decision moved its apply point to this TAI instant.
    Restamped(u64),
}

impl From<Vec<u8>> for Reduced {
    fn from(state: Vec<u8>) -> Reduced {
        Reduced {
            state: Some(state),
            ..Reduced::default()
        }
    }
}

/// A snapshot's fields after its format and config hash and before the
/// function state, and those after the function state, in the order
/// [`Commands::encode`] writes them. Every reader takes them from here.
type Before = (Admission, BTreeMap<Slot, Envelope>, u64);
type After = (
    Option<CommandId>,
    BTreeMap<(u64, u32), u8>,
    BTreeMap<u64, (u64, u8)>,
    bool,
    Observed,
    u64,
    BTreeSet<CommandId>,
    u64,
    BTreeSet<Slot>,
);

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
    let (_, _, _, _, observed, ..): After = postcard::from_bytes(rest).map_err(undecodable)?;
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
    /// of an instance whose config hash is `config_hash`, admitting them
    /// under `decls`, their keys and locks. Every build that enables one
    /// digest declares it alike.
    pub fn new(
        known: BTreeMap<String, CommandDigest>,
        config_hash: [u8; 32],
        decls: Decls,
    ) -> Commands {
        Commands {
            known,
            decls,
            config_hash,
            admission: Admission::default(),
            pending: BTreeMap::new(),
            through: 0,
            product: Vec::new(),
            changed: 0,
            gone: BTreeSet::new(),
            changes: Vec::new(),
            keeping: false,
            last: None,
            applied_all: 0,
            reads: Vec::new(),
            restamps: BTreeMap::new(),
            voids: BTreeMap::new(),
            diverged: false,
            observed: Observed::default(),
            followed: Vec::new(),
            outcomes: Vec::new(),
            settled: Vec::new(),
            keep: true,
            records: BTreeMap::new(),
            record_order: VecDeque::new(),
            record_bytes: 0,
            is12_order: VecDeque::new(),
            kept: Vec::new(),
            fault: None,
            held: BTreeSet::new(),
            stood: BTreeSet::new(),
            upheld: BTreeSet::new(),
            stands: BTreeSet::new(),
            taken_over: BTreeSet::new(),
            halt: None,
            hold: None,
            processed: 0,
            reversals: 0,
            retaken: 0,
            series: None,
            flight: None,
            resets: 0,
            applied: 0,
            installed: 0,
        }
    }

    /// An empty log of this one's build and config, to compute this
    /// timeline again into: it keeps the records of the commands that
    /// ended, which the snapshot and the log above it may not name.
    pub(crate) fn emptied(&self) -> Commands {
        let mut empty = Commands::new(self.known.clone(), self.config_hash, self.decls.clone());
        empty.followed = self.followed.clone();
        empty.keep = false;
        empty.records = self.records.clone();
        empty.records.retain(|_, r| r.name != IS12);
        empty.record_order = self.record_order.clone();
        empty.record_bytes = self.record_bytes;
        empty
    }

    /// Takes over `copy`, this timeline computed again from this replica's
    /// snapshot and its log through the same entry
    /// ([`crate::join::recompute`]). The reducer loads the state there and
    /// applies the commands since again, as after an install. Unlike an
    /// install it settles nothing: an entry the contact core holds
    /// unresolved stays held back until the leader decides it. What the
    /// commands applied again become is counted no second time.
    pub fn retake(&mut self, copy: Commands) {
        let old = std::mem::replace(self, copy);
        self.series = (old.series).map(|(series, since)| (series, since.max(old.through + 1)));
        (self.applied, self.installed) = (old.applied, old.installed);
        self.resets = old.resets + 1;
        (self.outcomes, self.settled) = (old.outcomes, old.settled);
        (self.keep, self.keeping) = (old.keep, old.keeping);
        (self.processed, self.reversals) = (old.processed, old.reversals);
        self.retaken = old.processed;
        self.stood = old.stood;
        self.reload_records();
    }

    /// Counts what becomes of the commands from the TAI instant `since` on
    /// into `series`.
    pub fn report_to(&mut self, series: crate::series::Timeline, since: u64) {
        self.series = Some((series, since));
    }

    /// The series, unless the entry that applies is a replayed one.
    fn series(&self) -> Option<&crate::series::Timeline> {
        let (series, since) = self.series.as_ref()?;
        (self.admission.floor() >= *since).then_some(series)
    }

    /// Sets the inputs an output takes its geometry from, before any entry
    /// applies.
    pub fn follow(&mut self, followed: Vec<u16>) {
        self.followed = followed;
    }

    /// The inputs an output takes its geometry from.
    pub fn followed(&self) -> &[u16] {
        &self.followed
    }

    /// The observations and clock verdicts committed so far.
    pub fn observed(&self) -> &Observed {
        &self.observed
    }

    pub fn admission(&self) -> &Admission {
        &self.admission
    }

    /// Takes out the admitted commands whose apply point is at or before
    /// `through`, in apply order, for the reducer to apply off the lock;
    /// [`Commands::record`] records the state they lead to. Until then a
    /// snapshot holds them pending at the boundary before, with the state
    /// there, so it never holds a state without the commands that led to
    /// it, or the commands twice; and a decision or a fault verdict on one
    /// finds it taken. A command of an entry `unresolved` names by log
    /// index stays until the leader decides it: a tick from its apply point
    /// is computed without it. So does one `reduce` faulted on. A command
    /// whose apply point lies past its `expires` leaves without applying,
    /// `expired`. The hold can be older than the snapshot installed last: of
    /// the entries that snapshot holds, only those its replica held back are
    /// held back here. While a fault on a tick ahead of the state awaits its
    /// verdict, the take goes no further than that tick, so its state
    /// before it is kept. Once its verdicts resumed it, the take reaches
    /// into the hold they started only at the hold's end, the latest A_v
    /// among them: a later verdict of the same fault, each stamped the
    /// lead before its own A_v, commits before then and finds the commands
    /// in the hold pending, as on a replica that applied it with the
    /// others. A fault Void whose apply point the take reaches takes
    /// effect at the record, unless `unresolved` names it.
    pub fn take(
        &mut self,
        through: u64,
        unresolved: impl Fn(u64) -> bool,
    ) -> Vec<(Slot, Envelope)> {
        self.cancel();
        let unresolved = |i: u64| {
            !self.stands.contains(&i)
                && (i > self.installed && unresolved(i) || self.taken_over.contains(&i))
        };
        let through = match &self.hold {
            Some(h) if h.from <= through && through < h.until => through.min(self.through),
            _ => through,
        };
        let voids = self
            .voids
            .iter()
            .filter(|(index, (a_v, _))| *a_v <= through && !unresolved(**index));
        let voids = voids.map(|(index, _)| *index).collect();
        let through = match &self.fault {
            Some(f) if f.stage != Stage::Reduce && self.through < f.at => through.min(f.at),
            _ => through,
        };
        // A target its unresolved cancel claims applies nowhere before the
        // cancel's decision, so every replica agrees whether it applied.
        let claimed: BTreeSet<CommandId> = self
            .pending
            .iter()
            .filter(|(s, e)| e.name == CANCEL && unresolved(s.1))
            .filter_map(|(_, e)| e.cancels())
            .collect();
        let later = self.pending.split_off(&(through.saturating_add(1), 0, 0));
        let (mut due, mut expired) = (Vec::new(), Vec::new());
        let mut held_back = BTreeMap::new();
        for (slot, envelope) in std::mem::replace(&mut self.pending, later) {
            let late = unresolved(slot.1);
            if late {
                held_back.entry(slot.1).or_insert(slot.0);
            }
            if late || self.held.contains(&slot) || claimed.contains(&envelope.id) {
                self.pending.insert(slot, envelope);
            } else if envelope.expires.is_some_and(|x| slot.0 > x) {
                expired.push((slot, envelope));
            } else {
                due.push((slot, envelope));
            }
        }
        self.observed.held_back = held_back;
        let pending: BTreeSet<u64> = self.pending.keys().map(|s| s.1).collect();
        self.stands.retain(|i| pending.contains(i));
        // A cancel removes its target if that applies after it, else it is
        // too late.
        let mut cancels = Vec::new();
        let mut i = 0;
        while i < due.len() {
            if due[i].1.name != CANCEL {
                i += 1;
                continue;
            }
            let cancel = due.remove(i);
            let target = cancel
                .1
                .cancels()
                .expect("admission refuses a malformed cancel");
            let target = match due[i..].iter().position(|(_, e)| e.id == target) {
                Some(j) => Some(due.remove(i + j)),
                // Taken apart, the cancel removes a target that expires at
                // its own, later apply point.
                None if let Some(j) = expired
                    .iter()
                    .position(|(s, e)| *s > cancel.0 && e.id == target) =>
                {
                    Some(expired.remove(j))
                }
                None => {
                    let mut later = self.pending.iter().filter(|(s, _)| **s > cancel.0);
                    let slot = later.find(|(_, e)| e.id == target).map(|(s, _)| *s);
                    slot.and_then(|s| self.pending.remove_entry(&s))
                }
            };
            cancels.push((cancel, target));
        }
        self.flight = Some(Flight {
            through,
            due: due.clone(),
            expired,
            voids,
            cancels,
        });
        due
    }

    /// Records what the reducer made of the commands the last
    /// [`Commands::take`] handed out, as the state at the tick boundary
    /// taken through, and a fault in `reduce` stops it there: the commands
    /// from the faulted one on stay, and processing halts at that boundary.
    /// Returns the commands applied, in order; `None`, recording nothing,
    /// when a snapshot install or the restore after a fault Void replaced
    /// the state since the take ([`Commands::resets`]).
    pub fn record(&mut self, reduced: Reduced) -> Option<Vec<(Slot, Envelope)>> {
        let Flight {
            through,
            mut due,
            expired,
            voids,
            cancels,
        } = self.flight.take()?;
        // The apply points of the Voids and of the senders' activations.
        let mut others = Vec::new();
        for index in voids {
            if let Some((a_v, _)) = self.voids.remove(&index) {
                self.took(index);
                others.push(a_v);
            }
        }
        for (slot, envelope) in expired {
            let outcome = (slot.1, envelope.id, Admitted::Refused("expired"));
            self.outcome(outcome);
        }
        let Reduced {
            state,
            fault,
            failed,
            unchanged,
        } = reduced;
        let end = fault.unwrap_or(due.len());
        // The apply point of the last command that changed the state, which
        // a replica that took it in a later step than another names alike.
        let ok = |i: &usize| !failed.iter().any(|(f, _)| f == i);
        let moved = state.as_ref().and_then(|_| {
            let last = (0..end).rfind(|i| ok(i) && !unchanged.contains(i))?;
            Some((
                due[last].0.0,
                (0..end).filter(ok).map(|i| due[i].1.id).collect(),
            ))
        });
        let activations = self.observed.activations();
        let mut raised = Vec::new();
        for (i, (slot, envelope)) in due[..end].iter().enumerate() {
            if failed.iter().any(|(f, _)| *f == i) {
                continue;
            }
            if envelope.name.starts_with(IS05) {
                let input = (self.observed).activate(&envelope.name, &envelope.args, slot.0);
                raised.extend(input.map(|i| (i, slot.0)));
                let sender = envelope.name[IS05.len()..].starts_with("sender.");
                if sender && crate::observe::activates(&envelope.args) {
                    others.push(slot.0);
                }
            }
            let settled = match unchanged.contains(&i) {
                true => Settled::Unchanged,
                false => Settled::Applied,
            };
            self.settle((envelope.id, settled));
        }
        for (i, code) in failed {
            let (slot, envelope) = &due[i];
            self.outcome((slot.1, envelope.id, Admitted::Refused(code)));
        }
        let faulted = fault.map(|k| {
            let slot = due[k].0;
            self.pending.extend(due.drain(k..));
            slot
        });
        self.settle_cancels(cancels, faulted);
        let changed = self.changed;
        let replaced = state.is_some();
        let before = match state {
            Some(state) => std::mem::replace(&mut self.product, state),
            None if due.is_empty() => Vec::new(),
            None => self.product.clone(),
        };
        // A Void changes the view at its apply point on every replica,
        // whether it restored a state there or refused a pending command, and
        // so does an activation of a sender.
        let points = others.iter().chain(moved.as_ref().map(|(at, _)| at));
        self.changed = points.copied().fold(self.changed, u64::max);
        if self.keeping {
            let prior = if replaced { &before } else { &self.product };
            let span = (self.through, through);
            let changes = changes_of(&self.observed, span, prior, &self.product, &others, moved);
            // Of the changes a retake passes again, the last holds the state.
            if through <= self.retaken && !changes.is_empty() {
                self.changes.clear();
            }
            self.changes.extend(changes);
        }
        if let Some((_, envelope)) = due.last() {
            let last = self.last.replace(envelope.id);
            let applied_all = self.applied_all;
            let slots = due.iter().map(|(s, _)| s);
            self.applied_all = slots.fold(applied_all, |d, s| mix(mix(d, s.1), u64::from(s.2)));
            // A Void of the fault awaiting its verdict restores the state
            // from before the fault's tick, so a later one is not kept.
            let restores = self
                .fault
                .as_ref()
                .is_some_and(|f| f.stage != Stage::Reduce && !f.awaited.is_empty());
            // Nor is one of a state that lacks a command: it halts until
            // another state replaces it, and no processed tick drops these.
            if through > self.retaken && !self.lacks() {
                self.kept.push(Kept {
                    through,
                    before: (!restores).then_some(Prior {
                        through: self.through,
                        product: before,
                        last,
                        applied_all,
                        changed,
                        activations,
                    }),
                    raised,
                    taken: due.clone(),
                });
            }
            let lacks = self.lacks();
            if let Some((from, retry)) = &mut self.halt
                && through > *from
                && !lacks
            {
                retry.get_or_insert(through);
            }
            if let Some(f) = &mut self.fault
                && f.stage != Stage::Reduce
                && f.at == through
                && f.awaited.is_empty()
            {
                f.awaited = due.iter().map(|(s, _)| *s).collect();
            }
        }
        if let Some(slot) = faulted {
            self.held.insert(slot);
            self.halted(Stage::Reduce, through, vec![slot]);
        }
        self.upheld.retain(|s| self.pending.contains_key(s));
        self.through = self.through.max(through);
        self.observed.prune(self.through);
        Some(due)
    }
    fn settle_cancels(&mut self, cancels: Vec<Cancel>, faulted: Option<Slot>) {
        // A cancel past the faulted command stays, with its target.
        for ((slot, cancel), target) in cancels {
            if faulted.is_some_and(|f| slot > f) {
                self.pending.insert(slot, cancel);
                self.pending.extend(target);
            } else if let Some((at, t)) = target {
                self.restamps.remove(&(at.1, at.2));
                self.settle((cancel.id, Settled::Applied));
                self.outcome((at.1, t.id, Admitted::Refused("cancelled")));
            } else {
                self.outcome((slot.1, cancel.id, Admitted::Refused("too_late")));
            }
        }
    }

    /// Takes out and records in one call, with `reduce` applying the
    /// commands taken: [`Commands::take`], then [`Commands::record`].
    pub fn advance<R: Into<Reduced>>(
        &mut self,
        through: u64,
        unresolved: impl Fn(u64) -> bool,
        reduce: impl FnOnce(&[(Slot, Envelope)]) -> R,
    ) -> Vec<(Slot, Envelope)> {
        let due = self.take(through, unresolved);
        let reduced = reduce(&due).into();
        self.record(reduced).unwrap_or_default()
    }

    /// Puts the commands of a take not recorded back pending; false when
    /// there was none.
    fn cancel(&mut self) -> bool {
        let Some(f) = self.flight.take() else {
            return false;
        };
        self.pending.extend(f.due.into_iter().chain(f.expired));
        let cancels = f.cancels.into_iter();
        (self.pending).extend(
            cancels
                .flat_map(|(cancel, target)| [Some(cancel), target])
                .flatten(),
        );
        true
    }

    /// The tick boundary the state is reduced through once the take not
    /// yet recorded is: a decision or fault verdict finds what it took
    /// taken.
    fn reached(&self) -> u64 {
        let flight = self.flight.as_ref().map(|f| f.through);
        self.through.max(flight.unwrap_or(0))
    }

    /// The earliest apply point after `t` of a pending command or of a
    /// fault Void still to take effect: a take through a tick boundary
    /// before it changes nothing.
    pub fn next_due(&self, t: u64) -> Option<u64> {
        let command = self.pending.range((t.saturating_add(1), 0, 0)..).next();
        let void = self.voids.values().map(|(a_v, _)| *a_v).filter(|a| *a > t);
        command.map(|(s, _)| s.0).into_iter().chain(void).min()
    }

    /// How often the function's state was replaced other than by
    /// [`Commands::record`]. A reducer that loaded its live state at
    /// another count reloads it from [`Commands::product`].
    pub fn resets(&self) -> u64 {
        self.resets
    }

    /// The log index of the entry applied last, or of the last entry of
    /// the snapshot installed since: what the commands a reducer takes
    /// were applied from. It is current under the timeline's lock, unlike
    /// the log's metrics, which report an apply later.
    pub fn applied(&self) -> u64 {
        self.applied
    }

    /// The id of the last command the function's state applied: a fault
    /// record names the one applied before the faulted tick, and a replica
    /// restarting with a record halts only on that state
    /// ([`Commands::halt`]).
    pub fn last(&self) -> Option<CommandId> {
        self.last
    }

    /// A fault raised in `stage` for the tick at boundary `at`: processing
    /// halts there. For `reduce`, `command` names the pending command it
    /// faulted on, which is held back; one no longer pending halts
    /// nothing. For `derive` or `process` the fault falls on the commands
    /// the tick applied. A tick the state has not reached yet is reduced to
    /// first; `command` then names the first command the tick applied, and
    /// one no longer pending, voided by a verdict that committed since,
    /// halts nothing.
    ///
    /// A replica restarting with a fault record first reduces up to the
    /// tick boundary before the record's tick, then halts with the record's
    /// stage, tick and first command if [`Commands::last`] is the record's
    /// last command: only then is its state the one the fault was raised
    /// on. The reducer runs ahead of processing, so its snapshot can sit
    /// past that boundary, and a state restored from it cannot be reduced
    /// back to it. Unless no command applied from the faulted tick up to
    /// the snapshot's boundary, [`Commands::last`] is then not the
    /// record's, and the replica restarts unhalted with the commands the
    /// fault fell on applied. That is bounded and does not crash-loop: a
    /// Void of one of them diverges the replica.
    pub fn halt(&mut self, stage: Stage, at: u64, command: Option<CommandId>) {
        let pending = self
            .pending
            .iter()
            .find(|(_, e)| Some(e.id) == command)
            .map(|(s, _)| *s);
        let awaited = match stage {
            Stage::Reduce => {
                let Some(slot) = pending else {
                    return;
                };
                self.held.insert(slot);
                vec![slot]
            }
            _ if at > self.through => {
                if command.is_some() && pending.is_none() {
                    return;
                }
                Vec::new()
            }
            _ => self
                .kept
                .iter()
                .find(|k| k.through == at)
                .map(|k| k.taken.iter().map(|(s, _)| *s).collect())
                .unwrap_or_default(),
        };
        self.halted(stage, at, awaited);
    }

    /// Halts processing at `at`, and retries from the first later tick the
    /// reducer already applied commands at. The fault awaiting a verdict
    /// stays the first one until it is decided; a later one halts again.
    fn halted(&mut self, stage: Stage, at: u64, awaited: Vec<Slot>) {
        self.halt = Some(if self.lacks() {
            (self.halt.map_or(at, |(from, _)| from.min(at)), None)
        } else {
            let retry = self.kept.iter().map(|k| k.through).find(|t| *t > at);
            (at, retry)
        });
        self.fault.get_or_insert(Halt {
            stage,
            at,
            awaited,
            voided: Vec::new(),
            voids: Vec::new(),
        });
    }

    /// Whether `reduce` faulted here on a command that already stood: the
    /// other replicas applied it, and no verdict tells this one. Its state
    /// lacks the command whatever applies later, so it processes no tick
    /// until another replica's state replaces it. The Void of an earlier
    /// fault diverges it ([`Commands::resume`]).
    fn lacks(&self) -> bool {
        !self.held.is_disjoint(&self.upheld)
    }

    /// Whether processing halts at the tick at boundary `t`: a fault halted
    /// it at or before `t`, and no command applied after the fault at a
    /// boundary up to `t`, or none ends it (`Commands::lacks`); or the
    /// Voids that ended a fault at or before `t` apply after `t`, or one of
    /// them is held unresolved. The replica withholds such a tick.
    pub fn halts(&self, t: u64) -> bool {
        self.halt
            .is_some_and(|(from, retry)| from <= t && retry.is_none_or(|r| t < r))
            || self
                .hold
                .as_ref()
                .is_some_and(|h| h.from <= t && (t < h.until || !h.voids.is_empty()))
    }

    /// The tick at boundary `t` was read, with this state and the margin
    /// `m`: names what went into it, for its decision
    /// ([`Commands::read_at`]).
    pub fn read(&mut self, t: u64, m: u64) {
        let name = mix(self.observed.name(self.applied_all, t), m);
        if self.reads.last().is_none_or(|(_, n)| *n != name) {
            observe::prune(&mut self.reads, t.saturating_sub(READ_NS));
            observe::keep(&mut self.reads, t, name);
        }
    }

    /// The name of what the tick at boundary `t` was read with: the
    /// commands applied to the state by then, the observations in force and
    /// the margin, both the one the log holds and the one the lane gets.
    /// Replicas that read a tick alike name it alike.
    pub fn read_at(&self, t: u64) -> u64 {
        observe::at(&self.reads, t).copied().unwrap_or(0)
    }

    /// The `digest` of the tick at boundary `t`, with each command `reduce`
    /// faulted on that applies by then and awaits its verdict: a retried
    /// tick is computed without them, beside a replica that applied them.
    /// Replicas that faulted alike compute the same. A tick
    /// [`Commands::halts`] names keeps `digest`: none commits it.
    pub fn digest(&self, t: u64, digest: u64) -> u64 {
        if self.halts(t) {
            return digest;
        }
        let lacks = self.held.range(..=(t, u64::MAX, u32::MAX));
        lacks.fold(digest, |d, s| mix(mix(d, s.1), u64::from(s.2)))
    }

    /// The tick boundaries [`Commands::halts`] is true at, as at most two
    /// intervals `[from, to)`, `to` being `u64::MAX` while open: what a
    /// tick thread reads instead of taking the state's lock.
    pub fn halt_intervals(&self) -> [Option<(u64, u64)>; 2] {
        let halt = self
            .halt
            .map(|(from, retry)| (from, retry.unwrap_or(u64::MAX)));
        let hold = self.hold.as_ref().map(|h| {
            let to = if h.voids.is_empty() {
                h.until
            } else {
                u64::MAX
            };
            (h.from, to)
        });
        [halt, hold]
    }

    /// The fault this replica reports: the earliest that awaits the
    /// leader's verdict, once the state reached its tick.
    pub fn fault(&self) -> Option<Fault> {
        let f = self.fault.as_ref().filter(|f| f.at <= self.through)?;
        Some(Fault {
            stage: f.stage,
            at: f.at,
            commands: f
                .awaited
                .first()
                .zip(f.awaited.last())
                .map(|(a, b)| (*a, *b)),
        })
    }

    /// The lowest log index of a command whose tick is not yet processed:
    /// pending, applied in a tick whose state is kept, or held for a
    /// verdict. A fault can still fall on it, and its Void looks the
    /// command up in the log from there on.
    pub fn unprocessed(&self) -> Option<u64> {
        let kept = self
            .kept
            .iter()
            .flat_map(|k| k.taken.iter().map(|(s, _)| s));
        self.pending
            .keys()
            .chain(kept)
            .chain(&self.held)
            .map(|s| s.1)
            .min()
    }

    /// The tick at boundary `t` was processed without a fault: the states
    /// kept from before it and earlier ticks go, unless a fault falls on
    /// their tick or an earlier one.
    /// A fault that falls on no command awaits no verdict, so it ends
    /// once a tick at or after it is processed.
    pub fn processed(&mut self, t: u64) {
        self.processed = self.processed.max(t);
        if self
            .fault
            .as_ref()
            .is_some_and(|f| f.awaited.is_empty() && f.voided.is_empty() && f.at <= t)
        {
            self.fault = None;
        }
        let keep = match &self.fault {
            Some(f) if f.stage != Stage::Reduce => f.at,
            _ => u64::MAX,
        };
        self.kept.retain(|k| k.through > t || k.through >= keep);
    }

    /// How many commands this state had applied were voided for a fault
    /// once a tick at or after their apply point was processed: the ticks
    /// computed from them were on air with them. A replica whose own fault
    /// does not span a voided slot cannot tell a command it applied from
    /// one admission refused or took as a duplicate there, so it also
    /// counts those that lie between two commands of another voter's fault
    /// it applied.
    pub fn reversals(&self) -> u64 {
        self.reversals
    }

    /// The slots of the pending commands that apply at or before `t`.
    pub(crate) fn due_through(&self, t: u64) -> impl Iterator<Item = &Slot> {
        self.pending
            .range(..=(t, u64::MAX, u32::MAX))
            .map(|(s, _)| s)
    }

    /// The apply point of the fault Void at log index `index` and how often
    /// it was restamped, while it is still to take effect here.
    pub(crate) fn void_at(&self, index: u64) -> Option<(u64, u8)> {
        self.voids.get(&index).copied()
    }

    /// The commands still to apply, by slot.
    pub fn pending(&self) -> impl Iterator<Item = (&Slot, &Envelope)> {
        self.pending.iter()
    }

    /// The commands the recorded state does not show yet: those still to
    /// apply and those a take handed out that is not recorded.
    pub fn unrecorded(&self) -> impl Iterator<Item = (&Slot, &Envelope)> {
        let taken = self.flight.iter().flat_map(|f| {
            let cancels = f.cancels.iter().flat_map(|(c, t)| [Some(c), t.as_ref()]);
            f.due.iter().chain(&f.expired).chain(cancels.flatten())
        });
        self.pending.iter().chain(taken.map(|(s, e)| (s, e)))
    }

    /// The apply point of the activation of the IS-05 command `command` in
    /// force at `at`, recorded or still to be, 0 before any.
    pub fn route(&self, command: &str, at: u64) -> u64 {
        let due = self.unrecorded().filter(|(slot, e)| {
            slot.0 <= at && e.name == command && crate::observe::activates(&e.args)
        });
        let port = self.observed.connections.get(command);
        let active = port.and_then(|c| c.active_at(at));
        let points = due.map(|(slot, _)| slot.0).chain(active.map(|(at, _)| at));
        points.max().unwrap_or(0)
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
    ///
    /// A fault Void still to take effect here is restamped the same way,
    /// and a restamp moves the hold of the fault it ended to the new apply
    /// point. One that stands takes effect; where it ended this replica's
    /// fault and was held back past its apply point, this state diverged.
    ///
    /// The log holds at most one decision per entry, as the leader
    /// guarantees: a second would find what the first moved as taken out
    /// and diverge every replica.
    fn decide(&mut self, index: u64, of: u64, verdicts: &[Verdict]) {
        if (self.observed).decide_flow(of, index, verdicts.first(), &self.followed) {
            return;
        }
        if let Some((a_v, _)) = self.voids.remove(&of) {
            let mut own = self.fault.iter_mut().flat_map(|f| &mut f.voids);
            let own = own.find(|(i, _)| *i == of);
            match verdicts.first() {
                Some(&Verdict::Restamp { apply_ns, count }) => {
                    self.voids.insert(index, (apply_ns, count));
                    if let Some(v) = own {
                        *v = (index, apply_ns);
                    }
                    if let Some(h) = &mut self.hold
                        && let Some(i) = h.voids.iter_mut().find(|i| **i == of)
                    {
                        *i = index;
                        h.until = h.until.max(apply_ns);
                    }
                }
                _ => {
                    let held =
                        own.is_some() || self.hold.as_ref().is_some_and(|h| h.voids.contains(&of));
                    self.diverge(held && a_v <= self.through);
                    self.took(of);
                }
            }
            return;
        }
        self.observed.held_back.remove(&of);
        let slots: Vec<Slot> = self.pending_of(of).map(|(s, _)| *s).collect();
        let taken = verdicts.iter().enumerate().any(|(position, v)| {
            *v != Verdict::Stands && !slots.iter().any(|s| s.2 as usize == position)
        });
        self.diverge(taken);
        for slot in slots {
            let verdict = verdicts.get(slot.2 as usize).unwrap_or(&Verdict::Stands);
            let to = match *verdict {
                Verdict::Stands => {
                    // Held back past its apply point, a command others
                    // applied there is missing here, unless a cancel still
                    // takes it out. A cancel is missing only where its
                    // target applied.
                    let envelope = &self.pending[&slot];
                    let sound = match envelope.cancels() {
                        Some(target) => self.unapplied(target),
                        None => self.claimed(&slot, envelope.id),
                    };
                    self.diverge(slot.0 <= self.reached() && !sound);
                    self.stands.insert(of);
                    continue;
                }
                Verdict::Restamp { apply_ns, count } => {
                    self.restamps.insert((index, slot.2), count);
                    let id = self.pending[&slot].id;
                    self.settle((id, Settled::Restamped(apply_ns)));
                    Some((apply_ns, index, slot.2))
                }
                Verdict::Void(why) => {
                    let id = self.pending[&slot].id;
                    self.outcome((of, id, Admitted::Refused(why.reason())));
                    None
                }
            };
            let envelope = self.pending.remove(&slot).expect("listed above");
            self.restamps.remove(&(slot.1, slot.2));
            self.admission.decided(&slot, to);
            // The leader dropped a cancel since the target applied or
            // another cancel took it out: held back past its apply point
            // and claimed by no other, it is missing here.
            if let Some(target) = envelope.cancels() {
                let missing = (self.pending.iter()).any(|(s, e)| {
                    e.id == target && s.0 <= self.reached() && !self.claimed(s, target)
                });
                self.diverge(missing);
            }
            if let Some(to) = to {
                self.place(to, envelope);
            }
        }
    }

    /// Puts a command on the timeline at the slot an entry gives it. Where
    /// that entry committed past the slot's apply point, the command is
    /// held back from now on, not only from the next take: a snapshot can
    /// come first.
    fn place(&mut self, slot: Slot, envelope: Envelope) {
        if slot.0 <= self.reached() {
            let back = &mut self.observed.held_back;
            back.entry(slot.1).or_insert(slot.0);
        }
        self.pending.insert(slot, envelope);
    }

    /// Whether a pending cancel applying before `slot` takes out the
    /// command `id` there.
    fn claimed(&self, slot: &Slot, id: CommandId) -> bool {
        let mut before = self.pending.range(..slot);
        before.any(|(_, e)| e.cancels() == Some(id))
    }

    /// Whether a pending command of an entry `held` names waits for the
    /// leader's decision. One does not that a pending cancel takes out
    /// before it applies: the leader decides it only once that cancel took
    /// it out ([`crate::leader::Leader::decide`]). A cancel of a held entry
    /// waits for its own decision.
    pub fn awaits(&self, held: impl Fn(u64) -> bool) -> bool {
        let mut pending = self.pending.iter();
        pending.any(|(slot, e)| held(slot.1) && !self.claimed(slot, e.id))
    }

    /// Whether the command `id` changed nothing here: it is pending, or it
    /// was refused or cancelled, here or before the snapshot installed. One
    /// nothing is kept of counts as applied.
    fn unapplied(&self, id: CommandId) -> bool {
        let mut taken = self.flight.iter().flat_map(|f| &f.cancels);
        self.pending.values().any(|e| e.id == id)
            || self.gone.contains(&id)
            || taken.any(|(_, t)| t.as_ref().is_some_and(|(_, t)| t.id == id))
            || matches!(
                self.record_of(id).and_then(|r| r.fate),
                Some(Fate::Refused(_))
            )
    }

    fn diverge(&mut self, contradicted: bool) {
        self.diverged |= contradicted;
    }

    /// Applies the leader's verdict on the command at `slot`, which an
    /// engine voter faulted on. Admission drops a voided command at the
    /// verdict, whatever this state holds, so admission stays a function of
    /// the log.
    ///
    /// ```text
    /// the fault this replica awaits a verdict for falls on it:
    ///   stands -> diverged
    ///   voided -> once every command the fault falls on is: resumed at
    ///             the latest A_v of their Voids
    /// pending here: voided -> it leaves; stands -> diverged if held back
    ///                                     past its apply point, else a
    ///                                     fault on it halts for good
    /// between two commands of this replica's fault, or past its state:
    ///   never applied here -> nothing
    /// applied here: voided -> diverged, a reversal once a tick from its
    ///                         apply point was processed
    ///               stands -> nothing
    /// ```
    ///
    /// A slot between two commands of a fault that its tick did not take
    /// holds a command admission refused or took as a duplicate. A voter
    /// whose own fault spans it leaves it alone, so a fault on every voter
    /// diverges none of them.
    ///
    /// The Void at log index `index` takes effect at its apply point A_v
    /// ([`Commands::record`]).
    fn fault_verdict(&mut self, index: u64, slot: Slot, void: Option<(Stage, u64)>) {
        if let Some((_, a_v)) = void {
            self.admission.decided(&slot, None);
            self.restamps.remove(&(slot.1, slot.2));
            self.voids.insert(index, (a_v, 0));
        }
        let own = self
            .fault
            .as_mut()
            .and_then(|f| Some((f.awaited.iter().position(|s| *s == slot)?, f)));
        if let Some((i, f)) = own {
            f.awaited.remove(i);
            let Some((_, apply_ns)) = void else {
                self.stood.insert(slot);
                self.diverge(true);
                return;
            };
            f.voided.push(slot);
            f.voids.push((index, apply_ns));
            if f.awaited.is_empty() {
                self.resume();
            }
            return;
        }
        let spanned = self.fault.as_ref().is_some_and(|f| f.spans(&slot));
        // Also while `reduce` runs on it: its fault is recorded only after.
        if void.is_none() && self.unrecorded().any(|(s, _)| *s == slot) {
            self.upheld.insert(slot);
        }
        match (self.pending.get(&slot).map(|e| e.id), void) {
            (Some(id), Some((stage, _))) => {
                self.pending.remove(&slot);
                self.void(slot, id, stage);
            }
            (Some(_), None) => self.diverge(slot.0 <= self.reached()),
            (None, _) if spanned || slot.0 > self.reached() => {}
            (None, Some(_)) => {
                self.diverge(true);
                self.reversals += u64::from(self.processed >= slot.0);
            }
            (None, None) => {}
        }
    }

    /// Takes the verdict of a fault that fell again on a command that
    /// stands: computed again from the store, this replica faulted on it a
    /// second time, and the leader decides no command twice. It diverged,
    /// as at the first verdict. The caller asks beside a donor alone:
    /// without one, no other state is there to take.
    pub fn faulted_again(&mut self) {
        let Some(f) = &mut self.fault else {
            return;
        };
        let awaited = f.awaited.len();
        f.awaited.retain(|s| !self.stood.contains(s));
        let again = f.awaited.len() < awaited;
        self.diverge(again);
    }

    /// Ends the fault every command of which was voided: a `reduce` fault's
    /// command leaves; a tick's commands leave, the state from before the
    /// tick returns, and the commands applied since are pending again.
    /// Either way processing halts from the fault's tick until the tick at
    /// the latest apply point A_v of the Voids, also where a retry had
    /// resumed it, so every replica that faulted alike processes again from
    /// that tick on, on equal state. It halts past A_v while it holds one
    /// of them unresolved: a Void learned past its apply deadline takes
    /// effect only at the leader's decision on it, a restamp to a later
    /// A_v or a verdict that it stands, which diverges this replica.
    /// The hold of an earlier fault that still halts processing stays: the
    /// two merge, from the earlier tick until the later A_v and past it
    /// while any of their Voids is held unresolved.
    fn resume(&mut self) {
        let Some(f) = self.fault.take() else {
            return;
        };
        let stage = f.stage;
        // The first kept tick at or after a fault that falls on commands
        // holds the state from before it ([`Commands::record`]).
        // A take not recorded yet applies to the state replaced here, so
        // its commands are pending again too.
        if stage != Stage::Reduce
            && let Some(i) = self.kept.iter().position(|k| k.through >= f.at)
            && let Some(before) = self.kept[i].before.take()
        {
            let mut raised = Vec::new();
            for k in self.kept.drain(i..) {
                self.pending.extend(k.taken);
                raised.extend(k.raised);
            }
            self.observed.undo(before.activations, &raised);
            self.cancel();
            self.through = before.through;
            (self.product, self.last) = (before.product, before.last);
            self.changed = before.changed;
            self.applied_all = before.applied_all;
            self.changes.clear();
            self.resets += 1;
        }
        let reversed = stage != Stage::Reduce && self.processed >= f.at;
        for slot in f.voided {
            if let Some(envelope) = self.pending.remove(&slot) {
                self.void(slot, envelope.id, stage);
                self.reversals += u64::from(reversed);
            }
        }
        // The command it lacks would be taken again after later ones, or on
        // the state from before a tick, which such a state keeps for no later
        // command.
        self.diverge(self.lacks());
        self.held.clear();
        self.halt = None;
        let voids = f.voids.iter().map(|(i, _)| *i);
        let mut hold = Hold {
            from: f.at,
            until: f.voids.iter().map(|(_, a_v)| *a_v).max().unwrap_or(0),
            voids: voids.filter(|i| self.voids.contains_key(i)).collect(),
        };
        let processed = self.processed;
        if let Some(h) = self
            .hold
            .take()
            .filter(|h| !h.voids.is_empty() || processed < h.until)
        {
            hold.from = hold.from.min(h.from);
            hold.until = hold.until.max(h.until);
            hold.voids.extend(h.voids);
        }
        self.hold = Some(hold);
    }

    /// The fault Void at log index `index` took effect: past its apply
    /// point it no longer holds processing. Once every Void of the hold
    /// did, a replica that processed the tick at their latest apply point
    /// already cannot resume there: it diverged.
    fn took(&mut self, index: u64) {
        if let Some(h) = &mut self.hold
            && let Some(i) = h.voids.iter().position(|v| *v == index)
        {
            h.voids.remove(i);
            let resumed = h.voids.is_empty() && self.processed >= h.until;
            self.diverge(resumed);
        }
    }

    /// Records the Void of the command `id` at `slot` for a fault in
    /// `stage`.
    fn void(&mut self, slot: Slot, id: CommandId, stage: Stage) {
        self.outcome((slot.1, id, Admitted::Refused(stage.reason())));
        self.held.remove(&slot);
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

    /// The apply point of the last command that changed the state, which
    /// `reduce` did not count unchanged, or of the last fault Void, on
    /// every replica alike; 0 before any. A snapshot carries
    /// it, and a replica that took that command in a later step than
    /// another, as after a hold, names the same.
    pub fn changed(&self) -> u64 {
        self.changed
    }

    /// From now on keeps each change a record passes for
    /// [`Commands::take_changes`], which the caller then calls for as
    /// long as it runs; until then none is kept.
    pub fn keep_changes(&mut self) {
        self.keeping = true;
    }

    /// Each change a record passed since the last call, in order of its
    /// boundary. A reset clears them: the state is then
    /// [`Commands::product`], changed at [`Commands::changed`].
    pub fn take_changes(&mut self) -> Vec<Change> {
        std::mem::take(&mut self.changes)
    }

    /// Keeps outcomes and settled commands for [`Commands::take_outcomes`]
    /// and [`Commands::take_settled`], or drops them as they come.
    pub fn keep_outcomes(&mut self, keep: bool) {
        self.keep = keep;
        if !keep {
            self.outcomes.clear();
            self.settled.clear();
        }
    }

    /// The record of the command `id`, if admission took it and it is
    /// still kept.
    pub fn record_of(&self, id: CommandId) -> Option<CommandRecord> {
        let keyless = self.records.get(&id).cloned();
        keyless.or_else(|| self.admission.record_of(id))
    }

    /// Every record kept, in log order.
    pub fn records(&self) -> Vec<(CommandId, CommandRecord)> {
        let mut all: Vec<_> = self.admission.records().collect();
        all.extend(self.records.iter().map(|(id, r)| (*id, r.clone())));
        all.sort_by_key(|(_, r)| r.index);
        all
    }

    fn outcome(&mut self, (index, id, admitted): (u64, CommandId, Admitted)) {
        if let Admitted::Refused(code) = admitted {
            self.fate(id, Fate::Refused(code.into()));
            if let Some(series) = self.series() {
                series.refused(code);
            }
        }
        if self.keep {
            self.outcomes.push((index, id, admitted));
        }
    }

    fn fate(&mut self, id: CommandId, fate: Fate) {
        match self.records.get_mut(&id) {
            Some(r) => {
                let ended = r.fate.replace(fate).is_none();
                if ended && r.name != IS12 {
                    self.record_order.push_back((self.admission.floor(), id));
                }
            }
            None => self.admission.settle(id, fate),
        }
    }

    fn settle(&mut self, (id, settled): (CommandId, Settled)) {
        match (settled, &self.series) {
            (Settled::Restamped(_), _) => {
                if let Some(series) = self.series() {
                    series.restamped();
                }
            }
            // The reducer gets to a command after entries past it raised
            // the floor, so its own apply point says when it applied.
            (_, Some((series, since))) => {
                if let Some(r) = self.record_of(id).filter(|r| r.apply_at >= *since) {
                    series.applied(r.late_by);
                }
            }
            _ => {}
        }
        match settled {
            Settled::Applied => self.fate(id, Fate::Applied),
            Settled::Unchanged => self.fate(id, Fate::Unchanged),
            Settled::Restamped(at) => match self.records.get_mut(&id) {
                Some(r) => r.restamp(at),
                None => self.admission.restamped(id, at),
            },
        }
        if self.keep {
            self.settled.push((id, settled));
        }
    }

    /// Records the keyless command `envelope` admission took at log index
    /// `index`, and lets go of those of commands that ended more than
    /// [`RETENTION`] behind the floor, or the oldest of them past
    /// [`KEY_BYTES`]. One that waits stays: the pending set's bound holds
    /// their number. Of IS-12 writes it keeps the last [`IS12_RECORDS`].
    /// Admission keeps a keyed command's record.
    fn remember(&mut self, index: u64, envelope: &Envelope, stamp: &Stamp) {
        if envelope.idem.is_some() {
            return;
        }
        let record = CommandRecord::new(index, envelope, stamp);
        // Kept apart, so no number of IS-12 writes retires the record of
        // a function's command.
        if envelope.name == IS12 {
            self.records.insert(envelope.id, record);
            self.is12_order.push_back(envelope.id);
            if self.is12_order.len() > IS12_RECORDS {
                let old = self.is12_order.pop_front().expect("past the bound");
                self.records.remove(&old);
            }
            return;
        }
        self.record_bytes += record.bytes();
        if let Some(old) = self.records.insert(envelope.id, record) {
            self.record_bytes -= old.bytes();
        }
        let limit = self.admission.floor().saturating_sub(RETENTION);
        while let Some(&(at, id)) = self.record_order.front() {
            if at >= limit && self.record_bytes <= KEY_BYTES {
                break;
            }
            self.record_order.pop_front();
            if let Some(old) = self.records.remove(&id) {
                self.record_bytes -= old.bytes();
            }
        }
    }

    /// Records the keyless command `envelope` waiting at `slot` from the
    /// envelope, its lead and lateness unknown, where no record is kept.
    fn recall(&mut self, slot: &Slot, envelope: &Envelope) {
        if self.record_of(envelope.id).is_some() {
            return;
        }
        let stamp = Stamp {
            apply_at: slot.0,
            floor: 0,
            lead: 0,
            late_by: 0,
            term: 0,
        };
        self.remember(slot.1, envelope, &stamp);
        let restamps = self.restamps(slot).into();
        if let Some(r) = self.records.get_mut(&envelope.id) {
            r.restamps = restamps;
        }
    }

    /// Brings the keyless records in line with a state just loaded: each
    /// command pending there has one that says so, and one that ended
    /// unseen, its record still waiting, has none. Nor has one a pending
    /// cancel names that the state does not hold as gone: this replica may
    /// have cancelled it in time, but the state loaded applied it.
    fn reload_records(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        let slots: BTreeMap<_, _> = pending.iter().map(|(s, e)| (e.id, s)).collect();
        let targets: BTreeSet<_> = pending.values().filter_map(Envelope::cancels).collect();
        let mut records = std::mem::take(&mut self.records);
        records.retain(|id, r| {
            if let Some(slot) = slots.get(id) {
                r.late_by += slot.0.saturating_sub(r.apply_at);
                r.apply_at = slot.0;
                r.restamps = self.restamps(slot).into();
                r.fate = None;
            } else if r.fate.is_none() || targets.contains(id) && !self.gone.contains(id) {
                self.record_bytes -= r.bytes();
                return false;
            }
            true
        });
        let ended = |r: &CommandRecord| r.fate.is_some();
        (self.record_order).retain(|(_, id)| records.get(id).is_some_and(ended));
        self.records = records;
        for (slot, envelope) in &pending {
            self.recall(slot, envelope);
        }
        self.pending = pending;
    }

    /// What became of each command since the last call, in the order it
    /// was recorded, not in log order: admission's answer when its entry
    /// applies; an expiry or a refusal by `reduce` when its tick is
    /// recorded; a fault Void when the verdicts that void it apply. Each
    /// names the command's log index.
    pub fn take_outcomes(&mut self) -> Vec<(u64, CommandId, Admitted)> {
        std::mem::take(&mut self.outcomes)
    }

    /// What became of the admitted commands since the last call: applied,
    /// unchanged or restamped, in the order it happened.
    pub fn take_settled(&mut self) -> Vec<(CommandId, Settled)> {
        std::mem::take(&mut self.settled)
    }
}

impl State for Commands {
    fn apply(&mut self, log_id: LogId<NodeId>, body: Option<&[u8]>) -> Result<(), Error> {
        self.applied = log_id.index;
        let Some(body) = body else {
            return Ok(());
        };
        let entry = Entry::decode(body)?;
        if let Some((command, _)) = entry_lacking(&entry, &self.known) {
            return Err(Error::UnknownDigest { command });
        }
        let index = log_id.index;
        // A decision moves what it restamps, its lock included, before its
        // own floor and E release and drop what lies below them.
        if let Body::Decide {
            index: of,
            verdicts,
        } = &entry.body
        {
            self.decide(index, *of, verdicts);
        }
        let outcomes = self.admission.admit(index, &entry, &self.decls)?;
        let e_ns = entry.e_ns;
        match entry.body {
            Body::Commands(commands) => {
                for (position, ((envelope, stamp), (id, mut admitted))) in
                    commands.into_iter().zip(outcomes).enumerate()
                {
                    // A cancel waits at its own apply point, in timeline
                    // order, and is decided like any command when late.
                    if admitted == Admitted::Yes && envelope.name.starts_with(IS05) {
                        self.observed.stage(&envelope.name, &envelope.args);
                    }
                    // An IS-12 write applies here, as IS-12 schedules
                    // nothing, so no decision finds it pending.
                    let mut is12 = None;
                    if let Admitted::Yes | Admitted::Cancels(_) = admitted {
                        let slot = (stamp.apply_at, index, position as u32);
                        self.remember(index, &envelope, &stamp);
                        if envelope.name == IS12 {
                            match self.observed.is12(&envelope.args, e_ns) {
                                Ok(true) => is12 = Some(Settled::Applied),
                                Ok(false) => is12 = Some(Settled::Unchanged),
                                Err(code) => admitted = Admitted::Refused(code),
                            }
                        } else {
                            self.place(slot, envelope);
                        }
                    }
                    self.outcome((index, id, admitted));
                    if let Some(settled) = is12 {
                        self.settle((id, settled));
                    }
                }
            }
            Body::Decide { .. } => {}
            Body::FaultVerdict { slot, void } => self.fault_verdict(index, slot, void),
            Body::Registrar { ordinal, pod_ip } => self.observed.registrar(ordinal, pod_ip, e_ns),
            Body::Registered { registrar_at, held } => {
                if self.observed.registrar.as_ref().map(|(_, _, at)| *at) == Some(registrar_at) {
                    self.observed.registered = Some(held);
                }
            }
            body => {
                if let (
                    Some(series),
                    Body::UnitVerdict {
                        output,
                        diverged,
                        agreed,
                        majority,
                        ..
                    },
                ) = (self.series(), &body)
                {
                    series.judged(*output, diverged.len(), agreed.len(), *majority);
                }
                self.observed.apply(&body);
                if let Body::InputFlow {
                    input,
                    digest,
                    apply_ns,
                    ..
                } = body
                {
                    self.observed.entered(index, input, apply_ns, digest);
                    self.observed.record_build(&self.followed);
                }
            }
        }
        Ok(())
    }

    /// Commands taken and not recorded yet are written pending, with the
    /// state from before them. A state with a command pending that a fault
    /// verdict let stand is written as diverged: the verdict lies below the
    /// snapshot, so a fault on the command after a restore would get none.
    fn encode(&self) -> Vec<u8> {
        let taken;
        let pending = match &self.flight {
            Some(_) => {
                taken = self.unrecorded().map(|(s, e)| (*s, e.clone())).collect();
                &taken
            }
            None => &self.pending,
        };
        let targets = pending.values().filter_map(Envelope::cancels);
        let gone: BTreeSet<_> = targets.filter(|id| self.unapplied(*id)).collect();
        let state = (
            SNAPSHOT_FORMAT,
            &self.config_hash,
            &self.admission,
            pending,
            self.through,
            &self.product,
            self.last,
            &self.restamps,
            &self.voids,
            self.diverged || !self.upheld.is_empty(),
            &self.observed,
            self.changed,
            gone,
            self.applied_all,
            &self.held,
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
        let (last, restamps, voids, diverged, observed, changed, gone, applied_all, held): After =
            postcard::from_bytes(rest).map_err(undecodable)?;
        if let Some((command, _)) = admission.lacking(&self.known) {
            return Err(Error::UnknownDigest { command });
        }
        self.admission = admission;
        self.pending = pending;
        self.through = through;
        self.product = product;
        self.last = last;
        self.restamps = restamps;
        self.voids = voids;
        self.diverged = diverged;
        self.observed = observed;
        self.changed = changed;
        self.gone = gone;
        self.applied_all = applied_all;
        self.changes.clear();
        self.outcomes.clear();
        self.kept.clear();
        // The state lacks what `reduce` faulted on where it was taken: that
        // fault awaits its verdict here too.
        self.fault = held.first().map(|slot| Halt {
            stage: Stage::Reduce,
            at: slot.0,
            awaited: vec![*slot],
            voided: Vec::new(),
            voids: Vec::new(),
        });
        self.held = held;
        self.stood.clear();
        self.upheld.clear();
        self.stands.clear();
        self.taken_over = self.observed.held_back.keys().copied().collect();
        self.halt = None;
        self.hold = None;
        self.flight = None;
        self.resets += 1;
        self.reload_records();
        Ok(())
    }

    /// Not while a decision contradicted the state, nor while it holds a
    /// command back past its apply point, which the leader may let stand,
    /// nor while a fault verdict let a pending command stand: a snapshot
    /// does not name it, and `reduce` may fault on it here.
    fn sound(&self) -> bool {
        !self.diverged && self.observed.held_back.is_empty() && self.upheld.is_empty()
    }

    fn install(&mut self, bytes: &[u8], last: Option<LogId<NodeId>>) -> Result<(), Error> {
        self.decode(bytes)?;
        self.applied = last.map_or(0, |id| id.index);
        self.installed = self.applied;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use openraft::CommittedLeaderId;

    use super::*;
    use crate::entry::{Stamp, Void, When};

    const S: u64 = 1_000_000_000;

    pub(crate) fn at(index: u64) -> LogId<NodeId> {
        LogId::new(CommittedLeaderId::new(1, 1), index)
    }

    pub(crate) fn command(id: u8, key: Option<&str>, apply_at: u64) -> (Envelope, Stamp) {
        let mut envelope = crate::admission::tests::envelope(id, key, 0);
        envelope.args = vec![id];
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
        known_under(Decls::new())
    }

    fn known_under(decls: Decls) -> Commands {
        Commands::new(BTreeMap::from([("cut".into(), [1; 32])]), [0; 32], decls)
    }

    pub(crate) fn enabled() -> Commands {
        let mut c = known();
        let enable = body(Body::EnableCommands(vec![("cut".into(), [1; 32])]));
        c.apply(at(1), Some(&enable)).unwrap();
        c
    }

    // An IS-05 command stages its parameters at its commit, on every
    // replica alike, and makes them active only at its apply point and
    // only when it asks for an activation; a snapshot carries both.
    #[test]
    fn an_is05_command_stages_at_commit_and_activates_at_its_apply_point() {
        let name = format!("{IS05}receiver.cam-a");
        let digest = crate::entry::is05_digest(&name);
        let lock = crate::entry::Decl {
            keys: vec![name.clone()],
            set: true,
            lock: true,
            max_ahead: 10 * S,
        };
        let mut c = Commands::new(
            BTreeMap::from([(name.clone(), digest)]),
            [0; 32],
            Decls::from([(name.clone(), lock)]),
        );
        let enable = body(Body::EnableCommands(vec![(name.clone(), digest)]));
        c.apply(at(1), Some(&enable)).unwrap();
        let is05 = |id, params: &str, activation: &str, apply_at| {
            let (mut e, stamp) = command(id, None, apply_at);
            (e.name, e.digest) = (name.clone(), digest);
            e.args = format!(r#"{{"params":{params},"activation":{activation}}}"#).into_bytes();
            (e, stamp)
        };
        let scheduled = r#"{"mode":"activate_scheduled_absolute","requested_time":"3:0"}"#;
        let staged = body(Body::Commands(vec![
            is05(1, r#"{"master_enable":false}"#, "null", 2 * S),
            is05(2, r#"{"master_enable":true}"#, scheduled, 3 * S),
        ]));
        c.apply(at(2), Some(&staged)).unwrap();
        let port = &c.observed().connections[&name];
        assert_eq!(port.staged.as_deref(), Some(r#"{"master_enable":true}"#));
        assert!(port.active.is_empty());
        // One refused while the activation holds the port stages nothing.
        let refused = is05(3, r#"{"master_enable":null}"#, scheduled, 4 * S);
        let third = body(Body::Commands(vec![refused]));
        c.apply(at(3), Some(&third)).unwrap();
        let outcomes = c.take_outcomes();
        assert!(matches!(
            outcomes.last(),
            Some((3, _, Admitted::Locked { .. }))
        ));
        let port = &c.observed().connections[&name];
        assert_eq!(port.staged.as_deref(), Some(r#"{"master_enable":true}"#));
        // The route is the activation's from its apply point on, also while
        // it is not recorded: before a take and held unresolved past it.
        let route = |c: &Commands| [3 * S - 1, 3 * S, 5 * S].map(|t| c.route(&name, t));
        assert_eq!(route(&c), [0, 3 * S, 3 * S]);
        let mut held = Commands::new(c.known.clone(), [0; 32], Decls::new());
        held.decode(&c.encode()).unwrap();
        held.take(5 * S, |i| i == 2);
        assert_eq!(route(&held), [0, 3 * S, 3 * S]);
        assert!(held.observed().connections[&name].active.is_empty());
        assert_eq!(c.advance(3 * S, |_| false, |_| vec![]).len(), 2);
        assert_eq!(route(&c), [0, 3 * S, 3 * S]);
        let port = &c.observed().connections[&name];
        let (at3, (params, activation)) = port.active_at(3 * S).unwrap();
        assert_eq!((at3, params.as_str()), (3 * S, r#"{"master_enable":true}"#));
        assert_eq!(activation, scheduled);
        assert!(port.active_at(3 * S - 1).is_none());
        let mut restored = Commands::new(c.known.clone(), [0; 32], Decls::new());
        restored.decode(&c.encode()).unwrap();
        assert_eq!(restored.observed().connections, c.observed().connections);
    }

    // An activation applied in a tick that faulted is voided with it: a
    // replica that had applied it is back on the connection and the
    // liveness from before, as one that never reached the tick stays, and
    // what was observed since stands. That holds though the verdict takes
    // longer than either is kept for.
    #[test]
    fn a_voided_activation_is_undone_on_a_replica_that_applied_it() {
        let name = format!("{IS05}receiver.cam-a");
        let digest = crate::entry::is05_digest(&name);
        let known = BTreeMap::from([(name.clone(), digest)]);
        let is05 = |id, flow: &str, apply_at| {
            let (mut e, stamp) = command(id, None, apply_at);
            (e.name, e.digest) = (name.clone(), digest);
            let args = r#"{"params":{"f":"FLOW"},"activation":{"mode":"m"},"input":0}"#;
            e.args = args.replace("FLOW", flow).into_bytes();
            (e, stamp)
        };
        let replica = |reduced: bool| {
            let mut c = Commands::new(known.clone(), [0; 32], Decls::new());
            let live = |live, apply_ns| {
                body(Body::InputLiveness {
                    input: 0,
                    live,
                    apply_ns,
                })
            };
            let enable = body(Body::EnableCommands(vec![(name.clone(), digest)]));
            let two = vec![is05(1, "a", S), is05(2, "b", 3 * S)];
            let entries = [enable, live(false, 2 * S), body(Body::Commands(two))];
            for (i, e) in (1..).zip(&entries) {
                c.apply(at(i), Some(e)).unwrap();
            }
            c.advance(2 * S, |_| false, |_| vec![]);
            c.processed(2 * S);
            if reduced {
                c.advance(3 * S, |_| false, |_| vec![]);
                assert!(c.observed().live_at(0, 3 * S));
                c.halt(Stage::Process, 3 * S, None);
                c.advance(8 * S, |_| false, |_| vec![]);
            }
            c.apply(at(4), Some(&live(false, 12 * S))).unwrap();
            let void = Some((Stage::Process, 10 * S));
            fault_verdict(&mut c, 5, (3 * S, 3, 1), void);
            c.advance(10 * S, |_| false, |_| vec![]);
            assert!(!c.diverged());
            let o = c.observed();
            let (at, (params, _)) = o.connections[&name].active_at(10 * S).unwrap();
            assert_eq!((at_flow(params), at), ("a", S), "reduced: {reduced}");
            (o.connections.clone(), o.live_at(0, 10 * S), o.live.clone())
        };
        fn at_flow(params: &str) -> &str {
            params.split('"').nth(3).unwrap()
        }
        let (reduced, ahead) = (replica(true), replica(false));
        assert_eq!(reduced, ahead);
        assert!(!reduced.1, "the liveness the activation raised is undone");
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

    // A snapshot taken while the reducer applies what it took holds those
    // commands pending at the boundary before, with the state there; the
    // record then moves both on.
    #[test]
    fn a_snapshot_between_take_and_record_holds_the_taken_commands_pending() {
        let mut c = enabled();
        c.apply(
            at(2),
            Some(&body(Body::Commands(vec![command(1, None, 2 * S)]))),
        )
        .unwrap();
        assert_eq!(c.take(2 * S, |_| false).len(), 1);
        let mut restored = known();
        restored.decode(&c.encode()).unwrap();
        assert_eq!(restored.pending_of(2).count(), 1);
        assert_eq!(restored.product(), (0, &[][..]));
        assert!(c.record(vec![7].into()).is_some());
        assert_eq!(c.product(), (2 * S, &[7][..]));
        assert_eq!(c.pending_of(2).count(), 0);
    }

    // An install while the reducer applies what it took replaces the
    // timeline: the record records nothing, and the reducer reloads.
    #[test]
    fn an_install_between_take_and_record_drops_the_take() {
        let mut c = enabled();
        c.apply(
            at(2),
            Some(&body(Body::Commands(vec![command(1, None, 2 * S)]))),
        )
        .unwrap();
        let donor = c.encode();
        let resets = c.resets();
        c.take(2 * S, |_| false);
        c.decode(&donor).unwrap();
        assert!(c.record(vec![7].into()).is_none());
        assert_eq!(c.resets(), resets + 1);
        assert_eq!(c.product(), (0, &[][..]));
        assert_eq!(c.take(2 * S, |_| false).len(), 1);
    }

    // A command whose apply point lies past its expiry never reaches
    // reduce, and every replica records it expired; one the reducer
    // refuses records the code it refused it with.
    #[test]
    fn an_expired_or_refused_command_records_its_outcome() {
        let mut c = enabled();
        let (mut late, stamp) = command(1, None, 3 * S);
        late.expires = Some(2 * S);
        let entry = body(Body::Commands(vec![(late, stamp), command(2, None, 3 * S)]));
        c.apply(at(2), Some(&entry)).unwrap();
        c.take_outcomes();
        let refused = |due: &[(Slot, Envelope)]| {
            assert_eq!(ids(due), [2]);
            Reduced {
                failed: vec![(0, "args_invalid")],
                ..Reduced::default()
            }
        };
        c.advance(3 * S, |_| false, refused);
        assert_eq!(
            c.take_outcomes(),
            [
                (2, CommandId([1; 16]), Admitted::Refused("expired")),
                (2, CommandId([2; 16]), Admitted::Refused("args_invalid"))
            ]
        );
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

    // A cancel waits at its own apply point and removes its target there
    // when the target applies after it, with the outcome `cancelled`. A
    // cancel committed late, after every replica applied its target as a
    // leader change can make it, is held unresolved; the leader restamps
    // it past the target, where it is too late, and no replica diverges.
    // A cancel whose arguments are not a command id is refused at
    // admission, and the log goes on.
    #[test]
    fn a_cancel_removes_its_target_in_timeline_order() {
        let cancel = |id: u8, args: Vec<u8>, at| {
            let (mut e, s) = command(id, None, at);
            e.name = CANCEL.into();
            e.digest = [0; 32];
            e.args = args;
            (e, s)
        };
        let target = body(Body::Commands(vec![command(1, None, 5 * S)]));
        let cancels = body(Body::Commands(vec![cancel(2, vec![1; 16], 3 * S)]));
        let mut c = enabled();
        c.apply(at(2), Some(&target)).unwrap();
        c.apply(at(3), Some(&cancels)).unwrap();
        assert!(c.advance(u64::MAX, |_| false, |_| vec![]).is_empty());
        assert_eq!(
            c.take_outcomes(),
            [
                (2, CommandId([1; 16]), Admitted::Yes),
                (3, CommandId([2; 16]), Admitted::Cancels((5 * S, 2, 0))),
                (2, CommandId([1; 16]), Admitted::Refused("cancelled")),
            ]
        );
        assert!(!c.diverged());

        let mut c = enabled();
        c.apply(at(2), Some(&target)).unwrap();
        assert_eq!(c.advance(5 * S, |_| false, |_| vec![]).len(), 1);
        c.apply(at(3), Some(&cancels)).unwrap();
        let late = |i: u64| i == 3;
        assert!(c.advance(6 * S, late, |_| vec![]).is_empty());
        assert_eq!(c.pending_of(3).count(), 1, "held for the decision");
        let restamp = Verdict::Restamp {
            apply_ns: 7 * S,
            count: 1,
        };
        let verdicts = vec![restamp];
        c.apply(at(4), Some(&body(Body::Decide { index: 3, verdicts })))
            .unwrap();
        assert!(c.advance(u64::MAX, |_| false, |_| vec![]).is_empty());
        let outcomes = c.take_outcomes();
        let too_late = (4, CommandId([2; 16]), Admitted::Refused("too_late"));
        assert_eq!(outcomes.last(), Some(&too_late));
        assert!(!c.diverged());

        let malformed = body(Body::Commands(vec![cancel(3, vec![1; 3], 3 * S)]));
        let mut c = enabled();
        c.apply(at(2), Some(&malformed)).unwrap();
        let refused = (2, CommandId([3; 16]), Admitted::Refused("malformed"));
        assert_eq!(c.take_outcomes(), [refused]);
        assert_eq!(c.advance(u64::MAX, |_| false, |_| vec![]).len(), 0);
    }

    // A cancel at 3 s and its target at 5 s, which expires at 4 s: the
    // cancel removes the target whether one take reaches both or two do,
    // and also after a take that reached them was not recorded.
    #[test]
    fn a_cancel_has_one_outcome_however_the_takes_fall() {
        let (mut target, stamp) = command(1, None, 5 * S);
        target.expires = Some(4 * S);
        let (mut cancel, at_3) = command(2, None, 3 * S);
        (cancel.name, cancel.digest, cancel.args) = (CANCEL.into(), [0; 32], vec![1; 16]);
        let entry = body(Body::Commands(vec![(target, stamp), (cancel, at_3)]));
        for (dropped, takes) in [
            (None, &[3 * S, 6 * S][..]),
            (None, &[6 * S]),
            (Some(3 * S), &[6 * S]),
            (Some(6 * S), &[6 * S]),
        ] {
            let mut c = enabled();
            c.apply(at(2), Some(&entry)).unwrap();
            c.take_outcomes();
            if let Some(through) = dropped {
                c.take(through, |_| false);
            }
            for &through in takes {
                assert!(c.advance(through, |_| false, |_| vec![]).is_empty());
            }
            let cancelled = (2, CommandId([1; 16]), Admitted::Refused("cancelled"));
            assert_eq!(c.take_outcomes(), [cancelled], "{dropped:?} {takes:?}");
            assert_eq!(c.take_settled(), [(CommandId([2; 16]), Settled::Applied)]);
        }
    }

    // A held command awaits the leader's decision, but not where a cancel
    // that is not held takes it out first: the leader waits for that take
    // before it decides. One such cancel of several is enough. A cancel
    // itself always awaits its own decision, which waits for nothing, and
    // is no target: a cancel of it is refused. A state restored from a
    // snapshot answers alike.
    #[test]
    fn a_held_command_awaits_no_decision_once_its_cancel_can_go() {
        let cancel = |id: u8, target: u8, at| {
            let (mut e, stamp) = command(id, None, at);
            (e.name, e.digest, e.args) = (CANCEL.into(), [0; 32], vec![target; 16]);
            body(Body::Commands(vec![(e, stamp)]))
        };
        let mut c = enabled();
        let target = body(Body::Commands(vec![command(1, None, 5 * S)]));
        c.apply(at(2), Some(&target)).unwrap();
        assert!(c.awaits(|i| i == 2), "no cancel");
        c.apply(at(3), Some(&cancel(2, 1, 3 * S))).unwrap();
        c.apply(at(4), Some(&cancel(3, 1, 4 * S))).unwrap();
        c.take_outcomes();
        c.apply(at(5), Some(&cancel(4, 2, 2 * S))).unwrap();
        assert_eq!(
            c.take_outcomes(),
            [(5, CommandId([4; 16]), Admitted::Refused("too_late"))]
        );
        let mut restored = enabled();
        restored.decode(&c.encode()).unwrap();
        for mut c in [c, restored] {
            assert!(!c.awaits(|_| false));
            assert!(!c.awaits(|i| i == 2), "both cancels go");
            assert!(c.awaits(|i| [2, 3].contains(&i)), "a cancel is held");
            assert!(c.awaits(|i| [2, 3, 4].contains(&i)), "all held");
            assert!(c.advance(6 * S, |i| i == 2, |_| vec![]).is_empty());
            assert_eq!(c.pending().count(), 0, "the target is cancelled");
        }
    }

    // A decision restamping a scheduled command that locks moves the
    // lock and the pending record with it, although its own P and E lie
    // past the old apply point: a later command on the key is refused
    // `locked`, and the command can still be cancelled.
    #[test]
    fn a_restamp_moves_the_lock_through_the_decide_entry() {
        let lock = crate::entry::Decl {
            keys: vec!["/k".into()],
            lock: true,
            ..Default::default()
        };
        let mut c = known_under(Decls::from([("cut".into(), lock)]));
        let enable = body(Body::EnableCommands(vec![("cut".into(), [1; 32])]));
        c.apply(at(1), Some(&enable)).unwrap();
        let (mut held, stamp) = command(1, None, 5 * S);
        held.requested = When::Absolute(5 * S);
        c.apply(at(2), Some(&body(Body::Commands(vec![(held, stamp)]))))
            .unwrap();
        assert!(c.admission().holds_lock(&(5 * S, 2, 0)));
        let restamp = Verdict::Restamp {
            apply_ns: 9 * S,
            count: 1,
        };
        let decide = Entry {
            e_ns: 6 * S,
            floor_ns: 6 * S,
            body: Body::Decide {
                index: 2,
                verdicts: vec![restamp],
            },
        };
        c.apply(at(3), Some(&decide.encode().unwrap())).unwrap();
        let moved = (9 * S, 3, 0);
        assert!(c.admission().holds_lock(&moved));
        assert_eq!(c.admission().pending_slot(CommandId([1; 16])), Some(moved));
        let (mut late, stamp) = command(2, None, 8 * S);
        late.requested = When::Absolute(8 * S);
        let entry = Entry {
            e_ns: 6 * S,
            floor_ns: 6 * S,
            body: Body::Commands(vec![(late, stamp)]),
        };
        c.apply(at(4), Some(&entry.encode().unwrap())).unwrap();
        let locked = Admitted::Locked {
            by: CommandId([1; 16]),
            at: 9 * S,
        };
        let outcomes = c.take_outcomes();
        assert_eq!(outcomes.last(), Some(&(4, CommandId([2; 16]), locked)));
    }

    // A cancel takes its target out of admission only once E passes the
    // cancel's own slot. Until then the target keeps its lock, and a
    // dropped cancel leaves it cancellable.
    #[test]
    fn a_cancelled_target_keeps_its_lock_until_the_cancel_applies() {
        let lock = crate::entry::Decl {
            keys: vec!["/k".into()],
            lock: true,
            ..Default::default()
        };
        let scheduled = |id: u8, at: u64| {
            let (mut e, s) = command(id, None, at);
            e.requested = When::Absolute(at);
            (e, s)
        };
        let cancel = |id: u8, at| {
            let (mut e, s) = command(id, None, at);
            e.name = CANCEL.into();
            e.digest = [0; 32];
            e.args = vec![1; 16];
            (e, s)
        };
        let entry = |e_ns: u64, body: Body| {
            let floor_ns = e_ns;
            Entry {
                e_ns,
                floor_ns,
                body,
            }
            .encode()
            .unwrap()
        };
        let commands = |c: Vec<(Envelope, Stamp)>| entry(S, Body::Commands(c));
        let decide = |verdict| {
            let verdicts = vec![verdict];
            entry(S, Body::Decide { index: 3, verdicts })
        };
        let start = || {
            let mut c = known_under(Decls::from([("cut".into(), lock.clone())]));
            let enable = body(Body::EnableCommands(vec![("cut".into(), [1; 32])]));
            c.apply(at(1), Some(&enable)).unwrap();
            c.apply(at(2), Some(&commands(vec![scheduled(1, 5 * S)])))
                .unwrap();
            c.apply(at(3), Some(&commands(vec![cancel(2, 3 * S)])))
                .unwrap();
            c
        };
        let target = (5 * S, 2, 0);
        let by = CommandId([1; 16]);

        // A late cancel some voter applied in time stands: the target held
        // with it is cancelled here too, and nothing diverged.
        let mut c = start();
        c.apply(at(4), Some(&entry(4 * S, Body::Commands(vec![]))))
            .unwrap();
        c.advance(6 * S, |index| index == 3, |_| vec![]);
        c.apply(at(5), Some(&decide(Verdict::Stands))).unwrap();
        assert!(!c.diverged());
        let due = c.advance(8 * S, |_| false, |_| vec![]);
        assert!(due.iter().all(|(s, _)| *s != target), "{due:?}");
        assert!(c.pending.is_empty());
        let c = start();
        assert!(c.admission().holds_lock(&target), "claimed, not taken");

        let mut c = start();
        c.apply(at(4), Some(&decide(Verdict::Void(Void::Late))))
            .unwrap();
        c.apply(at(5), Some(&commands(vec![cancel(4, 4 * S)])))
            .unwrap();
        let last = c.take_outcomes().pop();
        assert_eq!(
            last,
            Some((5, CommandId([4; 16]), Admitted::Cancels(target)))
        );

        let mut c = start();
        c.apply(at(4), Some(&entry(4 * S, Body::Commands(vec![]))))
            .unwrap();
        assert!(!c.admission().holds_lock(&target));
        assert_eq!(c.admission().pending_slot(by), None);
    }

    /// The entry of cancel `id` of command 1, applying at `at`.
    fn cancel_of_one(id: u8, at: u64) -> Vec<u8> {
        let (mut e, s) = command(id, None, at);
        (e.name, e.digest, e.args) = (CANCEL.into(), [0; 32], vec![1; 16]);
        body(Body::Commands(vec![(e, s)]))
    }

    /// The decision that the command of the entry at `index` stands.
    fn stands(index: u64) -> Vec<u8> {
        body(Body::Decide {
            index,
            verdicts: vec![Verdict::Stands],
        })
    }

    // The target of a late cancel applies at 5 s. Let stand, the cancel
    // diverges a replica that applied the target and none that did not: it
    // holds the target still, or another cancel took it out. Dropped, it
    // diverges one that held the target past 5 s, unless another cancel
    // still claims it there, and no other.
    #[test]
    fn a_late_cancel_diverges_only_where_the_target_went_the_other_way() {
        let cancel = cancel_of_one;
        let decided = |verdict, through: u64, late: &[u64], other: bool| {
            let mut c = enabled();
            let target = body(Body::Commands(vec![command(1, None, 5 * S)]));
            c.apply(at(2), Some(&target)).unwrap();
            let cancels = |c: &mut Commands| {
                c.apply(at(3), Some(&cancel(2, 3 * S))).unwrap();
                if other {
                    c.apply(at(4), Some(&cancel(3, 4 * S))).unwrap();
                }
            };
            if late.is_empty() {
                c.advance(through, |_| false, |_| vec![1]);
                cancels(&mut c);
            } else {
                cancels(&mut c);
                c.advance(through, |i| late.contains(&i), |_| vec![1]);
            }
            let decide = Body::Decide {
                index: 3,
                verdicts: vec![verdict],
            };
            c.apply(at(5), Some(&body(decide))).unwrap();
            c.diverged()
        };
        let dropped = Verdict::Void(Void::TooLate);
        // (reduced through, unresolved, two cancels), and whether each
        // verdict diverges it. None unresolved: the target applied first.
        for (through, late, other, stands, drops) in [
            (6 * S, &[][..], false, true, false),
            (6 * S, &[3], false, false, true),
            (4 * S, &[3], false, false, false),
            (6 * S, &[3], true, false, false),
            (6 * S, &[3, 4], true, false, false),
        ] {
            let case = (through, late, other);
            assert_eq!(
                decided(Verdict::Stands, through, late, other),
                stands,
                "{case:?}"
            );
            assert_eq!(decided(dropped, through, late, other), drops, "{case:?}");
        }
    }

    // Let stand, a target held back past its apply point diverges a
    // replica, unless a pending cancel takes it out.
    #[test]
    fn a_held_target_that_stands_diverges_only_without_its_cancel() {
        for cancelled in [false, true] {
            let mut c = enabled();
            let target = body(Body::Commands(vec![command(1, None, 5 * S)]));
            c.apply(at(2), Some(&target)).unwrap();
            if cancelled {
                c.apply(at(3), Some(&cancel_of_one(2, 4 * S))).unwrap();
            }
            c.advance(6 * S, |_| true, |_| vec![1]);
            c.apply(at(4), Some(&stands(2))).unwrap();
            assert_eq!(c.diverged(), !cancelled);
        }
    }

    // Two cancels of one target, the first late and the second in time.
    // The first stands and diverges no replica: not while the reducer still
    // holds the take in which the second took the target out, nor after one
    // or two snapshot installs since.
    #[test]
    fn a_cancel_stands_once_another_took_its_target_out() {
        let start = || {
            let mut c = enabled();
            let target = body(Body::Commands(vec![command(1, None, 5 * S)]));
            c.apply(at(2), Some(&target)).unwrap();
            c.apply(at(3), Some(&cancel_of_one(2, 3 * S))).unwrap();
            c.apply(at(4), Some(&cancel_of_one(3, 4 * S))).unwrap();
            c
        };
        let mut taking = start();
        taking.take(6 * S, |i| i == 3);
        taking.apply(at(5), Some(&stands(3))).unwrap();
        assert!(!taking.diverged(), "in the take");

        let mut c = start();
        c.advance(6 * S, |i| i == 3, |_| vec![1]);
        for installs in 1..3 {
            let mut joined = enabled();
            joined.install(&c.encode(), None).unwrap();
            c = joined;
            let mut decided = enabled();
            decided.install(&c.encode(), None).unwrap();
            decided.apply(at(5), Some(&stands(3))).unwrap();
            assert!(!decided.diverged(), "after {installs} installs");
        }
    }

    // The target applied before its cancel committed. Let stand, the cancel
    // diverges the replica that installs a snapshot taken in between too.
    #[test]
    fn a_cancel_that_stands_diverges_an_install_of_its_applied_target() {
        let mut donor = enabled();
        let target = body(Body::Commands(vec![command(1, None, 5 * S)]));
        donor.apply(at(2), Some(&target)).unwrap();
        donor.advance(6 * S, |_| false, |_| vec![1]);
        donor.apply(at(3), Some(&cancel_of_one(2, 3 * S))).unwrap();
        let mut joined = enabled();
        joined.install(&donor.encode(), None).unwrap();
        for c in [&mut donor, &mut joined] {
            c.apply(at(4), Some(&stands(3))).unwrap();
            assert!(c.diverged());
        }
    }

    // The joiner's cancel came in time and the donor's late. The joiner takes
    // the donor's state, which applied the target, so its own record of the
    // target as cancelled holds no longer.
    #[test]
    fn a_cancel_that_stands_diverges_an_engine_that_had_cancelled_the_target_itself() {
        let target = body(Body::Commands(vec![command(1, None, 5 * S)]));
        let cancel = cancel_of_one(2, 3 * S);
        let (mut donor, mut joined) = (enabled(), enabled());
        for c in [&mut donor, &mut joined] {
            c.apply(at(2), Some(&target)).unwrap();
        }
        donor.advance(6 * S, |_| false, |_| vec![1]);
        for c in [&mut donor, &mut joined] {
            c.apply(at(3), Some(&cancel)).unwrap();
        }
        joined.advance(6 * S, |_| false, |_| vec![]);
        joined.install(&donor.encode(), Some(at(3))).unwrap();
        for c in [&mut donor, &mut joined] {
            c.apply(at(4), Some(&stands(3))).unwrap();
            assert!(c.diverged());
        }
        let bytes: u64 = joined.records.values().map(CommandRecord::bytes).sum();
        assert_eq!(joined.record_bytes, bytes);
    }

    // A snapshot holds a command its replica held back past its apply point.
    // One that installs it holds the command back until the decision too: let
    // stand, it diverges both, and dropped, neither.
    #[test]
    fn an_installed_snapshot_holds_back_what_its_replica_held_back() {
        for (verdict, diverges) in [(Verdict::Stands, true), (Verdict::Void(Void::Late), false)] {
            let mut donor = enabled();
            let late = body(Body::Commands(vec![command(1, None, 2 * S)]));
            donor.apply(at(2), Some(&late)).unwrap();
            donor.advance(3 * S, |i| i == 2, |_| vec![1]);
            let mut joined = enabled();
            joined.install(&donor.encode(), None).unwrap();
            assert_eq!(joined.observed().held_back, [(2, 2 * S)].into());
            let due = joined.advance(4 * S, |_| false, |_| vec![1]);
            assert!(due.is_empty(), "{due:?}");
            let decide = body(Body::Decide {
                index: 2,
                verdicts: vec![verdict],
            });
            for c in [&mut donor, &mut joined] {
                c.apply(at(3), Some(&decide)).unwrap();
                assert_eq!(c.diverged(), diverges);
                c.advance(5 * S, |_| false, |_| vec![1]);
                assert!(c.pending.is_empty() && c.observed().held_back.is_empty());
            }
        }
    }

    // A take whose hold is older than an install, the first or a second,
    // holds back of the snapshot's entries the one its replica held back,
    // and of those after it all the hold names.
    #[test]
    fn a_hold_older_than_an_install_gives_way_to_the_snapshots() {
        let one = |id, a| body(Body::Commands(vec![command(id, None, a)]));
        let mut donor = enabled();
        let mut c = enabled();
        donor.apply(at(2), Some(&one(1, 2 * S))).unwrap();
        donor.advance(3 * S, |i| i == 2, |_| vec![1]);
        for last in [3, 5] {
            let a = last * S + S;
            donor.apply(at(last), Some(&one(last as u8, a))).unwrap();
            c.install(&donor.encode(), Some(at(last))).unwrap();
            for c in [&mut donor, &mut c] {
                let after = one(last as u8 + 1, a);
                c.apply(at(last + 1), Some(&after)).unwrap();
            }
            let due = c.advance(a, |i| i >= 2, |_| vec![1]);
            assert_eq!(due.iter().map(|(s, _)| s.1).collect::<Vec<_>>(), [last]);
            assert_eq!(c.observed().held_back, [(2, 2 * S), (last + 1, a)].into());
            donor.advance(a, |i| i == 2, |_| vec![1]);
        }
    }

    // A command commits after its apply point, and the snapshot is taken
    // before the next take.
    #[test]
    fn a_snapshot_names_a_command_committed_past_its_apply_point() {
        let mut donor = enabled();
        donor.advance(3 * S, |_| false, |_| vec![1]);
        let late = body(Body::Commands(vec![command(1, None, 2 * S)]));
        donor.apply(at(2), Some(&late)).unwrap();
        let mut joined = enabled();
        joined.install(&donor.encode(), None).unwrap();
        assert!(joined.advance(4 * S, |_| false, |_| vec![1]).is_empty());
        joined.apply(at(3), Some(&stands(2))).unwrap();
        assert!(joined.diverged());
    }

    // The decision that restamps a late command commits past the new apply
    // point, and the snapshot is taken before the next take. Whoever
    // installs it, or a snapshot of its own, goes the donor's way.
    #[test]
    fn a_snapshot_names_a_command_restamped_past_its_new_apply_point() {
        let decide = |index, verdict| {
            let verdicts = vec![verdict];
            body(Body::Decide { index, verdicts })
        };
        for (verdict, diverges) in [(Verdict::Stands, true), (Verdict::Void(Void::Late), false)] {
            let mut donor = enabled();
            let late = body(Body::Commands(vec![command(1, None, 2 * S)]));
            donor.apply(at(2), Some(&late)).unwrap();
            donor.advance(5 * S, |i| i == 2, |_| vec![1]);
            let restamp = Verdict::Restamp {
                apply_ns: 4 * S,
                count: 1,
            };
            donor.apply(at(3), Some(&decide(2, restamp))).unwrap();
            let mut joined = enabled();
            joined.install(&donor.encode(), None).unwrap();
            assert!(joined.advance(6 * S, |_| false, |_| vec![1]).is_empty());
            let mut second = enabled();
            second.install(&joined.encode(), None).unwrap();
            assert!(second.advance(7 * S, |_| false, |_| vec![1]).is_empty());
            for c in [&mut donor, &mut joined, &mut second] {
                c.apply(at(4), Some(&decide(3, verdict))).unwrap();
                assert_eq!(c.diverged(), diverges);
            }
        }
    }

    // A late cancel that stands is no longer held back, also while the
    // contact core still names it unresolved: a snapshot taken then would
    // have its receiver wait for a decision that lies below it.
    #[test]
    fn a_decided_entry_is_held_back_no_longer() {
        let mut c = enabled();
        let target = body(Body::Commands(vec![command(1, None, 5 * S)]));
        c.apply(at(2), Some(&target)).unwrap();
        c.apply(at(3), Some(&cancel_of_one(2, 3 * S))).unwrap();
        c.advance(4 * S, |i| i == 3, |_| vec![1]);
        c.apply(at(4), Some(&stands(3))).unwrap();
        assert!(c.observed().held_back.is_empty());
        c.advance(6 * S, |i| i == 3, |_| vec![1]);
        assert!(c.pending.is_empty() && c.observed().held_back.is_empty());
        assert!(c.stands.is_empty());
    }

    // What the reducer made of each command is settled in order; a
    // failure is an outcome, and a fault leaves the commands from it on
    // unsettled.
    #[test]
    fn each_reduced_command_is_settled_applied_or_unchanged() {
        let mut c = enabled();
        let cs = (1..=4).map(|i| command(i, None, 2 * S)).collect();
        c.apply(at(2), Some(&body(Body::Commands(cs)))).unwrap();
        c.take_outcomes();
        c.advance(
            u64::MAX,
            |_| false,
            |_| Reduced {
                state: Some(vec![1]),
                fault: Some(3),
                failed: vec![(2, "refused")],
                unchanged: vec![1],
            },
        );
        let id = |n| CommandId([n; 16]);
        assert_eq!(
            c.take_settled(),
            [(id(1), Settled::Applied), (id(2), Settled::Unchanged)]
        );
        assert_eq!(
            c.take_outcomes(),
            [(2, id(3), Admitted::Refused("refused"))]
        );
    }

    // The state changes at the apply point of the last command that
    // changed it: a command `reduce` counts unchanged keeps the boundary,
    // and a snapshot carries it.
    #[test]
    fn the_state_changes_at_the_apply_point_of_its_last_changing_command() {
        let mut c = enabled();
        c.keep_changes();
        let cs = vec![
            command(1, None, S),
            command(2, None, 2 * S),
            command(3, None, 3 * S),
        ];
        c.apply(at(2), Some(&body(Body::Commands(cs)))).unwrap();
        let step = |c: &mut Commands, t: u64, state: &[u8], unchanged: Vec<usize>| {
            let state = Some(state.to_vec());
            c.advance(
                t,
                |_| false,
                |_| Reduced {
                    state,
                    fault: None,
                    failed: Vec::new(),
                    unchanged,
                },
            );
        };
        step(&mut c, S, &[1], Vec::new());
        step(&mut c, 2 * S, &[1], vec![0]);
        assert_eq!(c.changed(), S);
        step(&mut c, 3 * S, &[1, 3], Vec::new());
        let change = |at, state: &[u8], n| Change {
            at,
            state: state.to_vec(),
            live: BTreeMap::new(),
            ports: BTreeMap::new(),
            applied: vec![CommandId([n; 16])],
        };
        assert_eq!(
            c.take_changes(),
            [change(S, &[1], 1), change(3 * S, &[1, 3], 3)]
        );
        let mut restored = known();
        restored.decode(&c.encode()).unwrap();
        assert_eq!(
            (restored.changed(), restored.take_changes()),
            (3 * S, Vec::new())
        );
    }

    // A replica keeps no change until asked to: ten thousand liveness
    // changes leave none. Once asked, each is kept at its apply point
    // with each input's liveness there.
    #[test]
    fn a_change_is_kept_only_once_asked_for() {
        let observe = |c: &mut Commands| {
            for i in 1..=10_000u64 {
                let entry = body(Body::InputLiveness {
                    input: 0,
                    live: i % 2 == 0,
                    apply_ns: i * S,
                });
                c.apply(at(i + 1), Some(&entry)).unwrap();
            }
            c.advance(10_001 * S, |_| false, |_| Reduced::default());
        };
        let mut c = enabled();
        observe(&mut c);
        assert_eq!(c.take_changes(), Vec::new());
        let mut kept = enabled();
        kept.keep_changes();
        observe(&mut kept);
        let changes = kept.take_changes();
        assert_eq!(changes.len(), 10_000);
        let first = (changes[0].at, &changes[0].live);
        assert_eq!(first, (S, &BTreeMap::from([(0, false)])));
        assert_eq!(changes[1].live, BTreeMap::from([(0, true)]));
    }

    // A restamp held back here moves the command and settles it at its
    // new apply point.
    #[test]
    fn a_restamped_command_is_settled_at_its_new_apply_point() {
        let mut c = enabled();
        let one = body(Body::Commands(vec![command(1, None, S)]));
        c.apply(at(2), Some(&one)).unwrap();
        c.advance(2 * S, |index| index == 2, |_| vec![]);
        let decide = body(Body::Decide {
            index: 2,
            verdicts: vec![Verdict::Restamp {
                apply_ns: 3 * S,
                count: 1,
            }],
        });
        c.apply(at(3), Some(&decide)).unwrap();
        assert_eq!(
            c.take_settled(),
            [(CommandId([1; 16]), Settled::Restamped(3 * S))]
        );
    }

    // Every replica records what became of each command admission took,
    // from its own log and timeline, whether or not anything takes the
    // outcomes: a restamp moves the record and grows its lateness, and
    // the reducer settles it.
    #[test]
    fn a_command_is_recorded_without_a_taker_of_outcomes() {
        let mut c = enabled();
        c.keep_outcomes(false);
        let one = body(Body::Commands(vec![command(1, Some("k"), S)]));
        c.apply(at(2), Some(&one)).unwrap();
        let id = CommandId([1; 16]);
        let r = c.record_of(id).unwrap().clone();
        assert_eq!((r.index, r.apply_at, r.fate), (2, S, None));
        assert_eq!(r.key.as_deref(), Some("k"));
        c.advance(2 * S, |index| index == 2, |_| vec![]);
        let decide = body(Body::Decide {
            index: 2,
            verdicts: vec![Verdict::Restamp {
                apply_ns: 3 * S,
                count: 1,
            }],
        });
        c.apply(at(3), Some(&decide)).unwrap();
        let moved = c.record_of(id).unwrap();
        assert_eq!((moved.apply_at, moved.restamps), (3 * S, 1));
        assert_eq!(moved.late_by, r.late_by + 2 * S);
        c.advance(u64::MAX, |_| false, |_| vec![]);
        assert_eq!(c.record_of(id).unwrap().fate, Some(Fate::Applied));
        assert!(c.take_outcomes().is_empty());
        assert!(c.take_settled().is_empty());
    }

    // A loaded state says which commands wait. Each has a record there,
    // keyless or not, on an empty replica as on one that already kept
    // records: moved to where the state holds it, waiting again where this
    // replica had applied it. A keyless command that ended in between
    // leaves no record that says it waits, and one whose end was seen keeps
    // its record.
    #[test]
    fn a_loaded_state_has_a_record_of_each_pending_command() {
        let id = |i: u8| CommandId([i; 16]);
        let mut live = enabled();
        let commands = vec![
            command(1, None, S),
            command(2, None, 2 * S),
            command(4, Some("k"), 9 * S),
            command(5, None, 9 * S),
        ];
        let mut donor = enabled();
        let late = body(Body::Commands(vec![command(3, None, 4 * S)]));
        for c in [&mut live, &mut donor] {
            let entry = body(Body::Commands(commands.clone()));
            c.apply(at(2), Some(&entry)).unwrap();
            c.apply(at(3), Some(&late)).unwrap();
        }
        // The donor saw 1 and 2 end, and 3 moved; the live replica saw 1
        // end and applied 5 early.
        live.advance(S, |_| false, |_| vec![]);
        live.settle((id(5), Settled::Applied));
        donor.advance(5 * S, |index| index == 3, |_| vec![]);
        let decide = body(Body::Decide {
            index: 3,
            verdicts: vec![Verdict::Restamp {
                apply_ns: 7 * S,
                count: 1,
            }],
        });
        donor.apply(at(4), Some(&decide)).unwrap();

        let mut cold = known();
        // An empty replica knows no entry of 3 but the one that moved it.
        for (c, of_three) in [(&mut cold, 4), (&mut live, 3)] {
            c.install(&donor.encode(), Some(at(4))).unwrap();
            let waiting = [(3, of_three, 7 * S, 1), (4, 2, 9 * S, 0), (5, 2, 9 * S, 0)];
            for (i, index, apply_at, restamps) in waiting {
                let r = c.record_of(id(i)).unwrap();
                let said = (r.index, r.apply_at, r.restamps, r.fate);
                assert_eq!(said, (index, apply_at, restamps, None), "{i}");
            }
            assert_eq!(c.record_of(id(2)), None);
            let bytes: u64 = c.records.values().map(CommandRecord::bytes).sum();
            assert_eq!(c.record_bytes, bytes);
            let ended = c.records.values().filter(|r| r.fate.is_some()).count();
            assert_eq!(c.record_order.len(), ended);
        }
        assert_eq!(cold.record_of(id(1)), None);
        assert_eq!(live.record_of(id(1)).unwrap().fate, Some(Fate::Applied));
        assert_eq!(live.record_of(id(3)).unwrap().late_by, 3 * S);

        // A cancel of one rebuilt, and of the keyed one, says so in its
        // record.
        for c in [&mut cold, &mut live] {
            for (index, target) in [(5, 3), (6, 4)] {
                let (mut cancel, stamp) = command(10 + target, None, 6 * S);
                (cancel.name, cancel.digest) = (CANCEL.into(), [0; 32]);
                cancel.args = vec![target; 16];
                let cancel = body(Body::Commands(vec![(cancel, stamp)]));
                c.apply(at(index), Some(&cancel)).unwrap();
            }
            c.advance(6 * S, |_| false, |_| vec![]);
            for i in [3, 4] {
                let fate = c.record_of(id(i)).unwrap().fate;
                assert_eq!(fate, Some(Fate::Refused("cancelled".into())), "{i}");
            }
        }
    }

    // Voids by reason, restamps and how late a command applied count from
    // the instant on the counting starts at, so a log replayed after a
    // restart counts nothing again.
    #[test]
    fn what_becomes_of_the_commands_counts_from_the_start_on() {
        let page = |since| {
            let r = mfdk_obs::metrics::Registry::new();
            let mut c = enabled();
            c.keep_outcomes(false);
            c.report_to(crate::series::Timeline::register(&r, &[]), since);
            let three = (1..=4).map(|id| command(id, None, S)).collect();
            c.apply(at(2), Some(&body(Body::Commands(three)))).unwrap();
            c.advance(2 * S, |index| index == 2, |_| vec![]);
            let decide = body(Body::Decide {
                index: 2,
                verdicts: vec![
                    Verdict::Restamp {
                        apply_ns: 3 * S,
                        count: 1,
                    },
                    Verdict::Void(Void::Late),
                    Verdict::Void(Void::Superseded),
                    Verdict::Stands,
                ],
            });
            c.apply(at(3), Some(&decide)).unwrap();
            c.advance(u64::MAX, |_| false, |_| vec![]);
            r.render()
        };
        let counted = |page: &str| {
            let of = |name: &str| -> f64 {
                let line = page.lines().find_map(|l| l.strip_prefix(name));
                line.unwrap_or_else(|| panic!("no {name}")).parse().unwrap()
            };
            [
                of("mfdk_command_voided_total{reason=\"command_late\"} "),
                of("mfdk_command_voided_total{reason=\"superseded\"} "),
                of("mfdk_command_voided_total{reason=\"reduce_fault\"} "),
                of("mfdk_command_restamps_total "),
                of("mfdk_command_late_seconds_count "),
                of("mfdk_command_late_seconds_sum "),
            ]
        };
        assert_eq!(counted(&page(S)), [1.0, 1.0, 0.0, 1.0, 1.0, 2.0]);
        // The restamped one applies at 3 S, after a start in between.
        assert_eq!(counted(&page(S + 1)), [0.0, 0.0, 0.0, 0.0, 1.0, 2.0]);
        assert_eq!(counted(&page(3 * S + 1)), [0.0; 6]);
    }

    // Taking over a copy computed again from the snapshot and the log keeps
    // the record of a command that ended below the snapshot, lists one that
    // waits again as not ended, keeps the last install, and counts no
    // command it applies again a second time. IS-12 records come from the
    // log alone.
    #[test]
    fn a_timeline_taken_over_keeps_its_records_and_counts_nothing_again() {
        let r = mfdk_obs::metrics::Registry::new();
        let mut c = known();
        c.install(&enabled().encode(), Some(at(1))).unwrap();
        c.report_to(crate::series::Timeline::register(&r, &[]), S);
        let one = |id, at| {
            let (envelope, stamp) = command(id, None, at);
            let late = Stamp {
                late_by: 5,
                ..stamp
            };
            body(Body::Commands(vec![(envelope, late)]))
        };
        let (mut is12, stamp) = command(9, None, S);
        is12.name = IS12.into();
        c.remember(1, &is12, &stamp);
        c.settle((is12.id, Settled::Applied));
        c.apply(at(2), Some(&one(1, S))).unwrap();
        c.advance(S, |_| false, |_| vec![]);
        let snapshot = c.encode();
        c.apply(at(3), Some(&one(2, 2 * S))).unwrap();
        c.advance(2 * S, |_| false, |_| vec![]);
        let mut copy = c.emptied();
        copy.decode(&snapshot).unwrap();
        copy.apply(at(3), Some(&one(2, 2 * S))).unwrap();
        c.retake(copy);
        let fate = |c: &Commands, id| c.record_of(CommandId([id; 16])).map(|r| r.fate);
        assert_eq!(fate(&c, 1), Some(Some(Fate::Applied)));
        assert_eq!(fate(&c, 2), Some(None));
        assert_eq!(fate(&c, 9), None);
        assert_eq!((c.record_order.len(), c.installed), (1, 1));
        c.advance(2 * S, |_| false, |_| vec![]);
        assert_eq!(fate(&c, 2), Some(Some(Fate::Applied)));
        let page = r.render();
        assert!(
            page.contains("mfdk_command_late_seconds_count 2\n"),
            "{page}"
        );
    }

    // `reduce` faults on command 1, command 2 lets processing retry, and
    // command 1 stands. Computed again from the log, which holds that
    // verdict already, this state faults on command 1 again: it diverges
    // once more, and the state of another replica ends that.
    #[test]
    fn a_second_fault_on_a_command_that_stands_diverges_again() {
        let mut c = enabled();
        let snapshot = c.encode();
        let two = body(Body::Commands(vec![
            command(1, None, S),
            command(2, None, 2 * S),
        ]));
        let slot = (S, 2, 0);
        let faults = |c: &mut Commands| {
            let fault = Reduced {
                fault: Some(0),
                ..Reduced::default()
            };
            c.advance(S, |_| false, |_| fault);
            c.advance(2 * S, |_| false, ids);
            assert_eq!(c.fault().unwrap().commands, Some((slot, slot)));
        };
        c.apply(at(2), Some(&two)).unwrap();
        faults(&mut c);
        c.faulted_again();
        assert!(!c.diverged(), "no verdict yet");
        fault_verdict(&mut c, 3, slot, None);
        c.processed(2 * S);
        assert_eq!((c.diverged(), c.fault()), (true, None));

        let mut copy = c.emptied();
        copy.decode(&snapshot).unwrap();
        copy.apply(at(2), Some(&two)).unwrap();
        fault_verdict(&mut copy, 3, slot, None);
        c.retake(copy);
        c.faulted_again();
        assert!(!c.diverged(), "computed again, no fault yet");
        faults(&mut c);
        assert!(!c.diverged());
        c.faulted_again();
        assert!(c.diverged());

        let mut donor = enabled();
        donor.apply(at(2), Some(&two)).unwrap();
        donor.advance(2 * S, |_| false, ids);
        c.install(&donor.encode(), Some(at(3))).unwrap();
        c.faulted_again();
        assert_eq!((c.diverged(), c.fault()), (false, None));
        assert!(c.stood.is_empty());
    }

    // A log replayed after a restart holds the verdict that command 1 stands
    // before `reduce` faults on it here. No verdict follows and the state lacks
    // the command, so no later one ends the halt, no snapshot hands the state on
    // as a sound one, and only the state of another replica ends it. A replica
    // that applies the command goes on.
    #[test]
    fn a_fault_on_a_command_that_already_stands_halts_past_later_commands() {
        let two = body(Body::Commands(vec![
            command(1, None, S),
            command(2, None, 2 * S),
        ]));
        for faults in [true, false] {
            let mut c = enabled();
            c.apply(at(2), Some(&two)).unwrap();
            fault_verdict(&mut c, 3, (S, 2, 0), None);
            assert!(!c.sound(), "a snapshot would not say that it stands");
            let mut forced = c.emptied();
            forced.decode(&c.encode()).unwrap();
            assert!(forced.diverged(), "nor would one the store bound forces");
            c.advance(
                S,
                |_| false,
                |due| Reduced {
                    state: (!faults).then(|| ids(due)),
                    fault: faults.then_some(0),
                    ..Reduced::default()
                },
            );
            assert_eq!(ids(&c.advance(2 * S, |_| false, ids)), [2]);
            let kept = if faults { 0 } else { 2 };
            assert_eq!(c.kept.len(), kept, "no processed tick would drop one");
            if faults {
                c.halt(Stage::Process, 2 * S, None);
            }
            assert_eq!(c.halts(2 * S), faults);
            assert_eq!(c.halt_intervals()[0], faults.then_some((S, u64::MAX)));
            assert_eq!(c.sound(), !faults);
            c.faulted_again();
            assert!(!c.diverged(), "it leaves for no second resync");
            let mut copy = c.emptied();
            copy.decode(&c.encode()).unwrap();
            assert_eq!(copy.diverged(), faults);

            let mut donor = enabled();
            donor.apply(at(2), Some(&two)).unwrap();
            donor.advance(2 * S, |_| false, ids);
            c.install(&donor.encode(), Some(at(3))).unwrap();
            assert!(c.sound() && !c.halts(2 * S));
        }
    }

    // The verdict that command 1 stands applies while `reduce` runs on it here,
    // before the fault is recorded: it gets no other verdict either.
    #[test]
    fn a_verdict_applied_while_reduce_runs_counts_for_the_fault_recorded_after() {
        let two = body(Body::Commands(vec![
            command(1, None, S),
            command(2, None, 2 * S),
        ]));
        for faults in [true, false] {
            let mut c = enabled();
            c.apply(at(2), Some(&two)).unwrap();
            let due = c.take(S, |_| false);
            assert_eq!(ids(&due), [1]);
            fault_verdict(&mut c, 3, (S, 2, 0), None);
            assert!(!c.sound() && !c.diverged());
            c.record(Reduced {
                state: (!faults).then(|| ids(&due)),
                fault: faults.then_some(0),
                ..Reduced::default()
            });
            assert_eq!(ids(&c.advance(2 * S, |_| false, ids)), [2]);
            assert_eq!((c.halts(2 * S), c.sound()), (faults, !faults));
        }
    }

    // Command 1 faults on every replica, and `reduce` faults here on command 2
    // too, which already stood. The Void of command 1 ends the halt, and
    // command 2 is taken only after command 3: the state has an order of its
    // own, so it counts as diverged.
    #[test]
    fn a_void_diverges_a_state_that_lacks_a_command_that_stands() {
        let mut c = enabled();
        let three = body(Body::Commands(vec![
            command(1, None, S),
            command(2, None, 2 * S),
            command(3, None, 3 * S),
        ]));
        c.apply(at(2), Some(&three)).unwrap();
        fault_verdict(&mut c, 3, (2 * S, 2, 1), None);
        for t in [S, 2 * S] {
            c.advance(
                t,
                |_| false,
                |_| Reduced {
                    fault: Some(0),
                    ..Reduced::default()
                },
            );
        }
        assert_eq!(ids(&c.advance(3 * S, |_| false, ids)), [3]);
        assert!(c.halts(3 * S) && !c.diverged());
        fault_verdict(&mut c, 4, (S, 2, 0), Some((Stage::Reduce, 4 * S)));
        assert_eq!(ids(&c.advance(5 * S, |_| false, ids)), [2]);
        assert!(c.diverged());
    }

    // What the leader found of a unit counts once, for its output, and not
    // again from a replayed log.
    #[test]
    fn a_units_verdict_counts_for_its_output() {
        let counted = |since, (diverged, agreed, majority): (&[u64], &[u64], bool)| {
            let r = mfdk_obs::metrics::Registry::new();
            let mut c = enabled();
            c.report_to(crate::series::Timeline::register(&r, &["a", "b"]), since);
            let verdict = body(Body::UnitVerdict {
                output: 1,
                unit: 9,
                diverged: diverged.to_vec(),
                agreed: agreed.to_vec(),
                majority,
            });
            c.apply(at(2), Some(&verdict)).unwrap();
            let page = r.render();
            let lines = page
                .lines()
                .filter(|l| l.starts_with("mfdk_replica_verdicts_total{"));
            let counts = lines.filter(|l| !l.ends_with(" 0")).map(str::to_owned);
            counts.collect::<Vec<_>>()
        };
        for (found, verdict) in [
            ((&[][..], &[1, 2, 3][..], true), "agree"),
            ((&[], &[1, 2], false), "agree"),
            ((&[3], &[1, 2], true), "diverged"),
            ((&[2], &[1], true), "baseline"),
            ((&[2, 3], &[1], false), "minority"),
            ((&[3], &[1, 2], false), "minority"),
        ] {
            let one =
                format!("mfdk_replica_verdicts_total{{output=\"b\",verdict=\"{verdict}\"}} 1");
            assert_eq!(counted(S, found), [one], "{found:?}");
            assert_eq!(counted(100 * S, found), [""; 0], "replayed");
        }
    }

    // The reducer gets to a replayed command after later entries raised
    // the floor past the start: it applied before it all the same.
    #[test]
    fn a_replayed_late_command_counts_nothing_again() {
        for (since, count) in [(S, 1), (S + 1, 0)] {
            let r = mfdk_obs::metrics::Registry::new();
            let mut c = enabled();
            c.report_to(crate::series::Timeline::register(&r, &[]), since);
            let (envelope, stamp) = command(1, None, S);
            let late = Stamp {
                late_by: 5,
                ..stamp
            };
            let entry = body(Body::Commands(vec![(envelope, late)]));
            c.apply(at(2), Some(&entry)).unwrap();
            let later = Entry {
                e_ns: 2 * S,
                floor_ns: 2 * S,
                body: Body::Commands(vec![]),
            };
            c.apply(at(3), Some(&later.encode().unwrap())).unwrap();
            c.advance(u64::MAX, |_| false, |_| vec![]);
            let line = format!("mfdk_command_late_seconds_count {count}\n");
            assert!(r.render().contains(&line), "since {since}");
        }
    }

    // A command 20 minutes ahead is listed and found by its id until its
    // apply point, keyless or not, also once a retention passed since its
    // admission and a full history went by. Then it applies, or a cancel
    // took it out, and its record goes a retention later.
    #[test]
    fn a_command_far_ahead_keeps_its_record_until_it_ends() {
        let id = |i: u8| CommandId([i; 16]);
        let far = 1200 * S;
        let mut c = enabled();
        let commands = vec![
            command(1, None, far),
            command(2, Some("k2"), far),
            command(3, None, far),
            command(4, Some("k4"), far),
        ];
        c.apply(at(2), Some(&body(Body::Commands(commands))))
            .unwrap();
        let mut index = 3..;
        let mut write = |c: &mut Commands, now: u64, commands| {
            let entry = Entry {
                e_ns: now,
                floor_ns: now,
                body: Body::Commands(commands),
            };
            let log_id = at(index.next().unwrap());
            c.apply(log_id, Some(&entry.encode().unwrap())).unwrap();
            c.advance(now, |_| false, |_| vec![]);
        };
        let kept = |c: &Commands| [1, 2, 3, 4].map(|i| c.record_of(id(i)).map(|r| r.fate));
        // 16 minutes on, past more history than the bounds hold.
        let now = S + RETENTION + 60 * S;
        for i in 0..1000u64 {
            for key in [None, Some(format!("{i:0900}"))] {
                let (mut e, s) = command(9, key.as_deref(), now + i);
                e.id = CommandId((u128::from(i) << 1 | u128::from(key.is_some())).to_be_bytes());
                e.name = "cut".into();
                write(&mut c, now + i, vec![(e, s)]);
            }
        }
        assert_eq!(kept(&c), [const { Some(None) }; 4]);
        let pending: Vec<_> = c.pending().map(|(_, e)| e.id).collect();
        assert_eq!(pending, [1, 2, 3, 4].map(id));

        let cancels = [3, 4].map(|target| {
            let (mut e, s) = command(10 + target, None, now + S);
            (e.name, e.digest, e.args) = (CANCEL.into(), [0; 32], vec![target; 16]);
            (e, s)
        });
        write(&mut c, now + S, cancels.into());
        write(&mut c, now + 2 * S, vec![]);
        let cancelled = Some(Some(Fate::Refused("cancelled".into())));
        let [_, _, three, four] = kept(&c);
        assert_eq!([three, four], [cancelled.clone(), cancelled]);

        write(&mut c, far + S, vec![]);
        let applied = Some(Some(Fate::Applied));
        assert_eq!(kept(&c)[..2], [applied.clone(), applied.clone()]);
        // The cancelled ones go a retention after their cancel, the
        // applied ones after their apply point.
        write(&mut c, now + 3 * S + RETENTION, vec![command(5, None, far)]);
        assert_eq!(kept(&c), [applied.clone(), applied, None, None]);
        write(&mut c, far + 2 * S + RETENTION, vec![command(6, None, far)]);
        assert_eq!(kept(&c), [None, None, None, None]);
    }

    // Records go as idempotency keys do, once the floor is a retention
    // past the one their command ended at.
    #[test]
    fn a_record_is_kept_for_the_retention() {
        let mut c = enabled();
        let one = body(Body::Commands(vec![command(1, None, 2 * S)]));
        c.apply(at(2), Some(&one)).unwrap();
        c.advance(2 * S, |_| false, |_| vec![]);
        let floor_ns = S + RETENTION + 1;
        let later = Entry {
            e_ns: S,
            floor_ns,
            body: Body::Commands(vec![command(2, None, floor_ns + S)]),
        };
        c.apply(at(3), Some(&later.encode().unwrap())).unwrap();
        assert!(c.record_of(CommandId([1; 16])).is_none());
        assert!(c.record_of(CommandId([2; 16])).is_some());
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

    // The lane builds where a followed input's first flow applies. A later
    // flow, also one stamped before it, does not move the build, and a
    // replica restored from a snapshot pruned past the change builds where
    // its peers did, on the flow they built on.
    #[test]
    fn a_snapshot_carries_the_build_past_a_changed_followed_flow() {
        use crate::observe::{Built, Flow};

        let flow = |digest, definition: &str, apply_ns| {
            body(Body::InputFlow {
                input: 0,
                digest,
                definition: Some(definition.to_string()),
                apply_ns,
            })
        };
        let built = Built {
            at: 9 * S,
            flows: vec![Flow {
                digest: 1,
                definition: Some("1080p".to_string()),
            }],
        };
        let mut c = enabled();
        c.follow(vec![0]);
        c.apply(at(2), Some(&flow(1, "1080p", 9 * S))).unwrap();
        assert_eq!(c.observed().built, Some(built.clone()));
        c.apply(at(3), Some(&flow(2, "720p", 10 * S))).unwrap();
        c.apply(at(4), Some(&flow(3, "576p", 8 * S))).unwrap();
        c.advance(11 * S, |_| false, |_| vec![]);
        let mut restored = known();
        restored.follow(vec![0]);
        restored.decode(&c.encode()).unwrap();
        assert_eq!(
            restored.observed().flow[&0].len(),
            1,
            "pruned past the change"
        );
        assert_eq!(restored.observed().built, Some(built));
    }

    // A decision on the late flow the build is on moves the build: a
    // restamp to the flow's new apply point, a void to the later flow of
    // its input that superseded it. A decision on a flow the build is not
    // on leaves it, and none of them diverges the replica.
    #[test]
    fn a_decision_on_the_building_flow_moves_the_build() {
        let flow = |digest, apply_ns| {
            body(Body::InputFlow {
                input: 0,
                digest,
                definition: Some(format!("{digest}")),
                apply_ns,
            })
        };
        let decide = |index, verdict| {
            body(Body::Decide {
                index,
                verdicts: vec![verdict],
            })
        };
        let built = |c: &Commands| {
            let b = c.observed().built.clone().unwrap();
            (b.at, b.flows[0].digest)
        };
        let mut c = enabled();
        c.follow(vec![0]);
        c.apply(at(2), Some(&flow(1, 9 * S))).unwrap();
        let restamp = Verdict::Restamp {
            apply_ns: 12 * S,
            count: 1,
        };
        c.apply(at(3), Some(&decide(2, restamp))).unwrap();
        assert_eq!(built(&c), (12 * S, 1));
        c.apply(at(4), Some(&flow(2, 13 * S))).unwrap();
        assert_eq!(built(&c), (12 * S, 1), "a later flow does not move it");
        // The restamped flow is the decision's from then on.
        let superseded = Verdict::Void(Void::Superseded);
        c.apply(at(5), Some(&decide(3, superseded))).unwrap();
        assert_eq!(built(&c), (13 * S, 2));
        let flows: Vec<_> = (c.observed().flow[&0].iter())
            .map(|(a, f)| (*a, f.digest))
            .collect();
        assert_eq!(flows, [(13 * S, 2)]);
        c.apply(at(6), Some(&flow(3, 14 * S))).unwrap();
        c.apply(at(7), Some(&decide(6, superseded))).unwrap();
        assert_eq!(built(&c), (13 * S, 2));
        assert!(!c.diverged());
    }

    // With two followed inputs the build is on the definitions in force
    // at its apply point. A flow of the other input entered after the
    // building flow and applying with it takes its input's place in the
    // build, one applying later does not, and a restamp of the building
    // flow records the build at the restamp's apply point, on the flows in
    // force there.
    #[test]
    fn the_build_is_on_the_flows_in_force_at_its_apply_point() {
        let flow = |input, digest, apply_ns| {
            body(Body::InputFlow {
                input,
                digest,
                definition: Some(format!("{digest}")),
                apply_ns,
            })
        };
        let built = |c: &Commands| {
            let b = c.observed().built.clone().unwrap();
            (b.at, b.flows.iter().map(|f| f.digest).collect::<Vec<_>>())
        };
        let mut c = enabled();
        c.follow(vec![0, 1]);
        c.apply(at(2), Some(&flow(1, 1, 5 * S))).unwrap();
        c.apply(at(3), Some(&flow(0, 2, 9 * S))).unwrap();
        assert_eq!(built(&c), (9 * S, vec![2, 1]));
        c.apply(at(4), Some(&flow(1, 3, 9 * S))).unwrap();
        assert_eq!(built(&c), (9 * S, vec![2, 3]));
        c.apply(at(5), Some(&flow(1, 4, 13 * S))).unwrap();
        assert_eq!(
            built(&c),
            (9 * S, vec![2, 3]),
            "a later flow does not move it"
        );
        let restamp = Verdict::Restamp {
            apply_ns: 12 * S,
            count: 1,
        };
        let decide = body(Body::Decide {
            index: 3,
            verdicts: vec![restamp],
        });
        c.apply(at(6), Some(&decide)).unwrap();
        assert_eq!(built(&c), (12 * S, vec![2, 3]));
        assert!(!c.diverged());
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

    // An IS-12 write applies at its commit and never reaches the
    // function: the take holds the function's command alone, the write's
    // record is final at once, an entry of writes alone holds no tick, and
    // a joiner's snapshot carries what was written.
    #[test]
    fn an_is12_write_applies_at_its_commit() {
        use crate::entry::{IS12, Is12, is12_digest};
        let digests = [
            ("cut".to_owned(), [1; 32]),
            (IS12.to_owned(), is12_digest()),
        ];
        let fresh = || Commands::new(BTreeMap::from(digests.clone()), [0; 32], Decls::new());
        let mut c = fresh();
        c.apply(at(1), Some(&body(Body::EnableCommands(digests.to_vec()))))
            .unwrap();
        let write = |id: u8, w: &Is12| {
            let (mut e, s) = command(id, None, 5 * S);
            (e.name, e.digest) = (IS12.into(), is12_digest());
            e.args = postcard::to_stdvec(w).unwrap();
            (e, s)
        };
        let path = |role: &str| vec!["root".to_owned(), role.to_owned()];
        let set = Is12::Set {
            path: path("keyer"),
            property: (2, 1),
            value: "false".into(),
        };
        let reset = Is12::Reset {
            path: path("program"),
        };
        assert_eq!(Body::Commands(vec![write(9, &reset)]).apply_min(), None);
        let entry = body(Body::Commands(vec![
            command(1, None, 5 * S),
            write(2, &set),
            write(3, &set),
            write(4, &reset),
        ]));
        c.apply(at(2), Some(&entry)).unwrap();
        let held = BTreeMap::from([((path("keyer"), 2, 1), "false".to_owned())]);
        assert_eq!(c.observed().properties, held);
        assert_eq!(c.observed().resets, BTreeMap::from([(path("program"), S)]));
        let fate = |c: &Commands, id: u8| c.record_of(CommandId([id; 16])).unwrap().fate;
        assert_eq!(fate(&c, 1), None);
        assert_eq!(
            (fate(&c, 2), fate(&c, 3), fate(&c, 4)),
            (
                Some(Fate::Applied),
                Some(Fate::Unchanged),
                Some(Fate::Applied)
            )
        );
        let taken = c.take(10 * S, |_| false);
        let names: Vec<&str> = taken.iter().map(|(_, e)| e.name.as_str()).collect();
        assert_eq!(names, ["cut"]);
        let mut restored = fresh();
        restored.decode(&c.encode()).unwrap();
        assert_eq!(restored.observed(), c.observed());
        // One past the bounds is refused at its commit, on every engine
        // alike, and takes nothing from what is held.
        let long = Is12::Set {
            path: path("keyer"),
            property: (1, 6),
            value: "1".repeat(crate::observe::VALUE_BYTES + 1),
        };
        let entry = body(Body::Commands(vec![write(5, &long)]));
        let before = c.observed().clone();
        c.apply(at(3), Some(&entry)).unwrap();
        assert_eq!(fate(&c, 5), Some(Fate::Refused("too_large".into())));
        assert_eq!(*c.observed(), before);
    }

    // IS-12 writes take none of the pending commands' room, and however
    // many come, a function's keyless command keeps its record.
    #[test]
    fn is12_writes_leave_a_functions_commands_their_room() {
        use crate::entry::{IS12, Is12, is12_digest};
        let digests = [
            ("cut".to_owned(), [1; 32]),
            (IS12.to_owned(), is12_digest()),
        ];
        let mut c = Commands::new(BTreeMap::from(digests.clone()), [0; 32], Decls::new());
        c.apply(at(1), Some(&body(Body::EnableCommands(digests.to_vec()))))
            .unwrap();
        let one = body(Body::Commands(vec![command(1, None, 5 * S)]));
        c.apply(at(2), Some(&one)).unwrap();
        let value = "1".repeat(crate::observe::VALUE_BYTES);
        let set = Is12::Set {
            path: vec!["root".into()],
            property: (1, 6),
            value,
        };
        let args = postcard::to_stdvec(&set).unwrap();
        for i in 0..6000_u32 {
            let (mut e, s) = command(0, None, 5 * S);
            (e.name, e.digest, e.args) = (IS12.into(), is12_digest(), args.clone());
            e.id.0[..4].copy_from_slice(&(i + 1).to_be_bytes());
            let entry = body(Body::Commands(vec![(e, s)]));
            c.apply(at(3 + u64::from(i)), Some(&entry)).unwrap();
        }
        assert_eq!(c.admission().pending().count(), 1);
        assert!(c.record_of(CommandId([1; 16])).is_some());
        assert_eq!(c.records().len(), 1 + IS12_RECORDS);
        assert!(
            c.take_outcomes()
                .iter()
                .all(|(_, _, a)| *a == Admitted::Yes)
        );
    }

    // The NMOS registrar and what it registered are in the snapshot a
    // joiner installs, and a successor's stamp never goes back.
    #[test]
    fn a_snapshot_carries_the_nmos_registrar_and_registration() {
        let mut c = enabled();
        let named = |ordinal: u32, e_ns| {
            let pod_ip = format!("10.0.0.{ordinal}");
            let body = Body::Registrar { ordinal, pod_ip };
            let entry = Entry {
                e_ns,
                floor_ns: e_ns,
                body,
            };
            entry.encode().unwrap()
        };
        c.apply(at(2), Some(&named(0, 5 * S))).unwrap();
        // The first registrar starts afresh; a successor of one that may
        // have registered without recording it does not.
        assert_eq!(c.observed().registered, None);
        c.apply(at(3), Some(&named(1, 4 * S))).unwrap();
        assert_eq!(c.observed().registered, Some(Vec::new()));
        let successor = Some((1, "10.0.0.1".to_string(), 5 * S + 1));
        assert_eq!(c.observed().registrar, successor);
        let held = vec![("node".into(), "n".into(), "5:1".into())];
        // A record of the deposed registrar's reign is ignored.
        let stale = Body::Registered {
            registrar_at: 5 * S,
            held: held.clone(),
        };
        c.apply(at(4), Some(&body(stale))).unwrap();
        assert_eq!(c.observed().registered, Some(Vec::new()));
        let current = Body::Registered {
            registrar_at: 5 * S + 1,
            held: held.clone(),
        };
        c.apply(at(5), Some(&body(current))).unwrap();
        let mut restored = known();
        restored.decode(&c.encode()).unwrap();
        assert_eq!(restored.observed().registered, Some(held));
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

    fn fault_verdict(c: &mut Commands, index: u64, slot: Slot, void: Option<(Stage, u64)>) {
        let verdict = body(Body::FaultVerdict { slot, void });
        c.apply(at(index), Some(&verdict)).unwrap();
    }

    pub(crate) fn ids(due: &[(Slot, Envelope)]) -> Vec<u8> {
        due.iter().map(|(_, e)| e.id.0[0]).collect()
    }

    // A panic in reduce on command 2 leaves the state after command 1;
    // command 2 is held back and processing halts at S, while command 3
    // applies at the next call and processing retries from there.
    #[test]
    fn a_reduce_fault_holds_its_command_and_halts_until_a_later_one_applies() {
        let mut c = enabled();
        let three = body(Body::Commands(vec![
            command(1, None, S),
            command(2, None, S),
            command(3, None, S),
        ]));
        c.apply(at(2), Some(&three)).unwrap();
        let reduced = |due: &[(Slot, Envelope)]| Reduced {
            state: Some(ids(&due[..1])),
            fault: Some(1),
            failed: Vec::new(),
            unchanged: Vec::new(),
        };
        assert_eq!(ids(&c.advance(S, |_| false, reduced)), [1]);
        assert_eq!(c.last(), Some(CommandId([1; 16])));
        let slot = (S, 2, 1);
        let fault = Fault {
            stage: Stage::Reduce,
            at: S,
            commands: Some((slot, slot)),
        };
        assert_eq!(c.fault(), Some(fault));
        assert!(c.halts(S) && c.halts(2 * S));
        assert_eq!(ids(&c.advance(2 * S, |_| false, ids)), [3]);
        assert!(c.halts(S) && !c.halts(2 * S), "retries where 3 applied");
        assert_eq!(c.fault(), Some(fault), "until its verdict");
        fault_verdict(&mut c, 3, slot, Some((Stage::Reduce, 4 * S)));
        assert_eq!(c.fault(), None);
        assert!(c.advance(4 * S, |_| false, |_| vec![]).is_empty());
        assert!(
            c.halts(3 * S) && !c.halts(4 * S),
            "until A_v, past the retry"
        );
        let refused = (2, CommandId([2; 16]), Admitted::Refused("reduce_fault"));
        assert!(c.take_outcomes().contains(&refused));
        assert!(!c.diverged());
    }

    // Replicas name a tick alike when they read it from the same commands, in
    // whatever steps they took them, the same flow and the same margin: one
    // that holds 2 back is told apart until it applied it as the others did.
    // A tick keeps its name whatever is read or decided later, and a snapshot
    // carries the commands.
    #[test]
    fn a_tick_is_named_by_what_it_was_read_with() {
        let mut both = enabled();
        let one = body(Body::Commands(vec![
            command(1, None, S),
            command(2, None, 2 * S),
        ]));
        both.apply(at(2), Some(&one)).unwrap();
        let mut late = {
            let mut c = enabled();
            c.apply(at(2), Some(&one)).unwrap();
            c
        };
        let mut skips = {
            let mut c = enabled();
            c.apply(at(2), Some(&one)).unwrap();
            c
        };
        let read = |c: &mut Commands, t: u64, held: &[u64]| {
            reduce_holding(c, t, held);
            c.read(t, 1);
            c.read_at(t)
        };
        assert_eq!(read(&mut both, S, &[]), read(&mut late, S, &[]));
        let first = both.read_at(S);
        let second = read(&mut both, 2 * S, &[]);
        assert_ne!(second, read(&mut late, 2 * S, &[2]), "2 lacks a command");
        assert_eq!(second, read(&mut skips, 2 * S, &[]), "both in one step");
        assert_eq!(both.read_at(S), first, "frozen at its read");
        assert_ne!(second, first);
        let mut installed = enabled();
        installed.install(&both.encode(), Some(at(2))).unwrap();
        assert_eq!(
            read(&mut installed, 3 * S, &[]),
            read(&mut both, 3 * S, &[])
        );
        both.read(4 * S, 2);
        assert_ne!(both.read_at(4 * S), second, "another margin");
        let timing = crate::contact::Timing {
            w: S,
            g: 0,
            d: 0,
            m: 1,
            cap: S,
        };
        let known = body(Body::Timing {
            timing,
            apply_ns: 4 * S,
        });
        late.apply(at(3), Some(&known)).unwrap();
        assert_ne!(read(&mut late, 4 * S, &[]), second, "its log holds M");
        let flow = body(Body::InputFlow {
            input: 0,
            digest: 7,
            definition: None,
            apply_ns: 5 * S,
        });
        skips.apply(at(3), Some(&flow)).unwrap();
        assert_eq!(read(&mut skips, 4 * S, &[]), second, "not in force yet");
        assert_ne!(read(&mut skips, 5 * S, &[]), second, "a flow");
        for seen in [
            Body::InputLiveness {
                input: 0,
                live: false,
                apply_ns: 5 * S,
            },
            Body::InputHistory {
                input: 0,
                history_ns: 9,
                apply_ns: 5 * S,
            },
        ] {
            let mut c = enabled();
            c.install(&both.encode(), Some(at(3))).unwrap();
            c.apply(at(4), Some(&body(seen))).unwrap();
            assert_ne!(read(&mut c, 5 * S, &[]), second);
        }
    }

    // Command 1 at S and 3 at 2 S. `reduce` faults on 1, and on 3 as well
    // where `both`; 4 at 3 S lets the replica retry. Its ticks lack what it
    // faulted on until the verdicts, and their digest says so: replicas that
    // faulted alike share it, one that applied 3 or both does not.
    #[test]
    fn a_retried_tick_names_every_command_reduce_faulted_on() {
        let retried = |faults: &[u8]| {
            let mut c = enabled();
            for (index, id, a) in [(2, 1, S), (3, 3, 2 * S), (4, 4, 3 * S)] {
                let one = body(Body::Commands(vec![command(id, None, a)]));
                c.apply(at(index), Some(&one)).unwrap();
            }
            for t in [S, 2 * S, 3 * S] {
                c.advance(
                    t,
                    |_| false,
                    |due| Reduced {
                        state: Some(ids(due)),
                        fault: due.iter().position(|(_, e)| faults.contains(&e.args[0])),
                        ..Reduced::default()
                    },
                );
            }
            c
        };
        let (none, one, both) = (retried(&[]), retried(&[1]), retried(&[1, 3]));
        let digests = |t| [&none, &one, &both].map(|c| c.digest(t, 0));
        assert_eq!(one.digest(S, 0), 0, "halted, no tick to commit");
        assert!(!both.halts(S), "3 moved the halt on");
        assert_ne!(both.digest(S, 0), 0, "though its tick lacks 1");
        let [clean, first, second] = digests(3 * S);
        assert!(clean == 0 && first != 0 && second != 0 && first != second);
        assert_eq!(first, retried(&[1]).digest(3 * S, 0), "faulted alike");
        assert_ne!(first, one.digest(3 * S, 7), "beside a failed read");
        // One that installs its snapshot lacks the command and awaits the
        // verdict as it does.
        let mut installed = enabled();
        installed.install(&one.encode(), Some(at(4))).unwrap();
        for mut c in [one, installed] {
            reduce_holding(&mut c, 3 * S, &[]);
            assert_eq!(c.digest(3 * S, 0), first);
            assert_eq!(c.fault().unwrap().commands, Some(((S, 2, 0), (S, 2, 0))));
            fault_verdict(&mut c, 5, (S, 2, 0), Some((Stage::Reduce, 5 * S)));
            assert!(c.halts(4 * S));
            assert_eq!(c.digest(5 * S, 0), 0, "decided");
        }
    }

    // A panic in process at 2 S, the tick that applied commands 1 and 2.
    // Command 3 applies at 3 S, so processing retries there. Once both of
    // the tick's commands are voided, the state from before 2 S returns
    // and command 3 is pending again; processed past the tick, the Void
    // reversed ticks on air.
    #[test]
    fn a_void_for_each_command_of_a_faulted_tick_restores_the_state_before_it() {
        let mut c = enabled();
        let entry = body(Body::Commands(vec![
            command(1, None, 2 * S),
            command(2, None, 2 * S),
            command(3, None, 3 * S),
        ]));
        c.apply(at(2), Some(&entry)).unwrap();
        c.advance(S, |_| false, |_| b"before".to_vec());
        c.processed(S);
        c.advance(2 * S, |_| false, |_| b"after".to_vec());
        c.halt(Stage::Process, 2 * S, None);
        assert!(c.halts(2 * S));
        let fault = c.fault().unwrap();
        assert_eq!(fault.commands, Some(((2 * S, 2, 0), (2 * S, 2, 1))));
        c.advance(3 * S, |_| false, |_| b"three".to_vec());
        assert!(!c.halts(3 * S));
        let kept = c.kept.iter().filter(|k| k.before.is_some()).count();
        assert_eq!(kept, 1, "only the state from before the faulted tick");
        c.processed(3 * S);
        fault_verdict(&mut c, 3, (2 * S, 2, 0), Some((Stage::Process, 4 * S)));
        assert_eq!(c.product(), (3 * S, &b"three"[..]), "one of two voided");
        assert_eq!(c.changed(), 3 * S);
        // The reducer reloads its live state once the restore replaced it.
        let resets = c.resets();
        fault_verdict(&mut c, 4, (2 * S, 2, 1), Some((Stage::Process, 4 * S)));
        assert_eq!(c.product(), (S, &b"before"[..]));
        assert_eq!((c.changed(), c.take_changes()), (0, Vec::new()));
        assert_eq!(c.resets(), resets + 1);
        assert_eq!(c.last(), None);
        assert_eq!(c.reversals(), 2);
        let due = c.advance(4 * S, |_| false, |_| vec![]);
        assert_eq!(ids(&due), [3]);
        assert_eq!(
            (c.fault(), c.halts(4 * S), c.diverged()),
            (None, false, false)
        );
    }

    /// Reduces `c` up to `t`: its state lists the commands it applied.
    fn reduce_to(c: &mut Commands, t: u64) {
        reduce_holding(c, t, &[]);
    }

    /// [`reduce_to`], holding the entries at the log indices `held`
    /// unresolved.
    fn reduce_holding(c: &mut Commands, t: u64, held: &[u64]) {
        let mut state = c.product().1.to_vec();
        c.advance(
            t,
            |index| held.contains(&index),
            |due: &[(Slot, Envelope)]| {
                state.extend(ids(due));
                state
            },
        );
    }

    /// Commands 1 at S, 2 at 2 S and 3 at 3 S, a fault in `stage` at 2 S,
    /// the tick of command 2, and the reducer through `reduced`.
    fn faulted_at_two(stage: Stage, reduced: u64) -> Commands {
        let mut c = enabled();
        let entry = body(Body::Commands(vec![
            command(1, None, S),
            command(2, None, 2 * S),
            command(3, None, 3 * S),
        ]));
        c.apply(at(2), Some(&entry)).unwrap();
        reduce_to(&mut c, S);
        c.processed(S);
        reduce_to(&mut c, 2 * S);
        c.halt(stage, 2 * S, None);
        reduce_to(&mut c, reduced);
        c
    }

    // A fault in derive or process on every replica at 2 S. The Void
    // commits with one replica's reducer at the faulted tick and another's
    // past command 3, where processing would retry. Each restores the state
    // from before 2 S and halts until A_v at 4 S, and both resume there on
    // the state of commands 1 and 3; neither diverges.
    #[test]
    fn a_fault_on_every_replica_resumes_each_at_a_v_on_equal_state() {
        let a_v = 4 * S;
        for stage in [Stage::Derive, Stage::Process] {
            let mut states = Vec::new();
            for reduced in [2 * S, 3 * S] {
                let mut c = faulted_at_two(stage, reduced);
                fault_verdict(&mut c, 3, (2 * S, 2, 1), Some((stage, a_v)));
                reduce_to(&mut c, a_v);
                assert!(c.halts(3 * S) && !c.halts(a_v), "{stage:?} {reduced}");
                assert_eq!((c.fault(), c.diverged()), (None, false));
                states.push(c.product().1.to_vec());
            }
            assert_eq!(states, [[1, 3], [1, 3]], "{stage:?}");
        }
    }

    // A tick thread reads the halt as intervals, never the state behind its
    // lock: they halt exactly the ticks `halts` does, a retry, a hold until
    // A_v and a hold past it while a Void is held unresolved included.
    #[test]
    fn the_halt_intervals_halt_the_ticks_halts_does() {
        let agree = |c: &Commands, case: &str| {
            for t in (0..=20).map(|i| i * S / 2) {
                let inside = c
                    .halt_intervals()
                    .iter()
                    .flatten()
                    .any(|(from, to)| (*from..*to).contains(&t));
                assert_eq!(inside, c.halts(t), "{case} at {t}");
            }
        };
        agree(&enabled(), "no fault");
        let halted = faulted_at_two(Stage::Process, 2 * S);
        agree(&halted, "halted");
        let mut retried = faulted_at_two(Stage::Process, 3 * S);
        agree(&retried, "retrying");
        fault_verdict(
            &mut retried,
            3,
            (2 * S, 2, 1),
            Some((Stage::Process, 6 * S)),
        );
        agree(&retried, "held to A_v");
        retried.advance(7 * S, |i| i == 3, faults_on_first);
        assert!(retried.halts(8 * S), "the Void held unresolved");
        agree(&retried, "held past A_v");
    }

    // A process fault at 2 S. One replica stayed halted; another retried
    // at 3 S, where command 3 applied, and processed that tick before the
    // Void. The Void restores both and halts both until A_v at 5 S, past
    // the retry; both resume there on the state of commands 1 and 3, and
    // neither diverges. A third held the Void in time but processed the
    // tick at A_v before the Void took effect: it cannot resume there, and
    // diverges.
    #[test]
    fn a_replica_resumed_by_a_retry_is_restored_and_resumes_at_a_v() {
        let a_v = 5 * S;
        let mut halted = faulted_at_two(Stage::Process, 2 * S);
        let mut retried = faulted_at_two(Stage::Process, 3 * S);
        assert!(!retried.halts(3 * S), "retries at 3 S");
        retried.processed(3 * S);
        let mut late = faulted_at_two(Stage::Process, a_v);
        late.processed(a_v);
        for c in [&mut halted, &mut retried, &mut late] {
            fault_verdict(c, 3, (2 * S, 2, 1), Some((Stage::Process, a_v)));
            reduce_to(c, a_v);
        }
        assert!(late.diverged(), "processed the tick at A_v already");
        for c in [&mut halted, &mut retried] {
            assert!(c.halts(4 * S) && !c.halts(a_v));
            assert_eq!(c.product(), (a_v, &[1u8, 3][..]));
            assert!(!c.diverged());
        }
    }

    // The Void of command 2 at A_v 6 S restores the state from before 2 S
    // and pends command 3 again, which processing had taken at its retry.
    // The take reaches into the hold only at A_v, where command 3 faults in
    // reduce. That halts from A_v on; the hold before it stays. The Void of
    // command 3 at 9 S extends it to 9 S rather than replacing it, which
    // would let the replica process the ticks before A_v again.
    #[test]
    fn a_reduce_fault_after_a_restore_keeps_the_hold_until_a_v() {
        let a_v = 6 * S;
        let mut c = faulted_at_two(Stage::Process, 3 * S);
        c.processed(3 * S);
        fault_verdict(&mut c, 3, (2 * S, 2, 1), Some((Stage::Process, a_v)));
        reduce_to(&mut c, 5 * S);
        assert_eq!(c.product().0, S, "no take into the hold before A_v");
        c.advance(a_v, |_| false, faults_on_first);
        assert_eq!(c.fault().map(|f| f.at), Some(a_v));
        assert!(
            c.halts(4 * S) && c.halts(a_v),
            "held until A_v, halted from it"
        );
        fault_verdict(&mut c, 4, (3 * S, 2, 2), Some((Stage::Reduce, 9 * S)));
        assert!(c.halts(4 * S) && c.halts(8 * S), "held until the later A_v");
        reduce_to(&mut c, 9 * S);
        assert!(c.halts(8 * S) && !c.halts(9 * S));
        assert!(!c.diverged());
    }

    // As above, but the replica processed past A_v at 4 S before the Void
    // of command 2 reached it, so it holds that Void unresolved. The Void
    // of command 3 at 7 S takes effect and the hold keeps the unresolved
    // one: the leader's restamp of it moves the hold, and a verdict that
    // it stands diverges the replica.
    #[test]
    fn a_later_faults_void_keeps_an_unresolved_void_in_the_hold() {
        let late = |verdict| {
            let mut c = faulted_at_two(Stage::Process, 3 * S);
            c.processed(5 * S);
            fault_verdict(&mut c, 3, (2 * S, 2, 1), Some((Stage::Process, 4 * S)));
            c.advance(5 * S, |index| index == 3, faults_on_first);
            fault_verdict(&mut c, 4, (3 * S, 2, 2), Some((Stage::Reduce, 7 * S)));
            reduce_holding(&mut c, 7 * S, &[3]);
            assert!(c.halts(8 * S), "held past A_v");
            let decision = body(Body::Decide {
                index: 3,
                verdicts: vec![verdict],
            });
            c.apply(at(5), Some(&decision)).unwrap();
            c
        };
        let mut c = late(Verdict::Restamp {
            apply_ns: 9 * S,
            count: 1,
        });
        reduce_to(&mut c, 9 * S);
        assert!(c.halts(8 * S) && !c.halts(9 * S));
        assert!(!c.diverged());
        assert!(late(Verdict::Stands).diverged(), "held it past A_v");
    }

    /// A reduce from the state of command 1 that faults on the first
    /// command due.
    fn faults_on_first(_: &[(Slot, Envelope)]) -> Reduced {
        Reduced {
            state: Some(vec![1]),
            fault: Some(0),
            failed: Vec::new(),
            unchanged: Vec::new(),
        }
    }

    // A process fault at 2 S on every replica; each retried at 3 S and
    // processed past A_v at 4 S before the Void of command 2 reached it,
    // past its deadline. Each holds the Void unresolved: restored, halted
    // past A_v, not diverged. The leader restamps the Void to 9 S, and each
    // resumes there on the state of commands 1 and 3; had the Void stood,
    // each would diverge. A replica the fault did not fall on, and one
    // restored from its snapshot past the Void, take the restamp alike.
    #[test]
    fn a_void_held_unresolved_waits_for_the_leaders_decision() {
        let (a_v, restamped) = (4 * S, 9 * S);
        let decide = |c: &mut Commands, verdict| {
            let decision = body(Body::Decide {
                index: 3,
                verdicts: vec![verdict],
            });
            c.apply(at(4), Some(&decision)).unwrap();
        };
        let restamp = Verdict::Restamp {
            apply_ns: restamped,
            count: 1,
        };
        let late = || {
            let mut c = faulted_at_two(Stage::Process, 3 * S);
            c.processed(5 * S);
            fault_verdict(&mut c, 3, (2 * S, 2, 1), Some((Stage::Process, a_v)));
            reduce_holding(&mut c, 5 * S, &[3]);
            assert!(c.halts(5 * S) && c.halts(8 * S), "held past A_v");
            assert!(!c.diverged());
            c
        };
        let mut c = late();
        decide(&mut c, restamp);
        reduce_to(&mut c, restamped);
        assert!(c.halts(8 * S) && !c.halts(restamped));
        assert_eq!(c.product(), (restamped, &[1u8, 3][..]));
        assert!(!c.diverged());
        let mut stands = late();
        decide(&mut stands, Verdict::Stands);
        assert!(stands.diverged(), "held it unresolved past A_v");

        let mut other = enabled();
        let entry = body(Body::Commands(vec![command(2, None, 2 * S)]));
        other.apply(at(2), Some(&entry)).unwrap();
        fault_verdict(&mut other, 3, (2 * S, 2, 0), Some((Stage::Process, a_v)));
        let mut restored = known();
        restored.decode(&other.encode()).unwrap();
        for c in [&mut other, &mut restored] {
            decide(c, restamp);
            assert!(!c.diverged());
            assert!(c.advance(restamped, |_| false, |_| vec![]).is_empty());
        }
    }

    // A process fault at 2 S on commands 1 and 2, which the leader voids
    // in two calls, the later Void at the earlier apply point: processing
    // halts until the latest A_v of the two.
    #[test]
    fn voids_of_one_fault_from_two_calls_hold_until_the_latest_a_v() {
        let mut c = enabled();
        let entry = body(Body::Commands(vec![
            command(1, None, 2 * S),
            command(2, None, 2 * S),
        ]));
        c.apply(at(2), Some(&entry)).unwrap();
        c.advance(2 * S, |_| false, |_| vec![]);
        c.halt(Stage::Process, 2 * S, None);
        fault_verdict(&mut c, 3, (2 * S, 2, 0), Some((Stage::Process, 5 * S)));
        fault_verdict(&mut c, 4, (2 * S, 2, 1), Some((Stage::Process, 4 * S)));
        c.advance(5 * S, |_| false, |_| vec![]);
        assert!(c.halts(4 * S) && !c.halts(5 * S));
        assert!(!c.diverged());
    }

    // A process fault at 2 S falls on command 2. The leader voids it and,
    // in a second entry of the same batch, command 3 at 3 S, which another
    // voter's fault fell on. A reducer that takes between the two entries
    // reaches no further into the hold the first one started than its
    // state: the second finds command 3 pending, as on a replica that
    // applied both together, and both resume at A_v on the same state.
    #[test]
    fn verdicts_of_one_fault_apply_alike_with_a_take_between_them() {
        let a_v = 5 * S;
        let resumed = |between: bool| {
            let mut c = faulted_at_two(Stage::Process, 2 * S);
            fault_verdict(&mut c, 3, (2 * S, 2, 1), Some((Stage::Process, a_v)));
            if between {
                reduce_to(&mut c, 3 * S);
            }
            fault_verdict(&mut c, 4, (3 * S, 2, 2), Some((Stage::Process, a_v)));
            reduce_to(&mut c, a_v);
            (c.product().1.to_vec(), c.diverged(), c.halts(a_v))
        };
        assert_eq!(resumed(false), (vec![1], false, false));
        assert_eq!(resumed(true), resumed(false));
    }

    // A replica learned command 3's entry late and held it unresolved, so
    // its process fault at 2 S falls on command 2 alone, where the other
    // voters' fell on both. The Void of command 2 resumes it at A_v 4 S;
    // command 3's entry stands, and the take at A_v applies it. The
    // leader's later Void of command 3 then finds it applied: the replica
    // is diverged, and resyncs.
    #[test]
    fn a_later_void_of_a_command_a_resumed_replica_applied_diverges_it() {
        let mut c = enabled();
        let entry = body(Body::Commands(vec![
            command(1, None, S),
            command(2, None, 2 * S),
        ]));
        c.apply(at(2), Some(&entry)).unwrap();
        let late = body(Body::Commands(vec![command(3, None, 2 * S)]));
        c.apply(at(3), Some(&late)).unwrap();
        reduce_to(&mut c, S);
        c.processed(S);
        reduce_holding(&mut c, 2 * S, &[3]);
        c.halt(Stage::Process, 2 * S, None);
        fault_verdict(&mut c, 4, (2 * S, 2, 1), Some((Stage::Process, 4 * S)));
        reduce_to(&mut c, 4 * S);
        assert_eq!((c.product().1, c.diverged()), (&[1, 3][..], false));
        fault_verdict(&mut c, 5, (2 * S, 3, 0), Some((Stage::Process, 6 * S)));
        assert!(c.diverged());
    }

    // A snapshot holds the state after command 1, and its donor did not know
    // that the leader voided it. The replica that installed it learns the
    // Void after: its state is not the set's, so it diverges.
    #[test]
    fn a_void_of_a_command_an_installed_snapshot_applied_diverges_it() {
        let mut donor = enabled();
        let one = body(Body::Commands(vec![command(1, None, S)]));
        donor.apply(at(2), Some(&one)).unwrap();
        reduce_to(&mut donor, S);
        donor.processed(S);
        let mut c = enabled();
        c.install(&donor.encode(), Some(at(2))).unwrap();
        assert_eq!((c.product().1, c.diverged()), (&[1][..], false));
        fault_verdict(&mut c, 3, (S, 2, 0), Some((Stage::Process, 3 * S)));
        assert!(c.diverged());
    }

    // A fault at 2 S falls on commands 2 and 4, voided in two calls, at
    // 4 S and at 6 S. The hold their Voids start ends at the later one:
    // the take reaches command 3 in it at 6 S, and not at 5 S, past the
    // earlier A_v.
    #[test]
    fn a_hold_of_two_voids_is_taken_into_at_the_later_a_v() {
        let mut c = enabled();
        let entry = body(Body::Commands(vec![
            command(1, None, S),
            command(2, None, 2 * S),
            command(4, None, 2 * S),
            command(3, None, 3 * S),
        ]));
        c.apply(at(2), Some(&entry)).unwrap();
        reduce_to(&mut c, S);
        c.processed(S);
        reduce_to(&mut c, 2 * S);
        c.halt(Stage::Process, 2 * S, None);
        fault_verdict(&mut c, 3, (2 * S, 2, 1), Some((Stage::Process, 4 * S)));
        fault_verdict(&mut c, 4, (2 * S, 2, 2), Some((Stage::Process, 6 * S)));
        reduce_to(&mut c, 5 * S);
        assert_eq!(c.product(), (S, &[1][..]));
        assert!(c.halts(5 * S));
        reduce_to(&mut c, 6 * S);
        assert_eq!(c.product(), (6 * S, &[1, 3][..]));
        assert!(!c.halts(6 * S) && !c.diverged());
    }

    // A replica that faulted at 2 S and one that never did, behind when
    // the Void of command 2 committed. Reduced to 4 S, inside the hold,
    // their snapshots differ: the faulted one takes nothing in its hold,
    // the other takes command 3. From A_v on they hold the same state, and
    // their snapshots are equal: the hold is the faulted replica's own and
    // is not in a snapshot. Both name the view as changed at A_v, the
    // Void's apply point, and both queue that change.
    #[test]
    fn snapshots_of_a_faulted_and_an_unfaulted_replica_are_equal() {
        let a_v = 5 * S;
        let mut faulted = faulted_at_two(Stage::Process, 2 * S);
        faulted.keep_changes();
        fault_verdict(&mut faulted, 3, (2 * S, 2, 1), Some((Stage::Process, a_v)));
        let mut behind = enabled();
        behind.keep_changes();
        let entry = body(Body::Commands(vec![
            command(1, None, S),
            command(2, None, 2 * S),
            command(3, None, 3 * S),
        ]));
        behind.apply(at(2), Some(&entry)).unwrap();
        reduce_to(&mut behind, S);
        fault_verdict(&mut behind, 3, (2 * S, 2, 1), Some((Stage::Process, a_v)));
        for c in [&mut faulted, &mut behind] {
            reduce_to(c, 4 * S);
        }
        assert!(faulted.halts(4 * S) && !behind.halts(4 * S));
        assert_eq!(faulted.product(), (S, &[1][..]));
        assert_eq!(behind.product(), (4 * S, &[1, 3][..]));
        assert_ne!(faulted.encode(), behind.encode(), "in the hold");
        for c in [&mut faulted, &mut behind] {
            reduce_to(c, 6 * S);
            c.processed(6 * S);
        }
        assert_eq!(faulted.product(), (6 * S, &[1, 3][..]));
        assert_eq!((faulted.changed(), behind.changed()), (a_v, a_v));
        let last = |c: &mut Commands| c.take_changes().pop().map(|c| (c.at, c.state));
        let voided = Some((a_v, vec![1, 3]));
        assert_eq!(
            (last(&mut faulted), last(&mut behind)),
            (voided.clone(), voided)
        );
        assert_eq!(faulted.encode(), behind.encode(), "past the hold");
    }

    // The hold of a resumed fault ends at A_v: the take there reaches
    // every command in the hold in one step and the tick at A_v is
    // processed, as is every tick after it.
    #[test]
    fn the_tick_at_a_v_and_after_are_taken_and_processed() {
        let a_v = 5 * S;
        let mut c = faulted_at_two(Stage::Process, 2 * S);
        let later = body(Body::Commands(vec![
            command(4, None, a_v),
            command(5, None, 6 * S),
        ]));
        c.apply(at(3), Some(&later)).unwrap();
        fault_verdict(&mut c, 4, (2 * S, 2, 1), Some((Stage::Process, a_v)));
        reduce_to(&mut c, 4 * S);
        assert_eq!(c.product(), (S, &[1][..]));
        assert!(c.halts(4 * S));
        reduce_to(&mut c, a_v);
        assert_eq!(c.product(), (a_v, &[1, 3, 4][..]));
        assert!(!c.halts(a_v));
        c.processed(a_v);
        reduce_to(&mut c, 6 * S);
        assert_eq!(c.product(), (6 * S, &[1, 3, 4, 5][..]));
        assert!(!c.halts(6 * S) && !c.diverged());
    }

    // A replica that faulted on a command the set lets stand diverges and
    // resyncs. One that applied a command the set voids diverges too, and
    // counts the reversal once it processed a tick from the command's
    // apply point; one that held it pending drops it.
    #[test]
    fn a_fault_verdict_contradicting_this_state_diverges_it() {
        let slot = (S, 2, 0);
        let setup = |fault: bool| {
            let mut c = enabled();
            let one = body(Body::Commands(vec![command(1, None, S)]));
            c.apply(at(2), Some(&one)).unwrap();
            c.advance(S, |_| false, |_| vec![]);
            if fault {
                c.halt(Stage::Derive, S, None);
            }
            c
        };
        let mut c = setup(true);
        fault_verdict(&mut c, 3, slot, None);
        assert!(c.diverged(), "faulted, stands");
        let mut c = setup(false);
        fault_verdict(&mut c, 3, slot, None);
        assert!(!c.diverged() && c.sound(), "applied, stands");
        fault_verdict(&mut c, 4, slot, Some((Stage::Derive, 9 * S)));
        assert!(c.diverged(), "applied, voided");
        assert_eq!(c.reversals(), 0, "no tick from it processed");
        let mut c = setup(false);
        c.processed(S);
        fault_verdict(&mut c, 3, slot, Some((Stage::Derive, 9 * S)));
        assert_eq!((c.diverged(), c.reversals()), (true, 1), "on air");
        let mut c = enabled();
        let one = body(Body::Commands(vec![command(1, None, 2 * S)]));
        c.apply(at(2), Some(&one)).unwrap();
        fault_verdict(&mut c, 3, (2 * S, 2, 0), Some((Stage::Derive, 9 * S)));
        assert!(c.advance(2 * S, |_| false, |_| vec![]).is_empty());
        assert!(!c.diverged(), "pending, voided");
    }

    // Command 1 is held back as unresolved past its apply point S, so the
    // state at 2 S lacks it. Another voter faulted on it: a verdict letting
    // it stand contradicts this state; one on command 2, not reached yet,
    // does not.
    #[test]
    fn a_pending_command_held_back_past_its_point_that_stands_diverges() {
        let mut c = enabled();
        for (index, (id, a)) in [(2, (1, S)), (3, (2, 9 * S))] {
            let one = body(Body::Commands(vec![command(id, None, a)]));
            c.apply(at(index), Some(&one)).unwrap();
        }
        assert!(c.advance(2 * S, |index| index == 2, |_| vec![]).is_empty());
        fault_verdict(&mut c, 4, (9 * S, 3, 0), None);
        assert!(!c.diverged(), "not reached yet");
        fault_verdict(&mut c, 5, (S, 2, 0), None);
        assert!(c.diverged(), "held back past its point");
    }

    // A tick at 2 S applies commands 1 and 4. Between them in the log are a
    // resend of command 1 and a command reusing its key with other
    // arguments: a duplicate and a refusal, never on the timeline. A fault
    // on the tick spans their slots, so the leader decides them too. On a
    // replica that faulted, as every replica does when the fault is the
    // function's, their Voids change nothing, and the Voids of 1 and 4
    // resume it.
    #[test]
    fn a_void_of_a_slot_the_faulted_tick_never_took_changes_nothing() {
        let mut c = enabled();
        let mut mismatch = command(3, Some("k"), 2 * S);
        mismatch.0.idem.as_mut().unwrap().payload = [1; 32];
        let entries = [
            command(1, Some("k"), 2 * S),
            command(2, Some("k"), 2 * S),
            mismatch,
            command(4, None, 2 * S),
        ];
        for (index, entry) in (2..).zip(entries) {
            c.apply(at(index), Some(&body(Body::Commands(vec![entry]))))
                .unwrap();
        }
        let outcomes: Vec<_> = c.take_outcomes().into_iter().map(|o| o.2).collect();
        assert!(matches!(
            outcomes[..],
            [
                Admitted::Yes,
                Admitted::Duplicate(_),
                Admitted::Refused("idempotency_mismatch"),
                Admitted::Yes
            ]
        ));
        c.advance(S, |_| false, |_| b"before".to_vec());
        c.processed(S);
        assert_eq!(ids(&c.advance(2 * S, |_| false, |_| vec![])), [1, 4]);
        c.halt(Stage::Process, 2 * S, None);
        let fault = c.fault().unwrap();
        assert_eq!(fault.commands, Some(((2 * S, 2, 0), (2 * S, 5, 0))));
        for (index, position) in (6..).zip(2..=5) {
            let slot = (2 * S, position, 0);
            fault_verdict(&mut c, index, slot, Some((Stage::Process, 3 * S)));
            assert!(!c.diverged(), "{slot:?}");
        }
        assert_eq!(c.product(), (S, &b"before"[..]));
        c.advance(3 * S, |_| false, |_| vec![]);
        assert_eq!((c.fault(), c.halts(3 * S), c.reversals()), (None, false, 0));
        let refused: Vec<_> = c.take_outcomes().into_iter().map(|o| o.1).collect();
        assert_eq!(refused, [CommandId([1; 16]), CommandId([4; 16])]);
    }

    // The state from before a tick goes once the tick is processed: a
    // fault raised afterwards falls on no command of it.
    #[test]
    fn the_state_before_a_tick_goes_once_the_tick_is_processed() {
        let mut c = enabled();
        let one = body(Body::Commands(vec![command(1, None, S)]));
        c.apply(at(2), Some(&one)).unwrap();
        c.advance(S, |_| false, |_| vec![]);
        c.processed(S);
        c.halt(Stage::Process, S, None);
        assert_eq!(c.fault().unwrap().commands, None);
        // A fault that falls on no command ends once a later tick is
        // processed.
        let two = body(Body::Commands(vec![command(2, None, 2 * S)]));
        c.apply(at(3), Some(&two)).unwrap();
        c.advance(2 * S, |_| false, |_| vec![]);
        c.processed(2 * S);
        assert_eq!(c.fault(), None);
    }

    // A replica dies of a fault in process at 3 S, on command 3; the record
    // names command 2, applied at 2 S, as the last before the tick. Its
    // snapshot is from S, so the restored state's last command is 1. It
    // first reduces up to 2 S, the boundary before the faulted tick, where
    // its last command is the record's, and halts: it reduces up to 3 S and
    // no further, so the state from before that tick is kept, and the
    // fault falls on the tick's command instead of killing it again.
    #[test]
    fn a_replica_restarted_halted_reduces_up_to_the_faulted_tick() {
        let mut c = enabled();
        let entry = body(Body::Commands(vec![
            command(1, None, S),
            command(2, None, 2 * S),
            command(3, None, 3 * S),
        ]));
        c.apply(at(2), Some(&entry)).unwrap();
        c.advance(S, |_| false, |_| vec![]);
        let snapshot = c.encode();
        c.processed(S);
        c.advance(2 * S, |_| false, |_| vec![]);
        let last = c.last();
        assert_eq!(last, Some(CommandId([2; 16])));

        let mut restarted = known();
        restarted.decode(&snapshot).unwrap();
        assert_ne!(restarted.last(), last, "as restored");
        restarted.advance(2 * S, |_| false, |_| vec![]);
        assert_eq!(restarted.last(), last, "at the boundary before the tick");
        restarted.halt(Stage::Process, 3 * S, Some(CommandId([3; 16])));
        assert_eq!(restarted.fault(), None, "not reached yet");
        let due = restarted.advance(9 * S, |_| false, |_| vec![]);
        assert_eq!(ids(&due), [3]);
        assert_eq!(restarted.product().0, 3 * S);
        let slot = (3 * S, 2, 2);
        assert_eq!(restarted.fault().unwrap().commands, Some((slot, slot)));
        assert!(restarted.halts(9 * S));
    }

    // The verdicts on the faulted tick at 2 S committed before the replica
    // restarted with the record: Voids of commands 2 and 5, which the tick
    // applied, and of the duplicate and the refused command between them,
    // which it never took. The snapshot is from S, so those two slots lie
    // past the restored state and change nothing. The tick no longer
    // applies what faulted, so the record halts nothing.
    #[test]
    fn a_restart_after_its_tick_was_voided_halts_nothing() {
        let mut c = enabled();
        let mut mismatch = command(4, Some("k"), 2 * S);
        mismatch.0.idem.as_mut().unwrap().payload = [1; 32];
        let entries = [
            command(1, None, S),
            command(2, Some("k"), 2 * S),
            command(3, Some("k"), 2 * S),
            mismatch,
            command(5, None, 2 * S),
        ];
        for (index, entry) in (2..).zip(entries) {
            c.apply(at(index), Some(&body(Body::Commands(vec![entry]))))
                .unwrap();
        }
        c.advance(S, |_| false, |_| vec![]);
        let mut restarted = known();
        restarted.decode(&c.encode()).unwrap();
        for of in 3..=6 {
            let slot = (2 * S, of, 0);
            fault_verdict(&mut restarted, of + 4, slot, Some((Stage::Process, 3 * S)));
            assert!(!restarted.diverged(), "{slot:?}");
        }
        restarted.halt(Stage::Process, 2 * S, Some(CommandId([2; 16])));
        assert!(restarted.advance(9 * S, |_| false, |_| vec![]).is_empty());
        assert_eq!((restarted.fault(), restarted.halts(9 * S)), (None, false));
    }

    // The reducer applied command 2 at 2 S before process faulted at S:
    // processing retries at 2 S, as it would had 2 applied after the fault.
    #[test]
    fn a_fault_behind_the_reducer_retries_where_it_applied_a_command() {
        let mut c = enabled();
        let entry = body(Body::Commands(vec![
            command(1, None, S),
            command(2, None, 2 * S),
        ]));
        c.apply(at(2), Some(&entry)).unwrap();
        c.advance(S, |_| false, |_| vec![]);
        c.advance(2 * S, |_| false, |_| vec![]);
        c.halt(Stage::Process, S, None);
        assert!(c.halts(S) && !c.halts(2 * S));
    }

    #[test]
    fn a_snapshot_enabling_a_digest_the_build_lacks_is_refused() {
        let mut other = Commands::new(
            BTreeMap::from([("cut".into(), [2; 32])]),
            [0; 32],
            Default::default(),
        );
        let err = other.decode(&enabled().encode()).unwrap_err();
        assert_eq!(err.exit_code(), 78);
    }

    // A snapshot carries the instance's config hash and its own format: a
    // joiner of another instance, or a build that reads another format,
    // refuses it before writing anything.
    #[test]
    fn a_snapshot_of_another_config_hash_or_format_is_refused() {
        let snapshot = enabled().encode();
        let mut other = Commands::new(
            BTreeMap::from([("cut".into(), [1; 32])]),
            [9; 32],
            Default::default(),
        );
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

    // A snapshot of an earlier format lacks state this build reads, as
    // format 3's observations end before the restart empty that formed
    // the group, so this build refuses it, exit 78, rather than read it
    // short. The format before this build's is among them, so a new
    // format that reads an earlier one fails here.
    #[test]
    fn a_snapshot_of_an_earlier_format_is_refused() {
        for format in 1..SNAPSHOT_FORMAT {
            let mut earlier = enabled().encode();
            earlier[0] = u8::try_from(format).unwrap();
            let err = known().decode(&earlier).unwrap_err();
            assert!(
                matches!(err, Error::StateUndecodable(_)),
                "{format}: {err:?}"
            );
            assert_eq!(err.exit_code(), 78);
        }
    }

    // The rank orders travel in the snapshot, the one in force at the
    // boundary, every later one and the first of the key, so a joiner ranks
    // as the set does and knows the key at a switch point before them.
    #[test]
    fn a_snapshot_keeps_the_rank_order_in_force_and_later_ones() {
        let mut c = enabled();
        let orders = [
            (vec![1, 2, 3], S / 2),
            (vec![2, 3, 1], S),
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
            [
                (S / 2, vec![1, 2, 3]),
                (2 * S, vec![2, 1, 3]),
                (4 * S, vec![3, 2, 1])
            ]
            .map(|(at, order)| {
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
    // but the engine has not taken out, a full pending set at the floor
    // and an hour ahead, and a fault Void still to take effect for every
    // command of one full set, with the IS-12 values at their bound,
    // encode to at most 1 MiB for every envelope
    // size. The smallest envelopes fill the most slots; larger ones the
    // most bytes.
    #[test]
    fn a_snapshot_a_lead_behind_with_both_caps_full_fits_the_mfdk_state_bound() {
        use crate::admission::{KEY_BYTES, PENDING_BYTES};
        use crate::observe::PROPERTY_BYTES;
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
            // The IS-12 values at their bound.
            for i in 0_u16..1000 {
                let path = vec!["root".to_owned(), format!("worker-{i:05}")];
                let property = (1, 6);
                let value = "1".repeat(100);
                let set = crate::entry::Is12::Set {
                    path,
                    property,
                    value,
                };
                if c.observed
                    .is12(&postcard::to_stdvec(&set).unwrap(), S)
                    .is_err()
                {
                    break;
                }
            }
            // Each Void at its largest encoding.
            for i in 0..passed as u64 {
                c.voids.insert(u64::MAX - i, (u64::MAX, u8::MAX));
            }
            let bytes = c.encode().len() as u64;
            assert!(
                bytes <= crate::store::MFDK_STATE_MAX,
                "{bytes} bytes at {args}"
            );
            largest = largest.max(bytes);
        }
        assert!(
            largest > KEY_BYTES + 2 * PENDING_BYTES + PROPERTY_BYTES as u64 - (16 << 10),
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
        let mut other = Commands::new(
            BTreeMap::from([("cut".into(), [2; 32])]),
            [0; 32],
            Default::default(),
        );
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
