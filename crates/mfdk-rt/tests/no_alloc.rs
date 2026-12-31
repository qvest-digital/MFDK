//! The RT halves of the rings, the params feed with its input changes, the
//! hand-off slot, the donor's copy, the writer token, and the hard-rt
//! host's loop on libmxl make no allocation and no free. Under
//! RealtimeSanitizer (`--cfg mfdk_rtsan`) the same code, and the pull
//! host's clock thread on libmxl, also make no blocking call, and an
//! allocation aborts.

// Tests run off RT; clippy.toml is for the library.
#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::disallowed_types
)]

use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::{env, fs, process};

use mfdk_describe::signal::{Snapshot, restore};
use mfdk_describe::telemetry::TelemetryType;
use mfdk_describe::tick::InputState;
use mfdk_rt::donor::{Copier, donor};
use mfdk_rt::fault::{Record, Stage};
use mfdk_rt::gate::{Counting, rt};
use mfdk_rt::handoff::{Answer, slot};
use mfdk_rt::host::{Class3, Signal};
use mfdk_rt::params::{Change, Flow, Route, Slot, Take, feed};
use mfdk_rt::ring::ring;
use mfdk_rt::token::{Holder, Token};
use mfdk_rt::{hard, pull};

use mfdk_describe::describe::{Audio, Fill, In, Out, Video};
use mfdk_describe::tick::{Counter, LogEvent, Metric, Outcome, Read, Records, Tick};
use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::{Essence, FlowDef, Format, Scan};
use mfdk_mxl::member_flow_id;
use mfdk_rt::clock::{Clock, ClockSteps};
use mfdk_rt::lane::{Fate, Fence, Held, InputSpec, Lane, OutputSpec, Report, Reports, Stop};
use mfdk_rt::schedule::{Profile, Schedule, Timing};
use mfdk_time::{Mxl, Rate};
use mxl_sys::Libmxl;

use common::{Leave, Lockstep};
use func::{Func, Process};

mod common;
#[path = "common/func.rs"]
mod func;

#[global_allocator]
static ALLOC: Counting = Counting;

#[test]
fn a_ring_pushes_and_pops_without_allocating() {
    let (mut tx, mut rx) = ring::<Box<u32>>(4);
    let boxed = Box::new(7);
    let ((), n) = rt(|| {
        assert!(tx.push(boxed).is_ok());
        assert!(rx.pop().is_some_and(|b| {
            let ok = *b == 7;
            // Handed off, not freed here.
            std::mem::forget(b);
            ok
        }));
        assert!(rx.pop().is_none());
    });
    assert_eq!(n, 0);
}

// Taking params that replace earlier ones hands the earlier ones back on
// the return ring, and an input's change is copied out of its ring: the RT
// side frees nothing.
#[test]
fn taking_params_frees_nothing() {
    let (mut feeder, mut taker) = feed::<Vec<u8>>();
    for (from, len) in [(0, 8), (2, 16)] {
        let slot = Slot {
            from,
            params: Some(Box::new(vec![0; len])),
        };
        assert!(feeder.push(slot, 0, 0).is_ok());
    }
    // A refused flow, with the black grain its definition renders: the
    // tick thread takes it without a copy.
    let absent = Change {
        from: 1,
        input: 0,
        state: InputState::Absent,
        flow: Some(Flow::Judged {
            digest: 1,
            rate: None,
            frame: None,
            fill: vec![0; 8],
        }),
        route: None,
    };
    assert!(feeder.change(absent.clone()).is_ok());
    feeder.cover(3);
    let ((lens, changes), n) = rt(|| {
        let lens = [0, 1, 2].map(|k| match taker.take(k) {
            Take::Params(p) => Some(p.len()),
            _ => None,
        });
        (lens, [0, 1, 2].map(|k| taker.change(k)))
    });
    assert_eq!(n, 0);
    assert_eq!(lens, [Some(8), Some(8), Some(16)]);
    assert_eq!(changes, [None, Some(absent), None]);
    feeder.reclaim();
}

