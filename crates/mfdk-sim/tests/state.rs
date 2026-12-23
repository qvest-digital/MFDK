//! A function that keeps state from its input: what a read that failed, a
//! lost link and an engine that stops or hangs do to its output. A case
//! declares that state only where it says so ([`declared`]); without, the
//! engines take the function for a stateless one.

use mfdk_sim::{Case, Class3, Cut, Input, MS, Outcome, Part, Rng, Stall, run};
use mfdk_time::Rate;

/// Three engines at 50 fps, or at 1 ms audio of `block` samples, any two
/// clocks within g, and no commands; `missed` are the reads that failed.
fn stateful(seed: u64, block: Option<u64>, missed: &[(usize, u64)]) -> Case {
    let mut case = Case::new(seed);
    let g = case.timing.g;
    let mut rng = Rng::new(!seed);
    case.offsets = (0..case.voters)
        .map(|_| rng.range(0, g) as i64 - g as i64 / 2)
        .collect();
    if block.is_some() {
        case.rate = Rate::new(1000, 1).unwrap();
    }
    case.lead_ticks = case.timing.lead_min().div_ceil(case.tau()) + 1;
    // No commands: one that is late diverges its voter, by another rule
    // than the one under test.
    case.every = 1_000_000 * MS;
    case.input = Some(Input {
        block,
        missed: missed.to_vec(),
        ..Input::default()
    });
    case
}

/// The outputs of the cases: their block, and the tick of a time in ms.
const OUTPUTS: [(Option<u64>, u64); 2] = [(None, 20), (Some(48), 1)];

// Nothing fails: the leader names one baseline, and every engine commits
// every tick from then on with one content.
#[test]
fn with_every_read_done_all_engines_commit_every_tick() {
    for seed in 0..8 {
        for (block, tau) in OUTPUTS {
            let case = stateful(seed, block, &[]);
            let o = run(&case);
            let what = format!("seed {seed}, {block:?}");
            assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts);
            assert_eq!(o.namings, 1, "{what}");
            for tick in 200 / tau..1_900 / tau {
                let by = o.committers.get(&tick).map_or(0, Vec::len);
                assert_eq!(by, 3, "{what}, tick {tick}");
            }
        }
    }
}

// A read fails on all three alike: they commit the tick through, with the
// same fill and so the same state after it.
#[test]
fn a_read_failed_on_every_engine_keeps_their_states_equal() {
    for (block, tau) in OUTPUTS {
        let tick = 800 / tau;
        let case = stateful(1, block, &[(0, tick), (1, tick), (2, tick)]);
        let o = run(&case);
        assert!(o.conflicts.is_empty(), "{block:?}: {:?}", o.conflicts);
        assert_eq!(o.committers[&tick].len(), 3, "{block:?}");
        assert!(o.apart.is_empty(), "{block:?}: {:?}", o.apart);
    }
}

// An engine that stops, the leader included, leaves the output to the
// others after at most half a second.
#[test]
fn the_others_commit_on_once_an_engine_stops() {
    for (block, tau) in OUTPUTS {
        for v in 0..3 {
            let mut case = stateful(2, block, &[]);
            case.input.as_mut().unwrap().crashes = vec![(v, 800)];
            let o = run(&case);
            assert!(o.conflicts.is_empty(), "{block:?}: {:?}", o.conflicts);
            for tick in 1_300 / tau..1_900 / tau {
                let by = o.committers.get(&tick).map_or(0, Vec::len);
                assert_eq!(by, 2, "{block:?}, {v} stopped, tick {tick}");
            }
        }
    }
}

// At 1 ms, a leader stops with an entry stored but not committed. Every
// tick from the entry on needs the other engine's status, and a report
// may take longer than a tick. A voter reports the later ticks held while
// the oldest one waits, so the two others keep up and the output goes on.
#[test]
fn a_leader_lost_with_an_open_entry_leaves_a_1_ms_output_running() {
    for seed in [1, 2, 8, 11] {
        let mut case = stateful(seed, Some(48), &[]);
        case.every = 7 * MS;
        case.lead_ticks = case.timing.lead_min().div_ceil(case.tau()) + 1;
        case.input.as_mut().unwrap().crashes = vec![(0, 800)];
        let o = run(&case);
        assert!(o.conflicts.is_empty(), "seed {seed}: {:?}", o.conflicts);
        assert_eq!((o.elections, o.diverged), (1, 0), "seed {seed}");
        let after = 830..1_900;
        let none = after.filter(|t| !o.committers.contains_key(t)).count();
        assert_eq!(none, 0, "seed {seed}: ticks uncommitted");
    }
}

