//! A singleton takes commands through its journal: it stamps and applies
//! a REST command at its tick, and a restart on the same directory
//! replays the command. A fatal signal in `reduce` is a child process
//! that dies of it, restarted on the same directory.

mod common;

use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use common::function::{Config, Counter};
use common::{STUCK, TIMING, descriptor};
use mfdk_describe::describe::Domain;
use mfdk_replica::exchange::tai_now;
use mfdk_rt::fault::{Cause, Record, Stage};
use mfdk_rt::params::{Take, Taker, feed};
use mfdk_rt::schedule::{Profile, Schedule, Timing};
use mfdk_runtime::arrivals::Seen;
use mfdk_runtime::reducer::{self, Reducer};
use mfdk_runtime::replica::api::Fixed;
use mfdk_runtime::single::{Single, Start};
use mfdk_time::{Harness, IndexMath, Rate};
use serde_json::{Value, json};

const CONFIG: Config = Config { level: 0 };
/// Set in a child process to the directory it runs on.
const CHILD: &str = "MFDK_SINGLE_CHILD";
/// Set in a child process to `crash` or `restart`.
const PHASE: &str = "MFDK_SINGLE_PHASE";

fn rate() -> Rate {
    Rate::new(50, 1).unwrap()
}

fn http(addr: std::net::SocketAddr, path: &str, body: &str) -> (u16, Value) {
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(STUCK)).unwrap();
    let request = format!(
        "POST {path} HTTP/1.1\r\nhost: api\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let status = response[9..12].parse().unwrap();
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

/// A singleton on `dir` serving its API, with its tick loop running from
/// now, until `stop`.
struct Running {
    api: std::net::SocketAddr,
    taker: Taker<u64>,
    stop: &'static AtomicBool,
    thread: Option<std::thread::JoinHandle<()>>,
    first: u64,
}

fn run(dir: &std::path::Path) -> Running {
    start(dir, [1; 32]).unwrap_or_else(|e| panic!("{}", e.message))
}

fn start(dir: &std::path::Path, hash: [u8; 32]) -> Result<Running, mfdk_runtime::exit::Exit> {
    let descriptor = Box::leak(Box::new(descriptor("stateless")));
    let var = |name: &str| {
        Some(match name {
            "MFDK_STORE" => dir.display().to_string(),
            "MFDK_API_LISTEN" => "127.0.0.1:0".into(),
            _ => return None,
        })
    };
    let start = Start {
        descriptor,
        timing: mfdk_replica::contact::Timing {
            w: 0,
            g: 0,
            d: 0,
            ..TIMING
        },
        tick_rate: rate(),
        tau: 20_000_000,
        config_hash: hash,
        followed: Vec::new(),
        // Every request to the command API is the operator's.
        authenticate: std::sync::Arc::new(|_: &mfdk_api::HeaderMap| {
            Some(mfdk_replica::entry::Principal {
                roles: vec!["operator".into()],
                ..Default::default()
            })
        }),
        fixed: Fixed {
            config: json!({"level": 0}),
            inputs: Vec::new(),
            outputs: vec!["out".into()],
        },
    };
    let single = Single::start(start, var)?;
    let api = single.api.unwrap();
    let timing = Timing {
        margin: 0,
        hold: 0,
        window: 0,
        compute: 0,
        jitter: 0,
    };
    let schedule = Schedule::new(Harness, rate(), 1, 1, false, Profile::Singleton, timing).unwrap();
    let first = Harness.first_index_from(rate(), tai_now() + 200_000_000);
    let (feeder, taker) = feed();
    let at = (1 << 20, Domain::new("tick"), rate(), 1);
    let reducer = Reducer::<Counter>::new(
        &single.commands.timeline().lock().unwrap(),
        &CONFIG,
        at,
        &Harness,
        (feeder, mfdk_rt::ring::ring(1).0),
    )
    .unwrap();
    let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
    let thread = std::thread::spawn(move || {
        let seen = Mutex::new(Vec::<Seen>::new());
        let margin = AtomicU64::new(schedule.timing().margin);
        let ticks = (&schedule, first, &margin);
        let run = reducer::run_single(reducer, single, &seen, ticks, tai_now, stop);
        run.unwrap();
    });
    Ok(Running {
        api,
        taker,
        stop,
        thread: Some(thread),
        first,
    })
}

impl Running {
    /// The params of tick `k`, once the thread covers it.
    fn params(&mut self, k: u64) -> u64 {
        let deadline = Instant::now() + STUCK;
        loop {
            match self.taker.take(k) {
                Take::Params(p) => return *p,
                Take::Halted => panic!("tick {k} halted"),
                Take::Uncovered => {}
            }
            assert!(Instant::now() < deadline, "tick {k} not covered");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn end(mut self) {
        self.stop.store(true, Ordering::Release);
        self.thread.take().unwrap().join().unwrap();
    }
}

// A command posted to the singleton's API is stamped, entered in its
// journal, applied at its tick and answered applied. A singleton started
// again on the same directory replays it: its first tick runs with the
// params the command made.
#[test]
fn a_singleton_applies_a_rest_command_and_keeps_it_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = run(dir.path());
    let deadline = Instant::now() + STUCK;
    // Until the leader enabled the command's digest the API answers 409.
    let (status, record) = loop {
        let (status, body) = http(first.api, "/api/v1/commands/set", r#"{"args": {"to": 5}}"#);
        if status != 409 && status != 503 {
            break (status, body);
        }
        assert!(Instant::now() < deadline, "{status} {body}");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status, 200, "{record}");
    assert_eq!(record["status"], "applied", "{record}");
    assert_eq!(first.params(first.first), 0, "the first tick precedes it");
    let after = first.first + 100;
    assert_eq!(first.params(after), 5);
    first.end();
    assert!(dir.path().join("journal").metadata().unwrap().len() > 0);

    let mut again = run(dir.path());
    assert_eq!(again.params(again.first), 5);
    again.end();
}

/// Posts `body` to the command `name` until the leader enabled its digest,
/// and returns the status and record it answers.
fn post(api: std::net::SocketAddr, name: &str, body: &str) -> (u16, Value) {
    let deadline = Instant::now() + STUCK;
    loop {
        let (status, record) = http(api, &format!("/api/v1/commands/{name}"), body);
        if status != 409 && status != 503 {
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
    let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
    // Three entries short of a compaction: the first turn's entry that
    // enables the commands, then set, then park, whose write compacts
    // before it applies.
    let (mut journal, _) = mfdk_replica::journal::Journal::open(dir.path()).unwrap();
    let body = Body::Commands(Vec::new());
    let empty = (Entry {
        e_ns: 0,
        floor_ns: 0,
        body,
    })
    .encode()
    .unwrap();
    for _ in 0..mfdk_replica::store::SNAPSHOT_ENTRIES - 3 {
        journal.append(&empty).unwrap();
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

// A journal of another booking's config is refused, exit 78, before
// anything of it is replayed.
#[test]
fn a_journal_of_another_config_hash_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    run(dir.path()).end();
    let refused = start(dir.path(), [2; 32]).err().expect("refused");
    assert_eq!(refused.code, mfdk_runtime::exit::REFUSED);
}

/// In a child process: a singleton on the directory [`CHILD`] names. In
/// the `crash` phase it sets the value to 4, then posts the command whose
/// `reduce` aborts the process. In the `restart` phase it runs on until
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
    if std::env::var(PHASE).unwrap() == "crash" {
        assert_eq!(post(single.api, "set", r#"{"args": {"to": 4}}"#).0, 200);
        assert_eq!(single.params(single.first + 100), 4);
        post(single.api, "park", r#"{"args": {"at": 5}}"#);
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

/// Runs case `name` as a child in phase `phase` on `dir`: the signal it
/// died of, if one killed it.
fn spawn(name: &str, dir: &Path, phase: &str) -> Option<i32> {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, dir)
        .env(PHASE, phase)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.signal().is_none() {
        assert_eq!(out.status.code(), Some(0), "{phase}: {stderr}");
    }
    out.status.signal()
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
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(spawn(name, dir.path(), "crash"), Some(libc::SIGABRT));
    let recorded = Record::open(&dir.path().join("fault")).unwrap().1;
    let recorded = recorded.expect("the crash is recorded");
    assert_eq!(recorded.cause, Cause::Signal(libc::SIGABRT));
    let call = recorded.call.expect("in a call");
    assert_eq!((call.stage, call.count), (Stage::Reduce, 1));
    assert_eq!(spawn(name, dir.path(), "restart"), None, "no crash again");
}