// The tick thread asks for each tick's state: it keeps an offer for a
// later tick, takes the one for its own tick and hands back the state it
// replaces, and hands back an offer it passed. It frees nothing.
#[test]
fn handing_the_state_over_frees_nothing_on_the_tick_thread() {
    let (mut giver, mut taker) = slot::<Vec<u8>>();
    let mut live = Box::new(vec![0; 8]);
    giver.offer(2, Box::new(vec![2; 16]));
    let (taken, n) = rt(|| [0, 1, 2].map(|k| taker.take(k, &mut live)));
    assert_eq!(n, 0);
    assert_eq!(taken, [false, false, true]);
    assert_eq!(live.len(), 16);
    assert!(matches!(giver.answer(), Some(Answer::Taken(old)) if old.len() == 8));
    giver.offer(4, Box::new(vec![4; 32]));
    let (taken, n) = rt(|| taker.take(5, &mut live));
    assert_eq!(n, 0);
    assert!(!taken);
    assert!(matches!(giver.answer(), Some(Answer::Missed(o)) if o.at == 4));
}

// A list restored with spare capacity leaves that capacity unwritten, so
// the tick thread a replayed state is handed to would fault as the list
// grows into it. Its prefault writes every page of it beforehand. 64 MiB
// is above any threshold glibc serves from the heap, so each list maps
// fresh pages.
#[test]
fn a_prefaulted_list_grows_without_page_faults() {
    let grow = |prefault: bool| {
        let mut list: Vec<u64> = Vec::with_capacity(64 << 20 >> 3);
        if prefault {
            Snapshot::prefault(&mut list);
        }
        let before = minor_faults();
        for i in 0..list.capacity() as u64 {
            list.push(black_box(i));
        }
        let faults = minor_faults() - before;
        black_box(&list);
        faults
    };
    assert!(grow(false) > 16, "growing into fresh pages took no faults");
    assert_eq!(grow(true), 0);
}

/// The minor page faults the calling thread took so far.
fn minor_faults() -> i64 {
    // SAFETY: a zeroed rusage is valid, and getrusage only writes it.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `usage` is a valid out-pointer for the call.
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut usage) },
        0
    );
    usage.ru_minflt
}

// The tick thread copies a signal state into the donor's buffer of 8 MiB,
// filling it to its last byte; every page the buffer spans was written
// when it was made, which the allocator may place off a page boundary.
// No allocation, no free and no page fault, so the copy costs only its
// bytes. The copy's code runs from pages of this binary that are mapped
// at their first use, by whichever thread runs code near them first; a
// process that locks its memory maps them at the lock. A copy through a
// second donor runs that code first, so only the buffer's pages can
// fault in the copy measured.
#[test]
fn the_donors_copy_allocates_nothing_and_takes_no_page_fault() {
    let copy = |copier: &mut Copier, state: &Vec<u8>| {
        rt(|| (copier.copy(0, 20, state), copier.copy(1, 40, state)))
    };
    let (mut first, mut first_copier) = donor(64);
    assert!(first.request(40));
    assert_eq!(copy(&mut first_copier, &vec![1; 8]), ((false, true), 0));
    // The list's length and capacity take 16 bytes of the core.
    let len = (8 << 20) - 16;
    let mut state: Vec<u8> = Vec::with_capacity(len);
    state.extend((0..len).map(|i| (i % 251) as u8));
    let (mut donor, mut copier) = donor(8 << 20);
    assert!(donor.request(40));
    let before = minor_faults();
    let ((early, copied), n) = copy(&mut copier, &state);
    let faults = minor_faults() - before;
    assert_eq!(n, 0);
    assert_eq!(faults, 0, "the copy faulted pages in");
    assert!(!early && copied);
    let core = donor.copied().unwrap().unwrap();
    assert_eq!(core.bytes.len(), 8 << 20);
    let mut joiner: Vec<u8> = Vec::new();
    restore(&mut joiner, core.bytes).unwrap();
    assert!(joiner == state);
}

