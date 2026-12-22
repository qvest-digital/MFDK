//! The generator in NMOS IS-04: a singleton's registration, and a set's
//! documents and Node while engines leave it, and its sender switched off
//! through the Connection API. Each case runs against a
//! registry in the test and against the registry at
//! `MFDK_TEST_NMOS_REGISTRY`, `host:port`. The registry in the test
//! expires a Node after [`EXPIRY`] and records the longest interval
//! between its heartbeats, which every case holds under [`GAP`]. The other
//! keeps its own expiry, 12 s by default, and is checked for presence.

mod process;

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::net::TcpStream;
use std::process::{Child, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::Format;
use mfdk_mxl::member_flow_id;
use mfdk_time::{IndexMath, Mxl, Rate};
use mxl_sys::{LIBMXL_PATH, Libmxl};
use serde_json::{Value, json};

fn bin() -> String {
    std::env::var("MFDK_TIMECODE_BIN")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_mfdk-example-timecode").to_owned())
}
const DIR: &str = env!("CARGO_MANIFEST_DIR");
const FLOW: &str = "3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b";
const PORT: &str = "timecode";
const NAME: &str = "tc";

use process::{Booking, Engines, Set, lines, ops_code, ops_get, ops_read, wait, wait_for};

/// The status and body of a GET of `path` at `addr`, `None` when
/// nothing answers.
fn get(addr: &str, path: &str) -> Option<(u16, String)> {
    request("GET", addr, path, "")
}

/// [`get`] with the method `method` and the JSON `body`.
fn request(method: &str, addr: &str, path: &str, body: &str) -> Option<(u16, String)> {
    let mut s = TcpStream::connect(addr).ok()?;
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

/// The registry in the test's registration expiry: the garbage
/// collection interval IS-04 gives a registry by default.
const EXPIRY: Duration = Duration::from_secs(12);

/// The longest interval a case allows between a Node's heartbeats: under
/// the 12 s expiry a registry has by default, with a margin.
const GAP: Duration = Duration::from_secs(10);

/// What the registry in the test saw.
#[derive(Default)]
struct Seen {
    /// Per Node, its last POST or heartbeat and the longest interval
    /// between two of them.
    beats: BTreeMap<String, (Instant, Duration)>,
    /// Requests to the Registration API.
    requests: usize,
    /// DELETEs among them.
    deletes: usize,
}

/// The registry a case runs against.
struct Reg {
    addr: String,
    /// What it saw, for the registry in the test only.
    seen: Option<Arc<Mutex<Seen>>>,
    /// The engines started again after a stall.
    restarts: Cell<u32>,
}

impl Reg {
    fn requests(&self) -> Option<usize> {
        Some(self.seen.as_ref()?.lock().unwrap().requests)
    }

    /// The Node was deleted, by a DELETE the registry in the test saw.
    fn deleted(&self) {
        let Some(seen) = &self.seen else { return };
        assert!(seen.lock().unwrap().deletes > 0, "no DELETE");
    }

    /// No resource was deleted.
    fn none_deleted(&self) {
        let Some(seen) = &self.seen else { return };
        assert_eq!(seen.lock().unwrap().deletes, 0, "a DELETE");
    }

    /// The Node `id` went no longer than [`GAP`] without a heartbeat,
    /// up to now.
    fn steady(&self, id: &str) {
        let Some(seen) = &self.seen else { return };
        let (last, longest) = seen.lock().unwrap().beats[id];
        let longest = longest.max(last.elapsed());
        assert!(
            longest < GAP,
            "the Node went {longest:?} without a heartbeat"
        );
    }
}

/// Starts a registry in the test. It takes the Registration API's POSTs,
/// heartbeats and DELETEs and answers a GET of a resource on the Query
/// API; a Node without a heartbeat for [`EXPIRY`] is gone.
fn fake() -> Reg {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let held: Arc<Mutex<BTreeMap<String, (Value, Instant)>>> = Arc::default();
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let saw = Arc::clone(&seen);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let held = Arc::clone(&held);
            let seen = Arc::clone(&saw);
            thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head, body) = loop {
                    let Ok(n) = s.read(&mut chunk) else { return };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().to_owned())
                        })
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    if body.len() >= length {
                        break (head.to_owned(), body.to_owned());
                    }
                };
                let mut words = head.split(' ');
                let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                let id = path.rsplit('/').next().unwrap_or("").to_owned();
                let mut held = held.lock().unwrap();
                let mut seen = seen.lock().unwrap();
                if path.starts_with("/x-nmos/registration/") {
                    seen.requests += 1;
                    seen.deletes += usize::from(method == "DELETE");
                }
                // A Node's POST starts its record; only a heartbeat ends an
                // interval.
                let mut beat = |id: &str, heartbeat: bool| {
                    let now = Instant::now();
                    let (last, longest) = seen
                        .beats
                        .entry(id.to_owned())
                        .or_insert((now, Duration::ZERO));
                    if heartbeat {
                        *longest = (*longest).max(now - *last);
                        *last = now;
                    }
                };
                held.retain(|_, (doc, beat)| doc["type"] != "node" || beat.elapsed() < EXPIRY);
                let (code, answer) = match (method, path.strip_prefix("/x-nmos/")) {
                    ("POST", Some("registration/v1.3/resource")) => {
                        let posted: Value = serde_json::from_str(&body).unwrap();
                        let id = posted["data"]["id"].as_str().unwrap().to_owned();
                        let code = if held.contains_key(&id) { 200 } else { 201 };
                        if posted["type"] == "node" {
                            beat(&id, false);
                        }
                        held.insert(id, (posted.clone(), Instant::now()));
                        (code, posted["data"].to_string())
                    }
                    ("POST", Some(p)) if p.starts_with("registration/v1.3/health/nodes/") => {
                        match held.get_mut(&id) {
                            Some((_, at)) => {
                                *at = Instant::now();
                                beat(&id, true);
                                (200, "{}".to_owned())
                            }
                            None => (404, "{}".to_owned()),
                        }
                    }
                    ("DELETE", Some(p)) if p.starts_with("registration/v1.3/resource/") => {
                        match held.remove(&id) {
                            Some(_) => (204, String::new()),
                            None => (404, "{}".to_owned()),
                        }
                    }
                    ("GET", Some(p)) if p.starts_with("query/v1.3/") => match held.get(&id) {
                        Some((doc, _)) => (200, doc["data"].to_string()),
                        None => (404, "{}".to_owned()),
                    },
                    _ => (404, "{}".to_owned()),
                };
                drop((held, seen));
                let reply = format!(
                    "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                let _ = s.write_all(reply.as_bytes());
            });
        }
    });
    Reg {
        addr,
        seen: Some(seen),
        restarts: Cell::new(0),
    }
}

