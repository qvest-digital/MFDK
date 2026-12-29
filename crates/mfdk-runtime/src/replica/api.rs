//! The replica's side of the command API: the commands queued for the
//! leader's turn, and the backend that takes a request to the log and
//! follows its command to an answer.
//!
//! ```text
//! request -> receiving replica: envelope, digest enabled? (409)
//!   -> the leader, itself or over the wire, within 2 s (503)
//!        intake: the leader's queue -> its turn stamps or refuses (4xx)
//!   -> committed and admitted, as this replica applies the log
//!        refused, locked, a duplicate -> its answer
//!   -> scheduled, or asked to answer at once: the record (202)
//!   -> otherwise the reducer's result: the record (200 or 422)
//!   -> applied, asked to wait for the output: once its flow holds the
//!      tick (200), or 2 s later without it (202)
//! ```
//!
//! A record is kept by the replica that received its command, for the
//! last [`RECORDS`] commands it received.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mfdk_api::activation::format_time;
use mfdk_api::{Backend, Cursor, Delta, Problem, Record, Status};
use mfdk_describe::codec;
use mfdk_describe::vocab::{Type, from_vocabulary};
use mfdk_obs::log::{self, events};
use mfdk_obs::metrics::{Gauge, Registry};
use mfdk_replica::admission::Admitted;
use mfdk_replica::contact::Contact;
use mfdk_replica::decide::covers;
use mfdk_replica::entry::{
    Body, CANCEL, CommandDigest, CommandId, Decl, Decls, Entry, Envelope, IS05, IS12, Is12, Late,
    Principal, Receipt, Request, Requested, Stamp, When,
};
use mfdk_replica::exchange::Exchange;
use mfdk_replica::leader::{Forward, Leader, Refused};
use mfdk_replica::net::{CommandCall, Endpoint, Network};
use mfdk_replica::store::Store;
use mfdk_replica::timeline::{CommandRecord, Commands, Fate, Settled};
use mfdk_replica::{NodeId, Raft};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use super::Live;
use super::view::{Ring, Step};
use crate::exit::Exit;

/// How long a request waits for the leader to stamp it, and then for its
/// commit, before it is answered `not_applied`.
pub const WAIT: Duration = Duration::from_secs(2);

/// How long before [`WAIT`] runs out the leader drops a command it has
/// not stamped. The leader's clock and the receiving replica's differ by
/// up to 2g, and the stamp takes a forward back, so a command stamped
/// later could commit after its receiving replica answered `not_applied`.
pub const UNQUEUE_MARGIN: Duration = Duration::from_nanos(2 * super::G_NS + 50_000_000);

/// The requests a replica follows to their admission at once.
pub const RECORDS: usize = 4096;

/// How often the backend takes what admission and the reducer made of
/// the commands.
const DRAIN: Duration = Duration::from_millis(10);

/// The declarations of the commands of `component`: their keys, effect,
/// lock and how far ahead they may be requested.
pub fn decls(component: &Value) -> Decls {
    let commands = component["commands"].as_object().into_iter().flatten();
    commands
        .map(|(name, c)| {
            let keys = c["keys"].as_array().into_iter().flatten();
            let decl = Decl {
                keys: keys.filter_map(|k| Some(k.as_str()?.to_owned())).collect(),
                set: c["effect"] != "step",
                lock: c["lock"] == "scheduled",
                max_ahead: c["timing"]["maxAheadMs"]
                    .as_u64()
                    .map_or(Decl::default().max_ahead, |ms| ms * 1_000_000),
            };
            (name.clone(), decl)
        })
        .collect()
}

/// Takes a request to the log through the command API's backend from a
/// thread outside its runtime, and cancels a command: what the IS-05
/// Connection API submits through.
#[derive(Clone)]
pub struct Path {
    pub submit: Arc<dyn Fn(Request, bool) -> Result<Record, Problem> + Send + Sync>,
    pub cancel: Arc<dyn Fn(CommandId, Principal) -> Result<Record, Problem> + Send + Sync>,
    pub commands: Live,
}

/// The command API of the component of `descriptor`, whose digest the chart
/// gave as `digest`, publishing as the replica of `slot`.
pub(crate) fn command_api(
    descriptor: &Value,
    digest: Option<String>,
    slot: u32,
    authenticate: &mfdk_api::Authenticate,
    ui: &Option<(mfdk_describe::describe::Ui, Option<String>)>,
) -> Result<mfdk_api::Api, Exit> {
    let name = descriptor["components"][0]["name"].as_str();
    let (name, digest) = (name.unwrap_or_default(), digest.unwrap_or_default());
    mfdk_api::Api::new(descriptor, name, &digest, authenticate.clone())
        .map(|api| match crate::obs::get() {
            Some(obs) => api
                .reporting(obs.streams.clone(), obs.commands.clone())
                .publishing(slot, obs.telemetry()),
            None => api,
        })
        .and_then(|api| api.with_ui(ui.as_ref().map(|(ui, csp)| (ui, csp.as_deref()))))
        .map_err(Exit::refused)
}

impl<R: Route> Served<R> {
    /// The [`Path`] to this backend on `runtime`.
    pub fn path(self: &Arc<Self>, runtime: tokio::runtime::Handle) -> Path {
        let (served, rt) = (self.clone(), runtime.clone());
        let submit = move |r: Request, a: bool| rt.block_on(served.submit(r, a));
        let served = self.clone();
        let cancel = move |id, p| runtime.block_on(served.cancel(id, p, None));
        Path {
            submit: Arc::new(submit),
            cancel: Arc::new(cancel),
            commands: self.commands.clone(),
        }
    }
}

/// What takes an IS-12 write to the log and waits for its apply, from a
/// thread outside the API's runtime; the refusal's code otherwise.
pub type Is12Submit = Arc<dyn Fn(Is12) -> Result<(), String> + Send + Sync>;

/// Who an IS-12 write is from: the control protocol names nobody.
fn is12_principal() -> Principal {
    Principal {
        sub: "anonymous".into(),
        via: mfdk_replica::entry::Via::Is12,
        ..Principal::default()
    }
}

/// The property `id` as MS-05-02 writes it.
fn is12_property(id: Option<(u16, u16)>) -> Value {
    json!(id.map(|(level, index)| format!("{level}p{index}")))
}

/// Logs a change asked for over IS-12 and refused with `status`: a `Set`
/// or a change of a sequence, of `property` of the object at role path
/// `object`, or a counter reset, which names no property. The control
/// protocol names no client, so as a request without a valid identity it
/// is an event under the rate limit and no audit record: a client cannot
/// flood the audit log.
pub(crate) fn is12_refused(object: Value, property: Option<(u16, u16)>, status: u16, code: &str) {
    static HELD: AtomicU64 = AtomicU64::new(0);
    mfdk_obs::log::log_counted(
        mfdk_obs::log::events::NMOS_WRITE_REFUSED,
        "IS-12 write refused",
        json!({"object": object, "property": is12_property(property), "status": status,
               "code": code}),
        &HELD,
    );
}

/// The commands queued for the leader's next turn, from this replica's
/// API and forwarded by others, and the answers waiting for a stamp.
pub struct Intake {
    calls: Mutex<mpsc::Receiver<CommandCall>>,
    /// A call [`Intake::wait`] took off the channel.
    arrived: Mutex<Vec<CommandCall>>,
    own: mpsc::Sender<CommandCall>,
    parked: Mutex<BTreeMap<CommandId, oneshot::Sender<Result<Stamp, Forward>>>>,
    pub known: Vec<(String, CommandDigest)>,
    endpoint: Endpoint,
    pub decls: Decls,
}

impl Intake {
    /// Takes the commands `endpoint` is forwarded; `known` are this
    /// build's command digests.
    pub fn new(endpoint: Endpoint, known: Vec<(String, CommandDigest)>, decls: Decls) -> Intake {
        let (own, calls) = mpsc::channel(1024);
        endpoint.take_commands(own.clone());
        Intake {
            calls: Mutex::new(calls),
            arrived: Mutex::default(),
            own,
            parked: Mutex::default(),
            known,
            endpoint,
            decls,
        }
    }

    /// Where this replica's own API hands its commands.
    pub fn own(&self) -> mpsc::Sender<CommandCall> {
        self.own.clone()
    }

    /// Queues the commands that arrived since the last turn at `leader`,
    /// or, with none, answers them and every parked one: not leading.
    pub fn queue(&self, leader: Option<&mut Leader>) {
        let mut calls = std::mem::take(&mut *lock(&self.arrived));
        while let Ok(call) = lock(&self.calls).try_recv() {
            calls.push(call);
        }
        let Some(leader) = leader else {
            for call in calls {
                let _ = call.answer.send(Err(Forward::NotLeading));
            }
            self.drop_parked();
            return;
        };
        for call in calls {
            let id = call.envelope.id;
            match leader.receive(call.envelope) {
                Ok(()) => {
                    lock(&self.parked).insert(id, call.answer);
                }
                Err(r) => {
                    let _ = call.answer.send(Err(Forward::Refused(r)));
                }
            }
        }
    }

    /// A turn of a replica that does not lead: what arrived and every
    /// parked command are answered not leading, and `leader`, this
    /// replica's from a term it led, stamps none of what it queued. The
    /// log names the `cause` when it answers any.
    pub fn gate(&self, leader: Option<&mut Leader>, cause: &str) {
        let arrived = lock(&self.arrived).len() + lock(&self.calls).len();
        let commands = arrived + lock(&self.parked).len();
        if commands > 0 {
            log::log(
                events::REPLICA_NOT_LEADING,
                &format!("{commands} commands answered not leading: {cause}"),
                json!({"cause": cause, "commands": commands}),
            );
        }
        self.queue(None);
        if let Some(leader) = leader {
            leader.unqueue(u64::MAX);
        }
    }

    /// Queues what arrived at `leader`, and drops each command received
    /// more than [`WAIT`] less [`UNQUEUE_MARGIN`] before `now`, TAI ns,
    /// answering it not leading: its receiving replica answers it
    /// `not_applied`, so it must not commit.
    pub fn take(&self, leader: &mut Leader, now: u64) {
        self.queue(Some(leader));
        let wait = (WAIT - UNQUEUE_MARGIN).as_nanos() as u64;
        for id in leader.unqueue(now.saturating_sub(wait)) {
            self.answer(id, Err(Forward::NotLeading));
        }
    }

    /// Answers each command `entries` stamp, then writes the entries in
    /// order while `write` returns true. No answer waits for a write: one
    /// slower than a turn can still commit, and the receiving replica
    /// learns that from its admission.
    pub fn hand_out(&self, entries: Vec<Entry>, mut write: impl FnMut(Entry) -> bool) {
        for entry in &entries {
            if let Body::Commands(commands) = &entry.body {
                for (envelope, stamp) in commands {
                    self.answer(envelope.id, Ok(*stamp));
                }
            }
        }
        for entry in entries {
            if !write(entry) {
                return;
            }
        }
    }

