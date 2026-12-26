//! What a voter's echo and its statement of a silence promise each other,
//! over restarts, clock steps and changes of timing: X, voter 1, never
//! commits a tick another voter commits on its silence. Times are in ms
//! from the tick's end.

use std::vec::Vec;

use super::late_change::{commits, w};
use super::net::*;
use super::*;
use crate::withhold::{Computed, Decision, hold_ahead, step};

// Witness 3 states X silent and 2 counts it. Then 3's clock steps back 45 ms,
// one report X sent past the fence point reaches it, and it holds X silent
// again, at an instant that now lies before the tick's end. Its echo is void
// by the silence it stated on the clock before.
#[test]
fn a_silence_stated_before_a_clock_step_back_voids_every_later_echo() {
    let mut n = Net::new(3, C3, 0);
    n.cs[2].own.role = Role::Witness;
    for t in (START..E + 60 * MS).step_by(PERIOD as usize) {
        let ms = (t as i64 - E as i64) / MS as i64;
        if ms == 16 {
            n.off[2] = -45 * MS as i64;
            let now = n.clock(2, t);
            n.cs[2].clock_step(now);
        }
        n.round(t, |from, to| match (from, to) {
            (0, 1) => ms >= -10,
            (0, 2) => ms >= -10 && ms != 16,
            (2, 1) => ms >= 16,
            (1, 0) => ms >= 32,
            _ => false,
        });
        for i in 0..2 {
            let now = t + MS;
            let c = Computed {
                k: 20 * MS,
                ..n.computed(i, LAST, now)
            };
            if n.done[i].is_none() {
                n.done[i] = step(&mut n.cs[i], &c, now);
            }
        }
    }
    n.committed(&[1]);
}

/// 3 drops X and takes it in again `after` ns later.
fn readded(c: &mut Contact, now: u64, after: u64) {
    c.set_config(config(&[&[2, 3]]), &[]);
    for t in (now..now + after).step_by(PERIOD as usize) {
        c.period(t, |_, _| {});
    }
    c.set_config(config(&[C3]), &[]);
}

// Witness 3 echoed a report X sent past the fence point, on which X commits.
// It drops its entry of X and makes a new one, which has heard nothing: it
// states no silence of X that would let 2 commit through.
#[test]
fn an_entry_made_again_keeps_how_long_the_voter_was_heard() {
    let mut n = Net::new(3, C3, 0);
    n.cs[2].own.role = Role::Witness;
    let drop = |n: &mut Net, ms: i64, t| {
        if ms == 12 {
            readded(&mut n.cs[2], t, 0);
        }
    };
    let cut = |a: usize, b: usize, ms| a == 0 && (b == 1 && ms >= -24 || b == 2 && ms >= 10);
    n.run(drop, cut, |_| 0);
    n.committed(&[0]);
}

// What 3 told of X outlives the entry: for X alone at first, so that the
// others' echoes still count, then for every voter.
#[test]
fn what_was_told_of_a_dropped_voter_counts_for_the_others_only_later() {
    let told = |after| {
        let mut n = Net::new(3, C3, 0);
        n.run(|_, _, _| {}, |from, _, ms| from == 0 && ms >= 10, |_| 60);
        let now = E + 60 * MS;
        let c = &mut n.cs[2];
        let x = c.peer(1).unwrap();
        let (heard, silent) = (x.heard_through, x.silent_at);
        assert!(heard == E + 9 * MS && silent == E + 59 * MS);
        readded(c, now, after);
        let x = c.peer(1).unwrap();
        let floor = c.told_floor().unwrap();
        let said = (x.heard_through.max(floor), x.silent_at.max(floor));
        assert!(said >= (heard, silent), "{said:?}");
        floor < E
    };
    assert!(told(0) && told(1_900 * MS));
    assert!(!told(2_100 * MS));
}

