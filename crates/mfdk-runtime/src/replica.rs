//! A lockstep or 2 + W replica's control plane: its store, log, peer
//! channels and contact exchange, the leader's turn that forms the set,
//! and the fence its lane commits through.
//!
//! ```text
//! store (bound to the config hash, exit 78 on another)
//!   -> log, peer channels, contact exchange (Engine)
//! slot 0, empty store: initialises the set alone
//! leader, every 100 ms: the first timing entry, every peer a learner,
//!                       promotions by membership::next
//! tick thread: Fence -> withhold::step per output on the contact core
//! store refused a write: emptied when full, exit 70; else its code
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
//! MFDK_PEERS           <node id>=<log address>/<contact address> of every
//!                      other voter, comma separated
//! MFDK_TLS_CERT        PEM certificate chain of this voter
//! MFDK_TLS_KEY         PEM private key
//! MFDK_TLS_CA          PEM certificate of the instance CA
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use mfdk_replica::contact::{Contact, Tick, Timing};
use mfdk_replica::entry::{Body, CommandDigest, Entry};
use mfdk_replica::exchange::Exchange;
use mfdk_replica::membership::{self, Learner};
use mfdk_replica::net::{Endpoint, Network, Refusal, serve};
use mfdk_replica::observe::{Requirement, derive as timing_for};
use mfdk_replica::report::Role;
use mfdk_replica::state::{State, StateMachine};
use mfdk_replica::store::{Store, store_bound};
use mfdk_replica::timeline::{self, Commands};
use mfdk_replica::wire::{Hello, WIRE};
use mfdk_replica::withhold::{self, Computed, Decision};
use mfdk_replica::{Error, NodeId, Raft, node_id};
use mfdk_rt::lane::{Fence, Held};
use openraft::{BasicNode, LogId, ServerState};
use serde_json::Value;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_rustls::rustls::crypto::ring;

use crate::exit::Exit;
use crate::start;

const MS: u64 = 1_000_000;

/// The contact window w a set starts with, before measurements raise it.
pub const W_NS: u64 = 8 * MS;
/// The clock guard g a descriptor declares by default.
pub const G_NS: u64 = 6 * MS;
/// How often the leader takes its turn.
const TURN: Duration = Duration::from_millis(100);

/// The timing a set starts with: w from the table, g from the descriptor,
/// the margin `m`, at tick period `tau`. It is the first timing entry the
/// leader enters, and what the contact core and the schedule hold before.
pub fn floor(descriptor: &Value, m: u64, tau: u64, video: bool) -> Option<Timing> {
    let g = descriptor["components"][0]["clock"]["guardMs"]
        .as_u64()
        .map_or(G_NS, |ms| ms * MS);
    timing_for(Requirement { w: W_NS, g, m }, tau, video)
}

/// The commands a replica runs: shared between the log, which applies
/// committed entries to them, and the reducer thread, which takes them
/// out as their apply points pass.
#[derive(Clone)]
pub struct Live(Arc<Mutex<Commands>>);

impl Live {
    fn get(&self) -> MutexGuard<'_, Commands> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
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
}

/// Another voter of the set, as `MFDK_PEERS` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    pub id: NodeId,
    /// Its log listener's address.
    pub log: String,
    /// Its contact listener's address.
    pub contact: String,
}

/// The voters of `list`, `<node id>=<log address>/<contact address>`,
/// comma separated.
pub fn peers(list: &str) -> Result<Vec<Peer>, Exit> {
    list.split(',')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let refused =
                || Exit::refused(format!("MFDK_PEERS: {p:?} is not <id>=<log>/<contact>"));
            let (id, addrs) = p.split_once('=').ok_or_else(refused)?;
            let (log, contact) = addrs.split_once('/').ok_or_else(refused)?;
            Ok(Peer {
                id: id.parse().map_err(|_| refused())?,
                log: log.to_owned(),
                contact: contact.to_owned(),
            })
        })
        .collect()
}

/// What a replica's log, contact and reducer start from.
pub struct Setup<'a> {
    pub replica: &'a start::Replica,
    pub descriptor: &'a Value,
    /// The timing the contact core holds until the log gives one.
    pub timing: Timing,
}

/// The exit of a replica error: its own code and message.
fn exit(e: Error) -> Exit {
    Exit::new(e.exit_code(), e.to_string())
}

