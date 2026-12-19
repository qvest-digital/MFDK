//! The hand-off slot of a class-3 join: the signal state the replay
//! thread computed, from it to the tick thread.
//!
//! The replay thread offers the state it holds after tick `h - 1` for
//! tick `h`, while the tick thread has not asked for `h` yet. The tick
//! thread asks once per tick, from its first tick on, where it would run
//! `process`. Asked for `h`, it takes the offer and answers with the state
//! it replaces, so it never frees one; asked for a later tick, it has
//! passed `h` and answers with the offer, from which the replay goes on.
//!
//! ```text
//! replay thread                           tick thread
//!   holds the state after h - 1,
//!   the tick thread asked below h
//!   (h, state) ------------------------>  asks for tick k:
//!                                           k < h: keeps the offer
//!              <-- taken (old state) ---    k = h: tick h runs on it
//!              <-- missed (h, state) ---    k > h: passed h
//!   drops the old state, or replays on
//! ```
//!
//! One offer is out at a time and takes one answer, so neither ring of
//! one value ever fills.
//!
//! A reset plan closes the slot ([`Taker::close`]): the state the tick
//! thread runs on is then the plan's, and no replay begun before it hands
//! one over.

use std::mem;
use std::sync::Arc;

use crate::ring::{Consumer, Producer, ring};
use crate::sync::{AtomicU64, Ordering, Padded};

/// `asked` of a closed slot.
const CLOSED: u64 = u64::MAX;

/// The signal state after tick `at - 1`, for tick `at` to run on.
pub struct Offer<S> {
    pub at: u64,
    pub state: Box<S>,
}

/// The tick thread's answer to an offer.
pub enum Answer<S> {
    /// Taken: the state it replaced, for the replay thread to drop.
    Taken(Box<S>),
    /// The tick thread had passed the offer's tick: the offer back.
    Missed(Offer<S>),
}

/// The replay thread's end.
pub struct Giver<S> {
    offers: Producer<Offer<S>>,
    answers: Consumer<Answer<S>>,
    /// The last tick the tick thread asked for, plus one; 0 before it
    /// first asked, [`CLOSED`] once closed.
    asked: Arc<Padded>,
    out: bool,
}

/// The tick thread's end.
pub struct Taker<S> {
    offers: Consumer<Offer<S>>,
    answers: Producer<Answer<S>>,
    asked: Arc<Padded>,
    /// An offer for a tick not asked for yet.
    held: Option<Offer<S>>,
}

/// A hand-off slot.
pub fn slot<S>() -> (Giver<S>, Taker<S>) {
    let (offers_tx, offers_rx) = ring(1);
    let (answers_tx, answers_rx) = ring(1);
    let asked = Arc::new(Padded(AtomicU64::new(0)));
    let giver = Giver {
        offers: offers_tx,
        answers: answers_rx,
        asked: asked.clone(),
        out: false,
    };
    let taker = Taker {
        offers: offers_rx,
        answers: answers_tx,
        asked,
        held: None,
    };
    (giver, taker)
}

impl<S> Giver<S> {
    /// The last tick the tick thread asked for, or `None` before it first
    /// asked. An offer for a later tick can still be taken.
    pub fn asked(&self) -> Option<u64> {
        self.asked.0.load(Ordering::Relaxed).checked_sub(1)
    }

    /// Whether an offer is out without an answer yet.
    pub fn out(&self) -> bool {
        self.out
    }

    /// Whether the tick thread closed the slot: no offer is taken any
    /// more, so the replay ends.
    pub fn closed(&self) -> bool {
        self.asked.0.load(Ordering::Acquire) == CLOSED
    }

    /// Offers `state` for tick `at`. Panics while an earlier offer has no
    /// answer yet.
    pub fn offer(&mut self, at: u64, state: Box<S>) {
        assert!(!self.out, "an offer is out");
        // Empty: the tick thread popped the earlier offer before it
        // answered it.
        let pushed = self.offers.push(Offer { at, state });
        assert!(pushed.is_ok(), "the offer ring is empty");
        self.out = true;
    }

