//! The tick loops against libmxl, on a tmpfs domain. Ignored unless
//! MFDK_DOMAIN_RUNTIME names a domain runtime's prefix.

// Tests run off RT; clippy.toml is for the library.
#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::disallowed_types
)]

use std::ffi::CString;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use std::{env, fs, process, ptr, thread};

use common::{Leave, Lockstep};
use func::{Func, Process};

use mfdk_describe::describe::{Audio, Event, In, Out, Video};
use mfdk_describe::describe::{Fill, Refuse};
use mfdk_describe::envelope::EnvelopeWriter;
use mfdk_describe::tick::{Frame, InputState, Outcome, Read, Tick};
use mfdk_mxl::domain::{Absent, Domain, Error as DomainError};
use mfdk_mxl::flow::{Essence, FlowDef, Format, Scan, black, digest};
use mfdk_mxl::member_flow_id;
use mfdk_mxl::read::Failure;
use mfdk_mxl::write::GrainWriter;
use mfdk_rt::accept::{Refusal, judge};
use mfdk_rt::clock::{Clock, ClockSteps};
use mfdk_rt::fault::{self, Armed, Cause, Id, InCall, Record, Stage};
use mfdk_rt::host::{Class3, Signal};
use mfdk_rt::lane::{
    Content, Error, Fate, Fence, Found, Held, InputSpec, Lane, OutputSpec, POLL_NS, REPORTS,
    Reason, Reopened, Report, Reports, Stop,
};
use mfdk_rt::params::{Change, Feeder, Flow, Margin, Route, Slot, feed};
use mfdk_rt::replay::{Attempt, End, History, Log};
use mfdk_rt::schedule::{Profile, Schedule, Timing};
use mfdk_rt::setup;
use mfdk_rt::{donor, handoff, hard, opener, pull, replay};
use mfdk_time::{IndexMath, Mxl, Rate};
use mxl_sys::{
    Libmxl, MXL_ERR_INVALID_ARG, MXL_STATUS_OK, mxlFlowConfigInfo, mxlFlowWriter, mxlGrainInfo,
    mxlInstance,
};

mod common;
#[path = "common/func.rs"]
mod func;

const MS: u64 = 1_000_000;
const OUTPUT: &str = "6a1f0c2e-9d3b-4e5a-8f7c-1b2d3e4f5a6b";
const INPUT: &str = "0b9e8d7c-6f5a-4b3c-9d2e-1f0a9b8c7d6e";
const IN: In<Video> = In::new("in");
const OUT: Out<Video> = Out::new("out");
const AUDIO: Out<Audio> = Out::new("out");

fn libmxl() -> Libmxl {
    let runtime = PathBuf::from(env::var_os("MFDK_DOMAIN_RUNTIME").expect("a runtime prefix"));
    // SAFETY: the path names libmxl, whose initialisers need nothing from
    // the caller.
    unsafe { Libmxl::new(runtime.join("lib/libmxl.so.1")) }.expect("libmxl loads")
}

/// A fresh domain directory on tmpfs, removed when the test ends.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn domain_dir(libmxl: &Libmxl, name: &str) -> TempDir {
    let dir = PathBuf::from(format!("/dev/shm/mfdk-rt-{}-{name}", process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = CString::new(dir.to_str().unwrap()).unwrap();
    let mut tmpfs = false;
    // SAFETY: `path` is NUL-terminated and `tmpfs` a valid out-pointer.
    assert_eq!(
        unsafe { libmxl.mxlIsTmpFs(path.as_ptr(), &mut tmpfs) },
        MXL_STATUS_OK
    );
    assert!(tmpfs);
    TempDir(dir)
}

/// A clock that a sleep moves on by the time slept, at once, and that then
/// runs `at` with the instant, so a hard-rt loop runs its ticks without
/// waiting.
struct Virtual<F> {
    now: AtomicU64,
    at: Mutex<F>,
}

impl<F: FnMut(u64) + Send> Virtual<F> {
    fn new(now: u64, at: F) -> Self {
        Virtual {
            now: AtomicU64::new(now),
            at: Mutex::new(at),
        }
    }
}

impl<F: FnMut(u64) + Send> Clock for Virtual<F> {
    fn now(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }

    fn sleep(&self, ns: u64) {
        let now = self.now.fetch_add(ns, Ordering::SeqCst) + ns;
        (self.at.lock().unwrap())(now);
    }
}

fn rate() -> Rate {
    Rate::new(50, 1).unwrap()
}

fn video(id: String, width: u32, height: u32) -> FlowDef {
    FlowDef {
        id,
        label: "test".into(),
        group_hint: "test:video".into(),
        lateness: Some((48 * MS as i64, 30 * MS as i64)),
        its_shift: Vec::new(),
        ordered_merge: false,
        rate: rate(),
        essence: Essence::Video {
            media_type: "video/v210".into(),
            width,
            height,
            scan: Scan::Progressive,
            colorspace: "BT709".into(),
            transfer: "SDR".into(),
        },
    }
}

fn timing() -> Timing {
    Timing {
        margin: 10 * MS,
        hold: 10 * MS,
        window: mfdk_time::WINDOW_NS,
        compute: 2 * MS,
        jitter: 0,
    }
}

fn schedule(math: Mxl<'_>) -> Schedule<Mxl<'_>> {
    Schedule::new(math, rate(), 1, 1, false, Profile::Singleton, timing()).unwrap()
}

/// Params from tick `first`, covering the ticks below `upto`.
fn params<M: IndexMath>(
    schedule: &Schedule<M>,
    first: u64,
    upto: u64,
    now: u64,
) -> (Feeder<u8>, mfdk_rt::params::Taker<u8>) {
    let (mut feeder, taker) = feed::<u8>();
    let slot = Slot {
        from: first,
        params: Some(Box::new(1)),
    };
    let start = schedule.times(first).unwrap().start;
    assert!(feeder.push(slot, start, now).is_ok());
    feeder.cover(upto);
    (feeder, taker)
}

/// Params from tick `first` carrying the margin `changes`, covering
/// every tick.
fn margined<M: IndexMath>(
    schedule: &Schedule<M>,
    first: u64,
    now: u64,
    changes: &[Margin],
) -> (Feeder<u8>, mfdk_rt::params::Taker<u8>) {
    let (mut feeder, taker) = params(schedule, first, 0, now);
    for &change in changes {
        assert!(feeder.margin(change).is_ok());
    }
    feeder.cover(u64::MAX);
    (feeder, taker)
}

/// The due instant of tick `k` under the margin `changes` put in force,
/// from `margin` before the first of them.
fn due_under<M: IndexMath + Copy>(
    schedule: Schedule<M>,
    margin: u64,
    changes: &[Margin],
    k: u64,
) -> u64 {
    let mut s = schedule;
    let m = changes
        .iter()
        .rfind(|c| c.from <= k)
        .map_or(margin, |c| c.margin);
    s.set_margin(m).unwrap();
    s.times(k).unwrap().due
}

/// When each of `n` ticks from `first` runs, back to back from its due
/// under the margin `changes` put in force: a tick due before the one
/// ahead of it runs straight after it.
fn runs_under<M: IndexMath + Copy>(
    schedule: Schedule<M>,
    changes: &[Margin],
    first: u64,
    n: u64,
) -> Vec<(u64, u64)> {
    let mut at = 0;
    (first..first + n)
        .map(|k| {
            at = due_under(schedule, timing().margin, changes, k).max(at);
            (k, at)
        })
        .collect()
}

/// A raise of the margin by three ticks from `first + 3`, and a lowering
/// by one tick from `first + 6`.
fn raise_then_lower(first: u64, tau: u64) -> [Margin; 2] {
    let raised = timing().margin + 3 * tau;
    [
        Margin {
            from: first + 3,
            margin: raised,
        },
        Margin {
            from: first + 6,
            margin: raised - tau,
        },
    ]
}

fn input(fill: Fill) -> InputSpec {
    InputSpec {
        name: "in".into(),
        flow: INPUT.into(),
        format: Format::Video,
        events: false,
        rate: rate(),
        offset: 0,
        floor: None,
        fill,
        constant: vec![],
        channels: 0,
        formats: vec![],
        frame: None,
    }
}

fn output(fill: Fill) -> OutputSpec {
    OutputSpec {
        name: "out".into(),
        def: video(member_flow_id(OUTPUT, 0), 64, 4),
        fill,
        constant: vec![],
        events: None,
    }
}

/// Copies the input's first byte, or for a repeat its last byte flagged,
/// or 0xee without either, into the whole output grain.
fn copy(t: &mut Tick<'_>, _: &u8) -> Outcome {
    let (ins, mut outs) = t.split();
    let byte = match ins.get(IN) {
        Read::Ready(bytes) => bytes[0],
        Read::Filled(bytes) if !bytes.is_empty() => bytes[bytes.len() - 1] | 0x80,
        _ => 0xee,
    };
    outs.get_mut(OUT).fill(byte);
    Outcome::Write
}

fn fates(reports: &mut Reports) -> Vec<(u64, Fate)> {
    let mut fates = vec![];
    while let Some(report) = reports.pop() {
        if let Report::Tick { tick, fate, .. } = report {
            fates.push((tick, fate));
        }
    }
    fates
}

/// The ticks from `first`, `n` of them.
fn every(first: u64, n: usize) -> Vec<u64> {
    (first..first + n as u64).collect()
}

// A black fill is the black picture of the port's flow: a failed read of
// a video input hands `process` its committed flow's black grain, and a
// singleton writes its output's black grain for a tick it withholds. The
// fill of an input whose flow the set has not committed stays an empty
// grain, whether this replica opened the flow or, larger than the input's
// frame cap, did not. The input's v210 grain and
// the output's v210a grain, with its key plane, differ in length, and
// libmxl's slot of each is the length of its black grain.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_black_fill_is_the_black_picture_of_the_flow() {
    let libmxl = libmxl();
    let source = video(INPUT.into(), 96, 4);
    let source_black = black(&source.to_json()).unwrap();
    let keyed = FlowDef {
        essence: Essence::Video {
            media_type: "video/v210a".into(),
            width: 64,
            height: 2,
            scan: Scan::Progressive,
            colorspace: "BT709".into(),
            transfer: "SDR".into(),
        },
        ..video(member_flow_id(OUTPUT, 0), 64, 2)
    };
    let out_black = black(&keyed.to_json()).unwrap();
    // Two lines of two v210 groups, then two key lines of 22 words.
    assert_eq!(out_black.len(), 2 * 256 + 2 * 88);
    assert_eq!(source_black.len(), 4 * 256);
    for (name, cap, entered, want) in [
        ("black", None, true, source_black.clone()),
        ("black-opened", None, false, vec![]),
        ("black-cap", Some((48, 4)), false, vec![]),
    ] {
        let dir = domain_dir(&libmxl, name);
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        // A flow nobody commits to: every read of it fails.
        let _source = domain.grain_writer(&source).unwrap();
        let math = Mxl::new(&libmxl);
        let schedule = schedule(math);
        let start = math.now();
        let first = schedule.first_tick(start, 20 * MS).unwrap();
        let (mut feeder, taker) = params(&schedule, first, first, start);
        let spec = InputSpec {
            frame: cap,
            ..input(Fill::Black)
        };
        if entered {
            let def = domain.flow_def(INPUT).unwrap();
            let judged = judge(
                &spec,
                (rate(), 1),
                digest(&def),
                Some(&def),
                None,
                &[],
                |_| Ok(()),
            );
            let change = Change {
                from: first,
                input: 0,
                state: InputState::Live,
                flow: Some(judged.flow),
                route: None,
            };
            assert!(feeder.change(change).is_ok());
        }
        feeder.cover(first + 3);
        let out = OutputSpec {
            def: keyed.clone(),
            ..output(Fill::Black)
        };
        let (mut lane, mut reports, _opener) = Lane::new(
            &domain,
            schedule,
            1,
            first,
            taker,
            vec![spec],
            vec![out],
            None,
        )
        .unwrap();
        let arrive = schedule.times(first + 3).unwrap().due + MS;
        let end = schedule.times(first + 6).unwrap().due;
        let stop = AtomicBool::new(false);
        let clock = Virtual::new(start, |now| {
            if now >= arrive {
                feeder.cover(u64::MAX);
            }
            stop.store(now >= end, Ordering::Release);
        });
        let mut seen = Vec::new();
        let stopped = hard::run(
            &mut lane,
            |_, t, _| {
                let (ins, mut outs) = t.split();
                let Read::Filled(view) = ins.get(IN) else {
                    panic!("the input is filled");
                };
                seen.push(view.to_vec());
                outs.get_mut(OUT).fill(0x11);
                Outcome::Write
            },
            &clock,
            &stop,
        );
        assert_eq!(stopped, Stop::Stopped);
        assert!(seen.len() >= 5, "{name}: {} ticks", seen.len());
        assert!(seen.iter().all(|v| *v == want), "{name}");
        let source_slot = domain.reader(INPUT, Format::Video, rate()).unwrap().slot();
        assert_eq!(source_slot as usize, source_black.len());
        let fates = fates(&mut reports);
        let filled = fates.iter().find(|f| f.0 == first + 3);
        assert_eq!(
            filled,
            Some(&(first + 3, Fate::Filled(Reason::Preparation))),
            "{fates:?}"
        );
        let r = domain
            .reader(&member_flow_id(OUTPUT, 0), Format::Video, rate())
            .unwrap();
        assert_eq!(r.grain(first + 3).unwrap().payload, &out_black[..]);
        assert!(
            r.grain(first + 2)
                .unwrap()
                .payload
                .iter()
                .all(|&b| b == 0x11)
        );
    }
}

// Two replicas read one input alike: byte-equal grains and the same
// input state and source at every tick, and both commit every tick and
// write the same grains. The set takes the input down at tick 3 and
// refuses its flow at 5, so both hand the author's constant as content,
// not degraded, and read it again from 7. Tick 8's grain is invalid: the
// failed read hands the constant as a fill and degrades the tick, which
// the fence commits through.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn two_replicas_read_one_input_alike() {
    struct Commit;
    impl Fence for Commit {
        fn decide(&mut self, _: &Held, _: u64) -> Option<bool> {
            Some(true)
        }
    }
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "alike");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let replicated =
        || Schedule::new(math, rate(), 1, 1, false, Profile::Replicated, timing()).unwrap();
    let start = math.now();
    let first = replicated().first_tick(start, 20 * MS).unwrap();
    let mut w = domain.grain_writer(&video(INPUT.into(), 64, 4)).unwrap();
    for i in first..first + 8 {
        let mut g = w.open(i).unwrap();
        g.payload().fill(i as u8);
        g.commit().unwrap();
    }
    // An invalid grain fails tick 8's read at once, in time to commit.
    w.write_invalid(first + 8).unwrap();
    let constant = vec![0xc5; 1024];
    let changes = [
        (3, InputState::Filled(Fill::Constant)),
        (5, InputState::Absent),
        (7, InputState::Live),
    ];
    let mut runs = vec![];
    for slot in 0..2 {
        let schedule = replicated();
        let (mut feeder, taker) = params(&schedule, first, first, start);
        for (at, state) in changes {
            let change = Change {
                from: first + at,
                input: 0,
                state,
                flow: None,
                route: None,
            };
            assert!(feeder.change(change).is_ok());
        }
        feeder.cover(u64::MAX);
        let spec = InputSpec {
            constant: constant.clone(),
            ..input(Fill::Constant)
        };
        let out = OutputSpec {
            def: video(member_flow_id(OUTPUT, slot), 64, 4),
            ..output(Fill::None)
        };
        let fence: Box<dyn Fence + Send> = Box::new(Commit);
        let (mut lane, mut reports, _opener) = Lane::new(
            &domain,
            schedule,
            1,
            first,
            taker,
            vec![spec],
            vec![out],
            Some(fence),
        )
        .unwrap();
        // Past tick 8's commit; the ticks after it are not checked.
        let end = schedule.times(first + 10).unwrap().due;
        let stop = AtomicBool::new(false);
        let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
        let mut seen = vec![];
        // A replica's tick thread computes under the denormal mode.
        assert!(mfdk_rt::fpenv::set());
        let stopped = hard::run(
            &mut lane,
            |_, t, _| {
                let tick = t.index() - first;
                if tick > 8 {
                    return Outcome::Write;
                }
                let (ins, mut outs) = t.split();
                let state = ins.input_state(IN);
                let source = ins.source(IN).map(|s| (s.flow.to_owned(), s.offset));
                let read = match ins.get(IN) {
                    Read::Ready(bytes) => (true, bytes.to_vec()),
                    Read::Filled(bytes) => (false, bytes.to_vec()),
                    Read::Missing => panic!("a constant fill always has a view"),
                };
                outs.get_mut(OUT).copy_from_slice(&read.1);
                seen.push((tick, state, source, read));
                Outcome::Write
            },
            &clock,
            &stop,
        );
        assert_eq!(stopped, Stop::Stopped);
        let mut digests = vec![];
        while let Some(report) = reports.pop() {
            if let Report::Tick {
                tick, fate, digest, ..
            } = report
                && tick <= first + 8
            {
                digests.push((tick - first, digest != 0, fate));
            }
        }
        let r = domain
            .reader(&member_flow_id(OUTPUT, slot), Format::Video, rate())
            .unwrap();
        // The ring holds the newest grains only: early ticks may have aged
        // out by the end of the run.
        let written: Vec<Option<Vec<u8>>> = (first..first + 9)
            .map(|i| r.grain(i).ok().map(|g| g.payload.to_vec()))
            .collect();
        runs.push((seen, digests, written));
    }
    let (seen, digests, written) = &runs[0];
    assert_eq!(runs[1], runs[0], "the replicas differ");
    let states: Vec<_> = seen.iter().map(|s| (s.0, s.1, (s.3).0)).collect();
    let (live, down) = (InputState::Live, InputState::Filled(Fill::Constant));
    let absent = InputState::Absent;
    assert_eq!(
        states,
        [
            (0, live, true),
            (1, live, true),
            (2, live, true),
            (3, down, true),
            (4, down, true),
            (5, absent, true),
            (6, absent, true),
            (7, live, true),
            (8, live, false),
        ]
    );
    for (tick, .., (_, bytes)) in seen {
        let grain = vec![(first + tick) as u8; 1024];
        let want = if (3..7).contains(tick) || *tick == 8 {
            &constant
        } else {
            &grain
        };
        assert_eq!(bytes, want, "tick {tick}");
        match &written[*tick as usize] {
            Some(written) => assert_eq!(written, want, "tick {tick}"),
            None => assert!(*tick < 3, "tick {tick} is not readable"),
        }
    }
    let source = Some((INPUT.to_owned(), 0));
    assert!(seen.iter().all(|s| s.2 == source));
    let fates: Vec<_> = digests.iter().map(|d| (d.0, d.2)).collect();
    let committed: Vec<_> = (0..9).map(|t| (t, Fate::Committed)).collect();
    assert_eq!(fates, committed);
    let degraded: Vec<u64> = digests.iter().filter(|d| d.1).map(|d| d.0).collect();
    assert_eq!(degraded, [8], "only the failed read degrades: {digests:?}");
}

/// The content `process` read from input `in` of `format`, `None` for a
/// Missing read.
fn content(t: &mut Tick<'_>, format: Format, events: bool) -> Option<Vec<u8>> {
    let (ins, _) = t.split();
    match (format, events) {
        (Format::Audio, _) => match ins.samples(In::<Audio>::new("in")) {
            Read::Ready(s) | Read::Filled(s) => {
                let bytes = (0..s.channels()).flat_map(|c| s.channel(c).concat());
                Some(bytes.collect())
            }
            Read::Missing => None,
        },
        (_, true) => match ins.events(In::<Event>::new("in")) {
            Read::Ready(e) | Read::Filled(e) => Some(e.events().flatten().copied().collect()),
            Read::Missing => None,
        },
        _ => match ins.get(IN) {
            Read::Ready(b) | Read::Filled(b) => Some(b.to_vec()),
            Read::Missing => None,
        },
    }
}

/// The writer of input `spec`'s flow, created in `domain`: it writes grain
/// or block `i` of the byte given, or for an event input without one a
/// valid grain that holds no envelope.
fn source<'d>(domain: &'d Domain<'_>, spec: &InputSpec) -> Box<dyn FnMut(u64, Option<u8>) + 'd> {
    if spec.format == Format::Audio {
        let def = audio_flow(Rate::new(48000, 1).unwrap());
        let mut w = domain.sample_writer(&def).unwrap();
        return Box::new(move |i, byte| {
            let mut samples = w.open(i * 960..(i + 1) * 960).unwrap();
            for c in 0..samples.channels() {
                for part in samples.channel(c) {
                    part.fill(byte.unwrap());
                }
            }
            samples.commit().unwrap();
        });
    }
    let events = spec.events;
    let mut def = video(INPUT.into(), 64, 4);
    if events {
        def.essence = Essence::Data { max_bytes: 64 };
    }
    let mut w = domain.grain_writer(&def).unwrap();
    Box::new(move |i, byte| {
        let mut g = w.open(i).unwrap();
        match byte {
            Some(byte) if events => EnvelopeWriter::start(g.payload(), 4, 8)
                .push(&[byte; 8])
                .unwrap(),
            _ => g.payload().fill(byte.unwrap_or(0xff)),
        }
        g.commit().unwrap();
    })
}

/// A fence that passes every tick.
struct Commit;

impl Fence for Commit {
    fn decide(&mut self, _: &Held, _: u64) -> Option<bool> {
        Some(true)
    }
}

/// Runs a replica from `start` over ticks 0 to 9 whose input `spec` gets the grains of
/// `grains`, each written before the tick of its number is computed, and is
/// down by the set for ticks 6 and 7. Returns each tick's digest and the
/// content `process` read.
fn over_an_outage(
    libmxl: &Libmxl,
    name: &str,
    start: u64,
    spec: &InputSpec,
    grains: &[(u64, Option<u8>)],
) -> Vec<(u64, Option<Vec<u8>>)> {
    let dir = domain_dir(libmxl, name);
    let domain = Domain::open(libmxl, &dir.0).unwrap();
    let math = Mxl::new(libmxl);
    let schedule = Schedule::new(math, rate(), 1, 1, false, Profile::Replicated, timing()).unwrap();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    // The flow exists on every replica, also where no grain reached it.
    let mut source = source(&domain, spec);
    let (mut feeder, taker) = params(&schedule, first, first, start);
    let down = InputState::Filled(spec.fill);
    for (at, state) in [(6, down), (8, InputState::Live)] {
        let change = Change {
            from: first + at,
            input: 0,
            state,
            flow: None,
            route: None,
        };
        assert!(feeder.change(change).is_ok());
    }
    feeder.cover(u64::MAX);
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![spec.clone()],
        vec![output(Fill::None)],
        Some(Box::new(Commit)),
    )
    .unwrap();
    let end = lane_end(math, first + 11);
    let stop = AtomicBool::new(false);
    let mut write = |tick: u64| {
        for (_, content) in grains.iter().filter(|(g, _)| *g == tick) {
            source(first + tick, *content);
        }
    };
    write(0);
    let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
    let mut seen = vec![];
    assert!(mfdk_rt::fpenv::set());
    let stopped = hard::run(
        &mut lane,
        |_, t, _| {
            let tick = t.index() - first;
            if tick <= 9 {
                seen.push(content(t, spec.format, spec.events));
            }
            write(tick + 1);
            Outcome::Write
        },
        &clock,
        &stop,
    );
    assert_eq!(stopped, Stop::Stopped);
    let mut digests = vec![];
    while let Some(report) = reports.pop() {
        if let Report::Tick { tick, digest, .. } = report
            && tick <= first + 9
        {
            digests.push(digest);
        }
    }
    assert_eq!((digests.len(), seen.len()), (10, 10));
    digests.into_iter().zip(seen).collect()
}

/// When a tick `k` of 50/1 with the margin of [`timing`] is due, at the
/// latest.
fn lane_end(math: Mxl<'_>, k: u64) -> u64 {
    math.time_of(rate(), k + 2)
}

// The input's last grain, 3, reaches one of three replicas; another holds
// grain 2, and a third, as one that joins during the outage, none. Whatever
// the set then does with the input, two replicas whose ticks have equal
// digests handed `process` equal content, so they may both commit it, and
// a tick with digest 0, which commits without a look at the peers, has the
// content of every other replica's. Once the input is back all agree, for
// audio from the first tick after the one whose head follows the gap.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn replicas_that_repeat_other_grains_differ_in_their_digests() {
    let libmxl = libmxl();
    let events = InputSpec {
        format: Format::Data,
        events: true,
        ..input(Fill::Repeat)
    };
    let audio = InputSpec {
        fill: Fill::Repeat,
        ..audio_input()
    };
    for (name, spec) in [
        ("video", input(Fill::Repeat)),
        ("events", events),
        ("audio", audio),
        ("silence", audio_input()),
    ] {
        // One start, so tick `k` has one index on every replica.
        let start = Mxl::new(&libmxl).now();
        let last = |n: u8| (0..n).map(|i| (u64::from(i), Some(i + 1)));
        let run = |slot: &str, n| {
            let grains: Vec<_> = last(n).chain([(8, Some(9)), (9, Some(10))]).collect();
            let dir = format!("outage-{name}-{slot}");
            over_an_outage(&libmxl, &dir, start, &spec, &grains)
        };
        let runs = [run("a", 4), run("b", 3), run("c", 0)];
        for tick in 4..=9 {
            for (i, j) in [(0, 1), (0, 2), (1, 2)] {
                let ((d, x), (e, y)) = (&runs[i][tick], &runs[j][tick]);
                assert!(
                    x == y || (d != e && *d != 0 && *e != 0),
                    "{name}, tick {tick}: replicas {i} and {j} differ under digests {d:x} {e:x}"
                );
            }
        }
        let back = if spec.format == Format::Audio { 9 } else { 8 };
        for tick in back..=9 {
            assert!(
                (runs.iter()).all(|r| r[tick] == runs[0][tick] && r[tick].0 == 0),
                "{name}, tick {tick}"
            );
        }
        let shown = |r: usize| runs[r][7].1.as_ref().map(|c| c.first().copied());
        if spec.format != Format::Audio {
            assert_eq!(
                [shown(0), shown(1)],
                [Some(Some(4)), Some(Some(3))],
                "{name}"
            );
        }
    }
}

