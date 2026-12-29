//! JSON log lines on stdout, one record a line, from the first line on.
//!
//! ```text
//! {"ts":"2026-01-02T03:04:05.000000006Z","level":"info","event":"ready",
//!  "msg":"ready","kind":"event","function":"tc","namespace":"ns",
//!  "pod":"tc-0",...fields}
//! ```
//!
//! Every record names an event of the list [`events`], or a
//! function's own `<function>.<name>`. Each event is limited to a burst of
//! [`BURST`] records refilled at one a second; a record over it is counted
//! and not written. The tick thread logs nothing itself: it puts
//! fixed-size [`Record`]s in a ring that a control thread formats.

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

/// The records of one event written at once before its rate limit holds.
pub const BURST: u32 = 10;
/// The most integer fields an RT record carries.
pub const RT_FIELDS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }
}

/// An event of the MFDK: a stable id and its level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    pub id: &'static str,
    pub level: Level,
}

const fn event(id: &'static str, level: Level) -> Event {
    Event { id, level }
}

/// The MFDK's log events. `docs/reference/observability.md`
/// describes each.
pub mod events {
    use super::{Event, Level::*, event};

    pub const OPS_LISTENING: Event = event("ops.listening", Info);
    pub const RT_SETUP: Event = event("rt.setup", Info);
    pub const RT_DEGRADED: Event = event("rt.degraded", Warn);
    pub const READINESS: Event = event("readiness", Info);
    pub const SIGNAL: Event = event("signal", Info);
    pub const EXIT: Event = event("exit", Info);
    pub const EXIT_FAILED: Event = event("exit.failed", Error);
    pub const GATE_PASSED: Event = event("replica.roll_passed", Info);
    pub const GATE_REFUSED: Event = event("replica.roll_refused", Error);
    pub const INPUT_MARGIN: Event = event("input.margin", Info);
    pub const INPUT_REFUSED: Event = event("input.refused", Warn);
    pub const OUTPUT_BUILT: Event = event("output.built", Info);
    pub const OUTPUT_BUILD_FAILED: Event = event("output.build_failed", Warn);
    pub const OUTPUT_TAKEN_OVER: Event = event("output.taken_over", Warn);
    pub const INPUT_UNOPENED: Event = event("input.unopened", Warn);
    pub const OUTPUT_WRITE_FAILED: Event = event("output.write_failed", Warn);
    pub const TICK_GAP: Event = event("tick.gap", Warn);
    pub const CLOCK_STEPPED: Event = event("clock.stepped", Warn);
    pub const CLOCK_VERDICT: Event = event("clock.verdict", Warn);
    pub const VERIFIER_BEHIND: Event = event("verifier.behind", Warn);
    pub const VERIFIER_UNOPENED: Event = event("verifier.unopened", Warn);
    pub const ARRIVALS_FAILED: Event = event("arrivals.failed", Warn);
    pub const RT_RECORDS_DROPPED: Event = event("rt.records_dropped", Warn);
    pub const FUNCTION_RECORDS_DROPPED: Event = event("function.records_dropped", Warn);
    pub const OPS_ACCEPT_FAILED: Event = event("ops.accept_failed", Warn);
    pub const BUILD_INFO_INCOMPLETE: Event = event("build_info.incomplete", Warn);
    pub const REPLICA_WITHDRAWAL: Event = event("replica.withdrawal", Info);
    pub const REPLICA_WITHHOLD_BRANCH: Event = event("replica.withhold_branch", Info);
    pub const REPLICA_JOINED: Event = event("replica.joined", Info);
    pub const REPLICA_JOIN_WAIT: Event = event("replica.join_wait", Warn);
    pub const REPLICA_REPLAY_TOO_SLOW: Event = event("replica.replay_too_slow", Warn);
    pub const REPLICA_REPLAY_FAULT: Event = event("replica.replay_fault", Warn);
    pub const REPLICA_CORE_REFUSED: Event = event("replica.core_refused", Error);
    pub const REPLICA_COMMITTED_LATE: Event = event("replica.committed_late", Warn);
    pub const REPLICA_RESTART_WAIT: Event = event("replica.restart_wait", Warn);
    pub const REPLICA_MARKER_UNREAD: Event = event("replica.marker_unread", Warn);
    pub const REPLICA_RESTARTED_EMPTY: Event = event("replica.restarted_empty", Error);
    pub const REPLICA_REJOIN: Event = event("replica.rejoin", Warn);
    pub const REPLICA_CHANGE_FAILED: Event = event("replica.change_failed", Warn);
    pub const REPLICA_ENTRY_REFUSED: Event = event("replica.entry_refused", Error);
    pub const REPLICA_REBUILT: Event = event("replica.rebuilt", Warn);
    pub const REPLICA_MEMORY_RESET: Event = event("replica.memory_reset", Warn);
    pub const REPLICA_RECOMPUTED: Event = event("replica.recomputed", Warn);
    pub const REPLICA_DIVERGED: Event = event("replica.diverged", Warn);
    pub const JOURNAL_REPLAYED: Event = event("replica.journal_replayed", Info);
    pub const REPLICA_RESTAMPED: Event = event("replica.restamped", Warn);
    pub const REPLICA_NOT_LEADING: Event = event("replica.not_leading", Info);
    pub const REPLICA_BUILD_RESTAMPED: Event = event("replica.build_restamped", Warn);
    pub const REPLICA_START_MOVED: Event = event("replica.start_moved", Warn);
    pub const REPLICA_START_HELD: Event = event("replica.start_held", Warn);
    pub const REPLICA_NO_MAJORITY_HASH: Event = event("replica.no_majority_hash", Error);
    pub const REPLICA_SHADOW_UNRECORDED: Event = event("replica.shadow_unrecorded", Warn);
    pub const FAULT_RECORD: Event = event("fault.record", Warn);
    pub const FAULT_RECORD_NOT_CLEARED: Event = event("fault.record_not_cleared", Warn);
    pub const FAULT_COMMAND_DROPPED: Event = event("fault.command_dropped", Warn);
    pub const FAULT_UNATTRIBUTED: Event = event("fault.unattributed", Error);
    pub const FAULT_REVERSAL: Event = event("fault.reversal", Warn);
    pub const DEPARTURE_CLASS: Event = event("departure.class", Info);
    pub const DEPARTURE_STEP: Event = event("departure.step", Info);
    pub const DEPARTURE_API: Event = event("departure.api", Warn);
    pub const REMEDY_DELETED: Event = event("remedy.deleted", Info);
    pub const REMEDY_API: Event = event("remedy.api", Warn);
    /// The leader could not read the revision a roll moves the set to.
    pub const REPLICA_TARGET_UNREAD: Event = event("replica.target_unread", Warn);
    pub const CONTACT_THREAD_ENDED: Event = event("contact.thread_ended", Error);
    pub const REPLICA_ACCEPT_FAILED: Event = event("replica.accept_failed", Warn);
    pub const REPLICA_PEER_CA_UNREAD: Event = event("replica.peer_ca_unread", Warn);
    pub const REPLICA_PEER_LEAF_UNISSUED: Event = event("replica.peer_leaf_unissued", Warn);
    pub const FUNCTION_SECRET_UNREAD: Event = event("function.secret_unread", Warn);
    pub const C_ABI_REFUSED: Event = event("c_abi.refused", Error);
    pub const EXTENSION_HOOK_DRAIN_FAILED: Event = event("extension_hook.drain_failed", Error);
    pub const EXTENSION_HOOK_STOP_FAILED: Event = event("extension_hook.stop_failed", Error);
    pub const COMMAND_API_ACCEPT_FAILED: Event = event("command_api.accept_failed", Warn);
    pub const COMMAND_API_FULL: Event = event("command_api.full", Warn);
    pub const AUDIT: Event = event("audit", Info);
    pub const AUTH_ISSUER_FAILED: Event = event("auth.issuer_failed", Warn);
    pub const AUTH_NO_KEYS: Event = event("auth.no_keys", Error);
    pub const AUTH_ISSUER_RECOVERED: Event = event("auth.issuer_recovered", Info);
    pub const AUTH_OFF: Event = event("auth.off", Warn);
    pub const AUTH_SESSION_KEYS_FAILED: Event = event("auth.session_keys_failed", Warn);
    pub const AUTH_REFUSED: Event = event("auth.refused", Info);
    pub const NMOS_DOMAIN_UNREAD: Event = event("nmos.domain_unread", Warn);
    pub const NMOS_UNREGISTERED: Event = event("nmos.unregistered", Warn);
    pub const NMOS_REGISTERED: Event = event("nmos.registered", Info);
    pub const NMOS_REGISTRY_FAILED: Event = event("nmos.registry_failed", Warn);
    pub const NMOS_WRITE_REFUSED: Event = event("nmos.write_refused", Info);