    /// The answer to the offer out, once the tick thread gave it.
    pub fn answer(&mut self) -> Option<Answer<S>> {
        let answer = self.answers.pop()?;
        self.out = false;
        Some(answer)
    }
}

impl<S> Taker<S> {
    /// Asks for the state of tick `k`: true when the offer for `k`
    /// replaced `state`, which tick `k` then runs on. Asked in tick order.
    pub fn take(&mut self, k: u64, state: &mut Box<S>) -> bool {
        self.asked.0.store(k.saturating_add(1), Ordering::Relaxed);
        if self.held.is_none() {
            self.held = self.offers.pop();
        }
        let answer = match self.held.take() {
            None => return false,
            Some(offer) if offer.at > k => {
                self.held = Some(offer);
                return false;
            }
            Some(offer) if offer.at == k => Answer::Taken(mem::replace(state, offer.state)),
            Some(offer) => Answer::Missed(offer),
        };
        let taken = matches!(answer, Answer::Taken(_));
        if let Err(answer) = self.answers.push(answer) {
            // Never: the answer ring is empty while an offer is out.
            // Forgotten, since dropping it would free on this thread.
            mem::forget(answer);
        }
        taken
    }

    /// Closes the slot for good, at a reset plan: the offer held goes
    /// back as missed, and no later one is taken. Not asked again after.
    pub fn close(&mut self) {
        self.asked.0.store(CLOSED, Ordering::Release);
        if self.held.is_none() {
            self.held = self.offers.pop();
        }
        if let Some(offer) = self.held.take()
            && let Err(answer) = self.answers.push(Answer::Missed(offer))
        {
            // Never, as in `take`.
            mem::forget(answer);
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn the_tick_thread_takes_an_offer_at_its_tick_only() {
        let (mut giver, mut taker) = slot();
        let mut live = Box::new(0);
        assert_eq!(giver.asked(), None);
        assert!(!taker.take(3, &mut live));
        assert_eq!(giver.asked(), Some(3));
        giver.offer(5, Box::new(5));
        assert!(!taker.take(4, &mut live), "tick 5 is not asked for yet");
        assert!(giver.answer().is_none());
        assert!(taker.take(5, &mut live));
        assert_eq!(*live, 5);
        assert!(matches!(giver.answer(), Some(Answer::Taken(old)) if *old == 0));
        assert!(!taker.take(6, &mut live));
        assert_eq!(*live, 5);
    }

    // A reset plan closes the slot: the offer held goes back, so the
    // replay thread drops it off the tick thread, and the replay ends.
    #[test]
    fn a_closed_slot_hands_the_offer_back_and_ends_the_replay() {
        let (mut giver, mut taker) = slot();
        let mut live = Box::new(0);
        assert!(!taker.take(3, &mut live));
        giver.offer(5, Box::new(5));
        assert!(!taker.take(4, &mut live));
        assert!(!giver.closed());
        taker.close();
        assert!(giver.closed());
        assert!(matches!(giver.answer(), Some(Answer::Missed(o)) if o.at == 5 && *o.state == 5));
        assert_eq!(*live, 0);
    }

    // An offer that reaches the tick thread after its tick goes back with
    // its state, and the replay thread may offer again.
    #[test]
    fn an_offer_the_tick_thread_passed_comes_back() {
        let (mut giver, mut taker) = slot();
        let mut live = Box::new(0);
        assert!(!taker.take(5, &mut live));
        giver.offer(5, Box::new(5));
        assert!(!taker.take(6, &mut live));
        assert_eq!(*live, 0);
        let Some(Answer::Missed(offer)) = giver.answer() else {
            panic!("the offer comes back");
        };
        assert_eq!((offer.at, *offer.state), (5, 5));
        giver.offer(7, offer.state);
        assert!(taker.take(7, &mut live));
        assert_eq!(*live, 5);
    }

    #[test]
    #[should_panic(expected = "an offer is out")]
    fn one_offer_is_out_at_a_time() {
        let (mut giver, _taker) = slot();
        giver.offer(1, Box::new(1));
        giver.offer(2, Box::new(2));
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;

    // Whatever the interleaving, the tick thread takes the state at the
    // offer's tick or not at all, and the offer is answered once: taken,
    // with the state replaced, or missed, with the state intact.
    #[test]
    fn an_offer_is_taken_at_its_tick_or_comes_back() {
        loom::model(|| {
            let (mut giver, mut taker) = slot::<u32>();
            let tick = loom::thread::spawn(move || {
                let mut live = Box::new(0);
                let handed: Vec<u64> = (0..3).filter(|&k| taker.take(k, &mut live)).collect();
                (handed, live, taker)
            });
            giver.offer(1, Box::new(1));
            let (handed, mut live, mut taker) = tick.join().unwrap();
            // A later tick answers an offer that arrived after tick 2.
            let late = taker.take(3, &mut live);
            assert!(!late);
            match giver.answer() {
                Some(Answer::Taken(old)) => {
                    assert_eq!(handed, [1]);
                    assert_eq!((*old, *live), (0, 1));
                }
                Some(Answer::Missed(offer)) => {
                    assert!(handed.is_empty());
                    assert_eq!((offer.at, *offer.state, *live), (1, 1, 0));
                }
                None => panic!("every offer is answered"),
            }
            assert!(giver.answer().is_none());
        });
    }

    // The replay's side as `replay::run` drives it: it offers the state
    // for tick `at` only while the tick thread last asked below `at`, and
    // a missed offer comes back with the ask already at or past its tick,
    // since the tick thread stores the ask before it answers. The replay
    // then holds the state for the tick after the ask. Whatever the
    // interleaving, the state is taken once at most, at the tick offered.
    #[test]
    fn a_missed_offer_comes_back_behind_the_ask() {
        loom::model(|| {
            let (mut giver, mut taker) = slot::<u32>();
            let tick = loom::thread::spawn(move || {
                let mut live = Box::new(0);
                let handed: Vec<u64> = (0..3).filter(|&k| taker.take(k, &mut live)).collect();
                (handed, live, taker)
            });
            let mut held = Some((1, Box::new(1)));
            let mut offered = Vec::new();
            let mut out = false;
            let answered = |answer: Answer<u32>, asked: Option<u64>| match answer {
                Answer::Missed(offer) => {
                    let asked = asked.expect("asked before it answered");
                    assert!(asked >= offer.at, "{} missed at ask {asked}", offer.at);
                    Some((asked + 1, offer.state))
                }
                Answer::Taken(old) => {
                    assert_eq!(*old, 0);
                    None
                }
            };
            for _ in 0..3 {
                match held.take() {
                    Some((at, state)) if giver.asked().is_some_and(|a| a < at) => {
                        giver.offer(at, state);
                        offered.push(at);
                        out = true;
                    }
                    Some(back) => held = Some(back),
                    None if out => {
                        if let Some(answer) = giver.answer() {
                            held = answered(answer, giver.asked());
                            out = false;
                        }
                    }
                    None => {}
                }
                loom::thread::yield_now();
            }
            let (mut handed, mut live, mut taker) = tick.join().unwrap();
            // Every offer is for a tick past an ask, so at most 3: the ask
            // for 3 answers the one still out.
            if taker.take(3, &mut live) {
                handed.push(3);
            }
            if out {
                let answer = giver.answer().expect("the ask for 3 answers it");
                answered(answer, giver.asked());
            }
            assert!(giver.answer().is_none());
            assert!(handed.len() <= 1);
            if let [at] = handed[..] {
                assert!(offered.contains(&at));
                assert_eq!(*live, 1);
            } else {
                assert_eq!(*live, 0);
            }
        });
    }
}
