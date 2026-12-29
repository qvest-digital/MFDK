//! Voters as they run: each with its store in a directory, its own listener
//! on loopback, and certificates from one instance CA.

mod common;
#[path = "../../mfdk-obs/tests/common/logged.rs"]
mod logged;
#[path = "common/port.rs"]
mod port;
#[path = "common/tls.rs"]
mod tls;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use mfdk_replica::contact::{Contact, Held, PERIOD, Tick, Timing};
use mfdk_replica::exchange::Exchange;
use mfdk_replica::join::{CORE_MAX, Core, CoreRefused, CoreRequest, Failed};
use mfdk_replica::net::{CoreCall, Endpoint, Epochs, Network, Refusal, serve};
use mfdk_replica::pki;
use mfdk_replica::report::{Role, UnitRecord};
use mfdk_replica::state::{State, StateMachine};
use mfdk_replica::store::{Identity, Store};
use mfdk_replica::wire::{Hello, MAX_FRAME, Seat, WIRE, Wire};
use mfdk_replica::withhold::{self, Computed, Decision};
use mfdk_replica::{Error, Member, NodeId, Raft, node_id};
use openraft::error::RPCError;
use openraft::network::{RPCOption, RaftNetwork, RaftNetworkFactory};
use openraft::raft::VoteRequest;
use openraft::{CommittedLeaderId, LogId, ServerState, Vote};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use common::{Log, Shared};
use logged::logged;
use tls::Ca;

const WAIT: Option<Duration> = Some(Duration::from_secs(30));

/// The default timing, with elections too slow to start by accident on a
/// busy runner: the tests decide who leads.
fn config() -> openraft::Config {
    openraft::Config {
        election_timeout_min: 3000,
        election_timeout_max: 6000,
        ..mfdk_replica::config()
    }
}

struct Voter<S = Log> {
    id: NodeId,
    addr: String,
    raft: Raft,
    store: Store,
    log: S,
    endpoint: Endpoint,
    refusals: mpsc::UnboundedReceiver<Refusal>,
    server: JoinHandle<std::io::Result<()>>,
    /// Its TLS, which its contact exchange takes too.
    tls: (TlsAcceptor, TlsConnector),
    /// What its contact reports say it is.
    role: Role,
}

fn digests(id: NodeId) -> Vec<(String, [u8; 32])> {
    vec![
        ("cut".to_string(), [1; 32]),
        (format!("command-{id}"), [id as u8; 32]),
    ]
}

/// How a voter starts: a new pod joining the set, or a voter already in it.
#[derive(Clone, Copy, PartialEq)]
enum Start {
    Joining,
    Member,
}

impl Voter {
    async fn start(
        ca: &Ca,
        id: NodeId,
        dir: &Path,
        wire: Wire,
        start: Start,
        listener: TcpListener,
    ) -> Voter {
        Voter::start_with(ca, id, dir, wire, start, listener, Log::default()).await
    }

    /// A voter as a pod starts: its node id derives from `seat`, and it
    /// presents a leaf naming its slot that it issues from `ca`, reissued
    /// after `every`.
    async fn seated(
        ca: &Ca,
        seat: Seat,
        every: Duration,
        dir: &Path,
        start: Start,
        listener: TcpListener,
    ) -> Voter {
        let tls = ca.peer(&seat.cluster, &seat.slot, every);
        let hello = Hello {
            slot: seat.slot.clone(),
            incarnation_seq: 0,
            node: node_id(&seat.cluster, &seat.slot, seat.incarnation),
            wire: WIRE,
            digests: vec![],
            seat: Some(seat),
        };
        Voter::open(tls, hello, dir, start, listener, Log::default(), config()).await
    }
}

impl<S: State + Clone> Voter<S> {
    async fn start_with(
        ca: &Ca,
        id: NodeId,
        dir: &Path,
        wire: Wire,
        start: Start,
        listener: TcpListener,
        log: S,
    ) -> Voter<S> {
        Voter::start_timed(ca, id, dir, wire, start, listener, log, config()).await
    }

    /// [`Voter::start_with`] at the timing `config` gives.
    #[allow(clippy::too_many_arguments)]
    async fn start_timed(
        ca: &Ca,
        id: NodeId,
        dir: &Path,
        wire: Wire,
        start: Start,
        listener: TcpListener,
        log: S,
        config: openraft::Config,
    ) -> Voter<S> {
        let hello = Hello {
            slot: id.to_string(),
            incarnation_seq: 0,
            node: id,
            wire,
            digests: digests(id),
            seat: None,
        };
        Voter::open(ca.tls(), hello, dir, start, listener, log, config).await
    }

    /// A voter of `seat`, its node id derived from it, with its own leaf,
    /// at the timing `config` gives.
    #[allow(clippy::too_many_arguments)]
    async fn seated_with(
        ca: &Ca,
        seat: Seat,
        wire: Wire,
        dir: &Path,
        start: Start,
        listener: TcpListener,
        log: S,
        config: openraft::Config,
    ) -> Voter<S> {
        let id = node_id(&seat.cluster, &seat.slot, seat.incarnation);
        let tls = ca.peer(&seat.cluster, &seat.slot, pki::REISSUE_EVERY);
        let hello = Hello {
            slot: seat.slot.clone(),
            incarnation_seq: 0,
            node: id,
            wire,
            digests: digests(id),
            seat: Some(seat),
        };
        Voter::open(tls, hello, dir, start, listener, log, config).await
    }

    async fn open(
        (acceptor, connector): (TlsAcceptor, TlsConnector),
        hello: Hello,
        dir: &Path,
        start: Start,
        listener: TcpListener,
        log: S,
        config: openraft::Config,
    ) -> Voter<S> {
        let id = hello.node;
        let addr = listener.local_addr().unwrap().to_string();
        let store = common::reopened(dir);
        let incarnation = hello.seat.as_ref().map_or(id, |s| s.incarnation);
        let identity = || Identity {
            incarnation,
            seq: id,
        };
        store.identity(identity).unwrap();
        let state = StateMachine::new(store.clone(), log.clone()).unwrap();
        let (endpoint, refusals) = Endpoint::new(hello, start == Start::Joining);
        let endpoint = endpoint.with_epochs(Epochs::of(&store));
        let tls = (acceptor.clone(), connector.clone());
        let network = Network::new(connector, endpoint.clone());
        let raft = Raft::new(id, Arc::new(config), network, store.clone(), state)
            .await
            .unwrap();
        let server = tokio::spawn(serve(listener, acceptor, raft.clone(), endpoint.clone()));
        Voter {
            id,
            addr,
            raft,
            store,
            log,
            endpoint,
            refusals,
            server,
            tls,
            role: Role::Engine,
        }
    }

    fn node(&self) -> Member {
        Member {
            addr: self.addr.clone(),
            ..Default::default()
        }
    }

    async fn stop(self) {
        self.server.abort();
        let _ = self.server.await;
        self.raft.shutdown().await.unwrap();
    }
}

/// A listener on a reserved address, which a voter restarted on it binds
/// again once the listener closed.
async fn listener() -> TcpListener {
    TcpListener::bind(port::free()).await.unwrap()
}

/// Voters 1, 2 and 3: 1 starts the set alone and promotes the others from
/// learners, as the bootstrap slot does.
async fn three(ca: &Ca, dirs: &[TempDir; 3]) -> Vec<Voter> {
    voters_with(ca, dirs, Log::default).await
}

/// [`three`], each at the timing `config` gives.
async fn three_at(
    ca: &Ca,
    dirs: &[TempDir; 3],
    config: impl Fn(NodeId) -> openraft::Config,
) -> Vec<Voter> {
    let mut v = Vec::new();
    for (id, dir) in (1..).zip(dirs) {
        let start = match id {
            1 => Start::Member,
            _ => Start::Joining,
        };
        let (dir, l) = (dir.path(), listener().await);
        v.push(Voter::start_timed(ca, id, dir, WIRE, start, l, Log::default(), config(id)).await);
    }
    form(&v).await;
    v
}

/// [`three`] with a voter per directory, over the state `state` makes for
/// each.
async fn voters_with<S: State + Clone>(
    ca: &Ca,
    dirs: &[TempDir],
    state: impl Fn() -> S,
) -> Vec<Voter<S>> {
    let v = started(ca, dirs, state).await;
    form(&v).await;
    v
}

/// The voters of [`voters_with`], not yet a set.
async fn started<S: State + Clone>(
    ca: &Ca,
    dirs: &[TempDir],
    state: impl Fn() -> S,
) -> Vec<Voter<S>> {
    let mut v = Vec::new();
    for (id, dir) in (1..).zip(dirs) {
        let start = if id == 1 {
            Start::Member
        } else {
            Start::Joining
        };
        let listener = listener().await;
        v.push(Voter::start_with(ca, id, dir.path(), WIRE, start, listener, state()).await);
    }
    v
}

/// Makes the set of `v` as [`three`] does, at each voter's `addr`.
async fn form<S: State + Clone>(v: &[Voter<S>]) {
    v[0].raft
        .initialize(std::collections::BTreeMap::from([(v[0].id, v[0].node())]))
        .await
        .unwrap();
    v[0].raft
        .wait(WAIT)
        .state(ServerState::Leader, "the first leads")
        .await
        .unwrap();
    for i in 1..v.len() {
        v[0].raft
            .add_learner(v[i].id, v[i].node(), true)
            .await
            .unwrap();
    }
    let ids: BTreeSet<_> = v.iter().map(|x| x.id).collect();
    v[0].raft.change_membership(ids, false).await.unwrap();
}