    /// Waits on `runtime` until a command arrives, at most `turn`.
    pub fn wait(&self, runtime: &tokio::runtime::Runtime, turn: Duration) {
        let mut calls = lock(&self.calls);
        let arrived = runtime.block_on(async { tokio::time::timeout(turn, calls.recv()).await });
        if let Ok(Some(call)) = arrived {
            lock(&self.arrived).push(call);
        }
    }

    /// Answers the parked command `id`.
    pub fn answer(&self, id: CommandId, answer: Result<Stamp, Forward>) {
        if let Some(tx) = lock(&self.parked).remove(&id) {
            let _ = tx.send(answer);
        }
    }

    /// Answers every parked command: not leading. A new term's leader
    /// holds none of them.
    pub fn drop_parked(&self) {
        for (_, tx) in std::mem::take(&mut *lock(&self.parked)) {
            let _ = tx.send(Err(Forward::NotLeading));
        }
    }

    /// The digests this replica and each engine voter and learner
    /// announce; a member not heard from yet announces none.
    pub fn announced(
        &self,
        contact: &Contact,
        learners: &[NodeId],
    ) -> Vec<Vec<(String, CommandDigest)>> {
        let mut out = vec![self.known.clone()];
        for node in contact
            .engine_voters()
            .into_iter()
            .chain(learners.iter().copied())
        {
            let hello = self.endpoint.peer(node);
            out.push(hello.map(|h| h.digests).unwrap_or_default());
        }
        out
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What admission made of a command this replica received, while its
/// request waits.
#[derive(Clone, Default)]
struct Tracked {
    admitted: bool,
    refused: Option<Problem>,
    duplicate: Option<CommandId>,
}

impl Tracked {
    /// The id whose record answers the command `id`, or its refusal, once
    /// admission said either.
    fn verdict(&self, id: CommandId) -> Option<Result<CommandId, Problem>> {
        if let Some(p) = &self.refused {
            return Some(Err(p.clone()));
        }
        let of = self.duplicate.or(self.admitted.then_some(id));
        of.map(Ok)
    }
}

/// What a replica's view holds beside the state, fixed for the instance:
/// its key- and breaking-class parameter values, and its ports in the
/// lane's order, each input with the fill it declares or null.
#[derive(Clone, Debug, Default)]
pub struct Fixed {
    pub config: Value,
    pub inputs: Vec<(String, Value)>,
    pub outputs: Vec<String>,
}

/// Where a replica's commands go to be stamped, and what it says of the
/// log they enter.
pub trait Route: Send + Sync + 'static {
    /// This replica's id.
    fn me(&self) -> NodeId;
    /// Hands `envelope` to the leader and waits for its stamp.
    fn to_leader(&self, envelope: Envelope) -> impl Future<Output = Result<Stamp, Forward>> + Send;
    /// The group epoch that names the view's history.
    fn epoch(&self) -> u64;
    /// The `replicas` answer of the API.
    fn replicas(&self) -> Value;
    /// The fields of a stream's `status` but `halted`.
    fn status(&self) -> Value;
    /// The index through which what this log applied outlives a crash.
    fn durable(&self) -> u64;
}

/// The route of a replica in a set: its raft group.
pub struct Group {
    pub me: NodeId,
    pub raft: Raft,
    pub own: mpsc::Sender<CommandCall>,
    pub forward: Network,
    /// The store, whose group epoch names the view's history.
    pub store: Store,
    /// The contact core, which says whether the replica hears a majority
    /// and whether it departs.
    pub exchange: Arc<Exchange>,
}

impl Route for Group {
    fn me(&self) -> NodeId {
        self.me
    }

    /// Hands `envelope` to the leader as this replica knows it.
    async fn to_leader(&self, envelope: Envelope) -> Result<Stamp, Forward> {
        let m = self.raft.metrics().borrow().clone();
        let Some(leader) = m.current_leader else {
            return Err(Forward::NotLeading);
        };
        if leader == self.me {
            let (answer, rx) = oneshot::channel();
            let call = CommandCall { envelope, answer };
            self.own.send(call).await.map_err(|_| Forward::NotLeading)?;
            return rx.await.unwrap_or(Err(Forward::NotLeading));
        }
        let membership = m.membership_config.membership();
        let addr = membership
            .get_node(&leader)
            .ok_or(Forward::NotLeading)?
            .addr
            .clone();
        let sent = self.forward.command(leader, &addr, envelope).await;
        sent.unwrap_or(Err(Forward::NotLeading))
    }

    fn epoch(&self) -> u64 {
        self.store.group_epoch().unwrap_or(0)
    }

    fn replicas(&self) -> Value {
        let m = self.raft.metrics().borrow().clone();
        let membership = m.membership_config.membership();
        let voters = membership.voter_ids().map(|id| id.to_string());
        let learners = membership.learner_ids().map(|id| id.to_string());
        json!({
            "replica": self.me.to_string(),
            "leader": m.current_leader.map(|id| id.to_string()),
            "term": m.current_term,
            "voters": voters.collect::<Vec<_>>(),
            "learners": learners.collect::<Vec<_>>(),
            "applied": m.last_applied.map(|l| l.index),
        })
    }

    fn status(&self) -> Value {
        let known = self.raft.metrics().borrow().current_leader;
        let (heard, leaving) = self
            .exchange
            .with(|c, now| (c.majority_contact(now), c.departs()));
        let mut status = json!({
            "replica": self.me.to_string(),
            "contact": if heard { "ok" } else { "lost" },
            "leader": known == Some(self.me),
            "commands": "available",
            "leaving": leaving,
        });
        if known.is_none() {
            status["commands"] = json!("unavailable");
            status["reason"] = json!("no_leader");
        }
        status
    }

    // An entry applies once a quorum holds it.
    fn durable(&self) -> u64 {
        u64::MAX
    }
}

/// The route of a singleton: its own leader, in a log of one.
pub struct Alone {
    pub me: NodeId,
    pub own: mpsc::Sender<CommandCall>,
    /// The index of the journal's last entry on disk.
    pub applied: std::sync::Arc<AtomicU64>,
}

impl Route for Alone {
    fn me(&self) -> NodeId {
        self.me
    }

    async fn to_leader(&self, envelope: Envelope) -> Result<Stamp, Forward> {
        let (answer, rx) = oneshot::channel();
        let call = CommandCall { envelope, answer };
        self.own.send(call).await.map_err(|_| Forward::NotLeading)?;
        rx.await.unwrap_or(Err(Forward::Unknown))
    }

    fn epoch(&self) -> u64 {
        0
    }

    fn replicas(&self) -> Value {
        json!({
            "replica": self.me.to_string(),
            "leader": self.me.to_string(),
            "term": 1,
            "voters": [self.me.to_string()],
            "learners": [],
            "applied": self.applied.load(Ordering::Relaxed),
        })
    }

    // A singleton is its own majority and leader, and never departs.
    fn status(&self) -> Value {
        json!({
            "replica": self.me.to_string(),
            "contact": "ok",
            "leader": true,
            "commands": "available",
            "leaving": false,
        })
    }

    fn durable(&self) -> u64 {
        self.applied.load(Ordering::Relaxed)
    }
}

/// The backend the API of this replica serves from.
pub struct Served<R> {
    pub route: R,
    pub commands: Live,
    pub state: Type,
    pub decls: Decls,
    /// This build's command digests.
    known: Vec<(String, CommandDigest)>,
    pub tai: fn() -> u64,
    pub fixed: Fixed,
    /// The view's changes since the last reset in this history, and the
    /// state at the last of them.
    ring: Mutex<Option<Held>>,
    /// Counts the ring's steps and resets.
    steps: watch::Sender<u64>,
    /// Counts the drains that saw admission take a command or one settle.
    admitted: watch::Sender<u64>,
    tracked: Mutex<(BTreeMap<CommandId, Tracked>, VecDeque<CommandId>)>,
    /// What admission and the reducer made of commands whose entry is past
    /// [`Route::durable`].
    held: Mutex<Ended>,
    /// The tick boundary the reducer last recorded the state at, as the
    /// last drain saw it.
    through: AtomicU64,
    version: watch::Sender<u64>,
    series: mfdk_api::series::Commands,
    /// By IS-05 command, how late its port's last scheduled activation was.
    activated: Vec<(String, Gauge)>,
    /// The function's commands received here whose end is not counted yet.
    own: Mutex<BTreeMap<CommandId, Own>>,
    /// Those applied whose tick the lane has not settled yet.
    unseen: Mutex<VecDeque<Unseen>>,
}

/// What admission made of a command, with the log index of its entry.
type Outcome = (u64, CommandId, Admitted);

/// Commands with an outcome, and those the reducer settled.
type Ended = (Vec<Outcome>, Vec<(CommandId, Settled)>);

/// A command this replica received.
struct Own {
    name: String,
    /// When it was received, TAI ns.
    received: u64,
    /// It asked for an instant. How long it waits is its sender's choice,
    /// so it has no latency.
    scheduled: bool,
    /// When this replica saw it committed, TAI ns.
    committed: Option<u64>,
}

/// An applied command this replica received, until its tick is committed.
struct Unseen {
    received: u64,
    apply_at: u64,
    /// When it took effect and was seen committed.
    applied: u64,
}

/// Registers how late each port with an IS-05 command among `known` was
/// activated last.
pub(crate) fn activated(r: &Registry, known: &[(String, CommandDigest)]) -> Vec<(String, Gauge)> {
    let ports = known
        .iter()
        .filter_map(|(n, _)| Some((n, n.strip_prefix(IS05)?)));
    ports
        .map(|(name, port)| {
            let late = r.gauge("mfdk_nmos_activation_late_seconds", &[("port", port)]);
            late.set(f64::NAN);
            (name.clone(), late)
        })
        .collect()
}

/// The ring of one history since a reset of the state.
struct Held {
    epoch: u64,
    resets: u64,
    state: Vec<u8>,
    ring: Ring,
    /// The tick boundary the reducer recorded the state at, as the last
    /// catch-up took it: what the head view holds through.
    as_of: u64,
}

/// Each input's liveness changes, by input.
type Liveness = BTreeMap<u16, Vec<(u64, bool)>>;

/// The latest liveness change at or before `at`, 0 for none, and each
/// input's liveness there.
fn live_at(live: &Liveness, at: u64) -> (u64, BTreeMap<u16, bool>) {
    let mut last = 0;
    let mut now = BTreeMap::new();
    for (input, changes) in live {
        if let Some((t, up)) = changes.iter().rev().find(|(t, _)| *t <= at) {
            last = last.max(*t);
            now.insert(*input, *up);
        }
    }
    (last, now)
}

/// The problem a refusal at the leader's stamp answers with.
fn refused(r: Refused) -> Problem {
    match r {
        Refused::TooSoon { earliest } => Problem::too_soon(earliest),
        r => Problem::new(r.code()),
    }
}

fn not_applied(detail: &str) -> Problem {
    Problem::new("not_applied").detail(detail)
}

/// The status a refusal after admission leaves a command in.
fn status_of(code: &str) -> Status {
    match code {
        "expired" => Status::Expired,
        "cancelled" => Status::Cancelled,
        "command_late" | "superseded" | "activation_late" => Status::Voided,
        c if c.ends_with("_fault") => Status::Voided,
        _ => Status::Failed,
    }
}

/// The API's record of the command `id` from what the log and timeline
/// of this replica say of it.
fn to_record(id: CommandId, r: &CommandRecord) -> Record {
    let (status, reason) = match &r.fate {
        None => (Status::Scheduled, None),
        Some(Fate::Applied) => (Status::Applied, None),
        Some(Fate::Unchanged) => (Status::Unchanged, None),
        Some(Fate::Refused(code)) => (status_of(code), Some(code.clone())),
    };
    Record {
        id,
        name: r.name.clone(),
        status,
        requested: match r.requested {
            When::Immediate => Requested::Immediate,
            When::Absolute(at) => Requested::Absolute(at),
        },
        apply_at: Some(r.apply_at),
        late_by: r.late_by,
        restamps: r.restamps.min(u8::MAX.into()) as u8,
        reason,
        idem: r.key.clone(),
        revision: Some(r.index),
        cancellable_until: Some(r.apply_at.saturating_sub(r.lead)),
    }
}

impl<R: Route> Served<R> {
    pub(crate) fn spawn(
        self: Arc<Self>,
        runtime: &tokio::runtime::Runtime,
        listener: tokio::net::TcpListener,
        api: mfdk_api::Api,
    ) {
        let drained = self.clone();
        runtime.spawn(async move { drained.drain().await });
        runtime.spawn(mfdk_api::serve(listener, Arc::new(api), self));
    }
    /// The backend of the replica `route` names, whose state is of the type the
    /// vocabulary form `state` names among `types`.
    pub fn new(
        route: R,
        commands: Live,
        (state, types): (&Value, &serde_json::Map<String, Value>),
        (decls, known): (Decls, Vec<(String, CommandDigest)>),
        tai: fn() -> u64,
        fixed: Fixed,
    ) -> Result<Served<R>, String> {
        Ok(Served {
            route,
            commands,
            state: from_vocabulary(state, types)?,
            decls,
            known,
            tai,
            fixed,
            ring: Mutex::default(),
            steps: watch::channel(0).0,
            admitted: watch::channel(0).0,
            tracked: Mutex::default(),
            held: Mutex::default(),
            through: AtomicU64::new(0),
            version: watch::channel(0).0,
            series: Default::default(),
            activated: Vec::new(),
            own: Mutex::default(),
            unseen: Mutex::default(),
        })
    }

