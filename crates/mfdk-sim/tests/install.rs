//! A voter that lacks entry bodies for good installs the leader's snapshot
//! and commits again, never with different content.

use mfdk_sim::{Case, Install, MS, Part, Stall, run};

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
        assert!(without.committed_by[2] < 20, "seed {seed}: {without:?}");
        case.install = Some(Install {
            voter: 2,
            at_ms: 600,
            len: 40 * MS,
        });
        let with = run(&case);
        assert!(with.conflicts.is_empty(), "seed {seed}: {with:?}");
        // 70 ticks from 600 ms, two of them installing.
        let after = with.committed_by[2] - without.committed_by[2];
        assert!(after >= 65, "seed {seed}: {with:?}");
    }
}
