//! The live reducer: commands reach the params a tick reads from their
//! apply point on, in apply order, from a restored state, with a late
//! one held until the leader decides it; and on a running set, from the
//! log to each engine's params.

mod common;

use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::function::{
    Cmd, Config, Counter, DERIVE, REDUCE, REORDER, RETAKE, commands, commit, defaults, derives,
    enable, entry, timeline,
};
use common::logged::{Logged, logged};
use common::{
    Lane, MS, STUCK, Set, TIMING, again, all_commit, decide_after, decide_from, fences, formed,
    keyed, start_set, with_witness,
};
use mfdk_describe::describe::{Domain, Fill};
use mfdk_describe::tick::InputState;
use mfdk_describe::tick::Outcome;
use mfdk_mxl::flow::Format;
use mfdk_replica::admission::Admitted;
use mfdk_replica::baseline::Splice;
use mfdk_replica::contact::Contact;
use mfdk_replica::decide::Stage;
use mfdk_replica::entry::{Body, CANCEL, CommandId, Entry, Verdict, Void};
use mfdk_replica::exchange::tai_now;
use mfdk_replica::join::Failed;
use mfdk_replica::leader::Passes;
use mfdk_replica::report::Role;
use mfdk_replica::restart::Cause;
use mfdk_replica::state::State;
use mfdk_replica::store::Change;
use mfdk_replica::timeline::{Commands, Reduced, Slot};
use mfdk_rt::fault::Armed;
use mfdk_rt::host::Class3;
use mfdk_rt::lane::{Fence, Held, InputSpec};
use mfdk_rt::params::{Take, Taker, W_ARM_NS, feed};
use mfdk_rt::schedule::{Profile, Schedule, Times, Timing};
use mfdk_rt::{donor, handoff};
use mfdk_runtime::catch::Catch;
use mfdk_runtime::class3::{self, Reducing};
use mfdk_runtime::inputs::{Fit, InputChanges};
use mfdk_runtime::reducer::{self, Reducer, Reduction};
use mfdk_runtime::replica::Replica;
use mfdk_time::{Harness, IndexMath, Rate};
use openraft::{CommittedLeaderId, LogId};
use serde_json::{Value, json};

const CONFIG: Config = Config { level: 0 };

fn rate() -> Rate {
    Rate::new(50, 1).unwrap()
}

/// The start of tick `k`.
fn t(k: u64) -> u64 {
    Harness.time_of(rate(), k)
}

fn reducer(c: &Mutex<Commands>) -> (Reducer<'static, Counter>, Taker<u64>) {
    let (feeder, taker) = feed();
    let at = (1 << 20, Domain::new("tick"), rate(), 1);
    let r = Reducer::new(
        &c.lock().unwrap(),
        &CONFIG,
        at,
        &Harness,
        (feeder, mfdk_rt::ring::ring(1).0),
    )
    .unwrap();
    (r, taker)
}

/// Reduces ticks `ticks` with the entries `held` names held back, and
/// returns the params the tick thread takes for each, `None` for a tick
/// halted.
fn run(
    r: &mut Reducer<'_, Counter>,
    rx: &mut Taker<u64>,
    c: &Mutex<Commands>,
    ticks: std::ops::Range<u64>,
    held: impl Fn(u64) -> bool,
) -> Vec<Option<u64>> {
    ticks
        .map(|k| {
            r.step(c, k, t(k), &held, None).unwrap();
            assert!(r.push(k, t(k), t(k)));
            match rx.take(k) {
                Take::Params(p) => Some(*p),
                Take::Halted => None,
                Take::Uncovered => panic!("tick {k} not covered"),
            }
        })
        .collect()
}

/// A timeline holding `entries` from log index 2 on, every command
/// enabled.
fn holding(entries: &[Entry]) -> Mutex<Commands> {
    let mut c = timeline();
    commit(&mut c, 1, &enable());
    for (i, e) in (2..).zip(entries) {
        commit(&mut c, i, e);
    }
    Mutex::new(c)
}

// A command at tick 5's start changes the params from tick 5 on; ticks
// before it run with the params of the state before it.
#[test]
fn a_command_changes_the_params_from_its_apply_point_on() {
    let c = holding(&[commands(0, 1, &[(Cmd::Set { to: 7 }, t(5))])]);
    let (mut r, mut rx) = reducer(&c);
    let params = run(&mut r, &mut rx, &c, 0..8, |_| false);
    assert_eq!(params, [0, 0, 0, 0, 0, 7, 7, 7].map(Some));
}

// Commands due in one step apply by apply point, then log position, then
// position in the entry, whatever order the log holds them in. Tick 4
// takes the set at tick 4 and the add at tick 3 logged after it: the add
// applies first. At tick 6 the add of the entry logged first applies
// first, then the set and the add of the next entry in their order.
#[test]
fn commands_apply_in_apply_order_not_log_order() {
    let c = holding(&[
        commands(0, 1, &[(Cmd::Set { to: 10 }, t(4))]),
        commands(0, 1, &[(Cmd::Add { by: 1 }, t(3))]),
        commands(0, 1, &[(Cmd::Add { by: 2 }, t(6))]),
        commands(
            0,
            1,
            &[(Cmd::Set { to: 3 }, t(6)), (Cmd::Add { by: 4 }, t(6))],
        ),
    ]);
    let (mut r, mut rx) = reducer(&c);
    let params = run(&mut r, &mut rx, &c, 4..7, |_| false);
    assert_eq!(params, [10, 10, 7].map(Some));
}

// A replica restored from a snapshot starts from the state it recorded,
// and applies only the commands the snapshot still holds pending.
#[test]
fn the_live_state_starts_from_the_snapshot_product() {
    let two = [(Cmd::Set { to: 4 }, t(2)), (Cmd::Add { by: 1 }, t(6))];
    let c = holding(&[commands(0, 1, &two)]);
    let (mut r, mut rx) = reducer(&c);
    run(&mut r, &mut rx, &c, 0..4, |_| false);
    let mut restored = timeline();
    restored.decode(&c.lock().unwrap().encode()).unwrap();
    let restored = Mutex::new(restored);
    let (mut r, mut rx) = reducer(&restored);
    let params = run(&mut r, &mut rx, &restored, 4..8, |_| false);
    assert_eq!(params, [4, 4, 5, 5].map(Some));
}

// A state restored to an older tick boundary is reduced again one
// boundary at a time up to the tick the reducer reduces next, so a fault
// at a tick in between falls on the commands that tick applied alone: at
// tick 7 the add of 4, not the adds of ticks 5 and 6 as well.
#[test]
fn a_restored_state_is_reduced_again_one_tick_boundary_at_a_time() {
    let cmds = [
        (Cmd::Set { to: 1 }, t(2)),
        (Cmd::Add { by: 1 }, t(5)),
        (Cmd::Add { by: 2 }, t(6)),
        (Cmd::Add { by: 4 }, t(7)),
    ];
    let c = holding(&[commands(0, 1, &cmds)]);
    let (mut r, mut rx) = reducer(&c);
    run(&mut r, &mut rx, &c, 0..4, |_| false);
    let snapshot = c.lock().unwrap().encode();
    run(&mut r, &mut rx, &c, 4..6, |_| false);
    c.lock().unwrap().decode(&snapshot).unwrap();
    let params = run(&mut r, &mut rx, &c, 9..10, |_| false);
    assert_eq!(params, [Some(8)]);
    let mut c = c.lock().unwrap();
    c.halt(Stage::Process, t(7), None);
    let add = (t(7), 2, 3);
    assert_eq!(c.fault().unwrap().commands, Some((add, add)));
}

// A snapshot installed on a running engine replaces its live state: the
// reducer goes on from the installed state and the commands it holds
// pending, not from what it had reduced itself.
#[test]
fn an_install_resets_the_live_state_to_the_snapshot() {
    let c = holding(&[commands(0, 1, &[(Cmd::Set { to: 1 }, t(1))])]);
    let (mut r, mut rx) = reducer(&c);
    assert_eq!(
        run(&mut r, &mut rx, &c, 0..3, |_| false),
        [0, 1, 1].map(Some)
    );
    let donor = holding(&[commands(
        0,
        1,
        &[(Cmd::Set { to: 5 }, t(1)), (Cmd::Add { by: 1 }, t(4))],
    )]);
    let (mut d, mut drx) = reducer(&donor);
    run(&mut d, &mut drx, &donor, 0..3, |_| false);
    let snapshot = donor.lock().unwrap().encode();
    c.lock().unwrap().decode(&snapshot).unwrap();
    let params = run(&mut r, &mut rx, &c, 3..6, |_| false);
    assert_eq!(params, [5, 6, 6].map(Some));
}

// A state's `Default` can take long to construct. The reducer constructs
// it once, before its first tick, and a reset to an empty product copies
// it: constructed again there, it makes the ticks then due late.
#[test]
fn the_default_state_is_constructed_once() {
    let c = holding(&[]);
    let before = defaults();
    let (mut r, mut rx) = reducer(&c);
    assert_eq!(defaults() - before, 1, "constructed by the reducer");
    assert_eq!(run(&mut r, &mut rx, &c, 0..2, |_| false), [0, 0].map(Some));
    c.lock().unwrap().decode(&timeline().encode()).unwrap();
    assert_eq!(run(&mut r, &mut rx, &c, 2..4, |_| false), [0, 0].map(Some));
    assert_eq!(defaults() - before, 1, "constructed again at the reset");
}

// A first `derive` can take long too. The start derives the params of
// the loaded state before it reads the clock to choose the start tick,
// so the time a slow `derive` takes delays that tick, and the first
// tick's step pushes those params rather than derive them past the
// tick's start.
#[test]
fn the_start_derives_before_it_chooses_the_start_tick() {
    let c = holding(&[]);
    let (feeder, mut rx) = feed();
    let at = (1 << 20, Domain::new("tick"), rate(), 1);
    let timing = Timing {
        margin: 0,
        hold: 0,
        window: 0,
        compute: 0,
        jitter: 0,
    };
    let mut schedule =
        Schedule::new(Harness, rate(), 1, 1, false, Profile::Singleton, timing).unwrap();
    schedule.write_ahead(60 * MS).unwrap();
    schedule.set_margin(20 * MS).unwrap();
    let ring = (feeder, mfdk_rt::ring::ring(1).0);
    let before = derives();
    let at_clock = std::cell::Cell::new(None);
    let now = || {
        at_clock.set(Some(derives() - before));
        t(100)
    };
    let dir = tempfile::tempdir().unwrap();
    let (record, _) = mfdk_rt::fault::Record::open(&dir.path().join("fault")).unwrap();
    let (mut r, first) = Reducer::<Counter>::start(
        (&c.lock().unwrap(), &record, None),
        &CONFIG,
        at,
        &Harness,
        ring,
        (&schedule, 10 * MS),
        now,
    )
    .unwrap();
    assert_eq!(at_clock.get(), Some(1), "derives before the clock read");
    // With a 10 ms lead and 40 ms net advance, the first eligible
    // tick ends 60 ms after the clock read.
    assert_eq!(first, 102);
    assert_eq!(schedule.times(first).unwrap().due, t(101));
    let start = schedule.times(first).unwrap().start;
    r.step(&c, first, start, |_| false, None).unwrap();
    assert_eq!(derives() - before, 1, "the first step derived again");
    assert!(r.push(first, start, t(100)));
    assert!(matches!(rx.take(first), Take::Params(p) if *p == 0));
}

/// A reducer on `c` whose loaded state's params are prepared.
fn prepared(c: &Mutex<Commands>) -> (Reducer<'static, Counter>, Taker<u64>) {
    let (mut r, rx) = reducer(c);
    r.prepare();
    (r, rx)
}

// The prepared params are those of the state as loaded. A command the
// first tick applies changes that state, and so does one due before the
// first tick, which the first step replays one boundary at a time: either
// way the first tick gets the params derived again.
#[test]
fn a_command_drops_the_prepared_params() {
    let c = holding(&[commands(0, 1, &[(Cmd::Set { to: 4 }, t(0))])]);
    let (mut r, mut rx) = prepared(&c);
    assert_eq!(run(&mut r, &mut rx, &c, 0..2, |_| false), [4, 4].map(Some));
    let c = holding(&[commands(0, 1, &[(Cmd::Set { to: 4 }, t(1))])]);
    let (mut r, mut rx) = prepared(&c);
    assert_eq!(run(&mut r, &mut rx, &c, 3..5, |_| false), [4, 4].map(Some));
}

// A snapshot installed after the params were prepared replaces the state
// they were derived of: the first tick gets the installed state's params.
#[test]
fn an_install_drops_the_prepared_params() {
    let c = holding(&[]);
    let (mut r, mut rx) = prepared(&c);
    let donor = holding(&[commands(0, 1, &[(Cmd::Set { to: 5 }, t(1))])]);
    let (mut d, mut drx) = reducer(&donor);
    run(&mut d, &mut drx, &donor, 0..3, |_| false);
    let snapshot = donor.lock().unwrap().encode();
    c.lock().unwrap().decode(&snapshot).unwrap();
    assert_eq!(run(&mut r, &mut rx, &c, 3..5, |_| false), [5, 5].map(Some));
}

// A snapshot from a replica that reduced further than this one holds a
// state past the next ticks this one reduces. It cannot compute them: they
// get no params, never the installed state's, and the tick at the
// installed boundary and those after it run with the installed state.
#[test]
fn an_install_ahead_of_the_reducer_halts_the_ticks_before_it() {
    let c = holding(&[commands(0, 1, &[(Cmd::Set { to: 1 }, t(1))])]);
    let (mut r, mut rx) = reducer(&c);
    assert_eq!(
        run(&mut r, &mut rx, &c, 0..3, |_| false),
        [0, 1, 1].map(Some)
    );
    let donor = holding(&[commands(
        0,
        1,
        &[
            (Cmd::Set { to: 5 }, t(1)),
            (Cmd::Add { by: 1 }, t(4)),
            (Cmd::Add { by: 2 }, t(7)),
        ],
    )]);
    let (mut d, mut drx) = reducer(&donor);
    run(&mut d, &mut drx, &donor, 0..6, |_| false);
    let snapshot = donor.lock().unwrap().encode();
    c.lock().unwrap().decode(&snapshot).unwrap();
    assert_eq!(c.lock().unwrap().product().0, t(5));
    let params = run(&mut r, &mut rx, &c, 3..8, |_| false);
    assert_eq!(params, [None, None, Some(6), Some(6), Some(8)]);
}

// A snapshot installed while `reduce` runs replaces the state the
// reducer took the tick's commands from: nothing of that take is
// recorded, and the reducer loads the installed state and takes the tick
// again from it. The reducer's own state is 1 and the installed one 0, so
// the installed add gives 5 only on the installed state, 6 on its own.
#[test]
fn an_install_while_reduce_runs_makes_the_reducer_take_the_tick_again() {
    let c = holding(&[commands(
        0,
        1,
        &[(Cmd::Set { to: 1 }, t(0)), (Cmd::Park { at: 2 }, t(1))],
    )]);
    let (mut r, mut rx) = reducer(&c);
    let donor = holding(&[commands(0, 1, &[(Cmd::Add { by: 5 }, t(1))])]);
    let snapshot = donor.lock().unwrap().encode();
    let params = std::thread::scope(|s| {
        let open = RETAKE.opener();
        let stepped = s.spawn(|| run(&mut r, &mut rx, &c, 0..2, |_| false));
        wait("the reduce parks", || RETAKE.parked() >= 1);
        c.lock().unwrap().decode(&snapshot).unwrap();
        drop(open);
        stepped.join().unwrap()
    });
    assert_eq!(params, [Some(1), Some(5)]);
}

// The reducer reads the entries to hold back before it takes the tick's
// commands, and a whole install can complete in between: the timeline
// replaced, then the contact core told. The snapshot brings the set at
// tick 4 with an entry the read lacks. Held back by that read, it would
// apply after the add at tick 5 logged before it, and nothing would mark
// the state as another than the donor's.
#[test]
fn an_install_after_the_read_keeps_the_apply_order_of_the_log() {
    let entries = [
        commands(0, 1, &[(Cmd::Add { by: 1 }, t(5))]),
        commands(0, 1, &[(Cmd::Set { to: 5 }, t(4))]),
    ];
    let id = |index| LogId::new(CommittedLeaderId::new(1, 1), index);
    let donor = holding(&entries);
    let snapshot = donor.lock().unwrap().encode();
    let (mut d, mut drx) = reducer(&donor);
    let followed = run(&mut d, &mut drx, &donor, 0..8, |_| false);

    let c = holding(&entries[..1]);
    let timing = mfdk_replica::contact::Timing {
        w: 8 * MS,
        g: 6 * MS,
        ..TIMING
    };
    let mut contact = Contact::new(1, Role::Engine, timing);
    contact.committed(id(2), t(5), None, 0);
    let (mut r, mut rx) = reducer(&c);
    run(&mut r, &mut rx, &c, 0..5, |_| false);
    let read = contact.read(t(5));
    assert!((2..4).map(|i| read.holds_back(i)).eq([false, true]));
    c.lock().unwrap().install(&snapshot, Some(id(3))).unwrap();
    let observed = c.lock().unwrap().observed().clone();
    contact.follow(Change::Installed(id(3)), t(5) - timing.guard());
    contact.restore(&observed);
    assert!(contact.outdated(t(5)) && !contact.outdated(t(6)));
    let mut params = run(&mut r, &mut rx, &c, 5..6, |i| read.holds_back(i));
    for k in 6..8 {
        let read = contact.read(t(k));
        params.extend(run(&mut r, &mut rx, &c, k..k + 1, |i| read.holds_back(i)));
    }
    assert!(!c.lock().unwrap().diverged() && !contact.diverged());
    assert_eq!(params, followed[5..]);
}