    /// Every event, in the order the documentation lists them.
    pub const ALL: &[Event] = &[
        OPS_LISTENING,
        RT_SETUP,
        RT_DEGRADED,
        READINESS,
        SIGNAL,
        EXIT,
        EXIT_FAILED,
        GATE_PASSED,
        GATE_REFUSED,
        INPUT_MARGIN,
        INPUT_UNOPENED,
        INPUT_REFUSED,
        OUTPUT_BUILT,
        OUTPUT_BUILD_FAILED,
        OUTPUT_TAKEN_OVER,
        OUTPUT_WRITE_FAILED,
        TICK_GAP,
        CLOCK_STEPPED,
        CLOCK_VERDICT,
        VERIFIER_BEHIND,
        VERIFIER_UNOPENED,
        ARRIVALS_FAILED,
        RT_RECORDS_DROPPED,
        FUNCTION_RECORDS_DROPPED,
        OPS_ACCEPT_FAILED,
        BUILD_INFO_INCOMPLETE,
        REPLICA_WITHDRAWAL,
        REPLICA_WITHHOLD_BRANCH,
        REPLICA_JOINED,
        REPLICA_JOIN_WAIT,
        REPLICA_REPLAY_TOO_SLOW,
        REPLICA_REPLAY_FAULT,
        REPLICA_CORE_REFUSED,
        REPLICA_COMMITTED_LATE,
        REPLICA_RESTART_WAIT,
        REPLICA_MARKER_UNREAD,
        REPLICA_RESTARTED_EMPTY,
        REPLICA_REJOIN,
        REPLICA_CHANGE_FAILED,
        REPLICA_ENTRY_REFUSED,
        REPLICA_REBUILT,
        REPLICA_MEMORY_RESET,
        REPLICA_RECOMPUTED,
        REPLICA_DIVERGED,
        JOURNAL_REPLAYED,
        REPLICA_RESTAMPED,
        REPLICA_NOT_LEADING,
        REPLICA_BUILD_RESTAMPED,
        REPLICA_START_MOVED,
        REPLICA_START_HELD,
        REPLICA_NO_MAJORITY_HASH,
        REPLICA_SHADOW_UNRECORDED,
        FAULT_RECORD,
        FAULT_RECORD_NOT_CLEARED,
        FAULT_COMMAND_DROPPED,
        FAULT_UNATTRIBUTED,
        FAULT_REVERSAL,
        DEPARTURE_CLASS,
        DEPARTURE_STEP,
        DEPARTURE_API,
        REMEDY_DELETED,
        REMEDY_API,
        REPLICA_TARGET_UNREAD,
        CONTACT_THREAD_ENDED,
        REPLICA_ACCEPT_FAILED,
        REPLICA_PEER_CA_UNREAD,
        REPLICA_PEER_LEAF_UNISSUED,
        FUNCTION_SECRET_UNREAD,
        C_ABI_REFUSED,
        EXTENSION_HOOK_DRAIN_FAILED,
        EXTENSION_HOOK_STOP_FAILED,
        COMMAND_API_ACCEPT_FAILED,
        COMMAND_API_FULL,
        AUDIT,
        AUTH_ISSUER_FAILED,
        AUTH_NO_KEYS,
        AUTH_ISSUER_RECOVERED,
        AUTH_OFF,
        AUTH_SESSION_KEYS_FAILED,
        AUTH_REFUSED,
        NMOS_DOMAIN_UNREAD,
        NMOS_UNREGISTERED,
        NMOS_REGISTERED,
        NMOS_REGISTRY_FAILED,
        NMOS_WRITE_REFUSED,
    ];
}