// A writer that skips block 4 and commits block 5 leaves zeros under its
// head, which libmxl reads as good. The tick that reads the end of block 4
// is a failed read under a digest of its own, so the replica does not
// commit it as its peer does, which has a source without the gap. Once a
// tick starts past the first head after the gap both read alike.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_replica_reads_no_samples_its_writer_skipped() {
    let libmxl = libmxl();
    let spec = InputSpec {
        offset: 480,
        ..audio_input()
    };
    let start = Mxl::new(&libmxl).now();
    let run = |name, skipped| {
        let blocks = (0..10).filter(|b| Some(*b) != skipped);
        let blocks: Vec<_> = blocks.map(|b| (b, Some(b as u8 + 1))).collect();
        over_an_outage(&libmxl, name, start, &spec, &blocks)
    };
    let [whole, gap] = [run("no-gap", None), run("gap", Some(4))];
    let digests = |r: &[(u64, _)]| [2, 3, 4, 5, 8, 9].map(|k: usize| r[k].0 == 0);
    assert_eq!(digests(&whole), [true; 6]);
    assert_eq!(digests(&gap), [true, true, false, false, true, true]);
    // Not the half block of zeros: the fill, which has no samples before
    // the set committed a flow.
    assert_eq!(gap[5].1, Some(vec![]));
    assert_eq!(gap[8..], whole[8..]);
}

// A grain written over while `process` uses it, or used once its slot can
// be written again, makes its tick suspect: the replica withholds it though
// the read was good and the fence passes the tick. No later tick repeats
// the grain. The flow publishes an earliest commit just before a tick is
// due after its start, so at every rate a grain read a whole ring behind its
// tick is past its time at the due and one a grain newer is not. The input's
// flow ends after tick 1, and ticks 2 and 3 repeat: a ring less one grain
// behind, the grain tick 2 repeats is past its time too, and tick 3 does
// not repeat the copy tick 2 made of it.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_tick_whose_grain_goes_bad_in_use_is_suspect() {
    for (n, d) in [(25, 1), (50, 1), (60_000, 1001)] {
        goes_bad_in_use(Rate::new(n, d).unwrap());
    }
}

fn goes_bad_in_use(rate: Rate) {
    let libmxl = libmxl();
    let math = Mxl::new(&libmxl);
    let run = |name: &str, behind: fn(u64) -> u64, over: bool| {
        let dir = domain_dir(&libmxl, name);
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let schedule =
            Schedule::new(math, rate, 1, 1, false, Profile::Replicated, timing()).unwrap();
        let start = math.now();
        let first = schedule.first_tick(start, 20 * MS).unwrap();
        let times = schedule.times(first).unwrap();
        // A microsecond early, past the rounding of a tick's times.
        let earliest = (times.due - times.start) as i64 - 1000;
        let flow = |def| FlowDef {
            rate,
            lateness: Some((earliest, earliest)),
            ..def
        };
        let source = Holder::new(&libmxl, &dir.0, &flow(video(INPUT.into(), 64, 4)));
        let reader = domain.reader(INPUT, Format::Video, rate).unwrap();
        let ring = reader.depth() + 1;
        drop(reader);
        let offset = behind(ring);
        source.commit(first - offset);
        source.commit(first - offset + 1);
        let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
        let spec = InputSpec {
            offset,
            rate,
            ..input(Fill::Repeat)
        };
        let mut out = output(Fill::None);
        out.def = flow(out.def);
        let (mut lane, mut reports, _opener) = Lane::new(
            &domain,
            schedule,
            1,
            first,
            taker,
            vec![spec],
            vec![out],
            Some(Box::new(Commit)),
        )
        .unwrap();
        let end = math.time_of(rate, first + 5);
        let stop = AtomicBool::new(false);
        let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
        let mut repeated = vec![];
        assert!(mfdk_rt::fpenv::set());
        let process = |_, t: &mut Tick<'_>, _: &u8| {
            let tick = t.index() - first;
            let got = content(t, Format::Video, false).unwrap();
            if tick == 1 && over {
                source.commit(first + 1 + ring);
            } else if tick == 2 || tick == 3 {
                repeated.push(!got.is_empty());
            }
            Outcome::Write
        };
        assert_eq!(hard::run(&mut lane, process, &clock, &stop), Stop::Stopped);
        let fates = fates(&mut reports).into_iter().take(3);
        (fates.map(|(_, fate)| fate).collect::<Vec<_>>(), repeated)
    };
    let good = Fate::Committed;
    let bad = Fate::Withheld(Reason::Suspect);
    let none = |_| 0;
    assert_eq!(
        run("used-good", none, false),
        (vec![good; 3], vec![true; 2])
    );
    assert_eq!(
        run("used-over", none, true),
        (vec![good, bad, good], vec![false; 2])
    );
    assert_eq!(
        run("used-last", |ring| ring - 1, false),
        (vec![good, good, bad], vec![true, false])
    );
    assert_eq!(
        run("used-late", |ring| ring, false),
        (vec![bad, bad, good], vec![false; 2])
    );
}

/// What withholds a tick beside the grain that went bad in it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Beside {
    Nothing,
    Late,
    Preparation,
    Fpenv,
}

/// What leaves the state of the function wrong from tick 1 on.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Wrong {
    /// The grain it used was written over meanwhile.
    Outlived,
    /// The source skipped the grain, so its read failed.
    Failed,
    /// Nothing but the denormal mode.
    Mode,
}

/// Each tick the fence was handed, and [`Held::suspect`] of it.
struct Asked(Arc<Mutex<Vec<(u64, u64)>>>);

impl Fence for Asked {
    fn decide(&mut self, held: &Held, _: u64) -> Option<bool> {
        self.ask(held);
        Some(true)
    }

    fn ask(&mut self, held: &Held) -> bool {
        let mut asked = self.0.lock().unwrap();
        if asked.last().is_none_or(|last| last.0 < held.tick) {
            asked.push((held.tick, held.suspect));
        }
        true
    }
}

/// A [`Lockstep`] that runs `.1` with the instant of each reading.
struct Driven<F>(Lockstep, F);

impl<F: Fn(u64) + Send + Sync> Clock for Driven<F> {
    fn now(&self) -> u64 {
        let now = self.0.now();
        (self.1)(now);
        now
    }

    fn sleep(&self, ns: u64) {
        self.0.sleep(ns);
    }
}

// A state carried from tick to tick keeps the bad grain of tick 1, or the
// fill of its failed read, or what it computed without the denormal mode,
// whatever else withholds the tick, and the fence decides only ticks computed in
// time, with params and in the denormal mode. So the next tick it is
// handed names the end of tick 1, on every host. An audio lane, which reads
// no grains, has its function call tick 1 suspect.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_fence_learns_of_a_suspect_tick_whatever_withholds_it() {
    for beside in [
        Beside::Nothing,
        Beside::Late,
        Beside::Preparation,
        Beside::Fpenv,
    ] {
        for (host, pulled, audio) in [
            ("hard", false, false),
            ("pull", true, false),
            ("pull-audio", true, true),
        ] {
            learns_of_a_suspect_tick(host, pulled, audio, beside, Wrong::Outlived);
        }
    }
    for (host, pulled) in [("hard", false), ("pull", true)] {
        for beside in [Beside::Late, Beside::Preparation] {
            learns_of_a_suspect_tick(host, pulled, false, beside, Wrong::Failed);
        }
        learns_of_a_suspect_tick(host, pulled, false, Beside::Fpenv, Wrong::Mode);
    }
}

fn learns_of_a_suspect_tick(host: &str, pulled: bool, audio: bool, beside: Beside, wrong: Wrong) {
    let name = format!("told-{host}-{beside:?}-{wrong:?}");
    let libmxl = libmxl();
    let math = Mxl::new(&libmxl);
    let dir = domain_dir(&libmxl, &name);
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let (domain_rate, block, out) = if audio {
        (Rate::new(48000, 1).unwrap(), 960, audio_output())
    } else {
        (rate(), 1, output(Fill::None))
    };
    let replicated = Profile::Replicated;
    let schedule = Schedule::new(math, domain_rate, block, 1, audio, replicated, timing()).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let bad = schedule.times(first + 1).unwrap();
    let source = Holder::new(&libmxl, &dir.0, &video(INPUT.into(), 64, 4));
    let reader = domain.reader(INPUT, Format::Video, rate()).unwrap();
    let ring = reader.depth() + 1;
    drop(reader);
    for i in (0..5).filter(|i| (*i, wrong) != (1, Wrong::Failed)) {
        source.commit(first + i);
    }
    let covered = match beside {
        Beside::Preparation => first + 1,
        _ => u64::MAX,
    };
    let (feeder, taker) = params(&schedule, first, covered, start);
    let feeder = Mutex::new(feeder);
    let inputs = if audio {
        vec![]
    } else {
        vec![input(Fill::Repeat)]
    };
    let asked = Arc::default();
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        inputs,
        vec![out],
        Some(Box::new(Asked(Arc::clone(&asked)))),
    )
    .unwrap();
    let end = schedule.times(first + 5).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Driven(Lockstep::new(start, 1 + usize::from(pulled)), |now| {
        if now > bad.due + 3 * MS {
            feeder.lock().unwrap().cover(u64::MAX);
        }
        stop.store(now >= end, Ordering::Release);
    });
    assert!(mfdk_rt::fpenv::set());
    let process = |t: &mut Tick<'_>| {
        assert!(mfdk_rt::fpenv::set());
        let tick = t.index() / block - first;
        if !audio {
            content(t, Format::Video, false).unwrap();
        }
        if tick == 1 {
            if wrong == Wrong::Outlived {
                source.commit(first + 1 + ring);
            }
            match beside {
                Beside::Late => clock.sleep_until(bad.bound + MS, 20 * MS),
                Beside::Fpenv => mfdk_rt::fpenv::clear(),
                _ => {}
            }
            if audio {
                return Outcome::Suspect("device");
            }
        }
        Outcome::Write
    };
    let stopped = if pulled {
        pull::run(
            &mut lane,
            &clock,
            &stop,
            || clock.0.thread(),
            |puller| {
                let _leave = Leave(&clock.0);
                loop {
                    let mut tick = match puller.next_tick() {
                        Ok(tick) => tick,
                        Err(stop) => return stop,
                    };
                    if let Err(stop) = tick.run(|t, _| process(t)) {
                        return stop;
                    }
                    tick.commit();
                }
            },
        )
    } else {
        hard::run(&mut lane, |_, t, _| process(t), &clock, &stop)
    };
    assert_eq!(stopped, Stop::Stopped, "{name}");
    let reason = match beside {
        Beside::Nothing => Reason::Suspect,
        Beside::Late => Reason::Late,
        Beside::Preparation => Reason::Preparation,
        Beside::Fpenv => Reason::Fpenv,
    };
    let fates = fates(&mut reports);
    assert!(
        fates.contains(&(first + 1, Fate::Withheld(reason))),
        "{name}: {fates:?}"
    );
    let asked = asked.lock().unwrap();
    assert_eq!(asked[0], (first, 0), "{name}");
    let next = asked.iter().find(|(tick, _)| *tick > first + 1);
    // A tick after it can be bad too: its newest is named.
    assert!(next.is_some_and(|n| n.1 >= bad.end), "{name}: {asked:?}");
    // In time, tick 1 is handed over; it names none before it.
    let own = asked.iter().find(|(tick, _)| *tick == first + 1);
    let named = (beside == Beside::Nothing).then_some(0);
    assert_eq!(own.map(|o| o.1), named, "{name}: {asked:?}");
}

/// Runs a replica over ticks 0 to 8 on audio flows whose sources write each
/// block 35 ms before its tick is due. The input reads `INPUT`, and from
/// tick 5 on what `change` says; the source of `flow` skips block `skipped`
/// and writes nothing until the next. Returns what each tick found.
fn audio_change(
    name: &str,
    flow: &str,
    skipped: Option<u64>,
    changes: impl Fn(&FlowDef) -> Vec<(u64, Option<Flow>, Option<Route>)>,
    ahead: Option<Route>,
) -> Vec<Found> {
    let libmxl = libmxl();
    let math = Mxl::new(&libmxl);
    let dir = domain_dir(&libmxl, name);
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let schedule = Schedule::new(math, rate(), 1, 1, false, Profile::Replicated, timing()).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let def = |id: &str| FlowDef {
        id: id.into(),
        ..audio_flow(Rate::new(48_000, 1).unwrap())
    };
    let ids: &[&str] = if flow == INPUT {
        &[INPUT]
    } else {
        &[INPUT, flow]
    };
    let sources: Vec<_> = ids
        .iter()
        .map(|id| (*id, Holder::new(&libmxl, &dir.0, &def(id))))
        .collect();
    // The heads before tick 0: at its start as the flows open.
    for (_, source) in &sources {
        source.commit_samples(first * 960, 480);
    }
    let (mut feeder, taker) = params(&schedule, first, first, start);
    if let Some(route) = ahead {
        assert!(feeder.announce(0, route));
    }
    for (at, flow, route) in changes(&def(flow)) {
        let change = Change {
            from: first + at,
            input: 0,
            state: InputState::Live,
            flow,
            route,
        };
        assert!(feeder.change(change).is_ok());
    }
    feeder.cover(u64::MAX);
    let (mut lane, mut reports, opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![audio_input()],
        vec![output(Fill::None)],
        Some(Box::new(Commit)),
    )
    .unwrap();
    let write = |block: u64| {
        for (id, source) in &sources {
            if *id != flow || Some(block) != skipped {
                source.commit_samples((first + block + 1) * 960, 960);
            }
        }
    };
    write(0);
    let end = schedule.times(first + 9).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
    assert!(mfdk_rt::fpenv::set());
    thread::scope(|s| {
        s.spawn(|| opener::run(opener, &stop));
        let process = |_, t: &mut Tick<'_>, _: &u8| {
            let tick = t.index() - first;
            // The clock is virtual: this gives the opener time.
            if tick == 0 {
                thread::sleep(Duration::from_millis(500));
            }
            content(t, Format::Audio, false);
            write(tick + 1);
            Outcome::Write
        };
        assert_eq!(hard::run(&mut lane, process, &clock, &stop), Stop::Stopped);
    });
    let mut founds = vec![];
    while let Some(report) = reports.pop() {
        if let Report::Read { found, .. } = report {
            founds.push(found);
        }
    }
    founds.truncate(9);
    founds
}

/// The flow of `def`, committed at `hz`.
fn judged(def: &FlowDef, hz: i64) -> Option<Flow> {
    Some(Flow::Judged {
        digest: digest(&def.to_json()),
        rate: Some(Rate::new(hz, 1).unwrap()),
        frame: None,
        fill: vec![0; hz as usize / 50 * 4],
    })
}

// A flow opened ahead of its activation is watched while it waits: a block
// its source skipped before the change is a gap, so the first tick on the
// flow fails though the head is past its end. Without a gap it reads.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_flow_opened_ahead_is_watched_for_gaps_until_its_tick() {
    const NEXT: &str = "7c1f6a52-2f0e-4f43-9d0a-1f3f6f5f7b11";
    let route = || Route {
        at: 1,
        flow: Some(NEXT.into()),
    };
    let run = |name, skipped| {
        let changes = |def: &FlowDef| vec![(5, judged(def, 48_000), Some(route()))];
        audio_change(name, NEXT, skipped, changes, Some(route()))
    };
    assert_eq!(run("ahead-whole", None)[5..], [Found::Good; 4]);
    let gap = run("ahead-gap", Some(4));
    assert!(
        matches!(gap[5], Found::Failed(Failure::Stale { .. })),
        "{gap:?}"
    );
    assert_eq!(gap[6..], [Found::Good; 3]);
}

// The head of a flow is judged at the flow's own rate: while the set still
// has the input at 96 kHz committed, the head of the 48 kHz flow the
// reader is on is not behind, so the ticks read from the change on.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_audio_input_reads_from_the_tick_its_rate_drops_at() {
    let changes = |def: &FlowDef| {
        let other = FlowDef {
            rate: Rate::new(96_000, 1).unwrap(),
            ..audio_flow(def.rate)
        };
        vec![
            (0, judged(&other, 96_000), None),
            (5, judged(def, 48_000), None),
        ]
    };
    let found = audio_change("rate-drop", INPUT, None, changes, None);
    assert_eq!(found[5..], [Found::Good; 4], "{found:?}");
}

// A valid grain that holds no envelope fails its read, and the repeat still
// hands the events of the last grain that held one.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_grain_without_an_envelope_leaves_the_repeated_events() {
    let libmxl = libmxl();
    let spec = InputSpec {
        format: Format::Data,
        events: true,
        ..input(Fill::Repeat)
    };
    let grains = [(0, Some(1)), (1, Some(2)), (2, None), (8, Some(9))];
    let start = Mxl::new(&libmxl).now();
    let seen = over_an_outage(&libmxl, "no-envelope", start, &spec, &grains);
    for (tick, want) in [(1, 2), (2, 2), (3, 2), (7, 2), (8, 9)] {
        assert_eq!(seen[tick].1, Some(vec![want; 8]), "tick {tick}");
    }
}

// An input is routed to another flow of the same format, whose reader the
// opener opens ahead beside the one in use: the tick the route starts at
// reads the new flow and none is missed or repeated. The route that names no
// flow closes the input from its tick on, and the next one opens it again,
// its first tick read. That route was announced for another flow before, and
// its flow is created again once opened: what is read is the newest flow
// announced, as it is then. An output disabled for two ticks has nothing
// written of them, while they are still computed, and the tick it is enabled
// again from is written.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_input_and_an_output_switch_at_their_tick() {
    let ntsc = Rate::new(60000, 1001).unwrap();
    switches("route-50p", rate(), Scan::Progressive);
    switches("route-5994p", ntsc, Scan::Progressive);
    // Interlaced, the input and the output run at the field rate, two
    // indices a frame.
    switches("route-50i", rate(), Scan::Tff);
}

fn switches(name: &str, rate: Rate, scan: Scan) {
    const NEXT: &str = "7c1f6a52-2f0e-4f43-9d0a-1f3f6f5f7b11";
    const WRONG: &str = "7c1f6a52-2f0e-4f43-9d0a-1f3f6f5f7b12";
    const LAST: &str = "7c1f6a52-2f0e-4f43-9d0a-1f3f6f5f7b13";
    let flow = |id: &str| {
        let mut def = video(id.into(), 64, 4);
        def.rate = rate;
        let Essence::Video { scan: s, .. } = &mut def.essence else {
            unreachable!()
        };
        *s = scan;
        def
    };
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, name);
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    // A source is a process of its own, with an instance of its own.
    let upstream = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = Schedule::new(math, rate, 1, 1, false, Profile::Singleton, timing()).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let source = |id: &str, byte: u8| {
        let mut w = upstream.grain_writer(&flow(id)).unwrap();
        for i in 0..9 {
            let mut g = w.open(first + i).unwrap();
            g.payload().fill(byte + i as u8);
            g.commit().unwrap();
        }
        w
    };
    let _writers = [(INPUT, 0xa0), (NEXT, 0xb0), (WRONG, 0xd0)].map(|(id, b)| source(id, b));
    let mut last = Some(source(LAST, 0xc0));
    let (mut feeder, taker) = params(&schedule, first, first, start);
    let input = InputSpec {
        rate,
        ..input(Fill::Empty)
    };
    let out = OutputSpec {
        def: flow(&member_flow_id(OUTPUT, 0)),
        ..output(Fill::None)
    };
    let (mut lane, mut reports, opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![input],
        vec![out],
        None,
    )
    .unwrap();
    let route = |at, flow: Option<&str>| Route {
        at,
        flow: flow.map(str::to_owned),
    };
    assert!(feeder.announce(0, route(1, Some(NEXT))));
    for (from, route) in [
        (2, route(1, Some(NEXT))),
        (5, route(2, None)),
        (7, route(3, Some(LAST))),
    ] {
        let change = Change {
            from: first + from,
            input: 0,
            state: InputState::Live,
            flow: None,
            route: Some(route),
        };
        assert!(feeder.change(change).is_ok());
    }
    assert!(feeder.enable(0, first + 3, false));
    assert!(feeder.enable(0, first + 5, true));
    feeder.cover(u64::MAX);
    let end = schedule.times(first + 9).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
    // The clock is virtual, so this gives the opener time and makes no tick
    // late.
    let opened = || std::thread::sleep(std::time::Duration::from_millis(500));
    let mut seen = vec![];
    std::thread::scope(|s| {
        s.spawn(|| opener::run(opener, &stop));
        let stopped = hard::run(
            &mut lane,
            |_, t, _| {
                let tick = t.index() - first;
                match tick {
                    0 => opened(),
                    1 => {
                        assert!(feeder.announce(0, route(3, Some(WRONG))));
                        opened();
                    }
                    2 => {
                        assert!(feeder.announce(0, route(3, Some(LAST))));
                        opened();
                    }
                    3 => {
                        last = None;
                        last = Some(source(LAST, 0xe0));
                        opened();
                    }
                    // The lane gives the old reader back between ticks.
                    4 => opened(),
                    _ => {}
                }
                let (ins, mut outs) = t.split();
                let read = match ins.get(IN) {
                    Read::Ready(bytes) => bytes.first().copied(),
                    _ => None,
                };
                outs.get_mut(OUT).fill(tick as u8 + 1);
                if tick < 9 {
                    seen.push(read);
                }
                Outcome::Write
            },
            &clock,
            &stop,
        );
        assert_eq!(stopped, Stop::Stopped);
    });
    assert_eq!(
        seen[..5],
        [0xa0, 0xa1, 0xb2, 0xb3, 0xb4].map(Some),
        "{name}"
    );
    assert_eq!(seen[5..7], [None; 2], "{name}: closed");
    assert_eq!(seen[7..], [0xe7, 0xe8].map(Some), "{name}: open again");
    let mut fates = vec![];
    while let Some(report) = reports.pop() {
        match report {
            Report::Tick { tick, fate, .. } if tick < first + 9 => fates.push(fate),
            Report::WriteFailed { .. } => panic!("{report:?}"),
            _ => {}
        }
    }
    assert_eq!(fates, [Fate::Committed; 9]);
    let r = domain
        .reader(&member_flow_id(OUTPUT, 0), Format::Video, rate)
        .unwrap();
    let written = |i: u64| r.grain(first + i).ok().map(|g| g.payload[0]);
    let written: Vec<_> = (0..9).map(written).collect();
    let on = |i: u8| Some(i + 1);
    let expected = [on(0), on(1), on(2), None, None, on(5), on(6), on(7), on(8)];
    assert_eq!(written, expected, "{name}");
}

// An input without a flow asks for it and is routed to another before the
// opener answers: the flow opened for the route it left is handed back, and
// the input reads the one it is routed to.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_answer_for_the_route_an_input_left_is_not_taken() {
    const NEXT: &str = "7c1f6a52-2f0e-4f43-9d0a-1f3f6f5f7b16";
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "route-left");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let upstream = Domain::open(&libmxl, &dir.0).unwrap();
    let schedule = schedule(Mxl::new(&libmxl));
    let start = Mxl::new(&libmxl).now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let source = |id: &str, byte: u8| {
        let mut w = upstream.grain_writer(&video(id.into(), 64, 4)).unwrap();
        for i in 0..6 {
            let mut g = w.open(first + i).unwrap();
            g.payload().fill(byte);
            g.commit().unwrap();
        }
        w
    };
    let (mut feeder, taker) = params(&schedule, first, first, start);
    let (ins, outs) = (vec![input(Fill::Empty)], vec![output(Fill::None)]);
    let (mut lane, _reports, opener) =
        Lane::new(&domain, schedule, 1, first, taker, ins, outs, None).unwrap();
    let route = Route {
        at: 1,
        flow: Some(NEXT.to_owned()),
    };
    assert!(feeder.announce(0, route.clone()));
    let change = Change {
        from: first + 2,
        input: 0,
        state: InputState::Live,
        flow: None,
        route: Some(route),
    };
    assert!(feeder.change(change).is_ok());
    feeder.cover(u64::MAX);
    let end = schedule.times(first + 6).unwrap().due;
    let stop = AtomicBool::new(false);
    let serve = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
    let mut writers = vec![];
    let mut seen = vec![];
    std::thread::scope(|s| {
        s.spawn(|| {
            while !serve.load(Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            opener::run(opener, &stop)
        });
        hard::run(
            &mut lane,
            |_, t, _| {
                let tick = t.index() - first;
                if tick == 2 {
                    // Both flows are there once the opener reads the request
                    // made before the route.
                    writers.extend([source(INPUT, 0xa0), source(NEXT, 0xb0)]);
                    serve.store(true, Ordering::Release);
                }
                if tick < 5 {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
                let (ins, mut outs) = t.split();
                if let (Read::Ready(bytes), true) = (ins.get(IN), tick < 6) {
                    seen.push(bytes[0]);
                }
                outs.get_mut(OUT).fill(1);
                Outcome::Write
            },
            &clock,
            &stop,
        );
    });
    assert_eq!(seen, [0xb0; 3]);
}

// A route to a flow of another rate or another format than the input's opens
// no reader: from its tick on every read fails and the reason is reported,
// while every tick is still computed and written. The route back is read
// from its first tick.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_route_to_a_flow_the_input_cannot_read_fails_its_reads_alone() {
    const OTHER: &str = "7c1f6a52-2f0e-4f43-9d0a-1f3f6f5f7b14";
    const BACK: &str = "7c1f6a52-2f0e-4f43-9d0a-1f3f6f5f7b15";
    let libmxl = libmxl();
    for name in ["route-rate", "route-format"] {
        let dir = domain_dir(&libmxl, name);
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let upstream = Domain::open(&libmxl, &dir.0).unwrap();
        let schedule = schedule(Mxl::new(&libmxl));
        let start = Mxl::new(&libmxl).now();
        let first = schedule.first_tick(start, 20 * MS).unwrap();
        let _writers = [INPUT, BACK].map(|id| {
            let mut w = upstream.grain_writer(&video(id.into(), 64, 4)).unwrap();
            for i in 0..9 {
                w.open(first + i).unwrap().commit().unwrap();
            }
            w
        });
        let audio = FlowDef {
            id: OTHER.into(),
            ..audio_flow(Rate::new(48000, 1).unwrap())
        };
        let slow = FlowDef {
            rate: Rate::new(25, 1).unwrap(),
            ..video(OTHER.into(), 64, 4)
        };
        let _other = match name {
            "route-rate" => (Some(upstream.grain_writer(&slow).unwrap()), None),
            _ => (None, Some(upstream.sample_writer(&audio).unwrap())),
        };
        let (mut feeder, taker) = params(&schedule, first, first, start);
        let (ins, outs) = (vec![input(Fill::Empty)], vec![output(Fill::None)]);
        let (mut lane, mut reports, opener) =
            Lane::new(&domain, schedule, 1, first, taker, ins, outs, None).unwrap();
        let route = |at, flow: &str| Route {
            at,
            flow: Some(flow.to_owned()),
        };
        assert!(feeder.announce(0, route(1, OTHER)));
        for (from, route) in [(2, route(1, OTHER)), (6, route(2, BACK))] {
            let change = Change {
                from: first + from,
                input: 0,
                state: InputState::Live,
                flow: None,
                route: Some(route),
            };
            assert!(feeder.change(change).is_ok());
        }
        feeder.cover(u64::MAX);
        let end = schedule.times(first + 9).unwrap().due;
        let stop = AtomicBool::new(false);
        let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
        let mut seen = vec![];
        std::thread::scope(|s| {
            s.spawn(|| opener::run(opener, &stop));
            let stopped = hard::run(
                &mut lane,
                |_, t, _| {
                    let tick = t.index() - first;
                    if tick == 3 {
                        assert!(feeder.announce(0, route(2, BACK)));
                    }
                    if tick < 5 {
                        std::thread::sleep(std::time::Duration::from_millis(300));
                    }
                    let (ins, mut outs) = t.split();
                    if tick < 9 {
                        seen.push(matches!(ins.get(IN), Read::Ready(_)));
                    }
                    outs.get_mut(OUT).fill(1);
                    Outcome::Write
                },
                &clock,
                &stop,
            );
            assert_eq!(stopped, Stop::Stopped);
        });
        let read = [true, true, false, false, false, false, true, true, true];
        assert_eq!(seen, read, "{name}");
        let mut fates = vec![];
        let mut refused = false;
        while let Some(report) = reports.pop() {
            match report {
                Report::Tick { tick, fate, .. } if tick < first + 9 => fates.push(fate),
                _ => {}
            }
        }
        while let Some((input, _)) = reports.refused() {
            refused |= input == 0;
        }
        assert!(refused, "{name}: no reason reported");
        assert_eq!(fates, [Fate::Committed; 9], "{name}");
    }
}