// The tick thread enters each call of `process` on its slot of the fault
// record, and leaves it when the call returns.
#[test]
fn entering_a_call_on_the_fault_record_does_not_allocate() {
    let dir = tempfile::tempdir().unwrap();
    let (record, _) = Record::open(&dir.path().join("fault")).unwrap();
    let mut armed = record.arm().unwrap();
    let applied = [[7; 16]; 3];
    let ((), n) = rt(|| drop(armed.enter(Stage::Process, 9, Some([1; 16]), &applied)));
    assert_eq!(n, 0);
}

#[test]
fn a_token_is_claimed_and_released_without_allocating() {
    let token = Token::new(5);
    let (held, n) = rt(|| {
        let held = token.claim(5, Holder::Step);
        token.release(5, Holder::Step);
        held && token.turn() == 6
    });
    assert!(held);
    assert_eq!(n, 0);
}

// The gate itself catches an allocation: counted here, and under
// RealtimeSanitizer an abort of a child process that names it.
#[test]
fn an_allocation_is_caught() {
    if std::env::var_os("MFDK_GATE_CHILD").is_some() {
        rt(|| drop(black_box(vec![1u8; 64])));
        return;
    }
    if cfg!(mfdk_rtsan) {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "an_allocation_is_caught", "--nocapture"])
            .env("MFDK_GATE_CHILD", "1")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{err}");
        assert!(err.contains("RealtimeSanitizer"), "{err}");
    } else {
        let ((), n) = rt(|| drop(black_box(vec![1u8; 64])));
        assert_eq!(n, 2);
    }
}

const MS: u64 = 1_000_000;

/// libmxl from the domain runtime MFDK_DOMAIN_RUNTIME names.
fn libmxl() -> Libmxl {
    let runtime = PathBuf::from(env::var_os("MFDK_DOMAIN_RUNTIME").expect("a runtime prefix"));
    // SAFETY: the path names libmxl, whose initialisers need nothing from
    // the caller.
    unsafe { Libmxl::new(runtime.join("lib/libmxl.so.1")) }.expect("libmxl loads")
}

/// A fresh domain directory on tmpfs, removed when the test ends.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = PathBuf::from(format!("/dev/shm/mfdk-rt-gate-{}-{name}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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

fn committed(reports: &mut Reports) -> usize {
    let mut n = 0;
    while let Some(report) = reports.pop() {
        n += usize::from(matches!(
            report,
            Report::Tick {
                fate: Fate::Committed,
                ..
            }
        ));
    }
    n
}

fn def(id: String, essence: Essence, rate: Rate) -> FlowDef {
    FlowDef {
        id,
        label: "test".into(),
        group_hint: "test:out".into(),
        lateness: Some((48 * MS as i64, 30 * MS as i64)),
        its_shift: Vec::new(),
        ordered_merge: false,
        rate,
        essence,
    }
}

/// A 64 x 4 v210 picture.
fn video() -> Essence {
    Essence::Video {
        media_type: "video/v210".into(),
        width: 64,
        height: 4,
        scan: Scan::Progressive,
        colorspace: "BT709".into(),
        transfer: "SDR".into(),
    }
}