async fn write<S>(leader: &Raft, voters: &[&Voter<S>], body: &[u8]) {
    let index = leader
        .client_write(body.to_vec())
        .await
        .unwrap()
        .log_id
        .index;
    for v in voters {
        v.raft
            .wait(WAIT)
            .applied_index_at_least(Some(index), "applied")
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_voters_replicate_over_mutual_tls() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let v = three(&ca, &dirs).await;
    write(&v[0].raft, &v.iter().collect::<Vec<_>>(), b"a").await;
    for voter in &v {
        assert_eq!(voter.log.bodies(), [b"a"]);
        let voters: BTreeSet<_> = voter
            .raft
            .metrics()
            .borrow()
            .membership_config
            .membership()
            .voter_ids()
            .collect();
        assert_eq!(voters, BTreeSet::from([1, 2, 3]));
    }
    // Each side learned the other's Hello, digests included.
    assert_eq!(
        v[1].endpoint.peer(1).unwrap().digests[1],
        ("command-1".to_string(), [1; 32])
    );
    assert_eq!(
        v[0].endpoint.peer(2).unwrap().digests[1],
        ("command-2".to_string(), [2; 32])
    );
}

// Every call carries its sender's group epoch. A fresh voter takes the
// epoch of the first call it admits, in its store before the call is
// decoded, so the leader that adds it gives it its epoch; a voter of
// another epoch refuses the leader's calls before decoding them, notes
// the epoch, and takes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_voter_takes_the_leaders_epoch_and_another_epoch_is_refused() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let v = started(&ca, &dirs, Log::default).await;
    for (voter, epoch) in [(&v[0], 5), (&v[2], 9)] {
        voter.store.take_epoch(epoch).unwrap();
        voter.endpoint.epochs().set(Some(epoch), 0, 0);
    }
    v[0].raft
        .initialize(BTreeMap::from([(1, v[0].node())]))
        .await
        .unwrap();
    within(
        "1 leads",
        v[0].raft.wait(None).state(ServerState::Leader, ""),
    )
    .await
    .unwrap();
    within("2 is added", v[0].raft.add_learner(2, v[1].node(), true))
        .await
        .unwrap();
    within("2 has the log", v[1].raft.wait(None).log_index(Some(2), ""))
        .await
        .unwrap();
    assert_eq!(v[1].store.group_epoch(), Some(5));
    assert_eq!(v[1].endpoint.epochs().group(), Some(5));
    v[0].raft.add_learner(3, v[2].node(), false).await.unwrap();
    within("3 refuses 1", async {
        while v[2].endpoint.epochs().take_refused().get(&1) != Some(&5) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(v[2].store.is_empty());
    assert_eq!(v[2].store.group_epoch(), Some(9));
    for voter in v {
        voter.stop().await;
    }
}

// A command is no evidence of membership: a fresh voter answers one
// `not leading` and takes no group epoch from it, though the epoch it
// carries is at the voter's bar.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_voter_takes_no_epoch_from_a_command() {
    use mfdk_replica::entry::*;
    use mfdk_replica::leader::Forward;
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let v = started(&ca, &dirs, Log::default).await;
    v[0].store.take_epoch(5).unwrap();
    v[0].endpoint.epochs().set(Some(5), 0, 0);
    let network = Network::new(ca.tls().1, v[0].endpoint.clone());
    within("2 says hello", network.hello("2", &v[1].addr))
        .await
        .unwrap();
    let request = Request {
        key: None,
        principal: Principal::default(),
        name: "cut".into(),
        digest: [1; 32],
        args: vec![0],
        requested: Requested::Relative(0),
        late: Late::Earliest,
        expires: None,
        preempt: false,
    };
    let receipt = Receipt { replica: 1, tai: 0 };
    let envelope = Envelope::receive(request, CommandId([7; 16]), receipt).unwrap();
    let answer = within("2 answers", network.command(2, &v[1].addr, envelope)).await;
    assert_eq!(answer.unwrap(), Err(Forward::NotLeading));
    assert_eq!(v[1].endpoint.epochs().group(), None);
    assert_eq!(v[1].store.group_epoch(), None);
    for voter in v {
        voter.stop().await;
    }
}

// A fresh voter that heard group epoch 9 refuses a late leader of group
// 5, before decoding its calls, and stays fresh and empty; a leader of
// group 9 adds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_voter_refuses_a_group_below_the_highest_it_heard() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let v = started(&ca, &dirs, Log::default).await;
    for (voter, epoch) in [(&v[0], 5), (&v[2], 9)] {
        voter.store.take_epoch(epoch).unwrap();
        voter.endpoint.epochs().set(Some(epoch), 0, 0);
    }
    v[1].endpoint.epochs().set(None, 9, 0);
    for leader in [&v[0], &v[2]] {
        let id = leader.store.group_epoch().unwrap();
        let node = if id == 5 { 1 } else { 3 };
        leader
            .raft
            .initialize(BTreeMap::from([(node, leader.node())]))
            .await
            .unwrap();
        within(
            "it leads",
            leader.raft.wait(None).state(ServerState::Leader, ""),
        )
        .await
        .unwrap();
    }
    v[0].raft.add_learner(2, v[1].node(), false).await.unwrap();
    within("2 refuses 1", async {
        while v[1].endpoint.epochs().take_refused().get(&1) != Some(&5) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(v[1].store.is_empty());
    assert_eq!(v[1].store.group_epoch(), None);
    within("3 adds 2", v[2].raft.add_learner(2, v[1].node(), true))
        .await
        .unwrap();
    within("2 has the log", v[1].raft.wait(None).log_index(Some(2), ""))
        .await
        .unwrap();
    assert_eq!(v[1].store.group_epoch(), Some(9));
    for voter in v {
        voter.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_keeps_the_store_and_a_new_pod_starts_empty() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let mut v = three(&ca, &dirs).await;
    write(&v[0].raft, &v.iter().collect::<Vec<_>>(), b"a").await;

    // A container restart: the same directory, the same address.
    let three_ = v.pop().unwrap();
    let addr = three_.addr.clone();
    three_.stop().await;
    let restarted = Voter::start(
        &ca,
        3,
        dirs[2].path(),
        WIRE,
        Start::Member,
        TcpListener::bind(&addr).await.unwrap(),
    )
    .await;
    assert!(
        !restarted.store.is_empty(),
        "the store outlived the container"
    );
    write(&v[0].raft, &[&v[1], &restarted], b"b").await;
    assert_eq!(restarted.log.bodies(), [b"a", b"b"]);

    // A new pod: an empty directory. It joins under a new id and catches up
    // from a snapshot over the transfer channel.
    let leader = &v[0].raft;
    leader.trigger().snapshot().await.unwrap();
    let applied = leader.metrics().borrow().last_applied;
    leader
        .wait(WAIT)
        .metrics(|m| m.snapshot == applied, "snapshot")
        .await
        .unwrap();
    leader
        .trigger()
        .purge_log(applied.unwrap().index)
        .await
        .unwrap();
    leader
        .wait(WAIT)
        .metrics(|m| m.purged == applied, "purged")
        .await
        .unwrap();

    let fresh_dir = tempfile::tempdir().unwrap();
    let fresh = Voter::start(
        &ca,
        4,
        fresh_dir.path(),
        WIRE,
        Start::Joining,
        listener().await,
    )
    .await;
    assert!(fresh.store.is_empty());
    leader.add_learner(4, fresh.node(), true).await.unwrap();
    fresh
        .raft
        .wait(WAIT)
        .metrics(|m| m.snapshot == applied, "installed")
        .await
        .unwrap();
    assert_eq!(fresh.log.get().decodes, 1);
    assert_eq!(fresh.log.bodies(), [b"a", b"b"]);
}

// The planner grows the set by two learners that caught up and shrinks it
// by two leaving voters; openraft moves through each step, and every
// voter of each set applies what the set commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_grows_from_three_to_five_and_back_to_three() {
    use mfdk_replica::membership::{Learner, next};
    let ca = Ca::new();
    let dirs = [(); 5].map(|_| tempfile::tempdir().unwrap());
    let mut v = voters_with(&ca, &dirs[..3], Log::default).await;
    write(&v[0].raft, &v.iter().collect::<Vec<_>>(), b"a").await;
    for (id, dir) in (4..).zip(&dirs[3..]) {
        let joiner =
            Voter::start(&ca, id, dir.path(), WIRE, Start::Joining, listener().await).await;
        v[0].raft
            .add_learner(id, joiner.node(), true)
            .await
            .unwrap();
        v.push(joiner);
    }
    let voters = |raft: &Raft| -> BTreeSet<u64> {
        let m = raft.metrics().borrow().membership_config.clone();
        m.membership().voter_ids().collect()
    };
    let three = voters(&v[0].raft);
    let caught_up = |id| Learner {
        id,
        caught_up: true,
        same_config: true,
    };
    let five = next(&three, &[caught_up(4), caught_up(5)], &[], 5, true).unwrap();
    assert_eq!(five, BTreeSet::from([1, 2, 3, 4, 5]));
    v[0].raft
        .change_membership(five.clone(), false)
        .await
        .unwrap();
    assert_eq!(voters(&v[0].raft), five);
    write(&v[0].raft, &v.iter().collect::<Vec<_>>(), b"b").await;
    for x in &v {
        assert_eq!(x.log.bodies(), [b"a", b"b"], "voter {}", x.id);
    }

    let back = next(&five, &[], &[5, 4], 3, true).unwrap();
    assert_eq!(back, three);
    v[0].raft
        .change_membership(back.clone(), false)
        .await
        .unwrap();
    assert_eq!(voters(&v[0].raft), back);
    write(&v[0].raft, &v[..3].iter().collect::<Vec<_>>(), b"c").await;
    assert_eq!(v[1].log.bodies(), [b"a", b"b", b"c"]);
    for voter in v {
        voter.stop().await;
    }
}

async fn one(ca: &Ca, dir: &TempDir) -> Voter {
    let listener = listener().await;
    Voter::start(ca, 1, dir.path(), WIRE, Start::Member, listener).await
}

fn stranger() -> Endpoint {
    let hello = Hello {
        slot: String::new(),
        incarnation_seq: 0,
        node: 9,
        wire: WIRE,
        digests: vec![],
        seat: None,
    };
    Endpoint::new(hello, false).0
}

// A joiner takes a donor's core on the transfer channel, in chunks, so a
// core of more than one frame arrives whole: one 1080-line v210 frame,
// 5120 x 1080 bytes. A voter that donates nothing refuses, and a core
// past CORE_MAX is refused for good, without a byte of it sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_joiner_takes_a_donors_core_over_mutual_tls() {
    let ca = Ca::new();
    let dir = TempDir::new().unwrap();
    let donor = one(&ca, &dir).await;
    let hello = Hello {
        slot: String::new(),
        incarnation_seq: 0,
        node: 2,
        wire: WIRE,
        digests: vec![],
        seat: None,
    };
    let joiner = Network::new(ca.tls().1, Endpoint::new(hello, true).0);
    let request = CoreRequest { horizon: 40 };
    let none = joiner
        .core(1, &donor.addr, request, CORE_MAX)
        .await
        .unwrap();
    assert_eq!(none, Err(CoreRefused::NotBuilt));
    let (cores, mut calls) = mpsc::channel(1);
    donor.endpoint.donate(cores, CORE_MAX);
    let frame: Vec<u8> = (0..5120 * 1080).map(|i| (i % 251) as u8).collect();
    assert!(frame.len() > MAX_FRAME);
    // Ticks of 20 start at 20 x k; the donor copies after the first tick
    // whose successor starts at or after the horizon. The over-bound core
    // is zeroed and never touched, so no page of it is written.
    let sent = frame.clone();
    let copier = tokio::spawn(async move {
        for bytes in [sent, vec![0; CORE_MAX + 1]] {
            let CoreCall { request, answer } = calls.recv().await.unwrap();
            let next = (20..).step_by(20).find(|&n| request.admits(n)).unwrap();
            let core = Core {
                k0: next / 20 - 1,
                next,
                compute_version: 1,
                bytes,
            };
            answer.send(Ok(core)).unwrap();
        }
    });
    let core = joiner
        .core(1, &donor.addr, request, CORE_MAX)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((core.k0, core.next), (1, 40));
    assert!(core.bytes == frame, "the core arrives whole and in order");
    assert!(core.check(1).is_ok());
    let large = joiner
        .core(1, &donor.addr, request, CORE_MAX)
        .await
        .unwrap();
    let bytes = CORE_MAX as u64 + 1;
    assert_eq!(large, Err(CoreRefused::TooLarge { bytes }));
    assert!(!Failed::from(large.unwrap_err()).retries());
    copier.await.unwrap();
    donor.stop().await;
}

/// A class-3 component's signal state: its past samples, and a scratch
/// buffer the core leaves out.
#[derive(mfdk::Snapshot, Clone, Debug, PartialEq)]
struct Filter {
    gain: f32,
    at: u32,
    past: Vec<f32>,
    #[mfdk(skip)]
    scratch: Vec<f32>,
}

const PAST: usize = 48_000;
/// The declared largest signal state: two scalars, the list's length and
/// capacity, and every past sample.
const SIGNAL: usize = 4 + 4 + 16 + 4 * PAST;

impl Default for Filter {
    fn default() -> Filter {
        Filter {
            gain: 1.0,
            at: 0,
            past: Vec::with_capacity(PAST),
            scratch: vec![0.0; 64],
        }
    }
}

// A donor's signal state goes from the tick thread's copy, encoded off RT
// under its COMPUTE_VERSION, over the transfer channel to a joiner, which
// installs it over its own Default: the joiner's state is the donor's
// but for the scratch left out. A core of another version is refused
// before it is installed, and a state past the declared size is refused
// by the donor without a byte sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signal_state_round_trips_from_the_donors_copy_to_the_joiners_install() {
    assert_eq!(CORE_MAX as u64, mfdk::signal::CORE_MAX_BYTES);
    let ca = Ca::new();
    let dir = TempDir::new().unwrap();
    let donor = one(&ca, &dir).await;
    let (mut copies, mut copier) = mfdk_rt::donor::donor(SIGNAL);
    let (cores, mut calls) = mpsc::channel(1);
    donor.endpoint.donate(cores, SIGNAL);
    let mut live = Filter {
        gain: 0.5,
        at: 17,
        ..Filter::default()
    };
    live.past.extend((0..PAST).map(|i| i as f32 / 3.0));
    live.scratch[0] = 9.0;
    let mut grown = live.clone();
    grown.past.push(1.0);
    let sent = live.clone();
    let control = tokio::spawn(async move {
        for state in [live, grown] {
            let CoreCall { request, answer } = calls.recv().await.unwrap();
            assert!(copies.request(request.horizon));
            // Ticks of 20 ns: the tick thread copies at the first boundary
            // whose next tick reaches the horizon.
            let k0 = (0..)
                .find(|k| copier.copy(*k, 20 * (k + 1), &state))
                .unwrap();
            assert_eq!(k0, 1);
            let core = match copies.copied().unwrap() {
                Ok(copied) => Ok(Core {
                    k0: copied.k0,
                    next: copied.next,
                    compute_version: 1,
                    bytes: copied.bytes.to_vec(),
                }),
                Err(too_large) => Err(CoreRefused::TooLarge {
                    bytes: too_large.bytes,
                }),
            };
            answer.send(core).unwrap();
        }
    });
    let hello = Hello {
        slot: String::new(),
        incarnation_seq: 0,
        node: 2,
        wire: WIRE,
        digests: vec![],
        seat: None,
    };
    let joiner = Network::new(ca.tls().1, Endpoint::new(hello, true).0);
    let request = CoreRequest { horizon: 40 };
    let core = joiner.core(1, &donor.addr, request, SIGNAL).await.unwrap();
    let core = core.unwrap();
    assert_eq!((core.k0, core.next, core.bytes.len()), (1, 40, SIGNAL));
    assert!(matches!(core.check(2), Err(Failed::Refused)));
    core.check(1).unwrap();
    let mut installed = Filter::default();
    mfdk::signal::restore(&mut installed, &core.bytes).unwrap();
    let carried = Filter {
        scratch: vec![0.0; 64],
        ..sent
    };
    assert!(installed == carried, "the joiner holds the donor's state");
    let large = joiner.core(1, &donor.addr, request, SIGNAL).await.unwrap();
    let bytes = SIGNAL as u64 + 4;
    assert_eq!(large, Err(CoreRefused::TooLarge { bytes }));
    control.await.unwrap();
    donor.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_of_another_ca_is_refused() {
    let ca = Ca::new();
    let dir = tempfile::tempdir().unwrap();
    let one = one(&ca, &dir).await;

    let (_, foreign) = Ca::new().tls();
    let endpoint = stranger();
    let mut client = Network::new(foreign, endpoint)
        .new_client(1, &one.node())
        .await;
    let vote = VoteRequest::new(Vote::new(1, 9), None);
    let err = client
        .vote(vote, RPCOption::new(Duration::from_secs(5)))
        .await
        .unwrap_err();
    assert!(matches!(err, RPCError::Network(_)), "{err:?}");
    assert!(one.endpoint.peer(9).is_none());
}

// mTLS does not rest on the acceptor alone: a client that presents no
// certificate is dropped even by one that asks for none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_without_a_certificate_is_refused() {
    let ca = Ca::new();
    let dir = tempfile::tempdir().unwrap();
    let one = one(&ca, &dir).await;
    let (lax, connector) = ca.tls_with(false, None);
    let listener = listener().await;
    let node = Member {
        addr: listener.local_addr().unwrap().to_string(),
        ..Default::default()
    };
    let lax = tokio::spawn(serve(listener, lax, one.raft.clone(), one.endpoint.clone()));

    let mut client = Network::new(connector, stranger())
        .new_client(1, &node)
        .await;
    let vote = VoteRequest::new(Vote::new(1, 9), None);
    let err = client
        .vote(vote, RPCOption::new(Duration::from_secs(5)))
        .await
        .unwrap_err();
    assert!(matches!(err, RPCError::Network(_)), "{err:?}");
    assert!(one.endpoint.peer(9).is_none());
    lax.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_never_speaks_is_dropped() {
    let ca = Ca::new();
    let dir = tempfile::tempdir().unwrap();
    let one = one(&ca, &dir).await;
    let mut silent = TcpStream::connect(&one.addr).await.unwrap();
    let read = tokio::time::timeout(Duration::from_secs(30), silent.read(&mut [0; 1]))
        .await
        .expect("dropped before the test's deadline");
    assert_eq!(read.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_answering_as_another_node_is_dropped() {
    let ca = Ca::new();
    let dir = tempfile::tempdir().unwrap();
    let one = one(&ca, &dir).await;

    let (_, connector) = ca.tls();
    let endpoint = stranger();
    let mut client = Network::new(connector, endpoint.clone())
        .new_client(2, &one.node())
        .await;
    let vote = VoteRequest::new(Vote::new(1, 9), None);
    let err = client
        .vote(vote, RPCOption::new(Duration::from_secs(5)))
        .await
        .unwrap_err();
    assert!(matches!(err, RPCError::Network(_)), "{err:?}");
    assert!(endpoint.peer(1).is_none());
    assert_eq!(
        one.raft.metrics().borrow().vote,
        Default::default(),
        "the vote never arrived"
    );
}

fn seat(slot: &str) -> Seat {
    Seat {
        cluster: "ns/set".into(),
        slot: slot.into(),
        incarnation: 1,
    }
}

// Each handshake after a voter's leaf grew `every` old presents a new one,
// on both sides; the set keeps replicating, and a restarted voter catches
// up over connections made with reissued leaves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seated_voters_replicate_across_leaf_reissues() {
    let ca = Ca::new();
    let every = Duration::from_millis(100);
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let mut v = Vec::new();
    for (k, dir) in dirs.iter().enumerate() {
        let start = if k == 0 {
            Start::Member
        } else {
            Start::Joining
        };
        let at = listener().await;
        v.push(Voter::seated(&ca, seat(&k.to_string()), every, dir.path(), start, at).await);
    }
    form(&v).await;
    write(&v[0].raft, &v.iter().collect::<Vec<_>>(), b"a").await;

    tokio::time::sleep(3 * every).await;
    let last = v.pop().unwrap();
    let addr = last.addr.clone();
    last.stop().await;
    let at = TcpListener::bind(&addr).await.unwrap();
    let restarted = Voter::seated(&ca, seat("2"), every, dirs[2].path(), Start::Member, at).await;
    write(&v[0].raft, &[&v[1], &restarted], b"b").await;
    assert_eq!(restarted.log.bodies(), [b"a", b"b"]);
}

// A seated voter drops a peer whose leaf names no slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leaf_that_names_no_slot_reaches_no_seated_voter() {
    let ca = Ca::new();
    let dir = tempfile::tempdir().unwrap();
    let every = pki::REISSUE_EVERY;
    let at = listener().await;
    let v = Voter::seated(&ca, seat("0"), every, dir.path(), Start::Member, at).await;
    assert!(reaches(ca.tls_as(&pki::uri("ns/set", "9")).1, &v).await);
    assert!(!reaches(ca.tls().1, &v).await);
}

/// Whether the voter of slot 9 gets an answer from `to` over `tls` rather
/// than a dropped connection.
async fn reaches(tls: TlsConnector, to: &Voter) -> bool {
    let node = node_id("ns/set", "9", 1);
    let hello = Hello {
        slot: "9".into(),
        incarnation_seq: 0,
        node,
        wire: WIRE,
        digests: vec![],
        seat: Some(seat("9")),
    };
    let mut client = Network::new(tls, Endpoint::new(hello, false).0)
        .new_client(to.id, &to.node())
        .await;
    let vote = VoteRequest::new(Vote::new(0, node), None);
    let answer = client
        .vote(vote, RPCOption::new(Duration::from_secs(5)))
        .await;
    !matches!(answer, Err(RPCError::Network(_)))
}

// The instance CA rotates under a running set: the new certificate joins
// the bundle, the key moves to it, and the old certificate leaves. Each
// voter re-reads the CA and reissues its leaf as it changes, so the set
// replicates throughout, and at the end a peer of the new CA alone
// reaches every voter while one of the old CA alone reaches none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_set_rotates_its_ca() {
    let (ca, new) = (Ca::new(), Ca::new());
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let every = pki::REISSUE_EVERY;
    let mut v = Vec::new();
    for (k, dir) in dirs.iter().enumerate() {
        let start = if k == 0 {
            Start::Member
        } else {
            Start::Joining
        };
        let at = listener().await;
        v.push(Voter::seated(&ca, seat(&k.to_string()), every, dir.path(), start, at).await);
    }
    form(&v).await;
    let slot = pki::uri("ns/set", "9");
    let alone = |ca: &Ca| ca.tls_as(&slot).1;
    assert!(!reaches(alone(&new), &v[0]).await);
    let all: Vec<&Voter> = v.iter().collect();
    let steps: [(&[&Ca], &Ca, &[u8]); 3] = [
        (&[&ca, &new], &ca, b"a"),
        (&[&ca, &new], &new, b"b"),
        (&[&new], &new, b"c"),
    ];
    for (roots, key, body) in steps {
        ca.mount(roots, key);
        tokio::time::sleep(tls::RELOAD * 10).await;
        write(&v[0].raft, &all, body).await;
    }
    assert_eq!(v[2].log.bodies(), [b"a", b"b", b"c"]);
    for voter in &v {
        assert!(reaches(alone(&new), voter).await);
        assert!(!reaches(alone(&ca), voter).await);
    }
}

// A voter's leaf binds it to its slot: a peer holding a valid leaf of slot
// 1 cannot speak as slot 2, whether its seat names slot 2 or slot 1 with
// slot 2's node id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_cannot_speak_as_another_slot() {
    let ca = Ca::new();
    let dir = tempfile::tempdir().unwrap();
    let every = pki::REISSUE_EVERY;
    let zero = Voter::seated(
        &ca,
        seat("0"),
        every,
        dir.path(),
        Start::Member,
        listener().await,
    );
    let zero = zero.await;
    let two = node_id("ns/set", "2", 1);
    for named in [seat("2"), seat("1")] {
        let hello = Hello {
            slot: named.slot.clone(),
            incarnation_seq: 0,
            node: two,
            wire: WIRE,
            digests: vec![],
            seat: Some(named),
        };
        let endpoint = Endpoint::new(hello, false).0;
        let (_, one) = ca.peer("ns/set", "1", every);
        let mut client = Network::new(one, endpoint)
            .new_client(zero.id, &zero.node())
            .await;
        let vote = VoteRequest::new(Vote::new(1, two), None);
        let err = client
            .vote(vote, RPCOption::new(Duration::from_secs(5)))
            .await
            .unwrap_err();
        assert!(matches!(err, RPCError::Network(_)), "{err:?}");
        assert!(zero.endpoint.peer(two).is_none());
    }

    // The same leaf with its own seat and node id is admitted.
    let one = seat("1");
    let node = node_id("ns/set", "1", 1);
    let hello = Hello {
        slot: one.slot.clone(),
        incarnation_seq: 0,
        node,
        wire: WIRE,
        digests: vec![],
        seat: Some(one),
    };
    let (_, tls) = ca.peer("ns/set", "1", every);
    let mut client = Network::new(tls, Endpoint::new(hello, false).0)
        .new_client(zero.id, &zero.node())
        .await;
    let vote = VoteRequest::new(Vote::new(1, node), None);
    client
        .vote(vote, RPCOption::new(Duration::from_secs(5)))
        .await
        .unwrap();
    assert!(zero.endpoint.peer(node).is_some());
}

async fn refused(refusals: &mut mpsc::UnboundedReceiver<Refusal>) -> Refusal {
    let next = tokio::time::timeout(Duration::from_secs(30), refusals.recv());
    next.await.unwrap().unwrap()
}

// The refused joiner exits; the voter it dialed or that dialed it keeps
// running, however often it redials.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_common_wire_version_the_joiner_is_refused_before_writing() {
    let ca = Ca::new();
    let dirs = [(); 2].map(|_| tempfile::tempdir().unwrap());
    let mut one = Voter::start(
        &ca,
        1,
        dirs[0].path(),
        WIRE,
        Start::Member,
        listener().await,
    )
    .await;
    one.raft.initialize(BTreeSet::from([1])).await.unwrap();
    one.raft
        .wait(WAIT)
        .state(ServerState::Leader, "1 leads")
        .await
        .unwrap();
    let later = Wire {
        min: WIRE.max + 1,
        max: WIRE.max + 2,
    };
    let mut joiner = Voter::start(
        &ca,
        2,
        dirs[1].path(),
        later,
        Start::Joining,
        listener().await,
    )
    .await;

    one.raft.add_learner(2, joiner.node(), false).await.unwrap();
    let refusal = refused(&mut joiner.refusals).await;
    let exit = refusal.exit().expect("a joiner exits");
    assert!(matches!(exit, Error::NoCommonWire { .. }));
    assert_eq!(exit.exit_code(), 78);
    assert!(joiner.store.is_empty());
    assert!(joiner.log.bodies().is_empty());

    let refusal = refused(&mut one.refusals).await;
    assert_eq!((refusal.peer, refusal.theirs), (2, later));
    assert!(refusal.exit().is_none(), "a running voter keeps running");
    // openraft redials at every heartbeat; the refusal was reported once.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(one.refusals.try_recv().is_err());
    assert_eq!(one.raft.metrics().borrow().state, ServerState::Leader);
    write(&one.raft, &[&one], b"after").await;
}

// A follower that missed more than a frame's worth of entries catches up:
// appends carry what fits in their budget, never one oversized batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_follower_far_behind_on_large_entries_catches_up() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let mut v = three(&ca, &dirs).await;
    let lagging = v.pop().unwrap();
    let addr = lagging.addr.clone();
    lagging.stop().await;

    let mut last = 0;
    for i in 0..400u32 {
        let mut body = vec![0; 16 << 10];
        body[..4].copy_from_slice(&i.to_le_bytes());
        last = v[0].raft.client_write(body).await.unwrap().log_id.index;
    }
    let lagging = Voter::start(
        &ca,
        3,
        dirs[2].path(),
        WIRE,
        Start::Member,
        TcpListener::bind(&addr).await.unwrap(),
    )
    .await;
    lagging
        .raft
        .wait(WAIT)
        .applied_index_at_least(Some(last), "caught up")
        .await
        .unwrap();
    let bodies = lagging.log.bodies();
    assert_eq!(bodies.len(), 400);
    assert_eq!(bodies[399][..4], 399u32.to_le_bytes());
}

