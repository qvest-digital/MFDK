//! The threads of the contact exchange. The contact thread wakes every
//! period p on the TAI clock, folds the reports received since, sends this
//! voter's report to every peer and applies the quorum gate and the
//! hand-over by silence ([`Silence`]); it does not allocate. The contact
//! I/O thread carries the reports over TLS, on a listener of their own,
//! so the log's traffic never queues ahead of them.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use openraft::LogId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinSet;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::contact::{Contact, PERIOD, Stats};
use crate::depart::Silence;
use crate::net::{Endpoint, HELLO_WITHIN, Kind, Target, accept, connect};
use crate::quorum::{CheckQuorum, check};
use crate::report::{Config, Ids, MAX_REPORT, Names, Report, Role, Standing, decode, encode};
use crate::wire::{HEADER, Hello};
use crate::{NodeId, Raft};

/// How long a sender waits after a dial to a peer's contact listener before
/// the next, and a failed accept before the next.
const REDIAL: Duration = Duration::from_millis(100);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn clock(id: libc::clockid_t) -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid timespec to write to, and every caller passes
    // a clock id Linux defines.
    let r = unsafe { libc::clock_gettime(id, &mut ts) };
    assert_eq!(r, 0, "clock_gettime({id})");
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// The TAI clock, in ns.
pub fn tai_now() -> u64 {
    clock(libc::CLOCK_TAI)
}

fn sleep_until(tai: u64) {
    let ts = libc::timespec {
        tv_sec: (tai / 1_000_000_000) as libc::time_t,
        tv_nsec: (tai % 1_000_000_000) as libc::c_long,
    };
    // SAFETY: `ts` is a valid timespec, and with TIMER_ABSTIME the
    // remainder pointer is not used, so it may be null.
    while unsafe {
        libc::clock_nanosleep(
            libc::CLOCK_TAI,
            libc::TIMER_ABSTIME,
            &ts,
            std::ptr::null_mut(),
        )
    } == libc::EINTR
    {}
}

/// One peer's latest report frame, in or out. A newer one replaces it.
struct Slot {
    /// When its last inbound stream ended, on the TAI clock.
    broke_at: AtomicU64,
    /// The peer's slot.
    name: String,
    /// The node id of the incarnation the slot runs, as its latest `Hello`
    /// names it; 0 before one.
    peer: AtomicU64,
    frame: Mutex<Frame>,
    ready: Notify,
}

struct Frame {
    buf: Box<[u8; MAX_REPORT]>,
    len: usize,
    /// When it arrived, on the TAI clock.
    at: u64,
    /// The node the `Hello` of the connection it came in on names; 0 for
    /// a frame going out.
    node: NodeId,
    fresh: bool,
}

impl Slot {
    fn new(name: &str) -> Arc<Slot> {
        Arc::new(Slot {
            broke_at: AtomicU64::new(0),
            name: name.to_owned(),
            peer: AtomicU64::new(0),
            frame: Mutex::new(Frame {
                buf: Box::new([0; MAX_REPORT]),
                len: 0,
                at: 0,
                node: 0,
                fresh: false,
            }),
            ready: Notify::new(),
        })
    }

    fn peer(&self) -> NodeId {
        self.peer.load(Ordering::Acquire)
    }

    fn put(&self, bytes: &[u8], at: u64, node: NodeId) {
        let mut f = lock(&self.frame);
        f.buf[..bytes.len()].copy_from_slice(bytes);
        (f.len, f.at, f.node, f.fresh) = (bytes.len(), at, node, true);
        drop(f);
        self.ready.notify_one();
    }

    fn encode(&self, report: &Report, epoch: u64) {
        let mut f = lock(&self.frame);
        if let Ok(len) = encode(report, epoch, &mut f.buf) {
            (f.len, f.fresh) = (len, true);
            drop(f);
            self.ready.notify_one();
        }
    }

    /// Puts a refusal: a frame of group epoch `epoch` and no body.
    fn refuse(&self, epoch: u64) {
        let mut f = lock(&self.frame);
        f.buf[..4].copy_from_slice(&0u32.to_le_bytes());
        f.buf[4..HEADER].copy_from_slice(&epoch.to_le_bytes());
        (f.len, f.fresh) = (HEADER, true);
        drop(f);
        self.ready.notify_one();
    }