/// A record the tick thread puts in its ring: no string, no allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record {
    /// The function's log event, by its place in the descriptor.
    pub event: u16,
    /// The tick's first index.
    pub index: u64,
    pub len: u8,
    pub fields: [u64; RT_FIELDS],
}

/// Writes records as JSON lines.
pub struct Logger {
    context: OnceLock<Map<String, Value>>,
    out: Mutex<Box<dyn Write + Send>>,
    buckets: Mutex<HashMap<String, (f64, Instant)>>,
    suppressed: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
    audit_dropped: Arc<AtomicU64>,
}

impl Logger {
    pub fn new(out: Box<dyn Write + Send>) -> Logger {
        Logger {
            context: OnceLock::new(),
            out: Mutex::new(out),
            buckets: Mutex::new(HashMap::new()),
            suppressed: Arc::default(),
            dropped: Arc::default(),
            audit_dropped: Arc::default(),
        }
    }

    /// Records over their event's rate limit.
    pub fn suppressed(&self) -> Arc<AtomicU64> {
        self.suppressed.clone()
    }

    /// Lines the writer refused.
    pub fn dropped(&self) -> Arc<AtomicU64> {
        self.dropped.clone()
    }

    /// Audit records the writer refused, counted in [`Logger::dropped`]
    /// too.
    pub fn audit_dropped(&self) -> Arc<AtomicU64> {
        self.audit_dropped.clone()
    }

