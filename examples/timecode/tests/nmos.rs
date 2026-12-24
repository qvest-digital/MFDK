//! The generator in NMOS IS-04: a singleton's registration, and a set's
//! documents and Node while engines leave it, and its sender switched off
//! through the Connection API. Each case runs against a
//! registry in the test and against the registry at
//! `MFDK_TEST_NMOS_REGISTRY`, `host:port`. The registry in the test
//! expires a Node after [`EXPIRY`] and records the longest interval
//! between its heartbeats, which every case holds under [`GAP`]. The other
//! keeps its own expiry, 12 s by default, and is checked for presence.

mod process;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::net::TcpStream;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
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

use process::{Booking, Restarting, Set, lines, ops_code, ops_read, request, wait, wait_for};

/// The status and body of a GET of `path` at `addr`, `None` when
/// nothing answers.
fn get(addr: &str, path: &str) -> Option<(u16, String)> {
    request("GET", addr, path, "")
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
    }
}

fn registry() -> Reg {
    Reg {
        addr: std::env::var("MFDK_TEST_NMOS_REGISTRY")
            .expect("MFDK_TEST_NMOS_REGISTRY names the registry"),
        seen: None,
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
/// set's engine serves nothing until its log names a registrar. Each poll
/// calls `tend` first.
fn self_id(addr: &str, mut tend: impl FnMut()) -> String {
    let mut id = None;
    within(30, "a Node id", || {
        tend();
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
    let id = self_id(api, || ());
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

/// The Node is registered at `poll`.
fn present(reg: &Reg, id: &str, poll: u32) {
    assert!(
        registered(reg, id).is_some(),
        "the Node gone at poll {poll}"
    );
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
        let mut run = Restarting::new(&set);
        let apis: Vec<String> = set
            .engines
            .iter()
            .map(|b| env(b, "MFDK_NMOS_LISTEN").to_owned())
            .collect();
        within(30, "the same documents on every engine", || {
            run.tend();
            let first = documents(&apis[0]);
            first.is_some() && apis[1..].iter().all(|a| documents(a) == first)
        });
        let id = self_id(&apis[0], || run.tend());
        within(30, "the Node registered", || {
            run.tend();
            registered(reg, &id).is_some()
        });
        // An engine started again is back before the case goes on.
        run.join_and_commit_alike(&[], 0);
        let first = registrar(reg, &id).unwrap();
        let (child, _) = &mut run.engines.0[first];
        if roll {
            sigterm(child);
        } else {
            child.kill().unwrap();
        }
        let mut moved = None;
        for poll in 0..300 {
            run.tend_but(first);
            present(reg, &id, poll);
            moved = moved.or(registrar(reg, &id).filter(|&k| k != first));
            if moved.is_some() && run.engines.0[first].0.try_wait().unwrap().is_some() {
                break;
            }
            thread::sleep(Duration::from_secs(1));
        }
        assert!(moved.is_some(), "the registrar stayed engine {first}");
        if roll {
            run.ended(first, Duration::from_secs(1));
        }
        // Past the registry's expiry, the successor keeps it registered.
        for poll in 0..15 {
            run.tend_but(first);
            present(reg, &id, poll);
            thread::sleep(Duration::from_secs(1));
        }
        reg.steady(&id);
        reg.none_deleted();
        ids.push(id);
    }

    // A stop of the whole set: the API reads zero replicas.
    let stopped = set(format!("{name}-stop"), 0, "tc-1");
    let mut run = Restarting::new(&stopped);
    let id = self_id(env(&stopped.engines[0], "MFDK_NMOS_LISTEN"), || run.tend());
    within(30, "the Node registered", || {
        run.tend();
        registered(reg, &id).is_some()
    });
    // An engine started again is back before the case goes on.
    run.join_and_commit_alike(&[], 0);
    run.end_within(Duration::from_secs(300));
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
    let mut run = Restarting::new(&set);
    let id = self_id(env(&set.engines[0], "MFDK_NMOS_LISTEN"), || run.tend());
    within(30, "the Node registered", || {
        run.tend();
        registered(reg, &id).is_some()
    });
    // An engine started again is back before the case goes on.
    run.join_and_commit_alike(&[], 0);
    let leads = || witness.raft.metrics().borrow().state == ServerState::Leader;
    // An election the witness calls fails while an engine holds an entry
    // it lacks; it calls one again until it leads.
    let mut led = false;
    for _ in 0..10 {
        run.tend();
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
        run.tend();
        present(reg, &id, poll);
        thread::sleep(Duration::from_secs(1));
    }
    assert!(back, "the witness kept leading");
    // The engine keeps it registered past the registry's expiry.
    for poll in 0..40 {
        run.tend();
        present(reg, &id, poll);
        thread::sleep(Duration::from_secs(1));
    }
    reg.steady(&id);
}

// A roll replaces the engines one at a time, so one of the new revision
// that is evicted while the other rolls leaves the set running: neither
// deletes the Node.
fn an_eviction_during_a_roll_keeps_the_node(reg: &Reg, name: &str) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut set = Set::new(name, 2, true);
    for b in &mut set.engines {
        b.set("MFDK_NMOS_REGISTRY", &format!("http://{}", reg.addr));
    }
    // Engine 0's pod runs the revision before the update, engine 1's the
    // update revision.
    set.api(&runtime, "tc-2");
    set.engines[1].set("MFDK_REVISION", "tc-2");
    let _witness = set.witness(&runtime);
    let mut run = Restarting::new(&set);
    let id = self_id(env(&set.engines[0], "MFDK_NMOS_LISTEN"), || run.tend());
    within(30, "the Node registered", || {
        run.tend();
        registered(reg, &id).is_some()
    });
    // An engine started again is back before the case goes on.
    run.join_and_commit_alike(&[], 0);
    // The evicted engine leads and waits for engine 0's replacement, which
    // never comes here, up to the end of its drain, 66 s.
    for (k, class, ends) in [(0, "roll, gated", 25), (1, "eviction", 90)] {
        sigterm(&run.engines.0[k].0);
        let said = &run.engines.0[k].1;
        wait_for(said, &format!("mfdk: departing: {class}"));
        run.ended(k, Duration::from_secs(ends));
        present(reg, &id, k as u32);
    }
    reg.none_deleted();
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
//
// With one engine killed, both survivors make the majority. One that a
// stalled host ends past its catch-up budget takes the other's majority
// with it: its own Node API is gone, and the other withholds its ticks and
// turns unready after T_unready, as it has to. Such an attempt proves
// nothing of the deactivation, so the case starts over on a new set, three
// attempts at most; with both survivors running every check stands.
#[test]
#[ignore = "needs the domain runtime"]
fn a_scheduled_deactivation_silences_every_engine_at_one_tick() {
    let attempts = 3;
    assert!(
        (0..attempts).any(deactivated_at_one_tick),
        "a survivor ended past its catch-up budget in each of {attempts} attempts"
    );
}

/// One attempt of the case above on a set of its own: `false` once a
/// survivor ended past its catch-up budget, and a panic on any other exit
/// and on each check that fails.
fn deactivated_at_one_tick(attempt: usize) -> bool {
    let reg = fake();
    let mut set = Set::new(&format!("nmos-is05-{attempt}"), 3, false);
    for b in &mut set.engines {
        b.set("MFDK_NMOS_REGISTRY", &format!("http://{}", reg.addr));
        b.set("MFDK_API_LISTEN", "127.0.0.1:0");
        b.set("MFDK_AUTH_MODE", "off");
    }
    let mut run = Restarting::new(&set).resyncs();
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
        run.tend();
        apis.iter().all(|a| senders(a).is_some())
    });
    // An engine started again is back before the case goes on.
    run.join_and_commit_alike(&[], 0);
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
    run.engines.0[1].0.kill().unwrap();
    run.engines.0[1].0.wait().unwrap();
    let before = run.exits.len();
    // Whether a survivor ended since engine 1 was killed, which only its
    // catch-up budget may do: none diverges.
    let spoiled = |run: &Restarting<'_>| {
        let mut survivors = run.exits[before..].iter().filter(|&&(k, _)| k != 1);
        let ended = survivors.clone().next().is_some();
        assert!(
            survivors.all(|&(_, code)| code == Some(1)),
            "a survivor left to resync: {:?}",
            run.exits
        );
        if ended {
            eprintln!(
                "attempt {attempt} spoiled by a stall: exits {:?}",
                run.exits
            );
        }
        ended
    };

    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, &set.dir.join("mxl")).unwrap();
    let (mxl, rate) = (Mxl::new(&libmxl), Rate::new(50, 1).unwrap());
    let survivors = [0, 2];
    // A survivor that ended took its member flow with it.
    let mut opened = None;
    within(10, "a member flow of each survivor", || {
        run.tend_but(1);
        if spoiled(&run) {
            return true;
        }
        let reader = |k| domain.reader(&member_flow_id(FLOW, k), Format::Data, rate);
        opened = reader(survivors[0]).ok().zip(reader(survivors[1]).ok());
        opened.is_some()
    });
    let Some((first, second)) = opened else {
        return false;
    };
    let readers = [first, second];
    // The ticks each survivor committed, read well within the 280 ms the
    // ring holds, until `done`.
    let mut wrote = survivors.map(|_| BTreeSet::new());
    // `false` once a survivor ended.
    let mut watch = |run: &mut Restarting<'_>,
                     tend: fn(&mut Restarting<'_>),
                     done: &dyn Fn(&[BTreeSet<u64>; 2]) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done(&wrote) {
            tend(run);
            if spoiled(run) {
                return false;
            }
            assert!(Instant::now() < deadline, "committed {wrote:?}");
            for (r, wrote) in readers.iter().zip(&mut wrote) {
                let head = r.head().unwrap();
                wrote.extend((head.saturating_sub(12)..=head).filter(|&k| r.grain(k).is_ok()));
            }
            thread::sleep(Duration::from_millis(10));
        }
        true
    };
    let from = activated(&off, &mxl);
    let past = |ticks: u64| mxl.first_index_from(rate, mxl.now()) >= from + ticks;
    assert!(!past(0), "the activation passed before the ring was read");
    if !watch(&mut run, |r| r.tend_but(1), &|_| past(100)) {
        return false;
    }

    let listener = |said: &str| -> Option<String> {
        let addr = |l: &str| Some(l.strip_prefix("mfdk: ops listener on ")?.to_owned());
        said.lines().rev().find_map(addr)
    };
    let answers = survivors.map(|k| {
        let ops = listener(&run.said[k as usize]).unwrap();
        let page = ops_read(&ops, "/delivering");
        let pages = (page, ops_read(&ops, "/metrics"));
        (senders(&apis[k as usize]), pages, ops_code(&ops, "/readyz"))
    });
    // Read before the answers are judged: one that ended gave none.
    run.tend_but(1);
    if spoiled(&run) {
        return false;
    }
    let mut leads = vec![];
    for (k, (sender, (page, metrics), ready)) in survivors.iter().zip(answers) {
        let sender = &sender.unwrap()[0];
        assert_eq!(sender["subscription"]["active"], false, "engine {k}");
        let page: Value = serde_json::from_str(&page.unwrap()).unwrap();
        assert_eq!(page["outputs"][0]["disabled"], true, "{page}");
        let name = page["outputs"][0]["name"].as_str().unwrap();
        let disabled = format!(r#"mfdk_output_member_state{{output="{name}",state="disabled"}} 1"#);
        let metrics = metrics.unwrap();
        assert!(metrics.contains(&disabled), "engine {k}");
        // The supervisor samples the contact core: the fence has evidence.
        let read = |name| -> f64 {
            let line = metrics.lines().find_map(|l| l.strip_prefix(name));
            line.unwrap().trim().parse().unwrap()
        };
        let lag = read("mfdk_replica_fence_lag_seconds ");
        assert!((0.0..1.0).contains(&lag), "engine {k}: {lag}");
        leads.push(read("mfdk_replica_apply_lead_seconds "));
        assert_eq!(ready, Some(200), "engine {k}");
    }
    assert!(
        leads.iter().any(|&l| l > 0.0),
        "no leader's lead: {leads:?}"
    );
    // Without the domain's id engine 1 stays unready, and commands go on
    // committing, so it is seen behind the log.
    let def_path = set.dir.join("mxl/domain_def.json");
    let def = std::fs::read(&def_path).unwrap();
    std::fs::remove_file(&def_path).unwrap();
    // Started again until it is ready: a stalled host can end a start past
    // its catch-up budget, and an engine that decides ticks before its log
    // holds the leader's decision on the deactivation diverges and resyncs.
    let mut child = (set.engines[1].command().stdout(Stdio::piped()))
        .spawn()
        .unwrap();
    let out = lines(&mut child);
    run.engines.0[1] = (child, out);
    run.said[1].clear();
    let until = Instant::now() + Duration::from_secs(60);
    let (mut applying, over) = (false, AtomicBool::new(false));
    thread::scope(|s| {
        s.spawn(|| {
            while !over.load(Ordering::Relaxed) && Instant::now() < until {
                let off = r#"{"master_enable":false,"activation":{"mode":"activate_immediate"}}"#;
                let _ = request("PATCH", &apis[2], &staged, off);
            }
        });
        while !applying && Instant::now() < until && !spoiled(&run) {
            run.tend();
            let page = listener(&run.said[1]).and_then(|a| ops_read(&a, "/metrics").ok());
            applying = page.is_some_and(|p| p.contains("state=\"applying\"} 1"));
        }
        over.store(true, Ordering::Relaxed);
    });
    if spoiled(&run) {
        return false;
    }
    assert!(applying, "engine 1 never seen applying");
    std::fs::write(&def_path, def).unwrap();
    let ready_by = Instant::now() + Duration::from_secs(120);
    while listener(&run.said[1]).is_none_or(|a| ops_code(&a, "/readyz") != Some(200)) {
        assert!(Instant::now() < ready_by, "engine 1 not ready while off");
        thread::sleep(Duration::from_millis(100));
        run.tend();
        if spoiled(&run) {
            return false;
        }
    }
    let ok = "mfdk_nmos_activations_total{kind=\"immediate\",outcome=\"ok\"}";
    let taken =
        |run: &Restarting<'_>, k: usize| process::series(&listener(&run.said[k]).unwrap(), ok);
    let before_on = taken(&run, 2);
    let (status, on) = patch(
        &apis[2],
        r#"{"master_enable":true,"activation":{"mode":"activate_immediate"}}"#,
    );
    assert_eq!(status, 200, "{on}");
    let to = activated(&on, &mxl);
    let on_air = |wrote: &[BTreeSet<u64>; 2]| wrote.iter().all(|w| w.range(to..).count() >= 25);
    if !watch(&mut run, |r| r.tend(), &on_air) {
        return false;
    }
    // The engine asked counts the activation; how late the scheduled one
    // was, each knows from the log.
    for (k, asked) in [(0, 0.0), (2, before_on + 1.0)] {
        let ops = listener(&run.said[k]).unwrap();
        let read = |name: &str| process::series(&ops, name);
        assert_eq!(taken(&run, k), asked, "engine {k}");
        let late = "mfdk_nmos_activation_late_seconds{port=\"sender.timecode\"}";
        assert!(read(late) >= 0.0, "engine {k}: {}", read(late));
    }
    for (k, wrote) in survivors.iter().zip(&wrote) {
        // A stalled host withholds ticks, but not a quarter second of them.
        assert!(wrote.range(from - 12..from).count() > 0, "engine {k}");
        let silent: Vec<_> = wrote.range(from..to).collect();
        assert!(silent.is_empty(), "engine {k} wrote {silent:?}");
        assert!(wrote.range(to..to + 12).count() > 0, "engine {k}");
    }
    within(30, "engine 1 writing again", || {
        run.tend();
        let r = domain.reader(&member_flow_id(FLOW, 1), Format::Data, rate);
        r.is_ok_and(|r| {
            let head = r.head().unwrap();
            head >= to && (head.saturating_sub(5)..=head).any(|k| r.grain(k).is_ok())
        })
    });
    true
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
// its store and the reports it sent each peer, one engine the registration,
// and one a view stream, the token it refused and the commands it received.
// While the output is switched off, a command that waits for it goes by the
// engine's own ticks; switched on, by the merged flow, which nothing writes
// here.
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
    let mut run = Restarting::new(&set);
    run.join_and_commit_alike(&[], 0);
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
    // Every engine reports the set. The clock's status is set by a
    // judgement, all links are up only once each engine hears the others'
    // records, and past the reporting delay only the lanes' reports keep the
    // transmission from "nothing committed": healthy, or on a host that
    // stalls the failed commit of a tick withheld.
    let judged = |k: usize| {
        let mut ws = ncp(&nmos(k));
        [(3, 1), (4, 1), (4, 4), (4, 5), (4, 7), (4, 11)].map(|(level, index)| {
            let id = json!({"id": {"level": level, "index": index}});
            call(&mut ws, oid, (1, 1), id)["value"].clone()
        })
    };
    let reported = |k: usize| {
        let [overall, link, sent, why, clock, essence] = judged(k);
        let withheld = why.as_str().is_some_and(|w| w.contains(" failed commit"));
        [link, clock, essence] == [1, 1, 1].map(Value::from)
            && overall == sent
            && (sent == 1 || withheld)
    };
    within(30, "the monitors judged", || {
        (0..3).all(|k| judged(k)[4] == 1)
    });
    // An engine started again says it once more.
    let ops = |s: &String| {
        let line = |l: &str| l.strip_prefix("mfdk: ops listener on ").map(str::to_owned);
        s.lines().filter_map(line).next_back()
    };
    // The sum of the values of `series` at `addr`.
    let total = |addr: &str, series: &str| -> f64 {
        let text = process::ops_get(addr, "/metrics");
        let of = text.lines().filter(|l| l.starts_with(series));
        of.map(|l| l.rsplit(' ').next().unwrap().parse::<f64>().unwrap())
            .sum()
    };
    let (withheld, ticks) = ("mfdk_replica_withheld_ticks_total{", "mfdk_tick_total{");
    // Ticks withheld until the set formed say nothing of its commits.
    let formed: Vec<_> = (run.said.iter().filter_map(ops))
        .map(|addr| (total(&addr, withheld), total(&addr, ticks), addr))
        .collect();
    thread::sleep(Duration::from_secs(5));
    for k in 0..3 {
        within(10, "a sender that commits", || reported(k));
    }
    // Every failed commit the monitors count is a tick an engine withheld,
    // no write failed, and most ticks were committed.
    let mut withheld_by_all = 0.0;
    let mut failed_in_set = 0.0f64;
    for (k, addr) in run.said.iter().filter_map(ops).enumerate() {
        let counters = call(&mut ncp(&nmos(k)), oid, (4, 1), json!({}))["value"].clone();
        let errors = counters.as_array().unwrap().iter();
        let failed: f64 = errors.map(|c| c["value"].as_f64().unwrap()).sum();
        let text = process::ops_get(&addr, "/metrics");
        // Its one NMOS port, by its overall status and four domains.
        let statuses = text.matches("\nmfdk_nmos_monitor_status{port=\"sender.");
        assert_eq!(statuses.count(), 5, "engine {k}");
        let sum = |series| total(&addr, series);
        assert_eq!(sum("mfdk_output_write_failures_total{"), 0.0, "engine {k}");
        withheld_by_all += sum(withheld);
        failed_in_set = failed_in_set.max(failed);
        // An engine started again counts from 0.
        let (w, t) = (formed.iter().find(|f| f.2 == addr)).map_or((0.0, 0.0), |f| (f.0, f.1));
        let (withheld, ticks) = (sum(withheld) - w, sum(ticks) - t);
        assert!(withheld < ticks / 2.0, "engine {k}: {withheld} of {ticks}");
    }
    // The set's counters keep what an engine counted before it restarted.
    if run.exits.is_empty() {
        assert!(failed_in_set <= withheld_by_all, "{failed_in_set}");
    }
    let counters = call(&mut a, oid, (4, 1), json!({}))["value"].clone();
    assert_eq!(counters.as_array().unwrap().len(), 3, "{counters}");
    assert_eq!(call(&mut b, oid, (4, 2), json!({}))["status"], 200);
    // One engine takes the PATCH, and every engine's monitor follows it.
    let (_, senders) = get(&nmos(0), "/x-nmos/node/v1.3/senders/").unwrap();
    let senders: Value = serde_json::from_str(&senders).unwrap();
    let id = senders[0]["id"].as_str().unwrap();
    let staged = format!("/x-nmos/connection/v1.2/single/senders/{id}/staged");
    for on in [false, true] {
        let body = json!({"master_enable": on, "activation": {"mode": "activate_immediate"}});
        let (status, doc) = request("PATCH", &nmos(1), &staged, &body.to_string()).unwrap();
        assert_eq!(status, 200, "{doc}");
        for k in 0..3 {
            within(10, "the monitor of an activation", || {
                let [overall, link, sent, _, clock, essence] = judged(k);
                match on {
                    true => reported(k),
                    false => [overall, link, sent, clock, essence] == [0, 1, 0, 1, 0],
                }
            });
        }
        let body = r#"{"args": {"bits": 1}}"#;
        let mut s = TcpStream::connect(&api).unwrap();
        write!(
            s,
            "POST /api/v1/commands/set_user_bits?wait=observed HTTP/1.1\r\nHost: {api}\r\n\
             Authorization: Bearer held\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        s.read_to_string(&mut answer).unwrap();
        let expected = if on { "HTTP/1.1 202" } else { "HTTP/1.1 200" };
        assert!(answer.starts_with(expected), "on {on}: {answer}");
    }
    let view = |token: &str| {
        let url = format!("ws://{api}/api/v1/ws").parse().unwrap();
        let request = tungstenite::ClientRequestBuilder::new(url)
            .with_header("Authorization", format!("Bearer {token}"));
        tungstenite::client(request, TcpStream::connect(&api).unwrap()).unwrap()
    };
    // The upgrade completes and the stream is refused on it.
    let _streams = [view("other"), view("held")];
    let sum = |series: &str| -> f64 {
        (run.said.iter().filter_map(ops))
            .map(|addr| {
                let text = process::ops_get(&addr, "/metrics");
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
    // Each write counts once, at the engine that received it.
    assert!(sum("mfdk_command_origin_total{origin=\"is12\"}") > 1.0);
    let addrs: Vec<String> = run.said.iter().filter_map(ops).collect();
    process::commands_count(&api, &addrs[0]);
    for (k, addr) in addrs.iter().enumerate() {
        let text = process::ops_get(addr, "/metrics");
        let sent = |peer: usize| {
            let series = format!("mfdk_peer_report_bytes_total{{peer=\"{peer}\"}} ");
            let line = text.lines().find_map(|l| l.strip_prefix(&series));
            line.is_some_and(|v| v.parse::<f64>().unwrap() > 0.0)
        };
        let peers: Vec<usize> = (0..3).filter(|&peer| sent(peer)).collect();
        let others: Vec<usize> = (0..3).filter(|&peer| peer != k).collect();
        assert_eq!(peers, others, "engine {k}");
        let member = member_flow_id(FLOW, k as u32);
        let info = format!(
            "mfdk_output_info{{output=\"timecode\",member_flow_id=\"{member}\",\
             output_flow_id=\"{FLOW}\",identity=\"L3\",preference=\"FirstArrival\"}} 1\n"
        );
        assert!(text.contains(&info), "{text}");
    }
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
#[ignore = "needs the domain runtime"]
fn an_eviction_during_a_roll_keeps_the_node_with_a_fake_registry() {
    an_eviction_during_a_roll_keeps_the_node(&fake(), "nmos-evict");
}

#[test]
#[ignore = "needs the domain runtime and an NMOS registry"]
fn a_two_plus_witness_set_keeps_its_node_with_a_registry() {
    a_two_plus_witness_set_keeps_its_node_while_the_witness_leads(&registry(), "nmos-2w");
}
