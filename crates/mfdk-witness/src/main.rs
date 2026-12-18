//! The witness of a 2 + W set, as a static binary: it opens its store,
//! starts its log, peer channels and contact exchange, and applies the
//! witness's rules until one ends it ([`mfdk_replica::witness`]).
//!
//! Its configuration comes from the environment:
//!
//! ```text
//! MFDK_CLUSTER_ID      the instance's cluster id
//! MFDK_STORE           the store directory, an in-memory emptyDir
//! MFDK_PEER_LISTEN     address of the log's listener
//! MFDK_CONTACT_LISTEN  address of the contact listener
//! MFDK_PEERS           <node id>=<contact address>, comma separated; an
//!                      engine's node id hashes the incarnation it draws
//!                      at its start, so the list is written once the
//!                      engines run; the keying is interim
//! MFDK_TLS_CERT        PEM certificate chain of this voter
//! MFDK_TLS_KEY         PEM private key
//! MFDK_TLS_CA          PEM certificate of the instance CA
//! ```
//!
//! On SIGTERM it departs: it classifies against its own StatefulSet,
//! `MFDK_STATEFULSET`, through the API (`mfdk_replica::kube`), hands the
//! leadership over if it leads, asks for its `Departure`, which a roll
//! waits for at the gate up to the grace less `T_drain` and 10 s, and
//! leaves once it committed; it writes nothing, so it waits for no A.
//!
//! Exit codes: 0 once departed, with a termination message naming a step
//! a deadline cut short; 78 for a configuration, store or wire version it
//! refuses, 70 for `store_full` and `log_stranded`, 1 for anything else.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use std::{mem, ptr};

use mfdk_replica::contact::Timing;
use mfdk_replica::exchange::tai_now;
use mfdk_replica::kube::Kube;
use mfdk_replica::witness::{Params, Peer, Witness};
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::{TlsAcceptor, TlsConnector};

const MS: u64 = 1_000_000;
/// How often the witness applies its rules.
const TURN: Duration = Duration::from_millis(100);
/// Where Kubernetes reads a container's termination message.
const TERMINATION_LOG: &str = "/dev/termination-log";

/// The timing the contact core holds until the log gives the values in
/// force: the longest hold D and the least lead cap, with w and g above
/// what a set on one network needs. The witness is not ready before.
const START: Timing = Timing {
    w: 20 * MS,
    g: 10 * MS,
    d: 10 * MS,
    m: 0,
    cap: 50 * MS,
};

fn var(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| format!("{name} is not set"))
}

fn peers(list: &str) -> Result<Vec<Peer>, String> {
    list.split(',')
        .map(|p| {
            let (id, contact) = p.split_once('=').ok_or(format!("peer {p:?}"))?;
            let id = id.parse().map_err(|_| format!("peer id {id:?}"))?;
            let contact = contact.to_string();
            Ok(Peer { id, contact })
        })
        .collect()
}

/// TLS that presents this voter's certificate and accepts only peers
/// holding one of the instance CA.
fn tls() -> Result<(TlsAcceptor, TlsConnector), String> {
    // ring builds with a C compiler alone, musl's included; its provider
    // has no post-quantum key exchange.
    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let (cert, key, ca) = (
        var("MFDK_TLS_CERT")?,
        var("MFDK_TLS_KEY")?,
        var("MFDK_TLS_CA")?,
    );
    mfdk_replica::net::tls(provider, &cert, &key, &ca)
}

fn params() -> Result<Params, String> {
    let bind = |name| {
        let addr = var(name)?;
        std::net::TcpListener::bind(&addr).map_err(|e| format!("{name} {addr}: {e}"))
    };
    let (acceptor, connector) = tls()?;
    Ok(Params {
        cluster: var("MFDK_CLUSTER_ID")?,
        store: var("MFDK_STORE")?.into(),
        peers: peers(&var("MFDK_PEERS")?)?,
        listener: bind("MFDK_PEER_LISTEN")?,
        contact: bind("MFDK_CONTACT_LISTEN")?,
        acceptor,
        connector,
        timing: START,
        draw: mfdk_replica::draw,
    })
}

/// Blocks SIGTERM, SIGINT and SIGHUP on the calling thread, before any
/// other thread exists, so every thread inherits the mask and only
/// [`signal`] takes them.
fn block_signals() -> libc::sigset_t {
    // SAFETY: `set` is initialised by sigemptyset before any other call
    // reads it; pthread_sigmask copies it.
    unsafe {
        let mut set = mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, s);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, ptr::null_mut());
        set
    }
}

/// Whether a signal of `set` arrived within [`TURN`].
fn signal(set: &libc::sigset_t) -> bool {
    let ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: TURN.as_nanos() as _,
    };
    // SAFETY: `set` and `ts` are valid for the call; no siginfo is asked
    // for.
    unsafe { libc::sigtimedwait(set, ptr::null_mut(), &ts) > 0 }
}

fn exit(e: mfdk_replica::Error) -> ExitCode {
    eprintln!("mfdk-witness: {e}");
    ExitCode::from(e.exit_code())
}

fn main() -> ExitCode {
    let signals = block_signals();
    let params = match params() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("mfdk-witness: {e}");
            return ExitCode::from(78);
        }
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let mut w = match runtime.block_on(Witness::start(params)) {
        Ok(w) => w,
        Err(e) => return exit(e),
    };
    loop {
        if let Err(e) = runtime.block_on(w.turn(tai_now())) {
            return exit(e);
        }
        if signal(&signals) {
            break;
        }
    }
    eprintln!("mfdk-witness: signal, departing");
    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let api = |e: &dyn std::fmt::Display| eprintln!("mfdk-witness: departure: the API: {e}");
    let kube = Kube::from_env(|n| std::env::var(n).ok(), provider)
        .inspect_err(|e| api(e))
        .ok()
        .flatten();
    let read = async {
        kube.as_ref()?
            .statefulset()
            .await
            .inspect_err(|e| api(e))
            .ok()
    };
    let left = match runtime.block_on(w.depart(read)) {
        Ok(left) => left,
        Err(e) => return exit(e),
    };
    runtime.block_on(w.stop());
    match left {
        None => eprintln!("mfdk-witness: departed"),
        Some(left) => {
            let message = format!("departure: {left:?} unfinished within T_drain");
            eprintln!("mfdk-witness: exit 0: {message}");
            let _ = std::fs::write(TERMINATION_LOG, message);
        }
    }
    ExitCode::SUCCESS
}
