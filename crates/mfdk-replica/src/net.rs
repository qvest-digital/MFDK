//! The control and transfer channels between voters.
//!
//! A voter dials each peer twice: a control connection for votes and
//! appends, and a transfer connection for snapshot chunks, so a snapshot
//! never holds up a heartbeat. The transfer connection also carries a
//! class-3 joiner's request for a donor's core, which the donor answers in
//! chunks. Both run over TLS with client certificates, which
//! [`crate::pki`] issues and checks.
//! Each side sends its [`Hello`] first; a connection without a wire version
//! in common is dropped and reported to the [`Endpoint`]'s owner. Calls
//! carry a request id, and answers may come in any order.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use openraft::Entry;
use openraft::error::{
    InstallSnapshotError, NetworkError, RPCError, RaftError, RemoteError, Unreachable,
};
use openraft::network::{RPCOption, RaftNetwork, RaftNetworkFactory};
use openraft::raft::{
    AppendEntriesRequest, AppendEntriesResponse, InstallSnapshotRequest, InstallSnapshotResponse,
    VoteRequest, VoteResponse,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::server::TlsStream;
use tokio_rustls::{TlsAcceptor, TlsConnector, client};

use crate::entry::{Envelope, Stamp};
use crate::join::{CORE_MAX, Core, CoreRefused, CoreRequest};
use crate::leader::Forward;
use crate::series::{Transport, UNKNOWN};
use crate::wire::{
    Answer, Call, Hello, NO_EPOCH, Request, Response, SNAPSHOT_CHUNK, Wire, decode, negotiate,
    read_epoch_frame, read_hello, write_epoch_frame, write_hello,
};

use crate::{Error, Member, NodeId, Raft, TypeConfig, pki};

/// The time a connection has for the TLS handshake and its `Hello`, on
/// either side: an acceptor frees what a silent client holds, and a dialer
/// gives up on a silent acceptor.
pub(crate) const HELLO_WITHIN: Duration = Duration::from_secs(5);

/// The time one address has to take a dial. The address of a pod that is
/// gone may answer nothing, and only the next dial looks its successor's
/// up: a replaced engine hears no peer until then. Shorter than the second
/// after which the kernel repeats a lost SYN, as a new dial sends one
/// sooner.
const CONNECT_WITHIN: Duration = Duration::from_millis(250);

/// How long this voter dials no peer after the peer refused it, doubling
/// with each refusal in a row up to the second value.
const REFUSED_FIRST: Duration = Duration::from_secs(1);
const REFUSED_MAX: Duration = Duration::from_secs(30);

/// How long the log listener waits after a failed accept.
pub const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// The most entry bytes one append carries, and the least it is cut to.
const APPEND_MAX: usize = 1 << 20;
const APPEND_MIN: usize = 64 << 10;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A connection dropped because its peer speaks no wire version this build
/// speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// The peer's node id, from its `Hello`.
    pub peer: NodeId,
    pub ours: Wire,
    pub theirs: Wire,
    /// Whether this replica was joining when it was refused.
    pub joining: bool,
}

impl Refusal {
    /// What the replica exits with: [`Error::NoCommonWire`], exit code 78,
    /// for a joiner, before it writes anything. A running voter has nothing
    /// to exit with; it reports the refusal and keeps running.
    pub fn exit(&self) -> Option<Error> {
        self.joining.then_some(Error::NoCommonWire {
            ours: self.ours,
            theirs: self.theirs,
        })
    }
}

/// What a frame is to the voter that reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A call on the control or transfer channel.
    Call,
    /// An answer to a call this voter made.
    Answer,
    /// A contact report.
    Report,
}

/// The group epoch this voter's frames carry, and which frames it admits
/// by the epoch in their headers. Clones share it.
///
/// A voter admits a frame of its own epoch. A report of
/// [`NO_EPOCH`], a fresh replica's, it admits too, for the restart rules.
/// A fresh voter admits a frame of an epoch at or above its bar, the
/// highest group epoch it heard and its floor, and takes the epoch of the
/// first call it admits, so the leader that adds it gives it the epoch. A
/// voter in a group refuses its group's calls and answers below its
/// floor. Every other frame is refused before its body is decoded, and
/// its epoch is noted for the owner ([`Epochs::take_refused`]).
///
/// ```
/// use mfdk_replica::net::{Epochs, Kind};
/// let fresh = Epochs::default();
/// fresh.set(None, 5, 0);
/// assert!(!fresh.admit(Kind::Call, 1, 4).unwrap(), "below the bar");
/// assert!(fresh.admit(Kind::Call, 1, 7).unwrap());
/// assert_eq!(fresh.group(), Some(7), "taken from the first call");
/// assert!(!fresh.admit(Kind::Call, 2, 8).unwrap(), "another epoch");
/// assert_eq!(fresh.take_refused(), [(1, 4), (2, 8)].into());
/// ```
#[derive(Clone, Default)]
pub struct Epochs(Arc<Mutex<EpochState>>);

#[derive(Default)]
struct EpochState {
    group: Option<u64>,
    /// The lowest epoch a fresh voter joins.
    bar: u64,
    /// The epoch of this voter's vote for another replica's proposal.
    floor: u64,
    /// Takes the epoch a fresh voter admits a call of.
    store: Option<crate::store::Store>,
    /// The highest epoch of the frames refused from each node.
    refused: BTreeMap<NodeId, u64>,
}

impl EpochState {
    fn take(&mut self, epoch: u64) -> Result<(), Error> {
        if let Some(store) = &self.store {
            store.take_epoch(epoch)?;
        }
        self.group = Some(epoch);
        Ok(())
    }
}

impl Epochs {
    /// Takes the first group epoch unless a peer call already took one.
    /// The store and frame headers change together under the admission lock.
    pub fn try_start(&self, epoch: u64) -> Result<bool, Error> {
        let mut g = lock(&self.0);
        if g.group.is_some() {
            return Ok(false);
        }
        g.take(epoch)?;
        Ok(true)
    }

    /// The epochs of `store`: its group epoch, its bar and floor from its
    /// restart record. An admitted call on a fresh voter takes its epoch
    /// in the store before it is decoded.
    pub fn of(store: &crate::store::Store) -> Epochs {
        let record = store.record().unwrap_or_default();
        let floor = record.floor.map_or(0, |f| f.ballot.epoch);
        let epochs = Epochs::default();
        let mut g = lock(&epochs.0);
        g.group = store.group_epoch();
        g.bar = record.heard_group.max(floor);
        g.floor = floor;
        g.store = Some(store.clone());
        drop(g);
        epochs
    }

    /// The group epoch held, `None` while fresh.
    pub fn group(&self) -> Option<u64> {
        lock(&self.0).group
    }

    /// The epoch this voter's frame headers carry.
    pub fn header(&self) -> u64 {
        lock(&self.0).group.unwrap_or(NO_EPOCH)
    }

    /// Sets the group epoch held, the bar a fresh voter joins at or above
    /// and the floor.
    pub fn set(&self, group: Option<u64>, bar: u64, floor: u64) {
        let mut g = lock(&self.0);
        (g.group, g.bar, g.floor) = (group, bar.max(floor), floor);
    }

    /// Sets the bar and the floor, keeping the group epoch, which a fresh
    /// voter takes from the first call it admits.
    pub fn raise(&self, bar: u64, floor: u64) {
        let mut g = lock(&self.0);
        (g.bar, g.floor) = (bar.max(floor), floor);
    }

    /// Whether a frame of `kind` and `epoch` from `node` is admitted. A
    /// fresh voter admitting a call takes its epoch first, in its store if
    /// it has one; a store that cannot take it is an error.
    pub fn admit(&self, kind: Kind, node: NodeId, epoch: u64) -> io::Result<bool> {
        let mut g = lock(&self.0);
        let own = g.group.unwrap_or(NO_EPOCH);
        let admitted = match (kind, g.group) {
            // A fresh voter is in no group a report could fence, and reads
            // every slot's for the restart rules.
            (Kind::Report, None) => true,
            (Kind::Report, Some(_)) => epoch == own || epoch == NO_EPOCH,
            (Kind::Call | Kind::Answer, Some(group)) => epoch == group && group >= g.floor,
            (Kind::Answer, None) => epoch == NO_EPOCH,
            (Kind::Call, None) if epoch == NO_EPOCH => true,
            (Kind::Call, None) if epoch >= g.bar => {
                g.take(epoch).map_err(io::Error::other)?;
                true
            }
            (Kind::Call, None) => false,
        };
        if !admitted {
            let e = g.refused.entry(node).or_default();
            *e = (*e).max(epoch);
        }
        Ok(admitted)
    }

    /// Notes `epoch` as heard from `node` in a refusal.
    pub fn note(&self, node: NodeId, epoch: u64) {
        let mut g = lock(&self.0);
        let e = g.refused.entry(node).or_default();
        *e = (*e).max(epoch);
    }

    /// The highest epoch of the frames refused from each node since the
    /// last call, and of the refusals it sent.
    pub fn take_refused(&self) -> BTreeMap<NodeId, u64> {
        std::mem::take(&mut lock(&self.0).refused)
    }
}

/// A joiner's core request this voter answers, and where the answer goes.
pub struct CoreCall {
    pub request: CoreRequest,
    pub answer: oneshot::Sender<Result<Core, CoreRefused>>,
}

/// A command a replica forwarded to this one, and where the stamp the
/// leader gave it, or why it gave none, goes.
pub struct CommandCall {
    pub envelope: Envelope,
    pub answer: oneshot::Sender<Result<Stamp, Forward>>,
}

/// Where a donor's core requests go, and the largest core it sends.
type Donation = (mpsc::Sender<CoreCall>, usize);

/// This voter's [`Hello`], the ones its peers sent, and where the core
/// requests it answers go.
#[derive(Clone)]
pub struct Endpoint {
    hello: Arc<Hello>,
    cores: Arc<Mutex<Option<Donation>>>,
    commands: Arc<Mutex<Option<mpsc::Sender<CommandCall>>>>,
    joining: Arc<AtomicBool>,
    peers: Arc<Mutex<BTreeMap<NodeId, Hello>>>,
    refused: Arc<Mutex<BTreeSet<NodeId>>>,
    /// Per refusing peer: dial it again from this instant, and the wait
    /// after its next refusal.
    backoff: Arc<Mutex<BTreeMap<NodeId, (Instant, Duration)>>>,
    refusals: mpsc::UnboundedSender<Refusal>,
    epochs: Epochs,
    series: Transport,
}