// One engine misses a read. Declared, its state is in doubt from that tick
// on: it commits nothing beside the others until it is shown equal again, and
// then every tick. Declared stateless though it keeps state, it withholds
// that tick alone and commits the next from another state: two contents.
#[test]
fn a_read_failed_on_one_engine_splits_only_a_function_wrongly_declared_stateless() {
    for (block, tau) in OUTPUTS {
        let tick = 800 / tau;
        let mut case = stateful(1, block, &[(1, tick)]);
        case.run_ms = 4_500;
        let wrong = run(&case);
        let o = run(&declared(case));
        assert!(o.conflicts.is_empty(), "{block:?}: {:?}", o.conflicts);
        assert!(!o.committers[&tick].contains(&1), "{block:?}");
        for t in 4_000 / tau..4_400 / tau {
            assert_eq!(o.committers[&t].len(), 3, "{block:?}, tick {t}");
        }

        assert!(!wrong.committers[&tick].contains(&1), "{block:?}");
        let first = wrong.conflicts.iter().map(|c| c.0).min();
        assert_eq!(first, Some(tick + 1), "{block:?}: {:?}", wrong.apart);
    }
}

// An engine commits a tick clean at its due time, and nothing it sends
// arrives from some instant around then. The engines that degraded that
// tick never commit other content through on its silence, and commit on.
#[test]
fn an_engine_cut_off_as_it_commits_is_never_counted_silent() {
    for (voters, witness) in [(3, false), (3, true), (5, false)] {
        for (block, tau) in OUTPUTS {
            let tick = 800 / tau;
            let (mut clean, mut silent) = (0, 0);
            for at_ms in 780..840 {
                let missed: Vec<_> = (1..voters).map(|v| (v, tick)).collect();
                let mut case = stateful(1, block, &missed);
                case.voters = voters;
                case.offsets = vec![0; voters];
                case.witness = witness;
                case.cuts = (1..voters)
                    .map(|to| Cut {
                        from: 0,
                        to,
                        at_ms,
                        len: 100 * MS,
                    })
                    .collect();
                let o = run(&case);
                let what = format!("{voters} voters, witness {witness}, {block:?}, cut at {at_ms}");
                let split = o.conflicts.iter().any(|c| c.0 == tick);
                assert!(!split, "{what}: {:?}", o.conflicts);
                let last = 1_800 / tau;
                assert!(o.committers.contains_key(&last), "{what}: locked out");
                clean += usize::from(o.committers.get(&tick).is_some_and(|by| by == &[0]));
                let others = 1..voters - usize::from(witness);
                silent += usize::from(o.committers.get(&tick).is_some_and(|by| {
                    by.len() == others.len() && by.iter().all(|v| others.contains(v))
                }));
            }
            // Cut before the fence point, it is counted silent, by the
            // witness's word where one engine is left.
            let what = format!("{voters} voters, witness {witness}, {block:?}");
            assert!(clean > 0 && silent > 0, "{what}: {clean}, {silent}");
        }
    }
}

/// The function declares its state, so an engine in doubt keeps to its rank.
fn declared(mut case: Case) -> Case {
    case.resync_ms = Some(300);
    case.class3 = Some(Class3 {
        core: true,
        prepared: 30 * MS,
        speed: (3, 1),
        history: 1_000 * MS,
        snapshots: None,
    });
    case
}

/// How long the output may be silent, in ms: until a naming. An engine whose
/// memory every engine it hears holds in doubt with it resets that first, and
/// only a naming newer than the reset puts it on air: the leader stamps that
/// one once the first is known lost, 1 s on.
fn silence(o: &Outcome) -> u64 {
    if o.resets.is_empty() { 500 } else { 1_500 }
}

// Two engines and a witness: the link between the engines is lost for good,
// then a read fails on the leader, and in some runs one on the other engine
// later. While that one commits, which the leader hears from the witness
// alone, the leader stays out and names nobody. Once both withdrew, a naming
// brings one back, none from before being in flight.
#[test]
fn two_engines_that_lost_their_link_commit_one_content_and_go_on() {
    for seed in 0..8 {
        for (block, tau) in OUTPUTS {
            for second in [None, Some(840), Some(1_500)] {
                let missed = [Some(800), second].into_iter().enumerate();
                let missed: Vec<_> = missed.filter_map(|(v, at)| Some((v, at? / tau))).collect();
                let mut case = declared(stateful(seed, block, &missed));
                case.witness = true;
                case.run_ms = 3_000;
                case.cuts = [(0, 1), (1, 0)]
                    .map(|(from, to)| Cut {
                        from,
                        to,
                        at_ms: 700,
                        len: 10_000 * MS,
                    })
                    .to_vec();
                let o = run(&case);
                let what = format!("seed {seed}, {block:?}, second {second:?}");
                assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts);
                assert!(o.gap_ms < silence(&o), "{what}: silent for {} ms", o.gap_ms);
            }
        }
    }
}