/// A forwarder from a loopback port to `to`. While cut, it closes every
/// connection on its next bytes and drops new ones; while held, it keeps
/// them and forwards nothing.
struct Link {
    addr: String,
    cut: Arc<AtomicBool>,
    held: Arc<AtomicBool>,
    /// How long, in ms, a new connection waits before the link connects it
    /// to the far end, which delays its handshake by as much.
    slow: Arc<AtomicU64>,
    /// When, in TAI ns, the link took its newest connection.
    dialed: Arc<AtomicU64>,
}

async fn link(to: String) -> Link {
    let near = listener().await;
    let addr = near.local_addr().unwrap().to_string();
    let (cut, held) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (slow, dialed) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let (is_cut, is_held, is_slow) = (cut.clone(), held.clone(), slow.clone());
    let was_dialed = dialed.clone();
    tokio::spawn(async move {
        while let Ok((a, _)) = near.accept().await {
            if is_cut.load(Ordering::Relaxed) {
                continue;
            }
            was_dialed.store(mfdk_replica::exchange::tai_now(), Ordering::Relaxed);
            let (to, cut, held) = (to.clone(), is_cut.clone(), is_held.clone());
            let slow = Duration::from_millis(is_slow.load(Ordering::Relaxed));
            tokio::spawn(async move {
                tokio::time::sleep(slow).await;
                let Ok(b) = TcpStream::connect(&to).await else {
                    return;
                };
                let ((ar, aw), (br, bw)) = (a.into_split(), b.into_split());
                tokio::select! {
                    _ = pump(ar, bw, &cut, &held) => {}
                    _ = pump(br, aw, &cut, &held) => {}
                }
            });
        }
    });
    Link {
        addr,
        cut,
        held,
        slow,
        dialed,
    }
}

async fn pump(
    mut from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    cut: &AtomicBool,
    held: &AtomicBool,
) {
    let mut buf = vec![0; 16 << 10];
    while let Ok(n) = from.read(&mut buf).await {
        while held.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        if n == 0 || cut.load(Ordering::Relaxed) || to.write_all(&buf[..n]).await.is_err() {
            return;
        }
    }
}

const MS: u64 = 1_000_000;

/// The set's timing on loopback: the design's w 8 ms, g 6 ms, D 10 ms and
/// lead cap 80 ms, each times 100. At the design's values a voter stays in
/// contact, passes the fence and holds an entry in time only while every
/// thread of three voters runs within a few ms, which a runner without
/// real-time scheduling does not keep to under load. Scaled, only a stall
/// near a second changes an outcome, and w, g, D, the cap and [`LEAD`]
/// keep their relations. The period p, the redial pause and openraft's
/// timers are not scaled. w stays below the 2 s of send times a core keeps
/// for echoes. `tests/contact.rs` checks the period and the reports'
/// latency at the design's values.
const TIMING: Timing = Timing {
    w: 800 * MS,
    g: 600 * MS,
    d: 1000 * MS,
    m: 0,
    cap: 8000 * MS,
};

/// The stamping lead's `lead_min`, `c + w + 2g + M`: the design's 30 ms
/// times 100, as [`TIMING`].
const LEAD: u64 = 3000 * MS;

/// The contact exchanges of `voters`. With `links`, each report crosses a
/// [`Link`] per direction; without, it goes straight to the peer.
struct Contacts {
    exchanges: Vec<Exchange>,
    links: BTreeMap<(NodeId, NodeId), Link>,
    /// Each voter's contact address and the peers its exchange dials.
    addrs: Vec<(String, Vec<(String, String)>)>,
    timing: Timing,
}

fn exchange<S>(
    voter: &Voter<S>,
    timing: Timing,
    peers: Vec<(String, String)>,
    listener: std::net::TcpListener,
) -> Exchange {
    let tai = mfdk_replica::exchange::tai_now;
    exchange_on(tai, voter, timing, peers, listener)
}

/// As [`exchange`], on the TAI clock `tai`.
fn exchange_on<S>(
    tai: fn() -> u64,
    voter: &Voter<S>,
    timing: Timing,
    peers: Vec<(String, String)>,
    listener: std::net::TcpListener,
) -> Exchange {
    voter.endpoint.epochs().try_start(1).unwrap();
    let (acceptor, connector) = voter.tls.clone();
    let mut contact = Contact::new(voter.id, voter.role, timing);
    contact.set_standing(mfdk_replica::report::Standing {
        group_epoch: voter.endpoint.epochs().group(),
        ..Default::default()
    });
    let (raft, endpoint) = (voter.raft.clone(), voter.endpoint.clone());
    let tls = (acceptor, connector);
    let exchange = Exchange::start_on(tai, contact, raft, peers, listener, tls, endpoint).unwrap();
    exchange.follow(&voter.store);
    exchange
}

impl Contacts {
    async fn start<S>(voters: &[Voter<S>], links: bool) -> Contacts {
        Contacts::start_at(voters, links, TIMING).await
    }

    async fn start_at<S>(voters: &[Voter<S>], links: bool, timing: Timing) -> Contacts {
        let listeners: Vec<_> = voters
            .iter()
            .map(|_| std::net::TcpListener::bind(port::free()).unwrap())
            .collect();
        let addrs: Vec<_> = listeners
            .iter()
            .map(|l| l.local_addr().unwrap().to_string())
            .collect();
        let contact_addr = |id: NodeId| addrs[id as usize - 1].clone();
        let mut proxies = BTreeMap::new();
        for (from, to) in voters
            .iter()
            .flat_map(|a| voters.iter().map(move |b| (a, b)))
        {
            if links && from.id != to.id {
                proxies.insert((from.id, to.id), link(contact_addr(to.id)).await);
            }
        }
        let (mut exchanges, mut dialed) = (vec![], vec![]);
        for (voter, listener) in voters.iter().zip(listeners) {
            let peers: Vec<_> = voters
                .iter()
                .filter(|p| p.id != voter.id)
                .map(|p| match proxies.get(&(voter.id, p.id)) {
                    Some(link) => (p.id.to_string(), link.addr.clone()),
                    None => (p.id.to_string(), contact_addr(p.id)),
                })
                .collect();
            dialed.push((contact_addr(voter.id), peers.clone()));
            exchanges.push(exchange(voter, timing, peers, listener));
        }
        Contacts {
            exchanges,
            links: proxies,
            addrs: dialed,
            timing,
        }
    }

    /// Stops the exchange of `voter`, which holds its store, until
    /// [`Contacts::restart`].
    fn stop(&mut self, voter: NodeId) {
        drop(self.exchanges.remove(voter as usize - 1));
    }

    /// Replaces `voter`'s exchange with a new core on the same contact
    /// address, as the voter's restarted process starts one.
    fn restart<S>(&mut self, voter: &Voter<S>) {
        let i = voter.id as usize - 1;
        let (addr, peers) = self.addrs[i].clone();
        let listener = std::net::TcpListener::bind(addr).unwrap();
        let restarted = exchange(voter, self.timing, peers, listener);
        self.exchanges.insert(i, restarted);
    }

    fn cut(&self, from: NodeId, to: NodeId, cut: bool) {
        self.links[&(from, to)].cut.store(cut, Ordering::Relaxed);
    }

    fn of(&self, voter: NodeId) -> &Exchange {
        &self.exchanges[voter as usize - 1]
    }

    /// Whether `voter` passed the fence for a tick that ends now.
    fn passes(&self, voter: NodeId) -> bool {
        self.of(voter)
            .with(|c, now| c.passed(now - 20 * MS, now, now, now))
    }

    fn held(&self, voter: NodeId, log_id: LogId<NodeId>) -> Option<Held> {
        self.of(voter).with(|c, _| {
            let known = c.known().iter().find(|k| k.log_id == log_id);
            known.map(|k| k.held)
        })
    }
}

/// Awaits `step` within [`WAIT`], failing as stuck on `what` past it.
async fn within<T>(what: &str, step: impl std::future::Future<Output = T>) -> T {
    within_for(WAIT.unwrap(), what, step).await
}

/// Awaits `step` within `bound`, failing as stuck on `what` past it. libtest
/// shows a test's captured output only once the test ends, so `what` also
/// goes to the process's stderr, which it does not capture: the step is
/// named even if the teardown hangs.
async fn within_for<T>(
    bound: Duration,
    what: &str,
    step: impl std::future::Future<Output = T>,
) -> T {
    use std::io::Write;

    let Ok(done) = tokio::time::timeout(bound, step).await else {
        let _ = writeln!(std::io::stderr(), "not within {bound:?}: {what}");
        panic!("not within {bound:?}: {what}");
    };
    done
}

/// Drops `value`, whose drop blocks, on a thread of its own within [`WAIT`]:
/// an exchange joins its threads. Past the bound the thread is left
/// behind, where a blocking task would hold up the test runtime's drop
/// for good.
async fn drop_within<T: Send + 'static>(what: &str, value: T) {
    let (dropped, done) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        drop(value);
        let _ = dropped.send(());
    });
    within(what, done).await.expect(what);
}

/// Holds `T`, whose drop blocks, and drops it on a thread of its own: a
/// test that fails unwinds without waiting for it.
struct Detached<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> Detached<T> {
    fn new(value: T) -> Self {
        Detached(Some(value))
    }

    fn into_inner(mut self) -> T {
        self.0.take().unwrap()
    }
}

impl<T: Send + 'static> std::ops::Deref for Detached<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0.as_ref().unwrap()
    }
}

impl<T: Send + 'static> std::ops::DerefMut for Detached<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.0.as_mut().unwrap()
    }
}

impl<T: Send + 'static> Drop for Detached<T> {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            std::thread::spawn(move || drop(value));
        }
    }
}

/// Polls `done` until it holds. The bound only catches a hang: a loaded
/// runner gets there later, not elsewhere.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let bound = WAIT.unwrap();
    let deadline = std::time::Instant::now() + bound;
    while !done() {
        assert!(
            std::time::Instant::now() < deadline,
            "not within {bound:?}: {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn three_in_contact(ca: &Ca, dirs: &[TempDir; 3], links: bool) -> (Vec<Voter>, Contacts) {
    let v = three(ca, dirs).await;
    write(&v[0].raft, &v.iter().collect::<Vec<_>>(), b"a").await;
    let contacts = Contacts::start(&v, links).await;
    until("every voter passes", || (1..=3).all(|i| contacts.passes(i))).await;
    (v, contacts)
}

// A voter counts a report from the node the `Hello` of the connection it
// came in on names. An older incarnation of slot 2 accepted on voter 1's
// listener after the live one leaves the live one's connection as it was:
// voter 1 still names voter 2 as the node running slot 2, folds its
// reports, and is in contact with it past w from that `Hello`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_incarnation_accepted_after_the_live_one_leaves_its_reports_counted() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let (_v, contacts) = three_in_contact(&ca, &dirs, false).await;
    let older = Hello {
        slot: "2".into(),
        incarnation_seq: 0,
        node: 92,
        wire: WIRE,
        digests: vec![],
        seat: None,
    };
    let (_, connector) = ca.tls();
    let network = Network::new(connector, Endpoint::new(older, false).0);
    network.hello("1", &contacts.addrs[0].0).await.unwrap();
    // The leader's membership growth asks the exchange which node runs a
    // slot: still the live one.
    assert_eq!(contacts.of(1).peer_of("2"), Some(2));
    let after = contacts.of(1).with(|_, now| now) + TIMING.w;
    until(
        "voter 1 hears voter 2 directly past w from the older Hello",
        || {
            contacts
                .of(1)
                .with(|c, now| now > after && c.in_contact(2, now))
        },
    )
    .await;
}

// Every report carries its sender's group epoch. A voter refuses a report
// of another group's epoch before decoding it and answers on its own
// contact stream with a refusal carrying its epoch, so each side learns
// the other's epoch while neither takes the other's reports.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_report_of_another_epoch_is_refused_and_answered_with_a_refusal() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let (v, contacts) = three_in_contact(&ca, &dirs, false).await;
    for (voter, epoch) in v.iter().zip([5, 5, 9]) {
        contacts
            .of(voter.id)
            .set_standing(mfdk_replica::report::Standing {
                group_epoch: Some(epoch),
                ..Default::default()
            });
        voter.endpoint.epochs().set(Some(epoch), 0, 0);
    }
    let mut refused: [BTreeMap<NodeId, u64>; 3] = Default::default();
    until("each side hears the other's epoch in a refusal", || {
        for (i, r) in (1..).zip(&mut refused) {
            r.extend(contacts.of(i).take_refused());
        }
        let heard = |i: usize, from, epoch| refused[i].get(&from) == Some(&epoch);
        heard(0, 3, 9) && heard(1, 3, 9) && heard(2, 1, 5) && heard(2, 2, 5)
    })
    .await;
    let since = mfdk_replica::exchange::tai_now();
    let newer = |i: NodeId, from| {
        contacts
            .of(i)
            .with(|c, _| c.heard(from).is_some_and(|h| h.0 > since))
    };
    until("1 hears 2 and 3 hears none", || newer(1, 2) && newer(2, 1)).await;
    assert!(!newer(1, 3) && !newer(3, 1) && !newer(3, 2));
}

// Each peer has a sender of its own: while a dial of voter 1 to 2 hangs,
// until the 5 s a dial has end it, voter 3 hears a report 1 sent during
// it. A contact dial has as long for its handshake and `Hello` as the
// acceptor gives it, not only the pause between two dials: voter 2 hears 1
// again over a link whose every handshake takes 3 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_slow_to_greet_is_heard_and_holds_up_no_other() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let (_v, contacts) = three_in_contact(&ca, &dirs, true).await;
    let hears = |voter: NodeId, from| contacts.of(voter).with(|c, now| c.in_contact(from, now));
    let link = &contacts.links[&(1, 2)];
    link.slow.store(3_600_000, Ordering::Relaxed);
    contacts.cut(1, 2, true);
    until("2 no longer hears 1", || !hears(2, 1)).await;
    link.dialed.store(0, Ordering::Relaxed);
    contacts.cut(1, 2, false);
    until("3 hears a report 1 sent while it dialed 2", || {
        let dialed = link.dialed.load(Ordering::Relaxed);
        let sent = contacts
            .of(3)
            .with(|c, _| c.heard(1).map_or(0, |(at, _)| at));
        dialed != 0 && (dialed..dialed + 4000 * MS).contains(&sent)
    })
    .await;
    link.slow.store(3000, Ordering::Relaxed);
    until("2 hears 1 again", || hears(2, 1)).await;
}

// The fence reads only the contact exchange: a voter cut off from both
// others withholds every tick, while the two others keep passing and the
// log keeps committing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_voter_cut_off_withholds_while_the_majority_commits() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let (v, contacts) = three_in_contact(&ca, &dirs, true).await;
    for other in [1, 2] {
        contacts.cut(3, other, true);
        contacts.cut(other, 3, true);
    }
    until("3 withholds", || !contacts.passes(3)).await;
    write(&v[0].raft, &v.iter().collect::<Vec<_>>(), b"b").await;
    for _ in 0..100 {
        assert!(!contacts.passes(3), "a voter cut off never passes");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    until("1 and 2 pass", || contacts.passes(1) && contacts.passes(2)).await;
}

// The leader 1 never reaches follower 3. Follower 2 lists an entry to 3
// with its commit. 3's own log commits nothing, so before the entry's apply
// deadline 3 awaits it, and after that 3 leaves it unresolved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_learned_from_the_other_follower_alone_never_counts() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let (_v, contacts) = three_in_contact(&ca, &dirs, true).await;
    contacts.cut(1, 3, true);
    contacts.cut(3, 1, true);
    let entry = |index| LogId::new(CommittedLeaderId::new(1, 1), index);
    let commit = |log_id, apply_ns| {
        for voter in [1, 2] {
            contacts
                .of(voter)
                .with(|c, now| c.committed(log_id, now + apply_ns, None, now));
        }
    };

    // Listed at once, its deadline seconds away.
    commit(entry(100), TIMING.cap);
    until("3 learns it", || contacts.held(3, entry(100)).is_some()).await;
    assert_eq!(contacts.held(3, entry(100)), Some(Held::Awaited));

    contacts.cut(2, 3, true);
    commit(entry(101), TIMING.guard() + 30 * MS);
    // Its deadline is 30 ms away.
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(contacts.held(3, entry(101)), None);
    contacts.cut(2, 3, false);
    until("3 learns it", || contacts.held(3, entry(101)).is_some()).await;
    assert_eq!(contacts.held(3, entry(101)), Some(Held::Unresolved));
}

// Each exchange follows its voter's store: a command entry it stores is
// known from then on, and its commit as the state machine applies it, so
// every voter holds it in time well before its deadline. Once the tick
// holding its apply point is decided and every voter reports it committed,
// it leaves the contact core.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_store_feeds_stored_and_committed_entries_to_the_contact_core() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let (v, contacts) = three_in_contact(&ca, &dirs, false).await;
    let tai = mfdk_replica::exchange::tai_now();
    let all: Vec<_> = v.iter().collect();
    write(&v[0].raft, &all, &command(1, None, 7, 1, tai, TIMING.cap)).await;
    let known = |i| {
        contacts.of(i).with(|c, _| {
            let known = c.known().iter().map(|k| (k.apply_ns, k.held, k.stored));
            known.collect::<Vec<_>>()
        })
    };
    let held = [(tai + TIMING.cap, Held::InTime, true)];
    until("every voter holds it in time", || {
        (1..=3).all(|i| known(i) == held)
    })
    .await;
    // Forgotten only once every voter reports it committed.
    until("every voter forgets it", || {
        (1..=3).all(|i| {
            contacts
                .of(i)
                .with(|c, _| c.forget_through(tai + TIMING.cap));
            known(i).is_empty()
        })
    })
    .await;
}

