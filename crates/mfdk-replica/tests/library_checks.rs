//! The openraft behaviours the log relies on, checked against the pinned
//! version. Voters run in one process on a paused clock and talk through a
//! router that can cut links and refuse snapshots.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mfdk_replica::quorum::{CheckQuorum, check};
use mfdk_replica::report::Ballot;
use mfdk_replica::state::{State, StateMachine};
use mfdk_replica::store::{DEFAULT_MAX_STATE, Floor, Identity, Store, store_bound};
use mfdk_replica::{Member, NodeId, Raft, TypeConfig, config};
use openraft::error::{
    InitializeError, InstallSnapshotError, NetworkError, RPCError, RaftError, RemoteError,
    Unreachable,
};
use openraft::network::{RPCOption, RaftNetwork, RaftNetworkFactory};
use openraft::raft::{
    AppendEntriesRequest, AppendEntriesResponse, InstallSnapshotRequest, InstallSnapshotResponse,
    VoteRequest, VoteResponse,
};
use openraft::storage::{RaftStateMachine, Snapshot};
use openraft::{
    Entry, LogId, OptionalSend, ServerState, SnapshotMeta, SnapshotPolicy, StorageError,
    StoredMembership,
};
use tempfile::TempDir;

use common::Log;

const WAIT: Option<Duration> = Some(Duration::from_secs(30));

#[derive(Clone, Default)]
struct Router {
    nodes: Arc<Mutex<BTreeMap<NodeId, Raft>>>,
    cut: Arc<Mutex<BTreeSet<(NodeId, NodeId)>>>,
    /// Voters whose calls arrive but whose answers are lost.
    deaf: Arc<Mutex<BTreeSet<NodeId>>>,
    no_snapshots: Arc<Mutex<bool>>,
}

impl Router {
    fn target(&self, from: NodeId, to: NodeId) -> Result<Raft, Unreachable> {
        let cut = self.cut.lock().unwrap().contains(&(from, to));
        match self.nodes.lock().unwrap().get(&to) {
            Some(raft) if !cut => Ok(raft.clone()),
            _ => Err(Unreachable::new(&std::io::Error::other("cut"))),
        }
    }

    fn heard<T>(&self, from: NodeId, answer: T) -> Result<T, NetworkError> {
        if self.deaf.lock().unwrap().contains(&from) {
            let lost = std::io::Error::other("answer lost");
            return Err(NetworkError::new(&lost));
        }
        Ok(answer)
    }

    fn isolate(&self, node: NodeId, from: &[NodeId]) {
        let mut cut = self.cut.lock().unwrap();
        for &other in from {
            cut.insert((node, other));
            cut.insert((other, node));
        }
    }
}

struct Client {
    from: NodeId,
    to: NodeId,
    router: Router,
}

struct Net(NodeId, Router);

impl RaftNetworkFactory<TypeConfig> for Net {
    type Network = Client;

    async fn new_client(&mut self, to: NodeId, _: &Member) -> Client {
        Client {
            from: self.0,
            to,
            router: self.1.clone(),
        }
    }
}

type Rpc<T, E = openraft::error::Infallible> =
    Result<T, RPCError<NodeId, Member, RaftError<NodeId, E>>>;

impl RaftNetwork<TypeConfig> for Client {
    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<TypeConfig>,
        _: RPCOption,
    ) -> Rpc<AppendEntriesResponse<NodeId>> {
        let raft = self
            .router
            .target(self.from, self.to)
            .map_err(RPCError::Unreachable)?;
        let answer = raft
            .append_entries(rpc)
            .await
            .map_err(|e| RPCError::RemoteError(RemoteError::new(self.to, e)))?;
        self.router
            .heard(self.from, answer)
            .map_err(RPCError::Network)
    }

    async fn vote(&mut self, rpc: VoteRequest<NodeId>, _: RPCOption) -> Rpc<VoteResponse<NodeId>> {
        let raft = self
            .router
            .target(self.from, self.to)
            .map_err(RPCError::Unreachable)?;
        let answer = raft
            .vote(rpc)
            .await
            .map_err(|e| RPCError::RemoteError(RemoteError::new(self.to, e)))?;
        self.router
            .heard(self.from, answer)
            .map_err(RPCError::Network)
    }

    async fn install_snapshot(
        &mut self,
        rpc: InstallSnapshotRequest<TypeConfig>,
        _: RPCOption,
    ) -> Rpc<InstallSnapshotResponse<NodeId>, InstallSnapshotError> {
        if *self.router.no_snapshots.lock().unwrap() {
            return Err(RPCError::Unreachable(Unreachable::new(
                &std::io::Error::other("declined"),
            )));
        }
        let raft = self
            .router
            .target(self.from, self.to)
            .map_err(RPCError::Unreachable)?;
        raft.install_snapshot(rpc)
            .await
            .map_err(|e| RPCError::RemoteError(RemoteError::new(self.to, e)))
    }
}