// The same cut, and the engine on air stops processing while its reports go
// on. The leader does not wait for it, and commits again itself.
#[test]
fn an_engine_that_hangs_behind_a_lost_link_does_not_keep_the_other_out() {
    for seed in 0..8 {
        for (block, tau) in OUTPUTS {
            let mut case = declared(stateful(seed, block, &[(0, 800 / tau)]));
            case.witness = true;
            case.run_ms = 3_000;
            case.cuts = [(0, 1), (1, 0)]
                .map(|(from, to)| Cut {
                    from,
                    to,
                    at_ms: 700,
                    len: 10_000 * MS,
                })
                .to_vec();
            case.stalls = vec![Stall {
                voter: 1,
                part: Part::Read,
                at_ms: 1_200,
                len: 10_000 * MS,
            }];
            let o = run(&case);
            let what = format!("seed {seed}, {block:?}");
            assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts);
            assert!(o.gap_ms < silence(&o), "{what}: silent for {} ms", o.gap_ms);
        }
    }
}

// An engine stops processing while its reports go on, and the only one that
// writes, or that could next, decides a tick late. The one that hangs gives
// no evidence and commits nothing: it is not waited for, nor named, whether
// it leads or not.
#[test]
fn an_engine_that_hangs_heard_directly_does_not_keep_the_other_out() {
    for tau in [1, 5, 10, 20, 40] {
        for (witness, state, hung) in (0..8).map(|i| (i & 1 == 0, i & 2 == 0, i >> 2)) {
            for seed in 0..2 {
                let block = (tau < 20).then_some(48 * tau);
                let mut case = stateful(seed, block, &[]);
                if state {
                    case = declared(case);
                }
                case.rate = Rate::new(1_000 / tau as i64, 1).unwrap();
                case.lead_ticks = case.timing.lead_min().div_ceil(case.tau()) + 1;
                case.witness = witness;
                if !witness {
                    case.input.as_mut().unwrap().crashes = vec![(2, 300)];
                }
                case.run_ms = 5_000;
                let stall = |voter, part, at_ms, len| Stall {
                    voter,
                    part,
                    at_ms,
                    len: len * MS,
                };
                case.stalls = vec![
                    stall(hung, Part::Read, 1_000, 10_000),
                    stall(1 - hung, Part::Decide, 1_200, 12 + tau),
                ];
                let o = run(&case);
                let what = format!("{tau} ms, witness {witness}, state {state}, {hung}, {seed}");
                assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts);
                assert!(o.gap_ms < 300, "{what}: silent for {} ms", o.gap_ms);
            }
        }
    }
}

// Of three engines one hangs, or replays its log, and the other two decide
// one tick late each. Both withdraw, and their ticks before a naming give way
// on both: the one named first waits for word of every tick it withheld.
#[test]
fn two_engines_withdrawn_beside_one_that_tells_nothing_come_back() {
    for (part, tau, most) in [
        (Part::Read, 1, 1_500),
        (Part::Read, 5, 1_500),
        (Part::Replay, 1, 3_000),
        (Part::Replay, 5, 3_000),
        (Part::Replay, 10, 3_000),
    ] {
        for seed in 0..4 {
            let mut case = declared(stateful(seed, Some(48 * tau), &[]));
            case.rate = Rate::new(1_000 / tau as i64, 1).unwrap();
            case.lead_ticks = case.timing.lead_min().div_ceil(case.tau()) + 1;
            case.run_ms = 6_000;
            let stall = |voter, part, at_ms, len| Stall {
                voter,
                part,
                at_ms,
                len: len * MS,
            };
            case.stalls = vec![
                stall(1, part, 1_000, 10_000),
                stall(0, Part::Decide, 1_200, 12 + tau),
                stall(2, Part::Decide, 1_200, 12 + tau),
            ];
            let o = run(&case);
            let what = format!("{part:?}, {tau} ms, seed {seed}");
            assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts);
            assert!(o.gap_ms < most, "{what}: silent for {} ms", o.gap_ms);
        }
    }
}
