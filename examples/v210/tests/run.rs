//! The pass-through's binary as pods run it, as lockstep N = 3: its
//! output follows its input's geometry, so each engine builds its lane
//! where the source's committed flow applies, all at one tick; a set
//! whose engines read the same picture raises no verdict, and one line
//! that differs on one engine's input is found within a second of grains.

#[path = "../../timecode/tests/process/mod.rs"]
mod process;

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::{Essence, FlowDef, Format, Scan};
use mfdk_mxl::member_flow_id;
use mfdk_replica::entry::{Body, Entry};
use mfdk_replica::store::{Store, store_bound};
use mfdk_time::{IndexMath, Mxl, Rate};
use mxl_sys::{LIBMXL_PATH, Libmxl};
use openraft::{EntryPayload, RaftLogReader};
use process::{Engines, Restarting, Set, lines, ops_code, ops_get};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mfdk-example-v210")
}
const DIR: &str = env!("CARGO_MANIFEST_DIR");
const FLOW: &str = "c7e2a915-4d3b-4f08-9a61-2b5e8d0c7f34";
const PORT: &str = "clean";
const NAME: &str = "v210";

/// The source every engine reads, and the one the diverging engine reads.
const SOURCE: &str = "1d9b4e72-8c05-4a3f-b6e1-5f2c7a9d0e48";
const OTHER: &str = "e5a08c3d-2f71-4b96-8d4e-0a6c3b9f1e27";

/// The source frame: narrow, so a grain is cheap to write, and far taller
/// than the 32 lines a unit hash draws, so most units leave out [`LINE`].
const WIDTH: u32 = 192;
const HEIGHT: u32 = 1080;
/// The line `OTHER` changes from the diverging grain on.
const LINE: usize = 3;

/// How long a test waits for a process before it fails.
const STUCK: Duration = Duration::from_secs(120);

/// The rate the sources write and the engines run at: 40 ms ticks, so a
/// stall of the host up to twice that leaves an engine within its
/// catch-up budget.
fn rate() -> Rate {
    Rate::new(SECOND as i64, 1).unwrap()
}

/// The grains in a second at [`rate`].
const SECOND: u64 = 25;

/// Writes `SOURCE` and `OTHER` in the domain at `dir`, a few grains ahead
/// of the clock until dropped: the same picture, until `OTHER` changes
/// one line from the grain [`Sources::diverge`] names on. Both flows
/// exist once [`Sources::start`] returns: the output's geometry follows
/// the input's flow, which an engine reads at start.
/// The definition of source flow `id`.
fn source(id: &str) -> FlowDef {
    FlowDef {
        id: id.into(),
        label: id.into(),
        group_hint: format!("source:{id}"),
        lateness: None,
        rate: rate(),
        essence: Essence::Video {
            media_type: "video/v210".into(),
            width: WIDTH,
            height: HEIGHT,
            scan: Scan::Progressive,
            colorspace: "BT709".into(),
            transfer: "SDR".into(),
        },
    }
}