// Three replicas judge the flow the set committed for their input, whose
// definition the entry carries, and `accept` refuses it from tick 3. One
// replica reads that flow, one never opened any flow, and one reads a flow
// of the same id with another geometry. From tick 3 all three read the
// input Absent, its black fill rendered from the committed definition, not
// from their own flow's, and handed over as content, not degraded, and
// write the same grains. Before it, the replica without a flow has no
// black to render, and its reads fail.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn replicas_refuse_one_flow_alike_and_read_it_absent() {
    struct Commit;
    impl Fence for Commit {
        fn decide(&mut self, _: &Held, _: u64) -> Option<bool> {
            Some(true)
        }
    }
    let libmxl = libmxl();
    let dirs = ["refuse-set", "refuse-none", "refuse-other"].map(|n| domain_dir(&libmxl, n));
    let domains: Vec<Domain<'_>> = dirs
        .iter()
        .map(|d| Domain::open(&libmxl, &d.0).unwrap())
        .collect();
    let math = Mxl::new(&libmxl);
    let replicated =
        || Schedule::new(math, rate(), 1, 1, false, Profile::Replicated, timing()).unwrap();
    let start = math.now();
    let first = replicated().first_tick(start, 20 * MS).unwrap();
    let other = video(INPUT.into(), 48, 4);
    let mut writers = vec![];
    for (domain, def, byte) in [
        (&domains[0], video(INPUT.into(), 64, 4), None),
        (&domains[2], other, Some(0x77)),
    ] {
        let mut w = domain.grain_writer(&def).unwrap();
        // The ring's readable history is nine grains: ticks 0 to 8.
        for i in first..first + 9 {
            let mut g = w.open(i).unwrap();
            g.payload().fill(byte.unwrap_or(i as u8));
            g.commit().unwrap();
        }
        writers.push(w);
    }
    let committed = domains[0].flow_def(INPUT).unwrap();
    let refuse = |def: &mfdk_describe::describe::FlowDef| match def.0["frame_width"].as_u64() {
        Some(64) => Err(Refuse::new("width_64")),
        _ => Ok(()),
    };
    let mut runs = vec![];
    for (slot, domain) in (0..).zip(&domains) {
        let schedule = replicated();
        let (mut feeder, taker) = params(&schedule, first, first, start);
        let spec = input(Fill::Black);
        let own = domain.flow_def(INPUT).ok();
        let judged = judge(
            &spec,
            (rate(), 1),
            digest(&committed),
            Some(&committed),
            own.as_deref(),
            &[],
            refuse,
        );
        assert_eq!(
            judged.refused.as_ref().map(Refusal::reason),
            Some("width_64")
        );
        let change = Change {
            from: first + 3,
            input: 0,
            state: InputState::Absent,
            flow: Some(judged.flow),
            route: None,
        };
        assert!(feeder.change(change).is_ok());
        feeder.cover(u64::MAX);
        let out = OutputSpec {
            def: video(member_flow_id(OUTPUT, slot), 64, 4),
            ..output(Fill::None)
        };
        let fence: Box<dyn Fence + Send> = Box::new(Commit);
        let (mut lane, mut reports, _opener) = Lane::new(
            domain,
            schedule,
            1,
            first,
            taker,
            vec![spec],
            vec![out],
            Some(fence),
        )
        .unwrap();
        let end = schedule.times(first + 10).unwrap().due;
        let stop = AtomicBool::new(false);
        let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
        let mut seen = vec![];
        assert!(mfdk_rt::fpenv::set());
        let stopped = hard::run(
            &mut lane,
            |_, t, _| {
                let tick = t.index() - first;
                let (ins, mut outs) = t.split();
                let state = ins.input_state(IN);
                let read = match ins.get(IN) {
                    Read::Ready(bytes) => (true, bytes.to_vec()),
                    Read::Filled(bytes) => (false, bytes.to_vec()),
                    Read::Missing => panic!("a black fill always has a view"),
                };
                let n = read.1.len();
                outs.get_mut(OUT)[..n].copy_from_slice(&read.1);
                if tick <= 8 {
                    seen.push((tick, state, read));
                }
                Outcome::Write
            },
            &clock,
            &stop,
        );
        assert_eq!(stopped, Stop::Stopped);
        let mut degraded = vec![];
        while let Some(report) = reports.pop() {
            if let Report::Tick {
                tick, fate, digest, ..
            } = report
                && tick <= first + 8
            {
                assert_eq!(fate, Fate::Committed, "tick {}", tick - first);
                degraded.push((tick - first, digest != 0));
            }
        }
        let r = domain
            .reader(&member_flow_id(OUTPUT, slot), Format::Video, rate())
            .unwrap();
        let written: Vec<_> = (first + 3..first + 9)
            .map(|i| r.grain(i).unwrap().payload.to_vec())
            .collect();
        runs.push((seen, degraded, written));
    }
    let black = black(&committed).unwrap();
    assert_eq!(black.len(), 1024);
    for (slot, (seen, degraded, written)) in runs.iter().enumerate() {
        assert_eq!(seen.len(), 9, "replica {slot}");
        for (tick, state, (ready, bytes)) in seen {
            let want: (InputState, bool, Vec<u8>) = match (slot, *tick) {
                (_, 3..) => (InputState::Absent, true, black.clone()),
                (0, t) => (InputState::Live, true, vec![(first + t) as u8; 1024]),
                (1, _) => (InputState::Live, false, vec![]),
                _ => (InputState::Live, true, vec![0x77; 512]),
            };
            assert_eq!(
                (*state, *ready, bytes),
                (want.0, want.1, &want.2),
                "{slot} {tick}"
            );
        }
        let failed: Vec<u64> = degraded.iter().filter(|d| d.1).map(|d| d.0).collect();
        let want: &[u64] = if slot == 1 { &[0, 1, 2] } else { &[] };
        assert_eq!(failed, want, "replica {slot}");
        assert!(written.iter().all(|w| *w == black), "replica {slot}");
    }
    drop(writers);
}

// The input's flow is created again after the set committed it. One
// replica still holds its reader of the old flow, whose head no longer
// moves; the other holds none, as its domain has no flow of the input,
// the state a detach leaves too. Their reads
// fail alike: each hands the committed flow's black as its fill, and
// their failed digests are equal, so the fence can commit those ticks
// through rather than every replica withholding them.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn replicas_on_the_old_reader_and_on_none_fail_alike() {
    struct Commit;
    impl Fence for Commit {
        fn decide(&mut self, _: &Held, _: u64) -> Option<bool> {
            Some(true)
        }
    }
    let libmxl = libmxl();
    let dirs = ["recreate-old", "recreate-none"].map(|n| domain_dir(&libmxl, n));
    let domains: Vec<Domain<'_>> = dirs
        .iter()
        .map(|d| Domain::open(&libmxl, &d.0).unwrap())
        .collect();
    let math = Mxl::new(&libmxl);
    let replicated =
        || Schedule::new(math, rate(), 1, 1, false, Profile::Replicated, timing()).unwrap();
    let start = math.now();
    let first = replicated().first_tick(start, 20 * MS).unwrap();
    let def = video(INPUT.into(), 64, 4);
    let write = |w: &mut GrainWriter<'_, '_>, ticks: Range<u64>, byte: Option<u8>| {
        for i in ticks {
            let mut g = w.open(i).unwrap();
            g.payload().fill(byte.unwrap_or(i as u8));
            g.commit().unwrap();
        }
    };
    let mut old = domains[0].grain_writer(&def).unwrap();
    write(&mut old, first..first + 3, None);
    let committed = domains[0].flow_def(INPUT).unwrap();
    let mut old = Some(old);
    let mut again = None;
    let mut runs = vec![];
    for (slot, domain) in (0..).zip(&domains) {
        let schedule = replicated();
        let (mut feeder, taker) = params(&schedule, first, first, start);
        let spec = input(Fill::Black);
        let own = domain.flow_def(INPUT).ok();
        let judged = judge(
            &spec,
            (rate(), 1),
            digest(&committed),
            Some(&committed),
            own.as_deref(),
            &[],
            |_| Ok(()),
        );
        let change = Change {
            from: first,
            input: 0,
            state: InputState::Live,
            flow: Some(judged.flow),
            route: None,
        };
        assert!(feeder.change(change).is_ok());
        feeder.cover(u64::MAX);
        let out = OutputSpec {
            def: video(member_flow_id(OUTPUT, slot), 64, 4),
            ..output(Fill::None)
        };
        let fence: Box<dyn Fence + Send> = Box::new(Commit);
        let (mut lane, mut reports, _opener) = Lane::new(
            domain,
            schedule,
            1,
            first,
            taker,
            vec![spec],
            vec![out],
            Some(fence),
        )
        .unwrap();
        if let Some(w) = old.take() {
            // Created again under the lane's reader, which no opener swaps.
            drop(w);
            let _ = fs::remove_dir_all(domain.flow_path(INPUT));
            let mut w = domain.grain_writer(&def).unwrap();
            write(&mut w, first + 3..first + 9, Some(0x55));
            again = Some(w);
        }
        let end = schedule.times(first + 10).unwrap().due;
        let stop = AtomicBool::new(false);
        let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
        let mut seen = vec![];
        assert!(mfdk_rt::fpenv::set());
        let stopped = hard::run(
            &mut lane,
            |_, t, _| {
                let tick = t.index() - first;
                let (ins, mut outs) = t.split();
                let read = match ins.get(IN) {
                    Read::Ready(bytes) => (true, bytes.to_vec()),
                    Read::Filled(bytes) => (false, bytes.to_vec()),
                    Read::Missing => panic!("a black fill always has a view"),
                };
                outs.get_mut(OUT).copy_from_slice(&read.1);
                if tick <= 8 {
                    seen.push((tick, read));
                }
                Outcome::Write
            },
            &clock,
            &stop,
        );
        assert_eq!(stopped, Stop::Stopped);
        let mut digests = vec![];
        while let Some(report) = reports.pop() {
            if let Report::Tick {
                tick, fate, digest, ..
            } = report
                && tick <= first + 8
            {
                assert_eq!(fate, Fate::Committed, "tick {}", tick - first);
                digests.push(digest);
            }
        }
        runs.push((seen, digests));
    }
    let black = black(&committed).unwrap();
    for (slot, (seen, digests)) in runs.iter().enumerate() {
        assert_eq!((seen.len(), digests.len()), (9, 9), "replica {slot}");
        for (tick, read) in seen {
            let want = match (slot, *tick) {
                (0, t @ ..3) => (true, vec![(first + t) as u8; 1024]),
                _ => (false, black.clone()),
            };
            assert_eq!(read, &want, "{slot} {tick}");
        }
    }
    let (old_reader, none) = (&runs[0].1, &runs[1].1);
    assert_ne!(none[0], 0);
    assert!(none.iter().all(|d| *d == none[0]), "{none:?}");
    assert_eq!(old_reader[..3], [0; 3]);
    assert_eq!(old_reader[3..], none[3..]);
    drop(again);
}

// A fill the lane cannot render, and a frame cap on an input whose flows
// have no frame, refuse the lane when it is built.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_lane_refuses_fills_it_cannot_render_and_caps_without_frames() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "refused");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let of = |format, fill| InputSpec {
        format,
        ..input(fill)
    };
    let audio = OutputSpec {
        def: FlowDef {
            essence: Essence::Audio { channels: 2 },
            ..video(member_flow_id(OUTPUT, 0), 64, 4)
        },
        ..output(Fill::Black)
    };
    let fill = |port: &str, fill| Error::Fill {
        port: port.into(),
        fill,
    };
    let capped = InputSpec {
        frame: Some((64, 4)),
        ..of(Format::Data, Fill::Empty)
    };
    for (inputs, outputs, want) in [
        (
            vec![of(Format::Audio, Fill::Black)],
            vec![],
            fill("in", Fill::Black),
        ),
        (
            vec![of(Format::Data, Fill::Black)],
            vec![],
            fill("in", Fill::Black),
        ),
        (
            vec![input(Fill::Constant)],
            vec![],
            fill("in", Fill::Constant),
        ),
        (
            vec![InputSpec {
                constant: vec![1; 64],
                ..of(Format::Audio, Fill::Constant)
            }],
            vec![],
            fill("in", Fill::Constant),
        ),
        (
            vec![],
            vec![OutputSpec {
                constant: vec![1; 1023],
                ..output(Fill::Constant)
            }],
            fill("out", Fill::Constant),
        ),
        (vec![], vec![audio], fill("out", Fill::Black)),
        (
            vec![],
            vec![output(Fill::Constant)],
            fill("out", Fill::Constant),
        ),
        (vec![capped], vec![], Error::Frame { port: "in".into() }),
    ] {
        let schedule = schedule(math);
        let start = math.now();
        let first = schedule.first_tick(start, 20 * MS).unwrap();
        let (_feeder, taker) = params(&schedule, first, first + 1, start);
        let built = Lane::new(&domain, schedule, 1, first, taker, inputs, outputs, None);
        assert_eq!(built.err(), Some(want));
    }
}

// The lane's own slots are written once at prefault, off RT: the thread
// that prefaults a lane with a 1080p output takes the minor faults of its
// scratch grains, which a fresh allocation leaves unmapped.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_prefaulted_lane_has_its_slots_mapped() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "prefault");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, first + 10, start);
    let mut out = output(Fill::None);
    out.def = video(member_flow_id(OUTPUT, 0), 1920, 1080);
    let (mut lane, _reports, _opener) =
        Lane::new(&domain, schedule, 1, first, taker, vec![], vec![out], None).unwrap();
    // SAFETY: getauxval reads the auxiliary vector the kernel gave the
    // process.
    let page = unsafe { libc::getauxval(libc::AT_PAGESZ) };
    // Transparent huge pages set to always fault once per huge page.
    let thp = fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled")
        .is_ok_and(|s| s.contains("[always]"));
    let unit = if thp { 2 << 20 } else { page };
    // A v210 1080p grain, 5,529,600 bytes, in two scratch slots.
    let pages = 2 * 5_529_600 / unit;
    let faults = thread::scope(|s| {
        s.spawn(|| {
            let tid = setup::thread_id();
            let before = setup::counters(tid).unwrap().minor_faults;
            lane.prefault();
            setup::counters(tid).unwrap().minor_faults - before
        })
        .join()
        .unwrap()
    });
    assert!(
        faults >= pages / 2,
        "{faults} faults, {pages} pages of {unit} bytes"
    );
}

// A lane built for one first tick and moved to a later one before it
// runs computes and writes its ticks from the later one: none before it
// has a fate.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_lane_moved_before_it_runs_starts_at_its_new_first_tick() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "start-at");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, first + 10, start);
    let out = output(Fill::None);
    let (mut lane, mut reports, _opener) =
        Lane::new(&domain, schedule, 1, first, taker, vec![], vec![out], None).unwrap();
    lane.start_at(first + 3);
    let end = schedule.times(first + 6).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
    let stopped = hard::run(&mut lane, |_, t, p| copy(t, p), &clock, &stop);
    assert_eq!(stopped, Stop::Stopped);
    let fates = fates(&mut reports);
    assert_eq!(fates.first().map(|f| f.0), Some(first + 3), "{fates:?}");
    let r = domain
        .reader(&member_flow_id(OUTPUT, 0), Format::Video, rate())
        .unwrap();
    assert!(r.grain(first + 3).is_ok());
}

/// Set in the child process a test runs itself in: the domain directory
/// its parent writes the input flow in.
const CHILD: &str = "MFDK_RT_TEST_DOMAIN";

/// The locked KiB of each mapping of a file under `dir` in this process.
fn locked_under(dir: &Path) -> Vec<u64> {
    let smaps = fs::read_to_string("/proc/self/smaps").unwrap();
    let dir = dir.to_str().unwrap();
    let mut inside = false;
    let mut locked = vec![];
    for line in smaps.lines() {
        let first = line.split_whitespace().next().unwrap_or_default();
        if first.contains('-') && first.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            inside = line.contains(dir);
        } else if let Some(kib) = line.strip_prefix("Locked:").filter(|_| inside) {
            locked.push(kib.trim().trim_end_matches(" kB").parse().unwrap());
        }
    }
    locked
}

// An input's flow is mapped only once the lane opens its inputs, after
// the memory lock, which therefore holds none of it: a lock would count
// the upstream's ring into this process's locked memory. The flow's
// writer runs in the parent process, so the child maps it only through
// the lane.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_input_flow_is_opened_after_the_memory_lock() {
    let name = "an_input_flow_is_opened_after_the_memory_lock";
    let libmxl = libmxl();
    let Some(dir) = env::var_os(CHILD) else {
        let dir = domain_dir(&libmxl, "lock");
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let mut w = domain.grain_writer(&video(INPUT.into(), 64, 4)).unwrap();
        for i in 0..4 {
            w.open(i).unwrap().commit().unwrap();
        }
        let out = process::Command::new(env::current_exe().unwrap())
            .args(["--exact", name, "--include-ignored", "--nocapture"])
            .env(CHILD, &dir.0)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{name} in a child: {text}");
        assert!(text.contains("1 passed"), "{name} did not run: {text}");
        return;
    };
    let domain = Domain::open(&libmxl, Path::new(&dir)).unwrap();
    let flow = domain.flow_path(INPUT);
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, first + 1, start);
    let (mut lane, _reports, _opener) = Lane::build(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![input(Fill::Repeat)],
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    lane.prefault();
    assert_eq!(
        locked_under(&flow),
        Vec::<u64>::new(),
        "mapped at the build"
    );
    let mut report = setup::Report::default();
    setup::lock(&mut report);
    lane.open_inputs(&domain);
    let locked = locked_under(&flow);
    assert!(!locked.is_empty(), "the input's flow is not mapped");
    assert!(locked.iter().all(|kib| *kib == 0), "{locked:?} {report}");
}

// An input the opener opens has its readable history mapped there, off
// RT, so the tick thread's reads of that history take no page fault.
// libmxl maps a flow's files unpopulated: without it each first read of a
// grain faults per page, or per fault-around block, about ten times for a
// 360p grain. The writer runs
// on an instance of its own, whose mapping of the flow is not the
// reader's.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_opened_input_reads_its_history_without_faults() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "history");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let upstream = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let (mut lane, _reports, end) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![input(Fill::None)],
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    // The flow appears after the build, its head 30 ticks on: the opener
    // opens it while the first ticks fail, and the ticks that reach its
    // readable history read it.
    let mut w = upstream
        .grain_writer(&video(INPUT.into(), 640, 360))
        .unwrap();
    let last = first + 30;
    for i in first..last {
        w.open(i).unwrap().commit().unwrap();
    }
    // SAFETY: getauxval reads the auxiliary vector the kernel gave the
    // process.
    let page = unsafe { libc::getauxval(libc::AT_PAGESZ) } as usize;
    let stop = AtomicBool::new(false);
    let (mut faults, mut read) = (0, 0);
    thread::scope(|s| {
        s.spawn(|| opener::run(end, &stop));
        let mut step = |t: &mut Tick<'_>, _: &u8| {
            if t.index() >= last {
                stop.store(true, Ordering::Release);
            }
            let (ins, mut outs) = t.split();
            if let Read::Ready(bytes) = ins.get(IN) {
                let tid = setup::thread_id();
                let before = setup::counters(tid).unwrap().minor_faults;
                for i in (0..bytes.len()).step_by(page) {
                    std::hint::black_box(bytes[i]);
                }
                faults += setup::counters(tid).unwrap().minor_faults - before;
                read += 1;
            }
            outs.get_mut(OUT).fill(0);
            Outcome::Write
        };
        assert_eq!(
            hard::run(&mut lane, |_, t, p| step(t, p), &math, &stop),
            Stop::Stopped
        );
    });
    assert!(read > 0, "no tick read the input's history");
    assert!(faults < read, "{faults} faults over {read} grains read");
}

// A class-3 replay reads the inputs' history through readers of its own
// libmxl instance, beside the lane's, and writes its outputs into
// scratch: nothing it computes reaches an output flow.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_replay_reads_the_history_and_writes_no_flow() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "replay");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let upstream = Domain::open(&libmxl, &dir.0).unwrap();
    let own = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let def = video(INPUT.into(), 640, 360);
    let mut w = upstream.grain_writer(&def).unwrap();
    for i in first..first + 4 {
        let mut g = w.open(i).unwrap();
        g.payload().fill(i as u8);
        g.commit().unwrap();
    }
    let (mut lane, _reports, _end) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![input(Fill::None)],
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    lane.open_inputs(&domain);
    let mut replay = lane.replay();
    let mut history = replay.history(&own);
    let tick = first + 2;
    history.read(0, tick..tick + 1).unwrap();
    // Its grain is good now, and not once its slot can be written again.
    assert!(!history.outlived(&math, start));
    assert!(history.outlived(&math, u64::MAX));
    let committed = domain.flow_def(INPUT).unwrap();
    assert_eq!(history.digest(0), Some(digest(&committed)));
    let (ins, outs) = history.views();
    assert!(matches!(ins.grain("in"), Read::Ready(b) if b[0] == tick as u8));
    outs.grain("out").fill(0xab);
    let out = domain
        .reader(&member_flow_id(OUTPUT, 0), Format::Video, rate())
        .unwrap();
    assert!(out.grain(tick).is_err(), "the replay wrote the output flow");
    // An index past the head fails, and the input reads missing, as on the
    // tick thread.
    assert!(history.read(0, first + 9..first + 10).is_err());
    assert!(matches!(history.views().0.grain("in"), Read::Missing));
}

/// The changes of one input, in tick order, as a replay's log.
struct Changes(Vec<Change>);

impl Log for Changes {
    type Params = u8;
    type Failed = ();
    fn advance(&mut self, _: u64, _: u64, _: Option<&mut Armed<'_>>) -> Result<bool, ()> {
        Ok(true)
    }
    fn params(&self) -> &u8 {
        &1
    }
    fn applied(&self) -> (Option<Id>, &[Id]) {
        (None, &[])
    }
    fn halts(&self) -> bool {
        false
    }
    fn ran(&mut self) {}
    fn change(&mut self, k: u64) -> Option<Change> {
        (self.0.first()?.from <= k).then(|| self.0.remove(0))
    }
    fn keeps_pace(&self, _: u64, _: u64, _: u64) -> bool {
        true
    }
}

// A replay reads an input a change routes at tick 3 to a flow of another
// sample rate, or to one from none, at that flow's rate from there on, as
// the tick thread does: whole ticks of its samples, and neither silence
// nor an end as too slow.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_replay_reads_a_routed_input_at_its_new_flows_rate() {
    const NEXT: &str = "7c1f6a52-2f0e-4f43-9d0a-1f3f6f5f7b31";
    let libmxl = libmxl();
    for (before, after) in [(48_000, 96_000), (96_000, 48_000), (0, 48_000)] {
        let dir = domain_dir(&libmxl, &format!("replay-rate-{before}-{after}"));
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let upstream = Domain::open(&libmxl, &dir.0).unwrap();
        let own = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let schedule = schedule(math);
        let start = math.now();
        let first = schedule.first_tick(start, 20 * MS).unwrap();
        let mut writers = vec![];
        for (id, hz, byte) in [(INPUT, before, 0xa0), (NEXT, after, 0xb0)] {
            if hz == 0 {
                continue;
            }
            let def = FlowDef {
                id: id.into(),
                ..audio_flow(Rate::new(hz, 1).unwrap())
            };
            let mut w = upstream.sample_writer(&def).unwrap();
            let n = hz as u64 / 50;
            for k in first..first + 7 {
                let mut g = w.open(n * k..n * (k + 1)).unwrap();
                (0..2).for_each(|c| g.channel(c).into_iter().for_each(|p| p.fill(byte)));
                g.commit().unwrap();
            }
            writers.push(w);
        }
        let (_feeder, taker) = params(&schedule, first, first, start);
        let inputs = vec![audio_input()];
        let (lane, _reports, _opener) =
            Lane::new(&domain, schedule, 1, first, taker, inputs, vec![], None).unwrap();
        let mut replay = lane.replay();
        let specs = replay.inputs().to_vec();
        let routed = Change {
            from: first + 3,
            input: 0,
            state: InputState::Live,
            flow: None,
            route: Some(Route {
                at: 1,
                flow: Some(NEXT.to_owned()),
            }),
        };
        let mut attempt = Attempt {
            schedule: &schedule,
            inputs: &specs,
            log: Changes(vec![routed]),
            history: replay.history(&own),
            started: start,
            armed: None,
        };
        let (mut giver, _taker) = handoff::slot::<u8>();
        let stop = AtomicBool::new(false);
        let clock = Virtual::new(schedule.times(first + 8).unwrap().due, |_| {});
        let mut read = vec![];
        assert!(mfdk_rt::fpenv::set());
        let core = handoff::Offer {
            at: first,
            state: Box::new(0),
        };
        let process = |_: &mut u8, t: &mut Tick<'_>, _: &u8| {
            read.push(match t.split().0.samples(In::<Audio>::new("in")) {
                Read::Ready(v) => {
                    let samples = v.channel(1).concat();
                    (samples.len() / 4, samples.first().copied())
                }
                _ => (0, None),
            });
            stop.store(read.len() == 6, Ordering::Release);
            Outcome::Write
        };
        let end = replay::run(
            &mut attempt,
            core,
            process,
            |_| {},
            &mut giver,
            &clock,
            &stop,
        );
        assert!(
            matches!(end, End::Stopped { .. }),
            "{before} to {after}: {end:?}"
        );
        let old = match before {
            0 => (0, None),
            hz => (hz as usize / 50, Some(0xa0)),
        };
        let new = (after as usize / 50, Some(0xb0));
        assert_eq!(read, [old, old, old, new, new, new], "{before} to {after}");
    }
}