// The same with the install while `reduce` runs: the tick is taken again
// with what was read before it.
#[test]
fn an_install_while_reduce_runs_keeps_the_apply_order_of_the_log() {
    let entries = [
        commands(
            0,
            1,
            &[(Cmd::Park { at: 7 }, t(5)), (Cmd::Add { by: 1 }, t(5))],
        ),
        commands(0, 1, &[(Cmd::Set { to: 5 }, t(4))]),
    ];
    let donor = holding(&entries);
    let snapshot = donor.lock().unwrap().encode();
    let c = holding(&entries[..1]);
    let (mut r, mut rx) = reducer(&c);
    let id = LogId::new(CommittedLeaderId::new(1, 1), 3);
    let params = std::thread::scope(|s| {
        let open = REORDER.opener();
        let stepped = s.spawn(|| {
            let mut params = run(&mut r, &mut rx, &c, 0..6, |i| i > 2);
            params.extend(run(&mut r, &mut rx, &c, 6..8, |_| false));
            params
        });
        wait("the reduce parks", || REORDER.parked() >= 1);
        c.lock().unwrap().install(&snapshot, Some(id)).unwrap();
        drop(open);
        stepped.join().unwrap()
    });
    let (mut d, mut drx) = reducer(&donor);
    let followed = run(&mut d, &mut drx, &donor, 0..8, |_| false);
    assert_eq!(params[5..], followed[5..]);
}

// An entry this replica holds unresolved, its commit known only after
// its apply deadline, is not applied at its apply point: the ticks from
// there run without it until the leader restamps it, and from the new
// apply point on with it.
#[test]
fn a_late_command_waits_for_the_leaders_decision() {
    let c = holding(&[commands(0, 1, &[(Cmd::Set { to: 3 }, t(2))])]);
    let (mut r, mut rx) = reducer(&c);
    let held = run(&mut r, &mut rx, &c, 0..5, |index| index == 2);
    assert_eq!(held, [Some(0); 5]);
    let restamp = Verdict::Restamp {
        apply_ns: t(7),
        count: 1,
    };
    let decide = Body::Decide {
        index: 2,
        verdicts: vec![restamp],
    };
    commit(&mut c.lock().unwrap(), 3, &entry(0, decide));
    let params = run(&mut r, &mut rx, &c, 5..9, |_| false);
    assert_eq!(params, [0, 0, 3, 3].map(Some));
}

// A fault in derive halts the tick whose commands it derived from: the
// tick thread withholds it and every later one without processing them,
// never with the params from before, until a later command applies and
// derive succeeds.
#[test]
fn a_fault_in_derive_halts_the_ticks_until_a_command_applies() {
    let c = holding(&[
        commands(0, 1, &[(Cmd::Set { to: u32::MAX }, t(2))]),
        commands(0, 1, &[(Cmd::Set { to: 4 }, t(5))]),
    ]);
    let (mut r, mut rx) = reducer(&c);
    let params = run(&mut r, &mut rx, &c, 0..6, |_| false);
    assert_eq!(params, [Some(0), Some(0), None, None, None, Some(4)]);
    let c = c.lock().unwrap();
    assert!(!c.halts(t(1)) && c.halts(t(2)) && c.halts(t(4)) && !c.halts(t(5)));
}

// A replica restarting on a state whose derive faults does not exit: it
// halts at its first tick and withholds, as at any derive fault.
#[test]
fn a_derive_fault_on_the_restored_state_halts_without_an_exit() {
    let c = holding(&[commands(0, 1, &[(Cmd::Set { to: u32::MAX }, t(2))])]);
    let (mut r, mut rx) = reducer(&c);
    run(&mut r, &mut rx, &c, 0..4, |_| false);
    let mut restored = timeline();
    restored.decode(&c.lock().unwrap().encode()).unwrap();
    let restored = Mutex::new(restored);
    let (mut r, mut rx) = reducer(&restored);
    let params = run(&mut r, &mut rx, &restored, 4..6, |_| false);
    assert_eq!(params, [None, None]);
    assert!(restored.lock().unwrap().halts(t(4)));
}

// A command whose arguments do not decode as its declared type changes
// nothing, and every replica records it failed.
#[test]
fn a_command_whose_arguments_do_not_decode_records_its_failure() {
    let mut bad = commands(0, 1, &[(Cmd::Set { to: 2 }, t(1))]);
    if let Body::Commands(cmds) = &mut bad.body {
        cmds[0].0.args = vec![0xff; 3];
    }
    let c = holding(&[bad]);
    c.lock().unwrap().take_outcomes();
    let (mut r, mut rx) = reducer(&c);
    assert_eq!(run(&mut r, &mut rx, &c, 0..3, |_| false), [Some(0); 3]);
    let outcomes: Vec<_> = c.lock().unwrap().take_outcomes();
    assert!(
        matches!(
            outcomes[..],
            [(
                2,
                _,
                mfdk_replica::admission::Admitted::Refused("args_invalid")
            )]
        ),
        "{outcomes:?}"
    );
}

/// Starts `replica`'s reducer from tick `first` on a thread of its own,
/// and returns the tick thread's end of its params.
/// A `Restart` whose apply point lies an instant before tick 6's start:
/// tick 6 is its start tick.
fn restart() -> Entry {
    let body = Body::Restart {
        timing: TIMING,
        start_ns: t(6) - 1,
        formed_ns: 0,
        cause: Cause::MajorityLost,
    };
    entry(0, body)
}

/// The reducer of a class-3 replica, its params, and the tick thread's
/// end of its reset plans.
fn class3_reducer(
    c: &Mutex<Commands>,
) -> (
    Reducer<'static, Counter>,
    Taker<u64>,
    handoff::Taker<Counter>,
) {
    let (mut r, rx) = reducer(c);
    let (giver, plans) = handoff::slot();
    r.plans = Some((giver, Box::<Counter>::default as fn() -> Box<Counter>));
    (r, rx, plans)
}

// A reducer that knows the `Restart` before its start tick withholds
// every tick before it, and pushes the reset plan at it: the params
// derived from every entry that applies by its start, a command before it
// included, and a `Default` signal state for that tick alone.
#[test]
fn a_restart_withholds_until_its_start_tick_and_resets_there() {
    let c = holding(&[restart(), commands(0, 1, &[(Cmd::Set { to: 7 }, t(3))])]);
    let (mut r, mut rx, mut plans) = class3_reducer(&c);
    let params = run(&mut r, &mut rx, &c, 0..9, |_| false);
    assert_eq!(params[..6], [None; 6]);
    assert_eq!(params[6..], [Some(7); 3]);
    let mut state = Box::new(Counter { sum: 9 });
    assert!(!plans.take(5, &mut state));
    assert!(plans.take(6, &mut state));
    assert_eq!(state.sum, 0);
}

// A reducer that steps the start tick before it knows the `Restart` has
// passed it and never resets in the past: it withholds nothing and offers
// no plan, so its class-3 replica stays unbuilt and joins.
#[test]
fn a_reducer_that_knows_a_restart_after_its_start_tick_resets_nothing() {
    let c = holding(&[]);
    let (mut r, mut rx, mut plans) = class3_reducer(&c);
    let mut params = run(&mut r, &mut rx, &c, 0..8, |_| false);
    commit(&mut c.lock().unwrap(), 2, &restart());
    params.extend(run(&mut r, &mut rx, &c, 8..10, |_| false));
    assert_eq!(params, [Some(0); 10]);
    let mut state = Box::new(Counter::default());
    assert!((0..10).all(|k| !plans.take(k, &mut state)));
}

// The contact core asks for a fresh signal state in a running group: the
// plan is offered for the tick just stepped, the params stay those of every
// command before it, and a halted tick, which runs no `process`, gets none.
#[test]
fn a_memory_is_reset_at_the_tick_stepped_and_the_commands_stay() {
    let c = holding(&[commands(0, 1, &[(Cmd::Set { to: 7 }, t(3))])]);
    let (mut r, mut rx, mut plans) = class3_reducer(&c);
    run(&mut r, &mut rx, &c, 0..5, |_| false);
    assert!(!r.reset_memory(4, || false));
    r.step(&c, 5, t(5), |_| false, None).unwrap();
    assert!(r.reset_memory(5, || true));
    assert!(r.push(5, t(5), t(5)));
    assert!(!r.reset_memory(5, || panic!("one plan is out")));
    assert!(matches!(rx.take(5), Take::Params(&7)));
    let mut state = Box::new(Counter { sum: 9 });
    assert!(!plans.take(4, &mut state));
    assert!(plans.take(5, &mut state));
    assert_eq!(state.sum, 0);
    r.hold(6);
    assert!(!r.reset_memory(6, || panic!("the tick is halted")));
}

/// A class-3 replica: its reducer over its own timeline, and its tick
/// thread's step on `state`, which adds each tick's params plus one.
struct Engine {
    c: Mutex<Commands>,
    r: Reducer<'static, Counter>,
    rx: Taker<u64>,
    step: Class3<Counter>,
    join: handoff::Giver<Counter>,
    state: Box<Counter>,
}

impl Engine {
    fn new(built: bool, state: u64) -> Self {
        let c = holding(&[]);
        let (r, rx, reset) = class3_reducer(&c);
        let (join, taker) = handoff::slot();
        let step = Class3 {
            copier: donor::donor(64).1,
            taker,
            reset,
            snapshot: |_| None,
            built: Arc::new(AtomicBool::new(built)),
        };
        let state = Box::new(Counter { sum: state });
        Engine {
            c,
            r,
            rx,
            step,
            join,
            state,
        }
    }

    /// Commits the set's `Restart` and a command proposed before its start
    /// tick, which a leader stamps past the start while the `Restart` is
    /// pending: here at tick 7.
    fn applies(&self) {
        let mut c = self.c.lock().unwrap();
        commit(&mut c, 2, &restart());
        commit(&mut c, 3, &commands(0, 1, &[(Cmd::Set { to: 7 }, t(7))]));
    }

    /// Runs tick `k`: the params it took, `None` for a tick withheld, and
    /// the state after it, `None` for one not processed.
    fn tick(&mut self, k: u64) -> (Option<u64>, Option<u64>) {
        self.r.step(&self.c, k, t(k), |_| false, None).unwrap();
        assert!(self.r.push(k, t(k), t(k)));
        let p = match self.rx.take(k) {
            Take::Params(p) => *p,
            Take::Halted => return (None, None),
            Take::Uncovered => panic!("tick {k} not covered"),
        };
        let add = |s: &mut Counter| {
            s.sum += p + 1;
            Outcome::Write
        };
        match self.step.step(&mut self.state, k, add) {
            Outcome::Write => (Some(p), Some(self.state.sum)),
            _ => (Some(p), None),
        }
    }
}

// Engines of a group a restart empty formed apply its `Restart` at
// different ticks and run alike from its start tick 6. One built on a
// state of its own knows the entry from the start, an unbuilt one knows
// it at tick 6 itself: both withhold until 6 and run from the `Default`
// state there, on the instance's params until the command at tick 7. One
// that knows it at tick 8 resets nothing: it takes the set's params from
// tick 8, stays unbuilt, and runs alike from the tick it takes the state
// of an engine that reset at 6 over. Its params equal the others' before
// the command's tick; the command it learns past its tick is a late
// commit like any other.
#[test]
fn engines_that_know_a_restart_apart_run_alike_from_its_start_tick() {
    let (mut a, mut b, mut late) = (
        Engine::new(true, 100),
        Engine::new(false, 0),
        Engine::new(false, 0),
    );
    a.applies();
    let (mut ran_a, mut ran_b, mut ran_late) = (vec![], vec![], vec![]);
    for k in 0..12 {
        if k == 6 {
            b.applies();
        }
        if k == 8 {
            late.applies();
        }
        if k == 10 {
            let after = Box::new(Counter { sum: a.state.sum });
            late.join.offer(10, after);
        }
        ran_a.push(a.tick(k));
        ran_b.push(b.tick(k));
        ran_late.push(late.tick(k));
    }
    let outputs = |ran: &[(Option<u64>, Option<u64>)]| ran.iter().map(|r| r.1).collect::<Vec<_>>();
    let (out_a, out_b, out_late) = (outputs(&ran_a), outputs(&ran_b), outputs(&ran_late));
    assert_eq!(out_a[..6], [None; 6], "withheld before the start tick");
    assert_eq!(out_a[6..8], [Some(1), Some(9)], "from the Default state");
    assert_eq!(out_b[..6], [None; 6]);
    assert_eq!(out_b[6..], out_a[6..]);
    assert_eq!(out_late[..10], [None; 10], "unbuilt until it joins");
    assert_eq!(out_late[10..], out_a[10..]);
    let params = |ran: &[(Option<u64>, Option<u64>)]| ran.iter().map(|r| r.0).collect::<Vec<_>>();
    let (params_a, params_late) = (params(&ran_a), params(&ran_late));
    assert_eq!(
        params_a[..8],
        [None, None, None, None, None, None, Some(0), Some(7)]
    );
    assert_eq!(params_late[..8], [Some(0); 8], "the instance's params");
    assert_eq!(
        params_late[6], params_a[6],
        "alike before the command's tick"
    );
    assert_eq!(params_late[8..], params_a[8..], "the set's params from 8");
}

fn start<'s>(
    s: &'s std::thread::Scope<'s, '_>,
    replica: &'s Replica,
    first: u64,
    stop: &'s AtomicBool,
) -> Taker<u64> {
    reading(s, replica, first, stop, Vec::new())
}

/// [`start`] with the lane's inputs `specs`.
fn reading<'s>(
    s: &'s std::thread::Scope<'s, '_>,
    replica: &'s Replica,
    first: u64,
    stop: &'s AtomicBool,
    specs: Vec<InputSpec>,
) -> Taker<u64> {
    spawn(s, replica, first, stop, |r| {
        r.inputs = InputChanges::new(specs, (rate(), 1));
    })
}

/// [`start`] of a class-3 replica: also the tick thread's end of its reset
/// plans.
fn start_class3<'s>(
    s: &'s std::thread::Scope<'s, '_>,
    replica: &'s Replica,
    first: u64,
    stop: &'s AtomicBool,
) -> (Taker<u64>, handoff::Taker<Counter>) {
    let (giver, plans) = handoff::slot();
    let taker = spawn(s, replica, first, stop, |r| {
        r.plans = Some((giver, Box::<Counter>::default as fn() -> Box<Counter>));
    });
    (taker, plans)
}

/// [`start`] with the reducer as `with` changes it.
fn spawn<'s>(
    s: &'s std::thread::Scope<'s, '_>,
    replica: &'s Replica,
    first: u64,
    stop: &'s AtomicBool,
    with: impl FnOnce(&mut Reducer<'static, Counter>),
) -> Taker<u64> {
    let (feeder, taker) = feed();
    let at = (1 << 20, Domain::new("tick"), rate(), 1);
    let mut r = Reducer::<Counter>::new(
        &replica.commands.timeline().lock().unwrap(),
        &CONFIG,
        at,
        &Harness,
        (feeder, mfdk_rt::ring::ring(1).0),
    )
    .unwrap();
    with(&mut r);
    let schedule = schedule();
    s.spawn(move || reducer::run(r, replica, &schedule, first, stop).unwrap());
    taker
}

/// The schedule each engine's lane runs in [`start`].
fn schedule() -> Schedule<Harness> {
    let timing = Timing {
        margin: 0,
        hold: TIMING.d,
        window: TIMING.w,
        compute: 0,
        jitter: 0,
    };
    Schedule::new(Harness, rate(), 1, 1, false, Profile::Replicated, timing).unwrap()
}

/// A three-engine set, formed, its leader and the leader's term.
fn set() -> (Set, Vec<Replica>, usize, u64) {
    form(Set::new(3, false))
}

/// As [`set`], with the engines of `set`.
fn form(set: Set) -> (Set, Vec<Replica>, usize, u64) {
    let replicas = start_set(&set);
    let leader = replicas
        .iter()
        .position(|r| r.raft.metrics().borrow().current_leader == Some(r.id))
        .unwrap();
    // The tests write through this leader: on a loaded host the others can
    // miss its heartbeats past their election timeout.
    for (_, r) in replicas.iter().enumerate().filter(|(k, _)| *k != leader) {
        r.raft.runtime_config().elect(false);
    }
    let term = replicas[leader].raft.metrics().borrow().current_term;
    (set, replicas, leader, term)
}