struct Sources {
    stop: Arc<AtomicBool>,
    from: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Sources {
    fn start(dir: &Path) -> Sources {
        let stop = Arc::new(AtomicBool::new(false));
        let from = Arc::new(AtomicU64::new(u64::MAX));
        let (dir, stopped, diverging) = (dir.to_owned(), stop.clone(), from.clone());
        let (created, made) = mpsc::channel();
        let thread = thread::spawn(move || {
            // SAFETY: the path holds the domain runtime's libmxl.
            let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
            let domain = Domain::open(&libmxl, &dir).unwrap();
            let mut writers = [SOURCE, OTHER].map(|id| domain.grain_writer(&source(id)).unwrap());
            created.send(()).unwrap();
            let mxl = Mxl::new(&libmxl);
            let mut next = mxl.index_at(rate(), mxl.now());
            while !stopped.load(Ordering::Relaxed) {
                // One grain ahead, so the ring still holds each grain when
                // the engines read it.
                let ahead = mxl.index_at(rate(), mxl.now()) + 1;
                for k in next..ahead {
                    for (w, writer) in writers.iter_mut().enumerate() {
                        let mut grain = writer.open(k).unwrap();
                        let payload = grain.payload();
                        let stride = payload.len() / HEIGHT as usize;
                        for (l, line) in payload.chunks_mut(stride).enumerate() {
                            let differs =
                                w == 1 && l == LINE && k >= diverging.load(Ordering::Relaxed);
                            line.fill(if differs {
                                0x40
                            } else {
                                (k as u8).wrapping_add(l as u8)
                            });
                        }
                        grain.commit().unwrap();
                    }
                }
                next = ahead;
                thread::sleep(Duration::from_millis(5));
            }
        });
        made.recv_timeout(STUCK).expect("the sources are created");
        Sources {
            stop,
            from,
            thread: Some(thread),
        }
    }

    /// Makes `OTHER` differ from `SOURCE` from a second ahead of the clock
    /// on; the grain it differs from.
    fn diverge(&self) -> u64 {
        // SAFETY: the path holds the domain runtime's libmxl.
        let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
        let mxl = Mxl::new(&libmxl);
        let from = mxl.index_at(rate(), mxl.now()) + SECOND;
        self.from.store(from, Ordering::Relaxed);
        from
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

/// A lockstep set of three at the sources' frame, engine `k` reading
/// `inputs[k]`.
fn set(name: &str, inputs: [&str; 3]) -> Set {
    let mut set = Set::new(name, 3, false);
    for (b, input) in set.engines.iter_mut().zip(inputs) {
        let src =
            format!(r#"{{"direction":"Input","port":"src","type":"MxlFlow","id":"{input}"}}"#);
        let clean =
            format!(r#"{{"direction":"Output","port":"{PORT}","type":"MxlFlow","id":"{FLOW}"}}"#);
        b.write("io.json", &format!("[{src},{clean}]"));
        b.write(
            "parameters.json",
            r#"{"rate":{"numerator":25,"denominator":1},"redundancy":{"enabled":true,"witness":false}}"#,
        );
    }
    set
}

/// Waits until every engine's member flow holds grain `index`, tending
/// `run` on each round, and panics after [`STUCK`].
fn written(run: &mut Restarting<'_>, dir: &Path, index: u64) {
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, &dir.join("mxl")).unwrap();
    let deadline = Instant::now() + STUCK;
    let n = run.engines.0.len() as u32;
    loop {
        run.tend();
        // An engine started again writes its member flow anew, so the
        // readers are opened on each round.
        let heads: Vec<Option<u64>> = (0..n)
            .map(|k| {
                let reader = domain.reader(&member_flow_id(FLOW, k), Format::Video, rate());
                reader.ok()?.head().ok()
            })
            .collect();
        if heads.iter().all(|h| h.is_some_and(|h| h >= index)) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "grain {index} not written: heads {heads:?}, exits {:?}",
            run.exits
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Every unit verdict in the log of engine `k`.
fn verdicts(set: &Set, k: usize) -> Vec<(u64, Vec<u64>)> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    // The engine may be writing its log: a read that fails reads none.
    let Ok(mut store) = Store::open(&set.dir.join(k.to_string()), store_bound(1 << 20)) else {
        return Vec::new();
    };
    let log = runtime
        .block_on(store.try_get_log_entries(0..))
        .unwrap_or_default();
    log.iter()
        .filter_map(|e| match &e.payload {
            EntryPayload::Normal(body) => Entry::decode(body).ok(),
            _ => None,
        })
        .filter_map(|e| match e.body {
            Body::UnitVerdict { unit, diverged, .. } => Some((unit, diverged)),
            _ => None,
        })
        .collect()
}

/// The grain index of the clock now.
fn now_index() -> u64 {
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let mxl = Mxl::new(&libmxl);
    mxl.index_at(rate(), mxl.now())
}

// Engines that read the same picture build their lanes at one tick, read
// from the committed flow alike, and compute the same units, so the
// leader judges none of them, over more than two seconds of grains. An
// engine that learned of the flow late starts at a later tick, so only
// the tick each reads is compared.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_lockstep_set_of_three_on_one_picture_raises_no_verdict() {
    let set = set("same", [SOURCE; 3]);
    let _sources = Sources::start(&set.dir.join("mxl"));
    let mut run = Restarting::new(&set);
    written(&mut run, &set.dir, now_index() + 3 * SECOND);
    let built: Vec<_> = run.said.iter().map(|said| built(said)).collect();
    run.end();
    assert!(built[0].is_some(), "{built:?}");
    assert!(built.iter().all(|b| *b == built[0]), "{built:?}");
    for k in 0..3 {
        assert_eq!(verdicts(&set, k), [], "engine {k}");
    }
}

// A followed input that is absent holds the lane: each engine has
// started, live on its supervisor's heartbeat, and its /status names the
// input pending, its /delivering each output pending and its start hold
// series reads 1. Each turns ready only once the first start's wait has
// passed. With one engine stopped the other two stay ready; a lone one
// is not. Engines started again with their stores do not wait again;
// once the input's flow runs the lane builds, the hold ends, and no
// engine turns unready while its lane starts.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_pending_followed_input_holds_the_lane() {
    let set = set("held", [SOURCE; 3]);
    let spawned = Instant::now();
    let mut engines = Engines(set.engines.iter().map(spawn).collect());
    let mut ops: Vec<String> = engines
        .0
        .iter()
        .map(|(_, lines)| listening(lines))
        .collect();
    for addr in &ops {
        let absent = |s: &serde_json::Value| s["startHold"]["inputs"][0]["cause"] == "absent";
        let status = page(addr, "/status", absent);
        assert_eq!(
            status["startHold"]["reason"], "inputs_pending",
            "{status:#}"
        );
        assert_eq!(
            status["startHold"]["inputs"][0]["name"], "src",
            "{status:#}"
        );
        page(addr, "/status", |s| s["lifecycle"] == "held");
        let delivering = page(addr, "/delivering", |d| d["outputs"][0]["pending"] == true);
        assert_eq!(delivering["outputs"][0]["name"], PORT, "{delivering:#}");
        let metrics = ops_get(addr, "/metrics");
        assert!(metrics.contains(&format!("{START_HELD} 1\n")), "{metrics}");
        assert_eq!(ops_code(addr, "/startupz"), Some(200));
        assert_eq!(ops_code(addr, "/readyz"), Some(503));
    }
    // Not before the wait has passed.
    thread::sleep((spawned + Duration::from_secs(110)).saturating_duration_since(Instant::now()));
    for addr in &ops {
        assert_eq!(ops_code(addr, "/readyz"), Some(503));
    }
    for (_, lines) in &engines.0 {
        said_line(lines, "mfdk: ready");
    }
    assert!(spawned.elapsed() >= Duration::from_secs(120));
    // Two of three hold a majority through T_unready and beyond.
    let stop = |engines: &mut Engines, k: usize| {
        engines.0[k].0.kill().unwrap();
        engines.0[k].0.wait().unwrap();
    };
    stop(&mut engines, 1);
    thread::sleep(Duration::from_secs(7));
    for k in [0, 2] {
        assert_eq!(ops_code(&ops[k], "/readyz"), Some(200), "engine {k}");
    }
    // Alone, an engine turns unready, and stays live.
    stop(&mut engines, 2);
    page_code(&ops[0], "/readyz", 503);
    assert_eq!(ops_code(&ops[0], "/livez"), Some(200));
    for k in [1, 2] {
        engines.0[k] = spawn(&set.engines[k]);
        ops[k] = listening(&engines.0[k].1);
    }
    for k in [1, 2] {
        said_line(&engines.0[k].1, "mfdk: ready");
    }
    page_code(&ops[0], "/readyz", 200);
    for (_, lines) in &engines.0 {
        lines.try_iter().for_each(drop);
    }
    let _sources = Sources::start(&set.dir.join("mxl"));
    for (_, lines) in &engines.0 {
        said_line(
            lines,
            "mfdk: the lane builds on its followed inputs at tick ",
        );
    }
    for (k, ((_, lines), addr)) in engines.0.iter().zip(&ops).enumerate() {
        let status = page(addr, "/status", |s| s["lifecycle"] == "producing");
        assert!(status.get("startHold").is_none(), "{status:#}");
        let metrics = ops_get(addr, "/metrics");
        assert!(metrics.contains(&format!("{START_HELD} 0\n")), "{metrics}");
        let unready: Vec<String> = lines
            .try_iter()
            .filter(|l| l == "mfdk: not ready")
            .collect();
        assert!(unready.is_empty(), "engine {k}: {unready:?}");
    }
    engines.end();
}

/// An engine of `b`, its records read on a thread of their own.
fn spawn(b: &process::Booking) -> (std::process::Child, mpsc::Receiver<String>) {
    // Not `Set::spawn`, which waits for the member flows a held lane does
    // not write. libmxl logs a failed writer as text on stdout, which
    // carries the runtime's records only; the runtime's own record names
    // the failure.
    let mut command = b.command();
    command.env("MXL_LOG_LEVEL", "off");
    let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
    let lines = lines(&mut child);
    (child, lines)
}

/// The address of the ops listener an engine's `lines` say it bound.
fn listening(lines: &mpsc::Receiver<String>) -> String {
    let listener = "mfdk: ops listener on ";
    said_line(lines, listener)[listener.len()..].to_owned()
}

// A build the MXL domain refuses for its definitions, here each engine's
// member flow held with another definition by a live writer, holds the
// start for the building lane with the error named, and no engine exits:
// no engine built on the building entry in time, so it is restamped, and
// the lane builds again for each restamp. Once the writers go it builds.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_failed_build_holds_the_lane_and_builds_again() {
    let set = set("failed", [SOURCE; 3]);
    let mxl = set.dir.join("mxl");
    let taken: Vec<_> = (0..3)
        .map(|k| mxl.join(format!("{}.mxl-flow", member_flow_id(FLOW, k))))
        .collect();
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, &mxl).unwrap();
    let writers: Vec<_> = (0..3)
        .map(|k| {
            domain
                .grain_writer(&source(&member_flow_id(FLOW, k)))
                .unwrap()
        })
        .collect();
    let mut engines = Engines(set.engines.iter().map(spawn).collect());
    let ops: Vec<String> = engines
        .0
        .iter()
        .map(|(_, lines)| listening(lines))
        .collect();
    let _sources = Sources::start(&mxl);
    let failed = "mfdk: the lane did not build: ";
    for ((_, lines), addr) in engines.0.iter().zip(&ops) {
        said_line(lines, failed);
        let status = page(addr, "/status", |s| s["startHold"]["error"].is_string());
        assert_eq!(status["startHold"]["reason"], "lane_building", "{status:#}");
        let metrics = ops_get(addr, "/metrics");
        assert!(
            metrics.contains(&format!("{LANE_BUILDING} 1\n")),
            "{metrics}"
        );
    }
    for (child, lines) in &mut engines.0 {
        said_line(lines, failed);
        assert!(child.try_wait().unwrap().is_none());
    }
    // The flows go with their writers.
    drop(writers);
    for addr in &ops {
        let status = page(addr, "/status", |s| s.get("startHold").is_none());
        assert!(status["outputs"].is_array(), "{status:#}");
        let metrics = ops_get(addr, "/metrics");
        assert!(
            metrics.contains(&format!("{LANE_BUILDING} 0\n")),
            "{metrics}"
        );
    }
    assert!(taken.iter().all(|path| path.is_dir()));
    engines.end();
}

// The MXL domain refuses one engine's member flow, held with another
// definition by a live writer: that engine's build fails and it does not
// exit. The other two build and start the lane, so the building entry
// stands and the engine is a joiner held opening, unready, its status
// naming the refusal and no start hold series counting it. Once the
// flow is released it builds again and joins.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn an_engine_whose_build_fails_holds_opening_until_it_builds() {
    let set = set("opening", [SOURCE; 3]);
    let mxl = set.dir.join("mxl");
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, &mxl).unwrap();
    let member = member_flow_id(FLOW, 2);
    let writer = domain.grain_writer(&source(&member)).unwrap();
    let mut engines = Engines(set.engines.iter().map(spawn).collect());
    let ops: Vec<String> = engines
        .0
        .iter()
        .map(|(_, lines)| listening(lines))
        .collect();
    let _sources = Sources::start(&mxl);
    for addr in &ops[..2] {
        page(addr, "/status", |s| s.get("startHold").is_none());
    }
    let status = page(&ops[2], "/status", |s| {
        s["startHold"]["reason"] == "opening"
    });
    assert!(status["startHold"]["error"].is_string(), "{status:#}");
    assert_eq!(ops_code(&ops[2], "/readyz"), Some(503));
    let metrics = ops_get(&ops[2], "/metrics");
    assert!(
        metrics.contains(&format!("{LANE_BUILDING} 0\n")),
        "{metrics}"
    );
    assert!(engines.0[2].0.try_wait().unwrap().is_none());
    // The flow goes with its writer.
    drop(writer);
    page(&ops[2], "/status", |s| s.get("startHold").is_none());
    said_line(&engines.0[2].1, "mfdk: ready");
    engines.end();
}