    /// Reports the commands to the series of `obs`, if any.
    pub fn reporting(mut self, obs: Option<&crate::obs::Obs>) -> Served<R> {
        if let Some(obs) = obs {
            self.series = obs.commands.clone();
            let timeline = obs.timeline.clone();
            self.commands.get().report_to(timeline, (self.tai)());
            self.activated = activated(&obs.registry, &self.known);
        }
        self
    }

    /// The view of the state `bytes` with each input's liveness `live`:
    /// every state field but those skipped from the view; an input is
    /// lost from its `InputLiveness` going down to its going up, and an
    /// output is enabled unless its parameters in `ports` close it.
    fn view_of(
        &self,
        bytes: &[u8],
        live: &BTreeMap<u16, bool>,
        ports: &BTreeMap<String, String>,
    ) -> Result<Value, Problem> {
        let mut state = Value::Null;
        if !bytes.is_empty() {
            state = codec::decode(&self.state, bytes).map_err(|e| not_applied(&e.to_string()))?;
            codec::view(&self.state, &mut state);
        }
        let inputs = self
            .fixed
            .inputs
            .iter()
            .enumerate()
            .map(|(i, (port, fill))| {
                let lost = u16::try_from(i).is_ok_and(|i| live.get(&i) == Some(&false));
                let liveness = if lost { "lost" } else { "live" };
                (port.clone(), json!({"liveness": liveness, "fill": fill}))
            });
        let outputs = self.fixed.outputs.iter().map(|port| {
            let params = ports.get(&crate::routes::command("sender", port));
            let on = params.is_none_or(|p| crate::routes::open(p));
            (port.clone(), json!({"enabled": on}))
        });
        Ok(json!({
            "state": state,
            "config": self.fixed.config,
            "io": {
                "inputs": inputs.collect::<serde_json::Map<_, _>>(),
                "outputs": outputs.collect::<serde_json::Map<_, _>>(),
            },
        }))
    }

    /// Takes the view's changes the reducer recorded since the last call
    /// into the ring, one step per boundary; a reset or a new history
    /// starts the ring afresh from the view now, and the reducer keeps
    /// each change from then on. A reset restores an older state, a
    /// Void's or a snapshot's, whose boundary can lie before the one the
    /// ring named: the ring then starts at the one it named, so a later
    /// view of this history never names an earlier boundary.
    fn catch_up(&self) -> Result<(), Problem> {
        self.catch_up_reading(|_| ())
    }

    /// As [`Served::catch_up`], answering what `read` takes from the
    /// timeline under the lock the changes are taken under, so the ring
    /// holds every change that reading reflects.
    fn catch_up_reading<T>(&self, read: impl FnOnce(&Commands) -> T) -> Result<T, Problem> {
        let mut held = lock(&self.ring);
        let epoch = self.route.epoch();
        let named = held.as_ref().filter(|h| h.epoch == epoch);
        let named = named.map_or(0, |h| h.ring.head().0.at);
        let (changes, resets, fresh, as_of, read) = {
            let mut c = self.commands.get();
            c.keep_changes();
            let as_of = c.product().0;
            let read = read(&c);
            let resets = c.resets();
            let fresh = !held
                .as_ref()
                .is_some_and(|h| h.epoch == epoch && h.resets == resets);
            let fresh = fresh.then(|| {
                let (through, product) = c.product();
                let (live, now) = live_at(&c.observed().live, through);
                let ports = c.observed().ports_at(through);
                let at = c.changed().max(live).max(named);
                (product.to_vec(), now, ports, at)
            });
            (c.take_changes(), resets, fresh, as_of, read)
        };
        let cursor = |at, view: &Value| {
            let canonical =
                mfdk_describe::jcs::to_vec(view).map_err(|e| not_applied(&e.to_string()))?;
            let hash = xxhash_rust::xxh3::xxh3_64(&canonical);
            Ok::<_, Problem>(Cursor { epoch, at, hash })
        };
        if let Some((state, live, ports, at)) = fresh {
            let view = self.view_of(&state, &live, &ports)?;
            let ring = Ring::new(cursor(at, &view)?, view);
            *held = Some(Held {
                epoch,
                resets,
                state,
                ring,
                as_of,
            });
            self.steps.send_modify(|s| *s += 1);
            return Ok(read);
        }
        let h = held.as_mut().expect("a ring unless fresh");
        h.as_of = as_of;
        let head = h.ring.head().0.at;
        let mut changes = changes.into_iter().peekable();
        let mut stepped = false;
        while let Some(first) = changes.next() {
            let at = first.at.max(head);
            let (mut live, mut ports, mut entries) = (first.live, first.ports, first.applied);
            h.state = first.state;
            while let Some(c) = changes.next_if(|c| c.at.max(head) == at) {
                (h.state, live, ports) = (c.state, c.live, c.ports);
                entries.extend(c.applied);
            }
            let view = self.view_of(&h.state, &live, &ports)?;
            let cursor = cursor(at, &view)?;
            if cursor != h.ring.head().0 {
                h.ring.push(cursor, view, entries);
                stepped = true;
            }
        }
        if stepped {
            self.steps.send_modify(|s| *s += 1);
        }
        Ok(read)
    }

    /// The view at the tick boundary the reducer last recorded, its
    /// cursor, which names the boundary the view last changed at, and the
    /// boundary recorded.
    fn view(&self) -> Result<(Cursor, Value, u64), Problem> {
        self.catch_up()?;
        let held = lock(&self.ring);
        let held = held.as_ref().expect("caught up");
        let (cursor, view) = held.ring.head();
        Ok((cursor, view.clone(), held.as_of))
    }

    /// Takes what admission and the reducer made of the commands since
    /// the last call, every `DRAIN`, forever.
    pub async fn drain(&self) {
        loop {
            tokio::time::sleep(DRAIN).await;
            self.take();
        }
    }

    /// What is known of commands whose entry is durable, with `outcomes`
    /// and `settled` added; the rest waits. So nothing here answers or
    /// counts a singleton's command that a crash could still move.
    fn release(&self, outcomes: Vec<Outcome>, settled: Vec<(CommandId, Settled)>) -> Ended {
        let mut held = lock(&self.held);
        held.0.extend(outcomes);
        held.1.extend(settled);
        let through = self.route.durable();
        let (outcomes, waits) =
            (std::mem::take(&mut held.0).into_iter()).partition(|o| o.0 <= through);
        held.0 = waits;
        let waiting: BTreeSet<CommandId> = held.0.iter().map(|o| o.1).collect();
        let (settled, waits) =
            (std::mem::take(&mut held.1).into_iter()).partition(|(id, _)| !waiting.contains(id));
        held.1 = waits;
        (outcomes, settled)
    }

    fn take(&self) {
        // A state that does not decode answers each read of the view with
        // the problem.
        let _ = self.catch_up();
        let mut c = self.commands.get();
        let (outcomes, settled, through) = (c.take_outcomes(), c.take_settled(), c.product().0);
        let moved = self.through.swap(through, Ordering::Relaxed) != through;
        let arrived = !outcomes.is_empty() || !settled.is_empty();
        let (outcomes, settled) = self.release(outcomes, settled);
        let news = arrived || !outcomes.is_empty() || !settled.is_empty();
        let mut tracked = lock(&self.tracked);
        for (_, id, admitted) in &outcomes {
            let Some(t) = tracked.0.get_mut(id) else {
                continue;
            };
            match *admitted {
                Admitted::Yes | Admitted::Cancels(_) => t.admitted = true,
                Admitted::Duplicate(of) => t.duplicate = Some(of),
                Admitted::Locked { by, at } => t.refused = Some(Problem::locked(by, at)),
                Admitted::Refused(code) if !t.admitted => t.refused = Some(Problem::new(code)),
                Admitted::Refused(_) => {}
            }
        }
        drop(tracked);
        // After `tracked`, which says to [`Served::admit`] what counts here.
        self.count(&c, &outcomes, &settled);
        drop(c);
        if news {
            self.admitted.send_modify(|v| *v += 1);
        }
        if moved || news {
            self.version.send_modify(|v| *v += 1);
        }
    }

