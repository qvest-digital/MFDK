//! A lockstep or 2 + W replica's control plane: its store, log, peer
//! channels and contact exchange, the leader's turn that forms the set,
//! the leader's namings and decisions, and the fence its lane commits
//! through.
//!
//! ```text
//! store (bound to the config hash, exit 78 on another)
//!   -> log, peer channels, contact exchange (Engine)
//! slot 0, empty store, bootstrap marker created: initialises the set alone
//! every other voter, slot 0 finding the marker or holding a restart
//!   ballot included: waits to be added
//! leader, every 100 ms: the first timing entry, every peer a learner,
//!                       promotions by membership::next of learners that
//!                       report the set's config hash, a committed joint
//!                       configuration completed to its new half
//! leader thread, every 100 ms, once an entry of the leader's term
//!   committed: a baseline when the rank order or the key changes, a
//!   decision for each entry an engine holds unresolved
//! tick thread: ContactFence --ring--> Decider (fence thread)
//!              ContactFence <--ring-- withhold::step per output on the
//!                                     contact core, the tick's end
//!                                     recorded as processed
//! scheduler:   Watch --ClockSteps--> Decider: Contact::clock_step before
//!                                    the next tick is decided
//! store refused a write: emptied when full, exit 70; else its code
//! SIGTERM: depart::begin classifies, depart::drive steps the Drain;
//!          the leader stamps each Departure the gate passes, and
//!          removes voters whose scale-in Departure committed
//! ```
//!
//! Its peers come from the environment, keyed by node id, until the
//! contact exchange is keyed by slot:
//!
//! ```text
//! MFDK_CLUSTER_ID      the instance's cluster id
//! MFDK_STORE           the store directory, an in-memory emptyDir
//! MFDK_PEER_LISTEN     address of the log's listener
//! MFDK_CONTACT_LISTEN  address of the contact listener
//! MFDK_PEERS           <slot>=<log address>/<contact address> of every
//!                      other voter, comma separated: an engine by its
//!                      ordinal, the witness as `w`
//! MFDK_PEER_CA         directory of the instance CA: ca.crt and ca.key
//! MFDK_PEER_HOST       this voter's host name, which its leaf names and its
//!                      peers dial its log at
//! ```

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, Thread};
use std::time::Duration;

use mfdk_api::digest;
use mfdk_describe::timing::{ORDERED_NS, SKEW_NS};
use mfdk_mxl::flow::{lateness, ordered_merge};
use mfdk_obs::log::{self, events};
use mfdk_replica::admission::to_enable;
use mfdk_replica::baseline::{PAGE, Splice, revision_digest};
use mfdk_replica::contact::{Contact, LEAST_WINDOW, Tick, Timing};
use mfdk_replica::decide::Stage;
use mfdk_replica::depart::{self, Drain, Set, Step};
use mfdk_replica::entry::{Body, CommandDigest, Entry, Envelope};
use mfdk_replica::exchange::{Exchange, Latest, tai_now};
use mfdk_replica::join::{Core, CoreRequest, Failed, Replay};
use mfdk_replica::kube::{Found, Kube, Marker, Memory, Remedy, Starting};
use mfdk_replica::leader::{Forward, Leader, Passes};
use mfdk_replica::membership::{self, Learner};
use mfdk_replica::net::{CoreCall, Endpoint, Epochs, Network, Refusal, serve};
use mfdk_replica::observe::{Floor, Requirement, Timings, derive as timing_for, margin_floor};
use mfdk_replica::pki;
use mfdk_replica::rejoin::Rejoin;
use mfdk_replica::report::{Fault, Role, UnitRecord};
use mfdk_replica::restart::Cause;
use mfdk_replica::stamp::Lead;
use mfdk_replica::state::{State, StateMachine};
use mfdk_replica::store::{Store, store_bound};
use mfdk_replica::timeline::{self, Commands};
use mfdk_replica::verify;
use mfdk_replica::wire::{Hello, Seat, WIRE};
use mfdk_replica::withhold::{self, Computed, Decision, Unit};
use mfdk_replica::{Error, Member, NodeId, Peer, Raft, node_id, peers, tls_provider};
use mfdk_rt::clock::ClockSteps;
use mfdk_rt::fault::{self, Record, Recorded};
use mfdk_rt::halt::{HaltView, Halts};
use mfdk_rt::lane::{Content, Fence, Held, InputSpec, POLL_NS, continuous_rate};
use mfdk_rt::ring::{Consumer, Producer, ring};
use mfdk_rt::schedule::Schedule;
use mfdk_time::{IndexMath, Rate, starting_window};
use openraft::{EntryPayload, LogId, RaftLogReader, RaftMetrics, ServerState};
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{self, UnboundedReceiver};

pub mod api;
mod view;

use crate::bounds::{self, Checks};
use crate::catch::{Applied, Catch, Payload};
use crate::exit::Exit;
use crate::on_air::OnAir;
use crate::start;
use crate::verifier::Shadow;

/// How often the leader's remedy reads the API, and how long a pod a
/// revert left behind stays not ready before it deletes it
/// ([`Replica::remedy`]).
pub const REMEDY: (Duration, Duration) = (
    Duration::from_secs(5),
    Duration::from_nanos(mfdk_replica::kube::T_DEL),
);
/// How often the leader reads the revision a roll moves the engines to,
/// while their keys differ.
const TARGET: Duration = Duration::from_millis(500);

/// The clock guard g a descriptor declares by default.
pub const G_NS: u64 = mfdk_describe::timing::GUARD_NS;
/// How often the leader takes its turn, and the longest a turn waits on
/// one write.
const TURN: Duration = Duration::from_millis(100);
pub(crate) const J_W: u64 = mfdk_describe::timing::WRITE_JITTER_NS;
/// The ticks, the answers and the shadow units in flight between a lane's
/// fence and its decider.
const IN_FLIGHT: usize = 64;

/// The timing a set starts with: w from [`starting_window`], g from the
/// descriptor, the margin `m`, at tick period `tau`. It is the first timing
/// entry the leader enters, and what the contact core and the schedule hold
/// before. `None` where the tick leaves less than [`LEAST_WINDOW`].
pub fn floor(descriptor: &Value, m: u64, tau: u64, video: bool) -> Option<Timing> {
    let (w, g) = (starting_window(tau, !video), guard(descriptor));
    timing_for(Requirement { w, g, m }, tau, video).filter(|t| t.w >= LEAST_WINDOW)
}

/// The margin input `spec` requires reading a committed flow of
/// definition `def`. Where the definition carries the upstream's write
/// lateness W_U, the floor is `W_U + 2g + J_w + 2 ms + Tol` at the clock
/// guard `g`. Tol is the tolerance of an ordered merge, [`ORDERED_NS`],
/// and 0 only where the definition says the upstream is not merged in order. The mirror and
/// merge publish latencies are the upstream's to cover in the raise
/// allowance its W carries. Otherwise it is the declared or configured floor,
/// else the default. Either is less the input's content offset. A
/// continuous input is read at its flow's rate, so
/// without a definition it requires none; the set's starting margin
/// counts it where its flow was there.
pub fn input_floor(
    spec: &InputSpec,
    def: Option<&str>,
    (rate, block): (Rate, u64),
    g: u64,
) -> Floor {
    let at = match spec.format.discrete() {
        true => Some(spec.rate),
        false => def.and_then(|d| continuous_rate(d, rate, block).ok()),
    };
    let Some(at) = at else {
        return Floor::default();
    };
    match def.and_then(lateness) {
        Some((w, _)) => {
            let tolerance = match def.is_some_and(ordered_merge) {
                true => ORDERED_NS,
                false => 0,
            };
            let m = margin_floor(w, tolerance, g, J_W).unwrap_or(u64::MAX);
            Floor {
                m: m.saturating_sub(crate::arrivals::span_ns(spec.offset, at)),
                tagged: true,
            }
        }
        None => Floor {
            m: spec.margin(at),
            tagged: false,
        },
    }
}

pub use mfdk_describe::timing::guard;

/// The commands a replica runs: shared between the log, which applies
/// committed entries to them, and the reducer thread, which takes them
/// out as their apply points pass.
#[derive(Clone)]
pub struct Live(Arc<Mutex<Commands>>, Arc<Mutex<Fingerprints>>, Arc<OnAir>);

// Only ticks that applied commands take space. An older unit outside
// the retained range has no reliable fingerprint and is skipped.
#[derive(Default)]
struct Fingerprints {
    first: u64,
    entries: VecDeque<(u64, u64)>,
}

impl Fingerprints {
    fn remember(&mut self, tick: u64, digest: u64) {
        if self.entries.len() == mfdk_rt::params::PENDING {
            self.first = self.entries.pop_front().unwrap().0 + 1;
        }
        self.entries.push_back((tick, digest));
    }

    fn at(&self, tick: u64) -> Option<u64> {
        (tick >= self.first).then(|| {
            self.entries
                .binary_search_by_key(&tick, |e| e.0)
                .map_or(0, |i| self.entries[i].1)
        })
    }
}

impl Live {
    pub(crate) fn new(commands: Commands) -> Live {
        Live(
            Arc::new(Mutex::new(commands)),
            Arc::default(),
            Arc::default(),
        )
    }

    fn kept(&self) -> MutexGuard<'_, Fingerprints> {
        self.1.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn remember(&self, tick: u64, digest: u64) {
        if digest != 0 {
            self.kept().remember(tick, digest);
        }
    }

    pub(crate) fn verify(
        &self,
        tick: u64,
        verifier: &mut crate::verifier::Verifier<'_, '_, impl IndexMath>,
        record: impl FnMut(UnitRecord),
    ) -> bool {
        let Some(fingerprint) = self.fingerprint(tick) else {
            return false;
        };
        verifier.committed_with(tick, fingerprint, record);
        true
    }

    fn shadow(&self, tick: u64, whole_second: bool) -> Answer {
        match self.fingerprint(tick) {
            Some(fingerprint) => Answer::Shadow {
                fingerprint,
                whole_second,
            },
            None => Answer::Withhold,
        }
    }

    fn fingerprint(&self, tick: u64) -> Option<u64> {
        self.kept().at(tick)
    }

    pub(crate) fn get(&self) -> MutexGuard<'_, Commands> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How far the outputs are on air, for the requests that wait for it.
    pub fn on_air(&self) -> &OnAir {
        &self.2
    }

    /// The timeline itself, which the reducer locks only to take commands
    /// out and to record what they led to.
    pub fn timeline(&self) -> &Mutex<Commands> {
        &self.0
    }
}

impl State for Live {
    fn apply(&mut self, log_id: LogId<NodeId>, body: Option<&[u8]>) -> Result<(), Error> {
        self.get().apply(log_id, body)
    }

    fn encode(&self) -> Vec<u8> {
        self.get().encode()
    }

    fn decode(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.get().decode(bytes)
    }

    fn install(&mut self, bytes: &[u8], last: Option<LogId<NodeId>>) -> Result<(), Error> {
        self.get().install(bytes, last)
    }
}

/// What a replica's log, contact and reducer start from.
pub struct Setup<'a> {
    pub replica: &'a start::Replica,
    pub descriptor: &'a Value,
    /// The timing the contact core holds until the log gives one, where
    /// this start does not initialise the set.
    pub timing: Timing,
    /// The set's starting values, from a read of its inputs: run once,
    /// where this start initialises the set ([`Replica::start`]).
    pub first_read: Box<dyn FnOnce() -> Result<Starting, Exit> + 'a>,
    /// The instance's write-ahead, ns: how far ahead of the clock its
    /// domains may write.
    pub ahead_ns: u64,
    /// The inputs an output takes its geometry from.
    pub followed: Vec<u16>,
    /// The IS-05 commands of the NMOS ports.
    pub is05: Vec<String>,
    /// Who sends a request to the command API; with `MFDK_API_LISTEN`
    /// set, the API takes requests only from whom it establishes.
    pub authenticate: mfdk_api::Authenticate,
    /// The function's own UI, with its policy.
    pub ui: Option<(mfdk_describe::describe::Ui, Option<String>)>,
    /// What the API's view holds beside the state.
    pub fixed: api::Fixed,
    /// The leader's observer of raises from the set's starting
    /// requirement and the configured raise allowance.
    pub timings: Observer,
    /// The checks the set started with, which bound every raise of w and
    /// g and hold this engine's readiness ([`Replica::start_check`]).
    pub checks: Checks,
    /// The margin an input's committed flow requires, from the flow's
    /// definition where the entry carried one: the leader raises M to it
    /// and lowers M no further.
    pub floor: InputFloor,
}

/// The margin input `input` requires reading a committed flow of
/// definition `def`, `None` for an entry that carried its digest alone.
pub type InputFloor = Box<dyn Fn(u16, Option<&str>) -> Floor + Send + Sync>;

/// The set's starting values as the bootstrap marker gave them, or why
/// it gave none: read at start, and again by [`read_again`] until it
/// gives them.
type Marked = Arc<Mutex<Result<Starting, Unmarked>>>;

/// A read of the inputs that a `Restart` this replica leads asks for
/// where it finds no bootstrap marker: `None` until it asks, then the
/// read once the supervisor gave one ([`Replica::read_inputs`]).
type Asked = Arc<Mutex<Option<Option<Starting>>>>;

/// The bootstrap marker's create, carrying the set's starting values:
/// whether it created it.
type Claim = std::pin::Pin<Box<dyn Future<Output = std::io::Result<bool>> + Send>>;

/// Slot 0 at a first start, its first read done: the marker's create and
/// the voter the set is initialised with, once [`Form::boot`] lets it.
struct Boot {
    claim: Claim,
    alone: BTreeMap<NodeId, Member>,
}

#[derive(Debug, PartialEq)]
enum FirstStart {
    Wait,
    Initialise,
    Rejoin(&'static str, &'static str),
}

// Only poll the marker create once every slot has ruled out a live set.
async fn first_start(
    record: &mfdk_replica::store::RestartRecord,
    epochs: &Epochs,
    grouped: bool,
    all_heard: bool,
    claim: &mut Claim,
) -> Result<FirstStart, Exit> {
    use FirstStart::*;
    let group = Rejoin("group", "slot 0 heard a group epoch at its first start");
    Ok(if record.heard_group > 0 || epochs.group().is_some() {
        group
    } else if record.vote.is_some() {
        Rejoin("vote", "slot 0 holds a vote and waits for a proposal")
    } else if grouped || !all_heard {
        // A report may arrive after the restart rules ran. Give the
        // next period a turn to persist the group epoch before exit.
        Wait
    } else if !claim
        .await
        .map_err(|e| Exit::error(format!("bootstrap marker: {e}")))?
    {
        Rejoin("marker", "slot 0 found the bootstrap marker present")
    } else {
        // A peer call may have established the group during the create.
        let epoch = mfdk_replica::epoch_above(record.heard, mfdk_replica::draw());
        if epochs.try_start(epoch).map_err(exit)? {
            Initialise
        } else {
            group
        }
    })
}

/// Why a read of the bootstrap marker gave no starting values.
#[derive(Clone, Debug, PartialEq)]
enum Unmarked {
    /// The API did not answer the read, or refused it.
    Unread(String),
    /// The marker is absent.
    Absent,
    /// The marker carries none.
    Without,
}

impl std::fmt::Display for Unmarked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unmarked::Unread(e) => f.write_str(e),
            Unmarked::Absent => f.write_str("it is absent"),
            Unmarked::Without => f.write_str("it carries no starting timing"),
        }
    }
}

/// The leader's observer of raises from a set's starting requirement.
pub type Observer = Box<dyn Fn(Requirement) -> Timings + Send + Sync>;

/// How often the bootstrap marker is read again while it gives no
/// starting values.
const MARKER_RETRY: Duration = Duration::from_secs(2);

/// The set's starting values a read of the bootstrap marker gave, or why
/// it gave none.
fn given(read: std::io::Result<Found>) -> Result<Starting, Unmarked> {
    match read {
        Ok(Found::Present(Some(s))) => Ok(s),
        Ok(Found::Present(None)) => Err(Unmarked::Without),
        Ok(Found::Absent) => Err(Unmarked::Absent),
        Err(e) => Err(Unmarked::Unread(e.to_string())),
    }
}

/// Reads the bootstrap marker again [`MARKER_RETRY`] after each read until
/// it gives the set's starting values, on the replica's runtime: a read
/// the API does not answer, which ends at the request timeout, holds
/// neither the supervisor nor the leader's turn, which take what it last
/// found.
async fn read_again(marker: Arc<impl Marker>, marked: Marked) {
    loop {
        tokio::time::sleep(MARKER_RETRY).await;
        let read = given(marker.read().await);
        let done = read.is_ok();
        *marked.lock().unwrap_or_else(|e| e.into_inner()) = read;
        if done {
            return;
        }
    }
}

/// The API of the pod `var` describes, `None` outside a cluster.
fn kube_from_env(var: impl Fn(&str) -> Option<String>) -> Result<Option<Kube>, String> {
    Kube::from_env(var, tls_provider())
}

/// A singleton's starting values, and whether this is its first start,
/// the one that found no marker. A replacement takes those of the
/// bootstrap marker the first start created and reads no input; the first
/// start runs `first_read` and creates the marker carrying its values, and
/// a start that found a marker without values runs `first_read` alone. A
/// marker that does not answer ends the start with exit 1, as a read of
/// the inputs in its place could take other values. Outside a cluster no
/// marker survives the process, so every start reads.
pub fn singleton_starting(
    first_read: impl FnOnce() -> Result<Starting, Exit>,
    var: impl Fn(&str) -> Option<String>,
) -> Result<(Starting, bool), Exit> {
    match kube_from_env(var).map_err(Exit::refused)? {
        Some(kube) => singleton_starting_on(kube, first_read),
        None => Ok((first_read()?, true)),
    }
}

