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
//! it is opened once the last of them let go. A head that stands still over
//! the data file the input reads can be a flow whose data a mount stopped
//! bringing, and brings again only once a process opens the flow. The input's
//! own reader stays, so the opener has the ring opened beside it, by an
//! [`Asker`](mfdk_mxl::ask::Asker), and that reader goes on once the head
//! moves.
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
//! again every 100 ms, and looked up by name every 5 s on a thread of its
//! own ([`Asker`](mfdk_mxl::ask::Asker)), since a mount may bring it only then. One opened is
//! looked for every 100 ms too, until the tick: created again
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
            if found != 0 {
                end.asker.ask(end.domain.flow_path(&spec.flow));
            }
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
                if inode == 0 {
                    end.asker.ask(end.domain.flow_path(flow));
                }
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
    use mfdk_describe::describe::Fill;
    use mfdk_mxl::ask::Asker;
    use mfdk_mxl::domain::Domain;
    use mfdk_mxl::flow::{Essence, FlowDef, Format};
    use mfdk_time::Rate;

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

    const NEXT: &str = "7c1f6a52-2f0e-4f43-9d0a-1f3f6f5f7b11";

    fn libmxl() -> mxl_sys::Libmxl {
        let runtime = std::env::var("MFDK_DOMAIN_RUNTIME").unwrap();
        let lib = std::path::Path::new(&runtime).join("lib/libmxl.so.1");
        // SAFETY: the path names libmxl, whose initialisers need nothing
        // from the caller.
        unsafe { mxl_sys::Libmxl::new(lib) }.unwrap()
    }

    fn rate() -> Rate {
        Rate::new(50, 1).unwrap()
    }

    /// Flow [`NEXT`].
    fn next() -> FlowDef {
        FlowDef {
            id: NEXT.into(),
            label: "next".into(),
            group_hint: "test:next".into(),
            lateness: None,
            its_shift: Vec::new(),
            ordered_merge: false,
            rate: rate(),
            essence: Essence::Data { max_bytes: 16 },
        }
    }

    /// The end of an opener on `domain` whose one input reads `flow`.
    fn end<'d, 'l>(domain: &'d Domain<'l>, flow: &str, asker: Asker) -> OpenerEnd<'d, 'l> {
        let spec = InputSpec {
            name: "in".into(),
            flow: flow.into(),
            format: Format::Data,
            events: false,
            rate: rate(),
            offset: 0,
            floor: None,
            fill: Fill::None,
            constant: vec![],
            channels: 0,
            formats: vec![],
            frame: None,
        };
        OpenerEnd {
            domain,
            inputs: vec![spec],
            rate: rate(),
            block: 1,
            requests: ring(1).1,
            answers: ring(1).0,
            aheads: ring(1).0,
            routes: ring(1).1,
            spent: ring(1).1,
            refused: ring(1).0,
            unlocked: Default::default(),
            asker,
        }
    }

    // The flow of a route announced ahead, on a mount that brings it only
    // once it is looked up by name, stood in for by a lookup that moves it
    // into the domain: the opener hands it to the tick thread. The deadline
    // only ends a stuck test.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_routed_flow_a_mount_brings_only_by_name_is_opened_ahead() {
        let libmxl = libmxl();
        let root = tempfile::tempdir_in("/dev/shm").unwrap();
        let (dir, aside) = (root.path().join("domain"), root.path().join("flow"));
        std::fs::create_dir(&dir).unwrap();
        let domain = Domain::open(&libmxl, &dir).unwrap();
        let writer = domain.grain_writer(&next()).unwrap();
        std::fs::rename(domain.flow_path(NEXT), &aside).unwrap();
        let asker = Asker::new(move |file| {
            std::fs::rename(&aside, file.parent().unwrap()).unwrap();
        });
        let mut end = end(&domain, "", asker);
        let (aheads, mut handed) = ring(2);
        end.aheads = aheads;
        let mut routes = [Routes::new(&end.inputs[0])];
        routes[0].announced(Route {
            at: 100,
            flow: Some(NEXT.into()),
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        while routes[0].handed.is_none() {
            assert!(Instant::now() < deadline, "the flow was not opened");
            open_ahead(&mut end, &mut routes);
            std::thread::sleep(IDLE);
        }
        // What was held for an earlier route goes back first.
        assert!(matches!(handed.pop(), Some((0, 100, None))));
        assert!(matches!(handed.pop(), Some((0, 100, Some(_)))));
        drop((end, handed, writer));
    }

    // A mount can stop bringing the data of a flow an input reads and leave
    // its files: the head stands still over the same data file. The opener
    // asks for the flow, and the input keeps its reader.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_flow_whose_head_stands_still_is_asked_for() {
        let libmxl = libmxl();
        let root = tempfile::tempdir_in("/dev/shm").unwrap();
        let domain = Domain::open(&libmxl, root.path()).unwrap();
        let _writer = domain.grain_writer(&next()).unwrap();
        let (tx, asked) = std::sync::mpsc::channel();
        let asker = Asker::new(move |file| tx.send(file.to_owned()).unwrap());
        let mut end = end(&domain, NEXT, asker);
        let (mut requests, taken) = ring(1);
        let (given, mut answers) = ring(1);
        (end.requests, end.answers) = (taken, given);
        let request = Request {
            input: 0,
            at: 0,
            inode: data_inode(&domain, NEXT),
            held: true,
        };
        assert!(requests.push(request).is_ok());
        let stop = AtomicBool::new(false);
        let (file, answer) = std::thread::scope(|s| {
            s.spawn(|| run(end, &stop));
            let file = asked.recv_timeout(Duration::from_secs(20));
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut answer = None;
            while answer.is_none() && Instant::now() < deadline {
                answer = answers.pop();
                std::thread::sleep(IDLE);
            }
            stop.store(true, Ordering::Release);
            (file, answer)
        });
        assert_eq!(file, Ok(domain.flow_path(NEXT).join("flow_def.json")));
        assert!(matches!(answer, Some((0, 0, Answer::Unchanged))));
    }
}
