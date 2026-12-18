//! The live reducer: commands reach the params a tick reads from their
//! apply point on, in apply order, from a restored state, with a late
//! one held until the leader decides it; and on a running set, from the
//! log to each engine's params.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::function::{Cmd, Config, Counter, commands, commit, enable, entry, timeline};
use common::{Set, TIMING, formed};
use mfdk_describe::describe::Domain;
use mfdk_replica::entry::{Body, Verdict};
use mfdk_replica::exchange::tai_now;
use mfdk_replica::timeline::Commands;
use mfdk_rt::params::{Taker, feed};
use mfdk_rt::schedule::{Profile, Schedule, Timing};
use mfdk_runtime::reducer::{self, Reducer};
use mfdk_runtime::replica::Replica;
use mfdk_time::{Harness, IndexMath, Rate};

const CONFIG: Config = Config { level: 0 };

fn rate() -> Rate {
    Rate::new(50, 1).unwrap()
}

/// The start of tick `k`.
fn t(k: u64) -> u64 {
    Harness.time_of(rate(), k)
}

fn reducer(product: &[u8], first: u64) -> (Reducer<'static, Counter>, Taker<u64>) {
    let (feeder, taker) = feed();
    let at = (1 << 20, Domain::new("tick"), rate());
    let r = Reducer::new(product, &CONFIG, at, &Harness, feeder, first).unwrap();
    (r, taker)
}

/// Reduces ticks `ticks` with the entries `held` names held back, and
/// returns the params tick thread takes for each.
fn run(
    r: &mut Reducer<'_, Counter>,
    rx: &mut Taker<u64>,
    c: &mut Commands,
    ticks: std::ops::Range<u64>,
    held: impl Fn(u64) -> bool,
) -> Vec<u64> {
    ticks
        .map(|k| {
            r.step(c, k, t(k), &held);
            assert!(r.push(k, t(k), t(k)));
            *rx.take(k).unwrap()
        })
        .collect()
}

// A command at tick 5's start changes the params from tick 5 on; ticks
// before it run with the params of the state before it.
#[test]
fn a_command_changes_the_params_from_its_apply_point_on() {
    let mut c = timeline();
    commit(&mut c, 1, &enable());
    commit(&mut c, 2, &commands(0, 1, &[(Cmd::Set { to: 7 }, t(5))]));
    let (mut r, mut rx) = reducer(&[], 0);
    let params = run(&mut r, &mut rx, &mut c, 0..8, |_| false);
    assert_eq!(params, [0, 0, 0, 0, 0, 7, 7, 7]);
}

// Commands apply by apply point, then log position, then position in
// the entry, whatever order the log holds them in: the add at tick 3,
// logged after the set at tick 4, applies first; at tick 6 the entry
// logged first applies first.
#[test]
fn commands_apply_in_apply_order_not_log_order() {
    let mut c = timeline();
    commit(&mut c, 1, &enable());
    commit(&mut c, 2, &commands(0, 1, &[(Cmd::Set { to: 10 }, t(4))]));
    commit(&mut c, 3, &commands(0, 1, &[(Cmd::Add { by: 1 }, t(3))]));
    commit(&mut c, 4, &commands(0, 1, &[(Cmd::Set { to: 5 }, t(6))]));
    let tie = [(Cmd::Add { by: 2 }, t(6)), (Cmd::Add { by: 3 }, t(6))];
    commit(&mut c, 5, &commands(0, 1, &tie));
    let (mut r, mut rx) = reducer(&[], 0);
    let params = run(&mut r, &mut rx, &mut c, 0..7, |_| false);
    assert_eq!(params, [0, 0, 0, 1, 10, 10, 10]);
}

// A replica restored from a snapshot starts from the state it recorded,
// and applies only the commands the snapshot still holds pending.
#[test]
fn the_live_state_starts_from_the_snapshot_product() {
    let mut c = timeline();
    commit(&mut c, 1, &enable());
    let two = [(Cmd::Set { to: 4 }, t(2)), (Cmd::Add { by: 1 }, t(6))];
    commit(&mut c, 2, &commands(0, 1, &two));
    let (mut r, mut rx) = reducer(&[], 0);
    run(&mut r, &mut rx, &mut c, 0..4, |_| false);
    use mfdk_replica::state::State;
    let mut restored = timeline();
    restored.decode(&c.encode()).unwrap();
    let (mut r, mut rx) = reducer(restored.product().1, 4);
    let params = run(&mut r, &mut rx, &mut restored, 4..8, |_| false);
    assert_eq!(params, [4, 4, 5, 5]);
}

