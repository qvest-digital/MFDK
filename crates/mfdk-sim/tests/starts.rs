//! The only engine that writes misses a tick while another one starts: that
//! one is in contact, so it is not silent, and gives no evidence. And how
//! long a run was silent.

use mfdk_sim::{Case, Class3, Input, MS, Part, Stall, run};
use mfdk_time::Rate;

// The leader decides one tick late, at 1000 ms, while engine 1 starts, up to
// the end of the run. A naming brings the leader back, at ticks shorter than
// the hold as well, where those before the naming queue up.
#[test]
fn a_late_tick_beside_an_engine_that_starts_ends_in_a_naming() {
    for (tau, part, witness, state) in [1, 2, 5, 20]
        .into_iter()
        .flat_map(|t| [(t, Part::Start), (t, Part::Replay)])
        .flat_map(|(t, p)| [(t, p, true), (t, p, false)])
        .flat_map(|(t, p, w)| [(t, p, w, true), (t, p, w, false)])
    {
        let mut case = Case::new(1);
        case.rate = Rate::new(1000 / tau as i64, 1).unwrap();
        case.offsets = vec![0, MS as i64, -(MS as i64)];
        case.lead_ticks = case.timing.lead_min().div_ceil(case.tau()) + 1;
        case.every = 1_000_000 * MS;
        case.witness = witness;
        case.run_ms = 5_000;
        if state {
            case.resync_ms = Some(300);
            case.class3 = Some(Class3 {
                core: true,
                prepared: 30 * MS,
                speed: (3, 1),
                history: 1_000 * MS,
                snapshots: None,
            });
        }
        case.input = Some(Input {
            block: (tau != 20).then_some(48 * tau),
            missed: vec![],
            suspect: vec![],
            wrong: vec![],
            crashes: if witness { vec![] } else { vec![(2, 300)] },
            ..Input::default()
        });
        let stall = |voter, part, at_ms, ms| Stall {
            voter,
            part,
            at_ms,
            len: ms * MS,
        };
        case.stalls = vec![
            stall(1, part, 600, 10_000),
            stall(0, Part::Decide, 1_000, 12 + tau),
        ];
        let o = run(&case);
        let what = format!("tick {tau} ms, {part:?}, witness {witness}, state {state}");
        assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts);
        assert!(o.withheld_late > 0, "{what}: no tick was late");
        assert!(o.gap_ms < 2_500, "{what}: silent for {} ms", o.gap_ms);
    }
}

// No engine commits for 40 ms, and the ticks held back are then committed at
// once. The run was silent for that long.
#[test]
fn ticks_held_back_and_committed_together_count_as_silence() {
    for tau in [1, 5, 20] {
        let mut case = Case::new(1);
        case.rate = Rate::new(1000 / tau, 1).unwrap();
        case.lead_ticks = case.timing.lead_min().div_ceil(case.tau()) + 1;
        case.every = 1_000_000 * MS;
        case.run_ms = 2_000;
        let stall = |voter| Stall {
            voter,
            part: Part::Decide,
            at_ms: 1_000,
            len: 40 * MS,
        };
        case.stalls = (0..3).map(stall).collect();
        let o = run(&case);
        assert!(o.conflicts.is_empty(), "tick {tau} ms: {:?}", o.conflicts);
        assert!((40..60).contains(&o.gap_ms), "tick {tau} ms: {}", o.gap_ms);
    }
}
