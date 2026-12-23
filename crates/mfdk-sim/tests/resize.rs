//! What a change of the voters or of w costs in ticks: none while every
//! voter is up, and few ticks where one stops during it, on clean and on
//! degraded ticks, at 50 and 1000 ticks per second.

use mfdk_sim::{Case, Input, MS, Raise, Resize, Rng, run};
use mfdk_time::Rate;

/// When the change starts, ms after the start.
const AT: u64 = 1_000;

/// The most ticks no voter committed from 100 ms before the change to
/// 500 ms after it, over `seeds` seeds. If `degraded`, every tick is, alike
/// on every voter.
fn dark(rate: i64, degraded: bool, seeds: u64, edit: impl Fn(&mut Case)) -> usize {
    let tick = |ms: u64| ms * rate as u64 / 1_000;
    let of = |seed| {
        let mut case = Case::new(seed);
        case.rate = Rate::new(rate, 1).unwrap();
        case.run_ms = AT + 600;
        case.every = 10_000 * MS;
        // Any two clocks within g. Two survivors further apart cannot verify
        // their clocks by each other and state no silence of a third: every
        // degraded tick stays dark.
        let mut rng = Rng::new(seed);
        let g = case.timing.g;
        let clocks = (0..5).map(|_| rng.range(0, g) as i64 - g as i64 / 2);
        case.offsets = clocks.collect();
        edit(&mut case);
        let all = case.voters.max(case.resize.map_or(0, |r| r.to));
        let input = case.input.get_or_insert_with(Input::default);
        if degraded {
            let ticks = 0..tick(AT + 600);
            input.missed = ticks.flat_map(|i| (0..all).map(move |v| (v, i))).collect();
        }
        let o = run(&case);
        assert!(o.conflicts.is_empty(), "{case:?}: {o:?}");
        let ticks = tick(AT - 100)..tick(AT + 500);
        ticks.filter(|i| !o.committers.contains_key(i)).count()
    };
    (0..seeds).map(of).max().unwrap()
}

fn resize(from: usize, to: usize) -> impl Fn(&mut Case) {
    move |case| {
        case.voters = from;
        case.resize = Some(Resize { at_ms: AT, to });
    }
}

fn lower_w(case: &mut Case) {
    let to = case.timing;
    case.timing.w = 12 * MS;
    case.raises = vec![Raise { at_ms: AT, to }];
}

/// `edit`, and `voter` stops for good `after` ms after its change starts.
fn dies(edit: impl Fn(&mut Case), voter: usize, after: u64) -> impl Fn(&mut Case) {
    move |case| {
        edit(case);
        case.input = Some(Input {
            crashes: vec![(voter, AT + after)],
            ..Input::default()
        });
    }
}

#[test]
fn a_change_with_every_voter_up_loses_no_tick() {
    for (rate, seeds) in [(50, 5), (1000, 1)] {
        for degraded in [false, true] {
            let grow = dark(rate, degraded, seeds, resize(3, 5));
            let shrink = dark(rate, degraded, seeds, resize(5, 3));
            let lower = dark(rate, degraded, seeds, lower_w);
            let lost = (grow, shrink, lower);
            assert_eq!(lost, (0, 0, 0), "{rate}, degraded {degraded}");
        }
    }
}

// The dead engine may have committed the degraded ticks due within w + M of
// its last report, 18 ms, so the others withhold them. During a change the
// ticks around its commits add up to 16 ms, clean ones included.
#[test]
fn an_engine_that_stops_during_a_change_costs_few_ticks() {
    // Ticks per second, seeds, the voter that stops and when, and the most
    // clean and degraded ticks lost.
    let cases = [
        (50, 5, 2, 1, 1, 2),
        (50, 5, 4, 20, 1, 2),
        (1000, 1, 2, 1, 16, 36),
    ];
    for (rate, seeds, voter, after, clean, degraded) in cases {
        let lost = |degraded| {
            let grow = dark(rate, degraded, seeds, dies(resize(3, 5), voter, after));
            grow.max(dark(
                rate,
                degraded,
                seeds,
                dies(resize(5, 3), voter, after),
            ))
        };
        let (c, d) = (lost(false), lost(true));
        assert!(
            c <= clean && d <= degraded,
            "{rate}: {c} clean, {d} degraded"
        );
    }
}
