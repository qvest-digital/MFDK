//! A roll of a whole set to another compatibility key, one slot at a
//! time: the output goes on, and changes from the old key's content to the
//! new key's once, at a unit boundary.

use mfdk_sim::{
    Back, Case, Class3, Elect, Input, MS, Outcome, Part, Rng, Roll, Rolled, Stall, Stop, Then, run,
};
use mfdk_time::Rate;

/// The ticks a page boundary falls on with 960 samples per tick: 16 ticks
/// hold 15 pages of 1024 samples.
const PAGES: u64 = 16;

/// Whether every run of a sweep is made. That takes minutes, so in a debug
/// build each test makes the few that reach what it is about; a release
/// build, as in the workflow `sim-nightly`, makes them all.
const ALL: bool = !cfg!(debug_assertions);

/// `all` runs, or in a debug build `few` of them.
fn runs<T: Clone>(all: impl IntoIterator<Item = T>, few: &[T]) -> Vec<T> {
    if ALL {
        all.into_iter().collect()
    } else {
        few.to_vec()
    }
}

/// The engines of a set, and whether it has a witness.
type Set = (usize, bool);
const SETS: [Set; 3] = [(3, false), (5, false), (2, true)];

/// A set at tick `tau` whose every engine slot rolls from 500 ms on. Any
/// two clocks are within g of each other: the leader names only engines
/// whose clock is verified.
fn rolling(seed: u64, (engines, witness): Set, tau: u64, block: Option<u64>) -> Case {
    let mut case = Case::new(seed);
    case.voters = engines + usize::from(witness);
    let g = case.timing.g as i64;
    let mut rng = mfdk_sim::Rng::new(!seed);
    case.offsets = (0..8 * case.voters)
        .map(|_| rng.range(0, g as u64) as i64 - g / 2)
        .collect();
    case.witness = witness;
    case.rate = Rate::new((1_000 * MS / tau) as i64, 1).unwrap();
    case.lead_ticks = case.timing.lead_min().div_ceil(tau) + 1;
    case.run_ms = 2_000 + 1_500 * engines as u64;
    case.roll = Some(Roll {
        at_ms: 500,
        replace_ms: 200,
        min_ready_ms: 300,
        block,
        versions: false,
        keeps: false,
        then: None,
        away_ms: None,
        lost_ms: None,
    });
    case
}

/// How long before the end of a run the output may have committed last and
/// still count as running.
const END_MS: u64 = 300;

/// The longest gap a lost leader may leave: up to 600 ms to the election,
/// 100 ms to the new leader's next naming, 80 ms until that applies, and
/// 320 ms to the next switch point of audio.
const GAP_MS: u64 = 1_100;

/// The runs of ticks no voter committed, from the first committed one to
/// the end of the run: the first tick of each and how many it holds. An
/// output that stops and never comes back is one of them.
fn gaps(case: &Case, o: &Outcome) -> Vec<(u64, u64)> {
    let ticks: Vec<_> = o.keys.keys().copied().collect();
    let between = ticks.windows(2).map(|w| (w[0] + 1, w[1] - w[0] - 1));
    let mut gaps: Vec<_> = between.filter(|g| g.1 > 0).collect();
    let last = o.last_ms.iter().flatten().max().unwrap();
    let to_end = case.run_ms.saturating_sub(last + END_MS) * MS / case.tau();
    if to_end > 0 {
        gaps.push((ticks[ticks.len() - 1] + 1, to_end));
    }
    gaps
}

/// The ticks no voter committed, up to the end of the run.
fn missing(case: &Case, o: &Outcome) -> u64 {
    gaps(case, o).iter().map(|g| g.1).sum()
}

/// The known gaps of a run that lost its leader. Either a naming was in
/// flight, and its engines learned of it too late to follow it: the next
/// leader names again. Or a command was, and the engines that commit
/// learned of it late: the next leader lets it stand where one of the other
/// key applied it in time, whose ticks never went out. They diverge, and it
/// names the other key. No gap is longer than [`GAP_MS`], and the output
/// runs at the end.
fn lost_leader_gap(case: &Case, o: &Outcome) -> bool {
    let bounded = |&(_, n): &(u64, u64)| n * case.tau() <= GAP_MS * MS;
    case.roll.is_some_and(|r| r.lost_ms.is_some())
        && gaps(case, o).iter().all(bounded)
        && o.last_ms
            .iter()
            .flatten()
            .any(|l| l + END_MS >= case.run_ms)
}