    /// Writes `event` with `msg` and `fields`, unless over its rate limit.
    pub fn log(&self, event: Event, msg: &str, fields: Value) {
        self.write(event.id, event.level, msg, fields, Instant::now());
    }

    /// As [`Logger::log`], with a `count` of the times `event` came since
    /// its last record, this one included. `held` counts those in between
    /// and serves one event alone.
    pub fn log_counted(&self, event: Event, msg: &str, mut fields: Value, held: &AtomicU64) {
        held.fetch_add(1, Ordering::Relaxed);
        if !self.admit(event.id, Instant::now()) {
            self.suppressed.fetch_add(1, Ordering::Relaxed);
            return;
        }
        fields["count"] = held.swap(0, Ordering::Relaxed).into();
        self.emit(&self.line(
            event.id,
            event.level,
            "event",
            msg,
            fields,
            SystemTime::now(),
        ));
    }

    /// Writes a function's RT `record`, its event named `<function>.<name>`
    /// and its fields named as the descriptor declares them.
    pub fn record(&self, function: &str, events: &[(String, Vec<String>)], r: &Record) {
        let Some((name, names)) = events.get(usize::from(r.event)) else {
            return;
        };
        let mut fields = Map::new();
        fields.insert("index".into(), r.index.into());
        for (n, v) in names.iter().zip(&r.fields[..usize::from(r.len)]) {
            fields.insert(n.clone(), (*v).into());
        }
        let id = format!("{function}.{name}");
        self.write(&id, Level::Info, name, fields.into(), Instant::now());
    }

