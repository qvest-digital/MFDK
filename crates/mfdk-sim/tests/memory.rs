//! A function that carries state from tick to tick, on engines that missed
//! different reads: the set stays on air with one content, and every
//! engine commits again with equal state.

use mfdk_sim::{Case, Class3, Cut, Elect, Input, MS, Name, Outage, Outcome, Part, Rng, Stall, run};
use mfdk_time::Rate;

/// Video at 50 fps, and audio at 1 ms of 48 samples.
const OUTPUTS: [Option<u64>; 2] = [None, Some(48)];

/// Two engines and a witness, or three engines, on clocks within g.
/// `edit` gets the input, the number of engines and the ticks of a time.
fn case(
    seed: u64,
    block: Option<u64>,
    engines: usize,
    edit: impl Fn(&mut Input, usize, &dyn Fn(u64) -> u64),
) -> Case {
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
    case.every = 1_000_000 * MS;
    case.witness = engines == 2;
    case.resync_ms = Some(300);
    case.run_ms = 4_500;
    case.class3 = Some(Class3 {
        core: true,
        prepared: 30 * MS,
        speed: (3, 1),
        history: 1_000 * MS,
        snapshots: None,
    });
    let mut input = Input {
        block,
        ..Input::default()
    };
    let tau = case.tau();
    edit(&mut input, engines, &|ms| ms * MS / tau);
    case.input = Some(input);
    case
}

/// The longest run of ticks from 200 ms on that nobody committed, in ms,
/// and whether all `engines` commit every tick of the last 500 ms.
fn measure(case: &Case, o: &Outcome, engines: usize) -> (u64, bool) {
    let ticks = |ms: u64| ms * MS / case.tau();
    let by = |t: u64| o.committers.get(&t).map_or(0, Vec::len);
    let (mut dark, mut longest) = (0, 0);
    for t in ticks(200)..ticks(case.run_ms - 100) {
        dark = if by(t) == 0 { dark + 1 } else { 0 };
        longest = longest.max(dark);
    }
    let last = ticks(case.run_ms - 600)..ticks(case.run_ms - 100);
    let full = last.into_iter().all(|t| by(t) == engines);
    (longest * case.tau() / MS, full)
}

/// Runs `edit` on both outputs and both sets over a few seeds: no tick has
/// two contents, none is dark for more than `dark` ms, the content jumps at
/// most `jumps` times, and all engines but `lost` commit at the end.
fn recovers(
    (dark, jumps, lost): (u64, usize, usize),
    unhashed: bool,
    edit: impl Fn(&mut Input, usize, &dyn Fn(u64) -> u64),
) {
    for block in OUTPUTS {
        for engines in [3, 2] {
            for seed in 0..6 {
                let mut case = case(seed, block, engines, &edit);
                case.unhashed = unhashed;
                let o = run(&case);
                let what = format!("{block:?}, {engines} engines, seed {seed}");
                assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts.first());
                let (longest, full) = measure(&case, &o, engines - lost);
                assert!(longest <= dark, "{what}: dark for {longest} ms");
                let after = o.jumps.iter().filter(|&&t| t * case.tau() > 400 * MS);
                let after = after.count();
                assert!(after <= jumps, "{what}: {after} jumps: {:?}", o.jumps);
                assert!(full, "{what}: an engine stays out");
            }
        }
    }
}

/// Each of the first `n` engines misses a read, 40 ms after the one before.
fn scattered(input: &mut Input, n: usize, tick: &dyn Fn(u64) -> u64) {
    input.missed = (0..n).map(|v| (v, tick(800 + 40 * v as u64))).collect();
}

// The last engine to miss a read is on air alone. The others take its
// state, whatever they missed.
#[test]
fn engines_that_missed_different_reads_all_commit_again() {
    for missing in 1..=3 {
        recovers((0, 0, 0), false, |input, n, tick| {
            scattered(input, n.min(missing), tick);
        });
    }
    // Closer together, the next misses before the one before is in shadow.
    for missing in 2..=3 {
        recovers((0, 0, 0), false, |input, n, tick| {
            input.missed = (0..n.min(missing))
                .map(|v| (v, tick(800 + 20 * v as u64)))
                .collect();
        });
    }
}

