//! What a voter counts of the connections to its peers.

mod common;
#[path = "common/tls.rs"]
mod tls;

use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::Duration;

use mfdk_obs::metrics::Registry;
use mfdk_replica::contact::{Contact, Timing};
use mfdk_replica::exchange::Exchange;
use mfdk_replica::net::{Endpoint, Network, serve};
use mfdk_replica::report::Role;
use mfdk_replica::series::Transport;
use mfdk_replica::state::StateMachine;
use mfdk_replica::store::{DEFAULT_MAX_STATE, Store, store_bound};
use mfdk_replica::wire::{Hello, WIRE, read_hello, write_hello};
use mfdk_replica::{NodeId, Raft};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

fn hello(node: NodeId) -> Hello {
    Hello {
        slot: node.to_string(),
        incarnation_seq: 0,
        node,
        wire: WIRE,
        digests: vec![],
        seat: None,
    }
}

/// The endpoint of voter `node` with the peers 2 and 3, and what it counts.
fn endpoint(node: NodeId) -> (Endpoint, Registry) {
    let registry = Registry::new();
    let series = Transport::register(&registry, &["2".to_owned(), "3".to_owned()]);
    let endpoint = Endpoint::new(hello(node), false).0.reporting(series);
    (endpoint, registry)
}

async fn raft(ca: &tls::Ca, dir: &tempfile::TempDir, endpoint: &Endpoint) -> Raft {
    let store = Store::open(dir.path(), store_bound(DEFAULT_MAX_STATE)).unwrap();
    let network = Network::new(ca.tls().1, endpoint.clone());
    let state = StateMachine::new(store.clone(), common::Log::default()).unwrap();
    let config = Arc::new(mfdk_replica::config());
    Raft::new(1, config, network, store, state).await.unwrap()
}

/// The failed handshakes above 0, as `peer/reason value`.
fn failures(r: &Registry) -> Vec<String> {
    let text = r.render();
    let lines = text
        .lines()
        .filter_map(|l| l.strip_prefix("mfdk_peer_tls_failures_total{peer=\""));
    lines
        .filter(|l| !l.ends_with(" 0"))
        .map(|l| l.replace("\",reason=\"", "/").replace("\"}", ""))
        .collect()
}

fn count(r: &Registry, name: &str, peer: &str) -> u64 {
    let series = format!("mfdk_peer_report_{name}_total{{peer=\"{peer}\"}} ");
    let text = r.render();
    let line = text.lines().find_map(|l| l.strip_prefix(&series));
    line.expect(&series).parse().unwrap()
}

async fn until(what: &str, holds: impl Fn() -> bool) {
    let held = async {
        while !holds() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let held = tokio::time::timeout(Duration::from_secs(10), held).await;
    held.unwrap_or_else(|_| panic!("{what}"));
}

// Each reason a handshake fails for shows under the slot dialed, and under
// `unknown` where the voter accepted, since a peer that failed proved no
// slot. An address nobody listens on is no failed handshake.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_handshake_counts_by_peer_and_reason() {
    let (ca, other) = (tls::Ca::new(), tls::Ca::new());
    let dir = tempfile::TempDir::new().unwrap();
    let (server, accepted) = endpoint(1);
    let raft = raft(&ca, &dir, &server).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let serving = tokio::spawn(serve(listener, ca.tls().0, raft.clone(), server));

    let (client, dialed) = endpoint(3);
    let network = Network::new(ca.tls().1, client.clone());
    let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let nobody = free.local_addr().unwrap().to_string();
    drop(free);
    assert!(network.hello("2", &nobody).await.is_err());
    assert_eq!(failures(&dialed), [""; 0]);

    // The voter there runs slot 1.
    assert!(network.hello("1", &addr).await.is_ok());
    assert!(network.hello("2", &addr).await.is_err());
    assert_eq!(failures(&dialed), ["2/identity 1"]);
    assert_eq!(failures(&accepted), [""; 0]);

    let foreign = Network::new(other.tls().1, client);
    assert!(foreign.hello("3", &addr).await.is_err());
    assert_eq!(failures(&dialed), ["2/identity 1", "3/certificate 1"]);
    until("the acceptor saw the refusal", || {
        failures(&accepted) == ["unknown/certificate 1"]
    })
    .await;

    // No TLS record.
    let mut garbage = TcpStream::connect(&addr).await.unwrap();
    garbage.write_all(&[0; 64]).await.unwrap();
    until("the acceptor saw garbage", || {
        failures(&accepted) == ["unknown/certificate 1", "unknown/io 1"]
    })
    .await;

    // Neither side says anything within the bound.
    let _silent = TcpStream::connect(&addr).await.unwrap();
    let mute = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mute = (mute.local_addr().unwrap().to_string(), mute);
    assert!(network.hello("3", &mute.0).await.is_err());
    let late = ["2/identity 1", "3/certificate 1", "3/timeout 1"];
    assert_eq!(failures(&dialed), late);
    until("the acceptor gave up", || {
        failures(&accepted).contains(&"unknown/timeout 1".to_owned())
    })
    .await;
    serving.abort();
    raft.shutdown().await.unwrap();
}

// A peer that greets and then reads nothing takes reports until the
// buffers on the way are full; from then on each write runs out of time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_that_reads_nothing_times_the_reports_out() {
    let ca = tls::Ca::new();
    let dir = tempfile::TempDir::new().unwrap();
    let (own, counted) = endpoint(1);
    own.epochs().set(Some(1), 0, 0);
    let raft = raft(&ca, &dir, &own).await;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    // Small segments and a small receive buffer, so that the kernel holds
    // tens of kB rather than megabytes.
    for (level, option, value) in [
        (libc::IPPROTO_TCP, libc::TCP_MAXSEG, 536),
        (libc::SOL_SOCKET, libc::SO_RCVBUF, 4096),
    ] {
        let value: libc::c_int = value;
        // SAFETY: setsockopt reads `value`, an int of the length given.
        let set = unsafe {
            let len = size_of::<libc::c_int>() as libc::socklen_t;
            libc::setsockopt(
                listener.as_raw_fd(),
                level,
                option,
                (&raw const value).cast(),
                len,
            )
        };
        assert_eq!(set, 0);
    }
    listener.set_nonblocking(true).unwrap();
    let listener = TcpListener::from_std(listener).unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let acceptor = ca.tls().0;
    let deaf = tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(tcp).await.unwrap();
            read_hello(&mut stream).await.unwrap();
            write_hello(&mut stream, &hello(2)).await.unwrap();
            held.push(stream);
        }
    });

    const MS: u64 = 1_000_000;
    let timing = Timing {
        w: 100 * MS,
        g: 6 * MS,
        d: 10 * MS,
        m: 0,
        cap: 200 * MS,
    };
    let (acceptor, connector) = ca.tls();
    let exchange = Exchange::start(
        Contact::new(1, Role::Engine, timing),
        raft.clone(),
        vec![("2".into(), addr), ("3".into(), "127.0.0.1:1".into())],
        std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
        acceptor,
        connector,
        own,
    )
    .unwrap();
    until("reports were sent", || count(&counted, "bytes", "2") > 0).await;
    until("a report timed out", || {
        count(&counted, "timeouts", "2") > 0
    })
    .await;
    assert_eq!(count(&counted, "bytes", "3"), 0);
    assert_eq!(count(&counted, "timeouts", "3"), 0);
    drop(exchange);
    deaf.abort();
    raft.shutdown().await.unwrap();
}
