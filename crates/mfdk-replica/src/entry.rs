//! What the log carries: entries, and the envelope each client command
//! travels in.
//!
//! A command reaches one replica, the receiving replica, which turns the
//! request into an [`Envelope`]: a relative time becomes an absolute one
//! there, once, and never again. The leader stamps each envelope with an
//! apply point and appends envelopes in a [`Batch`] as one [`Entry`].
//! An entry is the body of one openraft entry, in postcard.
//!
//! The command's name and digest are fields of their own, and its
//! arguments are bytes, so a replica reads which command an envelope holds
//! without decoding the arguments.

use mfdk_obs::log::{events, log};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{Error, NodeId};

/// The most bytes one envelope encodes to.
pub const MAX_ENVELOPE: usize = 64 << 10;

/// The most bytes one entry encodes to. One envelope at [`MAX_ENVELOPE`]
/// with its stamp always fits, and an entry stays below the bytes one
/// append carries, so every entry replicates. The bound is on the entry,
/// the body of a log record; the record adds its log id and framing.
pub const MAX_ENTRY: usize = 128 << 10;

/// A command's digest: SHA-256 over its declaration.
pub type CommandDigest = [u8; 32];

/// The name of the framework command that cancels another, with the
/// target's [`CommandId`] as its arguments. No declared command can take
/// it, since a declared name holds no `.`. It is under no digest, and
/// admission decides it in log order: it removes its target when the
/// target applies after it, and is refused `too_late` otherwise.
pub const CANCEL: &str = "mfdk.cancel";

/// The prefix of the framework commands that carry an IS-05 PATCH of one
/// NMOS port, `mfdk.is05.sender.<port>` or `mfdk.is05.receiver.<port>`,
/// with JSON arguments `{"params": {..}, "activation": {..} | null}`: the
/// port's staged parameters, resolved by the receiving replica, and the
/// activation as the request wrote it. No declared command can take the
/// name, since a declared name holds no `.`. Each is enabled under
/// [`is05_digest`] like a declared command, so a build without IS-05
/// refuses its entries.
pub const IS05: &str = "mfdk.is05.";

/// The digest the IS-05 command `name` is enabled under.
pub fn is05_digest(name: &str) -> CommandDigest {
    Sha256::digest(format!("mfdk.is05/v1\0{name}")).into()
}

/// The name of the framework command that writes the IS-12 device model,
/// with an [`Is12`] in postcard as its arguments. It is admitted under
/// [`is12_digest`], which a build announces only with IS-12 on, so a set
/// enables it once every member reads it. It applies at its commit and
/// never reaches the function.
pub const IS12: &str = "mfdk.is12";

/// The digest [`IS12`] is admitted under.
pub fn is12_digest() -> CommandDigest {
    Sha256::digest(b"mfdk.is12/1").into()
}

/// A write of the IS-12 device model.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum Is12 {
    /// Sets property `(level, index)` of the object at role path `path`,
    /// from the root, to the JSON `value`. The path stays the object's
    /// across releases; its oid does not.
    Set {
        path: Vec<String>,
        property: (u16, u16),
        value: String,
    },
    /// Resets the counters and messages of the monitor at `path`.
    Reset { path: Vec<String> },
}

/// What every replica needs of a command's declaration to admit and
/// decide it alike. Builds that enable one digest declare it alike, since
/// the digest is over the declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decl {
    /// The JSON Pointers it sets.
    pub keys: Vec<String>,
    /// It sets the values under its keys, rather than stepping them: a
    /// later one voids a late command on an overlapping key.
    pub set: bool,
    /// A scheduled one locks its keys until it applies.
    pub lock: bool,
    /// How far past the stamping floor P its apply point may lie, in ns.
    pub max_ahead: u64,
}

impl Default for Decl {
    /// A `set` with no keys and no lock, 300 s ahead at most.
    fn default() -> Self {
        Decl {
            keys: Vec::new(),
            set: true,
            lock: false,
            max_ahead: 300_000_000_000,
        }
    }
}

/// The declarations by command name.
pub type Decls = std::collections::BTreeMap<String, Decl>;

/// The id of a command's record, which the receiving replica assigns.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommandId(pub [u8; 16]);

/// Who sent a command, as the receiving replica authorised it. The roles
/// are frozen into the entry, so a role change after receipt changes
/// nothing.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Principal {
    pub iss: String,
    pub sub: String,
    pub client_id: String,
    pub roles: Vec<String>,
    pub via: Via,
}

