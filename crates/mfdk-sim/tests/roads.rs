//! One engine learns a decision about ticks already read before another
//! does. Their ticks hold different content, so no two commit one of them.

use mfdk_sim::{Case, Cut, Flow, Install, MS, Name, Outcome, Part, Raise, Stall, run};
use mfdk_time::Rate;

const RATES: [i64; 2] = [50, 1_000];

/// Three voters with exact clocks at `rate`, the last a witness if asked.
fn quiet(seed: u64, rate: i64, witness: bool) -> Case {
    let mut case = Case::new(seed);
    case.rate = Rate::new(rate, 1).unwrap();
    let ticks = |ms: u64| (ms * MS).div_ceil(case.tau());
    (case.lead_ticks, case.extra_ticks) = (ticks(60), ticks(40));
    case.offsets = vec![0; 3];
    case.every = 10_000 * MS;
    case.witness = witness;
    case.resync_ms = Some(300);
    case
}

fn stall(voter: usize, part: Part, at_ms: u64, ms: u64) -> Stall {
    Stall {
        voter,
        part,
        at_ms,
        len: ms * MS,
    }
}

/// Runs `case` with four seeds: no tick has two contents, and the set
/// commits again within `gap` ms.
fn safe(gap: u64, case: impl Fn(u64) -> Case) -> Vec<Outcome> {
    let check = |seed| {
        let case = case(seed);
        let o = run(&case);
        assert!(o.conflicts.is_empty(), "{case:?}: {o:?}");
        assert!(o.gap_ms <= gap && !o.all_diverged, "{case:?}: {o:?}");
        o
    };
    (0..4).map(check).collect()
}

/// 0 leads and learns the commit of the command for 1100 ms past its
/// deadline. 1 applied it in time and stalls for 21 ms, so 0 holds it
/// silent and takes the command back; 1's log lags.
fn unheard(seed: u64, rate: i64, witness: bool) -> Case {
    let mut case = quiet(seed, rate, witness);
    case.stamps = vec![(1_000, 1_100)];
    case.stalls = vec![
        stall(0, Part::Commit, 990, 105),
        stall(1, Part::Process, 1_095, 21),
        stall(1, Part::Control, 1_095, 175),
    ];
    if !witness {
        case.stalls.push(stall(2, Part::Commit, 990, 105));
    }
    case
}

#[test]
fn a_command_taken_back_from_an_unheard_engine() {
    for (rate, witness, refuse_late) in RATES
        .into_iter()
        .flat_map(|r| [(r, true), (r, false)])
        .flat_map(|(r, w)| [(r, w, true), (r, w, false)])
    {
        for o in safe(140, |seed| Case {
            refuse_late,
            ..unheard(seed, rate, witness)
        }) {
            assert!(o.decisions > 0, "{o:?}");
        }
    }
}

// 2 installs 1's snapshot from before the apply point: the command is
// pending there, and nothing says that a decision can take it back. A naming
// puts 2 on air.
#[test]
fn a_command_taken_back_after_a_snapshot_that_holds_it_pending() {
    for read in [40, 60, 80] {
        safe(100, |seed| {
            let mut case = unheard(seed, 50, false);
            case.resync_ms = None;
            case.stalls.pop();
            case.stalls.push(stall(2, Part::Read, 1_070, read));
            case.install = Some(Install {
                voter: 2,
                at_ms: 1_078,
                len: MS,
                donor: Some(1),
            });
            case.cuts = vec![Cut {
                from: 2,
                to: 0,
                at_ms: 1_085,
                len: 45 * MS,
            }];
            case.name = Some(Name {
                at_ms: 1_065,
                first: 2,
            });
            case
        });
    }
}

// The function faults on the command at 0, 1 applied it and its log lags, and
// 2 holds it unresolved.
#[test]
fn a_command_a_fault_voids() {
    for (rate, lag) in RATES.into_iter().flat_map(|r| [(r, 60), (r, 300)]) {
        for o in safe(140, |seed| {
            let mut case = quiet(seed, rate, false);
            case.faults = Some(0);
            case.stamps = vec![(1_000, 1_100)];
            case.stalls = vec![
                stall(2, Part::Commit, 990, 95),
                stall(1, Part::Control, 1_101, lag),
            ];
            case
        }) {
            assert!(o.decisions > 1, "{o:?}");
        }
    }
}

// As above, but the entry holds a second command for later, which stands: the
// decision on the entry takes nothing back.
#[test]
fn one_of_two_commands_a_fault_voids() {
    for (voters, lag) in [(3, 60), (3, 300), (5, 300)] {
        for seed in 0..8 {
            let mut case = quiet(seed, 1_000, voters == 5);
            (case.voters, case.offsets) = (voters, vec![0; voters]);
            case.faults = Some(0);
            case.second_ms = Some(1_300);
            case.stamps = vec![(1_000, 1_100)];
            case.stalls = vec![
                stall(2, Part::Commit, 990, 95),
                stall(1, Part::Control, 1_101, lag),
            ];
            let o = run(&case);
            assert!(o.conflicts.is_empty(), "{case:?}: {o:?}");
            assert!(o.decisions > 1, "{o:?}");
        }
    }
}