impl Endpoint {
    /// Returns the endpoint and the receiving end of its refusals. `joining`
    /// stays true for a fresh replica until it joins or initialises the
    /// set. A peer's refusal is reported once, and again only
    /// after a connection to it succeeded.
    ///
    /// ```
    /// use mfdk_replica::net::Endpoint;
    /// use mfdk_replica::wire::{Hello, WIRE};
    ///
    /// let hello = Hello { slot: String::new(), incarnation_seq: 0, node: 2, wire: WIRE, digests: vec![], seat: None };
    /// let (endpoint, mut refusals) = Endpoint::new(hello, true);
    /// assert!(endpoint.peer(1).is_none());
    /// assert!(refusals.try_recv().is_err(), "no peer refused it yet");
    /// ```
    pub fn new(hello: Hello, joining: bool) -> (Endpoint, mpsc::UnboundedReceiver<Refusal>) {
        let (refusals, rx) = mpsc::unbounded_channel();
        let endpoint = Endpoint {
            hello: Arc::new(hello),
            cores: Default::default(),
            commands: Default::default(),
            joining: Arc::new(AtomicBool::new(joining)),
            peers: Default::default(),
            refused: Default::default(),
            backoff: Default::default(),
            refusals,
            epochs: Epochs::default(),
            series: Transport::default(),
        };
        (endpoint, rx)
    }

    /// This endpoint, its frames carrying and admitted by `epochs`.
    pub fn with_epochs(self, epochs: Epochs) -> Endpoint {
        Endpoint { epochs, ..self }
    }

    /// This endpoint, its connections reporting to `series`.
    pub fn reporting(self, series: Transport) -> Endpoint {
        Endpoint { series, ..self }
    }

    pub(crate) fn series(&self) -> &Transport {
        &self.series
    }

    /// The epochs its frames carry and are admitted by.
    pub fn epochs(&self) -> &Epochs {
        &self.epochs
    }

    /// Hands the core requests peers make to `cores`, whose owner answers
    /// each once it copied its core, of at most `max` bytes: the
    /// component's declared largest signal state, within [`CORE_MAX`].
    /// Until then, or once `cores` closed or its owner dropped the answer,
    /// a request is answered [`CoreRefused::NotBuilt`].
    pub fn donate(&self, cores: mpsc::Sender<CoreCall>, max: usize) {
        *lock(&self.cores) = Some((cores, max.min(CORE_MAX)));
    }

    /// Answers one core request: the donor's core, refused as not built
    /// when its next tick starts before the request's horizon, and as too
    /// large past the largest core it sends.
    async fn core(&self, request: CoreRequest) -> Result<Core, CoreRefused> {
        let (cores, max) = lock(&self.cores).clone().ok_or(CoreRefused::NotBuilt)?;
        let (answer, rx) = oneshot::channel();
        let call = CoreCall { request, answer };
        cores.send(call).await.map_err(|_| CoreRefused::NotBuilt)?;
        let core = rx.await.map_err(|_| CoreRefused::NotBuilt)??;
        if !request.admits(core.next) {
            return Err(CoreRefused::NotBuilt);
        }
        if core.bytes.len() > max {
            let bytes = core.bytes.len() as u64;
            return Err(CoreRefused::TooLarge { bytes });
        }
        Ok(core)
    }

    /// Hands the commands other replicas forward to `commands`, whose
    /// owner queues each at the leader and answers once a turn stamped or
    /// refused it. Until then, or once `commands` closed or its owner
    /// dropped the answer, a command is answered [`Forward::NotLeading`].
    pub fn take_commands(&self, commands: mpsc::Sender<CommandCall>) {
        *lock(&self.commands) = Some(commands);
    }

    /// Answers one forwarded command, as [`Endpoint::take_commands`] says.
    pub async fn command(&self, envelope: Envelope) -> Result<Stamp, Forward> {
        let commands = lock(&self.commands).clone().ok_or(Forward::NotLeading)?;
        let (answer, rx) = oneshot::channel();
        let call = CommandCall { envelope, answer };
        commands.send(call).await.map_err(|_| Forward::NotLeading)?;
        rx.await.unwrap_or(Err(Forward::NotLeading))
    }

    /// Marks this replica as joined: refusals from now on leave it running.
    pub fn joined(&self) {
        self.joining.store(false, Ordering::Relaxed);
    }

    /// The `Hello` the peer `node` sent last.
    pub fn peer(&self, node: NodeId) -> Option<Hello> {
        lock(&self.peers).get(&node).cloned()
    }

    fn meet(&self, theirs: Hello) -> io::Result<()> {
        match negotiate(self.hello.wire, theirs.wire) {
            Ok(_) => {
                lock(&self.refused).remove(&theirs.node);
                lock(&self.backoff).remove(&theirs.node);
                lock(&self.peers).insert(theirs.node, theirs);
                Ok(())
            }
            Err(e) => {
                let mut backoff = lock(&self.backoff);
                let wait = backoff.get(&theirs.node).map_or(REFUSED_FIRST, |b| b.1);
                backoff.insert(
                    theirs.node,
                    (Instant::now() + wait, (2 * wait).min(REFUSED_MAX)),
                );
                drop(backoff);
                if lock(&self.refused).insert(theirs.node) {
                    let _ = self.refusals.send(Refusal {
                        peer: theirs.node,
                        ours: self.hello.wire,
                        theirs: theirs.wire,
                        joining: self.joining.load(Ordering::Relaxed),
                    });
                }
                Err(io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
            }
        }
    }

    /// Whether `node` refused this voter and the wait after it has not yet
    /// passed.
    fn backing_off(&self, node: NodeId) -> bool {
        lock(&self.backoff)
            .get(&node)
            .is_some_and(|b| Instant::now() < b.0)
    }
}

/// Answers the calls peers make on connections accepted from `listener`. A
/// failed accept, such as one out of file descriptors, is logged and
/// retried after [`ACCEPT_BACKOFF`], so it never returns. Dropping the future closes every connection it
/// accepted.
pub async fn serve(
    listener: TcpListener,
    tls: TlsAcceptor,
    raft: Raft,
    endpoint: Endpoint,
) -> io::Result<()> {
    let mut connections = JoinSet::new();
    loop {
        let tcp = match listener.accept().await {
            Ok((tcp, _)) => tcp,
            Err(e) => {
                mfdk_obs::log::log(
                    mfdk_obs::log::events::REPLICA_ACCEPT_FAILED,
                    &format!("log listener: accept: {e}"),
                    serde_json::Value::Null,
                );
                tokio::time::sleep(ACCEPT_BACKOFF).await;
                continue;
            }
        };
        while connections.try_join_next().is_some() {}
        let (tls, raft, endpoint) = (tls.clone(), raft.clone(), endpoint.clone());
        connections.spawn(answer(tcp, tls, raft, endpoint));
    }
}

async fn answer(
    tcp: TcpStream,
    tls: TlsAcceptor,
    raft: Raft,
    endpoint: Endpoint,
) -> io::Result<()> {
    let (stream, hello) = accept(tcp, &tls, &endpoint).await?;
    let peer = hello.node;
    let (mut reader, writer) = tokio::io::split(stream);
    let writer = Arc::new(tokio::sync::Mutex::new(writer));
    let mut calls = JoinSet::new();
    loop {
        let (epoch, body) = read_epoch_frame(&mut reader).await?;
        // A command is no evidence of membership: a fresh voter, which
        // leads nothing, answers it before admitting it, so it takes no
        // group epoch from one.
        let fresh = endpoint.epochs.group().is_none();
        let decoded = match fresh {
            true => Some(decode::<Request>(&body)?),
            false => None,
        };
        let answered = decoded
            .as_ref()
            .is_some_and(|r| matches!(r.call, Call::Command(_)));
        if !answered && !endpoint.epochs.admit(Kind::Call, peer, epoch)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("a call of epoch {epoch} refused"),
            ));
        }
        let Request { id, call } = match decoded {
            Some(request) => request,
            None => decode(&body)?,
        };
        called_by(peer, &call)?;
        while calls.try_join_next().is_some() {}
        let (raft, writer, endpoint) = (raft.clone(), writer.clone(), endpoint.clone());
        calls.spawn(async move {
            let answer = match call {
                Call::Vote(req) => Answer::Vote(raft.vote(req).await),
                Call::Append(req) => Answer::Append(raft.append_entries(req).await),
                Call::Snapshot(req) => Answer::Snapshot(raft.install_snapshot(req).await),
                Call::Core(req) => {
                    let core = endpoint.core(req).await;
                    return send_core(&writer, endpoint.epochs.header(), id, core).await;
                }
                Call::Command(_) if answered => Answer::Command(Err(Forward::NotLeading)),
                Call::Command(envelope) => Answer::Command(endpoint.command(envelope).await),
            };
            // A command answered unadmitted echoes its epoch, which its
            // caller admits, and the voter takes none.
            let epoch = match answered {
                true => epoch,
                false => endpoint.epochs.header(),
            };
            let _ =
                write_epoch_frame(&mut *writer.lock().await, epoch, &Response { id, answer }).await;
        });
    }
}

/// Refuses `call` from the admitted `node` when its vote names another
/// node, so a voter speaks in the raft as no node but its own.
fn called_by(node: NodeId, call: &Call) -> io::Result<()> {
    let refuse = |from: NodeId| -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("node {node} calls as node {from}"),
        ))
    };
    let vote = match call {
        Call::Vote(req) => req.vote,
        Call::Append(req) => req.vote,
        Call::Snapshot(req) => req.vote,
        // The replica a client reached stamps the receipt, and only that
        // replica forwards the command.
        Call::Command(envelope) if envelope.received.replica != node => {
            return refuse(envelope.received.replica);
        }
        Call::Command(_) | Call::Core(_) => return Ok(()),
    };
    match vote.leader_id().voted_for() {
        Some(from) if from != node => refuse(from),
        _ => Ok(()),
    }
}

/// Answers the core call `id` with the core's head, then its bytes in
/// chunks of [`SNAPSHOT_CHUNK`], each in a frame of its own, so answers to
/// other calls on the connection go out between them.
async fn send_core<W: AsyncWrite + Unpin>(
    writer: &tokio::sync::Mutex<W>,
    epoch: u64,
    id: u64,
    core: Result<Core, CoreRefused>,
) {
    let (head, bytes) = match core {
        Ok(core) => (Ok(core.head()), core.bytes),
        Err(refused) => (Err(refused), vec![]),
    };
    let chunks = bytes.chunks(SNAPSHOT_CHUNK);
    let answers =
        std::iter::once(Answer::Core(head)).chain(chunks.map(|c| Answer::CoreChunk(c.to_vec())));
    for answer in answers {
        let response = Response { id, answer };
        if write_epoch_frame(&mut *writer.lock().await, epoch, &response)
            .await
            .is_err()
        {
            return;
        }
    }
}

/// The TLS handshake and the `Hello` exchange of an accepted connection,
/// within [`HELLO_WITHIN`]. Returns the stream and the peer's node id.
pub(crate) async fn accept(
    tcp: TcpStream,
    tls: &TlsAcceptor,
    endpoint: &Endpoint,
) -> io::Result<(TlsStream<TcpStream>, Hello)> {
    tcp.set_nodelay(true)?;
    keep_alive(&tcp)?;
    let greeted = tokio::time::timeout(HELLO_WITHIN, greet(tcp, tls, endpoint)).await;
    let (stream, theirs) = greeted
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
        .inspect_err(|e| endpoint.series.tls_failed(UNKNOWN, e))?;
    endpoint.meet(theirs.clone())?;
    Ok((stream, theirs))
}

