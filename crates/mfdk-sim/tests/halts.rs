//! `process` faults at every voter on one tick no command falls on, so no
//! voter processes a tick until the next command applies. The leader stamps
//! that command from an estimate no processed tick feeds.

use mfdk_sim::{Case, MS, run};

/// When the fault halts every voter, in ms after the start.
const HALTS: u64 = 300;

#[test]
fn a_command_ends_a_halt_every_voter_shares() {
    let mut longest = 0;
    for seed in 0..64 {
        let case = Case {
            halts_ms: Some(HALTS),
            every: 1_500 * MS,
            run_ms: 6_000,
            ..Case::new(seed)
        };
        let out = run(&case);
        assert!(out.conflicts.is_empty(), "seed {seed}: {:?}", out.conflicts);
        assert_eq!(out.diverged, 0, "seed {seed}");
        for (v, last) in out.last_ms.iter().enumerate() {
            let last = last.unwrap_or(0);
            assert!(
                last > 5_000,
                "seed {seed}: voter {v} last wrote at {last} ms"
            );
        }
        longest = longest.max(out.gap_ms);
    }
    assert!(
        longest > 1_000,
        "no halt outlasted the lead cap: {longest} ms"
    );
}
