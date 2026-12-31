//! The arrival observer: how late each input became readable after the
//! end of what it holds, polled off RT about every millisecond, for the
//! margin each replica reports it needs (`Contact::record_arrival`).
//!
//! An index arrives when it first meets the policy the lane reads its
//! input by: a video grain once all its slices are valid, a data grain
//! once one is, samples once the head has passed them. libmxl records the
//! time of a discrete flow's newest write, but stores the head and the
//! grain's header before it, so a grain found arrived is timed by that
//! record as the next poll reads it: the time of the commit that completed
//! the grain, or of a later one. libmxl records no write time for a
//! continuous flow, so each tick end an audio input's head passed is timed
//! by a clock read after the poll read the head. Every index the head
//! passed between two polls is timed, as far back as the flow's ring holds
//! it; a grain flagged invalid, or still partial once a later one
//! committed, never arrives. Lateness is signed: an index written ahead
//! of the clock arrives before its end, below 0.
//!
//! ```text
//! poll p  --grain i arrived------------> poll p + 1: late = newest write - T(i + 1)
//! poll p  --head passed tick end e-----> late = clock after the head read - T(e)
//!         --(input, late)--> Contact::record_arrival --> margin in reports
//! ```
//!
//! The observer reads on a libmxl instance of its own. libmxl keeps one
//! reader per flow and instance, so a reader on the lane's instance would
//! keep the one the lane's opener releases registered, and the opener's
//! reopen of a flow created again would get the old one back. As the
//! opener does, the observer opens a flow only once a directory listing
//! names it, and lists it again while the input's head stays still, at
//! most every 100 ms: a flow whose data file changed is opened again.
//! While the listing names no flow of an input, the observer has it looked
//! up by name ([`Asker`]) every 5 s on a thread of its own, since a mount
//! may bring a flow to this node only then. The lane's opener lists too, so
//! the flow brought here reaches both.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use mfdk_mxl::ask::Asker;
use mfdk_mxl::domain::{Absent, Domain, Error};
use mfdk_mxl::flow::digest;
use mfdk_mxl::read::{Failure, Reader};
use mfdk_obs::log::{events, log};
use mfdk_replica::observe::LIVENESS_HOLD_NS;
use mfdk_replica::report::InputRecord;
use mfdk_rt::lane::{InputSpec, data_inode, reader};
use mfdk_rt::params::Route;
use mfdk_time::{IndexMath, Mxl, Rate};
use mxl_sys::Libmxl;
use serde_json::Value;

use crate::inputs::Fills;

/// How long an input waits for the next listing of its flow, in ns: one
/// whose flow is not open, or whose head stayed still since the last.
const LIST_NS: u64 = 100_000_000;

/// How often the observer asks which flow each input reads, in ns.
const ROUTE_NS: u64 = 10_000_000;

/// The sleep between two polls.
const POLL: Duration = Duration::from_millis(1);

/// Polls `inputs`, in the lane's order, of a domain at `rate` in ticks of
/// `block`, on a libmxl instance of its own on the domain directory
/// `path`, until `stop`, and hands `record` each arrival as
/// `Arrivals::poll` does, and `seen` what it sees of the inputs
/// ([`Seen`]) each time that changed, once `fills` holds the black grain of
/// each flow in it. `routes` gives what each input reads
/// at an instant, where an activation routed it.
pub fn observe(
    libmxl: &Libmxl,
    path: &Path,
    (inputs, routes): (&[InputSpec], impl Fn(u64) -> Vec<Option<Route>>),
    (rate, block): (Rate, u64),
    stop: &AtomicBool,
    mut record: impl FnMut(u16, u64, i64),
    (fills, mut seen): (&Fills, impl FnMut(&[Seen]) + Send),
) -> Result<(), Error> {
    let domain = Domain::open(libmxl, path)?;
    let math = Mxl::new(libmxl);
    // Reported from a thread of its own: a grain rendered between two polls
    // would add its time to an audio input's lateness.
    thread::scope(|s| {
        let (send, reports) = mpsc::channel::<Vec<Seen>>();
        s.spawn(move || {
            for now in reports {
                for ((input, spec), seen) in (0..).zip(inputs).zip(&now) {
                    if let Some(def) = &seen.def {
                        fills.prepare(input, spec, def);
                    }
                }
                seen(&now);
            }
        });
        let mut arrivals = Arrivals::new(&domain, inputs, math, (rate, block));
        let mut last = Vec::new();
        let mut ask_at = 0;
        while !stop.load(Ordering::Acquire) {
            let now = math.now();
            if now >= ask_at {
                arrivals.route(routes(now));
                ask_at = now.saturating_add(ROUTE_NS);
            }
            arrivals.poll(|| math.now(), &mut record);
            let now = arrivals.seen(math.now());
            if now != last {
                let _ = send.send(now.clone());
                last = now;
            }
            thread::sleep(POLL);
        }
    });
    Ok(())
}

/// Logs why [`observe`] did not open the domain.
pub(crate) fn failed(e: &Error) {
    log(
        events::ARRIVALS_FAILED,
        &format!("the arrival observer's MXL domain: {e}"),
        Value::Null,
    );
}

struct Watched<'d, 'l> {
    spec: InputSpec,
    /// The flow configured for it, which it reads without an activation.
    configured: String,
    open: Option<Open<'d, 'l>>,
    /// Why the listed flow did not open, if it does not fit the input.
    mismatch: Option<String>,
    /// When the flow is listed next.
    list_at: u64,
    /// The head at the last listing.
    listed: Option<u64>,
    /// The apply point of the activation that routed it to its flow, 0
    /// without one.
    since: u64,
    /// The apply point of the activation in force, 0 without one.
    route: u64,
}

