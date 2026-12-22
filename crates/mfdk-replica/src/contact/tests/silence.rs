//! What a voter's echo promises over restarts and clock steps. Times are in
//! ms from the tick's end.

use super::late_change::commits;
use super::net::*;
use super::*;
use crate::withhold::{Computed, step};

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
                    n.cs[2] = Contact::new(3, role, T);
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
        let restart = |n: &mut Net, i: usize, role| {
            n.down[i] = false;
            n.cs[i] = Contact::new(i as u64 + 1, role, T);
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
                    restart(&mut n, 0, Role::Engine);
                }
                350 => n.down[2] = true,
                600 => restart(&mut n, 2, role),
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

// Whether an echo came before the report it names was sent is judged by the
// order of the two, not by the clock: it may read the same at both, or step
// back in between.
#[test]
fn an_echo_that_came_before_its_report_was_sent_never_counts() {
    for back in [0, 100 * MS] {
        for before in [true, false] {
            let mut cs = mesh(2);
            cs[0].period(START, |_, _| {});
            let seq = cs[0].seq + 1;
            let mut report = None;
            cs[1].period(START, |_, r| report = Some(r.clone()));
            let mut report = report.unwrap();
            report.echo = Some(Echo {
                seq,
                received_at: START,
                silent_at: None,
            });
            let sent = START + MS - back;
            if before {
                cs[0].fold(&report, START + MS, START + MS);
            }
            if back > 0 {
                cs[0].clock_step(sent);
            }
            cs[0].period(sent, |_, _| {});
            assert_eq!(cs[0].seq, seq);
            if !before {
                cs[0].fold(&report, sent, sent);
            }
            assert_eq!(cs[0].voter_echo(2, 0).is_some(), !before, "{back}");
        }
    }
}
