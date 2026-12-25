//! From the moment the leader accepts an immediate command to the first
//! commit of a tick that shows it, and the ticks a contact stall costs,
//! with every command stamped through the leader's own write path.

use mfdk_describe::declare::Rational;
use mfdk_describe::descriptor::CONTACT_WINDOW_NS;
use mfdk_describe::timing::{GUARD_NS, Latency};
use mfdk_replica::observe::{Requirement, derive};
use mfdk_sim::{Case, MS, Outcome, Part, Rng, Stall, run};
use mfdk_time::Rate;

/// How long after its due time a tick is computed, at most.
const COMPUTE: u64 = 2 * MS;

/// The margin behind a replicated 50/1 video upstream at the defaults,
/// merged by first arrival or in order.
fn margin(ordered: bool) -> u64 {
    let video = Latency {
        rate: Rational::new(50, 1),
        block: 1,
        depth: 1,
        compute: COMPUTE,
        guard: GUARD_NS,
        discrete: true,
    };
    video.upstream_margin(ordered)
}

/// Five seconds with a press every 20 to 80 ms, the clocks within 1 ms.
fn case(seed: u64, rate: (i64, i64), voters: usize, m: u64) -> Case {
    let mut r = Rng::new(seed ^ 0x1a7);
    let mut c = Case::new(seed);
    c.voters = voters;
    c.rate = Rate::new(rate.0, rate.1).unwrap();
    let need = Requirement {
        w: CONTACT_WINDOW_NS as u64,
        g: GUARD_NS,
        m,
    };
    // Ticks of 1 ms are audio blocks, whose hold is not cut to a tick.
    c.timing = derive(need, c.tau(), rate.0 != 1_000).unwrap();
    c.compute = (c.tau() / 2).min(COMPUTE);
    c.offsets = (0..voters)
        .map(|_| r.range(0, 2 * MS) as i64 - MS as i64)
        .collect();
    // The one entry the run itself stamps, at its start, is in time.
    c.lead_ticks = (c.timing.lead_min() + 2 * c.timing.g).div_ceil(c.tau()) + 1;
    c.every = 1_000_000 * MS;
    c.run_ms = 5_000;
    let mut at = 200 * MS;
    while at < 4_500 * MS {
        c.presses.push(at);
        at += r.range(20 * MS, 80 * MS);
    }
    c
}

/// `c` with every clock within `off` of true time, checked by the contact
/// core's own rule: the leader furthest behind, one engine furthest ahead,
/// the others between.
fn spread(c: &mut Case, off: i64) {
    c.offsets = vec![0; c.voters];
    c.offsets[0] = -off;
    c.offsets[1] = off;
}

/// The share of engine ticks from 0.2 to 4.8 s that were not committed.
fn withheld(c: &Case, o: &Outcome) -> f64 {
    let ticks = 200 * MS / c.tau()..4_800 * MS / c.tau();
    let engines = c.voters - usize::from(c.witness);
    let all = (ticks.end - ticks.start) * engines as u64;
    let by = |i: u64| o.committers.get(&i).map_or(0, |v| v.len());
    1. - ticks.map(by).sum::<usize>() as f64 / all as f64
}

// A press waits for the lead from the end of the tick due now, half a tick
// on average and one at most for the grid, and one tick for the tick that
// shows it to end; that tick commits M and its compute time later. M is the
// one behind an upstream merged by first arrival, and in order.
#[test]
fn a_command_shows_within_the_least_lead_and_two_ticks() {
    for rate in [(25, 1), (50, 1), (60_000, 1_001), (1_000, 1)] {
        for (voters, m) in [(3, margin(false)), (5, margin(false)), (3, margin(true))] {
            let mut took = vec![];
            let (mut bound, mut half) = (0, 0);
            for seed in 0..8 {
                let c = case(seed, rate, voters, m);
                let o = run(&c);
                assert!(o.conflicts.is_empty(), "{rate:?}/{voters}/{seed}");
                took.extend(o.pressed.iter().map(|p| p.expect("shown")));
                bound = c.timing.lead_min() + 2 * c.tau() + COMPUTE + MS;
                half = c.tau() / 2;
            }
            took.sort_unstable();
            let median = took[took.len() / 2];
            let p99 = took[took.len() * 99 / 100];
            println!("{rate:?}/{voters}/{m}: {median} {p99}, bound {bound}");
            assert!(median <= bound - half, "{rate:?}/{voters}/{m}: {median}");
            assert!(p99 <= bound, "{rate:?}/{voters}/{m}: {p99}");
        }
    }
}

