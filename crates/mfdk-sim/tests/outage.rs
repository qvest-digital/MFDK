//! Engines that repeat a stopped input's last grain commit one content a
//! tick, and commit on through the outage.

use std::ops::Range;

use mfdk_sim::{Case, Install, MS, Outage, Outcome, Part, Rng, Stall, run};

/// Three engines of 20 ms ticks over 2 s, whose input stops for ticks 25
/// to 60; its last grain reaches the engines of `reached`.
fn stopped(seed: u64, reached: &[usize]) -> Case {
    let mut case = Case::new(seed);
    case.outage = Some(Outage {
        from: 25,
        until: 60,
        reached: reached.to_vec(),
    });
    case
}

/// Asserts that no tick has two contents and that exactly `by` committed
/// each tick of `ticks`.
fn committed(out: &Outcome, ticks: Range<u64>, by: &[usize], what: &str) {
    assert!(out.conflicts.is_empty(), "{what}: {:?}", out.conflicts);
    for tick in ticks {
        let mut who = out.committers.get(&tick).cloned().unwrap_or_default();
        who.sort_unstable();
        assert_eq!(who, by, "{what}, tick {tick}");
    }
}

// The last grain reaches one engine, two or all: the first engine and those
// that hold its grain commit every tick of the outage, the others none.
// A few ticks after the input is back all three commit again.
#[test]
fn the_engines_that_hold_one_grain_commit_through_an_outage() {
    let all: &[usize] = &[0, 1, 2];
    for seed in 0..8 {
        for (reached, by) in [
            (&[0][..], &[0][..]),
            (&[1], &[0, 2]),
            (&[2], &[0, 1]),
            (&[0, 1], &[0, 1]),
            (&[1, 2], &[0]),
            (all, all),
        ] {
            let out = run(&stopped(seed, reached));
            let what = format!("seed {seed}, reached {reached:?}");
            committed(&out, 25..60, by, &what);
            committed(&out, 64..90, all, &what);
        }
    }
}

// The one engine that holds the last grain stops during the outage: the
// other two, which hold the grain before, commit on in its place. Their
// clocks lie within g: further apart they cannot verify them by each other
// and state no silence of the third.
#[test]
fn the_others_commit_on_once_the_holder_stops() {
    for seed in 0..8 {
        let mut case = stopped(seed, &[0]);
        let mut rng = Rng::new(!seed);
        let g = case.timing.g;
        let clocks = (0..3).map(|_| rng.range(0, g) as i64 - g as i64 / 2);
        case.offsets = clocks.collect();
        case.stalls = vec![Stall {
            voter: 0,
            part: Part::Process,
            at_ms: 700,
            len: 2_000 * MS,
        }];
        let out = run(&case);
        let what = format!("seed {seed}");
        committed(&out, 25..33, &[0], &what);
        committed(&out, 45..90, &[1, 2], &what);
    }
}

// An engine that joins during the outage holds no grain. It commits none
// of the outage's ticks, whatever the others hold, and commits again once
// the input is back. The others commit every tick but those due while it is
// in contact and decides none, as they wait for its evidence.
#[test]
fn an_engine_that_joins_during_an_outage_commits_once_the_input_is_back() {
    for seed in 0..8 {
        let mut case = stopped(seed, &[0, 1]);
        case.install = Some(Install {
            voter: 2,
            at_ms: 700,
            len: 40 * MS,
            donor: None,
        });
        let out = run(&case);
        let what = format!("seed {seed}");
        committed(&out, 25..34, &[0, 1], &what);
        committed(&out, 38..60, &[0, 1], &what);
        committed(&out, 66..90, &[0, 1, 2], &what);
    }
}

// Ticks of 1 ms, so several are held while an earlier one waits. An engine
// reports each with the digest of the grain it repeats, before the tick's own
// turn: peers that hold another grain do not count it as theirs.
#[test]
fn a_tick_held_ahead_in_an_outage_is_reported_with_its_grain() {
    for seed in 0..8 {
        for reached in [&[0][..], &[2], &[1, 2]] {
            for len in 1..4 {
                let mut case = stopped(seed, reached);
                case.rate = mfdk_time::Rate::new(1_000, 1).unwrap();
                case.outage.as_mut().unwrap().from = 200;
                case.outage.as_mut().unwrap().until = 200 + len;
                case.run_ms = 400;
                let out = run(&case);
                let what = format!("seed {seed}, reached {reached:?}, {len} ticks");
                assert!(out.conflicts.is_empty(), "{what}: {:?}", out.conflicts);
            }
        }
    }
}
