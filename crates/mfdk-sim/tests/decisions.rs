//! The leader decides what a voter holds unresolved, while other voters
//! lack the entry, its decision or both. No two engine voters commit one
//! tick with different content.

use mfdk_replica::baseline::INFLIGHT;
use mfdk_replica::contact::{Held, Timing};
use mfdk_replica::depart::Class;
use mfdk_sim::{
    Cancel, Case, Class3, Cut, Depart, Elect, Input, Install, MS, Name, Outage, Outcome, Part,
    Raise, Rng, Stall, run,
};
use mfdk_time::Rate;

fn safe(case: &Case) -> Outcome {
    let o = run(case);
    assert!(o.conflicts.is_empty(), "{case:?}: {o:?}");
    o
}

fn stall(voter: usize, part: Part, at_ms: u64, ms: u64) -> Stall {
    Stall {
        voter,
        part,
        at_ms,
        len: ms * MS,
    }
}

fn cut(from: usize, to: usize, at_ms: u64, ms: u64) -> Cut {
    Cut {
        from,
        to,
        at_ms,
        len: ms * MS,
    }
}

// 0 stamps an entry 25 ms ahead of 2000 ms. 2's log stalls from just
// before, and the reports to 2 are lost for a while. 1 commits the entry
// past its deadline, so 0 decides it at once. 2, which hears its peers again
// in time to pass the fence, is still listed the entry.
#[test]
fn a_voter_that_missed_an_entry_and_its_decision_withholds() {
    for lost in [8, 10, 14, 20, 50] {
        for seed in 0..4 {
            let mut case = Case::new(seed);
            case.offsets = vec![0; 3];
            case.every = 10_000 * MS;
            case.stamps = vec![(1_975, 2_000)];
            case.stalls = vec![
                stall(2, Part::Control, 1_974, 200),
                stall(1, Part::Commit, 1_974, 8),
            ];
            case.cuts = [0, 1].map(|from| cut(from, 2, 1_974, lost)).to_vec();
            case.run_ms = 2_300;
            let o = safe(&case);
            assert_eq!(o.decisions, 1, "{o:?}");
            let held: Vec<_> = o.explicit.iter().map(|v| v[0]).collect();
            use Held::{InTime, Unresolved};
            assert_eq!(held, [Some(InTime), Some(Unresolved), Some(Unresolved)]);
        }
    }
}

// An entry for 1400 ms commits on 0 and 1 while 2 takes no append and hears
// nobody. 1 then installs a snapshot that covers the entry, and 2 hears 1
// alone from 1200 ms on. 1 cannot list the entry, so it says that entries
// are left out, and 2 commits no tick.
#[test]
fn a_voter_that_hears_only_one_with_a_newer_snapshot_withholds() {
    for seed in 0..4 {
        let mut case = Case::new(seed);
        case.every = 10_000 * MS;
        case.stamps = vec![(1_000, 1_400)];
        case.stalls = vec![stall(2, Part::Control, 990, 2_000)];
        case.cuts = vec![
            cut(0, 2, 990, 2_000),
            cut(2, 0, 990, 2_000),
            cut(1, 2, 990, 210),
            cut(2, 1, 990, 210),
        ];
        case.install = Some(Install {
            voter: 1,
            at_ms: 1_100,
            len: 40 * MS,
            donor: None,
        });
        case.run_ms = 1_600;
        let o = safe(&case);
        assert!(o.last_ms[2].unwrap() < 1_000, "{o:?}");
        assert!(o.last_ms[..2].iter().all(|l| l.unwrap() > 1_500), "{o:?}");
    }
}

/// Three voters with exact clocks at `rate` and nothing stamped but what a
/// test adds.
fn quiet(seed: u64, rate: (i64, i64)) -> Case {
    let mut case = Case::new(seed);
    case.rate = Rate::new(rate.0, rate.1).unwrap();
    let ticks = |ms: u64| (ms * MS).div_ceil(case.tau());
    (case.lead_ticks, case.extra_ticks) = (ticks(60), ticks(40));
    case.offsets = vec![0; 3];
    case.every = 10_000 * MS;
    case.resync_ms = Some(300);
    case.run_ms = 2_000;
    case
}

