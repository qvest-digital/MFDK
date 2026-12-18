//! The opener: a thread of normal priority that opens the readers of a
//! lane's inputs, which the tick thread must not do itself, and releases
//! what the tick thread hands back.
//!
//! The tick thread asks for an input whose flow has no reader, or whose
//! head has not moved for the stall time: at least 2 s and 50 ticks. It
//! asks again only once the opener answered, and not before another
//! stall time unless the answer was detach, so a flow is never opened
//! twice. The opener acts when the flow's data file is there and is not
//! the one the input reads, as with a flow deleted and created again. A
//! libmxl instance holds one reader per flow id, so the input's old
//! reader goes first: the opener answers detach, the tick thread hands
//! the reader back between two ticks and asks again, and the opener
//! takes that request and then releases the reader, before it opens the
//! new flow.
//!
//! ```text
//! tick thread                         opener
//!   stalled  -- (input, inode, held) ->  data file changed, held:
//!            <- detach --------------
//!   reader handed back ------------->
//!   no reader -- (input, 0, free) --->   takes it, releases the reader,
//!                                        opens the flow at its rate,
//!                                        sizes the slot and the silence
//!            <- reader, slot, silence -
//!   swaps them in, hands back the old ones
//! ```

// The opener thread runs off RT: it opens flows and sleeps between polls.
#![allow(clippy::disallowed_methods)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::lane::{Answer, OpenerEnd, Spent, data_inode, open};
use crate::ring::Consumer;

/// How long the opener sleeps when there is nothing to do.
const IDLE: Duration = Duration::from_millis(10);

/// Serves `end` until `stop` is set. An open refused is reported once per
/// input and cause, until the input opens a flow.
pub fn run(mut end: OpenerEnd<'_, '_>, stop: &AtomicBool) {
    let mut reported = vec![None; end.inputs.len()];
    while !stop.load(Ordering::Acquire) {
        let Some((input, inode, held)) = take(|| end.requests.pop(), &mut end.spent, release)
        else {
            std::thread::sleep(IDLE);
            continue;
        };
        let spec = &end.inputs[input];
        let found = data_inode(end.domain, &spec.flow);
        let answer = if found == 0 || found == inode {
            Answer::Unchanged
        } else if held {
            Answer::Detach
        } else {
            match open(end.domain, spec, end.rate, end.block, found, &end.unlocked) {
                Ok(opened) => {
                    reported[input] = None;
                    Answer::Opened(opened)
                }
                Err(absent) => {
                    if reported[input].as_ref() != Some(&absent)
                        && end.refused.push((input, absent.clone())).is_ok()
                    {
                        reported[input] = Some(absent);
                    }
                    Answer::Unchanged
                }
            }
        };
        // One request per input is unanswered at a time, and the ring
        // holds one answer per input.
        assert!(
            end.answers.push((input, answer)).is_ok(),
            "an answer ring full"
        );
    }
}

/// Takes the next request with `request`, then releases what the tick
/// thread handed back. In that order: the tick thread hands an input's
/// reader back before it asks again, and taking the request makes that
/// hand-back visible here, so the old reader is gone before the flow is
/// reopened. Released the other way round, a hand-back and a request
/// landing between the two would leave the old reader registered, and
/// libmxl would return it for the reopen.
fn take<R, S>(
    request: impl FnOnce() -> Option<R>,
    spent: &mut Consumer<S>,
    mut release: impl FnMut(S),
) -> Option<R> {
    let request = request();
    while let Some(spent) = spent.pop() {
        release(spent);
    }
    request
}

fn release(spent: Spent<'_, '_>) {
    match spent {
        Spent::Reader(reader) => drop(reader),
        Spent::Slot(slot) => drop(slot),
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::ring::ring;

    // The tick thread hands a reader back and asks again just before the
    // opener reads the request: the reader is released before the request
    // is served.
    #[test]
    fn a_reader_handed_back_with_the_request_is_released_first() {
        let (mut handed, mut spent) = ring(2);
        let mut released = false;
        let request = take(
            || {
                assert!(handed.push(()).is_ok());
                Some(0)
            },
            &mut spent,
            |()| released = true,
        );
        assert_eq!(request, Some(0));
        assert!(released, "old reader registered");
    }
}