    /// Counts what became of this replica's commands, and samples what the
    /// log `c` holds.
    fn count(
        &self,
        c: &Commands,
        outcomes: &[(u64, CommandId, Admitted)],
        settled: &[(CommandId, Settled)],
    ) {
        self.series.pending.set(c.pending().count() as f64);
        for (name, enabled) in &self.series.enabled {
            let known = self.known.iter().find(|(n, _)| n == name);
            let on = known.is_some_and(|(n, digest)| c.admission().is_enabled(n, digest));
            enabled.set(f64::from(u8::from(on)));
        }
        let now = (self.tai)();
        let mut own = lock(&self.own);
        for (_, id, admitted) in outcomes {
            let Some(o) = own.get_mut(id) else { continue };
            let outcome = match admitted {
                Admitted::Yes | Admitted::Cancels(_) => {
                    o.committed = Some(now);
                    if !o.scheduled {
                        let took = now.saturating_sub(o.received);
                        self.series.took("submit_to_commit", took);
                    }
                    continue;
                }
                Admitted::Duplicate(_) => "duplicate",
                Admitted::Refused(code) if o.committed.is_some() => match *code {
                    "expired" | "command_late" => "late",
                    "cancelled" | "superseded" | "activation_late" => "not_applied",
                    _ => "failed",
                },
                // Its sender is answered the problem, which counts it.
                Admitted::Refused(_) | Admitted::Locked { .. } => {
                    own.remove(id);
                    continue;
                }
            };
            self.series.ended(&o.name, outcome);
            own.remove(id);
        }
        for (id, settled) in settled {
            let r = c
                .record_of(*id)
                .filter(|_| !matches!(settled, Settled::Restamped(_)));
            if let Some(r) = r.filter(|r| r.requested != When::Immediate)
                && let Some((_, late)) = self.activated.iter().find(|(n, _)| *n == r.name)
            {
                late.set(r.late_by as f64 / 1e9);
            }
            let outcome = match settled {
                Settled::Applied => "applied",
                Settled::Unchanged => "unchanged",
                Settled::Restamped(_) => continue,
            };
            let Some(o) = own.remove(id) else { continue };
            self.series.ended(&o.name, outcome);
            let Some(committed) = o.committed.filter(|_| !o.scheduled) else {
                continue;
            };
            let apply_at = c.record_of(*id).map_or(now, |r| r.apply_at);
            let applied = apply_at.max(committed);
            self.series.took("commit_to_apply", applied - committed);
            let mut unseen = lock(&self.unseen);
            if unseen.len() == RECORDS {
                unseen.pop_front();
            }
            unseen.push_back(Unseen {
                received: o.received,
                apply_at,
                applied,
            });
        }
        // The reducer works ahead of the clock, so most often the tick is
        // still to come. One withheld here shows on another replica, and one
        // that no tick shows within [`WAIT`] is given up.
        lock(&self.unseen).retain(|u| {
            let Some(written) = self.commands.on_air().settled(u.apply_at) else {
                return now < u.applied + WAIT.as_nanos() as u64;
            };
            if let Some(written) = written {
                let end = written.max(u.applied);
                self.series.took("apply_to_observed", end - u.applied);
                (self.series).took("end_to_end", end.saturating_sub(u.received));
            }
            false
        });
    }

    /// Waits for the end of the command `id` to count it, for the last
    /// [`RECORDS`] whose end is open: that of one whose client went away
    /// before its commit, or that a snapshot install settled, never comes.
    fn await_end(&self, id: CommandId, command: Own) {
        let mut own = lock(&self.own);
        if own.len() >= RECORDS {
            let oldest = own
                .iter()
                .min_by_key(|(_, o)| o.received)
                .map(|(id, _)| *id);
            oldest.map(|id| own.remove(&id));
        }
        own.insert(id, command);
    }

    fn track(&self, id: CommandId) {
        let mut tracked = lock(&self.tracked);
        tracked.0.insert(id, Tracked::default());
        tracked.1.push_back(id);
        while tracked.1.len() > RECORDS {
            let old = tracked.1.pop_front().expect("past the bound");
            tracked.0.remove(&old);
        }
    }

    fn forget(&self, id: CommandId) {
        let mut tracked = lock(&self.tracked);
        tracked.0.remove(&id);
        tracked.1.retain(|i| *i != id);
    }

    /// What this replica's log and timeline say of the command `id`.
    fn known(&self, id: CommandId) -> Option<CommandRecord> {
        self.commands.get().record_of(id)
    }

    /// Takes `request` to the leader and follows it to its admission,
    /// within [`WAIT`] of its receipt. Returns the id whose record answers
    /// it: its own, or, for a resend, the first copy's.
    async fn admit(&self, request: Request, gate: bool) -> Result<CommandId, Problem> {
        let deadline = tokio::time::Instant::now() + WAIT;
        let mut id = [0; 16];
        let provider = mfdk_replica::tls_provider();
        provider
            .secure_random
            .fill(&mut id)
            .map_err(|_| not_applied("no random id"))?;
        let id = CommandId(id);
        let receipt = Receipt {
            replica: self.route.me(),
            tai: (self.tai)(),
        };
        let envelope =
            Envelope::receive(request, id, receipt).map_err(|_| Problem::new("too_large"))?;
        let enabled = self
            .commands
            .get()
            .admission()
            .is_enabled(&envelope.name, &envelope.digest);
        if gate && !enabled {
            return Err(Problem::new("command_unavailable"));
        }
        self.series.received(envelope.principal.via);
        if self.series.enabled.iter().any(|(n, _)| *n == envelope.name) {
            let own = Own {
                name: envelope.name.clone(),
                received: receipt.tai,
                scheduled: envelope.requested != When::Immediate,
                committed: None,
            };
            self.await_end(id, own);
        }
        self.track(id);
        let mut answer = self.admitted(id, envelope, deadline).await;
        if answer.is_err() {
            // Read under the lock `count` takes after it: a command
            // admitted since is counted there, any other by the API.
            let mut own = lock(&self.own);
            let admitted = lock(&self.tracked).0.get(&id).and_then(|t| t.verdict(id));
            answer = admitted.unwrap_or(answer);
            if answer.is_err() {
                own.remove(&id);
            }
        }
        self.forget(id);
        answer
    }

    async fn admitted(
        &self,
        id: CommandId,
        envelope: Envelope,
        deadline: tokio::time::Instant,
    ) -> Result<CommandId, Problem> {
        let tracked = || lock(&self.tracked).0.get(&id).cloned();
        let version = self.version.subscribe();
        admission(
            id,
            self.route.to_leader(envelope),
            tracked,
            version,
            deadline,
        )
        .await
    }

    /// The record of `id` once `done` holds of it, or once its apply
    /// point, moved by each restamp, lies a [`WAIT`] behind; `None` when
    /// this replica keeps no record of it.
    async fn follow(
        &self,
        id: CommandId,
        done: impl Fn(&CommandRecord) -> bool,
    ) -> Option<(CommandRecord, bool)> {
        let start = (tokio::time::Instant::now(), (self.tai)());
        let version = self.version.subscribe();
        follow(|| self.known(id), done, version, start).await
    }

    /// The submit of IS-12 writes through this backend on `runtime`.
    pub fn is12_submit(self: &Arc<Self>, runtime: tokio::runtime::Handle) -> Is12Submit {
        let served = self.clone();
        Arc::new(move |w| runtime.block_on(served.is12(w)))
    }

    /// Takes the IS-12 write `w` to the log as an unauthenticated IS-12
    /// command and follows it to its apply. One applied leaves an audit
    /// record, as does one that can still apply after its answer; one
    /// refused is [`is12_refused`], and its code returned.
    async fn is12(&self, w: Is12) -> Result<(), String> {
        let (object, property) = match &w {
            Is12::Set { path, property, .. } => (json!(path), Some(*property)),
            Is12::Reset { path } => (json!(path), None),
        };
        let audit = |status, answer| {
            mfdk_api::Audit::begin(IS12, &is12_principal(), |r| {
                mfdk_obs::log::audit("command", r)
            })
            .with("object", object.clone())
            .with("property", is12_property(property))
            .answered(status, &answer)
        };
        match self.is12_applied(&w).await {
            Ok(answer) => {
                audit(200, answer);
                Ok(())
            }
            Err(code) => {
                if code == "not_applied" {
                    audit(500, json!({"code": code}));
                } else {
                    is12_refused(object.clone(), property, 500, &code);
                }
                Err(code)
            }
        }
    }

    /// The id and status of `w` once applied; the refusal's code
    /// otherwise, `not_applied` where nothing says it was refused. One the
    /// values held here leave no room for never reaches the log.
    async fn is12_applied(&self, w: &Is12) -> Result<Value, String> {
        let args = postcard::to_stdvec(w).expect("a write encodes");
        let mut observed = self.commands.get().observed().clone();
        observed.is12(&args, 0)?;
        let request = Request {
            key: None,
            principal: is12_principal(),
            name: IS12.into(),
            digest: mfdk_replica::entry::is12_digest(),
            args,
            requested: Requested::Immediate,
            late: Late::Earliest,
            expires: None,
            preempt: false,
        };
        let id = (self.admit(request, true).await).map_err(|p| p.code().to_owned())?;
        let fate = self.follow(id, |r| r.fate.is_some()).await;
        let status = match fate.and_then(|(r, _)| r.fate) {
            Some(Fate::Applied) => "applied",
            Some(Fate::Unchanged) => "unchanged",
            Some(Fate::Refused(code)) => return Err(code),
            _ => return Err("not_applied".into()),
        };
        Ok(json!({"id": mfdk_api::id_string(id), "status": status}))
    }