    /// Copies a frame not taken before into `into`; returns its length,
    /// arrival and the node its connection's `Hello` names.
    fn take(&self, into: &mut [u8]) -> Option<(usize, u64, NodeId)> {
        let mut f = lock(&self.frame);
        if !f.fresh {
            return None;
        }
        f.fresh = false;
        into[..f.len].copy_from_slice(&f.buf[..f.len]);
        Some((f.len, f.at, f.node))
    }
}

/// What the contact thread measured: the core's [`Stats`], the periods it
/// ran and the CPU time it took.
#[derive(Clone, Debug, Default)]
pub struct Load {
    pub stats: Stats,
    pub periods: u64,
    pub cpu_ns: u64,
}

struct Shared {
    contact: Mutex<Contact>,
    load: Mutex<Load>,
    may_lead: AtomicBool,
    /// This voter departs and hands leadership over whenever it leads.
    departing: AtomicBool,
    /// The w in force, in ns.
    w: AtomicU64,
    stop: AtomicBool,
    /// The TAI clock the contact thread reads: [`tai_now`].
    tai: fn() -> u64,
    /// The epochs of the endpoint the exchange runs on.
    epochs: crate::net::Epochs,
    /// The highest epoch heard from each node in a frame refused or a
    /// refusal, until [`Exchange::take_refused`].
    refused: Mutex<std::collections::BTreeMap<NodeId, u64>>,
    /// Each peer's latest report since its contact last broke, in the
    /// order of the inboxes.
    latest: Mutex<Vec<Option<Latest>>>,
}

/// What the restart rules read of a peer's latest report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Latest {
    pub node: NodeId,
    pub standing: Standing,
    /// The seq of this replica's report it echoes.
    pub echoes: Option<u64>,
    /// How its newest configuration names this replica's slot.
    pub names: Names,
    /// The log id of the newest configuration it holds.
    pub config: Option<LogId<NodeId>>,
    /// When it arrived, on the TAI clock.
    pub at: u64,
}

/// Aborts the process when the thread holding it ends before the exchange
/// stops: without either thread the voter sends or folds no reports and
/// withholds every tick, and `may_lead` keeps its last value.
struct Watch<'a>(&'a AtomicBool);

impl Drop for Watch<'_> {
    fn drop(&mut self) {
        if !self.0.load(Ordering::Relaxed) {
            let name = std::thread::current().name().map(str::to_owned);
            mfdk_obs::log::log(
                mfdk_obs::log::events::CONTACT_THREAD_ENDED,
                &format!("thread {name:?} of the contact exchange ended"),
                serde_json::json!({"thread": name}),
            );
            std::process::abort();
        }
    }
}

/// A running contact exchange. Dropping it stops both threads.
pub struct Exchange {
    shared: Arc<Shared>,
    /// Every peer's inbox and outbox, for the node ids their `Hello`s name.
    boxes: Vec<Arc<Slot>>,
    stop_io: Option<oneshot::Sender<()>>,
    threads: Vec<JoinHandle<()>>,
}

impl Exchange {
    /// Starts the contact thread and the contact I/O thread. `peers` holds
    /// the slot and contact address of every other voter; the node id of
    /// each is the one its latest `Hello` names, and reports from any other
    /// node are dropped. `listener` is this voter's contact listener, and
    /// `endpoint` the one the log's channels use, so a peer's refusal holds
    /// back both.
    pub fn start(
        contact: Contact,
        raft: Raft,
        peers: Vec<(String, String)>,
        listener: std::net::TcpListener,
        acceptor: TlsAcceptor,
        connector: TlsConnector,
        endpoint: Endpoint,
    ) -> io::Result<Exchange> {
        let tls = (acceptor, connector);
        Exchange::start_on(tai_now, contact, raft, peers, listener, tls, endpoint)
    }