/// The ticks whose key differs from that of the committed tick before.
fn splices(o: &Outcome) -> Vec<(u64, u8)> {
    let keys: Vec<_> = o.keys.iter().map(|(&i, &k)| (i, k)).collect();
    let changed = keys.windows(2).filter(|w| w[0].1 != w[1].1);
    changed.map(|w| w[1]).collect()
}

/// Every engine slot was replaced, and every replacement commits at the end
/// of the run.
fn assert_rolled(case: &Case, o: &Outcome) {
    let engines = case.voters - usize::from(case.witness);
    assert_eq!(o.committed_by.len(), case.voters + engines, "{o:?}");
    let tau_ms = case.tau() / MS;
    for v in case.voters..case.voters + engines {
        let last = o.last_ms[v].unwrap_or(0);
        // A tick of 1 ms is committed M, 10 ms, after its end.
        assert!(last + 10 * tau_ms.max(2) >= case.run_ms, "voter {v}: {o:?}");
    }
    assert_eq!(o.gone_at_once, 1, "{o:?}");
}

// At N = 3, N = 5 and 2 + W, for grains at three rates and for audio, whose
// 960 samples per tick end on a page boundary every 16 ticks only. No two
// voters commit a tick with different content, and the content holds the
// key, so no tick is committed under both.
#[test]
fn a_key_changing_roll_of_a_whole_set_splices_once_and_leaves_no_gap() {
    let outputs = [
        (10 * MS, None, 1),
        (20 * MS, None, 1),
        (40 * MS, None, 1),
        (20 * MS, Some(960), PAGES),
    ];
    for set in SETS {
        for (tau, block, ticks) in outputs {
            for seed in runs(0..4, &[0]) {
                let case = rolling(seed, set, tau, block);
                let o = run(&case);
                let at = format!("{set:?}, tau {tau}, {block:?}, seed {seed}");
                assert!(o.conflicts.is_empty(), "{at}: {:?}", o.conflicts);
                assert_eq!(o.diverged, 0, "{at}");
                assert_eq!(missing(&case, &o), 0, "{at}");
                let [(splice, 2)] = splices(&o)[..] else {
                    panic!("{at}: {:?}", splices(&o));
                };
                assert_eq!(splice % ticks, 0, "{at}: spliced at {splice}");
                assert_rolled(&case, &o);
            }
        }
    }
}

/// The outputs of the cases below: a grain, and audio.
const OUTPUTS: [(Option<u64>, u64); 2] = [(None, 1), (Some(960), PAGES)];

/// Runs `change` of a roll for every set, over `times` ms after the
/// roll's start and the outputs in turn, and has `check` look at each run
/// of the set at that index of [`SETS`].
fn sweep(
    times: Vec<u64>,
    change: impl Fn(&mut Roll, u64),
    mut check: impl FnMut(usize, &Case, &Outcome, &str),
) {
    for (k, set) in SETS.into_iter().enumerate() {
        for (n, &at) in times.iter().enumerate() {
            let (block, ticks) = OUTPUTS[(k + n) % 2];
            let mut case = rolling(at, set, 20 * MS, block);
            change(case.roll.as_mut().unwrap(), at);
            case.run_ms += 4_000;
            let o = run(&case);
            let what = format!("{set:?}, {block:?}, {at} ms");
            assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts);
            assert!(o.diverged == 0 || lost_leader_gap(&case, &o), "{what}");
            let spliced = splices(&o);
            let whole = spliced.iter().all(|(i, _)| i % ticks == 0);
            assert!(whole, "{what}: {spliced:?}");
            check(k, &case, &o, &what);
        }
    }
}

/// Every tick was committed, and the output ends under `key`.
fn assert_whole(case: &Case, o: &Outcome, key: u8, what: &str) {
    assert_eq!(
        missing(case, o),
        0,
        "{what}: {:?} {:?}",
        splices(o),
        o.steps
    );
    assert_eq!(o.keys.values().next_back(), Some(&key), "{what}");
}

/// The keys the output passed to, in order.
fn passed(o: &Outcome) -> Vec<u8> {
    splices(o).iter().map(|s| s.1).collect()
}

// The API never answers: the leader does not know where the roll goes, so
// it keeps the old key while a replica of it stays, and names the new one
// as the last departs.
#[test]
fn a_roll_with_the_api_away_passes_the_output_on_with_the_last_departure() {
    sweep(
        vec![0, 1],
        |r, _| r.away_ms = Some(0),
        |_, case, o, what| {
            assert_whole(case, o, 2, what);
            assert_eq!(passed(o), [2], "{what}");
            assert_rolled(case, o);
        },
    );
}

