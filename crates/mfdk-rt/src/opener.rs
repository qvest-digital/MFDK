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
//! new flow. Where several inputs read that flow, each is detached so, and
//! it is opened once the last of them let go.
//!
//! ```text
//! tick thread                         opener
//!   stalled  -- (input, inode, held) ->  data file changed, held:
//!            <- detach --------------
//!   reader handed back ------------->
//!   no reader -- (input, 0, free) --->   takes it, releases the reader,
//!                                        opens the flow at its rate,
//!                                        sizes the slot
//!            <- reader, slot ---------
//!   swaps them in, hands back the old ones
//! ```
//!
//! An input routed to another flow reads it from a tick the reducer
//! announces ahead ([`Feeder::announce`](crate::params::Feeder::announce)).
//! The opener opens that flow beside the one the input still reads and
//! hands it over ahead of the tick; a flow not there yet is looked for
//! again every 100 ms, and so is one opened, until the tick: created again
//! meanwhile, it is taken back and opened anew once its old reader is
//! released. Requests and answers name their route by its apply
//! point, so an answer for a route the input left is not taken.

// The opener thread runs off RT: it opens flows and sleeps between polls.
#![allow(clippy::disallowed_methods)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use mfdk_mxl::domain::Absent;

use crate::lane::{Answer, InputSpec, OpenerEnd, Request, Spent, data_inode, open};
use crate::params::Route;
use crate::ring::Consumer;

/// How long the opener sleeps when there is nothing to do.
const IDLE: Duration = Duration::from_millis(10);

/// How long the opener waits before it looks again for a flow to open
/// ahead.
const AHEAD: Duration = Duration::from_millis(100);

/// The routes an input's opener knows at most: the one it reads by, those
/// announced after it, and some a cancel left behind.
const KNOWN: usize = 8;

/// The routes announced for an input, oldest first, the one it started
/// with included.
struct Routes {
    known: Vec<Route>,
    /// The apply point of the newest one, while it is not handed over.
    due: Option<u64>,
    /// The apply point and the data file of the flow handed over for it.
    handed: Option<(u64, u64)>,
    /// The same once it was taken back, until its reader is released.
    back: Option<(u64, u64)>,
    /// The earliest apply point announced since the tick thread was last
    /// told to hand back what it holds from one on.
    drop: Option<u64>,
}

impl Routes {
    fn new(spec: &InputSpec) -> Self {
        Routes {
            known: vec![Route {
                at: 0,
                flow: Some(spec.flow.clone()),
            }],
            due: None,
            handed: None,
            back: None,
            drop: None,
        }
    }

    /// Takes an announced route, which replaces every one it knows from
    /// the same apply point on: what the tick thread holds for those goes
    /// back, also while the route's own flow is not there. A route
    /// announced without a flow has nothing to open, and one announced
    /// again, the one in force as a later one was cancelled, is open or
    /// asked for already: only what was opened for later ones goes back.
    fn announced(&mut self, route: Route) {
        let again = self.known.contains(&route);
        let from = route.at + u64::from(again);
        self.drop = Some(self.drop.map_or(from, |at| at.min(from)));
        self.due = (!again).then_some(route.at);
        (self.handed, self.back) = (None, None);
        self.known.retain(|r| r.at < from);
        if !again {
            self.known.push(route);
        }
        if self.known.len() > KNOWN {
            self.known.remove(0);
        }
    }

    /// Whether the flow handed over is to be taken back, its data file
    /// being `found` now: another file means the flow was created again. 0
    /// is no file, and the reader stays until there is one.
    fn recreated(&mut self, found: u64) -> Option<u64> {
        let (at, _) = (self.handed).filter(|(_, inode)| found != 0 && found != *inode)?;
        self.back = self.handed.take();
        Some(at)
    }

    /// The reader of data file `inode` was released unread: the route it
    /// was taken back from is opened again.
    fn released(&mut self, inode: u64) {
        if let Some((at, _)) = self.back.take_if(|(_, i)| *i == inode) {
            self.due = Some(at);
        }
    }

    /// The flow of the route from `at`, dropping the ones left before it.
    fn flow(&mut self, at: u64) -> Option<String> {
        if let Some(i) = self.known.iter().position(|r| r.at == at) {
            self.known.drain(..i);
        }
        let route = self.known.iter().find(|r| r.at == at);
        route.and_then(|r| r.flow.clone())
    }
}

