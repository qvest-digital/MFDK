//! The contact thread as it runs: three voters exchange reports over TLS on
//! loopback. This binary counts every allocation made on a thread named
//! `contact`, so it holds one test only.

mod common;
#[path = "common/tls.rs"]
mod tls;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use mfdk_replica::contact::{Contact, Timing};
use mfdk_replica::exchange::Exchange;
use mfdk_replica::net::{Endpoint, Network};
use mfdk_replica::report::Role;
use mfdk_replica::state::StateMachine;
use mfdk_replica::store::{DEFAULT_MAX_STATE, Store, store_bound};
use mfdk_replica::wire::{Hello, WIRE};
use mfdk_replica::{NodeId, Raft};
use openraft::{CommittedLeaderId, LogId};
use tempfile::TempDir;

use common::Log;
use tls::Ca;

/// Allocations on threads named `contact`.
static ON_CONTACT: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// 0 not yet known, 1 a contact thread, 2 another thread, 3 finding out.
    static KIND: Cell<u8> = const { Cell::new(0) };
}

fn count() {
    let kind = match KIND.get() {
        0 => {
            KIND.set(3);
            let contact = std::thread::current().name() == Some("contact");
            let kind = if contact { 1 } else { 2 };
            KIND.set(kind);
            kind
        }
        kind => kind,
    };
    if kind == 1 {
        ON_CONTACT.fetch_add(1, Ordering::Relaxed);
    }
}

struct Counting;

// SAFETY: every call goes to the system allocator unchanged; counting
// touches only an atomic and a thread-local without a destructor.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: the caller's contract for `alloc` is passed on as is.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System` through `alloc` or `realloc`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count();
        // SAFETY: as for `dealloc`, and the caller's contract for `realloc`.
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const MS: u64 = 1_000_000;

struct Voter {
    raft: Raft,
    exchange: Exchange,
    _dir: TempDir,
}

/// Three voters in one configuration whose logs never reach each other;
/// only their contact exchanges do.
async fn three(ca: &Ca) -> Vec<Voter> {
    let listeners: Vec<_> = (0..3)
        .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    let addrs: Vec<_> = listeners
        .iter()
        .map(|l| l.local_addr().unwrap().to_string())
        .collect();
    let mut voters = vec![];
    for (id, listener) in (1..=3).zip(listeners) {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path(), store_bound(DEFAULT_MAX_STATE)).unwrap();
        let state = StateMachine::new(store.clone(), Log::default()).unwrap();
        let hello = Hello {
            slot: id.to_string(),
            incarnation_seq: 0,
            node: id,
            wire: WIRE,
            digests: vec![],
            seat: None,
        };
        let (endpoint, _) = Endpoint::new(hello, false);
        endpoint.epochs().set(Some(1), 0, 0);
        let (acceptor, connector) = ca.tls();
        let network = Network::new(connector.clone(), endpoint.clone());
        let config = Arc::new(mfdk_replica::config());
        let raft = Raft::new(id, config, network, store.clone(), state)
            .await
            .unwrap();
        raft.initialize(BTreeSet::from([1, 2, 3])).await.unwrap();
        let timing = Timing {
            w: 8 * MS,
            g: 6 * MS,
            d: 10 * MS,
            m: 0,
            cap: 80 * MS,
        };
        let peers = (1..=3)
            .filter(|&p| p != id)
            .map(|p: NodeId| (p.to_string(), addrs[p as usize - 1].clone()))
            .collect();
        let exchange = Exchange::start(
            Contact::new(id, Role::Engine, timing),
            raft.clone(),
            peers,
            listener,
            acceptor,
            connector,
            endpoint,
        )
        .unwrap();
        exchange.follow(&store);
        exchange.set_standing(mfdk_replica::report::Standing {
            group_epoch: Some(1),
            ..Default::default()
        });
        voters.push(Voter {
            raft,
            exchange,
            _dir: dir,
        });
    }
    voters
}

