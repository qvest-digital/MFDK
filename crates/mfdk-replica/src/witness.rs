//! The witness of a 2 + W set: a voter that stores the log, votes and
//! reports contact, and runs no function code. It holds no function
//! state, so it stamps no apply point; the rules here keep its log within
//! a fixed bound and decide when it is ready.
//!
//! ```text
//! engines' reports --> snapshot_index per engine voter, none while unheard
//!                      |
//! own metadata-only    v
//! snapshot ---------> purge_to: below the lowest engine snapshot,
//!                     at LOG_CAP only engines in contact count
//! leads, a voter's clock off the others' --> ClockVerdict
//! leads, an engine in contact asked for a snapshot (declined),
//! every other engine held silent --> stranded: empty the store, exit 70
//! store_full --> empty the store, exit 70
//! joined (caught up, timing known, clock verified), then healthy within
//! T_UNREADY --> ready
//! SIGTERM --> classify, hand over if it leads, its Departure, leave
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openraft::{LogId, ServerState};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::contact::{Contact, Timing};
use crate::depart::{self, Api, Set, Step, Unfinished};
use crate::entry::{Body, Entry};
use crate::exchange::{Exchange, tai_now};
use crate::net::{Endpoint, Epochs, Network, serve};
use crate::observe::{ClockJudge, Observed};
use crate::rejoin::Rejoin;
use crate::report::Role;
use crate::state::{State, StateMachine};
use crate::store::{Identity, Store};
use crate::wire::{Hello, Seat, WIRE};
use crate::{Error, NodeId, Raft, node_id};

const MS: u64 = 1_000_000;

/// The witness's store bound: two engine log shares.
pub const BOUND: u64 = 16 << 20;

/// The log size, on the store's own byte count, past which the witness
/// purges to the lowest snapshot of the engines in contact alone. The
/// witness checks it at each turn of its rules, every 100 ms, so the log
/// passes it by what the leader appends within one turn before the purge.
pub const LOG_CAP: u64 = 9 << 20;

/// The witness builds its metadata-only snapshot every this many bytes of
/// log.
pub const SNAPSHOT_BYTES: u64 = 4 << 20;

/// The witness's slot, beside the engines' ordinals.
pub const SLOT: &str = "w";

/// How long a ready witness stays ready while it is not healthy.
pub const T_UNREADY_NS: u64 = 5_000 * MS;

/// How often the witness applies its rules ([`Witness::turn`]).
pub const TURN: Duration = Duration::from_millis(100);

/// The leading value of the witness's own snapshot encoding. An engine
/// snapshot's format is never 0.
const FORMAT: u16 = 0;

/// openraft's configuration for the witness: the MFDK's, with the
/// automatic purge off, since the witness purges by [`purge_to`] alone.
///
/// ```
/// assert_eq!(mfdk_replica::witness::config().max_in_snapshot_log_to_keep, u64::MAX);
/// ```
pub fn config() -> openraft::Config {
    openraft::Config {
        max_in_snapshot_log_to_keep: u64::MAX,
        ..crate::config()
    }
    .validate()
    .expect("the witness's values are valid")
}

/// The witness's state: the timing values in force, from the log's
/// timing entries or an engine leader's snapshot, the voters judged out by
/// their clocks, which it judges on while it leads, and nothing else. Its
/// snapshot is metadata only, and an engine leader's snapshot reaches it
/// without its function state ([`Skim`](crate::timeline::Skim)).
#[derive(Clone, Default)]
pub struct Timings(Arc<Mutex<Observed>>);

