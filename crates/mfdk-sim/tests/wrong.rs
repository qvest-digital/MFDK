//! An engine of a stateless function that computes other content with no sign
//! of it, beside too few others for a majority: once a comparison found it,
//! no tick has two contents.

use mfdk_sim::{Back, Case, Class3, Elect, Input, MS, Outcome, Part, Rng, Stall, Stop, run};
use mfdk_time::Rate;

/// The outputs of the cases: their block, and the tick of a time in ms.
const OUTPUTS: [(Option<u64>, u64); 2] = [(None, 20), (Some(48), 1)];
/// From when on engines compute other content, in ms after the start.
const WRONG: u64 = 1_500;
/// By when the first unit that differs is compared.
const COMPARED: u64 = 1_640;
const END: u64 = 5_900;

/// `voters` engines at 50 fps, or at 1 ms audio, without commands. Those of
/// `gone` stop at 500 ms; those of `wrong` compute the same other content.
fn case(seed: u64, block: Option<u64>, voters: usize, gone: &[usize], wrong: &[usize]) -> Case {
    let mut case = Case::new(seed);
    let g = case.timing.g;
    let mut rng = Rng::new(!seed);
    case.voters = voters;
    case.offsets = (0..voters)
        .map(|_| rng.range(0, g) as i64 - g as i64 / 2)
        .collect();
    if block.is_some() {
        case.rate = Rate::new(1000, 1).unwrap();
    }
    case.lead_ticks = case.timing.lead_min().div_ceil(case.tau()) + 1;
    case.every = 1_000_000 * MS;
    case.run_ms = END + 100;
    let from = WRONG * MS / case.tau();
    case.input = Some(Input {
        block,
        wrong: wrong.iter().map(|&v| (v, from..u64::MAX, 1)).collect(),
        crashes: gone.iter().map(|&v| (v, 500)).collect(),
        ..Input::default()
    });
    case
}

/// Asserts that the content split, and only before `until` ms.
fn split_until(o: &Outcome, tau: u64, until: u64, what: &str) {
    let ticks = o.conflicts.iter().map(|c| c.0 * tau);
    let last = ticks.max().expect(what);
    assert!(last < until, "{what}: two contents until {last} ms");
}

/// Asserts that from `from` ms on exactly `on` commit every tick.
fn on_air(o: &Outcome, tau: u64, from: u64, on: &[usize], what: &str) {
    for tick in from / tau..END / tau {
        let mut by = o.committers.get(&tick).cloned().unwrap_or_default();
        by.sort_unstable();
        assert_eq!(by, on, "{what}, tick {tick}");
    }
}

