//! The pass-through's binary as pods run it, as lockstep N = 3: its
//! output follows its input's geometry, so each engine builds its lane
//! where the source's committed flow applies, all at one tick; a set
//! whose engines read the same picture raises no verdict, and one line
//! that differs on one engine's input is found within a second of grains.

#[path = "../../timecode/tests/process/mod.rs"]
mod process;

use std::path::Path;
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
use process::{Restarting, Set};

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
            let def = |id: &str| FlowDef {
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
            };
            let mut writers = [SOURCE, OTHER].map(|id| domain.grain_writer(&def(id)).unwrap());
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
// leader judges a unit only while no engine is withdrawn, so an attempt
// in which a stall of the host withdrew or ended an engine proves
// nothing, and the test tries again on a new set.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn one_line_that_differs_on_one_engine_is_found_within_a_second() {
    let deadline = Instant::now() + STUCK;
    for attempt in 0.. {
        assert!(Instant::now() < deadline, "every attempt saw a stall");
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
        let from = sources.diverge();
        written(&mut run, &set.dir, from + 2 * SECOND);
        let found = verdicts(&set, 0);
        run.tend();
        // Engine 2 withdraws and turns not ready once it diverges; any
        // other change of an engine's state is a stall.
        let said: Vec<Vec<&str>> = (run.said.iter().zip(&marks))
            .map(|(s, &m)| s[m..].lines().filter(|l| STATES.contains(l)).collect())
            .collect();
        let diverged = ["mfdk: withdrawn", "mfdk: not ready"];
        let stalled = run.exits.len() > exits
            || !said[0].is_empty()
            || !said[1].is_empty()
            || !diverged.starts_with(&said[2]);
        run.end();
        if stalled {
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
    last(["mfdk: ready", "mfdk: not ready"]) != Some("mfdk: not ready")
        && last(["mfdk: withdrawn", "mfdk: resumed"]) != Some("mfdk: withdrawn")
}
