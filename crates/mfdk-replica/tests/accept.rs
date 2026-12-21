//! The log listener outlives a failed accept. A binary of its own, since
//! it lowers the process's file descriptor limit and redirects its stdout.

mod common;
#[path = "common/tls.rs"]
mod tls;

use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mfdk_replica::Raft;
use mfdk_replica::net::{ACCEPT_BACKOFF, Endpoint, Network, serve};
use mfdk_replica::state::StateMachine;
use mfdk_replica::store::{DEFAULT_MAX_STATE, Store, store_bound};
use mfdk_replica::wire::{Hello, WIRE};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

// With no descriptor left, the listener's accept fails at once. It logs
// that and tries again after a pause, so it does not spin, and once
// descriptors are free again it answers the next connection.
#[tokio::test]
async fn the_log_listener_keeps_accepting_after_a_failed_accept() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = Store::open(dir.path(), store_bound(DEFAULT_MAX_STATE)).unwrap();
    let hello = Hello {
        slot: "0".into(),
        incarnation_seq: 1,
        node: 1,
        wire: WIRE,
        digests: vec![],
        seat: None,
    };
    let (endpoint, _refusals) = Endpoint::new(hello, true);
    let (acceptor, connector) = tls::Ca::new().tls();
    let network = Network::new(connector, endpoint.clone());
    let state = StateMachine::new(store.clone(), common::Log::default()).unwrap();
    let config = Arc::new(mfdk_replica::config());
    let raft = Raft::new(1, config, network, store, state).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // A client connected before the descriptors run out waits in the
    // backlog, so the accept has a connection to fail on.
    let _waiting = tokio::net::TcpStream::connect(addr).await.unwrap();

    let log = tempfile::NamedTempFile::new().unwrap();
    // SAFETY: dup returns a descriptor of its own, or -1, which the assert
    // refuses before it is owned.
    let stdout = unsafe {
        let fd = libc::dup(1);
        assert!(fd >= 0);
        OwnedFd::from_raw_fd(fd)
    };
    // SAFETY: getrlimit writes the limit into `limit`, a valid rlimit.
    let mut limit = unsafe { std::mem::zeroed::<libc::rlimit>() };
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
        0
    );
    let low = libc::rlimit {
        rlim_cur: 256.min(limit.rlim_max),
        rlim_max: limit.rlim_max,
    };
    // SAFETY: setrlimit reads `low`, a valid rlimit; dup2 replaces stdout
    // with the open log file.
    unsafe {
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &low), 0);
        assert_eq!(libc::dup2(log.as_raw_fd(), 1), 1);
    }
    let fill = File::open("/dev/null").unwrap();
    let mut held: Vec<OwnedFd> = Vec::new();
    while let Ok(fd) = fill.try_clone() {
        held.push(fd.into());
    }
    let began = Instant::now();
    let server = tokio::spawn(serve(listener, acceptor, raft.clone(), endpoint));
    tokio::time::sleep(3 * ACCEPT_BACKOFF).await;
    let tries = began.elapsed().as_millis() / ACCEPT_BACKOFF.as_millis() + 1;
    drop(held);
    // SAFETY: setrlimit reads `limit`, the limit read above; dup2 puts the
    // stdout saved above back.
    unsafe {
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
        assert_eq!(libc::dup2(stdout.as_raw_fd(), 1), 1);
    }

    assert!(!server.is_finished(), "the listener ended");
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    // No TLS record: the acceptor drops the connection, which only an
    // accepted one sees.
    client.write_all(&[0; 64]).await.unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), client.read_to_end(&mut answer))
        .await
        .expect("no accept")
        .ok();

    let mut lines = String::new();
    log.reopen().unwrap().read_to_string(&mut lines).unwrap();
    let logged = lines.matches(r#""event":"replica.accept_failed""#).count();
    assert!((1..=tries as usize).contains(&logged), "{tries}: {lines}");
    server.abort();
    raft.shutdown().await.unwrap();
}
