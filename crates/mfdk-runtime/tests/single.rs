//! A singleton takes commands through its journal: it stamps and applies
//! a REST command at its tick, and a restart on the same directory
//! replays the command. A fatal signal in `reduce`, `derive` or `process`
//! is a child process that dies of it, restarted on the same directory.

mod common;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::function::{Config, Counter};
use common::{RECEIVER, SENDER, STUCK, TIMING, check_taken, connect, descriptor};
use mfdk_describe::describe::Domain;
use mfdk_describe::tick::Outcome;
use mfdk_nmos::connection::{Backend, Port, Role, patch, routes};
use mfdk_replica::exchange::tai_now;
use mfdk_replica::observe::Floor;
use mfdk_rt::fault::{Cause, Record, Stage};
use mfdk_rt::params::{Enabled, Margins, Take, Taker, feed};
use mfdk_rt::ring::Producer;
use mfdk_rt::schedule::{Profile, Schedule, Timing};
use mfdk_runtime::arrivals::Seen;
use mfdk_runtime::catch::Catch;
use mfdk_runtime::reducer::{self, Reducer};
use mfdk_runtime::replica::Live;
use mfdk_runtime::replica::api::Fixed;
use mfdk_runtime::single::{Single, Start};
use mfdk_time::{Harness, IndexMath, Rate};
use serde_json::{Value, json};

const CONFIG: Config = Config { level: 0 };
/// Set in a child process to the directory it runs on.
const CHILD: &str = "MFDK_SINGLE_CHILD";
/// Set in a child process to `crash`, `crash-process` or `restart`.
const PHASE: &str = "MFDK_SINGLE_PHASE";
/// Set in a child process to the `park` argument that aborts it.
const ABORT: &str = "MFDK_SINGLE_ABORT";
/// The params on which the lane's `process` aborts the process.
const FATAL: u64 = 4242;
/// The params on which the lane's `process` panics.
const PANICS: u64 = 4343;

fn rate() -> Rate {
    Rate::new(50, 1).unwrap()
}

/// The ticks a singleton runs.
#[derive(Clone, Copy)]
struct Ticks {
    rate: Rate,
    block: u64,
    ahead: u64,
    margin: u64,
}

impl Ticks {
    fn schedule(self) -> Schedule<Harness> {
        let timing = Timing {
            margin: self.margin,
            hold: 0,
            window: 0,
            compute: 0,
            jitter: 0,
        };
        let (rate, block) = (self.rate, self.block);
        let continuous = block > 1;
        let profile = Profile::Singleton;
        let mut schedule =
            Schedule::new(Harness, rate, block, 1, continuous, profile, timing).unwrap();
        schedule.write_ahead(self.ahead).unwrap();
        schedule
    }
}

fn ticks() -> Ticks {
    Ticks {
        rate: rate(),
        block: 1,
        ahead: 0,
        margin: 0,
    }
}

fn http(addr: std::net::SocketAddr, path: &str, body: &str) -> (u16, Value) {
    request(addr, "POST", path, body, "")
}

/// [`http`] of `method`, with the header lines `key`.
fn request(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: &str,
    key: &str,
) -> (u16, Value) {
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(STUCK)).unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nhost: api\r\nconnection: close\r\n{key}content-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let status = response[9..12].parse().unwrap();
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

/// The params of each tick a lane ran, `None` for one halted.
type Ran = BTreeMap<u64, Option<u64>>;

/// A singleton on `dir` serving its API, with its tick loop running from
/// now, until `stop`, and a lane that runs `process` under the singleton's
/// catch and reports each tick it did not halt committed.
struct Running {
    api: std::net::SocketAddr,
    ran: Arc<Mutex<Ran>>,
    /// The ticks whose params did not cover them when they were due.
    late: Arc<Mutex<Vec<u64>>>,
    stop: &'static AtomicBool,
    thread: Option<std::thread::JoinHandle<()>>,
    lane: Option<std::thread::JoinHandle<()>>,
    first: u64,
    /// The command API's backend.
    path: Option<mfdk_runtime::replica::api::Path>,
    /// The singleton's command state, shared with its threads.
    live: Live,
    /// Whether the singleton took this start as its first.
    first_start: bool,
    /// What the arrival observer sees of the input `in`.
    seen: Arc<Mutex<Vec<Seen>>>,
    /// What the lane was told of its margin and of the output `out`.
    margins: Margins,
    out: Enabled,
    /// Takes IS-12 writes to the journal.
    is12: Option<mfdk_runtime::replica::api::Is12Submit>,
}

/// The most the margin rises to; the input `in` needs more for a flow with
/// a definition.
const FLOOR: u64 = 60_000_000;

/// A directory in memory: a disk's slow sync would hold the reducer up past
/// the instants a test times.
fn memory() -> tempfile::TempDir {
    tempfile::tempdir_in("/dev/shm").unwrap()
}

/// How the disk under a directory behaves, by the directory's path.
static DISKS: Mutex<BTreeMap<std::path::PathBuf, Arc<Disk>>> = Mutex::new(BTreeMap::new());

#[derive(Default)]
struct Disk {
    /// How long a sync takes, in ms.
    slow: AtomicU64,
    /// A sync fails with ENOSPC.
    full: AtomicBool,
    /// How much of the journal the last sync brought to the disk, in bytes.
    synced: AtomicU64,
}

/// A directory whose syncs the returned disk governs.
fn disk() -> (tempfile::TempDir, Arc<Disk>) {
    let dir = memory();
    let disk = Arc::new(Disk::default());
    let path = dir.path().to_owned();
    DISKS.lock().unwrap().insert(path, disk.clone());
    (dir, disk)
}

/// Stands in for the C library's in this test binary, which the standard
/// library's `File::sync_data` calls.
// SAFETY: the signature is the one of the C library, whose contract the
// system call keeps; no other object of this binary defines the symbol.
#[unsafe(no_mangle)]
extern "C" fn fdatasync(fd: libc::c_int) -> libc::c_int {
    let path = std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap_or_default();
    let disks = DISKS.lock().unwrap_or_else(|e| e.into_inner());
    let disk = path.parent().and_then(|dir| disks.get(dir)).cloned();
    drop(disks);
    let Some(disk) = disk else {
        // SAFETY: the caller's descriptor, passed on.
        return unsafe { libc::syscall(libc::SYS_fdatasync, fd) as libc::c_int };
    };
    let written = std::fs::metadata(&path).map_or(0, |m| m.len());
    std::thread::sleep(Duration::from_millis(disk.slow.load(Ordering::Acquire)));
    if disk.full.load(Ordering::Acquire) {
        // SAFETY: errno is the calling thread's own.
        unsafe { *libc::__errno_location() = libc::ENOSPC };
        return -1;
    }
    disk.synced.store(written, Ordering::Release);
    0
}

/// Copies the files of `dir` to `to`: what a kill now leaves.
fn copy(dir: &Path, to: &Path) {
    for file in std::fs::read_dir(dir).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), to.join(file.file_name())).unwrap();
    }
}

/// What a power loss now leaves of `dir`: its files, the journal cut to
/// what is synced.
fn after_power_loss(dir: &Path, disk: &Disk) -> tempfile::TempDir {
    let left = memory();
    let synced = disk.synced.load(Ordering::Acquire);
    copy(dir, left.path());
    let journal = std::fs::File::options()
        .write(true)
        .open(left.path().join("journal"));
    journal.unwrap().set_len(synced).unwrap();
    left
}

fn run(dir: &std::path::Path) -> Running {
    start(dir, [1; 32], |_| {}).unwrap_or_else(|e| panic!("{}", e.message))
}

/// The singleton on `dir`, which runs `held` on its API's address in its
/// start hold: serving, before its leader's first turn.
fn start(
    dir: &std::path::Path,
    hash: [u8; 32],
    held: impl FnOnce(std::net::SocketAddr),
) -> Result<Running, mfdk_runtime::exit::Exit> {
    start_serving(dir, hash, held, (ticks(), false))
}