/// The appends to 1 and 2 stall for `ms` from 924 ms on, so what the leader
/// stamps from 925 ms on commits late.
fn commit_late(case: &mut Case, ms: u64) {
    case.stalls = [1, 2].map(|v| stall(v, Part::Control, 924, ms)).to_vec();
}

/// No two voters differ, none diverges, and the set misses no more than
/// the ticks that start within `ms`.
fn on_air(case: &Case, ms: u64) -> Outcome {
    let o = safe(case);
    assert_eq!((o.diverged, o.all_diverged), (0, false), "{case:?}: {o:?}");
    let most = ms + 2 * case.tau() / MS + 1;
    assert!(o.gap_ms <= most, "{} > {most}: {case:?}: {o:?}", o.gap_ms);
    o
}

const RATES: [(i64, i64); 4] = [(25, 1), (50, 1), (60_000, 1_001), (1_000, 1)];

// A cancel stamped at 925 ms for 960 commits at about 951, past its
// deadline, on every engine. Its target applies soon after: a decision that
// moved or dropped the cancel would free it for a tick every engine has
// read without it. The cancel stands, so no engine diverges and no tick
// past the commit is missed.
#[test]
fn a_late_cancel_close_before_its_target_diverges_no_engine() {
    for (rate, target) in RATES
        .iter()
        .flat_map(|r| [965, 980, 1_000, 1_040].map(|t| (*r, t)))
    {
        for seed in 0..8 {
            let mut case = quiet(seed, rate);
            (case.witness, case.refuse_late) = (seed & 1 != 0, seed & 2 != 0);
            case.stamps = vec![(890, target)];
            case.cancels = vec![Cancel {
                at_ms: 925,
                of: 0,
                apply_ms: 960,
            }];
            commit_late(&mut case, 27);
            let o = on_air(&case, 40);
            assert!(o.decisions > 0, "{o:?}");
        }
    }
}

// The cancel commits at about 963 ms, after every engine read the tick its
// target applies in, and an entry stamped since has E past the cancel. The
// decision drops the cancel alone.
#[test]
fn a_cancel_committed_after_its_target_applied_diverges_no_engine() {
    for (rate, target) in [(50, 970), (50, 980), (25, 980), (1_000, 970)] {
        for seed in 0..8 {
            let mut case = quiet(seed, (rate, 1));
            (case.witness, case.refuse_late) = (seed & 1 != 0, seed & 2 != 0);
            case.stamps = vec![(890, target), (962, 1_200), (963, 1_200), (964, 1_200)];
            case.cancels = vec![Cancel {
                at_ms: 925,
                of: 0,
                apply_ms: 960,
            }];
            commit_late(&mut case, 39);
            let o = on_air(&case, 60);
            assert!(o.decisions > 0, "{o:?}");
        }
    }
}

// Two cancels of one target: the first commits late and the second in
// time, which takes the target out on every engine.
#[test]
fn a_late_cancel_beside_one_in_time_diverges_no_engine() {
    for (rate, next) in RATES.iter().flat_map(|r| [961, 962].map(|t| (*r, t))) {
        for seed in 0..8 {
            let mut case = quiet(seed, rate);
            case.stamps = vec![(890, 1_000), (next, 1_200)];
            case.cancels = [(925, 960), (930, 980)]
                .map(|(at_ms, apply_ms)| Cancel {
                    at_ms,
                    of: 0,
                    apply_ms,
                })
                .to_vec();
            commit_late(&mut case, 27);
            let o = on_air(&case, 40);
            assert!(o.decisions > 0, "{o:?}");
        }
    }
}

