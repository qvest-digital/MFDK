//! A witness whose packets take longer than those between the engines.

use super::*;

const STEP: u64 = 100_000;

/// Two engines and a witness for 300 ms, every message to the witness
/// `hears` later and every one from it `sends` later than between the
/// engines; then engine 1 is alone with the witness for 300 ms more.
/// Returns whether the witness was healthy, in majority contact with its
/// clock verified, at every step of the first part's end, and at none; and
/// how many of the 10 ticks that end late in the second part engine 1 could
/// commit by their bound.
fn beside(sends: u64, hears: u64) -> (bool, bool, usize) {
    let t = Timing {
        w: 6 * MS,
        m: 10 * MS,
        ..T
    };
    let roles = [Role::Engine, Role::Engine, Role::Witness];
    let mut cs: std::vec::Vec<_> = (1..)
        .zip(roles)
        .map(|(me, role)| {
            let mut c = Contact::new(me, role, t);
            c.set_config(config(&[&[1, 2, 3]]), &[]);
            c
        })
        .collect();
    let alone = START + 300 * MS;
    let (mut always, mut never) = (true, true);
    let mut under_way: std::vec::Vec<(u64, usize, Report)> = vec![];
    let ends: std::vec::Vec<u64> = (1..=10).map(|k| alone + (80 + 20 * k) * MS).collect();
    let mut committed = std::collections::BTreeSet::new();
    for now in (START..alone + 320 * MS).step_by(STEP as usize) {
        let up = |i: usize| i != 1 || now < alone;
        let (arrived, rest) = under_way.drain(..).partition(|m| m.0 <= now);
        under_way = rest;
        let arrived: std::vec::Vec<_> = arrived;
        for (at, to, r) in arrived.into_iter().filter(|m| up(m.1)) {
            cs[to].fold(&r, at, now);
        }
        // Each voter's periods start at an instant of its own.
        for i in (0..3).filter(|&i| up(i) && now % PERIOD == [0, 3, 7][i] * STEP) {
            cs[i].period(now, |to, r| {
                let to = to as usize - 1;
                let farther = match (i, to) {
                    (2, _) => sends,
                    (_, 2) => hears,
                    _ => 0,
                };
                under_way.push((now + STEP + farther, to, r.clone()));
            });
        }
        if (alone - 100 * MS..alone).contains(&now) {
            let healthy = cs[2].majority_contact(now) && cs[2].clock_verified(now);
            always &= healthy;
            never &= !healthy;
        }
        for &end in &ends {
            let due = end + t.m;
            if (due..due + t.d).contains(&now)
                && cs[0].clock_verified(now)
                && cs[0].passed(end - 20 * MS, end, due, now)
            {
                committed.insert(end);
            }
        }
    }
    (always, never, committed.len())
}

// The witness is healthy exactly where an engine alone with it commits: up
// to a round trip of 2g split evenly, w of 6 ms far behind, and up to g in
// one direction, where the delay reads as a clock offset of half of it.
#[test]
fn a_witness_is_healthy_as_far_away_as_an_engine_alone_with_it_commits() {
    for (sends, hears) in [(0, 0), (4, 4), (5, 5), (5, 0), (0, 5)] {
        let of = beside(sends * MS, hears * MS);
        assert_eq!(of, (true, false, 10), "{sends} ms out, {hears} ms back");
    }
    for (sends, hears) in [(6, 6), (8, 0), (0, 8)] {
        let of = beside(sends * MS, hears * MS);
        assert_eq!(of, (false, true, 0), "{sends} ms out, {hears} ms back");
    }
}

/// Voter 1 under `t`, voter 2 answering each of its reports `rtt(k)` ms
/// after the `k`-th, sent at `k` ms, never before an earlier answer. Whether
/// 2 is in contact just before each of 1's reports from the second on.
fn answered(t: Timing, rtt: impl Fn(u64) -> u64) -> std::vec::Vec<bool> {
    let mut c = Contact::new(1, Role::Engine, t);
    c.set_config(config(&[&[1, 2, 3]]), &[]);
    let mut seqs = vec![0];
    let mut answers = 1;
    let mut contact = vec![];
    for k in 1..=400 {
        let now = START + k * MS;
        c.period(now, |_, _| {});
        seqs.push(c.seq());
        while answers + rtt(answers) <= k {
            let sent = START + answers * MS;
            let there = sent + (now - sent) / 2;
            let mut r = report(2, answers, &[], None);
            r.config = c.config.clone();
            r.sent_at = there;
            r.echo = Some(Echo {
                process: 0,
                seq: seqs[answers as usize],
                received_at: there,
                silent_at: Some(0),
            });
            c.fold(&r, now, now);
            answers += 1;
        }
        contact.push(c.in_contact(2, now + MS - 1));
    }
    contact
}

// Past w a voter is in contact up to the clock guard, 12 ms of round trip,
// and up to the silence less 3 periods: w + D, and of M no more than 2 ms.
#[test]
fn a_far_voter_is_in_contact_up_to_the_guard_and_the_silence() {
    for (d, m, last) in [(2, 0, 5), (2, 1, 6), (2, 10, 7), (10, 0, 12), (10, 10, 12)] {
        let t = Timing {
            w: 6 * MS,
            d: d * MS,
            m: m * MS,
            ..T
        };
        let settled = |rtt| answered(t, |_| rtt).split_off(200);
        assert!(settled(last).iter().all(|&c| c), "D {d} M {m}: {last} ms");
        let past = settled(last + 1);
        assert!(!past.iter().any(|&c| c), "D {d} M {m}: past {last} ms");
    }
}

// One late answer takes a far voter out of contact until 128 newer ones
// came, so that a lucky one never lets a departure through. A voter within w
// is in contact whatever came before.
#[test]
fn one_late_answer_holds_a_far_voter_out_of_contact_and_no_near_one() {
    let t = Timing {
        w: 6 * MS,
        m: 10 * MS,
        ..T
    };
    let one_late = |rtt| move |k| if k == 200 { 13 } else { rtt };
    let far = answered(t, one_late(8));
    let first = far.iter().position(|&c| c).unwrap() as u64;
    assert_eq!(first, 8 + 128 - 1, "a full window of exchanges first");
    // The late one arrives at 213 ms, with it the five sent after it. The
    // last over 12 ms is itself, so 128 after it are in at 200 + 128 + 8.
    let back = far.iter().rposition(|&c| !c).unwrap() as u64 + 2;
    assert_eq!(back, 200 + 128 + 8);
    assert!(!far[213..335].iter().any(|&c| c));
    let near = answered(t, one_late(2));
    assert!(near[220..].iter().all(|&c| c), "{near:?}");
}