/// As [`start`], on `ticks`, with IS-12 on when `is12`.
fn start_serving(
    dir: &std::path::Path,
    hash: [u8; 32],
    held: impl FnOnce(std::net::SocketAddr),
    (ticks, is12): (Ticks, bool),
) -> Result<Running, mfdk_runtime::exit::Exit> {
    let mut descriptor = descriptor("stateless");
    if is12 {
        descriptor["nmos"] = json!({"is04": true, "is05": false, "is12": true});
    }
    let descriptor = Box::leak(Box::new(descriptor));
    let var = |name: &str| {
        Some(match name {
            "MFDK_STORE" => dir.display().to_string(),
            "MFDK_API_LISTEN" => "127.0.0.1:0".into(),
            _ => return None,
        })
    };
    let start = Start {
        descriptor,
        timing: TIMING,
        tick_rate: ticks.rate,
        tau: ticks.schedule().tick_ns(),
        config_hash: hash,
        followed: Vec::new(),
        is05: vec![SENDER.into(), RECEIVER.into()],
        // Every request to the command API is the operator's.
        authenticate: std::sync::Arc::new(|_: &mfdk_api::HeaderMap| {
            Some(mfdk_replica::entry::Principal {
                roles: vec!["operator".into()],
                ..Default::default()
            })
        }),
        ui: Some((
            mfdk_describe::describe::Ui::embedded(&[("index.html", b"the page")]),
            None,
        )),
        fixed: Fixed {
            config: json!({"level": 0}),
            inputs: vec![("in".into(), Value::Null)],
            outputs: vec!["out".into()],
        },
    };
    let mut single = Single::start(start, var)?;
    let api = single.api.unwrap();
    held(api);
    let live = single.commands.clone();
    let path = single.path.clone();
    let first_start = single.first_start;
    let is12 = single.is12.clone();
    let schedule = ticks.schedule();
    let first = schedule.tick_from(tai_now() + 200_000_000 + ticks.ahead);
    let (feeder, taker) = feed();
    let (margins, out) = (taker.margins(), taker.outputs(1).next().unwrap());
    let (told, applied) = mfdk_rt::ring::ring(64);
    let (catch, committed) = single.catch(applied);
    let at = (1 << 20, Domain::new("tick"), ticks.rate, ticks.block);
    let mut reducer = Reducer::<Counter>::new(
        &single.commands.timeline().lock().unwrap(),
        &CONFIG,
        at,
        &Harness,
        (feeder, told),
    )
    .unwrap();
    reducer.outputs(["out"].into_iter());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
    let watched = seen.clone();
    let thread = std::thread::spawn(move || {
        let margin = AtomicU64::new(schedule.timing().margin);
        let ticks = (&schedule, first, &margin);
        let run = {
            let floor: mfdk_runtime::replica::InputFloor = Box::new(|_, def| Floor {
                m: def.map_or(0, |_| 2 * FLOOR),
                tagged: def.is_some(),
            });
            let floors = (&floor, FLOOR);
            reducer::run_single(reducer, single, &watched, ticks, floors, tai_now, stop)
        };
        run.unwrap();
    });
    let ran = Arc::new(Mutex::new(BTreeMap::new()));
    let late = Arc::new(Mutex::new(Vec::new()));
    let lane = {
        let (ran, late) = (ran.clone(), late.clone());
        let times = ticks.schedule();
        std::thread::spawn(move || {
            lane(
                taker,
                (catch, committed),
                &times,
                first,
                (&ran, &late),
                stop,
            )
        })
    };
    Ok(Running {
        api,
        ran,
        late,
        stop,
        thread: Some(thread),
        lane: Some(lane),
        first,
        path,
        live,
        first_start,
        seen,
        margins,
        out,
        is12,
    })
}

/// The lane's part from tick `first` on: once each tick is due, `process`
/// runs under `catch` on the tick's params, aborts the process on
/// [`FATAL`] and panics on [`PANICS`]; each tick neither the reducer nor
/// the catch halted goes to `committed`. A tick not covered when it is due
/// goes to `late` and runs once it is.
fn lane(
    mut taker: Taker<u64>,
    (mut catch, mut committed): (Catch, Producer<u64>),
    times: &Schedule<Harness>,
    first: u64,
    (ran, late): (&Mutex<Ran>, &Mutex<Vec<u64>>),
    stop: &AtomicBool,
) {
    let mut armed = catch.arm().unwrap();
    for k in first.. {
        let tick = times.times(k).unwrap();
        while let Some(wait) = tick.due.checked_sub(tai_now()) {
            if stop.load(Ordering::Acquire) {
                return;
            }
            std::thread::sleep(Duration::from_nanos(wait.min(1_000_000)));
        }
        if taker.take(k) == Take::Uncovered {
            late.lock().unwrap().push(k);
        }
        let params = loop {
            if stop.load(Ordering::Acquire) {
                return;
            }
            match taker.take(k) {
                Take::Params(p) => break Some(*p),
                Take::Halted => break None,
                Take::Uncovered => std::thread::sleep(Duration::from_millis(1)),
            }
        };
        let start = tick.start;
        let done = params.filter(|&p| {
            let outcome = catch.call(&mut armed, start, || {
                if p == FATAL {
                    std::process::abort();
                }
                assert_ne!(p, PANICS, "process faults on its params");
                Outcome::Write
            });
            !matches!(outcome, Outcome::Suspect(_))
        });
        if done.is_some() {
            let _ = committed.push(k);
        }
        ran.lock().unwrap().insert(k, done);
    }
}