// A singleton, its own leader, restamps a build the MXL domain refused
// for its definitions as a leader does: it builds again 2 W_arm after the
// first failure and 4 W_arm after the second, by the records' own times,
// and builds once the writer holding its flow with another definition
// goes.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_singleton_builds_a_failed_lane_again_on_doubling_leads() {
    let mut b = process::Booking::new("single-failed");
    let src = format!(r#"{{"direction":"Input","port":"src","type":"MxlFlow","id":"{SOURCE}"}}"#);
    let clean =
        format!(r#"{{"direction":"Output","port":"{PORT}","type":"MxlFlow","id":"{FLOW}"}}"#);
    b.write("io.json", &format!("[{src},{clean}]"));
    b.write(
        "parameters.json",
        r#"{"rate":{"numerator":25,"denominator":1},"redundancy":{"enabled":false,"witness":false}}"#,
    );
    let mxl = b.dir.join("mxl");
    let taken = mxl.join(format!("{FLOW}.mxl-flow"));
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, &mxl).unwrap();
    let writer = domain.grain_writer(&source(FLOW)).unwrap();
    let mut command = b.command();
    command.env("MXL_LOG_LEVEL", "off");
    let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    // Killed if the test ends first; its records are read raw below.
    let mut engines = Engines(vec![(child, mpsc::channel().1)]);
    let (tx, records) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    // The second of the day of the next record of `event`.
    let next = |event: &str| loop {
        let line = records
            .recv_timeout(Duration::from_secs(60))
            .expect("a record");
        let record: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
        if record["event"] == event {
            let ts = record["ts"].as_str().unwrap();
            let time = &ts[ts.find('T').unwrap() + 1..ts.len() - 1];
            let [h, m, s] = [0, 1, 2].map(|i| time.split(':').nth(i).unwrap());
            let h: f64 = h.parse().unwrap();
            let m: f64 = m.parse().unwrap();
            break h * 3600.0 + m * 60.0 + s.parse::<f64>().unwrap();
        }
    };
    let _sources = Sources::start(&mxl);
    let failed = [0; 3].map(|_| next("output.build_failed"));
    let gap = |a: f64, b: f64| (b - a).rem_euclid(86_400.0);
    assert!(gap(failed[0], failed[1]) >= 2.0, "{failed:?}");
    assert!(gap(failed[1], failed[2]) >= 4.0, "{failed:?}");
    // The flow goes with its writer.
    drop(writer);
    let stuck = Instant::now() + Duration::from_secs(60);
    while !taken.is_dir() {
        assert!(Instant::now() < stuck, "the lane never built");
        thread::sleep(Duration::from_millis(50));
    }
    assert!(engines.0[0].0.try_wait().unwrap().is_none());
    engines.end();
}

