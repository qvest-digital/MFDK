//! The counts a replica's leader and decider raise on the process-wide
//! [`obs`], each by a set in which the event happens. In a process of its
//! own, as every set in it reports there.

mod common;

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use common::function::{Cmd, commands, enable};
use common::logged::logged;
use common::{MS, STUCK, Set, decide, decide_from, decide_hashed, fences, leading, start_set};
use mfdk_describe::tick::Outcome;
use mfdk_replica::decide::Stage;
use mfdk_replica::entry::{Body, Entry};
use mfdk_replica::exchange::tai_now;
use mfdk_runtime::catch::HALTED;
use mfdk_runtime::obs::{self, Obs};
use mfdk_runtime::replica::Replica;
use serde_json::json;

/// The value of the series `name`, labels included.
fn series(name: &str) -> f64 {
    static OBS: OnceLock<&Obs> = OnceLock::new();
    let o = OBS.get_or_init(|| {
        let descriptor = json!({"function": {"name": "f", "computeVersion": 1}});
        let instance = obs::Booking {
            descriptor: &descriptor,
            profile: "lockstep",
            slot: 0,
            key: String::new(),
            config_hash: None,
            peers: vec![],
            inputs: vec![],
            outputs: vec!["out"],
            input_histogram: false,
            tick_ns: 20_000_000,
        };
        obs::start(&instance, Some("127.0.0.1:0")).unwrap()
    });
    let text = o.registry.render();
    let line = text
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '));
    line.unwrap_or_else(|| panic!("no {name} in {text}"))
        .parse()
        .unwrap()
}

/// Runs `turn` until the series `name`, 0 before, is above it.
fn counted(name: &str, mut turn: impl FnMut()) {
    let deadline = Instant::now() + STUCK;
    while series(name) == 0.0 {
        assert!(Instant::now() < deadline, "{name} stays 0");
        turn();
    }
}

// Three engines that computed three contents of one unit.
#[test]
fn a_unit_without_a_majority_hash_counts_for_its_output() {
    if let Some(log) = logged("a_unit_without_a_majority_hash_counts_for_its_output") {
        let alarm = log.of("replica.no_majority_hash").swap_remove(0);
        let unit = alarm["unit"].as_u64().unwrap();
        let msg = format!("output 0 unit {unit}: no strict majority hash");
        assert_eq!(alarm, json!({"msg": msg, "output": 0, "unit": unit}));
        return;
    }
    let name = "mfdk_replica_no_majority_hash_total{output=\"out\"}";
    assert_eq!(series(name), 0.0);
    let replicas = start_set(&Set::new(3, false));
    let mut lanes = fences(&replicas);
    leading(&replicas, || {
        let deadline = Instant::now() + STUCK;
        let named = |r: &Replica| {
            let of = |c: &mut mfdk_replica::contact::Contact, now| {
                c.baseline(now).is_some() && c.withdrawn().is_none()
            };
            r.exchange.with(of)
        };
        let mut tick = 0;
        while decide_hashed(&mut lanes, tick, [0; 3], [0; 3]).0 != [true; 3]
            || !replicas.iter().all(named)
        {
            assert!(Instant::now() < deadline, "no baseline with every engine");
            tick += 1;
        }
        assert_eq!(series(name), 0.0, "every hash so far was alike");
        decide_hashed(&mut lanes, tick + 1, [0; 3], [5, 6, 7]);
        counted(name, || std::thread::sleep(Duration::from_millis(5)));
    });
}