/// As [`singleton_starting`], on the bootstrap marker `marker`.
fn singleton_starting_on(
    marker: impl Marker,
    first_read: impl FnOnce() -> Result<Starting, Exit>,
) -> Result<(Starting, bool), Exit> {
    let marked = |e: String| Exit::error(format!("bootstrap marker: {e}"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Exit::error(format!("marker runtime: {e}")))?;
    let found = runtime
        .block_on(marker.read())
        .map_err(|e| marked(e.to_string()))?;
    if let Found::Present(Some(s)) = found {
        return Ok((s, false));
    }
    let s = first_read()?;
    let claim = || runtime.block_on(marker.claim(&s));
    match found == Found::Absent && !claim().map_err(|e| marked(e.to_string()))? {
        // Another start created it meanwhile: its values hold.
        true => Ok((
            given(runtime.block_on(marker.read())).map_err(|e| marked(e.to_string()))?,
            true,
        )),
        // A marker without values, which only one written by hand is,
        // still makes this a later start, as for slot 0; it stays as it is.
        false => Ok((s, found == Found::Absent)),
    }
}

/// The exit of a replica error: its own code and message.
pub(crate) fn exit(e: Error) -> Exit {
    Exit::new(e.exit_code(), e.to_string())
}

/// A running replica's control plane.
pub struct Replica {
    /// Takes IS-12 writes to the log, with the command API served.
    pub is12: Option<api::Is12Submit>,
    pub id: NodeId,
    /// Its slot in the set.
    pub slot: u32,
    pub raft: Raft,
    pub store: Store,
    pub exchange: Arc<Exchange>,
    pub commands: Live,
    /// What the arrival observer last saw of each input, in the lane's
    /// order: the `own` definition an `InputFlow` this replica leads
    /// carries, and that it judges.
    pub seen: Mutex<Vec<crate::arrivals::Seen>>,
    /// Whether the function's state is the set's. False on an engine of
    /// an `unbounded` component that did not start the set: it has no
    /// state of the set's, so it withholds every tick until a join hands
    /// it over on the tick thread, which sets it.
    pub built: Arc<AtomicBool>,
    /// Whether this start may be the set's first: a store empty at the
    /// start, and for slot 0 the bootstrap marker absent. Only a first
    /// start waits for its followed inputs before it is ready.
    pub(crate) first_start: bool,
    checks: Checks,
    /// Slot 0 awaiting the first start on a fresh store.
    pub starts: bool,
    /// The set's starting values: from its first read, else the
    /// bootstrap marker.
    marked: Marked,
    asked: Asked,
    /// Slot 0 on an empty store that found the bootstrap marker or holds
    /// a restart ballot or a group epoch heard: the set started before, so
    /// it does not start it again and waits, in no configuration and so
    /// withholding every tick unless it is added, for restart empty.
    pub emptied: bool,
    /// Its place in the set for a departure: an engine, at 2 + W or not,
    /// the grace of its pod and the set's skew budget. Its drain is the
    /// longest; the lane's outputs give their own.
    pub departure: Set,
    /// Ticks the contact core committed after the lane withheld them, so
    /// their member flows hold INVALID: the fence took each answer once it
    /// had moved on to a later tick, or the decider dropped the tick at its
    /// last instant with an output committed.
    pub committed_late: Arc<AtomicU64>,
    /// One past the newest tick withheld on every output, where on any,
    /// for this replica's key alone ([`withhold::for_key_alone`]); 0
    /// before one.
    pub keyed: Arc<AtomicU64>,
    /// The digest of the revision a roll moves the engines to, for the
    /// namings of this replica's lead ([`follow_target`]).
    target: Arc<Mutex<Option<u64>>>,
    /// Raises the leader entered only up to the allowance, `margin_ceiling`:
    /// counted once each time the requirement first exceeds it.
    pub raise_refused: Arc<AtomicU64>,
    /// Whether the requirement the leader last observed exceeds the
    /// allowance.
    pub raise_capped: Arc<AtomicBool>,
    /// The fault record beside the store, which a fatal signal in the
    /// function's code writes before the process exits.
    pub record: &'static Record,
    /// The fault the record held at start: the reducer halts the restarted
    /// state on it, and the decider clears the record once a tick at or
    /// after it is processed.
    pub recorded: Option<Recorded>,
    refusals: Mutex<UnboundedReceiver<Refusal>>,
    /// The exit an act of the restart rules stopped the replica with.
    rejoined: Arc<Mutex<Option<Exit>>>,
    endpoint: Endpoint,
    /// A class-3 joiner's way to its donor.
    network: Network,
    peers: Vec<Peer>,
    /// The command digests this build knows, and the instance's config
    /// hash: a replay's empty command log.
    known: BTreeMap<String, CommandDigest>,
    config_hash: [u8; 32],
    runtime: Runtime,
    /// The keys each command writes, by name, from the descriptor.
    keys: BTreeMap<String, Vec<String>>,
    /// The leader's write path and the term it leads in, built anew in
    /// each term this replica leads.
    leader: Mutex<Option<(u64, Leader)>>,
    /// The commands queued for the leader's turn.
    intake: api::Intake,
    /// The IS-05 command of each input, in the lane's order.
    receivers: Vec<String>,
    /// Where the command API listens, with `MFDK_API_LISTEN` set.
    pub api: Option<std::net::SocketAddr>,
    /// The command API's backend, with `MFDK_API_LISTEN` set.
    pub path: Option<api::Path>,
}

/// The slots of the voters among `own` and the `peers` heard. The
/// configuration of the own log, `named`, names them: an engine back on an
/// empty store is none until the group takes it in, also once a peer's vote
/// request or entries reached it. Without a log, a peer counts that its own
/// log names, or every slot while no peer holds a log.
fn heard_voters(
    named: &[NodeId],
    own: (String, NodeId),
    peers: BTreeMap<String, Latest>,
) -> Vec<String> {
    let grouped = |l: &Latest| l.standing.group_epoch.is_some();
    let first = named.is_empty() && !peers.values().any(grouped);
    let counts = |node, voter| match named.is_empty() {
        true => voter || first,
        false => named.contains(&node),
    };
    let mut heard: Vec<String> = peers
        .into_iter()
        .filter(|(_, l)| counts(l.node, l.voter))
        .map(|(slot, _)| slot)
        .chain(counts(own.1, false).then_some(own.0))
        .collect();
    heard.sort();
    heard
}

impl Replica {
    /// The slots of the [voters it hears](heard_voters), and how many a
    /// majority of the set needs.
    pub(crate) fn voters_heard(&self) -> (Vec<String>, usize) {
        let m = self.raft.metrics().borrow().clone();
        let named: Vec<NodeId> = m.membership_config.membership().voter_ids().collect();
        let own = (self.slot.to_string(), self.id);
        let heard = heard_voters(&named, own, self.exchange.latest());
        (heard, self.peers.len().div_ceil(2) + 1)
    }

    /// Its current Raft term.
    pub fn term(&self) -> u64 {
        self.raft.metrics().borrow().current_term
    }

    /// Whether it leads within its quorum lease, as the NMOS registrar
    /// does, with an entry of its term committed and applied as the
    /// leader's turn requires: every registrar or registration an earlier
    /// leader got committed is then in its state.
    pub fn leads(&self) -> bool {
        let m = self.raft.metrics().borrow().clone();
        let applied = m.last_applied.map(|a| a.index);
        let caught_up = self.exchange.with(|c, _| {
            c.last_committed().is_some_and(|l| {
                l.leader_id.term == m.current_term && applied.is_some_and(|a| a >= l.index)
            })
        });
        m.state == ServerState::Leader && self.exchange.may_lead() && caught_up
    }

    /// Commits a control entry stamped now; false if it did not commit
    /// within a turn, as when it no longer leads.
    pub fn commit(&self, body: Body) -> bool {
        let now = tai_now();
        let entry = Entry {
            e_ns: now,
            floor_ns: now,
            body,
        };
        let Some(bytes) = entry.encoded() else {
            return false;
        };
        let write = async { tokio::time::timeout(TURN, self.raft.client_write(bytes)).await };
        matches!(self.runtime.block_on(write), Ok(Ok(_)))
    }

    /// Opens the store, refusing one of another format or another config
    /// hash and one holding a command digest this build lacks, exit 78,
    /// takes or draws its incarnation, and starts the log, the peer
    /// channels, the contact exchange and the leader's turn. Slot 0 on an
    /// empty store holding no restart ballot and no group epoch heard
    /// reads the set's bootstrap marker through the API ([`Kube`]):
    /// finding none, it runs the first read of the inputs, and once its
    /// turn has heard every other slot and no group epoch it creates the
    /// marker carrying the starting timing and initialises the set alone
    /// under a fresh group epoch, or exits 75 hearing one. Every other
    /// voter, slot 0 finding the marker present or holding a ballot
    /// included, waits to be added, and takes the marker's timing for a
    /// `Restart` it leads. Outside a cluster no marker survives the process, so slot 0
    /// on an empty store holding no epoch always initialises once it has
    /// heard every other slot.
    /// A restart without a marker reads the inputs again.
    pub fn start(s: Setup<'_>, var: impl Fn(&str) -> Option<String>) -> Result<Replica, Exit> {
        match kube_from_env(&var).map_err(Exit::refused)? {
            Some(kube) => Replica::start_on(tai_now, s, var, kube),
            None => Replica::start_on(tai_now, s, var, Memory::default()),
        }
    }

    /// As [`Replica::start`], its contact exchange on the TAI clock `tai`
    /// ([`Exchange::start_on`]), a test offsetting it, and its bootstrap
    /// marker `marker`.
    #[doc(hidden)]
    pub fn start_on(
        tai: fn() -> u64,
        s: Setup<'_>,
        var: impl Fn(&str) -> Option<String>,
        marker: impl Marker + Send + Sync + 'static,
    ) -> Result<Replica, Exit> {
        // An empty value counts as unset, so a voter never starts without
        // the cluster id of its seat, which its peers check its leaf by.
        let need = |n: &str| {
            var(n)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| Exit::refused(format!("{n} is not set")))
        };
        let component = &s.descriptor["components"][0];
        let max_state = state_max(component)?;
        let mut keys = command_keys(component);
        let mut known = crate::replica::command_digests(s.descriptor);
        for name in &s.is05 {
            keys.insert(name.clone(), vec![name.clone()]);
            known.insert(name.clone(), mfdk_replica::entry::is05_digest(name));
        }
        let receivers = crate::routes::receivers(&s.fixed.inputs);
        let inputs = s
            .fixed
            .inputs
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        let store = Store::open(&PathBuf::from(need("MFDK_STORE")?), store_bound(max_state))
            .map_err(exit)?;
        store.bind_config(&s.replica.config_hash).map_err(exit)?;
        let (record, recorded) = fault_record(&PathBuf::from(need("MFDK_STORE")?))?;
        timeline::guard(&store, known.clone()).map_err(exit)?;
        let slot = s.replica.slot.to_string();
        let cluster = need("MFDK_CLUSTER_ID")?;
        let (seat, id, incarnation_seq, fresh) = store_identity(&store, cluster, &slot)?;
        let peers = peers(&need("MFDK_PEERS")?, &slot).map_err(Exit::refused)?;
        let provider = mfdk_replica::tls_provider();
        let ca = need("MFDK_PEER_CA")?;
        let watch = crate::obs::get()
            .and_then(|o| o.peer_tls())
            .unwrap_or_default();
        let host = need("MFDK_PEER_HOST")?;
        let at = (seat.cluster.as_str(), seat.slot.as_str());
        let every = pki::Renew::default();
        let (acceptor, connector) = pki::tls(provider, Path::new(&ca), at, &host, every, watch)
            .map_err(|e| Exit::refused(format!("MFDK_PEER_CA {ca}: {e}")))?;
        let bind = |n: &str| {
            let addr = need(n)?;
            std::net::TcpListener::bind(&addr)
                .map_err(|e| Exit::refused(format!("{n} {addr}: {e}")))
        };
        let (log_listener, contact_listener) =
            (bind("MFDK_PEER_LISTEN")?, bind("MFDK_CONTACT_LISTEN")?);
        // The set's peers dial it, and the listener may bind every address.
        let port = log_listener
            .local_addr()
            .map_err(|e| Exit::error(e.to_string()))?
            .port();
        let own_log = match host.contains(':') {
            true => format!("[{host}]:{port}"),
            false => format!("{host}:{port}"),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("replica")
            .enable_all()
            .build()
            .map_err(|e| Exit::error(format!("replica runtime: {e}")))?;
        // A slot 0 whose restart record holds a ballot voted in restart
        // empty or a group epoch heard, so the set started before: it
        // neither claims the marker nor starts the set again.
        let claims = fresh
            && s.replica.slot == 0
            && store
                .record()
                .is_none_or(|r| r.vote.is_none() && r.heard_group == 0);
        let marked = |e: std::io::Error| Exit::error(format!("bootstrap marker: {e}"));
        let read = runtime.block_on(marker.read());
        let found = match read {
            Ok(ref found) => found.clone(),
            Err(e) if claims => return Err(marked(e)),
            // Read again off the supervisor; no `Restart` this replica
            // leads forms until it gives the starting timing.
            Err(ref e) => {
                log::log(
                    events::REPLICA_MARKER_UNREAD,
                    &format!("bootstrap marker unread: {e}"),
                    Value::Null,
                );
                Found::Present(None)
            }
        };
        // A first start: the set's starting values, which the marker's
        // create carries once the boot guard passes ([`Form::boot`]).
        let first = match claims && found == Found::Absent {
            true => Some((s.first_read)()?),
            false => None,
        };
        let values = match &first {
            Some(s) => Ok(s.clone()),
            None => given(read),
        };
        // A replica on a store whose log holds no timing entry yet, slot 0
        // restarted before its first turn included, holds the set's.
        let timing = values.as_ref().map_or(s.timing, |s| s.timing);
        let unknown = values.is_err();
        let marked: Marked = Arc::new(Mutex::new(values));
        let asked = Asked::default();
        let marker = Arc::new(marker);
        let creator = marker.clone();
        let starts = first.is_some();
        let claim = match first {
            Some(first) => Some(Box::pin(async move { creator.claim(&first).await }) as Claim),
            None => {
                if unknown {
                    runtime.spawn(read_again(marker.clone(), marked.clone()));
                }
                None
            }
        };
        let emptied = fresh && s.replica.slot == 0 && claim.is_none();
        let hello = Hello {
            slot: slot.clone(),
            incarnation_seq,
            node: id,
            wire: WIRE,
            digests: known.clone().into_iter().collect(),
            seat: Some(seat),
        };
        let joining = fresh;
        let (endpoint, refusals) = Endpoint::new(hello, joining);
        let transport = crate::obs::get()
            .and_then(|o| o.transport())
            .unwrap_or_default();
        let endpoint = endpoint
            .with_epochs(Epochs::of(&store))
            .reporting(transport);
        let mut decls = api::decls(component);
        decls.extend(
            s.is05
                .iter()
                .map(|n| (n.clone(), crate::nmos::is05_decl(n))),
        );
        let mut commands = Commands::new(known.clone(), s.replica.config_hash, decls.clone());
        commands.follow(s.followed.clone());
        let commands = Live::new(commands);
        let state = StateMachine::new(store.clone(), commands.clone()).map_err(exit)?;
        let network = Network::new(connector.clone(), endpoint.clone());
        let core_network = network.clone();
        let lead_network = network.clone();
        let raft = runtime
            .block_on(Raft::new(
                id,
                Arc::new(mfdk_replica::config()),
                network,
                store.clone(),
                state,
            ))
            .map_err(|e| Exit::error(format!("log: {e}")))?;
        // Exchange::start spawns on the runtime it runs in.
        let entered = runtime.enter();
        log_listener
            .set_nonblocking(true)
            .map_err(|e| Exit::error(e.to_string()))?;
        let listener = tokio::net::TcpListener::from_std(log_listener)
            .map_err(|e| Exit::error(e.to_string()))?;
        runtime.spawn(serve(
            listener,
            acceptor.clone(),
            raft.clone(),
            endpoint.clone(),
        ));
        let unbounded = component["state"]["class"] == "unbounded";
        // Slot 0 starting the set takes the Default state as the set's
        // once it initialises it.
        let built = Arc::new(AtomicBool::new(!unbounded));
        let target = s.replica.engines as usize + usize::from(s.replica.witness);
        let mut contact = Contact::new(id, Role::Engine, timing);
        contact.set_process(store.process());
        contact.set_booked(target);
        contact.declare_guard(guard(s.descriptor));
        contact.set_identity(s.replica.key, s.replica.versions, s.replica.config_hash);
        if let Some(revision) = var("MFDK_REVISION") {
            contact.set_revision(revision_digest(&revision));
        }
        // Only the state of an `unbounded` component has to come from the
        // set; any other is built from the log.
        contact.set_built(built.load(Ordering::Acquire), false);
        contact.set_stateless(!unbounded);
        contact.restore(commands.get().observed());
        let exchange = Arc::new(
            Exchange::start_on(
                tai,
                contact,
                raft.clone(),
                peers
                    .iter()
                    .map(|p| (p.slot.clone(), p.contact.clone()))
                    .collect(),
                contact_listener,
                (acceptor, connector.clone()),
                endpoint.clone(),
            )
            .map_err(|e| Exit::error(format!("contact: {e}")))?,
        );
        let intake = api::Intake::new(endpoint.clone(), known.clone().into_iter().collect(), decls);
        let mut api_addr = None;
        let mut path = None;
        let mut is12 = None;
        if let Some(addr) = var("MFDK_API_LISTEN") {
            let listener = std::net::TcpListener::bind(&addr)
                .and_then(|l| l.set_nonblocking(true).map(|()| l))
                .and_then(tokio::net::TcpListener::from_std)
                .map_err(|e| Exit::refused(format!("MFDK_API_LISTEN {addr}: {e}")))?;
            api_addr = listener.local_addr().ok();
            let digest = var("MFDK_DESCRIPTOR_DIGEST");
            let slot = s.replica.slot;
            let api = api::command_api(s.descriptor, digest, slot, &s.authenticate, &s.ui)?;
            let types = s.descriptor["types"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            let route = api::Group {
                me: id,
                raft: raft.clone(),
                own: intake.own(),
                forward: Network::new(connector.clone(), endpoint.clone()),
                store: store.clone(),
                exchange: exchange.clone(),
            };
            let served = api::Served::new(
                route,
                commands.clone(),
                (&component["state"]["type"], &types),
                (intake.decls.clone(), intake.known.clone()),
                tai,
                s.fixed.clone(),
            )
            .map(|served| Arc::new(served.reporting(crate::obs::get())))
            .map_err(Exit::refused)?;
            path = Some(served.path(runtime.handle().clone()));
            is12 = Some(served.is12_submit(runtime.handle().clone()));
            served.spawn(&runtime, listener, api);
        } else {
            // Nothing takes them: the records alone are kept.
            commands.get().keep_outcomes(false);
        }
        let installed = commands.clone();
        exchange.follow_restoring(&store, move || installed.get().observed().clone());
        let (snapshots, due) = (store.clone(), raft.clone());
        runtime.spawn(async move { snapshots.snapshot_when_due(due).await });
        let boot = claim.map(|claim| {
            let member = Member {
                addr: own_log.clone(),
                slot: slot.clone(),
                incarnation_seq,
            };
            Boot {
                claim,
                alone: BTreeMap::from([(id, member)]),
            }
        });
        let engines = (0..s.replica.engines).map(|k| k.to_string());
        let witness = s
            .replica
            .witness
            .then(|| mfdk_replica::witness::SLOT.to_owned());
        let configured = engines.chain(witness).collect();
        let rejoined = Arc::new(Mutex::new(None));
        let others = peers.iter().map(|p| (p.slot.clone(), p.log.clone()));
        let logs = others.chain([(slot.clone(), own_log.clone())]).collect();
        let (raise_refused, raise_capped) =
            (Arc::<AtomicU64>::default(), Arc::<AtomicBool>::default());
        let kube = kube_from_env(&var).ok().flatten().map(Arc::new);
        let mut lead = Form {
            raft: raft.clone(),
            store: store.clone(),
            endpoint: joining.then(|| endpoint.clone()),
            network: lead_network,
            exchange: exchange.clone(),
            commands: commands.clone(),
            peers: peers.clone(),
            target,
            timing,
            marker,
            marked: marked.clone(),
            inputs,
            asked: asked.clone(),
            unformed: String::new(),
            ahead: s.ahead_ns,
            rejoin: Rejoin::new(
                configured,
                store.clone(),
                endpoint.epochs().clone(),
                slot.clone(),
                id,
                incarnation_seq,
                true,
                logs,
                emptied,
            ),
            rejoined: rejoined.clone(),
            built: built.clone(),
            restamps: 0,
            first_heard: BTreeMap::new(),
            observer: s.timings,
            checks: s.checks,
            timings: None,
            floor: s.floor,
            raise_refused: raise_refused.clone(),
            raise_capped: raise_capped.clone(),
            kube: kube.clone(),
            reading: None,
            classified: BTreeSet::new(),
            told: String::new(),
            resume: 0,
            writing: None,
            epochs: endpoint.epochs().clone(),
            boot,
        };
        let target = Arc::<Mutex<Option<u64>>>::default();
        runtime.spawn(follow_target(
            kube,
            raft.clone(),
            exchange.clone(),
            target.clone(),
        ));
        runtime.spawn(async move {
            loop {
                lead.turn().await;
                tokio::time::sleep(TURN).await;
            }
        });
        drop(entered);
        Ok(Replica {
            path,
            is12,
            slot: s.replica.slot,
            id,
            raft,
            store,
            exchange,
            commands,
            seen: Mutex::default(),
            built,
            checks: s.checks,
            first_start: fresh && !emptied,
            starts,
            marked,
            asked,
            departure: Set {
                role: Role::Engine,
                two_plus_w: s.replica.witness,
                grace: depart::grace(s.replica.witness),
                skew: SKEW_NS,
            },
            committed_late: Arc::default(),
            keyed: Arc::default(),
            target,
            raise_refused: raise_refused.clone(),
            raise_capped: raise_capped.clone(),
            record,
            recorded,
            keys,
            refusals: Mutex::new(refusals),
            rejoined,
            endpoint,
            network: core_network,
            emptied,
            peers,
            known,
            config_hash: s.replica.config_hash,
            runtime,
            leader: Mutex::new(None),
            intake,
            receivers,
            api: api_addr,
        })
    }

    /// The leader's write path, every `TURN` until `stop`: while this
    /// replica leads within its quorum, the first timing entry is in the
    /// log and an entry of its term committed, it names a baseline when
    /// the rank order or the key changes, so a withdrawn engine resumes,
    /// and decides each entry an engine holds unresolved and each command
    /// an engine's fault falls on. `schedule` is the lane's, which gives
    /// each tick's instants; `splices` place each output's switch points;
    /// `tick_rate` and `lead_min`, `c + w + 2g + M`, set the stamping lead;
    /// `followed` are the inputs an output takes its geometry from, whose
    /// flows build the lane once `passes` takes them. It checks `stop`
    /// before each write, and a write waits at most `TURN`. A command
    /// arriving starts a turn that only queues and stamps; the rest runs
    /// once a `TURN`, so an arrival reads no log.
    pub fn lead<M: IndexMath + Copy>(
        &self,
        schedule: &Schedule<M>,
        splices: &[Splice],
        (tick_rate, lead_min, followed, passes): (Rate, u64, &[u16], Passes<'_>),
        stop: &AtomicBool,
    ) {
        let math = schedule.math();
        let mut unattributed = None;
        let mut full_at: Option<std::time::Instant> = None;
        while !stop.load(Ordering::Acquire) {
            // A command arriving starts a turn that only stamps; the rest
            // runs once a TURN.
            self.intake.wait(&self.runtime, TURN);
            let m = self.raft.metrics().borrow().clone();
            let term = m.current_term;
            let timing_known = !self.commands.get().observed().timing.is_empty();
            // An entry of this term committed: every naming an earlier
            // leader got committed is known before this one names.
            let own_term = self
                .exchange
                .with(|c, _| c.last_committed().is_some_and(|l| l.leader_id.term == term));
            let gated = [
                (m.state != ServerState::Leader, "not_leader"),
                (!self.exchange.may_lead(), "no_quorum"),
                (!timing_known, "no_timing"),
                (!own_term, "no_entry_of_term"),
            ];
            if let Some((_, cause)) = gated.into_iter().find(|(gated, _)| *gated) {
                let mut leader = self.leader.lock().unwrap_or_else(|e| e.into_inner());
                self.intake.gate(leader.as_mut().map(|(_, l)| l), cause);
                if let Some(obs) = crate::obs::get() {
                    obs.apply_lead(None, &[]);
                }
                continue;
            }
            let mut leader = self.leader.lock().unwrap_or_else(|e| e.into_inner());
            if leader.as_ref().is_none_or(|(t, _)| *t != term) {
                let lead = Lead::new(math, tick_rate, lead_min);
                self.intake.drop_parked();
                let mut new = Leader::new(lead, self.intake.decls.clone());
                new.resume(&self.commands.get());
                *leader = Some((term, new));
            }
            let Some((_, leader)) = leader.as_mut() else {
                continue;
            };
            self.intake.take(leader, tai_now());
            let mut entries: Vec<Entry> = Vec::new();
            if full_at.is_none_or(|at| at.elapsed() >= TURN) {
                full_at = Some(std::time::Instant::now());
                let target = *self.target.lock().unwrap_or_else(|e| e.into_inner());
                entries = self
                    .exchange
                    .with(|c, now| leader.name(math, c, splices, target, now))
                    .into_iter()
                    .collect();
                // Each unit the baseline reports, once every engine did.
                let (verdicts, alarms) = self.exchange.with(|c, now| leader.judge(c, now));
                for (output, unit) in alarms {
                    if let Some(obs) = crate::obs::get() {
                        obs.no_majority_hash(usize::from(output));
                    }
                    log::log(
                        events::REPLICA_NO_MAJORITY_HASH,
                        &format!("output {output} unit {unit}: no strict majority hash"),
                        json!({"output": output, "unit": unit}),
                    );
                }
                entries.extend(verdicts);
                entries.extend(
                    self.exchange
                        .with(|c, now| leader.depart(math, c, splices, term, now)),
                );
                entries.extend(self.exchange.with(|c, now| {
                    let commands = self.commands.get();
                    leader.clocks(c, &commands.observed().clock_out, now)
                }));
                let seen = self.seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let own = |input, digest| crate::arrivals::own(&seen, input, digest);
                let inputs = u16::try_from(seen.len()).unwrap_or(u16::MAX);
                let tau = crate::tick_ns(tick_rate, 1);
                entries.extend(self.exchange.with(|c, now| {
                    let commands = self.commands.get();
                    let inputs = (inputs, tau, followed, passes);
                    let route = |input: u16, at| {
                        let command = self.receivers.get(usize::from(input));
                        command.map_or(0, |c| commands.route(c, at))
                    };
                    leader.inputs(math, c, commands.observed(), inputs, own, route, term, now)
                }));
                let (unresolved, faulted) = self.exchange.with(|c, now| {
                    (
                        !c.unresolved_anywhere(now).is_empty(),
                        !c.faults(now).is_empty(),
                    )
                });
                if unresolved || faulted {
                    // The whole retained log: an entry reported unresolved
                    // after this read, or a command a later decision
                    // restamped, may lie below the lowest index held now.
                    let mut store = self.store.clone();
                    let read = self.runtime.block_on(store.try_get_log_entries(..));
                    let log: Vec<(u64, Entry)> = read
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|e| match e.payload {
                            EntryPayload::Normal(body) => {
                                Some((e.log_id.index, Entry::decode(&body).ok()?))
                            }
                            _ => None,
                        })
                        .collect();
                    // The contact core before the commands, as the store's
                    // observer takes them.
                    entries.extend(self.exchange.with(|c, now| {
                        let commands = self.commands.get();
                        let keys =
                            |e: &Envelope| self.keys.get(&e.name).cloned().unwrap_or_default();
                        leader.decide(math, c, &commands, &log, keys, term, now)
                    }));
                    // A voter that reported neither by a tick's hold cap is
                    // waited for no longer.
                    let (verdicts, alarm) = self.exchange.with(|c, now| {
                        let capped = |c: &Contact, a: u64| {
                            hold_cap(schedule, |s| c.timing(s), a).is_some_and(|cap| now >= cap)
                        };
                        leader.faults(math, c, &log, capped, term, now)
                    });
                    if let Some(at) = alarm
                        && unattributed.replace(at) != Some(at)
                    {
                        if let Some(o) = crate::obs::get() {
                            o.unattributed();
                        }
                        log::log(
                            events::FAULT_UNATTRIBUTED,
                            &format!(
                                "alarm process_fault_unattributed: a majority halted at tick {at}"
                            ),
                            json!({"tick": at}),
                        );
                    }
                    entries.extend(verdicts);
                }
            }
            // The queued commands, and the digests every member announces
            // that are not enabled yet.
            let learners: Vec<NodeId> = m.membership_config.membership().learner_ids().collect();
            let next_index = m.last_log_index.unwrap_or(0) + 1 + entries.len() as u64;
            let turn = self.exchange.with(|c, now| {
                let announced = self.intake.announced(c, &learners);
                let announced: Vec<&[(String, CommandDigest)]> =
                    announced.iter().map(Vec::as_slice).collect();
                let commands = self.commands.get();
                let enable = to_enable(commands.admission().enabled(), announced.iter().copied());
                (leader.queued() || !enable.is_empty()).then(|| {
                    leader.turn(
                        math,
                        c,
                        commands.admission(),
                        &announced,
                        term,
                        next_index,
                        now,
                    )
                })
            });
            if let Some(obs) = crate::obs::get() {
                report_lead(leader, &m, obs);
            }
            for (id, why) in turn.iter().flat_map(|t| &t.refused) {
                self.intake.answer(*id, Err(Forward::Refused(*why)));
            }
            entries.extend(turn.into_iter().flat_map(|t| t.entries));
            self.intake.hand_out(entries, |entry| {
                if stop.load(Ordering::Acquire) {
                    return false;
                }
                let Some(bytes) = entry.encoded() else {
                    return true;
                };
                leader.handing(&entry);
                // Bounded, so a set that lost its quorum, as at a SIGTERM of
                // every engine, does not hold the thread past `stop`.
                let write =
                    async { tokio::time::timeout(TURN, self.raft.client_write(bytes)).await };
                let written = self.runtime.block_on(write);
                if let Ok(Ok(written)) = written {
                    leader.written(written.log_id.index, &entry, tai_now());
                }
                true
            });
        }
    }

    /// Starts this engine's departure at SIGTERM ([`depart::begin`]): the
    /// API of the pod `var` describes is read within the classification
    /// budget. Outside a cluster, or on an API error, which goes to
    /// log, the departure classifies from contact.
    pub fn depart(&self, var: impl Fn(&str) -> Option<String>, set: Set) -> Drain {
        let kube = kube_from_env(var)
            .inspect_err(|e| {
                log::log(
                    events::DEPARTURE_API,
                    &format!("departure: the API: {e}"),
                    Value::Null,
                )
            })
            .ok()
            .flatten();
        let api = async {
            let read = kube.as_ref()?.statefulset().await;
            read.inspect_err(|e| {
                log::log(
                    events::DEPARTURE_API,
                    &format!("departure: the API: {e}"),
                    Value::Null,
                )
            })
            .ok()
        };
        self.runtime
            .block_on(depart::begin(&self.exchange, api, set))
    }

    /// At 2 + W, runs the remedy for a pod a revert left behind
    /// ([`Remedy`]) over both StatefulSets every `turn` while this engine
    /// leads within its quorum, timing `t_del` on the monotonic clock
    /// ([`REMEDY`]). Outside a cluster or 2 + W it runs nothing. Each pod
    /// it deletes, and the API errors as they change, go to stderr.
    pub fn remedy(
        &self,
        var: impl Fn(&str) -> Option<String>,
        (turn, t_del): (Duration, Duration),
    ) {
        let (true, Some(set), Some(witness)) = (
            self.departure.two_plus_w,
            var("MFDK_STATEFULSET"),
            var("MFDK_WITNESS_STATEFULSET"),
        ) else {
            return;
        };
        let kube = match kube_from_env(var) {
            Ok(Some(kube)) => kube,
            Ok(None) => return,
            Err(e) => {
                return log::log(
                    events::REMEDY_API,
                    &format!("remedy: the API: {e}"),
                    Value::Null,
                );
            }
        };
        let t_del = u64::try_from(t_del.as_nanos()).unwrap_or(u64::MAX);
        let mut remedy = Remedy::new(vec![set, witness], t_del);
        let (raft, exchange) = (self.raft.clone(), self.exchange.clone());
        let start = std::time::Instant::now();
        self.runtime.spawn(async move {
            let mut told = String::new();
            loop {
                tokio::time::sleep(turn).await;
                if raft.metrics().borrow().state != ServerState::Leader || !exchange.may_lead() {
                    remedy.forget();
                    continue;
                }
                let now = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
                let (deleted, failed) = remedy.turn(&kube, now).await;
                for pod in deleted {
                    log::log(
                        events::REMEDY_DELETED,
                        &format!("remedy: deleted pod {pod}, left behind by a revert"),
                        json!({"pod": pod}),
                    );
                }
                let failed: Vec<String> = failed.iter().map(|e| e.to_string()).collect();
                let failed = failed.join("; ");
                if failed != told && !failed.is_empty() {
                    log::log(
                        events::REMEDY_API,
                        &format!("remedy: the API: {failed}"),
                        Value::Null,
                    );
                }
                told = failed;
            }
        });
    }

    /// Judges this engine by the guard it declares or the one in force,
    /// whichever is larger: how it fails and whether another engine commits
    /// beside which that holds this one unready
    /// ([`Contact::start_held_beside`]), `Some(None)` once it passed, for
    /// good. `None` until its log holds every commit a majority it hears
    /// reports, the timing in force with it: a pass is final. Its reports
    /// carry the verdict.
    pub fn start_check(&self, starting: &Timing) -> Option<Option<(bounds::Failed, bool)>> {
        self.exchange.with(|c, now| {
            let own = *c.own();
            if own.start_check == Some(true) {
                return Some(None);
            }
            if !c.majority_contact(now) || c.last_committed() < c.known_commit() {
                return None;
            }
            let g = c.largest_from(now).g.max(own.required_g.unwrap_or(0));
            let failed = self.checks.guard_fails(starting, g);
            c.set_start_check(failed.is_none());
            Some(failed.map(|f| (f, c.start_held_beside(now))))
        })
    }

    /// The step of `drain` now, taken ([`depart::drive`]).
    pub fn drain(&self, drain: &mut Drain) -> Step {
        depart::drive(drain, &self.raft, &self.exchange)
    }

    /// Asks the donor the contact names now for its core, for `request`,
    /// of at most `max` bytes, waiting for the answer until `stop` is set.
    pub fn core(
        &self,
        request: CoreRequest,
        max: usize,
        stop: &AtomicBool,
    ) -> Result<Core, Failed> {
        let donor = self
            .exchange
            .with(|c, now| c.donor(now))
            .ok_or(Failed::NoCore)?;
        let slot = self.endpoint.peer(donor).ok_or(Failed::NoCore)?.slot;
        let addr = self
            .peers
            .iter()
            .find(|p| p.slot == slot)
            .ok_or(Failed::NoCore)?;
        self.runtime.block_on(async {
            let mut core = std::pin::pin!(self.network.core(donor, &addr.log, request, max));
            loop {
                if let Ok(answer) = tokio::time::timeout(crate::POLL, core.as_mut()).await {
                    return Ok(answer??);
                }
                if stop.load(Ordering::Acquire) {
                    return Err(Failed::NoCore);
                }
            }
        })
    }

    /// Seeds a replay of this replica's log ([`Replay::seed`]).
    pub fn seed(&self) -> Result<Option<Replay>, mfdk_replica::Error> {
        let empty = Commands::new(
            self.known.clone(),
            self.config_hash,
            self.intake.decls.clone(),
        );
        Replay::seed(&self.store, empty)
    }

    /// Computes the timeline again from the store where a decision
    /// contradicted it ([`mfdk_replica::join::recompute`]) and no donor
    /// commits: beside one the replica leaves for a resync. Nor while the
    /// timeline halts on a fault: a command that faulted here alone and
    /// stands would fault again. Once a later command let processing retry
    /// that fault is over, and the replica computes again all the same.
    /// Where the command then faults again, the replica diverges again as
    /// soon as a donor commits ([`Commands::faulted_again`]). The
    /// contact core then rebuilds in place on what the log decided. A
    /// store that led to no sound timeline, by the last entry of its
    /// snapshot in `tried`, is tried again only with another snapshot.
    /// Only the reducer's thread calls it, between two steps.
    pub(crate) fn recompute(&self, tried: &mut Option<Option<u64>>) -> Result<(), Exit> {
        let snapshot = self.store.snapshot_index();
        let donor = self.exchange.with(|c, now| c.committing_donor(now));
        let (diverged, faulted) = {
            let mut commands = self.commands.get();
            if donor {
                commands.faulted_again();
            }
            (commands.diverged(), commands.fault().is_some())
        };
        if !diverged || faulted || *tried == Some(snapshot) {
            return Ok(());
        }
        // Ahead of the swap: nothing is read between the two.
        let alone = self.exchange.with(|c, now| {
            let alone = !c.committing_donor(now);
            if alone {
                c.outdate(now);
            }
            alone
        });
        if !alone {
            return Ok(());
        }
        let recomputed =
            mfdk_replica::join::recompute(&self.store, self.commands.timeline()).map_err(exit)?;
        if !recomputed && !self.commands.get().diverged() {
            return Ok(()); // A snapshot installed meanwhile.
        }
        *tried = (!recomputed).then_some(snapshot);
        log::log(
            events::REPLICA_RECOMPUTED,
            match recomputed {
                true => "a decision contradicted the timeline: computed again from the store",
                false => "a decision contradicted the timeline, and the store leads to no other",
            },
            json!({"recomputed": recomputed, "snapshot": snapshot}),
        );
        Ok(())
    }

    /// The live reducer's horizon, the tick boundary its state was last
    /// recorded at, and the log index the live timeline applied last,
    /// read under one lock: every command the live reducer took came from
    /// an entry up to that index. The log's metrics report an apply later.
    pub fn horizon(&self) -> (u64, u64) {
        let c = self.commands.get();
        (c.product().0, c.applied())
    }

    /// Seeds the schedule at the first tick at or after `minimum` due
    /// at least the build lead after `now`.
    pub fn first_tick<M: IndexMath>(
        &self,
        schedule: &mut Schedule<M>,
        now: u64,
        minimum: u64,
    ) -> Option<u64> {
        self.exchange.with(|c, _| {
            let mut tick = minimum;
            loop {
                let start = schedule.times(tick)?.start;
                schedule.set_margin(c.timing(start).m).ok()?;
                let first = tick.max(schedule.first_tick(now, crate::LEAD_NS)?);
                // Skip only within one margin. A raise can make the
                // apply tick eligible before the old margin would.
                if let Some(at) = c.next_timing(start)
                    && at <= schedule.times(first)?.start
                {
                    tick = schedule.tick_from(at);
                    continue;
                }
                return Some(first);
            }
        })
    }

    /// Hands the core requests peers make of this replica to `cores`, for
    /// cores of at most `max` bytes.
    pub fn donate(&self, cores: mpsc::Sender<CoreCall>, max: usize) {
        self.endpoint.donate(cores, max);
    }

    /// Reads the inputs with `read`, the set's starting values from a read
    /// that waits for no flow, where a `Restart` this replica leads found
    /// no bootstrap marker and asked for them. The supervisor calls it
    /// each round, as only it reads the domain.
    pub fn read_inputs(&self, read: impl FnOnce() -> Option<Starting>) {
        let mut asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
        if *asked == Some(None) {
            *asked = Some(read());
        }
    }

    /// The inputs the set started on the default floor, `None` while this
    /// replica does not know them: a start that found no bootstrap marker,
    /// or could not read it, knows them once a later read gives them.
    pub fn default_floor(&self) -> Option<Vec<String>> {
        let marked = self.marked.lock().unwrap_or_else(|e| e.into_inner());
        marked.as_ref().ok().map(|s| s.default_floor.clone())
    }

    /// The exit the replica's log stopped with, if it did: an act of the
    /// restart rules, a write the store refused, a full store emptied
    /// first, or no wire version in common with a peer while joining.
    pub fn stopped(&self) -> Option<Exit> {
        let rejoined = self.rejoined.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = rejoined.clone() {
            return Some(e);
        }
        drop(rejoined);
        if let Err(e) = self.store.take_stopped() {
            return Some(exit(e));
        }
        let mut refusals = self.refusals.lock().unwrap_or_else(|e| e.into_inner());
        while let Ok(refusal) = refusals.try_recv() {
            if let Some(e) = refusal.exit() {
                return Some(exit(e));
            }
        }
        None
    }

    /// Counts and logs that the lane left to rejoin, `ended`, past its
    /// catch-up budget. The store stays: the next start joins on it.
    pub fn stalled(&self, ended: Exit) -> Exit {
        const CAUSE: &str = "stalled";
        if let Err(e) = (self.store).update(|r| *r.rejoins.entry(CAUSE.into()).or_default() += 1) {
            return exit(e);
        }
        log::log(
            events::REPLICA_REJOIN,
            &ended.message,
            json!({"cause": CAUSE}),
        );
        ended
    }

    /// Stops the log; the exchange stops when dropped.
    pub fn stop(self) {
        let _ = self.runtime.block_on(self.raft.shutdown());
        self.runtime.shutdown_background();
    }
}

/// Exports the leader's lead, and what raised it since the last turn.
fn report_lead(leader: &mut Leader, m: &RaftMetrics<NodeId, Member>, obs: &crate::obs::Obs) {
    let raises = leader.take_raises();
    let slots = m.membership_config.nodes();
    let raises: Vec<_> = slots
        .filter_map(|(id, n)| Some((n.slot.as_str(), *raises.get(id)?)))
        .collect();
    obs.apply_lead(Some(leader.lead().ns()), &raises);
}

/// The most times a restamp doubles the lead it stamps with: 64 lead caps.
const RESTAMP_DOUBLINGS: u32 = 6;

/// The lead of the `restamps`-th restamp of a `Restart`: one lead cap, and
/// twice the last one's for each restamp, up to [`RESTAMP_DOUBLINGS`], so
/// a commit and apply that outlast one lead cap do not miss each restamp.
fn lead(t: &mfdk_replica::contact::Timing, restamps: u32) -> u64 {
    t.cap << restamps.min(RESTAMP_DOUBLINGS)
}

/// The apply point of the `Restart` a leader writes at `now` for a group
/// formed at `formed`, after `restamps` restamps: once every voter's view
/// of the old group aged out, `2g + w` past `formed`; and the configured
/// write-ahead `ahead` plus the larger of `2g + w` and the [`lead`] past
/// `now`. With `2g + w`, no index the old group wrote ahead lies at or
/// past the start tick: the start bound asks for the start tick i that
/// `T(i+1) - ahead - w >= now + 2g`, and this is that bound without the
/// credit of the tick's own length. With the lead, every voter knows the
/// entry by its reducer's step for the start tick, which comes up to
/// `ahead + w + 2g` before the tick under the write-ahead.
fn restart_at(
    formed: u64,
    now: u64,
    t: &mfdk_replica::contact::Timing,
    restamps: u32,
    ahead: u64,
) -> u64 {
    (formed + 2 * t.g + t.w).max(now + ahead + (2 * t.g + t.w).max(lead(t, restamps)))
}

/// The cause and instant formed of a `Restart` no engine held by its start
/// tick, which its leader stamps again: `2g + w` past that apply point, a
/// reset there would have been reported, and `alone` says the leader is
/// unbuilt with no built peer to join from, so no voter holds the set's
/// state to hand over.
fn missed(
    restarted: Option<(mfdk_replica::restart::Cause, u64, u64)>,
    now: u64,
    t: &mfdk_replica::contact::Timing,
    alone: impl FnOnce() -> bool,
) -> Option<(mfdk_replica::restart::Cause, u64)> {
    let (cause, formed, start) = restarted?;
    (now >= start + 2 * t.g + t.w && alone()).then_some((cause, formed))
}

/// The hold cap of the tick a command with apply point `a` applies in, the
/// first tick of `schedule` that starts at or after `a`: its due time at
/// the margin M in force at its start, which every replica's lane follows
/// from there, K from the lane's schedule, and D, w and g in force there
/// ([`withhold::hold_cap`]). So every replica's leader caps a tick alike,
/// and never before any voter's due. `None` past the timeline.
fn hold_cap<M: IndexMath + Copy>(
    schedule: &Schedule<M>,
    timing: impl Fn(u64) -> Timing,
    a: u64,
) -> Option<u64> {
    let k = schedule.tick_from(a);
    let timing = timing(schedule.times(k)?.start);
    let mut at = *schedule;
    at.set_margin(timing.m).ok()?;
    Some(withhold::hold_cap(
        &timing,
        at.times(k)?.due,
        at.allowance(),
    ))
}

/// The largest encoded state `component` declares, in bytes.
pub(crate) fn state_max(component: &Value) -> Result<u64, Exit> {
    component["state"]["maxBytes"]
        .as_u64()
        .ok_or_else(|| Exit::refused("the state declares no maxBytes"))
}

/// The keys each command of `component` writes, by name: a command
/// restamped late never reverts a newer one on an overlapping key.
fn command_keys(component: &Value) -> BTreeMap<String, Vec<String>> {
    let keys = |c: &Value| {
        let keys = c["keys"].as_array().into_iter().flatten();
        keys.filter_map(|k| Some(k.as_str()?.to_owned())).collect()
    };
    let commands = component["commands"].as_object().into_iter().flatten();
    commands.map(|(name, c)| (name.clone(), keys(c))).collect()
}

/// Opens the fault record at `fault` in the store directory `dir`, logs a
/// fault an earlier run recorded there, which the reducer halts the
/// restarted state on, and installs the handler.
pub(crate) fn fault_record(
    dir: &std::path::Path,
) -> Result<(&'static Record, Option<Recorded>), Exit> {
    let path = dir.join("fault");
    let (record, recorded) = Record::open(&path).map_err(|e| {
        let message = format!("fault record {}: {e}", path.display());
        // A record of another format is refused, as a store's is. Deleting
        // the file clears the refusal and the halt it may hold.
        match e.kind() {
            std::io::ErrorKind::Unsupported => Exit::refused(message),
            _ => Exit::error(message),
        }
    })?;
    if let Some(r) = &recorded {
        let call = r.call.as_ref().map_or("outside a call".to_owned(), |c| {
            format!("in {:?} at tick {}", c.stage, c.tick)
        });
        log::log(
            events::FAULT_RECORD,
            &format!("fault record: {:?} {call}", r.cause),
            Value::Null,
        );
    }
    let record: &'static Record = Box::leak(Box::new(record));
    fault::install(record).map_err(|e| Exit::error(format!("fault handler: {e}")))?;
    Ok((record, recorded))
}

/// The voters and slot ordinals an API read was for, and its answer.
type Classified = (Vec<(NodeId, u32)>, std::io::Result<depart::Api>);

/// The replica's turn, and the leader's: what forms the set.
struct Form<M> {
    raft: Raft,
    /// The log, read for an entry of the turn's not yet applied.
    store: Store,
    /// A joiner's endpoint, until it joined.
    endpoint: Option<Endpoint>,
    /// The log's network, whose peers' `Hello`s name their slots.
    network: Network,
    exchange: Arc<Exchange>,
    commands: Live,
    peers: Vec<Peer>,
    /// The voter count of the instance: the engines, and the witness.
    target: usize,
    timing: Timing,
    /// The bootstrap marker a `Restart` that finds none creates.
    marker: Arc<M>,
    /// The set's starting values as the bootstrap marker carries them:
    /// what a `Restart` it leads enters.
    marked: Marked,
    /// The inputs' names, in the lane's order.
    inputs: Vec<String>,
    asked: Asked,
    /// The last reason logged for an entry not formed.
    unformed: String,
    /// The instance's write-ahead, ns.
    ahead: u64,
    rejoin: Rejoin,
    /// The exit the restart rules stopped the replica with: it starts
    /// again on its store, as `store_full` does.
    rejoined: Arc<Mutex<Option<Exit>>>,
    /// The replica's [`Replica::built`].
    built: Arc<AtomicBool>,
    /// How many times this leader stamped a `Restart` again.
    restamps: u32,
    /// For each peer slot, the incarnation this leader has yet to add and
    /// when it first heard it, on its own clock: one entry per slot.
    first_heard: BTreeMap<String, (NodeId, u64)>,
    observer: Observer,
    checks: Checks,
    /// The observer of raises from the set's starting timing, made once
    /// the log holds it.
    timings: Option<(Timing, Timings)>,
    floor: InputFloor,
    raise_refused: Arc<AtomicU64>,
    raise_capped: Arc<AtomicBool>,
    /// The API, inside a cluster: it classifies a committed `unknown`
    /// `Departure` ([`Form::classify`]).
    kube: Option<Arc<Kube>>,
    /// The API read [`Form::classify`] keeps in flight across turns, with
    /// the voters and slot ordinals it reads for.
    reading: Option<tokio::task::JoinHandle<Classified>>,
    /// The voters [`Form::classify`] read the API for.
    classified: BTreeSet<NodeId>,
    /// The API error [`Form::classify`] logged last.
    told: String,
    /// The peer a turn dials first: the first one the last cut-off turn
    /// did not reach.
    resume: usize,
    /// The `Timing` or `Restart` write in flight, until openraft answers
    /// it.
    writing: Option<tokio::task::JoinHandle<()>>,
    /// The epochs the voter's channels admit by.
    epochs: Epochs,
    /// Slot 0's first start, until it initialised the set or exited.
    boot: Option<Boot>,
}

impl<M: Marker + Send + Sync> Form<M> {
    /// The boot guard: slot 0 at a first start initialises the set alone
    /// only once it has heard every other slot since that slot's contact
    /// last broke and none of them in a group. The restart rules' period
    /// before it folds every group epoch heard, in a report or a refusal,
    /// into the restart record, and a call admitted would have given the
    /// store one. Holding an epoch or a vote, or finding the marker
    /// another start created, it initialises nothing and exits 75: it
    /// starts again on its store and joins as for a present marker, so a
    /// set whose marker is gone never gets a second group beside the one
    /// that lives. Returns the boot while some slot is unheard, or heard
    /// in a group the record does not hold yet.
    async fn boot(&mut self, mut boot: Boot) -> Option<Boot> {
        let record = self.store.record().unwrap_or_default();
        let latest = self.exchange.latest();
        let grouped = latest.values().any(|l| l.standing.group_epoch.is_some());
        let decision = first_start(
            &record,
            &self.epochs,
            grouped,
            latest.len() + 1 >= self.target,
            &mut boot.claim,
        )
        .await;
        match decision {
            Ok(FirstStart::Wait) => return Some(boot),
            Ok(FirstStart::Initialise) => {
                if let Err(e) = self.initialise(boot.alone).await {
                    self.stop(e);
                }
            }
            Ok(FirstStart::Rejoin(cause, why)) => {
                if let Err(e) = self
                    .store
                    .update(|r| *r.rejoins.entry(cause.into()).or_default() += 1)
                {
                    self.stop(exit(e));
                    return None;
                }
                log::log(
                    events::REPLICA_REJOIN,
                    &format!("rejoin: {why}"),
                    json!({"cause": cause}),
                );
                self.stop(exit(Error::Restarted(why)));
            }
            Err(e) => self.stop(e),
        }
        None
    }

    /// Initialises the set alone under the epoch taken at first start.
    async fn initialise(&mut self, alone: BTreeMap<NodeId, Member>) -> Result<(), Exit> {
        if !self.built.load(Ordering::Acquire) {
            self.exchange.with(|c, _| c.set_built(true, false));
            self.built.store(true, Ordering::Release);
        }
        self.raft
            .initialize(alone)
            .await
            .map_err(|e| Exit::error(format!("initialise the set: {e}")))
    }

    /// Stops the replica with `exit`, as the restart rules do.
    fn stop(&self, exit: Exit) {
        *self.rejoined.lock().unwrap_or_else(|e| e.into_inner()) = Some(exit);
    }

    /// A joiner has joined once its log holds the known commit and it
    /// knows the timing in force: a peer of no common wire version is
    /// then declined, no longer a refusal it exits on. Every replica's
    /// contact core takes its join as done once its log is applied
    /// through the known commit ([`Contact::set_joined`]). A leader within its
    /// quorum then enters the first timing entry, adds every peer the
    /// configuration lacks as a learner and promotes learners by
    /// [`membership::next`], each that reports the set's config hash.
    /// Voters whose scale-in `Departure` committed are removed two at a
    /// time and never added back, though `MFDK_PEERS` names them. A
    /// committed joint configuration, which a leader that lost leadership
    /// leaves, it completes to its new half, adding no learner before
    /// ([`next_voters`]). openraft answers a write only once it commits
    /// or is truncated, which one entered after its quorum went silent may
    /// never be, and the restart rules run at the start of every turn: the
    /// adds and the change of a turn wait one [`TURN`] between them, from
    /// the turn's start ([`within`]), as do the Hellos it dials; a step not
    /// begun by then goes on at the next turn, which dials first the peers
    /// this one did not reach. The `Timing` or `Restart` write runs on a
    /// task of its own, one at a time, so no copy of it commits after it.
    async fn turn(&mut self) {
        let deadline = tokio::time::Instant::now() + TURN;
        if self.advance_startup().await {
            return;
        }
        let m = self.raft.metrics().borrow().clone();
        let (timing_known, restarted, logged) = {
            let commands = self.commands.get();
            let observed = commands.observed();
            (
                !observed.timing.is_empty(),
                observed.restarted,
                observed.starting,
            )
        };
        if self.built.load(Ordering::Acquire) {
            let start = restarted.map_or(0, |(_, _, start)| start);
            self.exchange.with(|c, _| reset(c, start));
        }
        let caught_up = self.exchange.with(|c, now| {
            let caught_up = c.known_commit().is_some_and(|k| m.last_applied >= Some(k));
            if caught_up {
                c.set_joined(now);
            }
            caught_up
        });
        if timing_known
            && caught_up
            && let Some(endpoint) = self.endpoint.take()
        {
            endpoint.joined();
        }
        if m.state != ServerState::Leader || !self.exchange.may_lead() {
            return;
        }
        // A `Timing` or `Restart` in the log is waited for in the applied
        // state, never proposed again: on a leader that cannot commit, as
        // a lead taken up again on its own store beside emptied ones, a
        // turn that proposed one would wait on it, and the restart rules
        // with it.
        if self.unapplied(&m).await {
            return;
        }
        let now = tai_now();
        let missed = missed(restarted, now, &self.timing, || {
            !self.built.load(Ordering::Acquire)
                && self.exchange.with(|c, now| c.donor(now).is_none())
        });
        if !timing_known || missed.is_some() {
            // One at a time: a copy entered while an earlier one is in the
            // log unanswered would commit after it, and the engines reset
            // at the start of the last `Restart` applied.
            if self.writing.as_ref().is_some_and(|w| !w.is_finished()) {
                return;
            }
            let restamps = match missed {
                Some(_) => {
                    self.restamps += 1;
                    let lead = lead(&self.timing, self.restamps);
                    log::log(
                        events::REPLICA_RESTAMPED,
                        &format!(
                            "restamped the restart: restamp {}, lead {} ms",
                            self.restamps,
                            lead / 1_000_000
                        ),
                        serde_json::json!({"restamps": self.restamps, "lead_ns": lead}),
                    );
                    self.restamps
                }
                None => 0,
            };
            // Off the reference grid: the leader's turn runs on the log's
            // runtime, which has no index math, and the entry carries the
            // values every engine holds from its start, so where it applies
            // changes no tick.
            let entry = Entry {
                e_ns: now,
                floor_ns: now,
                // Stamped one lead cap ahead, so every voter knows it by
                // its apply deadline.
                body: match missed.or(self.rejoin.formed()) {
                    Some((cause, formed_ns)) => {
                        // A restamp enters the starting timing its
                        // `Restart` entered, whichever leader formed it.
                        let entered = match missed {
                            Some(_) => logged.map(|timing| (timing, cause)),
                            None => self.restart_values(cause).await,
                        };
                        let Some((timing, cause)) = entered else {
                            return;
                        };
                        Body::Restart {
                            timing,
                            // g and w are the Restart's own, the maxima
                            // while no Timing entry raises them.
                            start_ns: restart_at(
                                formed_ns,
                                now,
                                &self.timing,
                                restamps,
                                self.ahead,
                            ),
                            formed_ns,
                            cause,
                        }
                    }
                    // The marker's, once read, on a slot 0 restarted
                    // before its first turn.
                    None => Body::Timing {
                        timing: match self.starting("first timing entry", Some(self.timing)) {
                            Some(timing) => timing,
                            None => return,
                        },
                        apply_ns: now + self.timing.cap,
                    },
                },
            };
            let mut entries = match entry.body {
                Body::Timing { .. } => self.absent(now),
                _ => Vec::new(),
            };
            entries.push(entry);
            let raft = self.raft.clone();
            self.writing = Some(tokio::spawn(async move {
                for bytes in entries.iter().filter_map(Entry::encoded) {
                    if raft.client_write(bytes).await.is_err() {
                        return;
                    }
                }
            }));
            return;
        }
        self.raise(deadline).await;
        let membership = m.membership_config.membership().clone();
        self.classify(|v| membership.get_node(&v)).await;
        let configs = membership.get_joint_config();
        let nodes: BTreeSet<NodeId> = membership.nodes().map(|(id, _)| *id).collect();
        let scaled_in: Vec<NodeId> = self.exchange.with(|c, _| c.leaving());
        let added = |id: &NodeId| nodes.contains(id) || scaled_in.contains(id);
        // A learner added to a joint configuration commits only on a
        // majority of both halves, which its completion does not need.
        let peers = match configs.as_slice() {
            [_] => &self.peers[..],
            _ => &[],
        };
        let first = self.resume;
        for k in (0..peers.len()).map(|i| (first + i) % peers.len()) {
            // A Hello that hangs ends the turn; the peers after it go
            // first at the next, so one that never answers holds up no
            // other.
            if tokio::time::Instant::now() >= deadline {
                self.resume = k;
                break;
            }
            let p = &peers[k];
            if self.exchange.peer_of(&p.slot).is_some_and(|id| added(&id)) {
                continue;
            }
            // Its node id and incarnation are what its Hello says.
            let Some(Ok(hello)) = within(deadline, self.network.hello(&p.slot, &p.log)).await
            else {
                continue;
            };
            if added(&hello.node) {
                continue;
            }
            let quorum = |t| self.exchange.with(|c, _| c.heard_after(t));
            if !admits(
                &mut self.first_heard,
                &p.slot,
                hello.node,
                tai_now(),
                quorum,
            ) {
                continue;
            }
            let node = Member {
                addr: p.log.clone(),
                slot: hello.slot,
                incarnation_seq: hello.incarnation_seq,
            };
            let added = within(deadline, self.raft.add_learner(hello.node, node, false)).await;
            // One cut off is asked for again at a later turn.
            if let Some(added) = added {
                self.rejoin.changes.note("add_learner", &added);
            }
        }
        let last = m.last_log_index;
        let matched = |id: &NodeId| {
            m.replication
                .as_ref()
                .and_then(|r| r.get(id).copied().flatten())
                .map(|l| l.index)
        };
        let learners: Vec<Learner> = self.exchange.with(|c, _| {
            membership
                .learner_ids()
                .map(|id| Learner {
                    id,
                    caught_up: matched(&id).is_some() && matched(&id) >= last,
                    same_config: c.same_config(id),
                })
                .collect()
        });
        let committed = m.last_applied >= *m.membership_config.log_id();
        let to = next_voters(
            configs,
            committed,
            &learners,
            &scaled_in,
            self.target,
            timing_known,
        );
        if let Some(to) = to {
            let changed = within(deadline, self.raft.change_membership(to, false)).await;
            if let Some(changed) = changed {
                self.rejoin.changes.note("change_membership", &changed);
            }
        }
    }
    /// Returns true when startup or rejoin consumes this turn.
    async fn advance_startup(&mut self) -> bool {
        if self.rejoined.lock().is_ok_and(|e| e.is_some()) {
            return true;
        }
        if let Err(e) = self.rejoin.period(&self.raft, &self.exchange).await {
            *self.rejoined.lock().unwrap_or_else(|e| e.into_inner()) = Some(exit(e));
            return true;
        }
        if let Some(boot) = self.boot.take() {
            self.boot = self.boot(boot).await;
            return true;
        }
        false
    }
}

impl<M: Marker + Send + Sync> Form<M> {
    /// The set's starting timing as the bootstrap marker carries it, for
    /// the entry `what` names. `local` stands in for a marker read that
    /// found none, absent or without values, never for one unread. While
    /// there is none, each new reason why is logged.
    fn starting(&mut self, what: &str, local: Option<Timing>) -> Option<Timing> {
        let marked = self.marked.lock().unwrap_or_else(|e| e.into_inner());
        let why = match &*marked {
            Ok(s) => return Some(s.timing),
            Err(Unmarked::Absent | Unmarked::Without) if local.is_some() => return local,
            Err(why) => why.to_string(),
        };
        drop(marked);
        self.unformed(what, why);
        None
    }

    /// The inputs the first read found no flow of, down from the start of
    /// the timeline: the first ticks start up to the margin before `now`.
    /// The entries lie in the log before the first timing entry, which
    /// every lane waits for. Else the first reads would fail until the vote
    /// took the input down, and an engine with a memory resets it after
    /// failed reads, each at a tick of its own. Every voter learns them
    /// after their apply point and holds them unresolved until the leader
    /// lets them stand.
    fn absent(&self, now: u64) -> Vec<Entry> {
        let marked = self.marked.lock().unwrap_or_else(|e| e.into_inner());
        let absent = marked.as_ref().map_or(&[][..], |s| &s.default_floor);
        (0..)
            .zip(&self.inputs)
            .filter(|(_, name)| absent.contains(name))
            .map(|(input, _)| Entry {
                e_ns: now,
                floor_ns: now,
                body: Body::InputLiveness {
                    input,
                    live: false,
                    apply_ns: 0,
                },
            })
            .collect()
    }

    /// Logs why no entry `what` names formed, once for each new reason.
    fn unformed(&mut self, what: &str, why: String) {
        if why != self.unformed {
            log::log(
                events::REPLICA_MARKER_UNREAD,
                &format!("no {what} formed: bootstrap marker: {why}"),
                Value::Null,
            );
            self.unformed = why;
        }
    }

    /// The starting timing a `Restart` this leader forms enters, and its
    /// cause: the bootstrap marker's. Where the marker is absent, the
    /// leader takes the set's starting values from a read of the inputs,
    /// asked of the supervisor, and creates the marker carrying them, as
    /// a first start does; the `Restart` carries the cause `first_start`.
    async fn restart_values(&mut self, cause: Cause) -> Option<(Timing, Cause)> {
        let absent = matches!(
            *self.marked.lock().unwrap_or_else(|e| e.into_inner()),
            Err(Unmarked::Absent)
        );
        if !absent {
            return self.starting("restart", None).map(|t| (t, cause));
        }
        let read = {
            let mut asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
            match asked.take() {
                Some(Some(read)) => read,
                _ => {
                    *asked = Some(None);
                    return None;
                }
            }
        };
        match self.marker.claim(&read).await {
            Ok(true) => {
                let timing = read.timing;
                *self.marked.lock().unwrap_or_else(|e| e.into_inner()) = Ok(read);
                Some((timing, Cause::FirstStart))
            }
            // Created meanwhile: `read_again` reads it.
            Ok(false) => None,
            Err(e) => {
                self.unformed("restart", e.to_string());
                None
            }
        }
    }

    /// Enters the timing the engines' requirements and the committed
    /// input flows' floors raise to, up to the allowance and within the
    /// checks the set started with ([`Checks`]): the latest timing entered
    /// is the one raised from, so a raise not yet in force is not entered
    /// again. A requirement refused by either counts as capped. A lowering
    /// due while an engine voter is not heard is dropped
    /// ([`Contact::may_enter`]) and is due again after the same wait. The
    /// write shares the turn's [`TURN`], cut off at `deadline`.
    async fn raise(&mut self, deadline: tokio::time::Instant) {
        let now = tai_now();
        let (latest, floors, starting) = {
            let commands = self.commands.get();
            let observed = commands.observed();
            let latest = observed.timing.last().map(|(_, t)| *t);
            (latest, observed.floors(now, &self.floor), observed.starting)
        };
        let Some(starting) = starting else {
            return;
        };
        // Bounded by the set's starting values, whichever replica leads.
        let timings = match &mut self.timings {
            Some((s, timings)) if *s == starting => timings,
            slot => &mut slot.insert((starting, (self.observer)(starting.into()))).1,
        };
        let required = self.exchange.with(|c, now| c.requirements(now));
        let fits = |to: &Timing| latest.is_none_or(|from| self.checks.allow(&starting, &from, to));
        let seen = timings.observe(latest, &required, floors, fits, now);
        if seen.capped != self.raise_capped.swap(seen.capped, Ordering::Relaxed) && seen.capped {
            self.raise_refused.fetch_add(1, Ordering::Relaxed);
        }
        let (Some(from), Some(to)) = (latest, seen.to) else {
            return;
        };
        if !self.exchange.with(|c, now| c.may_enter(&from, &to, now)) {
            return;
        }
        let entry = Entry {
            e_ns: now,
            floor_ns: now,
            // One lead cap ahead, the longer of the two, so every voter
            // knows it by its apply deadline.
            body: Body::Timing {
                timing: to,
                apply_ns: now + from.cap.max(to.cap),
            },
        };
        if let Some(bytes) = entry.encoded() {
            let _ = within(deadline, self.raft.client_write(bytes)).await;
        }
    }

    /// Whether the log holds a `Timing` or `Restart` entry not yet applied.
    async fn unapplied(&mut self, m: &RaftMetrics<NodeId, Member>) -> bool {
        let from = m.last_applied.map_or(0, |l| l.index + 1);
        let Some(last) = m.last_log_index.filter(|&last| last >= from) else {
            return false;
        };
        let read = self.store.try_get_log_entries(from..=last).await;
        read.unwrap_or_default().iter().any(|e| match &e.payload {
            EntryPayload::Normal(body) => Entry::decode(body)
                .is_ok_and(|e| matches!(e.body, Body::Timing { .. } | Body::Restart { .. })),
            _ => false,
        })
    }

    /// Reads the StatefulSet's `spec.replicas` once for the voters whose
    /// `unknown` `Departure` committed ([`Contact::unclassified`]), as the
    /// classifier does, again while the API does not answer, and scales in
    /// each whose slot, `member` names, is at or above it
    /// ([`Contact::scale_in`]); it is then removed as for a scale-in. The
    /// read stays in flight across turns, one at a time, and a turn takes
    /// its answer once it came: a turn waits on no API, so a slow one holds
    /// up no membership change.
    async fn classify<'a>(&mut self, member: impl Fn(NodeId) -> Option<&'a Member>) {
        let Some(kube) = self.kube.clone() else {
            return;
        };
        if let Some(read) = self.reading.take_if(|r| r.is_finished()) {
            match read.await {
                Ok((voters, Ok(api))) => {
                    for (voter, ordinal) in voters {
                        self.classified.insert(voter);
                        if ordinal >= api.replicas {
                            self.exchange.with(|c, _| c.scale_in(voter));
                        }
                    }
                    self.told.clear();
                }
                Ok((_, Err(e))) => {
                    let e = e.to_string();
                    if e != self.told {
                        log::log(
                            events::DEPARTURE_API,
                            &format!("departure: the API: {e}"),
                            Value::Null,
                        );
                    }
                    self.told = e;
                }
                Err(_) => {}
            }
        }
        if self.reading.is_some() {
            return;
        }
        let unclassified: Vec<(NodeId, u32)> = (self.exchange.with(|c, _| c.unclassified()))
            .into_iter()
            .filter(|v| !self.classified.contains(v))
            .filter_map(|v| Some((v, member(v)?.slot.parse().ok()?)))
            .collect();
        if !unclassified.is_empty() {
            let read = async move { (unclassified, kube.statefulset().await) };
            self.reading = Some(tokio::spawn(read));
        }
    }
}

/// Takes the newest read of the revision a roll moves the engines to: none
/// where it failed or nothing was asked, whatever an earlier one said.
fn keep_target<E>(target: &Mutex<Option<u64>>, read: Result<Option<u64>, E>) {
    *target.lock().unwrap_or_else(|e| e.into_inner()) = read.unwrap_or(None);
}

/// Keeps `target`, the revision a roll moves the engines to, read every
/// [`TARGET`] while this replica leads and the engines' keys differ, and
/// forgets it otherwise: a target of an earlier roll or an earlier lead
/// would hand the output back. There is none outside a cluster or while
/// the read fails.
async fn follow_target(
    kube: Option<Arc<Kube>>,
    raft: Raft,
    exchange: Arc<Exchange>,
    target: Arc<Mutex<Option<u64>>>,
) {
    let mut told = String::new();
    loop {
        let leads = raft.metrics().borrow().state == ServerState::Leader && exchange.may_lead();
        let mut answer = Ok(None);
        if leads && exchange.with(|c, now| c.mixed_keys(now)) {
            if let Some(kube) = &kube {
                answer = kube.target().await.map(Some);
            }
            let failed = answer.as_ref().err().map(ToString::to_string);
            let failed = failed.unwrap_or_default();
            if failed != told && !failed.is_empty() {
                log::log(
                    events::REPLICA_TARGET_UNREAD,
                    &format!("roll: the API: {failed}"),
                    Value::Null,
                );
            }
            told = failed;
        }
        keep_target(&target, answer);
        tokio::time::sleep(TARGET).await;
    }
}

/// The voters to change to from the newest configuration, `configs`: one
/// voter set, or the old and the new half of a joint one, and whether it
/// is `committed`. openraft leaves a change in its joint configuration
/// when the leader that began it loses leadership before the second step
/// commits, and every election, commit and clock check then needs a
/// majority of both halves: a committed joint configuration changes to
/// its new half. One voter set changes by [`membership::next`], towards
/// the instance's `target`. `scaled_in` are the voters whose scale-in
/// `Departure` committed: none of them is promoted again, and while some
/// are still voters the target is the voters that stay, so they are
/// removed. Once all are removed the instance's target holds again, and
/// the other learners are promoted towards it.
fn next_voters(
    configs: &[BTreeSet<NodeId>],
    committed: bool,
    learners: &[Learner],
    scaled_in: &[NodeId],
    target: usize,
    timing: bool,
) -> Option<BTreeSet<NodeId>> {
    let voters = match configs {
        [voters] => voters,
        [_, new] if committed => return Some(new.clone()),
        _ => return None,
    };
    let learners: Vec<Learner> = learners
        .iter()
        .copied()
        .filter(|l| !scaled_in.contains(&l.id))
        .collect();
    let leaving: Vec<NodeId> = scaled_in
        .iter()
        .copied()
        .filter(|v| voters.contains(v))
        .collect();
    let target = match leaving.is_empty() {
        true => target,
        false => target.min(voters.len() - leaving.len()),
    };
    membership::next(voters, &learners, &leaving, target, timing)
}

/// `step`, cut off at `deadline`, the end of the turn it runs in: the
/// writes a turn waits on share one [`TURN`] between them. `None` once cut
/// off, or past `deadline` without polling `step`: `timeout_at` polls it
/// once even then, and openraft enters a change on its first poll.
async fn within<F: std::future::Future>(
    deadline: tokio::time::Instant,
    step: F,
) -> Option<F::Output> {
    if tokio::time::Instant::now() >= deadline {
        return None;
    }
    tokio::time::timeout_at(deadline, step).await.ok()
}

/// The fence of a replica's lane, on its tick thread: it hands each tick
/// to its [`Decider`] over a wait-free ring and takes the answer from
/// another, so it never allocates, locks or blocks.
pub struct ContactFence {
    /// Each tick, and whether the tick thread's [`Catch`] skipped it.
    asks: Producer<(Held, bool)>,
    /// The ticks the reducer halted, for the decider to report withheld.
    halted: Producer<Held>,
    answers: Consumer<(u64, Answer)>,
    /// An answer for a tick after the one asked about last, kept until
    /// the lane asks about that tick.
    ahead: Option<(u64, Answer)>,
    /// The tick handed over last.
    asked: Option<u64>,
    /// The tick last answered [`Answer::Shadow`], and whether its grains
    /// are the first of their TAI second.
    shadowed: Option<(u64, bool, u64)>,
    /// Hashes what `process` computed of a tick withheld in shadow.
    shadow: Shadow,
    /// The units [`ContactFence::shadow`] hashed, for the decider to
    /// record. A unit the ring has no room for is not recorded, as one
    /// never hashed, and counted in `unrecorded`.
    units: Producer<UnitRecord>,
    unrecorded: Arc<AtomicU64>,
    /// The starts of the ticks the catch skipped, in order, and the one
    /// taken from them last.
    skips: Consumer<u64>,
    skip: Option<u64>,
    /// [`Replica::committed_late`].
    late: Arc<AtomicU64>,
    /// Where the lane's scheduler hands over the clock steps it detects.
    clock: Arc<ClockSteps>,
    /// The thread to wake with each tick handed over, once
    /// [`Decider::wait`] ran on it.
    decider: Arc<OnceLock<Thread>>,
}

/// The decider's answer on a tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Commit,
    Withhold,
    /// Withheld in shadow and for nothing else: computed, from a state
    /// that did not diverge, on a verified clock and not degraded, so what
    /// `process` computed is hashed ([`Shadow`]). `whole_second`: the
    /// tick's grains are the first of their TAI second.
    Shadow {
        whole_second: bool,
        fingerprint: u64,
    },
}