// Reverted before, during and after the hand-over, to equal and to lower
// versions, with the API there and away from the revert on. In some runs
// of each set the new key had taken the output over, and the last of its
// replicas to leave is the only voter that commits.
#[test]
fn a_reverted_roll_hands_the_output_back_without_a_gap() {
    for versions in [false, true] {
        for away in [false, true] {
            let mut back = [0; 3];
            sweep(
                runs((0..2_000).step_by(330).chain([6_000]), &[1_650]),
                |r, at| {
                    r.versions = versions;
                    r.then = Some((at, Then::To(1)));
                    r.away_ms = away.then_some(at);
                },
                |k, case, o, what| {
                    assert_whole(case, o, 1, what);
                    let keys = passed(o);
                    assert!([&[][..], &[2, 1]].contains(&&keys[..]), "{what}: {keys:?}");
                    back[k] += usize::from(!keys.is_empty());
                },
            );
            assert!(!back.contains(&0), "handed back in {back:?} runs per set");
        }
    }
}

// An upgrade to a third key lands while the first rolls: where key 2 had
// taken the output over, its replicas leave first, before any of key 3
// runs. At N = 3 none lands late enough for that.
#[test]
fn a_second_roll_during_the_first_leaves_no_gap() {
    for versions in [false, true] {
        let mut between = [0; 3];
        sweep(
            runs((0..2_800).step_by(400), &[1_200, 2_400]),
            |r, at| {
                r.versions = versions;
                r.min_ready_ms = 1_000;
                r.then = Some((at, Then::To(3)));
            },
            |k, case, o, what| {
                assert_whole(case, o, 3, what);
                between[k] += usize::from(passed(o).starts_with(&[2, 1]));
            },
        );
        assert!(
            !between[1..].contains(&0),
            "back to the old key in {between:?} runs per set"
        );
    }
}

// Two rolls in quick succession where the output can switch only every
// 2.6 s: the leader names its engines anew more than four times between two
// switch points. The naming in force at the last one must stay known, or
// replicas of two keys commit the same tick.
#[test]
fn two_quick_rolls_between_rare_switch_points_leave_one_key_to_a_tick() {
    for seed in runs(0..3, &[0]) {
        let mut case = rolling(3_600 + seed, (5, false), 20 * MS, Some(968));
        case.roll.as_mut().unwrap().then = Some((1_800, Then::To(3)));
        case.run_ms += 4_000;
        let o = run(&case);
        assert!(o.conflicts.is_empty(), "seed {seed}: {:?}", o.conflicts);
        assert_eq!(missing(&case, &o), 0, "seed {seed}: {:?}", splices(&o));
    }
}

// The node of the first replica of the new key is drained. At 2 + W it
// alone commits. At N = 3 and 5 the output passes on only with two ready
// ones, so there the drain leaves one that commits.
#[test]
fn an_eviction_of_the_only_committing_replica_leaves_no_gap() {
    for replace_ms in [200, 3_500] {
        let mut back = [0; 3];
        sweep(
            runs((0..2_000).step_by(500), &[1_000]),
            |r, at| {
                r.min_ready_ms = 1_500;
                r.replace_ms = replace_ms;
                r.then = Some((replace_ms + at, Then::Evict));
            },
            |k, case, o, what| {
                assert_eq!(
                    missing(case, o),
                    0,
                    "{what}: {:?} {:?}",
                    splices(o),
                    o.steps
                );
                back[k] += usize::from(passed(o).starts_with(&[2, 1]));
            },
        );
        assert!(back[2] > 0, "handed back in {back:?} runs per set");
    }
}

// The leader falls silent at each step of a roll, of a revert and of a
// drain, and another voter is elected. In some runs that is between the
// naming of the key the output goes back to and the grant that waits for
// it: the new leader finds the naming, and the switch point, in its log.
// With a command in flight a gap of up to 0.5 s can follow
// ([`lost_leader_gap`]).
#[test]
fn a_leader_lost_at_any_step_leaves_a_short_gap_at_most() {
    for then in [
        None,
        Some(Then::To(1)),
        Some(Then::To(3)),
        Some(Then::Evict),
    ] {
        let (mut between, mut lost) = ([0; 3], vec![]);
        sweep(
            runs((50..2_500).step_by(230), &[970]),
            |r, at| {
                r.min_ready_ms = 600;
                r.then = then.map(|t| (1_200, t));
                r.lost_ms = Some(at);
            },
            |k, case, o, what| {
                if missing(case, o) > 0 {
                    let (keys, steps) = (splices(o), &o.steps);
                    assert!(lost_leader_gap(case, o), "{what}: {keys:?} {steps:?}");
                    lost.push((what.to_owned(), gaps(case, o)));
                }
                let mut named = None;
                for (_, step) in &o.steps {
                    match step {
                        Rolled::Named(_) => named = Some(false),
                        Rolled::Elected(_) => named = named.map(|_| true),
                        Rolled::Granted(_) if named.take() == Some(true) => between[k] += 1,
                        Rolled::Granted(_) => {}
                    }
                }
            },
        );
        assert!(
            !between.contains(&0),
            "{then:?}: a leader lost before a grant in {between:?} runs per set"
        );
        assert!(lost.len() <= 6, "{then:?}: {} of 33: {lost:?}", lost.len());
        let short = lost.iter().flat_map(|l| &l.1).all(|g| g.1 <= 25);
        assert!(short, "{then:?}: {lost:?}");
    }
}