// A command and its cancel both commit late, on links slow enough that a
// tick is read between the commits of two decisions. The cancel takes the
// command out before a decision could restamp it.
#[test]
fn a_late_command_and_its_late_cancel_diverge_no_engine() {
    for (stalled, apply_ms) in [(80, 966), (80, 974), (84, 970), (84, 978)] {
        for seed in 0..8 {
            let mut case = quiet(seed, (1_000, 1));
            case.delay = (MS, 2 * MS);
            case.stamps = vec![(925, 984)];
            case.cancels = vec![Cancel {
                at_ms: 926,
                of: 0,
                apply_ms,
            }];
            commit_late(&mut case, stalled);
            let o = on_air(&case, 100);
            assert!(o.decisions > 0, "{o:?}");
        }
    }
}

/// A run at one of four tick rates with stalls, lost reports, slow links,
/// commands scheduled and cancelled close to their apply points, a change
/// of w or g, and in part a leader change, to an engine or the witness.
fn random(seed: u64) -> Case {
    let mut r = Rng::new(seed ^ 0xdec1de);
    let mut case = Case::new(seed);
    let rates = [(25, 1), (50, 1), (60_000, 1_001), (1_000, 1)];
    let (n, d) = rates[seed as usize % rates.len()];
    case.rate = Rate::new(n, d).unwrap();
    // The lead the set needs, w + 2g + M and the commit, and a little more.
    let ticks = |ms: u64| (ms * MS).div_ceil(case.tau());
    (case.lead_ticks, case.extra_ticks) = (ticks(40), ticks(40));
    case.run_ms = 4_500;
    case.every = r.range(5, 60) * MS;
    case.delay = (100_000, r.range(1, 12) * MS);
    case.witness = r.range(0, 1) == 1;
    case.refuse_late = r.range(0, 1) == 1;
    case.resync_ms = Some(300);
    let parts = [Part::Contact, Part::Control, Part::Commit, Part::Process];
    for _ in 0..r.range(1, 4) {
        let part = parts[r.range(0, 3) as usize];
        let (at, len) = (r.range(200, 900), r.range(4, 120));
        case.stalls
            .push(stall(r.range(0, 2) as usize, part, at, len));
    }
    for _ in 0..r.range(0, 3) {
        let from = r.range(0, 2) as usize;
        let to = (from + r.range(1, 2) as usize) % 3;
        case.cuts
            .push(cut(from, to, r.range(200, 900), r.range(4, 120)));
    }
    // In half the runs the state shows in the output only late, as that of a
    // function whose output does not depend on all of it.
    case.hidden_ms = 3_500 * (seed >> 2 & 1);
    for of in 0..6 {
        let at = 200 + of as u64 * 120 + r.range(0, 60);
        let apply = at + r.range(30, 90);
        case.stamps.push((at, apply));
        case.cancels.push(Cancel {
            at_ms: at + r.range(1, 60),
            of,
            apply_ms: apply - r.range(0, 25),
        });
    }
    if r.range(0, 1) == 1 {
        let to = match r.range(0, 2) {
            0 => Timing {
                w: 12 * MS,
                ..case.timing
            },
            1 => Timing {
                w: 5 * MS,
                ..case.timing
            },
            _ => Timing {
                g: 8 * MS,
                ..case.timing
            },
        };
        let at_ms = r.range(300, 900);
        case.raises = vec![Raise { at_ms, to }];
    }
    if r.range(0, 2) == 0 {
        let first = r.range(1, 2) as usize;
        case.elect = Some(Elect {
            at_ms: r.range(300, 900),
            voters: vec![first, 3 - first, 0],
        });
    }
    case
}