/// A running replica's control plane.
pub struct Replica {
    pub id: NodeId,
    pub raft: Raft,
    pub store: Store,
    pub exchange: Arc<Exchange>,
    pub commands: Live,
    refusals: UnboundedReceiver<Refusal>,
    runtime: Runtime,
}

impl Replica {
    /// Opens the store, refusing one of another format or another config
    /// hash and one holding a command digest this build lacks, exit 78,
    /// takes or draws its incarnation, and starts the log, the peer
    /// channels, the contact exchange and the leader's turn. Slot 0 with an
    /// empty store initialises the set; every other voter waits to be
    /// added.
    pub fn start(s: Setup<'_>, var: impl Fn(&str) -> Option<String>) -> Result<Replica, Exit> {
        let need = |n: &str| var(n).ok_or_else(|| Exit::refused(format!("{n} is not set")));
        let component = &s.descriptor["components"][0];
        let max_state = component["state"]["maxBytes"].as_u64().unwrap_or(0);
        let known: BTreeMap<String, CommandDigest> = component["commands"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(name, c)| Some((name.clone(), digest(c["digest"].as_str()?)?)))
            .collect();
        let store = Store::open(&PathBuf::from(need("MFDK_STORE")?), store_bound(max_state))
            .map_err(exit)?;
        store.bind_config(&s.replica.config_hash).map_err(exit)?;
        timeline::guard(&store, known.clone()).map_err(exit)?;
        let fresh = store.is_empty();
        let slot = s.replica.slot.to_string();
        let cluster = need("MFDK_CLUSTER_ID")?;
        let id = node_id(
            &cluster,
            &slot,
            store.incarnation(mfdk_replica::draw).map_err(exit)?,
        );
        let peers = peers(&need("MFDK_PEERS")?)?;
        // ring builds with a C compiler alone; its provider has no
        // post-quantum key exchange.
        #[allow(deprecated)]
        let provider = Arc::new(ring::default_provider());
        let (acceptor, connector) = mfdk_replica::net::tls(
            provider,
            &need("MFDK_TLS_CERT")?,
            &need("MFDK_TLS_KEY")?,
            &need("MFDK_TLS_CA")?,
        )
        .map_err(|e| Exit::refused(format!("TLS: {e}")))?;
        let bind = |n: &str| {
            let addr = need(n)?;
            std::net::TcpListener::bind(&addr)
                .map_err(|e| Exit::refused(format!("{n} {addr}: {e}")))
        };
        let (log_listener, contact_listener) =
            (bind("MFDK_PEER_LISTEN")?, bind("MFDK_CONTACT_LISTEN")?);
        let own_log = log_listener
            .local_addr()
            .map_err(|e| Exit::error(e.to_string()))?
            .to_string();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("replica")
            .enable_all()
            .build()
            .map_err(|e| Exit::error(format!("replica runtime: {e}")))?;
        let hello = Hello {
            node: id,
            wire: WIRE,
            digests: known.clone().into_iter().collect(),
        };
        let joining = fresh && s.replica.slot != 0;
        let (endpoint, refusals) = Endpoint::new(hello, joining);
        let commands = Live(Arc::new(Mutex::new(Commands::new(
            known,
            s.replica.config_hash,
        ))));
        let state = StateMachine::new(store.clone(), commands.clone()).map_err(exit)?;
        let network = Network::new(connector.clone(), endpoint.clone());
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
        let mut contact = Contact::new(id, Role::Engine, s.timing);
        contact.restore(commands.get().observed());
        let exchange = Arc::new(
            Exchange::start(
                contact,
                raft.clone(),
                peers.iter().map(|p| (p.id, p.contact.clone())).collect(),
                contact_listener,
                acceptor,
                connector,
                endpoint.clone(),
            )
            .map_err(|e| Exit::error(format!("contact: {e}")))?,
        );
        let installed = commands.clone();
        exchange.follow_restoring(&store, move || installed.get().observed().clone());
        let (snapshots, due) = (store.clone(), raft.clone());
        runtime.spawn(async move { snapshots.snapshot_when_due(due).await });
        if fresh && s.replica.slot == 0 {
            let alone = BTreeMap::from([(id, BasicNode { addr: own_log })]);
            runtime
                .block_on(raft.initialize(alone))
                .map_err(|e| Exit::error(format!("initialise the set: {e}")))?;
        }
        let target = s.replica.engines as usize + usize::from(s.replica.witness);
        let mut lead = Lead {
            raft: raft.clone(),
            endpoint: joining.then(|| endpoint.clone()),
            exchange: exchange.clone(),
            commands: commands.clone(),
            peers,
            target,
            timing: s.timing,
        };
        runtime.spawn(async move {
            loop {
                lead.turn().await;
                tokio::time::sleep(TURN).await;
            }
        });
        drop(entered);
        Ok(Replica {
            id,
            raft,
            store,
            exchange,
            commands,
            refusals,
            runtime,
        })
    }