// A committing replica stops without a departure. At 2 + W it is the only
// one: the old key is named as soon as its silence shows. At N = 3 and 5
// another commits the key in force.
#[test]
fn a_crash_of_the_only_committing_replica_costs_a_few_ticks() {
    let mut lost = [0; 3];
    sweep(
        runs([600, 1_000, 1_400], &[1_000]),
        |r, at| {
            r.min_ready_ms = 1_500;
            r.then = Some((at, Then::Crash));
        },
        |k, case, o, what| {
            let gap = missing(case, o) * 20 * MS;
            // Its silence shows within 300 ms, and audio switches every 320 ms.
            assert!(gap <= 620 * MS, "{what}: {gap}");
            lost[k] += usize::from(passed(o).starts_with(&[2, 1]));
        },
    );
    assert!(lost[2] > 0, "lost in {lost:?} runs per set");
}

/// A run in which the output goes back from key 2 to key 1 as the last
/// replica of key 2 departs, and the ms of the run at which the leader
/// names key 1 for it. `None` if it never does: from three engines on two
/// replicas of key 2 commit, and only a revert takes both. Commands lead by
/// `more` ticks than the set needs.
fn handed_back(
    (seed, set, tau, block): (u64, Set, u64, Option<u64>),
    then: Then,
    more: u64,
) -> Option<(Case, u64)> {
    let mut case = rolling(seed, set, tau, block);
    case.lead_ticks += more;
    let roll = case.roll.as_mut().unwrap();
    roll.replace_ms = 1_200;
    roll.min_ready_ms = 1_200;
    // Once key 2 took the output over.
    let at = if set.0 == 2 { 2_200 } else { 6_500 };
    roll.then = Some((at, then));
    case.run_ms += 1_800 + at;
    let o = run(&case);
    assert!(o.conflicts.is_empty(), "{set:?}: {:?}", o.conflicts);
    let steps = o.steps;
    let two = steps.iter().position(|s| s.1 == Rolled::Named(2))?;
    let one = steps[two..].iter().find(|s| s.1 == Rolled::Named(1))?;
    Some((case, one.0 / MS))
}

// The leader falls silent within 5 ms of naming the key the output goes
// back to. The replica that departs stored that naming, and learns from the
// old leader's last report alone that it committed: it must give the output
// up at the switch point all the same. Where the engines named did not get
// it in time, the output waits for the next leader's naming: a grain at most
// [`GAP_MS`] less the page.
#[test]
fn a_leader_lost_as_a_naming_commits_leaves_one_key_to_a_tick() {
    let mut lost = vec![];
    for set in [SETS[0], SETS[2]] {
        for then in [Then::Evict, Then::To(1)] {
            for seed in runs(0..8, &[0]) {
                let of = (seed, set, 10 * MS, None);
                let Some((mut case, named)) = handed_back(of, then, 0) else {
                    assert_eq!((set, then), (SETS[0], Then::Evict));
                    continue;
                };
                for after in runs(0..6, &[0, 2, 4]) {
                    let roll = case.roll.as_mut().unwrap();
                    roll.lost_ms = Some(named - roll.at_ms + after);
                    let o = run(&case);
                    let what = format!("{set:?}, {then:?}, seed {seed}, {after} ms");
                    assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts);
                    if missing(&case, &o) > 0 {
                        let (keys, steps) = (splices(&o), &o.steps);
                        assert!(lost_leader_gap(&case, &o), "{what}: {keys:?} {steps:?}");
                        lost.extend(gaps(&case, &o).iter().map(|g| g.1));
                    }
                }
            }
        }
    }
    assert!(lost.iter().all(|&g| g <= 78), "{lost:?}");
    assert!(lost.len() <= 24, "{} in 144 runs: {lost:?}", lost.len());
}