fn registry() -> Reg {
    Reg {
        addr: std::env::var("MFDK_TEST_NMOS_REGISTRY")
            .expect("MFDK_TEST_NMOS_REGISTRY names the registry"),
        seen: None,
        restarts: Cell::new(0),
    }
}

/// The registry's document of the Node `id`, `None` while it holds none.
fn registered(reg: &Reg, id: &str) -> Option<Value> {
    let (code, body) = get(&reg.addr, &format!("/x-nmos/query/v1.3/nodes/{id}"))?;
    (code == 200).then(|| serde_json::from_str(&body).unwrap())
}

/// Whether the registry answers that it holds no Node `id`; no answer is
/// not taken for one.
fn gone(reg: &Reg, id: &str) -> bool {
    matches!(
        get(&reg.addr, &format!("/x-nmos/query/v1.3/nodes/{id}")),
        Some((404, _))
    )
}

/// The Node API's documents at `addr`, `None` unless each answers 200.
fn documents(addr: &str) -> Option<Vec<Value>> {
    let paths = [
        "self",
        "devices/",
        "sources/",
        "flows/",
        "senders/",
        "receivers/",
    ];
    let get = |p: &str| match get(addr, &format!("/x-nmos/node/v1.3/{p}"))? {
        (200, body) => serde_json::from_str(&body).ok(),
        _ => None,
    };
    paths.iter().map(|p| get(p)).collect()
}

/// The Node id the Node API at `addr` answers, once it answers one: a
/// set's engine serves nothing until its log names a registrar.
fn self_id(addr: &str) -> String {
    let mut id = None;
    within(30, "a Node id", || {
        id = node_id(get(addr, "/x-nmos/node/v1.3/self"));
        id.is_some()
    });
    id.unwrap()
}