/// The decider of a replica's lane, off RT: each [`Decider::turn`] steps
/// the ticks the fence handed over on the contact core, oldest first, per
/// output, and answers each committed once [`withhold::step`] commits
/// every output of it, withheld once it withholds any.
pub struct Decider {
    /// [`ContactFence::decider`].
    thread: Arc<OnceLock<Thread>>,
    exchange: Arc<Exchange>,
    commands: Live,
    /// Where each output may switch keys.
    splices: Vec<Splice>,
    /// Whether each output's units are grains, each completed at its own
    /// tick, or audio pages ([`page`]).
    discrete: Vec<bool>,
    /// Whether each output is hashed: not at L2. A unit of an output not
    /// hashed is never compared.
    hashed: Vec<bool>,
    /// Each output's IS-05 command, by which a connection switches it off,
    /// and whether it is hashed at the tick being decided: one switched off
    /// is not, as no replica writes it.
    senders: Vec<String>,
    hashed_now: Vec<bool>,
    /// The samples of an audio tick.
    block: u64,
    asks: Consumer<(Held, bool)>,
    /// The ticks the reducer halted, which the lane withholds itself.
    halted: Consumer<Held>,
    answers: Producer<(u64, Answer)>,
    /// The units the fence hashed of ticks withheld in shadow.
    units: Consumer<UnitRecord>,
    /// The domain rate, at whose TAI seconds a grain is hashed whole.
    rate: Rate,
    /// The units the fence dropped on a full ring, and how many of them
    /// were logged.
    unrecorded: (Arc<AtomicU64>, u64),
    /// The clock steps the lane's scheduler detects, and the clock guard g
    /// it detects them by.
    clock: Arc<ClockSteps>,
    /// The ticks handed over and not answered yet, oldest first, each
    /// with whether the catch skipped it, and each output's decision so
    /// far on the oldest.
    open: VecDeque<(Held, bool)>,
    decided: Vec<Option<bool>>,
    /// Per output, the branch of the withhold step last logged.
    branches: Vec<Option<withhold::Branch>>,
    /// The ticks `process` panicked at, from the tick thread, with the
    /// panics' payloads to drop here.
    faults: Consumer<(u64, Payload)>,
    /// The halt the tick thread reads.
    view: Arc<HaltView>,
    /// The Voids of commands this state had applied, as last logged.
    reversals: u64,
    record: &'static Record,
    /// [`Replica::committed_late`].
    late: Arc<AtomicU64>,
    /// The tick of the fault the record held at start, until a tick at or
    /// after it is processed: that fault has ended, and the record is
    /// cleared. 0 for a fault in no call.
    recorded: Option<u64>,
    /// [`Replica::keyed`].
    keyed: Arc<AtomicU64>,
    /// Whether an output of the oldest tick was withheld for another cause
    /// than the replica's key.
    other_cause: bool,
    /// Whether the divergence in force was logged, at the first tick
    /// withheld under it.
    told_diverged: bool,
    /// Whether a fault on no command that is this engine's alone makes it
    /// leave for a resync: this run committed a tick, or started with a
    /// fault record. Otherwise it stays halted: one that faults again as
    /// soon as it is back would restart without end.
    leaves: bool,
    /// No unverified page can include a tick skipped or withheld for
    /// another reason, even when shadow was already in force.
    clean_from: u64,
    /// The end of the newest tick stepped.
    stepped: u64,
    /// The newest tick stepped: the lane withheld those between it and the
    /// next one handed over itself.
    newest: Option<u64>,
}