/// Commits `entry` through `leader`, within [`STUCK`]; its log index.
fn write(runtime: &tokio::runtime::Runtime, leader: &Replica, entry: &Entry) -> u64 {
    let bytes = entry.encode().unwrap();
    let write = async {
        let write = leader.raft.client_write(bytes);
        tokio::time::timeout(STUCK, write).await
    };
    let written = runtime.block_on(write).expect("the log commits");
    written.unwrap().log_id.index
}

/// Waits up to [`STUCK`] for `done`.
fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + STUCK;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Sets the stop once dropped, so a failed assertion ends every thread.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn current_thread() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

// On a running set, a command the leader commits with an apply point at
// a tick's start reaches each engine's params from that tick on, and not
// before. A command whose commit every engine learned past its apply
// deadline is held unresolved and never applied while no leader decides
// it. Each engine reduces on a thread of its own from its apply
// deadline; the test takes each tick's params as its tick thread would.
#[test]
fn a_committed_command_reaches_every_engines_params_at_its_apply_point() {
    let (_set, replicas, leader, term) = set();
    let runtime = current_thread();
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = Stop(&stop);
        let mut first = Harness.first_index_from(rate(), tai_now());
        let mut takers: Vec<_> = replicas.iter().map(|r| start(s, r, first, &stop)).collect();
        // Every engine runs before the commands: one that starts with the
        // late one in its log withholds until a leader decides it.
        for rx in &mut takers {
            wait("the engine runs", || match rx.take(first) {
                Take::Params(_) => true,
                Take::Halted => {
                    first += 1;
                    false
                }
                Take::Uncovered => false,
            });
        }
        // Far enough ahead that every engine knows the commit by its apply
        // deadline, w + 2g before it.
        let now = tai_now();
        let apply = Harness.first_index_from(rate(), now + TIMING.cap + TIMING.guard());
        let late = first + 10;
        let set_9 = commands(now, term, &[(Cmd::Set { to: 9 }, t(apply))]);
        let add_1 = commands(now, term, &[(Cmd::Add { by: 1 }, t(late))]);
        for e in [enable(), set_9, add_1] {
            write(&runtime, &replicas[leader], &e);
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        for k in first..apply + 3 {
            for (e, rx) in takers.iter_mut().enumerate() {
                let params = loop {
                    if let Take::Params(p) = rx.take(k) {
                        break *p;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "engine {e}: tick {k} not covered"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                };
                assert_eq!(params, if k < apply { 0 } else { 9 }, "engine {e} tick {k}");
            }
        }
    });
    for r in replicas {
        r.stop();
    }
}

// An engine that starts on an emptied store learns the set's old commands
// past their apply deadlines and holds each until the leader decides it.
// It moves its state past none of them meanwhile, so the decision that
// one stands, as the others applied it, does not diverge it: it withholds
// until then and runs with the command after. The decision is entered
// only once the engine covered ticks with the command held.
#[test]
fn an_engine_on_an_emptied_store_takes_the_commands_the_set_applied() {
    let (set, mut replicas, leader, term) = set();
    let runtime = current_thread();
    let now = tai_now();
    let apply = now + TIMING.cap + TIMING.guard();
    let set_9 = commands(now, term, &[(Cmd::Set { to: 9 }, apply)]);
    write(&runtime, &replicas[leader], &enable());
    let index = write(&runtime, &replicas[leader], &set_9);
    let slot = (leader + 1) % 3;
    let leads = replicas[leader].id;
    replicas.remove(slot).stop();
    std::fs::remove_dir_all(set.path(&slot.to_string())).unwrap();
    wait("the command's apply point passed", || tai_now() > apply);
    let emptied = set.engine(slot as u32, [7; 32]).unwrap();
    // It takes no lead over either: the decision is written through `leads`.
    emptied.raft.runtime_config().elect(false);
    let first = Harness.first_index_from(rate(), tai_now());
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = Stop(&stop);
        let mut rx = start(s, &emptied, first, &stop);
        wait("the engine holds the command", || {
            (emptied.exchange).with(|c, _| c.unresolved_here().any(|i| i == index))
        });
        let mut k = Harness.first_index_from(rate(), tai_now() + TIMING.guard()) + 5;
        let deadline = Instant::now() + STUCK;
        while matches!(rx.take(k), Take::Uncovered) {
            assert!(Instant::now() < deadline, "tick {k} not covered");
            std::thread::sleep(Duration::from_millis(1));
        }
        let committing = (emptied.exchange).with(|c, now| {
            let all = c.candidates(now);
            all.iter().any(|c| c.id == emptied.id && c.committing)
        });
        assert!(!committing, "it writes nothing yet");
        let decide = Body::Decide {
            index,
            verdicts: vec![Verdict::Stands],
        };
        let leader = replicas.iter().find(|r| r.id == leads).unwrap();
        write(&runtime, leader, &entry(tai_now(), decide));
        wait("the engine learns the decision", || {
            (emptied.exchange).with(|c, _| c.unresolved_here().all(|i| i != index))
        });
        assert!(!emptied.commands.timeline().lock().unwrap().diverged());
        loop {
            match rx.take(k) {
                Take::Params(p) => break assert_eq!(*p, 9, "tick {k}"),
                Take::Halted => k += 1,
                Take::Uncovered => std::thread::sleep(Duration::from_millis(1)),
            }
            assert!(Instant::now() < deadline, "tick {k} without the command");
        }
        let commands = emptied.commands.timeline();
        assert_ne!(commands.lock().unwrap().read_at(t(k)), 0, "tick {k} named");
    });
    for r in replicas.into_iter().chain([emptied]) {
        r.stop();
    }
}

/// Starts every engine of `replicas` while each holds the entries
/// `indices`, and leads the set, until every engine reduced a tick whose
/// params `runs` accepts and holds and awaits nothing.
fn run_from_held(replicas: Vec<Replica>, indices: &[u64], runs: impl Fn(u64) -> bool) {
    let holds = |r: &Replica| {
        (r.exchange).with(|c, _| indices.iter().all(|i| c.unresolved_here().any(|u| u == *i)))
    };
    wait("every engine holds the entries", || {
        replicas.iter().all(holds)
    });
    let first = Harness.first_index_from(rate(), tai_now());
    let splices = [Splice::new(0, rate(), 1, false)];
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = Stop(&stop);
        let mut takers = Vec::new();
        for r in &replicas {
            let (splices, stop) = (&splices, &stop);
            takers.push(start(s, r, first, stop));
            s.spawn(move || {
                let leading: (_, _, &[u16], Passes<'_>) =
                    (rate(), TIMING.lead_min(), &[], &|_, _, _| true);
                r.lead(&schedule(), splices, leading, stop)
            });
        }
        let deadline = Instant::now() + STUCK;
        for (e, rx) in takers.iter_mut().enumerate() {
            let mut k = first;
            loop {
                match rx.take(k) {
                    Take::Params(p) if runs(*p) => break,
                    Take::Uncovered => std::thread::sleep(Duration::from_millis(1)),
                    _ => k += 1,
                }
                assert!(
                    Instant::now() < deadline,
                    "engine {e}: tick {k} withheld or without the command"
                );
            }
        }
        wait("every engine holds nothing", || {
            replicas.iter().all(|r| {
                (r.exchange).with(|c, _| c.unresolved_here().next().is_none())
                    && r.commands.timeline().lock().unwrap().pending().count() == 0
            })
        });
    });
    for r in replicas {
        assert!(!r.commands.timeline().lock().unwrap().diverged());
        r.stop();
    }
}

// Every engine starts holding one command that none of them applied, as
// after a restart of the whole set. The leader decides it only once each
// engine it hears processed past it, and an engine that waits for that
// decision processes no tick: each reports what it holds final, so the
// leader restamps the command and every engine runs with it.
#[test]
fn engines_that_all_start_with_a_command_held_run_once_it_is_restamped() {
    let (_set, replicas, leader, term) = set();
    let runtime = current_thread();
    let now = tai_now();
    let set_9 = commands(now, term, &[(Cmd::Set { to: 9 }, now)]);
    write(&runtime, &replicas[leader], &enable());
    let index = write(&runtime, &replicas[leader], &set_9);
    run_from_held(replicas, &[index], |p| p == 9);
}

// Every engine starts holding a command and its cancel. The leader lets
// the cancel stand, and decides the command only once its own reducer
// took the cancel: a reducer that waited for that decision first would
// withhold for ever. Each engine runs, without the command.
#[test]
fn engines_that_all_start_with_a_command_and_its_cancel_held_run_without_it() {
    let (_set, replicas, leader, term) = set();
    let runtime = current_thread();
    let now = tai_now();
    write(&runtime, &replicas[leader], &enable());
    let set_9 = commands(now, term, &[(Cmd::Set { to: 9 }, now + 200 * MS)]);
    let target = write(&runtime, &replicas[leader], &set_9);
    let mut cancel = commands(now, term, &[(Cmd::Set { to: 9 }, now + 100 * MS)]);
    let Body::Commands(of) = &mut cancel.body else {
        unreachable!()
    };
    let id = of[0].0.id;
    let e = &mut of[0].0;
    (e.id, e.name, e.digest, e.args) = (CommandId([2; 16]), CANCEL.into(), [0; 32], id.0.to_vec());
    let cancel = write(&runtime, &replicas[leader], &cancel);
    run_from_held(replicas, &[target, cancel], |p| p != 9);
}

/// Whether the reducer `rx` reads from withholds a tick `ahead` past the
/// present one, once it covered it.
fn withholds(rx: &mut Taker<u64>, ahead: u64) -> bool {
    let k = Harness.first_index_from(rate(), tai_now() + ahead);
    let mut halted = false;
    wait("the tick is covered", || match rx.take(k) {
        Take::Uncovered => false,
        taken => {
            halted = matches!(taken, Take::Halted);
            true
        }
    });
    halted
}

// An engine that starts with a command held whose apply point is still
// ahead withholds the ticks before it too: run through them, its state
// would pass the apply point before the leader's decision.
#[test]
fn an_engine_that_starts_with_a_command_held_ahead_withholds() {
    let (_set, replicas, leader, term) = set();
    let runtime = current_thread();
    let r = &replicas[leader];
    write(&runtime, r, &enable());
    let apply = tai_now() + TIMING.guard() * 3 / 4;
    let index = write(
        &runtime,
        r,
        &commands(tai_now(), term, &[(Cmd::Set { to: 9 }, apply)]),
    );
    let applied = || r.raft.metrics().borrow().last_applied;
    wait("the engine holds the command", || {
        r.exchange
            .with(|c, _| c.unresolved_here().any(|i| i == index) && applied() >= c.known_commit())
    });
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = Stop(&stop);
        let mut rx = start(s, r, Harness.first_index_from(rate(), tai_now()), &stop);
        assert!(withholds(&mut rx, TIMING.guard() / 4));
        assert!(tai_now() < apply, "the host stalled past the apply point");
    });
    for r in replicas {
        r.stop();
    }
}

// The contact core holds an entry the log stored but did not commit here
// unresolved once its apply deadline passed, while the timeline holds no
// command of it. An engine that starts then withholds: the entry can
// commit, and its command apply at a tick already past. The entry stays
// uncommitted here as the leader's peers are gone.
#[test]
fn an_engine_that_starts_with_an_entry_not_committed_withholds() {
    let (_set, mut replicas, leader, term) = set();
    let runtime = current_thread();
    write(&runtime, &replicas[leader], &enable());
    let r = replicas.swap_remove(leader);
    for peer in replicas {
        peer.stop();
    }
    let now = tai_now();
    let set_9 = commands(now, term, &[(Cmd::Set { to: 9 }, now)]);
    let bytes = set_9.encode().unwrap();
    let written = runtime.block_on(async {
        tokio::time::timeout(Duration::from_millis(500), r.raft.client_write(bytes)).await
    });
    assert!(written.is_err(), "no majority commits the entry");
    let applied = || r.raft.metrics().borrow().last_applied;
    wait("the engine holds the entry", || {
        r.exchange.with(|c, _| {
            let committed = c.last_committed().map_or(0, |l| l.index);
            c.unresolved_here().any(|i| i > committed) && applied() >= c.known_commit()
        })
    });
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = Stop(&stop);
        let mut rx = start(s, &r, Harness.first_index_from(rate(), tai_now()), &stop);
        assert!(withholds(&mut rx, TIMING.guard()));
    });
    r.stop();
}

// A whole set restarts on kept stores, each with a command it applied
// above a snapshot. The first engine runs before any commit is known, and
// then knows one below the command's, as a peer that replays its log
// reports. It waits for the command's own commit: with the present reported as
// processed it would hold the command unresolved, and the leader would
// restamp what the set applied and answered.
#[test]
fn a_command_above_a_snapshot_is_not_decided_again_after_a_set_restart() {
    let (set, mut replicas, leader, term) = set();
    let runtime = current_thread();
    write(&runtime, &replicas[leader], &enable());
    for r in &replicas {
        runtime.block_on(r.raft.trigger().snapshot()).unwrap();
        wait("the snapshot is built", || {
            r.raft.metrics().borrow().snapshot.is_some()
        });
    }
    let apply = tai_now() + TIMING.cap + TIMING.guard();
    let set_9 = commands(tai_now(), term, &[(Cmd::Set { to: 9 }, apply)]);
    let index = write(&runtime, &replicas[leader], &set_9);
    wait(
        "every engine holds the command in time, past its apply point",
        || {
            let applied = |r: &Replica| r.raft.metrics().borrow().last_applied;
            tai_now() > apply
                && replicas
                    .iter()
                    .all(|r| applied(r).is_some_and(|a| a.index >= index))
        },
    );
    for r in replicas.drain(..) {
        r.stop();
    }
    let first = again(&set, 0);
    let timing = first
        .commands
        .timeline()
        .lock()
        .unwrap()
        .observed()
        .starting;
    assert!(timing.is_some(), "the snapshot holds the timing");
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = Stop(&stop);
        let mut k = Harness.first_index_from(rate(), tai_now());
        let mut rx = start(s, &first, k, &stop);
        assert!(withholds(&mut rx, 0), "no commit is known yet");
        // The log publishes what it applied some time after the start.
        let applied = || first.raft.metrics().borrow().last_applied;
        wait("the log is open", || applied().is_some());
        let below = applied().unwrap();
        assert!(below.index < index);
        first.exchange.with(|c, _| c.note_commit(below));
        let ahead = 2 * W_ARM_NS;
        assert!(withholds(&mut rx, ahead), "the command's is not");
        replicas.extend((1..3).map(|k| again(&set, k)));
        let known = |r: &Replica| {
            let of = |c: &mut Contact, _| (c.last_committed(), c.unresolved_here().count());
            let (committed, unresolved) = r.exchange.with(of);
            assert_eq!(unresolved, 0, "a command held unresolved");
            committed.is_some_and(|l| l.index >= index)
        };
        wait("every engine knows the commit", || {
            known(&first) & replicas.iter().all(known)
        });
        wait("the first engine runs", || match rx.take(k) {
            Take::Params(p) => {
                assert_eq!(*p, 9, "tick {k}");
                true
            }
            Take::Halted => {
                k += 1;
                false
            }
            Take::Uncovered => false,
        });
    });
    for r in replicas.into_iter().chain([first]) {
        r.stop();
    }
}