fn node_id(reply: Option<(u16, String)>) -> Option<String> {
    let (200, body) = reply? else { return None };
    let node: Value = serde_json::from_str(&body).ok()?;
    node["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

#[test]
fn only_a_named_node_ends_the_wait() {
    let id = r#"{"id":"instance"}"#;
    assert_eq!(node_id(Some((404, id.into()))), None);
    assert_eq!(node_id(Some((200, "{".into()))), None);
    assert_eq!(node_id(Some((200, r#"{"id":""}"#.into()))), None);
    assert_eq!(node_id(Some((200, id.into()))).as_deref(), Some("instance"));
}

/// Polls `ok` a second apart, at most `polls` times, until it holds.
fn within(polls: u32, what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..polls {
        if ok() {
            return;
        }
        thread::sleep(Duration::from_secs(1));
    }
    panic!("{what}: not within {polls} polls");
}

fn sigterm(child: &Child) {
    // SAFETY: kill reads its two integer arguments.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
}

fn env<'b>(b: &'b Booking, name: &str) -> &'b str {
    &b.env.iter().find(|(n, _)| *n == name).unwrap().1
}

/// The ordinal of the engine the registered Node names.
fn registrar(reg: &Reg, id: &str) -> Option<usize> {
    let node = registered(reg, id)?;
    let host = node["api"]["endpoints"][0]["host"].as_str()?;
    let last: usize = host.strip_prefix("127.0.0.")?.parse().ok()?;
    Some(last - 1)
}

// The registry holds the Node past its expiry, so the singleton
// heartbeats, and holds the documents its Node API serves.
fn a_singleton_registers_and_heartbeats(reg: &Reg, name: &str) {
    let mut b = Booking::new(name);
    b.set("MFDK_NMOS_REGISTRY", &format!("http://{}", reg.addr));
    let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
    let lines = lines(&mut child);
    wait_for(&lines, "mfdk: ready");
    let api = env(&b, "MFDK_NMOS_LISTEN");
    let id = self_id(api);
    let (_, senders) = get(api, "/x-nmos/node/v1.3/senders/").unwrap();
    let senders: Value = serde_json::from_str(&senders).unwrap();
    let sender = senders[0]["id"].as_str().unwrap();
    let path = format!("/x-nmos/query/v1.3/senders/{sender}");
    // The Node is posted before its children: wait for the Sender itself.
    within(30, "the Sender registered", || {
        get(&reg.addr, &path).is_some_and(|(code, _)| code == 200)
    });
    let (_, devices) = get(api, "/x-nmos/node/v1.3/devices/").unwrap();
    let devices: Value = serde_json::from_str(&devices).unwrap();
    let ncp = &devices[0]["controls"][0];
    assert_eq!(ncp["type"], "urn:x-nmos:control:ncp/v1.0");
    assert_eq!(ncp["href"], format!("ws://{api}/x-nmos/ncp/v1.0"));
    let control = &devices[0]["controls"][1];
    assert_eq!(control["type"], "urn:x-mfdk:control/v1");
    assert_eq!(control["href"], env(&b, "MFDK_NMOS_CONTROL"));
    assert_eq!(senders[0]["transport"], "urn:x-nmos:transport:mxl");
    let (code, held) = get(&reg.addr, &path).unwrap();
    assert_eq!(code, 200);
    let held: Value = serde_json::from_str(&held).unwrap();
    assert_eq!(held["flow_id"], senders[0]["flow_id"]);
    for poll in 0..40 {
        assert!(
            registered(reg, &id).is_some(),
            "the Node gone at poll {poll}"
        );
        thread::sleep(Duration::from_secs(1));
    }
    reg.steady(&id);
    sigterm(&child);
    assert_eq!(wait(&mut child, Duration::from_secs(25)), Some(0));
    // A singleton's stop deletes nothing: the registry's expiry does.
    let polls = EXPIRY.as_secs() as u32 + 10;
    within(polls, "the Node expired", || gone(reg, &id));
    reg.none_deleted();
}

/// Each engine but `skip` that exited is started again; then the Node is
/// registered.
fn present(reg: &Reg, id: &str, set: &Set, engines: &mut Engines, skip: Option<usize>, poll: u32) {
    for k in 0..engines.0.len() {
        if Some(k) == skip {
            continue;
        }
        let Some(status) = engines.0[k].0.try_wait().unwrap() else {
            continue;
        };
        let said: Vec<String> = engines.0[k].1.iter().collect();
        restart(reg, set, engines, k, status, &said);
    }
    assert!(
        registered(reg, id).is_some(),
        "the Node gone at poll {poll}"
    );
}

/// Starts engine `k` again, as a StatefulSet does, after it exited past
/// its catch-up budget, as a stalled host makes it. That happens once
/// per case at most; any other exit fails the case.
fn restart(
    reg: &Reg,
    set: &Set,
    engines: &mut Engines,
    k: usize,
    status: ExitStatus,
    said: &[String],
) {
    let last = said.last().map_or("", String::as_str);
    let stalled = status.code() == Some(1) && last.contains("beyond the catch-up budget");
    assert!(stalled, "engine {k} exited {status}: {said:#?}");
    reg.restarts.set(reg.restarts.get() + 1);
    assert_eq!(reg.restarts.get(), 1, "engine {k} stalled again: {last}");
    eprintln!("engine {k} started again: {last}");
    let mut again = set.engines[k]
        .command()
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let said = lines(&mut again);
    engines.0[k] = (again, said);
}

// Every engine serves the same documents, naming the registrar. The Node
// stays registered, and nothing is deleted, while the registrar rolls
// and, in another set, while it is killed: a successor continues the
// registration past the registry's expiry. Neither case waits for the
// engine that left to return. A stop of the whole set deletes the Node.
fn a_set_keeps_its_node_through_a_roll_and_a_kill_and_deletes_it_on_a_stop(reg: &Reg, name: &str) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let set = |name: String, replicas: usize, update: &str| {
        let mut set = Set::new(&name, 3, false);
        for b in &mut set.engines {
            b.set("MFDK_NMOS_REGISTRY", &format!("http://{}", reg.addr));
        }
        set.api_with_size(&runtime, replicas, update);
        set
    };
    let mut ids = Vec::new();
    for roll in [true, false] {
        // The pods run revision tc-1 of tc-2: a SIGTERM is a roll.
        let set = set(format!("{name}-{roll}"), 3, "tc-2");
        let (mut engines, _) = set.start();
        let apis: Vec<String> = set
            .engines
            .iter()
            .map(|b| env(b, "MFDK_NMOS_LISTEN").to_owned())
            .collect();
        within(30, "the same documents on every engine", || {
            let first = documents(&apis[0]);
            first.is_some() && apis[1..].iter().all(|a| documents(a) == first)
        });
        let id = self_id(&apis[0]);
        within(30, "the Node registered", || registered(reg, &id).is_some());
        let first = registrar(reg, &id).unwrap();
        let (child, _) = &mut engines.0[first];
        if roll {
            sigterm(child);
        } else {
            child.kill().unwrap();
        }
        let mut moved = None;
        for poll in 0..300 {
            present(reg, &id, &set, &mut engines, Some(first), poll);
            moved = moved.or(registrar(reg, &id).filter(|&k| k != first));
            if moved.is_some() && engines.0[first].0.try_wait().unwrap().is_some() {
                break;
            }
            thread::sleep(Duration::from_secs(1));
        }
        assert!(moved.is_some(), "the registrar stayed engine {first}");
        if roll {
            let left = engines.0[first].0.wait().unwrap();
            assert_eq!(left.code(), Some(0), "engine {first} departed {left}");
        }
        // Past the registry's expiry, the successor keeps it registered.
        for poll in 0..15 {
            present(reg, &id, &set, &mut engines, Some(first), poll);
            thread::sleep(Duration::from_secs(1));
        }
        reg.steady(&id);
        reg.none_deleted();
        ids.push(id);
    }

    // A stop of the whole set: the API reads zero replicas.
    let stopped = set(format!("{name}-stop"), 0, "tc-1");
    let (mut engines, _) = stopped.start();
    let id = self_id(env(&stopped.engines[0], "MFDK_NMOS_LISTEN"));
    within(30, "the Node registered", || registered(reg, &id).is_some());
    for (child, _) in &engines.0 {
        sigterm(child);
    }
    for (child, _) in &mut engines.0 {
        assert_eq!(wait(child, Duration::from_secs(300)), Some(0));
    }
    within(10, "the Node deleted", || gone(reg, &id));
    reg.deleted();
    // Nothing registers it again.
    for poll in 0..(EXPIRY.as_secs() as u32) {
        assert!(gone(reg, &id), "the Node back at poll {poll}");
        thread::sleep(Duration::from_secs(1));
    }
    // Each instance has ids of its own.
    assert!(ids[0] != ids[1] && !ids.contains(&id));
}

// While the witness leads, no engine registers. It hands leadership to a
// caught-up engine by silence, and that engine continues the registration
// within the registry's expiry.
fn a_two_plus_witness_set_keeps_its_node_while_the_witness_leads(reg: &Reg, name: &str) {
    use openraft::ServerState;

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut set = Set::new(name, 2, true);
    for b in &mut set.engines {
        b.set("MFDK_NMOS_REGISTRY", &format!("http://{}", reg.addr));
    }
    let witness = set.witness(&runtime);
    let (mut engines, _) = set.start();
    let id = self_id(env(&set.engines[0], "MFDK_NMOS_LISTEN"));
    within(30, "the Node registered", || registered(reg, &id).is_some());
    let leads = || witness.raft.metrics().borrow().state == ServerState::Leader;
    // An election the witness calls fails while an engine holds an entry
    // it lacks; it calls one again until it leads.
    let mut led = false;
    for _ in 0..10 {
        runtime.block_on(witness.raft.trigger().elect()).unwrap();
        for _ in 0..100 {
            led |= leads();
            thread::sleep(Duration::from_millis(10));
        }
        if led {
            break;
        }
    }
    assert!(led, "the witness never led");
    // A step the engine began while it led may end.
    thread::sleep(Duration::from_secs(1));
    let quiet = reg.requests();
    let mut back = false;
    for poll in 0..30 {
        // Counted before leadership is read, so while the witness led.
        let requests = reg.requests();
        if leads() {
            assert_eq!(requests, quiet, "a registration while the witness leads");
        } else if registrar(reg, &id).is_some() {
            back = true;
            break;
        }
        present(reg, &id, &set, &mut engines, None, poll);
        thread::sleep(Duration::from_secs(1));
    }
    assert!(back, "the witness kept leading");
    // The engine keeps it registered past the registry's expiry.
    for poll in 0..40 {
        present(reg, &id, &set, &mut engines, None, poll);
        thread::sleep(Duration::from_secs(1));
    }
    reg.steady(&id);
}

/// The first tick that starts at or after the `activation_time` of the
/// connection document `doc`, at 50 grains a second.
fn activated(doc: &Value, mxl: &Mxl<'_>) -> u64 {
    let at = doc["activation"]["activation_time"].as_str().unwrap();
    let (s, ns) = at.split_once(':').unwrap();
    let at = s.parse::<u64>().unwrap() * 1_000_000_000 + ns.parse::<u64>().unwrap();
    mxl.first_index_from(Rate::new(50, 1).unwrap(), at)
}

// A sender switched off through one engine at a time ahead is switched off
// on every engine at the same tick: each survivor writes up to it and
// nothing from it on, though the engine that took the PATCH is killed
// first. The Node says so, the engines stay ready, the killed one turns
// ready again with nothing written, and all write from the tick the
// activation names once it is switched on again.
#[test]
#[ignore = "needs the domain runtime"]
fn a_scheduled_deactivation_silences_every_engine_at_one_tick() {
    let reg = fake();
    let mut set = Set::new("nmos-is05", 3, false);
    for b in &mut set.engines {
        b.set("MFDK_NMOS_REGISTRY", &format!("http://{}", reg.addr));
        b.set("MFDK_API_LISTEN", "127.0.0.1:0");
        b.set("MFDK_AUTH_MODE", "off");
    }
    let (mut engines, said) = set.start();
    let apis: Vec<String> = set
        .engines
        .iter()
        .map(|b| env(b, "MFDK_NMOS_LISTEN").to_owned())
        .collect();
    let senders = |api: &str| -> Option<Value> {
        let (200, body) = get(api, "/x-nmos/node/v1.3/senders/")? else {
            return None;
        };
        serde_json::from_str::<Value>(&body)
            .ok()
            .filter(|s| s[0]["id"].is_string())
    };
    within(30, "a sender on every engine", || {
        apis.iter().all(|a| senders(a).is_some())
    });
    let sender = senders(&apis[0]).unwrap()[0].clone();
    assert_eq!(sender["subscription"]["active"], true, "{sender}");
    let id = sender["id"].as_str().unwrap();
    let staged = format!("/x-nmos/connection/v1.2/single/senders/{id}/staged");
    let patch = |api: &str, body: &str| {
        let (status, doc) = request("PATCH", api, &staged, body).unwrap();
        (status, serde_json::from_str::<Value>(&doc).unwrap())
    };

    let (status, off) = patch(
        &apis[1],
        r#"{"master_enable":false,"activation":{"mode":"activate_scheduled_relative","requested_time":"15:0"}}"#,
    );
    assert_eq!(status, 202, "{off}");
    engines.0[1].0.kill().unwrap();
    engines.0[1].0.wait().unwrap();

    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, &set.dir.join("mxl")).unwrap();
    let (mxl, rate) = (Mxl::new(&libmxl), Rate::new(50, 1).unwrap());
    let survivors = [0, 2];
    let readers = survivors.map(|k| {
        let member = member_flow_id(FLOW, k);
        domain.reader(&member, Format::Data, rate).unwrap()
    });
    // The ticks each survivor committed, read well within the 280 ms the
    // ring holds, until `done`.
    let mut wrote = survivors.map(|_| BTreeSet::new());
    let mut watch = |done: &dyn Fn(&[BTreeSet<u64>; 2]) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done(&wrote) {
            assert!(Instant::now() < deadline, "committed {wrote:?}");
            for (r, wrote) in readers.iter().zip(&mut wrote) {
                let head = r.head().unwrap();
                wrote.extend((head.saturating_sub(12)..=head).filter(|&k| r.grain(k).is_ok()));
            }
            thread::sleep(Duration::from_millis(10));
        }
    };
    let from = activated(&off, &mxl);
    let past = |ticks: u64| mxl.first_index_from(rate, mxl.now()) >= from + ticks;
    assert!(!past(0), "the activation passed before the ring was read");
    watch(&|_| past(100));

    for k in survivors {
        let sender = &senders(&apis[k as usize]).unwrap()[0];
        assert_eq!(sender["subscription"]["active"], false, "engine {k}");
        let ops = said[k as usize]
            .lines()
            .find_map(|l| l.strip_prefix("mfdk: ops listener on "))
            .unwrap();
        let page: Value = serde_json::from_str(&ops_get(ops, "/delivering")).unwrap();
        assert_eq!(page["outputs"][0]["disabled"], true, "{page}");
        assert_eq!(ops_code(ops, "/readyz"), Some(200), "engine {k}");
    }
    // Started again until it is ready: a stalled host can end a start past
    // its catch-up budget.
    let ready_by = Instant::now() + Duration::from_secs(120);
    'start: loop {
        let mut child = set.engines[1]
            .command()
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let said = lines(&mut child);
        engines.0[1] = (child, said);
        let mut ops = None;
        while engines.0[1].0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < ready_by, "engine 1 not ready while off");
            for line in engines.0[1].1.try_iter() {
                let addr = line.strip_prefix("mfdk: ops listener on ");
                ops = addr.map(str::to_owned).or(ops);
            }
            if ops
                .as_ref()
                .is_some_and(|a| ops_code(a, "/readyz") == Some(200))
            {
                break 'start;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    let (status, on) = patch(
        &apis[2],
        r#"{"master_enable":true,"activation":{"mode":"activate_immediate"}}"#,
    );
    assert_eq!(status, 200, "{on}");
    let to = activated(&on, &mxl);
    watch(&|wrote| wrote.iter().all(|w| w.range(to..).count() >= 25));
    for (k, wrote) in survivors.iter().zip(&wrote) {
        // A stalled host withholds ticks, but not a quarter second of them.
        assert!(wrote.range(from - 12..from).count() > 0, "engine {k}");
        let silent: Vec<_> = wrote.range(from..to).collect();
        assert!(silent.is_empty(), "engine {k} wrote {silent:?}");
        assert!(wrote.range(to..to + 12).count() > 0, "engine {k}");
    }
    within(30, "engine 1 writing again", || {
        let r = domain.reader(&member_flow_id(FLOW, 1), Format::Data, rate);
        r.is_ok_and(|r| {
            let head = r.head().unwrap();
            head >= to && (head.saturating_sub(5)..=head).any(|k| r.grain(k).is_ok())
        })
    });
}