impl Timings {
    /// The timing changes, by apply point, and the clock verdicts it holds.
    pub fn observed(&self) -> Observed {
        self.lock().clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Observed> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl State for Timings {
    /// Takes a timing entry or a clock verdict and passes over every other,
    /// one it cannot decode included: a later build's entry is the engines'
    /// to read.
    fn apply(&mut self, _: LogId<NodeId>, body: Option<&[u8]>) -> Result<(), Error> {
        if let Some(Ok(Entry {
            body: body @ (Body::Timing { .. } | Body::Restart { .. } | Body::ClockVerdict { .. }),
            ..
        })) = body.map(Entry::decode)
        {
            let mut o = self.lock();
            o.apply(&body);
            o.prune(tai_now());
        }
        Ok(())
    }

    fn encode(&self) -> Vec<u8> {
        let o = self.lock();
        postcard::to_stdvec(&(FORMAT, &o.timing, &o.clock_out)).expect("timings encode")
    }

    /// Takes its own encoding whole, and of an engine leader's snapshot
    /// only the timing and the clock verdicts. A snapshot it cannot read is
    /// refused, exit 78, as an engine refuses one: one storage format runs,
    /// so it comes from another build.
    fn decode(&mut self, bytes: &[u8]) -> Result<(), Error> {
        type Own = (u16, Vec<(u64, Timing)>, BTreeSet<NodeId>);
        let (timing, clock_out) = match postcard::from_bytes::<Own>(bytes) {
            Ok((FORMAT, timing, clock_out)) => (timing, clock_out),
            _ => {
                let o = crate::timeline::observed(bytes)?;
                (o.timing, o.clock_out)
            }
        };
        let mut o = self.lock();
        (o.timing, o.clock_out) = (timing, clock_out);
        Ok(())
    }

    const KEEPS_SNAPSHOT: bool = false;
}

/// What the witness knows of one engine voter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Engine {
    pub id: NodeId,
    /// The last entry of the newest snapshot it reported.
    pub snapshot: Option<u64>,
    /// [`Contact::in_contact`].
    pub in_contact: bool,
    /// Not heard for [`crate::contact::Timing::silence`]: held silent.
    pub silent: bool,
}

/// The engine voters of the witness's configuration at `now`
/// ([`Contact::engine_voters`]). One not heard yet reports no snapshot
/// and is out of contact, so it holds the purge until the cap.
fn engines(c: &Contact, now: u64) -> Vec<Engine> {
    c.engine_voters()
        .into_iter()
        .map(|id| Engine {
            id,
            snapshot: c.snapshot_index(id),
            in_contact: c.in_contact(id, now),
            silent: c.silent(id, now),
        })
        .collect()
}

/// The index the witness may purge its log through: at most its own
/// snapshot's last entry `own`, and below the lowest snapshot the engine
/// voters `engines` report, so either can catch up from the witness when
/// the other is lost. Past [`LOG_CAP`] (`at_cap`) only the engines in
/// contact count: one missing more rejoins from an engine leader's
/// snapshot. `None` while a counted engine reports no snapshot or none
/// counts.
///
/// ```
/// use mfdk_replica::witness::{Engine, purge_to};
/// let e = |id, snapshot, in_contact| Engine { id, snapshot, in_contact, silent: !in_contact };
/// let engines = [e(1, Some(40), true), e(2, Some(10), false)];
/// assert_eq!(purge_to(Some(50), false, &engines), Some(10));
/// assert_eq!(purge_to(Some(50), true, &engines), Some(40));
/// assert_eq!(purge_to(Some(30), true, &engines), Some(30));
/// ```
pub fn purge_to(own: Option<u64>, at_cap: bool, engines: &[Engine]) -> Option<u64> {
    let mut counted = engines.iter().filter(|e| !at_cap || e.in_contact);
    let first = counted.next()?;
    let lowest = counted.try_fold(first.snapshot?, |low, e| Some(low.min(e.snapshot?)))?;
    Some(lowest.min(own?))
}

/// Whether no engine holds the state at the witness's log start: the
/// witness `leads`, an engine voter in contact needs entries below its
/// log start (openraft asked to send it a snapshot, `declined`), and
/// every other engine voter is held silent, so none is left to send one.
/// An engine only out of contact, a report late, is not lost.
///
/// ```
/// use std::collections::BTreeSet;
/// use mfdk_replica::witness::{Engine, stranded};
/// let e = |id, in_contact, silent| Engine { id, snapshot: None, in_contact, silent };
/// let declined = BTreeSet::from([2]);
/// assert!(stranded(true, &declined, &[e(1, false, true), e(2, true, false)]));
/// assert!(!stranded(true, &declined, &[e(1, false, false), e(2, true, false)]));
/// assert!(!stranded(true, &declined, &[e(1, true, false), e(2, true, false)]));
/// assert!(!stranded(false, &declined, &[e(1, false, true), e(2, true, false)]));
/// ```
pub fn stranded(
    leads: bool,
    declined: &std::collections::BTreeSet<NodeId>,
    engines: &[Engine],
) -> bool {
    let needs = |e: &Engine| e.in_contact && declined.contains(&e.id);
    leads && engines.iter().any(needs) && engines.iter().all(|e| needs(e) || e.silent)
}

/// The witness's readiness. It is ready once joined, its log holding the
/// known commit, the timing in force known and its clock verified, and in
/// contact with a majority of the configured voters. From then on it turns
/// unready only after [`T_UNREADY_NS`] without being healthy: in majority
/// contact, its clock verified. One that needs a longer contact window than
/// the one in force stays ready and is alarmed, as an engine is.
///
/// ```
/// use mfdk_replica::witness::{Readiness, T_UNREADY_NS};
/// let mut r = Readiness::default();
/// assert!(!r.observe(false, true, 0));
/// assert!(r.observe(true, true, 1));
/// assert!(r.observe(false, false, 2), "established, unhealthy since 2");
/// assert!(!r.observe(false, false, 2 + T_UNREADY_NS));
/// assert!(r.observe(false, true, 3 + T_UNREADY_NS));
/// assert!(r.observe(false, false, 4 + T_UNREADY_NS));
/// assert!(r.observe(false, false, 0), "its clock stepped back");
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct Readiness {
    established: bool,
    unhealthy_since: Option<u64>,
}

impl Readiness {
    pub fn observe(&mut self, joined: bool, healthy: bool, now: u64) -> bool {
        if !self.established {
            self.established = joined;
            return joined;
        }
        if healthy {
            self.unhealthy_since = None;
        }
        let since = *self.unhealthy_since.get_or_insert(now);
        now.saturating_sub(since) < T_UNREADY_NS
    }
}

/// One engine voter the witness runs beside.
#[derive(Clone, Debug)]
pub struct Peer {
    /// Its slot: an engine's ordinal.
    pub slot: String,
    /// Its contact listener's address.
    pub contact: String,
}

/// What a witness starts from.
pub struct Params {
    /// The instance's cluster id.
    pub cluster: String,
    pub store: PathBuf,
    pub peers: Vec<Peer>,
    pub listener: std::net::TcpListener,
    pub contact: std::net::TcpListener,
    pub acceptor: TlsAcceptor,
    pub connector: TlsConnector,
    /// The timing the contact core holds until the log gives the values in
    /// force.
    pub timing: Timing,
    /// Draws an incarnation when the store records none.
    pub draw: fn() -> Identity,
}

/// A running witness: its log, peer channels, contact exchange and rules.
pub struct Witness {
    pub id: NodeId,
    pub raft: Raft,
    pub store: Store,
    pub exchange: Exchange,
    pub timings: Timings,
    network: Network,
    endpoint: Endpoint,
    refusals: tokio::sync::mpsc::UnboundedReceiver<crate::net::Refusal>,
    tasks: Vec<JoinHandle<()>>,
    readiness: Readiness,
    rejoin: Rejoin,
    clocks: ClockJudge,
}

impl Witness {
    /// Opens the store, refusing one it cannot read (exit 78), takes or
    /// draws its incarnation, and starts the log, the peer channels and the
    /// contact exchange. A witness never initialises a set: with an empty
    /// store it waits to be added as a learner.
    pub async fn start(p: Params) -> Result<Witness, Error> {
        let store = Store::open(&p.store, BOUND)?;
        store.snapshot_every(SNAPSHOT_BYTES);
        let identity = store.identity(p.draw)?;
        let incarnation = identity.incarnation;
        let id = node_id(&p.cluster, SLOT, incarnation);
        let joining = store.is_empty();
        let hello = Hello {
            slot: SLOT.into(),
            incarnation_seq: identity.seq,
            node: id,
            wire: WIRE,
            digests: Vec::new(),
            seat: Some(Seat {
                cluster: p.cluster.clone(),
                slot: SLOT.to_owned(),
                incarnation,
            }),
        };
        let (endpoint, refusals) = Endpoint::new(hello, joining);
        let endpoint = endpoint.with_epochs(Epochs::of(&store));
        let network = Network::witness(p.connector.clone(), endpoint.clone());
        let timings = Timings::default();
        let state = StateMachine::new(store.clone(), timings.clone())?;
        let raft = Raft::new(
            id,
            Arc::new(config()),
            network.clone(),
            store.clone(),
            state,
        )
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
        p.listener.set_nonblocking(true)?;
        let listener = TcpListener::from_std(p.listener)?;
        let server = serve(listener, p.acceptor.clone(), raft.clone(), endpoint.clone());
        let mut contact = Contact::new(id, Role::Witness, p.timing);
        contact.set_process(store.process());
        contact.set_booked(p.peers.len() + 1);
        contact.restore(&timings.observed());
        let engines = p.peers.iter().map(|x| x.slot.clone());
        let configured = engines.chain([SLOT.to_owned()]).collect();
        let epochs = endpoint.epochs().clone();
        let rejoin = Rejoin::new(
            configured,
            store.clone(),
            epochs,
            SLOT.into(),
            id,
            identity.seq,
            false,
            BTreeMap::new(),
            false,
        );
        let peers = p
            .peers
            .iter()
            .map(|x| (x.slot.clone(), x.contact.clone()))
            .collect();
        let exchange = Exchange::start(
            contact,
            raft.clone(),
            peers,
            p.contact,
            p.acceptor,
            p.connector,
            endpoint.clone(),
        )?;
        let installed = timings.clone();
        exchange.follow_restoring(&store, move || installed.observed());
        let (snapshots, due) = (store.clone(), raft.clone());
        let tasks = vec![
            tokio::spawn(async move {
                let _ = server.await;
            }),
            tokio::spawn(async move { snapshots.snapshot_when_due(due).await }),
        ];
        Ok(Witness {
            id,
            raft,
            store,
            exchange,
            timings,
            network,
            endpoint,
            refusals,
            tasks,
            readiness: Readiness::default(),
            rejoin,
            clocks: ClockJudge::default(),
        })
    }

