//! The gain's binary as pods run it, on a configured input family of three
//! members: each member on the output channel of its place in byte-wise
//! order, as a singleton, as lockstep N and as two engines and a witness,
//! every engine of a set writing the same samples.

#[path = "../../timecode/tests/process/mod.rs"]
mod process;

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mfdk::{ApplyCtx, Component, Describe, Outcome, Read, Reject, Tick};
use mfdk_example_gain::{AUDIO_IN, Gain};
use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::{Essence, FlowDef, Format};
use mfdk_mxl::member_flow_id;
use mfdk_time::{IndexMath, Mxl, Rate};
use mxl_sys::{LIBMXL_PATH, Libmxl};
use process::{Booking, Engines, Restarting, Set, lines, ops_read, preload, wait_for};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mfdk-example-gain")
}
const DIR: &str = env!("CARGO_MANIFEST_DIR");
const FLOW: &str = "8e0f3c52-6a1d-4b7e-9c24-5d8a1f3e6b90";
const PORT: &str = "audio-out";
const NAME: &str = "gain";

/// The configured members as io.json lists them, not in byte-wise order, with
/// each one's flow and the constant its flow carries.
const MEMBERS: [(&str, &str, f32); 3] = [
    ("audio-in-02", "2b7d9e41-0c3a-4f6b-8e15-7a9c2d4f6e83", 0.75),
    ("audio-in-00", "5c1e8a37-9d2f-4b60-a7c3-1e4f6b8d0a29", 0.25),
    ("audio-in-01", "a4f62d18-3b9c-4e7a-8150-6c2e9f1d3b74", 0.5),
];

/// Each output channel's constant: member `n` by byte-wise name on
/// channel `n`.
const CHANNELS: [f32; 3] = [0.25, 0.5, 0.75];

/// How long a test waits for a process before it fails.
const STUCK: Duration = Duration::from_secs(120);

fn rate() -> Rate {
    Rate::new(48_000, 1).unwrap()
}