/// The path a command came in on.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Via {
    #[default]
    Http,
    Ws,
    NmosIs05,
    Is12,
    Surface,
    Automation,
    System,
}

/// When a request asks its command to apply.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Requested {
    /// At the earliest instant the set can apply it on every replica.
    Immediate,
    /// At this TAI instant, in ns.
    Absolute(u64),
    /// This many ns after the receiving replica received it.
    Relative(u64),
}

/// When an envelope asks its command to apply. A relative request is
/// absolute here: the receiving replica converted it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
    Immediate,
    Absolute(u64),
}

/// What a request for an instant the set can no longer make gets.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Late {
    /// The earliest instant the set can make, with how late it is.
    #[default]
    Earliest,
    /// A refusal naming the earliest instant.
    Reject,
}

/// A command as the receiving replica gets it from a client.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// The client's idempotency key; a request without one is not
    /// deduplicated.
    pub key: Option<String>,
    pub principal: Principal,
    pub name: String,
    pub digest: CommandDigest,
    /// The arguments, already checked against the command's schema.
    pub args: Vec<u8>,
    pub requested: Requested,
    pub late: Late,
    /// Not applied after this TAI instant, in ns.
    pub expires: Option<u64>,
    /// Admitted although a lock holds what it sets.
    pub preempt: bool,
}

/// The replica that received a command, and its TAI clock then, in ns.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub replica: NodeId,
    pub tai: u64,
}

/// The dedup key of a command: issuer, subject and the client's key, with
/// the hash of the request as sent.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Idem {
    pub iss: String,
    pub sub: String,
    pub key: String,
    /// SHA-256 over the request as sent, a relative time unconverted.
    pub payload: [u8; 32],
}

/// A command as the log carries it. Everything a replica needs to apply
/// it is here; nothing is computed again.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Envelope {
    pub id: CommandId,
    pub idem: Option<Idem>,
    pub principal: Principal,
    pub name: String,
    pub digest: CommandDigest,
    pub args: Vec<u8>,
    pub requested: When,
    pub late: Late,
    pub expires: Option<u64>,
    pub preempt: bool,
    pub received: Receipt,
}

/// A value larger than its bound, which the API answers with 413.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLarge {
    pub bytes: usize,
    pub max: usize,
}

pub(crate) fn size<T: Serialize>(value: &T) -> usize {
    postcard::serialize_with_flavor::<_, _, usize>(value, postcard::ser_flavors::Size::default())
        .expect("every log type encodes")
}

impl Envelope {
    /// The command a [`CANCEL`] envelope cancels.
    pub fn cancels(&self) -> Option<CommandId> {
        if self.name != CANCEL {
            return None;
        }
        Some(CommandId(self.args.as_slice().try_into().ok()?))
    }

    /// The envelope of `request`, received at `receipt` and recorded as
    /// `id`. A relative time becomes `receipt.tai` plus the offset; this is
    /// the only place it is converted. An envelope larger than
    /// [`MAX_ENVELOPE`] is refused.
    ///
    /// ```
    /// use mfdk_replica::entry::{
    ///     CommandId, Envelope, Late, Principal, Receipt, Request, Requested, When,
    /// };
    /// let request = Request {
    ///     key: None,
    ///     principal: Principal::default(),
    ///     name: "cut".into(),
    ///     digest: [0; 32],
    ///     args: vec![],
    ///     requested: Requested::Relative(40_000_000),
    ///     late: Late::Earliest,
    ///     expires: None,
    ///     preempt: false,
    /// };
    /// let receipt = Receipt { replica: 2, tai: 1_000_000_000 };
    /// let envelope = Envelope::receive(request, CommandId([7; 16]), receipt).unwrap();
    /// assert_eq!(envelope.requested, When::Absolute(1_040_000_000));
    /// ```
    pub fn receive(request: Request, id: CommandId, receipt: Receipt) -> Result<Self, TooLarge> {
        let idem = request.key.clone().map(|key| Idem {
            iss: request.principal.iss.clone(),
            sub: request.principal.sub.clone(),
            key,
            payload: payload_hash(&request),
        });
        let requested = match request.requested {
            Requested::Immediate => When::Immediate,
            Requested::Absolute(t) => When::Absolute(t),
            Requested::Relative(offset) => When::Absolute(receipt.tai.saturating_add(offset)),
        };
        let envelope = Envelope {
            id,
            idem,
            principal: request.principal,
            name: request.name,
            digest: request.digest,
            args: request.args,
            requested,
            late: request.late,
            expires: request.expires,
            preempt: request.preempt,
            received: receipt,
        };
        let bytes = size(&envelope);
        if bytes > MAX_ENVELOPE {
            return Err(TooLarge {
                bytes,
                max: MAX_ENVELOPE,
            });
        }
        Ok(envelope)
    }
}