/// The fence of `replica`'s lane, its decider and its tick thread's
/// [`Catch`], for outputs that switch keys at `splices` and whose units
/// are grains where `discrete` says, each in output order, else audio
/// pages of ticks of `block` samples. `shadow` hashes what `process`
/// computed of a tick withheld in shadow. The catch reads the commands
/// each tick applies from `applied`, which the reducer feeds.
pub fn fence(
    replica: &Replica,
    splices: Vec<Splice>,
    discrete: Vec<bool>,
    block: u64,
    applied: Consumer<Applied>,
    shadow: Shadow,
) -> (ContactFence, Decider, Catch) {
    let (ask, asks) = ring(IN_FLIGHT);
    let (halt, halted) = ring(IN_FLIGHT);
    let (answer, answers) = ring(IN_FLIGHT);
    let (unit, units) = ring(IN_FLIGHT);
    let (fault, faults) = ring(4);
    let (skip, skips) = ring(IN_FLIGHT);
    let view = Arc::new(HaltView::default());
    let g = replica.exchange.with(|c, now| c.timing(now).g);
    let clock = Arc::new(ClockSteps::new(g));
    let thread = Arc::new(OnceLock::new());
    let hashed = (0..splices.len()).map(|o| shadow.hashes(o)).collect();
    let (rate, unrecorded) = (shadow.rate(), Arc::new(AtomicU64::new(0)));
    let fence = ContactFence {
        asks: ask,
        halted: halt,
        answers,
        ahead: None,
        asked: None,
        shadowed: None,
        shadow,
        units: unit,
        unrecorded: unrecorded.clone(),
        skips,
        skip: None,
        late: replica.committed_late.clone(),
        clock: clock.clone(),
        decider: thread.clone(),
    };
    let decider = Decider {
        thread,
        exchange: replica.exchange.clone(),
        commands: replica.commands.clone(),
        decided: vec![None; splices.len()],
        branches: vec![None; splices.len()],
        hashed_now: vec![false; splices.len()],
        splices,
        discrete,
        hashed,
        senders: Vec::new(),
        block,
        asks,
        halted,
        answers: answer,
        units,
        rate,
        unrecorded: (unrecorded, 0),
        clock,
        open: VecDeque::with_capacity(IN_FLIGHT),
        faults,
        view: view.clone(),
        reversals: 0,
        late: replica.committed_late.clone(),
        record: replica.record,
        recorded: replica
            .recorded
            .as_ref()
            .map(|f| f.call.as_ref().map_or(0, |c| c.tick)),
        keyed: replica.keyed.clone(),
        other_cause: false,
        told_diverged: false,
        leaves: replica.recorded.is_some(),
        clean_from: 0,
        stepped: 0,
        newest: None,
    };
    let catch = Catch::new(replica.record, view, (fault, skip), applied);
    (fence, decider, catch)
}