    /// The `too_late` problem of a cancel of `target`, with its record.
    fn too_late(&self, target: CommandId) -> Problem {
        let record = self.record(target).map(|r| r.json());
        Problem::new("too_late").with("record", json!(record))
    }
}

/// The detail of a `not_applied` no leader stamped. It does not commit
/// later, unless the leader took it and was lost before it answered.
pub(crate) const NO_LEADER: &str = "no leader stamped it";

/// Waits for `hand_off`, the leader's stamp of `id`, and then for its
/// admission, which `tracked` reads at each change `version` signals,
/// both by `deadline`. Returns the id whose record answers it.
async fn admission(
    id: CommandId,
    hand_off: impl Future<Output = Result<Stamp, Forward>>,
    tracked: impl Fn() -> Option<Tracked>,
    mut version: watch::Receiver<u64>,
    deadline: tokio::time::Instant,
) -> Result<CommandId, Problem> {
    match tokio::time::timeout_at(deadline, hand_off).await {
        Ok(Ok(_)) => {}
        Ok(Err(Forward::Refused(r))) => return Err(refused(r)),
        Ok(Err(Forward::NotLeading)) => return Err(not_applied(NO_LEADER)),
        Ok(Err(Forward::Unknown)) => return Err(not_applied("not known to be applied")),
        // The leader has it and may still commit it.
        Err(_) => return Err(not_applied("not stamped in time")),
    }
    loop {
        if let Some(verdict) = tracked().and_then(|t| t.verdict(id)) {
            return verdict;
        }
        if !matches!(
            tokio::time::timeout_at(deadline, version.changed()).await,
            Ok(Ok(()))
        ) {
            return Err(not_applied("not committed in time"));
        }
    }
}

/// The record `known` reads once `done` holds of it, or once its apply
/// point, moved by each restamp, lies a [`WAIT`] behind `start`, an
/// instant and its TAI ns; read again at each change `version` signals.
async fn follow(
    known: impl Fn() -> Option<CommandRecord>,
    done: impl Fn(&CommandRecord) -> bool,
    mut version: watch::Receiver<u64>,
    start: (tokio::time::Instant, u64),
) -> Option<(CommandRecord, bool)> {
    loop {
        let r = known()?;
        if done(&r) {
            return Some((r, true));
        }
        let ahead = Duration::from_nanos(r.apply_at.saturating_sub(start.1));
        let deadline = start.0 + ahead + WAIT;
        if !matches!(
            tokio::time::timeout_at(deadline, version.changed()).await,
            Ok(Ok(()))
        ) {
            return Some((r, false));
        }
    }
}

impl<R: Route> Backend for Served<R> {
    async fn submit(&self, request: Request, respond_async: bool) -> Result<Record, Problem> {
        let immediate = request.requested == Requested::Immediate;
        let id = self.admit(request, true).await?;
        let Some(record) = self.record(id) else {
            // A resend whose first copy this replica holds no record of.
            let detail = "the record of its first copy is not kept here";
            let first = json!(mfdk_api::id_string(id));
            return Err(Problem::new("not_found").detail(detail).with("id", first));
        };
        if respond_async || !immediate {
            return Ok(record);
        }
        let followed = self.follow(id, |r| r.fate.is_some()).await;
        Ok(followed.map_or(record, |(r, _)| to_record(id, &r)))
    }

    /// Follows the command of `record` until it was refused, or the
    /// outputs' flows hold a tick at or after its apply point.
    async fn observed(&self, record: Record) -> (Record, bool) {
        let on_air = self.commands.on_air();
        let _waiting = on_air.wait();
        let done = |r: &CommandRecord| match r.fate {
            None => false,
            Some(Fate::Refused(_)) => true,
            Some(_) => on_air.through() >= r.apply_at,
        };
        match self.follow(record.id, done).await {
            Some((r, done)) => {
                let applied = !matches!(r.fate, Some(Fate::Refused(_)));
                (to_record(record.id, &r), done && applied)
            }
            None => (record, false),
        }
    }

    /// Takes a cancel of `target` to the log and waits for it to take
    /// effect at its apply point: the target's record, cancelled, or
    /// `too_late` when the target applied first.
    async fn cancel(
        &self,
        target: CommandId,
        principal: Principal,
        key: Option<String>,
    ) -> Result<Record, Problem> {
        let request = Request {
            key,
            principal,
            name: CANCEL.into(),
            digest: [0; 32],
            args: target.0.to_vec(),
            requested: Requested::Immediate,
            late: Late::Earliest,
            expires: None,
            preempt: false,
        };
        let cancel = match self.admit(request, false).await {
            Ok(cancel) => cancel,
            Err(p) if p.code() == "too_late" => return Err(self.too_late(target)),
            Err(p) => return Err(p),
        };
        match self.follow(cancel, |r| r.fate.is_some()).await {
            None => Err(not_applied("the cancel's record is not kept here")),
            Some((_, false)) => Err(not_applied("the cancel did not take effect in time")),
            Some((r, _)) if r.fate == Some(Fate::Applied) => match self.known(target) {
                Some(t) => Ok(to_record(target, &t)),
                None => Err(not_applied("the target's record is not kept here")),
            },
            Some(_) => Err(self.too_late(target)),
        }
    }

    fn record(&self, id: CommandId) -> Option<Record> {
        let r = self.known(id)?;
        (![CANCEL, IS12].contains(&&*r.name)).then(|| to_record(id, &r))
    }

    fn records(&self, status: Option<&str>, key: Option<&str>) -> Vec<Record> {
        let sets = |name: &str, key: &str| {
            let keys = self.decls.get(name).map_or(&[][..], |d| &d.keys[..]);
            keys.iter().any(|k| covers(k, key) || covers(key, k))
        };
        let c = self.commands.get();
        c.records()
            .into_iter()
            .filter(|(_, r)| ![CANCEL, IS12].contains(&&*r.name) && !r.name.starts_with(IS05))
            .map(|(id, r)| to_record(id, &r))
            .filter(|r| status.is_none_or(|s| r.status.name() == s))
            .filter(|r| key.is_none_or(|k| sets(&r.name, k)))
            .collect()
    }

    async fn state(&self, min_cursor: Option<Cursor>) -> Result<Value, Problem> {
        let mut version = self.version.subscribe();
        let epoch = self.route.epoch();
        // A cursor of another history is reached at once.
        let target = min_cursor.filter(|c| c.epoch == epoch).map_or(0, |c| c.at);
        let reached = async {
            while self.commands.get().product().0 < target {
                if version.changed().await.is_err() {
                    break;
                }
            }
        };
        if tokio::time::timeout(WAIT, reached).await.is_err() {
            return Err(not_applied("the view has not reached min_cursor"));
        }
        let (cursor, view, as_of) = self.view()?;
        Ok(json!({"cursor": cursor.to_string(), "asOf": format_time(as_of), "view": view}))
    }

    fn since(&self, cursor: &Cursor) -> Option<Vec<Delta>> {
        self.catch_up().ok()?;
        let held = lock(&self.ring);
        let steps = held.as_ref()?.ring.since(cursor)?;
        let delta = |s: Step| Delta {
            cursor: s.cursor,
            ops: s.ops,
            entries: s.entries,
        };
        Some(steps.into_iter().map(delta).collect())
    }

    fn steps(&self) -> watch::Receiver<u64> {
        self.steps.subscribe()
    }

    fn welcome(&self) -> Value {
        json!({"replica": self.route.me().to_string(), "tai": format_time((self.tai)())})
    }

    fn status(&self) -> Value {
        let halted = {
            let c = self.commands.get();
            c.halts(c.product().0)
        };
        let mut status = self.route.status();
        status["halted"] = json!(halted);
        status
    }

    fn admission(&self, pending: bool) -> mfdk_api::Admission {
        let read = |c: &Commands| {
            // The Connection API's commands are taken there alone, and
            // the device model's over IS-12.
            let own = |name: &str| name != IS12 && !name.starts_with(IS05);
            let known = self.known.iter().filter(|(name, _)| own(name));
            let enabled = known.map(|(name, digest)| {
                let on = c.admission().is_enabled(name, digest);
                (name.clone(), on)
            });
            // The view shows a command the reducer took out only once it
            // recorded the state it leads to, so it is listed until then.
            // Taken ones come after the others there, though they apply first.
            let mut unrecorded: Vec<_> = c.unrecorded().filter(|_| pending).collect();
            unrecorded.sort_unstable_by_key(|(slot, _)| *slot);
            let pending = unrecorded
                .into_iter()
                .filter(|(_, e)| e.name != CANCEL && own(&e.name))
                .filter_map(|(slot, e)| {
                    let record = to_record(e.id, &c.record_of(e.id)?);
                    Some(mfdk_api::Pending {
                        id: e.id,
                        name: e.name.clone(),
                        args: e.args.clone(),
                        apply_at: slot.0,
                        keys: self
                            .decls
                            .get(&e.name)
                            .map(|d| d.keys.clone())
                            .unwrap_or_default(),
                        record,
                    })
                });
            mfdk_api::Admission {
                log: c.applied(),
                enabled: enabled.collect(),
                pending: pending.collect(),
            }
        };
        // A state that does not decode leaves the view where it was; the
        // admission is read all the same.
        self.catch_up_reading(read)
            .unwrap_or_else(|_| read(&self.commands.get()))
    }

    fn admitted(&self) -> watch::Receiver<u64> {
        self.admitted.subscribe()
    }

    fn time(&self) -> Value {
        let floor = self.commands.get().admission().floor();
        json!({"tai": format_time((self.tai)()), "floor": format_time(floor)})
    }

    fn replicas(&self) -> Value {
        self.route.replicas()
    }
}

#[cfg(test)]
mod tests {
    use crate::common::logged::logged;
    use mfdk_replica::stamp::Lead;
    use mfdk_replica::wire::{Hello, WIRE};
    use mfdk_time::{Harness, Rate};
    use tokio::time::Instant;

    use super::*;

    const S: u64 = 1_000_000_000;

