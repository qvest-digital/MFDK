//! An engine that departs, starts again on its store while the others hold
//! their ticks degraded, and is then lost. The others wait for it from its
//! first report on, and until then commit on its silence.

use std::vec::Vec;

use super::late_change::{commits, computed};
use super::net::*;
use super::*;
use crate::depart::{Class, Departure};
use crate::withhold::{Computed, Decision, hold_ahead, step};

/// X, voter 1, writes until `A` and leaves at `LEFT`, in ms.
const A: u64 = 60;
const LEFT: u64 = 100;

/// One history, in ms.
#[derive(Clone, Copy, Debug)]
struct Case {
    /// The ticks per second.
    rate: u64,
    /// When X starts again.
    back: u64,
    /// How long it replays its log then: it decides no tick meanwhile, and
    /// its reports say so.
    replay: u64,
    /// When it is lost.
    lost: u64,
    /// For how long before that its reports are lost.
    mute: u64,
    /// The voter its reports never reach once it is back, if any.
    deaf: Option<usize>,
}

/// The ticks each process of a voter decided, from tick 1 on.
#[derive(Default)]
struct Lane {
    next: u64,
    decided: Vec<(u64, Decision)>,
}

impl Lane {
    /// Decides the ticks due at `now` in order, and reports the ones behind
    /// a tick that waits held, as the runtime's decider does.
    fn run(&mut self, c: &mut Contact, digest: u64, tau: u64, now: u64) {
        let mut waits = false;
        for index in self.next.. {
            let end = START + index * tau;
            let tick = Tick {
                index,
                start: end - tau,
                ..ending(end)
            };
            if tick.due > now {
                return;
            }
            let computed = Computed {
                digest,
                ..computed(c, tick, now)
            };
            if waits {
                hold_ahead(c, &computed, now);
            } else if let Some(d) = step(c, &computed, now) {
                self.decided.push((index, d));
                self.next = index + 1;
            } else {
                waits = true;
            }
        }
    }

    fn committed(&self) -> impl Iterator<Item = u64> + '_ {
        let through = |(_, d): &&(u64, Decision)| commits(&Some(d.clone()));
        self.decided.iter().filter(through).map(|(k, _)| *k)
    }
}

/// Runs `case`: X computes every tick clean, the others degraded alike. The
/// lanes are those of X's two processes and of the others.
fn history(case: Case) -> [Lane; 4] {
    let tau = 1_000 * MS / case.rate;
    let first = |ms: u64| Lane {
        next: ms * MS / tau + 1,
        ..Lane::default()
    };
    // Back, X looks at every tick whose commit bound may lie ahead.
    let again = first(case.back + case.replay - 20);
    let mut lanes = [first(0), again, first(0), first(0)];
    // Stateless: a tick X committed clean leaves the others, which hold it
    // degraded, as they were, so they commit the later ones through.
    let mut n = Net::new(3, C3, 0);
    n.cs.iter_mut().for_each(|c| c.set_stateless(true));
    let departure = Departure {
        voter: 1,
        class: Class::Roll,
        apply_ns: START + A * MS,
    };
    let entry = |c: &mut Contact| {
        c.note_departure(id(1, 4), departure, true);
        c.note_commit(id(1, 4));
    };
    for ms in (0..case.lost + 100).step_by(2) {
        let t = START + ms * MS;
        if ms == A - 20 {
            n.cs[0].depart(Some(Class::Roll), true);
        } else if ms == A - 10 {
            n.cs.iter_mut().for_each(entry);
        } else if ms == case.back {
            n.cs[0] = Net::new(3, C3, 0).cs.remove(0);
            n.cs[0].set_process(1);
            n.cs[0].set_stateless(true);
            entry(&mut n.cs[0]);
            assert_eq!(n.cs[0].departure(), None);
        }
        n.down[0] = (LEFT..case.back).contains(&ms) || ms >= case.lost;
        let replays = (case.back..case.back + case.replay).contains(&ms);
        if replays && !n.down[0] {
            n.cs[0].replaying(t);
        }
        let mute = ms + case.mute >= case.lost;
        n.round(t, |from, to| {
            from == 0 && ms >= case.back && (mute || case.deaf == Some(to))
        });
        let now = t + MS;
        if !n.down[0] && !replays {
            // It resumed on a unit equal to the others', at the latest now.
            n.cs[0].resume();
            n.cs[0].set_processed(Some(now), None);
            let process = usize::from(ms >= case.back);
            lanes[process].run(&mut n.cs[0], 0, tau, now);
        }
        for i in [1, 2] {
            lanes[i + 1].run(&mut n.cs[i], 7, tau, now);
        }
    }
    for i in [1, 2] {
        let heard = case.deaf != Some(i);
        assert_eq!(n.cs[i].departures.is_empty(), heard, "{case:?}");
    }
    lanes
}

// X commits a tick clean that the others hold degraded, before it departs
// and once it is back, up to the instant it is lost. They commit a tick
// through where X withheld it for its departure or was silent for it, and
// no tick X committed, at 50 and at 1000 ticks per second.
#[test]
fn an_engine_back_from_its_departure_and_lost_again_splits_no_tick() {
    for rate in [50, 1_000] {
        // Ticks X committed once back; ticks the others committed while it
        // departed, while it was gone, and once it was lost.
        let mut seen = [0; 4];
        for n in 0..90 {
            let back = 160 + n * 2 % 20;
            let case = Case {
                rate,
                back,
                replay: [0, 30][n as usize % 2],
                lost: back + 50 + n * 14 % 54,
                mute: [0, 6, 14][n as usize / 3 % 3],
                deaf: [None, Some(1), Some(2)][n as usize % 3],
            };
            let lanes = history(case);
            let x: Vec<_> = lanes[..2].iter().flat_map(Lane::committed).collect();
            for other in &lanes[2..] {
                for k in other.committed() {
                    assert!(!x.contains(&k), "tick {k} split in {case:?}");
                    let ms = k * 1_000 / rate;
                    seen[1] += usize::from((A + 1..LEFT - 10).contains(&ms));
                    seen[2] += usize::from((LEFT + 10..back - 10).contains(&ms));
                    seen[3] += usize::from(ms > case.lost);
                }
            }
            seen[0] += lanes[1].committed().count();
        }
        assert!(seen.iter().all(|&s| s > 0), "{rate}: {seen:?}");
    }
}
