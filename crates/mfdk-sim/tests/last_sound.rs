//! A function that carries state from tick to tick, amid a roll to a key whose
//! engines cannot take that state: the only engine whose memory is sound stops.
//! While a majority runs, the output comes back from the initial memory.

use mfdk_sim::{Back, Case, Class3, Input, MS, Outcome, Rng, Roll, Stop, run};
use mfdk_time::Rate;

/// Audio at ticks of 1 ms, and video at 10 and 20 ms.
const TICKS: [u64; 3] = [1, 10, 20];

/// Two engines and a witness, or three engines, whose last slot rolls from
/// 500 ms on. Its new engine joins at about 0.9 s and has no donor.
fn rolling(seed: u64, engines: usize, tau: u64) -> Case {
    let mut case = Case::new(seed);
    let g = case.timing.g;
    let mut rng = Rng::new(!seed);
    case.offsets = (0..24)
        .map(|_| rng.range(0, g) as i64 - g as i64 / 2)
        .collect();
    case.witness = engines == 2;
    case.rate = Rate::new(1_000 / tau as i64, 1).unwrap();
    case.lead_ticks = case.timing.lead_min().div_ceil(case.tau()) + 1;
    case.every = 1_000_000 * MS;
    case.run_ms = 6_000;
    case.class3 = Some(Class3 {
        core: true,
        prepared: 30 * MS,
        speed: (3, 1),
        history: 1_000 * MS,
        snapshots: None,
    });
    let block = (tau == 1).then_some(48);
    case.input = Some(Input {
        block,
        ..Input::default()
    });
    case.roll = Some(Roll {
        at_ms: 500,
        replace_ms: 200,
        min_ready_ms: 300,
        block,
        versions: false,
        keeps: false,
        then: None,
        away_ms: None,
        lost_ms: None,
    });
    case
}

/// No tick has two contents, none from 200 ms on is dark for more than `dark`
/// ms, and the output runs at the end.
fn assert_back(case: &Case, o: &Outcome, dark: u64, what: &str) {
    assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts.first());
    let tick = |ms: u64| ms * MS / case.tau();
    let (mut now, mut longest) = (0, 0);
    for t in tick(200)..tick(case.run_ms - 100) {
        now = if o.committers.contains_key(&t) {
            0
        } else {
            now + 1
        };
        longest = longest.max(now * case.tau() / MS);
    }
    assert_eq!(now, 0, "{what}: dark at the end");
    assert!(longest <= dark, "{what}: dark for {longest} ms");
}

// The engine of the new key is the only other one and has no memory. The
// engine that stops comes back without one, or not at all.
#[test]
fn the_output_returns_when_the_last_engine_with_a_memory_stops() {
    for tau in TICKS {
        for back in [None, Some(Back::Store(300)), Some(Back::Fresh(1_000))] {
            for at_ms in [920, 1_300] {
                let mut case = rolling(at_ms, 2, tau);
                case.stops = vec![Stop {
                    voter: 0,
                    at_ms,
                    back,
                }];
                let o = run(&case);
                let what = format!("{tau} ms, {back:?} at {at_ms}");
                assert_back(&case, &o, 1_600, &what);
                assert!(!o.resets.is_empty(), "{what}");
            }
        }
    }
}

// Engine 1 misread, found its unit apart and asked to leave for the memory of
// engine 0, which waits while the new engine is not built. Engine 0 stops:
// engine 1 goes on from the initial memory.
#[test]
fn an_engine_that_waits_to_leave_for_a_lost_memory_starts_anew() {
    for tau in TICKS {
        for back in [None, Some(Back::Store(300))] {
            let mut case = rolling(1, 3, tau);
            case.input.as_mut().unwrap().suspect = vec![(1, 1_240 / tau)];
            case.stops = vec![Stop {
                voter: 0,
                at_ms: 1_300,
                back,
            }];
            let o = run(&case);
            let what = format!("{tau} ms, {back:?}");
            assert_back(&case, &o, 200, &what);
            assert_eq!(o.resets.len(), 1, "{what}: {:?}", o.resets);
        }
    }
}

