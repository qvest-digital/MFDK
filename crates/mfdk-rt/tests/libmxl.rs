//! The tick loops against libmxl, on a tmpfs domain. Ignored unless
//! MFDK_DOMAIN_RUNTIME names a domain runtime's prefix.

use std::ffi::CString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{env, fs, process, thread};

use mfdk_describe::describe::Fill;
use mfdk_describe::describe::{In, Out, Video};
use mfdk_describe::tick::{Outcome, Read, Tick};
use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::{Essence, FlowDef, Format, Scan};
use mfdk_mxl::member_flow_id;
use mfdk_mxl::read::Failure;
use mfdk_rt::lane::{Fate, InputSpec, Lane, OutputSpec, Reason, Report, Stop};
use mfdk_rt::params::{Slot, feed};
use mfdk_rt::schedule::{Profile, Schedule, Timing};
use mfdk_rt::{hard, opener};
use mfdk_time::{IndexMath, Mxl, Rate};
use mxl_sys::{Libmxl, MXL_STATUS_OK};

const MS: u64 = 1_000_000;
const OUTPUT: &str = "6a1f0c2e-9d3b-4e5a-8f7c-1b2d3e4f5a6b";
const INPUT: &str = "0b9e8d7c-6f5a-4b3c-9d2e-1f0a9b8c7d6e";
const IN: In<Video> = In::new("in");
const OUT: Out<Video> = Out::new("out");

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

fn rate() -> Rate {
    Rate::new(50, 1).unwrap()
}

fn video(id: String) -> FlowDef {
    FlowDef {
        id,
        label: "test".into(),
        group_hint: "test:video".into(),
        lateness: Some((48 * MS, 30 * MS)),
        rate: rate(),
        essence: Essence::Video {
            media_type: "video/v210".into(),
            width: 64,
            height: 4,
            scan: Scan::Progressive,
            colorspace: "BT709".into(),
            transfer: "SDR".into(),
        },
    }
}

fn schedule(math: Mxl<'_>) -> Schedule<Mxl<'_>> {
    let timing = Timing {
        margin: 10 * MS,
        hold: 10 * MS,
        window: 8 * MS,
        compute: 2 * MS,
        jitter: 0,
    };
    Schedule::new(math, rate(), 1, 1, false, Profile::Singleton, timing).unwrap()
}

fn input(fill: Fill) -> InputSpec {
    InputSpec {
        name: "in".into(),
        flow: INPUT.into(),
        format: Format::Video,
        events: false,
        rate: rate(),
        offset: 0,
        fill,
        channels: 0,
    }
}

fn output(fill: Fill) -> OutputSpec {
    OutputSpec {
        name: "out".into(),
        def: video(member_flow_id(OUTPUT, 0)),
        fill,
        events: None,
    }
}

/// Copies the input's first byte, or 0xee for a filled input, into the
/// whole output grain.
fn copy(t: &mut Tick<'_>, _: &u8) -> Outcome {
    let (ins, mut outs) = t.split();
    let byte = match ins.get(IN) {
        Read::Ready(bytes) => bytes[0],
        Read::Filled(bytes) if !bytes.is_empty() => bytes[0] | 0x80,
        _ => 0xee,
    };
    outs.get_mut(OUT).fill(byte);
    Outcome::Write
}

// Every tick runs once its params cover it, in place, and commits before
// its bound; a tick whose params never arrive is written with the
// output's fill instead.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn ticks_commit_in_order_and_unprepared_ticks_are_filled() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "order");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
    let (mut feeder, taker) = feed::<u8>();
    // Params for ten ticks only.
    let start = schedule.times(first).unwrap().start;
    assert!(
        feeder
            .push(
                Slot {
                    from: first,
                    params: Box::new(1)
                },
                start,
                math.now()
            )
            .is_ok()
    );
    feeder.cover(first + 10);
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
    let stop = AtomicBool::new(false);
    let end = thread::scope(|s| {
        let run = s.spawn(|| hard::run(&mut lane, copy, &math, &stop));
        thread::sleep(std::time::Duration::from_millis(500));
        stop.store(true, Ordering::Release);
        run.join().unwrap()
    });
    assert_eq!(end, Stop::Stopped);
    let mut fates = vec![];
    while let Some(report) = reports.pop() {
        if let Report::Tick { tick, fate } = report {
            fates.push((tick, fate));
        }
    }
    assert!(fates.len() > 15, "{fates:?}");
    for (n, &(tick, fate)) in fates.iter().enumerate() {
        assert_eq!(tick, first + n as u64);
        let want = if n < 10 {
            Fate::Committed
        } else {
            Fate::Filled(Reason::Preparation)
        };
        assert_eq!(fate, want, "tick {tick}");
    }
    let r = domain
        .reader(&member_flow_id(OUTPUT, 0), Format::Video, rate())
        .unwrap();
    let last = fates.last().unwrap().0;
    assert_eq!(r.head(), Ok(last));
    assert_eq!(r.grain(last).unwrap_err(), Failure::Invalid);
    assert!(
        r.grain(first + 9).is_err_and(|f| f == Failure::TooLate) || {
            r.grain(first + 9)
                .unwrap()
                .payload
                .iter()
                .all(|&b| b == 0xee)
        }
    );
}

