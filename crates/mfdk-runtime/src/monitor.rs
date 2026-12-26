//! The BCP-008 monitors of the ports with an NMOS role.
//!
//! ```text
//! lane's reports -> report(): records each in libmxl-monitoring
//!                     |
//! TAI second over ----+-> the port's next record, or two ticks without
//!                         one: two snapshots -> the library's statuses
//!                     |          of this engine
//! contact reports <---+-> share(): in a set, merged with the other
//!                     |          engines' half a second later
//!                     +-> reporting delay, transition counts, messages
//! observed state -> follow(): the IS-05 activations, applied with the
//!                         first tick from each one's apply point on
//! IS-12 sessions <------- values(), counters()
//! ```
//!
//! libmxl-monitoring judges the flows; what is here is what it leaves to
//! its caller: when to judge, the clock, and the timing BCP-008 sets for
//! the reported statuses.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use mfdk_mxl::read::Failure;
use mfdk_nmos::device::{Device, Values};
use mfdk_obs::metrics::{Gauge, Registry};
use mfdk_replica::NodeId;
use mfdk_replica::observe::Observed;
use mfdk_replica::report::{PortRecord, PortTotal, cause};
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
use xxhash_rust::xxh3::xxh3_64;

use crate::exit::Exit;
use crate::routes;

const SECOND: u64 = 1_000_000_000;
/// How often the engines of a set exchange what they judged, in ns.
const STEP: u64 = SECOND / 10;
/// `statusReportingDelay` in seconds, until a controller sets it.
const DELAY_S: u64 = 3;