// A connection names the domain's id: without it the engine writes and
// stays unready, and turns ready once the definition is there.
#[test]
#[ignore = "needs the domain runtime"]
fn an_engine_is_unready_until_its_domain_has_an_id() {
    let mut b = Booking::new("nmos-no-domain-id");
    b.set("MFDK_API_LISTEN", "127.0.0.1:0");
    b.set("MFDK_AUTH_MODE", "off");
    let path = b.dir.join("mxl/domain_def.json");
    let def = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
    let lines = lines(&mut child);
    let ops = std::iter::from_fn(|| lines.recv_timeout(Duration::from_secs(10)).ok())
        .find_map(|l| Some(l.strip_prefix("mfdk: ops listener on ")?.to_owned()));
    let ops = &ops.expect("the ops listener");
    within(30, "a tick written", || {
        ops_read(ops, "/delivering").is_ok_and(|page| {
            let page: Value = serde_json::from_str(&page).unwrap_or_default();
            page["outputs"][0]["newestWritten"].is_u64()
        })
    });
    thread::sleep(Duration::from_secs(2));
    assert_eq!(ops_code(ops, "/readyz"), Some(503));
    std::fs::write(&path, def).unwrap();
    within(30, "ready", || ops_code(ops, "/readyz") == Some(200));
    sigterm(&child);
    assert_eq!(wait(&mut child, Duration::from_secs(25)), Some(0));
}