// The hard-rt host's loop on libmxl, on a virtual clock: each tick waits
// for its instant, reads an input whose flow was written ahead, live but
// on the last tick, and one whose flow is absent, so its repeat fill, and
// writes and commits an output grain. It runs a class-3 replica's step,
// which takes the handed-over state at the second tick and copies the
// state after the fourth for a donor. One input is routed to another flow
// and the output is disabled on the way. The loop neither allocates nor,
// under RealtimeSanitizer, blocks but in the libmxl calls allowed by call
// site.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_hard_rt_loop_on_libmxl_neither_allocates_nor_blocks() {
    const LIVE: In<Video> = In::new("live");
    const IN: In<Video> = In::new("in");
    const OUT: Out<Video> = Out::new("out");
    const LIVE_FLOW: &str = "5c3d2e1f-0a9b-4c8d-9e7f-6a5b4c3d2e1f";
    const NEXT_FLOW: &str = "5c3d2e1f-0a9b-4c8d-9e7f-6a5b4c3d2e20";
    let libmxl = libmxl();
    let dir = TempDir::new("hard");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let rate = Rate::new(50, 1).unwrap();
    let schedule = Schedule::new(math, rate, 1, 1, false, Profile::Singleton, timing()).unwrap();
    let now = math.now();
    let first = schedule.first_tick(now, 20 * MS).unwrap();
    let (mut feeder, taker) = feed::<u8>();
    let start = schedule.times(first).unwrap().start;
    let slot = Slot {
        from: first,
        params: Some(Box::new(1)),
    };
    assert!(feeder.push(slot, start, now).is_ok());
    // Nine ticks' grains, as many as libmxl keeps readable at the default
    // history of 200 ms: those ticks' reads find their grain at once, and
    // the tenth tick's finds none yet.
    let _sources = [LIVE_FLOW, NEXT_FLOW].map(|id| {
        let mut source = domain.grain_writer(&def(id.into(), video(), rate)).unwrap();
        for k in first..first + 9 {
            let mut grain = source.open(k).unwrap();
            grain.payload().fill(0x3f);
            grain.commit().unwrap();
        }
        source
    });
    let input = |name: &str, flow: &str| InputSpec {
        name: name.into(),
        flow: flow.into(),
        format: Format::Video,
        events: false,
        rate,
        offset: 0,
        floor: None,
        fill: Fill::Repeat,
        constant: vec![],
        channels: 0,
        formats: vec![],
        frame: None,
    };
    let output = OutputSpec {
        name: "out".into(),
        def: def(
            member_flow_id("6a1f0c2e-9d3b-4e5a-8f7c-1b2d3e4f5a6b", 0),
            video(),
            rate,
        ),
        fill: Fill::Repeat,
        constant: vec![],
        events: None,
    };
    let inputs = vec![
        input("live", LIVE_FLOW),
        input("in", "0b9e8d7c-6f5a-4b3c-9d2e-1f0a9b8c7d6e"),
    ];
    let (mut lane, mut reports, opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        inputs,
        vec![output],
        None,
    )
    .unwrap();
    // The live input is routed to another flow from the sixth tick on, and
    // the output is disabled from the ninth.
    let route = Route {
        at: 1,
        flow: Some(NEXT_FLOW.into()),
    };
    assert!(feeder.announce(0, route.clone()));
    let change = Change {
        from: first + 5,
        input: 0,
        state: InputState::Live,
        flow: None,
        route: Some(route),
    };
    assert!(feeder.change(change).is_ok());
    assert!(feeder.enable(0, first + 8, false));
    feeder.cover(u64::MAX);
    // A singleton's scheduler watches its clock, as the runtime's does.
    lane.watch(Arc::new(ClockSteps::new(6 * MS)));
    // `process` writes a metric and a log record each tick, which reach
    // the records the host hands it.
    #[derive(Default)]
    struct Counted(AtomicU64, AtomicU64);
    struct Shared(Arc<Counted>);
    impl Records for Shared {
        fn add(&self, _: &str, n: u64) {
            self.0.0.fetch_add(n, Ordering::Relaxed);
        }
        fn set(&self, _: &str, _: f64) {}
        fn observe(&self, _: &str, _: u64) {}
        fn log(&self, _: &str, _: u64, fields: &[u64]) {
            self.0.1.fetch_add(fields[0], Ordering::Relaxed);
        }
        fn publish(&self, _: &str, _: u64, _: &TelemetryType, _: &dyn Fn(usize) -> u64) {}
    }
    const FRAMES: Metric<Counter> = Metric::new("frames_total");
    const SEEN: LogEvent = LogEvent::new("seen");
    static STOP: AtomicBool = AtomicBool::new(false);
    static TICKS: AtomicU64 = AtomicU64::new(0);
    static LIVE_READS: AtomicU64 = AtomicU64::new(0);
    /// The ticks run on the state, in its first byte.
    #[derive(Default)]
    struct Counts([u8; 8]);
    impl Process for Counts {
        fn process(&mut self, t: &mut Tick<'_>, _: &u8) -> Outcome {
            self.0[0] += 1;
            t.metric(FRAMES).inc();
            t.log(SEEN, &[2]);
            let (ins, mut outs) = t.split();
            let live = matches!(ins.get(LIVE), Read::Ready(g) if g[0] == 0x3f);
            LIVE_READS.fetch_add(live.into(), Ordering::Relaxed);
            let filled = matches!(ins.get(IN), Read::Filled(_));
            outs.get_mut(OUT).fill(u8::from(filled));
            let ticks = TICKS.fetch_add(1, Ordering::Relaxed) + 1;
            STOP.store(ticks == 10, Ordering::Release);
            Outcome::Write
        }
    }
    let counted = Arc::new(Counted::default());
    lane.records(Box::new(Shared(counted.clone())));
    lane.prefault();
    let clock = Lockstep::new(now, 1);
    // A class-3 joiner: its state is handed over for the second tick, a
    // donor's request takes a copy of the state after the fourth, and a
    // reset plan swaps in its state at the seventh.
    let (mut giver, handoff) = mfdk_rt::handoff::slot();
    giver.offer(first + 1, Box::new(Func(Counts([7; 8]))));
    let (mut plans, reset) = mfdk_rt::handoff::slot();
    plans.offer(first + 6, Box::default());
    let (mut donor, copier) = donor(64);
    assert!(donor.request(schedule.times(first + 4).unwrap().start));
    let mut step = Signal::class3(Class3 {
        copier,
        taker: handoff,
        reset,
        snapshot: |s: &mut Func<Counts>| Some(&mut s.0.0),
        built: Arc::new(AtomicBool::new(false)),
    });
    let (stopped, n) = std::thread::scope(|s| {
        s.spawn(|| mfdk_rt::opener::run(opener, &STOP));
        // The clock is virtual: the opener opens the next flow meanwhile.
        std::thread::sleep(std::time::Duration::from_millis(500));
        rt(|| hard::run_step(&mut lane, &mut step, &clock, &STOP))
    });
    assert_eq!(n, 0);
    assert_eq!(stopped, Stop::Stopped);
    assert_eq!(
        LIVE_READS.load(Ordering::Relaxed),
        8,
        "the first tick ran no process"
    );
    let ticks = TICKS.load(Ordering::Relaxed);
    assert_eq!(
        counted.0.load(Ordering::Relaxed),
        ticks,
        "a write each process"
    );
    assert_eq!(counted.1.load(Ordering::Relaxed), 2 * ticks);
    assert!(committed(&mut reports) >= 8);
    assert!(matches!(giver.answer(), Some(Answer::Taken(old)) if old.0.0 == [0; 8]));
    assert!(matches!(plans.answer(), Some(Answer::Taken(old)) if old.0.0[0] == 12));
    let copied = donor.copied().unwrap().unwrap();
    let mut held = [0u8; 8];
    restore(&mut held, copied.bytes).unwrap();
    assert_eq!((copied.k0, held[0]), (first + 3, 10));
}

