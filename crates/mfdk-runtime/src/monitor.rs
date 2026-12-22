//! The BCP-008 monitors of the ports with an NMOS role, on this engine.
//!
//! ```text
//! lane's reports -> report(): records each in libmxl-monitoring
//!                     |
//! TAI second over ----+-> the port's next record, or two ticks without
//!                         one: two snapshots -> the library's statuses
//!                     |
//!                     +-> reporting delay, transition counts, messages
//! IS-12 sessions <------- values(), counters()
//! ```
//!
//! libmxl-monitoring judges the flows; what is here is what it leaves to
//! its caller: when to judge, the clock, and the timing BCP-008 sets for
//! the reported statuses.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use mfdk_mxl::read::Failure;
use mfdk_nmos::device::{Device, Values};
use mfdk_replica::observe::Observed;
use mfdk_rt::lane::{Fate, Found, Report};
use mfdk_rt::schedule::Schedule;
use mfdk_time::{IndexMath, Rate};
use mxl_sys::monitoring::*;
use mxl_sys::{
    MXL_ERR_FLOW_INVALID, MXL_ERR_FLOW_NOT_FOUND, MXL_ERR_INVALID_ARG,
    MXL_ERR_OUT_OF_RANGE_TOO_EARLY, MXL_ERR_OUT_OF_RANGE_TOO_LATE, MXL_ERR_UNKNOWN, MXL_STATUS_OK,
    mxlRational, mxlStatus,
};
use serde_json::{Value, json};

use crate::exit::Exit;

const SECOND: u64 = 1_000_000_000;
/// `statusReportingDelay` in seconds, until a controller sets it.
const DELAY_S: u64 = 3;

/// The statuses MS-05-02 numbers alike in each domain: 0 inactive, or not
/// used, then healthy, partially healthy and unhealthy.
const HEALTHY: u8 = 1;
const UNHEALTHY: u8 = 3;

/// The index of each domain's status property at level 4, of link, flow,
/// clock and content; its message and its transition counter follow it.
const PROPERTIES: [u16; 4] = [1, 4, 7, 11];

type Snapshot = mxlMonitoringFlowSnapshot;

/// The libmxl-monitoring at `path`, in a process that serves IS-12: on, and
/// with an instance name. One that does not serve refuses the start.
pub fn needed(
    descriptor: &Value,
    var: impl Fn(&str) -> Option<String>,
    path: &str,
) -> Result<Option<LibmxlMonitoring>, Exit> {
    let on = |api: &str| descriptor["nmos"][api] == true;
    let named = var("MFDK_NMOS_INSTANCE").is_some_and(|v| !v.is_empty());
    let served = named && on("is04") && on("is12");
    served
        .then(|| open(path))
        .transpose()
        .map_err(Exit::refused)
}

/// Opens libmxl-monitoring at `path`, or says why it does not serve.
pub fn open(path: &str) -> Result<LibmxlMonitoring, String> {
    // SAFETY: the path holds the domain runtime's libmxl-monitoring, whose
    // initialisers need nothing from the caller.
    unsafe { LibmxlMonitoring::open(path) }.map_err(|e| format!("libmxl-monitoring at {path}: {e}"))
}

/// One port's flow in libmxl-monitoring, in a context of its own whose
/// clock is `clock`.
struct Flow {
    lib: Arc<LibmxlMonitoring>,
    clock: Arc<AtomicU64>,
    context: mxlMonitoring,
    flow: mxlMonitoringFlow,
}

// SAFETY: the library ties no handle to a thread. It wants one thread at a
// time to record in a flow, and `&mut Monitors` or its lock gives that.
unsafe impl Send for Flow {}

unsafe extern "C" fn read_clock(clock: *mut c_void) -> u64 {
    // SAFETY: `Flow` holds the clock for longer than the context.
    unsafe { &*clock.cast::<AtomicU64>() }.load(Ordering::Relaxed)
}

