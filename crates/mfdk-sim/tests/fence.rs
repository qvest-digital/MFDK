//! The fence and the apply deadline under clock offsets, stalls and
//! raises: no two engine voters commit one tick with different content.

use mfdk_replica::contact::{Held, Timing};
use mfdk_sim::{Case, Cut, Elect, MS, Name, Outcome, Part, Raise, Rng, Stall, run};
use mfdk_time::Rate;

fn safe(case: &Case) -> Outcome {
    let o = run(case);
    assert!(o.conflicts.is_empty(), "{case:?}: {o:?}");
    o
}

#[test]
fn the_same_case_runs_the_same() {
    let mut case = Case::new(7);
    case.delay = (100_000, 12 * MS);
    assert_eq!(safe(&case), run(&case));
}

#[test]
fn without_faults_every_tick_commits() {
    for seed in 0..4 {
        let o = safe(&Case::new(seed));
        assert_eq!(
            (o.withheld_late, o.unresolved),
            (0, 0),
            "seed {seed}: {o:?}"
        );
        assert!(o.committed_by.iter().all(|&n| n >= 95), "{o:?}");
    }
}

// Two clocks 1.6g apart, each within g of the third by its own estimate, the
// delay of the exchanges included: farther apart the core verifies neither,
// and the echoes of a voter that never was count for no fence.
#[test]
fn clocks_farther_than_g_apart_never_commit_different_content() {
    let g = Case::new(0).timing.g as i64 * 4 / 5;
    let spreads = [[-g, g, 0], [g, -g, 0], [0, -g, g], [g, 0, -g]];
    let (mut committed, mut unresolved) = (0, 0);
    for seed in 0..12u64 {
        let mut case = Case::new(seed);
        case.offsets = spreads[seed as usize % 4].to_vec();
        // Late entries: a lead of two ticks and slow links.
        case.lead_ticks = 2;
        case.delay = (100_000, 12 * MS);
        let o = safe(&case);
        committed += o.committed;
        unresolved += o.unresolved;
    }
    assert!(
        committed > 1_000 && unresolved > 0,
        "{committed} {unresolved}"
    );
}

#[test]
fn stalls_from_below_w_to_2_s_never_commit_different_content() {
    let w = Case::new(0).timing.w;
    let lens = [w / 2, w, 3 * w, 100 * MS, 500 * MS, 2_000 * MS];
    let parts = [Part::Contact, Part::Control, Part::Commit, Part::Process];
    let (mut withheld, mut unresolved) = (0, 0);
    let mut seed = 0;
    for len in lens {
        for part in parts {
            for voter in [0, 1] {
                seed += 1;
                let mut case = Case::new(seed);
                case.run_ms = 2_600;
                case.stalls = vec![Stall {
                    voter,
                    part,
                    at_ms: 300,
                    len,
                }];
                let o = safe(&case);
                withheld += o.withheld_late;
                unresolved += o.unresolved;
            }
        }
    }
    assert!(withheld > 0 && unresolved > 0, "{withheld} {unresolved}");
}

// A follower cut off from both the reports and the appends while the
// leader keeps stamping still decides ticks. Only the fence keeps it from
// committing them without the entries it never saw.
#[test]
fn a_follower_cut_from_reports_and_appends_never_commits_different_content() {
    let w = Case::new(0).timing.w;
    let lens = [w / 2, w, 3 * w, 100 * MS, 500 * MS, 2_000 * MS];
    let mut withheld = 0;
    for (seed, len) in (100..).zip(lens) {
        let mut case = Case::new(seed);
        case.run_ms = 2_600;
        case.stalls = [Part::Contact, Part::Control]
            .map(|part| Stall {
                voter: 1,
                part,
                at_ms: 300,
                len,
            })
            .to_vec();
        withheld += safe(&case).withheld_late;
    }
    assert!(withheld > 0);
}

// Offsets L 0, Q -5 ms, R +5 ms. The entry at 2000 ms has its apply
// deadline w + 2g before. Its append reaches Q and R only then, so the
// leader learns the commit just past its deadline, Q learns it in time on
// its slow clock and R late on its fast one. Only Q commits tick 100.
#[test]
fn a_commit_known_only_after_the_deadline_leaves_the_entry_unresolved() {
    let mut case = Case::new(1);
    case.offsets = vec![0, -5 * MS as i64, 5 * MS as i64];
    case.every = 10_000 * MS;
    case.stamps = vec![(1_940, 2_000)];
    case.stalls = [1, 2]
        .map(|voter| Stall {
            voter,
            part: Part::Control,
            at_ms: 1_939,
            len: 61 * MS - case.timing.guard(),
        })
        .to_vec();
    case.run_ms = 2_200;
    let o = safe(&case);
    let held: Vec<_> = o.explicit.iter().map(|v| v[0]).collect();
    use Held::{InTime, Unresolved};
    assert_eq!(held, [Some(Unresolved), Some(InTime), Some(Unresolved)]);
    assert!(o.committed_by[1] > o.committed_by[0] + 2, "{o:?}");
}