// Half of the immediate commands show within 88 ms at 50/1 with every
// value at its default, with three engines and with two and a witness.
#[test]
fn half_the_commands_show_within_88_ms_at_the_defaults() {
    for witness in [false, true] {
        let mut took = vec![];
        for seed in 0..40 {
            let mut c = case(seed, (50, 1), 3, margin(false));
            c.witness = witness;
            let o = run(&c);
            assert!(o.conflicts.is_empty(), "{witness}/{seed}");
            assert_eq!(withheld(&c, &o), 0., "{witness}/{seed}");
            took.extend(o.pressed.iter().map(|p| p.expect("shown")));
        }
        took.sort_unstable();
        let median = took[took.len() / 2];
        println!("witness {witness}: {median}");
        assert!(median < 88 * MS, "witness {witness}: {median}");
    }
}

// The leader's clock lies behind an engine's by nearly 2g, each within g of
// the others: that engine reaches a deadline first, and still holds every
// command in time. Late ones would withhold ticks and raise the lead to its
// cap, 64 ms more a command.
#[test]
fn clocks_apart_within_the_guard_cost_no_tick() {
    for rate in [(25, 1), (50, 1), (60_000, 1_001), (1_000, 1)] {
        for voters in [3, 5] {
            for off in [3 * MS as i64, 5 * MS as i64] {
                let mut took = vec![];
                let mut bound = 0;
                for seed in 0..4 {
                    let mut c = case(seed, rate, voters, margin(false));
                    spread(&mut c, off);
                    let o = run(&c);
                    let at = format!("{rate:?}/{voters}/{off}/{seed}");
                    assert!(o.conflicts.is_empty(), "{at}");
                    assert_eq!(withheld(&c, &o), 0., "{at}");
                    took.extend(o.pressed.iter().map(|p| p.expect("shown")));
                    bound = c.timing.lead_min() + 2 * c.tau() + COMPUTE + MS;
                }
                took.sort_unstable();
                let p99 = took[took.len() * 99 / 100];
                println!("{rate:?}/{voters}/{off}: {p99}, bound {bound}");
                assert!(p99 <= bound + 2 * off as u64, "{rate:?}/{voters}/{off}");
            }
        }
    }
}

// One engine learns its commits up to 50 ms late once, as after one slow
// write: from 2 s on, half of the commands show within 90 ms again. A lead
// that followed that one stall would stay at its cap, where a command takes
// 100 ms more: a tick of lead and the extra 64 ms, four ticks on the grid.
#[test]
fn one_stall_leaves_the_commands_after_it_as_fast() {
    for witness in [false, true] {
        for len in [30 * MS, 50 * MS] {
            let mut took = vec![];
            for seed in 0..20 {
                let mut c = case(seed, (50, 1), 3, margin(false));
                c.witness = witness;
                c.stalls.push(Stall {
                    voter: 1,
                    part: Part::Commit,
                    at_ms: 1_000 + 7 * seed,
                    len,
                });
                let o = run(&c);
                assert!(o.conflicts.is_empty(), "{witness}/{len}/{seed}");
                let after = c.presses.iter().zip(&o.pressed);
                let after = after.filter(|(at, _)| **at > 3_300 * MS);
                took.extend(after.map(|(_, p)| p.expect("shown")));
            }
            took.sort_unstable();
            let median = took[took.len() / 2];
            println!("witness {witness}, {len}: {median}");
            assert!(median < 90 * MS, "witness {witness}, {len}: {median}");
        }
    }
}

// The contact thread of one engine stops for 20 or 30 ms four times. A
// command that reached the others late would hold them, and then the
// engine that missed it, unresolved for long after the stall.
#[test]
fn a_short_contact_stall_costs_few_ticks() {
    for voters in [3, 5] {
        for len in [20 * MS, 30 * MS] {
            let mut lost = 0.;
            for seed in 0..8 {
                let mut c = case(seed, (50, 1), voters, margin(true));
                for k in 0..4 {
                    c.stalls.push(Stall {
                        voter: 1,
                        part: Part::Contact,
                        at_ms: 500 + 1_000 * k + 25 * seed,
                        len,
                    });
                }
                let o = run(&c);
                assert!(o.conflicts.is_empty(), "{voters}/{len}/{seed}");
                lost += withheld(&c, &o) / 8.;
            }
            println!("{voters}/{len}: {:.3} %", 100. * lost);
            assert!(lost < 0.01, "{voters}/{len}: {lost}");
        }
    }
}