// A replay's history holds an index as long as the shortest of its input
// rings, each at the rate its input reads at, less the read window the
// caller gives that input: here a video ring of grains against an audio
// ring of samples, which hold different spans. With no inputs nothing
// bounds it.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_replay_reaches_back_as_far_as_its_shortest_input_ring() {
    const MIC: &str = "5c3e2a1b-7d4f-4e6a-9b8c-0d1e2f3a4b5c";
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "reach");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let upstream = Domain::open(&libmxl, &dir.0).unwrap();
    let own = Domain::open(&libmxl, &dir.0).unwrap();
    let probe = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, math.now());
    let hz = Rate::new(48000, 1).unwrap();
    let _video = upstream.grain_writer(&video(INPUT.into(), 64, 4)).unwrap();
    let _audio = upstream
        .sample_writer(&FlowDef {
            id: MIC.into(),
            ..audio_flow(hz)
        })
        .unwrap();
    let mic = InputSpec {
        name: "mic".into(),
        flow: MIC.into(),
        ..audio_input()
    };
    let (lane, _reports, _end) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![input(Fill::None), mic],
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    let depth = |id: &str, format, rate| {
        let reader = probe.reader(id, format, rate).unwrap();
        reader.depth()
    };
    let grains = depth(INPUT, Format::Video, rate()) * 20 * MS;
    let samples = (depth(MIC, Format::Audio, hz) * 1_000_000_000).div_ceil(48000);
    assert_ne!(grains, samples, "the rings hold the same span");
    let mut replay = lane.replay();
    let mut history = replay.history(&own);
    assert_eq!(history.reach(|_| 0), grains.min(samples));
    // A filled input consumes no history, even if its ring is shorter.
    for (live, span) in [grains, samples].into_iter().enumerate() {
        let reach =
            history.reach_by(|i, _, local| if i == live { local.unwrap() } else { u64::MAX });
        assert_eq!(reach, span);
    }
    let window = |spec: &InputSpec| if spec.name == "mic" { 3 * MS } else { 5 * MS };
    assert_eq!(
        history.reach(window),
        (grains - 5 * MS).min(samples - 3 * MS)
    );
    let schedule = self::schedule(math);
    let (_feeder, taker) = params(&schedule, first, u64::MAX, math.now());
    let (bare, _reports, _end) =
        Lane::new(&domain, schedule, 1, first, taker, vec![], vec![], None).unwrap();
    assert_eq!(bare.replay().history(&own).reach(|_| 0), u64::MAX);
}

// Every tick is computed in order and commits by its bound. A tick whose
// params arrive after its due time is filled, and still computed into
// scratch once they arrive; the ticks after it commit again.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn every_tick_is_computed_and_one_without_params_is_filled() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "order");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (mut feeder, taker) = params(&schedule, first, first + 10, start);
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    let arrive = schedule.times(first + 10).unwrap().due + MS;
    let end = schedule.times(first + 30).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| {
        if now >= arrive {
            feeder.cover(u64::MAX);
        }
        stop.store(now >= end, Ordering::Release);
    });
    let mut computed = Vec::with_capacity(64);
    let stopped = hard::run(
        &mut lane,
        |_, t, p| {
            computed.push(t.index());
            copy(t, p)
        },
        &clock,
        &stop,
    );
    assert_eq!(stopped, Stop::Stopped);
    assert!(computed.len() >= 30, "{computed:?}");
    assert_eq!(computed, every(first, computed.len()));
    let fates = fates(&mut reports);
    assert!(fates.len() >= 25, "{fates:?}");
    for (n, &(tick, fate)) in fates.iter().enumerate() {
        assert_eq!(tick, first + n as u64);
        let want = if tick == first + 10 {
            Fate::Filled(Reason::Preparation)
        } else {
            Fate::Committed
        };
        assert_eq!(fate, want, "tick {tick}");
    }
    let r = domain
        .reader(&member_flow_id(OUTPUT, 0), Format::Video, rate())
        .unwrap();
    assert_eq!(r.head(), Ok(fates.last().unwrap().0));
}

// A lane takes the margin its params carry from the tick they name: each
// tick is computed at its due under the margin in force, through a raise
// and a lowering by one tick. The lowering's first tick is due no later
// than the tick before it, a rounded-up period early at 120/1, and is
// computed back to back with it.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_lane_computes_each_tick_at_its_due_under_the_margin_in_force() {
    let libmxl = libmxl();
    let math = Mxl::new(&libmxl);
    for (fps, name) in [(5, "margin-5"), (120, "margin-120")] {
        let dir = domain_dir(&libmxl, name);
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let rate = Rate::new(fps, 1).unwrap();
        let schedule =
            Schedule::new(math, rate, 1, 1, false, Profile::Singleton, timing()).unwrap();
        let start = math.now();
        let first = schedule.first_tick(start, 20 * MS).unwrap();
        let changes = raise_then_lower(first, schedule.tick_ns());
        let (_feeder, taker) = margined(&schedule, first, start, &changes);
        let out = OutputSpec {
            def: FlowDef {
                rate,
                ..video(member_flow_id(OUTPUT, 0), 64, 4)
            },
            ..output(Fill::None)
        };
        let (mut lane, mut reports, _opener) =
            Lane::new(&domain, schedule, 1, first, taker, vec![], vec![out], None).unwrap();
        let due = |k| due_under(schedule, timing().margin, &changes, k);
        let end = due(first + 9);
        let stop = AtomicBool::new(false);
        let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
        let mut computed = Vec::with_capacity(16);
        let stopped = hard::run(
            &mut lane,
            |_, t, p| {
                computed.push((t.index(), clock.now()));
                copy(t, p)
            },
            &clock,
            &stop,
        );
        assert_eq!(stopped, Stop::Stopped);
        assert_eq!(
            computed,
            runs_under(schedule, &changes, first, 9),
            "at {fps}/1"
        );
        assert!(due(first + 6) <= due(first + 5), "at {fps}/1");
        assert!(
            fates(&mut reports)
                .iter()
                .all(|&(_, fate)| fate == Fate::Committed),
            "at {fps}/1"
        );
    }
}

// A singleton held up past its catch-up budget resumes at the newest due
// tick. The ticks it skipped that the pending queue takes are written with
// the output's fill, in order, so no tick between the last one written and
// the resumed one is left out.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_singleton_fills_the_ticks_it_skipped_after_a_gap() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "gap");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (mut feeder, taker) = params(&schedule, first, first + 1, start);
    feeder.cover(u64::MAX);
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![output(Fill::Repeat)],
        None,
    )
    .unwrap();
    let away = schedule.times(first + 5).unwrap().due + 500 * MS;
    let end = schedule.times(first + 50).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
    let stopped = hard::run(
        &mut lane,
        |_, t, p| {
            if t.index() == first + 5 {
                clock.sleep_until(away, u64::MAX);
            }
            copy(t, p)
        },
        &clock,
        &stop,
    );
    assert_eq!(stopped, Stop::Stopped);
    let (mut fates, mut gaps) = (vec![], vec![]);
    while let Some(report) = reports.pop() {
        match report {
            Report::Tick { tick, fate, .. } => fates.push((tick, fate)),
            Report::Gap { from, to } => gaps.push(from..to),
            _ => {}
        }
    }
    let [gap] = &gaps[..] else {
        panic!("{gaps:?}");
    };
    let filled: Vec<u64> = fates
        .iter()
        .filter(|(tick, _)| gap.contains(tick))
        .map(|&(tick, fate)| {
            assert_eq!(fate, Fate::Filled(Reason::Late), "tick {tick}");
            tick
        })
        .collect();
    assert!(!filled.is_empty(), "{fates:?}");
    assert_eq!(filled, every(gap.end - filled.len() as u64, filled.len()));
    let ticks: Vec<u64> = fates.iter().map(|f| f.0).collect();
    let mut sorted = ticks.clone();
    sorted.sort_unstable();
    assert_eq!(ticks, sorted, "written in order");
}

/// Passes a tick once `after` past its earliest commit.
struct After(u64);

impl Fence for After {
    fn decide(&mut self, held: &Held, now: u64) -> Option<bool> {
        (now >= held.times.earliest + self.0).then_some(true)
    }
}

// An audio replica at 1 ms ticks computes its next ticks while its fence
// holds earlier ones and while a tick waits for its params, so it stays
// within its catch-up budget.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_audio_replica_keeps_its_budget_while_ticks_wait() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "audio");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let rate = Rate::new(48000, 1).unwrap();
    let schedule = Schedule::new(math, rate, 48, 1, true, Profile::Replicated, timing()).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (mut feeder, taker) = params(&schedule, first, first + 10, start);
    let def = FlowDef {
        id: member_flow_id(OUTPUT, 0),
        label: "test".into(),
        group_hint: "test:audio".into(),
        lateness: Some((48 * MS as i64, 30 * MS as i64)),
        its_shift: Vec::new(),
        ordered_merge: false,
        rate,
        essence: Essence::Audio { channels: 1 },
    };
    let out = OutputSpec {
        name: "out".into(),
        def,
        fill: Fill::None,
        constant: vec![],
        events: None,
    };
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![out],
        Some(Box::new(After(5 * MS))),
    )
    .unwrap();
    let arrive = schedule.times(first + 10).unwrap().due + MS / 2;
    let end = schedule.times(first + 60).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| {
        if now >= arrive {
            feeder.cover(u64::MAX);
        }
        stop.store(now >= end, Ordering::Release);
    });
    let mut computed = Vec::with_capacity(128);
    // A replica's tick thread computes under the denormal mode.
    assert!(mfdk_rt::fpenv::set());
    let stopped = hard::run(
        &mut lane,
        |_, t, _| {
            computed.push(t.index() / 48);
            let (_, mut outs) = t.split();
            let block = outs.samples(AUDIO);
            for c in 0..block.channels() {
                for part in block.channel(c) {
                    part.fill(0x3f);
                }
            }
            Outcome::Write
        },
        &clock,
        &stop,
    );
    assert_eq!(stopped, Stop::Stopped);
    assert!(computed.len() >= 60, "{computed:?}");
    assert_eq!(computed, every(first, computed.len()));
    let fates = fates(&mut reports);
    assert!(fates.len() >= 40, "{fates:?}");
    for (n, &(tick, fate)) in fates.iter().enumerate() {
        assert_eq!(tick, first + n as u64);
        let want = if tick == first + 10 {
            Fate::Withheld(Reason::Preparation)
        } else {
            Fate::Committed
        };
        assert_eq!(fate, want, "tick {tick}");
    }
    // Each committed tick is the block `process` rendered for it, though
    // later ticks were rendered before its fence passed it.
    let reader = domain
        .reader(&member_flow_id(OUTPUT, 0), Format::Audio, rate)
        .unwrap();
    for &(tick, _) in fates.iter().filter(|(_, f)| *f == Fate::Committed).take(30) {
        let view = reader.samples(tick * 48..(tick + 1) * 48).unwrap();
        let [a, b] = view.channel(0);
        assert!(a.iter().chain(b).all(|&x| x == 0x3f), "tick {tick}");
    }
}

// An audio replica at 1 ms ticks whose thread is away 5 ms past the next
// tick's due computes every tick when it is back, and one away 11 ms is
// beyond its catch-up budget of 10 ms.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_audio_replica_catches_up_a_stall_of_up_to_10_ms() {
    let libmxl = libmxl();
    let math = Mxl::new(&libmxl);
    let rate = Rate::new(48000, 1).unwrap();
    for (stall, name) in [(5 * MS, "stall-5"), (11 * MS, "stall-11")] {
        let dir = domain_dir(&libmxl, name);
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let schedule =
            Schedule::new(math, rate, 48, 1, true, Profile::Replicated, timing()).unwrap();
        let start = math.now();
        let first = schedule.first_tick(start, 20 * MS).unwrap();
        let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
        let (mut lane, _reports, _opener) = Lane::new(
            &domain,
            schedule,
            1,
            first,
            taker,
            vec![],
            vec![audio_output()],
            Some(Box::new(After(5 * MS))),
        )
        .unwrap();
        let end = schedule.times(first + 40).unwrap().due;
        let stop = AtomicBool::new(false);
        let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
        let away = first + 10;
        let back = schedule.times(away + 1).unwrap().due + stall;
        let mut computed = Vec::with_capacity(64);
        assert!(mfdk_rt::fpenv::set());
        let stopped = hard::run(
            &mut lane,
            |tick, t, _| {
                computed.push(tick);
                if tick == away {
                    clock.sleep(back - clock.now());
                }
                let (_, mut outs) = t.split();
                for part in outs.samples(AUDIO).channel(0) {
                    part.fill(0x3f);
                }
                Outcome::Write
            },
            &clock,
            &stop,
        );
        assert_eq!(computed, every(first, computed.len()), "{name}");
        if stall < 10 * MS {
            assert_eq!(stopped, Stop::Stopped, "{name}");
            assert!(computed.len() >= 40, "{name}: {computed:?}");
        } else {
            let beyond = Stop::Beyond {
                tick: away + 1,
                newest: away + 12,
            };
            assert_eq!(stopped, beyond, "{name}");
            assert_eq!(computed.last(), Some(&away), "{name}");
        }
    }
}

/// An audio output of one channel on the 48 kHz domain.
fn audio_output() -> OutputSpec {
    OutputSpec {
        name: "out".into(),
        def: FlowDef {
            id: member_flow_id(OUTPUT, 0),
            label: "test".into(),
            group_hint: "test:audio".into(),
            lateness: Some((48 * MS as i64, 30 * MS as i64)),
            its_shift: Vec::new(),
            ordered_merge: false,
            rate: Rate::new(48000, 1).unwrap(),
            essence: Essence::Audio { channels: 1 },
        },
        fill: Fill::None,
        constant: vec![],
        events: None,
    }
}

// The pull host's clock thread commits an audio lane's ticks: the step's
// commit hands each one over and returns at once, though the replica's
// fence holds every tick longer than the catch-up budget of two ticks,
// and each committed tick is the block `process` rendered for it. Both
// threads run on a virtual clock, so a stalled runner cannot put the
// replica beyond its budget.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_pull_audio_replica_is_committed_by_the_clock_thread() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "pull-audio");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let rate = Rate::new(48000, 1).unwrap();
    // The fence answers within the tick's hold.
    let timing = Timing {
        hold: 60 * MS,
        ..timing()
    };
    let schedule = Schedule::new(math, rate, 480, 1, true, Profile::Replicated, timing).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![audio_output()],
        Some(Box::new(After(25 * MS))),
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    let clock = Lockstep::new(start, 2);
    let ended = pull::run(
        &mut lane,
        &clock,
        &stop,
        || clock.thread(),
        |puller| {
            let _leave = Leave(&clock);
            assert!(mfdk_rt::fpenv::set());
            for _ in 0..20 {
                let mut tick = puller.next_tick()?;
                let byte = 0x30 + (tick.index() % 8) as u8;
                tick.run(|t, _| {
                    let (_, mut outs) = t.split();
                    let block = outs.samples(AUDIO);
                    for part in block.channel(0) {
                        part.fill(byte);
                    }
                    Outcome::Write
                })?;
                // The commit returns at once: the clock did not move.
                let handed = clock.now();
                assert_eq!(tick.commit(), None);
                assert_eq!(clock.now(), handed);
            }
            // The fence passes the last tick handed over 25 ms after its
            // earliest commit.
            clock.sleep(80 * MS);
            Ok::<_, Stop>(())
        },
    );
    assert_eq!(ended, Ok(()));
    let fates = fates(&mut reports);
    assert_eq!(
        fates,
        (first..first + 20)
            .map(|t| (t, Fate::Committed))
            .collect::<Vec<_>>()
    );
    let reader = domain
        .reader(&member_flow_id(OUTPUT, 0), Format::Audio, rate)
        .unwrap();
    // The last four ticks, which the flow's history still holds.
    for tick in first + 16..first + 20 {
        let view = reader.samples(tick * 480..(tick + 1) * 480).unwrap();
        let [a, b] = view.channel(0);
        let byte = 0x30 + (tick % 8) as u8;
        assert!(a.iter().chain(b).all(|&x| x == byte), "tick {tick}");
    }
}

/// A decider that takes a turn every POLL_NS on the clock `now` reads,
/// as a replica's fence thread does, and at each turn commits every tick
/// handed over before it, whether through `ask` or `decide`.
struct Turns {
    now: Box<dyn Fn() -> u64 + Send>,
    /// Each tick handed over, in order, and when.
    handed: Vec<(u64, u64)>,
}

impl Turns {
    fn new(now: impl Fn() -> u64 + Send + 'static) -> Self {
        Turns {
            now: Box::new(now),
            handed: Vec::with_capacity(4096),
        }
    }
}

impl Fence for Turns {
    fn decide(&mut self, held: &Held, now: u64) -> Option<bool> {
        self.ask(held);
        let &(_, at) = self.handed.iter().rev().find(|(t, _)| *t == held.tick)?;
        (now >= (at / POLL_NS + 1) * POLL_NS).then_some(true)
    }

    fn ask(&mut self, held: &Held) -> bool {
        if self.handed.last().is_none_or(|&(t, _)| t < held.tick) {
            self.handed.push((held.tick, (self.now)()));
        }
        true
    }
}

/// How many of the ticks below `TURNED` a lane commits, of 16 samples at
/// 48 kHz, a third of the fence's turn.
const TURNED: u64 = 300;

// A hard-rt audio replica of 16 samples at 48 kHz runs a tick every
// 333 us, shorter than its fence's turn. The lane hands every tick past
// its earliest commit to the fence as it settles, so each turn decides
// every tick due by then, and every tick commits. Were it asked for its
// oldest tick alone, one tick a turn would fall further behind at every
// turn, until the pending ticks fill the lane's gate.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_hard_audio_replica_of_ticks_shorter_than_a_turn_commits_every_tick() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "short-ticks");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let rate = Rate::new(48000, 1).unwrap();
    let schedule = Schedule::new(math, rate, 16, 1, true, Profile::Replicated, timing()).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let at = Arc::new(AtomicU64::new(start));
    let fence = Turns::new({
        let at = at.clone();
        move || at.load(Ordering::SeqCst)
    });
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![audio_output()],
        Some(Box::new(fence)),
    )
    .unwrap();
    let end = schedule.times(first + TURNED).unwrap().due + 10 * MS;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| {
        at.store(now, Ordering::SeqCst);
        stop.store(now >= end, Ordering::Release);
    });
    assert!(mfdk_rt::fpenv::set());
    let stopped = hard::run(
        &mut lane,
        |_, t, _| {
            let (_, mut outs) = t.split();
            for part in outs.samples(AUDIO).channel(0) {
                part.fill(0x3f);
            }
            Outcome::Write
        },
        &clock,
        &stop,
    );
    assert_eq!(stopped, Stop::Stopped);
    let fates: Vec<_> = fates(&mut reports)
        .into_iter()
        .take_while(|(tick, _)| *tick < first + TURNED)
        .collect();
    assert_eq!(
        fates,
        (first..first + TURNED)
            .map(|t| (t, Fate::Committed))
            .collect::<Vec<_>>()
    );
}

// The pull host's audio clock thread hands its fence every tick the step
// handed over to it, past its earliest commit, so a replica of 16
// samples at 48 kHz, a tick every 333 us, commits every tick through a
// fence that decides at turns of 500 us.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_pull_audio_replica_of_ticks_shorter_than_a_turn_commits_every_tick() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "pull-short-ticks");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let rate = Rate::new(48000, 1).unwrap();
    let schedule = Schedule::new(math, rate, 16, 1, true, Profile::Replicated, timing()).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    // Leaked, so the fence reads it as the clock thread does.
    let clock: &'static Lockstep = Box::leak(Box::new(Lockstep::new(start, 2)));
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![audio_output()],
        Some(Box::new(Turns::new(|| clock.now()))),
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    let ended = pull::run(
        &mut lane,
        clock,
        &stop,
        || clock.thread(),
        |puller| {
            let _leave = Leave(clock);
            assert!(mfdk_rt::fpenv::set());
            for _ in 0..TURNED {
                let mut tick = puller.next_tick()?;
                tick.run(|t, _| {
                    let (_, mut outs) = t.split();
                    for part in outs.samples(AUDIO).channel(0) {
                        part.fill(0x3f);
                    }
                    Outcome::Write
                })?;
                tick.commit();
            }
            // Past the last tick's earliest commit and a turn after it.
            clock.sleep(10 * MS);
            Ok::<_, Stop>(())
        },
    );
    assert_eq!(ended, Ok(()));
    assert_eq!(
        fates(&mut reports),
        (first..first + TURNED)
            .map(|t| (t, Fate::Committed))
            .collect::<Vec<_>>()
    );
}

// A singleton's audio tick handed over is committed while the function's
// thread is away, and the ticks it is away for are written with the fill,
// silence, by their last instant.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_pull_audio_tick_is_committed_while_the_function_is_away() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "pull-away");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let rate = Rate::new(48000, 1).unwrap();
    let schedule = Schedule::new(math, rate, 480, 1, true, Profile::Singleton, timing()).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![audio_output()],
        None,
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    let clock = Lockstep::new(start, 2);
    let fill = |t: &mut Tick<'_>, _: &u8| {
        let (_, mut outs) = t.split();
        for part in outs.samples(AUDIO).channel(0) {
            part.fill(0x3f);
        }
        Outcome::Write
    };
    let reported = pull::run(
        &mut lane,
        &clock,
        &stop,
        || clock.thread(),
        |puller| {
            let _leave = Leave(&clock);
            let mut tick = puller.next_tick().unwrap();
            tick.run(fill).unwrap();
            assert_eq!(tick.commit(), None);
            // Away past the next two ticks' last instants: the clock thread
            // commits the tick handed over and fills the two.
            clock.sleep(60 * MS);
            fates(&mut reports)
        },
    );
    assert_eq!(reported, [(first, Fate::Committed)]);
    let reader = domain
        .reader(&member_flow_id(OUTPUT, 0), Format::Audio, rate)
        .unwrap();
    for (tick, byte) in [(first, 0x3f), (first + 1, 0), (first + 2, 0)] {
        let view = reader.samples(tick * 480..(tick + 1) * 480).unwrap();
        let [a, b] = view.channel(0);
        assert!(a.iter().chain(b).all(|&x| x == byte), "tick {tick}");
    }
}

// A thread of a lockstep clock that panics ends its part: time moves on
// without it, so the scope re-raises the panic and the test fails where
// the other thread would sleep on, waiting for it.
#[test]
#[should_panic(expected = "a scoped thread panicked")]
fn a_lockstep_thread_that_panics_fails_the_test() {
    let clock = Lockstep::new(0, 2);
    thread::scope(|s| {
        s.spawn(|| {
            clock.thread();
            panic!("the clock thread");
        });
        clock.sleep(MS);
        assert_eq!(clock.now(), MS);
    });
}

// The pull host's clock thread shows the fence each audio tick it
// withholds on the fence's answer, the block as process rendered it,
// before it writes zeros.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_pull_audio_tick_the_fence_withholds_is_shown_to_it_as_computed() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "pull-shown");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let rate = Rate::new(48000, 1).unwrap();
    let schedule = Schedule::new(math, rate, 480, 1, true, Profile::Replicated, timing()).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let shown = Shown::default();
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![audio_output()],
        Some(Box::new(Withholds(shown.clone()))),
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    let clock = Lockstep::new(start, 2);
    let byte = |tick: u64| 0x30 + (tick % 8) as u8;
    let ended = pull::run(
        &mut lane,
        &clock,
        &stop,
        || clock.thread(),
        |puller| {
            let _leave = Leave(&clock);
            assert!(mfdk_rt::fpenv::set());
            for _ in 0..6 {
                let mut tick = puller.next_tick()?;
                let b = byte(tick.index());
                tick.run(|t, _| {
                    let (_, mut outs) = t.split();
                    for part in outs.samples(AUDIO).channel(0) {
                        part.fill(b);
                    }
                    Outcome::Write
                })?;
                assert_eq!(tick.commit(), None);
            }
            clock.sleep(80 * MS);
            Ok::<_, Stop>(())
        },
    );
    assert_eq!(ended, Ok(()));
    let fates = fates(&mut reports);
    let want: Vec<_> = (first..first + 6)
        .map(|t| (t, Fate::Withheld(Reason::Fence)))
        .collect();
    assert_eq!(fates, want);
    let shown = shown.lock().unwrap();
    assert_eq!(shown.len(), 6);
    for (tick, bytes, channels) in shown.iter() {
        let channel = &bytes[..bytes.len() / channels];
        assert_eq!(channel.len(), 480 * 4, "tick {tick}");
        assert!(channel.iter().all(|&b| b == byte(*tick)), "tick {tick}");
    }
}

/// An audio singleton's pull lane of `block` samples a tick at 48 kHz on
/// a virtual clock, its function rendering 0x3f, its params carrying the
/// margin changes `margins` gives for its first tick and tick period;
/// `body` runs on its function thread with the schedule, and the reports
/// it gives back.
fn pull_audio<R>(
    name: &str,
    block: u64,
    margins: impl FnOnce(u64, u64) -> Vec<Margin>,
    body: impl FnOnce(&mut Pull<'_, '_, '_>, &Lockstep, Schedule<Mxl<'_>>, &mut Reports) -> R,
) -> R {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, name);
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let rate = Rate::new(48000, 1).unwrap();
    let schedule = Schedule::new(math, rate, block, 1, true, Profile::Singleton, timing()).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let changes = margins(first, schedule.tick_ns());
    let (_feeder, taker) = margined(&schedule, first, start, &changes);
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![audio_output()],
        None,
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    let clock = Lockstep::new(start, 2);
    pull::run(
        &mut lane,
        &clock,
        &stop,
        || clock.thread(),
        |puller| {
            let _leave = Leave(&clock);
            body(puller, &clock, schedule, &mut reports)
        },
    )
}