/// An IS-12 control session with the engine whose Node API is `nmos`.
fn ncp(nmos: &str) -> tungstenite::WebSocket<TcpStream> {
    let stream = TcpStream::connect(nmos).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let url = format!("ws://{nmos}/x-nmos/ncp/v1.0");
    tungstenite::client(url, stream).unwrap().0
}

/// The next message of `kind` on `ws`, passing over the others.
fn next(ws: &mut tungstenite::WebSocket<TcpStream>, kind: u64) -> Value {
    loop {
        let m: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        if m["messageType"] == kind {
            return m;
        }
    }
}

/// The result of method `(level, index)` on `oid` with `arguments`.
fn call(
    ws: &mut tungstenite::WebSocket<TcpStream>,
    oid: u64,
    method: (u16, u16),
    arguments: Value,
) -> Value {
    let id = json!({"level": method.0, "index": method.1});
    let c = json!({"handle": 1, "oid": oid, "methodId": id, "arguments": arguments});
    let text = json!({"messageType": 0, "commands": [c]}).to_string();
    ws.send(tungstenite::Message::text(text)).unwrap();
    next(ws, 1)["responses"][0]["result"].clone()
}

// The device model browses alike on every engine. A Set through one
// engine answers once it applied, and every engine then holds the value
// and notifies its subscribers; a read-only property refuses a Set, and a
// counter reset also answers once it applied. Each engine's metrics show
// its store, one engine the registration, and one a view stream and the
// token it refused.
fn is12_writes_apply_on_every_engine(reg: &Reg, name: &str) {
    let mut set = Set::new(name, 3, false);
    for b in &mut set.engines {
        b.set("MFDK_NMOS_REGISTRY", &format!("http://{}", reg.addr));
        b.set("MFDK_AUTH_MODE", "token");
        b.set("MFDK_API_TOKEN", "held");
        b.set("MFDK_API_LISTEN", "127.0.0.1:0");
    }
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = free.local_addr().unwrap().to_string();
    drop(free);
    set.engines[0].set("MFDK_API_LISTEN", &api);
    let (_engines, said) = set.start();
    let nmos = |k: usize| env(&set.engines[k], "MFDK_NMOS_LISTEN").to_owned();
    let (mut a, mut b) = (ncp(&nmos(0)), ncp(&nmos(1)));
    let members = |ws: &mut _| call(ws, 1, (2, 1), json!({"recurse": true}))["value"].clone();
    let model = members(&mut a);
    assert_eq!(model, members(&mut b));
    let roles: Vec<&str> = model
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles[..2], ["DeviceManager", "ClassManager"]);
    assert!(roles.contains(&"sender-monitors"), "{roles:?}");
    let label = json!({"id": {"level": 1, "index": 6}});
    let read_only = json!({"id": {"level": 1, "index": 1}, "value": [1]});
    assert_eq!(call(&mut a, 1, (1, 2), read_only)["status"], 405);
    let subscribe = json!({"messageType": 3, "subscriptions": [1]}).to_string();
    b.send(tungstenite::Message::text(subscribe)).unwrap();
    next(&mut b, 4);
    // Refused until every engine announced the write and the leader
    // enabled it.
    let set_label = json!({"id": {"level": 1, "index": 6}, "value": "studio"});
    within(30, "a Set applied", || {
        call(&mut a, 1, (1, 2), set_label.clone())["status"] == 200
    });
    let event = &next(&mut b, 2)["notifications"][0];
    assert_eq!(
        (&event["oid"], &event["eventData"]["value"]),
        (&json!(1), &json!("studio"))
    );
    for k in 0..3 {
        assert_eq!(
            call(&mut ncp(&nmos(k)), 1, (1, 1), label.clone())["value"],
            "studio"
        );
    }
    let monitor = model
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["classId"] == json!([1, 2, 2, 2]));
    let oid = monitor.unwrap()["oid"].as_u64().unwrap();
    assert_eq!(call(&mut b, oid, (4, 2), json!({}))["status"], 200);
    let view = |token: &str| {
        let url = format!("ws://{api}/api/v1/ws").parse().unwrap();
        let request = tungstenite::ClientRequestBuilder::new(url)
            .with_header("Authorization", format!("Bearer {token}"));
        tungstenite::client(request, TcpStream::connect(&api).unwrap()).unwrap()
    };
    // The upgrade completes and the stream is refused on it.
    let _streams = [view("other"), view("held")];
    let sum = |series: &str| -> f64 {
        let ops = said.iter().flat_map(|s| s.lines());
        ops.filter_map(|l| l.strip_prefix("mfdk: ops listener on "))
            .map(|addr| {
                let text = process::ops_get(addr, "/metrics");
                let line = text
                    .lines()
                    .find_map(|l| l.strip_prefix(series)?.strip_prefix(' '));
                line.unwrap().parse::<f64>().unwrap()
            })
            .sum()
    };
    let start = Instant::now();
    let checks = |o| {
        sum(&format!(
            "mfdk_auth_requests_total{{method=\"token\",outcome=\"{o}\"}}"
        ))
    };
    let read = || {
        (
            sum("mfdk_nmos_registered"),
            sum("mfdk_ui_connections"),
            checks("refused"),
        )
    };
    while read() != (1.0, 1.0, 1.0) {
        assert!(start.elapsed() < Duration::from_secs(20), "{:?}", read());
        thread::sleep(Duration::from_millis(100));
    }
    assert!(sum("mfdk_nmos_registrations_total{outcome=\"ok\"}") > 0.0);
    assert!(checks("ok") > 0.0);
    assert!(sum("mfdk_store_bytes") > 0.0);
    assert!(sum("mfdk_store_bound_bytes") > sum("mfdk_store_bytes"));
}