// Engine 1 misread and got its SIGTERM of the roll just before engine 0 stops
// for good. It waits at the gate, and is on air meanwhile.
#[test]
fn an_engine_that_waits_at_the_gate_is_on_air_when_the_other_is_lost() {
    for tau in TICKS {
        let mut case = rolling(3, 2, tau);
        case.input.as_mut().unwrap().suspect = vec![(1, 470 / tau)];
        case.stops = vec![Stop {
            voter: 0,
            at_ms: 530,
            back: None,
        }];
        let o = run(&case);
        assert_back(&case, &o, 200, &format!("{tau} ms"));
        assert_eq!(o.resets.len(), 1, "{tau} ms: {:?}", o.resets);
    }
}

// No update: every engine's process starts again, each on its own store, or the
// others do and the last one with the memory stops before one took it. Also with
// reports whose way there and back is longer than w.
#[test]
fn the_output_returns_when_every_engine_lost_its_memory() {
    for (tau, slow) in TICKS.into_iter().flat_map(|t| [(t, false), (t, true)]) {
        for engines in [2, 3] {
            for last in [None, Some(Back::Store(300))] {
                if (engines, last) == (2, None) && slow {
                    // One engine and the witness, which slow reports silence.
                    continue;
                }
                let mut case = rolling(4, engines, tau);
                case.roll = None;
                if slow {
                    case.delay.1 = 12 * MS;
                }
                let stop = |voter, at_ms, back| Stop { voter, at_ms, back };
                case.stops = (1..engines)
                    .map(|v| stop(v, 1_000, Some(Back::Store(300))))
                    .collect();
                case.stops.push(stop(0, 1_020, last));
                let o = run(&case);
                let what = format!("{tau} ms, {engines} engines, {last:?}, slow {slow}");
                assert_back(&case, &o, 2_500, &what);
                assert!(!o.resets.is_empty(), "{what}");
            }
        }
    }
}

// The engine with the memory stops for good while the other one replays a copy
// of it for more than 1 s: that one goes on with the memory.
#[test]
fn a_copy_of_the_memory_outlives_the_engine_it_came_from() {
    for tau in TICKS {
        let mut case = rolling(5, 2, tau);
        case.roll = None;
        case.class3 = Some(Class3 {
            core: true,
            prepared: 300 * MS,
            speed: (11, 10),
            history: 20_000 * MS,
            snapshots: None,
        });
        let stop = |voter, at_ms, back| Stop { voter, at_ms, back };
        case.stops = vec![stop(1, 1_000, Some(Back::Store(100))), stop(0, 1_400, None)];
        let o = run(&case);
        assert_back(&case, &o, 4_000, &format!("{tau} ms"));
        assert_eq!((o.resets.len(), o.handoffs), (0, 1), "{tau} ms");
    }
}

// The engine with the memory stands still while the other one, which started
// again, looks for a donor. For less than 1 s, it goes on with its memory, and
// no engine starts anew. For longer, the other one does, and the two never commit one tick with
// two contents.
#[test]
fn an_engine_that_stands_still_keeps_the_only_memory() {
    for tau in TICKS {
        for (len, resets) in [(900, 0), (2_500, 1)] {
            let mut case = rolling(2, 2, tau);
            case.roll = None;
            case.stops = vec![Stop {
                voter: 1,
                at_ms: 1_280,
                back: Some(Back::Store(100)),
            }];
            case.stalls = vec![mfdk_sim::Stall {
                voter: 0,
                part: mfdk_sim::Part::Process,
                at_ms: 1_300,
                len: len * MS,
            }];
            let o = run(&case);
            let what = format!("{tau} ms, {len} ms");
            assert_back(&case, &o, 1_600, &what);
            assert_eq!(o.resets.len(), resets, "{what}: {:?}", o.resets);
        }
    }
}
