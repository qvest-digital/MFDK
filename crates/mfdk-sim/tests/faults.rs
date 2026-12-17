//! The leader's verdict on faults, over seeded splits: engine voters apply
//! a stream of commands, some of which every voter faults on alike, the
//! function's fault, and some only some voters fault on, a local failure.
//! A voter that faults halts at the command; one that does not applies it.
//! Their reports reach the leader in a seeded order, one voter can stay
//! silent until the hold cap passes, and the leader asks the real
//! `decide::on_fault` after each report. Every voter then follows the
//! verdict as it reads: on a Void each voter that applied the command
//! drops it, on a Resync the voter named takes a donor's state, and on
//! Stands nobody changes. A silent voter's report reaches the leader
//! after the verdict; on a command that stands, the leader asks the rule
//! again with every other voter holding the command, and follows that.
//!
//! Whatever the split, every command is decided, a command that stands
//! has a voter that applied it to take the state from and no fault the
//! leader heard but the one it resyncs, a fault every voter raised is
//! voided, one voter's fault beside voters that all applied the command
//! resyncs that voter only, and afterwards every voter holds the same
//! state: a verdict that let a command stand past a voter that faulted on
//! it, without resyncing that voter, leaves it on another.

use mfdk_replica::NodeId;
use mfdk_replica::decide::{FaultVerdict, Seen, Stage, on_fault};
use mfdk_sim::Rng;

const COMMANDS: u64 = 400;
const STAGES: [Stage; 3] = [Stage::Reduce, Stage::Derive, Stage::Process];

/// What becomes of one command on each voter.
fn outcomes(rng: &mut Rng, engines: usize) -> Vec<Seen> {
    let stage = STAGES[rng.range(0, 2) as usize];
    let mut seen = vec![Seen::Applied; engines];
    match rng.range(0, 9) {
        0 => seen.fill(Seen::Faulted(stage)),
        1 => seen[rng.range(0, engines as u64 - 1) as usize] = Seen::Faulted(stage),
        2 => {
            for s in seen.iter_mut() {
                if rng.range(0, 1) == 0 {
                    *s = Seen::Faulted(STAGES[rng.range(0, 2) as usize]);
                }
            }
        }
        _ => {}
    }
    seen
}

/// Decides one command as its reports arrive in a seeded order, with
/// `silent` never reporting; the cap passes once every other voter has.
fn decide(rng: &mut Rng, outcome: &[Seen], silent: Option<usize>) -> (FaultVerdict, bool) {
    let n = outcome.len();
    let mut order: Vec<usize> = (0..n).filter(|v| Some(*v) != silent).collect();
    for i in (1..order.len()).rev() {
        order.swap(i, rng.range(0, i as u64) as usize);
    }
    let mut seen: Vec<(NodeId, Seen)> = (0..n).map(|v| (v as NodeId, Seen::Pending)).collect();
    for v in order {
        seen[v].1 = outcome[v];
        let verdict = on_fault(n, &seen, false);
        if verdict != FaultVerdict::Wait {
            return (verdict, false);
        }
    }
    (on_fault(n, &seen, true), true)
}

#[test]
fn every_split_is_decided_and_leaves_every_voter_on_one_state() {
    for seed in 0..32 {
        let mut rng = Rng::new(seed);
        let engines = [2, 3, 5, 7][seed as usize % 4];
        let mut states: Vec<Vec<u64>> = vec![Vec::new(); engines];
        for c in 0..COMMANDS {
            let outcome = outcomes(&mut rng, engines);
            let silent = (rng.range(0, 9) == 0).then(|| rng.range(0, engines as u64 - 1) as usize);
            for (v, o) in outcome.iter().enumerate() {
                if *o == Seen::Applied {
                    states[v].push(c);
                }
            }
            let (verdict, capped) = decide(&mut rng, &outcome, silent);
            let at = format!("seed {seed}, {engines} engines, command {c}: {outcome:?}");
            let faulted: Vec<usize> = (0..engines)
                .filter(|v| matches!(outcome[*v], Seen::Faulted(_)))
                .collect();
            assert!(silent.is_some() || !capped, "{at}: waited for the cap");
            if let [Seen::Faulted(stage), ..] = outcome[..]
                && outcome.iter().all(|o| *o == outcome[0])
            {
                assert_eq!(verdict, FaultVerdict::Void(stage), "{at}");
            }
            if faulted.len() == 1 && silent.is_none() && engines > 1 {
                assert_eq!(verdict, FaultVerdict::Resync(faulted[0] as NodeId), "{at}");
            }
            match verdict {
                FaultVerdict::Wait => panic!("{at}: undecided"),
                FaultVerdict::Void(_) => {
                    for state in states.iter_mut() {
                        if state.last() == Some(&c) {
                            state.pop();
                        }
                    }
                }
                FaultVerdict::Stands | FaultVerdict::Resync(_) => {
                    let named = match verdict {
                        FaultVerdict::Resync(v) => Some(v as usize),
                        _ => None,
                    };
                    let heard = faulted
                        .iter()
                        .find(|v| Some(**v) != named && Some(**v) != silent);
                    assert_eq!(heard, None, "{at}: {verdict:?} with another fault heard");
                    let donor = (0..engines)
                        .find(|v| outcome[*v] == Seen::Applied && Some(*v) != silent)
                        .unwrap_or_else(|| panic!("{at}: no voter reported applying it"));
                    let state = states[donor].clone();
                    if let Some(v) = named {
                        states[v] = state.clone();
                    }
                    if let Some(late) = silent
                        && matches!(outcome[late], Seen::Faulted(_))
                    {
                        let seen: Vec<(NodeId, Seen)> = (0..engines)
                            .map(|v| {
                                (
                                    v as NodeId,
                                    if v == late { outcome[v] } else { Seen::Applied },
                                )
                            })
                            .collect();
                        match on_fault(engines, &seen, false) {
                            FaultVerdict::Resync(v) => states[v as usize] = state.clone(),
                            other => panic!("{at}: the late fault decided {other:?}"),
                        }
                    }
                }
            }
            assert!(states.iter().all(|s| *s == states[0]), "{at}: {states:?}");
        }
    }
}