/// Probes a connection once it is idle for a minute, so one whose peer's
/// host died without closing it ends: accepted, it frees its descriptor;
/// dialed, it fails the calls that wait for an answer, such as one for a
/// donor's core, which nothing else bounds.
fn keep_alive(tcp: &TcpStream) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let options = [
        (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
        (libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 60),
    ];
    for (level, name, value) in options {
        let value: libc::c_int = value;
        // SAFETY: `tcp` owns the descriptor for the call, and `value` is a
        // c_int whose size is given.
        let r = unsafe {
            libc::setsockopt(
                tcp.as_raw_fd(),
                level,
                name,
                (&raw const value).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// A client without a certificate is dropped, whatever the acceptor allows.
async fn greet(
    tcp: TcpStream,
    tls: &TlsAcceptor,
    endpoint: &Endpoint,
) -> io::Result<(TlsStream<TcpStream>, Hello)> {
    let mut stream = tls.accept(tcp).await?;
    let Some(cert) = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|c| c.first())
    else {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "no client certificate",
        ));
    };
    let cert = cert.clone().into_owned();
    let theirs = read_hello(&mut stream).await?;
    pki::admit(&endpoint.hello, &cert, &theirs)?;
    write_hello(&mut stream, &endpoint.hello).await?;
    Ok((stream, theirs))
}

/// Whom a dial expects to answer: a node by its id, or whichever
/// incarnation runs a slot.
#[derive(Clone, Copy, Debug)]
pub enum Target<'a> {
    Node(NodeId),
    Slot(&'a str),
}

/// openraft's network. Every client openraft asks for to one peer shares
/// that peer's two connections.
#[derive(Clone)]
pub struct Network {
    tls: TlsConnector,
    endpoint: Endpoint,
    links: Arc<Mutex<HashMap<NodeId, Arc<Link>>>>,
    /// The witness's: the peers it declined to send a snapshot since
    /// [`Network::take_declined`]. `None` on an engine, which sends them.
    declined: Option<Declined>,
}

type Declined = Arc<Mutex<BTreeSet<NodeId>>>;

impl Network {
    pub fn new(tls: TlsConnector, endpoint: Endpoint) -> Network {
        Network {
            tls,
            endpoint,
            links: Default::default(),
            declined: None,
        }
    }

    /// The witness's network: it declines every snapshot send, so no
    /// engine is ever sent the witness's metadata-only snapshot. A member
    /// below the witness's log start waits for an engine leader.
    pub fn witness(tls: TlsConnector, endpoint: Endpoint) -> Network {
        Network {
            declined: Some(Declined::default()),
            ..Network::new(tls, endpoint)
        }
    }

    /// The peers openraft asked this witness to send a snapshot since the
    /// last call: each needs entries below its log start.
    pub fn take_declined(&self) -> BTreeSet<NodeId> {
        self.declined
            .as_ref()
            .map(|d| std::mem::take(&mut *lock(d)))
            .unwrap_or_default()
    }

    /// The `Hello` of the incarnation running `slot` at `addr`: its node
    /// id and incarnation. It dials a connection of its own and closes it.
    pub async fn hello(&self, slot: &str, addr: &str) -> io::Result<Hello> {
        let dialed = connect(&self.tls, &self.endpoint, Target::Slot(slot), addr);
        match dialed.await {
            Ok((_, hello)) => Ok(hello),
            Err(Fail::Unreachable(e) | Fail::Network(e)) => Err(e),
        }
    }

    /// Forwards `envelope` to the voter `target` at `addr`, the leader
    /// as this replica knows it, on the control connection, and returns
    /// the stamp the leader gave it or why it gave none.
    pub async fn command(
        &self,
        target: NodeId,
        addr: &str,
        envelope: Envelope,
    ) -> io::Result<Result<Stamp, Forward>> {
        if self.endpoint.peer(target).is_none() {
            return Ok(Err(Forward::NotLeading));
        }
        let link = lock(&self.links).entry(target).or_default().clone();
        let (tls, endpoint, addr) = (self.tls.clone(), self.endpoint.clone(), addr.to_string());
        let dial = || async move { dial(&tls, &endpoint, target, &addr).await };
        let conn = link.control.connection(dial).await.map_err(|f| match f {
            Fail::Unreachable(e) | Fail::Network(e) => e,
        })?;
        match conn.call(Call::Command(envelope)).await? {
            Answer::Command(answer) => Ok(answer),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "an answer to another call",
            )),
        }
    }

    /// Asks the voter `target` at `addr` for its core, on the transfer
    /// connection it shares with snapshots. The donor answers once it
    /// copied its core, which may take ticks, and sends it in chunks. A
    /// head announcing more than `max` bytes, the component's declared
    /// largest signal state, or more than [`CORE_MAX`], is refused as too
    /// large before any chunk is taken. Dropping the call leaves the
    /// connection open: the chunks still coming are read and dropped, and
    /// a snapshot sent on it goes on. An answer out of order closes it.
    pub async fn core(
        &self,
        target: NodeId,
        addr: &str,
        request: CoreRequest,
        max: usize,
    ) -> io::Result<Result<Core, CoreRefused>> {
        let link = lock(&self.links).entry(target).or_default().clone();
        let (tls, endpoint, addr) = (self.tls.clone(), self.endpoint.clone(), addr.to_string());
        let dial = || async move { dial(&tls, &endpoint, target, &addr).await };
        let conn = link.transfer.connection(dial).await.map_err(|f| match f {
            Fail::Unreachable(e) | Fail::Network(e) => e,
        })?;
        let invalid = |what| {
            conn.close();
            io::Error::new(io::ErrorKind::InvalidData, what)
        };
        let mut answers = conn.answers(Call::Core(request)).await?;
        let head = match answers.next().await? {
            Answer::Core(Ok(head)) => head,
            Answer::Core(Err(refused)) => return Ok(Err(refused)),
            _ => return Err(invalid("a core call answered with another kind")),
        };
        if head.len > max.min(CORE_MAX) as u64 {
            return Ok(Err(CoreRefused::TooLarge { bytes: head.len }));
        }
        let mut bytes = Vec::with_capacity(head.len as usize);
        while (bytes.len() as u64) < head.len {
            match answers.next().await? {
                Answer::CoreChunk(c) if (bytes.len() + c.len()) as u64 <= head.len => {
                    bytes.extend_from_slice(&c)
                }
                _ => return Err(invalid("a core chunk past the head's length")),
            }
        }
        Ok(Ok(Core {
            k0: head.k0,
            next: head.next,
            compute_version: head.compute_version,
            bytes,
        }))
    }
}

impl RaftNetworkFactory<TypeConfig> for Network {
    type Network = Peer;

    async fn new_client(&mut self, target: NodeId, node: &Member) -> Peer {
        let link = lock(&self.links).entry(target).or_default().clone();
        Peer {
            target,
            addr: node.addr.clone(),
            link,
            tls: self.tls.clone(),
            endpoint: self.endpoint.clone(),
            budget: Budget::default(),
            declined: self.declined.clone(),
        }
    }
}

#[derive(Default)]
struct Link {
    control: Channel,
    transfer: Channel,
}

/// A client of one peer, as openraft uses it.
pub struct Peer {
    target: NodeId,
    addr: String,
    link: Arc<Link>,
    tls: TlsConnector,
    endpoint: Endpoint,
    budget: Budget,
    declined: Option<Declined>,
}

/// The entry bytes an append carries. openraft gives up on an append after
/// one heartbeat interval, so an append the deadline cuts off halves the
/// budget, down to [`APPEND_MIN`]. An append that carried at least half the
/// budget and was answered within a quarter of its deadline doubles it, up
/// to [`APPEND_MAX`].
struct Budget {
    bytes: usize,
    waiting: bool,
}

impl Default for Budget {
    fn default() -> Self {
        Budget {
            bytes: APPEND_MAX,
            waiting: false,
        }
    }
}

impl Budget {
    fn start(&mut self) -> usize {
        if self.waiting {
            self.bytes = (self.bytes / 2).max(APPEND_MIN);
        }
        self.waiting = true;
        self.bytes
    }

    /// The append returned: `carried` is what it carried if it was
    /// answered, and 0 if it failed.
    fn returned(&mut self, carried: usize, took: Duration, deadline: Duration) {
        self.waiting = false;
        if carried >= self.bytes / 2 && took < deadline / 4 {
            self.bytes = (self.bytes * 2).min(APPEND_MAX);
        }
    }
}

/// How many entries from the front fit in `budget` bytes, at least one, and
/// their bytes.
fn fitting(entries: &[Entry<TypeConfig>], budget: usize) -> (usize, usize) {
    let mut bytes = 0;
    for (n, entry) in entries.iter().enumerate() {
        let size = postcard::serialize_with_flavor::<_, _, usize>(
            entry,
            postcard::ser_flavors::Size::default(),
        )
        .unwrap_or(usize::MAX);
        if n > 0 && bytes + size > budget {
            return (n, bytes);
        }
        bytes = bytes.saturating_add(size);
    }
    (entries.len(), bytes)
}

/// Why a call got no answer. A refused TCP connection and a peer that
/// refused this voter's wire version are `Unreachable`, on which openraft
/// backs off; anything else, a timeout included, is retried at the next
/// heartbeat.
#[derive(Debug)]
pub(crate) enum Fail {
    Unreachable(io::Error),
    Network(io::Error),
}

impl Fail {
    fn rpc<E: std::error::Error>(self) -> RPCError<NodeId, Member, E> {
        match self {
            Fail::Unreachable(e) => RPCError::Unreachable(Unreachable::new(&e)),
            Fail::Network(e) => RPCError::Network(NetworkError::new(&e)),
        }
    }
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Self {
        Fail::Network(e)
    }
}

impl Peer {
    /// Makes `call` on the transfer connection if it is a snapshot chunk, and
    /// on the control connection otherwise.
    async fn call(&self, call: Call) -> Result<Answer, Fail> {
        let channel = match call {
            Call::Snapshot(_) | Call::Core(_) => &self.link.transfer,
            Call::Vote(_) | Call::Append(_) | Call::Command(_) => &self.link.control,
        };
        let (tls, endpoint) = (self.tls.clone(), self.endpoint.clone());
        let (target, addr) = (self.target, self.addr.clone());
        let dial = || async move { dial(&tls, &endpoint, target, &addr).await };
        Ok(channel.connection(dial).await?.call(call).await?)
    }

    fn remote<E: std::error::Error>(
        &self,
        e: RaftError<NodeId, E>,
    ) -> RPCError<NodeId, Member, RaftError<NodeId, E>> {
        RPCError::RemoteError(RemoteError::new(self.target, e))
    }
}