// The case above, with Q also stalled whole from 1985 ms for 100 ms: it
// sends no report and hands no commit to its contact core. R takes no
// append from 1995 ms on, so L's decision commits only after tick 100 is
// due. L and R hold tick 100 with equal digests
// and both held Q silent at its due time, so they commit it through on
// Q's silence, and Q, named, withholds it.
fn unresolved_on_l_and_r() -> Case {
    let mut case = Case::new(1);
    case.offsets = vec![0, -5 * MS as i64, 5 * MS as i64];
    case.every = 10_000 * MS;
    case.stamps = vec![(1_940, 2_000)];
    case.stalls = [1, 2]
        .map(|voter| Stall {
            voter,
            part: Part::Control,
            at_ms: 1_939,
            len: 61 * MS - case.timing.guard(),
        })
        .to_vec();
    case.run_ms = 2_200;
    case
}

#[test]
fn ticks_degraded_alike_commit_through_on_a_silent_voters_silence() {
    let mut case = unresolved_on_l_and_r();
    case.stalls.push(Stall {
        voter: 1,
        part: Part::Process,
        at_ms: 1_985,
        len: 100 * MS,
    });
    case.stalls.push(Stall {
        voter: 2,
        part: Part::Control,
        at_ms: 1_995,
        len: 60 * MS,
    });
    let o = safe(&case);
    assert!(o.through >= 2, "{o:?}");
}

// Q holds the entry in time and commits tick 100 with it; L and R hold
// it unresolved with equal digests. Q's reports to R are lost from
// 1900 ms on, so R alone holds Q silent. L hears Q and withholds, so R
// has no majority for Q's silence and withholds too. Counting its own
// view of Q's silence, R would commit tick 100 through without the entry.
#[test]
fn a_voter_cut_from_one_peers_reports_never_commits_through_on_its_own_view() {
    let mut case = unresolved_on_l_and_r();
    case.cuts = vec![Cut {
        from: 1,
        to: 2,
        at_ms: 1_900,
        len: 300 * MS,
    }];
    let o = safe(&case);
    assert_eq!(o.through, 0, "{o:?}");
    assert!(o.committed_by[1] > o.committed_by[2] + 2, "{o:?}");
}

// L 0, R 1, S 2, offsets 0. S's appends stall from 1939 ms, before e
// (A 2000 ms) is stored, and L's and R's reports to S are lost from then
// until 2032 ms, just after L and R committed tick 100 with e at 2030 ms.
// S keeps reporting, so neither holds it silent, and their first reports
// after the cut echo S's newest one. S passes the fence before its bound
// at 2040 ms. Only a listing of e, kept until S reports it committed,
// keeps S from committing tick 100 without it.
#[test]
fn an_entry_stays_listed_to_a_lagging_voter_past_the_tick_holding_it() {
    let mut case = Case::new(5);
    case.offsets = vec![0, 0, 0];
    case.every = 10_000 * MS;
    case.stamps = vec![(1_940, 2_000)];
    case.stalls = vec![Stall {
        voter: 2,
        part: Part::Control,
        at_ms: 1_939,
        len: 200 * MS,
    }];
    case.cuts = [0, 1]
        .map(|from| Cut {
            from,
            to: 2,
            at_ms: 1_939,
            len: 93 * MS,
        })
        .to_vec();
    case.run_ms = 2_300;
    let o = safe(&case);
    assert_eq!(o.explicit[2][0], Some(Held::Unresolved), "{o:?}");
}

// The leader stamped at 2000 ms but appends only at 2041 ms, after every
// deadline. R folds no report and stores no entry until 2100 ms, so it
// commits ticks 101 and 102 without the entry; the others learn it past
// its deadline and withhold, never committing those ticks with it.
#[test]
fn an_entry_learned_after_its_deadline_is_never_applied() {
    let mut case = Case::new(2);
    case.offsets = vec![0, 0, 0];
    case.every = 10_000 * MS;
    case.stamps = vec![(2_041, 2_000)];
    case.stalls = [Part::Contact, Part::Control]
        .map(|part| Stall {
            voter: 2,
            part,
            at_ms: 2_040,
            len: 60 * MS,
        })
        .to_vec();
    case.run_ms = 2_300;
    let o = safe(&case);
    assert_eq!(o.explicit[0][0], Some(Held::Unresolved));
    assert_eq!(o.explicit[1][0], Some(Held::Unresolved));
}