// X's clock runs 900 ms ahead. 3 echoes the last report X sends on it,
// which never reaches 2, and X's clock steps back. 3 restarts and forgets
// the report. The tick ends 808 ms later: on X's clock before the step the
// report was sent past its fence point. An engine or a witness as 3.
#[test]
fn an_echo_of_a_report_sent_before_a_clock_step_passes_no_fence() {
    for role in [Role::Engine, Role::Witness] {
        let mut n = Net::new(3, C3, 0);
        n.cs[2].own.role = role;
        let t0 = START + 200 * MS;
        for t in (START..t0).step_by(PERIOD as usize) {
            n.round(t, |_, _| false);
        }
        n.off[0] = 900 * MS as i64;
        let fast = n.clock(0, t0 - MS);
        n.cs[0].clock_step(fast);
        let tick = ending(t0 + 808 * MS);
        for ms in (0..860).step_by(2) {
            let t = t0 + ms * MS;
            match ms {
                6 => {
                    n.off[0] = 0;
                    n.cs[0].clock_step(t);
                }
                10 => n.down[2] = true,
                400 => {
                    n.down[2] = false;
                    n.cs[2] = restarted(&n.cs[2]);
                    n.cs[2].set_config(config(&[C3]), &[]);
                }
                _ => {}
            }
            n.round(t, |from, to| match (from, to) {
                (0, 1) => !(6..790).contains(&ms),
                (0, 2) => ms > 0,
                (2, 0) => ms >= 10,
                _ => false,
            });
            // Not before: on its fast clock X would find the tick late.
            if t + MS < tick.due {
                continue;
            }
            n.decide(0, tick, t + MS);
            n.decide(1, tick, t + MS);
            if role == Role::Engine {
                n.decide(2, tick, t + MS);
            }
        }
        assert!(n.cs[0].clock_verified(t0 + 800 * MS), "X may commit");
        assert!(commits(&n.done[1]), "{:?}", n.done);
        assert!(!commits(&n.done[0]), "SPLIT {:?}", n.done);
    }
}

// X's clock runs 900 ms ahead and X restarts once it is right again, so it
// sends the seqs of the process before a second time. 3 echoes the last
// report of that process until it restarts itself and forgets it, and X
// hears nothing from 3 afterwards. The seq comes round past the fence point
// of the tick: the echo that came long before counts for no report X sends.
#[test]
fn an_echo_of_an_earlier_process_passes_no_fence() {
    for role in [Role::Engine, Role::Witness] {
        let mut n = Net::new(3, C3, 0);
        n.cs[2].own.role = role;
        let t0 = START + 200 * MS;
        for t in (START..t0).step_by(PERIOD as usize) {
            n.round(t, |_, _| false);
        }
        n.off[0] = 900 * MS as i64;
        let fast = n.clock(0, t0 - MS);
        n.cs[0].clock_step(fast);
        let restart = |n: &mut Net, i: usize| {
            n.down[i] = false;
            n.cs[i] = restarted(&n.cs[i]);
            let config = n.cs[1].config.clone();
            n.cs[i].set_config(config, &[]);
        };
        let tick = ending(t0 + 908 * MS);
        for ms in (0..960).step_by(2) {
            let t = t0 + ms * MS;
            match ms {
                6 => n.down[0] = true,
                300 => {
                    n.off[0] = 0;
                    restart(&mut n, 0);
                }
                350 => n.down[2] = true,
                600 => restart(&mut n, 2),
                _ => {}
            }
            n.round(t, |from, to| match (from, to) {
                (0, 1) => !(300..880).contains(&ms),
                (0, 2) | (2, 0) => ms >= 600,
                _ => false,
            });
            if t + MS < tick.due {
                continue;
            }
            n.decide(0, tick, t + MS);
            n.decide(1, tick, t + MS);
            if role == Role::Engine {
                n.decide(2, tick, t + MS);
            }
        }
        assert!(n.cs[0].clock_verified(t0 + 890 * MS), "X may commit");
        assert!(commits(&n.done[1]), "{:?}", n.done);
        assert!(!commits(&n.done[0]), "SPLIT {:?}", n.done);
    }
}

// 2 echoes a report X sent past the fence point, on which X commits. Then 2
// restarts and never hears X again, and the witness never got that report.
// 2 does not know what its earlier process echoed, so its own view of X's
// silence counts for no tick whose fence point lies before its told floor.
#[test]
fn a_restarted_voter_counts_no_silence_its_earlier_process_may_have_echoed() {
    let mut n = Net::new(3, C3, 0);
    n.cs[2].own.role = Role::Witness;
    let restart = |n: &mut Net, ms: i64, _| {
        if ms == -4 {
            let config = n.cs[0].config.clone();
            n.cs[1] = restarted(&n.cs[1]);
            n.cs[1].set_config(config, &[]);
        }
    };
    let cut = |a: usize, b: usize, ms| match (a, b) {
        (0, 2) => ms >= -10,
        (0, 1) | (1, 0) => ms >= -4,
        _ => false,
    };
    n.run(restart, cut, |_| 0);
    n.committed(&[0]);
}