// The production clock, libmxl's, read and slept on as a host does on
// its RT path, neither allocates nor, under RealtimeSanitizer, blocks but
// in the sleep its call site allows. The host tests run on a virtual
// clock, so this is the one case of it.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_production_clock_neither_allocates_nor_blocks() {
    let libmxl = libmxl();
    let math = Mxl::new(&libmxl);
    let ((before, after), n) = rt(|| {
        let before = Clock::now(&math);
        Clock::sleep_until(&math, before + MS, MS);
        (before, Clock::now(&math))
    });
    assert_eq!(n, 0);
    assert!(after >= before + MS);
}

// The pull host's clock thread of a video lane on libmxl withholds each
// tick the function's thread is away for, once its last instant passed,
// and writes the repeat fill: the last good grain, read back from the
// output's own flow. It is a nonblocking function for RealtimeSanitizer,
// which aborts on a blocking call in it but in the libmxl calls allowed by
// call site.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_pull_guard_on_libmxl_does_not_block() {
    const OUT: Out<Video> = Out::new("out");
    let libmxl = libmxl();
    let dir = TempDir::new("guard");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let rate = Rate::new(50, 1).unwrap();
    let schedule = Schedule::new(math, rate, 1, 1, false, Profile::Singleton, timing()).unwrap();
    let now = math.now();
    let first = schedule.first_tick(now, 20 * MS).unwrap();
    let (mut feeder, taker) = feed::<u8>();
    let start = schedule.times(first).unwrap().start;
    let slot = Slot {
        from: first,
        params: Some(Box::new(1)),
    };
    assert!(feeder.push(slot, start, now).is_ok());
    feeder.cover(u64::MAX);
    let id = member_flow_id("6a1f0c2e-9d3b-4e5a-8f7c-1b2d3e4f5a6b", 0);
    let output = OutputSpec {
        name: "out".into(),
        def: def(id.clone(), video(), rate),
        fill: Fill::Repeat,
        constant: vec![],
        events: None,
    };
    let (mut lane, _reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![],
        vec![output],
        None,
    )
    .unwrap();
    lane.prefault();
    let stop = AtomicBool::new(false);
    let clock = Lockstep::new(now, 2);
    let ended = pull::run(
        &mut lane,
        &clock,
        &stop,
        || clock.thread(),
        |puller| {
            let _leave = Leave(&clock);
            let mut tick = puller.next_tick()?;
            let k = tick.index();
            tick.run(|t, _| {
                let (_, mut outs) = t.split();
                outs.get_mut(OUT).fill(0x3f);
                Outcome::Write
            })?;
            let fate = tick.commit();
            // Away past the next tick's last instant, 42 ms after this
            // one's due time.
            clock.sleep(60 * MS);
            Ok::<_, Stop>((k, fate))
        },
    );
    let (good, fate) = ended.unwrap();
    assert_eq!(fate, Some(Fate::Committed));
    let reader = domain.reader(&id, Format::Video, rate).unwrap();
    for k in [good, good + 1] {
        let grain = reader.grain(k).unwrap();
        assert!(grain.payload.iter().all(|&x| x == 0x3f), "tick {k}");
    }
}