/// [`random`], with an engine's reducer stalled around the deadline of a
/// command nothing cancels, so it reads the command's first ticks late. In half
/// the runs the function faults on the command at another engine. In the others
/// that engine's log learns it just past the deadline, the third's long after,
/// and the leader, which applies it, falls silent.
fn late_reads(seed: u64) -> Case {
    let mut r = Rng::new(seed ^ 0x5ead);
    let mut case = random(seed);
    let faults = r.range(0, 1) == 1;
    let of = if faults { 0 } else { r.range(0, 5) as usize };
    let (at, apply) = case.stamps[of];
    case.cancels.retain(|c| c.of != of);
    let deadline = apply - case.timing.guard() / MS;
    let late = r.range(1, 2) as usize;
    if faults {
        case.faults = Some(0);
        let len = r.range(40, 90);
        case.stalls.push(stall(late, Part::Read, deadline - 5, len));
        return case;
    }
    let len = r.range(4, 40);
    case.stalls.push(stall(late, Part::Read, deadline - 2, len));
    let len = deadline + r.range(1, 8) - at;
    case.stalls.push(stall(late, Part::Commit, at, len));
    case.stalls.push(stall(3 - late, Part::Commit, at, 250));
    let from = deadline + r.range(3, 10);
    case.stalls.push(stall(0, Part::Process, from, 120));
    case
}

/// The longest a run of [`random`] may commit nothing, in ms. Its faults
/// lie between 200 and 1020 ms. A naming whose baseline withdraws or
/// diverges again before it applies is known lost only [`INFLIGHT`] later,
/// so two of them are let pass.
const LONGEST: u64 = 820 + 2 * INFLIGHT / MS;

/// No run splits a tick, and every run stays on air: an engine whose
/// timeline a decision contradicted computes it again from its log, so no
/// set stays dark where decisions hit every engine. `also` adds to each
/// case of [`random`].
fn randoms(seeds: std::ops::Range<u64>, also: fn(&mut Case)) {
    // What the runs reached: decisions, those of an elected leader among
    // them, divergences, and a witness that led.
    let (mut decisions, mut later, mut diverged, mut witness) = (0, 0, 0, 0);
    let (mut split, mut dark, mut gaps) = (vec![], vec![], vec![]);
    let mut recomputed = 0;
    for seed in seeds {
        let mut case = random(seed);
        also(&mut case);
        let o = run(&case);
        // A witness that leads decides nothing here, so an engine withholds
        // for what it holds unresolved until the end.
        let led = case.witness && o.leader == 2;
        if o.all_diverged || o.gap_ms > LONGEST && !led {
            println!(
                "seed {seed}: gap {} all diverged {}",
                o.gap_ms, o.all_diverged
            );
            dark.push(seed);
        }
        gaps.push(if led { 0 } else { o.gap_ms });
        if !o.conflicts.is_empty() {
            println!("seed {seed}: {:?} in {case:?}", o.conflicts);
            split.push(seed);
        }
        decisions += o.decisions;
        later += o.decisions_elected;
        diverged += o.diverged;
        recomputed += o.recomputed;
        witness += u64::from(led);
    }
    println!(
        "{} split; {decisions} {later} {diverged} {witness}",
        split.len()
    );
    gaps.sort_unstable();
    println!(
        "recomputed {recomputed}, dark {dark:?}, gaps {:?}",
        gaps.iter().rev().take(12).collect::<Vec<_>>()
    );
    assert!(split.is_empty(), "seeds {split:?} split");
    assert!(dark.is_empty(), "seeds {dark:?} went off air");
    assert!(recomputed > 0 && decisions > 0 && later > 0 && diverged > 0 && witness > 0);
}

// Every engine that carries state withheld a bad tick and is in shadow
// beside a peer that committed, so only a naming its first engine learns in
// time ends the silence. The first learns one of the usual lead late, time
// and again: a later one waits longer.
#[test]
fn a_set_all_in_shadow_is_back_on_air_after_a_naming() {
    let mut case = random(1_751);
    case.class3 = Some(mfdk_sim::Class3 {
        core: true,
        prepared: 30 * MS,
        speed: (3, 1),
        history: 1_000 * MS,
        snapshots: None,
    });
    let o = run(&case);
    assert!(o.conflicts.is_empty(), "{:?}", o.conflicts);
    assert!(o.gap_ms <= LONGEST, "dark for {} ms", o.gap_ms);
}

