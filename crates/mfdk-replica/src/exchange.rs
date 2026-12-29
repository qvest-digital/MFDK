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

use crate::contact::{Contact, PERIOD};
use crate::depart::Silence;
use crate::net::{Endpoint, Kind, Target, accept, connect};
use crate::quorum::{CheckQuorum, check};
use crate::report::{Ids, MAX_REPORT, Names, Report, Role, Standing, decode, encode};
use crate::wire::{HEADER, Hello};
use crate::{NodeId, Raft};

/// How long a sender waits after a dial to a peer's contact listener before
/// the next, and a failed accept before the next.
const REDIAL: Duration = Duration::from_millis(100);

/// The clock readings of one wake whose bracket is too wide, one after the
/// other.
const READS: usize = 4;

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

/// The period after the one at `at`, on the clock that now reads `now`: on
/// its grid again once it ran late or the clock stepped back, so that the
/// jitter is measured from a period the clock reaches.
fn next_after(at: u64, now: u64) -> u64 {
    let next = at + PERIOD;
    match next <= now || next > now + PERIOD {
        true => now.next_multiple_of(PERIOD),
        false => next,
    }
}

/// Reads the clock `tai` for `contact`, which notes a step of it, and again
/// while the reading's bracket is too wide to tell ([`Contact::wake`]). Past
/// [`READS`] the clock is not verified until the next wake.
fn wake(contact: &mut Contact, tai: fn() -> u64) -> u64 {
    let mut now = 0;
    for _ in 0..READS {
        let reading = mfdk_time::Reading::around(tai).expect("CLOCK_MONOTONIC_RAW");
        now = reading.tai;
        if contact.wake(reading) {
            break;
        }
    }
    now
}

/// Sleeps until the clock `tai` reads `at`, one period at most: a step of
/// the clock back delays no more than one report.
fn sleep_until(tai: fn() -> u64, at: u64) {
    let wait = at.saturating_sub(tai()).min(PERIOD);
    let end = clock(libc::CLOCK_MONOTONIC) + wait;
    let ts = libc::timespec {
        tv_sec: (end / 1_000_000_000) as libc::time_t,
        tv_nsec: (end % 1_000_000_000) as libc::c_long,
    };
    // SAFETY: `ts` is a valid timespec, and with TIMER_ABSTIME the
    // remainder pointer is not used, so it may be null.
    while unsafe {
        libc::clock_nanosleep(
            libc::CLOCK_MONOTONIC,
            libc::TIMER_ABSTIME,
            &ts,
            std::ptr::null_mut(),
        )
    } == libc::EINTR
    {}
}