    fn write(&self, id: &str, level: Level, msg: &str, fields: Value, now: Instant) {
        if !self.admit(id, now) {
            self.suppressed.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.emit(&self.line(id, level, "event", msg, fields, SystemTime::now()));
    }

    /// Writes one audit record of [`events::AUDIT`], `fields` a JSON
    /// object. No rate limit holds it: each request it records has one.
    pub fn audit(&self, msg: &str, fields: Value) {
        let (id, level) = (events::AUDIT.id, events::AUDIT.level);
        if !self.emit(&self.line(id, level, "audit", msg, fields, SystemTime::now())) {
            self.audit_dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Writes `line`; false, and counted dropped, when the writer refuses.
    fn emit(&self, line: &str) -> bool {
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        let written = out
            .write_all(line.as_bytes())
            .and_then(|()| out.flush())
            .is_ok();
        if !written {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        written
    }

    /// Whether the token bucket of event `id` holds a record at `now`.
    fn admit(&self, id: &str, now: Instant) -> bool {
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let (tokens, at) = buckets
            .entry(id.to_owned())
            .or_insert((f64::from(BURST), now));
        let refill = now.saturating_duration_since(*at).as_secs_f64();
        *tokens = (*tokens + refill).min(f64::from(BURST));
        *at = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            true
        } else {
            false
        }
    }

    fn line(
        &self,
        id: &str,
        level: Level,
        kind: &str,
        msg: &str,
        fields: Value,
        ts: SystemTime,
    ) -> String {
        let mut r = Map::new();
        r.insert("ts".into(), timestamp(ts).into());
        r.insert("level".into(), level.name().into());
        r.insert("event".into(), id.into());
        r.insert("msg".into(), msg.into());
        r.insert("kind".into(), kind.into());
        r.extend(self.context.get().cloned().unwrap_or_default());
        if let Value::Object(fields) = fields {
            for (k, v) in fields {
                r.entry(k).or_insert(v);
            }
        }
        let mut line = Value::Object(r).to_string();
        line.push('\n');
        line
    }
}

/// The process's logger, on stdout.
pub fn logger() -> &'static Logger {
    LOGGER.get_or_init(|| Logger::new(Box::new(std::io::stdout())))
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

/// Sets the fields every later record carries, such as the function and
/// the replica slot. Returns false, changing nothing, once they are set.
pub fn context(fields: &[(&str, &str)]) -> bool {
    let set = fields.iter().filter(|(_, v)| !v.is_empty());
    let set = set.map(|(k, v)| ((*k).to_owned(), Value::from(*v)));
    logger().context.set(set.collect()).is_ok()
}

/// Writes `event` with `msg` and `fields`, a JSON object or null, through
/// the process's logger.
pub fn log(event: Event, msg: &str, fields: Value) {
    logger().log(event, msg, fields);
}

/// As [`log`], with a `count` of the times `event` came since its last
/// record, which `held` keeps.
pub fn log_counted(event: Event, msg: &str, fields: Value, held: &AtomicU64) {
    logger().log_counted(event, msg, fields, held);
}

/// Leaves `message` where Kubernetes reads a container's termination
/// message, `MFDK_TERMINATION_LOG` or its default, where `mfdk-preflight`
/// reads it too. Outside Kubernetes the file does not exist and none is
/// made; the log has the message.
pub fn terminated(message: &str) {
    let path = std::env::var_os("MFDK_TERMINATION_LOG");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path.unwrap_or_else(|| "/dev/termination-log".into()));
    let _ = file.and_then(|mut f| f.write_all(message.as_bytes()));
}

/// Writes an audit record through the process's logger.
pub fn audit(msg: &str, fields: Value) {
    logger().audit(msg, fields);
}

/// RFC 3339 in UTC with nanoseconds.
fn timestamp(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs();
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Days since 1970-01-01 to a civil date, after Howard Hinnant's
    // days_from_civil inverse.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:09}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_nanos()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<u8>>>);

    impl Write for Lines {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Lines {
        fn records(&self) -> Vec<Value> {
            let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
            text.lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }
    }

    #[test]
    fn a_record_is_one_json_line_with_its_event_and_context() {
        let lines = Lines::default();
        let l = Logger::new(Box::new(lines.clone()));
        let context = Map::from_iter([("replica".to_owned(), "1".into())]);
        l.context.set(context).unwrap();
        l.log(
            events::INPUT_MARGIN,
            "input a: margin 12000 us",
            serde_json::json!({"input": "a", "margin_ns": 12_000_000, "event": "x"}),
        );
        let r = &lines.records()[0];
        assert_eq!(r["event"], "input.margin", "a field never replaces it");
        assert_eq!(r["level"], "info");
        assert_eq!(r["kind"], "event");
        assert_eq!(r["msg"], "input a: margin 12000 us");
        assert_eq!(r["replica"], "1");
        assert_eq!(r["margin_ns"], 12_000_000);
        assert!(r["ts"].as_str().unwrap().ends_with('Z'));
    }

    // A record written before the context is set does not lose it.
    #[test]
    fn a_context_set_after_a_record_is_kept() {
        log(events::EXIT, "", Value::Null);
        assert!(context(&[("pod", "p-0"), ("slot", "")]));
        let held = Map::from_iter([("pod".to_owned(), "p-0".into())]);
        assert_eq!(logger().context.get(), Some(&held));
        assert!(!context(&[("pod", "p-1")]));
    }

    #[test]
    fn timestamps_are_rfc3339_in_utc() {
        let at = |s: u64, ns: u32| timestamp(UNIX_EPOCH + Duration::new(s, ns));
        assert_eq!(at(0, 0), "1970-01-01T00:00:00.000000000Z");
        assert_eq!(at(951_782_400, 7), "2000-02-29T00:00:00.000000007Z");
        assert_eq!(at(1_798_761_599, 0), "2026-12-31T23:59:59.000000000Z");
        assert_eq!(at(4_107_542_400, 0), "2100-03-01T00:00:00.000000000Z");
    }

    #[test]
    fn an_event_over_its_rate_limit_is_counted_not_written() {
        let lines = Lines::default();
        let l = Logger::new(Box::new(lines.clone()));
        let t0 = Instant::now();
        for _ in 0..15 {
            l.write("a", Level::Warn, "m", Value::Null, t0);
        }
        l.write("b", Level::Warn, "other event", Value::Null, t0);
        assert_eq!(lines.records().len(), 11);
        assert_eq!(l.suppressed().load(Ordering::Relaxed), 5);
        // One token a second.
        l.write(
            "a",
            Level::Warn,
            "m",
            Value::Null,
            t0 + Duration::from_millis(1500),
        );
        l.write(
            "a",
            Level::Warn,
            "m",
            Value::Null,
            t0 + Duration::from_millis(1600),
        );
        assert_eq!(lines.records().len(), 12);
        assert_eq!(l.suppressed().load(Ordering::Relaxed), 6);
    }

    // A record names how often its event came since the one before it, so
    // what the rate limit withholds is counted in the next.
    #[test]
    fn a_counted_event_names_what_it_stands_for() {
        let lines = Lines::default();
        let l = Logger::new(Box::new(lines.clone()));
        let held = AtomicU64::new(0);
        let log = || l.log_counted(events::NMOS_WRITE_REFUSED, "m", json!({}), &held);
        (0..500).for_each(|_| log());
        std::thread::sleep(Duration::from_millis(1100));
        log();
        let records = lines.records();
        assert!(records.len() < 20, "{}", records.len());
        assert_eq!(records[0]["count"], 1);
        assert!(records.last().unwrap()["count"].as_u64() > Some(1));
        let counts = records.iter().map(|r| r["count"].as_u64().unwrap());
        assert_eq!(counts.sum::<u64>(), 501);
    }

    // Every request an audit record covers has its record, however many
    // come at once.
    #[test]
    fn audit_records_are_not_rate_limited() {
        let lines = Lines::default();
        let l = Logger::new(Box::new(lines.clone()));
        for n in 0..2 * BURST {
            l.audit("command", json!({"n": n}));
        }
        let records = lines.records();
        assert_eq!(records.len(), 2 * BURST as usize);
        assert_eq!(
            (&records[0]["kind"], &records[0]["event"]),
            (&json!("audit"), &json!("audit"))
        );
        assert_eq!(l.suppressed().load(Ordering::Relaxed), 0);
    }

    #[test]
    fn an_rt_record_takes_the_declared_names() {
        let lines = Lines::default();
        let l = Logger::new(Box::new(lines.clone()));
        let events = vec![
            ("wrap".to_owned(), vec![]),
            (
                "jam".to_owned(),
                vec!["frames".to_owned(), "bits".to_owned()],
            ),
        ];
        let r = Record {
            event: 1,
            index: 42,
            len: 2,
            fields: [7, 9, 0, 0, 0],
        };
        l.record("tc", &events, &r);
        l.record("tc", &events, &Record { event: 9, ..r });
        let records = lines.records();
        assert_eq!(records.len(), 1, "an undeclared event is not written");
        assert_eq!(records[0]["event"], "tc.jam");
        assert_eq!(records[0]["index"], 42);
        assert_eq!(records[0]["frames"], 7);
        assert_eq!(records[0]["bits"], 9);
    }

    #[test]
    fn a_writer_that_fails_counts_the_line_dropped() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let l = Logger::new(Box::new(Broken));
        l.log(events::SIGNAL, "signal 15", Value::Null);
        assert_eq!(l.dropped().load(Ordering::Relaxed), 1);
        assert_eq!(l.audit_dropped().load(Ordering::Relaxed), 0);
        l.audit("command", Value::Null);
        assert_eq!(l.dropped().load(Ordering::Relaxed), 2);
        assert_eq!(l.audit_dropped().load(Ordering::Relaxed), 1);
    }

    #[test]
    fn the_list_names_each_event_once() {
        let mut ids: Vec<&str> = events::ALL.iter().map(|e| e.id).collect();
        ids.sort_unstable();
        let n = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), n);
        for id in ids {
            assert!(
                id.chars()
                    .all(|c| c.is_ascii_lowercase() || c == '.' || c == '_'),
                "{id}"
            );
        }
    }
}