// One engine's log applies a command only after its apply deadline, while
// its peers' reports list the entry and its commit before that. Its
// reducer leaves the command out, so the engine never commits the tick
// the others commit with it.
#[test]
fn an_engine_whose_log_stalls_never_commits_a_tick_without_a_command_its_peers_applied() {
    let (_set, replicas, leader, term) = form(Set::unled());
    let runtime = current_thread();
    let stalled = (leader + 1) % 3;
    let mut lanes = fences(&replicas);
    all_commit(&mut lanes, 0);
    write(&runtime, &replicas[leader], &enable());
    let first = Harness.first_index_from(rate(), tai_now());
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = Stop(&stop);
        let mut takers: Vec<_> = replicas.iter().map(|r| start(s, r, first, &stop)).collect();
        wait("every reducer replayed its log", || {
            let k = Harness.first_index_from(rate(), tai_now());
            (takers.iter_mut()).all(|rx| matches!(rx.take(k), Take::Params(_)))
        });
        let now = tai_now();
        let k = Harness.first_index_from(rate(), now + TIMING.guard() + 1500 * MS);
        let set_9 = commands(now, term, &[(Cmd::Set { to: 9 }, t(k))]);
        let r = &replicas[stalled];
        wait("the stalled engine applied the log so far", || {
            let newest = replicas[leader].exchange.with(|c, _| c.last_committed());
            r.exchange.with(|c, _| c.last_committed()) == newest
        });
        // The apply of the log waits for this lock; reports do not.
        let log = r.commands.timeline().lock().unwrap();
        let index = write(&runtime, &replicas[leader], &set_9);
        wait("a peer lists the entry as committed", || {
            let listed = |c: &mfdk_replica::contact::Contact| {
                c.known().iter().any(|k| k.log_id.index == index)
                    && c.known_commit().is_some_and(|c| c.index >= index)
            };
            r.exchange.with(|c, now| {
                assert!(now < t(k) - TIMING.guard(), "listed before the deadline");
                listed(c)
            })
        });
        // Past the reducer's read of the tick.
        wait("the reducer read the tick", || {
            tai_now() > t(k) - W_ARM_NS + 100 * MS
        });
        assert!(
            r.exchange
                .with(|c, _| c.last_committed().unwrap().index < index)
        );
        drop(log);
        let params: Vec<u64> = (takers.iter_mut())
            .map(|rx| {
                loop {
                    if let Take::Params(p) = rx.take(k) {
                        break *p;
                    }
                    assert!(tai_now() < t(k) + 10_000 * MS, "tick {k} not covered");
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
            .collect();
        let mut without = [9; 3];
        without[stalled] = 0;
        assert_eq!(params, without);
        let (committed, _) = decide_from(&mut lanes, k, t(k), [0; 3], [9; 3]);
        assert!(
            !committed[stalled],
            "committed {committed:?} with {params:?}"
        );
        assert!(committed[leader], "{committed:?}");
    });
    for r in replicas {
        r.stop();
    }
}

// `reduce` faults on a command on one engine alone, and the command after
// it lets the engine process again. No leader decides the fault here, so the
// engine lacks the first command, and commits no tick beside its peers.
#[test]
fn an_engine_that_retries_past_its_own_fault_commits_no_tick_its_peers_commit() {
    let (_set, replicas, leader, term) = form(Set::unled());
    let runtime = current_thread();
    let faulted = (leader + 1) % 3;
    let mut lanes = fences(&replicas);
    all_commit(&mut lanes, 0);
    write(&runtime, &replicas[leader], &enable());
    let now = tai_now();
    let k = Harness.first_index_from(rate(), now + TIMING.guard() + 1500 * MS);
    let points = [(Cmd::Set { to: 9 }, t(k - 1)), (Cmd::Add { by: 1 }, t(k))];
    let index = write(&runtime, &replicas[leader], &commands(now, term, &points));
    for (e, r) in replicas.iter().enumerate() {
        wait("the engine holds the commands", || {
            r.exchange
                .with(|c, _| c.last_committed().is_some_and(|l| l.index >= index))
        });
        let mut c = r.commands.timeline().lock().unwrap();
        for tick in [k - 1, k] {
            let taken = c.advance(
                t(tick),
                |_| false,
                |due| Reduced {
                    state: Some(vec![due.len() as u8]),
                    fault: (e == faulted && tick < k).then_some(0),
                    ..Reduced::default()
                },
            );
            assert_eq!(taken.len(), usize::from(e != faulted || tick == k));
        }
        assert!(!c.halts(t(k)), "engine {e}");
    }
    let (committed, _) = decide_from(&mut lanes, k, t(k), [0; 3], [9; 3]);
    let peers: Vec<bool> = (0..3).map(|e| e != faulted).collect();
    assert_eq!(committed, peers);
}

// An engine started again faults in `reduce` on a command its log already lets
// stand, and later commands apply. Its state lacks that command for good, so it
// commits no tick, also not one every peer withheld.
#[test]
fn an_engine_that_lacks_a_command_that_stands_commits_no_tick_its_peers_withhold() {
    let (_set, replicas, leader, term) = form(Set::unled());
    let runtime = current_thread();
    let faulted = (leader + 1) % 3;
    let mut lanes = fences(&replicas);
    all_commit(&mut lanes, 0);
    write(&runtime, &replicas[leader], &enable());
    let now = tai_now();
    let k = Harness.first_index_from(rate(), now + TIMING.guard() + 1500 * MS);
    let points = [(Cmd::Set { to: 9 }, t(k - 1)), (Cmd::Add { by: 1 }, t(k))];
    let index = write(&runtime, &replicas[leader], &commands(now, term, &points));
    let slot = (t(k - 1), index, 0);
    let stands = entry(now, Body::FaultVerdict { slot, void: None });
    let index = write(&runtime, &replicas[leader], &stands);
    for (e, r) in replicas.iter().enumerate() {
        wait("the engine holds the verdict", || {
            r.exchange
                .with(|c, _| c.last_committed().is_some_and(|l| l.index >= index))
        });
        let mut c = r.commands.timeline().lock().unwrap();
        for tick in [k - 1, k] {
            c.advance(
                t(tick),
                |_| false,
                |due| Reduced {
                    state: Some(vec![due.len() as u8]),
                    fault: (e == faulted && tick < k).then_some(0),
                    ..Reduced::default()
                },
            );
        }
        if e != faulted {
            c.halt(Stage::Process, t(k), None);
        }
    }
    let (committed, _) = decide_from(&mut lanes, k, t(k), [0; 3], [9; 3]);
    assert_eq!(committed, [false; 3]);
    stop_all(replicas);
}

/// Two engines of state class `class` and a witness. Both hold a command that
/// stands, setting 9, and one after it that adds 1. `reduce` faulted on the
/// first at engine 0 alone, so its state lacks it. Engine 0 is the one of the
/// set's first start, or one started again on its own store, which has no
/// signal state.
fn beside_one_that_lacks(
    class: &'static str,
    restarted: bool,
    runtime: &tokio::runtime::Runtime,
) -> (Set, Vec<Replica>, mfdk_replica::witness::Witness) {
    let set = Set::of(class, 2, true);
    let (mut replicas, witness) = with_witness(&set, runtime);
    let term = leader(&replicas).raft.metrics().borrow().current_term;
    let write = |e: &Entry| write(&current_thread(), leader(&replicas), e);
    write(&enable());
    let now = tai_now();
    let k = Harness.first_index_from(rate(), now + TIMING.guard() + 1500 * MS);
    let points = [(Cmd::Set { to: 9 }, t(k - 1)), (Cmd::Add { by: 1 }, t(k))];
    let slot = (t(k - 1), write(&commands(now, term, &points)), 0);
    let index = write(&entry(now, Body::FaultVerdict { slot, void: None }));
    let holds = |r: &Replica| {
        wait("the engine holds the verdict", || {
            r.commands.timeline().lock().unwrap().applied() >= index
        })
    };
    holds(&replicas[0]);
    if restarted {
        replicas.remove(0).stop();
        replicas.insert(0, again(&set, 0));
        holds(&replicas[0]);
    }
    let built = replicas[0].built.load(Ordering::Acquire);
    assert_eq!(built, class == "stateless" || !restarted);
    let mut c = replicas[0].commands.timeline().lock().unwrap();
    for tick in [k - 1, k] {
        let faults = Reduced {
            fault: (tick < k).then_some(0),
            ..Reduced::default()
        };
        c.advance(t(tick), |_| false, |_| faults);
    }
    assert!(c.halts(t(k)) && !c.diverged());
    drop(c);
    (set, replicas, witness)
}

/// Runs the engines `running` of `replicas` with their live reducers, the
/// others halted, until one commits a tick or, from the first tick one
/// computed with both commands, `limit` passed. Whether one committed, and
/// whether one took the initial signal state.
fn on_air(replicas: &[Replica], running: &[usize], limit: Duration) -> (bool, bool) {
    let mut lanes = fences(replicas);
    let mut initial = false;
    let committed = common::leading(replicas, || {
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let _stop = Stop(&stop);
            let (deadline, mut computes) = (Instant::now() + STUCK, None);
            let mut next = Harness.first_index_from(rate(), tai_now());
            let mut engines: Vec<_> = (running.iter())
                .map(|&e| {
                    let taker = start_class3(s, &replicas[e], next, &stop);
                    (e, taker, Box::new(Counter::default()))
                })
                .collect();
            loop {
                assert!(Instant::now() < deadline, "stuck");
                let k = Harness.first_index_from(rate(), tai_now() + 20 * MS);
                let mut computed = Vec::new();
                for (e, (rx, plans), state) in &mut engines {
                    let mut last = None;
                    for tick in next..=k {
                        last = params(rx, tick);
                        // As the tick thread does once it swapped the state.
                        if plans.take(tick, state) {
                            initial = true;
                            replicas[*e].built.store(true, Ordering::Release);
                        }
                    }
                    computed.extend(last.map(|p| (*e, p)));
                }
                next = k + 1;
                let (committed, _) = hand_over(&mut lanes, &computed, k);
                if let Some(c) = committed.iter().position(|c| *c) {
                    assert_eq!(computed[c].1, 10, "with both commands");
                    break true;
                }
                if computed.iter().any(|c| c.1 == 10) {
                    computes.get_or_insert_with(Instant::now);
                }
                if computes.is_some_and(|at| at.elapsed() > limit) {
                    break false;
                }
            }
        })
    });
    (committed, initial)
}

/// Has `witness` take its turns as its process does: while it leads, it is they
/// that admit an engine started again. The call returned stops it.
fn turns(
    runtime: &tokio::runtime::Runtime,
    mut witness: mfdk_replica::witness::Witness,
) -> impl FnOnce() + '_ {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let task = runtime.spawn(async move {
        while !stopped.load(Ordering::Acquire) {
            assert!(witness.turn(tai_now()).await.is_ok(), "the witness exits");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        witness.stop().await;
    });
    move || {
        stop.store(true, Ordering::Release);
        runtime.block_on(task).unwrap();
    }
}

// One engine's state lacks a command that stands, and the other one's pod was
// replaced. The fresh engine writes the output where the function keeps no
// signal state, and from the initial one where the halted engine has none
// either, as it was started again. A halted engine that has one is waited for,
// and the output is dark. It is back, from the initial signal state and with
// both commands, once the halted engine's pod is replaced too.
#[test]
fn a_set_with_an_engine_that_lacks_a_command_is_back_once_both_are_replaced() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for (class, restarted, witness_restarts) in [
        ("stateless", false, false),
        ("stateless", false, true),
        ("unbounded", false, false),
        ("unbounded", false, true),
        ("unbounded", true, false),
    ] {
        let case = format!("{class}, restarted: {restarted}, the witness: {witness_restarts}");
        let signal = class == "unbounded";
        let dark = signal && !restarted;
        let (set, mut replicas, witness) = beside_one_that_lacks(class, restarted, &runtime);
        let mut stop_witness = turns(&runtime, witness);
        let replace = |replicas: &mut Vec<Replica>, e: usize| {
            replicas.remove(e).stop();
            std::fs::remove_dir_all(set.path(&e.to_string())).unwrap();
            replicas.insert(e, again(&set, e as u32));
        };
        replace(&mut replicas, 1);
        let limit = if dark { Duration::from_secs(5) } else { STUCK };
        let (committed, initial) = on_air(&replicas, &[1], limit);
        assert_eq!((committed, initial), (!dark, restarted), "{case}");
        if restarted {
            stop_all(replicas);
            stop_witness();
            continue;
        }
        // The order the docs give. The test does not show what comes without it.
        wait("the fresh engine votes", || votes(&replicas[1]));
        if witness_restarts {
            stop_witness();
            stop_witness = turns(&runtime, set.witness(&runtime));
        }
        let replaced = Instant::now();
        replace(&mut replicas, 0);
        assert_eq!(on_air(&replicas, &[0, 1], STUCK), (true, signal), "{case}");
        eprintln!("{case}: back after {:?}", replaced.elapsed());
        stop_all(replicas);
        stop_witness();
    }
}

// The halted engine's pod is replaced while the other engine commits: the set
// goes on with its signal state, and the new engine has every command, also
// where the halted one had to write the snapshot it put off. Replaced last, that
// one hands its snapshot to the new engine, which is diverged by it.
#[test]
fn a_halted_engine_replaced_beside_one_that_commits_costs_no_command() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for (class, forced, first) in [
        ("stateless", false, 0),
        ("stateless", true, 0),
        ("unbounded", false, 0),
        ("unbounded", true, 0),
        ("stateless", true, 1),
    ] {
        let case = format!("{class}, snapshot forced: {forced}, engine {first} first");
        let (set, mut replicas, witness) = beside_one_that_lacks(class, false, &runtime);
        let stop_witness = turns(&runtime, witness);
        let through = replicas[0].commands.timeline().lock().unwrap().product().0;
        wait("both commands are due", || tai_now() > through);
        // No join runs here: engine 1 has the set's signal state as after one.
        if class == "unbounded" {
            replicas[1].exchange.with(|c, _| c.took_state(0));
            replicas[1].built.store(true, Ordering::Release);
        }
        assert_eq!(on_air(&replicas, &[1], STUCK), (true, false), "{case}");
        if forced {
            for r in &replicas {
                r.store.snapshot_every(1);
            }
            for _ in 0..30 {
                write(&current_thread(), leader(&replicas), &enable());
            }
            wait("the halted engine cut its log", || {
                replicas[0].store.purged().is_some_and(|p| p.index > 12)
            });
        }
        replicas.remove(first).stop();
        std::fs::remove_dir_all(set.path(&first.to_string())).unwrap();
        replicas.insert(first, again(&set, first as u32));
        if first == 1 {
            wait("the new engine takes the diverged snapshot", || {
                replicas[1].commands.timeline().lock().unwrap().diverged()
            });
        } else {
            assert_eq!(on_air(&replicas, &[0, 1], STUCK), (true, false), "{case}");
            wait("the new engine votes", || votes(&replicas[0]));
            let c = replicas[0].commands.timeline().lock().unwrap();
            assert!(!c.diverged() && !c.halts(tai_now()), "{case}");
            drop(c);
            if class == "stateless" {
                assert_eq!(on_air(&replicas, &[0], STUCK), (true, false), "{case}");
            }
        }
        stop_all(replicas);
        stop_witness();
    }
}

/// Whether `replica` is a voter of the configuration it knows.
fn votes(replica: &Replica) -> bool {
    let m = replica.raft.metrics().borrow().clone();
    let config = m.membership_config.membership();
    config.voter_ids().any(|id| id == replica.id)
}

fn leader(replicas: &[Replica]) -> &Replica {
    let leads = |r: &&Replica| r.raft.metrics().borrow().current_leader == Some(r.id);
    replicas.iter().find(leads).unwrap()
}

/// The slot of a command every engine of `replicas` applied in time: from
/// then on the params are 9, and 5 from another one before.
fn applied(replicas: &[Replica]) -> Slot {
    let (runtime, leader) = (current_thread(), leader(replicas));
    let term = leader.raft.metrics().borrow().current_term;
    let now = tai_now();
    let apply = Harness.first_index_from(rate(), now + TIMING.cap + TIMING.guard());
    let two = [
        (Cmd::Set { to: 5 }, t(apply - 1)),
        (Cmd::Set { to: 9 }, t(apply)),
    ];
    write(&runtime, leader, &enable());
    let index = write(&runtime, leader, &commands(now, term, &two));
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = Stop(&stop);
        let first = Harness.first_index_from(rate(), now);
        let mut takers: Vec<_> = replicas.iter().map(|r| start(s, r, first, &stop)).collect();
        for (e, rx) in takers.iter_mut().enumerate() {
            wait("the engine applied the command", || match rx.take(apply) {
                Take::Params(p) => {
                    assert_eq!(*p, 9, "engine {e}");
                    true
                }
                _ => false,
            });
        }
    });
    wait("the apply point passed", || tai_now() > t(apply));
    (t(apply), index, 1)
}

/// Voids the command in `slot`, as one that missed its deadline on an
/// engine that counts no more, and so contradicts every engine that
/// applied it. The index of the decision.
fn void(replicas: &[Replica], slot: Slot) -> u64 {
    let decide = Body::Decide {
        index: slot.1,
        verdicts: vec![Verdict::Stands, Verdict::Void(Void::Late)],
    };
    let decided = write(
        &current_thread(),
        leader(replicas),
        &entry(tai_now(), decide),
    );
    replicas.iter().for_each(contradicted);
    decided
}

fn contradicted(r: &Replica) {
    wait("the decision contradicts the engine", || {
        r.commands.timeline().lock().unwrap().diverged()
    });
}