// The rank order decides between two, and the majority of those compared
// among more, the first of the order or not, whoever leads. The others go on
// with every tick.
#[test]
fn the_loser_of_a_comparison_without_a_majority_stays_out() {
    // Voters, those gone, those wrong, those that go on.
    type Row = (usize, &'static [usize], &'static [usize], &'static [usize]);
    let cases: [Row; 10] = [
        (3, &[2], &[0], &[0]),
        (3, &[2], &[1], &[0]),
        (3, &[1], &[0], &[0]),
        (3, &[1], &[2], &[0]),
        (5, &[4], &[1, 2], &[0, 3]),
        (5, &[4], &[0, 1], &[0, 1]),
        (5, &[3, 4], &[1], &[0, 2]),
        (5, &[3, 4], &[0], &[1, 2]),
        (5, &[3, 4], &[1, 2], &[1, 2]),
        // A new leader and a naming come before the comparison.
        (3, &[0], &[1], &[1]),
    ];
    for (voters, gone, wrong, on) in cases {
        for (block, tau) in OUTPUTS {
            for seed in 0..4 {
                for elected in [false, true] {
                    let mut case = case(seed, block, voters, gone, wrong);
                    if elected {
                        if (voters, gone) != (3, &[2]) {
                            continue;
                        }
                        case.elect = Some(Elect {
                            at_ms: 1_000,
                            voters: vec![1, 0],
                        });
                    }
                    let o = run(&case);
                    let what = format!("{gone:?} gone, {wrong:?} wrong, {block:?}, seed {seed}");
                    let until = if gone == [0] { 2_400 } else { COMPARED };
                    split_until(&o, tau, until, &what);
                    on_air(&o, tau, until, on, &what);
                    assert_eq!(o.leader == 1, elected || gone == [0], "{what}");
                    assert!(o.gap_ms < 50, "{what}: silent for {} ms", o.gap_ms);
                }
            }
        }
    }
}

// Engine 2 comes back and computes what the loser does. It is withdrawn, so no
// verdict names it: its own comparison with the engine on air keeps it out.
#[test]
fn an_engine_that_returns_with_the_losers_content_stays_out() {
    for (block, tau) in OUTPUTS {
        for seed in 0..4 {
            let mut case = case(seed, block, 3, &[], &[1, 2]);
            case.stalls = vec![Stall {
                voter: 2,
                part: Part::Process,
                at_ms: 500,
                len: 2_500 * MS,
            }];
            let o = run(&case);
            let what = format!("{block:?}, seed {seed}");
            split_until(&o, tau, 3_000 + COMPARED - WRONG, &what);
            on_air(&o, tau, 3_000 + COMPARED - WRONG, &[0], &what);
        }
    }
}

// An equal unit counts once no report carries one that differed.
#[test]
fn a_loser_that_agrees_again_commits_again() {
    for (block, tau) in OUTPUTS {
        for seed in 0..4 {
            let mut case = case(seed, block, 3, &[2], &[1]);
            case.input.as_mut().unwrap().wrong[0].1.end = 3_000 / tau;
            let o = run(&case);
            let what = format!("{block:?}, seed {seed}");
            split_until(&o, tau, COMPARED, &what);
            on_air(&o, tau, 3_500, &[0, 1], &what);
        }
    }
}

// The engine that won restarts, or its clock is unverified for 500 ms. The
// loser writes the ticks it does not, as soon as it did before the
// comparison counted, and none beside it.
#[test]
fn a_loser_writes_what_the_winner_does_not() {
    for (block, tau) in OUTPUTS {
        for seed in 0..8 {
            let mut restarts = case(seed, block, 3, &[2], &[1]);
            restarts.stops = vec![Stop {
                voter: 0,
                at_ms: 3_000,
                back: Some(Back::Store(300)),
            }];
            let mut steps = case(seed, block, 3, &[2], &[1]);
            steps.stalls = vec![Stall {
                voter: 0,
                part: Part::Clock,
                at_ms: 3_000,
                len: 500 * MS,
            }];
            for (case, back) in [(restarts, 3_450), (steps, 3_560)] {
                let o = run(&case);
                let what = format!("{block:?}, seed {seed}, back by {back}");
                split_until(&o, tau, COMPARED, &what);
                let dark = (back / tau..END / tau).find(|t| !o.committers.contains_key(t));
                assert_eq!(dark, None, "{what}");
            }
        }
    }
}

// Every tick of the engine on air is suspect from 3 s on, or every fifth, and
// its clock is behind or ahead. Without signal state the loser writes them. With
// it the loser waits in shadow while the other is sound: it takes over where
// every tick is suspect, and a single one stays dark.
#[test]
fn a_loser_writes_the_suspect_ticks_of_the_winner() {
    for (block, tau) in OUTPUTS {
        for (state, every) in [(false, 1), (false, 5), (true, 1), (true, 5)] {
            for behind in [2, -2] {
                let mut case = case(1, block, 3, &[2], &[1]);
                case.offsets = vec![-behind * MS as i64, 0, 0];
                let suspect = (3_000 / tau..2 * END / tau).step_by(every);
                case.input.as_mut().unwrap().suspect = suspect.map(|t| (0, t)).collect();
                if state {
                    case.resync_ms = Some(300);
                    case.class3 = Some(Class3 {
                        core: true,
                        prepared: 30 * MS,
                        speed: (3, 1),
                        history: 1_000 * MS,
                        snapshots: None,
                    });
                }
                let o = run(&case);
                let what = format!("{block:?}, state {state}, every {every}, behind {behind} ms");
                split_until(&o, tau, COMPARED, &what);
                let dark = (3_000 / tau..END / tau).filter(|t| !o.committers.contains_key(t));
                // Every fifth of 2900 ms, and what a naming or a hand-over takes.
                let single = if state && every == 5 { 580 } else { 0 };
                let most = single + if state { 50 } else { 0 };
                let dark = dark.count() as u64 * tau;
                assert!(dark <= most, "{what}: dark for {dark} ms");
            }
        }
    }
}
