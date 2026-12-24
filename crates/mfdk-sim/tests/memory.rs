//! A function that carries state from tick to tick, on engines that missed
//! different reads: the set stays on air with one content, and every
//! engine commits again with equal state.

use mfdk_sim::{Case, Class3, Cut, Elect, Input, MS, Outcome, Part, Rng, Stall, run};
use mfdk_time::Rate;

/// Video at 50 fps, and audio at 1 ms of 48 samples.
const OUTPUTS: [Option<u64>; 2] = [None, Some(48)];

/// Two engines and a witness, or three engines, on clocks within g.
/// `edit` gets the input, the number of engines and the ticks of a time.
fn case(
    seed: u64,
    block: Option<u64>,
    engines: usize,
    edit: impl Fn(&mut Input, usize, &dyn Fn(u64) -> u64),
) -> Case {
    let mut case = Case::new(seed);
    let g = case.timing.g;
    let mut rng = Rng::new(!seed);
    case.offsets = (0..case.voters)
        .map(|_| rng.range(0, g) as i64 - g as i64 / 2)
        .collect();
    if block.is_some() {
        case.rate = Rate::new(1000, 1).unwrap();
    }
    case.lead_ticks = case.timing.lead_min().div_ceil(case.tau()) + 1;
    case.every = 1_000_000 * MS;
    case.witness = engines == 2;
    case.resync_ms = Some(300);
    case.run_ms = 4_500;
    case.class3 = Some(Class3 {
        core: true,
        prepared: 30 * MS,
        speed: (3, 1),
        history: 1_000 * MS,
        snapshots: None,
    });
    let mut input = Input {
        block,
        ..Input::default()
    };
    let tau = case.tau();
    edit(&mut input, engines, &|ms| ms * MS / tau);
    case.input = Some(input);
    case
}

/// The longest run of ticks from 200 ms on that nobody committed, in ms,
/// and whether all `engines` commit every tick of the last 500 ms.
fn measure(case: &Case, o: &Outcome, engines: usize) -> (u64, bool) {
    let ticks = |ms: u64| ms * MS / case.tau();
    let by = |t: u64| o.committers.get(&t).map_or(0, Vec::len);
    let (mut dark, mut longest) = (0, 0);
    for t in ticks(200)..ticks(case.run_ms - 100) {
        dark = if by(t) == 0 { dark + 1 } else { 0 };
        longest = longest.max(dark);
    }
    let last = ticks(case.run_ms - 600)..ticks(case.run_ms - 100);
    let full = last.into_iter().all(|t| by(t) == engines);
    (longest * case.tau() / MS, full)
}

/// Runs `edit` on both outputs and both sets over a few seeds: no tick has
/// two contents, none is dark for more than `dark` ms, the content jumps at
/// most `jumps` times, and all engines but `lost` commit at the end.
fn recovers(
    (dark, jumps, lost): (u64, usize, usize),
    unhashed: bool,
    edit: impl Fn(&mut Input, usize, &dyn Fn(u64) -> u64),
) {
    for block in OUTPUTS {
        for engines in [3, 2] {
            for seed in 0..6 {
                let mut case = case(seed, block, engines, &edit);
                case.unhashed = unhashed;
                let o = run(&case);
                let what = format!("{block:?}, {engines} engines, seed {seed}");
                assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts.first());
                let (longest, full) = measure(&case, &o, engines - lost);
                assert!(longest <= dark, "{what}: dark for {longest} ms");
                let after = o.jumps.iter().filter(|&&t| t * case.tau() > 400 * MS);
                let after = after.count();
                assert!(after <= jumps, "{what}: {after} jumps: {:?}", o.jumps);
                assert!(full, "{what}: an engine stays out");
            }
        }
    }
}

/// Each of the first `n` engines misses a read, 40 ms after the one before.
fn scattered(input: &mut Input, n: usize, tick: &dyn Fn(u64) -> u64) {
    input.missed = (0..n).map(|v| (v, tick(800 + 40 * v as u64))).collect();
}

// The last engine to miss a read is on air alone. The others take its
// state, whatever they missed.
#[test]
fn engines_that_missed_different_reads_all_commit_again() {
    for missing in 1..=3 {
        recovers((0, 0, 0), false, |input, n, tick| {
            scattered(input, n.min(missing), tick);
        });
    }
    // Closer together, the next misses before the one before is in shadow.
    for missing in 2..=3 {
        recovers((0, 0, 0), false, |input, n, tick| {
            input.missed = (0..n.min(missing))
                .map(|v| (v, tick(800 + 20 * v as u64)))
                .collect();
        });
    }
}

// A grain went bad under every engine at once, on each with other bytes.
// One goes on with the state it has, and the others take it.
#[test]
fn a_set_whose_every_state_is_in_doubt_is_on_air_at_once() {
    recovers((20, 1, 0), false, |input, n, tick| {
        input.suspect = (0..n).map(|v| (v, tick(800))).collect();
    });
}

// The engine on air stops before, while and after the others take its state.
#[test]
fn an_engine_lost_during_the_repair_leaves_the_output_to_another() {
    for at in [900, 1_150, 1_250, 1_400] {
        for lost in 0..2 {
            recovers((60, 3, 1), false, |input, n, tick| {
                scattered(input, n, tick);
                input.crashes = vec![(lost, at)];
            });
        }
    }
}

// Every engine misses a read each 90 to 110 ms for 1.5 s, less than a
// repair takes. The set recovers once that ends.
#[test]
fn reads_missed_faster_than_a_repair_split_nothing() {
    recovers((60, usize::MAX, 0), false, |input, n, tick| {
        for v in 0..n {
            let every = 90 + 10 * v as u64;
            input
                .missed
                .extend((0..1_500 / every).map(|k| (v, tick(800 + k * every))));
        }
    });
}