    /// As [`Exchange::start`], on the TAI clock `tai` in place of
    /// [`tai_now`]: a test steps it. The contact thread still sleeps on the
    /// kernel's.
    #[doc(hidden)]
    pub fn start_on(
        tai: fn() -> u64,
        contact: Contact,
        raft: Raft,
        peers: Vec<(String, String)>,
        listener: std::net::TcpListener,
        (acceptor, connector): (TlsAcceptor, TlsConnector),
        endpoint: Endpoint,
    ) -> io::Result<Exchange> {
        let w = contact.timing(tai()).w;
        let inboxes: Arc<Vec<_>> = Arc::new(peers.iter().map(|p| Slot::new(&p.0)).collect());
        let outboxes: Vec<_> = peers.iter().map(|p| Slot::new(&p.0)).collect();
        let boxes = inboxes.iter().chain(&outboxes).cloned().collect();
        let shared = Arc::new(Shared {
            contact: Mutex::new(contact),
            load: Mutex::default(),
            may_lead: AtomicBool::new(false),
            departing: AtomicBool::new(false),
            w: AtomicU64::new(w),
            stop: AtomicBool::new(false),
            tai,
            epochs: endpoint.epochs().clone(),
            refused: Mutex::default(),
            latest: Mutex::new(vec![None; peers.len()]),
        });

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        listener.set_nonblocking(true)?;
        let listener = {
            let _entered = runtime.enter();
            TcpListener::from_std(listener)?
        };
        let (stop_io, stopped) = oneshot::channel();
        let senders: Vec<_> = peers.into_iter().zip(outboxes.iter().cloned()).collect();
        let receivers = inboxes.clone();
        let io_shared = shared.clone();
        let io = std::thread::Builder::new()
            .name("contact-io".into())
            .spawn(move || {
                let _watch = Watch(&io_shared.stop);
                runtime.block_on(async {
                    for ((_, addr), slot) in senders {
                        let (tls, endpoint) = (connector.clone(), endpoint.clone());
                        tokio::spawn(send(slot, addr, tls, endpoint, io_shared.clone()));
                    }
                    tokio::select! {
                        _ = stopped => {}
                        _ = receive(listener, acceptor, endpoint, receivers) => {}
                    }
                })
            })?;

        let thread = shared.clone();
        let contact = std::thread::Builder::new()
            .name("contact".into())
            .spawn(move || run(&thread, &raft, &inboxes, &outboxes))?;
        Ok(Exchange {
            shared,
            boxes,
            stop_io: Some(stop_io),
            threads: vec![contact, io],
        })
    }

    /// Runs `f` on the contact core with the TAI time now, between two
    /// periods of the contact thread.
    pub fn with<R>(&self, f: impl FnOnce(&mut Contact, u64) -> R) -> R {
        let mut contact = lock(&self.shared.contact);
        f(&mut contact, (self.shared.tai)())
    }

    /// Feeds every entry `store` holds and every later change to its log
    /// to the contact core, in log order. The store calls in with its lock
    /// held, so nothing calls the store from inside [`Exchange::with`].
    pub fn follow(&self, store: &crate::store::Store) {
        self.follow_restoring(store, crate::observe::Observed::default);
    }

    /// As [`Exchange::follow`], and after each snapshot install restores
    /// the contact core ([`Contact::restore`]) from what `installed`
    /// returns then: the timings and rank orders of the state the snapshot
    /// carried, which the log never shows again. `installed` takes no lock
    /// that is held while the store is called, and runs before the contact
    /// core is locked, so no thread waits on the core behind it.
    pub fn follow_restoring(
        &self,
        store: &crate::store::Store,
        installed: impl Fn() -> crate::observe::Observed + Send + 'static,
    ) {
        let shared = self.shared.clone();
        store.observe(move |change| {
            let restored = matches!(change, crate::store::Change::Installed(_)).then(&installed);
            let mut contact = lock(&shared.contact);
            contact.follow(change, (shared.tai)());
            if let Some(observed) = restored {
                contact.restore(&observed);
            }
        });
    }

    /// The node id of the incarnation running `slot`: as the `Hello` of
    /// the listener this voter dials at its address names it, else as the
    /// latest `Hello` accepted from it. An older incarnation accepted after
    /// the live one names the slot's inbox, never its outbox.
    pub fn peer_of(&self, slot: &str) -> Option<NodeId> {
        // The boxes hold the inboxes, then the outboxes.
        let named = self.boxes.iter().rev().filter(|b| b.name == slot);
        named.map(|b| b.peer()).find(|&id| id != 0)
    }

    /// The restart standing every later report carries.
    pub fn set_standing(&self, standing: Standing) {
        lock(&self.shared.contact).set_standing(standing);
    }

    /// The seq of the latest report it sent.
    pub fn seq(&self) -> u64 {
        lock(&self.shared.contact).seq()
    }

    /// Each peer's latest report since its contact last broke, by slot.
    pub fn latest(&self) -> std::collections::BTreeMap<String, Latest> {
        let latest = lock(&self.shared.latest);
        let slots = self.boxes.iter().map(|b| b.name.clone());
        let pairs = slots
            .zip(latest.iter())
            .filter_map(|(s, l)| Some((s, (*l)?)));
        pairs.collect()
    }

