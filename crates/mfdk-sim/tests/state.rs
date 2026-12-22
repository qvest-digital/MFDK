//! A function that keeps state from its input, under the rule in force:
//! what the simulation reports of a read that failed on one engine.

use mfdk_sim::{Case, Cut, Input, MS, Rng, run};
use mfdk_time::Rate;

/// Three engines at 50 fps, or at 1 ms audio of `block` samples, any two
/// clocks within g, and no commands; `missed` are the reads that failed.
fn stateful(seed: u64, block: Option<u64>, missed: &[(usize, u64)]) -> Case {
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
    // No commands: one that is late diverges its voter, by another rule
    // than the one under test.
    case.every = 1_000_000 * MS;
    case.input = Some(Input {
        block,
        missed: missed.to_vec(),
        crashes: vec![],
    });
    case
}

/// The outputs of the cases: their block, and the tick of a time in ms.
const OUTPUTS: [(Option<u64>, u64); 2] = [(None, 20), (Some(48), 1)];

// Nothing fails: the leader names one baseline, and every engine commits
// every tick from then on with one content.
#[test]
fn with_every_read_done_all_engines_commit_every_tick() {
    for seed in 0..8 {
        for (block, tau) in OUTPUTS {
            let case = stateful(seed, block, &[]);
            let o = run(&case);
            let what = format!("seed {seed}, {block:?}");
            assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts);
            assert_eq!(o.namings, 1, "{what}");
            for tick in 200 / tau..1_900 / tau {
                let by = o.committers.get(&tick).map_or(0, Vec::len);
                assert_eq!(by, 3, "{what}, tick {tick}");
            }
        }
    }
}

// A read fails on all three alike: they commit the tick through, with the
// same fill and so the same state after it.
#[test]
fn a_read_failed_on_every_engine_keeps_their_states_equal() {
    for (block, tau) in OUTPUTS {
        let tick = 800 / tau;
        let case = stateful(1, block, &[(0, tick), (1, tick), (2, tick)]);
        let o = run(&case);
        assert!(o.conflicts.is_empty(), "{block:?}: {:?}", o.conflicts);
        assert_eq!(o.committers[&tick].len(), 3, "{block:?}");
        assert!(o.apart.is_empty(), "{block:?}: {:?}", o.apart);
    }
}

// An engine that stops, the leader included, leaves the output to the
// others after at most half a second.
#[test]
fn the_others_commit_on_once_an_engine_stops() {
    for (block, tau) in OUTPUTS {
        for v in 0..3 {
            let mut case = stateful(2, block, &[]);
            case.input.as_mut().unwrap().crashes = vec![(v, 800)];
            let o = run(&case);
            assert!(o.conflicts.is_empty(), "{block:?}: {:?}", o.conflicts);
            for tick in 1_300 / tau..1_900 / tau {
                let by = o.committers.get(&tick).map_or(0, Vec::len);
                assert_eq!(by, 2, "{block:?}, {v} stopped, tick {tick}");
            }
        }
    }
}

// The rule in force: at 1 ms, a leader that stops with an entry stored but
// not committed leaves the output with gaps for good. Every tick from the
// entry on needs the other engine's status, and a voter reports none for a
// tick until it decided the one before it. Reports go every 2 ms, so both
// fall behind and withhold most ticks as late, also once a new leader
// decided the entry and named a baseline.
#[test]
fn a_leader_lost_with_an_open_entry_locks_out_a_1_ms_output_under_the_rule_in_force() {
    for seed in [1, 2, 8, 11] {
        let mut case = stateful(seed, Some(48), &[]);
        case.every = 7 * MS;
        case.timing.m = case.margin;
        case.lead_ticks = case.timing.lead_min().div_ceil(case.tau()) + 1;
        case.input.as_mut().unwrap().crashes = vec![(0, 800)];
        let o = run(&case);
        assert!(o.conflicts.is_empty(), "seed {seed}: {:?}", o.conflicts);
        assert_eq!((o.elections, o.diverged), (1, 0), "seed {seed}");
        let late = 1_600..1_900;
        let none = late.filter(|t| !o.committers.contains_key(t)).count();
        assert!(none > 100, "seed {seed}: {none} of 300 ticks uncommitted");
    }
}

// The rule in force: one engine whose read failed withholds that tick,
// then commits the next through on digest 0, from another state.
#[test]
fn a_read_failed_on_one_engine_splits_under_the_rule_in_force() {
    for (block, tau) in OUTPUTS {
        let tick = 800 / tau;
        let case = stateful(1, block, &[(1, tick)]);
        assert_eq!(case.timing.d, 10 * MS);
        let o = run(&case);
        assert!(!o.committers[&tick].contains(&1), "{block:?}");
        let first = o.conflicts.iter().map(|c| c.0).min();
        assert_eq!(first, Some(tick + 1), "{block:?}: {:?}", o.apart);
    }
}

// The rule in force: an engine commits a tick clean at its due time, and
// nothing it sends arrives from just before. A majority holds it silent
// before the hold of the engines that degraded that tick ends, and they
// commit other content through on its silence.
#[test]
fn an_engine_cut_off_as_it_commits_is_counted_silent_under_the_rule_in_force() {
    for witness in [false, true] {
        for (block, tau) in OUTPUTS {
            let tick = 800 / tau;
            let mut split = vec![];
            for at_ms in 800..840 {
                let mut case = stateful(1, block, &[(1, tick), (2, tick)]);
                case.offsets = vec![0; 3];
                case.witness = witness;
                case.cuts = [1, 2]
                    .map(|to| Cut {
                        from: 0,
                        to,
                        at_ms,
                        len: 100 * MS,
                    })
                    .to_vec();
                let o = run(&case);
                let first = o.conflicts.iter().map(|c| c.0).min();
                split.extend((first == Some(tick)).then_some(at_ms));
            }
            assert!(!split.is_empty(), "witness {witness}, {block:?}");
        }
    }
}