    /// One turn of the rules at `now`: runs the restart rules, purges what
    /// [`purge_to`] allows, enters the clock verdicts due while it leads
    /// within its quorum ([`ClockJudge::turn`]) and returns whether the
    /// witness is ready, or the error it exits with: an act of the restart
    /// rules, a refused write or apply, for `store_full` with its store
    /// emptied, no wire version in common with a peer while joining, or a
    /// stranded log, for which it empties its store first. Once joined, it
    /// is no longer refused as a joiner.
    pub async fn turn(&mut self, now: u64) -> Result<bool, Error> {
        self.store.take_stopped()?;
        self.rejoin.period(&self.raft, &self.exchange).await?;
        while let Ok(refusal) = self.refusals.try_recv() {
            if let Some(e) = refusal.exit() {
                return Err(e);
            }
        }
        let (leads, applied, term) = {
            let m = self.raft.metrics();
            let m = m.borrow();
            let leads = m.state == ServerState::Leader;
            (leads, m.last_applied, m.current_term)
        };
        let declined = self.network.take_declined();
        let own = self.store.snapshot_index();
        let at_cap = self.store.bytes() >= LOG_CAP;
        let timing_known = !self.timings.observed().timing.is_empty();
        let (engines, joined, healthy, majority) = self.exchange.with(|c, now| {
            let engines = engines(c, now);
            let caught_up = c.known_commit().is_some_and(|k| applied >= Some(k));
            let verified = c.clock_verified(now);
            let healthy = c.majority_contact(now) && verified;
            let joined = caught_up && timing_known && verified;
            (engines, joined, healthy, c.booked_majority(now))
        });
        if stranded(leads, &declined, &engines) {
            self.store.empty()?;
            return Err(Error::LogStranded);
        }
        let purged = self.store.purged().map(|l| l.index);
        if let Some(to) = purge_to(own, at_cap, &engines).filter(|&t| Some(t) > purged) {
            let _ = self.raft.trigger().purge_log(to).await;
        }
        if joined {
            self.endpoint.joined();
        }
        if leads && timing_known && self.exchange.may_lead() {
            let out = self.timings.observed().clock_out;
            let clocks = &mut self.clocks;
            let verdicts = self.exchange.with(|c, now| {
                // Every verdict an earlier leader got committed is known.
                let own = c.last_committed().is_some_and(|l| l.leader_id.term == term);
                own.then(|| clocks.turn(c, &out, now))
            });
            for entry in verdicts.into_iter().flatten() {
                if let Some(bytes) = entry.encoded() {
                    let write = self.raft.client_write(bytes);
                    let _ = tokio::time::timeout(TURN, write).await;
                }
            }
        } else {
            self.clocks = ClockJudge::default();
        }
        let ready = self.readiness.observe(joined && majority, healthy, now);
        self.exchange.with(|c, _| c.set_ready(ready));
        Ok(ready)
    }

