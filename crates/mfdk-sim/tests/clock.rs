//! The clock guard: a voter whose clock is not within g of a majority, by
//! the contact core's own estimate, withholds while the others commit.

use mfdk_sim::{Case, MS, run};

// One voter's clock 20 ms off: it never verifies, so it withholds every
// tick, and the two within g of each other commit every one.
#[test]
fn a_voter_off_by_more_than_g_withholds_and_the_others_commit() {
    for seed in 0..3 {
        let mut case = Case::new(seed);
        case.verify_clocks = true;
        case.offsets = vec![0, 0, 20 * MS as i64];
        let o = run(&case);
        assert!(o.conflicts.is_empty(), "{o:?}");
        assert_eq!(o.committed_by[2], 0, "{o:?}");
        assert!(o.committed_by[..2].iter().all(|&n| n >= 95), "{o:?}");
    }
}

// Offsets of g from a middle voter, with the delay of every exchange on
// top: no two clocks lie within g by the estimate, so nobody commits,
// where taking each offset from true time commits throughout.
#[test]
fn offsets_at_g_with_a_delay_on_top_verify_nobody() {
    let g = Case::new(0).timing.g as i64;
    let mut case = Case::new(1);
    case.offsets = vec![0, g, -g];
    case.verify_clocks = true;
    let o = run(&case);
    assert!(o.conflicts.is_empty(), "{o:?}");
    assert_eq!(o.committed, 0, "{o:?}");
    case.verify_clocks = false;
    assert!(run(&case).committed > 0);
}
