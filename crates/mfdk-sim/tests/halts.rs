//! `process` faults on one tick no command falls on, so a voter it faults at
//! processes no tick until the next command applies. Where it faults at every
//! voter, the leader stamps that command from an estimate no processed tick
//! feeds.

use mfdk_sim::{Case, Class3, MS, Part, Stall, run};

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

/// One voter halts for good, and the next one stands still for a moment later
/// on, too long to decide a tick in time. It writes again soon, with a state
/// and without, and beside a witness, where nobody else writes.
#[test]
fn a_voter_late_once_beside_a_halted_one_writes_again() {
    for seed in 0..64 {
        for (witness, carries) in [(false, false), (false, true), (true, false), (true, true)] {
            let halted = seed as usize % if witness { 2 } else { 3 };
            let late = (halted + 1) % if witness { 2 } else { 3 };
            let case = Case {
                witness,
                halts_ms: Some(HALTS),
                halts_alone: Some(halted),
                every: 60_000 * MS,
                run_ms: 4_000,
                stalls: vec![Stall {
                    voter: late,
                    part: Part::Decide,
                    at_ms: 1_000 + seed % 40,
                    len: 60 * MS,
                }],
                class3: carries.then_some(Class3 {
                    core: true,
                    prepared: 30 * MS,
                    speed: (3, 1),
                    history: 1_000 * MS,
                    snapshots: None,
                }),
                ..Case::new(seed)
            };
            let out = run(&case);
            let what = format!("seed {seed}, witness {witness}, state {carries}");
            assert!(out.conflicts.is_empty(), "{what}: {:?}", out.conflicts);
            let last = out.last_ms[late].unwrap_or(0);
            assert!(last > 3_800, "{what}: last wrote at {last} ms");
        }
    }
}