// Offsets 0. Tick 14 is due at 310 ms and bound at 320 ms; voter 1's
// process stalls from 305 to 321 ms, shorter than w + D, so it passed the
// fence by then. It withholds the tick all the same.
#[test]
fn a_tick_decided_after_its_commit_bound_is_withheld() {
    let mut case = Case::new(3);
    case.offsets = vec![0, 0, 0];
    case.stalls = vec![Stall {
        voter: 1,
        part: Part::Process,
        at_ms: 305,
        len: 16 * MS,
    }];
    let o = safe(&case);
    assert_eq!(o.withheld_late, 1, "{o:?}");
}

// Five voters, offsets 0. Leader 0 stamps X at index 2 at 1000 ms, due
// to apply at 1200 ms, while 2, 3 and 4 take no appends; only 1 stores
// it. At 1030 ms 2, 3 and 4 elect 2. Its term opens with an entry at
// index 2, which overwrites X on 0 and commits, so 2, 3 and 4 commit tick
// 60 without X. 1 takes no appends from 1020 ms on and keeps X with a
// commit index below 2. Were X still listed by 0, with 0's commit index
// of 2, 1 would hold it in time and commit tick 60 with it.
#[test]
fn an_entry_a_new_term_overwrote_is_never_held_in_time() {
    let mut case = Case::new(4);
    case.voters = 5;
    case.offsets = vec![0; 5];
    case.every = 10_000 * MS;
    case.stamps = vec![(1_000, 1_200)];
    case.stalls = [(2, 990, 41), (3, 990, 41), (4, 990, 41), (1, 1_020, 2_000)]
        .map(|(voter, at_ms, len)| Stall {
            voter,
            part: Part::Control,
            at_ms,
            len: len * MS,
        })
        .to_vec();
    case.elect = Some(Elect {
        at_ms: 1_030,
        voters: vec![2, 3, 4],
    });
    case.run_ms = 1_400;
    let o = safe(&case);
    assert_eq!(o.explicit[1][0], Some(Held::Unresolved), "{o:?}");
}

#[test]
fn a_raise_of_w_withholds_no_tick() {
    for seed in 0..4 {
        let mut case = Case::new(seed);
        case.extra_ticks = 0;
        case.raises = vec![Raise {
            at_ms: 500,
            to: Timing {
                w: 12 * MS,
                ..case.timing
            },
        }];
        let o = safe(&case);
        assert_eq!((o.withheld_late, o.unresolved), (0, 0), "{o:?}");
    }
}

// Ticks of 10 ms. w rises from 8 to 44 ms at 480 ms, and a command logged
// after the raise applies at 470 ms. 0's and 1's clocks are 5.4 ms behind
// 2's. 1's log stalls until shortly before the command's deadline, so its
// reports to 2 do not list it. 2 hears neither the leader nor its log, and
// goes deaf before 1's log runs on. It withholds the ticks before the raise
// and is named the baseline about where it applies: it passes the fence of
// the tick there by the wide w. Were 0 and 1 to judge the command by the
// narrow w alone, they would commit that tick with it.
#[test]
fn a_command_logged_after_a_raise_and_applying_before_it_splits_no_tick() {
    let mut split = vec![];
    let mut deaf_committed = 0;
    for seed in 0..60 {
        let mut r = Rng::new(seed);
        let mut case = Case::new(seed);
        case.rate = Rate::new(100, 1).unwrap();
        case.lead_ticks = 8;
        case.every = 10_000 * MS;
        case.run_ms = 700;
        let off = 2_700_000;
        case.offsets = vec![-off, -off, off];
        case.name = Some(Name {
            at_ms: r.range(388, 396),
            first: 2,
        });
        case.raises = vec![Raise {
            at_ms: 398,
            to: Timing {
                w: 44 * MS,
                ..case.timing
            },
        }];
        case.stamps = vec![(406, 470)];
        case.cuts = [(0, 2), (2, 0)]
            .map(|(from, to)| Cut {
                from,
                to,
                at_ms: 404,
                len: 150 * MS,
            })
            .to_vec();
        let resumed = r.range(447, 454);
        let deaf = resumed - r.range(0, 2);
        case.stalls = [
            (1, Part::Control, 404, resumed),
            (2, Part::Control, 404, 560),
            (2, Part::Contact, deaf, 560),
        ]
        .map(|(voter, part, at_ms, until)| Stall {
            voter,
            part,
            at_ms,
            len: (until - at_ms) * MS,
        })
        .to_vec();
        let o = run(&case);
        let by = o.committers.get(&48);
        deaf_committed += u64::from(by.is_some_and(|c| c.contains(&2)));
        if !o.conflicts.is_empty() {
            split.push((seed, o.conflicts));
        }
    }
    assert!(split.is_empty(), "{} split: {split:?}", split.len());
    assert!(deaf_committed > 0, "2 commits the tick in no run");
}

