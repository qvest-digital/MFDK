//! Departures: a voter that leaves writes until its `Departure`'s apply
//! point, a departing leader hands over by silence, and the gate keeps
//! two rolls from taking the majority at once, a roll of every voter
//! included.

use mfdk_replica::depart::Class;
use mfdk_sim::{Case, Depart, MS, Outcome, Rng, run};

/// A case whose clocks are within g of each other. Two voters that stay
/// further apart than that may withhold once the third is gone. Their
/// replacements are given a clock too.
fn close(seed: u64) -> Case {
    let mut case = Case::new(seed);
    let g = case.timing.g;
    let mut rng = Rng::new(!seed);
    case.offsets = (0..2 * case.voters)
        .map(|_| rng.range(0, g) as i64 - g as i64 / 2)
        .collect();
    case
}

fn safe(case: &Case) -> Outcome {
    let o = run(case);
    assert!(o.conflicts.is_empty(), "{case:?}: {o:?}");
    o
}

fn depart(voter: usize, at_ms: u64, class: Class) -> Depart {
    Depart {
        voter,
        at_ms,
        class,
    }
}

// A follower rolls: it writes until A and nothing from A on, and the two
// others commit every tick through its departure.
#[test]
fn a_rolled_follower_writes_until_its_apply_point_and_the_others_carry_on() {
    for seed in 0..24 {
        let mut case = close(seed);
        case.departs = vec![depart(2, 500, Class::Roll)];
        let o = safe(&case);
        let a = o.departed_ms[2].expect("its departure committed");
        assert!((500..600).contains(&a), "seed {seed}: {o:?}");
        let last = o.last_ms[2].unwrap();
        assert!(last < a && last + 3 * 20 >= a, "seed {seed}: {o:?}");
        assert!(o.committed_by[..2].iter().all(|&n| n >= 95), "{o:?}");
    }
}

// The leader departs: it hands over by silence, one election makes the
// first engine that caught up lead, and that leader stamps the old one's
// departure, which it writes until. The output never stops.
#[test]
fn a_departing_leader_hands_over_by_silence_and_departs_under_the_next() {
    for seed in 0..4 {
        let mut case = Case::new(seed);
        case.offsets = vec![0, 2 * MS as i64, -2 * MS as i64];
        case.departs = vec![depart(0, 500, Class::Eviction)];
        let o = safe(&case);
        assert_eq!(o.elections, 1, "seed {seed}: {o:?}");
        assert_ne!(o.leader, 0);
        let a = o.departed_ms[0].expect("its departure committed");
        assert!(o.last_ms[0].unwrap() < a && a < 1_500, "seed {seed}: {o:?}");
        assert!(o.committed_by[1..].iter().all(|&n| n >= 95), "{o:?}");
    }
}

// Two followers roll at once, as Phase 1 of a Parallel roll deletes every
// old-revision pod that is not available. The gate passes the one it
// hears first, or the lower id if both at once; the other
// keeps voting and writing, so the leader keeps its majority. A leader
// without the gate lets both go and withholds from then on.
#[test]
fn the_gate_refuses_a_second_roll_that_would_lose_the_quorum() {
    for seed in 0..24 {
        let mut case = close(seed);
        case.departs = vec![depart(1, 500, Class::Roll), depart(2, 500, Class::Roll)];
        let o = safe(&case);
        let gone: Vec<_> = (1..3).filter(|&v| o.departed_ms[v].is_some()).collect();
        let [gone] = gone[..] else {
            panic!("seed {seed}: {o:?}");
        };
        let stays = 3 - gone;
        assert!(
            o.committed_by[0] >= 95 && o.committed_by[stays] >= 95,
            "{o:?}"
        );

        case.no_gate = true;
        let o = safe(&case);
        assert!(o.departed_ms[1].is_some() && o.departed_ms[2].is_some());
        assert_eq!(o.gone_at_once, 2, "seed {seed}: {o:?}");
        assert!(o.committed_by[0] < 50, "seed {seed}: {o:?}");
    }
}