/// What happens to a voter between a silence it stated and a report of the
/// silent voter that was under way.
#[derive(Clone, Copy, Debug)]
enum Between {
    Nothing,
    Restart,
    ClockBack,
    Timing(Timing),
    Readded,
}

// 3 states X silent for the tick, and only then a report X sent past the
// fence point reaches it. Its echo is void for the tick whatever happened
// to 3 meanwhile: its clock stepped back, or a higher w or D no longer
// holds X silent.
#[test]
fn a_silence_once_stated_voids_every_later_echo() {
    let steps = [
        Between::Nothing,
        Between::Restart,
        Between::ClockBack,
        Between::Timing(w(40)),
        Between::Timing(Timing { d: 60 * MS, ..T }),
        Between::Readded,
    ];
    for between in steps {
        let mut cs = mesh(3);
        let from = E - T.w;
        rounds(&mut cs, START, from - PERIOD, &[]);
        let mut under_way = None;
        for t in (from..=LAST.due).step_by(PERIOD as usize) {
            cs[0].period(t, |to, r| {
                under_way = (to == 3).then(|| r.clone()).or(under_way.take())
            });
            let mut sent = Vec::new();
            for c in &mut cs[1..] {
                c.period(t, |to, r| sent.push((to as usize - 1, r.clone())));
            }
            for (to, r) in sent {
                cs[to].fold(&r, t, t);
            }
        }
        let said = cs[1].peer(3).unwrap().last.as_ref().unwrap();
        let stated = |s: &Silent| s.voter == 1 && s.heard_through < from;
        assert!(said.sent_at >= LAST.due && said.silent.iter().any(stated));
        let mut now = LAST.due + MS;
        match between {
            Between::Nothing => {}
            Between::Restart => {
                cs[2] = restarted(&cs[2]);
                cs[2].set_config(config(&[C3]), &[]);
            }
            Between::ClockBack => {
                now -= 15 * MS;
                cs[2].clock_step(now);
            }
            Between::Timing(t) => {
                cs[2].timings.push(((LAST.due + 1, 9), t));
                assert!(!cs[2].silent(1, now));
            }
            Between::Readded => {
                readded(&mut cs[2], now, 0);
            }
        }
        cs[2].fold(&under_way.unwrap(), now, now);
        let mut echo = None;
        cs[2].period(now, |to, r| {
            echo = (to == 1).then(|| r.clone()).or(echo.take())
        });
        let t = LAST.due + 3 * PERIOD;
        cs[0].fold(&echo.unwrap(), t, t);
        let passed = cs[0].passed(LAST.start, LAST.end, LAST.due, t);
        assert!(!passed, "{between:?}");
    }
}

/// X stored the change of timing from `old` to `new` and learns that it
/// committed at its apply point, too late, or never if not `told`; the
/// others learn it in time. It applied `late` ms before the tick, whose
/// margin is `old`'s M on X and `new`'s on the others. X's reports are lost
/// while `lost` holds.
fn undecided(old: Timing, new: Timing, late: u64, told: bool, lost: impl Fn(i64) -> bool) -> Net {
    let mut n = Net::new(3, C3, 0);
    for v in 1..=3 {
        let mut c = Contact::new(v, Role::Engine, old);
        c.set_config(config(&[C3]), &[]);
        n.cs[v as usize - 1] = c;
    }
    let at = START + 200 * MS;
    let end = at + late * MS + 40 * MS;
    for t in (START..end + 60 * MS).step_by(PERIOD as usize) {
        if t == START + 60 * MS {
            n.cs[0].stored(id(1, 7), at, Some(new), t);
            for c in &mut n.cs[1..] {
                c.committed(id(1, 7), at, Some(new), t);
            }
        }
        if told && t == at {
            n.cs[0].committed(id(1, 7), at, Some(new), t);
        }
        let ms = (t as i64 - end as i64) / MS as i64;
        n.round(t, |from, _| from == 0 && lost(ms));
        for i in 0..3 {
            let m = if i == 0 { old.m } else { new.m };
            let tick = Tick {
                due: end + m,
                ..ending(end)
            };
            n.decide(i, tick, t + MS);
        }
        // Up to the change alone: X keeps it unresolved.
        for c in &mut n.cs {
            c.forget_through(t.saturating_sub(20 * MS));
        }
    }
    assert_eq!((n.cs[0].timing(end), n.cs[1].timing(end)), (old, new));
    n
}

