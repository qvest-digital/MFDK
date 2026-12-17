//! Voters as they run: each with its store in a directory, its own listener
//! on loopback, and certificates from one instance CA.

mod common;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mfdk_replica::net::{Endpoint, Network, Refusal, serve};
use mfdk_replica::state::StateMachine;
use mfdk_replica::store::{DEFAULT_MAX_STATE, Store, store_bound};
use mfdk_replica::wire::{Hello, WIRE, Wire};
use mfdk_replica::{Error, NodeId, Raft};
use openraft::error::RPCError;
use openraft::network::{RPCOption, RaftNetwork, RaftNetworkFactory};
use openraft::raft::VoteRequest;
use openraft::{BasicNode, ServerState, Vote};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
};
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::server::WebPkiClientVerifier;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use common::Log;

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

struct Ca(CertifiedIssuer<'static, KeyPair>);

impl Ca {
    fn new() -> Ca {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        Ca(CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap())
    }

    /// A TLS acceptor and connector that present a leaf of this CA and
    /// accept only peers holding one.
    fn tls(&self) -> (TlsAcceptor, TlsConnector) {
        self.tls_with(true)
    }

    /// As [`Ca::tls`]; without `client_auth`, the acceptor asks for no
    /// client certificate and the connector presents none.
    fn tls_with(&self, client_auth: bool) -> (TlsAcceptor, TlsConnector) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let leaf = params.signed_by(&key, &self.0).unwrap();
        let chain = vec![leaf.der().clone()];
        let key = || PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));

        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::clone(self.0.der())).unwrap();
        let roots = Arc::new(roots);
        // ring needs no C build beyond a compiler; post-quantum key exchange
        // is not what these tests check.
        #[allow(deprecated)]
        let provider = Arc::new(ring::default_provider());
        let verifier = WebPkiClientVerifier::builder_with_provider(roots.clone(), provider.clone())
            .build()
            .unwrap();
        let server = ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap();
        let server = if client_auth {
            server.with_client_cert_verifier(verifier)
        } else {
            server.with_no_client_auth()
        };
        let server = server.with_single_cert(chain.clone(), key()).unwrap();
        let client = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots);
        let client = if client_auth {
            client.with_client_auth_cert(chain, key()).unwrap()
        } else {
            client.with_no_client_auth()
        };
        (
            TlsAcceptor::from(Arc::new(server)),
            TlsConnector::from(Arc::new(client)),
        )
    }
}

struct Voter {
    id: NodeId,
    addr: String,
    raft: Raft,
    store: Store,
    log: Log,
    endpoint: Endpoint,
    refusals: mpsc::UnboundedReceiver<Refusal>,
    server: JoinHandle<std::io::Result<()>>,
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
        let addr = listener.local_addr().unwrap().to_string();
        let store = Store::open(dir, store_bound(DEFAULT_MAX_STATE)).unwrap();
        let log = Log::default();
        let state = StateMachine::new(store.clone(), log.clone()).unwrap();
        let hello = Hello {
            node: id,
            wire,
            digests: vec![(format!("command-{id}"), [id as u8; 32])],
        };
        let (endpoint, refusals) = Endpoint::new(hello, start == Start::Joining);
        let (acceptor, connector) = ca.tls();
        let network = Network::new(connector, endpoint.clone());
        let raft = Raft::new(id, Arc::new(config()), network, store.clone(), state)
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
        }
    }

    fn node(&self) -> BasicNode {
        BasicNode {
            addr: self.addr.clone(),
        }
    }

    async fn stop(self) {
        self.server.abort();
        let _ = self.server.await;
        self.raft.shutdown().await.unwrap();
    }
}

async fn listener() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

/// Voters 1, 2 and 3: 1 starts the set alone and promotes the others from
/// learners, as the bootstrap slot does.
async fn three(ca: &Ca, dirs: &[TempDir; 3]) -> Vec<Voter> {
    let mut v = Vec::new();
    for (id, dir) in (1..=3).zip(dirs) {
        let start = if id == 1 {
            Start::Member
        } else {
            Start::Joining
        };
        v.push(Voter::start(ca, id, dir.path(), WIRE, start, listener().await).await);
    }
    v[0].raft
        .initialize(std::collections::BTreeMap::from([(1, v[0].node())]))
        .await
        .unwrap();
    v[0].raft
        .wait(WAIT)
        .state(ServerState::Leader, "1 leads")
        .await
        .unwrap();
    for i in 1..3 {
        v[0].raft
            .add_learner(v[i].id, v[i].node(), true)
            .await
            .unwrap();
    }
    v[0].raft
        .change_membership(BTreeSet::from([1, 2, 3]), false)
        .await
        .unwrap();
    v
}

async fn write(leader: &Raft, voters: &[&Voter], body: &[u8]) {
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
        v[1].endpoint.peer(1).unwrap().digests,
        [("command-1".to_string(), [1; 32])]
    );
    assert_eq!(
        v[0].endpoint.peer(2).unwrap().digests,
        [("command-2".to_string(), [2; 32])]
    );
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

async fn one(ca: &Ca, dir: &TempDir) -> Voter {
    let listener = listener().await;
    Voter::start(ca, 1, dir.path(), WIRE, Start::Member, listener).await
}

fn stranger() -> Endpoint {
    let hello = Hello {
        node: 9,
        wire: WIRE,
        digests: vec![],
    };
    Endpoint::new(hello, false).0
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
    let (lax, connector) = ca.tls_with(false);
    let listener = listener().await;
    let node = BasicNode {
        addr: listener.local_addr().unwrap().to_string(),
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
