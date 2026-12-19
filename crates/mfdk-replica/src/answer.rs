//! The answer the receiving replica gives a client for its command.
//!
//! A command is answered once its apply point is final on this replica:
//! when it commits held in time, or else when the leader's decision on it
//! commits. A restamped command waits again for its new point. An answer
//! given in time can still be revised: a decision moves or voids a
//! command nobody had applied yet, and then the client gets the revised
//! answer. Once this replica processed past a command's apply point the
//! answer stands for good, also against a fault verdict that voids the
//! command afterwards. A client that asked to wait for the output
//! gets its answer only once the output flow consumers read holds the tick
//! with the apply point.
//! A cancel moves the same way and is answered once the timeline reaches
//! it: cancelled, or `too_late` when its target applied first.
//!
//! ```text
//! admitted --held in time--> final --answer--> (revised by a decision)
//!          --unresolved----> decided: stands -> final
//!                                     restamp -> admitted at the new point
//!                                     void -> refused
//! ```

use std::collections::BTreeMap;

use crate::admission::Admitted;
use crate::decide::Stage;
use crate::entry::{CommandId, Verdict};
use crate::timeline::Slot;

/// What the client waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    /// The apply point being final.
    Scheduled,
    /// The output flow consumers read holds the tick with the apply point.
    Observed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// It applies at this TAI instant.
    Scheduled(u64),
    Refused(&'static str),
    /// Refused `locked`: the command `by`, applying at `at`, locks what it
    /// sets.
    Locked {
        by: CommandId,
        at: u64,
    },
    /// A cancel that removed its target.
    Cancelled,
    /// A resend of this command, which stands for it.
    Duplicate(CommandId),
    /// The answer given earlier no longer holds; this one does.
    Revised(Box<Answer>),
}

struct Waiting {
    wait: Wait,
    slot: Slot,
    /// The apply point is final on this replica.
    fixed: bool,
    /// The apply point last answered.
    answered: Option<u64>,
    /// A cancel: answered once it takes effect, not at its apply point.
    cancel: bool,
}

/// The commands this replica received and has not answered for good.
#[derive(Default)]
pub struct Answers {
    waiting: BTreeMap<CommandId, Waiting>,
    out: Vec<(CommandId, Answer)>,
}

impl Answers {
    /// A command this replica received committed with `outcome`, at `slot`
    /// if admitted.
    pub fn admitted(&mut self, id: CommandId, outcome: Admitted, slot: Slot, wait: Wait) {
        match outcome {
            Admitted::Yes | Admitted::Cancels(_) => {
                let w = Waiting {
                    wait,
                    slot,
                    fixed: false,
                    answered: None,
                    cancel: matches!(outcome, Admitted::Cancels(_)),
                };
                self.waiting.insert(id, w);
            }
            Admitted::Duplicate(of) => self.out.push((id, Answer::Duplicate(of))),
            Admitted::Refused(code) => self.out.push((id, Answer::Refused(code))),
            Admitted::Locked { by, at } => self.out.push((id, Answer::Locked { by, at })),
        }
    }

    /// The cancel `id` took effect at its apply point: it `removed` its
    /// target, or the target applied first and it is too late.
    pub fn cancel_took(&mut self, id: CommandId, removed: bool) {
        if self.waiting.remove(&id).is_some() {
            let answer = match removed {
                true => Answer::Cancelled,
                false => Answer::Refused("too_late"),
            };
            self.out.push((id, answer));
        }
    }

    /// A cancel removed command `id`: refused `cancelled`, as a revision
    /// when it was answered.
    pub fn cancelled(&mut self, id: CommandId) {
        if let Some(w) = self.waiting.remove(&id) {
            self.refuse(id, "cancelled", w.answered.is_some());
        }
    }

    /// This replica holds the entry at log index `index` in time: the
    /// apply points of its commands are final here.
    pub fn held_in_time(&mut self, index: u64) {
        for w in self.waiting.values_mut().filter(|w| w.slot.1 == index) {
            w.fixed = true;
        }
        self.answer(None);
    }

    /// The decision the entry at `index` holds on the entry at `of`
    /// committed.
    pub fn decided(&mut self, index: u64, of: u64, verdicts: &[Verdict]) {
        let mut voided = Vec::new();
        for (id, w) in self.waiting.iter_mut().filter(|(_, w)| w.slot.1 == of) {
            match verdicts.get(w.slot.2 as usize) {
                Some(Verdict::Stands) | None => w.fixed = true,
                Some(Verdict::Restamp { apply_ns, .. }) => {
                    w.slot = (*apply_ns, index, w.slot.2);
                    w.fixed = false;
                }
                Some(Verdict::Void(why)) => voided.push((*id, *why, w.answered.is_some())),
            }
        }
        for (id, why, answered) in voided {
            self.waiting.remove(&id);
            self.refuse(id, why.reason(), answered);
        }
        self.answer(None);
    }