// An entry this replica holds unresolved, its commit known only after
// its apply deadline, is not applied at its apply point: the ticks from
// there run without it until the leader restamps it, and from the new
// apply point on with it.
#[test]
fn a_late_command_waits_for_the_leaders_decision() {
    let mut c = timeline();
    commit(&mut c, 1, &enable());
    commit(&mut c, 2, &commands(0, 1, &[(Cmd::Set { to: 3 }, t(2))]));
    let (mut r, mut rx) = reducer(&[], 0);
    let held = run(&mut r, &mut rx, &mut c, 0..5, |index| index == 2);
    assert_eq!(held, [0; 5]);
    let restamp = Verdict::Restamp {
        apply_ns: t(7),
        count: 1,
    };
    let decide = Body::Decide {
        index: 2,
        verdicts: vec![restamp],
    };
    commit(&mut c, 3, &entry(0, decide));
    let params = run(&mut r, &mut rx, &mut c, 5..9, |_| false);
    assert_eq!(params, [0, 0, 3, 3]);
}

// A fault in derive halts processing at the tick whose commands it
// derived from, and pushes no params for it: the fence withholds the
// halted tick, whatever params the tick thread still holds.
#[test]
fn a_fault_in_derive_halts_the_tick() {
    let mut c = timeline();
    commit(&mut c, 1, &enable());
    commit(
        &mut c,
        2,
        &commands(0, 1, &[(Cmd::Set { to: u32::MAX }, t(2))]),
    );
    let (mut r, mut rx) = reducer(&[], 0);
    let params = run(&mut r, &mut rx, &mut c, 0..3, |_| false);
    assert_eq!(params, [0, 0, 0]);
    assert!(!c.halts(t(1)) && c.halts(t(2)));
}

// Other threads read how far the live state is reduced: nothing before
// the first tick boundary, then each tick's start as it is reduced.
#[test]
fn the_reduced_through_bound_advances_with_each_tick() {
    let mut c = timeline();
    commit(&mut c, 1, &enable());
    let (mut r, mut rx) = reducer(&[], 3);
    let horizon = r.horizon();
    assert_eq!(horizon.through(), None);
    for k in 3..6 {
        run(&mut r, &mut rx, &mut c, k..k + 1, |_| false);
        assert_eq!(horizon.through(), Some(t(k)));
    }
}

/// Starts `replica`'s reducer from tick `first` on a thread of its own,
/// and returns the tick thread's end of its params.
fn start<'s>(
    s: &'s std::thread::Scope<'s, '_>,
    replica: &'s Replica,
    first: u64,
    stop: &'s AtomicBool,
) -> Taker<u64> {
    let (feeder, taker) = feed();
    let at = (1 << 20, Domain::new("tick"), rate());
    let r = Reducer::<Counter>::new(&[], &CONFIG, at, &Harness, feeder, first).unwrap();
    let timing = Timing {
        margin: 0,
        hold: TIMING.d,
        window: TIMING.w,
        compute: 0,
        jitter: 0,
    };
    let schedule = Schedule::new(Harness, rate(), 1, 1, false, Profile::Replicated, timing);
    let schedule = schedule.unwrap();
    s.spawn(move || reducer::run(r, replica, &schedule, first, stop));
    taker
}

// On a running set, a command the leader commits with an apply point at
// a tick's start reaches each engine's params from that tick on, and not
// before. Each engine reduces on a thread of its own from its apply
// deadline; the test takes each tick's params as its tick thread would.
#[test]
fn a_committed_command_reaches_every_engines_params_at_its_apply_point() {
    let set = Set::new(3, false);
    let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    let leader = replicas
        .iter()
        .find(|r| r.raft.metrics().borrow().current_leader == Some(r.id))
        .unwrap();
    let term = leader.raft.metrics().borrow().current_term;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // Far enough ahead that every engine knows the commit by its apply
    // deadline, w + 2g before it.
    let now = tai_now();
    let first = Harness.first_index_from(rate(), now);
    let apply = Harness.first_index_from(rate(), now + TIMING.cap + TIMING.w + 2 * TIMING.g);
    let at = t(apply);
    for e in [enable(), commands(now, term, &[(Cmd::Set { to: 9 }, at)])] {
        let written = runtime.block_on(leader.raft.client_write(e.encode().unwrap()));
        written.unwrap();
    }
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let mut takers: Vec<_> = replicas.iter().map(|r| start(s, r, first, &stop)).collect();
        let deadline = Instant::now() + Duration::from_secs(30);
        for k in first..apply + 3 {
            for (e, rx) in takers.iter_mut().enumerate() {
                let params = loop {
                    if let Some(p) = rx.take(k) {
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
        stop.store(true, Ordering::Release);
    });
    for r in replicas {
        r.stop();
    }
}