struct Voter {
    raft: Raft,
    log: Log,
    _dir: TempDir,
}

fn store(dir: &Path) -> Store {
    Store::open(dir, store_bound(DEFAULT_MAX_STATE)).unwrap()
}

async fn start(router: &Router, id: NodeId, log: Log) -> Voter {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let state = StateMachine::new(store.clone(), log.clone()).unwrap();
    let raft = start_raft(router, id, store, state).await;
    Voter {
        raft,
        log,
        _dir: dir,
    }
}

async fn start_raft<S: RaftStateMachine<TypeConfig>>(
    router: &Router,
    id: NodeId,
    store: Store,
    state: S,
) -> Raft {
    let raft = Raft::new(
        id,
        Arc::new(config()),
        Net(id, router.clone()),
        store,
        state,
    )
    .await
    .unwrap();
    router.nodes.lock().unwrap().insert(id, raft.clone());
    raft
}

/// Voters 1, 2 and 3, with 1 leading and one entry applied everywhere.
async fn three(router: &Router) -> Vec<Voter> {
    let mut voters = Vec::new();
    for id in 1..=3 {
        voters.push(start(router, id, Log::default()).await);
    }
    voters[0]
        .raft
        .initialize(BTreeSet::from([1, 2, 3]))
        .await
        .unwrap();
    voters[0]
        .raft
        .wait(WAIT)
        .state(ServerState::Leader, "1 leads")
        .await
        .unwrap();
    let index = voters[0]
        .raft
        .client_write(b"a".to_vec())
        .await
        .unwrap()
        .log_id
        .index;
    for v in &voters {
        v.raft
            .wait(WAIT)
            .applied_index_at_least(Some(index), "applied")
            .await
            .unwrap();
    }
    voters
}

fn term(raft: &Raft) -> u64 {
    raft.metrics().borrow().current_term
}

fn leader(raft: &Raft) -> Option<NodeId> {
    raft.metrics().borrow().current_leader
}

async fn idle(d: Duration) {
    tokio::time::sleep(d).await;
}

#[tokio::test(start_paused = true)]
async fn a_leader_that_stops_heartbeats_hands_over() {
    let router = Router::default();
    let v = three(&router).await;
    let t = term(&v[0].raft);

    idle(Duration::from_secs(10)).await;
    assert_eq!(
        (leader(&v[1].raft), term(&v[1].raft)),
        (Some(1), t),
        "heartbeats keep the leader"
    );

    v[0].raft.runtime_config().heartbeat(false);
    let m = v[1]
        .raft
        .wait(WAIT)
        .metrics(
            |m| m.current_leader.is_some_and(|l| l != 1),
            "another leads",
        )
        .await
        .unwrap();
    assert!(m.current_term > t);
}

#[tokio::test(start_paused = true)]
async fn a_voter_with_election_off_never_campaigns() {
    let router = Router::default();
    let v = three(&router).await;
    let t = term(&v[0].raft);
    v[1].raft.runtime_config().elect(false);
    v[2].raft.runtime_config().elect(false);
    v[0].raft.runtime_config().heartbeat(false);

    idle(Duration::from_secs(10)).await;
    assert!(v.iter().all(|v| term(&v.raft) == t), "nobody campaigned");

    v[2].raft.runtime_config().elect(true);
    v[2].raft
        .wait(WAIT)
        .state(ServerState::Leader, "3 leads")
        .await
        .unwrap();
    assert_eq!(leader(&v[1].raft), Some(3));
}