/// Runs `replicas` with a leader until every engine but `out` commits a
/// tick, each with the params `params`.
fn back_on_air(replicas: &[Replica], out: Option<usize>, params: u64) {
    let mut lanes = fences(replicas);
    let splices = [Splice::new(0, rate(), 1, false)];
    let lead_min = 100 * mfdk_replica::observe::COMMIT_NS + TIMING.guard();
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = Stop(&stop);
        let first = Harness.first_index_from(rate(), tai_now());
        let mut takers = Vec::new();
        for r in replicas {
            let (splices, stop) = (&splices, &stop);
            takers.push(start(s, r, first, stop));
            s.spawn(move || {
                let leading: (_, _, &[u16], Passes<'_>) = (rate(), lead_min, &[], &|_, _, _| true);
                r.lead(&schedule(), splices, leading, stop)
            });
        }
        let deadline = Instant::now() + STUCK;
        loop {
            assert!(Instant::now() < deadline, "the set stays off air");
            let k = Harness.first_index_from(rate(), tai_now() + 20 * MS);
            let mut hashes = [u64::MAX; 3];
            for (hash, rx) in hashes.iter_mut().zip(&mut takers) {
                while tai_now() < t(k + 1) {
                    match rx.take(k) {
                        Take::Params(p) => {
                            *hash = *p;
                            break;
                        }
                        Take::Halted => break,
                        Take::Uncovered => std::thread::sleep(Duration::from_millis(1)),
                    }
                }
            }
            // A lane withholds a tick without params and asks nobody.
            let without = |e: usize| hashes[e] == u64::MAX && Some(e) != out;
            if (0..replicas.len()).any(without) {
                continue;
            }
            let digests = hashes.map(|h| u64::from(h == u64::MAX));
            let (committed, _) = decide_from(&mut lanes, k, t(k), digests, hashes);
            for (e, _) in committed.iter().enumerate().filter(|(_, c)| **c) {
                assert_eq!(hashes[e], params, "engine {e} commits tick {k}");
                assert_ne!(Some(e), out, "tick {k}");
            }
            let back = |(e, c): (usize, &bool)| match Some(e) == out {
                true => replicas[e].commands.timeline().lock().unwrap().diverged(),
                false => *c,
            };
            if committed.iter().enumerate().all(back) {
                break;
            }
        }
    });
    for (e, r) in replicas.iter().enumerate() {
        let diverged = r.commands.timeline().lock().unwrap().diverged();
        assert_eq!(diverged, Some(e) == out, "engine {e}");
    }
}

fn stop_all(replicas: Vec<Replica>) {
    for r in replicas {
        r.stop();
    }
}

/// Has `r` build a snapshot of its state.
fn snapshot(r: &Replica) {
    let applied = r.raft.metrics().borrow().last_applied;
    current_thread()
        .block_on(r.raft.trigger().snapshot())
        .unwrap();
    wait("the snapshot is built", || {
        r.raft.metrics().borrow().snapshot >= applied
    });
    println!(
        "{}",
        json!({"event": "taken", "snapshot": r.store.snapshot_index()})
    );
}

/// The `snapshot` of each record of `event`, in order of size.
fn snapshots(log: &Logged, event: &str) -> Vec<u64> {
    let mut at: Vec<_> = (log.of(event).iter())
        .filter_map(|r| r["snapshot"].as_u64())
        .collect();
    at.sort_unstable();
    at
}

/// The record of an engine that computed its timeline again from its store,
/// `sound` when that led to one the log agrees with.
fn recomputed(sound: bool, snapshot: &Value) -> Value {
    let msg = match sound {
        true => "a decision contradicted the timeline: computed again from the store",
        false => "a decision contradicted the timeline, and the store leads to no other",
    };
    json!({"msg": msg, "recomputed": sound, "snapshot": snapshot})
}

// A decision contradicts what every engine applied, so none has a state to
// give. Each computes its timeline again from its store and the set commits
// on without the voided command: from the log alone, and above a snapshot.
// A tick it read before counts as outdated, so none commits late.
#[test]
fn a_set_contradicted_on_every_engine_comes_back_from_its_own_stores() {
    if let Some(log) = logged("a_set_contradicted_on_every_engine_comes_back_from_its_own_stores") {
        let told = log.of("replica.recomputed");
        assert_eq!(told.len(), 6);
        let (bare, above) = told.split_at(3);
        assert_eq!(bare, vec![recomputed(true, &Value::Null); 3]);
        for r in above {
            assert!(r["snapshot"].is_u64(), "{r}");
            assert_eq!(*r, recomputed(true, &r["snapshot"]));
        }
        assert_eq!(
            snapshots(&log, "replica.recomputed"),
            snapshots(&log, "taken")
        );
        return;
    }
    for snapshots in [false, true] {
        let (_set, replicas, ..) = set();
        if snapshots {
            replicas.iter().for_each(snapshot);
        }
        let slot = applied(&replicas);
        void(&replicas, slot);
        back_on_air(&replicas, None, 5);
        for r in &replicas {
            let outdated = r.exchange.with(|c, _| c.outdated(slot.0));
            assert!(outdated, "a tick read with the voided command");
        }
        stop_all(replicas);
    }
}

// One engine took its snapshot between the command and its decision. Its
// store leads to no sound state, so it writes nothing, while the others
// come back.
#[test]
fn an_engine_with_a_snapshot_of_the_voided_command_stays_out() {
    if let Some(log) = logged("an_engine_with_a_snapshot_of_the_voided_command_stays_out") {
        let told = log.of("replica.recomputed");
        let (back, out): (Vec<_>, Vec<_>) = told.iter().partition(|r| r["recomputed"] == true);
        let sound = recomputed(true, &Value::Null);
        assert_eq!(back, [&sound, &sound]);
        assert_eq!(out.len(), 1, "told once: {out:?}");
        assert!(out[0]["snapshot"].is_u64(), "{out:?}");
        assert_eq!(*out[0], recomputed(false, &out[0]["snapshot"]));
        assert_eq!(
            snapshots(&log, "replica.recomputed"),
            snapshots(&log, "taken")
        );
        return;
    }
    let (_set, replicas, leader, _) = set();
    let out = (leader + 1) % 3;
    let slot = applied(&replicas);
    snapshot(&replicas[out]);
    void(&replicas, slot);
    back_on_air(&replicas, Some(out), 5);
    stop_all(replicas);
}

// The timeline of one engine alone is contradicted. The others commit, so it
// keeps its timeline and its divergence until it takes the state of one.
#[test]
fn an_engine_beside_a_donor_does_not_recompute() {
    let (_set, replicas, leads, _) = form(Set::unled());
    all_commit(&mut fences(&replicas), 0);
    let out = &replicas[(leads + 1) % 3];
    let slot = applied(&replicas);
    let decide = Body::Decide {
        index: slot.1,
        verdicts: vec![Verdict::Stands, Verdict::Void(Void::Late)],
    };
    let last = out.raft.metrics().borrow().last_applied.unwrap();
    let mut timeline = out.commands.timeline().lock().unwrap();
    let decide = entry(tai_now(), decide).encode().unwrap();
    timeline.apply(last, Some(&decide)).unwrap();
    assert!(timeline.diverged());
    drop(timeline);
    back_on_air(&replicas, Some((leads + 1) % 3), 9);
    stop_all(replicas);
}

// A command faulted on one engine alone, and the leader lets it stand before
// any engine commits. Computed again, it would fault here again with its
// verdict already in the log: the engine would halt for good, no longer
// diverged, and so never ask for another's state.
#[test]
fn an_engine_a_command_faulted_on_alone_does_not_recompute() {
    let (_set, replicas, leads, _) = set();
    let out = (leads + 1) % 3;
    let slot = applied(&replicas);
    let timeline = replicas[out].commands.timeline();
    timeline.lock().unwrap().halt(Stage::Derive, slot.0, None);
    let stands = Body::FaultVerdict { slot, void: None };
    write(
        &current_thread(),
        leader(&replicas),
        &entry(tai_now(), stands),
    );
    contradicted(&replicas[out]);
    back_on_air(&replicas, Some(out), 9);
    stop_all(replicas);
}

// As above, but a later command let the engine retry before the verdict, so
// its fault was over and it computed its timeline again while no engine
// committed. The command faults there again, and its verdict is in the log
// already. Beside the others, which commit, the engine diverges again, so it
// asks for the state of one.
#[test]
fn an_engine_that_faults_again_on_a_command_that_stands_diverges_again() {
    let (_set, replicas, leads, _) = set();
    let out = &replicas[(leads + 1) % 3];
    let slot = applied(&replicas);
    let timeline = out.commands.timeline();
    timeline.lock().unwrap().halt(Stage::Derive, slot.0, None);
    let stands = Body::FaultVerdict { slot, void: None };
    write(
        &current_thread(),
        leader(&replicas),
        &entry(tai_now(), stands),
    );
    contradicted(out);
    timeline.lock().unwrap().processed(slot.0);
    assert!(mfdk_replica::join::recompute(&out.store, timeline).unwrap());
    let mut c = timeline.lock().unwrap();
    let faults = Reduced {
        fault: Some(1),
        ..Reduced::default()
    };
    c.advance(slot.0, |_| false, |_| faults);
    assert_eq!(c.fault().unwrap().commands, Some((slot, slot)));
    assert!(!c.diverged());
    drop(c);
    back_on_air(&replicas, Some((leads + 1) % 3), 9);
    stop_all(replicas);
}

/// Where a fault falls: on the command in a slot, or on none, at a tick
/// after every engine committed some.
#[derive(Clone, Copy)]
enum On {
    Command(Slot),
    Nothing,
    /// As `Nothing`, on engines that have yet to take the set's state.
    NothingUnbuilt,
}

/// Halts the engines `halted` of `replicas` by a fault in `stage`, then runs
/// the set on for up to `turns` ticks: the others decide each, and the lanes
/// of the halted ones, whose reducers push no params, hand none over. The
/// first halted engine that stopped, and what with.
fn halt_while_others_run(
    replicas: &[Replica],
    (halted, stage, on): (&[usize], Stage, On),
    turns: u64,
) -> Option<(usize, mfdk_runtime::exit::Exit)> {
    common::leading(replicas, || {
        let mut lanes = fences(replicas);
        let mut tick = 0;
        if !matches!(on, On::Command(_)) {
            tick = all_commit(&mut lanes, tick);
        }
        let start = tai_now() + 20 * MS;
        for &e in halted {
            let mut c = replicas[e].commands.timeline().lock().unwrap();
            c.advance(start, |_| false, |_| Reduced::default());
            let at = match on {
                On::Command(slot) => slot.0,
                On::Nothing | On::NothingUnbuilt => start,
            };
            c.halt(stage, at, None);
            drop(c);
            if let On::NothingUnbuilt = on {
                replicas[e].built.store(false, Ordering::Release);
                replicas[e].exchange.with(|c, _| {
                    c.set_built(false, false);
                    c.diverge();
                });
            }
        }
        let (mut out, mut running) = (Vec::new(), Vec::new());
        for (e, lane) in lanes.into_iter().enumerate() {
            match halted.contains(&e) {
                true => out.push(lane),
                false => running.push(lane),
            }
        }
        for k in 0..turns {
            out.iter_mut().for_each(|lane| lane.1.turn(&Harness));
            let start = if k == 0 { start } else { tai_now() + 20 * MS };
            decide_from(&mut running, tick + k, start, [0; 3], [0; 3]);
            if running.is_empty() {
                std::thread::sleep(Duration::from_millis(20));
            }
            let stopped = |&e: &usize| Some((e, replicas[e].stopped()?));
            if let Some(stopped) = halted.iter().find_map(stopped) {
                return Some(stopped);
            }
        }
        None
    })
}

/// Ticks enough for a resync on a loaded host.
const LONG: u64 = 1500;
/// Ticks enough for the gate to grant several departures.
const SHORT: u64 = 100;

fn assert_resyncs(replicas: Vec<Replica>, out: usize, stage: Stage, on: On) {
    let stopped = halt_while_others_run(&replicas, (&[out], stage, on), LONG);
    let (_, exit) = stopped.expect("the engine halted alone left");
    assert_eq!(exit.code, 75, "{}", exit.message);
    assert!(exit.message.contains("diverged"), "{}", exit.message);
    stop_all(replicas);
}

// The leader lets a command stand that faulted on one engine alone. That
// engine's reducer pushes no params while it halts, so its lane hands over no
// tick to diverge on: it leaves for a resync all the same, with no later
// command, as a follower and as the leader.
#[test]
fn an_engine_a_command_faulted_on_alone_leaves_for_a_resync_without_another_command() {
    for (stage, leads) in [
        (Stage::Process, false),
        (Stage::Derive, false),
        (Stage::Process, true),
    ] {
        let set = Set::new(3, false);
        let replicas = start_set(&set);
        let lead = leader(&replicas).id;
        let out = replicas.iter().position(|r| (r.id == lead) == leads);
        let on = On::Command(applied(&replicas));
        assert_resyncs(replicas, out.unwrap(), stage, on);
    }
}

// A fault that falls on no command gets no verdict. An engine that halts on
// one while the others commit past its tick leaves for a resync too.
#[test]
fn an_engine_that_faults_alone_on_no_command_leaves_for_a_resync() {
    let set = Set::new(3, false);
    assert_resyncs(start_set(&set), 1, Stage::Process, On::Nothing);
}

// Restarted on the record of a crash, an engine with memory has yet to take a
// donor's state, which its tick thread does at a tick it processes: halted, it
// processes none. It leaves for a resync as one that is built does.
#[test]
fn an_engine_halted_before_it_took_the_sets_state_leaves_for_a_resync() {
    let set = Set::new(3, false);
    assert_resyncs(start_set(&set), 1, Stage::Process, On::NothingUnbuilt);
}

// Engine 1 halts for good, and engine 2 withdrew over one tick. The lane of 1
// hands over no tick, but tells of each it withholds, so 2 has what it waits
// for and commits with the others again.
#[test]
fn a_withdrawn_engine_comes_back_beside_a_halted_one() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let slot = applied(&replicas);
    let back = common::leading(&replicas, || {
        let mut lanes = fences(&replicas);
        let next = all_commit(&mut lanes, 0);
        let mut out = lanes.remove(1);
        {
            // Processed before, the command is not the fault's.
            let mut c = replicas[1].commands.timeline().lock().unwrap();
            let at = tai_now() + 20 * MS;
            c.advance(at, |_| false, |_| Reduced::default());
            c.processed(slot.0);
            c.halt(Stage::Process, slot.0, None);
        }
        let withdrawn = |r: &Replica| r.exchange.with(|c, _| c.withdrawn().is_some());
        replicas[2].exchange.with(|c, now| c.withdraw(now));
        (next..next + SHORT).any(|tick| {
            let start = tai_now() + 20 * MS;
            let end = start + 20 * MS;
            out.0.halted(&Held {
                tick,
                times: Times {
                    start,
                    end,
                    due: end,
                    earliest: end,
                    bound: end + TIMING.d,
                    withhold: end + TIMING.d + TIMING.w,
                },
                allowance: 0,
                digest: 0,
                may_commit_through: true,
                suspect: 0,
            });
            out.1.turn(&Harness);
            decide_from(&mut lanes, tick, start, [0; 2], [0; 2]);
            !withdrawn(&replicas[2])
        })
    });
    assert!(back, "engine 2 stayed withdrawn");
    stop_all(replicas);
}

// Beside one engine and a witness: the engine left commits, and the two are
// a majority without the one that leaves.
#[test]
fn an_engine_that_faults_alone_beside_a_witness_leaves_for_a_resync() {
    for command in [true, false] {
        let set = Set::new(2, true);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (replicas, _witness) = with_witness(&set, &runtime);
        let on = match command {
            true => On::Command(applied(&replicas)),
            false => On::Nothing,
        };
        assert_resyncs(replicas, 1, Stage::Process, on);
    }
}

// Halted on no command, a majority or every engine stays: the function is at
// fault, and a restart would fault again. So does one that committed nothing
// since it started, which would restart without end, whether it has its state
// or has diverged for the lack of one.
#[test]
fn engines_that_halt_on_a_shared_or_repeated_fault_do_not_leave() {
    for (halted, ran, built) in [
        (&[0, 1][..], true, true),
        (&[0, 1, 2], true, true),
        (&[1], false, true),
        (&[1], false, false),
    ] {
        let set = Set::new(3, false);
        let replicas = start_set(&set);
        let slot = applied(&replicas);
        let on = if ran {
            On::Nothing
        } else {
            // Processed before, the command is not the fault's.
            let mut c = replicas[1].commands.timeline().lock().unwrap();
            c.processed(slot.0);
            On::Command(slot)
        };
        if !built {
            replicas[1].built.store(false, Ordering::Release);
            replicas[1].exchange.with(|c, _| {
                c.set_built(false, false);
                c.diverge();
            });
        }
        // One that asks to leave is gone after little more than SHORT.
        let turns = if built { SHORT } else { 3 * SHORT };
        let stopped = halt_while_others_run(&replicas, (halted, Stage::Process, on), turns);
        assert!(stopped.is_none(), "{halted:?} {built}");
        let diverged = |r: &Replica| r.exchange.with(|c, _| c.diverged() && c.built());
        assert!(!replicas.iter().any(diverged), "{halted:?} {built}");
        stop_all(replicas);
    }
}

/// Where the fault every engine shares falls.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Shared {
    /// `process` panics on the state every engine started with.
    Panic,
    /// The command that sets 13 makes `process` panic.
    PanicOn13,
    /// Every engine starts with the record of a crash on no command.
    Crash,
    /// Every engine starts with the record of a crash on the command that
    /// sets 13, and `process` still panics on it.
    CrashOn13,
}