// The same beside a witness, w rising in one step, or falling and rising
// again before a change applies. The witness's log stalls until shortly
// before the command's deadline, so its reports to 1 do not list it. 1
// hears neither the leader nor its log, and passes the fence by the widest
// w. Were 0 to judge the command by a narrower one, it would commit the tick
// with it.
#[test]
fn a_command_logged_after_raises_beside_a_witness_splits_no_tick() {
    let steps: [&[(u64, u64)]; 2] = [&[(400, 44)], &[(386, 44), (396, 20), (401, 44)]];
    for steps in steps {
        let mut split = vec![];
        let mut deaf_committed = false;
        for seed in 0..100 {
            let mut r = Rng::new(seed);
            let mut case = Case::new(seed);
            case.witness = true;
            case.rate = Rate::new(100, 1).unwrap();
            case.lead_ticks = 8;
            case.every = 10_000 * MS;
            case.run_ms = 700;
            let off = 2_700_000;
            case.offsets = vec![-off, off, -off];
            case.name = Some(Name {
                at_ms: r.range(364, 404),
                first: 1,
            });
            let to = |w| Timing {
                w: w * MS,
                ..case.timing
            };
            let raises = steps.iter().map(|&(at_ms, w)| Raise { at_ms, to: to(w) });
            case.raises = raises.collect();
            let apply = r.range(454, 486);
            case.stamps = vec![(408, apply)];
            case.cuts = [(0, 1), (1, 0)]
                .map(|(from, to)| Cut {
                    from,
                    to,
                    at_ms: 406,
                    len: 150 * MS,
                })
                .to_vec();
            let resumed = apply - r.range(10, 30);
            let deaf = resumed - r.range(0, 2);
            case.stalls = [
                (2, Part::Control, 406, resumed),
                (1, Part::Control, 406, 560),
                (1, Part::Contact, deaf, 560),
            ]
            .map(|(voter, part, at_ms, until)| Stall {
                voter,
                part,
                at_ms,
                len: (until - at_ms) * MS,
            })
            .to_vec();
            let o = run(&case);
            let by = |i| o.committers.get(&i).is_some_and(|c| c.contains(&1));
            deaf_committed |= (45..52).any(by);
            if !o.conflicts.is_empty() {
                split.push(seed);
            }
        }
        assert!(split.is_empty(), "{steps:?}: seeds {split:?} split");
        assert!(deaf_committed, "{steps:?}: 1 commits the tick in no run");
    }
}

// A voter whose clock is off by more than the set's g stays starting
// until the raise to its g applies, then commits.
#[test]
fn a_raise_of_g_lets_the_voter_that_required_it_commit() {
    for (seed, offset) in [(0, 6 * MS as i64), (1, -6 * MS as i64)] {
        let mut case = Case::new(seed);
        case.timing.g = MS;
        case.offsets = vec![0, 0, offset];
        case.extra_ticks = 0;
        case.raises = vec![Raise {
            at_ms: 500,
            to: Timing {
                g: 7 * MS,
                ..case.timing
            },
        }];
        let o = safe(&case);
        assert!(
            o.committed_by[2] > 50 && o.committed_by[2] < o.committed_by[0],
            "{o:?}"
        );
    }
}

#[test]
fn a_witness_counts_in_the_fence_of_two_engines() {
    for seed in 0..4 {
        let mut case = Case::new(seed);
        case.witness = true;
        case.offsets = vec![0, 2 * MS as i64, -2 * MS as i64];
        let o = safe(&case);
        assert_eq!(o.withheld_late, 0, "{o:?}");
        // One engine cut off from the other and the witness withholds.
        case.stalls = vec![Stall {
            voter: 1,
            part: Part::Contact,
            at_ms: 300,
            len: 500 * MS,
        }];
        let o = safe(&case);
        assert!(
            o.withheld_late > 0 && o.committed_by[0] > o.committed_by[1],
            "{o:?}"
        );
    }
}

