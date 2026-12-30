//! The runtime's series and its ops listener: what the lane's reports,
//! the RT set-up, the replica and the cgroup say, kept in the
//! `metrics-schema.json` series, and the function's own metrics and log
//! records from the tick thread.
//!
//! ```text
//! tick thread --Report ring--> supervisor --> Obs::report --> Registry
//!             --Record ring--> supervisor --> Obs::sample --> Logger
//! main thread: Obs::start, the ops listener serves Registry::render
//! ```

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use mfdk_api::telemetry::{Latest, Published};
use mfdk_describe::telemetry::TelemetryType;
use mfdk_describe::tick::{InputState, Records};
use mfdk_mxl::read::Failure;
use mfdk_obs::health::{Beat, Health};
use mfdk_obs::log::{self, Record, events};
use mfdk_obs::metrics::{self, Counter, Function, Gauge, Histogram, Kind, OneOf, Registry};
use mfdk_obs::{build_info, cgroup};
use mfdk_replica::NodeId;
use mfdk_replica::exchange::{Exchange, tai_now};
use mfdk_replica::pki;
use mfdk_replica::restart::Cause;
use mfdk_replica::series::{Peers, Timeline, Transport, Voter};
use mfdk_rt::lane::{Counts, Fate, Found, Reason, Reopened, Report};
use mfdk_rt::latest::{Reader, Writer, latest};
use mfdk_rt::ring::{Consumer, Producer, ring};
use mfdk_rt::setup;
use mfdk_time::ClockStatus;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::bounds::Failed;
use crate::secrets::Secrets;

/// The records of the tick thread its ring holds before it drops one.
pub const RECORDS: usize = 1024;

/// The process's [`Obs`], once [`start`] built it.
pub fn get() -> Option<&'static Obs> {
    OBS.get()
}

static OBS: OnceLock<Obs> = OnceLock::new();

/// What [`Obs::new`] needs of the instance.
pub struct Booking<'a> {
    pub descriptor: &'a Value,
    /// `singleton`, `lockstep` or `2w`.
    pub profile: &'a str,
    /// The replica slot; 0 for a singleton.
    pub slot: u32,
    /// The compatibility key, hex.
    pub key: String,
    /// The config hash, hex, of an engine of a set; a singleton has none.
    pub config_hash: Option<String>,
    /// The slots of the other voters; none for a singleton.
    pub peers: Vec<String>,
    pub inputs: Vec<&'a str>,
    pub outputs: Vec<&'a str>,
    /// Whether each input exports its commit lateness histogram, configured in
    /// `metrics.inputLatenessHistogram`.
    pub input_histogram: bool,
    /// The lane's tick period, in ns: the unit of the output commit
    /// lateness ladder.
    pub tick_ns: u64,
}

struct Output {
    name: String,
    ticks: Counter,
    misses: Counter,
    overrun: Counter,
    outcomes: OneCounter,
    member: OneOf,
    /// Its sender is switched off.
    off: AtomicBool,
    write_failures: Counter,
    withheld: Option<OneCounter>,
    load: Histogram,
    wake_late: Histogram,
    commit: CommitWindow,
    /// The end of its newest committed tick, TAI ns; 0 before one.
    head: AtomicU64,
    /// A write of the tick whose [`Report::Tick`] comes next failed.
    failed: AtomicBool,
    head_offset: Gauge,
}

/// A commit lateness histogram, and the least commit lateness of the last
/// completed window.
struct CommitWindow {
    histogram: Option<Histogram>,
    least: Gauge,
    window: Mutex<Least>,
}

impl CommitWindow {
    /// The series `<series>_min_seconds`, and `<series>_seconds` where
    /// `histogram` asks for it.
    /// `scale` multiplies the schema's bounds.
    fn new(
        r: &Registry,
        series: &str,
        labels: &[(&str, &str)],
        histogram: bool,
        scale: f64,
    ) -> Self {
        let least = r.gauge(&format!("{series}_min_seconds"), labels);
        least.set(f64::NAN);
        CommitWindow {
            histogram: histogram
                .then(|| r.histogram_scaled(&format!("{series}_seconds"), labels, scale)),
            least,
            window: Mutex::default(),
        }
    }

    /// An index ending at `end` committed `lateness` ns after it, which
    /// the histogram takes as `observed` ns.
    fn take(&self, end: u64, lateness: i64, observed: i64) {
        if let Some(h) = &self.histogram {
            h.observe(observed as f64 / 1e9);
        }
        let done = self
            .window
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take(end, lateness);
        if let Some(least) = done {
            self.least.set(least as f64 / 1e9);
        }
    }

    fn reset(&self) {
        *self.window.lock().unwrap_or_else(|e| e.into_inner()) = Least::default();
        self.least.set(f64::NAN);
    }
}

/// The span of tick time over which the least commit lateness is taken.
const WINDOW_NS: u64 = 60_000_000_000;

/// The least commit lateness of the current window of tick time, in ns.
#[derive(Default)]
struct Least {
    window: u64,
    least: Option<i64>,
}

impl Least {
    /// Takes `lateness` of a tick ending at `end`, and returns the least of
    /// the window before once `end` is past it.
    fn take(&mut self, end: u64, lateness: i64) -> Option<i64> {
        let window = end / WINDOW_NS;
        let done = if window == self.window {
            None
        } else {
            self.window = window;
            self.least.take()
        };
        self.least = Some(self.least.map_or(lateness, |l| l.min(lateness)));
        done
    }
}

struct Input {
    name: String,
    /// Its state from the tick the lane took its change at.
    source: OneOf,
    /// The state the set gave it, which `/status` shows.
    given: Mutex<&'static str>,
    /// That state, and for a live input what its last read found.
    state: OneOf,
    /// Whether a read was good since the start.
    read: AtomicBool,
    decisions: OneCounter,
    /// Its committed flow's readable history and the upstream's earliest
    /// commit, in ns, once committed.
    history: Mutex<(Option<u64>, Option<i64>)>,
    offset: Gauge,
    /// The flow and the domain its info names, `None` for none.
    reads: Mutex<Option<(String, String)>>,
}

/// One counter per value of a closed label.
struct OneCounter(Vec<(String, Counter)>);

impl OneCounter {
    fn new(r: &Registry, name: &str, labels: &[(&str, &str)], label: &str) -> OneCounter {
        let values = metrics::closed(metrics::spec(name), label);
        OneCounter(
            values
                .into_iter()
                .map(|v| {
                    let mut l = labels.to_vec();
                    l.push((label, &v));
                    let c = r.counter(name, &l);
                    (v, c)
                })
                .collect(),
        )
    }

    fn inc(&self, value: &str) {
        if let Some((_, c)) = self.0.iter().find(|(v, _)| v == value) {
            c.inc();
        }
    }
}

