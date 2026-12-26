//! A class-3 voter that installed a snapshot takes a donor's core, replays
//! the ticks since and commits again. Without the core, replaying too
//! slowly for its inputs' history, or with its own snapshots coming due
//! more often than one attempt lasts, it never does.

use mfdk_sim::{Case, Class3, Install, MS, Outcome, run};

const JOIN: Class3 = Class3 {
    core: true,
    prepared: 30 * MS,
    speed: (3, 1),
    history: 1_000 * MS,
    snapshots: None,
};

fn case(seed: u64, class3: Class3) -> Case {
    let mut case = Case::new(seed);
    case.install = Some(Install {
        voter: 2,
        at_ms: 600,
        len: 40 * MS,
        donor: None,
    });
    case.class3 = Some(class3);
    case
}

/// The joiner commits every tick from the hand-off to the end of the run
/// but the few its first unit compared takes.
fn commits_from_the_handoff(out: &Outcome, case: &Case) {
    let at = out.handoff_ms.expect("handed off");
    let left = (case.run_ms - at) * MS / case.tau();
    assert!(left > 3, "handed off {left} ticks before the end: {out:?}");
    assert!(out.after_install + 3 >= left, "{left} ticks left: {out:?}");
}

// The snapshot holds no signal state. Restarted from none, the voter's
// units never equal the committers', so it stays in shadow. With the
// core it replays at three times real time, hands off and commits again.
#[test]
fn a_class3_voter_commits_again_after_its_core_and_replay() {
    for seed in [0, 3] {
        let without = run(&case(
            seed,
            Class3 {
                core: false,
                ..JOIN
            },
        ));
        assert!(without.conflicts.is_empty(), "seed {seed}: {without:?}");
        assert_eq!(without.after_install, 0, "seed {seed}: {without:?}");
        let joins = case(seed, JOIN);
        let with = run(&joins);
        assert!(with.conflicts.is_empty(), "seed {seed}: {with:?}");
        assert_eq!((with.too_slow, with.handoffs), (0, 1), "seed {seed}");
        commits_from_the_handoff(&with, &joins);
    }
}

// The core arrives 60 ms after the request, past the 40 ms install, so
// the replay starts 70 to 90 ms behind. At 1.25 times real time it
// catches that up in four times as long, past a history of 100 ms:
// judged too slow, the voter retries after 1 s and does not commit again
// within the run. With a history of 600 ms the same replay hands off
// while the voter decides each tick as it comes due, and it commits again
// once the committers' reports of its first unit arrive.
#[test]
fn a_replay_too_slow_for_its_history_retries_and_does_not_commit() {
    let slow = Class3 {
        prepared: 60 * MS,
        speed: (5, 4),
        history: 100 * MS,
        ..JOIN
    };
    let out = run(&case(0, slow));
    assert!(out.conflicts.is_empty(), "{out:?}");
    assert!(out.too_slow >= 1, "{out:?}");
    assert_eq!((out.handoffs, out.after_install), (0, 0), "{out:?}");
    let joins = case(
        0,
        Class3 {
            history: 600 * MS,
            ..slow
        },
    );
    let out = run(&joins);
    assert_eq!((out.too_slow, out.handoffs), (0, 1), "{out:?}");
    assert!(out.conflicts.is_empty(), "{out:?}");
    commits_from_the_handoff(&out, &joins);
}

// The joiner's own snapshots come due every 400 ms, shorter than the 1 s
// backoff, and the first cuts the attempt from 600 ms short at 800 ms.
// The next attempt seeds as soon as that snapshot is saved, so it has the
// whole period to catch up in, and hands off at about 1 s, then commits
// again. Waiting out the backoff instead, it would seed again at 1.8 s
// and not hand off within the run.
#[test]
fn a_snapshot_period_shorter_than_the_backoff_still_lets_the_join_complete() {
    let joins = case(0, CUT);
    let out = run(&joins);
    assert_eq!((out.cut, out.too_slow, out.handoffs), (1, 0, 1), "{out:?}");
    assert!(out.conflicts.is_empty(), "{out:?}");
    commits_from_the_handoff(&out, &joins);
}

// Every 200 ms, shorter than one attempt, each attempt is cut short and
// none hands off. Once the run of them outlasts the 600 ms history, at
// the fourth, the joiner reports replay_too_slow, as for a replay that
// cannot catch up, and backs off 1 s before its next attempt, so its
// donor copies no core for the rest of the run.
#[test]
fn snapshots_due_more_often_than_an_attempt_lasts_report_replay_too_slow() {
    let out = run(&case(
        0,
        Class3 {
            snapshots: Some(200 * MS),
            ..CUT
        },
    ));
    assert!(out.conflicts.is_empty(), "{out:?}");
    assert_eq!(out.handoffs, 0, "{out:?}");
    assert_eq!((out.cut, out.too_slow), (4, 1), "{out:?}");
}

const CUT: Class3 = Class3 {
    prepared: 150 * MS,
    history: 600 * MS,
    snapshots: Some(400 * MS),
    ..JOIN
};