// A grain went bad under every engine at once, on each with other bytes.
// No state is free of it, so one starts from the initial one, within
// 100 ms, and the others take it. No engine resets twice. At ticks of 1 ms
// the others can go on air from their own resets before they hear of the
// first: the content jumps up to once per engine, as with seed 230, no
// later than a report can trail a tick.
#[test]
fn a_set_whose_every_state_took_a_misread_goes_on_from_the_initial_one() {
    let bad = |input: &mut Input, n: usize, tick: &dyn Fn(u64) -> u64| {
        input.suspect = (0..n).map(|v| (v, tick(800))).collect();
    };
    recovers((100, 3, 0), false, bad);
    for block in OUTPUTS {
        for engines in [3, 2] {
            for seed in (0..6).chain([230]) {
                let case = case(seed, block, engines, bad);
                let o = run(&case);
                let what = format!("{block:?}, {engines} engines, seed {seed}");
                assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts.first());
                let from = 800 * MS / case.tau();
                let jumps: Vec<u64> = o.jumps.iter().copied().filter(|&t| t >= from).collect();
                let reset = |t: &u64| o.resets.iter().any(|r| r.1 == *t);
                assert!(
                    !jumps.is_empty() && jumps.iter().all(reset),
                    "{what}: {jumps:?}"
                );
                let trail = 2 * (case.timing.silence() + case.timing.g);
                let apart = if block.is_some() { trail } else { 0 };
                let last = (jumps[jumps.len() - 1] - jumps[0]) * case.tau();
                assert!(last <= apart, "{what}: {jumps:?}");
                let at = |v| o.resets.iter().filter(|r| r.0 == v).count();
                assert!((0..engines).all(|v| at(v) <= 1), "{what}: {:?}", o.resets);
            }
        }
    }
}

// One engine alone took no misread: its state is the set's, whichever engine
// the order prefers, and no engine starts anew.
#[test]
fn one_state_without_a_misread_keeps_every_engine_from_a_reset() {
    for block in OUTPUTS {
        for engines in [3, 2] {
            for sound in 0..engines {
                let case = case(0, block, engines, |input, n, tick| {
                    let bad = (0..n).filter(|&v| v != sound);
                    input.suspect = bad.map(|v| (v, tick(800))).collect();
                });
                let o = run(&case);
                assert!(o.conflicts.is_empty(), "{:?}", o.conflicts.first());
                assert_eq!(o.resets, [], "{block:?} {engines} {sound}");
            }
        }
    }
}

// The engine on air stops before, while and after the others take its state.
// Where each of the others missed a read, the output waits for a reset too.
#[test]
fn an_engine_lost_during_the_repair_leaves_the_output_to_another() {
    for at in [900, 1_150, 1_250, 1_400] {
        for lost in 0..2 {
            recovers((100, 3, 1), false, |input, n, tick| {
                scattered(input, n, tick);
                input.crashes = vec![(lost, at)];
            });
        }
    }
}

// Every engine misses a read each 90 to 110 ms for 1.5 s, less than a
// repair takes. The set recovers once that ends.
#[test]
fn reads_missed_faster_than_a_repair_split_nothing() {
    recovers((120, usize::MAX, 0), false, |input, n, tick| {
        for v in 0..n {
            let every = 90 + 10 * v as u64;
            input
                .missed
                .extend((0..1_500 / every).map(|k| (v, tick(800 + k * every))));
        }
    });
}

// No unit shows an engine without a hashed output its state equal, so one
// that missed a read takes the state of a peer that commits.
#[test]
fn engines_without_a_hash_take_the_state_on_air() {
    recovers((0, 0, 0), true, scattered);
}

// Engines 1 and 2 miss a read while engine 0 sends and hears nothing, or
// just before, so they go on from other content. Engine 0 is back only once
// the ticks they committed left the reports: it takes their state, and
// commits no tick beside them before.
#[test]
fn an_engine_cut_off_while_the_others_missed_a_read_takes_their_state() {
    for (at_ms, len) in [(790, 60), (790, 150), (860, 90), (890, 190)] {
        for named in [false, true] {
            for seed in 0..4 {
                let mut case = case(seed, None, 3, |input, _, tick| {
                    input.missed = vec![(1, tick(800)), (2, tick(800))];
                    // Its own state in doubt too, a naming can put it first.
                    if named {
                        input.missed.push((0, tick(840)));
                    }
                });
                case.stalls = vec![Stall {
                    voter: 0,
                    part: Part::Contact,
                    at_ms,
                    len: len * MS,
                }];
                let o = run(&case);
                let what = format!("{at_ms} ms, {len} ms, named {named}, seed {seed}");
                assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts.first());
                assert!(measure(&case, &o, 3).1, "{what}: an engine stays out");
            }
        }
    }
}