// The contact exchange needs neither the log's connections nor its
// progress. They are held with a burst of large entries queued in them,
// so nothing of it replicates or commits; every voter still runs 500
// periods, hears each peer's reports sent since and passes the fence.
// Reports carried with the log, or a contact thread waiting for it, would
// stop here however fast the runner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn contact_holds_while_the_logs_connections_are_stalled() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let mut v = started(&ca, &dirs, Log::default).await;
    let mut links = Vec::new();
    for voter in &mut v {
        let link = link(voter.addr.clone()).await;
        voter.addr = link.addr.clone();
        links.push(link);
    }
    form(&v).await;
    write(&v[0].raft, &v.iter().collect::<Vec<_>>(), b"a").await;
    let contacts = Contacts::start(&v, false).await;
    until("every voter passes", || (1..=3).all(|i| contacts.passes(i))).await;

    for link in &links {
        link.held.store(true, Ordering::Relaxed);
    }
    let applied = || {
        let applied = v.iter().map(|x| x.raft.metrics().borrow().last_applied);
        applied.collect::<Vec<_>>()
    };
    let (before, last) = (applied(), v[0].raft.metrics().borrow().last_log_index);
    let mut load = tokio::task::JoinSet::new();
    for _ in 0..150 {
        let leader = v[0].raft.clone();
        // 9.6 MB in all, within the store's bound.
        load.spawn(async move { leader.client_write(vec![7; 64 << 10]).await });
    }
    v[0].raft
        .wait(WAIT)
        .log_index_at_least(last.map(|i| i + 150), "1 appends the burst")
        .await
        .unwrap();
    let since = mfdk_replica::exchange::tai_now();
    let periods: Vec<_> = (1..=3).map(|i| contacts.of(i).periods()).collect();
    until("every voter runs, hears newer reports and passes", || {
        (1..=3).all(|i| {
            let ran = contacts.of(i).periods() - periods[i as usize - 1];
            let newer = |p| {
                contacts
                    .of(i)
                    .with(|c, _| c.heard(p).is_some_and(|h| h.0 > since))
            };
            ran * PERIOD >= 1000 * MS
                && (1..=3).filter(|&p| p != i).all(newer)
                && contacts.passes(i)
        })
    })
    .await;
    assert!(load.try_join_next().is_none(), "none of the burst commits");
    assert_eq!(applied(), before);
}

// A report that arrives while the contact thread waits for its core is
// judged at its arrival. 2 learns an entry's commit only after the
// entry's apply deadline, while 3's core is held; 3 holds it unresolved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_arriving_while_the_core_is_held_counts_at_its_arrival() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let (_v, contacts) = three_in_contact(&ca, &dirs, true).await;
    let entry = LogId::new(CommittedLeaderId::new(1, 1), 100);
    contacts.of(3).with(|_, held_at| {
        // 3's contact thread wakes within a period and waits here. The
        // deadline is 20 ms out: the apply point less w + 2g.
        let deadline = held_at + 20 * MS;
        std::thread::sleep(Duration::from_millis(30));
        contacts.of(2).with(|c, now| {
            assert!(now > deadline);
            c.committed(entry, deadline + TIMING.guard(), None, now);
        });
        std::thread::sleep(Duration::from_millis(30));
    });
    until("3 learns it", || contacts.held(3, entry).is_some()).await;
    assert_eq!(contacts.held(3, entry), Some(Held::Unresolved));
}

// A voter in shadow decides each tick at once. 3 decides every tick here
// before 1 and 2 commit it, so no committer's unit is there to compare
// when it does. Each voter records its unit after its decision, as the
// runtime hashes it: 1 and 2 what they committed, 3 what it computed and
// withheld in shadow. Their reports, folded on 3's contact thread, resume
// it on its first unit equal to theirs, and it commits again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shadow_voter_resumes_once_the_committers_reports_arrive() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let (_v, contacts) = three_in_contact(&ca, &dirs, false).await;
    contacts.of(3).with(|c, _| c.set_shadow(true));
    let mut resumed = None;
    for index in 0..250 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Ending now, it passes the fence on a report sent within w and
        // echoed.
        let end = mfdk_replica::exchange::tai_now();
        let tick = Tick {
            output: 0,
            index,
            start: end - 20 * MS,
            end,
            due: end,
        };
        let computed = Computed {
            tick,
            k: 0,
            digest: 0,
            read: 0,
            may_commit_through: true,
            rank: 0,
            halted: false,
            diverged: false,
            clock_verified: true,
            unit: Some(mfdk_replica::withhold::Unit::at(tick.index, tick.start)),
            boundary: tick.start,
        };
        let [three, one, two] = [3, 1, 2].map(|voter| {
            contacts.of(voter).with(|c, _| {
                let shadow = c.shadow();
                let decided = withhold::step(c, &computed, tick.due);
                if shadow || decided == Some(Decision::Committed) {
                    c.record_unit(UnitRecord {
                        output: 0,
                        unit: index,
                        hash: index,
                        fingerprint: 0,
                        whole: true,
                    });
                }
                (shadow, decided)
            })
        });
        for decided in [one.1, two.1] {
            assert_eq!(decided, Some(Decision::Committed));
        }
        match three {
            (true, decided) => assert_eq!(decided, Some(Decision::Withheld)),
            (false, decided) => {
                assert_eq!(decided, Some(Decision::Committed));
                resumed = Some(index);
                break;
            }
        }
    }
    assert!(resumed.is_some_and(|i| i > 0), "3 never resumed");
    contacts.of(3).with(|c, _| {
        assert!(!c.shadow() && !c.diverged());
        assert_eq!(c.withdrawn(), None);
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_voter_snapshots_once_due_and_keeps_8_entries_below() {
    let ca = Ca::new();
    let dir = TempDir::new().unwrap();
    let v = Voter::start(&ca, 1, dir.path(), WIRE, Start::Member, listener().await).await;
    v.raft
        .initialize(BTreeMap::from([(1, v.node())]))
        .await
        .unwrap();
    v.raft
        .wait(WAIT)
        .state(ServerState::Leader, "1 leads")
        .await
        .unwrap();
    let due = tokio::spawn({
        let (store, raft) = (v.store.clone(), v.raft.clone());
        async move { store.snapshot_when_due(raft).await }
    });
    // Due by entries: the test state holds every body, so a log of 6 MiB
    // would leave no room for its snapshot in the store bound.
    let mut last = 0;
    for i in 0..mfdk_replica::store::SNAPSHOT_ENTRIES {
        last = v
            .raft
            .client_write(vec![i as u8])
            .await
            .unwrap()
            .log_id
            .index;
    }
    let snapshot = v
        .raft
        .wait(WAIT)
        .metrics(
            |m| m.snapshot.is_some_and(|s| s.index + 2 >= last),
            "snapshot",
        )
        .await
        .unwrap()
        .snapshot
        .unwrap();
    let purged = v
        .raft
        .wait(WAIT)
        .metrics(|m| m.purged.is_some(), "purge")
        .await
        .unwrap()
        .purged
        .unwrap();
    assert_eq!(purged.index, snapshot.index - mfdk_replica::store::RETAINED);
    assert!(!v.store.snapshot_due());
    due.abort();
    v.stop().await;
}

/// The body of an entry holding a command received at `tai` by `replica`
/// that asks to apply `ahead` ns later.
fn command(id: u8, key: Option<&str>, args: u8, replica: u64, tai: u64, ahead: u64) -> Vec<u8> {
    use mfdk_replica::entry::*;
    let request = Request {
        key: key.map(Into::into),
        principal: Principal::default(),
        name: "cut".into(),
        digest: [1; 32],
        args: vec![args],
        requested: Requested::Relative(ahead),
        late: Late::Earliest,
        expires: None,
        preempt: false,
    };
    let envelope =
        Envelope::receive(request, CommandId([id; 16]), Receipt { replica, tai }).unwrap();
    let stamp = Stamp {
        apply_at: tai + ahead,
        floor: tai,
        lead: 0,
        late_by: 0,
        term: 1,
    };
    let body = Body::Commands(vec![(envelope, stamp)]);
    Entry {
        e_ns: tai,
        floor_ns: tai,
        body,
    }
    .encode()
    .unwrap()
}

// Admission runs on each voter's own state, under real log ids with blank
// and membership entries between the commands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resend_after_the_leader_stops_is_admitted_once_on_every_replica() {
    use mfdk_replica::admission::Admitted;
    use mfdk_replica::entry::{Body, CommandId, Entry};
    use mfdk_replica::timeline::Commands;

    const S: u64 = 1_000_000_000;
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| TempDir::new().unwrap());
    let known = BTreeMap::from([("cut".to_string(), [1; 32])]);
    let commands = || Shared::new(Commands::new(known.clone(), [0; 32], Default::default()));
    let mut v = voters_with(&ca, &dirs, commands).await;
    let enable = Body::EnableCommands(vec![("cut".into(), [1; 32])]);
    let enable = Entry {
        e_ns: 0,
        floor_ns: 0,
        body: enable,
    }
    .encode()
    .unwrap();
    let all: Vec<_> = v.iter().collect();
    write(&v[0].raft, &all, &enable).await;
    write(&v[0].raft, &all, &command(1, Some("k"), 7, 1, 5, S)).await;

    v.remove(0).stop().await;
    let leader = v[0]
        .raft
        .wait(WAIT)
        .metrics(|m| m.current_leader.is_some_and(|l| l != 1), "a new leader")
        .await
        .unwrap()
        .current_leader
        .unwrap();
    let leader = &v.iter().find(|x| x.id == leader).unwrap().raft;
    let both: Vec<_> = v.iter().collect();
    // The client resends through another replica, later; then reuses the
    // key for other arguments. A command an hour ahead holds back none
    // committed after it.
    write(leader, &both, &command(2, Some("k"), 7, 2, 9, S)).await;
    write(leader, &both, &command(3, Some("k"), 8, 2, 9, S)).await;
    write(leader, &both, &command(4, None, 0, 2, 10, 3600 * S)).await;
    write(leader, &both, &command(5, None, 0, 2, 11, S)).await;

    let expected = [
        (CommandId([1; 16]), Admitted::Yes),
        (CommandId([2; 16]), Admitted::Duplicate(CommandId([1; 16]))),
        (
            CommandId([3; 16]),
            Admitted::Refused("idempotency_mismatch"),
        ),
        (CommandId([4; 16]), Admitted::Yes),
        (CommandId([5; 16]), Admitted::Yes),
    ];
    let mut indices = Vec::new();
    for voter in &v {
        let mut state = voter.log.get();
        let outcomes = state.take_outcomes();
        let ids: Vec<_> = outcomes.iter().map(|&(_, id, a)| (id, a)).collect();
        assert_eq!(ids, expected, "voter {}", voter.id);
        indices.push(outcomes.iter().map(|o| o.0).collect::<Vec<_>>());
        let due: Vec<_> = state
            .advance(2 * S, |_| false, |_| vec![])
            .into_iter()
            .map(|(_, e)| e.id)
            .collect();
        assert_eq!(due, [CommandId([1; 16]), CommandId([5; 16])]);
        assert_eq!(
            state.advance(3600 * S + 10, |_| false, |_| vec![]).len(),
            1,
            "voter {}",
            voter.id
        );
    }
    assert_eq!(indices[0], indices[1]);
    for voter in v {
        voter.stop().await;
    }
}

// The leader's turn on three voters: it enables the digest every voter
// announces in its Hello, then stamps an immediate command on the first
// tick at or above the floor it takes from E. Every voter admits the
// command at that stamp and holds it in time. Once the pending set is
// full, the next command is refused before it reaches the log. The lead
// comes from the contact timing, which the leader's floor follows whatever
// lead it started with, so the margin M makes room for a loaded host: two
// writes and each voter's apply of both, eight steps of at most one bound
// each. A step that takes longer fails as stuck, never as a late commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_leader_enables_stamps_and_refuses_on_a_full_schedule() {
    use mfdk_replica::entry::{
        Body, CommandId, Envelope, Late, Principal, Receipt, Request, Requested,
    };
    use mfdk_replica::exchange::tai_now;
    use mfdk_replica::leader::{Leader, Refused, Turn};
    use mfdk_replica::stamp::Lead;
    use mfdk_replica::timeline::Commands;
    use mfdk_time::{Harness, IndexMath, Rate};

    let ca = Ca::new();
    let dirs = [(); 3].map(|_| TempDir::new().unwrap());
    let known = BTreeMap::from([("cut".to_string(), [1; 32])]);
    let v = voters_with(&ca, &dirs, || {
        Shared::new(Commands::new(known.clone(), [0; 32], Default::default()))
    })
    .await;
    let timing = Timing {
        m: 8 * WAIT.unwrap().as_nanos() as u64,
        ..TIMING
    };
    let contacts = Contacts::start_at(&v, false, timing).await;
    until("every voter passes", || (1..=3).all(|i| contacts.passes(i))).await;
    for voter in &v {
        contacts
            .of(voter.id)
            .with(|c, now| c.set_processed(Some(now), None));
    }
    let rate = Rate::new(50, 1).unwrap();
    let lead = Lead::new(&Harness, rate, timing.lead_min());
    let mut leader = Leader::new(lead, Default::default());
    let own: Vec<_> = known.clone().into_iter().collect();
    let peers: Vec<_> = [2, 3]
        .map(|p| v[0].endpoint.peer(p).unwrap().digests)
        .to_vec();
    let announced = [&own[..], &peers[0][..], &peers[1][..]];
    let envelope = |id: u8, args: usize, requested| {
        let request = Request {
            key: None,
            principal: Principal::default(),
            name: "cut".into(),
            digest: [1; 32],
            args: vec![0; args],
            requested,
            late: Late::Earliest,
            expires: None,
            preempt: false,
        };
        let receipt = Receipt {
            replica: 1,
            tai: tai_now(),
        };
        Envelope::receive(request, CommandId([id; 16]), receipt).unwrap()
    };
    let turn = async |leader: &mut Leader| -> Turn {
        let m = v[0].raft.metrics().borrow().clone();
        let next = m.last_log_index.unwrap_or(0) + 1;
        let admission = v[0].log.get().admission().clone();
        let turn = contacts.of(1).with(|c, now| {
            leader.turn(
                &Harness,
                c,
                &admission,
                &announced,
                m.current_term,
                next,
                now,
            )
        });
        for entry in &turn.entries {
            let body = entry.encode().unwrap();
            let written = within("the write", v[0].raft.client_write(body)).await;
            let index = written.unwrap().log_id.index;
            leader.written(index, entry, tai_now());
            for voter in &v {
                voter
                    .raft
                    .wait(WAIT)
                    .applied_index_at_least(Some(index), "applied")
                    .await
                    .unwrap();
            }
        }
        turn
    };

    leader
        .receive(envelope(1, 0, Requested::Immediate))
        .unwrap();
    let first = turn(&mut leader).await;
    assert_eq!(
        first.entries[0].body,
        Body::EnableCommands(vec![("cut".into(), [1; 32])])
    );
    let Body::Commands(commands) = &first.entries[1].body else {
        panic!("{first:?}");
    };
    let apply_at = commands[0].1.apply_at;
    let (floor, grain) = (first.entries[1].floor_ns, Harness.time_of(rate, 1));
    assert!(
        apply_at >= floor && apply_at - floor < grain,
        "{apply_at} stamped from {floor}"
    );
    for voter in &v {
        let slots: Vec<_> = voter.log.get().admission().pending().map(|s| s.0).collect();
        assert_eq!(slots, [apply_at], "voter {}", voter.id);
    }
    until("every voter holds it in time", || {
        (1..=3).all(|i| {
            contacts.of(i).with(|c, _| {
                c.known()
                    .iter()
                    .any(|k| k.apply_ns == apply_at && k.held == Held::InTime)
            })
        })
    })
    .await;

    // Far ahead, so E passes none of them while the test runs.
    let ahead = Requested::Absolute(floor + 60_000 * MS);
    for id in 2..6 {
        leader.receive(envelope(id, 56 << 10, ahead)).unwrap();
    }
    let full = turn(&mut leader).await;
    assert_eq!((full.entries.len(), full.refused.len()), (2, 0), "{full:?}");
    leader.receive(envelope(6, 56 << 10, ahead)).unwrap();
    let refused = turn(&mut leader).await;
    assert!(refused.entries.is_empty());
    assert_eq!(
        refused.refused,
        [(CommandId([6; 16]), Refused::ScheduleFull)]
    );
}

// Five voters, so a tail stays uncommitted while two of them store it: 3,
// 4 and 5 are down when the leader 1 appends a command entry, which 1 and
// 2 store. 2 restarts past its apply point and processes a tick before
// the entry commits, then 3 comes back and it commits past its deadline.
// 2's tick lacked the entry, so 2 holds it unresolved like 1, and the
// leader restamps the command rather than letting it stand.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tail_restored_uncommitted_and_committed_after_a_tick_is_decided() {
    use mfdk_replica::entry::{Body, Entry, Verdict};
    use mfdk_replica::exchange::tai_now;
    use mfdk_replica::leader::Leader;
    use mfdk_replica::stamp::Lead;
    use mfdk_replica::timeline::Commands;
    use mfdk_time::{Harness, Rate};

    let ca = Ca::new();
    let dirs = [(); 5].map(|_| TempDir::new().unwrap());
    let known = BTreeMap::from([("cut".to_string(), [1; 32])]);
    let commands = || Shared::new(Commands::new(known.clone(), [0; 32], Default::default()));
    let mut v = voters_with(&ca, &dirs, commands).await;
    let mut contacts = Contacts::start(&v[..2], false).await;
    let enable = Entry {
        e_ns: 0,
        floor_ns: 0,
        body: Body::EnableCommands(vec![("cut".into(), [1; 32])]),
    };
    write(
        &v[0].raft,
        &v.iter().collect::<Vec<_>>(),
        &enable.encode().unwrap(),
    )
    .await;
    let addrs: Vec<_> = v.iter().map(|x| x.addr.clone()).collect();
    for voter in v.drain(2..) {
        voter.stop().await;
    }

    // Its deadline is 50 ms after the stamp, so 1 stores it in time. 3 has
    // to be back within the 3 s the quorum gate leaves 1 without a quorum,
    // or 1's heartbeats stop and nothing replicates to 3.
    let ahead = TIMING.guard() + 50 * MS;
    let tai = tai_now();
    let a = tai + ahead;
    let body = command(1, None, 0, 1, tai, ahead);
    let index = v[0].raft.metrics().borrow().last_log_index.unwrap() + 1;
    let appended = tokio::spawn({
        let (leader, body) = (v[0].raft.clone(), body.clone());
        async move { leader.client_write(body).await.unwrap().log_id }
    });
    v[1].raft
        .wait(WAIT)
        .log_index_at_least(Some(index), "2 stores it")
        .await
        .unwrap();
    v.pop().unwrap().stop().await;
    let past = (a + 10 * MS).saturating_sub(tai_now());
    tokio::time::sleep(Duration::from_nanos(past)).await;
    let restart = async |id: NodeId| {
        let listener = TcpListener::bind(&addrs[id as usize - 1]).await.unwrap();
        let dir = dirs[id as usize - 1].path();
        Voter::start_with(&ca, id, dir, WIRE, Start::Member, listener, commands()).await
    };
    contacts.stop(2);
    let two = restart(2).await;
    contacts.restart(&two);
    for id in [1, 2] {
        contacts.of(id).with(|c, now| {
            assert!(now > a);
            c.set_processed(Some(now), None);
        });
    }
    let term = v[0].raft.metrics().borrow().current_term;
    let e = LogId::new(CommittedLeaderId::new(term, 1), index);
    assert_eq!(contacts.held(2, e), Some(Held::Awaited));

    let three = restart(3).await;
    assert_eq!(appended.await.unwrap(), e);
    until("2 knows its commit", || {
        contacts.held(2, e).is_some_and(|h| h != Held::Awaited)
    })
    .await;
    assert_eq!(contacts.held(2, e), Some(Held::Unresolved));
    let seen = tai_now();
    until("1 hears it from 2", || {
        contacts
            .of(1)
            .with(|c, _| c.heard(2).is_some_and(|(at, _)| at > seen))
    })
    .await;

    let mut leader = Leader::new(
        Lead::new(&Harness, Rate::new(50, 1).unwrap(), LEAD),
        Default::default(),
    );
    let log = [(index, Entry::decode(&body).unwrap())];
    let decided = {
        let state = v[0].log.get();
        contacts
            .of(1)
            .with(|c, now| leader.decide(&Harness, c, &state, &log, |_| vec![], term, now))
    };
    let [decision] = &decided[..] else {
        panic!("{decided:?}");
    };
    let Body::Decide {
        index: of,
        verdicts,
    } = &decision.body
    else {
        panic!("{decision:?}");
    };
    assert_eq!(*of, index);
    assert!(
        matches!(verdicts[..], [Verdict::Restamp { .. }]),
        "{verdicts:?}"
    );
    drop(contacts);
    for voter in v.into_iter().chain([two, three]) {
        voter.stop().await;
    }
}