// 1 applied the command and stores the decision that takes it back, but does
// not commit it for a while.
#[test]
fn a_command_taken_back_from_an_engine_that_commits_the_decision_late() {
    for (rate, witness) in RATES.into_iter().flat_map(|r| [(r, true), (r, false)]) {
        for o in safe(180, |seed| {
            let mut case = unheard(seed, rate, witness);
            for s in &mut case.stalls {
                if s.voter == 1 && s.part == Part::Control {
                    s.part = Part::Commit;
                }
            }
            case
        }) {
            assert!(o.decisions > 0, "{o:?}");
        }
    }
}

// 0 leads and applies the command, so its decision names no verdict. 1 learns
// the commit past its deadline and reads the tick only after the decision, with
// the command; 2 does not learn the commit and reads without it. 0 falls silent.
#[test]
fn a_command_that_stands_for_one_engine_and_is_unresolved_at_another() {
    for (rate, read) in RATES.into_iter().flat_map(|r| [(r, 12), (r, 30)]) {
        for seed in 0..4 {
            let mut case = quiet(seed, rate, false);
            case.stamps = vec![(1_000, 1_100)];
            case.stalls = vec![
                stall(0, Part::Process, 1_086, 120),
                stall(1, Part::Commit, 990, 92),
                stall(1, Part::Read, 1_078, read),
                stall(2, Part::Commit, 990, 250),
            ];
            let o = run(&case);
            assert!(o.conflicts.is_empty(), "{case:?}: {o:?}");
            assert!(o.decisions > 0, "{o:?}");
        }
    }
}

// 1 applied the command. 2 held it in time too, but reads its ticks only after
// the fault's Void of it.
#[test]
fn a_command_a_fault_voids_before_an_engine_read_it() {
    for (read, lag) in [(65, 0), (70, 0), (75, 0), (70, 60), (70, 300)] {
        for seed in 0..4 {
            let mut case = quiet(seed, 1_000, false);
            case.faults = Some(0);
            case.stamps = vec![(1_000, 1_100)];
            case.stalls = vec![
                stall(2, Part::Read, 1_075, read),
                stall(1, Part::Control, 1_101, lag),
            ];
            let o = run(&case);
            assert!(o.conflicts.is_empty(), "{case:?}: {o:?}");
            assert!(o.decisions > 0, "{o:?}");
        }
    }
}

// An observation stands, so its decision says nothing of the ticks 1, or
// both engines at different times, read without it.
#[test]
fn an_observation_one_engine_learns_late() {
    let late = [vec![(1, 110)], vec![(1, 130)], vec![(0, 95), (1, 180)]];
    for (rate, witness) in RATES.into_iter().flat_map(|r| [(r, true), (r, false)]) {
        for (stalled, margin) in late.iter().flat_map(|l| [(l, true), (l, false)]) {
            safe(140, |seed| {
                let mut case = quiet(seed, rate, witness);
                if margin {
                    case.margin_shows = true;
                    let mut to = case.timing;
                    to.m += 5 * MS;
                    case.raises = vec![Raise { at_ms: 1_030, to }];
                } else {
                    case.flows = [(500, 600), (1_000, 1_100)]
                        .map(|(at_ms, apply_ms)| Flow { at_ms, apply_ms })
                        .to_vec();
                }
                let commits = |&(v, ms): &(usize, u64)| stall(v, Part::Commit, 990, ms);
                case.stalls = stalled.iter().map(commits).collect();
                case
            });
        }
    }
}

// 0 leads, and both others applied the command in time and stall as it
// decides: it takes the command back from two engines it does not hear. 2
// learns the decision with 1, before it or after it.
#[test]
fn a_command_taken_back_from_two_unheard_engines() {
    for (rate, lag) in RATES
        .into_iter()
        .flat_map(|r| [(r, 60), (r, 175), (r, 300)])
    {
        for refuse_late in [true, false] {
            for o in safe(320, |seed| {
                let mut case = unheard(seed, rate, false);
                case.refuse_late = refuse_late;
                case.stalls.pop();
                case.stalls.push(stall(2, Part::Process, 1_095, 21));
                case.stalls.push(stall(2, Part::Control, 1_095, lag));
                case
            }) {
                assert!(o.decisions > 0, "{o:?}");
            }
        }
    }
}

// 2 learns a new flow past its apply point and has read ticks without it.
// Before it decides them it installs the snapshot of 1, which knows the
// flow: they are ticks of the old flow under a log that names the new one.
#[test]
fn a_flow_an_engine_learns_late_and_then_from_a_snapshot() {
    for behind in [None, Some(95)] {
        for o in safe(140, |seed| {
            let mut case = quiet(seed, 50, false);
            case.flows = [(500, 600), (1_000, 1_100)]
                .map(|(at_ms, apply_ms)| Flow { at_ms, apply_ms })
                .to_vec();
            case.stalls = vec![stall(2, Part::Commit, 990, 110)];
            (case.stalls).extend(behind.map(|ms| stall(1, Part::Commit, 990, ms)));
            case.install = Some(Install {
                voter: 2,
                at_ms: 1_100,
                len: 5 * MS,
                donor: Some(1),
            });
            case
        }) {
            assert!(o.after_install > 0, "{o:?}");
        }
    }
}