// The input stops, and its last grain reaches only some engines, so every
// state is in doubt. As a naming applies, another engine commits by its rank:
// word of it is under way, or the engine named first holds that tick still.
// The third resumes on that commit, and the one named first stays out.
#[test]
fn an_engine_named_first_waits_for_word_of_a_commit_under_way() {
    for (seed, from, until, reached) in [
        (7_102_995, 225, 227, vec![1, 2]),
        (7_100_038, 13, 14, vec![1, 2]),
    ] {
        let mut case = random(seed);
        case.class3 = Some(mfdk_sim::Class3 {
            core: true,
            prepared: 30 * MS,
            speed: (3, 1),
            history: 1_000 * MS,
            snapshots: None,
        });
        case.outage = Some(Outage {
            from,
            until,
            reached,
        });
        let o = run(&case);
        let first = o.conflicts.first();
        assert!(o.conflicts.is_empty(), "seed {seed}: {first:?}");
    }
}

// A leader holds commands back past their apply point, and its snapshot is
// installed before it decides them: they stand, since another engine applied
// them. The installed voter lacks them as the leader does and withholds;
// what it lacks shows in its output only late.
#[test]
fn a_snapshot_of_a_leader_that_holds_a_command_back_splits_no_tick() {
    let mut case = random(10_173);
    case.hidden_ms = 3_500;
    safe(&case);
}

// One command commits late on every engine, and the decision that restamps
// it commits past the new apply point on the leader and on 2. 2 installs
// the leader's snapshot within 2 ms of that commit, while commands
// for later ticks are pending; what it lacks shows in its output only late.
#[test]
fn a_snapshot_taken_right_after_a_late_restamp_splits_no_tick() {
    let mut decisions = 0;
    for from in [1_994, 2_003] {
        for (end, after) in [(2_170, 0), (2_170, 1), (2_210, 1), (2_210, 2)] {
            for seed in 0..2 {
                let mut case = quiet(seed, (50, 1));
                case.stamps = vec![
                    (1_900, 2_180),
                    (1_902, 2_200),
                    (1_904, 2_220),
                    (1_906, 2_240),
                    (1_990, 2_000),
                ];
                case.stalls = vec![
                    stall(0, Part::Commit, from, end - from),
                    stall(2, Part::Commit, from, end + 40 - from),
                ];
                case.install = Some(Install {
                    voter: 2,
                    at_ms: end + after,
                    len: 0,
                    donor: None,
                });
                case.hidden_ms = 3_500;
                case.run_ms = 4_500;
                decisions += safe(&case).decisions;
            }
        }
    }
    assert!(decisions > 0);
}

// 1 holds a command back past another. It stands, so 1 diverges, and at
// 858 ms, the leader by then, installs 0's snapshot. 2 installs 1's within
// 4 ms, and a naming ends its shadow at once. 1's clock is 5 ms ahead of 2's:
// it had read up to 5 ticks past those 2 withholds, before its own install.
// 2 commits none of them with that content.
#[test]
fn a_snapshot_of_a_voter_that_just_installed_one_splits_no_tick() {
    for (seed, at_ms) in (0..3).flat_map(|s| (859..863).map(move |at| (s, at))) {
        let mut case = quiet(seed, (1_000, 1));
        case.offsets = vec![-5 * MS as i64, 5 * MS as i64, 0];
        case.stamps = vec![(480, 545), (500, 540)];
        case.stalls = vec![stall(1, Part::Commit, 498, 60)];
        case.elect = Some(Elect {
            at_ms: 700,
            voters: vec![1, 2, 0],
        });
        case.name = Some(Name {
            at_ms: 800,
            first: 2,
        });
        case.install = Some(Install {
            voter: 2,
            at_ms,
            len: 0,
            donor: None,
        });
        case.run_ms = 1_100;
        let o = safe(&case);
        assert!(o.diverged == 1 && o.after_install > 0, "{o:?}");
    }
}

/// Each engine recomputes from a snapshot it took on the way.
fn snapshots(case: &mut Case) {
    case.snapshot_every = Some(16);
}

