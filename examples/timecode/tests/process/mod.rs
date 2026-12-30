//! A function's binary run as pods run it, for the process tests of an
//! example: an instance in a directory of its own, a set of engines on one
//! host over loopback TLS, and the witness. The test file that includes
//! it names the binary, its crate directory, its output port and flow,
//! and the name its instances, set and cluster take.
#![allow(dead_code)]

#[path = "../../../../crates/mfdk-replica/tests/common/port.rs"]
mod port;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write as _};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering, fence};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use std::{fs, process, thread};

use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::{Essence, FlowDef, Format};
use mfdk_mxl::member_flow_id;
use mfdk_mxl::read::Reader;
use mfdk_replica::contact::Timing;
use mfdk_replica::depart::{DRAIN, MARGIN};
use mfdk_replica::store::{Store, store_bound};
use mfdk_replica::wire::Seat;
use mfdk_replica::witness::{self, Params, Witness};
use mfdk_replica::{node_id, pki};
use mfdk_time::{IndexMath, Mxl, Rate};
use mxl_sys::{LIBMXL_PATH, Libmxl};
use openraft::{EntryPayload, RaftLogReader};
pub use port::free;
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
};
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::{DIR, FLOW, NAME, PORT, bin};

/// The id of the MXL domain a test creates.
pub const DOMAIN: &str = "5f0e6a4e-0c4e-4c3e-9a3b-0d5c7a1b2c3d";