/// Passes a replica's tick a millisecond past its earliest commit, takes
/// every tick handed over before it is asked to decide it and counts
/// them, takes the clock steps the lane's scheduler detects, and reads its
/// clock fence from steps nobody counts, so every tick commits.
struct After(ClockSteps, Arc<AtomicU64>);

impl Fence for After {
    fn decide(&mut self, held: &Held, now: u64) -> Option<bool> {
        (now >= held.times.earliest + MS).then_some(true)
    }

    fn ask(&mut self, _: &Held) -> bool {
        self.1.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn clock(&self) -> Option<Arc<ClockSteps>> {
        Some(Arc::new(ClockSteps::new(6 * MS)))
    }

    fn clock_fenced(&self, earliest: u64) -> bool {
        self.0.fences(earliest)
    }
}

// The pull host's clock thread on libmxl commits an audio replica's ticks
// the function's thread hands over, once the fence passes each, on a
// virtual clock. It is a nonblocking function for RealtimeSanitizer, the
// fence's decision, its hand-over of the ticks waiting and the watch of
// the clock at each wake among it, which aborts on a blocking call in it
// but in the libmxl calls allowed by call site.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_pull_clock_thread_on_libmxl_does_not_block() {
    const OUT: Out<Audio> = Out::new("out");
    let libmxl = libmxl();
    let dir = TempDir::new("pull");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let rate = Rate::new(48000, 1).unwrap();
    let schedule = Schedule::new(math, rate, 480, 1, true, Profile::Replicated, timing()).unwrap();
    let now = math.now();
    let first = schedule.first_tick(now, 20 * MS).unwrap();
    let (mut feeder, taker) = feed::<u8>();
    let start = schedule.times(first).unwrap().start;
    let slot = Slot {
        from: first,
        params: Some(Box::new(1)),
    };
    assert!(feeder.push(slot, start, now).is_ok());
    feeder.cover(u64::MAX);
    let asked = Arc::new(AtomicU64::new(0));
    let output = OutputSpec {
        name: "out".into(),
        def: def(
            member_flow_id("6a1f0c2e-9d3b-4e5a-8f7c-1b2d3e4f5a6b", 0),
            Essence::Audio { channels: 2 },
            rate,
        ),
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
        vec![output],
        Some(Box::new(After(ClockSteps::new(6 * MS), asked.clone()))),
    )
    .unwrap();
    lane.prefault();
    let stop = AtomicBool::new(false);
    let clock = Lockstep::new(now, 2);
    let ended = pull::run(
        &mut lane,
        &clock,
        &stop,
        || clock.thread(),
        |puller| {
            let _leave = Leave(&clock);
            // A replica's step computes under the denormal mode.
            assert!(mfdk_rt::fpenv::set());
            for _ in 0..10 {
                let mut tick = puller.next_tick()?;
                tick.run(|t, _| {
                    let (_, mut outs) = t.split();
                    let block = outs.samples(OUT);
                    for channel in 0..block.channels() {
                        for part in block.channel(channel) {
                            part.fill(0x3f);
                        }
                    }
                    Outcome::Write
                })?;
                tick.commit();
            }
            // The clock thread commits the last tick handed over.
            clock.sleep(30 * MS);
            Ok::<_, Stop>(())
        },
    );
    assert_eq!(ended, Ok(()));
    assert_eq!(committed(&mut reports), 10);
    assert!(asked.load(Ordering::Relaxed) > 0);
}