/// The function keeps signal state, and the input has a gap amid the
/// faults whose last grain reached some engines alone.
fn signal_state(case: &mut Case) {
    let mut r = Rng::new(case.seed ^ 0x6a9);
    let from = (r.range(200, 900) * MS).div_ceil(case.tau());
    case.outage = Some(Outage {
        from,
        until: from + r.range(1, 3),
        reached: (0..3).filter(|_| r.range(0, 1) == 1).collect(),
    });
    case.class3 = Some(Class3 {
        core: true,
        prepared: 30 * MS,
        speed: (3, 1),
        history: 1_000 * MS,
        snapshots: None,
    });
}

/// An update replaces one engine amid the faults.
fn update(case: &mut Case) {
    let mut r = Rng::new(case.seed ^ 0x0bda7e);
    case.departs = vec![Depart {
        voter: r.range(0, 1) as usize,
        at_ms: r.range(200, 900),
        class: Class::Roll,
    }];
    case.replace_ms = Some(100);
}

/// One voter halts amid the faults, until a command applies.
fn one_halts(case: &mut Case) {
    let mut r = Rng::new(case.seed ^ 0x4a17);
    case.halts_ms = Some(r.range(200, 900));
    case.halts_alone = Some(r.range(0, 2) as usize);
}

/// The halted voter carries a state, so it lacks the ticks of its halt.
fn one_halts_with_state(case: &mut Case) {
    signal_state(case);
    one_halts(case);
}

/// Every voter halts amid the faults, each until a command applies or the
/// leader voids those its fault falls on.
fn all_halt(case: &mut Case) {
    one_halts(case);
    case.halts_alone = None;
}

#[test]
fn random_faults_beside_a_halted_voter_never_split_a_tick() {
    randoms(0..60, one_halts);
    randoms(0..60, one_halts_with_state);
}

#[test]
fn random_faults_where_every_voter_halts_never_split_a_tick() {
    randoms(0..60, all_halt);
}

/// The fault falls on a command the leader then voids: the halted voter goes
/// on from the state before it.
#[test]
fn a_voter_halted_on_a_voided_command_splits_no_tick() {
    for seed in [
        1_245, 1_257, 1_626, 1_638, 2_143, 2_656, 2_700, 3_116, 3_304, 3_752, 910_090, 910_233,
        910_396, 910_606, 911_276, 911_362, 911_589, 911_728, 911_746, 912_084, 912_636, 912_702,
        912_945,
    ] {
        let mut case = random(seed);
        one_halts(&mut case);
        safe(&case);
    }
}

/// The voter the update replaces won the election just before it left. The
/// others elect another, whose verdict ends the halt of the one that stayed.
#[test]
fn a_voter_halted_after_the_leader_was_replaced_comes_back() {
    let mut case = random(932_006);
    update(&mut case);
    one_halts(&mut case);
    let o = safe(&case);
    assert!(o.departed_ms[1].is_some() && o.leader != 1, "{o:?}");
    assert!(o.gap_ms <= LONGEST, "{o:?}");
}

#[test]
#[ignore = "takes minutes"]
fn many_random_faults_beside_a_halted_voter_never_split_a_tick() {
    randoms(910_000..913_000, one_halts);
    randoms(940_000..943_000, one_halts);
}

#[test]
#[ignore = "takes minutes"]
fn many_random_faults_where_every_voter_halts_never_split_a_tick() {
    randoms(1_000..4_000, all_halt);
}

#[test]
#[ignore = "takes minutes"]
fn many_random_faults_beside_a_halted_voter_with_snapshots_never_split_a_tick() {
    randoms(920_000..923_000, |case| {
        snapshots(case);
        one_halts(case);
    });
}

#[test]
#[ignore = "takes minutes"]
fn many_random_faults_beside_a_halted_voter_during_an_update_never_split_a_tick() {
    randoms(930_000..933_000, |case| {
        update(case);
        one_halts(case);
    });
}

#[test]
fn random_faults_never_split_a_tick() {
    randoms(0..60, |_| ());
}

#[test]
fn random_faults_over_stored_snapshots_never_split_a_tick() {
    randoms(0..60, snapshots);
}

#[test]
fn random_faults_beside_signal_state_never_split_a_tick() {
    randoms(0..60, signal_state);
}

