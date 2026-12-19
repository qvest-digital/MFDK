//! A singleton takes commands through its journal: it stamps and applies
//! a REST command at its tick, and a restart on the same directory
//! replays the command.

mod common;

use std::io::{Read, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use common::function::{Config, Counter};
use common::{STUCK, TIMING, descriptor};
use mfdk_describe::describe::Domain;
use mfdk_replica::exchange::tai_now;
use mfdk_rt::params::{Take, Taker, feed};
use mfdk_rt::schedule::{Profile, Schedule, Timing};
use mfdk_runtime::arrivals::Seen;
use mfdk_runtime::reducer::{self, Reducer};
use mfdk_runtime::replica::api::Fixed;
use mfdk_runtime::single::{Single, Start};
use mfdk_time::{Harness, IndexMath, Rate};
use serde_json::{Value, json};

const CONFIG: Config = Config { level: 0 };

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

// A journal of another booking's config is refused, exit 78, before
// anything of it is replayed.
#[test]
fn a_journal_of_another_config_hash_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    run(dir.path()).end();
    let refused = start(dir.path(), [2; 32]).err().expect("refused");
    assert_eq!(refused.code, mfdk_runtime::exit::REFUSED);
}