// An input that stops is read as its last good grain, and an input whose
// flow is created again is reopened by the opener and read again.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_stopped_input_repeats_and_a_recreated_one_is_reopened() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "repeat");
    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let schedule = schedule(math);
    let first = schedule.first_tick(math.now(), 20 * MS).unwrap();
    let (mut feeder, taker) = feed::<u8>();
    let start = schedule.times(first).unwrap().start;
    assert!(
        feeder
            .push(
                Slot {
                    from: first,
                    params: Box::new(1)
                },
                start,
                math.now()
            )
            .is_ok()
    );
    feeder.cover(u64::MAX);
    let def = video(INPUT.into());
    let stop = AtomicBool::new(false);
    let writing = AtomicBool::new(true);
    // The input's writer, a grain per tick at its index's start, the
    // index's low byte as content.
    let write = |from: u64, upto: u64| {
        let mut w = domain.grain_writer(&def).unwrap();
        for i in from..upto {
            math.sleep_until(math.time_of(rate(), i));
            let mut g = w.open(i).unwrap();
            g.payload().fill(i as u8 & 0x7f);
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
    // What each tick wrote, allocated up front.
    let mut seen = Vec::with_capacity(400);
    let (fates, reopened) = thread::scope(|s| {
        s.spawn(|| opener::run(opener, &stop));
        let feed = s.spawn(|| {
            write(first.saturating_sub(5), first + 10);
            // Gone for ten ticks, then created again: past the stall time
            // of 2 s, the opener reopens it.
            let _ = fs::remove_dir_all(domain.flow_path(INPUT));
            math.sleep_until(math.time_of(rate(), first + 20));
            write(first + 20, first + 200);
            writing.store(false, Ordering::Release);
        });
        let run = s.spawn(|| {
            hard::run(
                &mut lane,
                |t, p| {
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
        let (mut fates, mut reopened) = (vec![], false);
        while let Some(report) = reports.pop() {
            match report {
                Report::Tick { tick, fate } => fates.push((tick, fate)),
                Report::Reopen { .. } => reopened = true,
                _ => {}
            }
        }
        (fates, reopened)
    });
    assert!(!writing.load(Ordering::Acquire));
    assert!(reopened);
    // A test thread is not SCHED_FIFO, so a tick may commit late.
    assert!(
        fates
            .iter()
            .all(|&(_, fate)| matches!(fate, Fate::Committed | Fate::Late)),
        "{fates:?}"
    );
    // Ticks past the input's last grain repeat it, flagged by the step,
    // and the last ticks read the recreated input.
    let held = (first + 9) as u8 & 0x7f | 0x80;
    assert!(
        seen.iter()
            .any(|&(tick, byte)| tick > first + 10 && byte == held)
    );
    let &(last, byte) = seen.last().unwrap();
    assert_eq!(byte, last as u8 & 0x7f, "tick {last}");
}