// 1 takes no append from before the entry is stamped until past the ticks
// it applies to, while 0 and 2 commit it and report it committed to 1
// well before its deadline. 1's log never committed it, so its reducer
// leaves it out: 1 withholds those ticks.
#[test]
fn a_commit_known_from_reports_alone_is_never_held_in_time() {
    let mut case = Case::new(5);
    case.offsets = vec![0; 3];
    case.every = 10_000 * MS;
    case.stamps = vec![(1_000, 1_100)];
    case.stalls = vec![Stall {
        voter: 1,
        part: Part::Control,
        at_ms: 990,
        len: 210 * MS,
    }];
    case.run_ms = 1_400;
    let o = safe(&case);
    assert_eq!(o.explicit[1][0], Some(Held::Unresolved), "{o:?}");
    assert!(o.committed_by[1] < o.committed_by[2], "{o:?}");
}

// An engine measures a w that leaves less of a video tick than an engine
// needs to look at it in its hold, or none. Entered as measured, the engines
// that look at their ticks every 600 us would withhold them as late for as
// long as it is in force. The leader enters the longest w that keeps the
// least hold, and the set stays on air.
#[test]
fn a_window_measured_up_to_a_tick_and_past_it_keeps_the_set_on_air() {
    use mfdk_replica::observe::{Floors, Requirement, Timings, derive};
    for rate in [(25, 1), (50, 1), (60_000, 1_001), (120, 1)] {
        let mut case = Case::new(1);
        case.rate = mfdk_time::Rate::new(rate.0, rate.1).unwrap();
        case.look = 600_000;
        let tau = case.tau();
        case.lead_ticks = (60 * MS).div_ceil(tau);
        case.offsets = vec![0; 3];
        let floor = Requirement {
            w: mfdk_time::starting_window(tau, false),
            g: 6 * MS,
            m: case.timing.m,
        };
        case.timing = derive(floor, tau, true).unwrap();
        for w in [tau - 50_000, tau, tau + 4 * MS] {
            let measured = Requirement { w, ..floor };
            let mut timings = Timings::new(floor, tau, true, 1, 50 * MS);
            let required = [(1, floor), (2, measured), (3, floor)];
            let seen =
                timings.observe(Some(case.timing), &required, Floors::default(), |_| true, 0);
            assert!(seen.capped, "{rate:?}, {w}");
            case.raises = (seen.to.into_iter())
                .map(|to| Raise { at_ms: 500, to })
                .collect();
            let o = safe(&case);
            assert!(o.gap_ms <= 100, "{rate:?}, {w}: {o:?}");
            assert_eq!(o.withheld_late, 0, "{rate:?}, {w}: {o:?}");
        }
    }
}

// At depth 1 a tick computes within its hold. A w raised as far as the
// compute alone lets it leaves the compute and nothing to decide in: every
// tick is withheld as late. The least hold beside the compute keeps the set
// on air.
#[test]
fn a_raised_window_leaves_time_to_decide_after_the_compute() {
    use mfdk_replica::observe::{Floors, Requirement, Timings, derive};
    for rate in [(24, 1), (25, 1), (50, 1), (60_000, 1_001), (60, 1)] {
        for compute in [2 * MS, 4 * MS, 6 * MS] {
            let mut case = Case::new(1);
            case.rate = Rate::new(rate.0, rate.1).unwrap();
            (case.look, case.compute) = (600_000, compute);
            let tau = case.tau();
            case.lead_ticks = (60 * MS).div_ceil(tau);
            case.offsets = vec![0; 3];
            let floor = Requirement {
                w: mfdk_time::starting_window(tau, false),
                g: 6 * MS,
                m: case.timing.m,
            };
            case.timing = derive(floor, tau, true).unwrap();
            let measured = Requirement { w: tau, ..floor };
            let mut timings =
                Timings::new(floor, tau, true, 1, 50 * MS).beside(compute + mfdk_time::MIN_HOLD_NS);
            let seen = timings.observe(
                Some(case.timing),
                &[(2, measured)],
                Floors::default(),
                |_| true,
                0,
            );
            let to = seen.to.unwrap();
            assert!(to.d >= compute + mfdk_time::MIN_HOLD_NS, "{rate:?}: {to:?}");
            case.raises = vec![Raise { at_ms: 500, to }];
            let o = safe(&case);
            assert_eq!(o.withheld_late, 0, "{rate:?}, {compute}: {o:?}");
        }
    }
}