    // IS-12 writes are no command of the function: a client of the command
    // API finds neither them nor whether they are enabled. One the bounds
    // refuse is answered at once and never handed to the leader.
    #[tokio::test]
    async fn the_command_api_keeps_is12_writes_to_itself() {
        use mfdk_replica::state::State;
        use openraft::{CommittedLeaderId, LogId};
        let known = [
            ("cut".to_owned(), [1; 32]),
            (IS12.to_owned(), mfdk_replica::entry::is12_digest()),
        ];
        let mut c = Commands::new(known.clone().into(), [0; 32], Decls::new());
        let set = |value: String| Is12::Set {
            path: vec!["root".into()],
            property: (1, 6),
            value,
        };
        let envelope = |id: u8, name: usize, args| {
            let request = Request {
                key: None,
                principal: is12_principal(),
                name: known[name].0.clone(),
                digest: known[name].1,
                args,
                requested: Requested::Immediate,
                late: Late::Earliest,
                expires: None,
                preempt: false,
            };
            let receipt = Receipt { replica: 1, tai: 1 };
            Envelope::receive(request, CommandId([id; 16]), receipt).unwrap()
        };
        let stamp = Stamp {
            apply_at: 2,
            floor: 1,
            lead: 0,
            late_by: 0,
            term: 1,
        };
        let write = postcard::to_stdvec(&set("1".into())).unwrap();
        let commands = vec![
            (envelope(1, 0, vec![]), stamp),
            (envelope(2, 1, write), stamp),
        ];
        let bodies = [
            Body::EnableCommands(known.to_vec()),
            Body::Commands(commands),
        ];
        for (index, body) in (1..).zip(bodies) {
            let entry = Entry {
                e_ns: 1,
                floor_ns: 1,
                body,
            };
            let at = LogId::new(CommittedLeaderId::new(1, 1), index);
            c.apply(at, Some(&entry.encode().unwrap())).unwrap();
        }
        assert_eq!(c.observed().properties.len(), 1);
        let (own, mut handed) = mpsc::channel(1);
        let route = Alone {
            me: 1,
            own,
            applied: Arc::new(AtomicU64::new(0)),
        };
        let served = Served::new(
            route,
            Live::new(c),
            (&json!({"u32": {}}), &serde_json::Map::new()),
            (Decls::new(), known.to_vec()),
            || 1,
            Fixed::default(),
        )
        .unwrap();
        let names: Vec<String> = (served.records(None, None).into_iter())
            .map(|r| r.name)
            .collect();
        assert_eq!(names, ["cut"]);
        let found = |id| served.record(CommandId([id; 16])).is_some();
        assert_eq!((found(1), found(2)), (true, false));
        let enabled = served.admission(true).enabled;
        assert_eq!(enabled, BTreeMap::from([("cut".to_owned(), true)]));
        let long = set("1".repeat(mfdk_replica::observe::VALUE_BYTES + 1));
        assert_eq!(served.is12(long).await, Err("too_large".into()));
        assert!(handed.try_recv().is_err());
    }

    fn intake() -> Intake {
        let hello = Hello {
            slot: String::new(),
            incarnation_seq: 0,
            node: 1,
            wire: WIRE,
            digests: vec![],
            seat: None,
        };
        Intake::new(Endpoint::new(hello, false).0, Vec::new(), Decls::new())
    }

    fn leader() -> Leader {
        let lead = Lead::new(&Harness, Rate::new(50, 1).unwrap(), 30_000_000);
        Leader::new(lead, Decls::new())
    }

    fn request(name: &str) -> Request {
        Request {
            key: None,
            principal: Principal::default(),
            name: name.into(),
            digest: [1; 32],
            args: vec![],
            requested: Requested::Immediate,
            late: Late::Earliest,
            expires: None,
            preempt: false,
        }
    }

    fn envelope(id: u8, tai: u64) -> Envelope {
        let receipt = Receipt { replica: 2, tai };
        Envelope::receive(request("cut"), CommandId([id; 16]), receipt).unwrap()
    }

    type Answer = oneshot::Receiver<Result<Stamp, Forward>>;

    /// The command `id` received at `tai`, arrived at `intake`.
    fn arrive(intake: &Intake, id: u8, tai: u64) -> Answer {
        let (answer, rx) = oneshot::channel();
        let call = CommandCall {
            envelope: envelope(id, tai),
            answer,
        };
        intake.own.try_send(call).unwrap();
        rx
    }

    fn stamp() -> Stamp {
        Stamp {
            apply_at: 5 * S,
            floor: 4 * S,
            lead: 0,
            late_by: 0,
            term: 1,
        }
    }

    // Each command received here counts once, by how it ended, and one
    // that asked to apply at once gives its latency by stage. One received
    // at another replica counts there.
    #[tokio::test]
    async fn a_command_counts_where_it_was_received_by_how_it_ended() {
        use mfdk_replica::entry::{Verdict, Void};
        use mfdk_replica::state::State;
        use mfdk_replica::timeline::Reduced;
        use openraft::{CommittedLeaderId, LogId};
        static NOW: AtomicU64 = AtomicU64::new(0);
        let r = mfdk_obs::metrics::Registry::new();
        let read = |name: &str| -> f64 {
            let page = r.render();
            let line = page
                .lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '));
            line.unwrap_or_else(|| panic!("no {name}")).parse().unwrap()
        };
        let known = [("cut".to_owned(), [1; 32])];
        let mut c = Commands::new(known.clone().into(), [0; 32], Decls::new());
        c.keep_outcomes(true);
        let (own, mut handed) = mpsc::channel(1);
        let route = Alone {
            me: 1,
            own,
            applied: Arc::new(AtomicU64::new(u64::MAX)),
        };
        let mut served = Served::new(
            route,
            Live::new(c),
            (&json!({"u32": {}}), &serde_json::Map::new()),
            (Decls::new(), known.to_vec()),
            || NOW.load(Ordering::Relaxed),
            Fixed::default(),
        )
        .unwrap();
        served.series = mfdk_api::series::Commands::register(&r, &["cut"]);
        let mut index = 0;
        let mut enter = |body| {
            index += 1;
            let entry = Entry {
                e_ns: S,
                floor_ns: S,
                body,
            };
            let at = LogId::new(CommittedLeaderId::new(1, 1), index);
            let bytes = entry.encode().unwrap();
            served.commands.get().apply(at, Some(&bytes)).unwrap();
            served.take();
            index
        };
        served.take();
        assert_eq!(read("mfdk_command_enabled_digests{command=\"cut\"}"), 0.0);
        enter(Body::EnableCommands(known.to_vec()));
        assert_eq!(read("mfdk_command_enabled_digests{command=\"cut\"}"), 1.0);

        let ended = |outcome: &str| {
            read(&format!(
                "mfdk_command_total{{command=\"cut\",outcome=\"{outcome}\"}}"
            ))
        };
        let settle = |reduced: Reduced| {
            served
                .commands
                .get()
                .advance(u64::MAX, |_| false, |_| reduced);
            served.take();
        };
        let done = |unchanged, failed| Reduced {
            state: None,
            fault: None,
            failed,
            unchanged,
        };
        // The lane settles the tick starting at `start`.
        let tick = |start, written| {
            served.commands.on_air().settle(start, written);
            served.take();
        };
        let mut apply_at = 10 * S;
        for (n, outcome) in (1..).zip([
            "applied",
            "unchanged",
            "failed",
            "late",
            "not_applied",
            "duplicate",
        ]) {
            let key = if outcome == "duplicate" {
                "1"
            } else {
                &n.to_string()
            };
            let request = Request {
                key: Some(key.to_owned()),
                ..request("cut")
            };
            apply_at += 10 * S;
            NOW.store(apply_at - S, Ordering::Relaxed);
            let stamp = Stamp {
                apply_at,
                ..stamp()
            };
            let commit = async {
                let call: CommandCall = handed.recv().await.unwrap();
                NOW.store(apply_at - S / 2, Ordering::Relaxed);
                let at = enter(Body::Commands(vec![(call.envelope, stamp)]));
                call.answer.send(Ok(stamp)).unwrap();
                at
            };
            let (admitted, at) = tokio::join!(served.admit(request, true), commit);
            admitted.unwrap();
            let pending = f64::from(u8::from(outcome != "duplicate"));
            assert_eq!(read("mfdk_command_pending"), pending, "{outcome}");
            NOW.store(apply_at + S / 4, Ordering::Relaxed);
            let mut void = |why| {
                let held = |index| index == at;
                (served.commands.get()).advance(u64::MAX, held, |_| done(vec![], vec![]));
                enter(Body::Decide {
                    index: at,
                    verdicts: vec![Verdict::Void(why)],
                });
            };
            match outcome {
                "unchanged" => settle(done(vec![0], vec![])),
                "failed" => settle(done(vec![], vec![(0, "refused")])),
                "late" => void(Void::Late),
                "not_applied" => void(Void::Superseded),
                _ => settle(done(vec![], vec![])),
            }
            assert_eq!(ended(outcome), 1.0, "{outcome}");
            let stage = |stage: &str| {
                let of = |part| {
                    read(&format!(
                        "mfdk_command_latency_seconds_{part}{{stage=\"{stage}\"}}"
                    ))
                };
                (of("count"), of("sum"))
            };
            if outcome == "applied" {
                assert_eq!(stage("end_to_end").0, 0.0, "its tick is to come");
            }
            tick(apply_at, Some(apply_at + S / 4));
            if outcome == "applied" {
                assert_eq!(stage("submit_to_commit"), (1.0, 0.5));
                assert_eq!(stage("commit_to_apply"), (1.0, 0.5));
                assert_eq!(stage("apply_to_observed"), (1.0, 0.25));
                assert_eq!(stage("end_to_end"), (1.0, 1.25));
            }
        }
        assert_eq!(read("mfdk_command_origin_total{origin=\"http\"}"), 6.0);
        assert_eq!(read("mfdk_command_pending"), 0.0);
        assert!(lock(&served.own).is_empty());

        let stamp = Stamp {
            apply_at: apply_at + S,
            ..stamp()
        };
        enter(Body::Commands(vec![(envelope(9, 1), stamp)]));
        settle(done(vec![], vec![]));
        assert_eq!(ended("applied"), 1.0, "another replica's");
        let refuse = async {
            let call: CommandCall = handed.recv().await.unwrap();
            call.answer.send(Err(Forward::NotLeading)).unwrap();
        };
        let (answer, ()) = tokio::join!(served.admit(request("cut"), true), refuse);
        assert_eq!(answer.unwrap_err().code(), "not_applied");
        assert!(lock(&served.own).is_empty(), "the API counts its refusal");

        let stages = || {
            [
                "submit_to_commit",
                "commit_to_apply",
                "apply_to_observed",
                "end_to_end",
            ]
            .map(|stage| {
                read(&format!(
                    "mfdk_command_latency_seconds_sum{{stage=\"{stage}\"}}"
                ))
            })
        };
        // The reducer works ahead of the clock: a command it settles
        // before its apply point ends once its tick is committed, the first
        // from the apply point on.
        let before = stages();
        apply_at += 10 * S;
        NOW.store(apply_at - S - S / 4, Ordering::Relaxed);
        let stamp = Stamp { apply_at, ..stamp };
        let commit = async {
            let call: CommandCall = handed.recv().await.unwrap();
            NOW.store(apply_at - S, Ordering::Relaxed);
            enter(Body::Commands(vec![(call.envelope, stamp)]));
            call.answer.send(Ok(stamp)).unwrap();
        };
        let (admitted, ()) = tokio::join!(served.admit(request("cut"), true), commit);
        admitted.unwrap();
        settle(done(vec![], vec![]));
        tick(apply_at - S / 4, Some(apply_at));
        let took = || -> Vec<f64> { stages().iter().zip(before).map(|(a, b)| a - b).collect() };
        assert_eq!(took(), [0.25, 1.0, 0.0, 0.0]);
        tick(apply_at + S / 4, Some(apply_at + S / 2));
        assert_eq!(took(), [0.25, 1.0, 0.5, 1.75]);
        let after = stages();

        // How long a scheduled one waits is its sender's choice.
        apply_at += 10 * S;
        let stamp = Stamp { apply_at, ..stamp };
        let commit = async {
            let call: CommandCall = handed.recv().await.unwrap();
            enter(Body::Commands(vec![(call.envelope, stamp)]));
            call.answer.send(Ok(stamp)).unwrap();
        };
        let scheduled = Request {
            requested: Requested::Absolute(apply_at),
            ..request("cut")
        };
        let (admitted, ()) = tokio::join!(served.admit(scheduled, true), commit);
        admitted.unwrap();
        settle(done(vec![], vec![]));
        tick(apply_at, Some(apply_at));
        assert_eq!(ended("applied"), 3.0);
        assert_eq!(stages(), after, "a scheduled command has no latency");

        // The leader is lost after the command committed and before it
        // answered: the command counts once, as what this replica saw.
        apply_at += 10 * S;
        let stamp = Stamp { apply_at, ..stamp };
        let commit = async {
            let call: CommandCall = handed.recv().await.unwrap();
            enter(Body::Commands(vec![(call.envelope, stamp)]));
            settle(done(vec![], vec![]));
            call.answer.send(Err(Forward::NotLeading)).unwrap();
        };
        let (admitted, ()) = tokio::join!(served.admit(request("cut"), true), commit);
        assert!(admitted.is_ok(), "{admitted:?}");
        assert_eq!(ended("applied"), 4.0);
        // Its tick, withheld here, shows on another replica.
        let end = || stages()[3];
        let before = end();
        tick(apply_at, None);
        tick(apply_at + S, Some(apply_at + 2 * S));
        assert_eq!(end(), before);
        assert!(lock(&served.unseen).is_empty());

        // One the lane settles no tick for is given up.
        apply_at += 10 * S;
        let stamp = Stamp { apply_at, ..stamp };
        let commit = async {
            let call: CommandCall = handed.recv().await.unwrap();
            enter(Body::Commands(vec![(call.envelope, stamp)]));
            call.answer.send(Ok(stamp)).unwrap();
        };
        let (admitted, ()) = tokio::join!(served.admit(request("cut"), true), commit);
        admitted.unwrap();
        settle(done(vec![], vec![]));
        let wait = WAIT.as_nanos() as u64;
        NOW.store(apply_at + wait - 1, Ordering::Relaxed);
        served.take();
        assert_eq!(lock(&served.unseen).len(), 1);
        NOW.store(apply_at + wait, Ordering::Relaxed);
        served.take();
        assert!(lock(&served.unseen).is_empty());

        // One admission refuses counts where its sender is answered.
        let counts = || {
            let page = r.render();
            let total = page
                .lines()
                .filter(|l| l.starts_with("mfdk_command_total{"));
            total.map(str::to_owned).collect::<Vec<_>>()
        };
        let before = counts();
        let commit = async {
            let call: CommandCall = handed.recv().await.unwrap();
            enter(Body::Commands(vec![(call.envelope, stamp)]));
            call.answer.send(Ok(stamp)).unwrap();
        };
        let reused = Request {
            key: Some("1".into()),
            args: vec![1],
            ..request("cut")
        };
        let (answer, ()) = tokio::join!(served.admit(reused, true), commit);
        assert_eq!(answer.unwrap_err().code(), "idempotency_mismatch");
        assert_eq!(counts(), before);
        assert!(lock(&served.own).is_empty());
    }

