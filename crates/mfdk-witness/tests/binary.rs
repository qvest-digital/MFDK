//! The witness binary as its pod runs it.

#[path = "../../mfdk-replica/tests/common/port.rs"]
mod port;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use mfdk_replica::contact::{Contact, Timing};
use mfdk_replica::exchange::Exchange;
use mfdk_replica::net::{Endpoint, Network};
use mfdk_replica::pki::{self, Renew, Watch};
use mfdk_replica::report::Role;
use mfdk_replica::state::StateMachine;
use mfdk_replica::store::Store;
use mfdk_replica::wire::{Hello, Seat, WIRE};
use mfdk_replica::witness::{BOUND, Timings};
use mfdk_replica::{Raft, node_id};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use serde_json::Value;

/// The status and body of a GET of `path` on the ops listener at `addr`.
fn get(addr: &str, path: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.write_all(format!("GET {path} HTTP/1.1\r\n\r\n").as_bytes())
        .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let (head, body) = out.split_once("\r\n\r\n").unwrap();
    (head[9..12].parse().unwrap(), body.to_owned())
}

/// A witness and its directory, both gone when the test ends or fails.
struct Running(Child, PathBuf);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

/// An engine in slot 1 of instance `w` that reports to the witness at
/// `witness`, its peer TLS from the CA in `ca`.
async fn engine(ca: &Path, contact: TcpListener, witness: String) -> Exchange {
    #[expect(
        deprecated,
        reason = "deprecated for lacking post-quantum key exchange; the witness uses ring too"
    )]
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let (renew, watch) = (Renew::default(), Watch::default());
    let (acceptor, connector) =
        pki::tls(provider, ca, ("w", "1"), "127.0.0.1", renew, watch).unwrap();
    let id = node_id("w", "1", 1);
    let hello = Hello {
        slot: "1".into(),
        incarnation_seq: 0,
        node: id,
        wire: WIRE,
        digests: vec![],
        seat: Some(Seat {
            cluster: "w".into(),
            slot: "1".into(),
            incarnation: 1,
        }),
    };
    let (endpoint, _) = Endpoint::new(hello, true);
    let store = Store::open(&ca.join("engine"), BOUND).unwrap();
    let state = StateMachine::new(store.clone(), Timings::default()).unwrap();
    let network = Network::new(connector.clone(), endpoint.clone());
    let config = Arc::new(mfdk_replica::config());
    let raft = Raft::new(id, config, network, store.clone(), state)
        .await
        .unwrap();
    let timing = Timing {
        w: 8_000_000,
        g: 6_000_000,
        d: 10_000_000,
        m: 0,
        cap: 80_000_000,
    };
    let peers = vec![("w".to_owned(), witness)];
    let me = Contact::new(id, Role::Engine, timing);
    let exchange =
        Exchange::start(me, raft, peers, contact, acceptor, connector, endpoint).unwrap();
    exchange.follow(&store);
    exchange
}