    /// Departs at SIGTERM, now: classifies from `api`, the witness's own
    /// StatefulSet, then takes its turns and steps the departure every
    /// [`TURN`] until it leaves. It writes nothing, so it leaves once its
    /// Departure committed. Returns the step a deadline cut short, or the
    /// error it exits with.
    pub async fn depart(
        &mut self,
        api: impl Future<Output = Option<Api>>,
    ) -> Result<Option<Unfinished>, Error> {
        let set = Set {
            role: Role::Witness,
            two_plus_w: true,
            grace: depart::grace(true),
            skew: 0,
        };
        let mut drain = depart::begin(&self.exchange, api, set).await;
        loop {
            self.turn(tai_now()).await?;
            if let Step::Leave(left) = depart::drive(&mut drain, &self.raft, &self.exchange) {
                return Ok(left);
            }
            tokio::time::sleep(TURN).await;
        }
    }

    /// Stops the log and the tasks; the exchange stops when dropped.
    pub async fn stop(self) {
        for t in &self.tasks {
            t.abort();
        }
        let _ = self.raft.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use openraft::{CommittedLeaderId, EntryPayload};

    use super::*;
    use crate::report::{Config, Report};

    const T: Timing = Timing {
        w: 8 * MS,
        g: 6 * MS,
        d: 10 * MS,
        m: 0,
        cap: 80 * MS,
    };

    // Engine 2 is a voter of the configuration the witness has not heard
    // since it started. It counts, with no snapshot, so below the cap the
    // witness keeps the log it may need to catch up from; at the cap only
    // engine 1, in contact, counts.
    #[test]
    fn an_engine_voter_not_heard_yet_holds_the_purge_below_the_cap() {
        let w = 9;
        let mut c = Contact::new(w, Role::Witness, T);
        let mut config = Config::default();
        config
            .sets
            .push(heapless::Vec::from_slice(&[1, 2, w]).unwrap())
            .unwrap();
        c.set_config(config.clone(), &[]);
        let now = 1_000 * MS;
        c.period(now, |_, _| {});
        let report = Report {
            from: 1,
            seq: 1,
            snapshot_index: Some(40),
            config,
            sent_at: now,
            echo: Some(crate::report::Echo {
                process: 0,
                seq: c.seq(),
                received_at: now,
                silent_at: None,
            }),
            ..Report::default()
        };
        c.fold(&report, now, now);

        assert_eq!(c.engine_voters(), [1, 2]);
        let engines = engines(&c, now);
        assert_eq!(purge_to(Some(50), false, &engines), None);
        assert_eq!(purge_to(Some(50), true, &engines), Some(40));
    }

    fn at(index: u64) -> LogId<NodeId> {
        LogId::new(CommittedLeaderId::new(1, 1), index)
    }

    // The witness keeps the clock verdicts across its own snapshot and
    // takes those of an engine leader's, so it can clear one while it
    // leads.
    #[test]
    fn the_witness_keeps_the_clock_verdicts() {
        let entry = |body| {
            let entry = Entry {
                e_ns: 0,
                floor_ns: 0,
                body,
            };
            entry.encode().unwrap()
        };
        let timing = entry(Body::Timing {
            timing: T,
            apply_ns: 5,
        });
        let out = |voter, out| entry(Body::ClockVerdict { voter, out });
        let mut w = Timings::default();
        let mut engine =
            crate::timeline::Commands::new(BTreeMap::new(), [1; 32], Default::default());
        for (i, e) in [timing, out(1, true), out(2, true), out(1, false)]
            .iter()
            .enumerate()
        {
            w.apply(at(i as u64 + 1), Some(e)).unwrap();
            engine.apply(at(i as u64 + 1), Some(e)).unwrap();
        }
        let held = |t: &Timings| (t.observed().timing, t.observed().clock_out);
        let want = (vec![(5, T)], BTreeSet::from([2]));
        assert_eq!(held(&w), want);
        for snapshot in [w.encode(), engine.encode()] {
            let mut again = Timings::default();
            again.decode(&snapshot).unwrap();
            assert_eq!(held(&again), want);
        }
    }

    // A full store is emptied before the witness exits 70, its
    // incarnation dropped from the restart record, so it comes back as a
    // fresh incarnation with room to append, keeping the epochs it heard
    // and that it held a group epoch; a store it refuses to read is kept
    // for a look.
    #[test]
    fn a_full_store_is_emptied_before_the_exit_and_a_refused_one_kept() {
        let id = |incarnation| Identity {
            incarnation,
            seq: 1,
        };
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 64 << 10).unwrap();
        store.identity(|| id(7)).unwrap();
        store.take_epoch(3).unwrap();
        let entry = |i| openraft::Entry {
            log_id: at(i),
            payload: EntryPayload::Normal(vec![0; 4 << 10]),
        };
        let mut i = 1;
        while store.keep(vec![entry(i)]).is_ok() {
            i += 1;
        }
        assert!(store.is_full());
        let err = store.take_stopped().unwrap_err();
        assert_eq!(err.exit_code(), 70);
        assert!(err.to_string().contains("store_full"), "{err}");
        assert!(store.is_empty() && store.group_epoch().is_none());
        let record = store.record().unwrap();
        assert_eq!(
            (record.identity, record.heard_group, record.held),
            (None, 3, true)
        );
        assert_eq!(store.identity(|| id(8)).unwrap(), id(8));

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 64 << 10).unwrap();
        store.identity(|| id(7)).unwrap();
        store.keep(vec![entry(1)]).unwrap();
        store.stop(78, &Error::StateUndecodable("short".into()));
        assert_eq!(store.take_stopped().unwrap_err().exit_code(), 78);
        assert!(!store.is_empty());
        assert_eq!(store.identity(|| id(8)).unwrap(), id(7));
    }