    /// The leader's verdict on the command at `position` of the entry at
    /// `of`, which an engine voter faulted on, committed: `void` names the
    /// stage it is voided for, `None` lets it stand.
    pub fn fault_verdict(&mut self, of: u64, position: u32, void: Option<Stage>) {
        let at = |w: &Waiting| w.slot.1 == of && w.slot.2 == position;
        let Some((&id, w)) = self.waiting.iter_mut().find(|(_, w)| at(w)) else {
            return;
        };
        match void {
            None => w.fixed = true,
            Some(stage) => {
                let answered = w.answered.is_some();
                self.waiting.remove(&id);
                self.refuse(id, stage.reason(), answered);
            }
        }
        self.answer(None);
    }

    fn refuse(&mut self, id: CommandId, reason: &'static str, answered: bool) {
        let refused = Answer::Refused(reason);
        let answer = if answered {
            Answer::Revised(Box::new(refused))
        } else {
            refused
        };
        self.out.push((id, answer));
    }

    /// The output flow consumers read holds the ticks with apply points up
    /// to `t`: its head index passed them. Fed from that flow, not from
    /// this replica's own commits, so a withdrawn replica answers too.
    pub fn observed(&mut self, t: u64) {
        self.answer(Some(t));
    }

    /// This replica processed past `t`: answers given for apply points up
    /// to it stand for good.
    pub fn processed(&mut self, t: u64) {
        self.waiting
            .retain(|_, w| !(w.answered.is_some_and(|a| a == w.slot.0) && w.slot.0 <= t));
    }

    /// The answers due since the last call.
    pub fn take(&mut self) -> Vec<(CommandId, Answer)> {
        std::mem::take(&mut self.out)
    }