type Pull<'a, 'd, 'l> = pull::Puller<'a, 'd, 'l, u8, Mxl<'l>, Lockstep>;

fn render(t: &mut Tick<'_>, _: &u8) -> Outcome {
    let (_, mut outs) = t.split();
    for part in outs.samples(AUDIO).channel(0) {
        part.fill(0x3f);
    }
    Outcome::Write
}

// An audio tick the step withholds itself, here one handed out past its
// last instant, goes to the clock thread like every other: it is reported
// behind the tick committed before it, on the clock thread's ring, and so
// behind its own failed writes.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_pull_audio_tick_the_step_withholds_is_reported_by_the_clock_thread() {
    let (first, fates) = pull_audio(
        "pull-late",
        480,
        |_, _| vec![],
        |puller, clock, schedule, reports| {
            let mut tick = puller.next_tick().unwrap();
            let first = tick.index();
            tick.run(render).unwrap();
            assert_eq!(tick.commit(), None);
            // Away to the next tick's last instant: it is handed out late.
            clock.sleep_until(schedule.times(first + 1).unwrap().withhold, u64::MAX);
            let mut tick = puller.next_tick().unwrap();
            assert!(tick.is_late());
            tick.run(render).unwrap();
            assert_eq!(tick.commit(), None);
            clock.sleep(30 * MS);
            (first, fates(reports))
        },
    );
    assert_eq!(
        fates,
        [
            (first, Fate::Committed),
            (first + 1, Fate::Filled(Reason::Late))
        ]
    );
}

// A tick whose process runs past its last instant is withheld by the clock
// thread at that instant, with the fill; handed over after it, it is
// reported withheld late.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_pull_audio_tick_handed_over_after_its_last_instant_is_withheld() {
    let (first, fates) = pull_audio(
        "pull-overrun",
        480,
        |_, _| vec![],
        |puller, clock, schedule, reports| {
            let mut tick = puller.next_tick().unwrap();
            let first = tick.index();
            let withhold = schedule.times(first).unwrap().withhold;
            tick.run(|t, p| {
                clock.sleep_until(withhold + MS, u64::MAX);
                render(t, p)
            })
            .unwrap();
            assert!(!tick.is_late());
            assert_eq!(tick.commit(), None);
            clock.sleep(30 * MS);
            (first, fates(reports))
        },
    );
    assert_eq!(fates, [(first, Fate::Filled(Reason::Late))]);
}

// A pull lane hands out each tick at its due under the margin its params
// carry, through a raise and a lowering by one tick as on the hard host,
// and its clock thread commits each at that margin: none is late.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_pull_lane_hands_out_each_tick_at_its_due_under_the_margin_in_force() {
    let margins = |first, tau| raise_then_lower(first, tau).to_vec();
    let (handed, want, fates) = pull_audio(
        "pull-margin",
        480,
        margins,
        |puller, clock, schedule, reports| {
            let mut handed = Vec::new();
            for _ in 0..9 {
                let mut tick = puller.next_tick().unwrap();
                handed.push((tick.index(), clock.now()));
                tick.run(render).unwrap();
                assert_eq!(tick.commit(), None);
            }
            clock.sleep(30 * MS);
            let first = handed[0].0;
            let changes = margins(first, schedule.tick_ns());
            let want = runs_under(schedule, &changes, first, 9);
            let (mut fates, mut ran) = (vec![], vec![]);
            while let Some(report) = reports.pop() {
                match report {
                    Report::Tick { tick, fate, .. } => fates.push((tick, fate)),
                    Report::Ran { tick, .. } => ran.push(tick),
                    _ => {}
                }
            }
            assert_eq!(ran, every(first, 9), "each run is reported");
            (handed, want, fates)
        },
    );
    assert_eq!(handed, want);
    let committed: Vec<_> = want.iter().map(|&(k, _)| (k, Fate::Committed)).collect();
    assert_eq!(fates, committed);
}

// A pull lane's clock thread times each tick at the margin the params
// carry for that tick, not at the lane's, which moves only once the
// function thread asks for the tick: asked for past its withhold under the
// margin before, the first tick of a raise still runs at its due under the
// raise and commits.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_pull_clock_thread_times_each_tick_at_the_margin_its_params_carry() {
    let raise = |first, tau| {
        vec![Margin {
            from: first + 1,
            margin: timing().margin + 3 * tau,
        }]
    };
    let (k, fates) = pull_audio(
        "pull-margin-clock",
        480,
        raise,
        |puller, clock, schedule, reports| {
            let mut tick = puller.next_tick().unwrap();
            let k = tick.index();
            tick.run(render).unwrap();
            assert_eq!(tick.commit(), None);
            let before = schedule.times(k + 1).unwrap().withhold;
            clock.sleep(before + MS - clock.now());
            let mut tick = puller.next_tick().unwrap();
            let raised = (tick.index(), clock.now());
            tick.run(render).unwrap();
            assert_eq!(tick.commit(), None);
            clock.sleep(30 * MS);
            let changes = raise(k, schedule.tick_ns());
            assert_eq!(
                raised,
                (k + 1, due_under(schedule, timing().margin, &changes, k + 1))
            );
            (k, fates(reports))
        },
    );
    assert_eq!(fates, [(k, Fate::Committed), (k + 1, Fate::Committed)]);
}

// A block longer than half its flow's ring is longer than libmxl writes at
// once, which the lane names: every write of it fails, and each tick's
// failed write is reported, with its status, directly ahead of the tick, a
// tick handed out and never run too.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_pull_audio_tick_is_reported_behind_its_failed_writes() {
    let libmxl = libmxl();
    let math = Mxl::new(&libmxl);
    let rate = Rate::new(48000, 1).unwrap();
    // A second a tick, longer than half the ring of a flow at any history
    // below a second.
    let block = 48000;
    let overlong = |block| {
        let dir = domain_dir(&libmxl, "pull-fits");
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let schedule =
            Schedule::new(math, rate, block, 1, true, Profile::Singleton, timing()).unwrap();
        let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
        let (_feeder, taker) = params(&schedule, first, u64::MAX, math.now());
        let outputs = vec![audio_output()];
        let lane = Lane::<u8, _>::new(&domain, schedule, 1, first, taker, vec![], outputs, None);
        lane.map(|(lane, ..)| lane.overlong()).ok().unwrap()
    };
    assert_eq!(overlong(480), None);
    assert!(overlong(block).is_some_and(|(o, longest)| o == 0 && longest < block));
    let (first, reports) = pull_audio(
        "pull-overlong",
        block,
        |_, _| vec![],
        |puller, clock, _, reports| {
            let mut first = None;
            for i in 0..3 {
                let mut tick = puller.next_tick()?;
                first = first.or(Some(tick.index()));
                // The second is handed out and never run.
                if i != 1 {
                    tick.run(render)?;
                }
                tick.commit();
            }
            clock.sleep(3000 * MS);
            let mut all = Vec::new();
            while let Some(r) = reports.pop() {
                all.push(r);
            }
            Ok::<_, Stop>((first.unwrap(), all))
        },
    )
    .unwrap();
    let ticks: Vec<_> = reports
        .iter()
        .filter(|r| matches!(r, Report::Tick { .. }))
        .collect();
    assert_eq!(ticks.len(), 3, "{reports:?}");
    for (i, k) in (first..first + 3).enumerate() {
        let at = reports
            .iter()
            .position(|r| matches!(r, Report::Tick { tick, .. } if *tick == k))
            .unwrap();
        assert!(at > 0, "tick {k}: {reports:?}");
        assert!(
            matches!(
                reports[at - 1],
                Report::WriteFailed { output: 0, tick, status: MXL_ERR_INVALID_ARG } if tick == k
            ),
            "tick {k} ({i}): {reports:?}"
        );
    }
}

// A step holds two outputs' grains at once: each is written to its own
// member flow.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn two_outputs_lent_at_once_are_written_to_their_flows() {
    const OTHER: Out<Video> = Out::new("other");
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "two");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let mut other = output(Fill::None);
    other.name = "other".into();
    other.def.id = member_flow_id(INPUT, 0);
    let outputs = vec![output(Fill::None), other];
    let (mut lane, _reports, _opener) =
        Lane::new(&domain, schedule, 1, first, taker, vec![], outputs, None).unwrap();
    let end = schedule.times(first + 3).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
    let stopped = hard::run(
        &mut lane,
        |_, t, _| {
            let (_, mut outs) = t.split();
            let [out, other] = outs.get_disjoint_mut([&OUT, &OTHER]);
            out.fill(0x11);
            other.fill(0x22);
            Outcome::Write
        },
        &clock,
        &stop,
    );
    assert_eq!(stopped, Stop::Stopped);
    for (id, byte) in [
        (member_flow_id(OUTPUT, 0), 0x11),
        (member_flow_id(INPUT, 0), 0x22),
    ] {
        let reader = domain.reader(&id, Format::Video, rate()).unwrap();
        let grain = reader.grain(first).unwrap();
        assert!(grain.payload.iter().all(|&x| x == byte), "{id}");
    }
}

// A depth-2 tick's grain is staged and committed at its fence's answer,
// before the next tick computes, though the fence passes the tick after
// the next one is due. Each committed grain is the one `process` staged
// for its own tick, not INVALID.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_staged_grain_is_committed_for_its_own_tick() {
    let libmxl = libmxl();
    let math = Mxl::new(&libmxl);
    let fenced = Timing {
        hold: 60 * MS,
        ..timing()
    };
    let depth = 2;
    let fence = Some(Box::new(After(5 * MS)) as Box<dyn Fence + Send>);
    let dir = domain_dir(&libmxl, &format!("staged-{depth}"));
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let schedule =
        Schedule::new(math, rate(), 1, depth, false, Profile::Replicated, fenced).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let outputs = vec![output(Fill::None)];
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        depth,
        first,
        taker,
        vec![],
        outputs,
        fence,
    )
    .unwrap();
    let end = schedule.times(first + 6).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
    let byte = |k: u64| 0x10 + (k % 8) as u8;
    // A replica's tick thread computes under the denormal mode.
    assert!(mfdk_rt::fpenv::set());
    let stopped = hard::run(
        &mut lane,
        |_, t, _| {
            let b = byte(t.index());
            let (_, mut outs) = t.split();
            outs.get_mut(OUT).fill(b);
            Outcome::Write
        },
        &clock,
        &stop,
    );
    assert_eq!(stopped, Stop::Stopped);
    let fates = fates(&mut reports);
    assert!(fates.len() >= 4, "depth {depth}: {fates:?}");
    let reader = domain
        .reader(&member_flow_id(OUTPUT, 0), Format::Video, rate())
        .unwrap();
    for (k, fate) in fates {
        assert_eq!(fate, Fate::Committed, "depth {depth}, tick {k}");
        let grain = reader
            .grain(k)
            .map(|g| g.payload.iter().all(|&x| x == byte(k)));
        assert_eq!(grain, Ok(true), "depth {depth}, tick {k}");
    }
}

// A depth-2 hard-rt replica holds one tick: its fence passes each tick
// 1 ms after the earliest commit, so the answer comes before the next
// tick computes, and each commit lands by its withhold instant though a
// tick takes 25 of its 40 ms. Were the next tick computed first, the
// answer would wait for that compute and come 7 ms past the withhold.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_depth_2_hard_replica_commits_each_tick_by_its_withhold_instant() {
    struct Answered(Arc<Mutex<Vec<(u64, u64, u64)>>>);
    impl Fence for Answered {
        fn decide(&mut self, held: &Held, now: u64) -> Option<bool> {
            let pass = now >= held.times.earliest + MS;
            if pass {
                let answer = (held.tick, now, held.times.withhold);
                self.0.lock().unwrap().push(answer);
            }
            pass.then_some(true)
        }
    }
    let libmxl = libmxl();
    let math = Mxl::new(&libmxl);
    let dir = domain_dir(&libmxl, "hard-depth-2");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let rate = Rate::new(25, 1).unwrap();
    let schedule = Schedule::new(math, rate, 1, 2, false, Profile::Replicated, timing()).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let answers = Arc::new(Mutex::new(Vec::new()));
    let fence = Some(Box::new(Answered(answers.clone())) as Box<dyn Fence + Send>);
    let mut out = output(Fill::None);
    out.def.rate = rate;
    let (mut lane, mut reports, _opener) =
        Lane::new(&domain, schedule, 2, first, taker, vec![], vec![out], fence).unwrap();
    let end = schedule.times(first + 12).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
    assert!(mfdk_rt::fpenv::set());
    let stopped = hard::run(
        &mut lane,
        |_, t, _| {
            clock.sleep(25 * MS);
            let (_, mut outs) = t.split();
            outs.get_mut(OUT).fill(0x5a);
            Outcome::Write
        },
        &clock,
        &stop,
    );
    let fates = fates(&mut reports);
    assert_eq!(stopped, Stop::Stopped);
    assert!(fates.len() >= 8, "{fates:?}");
    assert!(
        fates.iter().all(|(_, f)| *f == Fate::Committed),
        "{fates:?}"
    );
    let answers = answers.lock().unwrap();
    assert!(answers.len() >= fates.len(), "{answers:?}");
    for &(tick, at, withhold) in answers.iter() {
        assert!(
            at <= withhold,
            "tick {tick} answered {} ns past its withhold",
            at - withhold
        );
    }
}

// A replica's tick computed with the denormal mode unset, or left unset
// by process, is withheld as Fpenv; once the mode holds before and after
// process the ticks commit again. A singleton has nothing to differ from
// and commits through.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_replica_withholds_a_tick_computed_without_the_denormal_mode() {
    let libmxl = libmxl();
    let math = Mxl::new(&libmxl);
    for profile in [Profile::Replicated, Profile::Singleton] {
        let name = match profile {
            Profile::Replicated => "fpenv-replicated",
            Profile::Singleton => "fpenv-singleton",
        };
        let dir = domain_dir(&libmxl, name);
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let schedule = Schedule::new(math, rate(), 1, 1, false, profile, timing()).unwrap();
        let start = math.now();
        let first = schedule.first_tick(start, 20 * MS).unwrap();
        let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
        let fence =
            (profile == Profile::Replicated).then(|| Box::new(After(0)) as Box<dyn Fence + Send>);
        let (mut lane, mut reports, _opener) = Lane::new(
            &domain,
            schedule,
            1,
            first,
            taker,
            vec![],
            vec![output(Fill::None)],
            fence,
        )
        .unwrap();
        let end = schedule.times(first + 12).unwrap().due;
        let stop = AtomicBool::new(false);
        let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
        let fates = thread::scope(|s| {
            s.spawn(|| {
                assert!(mfdk_rt::fpenv::set());
                let stopped = hard::run(
                    &mut lane,
                    |_, t, p| {
                        // Unset by process at first + 4: that tick and the next,
                        // which starts without it, are computed without the mode.
                        if t.index() == first + 4 {
                            mfdk_rt::fpenv::clear();
                        } else if t.index() == first + 5 {
                            mfdk_rt::fpenv::set();
                        }
                        copy(t, p)
                    },
                    &clock,
                    &stop,
                );
                assert_eq!(stopped, Stop::Stopped);
                fates(&mut reports)
            })
            .join()
            .unwrap()
        });
        assert!(fates.len() >= 8, "{fates:?}");
        for &(tick, fate) in &fates {
            let off = tick == first + 4 || tick == first + 5;
            let want = match profile {
                Profile::Replicated if off => Fate::Withheld(Reason::Fpenv),
                _ => Fate::Committed,
            };
            assert_eq!(fate, want, "{name} tick {tick}");
        }
    }
}

/// Each tick shown, with its bytes and channels: one for a grain.
type Shown = Arc<Mutex<Vec<(u64, Vec<u8>, usize)>>>;

/// Withholds every tick, and keeps each tick's content shown.
struct Withholds(Shown);

impl Fence for Withholds {
    fn decide(&mut self, _: &Held, _: u64) -> Option<bool> {
        Some(false)
    }

    fn withheld(&mut self, tick: u64, output: usize, content: Content<'_>) {
        assert_eq!(output, 0);
        let (bytes, channels) = match content {
            Content::Grain(grain) => (grain, 1),
            Content::Samples { bytes, channels } => (bytes, channels),
        };
        self.0
            .lock()
            .unwrap()
            .push((tick, bytes.to_vec(), channels));
    }
}

// A tick the fence withholds is shown to it as process computed it,
// before the lane writes it INVALID, at depth 1 and staged. One withheld
// for its result is not.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_tick_the_fence_withholds_is_shown_to_it_as_computed() {
    let libmxl = libmxl();
    let math = Mxl::new(&libmxl);
    for depth in [1, 2] {
        let dir = domain_dir(&libmxl, &format!("shown-{depth}"));
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let profile = Profile::Replicated;
        let schedule = Schedule::new(math, rate(), 1, depth, false, profile, timing()).unwrap();
        let start = math.now();
        let first = schedule.first_tick(start, 20 * MS).unwrap();
        let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
        let shown = Shown::default();
        let fence = Box::new(Withholds(shown.clone())) as Box<dyn Fence + Send>;
        let (mut lane, mut reports, _opener) = Lane::new(
            &domain,
            schedule,
            depth,
            first,
            taker,
            vec![],
            vec![output(Fill::None)],
            Some(fence),
        )
        .unwrap();
        let end = schedule.times(first + 8).unwrap().due;
        let stop = AtomicBool::new(false);
        let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
        let fates = thread::scope(|s| {
            s.spawn(|| {
                assert!(mfdk_rt::fpenv::set());
                let stopped = hard::run(
                    &mut lane,
                    |_, t, _| {
                        let index = t.index();
                        t.split().1.get_mut(OUT).fill(index as u8);
                        match index - first {
                            2 => Outcome::Suspect("suspect"),
                            _ => Outcome::Write,
                        }
                    },
                    &clock,
                    &stop,
                );
                assert_eq!(stopped, Stop::Stopped);
                fates(&mut reports)
            })
            .join()
            .unwrap()
        });
        assert!(fates.len() >= 4, "{fates:?}");
        let shown = shown.lock().unwrap();
        for &(tick, fate) in &fates {
            let grain = shown.iter().find(|(t, ..)| *t == tick).map(|(_, g, _)| g);
            match fate {
                Fate::Withheld(Reason::Fence) => {
                    let g = grain.unwrap_or_else(|| panic!("tick {tick} not shown"));
                    assert!(g.iter().all(|&b| b == tick as u8), "tick {tick}");
                }
                _ => assert_eq!(grain, None, "tick {tick} {fate:?}"),
            }
        }
        let suspect = (first + 2, Fate::Withheld(Reason::Suspect));
        assert!(fates.contains(&suspect), "{fates:?}");
        assert!(fates.contains(&(first + 3, Fate::Withheld(Reason::Fence))));
    }
}

// The pull host withholds a replica's tick computed without the denormal
// mode, or left without it by process, as the hard-rt host does; a
// singleton commits through. The replica's fence passes every tick, so
// none of a video lane is withheld as Fence: the step asks the fence.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_pull_replica_withholds_a_tick_computed_without_the_denormal_mode() {
    let libmxl = libmxl();
    let math = Mxl::new(&libmxl);
    for profile in [Profile::Replicated, Profile::Singleton] {
        let name = match profile {
            Profile::Replicated => "pull-fpenv-replicated",
            Profile::Singleton => "pull-fpenv-singleton",
        };
        let dir = domain_dir(&libmxl, name);
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let schedule = Schedule::new(math, rate(), 1, 1, false, profile, timing()).unwrap();
        let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
        let (_feeder, taker) = params(&schedule, first, u64::MAX, math.now());
        let fence =
            (profile == Profile::Replicated).then(|| Box::new(After(0)) as Box<dyn Fence + Send>);
        let (mut lane, _reports, _opener) = Lane::new(
            &domain,
            schedule,
            1,
            first,
            taker,
            vec![],
            vec![output(Fill::None)],
            fence,
        )
        .unwrap();
        let stop = AtomicBool::new(false);
        let fates = thread::scope(|s| {
            s.spawn(|| {
                assert!(mfdk_rt::fpenv::set());
                pull::run(
                    &mut lane,
                    &math,
                    &stop,
                    || {},
                    |puller| {
                        let mut fates = Vec::with_capacity(8);
                        for n in 0..8 {
                            let mut tick = puller.next_tick().unwrap();
                            tick.run(|t, p| {
                                // Unset by process at the fourth tick: that
                                // tick and the next, which starts without
                                // it, are computed without the mode.
                                if n == 3 {
                                    mfdk_rt::fpenv::clear();
                                } else if n == 4 {
                                    mfdk_rt::fpenv::set();
                                }
                                copy(t, p)
                            })
                            .unwrap();
                            fates.push(tick.commit().unwrap());
                        }
                        fates
                    },
                )
            })
            .join()
            .unwrap()
        });
        for (n, &fate) in fates.iter().enumerate() {
            let fpenv = matches!(
                fate,
                Fate::Withheld(Reason::Fpenv) | Fate::Filled(Reason::Fpenv)
            );
            let off = n == 3 || n == 4;
            assert_eq!(
                fpenv,
                off && profile == Profile::Replicated,
                "{name} tick {n}: {fate:?}"
            );
            if fpenv {
                assert_eq!(fate, Fate::Withheld(Reason::Fpenv));
            }
            assert_ne!(fate, Fate::Withheld(Reason::Fence), "{name} tick {n}");
        }
    }
}

/// Params from tick `first` that the reducer halts over `halted`, covering
/// every tick.
fn halting<M: IndexMath>(
    schedule: &Schedule<M>,
    first: u64,
    halted: &Range<u64>,
) -> (Feeder<u8>, mfdk_rt::params::Taker<u8>) {
    let (mut feeder, taker) = feed::<u8>();
    for (from, params) in [
        (first, Some(Box::new(1))),
        (halted.start, None),
        (halted.end, Some(Box::new(1))),
    ] {
        let start = schedule.times(from).unwrap().start;
        assert!(feeder.push(Slot { from, params }, start, start).is_ok());
    }
    feeder.cover(u64::MAX);
    (feeder, taker)
}

// A replica's tick the reducer halted is withheld as Halted and never
// processed, and the ticks after it run on: once the params follow again
// they are processed and commit.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_replica_withholds_the_ticks_its_reducer_halted_unprocessed() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "halted");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = Schedule::new(math, rate(), 1, 1, false, Profile::Replicated, timing()).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let halted = first + 3..first + 6;
    let (_feeder, taker) = halting(&schedule, first, &halted);
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![output(Fill::None)],
        Some(Box::new(After(0))),
    )
    .unwrap();
    let end = schedule.times(first + 12).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
    let (computed, fates) = thread::scope(|s| {
        s.spawn(|| {
            assert!(mfdk_rt::fpenv::set());
            let mut computed = Vec::with_capacity(16);
            let stopped = hard::run(
                &mut lane,
                |_, t, p| {
                    computed.push(t.index());
                    copy(t, p)
                },
                &clock,
                &stop,
            );
            assert_eq!(stopped, Stop::Stopped);
            (computed, fates(&mut reports))
        })
        .join()
        .unwrap()
    });
    assert!(fates.len() >= 8, "{fates:?}");
    for (n, &(tick, fate)) in fates.iter().enumerate() {
        assert_eq!(tick, first + n as u64);
        let want = if halted.contains(&tick) {
            Fate::Withheld(Reason::Halted)
        } else {
            Fate::Committed
        };
        assert_eq!(fate, want, "tick {tick}");
    }
    let processed: Vec<u64> = (first..)
        .filter(|k| !halted.contains(k))
        .take(computed.len())
        .collect();
    assert_eq!(computed, processed);
}

// No settle follows a tick the reducer halted, which was not processed,
// so a class-3 donor copies its state only after a tick it processed:
// every other tick settles, in order.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn no_settle_follows_a_tick_the_reducer_halted() {
    struct Settles(Vec<u64>);
    impl hard::Step<u8> for Settles {
        fn process(&mut self, _: u64, t: &mut Tick<'_>, p: &u8) -> Outcome {
            copy(t, p)
        }

        fn settled(&mut self, tick: u64, _: u64) {
            self.0.push(tick);
        }
    }
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "halted-settles");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = Schedule::new(math, rate(), 1, 1, false, Profile::Replicated, timing()).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let halted = first + 3..first + 6;
    let (_feeder, taker) = halting(&schedule, first, &halted);
    let (mut lane, _reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![output(Fill::None)],
        Some(Box::new(After(0))),
    )
    .unwrap();
    let end = schedule.times(first + 12).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
    let settled = thread::scope(|s| {
        s.spawn(|| {
            assert!(mfdk_rt::fpenv::set());
            let mut step = Settles(Vec::with_capacity(16));
            let stopped = hard::run_step(&mut lane, &mut step, &clock, &stop);
            assert_eq!(stopped, Stop::Stopped);
            step.0
        })
        .join()
        .unwrap()
    });
    let processed: Vec<u64> = (first..)
        .filter(|k| !halted.contains(k))
        .take(settled.len())
        .collect();
    assert!(settled.len() >= 6, "{settled:?}");
    assert_eq!(settled, processed);
}

// The pull host withholds a tick the reducer halted as the hard-rt host
// does: `run` does not call `process` on it, its commit reports it
// withheld as Halted, and the next tick is handed out. Both threads run on
// a virtual clock, so no tick is late.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_pull_replica_withholds_the_ticks_its_reducer_halted_unprocessed() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "pull-halted");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = Schedule::new(math, rate(), 1, 1, false, Profile::Replicated, timing()).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let halted = first + 3..first + 6;
    let (_feeder, taker) = halting(&schedule, first, &halted);
    let (mut lane, _reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![output(Fill::None)],
        Some(Box::new(After(0))),
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    let clock = Lockstep::new(start, 2);
    let ticks = thread::scope(|s| {
        s.spawn(|| {
            assert!(mfdk_rt::fpenv::set());
            pull::run(
                &mut lane,
                &clock,
                &stop,
                || clock.thread(),
                |puller| {
                    let _leave = Leave(&clock);
                    let mut ticks = Vec::with_capacity(8);
                    for _ in 0..8 {
                        let mut tick = puller.next_tick().unwrap();
                        let k = tick.index();
                        let mut processed = false;
                        tick.run(|t, p| {
                            processed = true;
                            copy(t, p)
                        })
                        .unwrap();
                        ticks.push((k, processed, tick.commit().unwrap()));
                    }
                    ticks
                },
            )
        })
        .join()
        .unwrap()
    });
    for (n, &(tick, processed, fate)) in ticks.iter().enumerate() {
        assert_eq!(tick, first + n as u64);
        let halts = halted.contains(&tick);
        assert_eq!(processed, !halts, "tick {tick}");
        let want = if halts {
            Fate::Withheld(Reason::Halted)
        } else {
            Fate::Committed
        };
        assert_eq!(fate, want, "tick {tick}");
    }
}