/// The hash of what the client sent: command, arguments and timing, the
/// time as requested.
fn payload_hash(r: &Request) -> [u8; 32] {
    let sent = (
        &r.name,
        &r.digest,
        &r.args,
        &r.requested,
        &r.late,
        &r.expires,
        &r.preempt,
    );
    let bytes = postcard::to_stdvec(&sent).expect("a request encodes");
    Sha256::digest(bytes).into()
}

/// The leader's stamp on one envelope, written once.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    /// The apply point A, TAI ns on the reference grid.
    pub apply_at: u64,
    /// The stamping floor P it was stamped against.
    pub floor: u64,
    /// The lead used, in ns.
    pub lead: u64,
    /// `apply_at` less the requested time, 0 when on time.
    pub late_by: u64,
    pub term: u64,
}

/// One entry of the log.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The leader's estimate E when it stamped, TAI ns.
    pub e_ns: u64,
    /// The stamping floor P it stamped against.
    pub floor_ns: u64,
    pub body: Body,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// Client commands, each with its own apply point.
    Commands(Vec<(Envelope, Stamp)>),
    /// Commands client requests are admitted under from this entry on,
    /// by name, sorted.
    EnableCommands(Vec<(String, CommandDigest)>),
    /// The leader's decision on each command of the entry at log index
    /// `index`, which an engine voter held unresolved, by position.
    Decide { index: u64, verdicts: Vec<Verdict> },
    /// The engine replicas' rank order from `apply_ns` on, best first,
    /// and the compatibility key and versions of the first, the
    /// baseline. A replica of another key computes nothing from then on.
    Baseline {
        order: Vec<NodeId>,
        key: [u8; 32],
        versions: crate::report::Versions,
        apply_ns: u64,
    },
    /// The leader's verdict on unit `unit` of output `output`: the
    /// replicas in `diverged` computed other content, those in `agreed`
    /// the winning hash. With `majority`, the winning hash is a strict
    /// majority of the configured engines, or the set has two, and a
    /// replica named withholds until a resync; without, it withdraws.
    UnitVerdict {
        output: u16,
        unit: u64,
        diverged: Vec<NodeId>,
        agreed: Vec<NodeId>,
        majority: bool,
    },
    /// An observation: the set's timing from `apply_ns` on.
    Timing {
        timing: crate::contact::Timing,
        apply_ns: u64,
    },
    /// An observation: input `input` is read (`live`) or filled from
    /// `apply_ns` on.
    InputLiveness {
        input: u16,
        live: bool,
        apply_ns: u64,
    },
    /// An observation: the least readable history of input `input` over
    /// the engine voters, in ns.
    InputHistory {
        input: u16,
        history_ns: u64,
        apply_ns: u64,
    },
    /// An observation: input `input` reads, from `apply_ns` on, the flow
    /// a strict majority of the engine voters reads, by the digest of its
    /// definition. The definition comes with it only when the leader reads
    /// that flow too; a replica compares the digest with its own flow's.
    InputFlow {
        input: u16,
        digest: u64,
        definition: Option<String>,
        apply_ns: u64,
    },
    /// The leader judged `voter`'s clock off the others' (`out`), or back
    /// within g of them. A voter out counts towards no estimate.
    ClockVerdict { voter: NodeId, out: bool },
    /// A voter departs: it writes until the apply point and withholds
    /// from there.
    Departure(crate::depart::Departure),
    /// The leader's verdict on the command at `slot`, which an engine voter
    /// faulted on in the function's code: voided for a fault in the stage
    /// `void` names, at the apply point A_v it carries, or, with `None`, it
    /// stands and a replica that faulted on it resyncs. The slot's apply
    /// point lets a replica tell whether its own fault spans it. A Void is
    /// an entry with an apply point: a replica its fault halted processes
    /// again from the tick at A_v on, so every such replica resumes at one
    /// tick. A `Decide` restamps or lets stand a Void a replica held
    /// unresolved.
    FaultVerdict {
        slot: crate::timeline::Slot,
        void: Option<(crate::decide::Stage, u64)>,
    },
    /// The first entry of a group a restart empty formed, in place of the
    /// first timing entry: the set's timing from `start_ns` on, the
    /// instant its proposer formed it and why. An engine that knows it by
    /// its start tick, the first tick at or after `start_ns`, resets its
    /// lane there to its function's default state.
    Restart {
        timing: crate::contact::Timing,
        start_ns: u64,
        formed_ns: u64,
        cause: crate::restart::Cause,
    },
    /// The engine at `ordinal`, whose pod address is `pod_ip`, registers
    /// the instance in NMOS from this entry on: its leader, committed
    /// before it registers.
    Registrar { ordinal: u32, pod_ip: String },
    /// What the registrar named at `registrar_at` registered: each
    /// resource's type, id and version, which a successor continues from.
    /// Applied only while that registrar is the one named, so a deposed
    /// registrar's late write changes nothing.
    Registered {
        registrar_at: u64,
        held: Vec<(String, String, String)>,
    },
}