    fn answer(&mut self, observed: Option<u64>) {
        for (id, w) in &mut self.waiting {
            let due = !w.cancel
                && w.fixed
                && w.answered != Some(w.slot.0)
                && (w.wait == Wait::Scheduled || observed.is_some_and(|t| w.slot.0 <= t));
            if !due {
                continue;
            }
            let scheduled = Answer::Scheduled(w.slot.0);
            let answer = match w.answered {
                Some(_) => Answer::Revised(Box::new(scheduled)),
                None => scheduled,
            };
            w.answered = Some(w.slot.0);
            self.out.push((*id, answer));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::Void;

    const ID: CommandId = CommandId([1; 16]);
    const A: u64 = 1_000;

    fn answers(wait: Wait) -> Answers {
        let mut a = Answers::default();
        a.admitted(ID, Admitted::Yes, (A, 5, 0), wait);
        a
    }

    #[test]
    fn a_command_held_in_time_is_answered_at_its_commit() {
        let mut a = answers(Wait::Scheduled);
        assert!(a.take().is_empty());
        a.held_in_time(4);
        assert!(a.take().is_empty(), "another entry");
        a.held_in_time(5);
        assert_eq!(a.take(), [(ID, Answer::Scheduled(A))]);
        a.held_in_time(5);
        assert!(a.take().is_empty(), "answered once");
    }

    #[test]
    fn an_unresolved_command_is_answered_after_its_decision() {
        let mut a = answers(Wait::Scheduled);
        a.decided(9, 5, &[Verdict::Stands]);
        assert_eq!(a.take(), [(ID, Answer::Scheduled(A))]);

        let mut a = answers(Wait::Scheduled);
        let restamp = Verdict::Restamp {
            apply_ns: 2 * A,
            count: 1,
        };
        a.decided(9, 5, &[restamp]);
        assert!(a.take().is_empty(), "the new point is not final yet");
        a.held_in_time(9);
        assert_eq!(a.take(), [(ID, Answer::Scheduled(2 * A))]);

        let mut a = answers(Wait::Scheduled);
        a.decided(9, 5, &[Verdict::Void(Void::Late)]);
        assert_eq!(a.take(), [(ID, Answer::Refused("command_late"))]);
    }

    // Answered in time here, the command was unresolved elsewhere and
    // nobody had applied it: the decision revises the answer.
    #[test]
    fn a_decision_revises_an_answer_given_in_time() {
        let mut a = answers(Wait::Scheduled);
        a.held_in_time(5);
        a.take();
        let restamp = Verdict::Restamp {
            apply_ns: 2 * A,
            count: 1,
        };
        a.decided(9, 5, &[restamp]);
        a.held_in_time(9);
        let revised = Answer::Revised(Box::new(Answer::Scheduled(2 * A)));
        assert_eq!(a.take(), [(ID, revised)]);
        a.decided(12, 9, &[Verdict::Void(Void::Superseded)]);
        let refused = Answer::Revised(Box::new(Answer::Refused("superseded")));
        assert_eq!(a.take(), [(ID, refused)]);
    }

    // A command voided for a fault is refused with the stage's reason,
    // after an answer given in time too; one that stands is answered at
    // its point. A verdict on another position of the entry leaves it.
    #[test]
    fn a_fault_verdict_answers_by_its_stage() {
        let mut a = answers(Wait::Scheduled);
        a.fault_verdict(5, 1, Some(Stage::Process));
        assert!(a.take().is_empty(), "another position");
        a.fault_verdict(5, 0, None);
        assert_eq!(a.take(), [(ID, Answer::Scheduled(A))]);

        let mut a = answers(Wait::Scheduled);
        a.fault_verdict(5, 0, Some(Stage::Reduce));
        assert_eq!(a.take(), [(ID, Answer::Refused("reduce_fault"))]);

        let mut a = answers(Wait::Scheduled);
        a.held_in_time(5);
        a.take();
        a.fault_verdict(5, 0, Some(Stage::Derive));
        let refused = Answer::Revised(Box::new(Answer::Refused("derive_fault")));
        assert_eq!(a.take(), [(ID, refused)]);
    }

    #[test]
    fn an_answer_stands_for_good_once_processed_past_its_apply_point() {
        let mut a = answers(Wait::Scheduled);
        a.held_in_time(5);
        a.take();
        a.processed(A - 1);
        a.decided(9, 5, &[Verdict::Void(Void::Late)]);
        assert_eq!(a.take().len(), 1, "still revisable before A");
        let mut a = answers(Wait::Scheduled);
        a.held_in_time(5);
        a.take();
        a.processed(A);
        a.decided(9, 5, &[Verdict::Void(Void::Late)]);
        assert!(a.take().is_empty());
    }

    #[test]
    fn a_client_waiting_for_the_output_is_answered_once_its_tick_committed() {
        let mut a = answers(Wait::Observed);
        a.held_in_time(5);
        assert!(a.take().is_empty());
        a.observed(A - 1);
        assert!(a.take().is_empty());
        a.observed(A);
        assert_eq!(a.take(), [(ID, Answer::Scheduled(A))]);
    }

    // A lock refusal is answered at once and names the command holding
    // it. A cancel is answered once it takes effect, not at its apply
    // point, and its target's answer is revised to `cancelled`; one that
    // came too late says so.
    #[test]
    fn a_cancel_is_answered_when_it_takes_effect_and_revises_its_target() {
        let mut a = answers(Wait::Scheduled);
        a.held_in_time(5);
        assert_eq!(a.take(), [(ID, Answer::Scheduled(A))]);
        let (holder, cancel) = (CommandId([2; 16]), CommandId([3; 16]));
        let locked = Admitted::Locked { by: holder, at: A };
        a.admitted(holder, locked, (A, 6, 0), Wait::Scheduled);
        a.admitted(
            cancel,
            Admitted::Cancels((A, 5, 0)),
            (A, 6, 1),
            Wait::Scheduled,
        );
        a.held_in_time(6);
        let locked = (holder, Answer::Locked { by: holder, at: A });
        assert_eq!(a.take(), [locked], "the cancel waits for its effect");
        a.cancel_took(cancel, true);
        a.cancelled(ID);
        let revised = Answer::Revised(Box::new(Answer::Refused("cancelled")));
        assert_eq!(a.take(), [(cancel, Answer::Cancelled), (ID, revised)]);
        a.held_in_time(5);
        assert!(a.take().is_empty(), "no longer waiting");
        let late = CommandId([4; 16]);
        a.admitted(
            late,
            Admitted::Cancels((A, 5, 0)),
            (A, 7, 0),
            Wait::Scheduled,
        );
        a.cancel_took(late, false);
        assert_eq!(a.take(), [(late, Answer::Refused("too_late"))]);
    }

    #[test]
    fn refusals_and_duplicates_are_answered_at_once() {
        let mut a = Answers::default();
        let other = CommandId([2; 16]);
        a.admitted(ID, Admitted::Duplicate(other), (A, 5, 0), Wait::Observed);
        a.admitted(
            other,
            Admitted::Refused("schedule_full"),
            (A, 5, 1),
            Wait::Scheduled,
        );
        let answers = [
            (ID, Answer::Duplicate(other)),
            (other, Answer::Refused("schedule_full")),
        ];
        assert_eq!(a.take(), answers);
    }
}