// The control arm uses a policy that builds on its own: the same writes
// then leave a snapshot.
#[tokio::test(start_paused = true)]
async fn a_snapshot_is_built_only_when_asked_for() {
    let policies = [
        (SnapshotPolicy::LogsSinceLast(50), true),
        (config().snapshot_policy, false),
    ];
    for (policy, on_its_own) in policies {
        let router = Router::default();
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let cfg = openraft::Config {
            snapshot_policy: policy.clone(),
            ..config()
        };
        let state = StateMachine::new(s.clone(), Log::default()).unwrap();
        let raft = Raft::new(1, Arc::new(cfg), Net(1, router.clone()), s, state)
            .await
            .unwrap();
        raft.initialize(BTreeSet::from([1])).await.unwrap();
        raft.wait(WAIT)
            .state(ServerState::Leader, "leads")
            .await
            .unwrap();
        for i in 0..200u32 {
            raft.client_write(i.to_le_bytes().to_vec()).await.unwrap();
        }
        idle(Duration::from_secs(10)).await;
        assert_eq!(
            raft.metrics().borrow().snapshot.is_some(),
            on_its_own,
            "{policy:?}"
        );

        raft.trigger().snapshot().await.unwrap();
        raft.wait(WAIT)
            .metrics(|m| m.snapshot.is_some_and(|s| s.index > 200), "asked for")
            .await
            .unwrap();
    }
}

/// A [`Log`] whose voter puts its snapshots off while the flag says so.
struct Unsound(Log, Arc<AtomicBool>);

impl State for Unsound {
    fn apply(&mut self, id: LogId<NodeId>, body: Option<&[u8]>) -> Result<(), mfdk_replica::Error> {
        self.0.apply(id, body)
    }
    fn encode(&self) -> Vec<u8> {
        self.0.encode()
    }
    fn decode(&mut self, bytes: &[u8]) -> Result<(), mfdk_replica::Error> {
        self.0.decode(bytes)
    }
    fn sound(&self) -> bool {
        !self.1.load(Ordering::Relaxed)
    }
}

// openraft takes the held snapshot's meta, or an empty one, for no newer
// snapshot: it goes on, purges nothing, and builds again when asked again.
#[tokio::test(start_paused = true)]
async fn a_snapshot_put_off_purges_nothing_and_can_be_asked_for_again() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    let unsound = Arc::new(AtomicBool::new(true));
    let state = Unsound(Log::default(), unsound.clone());
    let state = StateMachine::new(s.clone(), state).unwrap();
    let net = Net(1, Router::default());
    let raft = Raft::new(1, Arc::new(config()), net, s.clone(), state)
        .await
        .unwrap();
    raft.initialize(BTreeSet::from([1])).await.unwrap();
    raft.wait(WAIT)
        .state(ServerState::Leader, "leads")
        .await
        .unwrap();
    let mut held = None;
    for put_off in [true, false, true, false] {
        unsound.store(put_off, Ordering::Relaxed);
        let mut last = 0;
        for i in 0..50u32 {
            let written = raft.client_write(i.to_le_bytes().to_vec()).await;
            last = written.unwrap().log_id.index;
        }
        let purged = s.purged();
        raft.trigger().snapshot().await.unwrap();
        idle(Duration::from_secs(10)).await;
        if put_off {
            assert_eq!(s.purged(), purged);
        } else {
            held = Some(last);
            assert!(s.purged() > purged);
        }
        assert_eq!(s.snapshot_index(), held, "put off: {put_off}");
        assert_eq!(raft.metrics().borrow().snapshot.map(|l| l.index), held);
    }
}

/// Makes `raft` a set of one with entries a, b, c in a snapshot and its log
/// purged up to it, so a new member can only catch up from the snapshot.
async fn compact(raft: &Raft) {
    let id = raft.metrics().borrow().id;
    raft.initialize(BTreeSet::from([id])).await.unwrap();
    raft.wait(WAIT)
        .state(ServerState::Leader, "leads")
        .await
        .unwrap();
    let mut last = 0;
    for body in [b"a", b"b", b"c"] {
        last = raft.client_write(body.to_vec()).await.unwrap().log_id.index;
    }
    raft.trigger().snapshot().await.unwrap();
    raft.wait(WAIT)
        .metrics(|m| m.snapshot.is_some_and(|s| s.index == last), "snapshot")
        .await
        .unwrap();
    raft.trigger().purge_log(last).await.unwrap();
    raft.wait(WAIT)
        .metrics(|m| m.purged.is_some_and(|p| p.index == last), "purged")
        .await
        .unwrap();
}

fn node(id: NodeId) -> Member {
    Member {
        addr: id.to_string(),
        ..Default::default()
    }
}