    // Commands whose clients went away before a leader took them hold no
    // more than the last [`RECORDS`] places, and the newest keeps its own.
    #[tokio::test]
    async fn commands_nobody_waits_for_hold_a_bounded_number_of_places() {
        static NOW: AtomicU64 = AtomicU64::new(0);
        let r = mfdk_obs::metrics::Registry::new();
        let known = [("cut".to_owned(), [1; 32])];
        let (own, _handed) = mpsc::channel(1);
        let route = Alone {
            me: 1,
            own,
            applied: Arc::new(AtomicU64::new(0)),
        };
        let mut served = Served::new(
            route,
            Live::new(Commands::new(known.clone().into(), [0; 32], Decls::new())),
            (&json!({"u32": {}}), &serde_json::Map::new()),
            (Decls::new(), known.to_vec()),
            || NOW.fetch_add(1, Ordering::Relaxed),
            Fixed::default(),
        )
        .unwrap();
        served.series = mfdk_api::series::Commands::register(&r, &["cut"]);
        for _ in 0..RECORDS + 100 {
            let call = served.admit(request("cut"), false);
            let gone = tokio::time::timeout(Duration::ZERO, call).await;
            assert!(gone.is_err());
        }
        let own = lock(&served.own);
        assert_eq!(own.len(), RECORDS);
        let oldest = own.values().map(|o| o.received).min().unwrap();
        assert!(oldest >= 100, "{oldest}");
    }

    // A scheduled command stays listed as pending on a replica that loads
    // its state from a snapshot, keyless or not, on an empty replica as on
    // one that ran before. One that ended meanwhile is listed on neither.
    // The pending ones, 20 minutes ahead, stay listed 16 minutes on.
    #[test]
    fn a_loaded_state_lists_its_pending_commands() {
        use mfdk_replica::entry::Idem;
        use mfdk_replica::state::State;
        use openraft::{CommittedLeaderId, LogId};
        let known = [("cut".to_owned(), [1; 32])];
        let new = || Commands::new(known.clone().into(), [0; 32], Decls::new());
        let at = |apply_at| Stamp {
            apply_at,
            ..stamp()
        };
        let (early, far, now) = (at(3 * S), at(1200 * S), 960 * S);
        let mut keyed = envelope(2, 1);
        keyed.idem = Some(Idem {
            iss: String::new(),
            sub: String::new(),
            key: "k".into(),
            payload: [0; 32],
        });
        let bodies = [
            Body::EnableCommands(known.to_vec()),
            Body::Commands(vec![(envelope(1, 1), far)]),
            Body::Commands(vec![(keyed, far)]),
            Body::Commands(vec![(envelope(3, 1), early)]),
        ];
        let (mut donor, mut live) = (new(), new());
        for (index, body) in (1..).zip(bodies) {
            let entry = Entry {
                e_ns: 1,
                floor_ns: 1,
                body,
            };
            let at = LogId::new(CommittedLeaderId::new(1, 1), index);
            for c in [&mut donor, &mut live] {
                c.apply(at, Some(&entry.encode().unwrap())).unwrap();
            }
        }
        donor.advance(4 * S, |_| false, |_| vec![]);
        let snapshot = donor.encode();
        for mut c in [new(), live] {
            c.install(&snapshot, None).unwrap();
            let entry = Entry {
                e_ns: now,
                floor_ns: now,
                body: Body::Commands(vec![(envelope(4, 1), at(now))]),
            };
            let log_id = LogId::new(CommittedLeaderId::new(1, 1), 5);
            c.apply(log_id, Some(&entry.encode().unwrap())).unwrap();
            c.advance(now, |_| false, |_| vec![]);
            let route = Alone {
                me: 1,
                own: mpsc::channel(1).0,
                applied: Arc::new(AtomicU64::new(0)),
            };
            let served = Served::new(
                route,
                Live::new(c),
                (&json!({"u32": {}}), &serde_json::Map::new()),
                (Decls::new(), known.to_vec()),
                || 1,
                Fixed::default(),
            )
            .unwrap();
            let ids = [1, 2].map(|i| CommandId([i; 16]));
            let pending = served.admission(true).pending;
            assert_eq!(pending.iter().map(|p| p.id).collect::<Vec<_>>(), ids);
            let listed = served.records(Some("scheduled"), None);
            assert_eq!(listed.iter().map(|r| r.id).collect::<Vec<_>>(), ids);
            assert!(ids.iter().all(|id| served.record(*id).is_some()));
            // Taken out and not recorded yet, they are not in the view: a
            // stream that starts then lists them still, before a later one.
            let entry = Entry {
                e_ns: now,
                floor_ns: now,
                body: Body::Commands(vec![(envelope(5, 1), at(1210 * S))]),
            };
            let log_id = LogId::new(CommittedLeaderId::new(1, 1), 6);
            let mut c = served.commands.get();
            c.apply(log_id, Some(&entry.encode().unwrap())).unwrap();
            assert_eq!(c.take(1200 * S, |_| false).len(), 2);
            drop(c);
            let pending = served.admission(true).pending;
            let ids = [1, 2, 5].map(|i| CommandId([i; 16]));
            assert_eq!(pending.iter().map(|p| p.id).collect::<Vec<_>>(), ids);
        }
    }

    // The Connection API's commands are no command of the function: a
    // client finds none listed, enabled or pending.
    #[test]
    fn the_command_api_keeps_connections_to_itself() {
        use mfdk_replica::state::State;
        use openraft::{CommittedLeaderId, LogId};
        let port = format!("{IS05}receiver.in");
        let known = [("cut".to_owned(), [1; 32]), (port.clone(), [1; 32])];
        let mut c = Commands::new(known.clone().into(), [0; 32], Decls::new());
        let mut connect = envelope(2, 1);
        connect.name = port;
        let bodies = [
            Body::EnableCommands(known.to_vec()),
            Body::Commands(vec![(envelope(1, 1), stamp()), (connect, stamp())]),
        ];
        for (index, body) in (1..).zip(bodies) {
            let entry = Entry {
                e_ns: 1,
                floor_ns: 1,
                body,
            };
            let at = LogId::new(CommittedLeaderId::new(1, 1), index);
            c.apply(at, Some(&entry.encode().unwrap())).unwrap();
        }
        let route = Alone {
            me: 1,
            own: mpsc::channel(1).0,
            applied: Arc::new(AtomicU64::new(0)),
        };
        let served = Served::new(
            route,
            Live::new(c),
            (&json!({"u32": {}}), &serde_json::Map::new()),
            (Decls::new(), known.to_vec()),
            || 1,
            Fixed::default(),
        )
        .unwrap();
        let records = served.records(None, None);
        let names: Vec<_> = records.iter().map(|r| &*r.name).collect();
        assert_eq!(names, ["cut"]);
        let admission = served.admission(true);
        assert_eq!(admission.enabled, [("cut".to_owned(), true)].into());
        let pending: Vec<_> = admission.pending.iter().map(|p| &*p.name).collect();
        assert_eq!(pending, ["cut"]);
    }