/// Whether `v` measured a round trip to both peers and heard a report each
/// sent after `since`.
fn exchanged(v: &Voter, since: u64) -> bool {
    v.exchange.with(|c, _| {
        let of = |p: &NodeId| *p != c.me();
        (1..=3).filter(of).all(|p| {
            c.clock_offset(p).is_some() && c.heard(p).is_some_and(|(sent, _)| sent > since)
        })
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_contact_thread_reports_every_period_without_allocating() {
    let ca = Ca::new();
    let voters = three(&ca).await;
    // At the design's timing a voter passes the fence only on an echo of a
    // report it sent within the last 8 ms. A period longer than that, or
    // reports taking more than a few ms each way, never pass; a loaded
    // runner has to run two voters' threads on time once in the bound.
    let fenced = async {
        let mut passed = [false; 3];
        while !passed.iter().all(|&p| p) {
            for (p, v) in passed.iter_mut().zip(&voters) {
                *p |= v
                    .exchange
                    .with(|c, now| c.passed(now - 20 * MS, now, now, now));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), fenced)
        .await
        .expect("each voter passed the fence");
    let started = mfdk_replica::exchange::tai_now();
    while !voters.iter().all(|v| exchanged(v, started + 100 * MS)) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let before: Vec<_> = voters.iter().map(|v| v.exchange.periods()).collect();
    let since = mfdk_replica::exchange::tai_now() + 200 * MS;
    let allocated = ON_CONTACT.load(Ordering::Relaxed);

    // Entries to list and fold while counting.
    for index in 1..=50 {
        voters[0].exchange.with(|c, now| {
            let log_id = LogId::new(CommittedLeaderId::new(1, 1), index);
            c.committed(log_id, now + 60 * MS, None, now);
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // 200 periods, and reports of each peer sent 200 ms on, however long a
    // loaded runner takes for them; the bound only catches a hang.
    let counted =
        |v: &Voter, before: &u64| v.exchange.periods() - before > 200 && exchanged(v, since);
    let enough = async {
        while !voters.iter().zip(&before).all(|(v, b)| counted(v, b)) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), enough)
        .await
        .expect("the exchanges ran 200 periods and heard both peers");

    assert_eq!(
        ON_CONTACT.load(Ordering::Relaxed),
        allocated,
        "no allocation"
    );
    let held = |v: &Voter| v.exchange.with(|c, _| c.known().len());
    assert!(
        voters[1..].iter().all(|v| held(v) > 0),
        "listed to the others"
    );
    // A slot nobody runs stays unmeasured beside the two in contact. A
    // sample taken while a loaded host holds a peer out of contact has no
    // value for it, so it is sampled until both have one.
    let registry = mfdk_obs::metrics::Registry::new();
    let slots = ["2", "3", "9"].map(str::to_owned);
    let mut peers = mfdk_replica::series::Peers::register(&registry, slots);
    let value = |text: &str, name: &str, slot: &str| -> f64 {
        let series = format!("mfdk_{name}{{peer=\"{slot}\"}} ");
        let line = text.lines().find_map(|l| l.strip_prefix(&series));
        line.expect(&series).parse().unwrap()
    };
    let measured = async {
        loop {
            peers.sample(&voters[0].exchange);
            let text = registry.render();
            let names = [
                "peer_contact_age_seconds",
                "clock_offset_seconds",
                "clock_peer_verified",
            ];
            let missing = |slot| (names.iter()).any(|name| value(&text, name, slot).is_nan());
            if !["2", "3"].into_iter().any(missing) {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let text = tokio::time::timeout(Duration::from_secs(30), measured)
        .await
        .expect("both peers measured in one sample");
    for slot in ["2", "3"] {
        let age = value(&text, "peer_contact_age_seconds", slot);
        assert!((0.0..1.0).contains(&age), "{slot}: {age}");
        // One host, one clock: the offset is the exchange's own error.
        let offset = value(&text, "clock_offset_seconds", slot);
        assert!(offset.abs() < 0.1, "{slot}: {offset}");
        let verified = value(&text, "clock_peer_verified", slot);
        assert!([0.0, 1.0].contains(&verified), "{slot}: {verified}");
    }
    assert!(value(&text, "peer_contact_age_seconds", "9").is_nan());
    assert!(value(&text, "clock_offset_seconds", "9").is_nan());
    assert!(value(&text, "clock_peer_verified", "9").is_nan());
    for v in voters {
        drop(v.exchange);
        v.raft.shutdown().await.unwrap();
    }
}