#[tokio::test(start_paused = true)]
async fn a_snapshot_the_network_declines_leaves_the_leader_running() {
    let router = Router::default();
    let voter = start(&router, 1, Log::default()).await;
    let one = &voter.raft;
    compact(one).await;
    let two = start(&router, 2, Log::default()).await;
    *router.no_snapshots.lock().unwrap() = true;

    one.add_learner(2, node(2), false).await.unwrap();
    idle(Duration::from_secs(10)).await;
    assert!(two.log.bodies().is_empty());
    assert_eq!(one.metrics().borrow().state, ServerState::Leader);
    one.client_write(b"d".to_vec()).await.unwrap();

    *router.no_snapshots.lock().unwrap() = false;
    let index = one.metrics().borrow().last_applied.unwrap().index;
    two.raft
        .wait(WAIT)
        .applied_index_at_least(Some(index), "caught up")
        .await
        .unwrap();
    assert_eq!(two.log.bodies(), [&b"a"[..], b"b", b"c", b"d"]);
}

/// The voter's state machine, except that it never has a snapshot to send,
/// and hangs as it installs one if told to.
struct NoSnapshot(StateMachine<Log>, bool);

impl RaftStateMachine<TypeConfig> for NoSnapshot {
    type SnapshotBuilder = <StateMachine<Log> as RaftStateMachine<TypeConfig>>::SnapshotBuilder;

    async fn applied_state(
        &mut self,
    ) -> Result<(Option<LogId<NodeId>>, StoredMembership<NodeId, Member>), StorageError<NodeId>>
    {
        self.0.applied_state().await
    }

    async fn apply<I>(&mut self, entries: I) -> Result<Vec<()>, StorageError<NodeId>>
    where
        I: IntoIterator<Item = Entry<TypeConfig>> + OptionalSend,
        I::IntoIter: OptionalSend,
    {
        self.0.apply(entries).await
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.0.get_snapshot_builder().await
    }

    async fn begin_receiving_snapshot(
        &mut self,
    ) -> Result<Box<mfdk_replica::state::SnapshotBytes>, StorageError<NodeId>> {
        self.0.begin_receiving_snapshot().await
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMeta<NodeId, Member>,
        s: Box<mfdk_replica::state::SnapshotBytes>,
    ) -> Result<(), StorageError<NodeId>> {
        if self.1 {
            std::future::pending::<()>().await;
        }
        self.0.install_snapshot(meta, s).await
    }

    async fn get_current_snapshot(
        &mut self,
    ) -> Result<Option<Snapshot<TypeConfig>>, StorageError<NodeId>> {
        Ok(None)
    }
}

// So a voter that must not send a snapshot declines in its network, as the
// test above does, never by having none.
#[tokio::test(start_paused = true)]
async fn a_leader_without_a_snapshot_to_send_stops() {
    let router = Router::default();
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let state = NoSnapshot(
        StateMachine::new(store.clone(), Log::default()).unwrap(),
        false,
    );
    let one = start_raft(&router, 1, store, state).await;
    compact(&one).await;
    let _two = start(&router, 2, Log::default()).await;

    one.add_learner(2, node(2), false).await.unwrap();
    one.wait(WAIT)
        .metrics(|m| m.running_state.is_err(), "stopped")
        .await
        .unwrap();
}

// openraft 0.9.26 has no check-quorum: a leader cut off from every other
// voter keeps leading, commits nothing, and only its quorum-ack age shows it.
#[tokio::test(start_paused = true)]
async fn an_isolated_leader_does_not_step_down() {
    let router = Router::default();
    let v = three(&router).await;
    router.isolate(1, &[2, 3]);

    v[1].raft
        .wait(WAIT)
        .metrics(|m| m.current_leader.is_some_and(|l| l != 1), "others elect")
        .await
        .unwrap();
    idle(Duration::from_secs(10)).await;
    let m = v[0].raft.metrics().borrow().clone();
    assert_eq!(m.state, ServerState::Leader);
    assert!(m.millis_since_quorum_ack.unwrap() >= 10_000, "{m:?}");
    let write = tokio::time::timeout(
        Duration::from_secs(5),
        v[0].raft.client_write(b"x".to_vec()),
    )
    .await;
    assert!(write.is_err(), "nothing commits");
}

