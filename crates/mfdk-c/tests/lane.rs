//! The C pull loop and audio output of `tests/fixture/fixture.c` on a
//! lane over libmxl, the pull host's: `mfdk_pull_*` hand out, run, commit
//! and withhold its ticks, and `process` renders into the flow.

#[path = "../../mfdk-rt/tests/common/mod.rs"]
mod common;

use std::ffi::CString;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::{env, fs, process};

use common::{Leave, Lockstep};
use mfdk::signal;
use mfdk::{AsValue, Component};
use mfdk_c::bindings::{MFDK_FATE_PENDING, mfdk_fate, mfdk_function, mfdk_pull, mfdk_status};
use mfdk_c::function::{CConfig, CFn, CState};
use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::{Essence, FlowDef, Format};
use mfdk_mxl::member_flow_id;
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
    fn fx_audio_loop(user: *mut std::ffi::c_void, pull: *mut mfdk_pull) -> mfdk_status;
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_c_pull_loop_commits_a_rendered_tick_and_withholds_an_unrun_one() {
    // SAFETY: the fixture's table is a static the C code initialises.
    mfdk_c::hold(unsafe { fx_audio }).expect("fx_audio declares");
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
    let rate = Rate::new(48000, 1).unwrap();
    let timing = Timing {
        margin: 10 * MS,
        hold: 10 * MS,
        window: 8 * MS,
        compute: 2 * MS,
        jitter: 0,
    };
    let schedule = Schedule::new(math, rate, 480, 1, true, Profile::Singleton, timing).unwrap();
    let start = math.now();
    let first = schedule.first_tick(start, 20 * MS).unwrap();
    let config = CConfig::from_value(&serde_json::json!({})).unwrap();
    let params = CFn::derive(&CState::default(), &config);
    let (mut feeder, taker) = feed();
    let slot = Slot {
        from: first,
        params: Some(Box::new(params)),
    };
    let at = schedule.times(first).unwrap().start;
    assert!(feeder.push(slot, at, start).is_ok());
    feeder.cover(u64::MAX);
    let flow = |id: String| FlowDef {
        id,
        label: "test".into(),
        group_hint: "test:audio".into(),
        lateness: Some((48 * MS as i64, 30 * MS as i64)),
        its_shift: Vec::new(),
        rate,
        essence: Essence::Audio { channels: 1 },
    };
    // The input's flow holds 2.0 over the first ticks.
    let upstream = Domain::open(&libmxl, &dir.0).unwrap();
    let mut writer = upstream.sample_writer(&flow(INPUT.into())).unwrap();
    for k in first..first + 4 {
        let mut samples = writer.open(480 * k..480 * (k + 1)).unwrap();
        for part in samples.channel(0) {
            for s in part.chunks_mut(4) {
                s.copy_from_slice(&2.0f32.to_le_bytes());
            }
        }
        samples.commit().unwrap();
    }
    let input = InputSpec {
        name: "in".into(),
        flow: INPUT.into(),
        format: Format::Audio,
        events: false,
        rate,
        offset: 0,
        floor: None,
        fill: mfdk::Fill::Silence,
        constant: vec![],
        channels: 1,
        frame: None,
    };
    let output = OutputSpec {
        name: "out".into(),
        def: flow(member_flow_id(OUTPUT, 0)),
        fill: mfdk::Fill::None,
        constant: vec![],
        events: None,
    };
    let (mut lane, mut reports, _opener) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        vec![input],
        vec![output],
        None,
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    let clock = Lockstep::new(start, 2);
    let mut signal = Signal::<CFn>::default();
    let mut fates = [99 as mfdk_fate; 2];
    let ended = pull::run(
        &mut lane,
        &clock,
        &stop,
        || clock.thread(),
        |puller| {
            let _leave = Leave(&clock);
            // SAFETY: the fixture's loop takes the fates it writes.
            let ended = unsafe {
                mfdk_c::pull_body(
                    puller,
                    &mut signal,
                    Some(fx_audio_loop),
                    fates.as_mut_ptr().cast(),
                )
            };
            clock.sleep(60 * MS);
            ended
        },
    );
    assert_eq!(ended, Ok(()));
    // An audio tick's fate is reported once the clock thread wrote it; a
    // refused commit leaves its slot alone.
    assert_eq!(fates, [MFDK_FATE_PENDING, 99]);
    let mut reported = vec![];
    while let Some(report) = reports.pop() {
        if let Report::Tick { tick, fate, .. } = report {
            reported.push((tick, fate));
        }
    }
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
    mfdk_c::release();
}