/// What becomes of a command an engine voter held unresolved.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// It applies at its apply point on every replica.
    Stands,
    /// It applies at `apply_ns` instead; restamped for lateness `count`
    /// times so far.
    Restamp { apply_ns: u64, count: u8 },
    /// It never applies.
    Void(Void),
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Void {
    /// `command_late`: it asked to be refused when late, or was restamped
    /// as often as allowed.
    Late,
    /// `superseded`: a later command sets a key overlapping one it sets.
    Superseded,
    /// `activation_late`: it locked what it sets, and the lock was released
    /// before it applied, so a command admitted since may set the same.
    ActivationLate,
    /// `too_late`: a cancel whose target the leader's state no longer
    /// holds, applied there or taken out by another cancel. The cancel
    /// leaves alone, and a target still pending applies.
    TooLate,
}

impl Void {
    /// The reason a refused command's answer and the voided-command count
    /// name.
    pub fn reason(self) -> &'static str {
        match self {
            Void::Late => "command_late",
            Void::Superseded => "superseded",
            Void::ActivationLate => "activation_late",
            Void::TooLate => "too_late",
        }
    }
}

impl Body {
    /// The earliest apply point the body carries, if any.
    pub fn apply_min(&self) -> Option<u64> {
        match self {
            // An IS-12 write applies at its commit, at no tick.
            Body::Commands(commands) => (commands.iter())
                .filter(|(e, _)| e.name != IS12)
                .map(|(_, s)| s.apply_at)
                .min(),
            Body::EnableCommands(_) => None,
            Body::Decide { verdicts, .. } => verdicts
                .iter()
                .filter_map(|v| match v {
                    Verdict::Restamp { apply_ns, .. } => Some(*apply_ns),
                    _ => None,
                })
                .min(),
            Body::Baseline { apply_ns, .. } => Some(*apply_ns),
            Body::UnitVerdict { .. }
            | Body::ClockVerdict { .. }
            | Body::Registrar { .. }
            | Body::Registered { .. } => None,
            Body::FaultVerdict { void, .. } => void.map(|(_, apply_ns)| apply_ns),
            Body::Departure(d) => Some(d.apply_ns),
            Body::Restart { start_ns, .. } => Some(*start_ns),
            Body::Timing { apply_ns, .. }
            | Body::InputLiveness { apply_ns, .. }
            | Body::InputHistory { apply_ns, .. }
            | Body::InputFlow { apply_ns, .. } => Some(*apply_ns),
        }
    }

    /// Whether it is a decision that moves or drops a command.
    pub fn takes_back(&self) -> bool {
        match self {
            Body::Decide { verdicts, .. } => verdicts.iter().any(|v| *v != Verdict::Stands),
            Body::FaultVerdict { void, .. } => void.is_some(),
            _ => false,
        }
    }

    /// The earliest apply point of a body that changes what a tick
    /// computes, with the timing it changes to for a timing entry. A
    /// departure changes no tick's content, so no tick waits on its
    /// commit.
    pub fn change_at(&self) -> Option<(u64, Option<crate::contact::Timing>)> {
        let raise = match self {
            Body::Timing { timing, .. } | Body::Restart { timing, .. } => Some(*timing),
            Body::Departure(_) => return None,
            _ => None,
        };
        Some((self.apply_min()?, raise))
    }
}

