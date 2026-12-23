//! The fence of a replica's lane runs on its tick thread: it hands each
//! tick to its decider and takes the answer without allocating, and,
//! built with RealtimeSanitizer, without locking or blocking.

mod common;

use std::time::Instant;

use common::{DATA_BYTES, STUCK, Set, all_commit, decide, decide_computed, fences, formed};
use mfdk_rt::gate::{Counting, rt};
use mfdk_rt::lane::Content;
use mfdk_runtime::replica::Replica;
use mfdk_runtime::verifier::{Hashed, Shadow};

#[global_allocator]
static ALLOC: Counting = Counting;

#[test]
fn the_fence_decides_without_allocating() {
    let set = Set::unled();
    let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    let mut fences = fences(&replicas);
    let (mut allocations, mut committed) = (0, 0);
    for tick in 0..200 {
        let (decided, n) = decide(&mut fences, tick, [0, 0, 0]);
        allocations += n;
        committed += u32::from(decided == [true; 3]);
        if committed == 3 {
            break;
        }
    }
    assert_eq!(committed, 3, "the set committed too few ticks");
    assert_eq!(allocations, 0);
    drop(fences);
    for r in replicas {
        r.stop();
    }
}

// A voter in shadow withholds every tick, and its fence hashes each from
// the grain `process` computed, on the tick thread, until its own unit
// resumes it: without allocating.
#[test]
fn the_fence_hashes_a_tick_withheld_in_shadow_without_allocating() {
    let set = Set::unled();
    let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    let mut fences = fences(&replicas);
    let mut tick = all_commit(&mut fences, 0);
    fences[2].2.with(|c, _| c.set_shadow(true));
    let (mut allocations, mut withheld) = (0, 0);
    let deadline = Instant::now() + STUCK;
    while fences[2].2.with(|c, _| c.shadow()) {
        assert!(Instant::now() < deadline, "the shadow voter never resumed");
        let (decided, n) = decide_computed(&mut fences, tick, &[tick as u8; DATA_BYTES], [0; 3]);
        allocations += n;
        withheld += u32::from(!decided[2]);
        tick += 1;
    }
    assert!(withheld > 0, "no tick withheld in shadow");
    assert_eq!(allocations, 0);
    drop(fences);
    for r in replicas {
        r.stop();
    }
}

// The pages of audio ticks withheld in shadow are hashed as the ticks
// come in, without allocating.
#[test]
fn a_shadow_page_is_hashed_without_allocating() {
    let mut shadow = Shadow::new(vec![Some(Hashed::Audio)], 0, common::rate());
    let bytes = vec![0u8; 2 * 480 * 4];
    let mut pages = 0;
    let ((), allocations) = rt(|| {
        for tick in 0..8 {
            let content = Content::Samples {
                bytes: &bytes,
                channels: 2,
            };
            shadow.unit(tick, false, 0, content, |_| pages += 1);
        }
    });
    assert_eq!(pages, 3);
    assert_eq!(allocations, 0);
}

// The reducer pushes new params at every tick, more than the rings hold:
// the tick thread takes each and hands the one it replaced back, never
// allocating or freeing, while the reducer frees what comes back, so
// nothing is leaked.
#[test]
fn the_tick_thread_takes_the_reducers_params_without_allocating() {
    use common::function::{Cmd, Config, Counter, commands, commit, enable, timeline};
    use mfdk_describe::describe::Domain;
    use mfdk_rt::gate::rt;
    use mfdk_rt::params::{PENDING, Take, feed};
    use mfdk_runtime::reducer::Reducer;
    use mfdk_time::{Harness, IndexMath, Rate};

    let rate = Rate::new(50, 1).unwrap();
    let t = |k: u64| Harness.time_of(rate, k);
    let ticks = 2 * PENDING as u64;
    let mut c = timeline();
    commit(&mut c, 1, &enable());
    let (feeder, mut taker) = feed::<u64>();
    let config = Config { level: 0 };
    let at = (1 << 20, Domain::new("tick"), rate, 1);
    let c = std::sync::Mutex::new(c);
    let mut r = Reducer::<Counter>::new(
        &c.lock().unwrap(),
        &config,
        at,
        &Harness,
        (feeder, mfdk_rt::ring::ring(1).0),
    )
    .unwrap();
    let mut allocations = 0;
    for k in 0..ticks {
        let add = commands(0, 1, &[(Cmd::Add { by: 1 }, t(k))]);
        commit(&mut c.lock().unwrap(), 2 + k, &add);
        r.step(&c, k, t(k), |_| false, None).unwrap();
        assert!(r.push(k, t(k), t(k)));
        let (taken, n) = rt(|| match taker.take(k) {
            Take::Params(p) => Some(*p),
            _ => None,
        });
        assert_eq!(taken, Some(k + 1));
        allocations += n;
    }
    assert_eq!(allocations, 0);
    assert_eq!(r.leaked(), 0, "the reducer frees what comes back");
}

// The function's metric writes, telemetry and log records run on its tick
// thread: each is taken without allocating, the values and records onto
// rings the supervisor drains, more than they hold.
#[test]
fn the_functions_records_take_no_allocation() {
    use mfdk_describe::telemetry::Telemetry as _;
    use mfdk_rt::gate::rt;
    use mfdk_runtime::obs::{Booking, Obs};
    use serde_json::json;

    #[derive(Clone, Copy, mfdk::Telemetry)]
    struct Meters {
        peak: [f32; 16],
        rms: [f32; 16],
    }
    let d = json!({
        "function": {"name": "f", "computeVersion": 1},
        "metrics": [
            {"name": "n_total", "kind": "counter"},
            {"name": "level", "kind": "gauge"},
            {"name": "spread", "kind": "histogram"},
        ],
        "logEvents": [{"name": "seen", "fields": ["a"]}],
        "telemetry": {"meters": {
            "type": {"struct": {"peak": "f32[16]", "rms": "f32[16]"}}, "maxHz": 25,
        }},
    });
    let b = Booking {
        descriptor: &d,
        profile: "singleton",
        slot: 0,
        key: String::new(),
        config_hash: None,
        peers: vec![],
        inputs: vec![],
        outputs: vec!["out"],
        input_histogram: false,
        tick_ns: 20_000_000,
    };
    let obs = Obs::new(&b, Default::default());
    let records = obs.records(&d).unwrap();
    let ((), n) = rt(|| {
        for k in 0..2 * mfdk_runtime::obs::RECORDS as u64 {
            records.add("n_total", 1);
            records.set("level", 0.5);
            records.observe("spread", k);
            records.log("seen", k, &[k]);
            let meters = Meters {
                peak: [k as f32; 16],
                rms: [0.5; 16],
            };
            records.publish("meters", k, &Meters::TYPE, &|i| meters.word(i));
        }
    });
    obs.sample(Default::default());
    let last = obs.telemetry()["meters"].borrow().clone().unwrap();
    assert_eq!(last.at, 2 * mfdk_runtime::obs::RECORDS as u64 - 1);
    assert_eq!(n, 0);
    let text = obs.registry.render();
    assert!(text.contains("\nf_n_total 2048\n"), "{text}");
}