/// The statuses MS-05-02 numbers alike in each domain: 0 inactive, or not
/// used, then healthy, partially healthy and unhealthy.
const HEALTHY: u8 = 1;
const PARTIAL: u8 = 2;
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

    /// Points the flow at the MXL flow `id`; `None` leaves it without a
    /// target, which reads inactive until the next record.
    fn target(&mut self, id: Option<&str>) {
        // An id with a NUL names no flow.
        let id = id.map(|id| CString::new(id).unwrap_or_default());
        let id = id.as_ref().map_or(ptr::null(), |id| id.as_ptr());
        // SAFETY: the flow is of the live context, as in every call below,
        // and the library copies the id.
        unsafe { self.lib.mxlMonitoringSetFlowTarget(self.flow, id) };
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

/// The status of one domain over the engines of a set, from each one's,
/// named by its slot. An engine covers for the others as one interface
/// does for another: with one healthy the set is at worst partially
/// healthy, and with none it is as its best engine.
fn merge(engines: &[(&str, u8, Option<&str>)]) -> Level {
    let levels = || engines.iter().map(|(_, level, _)| *level);
    let best = levels().min().unwrap_or(0);
    let worst = levels().max().unwrap_or(0);
    let level = match worst > best.max(HEALTHY) {
        true => best.max(PARTIAL),
        false => worst,
    };
    let told = |&(slot, _, cause): &(&str, u8, Option<&str>)| {
        cause.map(|cause| format!("engine {slot}: {cause}"))
    };
    let causes = engines.iter().filter_map(told).collect::<Vec<_>>();
    (level, (level > HEALTHY).then(|| causes.join(", ")))
}

const CLOCK: &str = "clock not verified in the set";
const LINK: &str = "MXL domain unavailable";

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
    /// after an activation the reported one gets no worse.
    fn take(&mut self, now: u64, delay: u64, (level, cause): Level, grace: bool) {
        for (l, since) in (0..).zip(&mut self.since) {
            *since = (level <= l).then(|| since.unwrap_or(now).min(now));
        }
        if level == 0 || self.level == 0 {
            self.level = level.min(HEALTHY);
        }
        if level > self.level {
            if grace {
                return;
            }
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

    /// Starts over at `level`, healthy or inactive, at an activation.
    fn restart(&mut self, level: u8) {
        (self.level, self.since) = (level, [None; 4]);
        self.explain(None);
    }

    fn reset(&mut self) {
        (self.transitions, self.message) = (0, None);
    }
}

/// The series of a port's statuses: the overall one, then the domains'.
pub fn series(r: &Registry, port: &str, sender: bool) -> [Gauge; 5] {
    let (monitor, flow, content) = match sender {
        true => ("sender", "transmission", "essence"),
        false => ("receiver", "connection", "stream"),
    };
    let port = format!("{monitor}.{port}");
    ["overall", "link", flow, "external_synchronization", content].map(|domain| {
        let labels = [("port", port.as_str()), ("domain", domain)];
        r.gauge("mfdk_nmos_monitor_status", &labels)
    })
}

/// A port to monitor.
pub struct Monitored {
    pub name: String,
    pub sender: bool,
    /// The input or output of the lane it is.
    pub index: usize,
    /// Its indices are samples, not grains.
    pub samples: bool,
    /// The id of the flow configured for it, if one is.
    pub flow: Option<String>,
    /// The IS-05 command that connects it.
    pub command: String,
    /// Its [`series`].
    pub series: [Gauge; 5],
}

/// An IS-05 activation: its apply point, parameters and activation.
type Activation = (u64, (String, String));

struct Port {
    of: Monitored,
    /// The monitor's role path in the device model.
    path: Vec<String>,
    flow: Flow,
    /// Whether it has a flow. What an inactive port's ticks report is not
    /// recorded: the library would take the flow for open again.
    active: bool,
    /// The activations the log holds for it, and the one in force here.
    activations: Vec<Activation>,
    applied: Option<Activation>,
    /// `autoResetCountersAndMessages`.
    auto_reset: bool,
    /// The rate its format was set to last.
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
    /// The stamp of the last reset taken over.
    reset: u64,
    /// When this process first looked at the port, and the reset its
    /// `baseline` is of: an activation or a log entry, 0 for the start.
    born: Option<u64>,
    epoch: u64,
    /// The statuses judged last, of this engine alone.
    judged: [Level; 4],
    /// The digest that names the port in the contact reports.
    key: u64,
    /// In a set, the engines' counts summed since the reset `total.0`, and
    /// what each engine's were when they were added last, with their reset.
    total: (u64, [u64; 3]),
    added: BTreeMap<NodeId, (u64, [u64; 3])>,
    /// The last content status that said something.
    content: Level,
    domains: [Domain; 4],
    overall: Domain,
}

impl Port {
    /// Brings into force at `now` the activation that applies at `t`, and
    /// says whether what a tick starting there reports is of the port as
    /// it is. A tick from before the one in force is not, and undoes
    /// nothing; one from over a second and `patience` before is of a clock
    /// set back.
    fn activate(&mut self, t: u64, patience: u64, now: u64) -> bool {
        let born = *self.born.get_or_insert(now);
        if let Some((at, _)) = self.applied
            && (t + 1..t.saturating_add(SECOND + patience)).contains(&at)
        {
            return false;
        }
        let i = self.activations.partition_point(|(at, _)| *at <= t);
        let next = i.checked_sub(1).map(|i| &self.activations[i]);
        if next == self.applied.as_ref() {
            return self.active;
        }
        self.applied = next.cloned();
        // One in force before this process started counted nothing here.
        let at = self.applied.as_ref().map_or(0, |(at, _)| *at);
        let new = at >= born;
        let id = match &self.applied {
            Some((_, (params, _))) => {
                routes::flow(&serde_json::from_str(params).unwrap_or_default())
            }
            None => self.of.flow.clone(),
        };
        self.active = id.is_some();
        self.flow.clock.store(now, Ordering::Relaxed);
        self.flow.target(id.as_deref());
        // The library forgets the format with the target.
        self.rate = None;
        // The statuses that can be inactive, connection and content.
        let level = u8::from(self.active);
        self.domains[1].restart(level);
        self.domains[3].restart(level);
        self.content = (level, None);
        self.sum();
        if self.active && self.auto_reset && new {
            self.reset(at);
        }
        if let Some(s) = self.flow.snapshot() {
            self.last = s;
        }
        self.due = None;
        self.active
    }

    /// Counts anew from here, for the reset at `at`, and drops the
    /// messages.
    fn reset(&mut self, at: u64) {
        if let Some(s) = self.flow.snapshot() {
            self.baseline = s;
        }
        // Also past a clock set back, a reset is later than the one before.
        self.epoch = at.max(self.epoch + 1);
        self.total = (self.epoch, [0; 3]);
        for d in self.domains.iter_mut().chain([&mut self.overall]) {
            d.reset();
        }
    }

    /// The overall status: the worst of the domains', with their causes.
    /// Exports them all.
    fn sum(&mut self) {
        let worst = self.domains.iter().map(|d| d.level).max().unwrap_or(0);
        self.overall.level = if self.active { worst } else { 0 };
        let causes = (self.domains.iter())
            .filter(|d| d.level == self.overall.level)
            .filter_map(|d| d.cause.as_deref());
        let causes = causes.collect::<Vec<_>>().join("; ");
        (self.overall).explain((self.overall.level > HEALTHY).then_some(causes));
        let levels = [&self.overall].into_iter().chain(&self.domains);
        for (gauge, d) in self.of.series.iter().zip(levels) {
            gauge.set(d.level.into());
        }
    }

    /// Sets the format of the flow once, and again with each target.
    fn format(&mut self, rate: Rate) {
        if self.rate != Some(rate) {
            self.rate = Some(rate);
            self.flow.format(self.of.samples, rate);
        }
    }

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
            self.judge(now, clock, path);
            // A singleton's clock is not used; a set's engines merge first.
            if clock.is_none() {
                self.take(now, self.judged.clone(), self.settling(now), true);
            }
        }
    }

    /// Whether the port is within its reporting delay after an activation
    /// or the start.
    fn settling(&self, now: u64) -> bool {
        (self.due).is_none_or(|(_, since)| now.saturating_sub(since) < self.delay)
    }

    /// Judges what this engine recorded since the last judgement.
    fn judge(&mut self, now: u64, clock: Option<bool>, path: &Path) {
        self.flow.clock.store(now, Ordering::Relaxed);
        // What the library does not answer leaves the statuses as they were.
        let Some(mut s) = self.flow.snapshot() else {
            return;
        };
        let up = std::fs::read_dir(path).is_ok();
        if self.active {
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
            Some(false) => (UNHEALTHY, Some(CLOCK.into())),
        };
        // The library calls the link of a flow without a target up.
        let link = match up {
            true => (HEALTHY, None),
            false => (UNHEALTHY, Some(LINK.into())),
        };
        self.judged = [
            link,
            level(&judged.connection).unwrap_or((HEALTHY, None)),
            clock,
            self.content.clone(),
        ];
    }

    /// Reports the statuses `levels`, judged at `now`. An engine that does
    /// not `count` leaves the transitions to the one of its set that does.
    fn take(&mut self, now: u64, levels: [Level; 4], grace: bool, count: bool) {
        for (d, level) in self.domains.iter_mut().zip(levels) {
            let before = d.transitions;
            d.take(now, self.delay, level, grace);
            if !count {
                d.transitions = before;
            }
        }
        self.sum();
    }

    /// The counts from the baseline to `now` in one row: a receiver's lost
    /// units, then its late ones, or a sender's failed commits.
    fn counts(&self, now: &Snapshot) -> [u64; 3] {
        let mut out = [0; 3];
        let all = (self.kinds().iter()).flat_map(|k| self.flow.counters(&self.baseline, now, *k));
        for (n, c) in out.iter_mut().zip(all) {
            *n = c["value"].as_u64().unwrap_or(0);
        }
        out
    }

    fn kinds(&self) -> &'static [u32] {
        match self.of.sender {
            true => &[MXL_MONITORING_BCP008_TRANSMISSION_ERROR],
            false => &[MXL_MONITORING_BCP008_LOST, MXL_MONITORING_BCP008_LATE],
        }
    }

    /// What this engine tells the others of the port.
    fn record(&self, now: u64) -> PortRecord {
        let counts = self.flow.snapshot().map(|s| self.counts(&s));
        PortRecord {
            port: self.key,
            activation: self.applied.as_ref().map_or(0, |(at, _)| *at),
            settling: self.settling(now),
            levels: [0, 1, 2, 3].map(|i| self.judged[i].0),
            causes: [1, 3].map(|i| cause(self.judged[i].1.as_deref().unwrap_or_default())),
            epoch: self.epoch,
            counts: counts.unwrap_or_default(),
            total: PortTotal {
                epoch: self.total.0,
                transitions: [0, 1, 2, 3].map(|i| self.domains[i].transitions),
                counts: self.total.1,
            },
        }
    }

    /// Takes over a total another engine holds: of a later reset in whole,
    /// of the same one what is higher.
    fn adopt(&mut self, theirs: &PortTotal) {
        if theirs.epoch < self.total.0 {
            return;
        }
        if theirs.epoch > self.total.0 {
            self.total = (theirs.epoch, [0; 3]);
            self.domains.iter_mut().for_each(|d| d.transitions = 0);
        }
        // All a process counted that started after the reset is since it.
        if self.born.is_some_and(|born| theirs.epoch <= born) {
            self.epoch = theirs.epoch;
        }
        for (mine, theirs) in self.total.1.iter_mut().zip(theirs.counts) {
            *mine = theirs.max(*mine);
        }
        for (d, theirs) in self.domains.iter_mut().zip(theirs.transitions) {
            d.transitions = theirs.max(d.transitions);
        }
    }

    /// Reports the statuses of the set at `now`, from this engine's record
    /// and those `heard`, over the voting `engines`, by their slots.
    ///
    /// Every engine merges the same records. The one of the lowest id that
    /// is past its reporting delay counts, the transitions and the engines'
    /// counts, and the others adopt its totals. So one that takes over goes
    /// on from them.
    fn merge(
        &mut self,
        now: u64,
        me: NodeId,
        engines: &[(NodeId, String)],
        heard: &[(NodeId, PortRecord)],
    ) {
        let own = self.record(now);
        let heard = heard.iter().filter(|(_, r)| r.port == self.key);
        let all = [(me, &own)]
            .into_iter()
            .chain(heard.map(|(id, r)| (*id, r)));
        let all = all.filter(|(id, _)| *id == me || engines.iter().any(|(e, _)| e == id));
        let all: Vec<_> = all.collect();
        let settled =
            |(_, r): &&(NodeId, &PortRecord)| !r.settling && r.activation == own.activation;
        let silent = |id| !all.iter().any(|(e, _)| *e == id);
        let counted = all.iter().filter(settled).map(|(id, _)| *id).min();
        // With none settled there is nothing to report but a recovery, and
        // an engine just started may not have heard the others yet.
        let grace = counted.is_none() || own.settling && engines.iter().any(|(id, _)| silent(*id));
        let count =
            me == counted.unwrap_or_else(|| all.iter().map(|(id, _)| *id).min().unwrap_or(me));

        for (id, r) in &all {
            if r.epoch != self.total.0 {
                continue;
            }
            let (epoch, last) = self
                .added
                .insert(*id, (r.epoch, r.counts))
                .unwrap_or_default();
            if !count {
                continue;
            }
            let last = if epoch == r.epoch { last } else { [0; 3] };
            for ((sum, n), last) in self.total.1.iter_mut().zip(r.counts).zip(last) {
                // Below the last, the engine started again from 0.
                *sum += n.checked_sub(last).unwrap_or(n);
            }
        }
        (self.added).retain(|id, _| *id == me || engines.iter().any(|(e, _)| e == id));

        let slot = |id: NodeId| {
            engines
                .iter()
                .find(|(e, _)| *e == id)
                .map_or("", |(_, s)| s)
        };
        let mut judged: Vec<_> = all.iter().filter(settled).collect();
        if judged.is_empty() {
            judged = all.iter().filter(|(id, _)| *id == me).collect();
        }
        let levels = [0, 1, 2, 3].map(|i| {
            let mut of: Vec<_> = judged
                .iter()
                .map(|(id, r)| {
                    let cause = match i {
                        0 => LINK,
                        1 => &r.causes[0],
                        2 => CLOCK,
                        _ => &r.causes[1],
                    };
                    (
                        slot(*id),
                        r.levels[i],
                        (r.levels[i] > HEALTHY).then_some(cause),
                    )
                })
                .collect();
            // An engine that is gone is a leg down, and nothing else.
            if i == 0 {
                let gone = engines.iter().filter(|(id, _)| silent(*id));
                of.extend(gone.map(|(_, s)| (&**s, UNHEALTHY, Some("does not report"))));
            }
            of.sort_unstable();
            merge(&of)
        });
        self.take(now, levels, grace, count);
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
        self.format(rate);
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
    /// The number of the last [`STEP`] shared.
    shared: AtomicU64,
}