// 1 holds a command back past another. It stands, so 1 diverges and joins
// again with 0's state. Its clock is apart from 0's, so the ticks it read
// before end elsewhere than 0's, and none of them may enter the state it
// takes. No output is hashed, so nothing would compare that state. The
// random faults above run hashed alone: without a hash a read missed or a
// memory reset during a join can split a tick, as docs/concepts/limits.md says.
#[test]
fn an_unhashed_engine_that_joins_again_splits_no_tick() {
    for rate in RATES {
        for ahead in [-5, 0, 5] {
            for seed in 0..4 {
                let mut case = quiet(seed, rate);
                signal_state(&mut case);
                (case.outage, case.unhashed) = (None, true);
                case.offsets = vec![0, ahead * MS as i64, 0];
                case.stamps = vec![(480, 545), (500, 540)];
                case.stalls = vec![stall(1, Part::Commit, 498, 60)];
                let o = safe(&case);
                assert!(o.diverged > 0 && o.handoffs > 0, "{case:?}: {o:?}");
            }
        }
    }
}

#[test]
fn random_faults_during_an_update_never_split_a_tick() {
    randoms(0..60, update);
}

#[test]
#[ignore = "takes minutes"]
fn many_random_faults_never_split_a_tick() {
    for also in [
        |_: &mut Case| (),
        snapshots,
        signal_state,
        update,
        one_halts,
        one_halts_with_state,
    ] {
        randoms(1_000..4_000, also);
    }
}

/// Splits alone: a fault here can silence the set until the run ends.
#[test]
fn random_late_reads_never_split_a_tick() {
    for seed in 0..60 {
        safe(&late_reads(seed));
    }
}

#[test]
#[ignore = "takes minutes"]
fn many_random_late_reads_never_split_a_tick() {
    for seed in 1_000..4_000 {
        safe(&late_reads(seed));
    }
}

/// A run with hashed audio pages of 48 to 960 samples a tick, or video, on
/// two engines and a witness or on three engines. Reads are missed on any
/// engine, and in part a grain goes bad under one, an engine stops, parts
/// stall and links are cut. A quarter of the functions are stateless.
fn misreads(seed: u64) -> Case {
    const BLOCKS: [(Option<u64>, i64); 7] = [
        (None, 50),
        (Some(48), 1_000),
        (Some(48), 1_000),
        (Some(128), 375),
        (Some(240), 200),
        (Some(441), 100),
        (Some(960), 50),
    ];
    let mut r = Rng::new(seed ^ 0x5eed);
    let mut case = quiet(seed, (1, 1));
    let engines = if r.range(0, 2) == 0 { 2 } else { 3 };
    case.witness = engines == 2;
    let g = case.timing.g;
    case.offsets = (0..3)
        .map(|_| r.range(0, g) as i64 - g as i64 / 2)
        .collect();
    let (block, hz) = BLOCKS[r.range(0, 6) as usize];
    case.rate = Rate::new(hz, 1).unwrap();
    case.lead_ticks = case.timing.lead_min().div_ceil(case.tau()) + 1;
    case.run_ms = 3_500;
    let mut input = Input {
        block,
        stateless: r.range(0, 3) == 0,
        ..Input::default()
    };
    if !input.stateless {
        signal_state(&mut case);
        case.outage = None;
    }
    let tau = case.tau();
    let place = |r: &mut Rng| {
        let engine = r.range(0, engines - 1) as usize;
        (engine, r.range(600, 2_200) * MS / tau)
    };
    for _ in 0..r.range(1, 5) {
        let (v, t) = place(&mut r);
        let ticks = r.range(1, 3);
        input.missed.extend((t..t + ticks).map(|t| (v, t)));
    }
    if r.range(0, 3) == 0 {
        input.suspect.push(place(&mut r));
    }
    if r.range(0, 7) == 0 {
        let (v, _) = place(&mut r);
        input.crashes.push((v, r.range(700, 2_300)));
    }
    case.input = Some(input);
    let parts = [Part::Process, Part::Decide, Part::Contact, Part::Clock];
    for _ in 0..r.range(0, 3) {
        let part = parts[r.range(0, 3) as usize];
        let (at, len) = (r.range(600, 2_200), r.range(5, 90));
        case.stalls
            .push(stall(r.range(0, 2) as usize, part, at, len));
    }
    if r.range(0, 3) == 0 {
        let from = r.range(0, 2) as usize;
        let to = (from + r.range(1, 2) as usize) % 3;
        case.cuts
            .push(cut(from, to, r.range(600, 2_200), r.range(5, 60)));
    }
    case
}