const START_HELD: &str = r#"mfdk_replica_start_held{reason="inputs_pending"}"#;
const LANE_BUILDING: &str = r#"mfdk_replica_start_held{reason="lane_building"}"#;

/// The page at `path` once `ok` holds of it, read every 50 ms; panics
/// after [`STUCK`].
fn page(addr: &str, path: &str, ok: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
    let deadline = Instant::now() + STUCK;
    loop {
        let text = ops_get(addr, path);
        let page = serde_json::from_str(&text).unwrap_or_default();
        if ok(&page) {
            return page;
        }
        assert!(Instant::now() < deadline, "{path}: {text}");
        thread::sleep(Duration::from_millis(50));
    }
}

/// Waits until `path` at `addr` answers `code`; panics after [`STUCK`].
fn page_code(addr: &str, path: &str, code: u16) {
    let deadline = Instant::now() + STUCK;
    while ops_code(addr, path) != Some(code) {
        assert!(Instant::now() < deadline, "{path} never answered {code}");
        thread::sleep(Duration::from_millis(50));
    }
}

/// The first line of `lines` that starts with `prefix`; panics after
/// [`STUCK`].
fn said_line(lines: &mpsc::Receiver<String>, prefix: &str) -> String {
    let deadline = Instant::now() + STUCK;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match lines.recv_timeout(left) {
            Ok(l) if l.starts_with(prefix) => return l,
            Ok(_) => {}
            Err(e) => panic!("no {prefix:?}: {e}"),
        }
    }
}