impl Monitors {
    /// The monitors of `ports`, judged by `lib`, in a singleton or in an
    /// engine of a set.
    pub fn new(
        lib: LibmxlMonitoring,
        ports: Vec<Monitored>,
        domain: PathBuf,
        singleton: bool,
    ) -> Result<Monitors, String> {
        let lib = Arc::new(lib);
        let ports = ports.into_iter().map(|of| {
            let mut flow = Flow::new(&lib, &of.name, of.sender)?;
            flow.target(of.flow.as_deref());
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
            let active = u8::from(of.flow.is_some());
            let mut port = Port {
                path: vec!["root".into(), block.into(), of.name.clone()],
                key: xxh3_64(of.command.as_bytes()),
                active: of.flow.is_some(),
                of,
                flow,
                activations: Vec::new(),
                applied: None,
                auto_reset: true,
                rate: None,
                units: 0,
                failed: None,
                due: None,
                delay: DELAY_S * SECOND,
                last,
                baseline,
                reset: 0,
                born: None,
                epoch: 0,
                judged: [HEALTHY, active, 0, active].map(|level| (level, None)),
                total: (0, [0; 3]),
                added: BTreeMap::new(),
                content: (active, None),
                domains: [HEALTHY, active, 0, active].map(level),
                overall: level(active),
            };
            port.sum();
            Ok(port)
        });
        Ok(Monitors {
            domain,
            singleton,
            ports: Mutex::new(ports.collect::<Result<_, String>>()?),
            shared: AtomicU64::new(0),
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
        let patience = 2 * schedule.tick_ns();
        for p in self
            .ports()
            .iter_mut()
            .filter(|p| gap || p.of.sender == sender && index.is_none_or(|i| i == p.of.index))
        {
            if !p.activate(times.start, patience, now) {
                continue;
            }
            if p.of.sender {
                p.format(schedule.rate());
            }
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

    /// Takes over what the log says of the monitors: their settings, the
    /// resets, and the activations, which [`Monitors::report`] and
    /// [`Monitors::turn`] bring into force.
    pub fn follow(&self, observed: &Observed) {
        for p in self.ports().iter_mut() {
            let set = |level, index| observed.properties.get(&(p.path.clone(), level, index));
            let delay = set(3, 3).and_then(|v| v.parse::<u64>().ok());
            let auto_reset = set(4, 14).is_none_or(|v| v != "false");
            p.delay = delay.unwrap_or(DELAY_S).saturating_mul(SECOND);
            p.auto_reset = auto_reset;
            let active = (observed.connections.get(&p.of.command)).map_or(&[][..], |c| &c.active);
            if p.activations != active {
                p.activations = active.to_vec();
            }
            if !p.current(observed) {
                p.reset = observed.resets.get(&p.path).copied().unwrap_or(0);
                let at = p.reset;
                // One the set's total is past already, learnt late by an
                // engine that took that total over: all it counted is since.
                let held = at <= p.epoch && p.born.is_some_and(|born| p.epoch <= born);
                if !held {
                    p.reset(at);
                }
            }
        }
    }

    /// Judges at `now` the ports no report came for. `tick_ns` is the
    /// lane's tick period.
    pub fn turn(&self, tick_ns: u64, now: u64, clock: Option<bool>) {
        let patience = 2 * tick_ns;
        for p in self.ports().iter_mut() {
            p.activate(now.saturating_sub(patience), patience, now);
            p.turn(now, patience, clock, &self.domain);
        }
    }

    /// In a set, exchanges the ports' records with the other engines every
    /// [`STEP`]: `exchange` takes this engine's and returns this engine's id
    /// and what the others reported. `engines` are the voters that are
    /// engines, with their slots.
    ///
    /// The statuses are merged half a second past each second, by when every
    /// engine judged it, so that one fault is one transition. The totals are
    /// adopted at each step, sooner than another engine can take the lead.
    pub fn share(
        &self,
        now: u64,
        engines: &[(NodeId, String)],
        exchange: impl FnOnce(Vec<PortRecord>) -> (NodeId, Vec<(NodeId, PortRecord)>),
    ) {
        let step = now / STEP;
        let last = self.shared.swap(step, Ordering::Relaxed);
        if self.singleton || last == step {
            return;
        }
        // The ports are let go: a thread holding the exchange waits for the
        // commands, and an IS-12 session holding those for the ports.
        let own = self.ports().iter().map(|p| p.record(now)).collect();
        let (me, heard) = exchange(own);
        let mut ports = self.ports();
        let second = |step: u64| (step * STEP + SECOND / 2) / SECOND;
        for p in ports.iter_mut() {
            let key = p.key;
            for (_, r) in heard.iter().filter(|(_, r)| r.port == key) {
                p.adopt(&r.total);
            }
            if second(last) != second(step) {
                p.merge(now, me, engines, &heard);
            }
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
    /// a receiver's lost and late packets, a sender's transmission errors,
    /// in a set summed over the engines.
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
        let mut counters = p.flow.counters(from, &now, which);
        if !self.singleton {
            // The total has the kinds before this one first.
            let before = p.kinds().iter().take_while(|k| **k != which);
            let before = before.map(|k| p.flow.counters(from, &now, *k).len()).sum();
            let total = p.total.1.iter().skip(before);
            for (c, n) in counters.iter_mut().zip(total) {
                c["value"] = json!(if p.current(observed) { *n } else { 0 });
            }
        }
        counters
    }
}

#[cfg(test)]
mod tests;