/// Serves `end` until `stop` is set. An open refused is reported once per
/// input and cause, until the input opens a flow.
pub fn run(mut end: OpenerEnd<'_, '_>, stop: &AtomicBool) {
    let mut reported = vec![None; end.inputs.len()];
    let mut routes: Vec<Routes> = end.inputs.iter().map(Routes::new).collect();
    let mut look = Instant::now();
    let mut released = Vec::new();
    while !stop.load(Ordering::Acquire) {
        let request = take(
            || end.requests.pop(),
            &mut end.spent,
            |spent| {
                if let Spent::Opened(opened) = &spent {
                    released.push(opened.inode);
                }
                release(spent);
            },
        );
        for inode in released.drain(..) {
            routes.iter_mut().for_each(|r| r.released(inode));
        }
        // After the request, so the route it names is known.
        while let Some((input, route)) = end.routes.pop() {
            if let Some(r) = routes.get_mut(input) {
                r.announced(route);
                look = Instant::now();
            }
        }
        if Instant::now() >= look {
            look = Instant::now() + AHEAD;
            open_ahead(&mut end, &mut routes);
        }
        let Some(Request {
            input,
            at,
            inode,
            held,
        }) = request
        else {
            std::thread::sleep(IDLE);
            continue;
        };
        let spec = &mut end.inputs[input];
        spec.flow = routes[input].flow(at).unwrap_or_default();
        let spec = &*spec;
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
                // Another input still holds the old one: asked again next
                // tick, as after a detach, it opens once that is released.
                Err(Absent::Replaced) => Answer::Detach,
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
            end.answers.push((input, at, answer)).is_ok(),
            "an answer ring full"
        );
    }
}

/// Opens the flow of each route announced and not handed over, and hands
/// it to the tick thread, or that there is none to hold. One not there, or
/// refused, is tried again at the next look.
fn open_ahead(end: &mut OpenerEnd<'_, '_>, routes: &mut [Routes]) {
    for (input, r) in routes.iter_mut().enumerate() {
        // Before anything is opened: a cancelled route's reader of a flow
        // created again since keeps every input from opening it.
        if let Some(at) = r.drop {
            if end.aheads.push((input, at, None)).is_err() {
                continue;
            }
            r.drop = None;
        }
        if let Some((at, _)) = r.handed {
            let flow = r.known.iter().find(|k| k.at == at);
            let flow = flow.and_then(|k| k.flow.as_deref()).unwrap_or_default();
            let found = data_inode(end.domain, flow);
            // libmxl holds one reader per flow, so the lane gives the old
            // one back first; one it reads by now stays with it.
            let kept = r.handed;
            if let Some(at) = r.recreated(found)
                && end.aheads.push((input, at, None)).is_err()
            {
                (r.handed, r.back) = (kept, None);
            }
        }
        let Some(at) = r.due else { continue };
        let route = r.known.iter().find(|k| k.at == at);
        let opened = match route.and_then(|k| k.flow.as_ref()) {
            None => None,
            Some(flow) => {
                let mut spec = end.inputs[input].clone();
                spec.flow.clone_from(flow);
                let inode = data_inode(end.domain, flow);
                let opened = (inode != 0).then(|| {
                    open(end.domain, &spec, end.rate, end.block, inode, &end.unlocked).ok()
                });
                let Some(opened) = opened.flatten() else {
                    continue;
                };
                Some(opened)
            }
        };
        // A full ring drops what was opened, and the next look opens it
        // again.
        let handed = opened.as_ref().map(|o| (at, o.inode));
        if end.aheads.push((input, at, opened)).is_ok() {
            (r.due, r.handed) = (None, handed);
        }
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
        Spent::Flow(flow) => drop(flow),
        Spent::Opened(opened) => drop(opened),
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::ring::ring;

    // A request names its route by the apply point, so it opens that
    // route's flow while a later one is announced. A cancel announces the
    // route in force again, which hands back what was opened for the one
    // cancelled and nothing else.
    #[test]
    fn a_request_opens_the_flow_of_the_route_it_names() {
        let route = |at, flow: Option<&str>| Route {
            at,
            flow: flow.map(str::to_owned),
        };
        let mut r = Routes {
            known: vec![route(0, Some("a"))],
            due: None,
            handed: None,
            back: None,
            drop: None,
        };
        r.announced(route(100, Some("b")));
        assert_eq!(r.due, Some(100));
        assert_eq!(r.flow(0).as_deref(), Some("a"));
        r.announced(route(0, Some("a")));
        assert_eq!((r.due, r.drop), (None, Some(1)));
        assert_eq!(r.known, [route(0, Some("a"))]);
        r.announced(route(200, None));
        assert_eq!(r.flow(200), None);
        assert_eq!(r.known, [route(200, None)]);
        // Routes no request ever names do not pile up.
        (201..300).for_each(|at| r.announced(route(at, Some("a"))));
        assert_eq!(r.known.len(), KNOWN);
        assert_eq!(r.flow(299).as_deref(), Some("a"));
    }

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
