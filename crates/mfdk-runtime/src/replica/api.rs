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
    Requested, Stamp,
};
use mfdk_replica::leader::{Forward, Leader, Refused};
use mfdk_replica::net::{CommandCall, Endpoint, Network};
use mfdk_replica::timeline::Settled;
use mfdk_replica::{NodeId, Raft};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_rustls::rustls::crypto::ring;

use super::Live;

/// How long a request waits for the leader to stamp it, and then for its
/// commit, before it is answered `not_applied`.
pub const WAIT: Duration = Duration::from_secs(2);

/// The records a replica keeps.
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
        let mut calls = Vec::new();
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

/// What the backend knows of a command this replica received.
#[derive(Clone)]
struct Tracked {
    record: Record,
    admitted: bool,
    refused: Option<Problem>,
    duplicate: Option<CommandId>,
    done: bool,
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
    /// the last call into the records, every [`DRAIN`], forever.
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
        let mut changed = false;
        for (index, id, admitted) in outcomes {
            let Some(t) = tracked.0.get_mut(&id) else {
                continue;
            };
            changed = true;
            match admitted {
                Admitted::Yes => (t.admitted, t.record.revision) = (true, Some(index)),
                Admitted::Cancels(_) => t.admitted = true,
                // Also a target this replica did not receive, which a cancel
                // it sent watches.
                Admitted::Refused("cancelled") => {
                    t.record.status = Status::Cancelled;
                    t.record.reason = Some("cancelled".into());
                    t.done = true;
                }
                Admitted::Duplicate(of) => t.duplicate = Some(of),
                Admitted::Locked { by, at } => t.refused = Some(Problem::locked(by, at)),
                Admitted::Refused(code) if !t.admitted => t.refused = Some(Problem::new(code)),
                Admitted::Refused(code) => {
                    t.record.status = match code {
                        "expired" => Status::Expired,
                        "cancelled" => Status::Cancelled,
                        "command_late" | "superseded" | "activation_late" => Status::Voided,
                        c if c.ends_with("_fault") => Status::Voided,
                        _ => Status::Failed,
                    };
                    t.record.reason = Some(code.to_owned());
                    t.done = true;
                }
            }
        }
        for (id, settled) in settled {
            let Some(t) = tracked.0.get_mut(&id) else {
                continue;
            };
            changed = true;
            match settled {
                Settled::Applied => (t.record.status, t.done) = (Status::Applied, true),
                Settled::Unchanged => (t.record.status, t.done) = (Status::Unchanged, true),
                Settled::Restamped(at) => {
                    let moved = at.saturating_sub(t.record.apply_at.unwrap_or(at));
                    t.record.cancellable_until = t.record.cancellable_until.map(|c| c + moved);
                    t.record.apply_at = Some(at);
                    t.record.restamps += 1;
                }
            }
        }
        drop(tracked);
        if changed {
            self.version.send_modify(|v| *v += 1);
        }
    }

    fn track(&self, id: CommandId, name: &str, requested: Requested, idem: Option<String>) {
        let record = Record {
            id,
            name: name.to_owned(),
            status: Status::Scheduled,
            requested,
            apply_at: None,
            late_by: 0,
            restamps: 0,
            reason: None,
            idem,
            revision: None,
            cancellable_until: None,
        };
        let t = Tracked {
            record,
            admitted: false,
            refused: None,
            duplicate: None,
            done: false,
        };
        let mut tracked = lock(&self.tracked);
        tracked.0.insert(id, t);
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

    fn update(&self, id: CommandId, f: impl FnOnce(&mut Tracked)) {
        if let Some(t) = lock(&self.tracked).0.get_mut(&id) {
            f(t);
        }
    }

    /// The command `id` once `until` holds of it, within `wait`.
    async fn wait(
        &self,
        id: CommandId,
        until: impl Fn(&Tracked) -> bool,
        wait: Duration,
    ) -> Option<Tracked> {
        let mut version = self.version.subscribe();
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let t = lock(&self.tracked).0.get(&id).cloned()?;
            if until(&t) {
                return Some(t);
            }
            match tokio::time::timeout_at(deadline, version.changed()).await {
                Ok(Ok(())) => {}
                _ => return None,
            }
        }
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

    /// Takes `request` to the leader and follows it to its admission.
    async fn admit(&self, request: Request, gate: bool) -> Result<Tracked, Problem> {
        let mut id = [0; 16];
        #[allow(deprecated)]
        let provider = ring::default_provider();
        provider
            .secure_random
            .fill(&mut id)
            .map_err(|_| not_applied("no random id"))?;
        let id = CommandId(id);
        let requested = request.requested;
        let idem = request.key.clone();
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
        self.track(id, &envelope.name, requested, idem);
        let stamp = match tokio::time::timeout(WAIT, self.to_leader(envelope)).await {
            Ok(Ok(stamp)) => stamp,
            Ok(Err(Forward::Refused(r))) => {
                self.forget(id);
                return Err(refused(r));
            }
            _ => {
                self.forget(id);
                return Err(not_applied("no leader stamped it"));
            }
        };
        self.update(id, |t| {
            t.record.apply_at = Some(stamp.apply_at);
            t.record.late_by = stamp.late_by;
            t.record.cancellable_until = Some(stamp.apply_at.saturating_sub(stamp.lead));
        });
        let answered = |t: &Tracked| t.admitted || t.refused.is_some() || t.duplicate.is_some();
        let Some(t) = self.wait(id, answered, WAIT).await else {
            return Err(not_applied("not committed in time"));
        };
        if let Some(p) = t.refused.clone() {
            self.forget(id);
            return Err(p);
        }
        Ok(t)
    }

    /// Takes a cancel of `target` to the log and waits for it to take
    /// effect at its apply point: the target's record, cancelled, or
    /// `too_late` when the target applied first.
    async fn cancelled(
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
        let t = self.admit(request, false).await?;
        let cancel = t.duplicate.unwrap_or(t.record.id);
        let ahead = t.record.apply_at.unwrap_or(0).saturating_sub((self.tai)());
        let deadline = tokio::time::Instant::now() + Duration::from_nanos(ahead) + WAIT;
        let mut version = self.version.subscribe();
        let answer = loop {
            {
                let tracked = lock(&self.tracked);
                let of = |id| tracked.0.get(&id);
                if let Some(t) = of(target).filter(|t| t.record.status == Status::Cancelled) {
                    break Ok(t.record.clone());
                }
                if of(cancel).is_some_and(|c| c.done) {
                    let record = of(target).map(|t| t.record.json());
                    break Err(Problem::new("too_late").with("record", json!(record)));
                }
            }
            if tokio::time::timeout_at(deadline, version.changed())
                .await
                .is_err()
            {
                break Err(not_applied("the cancel did not take effect in time"));
            }
        };
        self.forget(t.record.id);
        answer
    }

    /// The record of `id`, or one naming only it.
    fn record_or(&self, id: CommandId, name: &str) -> Record {
        self.record(id).unwrap_or(Record {
            id,
            name: name.to_owned(),
            status: Status::Scheduled,
            requested: Requested::Immediate,
            apply_at: None,
            late_by: 0,
            restamps: 0,
            reason: None,
            idem: None,
            revision: None,
            cancellable_until: None,
        })
    }
}