    /// The peers' slots with no report since their contact last broke:
    /// those a fresh voter still waits to hear before it proposes.
    pub fn unheard(&self) -> Vec<String> {
        let latest = lock(&self.shared.latest);
        let boxes = self.boxes.iter().zip(latest.iter());
        boxes
            .filter(|(_, l)| l.is_none())
            .map(|(b, _)| b.name.clone())
            .collect()
    }

    /// The highest epoch heard from each node, since the last call, in a
    /// frame of another epoch this voter refused or in a refusal it was
    /// sent. A refused frame's sender is sent a refusal on this voter's
    /// contact stream to it, carrying this voter's epoch.
    pub fn take_refused(&self) -> std::collections::BTreeMap<NodeId, u64> {
        std::mem::take(&mut *lock(&self.shared.refused))
    }

    pub fn load(&self) -> Load {
        lock(&self.shared.load).clone()
    }

    /// Whether this voter leads within its quorum, as the quorum gate last
    /// found: only then may it stamp, append, answer forwarded writes and
    /// hold the registrar role.
    pub fn may_lead(&self) -> bool {
        self.shared.may_lead.load(Ordering::Relaxed)
    }

    /// This voter departs: from the next period, whenever it leads and a
    /// successor is there, it appends nothing and hands leadership over by
    /// silence ([`Silence`]), its election off from the silence on. The
    /// runtime calls it on each
    /// [`Step::HandOver`](crate::depart::Step::HandOver).
    pub fn hand_over(&self) {
        self.shared.departing.store(true, Ordering::Relaxed);
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(stop) = self.stop_io.take() {
            let _ = stop.send(());
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Whether `raft` leads, whether a voter may take the leadership over
/// ([`Contact::has_successor`]), and whether one in contact matches its
/// last log index.
fn led(raft: &Raft, contact: &Contact, now: u64) -> (bool, bool, bool) {
    let metrics = raft.metrics();
    let m = metrics.borrow();
    let last = m.last_log_index;
    let caught_up = last.is_some()
        && m.replication.iter().flatten().any(|(&id, matched)| {
            matched.map(|l| l.index) == last
                && contact.successor(id, now)
                && contact.in_contact(id, now)
        });
    let leads = m.state == openraft::ServerState::Leader;
    (leads, contact.has_successor(now), caught_up)
}

/// Hands `contact` the newest configuration in `raft`'s log, when it
/// changed since `seen`.
fn newest_config(raft: &Raft, seen: &mut Option<Config>, contact: &mut Contact) {
    let metrics = raft.metrics();
    let m = metrics.borrow();
    let stored = &m.membership_config;
    if seen.as_ref().is_some_and(|c| c.id == *stored.log_id()) {
        return;
    }
    let mut config = Config {
        id: *stored.log_id(),
        ..Config::default()
    };
    // A configuration past a report's capacity passes no fence.
    let fits = stored.membership().get_joint_config().iter().all(|set| {
        let mut members = heapless::Vec::new();
        set.iter().all(|&id| members.push(id).is_ok()) && config.sets.push(members).is_ok()
    });
    if !fits {
        config.sets.clear();
    }
    let mut learners = Ids::new();
    for id in stored.membership().learner_ids() {
        if learners.push(id).is_err() {
            break;
        }
    }
    contact.set_config(config.clone(), &learners);
    *seen = Some(config);
}

fn run(shared: &Shared, raft: &Raft, inboxes: &[Arc<Slot>], outboxes: &[Arc<Slot>]) {
    let _watch = Watch(&shared.stop);
    let mut frame = Box::new([0; MAX_REPORT]);
    let mut gate = CheckQuorum::new(raft.config().election_timeout_min);
    let witness = lock(&shared.contact).role() == Role::Witness;
    let mut silence = Silence::new(witness);
    // A hand-over by silence takes up to two election timeouts: the
    // successor's first campaign can fall inside the leader lease,
    // openraft's `election_timeout_max`, and be refused, and it wins on
    // its next. A third leaves the vote's round trip and the periods room.
    let hand_over = 3 * raft.config().election_timeout_max * 1_000_000;
    let mut seen = None;
    let mut booking = Ids::new();
    let started = std::time::Instant::now();
    let mut periods = 0;
    let mut next = (shared.tai)().next_multiple_of(PERIOD);
    while !shared.stop.load(Ordering::Relaxed) {
        sleep_until(next);
        let mut contact = lock(&shared.contact);
        newest_config(raft, &mut seen, &mut contact);
        let ids = inboxes
            .iter()
            .chain(outboxes)
            .map(|b| b.peer())
            .filter(|&id| id != 0);
        let mut heard = Ids::new();
        for id in ids {
            if !heard.contains(&id) && heard.push(id).is_err() {
                break;
            }
        }
        if heard != booking {
            contact.set_booking(&heard);
            booking = heard;
        }
        contact.set_slots(inboxes.iter().map(|s| s.peer()));
        // Read once the core and the metrics are held, so a wait for
        // either does not date what this period learns and sends early.
        let monotonic_before = clock(libc::CLOCK_MONOTONIC);
        let now = (shared.tai)();
        // The witness runs no tick, so its clock is watched here; an
        // engine's scheduler watches an engine's.
        if witness {
            contact.wake(mfdk_time::Reading {
                monotonic_before,
                tai: now,
                monotonic_after: clock(libc::CLOCK_MONOTONIC),
            });
        }
        contact.record_jitter(now.saturating_sub(next), now);
        shared.w.store(contact.timing(now).w, Ordering::Relaxed);
        let mut latest = lock(&shared.latest);
        for (slot, latest) in inboxes.iter().zip(latest.iter_mut()) {
            // A report counts from the node its own connection's `Hello`
            // names, so an older incarnation accepted after the live one
            // leaves the live one's reports counted.
            if let Some((len, at, node)) = slot.take(&mut frame[..])
                && let Ok(report) = decode(&frame[..len])
                && report.from == node
            {
                contact.fold(&report, at, now);
                *latest = Some(Latest {
                    node: report.from,
                    standing: report.standing,
                    echoes: report.echo.map(|e| e.seq),
                    names: report.names,
                    config: report.config.id,
                    at,
                });
            }
            // A peer held silent broke contact as one whose stream ended;
            // a report from before its contact last broke no longer counts.
            if latest.is_some_and(|l| contact.silent(l.node, now)) {
                slot.broke_at.fetch_max(now, Ordering::AcqRel);
            }
            let broke_at = slot.broke_at.load(Ordering::Acquire);
            if latest.is_some_and(|l| l.at <= broke_at) {
                *latest = None;
            }
        }
        drop(latest);
        let epoch = shared.epochs.header();
        contact.period(now, |to, report| {
            if let Some(slot) = outboxes.iter().find(|s| s.peer() == to) {
                slot.encode(report, epoch);
            }
        });
        let refused = shared.epochs.take_refused();
        for (&node, &e) in &refused {
            if e != epoch
                && let Some(slot) = outboxes.iter().find(|s| s.peer() == node)
            {
                slot.refuse(epoch);
            }
        }
        if !refused.is_empty() {
            let mut all = lock(&shared.refused);
            for (node, e) in refused {
                let heard = all.entry(node).or_default();
                *heard = (*heard).max(e);
            }
        }
        let majority_contact = contact.majority_contact(now);
        if contact.rebuild(now) {
            mfdk_obs::log::log(
                mfdk_obs::log::events::REPLICA_REBUILT,
                "rebuilt in place: no donor commits on its key",
                serde_json::json!({}),
            );
        }
        contact.ask_resync(now);
        let (leads, successor, caught_up) = led(raft, &contact, now);
        let diverged = contact.diverged() && contact.committing_donor(now);
        periods += 1;
        if let Ok(mut load) = shared.load.try_lock() {
            contact.stats(&mut load.stats);
            load.periods = periods;
            load.cpu_ns = clock(libc::CLOCK_THREAD_CPUTIME_ID);
        }
        drop(contact);

        if shared.departing.load(Ordering::Relaxed) {
            silence.depart();
        }
        silence.diverge(diverged);
        // The silence's heartbeat setting goes after the gate's, which may
        // turn them on at a term's start; its election setting goes before
        // both, so a leader whose successor went quiet campaigns again if
        // its heartbeats bring back a newer term.
        let lapsed = silence.lapse(now, hand_over);
        let heartbeat = silence.observe(leads, successor, caught_up).or(lapsed);
        if let Some(on) = silence.elect() {
            raft.runtime_config().elect(on);
        }
        gate.hand_over(silence.handing_over());
        let now_ms = started.elapsed().as_millis() as u64;
        check(&mut gate, raft, majority_contact, now_ms);
        if let Some(on) = heartbeat {
            raft.runtime_config().heartbeat(on);
        }
        shared.may_lead.store(gate.may_lead(), Ordering::Relaxed);
        next += PERIOD;
        let late = (shared.tai)();
        if next <= late {
            next = late.next_multiple_of(PERIOD);
        }
    }
}

/// Writes each new frame of `slot` to its peer's contact listener at
/// `addr`. A dial has [`HELLO_WITHIN`], as the acceptor greets, and the
/// frame it carries first is the newest once it connected. A write that
/// does not drain within the w in force drops the connection.
async fn send(
    slot: Arc<Slot>,
    addr: String,
    tls: TlsConnector,
    endpoint: Endpoint,
    shared: Arc<Shared>,
) {
    let mut buf = vec![0; MAX_REPORT];
    let mut conn = None;
    let mut dial_at = tokio::time::Instant::now();
    loop {
        // Unconnected, it dials each REDIAL even without a frame: the node
        // id its peer's Hello names is what frames are addressed to.
        match conn {
            Some(_) => slot.ready.notified().await,
            None => {
                let _ = tokio::time::timeout_at(dial_at, slot.ready.notified()).await;
            }
        }
        if conn.is_none() && tokio::time::Instant::now() >= dial_at {
            conn = dial(&tls, &endpoint, &slot.name, &addr)
                .await
                .map(|(stream, hello)| {
                    slot.peer.store(hello.node, Ordering::Release);
                    stream
                });
            dial_at = tokio::time::Instant::now() + REDIAL;
        }
        let Some((len, _, _)) = slot.take(&mut buf) else {
            continue;
        };
        let Some(stream) = conn.as_mut() else {
            continue;
        };
        let write = async {
            stream.write_all(&buf[..len]).await?;
            stream.flush().await
        };
        let within = Duration::from_nanos(shared.w.load(Ordering::Relaxed));
        if !matches!(tokio::time::timeout(within, write).await, Ok(Ok(()))) {
            conn = None;
        }
    }
}

/// Dials the contact listener of the incarnation running `slot` at
/// `addr`, within [`HELLO_WITHIN`].
pub(crate) async fn dial(
    tls: &TlsConnector,
    endpoint: &Endpoint,
    slot: &str,
    addr: &str,
) -> Option<(tokio_rustls::client::TlsStream<TcpStream>, Hello)> {
    let dialed = connect(tls, endpoint, Target::Slot(slot), addr);
    tokio::time::timeout(HELLO_WITHIN, dialed).await.ok()?.ok()
}

/// Marks its slot's contact broken when the stream reading it ends.
struct Broke<'a>(&'a Slot);

impl Drop for Broke<'_> {
    fn drop(&mut self) {
        self.0.broke_at.fetch_max(tai_now(), Ordering::AcqRel);
    }
}

/// Accepts peers on the contact listener and puts each report they send
/// into the sender's inbox. A failed accept, such as one out of file
/// descriptors, is tried again after a pause.
async fn receive(
    listener: TcpListener,
    tls: TlsAcceptor,
    endpoint: Endpoint,
    inboxes: Arc<Vec<Arc<Slot>>>,
) {
    let mut connections = JoinSet::new();
    loop {
        let Ok((tcp, _)) = listener.accept().await else {
            tokio::time::sleep(REDIAL).await;
            continue;
        };
        while connections.try_join_next().is_some() {}
        let (tls, endpoint, inboxes) = (tls.clone(), endpoint.clone(), inboxes.clone());
        connections.spawn(async move { read_reports(tcp, &tls, &endpoint, &inboxes).await });
    }
}

async fn read_reports(
    tcp: TcpStream,
    tls: &TlsAcceptor,
    endpoint: &Endpoint,
    inboxes: &[Arc<Slot>],
) -> io::Result<()> {
    let (mut stream, hello) = accept(tcp, tls, endpoint).await?;
    let Some(slot) = inboxes.iter().find(|s| s.name == hello.slot) else {
        let e = format!("node {} of slot {:?} is no peer", hello.node, hello.slot);
        return Err(io::Error::other(e));
    };
    let from = hello.node;
    slot.peer.store(from, Ordering::Release);
    let _broke = Broke(slot);
    let mut buf = vec![0; MAX_REPORT];
    loop {
        stream.read_exact(&mut buf[..HEADER]).await?;
        let len = HEADER + u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        if len > MAX_REPORT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "report too long",
            ));
        }
        stream.read_exact(&mut buf[HEADER..len]).await?;
        let epoch = crate::report::epoch(&buf[..len]).unwrap_or_default();
        if len == HEADER {
            endpoint.epochs().note(from, epoch);
        } else if endpoint.epochs().admit(Kind::Report, from, epoch)? {
            slot.put(&buf[..len], tai_now(), from);
        }
    }
}