impl Entry {
    /// The entry in postcard, refused above [`MAX_ENTRY`].
    pub fn encode(&self) -> Result<Vec<u8>, TooLarge> {
        let bytes = postcard::to_stdvec(self).expect("an entry encodes");
        if bytes.len() > MAX_ENTRY {
            return Err(TooLarge {
                bytes: bytes.len(),
                max: MAX_ENTRY,
            });
        }
        Ok(bytes)
    }

    /// [`Entry::encode`], with a line for one it refuses, which is then not
    /// written to the log.
    pub fn encoded(&self) -> Option<Vec<u8>> {
        let refused = |e: &TooLarge| {
            log(
                events::REPLICA_ENTRY_REFUSED,
                "an entry is larger than the log takes and is not written",
                json!({"bytes": e.bytes, "max": e.max}),
            );
        };
        self.encode().inspect_err(refused).ok()
    }

    /// The entry an openraft entry's body holds.
    pub fn decode(body: &[u8]) -> Result<Entry, Error> {
        postcard::from_bytes(body).map_err(|e| Error::EntryUndecodable(e.to_string()))
    }
}

/// The bytes an entry adds around its commands at most: two u64 varints,
/// the body's tag and the list's length.
const ENTRY_HEAD: usize = 10 + 10 + 1 + 5;

/// Commands the leader collects into one entry. The batch closes before
/// the next envelope would take the entry past [`MAX_ENTRY`].
pub struct Batch {
    e_ns: u64,
    floor_ns: u64,
    commands: Vec<(Envelope, Stamp)>,
    bytes: usize,
}

impl Batch {
    pub fn new(e_ns: u64, floor_ns: u64) -> Batch {
        Batch {
            e_ns,
            floor_ns,
            commands: Vec::new(),
            bytes: ENTRY_HEAD,
        }
    }

    /// Adds a command, or hands it back when it would not fit; an empty
    /// batch takes any envelope [`Envelope::receive`] made.
    pub fn push(&mut self, envelope: Envelope, stamp: Stamp) -> Result<(), Box<(Envelope, Stamp)>> {
        let item = (envelope, stamp);
        let bytes = size(&item);
        if self.bytes + bytes > MAX_ENTRY {
            return Err(Box::new(item));
        }
        self.bytes += bytes;
        self.commands.push(item);
        Ok(())
    }