/// The replica's series.
struct Replica {
    role: OneOf,
    term: Gauge,
    commit: Gauge,
    applied: Gauge,
    store_bytes: Gauge,
    store_bound: Gauge,
    reversals: Counter,
    unattributed: Gauge,
    gate_timeouts: Counter,
    committed_late: Counter,
    /// Per output.
    diverged: Vec<Gauge>,
    restarted: Vec<(&'static str, Gauge)>,
    rejoins: Vec<(&'static str, Counter)>,
    memory_resets: Counter,
    unhashed: Counter,
    /// Per output.
    no_majority: Vec<Counter>,
    verified: Gauge,
    guard: Gauge,
    lateness: Vec<Histogram>,
    peer_tls: pki::Watch,
    transport: Transport,
    peers: Mutex<(Peers, Voter)>,
    /// By outcome.
    resyncs: Vec<(String, Counter)>,
}

const RESYNCS: &str = "mfdk_replica_resync_total";
const RESTARTED: &str = "mfdk_replica_restarted_empty_timestamp_seconds";
const REJOINS: &str = "mfdk_replica_rejoins_total";

/// Why a process holds its start.
#[derive(Debug)]
pub enum Hold {
    /// Followed inputs hold the lane unbuilt: each one's name and why it
    /// is pending.
    InputsPending(Vec<Value>),
    /// The log gives no timing yet: the slots of the voters heard, its own
    /// included, and how many a majority needs.
    VotersPending { heard: Vec<String>, needed: usize },
    /// The building entry committed and the lane has not started, with
    /// the error of a build the MXL domain refused, if one was.
    LaneBuilding(Option<String>),
    /// The lane started on the other engines while the MXL domain refused
    /// this replica's build, with the error: it is a joiner, unready, that
    /// creates the refused flow again.
    Opening(String),
}

impl Hold {
    fn reason(&self) -> &'static str {
        match self {
            Hold::InputsPending(_) => "inputs_pending",
            Hold::VotersPending { .. } => "voters_pending",
            Hold::LaneBuilding(_) => "lane_building",
            Hold::Opening(_) => "opening",
        }
    }
}

/// The runtime's series and the function's.
pub struct Obs {
    pub registry: Arc<Registry>,
    pub health: Arc<Health>,
    lifecycle: OneOf,
    tick_beat: Counter,
    supervisor_beat: Counter,
    outputs: Vec<Output>,
    reopens: Vec<Counter>,
    reopen_reasons: OneCounter,
    inputs: Vec<Input>,
    /// Input changes not yet in force, in the order queued: input, state
    /// and the tick they apply from.
    changes: Mutex<VecDeque<(usize, &'static str, u64)>>,
    committed: Vec<CommitWindow>,
    /// What an output's commit margin is taken above, in ns: the earliest
    /// commit in force less one tick period.
    edge: AtomicI64,
    tick_ns: u64,
    replica: Option<Replica>,
    steps: Counter,
    telemetry_dropped: Counter,
    raise_refused: Counter,
    raise_capped: Gauge,
    ring_short: Gauge,
    start_bound: Gauge,
    write_ahead: Gauge,
    unlocked: Counter,
    leaked: Counter,
    kernel_tai: Gauge,
    inputs_pending: Gauge,
    lane_building: Gauge,
    replay_too_slow: Gauge,
    /// Each set-up step's worst outcome and its detail then.
    setup: Mutex<BTreeMap<String, (&'static str, String)>>,
    /// The build and the instance, as `/status` names them.
    build: Value,
    /// The replica's state at the last turn, as `/status` names it.
    replica_status: Mutex<Value>,
    start_hold: Mutex<Value>,
    ready_hold: Mutex<Option<Failed>>,
    setup_series: BTreeMap<String, OneOf>,
    throttled: Arc<AtomicU64>,
    pressure: Gauge,
    ring_shortfall: Gauge,
    function: String,
    events: Vec<(String, Vec<String>)>,
    records: Mutex<Option<Consumer<Record>>>,
    records_dropped: Arc<AtomicU64>,
    topics: Vec<Topic>,
    /// The telemetry values the tick thread overwrote before a turn.
    topics_dropped: AtomicU64,
    told_dropped: AtomicU64,
    /// The function's writes and records that named nothing it declared.
    function_dropped: Arc<AtomicU64>,
    told_function: AtomicBool,
    pub secrets: Secrets,
    auth_mode: OneOf,
    /// What sign-in reports to.
    pub auth: mfdk_api::series::Auth,
    /// What the command API's view streams report to.
    pub streams: mfdk_api::series::Streams,
    /// What the replica that receives commands reports to.
    pub(crate) commands: mfdk_api::series::Commands,
    /// What every replica counts of the commands in the log.
    pub(crate) timeline: Timeline,
    /// What the NMOS registrar reports to, with IS-04 on.
    pub nmos: Option<crate::nmos::Series>,
}

impl Obs {
    /// Registers every series the instance's process exports, and the
    /// function's, with `libmxl`'s sha256 and domain runtime key.
    pub fn new(b: &Booking<'_>, libmxl: (String, String)) -> Obs {
        let r = Arc::new(Registry::new());
        let function = b.descriptor["function"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let compute = b.descriptor["function"]["computeVersion"].to_string();
        r.gauge(
            "mfdk_build_info",
            &[
                ("mfdk_version", mfdk_obs::VERSION),
                ("compute_version", &compute),
                ("compat_key", &b.key),
                ("domain_runtime", &libmxl.1),
                ("libmxl_sha256", &libmxl.0),
            ],
        )
        .set(1.0);
        let slot = b.slot.to_string();
        r.gauge(
            "mfdk_instance_info",
            &[("profile", b.profile), ("replica", &slot)],
        )
        .set(1.0);
        let lifecycle = r.one_of("mfdk_lifecycle_state", &[], "state");
        lifecycle.set("starting");
        let beat = |thread| r.counter("mfdk_rt_heartbeat_total", &[("thread", thread)]);
        let replicated = b.profile != "singleton";
        let outputs = b
            .outputs
            .iter()
            .map(|o| Output::register(&r, o, replicated, b.tick_ns))
            .collect();
        let reopens = b
            .inputs
            .iter()
            .map(|i| r.counter("mfdk_input_reopens_total", &[("input", i)]))
            .collect();
        let inputs = b.inputs.iter().map(|i| Input::register(&r, i)).collect();
        let committed = (b.inputs.iter())
            .map(|i| {
                CommitWindow::new(
                    &r,
                    "mfdk_input_commit_lateness",
                    &[("input", i)],
                    b.input_histogram,
                    1.0,
                )
            })
            .collect();
        let replica = replicated.then(|| Replica::register(&r, b));
        let setup_series = metrics::closed(metrics::spec("mfdk_rt_setup"), "step")
            .into_iter()
            .map(|step| {
                let s = r.one_of("mfdk_rt_setup", &[("step", &step)], "outcome");
                (step, s)
            })
            .collect();
        let throttled = Arc::new(AtomicU64::new(0));
        r.counter_on(
            "mfdk_process_cpu_throttled_seconds_total",
            &[],
            throttled.clone(),
            1e-6,
        );
        let logger = log::logger();
        r.counter_on(
            "mfdk_log_records_suppressed_total",
            &[],
            logger.suppressed(),
            1.0,
        );
        r.counter_on(
            "mfdk_log_records_dropped_total",
            &[("thread_class", "control")],
            logger.dropped(),
            1.0,
        );
        if replicated {
            let dropped = logger.audit_dropped();
            r.counter_on("mfdk_audit_records_dropped_total", &[], dropped, 1.0);
        }
        let function_dropped = Arc::new(AtomicU64::new(0));
        r.counter_on(
            "mfdk_function_records_dropped_total",
            &[],
            function_dropped.clone(),
            1.0,
        );
        let records_dropped = Arc::new(AtomicU64::new(0));
        r.counter_on(
            "mfdk_log_records_dropped_total",
            &[("thread_class", "rt")],
            records_dropped.clone(),
            1.0,
        );
        let events = b.descriptor["logEvents"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|e| {
                let name = e["name"].as_str().unwrap_or_default().to_owned();
                let fields = e["fields"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|f| f.as_str().map(str::to_owned))
                    .collect();
                (name, fields)
            })
            .collect();
        let commands: Vec<&str> = (b.descriptor["components"][0]["commands"].as_object())
            .map(|c| c.keys().map(String::as_str).collect())
            .unwrap_or_default();
        Obs {
            lifecycle,
            tick_beat: beat("tick"),
            supervisor_beat: beat("supervisor"),
            outputs,
            reopens,
            reopen_reasons: OneCounter::new(&r, "mfdk_input_reopen_reasons_total", &[], "reason"),
            inputs,
            changes: Mutex::default(),
            committed,
            edge: AtomicI64::new(0),
            tick_ns: b.tick_ns,
            replica,
            steps: r.counter("mfdk_clock_steps_total", &[]),
            telemetry_dropped: r.counter("mfdk_telemetry_dropped_total", &[]),
            raise_refused: r.counter(
                "mfdk_replica_raise_refused_total",
                &[("field", "margin_ceiling")],
            ),
            raise_capped: r.gauge("mfdk_replica_raise_capped", &[("field", "margin_ceiling")]),
            ring_short: r.gauge("mfdk_replica_start_held", &[("reason", "ring_short")]),
            start_bound: r.gauge("mfdk_replica_start_held", &[("reason", "start_bound")]),
            write_ahead: r.gauge("mfdk_output_write_ahead_seconds", &[]),
            unlocked: r.counter("mfdk_rt_unlocked_buffers_total", &[]),
            leaked: r.counter("mfdk_rt_leaked_buffers_total", &[]),
            kernel_tai: r.gauge("mfdk_clock_kernel_tai_offset_seconds", &[]),
            inputs_pending: r.gauge("mfdk_replica_start_held", &[("reason", "inputs_pending")]),
            lane_building: r.gauge("mfdk_replica_start_held", &[("reason", "lane_building")]),
            replay_too_slow: r.gauge("mfdk_replica_start_held", &[("reason", "replay_too_slow")]),
            setup: Mutex::default(),
            setup_series,
            throttled,
            pressure: r.gauge("mfdk_process_cpu_pressure_ratio", &[]),
            ring_shortfall: r.gauge("mfdk_process_ring_shortfall_bytes", &[]),
            build: {
                let mut build = json!({
                    "mfdkVersion": mfdk_obs::VERSION,
                    "function": function,
                    "computeVersion": b.descriptor["function"]["computeVersion"],
                    "compatKey": b.key,
                    "profile": b.profile,
                    "slot": b.slot,
                    "domainRuntime": libmxl.1,
                    "libmxlSha256": libmxl.0,
                });
                if let Some(hash) = &b.config_hash {
                    build["configHash"] = hash.as_str().into();
                }
                build
            },
            replica_status: Mutex::new(Value::Null),
            start_hold: Mutex::new(Value::Null),
            ready_hold: Mutex::default(),
            function,
            events,
            records: Mutex::default(),
            records_dropped,
            topics: Topic::declared(b.descriptor),
            topics_dropped: AtomicU64::new(0),
            told_dropped: AtomicU64::new(0),
            function_dropped,
            told_function: AtomicBool::new(false),
            secrets: Secrets::new(b.descriptor, &r),
            auth_mode: {
                let mode = r.one_of("mfdk_auth_mode", &[], "mode");
                mode.set("none");
                mode
            },
            auth: mfdk_api::series::Auth::register(&r),
            streams: mfdk_api::series::Streams::register(&r),
            commands: mfdk_api::series::Commands::register(&r, &commands),
            // No verdict is given on the units of a singleton.
            timeline: Timeline::register(&r, if replicated { &b.outputs } else { &[] }),
            nmos: (b.descriptor["nmos"]["is04"] == true).then(|| {
                let is05 = b.descriptor["nmos"]["is05"] == true;
                crate::nmos::Series::register(&r, is05)
            }),
            health: Arc::new(Health::exported(&r, tai_now)),
            registry: r,
        }
    }

    /// The function's records for its lane: its declared metrics, as
    /// `<function>_<name>`, and the rings its log records and telemetry go
    /// to, which [`Obs::sample`] drains.
    pub fn records(&self, descriptor: &Value) -> Result<Box<dyn Records + Send>, String> {
        let mut metrics = Vec::new();
        for m in descriptor["metrics"].as_array().into_iter().flatten() {
            let name = m["name"].as_str().unwrap_or_default();
            let kind = match m["kind"].as_str() {
                Some("counter") => Kind::Counter,
                Some("gauge") => Kind::Gauge,
                _ => Kind::Histogram,
            };
            let series = self
                .registry
                .function(&self.function, name, kind)
                .ok_or_else(|| format!("metric {name}: its series does not register"))?;
            metrics.push((name.to_owned(), series));
        }
        let (producer, consumer) = ring(RECORDS);
        *self.records.lock().unwrap_or_else(|e| e.into_inner()) = Some(consumer);
        let topics = self.topics.iter().map(|t| {
            let (writer, reader) = latest(VALUES, t.ty.words());
            *t.ring.lock().unwrap_or_else(|e| e.into_inner()) = Some(reader);
            (t.name.clone(), t.ty.clone(), RefCell::new(writer))
        });
        Ok(Box::new(RtRecords {
            topics: topics.collect(),
            metrics,
            events: self.events.iter().map(|(n, _)| n.clone()).collect(),
            ring: RefCell::new(producer),
            dropped: self.records_dropped.clone(),
            unknown: self.function_dropped.clone(),
        }))
    }

    /// The telemetry topics as [`Obs::sample`] took them last.
    pub fn telemetry(&self) -> Latest {
        let topics = self.topics.iter();
        topics
            .map(|t| (t.name.clone(), t.latest.subscribe()))
            .collect()
    }

    /// Publishes `/status`, as `schemas/mfdk-status-v1.schema.json` gives
    /// it: the series and samples, with the probe's readiness `ready`,
    /// the clock, its steps and the `rt` keys `(strict, require fifo)`.
    pub fn publish_status(
        &self,
        ready: bool,
        clock: Option<ClockStatus>,
        steps: u64,
        rt: (bool, bool),
    ) {
        let mut status = self.status();
        status.insert("ready".into(), ready.into());
        status.insert(
            "clock".into(),
            json!({
                "kernelTaiOffsetS": clock.map(|c| c.kernel_tai_offset_s),
                "clockOffsetS": clock.map(|c| c.clock_offset_s),
                "steps": steps,
            }),
        );
        status.insert("rt".into(), json!({"strict": rt.0, "requireFifo": rt.1}));
        self.health.publish("/status", status.into());
    }

    fn status(&self) -> serde_json::Map<String, Value> {
        let steps: serde_json::Map<String, Value> = self
            .setup
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(step, (outcome, detail))| {
                (step.clone(), json!({"outcome": outcome, "detail": detail}))
            })
            .collect();
        let outputs: Vec<Value> = self
            .outputs
            .iter()
            .map(|o| json!({"name": o.name, "member": o.member.get(), "ticks": o.ticks.get()}))
            .collect();
        let inputs: Vec<Value> = self
            .inputs
            .iter()
            .map(|i| {
                let (history, earliest) = *i.history.lock().unwrap_or_else(|e| e.into_inner());
                let mut v =
                    json!({"name": i.name, "state": i.given(), "floorSource": i.source.get()});
                if let Some(h) = history {
                    v["historyNs"] = h.into();
                }
                if let Some(e) = earliest {
                    v["earliestCommitNs"] = e.into();
                }
                v
            })
            .collect();
        let replica = self
            .replica_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut m = serde_json::Map::new();
        m.insert("build".into(), self.build.clone());
        m.insert("lifecycle".into(), self.lifecycle().into());
        m.insert("rtSteps".into(), steps.into());
        m.insert("outputs".into(), outputs.into());
        m.insert("inputs".into(), inputs.into());
        m.insert("replica".into(), replica);
        let hold = self.start_hold.lock().unwrap_or_else(|e| e.into_inner());
        if !hold.is_null() {
            m.insert("startHold".into(), hold.clone());
        }
        if let Some(f) = *self.ready_hold.lock().unwrap_or_else(|e| e.into_inner()) {
            let hold = json!({"check": "guard_tolerance",
                              "requiredNs": f.required_ns, "limitNs": f.limit_ns});
            m.insert("readyHold".into(), hold);
        }
        m.insert("auth".into(), json!({"mode": self.auth_mode.get()}));
        m.insert("secrets".into(), self.secrets.status());
        m
    }

    /// Sets the command API's sign-in mode, `none` when it is unset.
    pub fn set_auth_mode(&self, mode: &str) {
        self.auth_mode.set(mode);
    }

    /// Takes the replica's newest configuration, as `/replicas` carries
    /// it, into the replica section of `/status` that [`Obs::replica`]
    /// wrote last.
    pub fn membership(&self, configuration: Value) {
        let mut status = self
            .replica_status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(replica) = status.as_object_mut() {
            replica.insert("membership".into(), configuration);
        }
    }

    pub fn set_lifecycle(&self, state: &str) {
        self.lifecycle.set(state);
    }

    pub fn lifecycle(&self) -> Option<&str> {
        self.lifecycle.get()
    }

    /// Sets each input's floor source, in the order of the inputs: where its
    /// margin floor comes from. `None` leaves an input's unset, as for one
    /// whose flow is not known yet.
    pub fn set_floor_sources(&self, sources: &[Option<&str>]) {
        for (input, source) in self.inputs.iter().zip(sources) {
            if let Some(source) = source {
                input.source.set(source);
            }
        }
    }

    /// Holds the start series of a class-3 joiner whose replay is judged
    /// too slow to join, or releases it. The other reasons do not touch it.
    pub fn replay_too_slow(&self, on: bool) {
        self.replay_too_slow.set(f64::from(u8::from(on)));
    }

    /// Counts an attempt of a class-3 joiner that ended as `outcome`.
    pub(crate) fn resynced(&self, outcome: &str) {
        let resyncs = self.replica.iter().flat_map(|r| &r.resyncs);
        for (_, c) in resyncs.filter(|(o, _)| o == outcome) {
            c.inc();
        }
    }

    /// The failed start check that alone keeps this engine from ready.
    pub fn hold_ready(&self, check: Option<Failed>) {
        let on = f64::from(u8::from(check.is_some()));
        self.start_bound.set(on);
        *self.ready_hold.lock().unwrap_or_else(|e| e.into_inner()) = check;
    }

    /// Counts a reset of the signal state no engine held without a misread.
    pub(crate) fn memory_reset(&self) {
        if let Some(r) = &self.replica {
            r.memory_resets.inc();
        }
    }

    /// Holds the start for `hold`, or releases it with `None`. An input it
    /// waits for is in the state of its cause until then.
    pub fn hold_start(&self, hold: Option<Hold>) {
        let is = |reason| {
            f64::from(u8::from(
                hold.as_ref().is_some_and(|h| h.reason() == reason),
            ))
        };
        self.inputs_pending.set(is("inputs_pending"));
        self.lane_building.set(is("lane_building"));
        let hold = match hold {
            None => Value::Null,
            Some(Hold::InputsPending(inputs)) => {
                json!({"reason": "inputs_pending", "inputs": inputs})
            }
            Some(Hold::VotersPending { heard, needed }) => {
                json!({"reason": "voters_pending", "heard": heard, "needed": needed})
            }
            Some(Hold::LaneBuilding(None)) => json!({"reason": "lane_building"}),
            Some(Hold::LaneBuilding(Some(error))) => {
                json!({"reason": "lane_building", "error": error})
            }
            Some(Hold::Opening(error)) => json!({"reason": "opening", "error": error}),
        };
        let mut held = self.start_hold.lock().unwrap_or_else(|e| e.into_inner());
        for i in &self.inputs {
            let state = |hold: &Value| {
                let inputs = hold["inputs"].as_array()?;
                let cause = &inputs.iter().find(|v| v["name"] == *i.name)?["cause"];
                match cause.as_str()? {
                    "refused" => Some("refused"),
                    "absent" => Some("filled"),
                    _ => None,
                }
            };
            match (state(&hold), state(&held)) {
                (Some(now), _) => i.give(now),
                (None, Some(_)) => i.give("live"),
                (None, None) => {}
            }
        }
        *held = hold;
    }

    /// Input `input`'s committed flow's readable history and its
    /// upstream's earliest commit, in ns, each once committed.
    pub fn input_history(&self, input: usize, history: Option<u64>, earliest: Option<i64>) {
        if let Some(i) = self.inputs.get(input) {
            *i.history.lock().unwrap_or_else(|e| e.into_inner()) = (history, earliest);
        }
    }

    /// Input `input` reads the flow `reads` names, by its id and its
    /// domain's, or none, `offset` seconds behind the tick; `None` while
    /// its flow's rate is not known.
    pub fn input_reads(&self, input: usize, reads: Option<(String, String)>, offset: Option<f64>) {
        let Some(i) = self.inputs.get(input) else {
            return;
        };
        i.offset.set(offset.unwrap_or(f64::NAN));
        let mut last = i.reads.lock().unwrap_or_else(|e| e.into_inner());
        if *last == reads {
            return;
        }
        let of = ("input", i.name.as_str());
        let labels = (reads.as_ref()).map(|(flow, domain)| {
            let ids = [("flow_id", flow.as_str()), ("domain", domain.as_str())];
            [of, ids[0], ids[1]]
        });
        let labels = labels.as_ref().map(|l| l.as_slice());
        self.registry.info("mfdk_input_info", of, labels);
        *last = reads;
    }

    /// Output `name` writes the member flow `member` of the output flow
    /// `flow`, by the identity and the preference its merge takes.
    pub fn output_writes(&self, name: &str, (member, flow): (&str, &str), merge: (&str, &str)) {
        let labels = [
            ("output", name),
            ("member_flow_id", member),
            ("output_flow_id", flow),
            ("identity", merge.0),
            ("preference", merge.1),
        ];
        (self.registry).info("mfdk_output_info", ("output", name), Some(&labels));
    }

    /// The sender of output `output` is switched off, or on again: its
    /// member state says so from the next tick reported on.
    pub fn output_off(&self, output: usize, off: bool) {
        if let Some(o) = self.outputs.get(output) {
            o.off.store(off, Ordering::Relaxed);
        }
    }

    /// Input `input` is in `state` from tick `from` on, `closed` while its
    /// receiver is switched off, whose fill is no loss: its state moves
    /// once a tick from `from` on is reported, so a dropped report delays
    /// it to the next.
    pub fn input_change(&self, input: usize, state: InputState, closed: bool, from: u64) {
        let state = match state {
            _ if closed => "disabled",
            InputState::Live => "live",
            InputState::Filled(_) => "filled",
            InputState::Absent => "refused",
            InputState::Unbooked => "unconfigured",
        };
        let mut changes = self.changes.lock().unwrap_or_else(|e| e.into_inner());
        changes.push_back((input, state, from));
    }

    /// Takes one of the lane's reports.
    pub fn report(&self, report: &Report) {
        match *report {
            Report::Tick { tick, fate, .. } => {
                self.input_states(tick);
                self.tick_beat.inc();
                self.health.beat(Beat::Tick);
                let (outcome, member) = match fate {
                    Fate::Committed => ("committed", "committing"),
                    Fate::Late => ("late", "committing"),
                    Fate::Invalid => ("invalid", "committing"),
                    Fate::Filled(_) => ("filled", "withheld"),
                    Fate::Withheld(Reason::Fence | Reason::Clock) => ("withheld", "fenced"),
                    Fate::Withheld(_) => ("withheld", "withheld"),
                };
                let late = matches!(
                    fate,
                    Fate::Late | Fate::Filled(Reason::Late) | Fate::Withheld(Reason::Late)
                );
                let overrun = matches!(
                    fate,
                    Fate::Filled(Reason::Late) | Fate::Withheld(Reason::Late)
                );
                for o in &self.outputs {
                    o.ticks.inc();
                    o.outcomes.inc(outcome);
                    if late {
                        o.misses.inc();
                    }
                    if overrun {
                        o.overrun.inc();
                    }
                    o.failed.store(false, Ordering::Relaxed);
                    if o.member.get() != Some("stopped") {
                        let off = o.off.load(Ordering::Relaxed);
                        o.member.set(if off { "disabled" } else { member });
                    }
                    if let (Some(w), Fate::Withheld(reason)) = (&o.withheld, fate) {
                        w.inc(reason_name(reason));
                    }
                }
            }
            Report::WriteFailed { output, .. } => {
                if let Some(o) = self.outputs.get(output) {
                    o.write_failures.inc();
                    o.failed.store(true, Ordering::Relaxed);
                }
            }
            Report::Foreign { output, .. } => {
                if let Some(o) = self.outputs.get(output) {
                    o.member.set("stopped");
                }
            }
            Report::Reopen { input, reason } => {
                if let Some(c) = self.reopens.get(input) {
                    c.inc();
                }
                self.reopen_reasons.inc(match reason {
                    Reopened::Absent => "absent",
                    Reopened::Invalid => "flow_invalid",
                    Reopened::Stalled => "stalled",
                });
            }
            Report::Ran { late, load, .. } => {
                for o in &self.outputs {
                    o.wake_late.observe(late as f64 / self.tick_ns as f64);
                    o.load.observe(load as f64 / self.tick_ns as f64);
                }
            }
            Report::Read {
                input, tick, found, ..
            } => {
                self.input_states(tick);
                if let Some(i) = self.inputs.get(input) {
                    i.found(found);
                }
            }
            Report::MarginCeiling { .. } => self.margin_ceiling(),
            Report::Gap { .. } | Report::Margin { .. } => {}
        }
    }

    /// Takes the inputs' changes of state up to tick `tick`.
    fn input_states(&self, tick: u64) {
        let mut changes = self.changes.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(&(input, state, _)) = changes.front().filter(|c| c.2 <= tick) {
            changes.pop_front();
            if let Some(i) = self.inputs.get(input) {
                i.give(state);
            }
        }
    }

    /// Whether an input is filled or refused at the tick reported last.
    pub fn input_filled(&self) -> bool {
        let state = |i: &Input| matches!(i.given(), "filled" | "refused");
        self.inputs.iter().any(state)
    }

    /// A set-up report: each step's outcome, the worst over the threads
    /// that ran it, and one record for the report.
    pub fn setup(&self, report: &setup::Report) {
        let mut worst = self.setup.lock().unwrap_or_else(|e| e.into_inner());
        let mut steps = serde_json::Map::new();
        let mut degraded = false;
        for (step, s) in &report.steps {
            let (outcome, detail) = match s {
                setup::Step::Active(d) => ("ok", d),
                setup::Step::Degraded(d) => ("degraded", d),
                setup::Step::Off(d) => ("off", d),
            };
            degraded |= outcome == "degraded";
            let rank = |o: &str| ["off", "ok", "degraded"].iter().position(|r| *r == o);
            // The schema's value, as `/status` names it too.
            let step_value = step.replace(' ', "_");
            let held = worst
                .entry(step_value.clone())
                .or_insert((outcome, detail.clone()));
            if rank(outcome) > rank(held.0) {
                *held = (outcome, detail.clone());
            }
            if let Some(series) = self.setup_series.get(&step_value) {
                series.set(held.0);
            }
            steps.insert((*step).to_owned(), format!("{outcome}: {detail}").into());
        }
        let event = if degraded {
            events::RT_DEGRADED
        } else {
            events::RT_SETUP
        };
        let msg = report.to_string().trim_end().replace('\n', "; ");
        log::log(event, &msg, json!({ "steps": steps }));
    }

    /// One turn of the supervisor: its heartbeat, the counts kept
    /// elsewhere and the tick thread's telemetry and log records.
    pub fn sample(&self, s: Sample) {
        self.supervisor_beat.inc();
        self.health.beat(Beat::Supervisor);
        self.head_offset(tai_now());
        self.steps.raise(s.steps);
        let dropped = self.topics.iter().map(Topic::turn).sum();
        let before = self.topics_dropped.fetch_add(dropped, Ordering::Relaxed);
        self.telemetry_dropped
            .raise(s.lane.dropped + before + dropped);
        self.unlocked.raise(s.lane.unlocked);
        self.leaked.raise(s.lane.leaked);
        if let Some(tai) = s.kernel_tai {
            self.kernel_tai.set(f64::from(tai));
        }
        let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ring) = records.as_mut() {
            while let Some(record) = ring.pop() {
                log::logger().record(&self.function, &self.events, &record);
            }
        }
        if self.function_dropped.load(Ordering::Relaxed) > 0
            && !self.told_function.swap(true, Ordering::Relaxed)
        {
            log::log(
                events::FUNCTION_RECORDS_DROPPED,
                "a metric write, telemetry value or log record of the function names nothing it \
                 declared; mfdk_function_records_dropped_total counts each",
                Value::Null,
            );
        }
        let dropped = self.records_dropped.load(Ordering::Relaxed);
        if dropped > self.told_dropped.swap(dropped, Ordering::Relaxed) {
            log::log(
                events::RT_RECORDS_DROPPED,
                &format!("{dropped} log records of the tick thread dropped: the ring was full"),
                json!({"dropped": dropped}),
            );
        }
    }

    /// Keeps the throttling and the pressure of the cgroup at `root` in
    /// their series from now on.
    pub fn follow_cgroup(&self, root: &str) -> std::io::Result<()> {
        cgroup::follow(root, self.throttled.clone(), self.pressure.clone())
    }

    /// The series the peer TLS reports to.
    pub fn peer_tls(&self) -> Option<pki::Watch> {
        let r = self.replica.as_ref()?;
        Some(r.peer_tls.clone())
    }

    /// The series the connections to the peers report to.
    pub fn transport(&self) -> Option<Transport> {
        Some(self.replica.as_ref()?.transport.clone())
    }

    /// The replica's state at a turn. It keeps the configuration
    /// [`Obs::membership`] took last, so `/status` never lacks one.
    pub fn replica(&self, s: ReplicaSample) {
        let Some(r) = &self.replica else { return };
        let mut status = self
            .replica_status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let membership = status.get_mut("membership").map(Value::take);
        *status = json!({
            "role": s.role,
            "term": s.term,
            "commitIndex": s.commit,
            "appliedIndex": s.applied,
            "clockVerified": s.verified,
            "guardNs": s.guard_ns,
            "diverged": s.diverged,
            "committedLate": s.committed_late,
        });
        if let (Some(m), Some(o)) = (membership, status.as_object_mut()) {
            o.insert("membership".into(), m);
        }
        drop(status);
        r.role.set(s.role);
        r.term.set(s.term as f64);
        r.commit.set(s.commit as f64);
        r.applied.set(s.applied as f64);
        r.committed_late.raise(s.committed_late);
        self.raise(s.raise_refused, s.raise_capped);
        r.verified.set(f64::from(u8::from(s.verified)));
        r.guard.set(s.guard_ns as f64 / 1e9);
        for g in &r.diverged {
            g.set(f64::from(u8::from(s.diverged)));
        }
        // 0 until a restart empty formed the group.
        for (cause, g) in &r.restarted {
            if let Some((_, at)) = s.restarted.filter(|(c, _)| c == cause) {
                g.set(at);
            }
        }
    }

    /// What the contact exchange measured by now, in a set whose witness
    /// is `witness`.
    pub fn contact(&self, exchange: &Exchange, witness: Option<NodeId>) {
        let Some(r) = &self.replica else { return };
        let mut of = r.peers.lock().unwrap_or_else(|e| e.into_inner());
        let (peers, voter) = &mut *of;
        peers.sample(exchange);
        exchange.with(|c, now| voter.sample(c, witness, now));
    }

    /// The lead the replica stamps commands with, `None` while it does not
    /// lead, and how often each engine's slack raised it since the last call,
    /// by slot.
    pub fn apply_lead(&self, lead: Option<u64>, raises: &[(&str, u64)]) {
        let Some(r) = &self.replica else { return };
        let of = r.peers.lock().unwrap_or_else(|e| e.into_inner());
        of.1.leads(lead);
        for (slot, n) in raises {
            of.1.raised(slot, *n);
        }
    }

    /// What the replica's `store` holds against its bound.
    pub fn store(&self, store: &mfdk_replica::store::Store) {
        if let Some(r) = &self.replica {
            r.store_bytes.set(store.bytes() as f64);
            r.store_bound.set(store.bound() as f64);
        }
    }

    /// The raises entered only up to the raise allowance, `total` so far,
    /// and whether the last requirement observed exceeds it.
    pub fn raise(&self, total: u64, capped: bool) {
        self.raise_refused.raise(total);
        self.raise_capped.set(f64::from(u8::from(capped)));
    }

    /// A singleton's input needs a margin past the raise allowance.
    pub fn margin_ceiling(&self) {
        self.raise_refused.inc();
        self.raise_capped.set(1.0);
    }

    /// A tick ending at `end`, T(i+1), committed `lateness` ns after it on
    /// every output: the histogram takes its margin above the edge of the
    /// timing in force ([`Obs::timing_changed`]), and the gauge the least
    /// lateness of the last completed window, all in ns. It comes before
    /// the tick's own report ([`Obs::report`]) and after those of its
    /// failed writes, whose outputs keep their head.
    pub fn committed(&self, end: u64, lateness: i64) {
        let edge = self.edge.load(Ordering::Relaxed);
        for o in &self.outputs {
            if !o.failed.load(Ordering::Relaxed) {
                o.head.fetch_max(end, Ordering::Relaxed);
            }
            o.commit.take(end, lateness, lateness.saturating_sub(edge));
        }
    }

    /// How far each output's newest committed tick ends behind `now`, in
    /// ticks: it grows while an output commits nothing, and is below 0
    /// for one written ahead. NaN before the first commit, and once
    /// another writer took the output's flow.
    fn head_offset(&self, now: u64) {
        for o in &self.outputs {
            let head = o.head.load(Ordering::Relaxed);
            let ticks = (now as i64 - head as i64) as f64 / self.tick_ns as f64;
            let none = head == 0 || o.member.get() == Some("stopped");
            o.head_offset.set(if none { f64::NAN } else { ticks });
        }
    }

    /// Index of input `input` ending at `end` became readable `lateness` ns
    /// after it, below 0 when written ahead of the clock: the histogram
    /// and the least of the window take it as it is.
    pub fn input_committed(&self, input: usize, end: u64, lateness: i64) {
        if let Some(c) = self.committed.get(input) {
            c.take(end, lateness, lateness);
        }
    }

    /// The timing in force changed, and with it the earliest commit: the
    /// histogram takes each commit's margin above `edge` from the next tick
    /// on, the earliest commit in force less one tick period in ns, and
    /// the least commit lateness is taken anew.
    pub fn timing_changed(&self, edge: i64) {
        self.edge.store(edge, Ordering::Relaxed);
        for o in &self.outputs {
            o.commit.reset();
        }
    }

    /// The start is held: an output's ring bound is below the domain's
    /// write-ahead, so the lane does not start writing.
    pub fn ring_short(&self) {
        self.ring_short.set(1.0);
    }

    /// The outputs' rings hold `bytes`, charged to the cgroup at `root` as
    /// they are written: what they need above its memory limit, 0 without
    /// one.
    pub fn rings(&self, bytes: u64, root: &str) {
        let limit = cgroup::memory_max(root).unwrap_or(u64::MAX);
        self.ring_shortfall.set(bytes.saturating_sub(limit) as f64);
    }

    /// X in force: how far ahead of the clock the domain writes, in ns.
    pub fn write_ahead(&self, ns: u64) {
        self.write_ahead.set(ns as f64 / 1e9);
    }

    /// How late input `input` became readable, in ticks.
    pub fn arrival(&self, input: usize, ticks: f64) {
        if let Some(h) = self.replica.as_ref().and_then(|r| r.lateness.get(input)) {
            h.observe(ticks);
        }
    }

    /// The commands voided after their ticks were on air, as the decider
    /// counts them.
    pub fn reversals(&self, total: u64) {
        if let Some(r) = &self.replica {
            r.reversals.raise(total);
        }
    }

    /// The leader found a majority halted with no command to void.
    pub fn unattributed(&self) {
        if let Some(r) = &self.replica {
            r.unattributed.set(1.0);
        }
    }

    /// A committed tick the verifier's queue had no room for.
    pub fn unhashed(&self) {
        if let Some(r) = &self.replica {
            r.unhashed.inc();
        }
    }

    /// The leader found a unit of `output` without a strict majority hash.
    pub fn no_majority_hash(&self, output: usize) {
        if let Some(c) = self
            .replica
            .as_ref()
            .and_then(|r| r.no_majority.get(output))
        {
            c.inc();
        }
    }

    /// The rejoins by exit 75 the replica's restart record counts, by
    /// cause, read at its start.
    pub fn rejoins(&self, counts: &BTreeMap<String, u64>) {
        if let Some(r) = &self.replica {
            for (cause, c) in &r.rejoins {
                c.raise(counts.get(*cause).copied().unwrap_or(0));
            }
        }
    }

    /// The departure's wait at the gate ran out.
    pub fn gate_timed_out(&self) {
        if let Some(r) = &self.replica {
            r.gate_timeouts.inc();
        }
    }
}

/// What the supervisor reads at a turn.
#[derive(Debug, Default, Clone, Copy)]
pub struct Sample {
    pub steps: u64,
    pub lane: Counts,
    pub kernel_tai: Option<i32>,
}

/// What a replica's control plane says at a turn.
#[derive(Debug, Clone, Copy)]
pub struct ReplicaSample {
    pub role: &'static str,
    pub term: u64,
    pub commit: u64,
    pub applied: u64,
    pub verified: bool,
    pub guard_ns: u64,
    pub diverged: bool,
    /// The ticks the contact core committed after the lane withheld them.
    pub committed_late: u64,
    /// Why the group restarted empty and when, in Unix seconds, if a
    /// restart empty formed it.
    pub restarted: Option<(&'static str, f64)>,
    /// The raises the leader entered only up to the allowance.
    pub raise_refused: u64,
    /// Whether the leader's last observed requirement exceeds the
    /// allowance.
    pub raise_capped: bool,
}

fn reason_name(r: Reason) -> &'static str {
    match r {
        Reason::Late => "late",
        Reason::Degraded => "degraded",
        Reason::Suspect => "suspect",
        Reason::Preparation => "preparation",
        Reason::Halted => "halted",
        Reason::Fence => "fence",
        Reason::Fault => "fault",
        Reason::Fpenv => "fpenv",
        Reason::Clock => "clock",
    }
}

/// The values of one telemetry topic a turn may come late for, 128 ms of
/// them at a thousand ticks per second.
const VALUES: usize = 128;

/// A telemetry topic the function declares.
struct Topic {
    name: String,
    ty: TelemetryType,
    /// The end of the ring the lane's `process` publishes into.
    ring: Mutex<Option<Reader>>,
    latest: watch::Sender<Option<Published>>,
}

impl Topic {
    /// The topics of `descriptor`.
    fn declared(descriptor: &Value) -> Vec<Topic> {
        let topics = descriptor["telemetry"].as_object().into_iter().flatten();
        let topic = |(name, decl): (&String, &Value)| {
            Some(Topic {
                name: name.clone(),
                ty: TelemetryType::parse(&decl["type"])?,
                ring: Mutex::default(),
                latest: watch::channel(None).0,
            })
        };
        topics.filter_map(topic).collect()
    }

