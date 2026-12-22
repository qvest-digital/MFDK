//! The contact thread of a voter watches its clock.

mod common;
#[path = "common/tls.rs"]
mod tls;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mfdk_replica::Raft;
use mfdk_replica::contact::{Contact, Timing};
use mfdk_replica::exchange::{Exchange, tai_now};
use mfdk_replica::net::{Endpoint, Network};
use mfdk_replica::report::Role;
use mfdk_replica::state::StateMachine;
use mfdk_replica::store::{DEFAULT_MAX_STATE, Store, store_bound};
use mfdk_replica::wire::{Hello, WIRE};
use tempfile::TempDir;

use common::Log;
use tls::Ca;

const MS: u64 = 1_000_000;

/// How far each test's TAI clock runs ahead of the kernel's.
static BACK: AtomicU64 = AtomicU64::new(1_000 * MS);
static AHEAD: AtomicU64 = AtomicU64::new(0);

fn stepping_tai() -> u64 {
    tai_now() + AHEAD.load(Ordering::Relaxed)
}

fn stepping_back_tai() -> u64 {
    tai_now() + BACK.load(Ordering::Relaxed)
}

/// A voter of `role` alone in its set, on the TAI clock `tai`.
async fn voter_on(tai: fn() -> u64, role: Role, dir: &TempDir) -> (Exchange, Raft) {
    let ca = Ca::new();
    let store = Store::open(dir.path(), store_bound(DEFAULT_MAX_STATE)).unwrap();
    let state = StateMachine::new(store.clone(), Log::default()).unwrap();
    let hello = Hello {
        slot: String::new(),
        incarnation_seq: 0,
        node: 1,
        wire: WIRE,
        digests: vec![],
        seat: None,
    };
    let (endpoint, _) = Endpoint::new(hello, false);
    let (acceptor, connector) = ca.tls();
    let network = Network::new(connector.clone(), endpoint.clone());
    let raft = Raft::new(
        1,
        Arc::new(mfdk_replica::config()),
        network,
        store.clone(),
        state,
    )
    .await
    .unwrap();
    raft.initialize(BTreeSet::from([1])).await.unwrap();
    let timing = Timing {
        w: 8 * MS,
        g: 6 * MS,
        d: 10 * MS,
        m: 0,
        cap: 80 * MS,
    };
    let exchange = Exchange::start_on(
        tai,
        Contact::new(1, role, timing),
        raft.clone(),
        vec![],
        std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
        (acceptor, connector),
        endpoint,
    )
    .unwrap();
    exchange.follow(&store);
    (exchange, raft)
}

// A voter alone in its set, on a TAI clock the test steps 50 ms ahead of
// the monotonic clock, well past g/2 of 3 ms: its contact thread detects
// the step. A step before the thread's first wake has no reading to be
// compared with, and a wake whose bracket is wider than the step hides
// it, so the clock steps again until one is seen.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_contact_thread_of_an_engine_detects_a_clock_step() {
    detects_a_clock_step(Role::Engine).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_contact_thread_of_a_witness_detects_a_clock_step() {
    detects_a_clock_step(Role::Witness).await;
}

async fn detects_a_clock_step(role: Role) {
    let dir = TempDir::new().unwrap();
    let (exchange, raft) = voter_on(stepping_tai, role, &dir).await;
    let deadline = Instant::now() + Duration::from_secs(60);
    while exchange.with(|c, _| c.stepped_at()).is_none() {
        assert!(Instant::now() < deadline, "no step detected");
        AHEAD.fetch_add(50 * MS, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(exchange);
    raft.shutdown().await.unwrap();
}

// The TAI clock steps back 1 s: the contact thread keeps its period, so
// the voter's peers hear it at once and not only after that second.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clock_step_back_does_not_stall_the_contact_thread() {
    let dir = TempDir::new().unwrap();
    let (exchange, raft) = voter_on(stepping_back_tai, Role::Witness, &dir).await;
    let deadline = Instant::now() + Duration::from_secs(60);
    while exchange.load().periods < 10 {
        assert!(Instant::now() < deadline, "the thread runs");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    BACK.store(0, Ordering::Relaxed);
    let (before, stepped) = (exchange.load().periods, Instant::now());
    while exchange.load().periods < before + 10 {
        assert!(stepped.elapsed() < Duration::from_millis(900), "stalled");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drop(exchange);
    raft.shutdown().await.unwrap();
}