// Engine 0 is in shadow and engine 1 alone on air. Engine 1 misses a read
// up to 40 ms before engine 0 commits again on a unit from before that read.
// A report later engine 0 is out again: the two never run on apart.
#[test]
fn a_read_missed_on_air_as_another_comes_back_splits_no_more_than_a_report_takes() {
    for (block, step) in [(None, 1), (Some(48), 3)] {
        for seed in 0..3 {
            let first = |input: &mut Input, _, tick: &dyn Fn(u64) -> u64| {
                input.missed = vec![(0, tick(800))];
            };
            let mut case = case(seed, block, 2, first);
            let ms = case.tau();
            let both = |o: &Outcome, t: u64| o.committers.get(&t).map_or(0, Vec::len) == 2;
            let o = run(&case);
            assert!(o.conflicts.is_empty(), "{:?}", o.conflicts.first());
            let from = 1_000 * MS / ms;
            let back = (from..).find(|&t| both(&o, t)).unwrap();
            for before in (0..=(40 * MS).div_ceil(ms)).step_by(step) {
                case.input.as_mut().unwrap().missed = vec![(0, 800 * MS / ms), (1, back - before)];
                let o = run(&case);
                let split = o.conflicts.len() as u64 * ms;
                assert!(
                    split <= 10 * MS,
                    "{block:?}, seed {seed}, {before} before {back}"
                );
                assert!(measure(&case, &o, 2).1, "an engine stays out");
            }
        }
    }
}

// Every engine's state is in doubt, and a naming puts first the one that
// sends and hears nothing. It resumes only once it passed the fence for a
// tick, so not beside the engine on air it does not hear.
#[test]
fn an_engine_named_first_while_cut_off_commits_beside_no_other() {
    for (seed, missed, voter, len) in [
        (22_806, [(0, 39), (1, 44)], 1, 130),
        (28_311, [(0, 44), (1, 41)], 0, 150),
    ] {
        let mut case = case(seed, None, 3, |input, _, _| input.missed = missed.to_vec());
        case.stalls = vec![Stall {
            voter,
            part: Part::Contact,
            at_ms: 890,
            len: len * MS,
        }];
        let o = run(&case);
        assert!(o.conflicts.is_empty(), "seed {seed}: {:?}", o.conflicts);
        assert!(measure(&case, &o, 3).1, "seed {seed}: an engine stays out");
    }
}

// Every engine misses a read and one goes on by its rank. The engine a
// naming puts first hears it and stays out: others resume on its units.
#[test]
fn an_engine_named_first_commits_beside_none_on_air_by_its_rank() {
    let mut case = case(35_860, None, 3, |input, _, _| {
        input.missed = vec![(0, 42), (1, 43), (2, 42)];
    });
    let cut = |from, to, at_ms, len| Cut {
        from,
        to,
        at_ms,
        len: len * MS,
    };
    case.cuts = vec![cut(0, 1, 810, 170), cut(1, 0, 1_460, 40)];
    case.elect = Some(Elect {
        at_ms: 600,
        voters: vec![2, 1, 0],
    });
    let o = run(&case);
    assert!(o.conflicts.is_empty(), "{:?}", o.conflicts);
    assert!(measure(&case, &o, 3).1, "an engine stays out");
}

