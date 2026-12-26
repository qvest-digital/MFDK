//! The pass-through's binary as pods run it, as lockstep N = 3: its
//! output follows its input's geometry, so each engine builds its lane
//! where the source's committed flow applies, all at one tick; a set
//! whose engines read the same picture raises no verdict, and one line
//! that differs on one engine's input is found within a second of grains.

#[path = "../../timecode/tests/process/mod.rs"]
mod process;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::ops::RangeInclusive;
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::{Essence, FlowDef, Format, Scan, media};
use mfdk_mxl::member_flow_id;
use mfdk_mxl::read::Failure;
use mfdk_replica::contact::Timing;
use mfdk_replica::entry::{Body, Entry};
use mfdk_replica::store::{Store, store_bound};
use mfdk_time::{IndexMath, Mxl, Rate};
use mxl_sys::{LIBMXL_PATH, Libmxl};
use openraft::{EntryPayload, RaftLogReader};
use process::{Engines, Restarting, Set, ops_code, ops_get};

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
/// of the clock until dropped: the same picture, but for one line `OTHER`
/// changes in the second of grains from the one [`Sources::diverge`]
/// names on. Both flows
/// exist once [`Sources::start`] returns: the output's geometry follows
/// the input's flow, which an engine reads at start.
/// The definition of source flow `id`.
fn source(id: &str) -> FlowDef {
    FlowDef {
        id: id.into(),
        label: id.into(),
        group_hint: format!("source:{id}"),
        lateness: None,
        its_shift: Vec::new(),
        ordered_merge: false,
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

/// The lines of a grain of `def`: a field's for interlaced video.
fn lines_of(def: &FlowDef) -> usize {
    let Essence::Video { height, scan, .. } = def.essence else {
        panic!("a video source")
    };
    match scan {
        Scan::Progressive => height as usize,
        Scan::Tff | Scan::Bff => height as usize / 2,
    }
}

struct Sources {
    stop: Arc<AtomicBool>,
    from: Arc<AtomicU64>,
    until: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Sources {
    fn start(dir: &Path) -> Sources {
        Sources::tall(dir, HEIGHT)
    }

    /// The sources at `height` lines a frame: at another height, another
    /// definition of the same flows.
    fn tall(dir: &Path, height: u32) -> Sources {
        Sources::of(dir, 1, move |id| {
            let mut def = source(id);
            if let Essence::Video { height: h, .. } = &mut def.essence {
                *h = height;
            }
            def
        })
    }

    /// The sources of the definitions `def` gives, at their rate, written
    /// `ahead_by` grains past the clock's.
    fn of(dir: &Path, ahead_by: u64, def: impl Fn(&str) -> FlowDef + Send + 'static) -> Sources {
        let stop = Arc::new(AtomicBool::new(false));
        let from = Arc::new(AtomicU64::new(u64::MAX));
        let until = Arc::new(AtomicU64::new(u64::MAX));
        let (dir, stopped) = (dir.to_owned(), stop.clone());
        let (diverging, converging) = (from.clone(), until.clone());
        let (created, made) = mpsc::channel();
        let thread = thread::spawn(move || {
            // SAFETY: the path holds the domain runtime's libmxl.
            let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
            let domain = Domain::open(&libmxl, &dir).unwrap();
            let (rate, lines) = (def(SOURCE).rate, lines_of(&def(SOURCE)));
            let mut writers = [SOURCE, OTHER].map(|id| domain.grain_writer(&def(id)).unwrap());
            created.send(()).unwrap();
            let mxl = Mxl::new(&libmxl);
            let mut next = mxl.index_at(rate, mxl.now());
            while !stopped.load(Ordering::Relaxed) {
                // A few grains at most, so the ring still holds each grain
                // when the engines read it.
                let ahead = mxl.index_at(rate, mxl.now()) + ahead_by;
                for k in next..ahead {
                    for (w, writer) in writers.iter_mut().enumerate() {
                        let mut grain = writer.open(k).unwrap();
                        let payload = grain.payload();
                        let stride = payload.len() / lines;
                        for (l, line) in payload.chunks_mut(stride).enumerate() {
                            let differs = w == 1
                                && l == LINE
                                && (diverging.load(Ordering::Relaxed)
                                    ..converging.load(Ordering::Relaxed))
                                    .contains(&k);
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
            until,
            thread: Some(thread),
        }
    }

    /// Makes `OTHER` differ from `SOURCE` from a second ahead of the clock
    /// on, until [`Sources::converge`]; the grain it differs from.
    fn diverge(&self) -> u64 {
        // SAFETY: the path holds the domain runtime's libmxl.
        let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
        let mxl = Mxl::new(&libmxl);
        let from = mxl.index_at(rate(), mxl.now()) + SECOND;
        self.until.store(u64::MAX, Ordering::Relaxed);
        self.from.store(from, Ordering::Relaxed);
        from
    }

    /// Makes `OTHER` equal `SOURCE` again from the next grain written.
    fn converge(&self) {
        self.until.store(0, Ordering::Relaxed);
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

/// Runs `attempt` on a set reading [`SOURCE`] and the engines it spawns,
/// and ends them, again where a budget exit spoiled it
/// ([`process::unstalled`]).
fn unstalled(name: &str, attempt: fn(&Set, &mut Engines)) {
    process::unstalled(|k| {
        let set = set(&format!("{name}-{k}"), [SOURCE; 3]);
        let mut engines = Engines(Vec::new());
        attempt(&set, &mut engines);
        engines.end();
        Ok(())
    });
}

/// Reads into `grains` whether engine `k`'s member flow holds a valid
/// grain at each index of `range` it holds one at: `false` for a grain
/// written INVALID.
fn member_grains(dir: &Path, k: u32, range: RangeInclusive<u64>, grains: &mut BTreeMap<u64, bool>) {
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, &dir.join("mxl")).unwrap();
    let Ok(reader) = domain.reader(&member_flow_id(FLOW, k), Format::Video, rate()) else {
        return;
    };
    for i in range {
        match reader.grain(i) {
            Ok(_) => {
                grains.insert(i, true);
            }
            Err(Failure::Invalid) => {
                grains.insert(i, false);
            }
            Err(_) => {}
        }
    }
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

/// The log of engine `k`, which runs and holds its store: read from a copy.
/// None while the engine writes it.
fn log_of(set: &Set, k: usize) -> Vec<openraft::Entry<mfdk_replica::TypeConfig>> {
    let copy = set.dir.join(format!("{k}.copy"));
    let _ = fs::remove_dir_all(&copy);
    fs::create_dir(&copy).unwrap();
    let copied = fs::read_dir(set.dir.join(k.to_string())).and_then(|files| {
        files.into_iter().try_for_each(|f| {
            let f = f?;
            fs::copy(f.path(), copy.join(f.file_name())).map(drop)
        })
    });
    let store = copied.map_err(mfdk_replica::Error::from);
    let Ok(mut store) = store.and_then(|()| Store::open(&copy, store_bound(1 << 20))) else {
        return Vec::new();
    };
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(store.try_get_log_entries(0..))
        .unwrap_or_default()
}

/// Every unit verdict in the log of engine `k` that names a replica: the
/// unit, the replicas named and the leader's stamp E, TAI ns.
/// Read once the engine ended.
fn verdicts(set: &Set, k: usize) -> Vec<(u64, Vec<u64>, u64)> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut store = Store::open(&set.dir.join(k.to_string()), store_bound(1 << 20)).unwrap();
    let log = runtime.block_on(store.try_get_log_entries(0..)).unwrap();
    log.iter()
        .filter_map(|e| match &e.payload {
            EntryPayload::Normal(body) => Entry::decode(body).ok(),
            _ => None,
        })
        .filter_map(|e| match e.body {
            Body::UnitVerdict { unit, diverged, .. } if !diverged.is_empty() => {
                Some((unit, diverged, e.e_ns))
            }
            _ => None,
        })
        .collect()
}

/// The last instant of tick `tick` of the output: its end plus the write
/// lateness W, M + K + D + w, that engine 0's member flow publishes.
fn hold_end(dir: &Path, tick: u64) -> u64 {
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, &dir.join("mxl")).unwrap();
    let def = domain.flow_def(&member_flow_id(FLOW, 0)).unwrap();
    let def: serde_json::Value = serde_json::from_str(&def).unwrap();
    let w = def["tags"]["urn:x-mfdk:write-lateness-ns"][0]
        .as_str()
        .unwrap();
    Mxl::new(&libmxl).time_of(rate(), tick + 1) + w.parse::<u64>().unwrap()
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

/// How many fields past the clock the interlaced sources write.
const AHEAD: u64 = 4;

/// Waits until the engine `child`'s output flow in the domain at `dir`
/// holds two seconds of the source's fields at `rate`, each shifted by the
/// content offset the flow publishes, and checks that its definition names
/// the frame rate and `mode`. A black field is the input's fill, which an
/// engine rightly writes where a loaded host delays the source: it counts
/// for nothing.
fn fields_read_back(dir: &Path, child: &mut Child, rate: Rate, mode: &str) {
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, dir).unwrap();
    let lines = HEIGHT as usize / 2;
    let mut good = BTreeSet::new();
    let deadline = Instant::now() + STUCK;
    while good.len() < 2 * rate.numerator() as usize / rate.denominator() as usize {
        assert!(Instant::now() < deadline, "{} fields read back", good.len());
        assert!(child.try_wait().unwrap().is_none());
        thread::sleep(Duration::from_millis(20));
        let Ok(reader) = domain.reader(FLOW, Format::Video, rate) else {
            continue;
        };
        let def: serde_json::Value = serde_json::from_str(&domain.flow_def(FLOW).unwrap()).unwrap();
        let black = mfdk_mxl::flow::black(&def.to_string()).unwrap();
        let grain_rate = &def["grain_rate"];
        let fields = Rate::new(
            2 * grain_rate["numerator"].as_i64().unwrap(),
            grain_rate["denominator"].as_i64().unwrap(),
        );
        assert!(fields.unwrap().same_as(rate), "{def}");
        assert_eq!(def["interlace_mode"], mode);
        let shift = def["tags"]["urn:x-mfdk:its-shift"][0].as_str().unwrap();
        let shift: u64 = shift.strip_prefix("src=").unwrap().parse().unwrap();
        let Ok(head) = reader.head() else { continue };
        for k in head.saturating_sub(16)..=head {
            let Some(field) = process::copied(&reader, k).filter(|f| *f != black) else {
                continue;
            };
            let stride = field.len() / lines;
            for (l, line) in field.chunks(stride).enumerate() {
                let want = ((k - shift) as u8).wrapping_add(l as u8);
                assert!(line.iter().all(|b| *b == want), "field {k}, line {l}");
            }
            good.insert(k);
        }
    }
}

// An interlaced output holds its input's fields, one a tick, at both field
// rates libmxl takes, and the instance's NMOS Flow names the frame rate
// and the scan. A set's member flows take the same writer and definition.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn an_interlaced_output_writes_the_inputs_fields() {
    let cases = [
        (50, 1, Scan::Tff, "interlaced_tff"),
        (60_000, 1001, Scan::Bff, "interlaced_bff"),
    ];
    for (n, d, scan, mode) in cases {
        let rate = Rate::new(n, d).unwrap();
        let fields = move |id: &str| {
            let mut def = source(id);
            def.rate = rate;
            if let Essence::Video { scan: s, .. } = &mut def.essence {
                *s = scan;
            }
            def
        };
        let mut b = process::Booking::new(&format!("fields-{n}"));
        let src =
            format!(r#"{{"direction":"Input","port":"src","type":"MxlFlow","id":"{SOURCE}"}}"#);
        let clean =
            format!(r#"{{"direction":"Output","port":"{PORT}","type":"MxlFlow","id":"{FLOW}"}}"#);
        b.write("io.json", &format!("[{src},{clean}]"));
        b.write(
            "parameters.json",
            &format!(r#"{{"rate":{{"numerator":{n},"denominator":{d}}},"redundancy":{{"enabled":false,"witness":false}}}}"#),
        );
        let _sources = Sources::of(&b.dir.join("mxl"), AHEAD, fields);
        let mut engines = Engines(vec![spawn(&b)]);
        fields_read_back(&b.dir.join("mxl"), &mut engines.0[0].0, rate, mode);
        let (_, nodes) = b
            .env
            .iter()
            .find(|(n, _)| *n == "MFDK_NMOS_LISTEN")
            .unwrap();
        let flows = ops_get(nodes, "/x-nmos/node/v1.3/flows");
        let flows: serde_json::Value = serde_json::from_str(&flows).unwrap();
        assert_eq!(flows[0]["interlace_mode"], mode, "{flows}");
        assert_eq!(flows[0]["grain_rate"]["numerator"], n / 2, "{flows}");
        engines.end();
    }
}

// A domain at the frame rate does not read an interlaced input, which runs
// at the field rate. The engine creates no output and says why, with both
// rates, in the start hold, and the input's state agrees.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn an_interlaced_input_at_the_frame_rate_is_refused_with_both_rates() {
    let mut b = process::Booking::new("frames");
    let src = format!(r#"{{"direction":"Input","port":"src","type":"MxlFlow","id":"{SOURCE}"}}"#);
    let clean =
        format!(r#"{{"direction":"Output","port":"{PORT}","type":"MxlFlow","id":"{FLOW}"}}"#);
    b.write("io.json", &format!("[{src},{clean}]"));
    b.write(
        "parameters.json",
        r#"{"rate":{"numerator":25,"denominator":1},"redundancy":{"enabled":false,"witness":false}}"#,
    );
    let mxl = b.dir.join("mxl");
    let _sources = Sources::of(&mxl, AHEAD, |id| {
        let mut def = source(id);
        def.rate = Rate::new(50, 1).unwrap();
        if let Essence::Video { scan, .. } = &mut def.essence {
            *scan = Scan::Tff;
        }
        def
    });
    let (child, lines) = spawn(&b);
    let mut engines = Engines(vec![(child, mpsc::channel().1)]);
    let said = process::wait_for(&lines, "mfdk: journal replayed: 0 entries");
    let ops = said
        .lines()
        .find_map(|l| l.strip_prefix("mfdk: ops listener on "))
        .unwrap();
    let deadline = Instant::now() + STUCK;
    let want = serde_json::json!([{"name": "src", "cause": "refused",
        "reason": "grain_rate is 50/1, expected 25/1"}]);
    loop {
        let status: serde_json::Value =
            serde_json::from_str(&ops_get(ops, "/status")).unwrap_or_default();
        if status["startHold"]["inputs"] == want {
            assert_eq!(status["inputs"][0]["state"], "refused", "{status}");
            break;
        }
        assert!(Instant::now() < deadline, "{status}");
        thread::sleep(Duration::from_millis(50));
    }
    assert!(!mxl.join(format!("{FLOW}.mxl-flow")).exists());
    engines.end();
}

// A followed input that is absent holds the set's start: slot 0's first
// read waits for it, its /status naming the input pending and its start
// hold series reading 1, while the others wait for the set's starting
// timing. Each engine has started, live on its supervisor's heartbeat,
// and its /delivering names each output pending. Each turns ready only
// once the first start's wait has passed. With one engine stopped the
// other two stay ready; a lone one is not. Engines started again with
// their stores do not wait again; once the input's flow runs the lane
// builds, the hold ends, and no engine turns unready while its lane
// starts.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_pending_followed_input_holds_the_lane() {
    unstalled("held", |set, engines| {
        let spawned = Instant::now();
        engines.0 = set.engines.iter().map(spawn).collect();
        let mut ops: Vec<String> = engines
            .0
            .iter()
            .map(|(_, lines)| listening(lines))
            .collect();
        let absent = |s: &serde_json::Value| s["startHold"]["inputs"][0]["cause"] == "absent";
        let status = page(&ops[0], "/status", absent);
        assert_eq!(
            status["startHold"]["reason"], "inputs_pending",
            "{status:#}"
        );
        assert_eq!(
            status["startHold"]["inputs"][0]["name"], "src",
            "{status:#}"
        );
        page(&ops[0], "/status", |s| s["lifecycle"] == "held");
        let metrics = ops_get(&ops[0], "/metrics");
        assert!(metrics.contains(&format!("{START_HELD} 1\n")), "{metrics}");
        for addr in &ops {
            let delivering = page(addr, "/delivering", |d| d["outputs"][0]["pending"] == true);
            assert_eq!(delivering["outputs"][0]["name"], PORT, "{delivering:#}");
            let metrics = ops_get(addr, "/metrics");
            let pending =
                format!(r#"mfdk_output_member_state{{output="{PORT}",state="pending"}} 1"#);
            assert!(metrics.contains(&pending), "{metrics}");
            page_code(addr, "/startupz", 200);
            assert_eq!(ops_code(addr, "/readyz"), Some(503));
        }
        // Not before the wait has passed.
        thread::sleep(
            (spawned + Duration::from_secs(110)).saturating_duration_since(Instant::now()),
        );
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
        stop(engines, 1);
        thread::sleep(Duration::from_secs(7));
        for k in [0, 2] {
            assert_eq!(ops_code(&ops[k], "/readyz"), Some(200), "engine {k}");
        }
        // Alone, an engine turns unready, and stays live.
        stop(engines, 2);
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
    });
}

// An engine whose followed input is refused, here for its rate, waits for
// its lane. The others lost their stores and form a new group, which it
// leaves its own for: it exits to start again, though no lane runs.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn an_engine_waiting_for_its_lane_takes_its_replicas_exit() {
    let set = set("lane-wait", [SOURCE; 3]);
    let _sources = Sources::of(&set.dir.join("mxl"), AHEAD, |id| FlowDef {
        rate: Rate::new(50, 1).unwrap(),
        ..source(id)
    });
    let mut engines = Engines(set.engines.iter().map(spawn).collect());
    let addrs: Vec<_> = (engines.0.iter())
        .map(|(_, lines)| listening(lines))
        .collect();
    for addr in &addrs {
        page(addr, "/status", |s| {
            s["startHold"]["inputs"][0]["cause"] == "refused"
        });
    }
    // A voter count is odd, so a ready engine, which hears a majority of
    // the set as voters, is in a group of all three: engine 0 has a majority
    // to lose. An engine started again turns ready without the first start's
    // wait for its inputs.
    engines.0[1].0.kill().unwrap();
    engines.0[1].0.wait().unwrap();
    engines.0[1] = spawn(&set.engines[1]);
    page_code(&listening(&engines.0[1].1), "/readyz", 200);
    for k in [1, 2] {
        let child = &mut engines.0[k].0;
        child.kill().unwrap();
        child.wait().unwrap();
        fs::remove_dir_all(set.dir.join(k.to_string())).unwrap();
    }
    for k in [1, 2] {
        engines.0[k] = spawn(&set.engines[k]);
    }
    let deadline = Instant::now() + STUCK;
    let mut said = vec![];
    let status = loop {
        if let Some(status) = engines.0[0].0.try_wait().unwrap() {
            break status;
        }
        // The restart rules can end one of the others first, for its pod to
        // start it again.
        for k in [1, 2] {
            if engines.0[k].0.try_wait().unwrap().is_some() {
                engines.0[k] = spawn(&set.engines[k]);
            }
        }
        for (k, (_, lines)) in engines.0.iter().enumerate() {
            said.extend(lines.try_iter().map(|line| format!("{k}: {line}")));
        }
        assert!(Instant::now() < deadline, "it runs on: {said:#?}");
        thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(status.code(), Some(75));
}

// A roll to a revision that declares a clock guard past the merge's
// tolerance: the engine started on it commits with the others and stays
// unready, to its peers too and its status naming the check, past the 5 s
// an engine beside no other waits. The others stay ready. Once they run
// that revision too, all turn ready and none names a hold.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn an_engine_that_declares_too_large_a_guard_commits_unready() {
    let set = set("guard", [SOURCE; 3]);
    let _sources = Sources::start(&set.dir.join("mxl"));
    let mut run = Guarded {
        set: &set,
        guards: [6; 3],
        engines: Engines(Vec::new()),
        ops: Vec::new(),
    };
    for k in 0..3 {
        let engine = run.spawn(k);
        run.engines.0.push(engine);
    }
    run.ops = run.engines.0.iter().map(|(_, l)| listening(l)).collect();
    let ready = |s: &serde_json::Value| s["ready"] == true;
    for k in 0..3 {
        run.page(k, "/status", ready);
    }
    run.roll(&[2]);
    run.page(2, "/status", |s| {
        s["readyHold"]["check"] == "guard_tolerance" && s["readyHold"]["requiredNs"] == 40_200_000
    });
    let voters = |s: &serde_json::Value| s["voters"].as_array().cloned().unwrap_or_default();
    let own = run.page(2, "/replicas", |s| !voters(s).is_empty());
    let own = voters(&own).into_iter().find(|v| v["self"] == true);
    let id = own.unwrap()["id"].clone();
    for _ in 0..8 {
        thread::sleep(Duration::from_secs(1));
        run.page(2, "/delivering", |d| d["outputs"][0]["atClock"] == true);
        let own = run.page(2, "/status", |s| s["ready"].is_boolean());
        assert_eq!(own["ready"], false, "{own}");
        let seen = run.page(0, "/replicas", |s| !voters(s).is_empty());
        let told = |v: &serde_json::Value| v["id"] == id && v["heard"]["ready"] == true;
        assert!(!voters(&seen).iter().any(told), "{seen}");
    }
    run.page(0, "/status", ready);
    run.page(1, "/status", ready);
    run.roll(&[0, 1]);
    for k in 0..3 {
        run.page(k, "/status", |s| ready(s) && s["readyHold"].is_null());
        let metrics = ops_get(&run.ops[k], "/metrics");
        let gauge = "mfdk_replica_start_held{reason=\"start_bound\"} 0";
        assert!(metrics.contains(gauge), "{metrics}");
    }
    run.engines.end();
}

/// The engines of `set`, each declaring its clock guard in ms. One that a
/// stall of the host ends past its catch-up budget starts again, as its
/// pod does.
struct Guarded<'s> {
    set: &'s Set,
    guards: [u64; 3],
    engines: Engines,
    ops: Vec<String>,
}

impl Guarded<'_> {
    fn spawn(&self, k: usize) -> (Child, mpsc::Receiver<String>) {
        spawn_fixture(&self.set.engines[k], ("GUARD_MS", self.guards[k]))
    }

    fn start(&mut self, k: usize) {
        self.engines.0[k] = self.spawn(k);
        self.ops[k] = listening(&self.engines.0[k].1);
    }

    /// Kills the engines `slots` and starts them on a guard of 20 ms.
    fn roll(&mut self, slots: &[usize]) {
        for &k in slots {
            let child = &mut self.engines.0[k].0;
            child.kill().unwrap();
            child.wait().unwrap();
            self.guards[k] = 20;
        }
        slots.iter().for_each(|&k| self.start(k));
    }

    /// Engine `k`'s page `path` once it is `ok`.
    fn page(
        &mut self,
        k: usize,
        path: &str,
        ok: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let deadline = Instant::now() + STUCK;
        loop {
            for j in 0..3 {
                let (child, lines) = &mut self.engines.0[j];
                if let Some(status) = child.try_wait().unwrap() {
                    let said = lines.iter().collect::<Vec<_>>().join("\n");
                    let stalled = process::past_budget(status.code(), &said, true, false);
                    assert!(stalled, "engine {j} exited {status}:\n{said}");
                    self.start(j);
                }
            }
            let text = process::ops_read(&self.ops[k], path).unwrap_or_default();
            let page = serde_json::from_str(&text).unwrap_or_default();
            if ok(&page) {
                return page;
            }
            assert!(Instant::now() < deadline, "{path}: {text}");
            thread::sleep(Duration::from_millis(50));
        }
    }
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
    let lines = process::lines(&mut child);
    (child, lines)
}

/// Spawns engine `b` on the pass-through whose state takes `ms` to
/// construct, as [`spawn`] does.
fn spawn_slow(b: &process::Booking, ms: u64) -> (std::process::Child, mpsc::Receiver<String>) {
    spawn_fixture(b, ("SLOW_BUILD_MS", ms))
}

/// Spawns engine `b` on the fixture pass-through with the variable `var`
/// set.
fn spawn_fixture(
    b: &process::Booking,
    (var, value): (&str, u64),
) -> (std::process::Child, mpsc::Receiver<String>) {
    // The fixture's own descriptor and lock, as blessing writes them.
    let fixture = env!("CARGO_BIN_EXE_v210-slow-build");
    let path = b.dir.join("slow.lock.json");
    let out = std::process::Command::new(fixture)
        .arg("--lock")
        .arg(&path)
        .env(var, value.to_string())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let digest = String::from_utf8(out.stdout).unwrap();
    let mut command = std::process::Command::new(fixture);
    command.env_clear().envs(b.env.iter().map(|(n, v)| (n, v)));
    command.env("MFDK_DESCRIPTOR_DIGEST", digest.trim());
    command.env("MFDK_LOCK", &path);
    command.env(var, value.to_string());
    command.env("MXL_LOG_LEVEL", "off");
    let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
    let lines = process::lines(&mut child);
    (child, lines)
}

/// The tick the lane of the engine whose `lines` these are starts from:
/// that of the last lane it says it built or kept before it is ready and
/// not withdrawn, writing what the set writes, with its builds and the
/// line that gave the tick, or before a decision diverges the lane, with
/// the line that says so. A diverged lane withholds until a resync
/// replaces its state, so it is not ready before then. Err with its exit
/// line where the engine exits first.
fn starts_from(lines: &mpsc::Receiver<String>) -> Result<(u64, usize, String), String> {
    let (mut first, mut ready, mut withdrawn, mut builds) = (None, false, false, 0);
    let (mut path, mut said) = (String::new(), String::new());
    let deadline = Instant::now() + STUCK;
    loop {
        let line = match lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) if line.starts_with("mfdk: ") => line,
            Ok(_) => continue,
            Err(e) => panic!("no start, {e}; it said:\n{said}"),
        };
        said.push_str(&format!("{line}\n"));
        if line.starts_with("mfdk: exit ") {
            return Err(line);
        }
        match line.as_str() {
            "mfdk: ready" | "mfdk: not ready" => ready = line == "mfdk: ready",
            "mfdk: withdrawn" | "mfdk: resumed" => withdrawn = line == "mfdk: withdrawn",
            _ => {}
        }
        builds += usize::from(line.starts_with(BUILDS));
        first = start_line(&line).or(first);
        let diverged = line.starts_with(DIVERGED);
        if start_line(&line).is_some() || diverged {
            path = line;
        }
        if ready && !withdrawn || diverged {
            return Ok((first.expect("no lane built"), builds, path));
        }
    }
}

/// The line an engine logs as each build of its lane starts.
const BUILDS: &str = "mfdk: the lane builds on its followed inputs at tick ";

/// How the line starts that the leader logs as it restamps a building flow.
const RESTAMPED: &str = "mfdk: restamped the building flow of input 0: ";

/// The start tick `line` gives the lane, if it names one: a build, a
/// lane kept, or a lane handed over that a decision moved.
fn start_line(line: &str) -> Option<u64> {
    let built = [BUILDS, "mfdk: the lane built is kept for tick "];
    let from = built.iter().find_map(|prefix| {
        let (_, from) = line.strip_prefix(prefix)?.split_once(", from tick ")?;
        Some(from)
    });
    let handed = line.strip_prefix("mfdk: the lane handed over starts at tick ");
    from.or(handed).map(|i| i.parse().unwrap())
}

/// Each engine's start tick and build count, read up to its refusal of
/// the flow entered while the lanes built, or what spoiled the attempt
/// before: an engine withdrew, exited past its catch-up budget, or built its
/// lane on another record than the engines before it, the restamped one.
/// Any other exit fails, and so does a build on any other record.
fn refused_after_start(engines: &mut Engines) -> Result<Vec<(u64, usize)>, String> {
    let deadline = Instant::now() + STUCK;
    let (mut record, mut all) = (None, String::new());
    let refused = "mfdk: input 0 does not take its committed flow: shape_change_breaking";
    let mut starts = Vec::new();
    for (k, (child, lines)) in engines.0.iter_mut().enumerate() {
        let (mut said, mut first, mut builds) = (String::new(), None, 0);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = match lines.recv_timeout(left) {
                Ok(line) => line,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let code = child.wait().unwrap().code();
                    let stalled = process::past_budget(code, &said, false, false);
                    assert!(stalled, "engine {k} exited {code:?}; it said:\n{said}");
                    return Err(format!("engine {k} exited past its catch-up budget"));
                }
                Err(e) => panic!("engine {k}: no refusal: {e}; it said:\n{said}"),
            };
            said.push_str(&line);
            said.push('\n');
            all += &format!("{line}\n");
            if line == "mfdk: withdrawn" {
                return Err(format!("engine {k} withdrew"));
            }
            if line == refused {
                break;
            }
            if line.starts_with(BUILDS) {
                builds += 1;
                let at = record_of(&line).unwrap();
                let other = *record.get_or_insert(at);
                if builds == 1 && other != at {
                    let restamp = other.max(at);
                    assert!(
                        moved_to(engines, all, restamp),
                        "engine {k} built on the record of tick {at}, another on that of tick \
                         {other}, and no lane moved to {restamp} by a restamp; it said:\n{said}"
                    );
                    return Err(format!(
                        "an engine built on the restamped record, {restamp}"
                    ));
                }
            }
            first = start_line(&line).or(first);
        }
        starts.push((first.expect("no lane built"), builds));
    }
    Ok(starts)
}

/// Whether the leader logged a restamp and an engine then kept the lane it
/// had built for the record of tick `at`, by what the engines said, `all`,
/// and say within 2 s: the leader may be one not read yet.
fn moved_to(engines: &Engines, mut all: String, at: u64) -> bool {
    let kept = format!("mfdk: the lane built is kept for tick {at}, ");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        for line in engines.0.iter().flat_map(|(_, lines)| lines.try_iter()) {
            all += &format!("{line}\n");
        }
        if all.contains(RESTAMPED) && all.contains(&kept) {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

// Two build records spoil an attempt only where the later one is the
// restamped record, to which another engine's lane moved.
#[test]
fn two_build_records_need_a_restamp() {
    let builds = format!("{}5, from tick 7", &BUILDS["mfdk: ".len()..]);
    let late = format!("{}9, from tick 12", &BUILDS["mfdk: ".len()..]);
    let refused = "input 0 does not take its committed flow: shape_change_breaking";
    let restamp = format!("{}restamp 1, lead 2000 ms", &RESTAMPED["mfdk: ".len()..]);
    let kept = |at: u64| format!("the lane built is kept for tick {at}, from tick {at}");
    let read = |leader: &[&str]| {
        let mut engines = Engines(vec![
            process::stand_in(&[&builds, refused], "exec sleep 9"),
            process::stand_in(&[&late, refused], "exec sleep 9"),
            process::stand_in(leader, "exec sleep 9"),
        ]);
        refused_after_start(&mut engines)
    };
    assert!(read(&[&builds, &restamp, &kept(9)]).is_err());
    for wrong in [
        vec![builds.as_str(), &kept(9)],
        vec![&builds, &restamp, &kept(8)],
    ] {
        assert!(std::panic::catch_unwind(|| read(&wrong)).is_err());
    }
}

/// Asserts that every engine's member flow holds the same grain at each of
/// a second of grains, from the newest one engine `k` wrote, that every
/// engine wrote valid: an engine whose read of the input missed a grain
/// writes that grain invalid. Err where an engine exited past its
/// catch-up budget.
fn same_grains(mxl: &Path, k: usize, engines: &mut Engines) -> Result<(), String> {
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, mxl).unwrap();
    let deadline = Instant::now() + STUCK;
    // An engine's member flow goes when it exits.
    let readers = loop {
        let readers: Result<Vec<_>, _> = (0..3)
            .map(|k| domain.reader(&member_flow_id(FLOW, k), Format::Video, rate()))
            .collect();
        match readers {
            Ok(readers) => break readers,
            Err(e) => {
                exited(engines)?;
                assert!(Instant::now() < deadline, "no member flow: {e:?}");
                thread::sleep(Duration::from_millis(5));
            }
        }
    };
    let from = readers[k].head().unwrap();
    let mut compared = 0;
    for k in from.. {
        if compared == SECOND {
            break;
        }
        while !readers.iter().all(|r| r.head().is_ok_and(|h| h >= k)) {
            exited(engines)?;
            assert!(
                Instant::now() < deadline,
                "{compared} grains valid on every engine"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let grains: Option<Vec<_>> = (readers.iter())
            .map(|r| Some(r.grain(k).ok()?.payload.to_vec()))
            .collect();
        if let Some(grains) = grains {
            assert!(grains.iter().all(|g| *g == grains[0]), "grain {k}");
            compared += 1;
        }
    }
    Ok(())
}

/// Err where an engine exited past its catch-up budget, a stall of the
/// host; any other exit fails.
fn exited(engines: &mut Engines) -> Result<(), String> {
    for (k, (child, lines)) in engines.0.iter_mut().enumerate() {
        if let Some(status) = child.try_wait().unwrap() {
            let said: String = lines.iter().map(|l| l + "\n").collect();
            return Err(stalled(k, status.code(), &said));
        }
    }
    Ok(())
}

/// What a stall of the host that ended engine `k` past its catch-up
/// budget, its exit `code` after it said `said`, is reported as; any
/// other exit fails.
fn stalled(k: usize, code: Option<i32>, said: &str) -> String {
    let stalled = process::past_budget(code, said, false, false);
    assert!(stalled, "engine {k} exited {code:?}; it said last:\n{said}");
    format!("engine {k} exited past its catch-up budget")
}

/// The start tick of the record a start line names: the record a lane
/// built or kept is for, or the one a decision moved the lane to.
fn record_of(line: &str) -> Option<u64> {
    let handed = line.strip_prefix("mfdk: the lane handed over starts at tick ");
    let built = line
        .split_once(" tick ")
        .and_then(|(_, t)| t.split_once(", from tick "));
    handed.or(built.map(|b| b.0)).and_then(|t| t.parse().ok())
}

/// The line an engine logs as a decision moves the record past its lane.
const DIVERGED: &str = "mfdk: the record moved after the lane started";

/// Each engine's start line from `paths` on, read until every engine's
/// names the latest record or says its lane diverged: a decision that
/// moves the record moves a lane yet to start to the record's start tick
/// and diverges one that started (docs/concepts/runtime.md, the lane).
/// A diverged engine's later lines, up to its resync, are left unread.
/// Err where an engine exited past its catch-up budget.
fn on_one_record(engines: &mut Engines, mut paths: Vec<String>) -> Result<Vec<String>, String> {
    let deadline = Instant::now() + STUCK;
    loop {
        let records: Vec<_> = paths.iter().map(|l| record_of(l)).collect();
        let latest = records.iter().max().copied().flatten();
        let on = |k: usize| paths[k].starts_with(DIVERGED) || records[k] == latest;
        if latest.is_some() && (0..3).all(on) {
            return Ok(paths);
        }
        assert!(Instant::now() < deadline, "not on one record: {paths:#?}");
        for (k, (path, (child, lines))) in paths.iter_mut().zip(&mut engines.0).enumerate() {
            if path.starts_with(DIVERGED) {
                continue;
            }
            for line in lines.try_iter() {
                if line.starts_with("mfdk: exit ") {
                    return Err(stalled(k, child.wait().unwrap().code(), &line));
                }
                if line.starts_with(DIVERGED) || start_line(&line).is_some() {
                    *path = line;
                }
                if path.starts_with(DIVERGED) {
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Stops every engine for `stop` once one of them says a line starting
/// with `line`, and hands each engine's lines read until then back ahead
/// of the rest.
fn stop_after(engines: &mut Engines, line: &str, stop: Duration) {
    let deadline = Instant::now() + STUCK;
    let mut said: Vec<Vec<String>> = vec![Vec::new(); 3];
    'said: loop {
        assert!(
            Instant::now() < deadline,
            "no engine said {line:?}: {said:#?}"
        );
        for (k, (_, lines)) in engines.0.iter().enumerate() {
            for l in lines.try_iter() {
                let seen = l.starts_with(line);
                said[k].push(l);
                if seen {
                    break 'said;
                }
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    for signal in [libc::SIGSTOP, libc::SIGCONT] {
        for (child, _) in &engines.0 {
            // SAFETY: kill reads its two integer arguments.
            assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
        }
        if signal == libc::SIGSTOP {
            thread::sleep(stop);
        }
    }
    for ((_, lines), said) in engines.0.iter_mut().zip(said) {
        let (tx, rx) = mpsc::channel();
        for l in said {
            tx.send(l).unwrap();
        }
        let rest = std::mem::replace(lines, rx);
        thread::spawn(move || rest.into_iter().try_for_each(|l| tx.send(l)));
    }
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
    unstalled("failed", |set, engines| {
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
        engines.0 = set.engines.iter().map(spawn).collect();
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
    });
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
    unstalled("opening", |set, engines| {
        let mxl = set.dir.join("mxl");
        // SAFETY: the path holds the domain runtime's libmxl.
        let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
        let domain = Domain::open(&libmxl, &mxl).unwrap();
        let member = member_flow_id(FLOW, 2);
        let writer = domain.grain_writer(&source(&member)).unwrap();
        engines.0 = set.engines.iter().map(spawn).collect();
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
    });
}

// Engines whose state takes 1.5 s to construct build their lanes past
// the building entry's deadline, so no engine applies it: the leader
// restamps it, every engine keeps the lane it built for the restamped
// record, and the lanes write the same grains. A lane starts at the
// record's start tick, or, built after it, as a stall of the host makes
// it, at its next tick (docs/concepts/runtime.md, the lane): each start
// line names the record's tick and the tick the lane starts from.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn lanes_built_late_everywhere_build_on_the_restamped_record() {
    unstalled("slow-all", |set, engines| {
        let mxl = set.dir.join("mxl");
        engines.0 = set.engines.iter().map(|b| spawn_slow(b, SLOW_MS)).collect();
        for (_, lines) in &engines.0 {
            listening(lines);
        }
        let _sources = Sources::start(&mxl);
        on_the_restamped_record(set, engines).unwrap();
    });
}

// As above, with every engine stopped once the leader restamps, for
// longer than that restamp's lead of 2 s. An engine stopped before it
// learned of the restamp's commit learns of it past its start; where
// every engine did, the leader restamps it again, while an engine may
// already have started on the first restamp at its next tick. The
// second restamp moves that lane to its start tick, or diverges it
// where the lane started. A diverged engine beside one that commits
// leaves to resync, is started again as its StatefulSet would, and its
// fresh incarnation joins. While none commits, as before the others'
// lanes start, it rebuilds in place and commits again without an exit
// (docs/concepts/replication.md, restart empty). Either way every
// engine then writes the same grains. An attempt a stall
// of the host spoiled, an engine ended past its catch-up budget, proves
// nothing: the test logs it and tries again on a new set, three
// attempts at most.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn lanes_restamped_again_end_on_the_latest_record() {
    let restamped = "mfdk: restamped the building flow of input 0: restamp 1,";
    for attempt in 0..3 {
        let set = set(&format!("slow-again-{attempt}"), [SOURCE; 3]);
        let mxl = set.dir.join("mxl");
        let engines = set.engines.iter().map(|b| spawn_slow(b, SLOW_MS));
        let mut engines = Engines(engines.collect());
        for (_, lines) in &engines.0 {
            listening(lines);
        }
        let _sources = Sources::start(&mxl);
        stop_after(&mut engines, restamped, Duration::from_millis(2500));
        match on_the_restamped_record(&set, &mut engines) {
            Ok(()) => return engines.end(),
            Err(stall) => eprintln!("attempt {attempt} spoiled by a stall: {stall}"),
        }
    }
    panic!("three attempts in a row saw a stall");
}

/// How long the state of the engines that build late takes to construct.
const SLOW_MS: u64 = 1500;

/// Asserts that every engine of `set`, its lane built late, ends on the
/// latest record or diverged, each lane starting at or after its record's
/// start tick, and that, once each diverged engine resynced or rebuilt in
/// place and commits again, the lanes write the same grains from the start
/// that came last.
/// Err where an engine exited past its catch-up budget.
fn on_the_restamped_record(set: &Set, engines: &mut Engines) -> Result<(), String> {
    let mut paths = Vec::new();
    for (k, (child, lines)) in engines.0.iter_mut().enumerate() {
        match starts_from(lines) {
            Ok(start) => paths.push(start.2),
            Err(exit) => return Err(stalled(k, child.wait().unwrap().code(), &exit)),
        }
    }
    let paths = on_one_record(engines, paths)?;
    let records: Vec<_> = paths.iter().map(|l| record_of(l)).collect();
    let starts: Vec<_> = paths.iter().map(|l| start_line(l)).collect();
    assert!(
        records.iter().zip(&starts).all(|(r, s)| s >= r),
        "{paths:#?}"
    );
    let diverged: Vec<usize> = (0..3).filter(|&k| paths[k].starts_with(DIVERGED)).collect();
    let mut starts = starts;
    for (k, start) in resynced(set, engines, &diverged)? {
        starts[k] = Some(start);
    }
    let last = (0..3).max_by_key(|&k| starts[k]).unwrap();
    same_grains(&set.dir.join("mxl"), last, engines)
}

/// Starts each engine of `diverged` again once it exits to resync, as its
/// StatefulSet would, and waits until its fresh incarnation joined: each
/// one's ordinal and the tick its lane then starts from. One that rebuilt
/// in place keeps its lane, so it is waited for until it resumes and is
/// left out. Resyncs pass the
/// departure gate one at a time, each once the engine before joined
/// again, so every diverged engine is tended at once. Err where an engine
/// exited past its catch-up budget.
fn resynced(
    set: &Set,
    engines: &mut Engines,
    diverged: &[usize],
) -> Result<Vec<(usize, u64)>, String> {
    let deadline = Instant::now() + STUCK;
    let mut said = vec![String::new(); 3];
    let (mut left, mut rebuilt) = (diverged.to_vec(), Vec::new());
    while !left.is_empty() {
        assert!(
            Instant::now() < deadline,
            "no resync of {left:?}: {said:#?}"
        );
        thread::sleep(Duration::from_millis(5));
        for k in left.clone() {
            let (child, lines) = &mut engines.0[k];
            let status = child.try_wait().unwrap();
            // An exited engine's stdout is at its end, so this returns.
            let now: Vec<String> = match status {
                Some(_) => lines.iter().collect(),
                None => lines.try_iter().collect(),
            };
            now.iter().for_each(|l| said[k] += &format!("{l}\n"));
            let Some(status) = status else {
                if resumed_in_place(&said[k]) {
                    left.retain(|&j| j != k);
                    rebuilt.push(k);
                }
                continue;
            };
            let (code, said) = (status.code(), &said[k]);
            if !process::past_budget(code, said, false, true)
                || process::past_budget(code, said, false, false)
            {
                return Err(stalled(k, code, said));
            }
            engines.0[k] = spawn_slow(&set.engines[k], SLOW_MS);
            left.retain(|&j| j != k);
        }
    }
    let mut starts = Vec::new();
    for &k in diverged.iter().filter(|k| !rebuilt.contains(k)) {
        let (child, lines) = &mut engines.0[k];
        match starts_from(lines) {
            Ok((_, _, path)) if path.starts_with(DIVERGED) => panic!("engine {k} diverged again"),
            Ok((start, _, _)) => starts.push((k, start)),
            Err(exit) => return Err(stalled(k, child.wait().unwrap().code(), &exit)),
        }
    }
    Ok(starts)
}

/// Whether an engine that `said` this since it diverged rebuilt in place
/// and, by its last word on it, no longer withholds.
fn resumed_in_place(said: &str) -> bool {
    let since = said.split_once("mfdk: rebuilt in place: ");
    let mut states = since.map_or("", |(_, l)| l).lines().rev();
    states.find(|l| ["mfdk: withdrawn", "mfdk: resumed"].contains(l)) == Some("mfdk: resumed")
}

// An engine still diverged, or withdrawn since it rebuilt, has not come
// back.
#[test]
fn an_engine_rebuilt_in_place_is_back_once_it_resumed() {
    let rebuilt = "mfdk: rebuilt in place: no donor commits on its key\n";
    let said = |after: &str| resumed_in_place(&format!("{rebuilt}{after}"));
    assert!(said("mfdk: withdrawn\nmfdk: resumed\nmfdk: ready\n"));
    assert!(!said("mfdk: withdrawn\n"));
    assert!(!said("mfdk: resumed\nmfdk: withdrawn\n"));
    assert!(!resumed_in_place("mfdk: withdrawn\nmfdk: resumed\n"));
}

// One engine whose state takes 1.5 s to construct builds its lane past
// the building entry's deadline, which the other two met: the entry
// stands, the late engine starts its lane at a tick to come as a joiner,
// turns ready, and writes the grains the others write.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_lane_built_late_on_one_engine_joins_the_others() {
    unstalled("slow-one", |set, engines| {
        let mxl = set.dir.join("mxl");
        engines.0 = (set.engines.iter().zip([0, 0, 1500]))
            .map(|(b, ms)| spawn_slow(b, ms))
            .collect();
        for (_, lines) in &engines.0 {
            listening(lines);
        }
        let _sources = Sources::start(&mxl);
        let starts: Vec<u64> = engines
            .0
            .iter()
            .map(|(_, lines)| starts_from(lines).unwrap().0)
            .collect();
        assert!(starts[2] >= starts[0], "{starts:?}");
        same_grains(&mxl, 2, engines).unwrap();
    });
}

// An engine whose store is lost starts again as a fresh incarnation, its
// state taking `SLOW_TICKS` ticks to construct. It constructs the state
// before it chooses the tick its lane starts from, so the lane starts
// within its catch-up budget, and it joins the two that ran on and writes
// the grains they write.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn an_engine_on_a_lost_store_slow_to_build_joins_the_others() {
    unstalled("slow-fresh", |set, engines| {
        let mxl = set.dir.join("mxl");
        engines.0 = set.engines.iter().map(|b| spawn_slow(b, 0)).collect();
        for (_, lines) in &engines.0 {
            listening(lines);
        }
        let _sources = Sources::start(&mxl);
        for (_, lines) in &engines.0 {
            starts_from(lines).unwrap();
        }
        let (child, _) = &mut engines.0[2];
        child.kill().unwrap();
        child.wait().unwrap();
        std::fs::remove_dir_all(set.dir.join("2")).unwrap();
        engines.0[2] = spawn_slow(&set.engines[2], SLOW_TICKS * 1000 / SECOND);
        let (_, lines) = &engines.0[2];
        let start = starts_from(lines);
        assert!(
            start.is_ok(),
            "the fresh incarnation did not start: {start:?}"
        );
        same_grains(&mxl, 2, engines).unwrap();
    });
}

/// How many ticks of [`rate`] the state of an engine started on a lost
/// store takes to construct: a second, many times the catch-up budget.
const SLOW_TICKS: u64 = SECOND;

// Engines whose state takes 5 s to construct miss the building entry's
// deadline, and the leader restamps it while they build. Their input's
// flow is created again at another height meanwhile, a field the record
// compares where a label is not. The leader stamps that flow after the
// restamp's apply point, so every engine keeps the lane it built and
// starts it from the restamped tick on the old definition. The flow then
// meets the running lanes, which refuse it as `shape_change_breaking`
// (docs/concepts/runtime.md: "a flow entered later meets the running
// lane, which refuses one that changes an output's geometry as
// `shape_change_breaking`"), and an output that follows the input keeps
// the geometry of the flow it was created from (docs/concepts/mxl-io.md).
// Every engine takes that path from the same committed entry and stays
// running, ready and undiverged. An attempt spoiled before the flow was
// entered, by an engine withdrawn, one ended past its catch-up budget, or
// one that built on the restamped record and so starts at its next tick,
// proves nothing: the test logs it and tries again on a new set, three
// attempts at most.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_flow_entered_while_lanes_build_meets_the_started_lanes() {
    process::unstalled(|attempt| {
        let set = set(&format!("slow-entered-{attempt}"), [SOURCE; 3]);
        let mxl = set.dir.join("mxl");
        let engines = set.engines.iter().map(|b| spawn_slow(b, 5000));
        let mut engines = Engines(engines.collect());
        let ops: Vec<String> = engines
            .0
            .iter()
            .map(|(_, lines)| listening(lines))
            .collect();
        let sources = Sources::start(&mxl);
        page(&ops[0], "/status", |s| {
            s["startHold"]["reason"] == "lane_building"
        });
        drop(sources);
        let _sources = Sources::tall(&mxl, HEIGHT / 2);
        let starts = refused_after_start(&mut engines)?;
        assert!(starts.iter().all(|&s| s == (starts[0].0, 1)), "{starts:?}");
        let entered: Vec<_> = (0..3).map(|k| entered(&set, k)).collect();
        assert!(entered.iter().all(|e| *e == entered[0]), "{entered:?}");
        let (restamp, flow) = entered[0];
        assert!(flow > restamp, "{entered:?}");
        for addr in &ops {
            let status = page(addr, "/status", |s| s["ready"] == true);
            assert_eq!(status["replica"]["diverged"], false, "{status:#}");
        }
        for (child, _) in &mut engines.0 {
            assert!(child.try_wait().unwrap().is_none());
        }
        // SAFETY: the path holds the domain runtime's libmxl.
        let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
        let domain = Domain::open(&libmxl, &mxl).unwrap();
        for k in 0..3 {
            let def = domain.flow_def(&member_flow_id(FLOW, k)).unwrap();
            assert!(
                media(&def).contains(&format!(r#""frame_height":{HEIGHT}"#)),
                "{def}"
            );
        }
        engines.end();
        Ok(())
    });
}

/// The apply points of the last restamp and of the second input flow in
/// engine `k`'s log, once it holds both.
fn entered(set: &Set, k: usize) -> (u64, u64) {
    let deadline = Instant::now() + STUCK;
    loop {
        assert!(
            Instant::now() < deadline,
            "engine {k}: no second input flow"
        );
        let log = log_of(set, k);
        let bodies = log.iter().filter_map(|e| match &e.payload {
            EntryPayload::Normal(body) => Entry::decode(body).ok().map(|e| e.body),
            _ => None,
        });
        let (mut restamp, mut flows) = (None, Vec::new());
        for body in bodies {
            match body {
                Body::Decide { .. } => restamp = body.apply_min().or(restamp),
                Body::InputFlow { apply_ns, .. } => flows.push(apply_ns),
                _ => {}
            }
        }
        if let (Some(restamp), Some(&flow)) = (restamp, flows.get(1)) {
            return (restamp, flow);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

// A 25p input's flow on a domain at libmxl's default 200 ms history
// holds 160 ms, less than its reader needs: the start exits 78 and names
// the input. The process tests' domains keep 280 ms for that reason.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_singleton_on_a_domain_at_the_default_history_exits_78() {
    let mut b = process::Booking::new("default-history");
    let src = format!(r#"{{"direction":"Input","port":"src","type":"MxlFlow","id":"{SOURCE}"}}"#);
    let clean =
        format!(r#"{{"direction":"Output","port":"{PORT}","type":"MxlFlow","id":"{FLOW}"}}"#);
    b.write("io.json", &format!("[{src},{clean}]"));
    b.write(
        "parameters.json",
        r#"{"rate":{"numerator":25,"denominator":1},"redundancy":{"enabled":false,"witness":false}}"#,
    );
    let mxl = b.dir.join("mxl");
    fs::remove_file(mxl.join("options.json")).unwrap();
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, &mxl).unwrap();
    let _writer = domain.grain_writer(&source(SOURCE)).unwrap();
    process::refused(
        &b.run(),
        "history_short: input src: its flow holds 160000 us",
    );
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

// A singleton's replacement takes its starting values from the
// bootstrap marker and reads no input, so it does not wait for a
// followed input as a first start does: with the input absent it turns
// ready at once, its lane held until the input's flow exists. A first
// start stays unready for the 120 s it waits for the input.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_replaced_singleton_turns_ready_without_its_followed_input() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let mut b = process::Booking::new("single-replaced");
    let src = format!(r#"{{"direction":"Input","port":"src","type":"MxlFlow","id":"{SOURCE}"}}"#);
    let clean =
        format!(r#"{{"direction":"Output","port":"{PORT}","type":"MxlFlow","id":"{FLOW}"}}"#);
    b.write("io.json", &format!("[{src},{clean}]"));
    b.write(
        "parameters.json",
        r#"{"rate":{"numerator":25,"denominator":1},"redundancy":{"enabled":false,"witness":false}}"#,
    );
    let timing = Timing {
        w: 8_000_000,
        g: 6_000_000,
        d: 10_000_000,
        m: 0,
        cap: 100_000_000,
    };
    b.in_cluster(
        &runtime,
        Some(process::bootstrap(&timing, process::INSTANCE)),
    );
    let (child, lines) = spawn(&b);
    let ops = listening(&lines);
    let mut engines = Engines(vec![(child, lines)]);
    // Half the first start's wait: a replacement that waits fails it.
    let deadline = Instant::now() + Duration::from_secs(60);
    while ops_code(&ops, "/readyz") != Some(200) {
        assert!(Instant::now() < deadline, "unready without its input");
        thread::sleep(Duration::from_millis(50));
    }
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

/// The tick an engine's first `replica.diverged` withholds from.
fn withholds(said: &str) -> Option<u64> {
    let line = said.lines().find_map(|l| {
        l.strip_prefix("mfdk: diverged: withholds every tick from tick ")?
            .strip_suffix(" until a resync")
    })?;
    line.parse().ok()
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
// latest: within a second of grains from K, engine 2 alone diverged.
// Beside two engines that commit, engine 2 then leaves to resync, and on
// its input restored once it diverged a fresh incarnation joins and stays
// in the set. The leader judges a unit only while no engine is withdrawn,
// and a stall of the host delays every engine's ticks, so a stall before
// engine 2 diverged excuses a missing verdict or a late one, and that
// alone: engine 0 or 1 withdrew, ended, or counted a late or overrun tick,
// engine 2 stopped committing before it diverged, or the test's own clock
// saw a gap above the bound. The test then tries again on a new set, three
// attempts at most. A verdict within the bound stands whatever stalled,
// and what stalls once engine 2 diverged excuses nothing: each engine is
// back in the set in the end.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn one_line_that_differs_on_one_engine_is_found_and_resynced() {
    let deadline = Instant::now() + STUCK;
    for attempt in 0..3 {
        let set = set(&format!("diverge-{attempt}"), [SOURCE, SOURCE, OTHER]);
        let sources = Sources::start(&set.dir.join("mxl"));
        let mut run = Restarting::new(&set).resyncs();
        written(&mut run, &set.dir, now_index());
        // An engine says nothing until it first turns ready.
        let ready = |s: &str| s.lines().any(|l| l == "mfdk: ready") && settled(s);
        while !run.said.iter().all(|s| ready(s)) {
            assert!(Instant::now() < deadline, "engines never settled");
            thread::sleep(Duration::from_millis(20));
            run.tend();
        }
        let (exits, marks) = (
            run.exits.len(),
            run.said.iter().map(String::len).collect::<Vec<_>>(),
        );
        let resyncs_of = |said: &str| resyncs(&ops_get(&listener(said), "/metrics"));
        let resyncs_before = resyncs_of(&run.said[2]);
        // Engine 2 leaves by design, so engines 0 and 1 count the stalls.
        let ops: Vec<String> = run.said[..2].iter().map(|s| listener(s)).collect();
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
        // Engine 2's member flow from the divergence on, read while the
        // ring holds it, until engine 2 leaves: its next incarnation writes
        // the flow anew. Its input is restored once it says it diverged,
        // so that incarnation, which computes from its join on, reads no
        // grain that differs.
        let mut grains = BTreeMap::new();
        let left = |run: &Restarting<'_>| {
            let mut exits = run.exits[exits..].iter();
            exits.find(|&&(k, _)| k == 2).map(|&(_, code)| code)
        };
        // Whether a stall showed, read once: when engine 2 diverged, or
        // when it did not within twice the bound.
        let mut stalled = None;
        while left(&run).is_none() {
            assert!(Instant::now() < deadline, "engine 2 never left");
            member_grains(&set.dir, 2, from..=now_index() + 1, &mut grains);
            thread::sleep(Duration::from_millis(20));
            run.tend();
            let said_2 = &run.said[2][marks[2]..];
            let diverged = withholds(said_2).is_some();
            if diverged {
                sources.converge();
            }
            let given_up = !diverged && now_index() > from + 2 * SECOND;
            if stalled.is_none() && (diverged || given_up) {
                watching.store(false, Ordering::Relaxed);
                let exited = run.exits[exits..].iter().any(|&(k, _)| k != 2);
                let withdrew =
                    (0..2).any(|k| run.said[k][marks[k]..].lines().any(|l| STATES.contains(&l)));
                stalled = Some(exited || withdrew || held_up(said_2) || counted(&ops) > before);
            }
            if given_up {
                break;
            }
        }
        // The grains engine 2 wrote since the last read, up to its exit.
        member_grains(&set.dir, 2, from..=now_index() + 1, &mut grains);
        sources.converge();
        watching.store(false, Ordering::Relaxed);
        let gap = gap.join().unwrap();
        // Engine 2 ended by a stall before it left to resync.
        let ended = left(&run).is_some_and(|code| code != Some(75));
        let stalled = ended || stalled.unwrap_or(false) || gap > bound();
        let Some(diverged) = withholds(&run.said[2][marks[2]..]).filter(|_| !ended) else {
            assert!(stalled, "engine 2 did not diverge from {from} on");
            eprintln!(
                "attempt {attempt} spoiled by a stall: exits {:?}",
                run.exits
            );
            run.end();
            continue;
        };
        written(&mut run, &set.dir, from + 2 * SECOND);
        let after: Vec<_> = grains.range(diverged..).collect();
        assert!(!after.is_empty(), "no grain of engine 2 from {diverged} on");
        let valid: Vec<_> = (after.iter()).filter(|(_, g)| **g).collect();
        assert!(
            valid.is_empty(),
            "engine 2 wrote {valid:?} from {diverged} on"
        );
        let resync = "mfdk: exit 75: rejoin: diverged: ";
        let rejoined = |said: &str| {
            let after = &said[said.rfind(resync)?..];
            (after.lines().any(|l| l == "mfdk: ready") && settled(after)).then_some(())
        };
        while rejoined(&run.said[2]).is_none() {
            assert!(Instant::now() < deadline, "engine 2 never rejoined");
            thread::sleep(Duration::from_millis(20));
            run.tend();
        }
        written(&mut run, &set.dir, now_index() + SECOND);
        // A stall may withdraw it for a while, but it resyncs once.
        while rejoined(&run.said[2]).is_none() {
            assert!(Instant::now() < deadline, "engine 2 left again");
            thread::sleep(Duration::from_millis(20));
            run.tend();
        }
        assert_eq!(
            run.said[2].matches(resync).count(),
            1,
            "engine 2 left again"
        );
        // The resync exit counted in the restart record, which the fresh
        // incarnation exports from its start.
        assert_eq!(
            (resyncs_before, resyncs_of(&run.said[2])),
            (Some(0), Some(1))
        );
        let said_2 = &run.said[2][marks[2]..];
        let left = said_2.find(resync).expect("the resync exit");
        assert!(
            said_2[..left].lines().any(|l| l == "mfdk: withdrawn"),
            "engine 2 left without withdrawing"
        );
        let last_instant = hold_end(&set.dir, diverged);
        run.end();
        // Read once the engines ended: opening a store cuts off a record
        // its engine is still writing.
        let found = verdicts(&set, 0);
        let within = |v: &(u64, Vec<u64>, u64)| (from..=from + SECOND).contains(&v.0);
        if stalled && !found.first().is_some_and(within) {
            eprintln!("attempt {attempt} spoiled by a stall: verdicts {found:?} from {from}");
            continue;
        }
        // A verdict with a majority diverges engine 2 at its commit, and it
        // logs the first tick it withholds diverged: one after the unit
        // judged, a grain it committed, and one still undecided when the
        // verdict stamped at E applied, so its last instant is not before
        // E. From that tick until it leaves it withholds every tick, so
        // each grain is INVALID.
        let first = found
            .first()
            .unwrap_or_else(|| panic!("no verdict from {from} on"));
        assert!(
            diverged > first.0,
            "withholds from {diverged}, unit {}",
            first.0
        );
        assert!(
            last_instant >= first.2,
            "tick {diverged} ended its hold before the verdict's stamp {}",
            first.2
        );
        let engine_2 = set.voters[2].0;
        assert_eq!(first.1, [engine_2], "the first verdict {first:?}");
        assert!(within(first), "unit {} from {from}", first.0);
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

/// The rejoins by a resync an engine's metrics count.
fn resyncs(metrics: &str) -> Option<u64> {
    let line = (metrics.lines())
        .find_map(|l| l.strip_prefix("mfdk_replica_rejoins_total{cause=\"diverged\"} "))?;
    line.parse::<f64>().ok().map(|v| v as u64)
}

/// The lines an engine says when it turns ready or not, or withdraws or
/// resumes.
const STATES: [&str; 4] = [
    "mfdk: ready",
    "mfdk: not ready",
    "mfdk: withdrawn",
    "mfdk: resumed",
];

/// Whether the engine that said `said` stopped committing for another
/// reason before it diverged.
fn held_up(said: &str) -> bool {
    let mut branches = said.lines().filter(|l| l.starts_with("mfdk: output 0: "));
    branches
        .next()
        .is_some_and(|l| l != "mfdk: output 0: diverged")
}

/// Whether the engine that said `said` is in the set at its end: its last
/// readiness is ready and it is not withdrawn.
fn settled(said: &str) -> bool {
    let last = |of: [&str; 2]| said.lines().rev().find(|l| of.contains(l));
    last(["mfdk: ready", "mfdk: not ready"]) == Some("mfdk: ready")
        && last(["mfdk: withdrawn", "mfdk: resumed"]) != Some("mfdk: withdrawn")
}