const JOINER_TIMING: Timing = Timing {
    w: 8 * MS,
    g: 6 * MS,
    d: 10 * MS,
    m: 0,
    cap: 80 * MS,
};

/// Voters 1, 2 and 3 over the command log of an instance of config hash
/// `[1; 32]`, which committed a rank order: snapshotted and purged on the
/// leader, so a joiner can only catch up from the snapshot.
async fn snapshotted(
    ca: &Ca,
    dirs: &[TempDir; 3],
) -> Vec<Voter<Shared<mfdk_replica::timeline::Commands>>> {
    let state = || {
        Shared::new(mfdk_replica::timeline::Commands::new(
            BTreeMap::new(),
            [1; 32],
            Default::default(),
        ))
    };
    let v = voters_with(ca, dirs, state).await;
    let baseline = mfdk_replica::entry::Entry {
        e_ns: 0,
        floor_ns: 0,
        body: mfdk_replica::entry::Body::Baseline {
            order: vec![2, 1, 3],
            key: [0; 32],
            versions: Default::default(),
            apply_ns: 0,
        },
    };
    write(
        &v[0].raft,
        &v.iter().collect::<Vec<_>>(),
        &baseline.encode().unwrap(),
    )
    .await;
    let leader = &v[0].raft;
    leader.trigger().snapshot().await.unwrap();
    let applied = leader.metrics().borrow().last_applied;
    leader
        .wait(WAIT)
        .metrics(|m| m.snapshot == applied, "snapshot")
        .await
        .unwrap();
    leader
        .trigger()
        .purge_log(applied.unwrap().index)
        .await
        .unwrap();
    leader
        .wait(WAIT)
        .metrics(|m| m.purged == applied, "purged")
        .await
        .unwrap();
    v
}

// A joiner of another instance, another `breaking` value, refuses the
// set's snapshot before writing it and exits 78; a joiner of the same
// instance installs it, and its contact core learns the install and takes
// the committed rank order from the installed state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_joiner_takes_the_snapshot_of_its_own_instance_only() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let v = snapshotted(&ca, &dirs).await;
    let leader = &v[0].raft;
    let applied = leader.metrics().borrow().last_applied.unwrap();

    let other_dir = tempfile::tempdir().unwrap();
    let other = Shared::new(mfdk_replica::timeline::Commands::new(
        BTreeMap::new(),
        [2; 32],
        Default::default(),
    ));
    let other = Voter::start_with(
        &ca,
        4,
        other_dir.path(),
        WIRE,
        Start::Joining,
        listener().await,
        other,
    )
    .await;
    leader.add_learner(4, other.node(), false).await.unwrap();
    until("the other instance's joiner refuses", || {
        other.store.exit_code() == Some(78)
    })
    .await;
    assert!(!other_dir.path().join("snapshot").exists());

    let dir = tempfile::tempdir().unwrap();
    let state = Shared::new(mfdk_replica::timeline::Commands::new(
        BTreeMap::new(),
        [1; 32],
        Default::default(),
    ));
    let joiner = Voter::start_with(
        &ca,
        5,
        dir.path(),
        WIRE,
        Start::Joining,
        listener().await,
        state,
    )
    .await;
    let contact = Arc::new(std::sync::Mutex::new(Contact::new(
        5,
        Role::Engine,
        JOINER_TIMING,
    )));
    let installed = Arc::new(std::sync::Mutex::new(Vec::new()));
    joiner.store.observe({
        let (contact, installed) = (contact.clone(), installed.clone());
        move |change| {
            if let mfdk_replica::store::Change::Installed(last) = change {
                installed.lock().unwrap().push(last);
            }
            let now = mfdk_replica::exchange::tai_now();
            contact.lock().unwrap().follow(change, now);
        }
    });
    leader.add_learner(5, joiner.node(), true).await.unwrap();
    joiner
        .raft
        .wait(WAIT)
        .metrics(|m| m.snapshot == Some(applied), "installed")
        .await
        .unwrap();
    assert_eq!(joiner.store.exit_code(), None);
    // The membership entries adding learners 4 and 5 lie above the
    // snapshot and may have committed here already: the install, not the
    // commit index, shows that the snapshot reached the core.
    assert_eq!(*installed.lock().unwrap(), [applied]);
    {
        let mut contact = contact.lock().unwrap();
        assert!(contact.last_committed() >= Some(applied));
        assert_eq!(contact.rank(0), 0, "no order before the restore");
        contact.restore(joiner.log.get().observed());
        assert_eq!(contact.rank(0), 3, "not named: after the three named");
    }
    for voter in v.into_iter().chain([other, joiner]) {
        voter.stop().await;
    }
}

// A voter started from a snapshot answers for the commands admitted
// before it. A keyed command's record rides the snapshot with its key and
// what became of it, so the voter reads it and takes a resend under the
// key as its duplicate. A keyless one still scheduled has a record there
// too, made from the command, and a cancel takes it out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_voter_started_from_a_snapshot_answers_for_earlier_commands() {
    use mfdk_replica::admission::Admitted;
    use mfdk_replica::entry::*;
    use mfdk_replica::timeline::{Commands, Fate};

    const S: u64 = 1_000_000_000;
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| TempDir::new().unwrap());
    let known = BTreeMap::from([("cut".to_string(), [1; 32])]);
    let commands = || Shared::new(Commands::new(known.clone(), [0; 32], Default::default()));
    let v = voters_with(&ca, &dirs, commands).await;
    let all: Vec<_> = v.iter().collect();
    let enable = Body::EnableCommands(vec![("cut".into(), [1; 32])]);
    let enable = Entry {
        e_ns: 0,
        floor_ns: 0,
        body: enable,
    };
    write(&v[0].raft, &all, &enable.encode().unwrap()).await;
    let hour = 3600 * S;
    write(&v[0].raft, &all, &command(1, Some("k1"), 7, 1, 5, S)).await;
    write(&v[0].raft, &all, &command(2, Some("k2"), 7, 1, 6, hour)).await;
    write(&v[0].raft, &all, &command(3, None, 7, 1, 7, hour)).await;
    for voter in &v {
        let applied = voter.log.get().advance(2 * S, |_| false, |_| vec![]);
        assert_eq!(applied.len(), 1, "voter {}", voter.id);
    }
    let leader = &v[0].raft;
    leader.trigger().snapshot().await.unwrap();
    let applied = leader.metrics().borrow().last_applied;
    leader
        .wait(WAIT)
        .metrics(|m| m.snapshot == applied, "snapshot")
        .await
        .unwrap();
    leader
        .trigger()
        .purge_log(applied.unwrap().index)
        .await
        .unwrap();

    let dir = TempDir::new().unwrap();
    let state = Shared::new(Commands::new(known.clone(), [0; 32], Default::default()));
    let joiner = Voter::start_with(
        &ca,
        5,
        dir.path(),
        WIRE,
        Start::Joining,
        listener().await,
        state,
    )
    .await;
    leader.add_learner(5, joiner.node(), true).await.unwrap();
    joiner
        .raft
        .wait(WAIT)
        .metrics(|m| m.snapshot == applied, "installed")
        .await
        .unwrap();
    let id = |i: u8| CommandId([i; 16]);
    {
        let state = joiner.log.get();
        let first = state.record_of(id(1)).expect("the applied keyed command");
        assert_eq!(
            (first.fate, first.key),
            (Some(Fate::Applied), Some("k1".into()))
        );
        let second = state.record_of(id(2)).expect("the scheduled keyed command");
        assert_eq!((second.fate, second.apply_at), (None, 6 + hour));
        let third = state
            .record_of(id(3))
            .expect("the scheduled keyless command");
        assert_eq!((third.fate, third.apply_at), (None, 7 + hour));
    }

    let cancel = Request {
        key: None,
        principal: Principal::default(),
        name: CANCEL.into(),
        digest: [0; 32],
        args: id(3).0.to_vec(),
        requested: Requested::Relative(S),
        late: Late::Earliest,
        expires: None,
        preempt: false,
    };
    let receipt = Receipt {
        replica: 1,
        tai: 3 * S,
    };
    let cancel = Envelope::receive(cancel, id(5), receipt).unwrap();
    let stamp = Stamp {
        apply_at: 4 * S,
        floor: 3 * S,
        lead: 0,
        late_by: 0,
        term: 1,
    };
    let cancel = Entry {
        e_ns: 3 * S,
        floor_ns: 3 * S,
        body: Body::Commands(vec![(cancel, stamp)]),
    };
    let both = [&v[0], &joiner];
    write(leader, &both, &command(4, Some("k2"), 7, 2, 3 * S, hour)).await;
    write(leader, &both, &cancel.encode().unwrap()).await;
    {
        let mut state = joiner.log.get();
        let outcomes: Vec<_> = state
            .take_outcomes()
            .into_iter()
            .map(|o| (o.1, o.2))
            .collect();
        assert!(
            outcomes.contains(&(id(4), Admitted::Duplicate(id(2)))),
            "{outcomes:?}"
        );
        let took =
            |(i, a): &(CommandId, Admitted)| *i == id(5) && matches!(a, Admitted::Cancels(_));
        assert!(outcomes.iter().any(took), "{outcomes:?}");
        state.advance(5 * S, |_| false, |_| vec![]);
        assert_eq!(state.record_of(id(5)).unwrap().fate, Some(Fate::Applied));
        let target = state.record_of(id(3)).expect("kept past its cancel");
        assert_eq!(target.fate, Some(Fate::Refused("cancelled".into())));
        assert_eq!((target.name.as_str(), target.apply_at), ("cut", 7 + hour));
    }
    for voter in v.into_iter().chain([joiner]) {
        voter.stop().await;
    }
}

// The leader departs. It hands leadership over by silence: with its
// election off and nothing appended, its heartbeats stop once a follower
// matches its log, and an election makes another voter the leader. That
// leader stamps the departure, and the departed voter learns its apply
// point committed. Without the silence nobody campaigns while the leader's
// heartbeats arrive. The voter that leads once the set is in contact
// departs: on a loaded runner an election before then can move the
// leadership off voter 1, which started the set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_departing_leader_hands_over_by_silence_and_its_departure_commits() {
    use mfdk_replica::depart::Class;
    use mfdk_replica::leader::Leader;
    use mfdk_replica::stamp::Lead;
    use mfdk_time::{Harness, Rate};

    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let (v, contacts) = three_in_contact(&ca, &dirs, false).await;
    for x in &v {
        contacts
            .of(x.id)
            .with(|c, now| c.set_processed(Some(now), None));
    }
    // The leader of the newest term: one deposed may not know it yet.
    let (mut old, mut term) = (0, 0);
    until("a voter leads", || {
        let leads = v.iter().map(|x| x.raft.metrics().borrow().clone());
        let leads = leads.filter(|m| m.state == ServerState::Leader);
        (old, term) = leads
            .map(|m| (m.id, m.current_term))
            .max_by_key(|l| l.1)
            .unwrap_or((0, 0));
        old != 0
    })
    .await;
    contacts
        .of(old)
        .with(|c, _| c.depart(Some(Class::Roll), true));
    contacts.of(old).hand_over();
    // The leader of the newest term once every voter names it. A voter
    // that granted a leader its vote holds that vote uncommitted, and
    // campaigns again after one election timeout, without the lease, when
    // that leader's first append has not reached it by then: on a loaded
    // runner that takes a second election, before or after another voter
    // names the first leader.
    let (mut new, mut new_term) = (0, 0);
    until("every voter names another leader", || {
        let ms: Vec<_> = v
            .iter()
            .map(|x| x.raft.metrics().borrow().clone())
            .collect();
        let leads = ms.iter().filter(|m| m.state == ServerState::Leader);
        (new, new_term) = leads
            .map(|m| (m.id, m.current_term))
            .max_by_key(|l| l.1)
            .unwrap_or((0, 0));
        new != old && ms.iter().all(|m| m.current_leader == Some(new))
    })
    .await;
    assert!(new_term > term, "{new_term} after {term}");

    let mut leader = Leader::new(
        Lead::new(&Harness, Rate::new(50, 1).unwrap(), LEAD),
        Default::default(),
    );
    let mut entries = Vec::new();
    until("the departure is granted", || {
        contacts.of(new).with(|c, now| {
            c.set_processed(Some(now), None);
            entries = leader.depart(&Harness, c, &[], new_term, now);
        });
        !entries.is_empty()
    })
    .await;
    let [entry] = &entries[..] else {
        panic!("{entries:?}");
    };
    // On a loaded runner the leadership can move on before the write: it
    // follows to the voter named as the leader. The departed voter is not
    // that one, its election being off.
    let (body, mut to) = (entry.encode().unwrap(), new);
    let departure = async {
        while let Err(e) = v[to as usize - 1].raft.client_write(body.clone()).await {
            let forward = e.forward_to_leader::<Member>();
            to = forward
                .unwrap_or_else(|| panic!("{e}"))
                .leader_id
                .unwrap_or(to);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    within("the departure is written", departure).await;
    until("the departed voter knows its departure committed", || {
        contacts.of(old).with(|c, _| c.departure()) == Some((entry.floor_ns, true))
    })
    .await;
    let state = v[old as usize - 1].raft.metrics().borrow().state;
    assert_ne!(state, ServerState::Leader);
}

// Engines 1 and 2 diverged while 3 commits, and 3 waits longest for a
// leader: openraft draws that timeout once per process, so the same voter
// wins each race. A diverged leader hands over by silence and stamps no
// `Departure`. If the two only handed the lead to each other, neither
// would ever leave to take 3's state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_diverged_engines_hand_the_lead_to_the_one_that_commits() {
    use mfdk_replica::depart::Class;

    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let v = three_at(&ca, &dirs, |id| {
        let (min, max) = if id == 3 { (600, 610) } else { (300, 310) };
        openraft::Config {
            election_timeout_min: min,
            election_timeout_max: max,
            ..mfdk_replica::config()
        }
    })
    .await;
    let contacts = Contacts::start(&v, false).await;
    until("every voter passes", || (1..=3).all(|i| contacts.passes(i))).await;
    for x in &v {
        contacts.of(x.id).with(|c, now| {
            c.set_identity([0; 32], Default::default(), [0; 32]);
            c.set_built(true, false);
            c.set_processed(Some(now), None);
        });
    }
    until("every engine hears one that commits", || {
        (1..=3).all(|i| contacts.of(i).with(|c, now| c.committing_donor(now)))
    })
    .await;
    for id in [1, 2] {
        contacts.of(id).with(|c, _| c.diverge());
    }
    let (mut led, mut asked) = (Vec::new(), Vec::new());
    let deadline = std::time::Instant::now() + WAIT.unwrap();
    while asked.is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "no resync granted, (term, leader): {led:?}"
        );
        for x in &v {
            let m = x.raft.metrics().borrow().clone();
            let term = (m.current_term, x.id);
            if m.state == ServerState::Leader && led.last() != Some(&term) {
                led.push(term);
            }
            if m.state == ServerState::Leader && contacts.of(x.id).may_lead() {
                asked = contacts.of(x.id).with(|c, now| c.grant(now, &[]));
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(led.last().map(|l| l.1), Some(3), "{led:?}");
    assert_eq!(asked, [(1, Class::Resync)]);
}

/// Two engines that commit, 1 and 2, and a witness, 3, each at the timing
/// `config` gives, once `first` leads. The elections of the others are off.
async fn two_and_witness(
    ca: &Ca,
    dirs: &[TempDir; 3],
    config: impl Fn(NodeId) -> openraft::Config,
    first: NodeId,
) -> (Vec<Voter>, Contacts) {
    let mut v = three_at(ca, dirs, config).await;
    v[2].role = Role::Witness;
    let contacts = Contacts::start(&v, false).await;
    until("every voter passes", || (1..=3).all(|i| contacts.passes(i))).await;
    for x in &v[..2] {
        contacts.of(x.id).with(|c, now| {
            c.set_identity([0; 32], Default::default(), [0; 32]);
            c.set_built(true, false);
            c.set_processed(Some(now), None);
        });
    }
    until("engine 1 hears one that commits", || {
        contacts.of(1).with(|c, now| c.committing_donor(now))
    })
    .await;
    for x in v.iter().filter(|x| x.id != first) {
        x.raft.runtime_config().elect(false);
    }
    until("the first leads", || {
        let leads = leading(&v[first as usize - 1]);
        if !leads {
            let raft = v[first as usize - 1].raft.clone();
            tokio::spawn(async move { raft.trigger().elect().await });
        }
        leads
    })
    .await;
    (v, contacts)
}

fn leading(voter: &Voter) -> bool {
    voter.raft.metrics().borrow().state == ServerState::Leader
}

// Two engines and a witness, 3. Engine 2 departs and engine 1 diverged, so
// 2's state is the only sound one, and the witness leads. The witness stamps
// no `Departure`, so 2 has to lead and pass 1's resync, also where its
// election went off as it led before and handed over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_witness_hands_the_lead_to_a_departing_engine_beside_a_diverged_one() {
    use mfdk_replica::depart::Class;

    for led_before in [false, true] {
        let ca = Ca::new();
        let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
        let (v, contacts) = two_and_witness(&ca, &dirs, |_| mfdk_replica::config(), 3).await;
        (contacts.of(2)).with(|c, _| c.depart(Some(Class::Roll), true));
        match led_before {
            true => contacts.of(2).hand_over(),
            false => v[1].raft.runtime_config().elect(true),
        }
        contacts.of(1).with(|c, _| c.diverge());
        let mut asked = Vec::new();
        until("engine 2 leads and grants the resync", || {
            contacts
                .of(2)
                .with(|c, now| c.set_processed(Some(now), None));
            if leading(&v[1]) && contacts.of(2).may_lead() {
                asked = contacts.of(2).with(|c, now| c.grant(now, &[]));
            }
            !asked.is_empty()
        })
        .await;
        assert_eq!(asked, [(1, Class::Resync)], "led before: {led_before}");
        for voter in v {
            voter.stop().await;
        }
    }
}