struct Open<'d, 'l> {
    reader: Reader<'d, 'l>,
    /// The rate of the flow's indices.
    rate: Rate,
    /// The inode of the data file the reader opened.
    inode: u64,
    /// The head the last poll found; `None` before the first.
    head: Option<u64>,
    /// A discrete flow's first index no poll settled.
    next: u64,
    /// The newest write time the last poll of a discrete flow read.
    written: u64,
    /// The grains the last poll found arrived, which this one times.
    arrived: Vec<u64>,
    /// The flow's definition as the reader opened it.
    def: String,
    /// When the last poll that timed an index ran; `None` before one did.
    last: Option<u64>,
}

/// What the observer sees of one input: the definition of the flow it
/// reads and that flow's readable history, while it reads one, and
/// whether an index of it arrived within the larger of the liveness hold
/// and two arrival periods, a grain each index and audio each tick.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Seen {
    pub def: Option<String>,
    pub history_ns: u64,
    pub readable: bool,
    /// Why the input's flow is there and not read, with what was found
    /// and expected, such as its rate.
    pub mismatch: Option<String>,
    /// The apply point of the route it was seen under ([`Route::at`]), 0
    /// without an activation.
    pub route: u64,
}

/// The heads of a replica's inputs, on one domain.
struct Arrivals<'d, 'l> {
    domain: &'d Domain<'l>,
    math: Mxl<'l>,
    rate: Rate,
    block: u64,
    inputs: Vec<Watched<'d, 'l>>,
    asker: Asker,
}

impl<'d, 'l> Arrivals<'d, 'l> {
    fn new(
        domain: &'d Domain<'l>,
        inputs: &[InputSpec],
        math: Mxl<'l>,
        (rate, block): (Rate, u64),
    ) -> Self {
        let inputs = inputs
            .iter()
            .map(|spec| Watched {
                spec: spec.clone(),
                configured: spec.flow.clone(),
                open: None,
                mismatch: None,
                list_at: 0,
                listed: None,
                since: 0,
                route: 0,
            })
            .collect();
        Arrivals {
            domain,
            math,
            rate,
            block,
            inputs,
            asker: Asker::default(),
        }
    }

    /// Watches the flow each of `routes` names, none for a closed input, and
    /// the configured one without an activation, as once the first was
    /// voided.
    fn route(&mut self, routes: Vec<Option<Route>>) {
        for (w, route) in self.inputs.iter_mut().zip(routes) {
            let (at, flow, since) = match route {
                Some(Route { at, flow }) => (at, flow.unwrap_or_default(), at),
                None => (0, w.configured.clone(), self.math.now()),
            };
            w.route = at;
            if flow != w.spec.flow {
                w.spec.flow = flow;
                (w.open, w.list_at, w.listed, w.since) = (None, 0, None, since);
            }
        }
    }

    /// Polls every input once and hands `record` how late, in ns, each
    /// index that arrived became readable after the end of what it holds:
    /// `(input, end, late)`, below 0 for an index written before its end.
    /// `clock` reads the time, TAI ns. The first poll of a flow only takes
    /// its head, and so does the first after the head stepped back.
    fn poll(&mut self, mut clock: impl FnMut() -> u64, mut record: impl FnMut(u16, u64, i64)) {
        let (math, rate, block) = (self.math, self.rate, self.block);
        for (i, w) in (0u16..).zip(&mut self.inputs) {
            if clock() >= w.list_at {
                let head = w.open.as_ref().and_then(|o| o.head);
                if w.open.is_none() || head == w.listed {
                    w.list((self.domain, &mut self.asker), rate, block);
                }
                w.listed = w.open.as_ref().and_then(|o| o.head);
                w.list_at = clock().saturating_add(LIST_NS);
            }
            let Some(open) = &mut w.open else {
                continue;
            };
            let mut timed = false;
            let mut timed_record = |end, late| {
                timed = true;
                record(i, end, late);
            };
            let kept = if w.spec.format.discrete() {
                open.grains(math, &mut timed_record)
            } else {
                open.samples(math, (rate, block), &mut clock, &mut timed_record)
            };
            if timed {
                open.last = Some(clock());
            }
            if !kept {
                w.open = None;
            }
        }
    }
}

impl Arrivals<'_, '_> {
    /// What the observer sees of each input at `now`, in the lane's order.
    fn seen(&self, now: u64) -> Vec<Seen> {
        self.inputs
            .iter()
            .map(|w| match &w.open {
                Some(o) => {
                    let every = if w.spec.format.discrete() {
                        span_ns(1, o.rate)
                    } else {
                        span_ns(self.block, self.rate)
                    };
                    let window = LIVENESS_HOLD_NS.max(2 * every);
                    Seen {
                        def: Some(o.def.clone()),
                        history_ns: span_ns(o.reader.depth(), o.rate),
                        // Routed there within the window, it had no time to
                        // show an arrival.
                        readable: now.saturating_sub(o.last.unwrap_or(w.since)) < window,
                        mismatch: None,
                        route: w.route,
                    }
                }
                None => Seen {
                    mismatch: w.mismatch.clone(),
                    route: w.route,
                    ..Seen::default()
                },
            })
            .collect()
    }
}

/// The input records an engine reports of what it sees of its inputs
/// `seen`: each read flow's digest and history, and the route it was read
/// under.
pub fn records(seen: &[Seen]) -> Vec<InputRecord> {
    (0..)
        .zip(seen)
        .filter_map(|(input, s)| {
            Some(InputRecord {
                input,
                history_ns: s.history_ns,
                flow: digest(s.def.as_ref()?),
                route: s.route,
            })
        })
        .collect()
}