// The pull host takes each input's committed state before `process`, as
// the hard-rt host does: an input without a flow fails its read and hands
// its constant as a fill, and once the set takes it down hands the same
// constant as content. A singleton writes its output's constant for a tick
// it withholds.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_pull_singleton_takes_input_states_and_writes_its_constant() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "pull-constant");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
    let (mut feeder, taker) = params(&schedule, first, first, math.now());
    let down = InputState::Filled(Fill::Constant);
    let change = Change {
        from: first + 2,
        input: 0,
        state: down,
        flow: None,
        route: None,
    };
    assert!(feeder.change(change).is_ok());
    feeder.cover(u64::MAX);
    let constant = vec![0xc5; 1024];
    let spec = InputSpec {
        constant: constant.clone(),
        ..input(Fill::Constant)
    };
    let filled = vec![0x3c; 1024];
    let out = OutputSpec {
        constant: filled.clone(),
        ..output(Fill::Constant)
    };
    let (mut lane, _reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![spec],
        vec![out],
        None,
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    let (seen, withheld) = pull::run(
        &mut lane,
        &math,
        &stop,
        || {},
        |puller| {
            let mut seen = Vec::with_capacity(4);
            let mut withheld = None;
            for n in 0..4 {
                let mut tick = puller.next_tick().unwrap();
                let k = tick.index();
                tick.run(|t, _| {
                    let (ins, mut outs) = t.split();
                    let read = match ins.get(IN) {
                        Read::Ready(bytes) => (true, bytes.to_vec()),
                        Read::Filled(bytes) => (false, bytes.to_vec()),
                        Read::Missing => panic!("a constant fill always has a view"),
                    };
                    seen.push((k - first, ins.input_state(IN), read));
                    outs.get_mut(OUT).fill(0x11);
                    if n == 3 {
                        Outcome::Suspect("withheld")
                    } else {
                        Outcome::Write
                    }
                })
                .unwrap();
                let fate = tick.commit().unwrap();
                if n == 3 {
                    withheld = Some((k, fate));
                }
            }
            (seen, withheld)
        },
    );
    let live = InputState::Live;
    assert_eq!(
        seen,
        [
            (0, live, (false, constant.clone())),
            (1, live, (false, constant.clone())),
            (2, down, (true, constant.clone())),
            (3, down, (true, constant)),
        ]
    );
    let (tick, fate) = withheld.unwrap();
    assert!(matches!(fate, Fate::Filled(_)), "{fate:?}");
    let r = domain
        .reader(&member_flow_id(OUTPUT, 0), Format::Video, rate())
        .unwrap();
    assert_eq!(r.grain(tick).unwrap().payload, &filled[..]);
}

// An input whose flow appears after the lane is built is opened once,
// however many ticks pass while the opener works.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_opener_opens_a_late_flow_once() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "opener");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let (mut lane, mut reports, end) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![input(Fill::None)],
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    let _input = domain.grain_writer(&video(INPUT.into(), 64, 4)).unwrap();
    let stop = AtomicBool::new(false);
    let reopened = AtomicUsize::new(0);
    let deadline = Instant::now() + Duration::from_millis(300);
    thread::scope(|s| {
        s.spawn(|| opener::run(end, &stop));
        let clock = Virtual::new(start, |_| {
            while let Some(report) = reports.pop() {
                if let Report::Reopen { reason, .. } = report {
                    assert_eq!(reason, Reopened::Absent);
                    reopened.fetch_add(1, Ordering::Relaxed);
                }
            }
            if Instant::now() >= deadline {
                stop.store(true, Ordering::Release);
            }
        });
        assert_eq!(
            hard::run(&mut lane, |_, t, p| copy(t, p), &clock, &stop),
            Stop::Stopped
        );
    });
    assert_eq!(reopened.load(Ordering::Relaxed), 1);
    assert_eq!(reports.counts().dropped, 0);
}

/// An audio input on the 50/1 domain, filled with silence.
fn audio_input() -> InputSpec {
    InputSpec {
        format: Format::Audio,
        fill: Fill::Silence,
        channels: 2,
        ..input(Fill::None)
    }
}

/// The input's audio flow, two channels at `rate`.
fn audio_flow(rate: Rate) -> FlowDef {
    FlowDef {
        rate,
        essence: Essence::Audio { channels: 2 },
        ..video(INPUT.into(), 64, 4)
    }
}

// An audio input on a 50/1 domain whose untagged flow is absent at start opens at
// the flow's own 48 kHz once it appears, and reads 960 samples a tick.
// The margin it needs there, 12 ms, is raised above the lane's 10 ms
// before its first read, and held in the margin in force. Read at the
// domain's rate, the flow would be refused and the input filled on every
// tick.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_absent_audio_input_opens_at_its_flows_rate() {
    let (seen, margin) = open_absent_audio("rate", None, None, None);
    assert_eq!(
        seen,
        [
            Report::Margin {
                input: 0,
                margin: 12 * MS
            },
            Report::Reopen {
                input: 0,
                reason: Reopened::Absent
            }
        ]
    );
    // Held where the supervisor reads it each turn, with or without the
    // report, which a full ring drops.
    assert_eq!(margin, 12 * MS);
}

// With a raise allowance of 1 ms the margin the flow's rate needs, 12 ms,
// is past the 10 ms floor plus the allowance: the margin rises to 11 ms
// and no further, so the write lateness stays within what the member
// flows publish, and the shortfall is reported as `margin_ceiling`.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_singleton_margin_rises_no_further_than_its_allowance() {
    let (seen, margin) = open_absent_audio("ceiling", Some(MS), None, None);
    assert_eq!(
        seen,
        [
            Report::MarginCeiling {
                input: 0,
                margin: 12 * MS
            },
            Report::Margin {
                input: 0,
                margin: 11 * MS
            },
            Report::Reopen {
                input: 0,
                reason: Reopened::Absent
            }
        ]
    );
    assert_eq!(margin, 11 * MS);
}

// The floor of a flow that names its write lateness comes from that tag,
// which the start and the flow's commit count. Its open asks for neither the
// configured floor nor the default one: no raise, and no `margin_ceiling`,
// whose alert would fire on an instance that reads the flow in time.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_tagged_flow_opens_without_the_untagged_floor() {
    let tag = Some((-50 * MS as i64, -50 * MS as i64));
    for (name, floor) in [("tagged", None), ("tagged-floor", Some(50 * MS))] {
        let (seen, margin) = open_absent_audio(name, Some(MS), floor, tag);
        assert_eq!(
            seen,
            [Report::Reopen {
                input: 0,
                reason: Reopened::Absent
            }],
            "{name}"
        );
        assert_eq!(margin, 10 * MS, "{name}");
    }
}

/// Opens an audio input of the configured `floor` whose 48 kHz flow, with
/// the tags `lateness`, appears after the build, on a 50/1 singleton domain
/// with raise allowance `raise`, and gives the margin and reopen reports and
/// the margin in force.
fn open_absent_audio(
    name: &str,
    raise: Option<u64>,
    floor: Option<u64>,
    lateness: Option<(i64, i64)>,
) -> (Vec<Report>, u64) {
    const MIC: In<Audio> = In::new("in");
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, name);
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let upstream = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let mut schedule = schedule(math);
    if let Some(raise) = raise {
        schedule.allow_raise(raise);
    }
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    // The log's own margin, in force late, takes no raise back.
    let logged = Margin {
        from: first + 7,
        margin: schedule.timing().margin,
    };
    let (_feeder, taker) = margined(&schedule, first, start, &[logged]);
    let (mut lane, mut reports, end) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![InputSpec {
            floor,
            ..audio_input()
        }],
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    let margin = lane.margin_in_force();
    // The flow appears after the build, with nine ticks written ahead,
    // within the half of its ring a reader reaches.
    let mut w = upstream
        .sample_writer(&FlowDef {
            lateness,
            ..audio_flow(Rate::new(48000, 1).unwrap())
        })
        .unwrap();
    let last = first + 9;
    for k in first..last {
        w.write_zeros(960 * k..960 * (k + 1)).unwrap();
    }
    let stop = AtomicBool::new(false);
    let mut read = vec![];
    thread::scope(|s| {
        s.spawn(|| opener::run(end, &stop));
        let mut step = |t: &mut Tick<'_>, _: &u8| {
            if t.index() + 1 >= last {
                stop.store(true, Ordering::Release);
            }
            let (ins, mut outs) = t.split();
            if let Read::Ready(view) = ins.samples(MIC) {
                let [a, b] = view.channel(1);
                read.push(a.len() + b.len());
            }
            outs.get_mut(OUT).fill(0);
            Outcome::Write
        };
        assert_eq!(
            hard::run(&mut lane, |_, t, p| step(t, p), &math, &stop),
            Stop::Stopped
        );
    });
    assert!(!read.is_empty(), "the input never read its flow");
    assert!(read.iter().all(|bytes| *bytes == 960 * 4), "{read:?}");
    let mut seen = vec![];
    while let Some(report) = reports.pop() {
        if matches!(
            report,
            Report::Reopen { .. } | Report::Margin { .. } | Report::MarginCeiling { .. }
        ) {
            seen.push(report);
        }
    }
    assert_eq!(reports.refused(), None);
    (seen, margin.load(Ordering::Acquire))
}

// A flow at a rate the input cannot take is not opened and is reported,
// once, whatever the times the opener is asked again: at 25 Hz a tick of
// the 50/1 domain can hold no sample.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_flow_at_a_rate_no_tick_can_hold_is_reported_once() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "slow");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let (mut lane, mut reports, end) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![audio_input()],
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    let _input = domain
        .sample_writer(&audio_flow(Rate::new(25, 1).unwrap()))
        .unwrap();
    let stop = AtomicBool::new(false);
    let (ticks, reopened) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let deadline = Instant::now() + Duration::from_millis(300);
    thread::scope(|s| {
        s.spawn(|| opener::run(end, &stop));
        // Virtual time: the stall time between two asks, 100 ticks, passes
        // many times.
        let clock = Virtual::new(start, |_| {
            while let Some(report) = reports.pop() {
                match report {
                    Report::Tick { .. } => ticks.fetch_add(1, Ordering::Relaxed),
                    Report::Reopen { .. } => reopened.fetch_add(1, Ordering::Relaxed),
                    _ => 0,
                };
            }
            if Instant::now() >= deadline {
                stop.store(true, Ordering::Release);
            }
        });
        let step = |t: &mut Tick<'_>, _: &u8| {
            t.split().1.get_mut(OUT).fill(0);
            Outcome::Write
        };
        assert_eq!(
            hard::run(&mut lane, |_, t, p| step(t, p), &clock, &stop),
            Stop::Stopped
        );
    });
    assert!(
        ticks.into_inner() > 300,
        "the opener was asked once at most"
    );
    assert_eq!(reopened.into_inner(), 0, "the flow was opened");
    let Some((0, Absent::Mismatch(m))) = reports.refused() else {
        panic!("the refused flow was not reported");
    };
    assert_eq!(
        (m.field, m.expected.as_str(), m.found.as_str()),
        ("sample_rate", "at least 50/1", "25/1")
    );
    assert_eq!(reports.refused(), None);
}

// An input that stops is read as its last good grain, whole, and an input
// whose flow is created again is reopened by the opener and read again.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_stopped_input_repeats_and_a_recreated_one_is_reopened() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "repeat");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, math.now());
    // A 720p frame, far larger than a data grain.
    let def = video(INPUT.into(), 1280, 720);
    let stop = AtomicBool::new(false);
    let writing = AtomicBool::new(true);
    // The input's writer, a grain per tick at its index's start, the
    // index's low byte as content and its complement as the last byte.
    let write = |w: &mut GrainWriter<'_, '_>, from: u64, upto: u64| {
        for i in from..upto {
            math.sleep_until(math.time_of(rate(), i));
            let mut g = w.open(i).unwrap();
            let payload = g.payload();
            payload.fill(i as u8 & 0x7f);
            *payload.last_mut().unwrap() = !(i as u8) & 0x7f;
            g.commit().unwrap();
        }
    };
    let (mut lane, mut reports, opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![input(Fill::Repeat)],
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    // The flow appears after the lane is built, before its first tick.
    let mut w = domain.grain_writer(&def).unwrap();
    // What each tick wrote, allocated up front.
    let mut seen = Vec::with_capacity(400);
    let mut reads = vec![];
    let (fates, reopened) = thread::scope(|s| {
        s.spawn(|| opener::run(opener, &stop));
        let feed = s.spawn(|| {
            write(&mut w, first.saturating_sub(5), first + 10);
            // Gone for ten ticks, then created again: past the stall time
            // of 2 s, the opener reopens it.
            drop(w);
            let _ = fs::remove_dir_all(domain.flow_path(INPUT));
            math.sleep_until(math.time_of(rate(), first + 20));
            let mut w = domain.grain_writer(&def).unwrap();
            write(&mut w, first + 20, first + 200);
            writing.store(false, Ordering::Release);
        });
        let run = s.spawn(|| {
            hard::run(
                &mut lane,
                |_, t, p| {
                    let outcome = copy(t, p);
                    let tick = t.index();
                    let (_, mut outs) = t.split();
                    seen.push((tick, outs.get_mut(OUT)[0]));
                    outcome
                },
                &math,
                &stop,
            )
        });
        feed.join().unwrap();
        stop.store(true, Ordering::Release);
        assert_eq!(run.join().unwrap(), Stop::Stopped);
        let (mut fates, mut reopened) = (vec![], vec![]);
        while let Some(report) = reports.pop() {
            match report {
                Report::Tick { tick, fate, .. } => fates.push((tick, fate)),
                Report::Reopen { reason, .. } => reopened.push(reason),
                Report::Read {
                    input: 0,
                    tick,
                    from,
                    to,
                    rate: read_at,
                    found,
                } => {
                    assert_eq!((from, to, read_at), (tick, tick + 1, rate()));
                    reads.push((tick, found));
                }
                _ => {}
            }
        }
        (fates, reopened)
    });
    assert!(!writing.load(Ordering::Acquire));
    assert_eq!(
        reopened,
        [Reopened::Absent, Reopened::Stalled],
        "opened when it appeared and when recreated"
    );
    // Each computed tick says what it found: nothing while the flow is
    // gone and the reader still held, the grains again well past the reopen.
    let found = |ticks: std::ops::Range<u64>| {
        let of: Vec<_> = (reads.iter().filter(|(t, _)| ticks.contains(t)))
            .map(|(_, f)| *f)
            .collect();
        assert!(!of.is_empty(), "{reads:?}");
        of
    };
    let gone = found(first + 25..first + 90);
    assert!(
        gone.iter().all(|f| matches!(f, Found::Failed(_))),
        "{gone:?}"
    );
    let back = found(first + 150..first + 190);
    assert!(back.contains(&Found::Good), "{back:?}");
    // A test thread is not SCHED_FIFO, so a tick may commit late, or be
    // computed past its last instant and written with the fill. No read
    // of the stopped or recreated input fails.
    assert!(
        fates.iter().all(|&(_, fate)| matches!(
            fate,
            Fate::Committed | Fate::Late | Fate::Filled(Reason::Late)
        )),
        "{fates:?}"
    );
    // Not every tick is filled: the lane reads both inputs.
    assert!(
        fates
            .iter()
            .any(|&(_, fate)| matches!(fate, Fate::Committed | Fate::Late)),
        "{fates:?}"
    );
    // Ticks past the input's last grain repeat all of it, flagged by the
    // step. The opener reopens the input once its head stalled for the
    // stall time: 2 s, 100 ticks at 50/1, from first + 10, so near
    // first + 110. Ticks well past that read the new flow, so a reopen
    // that stalls after its first grains fails. Which
    // tick ends the run depends on when the threads run: one that reads
    // late finds its grain, and the last good one, gone from the ring, and
    // a repeat holds nothing since the reopen.
    let held = !(first + 9) as u8 & 0x7f | 0x80;
    assert!(
        seen.iter()
            .any(|&(tick, byte)| tick > first + 10 && byte == held),
        "{seen:?}"
    );
    assert!(
        seen.iter()
            .any(|&(tick, byte)| tick >= first + 150 && byte == tick as u8 & 0x7f),
        "{seen:?}"
    );
}

// The function's thread pulls, runs and commits every tick, in order.
// While it is away, the clock thread withholds the ticks it misses, so the
// output's head keeps moving, and the function still computes them.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_pull_host_computes_the_ticks_its_function_misses() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "pull");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, math.now());
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    let out = domain
        .reader(&member_flow_id(OUTPUT, 0), Format::Video, rate())
        .unwrap();
    let stop = AtomicBool::new(false);
    let mut computed = Vec::with_capacity(64);
    let (written, lates, stopped) = pull::run(
        &mut lane,
        &math,
        &stop,
        || {},
        |puller| {
            let (mut written, mut lates) = (None, vec![]);
            let mut next = first;
            for n in 0..30 {
                if n == 10 {
                    // Beyond the catch-up budget: the ticks missed are a gap.
                    let before = out.head().unwrap();
                    thread::sleep(Duration::from_millis(300));
                    // The clock thread moves the head on while the step is
                    // away, however late its passes run.
                    let stuck = math.now() + 10_000 * MS;
                    let mut after = out.head().unwrap();
                    while after < before + 10 {
                        assert!(math.now() < stuck, "the head stopped at {after}");
                        math.sleep_until(math.now() + MS);
                        after = out.head().unwrap();
                    }
                    written = out.grain(after).err();
                }
                if n == 20 {
                    // Past the next tick's last instant, within the budget.
                    math.sleep_until(schedule.times(next).unwrap().due + 31 * MS);
                }
                let mut tick = puller.next_tick().unwrap();
                next = tick.index() + 1;
                if tick.is_late() {
                    lates.push(tick.index());
                }
                tick.run(|t, p| {
                    computed.push(t.index());
                    copy(t, p)
                })
                .unwrap();
                // Dropped after it ran, the tick is committed all the same.
                if n != 25 {
                    tick.commit();
                }
            }
            stop.store(true, Ordering::Release);
            let stopped = puller.next_tick().err();
            (written, lates, stopped)
        },
    );
    assert_eq!(stopped, Some(Stop::Stopped));
    let (mut fates, mut gaps) = (vec![], vec![]);
    while let Some(report) = reports.pop() {
        match report {
            Report::Tick { tick, fate, .. } => fates.push((tick, fate)),
            Report::Gap { from, to } => gaps.push(from..to),
            _ => {}
        }
    }
    assert!(!gaps.is_empty());
    let want: Vec<u64> = (first..)
        .filter(|t| !gaps.iter().any(|gap| gap.contains(t)))
        .take(30)
        .collect();
    assert_eq!(computed, want);
    assert_eq!(fates.iter().map(|f| f.0).collect::<Vec<_>>(), computed);
    // A tick handed out past its last instant is the clock thread's and
    // withheld; any other commits, on time or late, or is withheld late
    // where the clock thread claimed it first.
    assert!(!lates.is_empty(), "{fates:?}");
    for &(tick, fate) in &fates {
        if lates.contains(&tick) {
            assert_eq!(fate, Fate::Filled(Reason::Late), "tick {tick}");
        } else {
            let fates = [Fate::Committed, Fate::Late, Fate::Filled(Reason::Late)];
            assert!(fates.contains(&fate), "tick {tick}: {fate:?}");
        }
    }
    // Not every tick is withheld: the step's own writes commit.
    assert!(
        fates
            .iter()
            .any(|&(_, fate)| matches!(fate, Fate::Committed | Fate::Late)),
        "{fates:?}"
    );
    // The clock thread wrote the missed ticks INVALID, the output's fill.
    assert_eq!(written, Some(Failure::Invalid));
}

// A tick whose last instant passes between `next_tick` and `run` belongs
// to the clock thread and is still computed; a panic in `process` ends
// the run with a fault and the tick withheld.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_pull_tick_the_clock_took_is_computed_and_a_panic_ends_the_run() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "fault");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, math.now());
    let (mut lane, _reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    let (computed, fate, fault, faulted, after) = pull::run(
        &mut lane,
        &math,
        &stop,
        || {},
        |puller| {
            let mut tick = puller.next_tick().unwrap();
            let k = tick.index();
            let last = schedule.times(k).unwrap().withhold;
            math.sleep_until(last + 20 * MS);
            let mut computed = None;
            tick.run(|t, p| {
                computed = Some(t.index());
                copy(t, p)
            })
            .unwrap();
            let fate = tick.commit().unwrap();
            let mut tick = puller.next_tick().unwrap();
            let fault = tick.run(|_, _| panic!("a fault in process"));
            let faulted = tick.commit().unwrap();
            (
                computed == Some(k),
                fate,
                fault,
                faulted,
                puller.next_tick().err(),
            )
        },
    );
    assert!(computed);
    assert_eq!(fate, Fate::Filled(Reason::Late));
    assert!(matches!(fault, Err(Stop::Fault { .. })), "{fault:?}");
    assert_eq!(faulted, Fate::Filled(Reason::Fault));
    assert!(matches!(after, Some(Stop::Fault { .. })), "{after:?}");
}

/// Set in the child runs of the pull crash test: the directory of its
/// fault record, and the tick boundary its restart halts from.
const PULL_CHILD: &str = "MFDK_RT_TEST_PULL_CRASH";
const PULL_HALT: &str = "MFDK_RT_TEST_PULL_HALT";
const PULL_PANIC: &str = "MFDK_RT_TEST_PULL_PANIC";
/// The command applied last before the faulted tick, and the one it
/// applies, as the reducer tells the pull thread.
const LAST: Id = [1; 16];
const APPLIES: Id = [2; 16];

/// Enters each of the pull thread's `process` calls on its slot.
struct Entering(Armed<'static>);

impl pull::Enter for Entering {
    fn enter(&mut self, start: u64) -> InCall<'_> {
        self.0.enter(Stage::Process, start, Some(LAST), &[APPLIES])
    }
}

/// Pulls three ticks under the record in `dir`, aborting in each `process`
/// call, or with `PULL_PANIC` panicking in the first; with a halt at or
/// before the first, they are withheld unrun.
fn pull_crash(dir: &str) {
    let panics = env::var_os(PULL_PANIC).is_some();
    let (record, _) = Record::open(&Path::new(dir).join("fault")).unwrap();
    let record: &'static Record = Box::leak(Box::new(record));
    fault::install(record).unwrap();
    let mut entering = Entering(record.arm().unwrap());
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "pull-crash");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    // A tick the puller is late for is withheld `Late`, not `Halted`, so the
    // first tick leaves the lane's set-up time even on a loaded host.
    let first = schedule.first_tick(math.now(), 200 * MS).unwrap();
    let start = schedule.times(first).unwrap().start;
    let halt = env::var(PULL_HALT)
        .ok()
        .map(|at| at.parse::<u64>().unwrap());
    let halts = halt.is_some_and(|at| at <= start);
    let (mut feeder, taker) = feed::<u8>();
    let slot = Slot {
        from: first,
        params: (!halts).then(|| Box::new(1)),
    };
    assert!(feeder.push(slot, start, math.now()).is_ok());
    feeder.cover(u64::MAX);
    let (mut lane, _reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    let fates = pull::run_entered(
        &mut lane,
        &math,
        &stop,
        || {},
        Some(&mut entering),
        |puller| {
            let mut fates = Vec::new();
            for _ in 0..3 {
                let mut tick = puller.next_tick().unwrap();
                if panics && !halts {
                    // Caught and recorded; the fault ends the host.
                    assert!(tick.run(|_, _| panic!("in process")).is_err());
                    return None;
                }
                tick.run(|_, _| process::abort()).unwrap();
                fates.push(tick.commit().unwrap());
            }
            Some(fates)
        },
    );
    // Withheld unrun: `process` aborts, so a tick it ran would end the
    // child. One the puller was late for reads `Late` on a loaded host.
    if let Some(fates) = fates {
        let unrun = |f: &Fate| matches!(f, Fate::Filled(Reason::Halted | Reason::Late));
        assert!(fates.iter().all(unrun), "{fates:?}");
        // Late alone would leave the halt untested.
        let halted = Fate::Filled(Reason::Halted);
        assert!(fates.contains(&halted), "no tick was halted: {fates:?}");
    }
}

/// Crashes a pulled `process` call in a child, by a fatal signal or by a
/// panic `run` catches, and checks its record and that a restart halts at
/// the recorded tick.
fn pull_crash_case(name: &str, panics: bool) {
    use std::os::unix::process::ExitStatusExt;
    let dir = tempfile::tempdir().unwrap();
    let child = |halt: Option<u64>| {
        let mut c = process::Command::new(env::current_exe().unwrap());
        c.args(["--exact", name, "--include-ignored", "--nocapture"]);
        c.env(PULL_CHILD, dir.path());
        if panics {
            c.env(PULL_PANIC, "1");
        }
        if let Some(at) = halt {
            c.env(PULL_HALT, at.to_string());
        }
        let (out, err) = (process::Stdio::piped(), process::Stdio::piped());
        let child = c.stdout(out).stderr(err).spawn().unwrap();
        let pid = child.id();
        let out = child.wait_with_output().unwrap();
        // An aborted child leaves its domain behind.
        let _ = fs::remove_dir_all(format!("/dev/shm/mfdk-rt-{pid}-pull-crash"));
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (out.status, text(&out.stdout) + &text(&out.stderr))
    };
    let (status, text) = child(None);
    let cause = if panics {
        assert!(status.success(), "{text}");
        Cause::Panic
    } else {
        assert_eq!(status.signal(), Some(libc::SIGABRT), "{text}");
        Cause::Signal(libc::SIGABRT)
    };
    let (_, recorded) = Record::open(&dir.path().join("fault")).unwrap();
    let recorded = recorded.expect("the crash is recorded");
    assert_eq!(recorded.cause, cause);
    let call = recorded.call.as_ref().expect("the record names the call");
    assert_eq!(call.stage, Stage::Process);
    assert_eq!((call.last, &call.applied[..]), (Some(LAST), &[APPLIES][..]));
    let halts = recorded.halts(Some(LAST)).expect("the restart halts there");
    assert_eq!(halts, call.tick);
    let (status, text) = child(Some(halts));
    assert!(status.success(), "the restart runs on: {text}");
    assert!(text.contains("1 passed"), "{name} did not run: {text}");
}

