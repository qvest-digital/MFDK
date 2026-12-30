//! A replica set's control plane in one process, over loopback TLS: three
//! lockstep engines, and two engines with a witness.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use common::logged::logged;
use common::{
    DATA_BYTES, KEY, Lane, MAX_STATE, MS, RECEIVER, SENDER, STUCK, Set, Stop, TIMING, TOLERANCE,
    again, all_commit, check_taken, connect, decide, decide_after, decide_apart, decide_apart_at,
    decide_at, decide_computed, decide_from, decide_hashed, fences, fences_hashing, formed, http,
    keyed, leading, start_set, tend, with_witness, with_witness_of,
};
use mfdk_describe::tick::Outcome;
use mfdk_nmos::connection::{Backend, State, patch};
use mfdk_replica::NodeId;
use mfdk_replica::contact::{PERIOD, Tick};
use mfdk_replica::depart::{Api, Class, Step};
use mfdk_replica::entry::{Body, Entry, Envelope};
use mfdk_replica::exchange::tai_now;
use mfdk_replica::kube::{Found, Marker, Memory};
use mfdk_replica::report::{Ballot, Kind, Names, Run};
use mfdk_replica::restart::Cause;
use mfdk_replica::store::{Store, store_bound};
use mfdk_replica::timeline::Slot;
use mfdk_replica::withhold::Branch;
use mfdk_rt::lane::{Fence, Held, POLL_NS};
use mfdk_rt::schedule::Times;
use mfdk_runtime::bounds::Failed;
use mfdk_runtime::catch::HALTED;
use mfdk_runtime::exit::{INVARIANT, REFUSED, UNREACHABLE};
use mfdk_runtime::replica::Replica;
use mfdk_runtime::verifier::{Hashed, Shadow};
use mfdk_time::Harness;
use openraft::{EntryPayload, RaftLogReader};
use serde_json::{Value, json};

type LogEntry = openraft::Entry<mfdk_replica::TypeConfig>;

/// The entries of `r`'s log, in index order.
fn log(r: &Replica) -> Vec<LogEntry> {
    let mut store = r.store.clone();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(store.try_get_log_entries(0..)).unwrap()
}

/// Whether `e` is the timing entry of [`TIMING`].
fn timing(e: &LogEntry) -> bool {
    let EntryPayload::Normal(bytes) = &e.payload else {
        return false;
    };
    matches!(Entry::decode(bytes).map(|e| e.body), Ok(Body::Timing { timing, .. }) if timing == TIMING)
}

// Slot 0 initialises the set alone; its leader enters the first timing
// entry, adds every other engine and promotes each as it catches up,
// until the three are voters. The timing entry is in every engine's log,
// ahead of the first configuration of more than one voter. An engine
// restarted on its store with another config hash is refused with
// exit 78.
#[test]
fn three_lockstep_engines_form_a_set() {
    let set = Set::new(3, false);
    let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    for r in &replicas {
        assert!(
            log(r).iter().any(timing),
            "no timing entry in {}'s log",
            r.id
        );
    }
    let first = log(&replicas[0]);
    let voters = |e: &LogEntry| matches!(&e.payload, EntryPayload::Membership(m) if m.voter_ids().count() > 1);
    assert!(first.iter().position(timing) < first.iter().position(voters));
    // Once the set is in contact, a tick every engine computed alike commits
    // on each. Ticks before that are withheld: a peer that held this voter
    // silent within g voids its echoes. Under the leader's naming, an engine
    // holding a tick gives evidence to one of a lower rank. On a tick the
    // first engine of the highest rank alone computed another digest, that
    // engine withholds, the engine ranked before every other commits, and an
    // engine between them commits on the first's digest. A doubt over an entry
    // that one of them alone has parts no digests: they name what the tick was
    // read with, alike here. Where every engine ranks the same, as when each
    // learned the naming late and so ranks itself last, none holds at a lower
    // rank than another, so none has evidence before the hold end and the
    // first to step there withholds. A withheld engine is evidence: one that
    // has evidence from every other when it steps at the hold end commits
    // through. Which engines have it depends on the order they step in, so an
    // engine withholds, and each that withholds does so at the hold end, never
    // on another's content. Ranks are read at the tick's start before and
    // after its decide. A tick across which they changed is decided again, and
    // so is one an engine withheld on an unverified clock, as one is with no
    // clock exchange of the last second: neither shows what the evidence
    // decides. No tick may have two digests committed. The engines hash the
    // tick's grain alike, so the leader diverges none of them for it.
    let mut fences = fences(&replicas);
    leading(&replicas, || {
        let deadline = Instant::now() + STUCK;
        let mut tick = 0;
        let named = || {
            let baseline = |r: &Replica| r.exchange.with(|c, now| c.baseline(now));
            replicas.iter().all(|r| baseline(r).is_some())
        };
        while decide(&mut fences, tick, [5, 5, 5]).0 != [true, true, true] || !named() {
            assert!(
                Instant::now() < deadline,
                "no tick committed under a naming"
            );
            tick += 1;
        }
        let ranks = |start: u64| -> Vec<u8> {
            let at = |r: &Replica| r.exchange.with(|c, _| c.rank(start));
            replicas.iter().map(at).collect()
        };
        loop {
            assert!(Instant::now() < deadline, "no tick decided on evidence");
            tick += 1;
            let start = tai_now() + 20 * MS;
            let before = ranks(start);
            let (top, low) = (before.iter().max().unwrap(), before.iter().min().unwrap());
            let odd = before.iter().position(|r| r == top).unwrap();
            let mut digests = [5; 3];
            digests[odd] = 6;
            let (decided, _) = decide_from(&mut fences, tick, start, digests, [5; 3]);
            // Lockstep holds only while every engine that commits a tick
            // commits the same digest.
            let committed: BTreeSet<_> =
                (0..3).filter(|&k| decided[k]).map(|k| digests[k]).collect();
            assert!(
                committed.len() <= 1,
                "two digests committed: {decided:?}, ranks {before:?}"
            );
            let branches: Vec<_> = fences.iter().map(|l| l.1.branch(0)).collect();
            if ranks(start) != before || branches.contains(&Some(Branch::Unproven)) {
                continue;
            }
            if low < top {
                let expected: Vec<bool> = (0..3).map(|k| k != odd).collect();
                assert_eq!(decided, expected, "ranks {before:?}: {branches:?}");
            } else {
                let expired = |(&d, b): (&bool, &Option<Branch>)| d || *b == Some(Branch::Expired);
                assert!(
                    decided.contains(&false) && decided.iter().zip(&branches).all(expired),
                    "ranks {before:?}: {decided:?} {branches:?}"
                );
            }
            break;
        }
    });
    // Each engine reports the key it computes under, which the leader
    // names a baseline by.
    for r in &replicas {
        let candidates = r.exchange.with(|c, now| c.candidates(now));
        assert!(!candidates.is_empty());
        assert!(
            candidates.iter().all(|c| c.key == Some(KEY)),
            "{candidates:?}"
        );
    }
    drop(fences);
    let mut replicas = replicas;
    replicas.pop().unwrap().stop();
    let e = set.engine(2, [8; 32]).err().expect("another config hash");
    assert_eq!(e.code, REFUSED, "{}", e.message);
    for r in replicas {
        r.stop();
    }
}

// Five or seven engines form a set and commit a tick alike. A majority of
// five is three, of seven four: with the others gone those left commit on,
// and with one more gone the rest commit nothing.
#[test]
fn five_lockstep_engines_commit_while_three_are_left() {
    commit_while_a_majority_is_left::<5, 3, 2>();
}

#[test]
fn seven_lockstep_engines_commit_while_four_are_left() {
    commit_while_a_majority_is_left::<7, 4, 3>();
}

fn commit_while_a_majority_is_left<const N: usize, const MAJORITY: usize, const FEWER: usize>() {
    let set = Set::new(N as u32, false);
    let mut replicas = start_set(&set);
    let mut lanes = fences(&replicas);
    let mut tick = 0;
    /// Decides ticks from `tick` on until every lane says `want`.
    fn until<const N: usize>(lanes: &mut [Lane], tick: &mut u64, want: bool) {
        let deadline = Instant::now() + STUCK;
        while decide(lanes, *tick, [0; N]).0 != [want; N] {
            assert!(Instant::now() < deadline, "{N} engines never all {want}");
            *tick += 1;
        }
        *tick += 1;
    }
    leading(&replicas, || until::<N>(&mut lanes, &mut tick, true));
    let leave = |lanes: &mut Vec<Lane>, replicas: &mut Vec<Replica>| {
        lanes.pop();
        replicas.pop().unwrap().stop();
    };
    for _ in MAJORITY..N {
        leave(&mut lanes, &mut replicas);
    }
    // Past the time the last reports of the engines gone hold a larger
    // majority together.
    std::thread::sleep(Duration::from_nanos(TIMING.w + 2 * TIMING.g));
    leading(&replicas, || until::<MAJORITY>(&mut lanes, &mut tick, true));
    leave(&mut lanes, &mut replicas);
    std::thread::sleep(Duration::from_nanos(TIMING.w + 2 * TIMING.g));
    leading(&replicas, || {
        for _ in 0..3 {
            assert_eq!(decide(&mut lanes, tick, [0; FEWER]).0, [false; FEWER]);
            tick += 1;
        }
    });
    drop(lanes);
    for r in replicas {
        r.stop();
    }
}

// The log of a leader that lost its majority only grows. The write that
// passes the store's bound is refused and ends the engine with exit 70,
// its store emptied, so its next start is not refused again.
#[test]
fn an_engine_whose_store_is_full_exits_70_and_starts_again() {
    let set = Set::new(3, false);
    let mut replicas = start_set(&set);
    let k = leader(&replicas);
    let r = replicas.remove(k);
    replicas.into_iter().for_each(Replica::stop);
    let body = Body::InputFlow {
        input: 0,
        digest: 0,
        definition: Some("x".repeat(100 << 10)),
        apply_ns: 0,
    };
    let entry = Entry {
        e_ns: 0,
        floor_ns: 0,
        body,
    };
    let bytes = entry.encode().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let deadline = Instant::now() + STUCK;
    let e = loop {
        if let Some(e) = r.stopped() {
            break e;
        }
        assert!(Instant::now() < deadline, "{} bytes held", r.store.bytes());
        // Nothing commits it, so only the append is waited for.
        let write = r.raft.client_write(bytes.clone());
        let _ = runtime
            .block_on(async { tokio::time::timeout(Duration::from_millis(20), write).await });
    };
    assert_eq!(e.code, INVARIANT, "{}", e.message);
    assert!(r.store.is_empty());
    r.stop();
    again(&set, k as u32).stop();
}

// Once formed() returns, the leader's newest configuration has one half
// and is applied, so a majority's logs hold it and any two engines elect
// without slot 0. Slot 0 grows the set through a joint configuration
// whose old half is slot 0 alone: two engines whose newest one is that
// never elect once slot 0 stops.
// Only slot 0 that created the bootstrap marker takes its start for the
// set's first. The other slots start on empty stores too, and so does a
// pod replaced under the running set: taken for first starts, an input
// whose ring history is short would exit 78 on each of them, and the pod
// would restart into the same refusal for good.
#[test]
fn only_slot_0_creating_the_marker_starts_the_set() {
    let set = Set::new(3, false);
    let mut replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    let starts: Vec<bool> = replicas.iter().map(|r| r.starts).collect();
    assert_eq!(starts, [true, false, false]);

    replicas.pop().expect("slot 2").stop();
    std::fs::remove_dir_all(set.path("2")).unwrap();
    // The listeners close as the stopped runtime's tasks drop.
    let deadline = Instant::now() + STUCK;
    let replaced = loop {
        match set.engine(2, [7; 32]) {
            Ok(r) => break r,
            Err(e) => assert!(Instant::now() < deadline, "{}", e.message),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        !replaced.starts,
        "a replaced slot took its start for the set's first"
    );
    replaced.stop();
    replicas.into_iter().for_each(Replica::stop);
}

#[test]
fn a_formed_set_holds_one_half_on_a_majority() {
    let set = Set::of("unbounded", 3, false);
    let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    let m = replicas[leader(&replicas)].raft.metrics().borrow().clone();
    let halves = m.membership_config.membership().get_joint_config();
    assert_eq!(halves.len(), 1, "a joint configuration: {halves:?}");
    let at = *m.membership_config.log_id();
    assert!(at <= m.last_applied, "{at:?} not applied");
    let holding = replicas
        .iter()
        .filter(|r| log(r).iter().any(|e| Some(e.log_id) == at))
        .count();
    assert!(2 * holding > replicas.len(), "{holding} of 3 hold {at:?}");
    for r in replicas {
        r.stop();
    }
}

// Once a formed set commits, each engine has logged the withhold branch
// of its output and logs it no more while the set commits: neither over
// ticks committed alike nor over ticks between them that commit through
// on evidence, as a tick does with an entry unresolved at its start or
// an input read that failed alike on every engine. A host that keeps the
// engines' threads off its CPUs past the timing makes them withhold, and
// log it, so a tick is compared only with one before it that all committed.
#[test]
fn a_committing_set_logs_its_withhold_branch_once() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let mut fences = fences(&replicas);
    leading(&replicas, || {
        let deadline = Instant::now() + STUCK;
        let mut tick = all_commit(&mut fences, 0);
        // Under a naming the engines rank apart, so a tick held with a
        // digest commits through.
        let named = || {
            let baseline = |r: &Replica| r.exchange.with(|c, now| c.baseline(now));
            replicas.iter().all(|r| baseline(r).is_some())
        };
        while decide(&mut fences, tick, [5; 3]).0 != [true; 3] || !named() {
            assert!(Instant::now() < deadline, "nothing committed through");
            tick += 1;
        }
        let logged = |fences: &[Lane]| -> Vec<Option<Branch>> {
            fences.iter().map(|l| l.1.branch(0)).collect()
        };
        let first = logged(&fences);
        assert!(
            first
                .iter()
                .all(|b| matches!(b, Some(Branch::Committed | Branch::Through))),
            "{first:?}"
        );
        let (mut last, mut alike) = (Some(first), 0);
        while alike < 300 {
            assert!(Instant::now() < deadline, "{alike} ticks compared");
            tick += 1;
            let digests = if alike % 3 == 2 { [5; 3] } else { [0; 3] };
            let committed = decide(&mut fences, tick, digests).0 == [true; 3];
            let now = committed.then(|| logged(&fences));
            if let (Some(last), Some(now)) = (&last, &now) {
                assert_eq!(now, last, "tick {tick}");
                alike += 1;
            }
            last = now;
        }
    });
    drop(fences);
    for r in replicas {
        r.stop();
    }
}

// A learner that reports another config hash, an instance configured
// otherwise, never votes: it refuses the group slot 0 leads, exit 78, and
// the learner of the leader's hash runs on.
#[test]
fn a_learner_of_another_config_hash_is_refused() {
    let set = Set::new(3, false);
    let replicas: Vec<Replica> = [[7; 32], [7; 32], [8; 32]]
        .into_iter()
        .zip(0..)
        .map(|(hash, k)| set.engine(k, hash).unwrap())
        .collect();
    let e = refused(&replicas[2]);
    assert_eq!(e.code, REFUSED, "{}", e.message);
    let m = replicas[0].raft.metrics().borrow().clone();
    let voters: BTreeSet<NodeId> = m.membership_config.membership().voter_ids().collect();
    assert_eq!(voters, BTreeSet::from([replicas[0].id]));
    assert!(replicas[1].stopped().is_none());
    for r in replicas {
        r.stop();
    }
}