// w falls from 12 to 8 ms, and X, whose last report leaves 10 ms before the
// tick's end, passes under 12. However long ago the change applied, the
// others count X silent from its fence point until it reports that it
// follows the change, which one that holds it unresolved does not.
#[test]
fn a_lower_w_counts_no_silence_of_a_voter_that_does_not_follow_it() {
    for (late, told) in [(0, false), (5_000, false), (12_000, false), (5_000, true)] {
        let n = undecided(
            Timing { m: 2 * MS, ..w(12) },
            Timing { m: 2 * MS, ..w(8) },
            late,
            told,
            |ms| ms > -10,
        );
        n.committed(&[0]);
    }
}

// M falls from 22 to 2 ms, and X's reports are lost for 24 ms: they arrive
// again before the tick is due on X, which no longer sees a silence held
// before that.
#[test]
fn a_lower_m_counts_no_silence_of_a_voter_that_does_not_follow_it() {
    for late in [0, 12_000] {
        let (old, new) = (Timing { m: 22 * MS, ..T }, Timing { m: 2 * MS, ..T });
        let n = undecided(old, new, late, false, |ms| (-16..8).contains(&ms));
        n.committed(&[0]);
    }
}

// w rises from 8 to 12 ms on X and 3, and 2's log lacks the change. X's
// last report leaves 10 ms before the tick's end: past its fence point under
// 12, before the one 2 knows. 3 lists the change to 2.
#[test]
fn no_silence_counts_while_a_change_of_timing_is_only_listed() {
    let mut n = Net::new(3, C3, 0);
    let at = START + 150 * MS;
    let change = |n: &mut Net, ms, _| {
        if ms == -140 {
            for i in [0, 2] {
                n.cs[i].committed(id(1, 7), at, Some(w(12)), START + 60 * MS);
            }
        }
    };
    n.run(change, |from, _, ms| from == 0 && ms > -10, |_| 0);
    assert_eq!(n.cs[1].timing(E), T);
    n.committed(&[0]);
}

// The leader lowers w or M only while it hears every engine voter: one that
// is gone never follows the change. A raise waits for nobody, and nothing
// waits for a witness.
#[test]
fn a_lower_timing_waits_until_every_engine_voter_is_heard() {
    let low = Timing { m: 2 * MS, ..T };
    let high = Timing { m: 4 * MS, ..w(12) };
    for role in [Role::Engine, Role::Witness] {
        let mut cs = mesh(3);
        cs[2].own.role = role;
        let may = |c: &Contact, now| {
            let down = [Timing { w: low.w, ..high }, Timing { m: low.m, ..high }];
            assert!(c.may_enter(&low, &high, now) && c.may_enter(&high, &high, now));
            down.map(|to| c.may_enter(&high, &to, now))
        };
        assert_eq!(may(&cs[0], START), [false; 2], "never heard");
        rounds(&mut cs, START, START + 10 * MS, &[]);
        assert_eq!(may(&cs[0], START + 10 * MS), [true; 2]);
        let gone = START + 40 * MS;
        rounds(&mut cs, START + 12 * MS, gone, &[(3, 1), (3, 2)]);
        assert_eq!(may(&cs[0], gone), [role == Role::Witness; 2]);
    }
}

// X, voter 1, and 2 hold a tick with different content behind an earlier
// one, and witness 3 received no report either sent past the fence point.
// The last report of each before it arrives late, so 3 states first X and
// then 2 silent, each time on a clock the other verifies. Each of the two
// would commit through on the other's silence, had it reported the tick held
// without passing the fence: a held tick is not fenced again at its turn.
#[test]
fn a_tick_that_did_not_pass_the_fence_is_not_held_ahead() {
    let mut n = Net::new(3, C3, 0);
    n.cs[2].own.role = Role::Witness;
    let mut under_way = Vec::new();
    for t in (START..E + 60 * MS).step_by(PERIOD as usize) {
        let ms = (t as i64 - E as i64) / MS as i64;
        for (i, c) in n.cs.iter_mut().enumerate() {
            c.period(t, |to, r| {
                let delay = match (i, to, ms) {
                    (2, ..) | (.., ..-10) => 0,
                    (0, 3, -10) => 22,
                    (1, 3, -10) => 4,
                    _ => return,
                };
                under_way.push((t + delay * MS, to as usize - 1, r.clone()));
            });
        }
        for (_, to, r) in under_way.extract_if(.., |(at, ..)| *at <= t) {
            n.cs[to].fold(&r, t + MS / 10, t + MS / 10);
        }
        let now = t + MS;
        for i in 0..2 {
            let c = Computed {
                digest: 7 + i as u64,
                ..n.computed(i, LAST, now)
            };
            if n.done[i].is_none() && now >= LAST.due {
                hold_ahead(&mut n.cs[i], &c, now);
            }
            if n.done[i].is_none() && now >= LAST.due + 3 * MS {
                n.done[i] = step(&mut n.cs[i], &c, now);
            }
        }
    }
    assert_eq!(n.done[..2], [const { Some(Decision::Withheld) }; 2]);
}