impl Shared {
    /// The fault falls on a command, whose Void ends the halt.
    fn on_command(self) -> bool {
        matches!(self, Shared::PanicOn13 | Shared::CrashOn13)
    }
}

/// The lane of each replica, and its tick thread's catch.
fn caught(replicas: &[Replica]) -> (Vec<Lane>, Vec<(Catch, Armed<'static>)>) {
    let mut engines = Vec::new();
    for r in replicas {
        let splice = Splice::new(0, rate(), 1, false);
        let applied = mfdk_rt::ring::ring(1).1;
        let of = (vec![splice], vec![true], 1);
        let (fence, decider, catch) =
            mfdk_runtime::replica::fence(r, of.0, of.1, of.2, applied, common::shadow());
        let armed = catch.arm().unwrap();
        engines.push(((fence, decider, r.exchange.clone()), catch, armed));
    }
    (engines.into_iter()).map(|(l, c, a)| (l, (c, a))).unzip()
}

/// The params of tick `k`, once the reducer has them; `None` for one it
/// halted.
fn params(rx: &mut Taker<u64>, k: u64) -> Option<u64> {
    loop {
        match rx.take(k) {
            Take::Uncovered if tai_now() < t(k + 1) => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Take::Params(p) => return Some(*p),
            _ => return None,
        }
    }
}

/// Decides tick `k` on the engines that `computed` it, with their params. A
/// lane hands over no tick the reducer halted. Whether each of them
/// committed it, and its params.
fn hand_over(lanes: &mut Vec<Lane>, computed: &[(usize, u64)], k: u64) -> (Vec<bool>, [u64; 3]) {
    let mut hashes = [0; 3];
    (computed.iter().zip(&mut hashes)).for_each(|((_, p), h)| *h = *p);
    let (running, mut halted): (Vec<_>, Vec<_>) =
        (lanes.drain(..).enumerate()).partition(|(e, _)| computed.iter().any(|c| c.0 == *e));
    halted.iter_mut().for_each(|(_, l)| l.1.turn(&Harness));
    let (order, mut decided): (Vec<_>, Vec<_>) = running.into_iter().unzip();
    let committed = match decided.is_empty() {
        true => Vec::new(),
        false => decide_from(&mut decided, k, t(k), [0; 3], hashes).0,
    };
    halted.extend(order.into_iter().zip(decided));
    halted.sort_by_key(|(e, _)| *e);
    lanes.extend(halted.into_iter().map(|(_, l)| l));
    (committed, hashes)
}

/// Runs every engine of `replicas` with its live reducer, its leader and a
/// tick thread's catch until all halted by `fault`, sends `set 9` once they
/// were halted for `halted`, and runs on until every engine commits a tick
/// computed with it, but one that leaves for a resync. No engine commits a tick while all are halted, and
/// none another content than its peers.
fn a_command_ends_the_halt_of(replicas: &[Replica], fault: Shared, halted: Duration) {
    let api = replicas[0].api.unwrap();
    let send = |to: u32| {
        let body = format!(r#"{{"args": {{"to": {to}}}}}"#);
        let key = format!("to{to}\r\nprefer: respond-async");
        // Sent again under its key, as a client does that is told to retry.
        let deadline = Instant::now() + STUCK;
        loop {
            let answer = keyed(api, "POST", "/api/v1/commands/set", &body, Some(&key));
            if answer.1["retryable"] != true || Instant::now() > deadline {
                return answer;
            }
            eprintln!("{fault:?}: {}", answer.1);
        }
    };
    let (mut lanes, mut catches) = caught(replicas);
    common::leading(replicas, || {
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let _stop = Stop(&stop);
            let first = Harness.first_index_from(rate(), tai_now());
            let mut takers: Vec<_> = replicas.iter().map(|r| start(s, r, first, &stop)).collect();
            let mut deadline = Instant::now() + halted + STUCK;
            let mut last = first;
            // From when `process` panics on 0, whether the fault fell, since
            // when every engine is halted by it, and the request.
            let mut faults_from = u64::MAX;
            let mut fell = matches!(fault, Shared::Crash | Shared::CrashOn13);
            let mut since = None;
            let mut asked = false;
            let mut sent: Option<std::thread::ScopedJoinHandle<'_, (u16, serde_json::Value)>> =
                None;
            loop {
                assert!(
                    Instant::now() < deadline,
                    "{fault:?}, halted since {since:?}: no tick with 9, answered {}, {:?}",
                    asked && sent.is_none(),
                    (replicas.iter())
                        .map(|r| r.exchange.with(|c, now| {
                            let held: Vec<_> = c.unresolved_here().collect();
                            (*c.own(), held, c.diverged(), c.faults(now))
                        }))
                        .collect::<Vec<_>>()
                );
                if sent.as_ref().is_some_and(|s| s.is_finished()) {
                    let (status, body) = sent.take().unwrap().join().unwrap();
                    assert!([200, 202].contains(&status), "{fault:?}: {status} {body}");
                }
                let k = last.max(Harness.first_index_from(rate(), tai_now() + 20 * MS));
                last = k + 1;
                let mut computed = Vec::new();
                for (e, rx) in takers.iter_mut().enumerate() {
                    let taken = params(rx, k);
                    let Some(p) = taken else { continue };
                    let (catch, armed) = &mut catches[e];
                    catch.call(armed, t(k), || {
                        let faults = p == 13 || (p == 0 && k >= faults_from);
                        fell |= faults;
                        assert!(!faults, "the function's own");
                        Outcome::Write
                    });
                    computed.push((e, p));
                }
                let (committed, hashes) = hand_over(&mut lanes, &computed, k);
                if computed.is_empty() {
                    // Before the fault fell, a slow host kept the params from
                    // every engine.
                    if fell {
                        since.get_or_insert_with(Instant::now);
                    }
                    let long = since.is_some_and(|s| s.elapsed() >= halted);
                    // A tick jumped over on a slow host can be the one 13
                    // applied on. The fault then falls on a later one, on no
                    // command, and waits for the next command as any other.
                    let faults = replicas[0].exchange.with(|c, now| c.faults(now));
                    let on_none = faults.iter().any(|(_, f)| f.commands.is_none());
                    if !asked && (!fault.on_command() || on_none) && long {
                        eprintln!("{fault:?}: 9 follows, faults {faults:?}");
                        asked = true;
                        deadline = Instant::now() + STUCK;
                        sent = Some(s.spawn(|| send(9)));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                let on_air: Vec<u64> = (committed.iter().zip(hashes))
                    .filter_map(|(c, h)| c.then_some(h))
                    .collect();
                assert!(
                    on_air.windows(2).all(|w| w[0] == w[1]),
                    "tick {k}: {hashes:?}"
                );
                let halts = fault == Shared::Crash || k >= faults_from;
                assert!(
                    !on_air.contains(&13) && !(halts && on_air.contains(&0)),
                    "tick {k}"
                );
                // An engine a slow host kept from the command past its deadline
                // lacks what the others applied, and leaves for a resync.
                let gone = |r: &&Replica| r.exchange.with(|c, _| c.diverged());
                let left = replicas.iter().filter(gone).count();
                let on = committed.iter().filter(|c| **c).count();
                let all = on > 0 && on + left >= replicas.len();
                if all && hashes[0] == 9 {
                    break;
                }
                // Voided: every engine resumed on the state before it, whether or
                // not a tick without params was seen here.
                if all && fell && fault.on_command() {
                    break;
                }
                if all && since.is_none() && sent.is_none() && faults_from == u64::MAX {
                    match fault {
                        Shared::PanicOn13 => sent = Some(s.spawn(|| send(13))),
                        Shared::CrashOn13 => {}
                        _ => faults_from = k + 1,
                    }
                }
            }
        });
    });
}

/// Records a crash of `process` at tick start `at` in the store of each of
/// `engines` engines of `set`, as a process that died left it, in a tick that
/// applied `applied`.
fn crash(set: &Set, engines: u32, at: u64, applied: &[[u8; 16]]) {
    use mfdk_rt::fault::{Record, Stage};
    for k in 0..engines {
        let dir = set.path(&k.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let (record, _) = Record::open(&dir.join("fault")).unwrap();
        let mut armed = record.arm().unwrap();
        let entered = armed.enter(Stage::Process, at, None, applied);
        entered.write().unwrap();
    }
}

/// How long the engines stay halted before the command: past the lead cap
/// and the lead of [`TIMING`].
const HALTED: Duration = Duration::from_secs(12);

/// [`a_command_ends_the_halt_of`] a set of three engines, or of two beside a
/// witness.
fn a_command_ends(fault: Shared, witness: bool) {
    let engines = 3 - u32::from(witness);
    let set = Set::new(engines, witness);
    if fault == Shared::Crash {
        crash(&set, engines, tai_now(), &[]);
    }
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (mut replicas, _witness) = match witness {
        true => {
            let (replicas, witness) = with_witness(&set, &runtime);
            (replicas, Some(witness))
        }
        false => (start_set(&set), None),
    };
    if fault == Shared::CrashOn13 {
        let term = leader(&replicas).raft.metrics().borrow().current_term;
        let apply = t(Harness.first_index_from(rate(), tai_now()));
        let set_13 = commands(apply, term, &[(Cmd::Set { to: 13 }, apply)]);
        write(&runtime, leader(&replicas), &enable());
        write(&runtime, leader(&replicas), &set_13);
        stop_all(replicas);
        crash(&set, engines, apply, &[[1; 16]]);
        replicas = (0..engines).map(|k| again(&set, k)).collect();
    }
    a_command_ends_the_halt_of(&replicas, fault, HALTED);
    stop_all(replicas);
}

// A fault every engine shares halts the whole set, so no engine processes a
// tick to estimate the time from. The next command ends the halt all the
// same, however long it lasted, with three engines and with two beside a
// witness; one the fault falls on is voided, which ends it too.
#[test]
fn a_command_ends_a_panic_every_engine_shares() {
    a_command_ends(Shared::Panic, false);
    a_command_ends(Shared::Panic, true);
}

#[test]
fn a_command_ends_a_crash_every_engine_restarted_on() {
    a_command_ends(Shared::Crash, false);
    a_command_ends(Shared::Crash, true);
}

#[test]
fn a_command_every_engine_panics_on_is_voided() {
    a_command_ends(Shared::PanicOn13, false);
    a_command_ends(Shared::PanicOn13, true);
}

#[test]
fn a_command_every_engine_crashed_on_is_voided() {
    a_command_ends(Shared::CrashOn13, false);
    a_command_ends(Shared::CrashOn13, true);
}

// A command ends a halt every engine shares, and the others process its tick
// first: the engine still to process it has not faulted alone, and stays.
#[test]
fn an_engine_behind_the_others_as_a_command_ends_their_halt_does_not_leave() {
    let set = Set::new(3, false);
    crash(&set, 3, tai_now(), &[]);
    let replicas = start_set(&set);
    let (at, index, position) = applied(&replicas);
    let on = On::Command((at - 1, index, position));
    let stopped = halt_while_others_run(&replicas, (&[1], Stage::Process, on), SHORT);
    assert!(stopped.is_none(), "{:?}", stopped.map(|(_, e)| e.message));
    assert!(!replicas[1].exchange.with(|c, _| c.diverged()));
    stop_all(replicas);
}

// One engine panics on every tick no command applies on, while commands keep
// coming, each due within the lead cap of the one before. The others process
// the ticks between, so it faulted alone and leaves; each command would end
// its halt for one tick only.
#[test]
fn an_engine_that_panics_between_a_stream_of_commands_leaves() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let term = leader(&replicas).raft.metrics().borrow().current_term;
    write(&current_thread(), leader(&replicas), &enable());
    let now = tai_now();
    let first = Harness.first_index_from(rate(), now + TIMING.cap + TIMING.guard());
    let applies: Vec<u64> = (0..6).map(|i| first + i * 200).collect();
    assert!(t(first + 200) - t(first) < TIMING.cap);
    let stream: Vec<_> = (applies.iter().zip(20..))
        .map(|(k, to)| (Cmd::Set { to }, t(*k)))
        .collect();
    write(
        &current_thread(),
        leader(&replicas),
        &commands(now, term, &stream),
    );
    let (mut lanes, mut catches) = caught(&replicas);
    common::leading(&replicas, || {
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let _stop = Stop(&stop);
            let start_at = Harness.first_index_from(rate(), tai_now());
            let mut takers: Vec<_> = (replicas.iter())
                .map(|r| start(s, r, start_at, &stop))
                .collect();
            let mut last = start_at;
            let mut committed = false;
            while !replicas[1].exchange.with(|c, _| c.diverged()) {
                let k = last.max(Harness.first_index_from(rate(), tai_now() + 20 * MS));
                last = k + 1;
                assert!(k < applies[4], "a command is still to come, and it stays");
                let mut computed = Vec::new();
                for (e, rx) in takers.iter_mut().enumerate() {
                    let Some(p) = params(rx, k) else { continue };
                    let (catch, armed) = &mut catches[e];
                    let faulty = e == 1 && committed && k > first && !applies.contains(&k);
                    catch.call(armed, t(k), || {
                        assert!(!faulty, "the engine's own");
                        Outcome::Write
                    });
                    computed.push((e, p));
                }
                let (on, _) = hand_over(&mut lanes, &computed, k);
                committed |= on == [true; 3];
            }
            assert!(committed, "it left for its fault");
        });
    });
    assert!(!replicas[0].exchange.with(|c, _| c.diverged()));
    assert!(!replicas[2].exchange.with(|c, _| c.diverged()));
    stop_all(replicas);
}

// The same where the engine's reducer has yet to take the command.
#[test]
fn an_engine_about_to_take_the_command_that_ends_a_halt_does_not_leave() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let term = leader(&replicas).raft.metrics().borrow().current_term;
    write(&current_thread(), leader(&replicas), &enable());
    let now = tai_now();
    let apply = t(Harness.first_index_from(rate(), now + TIMING.cap + TIMING.guard()));
    let nine = commands(now, term, &[(Cmd::Set { to: 9 }, apply)]);
    let index = write(&current_thread(), leader(&replicas), &nine);
    let pends = |r: &Replica| {
        let c = r.commands.timeline().lock().unwrap();
        c.pending_of(index).next().is_some()
    };
    wait("the command pends on every engine", || {
        replicas.iter().all(pends)
    });
    wait("it is due", || tai_now() + TIMING.g > apply);
    let stopped = halt_while_others_run(&replicas, (&[1], Stage::Process, On::Nothing), SHORT);
    assert!(stopped.is_none(), "{:?}", stopped.map(|(_, e)| e.message));
    assert!(!replicas[1].exchange.with(|c, _| c.diverged()));
    stop_all(replicas);
}

// The leader is lost right after its decision hit every engine: the two
// that stay elect one and come back. An entry one of them learned late keeps
// both off air until a leader decides it.
#[test]
fn a_contradicted_set_that_loses_its_leader_comes_back() {
    let (set, mut replicas, leader, _) = set();
    void(&replicas, applied(&replicas));
    replicas.remove(leader).stop();
    for r in &replicas {
        r.raft.runtime_config().elect(true);
    }
    back_on_air(&replicas, None, 5);
    formed(&replicas, &set.ids());
    stop_all(replicas);
}

// An engine restarts on its store between the decision and the first tick
// of the others: its start and their timelines computed again lead to one
// state.
#[test]
fn an_engine_restarted_on_its_store_agrees_with_those_that_recomputed() {
    let (set, mut replicas, leader, _) = set();
    let decided = void(&replicas, applied(&replicas));
    let slot = (leader + 1) % 3;
    replicas.remove(slot).stop();
    replicas.insert(slot, again(&set, slot as u32));
    wait("it applied its log", || {
        let applied = replicas[slot].raft.metrics().borrow().last_applied;
        applied.is_some_and(|a| a.index >= decided)
    });
    back_on_air(&replicas, None, 5);
    stop_all(replicas);
}

// Two engines and a witness, which holds no state to take either.
#[test]
fn two_contradicted_engines_and_a_witness_come_back() {
    let set = Set::new(2, true);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (replicas, _witness) = with_witness(&set, &runtime);
    void(&replicas, applied(&replicas));
    back_on_air(&replicas, None, 5);
    stop_all(replicas);
}

/// What a reducer made of a log: each tick's params, `None` for a tick
/// halted, and the outcome of each command.
type Made = (Vec<Option<u64>>, Vec<(u64, CommandId, Admitted)>);

