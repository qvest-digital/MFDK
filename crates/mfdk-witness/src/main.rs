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
//!
//! It logs JSON lines on stdout and serves `/livez`, `/healthz`,
//! `/startupz`, `/readyz` and `/metrics` on `MFDK_OPS_LISTEN`,
//! `0.0.0.0:9090` when unset ([`mfdk_obs`]).

use std::process::ExitCode;
use std::sync::Arc;
use std::{mem, ptr};

use mfdk_obs::health::{Beat, Health};
use mfdk_obs::log::{events, log};
use mfdk_obs::metrics::{Counter, Gauge, OneOf, Registry};
use mfdk_replica::contact::Timing;
use mfdk_replica::exchange::tai_now;
use mfdk_replica::kube::Kube;
use mfdk_replica::witness::{LOG_CAP, Params, Peer, TURN, Witness};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::{TlsAcceptor, TlsConnector};

const MS: u64 = 1_000_000;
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
    refuse(e.exit_code(), &e.to_string())
}

/// Logs the exit with `code` and `message`, writes the termination log,
/// and gives the code to end `main` with.
fn refuse(code: u8, message: &str) -> ExitCode {
    let event = if code == 0 {
        events::EXIT
    } else {
        events::EXIT_FAILED
    };
    let msg = format!("exit {code}: {message}");
    log(event, &msg, json!({"code": code, "reason": message}));
    let _ = std::fs::write(TERMINATION_LOG, message);
    ExitCode::from(code)
}

/// The witness's series.
struct Series {
    beat: Counter,
    role: OneOf,
    term: Gauge,
    commit: Gauge,
    applied: Gauge,
    verified: Gauge,
    guard: Gauge,
    log_bytes: Gauge,
    late: Gauge,
    throttled: Arc<AtomicU64>,
    pressure: Gauge,
}

impl Series {
    fn new(r: &Registry) -> Series {
        let none = "";
        r.gauge(
            "mfdk_build_info",
            &[
                ("mfdk_version", mfdk_obs::VERSION),
                ("function", none),
                ("compute_version", none),
                ("compat_key", none),
                ("domain_runtime", none),
                ("libmxl_sha256", none),
            ],
        )
        .set(1.0);
        r.gauge(
            "mfdk_instance_info",
            &[("profile", "witness"), ("replica", "w")],
        )
        .set(1.0);
        r.gauge("mfdk_witness_log_cap_bytes", &[])
            .set(LOG_CAP as f64);
        let logger = mfdk_obs::log::logger();
        r.counter_on(
            "mfdk_log_records_suppressed_total",
            &[],
            logger.suppressed(),
            1.0,
        );
        let control = [("thread_class", "control")];
        r.counter_on(
            "mfdk_log_records_dropped_total",
            &control,
            logger.dropped(),
            1.0,
        );
        let throttled = Arc::new(AtomicU64::new(0));
        let cpu = "mfdk_process_cpu_throttled_seconds_total";
        r.counter_on(cpu, &[], throttled.clone(), 1e-6);
        Series {
            beat: r.counter("mfdk_rt_heartbeat_total", &[("thread", "supervisor")]),
            role: r.one_of("mfdk_replica_role", &[], "role"),
            term: r.gauge("mfdk_replica_term", &[]),
            commit: r.gauge("mfdk_replica_commit_index", &[]),
            applied: r.gauge("mfdk_replica_applied_index", &[]),
            verified: r.gauge("mfdk_clock_verified", &[]),
            guard: r.gauge("mfdk_clock_guard_seconds", &[]),
            log_bytes: r.gauge("mfdk_witness_log_bytes", &[]),
            late: r.gauge("mfdk_witness_late", &[]),
            throttled,
            pressure: r.gauge("mfdk_process_cpu_pressure_ratio", &[]),
        }
    }

    /// The witness's state after a turn.
    fn sample(&self, w: &Witness) {
        use openraft::ServerState;
        self.beat.inc();
        let m = w.raft.metrics().borrow().clone();
        self.role.set(match m.state {
            ServerState::Leader => "leader",
            ServerState::Follower => "follower",
            ServerState::Candidate => "candidate",
            ServerState::Learner => "learner",
            ServerState::Shutdown => "shutdown",
        });
        self.term.set(m.current_term as f64);
        self.applied
            .set(m.last_applied.map_or(0, |l| l.index) as f64);
        let (commit, verified, guard, late) = w.exchange.with(|c, now| {
            let t = c.timing(now);
            let late = c.measured_w(now).is_some_and(|m| m > t.w);
            let commit = c.last_committed().map_or(0, |l| l.index);
            (commit, c.clock_verified(now), t.g, late)
        });
        self.commit.set(commit as f64);
        self.verified.set(f64::from(u8::from(verified)));
        self.guard.set(guard as f64 / 1e9);
        self.late.set(f64::from(u8::from(late)));
        self.log_bytes.set(w.store.bytes() as f64);
        let (throttled, pressure) = mfdk_obs::cgroup::read(mfdk_obs::cgroup::ROOT);
        if let Some(t) = throttled {
            self.throttled.fetch_max(t, Ordering::Relaxed);
        }
        if let Some(p) = pressure {
            self.pressure.set(p);
        }
    }
}

fn main() -> ExitCode {
    let env = |n| std::env::var(n).unwrap_or_default();
    mfdk_obs::log::context(&[
        ("role", "witness"),
        ("namespace", &env("MFDK_NAMESPACE")),
        ("pod", &env("MFDK_POD_NAME")),
    ]);
    let signals = block_signals();
    let params = match params() {
        Ok(p) => p,
        Err(e) => return refuse(78, &e),
    };
    let registry = Arc::new(Registry::new());
    let series = Series::new(&registry);
    let health = Arc::new(Health::default());
    let listen = std::env::var("MFDK_OPS_LISTEN").ok();
    let served = mfdk_obs::ops::bind(listen.as_deref())
        .and_then(|l| mfdk_obs::ops::serve(l, health.clone().routes(registry.clone())));
    match served {
        Ok(addr) => log(
            events::OPS_LISTENING,
            &format!("ops listener on {addr}"),
            json!({"address": addr.to_string()}),
        ),
        Err(e) => return refuse(78, &format!("the ops listener: {e}")),
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let mut w = match runtime.block_on(Witness::start(params)) {
        Ok(w) => w,
        Err(e) => return exit(e),
    };
    health.start(0);
    loop {
        match runtime.block_on(w.turn(tai_now())) {
            Ok(ready) => health.set_ready(ready),
            Err(e) => return exit(e),
        }
        series.sample(&w);
        health.beat(Beat::Supervisor);
        if signal(&signals) {
            break;
        }
    }
    health.drain();
    log(events::SIGNAL, "signal, departing", Value::Null);
    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let api = |e: &dyn std::fmt::Display| {
        let msg = format!("departure: the API: {e}");
        log(events::DEPARTURE_API, &msg, Value::Null);
    };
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
        None => {
            log(events::DEPARTURE_STEP, "departed", Value::Null);
            ExitCode::SUCCESS
        }
        Some(left) => refuse(0, &left.message()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The witness exports every series the schema gives the `witness`
    // profile, and no other.
    #[test]
    fn the_witness_exports_the_series_the_schema_gives_it() {
        let r = Registry::new();
        let _series = Series::new(&r);
        let text = r.render();
        for spec in &mfdk_obs::metrics::schema().series {
            let exported = text.contains(&format!("# TYPE {} ", spec.name));
            let given = spec.profiles.iter().any(|p| p == "witness");
            assert_eq!(exported, given, "{}", spec.name);
        }
    }
}