impl Flow {
    fn new(lib: &Arc<LibmxlMonitoring>, name: &str, sender: bool) -> Result<Flow, String> {
        let clock = Arc::new(AtomicU64::new(0));
        let config = mxlMonitoringConfig {
            version: 1,
            size: size_of::<mxlMonitoringConfig>() as u32,
            now: Some(read_clock),
            nowUser: Arc::as_ptr(&clock).cast_mut().cast(),
            ..Default::default()
        };
        let mut f = Flow {
            lib: Arc::clone(lib),
            clock,
            context: ptr::null_mut(),
            flow: ptr::null_mut(),
        };
        let name = CString::new(name).map_err(|e| e.to_string())?;
        let role = match sender {
            true => MXL_MONITORING_ROLE_WRITER,
            false => MXL_MONITORING_ROLE_READER,
        };
        // SAFETY: every pointer is to a live local.
        let status = unsafe {
            match lib.mxlMonitoringCreate(&config, &mut f.context) {
                MXL_STATUS_OK => {
                    lib.mxlMonitoringAddFlow(f.context, name.as_ptr(), role, &mut f.flow)
                }
                failed => failed,
            }
        };
        match status {
            MXL_STATUS_OK => Ok(f),
            _ => Err(format!(
                "libmxl-monitoring: no flow {name:?}: status {status}"
            )),
        }
    }

    /// Leaves the flow without a target, which reads inactive.
    fn disconnect(&mut self) {
        // SAFETY: the flow is of the live context, as in every call below.
        unsafe { self.lib.mxlMonitoringSetFlowTarget(self.flow, ptr::null()) };
    }

    fn format(&mut self, samples: bool, rate: Rate) {
        let format = mxlMonitoringFlowFormat {
            version: 1,
            size: size_of::<mxlMonitoringFlowFormat>() as u32,
            unit: match samples {
                true => MXL_MONITORING_UNIT_SAMPLE,
                false => MXL_MONITORING_UNIT_GRAIN,
            },
            rate: mxlRational {
                numerator: rate.numerator(),
                denominator: rate.denominator(),
            },
            ..Default::default()
        };
        // SAFETY: as above, and the library copies the format.
        unsafe { self.lib.mxlMonitoringSetFlowFormat(self.flow, &format) };
    }

    fn access(&mut self, access: mxlMonitoringAccess, status: mxlStatus) {
        // SAFETY: as above.
        unsafe { (self.lib).mxlMonitoringRecordAccess(self.flow, access, status) };
    }

    fn read(&mut self, status: mxlStatus, index: u64, units: u64) {
        // SAFETY: as above.
        unsafe { (self.lib).mxlMonitoringRecordRead(self.flow, status, index, units) };
    }

    fn read_content(&mut self, issue: mxlMonitoringContent, index: u64, units: u64) {
        // SAFETY: as above.
        unsafe { (self.lib).mxlMonitoringRecordReadContent(self.flow, issue, index, units) };
    }

    fn skipped(&mut self, units: u64) {
        // SAFETY: as above.
        unsafe { self.lib.mxlMonitoringRecordSkipped(self.flow, units) };
    }

    fn write(&mut self, status: mxlStatus, index: u64, units: u64) {
        // SAFETY: as above.
        unsafe { (self.lib).mxlMonitoringRecordWrite(self.flow, status, index, units) };
    }

    fn input_late(&mut self, index: u64, units: u64) {
        let (outcome, status) = (MXL_MONITORING_WRITE_INPUT_LATE, MXL_STATUS_OK);
        // SAFETY: as above.
        unsafe {
            (self.lib).mxlMonitoringRecordWriteOutcome(self.flow, outcome, status, index, units)
        };
    }

    fn write_invalid(&mut self, index: u64, units: u64) {
        let issue = MXL_MONITORING_CONTENT_INVALID;
        // SAFETY: as above.
        unsafe { (self.lib).mxlMonitoringRecordWriteContent(self.flow, issue, index, units) };
    }

    fn snapshot(&self) -> Option<Snapshot> {
        let (mut s, mut count) = (Snapshot::default(), 1);
        // SAFETY: `s` has room for the one flow, of the size `open` checked.
        let status = unsafe { (self.lib).mxlMonitoringSnapshot(self.context, &mut s, &mut count) };
        (status == MXL_STATUS_OK).then_some(s)
    }

    /// The library's judgement of the time between two snapshots.
    fn judge(&self, before: &Snapshot, now: &Snapshot) -> Option<mxlMonitoringBcp008Statuses> {
        let mut out = mxlMonitoringBcp008Statuses {
            version: 1,
            size: size_of::<mxlMonitoringBcp008Statuses>() as u32,
            ..Default::default()
        };
        // SAFETY: every pointer is to a live value of its type.
        let status = unsafe { (self.lib).mxlMonitoringBcp008GetStatuses(before, now, &mut out) };
        (status == MXL_STATUS_OK).then_some(out)
    }