// One voter's log takes nothing for 400 ms from just before a naming, while
// the reports flow: it learns from them that the naming committed, and not
// which key it names. It must not go on under the old key past the switch
// point.
#[test]
fn a_log_that_lags_past_a_naming_leaves_one_key_to_a_tick() {
    let mut named = [0; 2];
    for set in runs([SETS[0], SETS[2]], &[SETS[2]]) {
        for seed in runs(0..3, &[0]) {
            let of = (seed, set, 20 * MS, None);
            let then = if set.1 { Then::Evict } else { Then::To(1) };
            let (case, _) = handed_back(of, then, 0).expect("handed back");
            for (at, step) in run(&case).steps {
                let Rolled::Named(key @ (1 | 2)) = step else {
                    continue;
                };
                named[key as usize - 1] += 1;
                // The set's voters and the first two that replace one.
                for voter in 0..case.voters + 2 {
                    let mut case = case.clone();
                    case.stalls.push(Stall {
                        voter,
                        part: Part::Control,
                        at_ms: at / MS - 4,
                        len: 400 * MS,
                    });
                    let o = run(&case);
                    let what = format!("{set:?}, seed {seed}, log of {voter} at key {key}");
                    assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts);
                    let longest = gaps(&case, &o).iter().map(|g| g.1).max();
                    assert!(longest <= Some(10), "{what}: {longest:?}");
                }
            }
        }
    }
    assert!(!named.contains(&0), "namings of each key: {named:?}");
}

// The leader is lost as a voter's log lags, and the engine of the new key
// that leads next diverges on a command the last one of the old key applied
// in time, while that one departs. The set keeps that state: the departure
// waits for the resync even where the leader has yet to notice that it
// diverged, and the leader hands the lead to the departing engine first,
// whose state a resync then takes. One whose store leads to a sound timeline
// computes its own again instead.
#[test]
fn a_diverged_leader_amid_a_roll_ends_with_every_engine_committing() {
    for (seed, block, then, lost, lag_ms) in [
        // It has yet to notice as the other asks.
        (35, Some(960), None, 2_688, (23, 211)),
        (37, None, Some((2_537, Then::To(3))), 5_267, (59, 397)),
        (5, None, Some((6_596, Then::To(1))), 2_094, (51, 351)),
    ] {
        let mut case = rolling(seed, SETS[2], 20 * MS, block);
        case.run_ms = 19_000;
        let roll = case.roll.as_mut().unwrap();
        roll.versions = true;
        roll.replace_ms = 1_200;
        roll.min_ready_ms = 1_200;
        roll.then = then;
        roll.lost_ms = Some(lost);
        case.stalls.push(Stall {
            voter: if seed == 37 { 4 } else { 3 },
            part: Part::Control,
            at_ms: roll.at_ms + lost - lag_ms.0,
            len: lag_ms.1 * MS,
        });
        for resync in [true, false] {
            case.no_recompute = resync;
            let o = run(&case);
            let what = format!("seed {seed}, resync {resync}: {:?}", o.steps);
            assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts);
            assert_eq!(
                (o.diverged > 0, o.recomputed > 0),
                (resync, !resync),
                "{what}"
            );
            let runs = |l: &&Option<u64>| l.is_some_and(|l| l + END_MS >= case.run_ms);
            assert_eq!(o.last_ms.iter().filter(runs).count(), 2, "{what}");
            assert!(missing(&case, &o) == 0 || lost_leader_gap(&case, &o));
        }
    }
}

// Engines diverge at once, in random slots, one stays sound, and voters
// stall or lose each other for a moment meanwhile. Each draws its election
// timeout once, so where the diverged ones campaign first they must not hand
// the lead to each other for good: each leaves in turn, takes the sound
// engine's state and commits again.
#[test]
fn engines_that_diverge_at_once_all_come_back() {
    for (set, diverged) in [((3, false), 2), ((2, true), 1), ((5, false), 3)] {
        let mut left = 0;
        for seed in 0..if ALL { 200 } else { 12 } {
            let mut case = rolling(seed, set, 20 * MS, None);
            case.drawn_once = true;
            // No slot rolls: the roll gives the model its departures.
            case.roll.as_mut().unwrap().at_ms = 1_000_000;
            case.run_ms = 6_000 + 3_000 * diverged as u64;
            let mut r = mfdk_sim::Rng::new(seed ^ 0xd1f);
            let sound = r.range(0, set.0 as u64 - 1) as usize;
            let at = r.range(500, 700);
            let slots = (1..=diverged).map(|k| (sound + k) % set.0);
            case.diverge = slots.map(|v| (v, at)).collect();
            for _ in 0..r.range(0, 2) {
                case.stalls.push(Stall {
                    voter: r.range(0, case.voters as u64 - 1) as usize,
                    part: [Part::Contact, Part::Control, Part::Commit][r.range(0, 2) as usize],
                    at_ms: at + r.range(100, 3_000),
                    len: r.range(4, 120) * MS,
                });
            }
            let o = run(&case);
            let what = format!("seed {seed}, {set:?}: {:?}", o.steps);
            assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts);
            let runs = |l: &&Option<u64>| l.is_some_and(|l| l + END_MS >= case.run_ms);
            assert_eq!(o.last_ms.iter().filter(runs).count(), set.0, "{what}");
            // One rebuilds in place where a stall leaves it no donor.
            left += (o.steps.iter())
                .filter(|s| matches!(s.1, Rolled::Granted(_)))
                .count();
        }
        assert!(left > 0, "{set:?}: none left for a resync");
    }
}

