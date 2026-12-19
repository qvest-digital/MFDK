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
//! ```
//!
//! A record is kept by the replica that received its command, for the
//! last [`RECORDS`] commands it received.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use mfdk_api::activation::format_time;
use mfdk_api::{Backend, Problem, Record, Status};
use mfdk_describe::codec;
use mfdk_describe::vocab::{Type, from_vocabulary};
use mfdk_replica::admission::Admitted;
use mfdk_replica::contact::Contact;
use mfdk_replica::decide::covers;
use mfdk_replica::entry::{
    CANCEL, CommandDigest, CommandId, Decl, Decls, Envelope, Late, Principal, Receipt, Request,
    Requested, Stamp, When,
};
use mfdk_replica::leader::{Forward, Leader, Refused};
use mfdk_replica::net::{CommandCall, Endpoint, Network};
use mfdk_replica::timeline::{CommandRecord, Fate};
use mfdk_replica::{NodeId, Raft};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_rustls::rustls::crypto::ring;

use super::Live;

/// How long a request waits for the leader to stamp it, and then for its
/// commit, before it is answered `not_applied`.
pub const WAIT: Duration = Duration::from_secs(2);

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

/// The commands queued for the leader's next turn, from this replica's
/// API and forwarded by others, and the answers waiting for a stamp.
pub struct Intake {
    calls: Mutex<mpsc::Receiver<CommandCall>>,
    /// A call [`Intake::wait`] took off the channel.
    arrived: Mutex<Vec<CommandCall>>,
    own: mpsc::Sender<CommandCall>,
    parked: Mutex<BTreeMap<CommandId, oneshot::Sender<Result<Stamp, Forward>>>>,
    known: Vec<(String, CommandDigest)>,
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

/// The backend the API of this replica serves from.
pub struct Served {
    pub me: NodeId,
    pub raft: Raft,
    pub commands: Live,
    pub own: mpsc::Sender<CommandCall>,
    pub forward: Network,
    pub state: Type,
    pub decls: Decls,
    pub tai: fn() -> u64,
    tracked: Mutex<(BTreeMap<CommandId, Tracked>, VecDeque<CommandId>)>,
    version: watch::Sender<u64>,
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
    let (status, reason) = match r.fate {
        None => (Status::Scheduled, None),
        Some(Fate::Applied) => (Status::Applied, None),
        Some(Fate::Unchanged) => (Status::Unchanged, None),
        Some(Fate::Refused(code)) => (status_of(code), Some(code.to_owned())),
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

impl Served {
    /// The backend of the replica `me`, whose state is of the type the
    /// vocabulary form `state` names among `types`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        me: NodeId,
        raft: Raft,
        commands: Live,
        own: mpsc::Sender<CommandCall>,
        forward: Network,
        (state, types): (&Value, &serde_json::Map<String, Value>),
        decls: Decls,
        tai: fn() -> u64,
    ) -> Result<Served, String> {
        Ok(Served {
            me,
            raft,
            commands,
            own,
            forward,
            state: from_vocabulary(state, types)?,
            decls,
            tai,
            tracked: Mutex::default(),
            version: watch::channel(0).0,
        })
    }

    /// Takes what admission and the reducer made of the commands since
    /// the last call, every [`DRAIN`], forever.
    pub async fn drain(&self) {
        loop {
            tokio::time::sleep(DRAIN).await;
            self.take();
        }
    }

    fn take(&self) {
        let (outcomes, settled) = {
            let mut c = self.commands.get();
            (c.take_outcomes(), c.take_settled())
        };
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
        if !outcomes.is_empty() || !settled.is_empty() {
            self.version.send_modify(|v| *v += 1);
        }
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
        self.commands.get().record_of(id).cloned()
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

    /// Takes `request` to the leader and follows it to its admission,
    /// within [`WAIT`] of its receipt. Returns the id whose record answers
    /// it: its own, or, for a resend, the first copy's.
    async fn admit(&self, request: Request, gate: bool) -> Result<CommandId, Problem> {
        let deadline = tokio::time::Instant::now() + WAIT;
        let mut id = [0; 16];
        #[allow(deprecated)]
        let provider = ring::default_provider();
        provider
            .secure_random
            .fill(&mut id)
            .map_err(|_| not_applied("no random id"))?;
        let id = CommandId(id);
        let receipt = Receipt {
            replica: self.me,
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
        self.track(id);
        let answer = self.admitted(id, envelope, deadline).await;
        self.forget(id);
        answer
    }

    async fn admitted(
        &self,
        id: CommandId,
        envelope: Envelope,
        deadline: tokio::time::Instant,
    ) -> Result<CommandId, Problem> {
        match tokio::time::timeout_at(deadline, self.to_leader(envelope)).await {
            Ok(Ok(_)) => {}
            Ok(Err(Forward::Refused(r))) => return Err(refused(r)),
            _ => return Err(not_applied("no leader stamped it")),
        }
        let mut version = self.version.subscribe();
        loop {
            if let Some(t) = lock(&self.tracked).0.get(&id).cloned() {
                if let Some(p) = t.refused {
                    return Err(p);
                }
                if let Some(of) = t.duplicate {
                    return Ok(of);
                }
                if t.admitted {
                    return Ok(id);
                }
            }
            if !matches!(
                tokio::time::timeout_at(deadline, version.changed()).await,
                Ok(Ok(()))
            ) {
                return Err(not_applied("not committed in time"));
            }
        }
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
        let mut version = self.version.subscribe();
        loop {
            let r = self.known(id)?;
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

    /// The `too_late` problem of a cancel of `target`, with its record.
    fn too_late(&self, target: CommandId) -> Problem {
        let record = self.record(target).map(|r| r.json());
        Problem::new("too_late").with("record", json!(record))
    }
}

impl Backend for Served {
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
        let cancelled = |r: &CommandRecord| r.fate == Some(Fate::Refused("cancelled"));
        let took = |r: &CommandRecord| {
            r.fate.is_some() || self.known(target).is_some_and(|t| cancelled(&t))
        };
        match self.follow(cancel, took).await {
            None => Err(not_applied("the cancel's record is not kept here")),
            Some((_, false)) => Err(not_applied("the cancel did not take effect in time")),
            Some(_) => match self.known(target).filter(|t| cancelled(t)) {
                Some(t) => Ok(to_record(target, &t)),
                None => Err(self.too_late(target)),
            },
        }
    }

    fn record(&self, id: CommandId) -> Option<Record> {
        let r = self.known(id)?;
        (r.name != CANCEL).then(|| to_record(id, &r))
    }

    fn records(&self, status: Option<&str>, key: Option<&str>) -> Vec<Record> {
        let sets = |name: &str, key: &str| {
            let keys = self.decls.get(name).map_or(&[][..], |d| &d.keys[..]);
            keys.iter().any(|k| covers(k, key) || covers(key, k))
        };
        let c = self.commands.get();
        c.records()
            .filter(|(_, r)| r.name != CANCEL)
            .map(|(id, r)| to_record(id, r))
            .filter(|r| status.is_none_or(|s| r.status.name() == s))
            .filter(|r| key.is_none_or(|k| sets(&r.name, k)))
            .collect()
    }

    async fn state(&self, min_cursor: Option<u64>) -> Result<Value, Problem> {
        let applied = |raft: &Raft| {
            let m = raft.metrics().borrow().clone();
            m.last_applied.map_or(0, |l| l.index)
        };
        let mut metrics = self.raft.metrics();
        let reached = async {
            while applied(&self.raft) < min_cursor.unwrap_or(0) {
                if metrics.changed().await.is_err() {
                    break;
                }
            }
        };
        if tokio::time::timeout(WAIT, reached).await.is_err() {
            return Err(not_applied("the log is not applied up to min_cursor"));
        }
        let cursor = applied(&self.raft);
        // Copied under the lock the reducer takes each tick, decoded
        // outside it.
        let (through, bytes) = {
            let c = self.commands.get();
            let (through, bytes) = c.product();
            (through, bytes.to_vec())
        };
        let state = (!bytes.is_empty()).then(|| codec::decode(&self.state, &bytes));
        let state = state.transpose().map_err(|e| not_applied(&e.to_string()))?;
        Ok(json!({"cursor": cursor, "through": format_time(through), "state": state}))
    }

    fn time(&self) -> Value {
        let floor = self.commands.get().admission().floor();
        json!({"tai": format_time((self.tai)()), "floor": format_time(floor)})
    }

    fn replicas(&self) -> Value {
        let m = self.raft.metrics().borrow().clone();
        let membership = m.membership_config.membership();
        let voters: Vec<NodeId> = membership.voter_ids().collect();
        let learners: Vec<NodeId> = membership.learner_ids().collect();
        json!({
            "replica": self.me,
            "leader": m.current_leader,
            "term": m.current_term,
            "voters": voters,
            "learners": learners,
            "applied": m.last_applied.map(|l| l.index),
        })
    }
}