/// The definition of input `input`'s flow in `seen`, when its digest is
/// `of`.
pub fn own(seen: &[Seen], input: u16, of: u64) -> Option<String> {
    let def = seen.get(usize::from(input))?.def.as_ref()?;
    (digest(def) == of).then(|| def.clone())
}

/// The time `indices` take at `rate`, in ns.
pub(crate) fn span_ns(indices: u64, rate: Rate) -> u64 {
    let ns = u128::from(indices) * 1_000_000_000 * rate.denominator().unsigned_abs() as u128
        / rate.numerator().unsigned_abs().max(1) as u128;
    u64::try_from(ns).unwrap_or(u64::MAX)
}

impl<'d, 'l> Watched<'d, 'l> {
    /// Opens the flow a listing names, and opens it again once its data
    /// file changed. One no listing names is asked for by name.
    fn list(&mut self, (domain, asker): (&'d Domain<'l>, &mut Asker), rate: Rate, block: u64) {
        let inode = match self.spec.flow.as_str() {
            "" => 0,
            flow => {
                let inode = data_inode(domain, flow);
                if inode == 0 {
                    asker.ask(domain.flow_path(flow));
                }
                inode
            }
        };
        if self.open.as_ref().is_some_and(|o| o.inode == inode) {
            return;
        }
        // The old reader goes first: none is opened while one of the old
        // data file lives, also of another input, which goes at its listing.
        self.open = None;
        self.mismatch = None;
        if inode == 0 {
            return;
        }
        self.open = reader(domain, &self.spec, rate, block)
            .map_err(|absent| {
                if let Absent::Mismatch(m) = absent {
                    self.mismatch = Some(m.to_string());
                }
            })
            .ok()
            .map(|(reader, rate, def)| Open {
                reader,
                rate,
                inode,
                head: None,
                next: 0,
                written: 0,
                arrived: Vec::new(),
                def,
                last: None,
            });
    }
}

impl Open<'_, '_> {
    /// Times the grains the last poll found arrived by the newest write,
    /// then finds which grains up to the head arrived since. A still head
    /// with no write since the last poll leaves nothing to find: every
    /// commit sets the write time after the grain's header, so a partial
    /// head grain is read again only after a write. `false` when the
    /// reader is to be dropped.
    fn grains(&mut self, math: Mxl<'_>, mut record: impl FnMut(u64, i64)) -> bool {
        let (head, written) = match self.reader.runtime() {
            Ok((head, _)) if head == u64::MAX => return true,
            Ok(runtime) => runtime,
            Err(_) => return false,
        };
        for index in self.arrived.drain(..) {
            // libmxl's times are at most i64::MAX ns.
            let end = math.time_of(self.rate, index + 1);
            record(end, written as i64 - end as i64);
        }
        if self.head == Some(head) && written == self.written {
            return true;
        }
        self.written = written;
        let from = match self.head {
            Some(h) if head >= h => self.next,
            _ => head + 1,
        };
        self.head = Some(head);
        self.next = head + 1;
        let from = from.max((head + 1).saturating_sub(self.reader.ring()));
        for index in from..=head {
            match self.reader.grain(index) {
                Ok(_) => self.arrived.push(index),
                // The head's grain may still complete.
                Err(Failure::Partial { .. } | Failure::TooEarly | Failure::HeadBackwards)
                    if index == head =>
                {
                    self.next = head;
                }
                Err(Failure::FlowInvalid) => return false,
                Err(_) => {}
            }
        }
        true
    }