impl Backend for Served {
    async fn submit(&self, request: Request, respond_async: bool) -> Result<Record, Problem> {
        let name = request.name.clone();
        let immediate = request.requested == Requested::Immediate;
        let t = self.admit(request, true).await?;
        let id = t.record.id;
        if let Some(of) = t.duplicate {
            self.forget(id);
            return Ok(self.record_or(of, &name));
        }
        if respond_async || !immediate {
            return Ok(t.record);
        }
        let apply_at = t.record.apply_at.unwrap_or(0);
        let ahead = Duration::from_nanos(apply_at.saturating_sub((self.tai)()));
        let done = self.wait(id, |t| t.done, ahead + WAIT).await;
        Ok(done.map_or(t.record, |t| t.record))
    }

    async fn cancel(
        &self,
        target: CommandId,
        principal: Principal,
        key: Option<String>,
    ) -> Result<Record, Problem> {
        // A target this replica did not receive is watched for the outcome
        // `cancelled`; records leave it out.
        let watched = !lock(&self.tracked).0.contains_key(&target);
        if watched {
            self.track(target, "", Requested::Immediate, None);
        }
        let answer = self.cancelled(target, principal, key).await;
        if watched {
            self.forget(target);
        }
        answer
    }

    fn record(&self, id: CommandId) -> Option<Record> {
        let tracked = lock(&self.tracked);
        let t = tracked.0.get(&id)?;
        (t.admitted && t.record.name != CANCEL).then(|| t.record.clone())
    }

    fn records(&self, status: Option<&str>, key: Option<&str>) -> Vec<Record> {
        let tracked = lock(&self.tracked);
        let sets = |name: &str, key: &str| {
            let keys = self.decls.get(name).map_or(&[][..], |d| &d.keys[..]);
            keys.iter().any(|k| covers(k, key) || covers(key, k))
        };
        tracked
            .1
            .iter()
            .filter_map(|id| tracked.0.get(id))
            .filter(|t| t.admitted && t.record.name != CANCEL)
            .filter(|t| status.is_none_or(|s| t.record.status.name() == s))
            .filter(|t| key.is_none_or(|k| sets(&t.record.name, k)))
            .map(|t| t.record.clone())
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
        let (through, state) = {
            let c = self.commands.get();
            let (through, bytes) = c.product();
            (
                through,
                (!bytes.is_empty()).then(|| codec::decode(&self.state, bytes)),
            )
        };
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