/// The first tick at which another engine is back beside the only one on air,
/// after 700 ms, and that one.
fn back_beside(case: &Case, o: &Outcome) -> Option<(usize, u64)> {
    let mut ticks = o.committers.range(700 * MS / case.tau()..);
    let mut last = ticks.next()?.1;
    ticks.find_map(|(&t, by)| match std::mem::replace(&mut last, by)[..] {
        [alone] if by.len() > 1 && by.contains(&alone) => Some((alone, t)),
        _ => None,
    })
}

/// Whether every tick `o` holds two contents for is the one case that
/// docs/concepts/limits.md names for a hashed output here, "State kept, and a
/// read missed at the wrong moment": the engine alone on air missed a read
/// up to 10 ms before another came back, and both wrote for 10 ms at most.
fn documented(case: &Case, o: &Outcome) -> bool {
    let input = case.input.as_ref().unwrap();
    let ticks = 10 * MS / case.tau();
    let alone = |v, t| o.committers.get(&t).is_some_and(|by| by[..] == [v]);
    let since = |&(v, m): &(usize, u64), t| alone(v, m) && (m + 1..=m + ticks).contains(&t);
    !input.stateless
        && o.conflicts.iter().all(|&(t, a, b)| {
            // The ticks in a row with two contents that this one is among.
            let split = |t| o.conflicts.iter().any(|c| c.0 == t);
            let first = (0..=t).rev().take_while(|&t| split(t)).last().unwrap();
            let read = |m: &&(usize, u64)| (m.0 == a || m.0 == b) && since(m, first);
            t - first < ticks && input.missed.iter().any(|m| read(&m))
        })
}

/// Each run of [`misreads`], and it once more with a read missed up to 7 ms
/// before an engine comes back, on the one alone on air until then. Returns
/// how many split a tick as [`documented`]; none splits one otherwise, nor
/// before that read was added.
fn random_misreads(seeds: std::ops::Range<u64>) -> u64 {
    let (mut split, mut known, mut aimed, mut stateless) = (vec![], 0, 0, 0);
    for seed in seeds {
        let mut case = misreads(seed);
        let mut o = run(&case);
        let again = back_beside(&case, &o);
        let clean = o.conflicts.is_empty();
        stateless += u64::from(case.input.as_ref().unwrap().stateless);
        for again in [again, None] {
            if !o.conflicts.is_empty() {
                if clean && documented(&case, &o) {
                    known += 1;
                } else {
                    println!("seed {seed}: {:?} in {case:?}", o.conflicts);
                    split.push(seed);
                }
            }
            let Some((v, back)) = again else { break };
            let before = Rng::new(seed).range(1, (7 * MS / case.tau()).max(1));
            case.input.as_mut().unwrap().missed.push((v, back - before));
            aimed += 1;
            o = run(&case);
        }
    }
    println!(
        "{} split; {known} as documented, {aimed} aimed, {stateless} stateless",
        split.len()
    );
    assert!(split.is_empty(), "seeds {split:?} split");
    assert!(aimed > 0 && stateless > 0);
    known
}

#[test]
fn random_faults_with_misreads_split_a_tick_only_as_documented() {
    random_misreads(0..60);
}

#[test]
#[ignore = "takes minutes"]
fn many_random_faults_with_misreads_split_a_tick_only_as_documented() {
    assert!(random_misreads(1_000..2_000) > 0, "the limit is gone");
}