/// Reduces ticks `0..end` of a running set's log twice: on a live
/// reducer over a timeline of its own, and on a joiner's replay copy
/// seeded from the leader's store, which takes each tick once the live
/// reducer reduced through it, and not before. Both hold `entries` of the
/// set's term at the log indices the set gave them; `verdict`, made from
/// the index of the last of them, is committed once both took tick `at`
/// or the copy faulted there.
/// Returns what the live reducer and the copy made, and the boundary of
/// the tick a fault failed the copy's attempt at, where it took no more.
fn live_and_replayed(
    entries: impl Fn(u64) -> Vec<Entry>,
    verdict: Option<(u64, &dyn Fn(u64) -> Entry)>,
    end: u64,
) -> (Made, Made, Option<u64>) {
    let (_set, replicas, leader, term) = set();
    let runtime = current_thread();
    let r = &replicas[leader];
    let live = Mutex::new(timeline());
    let both = |e: &Entry| {
        let index = write(&runtime, r, e);
        commit(&mut live.lock().unwrap(), index, e);
        index
    };
    both(&enable());
    let last = entries(term).iter().map(both).last().unwrap();
    let (mut reducer, mut rx) = reducer(&live);
    let at = (1 << 20, Domain::new("tick"), rate(), 1);
    let mut reduction = Reduction::<Counter>::new(&CONFIG, at, &Harness);
    let seed = r
        .seed()
        .unwrap()
        .expect("a store that purged nothing seeds");
    let mut copy = Reducing::new(seed, &mut reduction).unwrap();
    let through = || live.lock().unwrap().product().0;
    let mut params = (Vec::new(), Vec::new());
    let mut faulted = None;
    // The live reducer records no tick its commands halt, so the copy may
    // take a tick only some ticks after the live reducer reduced it: the
    // live reducer runs on past `end` until the copy took every tick.
    for k in 0..end + 16 {
        let next = params.1.len() as u64;
        if next == end {
            break;
        }
        if faulted.is_none() && t(next) > through() {
            let early = copy
                .advance(t(next), through(), |_| false, || 0, None)
                .unwrap();
            assert!(!early, "tick {next} taken before the live reducer's");
        }
        let reduced = run(&mut reducer, &mut rx, &live, k..k + 1, |_| false);
        params.0.extend(reduced.into_iter().filter(|_| k < end));
        while faulted.is_none() && (params.1.len() as u64) < end.min(k + 1) {
            let j = params.1.len() as u64;
            if t(j) > through() {
                break;
            }
            // The copy holds what the live timeline applied before it
            // takes a tick, as a replica's horizon reads it; the deadline
            // only ends a stuck test.
            let applied = || live.lock().unwrap().applied();
            let deadline = Instant::now() + STUCK;
            loop {
                match copy.advance(t(j), through(), |_| false, applied, None) {
                    Ok(true) => break,
                    Ok(false) => {
                        assert!(Instant::now() < deadline, "tick {j} not taken");
                        copy.catch_up(&r.store, applied()).unwrap();
                    }
                    Err(Failed::Fault { at, .. }) => {
                        faulted = Some(at);
                        break;
                    }
                    Err(e) => panic!("{e:?}"),
                }
            }
            if faulted.is_none() {
                params.1.push(copy.params().copied());
            }
            if let Some((_, verdict)) = verdict.filter(|(at, _)| *at == j) {
                both(&verdict(last));
            }
        }
    }
    if faulted.is_none() {
        assert_eq!(params.1.len() as u64, end, "the copy took every tick");
    }
    let outcomes = (live.lock().unwrap().take_outcomes(), copy.take_outcomes());
    for r in replicas {
        r.stop();
    }
    ((params.0, outcomes.0), (params.1, outcomes.1), faulted)
}

// A replay holds every entry the live reducer took commands from before
// it takes a tick. The live timeline keeps the index it applied last
// under its own lock, while the log's metrics report an apply later: here
// the timeline applies an entry the metrics never report, as they do not
// yet in the moment after an apply, and the replica's horizon names it.
// The log is shut down first, so nothing it applies moves the metrics.
#[test]
fn a_replicas_horizon_is_the_entry_its_live_timeline_applied_last() {
    let set = Set::new(1, false);
    let r = set.engine(0, [7; 32]).unwrap();
    formed(std::slice::from_ref(&r), &set.ids());
    current_thread().block_on(r.raft.shutdown()).unwrap();
    let metrics = || r.raft.metrics().borrow().clone();
    let applied = || metrics().last_applied.map_or(0, |id| id.index);
    let index = applied();
    let next = LogId::new(
        CommittedLeaderId::new(metrics().current_term, r.id),
        index + 1,
    );
    r.commands
        .timeline()
        .lock()
        .unwrap()
        .apply(next, None)
        .unwrap();
    assert_eq!(r.horizon().1, index + 1);
    assert_eq!(applied(), index);
    r.stop();
}

// A joiner's replay copies the commands the log committed: they reduce
// the state it was seeded with, and each tick's params derive from it as
// on the live reducer. A command changes them from its apply point on, a
// command that fails, here on arguments that do not decode, changes
// nothing and is recorded as the live reducer records it, and the valid
// command after it applies at its apply point. A fault in `derive` halts
// the live reducer's ticks from its tick until the next command applies,
// and fails the copy's attempt there: its next core lies past the tick,
// with the set's outcome.
#[test]
fn a_replay_derives_each_ticks_params_as_the_live_reducer_does() {
    let entries = |term| {
        let mut e = commands(
            0,
            term,
            &[
                (Cmd::Set { to: 5 }, t(2)),
                (Cmd::Set { to: 3 }, t(3)),
                (Cmd::Add { by: 2 }, t(4)),
                (Cmd::Set { to: u32::MAX }, t(6)),
                (Cmd::Set { to: 1 }, t(8)),
            ],
        );
        if let Body::Commands(cmds) = &mut e.body {
            cmds[1].0.args = vec![0xff; 3];
        }
        vec![e]
    };
    let (live, replayed, faulted) = live_and_replayed(entries, None, 10);
    let (n, five, seven) = (None, Some(5), Some(7));
    let params = [
        Some(0),
        Some(0),
        five,
        five,
        seven,
        seven,
        n,
        n,
        Some(1),
        Some(1),
    ];
    assert_eq!(live.0, params);
    let failed: Vec<_> = (live.1.iter())
        .filter(|(_, _, a)| *a != Admitted::Yes)
        .map(|(_, id, a)| (*id, *a))
        .collect();
    assert_eq!(
        failed,
        [(CommandId([2; 16]), Admitted::Refused("args_invalid"))]
    );
    assert_eq!(faulted, Some(t(6)));
    assert_eq!(replayed.0, live.0[..6]);
}

// A fault in `derive` that the set voids restores the live reducer's state
// from before the faulted tick: from the Void's apply point on, it derives
// the params from that state, no longer from the voided command's. The
// copy fails its attempt at the fault, so the next core carries the Void.
#[test]
fn a_fault_void_restores_the_state_and_a_replay_copy_fails_at_the_fault() {
    let entries = |term| {
        let cmds = [
            (Cmd::Set { to: 5 }, t(2)),
            (Cmd::Set { to: u32::MAX }, t(4)),
        ];
        vec![commands(0, term, &cmds)]
    };
    let void = |index| {
        let slot = (t(4), index, 1);
        entry(
            0,
            Body::FaultVerdict {
                slot,
                void: Some((Stage::Derive, t(6))),
            },
        )
    };
    let (live, replayed, faulted) = live_and_replayed(entries, Some((4, &void)), 9);
    let (n, five) = (None, Some(5));
    assert_eq!(
        live.0,
        [Some(0), Some(0), five, five, n, n, five, five, five]
    );
    assert_eq!(faulted, Some(t(4)));
    assert_eq!(replayed.0, live.0[..4]);
}

// A fault in `reduce` halts the live reducer from its tick and fails the
// replay copy's attempt there, as a fault in `derive` does.
#[test]
fn a_fault_in_reduce_fails_a_replay_copy_where_it_halts_the_live_reducer() {
    let entries = |term| {
        let cmds = [(Cmd::Set { to: 5 }, t(2)), (Cmd::Park { at: 3 }, t(4))];
        vec![commands(0, term, &cmds)]
    };
    let (live, replayed, faulted) = live_and_replayed(entries, None, 7);
    let (n, five) = (None, Some(5));
    assert_eq!(live.0, [Some(0), Some(0), five, five, n, n, n]);
    assert_eq!(faulted, Some(t(4)));
    assert_eq!(replayed.0, live.0[..4]);
}

// Under a timing whose apply guard w + 2g is shorter than the arming
// window, an engine reduces a tick only once its apply deadline, its
// start less the guard, has passed: an entry committed before that is in
// time, so a tick reduced sooner could miss it. No tick's params are on
// the ring before its deadline, whenever the test looks.
#[test]
fn an_engine_reduces_no_tick_before_its_apply_deadline() {
    let (_set, replicas, leader, _) = set();
    let runtime = current_thread();
    let short = mfdk_replica::contact::Timing {
        w: 100 * MS,
        g: 100 * MS,
        ..TIMING
    };
    assert!(short.guard() < W_ARM_NS);
    // Known on every engine long before its apply deadline under the
    // timing before it, so each takes it.
    let now = tai_now();
    let from = now + TIMING.cap + TIMING.guard();
    let body = Body::Timing {
        timing: short,
        apply_ns: from,
    };
    write(&runtime, &replicas[leader], &entry(now, body));
    wait("every engine takes the timing", || {
        replicas
            .iter()
            .all(|r| r.exchange.with(|c, _| c.timing(from)) == short)
    });
    let first = Harness.first_index_from(rate(), from);
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = Stop(&stop);
        let mut takers: Vec<_> = replicas.iter().map(|r| start(s, r, first, &stop)).collect();
        let deadline = Instant::now() + Duration::from_secs(30);
        for k in first..first + 10 {
            for (e, rx) in takers.iter_mut().enumerate() {
                while matches!(rx.take(k), Take::Uncovered) {
                    assert!(
                        Instant::now() < deadline,
                        "engine {e}: tick {k} not covered"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                // Read after the take saw the tick covered, so no sooner
                // than the reducer read the clock to reduce it.
                let seen = tai_now();
                let early = (t(k) - short.guard()).saturating_sub(seen);
                assert_eq!(early, 0, "engine {e}: tick {k} reduced {early} ns early");
            }
        }
    });
    for r in replicas {
        r.stop();
    }
}

// An engine hands its lane the margin of the timing entry in force at
// each tick's start, from the tick the entry applies to and with the
// params of that tick: a raise reaches no tick before it. The M in force
// now, which a joiner sizes its read window by, moves at the same point.
#[test]
fn an_engine_hands_its_lane_the_margin_in_force_at_each_tick() {
    let (_set, replicas, leader, _) = set();
    let runtime = current_thread();
    let raised = mfdk_replica::contact::Timing {
        m: TIMING.m + 20 * MS,
        ..TIMING
    };
    let now = tai_now();
    let apply = Harness.first_index_from(rate(), now + TIMING.cap + TIMING.guard());
    let body = Body::Timing {
        timing: raised,
        apply_ns: t(apply),
    };
    write(&runtime, &replicas[leader], &entry(now, body));
    wait("every engine takes the timing", || {
        replicas
            .iter()
            .all(|r| r.exchange.with(|c, _| c.timing(t(apply))) == raised)
    });
    let first = apply - 3;
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = Stop(&stop);
        let mut takers: Vec<_> = replicas.iter().map(|r| start(s, r, first, &stop)).collect();
        let deadline = Instant::now() + Duration::from_secs(30);
        for k in first..apply + 3 {
            for (e, rx) in takers.iter_mut().enumerate() {
                while matches!(rx.take(k), Take::Uncovered) {
                    assert!(
                        Instant::now() < deadline,
                        "engine {e}: tick {k} not covered"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                let m = if k < apply { TIMING.m } else { raised.m };
                assert_eq!(rx.margin(k), Some(m), "engine {e} tick {k}");
            }
        }
    });
    for r in replicas {
        r.stop();
    }
}

// A raise every engine learns past its apply deadline stays unresolved:
// each lane keeps the M it ran at, while the committed timing, alike on
// every engine, judges the inputs, so an input whose history fits the old
// M but not the raised one is absent from the raise's apply point. The
// same raise committed in time reaches the lanes from its apply point.
#[test]
fn a_late_raise_judges_the_inputs_and_leaves_the_lanes_their_margin() {
    if let Some(log) = logged("a_late_raise_judges_the_inputs_and_leaves_the_lanes_their_margin") {
        let refused = log.of("input.refused").swap_remove(0);
        let ns = |name: &str| refused[name].as_u64().unwrap();
        let (history, need) = (ns("history_ns"), ns("need_ns"));
        assert!(history < need);
        let reason = "history_short";
        let msg = format!("input 0 does not take its committed flow: {reason}");
        let short = serde_json::json!({"msg": msg, "input": 0, "reason": reason, "history_ns": history, "need_ns": need});
        assert_eq!(refused, short);
        return;
    }
    // At no margin the old timing clears the build lead at a known tick.
    let mut set = Set::new(3, false);
    set.local = |_| mfdk_replica::contact::Timing { m: 0, ..TIMING };
    set.starting = (set.local)(0);
    let old = set.starting;
    let (_set, replicas, leader, _) = form(set);
    let runtime = current_thread();
    let raised = mfdk_replica::contact::Timing {
        m: old.m + 150 * MS,
        ..old
    };
    let spec = InputSpec {
        name: "in".into(),
        flow: "flow".into(),
        format: Format::Video,
        events: false,
        rate: rate(),
        offset: 0,
        floor: None,
        fill: Fill::Black,
        constant: vec![],
        channels: 0,
        formats: vec![],
        frame: None,
    };
    let need = |m| Fit::new(&schedule(), m).need(&spec, None);
    let history_ns = need(old.m) + 10 * MS;
    assert!(history_ns < need(raised.m));
    let now = tai_now();
    let history = Body::InputHistory {
        input: 0,
        history_ns,
        apply_ns: 0,
    };
    // Its apply deadline, w + 2g before it, passed before it commits.
    let late = Harness.first_index_from(rate(), now + 1000 * MS);
    assert!(t(late) < now + raised.guard());
    let in_time = Harness.first_index_from(rate(), now + old.cap + old.guard());
    let raise = |k| Body::Timing {
        timing: raised,
        apply_ns: t(k),
    };
    for body in [history, raise(late), raise(in_time)] {
        write(&runtime, &replicas[leader], &entry(now, body));
    }
    wait("every engine applies both raises", || {
        replicas.iter().all(|r| {
            let applied = r.commands.timeline().lock().unwrap();
            applied.observed().timing_at(t(late)) == Some(raised)
                && r.exchange.with(|c, _| c.timing(t(in_time))) == raised
        })
    });
    assert!(
        replicas
            .iter()
            .all(|r| r.exchange.with(|c, _| c.timing(t(late))) == old)
    );
    // At 50 Hz the old margin needs three tick ends to clear the
    // build lead. A timely raise can clear it at the apply tick itself.
    for r in &replicas {
        for (now, minimum, expected, margin) in [
            (t(late), 0, late + 2, old.m),
            (t(in_time), 0, in_time, raised.m),
            (t(in_time - 1), 0, in_time, raised.m),
            (t(late), in_time + 1, in_time + 1, raised.m),
        ] {
            let mut lane = schedule();
            let first = r.first_tick(&mut lane, now, minimum).unwrap();
            let delivered = r.exchange.with(|c, _| c.timing(t(first)).m);
            assert_eq!(first, expected);
            assert_eq!(delivered, margin);
            assert_eq!(lane.timing().margin, delivered);
            assert_eq!(lane.times(first).unwrap().due, t(first + 1) + delivered);
            assert!(matches!(
                lane.next(first, now),
                Some(mfdk_rt::schedule::Next::Wait { due, .. })
                    if due >= now + mfdk_replica::leader::BUILD_NS
            ));
        }
    }
    let first = late - 3;
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = Stop(&stop);
        let mut takers: Vec<_> = replicas
            .iter()
            .map(|r| reading(s, r, first, &stop, vec![spec.clone()]))
            .collect();
        let mut absent = vec![false; takers.len()];
        let deadline = Instant::now() + Duration::from_secs(30);
        for k in first..in_time + 3 {
            for (e, rx) in takers.iter_mut().enumerate() {
                while matches!(rx.take(k), Take::Uncovered) {
                    assert!(
                        Instant::now() < deadline,
                        "engine {e}: tick {k} not covered"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                while let Some(c) = rx.change(k) {
                    absent[e] = c.state == InputState::Absent;
                }
                // The set's initial timing, M 0, which the leader entered at
                // formation, can apply between the two raises: the input is
                // then live again until the second one, as expected, so it
                // is read only around the two apply points.
                if k < late + 3 || k >= in_time {
                    assert_eq!(absent[e], k >= late, "engine {e} tick {k} absent");
                }
                let m = if k < in_time { old.m } else { raised.m };
                assert_eq!(rx.margin(k), Some(m), "engine {e} tick {k}");
            }
        }
    });
    for r in replicas {
        r.stop();
    }
}