// Every voter rolls at once, the leader among them, as Phase 1 of a
// Parallel roll deletes every old-revision pod that is not available.
// Without a successor the leader leads on and the gate passes another
// voter's roll before its own; the first replacement to join takes the
// leadership over, and the gate passes one roll at a time under it. Each
// replacement installs the state and commits the same content as the
// others, so the state survives the whole roll. A leader that appended
// nothing from SIGTERM on would grant no roll at all.
#[test]
fn a_roll_of_every_voter_departs_one_at_a_time_and_the_state_survives() {
    for seed in 0..4 {
        let mut case = close(seed);
        case.run_ms = 4_000;
        case.replace_ms = Some(200);
        case.departs = (0..3).map(|v| depart(v, 500, Class::Roll)).collect();
        let o = safe(&case);
        assert!(
            o.departed_ms[..3].iter().all(Option::is_some),
            "seed {seed}: {o:?}"
        );
        assert_eq!(o.gone_at_once, 1, "seed {seed}: {o:?}");
        assert!(o.departed_ms[0] > o.departed_ms[1], "seed {seed}: {o:?}");
        assert!(o.leader >= 3, "seed {seed}: {o:?}");
        assert_eq!(o.committed_by.len(), 6, "seed {seed}: {o:?}");
        for v in 3..6 {
            let last = o.last_ms[v].expect("the replacement commits");
            assert!(last + 100 >= case.run_ms, "seed {seed}: {o:?}");
        }
    }
}

// At 2 + W the witness and an engine roll at once, the witness heard first: it
// passes the gate first, and the engine once the witness's replacement joined. The
// leader commits every tick throughout.
#[test]
fn at_2_plus_w_the_witness_rolls_first_and_the_engine_after_its_replacement() {
    for seed in 0..4 {
        let mut case = Case::new(seed);
        case.witness = true;
        case.offsets = vec![0; 5];
        case.replace_ms = Some(200);
        case.departs = vec![depart(1, 510, Class::Roll), depart(2, 500, Class::Roll)];
        let o = safe(&case);
        let witness = o.departed_ms[2].expect("the witness departed");
        let engine = o.departed_ms[1].expect("the engine departed");
        let joined = o.joined_ms[3].expect("the witness's replacement joined");
        assert!(witness < joined && joined < engine, "seed {seed}: {o:?}");
        assert_eq!(o.gone_at_once, 1, "seed {seed}: {o:?}");
        assert!(o.committed_by[0] >= 95, "seed {seed}: {o:?}");
    }
}

// At 2 + W a drain evicts an engine as the witness rolls. The eviction
// takes no gate, and the witness waits at it until the engine's
// replacement joined: gone at once, they would leave the leader without a
// majority and the set without its state.
#[test]
fn at_2_plus_w_a_roll_waits_for_an_evicted_engines_replacement() {
    for (seed, witness_ms) in (0..4).flat_map(|seed| [500, 510, 520].map(|ms| (seed, ms))) {
        let mut case = Case::new(seed);
        case.witness = true;
        case.offsets = vec![0; 5];
        case.replace_ms = Some(200);
        case.departs = vec![
            depart(1, 500, Class::Eviction),
            depart(2, witness_ms, Class::Roll),
        ];
        let o = safe(&case);
        assert_eq!(o.gone_at_once, 1, "seed {seed}, {witness_ms} ms: {o:?}");
        assert!(o.departed_ms[1] < o.departed_ms[2], "seed {seed}: {o:?}");
        assert!(o.departed_ms[2].is_some(), "seed {seed}: {o:?}");
        assert!(o.committed_by[0] >= 95, "seed {seed}: {o:?}");
    }
}

// A drain evicts the leading engine of 2 + W as the other engine rolls,
// so neither can take the leadership over. The leader leads on until the
// other's replacement joined, which takes the leadership over: gone at
// once, the engines would take the state with them.
#[test]
fn at_2_plus_w_an_evicted_leader_waits_for_a_rolled_engines_replacement() {
    for (seed, roll_ms) in (0..4).flat_map(|seed| [490, 500, 600].map(|ms| (seed, ms))) {
        let mut case = Case::new(seed);
        case.witness = true;
        case.offsets = vec![0; 5];
        case.run_ms = 4_000;
        case.replace_ms = Some(200);
        case.departs = vec![
            depart(0, 500, Class::Eviction),
            depart(1, roll_ms, Class::Roll),
        ];
        let o = safe(&case);
        assert_eq!(o.gone_at_once, 1, "seed {seed}, {roll_ms} ms: {o:?}");
        let joined = o.joined_ms[3].expect("the rolled engine's replacement joined");
        assert!(o.departed_ms[1] < Some(joined), "seed {seed}: {o:?}");
        assert!(o.departed_ms[0] > Some(joined), "seed {seed}: {o:?}");
    }
}