// The pull thread enters each `process` call in the fault record, so a
// fatal signal in one is recorded with its tick and the commands the
// reducer told it of. A restart halts processing from there, as the record
// says (`Recorded::halts`), so the pull thread withholds those ticks
// instead of dying in them again.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_crash_in_a_pulled_process_is_recorded_and_the_restart_halts_it() {
    if let Ok(dir) = env::var(PULL_CHILD) {
        return pull_crash(&dir);
    }
    pull_crash_case(
        "a_crash_in_a_pulled_process_is_recorded_and_the_restart_halts_it",
        false,
    );
}

// A panic `run` catches ends the host as a fault. It is recorded first, so
// a panic that recurs halts the restart there as a fatal signal does.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_caught_panic_in_a_pulled_tick_is_recorded_and_the_restart_halts_it() {
    if let Ok(dir) = env::var(PULL_CHILD) {
        return pull_crash(&dir);
    }
    pull_crash_case(
        "a_caught_panic_in_a_pulled_tick_is_recorded_and_the_restart_halts_it",
        true,
    );
}

// A pull body that panics ends the clock thread, and the panic reaches
// the caller instead of a run that never returns.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_panicking_pull_body_returns() {
    let libmxl: &'static Libmxl = Box::leak(Box::new(libmxl()));
    let dir = domain_dir(libmxl, "body");
    let domain: &'static Domain<'static> =
        Box::leak(Box::new(Domain::open(libmxl, &dir.0).unwrap()));
    let math = Mxl::new(libmxl);
    let schedule = schedule(math);
    let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, math.now());
    let (mut lane, _reports, _opener) = Lane::new(
        domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let stop = AtomicBool::new(false);
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pull::run(
                &mut lane,
                &math,
                &stop,
                || {},
                |_| -> u8 { panic!("a fault in the body") },
            )
        }));
        tx.send(ended.is_err()).unwrap();
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(true));
}

/// A writer of a flow on a libmxl instance of its own, as another process
/// holds one: it creates the flow, or opens it when it exists.
struct Holder<'l> {
    libmxl: &'l Libmxl,
    instance: mxlInstance,
    writer: mxlFlowWriter,
}

impl<'l> Holder<'l> {
    fn new(libmxl: &'l Libmxl, dir: &Path, def: &FlowDef) -> Self {
        let path = CString::new(dir.to_str().unwrap()).unwrap();
        let json = CString::new(def.to_json()).unwrap();
        let mut writer = ptr::null_mut();
        let mut config = mxlFlowConfigInfo::default();
        let mut created = false;
        // SAFETY: the strings are NUL-terminated and outlive the calls, and
        // the out-pointers are valid.
        let instance = unsafe {
            let instance = libmxl.mxlCreateInstance(path.as_ptr(), c"".as_ptr());
            assert!(!instance.is_null());
            let status = libmxl.mxlCreateFlowWriter(
                instance,
                json.as_ptr(),
                ptr::null(),
                &mut writer,
                &mut config,
                &mut created,
            );
            assert_eq!(status, MXL_STATUS_OK);
            instance
        };
        Holder {
            libmxl,
            instance,
            writer,
        }
    }

    /// Commits grain `index` whole.
    fn commit(&self, index: u64) {
        let mut info = mxlGrainInfo::default();
        let mut payload = ptr::null_mut();
        // SAFETY: the writer is live and the out-pointers are valid; the
        // grain it opens is the one committed.
        unsafe {
            let status =
                self.libmxl
                    .mxlFlowWriterOpenGrain(self.writer, index, &mut info, &mut payload);
            assert_eq!(status, MXL_STATUS_OK);
            info.validSlices = info.totalSlices;
            assert_eq!(
                self.libmxl.mxlFlowWriterCommitGrain(self.writer, &info),
                MXL_STATUS_OK
            );
        }
    }
}

impl Holder<'_> {
    /// Commits the `count` samples that end at `end`, exclusive, every byte
    /// of the first channel 0x5a.
    fn commit_samples(&self, end: u64, count: usize) {
        let mut slices = mxl_sys::mxlMutableWrappedMultiBufferSlice::default();
        // SAFETY: the writer is live and the out-pointer is valid; the
        // samples it opens are the ones committed.
        unsafe {
            let status = self
                .libmxl
                .mxlFlowWriterOpenSamples(self.writer, end, count, &mut slices);
            assert_eq!(status, MXL_STATUS_OK);
            for part in slices.base.fragments {
                ptr::write_bytes(part.pointer.cast::<u8>(), 0x5a, part.size);
            }
            assert_eq!(
                self.libmxl.mxlFlowWriterCommitSamples(self.writer),
                MXL_STATUS_OK
            );
        }
    }
}

// A lane taking over a flow another writer committed past the lane's
// first tick starts past that writer's head: a grain flow's after its last
// grain, a sample flow's at the first tick whose block starts at or after
// the end of the last write. A head behind the first tick, a flow's head 0
// at its creation included, leaves the first tick.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_lane_taking_over_a_flow_starts_past_its_head() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "past-heads");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let start = math.now();
    // The first tick a lane taking over the flow of `out` starts at.
    let past = |schedule, out: OutputSpec, first: u64, from: u64| {
        let (_feeder, taker) = params(&schedule, first, first + 1, start);
        let lane = Lane::new(&domain, schedule, 1, first, taker, vec![], vec![out], None);
        lane.unwrap().0.past_heads(from)
    };
    let video = schedule(math);
    let first = video.first_tick(start, 20 * MS).unwrap();
    let grains = Holder::new(&libmxl, &dir.0, &output(Fill::None).def);
    assert_eq!(past(video, output(Fill::None), first, first), first);
    grains.commit(first + 5);
    assert_eq!(past(video, output(Fill::None), first, first), first + 6);
    assert_eq!(past(video, output(Fill::None), first, first + 9), first + 9);
    // The audio output's flow takes the same id.
    drop(grains);
    let rate = Rate::new(48000, 1).unwrap();
    let audio = Schedule::new(math, rate, 16, 1, true, Profile::Singleton, timing()).unwrap();
    let first = audio.first_tick(start, 20 * MS).unwrap();
    let samples = Holder::new(&libmxl, &dir.0, &audio_output().def);
    assert_eq!(past(audio, audio_output(), first, first), first);
    samples.commit_samples(16 * (first + 4) + 1, 16);
    assert_eq!(past(audio, audio_output(), first, first), first + 5);
    samples.commit_samples(16 * (first + 6), 16);
    assert_eq!(past(audio, audio_output(), first, first), first + 6);
}

impl Drop for Holder<'_> {
    fn drop(&mut self) {
        // SAFETY: the writer and the instance are live and released once.
        unsafe {
            self.libmxl.mxlReleaseFlowWriter(self.instance, self.writer);
            self.libmxl.mxlDestroyInstance(self.instance);
        }
    }
}

fn foreign(reports: &mut Reports) -> Vec<(usize, u64)> {
    let mut foreign = vec![];
    while let Some(report) = reports.pop() {
        if let Report::Foreign { output, tick } = report {
            foreign.push((output, tick));
        }
    }
    foreign
}

// A writer of another process holding an output's member flow with the
// same definition, such as a mirror of it left on the node, is taken
// over. Its commits before the lane's first are not another writer's:
// detection arms at the first own commit, and the lane writes every tick.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_held_member_flow_is_taken_over_and_its_earlier_commits_are_not_foreign() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "takeover");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let spec = output(Fill::None);
    let id = spec.def.id.clone();
    let holder = Holder::new(&libmxl, &dir.0, &spec.def);
    holder.commit(first - 2);
    domain.collect_stale().unwrap();
    let (mut lane, mut reports, _opener) =
        Lane::new(&domain, schedule, 1, first, taker, vec![], vec![spec], None).unwrap();
    // The head moves past where it stood when the lane took the flow over.
    holder.commit(first - 1);
    let end = schedule.times(first + 10).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
    assert_eq!(
        hard::run(&mut lane, |_, t, p| copy(t, p), &clock, &stop),
        Stop::Stopped
    );
    drop(holder);
    let (mut committed, mut foreign) = (vec![], vec![]);
    while let Some(report) = reports.pop() {
        match report {
            Report::Tick { tick, fate, .. } => committed.push((tick, fate)),
            Report::Foreign { output, tick } => foreign.push((output, tick)),
            _ => {}
        }
    }
    assert!(committed.len() >= 5, "{committed:?}");
    for (n, &(tick, fate)) in committed.iter().enumerate() {
        assert_eq!((tick, fate), (first + n as u64, Fate::Committed));
    }
    assert_eq!(foreign, []);
    let r = domain.reader(&id, Format::Video, rate()).unwrap();
    assert_eq!(r.head(), Ok(committed.last().unwrap().0));
}

/// The ticks between the last one a writer left and the first of the lane
/// that takes its flow over.
const SKIPPED: u64 = 3;

/// Runs `lane` from `start` to the due time of the tick 4 past `first`,
/// every output byte 0x11 and the outcome of `first` `outcome`.
fn run_from<'l>(
    lane: &mut Lane<'_, 'l, u8, Mxl<'l>>,
    schedule: &Schedule<Mxl<'l>>,
    start: u64,
    first: u64,
    outcome: Outcome,
) {
    let end = schedule.times(first + 4).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
    let step = |k, t: &mut Tick<'_>, _: &u8| {
        let (_, mut outs) = t.split();
        if schedule.block() == 1 {
            outs.get_mut(OUT).fill(0x11);
        } else {
            for part in outs.samples(AUDIO).channel(0) {
                part.fill(0x11);
            }
        }
        if k == first { outcome } else { Outcome::Write }
    };
    assert_eq!(hard::run(lane, step, &clock, &stop), Stop::Stopped);
}

// A lane that takes a flow over starts some ticks past the last one the
// writer before left. The slots between still hold that writer's grains of a
// ring earlier, flagged valid; they read as INVALID.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_grains_a_takeover_skips_read_as_invalid() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "takeover-gap");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let start = math.now();
    let video = schedule(math);
    let first = video.first_tick(start, 20 * MS).unwrap();
    let spec = output(Fill::None);
    let id = spec.def.id.clone();
    let holder = Holder::new(&libmxl, &dir.0, &spec.def);
    let (_feeder, taker) = params(&video, first, u64::MAX, start);
    let (mut lane, _reports, _opener) =
        Lane::new(&domain, video, 1, first, taker, vec![], vec![spec], None).unwrap();
    let reader = domain.reader(&id, Format::Video, rate()).unwrap();
    let grains = reader.depth() + 1;
    for index in first - SKIPPED - grains..first - SKIPPED {
        holder.commit(index);
    }
    run_from(&mut lane, &video, start, first, Outcome::Write);
    for index in first - SKIPPED..first {
        assert_eq!(reader.grain(index).err(), Some(Failure::Invalid));
    }
    assert!(
        reader
            .grain(first)
            .unwrap()
            .payload
            .iter()
            .all(|&b| b == 0x11)
    );
}

// As for grains: the ring still holds samples of a ring earlier between the
// last ones left and the first tick, which libmxl reads as good. They read
// as zeros, whether that tick is committed or withheld.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_samples_a_takeover_skips_read_as_zeros() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "takeover-gap-audio");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let start = math.now();

    let rate = Rate::new(48000, 1).unwrap();
    let audio = Schedule::new(math, rate, 480, 1, true, Profile::Singleton, timing()).unwrap();
    let first = audio.first_tick(start, 20 * MS).unwrap();
    let withheld = (Outcome::Suspect("withheld"), first + 1);
    for (outcome, written) in [(Outcome::Write, first), withheld] {
        let holder = Holder::new(&libmxl, &dir.0, &audio_output().def);
        let (_feeder, taker) = params(&audio, first, u64::MAX, start);
        let out = vec![audio_output()];
        let (mut lane, _reports, _opener) =
            Lane::new(&domain, audio, 1, first, taker, vec![], out, None).unwrap();
        let reader = domain
            .reader(&audio_output().def.id, Format::Audio, rate)
            .unwrap();
        let half = reader.depth();
        let left = (first - SKIPPED) * 480;
        holder.commit_samples(left - half, half as usize);
        holder.commit_samples(left, half as usize);
        run_from(&mut lane, &audio, start, first, outcome);
        let bytes = |from, to| {
            let [a, b] = reader.samples(from..to).unwrap().channel(0);
            [a, b].concat()
        };
        assert!(bytes(left - 480, left).iter().all(|&b| b == 0x5a));
        assert!(bytes(left, written * 480).iter().all(|&b| b == 0));
        assert!(
            bytes(written * 480, (written + 1) * 480)
                .iter()
                .all(|&b| b == 0x11)
        );
    }
}

// Another process's commit after the lane's first commit on an output is a
// second producer of the flow: the output writes no more, and the lane
// stops for the process to exit 73 naming the flow. A commit behind the
// head, such as a grain still in flight from a writer that should be gone,
// is one as well as a commit past it.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_foreign_commit_stops_a_hard_rt_lane_for_exit_73() {
    let libmxl = libmxl();
    for behind in [0, 3] {
        let dir = domain_dir(&libmxl, &format!("foreign-hard-{behind}"));
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let schedule = schedule(math);
        let start = math.now();
        let first = schedule.first_tick(start, 20 * MS).unwrap();
        let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
        let spec = output(Fill::None);
        let def = spec.def.clone();
        let (mut lane, mut reports, _opener) =
            Lane::new(&domain, schedule, 1, first, taker, vec![], vec![spec], None).unwrap();
        let end = schedule.times(first + 20).unwrap().due;
        let stop = AtomicBool::new(false);
        let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
        // At tick first + 5 the lane's head is first + 4, its own commit.
        let stopped = hard::run(
            &mut lane,
            |_, t, p| {
                if t.index() == first + 5 {
                    Holder::new(&libmxl, &dir.0, &def).commit(first + 5 - behind);
                }
                copy(t, p)
            },
            &clock,
            &stop,
        );
        assert_eq!(
            stopped,
            Stop::Foreign {
                output: 0,
                tick: first + 5
            },
            "{behind} behind"
        );
        let e = lane.foreign_writer(0);
        assert_eq!(
            e,
            DomainError::ForeignWriter {
                flow: def.id.clone()
            }
        );
        assert_eq!(e.exit_code(), 73);
        assert_eq!(foreign(&mut reports), [(0, first + 5)]);
    }
}

// The same on the pull host: the step's commit finds the other writer, and
// the next tick is refused. On a clock that stands still while a thread
// runs, the step writes the tick however long the other writer takes to
// open; past the tick's last instant the clock thread would write it, and
// its find can come a commit later.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_foreign_commit_stops_a_pull_lane_for_exit_73() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "foreign-pull");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let spec = output(Fill::None);
    let def = spec.def.clone();
    let (mut lane, mut reports, _opener) =
        Lane::new(&domain, schedule, 1, first, taker, vec![], vec![spec], None).unwrap();
    let stop = AtomicBool::new(false);
    let clock = Lockstep::new(start, 2);
    let stopped = pull::run(
        &mut lane,
        &clock,
        &stop,
        || clock.thread(),
        |puller| {
            let _leave = Leave(&clock);
            for n in 0..6 {
                let mut tick = puller.next_tick().unwrap();
                if n == 5 {
                    Holder::new(&libmxl, &dir.0, &def).commit(tick.index());
                }
                tick.run(copy).unwrap();
                tick.commit();
            }
            puller.next_tick().err()
        },
    );
    assert_eq!(
        stopped,
        Some(Stop::Foreign {
            output: 0,
            tick: first + 5
        })
    );
    assert_eq!(lane.foreign_writer(0).exit_code(), 73);
    assert_eq!(foreign(&mut reports), [(0, first + 5)]);
}

// The pull host's clock thread finds another writer when it withholds a
// tick the step is away for, and hands the find to the step through the
// output: the step reports it at its next commit, with the tick the clock
// thread found it at, and the next tick is refused.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_clock_threads_find_of_a_foreign_commit_stops_a_pull_lane() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "foreign-clock");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, math.now());
    let spec = output(Fill::None);
    let def = spec.def.clone();
    let (mut lane, mut reports, _opener) =
        Lane::new(&domain, schedule, 1, first, taker, vec![], vec![spec], None).unwrap();
    let holder = Holder::new(&libmxl, &dir.0, &def);
    let stop = AtomicBool::new(false);
    let (k, away, stopped) = pull::run(
        &mut lane,
        &math,
        &stop,
        || {},
        |puller| {
            let mut k = 0;
            for _ in 0..3 {
                let mut tick = puller.next_tick().unwrap();
                k = tick.index();
                tick.run(copy).unwrap();
                tick.commit();
            }
            holder.commit(k + 10);
            // Away past the last instant of the first tick still open, k + 1
            // unless this thread was held up: the clock thread withholds
            // it, and the step's claim of a later tick waits for that
            // withhold.
            let open = |n: &u64| schedule.times(*n).unwrap().withhold > math.now();
            let away = (k + 1..).find(open).unwrap();
            math.sleep_until(schedule.times(away).unwrap().withhold + 10 * MS);
            let stopped = (0..5).find_map(|_| match puller.next_tick() {
                Ok(mut tick) => {
                    tick.run(copy).unwrap();
                    tick.commit();
                    None
                }
                Err(stop) => Some(stop),
            });
            (k, away, stopped)
        },
    );
    let Some(Stop::Foreign { output: 0, tick }) = stopped else {
        panic!("{stopped:?}");
    };
    assert!(k < tick && tick <= away, "{k} {tick} {away}");
    assert_eq!(foreign(&mut reports), [(0, tick)]);
}

/// libmxl's clock, keeping the latest instant the pull host's clock thread
/// read from it.
struct Watched<'l> {
    mxl: Mxl<'l>,
    clock_thread: OnceLock<thread::ThreadId>,
    latest: AtomicU64,
    /// The clock thread's reads, counted before `latest` takes each.
    reads: AtomicU64,
}

impl Clock for Watched<'_> {
    fn now(&self) -> u64 {
        let now = self.mxl.now();
        if self.clock_thread.get() == Some(&thread::current().id()) {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.latest.fetch_max(now, Ordering::SeqCst);
        }
        now
    }

    fn sleep(&self, ns: u64) {
        Clock::sleep(&self.mxl, ns)
    }
}

// The clock thread finds a foreign commit and the step's body returns
// before another commit passes the find on: the lane still gives the stop,
// so the process ends with exit 73, not with what the body returned.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_find_the_body_never_saw_is_found_after_it_returns() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "foreign-after");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let clock = Watched {
        mxl: math,
        clock_thread: OnceLock::new(),
        latest: AtomicU64::new(0),
        reads: AtomicU64::new(0),
    };
    let schedule = schedule(math);
    let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, math.now());
    let spec = output(Fill::None);
    let def = spec.def.clone();
    let (mut lane, mut reports, _opener) =
        Lane::new(&domain, schedule, 1, first, taker, vec![], vec![spec], None).unwrap();
    let holder = Holder::new(&libmxl, &dir.0, &def);
    let stop = AtomicBool::new(false);
    let k = pull::run(
        &mut lane,
        &clock,
        &stop,
        || {
            let _ = clock.clock_thread.set(thread::current().id());
        },
        |puller| {
            let mut tick = puller.next_tick().unwrap();
            let k = tick.index();
            tick.run(copy).unwrap();
            tick.commit();
            holder.commit(k + 10);
            // The clock thread withholds tick k + 1 in a pass that starts
            // with a read past its last instant, and the scope joins it
            // only once that pass ended. The first read past it may be the
            // one a sleep starts with, after which the thread stops if the
            // body returned: the read after it starts such a pass.
            let last = schedule.times(k + 1).unwrap().withhold;
            // Ends the test should the clock thread stop reading the clock.
            let stuck = last + 10_000 * MS;
            while clock.latest.load(Ordering::SeqCst) < last {
                assert!(math.now() < stuck, "the clock thread stopped");
                math.sleep_until(math.now() + MS);
            }
            let past = clock.reads.load(Ordering::SeqCst);
            while clock.reads.load(Ordering::SeqCst) == past {
                assert!(math.now() < stuck, "the clock thread stopped");
                math.sleep_until(math.now() + MS);
            }
            k
        },
    );
    assert_eq!(foreign(&mut reports), []);
    let found = Stop::Foreign {
        output: 0,
        tick: k + 1,
    };
    assert_eq!(lane.found(), Some(found));
    assert_eq!(foreign(&mut reports), [(0, k + 1)]);
}

/// Commits every tick, and takes the clock steps its lane's scheduler
/// detects.
struct Stepping(Arc<ClockSteps>);

impl Fence for Stepping {
    fn decide(&mut self, _: &Held, _: u64) -> Option<bool> {
        Some(true)
    }

    fn clock(&self) -> Option<Arc<ClockSteps>> {
        Some(self.0.clone())
    }
}

// A replica's scheduler reads the clock between two reads of the
// monotonic clock at each wake and hands over the steps it detects: the
// hard-rt tick thread, and the pull host's clock thread in a video lane
// and in an audio lane, where the function's thread watches nothing. A
// virtual clock jumps to each instant a thread sleeps until while the
// monotonic clock barely moves, a step at nearly every wake; libmxl's
// clock moves with the monotonic clock and steps nowhere.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_replicas_scheduler_hands_over_the_clock_steps_it_detects() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "steps");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    // A replica's lane of one output on its own member flow, video at 50p
    // or audio at 48 kHz in ticks of 480 samples, under a clock guard of
    // 6 ms, and the steps its scheduler hands over.
    let watched = |slot: u32, audio: bool| {
        let (rate, block) = if audio {
            (Rate::new(48000, 1).unwrap(), 480)
        } else {
            (rate(), 1)
        };
        let schedule =
            Schedule::new(math, rate, block, 1, audio, Profile::Replicated, timing()).unwrap();
        let start = math.now();
        let first = schedule.first_tick(start, 20 * MS).unwrap();
        let (_, taker) = params(&schedule, first, u64::MAX, start);
        let mut out = if audio {
            audio_output()
        } else {
            output(Fill::None)
        };
        out.def.id = member_flow_id(OUTPUT, slot);
        let steps = Arc::new(ClockSteps::new(6 * MS));
        let fence = Box::new(Stepping(steps.clone()));
        let (lane, _, _) = Lane::new(
            &domain,
            schedule,
            1,
            first,
            taker,
            vec![],
            vec![out],
            Some(fence),
        )
        .unwrap();
        (lane, steps, start)
    };
    let write = |t: &mut Tick<'_>, _: &u8| {
        let (_, mut outs) = t.split();
        outs.get_mut(OUT).fill(0x11);
        Outcome::Write
    };
    // A replica's step computes under the denormal mode.
    assert!(mfdk_rt::fpenv::set());

    let (mut lane, steps, start) = watched(0, false);
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| {
        stop.store(now >= start + 100 * MS, Ordering::Release)
    });
    assert_eq!(
        hard::run(&mut lane, |_, t, p| write(t, p), &clock, &stop),
        Stop::Stopped
    );
    assert!(steps.take().is_some(), "the tick thread on a virtual clock");

    let (mut lane, steps, _) = watched(1, false);
    let stop = AtomicBool::new(false);
    let mut ticks = 0;
    let stopped = hard::run(
        &mut lane,
        |_, t, p| {
            ticks += 1;
            stop.store(ticks == 5, Ordering::Release);
            write(t, p)
        },
        &math,
        &stop,
    );
    assert_eq!(stopped, Stop::Stopped);
    assert_eq!(steps.take(), None, "the tick thread on libmxl's clock");

    for (slot, audio) in [(2, false), (3, true)] {
        let (mut lane, steps, start) = watched(slot, audio);
        let stop = AtomicBool::new(false);
        let clock = Lockstep::new(start, 2);
        let ended = pull::run(
            &mut lane,
            &clock,
            &stop,
            || clock.thread(),
            |puller| {
                let _leave = Leave(&clock);
                for _ in 0..5 {
                    let mut tick = puller.next_tick()?;
                    if audio {
                        tick.run(render)?;
                    } else {
                        tick.run(write)?;
                    }
                    tick.commit();
                }
                clock.sleep(100 * MS);
                Ok::<_, Stop>(())
            },
        );
        assert_eq!(ended, Ok(()));
        assert!(steps.take().is_some(), "the clock thread, audio {audio}");
    }
}

/// A fence that commits a tick from its earliest instant until its
/// withhold instant and decides nothing after it, so a tick whose commit
/// wake comes later is withheld.
struct Until;

impl Fence for Until {
    fn decide(&mut self, held: &Held, now: u64) -> Option<bool> {
        (held.times.earliest..held.times.withhold)
            .contains(&now)
            .then_some(true)
    }
}

/// A fence that commits a tick on the pass after the one it was first
/// asked on, as an answer from off the tick thread comes, and decides
/// nothing for tick `silent`, which is withheld at its withhold instant.
struct Later {
    asked: Option<u64>,
    silent: Option<u64>,
}

impl Fence for Later {
    fn decide(&mut self, held: &Held, _: u64) -> Option<bool> {
        if self.silent == Some(held.tick) {
            return None;
        }
        let answer = (self.asked == Some(held.tick)).then_some(true);
        self.asked = Some(held.tick);
        answer
    }
}

/// A step that runs `step` for `compute` ns on `clock` and records each
/// tick's number beside the tick's first index, and each settled tick
/// with the next one's start; after tick `copying` settles, `copy` ns
/// pass on `clock`, as a donor's copy of that tick's state takes.
struct Copying<'c, S, C> {
    step: S,
    clock: &'c C,
    compute: u64,
    copying: u64,
    copy: u64,
    ticks: Vec<(u64, u64)>,
    settled: Vec<(u64, u64)>,
}

impl<P, S: hard::Step<P>, C: Clock> hard::Step<P> for Copying<'_, S, C> {
    fn process(&mut self, tick: u64, t: &mut Tick<'_>, p: &P) -> Outcome {
        self.ticks.push((tick, t.index()));
        let outcome = self.step.process(tick, t, p);
        self.clock.sleep(self.compute);
        outcome
    }

    fn settled(&mut self, tick: u64, next: u64) {
        self.settled.push((tick, next));
        self.step.settled(tick, next);
        if tick == self.copying {
            self.clock.sleep(self.copy);
        }
    }
}

/// The largest copy admission leaves a donor at 50/1 with 2 ms of compute,
/// one grain per tick: tau - C - w, 20 - 2 - 6 = 12 ms.
const ADMITTED_COPY: u64 = 18 * MS - mfdk_time::WINDOW_NS;