// Two of three engines fault in `process` where no command applied.
#[test]
fn a_majority_halted_without_a_command_raises_the_flag() {
    if let Some(log) = logged("a_majority_halted_without_a_command_raises_the_flag") {
        let alarm = log.of("fault.unattributed").swap_remove(0);
        let tick = alarm["tick"].as_u64().unwrap();
        let msg = format!("alarm process_fault_unattributed: a majority halted at tick {tick}");
        assert_eq!(alarm, json!({"msg": msg, "tick": tick}));
        return;
    }
    let name = "mfdk_replica_process_fault_unattributed";
    assert_eq!(series(name), 0.0);
    let replicas = start_set(&Set::new(3, false));
    let rate = mfdk_time::Rate::new(50, 1).unwrap();
    let splice = mfdk_replica::baseline::Splice::new(0, rate, 1, false);
    let (mut lanes, mut catches) = (Vec::new(), Vec::new());
    for r in &replicas {
        let ring = mfdk_rt::ring::ring(1).1;
        let shadow = common::shadow();
        let (fence, decider, catch) =
            mfdk_runtime::replica::fence(r, vec![splice], vec![true], 1, ring, shadow);
        lanes.push((fence, decider, r.exchange.clone()));
        catches.push(catch);
    }
    leading(&replicas, || {
        let deadline = Instant::now() + STUCK;
        let mut tick = 0;
        while decide(&mut lanes, tick, [5; 3]).0 != [true; 3] {
            assert!(Instant::now() < deadline, "no tick committed");
            tick += 1;
        }
        assert_eq!(series(name), 0.0, "no engine faulted yet");
        let at = tai_now();
        for catch in &mut catches[..2] {
            let mut armed = catch.arm().unwrap();
            let panics = || -> Outcome { panic!("the function's own panic") };
            assert_eq!(catch.call(&mut armed, at, panics), HALTED);
        }
        // A fault is reported once the reducer reached its tick.
        for r in &replicas {
            let mut commands = r.commands.timeline().lock().unwrap();
            assert!(commands.advance(at, |_| false, |_| vec![]).is_empty());
        }
        // The deciders hand the faults to the set; no tick runs past them.
        counted(name, || {
            for (_, decider, _) in &mut lanes {
                decider.turn(&mfdk_time::Harness);
            }
            std::thread::sleep(Duration::from_millis(5));
        });
    });
}

/// Commits `entry` to the set of `replicas` through its leader, at the log
/// index returned.
fn write(replicas: &[Replica], entry: &Entry) -> u64 {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let deadline = Instant::now() + STUCK;
    let bytes = entry.encode().unwrap();
    loop {
        let mut written = (replicas.iter())
            .filter_map(|r| runtime.block_on(r.raft.client_write(bytes.clone())).ok());
        if let Some(written) = written.next() {
            return written.log_id.index;
        }
        assert!(Instant::now() < deadline, "the entry never committed");
    }
}

// A command voided for a fault once the engines ran a tick with it.
#[test]
fn a_command_voided_after_its_tick_ran_counts_as_reversed() {
    if let Some(log) = logged("a_command_voided_after_its_tick_ran_counts_as_reversed") {
        let msg = "1 commands voided for a fault after their ticks were on air";
        assert_eq!(
            log.of("fault.reversal")[0],
            json!({"msg": msg, "voided": 1})
        );
        return;
    }
    let name = "mfdk_replica_void_reversal_total";
    assert_eq!(series(name), 0.0);
    let replicas = start_set(&Set::new(3, false));
    let mut lanes = fences(&replicas);
    write(&replicas, &enable());
    let term = replicas[0].raft.metrics().borrow().current_term;
    let at = tai_now() + 1000 * MS;
    let index = write(&replicas, &commands(0, term, &[(Cmd::Set { to: 5 }, at)]));
    // Each engine's log applies the command, and its reducer takes it.
    let deadline = Instant::now() + STUCK;
    for r in &replicas {
        let taken = || {
            let mut commands = r.commands.timeline().lock().unwrap();
            !commands.advance(at, |_| false, |_| vec![]).is_empty()
        };
        while !taken() {
            assert!(Instant::now() < deadline, "the command never applied");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    decide_from(&mut lanes, 1, at + 20 * MS, [5; 3], [5; 3]);
    assert_eq!(series(name), 0.0, "applied, not voided");
    let body = Body::FaultVerdict {
        slot: (at, index, 0),
        void: Some((Stage::Process, at + 2000 * MS)),
    };
    write(
        &replicas,
        &Entry {
            e_ns: 0,
            floor_ns: 0,
            body,
        },
    );
    let mut tick = 1;
    counted(name, || {
        tick += 1;
        decide_from(&mut lanes, tick, at + 20 * MS * tick, [5; 3], [5; 3]);
    });
}