    /// The exit the replica's log stopped with, if it did: a write the
    /// store refused, a full store emptied first, or no wire version in
    /// common with a peer while joining.
    pub fn stopped(&mut self) -> Option<Exit> {
        if let Err(e) = self.store.stopped() {
            return Some(exit(e));
        }
        while let Ok(refusal) = self.refusals.try_recv() {
            if let Some(e) = refusal.exit() {
                return Some(exit(e));
            }
        }
        None
    }

    /// Stops the log; the exchange stops when dropped.
    pub fn stop(self) {
        let _ = self.runtime.block_on(self.raft.shutdown());
        self.runtime.shutdown_background();
    }
}

/// The 32 bytes of a `sha256:<hex>` digest.
fn digest(s: &str) -> Option<[u8; 32]> {
    let hex = s.strip_prefix("sha256:")?;
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// The replica's turn, and the leader's: what forms the set.
struct Lead {
    raft: Raft,
    /// A joiner's endpoint, until it joined.
    endpoint: Option<Endpoint>,
    exchange: Arc<Exchange>,
    commands: Live,
    peers: Vec<Peer>,
    /// The voter count of the booking: the engines, and the witness.
    target: usize,
    timing: Timing,
}

impl Lead {
    /// A joiner has joined once its log holds the known commit and it
    /// knows the timing in force: a peer of no common wire version is
    /// then declined, no longer a refusal it exits on. A leader within its
    /// quorum then enters the first timing entry, adds every peer the
    /// configuration lacks as a learner and promotes learners by
    /// [`membership::next`].
    async fn turn(&mut self) {
        let m = self.raft.metrics().borrow().clone();
        let timing_known = !self.commands.get().observed().timing.is_empty();
        let caught_up = self
            .exchange
            .with(|c, _| c.known_commit().is_some_and(|k| m.last_applied >= Some(k)));
        if timing_known
            && caught_up
            && let Some(endpoint) = self.endpoint.take()
        {
            endpoint.joined();
        }
        if m.state != ServerState::Leader || !self.exchange.may_lead() {
            return;
        }
        if !timing_known {
            let now = mfdk_replica::exchange::tai_now();
            let entry = Entry {
                e_ns: now,
                floor_ns: now,
                // Stamped one lead cap ahead, so every voter knows it by
                // its apply deadline.
                body: Body::Timing {
                    timing: self.timing,
                    apply_ns: now + self.timing.cap,
                },
            };
            if let Ok(bytes) = entry.encode() {
                let _ = self.raft.client_write(bytes).await;
            }
            return;
        }
        let membership = m.membership_config.membership().clone();
        let nodes: BTreeSet<NodeId> = membership.nodes().map(|(id, _)| *id).collect();
        for p in self.peers.iter().filter(|p| !nodes.contains(&p.id)) {
            let node = BasicNode {
                addr: p.log.clone(),
            };
            let _ = self.raft.add_learner(p.id, node, false).await;
        }
        let last = m.last_log_index;
        let matched = |id: &NodeId| {
            m.replication
                .as_ref()
                .and_then(|r| r.get(id).copied().flatten())
                .map(|l| l.index)
        };
        let same_config = !self.exchange.with(|c, now| c.config_mismatch(now));
        let learners: Vec<Learner> = membership
            .learner_ids()
            .map(|id| Learner {
                id,
                caught_up: matched(&id).is_some() && matched(&id) >= last,
                same_config,
            })
            .collect();
        let voters: BTreeSet<NodeId> = membership.voter_ids().collect();
        if let Some(to) = membership::next(&voters, &learners, &[], self.target, true) {
            let _ = self.raft.change_membership(to, false).await;
        }
    }
}

/// The fence of a replica's lane: a tick commits once
/// [`withhold::step`] commits every output of it on the contact core,
/// and is withheld once it withholds any.
pub struct ContactFence {
    pub exchange: Arc<Exchange>,
    pub commands: Live,
    /// Whether each output's units are grains: a grain completes at its
    /// own tick.
    pub discrete: Vec<bool>,
    /// The tick being decided, and each output's decision so far.
    decided: Option<(u64, Vec<Option<bool>>)>,
}

impl ContactFence {
    pub fn new(exchange: Arc<Exchange>, commands: Live, discrete: Vec<bool>) -> ContactFence {
        ContactFence {
            exchange,
            commands,
            discrete,
            decided: None,
        }
    }
}

impl Fence for ContactFence {
    fn decide(&mut self, held: &Held, now: u64) -> Option<bool> {
        let outputs = self.discrete.len();
        let decided = match &mut self.decided {
            Some((tick, d)) if *tick == held.tick => d,
            slot => &mut slot.insert((held.tick, vec![None; outputs])).1,
        };
        let (halted, diverged) = {
            let c = self.commands.get();
            (c.halts(held.times.start), c.diverged())
        };
        let t = held.times;
        self.exchange.with(|contact, _| {
            for (output, d) in decided.iter_mut().enumerate().filter(|(_, d)| d.is_none()) {
                let computed = Computed {
                    tick: Tick {
                        output: output as u16,
                        index: held.tick,
                        start: t.start,
                        end: t.end,
                        due: t.due,
                    },
                    k: held.allowance,
                    digest: held.digest,
                    may_commit_through: held.may_commit_through,
                    rank: contact.rank(t.start),
                    halted,
                    diverged,
                    clock_verified: contact.clock_verified(now),
                    unit_start: self.discrete[output].then_some(t.start),
                    boundary: t.start,
                };
                *d = withhold::step(contact, &computed, now).map(|d| d != Decision::Withheld);
            }
        });
        if decided.contains(&Some(false)) {
            Some(false)
        } else if decided.iter().all(Option::is_some) {
            Some(true)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // MFDK_PEERS lists every other voter by node id, with its log and its
    // contact address; anything else refuses the start.
    #[test]
    fn peers_are_read_by_node_id() {
        let list = peers("7=10.0.0.1:7000/10.0.0.1:7001,9=h:1/h:2").unwrap();
        assert_eq!(
            list,
            [
                Peer {
                    id: 7,
                    log: "10.0.0.1:7000".into(),
                    contact: "10.0.0.1:7001".into(),
                },
                Peer {
                    id: 9,
                    log: "h:1".into(),
                    contact: "h:2".into(),
                },
            ]
        );
        assert_eq!(peers("").unwrap(), []);
        for bad in ["7=h:1", "x=h:1/h:2", "h:1/h:2"] {
            assert_eq!(peers(bad).unwrap_err().code, crate::exit::REFUSED, "{bad}");
        }
    }

    // A set starts at w 8 ms and the descriptor's clock guard, 6 ms when it
    // declares none, with the margin the inputs need; a video tick of
    // 20 ms holds D = min(10 ms, tau - w).
    #[test]
    fn a_set_starts_at_the_table_w_and_the_declared_guard() {
        let none = json!({"components": [{}]});
        let t = floor(&none, 2 * MS, 20 * MS, true).unwrap();
        assert_eq!((t.w, t.g, t.m, t.d), (8 * MS, 6 * MS, 2 * MS, 10 * MS));
        let declared = json!({"components": [{"clock": {"guardMs": 3}}]});
        assert_eq!(floor(&declared, 0, 20 * MS, true).unwrap().g, 3 * MS);
        assert_eq!(floor(&none, 0, 16 * MS, true).unwrap().d, 8 * MS);
    }

    // A store digest is the hex of a command's sha256 entry.
    #[test]
    fn a_command_digest_is_read_from_its_hex() {
        let hex = format!("sha256:{}", "0a".repeat(32));
        assert_eq!(digest(&hex), Some([10; 32]));
        assert_eq!(digest("sha256:0a"), None);
        assert_eq!(digest(&"0a".repeat(32)), None);
    }
}