/// Runs every voter's quorum gate each period, as the contact thread does,
/// with no majority contact. Returns whether each gate lets its voter lead.
fn gates(v: &[Voter]) -> Arc<Mutex<Vec<bool>>> {
    let rafts: Vec<_> = v.iter().map(|v| v.raft.clone()).collect();
    let may_lead = Arc::new(Mutex::new(vec![false; rafts.len()]));
    let out = may_lead.clone();
    let start = tokio::time::Instant::now();
    tokio::spawn(async move {
        let timeout = config().election_timeout_min;
        let mut gates: Vec<_> = rafts.iter().map(|_| CheckQuorum::new(timeout)).collect();
        let mut period = tokio::time::interval(Duration::from_millis(2));
        loop {
            period.tick().await;
            let now_ms = start.elapsed().as_millis() as u64;
            for (i, (gate, raft)) in gates.iter_mut().zip(&rafts).enumerate() {
                check(gate, raft, false, now_ms);
                out.lock().unwrap()[i] = gate.may_lead();
            }
        }
    });
    may_lead
}

// The leader's heartbeats arrive but its answers are lost, so its
// followers keep it while no quorum acknowledges it. The quorum gate stops
// its heartbeats after the election timeout; the others then elect within
// the leader lease plus one election timeout. Leading a new term turns its
// heartbeats back on.
#[tokio::test(start_paused = true)]
async fn the_quorum_gate_hands_over_from_a_leader_no_quorum_answers() {
    let router = Router::default();
    let v = three(&router).await;
    let may_lead = gates(&v);
    idle(Duration::from_secs(10)).await;
    assert_eq!(
        leader(&v[1].raft),
        Some(1),
        "an answered leader keeps leading"
    );
    assert_eq!(*may_lead.lock().unwrap(), [true, false, false]);

    router.deaf.lock().unwrap().insert(1);
    let cut = tokio::time::Instant::now();
    let c = config();
    idle(Duration::from_millis(c.election_timeout_min + 100)).await;
    assert_eq!(leader(&v[1].raft), Some(1), "its heartbeats still arrive");
    assert!(
        !may_lead.lock().unwrap()[0],
        "it stamps and appends nothing"
    );
    v[1].raft
        .wait(WAIT)
        .metrics(|m| m.current_leader.is_some_and(|l| l != 1), "others elect")
        .await
        .unwrap();
    let bound = c.election_timeout_min + 2 * c.election_timeout_max + 100;
    assert!(
        cut.elapsed() <= Duration::from_millis(bound),
        "{:?}",
        cut.elapsed()
    );

    // The new leader is cut off the same way, and only 1 may campaign.
    let next = leader(&v[1].raft).unwrap();
    for other in &v[1..] {
        other.raft.runtime_config().elect(false);
    }
    *router.deaf.lock().unwrap() = BTreeSet::from([next]);
    v[1].raft
        .wait(WAIT)
        .metrics(|m| m.current_leader == Some(1), "1 leads again")
        .await
        .unwrap();
    router.deaf.lock().unwrap().clear();
    for other in &v[1..] {
        other.raft.runtime_config().elect(true);
    }
    idle(Duration::from_secs(10)).await;
    assert_eq!(leader(&v[1].raft), Some(1), "its heartbeats are back");
    assert!(may_lead.lock().unwrap()[0]);
}

fn vote_request(from: &Raft, candidate: NodeId) -> VoteRequest<NodeId> {
    let m = from.metrics().borrow().clone();
    VoteRequest::new(
        openraft::Vote::new(m.current_term + 1, candidate),
        m.last_applied,
    )
}

#[tokio::test(start_paused = true)]
async fn a_voter_that_hears_its_leader_refuses_votes() {
    let router = Router::default();
    let v = three(&router).await;
    let answer = v[1].raft.vote(vote_request(&v[2].raft, 3)).await.unwrap();
    assert!(!answer.vote_granted, "the leader's lease holds");

    v[1].raft.runtime_config().elect(false);
    v[2].raft.runtime_config().elect(false);
    v[0].raft.runtime_config().heartbeat(false);
    idle(Duration::from_secs(2)).await;
    let answer = v[1].raft.vote(vote_request(&v[2].raft, 3)).await.unwrap();
    assert!(answer.vote_granted, "the lease ran out");
}

