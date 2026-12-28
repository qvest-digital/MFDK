//! One engine's `reduce` faults on a command the others apply, and a later
//! command lets it process again before the leader hears of the fault. Its
//! ticks lack the first command, so it commits none beside the others.

use mfdk_sim::{Case, Cut, Install, MS, Outcome, Part, Stall, run};
use mfdk_time::Rate;

/// The function faults on the command for 1100 ms at 1, and a later one lets
/// it retry. The leader 0 decides the fault late: with a witness it hears no
/// report of 1, of three engines it is cut off from both others, and of five
/// it stalls, so it waits for its own answer.
fn retried(seed: u64, rate: i64, voters: usize, witness: bool) -> Case {
    let mut case = Case::new(seed);
    case.rate = Rate::new(rate, 1).unwrap();
    let tau = case.tau();
    let ticks = |ms: u64| (ms * MS).div_ceil(tau);
    (case.lead_ticks, case.extra_ticks) = (ticks(60), ticks(40));
    case.voters = voters;
    case.offsets = vec![0; voters];
    case.every = 10_000 * MS;
    case.witness = witness;
    case.resync_ms = Some(300);
    case.faults = Some(1);
    case.stamps = vec![(1_000, 1_100), (1_010, 1_120)];
    let cut = |(from, to)| Cut {
        from,
        to,
        at_ms: 1_080,
        len: 140 * MS,
    };
    match (voters, witness) {
        (3, true) => case.cuts = vec![cut((1, 0))],
        (3, false) => case.cuts = [(1, 0), (0, 1), (2, 0), (0, 2)].map(cut).to_vec(),
        _ => {
            case.stamps[1].1 = 1_140;
            (case.lead_ticks, case.every) = (ticks(40), 8 * MS);
            case.delay = (100_000, 8 * MS);
            case.stalls = vec![Stall {
                voter: 0,
                part: Part::Process,
                at_ms: 1_084,
                len: 79 * MS,
            }];
        }
    }
    case
}

#[test]
fn a_retry_past_an_undecided_fault_splits_no_tick() {
    for rate in [50, 1_000] {
        for (voters, witness) in [(3, false), (3, true), (5, false)] {
            for seed in 0..8 {
                let case = retried(seed, rate, voters, witness);
                let o: Outcome = run(&case);
                assert!(o.conflicts.is_empty(), "{case:?}: {o:?}");
                // The fault is decided, and 1 is back after its resync. Where it
                // computed again first, it faulted and diverged once more.
                let diverged = 1 + o.recomputed;
                assert!(o.decisions > 0 && o.diverged == diverged, "{case:?}: {o:?}");
                assert!(!o.all_diverged && o.gap_ms <= 40, "{case:?}: {o:?}");
                assert!(
                    o.last_ms
                        .iter()
                        .flatten()
                        .all(|ms| *ms >= case.run_ms - 100),
                    "{case:?}: {o:?}"
                );
            }
        }
    }
}

// Another engine installs a snapshot the faulted one took before the verdict.
// It lacks the command as that one does, and commits no tick beside those that
// applied it.
#[test]
fn a_snapshot_taken_past_an_undecided_fault_splits_no_tick() {
    for rate in [50, 1_000] {
        for (voters, witness) in [(3, false), (3, true), (5, false)] {
            for after in [12, 30, 50, 70] {
                for seed in 0..8 {
                    let mut case = retried(seed, rate, voters, witness);
                    case.install = Some(Install {
                        voter: if witness { 0 } else { 2 },
                        at_ms: 1_100 + after,
                        len: MS,
                        donor: Some(1),
                    });
                    let o = run(&case);
                    assert!(o.conflicts.is_empty(), "{case:?}: {o:?}");
                    assert!(!o.all_diverged && o.gap_ms <= 200, "{case:?}: {o:?}");
                }
            }
        }
    }
}