// The hard-rt host's loop on libmxl settles an audio replica's ticks of
// 16 samples at 48 kHz, on a virtual clock, through a fence that takes
// every tick handed over: settling hands each one over as it waits. The
// loop neither allocates nor, under RealtimeSanitizer, blocks but in the
// libmxl calls allowed by call site.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn handing_ticks_to_the_fence_on_libmxl_neither_allocates_nor_blocks() {
    const OUT: Out<Audio> = Out::new("out");
    let libmxl = libmxl();
    let dir = TempDir::new("asked");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let rate = Rate::new(48000, 1).unwrap();
    let schedule = Schedule::new(math, rate, 16, 1, true, Profile::Replicated, timing()).unwrap();
    let now = math.now();
    let first = schedule.first_tick(now, 20 * MS).unwrap();
    let (mut feeder, taker) = feed::<u8>();
    let start = schedule.times(first).unwrap().start;
    let slot = Slot {
        from: first,
        params: Some(Box::new(1)),
    };
    assert!(feeder.push(slot, start, now).is_ok());
    feeder.cover(u64::MAX);
    let asked = Arc::new(AtomicU64::new(0));
    let output = OutputSpec {
        name: "out".into(),
        def: def(
            member_flow_id("6a1f0c2e-9d3b-4e5a-8f7c-1b2d3e4f5a6b", 0),
            Essence::Audio { channels: 1 },
            rate,
        ),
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
        vec![output],
        Some(Box::new(After(ClockSteps::new(6 * MS), asked.clone()))),
    )
    .unwrap();
    lane.prefault();
    let stop = AtomicBool::new(false);
    let clock = Lockstep::new(now, 1);
    let mut ticks = 0;
    // A replica's tick thread computes under the denormal mode.
    assert!(mfdk_rt::fpenv::set());
    let (stopped, n) = rt(|| {
        hard::run(
            &mut lane,
            |_, t, _| {
                let (_, mut outs) = t.split();
                for part in outs.samples(OUT).channel(0) {
                    part.fill(0x3f);
                }
                ticks += 1;
                stop.store(ticks == 60, Ordering::Release);
                Outcome::Write
            },
            &clock,
            &stop,
        )
    });
    assert_eq!(n, 0);
    assert_eq!(stopped, Stop::Stopped);
    assert!(committed(&mut reports) >= 40);
    assert!(asked.load(Ordering::Relaxed) >= 40);
}