fn mismatch<E: std::error::Error>(answer: Answer) -> RPCError<NodeId, Member, E> {
    let e = io::Error::new(
        io::ErrorKind::InvalidData,
        format!("answer of another kind: {answer:?}"),
    );
    RPCError::Network(NetworkError::new(&e))
}

impl RaftNetwork<TypeConfig> for Peer {
    /// Sends the entries that fit in the budget. When that is not all of
    /// them, a success matches only the entries sent, and openraft sends the
    /// rest at once in the next call.
    async fn append_entries(
        &mut self,
        mut rpc: AppendEntriesRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<AppendEntriesResponse<NodeId>, RPCError<NodeId, Member, RaftError<NodeId>>> {
        let (sent, bytes) = fitting(&rpc.entries, self.budget.start());
        let cut = sent < rpc.entries.len();
        rpc.entries.truncate(sent);
        let last = rpc.entries.last().map(|e| e.log_id);
        let started = Instant::now();
        let answer = self.call(Call::Append(rpc)).await;
        let carried = if answer.is_ok() { bytes } else { 0 };
        self.budget
            .returned(carried, started.elapsed(), option.hard_ttl());
        match answer.map_err(Fail::rpc)? {
            Answer::Append(Ok(AppendEntriesResponse::Success)) if cut => {
                Ok(AppendEntriesResponse::PartialSuccess(last))
            }
            Answer::Append(r) => r.map_err(|e| self.remote(e)),
            other => Err(mismatch(other)),
        }
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<NodeId>,
        _: RPCOption,
    ) -> Result<VoteResponse<NodeId>, RPCError<NodeId, Member, RaftError<NodeId>>> {
        match self.call(Call::Vote(rpc)).await.map_err(Fail::rpc)? {
            Answer::Vote(r) => r.map_err(|e| self.remote(e)),
            other => Err(mismatch(other)),
        }
    }

    async fn install_snapshot(
        &mut self,
        rpc: InstallSnapshotRequest<TypeConfig>,
        _: RPCOption,
    ) -> Result<
        InstallSnapshotResponse<NodeId>,
        RPCError<NodeId, Member, RaftError<NodeId, InstallSnapshotError>>,
    > {
        if let Some(declined) = &self.declined {
            lock(declined).insert(self.target);
            let e = io::Error::other("a witness sends no snapshot");
            return Err(RPCError::Unreachable(Unreachable::new(&e)));
        }
        match self.call(Call::Snapshot(rpc)).await.map_err(Fail::rpc)? {
            Answer::Snapshot(r) => r.map_err(|e| self.remote(e)),
            other => Err(mismatch(other)),
        }
    }
}

/// Connects to `target` at `addr`.
async fn dial(
    tls: &TlsConnector,
    endpoint: &Endpoint,
    target: NodeId,
    addr: &str,
) -> Result<Conn, Fail> {
    let (stream, _) = connect(tls, endpoint, Target::Node(target), addr).await?;
    Ok(Conn::start(stream, endpoint.epochs.clone(), target))
}

/// Dials `target` at `addr` and exchanges `Hello`s with it, within
/// [`HELLO_WITHIN`]. A peer that refused this voter is not dialed again
/// until its backoff passed.
pub(crate) async fn connect(
    tls: &TlsConnector,
    endpoint: &Endpoint,
    target: Target<'_>,
    addr: &str,
) -> Result<(client::TlsStream<TcpStream>, Hello), Fail> {
    if let Target::Node(target) = target
        && endpoint.backing_off(target)
    {
        let e = io::Error::new(io::ErrorKind::ConnectionRefused, "refused this voter");
        return Err(Fail::Unreachable(e));
    }
    let deadline = Instant::now() + HELLO_WITHIN;
    let tcp = tokio::time::timeout_at(deadline, reach(addr))
        .await
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
        .map_err(|e| match e.kind() {
            io::ErrorKind::ConnectionRefused => Fail::Unreachable(e),
            _ => Fail::Network(e),
        })?;
    let greeted = tokio::time::timeout_at(deadline, greet_target(tcp, tls, endpoint, target, addr));
    let (stream, theirs) = greeted
        .await
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
        .inspect_err(|e| match target {
            Target::Slot(slot) => endpoint.series.tls_failed(slot, e),
            Target::Node(node) => {
                let slot = endpoint.peer(node).map_or(String::new(), |h| h.slot);
                endpoint.series.tls_failed(&slot, e);
            }
        })?;
    endpoint.meet(theirs.clone()).map_err(Fail::Unreachable)?;
    Ok((stream, theirs))
}

/// Looks `addr` up and connects to the first of its addresses that takes
/// the dial within [`CONNECT_WITHIN`].
async fn reach(addr: &str) -> io::Result<TcpStream> {
    let mut last = io::ErrorKind::NotFound.into();
    for at in tokio::net::lookup_host(addr).await? {
        match tokio::time::timeout(CONNECT_WITHIN, TcpStream::connect(at)).await {
            Ok(Ok(tcp)) => return Ok(tcp),
            Ok(Err(e)) => last = e,
            Err(_) => last = io::ErrorKind::TimedOut.into(),
        }
    }
    Err(last)
}

/// The TLS handshake and the `Hello` exchange of a dialed connection. A
/// peer whose `Hello` names another node is not `target`, so its
/// connection is dropped.
async fn greet_target(
    tcp: TcpStream,
    tls: &TlsConnector,
    endpoint: &Endpoint,
    target: Target<'_>,
    addr: &str,
) -> io::Result<(client::TlsStream<TcpStream>, Hello)> {
    tcp.set_nodelay(true)?;
    keep_alive(&tcp)?;
    let host = addr.rsplit_once(':').map_or(addr, |(host, _)| host);
    let name = ServerName::try_from(host.trim_matches(['[', ']']).to_string())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut stream = tls.connect(name, tcp).await?;
    write_hello(&mut stream, &endpoint.hello).await?;
    let theirs = read_hello(&mut stream).await?;
    let refuse = |why: String| Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
    let expected = match target {
        Target::Node(node) => theirs.node == node,
        Target::Slot(slot) => theirs.slot == slot,
    };
    if !expected {
        return refuse(format!(
            "{addr} is node {} of slot {:?}, not {target:?}",
            theirs.node, theirs.slot
        ));
    }
    let Some(cert) = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|c| c.first())
    else {
        return refuse(format!("{addr} presents no certificate"));
    };
    pki::admit(&endpoint.hello, cert, &theirs)?;
    Ok((stream, theirs))
}

/// One connection, dialed when first needed and again once it closed. A
/// dial runs as a task of its own: a call that gives up while it waits, as
/// openraft gives up on an append after one heartbeat interval, leaves the
/// dial going, and the calls after it take the connection it makes.
#[derive(Default)]
struct Channel {
    conn: Arc<tokio::sync::Mutex<Option<Arc<Conn>>>>,
}

impl Channel {
    async fn connection<F, D>(&self, dial: D) -> Result<Arc<Conn>, Fail>
    where
        D: FnOnce() -> F,
        F: Future<Output = Result<Conn, Fail>> + Send + 'static,
    {
        let mut slot = self.conn.clone().lock_owned().await;
        if let Some(conn) = slot.as_ref().filter(|c| c.is_open()) {
            return Ok(conn.clone());
        }
        let dialed = dial();
        let dialing = tokio::spawn(async move {
            let conn = Arc::new(dialed.await?);
            *slot = Some(conn.clone());
            Ok(conn)
        });
        dialing
            .await
            .map_err(|e| Fail::Network(io::Error::other(e)))?
    }
}

/// A connection: calls go out with fresh ids, a reader task hands each
/// answer to the call waiting for its id.
struct Conn {
    writer: tokio::sync::Mutex<Box<dyn AsyncWrite + Send + Unpin>>,
    epochs: Epochs,
    waiting: Arc<Mutex<Waiting>>,
    next: AtomicU64,
    reader: JoinHandle<()>,
}

struct Waiting {
    open: bool,
    calls: HashMap<u64, Waiter>,
    /// Since when a call given up on this connection has had no frame
    /// read after it.
    silent_since: Option<tokio::time::Instant>,
}

/// Where the answers to one call go: a call takes one, a core call takes
/// several.
enum Waiter {
    One(oneshot::Sender<Answer>),
    Many(mpsc::UnboundedSender<Answer>),
}

impl Conn {
    /// A connection to `target` over `stream`, its frames carrying and
    /// admitted by `epochs`. An answer of another epoch is refused before
    /// it is decoded and closes the connection.
    fn start<S: AsyncRead + AsyncWrite + Send + 'static>(
        stream: S,
        epochs: Epochs,
        target: NodeId,
    ) -> Conn {
        let (mut r, w) = tokio::io::split(stream);
        let waiting = Arc::new(Mutex::new(Waiting {
            open: true,
            calls: HashMap::new(),
            silent_since: None,
        }));
        let shared = waiting.clone();
        let admits = epochs.clone();
        let reader = tokio::spawn(async move {
            while let Ok((epoch, body)) = read_epoch_frame(&mut r).await {
                if !admits.admit(Kind::Answer, target, epoch).unwrap_or(false) {
                    break;
                }
                let Ok(Response { id, answer }) = decode(&body) else {
                    break;
                };
                let mut g = lock(&shared);
                g.silent_since = None;
                match g.calls.remove(&id) {
                    Some(Waiter::One(call)) => {
                        let _ = call.send(answer);
                    }
                    Some(Waiter::Many(call)) if call.send(answer).is_ok() => {
                        g.calls.insert(id, Waiter::Many(call));
                    }
                    Some(Waiter::Many(_)) | None => {}
                }
            }
            let mut g = lock(&shared);
            g.open = false;
            g.calls.clear();
        });
        Conn {
            writer: tokio::sync::Mutex::new(Box::new(w)),
            epochs,
            waiting,
            next: AtomicU64::new(0),
            reader,
        }
    }

    fn is_open(&self) -> bool {
        lock(&self.waiting).open
    }

    fn close(&self) {
        lock(&self.waiting).open = false;
    }

    async fn call(&self, call: Call) -> io::Result<Answer> {
        let (tx, rx) = oneshot::channel();
        let _pending = self.send(call, Waiter::One(tx)).await?;
        rx.await
            .map_err(|_| io::Error::from(io::ErrorKind::ConnectionAborted))
    }

    /// Makes `call`, whose answers come in several frames.
    async fn answers(&self, call: Call) -> io::Result<Answers<'_>> {
        let (tx, rx) = mpsc::unbounded_channel();
        let pending = self.send(call, Waiter::Many(tx)).await?;
        let id = pending.id;
        std::mem::forget(pending);
        Ok(Answers { conn: self, id, rx })
    }

    /// Writes `call` with a fresh id, its answers going to `waiter`.
    async fn send(&self, call: Call, waiter: Waiter) -> io::Result<Pending<'_>> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        {
            let mut g = lock(&self.waiting);
            if !g.open {
                return Err(io::ErrorKind::NotConnected.into());
            }
            g.calls.insert(id, waiter);
        }
        let mut pending = Pending {
            conn: self,
            id,
            written: false,
        };
        let mut writer = self.writer.lock().await;
        // A call cut off while it was written, behind which this one
        // waited, left part of a frame.
        if !self.is_open() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        write_epoch_frame(&mut *writer, self.epochs.header(), &Request { id, call }).await?;
        pending.written = true;
        Ok(pending)
    }
}