    /// The counters `which` since the snapshot `from`, as `NcCounter`s.
    fn counters(&self, from: &Snapshot, to: &Snapshot, which: u32) -> Vec<Value> {
        let mut room = [(); 8].map(|()| mxlMonitoringBcp008Counter {
            name: ptr::null(),
            description: ptr::null(),
            value: 0,
        });
        let mut count = room.len();
        // SAFETY: `room` has room for `count` counters.
        let status = unsafe {
            (self.lib).mxlMonitoringBcp008GetCounters(
                from,
                to,
                which,
                room.as_mut_ptr(),
                &mut count,
            )
        };
        if status != MXL_STATUS_OK {
            return Vec::new();
        }
        let of = |c: &mxlMonitoringBcp008Counter| {
            // SAFETY: the library's counters name static strings.
            let text = |s| unsafe { CStr::from_ptr(s) }.to_string_lossy();
            json!({"name": text(c.name), "value": c.value, "description": text(c.description)})
        };
        room.iter().take(count).map(of).collect()
    }
}

impl Drop for Flow {
    fn drop(&mut self) {
        // SAFETY: the context is this flow's own; null, the library refuses it.
        unsafe { self.lib.mxlMonitoringDestroy(self.context) };
    }
}

/// A status and why it is not healthy.
type Level = (u8, Option<String>);

/// The library's status of one domain; `None` where it has nothing new.
fn level(d: &mxlMonitoringBcp008Domain) -> Option<Level> {
    let status = u8::try_from(d.status).ok()?;
    // SAFETY: the library ends each message with a NUL.
    let text = unsafe { CStr::from_ptr(d.message.as_ptr().cast::<c_char>()) };
    let text = text.to_string_lossy();
    Some((status, (!text.is_empty()).then(|| text.into_owned())))
}

/// One reported status of a monitor and its message.
#[derive(Default)]
struct Domain {
    level: u8,
    /// Since when the judged status was at each level or better.
    since: [Option<u64>; 4],
    cause: Option<String>,
    message: Option<String>,
    transitions: u64,
}

impl Domain {
    /// Takes the status judged at `now`: a worse one is reported at once
    /// and counted, a better one once it held for `delay`. In the `grace`
    /// after an activation the reported one stays healthy.
    fn take(&mut self, now: u64, delay: u64, (level, cause): Level, grace: bool) {
        for (l, since) in (0..).zip(&mut self.since) {
            *since = (level <= l).then(|| since.unwrap_or(now).min(now));
        }
        if level == 0 || grace || self.level == 0 {
            self.level = level.min(HEALTHY);
        }
        if grace {
            return;
        }
        if level > self.level {
            self.level = level;
            self.transitions += 1;
            // Told again, though a reset cleared the message of the same.
            self.cause = None;
        } else {
            let held = |l: &u8| self.since[usize::from(*l)].is_some_and(|s| now - s >= delay);
            self.level = (level..self.level).find(held).unwrap_or(self.level);
        }
        self.explain(match self.level {
            0 | HEALTHY => None,
            l if l == level => cause,
            _ => self.cause.clone(),
        });
    }

    /// Takes the cause of the reported status: a new one is the message,
    /// and with none left the message says what it was.
    fn explain(&mut self, cause: Option<String>) {
        if cause != self.cause {
            self.message = match &cause {
                Some(_) => cause.clone(),
                None => self.message.take().map(|m| format!("Previously: {m}")),
            };
            self.cause = cause;
        }
    }
}

/// A port to monitor.
pub struct Monitored {
    pub name: String,
    pub sender: bool,
    /// The input or output of the lane it is.
    pub index: usize,
    /// Its indices are samples, not grains.
    pub samples: bool,
    /// A flow is configured for it.
    pub active: bool,
}

struct Port {
    of: Monitored,
    /// The monitor's role path in the device model.
    path: Vec<String>,
    flow: Flow,
    rate: Option<Rate>,
    /// The units of the last tick recorded.
    units: u64,
    /// The last tick a write failed at.
    failed: Option<u64>,
    /// When the next judgement is due, and since when the port is active;
    /// unset until it is first looked at.
    due: Option<(u64, u64)>,
    /// `statusReportingDelay`, ns.
    delay: u64,
    /// The snapshot judged last, and the one the counters count from.
    last: Snapshot,
    baseline: Snapshot,
    /// The stamp of the reset the counters count from.
    reset: u64,
    /// The last content status that said something.
    content: Level,
    domains: [Domain; 4],
    overall: Domain,
}