// A partial partition at three voters: the link between the leader and one
// follower is cut, and the third voter hears both. The third voter heard
// its leader within the lease, so it refuses the cut follower's votes and
// keeps its term; the leader keeps leading and committing on the two. The
// cut follower campaigns and its term climbs. No pre-vote holds that term
// back, so when the link heals it unseats the leader, once.
#[tokio::test(start_paused = true)]
async fn a_partial_partition_keeps_the_leader_until_it_heals() {
    let router = Router::default();
    let v = three(&router).await;
    let t = term(&v[0].raft);
    router.isolate(1, &[2]);

    idle(Duration::from_secs(20)).await;
    let m = v[0].raft.metrics().borrow().clone();
    assert_eq!((m.state, m.current_term), (ServerState::Leader, t));
    assert_eq!((leader(&v[2].raft), term(&v[2].raft)), (Some(1), t));
    assert!(term(&v[1].raft) > t, "the cut follower campaigns");
    let index = v[0]
        .raft
        .client_write(b"cut".to_vec())
        .await
        .unwrap()
        .log_id
        .index;
    v[2].raft
        .wait(WAIT)
        .applied_index_at_least(Some(index), "committed on {1, 3}")
        .await
        .unwrap();

    router.cut.lock().unwrap().clear();
    v[0].raft
        .wait(WAIT)
        .metrics(|m| m.current_term > t, "unseated")
        .await
        .unwrap();
    idle(Duration::from_secs(5)).await;
    let settled = (leader(&v[0].raft), term(&v[0].raft));
    assert!(settled.0.is_some());
    for voter in &v {
        assert_eq!((leader(&voter.raft), term(&voter.raft)), settled);
    }
    idle(Duration::from_secs(10)).await;
    for voter in &v {
        assert_eq!((leader(&voter.raft), term(&voter.raft)), settled, "once");
    }
}

// openraft 0.9.26 has no pre-vote: a follower made to campaign raises the
// term, and the leader steps down even though every voter hears it.
#[tokio::test(start_paused = true)]
async fn a_forced_campaign_unseats_a_healthy_leader() {
    let router = Router::default();
    let v = three(&router).await;
    let t = term(&v[0].raft);

    v[1].raft.trigger().elect().await.unwrap();
    v[0].raft
        .wait(WAIT)
        .metrics(|m| m.current_term > t, "term raised")
        .await
        .unwrap();
    idle(Duration::from_secs(5)).await;
    let m = v[0].raft.metrics().borrow().clone();
    assert!(m.current_term > t);
    assert!(m.current_leader.is_some());
}

#[tokio::test(start_paused = true)]
async fn initialize_needs_an_empty_store() {
    let router = Router::default();
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    let raft = start_raft(
        &router,
        1,
        s.clone(),
        StateMachine::new(s, Log::default()).unwrap(),
    )
    .await;
    raft.initialize(BTreeSet::from([1])).await.unwrap();
    raft.wait(WAIT)
        .state(ServerState::Leader, "1 leads")
        .await
        .unwrap();
    let again = raft.initialize(BTreeSet::from([1])).await.unwrap_err();
    assert!(matches!(
        again,
        RaftError::APIError(InitializeError::NotAllowed(_))
    ));

    // The same store in a new instance, as after a container restart.
    raft.shutdown().await.unwrap();
    let s = store(dir.path());
    let raft = start_raft(
        &router,
        1,
        s.clone(),
        StateMachine::new(s, Log::default()).unwrap(),
    )
    .await;
    let restarted = raft.initialize(BTreeSet::from([1])).await.unwrap_err();
    assert!(matches!(
        restarted,
        RaftError::APIError(InitializeError::NotAllowed(_))
    ));

    // A store holding only a vote.
    let voted = start(&router, 2, Log::default()).await;
    voted
        .raft
        .vote(VoteRequest::new(openraft::Vote::new(1, 9), None))
        .await
        .unwrap();
    let err = voted
        .raft
        .initialize(BTreeSet::from([2]))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        RaftError::APIError(InitializeError::NotAllowed(_))
    ));
}

