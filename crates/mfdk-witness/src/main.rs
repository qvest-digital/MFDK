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
//! MFDK_PEERS           <slot>=<log address>/<contact address> of every
//!                      voter, comma separated, an engine by its ordinal;
//!                      the witness skips its own slot `w` and reads the
//!                      contact address; a node id is the one its `Hello`
//!                      names
//! MFDK_PEER_CA         directory of the instance CA: ca.crt and ca.key
//! MFDK_PEER_HOST       this voter's host name, which its leaf names
//! ```
//!
//! On SIGTERM it departs: it classifies against its own StatefulSet,
//! `MFDK_STATEFULSET`, through the API (`mfdk_replica::kube`), hands the
//! leadership over if it leads, asks for its `Departure`, which a roll
//! waits for at the gate up to 660 s, and
//! leaves once it committed; it writes nothing, so it waits for no A.
//!
//! `mfdk-witness --mfdk-gate ...` runs the roll gate instead
//! ([`mfdk_obs::gate`]). `mfdk-witness --mfdk-selfcheck` resolves a name
//! and serves `/livez` once, then exits 0, or 78 naming the failed step
//! ([`mfdk_obs::selfcheck`]).
//!
//! Exit codes: 0 once departed, with a termination message naming a step
//! a deadline cut short; 78 for a configuration, store or wire version it
//! refuses, 70 for `store_full` and `log_stranded`, 1 for anything else.
//!
//! It logs JSON lines on stdout and serves `/livez`, `/healthz`,
//! `/startupz`, `/readyz`, `/metrics`, `/status` and `/replicas` on
//! `MFDK_OPS_LISTEN`, `0.0.0.0:9090` when unset ([`mfdk_obs`]).

use std::path::Path;
use std::process::ExitCode;
use std::ptr;
use std::sync::Arc;

use mfdk_obs::health::{Beat, Health};
use mfdk_obs::log::{events, log};
use mfdk_obs::metrics::{Counter, Gauge, OneOf, Registry};
use mfdk_obs::selfcheck;
use mfdk_replica::contact::{Contact, Timing};
use mfdk_replica::exchange::tai_now;
use mfdk_replica::kube::Kube;
use mfdk_replica::pki;
use mfdk_replica::series::Peers;
use mfdk_replica::witness::{self, LOG_CAP, Params, Peer, TURN, Witness};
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

/// The value of `name`. An empty value counts as unset, so the witness
/// never starts without the cluster id of its seat.
fn var(name: &str) -> Result<String, String> {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{name} is not set"))
}

/// The engines of `list`, which names every voter, the witness included,
/// as `<slot>=<log address>/<contact address>`: the witness reads the
/// contact address.
fn peers(list: &str) -> Result<Vec<Peer>, String> {
    list.split(',')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let refused = || format!("peer {p:?} is not <slot>=<log>/<contact>");
            let (slot, addrs) = p.split_once('=').ok_or_else(refused)?;
            let (_, contact) = addrs.split_once('/').ok_or_else(refused)?;
            let (slot, contact) = (slot.to_string(), contact.to_string());
            Ok(Peer { slot, contact })
        })
        .filter(|p| !matches!(p, Ok(p) if p.slot == mfdk_replica::witness::SLOT))
        .collect()
}

/// TLS that presents a leaf this voter issues from the instance CA and
/// accepts only peers holding one; the expiries and failed reissues go
/// to `s`.
fn tls(cluster: &str, s: &Series) -> Result<(TlsAcceptor, TlsConnector), String> {
    // ring builds with a C compiler alone, musl's included; its provider
    // has no post-quantum key exchange.
    #[expect(
        deprecated,
        reason = "deprecated for lacking post-quantum key exchange; ring builds with a C compiler alone"
    )]
    let provider = Arc::new(ring::default_provider());
    let ca = var("MFDK_PEER_CA")?;
    let host = var("MFDK_PEER_HOST")?;
    let at = (cluster, witness::SLOT);
    let every = pki::Renew::default();
    pki::tls(
        provider,
        Path::new(&ca),
        at,
        &host,
        every,
        s.peer_tls.clone(),
    )
    .map_err(|e| format!("MFDK_PEER_CA {ca}: {e}"))
}