// While every engine's reduce, then its derive, does not return, the log
// still commits and applies an entry on every engine, and each fence's
// decider still answers: the function's code runs with the timeline
// unlocked.
#[test]
fn a_reduce_or_derive_that_blocks_holds_up_no_log_apply_and_no_fence_answer() {
    let (_set, replicas, leader, term) = set();
    let runtime = current_thread();
    let now = tai_now();
    let first = Harness.first_index_from(rate(), now);
    let apply = Harness.first_index_from(rate(), now + TIMING.cap + TIMING.w + 2 * TIMING.g);
    let parks = [
        (Cmd::Park { at: 0 }, t(apply)),
        (Cmd::Park { at: 1 }, t(apply + 1)),
    ];
    for e in [enable(), commands(now, term, &parks)] {
        write(&runtime, &replicas[leader], &e);
    }
    let applied = |r: &Replica| {
        r.raft
            .metrics()
            .borrow()
            .last_applied
            .map_or(0, |l| l.index)
    };
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = Stop(&stop);
        let _takers: Vec<_> = replicas.iter().map(|r| start(s, r, first, &stop)).collect();
        for (tick, gate) in [(0, &REDUCE), (1, &DERIVE)] {
            let _open = gate.opener();
            wait("every engine parks", || gate.parked() >= 3);
            let far = tai_now() + 3600 * 1_000_000_000;
            let add = commands(tai_now(), term, &[(Cmd::Add { by: 1 }, far)]);
            let index = write(&runtime, &replicas[leader], &add);
            wait("every engine applies", || {
                replicas.iter().all(|r| applied(r) >= index)
            });
            let mut fences = fences(&replicas);
            let decided = s.spawn(move || common::decide(&mut fences, tick, [0; 3]));
            wait("every decider answers", || decided.is_finished());
        }
    });
    for r in replicas {
        r.stop();
    }
}

// A state's `Default` can take long to construct. Its type, which every
// encode and decode of the state reads, holds the defaults of its fields
// and is built once, so an encode, a decode and a load of a stored
// product construct none.
#[test]
fn encoding_and_loading_a_state_construct_no_default() {
    use common::function::{St, defaults};
    use mfdk_describe::declare::Vocabulary;
    let at = (1 << 20, Domain::new("tick"), rate(), 1);
    let mut reduction = Reduction::<Counter>::new(&CONFIG, at, &Harness);
    // Built here, or first on another test's thread.
    St::ty();
    let before = defaults();
    let bytes = St { value: 7 }.encode().unwrap();
    assert_eq!(St::decode(&bytes).unwrap(), St { value: 7 });
    reduction.load(&bytes).unwrap();
    assert_eq!(defaults() - before, 0);
}

// Every engine of a set took a failed read into its memory in one tick, each
// another one. No engine is left whose memory the set could take, so each
// starts again from the initial memory: its reducer thread offers
// it to the tick thread, and what goes on air next holds nothing of the reads.
#[test]
fn a_set_whose_every_memory_holds_a_misread_goes_on_from_the_initial_one() {
    const MISREAD: u64 = 1 << 32;
    let (_set, replicas, _, _) = set();
    for r in &replicas {
        r.exchange.with(|c, _| c.set_stateless(false));
    }
    let mut lanes = fences(&replicas);
    let splices = [Splice::new(0, rate(), 1, false)];
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let _stop = Stop(&stop);
        let mut next = Harness.first_index_from(rate(), tai_now());
        let mut engines = Vec::new();
        for r in &replicas {
            let (splices, stop) = (&splices, &stop);
            engines.push((start_class3(s, r, next, stop), Box::new(Counter::default())));
            s.spawn(move || {
                let leading: (_, _, &[u16], Passes<'_>) =
                    (rate(), TIMING.lead_min(), &[], &|_, _, _| true);
                r.lead(&schedule(), splices, leading, stop)
            });
        }
        let deadline = Instant::now() + STUCK;
        let mut misread = None;
        loop {
            assert!(Instant::now() < deadline, "off air, misread in {misread:?}");
            let k = Harness.first_index_from(rate(), tai_now() + 20 * MS);
            // Whether each engine computed tick `k`.
            let mut ran = [false; 3];
            for (ran, ((rx, plans), state)) in ran.iter_mut().zip(&mut engines) {
                for tick in next..=k {
                    let taken = loop {
                        match rx.take(tick) {
                            Take::Uncovered if Instant::now() < deadline => {
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            taken => break matches!(taken, Take::Params(_)),
                        }
                    };
                    plans.take(tick, state);
                    state.sum += u64::from(taken);
                    *ran = taken;
                }
            }
            next = k + 1;
            if ran != [true; 3] {
                continue;
            }
            let hashes = [0, 1, 2].map(|e: usize| engines[e].1.sum);
            let Some(misread) = misread else {
                let (committed, _) = decide_from(&mut lanes, k, t(k), [0; 3], hashes);
                if committed == [true; 3] {
                    // The next tick: each lane withholds it itself, and tells
                    // of it with the ticks after it.
                    for (e, (_, state)) in (1..).zip(&mut engines) {
                        state.sum += e * MISREAD;
                    }
                    misread = Some(next);
                }
                continue;
            };
            if k == misread {
                continue;
            }
            let end = t(k + 1);
            let times = Times {
                start: t(k),
                end,
                due: end,
                earliest: end,
                bound: end + TIMING.d,
                withhold: end + TIMING.d + TIMING.w,
            };
            let told = [t(misread + 1); 3];
            let (committed, _) = decide_after(&mut lanes, k, times, [0; 3], told);
            if let Some(e) = committed.iter().position(|c| *c) {
                assert!(
                    hashes[e] < MISREAD,
                    "engine {e} plays a misread at tick {k}"
                );
                break;
            }
        }
    });
    for r in replicas {
        r.stop();
    }
}

/// Set in the child process of
/// [`a_crash_in_reduce_on_a_replicas_reducer_thread_is_recorded`].
const CHILD: &str = "MFDK_REDUCER_CHILD";

// A replica's reducer thread, `reducer::run`, arms a slot of the
// replica's fault record and enters each `reduce` call on it: a command
// whose `reduce` aborts the process is recorded there, in `reduce`, with
// the one command the call applied, before the process dies. The run is
// a child process, whose set keeps its stores under the parent's
// directory.
#[test]
fn a_crash_in_reduce_on_a_replicas_reducer_thread_is_recorded() {
    let name = "a_crash_in_reduce_on_a_replicas_reducer_thread_is_recorded";
    if std::env::var_os(CHILD).is_some() {
        // No core file: the child dies on purpose.
        let none = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `none` is a valid rlimit.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) }, 0);
        // A stuck child dies of SIGALRM instead of hanging the case.
        // SAFETY: alarm only schedules the signal.
        unsafe { libc::alarm(180) };
        let (_set, replicas, leader, term) = set();
        let runtime = current_thread();
        let now = tai_now();
        let first = Harness.first_index_from(rate(), now);
        let apply = Harness.first_index_from(rate(), now + TIMING.cap + TIMING.w + 2 * TIMING.g);
        // `at` 5 aborts the process in reduce.
        let park = commands(now, term, &[(Cmd::Park { at: 5 }, t(apply))]);
        for e in [enable(), park] {
            write(&runtime, &replicas[leader], &e);
        }
        // The handler writes the record installed last, the last
        // engine's, so that engine runs the reducer.
        let replica = replicas.last().unwrap();
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let mut taker = start(s, replica, first, &stop);
            let mut k = first;
            loop {
                match taker.take(k) {
                    Take::Uncovered => std::thread::sleep(Duration::from_millis(1)),
                    _ => k += 1,
                }
            }
        });
    }
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, "1")
        .env("TMPDIR", dir.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.signal(), Some(libc::SIGABRT), "{stderr}");
    // Engine 2, the last of the three `set` starts.
    let record = (std::fs::read_dir(dir.path()).unwrap())
        .map(|e| e.unwrap().path().join("2").join("fault"))
        .find(|f| f.exists())
        .expect("the last engine's store");
    let recorded = mfdk_rt::fault::Record::open(&record).unwrap().1;
    let recorded = recorded.expect("the crash is recorded");
    assert_eq!(recorded.cause, mfdk_rt::fault::Cause::Signal(libc::SIGABRT));
    let call = recorded.call.expect("in a call");
    assert_eq!((call.stage, call.count), (mfdk_rt::fault::Stage::Reduce, 1));
}

/// Set in the child process of
/// [`a_crash_in_reduce_on_a_replay_copy_is_recorded`].
const COPY_CHILD: &str = "MFDK_REPLAY_COPY_CHILD";

// A joiner's replay thread enters each `reduce` and `derive` call of its
// copy of the commands on its slot, as the reducer thread does: a
// command whose `reduce` aborts the process is recorded in `reduce`, at
// the tick the copy took it and with the one command the call applied.
#[test]
fn a_crash_in_reduce_on_a_replay_copy_is_recorded() {
    let name = "a_crash_in_reduce_on_a_replay_copy_is_recorded";
    if std::env::var_os(COPY_CHILD).is_some() {
        // No core file: the child dies on purpose.
        let none = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `none` is a valid rlimit.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) }, 0);
        // A stuck child dies of SIGALRM instead of hanging the case.
        // SAFETY: alarm only schedules the signal.
        unsafe { libc::alarm(180) };
        let (_set, replicas, leader, term) = set();
        let runtime = current_thread();
        // `at` 5 aborts the process in reduce.
        let cmds = [(Cmd::Set { to: 5 }, t(2)), (Cmd::Park { at: 5 }, t(4))];
        let mut last = 0;
        for e in [enable(), commands(0, term, &cmds)] {
            last = write(&runtime, &replicas[leader], &e);
        }
        // The handler writes the record installed last, the last
        // engine's, so the copy enters its calls there.
        let mut armed = replicas.last().unwrap().record.arm().unwrap();
        let at = (1 << 20, Domain::new("tick"), rate(), 1);
        let mut reduction = Reduction::<Counter>::new(&CONFIG, at, &Harness);
        let r = &replicas[leader];
        let seed = r
            .seed()
            .unwrap()
            .expect("a store that purged nothing seeds");
        let mut copy = Reducing::new(seed, &mut reduction).unwrap();
        copy.catch_up(&r.store, last).unwrap();
        for k in 0..8 {
            let taken = copy.advance(t(k), u64::MAX, |_| false, || last, Some(&mut armed));
            assert!(taken.unwrap(), "tick {k} taken");
        }
        panic!("park 5 did not abort the process");
    }
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(COPY_CHILD, "1")
        .env("TMPDIR", dir.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.signal(), Some(libc::SIGABRT), "{stderr}");
    // Engine 2, the last of the three `set` starts.
    let record = (std::fs::read_dir(dir.path()).unwrap())
        .map(|e| e.unwrap().path().join("2").join("fault"))
        .find(|f| f.exists())
        .expect("the last engine's store");
    let recorded = mfdk_rt::fault::Record::open(&record).unwrap().1;
    let recorded = recorded.expect("the crash is recorded");
    let call = recorded.call.as_ref().expect("in a call");
    let stage = (call.stage, call.tick, call.count);
    assert_eq!(stage, (mfdk_rt::fault::Stage::Reduce, t(4), 1));
    // The Set, applied at tick 2: a restart on the state that applied it
    // halts there.
    assert!(call.last.is_some());
    assert_eq!(recorded.halts(call.last), Some(t(4)));
}

// An error in `derive` on a joiner's copy fails the attempt at that tick
// instead of halting the copy there: the set may not share the fault, and
// a copy that held the command back would hand off a state the set never
// had. The next attempt asks for a core past the faulted tick.
#[test]
fn a_derive_fault_in_a_replay_copy_fails_the_attempt_and_the_next_core_is_past_it() {
    let (_set, replicas, leader, term) = set();
    let runtime = current_thread();
    let cmds = [
        (Cmd::Set { to: u32::MAX }, t(2)),
        (Cmd::Set { to: 5 }, t(4)),
    ];
    let mut last = 0;
    for e in [enable(), commands(0, term, &cmds)] {
        last = write(&runtime, &replicas[leader], &e);
    }
    let at = (1 << 20, Domain::new("tick"), rate(), 1);
    let mut reduction = Reduction::<Counter>::new(&CONFIG, at, &Harness);
    let r = &replicas[leader];
    let seed = r
        .seed()
        .unwrap()
        .expect("a store that purged nothing seeds");
    let mut copy = Reducing::new(seed, &mut reduction).unwrap();
    copy.catch_up(&r.store, last).unwrap();
    for k in 0..2 {
        let taken = copy.advance(t(k), u64::MAX, |_| false, || last, None);
        assert!(taken.unwrap(), "tick {k} taken");
    }
    let faulted = copy.advance(t(2), u64::MAX, |_| false, || last, None);
    assert!(
        matches!(faulted, Err(Failed::Fault { stage: Stage::Derive, at }) if at == t(2)),
        "{faulted:?}"
    );
    let seed = r.seed().unwrap().unwrap();
    let request = class3::core_request(&seed, None, Some(t(2)));
    assert!(request.horizon > t(2), "the next core is past the fault");
}

/// Set in the child processes of
/// [`a_joiner_restarted_on_a_replayed_crash_takes_a_core_past_it`]: the
/// path of the record a restarted run starts from, empty in the first run.
const JOIN_CHILD: &str = "MFDK_JOIN_CHILD";

// A joiner whose replayed `process` died of a fatal signal the set did
// not share restarts and joins again. The record is a replay's, so it
// halts nothing; the next attempt asks for a core past the recorded tick,
// so its copy does not run that call again and holds the state the set
// has, the Set the crashed tick applied included. Each run is a child whose
// replay thread takes a set's log into a copy and runs `process`, entered
// as `replay::run` enters it, from the core's horizon on, as a copy
// installed from the donor's core does; it aborts at tick 4 alone.
#[test]
fn a_joiner_restarted_on_a_replayed_crash_takes_a_core_past_it() {
    let name = "a_joiner_restarted_on_a_replayed_crash_takes_a_core_past_it";
    if let Some(record) = std::env::var_os(JOIN_CHILD) {
        // No core file: the child dies on purpose.
        let none = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `none` is a valid rlimit.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) }, 0);
        // A stuck child dies of SIGALRM instead of hanging the case.
        // SAFETY: alarm only schedules the signal.
        unsafe { libc::alarm(180) };
        let (_set, replicas, leader, term) = set();
        let runtime = current_thread();
        let cmds = [(Cmd::Set { to: 3 }, t(2)), (Cmd::Set { to: 5 }, t(4))];
        let mut last = 0;
        for e in [enable(), commands(0, term, &cmds)] {
            last = write(&runtime, &replicas[leader], &e);
        }
        // The handler writes the record installed last, the last
        // engine's, so the replay thread enters its calls there.
        let mut armed = replicas.last().unwrap().record.arm().unwrap();
        armed.replaying();
        let recorded = (!record.is_empty()).then(|| {
            let opened = mfdk_rt::fault::Record::open(std::path::Path::new(&record));
            opened.unwrap().1.expect("the crash's record")
        });
        let at = (1 << 20, Domain::new("tick"), rate(), 1);
        let mut reduction = Reduction::<Counter>::new(&CONFIG, at, &Harness);
        let r = &replicas[leader];
        let seed = r
            .seed()
            .unwrap()
            .expect("a store that purged nothing seeds");
        let request = class3::core_request(&seed, recorded.as_ref(), None);
        let mut copy = Reducing::new(seed, &mut reduction).unwrap();
        copy.catch_up(&r.store, last).unwrap();
        for k in 0..8 {
            let taken = copy.advance(t(k), u64::MAX, |_| false, || last, Some(&mut armed));
            assert!(taken.unwrap(), "tick {k} taken");
            if t(k) < request.horizon {
                continue;
            }
            let params = *copy.params().expect("the copy halts nothing");
            let _call = armed.enter(mfdk_rt::fault::Stage::Process, t(k), None, &[]);
            if (k, params) == (4, 5) {
                std::process::abort();
            }
        }
        assert_eq!(copy.params(), Some(&5), "the copy holds the set's state");
        return;
    }
    let run = |record: &std::path::Path| {
        let dir = tempfile::tempdir().unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(JOIN_CHILD, record)
            .env("TMPDIR", dir.path())
            .output()
            .unwrap();
        (out, dir)
    };
    let (out, dir) = run(std::path::Path::new(""));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.signal(), Some(libc::SIGABRT), "{stderr}");
    // Engine 2, the last of the three `set` starts.
    let record = (std::fs::read_dir(dir.path()).unwrap())
        .map(|e| e.unwrap().path().join("2").join("fault"))
        .find(|f| f.exists())
        .expect("the last engine's store");
    let recorded = mfdk_rt::fault::Record::open(&record).unwrap().1;
    let recorded = recorded.expect("the crash is recorded");
    let call = recorded.call.as_ref().expect("the record names the call");
    assert_eq!(
        (call.stage, call.tick, call.replay),
        (mfdk_rt::fault::Stage::Process, t(4), true)
    );
    // The live reducer of the restarted joiner halts nothing on it either.
    assert_eq!(recorded.halts(call.last), None);
    let (out, _dir) = run(&record);
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "the restarted joiner runs on: {text}");
    assert!(text.contains("1 passed"), "{name} did not run: {text}");
}