// The others may have committed on the digest a tick is first held with: an
// entry learned while it waits for its turn does not change it.
#[test]
fn a_tick_held_ahead_keeps_its_first_digest() {
    let mut n = Net::new(3, C3, 0);
    for t in (START..=LAST.due).step_by(PERIOD as usize) {
        n.round(t, |_, _| false);
    }
    let hold = |n: &mut Net, now| {
        let c = n.computed(1, LAST, now);
        hold_ahead(&mut n.cs[1], &c, now);
        n.cs[1].held(&LAST)
    };
    let first = hold(&mut n, LAST.due);
    assert!(first.is_some());
    n.cs[1].stored(id(1, 9), LAST.start, None, LAST.due + MS);
    assert_eq!(hold(&mut n, LAST.due + MS), first);
}

// 2 holds X silent from between two of its reports on, and commits at once
// on that and on what 3 stated before. Before its next report w rises, so 2
// holds X silent no longer, and X's report from past the fence point
// arrives: 2 echoes it, and the echo is void though no report of 2 ever
// stated the silence. The status of the commit stops X as well, but a
// report short of room leaves it out.
#[test]
fn an_echo_after_a_commit_on_a_silence_is_void() {
    let mut n = Net::new(3, C3, 0);
    n.off[0] = -3 * MS as i64;
    let mut late = None;
    let mut run = |n: &mut Net, ms: i64, t: u64| match ms {
        -4 => {
            let now = n.clock(0, t);
            n.cs[0].period(now, |to, r| {
                late = (to == 2).then(|| r.clone()).or(late.take());
            });
        }
        13 => {
            assert!(commits(&n.done[1]), "{:?}", n.done);
            n.cs[1].timings.push(((t, 9), w(40)));
            assert!(!n.cs[1].silent(1, t));
            n.cs[1].fold(late.as_ref().unwrap(), t, t);
        }
        _ => {}
    };
    let cut = |a: usize, b: usize, ms| a == 0 && (b == 2 && ms >= -21 || ms >= -5);
    n.run(&mut run, cut, |i| if i == 0 { 16 } else { 0 });
    let echo = n.cs[0].peer(2).unwrap().last.as_ref().unwrap().echo;
    assert_eq!(echo.unwrap().silent_at, Some(E + 13 * MS));
    n.committed(&[1]);
}

// Of the timings before the one a snapshot brought, a voter knows the
// largest values: a silence counts by those until the silent voter reports
// that it follows a newer one, so an engine that restarts beside a dead one
// still counts its silence.
#[test]
fn a_silence_counts_by_the_largest_timing_a_snapshot_tells() {
    let mut c = Contact::new(1, Role::Engine, T);
    c.set_config(config(&[C3]), &[]);
    let mut observed = crate::observe::Observed::default();
    let high = Timing { m: 9 * MS, ..w(60) };
    for (apply_ns, timing) in [(START, high), (START + MS, w(12))] {
        observed.apply(&crate::entry::Body::Timing { timing, apply_ns });
    }
    observed.prune(E);
    c.restore(&observed);
    assert_eq!(c.timing_high(2, E, E), Some((high.w, high.m)));
}

