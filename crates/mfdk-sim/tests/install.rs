//! A voter that lacks entry bodies for good installs the leader's snapshot
//! and commits again, never with different content.

use mfdk_sim::{Case, Install, MS, Part, Stall, run};
use mfdk_time::Rate;

// Voter 2 stores no entry from 300 to 400 ms, so its state lacks entries
// the others applied: it withholds every later tick, and its units
// differ from the committers'. Installed at 600 ms, it takes 40 ms, then
// commits again from the leader's state; a voter whose units differed
// diverged, and the install ends that.
#[test]
fn a_voter_lacking_entries_commits_again_once_it_installed_a_snapshot() {
    for seed in [0, 3] {
        let mut case = Case::new(seed);
        case.stalls = vec![Stall {
            voter: 2,
            part: Part::Control,
            at_ms: 300,
            len: 100 * MS,
        }];
        let without = run(&case);
        assert!(without.conflicts.is_empty(), "seed {seed}: {without:?}");
        assert!(without.committed_by[2] < 20, "seed {seed}: {without:?}");
        case.install = Some(Install {
            voter: 2,
            at_ms: 600,
            len: 40 * MS,
            donor: None,
        });
        let with = run(&case);
        assert!(with.conflicts.is_empty(), "seed {seed}: {with:?}");
        // 70 ticks from 600 ms, two of them installing.
        let after = with.committed_by[2] - without.committed_by[2];
        assert!(after >= 65, "seed {seed}: {with:?}");
    }
}

// Voter 2 keeps pace with the others and installs at 600 ms. Back in
// shadow, it decides each tick as it comes due, before the committers'
// reports of that tick arrive; their reports end its shadow on the first
// unit equal to theirs, however short or long the install, and it
// commits again with their content.
#[test]
fn an_installed_voter_in_step_with_the_others_leaves_shadow() {
    for len in [1, 10, 50] {
        for seed in [0, 3] {
            let mut case = Case::new(seed);
            case.install = Some(Install {
                voter: 2,
                at_ms: 600,
                len: len * MS,
                donor: None,
            });
            let out = run(&case);
            assert!(out.conflicts.is_empty(), "{len} ms, seed {seed}: {out:?}");
            // 70 ticks from 600 ms; the install and the first unit
            // compared take a few.
            let missed = len.div_ceil(20) + 3;
            assert!(
                out.after_install >= 70 - missed,
                "{len} ms, seed {seed}: {out:?}"
            );
        }
    }
}

// Voter 2 installs at 606 ms while voter 1 stores each entry but learns no
// commit from 604 to 616 ms. A tick comes due at 610 ms: voter 2 cannot list
// the entries voter 1 has not reported committed, but voter 1 stores them
// all, so it commits as many ticks as without the install.
#[test]
fn an_install_beside_a_voter_that_lags_a_commit_withholds_none_of_its_ticks() {
    for seed in 0..8 {
        let mut case = Case::new(seed);
        case.offsets = vec![0; 3];
        case.stalls = vec![Stall {
            voter: 1,
            part: Part::Commit,
            at_ms: 604,
            len: 12 * MS,
        }];
        let without = run(&case);
        case.install = Some(Install {
            voter: 2,
            at_ms: 606,
            len: 10 * MS,
            donor: None,
        });
        let with = run(&case);
        assert!(without.conflicts.is_empty(), "seed {seed}: {without:?}");
        assert!(with.conflicts.is_empty(), "seed {seed}: {with:?}");
        assert_eq!(
            with.committed_by[1], without.committed_by[1],
            "seed {seed}: {with:?}"
        );
    }
}

// Voter 1 is silent and the leader learns no commit for 200 ms, so it holds
// its ticks degraded. Voter 2 commits meanwhile, then installs the leader's
// snapshot, whose next tick can lie before the last one voter 2 committed:
// that one is due at 770 ms, and no report of the commit is out yet at 772.
// The reports that follow still say so, and the leader withholds the tick.
#[test]
fn an_install_from_a_donor_behind_takes_back_no_committed_tick() {
    for seed in 0..60 {
        let mut case = Case::new(seed);
        case.rate = Rate::new(25, 1).unwrap();
        case.offsets = vec![0; 3];
        (case.lead_ticks, case.extra_ticks) = (1, 1);
        case.delay = (100_000, 11 * MS);
        case.stalls = vec![
            Stall {
                voter: 0,
                part: Part::Commit,
                at_ms: 572,
                len: 200 * MS,
            },
            Stall {
                voter: 1,
                part: Part::Process,
                at_ms: 572,
                len: 400 * MS,
            },
        ];
        case.install = Some(Install {
            voter: 2,
            at_ms: 772,
            len: MS,
            donor: None,
        });
        let out = run(&case);
        assert!(out.conflicts.is_empty(), "seed {seed}: {out:?}");
    }
}
