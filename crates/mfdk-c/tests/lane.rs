//! The C pull loops and outputs of `tests/fixture/fixture.c` on a lane over
//! libmxl, the pull host's: `mfdk_pull_*` hand out, run, commit and
//! withhold its ticks, `process` renders into the flow, and a withheld tick
//! carries the C function's constant fill.

#[path = "../../mfdk-rt/tests/common/mod.rs"]
mod common;

use std::ffi::{CString, c_void};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::{env, fs, process, ptr};

use common::{Leave, Lockstep};
use mfdk::signal;
use mfdk::{AsValue, Component, Fill, Port};
use mfdk_c::bindings::{
    MFDK_FATE_PENDING, mfdk_fate, mfdk_function, mfdk_pull, mfdk_pull_body, mfdk_status,
};
use mfdk_c::function::{CConfig, CFn, CState};
use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::{Essence, FlowDef, Format};
use mfdk_mxl::member_flow_id;
use mfdk_mxl::read::Failure;
use mfdk_rt::clock::Clock;
use mfdk_rt::host::Signal;
use mfdk_rt::lane::{Fate, InputSpec, Lane, OutputSpec, Reason, Report};
use mfdk_rt::params::{Slot, feed};
use mfdk_rt::pull;
use mfdk_rt::schedule::{Profile, Schedule, Timing};
use mfdk_time::{Mxl, Rate};
use mxl_sys::{Libmxl, MXL_STATUS_OK};

const MS: u64 = 1_000_000;
const OUTPUT: &str = "3c7a5e1d-2b4f-4a6c-8e9d-0f1a2b3c4d5e";
const INPUT: &str = "8d2e4f6a-1c3b-4d5e-9f0a-7b6c5d4e3f2a";

