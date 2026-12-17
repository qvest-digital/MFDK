//! The opener: a thread of normal priority that opens the readers of a
//! lane's inputs, which the tick thread must not do itself.
//!
//! The tick thread asks for an input whose flow has no reader, or whose
//! head has not moved for the stall time: at least 2 s and 50 ticks. The
//! opener acts when the flow's directory is there and is not the one the
//! input reads, as with a flow deleted and created again. A libmxl
//! instance holds one reader per flow id, so the input's old reader goes
//! first: the opener asks for it, the tick thread hands it back between
//! two ticks, and the opener releases it before it opens the new flow.
//!
//! ```text
//! tick thread                         opener
//!   stalled  -- (input, inode, held) ->  directory changed, held:
//!            <- detach --------------
//!   reader returned ---------------->    released
//!   no reader -- (input, 0, free) --->   opens the flow
//!            <- reader ---------------
//!   swaps it in, reads again
//! ```

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::lane::{OpenerEnd, data_inode};

/// How long the opener sleeps when there is nothing to do.
const IDLE: Duration = Duration::from_millis(10);

/// Serves `end` until `stop` is set.
pub fn run(mut end: OpenerEnd<'_, '_>, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        let Some((input, inode, held)) = end.requests.pop() else {
            while end.returns.pop().is_some() {}
            std::thread::sleep(IDLE);
            continue;
        };
        // A reader handed back before this request is released first.
        while end.returns.pop().is_some() {}
        let (flow, format) = &end.flows[input];
        let found = data_inode(end.domain, flow);
        if found == 0 || found == inode {
            continue;
        }
        // The rings hold one entry per input, and the tick thread takes
        // them every tick; a full ring drops this one, and the request
        // comes again.
        if held {
            let _ = end.opened.push((input, None, found));
        } else if let Ok(reader) = end.domain.reader(flow, *format, end.rate) {
            let _ = end.opened.push((input, Some(reader), found));
        }
    }
}
