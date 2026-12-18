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