// Every engine misses a read, and engine 2, on air alone, loses its verified
// clock: for good, or for a while. Another goes on by its rank. The namings
// before it put others first, which stay out beside it, so the set is full
// again only once one names it.
#[test]
fn an_engine_on_air_that_loses_its_clock_leaves_the_output_to_another() {
    for at_ms in (820..1_500).step_by(40) {
        for len in [60, 400, 20_000] {
            let mut case = case(4, None, 3, |input, _, _| {
                input.missed = vec![(0, 43), (1, 40), (2, 44)];
            });
            case.run_ms = 6_500;
            case.elect = Some(Elect {
                at_ms: 600,
                voters: vec![1, 0, 2],
            });
            case.stalls = vec![Stall {
                voter: 2,
                part: Part::Clock,
                at_ms,
                len: len * MS,
            }];
            let o = run(&case);
            let what = format!("{at_ms} ms, {len} ms");
            assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts.first());
            let (longest, full) = measure(&case, &o, 3 - usize::from(len == 20_000));
            assert!(longest <= 60, "{what}: dark for {longest} ms");
            assert!(full, "{what}: an engine stays out");
        }
    }
}

// Every state took a misread, up to two ticks apart, while reports are lost:
// all of one engine's, so the other two hear only each other, or for a
// moment everyone's. Several engines reset, also from different ticks, and
// never do two commit one tick with two contents.
#[test]
fn engines_that_reset_out_of_contact_commit_no_tick_apart() {
    let mut apart = [0; 2];
    for block in OUTPUTS {
        for (lone, at_ms, len) in [
            (Some(0), 700, 600),
            (Some(1), 700, 600),
            (Some(2), 790, 200),
            (None, 790, 30),
            (None, 810, 60),
            (None, 840, 40),
            (None, 860, 120),
        ] {
            for seed in 0..6 {
                let mut case = case(seed, block, 3, |input, n, tick| {
                    let at = |v: usize| tick(800) + (v as u64 * (seed + 1)) % 3;
                    input.suspect = (0..n).map(|v| (v, at(v))).collect();
                });
                let links = (0..3).flat_map(|from| (0..3).map(move |to| (from, to)));
                case.cuts = links
                    .filter(|&(from, to)| from != to && lone.is_none_or(|v| v == from || v == to))
                    .map(|(from, to)| Cut {
                        from,
                        to,
                        at_ms,
                        len: len * MS,
                    })
                    .collect();
                let o = run(&case);
                let what = format!("{block:?}, {lone:?} cut at {at_ms} for {len}, seed {seed}");
                assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts.first());
                assert!(measure(&case, &o, 3).1, "{what}: an engine stays out");
                let differ = o.resets.iter().any(|r| r.1 != o.resets[0].1);
                apart[usize::from(lone.is_none())] += usize::from(differ);
            }
        }
    }
    assert!(
        apart.iter().all(|&n| n > 0),
        "resets at one tick only: {apart:?}"
    );
}

// Every state took a misread and no engine hears another for a moment, while
// a naming applies. The engine it names resets later than engine 0, or
// earlier, and one link stays cut: named before its reset, it may not commit
// from the initial state beside the other, which it does not hear.
#[test]
fn an_engine_named_before_its_reset_commits_nothing_beside_another() {
    let mut apart = 0;
    for lone in [1, 2] {
        for dark in [40, 80] {
            for at_ms in [800, 820] {
                for seed in 0..2 {
                    let mut case = case(seed, None, 3, |input, n, tick| {
                        let at = |v: usize| tick(800) + (v as u64 * seed) % 3;
                        input.suspect = (0..n).map(|v| (v, at(v))).collect();
                    });
                    case.name = Some(Name { at_ms, first: lone });
                    let cut = |from, to, len| Cut {
                        from,
                        to,
                        at_ms: 790,
                        len: len * MS,
                    };
                    let links = (0..3).flat_map(|from| (0..3).map(move |to| (from, to)));
                    let links = links.filter(|(from, to)| from != to);
                    case.cuts = links.map(|(from, to)| cut(from, to, dark)).collect();
                    case.cuts.push(cut(lone, 0, 300));
                    let o = run(&case);
                    let what = format!("{lone} named at {at_ms}, dark {dark}, seed {seed}");
                    assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts.first());
                    apart += usize::from(o.resets.iter().any(|r| r.1 != o.resets[0].1));
                }
            }
        }
    }
    assert!(apart > 0, "resets at one tick only");
}