impl Fence for ContactFence {
    fn decide(&mut self, held: &Held, _now: u64) -> Option<bool> {
        self.ask(held);
        while let Some((tick, answer)) = self.ahead.take().or_else(|| self.answers.pop()) {
            if tick == held.tick {
                self.shadowed = match answer {
                    Answer::Shadow {
                        whole_second,
                        fingerprint,
                    } => Some((tick, whole_second, fingerprint)),
                    _ => None,
                };
                return Some(answer == Answer::Commit);
            }
            // The decider answers ahead of the lane: an answer for a later
            // tick waits until the lane asks about it.
            if tick > held.tick {
                self.ahead = Some((tick, answer));
                return None;
            }
            if answer == Answer::Commit {
                self.late.fetch_add(1, Ordering::Relaxed);
            }
        }
        None
    }

    /// Hands `held` to the decider once, after every tick before it.
    fn ask(&mut self, held: &Held) -> bool {
        if self.asked.is_some_and(|asked| asked >= held.tick) {
            return true;
        }
        let skipped = self.skipped(held.times.start);
        let pushed = self.asks.push((*held, skipped)).is_ok();
        if pushed {
            self.asked = Some(held.tick);
            if let Some(decider) = self.decider.get() {
                decider.unpark();
            }
        }
        pushed
    }

    fn halted(&mut self, held: &Held) {
        // Full, it leaves the tick unreported: a peer then waits it out.
        let _ = self.halted.push(*held);
    }

    fn clock(&self) -> Option<Arc<ClockSteps>> {
        Some(self.clock.clone())
    }

    fn clock_fenced(&self, earliest: u64) -> bool {
        self.clock.fences(earliest)
    }

    /// Hashes the units `content` completes when the decider withheld
    /// tick `tick` in shadow alone, for the decider to record as this
    /// replica's own: a unit equal to the committed one resumes it.
    fn withheld(&mut self, tick: u64, output: usize, content: Content<'_>) {
        let Some((shadowed, whole_second, fingerprint)) = self.shadowed else {
            return;
        };
        if shadowed == tick {
            let units = &mut self.units;
            let unrecorded = &self.unrecorded;
            self.shadow
                .unit_with(tick, fingerprint, whole_second, output, content, |u| {
                    if units.push(u).is_err() {
                        unrecorded.fetch_add(1, Ordering::Relaxed);
                    }
                });
        }
    }
}

impl ContactFence {
    /// Whether the catch skipped the tick that starts at `start`. The
    /// catch records the ticks it skips in tick order and the fence is
    /// asked in tick order, so every start below `start` is passed by.
    fn skipped(&mut self, start: u64) -> bool {
        loop {
            match self.skip {
                Some(s) if s >= start => return s == start,
                _ => match self.skips.pop() {
                    Some(s) => self.skip = Some(s),
                    None => return false,
                },
            }
        }
    }
}

impl Decider {
    /// Takes the IS-05 command of each output, in the lane's order.
    pub fn senders(&mut self, commands: Vec<String>) {
        self.senders = commands;
    }

    /// Waits on the calling thread, which takes the turns, until the fence
    /// hands over a tick, [`POLL_NS`] at most: a tick waiting for contact
    /// or evidence is stepped again then.
    pub fn wait(&self) {
        self.thread.get_or_init(thread::current);
        thread::park_timeout(Duration::from_nanos(POLL_NS));
    }

    /// The branch of the withhold step last logged for `output`.
    pub fn branch(&self, output: usize) -> Option<withhold::Branch> {
        self.branches[output]
    }

    /// Takes the ticks the fence handed over, steps each output of the
    /// oldest not decided yet, and answers it once it is decided, then
    /// the next, until one waits: a turn decides every tick handed over
    /// that can be decided by then, however many ticks a turn spans. One
    /// unanswered at its last instant is dropped: the lane withheld it
    /// then, so its member flows hold INVALID, the voter withdraws from
    /// it on, and it counts in [`Replica::committed_late`] when an output
    /// of it was committed. A clock step the scheduler detected before it
    /// handed a tick over is taken first, and fences every tick whose
    /// earliest commit comes before the clock is verified again: each is
    /// withheld. Once verified, the fence is released. `math` gives the
    /// time of an audio output's switch point.
    pub fn turn(&mut self, math: &impl IndexMath) {
        while self.open.len() < IN_FLIGHT
            && let Some(ask) = self.asks.pop()
        {
            self.open.push_back(ask);
        }
        // The fence's hashes of the ticks withheld in shadow, this
        // replica's own units: each compares the units it awaits.
        if let Some(first) = self.units.pop() {
            let units = &mut self.units;
            self.exchange.with(|c, _| {
                c.record_shadow_unit(first);
                while let Some(u) = units.pop() {
                    c.record_shadow_unit(u);
                }
            });
        }
        while let Some(held) = self.halted.pop() {
            let t = held.times;
            self.exchange.with(|c, _| {
                for output in 0..self.decided.len() {
                    let tick = Tick {
                        output: output as u16,
                        index: held.tick,
                        start: t.start,
                        end: t.end,
                        due: t.due,
                    };
                    withhold::halted(c, &tick, held.allowance);
                }
            });
        }
        let unrecorded = self.unrecorded.0.load(Ordering::Relaxed);
        if unrecorded > self.unrecorded.1 {
            self.unrecorded.1 = unrecorded;
            log::log(
                events::REPLICA_SHADOW_UNRECORDED,
                &format!("{unrecorded} units withheld in shadow not recorded: ring full"),
                json!({"units": unrecorded}),
            );
        }
        // Read before the take: a step counted later is taken later, and
        // keeps its fence until then.
        let steps = self.clock.count();
        if self.clock.take().is_some() {
            // At the time of this call: report periods may have run since the
            // scheduler noted the step, and the contact core counts them.
            self.exchange.with(|c, now| c.clock_step(now));
        }
        if self.clock.fences(u64::MAX) {
            self.exchange.with(|c, now| {
                if c.clock_verified(now) {
                    self.clock.release(steps, now);
                }
            });
        }
        // After the asks: a fault the tick thread raised before it handed
        // a tick over is in by then, so that tick is halted when decided.
        {
            let mut c = self.commands.get();
            let mut taken = None;
            while let Some((at, payload)) = self.faults.pop() {
                drop(payload);
                c.halt(Stage::Process, at, None);
                taken = Some(at);
            }
            self.view.publish(Halts::new(c.halt_intervals()), taken);
            if c.reversals() > self.reversals {
                self.reversals = c.reversals();
                if let Some(o) = crate::obs::get() {
                    o.reversals(self.reversals);
                }
                log::log(
                    events::FAULT_REVERSAL,
                    &format!(
                        "{} commands voided for a fault after their ticks were on air",
                        self.reversals
                    ),
                    json!({"voided": self.reversals}),
                );
            }
        }
        while self.step(math) {}
    }

