//! The probe's binary reading a flow another writer commits ahead of
//! the clock: the member's commit window shows that writer below 0.

#[path = "../../timecode/tests/process/mod.rs"]
mod process;

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::{Essence, FlowDef, Scan};
use mfdk_time::{IndexMath, Mxl, Rate};
use mxl_sys::{LIBMXL_PATH, Libmxl};
use process::{Booking, Engines, lines, ops_get, wait_for};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mfdk-example-probe")
}
const DIR: &str = env!("CARGO_MANIFEST_DIR");
// The configuration the process module starts from names an output,
// which the probe's io.json replaces.
const FLOW: &str = "6d3a9f21-4c8b-4e17-9a52-3b7e1c0d8f64";
const PORT: &str = "watched-00";
const NAME: &str = "probe";

/// The flow watched.
const WATCHED: &str = "0b8e4d2a-7f31-4c69-b5a0-9e2d6c1f3a87";

/// How far ahead of the clock the source commits each grain, beyond
/// the half period by which an index is taken early.
const AHEAD_NS: u64 = 60_000_000;

/// How long the test waits for a series before it fails.
const STUCK: Duration = Duration::from_secs(150);

fn rate() -> Rate {
    Rate::new(50, 1).unwrap()
}

/// Commits a small v210 flow in the domain at `dir` [`AHEAD_NS`] ahead of
/// the clock, until dropped.
struct Source {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Source {
    fn start(dir: &Path) -> Source {
        let stop = Arc::new(AtomicBool::new(false));
        let (dir, stopped) = (dir.to_owned(), stop.clone());
        let thread = thread::spawn(move || {
            // SAFETY: the path holds the domain runtime's libmxl.
            let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
            let domain = Domain::open(&libmxl, &dir).unwrap();
            let def = FlowDef {
                id: WATCHED.into(),
                label: "ahead".into(),
                group_hint: "source:ahead".into(),
                lateness: None,
                its_shift: Vec::new(),
                ordered_merge: false,
                rate: rate(),
                essence: Essence::Video {
                    media_type: "video/v210".into(),
                    width: 64,
                    height: 4,
                    scan: Scan::Progressive,
                    colorspace: "BT709".into(),
                    transfer: "SDR".into(),
                },
            };
            let mut writer = domain.grain_writer(&def).unwrap();
            let mxl = Mxl::new(&libmxl);
            let mut next = mxl.index_at(rate(), mxl.now());
            while !stopped.load(Ordering::Relaxed) {
                let ahead = mxl.index_at(rate(), mxl.now() + AHEAD_NS);
                for index in next..=ahead {
                    writer.open(index).unwrap().commit().unwrap();
                }
                next = next.max(ahead + 1);
                thread::sleep(Duration::from_millis(2));
            }
        });
        Source {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let failed = self.thread.take().is_some_and(|t| t.join().is_err());
        if failed && !thread::panicking() {
            panic!("the source failed");
        }
    }
}

/// The value of `series` in the exposition `text`, if exported.
fn value(text: &str, series: &str) -> Option<f64> {
    text.lines()
        .find_map(|l| l.strip_prefix(series)?.strip_prefix(' '))
        .map(|v| v.parse().unwrap())
}

// The source commits each grain well before its end, so the member's
// histogram counts indices readable before their end, and once a 60 s
// window of their ends completes, the least lateness is how far ahead
// the source writes, less a poll.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_flow_written_ahead_of_the_clock_shows_below_zero() {
    let mut b = Booking::new("ahead");
    b.write(
        "io.json",
        &format!(r#"[{{"direction":"Input","port":"{PORT}","type":"MxlFlow","id":"{WATCHED}"}}]"#),
    );
    b.write(
        "parameters.json",
        r#"{"flows":1,"redundancy":{"enabled":false,"witness":false},"metrics":{"inputLatenessHistogram":true}}"#,
    );
    let _source = Source::start(&b.dir.join("mxl"));
    let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
    let said = lines(&mut child);
    let ready = wait_for(&said, "mfdk: ready");
    let mut engines = Engines(vec![(child, said)]);
    let addr = ready
        .lines()
        .find_map(|l| l.strip_prefix("mfdk: ops listener on "))
        .unwrap_or_else(|| panic!("no ops listener in:\n{ready}"))
        .to_owned();
    let input = format!("{{input=\"{PORT}\"}}");
    let deadline = Instant::now() + STUCK;
    let (early, least) = loop {
        let text = ops_get(&addr, "/metrics");
        let early = value(
            &text,
            &format!("mfdk_input_commit_lateness_seconds_bucket{{input=\"{PORT}\",le=\"0\"}}"),
        );
        let least = value(
            &text,
            &format!("mfdk_input_commit_lateness_min_seconds{input}"),
        );
        if least.is_some_and(|l| !l.is_nan()) {
            break (early.unwrap(), least.unwrap());
        }
        assert!(Instant::now() < deadline, "no window completed:\n{text}");
        thread::sleep(Duration::from_millis(200));
    };
    assert!(early > 0.0, "{early}");
    assert!(least < -0.05, "{least}");
    engines.end();
}
