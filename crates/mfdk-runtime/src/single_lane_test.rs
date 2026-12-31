//! A singleton's input on a real lane: the observer, the log, the reducer,
//! the opener and the lane on one domain, against the clock.

use super::*;
use crate::common::function::{Config, Counter};
use crate::common::{TIMING, descriptor};
use crate::inputs::{Fills, InputChanges};
use crate::reducer::{self, Reducer};
use crate::test_support::{Dir, libmxl};
use crate::verifier::tests::video;
use mfdk_describe::describe::{Domain as Port, Fill, In, Video};
use mfdk_describe::tick::{Outcome, Read};
use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::{Format, Scan};
use mfdk_replica::observe::Floor;
use mfdk_rt::lane::{InputSpec, Lane, Report, Stop};
use mfdk_rt::schedule::{Profile, Schedule, Timing as Ticks};
use mfdk_rt::{fpenv, hard, opener, params};
use mfdk_time::Mxl;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const MS: u64 = 1_000_000;
/// The lane's stall time in ticks at 50p.
const STALL: u64 = 100;

// The input's flow appears, comes back with taller pictures and goes. Each
// tick reads either the fill or a whole picture of the flow of the time, no
// tick is repeated, and one is left out only in a gap the lane reports. The
// lane looks for a flow that is not there, or whose head stands still, each
// stall time of 2 s, so one that appears shows that much later at most; one
// that goes shows in 700 ms.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_flow_that_appears_changes_its_format_and_goes_is_read_so() {
    let lib = libmxl();
    let (dir, store) = (Dir::new("single", "domain"), Dir::new("single", "store"));
    let domain = Domain::open(&lib, &dir.0).unwrap();
    let upstream = Domain::open(&lib, &dir.0).unwrap();
    let math = Mxl::new(&lib);
    let rate = Rate::new(50, 1).unwrap();
    let flow = |height| video(rate, 0, height, Scan::Progressive);
    let timing = Ticks {
        margin: 40 * MS,
        hold: 0,
        window: 0,
        compute: 2 * MS,
        jitter: 0,
    };
    let schedule = || Schedule::new(math, rate, 1, 1, false, Profile::Singleton, timing).unwrap();
    let specs = vec![InputSpec {
        name: "in".into(),
        flow: flow(4).id,
        format: Format::Video,
        events: false,
        rate,
        offset: 0,
        floor: None,
        fill: Fill::Constant,
        constant: vec![99; 8],
        channels: 0,
        formats: vec![],
        frame: None,
    }];
    let descriptor = descriptor("stateless");
    let start = Start {
        descriptor: &descriptor,
        timing: TIMING,
        tick_rate: rate,
        tau: schedule().tick_ns(),
        config_hash: [1; 32],
        followed: Vec::new(),
        is05: Vec::new(),
        authenticate: Arc::new(|_: &mfdk_api::HeaderMap| None),
        ui: None,
        fixed: Fixed {
            config: Value::Null,
            inputs: vec![("in".into(), Value::Null)],
            outputs: Vec::new(),
        },
    };
    let single = Single::start(start, |name| {
        (name == "MFDK_STORE").then(|| store.0.display().to_string())
    })
    .unwrap_or_else(|e| panic!("{}", e.message));
    let first = schedule().first_tick(math.now(), 200 * MS).unwrap();
    let (feeder, taker) = params::feed();
    let mut reducer = Reducer::<Counter>::new(
        &single.commands.timeline().lock().unwrap(),
        &Config { level: 0 },
        (1 << 20, Port::new("tick"), rate, 1),
        &math,
        (feeder, ring(64).0),
    )
    .unwrap();
    reducer.inputs = InputChanges::new(specs.clone(), (rate, 1));
    let inputs = specs.clone();
    let (mut lane, mut reports, end) =
        Lane::new(&domain, schedule(), 1, first, taker, inputs, vec![], None).unwrap();
    let seen = Mutex::new(Vec::new());
    let stop = AtomicBool::new(false);
    let mut ran: Vec<(u64, usize, u8)> = Vec::new();
    let mut gaps = Vec::new();
    let changes = std::thread::scope(|s| {
        s.spawn(|| opener::run(end, &stop));
        s.spawn(|| {
            let watched = (&specs[..], |_| vec![None]);
            let see = |now: &[Seen]| *seen.lock().unwrap() = now.to_vec();
            crate::arrivals::observe(
                &lib,
                &dir.0,
                watched,
                (rate, 1),
                &stop,
                |_, _, _| {},
                (&Fills::default(), see),
            )
            .unwrap();
        });
        s.spawn(|| {
            let (ticks, margin) = (schedule(), AtomicU64::new(timing.margin));
            let floor: crate::replica::InputFloor = Box::new(|_, _| Floor {
                m: 0,
                tagged: false,
            });
            let ticks = (&ticks, first, &margin);
            let floors = (&floor, timing.margin);
            reducer::run_single(reducer, single, &seen, ticks, floors, || math.now(), &stop)
                .unwrap_or_else(|e| panic!("{}", e.message));
        });
        let source = s.spawn(|| {
            let mut k = first;
            let mut wait = |ticks: u64, mut each: Box<dyn FnMut(u64) + '_>| {
                let from = k;
                while k < from + ticks {
                    let at = math.time_of(rate, k);
                    std::thread::sleep(Duration::from_nanos(at.saturating_sub(math.now())));
                    each(k);
                    k += 1;
                }
                from
            };
            wait(50, Box::new(|_| {}));
            let mut changes = Vec::new();
            for (height, byte) in [(4, 1), (8, 2)] {
                let mut w = upstream.grain_writer(&flow(height)).unwrap();
                let write = move |k| {
                    let mut g = w.open(k).unwrap();
                    g.payload().fill(byte);
                    g.commit().unwrap();
                };
                changes.push(wait(STALL + 50, Box::new(write)));
            }
            changes.push(wait(60, Box::new(|_| {})));
            stop.store(true, Ordering::Release);
            changes
        });
        assert!(fpenv::set());
        let stopped = hard::run(
            &mut lane,
            |_, t, _| {
                while let Some(report) = reports.pop() {
                    if let Report::Gap { from, to } = report {
                        gaps.push((from, to));
                    }
                }
                let k = t.index();
                let (ins, _) = t.split();
                let (Read::Ready(v) | Read::Filled(v)) = ins.get(In::<Video>::new("in")) else {
                    panic!("a constant fill always has a view");
                };
                assert!(v.iter().all(|b| *b == v[0]), "tick {k}: a torn picture");
                ran.push((k, v.len(), v[0]));
                Outcome::Write
            },
            &math,
            &stop,
        );
        assert_eq!(stopped, Stop::Stopped);
        source.join().unwrap()
    });
    let next =
        |w: &[(u64, usize, u8)]| w[1].0 == w[0].0 + 1 || gaps.contains(&(w[0].0 + 1, w[1].0));
    assert!(ran.windows(2).all(next), "a gap the lane did not report");
    let len = |byte| ran.iter().find(|r| r.2 == byte).map(|r| r.1);
    assert_eq!(len(2), len(1).map(|l| 2 * l), "the taller pictures");
    assert!(ran.iter().all(|r| Some(r.1) == len(r.2)), "a mix");
    // The fill until the flow is read, which it can show again between the
    // two formats, and after it.
    let mut shown: Vec<u8> = ran.iter().map(|r| r.2).collect();
    shown.dedup();
    assert!(
        [&[99, 1, 2, 99][..], &[99, 1, 99, 2, 99]].contains(&&shown[..]),
        "{shown:?}"
    );
    let last = ran.iter().rposition(|r| r.2 == 2).unwrap();
    let shows = [
        ran.iter().find(|r| r.2 == 1).unwrap().0,
        ran.iter().find(|r| r.2 == 2).unwrap().0,
        ran[last + 1].0,
    ];
    let most = [
        ("appears", STALL + 35),
        ("changes", STALL + 35),
        ("goes", 35),
    ];
    for ((what, most), (at, shown)) in most.iter().zip(changes.iter().zip(shows)) {
        assert!(shown - at <= *most, "{what}: {} ticks", shown - at);
    }
}