impl Running {
    /// The answer to the PATCH `body` of `port`, sent again until the
    /// leader enabled the command's digest.
    fn patched(&self, c: &impl Backend, port: &Port, body: Value) -> (u16, Value) {
        let deadline = Instant::now() + STUCK;
        loop {
            match patch(port, c, &body, tai_now(), &mut false) {
                Err((409 | 503, why)) => assert!(Instant::now() < deadline, "{why}"),
                Err((status, why)) => return (status, why.into()),
                Ok(answer) => return answer,
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The activation tick returned by the command API.
    fn set(&self, to: u64) -> u64 {
        Harness.index_at(rate(), self.set_at(to))
    }

    /// The apply point of an immediate command.
    fn set_at(&self, to: u64) -> u64 {
        let body = format!(r#"{{"args": {{"to": {to}}}}}"#);
        let (status, record) = post(self.api, "set", &body);
        assert_eq!(status, 200, "{record}");
        let at = record["activation"]["activation_time"].as_str().unwrap();
        mfdk_api::activation::parse_time(at).unwrap()
    }

    /// The params of tick `k`, once the lane ran it.
    fn params(&mut self, k: u64) -> u64 {
        let deadline = Instant::now() + STUCK;
        loop {
            if let Some(ran) = self.ran.lock().unwrap().get(&k) {
                return ran.unwrap_or_else(|| panic!("tick {k} halted"));
            }
            assert!(Instant::now() < deadline, "tick {k} not covered");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Waits until the lane's last tick ran with the params `to`.
    fn on_air(&self, to: u64) {
        let deadline = Instant::now() + STUCK;
        while self.ran.lock().unwrap().values().next_back() != Some(&Some(to)) {
            assert!(Instant::now() < deadline, "not on air");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn end(mut self) {
        self.stop.store(true, Ordering::Release);
        self.thread.take().unwrap().join().unwrap();
        self.lane.take().unwrap().join().unwrap();
    }
}

// A command posted to the singleton's API is stamped, entered in its
// journal, applied at its tick and answered applied. A singleton started
// again on the same directory replays it: its first tick runs with the
// params the command made.
#[test]
fn a_singleton_applies_a_rest_command_and_keeps_it_across_a_restart() {
    let dir = memory();
    let mut first = run(dir.path());
    let (status, record) = post(first.api, "set", r#"{"args": {"to": 5}}"#);
    assert_eq!(status, 200, "{record}");
    assert_eq!(record["status"], "applied", "{record}");
    assert_eq!(first.params(first.first), 0, "the first tick precedes it");
    let after = first.first + 100;
    assert_eq!(first.params(after), 5);
    // It is its own set, its node id in decimal as a string.
    let (_, set) = request(first.api, "GET", "/api/v1/replicas", "", "");
    let me = &set["replica"];
    assert!(me.as_str().unwrap().parse::<u64>().is_ok(), "{set}");
    assert_eq!((&set["leader"], &set["voters"]), (me, &json!([me])));
    first.end();
    assert!(dir.path().join("journal").metadata().unwrap().len() > 0);

    let mut again = run(dir.path());
    assert_eq!(again.params(again.first), 5);
    again.end();
}

// A command that waits for the output is answered only once a tick at or
// after its apply point is on air, though the reducer applied it before.
// One whose ticks do not get there is answered 202 2 s after its apply
// point. A client that goes away leaves nothing waiting, and its command
// stands. One scheduled ahead is answered at once, also when resent, and
// `observed` is false for one cancelled, which nothing carries.
#[test]
fn a_command_waiting_for_the_output_is_answered_once_it_is_on_air() {
    let dir = memory();
    let s = run(dir.path());
    let (api, live) = (s.api, s.live.clone());
    // The digest is enabled from here on.
    s.set(1);
    let waiting = |n: usize| {
        let deadline = Instant::now() + STUCK;
        while live.on_air().waiting() != n {
            assert!(Instant::now() < deadline, "not {n} waiting");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let applied = |to: u64| {
        let deadline = Instant::now() + STUCK;
        loop {
            let (_, records) = request(api, "GET", "/api/v1/commands?status=applied", "", "");
            let n = records.as_array().unwrap().len();
            if n as u64 == to {
                return records;
            }
            assert!(Instant::now() < deadline, "{records}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let sent = std::thread::spawn(move || post(api, "set?wait=observed", r#"{"args": {"to": 5}}"#));
    waiting(1);
    let records = applied(2);
    let point = |r: &Value| {
        let at = r["activation"]["activation_time"].as_str().unwrap();
        mfdk_api::activation::parse_time(at).unwrap()
    };
    let at = records.as_array().unwrap().iter().map(point).max().unwrap();
    // Several drains pass with the tick before it on air.
    live.on_air().reached(at - 1);
    std::thread::sleep(Duration::from_millis(100));
    assert!(!sent.is_finished(), "answered before it was on air");
    live.on_air().reached(at);
    let (status, record) = sent.join().unwrap();
    assert_eq!((status, &record["observed"]), (200, &json!(true)));
    assert_eq!((point(&record), &record["status"]), (at, &json!("applied")));

    // Nothing goes on air: the ticks are withheld.
    let (status, record) = post(api, "set?wait=observed", r#"{"args": {"to": 6}}"#);
    assert_eq!((status, &record["observed"]), (202, &json!(false)));
    assert_eq!(record["status"], "applied", "{record}");
    assert!(tai_now() >= point(&record) + 2_000_000_000);

    let body = r#"{"args": {"to": 7}}"#;
    let mut gone = std::net::TcpStream::connect(api).unwrap();
    write!(
        gone,
        "POST /api/v1/commands/set?wait=observed HTTP/1.1\r\nhost: api\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    waiting(1);
    drop(gone);
    waiting(0);
    applied(4);

    // Resending it would otherwise hold a connection until its apply
    // point, 200 s ahead, for each copy.
    let body = r#"{"args": {"to": 8}, "activation": {"mode": "activate_scheduled_relative", "requested_time": "200:0"}}"#;
    let path = "/api/v1/commands/set?wait=observed";
    let key = "idempotency-key: ahead\r\n";
    let send = || request(api, "POST", path, body, key);
    let (status, scheduled) = send();
    assert_eq!(
        (status, &scheduled["status"], &scheduled["observed"]),
        (202, &json!("scheduled"), &json!(false))
    );
    assert_eq!(send(), (status, scheduled.clone()));
    let id = scheduled["id"].as_str().unwrap();
    let cancel = format!("/api/v1/commands/{id}:cancel");
    let (status, record) = request(api, "POST", &cancel, "", "");
    assert_eq!(status, 200, "{record}");
    live.on_air().reached(point(&scheduled));
    let (status, record) = send();
    assert_eq!(
        (status, &record["status"], &record["observed"]),
        (200, &json!("cancelled"), &json!(false))
    );
    s.end();
}

// A PATCH that only stages is in the journal, so a restart serves it, and
// nothing of it is active.
#[test]
fn a_staged_connection_outlives_a_restart() {
    let dir = memory();
    let domain = tempfile::tempdir().unwrap();
    let first = run(dir.path());
    let (c, port) = connect(first.path.clone(), domain.path());
    let (status, doc) = first.patched(&c, &port, json!({"master_enable": false}));
    assert_eq!(status, 200, "{doc}");
    first.end();
    let again = run(dir.path());
    let (c, port) = connect(again.path.clone(), domain.path());
    let state = c.state(&port);
    assert_eq!(state.staged.expect("staged")["master_enable"], false);
    assert!(state.pending.is_none() && state.active.is_none());
    again.end();
}

// An activation scheduled on a singleton that stops before its apply point
// is pending on the start after it, and applies at the instant the PATCH
// answered.
#[test]
fn a_scheduled_connection_outlives_a_restart() {
    let dir = memory();
    let domain = tempfile::tempdir().unwrap();
    let later = json!({"mode": "activate_scheduled_relative", "requested_time": "5:0"});
    let off = json!({"master_enable": false, "activation": later});
    let first = run(dir.path());
    let (c, port) = connect(first.path.clone(), domain.path());
    let staged = format!("/x-nmos/connection/v1.2/single/senders/{}/staged", port.id);
    let routes = routes(vec![port], Arc::new(c));
    let deadline = Instant::now() + STUCK;
    let doc = loop {
        let answer = routes("PATCH", &staged, off.to_string().as_bytes());
        let doc: Value = serde_json::from_slice(&answer.body).unwrap();
        // Until the leader enabled the command's digest.
        if !matches!(answer.status, 409 | 503) {
            break (answer.status, doc);
        }
        assert!(Instant::now() < deadline, "{doc}");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(doc.0, 202, "{}", doc.1);
    first.end();

    // Written half a second ahead, so the reducer runs that far ahead too.
    let ahead = Ticks {
        ahead: 500_000_000,
        ..ticks()
    };
    let again = start_serving(dir.path(), [1; 32], |_| {}, (ahead, false))
        .unwrap_or_else(|e| panic!("{}", e.message));
    let (c, port) = connect(again.path.clone(), domain.path());
    let state = c.state(&port);
    let at = state.pending.expect("pending").1;
    let written = format!("{}:{}", at / 1_000_000_000, at % 1_000_000_000);
    assert_eq!(doc.1["activation"]["activation_time"], written);
    assert!(state.active.is_none() && tai_now() < at);
    let active = loop {
        match c.state(&port).active {
            Some(active) => break active,
            None => assert!(Instant::now() < deadline, "not applied"),
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(tai_now() >= at);
    assert_eq!((&active.0["master_enable"], active.2), (&json!(false), at));
    // The lane writes the output up to that tick and not from it on.
    let tick = Harness.first_index_from(rate(), at);
    assert_eq!([tick - 1, tick].map(|k| again.out.at(k)), [true, false]);

    // The reducer is past the next activation before the clock is:
    // until then the one in force is the active one, and the next one is
    // pending and can no longer be cancelled.
    let later = json!({"mode": "activate_scheduled_relative", "requested_time": "2:0"});
    let on = json!({"master_enable": true, "activation": later});
    let (status, doc) = again.patched(&c, &port, on);
    assert_eq!(status, 202, "{doc}");
    let next = c.state(&port).pending.expect("pending").1;
    let taken = || again.live.timeline().lock().unwrap().pending().count() == 0;
    while !taken() {
        assert!(tai_now() < next, "not taken ahead");
        std::thread::sleep(Duration::from_millis(5));
    }
    check_taken(&c, &port, next);
    while tai_now() < next + 200_000_000 {
        let before = tai_now();
        let active = c.state(&port).active.expect("active").2;
        let after = tai_now();
        if after < next {
            assert_eq!(active, at, "{} ns before the next", next - after);
        } else if before >= next {
            assert_eq!(active, next);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    again.end();
}

/// The receiver `in`, reading a flow.
fn receiver() -> Port {
    Port {
        role: Role::Receiver,
        id: "0a3dd688-81d2-5503-9247-ac8c75580665".into(),
        command: RECEIVER.into(),
        flow: Some("3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5c".into()),
    }
}

// An input switched off and on again. The observer asks for the routes now
// and then, so for some ticks from the second activation on it still sees
// the input closed: that says nothing of the flow it reads from there, which
// stays live. The floor of a flow it committed raises the margin,
// at most to its ceiling.
#[test]
fn an_input_switched_on_again_is_not_judged_by_what_was_seen_before() {
    let dir = memory();
    let domain = tempfile::tempdir().unwrap();
    let run = run(dir.path());
    let (c, _) = connect(run.path.clone(), domain.path());
    let port = receiver();
    let see = |route, readable: bool| {
        *run.seen.lock().unwrap() = vec![Seen {
            def: readable.then(|| r#"{"id": "a", "format": "b"}"#.into()),
            history_ns: 1_000_000_000,
            readable,
            route,
            mismatch: None,
        }];
    };
    see(0, true);
    let deadline = Instant::now() + STUCK;
    let ahead = || Harness.first_index_from(rate(), tai_now() + 900_000_000);
    while run.margins.at(ahead()) != Some(FLOOR) {
        assert!(Instant::now() < deadline, "the margin was not raised");
        std::thread::sleep(Duration::from_millis(5));
    }

    let switch = |on: bool| {
        let now = json!({"mode": "activate_immediate"});
        let body = json!({"master_enable": on, "activation": now});
        let (status, doc) = run.patched(&c, &port, body);
        assert_eq!(status, 200, "{doc}");
        let live = run.live.timeline().lock().unwrap();
        let active = &live.observed().connections[RECEIVER].active;
        let at = active.last().unwrap().0;
        // The answer says that the connection is in use.
        assert!(tai_now() >= at, "answered {} ns early", at - tai_now());
        at
    };
    let wait = |at: u64| {
        while tai_now() < at {
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let off = switch(false);
    wait(off);
    see(off, false);
    std::thread::sleep(Duration::from_millis(500));
    std::thread::scope(|s| {
        let sent = s.spawn(|| switch(true));
        let on = loop {
            let live = run.live.timeline().lock().unwrap();
            let last = live.observed().connections[RECEIVER].active.last().cloned();
            drop(live);
            if let Some((at, _)) = last.filter(|(at, _)| *at > off) {
                break at;
            }
            assert!(Instant::now() < deadline, "not activated");
            std::thread::sleep(Duration::from_millis(1));
        };
        let down = |until: u64| {
            while tai_now() < until {
                let live = run.live.timeline().lock().unwrap();
                let entered = live.observed().live.get(&0).cloned().unwrap_or_default();
                drop(live);
                assert!(
                    !entered.iter().any(|&(a, live)| a >= on && !live),
                    "entered as failed: {entered:?} after {on}"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        down(on + 200_000_000);
        see(on, true);
        down(on + 1_500_000_000);
        assert_eq!(sent.join().unwrap(), on);
    });
    // The command API lists the port's commands no more than it takes them.
    let (status, listed) = request(run.api, "GET", "/api/v1/commands", "", "");
    assert_eq!(status, 200, "{listed}");
    assert!(!listed.to_string().contains("mfdk.is05"), "{listed}");
    run.end();
}

// The input closed goes down in the very tick an activation applies at: what
// was seen of it closed is not entered for the flow it reads from there. The
// hold of 60 ms runs from the tick that first saw it closed, so it ends in
// that tick or one beside it, as the reducer wakes.
#[test]
fn an_input_judged_in_the_tick_it_is_switched_on_in_stays_up() {
    let dir = memory();
    let domain = tempfile::tempdir().unwrap();
    let run = run(dir.path());
    let (c, _) = connect(run.path.clone(), domain.path());
    let port = receiver();
    let see = |route, readable: bool| {
        *run.seen.lock().unwrap() = vec![Seen {
            readable,
            route,
            ..Seen::default()
        }];
    };
    let sleep_to = |at: u64| std::thread::sleep(Duration::from_nanos(at.saturating_sub(tai_now())));
    let switch = |on: bool, status: u16, activation: Value| {
        let body = json!({"master_enable": on, "activation": activation});
        let answer = run.patched(&c, &port, body);
        assert_eq!(answer.0, status, "{}", answer.1);
    };
    for early in [70, 90].repeat(6) {
        switch(false, 200, json!({"mode": "activate_immediate"}));
        let off = c.state(&port).active.expect("active").2;
        see(off, true);
        let later = json!({"mode": "activate_scheduled_relative", "requested_time": "0:500000000"});
        switch(true, 202, later);
        let on = c.state(&port).pending.expect("pending").1;
        sleep_to(on - early * 1_000_000);
        see(off, false);
        sleep_to(on + 10_000_000);
        see(on, true);
        // Before the vote for it held, which would bring it up again.
        sleep_to(on + 40_000_000);
        let up = (run.live.timeline().lock().unwrap().observed()).live_at(0, on);
        assert!(
            up,
            "down from its activation on, {early} ms after it closed"
        );
    }
    run.end();
}

// The definition of a flow present in the domain is checked before the
// PATCH enters the log: another format, and a rate the input cannot read,
// answer 400. The field rate counts for interlaced video, and a flow not
// there is taken.
#[test]
fn a_flow_the_receiver_cannot_read_answers_400() {
    let dir = memory();
    let domain = tempfile::tempdir().unwrap();
    let run = run(dir.path());
    let (c, _) = connect(run.path.clone(), domain.path());
    let port = receiver();
    let flow = "3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5d";
    let video = |numerator: u32, denominator: u32, mode: &str| {
        json!({
            "format": "urn:x-nmos:format:video", "media_type": "video/v210",
            "frame_width": 64, "frame_height": 4, "interlace_mode": mode,
            "grain_rate": {"numerator": numerator, "denominator": denominator},
        })
    };
    let audio = json!({
        "format": "urn:x-nmos:format:audio", "media_type": "audio/float32",
        "sample_rate": {"numerator": 48000},
    });
    let mut late = video(50, 1, "progressive");
    late["tags"] = json!({"late": []});
    let at = domain.path().join(format!("{flow}.mxl-flow"));
    std::fs::create_dir(&at).unwrap();
    for (def, status, names) in [
        (late, 400, "margin_ceiling"),
        (audio, 400, "caps"),
        (video(25, 1, "progressive"), 400, "grain_rate"),
        (video(60000, 1001, "progressive"), 400, "grain_rate"),
        (video(50, 1, "interlaced_tff"), 400, "grain_rate"),
        (video(50, 1, "progressive"), 200, ""),
        (video(25, 1, "interlaced_tff"), 200, ""),
    ] {
        std::fs::write(at.join("flow_def.json"), def.to_string()).unwrap();
        let params = json!([{"mxl_flow_id": flow}]);
        let (answer, doc) = run.patched(&c, &port, json!({"transport_params": params}));
        assert_eq!(answer, status, "{def}: {doc}");
        assert!(doc.to_string().contains(names), "{doc}");
    }
    run.end();
}

// A singleton serving IS-12 enables the IS-12 write in its journal: a
// write answers once applied, and a restart replays its value.
#[test]
fn a_singleton_applies_an_is12_write_and_keeps_it_across_a_restart() {
    use mfdk_replica::entry::Is12;
    let dir = memory();
    let held = |r: &Running| {
        let c = r.live.timeline().lock().unwrap();
        c.observed()
            .properties
            .get(&(vec!["root".into()], 1, 6))
            .cloned()
    };
    let first = start_serving(dir.path(), [1; 32], |_| {}, (ticks(), true)).unwrap();
    let submit = first.is12.clone().unwrap();
    let deadline = Instant::now() + STUCK;
    loop {
        let write = Is12::Set {
            path: vec!["root".into()],
            property: (1, 6),
            value: r#""studio""#.into(),
        };
        match submit(write) {
            Ok(()) => break,
            Err(code) => assert_eq!(code, "command_unavailable"),
        }
        assert!(Instant::now() < deadline, "the write was never enabled");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(held(&first).as_deref(), Some(r#""studio""#));
    let large = Is12::Set {
        path: vec!["root".into()],
        property: (1, 6),
        value: json!("x".repeat(2000)).to_string(),
    };
    assert_eq!(submit(large), Err("too_large".into()));
    first.end();
    let again = start_serving(dir.path(), [1; 32], |_| {}, (ticks(), true)).unwrap();
    assert_eq!(held(&again).as_deref(), Some(r#""studio""#));
    again.end();
}

// An applied IS-12 write leaves one audit record that names the client's
// route, the object, the property and the answer; one refused before the
// log leaves an event instead. Run in a process of its own, whose
// standard output holds the records.
#[test]
fn an_applied_is12_write_leaves_an_audit_record() {
    let test = "a_singleton_applies_an_is12_write_and_keeps_it_across_a_restart";
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let out = String::from_utf8(out.stdout).unwrap();
    let records = out.lines().filter_map(|l| l.find('{').map(|at| &l[at..]));
    let records: Vec<Value> = records
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let of = |kind: &str, field: &str, value: &str| {
        let of = |r: &&Value| r["kind"] == kind && r[field] == value;
        records.iter().filter(of).collect::<Vec<_>>()
    };
    let audited = of("audit", "target", "mfdk.is12");
    assert_eq!(audited.len(), 1, "{out}");
    let r = audited[0];
    assert_eq!(
        json!([
            r["subject"],
            r["object"],
            r["property"],
            r["status"],
            r["outcome"]
        ]),
        json!(["anonymous", ["root"], "1p6", 200, "applied"])
    );
    assert!(r["id"].is_string(), "{r}");
    let refused = of("event", "event", "nmos.write_refused");
    assert!(!refused.is_empty(), "{out}");
}

// A command posted in the start hold of a later start, the journal having
// enabled its digest, waits for a turn that no thread runs yet. The API
// answers it `not_applied` once its wait passed, so the first turn after
// the hold drops it rather than committing it, and a process killed in the
// hold leaves nothing of it to the next start.
#[test]
fn a_command_answered_not_applied_in_the_start_hold_does_not_commit() {
    let dir = memory();
    let first = run(dir.path());
    assert_eq!(post(first.api, "set", r#"{"args": {"to": 5}}"#).0, 200);
    // The declared UI has `/` and takes no POST; without one it is a 404.
    assert_eq!(http(first.api, "/", "").0, 405);
    first.end();

    let killed = memory();
    let held = |api| {
        let (status, body) = http(api, "/api/v1/commands/set", r#"{"args": {"to": 7}}"#);
        assert_eq!(status, 503, "{body}");
        assert_eq!(body["code"], "not_applied", "{body}");
        copy(dir.path(), killed.path());
    };
    let mut again = start(dir.path(), [1; 32], held).unwrap_or_else(|e| panic!("{}", e.message));
    assert_eq!(again.params(again.first + 100), 5, "the command committed");
    again.end();
    let mut next = run(killed.path());
    assert_eq!(next.params(next.first + 100), 5, "the next start took it");
    next.end();
}

/// Posts `body` to the command `name` under one idempotency key while the
/// answer is a retryable problem, as until the leader enabled its digest,
/// and returns the status and record it answers. A singleton that never
/// answers fails.
fn post(api: std::net::SocketAddr, name: &str, body: &str) -> (u16, Value) {
    let path = format!("/api/v1/commands/{name}");
    // Unique also among the processes that share a journal.
    let key = format!("idempotency-key: {:x}\r\n", tai_now());
    let deadline = Instant::now() + STUCK;
    loop {
        let (status, record) = request(api, "POST", &path, body, &key);
        if record["retryable"] != true {
            return (status, record);
        }
        assert!(Instant::now() < deadline, "{status} {record}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

// A command that faults `reduce` halts the ticks until the singleton, its
// own leader, journals the fault Void from its own report. The state is
// then the one before the command, the ticks run on, and a restart on the
// same directory replays the Void and does not fault again.
#[test]
fn a_fault_in_reduce_is_voided_in_the_journal_and_a_restart_does_not_repeat_it() {
    let dir = memory();
    let mut first = run(dir.path());
    let (status, _) = post(first.api, "set", r#"{"args": {"to": 4}}"#);
    assert_eq!(status, 200);
    // `at` 3 panics in reduce.
    post(first.api, "park", r#"{"args": {"at": 3}}"#);
    assert_eq!(
        first.params(first.first + 150),
        4,
        "the Void let ticks run on"
    );
    first.end();

    let mut again = run(dir.path());
    assert_eq!(
        again.params(again.first),
        4,
        "the replay skips the voided command"
    );
    assert_eq!(again.params(again.first + 100), 4);
    again.end();
}

// A compaction between a faulting command's write and its reduce keeps
// the command's entry, so the singleton still journals its Void, and a
// restart, from the snapshot and the kept entries, replays it.
#[test]
fn a_compaction_before_a_fault_keeps_the_entry_its_void_needs() {
    use mfdk_replica::entry::{Body, Entry};
    use mfdk_replica::journal::Record;
    let dir = memory();
    // Three entries short of a compaction: the first turn's entry that
    // enables the commands, then set, then park, after which the next turn
    // compacts before it decides on the fault.
    let (mut journal, _) = mfdk_replica::journal::Journal::open(dir.path()).unwrap();
    let body = Body::Commands(Vec::new());
    let empty = (Entry {
        e_ns: 0,
        floor_ns: 0,
        body,
    })
    .encode()
    .unwrap();
    for index in 1..=mfdk_replica::store::SNAPSHOT_ENTRIES - 3 {
        let body = empty.clone();
        journal.write(&[Record::Entry { index, body }]).unwrap();
    }
    drop(journal);
    let mut first = run(dir.path());
    assert_eq!(post(first.api, "set", r#"{"args": {"to": 4}}"#).0, 200);
    post(first.api, "park", r#"{"args": {"at": 3}}"#);
    assert_eq!(
        first.params(first.first + 150),
        4,
        "the Void let ticks run on"
    );
    first.end();
    assert!(
        dir.path().join("journal.snapshot").exists(),
        "a compaction ran"
    );

    let mut again = run(dir.path());
    assert_eq!(
        again.params(again.first),
        4,
        "the replay skips the voided command"
    );
    again.end();
}

// A journal of another instance's config is refused, exit 78, before
// anything of it is replayed.
#[test]
fn a_journal_of_another_config_hash_is_refused() {
    let dir = memory();
    run(dir.path()).end();
    let refused = start(dir.path(), [2; 32], |_| {}).err().expect("refused");
    assert_eq!(refused.code, mfdk_runtime::exit::REFUSED);
}

// A journal of another format is refused, exit 78, before anything of it
// is read: a build reads only its own format, so an older one rolled back
// to does not misread a newer journal.
#[test]
fn a_journal_of_another_format_is_refused() {
    let dir = memory();
    run(dir.path()).end();
    let format = dir.path().join("format");
    assert_eq!(
        std::fs::read_to_string(&format).unwrap(),
        mfdk_replica::journal::FORMAT
    );
    std::fs::write(&format, "mfdk-singleton-journal 1\n").unwrap();
    let refused = start(dir.path(), [1; 32], |_| {}).err().expect("refused");
    assert_eq!(refused.code, mfdk_runtime::exit::REFUSED);
    assert!(
        refused.message.contains("journal format"),
        "{}",
        refused.message
    );
}

/// In a child process: a singleton on the directory [`CHILD`] names. In
/// the `crash` phase it sets the value to 4, then posts the `park` of
/// [`ABORT`], which aborts the process in `reduce` or `derive`; in
/// `crash-process`, the command that sets the [`FATAL`] value `process`
/// aborts on. In the `restart` phase it runs on until
/// the Void let the ticks run on, then starts again without the fault
/// record, from the journal alone. Returns false in the parent.
fn child() -> bool {
    let Some(dir) = std::env::var_os(CHILD) else {
        return false;
    };
    let dir = Path::new(&dir);
    // No core file: the child dies on purpose.
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `none` is a valid rlimit.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) }, 0);
    // A stuck child dies of SIGALRM instead of hanging the case.
    // SAFETY: alarm only schedules the signal.
    unsafe { libc::alarm(180) };
    let mut single = run(dir);
    let phase = std::env::var(PHASE).unwrap();
    if phase.starts_with("crash") {
        let applied = single.set(4);
        assert_eq!(single.params(applied), 4);
        assert_eq!(single.params(applied.max(single.first + 100)), 4);
        let at = std::env::var(ABORT).unwrap();
        match phase.as_str() {
            "crash" => post(
                single.api,
                "park",
                &format!(r#"{{"args": {{"at": {at}}}}}"#),
            ),
            _ => post(
                single.api,
                "set",
                &format!(r#"{{"args": {{"to": {FATAL}}}}}"#),
            ),
        };
        std::thread::sleep(STUCK);
    } else {
        let ran = single.params(single.first + 150);
        assert_eq!(ran, 4, "the Void let ticks run on");
        single.end();
        std::fs::remove_file(dir.join("fault")).unwrap();
        let mut replayed = run(dir);
        let first = replayed.first;
        assert_eq!(replayed.params(first), 4, "the journal holds the Void");
        replayed.end();
    }
    std::process::exit(0);
}

/// Runs case `name` as a child in phase `phase` on `dir`, aborted by the
/// `park` of `at`: the signal it died of, if one killed it, and what it
/// logged.
fn spawn(name: &str, dir: &Path, phase: &str, at: u32) -> (Option<i32>, String) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, dir)
        .env(PHASE, phase)
        .env(ABORT, at.to_string())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let log = String::from_utf8_lossy(&out.stdout).into_owned();
    match out.status.signal() {
        None => assert_eq!(out.status.code(), Some(0), "{phase}: {stderr}"),
        // Shown where the test then fails.
        Some(signal) => eprintln!("{phase}: signal {signal}: {stderr}{log}"),
    }
    (out.status.signal(), log)
}

/// Case `name`: the child dies of the `park` of `at` in `stage`, the
/// record names that call and its one command, and the restart does not
/// die again.
fn crash_and_restart(name: &str, at: u32, stage: Stage) {
    let dir = memory();
    let crashed = spawn(name, dir.path(), "crash", at).0;
    assert_eq!(crashed, Some(libc::SIGABRT));
    let recorded = Record::open(&dir.path().join("fault")).unwrap().1;
    let recorded = recorded.expect("the crash is recorded");
    assert_eq!(recorded.cause, Cause::Signal(libc::SIGABRT));
    let call = recorded.call.expect("in a call");
    assert_eq!((call.stage, call.count), (stage, 1));
    let (restarted, log) = spawn(name, dir.path(), "restart", at);
    assert_eq!(restarted, None, "no crash again");
    assert!(log.contains(r#""event":"fault.record""#), "{log}");
}

// A command whose `reduce` aborts the process is recorded in the fault
// record beside the journal before the process dies. The restart replays
// the journal, halts on the record before the command applies again, and
// journals the fault Void the singleton decides as its own leader: the
// value stays 4, the ticks run on, and a start from the journal alone
// does not apply the command either.
#[test]
fn a_crash_in_reduce_is_recorded_and_the_restart_voids_the_command() {
    if child() {
        return;
    }
    let name = "a_crash_in_reduce_is_recorded_and_the_restart_voids_the_command";
    crash_and_restart(name, 5, Stage::Reduce);
}

// A command that leaves a state whose `derive` aborts the process: the
// record names the tick and the command, the restart halts at that tick
// without deriving there, and the Void restores the state from before
// it, 4, from which the ticks run on.
#[test]
fn a_crash_in_derive_is_recorded_and_the_restart_voids_the_command() {
    if child() {
        return;
    }
    let name = "a_crash_in_derive_is_recorded_and_the_restart_voids_the_command";
    crash_and_restart(name, 6, Stage::Derive);
}

// A tick whose `process` aborts the process is recorded in the fault
// record with the command the tick applied, by the singleton's catch on
// its tick thread. The restart halts that tick and the ticks after it,
// journals the fault Void of the command as its own leader, and the ticks
// run on with the state from before it: the restart does not die again.
#[test]
fn a_crash_in_process_is_recorded_and_the_restart_halts_its_tick() {
    if child() {
        return;
    }
    let name = "a_crash_in_process_is_recorded_and_the_restart_halts_its_tick";
    let dir = memory();
    assert_eq!(
        spawn(name, dir.path(), "crash-process", 0).0,
        Some(libc::SIGABRT)
    );
    let recorded = Record::open(&dir.path().join("fault")).unwrap().1;
    let recorded = recorded.expect("the crash is recorded");
    assert_eq!(recorded.cause, Cause::Signal(libc::SIGABRT));
    let call = recorded.call.expect("in a call");
    assert_eq!((call.stage, call.count), (Stage::Process, 1));
    assert_eq!(
        spawn(name, dir.path(), "restart", 0).0,
        None,
        "no crash again"
    );
}

// The state kept from before each tick that applied commands goes once
// the lane committed the tick: after many applying ticks, nothing older
// than the ticks still to run is kept.
#[test]
fn the_states_kept_for_applying_ticks_go_once_they_are_committed() {
    let dir = memory();
    let mut s = run(dir.path());
    let mut ticks = Vec::new();
    for to in 1..=20 {
        ticks.push((s.set(to), to));
    }
    for (tick, value) in ticks {
        assert_eq!(s.params(tick), value, "tick {tick}");
    }
    // The reducer takes the lane's commit reports on its next turn.
    let deadline = Instant::now() + STUCK;
    let unprocessed = || s.live.timeline().lock().unwrap().unprocessed();
    while let Some(index) = unprocessed() {
        assert!(Instant::now() < deadline, "entry {index} is still kept");
        std::thread::sleep(Duration::from_millis(2));
    }
    s.end();
}

// A tick whose `process` panics runs after the reducer's turns for the
// ticks after it, which run ahead. The state kept from before
// the tick goes only once the lane committed the tick, so it is still
// there when the fault arrives: the singleton voids the command as its
// own leader, and the ticks run on with the state from before it.
#[test]
fn a_fault_in_process_after_the_next_turn_still_voids_the_command() {
    let dir = memory();
    let mut s = run(dir.path());
    let applied = s.set(4);
    assert_eq!(s.params(applied), 4);
    let fault = s.set(PANICS);
    let deadline = Instant::now() + STUCK;
    loop {
        {
            let ran = s.ran.lock().unwrap();
            if let Some(result) = ran.get(&fault) {
                assert_eq!(*result, None, "the faulting tick halted");
                if let Some(value) = ran.range(fault + 1..).find_map(|(_, value)| *value) {
                    assert_eq!(value, 4, "the Void restored the state");
                    break;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "no recovery from fault at {fault}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    s.end();
}

// A singleton that restarts halted on a crash no command caused stays
// halted until the next command, which ends the halt also past the lead cap.
#[test]
fn a_command_ends_a_halt_on_no_command() {
    let dir = memory();
    let (record, _) = Record::open(&dir.path().join("fault")).unwrap();
    let mut armed = record.arm().unwrap();
    let entered = armed.enter(Stage::Process, tai_now(), None, &[]);
    entered.write().unwrap();
    let s = run(dir.path());
    std::thread::sleep(Duration::from_secs(2));
    let ran = s.ran.lock().unwrap().values().any(Option::is_some);
    assert!(!ran, "halted until a command applies");
    let applied = s.set(4);
    let deadline = Instant::now() + STUCK;
    // Under load the tick it applies on can still be a halted one.
    while !(s.ran.lock().unwrap().range(applied..)).any(|(_, v)| *v == Some(4)) {
        assert!(Instant::now() < deadline, "halted since tick {applied}");
        std::thread::sleep(Duration::from_millis(2));
    }
    s.end();
}

// A singleton whose journal held records at its start is on a later
// start, as a replica whose store held records is, and its held lane is
// ready at once; one on an empty journal is on its first start and waits
// for its followed inputs.
#[test]
fn a_journal_with_records_makes_a_later_start() {
    let dir = memory();
    let mut first = run(dir.path());
    assert!(first.first_start, "an empty journal is a first start");
    let applied = first.set(4);
    assert_eq!(first.params(applied), 4);
    assert_eq!(first.params(applied.max(first.first + 60)), 4);
    first.end();
    let again = run(dir.path());
    assert!(
        !again.first_start,
        "a journal with records is a later start"
    );
    again.end();
}

// An immediate command applies within a few ticks of its receipt, at every
// rate and block, and later by the write-ahead alone where the lane writes
// ahead of the clock. The first tick at its apply point runs with it, and
// no tick is left out.
#[test]
fn an_immediate_command_applies_soon_after_its_receipt() {
    let video = |n| (Rate::new(n, 1).unwrap(), 1);
    let audio = (Rate::new(48000, 1).unwrap(), 48);
    let mut slow = Vec::new();
    for (name, (rate, block), margin, ahead) in [
        ("50p", video(50), 0, 0),
        ("50p, 40 ms margin", video(50), 40, 0),
        ("25p", video(25), 0, 0),
        ("1 ms audio", audio, 0, 0),
        ("50p, 40 ms ahead", video(50), 0, 40),
        ("25p, 40 ms ahead", video(25), 0, 40),
        ("1 ms audio, 40 ms ahead", audio, 0, 40),
    ] {
        let dir = memory();
        let (margin, ahead) = (margin * 1_000_000, ahead * 1_000_000);
        let ticks = Ticks {
            rate,
            block,
            ahead,
            margin,
        };
        let mut s = start_serving(dir.path(), [1; 32], |_| {}, (ticks, false))
            .unwrap_or_else(|e| panic!("{}", e.message));
        s.params(s.first);
        let mut took = Vec::new();
        for to in 1..=40 {
            // Spread over the tick.
            std::thread::sleep(Duration::from_micros(to * 7919 % 40_000));
            let received = tai_now();
            let at = s.set_at(to);
            took.push(at.saturating_sub(received));
            assert_eq!(s.params(ticks.schedule().tick_from(at)), to, "{name}");
        }
        took.sort_unstable();
        let ms = |i: usize| took[i] as f64 / 1e6;
        let ran: Vec<u64> = s.ran.lock().unwrap().keys().copied().collect();
        println!(
            "{name}: median {:.1} p95 {:.1} highest {:.1} ms; {} of {} ticks late",
            ms(20),
            ms(38),
            ms(39),
            s.late.lock().unwrap().len(),
            ran.len()
        );
        assert!(ran.windows(2).all(|w| w[1] == w[0] + 1), "{name}: a gap");
        // The reducer leads a block by 20 ms, or a short stall of it would
        // leave blocks without params. A late turn stamps closer, so some
        // commands can take less.
        if block > 1 {
            assert!(took[20] >= 20_000_000 + ahead, "{name}: no lead");
        }
        // Load delays some commands, a longer lead every one.
        if took[4] >= 90_000_000 + ahead {
            slow.push(name);
        }
        s.end();
    }
    assert!(slow.is_empty(), "{slow:?}");
}

// A command scheduled half a second ahead applies at the instant it asks
// for, not later, and one cancelled before then never does.
#[test]
fn a_command_scheduled_half_a_second_ahead_applies_then_or_is_cancelled() {
    let dir = memory();
    let mut s = run(dir.path());
    s.params(s.first);
    // Enables the command.
    s.set(1);
    let api = s.api;
    let schedule = |to: u32| {
        let at = tai_now() + 500_000_000;
        let body = json!({
            "args": {"to": to},
            "activation": {
                "mode": "activate_scheduled_absolute",
                "requested_time": format!("{}:{}", at / 1_000_000_000, at % 1_000_000_000),
            },
        });
        let (status, record) = post(api, "set", &body.to_string());
        assert_eq!(status, 202, "{record}");
        (Harness.first_index_from(rate(), at), record)
    };
    let (tick, _) = schedule(2);
    assert_eq!([tick - 1, tick].map(|k| s.params(k)), [1, 2]);
    let (tick, record) = schedule(3);
    let cancel = format!("/api/v1/commands/{}:cancel", record["id"].as_str().unwrap());
    let (status, record) = request(s.api, "POST", &cancel, "", "");
    assert_eq!((status, &record["status"]), (200, &json!("cancelled")));
    assert_eq!(s.params(tick + 10), 2);
    s.end();
}

// An input that appears, changes its format and goes is each entered for a
// tick soon after it was seen so, one after the other.
#[test]
fn an_input_that_appears_changes_and_goes_is_entered_soon_after() {
    let dir = memory();
    let mut s = run(dir.path());
    s.params(s.first);
    let see = |def: Option<&str>| {
        *s.seen.lock().unwrap() = vec![Seen {
            def: def.map(str::to_owned),
            history_ns: 1_000_000_000,
            readable: def.is_some(),
            route: 0,
            mismatch: None,
        }];
        tai_now()
    };
    let entered =
        |what: &str, seen: u64, at: &dyn Fn(&mfdk_replica::observe::Observed) -> Option<u64>| {
            let deadline = Instant::now() + STUCK;
            loop {
                if let Some(at) = at(s.live.timeline().lock().unwrap().observed()) {
                    let after = at.saturating_sub(seen);
                    assert!(after < 700_000_000, "{what}: {after} ns after it was seen");
                    return at;
                }
                assert!(Instant::now() < deadline, "{what}: not entered");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
    let flow = |def: &'static str| {
        move |o: &mfdk_replica::observe::Observed| {
            let (at, flow) = o.flow.get(&0)?.last()?;
            (flow.definition.as_deref() == Some(def)).then_some(*at)
        }
    };
    let (a, b) = (
        r#"{"id": "a", "format": "b"}"#,
        r#"{"id": "a", "format": "c"}"#,
    );
    let one = entered("the flow", see(Some(a)), &flow(a));
    let two = entered("its new format", see(Some(b)), &flow(b));
    assert!(one < two, "{one} {two}");
    entered("its loss", see(None), &|o| {
        let &(at, live) = o.live.get(&0)?.last()?;
        (!live).then_some(at)
    });
    s.end();
}

// A reducer held up past the lead leaves the ticks due meanwhile uncovered.
// Each still gets its params, in order, once it goes on, a command posted
// meanwhile applies, and later ticks are covered in time again.
#[test]
fn ticks_a_late_reducer_missed_still_get_their_params() {
    let dir = memory();
    let mut s = run(dir.path());
    s.params(s.first);
    s.set(1);
    let held = s.seen.lock().unwrap();
    let from = Harness.first_index_from(rate(), tai_now());
    let at = std::thread::scope(|scope| {
        let sent = scope.spawn(|| s.set(2));
        std::thread::sleep(Duration::from_millis(500));
        drop(held);
        sent.join().unwrap()
    });
    let missed = s
        .late
        .lock()
        .unwrap()
        .iter()
        .filter(|k| **k >= from)
        .count();
    assert!(missed > 0, "no tick was due while the reducer was held up");
    for k in from..at {
        assert_eq!(s.params(k), 1, "tick {k}");
    }
    assert_eq!(s.params(at), 2);
    // Any stall of the runner can leave one late: a second without one.
    let deadline = Instant::now() + STUCK;
    loop {
        let last = s.late.lock().unwrap().last().copied().unwrap();
        if s.ran.lock().unwrap().contains_key(&(last + 50)) {
            break;
        }
        assert!(Instant::now() < deadline, "still late at tick {last}");
        std::thread::sleep(Duration::from_millis(5));
    }
    s.end();
}

// While each sync of the journal takes 300 ms, no tick waits for it. A
// command applies only once it is on disk, commands apply in the order they
// were sent, and one sent again is answered with the first one's record.
#[test]
fn a_slow_journal_delays_a_command_and_no_tick() {
    const SLOW: u64 = 300;
    let (dir, disk) = disk();
    let mut s = run(dir.path());
    s.params(s.first);
    s.set(1);
    let before = s.late.lock().unwrap().len();
    disk.slow.store(SLOW, Ordering::Release);
    let api = s.api;
    let send = |to: u64| {
        let key = format!("idempotency-key: {to}\r\n");
        let body = format!(r#"{{"args": {{"to": {to}}}}}"#);
        let sent = tai_now();
        let (status, record) = request(api, "POST", "/api/v1/commands/set", &body, &key);
        assert_eq!(status, 200, "{record}");
        let at = record["activation"]["activation_time"].as_str().unwrap();
        let at = mfdk_api::activation::parse_time(at).unwrap();
        assert!(at >= sent + SLOW * 1_000_000, "applied before its sync");
        (at, record["id"].clone())
    };
    let sent = std::thread::scope(|scope| {
        let sent = [2, 3, 4, 5].map(|to| {
            let sent = scope.spawn(move || send(to));
            std::thread::sleep(Duration::from_millis(40));
            sent
        });
        sent.map(|s| s.join().unwrap())
    });
    assert!(sent.is_sorted_by_key(|(at, _)| *at), "{sent:?}");
    let last = Harness.first_index_from(rate(), sent[3].0);
    assert_eq!(s.params(last), 5);
    let (_, again) = request(
        api,
        "POST",
        "/api/v1/commands/set",
        r#"{"args": {"to": 2}}"#,
        "idempotency-key: 2\r\n",
    );
    assert_eq!(again["id"], sent[0].1, "{again}");
    assert_eq!(s.params(last + 60), 5, "the repeat applied nothing");
    let applied: Vec<u64> = s.ran.lock().unwrap().values().flatten().copied().collect();
    assert!(applied.is_sorted(), "{applied:?}");
    // A loaded runner can leave a tick late; one sync waited for leaves 15.
    let late = s.late.lock().unwrap().len() - before;
    assert!(late < 5, "{late} ticks late");
    s.end();
}

// A command on air whose stamp a power loss took is not answered yet. The
// restart finds it as received, stamps it anew and keeps it, and so does
// every restart after that. One answered keeps the apply point it was
// answered with.
#[test]
fn a_power_loss_between_a_commands_sync_and_its_stamps_loses_no_command() {
    let (dir, disk) = disk();
    let mut s = run(dir.path());
    s.params(s.first);
    s.set(1);
    disk.slow.store(300, Ordering::Release);
    let api = s.api;
    let sent = std::thread::spawn(move || post(api, "set", r#"{"args": {"to": 7}}"#));
    s.on_air(7);
    let unstamped = after_power_loss(dir.path(), &disk);
    assert!(!sent.is_finished(), "answered before its stamp is on disk");
    let (status, answered) = sent.join().unwrap();
    assert_eq!(status, 200, "{answered}");
    let stamped = after_power_loss(dir.path(), &disk);
    s.end();

    let id = answered["id"].as_str().unwrap();
    let point = |s: &Running| {
        let (status, record) = request(s.api, "GET", &format!("/api/v1/commands/{id}"), "", "");
        assert_eq!(status, 200, "{record}");
        record["activation"]["activation_time"].clone()
    };
    let mut again = run(unstamped.path());
    assert_eq!(again.params(again.first), 1, "without its stamp");
    assert_eq!(again.params(again.first + 60), 7, "stamped anew");
    let anew = point(&again);
    again.end();
    let mut third = run(unstamped.path());
    assert_eq!(third.params(third.first), 7);
    assert_eq!(point(&third), anew, "stamped once");
    third.end();

    let mut kept = run(stamped.path());
    assert_eq!(kept.params(kept.first), 7);
    let was = &answered["activation"]["activation_time"];
    assert_eq!(&point(&kept), was, "the answered apply point");
    kept.end();
}

// A command that killed the process before its stamp reached the disk is
// not stamped again, or each restart would die of it once more. The log of
// the restart names it once.
#[test]
fn a_crash_on_a_command_without_its_stamp_does_not_repeat() {
    if child() {
        return;
    }
    let name = "a_crash_on_a_command_without_its_stamp_does_not_repeat";
    let dir = memory();
    let crashed = spawn(name, dir.path(), "crash", 5).0;
    assert_eq!(crashed, Some(libc::SIGABRT));
    // Cuts off the last frame, a length and that many bytes: the stamp.
    let path = dir.path().join("journal");
    let bytes = std::fs::read(&path).unwrap();
    let (mut at, mut last) = (0, 0);
    while at < bytes.len() {
        last = at;
        at += 4 + u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    }
    std::fs::write(&path, &bytes[..last]).unwrap();
    let dropped = r#""event":"fault.command_dropped""#;
    let (died, log) = spawn(name, dir.path(), "restart", 5);
    assert_eq!(died, None, "died again");
    let mut lines = log.lines().filter(|l| l.contains(dropped));
    let line: Value = serde_json::from_str(lines.next().expect("no line names it")).unwrap();
    assert_eq!(
        (&line["name"], &line["level"]),
        (&json!("park"), &json!("warn"))
    );
    assert_eq!(line["id"].as_str().unwrap().len(), 32);
    assert_eq!(lines.next(), None);
}

// A sync that fails ends the singleton with the journal's error, and the
// command it was for is neither applied nor answered as applied.
#[test]
fn a_full_disk_ends_the_singleton() {
    let (dir, disk) = disk();
    let mut s = run(dir.path());
    s.params(s.first);
    s.set(1);
    disk.full.store(true, Ordering::Release);
    let (status, answer) = http(s.api, "/api/v1/commands/set", r#"{"args": {"to": 2}}"#);
    assert_eq!(status, 503, "{answer}");
    assert_eq!(answer["code"], "not_applied", "{answer}");
    let died = s.thread.take().unwrap().join().unwrap_err();
    let why = died.downcast_ref::<String>().unwrap();
    assert!(why.contains("journal append"), "{why}");
    s.stop.store(true, Ordering::Release);
    s.lane.take().unwrap().join().unwrap();
    assert!(!s.ran.lock().unwrap().values().any(|p| *p == Some(2)));
    disk.full.store(false, Ordering::Release);
    let mut again = run(dir.path());
    assert_eq!(again.params(again.first + 100), 1, "the restart took it");
    again.end();
}

// An activation whose stamp fails to reach the disk is in force already, and
// the restart stamps it again. So IS-05 answers 500, not the 503 on which a
// controller may send it once more and activate twice.
#[test]
fn an_activation_whose_stamp_fails_to_sync_is_not_answered_as_untaken() {
    let (dir, disk) = disk();
    let domain = tempfile::tempdir().unwrap();
    let mut s = run(dir.path());
    let (c, port) = connect(s.path.clone(), domain.path());
    let (status, doc) = s.patched(&c, &port, json!({"master_enable": false}));
    assert_eq!(status, 200, "{doc}");
    disk.slow.store(300, Ordering::Release);
    let now = json!({"activation": {"mode": "activate_immediate"}});
    let answer = std::thread::scope(|scope| {
        let sent = scope.spawn(|| patch(&port, &c, &now, tai_now(), &mut false));
        let deadline = Instant::now() + STUCK;
        while c.state(&port).active.is_none() {
            assert!(Instant::now() < deadline, "not in force");
            std::thread::sleep(Duration::from_millis(1));
        }
        disk.full.store(true, Ordering::Release);
        sent.join().unwrap()
    });
    assert_eq!(answer.unwrap_err().0, 500);
    s.thread.take().unwrap().join().unwrap_err();
    s.stop.store(true, Ordering::Release);
    s.lane.take().unwrap().join().unwrap();
    disk.full.store(false, Ordering::Release);
    disk.slow.store(0, Ordering::Release);
    let mut again = run(dir.path());
    again.params(again.first + 100);
    let (c, port) = connect(again.path.clone(), domain.path());
    assert!(c.state(&port).active.is_some(), "not stamped again");
    again.end();
}

// Each sync takes 1.2 s, so the stamp of a command on air is not on disk
// when its 2 s are over. It is not answered as accepted then, as a power
// loss could still move it. Sent again under its key it is answered with
// the first copy's apply point, which a power loss keeps.
#[test]
fn a_command_is_answered_as_accepted_only_once_its_stamp_is_on_disk() {
    let (dir, disk) = disk();
    let mut s = run(dir.path());
    s.params(s.first);
    s.set(1);
    disk.slow.store(1200, Ordering::Release);
    let send = |api| {
        let path = "/api/v1/commands/set";
        request(
            api,
            "POST",
            path,
            r#"{"args": {"to": 7}}"#,
            "idempotency-key: k\r\n",
        )
    };
    let (status, answer) = send(s.api);
    assert_eq!(status, 503, "{answer}");
    assert_eq!(
        (&answer["code"], &answer["retryable"]),
        (&json!("not_applied"), &json!(true))
    );
    s.on_air(7);
    disk.slow.store(0, Ordering::Release);
    let (status, answer) = send(s.api);
    assert_eq!(status, 200, "{answer}");
    let left = after_power_loss(dir.path(), &disk);
    s.end();
    let again = run(left.path());
    let path = format!("/api/v1/commands/{}", answer["id"].as_str().unwrap());
    let (status, kept) = request(again.api, "GET", &path, "", "");
    assert_eq!(status, 200, "{kept}");
    let point = |r: &Value| r["activation"]["activation_time"].clone();
    assert_eq!(point(&kept), point(&answer));
    again.end();
}

// A clean stop leaves no command without a stamp to the next start, which
// could be hours away.
#[test]
fn a_stop_drops_a_command_without_a_stamp() {
    let (dir, disk) = disk();
    let mut s = run(dir.path());
    s.params(s.first);
    s.set(1);
    disk.slow.store(400, Ordering::Release);
    let api = s.api;
    let sent =
        std::thread::spawn(move || http(api, "/api/v1/commands/set", r#"{"args": {"to": 7}}"#));
    std::thread::sleep(Duration::from_millis(150));
    s.end();
    // The connection can close without an answer, on which `http` panics.
    if let Ok((status, answer)) = sent.join() {
        assert_eq!(status, 503, "{answer}");
    }
    disk.slow.store(0, Ordering::Release);
    let mut again = run(dir.path());
    assert_eq!(again.params(again.first + 100), 1);
    again.end();
}

// So does a stop in the start hold, of a command a crash left without a
// stamp.
#[test]
fn a_stop_in_the_hold_drops_a_command_a_crash_left_without_a_stamp() {
    let (dir, disk) = disk();
    let mut s = run(dir.path());
    s.params(s.first);
    s.set(1);
    disk.slow.store(300, Ordering::Release);
    let api = s.api;
    let sent = std::thread::spawn(move || post(api, "set", r#"{"args": {"to": 7}}"#));
    s.on_air(7);
    let left = after_power_loss(dir.path(), &disk);
    sent.join().unwrap();
    s.end();
    let stopped = std::panic::catch_unwind(|| {
        let _ = start(left.path(), [1; 32], |_| panic!("stopped in the hold"));
    });
    assert!(stopped.is_err());
    let mut later = run(left.path());
    assert_eq!(later.params(later.first + 100), 1);
    later.end();
}
