//! The witness binary as its pod runs it.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};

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

/// An address nothing listens on.
fn unused() -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().to_string()
}

// A witness whose engines are not up starts, stays alive and unready,
// exports the series of its profile, and serves a /status of the schema
// and a /replicas that says it is still measuring w.
#[test]
fn a_witness_without_its_engines_answers_alive_and_unready() {
    let dir = std::env::temp_dir().join(format!("mfdk-witness-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("store")).unwrap();
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
    std::fs::write(dir.join("ca.crt"), ca.pem()).unwrap();
    std::fs::write(dir.join("ca.key"), ca.key().serialize_pem()).unwrap();
    let file = |name: &str| dir.join(name).display().to_string();
    let mut child = Command::new(env!("CARGO_BIN_EXE_mfdk-witness"))
        .env_clear()
        .env("MFDK_CLUSTER_ID", "w")
        .env("MFDK_STORE", file("store"))
        .env("MFDK_PEER_LISTEN", "127.0.0.1:0")
        .env("MFDK_CONTACT_LISTEN", "127.0.0.1:0")
        .env(
            "MFDK_PEERS",
            format!("1={}/{},2={}/{}", unused(), unused(), unused(), unused()),
        )
        .env("MFDK_PEER_CA", file(""))
        .env("MFDK_PEER_HOST", "127.0.0.1")
        .env("MFDK_OPS_LISTEN", "127.0.0.1:0")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let addr = loop {
        let line = lines.next().expect("the witness exited").unwrap();
        let record: Value = serde_json::from_str(&line).unwrap();
        if record["event"] == "ops.listening" {
            break record["address"].as_str().unwrap().to_owned();
        }
    };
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
    child.kill().unwrap();
    child.wait().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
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
    let none = unused();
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