// A witness whose engines are not up starts, stays alive and unready,
// exports the series of its profile, the age of a report once an engine
// sends one included, and serves a /status of the schema
// and a /replicas that says it is still measuring w.
#[test]
fn a_witness_without_its_engines_answers_alive_and_unready() {
    let dir = std::env::temp_dir().join(format!("mfdk-witness-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("store")).unwrap();
    std::fs::create_dir_all(dir.join("engine")).unwrap();
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
    std::fs::write(dir.join("ca.crt"), ca.pem()).unwrap();
    std::fs::write(dir.join("ca.key"), ca.key().serialize_pem()).unwrap();
    let file = |name: &str| dir.join(name).display().to_string();
    let contact = TcpListener::bind("127.0.0.1:0").unwrap();
    let (one, witness) = (contact.local_addr().unwrap(), port::free());
    let mut command = Command::new(env!("CARGO_BIN_EXE_mfdk-witness"));
    command
        .env_clear()
        .env("MFDK_CLUSTER_ID", "w")
        .env("MFDK_STORE", file("store"))
        .env("MFDK_PEER_LISTEN", "127.0.0.1:0")
        .env("MFDK_CONTACT_LISTEN", &witness)
        .env(
            "MFDK_PEERS",
            format!(
                "1={}/{one},2={}/{}",
                port::free(),
                port::free(),
                port::free()
            ),
        )
        .env("MFDK_PEER_CA", file(""))
        .env("MFDK_PEER_HOST", "127.0.0.1")
        .env("MFDK_OPS_LISTEN", "127.0.0.1:0")
        .stdout(Stdio::piped());
    let mut running = Running(command.spawn().unwrap(), dir.clone());
    let addr = started(&mut running.0);
    // Started once its store and log are open, which the first turn follows.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while get(&addr, "/startupz").0 != 200 || get(&addr, "/status").0 != 200 {
        assert!(
            std::time::Instant::now() < deadline,
            "the witness never started"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(get(&addr, "/livez").0, 200);
    assert_eq!(get(&addr, "/readyz").0, 503);
    let (_, metrics) = get(&addr, "/metrics");
    for line in [
        "mfdk_lifecycle_state{state=\"starting\"} 1",
        "mfdk_instance_info{profile=\"witness\",replica=\"w\"} 1",
    ] {
        assert!(metrics.contains(line), "{line}\n{metrics}");
    }
    for spec in &mfdk_obs::metrics::schema().series {
        let given = spec.profiles.iter().any(|p| p == "witness");
        let exported = metrics.contains(&format!("# TYPE {} ", spec.name));
        assert_eq!(exported, given, "{}", spec.name);
    }
    let schema = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/mfdk-status-v1.schema.json"
    );
    let schema: Value = serde_json::from_slice(&std::fs::read(schema).unwrap()).unwrap();
    let schema = jsonschema::draft202012::new(&schema).unwrap();
    let status: Value = serde_json::from_str(&get(&addr, "/status").1).unwrap();
    let errors: Vec<String> = schema.iter_errors(&status).map(|e| e.to_string()).collect();
    assert!(errors.is_empty(), "{errors:#?}\n{status:#}");
    assert_eq!(status["ready"], false);
    assert_eq!(status["witness"]["measuring"], true);
    let replicas: Value = serde_json::from_str(&get(&addr, "/replicas").1).unwrap();
    assert_eq!(replicas["measuring"], true, "{replicas}");
    assert_eq!(replicas["ready"], false, "{replicas}");
    // Each turn samples the peers: slot 1 has an age once it reports, slot
    // 2, which nobody runs, has none.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let engine = runtime.block_on(engine(&dir, contact, witness.clone()));
    let age = |slot: &str| -> f64 {
        let metrics = get(&addr, "/metrics").1;
        let series = format!("mfdk_peer_contact_age_seconds{{peer=\"{slot}\"}} ");
        let line = metrics.lines().find_map(|l| l.strip_prefix(&series));
        line.expect(&series).parse().unwrap()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !(0.0..1.0).contains(&age("1")) {
        assert!(
            std::time::Instant::now() < deadline,
            "slot 1's reports are {} s old",
            age("1")
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(age("2").is_nan());

    // A second process on the store of the running one is refused; one after
    // it was killed is not. The engine has heard the first by then.
    let hears = |up: bool| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while engine.latest().contains_key("w") != up {
            assert!(
                std::time::Instant::now() < deadline,
                "the witness is not heard as up: {up}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    hears(true);
    let out = command
        .env("MFDK_CONTACT_LISTEN", "127.0.0.1:0")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(78), "{said}");
    assert!(said.contains("another process runs on the store"), "{said}");
    running.0.kill().unwrap();
    running.0.wait().unwrap();
    command.env("MFDK_CONTACT_LISTEN", &witness);
    // The engine drops the killed one's last report, so the next is the new one's.
    hears(false);
    running.0 = command.spawn().unwrap();
    started(&mut running.0);
    hears(true);
    drop(engine);
}

/// The ops address `witness` logs as it starts.
fn started(witness: &mut Child) -> String {
    let mut lines = BufReader::new(witness.stdout.take().unwrap()).lines();
    loop {
        let line = lines.next().expect("the witness exited").unwrap();
        let record: Value = serde_json::from_str(&line).unwrap();
        if record["event"] == "ops.listening" {
            let addr = record["address"].as_str().unwrap().to_owned();
            // Read on, so the pipe neither fills nor breaks.
            std::thread::spawn(move || lines.for_each(drop));
            return addr;
        }
    }
}

// The witness never runs unseated: an empty cluster id refuses its
// start with exit 78, as an unset one does.
#[test]
fn a_witness_without_a_cluster_id_is_refused() {
    let out = Command::new(env!("CARGO_BIN_EXE_mfdk-witness"))
        .env_clear()
        .env("MFDK_CLUSTER_ID", "")
        .stdout(Stdio::piped())
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(78), "{log}");
    assert!(log.contains("MFDK_CLUSTER_ID is not set"), "{log}");
}

// The chart's gate Job runs the live witness's image. An unknown
// --name=value token is skipped, a voter that gives no answer is absent,
// and a Job that reaches no voter passes; a token of another form is
// refused with 78.
#[test]
fn the_witness_binary_runs_the_roll_gate() {
    let gate = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_mfdk-witness"))
            .arg("--mfdk-gate")
            .args(args)
            .stdout(Stdio::piped())
            .output()
            .unwrap()
    };
    let none = port::free();
    let out = gate(&[
        "--rolling=witness",
        &format!("--engines={none},{none}"),
        &format!("--witness={none}"),
        "--voters=3",
        "--later=x",
    ]);
    let log = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{log}");
    assert!(log.contains("replica.roll_passed"), "{log}");
    let out = gate(&["witness"]);
    let log = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(78), "{log}");
    assert!(log.contains("replica.roll_refused"), "{log}");
}