impl Port {
    /// Judges the port at `now` once a second is over: with a tick just
    /// recorded, or `patience` after the second for want of one.
    ///
    /// That record is waited for as the library calls a flow dead 1 s after
    /// its last index, which one of 1 Hz or slower reaches between any two.
    fn turn(&mut self, now: u64, patience: u64, clock: Option<bool>, path: &Path) {
        let next = (now / SECOND + 1) * SECOND;
        let (due, since) = *self.due.get_or_insert((next, now));
        // Past a clock step back, both count from the new time, the port
        // active for as long as before.
        if due > next {
            self.due = Some((next, now.saturating_sub(due - since)));
        } else if now >= due.saturating_add(patience) {
            self.due = Some((next, since));
            self.judge(now, now - since < self.delay, clock, path);
        }
    }

    fn judge(&mut self, now: u64, grace: bool, clock: Option<bool>, path: &Path) {
        self.flow.clock.store(now, Ordering::Relaxed);
        // What the library does not answer leaves the statuses as they were.
        let Some(mut s) = self.flow.snapshot() else {
            return;
        };
        let up = std::fs::read_dir(path).is_ok();
        if self.of.active {
            // The library looks at the domain only where it opens a flow.
            let access = match up {
                false => Some((MXL_MONITORING_ACCESS_DOMAIN_UNAVAILABLE, MXL_ERR_UNKNOWN)),
                true if s.access == MXL_MONITORING_ACCESS_DOMAIN_UNAVAILABLE => {
                    Some((MXL_MONITORING_ACCESS_OPEN, MXL_STATUS_OK))
                }
                true => None,
            };
            if let Some((access, status)) = access {
                self.flow.access(access, status);
                let Some(again) = self.flow.snapshot() else {
                    return;
                };
                s = again;
            }
        }
        let Some(judged) = self.flow.judge(&self.last, &s) else {
            return;
        };
        self.last = s;
        if let Some(content) = level(&judged.stream) {
            self.content = content;
        }
        let clock = match clock {
            None => (0, None),
            Some(true) => (HEALTHY, None),
            Some(false) => (UNHEALTHY, Some("clock not verified in the set".into())),
        };
        // The library calls the link of a flow without a target up.
        let link = match up {
            true => (HEALTHY, None),
            false => (UNHEALTHY, Some("MXL domain unavailable".into())),
        };
        let levels = [
            link,
            level(&judged.connection).unwrap_or((HEALTHY, None)),
            clock,
            self.content.clone(),
        ];
        for (d, level) in self.domains.iter_mut().zip(levels) {
            d.take(now, self.delay, level, grace);
        }
        let worst = self.domains.iter().map(|d| d.level).max().unwrap_or(0);
        self.overall.level = if self.of.active { worst } else { 0 };
        let causes = (self.domains.iter())
            .filter(|d| d.level == self.overall.level)
            .filter_map(|d| d.cause.as_deref());
        let causes = causes.collect::<Vec<_>>().join("; ");
        (self.overall).explain((self.overall.level > HEALTHY).then_some(causes));
    }

    /// Records what a tick due at `due` found of the input.
    fn found<M: IndexMath>(
        &mut self,
        (from, to): (u64, u64),
        rate: Rate,
        found: Found,
        due: u64,
        math: &M,
    ) {
        if self.rate != Some(rate) {
            self.rate = Some(rate);
            self.flow.format(self.of.samples, rate);
        }
        // libmxl names samples by the end of their range.
        let index = if self.of.samples { to } else { from };
        let units = to.saturating_sub(from);
        self.units = units;
        let f = &mut self.flow;
        match found {
            Found::Good => f.read(MXL_STATUS_OK, index, units),
            Found::Failed(Failure::Late | Failure::HeadBackwards | Failure::TooEarly) => {
                // The library counts an index late only past its media
                // timestamp, which a writer ahead of it is read before.
                if due > math.time_of(rate, index) {
                    f.read(MXL_ERR_OUT_OF_RANGE_TOO_EARLY, index, units);
                } else {
                    f.skipped(units);
                }
            }
            Found::Failed(Failure::TooLate) => {
                // Counted nowhere by itself.
                f.read(MXL_ERR_OUT_OF_RANGE_TOO_LATE, index, units);
                f.skipped(units);
            }
            Found::Failed(Failure::Stale { .. }) => {
                f.read_content(MXL_MONITORING_CONTENT_MISSING, index, units)
            }
            Found::Failed(Failure::Invalid) => {
                f.read_content(MXL_MONITORING_CONTENT_INVALID, index, units)
            }
            Found::Failed(Failure::Partial { .. }) => {
                f.read_content(MXL_MONITORING_CONTENT_INCOMPLETE, index, units)
            }
            Found::Failed(Failure::Malformed { .. }) => {
                f.read_content(MXL_MONITORING_CONTENT_WRONG_SIZE, index, units)
            }
            Found::Refused => f.read_content(MXL_MONITORING_CONTENT_WRONG_FORMAT, index, units),
            Found::Failed(Failure::FlowInvalid) => f.read(MXL_ERR_FLOW_INVALID, index, units),
            Found::Failed(Failure::BadRange { .. }) => f.read(MXL_ERR_INVALID_ARG, index, units),
            Found::Failed(Failure::Mxl(status)) => f.read(status, index, units),
            // The library counts the first of a run as the flow's loss.
            Found::NoFlow => f.read(MXL_ERR_FLOW_NOT_FOUND, index, units),
            Found::Unread => {}
        }
    }