/// io.json configuring the members and the output, and parameters.json with
/// three channels, a block of 960 samples and `redundancy`.
fn configure(b: &mut Booking, redundancy: &str) {
    let inputs = MEMBERS.map(|(port, id, _)| {
        format!(r#"{{"direction":"Input","port":"{port}","type":"MxlFlow","id":"{id}"}}"#)
    });
    let output =
        format!(r#"{{"direction":"Output","port":"{PORT}","type":"MxlFlow","id":"{FLOW}"}}"#);
    b.write("io.json", &format!("[{},{output}]", inputs.join(",")));
    // 20 ms blocks keep passing independent of the host's scheduling; the
    // harness test covers block independence at 48 and 960.
    b.write(
        "parameters.json",
        &format!(r#"{{"channels":3,"block":960,"redundancy":{redundancy}}}"#),
    );
}

/// Writes sources' flows in the domain at `dir`, each its constant on
/// every sample, a few milliseconds ahead of the clock until dropped.
struct Sources {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Sources {
    /// Each member's flow, which names no lateness.
    fn start(dir: &Path) -> Sources {
        Sources::of(dir, MEMBERS.map(|(_, id, value)| (id, value, None, false)))
    }

    /// Flows of an id, a constant, a write lateness and an ordered merge.
    fn of(dir: &Path, flows: [(&'static str, f32, Option<i64>, bool); 3]) -> Sources {
        let stop = Arc::new(AtomicBool::new(false));
        let dir = dir.to_owned();
        let stopped = stop.clone();
        let thread = thread::spawn(move || {
            // SAFETY: the path holds the domain runtime's libmxl.
            let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
            let domain = Domain::open(&libmxl, &dir).unwrap();
            let mut writers: Vec<_> = flows
                .iter()
                .map(|(id, value, lateness, ordered_merge)| {
                    let def = FlowDef {
                        id: (*id).into(),
                        label: (*id).into(),
                        group_hint: format!("source:{id}"),
                        lateness: lateness.map(|w| (w, 0)),
                        its_shift: Vec::new(),
                        ordered_merge: *ordered_merge,
                        rate: rate(),
                        essence: Essence::Audio { channels: 1 },
                    };
                    (domain.sample_writer(&def).unwrap(), value.to_le_bytes())
                })
                .collect();
            let mxl = Mxl::new(&libmxl);
            let mut next = mxl.index_at(rate(), mxl.now());
            while !stopped.load(Ordering::Relaxed) {
                let ahead = mxl.index_at(rate(), mxl.now()) + 480;
                for (writer, value) in &mut writers {
                    // After a stall of the host only what one write holds;
                    // the outputs are checked at a recent block.
                    let from = next.max(ahead - writer.longest());
                    let mut samples = writer.open(from..ahead).unwrap();
                    for part in samples.channel(0) {
                        part.as_chunks_mut::<4>().0.fill(*value);
                    }
                    samples.commit().unwrap();
                }
                next = ahead;
                thread::sleep(Duration::from_millis(2));
            }
        });
        Sources {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Sources {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let failed = self.thread.take().is_some_and(|t| t.join().is_err());
        if failed && !thread::panicking() {
            panic!("a source failed");
        }
    }
}

/// Waits until every flow of `flows` in the domain at `dir` holds the
/// member constants on its channels over the same recent block, calling
/// `tend` on each round, and panics after [`STUCK`]. An engine that has
/// not opened an input yet writes silence on its channel, so the flows
/// may differ until each engine has.
fn members_on_their_channels(dir: &Path, flows: &[String], tend: &mut dyn FnMut()) {
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, dir).unwrap();
    let deadline = Instant::now() + STUCK;
    let mut seen = String::new();
    loop {
        assert!(Instant::now() < deadline, "the outputs read {seen}");
        thread::sleep(Duration::from_millis(20));
        tend();
        // An engine started again writes its member flow anew, so the
        // readers are opened on each round.
        let Ok(readers) = flows
            .iter()
            .map(|f| domain.reader(f, Format::Audio, rate()))
            .collect::<Result<Vec<_>, _>>()
        else {
            continue;
        };
        let Some(head) = readers.iter().map(|r| r.head().ok()).min().flatten() else {
            continue;
        };
        let block = head.saturating_sub(48)..head;
        let read: Option<Vec<Vec<Vec<f32>>>> = readers
            .iter()
            .map(|r| {
                let view = r.samples(block.clone()).ok()?;
                let channel = |c| {
                    let [a, b] = view.channel(c);
                    let bytes = a.iter().chain(b).copied().collect::<Vec<u8>>();
                    let floats = bytes.as_chunks::<4>().0.iter();
                    floats.map(|x| f32::from_le_bytes(*x)).collect()
                };
                Some((0..view.channels()).map(channel).collect())
            })
            .collect();
        let Some(read) = read else { continue };
        let want: Vec<Vec<f32>> = CHANNELS.iter().map(|&v| vec![v; 48]).collect();
        if read.iter().all(|r| *r == want) {
            return;
        }
        let firsts = read
            .iter()
            .map(|r| r.iter().map(|c| c[0]).collect::<Vec<_>>());
        seen = format!("{:?} at {block:?}", firsts.collect::<Vec<_>>());
    }
}

/// Connects the receiver of `port` to `flow` at once, on the Node at `nmos`.
fn connect(nmos: &str, port: &str, flow: &str) -> (u16, String) {
    let (_, receivers) = process::request("GET", nmos, "/x-nmos/node/v1.3/receivers/", "").unwrap();
    let receivers: serde_json::Value = serde_json::from_str(&receivers).unwrap();
    let of_port = |r: &&serde_json::Value| r["label"].as_str().unwrap().ends_with(port);
    let receiver = receivers.as_array().unwrap().iter().find(of_port);
    let id = receiver.unwrap()["id"].as_str().unwrap();
    let staged = format!("/x-nmos/connection/v1.2/single/receivers/{id}/staged");
    let body = format!(
        r#"{{"master_enable":true,"transport_params":[{{"mxl_flow_id":"{flow}"}}],"activation":{{"mode":"activate_immediate"}}}}"#
    );
    process::request("PATCH", nmos, &staged, &body).unwrap()
}

/// Holds each lookup by name of a flow that is not there for up to 5 s, as a
/// mount may, and appends the path to the file HELD.
const SLOW: &str = r#"
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>
static int there(const char *flow) {
  return syscall(SYS_faccessat, AT_FDCWD, flow, F_OK) == 0;
}
static void hold(const char *path) {
  const char *end = path ? strstr(path, ".mxl-flow") : 0;
  if (!end) return;
  char flow[4096];
  size_t n = end - path + strlen(".mxl-flow");
  if (n >= sizeof flow) return;
  memcpy(flow, path, n);
  flow[n] = 0;
  int before = errno;
  if (!there(flow)) {
    int fd = syscall(SYS_openat, AT_FDCWD, "HELD", O_WRONLY | O_CREAT | O_APPEND, 0600);
    dprintf(fd, "%s\n", flow);
    close(fd);
    for (int i = 0; i < 500 && !there(flow); i++) usleep(10000);
  }
  errno = before;
}
#define REAL(name) __typeof__(&name) real = (__typeof__(&name))dlsym(RTLD_NEXT, #name)
FILE *fopen(const char *p, const char *m) { REAL(fopen); hold(p); return real(p, m); }
FILE *fopen64(const char *p, const char *m) { REAL(fopen64); hold(p); return real(p, m); }
int stat(const char *restrict p, struct stat *restrict s) { REAL(stat); hold(p); return real(p, s); }
int stat64(const char *restrict p, struct stat64 *restrict s) { REAL(stat64); hold(p); return real(p, s); }
int statx(int d, const char *restrict p, int f, unsigned m, struct statx *restrict s) {
  REAL(statx); hold(p); return real(d, p, f, m, s);
}
#define MODE va_list a; va_start(a, f); mode_t m = va_arg(a, mode_t); va_end(a)
int open(const char *p, int f, ...) { MODE; REAL(open); hold(p); return real(p, f, m); }
int open64(const char *p, int f, ...) { MODE; REAL(open64); hold(p); return real(p, f, m); }
"#;

// A mount can hold the lookup of an absent flow for longer than the
// supervisor's heartbeat may stand still. The first start waits its 120 s
// for the inputs all the same, live throughout, and has each flow looked up
// by name meanwhile, as the mount may bring it only then. A connection to
// an absent flow is answered without waiting for such a lookup to end, and
// the sources are read once they come.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_first_start_stays_live_while_lookups_of_absent_flows_are_held() {
    thread::scope(|s| {
        for absent in [1, 3] {
            s.spawn(move || waits_live(absent));
        }
    });
}

/// Starts a singleton with `absent` inputs, none of whose flows is there.
fn waits_live(absent: usize) {
    let name = format!("absent-{absent}");
    let mut b = Booking::new(&name);
    configure(&mut b, r#"{"enabled":false,"witness":false}"#);
    let io = fs::read_to_string(b.dir.join("config/io.json")).unwrap();
    let mut io: Vec<serde_json::Value> = serde_json::from_str(&io).unwrap();
    io.drain(absent..MEMBERS.len());
    b.write("io.json", &serde_json::to_string(&io).unwrap());
    let nmos = process::free();
    b.set("MFDK_NMOS_LISTEN", &nmos);
    b.set("MFDK_API_LISTEN", "127.0.0.1:0");
    b.set("MFDK_AUTH_MODE", "off");
    let held = b.dir.join("held");
    let slow = SLOW.replace("HELD", held.to_str().unwrap());
    preload(&name, &slow, std::slice::from_mut(&mut b));
    let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
    let started = Instant::now();
    let rest = lines(&mut child);
    let mut engines = Engines(vec![(child, rest)]);
    let said = &engines.0[0].1;
    let ops = loop {
        let line = said.recv_timeout(STUCK).unwrap();
        if let Some(ops) = line.strip_prefix("mfdk: ops listener on ") {
            break ops.to_owned();
        }
    };
    let (mut dead, mut asked) = (Vec::new(), None);
    while process::ops_code(&ops, "/readyz") != Some(200) {
        let at = started.elapsed();
        assert!(at < STUCK + Duration::from_secs(30), "not ready");
        if process::ops_code(&ops, "/livez") != Some(200) {
            dead.push(at.as_secs());
        }
        if at > Duration::from_secs(60) && asked.is_none() {
            asked = Some(fs::read_to_string(&held).unwrap_or_default());
        }
        thread::sleep(Duration::from_millis(50));
    }
    let ready = started.elapsed();
    dead.dedup();
    assert!(
        dead.is_empty(),
        "{absent} absent: not live at s {dead:?}, ready after {ready:?}"
    );
    assert!(ready >= Duration::from_secs(119), "ready after {ready:?}");
    let asked = asked.unwrap_or_default();
    for (_, id, _) in &MEMBERS[..absent] {
        assert!(asked.contains(id), "{id} was not looked up:\n{asked}");
    }

    let gone = "00000000-0000-4000-8000-000000000001";
    let sent = Instant::now();
    let (status, answer) = connect(&nmos, MEMBERS[0].0, gone);
    let took = sent.elapsed();
    assert_eq!(status, 200, "{answer}");
    assert!(took < Duration::from_secs(4), "answered after {took:?}");
    let (status, answer) = connect(&nmos, MEMBERS[0].0, MEMBERS[0].1);
    assert_eq!(status, 200, "{answer}");
    eprintln!("{absent} absent: ready after {ready:?}, connected after {took:?}");
    if absent == MEMBERS.len() {
        let _sources = Sources::start(&b.dir.join("mxl"));
        members_on_their_channels(&b.dir.join("mxl"), &[FLOW.to_string()], &mut || {});
    }
    engines.end();
}

#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_singleton_puts_each_member_on_the_channel_of_its_place() {
    let mut b = Booking::new("members");
    configure(&mut b, r#"{"enabled":false,"witness":false}"#);
    let nmos = process::free();
    b.set("MFDK_NMOS_LISTEN", &nmos);
    b.set("MFDK_API_LISTEN", "127.0.0.1:0");
    b.set("MFDK_AUTH_MODE", "off");
    let _sources = Sources::start(&b.dir.join("mxl"));
    let mut command = b.command();
    // Every memory lock is refused, so what an input opens is not locked.
    // SAFETY: both calls are async-signal-safe and read their arguments.
    unsafe {
        command.pre_exec(|| {
            let none = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            const CAP_IPC_LOCK: libc::c_ulong = 14;
            libc::prctl(libc::PR_CAPBSET_DROP, CAP_IPC_LOCK, 0, 0, 0);
            match libc::setrlimit(libc::RLIMIT_MEMLOCK, &none) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        });
    }
    let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
    let rest = lines(&mut child);
    let said = wait_for(&rest, "mfdk: ready");
    let off = "mfdk: sign-in is off: every request is the admin's";
    assert!(said.lines().any(|l| l == off), "{said}");
    let refused = |l: &str| l.starts_with("mfdk: ") && l.contains("mlock: degraded: ");
    assert!(said.lines().any(refused), "{said}");
    let mut engines = Engines(vec![(child, rest)]);
    members_on_their_channels(&b.dir.join("mxl"), &[FLOW.to_string()], &mut || {});
    let mut lines = said.lines();
    let ops = lines.find_map(|l| l.strip_prefix("mfdk: ops listener on "));
    let read = |name: &str| process::series(ops.unwrap(), name);
    // The status is published every 100 ms, the first time perhaps before
    // the inputs' flows were opened.
    let settles = |name: &str, want: f64| {
        let deadline = Instant::now() + STUCK;
        loop {
            let page = process::ops_get(ops.unwrap(), "/metrics");
            let mut lines = page.lines();
            let found = lines.find_map(|l| l.strip_prefix(name)?.strip_prefix(' '));
            if found.is_some_and(|v| v.parse() == Ok(want)) {
                break;
            }
            assert!(Instant::now() < deadline, "no {name} {want} in:\n{page}");
            thread::sleep(Duration::from_millis(20));
        }
    };
    for (port, id, _) in MEMBERS {
        let domain = process::DOMAIN;
        let info =
            format!("mfdk_input_info{{input=\"{port}\",flow_id=\"{id}\",domain=\"{domain}\"}}");
        assert_eq!(read(&info), 1.0);
        let offset = format!("mfdk_input_offset_seconds{{input=\"{port}\"}}");
        settles(&offset, 0.0);
        // The flow its source writes names no lateness.
        let source = format!("mfdk_input_floor_source{{input=\"{port}\",source=\"untagged\"}}");
        settles(&source, 1.0);
    }
    assert!(read("mfdk_rt_unlocked_buffers_total") > 0.0);
    let info = format!(
        "mfdk_output_info{{output=\"{PORT}\",member_flow_id=\"{FLOW}\",output_flow_id=\"{FLOW}\",\
         identity=\"L3\",preference=\"\"}}"
    );
    assert_eq!(read(&info), 1.0);
    // Nothing merges a singleton's flow, though this output's would be
    // merged in order.
    let def = b.dir.join(format!("mxl/{FLOW}.mxl-flow/flow_def.json"));
    let def = std::fs::read_to_string(def).unwrap();
    assert!(!mfdk_mxl::flow::ordered_merge(&def), "{def}");

    // An input connected to another flow names that one alone.
    let ((port, was, _), (_, now, _)) = (MEMBERS[1], MEMBERS[0]);
    let (status, answer) = connect(&nmos, port, now);
    assert_eq!(status, 200, "{answer}");
    let info = |flow: &str| format!("mfdk_input_info{{input=\"{port}\",flow_id=\"{flow}\"");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let page = process::ops_get(ops.unwrap(), "/metrics");
        if page.contains(&info(now)) {
            assert!(!page.contains(&info(was)), "{page}");
            break;
        }
        assert!(Instant::now() < deadline, "{page}");
        thread::sleep(Duration::from_millis(50));
    }
    engines.end();
}

/// A singleton that reads the members from sources that say they write
/// 50 ms ahead, so its start asks for no margin, with a raise allowance of
/// 1 ms: its configuration, Node API, sources, operations API and process.
fn early_singleton(name: &str) -> (Booking, String, Sources, String, Engines) {
    let mut b = Booking::new(name);
    configure(&mut b, r#"{"enabled":false,"witness":false}"#);
    let nmos = process::free();
    b.set("MFDK_NMOS_LISTEN", &nmos);
    b.set("MFDK_API_LISTEN", "127.0.0.1:0");
    b.set("MFDK_AUTH_MODE", "off");
    let sources = Sources::of(&b.dir.join("mxl"), written(-50_000_000));
    let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
    let rest = lines(&mut child);
    let said = wait_for(&rest, "mfdk: ready");
    let mut said = said.lines();
    let ops = said.find_map(|l| l.strip_prefix("mfdk: ops listener on "));
    let ops = ops.unwrap().to_owned();
    (b, nmos, sources, ops, Engines(vec![(child, rest)]))
}

/// The members' flows, tagged with the write lateness `w`.
fn written(w: i64) -> [(&'static str, f32, Option<i64>, bool); 3] {
    MEMBERS.map(|(_, id, value)| (id, value, Some(w), false))
}

/// The metrics page at `ops` once `line` holds for one of its lines.
fn page_with(ops: &str, line: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + STUCK;
    loop {
        let page = process::ops_get(ops, "/metrics");
        if page.lines().any(&line) {
            return page;
        }
        assert!(Instant::now() < deadline, "not in:\n{page}");
        thread::sleep(Duration::from_millis(50));
    }
}

const CAPPED: &str = "mfdk_replica_raise_capped{field=\"margin_ceiling\"}";

// Opening flows whose tag needs no margin asks for none: the default floor
// of 12 ms, far past the raise allowance, is for a flow without the tag. The
// flow's definition counts the allowance in from the start, and the Node API
// gives the margin in force, that much less.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_singleton_opens_tagged_inputs_at_the_margin_of_its_start() {
    let (b, nmos, _sources, ops, mut engines) = early_singleton("margin");
    // An input's tick is reported after its open.
    let ticked = |l: &str| l.starts_with("mfdk_input_ticks_total{") && !l.ends_with(" 0");
    let page = page_with(&ops, ticked);
    assert!(page.contains(&format!("\n{CAPPED} 0\n")), "{page}");
    let lateness = |flow: &serde_json::Value| -> i64 {
        let tag = &flow["tags"]["urn:x-mfdk:write-lateness-ns"][0];
        tag.as_str().unwrap().parse().unwrap()
    };
    let def = b.dir.join(format!("mxl/{FLOW}.mxl-flow/flow_def.json"));
    let def = std::fs::read_to_string(def).unwrap();
    let published = lateness(&serde_json::from_str(&def).unwrap());
    let path = "/x-nmos/node/v1.3/flows/";
    let (_, flows) = process::request("GET", &nmos, path, "").unwrap();
    let flows: serde_json::Value = serde_json::from_str(&flows).unwrap();
    assert_eq!(published - lateness(&flows[0]), 1_000_000);
    engines.end();
}

// Sources created again under the same ids now say that they write 40 ms
// late. The margin that takes is far past the raise allowance of 1 ms, so
// the instance cannot read them in time for good, and says so.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_singleton_reports_a_tagged_input_past_its_allowance() {
    let (b, _, sources, ops, mut engines) = early_singleton("past");
    let page = process::ops_get(&ops, "/metrics");
    assert!(page.contains(&format!("\n{CAPPED} 0\n")), "{page}");
    drop(sources);
    let dir = b.dir.join("mxl");
    for (_, id, _) in MEMBERS {
        let _ = std::fs::remove_dir_all(dir.join(format!("{id}.mxl-flow")));
    }
    let _sources = Sources::of(&dir, written(40_000_000));
    let page = page_with(&ops, |l| l == format!("{CAPPED} 1"));
    let refused = "mfdk_replica_raise_refused_total{field=\"margin_ceiling\"} 1";
    assert!(page.lines().any(|l| l == refused), "{page}");
    engines.end();
}

// A flow of another format in the place of an input's is not opened, and the
// function says so.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn an_input_flow_of_another_format_is_told() {
    let mut b = Booking::new("other-format");
    configure(&mut b, r#"{"enabled":false,"witness":false}"#);
    let dir = b.dir.join("mxl");
    let sources = Sources::start(&dir);
    let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
    let rest = lines(&mut child);
    wait_for(&rest, "mfdk: ready");
    let engines = Engines(vec![(child, rest)]);
    drop(sources);
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let def = FlowDef {
        id: MEMBERS[0].1.into(),
        label: "data".into(),
        group_hint: "source:data".into(),
        lateness: None,
        its_shift: Vec::new(),
        ordered_merge: false,
        rate: Rate::new(50, 1).unwrap(),
        essence: Essence::Data { max_bytes: 64 },
    };
    let _data = domain.grain_writer(&def).unwrap();
    let deadline = Instant::now() + STUCK;
    let told = "mfdk: input audio-in-02: its flow is not opened: ";
    while {
        let left = deadline.saturating_duration_since(Instant::now());
        !engines.0[0].1.recv_timeout(left).unwrap().starts_with(told)
    } {}
}

/// The flows sources started late write, in the order of the members'
/// names: a singleton's, a replicated generator's, which is merged in
/// order, and one that names no lateness.
const LATE: [(&str, f32, Option<i64>, bool); 3] = [
    (
        "0b6e4c1d-7f38-4a52-9d0e-3c8a5b2f7e14",
        0.25,
        Some(1_100_000),
        false,
    ),
    (
        "6d2a9f73-1e4b-4c85-b7d6-8f0c3e5a1b92",
        0.5,
        Some(19_000_000),
        true,
    ),
    ("f93c7b05-5a8d-4e16-8b2f-2d7e6c4a0f38", 0.75, None, false),
];

/// Connects each member of `engine`, started without its sources, to a flow
/// of [`LATE`] over IS-05, and waits until the flows `outputs` carry them.
fn connected_late(dir: &Path, nmos: &str, outputs: &[String], tend: &mut dyn FnMut()) {
    // The first start waits 120 s for its inputs, its listeners closed, and
    // a set answers 503 while it has no leader.
    let deadline = Instant::now() + 3 * STUCK;
    let mut ask = |method: &str, path: &str, body: &str| loop {
        let path = format!("/x-nmos/{path}");
        match process::request(method, nmos, &path, body) {
            Some((status, answer)) if status != 503 && status != 423 => {
                let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
                break (status, answer);
            }
            last => assert!(Instant::now() < deadline, "{method} {path}: {last:?}"),
        }
        tend();
        thread::sleep(Duration::from_millis(200));
    };
    // A set's engines serve no receiver until one of them registers.
    while ask("GET", "node/v1.3/receivers/", "").1 == serde_json::json!([]) {
        assert!(Instant::now() < deadline, "no receiver");
        thread::sleep(Duration::from_millis(200));
    }
    let _sources = Sources::of(&dir.join("mxl"), LATE);
    let sender = "a1c3e5f7-2b4d-4f60-8a9c-1d3e5f7a9b0c";
    let at = LATE[2].0;
    while !dir
        .join(format!("mxl/{at}.mxl-flow/flow_def.json"))
        .exists()
    {
        assert!(Instant::now() < deadline, "no source");
        thread::sleep(Duration::from_millis(20));
    }
    let mut answers = Vec::new();
    for (n, (flow, ..)) in LATE.iter().enumerate() {
        let (_, receivers) = ask("GET", "node/v1.3/receivers/", "");
        let port = format!("audio-in-0{n}");
        let of_port = |r: &&serde_json::Value| r["label"].as_str().unwrap().ends_with(&port);
        let receiver = receivers.as_array().unwrap().iter().find(of_port).unwrap();
        // Active on the flow it was started with, whose sender nobody named.
        let unnamed = serde_json::json!({"active": true, "sender_id": null});
        assert_eq!(receiver["subscription"], unnamed);
        let id = receiver["id"].as_str().unwrap();
        let staged = format!("connection/v1.2/single/receivers/{id}/staged");
        let body = serde_json::json!({
            "master_enable": true, "sender_id": sender,
            "transport_params": [{"mxl_flow_id": flow}],
            "activation": {"mode": "activate_immediate"},
        });
        let (status, answer) = ask("PATCH", &staged, &body.to_string());
        println!("{port}: {status} {answer}");
        answers.push(status);
        let node = format!("node/v1.3/receivers/{id}");
        let named = serde_json::json!({"active": true, "sender_id": sender});
        while status == 200 && ask("GET", &node, "").1["subscription"] != named {
            assert!(Instant::now() < deadline, "{port} names no sender");
            thread::sleep(Duration::from_millis(50));
        }
    }
    assert_eq!(answers, [200; 3]);
    members_on_their_channels(&dir.join("mxl"), outputs, tend);
}

// The ordinary use of a receiver: the function starts first, and its
// inputs are connected once their sources exist. The singleton and the set
// share the 120 s a first start waits for its inputs.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_function_started_first_is_connected_to_its_sources_later() {
    let mut b = Booking::new("late");
    configure(&mut b, r#"{"enabled":false,"witness":false}"#);
    let nmos = process::free();
    b.set("MFDK_NMOS_LISTEN", &nmos);
    b.set("MFDK_API_LISTEN", "127.0.0.1:0");
    b.set("MFDK_AUTH_MODE", "off");
    let ops = process::free();
    b.set("MFDK_OPS_LISTEN", &ops);
    let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
    let rest = lines(&mut child);
    let mut engines = Engines(vec![(child, rest)]);

    let mut set = Set::new("late-set", 3, false);
    for b in &mut set.engines {
        configure(b, r#"{"enabled":true,"witness":false}"#);
        b.set("MFDK_API_LISTEN", "127.0.0.1:0");
        b.set("MFDK_AUTH_MODE", "off");
    }
    let flows: Vec<String> = (0..3).map(|k| member_flow_id(FLOW, k)).collect();
    let listen = |(k, _): &&(_, _)| *k == "MFDK_NMOS_LISTEN";
    let of_set = set.engines[0].env.iter().find(listen).unwrap().1.clone();
    let mut run = Restarting::from_engines(&set, set.launch());

    connected_late(&b.dir, &nmos, &[FLOW.to_string()], &mut || run.tend());
    // Each input's floor comes from the flow it was connected to.
    for (n, source) in ["flow", "flow", "untagged"].iter().enumerate() {
        let name =
            format!("mfdk_input_floor_source{{input=\"audio-in-0{n}\",source=\"{source}\"}}");
        assert_eq!(process::series(&ops, &name), 1.0, "{name}");
    }
    engines.end();
    connected_late(&set.dir, &of_set, &flows, &mut || run.tend());
    run.end();
}

/// Runs `set` on its members until every engine writes them to the
/// channels of their places, alike. An engine that exits past its
/// catch-up budget is started again, as its StatefulSet would: a stall
/// of the host can end a hard-rt engine that way.
fn set_puts_each_member_on_the_channel_of_its_place(mut set: Set, witness: bool) {
    let redundancy = format!(r#"{{"enabled":true,"witness":{witness}}}"#);
    for b in &mut set.engines {
        configure(b, &redundancy);
    }
    let _sources = Sources::start(&set.dir.join("mxl"));
    let flows: Vec<String> = (0..set.engines.len() as u32)
        .map(|k| member_flow_id(FLOW, k))
        .collect();
    let mut run = Restarting::new(&set);
    members_on_their_channels(&set.dir.join("mxl"), &flows, &mut || run.tend());
    run.end();
}

#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_lockstep_set_of_three_puts_each_member_on_the_channel_of_its_place() {
    set_puts_each_member_on_the_channel_of_its_place(Set::new("n3", 3, false), false);
}

#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn two_engines_and_a_witness_put_each_member_on_the_channel_of_its_place() {
    let set = Set::new("2w", 2, true);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _witness = set.witness(&runtime);
    set_puts_each_member_on_the_channel_of_its_place(set, true);
}

/// The gain, which also says on stderr, each tick, the start of one its
/// first member is read at or the samples of the silence in its place.
#[mfdk::function(name = "gain", compute_version = 1)]
#[derive(Default)]
struct Listening {
    gain: Gain,
}

impl Component for Listening {
    type Config = <Gain as Component>::Config;
    type Command = <Gain as Component>::Command;
    type State = <Gain as Component>::State;
    type Params = <Gain as Component>::Params;

    fn describe(d: &mut Describe) {
        Gain::describe(d);
    }

    fn reduce(
        s: &mut Self::State,
        cmd: &Self::Command,
        ctx: &ApplyCtx<'_, Self::Config>,
    ) -> Result<(), Reject> {
        Gain::reduce(s, cmd, ctx)
    }

    fn derive(s: &Self::State, config: &Self::Config) -> Self::Params {
        Gain::derive(s, config)
    }

    fn process(&mut self, t: &mut Tick<'_>, p: &Self::Params) -> Outcome {
        let start = t.time();
        match t.split().0.samples(AUDIO_IN.at(0)) {
            Read::Ready(_) => eprintln!("member read at {start}"),
            Read::Filled(x) => {
                let samples: usize = x.channel(0).iter().map(|part| part.len() / 4).sum();
                eprintln!("silence of {samples} samples");
            }
            Read::Missing => eprintln!("silence of no view"),
        }
        self.gain.process(t, p)
    }
}

// The process of the test below, run by it alone.
#[test]
#[ignore = "a child process"]
fn listening() {
    if std::env::var_os("MFDK_DESCRIPTOR_DIGEST").is_some() {
        let _ = mfdk::run::<Listening>();
    }
}

// The silence of a member whose source stopped has the samples of a whole
// block, as a read has, once the member's flow is committed. A member is
// read before that too, so the source runs until a tick under the flow.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_silence_is_as_long_as_the_block() {
    let mut b = Booking::new("silence");
    configure(&mut b, r#"{"enabled":false,"witness":false}"#);
    let ops = process::free();
    b.set("MFDK_OPS_LISTEN", &ops);
    let sources = Sources::start(&b.dir.join("mxl"));
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .env_clear()
        .envs(b.command().get_envs().filter_map(|(k, v)| Some((k, v?))));
    child.args(["listening", "--exact", "--ignored", "--nocapture"]);
    let mut child = child
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let said = BufReader::new(child.stderr.take().unwrap()).lines();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || said.map_while(Result::ok).try_for_each(|l| tx.send(l)));
    let mut all = Vec::new();
    let mut heard = |want: &str| loop {
        let line = rx
            .recv_timeout(STUCK)
            .unwrap_or_else(|e| panic!("{e}: {all:?}"));
        all.push(line.clone());
        if line.contains(want) {
            return line;
        }
    };
    heard("member read at ");
    let deadline = Instant::now() + STUCK;
    loop {
        let page = ops_read(&ops, "/status").unwrap_or_default();
        let page: serde_json::Value = serde_json::from_str(&page).unwrap_or_default();
        // An input's history is committed with its flow.
        let committed = |i: &serde_json::Value| i["historyNs"].is_u64();
        if (page["inputs"].as_array()).is_some_and(|inputs| inputs.iter().all(committed)) {
            break;
        }
        assert!(Instant::now() < deadline, "not committed: {page}");
        thread::sleep(Duration::from_millis(20));
    }
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    // A singleton reduces a tick at most 20 ms before it starts.
    let applied = Mxl::new(&libmxl).now() + 20_000_000;
    loop {
        let read = heard("member read at ");
        if read.rsplit(' ').next().unwrap().parse::<u64>().unwrap() >= applied {
            break;
        }
    }
    drop(sources);
    let silence = heard("silence of ");
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(silence.ends_with("silence of 960 samples"), "{silence}");
}