    // An engine snapshot the witness cannot read is refused before it
    // writes anything, as an engine refuses one, and the witness keeps
    // its timing and store: one cut short past its function state, which
    // streams in whole, and one cut short before it.
    #[tokio::test]
    async fn an_engine_snapshot_it_cannot_read_is_refused() {
        use openraft::SnapshotMeta;
        use openraft::storage::RaftStateMachine;
        use tokio::io::AsyncWriteExt;

        let engine =
            crate::timeline::Commands::new(Default::default(), [1; 32], Default::default())
                .encode();
        let meta = SnapshotMeta {
            last_log_id: Some(at(5)),
            snapshot_id: "5".into(),
            ..Default::default()
        };
        for cut in [engine.len() - 1, 20] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(dir.path(), BOUND).unwrap();
            let timings = Timings::default();
            timings.lock().timing = vec![(1, T)];
            let mut sm = StateMachine::new(store.clone(), timings.clone()).unwrap();
            let mut data = sm.begin_receiving_snapshot().await.unwrap();
            data.write_all(&engine[..cut]).await.unwrap();
            assert!(sm.install_snapshot(&meta, data).await.is_err());
            assert_eq!(store.exit_code(), Some(78));
            assert_eq!(store.snapshot_index(), None);
            assert_eq!(timings.observed().timing, [(1, T)]);
        }
    }
}