/// Creates the MXL domain at `dir` with a flow history of 280 ms: at
/// libmxl's default 200 ms, a 25p reader's start exits 78 `history_short`.
/// Its id is what the Connection API names.
fn domain(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let options = r#"{"urn:x-mxl:option:history_duration/v1.0":280000000}"#;
    fs::write(dir.join("options.json"), options).unwrap();
    let def = format!(r#"{{"id":"{DOMAIN}"}}"#);
    fs::write(dir.join("domain_def.json"), def).unwrap();
}

/// An instance as the chart hands it over, in a directory of its own.
pub struct Booking {
    pub dir: PathBuf,
    /// The binary it runs, the example's unless a test names another.
    pub bin: String,
    pub args: Vec<String>,
    pub env: Vec<(&'static str, String)>,
}

impl Booking {
    pub fn new(name: &str) -> Booking {
        let dir = PathBuf::from(format!("/dev/shm/mfdk-{NAME}-{}-{name}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("config")).unwrap();
        domain(&dir.join("mxl"));
        let descriptor = fs::read(Path::new(DIR).join("mfdk.descriptor.json")).unwrap();
        let mut instance = Booking {
            env: vec![
                (
                    "MFDK_DESCRIPTOR_DIGEST",
                    mfdk::__private::mfdk_describe::descriptor::sha256(&descriptor),
                ),
                ("MFDK_CHART_CONTRACT", env!("CARGO_PKG_VERSION").into()),
                ("MFDK_MODE", "1".into()),
                ("MFDK_LOCK", format!("{DIR}/mfdk.lock.json")),
                ("MFDK_CONFIG", dir.join("config").display().to_string()),
                ("MFDK_MXL_DOMAIN", dir.join("mxl").display().to_string()),
                // A singleton's journal, fresh for each instance.
                ("MFDK_STORE", dir.join("store").display().to_string()),
                // Engines of a set run side by side.
                ("MFDK_OPS_LISTEN", "127.0.0.1:0".into()),
                ("MFDK_NMOS_LISTEN", free()),
                ("MFDK_NMOS_SEED", "example-cluster".into()),
                ("MFDK_NMOS_INSTANCE", name.into()),
                ("MFDK_NMOS_CONTROL", format!("http://{name}.ns:8080/api/v1")),
                ("MFDK_NAMESPACE", "ns".into()),
                ("MFDK_POD_IP", "127.0.0.1".into()),
            ],
            dir,
            bin: bin().to_string(),
            args: Vec::new(),
        };
        instance.write(
            "parameters.json",
            r#"{"redundancy":{"enabled":false,"witness":false}}"#,
        );
        let io =
            format!(r#"[{{"direction":"Output","port":"{PORT}","type":"MxlFlow","id":"{FLOW}"}}]"#);
        instance.write("io.json", &io);
        instance
    }

    pub fn write(&mut self, name: &str, text: &str) {
        fs::write(self.dir.join("config").join(name), text).unwrap();
    }

    pub fn set(&mut self, name: &'static str, value: &str) {
        self.env.retain(|(n, _)| *n != name);
        self.env.push((name, value.into()));
    }

    pub fn command(&self) -> Command {
        let mut c = Command::new(&self.bin);
        c.args(&self.args).env_clear();
        c.envs(self.env.iter().map(|(n, v)| (n, v)));
        c
    }

    pub fn run(&self) -> Output {
        self.command().output().unwrap()
    }

    /// Runs the process as a singleton's pod in a cluster whose API
    /// server, on `runtime`, answers a read of its bootstrap marker with
    /// `bootstrap` where given, as [`api`] does.
    pub fn in_cluster(&mut self, runtime: &tokio::runtime::Runtime, bootstrap: Option<String>) {
        pki(&self.dir);
        let sa = self.dir.join("sa");
        fs::create_dir_all(&sa).unwrap();
        fs::copy(self.dir.join("ca.pem"), sa.join("ca.crt")).unwrap();
        fs::write(sa.join("token"), "token").unwrap();
        let port = api(&self.dir, runtime, String::new(), bootstrap);
        for (n, v) in [
            ("KUBERNETES_SERVICE_HOST", "127.0.0.1".to_owned()),
            ("KUBERNETES_SERVICE_PORT", port.to_string()),
            ("MFDK_SERVICE_ACCOUNT", sa.display().to_string()),
            ("MFDK_NAMESPACE", "ns".to_owned()),
            ("MFDK_STATEFULSET", NAME.to_owned()),
            ("MFDK_POD_NAME", format!("{NAME}-0")),
            ("MFDK_REVISION", format!("{NAME}-1")),
            ("MFDK_MARKER", "marker".to_owned()),
            ("MFDK_CONFIG_MAP", "config".to_owned()),
        ] {
            self.set(n, &v);
        }
    }
}

/// The UID [`api`] answers for the release's config ConfigMap `config`:
/// the instance's identity.
pub const INSTANCE: &str = "instance";

/// A bootstrap marker ConfigMap of the instance `uid`, carrying `timing`
/// and no default-floor input, as the API server answers a read of it.
pub fn bootstrap(timing: &Timing, uid: &str) -> String {
    serde_json::json!({"data": {
        "uid": uid,
        "timing": serde_json::to_string(timing).unwrap(),
        "defaultFloor": "[]",
    }})
    .to_string()
}

impl Drop for Booking {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The process ended with exit 78 and said why in its `exit.failed`
/// record.
pub fn refused(out: &Output, why: &str) {
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(78), "{stdout}");
    let exit = stdout
        .lines()
        .map(record)
        .find(|r| r["event"] == "exit.failed");
    let msg = exit.as_ref().and_then(|r| r["msg"].as_str());
    assert!(msg.is_some_and(|m| m.contains(why)), "{stdout}");
}

/// The body of a GET of `path` on the ops listener at `addr`.
pub fn ops_get(addr: &str, path: &str) -> String {
    ops_read(addr, path).unwrap()
}

/// [`ops_get`], or the error that stopped it.
pub fn ops_read(addr: &str, path: &str) -> std::io::Result<String> {
    ops_response(addr, path).map(|(_, body)| body)
}

/// The status and body of a GET, preserving probe errors.
pub fn ops_response(addr: &str, path: &str) -> std::io::Result<(u16, String)> {
    use std::io::{Read, Write};
    let timeout = Duration::from_secs(3);
    let addr = addr.parse().map_err(std::io::Error::other)?;
    let mut s = std::net::TcpStream::connect_timeout(&addr, timeout)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    s.write_all(format!("GET {path} HTTP/1.1\r\n\r\n").as_bytes())?;
    let mut out = String::new();
    s.read_to_string(&mut out)?;
    let invalid = || std::io::Error::other(format!("invalid response: {out:?}"));
    let (head, body) = out.split_once("\r\n\r\n").ok_or_else(invalid)?;
    let code = head
        .strip_prefix("HTTP/1.1 ")
        .and_then(|line| line.split_once(' '))
        .and_then(|(code, _)| code.parse().ok())
        .ok_or_else(invalid)?;
    Ok((code, body.to_owned()))
}

/// The status and body `addr` answers a request of `path` with the method
/// `method` and the JSON `body`; `None` where nothing answers.
pub fn request(method: &str, addr: &str, path: &str, body: &str) -> Option<(u16, String)> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(addr).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let length = body.len();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {length}\r\n\r\n{body}"
    );
    s.write_all(request.as_bytes()).ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    let (head, body) = out.split_once("\r\n\r\n")?;
    Some((head.get(9..12)?.parse().ok()?, body.to_owned()))
}

/// The value of the series `name`, labels included, on the ops listener
/// at `addr`.
pub fn series(addr: &str, name: &str) -> f64 {
    let page = ops_get(addr, "/metrics");
    let line = page
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '));
    line.unwrap_or_else(|| panic!("no {name} in:\n{page}"))
        .parse()
        .unwrap()
}

/// Sends `jam` to the command API at `api` with the token `held`, once to
/// apply at once and once for an instant long past, and requires both to
/// count on the ops listener at `addr`, the second as late.
pub fn commands_count(api: &str, addr: &str) {
    use std::io::{Read, Write};
    let past =
        r#", "activation": {"mode": "activate_scheduled_absolute", "requested_time": "1:0"}"#;
    for activation in ["", past] {
        let body = format!(r#"{{"args": {{"tc_frames": 1}}{activation}}}"#);
        let mut s = std::net::TcpStream::connect(api).unwrap();
        let head = format!(
            "Host: {api}\r\nAuthorization: Bearer held\r\nContent-Length: {}\r\nConnection: close",
            body.len()
        );
        write!(
            s,
            "POST /api/v1/commands/jam HTTP/1.1\r\n{head}\r\n\r\n{body}"
        )
        .unwrap();
        let mut answer = String::new();
        s.read_to_string(&mut answer).unwrap();
        // 200 where it applied before the answer, else 202.
        assert!(answer.starts_with("HTTP/1.1 20"), "{answer}");
    }
    let applied = "mfdk_command_total{command=\"jam\",outcome=\"applied\"}";
    let deadline = Instant::now() + Duration::from_secs(5);
    while series(addr, applied) < 2.0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(series(addr, applied), 2.0);
    // One the leader moved to a later apply point applies late too, as the
    // first can on a loaded host.
    let late = series(addr, "mfdk_command_late_seconds_count");
    let moved = series(addr, "mfdk_command_restamps_total");
    assert!((1.0..=1.0 + moved).contains(&late), "{late}, {moved} moved");
}

/// The status of a GET of `path` on the ops listener at `addr`, or
/// `None` once nothing answers there.
pub fn ops_code(addr: &str, path: &str) -> Option<u16> {
    ops_response(addr, path).ok().map(|(code, _)| code)
}

/// A log line: one JSON object with the fields every record carries.
fn record(line: &str) -> serde_json::Value {
    let r: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"));
    for field in ["ts", "level", "event", "msg"] {
        assert!(r[field].is_string(), "no {field}: {line}");
    }
    assert!(r["function"].is_string(), "no function: {line}");
    r
}

/// The engines whose last line says they ended past their catch-up budget,
/// by process id.
static PAST_BUDGET: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

/// The messages of the records `child` logs, each as `mfdk: <msg>`, read
/// on a thread of their own, which notes `child` in [`PAST_BUDGET`] and
/// prints that exit past the test's capture, so a passing run shows it too.
pub fn lines(child: &mut Child) -> Receiver<String> {
    let (pid, stdout) = (child.id(), child.stdout.take().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let (mut said, mut pod) = (String::new(), String::new());
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let r = record(&line);
            pod = r["pod"].as_str().unwrap_or_default().to_owned();
            let msg = format!("mfdk: {}", r["msg"].as_str().unwrap());
            said = said + &msg + "\n";
            let _ = tx.send(msg);
        }
        if past_budget(Some(75), &said, false, false) {
            PAST_BUDGET.lock().unwrap().insert(pid);
            shown(&format!("engine {pod} ({pid}) exited past its budget"));
        }
    });
    rx
}

/// Prints `line` past the test's capture, which drops a passing test's.
fn shown(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

thread_local! {
    /// Whether every engine that had ended as a failed attempt dropped its
    /// [`Engines`] ended past its catch-up budget; none where none had.
    static STALLED: Cell<Option<bool>> = const { Cell::new(None) };
}

/// Runs `attempt`, which makes a set of its own under the number it is
/// given. One that fails as a missing engine makes it fail ([`absence`]),
/// while every engine that ended did so past its catch-up budget, or that
/// returns what spoiled it, proves nothing: it runs again, three attempts at
/// most. Any other failure stands, beside a budget exit too: no exit makes
/// two engines write different grains.
pub fn unstalled(attempt: impl Fn(usize) -> Result<(), String>) {
    for k in 0..3 {
        STALLED.set(None);
        let why = match catch_unwind(AssertUnwindSafe(|| attempt(k))) {
            Ok(Ok(())) => return,
            Ok(Err(why)) => why,
            Err(failed) => {
                let text = failed.downcast_ref::<String>().map(String::as_str);
                let text = text.or(failed.downcast_ref::<&str>().copied());
                if STALLED.get() != Some(true) || !text.is_some_and(absence) {
                    resume_unwind(failed);
                }
                format!("an engine exited past its budget: {}", text.unwrap())
            }
        };
        shown(&format!("attempt {k} spoiled: {why}"));
    }
    panic!("three attempts in a row were spoiled");
}

/// Whether a test fails with the message `failed` where an engine is gone:
/// its member flow, its listener, its answer, its next line or its process
/// is missing, or a tick every engine wrote, or what the test polls for does
/// not come, or the roll gate finds that the voters left have no majority
/// without the engine to roll.
fn absence(failed: &str) -> bool {
    let line = failed.lines().next().unwrap_or_default();
    let error = line.strip_prefix("called `Result::unwrap()` on an `Err` value: ");
    let gone = [
        "NotFound",
        // Its flow, opened while the engine removes or writes it: libmxl's
        // unknown error, which other causes give too.
        r#"Mxl { call: "mxlCreateFlowReader", status: 1 }"#,
        "Os { code: 32, ",
        "Os { code: 104, ",
        "Os { code: 111, ",
        r#"Custom { kind: Other, error: "invalid response: \"\"" }"#,
        "Protocol(ResetWithoutClosingHandshake)",
        r#"Error("EOF while parsing a value", line: 1, column: 0)"#,
    ];
    // A connection closed before its answer is reported as that answer.
    failed.is_empty()
        || error.is_some_and(|e| {
            // A WebSocket wraps the error of its connection.
            let e = e
                .trim_start_matches("HandshakeError::Failure(")
                .trim_start_matches("Io(");
            gone.iter().any(|g| e.starts_with(g))
                || e.ends_with("exited past its catch-up budget\"")
                || e.starts_with("\"mfdk: exit 75: rejoin: tick ")
                    && e.contains("beyond the catch-up budget")
        })
        || line.starts_with("no \"mfdk: ") && line.contains("sending half is closed")
        || line.starts_with("no common tally tick from ")
        || line.contains(": not within ") && line.ends_with(" polls")
        || line == "no answer"
        || line.contains(r#""event":"replica.roll_refused""#)
            && line.contains(" leaves 1 of 3 voters up, no majority")
        || line.starts_with("assertion failed: ")
            && line.ends_with(".try_wait().unwrap().is_none()")
}

/// Waits up to 10 s for an engine that withdrew, by what it `said` and
/// then says on `lines`, to resume.
pub fn resumed(lines: &Receiver<String>, said: &str) {
    let mut said: Vec<String> = said.lines().map(String::from).collect();
    let withdrawn = |said: &[String]| {
        let state = said
            .iter()
            .rev()
            .find(|l| *l == "mfdk: withdrawn" || *l == "mfdk: resumed");
        state.is_some_and(|l| l == "mfdk: withdrawn")
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        said.extend(lines.try_iter());
        if !withdrawn(&said) {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        match lines.recv_timeout(left) {
            Ok(l) => said.push(l),
            Err(e) => panic!("withdrawn, {e}, in:\n{}", said.join("\n")),
        }
    }
}

/// Has the dynamic linker put the C `source` before libc in `instances`, as
/// a library `name`. Built in cargo's directory, as an instance's can be
/// mounted `noexec`.
pub fn preload(name: &str, source: &str, instances: &mut [Booking]) {
    let file = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.c"));
    let library = file.with_extension("so");
    fs::write(&file, source).unwrap();
    let mut cc = Command::new("cc");
    cc.args(["-D_GNU_SOURCE", "-shared", "-fPIC", "-o"]);
    assert!(cc.args([&library, &file]).status().unwrap().success());
    for b in instances {
        b.set("LD_PRELOAD", library.to_str().unwrap());
    }
}

/// Waits up to 10 s for `lines` to say `line`, and returns what they said.
pub fn wait_for(lines: &Receiver<String>, line: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut said = String::new();
    loop {
        match lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(l) => {
                said.push_str(&l);
                said.push('\n');
                if l == line {
                    return said;
                }
            }
            Err(e) => panic!("no {line:?}, {e}, in:\n{said}"),
        }
    }
}

pub fn wait(child: &mut Child, within: Duration) -> Option<i32> {
    let start = Instant::now();
    while start.elapsed() < within {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    panic!("still running after {within:?}");
}

/// A set of the function on one host: every engine a process of the
/// binary, each an instance of its own in one MXL domain, and the witness
/// in the test, over loopback TLS.
pub struct Set {
    pub dir: PathBuf,
    pub engines: Vec<Booking>,
    /// Each voter's node id, log address and contact address; the
    /// witness last.
    pub voters: Vec<(u64, String, String)>,
    /// What each voter's node id derives from, in the same order.
    pub seats: Vec<Seat>,
}

pub struct RunningWitness<'a> {
    pub raft: mfdk_replica::Raft,
    runtime: &'a tokio::runtime::Runtime,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for RunningWitness<'_> {
    fn drop(&mut self) {
        self.stop.take();
        if let Err(e) = self.runtime.block_on(&mut self.task)
            && !thread::panicking()
        {
            panic!("witness failed: {e}");
        }
    }
}

impl Set {
    pub fn new(name: &str, engines: u32, witness: bool) -> Set {
        let dir = PathBuf::from(format!("/dev/shm/mfdk-{NAME}-{}-{name}-set", process::id()));
        let _ = fs::remove_dir_all(&dir);
        domain(&dir.join("mxl"));
        pki(&dir);
        let slots = (0..engines).map(|k| k.to_string());
        let slots: Vec<String> = slots.chain(witness.then(|| witness::SLOT.into())).collect();
        let seats: Vec<Seat> = slots
            .iter()
            .zip(1..)
            .map(|(slot, incarnation)| {
                let store = Store::open(&dir.join(slot), store_bound(1 << 20)).unwrap();
                let incarnation = store
                    .identity(|| mfdk_replica::store::Identity {
                        incarnation,
                        seq: incarnation,
                    })
                    .unwrap()
                    .incarnation;
                Seat {
                    cluster: NAME.into(),
                    slot: slot.clone(),
                    incarnation,
                }
            })
            .collect();
        let voters: Vec<(u64, String, String)> = seats
            .iter()
            .map(|s| (node_id(NAME, &s.slot, s.incarnation), free(), free()))
            .collect();
        // Every voter, as the chart lists them: each engine skips its own.
        let list: Vec<String> = (slots.iter().zip(&voters))
            .map(|(slot, (_, log, contact))| format!("{slot}={log}/{contact}"))
            .collect();
        let peers = list.join(",");
        let file = |n: &str| dir.join(n).display().to_string();
        // One Node API port, each engine on a loopback address of its own,
        // so that the documents name the registrar alike on every engine.
        let nmos = free();
        let nmos = nmos.rsplit(':').next().unwrap();
        let engines = (0..engines as usize)
            .map(|k| {
                let mut b = Booking::new(&format!("{name}-{k}"));
                let (_, log, contact) = &voters[k];
                let redundancy =
                    format!(r#"{{"redundancy":{{"enabled":true,"witness":{witness}}}}}"#);
                b.write("parameters.json", &redundancy);
                b.set("MFDK_MODE", if witness { "2w" } else { "n" });
                b.set("MFDK_ENGINES", &engines.to_string());
                b.set("MFDK_STATEFULSET", NAME);
                b.set("MFDK_POD_NAME", &format!("{NAME}-{k}"));
                b.set("MFDK_MXL_DOMAIN", &file("mxl"));
                b.set("MFDK_CLUSTER_ID", NAME);
                b.set("MFDK_STORE", &file(&k.to_string()));
                // Every address, as the chart's pods listen on.
                b.set("MFDK_PEER_LISTEN", &log.replace("127.0.0.1", "0.0.0.0"));
                b.set("MFDK_CONTACT_LISTEN", contact);
                b.set("MFDK_PEERS", &peers);
                b.set("MFDK_PEER_CA", &file("peer-ca"));
                b.set("MFDK_PEER_HOST", "127.0.0.1");
                b.set("MFDK_NMOS_INSTANCE", name);
                b.set(
                    "MFDK_NMOS_CONTROL",
                    &format!("http://{name}.ns:8080/api/v1"),
                );
                b.set("MFDK_POD_IP", &format!("127.0.0.{}", k + 1));
                b.set("MFDK_NMOS_LISTEN", &format!("127.0.0.{}:{nmos}", k + 1));
                b
            })
            .collect();
        Set {
            dir,
            engines,
            voters,
            seats,
        }
    }

    /// The TLS of the voter of `slot`, as an engine builds it.
    pub fn tls(&self, slot: &str) -> (TlsAcceptor, TlsConnector) {
        #[expect(
            deprecated,
            reason = "deprecated for lacking post-quantum key exchange; ring builds with a C compiler alone"
        )]
        let provider = std::sync::Arc::new(ring::default_provider());
        let ca = self.dir.join("peer-ca");
        let every = pki::Renew::default();
        let at = (NAME, slot);
        pki::tls(provider, &ca, at, "127.0.0.1", every, Default::default()).unwrap()
    }

    /// Runs the witness rules alongside the engines. The log can arrive
    /// after startup, so a later turn must announce the group.
    pub fn witness<'a>(&self, runtime: &'a tokio::runtime::Runtime) -> RunningWitness<'a> {
        let (_, log, contact) = self.voters.last().unwrap();
        let (acceptor, connector) = self.tls(witness::SLOT);
        let peers = self.voters[..self.engines.len()]
            .iter()
            .enumerate()
            .map(|(k, (_, _, contact))| witness::Peer {
                slot: k.to_string(),
                contact: contact.clone(),
            })
            .collect();
        let params = Params {
            cluster: NAME.into(),
            store: self.dir.join(witness::SLOT),
            peers,
            listener: std::net::TcpListener::bind(log).unwrap(),
            contact: std::net::TcpListener::bind(contact).unwrap(),
            acceptor,
            connector,
            timing: WITNESS_START,
            draw: || unreachable!("the store records its incarnation"),
        };
        let mut witness = runtime.block_on(Witness::start(params)).unwrap();
        let raft = witness.raft.clone();
        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        let task = runtime.spawn(async move {
            loop {
                witness
                    .turn(mfdk_replica::exchange::tai_now())
                    .await
                    .unwrap();
                if tokio::time::timeout(witness::TURN, &mut stopped)
                    .await
                    .is_ok()
                {
                    break;
                }
            }
            witness.stop().await;
        });
        RunningWitness {
            raft,
            runtime,
            stop: Some(stop),
            task,
        }
    }

    pub fn api(&mut self, runtime: &tokio::runtime::Runtime, update: &str) {
        self.api_with_size(runtime, self.engines.len(), update);
    }

    /// Has every engine read the set's StatefulSet from an API server on
    /// `runtime`, which answers with `replicas` and with `update` as its
    /// update revision; each engine's pod runs revision `<name>-1`.
    pub fn api_with_size(
        &mut self,
        runtime: &tokio::runtime::Runtime,
        replicas: usize,
        update: &str,
    ) {
        let sa = self.dir.join("sa");
        fs::create_dir_all(&sa).unwrap();
        fs::copy(self.dir.join("ca.pem"), sa.join("ca.crt")).unwrap();
        fs::write(sa.join("token"), "token").unwrap();
        let answer = format!(
            r#"{{"spec":{{"replicas":{replicas}}},"status":{{"updateRevision":"{update}"}},"metadata":{{}}}}"#
        );
        let port = api(&self.dir, runtime, answer, None);
        for b in &mut self.engines {
            b.set("KUBERNETES_SERVICE_HOST", "127.0.0.1");
            b.set("KUBERNETES_SERVICE_PORT", &port.to_string());
            b.set("MFDK_SERVICE_ACCOUNT", &sa.display().to_string());
            b.set("MFDK_NAMESPACE", "ns");
            b.set("MFDK_REVISION", &format!("{NAME}-1"));
            b.set("MFDK_MARKER", "marker");
            b.set("MFDK_CONFIG_MAP", "config");
        }
    }

    /// Starts every engine.
    pub fn launch(&self) -> Engines {
        Engines(
            self.engines
                .iter()
                .map(|b| {
                    let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
                    let lines = lines(&mut child);
                    (child, lines)
                })
                .collect(),
        )
    }

    /// Starts every engine and waits until each writes its member flow.
    pub fn spawn(&self) -> Engines {
        let children = self.launch();
        self.written(|| {});
        children
    }

    /// Waits until every engine writes its member flow, with a `turn` at
    /// each look.
    fn written(&self, mut turn: impl FnMut()) {
        let deadline = Instant::now() + Duration::from_secs(10);
        for k in 0..self.engines.len() {
            let member = member_flow_id(FLOW, k as u32);
            let flow = self.dir.join("mxl").join(format!("{member}.mxl-flow"));
            while !flow.is_dir() {
                turn();
                assert!(Instant::now() < deadline, "engine {k} wrote no member flow");
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// Starts every engine and waits until each writes its member flow,
    /// turns ready and commits ticks alike with the others; with them, the
    /// lines each said since it last started. One that exits past its catch-up
    /// budget meanwhile starts again ([`Restarting`]), within [`START`].
    pub fn start(&self) -> (Engines, Vec<String>) {
        let mut run = Restarting::new(self);
        // Once the set formed, the leader names a baseline, and every
        // engine commits ticks, each the same grains. One started again
        // under the last of them is not ready yet.
        let started = Instant::now();
        let deadline = started + START;
        let ready = |said: &String| current(said).lines().any(|l| l == "mfdk: ready");
        while {
            run.commits(&[], 0, None, deadline);
            !run.said.iter().all(ready)
        } {}
        shown(&format!(
            "the set committed alike after {:?}, {} engines started again",
            started.elapsed(),
            run.exits.len()
        ));
        let said: Vec<String> = run.said.iter().map(|s| current(s).to_owned()).collect();
        let children = run.engines;
        // Each engine's /replicas names every engine of the set, itself
        // among them once, in one committed voter set, and its /status,
        // with its replica section, follows the schema.
        let schema =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/mfdk-status-v1.schema.json");
        let schema: serde_json::Value = serde_json::from_slice(&fs::read(schema).unwrap()).unwrap();
        let schema = jsonschema::draft202012::new(&schema).unwrap();
        for s in &said {
            let addr = s
                .lines()
                .find_map(|l| l.strip_prefix("mfdk: ops listener on "))
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            let page = loop {
                let page = ops_get(addr, "/replicas");
                if let Some(p) = serde_json::from_str::<serde_json::Value>(&page)
                    .ok()
                    .filter(|p| {
                        (p["voters"].as_array()).is_some_and(|v| v.len() >= self.engines.len())
                    })
                {
                    break p;
                }
                assert!(Instant::now() < deadline, "{page}");
                thread::sleep(Duration::from_millis(50));
            };
            let voters = page["voters"].as_array().unwrap();
            assert_eq!(
                voters.iter().filter(|v| v["self"] == true).count(),
                1,
                "{voters:?}"
            );
            assert!(voters.iter().all(|v| v["clockOut"] == false), "{voters:?}");
            let ids: Vec<&serde_json::Value> = voters.iter().map(|v| &v["id"]).collect();
            let configuration =
                serde_json::json!({"halves": [ids], "learners": [], "committed": true});
            assert_eq!(page["configuration"], configuration, "{page:#}");
            let status: serde_json::Value =
                serde_json::from_str(&ops_get(addr, "/status")).unwrap();
            let errors: Vec<String> = schema.iter_errors(&status).map(|e| e.to_string()).collect();
            assert!(errors.is_empty(), "{errors:#?}\n{status:#}");
            assert!(status["replica"].is_object(), "{status:#}");
            let halves = &status["replica"]["membership"]["halves"];
            assert_eq!(halves.as_array().map(Vec::len), Some(1), "{status:#}");
        }
        (children, said)
    }

    /// Runs every engine until each writes its member flow, the set forms,
    /// every engine commits ticks alike and each one that withdrew resumed,
    /// then ends each with a SIGTERM ([`Engines::end`]): with no API to
    /// read, each finds every other engine departing.
    pub fn run(&self) {
        let (mut children, said) = self.start();
        // An engine withholds the ticks it computes before the set takes
        // it in, and withdraws; one taken in before its lane's first tick,
        // as it waits for the log's starting timing, computes none before.
        // A naming resumes the one it names first; every other resumes
        // once a unit it hashed from what it committed equals the unit of
        // every peer that committed it.
        for ((_, lines), said) in children.0.iter().zip(&said) {
            resumed(lines, said);
        }
        let shown = self.series_follow(&said);
        children.end();
        // Each engine's store holds the log the leader replicated to it,
        // whose last configuration names every engine. An engine turns
        // ready on a committed tick, so once the leader added it, while
        // its promotion may still be in flight at the SIGTERM.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        for k in 0..self.engines.len() {
            let mut store =
                Store::open(&self.dir.join(k.to_string()), store_bound(1 << 20)).unwrap();
            assert!(!store.is_empty(), "engine {k} holds no log");
            let log = runtime.block_on(store.try_get_log_entries(0..)).unwrap();
            let named = log.iter().rev().find_map(|e| match &e.payload {
                EntryPayload::Membership(m) => Some(m.nodes().map(|(id, _)| *id).collect()),
                _ => None,
            });
            let engines = self.voters[..self.engines.len()].iter().map(|v| v.0);
            let engines: BTreeSet<u64> = engines.collect();
            assert!(
                named.is_some_and(|n: BTreeSet<u64>| n.is_superset(&engines)),
                "engine {k}"
            );
            // The metrics named an entry of this log as committed and one as
            // applied, at or past the first configuration with every engine,
            // and the term and the role of the leader that wrote it.
            let formed = log.iter().find_map(|e| match &e.payload {
                EntryPayload::Membership(m) => {
                    let ids: BTreeSet<u64> = m.voter_ids().collect();
                    ids.is_superset(&engines).then_some(e.log_id.index)
                }
                _ => None,
            });
            let formed = formed.expect("a configuration of every engine");
            let (leads, [term, commit, applied]) = shown[k];
            for index in [commit, applied] {
                assert!(index >= formed, "engine {k}: {index}, formed at {formed}");
                let entry = log.iter().find(|e| e.log_id.index == index);
                let entry = entry.unwrap_or_else(|| panic!("engine {k} holds no {index}"));
                let by = entry.log_id.leader_id;
                let own = by.node_id == self.voters[k].0;
                assert_eq!((by.term, own), (term, leads), "engine {k}: {index}");
            }
        }
    }

    /// Waits until each engine's metrics say what is known of it elsewhere,
    /// at the ops listeners `said` names: its verified clock as every other
    /// engine heard it from it, the guard its descriptor declares and the
    /// kernel's TAI offset. Returns whether each engine's role is leader,
    /// and its term, commit index and applied index.
    fn series_follow(&self, said: &[String]) -> Vec<(bool, [u64; 3])> {
        let ops: Vec<&str> = said
            .iter()
            .map(|s| {
                let mut at = s
                    .lines()
                    .filter_map(|l| l.strip_prefix("mfdk: ops listener on "));
                at.next().unwrap()
            })
            .collect();
        let descriptor = fs::read(Path::new(DIR).join("mfdk.descriptor.json")).unwrap();
        let descriptor = serde_json::from_slice(&descriptor).unwrap();
        let guard = mfdk::__private::mfdk_describe::timing::guard(&descriptor);
        // SAFETY: zeroes are a valid timex, whose modes 0 only reads.
        let tai = unsafe {
            let mut now: libc::timex = std::mem::zeroed();
            assert!(libc::adjtimex(&mut now) >= 0);
            now.tai
        };
        let heard = |by: &str, k: usize| {
            let page: serde_json::Value = serde_json::from_str(&ops_get(by, "/replicas")).unwrap();
            let id = self.voters[k].0.to_string();
            let mut voters = page["voters"].as_array().unwrap().iter();
            voters.find(|v| v["id"] == id).unwrap()["heard"].clone()
        };
        let follows = |k: usize| {
            let mut others = (0..ops.len()).filter(|&j| j != k);
            others.all(|j| heard(ops[j], k)["clockVerified"] == true)
                && series(ops[k], "mfdk_clock_verified") == 1.0
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        for (k, addr) in ops.iter().enumerate() {
            while !follows(k) {
                assert!(
                    Instant::now() < deadline,
                    "engine {k}: {}",
                    ops_get(addr, "/metrics")
                );
                thread::sleep(Duration::from_millis(50));
            }
            let of = |name| series(addr, name);
            assert_eq!(of("mfdk_clock_guard_seconds"), guard as f64 / 1e9);
            let offset = of("mfdk_clock_kernel_tai_offset_seconds");
            assert_eq!(offset, f64::from(tai));
        }
        let shown = |addr: &&str| {
            let of = |name: &str| series(addr, &format!("mfdk_replica_{name}"));
            let indexes = ["term", "commit_index", "applied_index"].map(|n| of(n) as u64);
            let role = |role: &str| of(&format!("role{{role=\"{role}\"}}")) == 1.0;
            assert_ne!(role("leader"), role("follower"), "{addr}");
            (role("leader"), indexes)
        };
        ops.iter().map(shown).collect()
    }

    /// Waits up to 10 s for ten ticks from `first` on each of the first
    /// `committing` engines committed to its member flow, and checks that a
    /// tick two engines committed is the same grain on both. A withheld tick
    /// is an INVALID grain, which reads as none.
    pub fn commit_alike_from(&self, committing: usize, first: u64) {
        // SAFETY: the path holds the domain runtime's libmxl.
        let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
        let domain = Domain::open(&libmxl, &self.dir.join("mxl")).unwrap();
        let rate = Rate::new(50, 1).unwrap();
        let readers: Vec<_> = (0..self.engines.len() as u32)
            .map(|k| {
                let member = member_flow_id(FLOW, k);
                domain.reader(&member, Format::Data, rate).unwrap()
            })
            .collect();
        let mut alike = BTreeSet::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while alike.len() < 10 {
            assert!(
                Instant::now() < deadline,
                "ticks slots 0 to {} committed: {alike:?}",
                committing - 1
            );
            let head = readers.iter().map(|r| r.head().unwrap()).min().unwrap();
            for k in first.max(head.saturating_sub(16))..=head {
                let grains: Vec<Option<Vec<u8>>> = readers.iter().map(|r| copied(r, k)).collect();
                let committed: Vec<&Vec<u8>> = grains.iter().flatten().collect();
                assert!(committed.windows(2).all(|w| w[0] == w[1]), "tick {k}");
                if grains[..committing].iter().all(Option::is_some) {
                    alike.insert(k);
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A set's engine processes, killed if a test ends before they do.
pub struct Engines(pub Vec<(Child, Receiver<String>)>);

impl Engines {
    /// Ends each engine with a SIGTERM: each exits 0, or past its catch-up
    /// budget where a stall of the host ended it first. One whose peers left
    /// first can take the stop for an eviction, which drains for 66 s.
    pub fn end(&mut self) {
        for (child, _) in &mut self.0 {
            // SAFETY: kill reads its two integer arguments.
            assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
        }
        for (child, said) in &mut self.0 {
            let code = wait(child, Duration::from_nanos(DRAIN + MARGIN));
            // The engine exited, so its stdout is at its end.
            let said = said.iter().collect::<Vec<_>>().join("\n");
            assert!(
                code == Some(0) || past_budget(code, &said, false, false),
                "an engine ended {code:?}; it said:\n{said}"
            );
        }
    }
}

/// Whether an engine that exited with `code` after saying `said` ended past
/// its catch-up budget or, where a test lets the restart rules act
/// (`rejoins`) or a diverged engine resync (`resyncs`), for them, to
/// start again and join: the exits [`Restarting`] starts again.
pub fn past_budget(code: Option<i32>, said: &str, rejoins: bool, resyncs: bool) -> bool {
    // The API's thread can log the command it answers after the exit.
    let last = said.lines().rfind(|l| *l != "mfdk: command");
    let last = last.unwrap_or_default();
    let budget = last.starts_with("mfdk: exit 75: rejoin: tick ")
        && last.contains("beyond the catch-up budget");
    let rejoin = |cause: &str| {
        code == Some(75) && last.starts_with(&format!("mfdk: exit 75: rejoin: {cause}"))
    };
    code == Some(75) && budget || rejoins && rejoin("rule ") || resyncs && rejoin("diverged: ")
}

// A set that loses no majority restarts nothing: an exit for the restart
// rules fails every test but one that lets them act.
#[test]
fn only_a_test_letting_the_rules_act_starts_a_rejoin_again() {
    let rejoin = "mfdk: exit 75: rejoin: rule 5: its vote's floor lapsed\n";
    assert!(!past_budget(Some(75), rejoin, false, true));
    assert!(past_budget(Some(75), rejoin, true, false));
    let resync = "mfdk: exit 75: rejoin: diverged: a donor commits\n";
    assert!(!past_budget(Some(75), resync, true, false));
    assert!(past_budget(Some(75), resync, false, true));
    let budget = "mfdk: exit 75: rejoin: tick 9 beyond the catch-up budget\n";
    assert!(past_budget(Some(75), budget, false, false));
    let answered = |then: &str| past_budget(Some(75), &format!("{budget}{then}\n"), false, false);
    assert!(answered("mfdk: command"));
    assert!(!answered("mfdk: ready"));
    // The line alone excuses no other end, a signal's included.
    for code in [None, Some(0), Some(1)] {
        assert!(!past_budget(code, budget, true, true), "{code:?}");
    }
}

/// A stand-in for an engine: it logs `msgs`, then runs the shell's `end`.
pub fn stand_in(msgs: &[&str], end: &str) -> (Child, Receiver<String>) {
    let record =
        |msg| serde_json::json!({"ts": "", "level": "", "event": "", "function": "", "msg": msg});
    let said: String = msgs.iter().map(|m| format!("{}\n", record(m))).collect();
    let mut sh = Command::new("sh");
    sh.args(["-c", &format!("printf %s \"$1\"; {end}"), "sh", &said]);
    let mut child = sh.stdout(Stdio::piped()).spawn().unwrap();
    let lines = lines(&mut child);
    (child, lines)
}

/// What a diverged engine says as it exits to resync.
pub const RESYNC: &str = "mfdk: exit 75: rejoin: diverged: ";

/// What an engine says as it exits past its catch-up budget.
pub const BUDGET: &str = "exit 75: rejoin: tick 9 is beyond the catch-up budget";

// A failure is tried again only where a missing engine explains it and
// every engine that ended did so past its catch-up budget. Different grains
// stand at the first attempt, beside such an exit too.
#[test]
fn only_a_budget_exit_spoils_an_attempt() {
    let attempts = |ends: &[(&[&str], &str)], failure: &str| {
        let made = Cell::new(0);
        let failed = catch_unwind(AssertUnwindSafe(|| {
            unstalled(|k| {
                made.set(k + 1);
                let _engines = Engines(ends.iter().map(|(m, end)| stand_in(m, end)).collect());
                panic!("{failure}")
            })
        }));
        assert!(failed.is_err());
        made.get()
    };
    let (budget, runs) = ((&[BUDGET][..], "exit 75"), (&[][..], "exec sleep 9"));
    let gone = "called `Result::unwrap()` on an `Err` value: NotFound";
    assert_eq!(attempts(&[budget, runs], gone), 3);
    assert_eq!(attempts(&[runs], gone), 1);
    assert_eq!(attempts(&[budget, (&[], "exit 78")], gone), 1);
    assert_eq!(attempts(&[budget, (&[], "kill -9 $$")], gone), 1);
    assert_eq!(attempts(&[budget, runs], "tick 9"), 1);
}

// What the tests fail with where an engine is gone, and what they fail with
// where one answers or writes something wrong.
#[test]
fn a_missing_engine_explains_no_wrong_content() {
    let unwrapped = |e: &str| format!("called `Result::unwrap()` on an `Err` value: {e}");
    let refused = std::io::Error::from_raw_os_error(libc::ECONNREFUSED);
    let empty = std::io::Error::other("invalid response: \"\"");
    for gone in [
        String::new(),
        unwrapped("NotFound"),
        unwrapped(r#"Mxl { call: "mxlCreateFlowReader", status: 1 }"#),
        unwrapped(&format!("{refused:?}")),
        unwrapped(&format!("{empty:?}")),
        unwrapped("\"engine 2 exited past its catch-up budget\""),
        unwrapped(&format!("\"mfdk: {BUDGET}, the newest due being 12\"")),
        "no \"mfdk: ready\", channel is empty and sending half is closed, in:\nmfdk: x".into(),
        "no common tally tick from 5, head 7".into(),
        unwrapped(&format!("Io({refused:?})")),
        unwrapped(&format!("HandshakeError::Failure(Io({refused:?}))")),
        unwrapped("Protocol(ResetWithoutClosingHandshake)"),
        unwrapped("Error(\"EOF while parsing a value\", line: 1, column: 0)"),
        "a sender that commits: not within 10 polls".into(),
        "no answer".into(),
        r#"assertion `left == right` failed: {"event":"replica.roll_refused","msg":"roll gate: taking 127.0.0.1:1 leaves 1 of 3 voters up, no majority"}"#.into(),
        "assertion failed: child.try_wait().unwrap().is_none()".into(),
    ] {
        assert!(absence(&gone), "{gone}");
    }
    for wrong in [
        "tick 9".to_owned(),
        "grain 9".into(),
        "assertion `left == right` failed\n  left: [[3, 1]]\n right: [[3, 0]]".into(),
        "engines exited [(0, Some(1))]; the last lines each engine said:".into(),
        "HTTP/1.1 500 no\r\n\r\nNotFound".into(),
        r#"assertion `left == right` failed: {"event":"replica.roll_refused","msg":"roll gate: other"}"#.into(),
        unwrapped("Error(\"expected value\", line: 1, column: 1)"),
        unwrapped(r#"Mxl { call: "mxlCreateFlowReader", status: 2 }"#),
        format!("engine 1 exited; it said:\nmfdk: {BUDGET}"),
    ] {
        assert!(!absence(&wrong), "{wrong}");
    }
}

#[test]
fn an_engine_starts_again_so_often_in_a_test_and_no_more() {
    assert!((0..RESTARTS).all(|_| may_restart(0)));
    assert!(!may_restart(0));
    assert!(may_restart(1));
}

/// Grain `k` of `r`, copied, or `None` when it does not read. A view
/// holds the slot's bytes, which the writer overwrites once it opens the
/// slot a ring on, so a copy that crossed that open holds bytes of the
/// later index; the read again after it then finds the later index, and
/// the copy is dropped, as the verifier drops such a hash.
pub fn copied(r: &Reader<'_, '_>, k: u64) -> Option<Vec<u8>> {
    let bytes = r.grain(k).ok()?.payload.to_vec();
    // Keeps the copy's reads before the read again.
    fence(Ordering::Acquire);
    r.grain(k).ok().map(|_| bytes)
}

// The writer runs ahead as fast as it opens slots while the oldest grain
// the ring holds is copied, so it often opens that grain's slot again
// under the copy: no copy `copied` keeps holds bytes of another index.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_grain_copied_while_its_slot_opens_again_reads_as_none() {
    let dir = PathBuf::from(format!("/dev/shm/mfdk-harness-{}-copied", process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let rate = Rate::new(50, 1).unwrap();
    let def = FlowDef {
        id: member_flow_id(FLOW, 0),
        label: "copied".into(),
        group_hint: "copied:out".into(),
        lateness: None,
        its_shift: Vec::new(),
        ordered_merge: false,
        rate,
        essence: Essence::Data { max_bytes: 4096 },
    };
    let mut w = domain.grain_writer(&def).unwrap();
    let r = domain.reader(&def.id, Format::Data, rate).unwrap();
    let stop = AtomicBool::new(false);
    let other = thread::scope(|s| {
        s.spawn(|| {
            for k in 0.. {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let mut g = w.open(k).unwrap();
                g.payload()[..8].copy_from_slice(&k.to_le_bytes());
                g.commit().unwrap();
            }
        });
        let mut other = None;
        let mut kept = 0;
        while kept < 10_000 && other.is_none() {
            // The ring's oldest grain that still reads: libmxl reads one
            // fewer than the ring holds.
            let Some(k) = r.head().ok().and_then(|h| h.checked_sub(r.ring() - 2)) else {
                continue;
            };
            if let Some(bytes) = copied(&r, k) {
                let at = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                other = (at != k).then_some((k, at));
                kept += 1;
            }
        }
        stop.store(true, Ordering::Relaxed);
        other
    });
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        other, None,
        "a copy of a grain held another grain's bytes: (grain, held)"
    );
}

/// Keep the full diagnostics, but only use lines after the last exit.
fn current(said: &str) -> &str {
    match said.rsplit_once("mfdk: exit ") {
        Some((_, exit)) => exit.split_once('\n').map_or("", |(_, rest)| rest),
        None => said,
    }
}

fn output_rate(def: &str) -> Rate {
    if let Some(rate) = mfdk_mxl::flow::sample_rate(def) {
        return rate;
    }
    let flow: serde_json::Value = serde_json::from_str(def).unwrap();
    let rate = &flow["grain_rate"];
    Rate::new(
        rate["numerator"].as_i64().unwrap(),
        rate["denominator"].as_i64().unwrap_or(1),
    )
    .unwrap()
}

#[test]
fn the_commit_window_uses_the_member_flows_rate() {
    for (field, n, d) in [
        ("grain_rate", 25, 1),
        ("grain_rate", 60000, 1001),
        ("sample_rate", 48000, 1),
    ] {
        let def = serde_json::json!({(field): {"numerator": n, "denominator": d}});
        assert_eq!(output_rate(&def.to_string()), Rate::new(n, d).unwrap());
    }
}

#[derive(Default)]
struct Window {
    from: Option<u64>,
    alike: BTreeSet<u64>,
}

impl Window {
    fn restarted(&mut self, before: usize, after: usize) {
        if before != after {
            self.from = None;
            self.alike.clear();
        }
    }
}

#[test]
fn a_budget_exit_discards_the_join_and_partial_commit_window() {
    let mut said = String::from("mfdk: joined\nmfdk: ops listener on old\nmfdk: resumed\n");
    let mut window = Window {
        from: Some(5),
        alike: (5..14).collect(),
    };
    assert!(current(&said).contains("mfdk: joined"));
    said.push_str("mfdk: exit 75: rejoin: tick 14 beyond the catch-up budget\n");
    assert!(past_budget(Some(75), &said, false, false));
    window.restarted(0, 1);
    said.push_str("mfdk: starting\n");
    assert_eq!(current(&said), "mfdk: starting\n");
    assert!(window.alike.is_empty() && window.from.is_none());
}

#[test]
fn readiness_waits_for_a_voter_and_production_across_probe_errors() {
    let said = "mfdk: ops listener on listener";
    let probe = |body: &str, state: &str| {
        recovered(said, |_, path| {
            let reply = match path {
                "/readyz" => "",
                "/replicas" => body,
                "/status" => state,
                _ => unreachable!(),
            };
            Ok((200, reply.to_owned()))
        })
    };
    let producing = r#"{"lifecycle":"producing"}"#;
    let member = r#"{"voters":[{"self":true}]}"#;
    assert!(!probe(r#"{"voters":[]}"#, producing).unwrap());
    assert!(probe("malformed", producing).is_err());
    assert!(!probe(member, r#"{"lifecycle":"restart_wait"}"#).unwrap());
    assert!(probe(member, producing).unwrap());
}

fn recovered(
    said: &str,
    get: impl Fn(&str, &str) -> std::io::Result<(u16, String)>,
) -> std::io::Result<bool> {
    let Some(addr) = said
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("mfdk: ops listener on "))
    else {
        return Ok(false);
    };
    let withdrawn = said
        .lines()
        .rev()
        .find(|l| matches!(*l, "mfdk: withdrawn" | "mfdk: resumed"))
        == Some("mfdk: withdrawn");
    if withdrawn || get(addr, "/readyz")?.0 != 200 {
        return Ok(false);
    }
    let page = |path| -> std::io::Result<serde_json::Value> {
        let (code, body) = get(addr, path)?;
        if code != 200 {
            return Err(std::io::Error::other(format!("{path}: {code}")));
        }
        Ok(serde_json::from_str(&body)?)
    };
    let voters = page("/replicas")?;
    let member = voters["voters"]
        .as_array()
        .is_some_and(|v| v.iter().any(|r| r["self"] == true));
    Ok(member && page("/status")?["lifecycle"] == "producing")
}

/// How long [`Set::start`] waits for a set, the exits meanwhile included. A
/// start took under 1 s without an exit, and 6.5 s with ten at a load of 41.
const START: Duration = Duration::from_secs(10);

/// How long any other wait for a set to commit alike lasts: a stuck test's
/// deadline.
const STUCK: Duration = Duration::from_secs(180);

/// The most times [`Restarting`] starts one engine again in a test. In 178
/// runs of the test that kills each engine in turn, at a load up to 22, no
/// engine exited more than 6 times.
const RESTARTS: usize = 10;

thread_local! {
    /// How often this test, which has a thread of its own, started each
    /// engine again, by ordinal, over all its sets.
    static RESTARTED: RefCell<BTreeMap<usize, usize>> = const { RefCell::new(BTreeMap::new()) };
}

/// Counts that engine `k` starts again; whether [`RESTARTS`] allows it.
fn may_restart(k: usize) -> bool {
    RESTARTED.with_borrow_mut(|n| {
        let n = n.entry(k).or_default();
        *n += 1;
        *n <= RESTARTS
    })
}

/// A set's engines run as a StatefulSet runs its pods: one that exits past
/// its catch-up budget, or for the restart rules or a resync where the test
/// lets them act ([`Restarting::rejoins`], [`Restarting::resyncs`]), is
/// started again with its ordinal,
/// arguments and store, up to [`RESTARTS`] times in a test. A stall
/// of the host can end a hard-rt engine that way; the StatefulSet answers
/// it with a restart. Any other exit fails the test.
pub struct Restarting<'s> {
    set: &'s Set,
    pub engines: Engines,
    /// Each exit seen: the engine's ordinal and its code.
    pub exits: Vec<(usize, Option<i32>)>,
    /// What each engine logged, over all its starts.
    pub said: Vec<String>,
    /// Whether an exit for the restart rules is started again.
    rejoins: bool,
    /// Whether a diverged engine's exit to resync is started again.
    resyncs: bool,
}

impl<'s> Restarting<'s> {
    /// Starts every engine of `set` and waits until each writes its member
    /// flow. One that exits past its catch-up budget meanwhile starts again:
    /// before the set formed, the others may not join without it.
    pub fn new(set: &'s Set) -> Restarting<'s> {
        let mut run = Self::from_engines(set, set.launch());
        set.written(|| {
            // Any other exit is for the test's first turn, by its own rules.
            let past = |(c, _): &mut (Child, _)| {
                c.try_wait().unwrap().is_some() && PAST_BUDGET.lock().unwrap().contains(&c.id())
            };
            if run.engines.0.iter_mut().any(past) {
                run.tend();
            }
        });
        run
    }

    /// Supervise engines already started by the test.
    pub fn from_engines(set: &'s Set, engines: Engines) -> Restarting<'s> {
        Restarting {
            set,
            engines,
            exits: Vec::new(),
            said: vec![String::new(); set.engines.len()],
            rejoins: false,
            resyncs: false,
        }
    }

    /// Starts an engine that exits for the restart rules again too, for a
    /// set that loses its majority.
    pub fn rejoins(mut self) -> Restarting<'s> {
        self.rejoins = true;
        self
    }

    /// Starts a diverged engine that exits to resync again too, for a set
    /// in which an engine diverges.
    pub fn resyncs(mut self) -> Restarting<'s> {
        self.resyncs = true;
        self
    }

    /// How often engine `k` left to resync, as far as it was tended.
    pub fn resynced(&self, k: usize) -> usize {
        self.said[k].matches(RESYNC).count()
    }

    /// Takes what each engine said, and starts again each that exited.
    pub fn tend(&mut self) {
        self.tend_engines(None, false);
    }

    /// [`Restarting::tend`], leaving engine `left` be: one the test ended.
    pub fn tend_but(&mut self, left: usize) {
        self.tend_engines(Some(left), false);
    }

    fn tend_engines(&mut self, left: Option<usize>, empty_zero: bool) {
        for (k, (child, said)) in self.engines.0.iter_mut().enumerate() {
            if Some(k) == left {
                continue;
            }
            let status = child.try_wait().unwrap();
            // An exited engine's stdout is at its end, so this returns.
            let ended = |l: &Receiver<String>| status.is_some().then(|| l.iter().collect());
            let lines_now: Vec<String> = ended(said).unwrap_or_else(|| said.try_iter().collect());
            for l in lines_now {
                self.said[k].push_str(&l);
                self.said[k].push('\n');
            }
            let Some(status) = status else {
                continue;
            };
            self.exits.push((k, status.code()));
            assert!(
                past_budget(status.code(), &self.said[k], self.rejoins, self.resyncs)
                    || (empty_zero
                        && k == 0
                        && status.code() == Some(75)
                        && self.said[k]
                            .lines()
                            .last()
                            .is_some_and(|l| l
                                .starts_with("mfdk: exit 75: rejoin: slot 0 heard a group epoch"))),
                "engine {k} exited {status}; it said:\n{}",
                self.said[k]
            );
            // The others' view explains a set that does not form.
            let last = |said: &str| {
                let lines: Vec<&str> = said.lines().collect();
                lines[lines.len().saturating_sub(80)..].join("\n")
            };
            assert!(
                may_restart(k),
                "engines exited {:?}; the last lines each engine said:\n{}",
                self.exits,
                (self.said.iter().enumerate())
                    .map(|(j, said)| format!("== engine {j}\n{}", last(said)))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            let mut again = self.set.engines[k]
                .command()
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            *said = lines(&mut again);
            *child = again;
        }
    }

    /// Ends each engine with a SIGTERM: each exits 0, or exited past its
    /// catch-up budget before the SIGTERM reached it. One whose peers left
    /// first can take the stop for an eviction, which drains for 66 s.
    pub fn end(self) {
        self.end_within(Duration::from_nanos(DRAIN + MARGIN));
    }

    /// [`Restarting::end`], waiting up to `within` for each exit.
    pub fn end_within(mut self, within: Duration) {
        for (child, _) in &mut self.engines.0 {
            // SAFETY: kill reads its two integer arguments.
            assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
        }
        for k in 0..self.engines.0.len() {
            self.ended(k, within);
        }
    }

    /// Waits up to `within` for engine `k`, sent a SIGTERM, to exit: 0, or
    /// past its catch-up budget.
    pub fn ended(&mut self, k: usize, within: Duration) {
        let (child, said) = &mut self.engines.0[k];
        let code = wait(child, within);
        if code != Some(0) {
            // The engine exited, so its stdout is at its end.
            said.iter().for_each(|l| self.said[k] += &(l + "\n"));
            assert!(
                past_budget(code, &self.said[k], self.rejoins, self.resyncs),
                "engine {k} ended {code:?}; it said:\n{}",
                self.said[k]
            );
        }
    }

    /// Tends the engines until each engine in `joiners` said it joined and
    /// then every engine committed ten ticks alike, failing on a tick two
    /// engines committed differently, or after 180 s, a stuck test's
    /// deadline, or on an exit [`Restarting::tend`] does not restart.
    pub fn join_and_commit_alike(&mut self, joiners: &[usize], from: u64) {
        self.commits(joiners, from, None, Instant::now() + STUCK);
    }

    /// Kill one engine, optionally discard its store and require fresh
    /// matching commits after the replacement is a ready, producing voter.
    pub fn restart_slot(&mut self, k: usize, empty: bool, replay: bool) {
        let child = &mut self.engines.0[k].0;
        child.kill().unwrap();
        child.wait().unwrap();
        if empty {
            fs::remove_dir_all(self.set.dir.join(k.to_string())).unwrap();
        }
        self.start_slot(k);
        self.commits(
            if replay {
                std::slice::from_ref(&k)
            } else {
                &[]
            },
            0,
            Some((k, empty)),
            Instant::now() + STUCK,
        );
        if empty && k == 0 {
            let waits = "mfdk: slot 0 started on an empty store after the set started: \
                         waiting for restart empty or to be added, \
                         every tick withheld meanwhile\n";
            assert!(self.said[k].contains(waits), "{}", self.said[k]);
        }
    }

    fn start_slot(&mut self, k: usize) {
        let (child, out) = &mut self.engines.0[k];
        *child = self.set.engines[k]
            .command()
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        *out = lines(child);
        self.said[k].clear();
    }

    /// Ends engine `k` with a SIGTERM, starts it again on its store and
    /// requires that it is ready and every engine commits alike 20 s after.
    /// It leaves by its committed `Departure`, well before the gate's bound
    /// of 120 s: the engine that departed before it holds the gate no more.
    /// The others are tended meanwhile, as the gate waits for all of them.
    pub fn depart_slot(&mut self, k: usize) {
        let child = &self.engines.0[k].0;
        // SAFETY: kill reads its two integer arguments.
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
        let deadline = Instant::now() + Duration::from_secs(60);
        let (code, said) = loop {
            let (child, out) = &mut self.engines.0[k];
            if let Some(status) = child.try_wait().unwrap() {
                break (status.code(), out.iter().collect::<Vec<_>>());
            }
            assert!(
                Instant::now() < deadline,
                "engine {k} did not leave, exits {:?}; it said:\n{:#?}",
                self.exits,
                out.try_iter().collect::<Vec<_>>()
            );
            self.tend_but(k);
            thread::sleep(Duration::from_millis(10));
        };
        if past_budget(code, &said.join("\n"), false, false) {
            // A stall of the host ended it before it departed: it starts
            // again, and departs once it commits.
            self.exits.push((k, code));
            assert!(may_restart(k), "exits {:?}", self.exits);
            self.start_slot(k);
            self.commits(&[], 0, Some((k, false)), Instant::now() + STUCK);
            return self.depart_slot(k);
        }
        assert_eq!(code, Some(0), "{said:#?}");
        // Its exit names the step it left unfinished, if any. The log's
        // rate limit can drop the lines of the steps before.
        assert!(!said.iter().any(|l| l.contains("unfinished")), "{said:#?}");
        self.start_slot(k);
        let started = Instant::now();
        self.commits(&[], 0, Some((k, false)), Instant::now() + STUCK);
        let took = started.elapsed();
        assert!(
            took < Duration::from_secs(20),
            "engine {k} took {took:?}, exits {:?}; it said:\n{}",
            self.exits,
            self.said[k]
        );
    }

    fn commits(
        &mut self,
        joiners: &[usize],
        from: u64,
        recovery: Option<(usize, bool)>,
        deadline: Instant,
    ) {
        // SAFETY: the path holds the domain runtime's libmxl.
        let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
        let domain = Domain::open(&libmxl, &self.set.dir.join("mxl")).unwrap();
        let mxl = Mxl::new(&libmxl);
        let n = self.set.engines.len() as u32;
        let mut window = Window::default();
        let mut rate = None;
        let mut probe_error = None;
        loop {
            if Instant::now() >= deadline {
                // Each engine's state as the set stalled, read off its
                // newest ops listener.
                let pages: Vec<String> = (self.said.iter())
                    .map(|s| {
                        let mut at = s
                            .lines()
                            .filter_map(|l| l.strip_prefix("mfdk: ops listener on "));
                        let Some(addr) = at.next_back() else {
                            return "no ops listener".to_owned();
                        };
                        let page = |p| ops_read(addr, p).unwrap_or_else(|e| e.to_string());
                        format!(
                            "/status: {}\n/metrics: {}",
                            page("/status"),
                            page("/metrics")
                        )
                    })
                    .collect();
                panic!(
                    "ticks all committed: {:?}, exits {:?}, said: {:#?}, last probe error: {probe_error:?}, pages: {pages:#?}",
                    window.alike, self.exits, self.said
                );
            }
            thread::sleep(Duration::from_millis(20));
            let before = self.exits.len();
            self.tend_engines(None, recovery == Some((0, true)));
            window.restarted(before, self.exits.len());

            if !joiners
                .iter()
                .all(|&k| current(&self.said[k]).contains("mfdk: joined"))
            {
                continue;
            }
            if rate.is_none() {
                rate = domain
                    .flow_def(&member_flow_id(FLOW, 0))
                    .ok()
                    .map(|def| output_rate(&def));
            }
            let Some(rate) = rate else {
                continue;
            };
            if window.from.is_none() || window.alike.len() >= 10 {
                if let Some((k, empty)) = recovery {
                    match recovered(current(&self.said[k]), ops_response) {
                        Ok(true) => {}
                        Ok(false) => continue,
                        Err(e) => {
                            probe_error = Some(e);
                            continue;
                        }
                    }
                    if empty && k == 0 {
                        assert!(
                            self.said[k]
                                .contains("slot 0 started on an empty store after the set started"),
                            "{}",
                            self.said[k]
                        );
                    }
                }
                if window.alike.len() >= 10 {
                    return;
                }
                window.from = Some(from.max(mxl.first_index_from(rate, mxl.now())));
            }
            let first = window.from.unwrap();
            // An engine started again writes its member flow anew, so the
            // readers are opened on each round.
            let readers: Vec<_> = (0..n)
                .map(|k| {
                    domain
                        .reader(&member_flow_id(FLOW, k), Format::Data, rate)
                        .ok()
                })
                .collect();
            let heads = readers
                .iter()
                .map(|r| r.as_ref().and_then(|r| r.head().ok()));
            if let Some(head) = heads
                .collect::<Option<Vec<u64>>>()
                .and_then(|h| h.into_iter().min())
            {
                for k in first.max(head.saturating_sub(16))..=head {
                    let grains: Vec<Option<Vec<u8>>> =
                        readers.iter().map(|r| copied(r.as_ref()?, k)).collect();
                    let committed: Vec<&Vec<u8>> = grains.iter().flatten().collect();
                    assert!(committed.windows(2).all(|w| w[0] == w[1]), "tick {k}");
                    if grains.iter().all(Option::is_some) {
                        window.alike.insert(k);
                    }
                }
            }
        }
    }
}

/// Restart each slot in turn. Only commits made after recovery count.
pub fn kill_each(set: &Set, empty: bool, replay: bool) {
    let mut run = Restarting::new(set);
    run.join_and_commit_alike(if replay { &[1, 2] } else { &[] }, 0);
    for k in 0..set.engines.len() {
        run.restart_slot(k, empty, replay);
    }
    run.end();
}

/// Has each slot in turn depart and start again on its store. The engines
/// are killed at the end: departing at once, all but one would wait at the
/// gate for the first to come back.
pub fn depart_each(set: &Set) {
    let mut run = Restarting::new(set);
    run.join_and_commit_alike(&[], 0);
    for k in 0..set.engines.len() {
        run.depart_slot(k);
    }
}

impl Drop for Engines {
    fn drop(&mut self) {
        if thread::panicking() {
            // An engine past its budget drops its flow and its connections
            // before it says so and exits: by about 0.1 s, and by more than
            // 1 s on a loaded host.
            let failed = Instant::now();
            thread::sleep(Duration::from_secs(1));
            while failed.elapsed() < Duration::from_secs(5)
                && !(self.0.iter_mut()).any(|(c, _)| matches!(c.try_wait(), Ok(Some(_))))
            {
                thread::sleep(Duration::from_millis(20));
            }
            for (child, said) in &mut self.0 {
                if let Ok(Some(status)) = child.try_wait() {
                    // At its end the engine is noted, if it is to be.
                    let last = said.iter().collect::<Vec<_>>().join("\n");
                    let noted = PAST_BUDGET.lock().unwrap().contains(&child.id());
                    let stalled = status.code() == Some(75) && noted;
                    if !stalled {
                        eprintln!("an engine ended, {status}; it said last:\n{last}");
                    }
                    STALLED.set(Some(STALLED.get().unwrap_or(true) && stalled));
                }
            }
        }
        for (child, _) in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Set {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The witness binary's start timing: w 20 ms, g 10 ms, D 10 ms, cap 50 ms.
const WITNESS_START: Timing = Timing {
    w: 20_000_000,
    g: 10_000_000,
    d: 10_000_000,
    m: 0,
    cap: 50_000_000,
};

/// An API server on loopback, under the set's CA in `dir`, run on
/// `runtime`: it answers a GET of the set's StatefulSet in namespace `ns`
/// with `answer`, a GET of the release's config ConfigMap `config` with
/// the UID [`INSTANCE`], a GET of the bootstrap marker ConfigMap `marker`
/// with `bootstrap` or the posted marker, the first POST of a ConfigMap there, the
/// bootstrap marker, with 201 and every later one with 409, and every
/// other request with 404. Returns its port.
pub fn api(
    dir: &Path,
    runtime: &tokio::runtime::Runtime,
    answer: String,
    bootstrap: Option<String>,
) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::rustls::ServerConfig;
    use tokio_rustls::rustls::pki_types::pem::PemObject;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

    #[expect(
        deprecated,
        reason = "deprecated for lacking post-quantum key exchange; ring builds with a C compiler alone"
    )]
    let provider = std::sync::Arc::new(ring::default_provider());
    let chain = CertificateDer::pem_file_iter(dir.join("cert.pem"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = PrivateKeyDer::from_pem_file(dir.join("key.pem")).unwrap();
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
    let acceptor = TlsAcceptor::from(std::sync::Arc::new(config));
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let claimed = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
    runtime.spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (acceptor, answer) = (acceptor.clone(), answer.clone());
            let (claimed, bootstrap) = (claimed.clone(), bootstrap.clone());
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut request = Vec::new();
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let mut buf = [0; 1024];
                    match tls.read(&mut buf).await {
                        Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                        _ => return,
                    }
                }
                let path =
                    format!("GET /apis/apps/v1/namespaces/ns/statefulsets/{NAME} HTTP/1.1\r\n");
                let marker = b"POST /api/v1/namespaces/ns/configmaps HTTP/1.1\r\n";
                let read = b"GET /api/v1/namespaces/ns/configmaps/marker HTTP/1.1\r\n";
                let config = b"GET /api/v1/namespaces/ns/configmaps/config HTTP/1.1\r\n";
                let ok = |body: &str| {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                };
                let reply = if request.starts_with(path.as_bytes()) {
                    ok(&answer)
                } else if request.starts_with(config) {
                    ok(&format!(r#"{{"metadata":{{"uid":"{INSTANCE}"}}}}"#))
                } else if let Some(b) = bootstrap
                    .or_else(|| claimed.get().cloned())
                    .filter(|_| request.starts_with(read))
                {
                    ok(&b)
                } else if !request.starts_with(marker) {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into()
                } else {
                    let start = request.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                    let len: usize = std::str::from_utf8(&request[..start])
                        .unwrap()
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length: ")?
                                .parse()
                                .ok()
                        })
                        .unwrap();
                    let have = request.len();
                    request.resize(start + len, 0);
                    tls.read_exact(&mut request[have..]).await.unwrap();
                    if claimed
                        .set(String::from_utf8(request[start..].to_vec()).unwrap())
                        .is_err()
                    {
                        "HTTP/1.1 409 Conflict\r\nContent-Length: 2\r\n\r\n{}".into()
                    } else {
                        "HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\n{}".into()
                    }
                };
                let _ = tls.write_all(reply.as_bytes()).await;
                let _ = tls.shutdown().await;
            });
        }
    });
    port
}

/// An instance CA as the chart keeps it, `peer-ca/ca.crt` and
/// `peer-ca/ca.key` in `dir`, and a leaf of it for the API server, as PEM
/// files `ca.pem`, `cert.pem` and `key.pem`.
pub fn pki(dir: &Path) {
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
    let key = KeyPair::generate().unwrap();
    let mut leaf = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    leaf.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    let leaf = leaf.signed_by(&key, &ca).unwrap();
    fs::write(dir.join("ca.pem"), ca.pem()).unwrap();
    fs::write(dir.join("cert.pem"), leaf.pem()).unwrap();
    fs::write(dir.join("key.pem"), key.serialize_pem()).unwrap();
    let kept = dir.join("peer-ca");
    fs::create_dir_all(&kept).unwrap();
    fs::write(kept.join("ca.crt"), ca.pem()).unwrap();
    fs::write(kept.join("ca.key"), ca.key().serialize_pem()).unwrap();
}