#[test]
#[ignore = "needs the domain runtime"]
fn is12_writes_apply_on_every_engine_with_a_fake_registry() {
    is12_writes_apply_on_every_engine(&fake(), "nmos-is12");
}

#[test]
#[ignore = "needs the domain runtime"]
fn a_singleton_registers_and_heartbeats_with_a_fake_registry() {
    a_singleton_registers_and_heartbeats(&fake(), "nmos-1-fake");
}

#[test]
#[ignore = "needs the domain runtime and an NMOS registry"]
fn a_singleton_registers_and_heartbeats_with_a_registry() {
    a_singleton_registers_and_heartbeats(&registry(), "nmos-1");
}

#[test]
#[ignore = "needs the domain runtime"]
fn a_set_keeps_its_node_through_a_roll_and_a_kill_with_a_fake_registry() {
    a_set_keeps_its_node_through_a_roll_and_a_kill_and_deletes_it_on_a_stop(&fake(), "nmos-n-fake");
}

#[test]
#[ignore = "needs the domain runtime and an NMOS registry"]
fn a_set_keeps_its_node_through_a_roll_and_a_kill_with_a_registry() {
    a_set_keeps_its_node_through_a_roll_and_a_kill_and_deletes_it_on_a_stop(&registry(), "nmos-n");
}

#[test]
#[ignore = "needs the domain runtime"]
fn a_two_plus_witness_set_keeps_its_node_with_a_fake_registry() {
    a_two_plus_witness_set_keeps_its_node_while_the_witness_leads(&fake(), "nmos-2w-fake");
}

#[test]
#[ignore = "needs the domain runtime and an NMOS registry"]
fn a_two_plus_witness_set_keeps_its_node_with_a_registry() {
    a_two_plus_witness_set_keeps_its_node_while_the_witness_leads(&registry(), "nmos-2w");
}