// The last slot leads as its roll begins, so it hands over and does not
// campaign again. The other engines diverge around the moment another voter
// wins: the departing engine alone is sound then, so they and the witness must
// not keep the lead from it. It campaigns again and leads, each takes its
// state in turn, and the roll goes on.
#[test]
fn engines_that_diverge_as_the_sound_one_rolls_all_come_back() {
    let cases = |set| {
        runs(0..12, &[0, 1, 5])
            .into_iter()
            .map(move |seed| (set, seed))
    };
    for (set, seed) in cases(SETS[0]).chain(cases(SETS[2])) {
        let last = set.0 - 1;
        for at in (1_400..1_720).step_by(if ALL { 20 } else { 40 }) {
            let mut case = rolling(seed, set, 20 * MS, None);
            case.drawn_once = true;
            case.run_ms = 24_000;
            case.elect = Some(Elect {
                at_ms: 300,
                voters: [last]
                    .into_iter()
                    .chain((0..case.voters).filter(|&v| v != last))
                    .collect(),
            });
            case.diverge = (0..last).map(|v| (v, at)).collect();
            let o = run(&case);
            let what = format!("{set:?}, seed {seed}, at {at}: {:?}", o.steps);
            assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts);
            let runs = |l: &&Option<u64>| l.is_some_and(|l| l + END_MS >= case.run_ms);
            assert_eq!(o.last_ms.iter().filter(runs).count(), set.0, "{what}");
        }
    }
}

// One engine misses its ticks, or its reports, for 40 ms at any moment
// around the departure of the last replica that commits. At 2 + W it is the
// only one that could follow, and turns ready again a few ticks later: the
// departure waits for it. The commands lead by enough that it learns of
// each in time: the model decides none that it did not.
#[test]
fn a_standby_stalled_as_the_last_replica_departs_leaves_no_gap() {
    let mut lost = vec![];
    for (k, set) in SETS.into_iter().enumerate() {
        for (block, part) in [
            (None, Part::Process),
            (Some(960), Part::Process),
            (None, Part::Contact),
        ] {
            let Some((case, named)) = handed_back((7, set, 20 * MS, block), Then::Evict, 3) else {
                assert_ne!(k, 2, "{set:?}: handed back");
                continue;
            };
            for voter in 0..set.0 - 1 {
                for at_ms in (named - 100..named).step_by(if ALL { 5 } else { 20 }) {
                    let mut case = case.clone();
                    case.stalls.push(Stall {
                        voter,
                        part,
                        at_ms,
                        len: 40 * MS,
                    });
                    let o = run(&case);
                    let what = format!("{set:?}, {block:?}, {part:?} of {voter} at {at_ms} ms");
                    assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts);
                    if missing(&case, &o) > 0 {
                        let ticks: Vec<_> = o.keys.keys().copied().collect();
                        let gap = ticks.windows(2).find(|w| w[1] > w[0] + 1).unwrap();
                        lost.push(format!("{what}: {gap:?}, {:?}, named {named}", splices(&o)));
                    }
                }
            }
        }
    }
    assert!(lost.is_empty(), "{lost:#?}");
}

