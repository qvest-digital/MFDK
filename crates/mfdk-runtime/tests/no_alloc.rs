//! The fence of a replica's lane runs on its tick thread: it hands each
//! tick to its decider and takes the answer without allocating, and,
//! built with RealtimeSanitizer, without locking or blocking.

mod common;

use common::{Set, decide, fences, formed};
use mfdk_rt::gate::Counting;
use mfdk_runtime::replica::Replica;

#[global_allocator]
static ALLOC: Counting = Counting;

#[test]
fn the_fence_decides_without_allocating() {
    let set = Set::new(3, false);
    let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    let mut fences = fences(&replicas);
    let (mut allocations, mut committed) = (0, 0);
    for tick in 0..200 {
        let (decided, n) = decide(&mut fences, tick, [0, 0, 0]);
        allocations += n;
        committed += u32::from(decided == [true; 3]);
        if committed == 3 {
            break;
        }
    }
    assert_eq!(committed, 3, "the set committed too few ticks");
    assert_eq!(allocations, 0);
    drop(fences);
    for r in replicas {
        r.stop();
    }
}

// The reducer pushes new params at every tick, more than the rings hold:
// the tick thread takes each and hands the one it replaced back, never
// allocating or freeing, while the reducer frees what comes back.
#[test]
fn the_tick_thread_takes_the_reducers_params_without_allocating() {
    use common::function::{Cmd, Config, Counter, commands, commit, enable, timeline};
    use mfdk_describe::describe::Domain;
    use mfdk_rt::gate::rt;
    use mfdk_rt::params::{PENDING, feed};
    use mfdk_runtime::reducer::Reducer;
    use mfdk_time::{Harness, IndexMath, Rate};

    let rate = Rate::new(50, 1).unwrap();
    let t = |k: u64| Harness.time_of(rate, k);
    let ticks = 2 * PENDING as u64;
    let mut c = timeline();
    commit(&mut c, 1, &enable());
    let (feeder, mut taker) = feed();
    let config = Config { level: 0 };
    let at = (1 << 20, Domain::new("tick"), rate);
    let mut r = Reducer::<Counter>::new(&[], &config, at, &Harness, feeder, 0).unwrap();
    let mut allocations = 0;
    for k in 0..ticks {
        commit(
            &mut c,
            2 + k,
            &commands(0, 1, &[(Cmd::Add { by: 1 }, t(k))]),
        );
        r.step(&mut c, k, t(k), |_| false);
        assert!(r.push(k, t(k), t(k)));
        let (taken, n) = rt(|| taker.take(k).copied());
        assert_eq!(taken, Some(k + 1));
        allocations += n;
    }
    assert_eq!(allocations, 0);
}