    /// Steps the oldest tick handed over, if any, and answers it once it
    /// is decided; whether it answered or dropped it.
    fn step(&mut self, math: &impl IndexMath) -> bool {
        let mut open = self.open.front().copied();
        let mut later = Vec::new();
        let (fault, halted, diverged, applied, read, halts, ends) = {
            let mut c = self.commands.get();
            // The tick was processed before the fence asked; one halted
            // was not, and its fault keeps the state from before it. A
            // tick the catch skipped was not processed, whatever the
            // commands say of it now.
            let halted = open.map(|(h, skipped)| skipped || c.halts(h.times.start));
            if let (Some((held, _)), Some(false)) = (open, halted) {
                c.processed(held.times.start);
            }
            if let Some((held, _)) = open {
                for (o, now) in self.hashed_now.iter_mut().enumerate() {
                    let on = |command: &String| {
                        crate::routes::written_at(c.observed(), command, held.times.start)
                    };
                    *now = self.hashed[o] && self.senders.get(o).is_none_or(on);
                }
            }
            if let Some((held, _)) = &mut open {
                held.digest = c.digest(held.times.start, held.digest);
            }
            // The later ticks are only read here: each is processed at its
            // own turn.
            later.extend(self.open.iter().skip(1).map(|&(mut h, skipped)| {
                h.digest = c.digest(h.times.start, h.digest);
                let start = h.times.start;
                (h, (skipped || c.halts(start), c.read_at(start)))
            }));
            let read = open.map_or(0, |(h, _)| c.read_at(h.times.start));
            let halts = Halts::new(c.halt_intervals());
            // When a command the reducer has still to take ends the halt.
            let ends = c.fault().and_then(|f| {
                let later = c.unrecorded().map(|(slot, _)| slot.0);
                later.filter(|a| *a > f.at).min()
            });
            let diverged = c.diverged();
            (c.fault(), halted, diverged, c.applied(), read, halts, ends)
        };
        // A tick at or after the recorded fault ran `process`: the state
        // moved past it, so a restart no longer halts on it.
        if let (Some(at), Some((held, _)), Some(false)) = (self.recorded, open, halted)
            && held.times.start >= at
        {
            self.clear_record();
        }
        let leaves = self.leaves;
        let mut alone = false;
        let diverges = self.exchange.with(|c, now| {
            c.set_fault(fault);
            if open.is_none() && halts.halts(now) {
                c.set_halted();
            }
            // The lane hands over no tick the reducer halted, so a fault
            // that is this engine's alone diverges it here. As below, a
            // commit the timeline read lacks waits for the next turn. Once a
            // later command is due, the others may have processed it first:
            // it ends the halt here too. One due later than their clocks can
            // be ahead ends none of theirs, so this engine halted alone.
            let soon = now + 2 * c.timing(now).g;
            let behind = c.last_committed().is_some_and(|l| l.index > applied);
            // One not built has diverged before its fault, and leaves for it
            // on the same terms.
            let told = c.diverged() && c.built();
            if open.is_some() || fault.is_none() || behind || told {
                return false;
            }
            if diverged {
                c.contradict();
                c.set_halted_alone();
            } else if leaves
                && halts.halts(soon)
                && ends.is_none_or(|a| a > soon)
                && c.faulted_alone(now)
            {
                c.diverge();
                c.set_halted_alone();
                alone = true;
            }
            c.diverged()
        });
        // The fresh incarnation would halt on the record again.
        if alone && self.recorded.is_some() {
            self.clear_record();
        }
        if diverges && !self.told_diverged {
            self.tell_diverged(self.newest.map_or(0, |n| n + 1), None, fault);
        }
        let (Some((held, _)), Some(halted)) = (open, halted) else {
            return false;
        };
        let t = held.times;
        let (splices, discrete, decided) = (&self.splices, &self.discrete, &mut self.decided);
        let (branches, other_cause) = (&mut self.branches, &mut self.other_cause);
        let mut changed = Vec::new();
        let (hashed, block, clock) = (&self.hashed_now, self.block, &self.clock);
        let mut shadow = false;
        // A suspect tick never handed over: one that was is decided.
        let missed = held.suspect > self.stepped;
        let over = self.newest.map_or(0, |n| held.tick.saturating_sub(n + 1));
        let (mut divergence, mut withheld) = (None, false);
        let now = self.exchange.with(|contact, now| {
            // An entry applied since the timeline was read can have
            // contradicted it, and the contact core no longer holds what it
            // decided: the next turn reads both again.
            if contact.last_committed().is_some_and(|l| l.index > applied) {
                return None;
            }
            // A replica missing its state diverges on every tick it
            // decides. It is read under the lock `took_state` takes, so a
            // hand-off that came after the commands were read counts.
            let diverged = diverged || !contact.built();
            clock.set_g(contact.timing(now).g);
            if missed {
                contact.misread(held.suspect);
            }
            // E, the estimate the leader stamps and names from, is the
            // most advanced processed end of the set.
            contact.set_processed(Some(t.end), None);
            let clock_verified = contact.clock_verified(now) && !clock.fences(t.earliest);
            // Withheld in shadow and for nothing else, the tick is hashed
            // as computed: not halted, from a state that did not diverge,
            // on a verified clock, not degraded by an input or an entry,
            // and on no output departed, named at, or held with a digest.
            let departed = matches!(contact.departure(), Some((a, true)) if a <= t.start);
            let mut alone = !halted
                && !diverged
                && !departed
                && clock_verified
                && held.digest == 0
                && held.may_commit_through
                && contact.read_whole(t.start, now);
            // With no output hashed, a withdrawn voter has no hash to
            // resume on, and a naming may never put it first: it goes into
            // shadow, which it leaves unverified below.
            if !hashed.contains(&true)
                && contact.member(contact.me())
                && contact.withdrawn().is_some()
                && !contact.diverged()
                && !contact.version_mismatch(t.start)
            {
                contact.set_shadow(true);
            }
            let computed = |contact: &Contact, held: &Held, (halted, read), output: usize| {
                let t = held.times;
                let switch = splices[output].switch_at(held.tick);
                Computed {
                    tick: Tick {
                        output: output as u16,
                        index: held.tick,
                        start: t.start,
                        end: t.end,
                        due: t.due,
                    },
                    k: held.allowance,
                    digest: held.digest,
                    read,
                    may_commit_through: held.may_commit_through,
                    rank: contact.rank(t.start),
                    halted,
                    diverged,
                    clock_verified: contact.clock_verified(now) && !clock.fences(t.earliest),
                    unit: unit(discrete[output], &splices[output], block, held, math)
                        .filter(|_| hashed[output]),
                    boundary: if switch == held.tick {
                        t.start
                    } else {
                        math.time_of(splices[output].rate, switch)
                    },
                }
            };
            if over > 0 {
                for output in 0..decided.len() {
                    let c = computed(contact, &held, (halted, read), output);
                    withhold::passed_over(contact, &c, over, self.stepped, now, |t| halts.halts(t));
                }
            }
            for (output, d) in decided.iter_mut().enumerate().filter(|(_, d)| d.is_none()) {
                let computed = computed(contact, &held, (halted, read), output);
                // A tick held for nothing but a lost comparison is as computed.
                alone &= !contact.named_at(&computed.tick)
                    && contact
                        .held(&computed.tick)
                        .is_none_or(|d| d == 0 || d == contact.apart());
                let decision = withhold::step(contact, &computed, now);
                let withholds = decision == Some(Decision::Withheld);
                withheld |= withholds;
                *d = decision.map(|_| !withholds);
                let branch = contact.take_branch();
                *other_cause |= withholds
                    && !branch.is_some_and(|b| withhold::for_key_alone(contact, &computed, b, now));
                if let Some(b) = branch
                    && branch_changed(&mut branches[output], b)
                {
                    changed.push((output, b));
                }
            }
            // While this tick waits, the later ones report what they are
            // held with, so each has the others' statuses by its turn.
            if decided.contains(&None) {
                for (tick, seen) in &later {
                    for output in 0..decided.len() {
                        let c = computed(contact, tick, *seen, output);
                        withhold::hold_ahead(contact, &c, now);
                    }
                }
            }
            // Read after the step, which may have ended shadow.
            shadow = alone
                && contact.shadow()
                && !contact.diverged()
                && !contact.version_mismatch(t.start);
            // With no output hashed, no hash resumes the replica: it
            // leaves shadow unverified once a tick withheld there completes
            // a unit on every output, each computed whole there once its
            // state was established.
            if !shadow {
                self.clean_from = t.end;
            } else if !hashed.contains(&true) && verdict(decided) == Some(false) {
                let units = (0..decided.len()).map(|o| {
                    (
                        o as u16,
                        unit(discrete[o], &splices[o], block, &held, math)
                            .filter(|u| u.start >= self.clean_from),
                    )
                });
                contact.leave_shadow_unverified(now, units);
            }
            divergence = contact.diverged().then(|| contact.diverged_by());
            Some(now)
        });
        let Some(now) = now else {
            return false;
        };
        self.stepped = t.end;
        self.newest = Some(held.tick);
        match divergence {
            None => self.told_diverged = false,
            Some(by) if !self.told_diverged && withheld => {
                self.tell_diverged(held.tick, by, fault);
            }
            Some(_) => {}
        }
        // A voter that stops committing shows why: each change of the
        // branch that decides an output's ticks.
        for (output, b) in changed {
            log::log(
                events::REPLICA_WITHHOLD_BRANCH,
                &format!("output {output}: {}", b.as_str()),
                json!({"output": output, "branch": b.as_str(), "tick": held.tick}),
            );
        }
        let answer = verdict(&self.decided).map(|commit| match commit {
            true => Answer::Commit,
            false if shadow && self.hashed.contains(&true) => self
                .commands
                .shadow(held.tick, verify::whole_second(math, self.rate, held.tick)),
            false => Answer::Withhold,
        });
        let answered = answer.is_some_and(|a| self.answers.push((held.tick, a)).is_ok());
        self.leaves |= answered && answer == Some(Answer::Commit);
        if answered && verdict(&self.decided) == Some(false) && !self.other_cause {
            self.keyed.store(held.tick + 1, Ordering::Release);
        }
        let dropped = !answered && now >= t.withhold;
        if dropped {
            // The lane withheld it unanswered, so its member flows hold
            // INVALID: the voter withdraws, as for any tick it withholds,
            // and an output the contact core committed is late.
            if self.decided.contains(&Some(true)) {
                self.late.fetch_add(1, Ordering::Relaxed);
            }
            self.exchange.with(|c, _| c.withdraw(t.start));
        }
        let done = answered || dropped;
        if done {
            self.open.pop_front();
            self.decided.fill(None);
            self.other_cause = false;
        }
        done
    }

    fn clear_record(&mut self) {
        self.recorded = None;
        if let Err(e) = self.record.clear() {
            log::log(
                events::FAULT_RECORD_NOT_CLEARED,
                &format!("fault record not cleared: {e}"),
                Value::Null,
            );
        }
    }

    /// Logs the divergence in force, which withholds every tick from `tick`
    /// on, with the unit and the log index of the verdict it is `by` and
    /// the `fault` this engine reports.
    fn tell_diverged(&mut self, tick: u64, by: Option<(u64, u64)>, fault: Option<Fault>) {
        self.told_diverged = true;
        let (unit, index) = by.unzip();
        log::log(
            events::REPLICA_DIVERGED,
            &format!("diverged: withholds every tick from tick {tick} until a resync"),
            json!({
                "tick": tick,
                "unit": unit,
                "log_index": index,
                "fault_stage": fault.map(|f| f.stage.as_str()),
                "fault_at": fault.map(|f| f.at),
            }),
        );
    }
}

/// The newest unit `held` completes on an output whose units are grains
/// where `grain`, else audio pages of ticks of `block` samples: a grain
/// numbered by its tick, a page by its index ([`page`]), from the start of
/// the tick that holds its first sample at `splice`'s tick rate.
fn unit(
    grain: bool,
    splice: &Splice,
    block: u64,
    held: &Held,
    math: &impl IndexMath,
) -> Option<Unit> {
    if grain {
        return Some(Unit::at(held.tick, held.times.start));
    }
    let (page, first) = page(held.tick, block)?;
    Some(Unit::at(page, math.time_of(splice.rate, first)))
}

/// The newest audio page that tick `tick` of `block` samples completes,
/// the page holding its last sample, and the tick holding the page's
/// first sample; `None` when it completes none.
fn page(tick: u64, block: u64) -> Option<(u64, u64)> {
    let end = tick.checked_add(1)?.checked_mul(block)? / PAGE;
    (end > 0 && end * PAGE > tick * block).then(|| (end - 1, (end - 1) * PAGE / block))
}

/// Whether `branch` changes the branch logged as `last`, which it then
/// replaces. Committing on evidence and without count as one: ticks that
/// now and then carry an entry unresolved at their start, or an input
/// read that failed alike on every engine, switch between them each tick.
fn branch_changed(last: &mut Option<withhold::Branch>, branch: withhold::Branch) -> bool {
    use withhold::Branch::{Committed, Through};
    let commits = |b| if b == Through { Committed } else { b };
    if last.map(commits) == Some(commits(branch)) {
        return false;
    }
    *last = Some(branch);
    true
}

/// A tick's answer from its outputs' decisions: withheld once any output
/// withholds, committed once every output commits, else none yet.
fn verdict(decided: &[Option<bool>]) -> Option<bool> {
    if decided.contains(&Some(false)) {
        Some(false)
    } else if decided.iter().all(Option::is_some) {
        Some(true)
    } else {
        None
    }
}

/// Whether a leader adds the incarnation `node` its Hello on `slot` names,
/// at `now`: only once a quorum, per `heard_after`, was heard after the
/// leader first heard that incarnation. A quorum not heard since may have
/// been lost with the incarnation's store, and adding it would draw a
/// fresh engine into a group with no majority. An admitted incarnation's
/// instant is dropped, so an add that failed is judged again from when
/// it is heard next, on a quorum heard after that.
fn admits(
    first_heard: &mut BTreeMap<String, (NodeId, u64)>,
    slot: &str,
    node: NodeId,
    now: u64,
    heard_after: impl Fn(u64) -> bool,
) -> bool {
    let first = match first_heard.get(slot) {
        Some(&(n, at)) if n == node => at,
        _ => {
            first_heard.insert(slot.to_owned(), (node, now));
            now
        }
    };
    let admits = heard_after(first);
    if admits {
        first_heard.remove(slot);
    }
    admits
}

/// A group a restart empty formed starts from the default state, which
/// the tick thread swaps in at the start tick. That state is the set's,
/// since every engine resets to the start values there, so the replica
/// takes it as a joiner takes the set's state: built, no longer diverged
/// for the ticks it decided without a state, and withdrawn in shadow
/// until it resumes ([`Contact::took_state`]). `start` is the start tick's.
fn reset(contact: &mut Contact, start: u64) {
    if !contact.built() {
        contact.took_state(start);
    }
}

/// The command digests a build of `descriptor` announces: its commands
/// and the IS-12 write's with IS-12 on.
pub(crate) fn command_digests(descriptor: &Value) -> BTreeMap<String, CommandDigest> {
    let is12 = descriptor["nmos"]["is12"] == true;
    let is12 = is12.then(|| {
        (
            mfdk_replica::entry::IS12.to_owned(),
            mfdk_replica::entry::is12_digest(),
        )
    });
    descriptor["components"][0]["commands"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, c)| Some((name.clone(), digest(c["digest"].as_str()?)?)))
        .chain(is12)
        .collect()
}