// As above, but engine 1 is gone. Only an engine that leads swaps its
// replacement in, so 2 has to lead, its election off since it handed over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_witness_hands_the_lead_to_a_departing_engine_whose_peer_is_gone() {
    use mfdk_replica::depart::Class;

    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let (mut v, contacts) = two_and_witness(&ca, &dirs, |_| mfdk_replica::config(), 3).await;
    contacts.of(1).quiet();
    v.remove(0).stop().await;
    until("engine 2 holds engine 1 silent", || {
        contacts.of(2).with(|c, now| c.silent(1, now))
    })
    .await;
    (contacts.of(2)).with(|c, _| c.depart(Some(Class::Roll), true));
    contacts.of(2).hand_over();
    until("engine 2 leads", || {
        leading(&v[0]) && contacts.of(2).may_lead()
    })
    .await;
    for voter in v {
        voter.stop().await;
    }
}

// Engine 2 leads, departs in a roll and hands over to engine 1, by way of the
// witness, whose timeout is shorter. Its own is the shortest, so it would win
// the lead back from the witness were its election on. 2 hears of a commit its
// log lacks all the while, as it does for a moment after each entry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_departing_engine_never_wins_the_lead_back_in_a_roll() {
    use mfdk_replica::depart::Class;

    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let config = |id: NodeId| {
        let min = [550, 310, 400][id as usize - 1];
        openraft::Config {
            election_timeout_min: min,
            election_timeout_max: min + 5,
            ..mfdk_replica::config()
        }
    };
    let (v, contacts) = two_and_witness(&ca, &dirs, config, 2).await;
    for x in &v {
        x.raft.runtime_config().elect(true);
    }
    let ahead = LogId::new(CommittedLeaderId::new(1_000, 1), 1_000);
    contacts.of(1).with(|c, _| c.note_commit(ahead));
    until("engine 2 hears of the commit", || {
        contacts.of(2).with(|c, _| c.known_commit()) == Some(ahead)
    })
    .await;
    (contacts.of(2)).with(|c, _| c.depart(Some(Class::Roll), true));
    contacts.of(2).hand_over();
    let mut led = Vec::new();
    until("engine 1 leads", || {
        for x in v.iter().filter(|x| leading(x)) {
            let term = x.raft.metrics().borrow().current_term;
            if !led.contains(&(term, x.id)) {
                led.push((term, x.id));
            }
        }
        led.iter().any(|l| l.1 == 1) || led.iter().filter(|l| l.1 == 2).count() > 1
    })
    .await;
    assert_eq!(led.iter().filter(|l| l.1 == 2).count(), 1, "{led:?}");
    for voter in v {
        voter.stop().await;
    }
}

// Engine 3 goes quiet at once after it learned the class of its departure.
// Its last report still tells it: the others would otherwise wait at the gate
// for a class it never sends again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_engine_that_goes_quiet_tells_what_it_learned_last() {
    use mfdk_replica::depart::Class;

    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let v = three(&ca, &dirs).await;
    let contacts = Contacts::start(&v, false).await;
    until("every voter passes", || (1..=3).all(|i| contacts.passes(i))).await;
    for id in [1, 2] {
        let unknown = Some(Class::Unknown);
        contacts.of(id).with(|c, _| c.depart(unknown, true));
    }
    let all = |by| contacts.of(by).with(|c, _| c.all_departing(true));
    assert!(!all(1) && !all(2));
    (contacts.of(3)).with(|c, _| c.depart(Some(Class::AllDeparting), false));
    contacts.of(3).quiet();
    until("the others know its class", || all(1) && all(2)).await;
}

// Engine 3 left: it decides no tick any more, but its process and its log run
// on for a while. The others hold it silent at once, so a tick they hold does
// not wait for its process to end, and it still hears them and follows the log.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_engine_that_went_quiet_is_held_silent_while_its_process_runs_on() {
    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let v = three(&ca, &dirs).await;
    let contacts = Contacts::start(&v, false).await;
    until("every voter passes", || (1..=3).all(|i| contacts.passes(i))).await;
    let silent = |by, of| contacts.of(by).with(|c, now| c.silent(of, now));
    assert!(!silent(1, 3) && !silent(2, 3));
    contacts.of(3).quiet();
    until("the others hold it silent", || silent(1, 3) && silent(2, 3)).await;
    until("the others pass without it", || {
        contacts.passes(1) && contacts.passes(2)
    })
    .await;
    assert!(!silent(3, 1) && !silent(3, 2), "it hears them");
    write(&v[0].raft, &[&v[0], &v[1], &v[2]], b"on").await;
}

// Voters 1 and 2 depart, 1 leading, and 3 is the sole successor. 2's
// election is off, as after it led and handed over in turn. Once 1 is
// silent, 3 goes away; 1 holds it silent and appends with 2. 3 comes back
// on an address nobody dials and loses a campaign on its older log, at a
// newer term. Back on its own address, that term deposes 1, and its log
// keeps it from winning. 1 has its election back, so a leader emerges and
// 3 catches up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_sole_successor_does_not_leave_the_set_without_a_leader() {
    use mfdk_replica::depart::Class;

    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let (mut v, mut contacts) = three_in_contact(&ca, &dirs, true).await;
    for id in [1, 2] {
        contacts
            .of(id)
            .with(|c, _| c.depart(Some(Class::Roll), true));
    }
    v[1].raft.runtime_config().elect(false);
    contacts.of(1).hand_over();
    v[0].raft
        .wait(WAIT)
        .metrics(
            |m| m.millis_since_quorum_ack.is_some_and(|ms| ms > 500),
            "1 is silent",
        )
        .await
        .unwrap();

    let three_ = v.pop().unwrap();
    let addr = three_.addr.clone();
    three_.stop().await;
    contacts.stop(3);
    for other in [1, 2] {
        contacts.cut(3, other, true);
        contacts.cut(other, 3, true);
    }
    until("1 holds 3 silent", || {
        contacts.of(1).with(|c, now| !c.has_successor(now))
    })
    .await;
    let b = v[0].raft.client_write(b"b".to_vec()).await.unwrap().log_id;
    let term = v[0].raft.metrics().borrow().current_term;

    let away = Voter::start(
        &ca,
        3,
        dirs[2].path(),
        WIRE,
        Start::Member,
        listener().await,
    )
    .await;
    away.raft.trigger().elect().await.unwrap();
    away.raft
        .wait(WAIT)
        .metrics(|m| m.current_term > term, "3 campaigned")
        .await
        .unwrap();
    away.stop().await;
    let back = Voter::start(
        &ca,
        3,
        dirs[2].path(),
        WIRE,
        Start::Member,
        TcpListener::bind(&addr).await.unwrap(),
    )
    .await;
    v.push(back);
    contacts.restart(&v[2]);
    for other in [1, 2] {
        contacts.cut(3, other, false);
        contacts.cut(other, 3, false);
    }
    v[0].raft
        .wait(WAIT)
        .metrics(|m| m.state != ServerState::Leader, "3 deposes 1")
        .await
        .unwrap();
    v[2].raft
        .wait(Some(Duration::from_secs(60)))
        .applied_index_at_least(Some(b.index), "3 caught up")
        .await
        .unwrap();
    assert_eq!(v[2].log.bodies(), [b"a", b"b"]);
}

// Voter 2 asks to roll, and the gate passes it. Then the links between 1,
// the leader, and 3 are cut: rolling 2 would leave 1 and 3 without a
// majority each, so the gate passes nothing until the links heal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_departure_gate_holds_a_roll_while_a_voter_is_out_of_contact() {
    use mfdk_replica::depart::Class;

    let ca = Ca::new();
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let (_v, contacts) = three_in_contact(&ca, &dirs, true).await;
    contacts
        .of(2)
        .with(|c, _| c.depart(Some(Class::Roll), true));
    until("the gate passes the roll", || {
        contacts.of(1).with(|c, now| c.grant(now, &[])) == [(2, Class::Roll)]
    })
    .await;
    contacts.cut(1, 3, true);
    contacts.cut(3, 1, true);
    until("3 is out of contact", || {
        contacts.of(1).with(|c, now| !c.in_contact(3, now))
    })
    .await;
    for _ in 0..20 {
        assert_eq!(contacts.of(1).with(|c, now| c.grant(now, &[])), []);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    contacts.cut(1, 3, false);
    contacts.cut(3, 1, false);
    until("the gate passes the roll", || {
        contacts.of(1).with(|c, now| c.grant(now, &[])) == [(2, Class::Roll)]
    })
    .await;
}

mod two_plus_w {
    use super::*;
    use mfdk_replica::depart::Class;
    use mfdk_replica::entry::{Body, Entry};
    use mfdk_replica::exchange::tai_now;
    use mfdk_replica::timeline::Commands;
    use mfdk_replica::witness::{Params, Peer, SLOT, TURN, Witness};

    /// Applies the witness's rules every [`TURN`] until one returns the
    /// error the witness exits with.
    async fn run(w: &mut Witness) -> Error {
        loop {
            if let Err(e) = w.turn(tai_now()).await {
                return e;
            }
            tokio::time::sleep(TURN).await;
        }
    }

    fn draw() -> mfdk_replica::store::Identity {
        mfdk_replica::store::Identity {
            incarnation: tai_now(),
            seq: tai_now(),
        }
    }

    fn bind() -> (std::net::TcpListener, String) {
        let l = std::net::TcpListener::bind(port::free()).unwrap();
        let addr = l.local_addr().unwrap().to_string();
        (l, addr)
    }

    /// Engines 1 and 2 and a witness, in contact. 1 starts the set and
    /// adds 2 and the witness, as the bootstrap slot does.
    struct Set<S = Log> {
        engines: Vec<Voter<S>>,
        witness: Witness,
        exchanges: Vec<Option<Exchange>>,
        /// Engine 1's, engine 2's and the witness's contact address.
        contact: [String; 3],
    }

    /// The seat of engine `k`, 1 or 2: slot `k - 1` of the set.
    fn seat_of(k: NodeId) -> Seat {
        Seat {
            cluster: "set".into(),
            slot: (k - 1).to_string(),
            incarnation: 1,
        }
    }

    /// The node id of engine `k`.
    fn engine(k: NodeId) -> NodeId {
        node_id("set", &(k - 1).to_string(), 1)
    }

    /// Engines 1 and 2, seated, formed into a set as [`voters_with`] does.
    async fn seated_engines<S: State + Clone>(
        ca: &Ca,
        dirs: &[TempDir; 2],
        state: impl Fn() -> S,
    ) -> Vec<Voter<S>> {
        let mut v = Vec::new();
        for (k, dir) in (1..).zip(dirs) {
            let start = if k == 1 {
                Start::Member
            } else {
                Start::Joining
            };
            let l = listener().await;
            let seat = seat_of(k);
            v.push(
                Voter::seated_with(ca, seat, WIRE, dir.path(), start, l, state(), config()).await,
            );
        }
        form(&v).await;
        v
    }

    async fn witness(ca: &Ca, dir: &TempDir, contact: &[String; 3]) -> (Witness, String) {
        let (listener, addr) = bind();
        let (acceptor, connector) = ca.peer("set", "w", pki::REISSUE_EVERY);
        let peers = (1..=2)
            .map(|k| Peer {
                slot: seat_of(k).slot,
                contact: contact[k as usize - 1].clone(),
            })
            .collect();
        let params = Params {
            cluster: "set".into(),
            store: dir.path().into(),
            peers,
            listener,
            contact: std::net::TcpListener::bind(&contact[2])
                .expect("the witness's contact address"),
            acceptor,
            connector,
            timing: TIMING,
            draw,
        };
        drop(common::reopened(dir.path()));
        (Witness::start(params).await.unwrap(), addr)
    }

    async fn set(ca: &Ca, dirs: &[TempDir; 3]) -> Set {
        set_with(ca, dirs, Log::default, config).await
    }

    /// A state that keeps nothing, so a long log costs no snapshot bytes.
    #[derive(Clone, Default)]
    struct Nothing;

    impl State for Nothing {
        fn apply(&mut self, _: LogId<NodeId>, _: Option<&[u8]>) -> Result<(), Error> {
            Ok(())
        }

        fn encode(&self) -> Vec<u8> {
            Vec::new()
        }

        fn decode(&mut self, _: &[u8]) -> Result<(), Error> {
            Ok(())
        }
    }

    /// The set of [`set`], each engine's state from `state`, its timing from
    /// `timing`; the witness runs at the shared default timing.
    async fn set_with<S: State + Clone>(
        ca: &Ca,
        dirs: &[TempDir; 3],
        state: impl Fn() -> S,
        timing: fn() -> openraft::Config,
    ) -> Set<S> {
        let listeners = [bind(), bind(), bind()];
        let contact = listeners.each_ref().map(|(_, a)| a.clone());
        let [(c1, _), (c2, _), (cw, _)] = listeners;
        drop(cw);
        let (l1, l2) = (listener().await, listener().await);
        let (d1, d2) = (dirs[0].path(), dirs[1].path());
        let e1 = Voter::seated_with(
            ca,
            seat_of(1),
            WIRE,
            d1,
            Start::Member,
            l1,
            state(),
            timing(),
        );
        let e1 = e1.await;
        let e2 = Voter::seated_with(
            ca,
            seat_of(2),
            WIRE,
            d2,
            Start::Joining,
            l2,
            state(),
            timing(),
        );
        let e2 = e2.await;
        let (mut w, waddr) = witness(ca, &dirs[2], &contact).await;
        e1.endpoint.epochs().try_start(1).unwrap();
        e1.raft
            .initialize(BTreeMap::from([(e1.id, e1.node())]))
            .await
            .unwrap();
        e1.raft
            .wait(WAIT)
            .state(ServerState::Leader, "1 leads")
            .await
            .unwrap();
        e1.raft.add_learner(e2.id, e2.node(), true).await.unwrap();
        let node = Member {
            addr: waddr,
            ..Default::default()
        };
        // Exercise a first turn before the witness has a log.
        assert!(!w.turn(tai_now()).await.unwrap());
        e1.raft.add_learner(w.id, node, true).await.unwrap();
        e1.raft
            .change_membership(BTreeSet::from([e1.id, e2.id, w.id]), false)
            .await
            .unwrap();
        // The engines can commit membership before the witness sees it.
        // Its next turn must publish the group before contact can count.
        w.raft
            .wait(WAIT)
            .metrics(
                |m| m.membership_config.log_id().is_some(),
                "the witness received a configuration",
            )
            .await
            .unwrap();
        w.turn(tai_now()).await.unwrap();

        let peers = |me: usize| {
            (0..3)
                .filter(|&i| i != me)
                .map(|i| {
                    let slot = [seat_of(1).slot, seat_of(2).slot, SLOT.to_owned()];
                    (slot[i].clone(), contact[i].clone())
                })
                .collect::<Vec<_>>()
        };
        let exchanges = vec![
            Some(exchange(&e1, TIMING, peers(0), c1)),
            Some(exchange(&e2, TIMING, peers(1), c2)),
        ];
        Set {
            engines: vec![e1, e2],
            witness: w,
            exchanges,
            contact,
        }
    }

    impl<S: State + Clone> Set<S> {
        fn of(&self, engine: NodeId) -> &Exchange {
            self.exchanges[engine as usize - 1].as_ref().unwrap()
        }

        /// Stops engine `k`: its log, its sends and its contact exchange.
        async fn stop(&mut self, k: NodeId) -> String {
            let exchange = self.exchanges[k as usize - 1].take();
            drop_within("an exchange stops", exchange).await;
            let e = self
                .engines
                .remove(self.engines.iter().position(|e| e.id == engine(k)).unwrap());
            let (addr, tls) = (e.addr.clone(), e.tls.1.clone());
            e.stop().await;
            // openraft's shutdown leaves a snapshot send in flight running,
            // where a process's exit ends it: it would reach a peer that
            // restarts on its address. Every send holds the connector.
            until("the engine's sends end", || {
                Arc::strong_count(tls.config()) == 1
            })
            .await;
            addr
        }

        async fn in_contact(&self) {
            let w = self.witness.id;
            until("every voter in contact", || {
                self.of(1)
                    .with(|c, now| c.majority_contact(now) && c.in_contact(w, now))
                    && self
                        .witness
                        .exchange
                        .with(|c, now| c.in_contact(engine(2), now))
            })
            .await;
        }
    }