// A survivor re-forms the set: a fresh instance under a new id, holding the
// survivor's state, initialised alone, compacted to a snapshot; new members
// join as learners, install that snapshot and are promoted.
#[tokio::test(start_paused = true)]
async fn a_survivor_reforms_the_set_from_its_own_state() {
    let router = Router::default();
    let state = Log::default();
    state.get().bodies = vec![b"old-1".to_vec(), b"old-2".to_vec()];
    let voter = start(&router, 11, state.clone()).await;
    let survivor = &voter.raft;
    compact(survivor).await;
    let learners = [
        start(&router, 12, Log::default()).await,
        start(&router, 13, Log::default()).await,
    ];

    for id in [12, 13] {
        survivor.add_learner(id, node(id), true).await.unwrap();
    }
    let snapshot = survivor.metrics().borrow().snapshot;
    for l in &learners {
        l.raft
            .wait(WAIT)
            .metrics(|m| m.snapshot == snapshot, "snapshot installed")
            .await
            .unwrap();
        assert_eq!(l.log.get().decodes, 1, "installed from the snapshot");
        assert_eq!(l.log.bodies(), state.bodies());
    }

    survivor
        .change_membership(BTreeSet::from([11, 12, 13]), false)
        .await
        .unwrap();
    let index = survivor
        .client_write(b"new".to_vec())
        .await
        .unwrap()
        .log_id
        .index;
    for l in &learners {
        let m = l
            .raft
            .wait(WAIT)
            .applied_index_at_least(Some(index), "applied")
            .await
            .unwrap();
        let voters: BTreeSet<_> = m.membership_config.membership().voter_ids().collect();
        assert_eq!(voters, BTreeSet::from([11, 12, 13]));
        assert_eq!(l.log.bodies().last().unwrap(), b"new");
    }
}

const ME: Identity = Identity {
    incarnation: 1,
    seq: 1,
};

/// The voter's store starts over: no group, no vote, and another identity,
/// so it takes back no word it gave.
fn starts_over(s: &Store) {
    assert_eq!((s.purged(), s.group_epoch()), (None, None));
    assert_eq!(s.snapshot_index(), None);
    let record = s.record().unwrap();
    assert_eq!((record.vote, record.floor), (None, None));
    assert!(record.held && record.heard_group == 4);
    let next = Identity {
        incarnation: 2,
        seq: 2,
    };
    assert_eq!(s.identity(|| next).unwrap(), next);
}

// A voter that leaves its group is killed once its snapshot is gone and its
// log is not. The next open empties the rest.
#[tokio::test(start_paused = true)]
async fn a_store_killed_while_it_is_emptied_opens_empty() {
    let router = Router::default();
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    s.identity(|| ME).unwrap();
    s.take_epoch(4).unwrap();
    let state = StateMachine::new(s.clone(), Log::default()).unwrap();
    let raft = start_raft(&router, 1, s.clone(), state).await;
    compact(&raft).await;
    raft.client_write(vec![1]).await.unwrap();
    raft.shutdown().await.unwrap();
    assert!(s.purged().is_some());
    drop((raft, s));
    router.nodes.lock().unwrap().clear();
    std::fs::remove_file(dir.path().join("snapshot")).unwrap();

    let s = store(dir.path());
    starts_over(&s);
    let state = StateMachine::new(s.clone(), Log::default()).unwrap();
    let raft = start_raft(&router, 1, s, state).await;
    raft.initialize(BTreeSet::from([1])).await.unwrap();
    raft.wait(WAIT)
        .state(ServerState::Leader, "leads a new group")
        .await
        .unwrap();
    raft.shutdown().await.unwrap();
}

// openraft purges the log up to a snapshot it receives before the state
// machine installed it. A voter killed in between has no state for what its
// log lacks. It is still in its group, where it voted: emptied under its old
// identity it could vote again.
#[tokio::test(start_paused = true)]
async fn a_voter_killed_as_it_installs_a_snapshot_comes_back_as_another() {
    let router = Router::default();
    let one = start(&router, 1, Log::default()).await;
    compact(&one.raft).await;
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    s.identity(|| ME).unwrap();
    s.take_epoch(4).unwrap();
    let ballot = Ballot {
        epoch: 5,
        proposer: 3,
    };
    s.update(|r| {
        r.vote = Some(ballot);
        r.floor = Some(Floor {
            ballot,
            slot: "2".into(),
        });
    })
    .unwrap();
    let state = StateMachine::new(s.clone(), Log::default()).unwrap();
    let hangs = NoSnapshot(state, true);
    let _two = start_raft(&router, 2, s.clone(), hangs).await;
    one.raft.add_learner(2, node(2), false).await.unwrap();
    let purged = async {
        while s.purged().is_none() {
            idle(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), purged)
        .await
        .unwrap();
    assert_eq!(s.snapshot_index(), None);

    let killed = tempfile::tempdir().unwrap();
    for file in std::fs::read_dir(dir.path()).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), killed.path().join(file.file_name())).unwrap();
    }
    starts_over(&store(killed.path()));
}