/// How `r` stopped, once it did.
fn refused(r: &Replica) -> mfdk_runtime::exit::Exit {
    let deadline = Instant::now() + STUCK;
    loop {
        if let Some(e) = r.stopped() {
            return e;
        }
        assert!(Instant::now() < deadline, "{} ran on", r.id);
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A lockstep set of three engines of config hash `[7; 32]` whose engine
/// 2 is then replaced, as a roll recreates its pod: a fresh incarnation
/// of config hash `hash` on an emptied store, last of the replicas.
fn replaced(set: &Set, hash: [u8; 32]) -> Vec<Replica> {
    let mut replicas = start_set(set);
    let fresh = replace(set, &mut replicas, hash);
    replicas.push(fresh);
    replicas
}

/// Stops slot 2, the last of `replicas`, and starts a fresh incarnation of
/// config hash `hash` on its emptied store.
fn replace(set: &Set, replicas: &mut Vec<Replica>, hash: [u8; 32]) -> Replica {
    replicas.pop().unwrap().stop();
    std::fs::remove_dir_all(set.path("2")).unwrap();
    let deadline = Instant::now() + STUCK;
    loop {
        match set.engine(2, hash) {
            Ok(r) => break r,
            // The stopped engine's listeners close behind it.
            Err(e) if e.message.contains("in use") && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("{}", e.message),
        }
    }
}

// A roll that changes a `breaking` value restarts each engine under
// another config hash. The first it restarts refuses the group, exit 78,
// before it votes, and the others run on as the set, so the roll stops
// there.
#[test]
fn an_engine_restarted_under_another_config_hash_is_refused() {
    let set = Set::new(3, false);
    let replicas = replaced(&set, [8; 32]);
    let fresh = &replicas[2];
    let e = refused(fresh);
    assert_eq!(e.code, REFUSED, "{}", e.message);
    for r in &replicas[..2] {
        let m = r.raft.metrics().borrow().clone();
        let mut voters = m.membership_config.membership().voter_ids();
        assert!(!voters.any(|v| v == fresh.id), "{} votes", fresh.id);
        assert!(r.stopped().is_none());
    }
    for r in replicas {
        r.stop();
    }
}

// Restarted under the set's config hash, the engine's later incarnation
// is swapped in for its earlier one.
#[test]
fn an_engine_restarted_under_its_config_hash_is_swapped_in() {
    let set = Set::new(3, false);
    let replicas = replaced(&set, [7; 32]);
    let ids: BTreeSet<NodeId> = replicas.iter().map(|r| r.id).collect();
    formed(&replicas, &ids);
    assert!(replicas[2].stopped().is_none());
    for r in replicas {
        r.stop();
    }
}

// In a set of an unbounded component only the engine that started the
// set, slot 0 on an empty store, computes from the set's state. The
// others hold no state until a join hands them the set's, and no join
// runs in this process, so they withhold every tick while slot 0
// commits.
#[test]
fn only_the_engine_that_started_an_unbounded_set_commits() {
    let set = Set::of("unbounded", 3, false);
    let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    let missing: Vec<bool> = replicas
        .iter()
        .map(|r| !r.built.load(Ordering::Acquire))
        .collect();
    assert_eq!(missing, [false, true, true]);
    let mut fences = fences(&replicas);
    leading(&replicas, || {
        let deadline = Instant::now() + STUCK;
        let mut tick = 0;
        loop {
            let (decided, _) = decide(&mut fences, tick, [0, 0, 0]);
            assert_eq!(decided[1..], [false, false], "tick {tick}");
            if decided[0] {
                break;
            }
            assert!(Instant::now() < deadline, "slot 0 committed no tick");
            tick += 1;
        }
    });
    drop(fences);
    for r in replicas {
        r.stop();
    }
}

// The engine that started an unbounded set is lost before another took its
// state: nobody can hand it over, so the others ask for the initial one.
#[test]
fn an_unbounded_set_that_lost_its_only_state_asks_for_the_initial_one() {
    let set = Set::of("unbounded", 3, false);
    let mut replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    replicas.remove(0).stop();
    let mut fences = fences(&replicas);
    leading(&replicas, || {
        let deadline = Instant::now() + STUCK;
        let resets = |r: &Replica| r.exchange.with(|c, now| c.place_reset(now));
        for tick in 0.. {
            decide(&mut fences, tick, [0; 3]);
            if replicas.iter().any(resets) {
                break;
            }
            assert!(Instant::now() < deadline, "no engine asked for a reset");
        }
    });
    drop(fences);
    for r in replicas {
        r.stop();
    }
}

// Slot 0 restarted on a store emptied when full, after it held the set,
// finds the set's bootstrap marker and does not start the set again.
// Started anew, it would be the one voter of a set of its own and commit
// output computed from a Default state, while the set's other engines
// withhold. It waits in no configuration and withholds every tick, for
// ten times as long as slot 0 took to commit its first tick when it
// started the set, and at least 2 s. The other slots report another
// config hash: slot 0 hears them and starts the set, and stays its one
// voter, so its store fills alone.
#[test]
fn slot_0_restarted_on_its_emptied_store_never_starts_a_set_alone() {
    let set = Set::of("unbounded", 3, false);
    let started = Instant::now();
    let first = set.engine(0, [7; 32]).unwrap();
    let others: Vec<Replica> = (1..3).map(|k| set.engine(k, [8; 32]).unwrap()).collect();
    // As at startup, keep the lane closed until the log gives its timing.
    while first
        .commands
        .timeline()
        .lock()
        .unwrap()
        .observed()
        .starting
        .is_none()
    {
        assert!(started.elapsed() < STUCK, "no starting timing");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut lane = fences(std::slice::from_ref(&first));
    let mut tick = 0;
    leading(std::slice::from_ref(&first), || {
        while !decide(&mut lane, tick, [0; 3]).0[0] {
            assert!(started.elapsed() < STUCK, "no tick committed");
            tick += 1;
        }
    });
    let metrics = first.raft.metrics().borrow().clone();
    assert_eq!(
        metrics
            .membership_config
            .membership()
            .voter_ids()
            .collect::<Vec<_>>(),
        [first.id]
    );
    assert!(
        !first.exchange.with(|c, at| c.booked_majority(at)),
        "ready before promotion"
    );
    let took = started.elapsed();
    drop(lane);

    let hold = first.store.hold_purges();
    let body = Entry {
        e_ns: 0,
        floor_ns: 0,
        body: Body::InputFlow {
            input: 0,
            digest: 0,
            definition: Some("x".repeat(100 << 10)),
            apply_ns: 0,
        },
    }
    .encode()
    .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    for _ in 0..1000 {
        if runtime
            .block_on(first.raft.client_write(body.clone()))
            .is_err()
        {
            break;
        }
    }
    assert!(first.store.is_full());
    let e = first.stopped().expect("the log stopped");
    assert_eq!(e.code, INVARIANT, "{}", e.message);
    assert!(first.store.is_empty());
    drop(hold);
    first.stop();
    for r in others {
        r.stop();
    }

    // The listeners close as the stopped runtime's tasks drop.
    let deadline = Instant::now() + STUCK;
    let again = loop {
        match set.engine(0, [7; 32]) {
            Ok(r) => break r,
            Err(e) => assert!(Instant::now() < deadline, "{}", e.message),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut lane = fences(std::slice::from_ref(&again));
    let restarted = Instant::now();
    leading(std::slice::from_ref(&again), || {
        while restarted.elapsed() < (10 * took).max(Duration::from_secs(2)) {
            tick += 1;
            assert!(
                !decide(&mut lane, tick, [0; 3]).0[0],
                "tick {tick} committed"
            );
        }
    });
    let m = again.raft.metrics().borrow().clone();
    assert_eq!(m.membership_config.membership().voter_ids().count(), 0);
    assert_ne!(m.current_leader, Some(again.id));
    assert!(!again.built.load(Ordering::Acquire) && again.emptied);
    drop(lane);
    again.stop();
}

// An engine never runs unseated: an empty cluster id refuses its start
// with exit 78, as an unset one does.
#[test]
fn an_engine_without_a_cluster_id_is_refused() {
    let mut set = Set::new(3, false);
    set.cluster = "";
    let e = set.engine(0, [7; 32]).err().expect("an empty cluster id");
    assert_eq!(e.code, REFUSED, "{}", e.message);
    assert!(
        e.message.contains("MFDK_CLUSTER_ID is not set"),
        "{}",
        e.message
    );
}

// A restart record that slot 0 cannot read refuses its start with exit
// 78 and is kept: taken for none, it would forget the epochs heard.
#[test]
fn slot_0_with_an_unreadable_restart_record_is_refused() {
    let set = Set::new(3, false);
    std::fs::write(set.path("0").join("restart"), [0xff; 3]).unwrap();
    let e = set.engine(0, [7; 32]).err().expect("an unreadable record");
    assert_eq!(e.code, REFUSED, "{}", e.message);
}

// An exit in the middle of an emptying can leave the set's records
// without the restart record. Drawing a new incarnation empties the
// store, so slot 0 restarted on it is fresh; it finds the bootstrap
// marker, reports that and is in no configuration.
#[test]
fn slot_0_on_records_without_an_incarnation_takes_the_store_as_emptied() {
    let set = Set::new(3, false);
    let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    let deadline = Instant::now() + STUCK;
    while replicas[0].store.is_empty() {
        assert!(Instant::now() < deadline, "slot 0 wrote no record");
        std::thread::sleep(Duration::from_millis(10));
    }
    for r in replicas {
        r.stop();
    }
    std::fs::remove_file(set.path("0").join("restart")).unwrap();
    // The listeners close as the stopped runtime's tasks drop.
    let deadline = Instant::now() + STUCK;
    let again = loop {
        match set.engine(0, [7; 32]) {
            Ok(r) => break r,
            Err(e) => assert!(Instant::now() < deadline, "{}", e.message),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(again.emptied && again.store.is_empty());
    let m = again.raft.metrics().borrow().clone();
    assert_eq!(m.membership_config.membership().voter_ids().count(), 0);
    again.stop();
}

// Slot 0 at a set's first start enters the timing its first read of the
// inputs gives, not the one the others' contact cores hold until the log
// gives one, and creates the bootstrap marker carrying it, which a
// `Restart` enters again. The slots it adds take it from the log, so
// every member publishes one write lateness, and the inputs on the
// default floor from the marker, read again by a slot that started
// before slot 0 created it, so every replica names the same. Those inputs
// are down from the start: an engine with a memory whose first reads fail
// resets it at a tick of its own, and then leaves to take another's.
#[test]
fn a_first_start_enters_its_first_read_and_every_slot_takes_it_from_the_log() {
    let mut set = Set::new(3, false);
    let read = mfdk_replica::contact::Timing {
        m: 20 * MS,
        ..TIMING
    };
    set.starting = read;
    set.default_floor = vec!["in".into()];
    // Slot 2 starts before the marker exists.
    let early = set.engine(2, [7; 32]).unwrap();
    let mut replicas: Vec<Replica> = (0..2).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    replicas.push(early);
    formed(&replicas, &set.ids());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let found = runtime.block_on(set.marker.read()).unwrap();
    let marked = mfdk_replica::kube::Starting {
        timing: read,
        default_floor: vec!["in".into()],
    };
    assert_eq!(found, mfdk_replica::kube::Found::Present(Some(marked)));
    let deadline = Instant::now() + STUCK;
    let starting = |r: &Replica| r.commands.timeline().lock().unwrap().observed().starting;
    let floor = |r: &Replica| r.default_floor() == Some(vec!["in".to_owned()]);
    while !replicas
        .iter()
        .all(|r| starting(r) == Some(read) && floor(r))
    {
        assert!(Instant::now() < deadline, "a slot took no starting values");
        std::thread::sleep(Duration::from_millis(10));
    }
    // In the log before the timing every lane waits for, and down from the
    // start of the timeline: a lane's first ticks start up to the margin
    // before the entry was made, and none may read the input live.
    for r in &replicas {
        let commands = r.commands.timeline().lock().unwrap();
        assert!(!commands.observed().live_at(0, 0), "it reads live");
    }
    for r in replicas {
        r.stop();
    }
}

// Two of three engines restarted on emptied stores restart the set
// empty. The `Restart` the new group appends enters the timing the set
// started with, as the bootstrap marker or the log left carries it, not
// the timing the proposer's contact core holds, so every member
// publishes again what the first ones did.
#[test]
fn a_restart_empty_enters_the_timing_the_set_started_with() {
    let mut set = Set::new(3, false);
    let read = mfdk_replica::contact::Timing {
        m: 20 * MS,
        ..TIMING
    };
    set.starting = read;
    let mut replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    let left = replicas.remove(1);
    for r in replicas {
        r.stop();
    }
    for k in ["0", "2"] {
        std::fs::remove_dir_all(set.path(k)).unwrap();
    }
    let mut replicas = vec![again(&set, 0), left, again(&set, 2)];
    restart_empty(&set, &mut replicas);
    for r in &replicas {
        assert_eq!(restarted(r), Some(Some(read)), "slot {}", r.id);
        let entered = log(r).iter().find_map(|e| match &e.payload {
            EntryPayload::Normal(bytes) => match Entry::decode(bytes).ok()?.body {
                Body::Restart { timing, .. } => Some(timing),
                _ => None,
            },
            _ => None,
        });
        assert_eq!(entered, Some(read));
    }
    for r in replicas {
        r.stop();
    }
}

/// The timings `entries` enter, in log order.
fn timings(entries: &[LogEntry]) -> Vec<mfdk_replica::contact::Timing> {
    let timing = |e: &LogEntry| {
        let EntryPayload::Normal(bytes) = &e.payload else {
            return None;
        };
        match Entry::decode(bytes).ok()?.body {
            Body::Timing { timing, .. } => Some(timing),
            _ => None,
        }
    };
    entries.iter().filter_map(timing).collect()
}

/// Whether `r`'s log applied a `Restart`, and the starting timing then.
fn restarted(r: &Replica) -> Option<Option<mfdk_replica::contact::Timing>> {
    let commands = r.commands.timeline().lock().unwrap();
    let observed = commands.observed();
    observed.restarted.map(|_| observed.starting)
}

/// As [`again`], reading `marker` as its bootstrap marker.
fn again_with(set: &Set, k: u32, marker: impl Marker + Clone + Send + Sync + 'static) -> Replica {
    let deadline = Instant::now() + STUCK;
    loop {
        match set.engine_with(k, [7; 32], tai_now, marker.clone(), |_| None) {
            Ok(r) => return r,
            Err(e)
                if ["in use", "another process runs"]
                    .iter()
                    .any(|w| e.message.contains(w))
                    && Instant::now() < deadline => {}
            Err(e) => panic!("{}", e.message),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Tends `replicas` until every one applied a `Restart`.
fn restart_empty(set: &Set, replicas: &mut Vec<Replica>) {
    restart_empty_by(set, replicas, |k| again(set, k));
}

/// As [`restart_empty`], starting stopped replicas with `start`.
fn restart_empty_by(set: &Set, replicas: &mut Vec<Replica>, start: impl Fn(u32) -> Replica) {
    let deadline = Instant::now() + STUCK;
    while !replicas.iter().all(|r| restarted(r).is_some()) {
        assert!(Instant::now() < deadline, "no restart empty applied");
        tend(set, replicas, &start);
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The starting timing and cause of each `Restart` in `r`'s log, in log
/// order.
fn restarts(r: &Replica) -> Vec<(mfdk_replica::contact::Timing, Cause)> {
    let restart = |e: &LogEntry| {
        let EntryPayload::Normal(bytes) = &e.payload else {
            return None;
        };
        match Entry::decode(bytes).ok()?.body {
            Body::Restart { timing, cause, .. } => Some((timing, cause)),
            _ => None,
        }
    };
    log(r).iter().filter_map(restart).collect()
}

/// A timing for slot `k` that no other slot's inputs give.
fn of_slot(k: u32) -> mfdk_replica::contact::Timing {
    mfdk_replica::contact::Timing {
        m: (20 + u64::from(k)) * MS,
        ..TIMING
    }
}

// Slot 0, the leader, keeps its store while the two others start again
// on emptied ones. It takes its lead up again on its store, on a log it
// has not applied, where no entry can commit: its turn proposes no second
// `Timing` there and so waits on none, the restart rules go on running
// and the set restarts empty.
#[test]
fn the_leader_on_its_store_beside_two_emptied_ones_restarts_the_set() {
    let mut set = Set::new(3, false);
    let read = mfdk_replica::contact::Timing {
        m: 20 * MS,
        ..TIMING
    };
    set.starting = read;
    let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    let leads = replicas[0].raft.metrics().borrow().state;
    assert_eq!(leads, openraft::ServerState::Leader);
    for r in replicas {
        r.stop();
    }
    for k in ["1", "2"] {
        std::fs::remove_dir_all(set.path(k)).unwrap();
    }
    let mut replicas: Vec<Replica> = (0..3).map(|k| again(&set, k)).collect();
    restart_empty(&set, &mut replicas);
    for r in replicas {
        assert_eq!(restarted(&r), Some(Some(read)), "slot {}", r.id);
        r.stop();
    }
}

// A leader whose quorum is down waits for the entry its turn proposed
// in the applied state and never proposes it again: slot 0, the leader,
// started again on its store while the others stay stopped, leads on a
// log it has not applied yet and enters no second `Timing` there.
#[test]
fn a_leader_without_its_quorum_enters_the_timing_once() {
    let set = Set::new(3, false);
    let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    let leads = replicas[0].raft.metrics().borrow().state;
    assert_eq!(leads, openraft::ServerState::Leader);
    let entered = timings(&log(&replicas[0]));
    for r in replicas {
        r.stop();
    }
    let zero = again(&set, 0);
    let deadline = Instant::now() + STUCK;
    while zero.raft.metrics().borrow().state != openraft::ServerState::Leader {
        assert!(Instant::now() < deadline, "slot 0 took no lead");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Ten turns.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(timings(&log(&zero)), entered);
    zero.stop();
}

// Slots 1 and 2 restarted on emptied stores restart the set empty while
// slot 0 keeps its store, and no marker is there. The leader reads its
// inputs as a first start does, creates the marker carrying what they
// gave and enters that in a `Restart` of cause `first_start`, which
// every slot takes from the log, though each slot's inputs give another.
#[test]
fn a_restart_that_finds_no_marker_reads_the_inputs_and_creates_it() {
    let mut set = Set::new(3, false);
    let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    for r in replicas {
        r.stop();
    }
    for k in ["1", "2"] {
        std::fs::remove_dir_all(set.path(k)).unwrap();
    }
    set.marker = Default::default();
    set.local = of_slot;
    let mut replicas: Vec<Replica> = (0..3).map(|k| again(&set, k)).collect();
    restart_empty(&set, &mut replicas);
    let read = restarted(&replicas[0]).flatten().unwrap();
    assert!((0..3).any(|k| of_slot(k) == read), "{read:?}");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let found = runtime.block_on(set.marker.read()).unwrap();
    let starting = mfdk_replica::kube::Starting {
        timing: read,
        default_floor: Vec::new(),
    };
    assert_eq!(found, Found::Present(Some(starting)));
    for r in replicas {
        assert_eq!(restarted(&r), Some(Some(read)), "slot {}", r.id);
        assert_eq!(restarts(&r), [(read, Cause::FirstStart)], "slot {}", r.id);
        r.stop();
    }
}

// The same outside a cluster, where each process holds a marker of its
// own that no other reads, for an unbounded set: no engine builds after
// the restart empty, so the leader restamps the `Restart`. The leader
// stops once every slot applied it, and its successor, whose own marker
// is absent and whose inputs give another timing, restamps it with the
// starting timing the log holds.
#[test]
fn a_restamp_enters_the_starting_timing_its_restart_entered() {
    if let Some(log) = logged("a_restamp_enters_the_starting_timing_its_restart_entered") {
        let msg = "restamped the restart: restamp 1, lead 10000 ms";
        let restamped = json!({"msg": msg, "restamps": 1, "lead_ns": 10_000 * MS});
        assert_eq!(log.of("replica.restamped")[0], restamped);
        return;
    }
    let mut set = Set::of("unbounded", 3, false);
    let own = |set: &Set, k| again_with(set, k, Memory::default());
    let replicas: Vec<Replica> = (0..3).map(|k| own(&set, k)).collect();
    formed(&replicas, &set.ids());
    for r in replicas {
        r.stop();
    }
    for k in ["1", "2"] {
        std::fs::remove_dir_all(set.path(k)).unwrap();
    }
    set.local = of_slot;
    let mut replicas: Vec<Replica> = (0..3).map(|k| own(&set, k)).collect();
    restart_empty_by(&set, &mut replicas, |k| own(&set, k));
    let read = restarted(&replicas[0]).flatten().unwrap();
    let led = leader(&replicas) as u32;
    replicas.remove(led as usize).stop();
    let slots: Vec<u32> = (0..3).filter(|&k| k != led).collect();
    let deadline = Instant::now() + STUCK;
    while !replicas.iter().all(|r| restarts(r).len() > 1) {
        assert!(Instant::now() < deadline, "no restamp");
        for (r, &k) in replicas.iter().zip(&slots) {
            r.read_inputs(|| Some(set.inputs(k)));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    for r in replicas {
        assert_eq!(restarted(&r), Some(Some(read)), "slot {}", r.id);
        assert!(
            restarts(&r).iter().all(|&(t, _)| t == read),
            "slot {}",
            r.id
        );
        r.stop();
    }
}

// Slot 0 stopped after it initialised the set and before its first turn
// entered the timing starts again on that store: it does not start the
// set again, and the first `Timing` it enters is the starting timing the
// bootstrap marker carries, not the one its contact core would hold from
// its inputs now.
#[test]
fn slot_0_restarted_before_its_first_timing_enters_the_marker_s() {
    let mut set = Set::new(3, false);
    let read = mfdk_replica::contact::Timing {
        m: 20 * MS,
        ..TIMING
    };
    set.starting = read;
    untimed(&mut set);
    let zero = again(&set, 0);
    assert_eq!(first_timings(&zero), [read]);
    zero.stop();
}

// As above, where the API does not answer slot 0's read of the marker at
// that start: it enters no `Timing` while the marker is unread, read
// again 2 s on, and then the marker's.
#[test]
fn slot_0_restarted_before_its_first_timing_waits_for_the_marker() {
    if let Some(log) = logged("slot_0_restarted_before_its_first_timing_waits_for_the_marker") {
        let unread = [
            "bootstrap marker unread: timed out",
            "no first timing entry formed: bootstrap marker: timed out",
        ];
        let unread = unread.map(|msg| json!({"msg": msg}));
        assert_eq!(log.of("replica.marker_unread"), unread);
        return;
    }
    /// Refuses the start's read, then reads `0`.
    #[derive(Clone)]
    struct Unread(mfdk_replica::kube::Memory, std::sync::Arc<AtomicU64>);
    impl Marker for Unread {
        async fn read(&self) -> std::io::Result<mfdk_replica::kube::Found> {
            match self.1.fetch_add(1, Ordering::Relaxed) {
                0 => Err(std::io::Error::other("timed out")),
                _ => self.0.read().await,
            }
        }
        async fn claim(&self, s: &mfdk_replica::kube::Starting) -> std::io::Result<bool> {
            self.0.claim(s).await
        }
    }
    let mut set = Set::new(3, false);
    let read = mfdk_replica::contact::Timing {
        m: 20 * MS,
        ..TIMING
    };
    set.starting = read;
    untimed(&mut set);
    let unread = Unread(set.marker.clone(), Default::default());
    let zero = again_with(&set, 0, unread);
    std::thread::sleep(Duration::from_secs(1));
    assert!(timings(&log(&zero)).is_empty(), "entered while unread");
    assert_eq!(first_timings(&zero), [read]);
    zero.stop();
}

/// Starts the set until slot 0 stops after it initialised the set and
/// before its first turn entered the timing: stopped once its log holds
/// an entry, it has mostly not led a turn yet, and a start whose turn
/// entered the timing is tried again from empty stores and marker, the
/// others' too, which would otherwise report the group slot 0 started.
fn untimed(set: &mut Set) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let deadline = Instant::now() + STUCK;
    loop {
        let replicas: Vec<Replica> = (0..3).map(|k| again(set, k)).collect();
        while log(&replicas[0]).is_empty() {
            assert!(Instant::now() < deadline, "slot 0 started no set");
            std::thread::sleep(Duration::from_millis(1));
        }
        for r in replicas {
            r.stop();
        }
        let mut store = loop {
            match Store::open(&set.path("0"), store_bound(MAX_STATE)) {
                Err(mfdk_replica::Error::StoreInUse) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                opened => break opened.unwrap(),
            }
        };
        let entries = runtime.block_on(store.try_get_log_entries(0..)).unwrap();
        if timings(&entries).is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "slot 0 always entered its timing"
        );
        drop(store);
        for k in ["0", "1", "2"] {
            std::fs::remove_dir_all(set.path(k)).unwrap();
        }
        set.marker = Default::default();
    }
}

/// The timings `r`'s log holds once it holds one.
fn first_timings(r: &Replica) -> Vec<mfdk_replica::contact::Timing> {
    let deadline = Instant::now() + STUCK;
    loop {
        let entered = timings(&log(r));
        if !entered.is_empty() {
            return entered;
        }
        assert!(Instant::now() < deadline, "no timing entered");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// The supervisor reads the default-floor inputs for `/status` at every
// publish, each 100 ms, and beats `/livez` between: a bootstrap marker
// the API takes a read of and never answers holds none of those reads
// up, and it is read again only 2 s after each read, not at each of them.
#[test]
fn a_marker_read_that_never_answers_holds_up_no_default_floor_read() {
    /// Answers the start's read, absent, and none after it.
    #[derive(Clone, Default)]
    struct Unanswered(std::sync::Arc<std::sync::atomic::AtomicU64>);
    impl Marker for Unanswered {
        async fn read(&self) -> std::io::Result<mfdk_replica::kube::Found> {
            if self.0.fetch_add(1, Ordering::Relaxed) > 0 {
                std::future::pending::<()>().await;
            }
            Ok(mfdk_replica::kube::Found::Absent)
        }
        async fn claim(&self, _: &mfdk_replica::kube::Starting) -> std::io::Result<bool> {
            Ok(false)
        }
    }
    let set = Set::new(3, false);
    let marker = Unanswered::default();
    let r = set
        .engine_with(2, [7; 32], tai_now, marker.clone(), |_| None)
        .unwrap();
    let (read, floor) = std::sync::mpsc::channel();
    let started = Instant::now();
    let supervisor = std::thread::spawn(move || {
        for _ in 0..30 {
            read.send(r.default_floor()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
        }
        r
    });
    let window = Duration::from_nanos(mfdk_obs::health::SUPERVISOR_WINDOW_NS);
    for _ in 0..30 {
        assert_eq!(floor.recv_timeout(window), Ok(None));
    }
    let reads = marker.0.load(Ordering::Relaxed);
    let due = 1 + started.elapsed().as_secs() / 2;
    assert!(reads <= due, "{reads} reads, {due} due");
    supervisor.join().unwrap().stop();
}

// A slot 0 whose restart record holds a ballot voted in restart empty,
// so the set started before: on an empty store it neither starts the set
// alone nor claims the bootstrap marker, which stays for no one.
#[test]
fn slot_0_holding_a_restart_ballot_never_starts_a_set_alone() {
    let set = Set::new(3, false);
    let store = Store::open(&set.path("0"), store_bound(MAX_STATE)).unwrap();
    let ballot = Ballot {
        epoch: 40,
        proposer: 9,
    };
    store.update(|r| r.vote = Some(ballot)).unwrap();
    drop(store);
    let zero = set.engine(0, [7; 32]).unwrap();
    assert!(zero.emptied);
    let m = zero.raft.metrics().borrow().clone();
    assert_eq!(m.membership_config.membership().voter_ids().count(), 0);
    zero.stop();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let found = runtime.block_on(set.marker.read()).unwrap();
    assert_eq!(found, mfdk_replica::kube::Found::Absent, "unclaimed");
}

// Every engine of a set replaced at once on an empty store, with the
// set's bootstrap marker kept: slot 0 finds the marker and proposes, the
// others vote once they hear its vote, and one group of the three forms,
// whose leader appends a Restart of the cause all_restarted.
#[test]
fn every_engine_restarted_on_an_empty_store_forms_a_fresh_group() {
    let set = Set::new(3, false);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    assert!(
        runtime.block_on(set.marker.claim(&set.inputs(0))).unwrap(),
        "the set started"
    );
    let mut replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    assert!(replicas[0].emptied);
    // A vote lapses where a loaded host proposes again before it was heard:
    // its voter exits 75 and starts again.
    restart_empty(&set, &mut replicas);
    let voters: BTreeSet<NodeId> = replicas.iter().map(|r| r.id).collect();
    formed(&replicas, &voters);
    let (_, cause) = restarts(&replicas[0])[0];
    assert_eq!(cause, Cause::AllRestarted);
    for r in replicas {
        r.stop();
    }
}

// Slot 0 at a first start starts the set only once it heard every other
// slot: a slot it never heard may hold the set already. With slot 2
// unheard it creates no bootstrap marker and starts no set for twenty of
// its turns; slot 2 started, the set forms of all three.
#[test]
fn slot_0_starts_no_set_while_a_slot_is_unheard() {
    let set = Set::new(3, false);
    let mut replicas: Vec<Replica> = (0..2).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    std::thread::sleep(Duration::from_secs(2));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let found = runtime.block_on(set.marker.read()).unwrap();
    assert_eq!(found, mfdk_replica::kube::Found::Absent, "created");
    let m = replicas[0].raft.metrics().borrow().clone();
    assert_eq!(m.membership_config.membership().voter_ids().count(), 0);
    replicas.push(set.engine(2, [7; 32]).unwrap());
    formed(&replicas, &set.ids());
    for r in replicas {
        r.stop();
    }
}

// A peer can establish the group after the last report and before the
// marker create returns. A core request takes the epoch even though a
// fresh engine has no state to donate.
#[test]
fn slot_0_rejoins_when_a_call_takes_the_epoch_during_marker_creation() {
    use mfdk_replica::join::{CoreRefused, CoreRequest};
    use mfdk_replica::net::{Endpoint, Network};
    use mfdk_replica::wire::{Hello, Seat, WIRE};
    use std::sync::Arc;
    use tokio::sync::Notify;

    #[derive(Clone, Default)]
    struct Paused {
        creating: Arc<Notify>,
        resume: Arc<Notify>,
    }
    impl Marker for Paused {
        async fn read(&self) -> std::io::Result<Found> {
            Ok(Found::Absent)
        }
        async fn claim(&self, _: &mfdk_replica::kube::Starting) -> std::io::Result<bool> {
            self.creating.notify_one();
            self.resume.notified().await;
            Ok(true)
        }
    }

    let set = Set::new(3, false);
    let marker = Paused::default();
    let zero = set
        .engine_with(0, [7; 32], tai_now, marker.clone(), |_| None)
        .unwrap();
    let one = set.engine(1, [7; 32]).unwrap();
    let two = set.engine(2, [7; 32]).unwrap();
    let (peer, _) = Endpoint::new(
        Hello {
            node: one.id,
            slot: "1".into(),
            incarnation_seq: 2,
            seat: Some(Seat {
                cluster: set.cluster.into(),
                slot: "1".into(),
                incarnation: 2,
            }),
            wire: WIRE,
            digests: Vec::new(),
        },
        false,
    );
    let epoch = 1 << 40;
    peer.epochs().set(Some(epoch), 0, 0);
    let (_, connector) = set.tls("1");
    let network = Network::new(connector, peer);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        tokio::time::timeout(STUCK, marker.creating.notified())
            .await
            .unwrap();
        assert_eq!(zero.store.group_epoch(), None);
        let request = CoreRequest { horizon: 0 };
        let reply = tokio::time::timeout(STUCK, network.core(zero.id, set.log(0), request, 0))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(reply, Err(CoreRefused::NotBuilt)));
        assert_eq!(zero.store.group_epoch(), Some(epoch));
        marker.resume.notify_one();
    });
    let deadline = Instant::now() + STUCK;
    let exit = loop {
        if let Some(e) = zero.stopped() {
            break e;
        }
        assert!(Instant::now() < deadline, "slot 0 did not stop");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(exit.code, UNREACHABLE, "{}", exit.message);
    assert_eq!(zero.store.group_epoch(), Some(epoch));
    assert!(zero.store.is_empty());
    assert_eq!(zero.store.record().unwrap().rejoins.get("group"), Some(&1));
    zero.stop();
    one.stop();
    two.stop();
}

// Slot 0 on an empty store, the bootstrap marker gone, beside a set that
// lives hears the others in their group: it starts no second set beside
// it, takes no epoch but theirs and creates no marker, but stops with
// exit 75.
// Started again on that store it holds the group heard, so it waits to
// be added, as for a present marker, and joins the set's group.
#[test]
fn slot_0_hearing_a_group_at_a_first_start_joins_it() {
    if let Some(log) = logged("slot_0_hearing_a_group_at_a_first_start_joins_it") {
        let msg = "rejoin: slot 0 heard a group epoch at its first start";
        let rejoin = json!({"msg": msg, "cause": "group"});
        assert_eq!(log.of("replica.rejoin")[0], rejoin);
        return;
    }
    let mut set = Set::new(3, false);
    let mut replicas = start_set(&set);
    let deadline = Instant::now() + STUCK;
    while replicas.iter().any(|r| r.store.group_epoch().is_none()) {
        assert!(Instant::now() < deadline, "a slot holds no group epoch");
        std::thread::sleep(Duration::from_millis(10));
    }
    let group = replicas[1].store.group_epoch();
    replicas.remove(0).stop();
    std::fs::remove_dir_all(set.path("0")).unwrap();
    set.marker = Default::default();
    let zero = again(&set, 0);
    let exit = loop {
        if let Some(e) = zero.stopped() {
            break e;
        }
        assert!(Instant::now() < deadline, "slot 0 did not stop");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(exit.code, UNREACHABLE, "{}", exit.message);
    assert_eq!(zero.store.record().unwrap().rejoins.get("group"), Some(&1));
    // The set's leader may call it first, and a call brings the group's.
    let of_group = |r: &Replica| r.store.group_epoch() == group;
    assert!(zero.store.group_epoch().is_none() || of_group(&zero));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let found = runtime.block_on(set.marker.read()).unwrap();
    assert_eq!(found, mfdk_replica::kube::Found::Absent, "created");
    zero.stop();
    let zero = again(&set, 0);
    assert!(zero.emptied || of_group(&zero));
    while zero.store.group_epoch() != group {
        assert!(Instant::now() < deadline, "slot 0 did not join the group");
        std::thread::sleep(Duration::from_millis(10));
    }
    zero.stop();
    for r in replicas {
        r.stop();
    }
}

// The leader's order of baselines ranks a ready engine before one that
// is not. Behind the first, which a naming keeps while it commits, the
// order runs by readiness, then by id: with no engine ready the two
// behind the first run by id, and the one of the higher id moves ahead
// of the other once it turns ready. The test reads the order in force,
// not the engines' ranks: an engine that learned a naming late ranks
// itself last under it.
#[test]
fn the_leader_ranks_a_ready_engine_before_one_that_is_not() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let rate = mfdk_time::Rate::new(50, 1).unwrap();
    let splices = [mfdk_replica::baseline::Splice::new(0, rate, 1, false)];
    // The order of the naming in force, as engine 0 learned it.
    let order = || {
        let current = replicas[0]
            .exchange
            .with(|c, now| c.current(&mfdk_time::Harness, &splices, 0, now));
        current.map(|(named, ..)| named.order).unwrap_or_default()
    };
    let mut fences = fences(&replicas);
    leading(&replicas, || {
        let mut tick = 0;
        let mut until = |what: &str, done: &dyn Fn(&[NodeId]) -> bool| {
            let deadline = Instant::now() + STUCK;
            loop {
                let o = order();
                if done(&o) {
                    return o;
                }
                assert!(Instant::now() < deadline, "{what}: order {o:?}");
                tick += 1;
                decide(&mut fences, tick, [0, 0, 0]);
            }
        };
        let named = until("no naming of every engine", &|o| o.len() == 3);
        let [_, low, high] = named[..] else {
            unreachable!()
        };
        assert!(low < high, "order {named:?}");
        let k = replicas.iter().position(|r| r.id == high).unwrap();
        replicas[k].exchange.with(|c, _| c.set_ready(true));
        until("a ready engine stayed behind one that is not", &|o| {
            o.len() == 3 && o[..2].contains(&high)
        });
    });
    for r in replicas {
        r.stop();
    }
}

// Two engines of two keys, as amid a roll, and a witness. While the
// StatefulSet's update revision cannot be read, which the leader says, or
// is none of theirs, the leader keeps the key it named first, and the
// engine of the other key withholds, each tick for the key alone.
// Once the update revision is the other key's, read through the API, the
// leader names that key and its engine commits. When the one engine that
// commits a key departs, the leader names the other key before it leaves,
// not once the key was gone for 3 s.
#[test]
fn the_leader_hands_over_to_the_update_revisions_key_and_from_a_departing_engine() {
    if let Some(log) =
        logged("the_leader_hands_over_to_the_update_revisions_key_and_from_a_departing_engine")
    {
        let unread = log.of("replica.target_unread");
        assert!(!unread.is_empty());
        for r in unread {
            let msg = "roll: the API: tc has no status.updateRevision";
            assert_eq!(r, json!({"msg": msg}));
        }
        return;
    }
    let mut set = Set::new(2, true);
    set.key = |k| [k as u8 + 1; 32];
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let update = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let read = update.clone();
    let answer = move |line: &str| match line {
        "GET /apis/apps/v1/namespaces/ns/statefulsets/tc" => {
            let r = read.lock().unwrap();
            let status = match r.as_str() {
                "" => r#""currentRevision":"tc-1""#.to_owned(),
                r => format!(r#""currentRevision":"tc-1","updateRevision":"{r}""#),
            };
            (
                200,
                format!(r#"{{"spec":{{"replicas":2}},"status":{{{status}}}}}"#),
            )
        }
        _ => (404, String::new()),
    };
    let dir = set.path("");
    let (var, requests) = common::api(&dir, &runtime, answer);
    let revision = |k: usize| ["tc-1", "tc-2"][k];
    let (replicas, _witness) = with_witness_of(&set, &runtime, |k| {
        let more = |n: &str| match n {
            "MFDK_REVISION" => Some(revision(k as usize).to_owned()),
            _ => var(n),
        };
        set.engine_with(k, [7; 32], tai_now, set.marker.clone(), more)
            .unwrap()
    });
    let mut lanes = fences(&replicas);
    let named = || {
        let first = replicas[0].exchange.with(|c, now| c.baseline(now))?;
        let k = replicas.iter().position(|r| r.id == first)?;
        Some((set.key)(k as u32))
    };
    let mut tick = 0;
    // The inputs each engine fails to read at the next tick.
    let failed = std::cell::Cell::new([0; 3]);
    let mut turn = || {
        tick += 1;
        let committed = decide(&mut lanes, tick, failed.take()).0;
        // As the supervisor tells the set's peers.
        let alone: Vec<bool> = (replicas.iter())
            .map(|r| r.keyed.load(Ordering::Acquire) == tick + 1)
            .collect();
        for (r, ready) in replicas.iter().zip(committed.iter().zip(&alone)) {
            r.exchange.with(|c, _| c.set_ready(*ready.0 || *ready.1));
        }
        (committed, alone)
    };
    leading(&replicas, || {
        let mut until = |what: &str, done: &dyn Fn(&[bool], &[bool]) -> bool| {
            let deadline = Instant::now() + STUCK;
            loop {
                let (committed, alone) = turn();
                if done(&committed, &alone) {
                    return;
                }
                assert!(Instant::now() < deadline, "{what}: {:?}", named());
            }
        };
        until("no naming", &|_, _| named().is_some());
        let first = named().unwrap();
        let of = |key: [u8; 32]| (0..2).map(move |k| (set.key)(k) == key);
        let split = |key: [u8; 32], committed: &[bool], alone: &[bool]| {
            of(key).eq(committed.iter().copied()) && of(key).eq(alone.iter().map(|a| !a))
        };
        // A second read starts once the first failed and was told.
        let sts = "GET /apis/apps/v1/namespaces/ns/statefulsets/tc ";
        let reads = || {
            let requests = requests.lock().unwrap();
            requests.iter().filter(|r| r.starts_with(sts)).count()
        };
        until("no read of the update revision", &|_, _| reads() >= 2);
        *update.lock().unwrap() = "tc-0".to_owned();
        for _ in 0..20 {
            until("the engines never split by key", &|c, a| split(first, c, a));
            assert_eq!(named(), Some(first), "handed over without a target");
        }
        let other = (0..2).find(|&k| (set.key)(k) != first).unwrap();
        // An input that only `other` failed to read: it could not have
        // committed the tick under any key.
        failed.set(std::array::from_fn(|k| 7 * u64::from(k == other as usize)));
        until("no tick", &|_, alone| {
            assert!(!alone[other as usize], "withheld for its key alone");
            true
        });
        *update.lock().unwrap() = revision(other as usize).to_owned();
        let to = (set.key)(other);
        until("no hand-over", &|c, a| {
            named() == Some(to) && split(to, c, a)
        });
        *update.lock().unwrap() = revision(1).to_owned();
        let last = (set.key)(1);
        until("no hand-over to the last engine", &|c, a| {
            named() == Some(last) && split(last, c, a)
        });
        // Engine 1 departs, and the update revision stays its own.
        let mut drain = replicas[1].depart(|_| None, replicas[1].departure);
        let (mut last, mut gap) = (Instant::now(), Duration::ZERO);
        let deadline = last + STUCK;
        loop {
            let left = matches!(replicas[1].drain(&mut drain), Step::Leave(_));
            let committed = turn().0;
            if committed.contains(&true) {
                gap = gap.max(last.elapsed());
                last = Instant::now();
            }
            if left && !committed[1] && committed.contains(&true) {
                break;
            }
            assert!(Instant::now() < deadline, "no engine took over: {gap:?}");
        }
        let departed = Duration::from_nanos(mfdk_replica::baseline::DEPARTED);
        assert!(gap < departed, "no engine committed for {gap:?}");
    });
    for r in replicas {
        r.stop();
    }
}

// The leader judges each unit the baseline reports once every engine
// reported it. The engines withdraw on the ticks they withhold at the
// start, and each resumes once a naming puts it first or a unit it hashed
// equals every peer's that committed it. Once a baseline is named and no
// engine is withdrawn, the engine whose hash of a unit differs from the
// other two is named alone in a `UnitVerdict` for that unit and diverges,
// and the two stay in. Every wait is for an event; the one deadline
// catches a hang.
#[test]
fn the_leader_diverges_the_engine_whose_unit_differs() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let mut fences = fences(&replicas);
    let deadline = Instant::now() + STUCK;
    let alive = |what: &str| assert!(Instant::now() < deadline, "{what} within {STUCK:?}");
    // Each engine hashes the grain of each tick before deciding it; the
    // tick and whether each engine committed it.
    let mut tick = 0;
    let mut next = |fences: &mut _, hashes: [u64; 3]| {
        tick += 1;
        (tick, decide_hashed(fences, tick, [0, 0, 0], hashes).0)
    };
    let state = |k: usize| {
        replicas[k]
            .exchange
            .with(|c, now| (c.baseline(now), c.withdrawn(), c.diverged()))
    };
    let ids: Vec<NodeId> = replicas.iter().map(|r| r.id).collect();
    leading(&replicas, || {
        while next(&mut fences, [0, 0, 0]).1 != [true; 3] {
            alive("a tick every engine committed");
        }
        while (0..3).any(|k| matches!(state(k), (None, ..) | (_, Some(_), _))) {
            alive("a baseline with every engine in");
            next(&mut fences, [0, 0, 0]);
        }
        let (unit, _) = next(&mut fences, [5, 5, 6]);
        while !state(2).2 {
            alive("engine 2 diverged");
            next(&mut fences, [0, 0, 0]);
        }
        let verdicts: Vec<(u64, Vec<NodeId>)> = log(&replicas[2])
            .iter()
            .filter_map(|e| match &e.payload {
                EntryPayload::Normal(bytes) => match Entry::decode(bytes).ok()?.body {
                    Body::UnitVerdict { unit, diverged, .. } if !diverged.is_empty() => {
                        Some((unit, diverged))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(verdicts, [(unit, vec![ids[2]])]);
        assert!(!state(0).2 && !state(1).2);
    });
    for r in replicas {
        r.stop();
    }
}

// A leader whose unit differs from the other two is diverged and commits
// nothing, and a snapshot install goes to a follower only: it hands the
// lead over by silence to an engine that is not diverged, then, a
// follower beside two committing engines, leaves with exit 75 to join
// again as a fresh incarnation. The two that stay keep the lead.
#[test]
fn a_diverged_leader_hands_over_and_leaves_to_join_fresh() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let mut fences = fences(&replicas);
    let deadline = Instant::now() + STUCK;
    let alive = |what: &str| assert!(Instant::now() < deadline, "{what} within {STUCK:?}");
    let mut tick = 0;
    let mut next = |fences: &mut _, hashes: [u64; 3]| {
        tick += 1;
        decide_hashed(fences, tick, [0, 0, 0], hashes).0
    };
    let state = |k: usize| {
        replicas[k]
            .exchange
            .with(|c, now| (c.baseline(now), c.withdrawn(), c.diverged()))
    };
    leading(&replicas, || {
        while next(&mut fences, [0, 0, 0]) != [true; 3] {
            alive("a tick every engine committed");
        }
        while (0..3).any(|k| matches!(state(k), (None, ..) | (_, Some(_), _))) {
            alive("a baseline with every engine in");
            next(&mut fences, [0, 0, 0]);
        }
        let k = leader(&replicas);
        let mut hashes = [5; 3];
        hashes[k] = 6;
        next(&mut fences, hashes);
        while !state(k).2 {
            alive("the leader diverged");
            next(&mut fences, [0, 0, 0]);
        }
        let exit = loop {
            alive("the diverged leader left");
            if let Some(e) = replicas[k].stopped() {
                break e;
            }
            next(&mut fences, [0, 0, 0]);
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(exit.code, 75, "{}", exit.message);
        assert!(exit.message.contains("diverged"), "{}", exit.message);
        // The restart record, which the next start exports, counts it.
        let rejoins = replicas[k].store.record().unwrap_or_default().rejoins;
        assert_eq!(rejoins.get("diverged"), Some(&1), "{rejoins:?}");
        let led = replicas
            .iter()
            .position(|r| r.raft.metrics().borrow().current_leader == Some(r.id));
        assert!(led.is_some_and(|l| l != k), "{led:?} leads, not {k}");
    });
    for r in replicas {
        r.stop();
    }
}

// Two engines and the witness form a set of three voters. Slot 0, which
// created the bootstrap marker, started it under a group epoch of its own,
// which the other engine took from the first call it admitted; each
// member names its slot and incarnation as its Hello does.
#[test]
fn two_engines_and_a_witness_form_a_set() {
    let set = Set::new(2, true);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (replicas, witness) = with_witness(&set, &runtime);
    let epoch = replicas[0].store.group_epoch();
    assert!(epoch.is_some_and(|e| e > 0));
    assert_eq!(replicas[1].store.group_epoch(), epoch);
    let m = replicas[leader(&replicas)].raft.metrics().borrow().clone();
    let members: BTreeSet<(String, u64)> = m
        .membership_config
        .membership()
        .nodes()
        .map(|(_, n)| (n.slot.clone(), n.incarnation_seq))
        .collect();
    let slots = [("0", 1), ("1", 2), (mfdk_replica::witness::SLOT, 3)];
    assert_eq!(members, slots.map(|(s, n)| (s.to_owned(), n)).into());
    // Each under the address its peers dial, the founder too.
    let nodes = m.membership_config.membership().nodes();
    let addrs: BTreeSet<_> = nodes.map(|(_, n)| n.addr.clone()).collect();
    let peers = set.peers();
    let log = |p: &str| p.split(['=', '/']).nth(1).unwrap().to_owned();
    assert_eq!(addrs, peers.split(',').map(log).collect());
    for r in replicas {
        r.stop();
    }
    drop(witness);
}

// A clock step the lane's scheduler hands over through the fence reaches
// the contact core at the decider's next turn: the engine drops its
// exchanges and its clock is unverified, so every tick it decides is
// withheld until fresh exchanges place it again. Its peers stop first, so
// none places it again before the check, which comes well within the
// w + D it takes to hold them silent.
#[test]
fn a_clock_step_handed_to_the_decider_unverifies_the_clock() {
    let set = Set::new(3, false);
    let mut replicas = start_set(&set);
    let mut fences = fences(&replicas);
    leading(&replicas, || {
        let deadline = Instant::now() + STUCK;
        let mut tick = 0;
        while decide(&mut fences, tick, [0; 3]).0 != [true; 3] {
            assert!(Instant::now() < deadline, "no tick committed");
            tick += 1;
        }
    });
    let (fence, mut decider, _) = fences.remove(0);
    drop(fences);
    for r in replicas.drain(1..) {
        r.stop();
    }
    let verified = || replicas[0].exchange.with(|c, now| c.clock_verified(now));
    assert!(verified(), "verified before the step");
    let steps = fence.clock().expect("the fence takes clock steps");
    // Noted 50 ms before the turn: the contact core counts the report periods
    // since, so it takes the step at the time of the call.
    let called = tai_now();
    steps.step(called - 50_000_000);
    decider.turn(&mfdk_time::Harness);
    assert!(!verified(), "verified after the step");
    let taken = replicas[0].exchange.with(|c, _| c.stepped_at());
    assert!(
        taken >= Some(called),
        "{taken:?} before the turn at {called}"
    );
    drop((fence, decider));
    replicas.pop().unwrap().stop();
}

// A lane of 48 kHz audio in blocks of 16 runs ticks of a third of a
// millisecond, shorter than the decider's turn of POLL_NS: a turn finds
// one tick due since the last, or two, and decides each of them. One
// tick a turn would leave the rest to later turns, further behind at
// every turn. The ticks stand on a virtual timeline, each handed over
// at the turn its due time falls before, every one of them past its
// earliest commit and well within its bound. No engine is withdrawn,
// so each commits a tick the fence passed at its first step, and how
// many ticks a turn decides depends on no clock speed. A tick still
// unanswered at its last instant, which the lane withheld then, is
// dropped: the voter withdraws, a commit counts as late, and the answer
// for the tick behind it waits for the lane to ask about that one.
#[test]
fn a_turn_decides_every_tick_due_by_it() {
    let set = Set::unled();
    let replicas = start_set(&set);
    // Grain ticks resume an engine withdrawn on a withheld one.
    let mut grains = fences(&replicas);
    let withdrawn = || {
        let withdrawn = |r: &Replica| r.exchange.with(|c, _| c.withdrawn().is_some());
        replicas.iter().any(withdrawn)
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut first = 0;
    while decide(&mut grains, first, [0; 3]).0 != [true; 3] || withdrawn() {
        assert!(Instant::now() < deadline, "no tick committed in contact");
        first += 1;
    }
    drop(grains);
    first += 1;
    let tick_rate = mfdk_time::Rate::new(48_000, 16).unwrap();
    let splice = mfdk_replica::baseline::Splice::new(0, tick_rate, 16, true);
    let mut fences: Vec<Lane> = replicas
        .iter()
        .map(|r| {
            let (fence, decider, _) = mfdk_runtime::replica::fence(
                r,
                vec![splice],
                vec![false],
                16,
                mfdk_rt::ring::ring(1).1,
                Shadow::new(vec![Some(Hashed::Audio)], 0, tick_rate),
            );
            (fence, decider, r.exchange.clone())
        })
        .collect();
    const TURNS: u64 = 30;
    let at = |base: u64, j: u64| base + j * MS / 3;
    // Past the last tick committed, and every tick due by the first turn.
    let base = tai_now();
    while tai_now() < base + (TURNS + 1) * POLL_NS {
        std::thread::sleep(Duration::from_millis(1));
    }
    let held = |j: u64| Held {
        tick: first + j,
        times: Times {
            start: at(base, j),
            end: at(base, j + 1),
            due: at(base, j + 1),
            earliest: at(base, j + 1),
            bound: at(base, j + 1) + TIMING.d,
            withhold: at(base, j + 1) + TIMING.d + TIMING.w,
        },
        allowance: 0,
        digest: 0,
        may_commit_through: true,
        suspect: 0,
    };
    let mut next = 0;
    for turn in 1..=TURNS {
        let due = (next..).take_while(|&j| at(base, j + 1) <= base + turn * POLL_NS);
        let due: Vec<u64> = due.collect();
        assert!(!due.is_empty(), "turn {turn}");
        for (fence, _, _) in &mut fences {
            for &j in &due {
                fence.decide(&held(j), tai_now());
            }
        }
        for (_, decider, _) in &mut fences {
            decider.turn(&mfdk_time::Harness);
        }
        for (k, (fence, _, _)) in fences.iter_mut().enumerate() {
            for &j in &due {
                let decided = fence.decide(&held(j), tai_now());
                assert_eq!(decided, Some(true), "engine {k}, tick {j}, turn {turn}");
            }
        }
        next += due.len() as u64;
    }
    // The contact core's w, raised past the lane's window, leaves a tick
    // unanswered at the lane's last instant. Engine 0 holds one computed
    // under a digest no peer holds, so it waits on their evidence until
    // the contact core's hold end. Engine 1 commits 65 ticks while the
    // lane reads no answer, so the 64 before the last fill the ring.
    const WINDOW: u64 = 10 * MS;
    let short = |j: u64, digest: u64| {
        let held = held(j);
        let times = Times {
            withhold: held.times.bound + WINDOW,
            ..held.times
        };
        Held {
            times,
            digest,
            ..held
        }
    };
    let flooded: Vec<u64> = (next + 2..next + 67).collect();
    let last = flooded[flooded.len() - 1];
    while tai_now() < short(last, 0).times.due {
        std::thread::sleep(Duration::from_millis(1));
    }
    let late = replicas[1].committed_late.load(Ordering::Relaxed);
    let [engine, flood, _] = &mut fences[..] else {
        unreachable!()
    };
    assert!(engine.0.ask(&short(next, 1)));
    assert!(engine.0.ask(&short(next + 1, 0)));
    engine.1.turn(&mfdk_time::Harness);
    for &j in &flooded[..64] {
        assert!(flood.0.ask(&short(j, 0)));
    }
    flood.1.turn(&mfdk_time::Harness);
    assert!(flood.0.ask(&short(last, 0)));
    flood.1.turn(&mfdk_time::Harness);
    while tai_now() < short(last, 0).times.withhold {
        std::thread::sleep(Duration::from_millis(1));
    }
    engine.1.turn(&mfdk_time::Harness);
    flood.1.turn(&mfdk_time::Harness);
    // Withheld at its last instant, the waiting tick leaves the answer for
    // the tick after it to the lane's next ask; the voter withdraws from
    // the tick it dropped.
    let (now, waiting) = (tai_now(), short(next, 1));
    assert_eq!(engine.0.decide(&waiting, now), None);
    assert_eq!(engine.0.decide(&short(next + 1, 0), now), Some(false));
    let withdrawn = |lane: &Lane| lane.2.with(|c, _| c.withdrawn());
    assert_eq!(withdrawn(engine), Some(waiting.times.start));
    // The commit the full ring held back is late.
    let late = replicas[1].committed_late.load(Ordering::Relaxed) - late;
    assert_eq!(late, 1);
    assert_eq!(withdrawn(flood), Some(short(last, 0).times.start));
    drop(fences);
    for r in replicas {
        r.stop();
    }
}

// A decider turn that read the commands before a joiner's hand-off and
// steps after `took_state` must not diverge the joiner again: nothing
// would end that divergence. The replica's own flag reads unbuilt here,
// as such a turn read it; the decider takes the missing state from the
// contact, under the lock `took_state` takes.
#[test]
fn a_turn_straddling_the_hand_off_leaves_the_joiner_undiverged() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let mut fences = fences(&replicas);
    replicas[2].built.store(false, Ordering::Release);
    replicas[2].exchange.with(|c, _| c.took_state(0));
    leading(&replicas, || decide(&mut fences, 0, [0; 3]));
    assert!(!replicas[2].exchange.with(|c, _| c.diverged()));
    drop(fences);
    for r in replicas {
        r.stop();
    }
}

/// The margins of the timing entries in `r`'s log, in log order.
fn margins(r: &Replica) -> Vec<u64> {
    let timing = |e: &LogEntry| match &e.payload {
        EntryPayload::Normal(bytes) => match Entry::decode(bytes).ok()?.body {
            Body::Timing { timing, .. } => Some(timing.m),
            _ => None,
        },
        _ => None,
    };
    log(r).iter().filter_map(timing).collect()
}

// A committed input flow whose definition publishes the upstream's write
// lateness W = 20 ms raises M to W + 2g + J_w + 2 ms plus an ordered
// merge's 20 ms, 44.2 ms at g = 1 ms: the leader enters it as a timing
// entry, which every engine applies. The first flow, not merged in order,
// needs 20 ms less, 24.2 ms. A third publishing 100 ms needs 124.2 ms,
// past the allowance: W stays within the starting value plus 50 ms, so M
// enters up to 50 ms and the rest is refused and counted once.
#[test]
fn a_committed_input_flow_raises_the_margin_to_its_upstreams_floor() {
    let mut set = Set::new(3, false);
    set.raise = Some(50 * MS);
    // The margin it raises starts at none.
    set.starting.m = 0;
    let replicas = start_set(&set);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let flow = |w_ms: i64, ordered_merge| {
        let def = mfdk_mxl::flow::FlowDef {
            id: "62f5ff9a-ea32-52b7-a860-675db9301c2d".into(),
            label: "up".into(),
            group_hint: "up:out".into(),
            lateness: Some((w_ms * 1_000_000, 0)),
            its_shift: vec![],
            ordered_merge,
            rate: common::rate(),
            essence: mfdk_mxl::flow::Essence::Data { max_bytes: 64 },
        }
        .to_json();
        let body = Body::InputFlow {
            input: 0,
            digest: mfdk_mxl::flow::digest(&def),
            definition: Some(def),
            apply_ns: tai_now(),
        };
        Entry {
            e_ns: 0,
            floor_ns: 0,
            body,
        }
        .encode()
        .unwrap()
    };
    let raised_to = |m: u64| {
        let deadline = Instant::now() + STUCK;
        while !replicas.iter().all(|r| margins(r).last() == Some(&m)) {
            assert!(Instant::now() < deadline, "M never raised to {m}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    for (w, ordered, m) in [
        (20, false, 24_200_000),
        (20, true, 44_200_000),
        (100, true, 50 * MS),
    ] {
        let entry = flow(w, ordered);
        let deadline = Instant::now() + STUCK;
        while !replicas
            .iter()
            .any(|r| runtime.block_on(r.raft.client_write(entry.clone())).is_ok())
        {
            assert!(Instant::now() < deadline, "the flow never committed");
        }
        raised_to(m);
    }
    let leader = &replicas[leader(&replicas)];
    assert!(leader.raise_capped.load(Ordering::Relaxed));
    assert_eq!(leader.raise_refused.load(Ordering::Relaxed), 1);
    for r in replicas {
        r.stop();
    }
}

/// A replica's start check: `None` until judged, `Some(None)` once passed.
type Judged = Option<Option<(Failed, bool)>>;

/// Commits ticks on `lanes` until `done`, each replica judging its start
/// check as its supervisor does.
fn judged(
    (replicas, lanes): (&[Replica], &mut [Lane]),
    start: &mfdk_replica::contact::Timing,
    done: impl Fn(&[Judged]) -> bool,
) -> Vec<Judged> {
    let deadline = Instant::now() + STUCK;
    for tick in 1000.. {
        decide(lanes, tick, [0; 3]);
        let checks: Vec<_> = replicas.iter().map(|r| r.start_check(start)).collect();
        if done(&checks) {
            return checks;
        }
        assert!(Instant::now() < deadline, "{checks:?}");
    }
    unreachable!()
}

// The set starts at a guard of 1 s and a merge tolerance of 4.01 s. Slot
// 2 declares a guard of 2.1 s, whose bound is 4.2 s: beside the others,
// which commit, it is held unready while it commits too, and the leader
// enters no raise for it.
#[test]
fn an_engine_past_a_start_check_commits_unready_beside_the_others() {
    let mut set = Set::new(3, false);
    set.guard_ms = |k| (k == 2).then_some(2100);
    let replicas = start_set(&set);
    let mut lanes = fences(&replicas);
    // A tick a loaded host has every engine withhold withdraws them all: only
    // a leader's baseline lets them commit again.
    leading(&replicas, || {
        all_commit(&mut lanes, 0);
        let checks = judged((&replicas, &mut lanes), &set.starting, |checks| {
            matches!(checks, [Some(None), Some(None), Some(Some((_, true)))])
        });
        let (failed, _) = checks[2].flatten().unwrap();
        assert_eq!(failed.required_ns, 4_200_200_000);
        all_commit(&mut lanes, 100_000);
    });
    let leader = &replicas[leader(&replicas)];
    let deadline = Instant::now() + STUCK;
    while !leader.raise_capped.load(Ordering::Relaxed) {
        assert!(Instant::now() < deadline, "the leader never refused it");
        std::thread::sleep(Duration::from_millis(20));
    }
    let guards: Vec<u64> = timings(&log(leader)).iter().map(|t| t.g).collect();
    assert_eq!(guards, [set.starting.g]);
    drop(lanes);
    for r in replicas {
        r.stop();
    }
}

/// Slot 2's output is merged in order, the others' by first arrival.
fn last_in_order(k: u32) -> Option<u64> {
    (k == 2).then_some(TOLERANCE)
}

/// Waits until the newest timing entry of every log satisfies `at`.
fn in_force(replicas: &[Replica], at: impl Fn(&mfdk_replica::contact::Timing) -> bool) {
    let deadline = Instant::now() + STUCK;
    while !replicas
        .iter()
        .all(|r| timings(&log(r)).last().is_some_and(&at))
    {
        assert!(Instant::now() < deadline, "leader {}", leader(replicas));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// [`TIMING`] at a guard of 2.1 s. The leader's observer raises to it with
/// the design's hold of 10 ms, and a loaded host first looks at a tick later
/// than that, so a test whose engines commit after the raise enters this.
const RAISED: mfdk_replica::contact::Timing = mfdk_replica::contact::Timing {
    g: 2100 * MS,
    cap: 2 * TIMING.cap,
    ..TIMING
};

/// Commits `timing` through the engine that leads, in time for every engine.
fn enter(replicas: &[Replica], timing: mfdk_replica::contact::Timing) {
    let now = tai_now();
    let entry = Entry {
        e_ns: now,
        floor_ns: now,
        body: Body::Timing {
            timing,
            apply_ns: now + timing.cap + timing.guard(),
        },
    };
    let entry = entry.encode().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let deadline = Instant::now() + STUCK;
    while !replicas
        .iter()
        .any(|r| runtime.block_on(r.raft.client_write(entry.clone())).is_ok())
    {
        assert!(Instant::now() < deadline, "the timing never committed");
    }
}

// Engines whose outputs merge by first arrival raised g to 2.1 s. A new
// engine with an output merged in order fails at that g, the one in
// force. The others pass by their own outputs, so it is held beside them.
// Made the leader, it still enters the margin another engine requires.
#[test]
fn an_engine_that_fails_at_the_timing_in_force_is_held_and_leads_the_others() {
    let mut set = Set::new(3, false);
    set.raise = Some(50 * MS);
    // The margin it raises starts at none.
    set.starting.m = 0;
    set.guard_ms = |k| (k < 2).then_some(2100);
    set.tolerance = last_in_order;
    let replicas = start_set(&set);
    // The new one leads no raise past its own checks.
    in_force(&replicas, |t| t.g == 2100 * MS);
    let raised = mfdk_replica::contact::Timing { m: 0, ..RAISED };
    enter(&replicas, raised);
    let mut lanes = fences(&replicas);
    // An engine that learned the raise past its deadline follows it once a
    // leader decided it.
    let checks = leading(&replicas, || {
        let timing = |r: &Replica| r.exchange.with(|c, now| c.timing(now));
        let deadline = Instant::now() + STUCK;
        let mut tick = 0;
        while replicas.iter().any(|r| timing(r) != raised) {
            assert!(Instant::now() < deadline, "{}", states(&replicas));
            decide(&mut lanes, tick, [0; 3]);
            tick += 1;
        }
        all_commit(&mut lanes, tick);
        judged((&replicas, &mut lanes), &set.starting, |checks| {
            matches!(checks, [Some(None), Some(None), Some(Some((_, true)))])
        })
    });
    assert_eq!(checks[2].flatten().unwrap().0.required_ns, 4_200_200_000);
    drop(lanes);
    for r in &replicas[..2] {
        r.raft.runtime_config().elect(false);
        r.raft.runtime_config().tick(false);
    }
    let deadline = Instant::now() + STUCK;
    while leader(&replicas) != 2 {
        assert!(Instant::now() < deadline, "{}", states(&replicas));
        std::thread::sleep(Duration::from_millis(20));
    }
    replicas[0].exchange.with(|c, now| {
        for _ in 0..mfdk_time::window::MEASURED {
            c.record_arrival(0, 29_500_000, now);
        }
    });
    in_force(&replicas, |t| (t.g, t.m) == (2100 * MS, 32 * MS));
    for r in replicas {
        r.stop();
    }
}

// Two engines whose outputs merge by first arrival raise g to 2.1 s. The
// third, whose output is merged in order, passed before: that verdict
// stands. Started again on an empty store it judges nothing until its log
// holds the raise, and then fails at it.
#[test]
fn a_start_check_waits_for_the_log_and_a_pass_stands() {
    let mut set = Set::new(3, false);
    set.tolerance = last_in_order;
    let mut replicas = start_set(&set);
    let mut lanes = fences(&replicas);
    judged((&replicas, &mut lanes), &set.starting, |checks| {
        checks.iter().all(|c| matches!(c, Some(None)))
    });
    drop(lanes);
    for r in &replicas[..2] {
        r.exchange.with(|c, _| c.declare_guard(2100 * MS));
    }
    in_force(&replicas, |t| t.g == 2100 * MS);
    assert!(matches!(replicas[2].start_check(&set.starting), Some(None)));
    let fresh = replace(&set, &mut replicas, [7; 32]);
    let deadline = Instant::now() + STUCK;
    let failed = loop {
        match fresh.start_check(&set.starting) {
            None => assert!(Instant::now() < deadline, "never judged"),
            Some(check) => break check.expect("it passed on a log it had not read").0,
        }
    };
    assert_eq!(failed.required_ns, 4_200_200_000);
    replicas.push(fresh);
    for r in replicas {
        r.stop();
    }
}

// Two engines raise g to 2.1 s while the third is stopped: they hold the raise
// in time, the third starts again, learns it past its deadline and holds it
// unresolved. Until a leader decides the raise, the third follows the timing
// before it. The two are kept from the lead, and the third decides, itself
// withdrawn and with the raise unresolved: every engine then commits again, on
// one timing.
#[test]
fn a_leader_that_learned_a_raise_late_settles_it_for_every_engine() {
    retried(a_raise_learned_late);
}

fn a_raise_learned_late() -> Result<(), String> {
    let mut set = Set::new(3, false);
    // No merge has a tolerance that g could pass.
    set.tolerance = |_| None;
    let mut replicas = start_set(&set);
    replicas.pop().unwrap().stop();
    enter(&replicas, RAISED);
    let raised = |replicas: &[Replica]| {
        let g = |r: &Replica| r.exchange.with(|c, now| c.timing(now).g);
        replicas.iter().all(|r| g(r) == 2100 * MS)
    };
    let deadline = Instant::now() + STUCK;
    while !raised(&replicas) {
        assert!(Instant::now() < deadline, "{}", states(&replicas));
        std::thread::sleep(Duration::from_millis(20));
    }
    replicas.push(again(&set, 2));
    formed(&replicas, &replicas.iter().map(|r| r.id).collect());
    // The leader can append the raise before the third's contact core reads
    // its log. The third, which computed no tick since its start, then holds
    // the raise in time.
    let deadline = Instant::now() + STUCK;
    while replicas[2]
        .exchange
        .with(|c, _| c.unresolved_here().count())
        == 0
    {
        if raised(&replicas[2..]) {
            replicas.into_iter().for_each(Replica::stop);
            return Err("the third engine took the raise in time".into());
        }
        assert!(Instant::now() < deadline, "{}", states(&replicas));
        std::thread::sleep(Duration::from_millis(20));
    }
    let behind = || {
        let unresolved = || {
            replicas[2]
                .exchange
                .with(|c, _| c.unresolved_here().count())
        };
        let deadline = Instant::now() + STUCK;
        while unresolved() == 0 {
            assert!(Instant::now() < deadline, "{}", states(&replicas));
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    // A peer's report lists the raise before the third's log holds it, and
    // the two vote for no engine whose log lacks an entry of theirs.
    let last = |r: &Replica| r.raft.metrics().borrow().last_log_index;
    let deadline = Instant::now() + STUCK;
    while last(&replicas[2]) < last(&replicas[0]) {
        assert!(Instant::now() < deadline, "{}", states(&replicas));
        std::thread::sleep(Duration::from_millis(20));
    }
    // Either may lead by now, and its heartbeats keep the third from it.
    for r in &replicas[..2] {
        r.raft.runtime_config().elect(false);
        r.raft.runtime_config().tick(false);
    }
    let deadline = Instant::now() + STUCK;
    while leader(&replicas) != 2 {
        assert!(Instant::now() < deadline, "{}", states(&replicas));
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut lanes = fences(&replicas);
    decide(&mut lanes, 0, [0; 3]);
    assert!(replicas[2].exchange.with(|c, _| c.withdrawn().is_some()));
    behind();
    leading(&replicas, || {
        let mut tick = 1;
        let deadline = Instant::now() + STUCK;
        while !raised(&replicas) {
            assert!(Instant::now() < deadline, "{}", states(&replicas));
            decide(&mut lanes, tick, [0; 3]);
            tick += 1;
        }
        all_commit(&mut lanes, tick);
    });
    drop(lanes);
    for r in replicas {
        r.stop();
    }
    Ok(())
}

/// The replica that leads the set, by its index in `replicas`.
fn leader(replicas: &[Replica]) -> usize {
    let deadline = Instant::now() + STUCK;
    loop {
        let led = replicas.iter().position(|r| {
            let m = r.raft.metrics().borrow().clone();
            m.current_leader == Some(r.id)
        });
        if let Some(k) = led {
            return k;
        }
        assert!(
            Instant::now() < deadline,
            "no replica leads:\n{}",
            states(replicas)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Each replica's raft state, whether it may lead and the exit its log
/// stopped with, for a test that fails or tries again.
fn states(replicas: &[Replica]) -> String {
    let state = |r: &Replica| {
        let m = r.raft.metrics().borrow().clone();
        format!(
            "{}: {:?}, term {}, leader {:?}, vote {:?}, last log {:?}, applied {:?}, group epoch {:?}, may lead {}, stopped {:?}\n",
            r.id,
            m.state,
            m.current_term,
            m.current_leader,
            m.vote,
            m.last_log_index,
            m.last_applied,
            r.store.group_epoch(),
            r.exchange.may_lead(),
            r.stopped().map(|e| (e.code, e.message)),
        )
    };
    replicas.iter().map(state).collect()
}

/// Runs `attempt` up to three times while it returns why it showed
/// nothing: a leader under load can miss the turns a case needs before
/// its quorum gate shuts. A failure the case shows is never tried again.
fn retried(attempt: fn() -> Result<(), String>) {
    for k in 1..=3 {
        match attempt() {
            Ok(()) => return,
            Err(cause) => eprintln!("attempt {k} showed nothing: {cause}"),
        }
    }
    panic!("three attempts showed nothing");
}

/// Decides ticks past `tick` on every fence until every engine committed
/// one. A lane that diverged commits again only once it installs a
/// snapshot or takes the set's state, which no caller drives, so it
/// fails at once, naming the indices observed unresolved while waiting.
/// The lane holds those entries back until a decision arrives.
fn committing(fences: &mut [Lane], tick: &mut u64) {
    let deadline = Instant::now() + STUCK;
    let mut history = vec![Vec::new(); fences.len()];
    while Instant::now() < deadline {
        *tick += 1;
        if !decide(fences, *tick, [0; 3]).0.contains(&false) {
            return;
        }
        for (k, (_, _, exchange)) in fences.iter().enumerate() {
            let held = &mut history[k];
            let diverged = exchange.with(|c, _| {
                for index in c.unresolved_here() {
                    if !held.contains(&index) {
                        held.push(index);
                    }
                }
                c.diverged()
            });
            assert!(
                !diverged,
                "lane {k} diverged by tick {tick}, after holding unresolved {held:?}"
            );
        }
    }
    let lanes: Vec<_> = fences
        .iter()
        .enumerate()
        .map(|(k, (_, _, exchange))| {
            let (withdrawn, unresolved) =
                exchange.with(|c, _| (c.withdrawn(), c.unresolved_here().collect::<Vec<_>>()));
            format!("lane {k}: withdrawn {withdrawn:?}, unresolved {unresolved:?}")
        })
        .collect();
    panic!(
        "no tick committed on every lane by tick {tick}: {}",
        lanes.join(", ")
    );
}

/// Takes `r`'s timeline up to now as its reducer would, holding back what
/// the contact core holds unresolved and what it does not know committed:
/// a command taken before the leader's decision on it diverges the replica
/// once the decision moves it.
fn reduce_to_now(r: &Replica, reduce: impl FnOnce(&[(Slot, Envelope)]) -> Vec<u8>) {
    let now = tai_now();
    let (committed, unresolved) = r.exchange.with(|c, _| {
        (
            c.last_committed().map_or(0, |l| l.index),
            c.unresolved_here().collect::<Vec<_>>(),
        )
    });
    let held = |index: u64| index > committed || unresolved.contains(&index);
    let mut c = r.commands.timeline().lock().unwrap();
    c.advance(now, held, reduce);
}

/// Drives the departure of replica `k` of `replicas`, which have each a
/// fence in `fences`, from SIGTERM until it leaves, deciding a tick on
/// every fence between steps, and returns its steps, each once in the
/// order first taken.
fn depart(replicas: &[Replica], k: usize, fences: &mut [Lane], tick: &mut u64) -> Vec<Step> {
    let r = &replicas[k];
    // A skew budget of 1 s, where the test's timing would give 100 times
    // the design's. Each step below is one decided tick apart, about
    // 40 ms, so a departure that left at A without the budget is seen
    // well within it.
    let set = mfdk_replica::depart::Set {
        skew: 1000 * MS,
        ..r.departure
    };
    // An API that cannot be read, as good as none.
    let api = |n: &str| (n == "KUBERNETES_SERVICE_HOST").then(|| "10.0.0.1".to_owned());
    let mut drain = r.depart(api, set);
    let mut steps: Vec<Step> = Vec::new();
    // The Drain bounds the departure: it leaves by T_gate and its drain,
    // together 185 s, longer than STUCK. The deadline, about twice that,
    // only ends a departure that never leaves.
    let deadline = Instant::now() + Duration::from_secs(300);
    let a = loop {
        assert!(Instant::now() < deadline, "never left: {steps:?}");
        let step = r.drain(&mut drain);
        if steps.last() != Some(&step) {
            steps.push(step);
        }
        if let Step::Leave(_) = step {
            let a = match steps.iter().find(|s| matches!(s, Step::Write { .. })) {
                Some(Step::Write { until }) => *until,
                _ => panic!("no Departure committed: {steps:?}"),
            };
            // It writes until A and withholds for the skew budget past
            // it before it leaves.
            assert!(tai_now() >= a + set.skew, "left within the skew budget");
            break a;
        }
        *tick += 1;
        decide(fences, *tick, [0; 3]);
    };
    // A tick that starts past A is withheld by the departed replica's
    // fence, while the others commit on.
    let deadline = Instant::now() + STUCK;
    while Instant::now() < deadline {
        *tick += 1;
        let past = tai_now() > a;
        let (decided, _) = decide(fences, *tick, [0; 3]);
        if past {
            assert!(!decided[k], "tick {tick} committed past A");
        }
        if past && (0..decided.len()).all(|i| i == k || decided[i]) {
            return steps;
        }
    }
    panic!("the others committed no tick past A");
}

// An engine that follows departs through the gate: without an API it
// classifies as unknown, gated, asks for its Departure, which the
// leader stamps at once with every voter in contact, writes until its A
// and leaves; from A its fence withholds while the set commits on.
#[test]
fn a_follower_departs_through_the_gate_and_the_set_commits_on() {
    if let Some(log) = logged("a_follower_departs_through_the_gate_and_the_set_commits_on") {
        let msg = "departure: the API: KUBERNETES_SERVICE_PORT is not set";
        assert_eq!(log.of("departure.api"), [json!({"msg": msg})]);
        return;
    }
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let mut fences = fences(&replicas);
    let mut tick = 0;
    leading(&replicas, || {
        committing(&mut fences, &mut tick);
        let k = (leader(&replicas) + 1) % 3;
        let steps = depart(&replicas, k, &mut fences, &mut tick);
        // The leader may stamp the Departure before the first step.
        let write = steps.iter().position(|s| matches!(s, Step::Write { .. }));
        let write = write.unwrap();
        assert!(
            steps[..write]
                .iter()
                .all(|s| *s == Step::Wait { gated: true }),
            "{steps:?}"
        );
        assert_eq!(steps[write + 1..], [Step::Leave(None)]);
    });
    for r in replicas {
        r.stop();
    }
}

// The leader departs by handing the leadership over first: it goes
// silent once a successor caught up, another engine wins the election
// and stamps the old leader's Departure, which then writes until A and
// leaves.
#[test]
fn a_departing_leader_hands_over_and_its_successor_stamps_its_departure() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let mut fences = fences(&replicas);
    let mut tick = 0;
    leading(&replicas, || {
        committing(&mut fences, &mut tick);
        let k = leader(&replicas);
        // An unknown departure hands over only while another engine
        // produces: once a baseline names the withdrawn engines.
        let deadline = Instant::now() + STUCK;
        while !replicas[k].exchange.with(|c, now| c.peer_produces(now)) {
            assert!(Instant::now() < deadline, "no other engine produces");
            tick += 1;
            decide(&mut fences, tick, [0; 3]);
        }
        let steps = depart(&replicas, k, &mut fences, &mut tick);
        assert_eq!(steps[0], Step::HandOver, "{steps:?}");
        // The successor may stamp the Departure before the next step.
        let write = steps.iter().position(|s| matches!(s, Step::Write { .. }));
        let write = write.unwrap();
        let waits = &steps[1..write];
        assert!(
            waits.iter().all(|s| *s == Step::Wait { gated: true }),
            "{steps:?}"
        );
        assert_eq!(steps[write + 1..], [Step::Leave(None)]);
        assert_ne!(leader(&replicas), k);
    });
    for r in replicas {
        r.stop();
    }
}

// Two engines whose scale-in Departure committed leave the voter set:
// the leader stamps both, ungated, and steps the set down by two. They
// stay out while they still run, though the peer list names them: from
// then on the configuration, not the engine count of the instance, sets
// the voter count, and the leader adds neither back as a learner.
#[test]
fn engines_scaled_in_are_removed_from_the_voters() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let mut fences = fences(&replicas);
    let mut tick = 0;
    leading(&replicas, || {
        committing(&mut fences, &mut tick);
        let l = leader(&replicas);
        for (_, r) in replicas.iter().enumerate().filter(|&(k, _)| k != l) {
            r.exchange
                .with(|c, _| c.depart(Some(Class::ScaleIn), false));
        }
        let members = || {
            let m = replicas[l].raft.metrics().borrow().clone();
            let config = m.membership_config.membership();
            let voters: BTreeSet<NodeId> = config.voter_ids().collect();
            let learners: BTreeSet<NodeId> = config.learner_ids().collect();
            (voters, learners)
        };
        let alone = (BTreeSet::from([replicas[l].id]), BTreeSet::new());
        let deadline = Instant::now() + STUCK;
        while members().0 != alone.0 {
            assert!(
                Instant::now() < deadline,
                "the engines scaled in are still voters"
            );
            tick += 1;
            decide(&mut fences, tick, [0; 3]);
        }
        // Held for 50 ticks, and for 20 of the leader's turns at least:
        // a turn would add them back at once.
        let held = Instant::now();
        for n in 0.. {
            if n >= 50 && held.elapsed() >= Duration::from_secs(2) {
                break;
            }
            tick += 1;
            decide(&mut fences, tick, [0; 3]);
            assert_eq!(members(), alone, "{n} ticks after the removal");
        }
    });
    for r in replicas {
        r.stop();
    }
}

/// The voters of `r`'s newest configuration: one set, or the old and the
/// new half of a joint one.
fn halves(r: &Replica) -> Vec<BTreeSet<NodeId>> {
    let m = r.raft.metrics().borrow().clone();
    m.membership_config.membership().get_joint_config().clone()
}

// openraft leaves a change in its joint configuration when the leader
// that began it loses leadership before the second step commits; here
// the change of the leader to itself alone is dropped after its first
// step, which leaves the same: a committed joint configuration and no
// change in flight. The leader completes it to its new half, and the
// set then grows back to three as at a first start. Left joint, every
// election and commit needs a majority of both halves.
#[test]
fn a_committed_joint_configuration_is_completed() {
    let set = Set::new(3, false);
    let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    let uniform = |r: &Replica, voters: &BTreeSet<NodeId>| {
        let m = r.raft.metrics().borrow().clone();
        halves(r) == [voters.clone()] && m.last_applied >= *m.membership_config.log_id()
    };
    let l = &replicas[leader(&replicas)];
    let deadline = Instant::now() + STUCK;
    while !uniform(l, &set.ids()) {
        assert!(Instant::now() < deadline, "the set never formed uniform");
        std::thread::sleep(Duration::from_millis(10));
    }
    let alone = BTreeSet::from([l.id]);
    {
        // Polled once, the change sends its first step; dropped, it never
        // sends the second.
        let change = std::pin::pin!(l.raft.change_membership(alone.clone(), false));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(change.poll(&mut cx).is_pending());
    }
    while halves(l) != [set.ids(), alone.clone()] {
        assert!(Instant::now() < deadline, "never joint: {:?}", halves(l));
        std::thread::sleep(Duration::from_millis(1));
    }
    let (mut was_alone, deadline) = (false, Instant::now() + STUCK);
    while !(was_alone && replicas.iter().all(|r| uniform(r, &set.ids()))) {
        assert!(
            Instant::now() < deadline,
            "never completed: {:?}",
            replicas.iter().map(halves).collect::<Vec<_>>()
        );
        was_alone |= uniform(l, &alone);
        std::thread::sleep(Duration::from_millis(1));
    }
    for r in replicas {
        r.stop();
    }
}

// A committed `unknown` Departure has the leader read the API for the
// StatefulSet's replicas, and here the API holds every answer until the
// set completed a joint configuration: a turn that waited on the read
// would leave the set joint. The read stays in flight across turns, the
// change completes, and the late answer, one engine, scales the departed
// voter in.
#[test]
fn a_joint_configuration_completes_while_the_api_holds_its_answer() {
    let set = Set::new(3, false);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let released = std::sync::Arc::new(AtomicBool::new(false));
    let release = released.clone();
    let answer = move |line: &str| {
        while !release.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
        match line {
            "GET /apis/apps/v1/namespaces/ns/statefulsets/tc" => {
                let status = r#""updateRevision":"tc-1""#;
                (
                    200,
                    format!(r#"{{"spec":{{"replicas":1}},"status":{{{status}}}}}"#),
                )
            }
            _ => (404, String::new()),
        }
    };
    let dir = set.path("");
    let (var, requests) = common::api(&dir, &runtime, answer);
    // Releases the API also when a check fails, so the runtime can stop.
    let _release = Stop(&released);
    let replicas: Vec<Replica> = (0..3)
        .map(|k| {
            set.engine_with(k, [7; 32], tai_now, set.marker.clone(), &var)
                .unwrap()
        })
        .collect();
    formed(&replicas, &set.ids());
    let uniform = |r: &Replica, voters: &BTreeSet<NodeId>| {
        let m = r.raft.metrics().borrow().clone();
        halves(r) == [voters.clone()] && m.last_applied >= *m.membership_config.log_id()
    };
    let l = leader(&replicas);
    let deadline = Instant::now() + STUCK;
    while !uniform(&replicas[l], &set.ids()) {
        assert!(Instant::now() < deadline, "the set never formed uniform");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Slot 1 or 2, at or above the API's one engine.
    let departs = &replicas[if l == 2 { 1 } else { 2 }];
    let departed = departs.id;
    (departs.exchange).with(|c, _| c.depart(Some(Class::Unknown), true));
    let departure = Entry {
        e_ns: 0,
        floor_ns: 0,
        body: Body::Departure(mfdk_replica::depart::Departure {
            voter: departed,
            class: Class::Unknown,
            apply_ns: tai_now() + 600_000 * MS,
        }),
    }
    .encode()
    .unwrap();
    runtime
        .block_on(replicas[l].raft.client_write(departure))
        .unwrap();
    let reading = || {
        let requests = requests.lock().unwrap();
        requests
            .iter()
            .any(|r| r.starts_with("GET /apis/apps/v1/namespaces/ns/statefulsets/tc "))
    };
    while !reading() {
        assert!(Instant::now() < deadline, "the leader never read the API");
        std::thread::sleep(Duration::from_millis(1));
    }
    let alone = BTreeSet::from([replicas[l].id]);
    {
        // Polled once, the change sends its first step; dropped, it never
        // sends the second.
        let change = std::pin::pin!(replicas[l].raft.change_membership(alone.clone(), false));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(change.poll(&mut cx).is_pending());
    }
    let deadline = Instant::now() + STUCK;
    while !uniform(&replicas[l], &alone) {
        assert!(
            Instant::now() < deadline,
            "never completed: {:?}",
            halves(&replicas[l])
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    released.store(true, Ordering::Release);
    let leaving = || replicas[l].exchange.with(|c, _| c.leaving());
    while !leaving().contains(&departed) {
        assert!(Instant::now() < deadline, "the answer was not taken");
        std::thread::sleep(Duration::from_millis(10));
    }
    for r in replicas {
        r.stop();
    }
}

// The same, with the leader that began the change lost before its
// second step: the leader of three changes to the other two, and stops
// once both hold the joint configuration, which they may not know
// committed yet. Either then leads under it and completes it, once its
// own term commits it. When the lost leader completed it first, the set
// is formed again.
#[test]
fn a_joint_configuration_its_leader_left_is_completed_by_the_next() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for _ in 0..5 {
        let set = Set::new(3, false);
        let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
        formed(&replicas, &set.ids());
        let uniform = |r: &Replica, voters: &BTreeSet<NodeId>| {
            let m = r.raft.metrics().borrow().clone();
            halves(r) == [voters.clone()] && m.last_applied >= *m.membership_config.log_id()
        };
        let l = leader(&replicas);
        let deadline = Instant::now() + STUCK;
        while !uniform(&replicas[l], &set.ids()) {
            assert!(Instant::now() < deadline, "the set never formed uniform");
            std::thread::sleep(Duration::from_millis(10));
        }
        let lost = replicas[l].id;
        let rest: BTreeSet<NodeId> = set.ids().into_iter().filter(|&id| id != lost).collect();
        let others = || replicas.iter().filter(|r| r.id != lost);
        {
            let change = std::pin::pin!(replicas[l].raft.change_membership(rest.clone(), false));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(change.poll(&mut cx).is_pending());
        }
        while !others().all(|r| halves(r) == [set.ids(), rest.clone()]) {
            assert!(Instant::now() < deadline, "never joint");
            std::thread::sleep(Duration::from_millis(1));
        }
        runtime.block_on(replicas[l].raft.shutdown()).unwrap();
        let deadline = Instant::now() + STUCK;
        while !others().all(|r| uniform(r, &rest)) {
            assert!(
                Instant::now() < deadline,
                "never completed: {:?}",
                others().map(halves).collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let by = |r: &Replica| {
            let m = r.raft.metrics().borrow().clone();
            m.membership_config.log_id().map(|id| id.leader_id.node_id)
        };
        let completed_by = others().map(by).collect::<Vec<_>>();
        for r in replicas {
            r.stop();
        }
        if completed_by.iter().all(|&by| by != Some(lost)) {
            return;
        }
    }
    panic!("the lost leader completed its change each time");
}

// Allow the first start to hear every slot while the last two log
// addresses stay free for a stalled listener or a later start.
fn contact_only(set: &Set) -> Vec<Replica> {
    (3..5)
        .map(|k| {
            set.engine_with(k, [7; 32], tai_now, set.marker.clone(), |name| {
                (name == "MFDK_PEER_LISTEN").then(|| "127.0.0.1:0".into())
            })
            .unwrap()
        })
        .collect()
}

// openraft answers an add only once its entry commits or is truncated,
// and one a leader entered as its quorum went silent may never be: the
// restart rules, which run at the start of every turn, would stop with
// the turn waiting on it. Here three of five engines form a set; the
// leader's ticks stop, so its quorum gate keeps the last acknowledgement
// and stays open, and the other two voters' logs stop while their
// contact runs on. Slot 3 then starts, and the leader adds it
// by an entry nothing commits. Its next report names slot 3, which only
// the restart rules' turn writes. A run whose leader's gate shut before
// the add shows nothing and runs again.
#[test]
fn the_restart_rules_run_on_while_an_add_cannot_commit() {
    retried(an_add_cannot_commit);
}

fn an_add_cannot_commit() -> Result<(), String> {
    let set = Set::new(5, false);
    let reports = contact_only(&set);
    let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &replicas.iter().map(|r| r.id).collect());
    reports.into_iter().for_each(Replica::stop);
    let l = leader(&replicas);
    let followers = || replicas.iter().enumerate().filter(|(k, _)| *k != l);
    for (_, r) in followers() {
        r.raft.runtime_config().elect(false);
    }
    replicas[l].raft.runtime_config().tick(false);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for (_, r) in followers() {
        runtime.block_on(r.raft.shutdown()).unwrap();
    }
    let fresh = again(&set, 3);
    let m = || replicas[l].raft.metrics().borrow().clone();
    let added = || {
        m().membership_config
            .membership()
            .learner_ids()
            .any(|id| id == fresh.id)
    };
    let deadline = Instant::now() + STUCK;
    while !added() {
        // The add's own entry shuts the gate, so it is read again after.
        if !replicas[l].exchange.may_lead() && !added() {
            let cause = format!("its gate shut before the add:\n{}", states(&replicas));
            fresh.stop();
            replicas.into_iter().for_each(Replica::stop);
            return Err(cause);
        }
        assert!(
            Instant::now() < deadline,
            "slot 3 was never added:\n{}",
            states(&replicas)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let named = || {
        let latest = fresh.exchange.latest();
        latest
            .get(&l.to_string())
            .is_some_and(|r| r.names == Names::This)
    };
    // Turns are 100 ms apart, and a bounded one returns within another
    // 100 ms; an unbounded one never does.
    let deadline = Instant::now() + STUCK;
    while !named() {
        assert!(
            Instant::now() < deadline,
            "the leader's rules stopped at the add"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let m = m();
    assert!(
        m.last_applied < *m.membership_config.log_id(),
        "the add committed"
    );
    fresh.stop();
    for r in replicas {
        r.stop();
    }
    Ok(())
}

// A Hello to a peer that never answers hangs until its own timeout of
// 5 s, and the turn's TURN cuts it off. Here two un-added peers of
// five engines take every connection and answer none: each turn ends
// at the one it reached, and the next dials the other first, well within
// the 5 s a Hello alone would hold the turn.
#[test]
fn a_peer_a_turn_did_not_reach_is_dialled_at_the_next() {
    let set = Set::new(5, false);
    let silent: Vec<TcpListener> = (3..5)
        .map(|k| {
            let l = TcpListener::bind(set.log(k)).unwrap();
            l.set_nonblocking(true).unwrap();
            l
        })
        .collect();
    let reports = contact_only(&set);
    let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    // Accepted and held open, unanswered, as the kernel's backlog would.
    let mut held = Vec::new();
    let mut dialled = [None; 2];
    let deadline = Instant::now() + STUCK;
    loop {
        for (k, l) in silent.iter().enumerate() {
            while let Ok((stream, _)) = l.accept() {
                held.push(stream);
                dialled[k].get_or_insert_with(Instant::now);
            }
        }
        match dialled {
            [Some(_), Some(_)] => break,
            [Some(t), None] | [None, Some(t)] => assert!(
                t.elapsed() < Duration::from_millis(2500),
                "the turns never went on to the other peer"
            ),
            [None, None] => assert!(Instant::now() < deadline, "no peer dialled"),
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    for r in replicas.into_iter().chain(reports) {
        r.stop();
    }
}

// A `Restart` nothing commits is entered once: a copy entered after it
// would commit after it, and the engines take the last one applied as
// the start they reset at. Here the leader of an unbounded set is an
// unbuilt joiner with no built peer to join from, and a `Restart` went
// unheld past its start, so the leader stamps it again; the other
// voter's log stops first, so the new copy cannot commit, and the leader
// enters it once. A run whose leader's gate shut before it stamped again
// shows nothing and runs again; a second copy entered is the failure.
#[test]
fn a_restart_stamped_again_while_nothing_commits_is_entered_once() {
    retried(a_restart_nothing_commits);
}

fn a_restart_nothing_commits() -> Result<(), String> {
    let set = Set::of("unbounded", 3, false);
    let mut replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    // Slot 0 started the set: the one engine built.
    replicas.remove(0).stop();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let l = leader(&replicas);
    let f = 1 - l;
    let deadline = Instant::now() + STUCK;
    while !replicas[l].exchange.may_lead() {
        assert!(Instant::now() < deadline, "the leader never led its quorum");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Unheld by 2g + w past its start five seconds from now, when slot 0
    // is long silent.
    let due = tai_now() + 5_000 * MS;
    let restart = Entry {
        e_ns: 0,
        floor_ns: 0,
        body: Body::Restart {
            timing: TIMING,
            start_ns: due - 2 * TIMING.g - TIMING.w,
            formed_ns: 0,
            cause: mfdk_replica::restart::Cause::MajorityLost,
        },
    };
    let restart = restart.encode().unwrap();
    runtime
        .block_on(replicas[l].raft.client_write(restart))
        .unwrap();
    let restarts = || {
        let restart = |e: &LogEntry| match &e.payload {
            EntryPayload::Normal(bytes) => {
                matches!(
                    Entry::decode(bytes).map(|e| e.body),
                    Ok(Body::Restart { .. })
                )
            }
            _ => false,
        };
        log(&replicas[l]).iter().filter(|e| restart(e)).count()
    };
    // The follower stops a turn before the restart is due. The leader's
    // ticks stop first, so its quorum gate keeps the follower's last
    // acknowledgement until the copy's own entry reports how long ago that
    // was: within the gate's 300 ms, a turn later the gate is still open.
    std::thread::sleep(Duration::from_nanos(
        due.saturating_sub(100 * MS + tai_now()),
    ));
    // Counted before the shutdown: a copy stamped while it runs is the
    // one the case checks, not a reason to run again.
    let before = restarts();
    replicas[f].raft.runtime_config().elect(false);
    replicas[l].raft.runtime_config().tick(false);
    runtime.block_on(replicas[f].raft.shutdown()).unwrap();
    if before > 1 {
        let cause = format!(
            "restamped before the follower stopped:\n{}",
            states(&replicas)
        );
        replicas.into_iter().for_each(Replica::stop);
        return Err(cause);
    }
    let deadline = Instant::now() + STUCK;
    while restarts() < 2 {
        // A copy entered as the gate shut is in the log once it shut.
        if !replicas[l].exchange.may_lead() && restarts() < 2 {
            let cause = format!("its gate shut before a restamp:\n{}", states(&replicas));
            replicas.into_iter().for_each(Replica::stop);
            return Err(cause);
        }
        assert!(
            Instant::now() < deadline,
            "never stamped again:\n{}",
            states(&replicas)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(restarts(), 2, "entered again");
    let m = replicas[l].raft.metrics().borrow().clone();
    assert!(
        m.last_applied.map(|a| a.index) < m.last_log_index,
        "the copy committed"
    );
    for r in replicas {
        r.stop();
    }
    Ok(())
}

// A roll departs the witness of a 2 + W set first. Its own StatefulSet
// names another revision, so it classifies as a roll, waits at the gate,
// the leading engine stamps its Departure, and it leaves with nothing
// unfinished, well before the grace would cut its wait short; the
// engines commit on.
#[test]
fn a_rolled_witness_departs_once_its_departure_committed() {
    let set = Set::new(2, true);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (replicas, mut witness) = with_witness(&set, &runtime);
    let mut fences = fences(&replicas);
    let mut tick = 0;
    let roll = Api {
        current: false,
        replicas: 2,
        ordinal: 0,
        deleting: false,
    };
    let stop = AtomicBool::new(false);
    leading(&replicas, || {
        committing(&mut fences, &mut tick);
        std::thread::scope(|s| {
            // Ends the deciding thread also when a check fails, so the
            // scope can join it.
            let _stop = Stop(&stop);
            let deciding = s.spawn(|| {
                while !stop.load(Ordering::Acquire) {
                    tick += 1;
                    decide(&mut fences, tick, [0; 3]);
                }
                committing(&mut fences, &mut tick);
            });
            // Only a hang reaches the bound.
            let departing = witness.depart(async { Some(roll) });
            let bound = STUCK;
            let left = runtime.block_on(async { tokio::time::timeout(bound, departing).await });
            stop.store(true, Ordering::Release);
            assert_eq!(left.expect("the witness left").unwrap(), None);
            deciding.join().unwrap();
        });
    });
    runtime.block_on(witness.stop());
    for r in replicas {
        r.stop();
    }
}

// A revert left the witness pod of a 2 + W set on another revision, not
// ready, while its StatefulSet's revisions are equal again: the engine
// that leads deletes it, once, for the uid it judged, and the follower
// reads nothing. An engine pod still starting on the update revision
// stays. The follower and the witness hold no election, so the leader
// stays the same under any load, and the remedy runs at 100 ms turns
// with a T_DEL of 1 s.
#[test]
fn the_leader_deletes_a_witness_pod_a_revert_left_behind() {
    if let Some(log) = logged("the_leader_deletes_a_witness_pod_a_revert_left_behind") {
        let msg = "remedy: deleted pod tc-w-0, left behind by a revert";
        let deleted = json!({"msg": msg, "pod": "tc-w-0"});
        assert_eq!(log.of("remedy.deleted"), [deleted]);
        let msg = "remedy: the API: KUBERNETES_SERVICE_PORT is not set";
        assert_eq!(log.of("remedy.api")[0], json!({"msg": msg}));
        return;
    }
    let set = Set::new(2, true);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (replicas, witness) = with_witness(&set, &runtime);
    let l = leader(&replicas);
    replicas[1 - l].raft.runtime_config().elect(false);
    witness.raft.runtime_config().elect(false);
    // A deleted pod is gone.
    let gone = AtomicBool::new(false);
    let answer = move |line: &str| {
        let sets = "GET /apis/apps/v1/namespaces/ns/statefulsets/";
        let pods = "GET /api/v1/namespaces/ns/pods/";
        let set = |r: &str, n: u32| {
            let status = format!(r#""currentRevision":"{r}","updateRevision":"{r}""#);
            format!(r#"{{"spec":{{"replicas":{n}}},"status":{{{status}}}}}"#)
        };
        let pod = |uid: &str, r: &str, ready: &str| {
            let meta = format!(r#""uid":"{uid}","labels":{{"controller-revision-hash":"{r}"}}"#);
            let ready = format!(r#""conditions":[{{"type":"Ready","status":"{ready}"}}]"#);
            format!(r#"{{"metadata":{{{meta}}},"status":{{{ready}}}}}"#)
        };
        match line {
            l if l == format!("{sets}tc") => (200, set("tc-1", 2)),
            l if l == format!("{sets}tc-w") => (200, set("tc-w-1", 1)),
            l if l == format!("{pods}tc-w-0") && !gone.load(Ordering::Acquire) => {
                (200, pod("w0", "tc-w-2", "False"))
            }
            l if l == format!("{pods}tc-0") => (200, pod("e0", "tc-1", "True")),
            l if l == format!("{pods}tc-1") => (200, pod("e1", "tc-1", "False")),
            "DELETE /api/v1/namespaces/ns/pods/tc-w-0" => {
                gone.store(true, Ordering::Release);
                (200, "{}".into())
            }
            _ => (404, String::new()),
        }
    };
    let dir = set.path("");
    let (var, requests) = common::api(&dir, &runtime, answer);
    let turn = Duration::from_millis(100);
    // An engine that cannot reach the API runs no remedy, and says so.
    let portless = |n: &str| var(n).filter(|_| n != "KUBERNETES_SERVICE_PORT");
    replicas[l].remedy(portless, (turn, Duration::from_secs(1)));
    // Each engine with a token of its own, which names it to the API.
    for (k, r) in replicas.iter().enumerate() {
        let sa = dir.join(format!("sa-{k}"));
        std::fs::create_dir_all(&sa).unwrap();
        std::fs::copy(dir.join("ca.pem"), sa.join("ca.crt")).unwrap();
        std::fs::write(sa.join("token"), format!("engine-{k}")).unwrap();
        let sa = sa.display().to_string();
        let var = |n: &str| match n {
            "MFDK_SERVICE_ACCOUNT" => Some(sa.clone()),
            _ => var(n),
        };
        r.remedy(var, (turn, Duration::from_secs(1)));
    }
    let deletes = || {
        let requests = requests.lock().unwrap();
        let deletes = requests.iter().filter(|r| r.starts_with("DELETE "));
        deletes.cloned().collect::<Vec<_>>()
    };
    // Only a hang reaches the bound.
    let deadline = Instant::now() + STUCK;
    while deletes().is_empty() {
        assert!(Instant::now() < deadline, "no pod deleted");
        std::thread::sleep(turn / 2);
    }
    // Ten more turns.
    std::thread::sleep(turn * 10);
    let deleted = deletes();
    assert_eq!(deleted.len(), 1, "{deleted:#?}");
    assert!(deleted[0].starts_with("DELETE /api/v1/namespaces/ns/pods/tc-w-0 HTTP/1.1\r\n"));
    assert!(deleted[0].ends_with(r#"{"preconditions":{"uid":"w0"}}"#));
    assert_eq!(leader(&replicas), l);
    let token = format!("\r\nAuthorization: Bearer engine-{l}\r\n");
    for request in requests.lock().unwrap().iter() {
        assert!(request.contains(&token), "{request}");
    }
    for r in replicas {
        r.stop();
    }
    drop(witness);
}

// A panic in `process` halts the replica at its tick, with no exit: from
// that tick on its fence withholds every tick, which its peers' fences
// would have it commit.
#[test]
fn a_panic_in_process_withholds_the_engines_ticks_from_its_tick_on() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let rate = mfdk_time::Rate::new(50, 1).unwrap();
    let splice = mfdk_replica::baseline::Splice::new(0, rate, 1, false);
    let mut catches = Vec::new();
    let mut fences: Vec<_> = replicas
        .iter()
        .map(|r| {
            let (fence, decider, catch) = mfdk_runtime::replica::fence(
                r,
                vec![splice],
                vec![true],
                1,
                mfdk_rt::ring::ring(1).1,
                common::shadow(),
            );
            catches.push(catch);
            (fence, decider, r.exchange.clone())
        })
        .collect();
    leading(&replicas, || {
        let deadline = Instant::now() + STUCK;
        let mut tick = 0;
        while decide(&mut fences, tick, [5, 5, 5]).0 != [true; 3] {
            assert!(Instant::now() < deadline, "no tick committed");
            tick += 1;
        }
        let mut armed = catches[0].arm().unwrap();
        let outcome = catches[0].call(&mut armed, tai_now(), || panic!("the function's own panic"));
        assert_eq!(outcome, HALTED);
        for tick in tick + 1..tick + 4 {
            assert!(!decide(&mut fences, tick, [5, 5, 5]).0[0], "tick {tick}");
        }
    });
}

// A tick the catch skipped is withheld and not processed even where the
// replica's commands no longer halt it, as when the view the tick thread
// reads lags them. A second lane of the same replica faults at a later
// tick, which moves the commands' halt past a tick the first lane's view
// still halts. The first fault, at boundary 0, falls on no command, so a
// tick processed after it would end it.
#[test]
fn a_tick_the_catch_skipped_is_withheld_and_not_processed() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let rate = mfdk_time::Rate::new(50, 1).unwrap();
    let splice = mfdk_replica::baseline::Splice::new(0, rate, 1, false);
    let mut catches = Vec::new();
    let mut fences: Vec<Lane> = replicas
        .iter()
        .map(|r| {
            let (fence, decider, catch) = mfdk_runtime::replica::fence(
                r,
                vec![splice],
                vec![true],
                1,
                mfdk_rt::ring::ring(1).1,
                common::shadow(),
            );
            catches.push(catch);
            (fence, decider, r.exchange.clone())
        })
        .collect();
    let (_, mut second, mut other) = mfdk_runtime::replica::fence(
        &replicas[0],
        vec![splice],
        vec![true],
        1,
        mfdk_rt::ring::ring(1).1,
        common::shadow(),
    );
    leading(&replicas, || {
        let deadline = Instant::now() + STUCK;
        let mut tick = 0;
        while decide(&mut fences, tick, [5, 5, 5]).0 != [true; 3] {
            assert!(Instant::now() < deadline, "no tick committed");
            tick += 1;
        }
        let mut armed = catches[0].arm().unwrap();
        let panics = || -> Outcome { panic!("the function's own panic") };
        assert_eq!(catches[0].call(&mut armed, 0, panics), HALTED);
        fences[0].1.turn(&mfdk_time::Harness);
        let start = tai_now() + 20 * MS;
        assert_eq!(other.call(&mut armed, start + 1, panics), HALTED);
        second.turn(&mfdk_time::Harness);
        let skipped = catches[0].call(&mut armed, start, || Outcome::Write);
        assert_eq!(skipped, HALTED);
        let (committed, _) = decide_from(&mut fences, tick + 1, start, [5; 3], [5; 3]);
        assert!(!committed[0], "{committed:?}");
        let faults = replicas[0].exchange.with(|c, now| c.faults(now));
        assert!(faults.iter().any(|(_, f)| f.at == 0), "{faults:?}");
    });
}

// The decider reads the timeline and the contact core under two locks. A
// decision that commits between the two is gone from the core's open
// entries, while what the timeline said lacks it: such a tick waits for
// the next turn instead of committing.
#[test]
fn a_tick_waits_while_the_core_knows_a_commit_its_timeline_lacks() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let mut fences = fences(&replicas);
    leading(&replicas, || {
        let deadline = Instant::now() + STUCK;
        let mut tick = 0;
        while decide(&mut fences, tick, [0; 3]).0 != [true; 3] {
            assert!(Instant::now() < deadline, "no tick committed");
            tick += 1;
        }
        replicas[0].exchange.with(|c, _| {
            let mut ahead = c.last_committed().unwrap();
            ahead.index += 1_000;
            c.note_commit(ahead);
        });
        let (decided, _) = decide(&mut fences, tick + 1, [0; 3]);
        assert!(!decided[0], "{decided:?}");
    });
}

// A clock step fences the replica's ticks until its clock is verified
// again, and the decider then releases the fence: a tick commits only if
// the replica was verified again before its earliest commit, whenever the
// tick is decided. One whose earliest commit came before that is withheld
// for the clock, and one after it commits.
#[test]
fn a_clock_step_fences_the_ticks_until_verified_again() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let mut fences = fences(&replicas);
    leading(&replicas, || {
        let deadline = Instant::now() + STUCK;
        let mut tick = 0;
        while decide(&mut fences, tick, [0; 3]).0 != [true; 3] {
            assert!(Instant::now() < deadline, "no tick committed");
            tick += 1;
        }
        let steps = fences[0].0.clock().expect("the fence takes clock steps");
        let stepped = tai_now();
        steps.step(stepped);
        while steps.fences(u64::MAX) {
            assert!(Instant::now() < deadline, "the fence was never released");
            for (_, decider, _) in &mut fences {
                decider.turn(&mfdk_time::Harness);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(replicas[0].exchange.with(|c, now| c.clock_verified(now)));
        assert!(fences[0].0.clock_fenced(stepped), "before the release");
        // Committed or not by its earliest commit at the step, every bound
        // well ahead.
        let times = |earliest: u64| {
            let ahead = tai_now() + 20 * MS;
            mfdk_rt::schedule::Times {
                start: earliest.saturating_sub(20 * MS),
                end: earliest,
                due: earliest,
                earliest,
                bound: ahead + TIMING.d,
                withhold: ahead + TIMING.d + TIMING.w,
            }
        };
        let (decided, _) = decide_at(&mut fences, tick + 1, times(stepped), [0; 3]);
        assert_eq!(
            decided,
            [false, true, true],
            "earliest commit before the release"
        );
        let (decided, _) = decide(&mut fences, tick + 2, [0; 3]);
        assert_eq!(decided, [true; 3], "earliest commit after the release");
    });
    drop(fences);
    for r in replicas {
        r.stop();
    }
}

/// How far replica 2's TAI clock reads off the kernel's, in ns.
static OFF: AtomicI64 = AtomicI64::new(0);

fn offset_tai() -> u64 {
    tai_now().saturating_add_signed(OFF.load(Ordering::Relaxed))
}

// A step that leaves a replica's clock more than g from its peers keeps
// its ticks fenced for as long as the offset lasts, far past the 128
// report periods an estimate draws on: fresh exchanges place it outside
// g, so its decider never releases the fence, and a tick it decides is
// withheld for the clock. Back within g after a second step, the fence is
// released and a tick commits again.
#[test]
fn a_step_past_g_fences_the_ticks_while_it_lasts() {
    let set = Set::new(3, false);
    let replicas: Vec<Replica> = (0..3)
        .map(|k| match k {
            2 => set.engine_on(k, [7; 32], offset_tai),
            _ => set.engine(k, [7; 32]),
        })
        .map(Result::unwrap)
        .collect();
    formed(&replicas, &set.ids());
    let mut fences = fences(&replicas);
    leading(&replicas, || {
        let deadline = Instant::now() + STUCK;
        let mut tick = 0;
        while decide(&mut fences, tick, [0; 3]).0 != [true; 3] {
            assert!(Instant::now() < deadline, "no tick committed");
            tick += 1;
        }
        let steps = fences[2].0.clock().expect("the fence takes clock steps");
        let verified = || replicas[2].exchange.with(|c, now| c.clock_verified(now));
        for off in [2 * TIMING.g as i64, -2 * TIMING.g as i64] {
            OFF.store(off, Ordering::Relaxed);
            steps.step(offset_tai());
            let lasts = Instant::now() + Duration::from_nanos(4 * 128 * PERIOD);
            while Instant::now() < lasts {
                for (_, decider, _) in &mut fences {
                    decider.turn(&mfdk_time::Harness);
                }
                assert!(steps.fences(u64::MAX), "released {off} ns off");
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(!verified(), "verified {off} ns off");
            tick += 1;
            let (decided, _) = decide(&mut fences, tick, [0; 3]);
            assert_eq!(decided, [true, true, false], "{off} ns off");
            assert!(fences[2].0.clock_fenced(tai_now() + 40 * MS));
            OFF.store(0, Ordering::Relaxed);
            steps.step(offset_tai());
            let deadline = Instant::now() + STUCK;
            while steps.fences(u64::MAX) {
                assert!(Instant::now() < deadline, "not released back from {off}");
                for (_, decider, _) in &mut fences {
                    decider.turn(&mfdk_time::Harness);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            // On a busy host a replica can withhold a tick for its time.
            let mut decided = vec![];
            while decided != [true; 3] {
                assert!(
                    Instant::now() < deadline,
                    "back from {off} ns off: {decided:?}"
                );
                tick += 1;
                (decided, _) = decide(&mut fences, tick, [0; 3]);
            }
        }
    });
    drop(fences);
    for r in replicas {
        r.stop();
    }
}

// The leader's turns judge a replica whose clock is 3 s off, past g of 1 s,
// out on every replica, in the state and in the contact core, and clear it
// once the clock is back.
#[test]
fn the_leader_judges_a_replica_s_clock_out_and_clears_it() {
    static AHEAD: AtomicI64 = AtomicI64::new(3_000 * MS as i64);
    fn ahead() -> u64 {
        tai_now().saturating_add_signed(AHEAD.load(Ordering::Relaxed))
    }
    let set = Set::new(3, false);
    let replicas: Vec<Replica> = (0..3)
        .map(|k| match k {
            2 => set.engine_on(k, [7; 32], ahead),
            _ => set.engine(k, [7; 32]),
        })
        .map(Result::unwrap)
        .collect();
    formed(&replicas, &set.ids());
    let off = replicas[2].id;
    leading(&replicas, || {
        for out in [true, false] {
            let deadline = Instant::now() + STUCK;
            let judged = |r: &Replica| {
                let state = r.commands.timeline().lock().unwrap();
                let held = state.observed().clock_out.contains(&off);
                drop(state);
                let seen = r.exchange.with(|c, now| c.candidates(now));
                let excluded = seen.iter().any(|c| c.id == off && c.excluded);
                (held, excluded) == (out, out)
            };
            while !replicas.iter().all(judged) {
                assert!(Instant::now() < deadline, "not judged out {out}");
                std::thread::sleep(Duration::from_millis(20));
            }
            AHEAD.store(0, Ordering::Relaxed);
            replicas[2].exchange.with(|c, now| c.clock_step(now));
        }
    });
    for r in replicas {
        r.stop();
    }
}

// A replica that started with a fault record clears it once a tick at or
// after the recorded fault ran `process`: its state moved past the fault.
// Replica 0's state is not the one its record names, so it runs on and
// clears it. Replica 1's restart halts at its fault, which falls on no
// command, and keeps the record, so another restart halts again. Once the
// others commit past the fault it leaves for a resync, though it committed
// no tick, and clears the record, so its next start does not halt.
#[test]
fn a_fault_record_is_cleared_past_its_fault_or_on_leaving_for_a_resync() {
    use common::function::{Config, Counter};
    use mfdk_describe::describe::Domain;
    use mfdk_replica::timeline::Reduced;
    use mfdk_rt::fault::{Record, Stage};
    use mfdk_runtime::reducer::Reducer;

    let set = Set::new(3, false);
    let at = tai_now();
    let record = |k: usize| set.path(&k.to_string()).join("fault");
    for (k, last) in [(0, Some([9; 16])), (1, None)] {
        std::fs::create_dir_all(set.path(&k.to_string())).unwrap();
        let (r, _) = Record::open(&record(k)).unwrap();
        let mut armed = r.arm().unwrap();
        armed.enter(Stage::Process, at, last, &[]).write().unwrap();
    }
    let replicas = start_set(&set);
    let (feeder, _taker) = mfdk_rt::params::feed::<u64>();
    let at_rate = (
        1 << 20,
        Domain::new("tick"),
        mfdk_time::Rate::new(50, 1).unwrap(),
        1,
    );
    let told = mfdk_rt::ring::ring(1).0;
    let config = Config { level: 0 };
    let math = mfdk_time::Harness;
    let timeline = replicas[1].commands.timeline();
    let commands = timeline.lock().unwrap();
    let reducer = Reducer::<Counter>::new(&commands, &config, at_rate, &math, (feeder, told));
    drop(commands);
    let fault = replicas[1].recorded.as_ref().unwrap();
    reducer
        .unwrap()
        .restart(timeline, fault, |_| false, None)
        .unwrap();
    // As the live reducer's first step takes the state to the fault's tick.
    let mut c = timeline.lock().unwrap();
    c.advance(at, |_| false, |_| Reduced::default());
    drop(c);
    assert!(Record::open(&record(1)).unwrap().1.is_some());
    let mut fences = fences(&replicas);
    // Its reducer pushes no params, so its lane hands over no tick.
    let mut halted = fences.remove(1);
    let exit = leading(&replicas, || {
        let deadline = Instant::now() + STUCK;
        for tick in 0.. {
            halted.1.turn(&mfdk_time::Harness);
            decide_from(&mut fences, tick, tai_now() + 20 * MS, [0; 2], [0; 2]);
            if let Some(exit) = replicas[1].stopped() {
                return exit;
            }
            assert!(Instant::now() < deadline, "replica 1 stays halted");
        }
        unreachable!()
    });
    assert_eq!(exit.code, 75, "{}", exit.message);
    for k in [0, 1] {
        assert_eq!(Record::open(&record(k)).unwrap().1, None, "{k}");
    }
}

/// Whether the rank order in force names voter `id` first, which resumes
/// it from shadow without a unit.
fn named_first(lane: &Lane, id: NodeId) -> bool {
    lane.2.with(|c, now| c.baseline(now)) == Some(id)
}

// A voter put in shadow withholds every tick, and its peers commit them.
// The lane shows each tick it withholds there to the fence, which hashes
// what the tick computed as the voter's own unit. The first such unit
// equal to the one its peers committed resumes it without any naming,
// and it commits again. Without that hash nothing would resume it.
#[test]
fn a_shadow_voter_resumes_on_the_units_it_computed() {
    let set = Set::unled();
    let replicas = start_set(&set);
    let mut lanes = fences(&replicas);
    let mut tick = all_commit(&mut lanes, 0);
    let s = 2;
    lanes[s].2.with(|c, _| c.set_shadow(true));
    let deadline = Instant::now() + STUCK;
    let (first, mut withheld) = (tick, 0);
    loop {
        assert!(Instant::now() < deadline, "the shadow voter never resumed");
        let committed = decide_computed(&mut lanes, tick, &[tick as u8; DATA_BYTES], [0; 3]).0;
        let peers = (0..3).filter(|&k| k != s);
        assert!(peers.into_iter().all(|k| committed[k]), "tick {tick}");
        if committed[s] {
            break;
        }
        withheld += 1;
        tick += 1;
    }
    assert!(withheld > 0, "the voter in shadow withheld no tick");
    assert!(!named_first(&lanes[s], replicas[s].id));
    lanes[s].2.with(|c, now| {
        assert!(!c.shadow() && !c.diverged());
        assert_eq!(c.withdrawn(), None);
        // Its hashes of the ticks it withheld are in no report.
        let reported = c.units_by(replicas[s].id, now);
        assert!(reported.iter().all(|u| !(first..tick).contains(&u.unit)));
    });
}

// A committed verdict without a majority names engine 0, which decides each
// tick before its peers, as with a clock ahead of theirs. In shadow it holds
// the tick under a digest of its own until a peer reports it committed, and
// withholds it then. Only the units of such ticks can bring it back.
#[test]
fn the_loser_of_a_comparison_resumes_on_the_units_it_computed() {
    let set = Set::unled();
    let replicas = start_set(&set);
    let mut lanes = fences(&replicas);
    let mut tick = all_commit(&mut lanes, 0);
    let verdict = Entry {
        e_ns: 0,
        floor_ns: 0,
        body: Body::UnitVerdict {
            output: 0,
            unit: 0,
            majority: false,
            diverged: vec![replicas[0].id],
            agreed: vec![replicas[1].id],
        },
    };
    lanes[0].2.with(|c, now| {
        let entry = openraft::Entry {
            log_id: c.last_committed().unwrap(),
            payload: EntryPayload::Normal(verdict.encode().unwrap()),
        };
        c.follow(mfdk_replica::store::Change::Committed(&entry), now);
        assert_ne!(c.apart(), 0);
    });
    let mut withheld = 0;
    loop {
        assert!(withheld < 50, "the loser never resumed");
        tick += 1;
        let end = tai_now() + 20 * MS;
        let times = Times {
            start: end - 20 * MS,
            end,
            due: end,
            earliest: end,
            bound: end + TIMING.d,
            withhold: end + TIMING.d + TIMING.w,
        };
        let held = Held {
            tick,
            times,
            allowance: 0,
            digest: 0,
            may_commit_through: true,
            suspect: 0,
        };
        let of = Tick {
            output: 0,
            index: tick,
            start: times.start,
            end,
            due: end,
        };
        let (fence, decider, exchange) = &mut lanes[0];
        while tai_now() < times.bound
            && exchange.with(|c, _| c.apart() != 0 && c.held(&of).is_none())
        {
            assert_eq!(fence.decide(&held, tai_now()), None, "tick {tick}");
            decider.turn(&Harness);
            std::thread::sleep(Duration::from_millis(1));
        }
        let grain = [tick as u8; DATA_BYTES];
        let committed = decide_apart_at(&mut lanes, tick, times, [&grain; 3], [0; 3]).0;
        assert_eq!(committed[1..], [true; 2], "tick {tick}");
        if committed[0] {
            break;
        }
        withheld += 1;
    }
    assert!(withheld > 0, "the loser withheld no tick");
    lanes[0].2.with(|c, _| {
        assert_eq!((c.withdrawn(), c.apart(), c.diverged()), (None, 0, false));
    });
}

// Engine 2 took a bad grain into its state in a tick its lane withheld
// itself, so no fence decided that tick. The next tick tells of it: the
// engine withholds that one though its inputs read alike, as its state may
// differ, and its unit then differs from the one its peers committed,
// which diverges it, and it withholds every tick until it takes the set's
// state. From that it computes what the set does and commits
// again.
#[test]
fn an_engine_told_of_a_suspect_tick_withdraws_until_it_takes_the_sets_state() {
    let set = Set::unled();
    let replicas = start_set(&set);
    let mut lanes = fences(&replicas);
    lanes[2].2.with(|c, _| c.set_stateless(false));
    let mut tick = all_commit(&mut lanes, 0);
    let deadline = Instant::now() + STUCK;
    let times = || {
        let start = tai_now() + 20 * MS;
        let end = start + 20 * MS;
        Times {
            start,
            end,
            due: end,
            earliest: end,
            bound: end + TIMING.d,
            withhold: end + TIMING.d + TIMING.w,
        }
    };
    let next = times();
    let start = next.start;
    let state = |lane: &Lane| lane.2.with(|c, _| (c.withdrawn(), c.diverged()));
    let committed = decide_after(&mut lanes, tick, next, [0; 3], [0, 0, start]).0;
    assert_eq!(committed, [true, true, false]);
    assert_eq!(state(&lanes[2]), (Some(start), false));
    while !state(&lanes[2]).1 {
        assert!(Instant::now() < deadline, "engine 2 never diverged");
        tick += 1;
        let (set, own) = ([5; DATA_BYTES], [6; DATA_BYTES]);
        let committed = decide_apart(&mut lanes, tick, [&set, &set, &own], [0; 3]).0;
        assert_eq!(committed, [true, true, false]);
    }
    tick += 1;
    assert_eq!(decide(&mut lanes, tick, [0; 3]).0, [true, true, false]);
    lanes[2].2.with(|c, _| c.took_state(0));
    loop {
        assert!(Instant::now() < deadline, "engine 2 never committed again");
        tick += 1;
        let grain = [tick as u8; DATA_BYTES];
        if decide_computed(&mut lanes, tick, &grain, [0; 3]).0 == [true; 3] {
            break;
        }
    }
    assert_eq!(state(&lanes[2]), (None, false));
    // The lane names the same tick on every later one: it is told once.
    let committed = decide_after(&mut lanes, tick + 1, times(), [0; 3], [0, 0, start]).0;
    assert_eq!(committed, [true; 3]);
}

// The lanes withheld ticks themselves, so no fence decided them. The engine
// that carries state withdraws over them from the first on and reports each
// withheld on every output, as another may have committed it from its own
// state; those that carry none commit on.
#[test]
fn an_engine_with_state_withdraws_over_the_ticks_its_lane_withheld() {
    let set = Set::unled();
    let replicas = start_set(&set);
    let splice = mfdk_replica::baseline::Splice::new(0, common::rate(), 1, false);
    let mut lanes: Vec<Lane> = replicas
        .iter()
        .map(|r| {
            let (fence, decider, _) = mfdk_runtime::replica::fence(
                r,
                vec![splice; 2],
                vec![true; 2],
                1,
                mfdk_rt::ring::ring(1).1,
                Shadow::new(vec![Some(common::DATA); 2], 0, common::rate()),
            );
            (fence, decider, r.exchange.clone())
        })
        .collect();
    lanes[2].2.with(|c, _| c.set_stateless(false));
    let withdrawn = |l: &Lane| l.2.with(|c, _| c.withdrawn());
    let deadline = Instant::now() + STUCK;
    let mut next = 0;
    let (tick, last) = loop {
        let tick = all_commit(&mut lanes, next);
        let last = lanes[2].2.with(|c, _| c.own().processed);
        assert!(last.is_some());
        // No grain is recorded for this tick: the engine commits it through
        // on evidence, and once its unit is compared with its peers' it
        // resumes or diverges, and either replaces the instant.
        let end = tai_now() + 40 * MS;
        let times = Times {
            start: end - 20 * MS,
            end,
            due: end,
            earliest: end,
            bound: end + TIMING.d,
            withhold: end + TIMING.d + TIMING.w,
        };
        decide_at(&mut lanes, tick + 2, times, [0; 3]);
        if [0, 1].map(|i| withdrawn(&lanes[i])) == [None; 2] {
            break (tick, last);
        }
        // A pause of the host leaves a clock unproven, which withdraws any
        // engine: the ticks are withheld again.
        assert!(
            Instant::now() < deadline,
            "an engine without state withdrew"
        );
        next = tick + 3;
    };
    assert_eq!(withdrawn(&lanes[2]), last, "from the end of the last");
    let mut runs = Vec::new();
    lanes[2].2.with(|c, now| {
        c.period(now, |_, r| runs = r.status.to_vec());
    });
    for (output, over) in [(0, tick), (0, tick + 1), (1, tick), (1, tick + 1)] {
        let of = |r: &&Run| r.output == output && (r.from..r.to).contains(&over);
        let kind = runs.iter().find(of).map(|r| r.kind);
        assert_eq!(kind, Some(Kind::Withheld), "{output} {over} {runs:?}");
    }
}

// A voter in shadow hashes a tick only when shadow alone withholds it: a
// tick it computed degraded is not hashed, so no unit of one resumes it,
// though its grain equals the committed one. It resumes once it computes
// a tick clean.
#[test]
fn a_shadow_voter_hashes_no_tick_it_computed_degraded() {
    let set = Set::unled();
    let replicas = start_set(&set);
    let mut lanes = fences(&replicas);
    let mut tick = all_commit(&mut lanes, 0);
    let s = 2;
    lanes[s].2.with(|c, _| c.set_shadow(true));
    for _ in 0..10 {
        let grain = [tick as u8; DATA_BYTES];
        let committed = decide_computed(&mut lanes, tick, &grain, [0, 0, 5]).0;
        assert_eq!(committed, [true, true, false], "tick {tick}");
        tick += 1;
    }
    assert!(
        lanes[s].2.with(|c, _| c.shadow()),
        "resumed on a degraded tick"
    );
    let deadline = Instant::now() + STUCK;
    while lanes[s].2.with(|c, _| c.shadow()) {
        assert!(Instant::now() < deadline, "the shadow voter never resumed");
        decide_computed(&mut lanes, tick, &[tick as u8; DATA_BYTES], [0; 3]);
        tick += 1;
    }
    assert!(!named_first(&lanes[s], replicas[s].id));
}

// A set no leader's turn decides for stamps its first timing entry past the
// end of any test. One stamped a lead cap of [`TIMING`] ahead splits the set
// for good on a loaded host: the engines that commit it late degrade every
// tick from its apply point on, and the others do not.
#[test]
fn an_unled_sets_first_timing_entry_applies_past_the_test() {
    let set = Set::unled();
    let replicas = start_set(&set);
    let deadline = Instant::now() + STUCK;
    let at = loop {
        let first = |r: &Replica| r.exchange.with(|c, _| Some(c.known().first()?.apply_ns));
        if let Some(at) = first(&replicas[0]) {
            break at;
        }
        assert!(Instant::now() < deadline, "no timing entry");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(at > tai_now() + 300_000 * MS);
}

// The decider drops a tick unanswered at the lane's last instant, and the
// lane withholds it then. So does [`decide_at`]: engine 0 holds a tick under
// a digest no peer reports, up to its contact core's later hold end.
#[test]
fn a_tick_unanswered_at_the_lanes_last_instant_is_withheld() {
    let set = Set::unled();
    let replicas = start_set(&set);
    let mut lanes = fences(&replicas);
    let tick = all_commit(&mut lanes, 0);
    let end = tai_now() + 40 * MS;
    let times = Times {
        start: end - 20 * MS,
        end,
        due: end,
        earliest: end,
        bound: end + TIMING.d,
        withhold: end + TIMING.d + 10 * MS,
    };
    assert_eq!(decide_at(&mut lanes[..1], tick, times, [1; 3]).0, [false]);
}

// A voter whose outputs are all L2 has no hash to resume on. In shadow it
// withholds the first tick, a whole grain computed there, leaves shadow
// unverified at once, and commits the next tick. The set first commits
// on hashed lanes, where a withdrawn voter resumes on its units.
#[test]
fn an_unverified_shadow_voter_leaves_after_its_first_whole_unit() {
    let set = Set::unled();
    let replicas = start_set(&set);
    let tick = all_commit(&mut fences(&replicas), 0);
    let mut lanes = fences_hashing(&replicas, || Shadow::new(vec![None], 0, common::rate()));
    let s = 2;
    lanes[s].2.with(|c, _| c.set_shadow(true));
    let grain = [0; DATA_BYTES];
    let mut first = vec![true; 3];
    first[s] = false;
    assert_eq!(decide_computed(&mut lanes, tick, &grain, [0; 3]).0, first);
    assert!(!named_first(&lanes[s], replicas[s].id));
    lanes[s].2.with(|c, _| {
        assert!(!c.shadow(), "still in shadow after a whole unit");
        assert_eq!(c.withdrawn(), None);
    });
    assert_eq!(
        decide_computed(&mut lanes, tick + 1, &grain, [0; 3]).0,
        [true; 3]
    );
}

// As above, but the voter installs a snapshot first: the ticks its reducer
// may have read before that lack what the snapshot brought, so none takes
// it out of shadow. The first one read after does.
#[test]
fn an_unverified_shadow_voter_leaves_on_no_tick_read_before_an_install() {
    let set = Set::unled();
    let replicas = start_set(&set);
    let mut tick = all_commit(&mut fences(&replicas), 0);
    let mut lanes = fences_hashing(&replicas, || Shadow::new(vec![None], 0, common::rate()));
    let s = 2;
    lanes[s].2.with(|c, now| {
        c.set_shadow(true);
        let last = c.last_committed().unwrap();
        c.installed(last, now);
    });
    let grain = [0; DATA_BYTES];
    let deadline = Instant::now() + STUCK;
    let mut outdated = 0;
    while lanes[s].2.with(|c, _| c.shadow()) {
        assert!(Instant::now() < deadline, "the shadow voter never left");
        // The tick starts within a second.
        let before = (lanes[s].2).with(|c, now| c.outdated(now + 1_000_000_000));
        assert!(!decide_computed(&mut lanes, tick, &grain, [0; 3]).0[s]);
        if before {
            outdated += 1;
            assert!(lanes[s].2.with(|c, _| c.shadow()), "left on tick {tick}");
        }
        tick += 1;
    }
    assert!(outdated > 0, "no tick read before the install");
}

// A voter whose outputs are all L2 that withdrew outside shadow, as a
// restarted engine does, has no hash to resume on either, and a naming
// puts a ready peer first. It resumes once a tick it withheld completes a
// whole unit computed after its state was established.
#[test]
fn a_withdrawn_voter_with_no_output_hashed_resumes() {
    let set = Set::unled();
    let replicas = start_set(&set);
    let tick = all_commit(&mut fences(&replicas), 0);
    let mut lanes = fences_hashing(&replicas, || Shadow::new(vec![None], 0, common::rate()));
    let s = 1;
    lanes[s].2.with(|c, _| c.withdraw(0));
    let grain = [0; DATA_BYTES];
    let resumed = (tick..tick + 50).find(|&t| {
        decide_computed(&mut lanes, t, &grain, [0; 3]);
        lanes[s].2.with(|c, _| c.withdrawn().is_none())
    });
    assert!(!named_first(&lanes[s], replicas[s].id));
    assert!(resumed.is_some(), "still withdrawn after 50 ticks");
}

// An engine that learns the commit of the set's first timing entry past
// its apply deadline holds it unresolved, and withholds each tick from its
// apply point on, since its peers commit them with the entry applied. No
// tick settles that: the leader's decision on the entry does, and the
// engine commits again. The deadline is the apply point less the guard, so
// a guard past the lead of the entry makes engine 1 late on any host.
#[test]
fn an_engine_late_on_the_first_timing_entry_commits_once_the_leader_decided_it() {
    let mut set = Set::new(3, false);
    set.local = |k| match k {
        1 => mfdk_replica::contact::Timing {
            w: TIMING.cap,
            ..TIMING
        },
        _ => TIMING,
    };
    let replicas = start_set(&set);
    let mut lanes = fences(&replicas);
    // Whether engine 1 holds the entry unresolved, past its apply point.
    let late = |lane: &Lane| {
        lane.2
            .with(|c, now| c.unresolved_here().next().is_some() && c.in_doubt(now, now))
    };
    let deadline = Instant::now() + STUCK;
    while !late(&lanes[1]) {
        assert!(Instant::now() < deadline, "engine 1 holds no entry late");
        std::thread::sleep(Duration::from_millis(10));
    }
    // On a loaded host engine 0 can be late too: both then hold each tick
    // with one digest and commit it through.
    for tick in 0..10 {
        let committed = decide(&mut lanes, tick, [0; 3]).0;
        let beside = committed[0] && !late(&lanes[0]);
        assert!(!(committed[1] && beside), "tick {tick}");
    }
    let (mut tick, deadline) = (10, Instant::now() + STUCK);
    leading(&replicas, || {
        while late(&lanes[1]) {
            assert!(Instant::now() < deadline, "the entry was never decided");
            decide(&mut lanes, tick, [0; 3]);
            tick += 1;
        }
        all_commit(&mut lanes, tick);
    });
}

// A withdrawn voter with an output hashed resumes on its hash: it does not
// go into shadow, as one with no output hashed does.
#[test]
fn a_withdrawn_voter_with_an_output_hashed_stays_out_of_shadow() {
    let set = Set::unled();
    let replicas = start_set(&set);
    let tick = all_commit(&mut fences(&replicas), 0);
    let mut lanes = fences(&replicas);
    let s = 1;
    lanes[s].2.with(|c, _| c.withdraw(0));
    let grain = [0; DATA_BYTES];
    for t in tick..tick + 10 {
        decide_computed(&mut lanes, t, &grain, [0; 3]);
        assert!(!lanes[s].2.with(|c, _| c.shadow()), "in shadow at tick {t}");
    }
}

#[test]
fn unverified_recovery_excludes_divergence_and_a_different_key() {
    let set = Set::unled();
    let replicas = start_set(&set);
    let mut lanes = fences_hashing(&replicas, || Shadow::new(vec![None], 0, common::rate()));
    let mut tick = all_commit(&mut lanes, 0);
    let deadline = Instant::now() + STUCK;
    leading(&replicas, || {
        while lanes[2].2.with(|c, now| c.baseline(now).is_none()) {
            assert!(Instant::now() < deadline, "no baseline in force");
            tick = all_commit(&mut lanes, tick);
        }
    });
    // A naming resumes the engine it puts first, unless that one diverged.
    let (diverged, other) = match named_first(&lanes[2], replicas[2].id) {
        true => (2, 1),
        false => (1, 2),
    };
    lanes[diverged].2.with(|c, _| c.diverge());
    lanes[other].2.with(|c, now| {
        c.set_identity([99; 32], Default::default(), [7; 32]);
        assert!(c.version_mismatch(now));
        c.withdraw(0);
    });
    decide_computed(&mut lanes, tick, &[0; DATA_BYTES], [0; 3]);
    for lane in &lanes[1..] {
        lane.2.with(|c, _| {
            assert!(c.withdrawn().is_some());
            assert!(!c.shadow());
        });
    }
}

#[test]
fn a_withdrawn_nonmember_waits_for_addition_before_unverified_recovery() {
    let set = Set::unled();
    let replicas = start_set(&set);
    let tick = all_commit(&mut fences(&replicas), 0);
    let mut lanes = fences_hashing(&replicas, || Shadow::new(vec![None], 0, common::rate()));
    let membership = |n| {
        let mut config = mfdk_replica::report::Config::default();
        config
            .sets
            .push(replicas.iter().take(n).map(|r| r.id).collect())
            .unwrap();
        config
    };
    lanes[2].2.with(|c, now| {
        c.set_config(membership(2), &[]);
        assert!(c.built() && !c.version_mismatch(now) && !c.diverged());
        c.withdraw(0);
    });
    decide_computed(&mut lanes, tick, &[0; DATA_BYTES], [0; 3]);
    lanes[2].2.with(|c, _| {
        assert!(!c.member(c.me()));
        assert!(!c.shadow() && c.withdrawn().is_some());
        c.set_config(membership(3), &[]);
    });
    decide_computed(&mut lanes, tick + 1, &[0; DATA_BYTES], [0; 3]);
    assert!(lanes[2].2.with(|c, _| c.withdrawn().is_none()));
}

// A class-3 voter whose outputs are all L2 audio takes the set's state by
// hand-off while in shadow, each page of its output two ticks long. The
// page begun before the hand-off holds samples computed without that
// state, so completing it does not take the voter out of shadow: it
// leaves at the end of a page begun after the hand-off, and commits the
// next tick.
#[test]
fn an_unverified_shadow_voter_leaves_on_no_page_begun_before_its_hand_off() {
    audio_recovery(false);
}

#[test]
fn a_skipped_first_half_requires_another_whole_audio_page() {
    audio_recovery(true);
}

fn audio_recovery(skip: bool) {
    use mfdk_replica::baseline::{PAGE, Splice};
    use mfdk_time::{Harness, IndexMath};

    let set = Set::unled();
    let replicas = start_set(&set);
    all_commit(&mut fences(&replicas), 0);
    let rate = common::rate();
    let mut catches = Vec::new();
    let mut lanes: Vec<Lane> = replicas
        .iter()
        .map(|r| {
            let (fence, decider, catch) = mfdk_runtime::replica::fence(
                r,
                vec![Splice::new(0, rate, 1, false)],
                vec![false],
                PAGE / 2,
                mfdk_rt::ring::ring(1).1,
                Shadow::new(vec![None], 0, rate),
            );
            catches.push(catch);
            (fence, decider, r.exchange.clone())
        })
        .collect();
    let times = |tick| {
        let (start, end) = (Harness.time_of(rate, tick), Harness.time_of(rate, tick + 1));
        Times {
            start,
            end,
            due: end,
            earliest: end,
            bound: end + TIMING.d,
            withhold: end + TIMING.d + TIMING.w,
        }
    };
    let s = 2;

    let withheld = [true, true, false];
    let page = Harness
        .first_index_from(rate, tai_now() + 20 * MS)
        .next_multiple_of(2);
    if skip {
        use mfdk_replica::decide::Stage;
        let start = times(page).start;
        lanes[s].2.with(|c, _| {
            assert!(c.established(start));
            c.withdraw(0);
        });
        let commands = replicas[s].commands.timeline();
        commands.lock().unwrap().halt(Stage::Process, start, None);
        lanes[s].1.turn(&Harness);
        let mut armed = catches[s].arm().unwrap();
        assert_eq!(
            catches[s].call(&mut armed, start, || Outcome::Write),
            HALTED
        );
        // The halt view has moved on by the time the fence asks.
        commands
            .lock()
            .unwrap()
            .halt(Stage::Process, u64::MAX, None);
    } else {
        lanes[s].2.with(|c, _| {
            c.set_built(false, false);
            c.set_shadow(true);
        });
    }
    assert_eq!(decide_at(&mut lanes, page, times(page), [0; 3]).0, withheld);
    let handed = if skip {
        times(page).end
    } else {
        lanes[s].2.with(|c, _| c.took_state(0));
        tai_now()
    };
    let deadline = Instant::now() + STUCK;
    while !lanes[s].2.with(|c, now| c.established(now)) {
        assert!(Instant::now() < deadline, "not joined since the hand-off");
        std::thread::sleep(Duration::from_millis(10));
    }
    let end = page + 1;
    assert_eq!(decide_at(&mut lanes, end, times(end), [0; 3]).0, withheld);
    assert!(lanes[s].2.with(|c, _| c.shadow()), "left on a partial page");
    let mut tick = end + 1;
    while lanes[s].2.with(|c, _| c.shadow()) {
        assert!(Instant::now() < deadline, "never left shadow");
        assert_eq!(decide_at(&mut lanes, tick, times(tick), [0; 3]).0, withheld);
        tick += 1;
    }
    assert!(Harness.time_of(rate, tick - 2) >= handed);
    assert_eq!(
        decide_at(&mut lanes, tick, times(tick), [0; 3]).0,
        [true; 3]
    );
}

// The decider of one engine alone turns, on four ticks each degraded: the
// first waits for the others' statuses, and the three behind it are
// reported held as well, each with its digest.
#[test]
fn the_ticks_behind_a_waiting_one_are_reported_held() {
    use mfdk_replica::contact::Tick;

    let set = Set::unled();
    let replicas = start_set(&set);
    let mut lanes = fences(&replicas);
    let first = all_commit(&mut lanes, 0);
    let (fence, decider, exchange) = &mut lanes[0];
    let from = tai_now();
    let commands = replicas[0].commands.timeline();
    commands.lock().unwrap().read(from, 1);
    let ticks: Vec<Held> = (0..4)
        .map(|i| {
            let start = from + i * MS;
            let end = start + MS;
            Held {
                tick: first + i,
                times: Times {
                    start,
                    end,
                    due: end,
                    earliest: end,
                    bound: end + TIMING.d,
                    withhold: end + TIMING.d + TIMING.w,
                },
                allowance: 0,
                digest: 7 + i / 2 * i,
                may_commit_through: true,
                suspect: 0,
            }
        })
        .collect();
    std::thread::sleep(Duration::from_millis(10));
    for h in &ticks {
        assert_eq!(fence.decide(h, tai_now()), None);
    }
    decider.turn(&mfdk_time::Harness);
    let held = |h: &Held| {
        let tick = Tick {
            output: 0,
            index: h.tick,
            start: h.times.start,
            end: h.times.end,
            due: h.times.due,
        };
        exchange.with(|c, _| c.held(&tick))
    };
    let digests: Vec<_> = ticks.iter().filter_map(held).collect();
    assert_eq!((digests.len(), digests[0]), (4, digests[1]), "read alike");
    assert_eq!(BTreeSet::from_iter(&digests).len(), 3, "{digests:?}");
}

// Engine 2 is replaced once the log holds more entries than a report lists.
// Its successor reports to the others, which cannot reach it: it hears
// neither, does not know what they hold and lists them the whole log.
// They hold all of it: the output goes on.
#[test]
fn an_engine_replaced_on_a_long_log_that_hears_no_one_stops_no_output() {
    let set = Set::new(3, false);
    let mut replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let l = leader(&replicas);
    let mut last = 0;
    for _ in 0..=mfdk_replica::report::LISTED {
        last = tai_now() + 1_000 * MS;
        let entry = Entry {
            e_ns: 0,
            floor_ns: 0,
            body: Body::InputLiveness {
                input: 0,
                live: true,
                apply_ns: last,
            },
        };
        let entry = entry.encode().unwrap();
        runtime
            .block_on(replicas[l].raft.client_write(entry))
            .unwrap();
    }
    let mut lanes = fences(&replicas);
    let mut tick = 0;
    leading(&replicas, || committing(&mut lanes, &mut tick));
    // An entry that committed late degrades the ticks up to a guard later.
    let settled = last.max(tai_now() + TIMING.guard() + 1_000 * MS);
    drop(lanes.pop());
    replicas.pop().unwrap().stop();
    std::fs::remove_dir_all(set.path("2")).unwrap();
    let elsewhere = |name: &str| (name == "MFDK_CONTACT_LISTEN").then(|| "127.0.0.1:0".to_owned());
    let fresh = set
        .engine_with(2, [7; 32], tai_now, set.marker.clone(), elsewhere)
        .unwrap();
    replicas.push(fresh);
    let ids: BTreeSet<NodeId> = replicas.iter().map(|r| r.id).collect();
    formed(&replicas, &ids);
    let new = replicas[2].id;
    let told = |r: &Replica| r.exchange.with(|c, now| !c.silent(new, now));
    let deadline = Instant::now() + STUCK;
    while tai_now() < settled || !replicas[..2].iter().all(told) {
        assert!(Instant::now() < deadline, "the successor is not heard");
        std::thread::sleep(Duration::from_millis(10));
    }
    // No leader's turn runs, so no naming resumes an engine that withdrew.
    let on_air = (0..5).any(|_| {
        tick += 1;
        !decide(&mut lanes, tick, [0; 3]).0.contains(&false)
    });
    let heard = replicas[2].exchange.with(|c, _| c.heard(replicas[0].id));
    assert_eq!(heard, None, "the successor hears no one");
    assert!(on_air, "no tick of 5 committed");
    for r in replicas {
        r.stop();
    }
}

// An IS-12 write sent through a follower is unavailable until every
// engine announced it, then answers once applied and every engine holds
// the value. A build with IS-12 off announces no IS-12 write, so its set
// never enables one while it enables the function's commands.
#[test]
fn an_is12_write_applies_on_every_engine_once_every_engine_announced_it() {
    use mfdk_replica::entry::{IS12, Is12, is12_digest};
    for is12 in [true, false] {
        let mut set = Set::new(3, false);
        set.is12 = is12;
        let replicas = start_set(&set);
        let mut fences = fences(&replicas);
        let mut tick = 0;
        leading(&replicas, || {
            committing(&mut fences, &mut tick);
            let submit = replicas[(leader(&replicas) + 1) % 3].is12.clone().unwrap();
            let enabled = |name: &str, digest| {
                let c = replicas[0].commands.timeline().lock().unwrap();
                c.admission().is_enabled(name, &digest)
            };
            let deadline = Instant::now() + STUCK;
            let answer = loop {
                let write = Is12::Set {
                    path: vec!["root".into()],
                    property: (1, 6),
                    value: r#""studio""#.into(),
                };
                let submit = submit.clone();
                let sent = std::thread::spawn(move || submit(write));
                while !sent.is_finished() {
                    committing(&mut fences, &mut tick);
                }
                let answer = sent.join().unwrap();
                let again = match answer.as_ref().map_err(String::as_str) {
                    // The leader or its quorum can lapse for a moment on a
                    // loaded host. A write that applied after all is
                    // unchanged when sent again.
                    Err("not_applied") => true,
                    Err("command_unavailable") => is12 || !enabled("set", [9; 32]),
                    _ => false,
                };
                if !again {
                    break answer;
                }
                assert!(Instant::now() < deadline, "{answer:?}");
                eprintln!("sent again after {answer:?}");
            };
            if !is12 {
                assert_eq!(answer, Err("command_unavailable".into()));
                assert!(!enabled(IS12, is12_digest()));
                return;
            }
            assert_eq!(answer, Ok(()));
            let held = |r: &Replica| {
                let c = r.commands.timeline().lock().unwrap();
                c.observed()
                    .properties
                    .get(&(vec!["root".into()], 1, 6))
                    .cloned()
            };
            while replicas.iter().any(|r| held(r).is_none()) {
                assert!(
                    Instant::now() < deadline,
                    "an engine never applied the write"
                );
                committing(&mut fences, &mut tick);
            }
            for r in &replicas {
                assert_eq!(held(r).as_deref(), Some(r#""studio""#));
            }
        });
    }
}

/// What `send` answers once that is no retryable problem, as a client sends
/// the same payload again under its key: a leader or its quorum can lapse
/// for a moment on a loaded host. `between` runs before each resend. A set
/// that never answers fails.
fn settled(mut send: impl FnMut() -> (u16, Value), mut between: impl FnMut()) -> (u16, Value) {
    let deadline = Instant::now() + STUCK;
    loop {
        let (status, body) = send();
        if body["retryable"] != true {
            return (status, body);
        }
        assert!(Instant::now() < deadline, "{status} {body}");
        between();
    }
}

// A command sent to a follower's API reaches the leader over the wire,
// which stamps it once every engine announced its digest; the follower
// answers with the record once the entry is committed and admitted. The
// leader's refusal comes back as a problem, and a cancel before the
// apply point removes the command once the timeline reaches the cancel.
// Every replica keeps the record: another one answers a read, a resend
// under the same key and a resent cancel from it.
#[test]
fn a_command_sent_to_a_follower_is_stamped_by_the_leader_and_admitted() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let mut fences = fences(&replicas);
    let mut tick = 0;
    leading(&replicas, || {
        // Committed ticks give the leader its estimate E to stamp from.
        committing(&mut fences, &mut tick);
        let follower = &replicas[(leader(&replicas) + 1) % 3];
        let api = follower.api.unwrap();
        let other = replicas[(leader(&replicas) + 2) % 3].api.unwrap();
        let in_a_minute = r#"{"args": {"to": 3}, "activation": {"mode": "activate_scheduled_relative", "requested_time": "60:0"}}"#;
        // Until every engine's digests are enabled, the command is
        // unavailable; a deadline only ends a stuck test.
        let deadline = Instant::now() + STUCK;
        let set = |at, body: &'static str, key| {
            move || keyed(at, "POST", "/api/v1/commands/set", body, Some(key))
        };
        let (status, record) = settled(set(api, in_a_minute, "k1"), || {
            committing(&mut fences, &mut tick)
        });
        assert_eq!(status, 202, "{record}");
        assert_eq!(record["status"], "scheduled");
        assert!(record["activation"]["activation_time"].is_string());
        let id = record["id"].as_str().unwrap().to_owned();
        assert!(record["cancellable_until"].is_string(), "{record}");
        let (status, got) = http(api, "GET", &format!("/api/v1/commands/{id}"), "");
        assert_eq!((status, &got["id"]), (200, &record["id"]));
        assert!(got["revision"].is_u64(), "{got}");
        // Another replica keeps the record once it applied the entry,
        // which can be after the follower answered.
        let (status, there) = loop {
            let r = http(other, "GET", &format!("/api/v1/commands/{id}"), "");
            if r.0 != 404 {
                break r;
            }
            assert!(Instant::now() < deadline, "{r:?}");
            committing(&mut fences, &mut tick);
        };
        assert_eq!(
            (status, &there["status"]),
            (200, &json!("scheduled")),
            "{there}"
        );
        assert_eq!(there["revision"], got["revision"]);
        let (status, resent) = settled(set(other, in_a_minute, "k1"), || {
            committing(&mut fences, &mut tick)
        });
        assert_eq!((status, &resent["id"]), (202, &record["id"]), "{resent}");
        assert_eq!(resent["activation"], record["activation"]);

        let far = r#"{"args": {"to": 1}, "activation": {"mode": "activate_scheduled_relative", "requested_time": "400:0"}}"#;
        let (status, problem) = settled(set(api, far, "k2"), || committing(&mut fences, &mut tick));
        assert_eq!((status, &problem["code"]), (422, &json!("too_far_ahead")));
        let past = r#"{"args": {"to": 1}, "activation": {"mode": "activate_scheduled_absolute", "requested_time": "1:0"}, "late": "reject"}"#;
        let (status, problem) =
            settled(set(api, past, "k3"), || committing(&mut fences, &mut tick));
        assert_eq!((status, &problem["code"]), (422, &json!("too_soon")));
        assert!(problem["earliest"].is_string());

        // The cancel is answered once it takes effect at its apply point,
        // so ticks commit meanwhile, and each timeline is taken up to now
        // as a reducer would: this set runs none.
        let path = format!("/api/v1/commands/{id}:cancel");
        let mut cancel = |at| {
            let path = path.clone();
            let sent = std::thread::spawn(move || keyed(at, "POST", &path, "", Some("c1")));
            while !sent.is_finished() {
                committing(&mut fences, &mut tick);
                for r in &replicas {
                    reduce_to_now(r, |_| Vec::new());
                }
            }
            sent.join().unwrap()
        };
        for at in [api, other] {
            let (status, cancelled) = settled(|| cancel(at), || ());
            let answer = (status, &cancelled["status"]);
            assert_eq!(answer, (200, &json!("cancelled")), "{cancelled}");
        }
        for r in &replicas {
            let path = format!("/api/v1/commands/{id}");
            let (status, record) = http(r.api.unwrap(), "GET", &path, "");
            assert_eq!((status, &record["status"]), (200, &json!("cancelled")));
        }
    });
    for r in replicas {
        r.stop();
    }
}

// A replica that starts to lead takes up the order of the commands the log
// holds: one accepted now applies no earlier than one an earlier leader
// stamped, here a minute ahead.
#[test]
fn a_new_leader_stamps_no_command_before_one_still_pending() {
    use common::function::{Cmd, commands, enable};

    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let l = &replicas[leader(&replicas)];
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let now = tai_now();
    let at = now + 60_000 * MS;
    let term = l.raft.metrics().borrow().current_term;
    for e in [enable(), commands(now, term, &[(Cmd::Set { to: 9 }, at)])] {
        let write = l.raft.client_write(e.encode().unwrap());
        runtime.block_on(write).unwrap();
    }
    let pending = |r: &Replica| r.commands.timeline().lock().unwrap().next_due(0);
    let deadline = Instant::now() + STUCK;
    while replicas.iter().any(|r| pending(r) != Some(at)) {
        assert!(Instant::now() < deadline, "the command is not pending");
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut fences = fences(&replicas);
    let mut tick = 0;
    leading(&replicas, || {
        committing(&mut fences, &mut tick);
        let api = replicas[leader(&replicas)].api.unwrap();
        let body = r#"{"args": {"to": 3}}"#;
        // Answered once admitted, not once it applied.
        let key = Some("n1\r\nprefer: respond-async");
        let (status, record) = settled(
            || keyed(api, "POST", "/api/v1/commands/set", body, key),
            || committing(&mut fences, &mut tick),
        );
        assert_eq!(status, 202, "{record}");
        let stamped = record["activation"]["activation_time"].as_str().unwrap();
        assert_eq!(mfdk_api::activation::parse_time(stamped), Some(at));
    });
    for r in replicas {
        r.stop();
    }
}

// A command sent to a follower that waits for the output is answered once
// the flow consumers read holds its tick at the follower, whichever
// replica committed it; without that, as while every tick is withheld, it
// is answered 202, applied. With no majority it is refused 503 and does
// not wait.
#[test]
fn a_replica_answers_a_waiting_command_once_its_merged_flow_holds_it() {
    let set = Set::new(3, false);
    let mut replicas = start_set(&set);
    let mut fences = fences(&replicas);
    let mut tick = 0;
    let body = r#"{"args": {"to": 3}}"#;
    let path = "/api/v1/commands/set?wait=observed";
    let at = leading(&replicas, || {
        committing(&mut fences, &mut tick);
        let at = (leader(&replicas) + 1) % 3;
        let follower = &replicas[at];
        let (api, air) = (follower.api.unwrap(), follower.commands.on_air());
        // Sends the command, commits and reduces ticks until it is
        // answered, and puts the ticks up to now on air if `merged`.
        let mut send = |key: &'static str, merged: bool| {
            let sent = std::thread::spawn(move || keyed(api, "POST", path, body, Some(key)));
            while !sent.is_finished() {
                committing(&mut fences, &mut tick);
                for r in &replicas {
                    reduce_to_now(r, |_| Vec::new());
                }
                if merged {
                    air.reached(tai_now());
                }
            }
            sent.join().unwrap()
        };
        let (status, record) = settled(|| send("w1", true), || ());
        assert_eq!(
            (status, &record["observed"]),
            (200, &json!(true)),
            "{record}"
        );
        let (status, record) = settled(|| send("w2", false), || ());
        assert_eq!(
            (status, &record["observed"]),
            (202, &json!(false)),
            "{record}"
        );
        assert_ne!(record["status"], "scheduled", "{record}");
        at
    });
    let follower = replicas.swap_remove(at);
    for r in replicas {
        r.stop();
    }
    let (status, problem) = keyed(follower.api.unwrap(), "POST", path, body, Some("w3"));
    assert_eq!((status, &problem["code"]), (503, &json!("not_applied")));
    follower.stop();
}

// A connection staged through one replica is every replica's. A scheduled
// activation answers 202 and locks the port everywhere until another
// replica cancels it. An immediate one answers 200 once it applied, and
// each replica then shows it active from the same instant. With a majority
// gone the leader left answers a PATCH with 503.
#[test]
fn a_connection_patched_on_one_replica_is_every_replicas() {
    let mut set = Set::new(3, false);
    set.is05 = vec![SENDER.into()];
    let mut replicas = start_set(&set);
    let domain = tempfile::TempDir::new().unwrap();
    let mut fences = fences(&replicas);
    let mut tick = 0;
    leading(&replicas, || {
        committing(&mut fences, &mut tick);
        let lead = leader(&replicas);
        let at = |k: usize| connect(replicas[(lead + k) % 3].path.clone(), domain.path());
        // Ticks commit and each timeline is taken up to now while the PATCH
        // waits, as a lane and a reducer do. One refused before every
        // engine enabled the command is sent again.
        let mut patched = |k: usize, body: Value| {
            let deadline = Instant::now() + STUCK;
            loop {
                let ((c, port), body) = (at(k), body.clone());
                let sent =
                    std::thread::spawn(move || patch(&port, &c, &body, tai_now(), &mut false));
                while !sent.is_finished() {
                    committing(&mut fences, &mut tick);
                    for r in &replicas {
                        let mut c = r.commands.timeline().lock().unwrap();
                        c.advance(tai_now(), |_| false, |_| Vec::<u8>::new());
                    }
                }
                match sent.join().unwrap() {
                    Err((409 | 503, why)) => assert!(Instant::now() < deadline, "{why}"),
                    answer => return answer,
                }
            }
        };
        // Every replica shows what `ok` takes, soon after one answered.
        let all = |what: &str, ok: &dyn Fn(State) -> bool| {
            let deadline = Instant::now() + STUCK;
            for k in 0..3 {
                let (c, port) = at(k);
                while !ok(c.state(&port)) {
                    assert!(Instant::now() < deadline, "replica {k}: {what}");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        };

        let later = json!({"mode": "activate_scheduled_relative", "requested_time": "60:0"});
        let off = json!({"master_enable": false, "activation": later});
        let (status, doc) = patched(1, off).unwrap();
        assert_eq!(status, 202, "{doc}");
        assert!(doc["activation"]["activation_time"].is_string(), "{doc}");
        all("pending", &|s| s.pending.is_some() && s.active.is_none());
        // One its reducer took out and has not recorded yet stays pending,
        // and can no longer be cancelled there. The next take puts it back,
        // here before the cancel below is sent.
        {
            let (c, port) = at(2);
            let due = c.state(&port).pending.unwrap().1;
            let timeline = || replicas[(lead + 2) % 3].commands.timeline().lock().unwrap();
            assert_eq!(timeline().take(due, |_| false).len(), 1);
            check_taken(&c, &port, due);
            timeline().advance(tai_now(), |_| false, |_| Vec::<u8>::new());
            assert_eq!(timeline().next_due(0), Some(due));
        }
        let (status, why) = patched(2, json!({"master_enable": false})).unwrap_err();
        assert_eq!(status, 423, "{why}");
        // A cancel not known to be committed in time answers 500. Sent again,
        // it reads what is staged first, and writes only while the activation
        // is still pending. One that crosses the first is answered 500 as too
        // late, and so sent again too.
        let mut unknown = false;
        let deadline = Instant::now() + STUCK;
        let (status, doc) = loop {
            match patched(2, json!({"activation": {"mode": null}})) {
                Err((500, why)) if unknown || why.starts_with("not known to be applied") => {
                    unknown = true;
                    assert!(Instant::now() < deadline, "{why}");
                }
                answer => break answer.unwrap(),
            }
        };
        assert_eq!(status, 200, "{doc}");
        all("cancelled", &|s| s.pending.is_none() && s.active.is_none());

        let off = json!({"master_enable": false, "activation": {"mode": "activate_immediate"}});
        let (status, doc) = patched(1, off).unwrap();
        assert_eq!(status, 200, "{doc}");
        all("active", &|s| {
            s.active.is_some_and(|(params, _, at)| {
                let from = format!("{}:{}", at / 1_000_000_000, at % 1_000_000_000);
                params["master_enable"] == false && doc["activation"]["activation_time"] == from
            })
        });
    });

    // No replica writes the output, so a voter that withdrew, as one started
    // again does, has no unit to resume on and records none: it resumes once
    // it computed one whole.
    for (_, decider, _) in &mut fences {
        decider.senders(vec![SENDER.into()]);
    }
    let s = (0..3)
        .find(|&k| !named_first(&fences[k], replicas[k].id))
        .unwrap();
    fences[s].2.with(|c, _| c.withdraw(0));
    let resumed = (0..50).any(|_| {
        tick += 1;
        let start = tai_now() + 20 * MS;
        let end = start + 20 * MS;
        let times = Times {
            start,
            end,
            due: end,
            earliest: end,
            bound: end + TIMING.d,
            withhold: end + TIMING.d + TIMING.w,
        };
        decide_at(&mut fences, tick, times, [0; 3]);
        fences[s].2.with(|c, _| c.withdrawn().is_none())
    });
    assert!(resumed, "still withdrawn after 50 ticks");
    // The leader is the one left: no quorum acknowledges it any more.
    let last = replicas.remove(leader(&replicas));
    for r in replicas {
        r.stop();
    }
    refuses_alone(last, domain.path());
}

/// Checks that `last`, the one replica left of three, takes no PATCH, and
/// answers 503 once it knows of no leader. Its leader's turn runs, as in an
/// engine: openraft keeps a leader without a quorum, and that turn is what
/// answers the commands handed to it.
fn refuses_alone(last: Replica, domain: &std::path::Path) {
    let (c, port) = connect(last.path.clone(), domain);
    leading(std::slice::from_ref(&last), || {
        let deadline = Instant::now() + STUCK;
        loop {
            let on = json!({"master_enable": true});
            let (status, why) = patch(&port, &c, &on, tai_now(), &mut false).unwrap_err();
            // Not the 503 of the rate limit.
            if status == 503 && why == "no leader stamped it" {
                break;
            }
            assert!(Instant::now() < deadline, "{status} {why}");
        }
    });
    last.stop();
}

// The leader is lost between the PATCH that schedules an activation and its
// apply point: both replicas left apply it at the instant answered. Taken
// out ahead of it, it can no longer be cancelled there. With the next leader
// gone too, the follower left answers a PATCH with 503.
#[test]
fn a_scheduled_connection_applies_though_its_leader_is_lost() {
    retried(a_scheduled_connection_outlives_its_leader);
}

fn a_scheduled_connection_outlives_its_leader() -> Result<(), String> {
    let mut set = Set::new(3, false);
    set.is05 = vec![SENDER.into()];
    let mut replicas = start_set(&set);
    let domain = tempfile::TempDir::new().unwrap();
    let mut fences = fences(&replicas);
    let mut tick = 0;
    let later = json!({"mode": "activate_scheduled_relative", "requested_time": "15:0"});
    let off = json!({"master_enable": false, "activation": later});
    let mut lead = 0;
    let mut written = Value::Null;
    let sent = leading(&replicas, || {
        committing(&mut fences, &mut tick);
        lead = leader(&replicas);
        let (c, port) = connect(replicas[lead].path.clone(), domain.path());
        let deadline = Instant::now() + STUCK;
        written = loop {
            match patch(&port, &c, &off, tai_now(), &mut false) {
                Err((409 | 503, why)) => assert!(Instant::now() < deadline, "{why}"),
                // It may still commit, but the lead can have moved: the loss
                // of the engine it was sent to then shows nothing.
                Err((500, why)) => return Err(why),
                answer => {
                    let (status, doc) = answer.unwrap();
                    assert_eq!(status, 202, "{doc}");
                    break doc["activation"]["activation_time"].clone();
                }
            }
            committing(&mut fences, &mut tick);
        };
        // Committed, so on a majority; each follower applies it soon after.
        for r in &replicas {
            let (c, port) = connect(r.path.clone(), domain.path());
            while c.state(&port).pending.is_none() {
                assert!(Instant::now() < deadline, "{} has none pending", r.id);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(())
    });
    drop(fences);
    if sent.is_err() {
        replicas.into_iter().for_each(Replica::stop);
        return sent;
    }
    replicas.remove(lead).stop();
    let deadline = Instant::now() + STUCK;
    for r in &replicas {
        let (c, port) = connect(r.path.clone(), domain.path());
        assert!(
            c.state(&port).active.is_none(),
            "lost after the apply point"
        );
        // Its reducer runs ahead of the clock and takes the activation out.
        let at = c.state(&port).pending.expect("pending").1;
        let mut commands = r.commands.timeline().lock().unwrap();
        commands.advance(at, |_| false, |_| Vec::<u8>::new());
        assert_eq!(commands.pending().count(), 0);
        drop(commands);
        check_taken(&c, &port, at);
    }
    for r in &replicas {
        let (c, port) = connect(r.path.clone(), domain.path());
        let (params, _, at) = loop {
            if let Some(active) = c.state(&port).active {
                break active;
            }
            assert!(Instant::now() < deadline, "{} did not apply it", r.id);
            std::thread::sleep(Duration::from_millis(5));
        };
        let from = format!("{}:{}", at / 1_000_000_000, at % 1_000_000_000);
        assert_eq!(
            (&params["master_enable"], written.as_str()),
            (&json!(false), Some(&*from))
        );
    }
    // The two elect a leader; the follower is the one left.
    replicas.remove(leader(&replicas)).stop();
    refuses_alone(replicas.pop().unwrap(), domain.path());
    Ok(())
}

// Every replica of a set at one tick boundary answers one view under one
// cursor, with the state a command changed: the cursor names that
// command's apply point and hashes the view's canonical encoding. That
// cursor, or one of another history, is reached at once on any replica.
// A later boundary that changes nothing keeps the cursor; one ahead of
// every replica answers not applied once the wait runs out.
#[test]
fn every_replica_answers_one_view_under_one_cursor() {
    check_view_cursor(false);
}

#[test]
fn the_cursor_follows_a_restamped_command() {
    check_view_cursor(true);
}

fn check_view_cursor(restamp: bool) {
    use mfdk_api::Cursor;
    use mfdk_api::activation::parse_time;
    use mfdk_describe::codec;
    use mfdk_describe::vocab::from_vocabulary;

    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let ty = from_vocabulary(&common::state_type(), &serde_json::Map::new()).unwrap();
    // UTF-16 orders the second key first, and UTF-8 the first, so the
    // canonical encoding orders them unlike serde_json's.
    let state = json!({"value": 5, "names": {"\u{ff61}": 1, "\u{1f600}": 2}});
    let changed = codec::encode(&ty, &state).unwrap();
    let read = |r: &Replica, cursor: Option<String>| {
        let query = cursor.map_or(String::new(), |c| format!("?min_cursor={c}"));
        http(r.api.unwrap(), "GET", &format!("/api/v1/state{query}"), "")
    };
    let mut fences = fences(&replicas);
    let mut tick = 0;
    let (at, applied) = leading(&replicas, || {
        committing(&mut fences, &mut tick);
        let api = replicas[0].api.unwrap();
        // Two seconds ahead of its apply deadline, w + 2g before its apply
        // point. The least lead leaves the commit a few ms: on a loaded host
        // one engine can commit it late, and it diverges once the leader
        // decides that the command stands. A restamped one stays ahead of
        // the live leader while the test drives the reducers through both
        // boundaries.
        let soon = json!({"args": {"to": 5}, "activation": {
            "mode": "activate_scheduled_relative",
            "requested_time": if restamp { "60:0" } else { "6:0" }
        }})
        .to_string();
        let deadline = Instant::now() + STUCK;
        let (status, record) = loop {
            let (status, body) = keyed(api, "POST", "/api/v1/commands/set", &soon, Some("v1"));
            if status != 409 && status != 503 {
                break (status, body);
            }
            assert!(Instant::now() < deadline, "{status} {body}");
            committing(&mut fences, &mut tick);
        };
        assert_eq!(status, 202, "{record}");
        let activation =
            |r: &Value| parse_time(r["activation"]["activation_time"].as_str().unwrap()).unwrap();
        let initial = activation(&record);
        let at = if restamp {
            let mut wait_for = |at| {
                while replicas
                    .iter()
                    .any(|r| r.commands.timeline().lock().unwrap().next_due(0) != Some(at))
                {
                    assert!(Instant::now() < deadline, "command never pending at {at}");
                    committing(&mut fences, &mut tick);
                }
            };
            wait_for(initial);
            let l = leader(&replicas);
            let index = {
                let c = replicas[l].commands.timeline().lock().unwrap();
                let (&(_, index, _), _) = c.pending().next().unwrap();
                index
            };
            // No reducer may apply the command at its original boundary.
            for r in &replicas {
                let mut c = r.commands.timeline().lock().unwrap();
                c.advance(
                    initial,
                    |i| i == index,
                    |due| {
                        assert!(due.is_empty());
                        Vec::<u8>::new()
                    },
                );
            }
            let apply_ns = initial + 2_000 * MS;
            let decision = Entry {
                e_ns: 0,
                floor_ns: 0,
                body: Body::Decide {
                    index,
                    verdicts: vec![mfdk_replica::entry::Verdict::Restamp { apply_ns, count: 1 }],
                },
            };
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(replicas[l].raft.client_write(decision.encode().unwrap()))
                .unwrap();
            wait_for(apply_ns);

            for r in &replicas {
                let mut c = r.commands.timeline().lock().unwrap();
                c.advance(
                    apply_ns,
                    |_| false,
                    |due| {
                        assert_eq!(due.len(), 1);
                        changed.clone()
                    },
                );
            }
            apply_ns
        } else {
            // Each timeline is taken up to now as a reducer would, which sets
            // the value once the command is due; this set runs none.
            let mut state: Vec<Vec<u8>> = vec![Vec::new(); replicas.len()];
            while state.iter().any(Vec::is_empty) {
                assert!(Instant::now() < deadline, "the command never came due");
                committing(&mut fences, &mut tick);
                for (r, s) in replicas.iter().zip(&mut state) {
                    reduce_to_now(r, |due| {
                        if !due.is_empty() {
                            *s = changed.clone();
                        }
                        s.clone()
                    });
                }
            }
            let at = tai_now();
            for r in &replicas {
                let mut c = r.commands.timeline().lock().unwrap();
                c.advance(at, |_| false, |_| changed.clone());
            }
            at
        };
        // Admission can precede a restamp. Read the final apply point.
        let path = format!("/api/v1/commands/{}", record["id"].as_str().unwrap());
        let (status, record) = http(api, "GET", &path, "");
        assert_eq!(status, 200, "{record}");
        let applied = activation(&record);
        if restamp {
            assert_ne!(initial, applied);
        }
        (at, applied)
    });
    let (status, view) = read(&replicas[0], None);
    assert_eq!(status, 200, "{view}");
    let cursor = view["cursor"].as_str().unwrap().to_owned();
    let c = Cursor::parse(&cursor).expect("a cursor");
    assert_eq!(c.at, applied, "the command's apply point");
    assert_ne!(c.epoch, 0);
    // The declared UI has `/` and takes no POST; without one it is a 404.
    assert_eq!(http(replicas[0].api.unwrap(), "POST", "/", "").0, 405);
    // The answer is what the served document says it is.
    let (status, mut openapi) = http(replicas[0].api.unwrap(), "GET", "/api/v1/openapi.json", "");
    assert_eq!(status, 200, "{openapi}");
    let schema = openapi["components"]["schemas"]["State"].take();
    let schema = jsonschema::draft202012::new(&schema).unwrap();
    let errors: Vec<String> = schema.iter_errors(&view).map(|e| e.to_string()).collect();
    assert_eq!(errors, Vec::<String>::new(), "{view}");
    let canonical = mfdk_describe::jcs::to_vec(&view["view"]).unwrap();
    assert_eq!(c.hash, xxhash_rust::xxh3::xxh3_64(&canonical));
    let plain = serde_json::to_vec(&view["view"]).unwrap();
    assert_ne!(c.hash, xxhash_rust::xxh3::xxh3_64(&plain));
    let io = json!({
        "inputs": {"in": {"liveness": "live", "fill": "silence"}},
        "outputs": {"out": {"enabled": true}},
    });
    assert_eq!(view["view"]["state"], state);
    assert_eq!(view["view"]["config"], json!({"level": 3}));
    assert_eq!(view["view"]["io"], io);
    for r in &replicas {
        assert_eq!(read(r, None), (200, view.clone()));
        assert_eq!(read(r, Some(cursor.clone())), (200, view.clone()));
    }
    // A later boundary that changes nothing reaches the earlier cursor,
    // with no step back and the same hash.
    let later = at + 20_000_000;
    let mut c0 = replicas[0].commands.timeline().lock().unwrap();
    c0.advance(later, |_| false, |_| changed.clone());
    drop(c0);
    let (status, moved) = read(&replicas[0], Some(cursor.clone()));
    assert_eq!(status, 200, "{moved}");
    let m = Cursor::parse(moved["cursor"].as_str().unwrap()).expect("a cursor");
    assert_eq!(moved["view"], view["view"]);
    assert_eq!(m, c, "a boundary that changes nothing keeps the cursor");
    let other = Cursor {
        epoch: c.epoch ^ 1,
        at: u64::MAX,
        ..c
    };
    assert_eq!(read(&replicas[1], Some(other.to_string())), (200, view));
    let ahead = Cursor { at: u64::MAX, ..c };
    let (status, problem) = read(&replicas[2], Some(ahead.to_string()));
    assert_eq!((status, &problem["code"]), (503, &json!("not_applied")));
    drop(fences);
    for r in replicas {
        r.stop();
    }
}

// A stream's status says whether its replica hears a majority, whether
// it takes commands and whether it leaves: a departing replica says so and
// closes its streams 1001, and one left alone reports its contact lost.
#[test]
fn a_stream_status_names_contact_commands_and_leaving() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let set = Set::new(3, false);
    let mut replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    type Ws = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;
    let open = |r: &Replica| -> Ws {
        let addr = r.api.unwrap();
        runtime.block_on(async {
            let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            let url = format!("ws://{addr}/api/v1/ws");
            let mut ws = tokio_tungstenite::client_async(url, tcp).await.unwrap().0;
            let hello = json!({"type": "hello", "v": 1, "topics": ["status"]});
            ws.send(Message::text(hello.to_string())).await.unwrap();
            ws
        })
    };
    // The next status, answering pings, or the close code as `{"close": code}`.
    let status = |ws: &mut Ws| -> Value {
        runtime.block_on(async {
            loop {
                let m = tokio::time::timeout(STUCK, ws.next()).await.unwrap();
                match m.expect("the stream ended").unwrap() {
                    Message::Close(f) => return json!({"close": f.map(|f| u16::from(f.code))}),
                    Message::Text(t) => {
                        let m: Value = serde_json::from_str(&t).unwrap();
                        if m["type"] == "ping" {
                            let pong = json!({"type": "pong", "t": m["t"]});
                            ws.send(Message::text(pong.to_string())).await.unwrap();
                        } else if m["type"] == "status" {
                            return m;
                        }
                    }
                    _ => {}
                }
            }
        })
    };
    let until = |ws: &mut Ws, what: &str, done: &dyn Fn(&Value) -> bool| -> Value {
        loop {
            let m = status(ws);
            assert!(m["type"] == "status", "{what}: {m}");
            if done(&m) {
                return m;
            }
        }
    };
    let mut streams: Vec<Ws> = replicas.iter().map(open).collect();
    for ws in &mut streams {
        let m = until(ws, "contact and commands", &|m| {
            m["contact"] == "ok" && m["commands"] == "available"
        });
        assert_eq!(
            (&m["leaving"], m.get("reason")),
            (&json!(false), None),
            "{m}"
        );
    }
    // Every node id is written in decimal as a string, as the document says.
    let api = replicas[0].api.unwrap();
    let (_, page) = http(api, "GET", "/api/v1/replicas", "");
    let (_, openapi) = http(api, "GET", "/api/v1/openapi.json", "");
    let schema = &openapi["paths"]["/api/v1/replicas"]["get"]["responses"]["200"]["content"]["application/json"]
        ["schema"];
    let schema = jsonschema::draft202012::new(schema).unwrap();
    assert!(schema.is_valid(&page), "{page}");
    let ids: BTreeSet<String> = set.ids().iter().map(|id| id.to_string()).collect();
    let voters = page["voters"].as_array().unwrap().iter();
    let voters: BTreeSet<String> = voters.map(|v| v.as_str().unwrap().into()).collect();
    assert_eq!(voters, ids);
    assert_eq!(page["replica"], replicas[0].id.to_string());
    assert!(ids.contains(page["leader"].as_str().unwrap()), "{page}");
    replicas[2].exchange.with(|c, _| c.depart(None, false));
    until(&mut streams[2], "leaving", &|m| m["leaving"] == true);
    assert_eq!(status(&mut streams[2]), json!({"close": 1001}));
    for r in replicas.drain(1..).rev() {
        r.stop();
    }
    let m = until(&mut streams[0], "contact lost", &|m| m["contact"] == "lost");
    assert_eq!(m["replica"], replicas[0].id.to_string());
}

// Every replica streams one view under one cursor, and the change a
// command makes as one delta: a stream that names the cursor before it on
// another replica resumes there with that delta. A command that changes
// only a field left out of the view moves the cursor to its apply point
// with the hash as it was and sends no delta; a stream resumes from the
// cursor before it and from the one after. Two liveness changes one
// record passes are two deltas, the same on every replica, so a stream
// resumes from between them on another.
#[test]
fn a_stream_resumes_on_another_replica_with_the_same_change() {
    use futures_util::{SinkExt, StreamExt};
    use mfdk_api::Cursor;
    use mfdk_describe::codec;
    use mfdk_describe::vocab::from_vocabulary;
    use mfdk_replica::timeline::Reduced;
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
    use tokio_tungstenite::tungstenite::Message;

    // A stream past its hello, whose replica's pings a task of its own
    // answers, so it stays open however long the test takes between
    // reads: what it sends, and what it received.
    type Stream = (UnboundedSender<Value>, UnboundedReceiver<Value>);
    fn open_stream(
        runtime: &tokio::runtime::Runtime,
        r: &Replica,
        resume: Option<&str>,
        topics: &[&str],
    ) -> Stream {
        let addr = r.api.unwrap();
        let ws = runtime.block_on(async {
            let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            let url = format!("ws://{addr}/api/v1/ws");
            tokio_tungstenite::client_async(url, tcp).await.unwrap().0
        });
        let (mut sink, mut source) = ws.split();
        let (out, mut outgoing) = unbounded_channel::<Value>();
        let (incoming, received) = unbounded_channel();
        runtime.spawn(async move {
            while let Some(m) = outgoing.recv().await {
                if sink.send(Message::text(m.to_string())).await.is_err() {
                    break;
                }
            }
        });
        let answer = out.clone();
        runtime.spawn(async move {
            while let Some(Ok(m)) = source.next().await {
                let Message::Text(t) = m else { continue };
                let m: Value = serde_json::from_str(&t).unwrap();
                // An enable committing after the snapshot is a `commands`
                // event at no set point; the resume below reads the set.
                if m["type"] == "ping" {
                    let _ = answer.send(json!({"type": "pong", "t": m["t"]}));
                } else if m["type"] != "commands" && incoming.send(m).is_err() {
                    break;
                }
            }
        });
        let mut hello = json!({"type": "hello", "v": 1, "topics": topics});
        if let Some(c) = resume {
            hello["resume"] = json!(c);
        }
        out.send(hello).unwrap();
        (out, received)
    }
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let ty = from_vocabulary(&common::state_type(), &serde_json::Map::new()).unwrap();
    let states = [json!({"value": 5}), json!({"value": 5, "hidden": 1})];
    let states = states.map(|s| codec::encode(&ty, &s).unwrap());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let open = |r: &Replica, resume: Option<&str>, topics: &[&str]| {
        open_stream(&runtime, r, resume, topics)
    };
    let next = |ws: &mut Stream| {
        let message = runtime.block_on(async { tokio::time::timeout(STUCK, ws.1.recv()).await });
        message.unwrap().expect("the stream ended")
    };
    // A resume from `from`: every command is enabled by then.
    let resumed = |ws: &mut Stream, from: &str| {
        let resume = next(ws);
        assert_eq!(
            (&resume["type"], &resume["from"]),
            (&json!("resume"), &json!(from))
        );
        let on = json!({"enabled": true});
        let commands = resume["commands"].as_object().unwrap();
        assert!(commands.contains_key("add"), "{resume}");
        assert!(commands.values().all(|c| *c == on), "{resume}");
    };
    let view = &["view"][..];
    let mut streams: Vec<_> = replicas.iter().map(|r| open(r, None, view)).collect();
    let (mut first, mut welcomes) = (Vec::new(), Vec::new());
    for ws in &mut streams {
        welcomes.push(next(ws));
        let snapshot = next(ws);
        assert_eq!(snapshot["type"], "snapshot", "{snapshot}");
        let at = Cursor::parse(snapshot["cursor"].as_str().unwrap())
            .unwrap()
            .at;
        let as_of = snapshot["asOf"].as_str().unwrap();
        assert!(
            mfdk_api::activation::parse_time(as_of).unwrap() >= at,
            "{snapshot}"
        );
        first.push(snapshot["cursor"].clone());
    }
    assert!(first.iter().all(|c| *c == first[0]), "{first:?}");
    let named: Vec<&Value> = welcomes.iter().map(|w| &w["replica"]).collect();
    let ids: Vec<Value> = replicas.iter().map(|r| json!(r.id.to_string())).collect();
    assert_eq!(named, ids.iter().collect::<Vec<_>>());
    let mut fences = fences(&replicas);
    let mut tick = 0;
    // Sends a command that `reduce` turns `before` into `after` with, over
    // REST or on the stream `over`, and takes every timeline past it;
    // answers its apply point.
    let mut command = |key: &str, before: &[u8], after: &[u8], mut over: Option<&mut Stream>| {
        leading(&replicas, || {
            committing(&mut fences, &mut tick);
            let api = replicas[0].api.unwrap();
            // Two seconds ahead of its apply deadline, w + 2g before its apply
            // point. The least lead leaves the commit a few ms: on a loaded
            // host one engine can commit it late, and it diverges once the
            // leader decides that the command stands.
            let soon = r#"{"args": {"to": 5}, "activation": {"mode": "activate_scheduled_relative", "requested_time": "6:0"}}"#;
            let deadline = Instant::now() + STUCK;
            let record = loop {
                let (status, body) = match &mut over {
                    None => keyed(api, "POST", "/api/v1/commands/set", soon, Some(key)),
                    Some(ws) => {
                        let mut m: Value = serde_json::from_str(soon).unwrap();
                        (m["type"], m["id"], m["name"]) =
                            (json!("command"), json!(key), json!("set"));
                        ws.0.send(m).unwrap();
                        let answer = next(ws);
                        match answer["type"].as_str() {
                            Some("ack") if answer["record"]["status"] == "scheduled" => {
                                (202, answer["record"].clone())
                            }
                            _ => (answer["problem"]["status"].as_u64().unwrap() as u16, answer),
                        }
                    }
                };
                if status == 202 {
                    break body;
                }
                assert!(status == 409 || status == 503, "{status} {body}");
                assert!(Instant::now() < deadline, "{status} {body}");
                committing(&mut fences, &mut tick);
            };
            let mut due = vec![false; replicas.len()];
            while due.contains(&false) {
                assert!(Instant::now() < deadline, "the command never came due");
                committing(&mut fences, &mut tick);
                for (r, d) in replicas.iter().zip(&mut due) {
                    reduce_to_now(r, |taken| {
                        *d |= !taken.is_empty();
                        if *d { after.to_vec() } else { before.to_vec() }
                    });
                }
            }
            // A leader that learns the commit late restamps the command,
            // so its apply point is read once it applied.
            let path = format!("/api/v1/commands/{}", record["id"].as_str().unwrap());
            let (status, record) = http(api, "GET", &path, "");
            assert_eq!(status, 200, "{record}");
            let at = record["activation"]["activation_time"].as_str().unwrap();
            mfdk_api::activation::parse_time(at).unwrap()
        })
    };
    // A stream of the pending topic too sees the command admitted, then
    // the delta of its change, then the command at that delta's cursor.
    // Pending events are each replica's own reads, so a stream on another
    // replica ends with the same pending set and command events, its log
    // values never going down.
    let pending = &["view", "pending"][..];
    let mut both = [
        open(&replicas[0], None, pending),
        open(&replicas[1], None, pending),
    ];
    for ws in &mut both {
        assert_eq!(next(ws)["type"], "welcome");
        assert_eq!(next(ws)["pending"], json!([]));
    }
    command("v1", &[], &states[0], None);
    let deltas: Vec<Value> = streams.iter_mut().map(&next).collect();
    let mut ends = Vec::new();
    for ws in &mut both {
        let (mut held, mut log, mut seen) = (BTreeMap::new(), 0, Vec::new());
        let applied = loop {
            let m = next(ws);
            seen.push(m["type"].clone());
            if m["type"] == "pending" {
                assert!(m["log"].as_u64().unwrap() >= log, "{m}");
                log = m["log"].as_u64().unwrap();
                // A restamp is a `change`, which leaves the command held.
                if let Some(id) = m["add"]["id"].as_str() {
                    held.insert(id.to_owned(), m["add"].clone());
                } else if let Some(id) = m["remove"]["id"].as_str() {
                    held.remove(id);
                } else {
                    assert!(
                        held.contains_key(m["change"]["id"].as_str().unwrap()),
                        "{m}"
                    );
                }
            } else if m["type"] == "command" {
                held.remove(m["id"].as_str().unwrap());
                break m;
            }
        };
        assert!(held.is_empty(), "{held:?}");
        ends.push((
            applied["id"].clone(),
            applied["status"].clone(),
            applied["cursor"].clone(),
        ));
        assert_eq!(seen.last(), Some(&json!("command")));
        let delta = seen.iter().position(|t| t == "delta");
        assert!(delta.is_some_and(|d| d + 1 == seen.len() - 1), "{seen:?}");
    }
    assert_eq!(ends[0], ends[1]);
    assert_eq!(
        (&ends[0].1, &ends[0].2),
        (&json!("applied"), &deltas[0]["cursor"])
    );
    assert_eq!(deltas[0]["type"], "delta", "{}", deltas[0]);
    assert_eq!(
        deltas[0]["ops"],
        json!([{"op": "replace", "path": "/state", "value": {"value": 5, "names": {}}}])
    );
    assert!(deltas.iter().all(|d| *d == deltas[0]), "{deltas:?}");
    let mut late = open(&replicas[2], first[0].as_str(), view);
    assert_eq!(next(&mut late)["type"], "welcome");
    resumed(&mut late, first[0].as_str().unwrap());
    assert_eq!(next(&mut late), deltas[0]);
    let unseen = command("v2", &states[0], &states[1], None);
    let c1 = Cursor::parse(deltas[0]["cursor"].as_str().unwrap()).unwrap();
    let (status, body) = http(replicas[0].api.unwrap(), "GET", "/api/v1/state", "");
    assert_eq!(status, 200, "{body}");
    let c2 = Cursor::parse(body["cursor"].as_str().unwrap()).unwrap();
    assert_eq!((c2.at, c2.epoch, c2.hash), (unseen, c1.epoch, c1.hash));
    for (r, from) in [(&replicas[1], c1), (&replicas[2], c2)] {
        let mut ws = open(r, Some(&from.to_string()), view);
        assert_eq!(next(&mut ws)["type"], "welcome");
        resumed(&mut ws, &from.to_string());
        ws.0.send(json!({"type": "ping", "t": 1})).unwrap();
        assert_eq!(next(&mut ws), json!({"type": "pong", "t": 1}), "no delta");
    }
    // A command sent on replica 0's stream is acked there, and applies
    // on every replica at one cursor; one a viewer sends is refused 403
    // and never reaches the log.
    let mut sender = open(&replicas[0], None, &[]);
    assert_eq!(next(&mut sender)["type"], "welcome");
    let third = codec::encode(&ty, &json!({"value": 6, "hidden": 1})).unwrap();
    let at = command("v3", &states[1], &third, Some(&mut sender));
    let deltas: Vec<Value> = streams.iter_mut().map(&next).collect();
    assert!(deltas.iter().all(|d| *d == deltas[0]), "{deltas:?}");
    let c3 = Cursor::parse(deltas[0]["cursor"].as_str().unwrap()).unwrap();
    assert_eq!(
        (c3.at, &deltas[0]["applyAt"]),
        (at, &json!(mfdk_api::activation::format_time(at)))
    );
    let refused = runtime.block_on(async {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let addr = replicas[0].api.unwrap();
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut req = format!("ws://{addr}/api/v1/ws")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("x-role", "viewer".parse().unwrap());
        let mut ws = tokio_tungstenite::client_async(req, tcp).await.unwrap().0;
        let hello = json!({"type": "hello", "v": 1, "topics": []});
        let m = json!({"type": "command", "id": "v4", "name": "set", "args": {"to": 6}});
        for m in [hello, m] {
            ws.send(Message::text(m.to_string())).await.unwrap();
        }
        loop {
            let Some(Ok(Message::Text(t))) = tokio::time::timeout(STUCK, ws.next()).await.unwrap()
            else {
                continue;
            };
            let m: Value = serde_json::from_str(&t).unwrap();
            if m["type"] == "problem" {
                break m;
            }
        }
    });
    assert_eq!(
        (&refused["id"], &refused["problem"]["status"]),
        (&json!("v4"), &json!(403)),
        "{refused}"
    );
    for r in &replicas {
        let (status, records) = http(r.api.unwrap(), "GET", "/api/v1/commands", "");
        assert_eq!(status, 200, "{records}");
        let keys: Vec<_> = records
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["idem"].clone())
            .collect();
        assert!(
            keys.contains(&json!("v3")) && !keys.contains(&json!("v4")),
            "{keys:?}"
        );
    }
    let down = tai_now() + 1_000_000_000;
    let changes = [(false, down), (true, down + 1_000_000)];
    leading(&replicas, || {
        for (live, apply_ns) in changes {
            let body = Body::InputLiveness {
                input: 0,
                live,
                apply_ns,
            };
            let entry = Entry {
                e_ns: 0,
                floor_ns: 0,
                body,
            };
            let entry = entry.encode().unwrap();
            let deadline = Instant::now() + STUCK;
            while !replicas
                .iter()
                .any(|r| runtime.block_on(r.raft.client_write(entry.clone())).is_ok())
            {
                assert!(Instant::now() < deadline, "the observation never committed");
                committing(&mut fences, &mut tick);
            }
        }
        // Every replica records both in one record once it holds both.
        let deadline = Instant::now() + STUCK;
        for r in &replicas {
            let held = || {
                let c = r.commands.timeline().lock().unwrap();
                c.observed().live.get(&0).map_or(0, Vec::len) == changes.len()
            };
            while !held() || tai_now() <= changes[1].1 {
                assert!(Instant::now() < deadline, "the observations never applied");
                committing(&mut fences, &mut tick);
            }
            let mut c = r.commands.timeline().lock().unwrap();
            c.advance(tai_now(), |_| false, |_| Reduced::default());
        }
    });
    let lost: Vec<[Value; 2]> = streams.iter_mut().map(|ws| [next(ws), next(ws)]).collect();
    assert!(lost.iter().all(|d| *d == lost[0]), "{lost:?}");
    for ((live, apply_ns), d) in changes.into_iter().zip(&lost[0]) {
        let at = Cursor::parse(d["cursor"].as_str().unwrap()).unwrap().at;
        let liveness = if live { "live" } else { "lost" };
        let op = json!({"op": "replace", "path": "/io/inputs/in/liveness", "value": liveness});
        assert_eq!((at, &d["ops"]), (apply_ns, &json!([op])), "{d}");
    }
    let between = lost[0][0]["cursor"].as_str().unwrap();
    let mut late = open(&replicas[1], Some(between), view);
    assert_eq!(next(&mut late)["type"], "welcome");
    resumed(&mut late, between);
    assert_eq!(next(&mut late), lost[0][1]);
    drop(fences);
    for r in replicas {
        r.stop();
    }
}

// A reset of the state never moves the view's cursor back: a replica
// that restores the state from before a change, as the Void of a faulted
// tick does, names the restored view at the boundary it last served, not
// at the older one the restored state was taken at. The reset here is a
// snapshot from before the change: a Void's restore and an installed
// snapshot reset the timeline alike, and the view takes one path for
// both, while a Void needs the set to decide a fault.
#[test]
fn a_restored_state_never_moves_the_cursor_back() {
    use mfdk_api::Cursor;
    use mfdk_replica::state::State;
    use mfdk_replica::timeline::Reduced;

    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let view = |r: &Replica| {
        let (status, body) = http(r.api.unwrap(), "GET", "/api/v1/state", "");
        assert_eq!(status, 200, "{body}");
        let cursor = Cursor::parse(body["cursor"].as_str().unwrap()).expect("a cursor");
        let liveness = body["view"]["io"]["inputs"]["in"]["liveness"].clone();
        (cursor, liveness)
    };
    let r = &replicas[0];
    let before = r.commands.timeline().lock().unwrap().encode();
    let apply_ns = tai_now() + 1_000_000_000;
    let mut fences = fences(&replicas);
    let mut tick = 0;
    leading(&replicas, || {
        let body = Body::InputLiveness {
            input: 0,
            live: false,
            apply_ns,
        };
        let entry = Entry {
            e_ns: 0,
            floor_ns: 0,
            body,
        };
        let entry = entry.encode().unwrap();
        let deadline = Instant::now() + STUCK;
        while !replicas
            .iter()
            .any(|r| runtime.block_on(r.raft.client_write(entry.clone())).is_ok())
        {
            assert!(Instant::now() < deadline, "the observation never committed");
            committing(&mut fences, &mut tick);
        }
        while view(r).0.at != apply_ns {
            assert!(Instant::now() < deadline, "{:?}", view(r));
            committing(&mut fences, &mut tick);
            let mut c = r.commands.timeline().lock().unwrap();
            c.advance(tai_now(), |_| false, |_| Reduced::default());
        }
    });
    let (served, lost) = view(r);
    assert_eq!(lost, "lost");
    r.commands
        .timeline()
        .lock()
        .unwrap()
        .decode(&before)
        .unwrap();
    let (restored, live) = view(r);
    assert_eq!(live, "live", "the state from before the change");
    assert_eq!((restored.epoch, restored.at), (served.epoch, served.at));
    assert_ne!(restored.hash, served.hash);
    drop(fences);
    for r in replicas {
        r.stop();
    }
}

// An input the set observes unreadable from a boundary on is lost in
// every replica's view from that boundary, and the cursor names it; once
// observed readable again the input is live, under a later cursor.
#[test]
fn an_input_observed_down_is_lost_in_every_view_from_its_apply_point() {
    use mfdk_api::Cursor;
    use mfdk_replica::timeline::Reduced;

    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let liveness = |r: &Replica| {
        let (status, body) = http(r.api.unwrap(), "GET", "/api/v1/state", "");
        assert_eq!(status, 200, "{body}");
        let cursor = Cursor::parse(body["cursor"].as_str().unwrap()).expect("a cursor");
        (
            body["view"]["io"]["inputs"]["in"]["liveness"].clone(),
            cursor.at,
        )
    };
    let mut fences = fences(&replicas);
    let mut tick = 0;
    leading(&replicas, || {
        for live in [false, true] {
            let apply_ns = tai_now() + 1_000_000_000;
            let entry = Entry {
                e_ns: 0,
                floor_ns: 0,
                body: Body::InputLiveness {
                    input: 0,
                    live,
                    apply_ns,
                },
            }
            .encode()
            .unwrap();
            let deadline = Instant::now() + STUCK;
            while !replicas
                .iter()
                .any(|r| runtime.block_on(r.raft.client_write(entry.clone())).is_ok())
            {
                assert!(Instant::now() < deadline, "the observation never committed");
                committing(&mut fences, &mut tick);
            }
            let expected = (json!(if live { "live" } else { "lost" }), apply_ns);
            for r in &replicas {
                while liveness(r) != expected {
                    assert!(Instant::now() < deadline, "{:?}", liveness(r));
                    committing(&mut fences, &mut tick);
                    let mut c = r.commands.timeline().lock().unwrap();
                    let now = tai_now();
                    c.advance(now, |_| false, |_| Reduced::default());
                }
            }
        }
    });
    drop(fences);
    for r in replicas {
        r.stop();
    }
}

// A replica whose store took no group epoch yet holds no history, and
// names its view with epoch 0, which no history takes: every epoch is
// at least 1 above the highest heard. A cursor of a history is reached
// there at once.
#[test]
fn a_replica_with_no_history_names_epoch_0() {
    use mfdk_api::Cursor;

    let set = Set::new(3, false);
    let lone = set.engine(1, [7; 32]).unwrap();
    let read = |query: &str| {
        http(
            lone.api.unwrap(),
            "GET",
            &format!("/api/v1/state{query}"),
            "",
        )
    };
    let (status, view) = read("");
    assert_eq!(status, 200, "{view}");
    let c = Cursor::parse(view["cursor"].as_str().unwrap()).expect("a cursor");
    assert_eq!(c.epoch, 0, "{view}");
    assert_eq!(view["view"]["state"], json!(null));
    let other = Cursor {
        epoch: 9,
        at: u64::MAX,
        ..c
    };
    assert_eq!(read(&format!("?min_cursor={other}")), (200, view));
    lone.stop();
}

/// What engine `r` computes tick `k` under while its input is closed: 0
/// where it has the fill of the set's flow, and a digest of its own where
/// it cannot judge that flow, so its reads fail apart.
fn closed_input_digest(r: &Replica) -> u64 {
    use mfdk_rt::params::Flow;
    let spec = mfdk_rt::lane::InputSpec {
        fill: mfdk_describe::describe::Fill::Black,
        format: mfdk_mxl::flow::Format::Video,
        ..common::data_input()
    };
    let rate = mfdk_time::Rate::new(50, 1).unwrap();
    let mut inputs = mfdk_runtime::inputs::InputChanges::new(vec![spec], (rate, 1));
    let commands = r.commands.timeline().lock().unwrap();
    let (observed, now) = (commands.observed(), tai_now());
    assert_eq!(inputs.start(observed, now)[0].flow, "", "not closed");
    inputs.at(
        observed,
        (1, now),
        &[None],
        |_, _| Ok(()),
        Default::default(),
    );
    match inputs.next().and_then(|c| c.flow.clone()) {
        Some(Flow::Judged { fill, .. }) if !fill.is_empty() => 0,
        _ => 7,
    }
}

// The leader opens an input's new flow after the majority did, so the set
// commits its digest alone, and the definition once the leader has it. The
// receiver is then switched off and an engine starts again, which opens
// no flow: it takes the fill from the log, computes as the others and
// commits.
#[test]
fn an_engine_restarted_on_a_closed_input_commits_though_the_leader_lagged() {
    let mut set = Set::new(3, false);
    set.is05 = vec![RECEIVER.into()];
    let mut replicas = start_set(&set);
    let domain = tempfile::TempDir::new().unwrap();
    let mut lanes = fences(&replicas);
    let mut tick = 0;
    let def = json!({"id": "b", "format": "urn:x-nmos:format:video", "media_type": "video/v210",
        "frame_width": 48, "frame_height": 2, "interlace_mode": "progressive",
        "colorspace": "BT709", "grain_rate": {"numerator": 50, "denominator": 1}})
    .to_string();
    let seen = |def: Option<&String>| {
        vec![mfdk_runtime::arrivals::Seen {
            def: def.cloned(),
            history_ns: 200 * MS,
            readable: def.is_some(),
            ..Default::default()
        }]
    };
    let report = |def: Option<&String>| {
        let records = mfdk_runtime::arrivals::records(&seen(def));
        for r in &replicas {
            r.exchange.with(|c, _| {
                c.set_inputs(&records);
                c.set_readable(def.is_some().into());
            });
        }
    };
    // An engine that holds an entry unresolved keeps its state until the
    // leader's decision: moved past a command's apply point, it diverges
    // without a command that stands, and with one the leader moves.
    let reduce = |r: &Replica| {
        if r.exchange.with(|c, _| c.unresolved_here().next().is_some()) {
            return;
        }
        let mut c = r.commands.timeline().lock().unwrap();
        c.advance(tai_now(), |_| false, |_| Vec::<u8>::new());
    };
    let mut led = 0;
    leading(&replicas, || {
        committing(&mut lanes, &mut tick);
        // Whether each replica holds the flow, and with its definition.
        let mut entered = |with: bool| {
            let deadline = Instant::now() + STUCK;
            let holds = |r: &Replica| {
                let commands = r.commands.timeline().lock().unwrap();
                let flow = commands.observed().flow_at(0, tai_now());
                flow.is_some_and(|f| f.definition.is_some() == with)
            };
            while !replicas.iter().all(holds) {
                assert!(Instant::now() < deadline, "never entered: {with}");
                committing(&mut lanes, &mut tick);
            }
        };
        // Whichever replica leads has not opened the flow it hears of.
        for r in &replicas {
            *r.seen.lock().unwrap() = seen(None);
        }
        report(Some(&def));
        entered(false);
        for r in &replicas {
            *r.seen.lock().unwrap() = seen(Some(&def));
        }
        entered(true);

        led = leader(&replicas);
        let off = json!({"master_enable": false, "activation": {"mode": "activate_immediate"}});
        let deadline = Instant::now() + STUCK;
        loop {
            let (c, mut port) = connect(replicas[led].path.clone(), domain.path());
            port.role = mfdk_nmos::connection::Role::Receiver;
            port.command = RECEIVER.into();
            let off = off.clone();
            let sent = std::thread::spawn(move || patch(&port, &c, &off, tai_now(), &mut false));
            while !sent.is_finished() {
                committing(&mut lanes, &mut tick);
                replicas.iter().for_each(reduce);
            }
            match sent.join().unwrap() {
                Err((409 | 503, why)) => assert!(Instant::now() < deadline, "{why}"),
                answer => {
                    assert_eq!(answer.unwrap().0, 200);
                    break;
                }
            }
        }
        for r in &replicas {
            *r.seen.lock().unwrap() = seen(None);
        }
        report(None);
        committing(&mut lanes, &mut tick);
    });

    let k = (led + 1) % 3;
    drop(lanes.remove(k));
    replicas.remove(k).stop();
    replicas.insert(k, again(&set, k as u32));
    lanes.insert(k, fences(&replicas[k..=k]).remove(0));
    let (_, logged) = replicas[led].horizon();
    leading(&replicas, || {
        let deadline = Instant::now() + STUCK;
        let closed = |r: &Replica| {
            // A reducer takes nothing before its log is replayed. A state
            // moved past the command's apply point before the log gave the
            // command diverges at the decision that it stands.
            if r.horizon().1 < logged {
                return false;
            }
            reduce(r);
            let commands = r.commands.timeline().lock().unwrap();
            let port = commands.observed().connections.get(RECEIVER);
            port.is_some_and(|c| c.active_at(tai_now()).is_some())
        };
        while !closed(&replicas[k]) {
            assert!(Instant::now() < deadline, "the log never reached it");
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut digests = [0; 3];
        digests[k] = closed_input_digest(&replicas[k]);
        loop {
            tick += 1;
            if decide(&mut lanes, tick, digests).0[k] {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "never commits under {digests:?}: {:?}",
                lanes[k].1.branch(0)
            );
        }
    });
    for r in replicas {
        r.stop();
    }
}

// An input's flow ends before the input is switched to one that is there.
// The leader's floor passes the switch while the engines still report the
// old flow: no replica holds the input down from the switch on, and all
// hold the same state.
#[test]
fn an_input_closed_before_its_switch_is_up_from_the_switch_on() {
    let mut set = Set::new(3, false);
    set.is05 = vec![RECEIVER.into()];
    let replicas = start_set(&set);
    let domain = tempfile::TempDir::new().unwrap();
    let mut lanes = fences(&replicas);
    let mut tick = 0;
    let report = |readable: bool| {
        for r in &replicas {
            *r.seen.lock().unwrap() = vec![Default::default()];
            r.exchange.with(|c, _| c.set_readable(readable.into()));
        }
    };
    // A lane takes a tick's commands w + 2g before it.
    let reduce = || {
        for r in &replicas {
            if r.exchange.with(|c, _| c.unresolved_here().next().is_none()) {
                let mut c = r.commands.timeline().lock().unwrap();
                let through = tai_now() + TIMING.w + 2 * TIMING.g;
                c.advance(through, |_| false, |_| Vec::<u8>::new());
            }
        }
    };
    leading(&replicas, || {
        report(true);
        committing(&mut lanes, &mut tick);
        let (c, mut port) = connect(replicas[leader(&replicas)].path.clone(), domain.path());
        port.role = mfdk_nmos::connection::Role::Receiver;
        port.command = RECEIVER.into();
        let later = json!({"mode": "activate_scheduled_relative", "requested_time": "8:0"});
        let on = json!({"master_enable": true, "activation": later});
        let deadline = Instant::now() + STUCK;
        loop {
            match patch(&port, &c, &on, tai_now(), &mut false) {
                Err((409 | 503, why)) => assert!(Instant::now() < deadline, "{why}"),
                answer => {
                    assert_eq!(answer.unwrap().0, 202);
                    break;
                }
            }
            committing(&mut lanes, &mut tick);
        }
        let at = c.state(&port).pending.expect("pending").1;
        report(false);
        while tai_now() < at {
            committing(&mut lanes, &mut tick);
            reduce();
            std::thread::sleep(Duration::from_millis(5));
        }
        report(true);
        reduce();
        let held = |r: &Replica| {
            let c = r.commands.timeline().lock().unwrap();
            let o = c.observed();
            assert!(o.connections[RECEIVER].active_at(at).is_some());
            o.live.clone()
        };
        let live = held(&replicas[0]);
        // The old flow did go down: the switch raises only an input that was.
        assert!(live.contains_key(&0));
        assert!(
            live[&0].iter().all(|(t, up)| *t < at || *up),
            "{live:?} at {at}"
        );
        for r in &replicas[1..] {
            assert_eq!(held(r), live);
        }
    });
    for r in replicas {
        r.stop();
    }
}

// Without an API to read, an engine classes its departure unknown and
// waits at the gate. Once the others report theirs, the set stops and it
// leaves; the gate would hold it for 120 s.
#[test]
fn an_unknown_departure_leaves_the_gate_once_the_others_depart() {
    let set = Set::new(3, false);
    let replicas = start_set(&set);
    let r = &replicas[2];
    let mut drain = r.depart(|_| None, r.departure);
    assert_eq!(r.drain(&mut drain), Step::Wait { gated: true });
    for other in &replicas[..2] {
        other
            .exchange
            .with(|c, _| c.depart(Some(mfdk_replica::depart::Class::Unknown), true));
    }
    let deadline = Instant::now() + STUCK;
    while r.drain(&mut drain) != Step::Leave(None) {
        assert!(Instant::now() < deadline, "it waits at the gate");
        std::thread::sleep(Duration::from_millis(20));
    }
    for r in replicas {
        r.stop();
    }
}