    // At 2 + W the witness is the third voter: with engine 2 gone, engine
    // 1 commits on the witness's vote alone. The witness applies every
    // entry, yet its snapshot holds the timing in force and no state.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_witness_votes_and_its_snapshot_holds_no_state() {
        let ca = Ca::new();
        let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
        let mut s = set(&ca, &dirs).await;
        write(
            &s.engines[0].raft,
            &s.engines.iter().collect::<Vec<_>>(),
            b"state-a",
        )
        .await;
        s.stop(2).await;
        let b = s.engines[0]
            .raft
            .client_write(b"state-b".to_vec())
            .await
            .expect("1 commits with the witness's vote")
            .log_id;
        let w = &s.witness;
        w.raft
            .wait(WAIT)
            .applied_index_at_least(Some(b.index), "the witness applied b")
            .await
            .unwrap();
        w.raft.trigger().snapshot().await.unwrap();
        until("the witness snapshotted", || {
            w.store.snapshot_index() == Some(b.index)
        })
        .await;
        let snapshot = std::fs::read(dirs[2].path().join("snapshot")).unwrap();
        let holds = |what: &[u8]| snapshot.windows(what.len()).any(|x| x == what);
        assert!(!holds(b"state-"), "the witness's snapshot holds no state");
    }

    // The witness leads once engine 1 is gone and engine 2 does not
    // campaign. It hands over by silence: with engine 2 caught up, its
    // heartbeats stop, so engine 2 wins the next election. Without the
    // silence the witness's heartbeats hold engine 2 off. The engines run
    // at the witness's timing, as every voter does in a set, so the
    // silence's bound covers engine 2's campaign.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_witness_leads_and_hands_over_by_silence() {
        let ca = Ca::new();
        let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
        let mut s = set_with(&ca, &dirs, Log::default, mfdk_replica::config).await;
        write(
            &s.engines[0].raft,
            &s.engines.iter().collect::<Vec<_>>(),
            b"a",
        )
        .await;
        s.in_contact().await;
        s.engines[1].raft.runtime_config().elect(false);
        s.stop(1).await;
        s.witness
            .raft
            .wait(WAIT)
            .state(ServerState::Leader, "the witness leads")
            .await
            .unwrap();
        s.engines[0].raft.runtime_config().elect(true);
        s.engines[0]
            .raft
            .wait(WAIT)
            .state(ServerState::Leader, "engine 2 leads")
            .await
            .unwrap();
        // The witness answers engine 2's vote before it publishes its metrics.
        s.witness
            .raft
            .wait(WAIT)
            .metrics(|m| m.state != ServerState::Leader, "the witness follows")
            .await
            .unwrap();
    }

    // Both engines depart, so none may take the witness's leadership over.
    // It judges engine 2's clock, 3 s off, out, and clears it once the
    // clock is back: its own turn enters both verdicts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_leading_witness_judges_a_clock_out_and_clears_it() {
        if let Some(log) = logged("two_plus_w::a_leading_witness_judges_a_clock_out_and_clears_it")
        {
            let verdict = log.of("clock.verdict").swap_remove(0);
            let ns = |name: &str| verdict[name].as_i64().unwrap();
            let (voter, off, bound) = (engine(2), ns("offset_ns"), ns("bound_ns"));
            assert!(off > bound, "{verdict}");
            let msg = format!(
                "voter {voter}: clock judged out, {off} ns off the median, bound {bound} ns"
            );
            let out = serde_json::json!({
                "msg": msg, "voter": voter.to_string(), "out": true, "offset_ns": off, "bound_ns": bound,
            });
            assert_eq!(verdict, out);
            return;
        }
        use mfdk_replica::entry::{Body, Entry};
        use std::sync::atomic::{AtomicU64, Ordering};

        static AHEAD: AtomicU64 = AtomicU64::new(3_000 * MS);
        fn ahead() -> u64 {
            tai_now() + AHEAD.load(Ordering::Relaxed)
        }

        let ca = Ca::new();
        let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
        let mut s = set_with(&ca, &dirs, Log::default, mfdk_replica::config).await;
        let timing = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::Timing {
                timing: TIMING,
                apply_ns: tai_now(),
            },
        };
        let engines = s.engines.iter().collect::<Vec<_>>();
        write(&s.engines[0].raft, &engines, &timing.encode().unwrap()).await;
        s.in_contact().await;
        let exchange = s.exchanges[1].take();
        drop_within("an exchange stops", exchange).await;
        let peers = vec![
            (seat_of(1).slot, s.contact[0].clone()),
            (SLOT.to_owned(), s.contact[2].clone()),
        ];
        let listener = std::net::TcpListener::bind(&s.contact[1]).unwrap();
        s.exchanges[1] = Some(exchange_on(ahead, &s.engines[1], TIMING, peers, listener));
        for k in 0..2 {
            s.of(k + 1).with(|c, _| c.depart(Some(Class::Roll), true));
            s.engines[k as usize].raft.runtime_config().elect(false);
        }
        // Engine 1's log stops while its contact goes on.
        s.engines[0].raft.shutdown().await.unwrap();
        s.witness
            .raft
            .wait(WAIT)
            .state(ServerState::Leader, "the witness leads")
            .await
            .unwrap();

        let off = engine(2);
        for out in [BTreeSet::from([off]), BTreeSet::new()] {
            let judged = async {
                while s.witness.timings.observed().clock_out != out {
                    s.witness.turn(tai_now()).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            within_for(2 * WAIT.unwrap(), "the verdict commits", judged).await;
            AHEAD.store(0, Ordering::Relaxed);
            s.of(2).with(|c, now| c.clock_step(now));
        }
    }

    // Engine 2 and the witness both ask to roll. The gate passes the
    // witness first, whose replacement needs only the log, although
    // engine 2's id is the lower.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_departure_gate_passes_the_witness_first() {
        let ca = Ca::new();
        let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
        let s = set(&ca, &dirs).await;
        s.in_contact().await;
        let roll = |c: &mut Contact, _| c.depart(Some(Class::Roll), true);
        s.of(2).with(roll);
        s.witness.exchange.with(roll);
        let w = s.witness.id;
        assert!(w > 2);
        until("the gate passes the witness", || {
            s.of(1).with(|c, now| c.grant(now, &[])) == [(w, Class::Roll)]
        })
        .await;
    }

    // Engine 2 is gone while the log grows past the witness's cap, so the
    // witness purges to engine 1's snapshot alone. Then engine 1 is gone
    // and engine 2 comes back below the witness's log start. The witness
    // leads and cannot send it the state: it empties its store, exits 70
    // with log_stranded, and starts again as a fresh incarnation. Every
    // step is bounded and named, teardown included. Exchanges and
    // witnesses, whose drop joins threads, are stopped on threads of their
    // own, and the set is held in a guard that hands it to one when the
    // test fails: a step that does not end fails the test and says which.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stranded_witness_empties_its_store_and_starts_a_fresh_incarnation() {
        use mfdk_replica::witness::LOG_CAP;

        let ca = Ca::new();
        let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
        let set = within("the set forms", set_with(&ca, &dirs, || Nothing, config)).await;
        let mut s = Detached::new(set);
        let e1 = &s.engines[0];
        tokio::spawn({
            let (store, raft) = (e1.store.clone(), e1.raft.clone());
            async move { store.snapshot_when_due(raft).await }
        });
        let engines = s.engines.iter().collect::<Vec<_>>();
        within("the first write", write(&e1.raft, &engines, b"a")).await;
        let e2_addr = within("engine 2 stops", s.stop(2)).await;

        // Engine 1 leads every write past the cap: the witness, which a
        // loaded runner can leave without a heartbeat past its election
        // timeout, calls no election until engine 1 is gone.
        s.witness.raft.runtime_config().elect(false);
        let purge = async {
            let body = vec![7; 100 << 10];
            let mut i = 0;
            while s.witness.store.purged().is_none_or(|p| p.index < 10) {
                i += 1;
                assert!(i < 400, "the witness never purged");
                let write = s.engines[0].raft.client_write(body.clone());
                within("a write past the cap", write).await.unwrap();
                within("a witness turn", s.witness.turn(tai_now()))
                    .await
                    .unwrap();
            }
        };
        within_for(4 * WAIT.unwrap(), "the witness purges", purge).await;
        assert!(s.witness.store.bytes() < LOG_CAP + (1 << 20));
        let old = s.witness.id;

        within("engine 1 stops", s.stop(1)).await;
        // The witness leads once engine 1 is gone.
        s.witness.raft.runtime_config().elect(true);
        let l2 = within("engine 2 binds", TcpListener::bind(&e2_addr))
            .await
            .unwrap();
        let start = Voter::seated_with(
            &ca,
            seat_of(2),
            WIRE,
            dirs[1].path(),
            Start::Member,
            l2,
            Nothing,
            config(),
        );
        let e2 = within("engine 2 starts", start).await;
        e2.raft.runtime_config().elect(false);
        let peers = vec![
            (seat_of(1).slot, s.contact[0].clone()),
            (SLOT.to_owned(), s.contact[2].clone()),
        ];
        let c2 = std::net::TcpListener::bind(&s.contact[1]).unwrap();
        s.exchanges[1] = Some(exchange(&e2, TIMING, peers, c2));
        s.engines.push(e2);

        // The witness strands once it leads, after an election timeout,
        // with engine 1 silent and engine 2 in contact and needing a
        // snapshot. That gets twice the bound, for a loaded runner.
        let exits = run(&mut s.witness);
        let err = within_for(2 * WAIT.unwrap(), "the witness exits", exits).await;
        assert!(matches!(err, Error::LogStranded), "{err}");
        assert_eq!(err.exit_code(), 70);
        assert!(s.witness.store.is_empty());
        let Set {
            engines,
            witness: stranded,
            exchanges,
            contact,
        } = s.into_inner();
        let exchanges = Detached::new(exchanges);
        stop_witness("the stranded witness stops", stranded).await;

        let start = witness(&ca, &dirs[2], &contact);
        let again = Detached::new(within("a fresh incarnation starts", start).await.0);
        assert_ne!(again.id, old, "a fresh incarnation");
        stop_witness("the fresh incarnation stops", again.into_inner()).await;
        for e in engines {
            within(&format!("engine {} stops", e.id), e.stop()).await;
        }
        drop_within("the exchanges stop", exchanges.into_inner()).await;
    }

    /// Stops witness `w` on a thread of its own within [`WAIT`], as
    /// [`drop_within`] drops: its stop drops its exchange, which joins
    /// threads.
    async fn stop_witness(what: &str, w: Witness) {
        let runtime = tokio::runtime::Handle::current();
        let (stopped, done) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            runtime.block_on(w.stop());
            let _ = stopped.send(());
        });
        within(what, done).await.expect(what);
    }

    /// A timing entry that applies from the start.
    fn timing(timing: Timing) -> Vec<u8> {
        let change = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::Timing {
                timing,
                apply_ns: 1,
            },
        };
        change.encode().unwrap()
    }

    /// Writes a timing entry and turns the witness's rules until it is
    /// ready.
    async fn ready(s: &mut Set) {
        let engines = s.engines.iter().collect::<Vec<_>>();
        write(&s.engines[0].raft, &engines, &timing(TIMING)).await;
        let mut turns = 0;
        while !s.witness.turn(tai_now()).await.unwrap() {
            turns += 1;
            assert!(turns < 500, "the witness never turned ready");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The voter of slot 7, of a wire version the witness does not speak, leads a set
    /// of its own and adds the witness at `addr` as a learner. Returns
    /// once the witness's `Hello` refused it.
    async fn refuser(ca: &Ca, dir: &TempDir, witness: NodeId, addr: String) -> Voter {
        let later = Wire {
            min: WIRE.max + 1,
            max: WIRE.max + 2,
        };
        let l = listener().await;
        let seat = Seat {
            cluster: "set".into(),
            slot: "7".into(),
            incarnation: 1,
        };
        let v = Voter::seated_with(
            ca,
            seat,
            later,
            dir.path(),
            Start::Member,
            l,
            Log::default(),
            config(),
        );
        let mut v = v.await;
        v.raft.initialize(BTreeSet::from([v.id])).await.unwrap();
        v.raft
            .wait(WAIT)
            .state(ServerState::Leader, "slot 7 leads")
            .await
            .unwrap();
        let node = Member {
            addr,
            ..Default::default()
        };
        v.raft.add_learner(witness, node, false).await.unwrap();
        assert_eq!(refused(&mut v.refusals).await.peer, witness);
        v
    }

    // The witness turns ready once joined: its log holds the commit it
    // knows of, a timing entry gives it the values in force and its clock
    // is verified. Out of majority contact it stays ready for
    // T_UNREADY_NS, then turns unready.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_witness_turns_ready_once_joined_and_unready_after_its_grace() {
        use mfdk_replica::witness::T_UNREADY_NS;

        let ca = Ca::new();
        let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
        let mut s = set(&ca, &dirs).await;
        s.in_contact().await;
        assert!(!s.witness.turn(tai_now()).await.unwrap(), "no timing known");
        ready(&mut s).await;

        s.stop(1).await;
        s.stop(2).await;
        until("the witness is out of majority contact", || {
            !s.witness.exchange.with(|c, now| c.majority_contact(now))
        })
        .await;
        let t = tai_now();
        assert!(s.witness.turn(t).await.unwrap(), "ready within its grace");
        assert!(!s.witness.turn(t + T_UNREADY_NS).await.unwrap());
    }

    // A witness whose measurements require a longer w than the one in force
    // stays ready past T_UNREADY_NS: an upgrade is not refused for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_late_witness_in_contact_stays_ready() {
        use mfdk_replica::witness::T_UNREADY_NS;
        use mfdk_time::window::MEASURED;

        let ca = Ca::new();
        let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
        let mut s = set(&ca, &dirs).await;
        s.in_contact().await;
        ready(&mut s).await;
        s.witness.exchange.with(|c, now| {
            for _ in 0..MEASURED {
                c.record_jitter(TIMING.w, now);
            }
        });
        // The round trips count from 10 000 reports on, 10 s of them.
        let late = async {
            while !s.witness.exchange.with(|c, now| {
                let required = c.measured_w(now);
                required.is_some_and(|w| w > c.timing(now).w)
            }) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        within_for(4 * WAIT.unwrap(), "the witness is late", late).await;
        // The series of a peer holds its round trip once that is measured.
        let registry = mfdk_obs::metrics::Registry::new();
        let slots = ["0".to_owned(), "1".to_owned()];
        let mut peers = mfdk_replica::series::Peers::register(&registry, slots);
        peers.sample(&s.witness.exchange);
        let page = registry.render();
        let rtt = |slot: u64| -> f64 {
            let series = format!("mfdk_peer_rtt_seconds{{peer=\"{slot}\"}} ");
            let line = page.lines().find_map(|l| l.strip_prefix(&series));
            line.expect(&series).parse().unwrap()
        };
        let measured = |slot: u64| {
            let peer = s.engines[slot as usize].id;
            s.witness.exchange.with(|c, _| c.round_trip(peer))
        };
        let slot = (0..2).find(|&k| measured(k).is_some()).unwrap();
        // One above the histogram's range, as on a loaded host, reads as such.
        let want = match measured(slot).unwrap() {
            u64::MAX => f64::INFINITY,
            ns => ns as f64 / 1e9,
        };
        let got = rtt(slot);
        assert!(
            got == want || (got - want).abs() < want / 2.0,
            "{want}\n{page}"
        );

        // A turn a loaded runner makes out of contact is made again.
        let mut t = tai_now();
        assert!(s.witness.turn(t).await.unwrap());
        for _ in 0..50 {
            t += T_UNREADY_NS;
            if s.witness.turn(t).await.unwrap() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("a late witness turned unready");
    }

    // A witness that started empty joins the set, and from then on a peer
    // it shares no wire version with leaves it running, as it leaves an
    // engine voter running. Only a joiner exits 78 for one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_joined_witness_keeps_running_when_a_peer_refuses_it() {
        let ca = Ca::new();
        let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
        let mut s = set(&ca, &dirs).await;
        s.in_contact().await;
        ready(&mut s).await;

        let w = s.witness.id;
        let membership = s.engines[0]
            .raft
            .metrics()
            .borrow()
            .membership_config
            .clone();
        let addr = membership.membership().get_node(&w).unwrap().addr.clone();
        let other = tempfile::tempdir().unwrap();
        let v = refuser(&ca, &other, w, addr).await;
        let ran = tokio::time::timeout(Duration::from_secs(2), run(&mut s.witness)).await;
        if let Ok(err) = ran {
            panic!("the joined witness exited: {err}");
        }
        v.stop().await;
    }

    // A store that holds a vote but no incarnation record, as an emptying
    // cut short leaves it, is emptied when the witness starts, so the
    // witness starts as a joiner: a peer it shares no wire version with
    // ends it with 78.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_store_without_its_incarnation_starts_the_witness_as_a_joiner() {
        use mfdk_replica::witness::BOUND;
        use openraft::storage::RaftLogStorage;

        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), BOUND).unwrap();
        store.save_vote(&Vote::new(1, 1)).await.unwrap();
        drop(store);
        assert!(!Store::open(dir.path(), BOUND).unwrap().is_empty());

        let ca = Ca::new();
        let contact = [bind().1, bind().1, bind().1];
        let (mut w, addr) = witness(&ca, &dir, &contact).await;
        assert!(w.store.is_empty());
        let other = tempfile::tempdir().unwrap();
        let v = refuser(&ca, &other, w.id, addr).await;
        let err = tokio::time::timeout(Duration::from_secs(60), run(&mut w))
            .await
            .expect("the witness exits");
        assert!(matches!(err, Error::NoCommonWire { .. }), "{err}");
        assert_eq!(err.exit_code(), 78);
        w.stop().await;
        v.stop().await;
    }

    // An engine leader purged its log below its snapshot, so the witness
    // joins by installing it. The snapshot reaches the witness without
    // the function state: its store keeps the witness's own encoding, it
    // takes the timing in force, and its contact core runs on that timing
    // from the install on, not on the one it started with.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_witness_joining_by_snapshot_takes_the_timing_and_not_the_function_state() {
        const ENGINES: Timing = Timing {
            w: 30 * MS,
            g: 9 * MS,
            d: 12 * MS,
            m: 0,
            cap: 70 * MS,
        };
        const STATE: &[u8] = b"the function's state";

        let ca = Ca::new();
        let dirs = [(); 2].map(|_| tempfile::tempdir().unwrap());
        let state = || Shared::new(Commands::new(BTreeMap::new(), [1; 32], Default::default()));
        let v = seated_engines(&ca, &dirs, state).await;
        // Engine 1 leads throughout: a loaded host can leave engine 2 without
        // a heartbeat past its election timeout.
        v[1].raft.runtime_config().elect(false);
        write(&v[0].raft, &v.iter().collect::<Vec<_>>(), &timing(ENGINES)).await;
        v[0].log.get().advance(1, |_| false, |_| STATE.repeat(64));
        let leader = &v[0].raft;
        leader.trigger().snapshot().await.unwrap();
        let applied = leader.metrics().borrow().last_applied;
        leader
            .wait(WAIT)
            .metrics(|m| m.snapshot == applied, "snapshot")
            .await
            .unwrap();
        leader
            .trigger()
            .purge_log(applied.unwrap().index)
            .await
            .unwrap();
        leader
            .wait(WAIT)
            .metrics(|m| m.purged == applied, "purged")
            .await
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let contact = [bind().1, bind().1, bind().1];
        let (w, addr) = witness(&ca, &dir, &contact).await;
        leader
            .add_learner(
                w.id,
                Member {
                    addr,
                    ..Default::default()
                },
                true,
            )
            .await
            .unwrap();
        // The contact core takes the timing after the store has saved the
        // snapshot, so the wait is on the timing itself.
        let taken = async {
            while w.exchange.with(|c, now| c.timing(now)) != ENGINES {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), taken)
            .await
            .expect("the witness's contact core takes the engines' timing");

        assert!(w.store.snapshot_index() >= applied.map(|a| a.index));
        let engines = v[0].log.get().observed().timing.clone();
        assert_eq!(engines, [(1, ENGINES)]);
        assert_eq!(w.timings.observed().timing, engines);
        let snapshot = std::fs::read(dir.path().join("snapshot")).unwrap();
        assert!(snapshot.ends_with(&w.timings.encode()));
        assert!(!snapshot.windows(STATE.len()).any(|x| x == STATE));
        w.stop().await;
        for x in v {
            x.stop().await;
        }
    }
}

/// How far ahead the fault cases stamp their commands: past the apply
/// guard w + 2g by enough for the commit to reach every voter in time.
const AHEAD: u64 = TIMING.w + 2 * TIMING.g + 1000 * MS;