    /// Times each tick end the head passed since the last poll by a clock
    /// read after the head, as far back as the ring holds readable samples.
    fn samples(
        &mut self,
        math: Mxl<'_>,
        (rate, block): (Rate, u64),
        clock: &mut impl FnMut() -> u64,
        mut record: impl FnMut(u64, i64),
    ) -> bool {
        let head = match self.reader.head() {
            Ok(head) if head == u64::MAX => return true,
            Ok(head) => head,
            Err(_) => return false,
        };
        let at = clock();
        if let Some(h) = self.head
            && head > h
        {
            let from = h.max(head.saturating_sub(self.reader.ring() / 2));
            // From the first tick whose end lies past `from`; each tick
            // holds a sample, so no more ticks end up to the head than it
            // passed samples.
            let after = math.time_of(self.rate, from).saturating_add(1);
            let first = math.first_index_from(rate, after).div_ceil(block);
            let most = usize::try_from(head - from).unwrap_or(usize::MAX);
            for tick in (first..=u64::MAX).take(most) {
                let Some(index) = tick.checked_mul(block) else {
                    break;
                };
                let end = math.first_index_from(self.rate, math.time_of(rate, index));
                if end > head {
                    break;
                }
                let end = math.time_of(self.rate, end);
                record(end, at as i64 - end as i64);
            }
        }
        self.head = Some(head);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::ffi::CString;

    use std::sync::mpsc;
    use std::time::{Instant, SystemTime};
    use std::{fs, ptr};

    use mfdk_describe::describe::Fill;
    use mfdk_mxl::flow::{Essence, FlowDef, Format, Scan, black};
    use mfdk_mxl::member_flow_id;
    use mxl_sys::{MXL_STATUS_OK, mxlFlowWriter, mxlGrainInfo, mxlInstance};

    use super::*;

    const MS: u64 = 1_000_000;

    use crate::common::logged::logged;
    use crate::test_support::{Dir, libmxl};
    /// Sets the stop when dropped, so that a failed check ends the
    /// observer and its scope joins it.
    struct Stop<'a>(&'a AtomicBool);

    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    /// A libmxl writer on an instance of its own, as another process
    /// holds one, that commits grain headers as given.
    struct Upstream<'l> {
        libmxl: &'l Libmxl,
        instance: mxlInstance,
        writer: mxlFlowWriter,
    }

    impl<'l> Upstream<'l> {
        fn new(libmxl: &'l Libmxl, dir: &Path, def: &FlowDef) -> Self {
            let path = CString::new(dir.to_str().unwrap()).unwrap();
            // SAFETY: both arguments are NUL-terminated and outlive the
            // call.
            let instance = unsafe { libmxl.mxlCreateInstance(path.as_ptr(), c"".as_ptr()) };
            assert!(!instance.is_null());
            let json = CString::new(def.to_json()).unwrap();
            let mut writer = ptr::null_mut();
            // SAFETY: the instance is live, `json` is NUL-terminated,
            // `writer` is a valid out-pointer and the optional ones are
            // null.
            let status = unsafe {
                libmxl.mxlCreateFlowWriter(
                    instance,
                    json.as_ptr(),
                    ptr::null(),
                    &mut writer,
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            assert_eq!(status, MXL_STATUS_OK);
            Upstream {
                libmxl,
                instance,
                writer,
            }
        }

        /// Opens grain `index` and returns the header libmxl hands out.
        fn open(&self, index: u64) -> mxlGrainInfo {
            let mut info = mxlGrainInfo::default();
            let mut payload = ptr::null_mut();
            // SAFETY: the writer is live and the out-pointers are valid.
            let status = unsafe {
                self.libmxl
                    .mxlFlowWriterOpenGrain(self.writer, index, &mut info, &mut payload)
            };
            assert_eq!(status, MXL_STATUS_OK);
            info
        }

        /// Commits the open grain with the header `info`, as given.
        fn commit(&self, info: &mxlGrainInfo) {
            // SAFETY: the writer is live and holds grain `info.index` open.
            let status = unsafe { self.libmxl.mxlFlowWriterCommitGrain(self.writer, info) };
            assert_eq!(status, MXL_STATUS_OK);
        }
    }

    impl Drop for Upstream<'_> {
        fn drop(&mut self) {
            // SAFETY: the writer and the instance are live and released
            // once.
            unsafe {
                self.libmxl.mxlReleaseFlowWriter(self.instance, self.writer);
                self.libmxl.mxlDestroyInstance(self.instance);
            }
        }
    }

    fn def(slot: u32, rate: Rate, essence: Essence) -> FlowDef {
        FlowDef {
            id: member_flow_id("3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b", slot),
            label: "in".into(),
            group_hint: "test:in".into(),
            lateness: None,
            its_shift: Vec::new(),
            ordered_merge: false,
            rate,
            essence,
        }
    }

    /// Four lines of 64 pixels: a grain of four slices.
    fn video() -> Essence {
        Essence::Video {
            media_type: "video/v210".into(),
            width: 64,
            height: 4,
            scan: Scan::Progressive,
            colorspace: "BT709".into(),
            transfer: "SDR".into(),
        }
    }

    fn spec(def: &FlowDef, format: Format) -> InputSpec {
        InputSpec {
            name: "in".into(),
            flow: def.id.clone(),
            format,
            events: false,
            rate: Rate::new(50, 1).unwrap(),
            offset: 0,
            floor: None,
            fill: Fill::None,
            constant: vec![],
            channels: 0,
            formats: vec![],
            frame: None,
        }
    }

    /// One poll by libmxl's clock: what it timed, `(input, late)`.
    fn poll(arrivals: &mut Arrivals<'_, '_>, math: Mxl<'_>) -> Vec<(u16, i64)> {
        let mut late = Vec::new();
        arrivals.poll(|| math.now(), |input, _, ns| late.push((input, ns)));
        late
    }

    // A video grain arrives once all its slices are valid: one committed
    // in two slices, with a poll between them, is timed by the write of
    // the second, which the poll after the one that finds it whole reads.
    // An input whose frame cap the flow exceeds is never opened, as the
    // lane never opens it. The bounds are taken around the second write.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_video_grain_is_timed_by_the_write_that_completes_it() {
        let libmxl = libmxl();
        let dir = Dir::new("arrivals", "slices");
        let rate = Rate::new(50, 1).unwrap();
        let flow = def(0, rate, video());
        let upstream = Upstream::new(&libmxl, &dir.0, &flow);
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let capped = InputSpec {
            frame: Some((32, 4)),
            ..spec(&flow, Format::Video)
        };
        let inputs = [spec(&flow, Format::Video), capped];
        let mut arrivals = Arrivals::new(&domain, &inputs, math, (rate, 1));
        // Grain j ends at least 30 ms ago.
        let j = math.first_index_from(rate, math.now() - 30 * MS) - 2;
        let mut info = upstream.open(j - 1);
        info.validSlices = info.totalSlices;
        upstream.commit(&info);
        assert_eq!(poll(&mut arrivals, math), []);
        let mut info = upstream.open(j);
        assert_eq!(info.totalSlices, 4);
        info.validSlices = 2;
        upstream.commit(&info);
        assert_eq!(poll(&mut arrivals, math), []);
        let before = math.now();
        info.validSlices = 4;
        upstream.commit(&info);
        let after = math.now();
        assert_eq!(poll(&mut arrivals, math), []);
        let late = poll(&mut arrivals, math);
        let end = math.time_of(rate, j + 1);
        assert_eq!(late.len(), 1, "{late:?}");
        assert_eq!(late[0].0, 0);
        assert!(
            (before - end..=after - end).contains(&(late[0].1 as u64)),
            "{late:?}"
        );
        assert_eq!(poll(&mut arrivals, math), []);
    }

    // A writer ahead of the clock commits a grain before its end, so the
    // grain is timed below 0: how far ahead it was written.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_grain_written_before_its_end_is_timed_below_zero() {
        let libmxl = libmxl();
        let dir = Dir::new("arrivals", "ahead");
        let rate = Rate::new(50, 1).unwrap();
        let flow = def(0, rate, video());
        let upstream = Upstream::new(&libmxl, &dir.0, &flow);
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let inputs = [spec(&flow, Format::Video)];
        let mut arrivals = Arrivals::new(&domain, &inputs, math, (rate, 1));
        // Grain j ends at least 30 ms from now.
        let j = math.first_index_from(rate, math.now() + 30 * MS);
        let mut info = upstream.open(j - 1);
        info.validSlices = info.totalSlices;
        upstream.commit(&info);
        assert_eq!(poll(&mut arrivals, math), []);
        let before = math.now();
        let mut info = upstream.open(j);
        info.validSlices = info.totalSlices;
        upstream.commit(&info);
        let after = math.now();
        assert_eq!(poll(&mut arrivals, math), []);
        let late = poll(&mut arrivals, math);
        let end = math.time_of(rate, j + 1) as i64;
        assert_eq!(late.len(), 1, "{late:?}");
        assert!(late[0].1 < 0, "{late:?}");
        assert!(
            (before as i64 - end..=after as i64 - end).contains(&late[0].1),
            "{late:?}"
        );
    }

    // The black grain of a flow is held by the time the flow is reported, so
    // the reducer, which acts on the report, never renders it.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_flow_is_reported_once_its_black_grain_is_held() {
        let libmxl = libmxl();
        let dir = Dir::new("arrivals", "fills");
        let rate = Rate::new(50, 1).unwrap();
        let flow = def(0, rate, video());
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let _writer = domain.grain_writer(&flow).unwrap();
        let input = InputSpec {
            fill: Fill::Black,
            ..spec(&flow, Format::Video)
        };
        let (fills, stop) = (Fills::default(), AtomicBool::new(false));
        let mut held = None;
        let seen = |now: &[Seen]| {
            if let Some(def) = &now[0].def {
                held.get_or_insert_with(|| (fills.take(0, digest(def)), black(def)));
                stop.store(true, Ordering::Release);
            }
        };
        let inputs = (std::slice::from_ref(&input), |_: u64| vec![None]);
        let ends = (&fills, seen);
        observe(
            &libmxl,
            &dir.0,
            inputs,
            (rate, 1),
            &stop,
            |_, _, _| {},
            ends,
        )
        .unwrap();
        let (held, want) = held.expect("the flow is reported");
        assert!(want.is_some());
        assert_eq!(held, want);
    }

    // An input is seen with the definition and the readable history of
    // the flow it reads, and as readable from a poll that timed an index
    // of it for two grain periods, at 10p longer than the liveness hold,
    // so it stays readable between grains; an input whose flow does not
    // exist is seen with none of them. The deadline only ends a stuck
    // test.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn an_input_is_seen_with_its_flow_and_readable_while_it_arrives() {
        let libmxl = libmxl();
        let dir = Dir::new("arrivals", "seen");
        let rate = Rate::new(10, 1).unwrap();
        let flow = def(0, rate, Essence::Data { max_bytes: 16 });
        let absent = def(1, rate, Essence::Data { max_bytes: 16 });
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let mut w = domain.grain_writer(&flow).unwrap();
        let inputs = [spec(&flow, Format::Data), spec(&absent, Format::Data)];
        let mut arrivals = Arrivals::new(&domain, &inputs, math, (rate, 1));
        assert_eq!(
            arrivals.seen(math.now()),
            [Seen::default(), Seen::default()]
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut i = math.first_index_from(rate, math.now());
        while poll(&mut arrivals, math).is_empty() {
            assert!(Instant::now() < deadline, "no index was timed");
            i += 1;
            w.open(i).unwrap().commit().unwrap();
        }
        let open = arrivals.inputs[0].open.as_ref().unwrap();
        let last = open.last.unwrap();
        let depth = open.reader.depth();
        assert!(depth > 0);
        let seen = Seen {
            def: Some(domain.flow_def(&flow.id).unwrap()),
            history_ns: depth * 100 * MS,
            readable: true,
            mismatch: None,
            route: 0,
        };
        assert_eq!(arrivals.seen(last), [seen.clone(), Seen::default()]);
        let held = last + 200 * MS - 1;
        assert_eq!(arrivals.seen(held), [seen.clone(), Seen::default()]);
        let lapsed = Seen {
            readable: false,
            ..seen
        };
        let after = last + 200 * MS;
        assert_eq!(arrivals.seen(after), [lapsed, Seen::default()]);
    }

    // A flow at another rate than its input is not read, and what the
    // observer sees of it names both rates; once the flow is gone there is
    // none to name.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_flow_at_another_rate_is_seen_with_both_rates() {
        let libmxl = libmxl();
        let dir = Dir::new("arrivals", "rates");
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let flow = def(0, Rate::new(25, 1).unwrap(), video());
        let w = domain.grain_writer(&flow).unwrap();
        let rate = Rate::new(50, 1).unwrap();
        let inputs = [spec(&flow, Format::Video)];
        let mut arrivals = Arrivals::new(&domain, &inputs, math, (rate, 1));
        poll(&mut arrivals, math);
        let seen = Seen {
            mismatch: Some("grain_rate is 25/1, expected 50/1".into()),
            ..Seen::default()
        };
        assert_eq!(arrivals.seen(math.now()), [seen]);
        drop(w);
        arrivals.inputs[0].list_at = 0;
        poll(&mut arrivals, math);
        assert_eq!(arrivals.seen(math.now()), [Seen::default()]);
    }

    // A partial head grain is read again only after a write. libmxl sets
    // the access time of the flow's access file at each grain read it
    // answers, so a time set into the past stays through a poll with no
    // write since the last, and goes with the poll after the write that
    // completes the grain, which the next poll times.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_partial_head_grain_is_read_again_only_after_a_write() {
        let libmxl = libmxl();
        let dir = Dir::new("arrivals", "partial");
        let rate = Rate::new(50, 1).unwrap();
        let flow = def(0, rate, video());
        let upstream = Upstream::new(&libmxl, &dir.0, &flow);
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let inputs = [spec(&flow, Format::Video)];
        let mut arrivals = Arrivals::new(&domain, &inputs, math, (rate, 1));
        let j = math.first_index_from(rate, math.now());
        let mut info = upstream.open(j - 1);
        info.validSlices = info.totalSlices;
        upstream.commit(&info);
        assert_eq!(poll(&mut arrivals, math), []);
        let mut info = upstream.open(j);
        info.validSlices = 2;
        upstream.commit(&info);
        assert_eq!(poll(&mut arrivals, math), []);
        let access = domain.flow_path(&flow.id).join("access");
        let past = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        let file = fs::File::options().write(true).open(&access).unwrap();
        file.set_times(fs::FileTimes::new().set_accessed(past))
            .unwrap();
        let accessed = || fs::metadata(&access).unwrap().accessed().unwrap();
        assert_eq!(poll(&mut arrivals, math), []);
        assert_eq!(accessed(), past);
        info.validSlices = 4;
        upstream.commit(&info);
        assert_eq!(poll(&mut arrivals, math), []);
        assert_ne!(accessed(), past);
        assert_eq!(poll(&mut arrivals, math).len(), 1);
    }

    // Every index the head passed between two polls is timed: two grains
    // committed together each by the newest write, so the earlier one a
    // grain period later, and two tick ends of audio committed together
    // each by one clock read in the poll. Every bound is taken around a
    // write or a poll.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn every_index_the_head_passed_is_timed() {
        let libmxl = libmxl();
        let dir = Dir::new("arrivals", "burst");
        let (rate, samples) = (Rate::new(50, 1).unwrap(), Rate::new(48_000, 1).unwrap());
        let data = def(0, rate, Essence::Data { max_bytes: 16 });
        let audio = def(1, samples, Essence::Audio { channels: 1 });
        // The writers' instance, as another process holds one.
        let writers = Domain::open(&libmxl, &dir.0).unwrap();
        let mut grains = writers.grain_writer(&data).unwrap();
        let mut pcm = writers.sample_writer(&audio).unwrap();
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let inputs = [spec(&data, Format::Data), spec(&audio, Format::Audio)];
        let mut arrivals = Arrivals::new(&domain, &inputs, math, (rate, 1));
        // Grain j and tick j end at least 30 ms ago; a tick at 50p holds
        // 960 samples.
        let j = math.first_index_from(rate, math.now() - 30 * MS) - 2;
        grains.open(j - 2).unwrap().commit().unwrap();
        let ticks = |from: u64, to: u64| 960 * from..960 * to;
        pcm.open(ticks(j - 3, j - 2)).unwrap().commit().unwrap();
        assert_eq!(poll(&mut arrivals, math), []);
        let before = math.now();
        grains.open(j - 1).unwrap().commit().unwrap();
        grains.open(j).unwrap().commit().unwrap();
        let after = math.now();
        pcm.open(ticks(j - 2, j)).unwrap().commit().unwrap();
        let late = poll(&mut arrivals, math);
        let polled = math.now();
        let end = |e| math.time_of(samples, e);
        assert_eq!(late.len(), 2, "{late:?}");
        for (&(input, ns), e) in late.iter().zip([960 * (j - 1), 960 * j]) {
            assert_eq!(input, 1);
            assert!(
                (after - end(e)..=polled - end(e)).contains(&(ns as u64)),
                "{late:?}"
            );
        }
        assert_eq!(
            (late[0].1 - late[1].1) as u64,
            end(960 * j) - end(960 * (j - 1))
        );
        // The grains, by the poll after the one that found them.
        let late = poll(&mut arrivals, math);
        let end = |i| math.time_of(rate, i);
        assert_eq!(late.len(), 2, "{late:?}");
        for (&(input, ns), i) in late.iter().zip([j - 1, j]) {
            assert_eq!(input, 0);
            assert!(
                (before - end(i + 1)..=after - end(i + 1)).contains(&(ns as u64)),
                "{late:?}"
            );
        }
        assert_eq!((late[0].1 - late[1].1) as u64, end(j + 1) - end(j));
        assert_eq!(poll(&mut arrivals, math), []);
    }

    // Audio is timed by a clock read after the poll read its head: the
    // clock commits the next tick of samples each time it is read, after
    // it read the time, so a time read before the head would time samples
    // before they were readable. Each tick end is timed once, in order.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn audio_is_never_timed_before_it_was_readable() {
        let libmxl = libmxl();
        let dir = Dir::new("arrivals", "clock");
        let (rate, samples) = (Rate::new(50, 1).unwrap(), Rate::new(48_000, 1).unwrap());
        let audio = def(0, samples, Essence::Audio { channels: 1 });
        let writers = Domain::open(&libmxl, &dir.0).unwrap();
        let mut pcm = writers.sample_writer(&audio).unwrap();
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let mut arrivals = Arrivals::new(&domain, &[spec(&audio, Format::Audio)], math, (rate, 1));
        // Ticks a second old.
        let mut k = math.first_index_from(rate, math.now()) - 50;
        pcm.open(960 * (k - 1)..960 * k).unwrap().commit().unwrap();
        assert_eq!(poll(&mut arrivals, math), []);
        // Each tick end and when its samples were committed.
        let committed = std::cell::RefCell::new(Vec::new());
        let armed = Cell::new(true);
        let mut clock = || {
            let t = math.now();
            if armed.get() {
                pcm.open(960 * k..960 * (k + 1)).unwrap().commit().unwrap();
                k += 1;
                committed.borrow_mut().push((960 * k, math.now()));
            }
            t
        };
        let mut late = Vec::new();
        arrivals.poll(&mut clock, |_, _, ns| late.push(ns));
        armed.set(false);
        arrivals.poll(&mut clock, |_, _, ns| late.push(ns));
        let committed = committed.into_inner();
        assert!(!committed.is_empty());
        assert_eq!(late.len(), committed.len(), "{late:?} {committed:?}");
        for (ns, (e, at)) in late.iter().zip(&committed) {
            assert!(
                *ns >= (at - math.time_of(samples, *e)) as i64,
                "{late:?} {committed:?}"
            );
        }
    }

    // Two inputs on one flow, video-rate grains or audio, are both seen to
    // receive it again after it was created again.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn inputs_sharing_a_flow_are_seen_after_it_was_created_again() {
        let libmxl = libmxl();
        let math = Mxl::new(&libmxl);
        let rate = Rate::new(50, 1).unwrap();
        for audio in [false, true] {
            let dir = Dir::new("arrivals", if audio { "shared-a" } else { "shared-v" });
            let (flow, format) = if audio {
                let samples = Rate::new(48_000, 1).unwrap();
                let essence = Essence::Audio { channels: 1 };
                (def(0, samples, essence), Format::Audio)
            } else {
                (def(0, rate, Essence::Data { max_bytes: 16 }), Format::Data)
            };
            let writers = Domain::open(&libmxl, &dir.0).unwrap();
            let source = || -> Box<dyn FnMut(u64) + '_> {
                if audio {
                    let mut w = writers.sample_writer(&flow).unwrap();
                    Box::new(move |k| w.open(960 * k..960 * (k + 1)).unwrap().commit().unwrap())
                } else {
                    let mut w = writers.grain_writer(&flow).unwrap();
                    Box::new(move |k| w.open(k).unwrap().commit().unwrap())
                }
            };
            let domain = Domain::open(&libmxl, &dir.0).unwrap();
            let inputs = vec![spec(&flow, format); 2];
            let mut arrivals = Arrivals::new(&domain, &inputs, math, (rate, 1));
            let mut write = Some(source());
            let mut last = 0;
            for i in 0..100 {
                if i == 20 {
                    drop(write.take());
                    write = Some(source());
                }
                let k = math.first_index_from(rate, math.now());
                if k > last {
                    write.as_mut().unwrap()(k);
                    last = k;
                }
                for _ in 0..4 {
                    poll(&mut arrivals, math);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                if i == 19 || i == 99 {
                    let seen = arrivals.seen(math.now());
                    let readable: Vec<_> = seen.iter().map(|s| s.readable).collect();
                    assert_eq!(readable, [true, true], "audio {audio}, period {i}");
                }
            }
        }
    }

    // A routed input is timed and seen on the flow it was routed to from
    // the first poll after, and counts as readable for the window before
    // an arrival of it can show; one closed is seen without a flow. A record
    // of the flow names the route it was read under.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn the_observer_follows_an_input_to_its_routed_flow() {
        let libmxl = libmxl();
        let dir = Dir::new("arrivals", "routed");
        let rate = Rate::new(50, 1).unwrap();
        let flows = [0, 1].map(|n| def(n, rate, Essence::Data { max_bytes: 16 }));
        let writers = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let k = math.first_index_from(rate, math.now());
        let _writers = [0, 1].map(|n| {
            let mut w = writers.grain_writer(&flows[n]).unwrap();
            w.open(k).unwrap().commit().unwrap();
            w
        });
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let input = [spec(&flows[0], Format::Data)];
        let mut arrivals = Arrivals::new(&domain, &input, math, (rate, 1));
        let mut seen = |route: Option<Route>, now: u64| {
            let at = route.as_ref().map_or(0, |r| r.at);
            arrivals.route(vec![route]);
            poll(&mut arrivals, math);
            let seen = arrivals.seen(now).remove(0);
            let records = records(std::slice::from_ref(&seen));
            assert!(records.iter().all(|r| r.route == at), "{records:?}");
            assert_eq!(records.len(), usize::from(seen.def.is_some()));
            let id = seen
                .def
                .map(|d| serde_json::from_str::<serde_json::Value>(&d).unwrap());
            (id.map(|d| d["id"].clone()), seen.readable)
        };
        let id = |n: usize| Some(serde_json::json!(flows[n].id));
        assert_eq!(seen(None, 1_000_000_000), (id(0), false));
        let to = |at, n: Option<usize>| {
            let flow = n.map(|n| flows[n].id.clone());
            Some(Route { at, flow })
        };
        assert_eq!(
            seen(to(1_000_000_000, Some(1)), 1_010_000_000),
            (id(1), true)
        );
        assert_eq!(
            seen(to(1_000_000_000, Some(1)), 1_060_000_000),
            (id(1), false)
        );
        // Without one again, as once its first was voided.
        assert_eq!(seen(None, 1_500_000_000).0, id(0));
        assert_eq!(seen(to(2_000_000_000, None), 2_000_000_000), (None, false));
    }

    // The observer reads on an instance of its own, so the lane reopens an
    // input whose flow was deleted and created again, as its opener does:
    // on the lane's instance, a reader the observer held would be handed
    // back for the reopen, still on the deleted flow. The observer opens
    // the new flow as well once a listing finds its data file changed: the
    // old flow's grains lie ahead of the clock and are timed below 0, the
    // new flow's lie behind it. The deadline only ends a stuck test.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_recreated_input_is_reopened_by_the_lane_and_the_observer() {
        let libmxl = libmxl();
        let dir = Dir::new("arrivals", "recreated");
        let rate = Rate::new(50, 1).unwrap();
        let flow = def(0, rate, Essence::Data { max_bytes: 16 });
        let input = spec(&flow, Format::Data);
        let writers = Domain::open(&libmxl, &dir.0).unwrap();
        let lane = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let now = math.first_index_from(rate, math.now());
        let mut w = writers.grain_writer(&flow).unwrap();
        w.open(now + 1000).unwrap().commit().unwrap();
        let read = reader(&lane, &input, rate, 1).unwrap().0;
        let (tx, rx) = mpsc::channel();
        let stop = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(20);
        thread::scope(|s| {
            let _stop = Stop(&stop);
            let inputs = std::slice::from_ref(&input);
            let observer = s.spawn(|| {
                let record = |_, _, late| {
                    let _ = tx.send(late);
                };
                observe(
                    &libmxl,
                    &dir.0,
                    (inputs, |_: u64| vec![None]),
                    (rate, 1),
                    &stop,
                    record,
                    (&Fills::default(), |_| {}),
                )
            });
            // A grain is timed once the observer has the flow open.
            let mut i = now + 1000;
            let late = loop {
                i += 1;
                w.open(i).unwrap().commit().unwrap();
                if let Ok(late) = rx.recv_timeout(Duration::from_millis(10)) {
                    break late;
                }
                assert!(Instant::now() < deadline, "the flow was not timed");
            };
            assert!(late < 0, "{late}");
            // The opener releases the lane's reader before it opens the
            // flow created again.
            drop(read);
            drop(w);
            let _ = fs::remove_dir_all(writers.flow_path(&flow.id));
            let past = now - 1000;
            let mut w = writers.grain_writer(&flow).unwrap();
            w.open(past).unwrap().commit().unwrap();
            let read = reader(&lane, &input, rate, 1).unwrap().0;
            assert_eq!(read.head(), Ok(past));
            let mut i = past;
            loop {
                i += 1;
                w.open(i).unwrap().commit().unwrap();
                if rx
                    .recv_timeout(Duration::from_millis(10))
                    .is_ok_and(|late| late > 0)
                {
                    break;
                }
                assert!(Instant::now() < deadline, "the new flow was not timed");
            }
            stop.store(true, Ordering::Release);
            observer.join().unwrap().unwrap();
        });
    }

    // A mount that brings a flow only once it is looked up by name, stood
    // in for by a lookup that moves the flow into the domain: the observer
    // opens a flow that was never there, and one that went while it read
    // it. An input switched off asks for none. The deadline only ends a
    // stuck test.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_flow_a_mount_brings_only_by_name_is_opened() {
        let libmxl = libmxl();
        let dir = Dir::new("arrivals", "by-name");
        let away = Dir::new("arrivals", "by-name-away");
        let rate = Rate::new(50, 1).unwrap();
        let flow = def(0, rate, Essence::Data { max_bytes: 16 });
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let _w = Upstream::new(&libmxl, &dir.0, &flow);
        let (here, aside) = (domain.flow_path(&flow.id), away.0.join("flow"));
        fs::rename(&here, &aside).unwrap();
        let off = InputSpec {
            flow: String::new(),
            ..spec(&flow, Format::Data)
        };
        let inputs = [spec(&flow, Format::Data), off];
        let mut arrivals = Arrivals::new(&domain, &inputs, math, (rate, 1));
        let from = aside.clone();
        let (tx, asked) = mpsc::channel();
        arrivals.asker = Asker::new(move |file| {
            tx.send(file.to_owned()).unwrap();
            fs::rename(&from, file.parent().unwrap()).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        let opened = |arrivals: &mut Arrivals<'_, '_>, open: bool| {
            while arrivals.inputs[0].open.is_some() != open {
                assert!(Instant::now() < deadline, "open is not {open}");
                poll(arrivals, math);
                thread::sleep(POLL);
            }
        };
        opened(&mut arrivals, true);
        fs::rename(&here, &aside).unwrap();
        opened(&mut arrivals, false);
        opened(&mut arrivals, true);
        let file = here.join("flow_def.json");
        assert_eq!(asked.try_iter().collect::<Vec<_>>(), [file.clone(), file]);
    }

    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_domain_that_does_not_open_is_told() {
        if let Some(log) = logged("arrivals::tests::a_domain_that_does_not_open_is_told") {
            let msg = "the arrival observer's MXL domain: no MXL instance on /dev/shm/mfdk-none";
            let failed = serde_json::json!({"msg": msg});
            assert_eq!(log.of("arrivals.failed"), [failed]);
            return;
        }
        let path = Path::new("/dev/shm/mfdk-none");
        let tick = (Rate::new(50, 1).unwrap(), 1);
        // Set, so that a domain that opens all the same ends the observer.
        let stop = AtomicBool::new(true);
        let none = (&[][..], |_: u64| Vec::new());
        let observed = observe(
            &libmxl(),
            path,
            none,
            tick,
            &stop,
            |_, _, _| {},
            (&Fills::default(), |_| {}),
        );
        failed(&observed.unwrap_err());
    }
}