// X's clock runs 100 ms ahead: X finds the tick due, withholds it on that
// clock and says so to 3 alone, since its reports to 2 are lost. Its clock
// steps back, X restarts, and now 2 hears it and 3 does not: X commits the
// tick clean. The status 3 still has is of a process that ended before the
// tick's fence point, and shows nothing of the next one.
#[test]
fn a_status_from_before_the_fence_point_is_no_evidence() {
    let mut n = Net::new(3, C3, 0);
    n.off[0] = 100 * MS as i64;
    let mut restart = |n: &mut Net, ms: i64, _| {
        if ms == -60 {
            assert_eq!(n.done[0], Some(Decision::Withheld));
            let last = n.cs[2].peer(1).unwrap().last.as_ref().unwrap();
            assert_eq!(status_of(last, &LAST).unwrap().kind, Kind::Withheld);
            let config = n.cs[1].config.clone();
            n.off[0] = 0;
            n.done[0] = None;
            n.cs[0] = restarted(&n.cs[0]);
            n.cs[0].set_config(config, &[]);
        }
    };
    let cut = |a: usize, b: usize, ms| match ms < -60 {
        true => (a, b) == (0, 1),
        false => a != b && a + b == 2,
    };
    n.run(&mut restart, cut, |i| if i == 0 { -100 } else { 0 });
    n.committed(&[0]);
}

// X's clock runs 900 ms ahead, steps back, and X restarts. V, which hears
// nothing of the new process, still echoes the newest report of the one
// before as X sends the report of the same number past the fence point: that
// echo shows nothing of X's new reports, and 2 commits on X's silence.
#[test]
fn an_echo_of_the_same_number_of_an_earlier_process_passes_no_fence() {
    for role in [Role::Engine, Role::Witness] {
        let mut n = Net::new(3, C3, 0);
        n.cs[2].own.role = role;
        let t0 = START + 200 * MS;
        for t in (START..t0).step_by(2 * MS as usize) {
            n.round(t, |_, _| false);
        }
        n.off[0] = 900 * MS as i64;
        let fast = n.clock(0, t0 - MS);
        n.cs[0].clock_step(fast);
        let tick = ending(t0 + 908 * MS);
        let mut met = false;
        for ms in (0..980).step_by(2) {
            let t = t0 + ms * MS;
            match ms {
                6 => {
                    n.off[0] = 0;
                    n.cs[0].clock_step(t);
                }
                8 => n.down[0] = true,
                700 => {
                    n.down[0] = false;
                    n.cs[0] = restarted(&n.cs[0]);
                    let config = n.cs[1].config.clone();
                    n.cs[0].set_config(config, &[]);
                }
                _ => {}
            }
            n.round(t, |from, to| match (from, to) {
                (0, 1) => !(700..880).contains(&ms),
                (0, 2) => ms != 6,
                (2, 0) => ms > 910,
                _ => false,
            });
            let echo = n.cs[0].peer(3).and_then(|p| p.last.as_ref()?.echo);
            met |= t >= tick.end - T.w && echo.is_some_and(|e| e.seq == n.cs[0].seq);
            if t + MS < tick.due {
                continue;
            }
            for i in 0..if role == Role::Engine { 3 } else { 2 } {
                n.decide(i, tick, t + MS);
            }
        }
        assert!(met, "X reaches the number V echoes past the fence point");
        assert!(commits(&n.done[1]), "{:?}", n.done);
        assert!(!commits(&n.done[0]), "SPLIT {:?}", n.done);
    }
}

// The witness, 3, states 1 silent, 2 commits on it, and 3 restarts with its clock set back
// 16 ms, before the tick's end again. 1 hears the new process at once, and
// 3 hears 1 again: the new process states no instant it held 1 silent at, so
// its echo passes no fence.
#[test]
fn a_restart_with_the_clock_set_back_voids_no_stated_silence() {
    let mut n = Net::new(3, C3, 0);
    n.cs[2].own.role = Role::Witness;
    let mut heard = false;
    let restart = |n: &mut Net, ms: i64, t| {
        if ms == 14 {
            assert!(commits(&n.done[1]), "{:?}", n.done);
            n.off[2] = -16 * MS as i64;
            n.cs[2] = restarted(&n.cs[2]);
            assert!(n.clock(2, t) < LAST.end);
            let config = n.cs[1].config.clone();
            n.cs[2].set_config(config, &[]);
        }
        let last = n.cs[0].peer(3).and_then(|p| p.last.as_ref());
        let echo = last.filter(|r| r.process == 1).and_then(|r| r.echo);
        heard |= ms <= 20 && echo.is_some();
    };
    let cut = |a: usize, b: usize, ms: i64| match (a, b) {
        (0, 1) => ms >= -22,
        (0, 2) => (-22..14).contains(&ms),
        (1, 0) => ms >= 8,
        _ => false,
    };
    n.run(restart, cut, |i| if i == 2 { 100 } else { 0 });
    assert!(heard, "1 hears the new process before the bound");
    n.committed(&[1]);
}
