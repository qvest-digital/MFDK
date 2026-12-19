//! The witness installs an engine leader's snapshot without holding its
//! function state: the heap it needs does not grow with that state. This
//! binary holds one test, so the allocator counts its allocations alone.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use mfdk_replica::contact::Timing;
use mfdk_replica::entry::{Body, Entry};
use mfdk_replica::state::{State, StateMachine};
use mfdk_replica::store::Store;
use mfdk_replica::timeline::Commands;
use mfdk_replica::wire::SNAPSHOT_CHUNK;
use mfdk_replica::witness::{BOUND, Timings};
use openraft::storage::RaftStateMachine;
use openraft::{CommittedLeaderId, LogId, SnapshotMeta};
use tokio::io::AsyncWriteExt;

/// The system allocator, counting the bytes live and their peak.
struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(by: usize) {
    PEAK.fetch_max(LIVE.fetch_add(by, Relaxed) + by, Relaxed);
}

// SAFETY: every call goes to the system allocator with the arguments it
// was given, so the system allocator's guarantees hold; the counters only
// observe.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds alloc's contract for `layout`.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            grew(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        // SAFETY: the caller passes a block this allocator returned.
        unsafe { System.dealloc(p, layout) };
        LIVE.fetch_sub(layout.size(), Relaxed);
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: the caller upholds realloc's contract for `p`.
        let q = unsafe { System.realloc(p, layout, size) };
        if !q.is_null() {
            grew(size);
            LIVE.fetch_sub(layout.size(), Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const MS: u64 = 1_000_000;

// A function state of 256 MiB, four times the witness's memory, streams
// in in the chunks openraft sends. The witness's heap grows by less than
// one chunk, it takes the timing, and its store keeps a few bytes.
#[tokio::test]
async fn an_engine_snapshot_far_past_the_witness_memory_installs_in_a_small_heap() {
    const STATE: u64 = 256 << 20;
    let mut c = Commands::new(BTreeMap::new(), [1; 32], Default::default());
    let timing = Timing {
        w: 30 * MS,
        g: 9 * MS,
        d: 12 * MS,
        m: 0,
        cap: 70 * MS,
    };
    let change = Entry {
        e_ns: 0,
        floor_ns: 0,
        body: Body::Timing {
            timing,
            apply_ns: 1,
        },
    };
    let at = LogId::new(CommittedLeaderId::new(1, 1), 1);
    c.apply(at, Some(&change.encode().unwrap())).unwrap();
    c.advance(1, |_| false, |_| Vec::new());
    let empty = c.encode();
    c.advance(1, |_| false, |_| vec![0x5a]);
    let one = c.encode();
    // The function state's length is the first byte the two differ in.
    let len_at = empty.iter().zip(&one).position(|(a, b)| a != b).unwrap();
    assert_eq!(
        [&empty[..len_at], &[1, 0x5a], &empty[len_at + 1..]].concat(),
        one
    );
    let len = postcard::to_stdvec(&(STATE as usize)).unwrap();
    let chunk = vec![0x5a; SNAPSHOT_CHUNK];

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), BOUND).unwrap();
    let timings = Timings::default();
    let mut sm = StateMachine::new(store.clone(), timings.clone()).unwrap();
    let meta = SnapshotMeta {
        last_log_id: Some(at),
        snapshot_id: "1".into(),
        ..Default::default()
    };
    let base = LIVE.load(Relaxed);
    PEAK.store(base, Relaxed);

    let mut data = sm.begin_receiving_snapshot().await.unwrap();
    data.write_all(&[&empty[..len_at], &len[..]].concat())
        .await
        .unwrap();
    for _ in 0..STATE / SNAPSHOT_CHUNK as u64 {
        data.write_all(&chunk).await.unwrap();
    }
    data.write_all(&empty[len_at + 1..]).await.unwrap();
    data.shutdown().await.unwrap();
    sm.install_snapshot(&meta, data).await.unwrap();

    let peak = PEAK.load(Relaxed) - base;
    assert!(peak < SNAPSHOT_CHUNK, "the heap grew by {peak} bytes");
    assert_eq!(timings.observed().timing, c.observed().timing);
    assert_eq!(store.snapshot_index(), Some(1));
    assert!(store.bytes() < 4096, "{} bytes", store.bytes());
    let kept = std::fs::read(dir.path().join("snapshot")).unwrap();
    assert!(kept.ends_with(&timings.encode()));
}