// A class-3 donor copies the state after tick k0 once k0 has settled, and
// tick k0 + 1 computes from the end of the copy. On a 20 ms tick with
// 2 ms of compute:
// - k0 settled on the pass its compute ends: an 18 ms copy, all the idle
//   time, leaves every tick committed;
// - k0 settled a pass after its compute: the copy still runs;
// - k0 settled at its withhold instant, D + w or 16 ms past its due, the latest
//   there is: the copy admission allows keeps k0 + 1 within its bound,
//   one ns more withholds it.
// The tick thread passes each tick's number and, once it settles, the
// next tick's start.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_donor_copies_its_state_once_the_tick_settled() {
    use mfdk_describe::declare::Rational;
    use mfdk_describe::descriptor::Admission;
    let admission = Admission {
        compute_us: 2_000,
        block_max: 1,
        depth: 1,
        discrete: true,
        half_tick: true,
    };
    let rate = Rational::new(50, 1);
    assert_eq!(admission.check(rate, 1), Ok(()));
    let bytes = 2 * ADMITTED_COPY;
    assert!(admission.check_copy(rate, 1, bytes).is_ok());
    assert!(admission.check_copy(rate, 1, bytes + 1).is_err());
    let late = Fate::Withheld(Reason::Late);
    let (fenced, committed) = (Fate::Withheld(Reason::Fence), Fate::Committed);
    let later = |silent| Later {
        asked: None,
        silent,
    };
    donor_copy(18 * MS, |_| Box::new(Until), [committed, committed]);
    donor_copy(ADMITTED_COPY, |_| Box::new(later(None)), [committed; 2]);
    let silent = |k0| Box::new(later(Some(k0))) as Box<dyn Fence + Send>;
    donor_copy(ADMITTED_COPY, silent, [fenced, committed]);
    donor_copy(ADMITTED_COPY + 1, silent, [fenced, late]);
}

/// The index of each tick it ran, in a [`copy`].
#[derive(Default)]
struct Indices(Vec<u8>);

impl Process for Indices {
    fn process(&mut self, t: &mut Tick<'_>, p: &u8) -> Outcome {
        self.0.push(t.index() as u8);
        copy(t, p)
    }
}

/// Runs a donor that copies after tick k0 for `copy_ns` under the fence
/// `fence(k0)` gives, and checks that k0 and k0 + 1 become `fates`, and
/// every other tick is committed.
fn donor_copy(copy_ns: u64, fence: impl Fn(u64) -> Box<dyn Fence + Send>, fates_k0: [Fate; 2]) {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, &format!("class3-copy-{copy_ns}"));
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = Schedule::new(math, rate(), 1, 1, false, Profile::Replicated, timing()).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let k0 = first + 4;
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![output(Fill::None)],
        Some(fence(k0)),
    )
    .unwrap();
    let next = schedule.times(k0 + 1).unwrap().start;
    let (mut donor, copier) = donor::donor(64);
    assert!(donor.request(next));
    let (_giver, handoff) = handoff::slot();
    let class3 = Class3 {
        copier,
        taker: handoff,
        reset: handoff::slot().1,
        snapshot: |s: &mut Func<Indices>| Some(&mut s.0.0),
        built: Arc::new(AtomicBool::new(true)),
    };
    let end = schedule.times(first + 12).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
    let mut step = Copying {
        step: Signal::class3(class3),
        clock: &clock,
        compute: 2 * MS,
        copying: k0,
        copy: copy_ns,
        ticks: vec![],
        settled: vec![],
    };
    // A replica's tick thread computes under the denormal mode.
    assert!(mfdk_rt::fpenv::set());
    assert_eq!(
        hard::run_step(&mut lane, &mut step, &clock, &stop),
        Stop::Stopped
    );
    let ticks: Vec<u64> = step.ticks.iter().map(|&(tick, _)| tick).collect();
    assert!(ticks.len() >= 10, "{ticks:?}");
    assert_eq!(ticks, every(first, ticks.len()));
    for &(tick, index) in &step.ticks {
        assert_eq!(tick, index, "a tick of one index is numbered by it");
    }
    for &(tick, start) in &step.settled {
        assert_eq!(
            start,
            schedule.times(tick + 1).unwrap().start,
            "tick {tick}"
        );
    }
    let copied = donor.copied().unwrap().unwrap();
    let mut held: Vec<u8> = vec![];
    mfdk_describe::signal::restore(&mut held, copied.bytes).unwrap();
    let after_k0: Vec<u8> = (first..=k0).map(|k| k as u8).collect();
    assert_eq!((copied.k0, copied.next, held), (k0, next, after_k0));
    let fates = fates(&mut reports);
    assert!(fates.len() >= 8, "{fates:?}");
    for &(tick, fate) in &fates {
        let expected = match tick.checked_sub(k0) {
            Some(i @ (0 | 1)) => fates_k0[i as usize],
            _ => Fate::Committed,
        };
        assert_eq!(fate, expected, "tick {tick}, a copy of {copy_ns} ns");
    }
}

/// A clock that a sleep moves on by the time slept, as it moves
/// `CLOCK_MONOTONIC`, and whose TAI reading steps back by `by` once that
/// time passes `back`. It keeps the longest sleep and whether the step
/// landed inside one, and fails the test at the [`Backward::SLEEPS`]th
/// sleep, so a loop that stops moving the clock ends.
struct Backward {
    /// TAI as it would read without the step.
    unstepped: AtomicU64,
    back: u64,
    by: u64,
    inside: AtomicBool,
    longest: AtomicU64,
    sleeps: AtomicU64,
}

impl Backward {
    const SLEEPS: u64 = 10_000;
}

impl Clock for Backward {
    fn now(&self) -> u64 {
        let t = self.unstepped.load(Ordering::SeqCst);
        if t >= self.back { t - self.by } else { t }
    }

    fn sleep(&self, ns: u64) {
        let n = self.sleeps.fetch_add(1, Ordering::SeqCst) + 1;
        assert!(n < Self::SLEEPS, "{n} sleeps, and the ticks are not done");
        self.longest.fetch_max(ns, Ordering::SeqCst);
        let from = self.unstepped.fetch_add(ns, Ordering::SeqCst);
        if from < self.back && self.back < from + ns {
            self.inside.store(true, Ordering::SeqCst);
        }
    }
}

// After a backward step of the clock no tick is computed twice: the tick
// thread idles, sleeping a period at a time, until the clock passes the
// last computed tick again, and computes on from there. The step lands
// inside a sleep, which a sleep on the monotonic clock does not stretch.
// A singleton's scheduler counts the steps it detects too: the virtual
// clock moves at each sleep and the monotonic one hardly, a step at nearly
// every wake.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn after_a_backward_step_the_tick_thread_idles_a_period_at_a_time() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "backward");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let (mut lane, _reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    let steps = Arc::new(ClockSteps::new(6 * MS));
    lane.watch(steps.clone());
    let clock = Backward {
        unstepped: AtomicU64::new(start),
        // Off the instants the thread wakes at, between two ticks.
        back: schedule.times(first + 5).unwrap().due + 7_777_777,
        by: 1_000 * MS,
        inside: AtomicBool::new(false),
        longest: AtomicU64::new(0),
        sleeps: AtomicU64::new(0),
    };
    let stop = AtomicBool::new(false);
    let mut computed = Vec::with_capacity(64);
    let stopped = hard::run(
        &mut lane,
        |_, t, p| {
            computed.push(t.index());
            stop.store(computed.len() == 10, Ordering::Release);
            copy(t, p)
        },
        &clock,
        &stop,
    );
    assert_eq!(stopped, Stop::Stopped);
    assert!(
        clock.inside.load(Ordering::SeqCst),
        "the step inside a sleep"
    );
    assert_eq!(computed, every(first, 10), "each tick once, in order");
    let longest = clock.longest.load(Ordering::SeqCst);
    assert!(longest <= schedule.tick_ns(), "slept {longest} ns at once");
    assert!(
        steps.count() > 0,
        "a singleton's scheduler counts its steps"
    );
}

// An output's ring depth is known once its lane is built, from the
// config its writer created the flow with, and is what a reader of the
// flow reaches: a grain flow's and a sample flow's alike. The write-ahead
// check reads it once, so an unknown depth would hold a start for good.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_output_ring_depth_is_known_once_its_lane_is_built() {
    let libmxl = libmxl();
    let math = Mxl::new(&libmxl);
    let hz = Rate::new(48000, 1).unwrap();
    let video = (
        rate(),
        1,
        false,
        output(Fill::None),
        Format::Video,
        "depth-video",
    );
    let audio = (hz, 480, true, audio_output(), Format::Audio, "depth-audio");
    for (rate, block, continuous, out, format, name) in [video, audio] {
        let dir = domain_dir(&libmxl, name);
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let probe = Domain::open(&libmxl, &dir.0).unwrap();
        let schedule = Schedule::new(
            math,
            rate,
            block,
            1,
            continuous,
            Profile::Singleton,
            timing(),
        )
        .unwrap();
        let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
        let (_feeder, taker) = params(&schedule, first, u64::MAX, math.now());
        let id = out.def.id.clone();
        let (mut lane, _reports, _end) =
            Lane::new(&domain, schedule, 1, first, taker, vec![], vec![out], None).unwrap();
        let reader = probe.reader(&id, format, rate).unwrap();
        assert_eq!(lane.depths(), vec![reader.depth()], "{name}");
        assert!(lane.depths()[0] > 0, "{name}");
    }
}

// Two inputs reading one flow, video or audio at 50 ticks a second, both
// from the start or one by a switch pending while the flow is created
// again, read the new flow after it. The instance shares one reader per
// flow, so one still held must not be handed out for the new flow.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn inputs_sharing_a_flow_read_it_after_it_was_created_again() {
    for audio in [false, true] {
        for pending in [
            Pending::No,
            Pending::Once,
            Pending::Postponed,
            Pending::AsCreated,
        ] {
            let name = format!("shared-{audio}-{pending:?}");
            let own = match pending {
                Pending::No | Pending::AsCreated => 0xc0,
                _ => 0xa0,
            };
            let read = [[Some(own), Some(0xc0)], [Some(0xc0); 2]];
            assert_eq!(shared_flow(&name, audio, pending), read, "{name}");
        }
    }
}

/// Whether the first input reads the shared flow from the start, or by a
/// switch: one, one scheduled first for earlier and then cancelled under
/// the next, or one right after the flow was created again, which takes
/// the reader of the old one and so lets go of it later than the other
/// input asks for the new one.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Pending {
    No,
    Once,
    Postponed,
    AsCreated,
}

/// What two inputs read at tick 160 and at the end of a shared flow created
/// again at tick 10, for which they ask from the 100 ticks of the stall
/// time on. An input told to let go, or that another holds the old flow
/// still, asks again at the next tick and not a stall time later, so both
/// read by tick 160. With `pending`, the first reads its own flow until
/// tick 230, or 11 for the switch right after.
fn shared_flow(name: &str, audio: bool, pending: Pending) -> [[Option<u8>; 2]; 2] {
    const SHARED: &str = "7c1f6a52-2f0e-4f43-9d0a-1f3f6f5f7b21";
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, name);
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let upstream = Domain::open(&libmxl, &dir.0).unwrap();
    let schedule = schedule(Mxl::new(&libmxl));
    let start = Mxl::new(&libmxl).now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    // Creates flow `id` and returns what fills tick `i` of it with a byte.
    let source = |id: &str| -> Box<dyn FnMut(u64, u8) + '_> {
        if audio {
            let def = FlowDef {
                id: id.into(),
                ..audio_flow(Rate::new(48_000, 1).unwrap())
            };
            let mut w = upstream.sample_writer(&def).unwrap();
            Box::new(move |i, byte| {
                let from = 960 * (first + i);
                let mut g = w.open(from..from + 960).unwrap();
                (0..2).for_each(|c| g.channel(c).into_iter().for_each(|p| p.fill(byte)));
                g.commit().unwrap();
            })
        } else {
            let mut w = upstream.grain_writer(&video(id.into(), 64, 4)).unwrap();
            Box::new(move |i, byte| {
                let mut g = w.open(first + i).unwrap();
                g.payload().fill(byte);
                g.commit().unwrap();
            })
        }
    };
    let mut own = source(INPUT);
    let mut shared = Some(source(SHARED));
    own(0, 0xa0);
    shared.as_mut().unwrap()(0, 0xb0);
    let spec = |name: &str, flow: &str| InputSpec {
        name: name.into(),
        flow: flow.into(),
        ..if audio {
            audio_input()
        } else {
            input(Fill::Empty)
        }
    };
    let switched = pending != Pending::No;
    let inputs = vec![
        spec("in", if switched { INPUT } else { SHARED }),
        spec("in2", SHARED),
    ];
    let (mut feeder, taker) = params(&schedule, first, first, start);
    let (mut lane, _reports, opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        inputs,
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    let to_shared = |at| Route {
        at,
        flow: Some(SHARED.to_owned()),
    };
    if switched {
        let mut route = to_shared(1);
        assert!(feeder.announce(0, route.clone()));
        if pending == Pending::Postponed {
            route = to_shared(2);
        }
        let change = Change {
            from: first
                + if pending == Pending::AsCreated {
                    11
                } else {
                    230
                },
            input: 0,
            state: InputState::Live,
            flow: None,
            route: Some(route),
        };
        assert!(feeder.change(change).is_ok());
    }
    feeder.cover(u64::MAX);
    let end = schedule.times(first + 300).unwrap().due;
    let stop = AtomicBool::new(false);
    let clock = Virtual::new(start, |now| stop.store(now >= end, Ordering::Release));
    let mut last = [None; 2];
    let mut soon = last;
    thread::scope(|s| {
        s.spawn(|| opener::run(opener, &stop));
        hard::run(
            &mut lane,
            |_, t, _| {
                let tick = t.index() - first;
                let (ins, mut outs) = t.split();
                last = ["in", "in2"].map(|name| {
                    if audio {
                        match ins.samples(In::<Audio>::new(name)) {
                            Read::Ready(v) => v.channel(1).iter().find_map(|p| p.last().copied()),
                            _ => None,
                        }
                    } else {
                        match ins.get(In::<Video>::new(name)) {
                            Read::Ready(b) => b.first().copied(),
                            _ => None,
                        }
                    }
                });
                outs.get_mut(OUT).fill(1);
                if tick == 160 {
                    soon = last;
                }
                if tick == 5 && pending == Pending::Postponed {
                    // The route in force takes the first one back.
                    let own = Route {
                        at: 0,
                        flow: Some(INPUT.to_owned()),
                    };
                    assert!(feeder.announce(0, own));
                    assert!(feeder.announce(0, to_shared(2)));
                }
                if tick == 10 {
                    drop(shared.take());
                    shared = Some(source(SHARED));
                }
                own(tick + 1, 0xa0);
                shared.as_mut().unwrap()(tick + 1, if tick < 10 { 0xb0 } else { 0xc0 });
                // The clock is virtual; the opener needs real time.
                let ms = match tick {
                    // Before the opener finds the flow created again.
                    10 if pending == Pending::AsCreated => 0,
                    0 | 5 | 10 => 500,
                    _ => 15,
                };
                thread::sleep(Duration::from_millis(ms));
                Outcome::Write
            },
            &clock,
            &stop,
        );
    });
    [soon, last]
}

// The control side can be away for `REPORTS` ticks and lose no report,
// however many inputs report beside each tick.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_reports_of_each_input_leave_room_for_as_many_ticks() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "report-room");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let inputs = ["in", "in2"].map(|name| InputSpec {
        name: name.into(),
        ..input(Fill::None)
    });
    let (inputs, outputs) = (inputs.into(), vec![output(Fill::None)]);
    let (mut lane, mut reports, _end) =
        Lane::new(&domain, schedule, 1, first, taker, inputs, outputs, None).unwrap();
    let stop = AtomicBool::new(false);
    let ticks = REPORTS as u64 - 24;
    let until = schedule.times(first + ticks).unwrap().due;
    let clock = Virtual::new(start, |now| stop.store(now >= until, Ordering::Release));
    hard::run(&mut lane, |_, t, p| copy(t, p), &clock, &stop);
    let mut settled = 0;
    while let Some(report) = reports.pop() {
        settled += u64::from(matches!(report, Report::Tick { .. }));
    }
    assert!(settled >= ticks - 1, "{settled} of {ticks}");
    assert_eq!(reports.counts().dropped, 0);
}

// A tick reports how late its wake read the clock and how long the step
// took from there: one that takes 23 ms of a 20 ms tick makes the next wake
// 3 ms late.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_tick_reports_its_load_and_how_late_it_woke() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "ran");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let (inputs, outputs) = (vec![input(Fill::None)], vec![output(Fill::None)]);
    let (mut lane, mut reports, _end) =
        Lane::new(&domain, schedule, 1, first, taker, inputs, outputs, None).unwrap();
    let stop = AtomicBool::new(false);
    let until = schedule.times(first + 4).unwrap().due;
    let clock = Virtual::new(start, |now| stop.store(now >= until, Ordering::Release));
    let step = |k, t: &mut Tick<'_>, p: &u8| {
        let load = if k == first + 1 { 23 * MS } else { 4 * MS };
        clock.now.fetch_add(load, Ordering::SeqCst);
        copy(t, p)
    };
    hard::run(&mut lane, step, &clock, &stop);
    let mut ran = vec![];
    while let Some(report) = reports.pop() {
        if let Report::Ran { tick, late, load } = report {
            ran.push((tick - first, late, load));
        }
    }
    // The grid's instants are whole ns, a tick start apart by up to 1.
    let near = |a: u64, b: u64| a.abs_diff(b) <= 1;
    assert!(ran.len() >= 3, "{ran:?}");
    for ((tick, late, load), (t, l, d)) in
        (ran.into_iter()).zip([(0, 0, 4 * MS), (1, 0, 23 * MS), (2, 3 * MS, 4 * MS)])
    {
        assert!(
            tick == t && near(late, l) && load == d,
            "{tick}: {late} {load}"
        );
    }
}

// A tick tells the frame of its output's flow and of the flow the set
// committed for its input, also a refused one, from the tick that takes it:
// `process` cannot work it out from the grain's bytes, whose lines are
// padded. The input's fill is `Ready`, and empty where the input repeats a
// grain and has read none.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_tick_tells_the_frame_of_its_video_ports() {
    let libmxl = libmxl();
    for (fill, len) in [(Fill::Black, 16), (Fill::Repeat, 0)] {
        let dir = domain_dir(&libmxl, &format!("frame-{len}"));
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let schedule = schedule(math);
        let start = math.now();
        let first = schedule.first_tick(start, 20 * MS).unwrap();
        let (mut feeder, taker) = params(&schedule, first, first, start);
        let change = |from, state, flow| Change {
            from,
            input: 0,
            state,
            flow: Some(flow),
            route: None,
        };
        let judged = Flow::Judged {
            digest: 1,
            rate: None,
            frame: Some((1280, 720)),
            fill: vec![0; len],
        };
        let down = InputState::Filled(fill);
        for (k, state, flow) in [
            (1, InputState::Absent, judged.clone()),
            (2, down, judged),
            (3, down, Flow::Unjudged),
        ] {
            assert!(feeder.change(change(first + k, state, flow)).is_ok());
        }
        feeder.cover(u64::MAX);
        let (inputs, outputs) = (vec![input(fill)], vec![output(Fill::None)]);
        let (mut lane, _reports, _end) =
            Lane::new(&domain, schedule, 1, first, taker, inputs, outputs, None).unwrap();
        let stop = AtomicBool::new(false);
        let until = schedule.times(first + 4).unwrap().due;
        let clock = Virtual::new(start, |now| stop.store(now >= until, Ordering::Release));
        let mut frames = Vec::new();
        hard::run(
            &mut lane,
            |_, t, _| {
                let (ins, mut outs) = t.split();
                let size = |f: Frame| (f.width, f.height);
                let read = match ins.get(IN) {
                    Read::Ready(grain) => Some(grain.len()),
                    _ => None,
                };
                frames.push((ins.frame(IN).map(size), read, outs.frame(OUT).map(size)));
                outs.get_mut(OUT).fill(1);
                Outcome::Write
            },
            &clock,
            &stop,
        );
        let out = Some((64, 4));
        let taken = (Some((1280, 720)), Some(len), out);
        assert_eq!(frames.get(1..3), Some(&[taken; 2][..]), "{fill:?}");
        for k in [0, 3] {
            assert_eq!((frames[k].0, frames[k].2), (None, out), "{fill:?} {k}");
        }
    }
}

// The silence of the first committed flow has the samples of its rate at
// the tick it applies, on an engine that has a flow open and on one that
// has none, whose input was polled at the domain's rate.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_silence_takes_its_flows_rate_at_the_tick_it_applies() {
    let libmxl = libmxl();
    for open in [false, true] {
        let dir = domain_dir(&libmxl, &format!("silencerate-{open}"));
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let flow = audio_flow(Rate::new(48_000, 1).unwrap());
        let _writer = open.then(|| domain.sample_writer(&flow).unwrap());
        let math = Mxl::new(&libmxl);
        let schedule = schedule(math);
        let start = math.now();
        let first = schedule.first_tick(start, 20 * MS).unwrap();
        let (mut feeder, taker) = params(&schedule, first, first, start);
        let change = Change {
            from: first + 1,
            input: 0,
            state: InputState::Filled(Fill::Silence),
            flow: Some(Flow::Judged {
                digest: 1,
                rate: Some(flow.rate),
                frame: None,
                fill: vec![0; 961 * 4],
            }),
            route: None,
        };
        assert!(feeder.change(change).is_ok());
        feeder.cover(u64::MAX);
        let (inputs, outputs) = (vec![audio_input()], vec![output(Fill::None)]);
        let (mut lane, mut reports, _end) =
            Lane::new(&domain, schedule, 1, first, taker, inputs, outputs, None).unwrap();
        lane.open_inputs(&domain);
        let stop = AtomicBool::new(false);
        let until = schedule.times(first + 2).unwrap().due;
        let clock = Virtual::new(start, |now| stop.store(now >= until, Ordering::Release));
        let mut samples = Vec::new();
        hard::run(
            &mut lane,
            |_, t, _| {
                let (ins, mut outs) = t.split();
                samples.push(match ins.samples(In::<Audio>::new("in")) {
                    Read::Ready(v) | Read::Filled(v) => {
                        v.channel(0).iter().map(|p| p.len()).sum::<usize>() / 4
                    }
                    Read::Missing => panic!("a silence has a view"),
                });
                outs.get_mut(OUT).fill(1);
                Outcome::Write
            },
            &clock,
            &stop,
        );
        assert_eq!(samples.get(..2), Some(&[0, 960][..]), "open {open}");
        // The report names the input's indices at that rate, not the lane's.
        let read = std::iter::from_fn(|| reports.pop()).find_map(|r| match r {
            Report::Read {
                tick,
                from,
                to,
                rate,
                ..
            } if tick == first + 1 => Some((to - from, rate)),
            _ => None,
        });
        assert_eq!(read, Some((960, flow.rate)), "open {open}");
    }
}

// A tick the clock thread withholds of a lane with a video output fails on
// an audio output whose block is longer than libmxl writes at once. The
// step reports that write, with its status, ahead of the tick.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_clock_threads_failed_write_carries_its_status() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "pull-guard-status");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let rate = Rate::new(48000, 1).unwrap();
    let schedule = Schedule::new(math, rate, 48000, 1, true, Profile::Singleton, timing()).unwrap();
    let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, math.now());
    let mut picture = output(Fill::None);
    picture.name = "picture".into();
    picture.def.id = member_flow_id(INPUT, 0);
    let outputs = vec![audio_output(), picture];
    let (mut lane, mut reports, _opener) =
        Lane::<u8, _>::new(&domain, schedule, 1, first, taker, vec![], outputs, None).unwrap();
    let stop = AtomicBool::new(false);
    let tick = pull::run(
        &mut lane,
        &math,
        &stop,
        || {},
        |puller| {
            let tick = puller.next_tick().unwrap();
            let k = tick.index();
            // Never run: the clock thread withholds it at its last instant.
            math.sleep_until(schedule.times(k).unwrap().withhold + 200 * MS);
            tick.commit();
            k
        },
    );
    let all: Vec<_> = std::iter::from_fn(|| reports.pop()).collect();
    let at = |want: fn(&Report) -> bool| all.iter().position(want);
    let settled = at(|r| matches!(r, Report::Tick { .. })).unwrap();
    assert!(
        all[..settled].contains(&Report::WriteFailed {
            output: 0,
            tick,
            status: MXL_ERR_INVALID_ARG
        }),
        "{all:?}"
    );
}

// The caps an input's NMOS receiver announces are what its reader opens:
// a flow of another media type or channel count is refused by its field.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_reader_refuses_a_flow_outside_the_inputs_caps() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "caps");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let def = video(INPUT.into(), 64, 4);
    let _writer = domain.grain_writer(&def).unwrap();
    let field = |formats: &[&str]| {
        let spec = InputSpec {
            formats: formats.iter().map(|&f| f.to_owned()).collect(),
            ..input(Fill::Black)
        };
        match mfdk_rt::lane::reader(&domain, &spec, def.rate, 1) {
            Ok(_) => None,
            Err(Absent::Mismatch(m)) => Some(m.field),
            Err(e) => panic!("{e:?}"),
        }
    };
    assert_eq!(field(&["video/v210"]), None);
    assert_eq!(field(&["video/v210a"]), Some("media_type"));
}

// The tick thread reads every input the function did not, so its repeat
// fill is the newest grain there was. A replay repeats that grain too,
// where its function skipped it, and not that of a tick the commands halted,
// which neither processes: another fill would leave its state apart from its
// peers' from there on.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_replay_repeats_the_newest_grain_of_a_processed_tick() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "replay-repeat");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let upstream = Domain::open(&libmxl, &dir.0).unwrap();
    let own = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let (_feeder, taker) = params(&schedule, first, u64::MAX, start);
    let mut w = upstream
        .grain_writer(&video(INPUT.into(), 640, 360))
        .unwrap();
    for i in first..first + 3 {
        let mut g = w.open(i).unwrap();
        g.payload().fill(1 + (i - first) as u8);
        g.commit().unwrap();
    }
    let (mut lane, _reports, _end) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![input(Fill::Repeat)],
        vec![output(Fill::None)],
        None,
    )
    .unwrap();
    lane.open_inputs(&domain);
    for (last, repeated) in [("read", 3), ("skipped", 3), ("halted", 2)] {
        let mut replay = lane.replay();
        let mut history = replay.history(&own);
        for i in first..first + 3 {
            history.read(0, i..i + 1).unwrap();
            let last = if i == first + 2 { last } else { "read" };
            if last == "read" {
                assert!(matches!(history.views().0.grain("in"), Read::Ready(_)));
            }
            if last != "halted" {
                assert!(!history.outlived(&math, start));
            }
        }
        assert!(history.read(0, first + 9..first + 10).is_err());
        let Read::Filled(fill) = history.views().0.grain("in") else {
            panic!("{last}: no fill");
        };
        assert_eq!(fill.first(), Some(&repeated), "{last}");
    }
}