#[link(name = "mfdk_c_fixture", kind = "static")]
unsafe extern "C" {
    static fx_audio: mfdk_function;
    static fx_constant: mfdk_function;
    fn fx_audio_loop(user: *mut c_void, pull: *mut mfdk_pull) -> mfdk_status;
    fn fx_constant_loop(user: *mut c_void, pull: *mut mfdk_pull) -> mfdk_status;
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// One function is declared per process at a time.
static ONE: Mutex<()> = Mutex::new(());

/// Releases the declared function, of a failed test too.
struct Held;

impl Drop for Held {
    fn drop(&mut self) {
        mfdk_c::release();
    }
}

fn flow(id: String, rate: Rate, essence: Essence) -> FlowDef {
    FlowDef {
        id,
        label: "test".into(),
        group_hint: "test:media".into(),
        lateness: Some((48 * MS as i64, 30 * MS as i64)),
        its_shift: Vec::new(),
        ordered_merge: false,
        rate,
        essence,
    }
}

/// What a test puts on the lane: ticks of `block` indices at `rate`, the
/// output `out` and the C loop that drives it.
struct Case {
    rate: Rate,
    block: u64,
    essence: Essence,
    fill: Fill,
    constant: Vec<u8>,
    config: CConfig,
    body: mfdk_pull_body,
    user: *mut c_void,
}

/// Runs the declared function's `case` on a singleton's lane from the tick
/// `prepare` is given with the domain, whose inputs it returns. `check`
/// gets the domain, that tick, each tick's fate and the signal state.
fn on_lane(
    case: Case,
    prepare: impl FnOnce(&Domain<'_>, u64) -> Vec<InputSpec>,
    check: impl FnOnce(&Domain<'_>, u64, &[(u64, Fate)], &mut Signal<CFn>),
) {
    let runtime = PathBuf::from(env::var_os("MFDK_DOMAIN_RUNTIME").expect("a runtime prefix"));
    // SAFETY: the path names libmxl, whose initialisers need nothing from
    // the caller.
    let libmxl = unsafe { Libmxl::new(runtime.join("lib/libmxl.so.1")) }.expect("libmxl loads");
    let dir = TempDir(PathBuf::from(format!(
        "/dev/shm/mfdk-c-{}-pull",
        process::id()
    )));
    let _ = fs::remove_dir_all(&dir.0);
    fs::create_dir_all(&dir.0).unwrap();
    let path = CString::new(dir.0.to_str().unwrap()).unwrap();
    let mut tmpfs = false;
    // SAFETY: a NUL-terminated path and a bool libmxl writes.
    let status = unsafe { libmxl.mxlIsTmpFs(path.as_ptr(), &mut tmpfs) };
    assert!(status == MXL_STATUS_OK && tmpfs);

    let domain = Domain::open(&libmxl, &dir.0).unwrap();
    let math = Mxl::new(&libmxl);
    let timing = Timing {
        margin: 10 * MS,
        hold: 10 * MS,
        window: mfdk_time::WINDOW_NS,
        compute: 2 * MS,
        jitter: 0,
    };
    let schedule = Schedule::new(
        math,
        case.rate,
        case.block,
        1,
        true,
        Profile::Singleton,
        timing,
    )
    .unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let params = CFn::derive(&CState::default(), &case.config);
    let (mut feeder, taker) = feed();
    let slot = Slot {
        from: first,
        params: Some(Box::new(params)),
    };
    let at = schedule.times(first).unwrap().start;
    assert!(feeder.push(slot, at, start).is_ok());
    feeder.cover(u64::MAX);
    let inputs = prepare(&domain, first);
    let output = OutputSpec {
        name: "out".into(),
        def: flow(member_flow_id(OUTPUT, 0), case.rate, case.essence),
        fill: case.fill,
        constant: case.constant,
        events: None,
    };
    let (mut lane, mut reports, _opener) = Lane::new(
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
    let stop = AtomicBool::new(false);
    let clock = Lockstep::new(start, 2);
    let mut signal = Signal::<CFn>::default();
    let ended = pull::run(
        &mut lane,
        &clock,
        &stop,
        || clock.thread(),
        |puller| {
            let _leave = Leave(&clock);
            // SAFETY: the fixture's loop takes the user pointer of its case.
            let ended = unsafe { mfdk_c::pull_body(puller, &mut signal, case.body, case.user) };
            clock.sleep(60 * MS);
            ended
        },
    );
    assert_eq!(ended, Ok(()));
    let mut fates = vec![];
    while let Some(report) = reports.pop() {
        if let Report::Tick { tick, fate, .. } = report {
            fates.push((tick, fate));
        }
    }
    check(&domain, first, &fates, &mut signal);
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_c_pull_loop_commits_a_rendered_tick_and_withholds_an_unrun_one() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let _held = Held;
    // SAFETY: the fixture's table is a static the C code initialises.
    mfdk_c::hold(unsafe { fx_audio }).expect("fx_audio declares");
    let rate = Rate::new(48000, 1).unwrap();
    let mut fates = [99 as mfdk_fate; 2];
    let case = Case {
        rate,
        block: 480,
        essence: Essence::Audio { channels: 1 },
        fill: Fill::None,
        constant: vec![],
        config: CConfig::from_value(&serde_json::json!({})).unwrap(),
        body: Some(fx_audio_loop),
        user: fates.as_mut_ptr().cast(),
    };
    // The input's flow holds 2.0 over the first ticks.
    let prepare = |domain: &Domain<'_>, first| {
        let def = flow(INPUT.into(), rate, Essence::Audio { channels: 1 });
        let mut writer = domain.sample_writer(&def).unwrap();
        for k in first..first + 4 {
            let mut samples = writer.open(480 * k..480 * (k + 1)).unwrap();
            for part in samples.channel(0) {
                for s in part.chunks_mut(4) {
                    s.copy_from_slice(&2.0f32.to_le_bytes());
                }
            }
            samples.commit().unwrap();
        }
        // The flow stays while its writer does.
        std::mem::forget(writer);
        vec![InputSpec {
            name: "in".into(),
            flow: INPUT.into(),
            format: Format::Audio,
            events: false,
            rate,
            offset: 0,
            floor: None,
            fill: Fill::Silence,
            constant: vec![],
            channels: 1,
            formats: vec![],
            frame: None,
        }]
    };
    on_lane(case, prepare, |domain, first, reported, signal| {
        assert_eq!(
            reported,
            [
                (first, Fate::Committed),
                (first + 1, Fate::Filled(Reason::Late))
            ]
        );
        // process ran once: the signal state holds 1.0, and every sample of
        // the tick it rendered is that plus the input's 2.0; the withheld
        // tick is silence.
        let mut bytes = [0u8; 4];
        signal::copy(signal.snapshot().unwrap(), &mut bytes).unwrap();
        assert_eq!(f32::from_le_bytes(bytes), 1.0);
        let reader = domain
            .reader(&member_flow_id(OUTPUT, 0), Format::Audio, rate)
            .unwrap();
        for (tick, value) in [(first, 3.0f32), (first + 1, 0.0)] {
            let view = reader.samples(tick * 480..(tick + 1) * 480).unwrap();
            let [a, b] = view.channel(0);
            let samples: Vec<u8> = a.iter().chain(b).copied().collect();
            assert_eq!(samples.len(), 480 * 4, "tick {tick}");
            assert!(
                samples.chunks(4).all(|s| s == value.to_le_bytes()),
                "tick {tick}"
            );
        }
    });
    // An audio tick's fate is reported once the clock thread wrote it; a
    // refused commit leaves its slot alone.
    assert_eq!(fates, [MFDK_FATE_PENDING, 99]);
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_withheld_tick_carries_the_constant_fill_of_a_c_function() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let _held = Held;
    let skip = AtomicU64::new(0);
    // SAFETY: the fixture's table is a static the C code initialises.
    let mut table = unsafe { fx_constant };
    table.user = skip.as_ptr().cast();
    mfdk_c::hold(table).expect("fx_constant declares");
    let config = CConfig::from_value(&serde_json::json!({"level": 9})).unwrap();
    let rate = Rate::new(50, 1).unwrap();
    let case = Case {
        rate,
        block: 1,
        essence: Essence::Data { max_bytes: 4096 },
        fill: Fill::Constant,
        constant: CFn::constant(Port::Output("out"), &config),
        config,
        body: Some(fx_constant_loop),
        user: ptr::null_mut(),
    };
    // process runs on the first two ticks and leaves the second's output
    // alone, which is INVALID by its rule; the third is withheld, so it is
    // filled.
    let prepare = |_: &Domain<'_>, first| {
        skip.store(first + 1, Ordering::Relaxed);
        vec![]
    };
    on_lane(case, prepare, |domain, first, _, _| {
        let reader = domain
            .reader(&member_flow_id(OUTPUT, 0), Format::Data, rate)
            .unwrap();
        let grain = |tick| reader.grain(first + tick).map(|g| g.payload);
        assert!(grain(0) == Ok(&[0x55; 4096][..]), "the tick written");
        assert_eq!(grain(1), Err(Failure::Invalid), "the tick left alone");
        assert!(grain(2) == Ok(&[9; 4096][..]), "the tick withheld");
    });
}