    /// Records what became of tick `tick` of indices `from..to`; `late`
    /// says that an input of it was filled.
    fn written(&mut self, tick: u64, (from, to): (u64, u64), fate: Fate, late: bool) {
        // Its failed write was recorded instead. A step that was away for
        // two ticks reports the later one's failure ahead of both.
        if self.failed >= Some(tick) {
            return;
        }
        let index = if self.of.samples { to } else { from };
        let units = to - from;
        if let Fate::Withheld(_) = fate {
            // The library has no outcome for it.
            return self.flow.write(MXL_ERR_UNKNOWN, index, units);
        }
        // Also what carries no essence was written: without this the
        // library says that nothing is committed.
        self.flow.write(MXL_STATUS_OK, index, units);
        if fate == Fate::Invalid {
            self.flow.write_invalid(index, units);
        }
        if late || matches!(fate, Fate::Filled(_)) {
            self.flow.input_late(index, units);
        }
    }

    /// Whether the counters and messages are of the last reset `observed`
    /// holds.
    fn current(&self, observed: &Observed) -> bool {
        self.reset == observed.resets.get(&self.path).copied().unwrap_or(0)
    }
}

/// The monitors of an instance's NMOS ports on one engine. The supervisor
/// feeds them; IS-12 sessions read them from their own threads.
#[derive(Default)]
pub struct Monitors {
    /// The MXL domain's directory.
    domain: PathBuf,
    /// A singleton uses no external synchronisation.
    singleton: bool,
    ports: Mutex<Vec<Port>>,
}

impl Monitors {
    /// The monitors of `ports`, written at `rate`, judged by `lib`, in a
    /// singleton or in an engine of a set.
    pub fn new(
        lib: LibmxlMonitoring,
        ports: Vec<Monitored>,
        rate: Rate,
        domain: PathBuf,
        singleton: bool,
    ) -> Result<Monitors, String> {
        let lib = Arc::new(lib);
        let ports = ports.into_iter().map(|of| {
            let mut flow = Flow::new(&lib, &of.name, of.sender)?;
            if !of.active {
                flow.disconnect();
            } else if of.sender {
                flow.format(of.samples, rate);
            }
            let start = || flow.snapshot().ok_or("libmxl-monitoring: no snapshot");
            let (last, baseline) = (start()?, start()?);
            let block = if of.sender {
                "sender-monitors"
            } else {
                "receiver-monitors"
            };
            let level = |level| Domain {
                level,
                ..Default::default()
            };
            let active = u8::from(of.active);
            Ok(Port {
                path: vec!["root".into(), block.into(), of.name.clone()],
                of,
                flow,
                rate: None,
                units: 0,
                failed: None,
                due: None,
                delay: DELAY_S * SECOND,
                last,
                baseline,
                reset: 0,
                content: (active, None),
                domains: [HEALTHY, active, 0, active].map(level),
                overall: level(active),
            })
        });
        Ok(Monitors {
            domain,
            singleton,
            ports: Mutex::new(ports.collect::<Result<_, String>>()?),
        })
    }