/// The start tick an engine's first `output.built` reads, never after the
/// tick it starts at.
fn built(said: &str) -> Option<u64> {
    let line = said
        .lines()
        .find_map(|l| l.strip_prefix("mfdk: the lane builds on its followed inputs at tick "))?;
    let (tick, first) = line.split_once(", from tick ")?;
    let (tick, first) = (tick.parse().ok()?, first.parse::<u64>().ok()?);
    assert!(first >= tick, "{line}");
    Some(tick)
}

// One line that differs on engine 2's input from grain K on, a line the
// unit hash may not draw, is judged on the first whole grain at the
// latest: within a second of grains from K, engine 2 alone diverged. The
// leader judges a unit only while no engine is withdrawn, and a stall of
// the host delays every engine's ticks, so an attempt proves nothing when
// a stall shows on its own in the detection window: an engine withdrew,
// ended, or counted a late or overrun tick, or the test's own clock saw a
// gap above the bound. The test then tries again on a new set, three
// attempts at most; with no such stall the bound stands.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn one_line_that_differs_on_one_engine_is_found_within_a_second() {
    let deadline = Instant::now() + STUCK;
    for attempt in 0..3 {
        let set = set(&format!("diverge-{attempt}"), [SOURCE, SOURCE, OTHER]);
        let sources = Sources::start(&set.dir.join("mxl"));
        let mut run = Restarting::new(&set);
        written(&mut run, &set.dir, now_index());
        while !run.said.iter().all(|s| settled(s)) {
            assert!(Instant::now() < deadline, "engines never settled");
            thread::sleep(Duration::from_millis(20));
            run.tend();
        }
        let (exits, marks) = (
            run.exits.len(),
            run.said.iter().map(String::len).collect::<Vec<_>>(),
        );
        let ops: Vec<String> = run.said.iter().map(|s| listener(s)).collect();
        let counted = |ops: &[String]| -> u64 {
            ops.iter()
                .map(|a| late_ticks(&ops_get(a, "/metrics")))
                .sum()
        };
        let before = counted(&ops);
        let watching = Arc::new(AtomicBool::new(true));
        let gap = {
            let watching = watching.clone();
            thread::spawn(move || {
                let (mut last, mut gap) = (Instant::now(), Duration::ZERO);
                while watching.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(5));
                    gap = gap.max(last.elapsed());
                    last = Instant::now();
                }
                gap
            })
        };
        let from = sources.diverge();
        written(&mut run, &set.dir, from + 2 * SECOND);
        let found = verdicts(&set, 0);
        watching.store(false, Ordering::Relaxed);
        let gap = gap.join().unwrap();
        run.tend();
        // Engine 2 withdraws and turns not ready once it diverges; any
        // other change of an engine's state is a stall.
        let said: Vec<Vec<&str>> = (run.said.iter().zip(&marks))
            .map(|(s, &m)| s[m..].lines().filter(|l| STATES.contains(l)).collect())
            .collect();
        let diverged = ["mfdk: withdrawn", "mfdk: not ready"];
        let exited = run.exits.len() > exits;
        let late = if exited { 0 } else { counted(&ops) - before };
        let stalled = exited
            || !said[0].is_empty()
            || !said[1].is_empty()
            || !diverged.starts_with(&said[2])
            || late > 0
            || gap > bound();
        let why = format!(
            "exited {exited}, states {said:?}, {late} late or overrun ticks, a gap of {gap:?}"
        );
        run.end();
        if stalled {
            eprintln!("attempt {attempt} spoiled by a stall: {why}");
            continue;
        }
        let engine_2 = set.voters[2].0;
        let first = found
            .first()
            .unwrap_or_else(|| panic!("no verdict from {from} on"));
        assert_eq!(first.1, [engine_2], "the first verdict {first:?}");
        assert!(
            (from..=from + SECOND).contains(&first.0),
            "unit {} from {from}",
            first.0
        );
        return;
    }
    panic!("three attempts in a row saw a stall");
}