    /// Takes the newest value off the ring, and answers how many the ring
    /// dropped since the last turn.
    fn turn(&self) -> u64 {
        let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ring) = ring.as_mut() else {
            return 0;
        };
        let lost = ring.lost();
        if let Some((at, words)) = ring.take() {
            let value = self.ty.json(&words);
            self.latest.send_replace(Some(Published { at, value }));
        }
        ring.lost() - lost
    }
}

/// The function's records on the tick thread: atomics for its metrics,
/// and wait-free rings for its log records and each telemetry topic.
struct RtRecords {
    metrics: Vec<(String, Function)>,
    events: Vec<String>,
    ring: RefCell<Producer<Record>>,
    topics: Vec<(String, TelemetryType, RefCell<Writer>)>,
    dropped: Arc<AtomicU64>,
    /// Writes and records naming nothing the function declared.
    unknown: Arc<AtomicU64>,
}

impl RtRecords {
    fn metric(&self, name: &str) -> Option<&Function> {
        let found = self.metrics.iter().find(|(n, _)| n == name).map(|(_, m)| m);
        if found.is_none() {
            self.unknown.fetch_add(1, Ordering::Relaxed);
        }
        found
    }

    fn other_kind(&self) {
        self.unknown.fetch_add(1, Ordering::Relaxed);
    }
}

impl Records for RtRecords {
    fn add(&self, metric: &str, n: u64) {
        match self.metric(metric) {
            Some(Function::Counter(c)) => c.add(n),
            Some(_) => self.other_kind(),
            None => {}
        }
    }