// Rolls with everything drawn: the set, the output, the pace, what comes
// between and when the leader is lost. No tick has two contents, and only a
// crash or the known fault leaves a gap.
#[test]
fn a_drawn_roll_leaves_one_content_to_a_tick() {
    let mut lost = vec![];
    for seed in (1..if ALL { 121 } else { 31 }).step_by(3) {
        let mut rng = Rng::new(seed * 7 + 3);
        let set = SETS[rng.range(0, 2) as usize];
        let block = [None, Some(960), Some(480)][rng.range(0, 2) as usize];
        let tau = [10, 20, 40][rng.range(0, 2) as usize] * MS;
        let mut case = rolling(seed, set, tau, block);
        case.run_ms += 4_000;
        let at = rng.range(0, 2_500);
        let roll = case.roll.as_mut().unwrap();
        roll.versions = rng.range(0, 1) == 1;
        roll.min_ready_ms = rng.range(200, 1_500);
        roll.replace_ms = rng.range(100, 1_500);
        let then = [
            None,
            Some(Then::To(1)),
            Some(Then::To(3)),
            Some(Then::Evict),
            Some(Then::Crash),
        ][rng.range(0, 4) as usize];
        roll.then = then.map(|t| (at, t));
        roll.lost_ms = (rng.range(0, 2) > 0).then(|| at + rng.range(0, 900));
        roll.away_ms = (rng.range(0, 2) == 0).then(|| rng.range(0, at));
        let o = run(&case);
        assert!(
            o.conflicts.is_empty(),
            "seed {seed}: {:?} {:?}",
            o.conflicts,
            case.roll
        );
        if then != Some(Then::Crash) && missing(&case, &o) > 0 {
            let (roll, steps) = (case.roll, &o.steps);
            assert!(
                lost_leader_gap(&case, &o),
                "seed {seed}: {roll:?} {steps:?}"
            );
            lost.push((seed, gaps(&case, &o)));
        }
    }
    assert!(lost.len() <= 1, "{lost:?}");
}

// A witness 5 ms away each way answers later than w, but in time for every
// tick's bound: the roll passes the departure gate and no tick is missing
// while one engine is alone with it. At 8 ms one way no engine can place its
// clock within g, so an engine alone would withhold: no engine leaves.
#[test]
fn a_roll_beside_a_far_witness_misses_no_tick_or_does_not_start() {
    for seed in runs(0..24, &[0, 1]) {
        for tau in [10 * MS, 20 * MS, 40 * MS] {
            let mut case = rolling(seed, (2, true), tau, None);
            case.offsets = vec![0; case.offsets.len()];
            case.far = Some((2, 5 * MS, 5 * MS));
            let o = run(&case);
            assert!(o.conflicts.is_empty(), "seed {seed}: {o:?}");
            assert_rolled(&case, &o);
            assert_eq!(missing(&case, &o), 0, "seed {seed}: {o:?}");

            case.far = Some((2, 8 * MS, 0));
            let o = run(&case);
            assert!(o.conflicts.is_empty(), "seed {seed}: {o:?}");
            assert_eq!(o.gone_at_once, 0, "seed {seed}: {o:?}");
            assert_eq!(missing(&case, &o), 0, "seed {seed}: {o:?}");
        }
    }
}

// At 120/1 without a margin the tick's bound comes before the clock guard: 2
// ms away each way the roll misses no tick, and from 2.5 ms on an engine
// alone with the witness would miss some, so no engine leaves, though single
// echoes still come in time.
#[test]
fn a_roll_at_short_ticks_does_not_start_beside_a_witness_past_the_bound() {
    for seed in runs(0..24, &[0, 1, 2, 3]) {
        let mut case = rolling(seed, (2, true), 10 * MS, None);
        case.rate = Rate::new(120, 1).unwrap();
        case.timing.m = 0;
        case.timing.d = case.tau() - case.timing.w;
        case.lead_ticks = case.timing.lead_min().div_ceil(case.tau()) + 1;
        case.offsets = vec![0; case.offsets.len()];
        case.far = Some((2, 2 * MS, 2 * MS));
        let o = run(&case);
        assert!(o.conflicts.is_empty(), "seed {seed}: {o:?}");
        assert_rolled(&case, &o);
        assert_eq!(missing(&case, &o), 0, "seed {seed}: {o:?}");

        for (sends, hears) in [(2_500, 2_500), (3_000, 3_000), (0, 5_400)] {
            case.far = Some((2, sends * MS / 1_000, hears * MS / 1_000));
            let o = run(&case);
            assert!(o.conflicts.is_empty(), "seed {seed}: {o:?}");
            assert_eq!(o.gone_at_once, 0, "seed {seed}: {sends} {hears} {o:?}");
            assert_eq!(missing(&case, &o), 0, "seed {seed}: {o:?}");
        }
    }
}