/// One peer's latest report frame, in or out. A newer one replaces it.
struct Slot {
    /// The TAI clock that dates its frames and its breaks.
    tai: fn() -> u64,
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
    fn new(name: &str, tai: fn() -> u64) -> Arc<Slot> {
        Arc::new(Slot {
            tai,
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

struct Shared {
    contact: Mutex<Contact>,
    /// How many periods the contact thread ran.
    periods: AtomicU64,
    may_lead: AtomicBool,
    /// This voter departs and hands leadership over whenever it leads.
    departing: AtomicBool,
    /// The w in force, in ns.
    w: AtomicU64,
    stop: AtomicBool,
    /// [`Exchange::quiet`]: one more report goes out to each peer.
    quiet: AtomicBool,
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
    /// The seq of the report of this replica's process it echoes.
    pub echoes: Option<u64>,
    /// How its newest configuration names this replica's slot.
    pub names: Names,
    /// The log id of the newest configuration it holds.
    pub config: Option<LogId<NodeId>>,
    /// Whether that configuration names it a voter.
    pub voter: bool,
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
    /// [`tai_now`]: a test steps it or sets it off the kernel's.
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
        let inboxes: Arc<Vec<_>> = Arc::new(peers.iter().map(|p| Slot::new(&p.0, tai)).collect());
        let outboxes: Vec<_> = peers.iter().map(|p| Slot::new(&p.0, tai)).collect();
        let boxes = inboxes.iter().chain(&outboxes).cloned().collect();
        let shared = Arc::new(Shared {
            contact: Mutex::new(contact),
            periods: AtomicU64::new(0),
            may_lead: AtomicBool::new(false),
            departing: AtomicBool::new(false),
            w: AtomicU64::new(w),
            stop: AtomicBool::new(false),
            quiet: AtomicBool::new(false),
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

    /// Tries once to send each peer one more report, of what this engine
    /// knows by now, and sends none after it, for an engine that decides no
    /// tick any more while its process still ends: further reports would
    /// keep the others from counting it silent, and tell them nothing new.
    pub fn quiet(&self) {
        self.shared.quiet.store(true, Ordering::Relaxed);
    }

    /// Runs `f` on the contact core with the TAI time now, between two
    /// periods of the contact thread.
    pub fn with<R>(&self, f: impl FnOnce(&mut Contact, u64) -> R) -> R {
        let mut contact = lock(&self.shared.contact);
        let now = wake(&mut contact, self.shared.tai);
        f(&mut contact, now)
    }

    /// Feeds every entry `store` holds and every later change to its log
    /// to the contact core, in log order. The store calls in with its lock
    /// held, so nothing calls the store from inside [`Exchange::with`].
    pub fn follow(&self, store: &crate::store::Store) {
        self.follow_restoring(store, crate::observe::Observed::default);
    }

    /// As [`Exchange::follow`], and after each snapshot install restores
    /// the contact core ([`Contact::restore`]) from what `installed`
    /// returns then: the timings, clock verdicts and rank orders of the
    /// state the snapshot carried, which the log never shows again.
    /// `installed` takes no lock that is held while the store is called, and
    /// runs before the contact core is locked, so no thread waits on the core
    /// behind it.
    pub fn follow_restoring(
        &self,
        store: &crate::store::Store,
        installed: impl Fn() -> crate::observe::Observed + Send + 'static,
    ) {
        // The exchange holds the store by its epochs: the store holding the
        // exchange in turn would keep both, and the store's lock, for good.
        let shared = Arc::downgrade(&self.shared);
        store.observe(move |change| {
            let Some(shared) = shared.upgrade() else {
                return;
            };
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

    /// How many periods the contact thread ran, for the tests.
    #[doc(hidden)]
    pub fn periods(&self) -> u64 {
        self.shared.periods.load(Ordering::Relaxed)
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

fn run(shared: &Shared, raft: &Raft, inboxes: &[Arc<Slot>], outboxes: &[Arc<Slot>]) {
    let _watch = Watch(&shared.stop);
    let mut frame = Box::new([0; MAX_REPORT]);
    let mut gate = CheckQuorum::new(raft.config().election_timeout_min);
    let witness = lock(&shared.contact).role() == Role::Witness;
    let mut silence = Silence::new(witness);
    let hand_over = crate::depart::hand_over(raft.config().election_timeout_max);
    let mut last = Ids::new();
    let mut told_last = false;
    let started = std::time::Instant::now();
    let mut next = (shared.tai)().next_multiple_of(PERIOD);
    while !shared.stop.load(Ordering::Relaxed) {
        sleep_until(shared.tai, next);
        let mut contact = lock(&shared.contact);
        let heard = peer_ids(inboxes, outboxes);
        if heard != last {
            contact.set_booking(&heard);
            last = heard;
        }
        // Read once the core and the metrics are held, so a wait for
        // either does not date what this period learns and sends early.
        let now = wake(&mut contact, shared.tai);
        contact.record_jitter(now.saturating_sub(next), now);
        shared.w.store(contact.timing(now).w, Ordering::Relaxed);
        receive_reports(shared, &mut contact, inboxes, &mut frame[..], now);
        let epoch = shared.epochs.header();
        let quiet = shared.quiet.load(Ordering::Relaxed);
        contact.exchange_period(now, epoch == crate::wire::NO_EPOCH, |to, report| {
            if !told_last && let Some(slot) = outboxes.iter().find(|s| s.peer() == to) {
                slot.encode(report, epoch);
            }
        });
        told_last = quiet;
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
                "rebuilt in place: no donor commits",
                serde_json::json!({}),
            );
        }
        contact.ask_resync(now);
        let (leads, successor, caught_up) = led(raft, &contact, now);
        silence.follow(raft.metrics().borrow().current_leader, now, hand_over);
        let diverged = contact.diverged() && contact.committing_donor(now);
        let last_sound = contact.departs_last_sound(now);
        drop(contact);
        shared.periods.fetch_add(1, Ordering::Relaxed);

        if shared.departing.load(Ordering::Relaxed) {
            silence.depart();
        }
        silence.diverge(diverged);
        silence.last_sound(last_sound);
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
        next = next_after(next, (shared.tai)());
    }
}

/// Writes each new frame of `slot` to its peer's contact listener at
/// `addr`. The frame a connection carries first is the newest once it
/// connected. A write that does not drain within the w in force drops the
/// connection.
async fn send(
    slot: Arc<Slot>,
    addr: String,
    tls: TlsConnector,
    endpoint: Endpoint,
    shared: Arc<Shared>,
) {
    let sent = endpoint.series().sent(&slot.name);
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
        match tokio::time::timeout(within, write).await {
            Ok(Ok(())) => sent.bytes.add(len as u64),
            Ok(Err(_)) => conn = None,
            Err(_) => {
                sent.timeouts.inc();
                conn = None;
            }
        }
    }
}

/// Dials the contact listener of the incarnation running `slot` at
/// `addr`.
pub(crate) async fn dial(
    tls: &TlsConnector,
    endpoint: &Endpoint,
    slot: &str,
    addr: &str,
) -> Option<(tokio_rustls::client::TlsStream<TcpStream>, Hello)> {
    connect(tls, endpoint, Target::Slot(slot), addr).await.ok()
}

/// Marks its slot's contact broken when the stream reading it ends.
struct Broke<'a>(&'a Slot);

impl Drop for Broke<'_> {
    fn drop(&mut self) {
        self.0.broke_at.fetch_max((self.0.tai)(), Ordering::AcqRel);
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
            slot.put(&buf[..len], (slot.tai)(), from);
        }
    }
}

fn peer_ids(inboxes: &[Arc<Slot>], outboxes: &[Arc<Slot>]) -> Ids {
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
    heard
}

fn take_report(
    contact: &mut Contact,
    frame: &[u8],
    group: Option<u64>,
    node: NodeId,
    slot: &str,
    at: u64,
    now: u64,
) -> Option<Latest> {
    let report = decode(frame).ok()?;
    if report.from != node {
        return None;
    }
    contact.name(node, slot);
    // Admission can precede a change of epoch while the frame waits
    // in the inbox. Only the current log supplies fence evidence.
    // A vote can set the header before the first log entry. The
    // sender reports its group only once it has a log or snapshot.
    if group.is_some()
        && crate::report::epoch(frame) == group
        && report.standing.group_epoch == group
        && !report.config.sets.is_empty()
    {
        contact.fold(&report, at, now);
    } else {
        contact.hear_restart(&report, at);
    }
    Some(Latest {
        node,
        standing: report.standing,
        echoes: contact.echoed(&report),
        names: report.names,
        config: report.config.id,
        voter: report.config.contains(node),
        at,
    })
}

fn receive_reports(
    shared: &Shared,
    contact: &mut Contact,
    inboxes: &[Arc<Slot>],
    frame: &mut [u8],
    now: u64,
) {
    let mut latest = lock(&shared.latest);
    for (slot, latest) in inboxes.iter().zip(latest.iter_mut()) {
        // A report counts from the node its own connection's `Hello`
        // names, so an older incarnation accepted after the live one
        // leaves the live one's reports counted.
        if let Some((len, at, node)) = slot.take(frame)
            && let Some(l) = take_report(
                contact,
                &frame[..len],
                shared.epochs.group(),
                node,
                &slot.name,
                at,
                now,
            )
        {
            *latest = Some(l);
        }
        // A peer held silent broke contact as one whose stream ended;
        // a report from before its contact last broke no longer counts.
        if latest.is_some_and(|l| l.at + contact.timing(now).silence() <= now) {
            slot.broke_at.fetch_max(now, Ordering::AcqRel);
        }
        let broke_at = slot.broke_at.load(Ordering::Acquire);
        if latest.is_some_and(|l| l.at <= broke_at) {
            *latest = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contact::Timing;
    use crate::logged::Logged;
    use crate::report::{Config, Listed};
    use openraft::CommittedLeaderId;
    use std::os::unix::process::ExitStatusExt;

    // A contact thread that ends by itself says which before the abort. Run
    // in a process of its own, which dies of it.
    #[test]
    fn a_contact_thread_that_ends_is_told_before_the_abort() {
        const CHILD: &str = "MFDK_THREAD_ENDED_CHILD";
        let name = "exchange::tests::a_contact_thread_that_ends_is_told_before_the_abort";
        if std::env::var_os(CHILD).is_some() {
            // No core file: the child dies on purpose.
            let none = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: `none` is a valid rlimit.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) }, 0);
            drop(Watch(&AtomicBool::new(false)));
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert_eq!(out.status.signal(), Some(libc::SIGABRT), "{out:?}");
        let log = Logged::read(&String::from_utf8_lossy(&out.stdout));
        let ended = log.of("contact.thread_ended").swap_remove(0);
        let thread = ended["thread"].as_str();
        assert!(thread.is_some(), "{ended}");
        let msg = format!("thread {thread:?} of the contact exchange ended");
        assert_eq!(ended, serde_json::json!({"msg": msg, "thread": thread}));
    }

    const MS: u64 = 1_000_000;
    const TIMING: Timing = Timing {
        w: 20 * MS,
        g: MS,
        d: 10 * MS,
        m: 0,
        cap: 80 * MS,
    };

    // The clock reads an hour less than when the period was set: the thread
    // still sleeps one period at most, and the next one is near again.
    #[test]
    fn a_period_past_a_step_back_is_near() {
        let hour = 3_600_000 * MS;
        let before = clock(libc::CLOCK_MONOTONIC);
        sleep_until(|| 0, 10_000 * MS);
        assert!(clock(libc::CLOCK_MONOTONIC) - before < 5_000 * MS);
        assert_eq!(next_after(hour, hour + 1), hour + PERIOD);
        assert_eq!(next_after(hour, hour + 3 * PERIOD - 1), hour + 3 * PERIOD);
        assert_eq!(next_after(hour, 5 * PERIOD - 1), 5 * PERIOD);
    }

    // A break is dated on the clock that dates the reports, not on the
    // kernel's: on a clock behind it, every later report would count as
    // from before the break.
    #[test]
    fn a_break_is_dated_on_the_exchange_s_clock() {
        let slot = Slot::new("peer", || 5);
        drop(Broke(&slot));
        assert_eq!(slot.broke_at.load(Ordering::Acquire), 5);
    }

    fn id(index: u64) -> LogId<NodeId> {
        LogId::new(CommittedLeaderId::new(1, 1), index)
    }

    fn config(ids: &[NodeId]) -> Config {
        let mut config = Config::default();
        config
            .sets
            .push(heapless::Vec::from_slice(ids).unwrap())
            .unwrap();
        config
    }

    fn receive(c: &mut Contact, report: &Report, group: Option<u64>, at: u64) -> Latest {
        let mut frame = [0; MAX_REPORT];
        let len = encode(report, 7, &mut frame).unwrap();
        take_report(c, &frame[..len], group, report.from, "peer", at, at).unwrap()
    }

    fn standing(group_epoch: Option<u64>) -> Standing {
        Standing {
            group_epoch,
            ..Standing::default()
        }
    }

    fn pair() -> (Contact, Contact) {
        let mut a = Contact::new(1, Role::Engine, TIMING);
        a.set_config(config(&[1, 2, 3]), &[]);
        a.set_standing(standing(Some(7)));
        let mut b = Contact::new(2, Role::Engine, TIMING);
        b.set_booking(&[1]);
        b.long_verified();
        a.period(92 * MS, |to, r| {
            if to == 2 {
                receive(&mut b, r, Some(7), 93 * MS);
            }
        });
        (a, b)
    }

    fn quorum(c: &Contact) -> (bool, bool) {
        (
            c.majority_contact(96 * MS),
            c.passed(100 * MS, 105 * MS, 110 * MS, 110 * MS),
        )
    }

    #[test]
    fn holding_an_epoch_before_the_first_entry_only_answers_restart() {
        let (mut a, mut b) = pair();
        b.exchange_period(94 * MS, false, |_, r| {
            let heard = receive(&mut a, r, Some(7), 95 * MS);
            assert_eq!(heard.echoes, Some(a.seq()));
        });
        assert_eq!(quorum(&a), (false, false));
        b.set_config(config(&[1, 2, 3]), &[]);
        b.set_standing(standing(Some(7)));
        b.took_state(0);
        assert!(b.shadow());
        b.period(95 * MS, |to, r| {
            if to == 1 {
                receive(&mut a, r, Some(7), 96 * MS);
            }
        });
        assert_eq!(quorum(&a), (true, true));
    }

    #[test]
    fn an_echo_needs_the_senders_group_and_voting_configuration() {
        for (group, ids) in [
            (None, &[1, 2, 3][..]),
            (Some(8), &[1, 2, 3]),
            (Some(7), &[]),
            (Some(7), &[1, 3]),
        ] {
            let (mut a, mut b) = pair();
            b.set_standing(standing(group));
            if !ids.is_empty() {
                b.set_config(config(ids), &[2]);
            }
            b.period(94 * MS, |to, r| {
                if to == 1 {
                    let heard = receive(&mut a, r, Some(7), 95 * MS);
                    assert_eq!(heard.voter, ids.contains(&2));
                }
            });
            assert_eq!(quorum(&a), (false, false), "{group:?} {ids:?}");
        }
    }

    #[test]
    fn a_restart_answer_cannot_reuse_the_previous_process_echo() {
        let (mut a, mut b) = pair();
        b.set_config(config(&[1, 2, 3]), &[]);
        b.set_standing(standing(Some(7)));
        b.period(94 * MS, |to, r| {
            if to == 1 {
                receive(&mut a, r, Some(7), 95 * MS);
            }
        });
        assert_eq!(quorum(&a), (true, true));
        b.set_standing(standing(None));
        b.period(96 * MS, |to, r| {
            if to == 1 {
                receive(&mut a, r, Some(7), 96 * MS);
            }
        });
        assert_eq!(quorum(&a), (false, false));
    }

    #[test]
    fn one_way_reports_cannot_restore_majority_contact() {
        let (mut a, mut b) = pair();
        b.set_config(config(&[1, 2, 3]), &[]);
        b.set_standing(standing(Some(7)));
        b.period(94 * MS, |to, r| {
            if to == 1 {
                let mut r = r.clone();
                r.echo = None;
                receive(&mut a, &r, Some(7), 95 * MS);
            }
        });
        assert_eq!(quorum(&a), (false, false));
        let late = 97 * MS + TIMING.silence();
        b.period(late - MS, |to, r| {
            if to == 1 {
                receive(&mut a, r, Some(7), late);
            }
        });
        assert!(!a.majority_contact(late));
    }

    #[test]
    fn only_an_echo_with_its_listings_can_pass_the_fence() {
        let mut learner = Contact::new(2, Role::Engine, TIMING);
        learner.set_booking(&[1, 3]);
        let mut voters = [1, 3].map(|v| {
            let mut c = Contact::new(v, Role::Engine, TIMING);
            c.set_config(config(&[1, 3, 4]), &[2]);
            c.set_standing(standing(Some(7)));
            c.committed(id(24), 100 * MS, None, 70 * MS);
            c.long_verified();
            c
        });
        learner.period(92 * MS, |to, r| {
            voters[usize::from(to == 3)].fold(r, 93 * MS, 93 * MS)
        });
        for voter in &mut voters {
            voter.period(94 * MS, |to, r| {
                if to == 2 {
                    assert_eq!(r.listed[0].log_id, id(24));
                    let latest = receive(&mut learner, r, None, 95 * MS);
                    assert_eq!(latest.echoes, Some(learner.seq()));
                    let mut next = Contact::new(2, Role::Engine, TIMING);
                    next.set_process(1);
                    let latest = receive(&mut next, r, None, 95 * MS);
                    assert_eq!(latest.echoes, None, "of the process before");
                }
            });
        }
        learner.set_config(config(&[1, 3, 4]), &[2]);
        learner.note_commit(id(23));
        let passes = |c: &Contact| c.passed(100 * MS, 105 * MS, 110 * MS, 110 * MS);
        assert!(!passes(&learner));
        assert!(!learner.majority_contact(110 * MS));
        learner.period(96 * MS, |to, r| {
            if to != 4 {
                voters[usize::from(to == 3)].fold(r, 97 * MS, 97 * MS)
            }
        });
        for voter in &mut voters {
            voter.period(98 * MS, |to, r| {
                if to == 2 {
                    receive(&mut learner, r, Some(7), 99 * MS);
                }
            });
        }
        assert!(!passes(&learner), "no voter asks a learner");
        learner.set_config(config(&[1, 2, 3]), &[]);
        assert!(passes(&learner));
        assert!(learner.in_doubt(100 * MS, 110 * MS));
    }

    #[test]
    fn a_fresh_peers_report_serves_restart_and_config_checks_only() {
        let mut c = Contact::new(2, Role::Engine, TIMING);
        c.set_booking(&[1]);
        c.set_config_hash([1; 32]);
        let mut r = Report {
            from: 1,
            seq: 9,
            ..Report::default()
        };
        r.own.config_hash = Some([2; 32]);
        let mut frame = [0; MAX_REPORT];
        let len = encode(&r, crate::wire::NO_EPOCH, &mut frame).unwrap();
        take_report(&mut c, &frame[..len], None, 1, "peer", MS, MS).unwrap();
        assert!(c.other_config(1));
        assert!(!c.swappable(1));
        let mut echo = None;
        c.exchange_period(2 * MS, true, |_, r| echo = r.echo);
        assert_eq!(echo.unwrap().seq, 9);
        c.set_config(config(&[1, 2]), &[]);
        take_report(&mut c, &frame[..len], Some(7), 1, "peer", 3 * MS, 3 * MS).unwrap();
        assert!(!c.majority_contact(3 * MS));
        c.period(4 * MS, |_, r| assert!(r.echo.is_none()));
    }

    #[test]
    fn a_silent_peers_commit_counts_only_in_its_group() {
        let old = Report {
            from: 1,
            seq: 1,
            committed: Some(id(24)),
            standing: standing(Some(7)),
            config: config(&[1, 2, 3]),
            ..Report::default()
        };
        for group in [None, Some(8), Some(7)] {
            let mut c = Contact::new(2, Role::Engine, TIMING);
            c.set_booking(&[1, 3]);
            receive(&mut c, &old, group, MS);
            c.set_config(config(&[1, 2, 3]), &[]);
            c.note_commit(id(23));
            let peer = Report {
                from: 3,
                seq: 1,
                committed: Some(id(23)),
                ..Report::default()
            };
            c.fold(&peer, 50 * MS, 50 * MS);
            assert!(c.silent(1, 50 * MS));
            assert_eq!(
                c.known_commit(),
                Some(id(if group == Some(7) { 24 } else { 23 }))
            );
        }
    }

    #[test]
    fn a_fresh_voter_hears_the_old_group_without_inheriting_its_log() {
        let mut old = Report {
            from: 1,
            seq: 1,
            ..Report::default()
        };
        old.standing.group_epoch = Some(7);
        old.config = config(&[1, 2, 3]);
        old.unlisted_min = Some((120, id(24)));
        old.listed
            .push(Listed {
                log_id: id(24),
                apply_ns: 100,
                retimes: false,
            })
            .unwrap();
        for group in [None, Some(8)] {
            let mut c = Contact::new(2, Role::Engine, TIMING);
            c.set_booking(&[1]);
            assert_eq!(receive(&mut c, &old, group, 101).standing, old.standing);
            c.note_commit(id(23));
            c.took_state(0);
            assert!(!c.in_doubt(200, 200));
        }
    }
}