fn store_identity(
    store: &Store,
    cluster: String,
    slot: &str,
) -> Result<(Seat, NodeId, u64, bool), Exit> {
    let identity = store.identity(mfdk_replica::fresh).map_err(exit)?;
    let id = node_id(&cluster, slot, identity.incarnation);
    let seat = Seat {
        cluster,
        slot: slot.to_owned(),
        incarnation: identity.incarnation,
    };
    // Reading the incarnation can empty a store with no identity.
    Ok((seat, id, identity.seq, store.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catch::HALTED;
    use crate::common::logged::logged;
    use crate::obs::tests::{obs, value};
    use crate::verifier::Hashed;
    use mfdk_describe::tick::Outcome;
    use mfdk_replica::report::{Names, Standing};
    use mfdk_rt::schedule::Profile;
    use mfdk_time::Harness;
    use serde_json::json;

    const MS: u64 = 1_000_000;

    #[tokio::test]
    async fn first_start_waits_for_reports_before_creating_the_marker() {
        use FirstStart::*;
        let record = Default::default();
        let mut claim: Claim = Box::pin(async { Ok(true) });
        assert_eq!(
            first_start(&record, &Epochs::default(), false, false, &mut claim)
                .await
                .unwrap(),
            Wait
        );
        assert_eq!(
            first_start(&record, &Epochs::default(), true, true, &mut claim)
                .await
                .unwrap(),
            Wait
        );
        assert_eq!(
            first_start(&record, &Epochs::default(), false, true, &mut claim)
                .await
                .unwrap(),
            Initialise
        );
    }

    #[tokio::test]
    async fn first_start_rejoins_on_a_vote_without_reporting_a_group() {
        let record = mfdk_replica::store::RestartRecord {
            vote: Some(mfdk_replica::report::Ballot {
                epoch: 1,
                proposer: 2,
            }),
            ..Default::default()
        };
        let mut claim: Claim = Box::pin(async { panic!("created a marker") });
        assert!(
            matches!(first_start(&record, &Epochs::default(), false, true, &mut claim).await.unwrap(),
            FirstStart::Rejoin("vote", why) if why.contains("vote"))
        );
    }

    #[tokio::test]
    async fn first_start_rejoins_on_an_admitted_epoch_or_a_lost_marker_race() {
        let record = Default::default();
        let mut claim: Claim = Box::pin(async { Ok(false) });
        let admitted = Epochs::default();
        admitted.set(Some(1), 0, 0);
        assert!(matches!(
            first_start(&record, &admitted, false, true, &mut claim)
                .await
                .unwrap(),
            FirstStart::Rejoin("group", _)
        ));
        assert!(matches!(
            first_start(&record, &Epochs::default(), false, true, &mut claim)
                .await
                .unwrap(),
            FirstStart::Rejoin("marker", _)
        ));
    }

    // An upstream's published W of 30 ms requires W + 2g + J_w + 2 ms
    // plus an ordered merge's 20 ms at g 6 ms, 64.2 ms, less the content offset at the input's rate: one
    // grain at 5/1 is 200 ms, so nothing is left; two at 120/1 are 16.7
    // ms; 480 samples at 48 kHz are 10 ms. A negative W, an upstream
    // written ahead, lowers it. Without the tag the configured floor holds,
    // else two periods and at least 12 ms, and an audio input with no
    // definition, its rate unknown, requires none.
    #[test]
    fn an_input_floor_takes_the_upstreams_published_write_lateness() {
        use mfdk_mxl::flow::{Essence, FlowDef, Format};
        let def = |rate: Rate, essence, lateness| {
            FlowDef {
                id: "62f5ff9a-ea32-52b7-a860-675db9301c2d".into(),
                label: "up".into(),
                group_hint: "up:out".into(),
                lateness,
                its_shift: vec![],
                ordered_merge: true,
                rate,
                essence,
            }
            .to_json()
        };
        let spec = |format, rate: Rate, offset, floor| InputSpec {
            name: "in".into(),
            flow: "flow".into(),
            format,
            events: false,
            rate,
            offset,
            floor,
            fill: mfdk_describe::describe::Fill::Repeat,
            constant: vec![],
            channels: 1,
            formats: vec![],
            frame: None,
        };
        let floor =
            |spec: &InputSpec, def: Option<&str>| input_floor(spec, def, (spec.rate, 1), G_NS);
        let (tagged, untagged) = (
            |m| Floor { m, tagged: true },
            |m| Floor { m, tagged: false },
        );
        let data = |n| {
            let rate = Rate::new(n, 1).unwrap();
            let up = |w| def(rate, Essence::Data { max_bytes: 64 }, w);
            (rate, up(Some((30 * MS as i64, 0))), up(None))
        };
        let (r5, w5, none5) = data(5);
        assert_eq!(
            floor(&spec(Format::Data, r5, 0, None), Some(&w5)),
            tagged(64_200_000)
        );
        assert_eq!(
            floor(&spec(Format::Data, r5, 1, None), Some(&w5)),
            tagged(0)
        );
        assert_eq!(
            floor(&spec(Format::Data, r5, 0, None), Some(&none5)),
            untagged(400 * MS)
        );
        let (r120, w120, none120) = data(120);
        let two = spec(Format::Data, r120, 2, None);
        assert_eq!(floor(&two, Some(&w120)), tagged(64_200_000 - 16_666_666));
        let default = spec(Format::Data, r120, 0, None);
        assert_eq!(floor(&default, Some(&none120)), untagged(16_666_666));
        assert_eq!(floor(&default, None), untagged(16_666_666));
        let (r50, _, none50) = data(50);
        let configured = spec(Format::Data, r50, 1, Some(25 * MS));
        assert_eq!(floor(&configured, Some(&none50)), untagged(5 * MS));
        let ahead = def(
            r50,
            Essence::Data { max_bytes: 64 },
            Some((-10 * MS as i64, 0)),
        );
        assert_eq!(
            floor(&spec(Format::Data, r50, 0, None), Some(&ahead)),
            tagged(24_200_000)
        );
        let khz48 = Rate::new(48_000, 1).unwrap();
        let audio = def(
            khz48,
            Essence::Audio { channels: 1 },
            Some((30 * MS as i64, 0)),
        );
        let mic = spec(Format::Audio, r50, 480, None);
        let floor = |def| input_floor(&mic, def, (r50, 960), G_NS);
        assert_eq!(floor(Some(&audio)), tagged(54_200_000));
        assert_eq!(floor(None), Floor::default());
        // The flow says how it is merged: 20 ms less unless in order.
        let merged = |tag: serde_json::Value| {
            let mut def: serde_json::Value = serde_json::from_str(&audio).unwrap();
            def["tags"]["urn:x-mfdk:ordered-merge"] = tag;
            input_floor(&mic, Some(&def.to_string()), (r50, 960), G_NS)
        };
        assert_eq!(merged(json!(["false"])), tagged(34_200_000));
        assert_eq!(merged(json!(["true"])), tagged(54_200_000));
    }

    // An output that goes from a singleton to a replicated one keeps its
    // flow id and media, so its digest: the leader enters its flow again all
    // the same, once, and the margin floor follows, up at once and down when
    // it is a singleton's again.
    #[test]
    fn a_flow_whose_merge_changes_moves_the_floor() {
        use mfdk_mxl::flow::{Essence, FlowDef, Format, digest};
        use mfdk_replica::observe::Observed;
        let rate = Rate::new(50, 1).unwrap();
        let def = |ordered_merge| {
            FlowDef {
                id: "62f5ff9a-ea32-52b7-a860-675db9301c2d".into(),
                label: "up".into(),
                group_hint: "up:out".into(),
                lateness: Some((30 * MS as i64, 0)),
                its_shift: vec![],
                ordered_merge,
                rate,
                essence: Essence::Data { max_bytes: 64 },
            }
            .to_json()
        };
        let spec = InputSpec {
            name: "in".into(),
            flow: "flow".into(),
            format: Format::Data,
            events: false,
            rate,
            offset: 0,
            floor: None,
            fill: mfdk_describe::describe::Fill::Repeat,
            constant: vec![],
            channels: 1,
            formats: vec![],
            frame: None,
        };
        let mut observed = Observed::default();
        let steps = [(false, 44_200_000), (true, 64_200_000), (false, 44_200_000)];
        for (at, (ordered, m)) in (1..).zip(steps) {
            let own = def(ordered);
            let record = mfdk_replica::report::InputRecord {
                input: 0,
                history_ns: 0,
                flow: digest(&own),
                route: 0,
            };
            let entries = |o: &Observed, at| {
                let own = |_, d| (d == digest(&own)).then(|| own.clone());
                o.input_entries(&[(1, record)], 1, own, at)
            };
            for body in entries(&observed, at) {
                observed.apply(&body);
            }
            assert_eq!(entries(&observed, at), []);
            let floor = |_, def: Option<&str>| input_floor(&spec, def, (rate, 1), G_NS);
            assert_eq!(observed.floors(at, floor).tagged, m, "{ordered}");
        }
    }

    // A turn waits at most one TURN for all its writes together: a second
    // write that would end past it is cut off there.
    #[tokio::test(start_paused = true)]
    async fn the_writes_of_a_turn_share_one_turn() {
        let step = || tokio::time::sleep(TURN * 6 / 10);
        let start = tokio::time::Instant::now();
        let deadline = start + TURN;
        assert!(within(deadline, step()).await.is_some());
        assert!(within(deadline, step()).await.is_none(), "past the turn");
        assert_eq!(start.elapsed(), TURN);
    }

    // A step due once the turn ended is not begun: openraft enters a
    // change on its first poll, and the turn that waits on it is over.
    #[tokio::test(start_paused = true)]
    async fn a_step_due_past_its_turn_is_not_begun() {
        let begun = std::cell::Cell::new(false);
        let deadline = tokio::time::Instant::now();
        assert!(within(deadline, async { begun.set(true) }).await.is_none());
        assert!(!begun.get(), "begun past the turn");
    }

    // A leader writes the `Restart` once the group formed. A reducer steps
    // the start tick up to `w + 2g` before it starts, within the arming
    // window: the stamp leaves the entry a lead cap less that guard to
    // commit, at the short timing of a set as at a test's long one.
    // A leader stamps a `Restart` again only once its start tick is
    // `2g + w` past and no voter holds the set's state: itself unbuilt and
    // no built peer to join from.
    #[test]
    fn a_restart_no_engine_held_is_stamped_again() {
        let t = mfdk_replica::contact::Timing {
            w: 2000 * MS,
            g: 1000 * MS,
            d: 0,
            m: 0,
            cap: 5000 * MS,
        };
        use mfdk_replica::restart::Cause;
        let r = Some((Cause::MajorityLost, 7, 100 * t.cap));
        let past = 100 * t.cap + 2 * t.g + t.w;
        assert_eq!(missed(None, past, &t, || true), None, "no restart");
        assert_eq!(missed(r, past - 1, &t, || true), None, "not yet past");
        assert_eq!(missed(r, past, &t, || false), None, "a voter holds it");
        assert_eq!(missed(r, past, &t, || true), Some((Cause::MajorityLost, 7)));
    }

    // Each raise of the lead counts for the slot of the replica whose
    // slack raised it, once.
    #[test]
    fn a_raised_lead_counts_for_the_slot_that_raised_it() {
        let member = |slot: &str| Member {
            slot: slot.into(),
            ..Default::default()
        };
        let nodes = BTreeMap::from([(1, member("1")), (2, member("0")), (3, member("2"))]);
        let voters = nodes.keys().copied().collect();
        let mut m = RaftMetrics::new_initial(1);
        let membership = openraft::Membership::new(vec![voters], nodes);
        m.membership_config = Arc::new(openraft::StoredMembership::new(None, membership));
        let mut lead = Lead::new(&Harness, Rate::new(50, 1).unwrap(), 30_000_000);
        let floor = lead.floor(&Harness, 0, 0);
        let when = mfdk_replica::entry::When::Immediate;
        let stamp = lead.stamp(&Harness, floor, 0, when, false, 1);
        lead.stamped(1, 0, &stamp, 0, 0);
        lead.record(3, 1, 1_000_000, 0);
        lead.record(2, 1, 0, 0);
        lead.record(2, 1, -1_000_000, 0);
        let (ns, mut leader) = (lead.ns(), Leader::new(lead, Default::default()));
        let o = obs("lockstep");
        for _ in 0..2 {
            report_lead(&mut leader, &m, &o);
            let text = o.registry.render();
            let raised = |slot| {
                let series = format!("mfdk_replica_apply_lead_raised_total{{peer=\"{slot}\"}}");
                value(&text, &series)
            };
            assert_eq!((raised(0), raised(2)), (2.0, 1.0));
            let lead = value(&text, "mfdk_replica_apply_lead_seconds");
            assert_eq!(lead, ns as f64 / 1e9);
        }
    }

    // Each restamp doubles the lead it stamps with, so a commit and apply
    // that outlast one lead cap do not miss every restamp, up to 64 caps.
    #[test]
    fn a_restamp_doubles_its_lead_up_to_a_bound() {
        let t = mfdk_replica::contact::Timing {
            w: 8 * MS,
            g: 6 * MS,
            d: 0,
            m: 0,
            cap: 80 * MS,
        };
        let now = 1_000_000 * MS;
        let lead = |n| restart_at(0, now, &t, n, 0) - now;
        assert_eq!([lead(0), lead(1), lead(2)], [t.cap, 2 * t.cap, 4 * t.cap]);
        assert_eq!([lead(6), lead(40)], [64 * t.cap, 64 * t.cap]);
    }

    // An incarnation is added once a quorum was heard after the leader
    // first heard it. An add that failed is judged again from when the
    // incarnation is heard next: a quorum lost since then, its last reports
    // before that instant, admits nothing, though it was heard after the
    // first instant. A slot's later incarnation takes the slot's entry.
    #[test]
    fn a_leader_adds_an_incarnation_only_past_a_quorum_heard_after_it() {
        let mut first = BTreeMap::new();
        // The quorum was last heard at 50.
        let quorum = |t: u64| t < 50;
        assert!(admits(&mut first, "1", 7, 10, quorum));
        assert!(first.is_empty());
        // The add failed and the quorum was lost at 50: heard again at 60.
        assert!(!admits(&mut first, "1", 7, 60, quorum));
        assert!(!admits(&mut first, "1", 7, 70, quorum), "lost since 60");
        assert!(!admits(&mut first, "1", 8, 80, quorum));
        assert_eq!(first.len(), 1, "one entry per slot");
        assert_eq!(first["1"], (8, 80), "the later incarnation");
        assert!(admits(&mut first, "1", 8, 90, |t| t < 100));
    }

    // A replica without the default state decided ticks without a state,
    // and diverged on them; the state swapped in at the start tick is the
    // set's, so the divergence ends and it resumes as a joiner does.
    #[test]
    fn a_replica_reset_at_the_start_tick_ends_its_divergence() {
        let timing = Timing {
            w: 8_000_000,
            g: 6_000_000,
            d: 10_000_000,
            m: 0,
            cap: 80_000_000,
        };
        let mut c = Contact::new(1, mfdk_replica::report::Role::Engine, timing);
        c.set_built(false, false);
        c.diverge();
        reset(&mut c, 0);
        assert!(c.built());
        assert!(!c.diverged(), "the ticks decided without a state");
        assert_eq!(c.withdrawn(), Some(0));
    }

    #[test]
    fn a_restart_commits_before_any_step_for_its_start_tick() {
        for (w, g, cap) in [(8, 6, 80), (2000, 1000, 5000)] {
            let t = mfdk_replica::contact::Timing {
                w: w * MS,
                g: g * MS,
                d: 0,
                m: 0,
                cap: cap * MS,
            };
            let formed = 1_000_000 * MS;
            for now in [formed, formed + 100 * MS, formed + 10 * t.cap] {
                let lead = t.guard().min(mfdk_rt::params::W_ARM_NS);
                let step = restart_at(formed, now, &t, 0, 0) - lead;
                assert!(step >= now + t.cap - t.guard(), "{w} {g} {cap} {now}");
            }
        }
    }

    // An instance that writes further ahead than the lead cap covers moves the
    // start tick later: past it, the tick after the start tick less the
    // write-ahead and w still lies 2g past the stamp, at every tick rate
    // and wherever the stamp falls in a tick. The start tick itself lies
    // that far past it too, the bound without the tick's own credit, and
    // the write-ahead moves the lead past the stamp as well, so every voter
    // knows the entry by its step for the start tick.
    #[test]
    fn a_restart_starts_past_the_configured_write_ahead() {
        let t = mfdk_replica::contact::Timing {
            w: 8 * MS,
            g: 6 * MS,
            d: 0,
            m: 0,
            cap: 80 * MS,
        };
        for tau in [20 * MS, 16_683_350, 40 * MS, 1_000 * MS / 48] {
            for (ahead, phase) in [0, t.cap, 3 * t.cap]
                .into_iter()
                .flat_map(|a| (0..tau).step_by(MS as usize).map(move |p| (a, p)))
            {
                let now = 1_000_000 * MS + phase;
                let at = restart_at(0, now, &t, 0, ahead);
                let start = at.div_ceil(tau);
                let next = (start + 1) * tau;
                assert!(
                    next - ahead - t.w >= now + 2 * t.g,
                    "{tau} {ahead} {phase}: tick {start}"
                );
                assert!(
                    start * tau >= now + 2 * t.g + t.w + ahead,
                    "{tau} {ahead} {phase}: tick {start} without the tick's credit"
                );
                assert!(at >= now + ahead + lead(&t, 0), "{tau} {ahead}: the lead");
            }
        }
    }

    // A tick's hold cap is its hold end kept by the clock offset, at the
    // timing in force at the tick's start: at 50 ticks a second with
    // M = 4 ms and depth 2, so K = 20 ms, a command 1 ns past tick 6's
    // start applies in tick 7, whose cap is its end + M + K + D + w + 2g,
    // 94 ms past tick 6's start, where the apply point plus the lead cap
    // of 60 ms would put it at 60 ms. A w
    // raised from tick 8's start moves tick 8's cap, not tick 7's.
    #[test]
    fn a_ticks_hold_cap_is_its_hold_end_kept_by_the_clock_offset() {
        let floor = mfdk_rt::schedule::Timing {
            margin: 4 * MS,
            hold: 10 * MS,
            window: 8 * MS,
            compute: 0,
            jitter: 0,
        };
        let rate = Rate::new(50, 1).unwrap();
        let s = Schedule::new(Harness, rate, 1, 2, false, Profile::Replicated, floor).unwrap();
        let before = Timing {
            w: 8 * MS,
            g: 6 * MS,
            d: 10 * MS,
            m: 4 * MS,
            cap: 60 * MS,
        };
        let after = Timing {
            w: 16 * MS,
            ..before
        };
        let raised = s.times(8).unwrap().start;
        let timing = |start: u64| if start < raised { before } else { after };
        let a = s.times(6).unwrap().start + 1;
        let cap = hold_cap(&s, timing, a).unwrap();
        assert_eq!(cap, s.times(7).unwrap().end + (4 + 20 + 10 + 8 + 12) * MS);
        assert_eq!(cap, a - 1 + 94 * MS);
        assert_ne!(cap, a + before.cap);
        let cap = hold_cap(&s, timing, raised).unwrap();
        assert_eq!(cap, s.times(8).unwrap().end + (4 + 20 + 10 + 16 + 12) * MS);
    }

    // A tick's hold cap is its due at the margin in force at its start,
    // whatever margin the leader's lane started at: a raise applied from
    // tick 8's start moves tick 8's cap by the raise and tick 7's not, and
    // a lowering from tick 10's start moves tick 10's cap back down, at 5
    // and 120 ticks a second.
    #[test]
    fn the_hold_cap_follows_the_margin_in_force() {
        for (num, raise, lower) in [(5, 300 * MS, 100 * MS), (120, 30 * MS, 8 * MS)] {
            let rate = Rate::new(num, 1).unwrap();
            let lane = |margin| {
                let floor = mfdk_rt::schedule::Timing {
                    margin,
                    hold: 2 * MS,
                    window: 2 * MS,
                    compute: 0,
                    jitter: 0,
                };
                Schedule::new(Harness, rate, 1, 2, false, Profile::Replicated, floor).unwrap()
            };
            let before = Timing {
                w: 2 * MS,
                g: MS,
                d: 2 * MS,
                m: 4 * MS,
                cap: 60 * MS,
            };
            let raised = Timing {
                m: before.m + raise,
                ..before
            };
            let lowered = Timing {
                m: raised.m - lower,
                ..before
            };
            let s = lane(4 * MS);
            let [from8, from10] = [8, 10].map(|k| s.times(k).unwrap().start);
            let timing = |start: u64| match start {
                _ if start < from8 => before,
                _ if start < from10 => raised,
                _ => lowered,
            };
            let rest = s.allowance() + before.d + before.w + 2 * before.g;
            let want = |k: u64, m: u64| s.times(k).unwrap().end + m + rest;
            for started in [4 * MS, 20 * MS] {
                let s = lane(started);
                let cap = |k: u64| hold_cap(&s, timing, s.times(k).unwrap().start).unwrap();
                assert_eq!(cap(7), want(7, before.m), "{num}/1 from {started}");
                assert_eq!(cap(8), want(8, raised.m), "{num}/1 from {started}");
                assert_eq!(cap(10), want(10, lowered.m), "{num}/1 from {started}");
            }
        }
    }

    // The leader reads the keys of each command from the descriptor, so
    // a late command restamped never reverts a newer one on a key both
    // write.
    #[test]
    fn each_command_writes_the_keys_its_descriptor_lists() {
        let component = json!({"commands": {
            "cut": {"digest": "00", "keys": ["program", "preview"]},
            "fade": {"digest": "01", "keys": ["program"]},
        }});
        let keys = command_keys(&component);
        assert_eq!(keys["cut"], ["program", "preview"]);
        assert_eq!(keys["fade"], ["program"]);
        assert!(command_keys(&json!({})).is_empty());
    }

    // MFDK_PEERS lists every other voter by slot, with its log and its
    // contact address; anything else refuses the start.
    #[test]
    fn peers_are_read_by_slot() {
        let list = peers("1=10.0.0.1:7000/10.0.0.1:7001,w=h:1/h:2", "0").unwrap();
        assert_eq!(
            list,
            [
                Peer {
                    slot: "1".into(),
                    log: "10.0.0.1:7000".into(),
                    contact: "10.0.0.1:7001".into(),
                },
                Peer {
                    slot: "w".into(),
                    log: "h:1".into(),
                    contact: "h:2".into(),
                },
            ]
        );
        assert_eq!(peers("", "0").unwrap(), []);
        for bad in ["7=h:1", "=h:1/h:2", "h:1/h:2"] {
            assert!(peers(bad, "0").is_err(), "{bad}");
        }
    }

    // The chart renders one list of every voter, the reader's own slot
    // included, at n and at 2w; each engine reads the others, the witness
    // at 2w with its log address too.
    #[test]
    fn an_engine_reads_the_charts_list_without_its_own_slot() {
        let at = |s: &str| format!("{s}=p-{s}.svc:9443/p-{s}.svc:9444");
        let slots = |list: &[Peer]| list.iter().map(|p| p.slot.clone()).collect::<Vec<_>>();
        let n3 = ["0", "1", "2"].map(at).join(",");
        assert_eq!(slots(&peers(&n3, "1").unwrap()), ["0", "2"]);
        let w2 = ["0", "1", "w"].map(at).join(",");
        let list = peers(&w2, "0").unwrap();
        assert_eq!(slots(&list), ["1", "w"]);
        assert_eq!(list[1].log, "p-w.svc:9443");
    }

    // The store's bound counts the state's: taken as 0, it is too small
    // for a snapshot of the state.
    #[test]
    fn a_state_without_a_bound_is_refused() {
        assert_eq!(state_max(&json!({"state": {"maxBytes": 64}})).unwrap(), 64);
        let e = state_max(&json!({"state": {}})).unwrap_err();
        assert_eq!(e.code, crate::exit::REFUSED, "{}", e.message);
        assert_eq!(e.message, "the state declares no maxBytes");
    }

    // A set starts at w 6 ms and the descriptor's clock guard, 6 ms when it
    // declares none, with the margin the inputs need; a video tick of
    // 20 ms holds D = min(10 ms, tau - w). The guard is a function-level
    // key, where describe renders `clock_guard_ms`.
    #[test]
    fn a_set_starts_at_the_table_w_and_the_declared_guard() {
        let none = json!({"components": [{}]});
        let t = floor(&none, 2 * MS, 20 * MS, true).unwrap();
        assert_eq!((t.w, t.g, t.m, t.d), (6 * MS, 6 * MS, 2 * MS, 10 * MS));
        let declared = json!({"clock": {"guardMs": 3}, "components": [{}]});
        assert_eq!(floor(&declared, 0, 20 * MS, true).unwrap().g, 3 * MS);
        assert_eq!(floor(&none, 0, 14 * MS, true).unwrap().d, 8 * MS);
    }

    // An engine requires two report periods, 2 ms, the round trip and the
    // lateness of a period: the w a set starts with leaves 2 ms for the last
    // two before the leader has to raise it.
    #[test]
    fn the_starting_w_leaves_2_ms_for_the_round_trip_and_the_lateness() {
        assert_eq!(mfdk_time::WINDOW_NS, LEAST_WINDOW + 2 * MS);
    }

    // At 144 a second 6 ms leave a video tick less than the least hold: the
    // set starts at the longest w that leaves it instead. A tick
    // that leaves less than any engine requires has no timing. Audio holds
    // a tick 10 ms at any w.
    #[test]
    fn a_short_video_tick_starts_at_a_shorter_window() {
        let at = |tau, video| {
            let t = floor(&json!({"components": [{}]}), 0, tau, video)?;
            Some((t.w, t.d))
        };
        assert_eq!(at(8_333_333, true), Some((6 * MS, 2_333_333)));
        assert_eq!(at(6_944_444, true), Some((4_694_444, 2_250_000)));
        assert_eq!(at(8_250_000, true), Some((6 * MS, 2_250_000)));
        assert_eq!(at(6_250_000, true), Some((4 * MS, 2_250_000)));
        assert_eq!(at(6_249_999, true), None);
        assert_eq!(at(MS, false), Some((6 * MS, 10 * MS)));
    }

    /// A marker another start creates, carrying `0`, between this start's
    /// read and its create.
    struct Raced(Starting, Memory);

    impl Marker for Raced {
        async fn read(&self) -> std::io::Result<Found> {
            self.1.read().await
        }

        async fn claim(&self, starting: &Starting) -> std::io::Result<bool> {
            self.1.claim(&self.0).await?;
            self.1.claim(starting).await
        }
    }

    /// A marker whose API does not answer.
    struct Unanswered;

    impl Marker for Unanswered {
        async fn read(&self) -> std::io::Result<Found> {
            Err(std::io::Error::other("connection refused"))
        }

        async fn claim(&self, _: &Starting) -> std::io::Result<bool> {
            unreachable!("claimed after a failed read")
        }
    }

    /// A marker that carries no values.
    struct Bare;

    impl Marker for Bare {
        async fn read(&self) -> std::io::Result<Found> {
            Ok(Found::Present(None))
        }

        async fn claim(&self, _: &Starting) -> std::io::Result<bool> {
            unreachable!("claimed a present marker")
        }
    }

    // A singleton's first start reads its inputs and creates the bootstrap
    // marker carrying their values. Its replacement takes them from the
    // marker without a read, so without the first read's wait, even where
    // a read would give others, as after an upstream changed its floor.
    // Where another start created the marker between the read and the
    // create, its values hold; a marker the API does not answer for ends
    // the start rather than read the inputs in its place.
    #[test]
    fn a_replaced_singleton_takes_the_markers_values_without_a_read() {
        let at = |m| Starting {
            timing: floor(&json!({"components": [{}]}), m, 20 * MS, true).unwrap(),
            default_floor: vec!["key".into()],
        };
        let marker = Memory::default();
        let first = singleton_starting_on(marker.clone(), || Ok(at(40 * MS)));
        assert_eq!(first, Ok((at(40 * MS), true)));
        let unread = || -> Result<Starting, Exit> { panic!("the replacement read its inputs") };
        assert_eq!(
            singleton_starting_on(marker.clone(), unread),
            Ok((at(40 * MS), false))
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(
            rt.block_on(marker.read()).unwrap(),
            Found::Present(Some(at(40 * MS)))
        );
        let raced = Raced(at(30 * MS), Memory::default());
        assert_eq!(
            singleton_starting_on(raced, || Ok(at(40 * MS))),
            Ok((at(30 * MS), true))
        );
        let failed = singleton_starting_on(Unanswered, unread).unwrap_err();
        assert_eq!(failed.code, crate::exit::ERROR, "{failed:?}");
        assert!(failed.message.contains("bootstrap marker"), "{failed:?}");
    }

    // A marker without values, which only one written by hand is, gives
    // the start nothing to take: it reads its inputs and leaves the marker
    // as it is. A marker is present, so this is not a first start, as for
    // slot 0, and readiness does not wait for an absent followed input.
    #[test]
    fn a_singleton_reads_its_inputs_past_a_marker_without_values() {
        let s = Starting {
            timing: floor(&json!({"components": [{}]}), 40 * MS, 20 * MS, true).unwrap(),
            default_floor: Vec::new(),
        };
        assert_eq!(
            singleton_starting_on(Bare, || Ok(s.clone())),
            Ok((s.clone(), false))
        );
    }

    // An audio tick completes the page that holds its last sample. Of
    // 1920 samples, tick 3 completes pages 5 and 6 and is numbered by 6,
    // whose first sample tick 3 holds too; of 480, tick 2 completes page
    // 0, begun in tick 0, and tick 1 completes none.
    #[test]
    fn an_audio_tick_completes_its_newest_page() {
        assert_eq!(page(3, 1920), Some((6, 3)));
        assert_eq!(page(2, 1920), Some((4, 2)));
        assert_eq!(page(2, 480), Some((0, 0)));
        assert_eq!(page(1, 480), None);
        assert_eq!(page(0, 1024), Some((0, 0)));
    }

    // A grain is numbered by its tick, from the tick's start. An audio
    // page is numbered by its index, from the start of the tick that holds
    // its first sample at the tick rate: at 48 kHz, tick 3 of 1920 samples
    // completes pages 5 and 6 and is numbered by 6, begun in tick 3 at
    // 120 ms; tick 4 of 480 completes page 1, begun in tick 2 at 20 ms,
    // which at the sample rate would be 2 samples in.
    #[test]
    fn a_tick_completes_the_unit_of_its_newest_grain_or_page() {
        let tick_rate = |block: u64| Rate::new(48000, block as i64).unwrap();
        let held = |tick: u64, block: u64| Held {
            tick,
            times: mfdk_rt::schedule::Times {
                start: Harness.time_of(tick_rate(block), tick),
                end: 0,
                due: 0,
                earliest: 0,
                bound: 0,
                withhold: 0,
            },
            allowance: 0,
            digest: 0,
            may_commit_through: true,
            suspect: 0,
        };
        let of = |grain: bool, block: u64, tick: u64| {
            let splice = Splice::new(0, tick_rate(block), block, !grain);
            unit(grain, &splice, block, &held(tick, block), &Harness)
        };
        assert_eq!(of(true, 1920, 7), Some(Unit::at(7, 280 * MS)));
        assert_eq!(of(false, 1920, 3), Some(Unit::at(6, 120 * MS)));
        assert_eq!(of(false, 480, 4), Some(Unit::at(1, 20 * MS)));
        assert_eq!(of(false, 480, 1), None);
    }

    // A branch is logged when it changes and not again while it holds,
    // committing on evidence and without counting as one.
    #[test]
    fn a_branch_is_logged_once_until_it_changes() {
        use withhold::Branch::{Committed, Evidence, Expired, Late, Through};
        let mut last = None;
        let logged: Vec<bool> = [
            Late, Late, Through, Committed, Through, Evidence, Evidence, Expired, Committed,
        ]
        .into_iter()
        .map(|b| branch_changed(&mut last, b))
        .collect();
        assert_eq!(
            logged,
            [true, false, true, false, false, true, false, true, true]
        );
        assert_eq!(last, Some(Committed));
    }

    // One output that withholds withholds the tick; it commits once every
    // output commits.
    #[test]
    fn a_tick_commits_once_every_output_commits() {
        assert_eq!(verdict(&[Some(true), Some(false)]), Some(false));
        assert_eq!(verdict(&[None, Some(false)]), Some(false));
        assert_eq!(verdict(&[Some(true), None]), None);
        assert_eq!(verdict(&[Some(true), Some(true)]), Some(true));
    }

    // An answer for a tick the fence moved on from comes after the lane
    // withheld that tick: a commit there is counted, as the contact core
    // holds it committed while its member flow holds INVALID.
    #[test]
    fn a_commit_answered_after_the_lane_moved_on_is_counted() {
        let (ask, _asks) = ring(IN_FLIGHT);
        let (mut answer, answers) = ring(IN_FLIGHT);
        let late = Arc::new(AtomicU64::new(0));
        let (_skip, skips) = ring(IN_FLIGHT);
        let mut fence = ContactFence {
            decider: Arc::default(),
            asks: ask,
            halted: ring(1).0,
            answers,
            ahead: None,
            asked: Some(4),
            shadowed: None,
            shadow: Shadow::new(Vec::new(), 0, Rate::new(50, 1).unwrap()),
            units: ring(1).0,
            unrecorded: Arc::new(AtomicU64::new(0)),
            skips,
            skip: None,
            late: late.clone(),
            clock: Arc::new(ClockSteps::new(0)),
        };
        let held = |tick| Held {
            tick,
            times: mfdk_rt::schedule::Times {
                start: 0,
                end: 0,
                due: 0,
                earliest: 0,
                bound: 0,
                withhold: 0,
            },
            allowance: 0,
            digest: 0,
            may_commit_through: true,
            suspect: 0,
        };
        for a in [
            (4, Answer::Commit),
            (4, Answer::Withhold),
            (5, Answer::Commit),
        ] {
            answer.push(a).unwrap();
        }
        assert_eq!(fence.decide(&held(5), 0), Some(true));
        assert_eq!(late.load(Ordering::Relaxed), 1);
    }

    // A tick handed over wakes the thread that decides: waiting out its
    // look every 500 us instead, it takes that off the tick's hold.
    #[test]
    fn a_tick_handed_over_wakes_the_decider() {
        let mut fence = ContactFence {
            decider: Arc::new(OnceLock::from(thread::current())),
            asks: ring(1).0,
            halted: ring(1).0,
            answers: ring(1).1,
            ahead: None,
            asked: None,
            shadowed: None,
            shadow: Shadow::new(Vec::new(), 0, Rate::new(50, 1).unwrap()),
            units: ring(1).0,
            unrecorded: Arc::default(),
            skips: ring(1).1,
            skip: None,
            late: Arc::default(),
            clock: Arc::new(ClockSteps::new(0)),
        };
        let times = mfdk_rt::schedule::Times {
            start: 0,
            end: 0,
            due: 0,
            earliest: 0,
            bound: 0,
            withhold: 0,
        };
        assert!(fence.ask(&Held {
            tick: 1,
            times,
            allowance: 0,
            digest: 0,
            may_commit_through: true,
            suspect: 0,
        }));
        let asked = std::time::Instant::now();
        thread::park_timeout(Duration::from_secs(10));
        assert!(asked.elapsed() < Duration::from_secs(5), "it slept on");
    }

    // The fence hands each tick to the decider once, in tick order: one
    // handed over ahead is not handed over again when the lane asks to
    // decide it, and one the full ring refused is handed over at the
    // next try, before any later one.
    #[test]
    fn the_fence_hands_each_tick_over_once_in_order() {
        let (ask, mut asks) = ring(2);
        let (_answer, answers) = ring(IN_FLIGHT);
        let (_skip, skips) = ring(IN_FLIGHT);
        let mut fence = ContactFence {
            decider: Arc::default(),
            asks: ask,
            halted: ring(1).0,
            answers,
            ahead: None,
            asked: None,
            shadowed: None,
            shadow: Shadow::new(Vec::new(), 0, Rate::new(50, 1).unwrap()),
            units: ring(1).0,
            unrecorded: Arc::new(AtomicU64::new(0)),
            skips,
            skip: None,
            late: Arc::new(AtomicU64::new(0)),
            clock: Arc::new(ClockSteps::new(0)),
        };
        let held = |tick| Held {
            tick,
            times: mfdk_rt::schedule::Times {
                start: tick * 10,
                end: 0,
                due: 0,
                earliest: 0,
                bound: 0,
                withhold: 0,
            },
            allowance: 0,
            digest: 0,
            may_commit_through: true,
            suspect: 0,
        };
        assert!(fence.ask(&held(1)));
        assert!(fence.ask(&held(2)));
        assert!(!fence.ask(&held(3)), "handed over into a full ring");
        assert_eq!(fence.decide(&held(1), 0), None);
        assert_eq!(asks.pop().map(|(h, _)| h.tick), Some(1));
        assert!(fence.ask(&held(3)));
        assert_eq!(fence.decide(&held(2), 0), None);
        let handed: Vec<u64> = std::iter::from_fn(|| asks.pop())
            .map(|(h, _)| h.tick)
            .collect();
        assert_eq!(handed, [2, 3]);
    }

    // The fence hashes what a tick computed only when the decider withheld
    // that tick in shadow alone: not a tick withheld otherwise, and not
    // another tick shown after it.
    #[test]
    fn only_a_tick_withheld_in_shadow_is_hashed() {
        let data = Hashed::Data { max_bytes: 8 };
        let grain = [7u8; 8];
        let shadow = Answer::Shadow {
            fingerprint: 37,
            whole_second: false,
        };
        let got = shadow_record(shadow, &grain);
        let (hash, whole) = data.grain(0, 2, false, &grain).unwrap();
        let expected = UnitRecord {
            output: 0,
            unit: 2,
            hash,
            fingerprint: 37,
            whole,
        };
        assert_eq!(got, expected);
    }

    fn shadow_record(shadow: Answer, grain: &[u8]) -> UnitRecord {
        let (ask, _asks) = ring(IN_FLIGHT);
        let (mut answer, answers) = ring(IN_FLIGHT);
        let (unit, mut units) = ring(IN_FLIGHT);
        let (_skip, skips) = ring(IN_FLIGHT);
        let data = Hashed::Data { max_bytes: 8 };
        let mut fence = ContactFence {
            decider: Arc::default(),
            asks: ask,
            halted: ring(1).0,
            answers,
            ahead: None,
            asked: None,
            shadowed: None,
            shadow: Shadow::new(vec![Some(data), None], 0, Rate::new(50, 1).unwrap()),
            units: unit,
            unrecorded: Arc::new(AtomicU64::new(0)),
            skips,
            skip: None,
            late: Arc::new(AtomicU64::new(0)),
            clock: Arc::new(ClockSteps::new(0)),
        };
        let held = |tick| Held {
            tick,
            times: mfdk_rt::schedule::Times {
                start: tick * 10,
                end: 0,
                due: 0,
                earliest: 0,
                bound: 0,
                withhold: 0,
            },
            allowance: 0,
            digest: 0,
            may_commit_through: true,
            suspect: 0,
        };
        for a in [(1, Answer::Withhold), (2, shadow), (3, Answer::Commit)] {
            answer.push(a).unwrap();
        }
        for tick in 1..=3 {
            assert_eq!(fence.decide(&held(tick), 0), Some(tick == 3));
            for output in 0..2 {
                fence.withheld(tick, output, Content::Grain(grain));
            }
            fence.withheld(tick + 1, 0, Content::Grain(grain));
        }
        let record = units.pop().unwrap();
        assert_eq!(units.pop(), None);
        record
    }

    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn both_verifiers_report_the_commands_each_reducer_applied() {
        use crate::common::function::{Cmd, Config, Counter, commands, commit, enable, timeline};
        use crate::reducer::Reducer;
        use crate::test_support::{Dir, libmxl};
        use crate::verifier::{Output, Verifier, tests::def};
        use mfdk_mxl::{domain::Domain, flow::Essence};
        use mfdk_time::Harness;

        let lib = libmxl();
        let dir = Dir::new("verifier", "entries");
        let domain = Domain::open(&lib, &dir.0).unwrap();
        let rate = Rate::new(50, 1).unwrap();
        let data = def(0, rate, Essence::Data { max_bytes: 8 });
        let mut writer = domain.grain_writer(&data).unwrap();
        for k in 2..=3 {
            let mut g = writer.open(k).unwrap();
            g.payload().fill(7);
            g.commit().unwrap();
        }
        let outputs = [Output {
            flow: data.id,
            hashed: Some(Hashed::Data { max_bytes: 8 }),
            foreign: AtomicBool::new(false),
        }];
        let (mut verifier, absent) = Verifier::open(&domain, &outputs, Harness, (rate, 1), 0);
        assert!(absent.is_empty());
        // The same two commands at tick 2, either first in the batch or
        // after another command that already applied on tick 1.
        let reduce = |earlier: bool| {
            let mut batch = vec![(Cmd::Set { to: 9 }, 20), (Cmd::Add { by: 1 }, 20)];
            if earlier {
                batch.insert(0, (Cmd::Set { to: 1 }, 10));
            }
            let mut c = timeline();
            commit(&mut c, 1, &enable());
            commit(&mut c, 2, &commands(0, 1, &batch));
            let live = Live::new(c);
            let at = (
                1 << 20,
                mfdk_describe::describe::Domain::new("tick"),
                rate,
                1,
            );
            let mut reducer = Reducer::<Counter>::new(
                &live.get(),
                &Config { level: 0 },
                at,
                &Harness,
                (mfdk_rt::params::feed().0, ring(8).0),
            )
            .unwrap();
            for k in 1..=3 {
                reducer
                    .step_live(&live, k, k * 10, |_| false, None)
                    .unwrap();
            }
            live
        };
        let mut record = |live: Live| {
            let mut units = Vec::new();
            for k in 2..=3 {
                assert!(live.verify(k, &mut verifier, |u| units.push(u)));
            }
            assert_eq!(units.len(), 2);
            assert_ne!(units[0].fingerprint, 0);
            assert_eq!(units[1].fingerprint, 0);
            assert_eq!(
                live.shadow(3, false),
                Answer::Shadow {
                    whole_second: false,
                    fingerprint: 0
                }
            );
            let shadow = shadow_record(live.shadow(2, false), &[7; 8]);
            assert_eq!(units[0], shadow);
            shadow
        };
        let first = record(reduce(false));
        assert_eq!(first, record(reduce(false)));
        assert_ne!(first.fingerprint, record(reduce(true)).fingerprint);
    }

    #[test]
    fn a_tick_before_the_retained_fingerprints_is_not_an_empty_tick() {
        let mut f = Fingerprints::default();
        for k in 1..=mfdk_rt::params::PENDING as u64 + 1 {
            f.remember(2 * k, k);
        }
        assert_eq!(f.at(2), None);
        assert_eq!(f.at(3), Some(0));
        assert_eq!(f.at(4), Some(2));
    }

    // Slot k runs as node 10 + k, or 20 + k once back on an empty store. A
    // witness is a voter like any other, a learner a holder of a copy.
    #[test]
    fn only_voters_of_the_sets_log_are_heard_as_voters() {
        let peer = |node: NodeId, grouped: bool, voter| Latest {
            node,
            standing: Standing {
                group_epoch: grouped.then_some(1),
                ..Standing::default()
            },
            echoes: None,
            names: Names::default(),
            config: None,
            voter,
            at: 0,
        };
        let voter = |node| peer(node, true, true);
        let copy = |node| peer(node, true, false);
        let empty = |node| peer(node, false, false);
        let heard = |named: &[NodeId], own: NodeId, peers: Vec<Latest>| {
            let slots = peers.into_iter().map(|l| ((l.node % 10).to_string(), l));
            let peers = slots.collect();
            heard_voters(named, ((own % 10).to_string(), own), peers).join(" ")
        };
        // A first start, before slot 0 formed the set and after.
        assert_eq!(heard(&[], 10, vec![]), "0");
        assert_eq!(heard(&[], 11, vec![empty(10)]), "0 1");
        assert_eq!(heard(&[10], 10, vec![empty(11)]), "0");
        assert_eq!(heard(&[], 11, vec![voter(10), empty(12)]), "0");
        // A voter, alone, beside another and beside a slot back empty.
        let three = [10, 11, 12];
        assert_eq!(heard(&three, 10, vec![]), "0");
        assert_eq!(heard(&three, 10, vec![voter(11)]), "0 1");
        assert_eq!(heard(&three, 10, vec![empty(22)]), "0");
        assert_eq!(heard(&three, 10, vec![copy(22)]), "0");
        // Back empty beside a voter, without a log and with a copy of it.
        assert_eq!(heard(&[], 22, vec![voter(10)]), "0");
        assert_eq!(heard(&three, 22, vec![voter(10)]), "0");
        // Without a log beside a copy, with voters heard and with none.
        assert_eq!(heard(&[], 21, vec![voter(10), copy(22)]), "0");
        let two_of_five = vec![voter(10), voter(11), copy(22)];
        assert_eq!(heard(&[], 23, two_of_five), "0 1");
        assert_eq!(heard(&[], 21, vec![copy(22)]), "");
        assert_eq!(heard(&[], 23, vec![copy(22), empty(24)]), "");
        // A joint configuration names the voters of both halves.
        let joint = [10, 11, 12, 22];
        assert_eq!(heard(&joint, 10, vec![voter(22)]), "0 2");
    }

    // A set scaled from 5 to 3 grows back to 5 by two new slots. The two
    // voters scaled in are removed once both Departures committed, and
    // never promoted again, though they still run, caught up and report
    // the config hash; once they are out, the instance's 5 holds again.
    #[test]
    fn a_set_scaled_in_grows_again_by_new_slots_only() {
        let learner = |id| Learner {
            id,
            caught_up: true,
            same_config: true,
        };
        let five = [BTreeSet::from([1, 2, 3, 4, 5])];
        let three = [BTreeSet::from([1, 2, 3])];
        assert_eq!(next_voters(&five, true, &[], &[], 5, true), None);
        assert_eq!(next_voters(&five, true, &[], &[4], 5, true), None);
        assert_eq!(
            next_voters(&five, true, &[], &[4, 5], 5, true),
            Some(three[0].clone())
        );
        let removed = [learner(4), learner(5)];
        assert_eq!(next_voters(&three, true, &removed, &[4, 5], 5, true), None);
        let grown = [learner(4), learner(5), learner(6), learner(7)];
        assert_eq!(
            next_voters(&three, true, &grown, &[4, 5], 5, true),
            Some(BTreeSet::from([1, 2, 3, 6, 7]))
        );
    }

    // openraft leaves a change in its joint configuration when the leader
    // that began it loses leadership before the second step commits. A
    // slot swapped for a fresh incarnation leaves four voters, against a
    // target of three, and nobody leaving: membership::next takes no step
    // from their union, so the set stays joint, and one more voter of the
    // old half lost leaves no majority there to elect, commit or verify a
    // clock by. Committed, the joint configuration changes to its new
    // half; while not, its own second step is still to come.
    #[test]
    fn a_committed_joint_configuration_changes_to_its_new_half() {
        let (old, new) = (BTreeSet::from([1, 2, 3]), BTreeSet::from([1, 2, 4]));
        let joint = [old.clone(), new.clone()];
        assert_eq!(next_voters(&joint, true, &[], &[], 3, true), Some(new));
        assert_eq!(next_voters(&joint, false, &[], &[], 3, true), None);
        let five = BTreeSet::from([1, 2, 3, 4, 5]);
        assert_eq!(
            next_voters(&[five, old.clone()], true, &[], &[], 5, true),
            Some(old),
            "the new half, though the target is five"
        );
    }

    // A fault record of a flag bit this build does not know stops the
    // start with exit 78 rather than being read with the bit ignored.
    #[test]
    fn a_fault_record_with_an_unknown_flag_is_refused_at_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fault");
        let (record, _) = Record::open(&path).unwrap();
        let mut armed = record.arm().unwrap();
        armed
            .enter(fault::Stage::Process, 7, None, &[])
            .write()
            .unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[9] |= 0b100;
        // FNV-1a 64 over all but the sum, as the record's layout says.
        let sum = (bytes[..fault::LEN - 8].iter()).fold(0xcbf2_9ce4_8422_2325, |h: u64, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
        });
        bytes[fault::LEN - 8..].copy_from_slice(&sum.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        let refused = fault_record(dir.path()).err().expect("refused");
        assert_eq!(refused.code, crate::exit::REFUSED, "{}", refused.message);
        // The message names the file, which an operator may delete.
        let named = path.display().to_string();
        assert!(refused.message.contains(&named), "{}", refused.message);
    }

    // A tick the catch skipped reaches the decider marked skipped, so it
    // is withheld whatever the commands say of it; a tick that ran
    // `process` is not marked. The view the catch reads here halts ticks
    // the replica's commands do not.
    #[test]
    fn a_tick_the_catch_skipped_reaches_the_decider_as_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let record = crate::test_support::fault_record(dir.path());
        let view = Arc::new(HaltView::default());
        view.publish(Halts::new([Some((20, 40)), None]), None);
        let (fault, _faults) = ring(4);
        let (skip, skips) = ring(IN_FLIGHT);
        let (_applied, applied) = ring(1);
        let mut catch = Catch::new(record, view, (fault, skip), applied);
        let (ask, mut asks) = ring(IN_FLIGHT);
        let (_answer, answers) = ring(IN_FLIGHT);
        let mut fence = ContactFence {
            decider: Arc::default(),
            asks: ask,
            halted: ring(1).0,
            answers,
            ahead: None,
            asked: None,
            shadowed: None,
            shadow: Shadow::new(Vec::new(), 0, Rate::new(50, 1).unwrap()),
            units: ring(1).0,
            unrecorded: Arc::new(AtomicU64::new(0)),
            skips,
            skip: None,
            late: Arc::new(AtomicU64::new(0)),
            clock: Arc::new(ClockSteps::new(0)),
        };
        let mut armed = catch.arm().unwrap();
        let held = |tick: u64| Held {
            tick,
            times: mfdk_rt::schedule::Times {
                start: tick * 10,
                end: 0,
                due: 0,
                earliest: 0,
                bound: 0,
                withhold: 0,
            },
            allowance: 0,
            digest: 0,
            may_commit_through: true,
            suspect: 0,
        };
        for tick in 1..6 {
            let outcome = catch.call(&mut armed, tick * 10, || Outcome::Write);
            assert_eq!(fence.decide(&held(tick), 0), None);
            let (asked, skipped) = asks.pop().unwrap();
            assert_eq!(asked.tick, tick);
            assert_eq!(skipped, outcome == HALTED, "tick {tick}");
            assert_eq!(skipped, (2..4).contains(&tick), "tick {tick}");
        }
    }

    // A store digest is the hex of a command's sha256 entry.
    #[test]
    fn a_command_digest_is_read_from_its_hex() {
        let hex = format!("sha256:{}", "0a".repeat(32));
        assert_eq!(digest(&hex), Some([10; 32]));
        assert_eq!(digest("sha256:0a"), None);
        assert_eq!(digest(&"0a".repeat(32)), None);
        assert_eq!(digest(&format!("{hex}0a")), None);
        assert_eq!(digest(&format!("sha256:{}", "+a".repeat(32))), None);
    }

    // An entry the log does not take leaves a line.
    #[test]
    fn an_entry_past_its_bound_leaves_a_line() {
        let max = mfdk_replica::entry::MAX_ENTRY;
        if let Some(log) = logged("replica::tests::an_entry_past_its_bound_leaves_a_line") {
            let refused = log.of("replica.entry_refused");
            let max_of: Vec<_> = refused.iter().map(|r| &r["max"]).collect();
            assert_eq!(max_of, [&json!(max)], "{refused:?}");
            return;
        }
        let entry = |bytes| Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::Registered {
                registrar_at: 0,
                held: vec![("x".repeat(bytes), String::new(), String::new())],
            },
        };
        assert!(entry(1).encoded().is_some());
        assert_eq!(entry(max).encoded(), None);
    }

    // The units a full ring had no room for are told once, and a fault
    // record that cannot be emptied is told: a device cannot be truncated.
    #[test]
    fn the_decider_tells_units_not_recorded_and_a_record_not_cleared() {
        if let Some(log) =
            logged("replica::tests::the_decider_tells_units_not_recorded_and_a_record_not_cleared")
        {
            let msg = "2 units withheld in shadow not recorded: ring full";
            let units = json!({"msg": msg, "units": 2});
            assert_eq!(log.of("replica.shadow_unrecorded"), [units]);
            let msg = "fault record not cleared: Invalid argument (os error 22)";
            assert_eq!(log.of("fault.record_not_cleared"), [json!({"msg": msg})]);
            return;
        }
        let set = crate::common::Set::new(3, false);
        let r = set.engine(0, [7; 32]).unwrap();
        let rate = Rate::new(50, 1).unwrap();
        let splice = Splice::new(0, rate, 1, false);
        let shadow = crate::common::shadow();
        let (mut fence, mut decider, _) =
            super::fence(&r, vec![splice], vec![true], 1, ring(1).1, shadow);
        fence.shadowed = Some((1, false, 0));
        for _ in 0..IN_FLIGHT + 2 {
            fence.withheld(1, 0, Content::Grain(&[7; 8]));
        }
        decider.turn(&Harness);
        decider.turn(&Harness);
        let (device, _) = Record::open(std::path::Path::new("/dev/null")).unwrap();
        decider.record = Box::leak(Box::new(device));
        decider.clear_record();
        r.stop();
    }

    // A target of an earlier roll would hand the output back: one that is
    // not read again is forgotten.
    #[test]
    fn a_target_not_read_again_is_forgotten() {
        let target = Mutex::new(None);
        for none in [Ok(None), Err("the API is away")] {
            keep_target(&target, Ok::<_, &str>(Some(7)));
            assert_eq!(*target.lock().unwrap(), Some(7));
            keep_target(&target, none);
            assert_eq!(*target.lock().unwrap(), None);
        }
    }
}