    /// Whether `envelope` with `stamp` fits beside the commands taken.
    pub fn fits(&self, envelope: &Envelope, stamp: &Stamp) -> bool {
        self.bytes + size(&(envelope, stamp)) <= MAX_ENTRY
    }

    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    pub fn finish(self) -> Entry {
        Entry {
            e_ns: self.e_ns,
            floor_ns: self.floor_ns,
            body: Body::Commands(self.commands),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(args: usize, requested: Requested) -> Request {
        Request {
            key: Some("k1".into()),
            principal: Principal {
                iss: "https://idp.example.com".into(),
                sub: "operator-1".into(),
                ..Principal::default()
            },
            name: "cut".into(),
            digest: [3; 32],
            args: vec![0x55; args],
            requested,
            late: Late::Earliest,
            expires: None,
            preempt: false,
        }
    }

    const AT: Receipt = Receipt {
        replica: 2,
        tai: 5_000_000_000,
    };

    fn envelope(args: usize) -> Envelope {
        Envelope::receive(request(args, Requested::Immediate), CommandId([1; 16]), AT).unwrap()
    }

    const STAMP: Stamp = Stamp {
        apply_at: u64::MAX,
        floor: u64::MAX,
        lead: u64::MAX,
        late_by: u64::MAX,
        term: u64::MAX,
    };

    #[test]
    fn a_relative_time_is_made_absolute_at_receipt_and_hashed_as_sent() {
        let sent = request(4, Requested::Relative(30_000_000));
        let e = Envelope::receive(sent.clone(), CommandId([1; 16]), AT).unwrap();
        assert_eq!(e.requested, When::Absolute(5_030_000_000));
        // The same request received later by another replica is the same
        // payload; an absolute request for the converted instant is not.
        let later = Receipt {
            replica: 3,
            tai: 9_000_000_000,
        };
        let resent = Envelope::receive(sent, CommandId([2; 16]), later).unwrap();
        assert_eq!(resent.idem, e.idem);
        let absolute = request(4, Requested::Absolute(5_030_000_000));
        let other = Envelope::receive(absolute, CommandId([1; 16]), AT).unwrap();
        assert_ne!(other.idem.unwrap().payload, e.idem.unwrap().payload);
    }

    #[test]
    fn the_dedup_key_takes_issuer_subject_and_client_key_only() {
        let mut r = request(4, Requested::Immediate);
        r.principal.client_id = "panel".into();
        r.principal.roles = vec!["operator".into()];
        let e = Envelope::receive(r, CommandId([1; 16]), AT).unwrap();
        let idem = e.idem.unwrap();
        assert_eq!(
            (idem.iss.as_str(), idem.sub.as_str(), idem.key.as_str()),
            ("https://idp.example.com", "operator-1", "k1")
        );
        let mut unkeyed = request(4, Requested::Immediate);
        unkeyed.key = None;
        let e = Envelope::receive(unkeyed, CommandId([1; 16]), AT).unwrap();
        assert_eq!(e.idem, None);
    }

    #[test]
    fn an_envelope_past_64_kib_is_refused() {
        let fits = (0..MAX_ENVELOPE)
            .rev()
            .find(|&n| size(&envelope_unchecked(n)) <= MAX_ENVELOPE)
            .unwrap();
        assert_eq!(size(&envelope(fits)), MAX_ENVELOPE);
        let err = Envelope::receive(
            request(fits + 1, Requested::Immediate),
            CommandId([1; 16]),
            AT,
        )
        .unwrap_err();
        assert_eq!(err.max, MAX_ENVELOPE);
        assert!(err.bytes > MAX_ENVELOPE);
    }

    fn envelope_unchecked(args: usize) -> Envelope {
        let mut e = envelope(0);
        e.args = vec![0x55; args];
        e
    }

    #[test]
    fn one_envelope_at_its_bound_with_a_stamp_always_fits_an_entry() {
        let largest = (0..MAX_ENVELOPE)
            .rev()
            .map(envelope_unchecked)
            .find(|e| size(e) <= MAX_ENVELOPE)
            .unwrap();
        let mut batch = Batch::new(u64::MAX, u64::MAX);
        batch.push(largest.clone(), STAMP).unwrap();
        // A second one does not fit beside it.
        assert!(batch.push(largest, STAMP).is_err());
        let entry = batch.finish();
        let bytes = entry.encode().unwrap();
        assert!(bytes.len() <= MAX_ENTRY);
        assert_eq!(Entry::decode(&bytes).unwrap(), entry);
    }

    #[test]
    fn a_batch_closes_before_the_entry_would_pass_its_bound() {
        let mut batch = Batch::new(u64::MAX, u64::MAX);
        let mut n = 0;
        while batch.push(envelope(1000), STAMP).is_ok() {
            n += 1;
        }
        let bytes = batch.finish().encode().unwrap();
        let one = size(&(envelope(1000), STAMP));
        assert!(bytes.len() <= MAX_ENTRY);
        assert!(bytes.len() + one > MAX_ENTRY, "{n} commands left room");
    }

    #[test]
    fn an_entry_past_its_bound_is_refused() {
        let commands = (0..3)
            .map(|_| (envelope_unchecked(50_000), STAMP))
            .collect();
        let entry = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::Commands(commands),
        };
        assert_eq!(entry.encode().unwrap_err().max, MAX_ENTRY);
    }

    // The NMOS entries are the last variants, so an older build reads
    // every earlier entry as before and refuses these, exit 78, as it
    // refuses a variant past the last it knows.
    #[test]
    fn the_nmos_entries_round_trip_and_a_later_variant_is_refused() {
        let held = vec![("node".into(), "n".into(), "5:1".into())];
        for body in [
            Body::Registrar {
                ordinal: 1,
                pod_ip: "10.0.0.1".into(),
            },
            Body::Registered {
                registrar_at: 5,
                held,
            },
        ] {
            let entry = Entry {
                e_ns: 0,
                floor_ns: 0,
                body,
            };
            let bytes = entry.encode().unwrap();
            assert_eq!(Entry::decode(&bytes).unwrap(), entry);
        }
        let mut later = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::Registered {
                registrar_at: 0,
                held: Vec::new(),
            },
        }
        .encode()
        .unwrap();
        later[2] += 1;
        let err = Entry::decode(&later).unwrap_err();
        assert!(matches!(err, Error::EntryUndecodable(_)));
        assert_eq!(err.exit_code(), 78);
    }

    #[test]
    fn a_body_that_does_not_decode_is_refused_with_exit_78() {
        let err = Entry::decode(&[1, 2, 9, 9]).unwrap_err();
        assert!(matches!(err, Error::EntryUndecodable(_)));
        assert_eq!(err.exit_code(), 78);
    }
}