fn params(s: &Series) -> Result<Params, String> {
    let bind = |name| {
        let addr = var(name)?;
        std::net::TcpListener::bind(&addr).map_err(|e| format!("{name} {addr}: {e}"))
    };
    let cluster = var("MFDK_CLUSTER_ID")?;
    let (acceptor, connector) = tls(&cluster, s)?;
    Ok(Params {
        cluster,
        store: var("MFDK_STORE")?.into(),
        peers: peers(&var("MFDK_PEERS")?)?,
        listener: bind("MFDK_PEER_LISTEN")?,
        contact: bind("MFDK_CONTACT_LISTEN")?,
        acceptor,
        connector,
        timing: START,
        draw: mfdk_replica::fresh,
    })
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
    lifecycle: OneOf,
    role: OneOf,
    term: Gauge,
    commit: Gauge,
    applied: Gauge,
    verified: Gauge,
    guard: Gauge,
    log_bytes: Gauge,
    late: Gauge,
    roll_departed: Gauge,
    /// Where the cgroup it reads is mounted.
    cgroup: String,
    throttled: Arc<AtomicU64>,
    pressure: Gauge,
    rejoins: Vec<(&'static str, Counter)>,
    peer_tls: pki::Watch,
    peers: Peers,
}

impl Series {
    /// Registers the witness's series, with the engines in `slots`.
    fn new(r: &Registry, slots: impl IntoIterator<Item = String>) -> Series {
        let none = "";
        r.gauge(
            "mfdk_build_info",
            &[
                ("mfdk_version", mfdk_obs::VERSION),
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
            lifecycle: r.one_of("mfdk_lifecycle_state", &[], "state"),
            role: r.one_of("mfdk_replica_role", &[], "role"),
            term: r.gauge("mfdk_replica_term", &[]),
            commit: r.gauge("mfdk_replica_commit_index", &[]),
            applied: r.gauge("mfdk_replica_applied_index", &[]),
            verified: r.gauge("mfdk_clock_verified", &[]),
            guard: r.gauge("mfdk_clock_guard_seconds", &[]),
            log_bytes: r.gauge("mfdk_witness_log_bytes", &[]),
            late: r.gauge("mfdk_witness_late", &[]),
            roll_departed: r.gauge("mfdk_replica_roll_departed", &[]),
            cgroup: mfdk_obs::cgroup::ROOT.into(),
            throttled,
            pressure: r.gauge("mfdk_process_cpu_pressure_ratio", &[]),
            rejoins: (mfdk_replica::rejoin::CAUSES.iter())
                .map(|&c| (c, r.counter("mfdk_replica_rejoins_total", &[("cause", c)])))
                .collect(),
            peers: Peers::register(r, slots),
            peer_tls: pki::Watch {
                ca_expiry: r.gauge(
                    "mfdk_tls_cert_expiry_timestamp_seconds",
                    &[("cert", "peer_ca")],
                ),
                leaf_expiry: r.gauge(
                    "mfdk_tls_cert_expiry_timestamp_seconds",
                    &[("cert", "peer_leaf")],
                ),
                reissue_failures: r.counter("mfdk_peer_leaf_reissue_failures_total", &[]),
            },
        }
    }

    /// The rejoins by exit 75 the witness's restart record counts, by
    /// cause, read at its start.
    fn rejoins(&self, w: &Witness) {
        let counts = w.store.record().unwrap_or_default().rejoins;
        for (cause, c) in &self.rejoins {
            c.raise(counts.get(*cause).copied().unwrap_or(0));
        }
    }

    /// The witness's state after a turn, as its series and as the
    /// `/status` and `/replicas` pages of `health`.
    fn sample(&mut self, w: &Witness, health: &Health, lifecycle: &'static str) {
        use openraft::ServerState;
        self.beat.inc();
        self.peers.sample(&w.exchange);
        let spared = |c: &mut Contact, now| c.roll_departed(|v| v != w.id, now);
        let departed = w.exchange.with(spared);
        self.roll_departed.set(f64::from(u8::from(departed)));
        self.lifecycle.set(lifecycle);
        let m = w.raft.metrics().borrow().clone();
        let role = match m.state {
            ServerState::Leader => "leader",
            ServerState::Follower => "follower",
            ServerState::Candidate => "candidate",
            ServerState::Learner => "learner",
            ServerState::Shutdown => "shutdown",
        };
        self.role.set(role);
        self.term.set(m.current_term as f64);
        let applied = m.last_applied.map_or(0, |l| l.index);
        self.applied.set(applied as f64);
        let ids: Vec<_> = m.membership_config.membership().voter_ids().collect();
        let (commit, verified, t, measured, engines, voters) = w.exchange.with(|c, now| {
            let engines: Vec<Value> = ids
                .iter()
                .filter(|&&id| id != w.id)
                .map(|&id| {
                    json!({
                        "id": id.to_string(),
                        "snapshotIndex": c.snapshot_index(id),
                        "inContact": c.in_contact(id, now),
                    })
                })
                .collect();
            let voters: Vec<Value> = ids
                .iter()
                .map(|&id| {
                    let heard = c.heard(id).map(|(sent, own)| {
                        json!({
                            "agoNs": now.saturating_sub(sent),
                            "role": format!("{:?}", own.role).to_lowercase(),
                            "ready": own.ready,
                            "withdrawn": own.withdrawn.is_some(),
                            "clockVerified": own.clock_verified,
                            "diverged": own.diverged,
                        })
                    });
                    json!({
                        "id": id.to_string(),
                        "self": id == w.id,
                        "direct": c.in_contact(id, now),
                        "clockOut": c.clock_out(id),
                        "heard": heard,
                    })
                })
                .collect();
            let commit = c.last_committed().map_or(0, |l| l.index);
            let verified = c.clock_verified(now);
            (
                commit,
                verified,
                c.timing(now),
                c.measured_w(now),
                engines,
                voters,
            )
        });
        let late = measured.is_some_and(|m| m > t.w);
        self.commit.set(commit as f64);
        self.verified.set(f64::from(u8::from(verified)));
        self.guard.set(t.g as f64 / 1e9);
        self.late.set(f64::from(u8::from(late)));
        health.publish(
            "/status",
            json!({
                "build": {"mfdkVersion": mfdk_obs::VERSION, "profile": "witness"},
                "lifecycle": lifecycle,
                "ready": health.ready(),
                "witness": {
                    "role": role,
                    "term": m.current_term,
                    "commitIndex": commit,
                    "appliedIndex": applied,
                    "clockVerified": verified,
                    "timing": {"wNs": t.w, "gNs": t.g, "dNs": t.d, "mNs": t.m, "capNs": t.cap},
                    "logBytes": w.store.bytes(),
                    "logCapBytes": LOG_CAP,
                    "late": late,
                    "measuring": measured.is_none(),
                    "engines": engines,
                },
            }),
        );
        health.publish(
            "/replicas",
            json!({
                "ready": health.ready(),
                "measuring": measured.is_none(),
                "voters": voters,
                "unheard": w.exchange.unheard(),
            }),
        );
        self.log_bytes.set(w.store.bytes() as f64);
        let (throttled, pressure) = mfdk_obs::cgroup::read(&self.cgroup);
        if let Some(t) = throttled {
            self.throttled.fetch_max(t, Ordering::Relaxed);
        }
        if let Some(p) = pressure {
            self.pressure.set(p);
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(mfdk_obs::gate::GATE) {
        return mfdk_obs::gate::main(&args[2..]).into();
    }
    if args.get(1).map(String::as_str) == Some(selfcheck::FLAG) {
        let routes = Arc::new(Health::default()).routes(Arc::new(Registry::new()));
        return match selfcheck::resolver().and_then(|()| selfcheck::livez(routes)) {
            Ok(()) => ExitCode::SUCCESS,
            Err((step, why)) => refuse(78, &format!("{step}: {why}")),
        };
    }
    let env = |n| std::env::var(n).unwrap_or_default();
    mfdk_obs::log::context(&[
        ("role", "witness"),
        ("namespace", &env("MFDK_NAMESPACE")),
        ("pod", &env("MFDK_POD_NAME")),
    ]);
    let signals = mfdk_replica::depart::block_signals();
    let registry = Arc::new(Registry::new());
    // `params` refuses a list that does not parse.
    let engines = var("MFDK_PEERS")
        .and_then(|l| peers(&l))
        .unwrap_or_default();
    let mut series = Series::new(&registry, engines.into_iter().map(|p| p.slot));
    let params = match params(&series) {
        Ok(p) => p,
        Err(e) => return refuse(78, &e),
    };
    let health = Arc::new(Health::exported(&registry, tai_now));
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
    series.rejoins(&w);
    health.start(0);
    loop {
        let ready = match runtime.block_on(w.turn(tai_now())) {
            Ok(ready) => ready,
            Err(e) => return exit(e),
        };
        health.set_ready(ready);
        series.sample(&w, &health, if ready { "producing" } else { "starting" });
        health.beat(Beat::Supervisor);
        if signal(&signals) {
            break;
        }
    }
    health.drain();
    series.sample(&w, &health, "draining");
    log(events::SIGNAL, "signal, departing", Value::Null);
    #[expect(
        deprecated,
        reason = "deprecated for lacking post-quantum key exchange; ring builds with a C compiler alone"
    )]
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

    // The chart renders one list of every voter at 2w, the witness's own
    // entry included: the witness reads each engine's contact address.
    #[test]
    fn the_witness_reads_the_charts_list_without_its_own_slot() {
        let list =
            "0=p-0.svc:9443/p-0.svc:9444,1=p-1.svc:9443/p-1.svc:9444,w=p-w.svc:9443/p-w.svc:9444";
        let read: Vec<_> = (peers(list).unwrap().into_iter())
            .map(|p| (p.slot, p.contact))
            .collect();
        let engine = |s: &str| (s.to_string(), format!("p-{s}.svc:9444"));
        assert_eq!(read, [engine("0"), engine("1")]);
        for bad in ["0p-0.svc:9444", "0=p-0.svc:9444"] {
            assert!(peers(bad).is_err(), "{bad}");
        }
    }

    // The witness exports every series the schema gives the `witness`
    // profile, and no other.
    #[test]
    fn the_witness_exports_the_series_the_schema_gives_it() {
        let r = Registry::new();
        let _series = Series::new(&r, ["0".to_owned()]);
        let _health = Health::exported(&r, tai_now);
        let text = r.render();
        for spec in &mfdk_obs::metrics::schema().series {
            let exported = text.contains(&format!("# TYPE {} ", spec.name));
            let given = spec.profiles.iter().any(|p| p == "witness");
            assert_eq!(exported, given, "{}", spec.name);
        }
    }

    fn listen() -> std::net::TcpListener {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap()
    }

    /// What starts a witness of no engines on a fresh `dir`.
    fn alone(dir: &Path, series: &Series) -> Params {
        use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};

        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir.join("store")).unwrap();
        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
        std::fs::write(dir.join("ca.crt"), ca.pem()).unwrap();
        std::fs::write(dir.join("ca.key"), ca.key().serialize_pem()).unwrap();
        #[expect(
            deprecated,
            reason = "deprecated for lacking post-quantum key exchange; ring builds with a C compiler alone"
        )]
        let provider = Arc::new(ring::default_provider());
        let at = ("w", witness::SLOT);
        let (every, watch) = (pki::Renew::default(), series.peer_tls.clone());
        let (acceptor, connector) = pki::tls(provider, dir, at, "127.0.0.1", every, watch).unwrap();
        Params {
            cluster: "w".into(),
            store: dir.join("store"),
            peers: Vec::new(),
            listener: listen(),
            contact: listen(),
            acceptor,
            connector,
            timing: START,
            draw: mfdk_replica::fresh,
        }
    }

    /// Starts the witness of `params` as the leader of itself alone.
    async fn leading(params: Params) -> Witness {
        let w = Witness::start(params).await.unwrap();
        let own = std::collections::BTreeMap::from([(w.id, Default::default())]);
        w.raft.initialize::<_>(own).await.unwrap();
        let leads = w.raft.wait(Some(std::time::Duration::from_secs(10)));
        leads.current_leader(w.id, "it leads").await.unwrap();
        w
    }

    // The two alerts on its log and its timing compare its log's bytes with their cap,
    // and read whether its measurements ask for a longer w than the one in
    // force. The third reads the time its container was throttled.
    #[test]
    fn the_witness_exports_its_log_its_cpu_and_whether_it_is_late() {
        use mfdk_replica::report::{Config, Echo, Report};

        let dir = std::env::temp_dir().join(format!("mfdk-witness-late-{}", std::process::id()));
        let registry = Registry::new();
        let mut series = Series::new(&registry, []);
        let params = alone(&dir, &series);
        std::fs::write(dir.join("cpu.stat"), "throttled_usec 2500000\n").unwrap();
        std::fs::write(dir.join("cpu.pressure"), "some avg10=12.50\n").unwrap();
        series.cgroup = dir.to_str().unwrap().into();
        let health = Health::default();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut sample = |w: &Witness| {
            series.sample(w, &health, "producing");
            let text = registry.render();
            ["bytes", "cap_bytes", "late"].map(|s| {
                let name = match s {
                    "late" => "mfdk_witness_late ".to_owned(),
                    s => format!("mfdk_witness_log_{s} "),
                };
                let line = text.lines().find_map(|l| l.strip_prefix(&name));
                line.expect(&name).parse::<f64>().unwrap()
            })
        };
        runtime.block_on(async {
            let w = leading(params).await;
            let held = w.store.bytes();
            assert!(held > 0);
            assert_eq!(sample(&w), [held as f64, LOG_CAP as f64, 0.0]);
            // The throttled time, in seconds, and the pressure of its cgroup.
            for line in [
                "mfdk_process_cpu_throttled_seconds_total 2.5\n",
                "mfdk_process_cpu_pressure_ratio 0.125\n",
            ] {
                assert!(registry.render().contains(line), "{line}");
            }
            // An engine that answers each report at once, over the 10,000
            // samples a measurement takes: with no send jitter the
            // measurement lies under w, with one of w above it. The rounds go
            // on until the sample falls while the engine is in contact.
            const ENGINE: u64 = 1;
            let mut seq = 0;
            let mut rounds = |n: u64, jitter: u64| {
                w.exchange.with(|c, now| {
                    let mut config = Config::default();
                    config.sets.push(Default::default()).unwrap();
                    config.sets[0].extend([w.id, ENGINE]);
                    c.set_config(config, &[]);
                    for _ in 0..n {
                        seq += 1;
                        let mut sent = None;
                        c.period(now, |_, r| sent = Some((r.process, r.seq)));
                        let (process, echoed) = sent.expect("a report to the engine");
                        let answer = Report {
                            from: ENGINE,
                            seq,
                            sent_at: now,
                            echo: Some(Echo {
                                process,
                                seq: echoed,
                                received_at: now,
                                silent_at: None,
                            }),
                            ..Report::default()
                        };
                        c.fold(&answer, now, now);
                        c.record_jitter(jitter, now);
                    }
                });
            };
            let measured = || w.exchange.with(|c, now| c.measured_w(now)).is_some();
            let within = std::time::Duration::from_secs(10);
            rounds(10_000, 0);
            let deadline = std::time::Instant::now() + within;
            loop {
                let before = measured();
                let late = sample(&w)[2];
                assert_eq!(late, 0.0, "a measurement under w");
                if before && measured() {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "never measured");
                rounds(1, 0);
            }
            rounds(10_000, START.w);
            let deadline = std::time::Instant::now() + within;
            while sample(&w)[2] != 1.0 {
                assert!(std::time::Instant::now() < deadline, "never late");
                rounds(1, START.w);
            }
            w.raft.shutdown().await.unwrap();
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Records the logger did not write count in the series of the reason.
    #[test]
    fn lost_log_records_reach_their_series() {
        let r = Registry::new();
        let _series = Series::new(&r, []);
        let logger = mfdk_obs::log::logger();
        logger.suppressed().fetch_add(1000, Ordering::Relaxed);
        let text = r.render();
        assert!(!text.contains("mfdk_log_records_suppressed_total 0\n"));
        assert!(text.contains("mfdk_log_records_dropped_total{thread_class=\"control\"} 0\n"));
        logger.dropped().fetch_add(1000, Ordering::Relaxed);
        let dropped = "mfdk_log_records_dropped_total{thread_class=\"control\"} 1000\n";
        assert!(r.render().contains(dropped));
    }

    // A voter judged out reads `clockOut: true` in /replicas, and false
    // once cleared.
    #[test]
    fn replicas_shows_a_voter_judged_out_by_its_clock() {
        use mfdk_replica::entry::{Body, Entry};

        let dir = std::env::temp_dir().join(format!("mfdk-witness-out-{}", std::process::id()));
        let registry = Arc::new(Registry::new());
        let mut series = Series::new(&registry, []);
        let params = alone(&dir, &series);
        let health = Arc::new(Health::default());
        let ops = mfdk_obs::ops::serve(listen(), health.clone().routes(registry.clone())).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let w = leading(params).await;
            for out in [true, false] {
                let body = Body::ClockVerdict { voter: w.id, out };
                let entry = Entry {
                    e_ns: 0,
                    floor_ns: 0,
                    body,
                };
                w.raft.client_write(entry.encode().unwrap()).await.unwrap();
                series.sample(&w, &health, "producing");
                let page = get(ops, "/replicas");
                let voter = json!([w.id.to_string(), out]);
                let read: Vec<_> = (page["voters"].as_array().unwrap().iter())
                    .map(|v| json!([v["id"], v["clockOut"]]))
                    .collect();
                assert_eq!(read, [voter], "{page:#}");
            }
            w.raft.shutdown().await.unwrap();
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn get(addr: std::net::SocketAddr, path: &str) -> Value {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        write!(s, "GET {path} HTTP/1.1\r\n\r\n").unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        serde_json::from_str(out.split_once("\r\n\r\n").unwrap().1).unwrap()
    }
}