    // An activation that disables a sender turns its output off in the view
    // at its apply point, as a change a stream is sent, and a replica that
    // takes the snapshot names the same view.
    #[test]
    fn a_disabled_sender_is_off_in_the_view() {
        use mfdk_replica::state::State;
        use mfdk_replica::timeline::Reduced;
        use openraft::{CommittedLeaderId, LogId};
        let name = format!("{IS05}sender.out");
        let known = [(name.clone(), [1; 32])];
        let served = |c| {
            let route = Alone {
                me: 1,
                own: mpsc::channel(1).0,
                applied: Arc::new(AtomicU64::new(0)),
            };
            let fixed = Fixed {
                outputs: vec!["out".into(), "other".into()],
                ..Fixed::default()
            };
            let types = serde_json::Map::new();
            let state = json!({"u32": {}});
            let decls = (Decls::new(), known.to_vec());
            Served::new(route, Live::new(c), (&state, &types), decls, || 1, fixed).unwrap()
        };
        let new = || Commands::new(known.clone().into(), [0; 32], Decls::new());
        let donor = served(new());
        let enter = |index, body, through| {
            let entry = Entry {
                e_ns: S,
                floor_ns: S,
                body,
            };
            let at = LogId::new(CommittedLeaderId::new(1, 1), index);
            let mut c = donor.commands.get();
            c.apply(at, Some(&entry.encode().unwrap())).unwrap();
            // The reducer marks these commands so: the activation alone moves the view.
            c.advance(
                through,
                |_| false,
                |due| Reduced {
                    unchanged: (0..due.len()).collect(),
                    ..Reduced::default()
                },
            );
        };
        let activate = |id, enable: bool, apply_at| {
            let mut e = envelope(id, 1);
            e.name = name.clone();
            let flow = json!([{"mxl_flow_id": "f"}]);
            let params = json!({"master_enable": enable, "transport_params": flow});
            let activation = json!({"mode": "activate_immediate"});
            let args = json!({"params": params, "activation": activation});
            e.args = args.to_string().into_bytes();
            let stamp = Stamp {
                apply_at,
                ..stamp()
            };
            Body::Commands(vec![(e, stamp)])
        };
        let outputs = |out| json!({"out": {"enabled": out}, "other": {"enabled": true}});
        enter(1, Body::EnableCommands(known.to_vec()), 4 * S);
        let (before, view, _) = donor.view().unwrap();
        assert_eq!(view["io"]["outputs"], outputs(true));
        enter(2, activate(1, false, 5 * S), 6 * S);
        let (off, view, _) = donor.view().unwrap();
        assert_eq!((off.at, &view["io"]["outputs"]), (5 * S, &outputs(false)));
        let deltas = donor.since(&before).unwrap();
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].cursor, off);
        let mut joined = new();
        joined
            .install(&donor.commands.get().encode(), None)
            .unwrap();
        let (named, view, _) = served(joined).view().unwrap();
        assert_eq!((named, &view["io"]["outputs"]), (off, &outputs(false)));
        enter(3, activate(2, true, 7 * S), 8 * S);
        let (on, view, _) = donor.view().unwrap();
        assert_eq!((on.at, &view["io"]["outputs"]), (7 * S, &outputs(true)));
    }

    // A scheduled activation says how late its port was activated, on
    // every replica alike; parameters staged alone and an activation at
    // once asked for no instant.
    #[test]
    fn a_scheduled_activation_exports_how_late_it_applied() {
        use mfdk_replica::state::State;
        use openraft::{CommittedLeaderId, LogId};
        let name = format!("{IS05}receiver.in");
        let known = [(name.clone(), [1; 32])];
        let c = Commands::new(known.clone().into(), [0; 32], Decls::new());
        let disk = Arc::new(AtomicU64::new(1));
        let route = Alone {
            me: 1,
            own: mpsc::channel(1).0,
            applied: disk.clone(),
        };
        let mut served = Served::new(
            route,
            Live::new(c),
            (&json!({"u32": {}}), &serde_json::Map::new()),
            (Decls::new(), known.to_vec()),
            || 1,
            Fixed::default(),
        )
        .unwrap();
        let r = Registry::new();
        served.activated = activated(&r, &known);
        let mut index = 0;
        let mut enter = |body| {
            index += 1;
            let entry = Entry {
                e_ns: S,
                floor_ns: S,
                body,
            };
            let at = LogId::new(CommittedLeaderId::new(1, 1), index);
            let mut c = served.commands.get();
            c.apply(at, Some(&entry.encode().unwrap())).unwrap();
            c.advance(u64::MAX, |_| false, |_| vec![]);
            drop(c);
            served.take();
            r.render()
        };
        let late = "\nmfdk_nmos_activation_late_seconds{port=\"receiver.in\"} ";
        let page = enter(Body::EnableCommands(known.to_vec()));
        assert!(page.contains(&format!("{late}NaN\n")), "{page}");
        let mut activate = |id, requested, late_by| {
            let mut e = envelope(id, 1);
            e.name = name.clone();
            e.requested = requested;
            let stamp = Stamp {
                apply_at: (4 + u64::from(id)) * S,
                late_by,
                ..stamp()
            };
            enter(Body::Commands(vec![(e, stamp)]))
        };
        let page = activate(1, When::Absolute(4 * S), S / 2);
        assert!(
            page.contains(&format!("{late}NaN\n")),
            "not on disk: {page}"
        );
        disk.store(u64::MAX, Ordering::Relaxed);
        served.take();
        let page = r.render();
        assert!(page.contains(&format!("{late}0.5\n")), "{page}");
        let page = activate(2, When::Immediate, 0);
        assert!(page.contains(&format!("{late}0.5\n")), "{page}");
        let page = activate(3, When::Absolute(7 * S), 0);
        assert!(page.contains(&format!("{late}0\n")), "{page}");
    }

    // A turn that does not lead answers what arrived and what is parked
    // not leading, and its old leader stamps nothing it queued.
    #[test]
    fn a_gated_turn_answers_every_command_not_leading() {
        if let Some(log) =
            logged("replica::api::tests::a_gated_turn_answers_every_command_not_leading")
        {
            let msg = "2 commands answered not leading: not_leader";
            let answered = json!({"msg": msg, "cause": "not_leader", "commands": 2});
            assert_eq!(log.of("replica.not_leading"), [answered]);
            return;
        }
        let (intake, mut leader) = (intake(), leader());
        let mut parked = arrive(&intake, 1, S);
        intake.queue(Some(&mut leader));
        let mut arrived = arrive(&intake, 2, S);
        intake.gate(Some(&mut leader), "not_leader");
        assert!(!leader.queued());
        for rx in [&mut parked, &mut arrived] {
            assert_eq!(rx.try_recv().unwrap(), Err(Forward::NotLeading));
        }
    }

    // The leader drops a command its receiving replica is about to answer
    // `not_applied`, a margin before 2 s from its receipt, so it never
    // commits after that answer; one received later waits for its stamp.
    #[test]
    fn a_command_received_too_long_ago_is_never_stamped() {
        let (intake, mut leader) = (intake(), leader());
        let now = 10 * S;
        // 2g and a forward's 50 ms short of the receiving replica's wait.
        let edge = now - (WAIT.as_nanos() as u64 - 2 * super::super::G_NS - 50_000_000);
        let mut stale = arrive(&intake, 1, edge - 1);
        let mut kept = arrive(&intake, 2, edge);
        intake.take(&mut leader, now);
        assert_eq!(stale.try_recv().unwrap(), Err(Forward::NotLeading));
        assert!(kept.try_recv().is_err(), "still parked");
        assert_eq!(leader.unqueue(u64::MAX), [CommandId([2; 16])]);
    }

    // A stamp is answered before any entry is written, so a write that
    // never returns holds back no answer.
    #[test]
    fn a_stamp_is_answered_before_its_entry_is_written() {
        let (intake, mut leader) = (intake(), leader());
        let mut rx = arrive(&intake, 1, S);
        intake.queue(Some(&mut leader));
        let entry = Entry {
            e_ns: 4 * S,
            floor_ns: 4 * S,
            body: Body::Commands(vec![(envelope(1, S), stamp())]),
        };
        let mut writes = 0;
        intake.hand_out(vec![entry.clone(), entry], |_| {
            assert_eq!(rx.try_recv().unwrap(), Ok(stamp()));
            writes += 1;
            false
        });
        assert_eq!(writes, 1, "a write refused ends the turn");
    }

    // A hand-off no leader answers ends in `not_applied` 2 s after receipt.
    #[tokio::test(start_paused = true)]
    async fn a_hand_off_never_answered_is_not_applied_after_2_s() {
        let start = Instant::now();
        let version = watch::channel(0).1;
        let never = std::future::pending();
        let got = admission(CommandId([1; 16]), never, || None, version, start + WAIT).await;
        assert_eq!(got.unwrap_err().code(), "not_applied");
        assert_eq!(start.elapsed(), WAIT);
    }

    // The stamp and the admission share one deadline from receipt: a stamp
    // after 1 s leaves 1 s for the admission, not 2 s more.
    #[tokio::test(start_paused = true)]
    async fn a_stamp_and_its_admission_share_one_deadline() {
        let start = Instant::now();
        let (tx, version) = watch::channel(0);
        let stamped = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok(stamp())
        };
        let tracked = || Some(Tracked::default());
        let id = CommandId([1; 16]);
        let got = admission(id, stamped, tracked, version, start + WAIT).await;
        assert_eq!(got.unwrap_err().code(), "not_applied");
        assert_eq!(start.elapsed(), WAIT);
        drop(tx);
    }

    // A restamp moves the deadline the answer waits for: the record is
    // answered as it stands 2 s after its new apply point.
    #[tokio::test(start_paused = true)]
    async fn a_restamp_moves_the_deadline_of_a_followed_command() {
        let start = Instant::now();
        let record = Mutex::new(CommandRecord {
            index: 3,
            name: "cut".into(),
            requested: When::Immediate,
            key: None,
            apply_at: 101 * S,
            late_by: 0,
            lead: 0,
            restamps: 0,
            fate: None,
        });
        let (tx, version) = watch::channel(0);
        let restamp = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            lock(&record).apply_at = 104 * S;
            tx.send_modify(|v| *v += 1);
        };
        let known = || Some(lock(&record).clone());
        let followed = follow(known, |r| r.fate.is_some(), version, (start, 100 * S));
        let ((r, done), ()) = tokio::join!(async { followed.await.unwrap() }, restamp);
        assert!(!done);
        assert_eq!(r.apply_at, 104 * S);
        assert_eq!(start.elapsed(), Duration::from_secs(4) + WAIT);
    }
}