// A gap reaches engine 1 one grain later than the others. Engine 0 does not
// hear it, misses that grain and holds the next tick in doubt: its digest
// there equals none engine 1 has, though the two last grains are neighbours.
#[test]
fn a_misread_marks_no_digest_like_that_of_the_next_grain() {
    for until in [22, 23] {
        let mut case = case(80, None, 3, |_, _, _| ());
        case.rate = Rate::new(25, 1).unwrap();
        case.lead_ticks = case.timing.lead_min().div_ceil(case.tau()) + 1;
        case.input = None;
        case.outage = Some(Outage {
            from: 21,
            until,
            reached: vec![1],
        });
        case.cuts = vec![Cut {
            from: 1,
            to: 0,
            at_ms: 820,
            len: 60 * MS,
        }];
        let o = run(&case);
        assert!(o.conflicts.is_empty(), "{until}: {:?}", o.conflicts.first());
    }
}

// Every engine misses the same grains, and the first tick of the gap goes on
// air on none, as no report gets through in time. Their memories are alike,
// so none is reset.
#[test]
fn a_gap_every_engine_filled_alike_resets_no_memory() {
    for seed in 0..6 {
        let mut case = case(seed, None, 3, |_, _, _| ());
        case.input = None;
        case.outage = Some(Outage {
            from: 40,
            until: 43,
            reached: vec![0, 1, 2],
        });
        let links = (0..3).flat_map(|from| (0..3).map(move |to| (from, to)));
        case.cuts = links
            .filter(|(from, to)| from != to)
            .map(|(from, to)| Cut {
                from,
                to,
                at_ms: 790,
                len: 60 * MS,
            })
            .collect();
        let o = run(&case);
        assert!(o.conflicts.is_empty(), "{seed}: {:?}", o.conflicts.first());
        assert!(!o.committers.contains_key(&40), "{seed}");
        assert_eq!(o.resets, [], "{seed}");
    }
}

// Engine 2 misses reads just before an audio page, at each place of a page in
// ticks of 960 samples. No page, not even one of only two ticks, shows its
// memory equal to the others', so it is back only with their state.
#[test]
fn a_page_of_two_ticks_shows_a_wrong_memory() {
    for seed in 0..3 {
        for at in 100..116 {
            let mut case = case(seed, Some(960), 3, |input, _, _| {
                input.missed = (at..at + 3).map(|t| (2, t)).collect();
            });
            case.rate = Rate::new(50, 1).unwrap();
            case.lead_ticks = case.timing.lead_min().div_ceil(case.tau()) + 1;
            let o = run(&case);
            let first = o.conflicts.first();
            assert!(first.is_none(), "seed {seed}, from {at}: {first:?}");
            assert!(measure(&case, &o, 3).1, "seed {seed}, from {at}: stays out");
        }
    }
}

// Every state took a misread at one tick and every engine resets at one tick.
// From there they compute alike: none diverges, also where an audio page
// began before the reset, and none takes another's state.
#[test]
fn engines_reset_at_one_tick_need_no_transfer() {
    let mut runs = 0;
    for block in OUTPUTS {
        for seed in 0..12 {
            let case = case(seed, block, 3, |input, n, tick| {
                input.suspect = (0..n).map(|v| (v, tick(800))).collect();
            });
            let o = run(&case);
            let split = o.conflicts.first();
            assert!(split.is_none(), "{block:?}, seed {seed}: {split:?}");
            if o.resets.len() == 3 && o.resets.iter().all(|r| r.1 == o.resets[0].1) {
                runs += 1;
                assert!(o.apart.is_empty(), "{block:?}, seed {seed}: {:?}", o.apart);
            }
        }
    }
    assert!(runs > 0, "no engines reset at one tick");
}

// Every state took a misread and engine 1 stands still for 60 ms, so two
// namings pass before an engine is back on air from the initial state. It is
// the one named then: the others hear it and heed no naming of their own.
#[test]
fn an_engine_back_on_air_after_two_namings_in_vain_is_named() {
    let mut case = case(3, Some(48), 3, |input, _, tick| {
        input.suspect = vec![(0, tick(820)), (1, tick(840)), (2, tick(820))];
    });
    case.stalls = vec![Stall {
        voter: 1,
        part: Part::Process,
        at_ms: 870,
        len: 60 * MS,
    }];
    let o = run(&case);
    assert!(o.conflicts.is_empty(), "{:?}", o.conflicts.first());
    assert!(!o.resets.is_empty());
    assert!(measure(&case, &o, 3).1, "an engine stays out");
}