    fn set(&self, metric: &str, v: f64) {
        match self.metric(metric) {
            Some(Function::Gauge(g)) => g.set(v),
            Some(_) => self.other_kind(),
            None => {}
        }
    }

    fn observe(&self, metric: &str, v: u64) {
        match self.metric(metric) {
            Some(Function::Histogram(h)) => h.observe(v as f64),
            Some(_) => self.other_kind(),
            None => {}
        }
    }

    fn log(&self, event: &str, index: u64, fields: &[u64]) {
        let Some(at) = self.events.iter().position(|e| e == event) else {
            self.unknown.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let mut r = Record {
            event: u16::try_from(at).unwrap_or(u16::MAX),
            index,
            len: 0,
            fields: [0; log::RT_FIELDS],
        };
        let n = fields.len().min(log::RT_FIELDS);
        r.fields[..n].copy_from_slice(&fields[..n]);
        r.len = n as u8;
        // Never reentered: the tick thread alone holds the records.
        if let Ok(mut ring) = self.ring.try_borrow_mut()
            && ring.push(r).is_err()
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn publish(&self, topic: &str, time: u64, ty: &TelemetryType, word: &dyn Fn(usize) -> u64) {
        let declared = self.topics.iter().find(|(n, t, _)| n == topic && t == ty);
        let Some((_, _, ring)) = declared else {
            self.unknown.fetch_add(1, Ordering::Relaxed);
            return;
        };
        // Never reentered, as in `log`.
        if let Ok(mut ring) = ring.try_borrow_mut() {
            ring.write(time, word);
        }
    }
}

/// Builds the process's [`Obs`] for `b`, with the libmxl it mapped,
/// and starts the ops listener on `MFDK_OPS_LISTEN`, else the chart's
/// ops port. A listener it cannot bind refuses the start.
pub fn start(b: &Booking<'_>, listen: Option<&str>) -> Result<&'static Obs, String> {
    let libmxl = build_info::libmxl();
    if libmxl.0.is_empty() || libmxl.1.is_empty() {
        log::log(
            events::BUILD_INFO_INCOMPLETE,
            "the libmxl hash or the domain runtime key is unknown",
            json!({"libmxl_sha256": libmxl.0, "domain_runtime": libmxl.1}),
        );
    }
    let obs = OBS.get_or_init(|| Obs::new(b, libmxl));
    let listener = mfdk_obs::ops::bind(listen).map_err(|e| {
        format!(
            "the ops listener {}: {e}",
            listen.unwrap_or(mfdk_obs::ops::DEFAULT_LISTEN)
        )
    })?;
    let routes = obs.health.clone().routes(obs.registry.clone());
    let addr =
        mfdk_obs::ops::serve(listener, routes).map_err(|e| format!("the ops listener: {e}"))?;
    log::log(
        events::OPS_LISTENING,
        &format!("ops listener on {addr}"),
        json!({"address": addr.to_string()}),
    );
    Ok(obs)
}

impl Output {
    fn register(r: &Registry, name: &str, replicated: bool, tick_ns: u64) -> Self {
        let l = [("output", name)];
        let member = r.one_of("mfdk_output_member_state", &l, "state");
        member.set("pending");
        Output {
            name: name.to_owned(),
            ticks: r.counter("mfdk_tick_total", &l),
            misses: r.counter("mfdk_tick_deadline_misses_total", &l),
            overrun: r.counter("mfdk_tick_overrun_withheld_total", &l),
            outcomes: OneCounter::new(r, "mfdk_output_ticks_total", &l, "outcome"),
            member,
            off: AtomicBool::new(false),
            head: AtomicU64::new(0),
            failed: AtomicBool::new(false),
            head_offset: r.gauge("mfdk_output_head_offset_ratio", &l),
            write_failures: r.counter("mfdk_output_write_failures_total", &l),
            load: r.histogram("mfdk_tick_load_ratio", &l),
            wake_late: r.histogram("mfdk_tick_wake_late_ratio", &l),
            withheld: replicated
                .then(|| OneCounter::new(r, "mfdk_replica_withheld_ticks_total", &l, "reason")),
            commit: CommitWindow::new(
                r,
                "mfdk_output_commit_lateness",
                &l,
                true,
                tick_ns as f64 / 1e9,
            ),
        }
    }
}
impl Input {
    /// Takes `state` as the set's.
    fn give(&self, state: &'static str) {
        *self.given.lock().unwrap_or_else(|e| e.into_inner()) = state;
        self.state.set(state);
    }

    /// The state the set gave it last.
    fn given(&self) -> &'static str {
        *self.given.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What a tick's read found, of the state in force at the tick.
    fn found(&self, found: Found) {
        let live = self.given() == "live";
        let (decision, state) = match found {
            Found::Good => ("used", "live"),
            _ if !live => ("filled", ""),
            Found::NoFlow if !self.read.load(Ordering::Relaxed) => ("failed", "waiting"),
            Found::Failed(Failure::Late | Failure::TooEarly) => ("failed", "late"),
            _ => ("failed", "lost"),
        };
        self.decisions.inc(decision);
        if found == Found::Good {
            self.read.store(true, Ordering::Relaxed);
        }
        if live {
            self.state.set(state);
        }
    }

    fn register(r: &Registry, name: &str) -> Self {
        let state = r.one_of("mfdk_input_state", &[("input", name)], "state");
        state.set("live");
        Input {
            name: name.to_owned(),
            source: r.one_of("mfdk_input_floor_source", &[("input", name)], "source"),
            state,
            given: Mutex::new("live"),
            read: AtomicBool::new(false),
            decisions: OneCounter::new(r, "mfdk_input_ticks_total", &[("input", name)], "decision"),
            history: Mutex::default(),
            offset: {
                let offset = r.gauge("mfdk_input_offset_seconds", &[("input", name)]);
                offset.set(f64::NAN);
                offset
            },
            reads: Mutex::default(),
        }
    }
}
impl Replica {
    fn register(r: &Registry, b: &Booking<'_>) -> Self {
        Replica {
            role: r.one_of("mfdk_replica_role", &[], "role"),
            term: r.gauge("mfdk_replica_term", &[]),
            commit: r.gauge("mfdk_replica_commit_index", &[]),
            applied: r.gauge("mfdk_replica_applied_index", &[]),
            store_bytes: r.gauge("mfdk_store_bytes", &[]),
            store_bound: r.gauge("mfdk_store_bound_bytes", &[]),
            reversals: r.counter("mfdk_replica_void_reversal_total", &[]),
            unattributed: r.gauge("mfdk_replica_process_fault_unattributed", &[]),
            gate_timeouts: r.counter("mfdk_replica_departure_gate_timeouts_total", &[]),
            committed_late: r.counter("mfdk_replica_committed_late_total", &[]),
            diverged: (b.outputs.iter())
                .map(|o| r.gauge("mfdk_replica_diverged", &[("output", o)]))
                .collect(),
            restarted: [Cause::MajorityLost, Cause::AllRestarted]
                .map(|c| {
                    let gauge = r.gauge(RESTARTED, &[("cause", c.as_str())]);
                    (c.as_str(), gauge)
                })
                .into(),
            rejoins: (mfdk_replica::rejoin::CAUSES.iter())
                .map(|&c| (c, r.counter(REJOINS, &[("cause", c)])))
                .collect(),
            memory_resets: r.counter("mfdk_replica_memory_resets_total", &[]),
            unhashed: r.counter("mfdk_replica_unhashed_ticks_total", &[]),
            no_majority: (b.outputs.iter())
                .map(|o| r.counter("mfdk_replica_no_majority_hash_total", &[("output", o)]))
                .collect(),
            verified: r.gauge("mfdk_clock_verified", &[]),
            guard: r.gauge("mfdk_clock_guard_seconds", &[]),
            lateness: b
                .inputs
                .iter()
                .map(|i| r.histogram("mfdk_input_lateness_ratio", &[("input", i)]))
                .collect(),
            peer_tls: pki::Watch {
                ca_expiry: r.gauge(
                    "mfdk_tls_cert_expiry_timestamp_seconds",
                    &[("cert", "peer_ca")],
                ),
                leaf_expiry: r.gauge(
                    "mfdk_tls_cert_expiry_timestamp_seconds",
                    &[("cert", "peer_leaf")],
                ),
                reissue_failures: r.counter("mfdk_peer_leaf_reissue_failures_total", &[]),
            },
            transport: Transport::register(r, &b.peers),
            peers: {
                let mut engines = b.peers.clone();
                engines.push(b.slot.to_string());
                engines.retain(|s| s != mfdk_replica::witness::SLOT);
                let voter = Voter::register(r, &engines, b.tick_ns);
                Mutex::new((Peers::register(r, b.peers.clone()), voter))
            },
            resyncs: metrics::closed(metrics::spec(RESYNCS), "outcome")
                .into_iter()
                .map(|o| (o.clone(), r.counter(RESYNCS, &[("outcome", &o)])))
                .collect(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::common::logged::logged;
    use std::time::{Duration, Instant};

    use super::*;
    use mfdk_describe::telemetry::Telemetry;

    fn descriptor() -> Value {
        json!({
            "function": {"name": "tc-gen", "computeVersion": 3},
            "metrics": [{"name": "frames_total", "kind": "counter"}],
            "telemetry": {"level": {"type": "f32[2]", "maxHz": 25}},
            "logEvents": [{"name": "wrapped", "fields": ["hours", "frames"]}],
            "secrets": [{"name": "license", "keys": ["key"]}],
            "nmos": {"is04": true, "is05": true},
            "components": [{"commands": {"cut": {}}}],
        })
    }

    // A joiner too slow to replay holds its start series until it is no
    // longer judged so, whatever the start hold says, so the start alert
    // fires on a join that cannot finish.
    #[test]
    fn a_slow_joiner_holds_its_start_series() {
        let o = obs("lockstep");
        o.health.start(0);
        let held = |o: &Obs| {
            let page = (o.health.clone().routes(o.registry.clone()))("/metrics").unwrap();
            let metrics = String::from_utf8(page.body).unwrap();
            let series = "mfdk_replica_start_held{reason=\"replay_too_slow\"} ";
            let at = metrics.find(series).unwrap_or_else(|| panic!("{metrics}"));
            metrics[at + series.len()..]
                .lines()
                .next()
                .unwrap()
                .to_owned()
        };
        o.replay_too_slow(true);
        assert_eq!(held(&o), "1");
        o.hold_start(None);
        assert_eq!(held(&o), "1");
        o.replay_too_slow(false);
        assert_eq!(held(&o), "0");
    }

    pub(crate) fn obs(profile: &str) -> Obs {
        let d = descriptor();
        let b = Booking {
            descriptor: &d,
            profile,
            slot: 1,
            key: "ab".into(),
            config_hash: None,
            peers: vec!["0".into(), "2".into()],
            inputs: vec!["in"],
            outputs: vec!["out"],
            input_histogram: true,
            tick_ns: 20_000_000,
        };
        Obs::new(&b, ("5e".into(), "dr-1".into()))
    }

    /// The value of the series line starting `series` in `text`.
    pub(crate) fn value(text: &str, series: &str) -> f64 {
        text.lines()
            .find_map(|l| l.strip_prefix(series)?.strip_prefix(' '))
            .unwrap_or_else(|| panic!("no {series} in:\n{text}"))
            .parse()
            .unwrap()
    }

    // The gauge holds the least commit lateness of the last completed 10 s
    // window of tick time at every tick period, and a change of timing
    // drops what was taken under the timing before.
    #[test]
    fn the_least_commit_lateness_is_that_of_the_last_completed_window() {
        const MS: i64 = 1_000_000;
        let least = "mfdk_output_commit_lateness_min_seconds{output=\"out\"}";
        for period in [
            40_000_000, 33_366_667, 20_000_000, 16_683_334, 8_341_667, MS as u64,
        ] {
            let o = obs("singleton");
            let least = || value(&o.registry.render(), least);
            let start = 1000 * WINDOW_NS;
            // Every tick of a window at `lateness`, one in its middle at
            // `low`; the window's first tick follows the window before.
            let window = |w: u64, lateness: i64, low: i64| {
                let ends =
                    (start + w * WINDOW_NS..start + (w + 1) * WINDOW_NS).step_by(period as usize);
                let middle = start + w * WINDOW_NS + WINDOW_NS / 2;
                for end in ends {
                    let at = if end.abs_diff(middle) < period / 2 + 1 {
                        low
                    } else {
                        lateness
                    };
                    o.committed(end, at);
                }
            };
            window(0, 5 * MS, 2 * MS);
            assert!(least().is_nan(), "{period}");
            window(1, 7 * MS, 4 * MS);
            assert_eq!(least(), 0.002, "{period}");
            o.committed(start + 2 * WINDOW_NS, MS);
            assert_eq!(least(), 0.004, "{period}");
            o.timing_changed(0);
            assert!(least().is_nan(), "{period}");
            window(2, 9 * MS, 9 * MS);
            o.committed(start + 3 * WINDOW_NS, 9 * MS);
            assert_eq!(least(), 0.009, "{period}");
        }
    }

    // The offset counts ticks of the lane's own period from the end of the
    // newest commit, so an output that withholds falls behind by one each
    // tick at every rate, and one written ahead lies below 0.
    #[test]
    fn an_output_that_commits_nothing_falls_behind_the_clock() {
        let o = obs("lockstep");
        let tau = o.tick_ns;
        let offset = || {
            let text = o.registry.render();
            value(&text, "mfdk_output_head_offset_ratio{output=\"out\"}")
        };
        o.head_offset(WINDOW_NS);
        assert!(offset().is_nan(), "no commit yet");
        o.committed(WINDOW_NS, 0);
        o.head_offset(WINDOW_NS + tau / 2);
        assert_eq!(offset(), 0.5);
        o.head_offset(WINDOW_NS + 3 * tau);
        assert_eq!(offset(), 3.0);
        o.committed(WINDOW_NS + 5 * tau, 0);
        o.head_offset(WINDOW_NS + 3 * tau);
        assert_eq!(offset(), -2.0);
        o.report(&Report::Foreign { output: 0, tick: 9 });
        o.head_offset(WINDOW_NS + 3 * tau);
        assert!(offset().is_nan(), "another writer's head");
        // The supervisor's sample takes the offset at the clock.
        let o = obs("lockstep");
        o.committed(tai_now() - 10 * tau, 0);
        o.sample(Sample::default());
        let text = o.registry.render();
        assert!(value(&text, "mfdk_output_head_offset_ratio{output=\"out\"}") >= 10.0);
    }

    // A tick commits for the whole lane, also where an output's write of it
    // failed: that output's head stays, so it falls behind beside one that
    // is written, until a write of its own succeeds.
    #[test]
    fn an_output_whose_writes_fail_falls_behind_the_one_beside_it() {
        let d = descriptor();
        let b = Booking {
            descriptor: &d,
            profile: "lockstep",
            slot: 1,
            key: "ab".into(),
            config_hash: None,
            peers: vec!["0".into(), "2".into()],
            inputs: vec![],
            outputs: vec!["a", "b"],
            input_histogram: false,
            tick_ns: 20_000_000,
        };
        let o = Obs::new(&b, ("5e".into(), "dr-1".into()));
        let end = |tick: u64| WINDOW_NS + tick * b.tick_ns;
        // As the supervisor takes a tick: its failed write, its commit,
        // its report.
        let tick = |tick, fails: bool| {
            if fails {
                o.report(&Report::WriteFailed {
                    output: 1,
                    tick,
                    status: 1,
                });
            }
            o.committed(end(tick), 0);
            o.report(&Report::Tick {
                tick,
                fate: Fate::Committed,
                digest: 0,
                written: end(tick),
            });
            o.head_offset(end(tick));
            let text = o.registry.render();
            ["a", "b"].map(|o| {
                value(
                    &text,
                    &format!("mfdk_output_head_offset_ratio{{output=\"{o}\"}}"),
                )
            })
        };
        let first = tick(1, true);
        assert!(first[0] == 0.0 && first[1].is_nan(), "{first:?}");
        assert_eq!(tick(2, false), [0.0, 0.0]);
        for n in 3..6 {
            assert_eq!(tick(n, true), [0.0, (n - 2) as f64]);
        }
        assert_eq!(tick(6, false), [0.0, 0.0]);
    }

    // The histogram takes the margin of a commit above the record's
    // earliest less one tick period, signed: a commit before that edge,
    // which breaks a reader's window, counts below 0, one more than 8 ms
    // before it in the lowest bucket.
    #[test]
    fn a_commit_below_the_records_lower_edge_counts_below_zero() {
        const MS: i64 = 1_000_000;
        let o = obs("2w");
        o.timing_changed(3 * MS);
        o.committed(WINDOW_NS, 2 * MS);
        o.committed(WINDOW_NS + 20 * MS as u64, 4 * MS);
        o.committed(WINDOW_NS + 40 * MS as u64, -6 * MS);
        let text = o.registry.render();
        let bucket = |le| {
            value(
                &text,
                &format!(
                    "mfdk_output_commit_lateness_seconds_bucket{{output=\"out\",le=\"{le}\"}}"
                ),
            )
        };
        assert_eq!(bucket("-0.008"), 1.0);
        assert_eq!(bucket("0"), 2.0);
        assert_eq!(bucket("0.002"), 3.0);
    }

    /// The output histogram's buckets in `text`: each bound, in s, and
    /// its count.
    fn commit_buckets(text: &str) -> Vec<(f64, f64)> {
        let prefix = "mfdk_output_commit_lateness_seconds_bucket{output=\"out\",le=\"";
        let bound = |l: &str| -> Option<(f64, f64)> {
            let (le, count) = l.strip_prefix(prefix)?.split_once("\"} ")?;
            Some((le.parse().unwrap_or(f64::INFINITY), count.parse().ok()?))
        };
        text.lines().filter_map(bound).collect()
    }

    // The output ladder is fixed in ticks of the lane: an on-time commit,
    // a little past the earliest, lands in a finite bucket from 1 to 1.2
    // ticks above the edge at 1 frame per second and at 120p alike.
    #[test]
    fn an_on_time_commit_lands_in_a_finite_bucket_at_every_rate() {
        for tick_ns in [1_000_000_000u64, 8_333_334] {
            let d = descriptor();
            let b = Booking {
                descriptor: &d,
                profile: "lockstep",
                slot: 1,
                key: "ab".into(),
                config_hash: None,
                peers: vec!["0".into(), "2".into()],
                inputs: vec![],
                outputs: vec!["out"],
                input_histogram: false,
                tick_ns,
            };
            let o = Obs::new(&b, Default::default());
            let (tau, earliest) = (tick_ns as i64, 2 * tick_ns as i64);
            o.timing_changed(earliest - tau);
            o.committed(WINDOW_NS, earliest + tau / 20);
            let first = commit_buckets(&o.registry.render())
                .into_iter()
                .find(|(_, n)| *n == 1.0)
                .map(|(le, _)| le * 1e9 / tick_ns as f64);
            assert!(
                first.is_some_and(|ticks| (1.19..1.21).contains(&ticks)),
                "{tick_ns}: {first:?}"
            );
        }
    }

    // A change of the timing in force moves the earliest commit, and the
    // margin is taken above the new edge: the same commit lateness that
    // sat 1 ms above the old edge lies 29 ms below the new one.
    #[test]
    fn a_timing_change_recentres_the_commit_margin() {
        const MS: i64 = 1_000_000;
        let o = obs("lockstep");
        let below = |o: &Obs| commit_buckets(&o.registry.render())[0].1;
        o.timing_changed(0);
        o.committed(WINDOW_NS, MS);
        assert_eq!(below(&o), 0.0);
        o.timing_changed(30 * MS);
        o.committed(WINDOW_NS + 20 * MS as u64, MS);
        assert_eq!(below(&o), 1.0);
    }

    // The two commit lateness ladders are the contract dashboards read
    // quantiles from: the output's in tenths of a tick period, so every
    // rate reads alike, 2 ms steps to 8 ms at 50p; the input's reaches
    // 64 ms below 0 for a writer ahead.
    #[test]
    fn the_commit_lateness_ladders_are_pinned() {
        let ms = |v: &[f64]| {
            v.iter()
                .map(|b| (b * 1e3).round() as i64)
                .collect::<Vec<_>>()
        };
        let ladder = |name| ms(&metrics::spec(name).buckets);
        assert_eq!(
            ladder("mfdk_output_commit_lateness_seconds"),
            [
                -400, 0, 100, 200, 300, 400, 600, 800, 1000, 1200, 1600, 2000, 2400, 2800, 3200,
                4800
            ]
        );
        assert_eq!(
            ladder("mfdk_input_commit_lateness_seconds"),
            [
                -64, -48, -32, -24, -16, -8, 0, 4, 8, 12, 16, 24, 32, 64, 96, 128
            ]
        );
    }

    // Every series the schema gives a profile is exported by a process of
    // that profile, and no other: what dashboards and alerts may rely on.
    #[test]
    fn each_profile_exports_the_series_the_schema_gives_it() {
        for profile in ["singleton", "lockstep", "2w"] {
            let o = obs(profile);
            o.input_reads(0, Some(("f".into(), "d".into())), None);
            o.output_writes("out", ("m", "f"), ("L3", ""));
            // A port's series, as the API that serves the ports and its
            // status monitor register them.
            let connect = format!("{}sender.out", mfdk_replica::entry::IS05);
            crate::replica::api::activated(&o.registry, &[(connect, Default::default())]);
            crate::monitor::series(&o.registry, "out", true);
            let text = o.registry.render();
            for spec in &metrics::schema().series {
                let exported = text.contains(&format!("\n# TYPE {} ", spec.name))
                    || text.starts_with(&format!("# HELP {} ", spec.name));
                let given = spec.profiles.iter().any(|p| p == profile);
                assert_eq!(exported, given, "{} in {profile}", spec.name);
            }
        }
    }

    // Without IS-04 there is no registration to report, which an alert on
    // a gauge at 0 would take for a lost one.
    #[test]
    fn without_nmos_the_registrar_has_no_series() {
        let mut d = descriptor();
        d["nmos"]["is04"] = false.into();
        let b = Booking {
            descriptor: &d,
            profile: "lockstep",
            slot: 1,
            key: String::new(),
            config_hash: None,
            peers: vec!["0".into(), "2".into()],
            inputs: vec![],
            outputs: vec![],
            input_histogram: false,
            tick_ns: 20_000_000,
        };
        let text = Obs::new(&b, Default::default()).registry.render();
        assert!(!text.contains("mfdk_nmos_"), "{text}");
    }

    // Per-port growth must stay linear. The total budget also bounds
    // growth in series independent of the number of ports.
    #[test]
    fn the_series_grow_by_a_fixed_count_per_port() {
        let series = |profile: &str, (inputs, outputs), (peers, commands), histogram: bool| {
            let names = |p: &str, n: usize| (0..n).map(|i| format!("{p}{i}")).collect::<Vec<_>>();
            let (ins, outs) = (names("in", inputs), names("out", outputs));
            let mut d = descriptor();
            d["components"][0]["commands"] = names("cut", commands)
                .into_iter()
                .map(|c| (c, json!({})))
                .collect();
            let b = Booking {
                descriptor: &d,
                profile,
                slot: 0,
                key: String::new(),
                config_hash: None,
                peers: (1..=peers).map(|n| n.to_string()).collect(),
                inputs: ins.iter().map(String::as_str).collect(),
                outputs: outs.iter().map(String::as_str).collect(),
                input_histogram: histogram,
                tick_ns: 20_000_000,
            };
            let o = Obs::new(&b, Default::default());
            for i in 0..inputs {
                o.input_reads(i, Some(("f".into(), "d".into())), None);
            }
            for name in &outs {
                o.output_writes(name, ("m", "f"), ("L3", ""));
            }
            let text = o.registry.render();
            text.lines().filter(|l| !l.starts_with('#')).count()
        };
        for profile in ["singleton", "lockstep", "2w"] {
            let count_of = |ports, more| series(profile, ports, more, false);
            let base = count_of((0, 0), (2, 1));
            let per_peer = count_of((0, 0), (3, 1)) - base;
            assert_eq!(per_peer, if profile == "singleton" { 0 } else { 11 });
            assert_eq!(count_of((0, 0), (2, 2)) - base, 9, "per command");
            for (histogram, most) in [(false, 32), (true, 51)] {
                let count = |i, o| series(profile, (i, o), (2, 1), histogram);
                let base = count(0, 0);
                let per_input = count(1, 0) - base;
                let per_output = count(0, 1) - base;
                for (i, o) in [(64, 4), (24, 9)] {
                    let n = count(i, o);
                    assert_eq!(n, base + i * per_input + o * per_output);
                    assert!(
                        n <= 300 + 106 * o + most * i,
                        "{profile}, {i} in, {o} out: {n}, {base} + {per_input}/in + {per_output}/out"
                    );
                }
                // The histogram, 16 buckets, +Inf, sum and count, only
                // where the parameters ask for it.
                let without = count_of((1, 0), (2, 1)) - count_of((0, 0), (2, 1));
                assert_eq!(without, if profile == "singleton" { 19 } else { 32 });
                assert_eq!(
                    per_input,
                    without + if histogram { 19 } else { 0 },
                    "{profile}"
                );
            }
        }
    }

    #[test]
    fn build_info_names_the_build_and_the_libmxl() {
        let text = obs("singleton").registry.render();
        let line = text
            .lines()
            .find(|l| l.starts_with("mfdk_build_info{"))
            .unwrap();
        // The scrape target's label carries the function.
        assert!(!line.contains("function="), "{line}");
        for label in [
            "compute_version=\"3\"",
            "compat_key=\"ab\"",
            "domain_runtime=\"dr-1\"",
            "libmxl_sha256=\"5e\"",
        ] {
            assert!(line.contains(label), "{line}");
        }
        assert!(line.ends_with("} 1"), "{line}");
    }

    #[test]
    fn a_resync_counts_under_its_outcome() {
        let o = obs("lockstep");
        o.resynced("failed");
        o.resynced("failed");
        o.resynced("completed");
        for (outcome, count) in [("failed", 2.0), ("completed", 1.0)] {
            let series = format!("mfdk_replica_resync_total{{outcome=\"{outcome}\"}}");
            assert_eq!(value(&o.registry.render(), &series), count);
        }
    }

    // An input names the flow it reads, none while its connection is off,
    // and its offset once its flow's rate is known; an output names the
    // flow it writes.
    #[test]
    fn a_port_names_its_flow_and_an_input_its_offset() {
        let o = obs("lockstep");
        let page = || o.registry.render();
        let offset = |page: &str| value(page, "mfdk_input_offset_seconds{input=\"in\"}");
        assert!(offset(&page()).is_nan());
        o.input_reads(0, Some(("f".into(), "d".into())), None);
        assert!(offset(&page()).is_nan());
        let info = "mfdk_input_info{input=\"in\",flow_id=\"f\",domain=\"d\"}";
        assert_eq!(value(&page(), info), 1.0);
        o.input_reads(0, None, Some(0.04));
        assert_eq!(offset(&page()), 0.04);
        assert!(!page().contains("mfdk_input_info{"));

        o.output_writes("out", ("m", "f"), ("L3", "FirstArrival"));
        let info = "mfdk_output_info{output=\"out\",member_flow_id=\"m\",output_flow_id=\"f\",\
                    identity=\"L3\",preference=\"FirstArrival\"}";
        assert_eq!(value(&page(), info), 1.0);
    }

    // Each tick's fate counts once per output, under its outcome; a
    // withheld tick also under its reason, and a late one as a miss.
    #[test]
    fn the_lanes_reports_count_by_fate() {
        let o = obs("lockstep");
        let tick = |fate| Report::Tick {
            tick: 0,
            fate,
            digest: 0,
            written: 0,
        };
        o.report(&tick(Fate::Committed));
        o.report(&tick(Fate::Late));
        o.report(&tick(Fate::Withheld(Reason::Halted)));
        o.report(&tick(Fate::Filled(Reason::Late)));
        let reason = Reopened::Stalled;
        o.report(&Report::Reopen { input: 0, reason });
        o.report(&Report::WriteFailed {
            output: 0,
            tick: 3,
            status: 1,
        });
        let text = o.registry.render();
        let v = |s: &str| value(&text, s);
        assert_eq!(v("mfdk_tick_total{output=\"out\"}"), 4.0);
        assert_eq!(v("mfdk_tick_deadline_misses_total{output=\"out\"}"), 2.0);
        assert_eq!(v("mfdk_tick_overrun_withheld_total{output=\"out\"}"), 1.0);
        for (outcome, n) in [
            ("committed", 1.0),
            ("late", 1.0),
            ("withheld", 1.0),
            ("filled", 1.0),
        ] {
            let s = format!("mfdk_output_ticks_total{{output=\"out\",outcome=\"{outcome}\"}}");
            assert_eq!(v(&s), n, "{outcome}");
        }
        let withheld = "mfdk_replica_withheld_ticks_total{output=\"out\",reason=";
        assert_eq!(v(&format!("{withheld}\"halted\"}}")), 1.0);
        assert_eq!(v(&format!("{withheld}\"late\"}}")), 0.0);
        assert_eq!(v("mfdk_input_reopens_total{input=\"in\"}"), 1.0);
        for (reason, n) in [("absent", 0.0), ("flow_invalid", 0.0), ("stalled", 1.0)] {
            let s = format!("mfdk_input_reopen_reasons_total{{reason=\"{reason}\"}}");
            assert_eq!(v(&s), n, "{reason}");
        }
        assert_eq!(v("mfdk_output_write_failures_total{output=\"out\"}"), 1.0);
        assert_eq!(
            v("mfdk_output_member_state{output=\"out\",state=\"withheld\"}"),
            1.0
        );
        assert_eq!(
            v("mfdk_output_member_state{output=\"out\",state=\"committing\"}"),
            0.0
        );
        assert_eq!(v("mfdk_rt_heartbeat_total{thread=\"tick\"}"), 4.0);
    }

    // Before its lane's first tick an output's member is pending, and one
    // switched off is disabled whatever its ticks became, until it is on
    // again.
    #[test]
    fn an_output_is_pending_before_its_first_tick_and_disabled_while_off() {
        let o = obs("lockstep");
        let state = || o.outputs[0].member.get();
        let tick = |fate| {
            o.report(&Report::Tick {
                tick: 0,
                fate,
                digest: 0,
                written: 0,
            });
        };
        assert_eq!(state(), Some("pending"));
        tick(Fate::Committed);
        assert_eq!(state(), Some("committing"));
        o.output_off(0, true);
        for fate in [Fate::Committed, Fate::Withheld(Reason::Halted)] {
            tick(fate);
            assert_eq!(state(), Some("disabled"));
        }
        o.output_off(0, false);
        tick(Fate::Committed);
        assert_eq!(state(), Some("committing"));
        o.report(&Report::Foreign { output: 0, tick: 9 });
        o.output_off(0, true);
        tick(Fate::Committed);
        assert_eq!(state(), Some("stopped"));
    }

    // A tick of 20 ms whose step took 15 ms, woken 1 ms late.
    #[test]
    fn a_ticks_load_and_wake_count_in_ticks() {
        let o = obs("lockstep");
        let (late, load) = (1_000_000, 15_000_000);
        o.report(&Report::Ran {
            tick: 1,
            late,
            load,
        });
        let text = o.registry.render();
        for (name, ratio) in [("load", 0.75), ("wake_late", 0.05)] {
            let v = |s| {
                value(
                    &text,
                    &format!("mfdk_tick_{name}_ratio_{s}{{output=\"out\"}}"),
                )
            };
            assert_eq!((v("sum"), v("count")), (ratio, 1.0), "{name}");
        }
    }

    // What the ticks found of an input, in the state the set gave it from
    // its tick on: a read of a tick the change covers is judged by it.
    #[test]
    fn an_inputs_reads_count_by_what_the_tick_took() {
        let o = obs("singleton");
        let status = |o: &Obs| o.status()["inputs"][0]["state"].clone();
        let read = |tick, found| {
            o.report(&Report::Read {
                input: 0,
                tick,
                from: tick,
                to: tick + 1,
                rate: mfdk_time::Rate::new(50, 1).unwrap(),
                found,
            });
            let text = o.registry.render();
            let line = |l: &&str| l.starts_with("mfdk_input_state{") && l.ends_with(" 1");
            let state = text.lines().find(line).unwrap_or_default();
            let state = state.split("state=\"").nth(1).unwrap_or_default();
            let counts = ["used", "filled", "failed"].map(|d| {
                let s = format!("mfdk_input_ticks_total{{input=\"in\",decision=\"{d}\"}}");
                value(&text, &s)
            });
            (state.split('"').next().unwrap().to_owned(), counts)
        };
        let at = |state: &str, counts| (state.to_owned(), counts);
        assert_eq!(read(1, Found::NoFlow), at("waiting", [0.0, 0.0, 1.0]));
        assert_eq!(read(2, Found::Good), at("live", [1.0, 0.0, 1.0]));
        let late = Found::Failed(Failure::Late);
        assert_eq!(read(3, late), at("late", [1.0, 0.0, 2.0]));
        let invalid = Found::Failed(Failure::Invalid);
        assert_eq!(read(4, invalid), at("lost", [1.0, 0.0, 3.0]));
        assert_eq!(read(5, Found::NoFlow), at("lost", [1.0, 0.0, 4.0]));
        let fill = mfdk_describe::describe::Fill::Black;
        o.input_change(0, InputState::Filled(fill), false, 7);
        assert_eq!(read(6, late), at("late", [1.0, 0.0, 5.0]));
        assert!(!o.input_filled());
        assert_eq!(read(7, late), at("filled", [1.0, 1.0, 5.0]));
        assert!(o.input_filled());
        o.input_change(0, InputState::Live, false, 8);
        assert_eq!(read(8, late), at("late", [1.0, 1.0, 6.0]));
        assert_eq!(status(&o), "live", "the set's state");
        assert_eq!(read(9, Found::Good), at("live", [2.0, 1.0, 6.0]));
    }

    // A set-up step keeps its worst outcome over the threads that ran it.
    #[test]
    fn a_setup_step_keeps_its_worst_outcome() {
        if let Some(log) = logged("obs::tests::a_setup_step_keeps_its_worst_outcome") {
            let degraded =
                json!({"msg": "fifo: degraded: EPERM", "steps": {"fifo": "degraded: EPERM"}});
            assert_eq!(log.of("rt.degraded"), [degraded]);
            let set_up = json!({"msg": "fifo: active: 99", "steps": {"fifo": "ok: 99"}});
            assert_eq!(log.of("rt.setup"), [set_up]);
            return;
        }
        let o = obs("singleton");
        let report = |step| setup::Report {
            steps: vec![("fifo", step)],
        };
        o.setup(&report(setup::Step::Degraded("EPERM".into())));
        o.setup(&report(setup::Step::Active("99".into())));
        let text = o.registry.render();
        let fifo = "mfdk_rt_setup{step=\"fifo\",outcome=";
        assert_eq!(value(&text, &format!("{fifo}\"degraded\"}}")), 1.0);
        assert_eq!(value(&text, &format!("{fifo}\"ok\"}}")), 0.0);
    }

    // The counts kept elsewhere are raised to their source, never lowered.
    #[test]
    fn a_sample_raises_the_counts_kept_elsewhere() {
        let o = obs("singleton");
        let sample = Sample {
            steps: 2,
            lane: Counts {
                dropped: 5,
                unlocked: 1,
                leaked: 3,
            },
            kernel_tai: Some(37),
        };
        o.sample(sample);
        o.sample(Sample { steps: 1, ..sample });
        let text = o.registry.render();
        assert_eq!(value(&text, "mfdk_clock_steps_total"), 2.0);
        assert_eq!(value(&text, "mfdk_telemetry_dropped_total"), 5.0);
        assert_eq!(value(&text, "mfdk_rt_unlocked_buffers_total"), 1.0);
        assert_eq!(value(&text, "mfdk_rt_leaked_buffers_total"), 3.0);
        assert_eq!(value(&text, "mfdk_clock_kernel_tai_offset_seconds"), 37.0);
        assert_eq!(
            value(&text, "mfdk_rt_heartbeat_total{thread=\"supervisor\"}"),
            2.0
        );
    }

    // The leader's lead, and whose slack raised it; NaN once it leads no
    // more, while the counts stay.
    #[test]
    fn the_apply_lead_is_the_leaders() {
        let o = obs("lockstep");
        let lead = || value(&o.registry.render(), "mfdk_replica_apply_lead_seconds");
        assert!(lead().is_nan());
        o.apply_lead(Some(41_000_000), &[("0", 1), ("2", 3)]);
        assert_eq!(lead(), 0.041);
        o.apply_lead(None, &[]);
        assert!(lead().is_nan());
        let text = o.registry.render();
        let raised = |slot| {
            let series = format!("mfdk_replica_apply_lead_raised_total{{peer=\"{slot}\"}}");
            value(&text, &series)
        };
        assert_eq!((raised(0), raised(2)), (1.0, 3.0));
    }

    // A replica exports when its peer CA and its leaf expire and counts
    // the reissues of its leaf that failed; a singleton has none of them.
    #[test]
    fn a_replica_exports_its_peer_expiries() {
        assert!(obs("singleton").peer_tls().is_none());
        let o = obs("lockstep");
        let watch = o.peer_tls().unwrap();
        watch.ca_expiry.set(1_900_000_000.0);
        watch.leaf_expiry.set(1_800_000_000.0);
        watch.reissue_failures.inc();
        let text = o.registry.render();
        let v = |s: &str| value(&text, s);
        assert_eq!(
            v("mfdk_tls_cert_expiry_timestamp_seconds{cert=\"peer_ca\"}"),
            1_900_000_000.0
        );
        assert_eq!(
            v("mfdk_tls_cert_expiry_timestamp_seconds{cert=\"peer_leaf\"}"),
            1_800_000_000.0
        );
        assert_eq!(v("mfdk_peer_leaf_reissue_failures_total"), 1.0);
    }

    #[test]
    fn a_held_start_shows_its_reason_and_the_write_ahead() {
        let o = obs("singleton");
        let text = o.registry.render();
        assert_eq!(
            value(&text, "mfdk_replica_start_held{reason=\"ring_short\"}"),
            0.0
        );
        o.write_ahead(48_000_000);
        o.ring_short();
        let text = o.registry.render();
        assert_eq!(value(&text, "mfdk_output_write_ahead_seconds"), 0.048);
        assert_eq!(
            value(&text, "mfdk_replica_start_held{reason=\"ring_short\"}"),
            1.0
        );
    }

    #[test]
    fn a_readiness_held_by_a_check_names_it_and_the_value_required() {
        let o = obs("lockstep");
        let series = "mfdk_replica_start_held{reason=\"start_bound\"}";
        let check = Failed {
            required_ns: 24_200_000,
            limit_ns: 19_999_999,
        };
        o.hold_ready(Some(check));
        // The end of the lane's own start hold leaves it standing.
        o.hold_start(None);
        assert_eq!(value(&o.registry.render(), series), 1.0);
        let status = Value::from(o.status());
        let held = json!({"check": "guard_tolerance",
                          "requiredNs": 24_200_000, "limitNs": 19_999_999});
        assert_eq!(status["readyHold"], held);
        o.hold_ready(None);
        assert_eq!(value(&o.registry.render(), series), 0.0);
        assert!(o.status().get("readyHold").is_none());
    }

    #[test]
    fn the_replica_series_follow_its_control_plane() {
        let o = obs("2w");
        let cause = format!("{RESTARTED}{{cause=\"majority_lost\"}}");
        assert_eq!(value(&o.registry.render(), &cause), 0.0, "0 before");
        o.replica(ReplicaSample {
            role: "leader",
            term: 4,
            commit: 90,
            applied: 88,
            verified: true,
            guard_ns: 1_500_000,
            diverged: true,
            committed_late: 6,
            restarted: Some(("majority_lost", 1_700_000_000.5)),
            raise_refused: 2,
            raise_capped: true,
        });
        o.arrival(0, 0.25);
        o.reversals(2);
        o.unattributed();
        o.gate_timed_out();
        o.rejoins(&BTreeMap::from([("leave".into(), 3), ("fresh".into(), 1)]));
        o.memory_reset();
        let mode = |text: &str, m: &str| value(text, &format!("mfdk_auth_mode{{mode=\"{m}\"}}"));
        assert_eq!(mode(&o.registry.render(), "none"), 1.0);
        o.set_auth_mode("off");
        let text = o.registry.render();
        assert_eq!((mode(&text, "off"), mode(&text, "none")), (1.0, 0.0));
        assert_eq!(o.status()["auth"], json!({"mode": "off"}));
        let v = |s: &str| value(&text, s);
        assert_eq!(v("mfdk_replica_role{role=\"leader\"}"), 1.0);
        assert_eq!(v("mfdk_replica_role{role=\"follower\"}"), 0.0);
        assert_eq!(v("mfdk_replica_term"), 4.0);
        assert_eq!(v("mfdk_replica_commit_index"), 90.0);
        assert_eq!(v("mfdk_replica_applied_index"), 88.0);
        assert_eq!(v("mfdk_clock_verified"), 1.0);
        assert_eq!(v("mfdk_clock_guard_seconds"), 0.0015);
        assert_eq!(v("mfdk_replica_void_reversal_total"), 2.0);
        assert_eq!(v("mfdk_replica_process_fault_unattributed"), 1.0);
        assert_eq!(v("mfdk_replica_departure_gate_timeouts_total"), 1.0);
        assert_eq!(v("mfdk_replica_committed_late_total"), 6.0);
        assert_eq!(
            v("mfdk_replica_raise_refused_total{field=\"margin_ceiling\"}"),
            2.0
        );
        assert_eq!(
            v("mfdk_replica_raise_capped{field=\"margin_ceiling\"}"),
            1.0
        );
        assert_eq!(v("mfdk_replica_diverged{output=\"out\"}"), 1.0);
        assert_eq!(v(&cause), 1_700_000_000.5);
        let rejoins = |c: &str| v(&format!("mfdk_replica_rejoins_total{{cause=\"{c}\"}}"));
        assert_eq!(
            (rejoins("leave"), rejoins("fresh"), rejoins("form")),
            (3.0, 1.0, 0.0)
        );
        o.unhashed();
        o.no_majority_hash(0);
        o.no_majority_hash(0);
        let text = o.registry.render();
        let v = |s: &str| value(&text, s);
        assert_eq!(v("mfdk_replica_unhashed_ticks_total"), 1.0);
        assert_eq!(v("mfdk_replica_memory_resets_total"), 1.0);
        assert_eq!(
            v("mfdk_replica_no_majority_hash_total{output=\"out\"}"),
            2.0
        );
        let lateness = "mfdk_input_lateness_ratio_bucket{input=\"in\",le=";
        assert_eq!(v(&format!("{lateness}\"0.2\"}}")), 0.0);
        assert_eq!(v(&format!("{lateness}\"0.3\"}}")), 1.0);
    }

    // The store series follow a replica's store as it is written.
    #[test]
    fn the_store_series_follow_the_store() {
        use mfdk_replica::store::Store;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 4096).unwrap();
        let o = obs("lockstep");
        let read = || {
            let text = o.registry.render();
            ["mfdk_store_bytes", "mfdk_store_bound_bytes"].map(|s| value(&text, s))
        };
        assert_eq!(read(), [0.0, 0.0]);
        o.store(&store);
        let [before, bound] = read();
        assert_eq!(bound, 4096.0);
        let runtime = tokio::runtime::Builder::new_current_thread().build();
        let vote = openraft::Vote::new(1, 1);
        let mut writer = store.clone();
        let written = openraft::storage::RaftLogStorage::save_vote(&mut writer, &vote);
        runtime.unwrap().block_on(written).unwrap();
        o.store(&store);
        let [after, _] = read();
        let log = std::fs::metadata(dir.path().join("log")).unwrap().len();
        assert!(after > before && after == log as f64, "{after}, {log}");
    }

    // The rings of a flow libmxl made fall short of a memory limit below
    // them, and of none that holds them.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn the_ring_shortfall_is_what_the_rings_need_above_the_limit() {
        use crate::test_support::{Dir, libmxl};
        use mfdk_mxl::domain::Domain;
        use mfdk_mxl::flow::Essence;
        let (libmxl, dir) = (libmxl(), Dir::new("obs", "rings"));
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let rate = mfdk_time::Rate::new(48_000, 1).unwrap();
        let def = crate::verifier::tests::def(0, rate, Essence::Audio { channels: 2 });
        assert_eq!(domain.flow_bytes(&def.id), 0);
        let _writer = domain.sample_writer(&def).unwrap();
        let ring = std::fs::metadata(domain.flow_path(&def.id).join("channels")).unwrap();
        let bytes = domain.flow_bytes(&def.id);
        assert!(ring.len() > 4096 && bytes >= ring.len(), "{bytes}");
        let cgroup = tempfile::tempdir().unwrap();
        let o = obs("singleton");
        let shortfall = |limit: Option<&str>| {
            if let Some(limit) = limit {
                std::fs::write(cgroup.path().join("memory.max"), limit).unwrap();
            }
            o.rings(bytes, cgroup.path().to_str().unwrap());
            value(&o.registry.render(), "mfdk_process_ring_shortfall_bytes")
        };
        assert_eq!(shortfall(None), 0.0);
        assert_eq!(shortfall(Some("max\n")), 0.0);
        assert_eq!(shortfall(Some("4096\n")), (bytes - 4096) as f64);
        assert_eq!(shortfall(Some(&bytes.to_string())), 0.0);
    }

    // The throttled time, in seconds, and the pressure of the container's
    // cgroup reach their series. A read the kernel holds back, here one of
    // a FIFO nobody writes yet, holds up no turn, so the heartbeat goes on.
    #[test]
    fn the_cgroups_throttling_and_pressure_reach_their_series() {
        let cgroup = tempfile::tempdir().unwrap();
        let stat = cgroup.path().join("cpu.stat");
        let path = std::ffi::CString::new(stat.to_str().unwrap()).unwrap();
        // SAFETY: `path` ends in a NUL and lives through the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        std::fs::write(cgroup.path().join("cpu.pressure"), "some avg10=12.50\n").unwrap();
        let o = Arc::new(obs("singleton"));
        // On a thread of its own, so a turn that waits fails the test.
        let (done, turn) = std::sync::mpsc::channel();
        let (of, root) = (o.clone(), cgroup.path().to_str().unwrap().to_owned());
        std::thread::spawn(move || {
            of.follow_cgroup(&root).unwrap();
            of.sample(Sample::default());
            let _ = done.send(());
        });
        turn.recv_timeout(Duration::from_secs(10))
            .expect("the turn waits for the cgroup's files");
        let pressure = "mfdk_process_cpu_pressure_ratio";
        assert_eq!(value(&o.registry.render(), pressure), 0.0);
        std::fs::write(&stat, "throttled_usec 2500000\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while value(&o.registry.render(), pressure) == 0.0 {
            assert!(Instant::now() < deadline, "the files were not read");
            std::thread::sleep(Duration::from_millis(5));
        }
        let text = o.registry.render();
        assert_eq!(
            value(&text, "mfdk_process_cpu_throttled_seconds_total"),
            2.5
        );
        assert_eq!(value(&text, "mfdk_process_cpu_pressure_ratio"), 0.125);
    }

    // Every set-up step mfdk-rt reports is a value of mfdk_rt_setup's step
    // set, its spaces underscores, so that none is skipped.
    #[test]
    fn every_setup_step_is_in_the_schema() {
        let source = include_str!("../../mfdk-rt/src/setup.rs");
        let source = &source[..source.find("#[cfg(test)]").unwrap()];
        let steps = metrics::closed(metrics::spec("mfdk_rt_setup"), "step");
        let mut named = Vec::new();
        for (at, _) in source.match_indices("push(") {
            let Some(rest) = source[at + 5..].trim_start().strip_prefix('"') else {
                continue;
            };
            let step = rest.split('"').next().unwrap();
            // A step's name, not a reason pushed beside one.
            if !step.chars().all(|c| c.is_ascii_lowercase() || c == ' ') {
                continue;
            }
            let step = step.replace(' ', "_");
            assert!(steps.contains(&step), "{step} is not in {steps:?}");
            named.push(step);
        }
        named.sort();
        named.dedup();
        assert_eq!(named.len(), steps.len(), "{named:?}");
    }

    // `/status` holds what its published schema gives, for a singleton
    // and for a replica, through its set-up and replica samples.
    #[test]
    fn the_status_page_follows_its_schema() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../schemas/mfdk-status-v1.schema.json"
        );
        let schema: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let schema = jsonschema::draft202012::new(&schema).unwrap();
        for profile in ["singleton", "2w"] {
            let d = descriptor();
            let key = "ab".repeat(32);
            let b = Booking {
                descriptor: &d,
                profile,
                slot: 1,
                key: key.clone(),
                peers: vec!["0".into(), "2".into()],
                config_hash: (profile != "singleton").then(|| "cd".repeat(32)),
                inputs: vec!["in"],
                outputs: vec!["out"],
                input_histogram: false,
                tick_ns: 20_000_000,
            };
            let o = Obs::new(&b, Default::default());
            o.health.start(0);
            o.setup(&setup::Report {
                steps: vec![("fifo", setup::Step::Degraded("EPERM".into()))],
            });
            o.replica(ReplicaSample {
                role: "follower",
                term: 1,
                commit: 2,
                applied: 2,
                verified: false,
                guard_ns: 0,
                diverged: false,
                committed_late: 0,
                restarted: None,
                raise_refused: 0,
                raise_capped: false,
            });
            // A joint configuration: the old and the new half, kept by
            // the next sample.
            o.membership(json!({
                "halves": [["1", "2", "3"], ["1", "2", "4"]],
                "learners": [],
                "committed": true,
            }));
            o.replica(ReplicaSample {
                role: "follower",
                term: 1,
                commit: 3,
                applied: 3,
                verified: false,
                guard_ns: 0,
                diverged: false,
                committed_late: 0,
                restarted: None,
                raise_refused: 0,
                raise_capped: false,
            });
            let clock = ClockStatus {
                kernel_tai_offset_s: 37,
                clock_offset_s: 37,
            };
            let refused = json!({"name": "in", "cause": "refused", "reason": "width"});
            let absent = json!({"name": "in", "cause": "absent"});
            for (pending, state) in [(&absent, "filled"), (&refused, "refused")] {
                o.hold_start(Some(Hold::InputsPending(vec![pending.clone()])));
                o.publish_status(false, None, 0, (false, true));
                let page = (o.health.clone().routes(o.registry.clone()))("/status").unwrap();
                let status: Value = serde_json::from_slice(&page.body).unwrap();
                assert_eq!(status["inputs"][0]["state"], state);
                let page = (o.health.clone().routes(o.registry.clone()))("/metrics").unwrap();
                let metrics = String::from_utf8(page.body).unwrap();
                let series = format!("mfdk_input_state{{input=\"in\",state=\"{state}\"}} 1");
                assert!(metrics.contains(&series), "{metrics}");
            }
            o.hold_start(None);
            o.set_auth_mode("oidc");
            o.input_history(0, Some(160_000_000), Some(-10_000_000));
            o.publish_status(true, Some(clock), 0, (false, true));
            let page = (o.health.clone().routes(o.registry.clone()))("/status").unwrap();
            let status: Value = serde_json::from_slice(&page.body).unwrap();
            // An input's state moves when the lane takes its change, not
            // before.
            assert_eq!(status["inputs"][0]["state"], "live");
            let at = |tick| Report::Tick {
                tick,
                fate: Fate::Committed,
                digest: 0,
                written: 0,
            };
            // Switched off, its fill is not a loss.
            let filled = InputState::Filled(mfdk_describe::describe::Fill::Black);
            o.input_change(0, filled, true, 2);
            o.report(&at(3));
            assert_eq!(o.inputs[0].state.get(), Some("disabled"));
            o.input_change(0, InputState::Live, false, 4);
            o.input_change(0, InputState::Absent, false, 5);
            o.report(&at(4));
            o.publish_status(true, Some(clock), 0, (false, true));
            let page = (o.health.clone().routes(o.registry.clone()))("/status").unwrap();
            let status: Value = serde_json::from_slice(&page.body).unwrap();
            assert_eq!(status["inputs"][0]["state"], "live");
            // Tick 5's report dropped, tick 6's moves it.
            o.report(&at(6));
            o.hold_start(None);
            assert_eq!(
                o.inputs[0].state.get(),
                Some("refused"),
                "the lane's state stands"
            );
            o.hold_start(Some(Hold::InputsPending(vec![refused])));
            o.set_floor_sources(&[Some("default")]);
            o.hold_ready(Some(Failed {
                required_ns: 21_000_000,
                limit_ns: 20_000_000,
            }));
            o.publish_status(true, Some(clock), 0, (false, true));
            let page = (o.health.clone().routes(o.registry.clone()))("/status").unwrap();
            let status: Value = serde_json::from_slice(&page.body).unwrap();
            let errors: Vec<String> = schema.iter_errors(&status).map(|e| e.to_string()).collect();
            assert!(errors.is_empty(), "{profile}: {errors:#?}\n{status:#}");
            // An engine of a set names the config hash it joins under.
            let hash = (profile != "singleton").then(|| json!("cd".repeat(32)));
            assert_eq!(
                status["build"].get("configHash").cloned(),
                hash,
                "{status:#}"
            );
            // Each input names its floor source, as its series does.
            let text = o.registry.render();
            let series = |s| format!("mfdk_input_floor_source{{input=\"in\",source=\"{s}\"}}");
            assert_eq!(value(&text, &series("default")), 1.0);
            assert_eq!(value(&text, &series("flow")), 0.0);
            let mut other = status.clone();
            other["inputs"][0]["floorSource"] = "unknown".into();
            assert!(!schema.is_valid(&other));
            // Every profile names its sign-in mode, one the schema lists.
            assert_eq!(status["auth"], json!({"mode": "oidc"}));
            assert_eq!(value(&text, "mfdk_auth_mode{mode=\"oidc\"}"), 1.0);
            let mut mode = status.clone();
            mode["auth"] = json!({"mode": "basic"});
            assert!(!schema.is_valid(&mode));
            assert_eq!(status["rtSteps"]["fifo"]["outcome"], "degraded");
            assert_eq!(status["replica"].is_null(), profile == "singleton");
            assert_eq!(status["startHold"]["inputs"][0]["cause"], "refused");
            let input = json!({"name": "in", "state": "refused", "floorSource": "default", "historyNs": 160_000_000, "earliestCommitNs": -10_000_000});
            assert_eq!(status["inputs"], json!([input]));
            let mut unknown = status.clone();
            unknown["inputs"][0]["state"] = "late".into();
            assert!(!schema.is_valid(&unknown));
            if profile != "singleton" {
                let halves = &status["replica"]["membership"]["halves"];
                assert_eq!(halves.as_array().map(Vec::len), Some(2), "{status:#}");
            }
            let mut lost = status.clone();
            lost["replica"] = Value::Null;
            assert_eq!(schema.is_valid(&lost), profile == "singleton");
            let mut unknown = status.clone();
            unknown["startHold"]["inputs"][0]["cause"] = "late".into();
            assert!(!schema.is_valid(&unknown));
            // A refusal names its reason.
            let mut unnamed = status.clone();
            unnamed["startHold"]["inputs"][0] = json!({"name": "in", "cause": "refused"});
            assert!(!schema.is_valid(&unnamed));
            // Held while the lane builds, naming a build the domain
            // refused, and released once it starts.
            o.hold_start(Some(Hold::LaneBuilding(Some("no space".into()))));
            o.publish_status(true, Some(clock), 0, (false, true));
            let page = (o.health.clone().routes(o.registry.clone()))("/status").unwrap();
            let status: Value = serde_json::from_slice(&page.body).unwrap();
            let errors: Vec<String> = schema.iter_errors(&status).map(|e| e.to_string()).collect();
            assert!(errors.is_empty(), "{profile}: {errors:#?}\n{status:#}");
            assert_eq!(status["startHold"]["reason"], "lane_building");
            assert_eq!(status["startHold"]["error"], "no space");
            let page = (o.health.clone().routes(o.registry.clone()))("/metrics").unwrap();
            let metrics = String::from_utf8(page.body).unwrap();
            assert!(
                metrics.contains("mfdk_replica_start_held{reason=\"lane_building\"} 1"),
                "{metrics}"
            );
            assert!(
                metrics.contains("mfdk_replica_start_held{reason=\"inputs_pending\"} 0"),
                "{metrics}"
            );
            assert!(
                metrics.contains("mfdk_input_state{input=\"in\",state=\"live\"} 1"),
                "{metrics}"
            );
            // A joiner held opening names the refused flow and counts in
            // no start hold series: it is unready instead.
            o.hold_start(Some(Hold::Opening("no space".into())));
            o.publish_status(false, Some(clock), 0, (false, true));
            let page = (o.health.clone().routes(o.registry.clone()))("/status").unwrap();
            let status: Value = serde_json::from_slice(&page.body).unwrap();
            assert!(schema.is_valid(&status), "{profile}: {status:#}");
            assert_eq!(status["startHold"]["reason"], "opening");
            assert_eq!(status["startHold"]["error"], "no space");
            let page = (o.health.clone().routes(o.registry.clone()))("/metrics").unwrap();
            let metrics = String::from_utf8(page.body).unwrap();
            assert!(
                metrics.contains("mfdk_replica_start_held{reason=\"lane_building\"} 0"),
                "{metrics}"
            );
            o.hold_start(Some(Hold::VotersPending {
                heard: vec!["0".into()],
                needed: 2,
            }));
            o.publish_status(false, Some(clock), 0, (false, true));
            let page = (o.health.clone().routes(o.registry.clone()))("/status").unwrap();
            let status: Value = serde_json::from_slice(&page.body).unwrap();
            assert!(schema.is_valid(&status), "{profile}: {status:#}");
            o.hold_start(None);
            o.publish_status(true, Some(clock), 0, (false, true));
            let page = (o.health.clone().routes(o.registry.clone()))("/status").unwrap();
            let status: Value = serde_json::from_slice(&page.body).unwrap();
            assert!(status.get("startHold").is_none(), "{status:#}");
        }
    }

    // The function's writes reach `<function>_<name>`, the hyphen of
    // `tc-gen` an underscore; its log records reach the ring with their
    // declared event's index and their fields. A name it did not declare,
    // or a write of another kind, is dropped and counted.
    #[test]
    fn the_functions_records_reach_its_series_and_the_ring() {
        if let Some(log) = logged("obs::tests::the_functions_records_reach_its_series_and_the_ring")
        {
            let msg = "a metric write, telemetry value or log record of the function names nothing it \
                       declared; mfdk_function_records_dropped_total counts each";
            assert_eq!(log.of("function.records_dropped"), [json!({"msg": msg})]);
            return;
        }
        let o = obs("singleton");
        let r = o.records(&descriptor()).unwrap();
        r.add("frames_total", 2);
        r.add("undeclared", 1);
        r.set("frames_total", 7.0);
        r.log("wrapped", 25, &[1, 2, 3, 4, 5, 6]);
        r.log("undeclared", 25, &[]);
        let text = o.registry.render();
        assert_eq!(value(&text, "tc_gen_frames_total"), 2.0);
        assert_eq!(value(&text, "mfdk_function_records_dropped_total"), 3.0);
        let mut ring = o.records.lock().unwrap();
        let record = ring.as_mut().unwrap().pop().unwrap();
        assert_eq!(
            (record.event, record.index, record.len, record.fields),
            (0, 25, 5, [1, 2, 3, 4, 5])
        );
        assert!(ring.as_mut().unwrap().pop().is_none());
        drop(ring);
        (0..2).for_each(|_| o.sample(Sample::default()));
    }

    // Each count of lost records reaches the series of its name: those the
    // logger did not write, and those the tick thread's ring had no room
    // for. The tests here share the logger, so a count may grow beside.
    #[test]
    fn lost_log_records_reach_their_series() {
        if let Some(log) = logged("obs::tests::lost_log_records_reach_their_series") {
            let msg = "3 log records of the tick thread dropped: the ring was full";
            assert_eq!(
                log.of("rt.records_dropped"),
                [json!({"msg": msg, "dropped": 3})]
            );
            return;
        }
        let o = obs("lockstep");
        let logger = log::logger();
        let counts = [
            ("mfdk_log_records_suppressed_total", logger.suppressed()),
            (
                "mfdk_log_records_dropped_total{thread_class=\"control\"}",
                logger.dropped(),
            ),
            ("mfdk_audit_records_dropped_total", logger.audit_dropped()),
        ];
        for (series, count) in counts {
            let lost = 1 << 40;
            let before = value(&o.registry.render(), series);
            count.fetch_add(lost, Ordering::Relaxed);
            let after = value(&o.registry.render(), series);
            assert!(after - before >= lost as f64, "{series}");
        }
        let r = o.records(&descriptor()).unwrap();
        (0..RECORDS as u64 + 3).for_each(|k| r.log("wrapped", k, &[]));
        let rt = "mfdk_log_records_dropped_total{thread_class=\"rt\"}";
        assert_eq!(value(&o.registry.render(), rt), 3.0);
        (0..2).for_each(|_| o.sample(Sample::default()));
    }

    // A turn hands the newest value of a topic to the streams and counts
    // the values its ring dropped beside the lane's reports. A topic the
    // function did not declare, or declared as another type, is counted
    // as its other records are.
    #[test]
    fn a_turn_hands_on_the_newest_telemetry_and_counts_the_dropped() {
        const LEVEL: &TelemetryType = &<[f32; 2]>::TYPE;
        let o = obs("singleton");
        let mut level = o.telemetry().remove("level").unwrap();
        let r = o.records(&descriptor()).unwrap();
        let at = |k: u64| r.publish("level", k, LEVEL, &|i| [k as f32, 0.5][i].to_bits().into());
        let taken = |value: Value, at| Some(Published { at, value });
        at(1);
        at(2);
        o.sample(Sample::default());
        assert_eq!(*level.borrow_and_update(), taken(json!([2.0, 0.5]), 2));
        o.sample(Sample::default());
        assert!(!level.has_changed().unwrap(), "handed on once");
        (1..=VALUES as u64 + 3).for_each(at);
        let mut sample = Sample::default();
        sample.lane.dropped = 5;
        o.sample(sample);
        o.sample(sample);
        let newest = 2 * VALUES as u64 + 7;
        (VALUES as u64 + 4..=newest).for_each(at);
        o.sample(sample);
        assert_eq!(
            *level.borrow_and_update(),
            taken(json!([newest as f32, 0.5]), newest)
        );
        r.publish("other", 0, LEVEL, &|_| 0);
        r.publish("level", 0, &f32::TYPE, &|_| 0);
        let text = o.registry.render();
        assert_eq!(value(&text, "mfdk_telemetry_dropped_total"), 12.0);
        assert_eq!(value(&text, "mfdk_function_records_dropped_total"), 2.0);
    }
}