/// The answers to a call that takes several, once the call is written.
/// Dropped, it stops taking them and leaves the connection open: the call
/// only reads the peer's state, and the answers still coming are dropped.
struct Answers<'a> {
    conn: &'a Conn,
    id: u64,
    rx: mpsc::UnboundedReceiver<Answer>,
}

impl Answers<'_> {
    async fn next(&mut self) -> io::Result<Answer> {
        self.rx
            .recv()
            .await
            .ok_or_else(|| io::ErrorKind::ConnectionAborted.into())
    }
}

impl Drop for Answers<'_> {
    fn drop(&mut self) {
        lock(&self.conn.waiting).calls.remove(&self.id);
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// A call in flight. Dropped while it is written, it closes the
/// connection, whose stream may then hold part of a frame. Dropped once
/// written, as when openraft gives up on an append after one heartbeat
/// interval, it stops waiting for the answer and leaves the connection
/// open: the reader drops an answer no call waits for, and the next call
/// goes out on the same connection instead of dialing anew. A call given
/// up once no frame was read for [`HELLO_WITHIN`] since the first call
/// given up before it closes the connection: a peer whose host died
/// sends no FIN or RST, and is dialed anew rather than written to for as
/// long as TCP retransmits. A slow peer keeps its connection, as its late
/// answers are read.
struct Pending<'a> {
    conn: &'a Conn,
    id: u64,
    written: bool,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let mut g = lock(&self.conn.waiting);
        let given_up = g.calls.remove(&self.id).is_some();
        if !self.written {
            g.open = false;
        } else if given_up {
            let now = tokio::time::Instant::now();
            match g.silent_since {
                None => g.silent_since = Some(now),
                Some(since) if now - since > HELLO_WITHIN => g.open = false,
                Some(_) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use openraft::raft::VoteRequest;
    use openraft::{CommittedLeaderId, EntryPayload, LogId, SnapshotMeta, Vote};
    use tokio::io::DuplexStream;
    use tokio_rustls::rustls::{ClientConfig, RootCertStore};

    use super::*;
    use crate::entry::CommandId;
    use crate::join::{CoreHead, Failed};
    use crate::wire::{HEADER, WIRE, epoch_frame};
    use serde::Serialize;
    use serde::de::DeserializeOwned;

    // The kernel ends an idle connection of a host that is gone only with
    // both options set, read back here from an accepted socket.
    #[tokio::test]
    async fn an_accepted_connection_is_probed_while_idle() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        drop(TcpStream::connect(listener.local_addr().unwrap()).await);
        let (tcp, _) = listener.accept().await.unwrap();
        // The peer closed, so the handshake fails; the options stay.
        let tcp = tcp.into_std().unwrap();
        let taken = TcpStream::from_std(tcp.try_clone().unwrap()).unwrap();
        #[expect(
            deprecated,
            reason = "deprecated for lacking post-quantum key exchange; ring builds with a C compiler alone"
        )]
        let ring = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let tls = tokio_rustls::rustls::ServerConfig::builder_with_provider(ring)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(
                tokio_rustls::rustls::server::ResolvesServerCertUsingSni::new(),
            ));
        let (endpoint, _) = Endpoint::new(hello(1, WIRE), false);
        let accepted = accept(taken, &Arc::new(tls).into(), &endpoint).await;
        assert!(accepted.is_err());
        assert_probed(&tcp);
    }

    // The far end of a call that waits for its answer sends nothing once
    // its host is gone, and nothing is left to retransmit to it.
    #[tokio::test]
    async fn a_dialed_connection_is_probed_while_idle() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let tcp = TcpStream::connect(&addr).await.unwrap();
        let tcp = tcp.into_std().unwrap();
        let taken = TcpStream::from_std(tcp.try_clone().unwrap()).unwrap();
        // The peer closes, so the handshake fails; the options stay.
        drop(listener.accept().await.unwrap());
        let (endpoint, _) = Endpoint::new(hello(1, WIRE), false);
        let greeted = greet_target(taken, &tls(), &endpoint, Target::Node(2), &addr).await;
        assert!(greeted.is_err());
        assert_probed(&tcp);
    }

    /// Asserts both options of [`keep_alive`] on `tcp`.
    fn assert_probed(tcp: &std::net::TcpStream) {
        use std::os::fd::AsRawFd;
        for (level, name, set) in [
            (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
            (libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 60),
        ] {
            let mut value: libc::c_int = 0;
            let mut len = size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: `tcp` owns the descriptor, and `value` and `len`
            // describe one c_int to write to.
            let r = unsafe {
                let to = (&raw mut value).cast();
                libc::getsockopt(tcp.as_raw_fd(), level, name, to, &mut len)
            };
            assert_eq!((r, value), (0, set));
        }
    }

    use tokio::io::AsyncWriteExt;

    /// Reads a frame of no epoch, as the far end of a connection.
    async fn read_frame<T: DeserializeOwned>(r: &mut (impl AsyncRead + Unpin)) -> io::Result<T> {
        let (epoch, body) = read_epoch_frame(r).await?;
        assert_eq!(epoch, NO_EPOCH);
        decode(&body)
    }

    /// Writes a frame of no epoch, as the far end of a connection.
    async fn write_frame<T: Serialize>(w: &mut (impl AsyncWrite + Unpin), v: &T) -> io::Result<()> {
        write_epoch_frame(w, NO_EPOCH, v).await
    }

    // A fresh voter admits every report, below its bar too: the restart
    // rules read every slot's, and a floor lapses only on what the slot
    // it voted for reports. A voter in a group admits reports of its own
    // epoch and of none, and refuses the rest.
    #[test]
    fn a_fresh_voter_admits_a_report_of_any_epoch() {
        let epochs = Epochs::default();
        epochs.set(None, 40, 40);
        for epoch in [NO_EPOCH, 7, 40, 90] {
            assert!(epochs.admit(Kind::Report, 2, epoch).unwrap(), "{epoch}");
        }
        assert!(
            !epochs.admit(Kind::Call, 2, 7).unwrap(),
            "a call below the bar"
        );
        epochs.set(Some(40), 40, 40);
        for (epoch, admitted) in [(NO_EPOCH, true), (40, true), (7, false), (90, false)] {
            assert_eq!(
                epochs.admit(Kind::Report, 2, epoch).unwrap(),
                admitted,
                "{epoch}"
            );
        }
    }

    // A connection's calls carry its group epoch, and an answer of another
    // epoch is refused before its body is decoded: the connection closes,
    // the call fails and the epoch is noted for the owner. An answer of
    // its own epoch is taken.
    #[tokio::test]
    async fn an_answer_of_another_epoch_is_refused_before_it_is_decoded() {
        let epochs = Epochs::default();
        epochs.set(Some(5), 0, 0);
        let (near, mut far) = tokio::io::duplex(1 << 16);
        let conn = Conn::start(near, epochs.clone(), 2);
        let peer = tokio::spawn(async move {
            let (epoch, body) = read_epoch_frame(&mut far).await.unwrap();
            assert_eq!(epoch, 5);
            let Request { id, .. } = decode(&body).unwrap();
            write_epoch_frame(
                &mut far,
                5,
                &Response {
                    id,
                    answer: vote_answer(1),
                },
            )
            .await
            .unwrap();
            read_epoch_frame(&mut far).await.unwrap();
            // A body no decoder takes: refused by its header alone.
            let mut frame = epoch_frame(6, &()).unwrap();
            frame[..4].copy_from_slice(&3u32.to_le_bytes());
            frame.extend_from_slice(&[0xff; 3]);
            assert_eq!(frame.len(), HEADER + 3);
            far.write_all(&frame).await.unwrap();
            far
        });
        assert_eq!(term_of(conn.call(vote_call(1)).await.unwrap()), 1);
        assert!(conn.call(vote_call(2)).await.is_err());
        assert!(!conn.is_open());
        assert_eq!(epochs.take_refused(), BTreeMap::from([(2, 6)]));
        drop(peer.await.unwrap());
    }

    fn vote_call(term: u64) -> Call {
        Call::Vote(VoteRequest::new(Vote::new(term, 1), None))
    }

    fn vote_answer(term: u64) -> Answer {
        Answer::Vote(Ok(VoteResponse::new(Vote::new(term, 2), None, true)))
    }

    #[test]
    fn a_call_naming_another_node_is_refused() {
        assert!(called_by(1, &vote_call(3)).is_ok());
        let refused = called_by(2, &vote_call(3)).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        let append = AppendEntriesRequest {
            vote: Vote::new_committed(3, 1),
            prev_log_id: None,
            entries: vec![],
            leader_commit: None,
        };
        assert!(called_by(1, &Call::Append(append.clone())).is_ok());
        assert!(called_by(2, &Call::Append(append)).is_err());
        let (mut envelope, _) = crate::timeline::tests::command(1, None, 0);
        envelope.received.replica = 3;
        assert!(called_by(3, &Call::Command(envelope.clone())).is_ok());
        let refused = called_by(2, &Call::Command(envelope)).unwrap_err();
        assert!(refused.to_string().contains("calls as node 3"), "{refused}");
    }

    fn term_of(answer: Answer) -> u64 {
        match answer {
            Answer::Vote(Ok(r)) => r.vote.leader_id().term,
            other => panic!("{other:?}"),
        }
    }

    fn hello(node: NodeId, wire: Wire) -> Hello {
        Hello {
            slot: String::new(),
            incarnation_seq: 0,
            node,
            wire,
            digests: vec![],
            seat: None,
        }
    }

    fn entries(count: u64, size: usize) -> Vec<Entry<TypeConfig>> {
        (1..=count)
            .map(|i| Entry {
                log_id: LogId::new(CommittedLeaderId::new(1, 1), i),
                payload: EntryPayload::Normal(vec![0; size]),
            })
            .collect()
    }

    /// Control and transfer connections already open, to the far ends
    /// returned beside them.
    fn open_link() -> (Arc<Link>, DuplexStream, DuplexStream) {
        let (control, control_far) = tokio::io::duplex(1 << 16);
        let (transfer, transfer_far) = tokio::io::duplex(1 << 16);
        let open = |near| Channel {
            conn: Arc::new(tokio::sync::Mutex::new(Some(Arc::new(Conn::start(
                near,
                Epochs::default(),
                2,
            ))))),
        };
        let link = Link {
            control: open(control),
            transfer: open(transfer),
        };
        (Arc::new(link), control_far, transfer_far)
    }

    fn tls() -> TlsConnector {
        #[expect(
            deprecated,
            reason = "deprecated for lacking post-quantum key exchange; ring builds with a C compiler alone"
        )]
        let provider = tokio_rustls::rustls::crypto::ring::default_provider();
        let tls = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth();
        TlsConnector::from(Arc::new(tls))
    }

    /// A client over `link`, as openraft asks for one per replication
    /// stream.
    fn peer(link: &Arc<Link>) -> Peer {
        Peer {
            target: 2,
            addr: "127.0.0.1:1".into(),
            link: link.clone(),
            tls: tls(),
            endpoint: Endpoint::new(hello(1, WIRE), false).0,
            budget: Budget::default(),
            declined: None,
        }
    }

    fn core_head(len: u64) -> CoreHead {
        CoreHead {
            k0: 0,
            next: 0,
            compute_version: 1,
            len,
        }
    }

    /// Asks voter 2 for its core over an open transfer connection, whose
    /// far end answers with `answers` and then hangs up or stays. Returns
    /// the result, and whether the connection is open after it.
    async fn ask_core(
        answers: Vec<Answer>,
        hang_up: bool,
    ) -> (io::Result<Result<Core, CoreRefused>>, bool) {
        ask_core_of(answers, hang_up, CORE_MAX).await
    }

    /// [`ask_core`] by a joiner that takes at most `max` bytes.
    async fn ask_core_of(
        answers: Vec<Answer>,
        hang_up: bool,
        max: usize,
    ) -> (io::Result<Result<Core, CoreRefused>>, bool) {
        let (link, _, mut far) = open_link();
        let conn = link.transfer.conn.lock().await.clone().unwrap();
        let network = Network::new(tls(), Endpoint::new(hello(1, WIRE), false).0);
        lock(&network.links).insert(2, link);
        let donor = tokio::spawn(async move {
            let Request { id, call } = read_frame(&mut far).await.unwrap();
            assert!(matches!(call, Call::Core(_)), "{call:?}");
            for answer in answers {
                write_frame(&mut far, &Response { id, answer })
                    .await
                    .unwrap();
            }
            (!hang_up).then_some(far)
        });
        let request = CoreRequest { horizon: 0 };
        let asked = network.core(2, "127.0.0.1:1", request, max);
        let got = tokio::time::timeout(Duration::from_secs(5), asked).await;
        let _far = donor.await.unwrap();
        (got.expect("the core call ends"), conn.is_open())
    }

    fn opt() -> RPCOption {
        RPCOption::new(Duration::from_secs(5))
    }

    /// Reads one request from `far` and answers it with `answer`.
    async fn answer_one(far: &mut DuplexStream, answer: Answer) -> Call {
        let Request { id, call } = read_frame(far).await.unwrap();
        write_frame(far, &Response { id, answer }).await.unwrap();
        call
    }

    #[tokio::test]
    async fn answers_reach_their_calls_in_any_order() {
        let (near, mut far) = tokio::io::duplex(1 << 16);
        let conn = Conn::start(near, Epochs::default(), 2);
        let peer = tokio::spawn(async move {
            let first: Request = read_frame(&mut far).await.unwrap();
            let second: Request = read_frame(&mut far).await.unwrap();
            for req in [second, first] {
                let Call::Vote(v) = req.call else { panic!() };
                let answer = vote_answer(v.vote.leader_id().term);
                write_frame(&mut far, &Response { id: req.id, answer })
                    .await
                    .unwrap();
            }
            far
        });

        let (a, b) = tokio::join!(conn.call(vote_call(1)), async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            conn.call(vote_call(2)).await
        });
        assert_eq!(term_of(a.unwrap()), 1);
        assert_eq!(term_of(b.unwrap()), 2);
        assert!(conn.is_open());
        drop(peer.await.unwrap());
    }

    // A call given up while it is written closes its connection: the
    // stream then holds part of a frame, so no later call goes out on it.
    #[tokio::test]
    async fn a_call_given_up_while_written_closes_its_connection() {
        let (near, _far) = tokio::io::duplex(4);
        let conn = Conn::start(near, Epochs::default(), 2);
        let timed_out =
            tokio::time::timeout(Duration::from_millis(20), conn.call(vote_call(1))).await;
        assert!(timed_out.is_err());
        assert!(!conn.is_open());
        assert_eq!(
            conn.call(vote_call(2)).await.unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
    }

    // A call that waited for the writer behind one given up while it was
    // written does not go out after that call's part of a frame.
    #[tokio::test]
    async fn a_call_queued_behind_a_cut_off_write_is_not_sent() {
        let (near, _far) = tokio::io::duplex(4);
        let conn = Conn::start(near, Epochs::default(), 2);
        let mut first = Box::pin(conn.call(vote_call(1)));
        let mut second = Box::pin(conn.call(vote_call(2)));
        tokio::select! {
            biased;
            _ = &mut first => panic!("the first call ended"),
            _ = &mut second => panic!("the second call ended"),
            () = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
        drop(first);
        let second = tokio::time::timeout(Duration::from_secs(1), second).await;
        let refused = second.expect("the second call is not written");
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::NotConnected);
    }

    // A core call dropped before its last chunk leaves the connection open
    // for the snapshot chunks it carries; the chunks still coming are
    // dropped.
    #[tokio::test]
    async fn a_core_call_given_up_keeps_its_connection() {
        let (near, mut far) = tokio::io::duplex(1 << 16);
        let conn = Conn::start(near, Epochs::default(), 2);
        let mut answers = conn.answers(Call::Core(CoreRequest { horizon: 0 })).await;
        let Request { id, .. } = read_frame(&mut far).await.unwrap();
        for answer in [Answer::Core(Ok(core_head(2))), Answer::CoreChunk(vec![1])] {
            write_frame(&mut far, &Response { id, answer })
                .await
                .unwrap();
        }
        let answers_ref = answers.as_mut().unwrap();
        assert!(matches!(answers_ref.next().await, Ok(Answer::Core(Ok(_)))));
        drop(answers);
        let rest = Answer::CoreChunk(vec![2]);
        write_frame(&mut far, &Response { id, answer: rest })
            .await
            .unwrap();
        let (voted, call) = tokio::join!(conn.call(vote_call(3)), async {
            let Request { id, call } = read_frame(&mut far).await.unwrap();
            let answer = vote_answer(3);
            write_frame(&mut far, &Response { id, answer })
                .await
                .unwrap();
            call
        });
        assert!(matches!(call, Call::Vote(_)));
        assert_eq!(term_of(voted.unwrap()), 3);
        assert!(conn.is_open());
    }

    // A connection dropped mid-core ends the call with the io error, the
    // bytes taken so far dropped, and the joiner retries it as a transfer
    // that failed.
    #[tokio::test]
    async fn a_connection_dropped_mid_core_fails_the_transfer() {
        let answers = vec![Answer::Core(Ok(core_head(3))), Answer::CoreChunk(vec![1])];
        let (got, open) = ask_core(answers, true).await;
        let e = got.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted);
        assert!(!open);
        let failed = Failed::from(e);
        assert!(matches!(failed, Failed::Transfer(_)), "{failed:?}");
        assert!(failed.retries());
    }

    // An answer out of order closes the connection: a chunk before the
    // head, a second head, or a chunk past the head's length.
    #[tokio::test]
    async fn a_core_answer_out_of_order_closes_the_connection() {
        let head = || Answer::Core(Ok(core_head(2)));
        let cases = [
            vec![Answer::CoreChunk(vec![1, 2])],
            vec![head(), head()],
            vec![
                head(),
                Answer::CoreChunk(vec![1]),
                Answer::CoreChunk(vec![2, 3]),
            ],
        ];
        for (case, answers) in cases.into_iter().enumerate() {
            let (got, open) = ask_core(answers, false).await;
            let e = got.unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "case {case}");
            assert!(!open, "case {case}");
        }
    }

    // The joiner refuses a head announcing more than its declared largest
    // signal state, or than CORE_MAX whatever it declares, before it takes
    // a chunk, as a donor of another build might send, and keeps the
    // connection.
    #[tokio::test]
    async fn a_core_head_past_the_declared_size_is_refused_by_the_joiner() {
        for (max, len) in [(1 << 20, (1 << 20) + 1), (usize::MAX, CORE_MAX + 1)] {
            let head = vec![Answer::Core(Ok(core_head(len as u64)))];
            let (got, open) = ask_core_of(head, false, max).await;
            let bytes = len as u64;
            assert_eq!(got.unwrap(), Err(CoreRefused::TooLarge { bytes }));
            assert!(open);
        }
    }

    // A donor answers a core request with the core its owner copied, at
    // most its declared largest signal state and of a tick starting at or
    // after the request's horizon; else, and while it donates nothing, it
    // refuses.
    fn forwarded(id: u8) -> Envelope {
        crate::timeline::tests::command(id, None, 0).0
    }

    // A forwarded command goes to the owner of the channel the endpoint
    // was given, which answers with the leader's stamp or refusal; with no
    // owner, or one that dropped the answer, it was taken by no leader.
    #[tokio::test]
    async fn a_forwarded_command_is_answered_by_the_owner_of_the_commands() {
        use crate::leader::Refused;
        let endpoint = Endpoint::new(hello(1, WIRE), false).0;
        let not_leading = Err(Forward::NotLeading);
        assert_eq!(endpoint.command(forwarded(1)).await, not_leading);
        let (commands, mut calls) = mpsc::channel(1);
        endpoint.take_commands(commands);
        let stamp = crate::timeline::tests::command(1, None, 7).1;
        let owner = tokio::spawn(async move {
            let call: CommandCall = calls.recv().await.unwrap();
            assert_eq!(call.envelope.id, CommandId([1; 16]));
            call.answer.send(Ok(stamp)).unwrap();
            let call: CommandCall = calls.recv().await.unwrap();
            let refused = Forward::Refused(Refused::TooFarAhead);
            call.answer.send(Err(refused)).unwrap();
            drop(calls.recv().await.unwrap());
        });
        assert_eq!(endpoint.command(forwarded(1)).await, Ok(stamp));
        assert_eq!(
            endpoint.command(forwarded(2)).await,
            Err(Forward::Refused(Refused::TooFarAhead))
        );
        assert_eq!(endpoint.command(forwarded(3)).await, not_leading, "dropped");
        owner.await.unwrap();
        assert_eq!(endpoint.command(forwarded(4)).await, not_leading, "closed");
    }

    // The receiving replica sends the command on the control connection
    // and takes the answer to it. A leader it never met gets none.
    #[tokio::test]
    async fn a_command_is_forwarded_on_the_control_connection() {
        let (link, mut far, _) = open_link();
        let network = Network::new(tls(), Endpoint::new(hello(1, WIRE), false).0);
        let answer = network.command(3, "127.0.0.1:1", forwarded(5)).await;
        assert_eq!(answer.unwrap(), Err(Forward::NotLeading));
        assert!(lock(&network.links).is_empty(), "nothing dialled");
        network.endpoint.meet(hello(2, WIRE)).unwrap();
        lock(&network.links).insert(2, link);
        let stamp = crate::timeline::tests::command(5, None, 9).1;
        let leader = tokio::spawn(async move {
            let Request { id, call } = read_frame(&mut far).await.unwrap();
            let Call::Command(envelope) = call else {
                panic!("{call:?}")
            };
            assert_eq!(envelope.id, CommandId([5; 16]));
            let answer = Answer::Command(Ok(stamp));
            write_frame(&mut far, &Response { id, answer })
                .await
                .unwrap();
        });
        let answer = network.command(2, "127.0.0.1:1", forwarded(5)).await;
        assert_eq!(answer.unwrap(), Ok(stamp));
        leader.await.unwrap();
    }

    #[tokio::test]
    async fn a_donor_answers_with_a_core_the_request_admits() {
        let endpoint = Endpoint::new(hello(1, WIRE), false).0;
        let request = CoreRequest { horizon: 40 };
        let refused = Err(CoreRefused::NotBuilt);
        assert_eq!(endpoint.core(request).await, refused, "donates nothing");
        let core = |next, len| Core {
            k0: 0,
            next,
            compute_version: 1,
            // Zeroed and never touched, so no page of it is written.
            bytes: vec![0; len],
        };
        let (cores, mut calls) = mpsc::channel(1);
        let max = 1 << 20;
        endpoint.donate(cores, max);
        let owner = tokio::spawn(async move {
            let answers = [
                None,
                Some(core(20, 1)),
                Some(core(40, max)),
                Some(core(40, max + 1)),
            ];
            for answer in answers {
                let call: CoreCall = calls.recv().await.unwrap();
                if let Some(core) = answer {
                    call.answer.send(Ok(core)).unwrap();
                }
            }
        });
        assert_eq!(endpoint.core(request).await, refused, "answer dropped");
        assert_eq!(endpoint.core(request).await, refused, "before the horizon");
        let fits = endpoint.core(request).await.unwrap();
        assert_eq!(fits.bytes.len(), max);
        let large = endpoint.core(request).await;
        let bytes = max as u64 + 1;
        assert_eq!(large, Err(CoreRefused::TooLarge { bytes }));
        owner.await.unwrap();
        assert_eq!(endpoint.core(request).await, refused, "channel closed");
    }

    #[tokio::test]
    async fn a_closed_connection_is_dialed_anew() {
        let channel = Channel::default();
        let dials = AtomicU64::new(0);
        let mut far_ends = Vec::new();
        let mut dial = || {
            dials.fetch_add(1, Ordering::Relaxed);
            let (near, far) = tokio::io::duplex(1 << 16);
            far_ends.push(far);
            async move { Ok(Conn::start(near, Epochs::default(), 2)) }
        };
        let first = channel.connection(&mut dial).await.unwrap();
        let again = channel.connection(&mut dial).await.unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        first.close();
        let fresh = channel.connection(&mut dial).await.unwrap();
        assert!(!Arc::ptr_eq(&first, &fresh));
        assert_eq!(dials.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn a_peer_hanging_up_fails_the_calls_waiting() {
        let (near, mut far) = tokio::io::duplex(1 << 16);
        let conn = Conn::start(near, Epochs::default(), 2);
        let hang_up = async move {
            let _: Request = read_frame(&mut far).await.unwrap();
            drop(far);
        };
        let (answer, ()) = tokio::join!(conn.call(vote_call(1)), hang_up);
        assert_eq!(answer.unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
        assert!(!conn.is_open());
    }

    // The witness's network declines a snapshot send before it dials, so
    // an engine never receives its metadata-only snapshot.
    #[tokio::test]
    async fn a_witness_sends_no_snapshot() {
        let (link, _control, _transfer) = open_link();
        let declined = Declined::default();
        let mut witness = Peer {
            declined: Some(declined.clone()),
            ..peer(&link)
        };
        let chunk = InstallSnapshotRequest {
            vote: Default::default(),
            meta: Default::default(),
            offset: 0,
            data: vec![1],
            done: true,
        };
        let sent = witness.install_snapshot(chunk, opt());
        let sent = tokio::time::timeout(Duration::from_secs(1), sent).await;
        assert!(
            matches!(sent, Ok(Err(RPCError::Unreachable(_)))),
            "{sent:?}"
        );
        assert_eq!(*lock(&declined), BTreeSet::from([2]));
    }

    // A snapshot chunk the peer is still taking holds up no vote or append.
    #[tokio::test]
    async fn snapshots_take_the_transfer_connection() {
        let (link, mut control, mut transfer) = open_link();
        let mut snapshots = peer(&link);
        let chunk = InstallSnapshotRequest {
            vote: Vote::new(1, 1),
            meta: SnapshotMeta::default(),
            offset: 0,
            data: vec![1; 100],
            done: true,
        };
        let snapshot = tokio::spawn(async move { snapshots.install_snapshot(chunk, opt()).await });
        let unanswered = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut transfer));
        let unanswered: Request = unanswered.await.expect("on transfer").unwrap();
        assert!(matches!(unanswered.call, Call::Snapshot(_)));

        let mut replication = peer(&link);
        let (voted, call) = tokio::join!(
            replication.vote(VoteRequest::new(Vote::new(2, 1), None), opt()),
            answer_one(&mut control, vote_answer(2))
        );
        assert!(matches!(call, Call::Vote(_)));
        assert!(voted.unwrap().vote_granted);
        let request = AppendEntriesRequest {
            vote: Vote::new(1, 1),
            prev_log_id: None,
            entries: entries(1, 10),
            leader_commit: None,
        };
        let success = Answer::Append(Ok(AppendEntriesResponse::Success));
        let (appended, call) = tokio::join!(
            replication.append_entries(request, opt()),
            answer_one(&mut control, success)
        );
        assert!(matches!(call, Call::Append(_)));
        assert_eq!(appended.unwrap(), AppendEntriesResponse::Success);
        assert!(!snapshot.is_finished());
        snapshot.abort();
    }

    #[tokio::test]
    async fn an_append_past_the_budget_sends_a_prefix() {
        let (link, mut control, _transfer) = open_link();
        let all = entries(300, 16 << 10);
        let request = AppendEntriesRequest {
            vote: Vote::new(1, 1),
            prev_log_id: None,
            entries: all.clone(),
            leader_commit: None,
        };
        let mut replication = peer(&link);
        let (appended, call) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                replication.append_entries(request, opt()),
                answer_one(
                    &mut control,
                    Answer::Append(Ok(AppendEntriesResponse::Success))
                )
            )
        })
        .await
        .expect("the append and its answer finish within 10 s");
        let Call::Append(sent) = call else {
            panic!("{call:?}")
        };
        assert!(!sent.entries.is_empty() && sent.entries.len() < all.len());
        let frame = crate::wire::frame(&Request {
            id: 0,
            call: Call::Append(sent.clone()),
        });
        assert!(frame.unwrap().len() <= APPEND_MAX + 1024);
        let last = sent.entries.last().unwrap().log_id;
        assert_eq!(
            appended.unwrap(),
            AppendEntriesResponse::PartialSuccess(Some(last))
        );
    }

    // Only a deadline cutting an append off halves the budget; an append
    // that fails on its own says nothing about its size.
    #[tokio::test]
    async fn the_deadline_cutting_an_append_off_halves_its_budget() {
        let (link, control, _transfer) = open_link();
        let mut replication = peer(&link);
        let request = || AppendEntriesRequest {
            vote: Vote::new(1, 1),
            prev_log_id: None,
            entries: entries(1, 10),
            leader_commit: None,
        };
        let deadline = Duration::from_millis(20);
        let cut_off = tokio::time::timeout(
            deadline,
            replication.append_entries(request(), RPCOption::new(deadline)),
        );
        assert!(cut_off.await.is_err());
        assert_eq!(replication.budget.start(), APPEND_MAX / 2);

        // With the peer gone, the next append fails at once.
        drop(control);
        let mut fresh = peer(&link);
        assert!(fresh.append_entries(request(), opt()).await.is_err());
        assert_eq!(fresh.budget.start(), APPEND_MAX);
    }

    // openraft gives up on an append after one heartbeat interval. An
    // answer later than that leaves the connection open: the answer is
    // dropped, and the next append goes out on the same connection rather
    // than a dial, which a slow peer would hold up as long.
    #[tokio::test]
    async fn an_append_answered_past_its_deadline_leaves_the_connection_open() {
        let (link, mut control, _transfer) = open_link();
        let mut replication = peer(&link);
        let request = || AppendEntriesRequest {
            vote: Vote::new(1, 1),
            prev_log_id: None,
            entries: entries(1, 10),
            leader_commit: None,
        };
        let success = || Answer::Append(Ok(AppendEntriesResponse::Success));
        let deadline = Duration::from_millis(20);
        let cut_off = tokio::time::timeout(
            deadline,
            replication.append_entries(request(), RPCOption::new(deadline)),
        );
        assert!(cut_off.await.is_err());
        let conflict = Answer::Append(Ok(AppendEntriesResponse::Conflict));
        let late = answer_one(&mut control, conflict).await;
        assert!(matches!(late, Call::Append(_)));
        let next = async {
            tokio::join!(
                replication.append_entries(request(), opt()),
                answer_one(&mut control, success())
            )
        };
        let (appended, call) = tokio::time::timeout(Duration::from_secs(10), next)
            .await
            .expect("the next append goes out on the connection");
        assert!(matches!(call, Call::Append(_)));
        assert_eq!(appended.unwrap(), AppendEntriesResponse::Success);
    }

    // A dial slower than a call connects: the calls that give up while it
    // runs leave it going, and a later one takes the connection it made,
    // with no second dial.
    #[tokio::test]
    async fn a_dial_slower_than_its_calls_connects() {
        let channel = Channel::default();
        let dials = AtomicU64::new(0);
        let mut far_ends = Vec::new();
        let mut dial = || {
            dials.fetch_add(1, Ordering::Relaxed);
            let (near, far) = tokio::io::duplex(1 << 16);
            far_ends.push(far);
            async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                Ok(Conn::start(near, Epochs::default(), 2))
            }
        };
        let deadline = Duration::from_millis(20);
        let mut connected = false;
        for _ in 0..100 {
            let call = tokio::time::timeout(deadline, channel.connection(&mut dial));
            if let Ok(conn) = call.await {
                connected = conn.unwrap().is_open();
                break;
            }
        }
        assert!(connected, "no call connected");
        assert_eq!(dials.load(Ordering::Relaxed), 1);
    }

    // A peer whose host died answers nothing and sends no FIN or RST. A
    // call given up once nothing was read for HELLO_WITHIN since the first
    // call given up closes the connection, and the next call dials anew.
    #[tokio::test(start_paused = true)]
    async fn a_connection_silent_past_the_bound_is_dialed_anew() {
        let channel = Channel::default();
        let dials = AtomicU64::new(0);
        let mut far_ends = Vec::new();
        let mut dial = || {
            dials.fetch_add(1, Ordering::Relaxed);
            let (near, far) = tokio::io::duplex(1 << 16);
            far_ends.push(far);
            async move { Ok(Conn::start(near, Epochs::default(), 2)) }
        };
        for _ in 0..2 {
            let conn = channel.connection(&mut dial).await.unwrap();
            let call = conn.call(vote_call(1));
            let given_up = tokio::time::timeout(Duration::from_millis(100), call);
            assert!(given_up.await.is_err());
            tokio::time::sleep(HELLO_WITHIN).await;
        }
        channel.connection(&mut dial).await.unwrap();
        assert_eq!(dials.load(Ordering::Relaxed), 2);
    }

    // A slow peer keeps its connection: each late answer read ends the
    // silence, so calls given up more than HELLO_WITHIN apart, each
    // answered late, do not close it.
    #[tokio::test(start_paused = true)]
    async fn a_peer_answering_late_keeps_its_connection() {
        let channel = Channel::default();
        let dials = AtomicU64::new(0);
        let far_ends = Mutex::new(Vec::new());
        let dial = || {
            dials.fetch_add(1, Ordering::Relaxed);
            let (near, far) = tokio::io::duplex(1 << 16);
            lock(&far_ends).push(far);
            async move { Ok(Conn::start(near, Epochs::default(), 2)) }
        };
        let conn = channel.connection(dial).await.unwrap();
        let mut far = lock(&far_ends).pop().unwrap();
        for term in 1..=3 {
            let call = conn.call(vote_call(term));
            let given_up = tokio::time::timeout(Duration::from_millis(100), call);
            assert!(given_up.await.is_err());
            answer_one(&mut far, vote_answer(term)).await;
            tokio::time::sleep(HELLO_WITHIN).await;
        }
        assert!(conn.is_open());
        let again = channel.connection(|| async { unreachable!("dialed again") });
        assert!(Arc::ptr_eq(&again.await.unwrap(), &conn));
        assert_eq!(dials.load(Ordering::Relaxed), 1);
    }

    // A dial that is never greeted gives up after HELLO_WITHIN, and the
    // next call dials anew.
    #[tokio::test(start_paused = true)]
    async fn a_dial_gives_up_after_the_bound() {
        let channel = Channel::default();
        let dials = AtomicU64::new(0);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let hangs = || {
            dials.fetch_add(1, Ordering::Relaxed);
            let endpoint = Endpoint::new(hello(1, WIRE), false).0;
            async move { dial(&tls(), &endpoint, 2, &addr).await }
        };
        let started = tokio::time::Instant::now();
        let first = tokio::time::timeout(2 * HELLO_WITHIN, channel.connection(hangs)).await;
        assert!(
            matches!(first, Ok(Err(_))),
            "the dial ends within the bound"
        );
        assert!(started.elapsed() >= HELLO_WITHIN);
        let (near, _far) = tokio::io::duplex(1 << 16);
        let dialed = || {
            dials.fetch_add(1, Ordering::Relaxed);
            async move { Ok(Conn::start(near, Epochs::default(), 2)) }
        };
        assert!(channel.connection(dialed).await.is_ok());
        assert_eq!(dials.load(Ordering::Relaxed), 2);
    }

    // A contact dial gives up on a listener that never greets after
    // HELLO_WITHIN, not after the pause between two dials.
    #[tokio::test(start_paused = true)]
    async fn a_contact_dial_gives_up_on_a_silent_listener_after_the_bound() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let endpoint = Endpoint::new(hello(1, WIRE), false).0;
        let tls = tls();
        let started = tokio::time::Instant::now();
        let dial = crate::exchange::dial(&tls, &endpoint, "2", &addr);
        let dialed = tokio::time::timeout(2 * HELLO_WITHIN, dial).await;
        assert!(matches!(dialed, Ok(None)), "the dial ends within the bound");
        assert!(started.elapsed() >= HELLO_WITHIN);
        drop(listener);
    }

    // The address of a pod that is gone may answer nothing, here a listener
    // whose queue is full. The dial leaves it long before HELLO_WITHIN, so
    // the next one looks up where the pod's successor is.
    #[tokio::test]
    async fn a_dial_leaves_an_address_that_never_answers() {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1).unwrap();
        let at = listener.local_addr().unwrap();
        let mut queued = Vec::new();
        while let Ok(tcp) =
            tokio::time::timeout(Duration::from_millis(100), TcpStream::connect(at)).await
        {
            queued.push(tcp.unwrap());
        }
        let endpoint = Endpoint::new(hello(1, WIRE), false).0;
        let started = Instant::now();
        let dialed = crate::exchange::dial(&tls(), &endpoint, "2", &at.to_string()).await;
        assert!(dialed.is_none());
        assert!(
            started.elapsed() < HELLO_WITHIN / 2,
            "{:?}",
            started.elapsed()
        );
    }

    // A dial for the log knows the node, not the slot: its failure counts
    // under the slot the node greeted as, else as `unknown`.
    #[tokio::test(start_paused = true)]
    async fn a_failed_dial_of_a_node_counts_under_its_slot() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let r = mfdk_obs::metrics::Registry::new();
        let known = Hello {
            slot: "2".into(),
            ..hello(2, WIRE)
        };
        let series = Transport::register(&r, std::slice::from_ref(&known.slot));
        let endpoint = Endpoint::new(hello(1, WIRE), false).0.reporting(series);
        endpoint.meet(known.clone()).unwrap();
        let tls = tls();
        for (node, slot) in [(2, &*known.slot), (3, UNKNOWN)] {
            let dialed = connect(&tls, &endpoint, Target::Node(node), &addr).await;
            assert!(matches!(
                dialed,
                Err(Fail::Network(_) | Fail::Unreachable(_))
            ));
            let labels = format!("{{peer=\"{slot}\",reason=\"timeout\"}}");
            let line = format!("mfdk_peer_tls_failures_total{labels} 1\n");
            assert!(r.render().contains(&line), "{}", r.render());
        }
    }

    #[test]
    fn an_entry_larger_than_the_budget_travels_alone() {
        assert_eq!(fitting(&entries(3, 1000), 10).0, 1);
        assert_eq!(fitting(&entries(3, 1000), 1 << 20).0, 3);
        assert_eq!(fitting(&[], 10), (0, 0));
    }

    #[test]
    fn the_budget_halves_when_the_deadline_cuts_an_append_off() {
        let deadline = Duration::from_millis(100);
        let mut budget = Budget::default();
        assert_eq!(budget.start(), APPEND_MAX);
        // Given up: the next append carries half, and never less than the
        // floor.
        assert_eq!(budget.start(), APPEND_MAX / 2);
        for _ in 0..10 {
            budget.start();
        }
        assert_eq!(budget.start(), APPEND_MIN);

        // A heartbeat answered at once carries nothing, so it is no evidence.
        budget.returned(0, Duration::ZERO, deadline);
        assert_eq!(budget.start(), APPEND_MIN);
        // A full append answered late is not grown on.
        budget.returned(APPEND_MIN, deadline / 2, deadline);
        assert_eq!(budget.start(), APPEND_MIN);
        // A full append answered early is.
        budget.returned(APPEND_MIN, deadline / 8, deadline);
        assert_eq!(budget.start(), 2 * APPEND_MIN);
        budget.returned(2 * APPEND_MIN, Duration::ZERO, deadline);
        for _ in 0..10 {
            let b = budget.start();
            budget.returned(b, Duration::ZERO, deadline);
        }
        assert_eq!(budget.start(), APPEND_MAX);
    }

    // A joiner that refused the leader is dialed again after 1 s, then 2 s,
    // not at every heartbeat; a successful meeting clears the wait.
    #[tokio::test(start_paused = true)]
    async fn a_peer_that_refused_this_voter_is_not_dialed_until_its_backoff_passed() {
        let later = Wire {
            min: WIRE.max + 1,
            max: WIRE.max + 1,
        };
        let joiner = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = joiner.local_addr().unwrap().to_string();
        let peer = peer(&Arc::default());
        let dials = |peer: &Peer| {
            let (tls, endpoint, addr) = (peer.tls.clone(), peer.endpoint.clone(), addr.clone());
            tokio::spawn(
                async move { connect(&tls, &endpoint, Target::Node(2), &addr).await.err() },
            )
        };
        async fn accepted(joiner: &TcpListener) -> bool {
            let accept = joiner.accept();
            tokio::time::timeout(Duration::from_millis(1), accept)
                .await
                .is_ok()
        }

        for wait in [1000, 2000] {
            assert!(peer.endpoint.meet(hello(2, later)).is_err());
            let refused = dials(&peer).await.unwrap();
            assert!(matches!(refused, Some(Fail::Unreachable(_))), "{refused:?}");
            assert!(!accepted(&joiner).await, "not dialed while backing off");
            tokio::time::advance(Duration::from_millis(wait - 10)).await;
            dials(&peer).await.unwrap();
            assert!(!accepted(&joiner).await);
            tokio::time::advance(Duration::from_millis(10)).await;
            let dialing = dials(&peer);
            assert!(accepted(&joiner).await, "dialed after {wait} ms");
            dialing.abort();
        }
        assert!(peer.endpoint.meet(hello(2, WIRE)).is_ok());
        assert!(peer.endpoint.meet(hello(2, later)).is_err());
        tokio::time::advance(Duration::from_millis(1000)).await;
        assert!(!peer.endpoint.backing_off(2), "the wait starts over at 1 s");
    }

    #[test]
    fn a_refusal_ends_a_joiner_and_is_reported_once() {
        let later = Wire {
            min: WIRE.max + 1,
            max: WIRE.max + 1,
        };
        let (joiner, mut joiner_refusals) = Endpoint::new(hello(2, later), true);
        let (voter, mut voter_refusals) = Endpoint::new(hello(1, WIRE), false);
        for _ in 0..3 {
            assert!(joiner.meet(hello(1, WIRE)).is_err());
            assert!(voter.meet(hello(2, later)).is_err());
        }
        let refusal = joiner_refusals.try_recv().unwrap();
        assert_eq!(refusal.exit().unwrap().exit_code(), 78);
        assert!(joiner_refusals.try_recv().is_err(), "reported once");

        let refusal = voter_refusals.try_recv().unwrap();
        assert_eq!((refusal.peer, refusal.joining), (2, false));
        assert!(refusal.exit().is_none(), "a running voter keeps running");
        assert!(voter_refusals.try_recv().is_err(), "reported once");

        // Joined, a replica keeps running whoever refuses it.
        joiner.joined();
        assert!(joiner.meet(hello(3, WIRE)).is_err());
        assert!(joiner_refusals.try_recv().unwrap().exit().is_none());
    }
}