// No unit shows an engine without a hashed output its state equal, so one
// that missed a read takes the state of a peer that commits.
#[test]
fn engines_without_a_hash_take_the_state_on_air() {
    recovers((0, 0, 0), true, scattered);
}

// Engines 1 and 2 miss a read while engine 0 sends and hears nothing, or
// just before, so they go on from other content. Engine 0 is back only once
// the ticks they committed left the reports: it takes their state, and
// commits no tick beside them before.
#[test]
fn an_engine_cut_off_while_the_others_missed_a_read_takes_their_state() {
    for (at_ms, len) in [(790, 60), (790, 150), (860, 90), (890, 190)] {
        for named in [false, true] {
            for seed in 0..4 {
                let mut case = case(seed, None, 3, |input, _, tick| {
                    input.missed = vec![(1, tick(800)), (2, tick(800))];
                    // Its own state in doubt too, a naming can put it first.
                    if named {
                        input.missed.push((0, tick(840)));
                    }
                });
                case.stalls = vec![Stall {
                    voter: 0,
                    part: Part::Contact,
                    at_ms,
                    len: len * MS,
                }];
                let o = run(&case);
                let what = format!("{at_ms} ms, {len} ms, named {named}, seed {seed}");
                assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts.first());
                assert!(measure(&case, &o, 3).1, "{what}: an engine stays out");
            }
        }
    }
}

// Engine 0 is in shadow and engine 1 alone on air. Engine 1 misses a read
// up to 40 ms before engine 0 commits again on a unit from before that read.
// A report later engine 0 is out again: the two never run on apart.
#[test]
fn a_read_missed_on_air_as_another_comes_back_splits_no_more_than_a_report_takes() {
    for (block, step) in [(None, 1), (Some(48), 3)] {
        for seed in 0..3 {
            let first = |input: &mut Input, _, tick: &dyn Fn(u64) -> u64| {
                input.missed = vec![(0, tick(800))];
            };
            let mut case = case(seed, block, 2, first);
            let ms = case.tau();
            let both = |o: &Outcome, t: u64| o.committers.get(&t).map_or(0, Vec::len) == 2;
            let o = run(&case);
            let from = 1_000 * MS / ms;
            let back = (from..).find(|&t| both(&o, t)).unwrap();
            for before in (0..=(40 * MS).div_ceil(ms)).step_by(step) {
                case.input.as_mut().unwrap().missed = vec![(0, 800 * MS / ms), (1, back - before)];
                let o = run(&case);
                let split = o.conflicts.len() as u64 * ms;
                assert!(
                    split <= 10 * MS,
                    "{block:?}, seed {seed}, {before} before {back}"
                );
                assert!(measure(&case, &o, 2).1, "an engine stays out");
            }
        }
    }
}

// Every engine's state is in doubt, and a naming puts first the one that
// sends and hears nothing. It resumes only once it passed the fence for a
// tick, so not beside the engine on air it does not hear.
#[test]
fn an_engine_named_first_while_cut_off_commits_beside_no_other() {
    for (seed, missed, voter, len) in [
        (22_806, [(0, 39), (1, 44)], 1, 130),
        (28_311, [(0, 44), (1, 41)], 0, 150),
    ] {
        let mut case = case(seed, None, 3, |input, _, _| input.missed = missed.to_vec());
        case.stalls = vec![Stall {
            voter,
            part: Part::Contact,
            at_ms: 890,
            len: len * MS,
        }];
        let o = run(&case);
        assert!(o.conflicts.is_empty(), "seed {seed}: {:?}", o.conflicts);
        assert!(measure(&case, &o, 3).1, "seed {seed}: an engine stays out");
    }
}

// Every engine misses a read and one goes on by its rank. The engine a
// naming puts first hears it and stays out: others resume on its units.
#[test]
fn an_engine_named_first_commits_beside_none_on_air_by_its_rank() {
    let mut case = case(35_860, None, 3, |input, _, _| {
        input.missed = vec![(0, 42), (1, 43), (2, 42)];
    });
    let cut = |from, to, at_ms, len| Cut {
        from,
        to,
        at_ms,
        len: len * MS,
    };
    case.cuts = vec![cut(0, 1, 810, 170), cut(1, 0, 1_460, 40)];
    case.elect = Some(Elect {
        at_ms: 600,
        voters: vec![2, 1, 0],
    });
    let o = run(&case);
    assert!(o.conflicts.is_empty(), "{:?}", o.conflicts);
    assert!(measure(&case, &o, 3).1, "an engine stays out");
}

// Every engine misses a read, and engine 2, on air alone, loses its verified
// clock: for good, or for a while. Another goes on by its rank. The namings
// before it put others first, which stay out beside it, so the set is full
// again only once one names it.
#[test]
fn an_engine_on_air_that_loses_its_clock_leaves_the_output_to_another() {
    for at_ms in (820..1_500).step_by(40) {
        for len in [60, 400, 20_000] {
            let mut case = case(4, None, 3, |input, _, _| {
                input.missed = vec![(0, 43), (1, 40), (2, 44)];
            });
            case.verify_clocks = true;
            case.run_ms = 6_500;
            case.elect = Some(Elect {
                at_ms: 600,
                voters: vec![1, 0, 2],
            });
            case.stalls = vec![Stall {
                voter: 2,
                part: Part::Clock,
                at_ms,
                len: len * MS,
            }];
            let o = run(&case);
            let what = format!("{at_ms} ms, {len} ms");
            assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts.first());
            let (longest, full) = measure(&case, &o, 3 - usize::from(len == 20_000));
            assert!(longest <= 60, "{what}: dark for {longest} ms");
            assert!(full, "{what}: an engine stays out");
        }
    }
}