/// The bound on detection as time: [`SECOND`] grains at [`rate`].
fn bound() -> Duration {
    let (n, d) = (rate().numerator() as u64, rate().denominator() as u64);
    Duration::from_nanos(SECOND * 1_000_000_000 * d / n)
}

/// The address of the ops listener an engine last said it bound.
fn listener(said: &str) -> String {
    let addr = said
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("mfdk: ops listener on "));
    addr.unwrap().to_owned()
}

/// The ticks an engine's metrics count late or overrun, over its outputs.
fn late_ticks(metrics: &str) -> u64 {
    let counted = [
        "mfdk_tick_deadline_misses_total{",
        "mfdk_tick_overrun_withheld_total{",
    ];
    metrics
        .lines()
        .filter(|l| counted.iter().any(|c| l.starts_with(c)))
        .filter_map(|l| l.rsplit_once(' ')?.1.parse::<f64>().ok())
        .map(|v| v as u64)
        .sum()
}

/// The lines an engine says when it turns ready or not, or withdraws or
/// resumes.
const STATES: [&str; 4] = [
    "mfdk: ready",
    "mfdk: not ready",
    "mfdk: withdrawn",
    "mfdk: resumed",
];

/// Whether the engine that said `said` is in the set at its end: its last
/// readiness is ready and it is not withdrawn.
fn settled(said: &str) -> bool {
    let last = |of: [&str; 2]| said.lines().rev().find(|l| of.contains(l));
    last(["mfdk: ready", "mfdk: not ready"]) == Some("mfdk: ready")
        && last(["mfdk: withdrawn", "mfdk: resumed"]) != Some("mfdk: withdrawn")
}