/// Three voters on the command timeline, in contact, with one entry
/// applying at A: command 1, or with `spanning` commands 1 to 4, of which
/// admission takes 2 as a duplicate of 1 and refuses 3, which reuses its
/// key with other arguments. The voters in `faulted` raise a fault in
/// `stage` at A, the others apply the entry and process past A. The leader
/// decides from their reports alone, and returns its verdicts, by
/// position in the entry, once every voter applied them, with each
/// voter's timeline afterwards. A Void carries its apply point A_v,
/// stamped with the lead and the extra lead of a decision.
async fn fault_case(
    stage: mfdk_replica::decide::Stage,
    faulted: &[NodeId],
    spanning: bool,
) -> (
    Vec<Option<(mfdk_replica::decide::Stage, u64)>>,
    Vec<Shared<mfdk_replica::timeline::Commands>>,
) {
    use mfdk_replica::decide::Stage;
    use mfdk_replica::entry::{Body, Entry};
    use mfdk_replica::exchange::tai_now;
    use mfdk_replica::leader::Leader;
    use mfdk_replica::stamp::Lead;
    use mfdk_replica::timeline::{Commands, Reduced};
    use mfdk_time::{Harness, Rate};

    let ca = Ca::new();
    let dirs = [(); 3].map(|_| TempDir::new().unwrap());
    let known = BTreeMap::from([("cut".to_string(), [1; 32])]);
    let v = voters_with(&ca, &dirs, || {
        Shared::new(Commands::new(known.clone(), [0; 32], Default::default()))
    })
    .await;
    let contacts = Contacts::start(&v, false).await;
    let all: Vec<_> = v.iter().collect();
    let enable = Entry {
        e_ns: 0,
        floor_ns: 0,
        body: Body::EnableCommands(vec![("cut".into(), [1; 32])]),
    };
    write(&v[0].raft, &all, &enable.encode().unwrap()).await;
    let tai = tai_now();
    let a = tai + AHEAD;
    let entries = match spanning {
        false => vec![command(1, None, 0, 1, tai, AHEAD)],
        true => vec![
            command(1, Some("k"), 1, 1, tai, AHEAD),
            command(2, Some("k"), 1, 1, tai, AHEAD),
            command(3, Some("k"), 2, 1, tai, AHEAD),
            command(4, None, 0, 1, tai, AHEAD),
        ],
    };
    let commands = entries
        .iter()
        .flat_map(|b| match Entry::decode(b).unwrap().body {
            Body::Commands(commands) => commands,
            body => panic!("{body:?}"),
        })
        .collect();
    let entry = Entry {
        e_ns: tai,
        floor_ns: tai,
        body: Body::Commands(commands),
    };
    let body = entry.encode().unwrap();
    let index = v[0]
        .raft
        .client_write(body.clone())
        .await
        .unwrap()
        .log_id
        .index;
    for x in &v {
        let at = Some(index);
        x.raft
            .wait(WAIT)
            .applied_index_at_least(at, "applied")
            .await
            .unwrap();
    }
    until("A passed", || tai_now() > a).await;

    for x in &v {
        let faults = faulted.contains(&x.id);
        let mut c = x.log.get();
        let reduce = |_: &[_]| match faults && stage == Stage::Reduce {
            true => Reduced {
                fault: Some(0),
                ..Reduced::default()
            },
            false => b"after".to_vec().into(),
        };
        c.advance(a, |_| false, reduce);
        if faults && stage != Stage::Reduce {
            c.halt(stage, a, None);
        } else if !faults {
            c.processed(a);
        }
        let fault = c.fault();
        contacts.of(x.id).with(|contact, now| {
            contact.set_fault(fault);
            contact.set_processed(Some(if faults { a - 1 } else { now }), None);
        });
    }
    let slot = (a, index, 0);
    until("1 hears every voter's report of it", || {
        contacts.of(1).with(|c, now| {
            let seen = c.seen(&slot, now);
            seen.len() == 3
                && !seen
                    .iter()
                    .any(|(_, s)| *s == mfdk_replica::decide::Seen::Pending)
        })
    })
    .await;

    let mut leader = Leader::new(
        Lead::new(&Harness, Rate::new(50, 1).unwrap(), 30 * MS),
        Default::default(),
    );
    let log = [(index, Entry::decode(&body).unwrap())];
    let (decided, unattributed) = contacts
        .of(1)
        .with(|c, now| leader.faults(&Harness, c, &log, |_, _| false, 1, now));
    assert_eq!(unattributed, None);
    let mut voids = Vec::new();
    for (position, decision) in (0..).zip(&decided) {
        let Body::FaultVerdict { slot, void } = decision.body else {
            panic!("{decision:?}");
        };
        assert_eq!(slot, (a, index, position));
        if let Some((_, a_v)) = void {
            assert!(a_v >= decision.floor_ns + mfdk_replica::stamp::EXTRA_LEAD);
        }
        voids.push(void);
        write(&v[0].raft, &all, &decision.encode().unwrap()).await;
    }
    let timelines = v.iter().map(|x| x.log.clone()).collect();
    drop(contacts);
    for x in v {
        x.stop().await;
    }
    (voids, timelines)
}

/// A fault every voter raises alike is the function's: the leader voids
/// the command for its stage, and each voter resumes on a state without
/// it, the one from before its tick where the tick had applied it. Every
/// voter halts until the Void's apply point A_v and resumes there, so all
/// resume at one tick on equal state.
async fn a_fault_on_every_voter_voids_the_command(stage: mfdk_replica::decide::Stage) {
    let (voids, timelines) = fault_case(stage, &[1, 2, 3], false).await;
    let [Some((voided, a_v))] = voids[..] else {
        panic!("{voids:?}");
    };
    assert_eq!(voided, stage);
    for t in timelines {
        let mut c = t.get();
        assert_eq!(c.fault(), None);
        assert!(c.advance(a_v, |_| false, |_| vec![]).is_empty());
        assert!(!c.diverged());
        assert!(c.halts(a_v - 1) && !c.halts(a_v), "halted until A_v");
        assert_eq!(c.product().1, b"", "the state without the command");
        assert_eq!(c.last(), None);
        let refused = c.take_outcomes().pop().unwrap().2;
        let reason = stage.reason();
        assert_eq!(refused, mfdk_replica::admission::Admitted::Refused(reason));
    }
}

/// A fault one voter raises beside two that applied the command is its
/// own: the command stands, that voter diverges to resync from a donor,
/// and the others keep their state.
async fn a_fault_on_one_voter_resyncs_it(stage: mfdk_replica::decide::Stage) {
    let (voids, timelines) = fault_case(stage, &[3], false).await;
    assert_eq!(voids, [None]);
    for (id, t) in (1..).zip(timelines) {
        let c = t.get();
        assert_eq!(c.diverged(), id == 3, "voter {id}");
        if id != 3 {
            assert_eq!(c.product().1, b"after");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_in_reduce_on_every_voter_voids_the_command() {
    a_fault_on_every_voter_voids_the_command(mfdk_replica::decide::Stage::Reduce).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_in_derive_on_every_voter_voids_the_command() {
    a_fault_on_every_voter_voids_the_command(mfdk_replica::decide::Stage::Derive).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_in_process_on_every_voter_voids_the_command() {
    a_fault_on_every_voter_voids_the_command(mfdk_replica::decide::Stage::Process).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_in_reduce_on_one_voter_resyncs_it() {
    a_fault_on_one_voter_resyncs_it(mfdk_replica::decide::Stage::Reduce).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_in_derive_on_one_voter_resyncs_it() {
    a_fault_on_one_voter_resyncs_it(mfdk_replica::decide::Stage::Derive).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_in_process_on_one_voter_resyncs_it() {
    a_fault_on_one_voter_resyncs_it(mfdk_replica::decide::Stage::Process).await;
}

/// A process fault on every voter spans the duplicate and the refused
/// command between commands 1 and 4, which no voter applied. The leader
/// voids all four at one A_v; every voter resumes there on the state
/// without 1 and 4, and none diverges, so the set keeps its donors.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fault_on_every_voter_spanning_unapplied_commands_diverges_none() {
    use mfdk_replica::admission::Admitted;
    use mfdk_replica::decide::Stage;
    let (voids, timelines) = fault_case(Stage::Process, &[1, 2, 3], true).await;
    let a_v = voids[0].unwrap().1;
    assert_eq!(voids, [Some((Stage::Process, a_v)); 4], "one A_v");
    for t in timelines {
        let mut c = t.get();
        assert_eq!(c.fault(), None);
        c.advance(a_v, |_| false, |_| vec![]);
        assert!(!c.diverged());
        assert!(c.halts(a_v - 1) && !c.halts(a_v), "halted until A_v");
        assert_eq!(c.product().1, b"");
        let refused: Vec<_> = c
            .take_outcomes()
            .into_iter()
            .filter(|o| o.2 == Admitted::Refused("process_fault"))
            .map(|o| o.1.0[0])
            .collect();
        assert_eq!(refused, [1, 4]);
    }
}

/// The same fault on two voters of three: the one that applied 1 and 4
/// diverges, the two that faulted resume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fault_on_a_majority_spanning_unapplied_commands_diverges_the_rest() {
    use mfdk_replica::decide::Stage;
    let (voids, timelines) = fault_case(Stage::Process, &[2, 3], true).await;
    let a_v = voids[0].unwrap().1;
    assert_eq!(voids, [Some((Stage::Process, a_v)); 4]);
    for (id, t) in (1..).zip(timelines) {
        assert_eq!(t.get().diverged(), id == 1, "voter {id}");
    }
}

/// The same fault on one voter: the commands stand, and only that voter
/// diverges.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fault_on_one_voter_spanning_unapplied_commands_resyncs_it() {
    use mfdk_replica::decide::Stage;
    let (voids, timelines) = fault_case(Stage::Process, &[3], true).await;
    assert_eq!(voids, [None; 4]);
    for (id, t) in (1..).zip(timelines) {
        assert_eq!(t.get().diverged(), id == 3, "voter {id}");
    }
}

/// Voters 1, 2 and 3 of five fault in process at A, on command 1, retry at
/// U, where command 2 applies, and process on. With 4 and 5 down and 3
/// taking no appends, the Void leader 1 stamps is stored on 1 and 2 only
/// and cannot commit. 1 stops; 2 or 3 leads once 3 takes appends again
/// and 4 is back, and commits the Void past its apply point A_v, after 2
/// and 3
/// processed the tick there. Both hold it unresolved, and neither diverges:
/// the new leader restamps it, and both resume at the restamped tick on the
/// state without command 1.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fault_void_learned_late_across_a_failover_is_restamped() {
    use mfdk_replica::decide::{Seen, Stage};
    use mfdk_replica::entry::{Body, Entry, Envelope, Verdict};
    use mfdk_replica::exchange::tai_now;
    use mfdk_replica::leader::Leader;
    use mfdk_replica::stamp::Lead;
    use mfdk_replica::timeline::{Commands, Slot};
    use mfdk_time::{Harness, Rate};

    let ca = Ca::new();
    let dirs = [(); 5].map(|_| TempDir::new().unwrap());
    let known = BTreeMap::from([("cut".to_string(), [1; 32])]);
    let commands = || Shared::new(Commands::new(known.clone(), [0; 32], Default::default()));
    let mut v = started(&ca, &dirs, commands).await;
    let (cut, forwarding) = relay_for(&mut v[2].addr).await;
    form(&v).await;
    let addrs: Vec<_> = v.iter().map(|x| x.addr.clone()).collect();
    let contacts = Contacts::start(&v[..3], false).await;
    let enable = Entry {
        e_ns: 0,
        floor_ns: 0,
        body: Body::EnableCommands(vec![("cut".into(), [1; 32])]),
    };
    let all: Vec<_> = v.iter().collect();
    write(&v[0].raft, &all, &enable.encode().unwrap()).await;
    let tai = tai_now();
    let (a, u) = (tai + AHEAD, tai + 2 * AHEAD);
    let mut log = Vec::new();
    for (id, ahead) in [(1, AHEAD), (2, 2 * AHEAD)] {
        let body = command(id, None, 0, 1, tai, ahead);
        let index = v[0]
            .raft
            .client_write(body.clone())
            .await
            .unwrap()
            .log_id
            .index;
        log.push((index, Entry::decode(&body).unwrap()));
    }
    for x in &v {
        let at = Some(log[1].0);
        x.raft
            .wait(WAIT)
            .applied_index_at_least(at, "applied")
            .await
            .unwrap();
    }
    until("U passed", || tai_now() > u).await;

    let holds = |id: NodeId, index: u64| {
        contacts.of(id).with(|c, _| {
            c.known()
                .iter()
                .any(|k| k.log_id.index == index && k.held == Held::Unresolved)
        })
    };
    let reduce = |c: &mut Commands, t: u64, id: NodeId| {
        let mut state = c.product().1.to_vec();
        c.advance(
            t,
            |index| holds(id, index),
            |due: &[(Slot, Envelope)]| {
                state.extend(due.iter().map(|(_, e)| e.id.0[0]));
                state
            },
        );
    };
    for x in &v[..3] {
        let mut c = x.log.get();
        reduce(&mut c, a, x.id);
        c.halt(Stage::Process, a, None);
        reduce(&mut c, u, x.id);
        assert!(!c.halts(u), "retries at U");
        c.processed(u);
        let fault = c.fault();
        contacts.of(x.id).with(|contact, now| {
            contact.set_fault(fault);
            contact.set_processed(Some(now), None);
        });
    }
    let slot = (a, log[0].0, 0);
    until("1 hears every voter's fault", || {
        contacts.of(1).with(|c, now| {
            let seen = c.seen(&slot, now);
            seen.len() == 3 && seen.iter().all(|(_, s)| matches!(s, Seen::Faulted(_)))
        })
    })
    .await;
    let lead = || {
        Leader::new(
            Lead::new(&Harness, Rate::new(50, 1).unwrap(), AHEAD),
            Default::default(),
        )
    };
    let (decided, _) = contacts
        .of(1)
        .with(|c, now| lead().faults(&Harness, c, &log, |_, _| false, 1, now));
    let [void] = &decided[..] else {
        panic!("{decided:?}");
    };
    let Body::FaultVerdict {
        void: Some((_, a_v)),
        ..
    } = void.body
    else {
        panic!("{void:?}");
    };

    for x in v.drain(3..) {
        x.stop().await;
    }
    // No listener or forwarding task can carry the Void to 3.
    cut.send(()).unwrap();
    forwarding.await.unwrap();
    v[2].server.abort();
    let _ = (&mut v[2].server).await;
    let index = v[0].raft.metrics().borrow().last_log_index.unwrap() + 1;
    tokio::spawn({
        let (leader, body) = (v[0].raft.clone(), void.encode().unwrap());
        async move { leader.client_write(body).await }
    });
    v[1].raft
        .wait(WAIT)
        .log_index_at_least(Some(index), "2 stores the Void")
        .await
        .unwrap();
    v.remove(0).stop().await;
    until("A_v passed", || tai_now() > a_v).await;
    for x in &v {
        x.log.get().processed(a_v);
    }
    for id in [1, 2, 3] {
        contacts
            .of(id)
            .with(|c, now| c.set_processed(Some(now), None));
    }
    let listener = TcpListener::bind(&addrs[2]).await.unwrap();
    let (acceptor, _) = ca.tls();
    let three = &mut v[1];
    three.server = tokio::spawn(serve(
        listener,
        acceptor,
        three.raft.clone(),
        three.endpoint.clone(),
    ));
    let listener = TcpListener::bind(&addrs[3]).await.unwrap();
    let four = Voter::start_with(
        &ca,
        4,
        dirs[3].path(),
        WIRE,
        Start::Member,
        listener,
        commands(),
    )
    .await;
    // 2 calls the election, but on a loaded runner 3's own timeout can
    // fire during it, and 3 is elected: the leader of the newest term.
    v[0].raft.trigger().elect().await.unwrap();
    let mut led = 0;
    until("2 or 3 leads", || {
        let leads = v.iter().map(|x| x.raft.metrics().borrow().clone());
        let leads = leads.filter(|m| m.state == ServerState::Leader);
        led = leads.max_by_key(|m| m.current_term).map_or(0, |m| m.id);
        led != 0
    })
    .await;
    let leader = v.iter().find(|x| x.id == led).unwrap();
    for x in &v {
        let at = Some(index);
        x.raft
            .wait(WAIT)
            .applied_index_at_least(at, "the Void")
            .await
            .unwrap();
        assert!(holds(x.id, index), "{} learned it late", x.id);
        let mut c = x.log.get();
        reduce(&mut c, a_v, x.id);
        assert!(c.halts(a_v) && !c.diverged(), "{} holds it", x.id);
    }

    let term = leader.raft.metrics().borrow().current_term;
    let log = [(index, void.clone())];
    let mut new = lead();
    let mut decided = Vec::new();
    until("the leader decides the Void", || {
        for id in [1, 2, 3] {
            contacts
                .of(id)
                .with(|c, now| c.set_processed(Some(now), None));
        }
        let state = leader.log.get();
        decided = contacts
            .of(led)
            .with(|c, now| new.decide(&Harness, c, &state, &log, |_| vec![], term, now));
        !decided.is_empty()
    })
    .await;
    let [decision] = &decided[..] else {
        panic!("{decided:?}");
    };
    let Body::Decide {
        index: of,
        verdicts,
    } = &decision.body
    else {
        panic!("{decision:?}");
    };
    let [Verdict::Restamp { apply_ns, count: 1 }] = verdicts[..] else {
        panic!("{verdicts:?}");
    };
    assert_eq!((*of, apply_ns > a_v), (index, true));
    let both: Vec<_> = v.iter().collect();
    write(&leader.raft, &both, &decision.encode().unwrap()).await;
    let mut states = Vec::new();
    for x in &v {
        let mut c = x.log.get();
        reduce(&mut c, apply_ns, x.id);
        assert!(!c.diverged(), "{}", x.id);
        assert!(c.halts(apply_ns - 1) && !c.halts(apply_ns), "{}", x.id);
        states.push(c.product().1.to_vec());
    }
    assert_eq!(states, [[2], [2]], "the state without command 1");
    drop(contacts);
    for x in v.into_iter().chain([four]) {
        x.stop().await;
    }
}

async fn relay_for(
    addr: &mut String,
) -> (
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    // Advertise only the relay for 3. Joining the server alone would
    // leave a connection already polling free to read another append.
    let relay = listener().await;
    let target = std::mem::replace(addr, relay.local_addr().unwrap().to_string());
    let (cut, mut stop) = tokio::sync::oneshot::channel();
    let forwarding = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            let (mut peer, _) = tokio::select! {
                _ = &mut stop => break,
                accepted = relay.accept() => accepted.unwrap(),
            };
            let target = target.clone();
            connections.spawn(async move {
                let mut voter = TcpStream::connect(target).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut peer, &mut voter).await;
            });
        }
        connections.shutdown().await;
    });
    (cut, forwarding)
}