/// Runs `change` on sets of five and seven engines at 50 fps and at 1 ms
/// audio, without and with state kept, and has `check` look at each run and
/// whether it keeps state. The output starts within 100 ms, no tick has two
/// contents and `out` engines, with state kept and without, are off the air
/// at the end.
fn five_and_seven(
    out: [usize; 2],
    change: impl Fn(&mut Case),
    check: impl Fn(&Case, &Outcome, bool, &str),
) {
    let all = [5, 7].into_iter().flat_map(|n| {
        let of = move |tau| [(n, tau, false), (n, tau, true)];
        [1, 20].into_iter().flat_map(of)
    });
    for (n, tau, state) in runs(all, &[(5, 1, false), (7, 1, true), (7, 20, false)]) {
        for seed in runs(0..3, &[0]) {
            let block = (tau == 1).then_some(48);
            let mut case = rolling(seed, (n, false), tau * MS, block);
            case.run_ms = 1_500 + 1_200 * n as u64;
            if state {
                // A late command diverges its voter, by another rule.
                case.every = 1_000_000 * MS;
                case.class3 = Some(Class3 {
                    core: true,
                    prepared: 30 * MS,
                    speed: (3, 1),
                    history: 1_000 * MS,
                    snapshots: None,
                });
                case.input = Some(Input {
                    block,
                    ..Input::default()
                });
            }
            change(&mut case);
            let o = run(&case);
            let what = format!("{n} engines, {tau} ms, state {state}, seed {seed}");
            assert!(o.conflicts.is_empty(), "{what}: {:?}", o.conflicts.first());
            let first = *o.committers.keys().next().unwrap();
            assert!(first * tau <= 100, "{what}: first tick {first}");
            let last = o.committers[&((case.run_ms - 200) / tau)].len();
            assert_eq!(last, n - out[usize::from(state)], "{what}: at the end");
            check(&case, &o, state, &what);
        }
    }
}

/// No roll; from 1000 ms on the last `count` engines stop, and start again
/// on their stores 300 ms later.
fn stop_last(case: &mut Case, count: usize) {
    // Never reached: with a roll the real leader names and judges.
    case.roll.as_mut().unwrap().at_ms = 1_000_000;
    case.run_ms = 5_000;
    let stop = |voter| Stop {
        voter,
        at_ms: 1_000,
        back: Some(Back::Store(300)),
    };
    case.stops = (case.voters - count..case.voters).map(stop).collect();
}

// The same version again: the replacements take the state of the others.
#[test]
fn five_and_seven_engines_restart_one_by_one_without_a_gap() {
    five_and_seven(
        [0, 0],
        |case| case.roll.as_mut().unwrap().keeps = true,
        |case, o, _, what| {
            assert_whole(case, o, 1, what);
            assert_rolled(case, o);
        },
    );
}

// With state kept, the first engine of the new key finds no state to take.
// The update stops at it, and the others stay on air under the old key.
#[test]
fn five_and_seven_engines_update_without_a_gap() {
    five_and_seven(
        [0, 1],
        |_| {},
        |case, o, state, what| {
            assert_whole(case, o, if state { 1 } else { 2 }, what);
            if state {
                assert_eq!(o.joined_ms.iter().flatten().count(), 1, "{what}");
            } else {
                assert_eq!(passed(o), [2], "{what}");
                assert_rolled(case, o);
            }
        },
    );
}

// One engine more than the set can lose stops. Nothing is written until they
// are back, 350 ms later: 300 stopped and 50 to load what their stores hold.
// The output returns within 100 ms of that.
#[test]
fn five_and_seven_engines_come_back_after_a_lost_majority() {
    five_and_seven(
        [0, 0],
        |case| stop_last(case, case.voters / 2 + 1),
        |case, o, _, what| {
            let dark = missing(case, o) * case.tau() / MS;
            assert!((300..=450).contains(&dark), "{what}: dark for {dark} ms");
            assert_eq!(gaps(case, o).len(), 1, "{what}: {:?}", gaps(case, o));
            assert!(o.resets.is_empty(), "{what}: {:?}", o.resets);
        },
    );
}

// One engine neither sends nor hears anything, log included, for 1 s, in
// which another stops and starts again. A majority is left all the time.
#[test]
fn five_and_seven_engines_write_on_with_one_cut_off_and_one_restarting() {
    five_and_seven(
        [0, 0],
        |case| {
            stop_last(case, 1);
            let cut = |part| Stall {
                voter: 1,
                part,
                at_ms: 900,
                len: 1_000 * MS,
            };
            case.stalls = [Part::Contact, Part::Control].map(cut).to_vec();
        },
        |case, o, _, what| assert_eq!(missing(case, o), 0, "{what}: {:?}", gaps(case, o)),
    );
}