    fn ports(&self) -> MutexGuard<'_, Vec<Port>> {
        self.ports.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records one report of the lane, drained at `now`. `filled` says
    /// whether an input was filled or refused at the report's tick, and
    /// `clock` whether a replica's clock is verified, `None` for a
    /// singleton.
    pub fn report<M: IndexMath>(
        &self,
        report: &Report,
        schedule: &Schedule<M>,
        filled: impl Fn() -> bool,
        now: u64,
        clock: Option<bool>,
    ) {
        let (tick, sender, index) = match *report {
            Report::Read { input, tick, .. } => (tick, false, Some(input)),
            Report::WriteFailed { output, tick, .. } => (tick, true, Some(output)),
            Report::Tick { tick, .. } => (tick, true, None),
            Report::Gap { from, .. } => (from, true, None),
            _ => return,
        };
        let (Some(range), Some(times)) = (schedule.range(tick), schedule.times(tick)) else {
            return;
        };
        // Read before the reports: one that came after it is of a later time.
        let now = now.max(times.due);
        let gap = matches!(report, Report::Gap { .. });
        for p in self.ports().iter_mut().filter(|p| {
            p.of.active && (gap || p.of.sender == sender && index.is_none_or(|i| i == p.of.index))
        }) {
            p.flow.clock.store(now, Ordering::Relaxed);
            let (from, to) = (range.start, range.end);
            match *report {
                Report::Read {
                    from,
                    to,
                    rate,
                    found,
                    ..
                } => p.found((from, to), rate, found, times.due, schedule.math()),
                Report::Tick { fate, digest, .. } => {
                    p.written(tick, (from, to), fate, digest != 0 || filled())
                }
                Report::WriteFailed { status, .. } => {
                    let index = if p.of.samples { to } else { from };
                    p.flow.write(status, index, to - from);
                    p.failed = Some(tick);
                    // Its tick follows, and is what a judgement waits for.
                    continue;
                }
                Report::Gap { from: first, to } if !p.of.sender => {
                    p.flow.skipped(p.units * to.saturating_sub(first))
                }
                _ => p.flow.write(MXL_ERR_UNKNOWN, from, to - from),
            }
            p.turn(now, 0, clock, &self.domain);
        }
    }

    /// Takes over at `now` what the log says of the monitors, and judges
    /// those no report came for. `tick_ns` is the lane's tick period.
    pub fn turn(&self, observed: &Observed, tick_ns: u64, now: u64, clock: Option<bool>) {
        for p in self.ports().iter_mut() {
            let set = observed.properties.get(&(p.path.clone(), 3, 3));
            let delay = set.and_then(|v| v.parse::<u64>().ok()).unwrap_or(DELAY_S);
            p.delay = delay.saturating_mul(SECOND);
            if !p.current(observed)
                && let Some(s) = p.flow.snapshot()
            {
                p.reset = observed.resets.get(&p.path).copied().unwrap_or(0);
                p.baseline = s;
                for d in p.domains.iter_mut().chain([&mut p.overall]) {
                    (d.transitions, d.message) = (0, None);
                }
            }
            p.turn(now, 2 * tick_ns, clock, &self.domain);
        }
    }

    /// The judged properties of the monitors in `device`, with the resets
    /// `observed` holds applied.
    pub fn values(&self, device: &Device, observed: &Observed) -> Values {
        let mut out = Values::new();
        for p in self.ports().iter() {
            let Some(oid) = device.oid(&p.path) else {
                continue;
            };
            let current = p.current(observed);
            let message = |d: &Domain| json!(d.message.as_ref().filter(|_| current));
            out.insert((oid, 3, 1), json!(p.overall.level));
            out.insert((oid, 3, 2), message(&p.overall));
            // Not known here for a set.
            let source = self.singleton.then_some("internal");
            out.insert((oid, 4, 10), json!(source));
            for (d, first) in p.domains.iter().zip(PROPERTIES) {
                let transitions = if current { d.transitions } else { 0 };
                out.insert((oid, 4, first), json!(d.level));
                out.insert((oid, 4, first + 1), message(d));
                out.insert((oid, 4, first + 2), json!(transitions));
            }
        }
        out
    }

    /// The counters method `4m<method>` of the monitor at `path` answers:
    /// a receiver's lost and late packets, a sender's transmission errors.
    pub fn counters(&self, path: &[String], method: u16, observed: &Observed) -> Vec<Value> {
        let ports = self.ports();
        let Some(p) = ports.iter().find(|p| p.path == path) else {
            return Vec::new();
        };
        let which = match (p.of.sender, method) {
            (true, _) => MXL_MONITORING_BCP008_TRANSMISSION_ERROR,
            (_, 1) => MXL_MONITORING_BCP008_LOST,
            _ => MXL_MONITORING_BCP008_LATE,
        };
        let Some(now) = p.flow.snapshot() else {
            return Vec::new();
        };
        // A reset not taken over yet leaves none counted.
        let from = match p.current(observed) {
            true => &p.baseline,
            false => &now,
        };
        p.flow.counters(from, &now, which)
    }
}

#[cfg(test)]
mod tests;
