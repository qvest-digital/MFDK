//! The metric registry and its Prometheus text.
//!
//! Every framework series is in `schemas/metrics-schema.json`, which this
//! module reads at build time: a family takes its type, help and label
//! names from there, and registering one the schema does not hold, or
//! with other labels or a label value outside its set, panics. A
//! function's series join under `<function>_` and are not in the schema.
//!
//! Registration allocates and locks; writes to a [`Counter`], [`Gauge`]
//! or [`Histogram`] are relaxed atomics, which neither allocate nor lock,
//! so the tick thread writes them. [`Registry::render`] locks only the
//! family list, never a replica's state.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde::Deserialize;

/// `schemas/metrics-schema.json`.
pub const SCHEMA: &str = include_str!("../../../schemas/metrics-schema.json");

/// The bounds of a function's histogram: powers of 4 from 1 to 4^15.
pub const FUNCTION_BOUNDS: [f64; 16] = {
    let mut b = [0.0; 16];
    let mut i = 0;
    let mut v = 1.0;
    while i < 16 {
        b[i] = v;
        v *= 4.0;
        i += 1;
    }
    b
};

/// The most bounds a histogram has.
pub const MAX_BOUNDS: usize = 16;

/// The schema document.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Schema {
    pub format: String,
    pub label_sources: BTreeMap<String, String>,
    pub series: Vec<Spec>,
}

/// One series of the schema.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: Kind,
    pub unit: String,
    pub help: String,
    /// Each label: a closed set of values, or a source in `labelSources`.
    pub labels: serde_json::Map<String, serde_json::Value>,
    #[serde(default)]
    pub buckets: Vec<f64>,
    /// The profiles whose processes export it, and `witness`.
    pub profiles: Vec<String>,
    pub stability: String,
    pub since: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Counter,
    Gauge,
    Histogram,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Counter => "counter",
            Kind::Gauge => "gauge",
            Kind::Histogram => "histogram",
        }
    }
}

/// The schema, parsed once.
pub fn schema() -> &'static Schema {
    static PARSED: OnceLock<Schema> = OnceLock::new();
    PARSED.get_or_init(|| serde_json::from_str(SCHEMA).expect("metrics-schema.json parses"))
}

/// A counter: a count that only rises.
#[derive(Clone, Debug, Default)]
pub struct Counter(Arc<AtomicU64>);

impl Counter {
    pub fn inc(&self) {
        self.add(1);
    }

    pub fn add(&self, n: u64) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }

    /// Raises the count to `total`, a count kept elsewhere; never lowers it.
    pub fn raise(&self, total: u64) {
        self.0.fetch_max(total, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// A gauge: a value that goes up and down.
#[derive(Clone, Debug, Default)]
pub struct Gauge(Arc<AtomicU64>);

impl Gauge {
    pub fn set(&self, v: f64) {
        self.0.store(v.to_bits(), Ordering::Relaxed);
    }

    pub fn add(&self, v: f64) {
        add(&self.0, v);
    }

    pub fn get(&self) -> f64 {
        f64::from_bits(self.0.load(Ordering::Relaxed))
    }
}

/// Adds `v` to the float whose bits `to` holds.
fn add(to: &AtomicU64, v: f64) {
    let _ = to.try_update(Ordering::Relaxed, Ordering::Relaxed, |s| {
        Some((f64::from_bits(s) + v).to_bits())
    });
}

/// A histogram over at most [`MAX_BOUNDS`] bounds.
#[derive(Clone, Debug)]
pub struct Histogram(Arc<Buckets>);

#[derive(Debug)]
struct Buckets {
    bounds: Vec<f64>,
    /// One count per bound, then the count above the last.
    counts: Vec<AtomicU64>,
    sum: AtomicU64,
}

impl Histogram {
    fn new(bounds: &[f64]) -> Histogram {
        assert!(
            bounds.len() <= MAX_BOUNDS,
            "a histogram has at most 16 bounds"
        );
        assert!(bounds.is_sorted(), "a histogram's bounds rise");
        Histogram(Arc::new(Buckets {
            bounds: bounds.to_vec(),
            counts: (0..=bounds.len()).map(|_| AtomicU64::new(0)).collect(),
            sum: AtomicU64::new(0),
        }))
    }

    pub fn observe(&self, v: f64) {
        let b = &self.0;
        let at = b
            .bounds
            .iter()
            .position(|&le| v <= le)
            .unwrap_or(b.bounds.len());
        b.counts[at].fetch_add(1, Ordering::Relaxed);
        add(&b.sum, v);
    }

    /// The observations so far.
    pub fn count(&self) -> u64 {
        self.0
            .counts
            .iter()
            .map(|c| c.load(Ordering::Relaxed))
            .sum()
    }
}

#[derive(Debug)]
enum Cell {
    Counter(Counter, f64),
    Gauge(Gauge),
    Histogram(Histogram),
}

#[derive(Debug)]
struct Family {
    name: String,
    help: String,
    kind: Kind,
    series: Vec<(Vec<(String, String)>, Cell)>,
}

/// The series a process exports.
#[derive(Debug, Default)]
pub struct Registry {
    families: Mutex<Vec<Family>>,
}

impl Registry {
    pub fn new() -> Registry {
        Registry::default()
    }

    /// A counter of the schema's series `name` with `labels`.
    pub fn counter(&self, name: &str, labels: &[(&str, &str)]) -> Counter {
        let c = Counter::default();
        self.add(name, Kind::Counter, labels, Cell::Counter(c.clone(), 1.0));
        c
    }

    /// A counter that reads the count `source` keeps, times `scale`.
    pub fn counter_on(
        &self,
        name: &str,
        labels: &[(&str, &str)],
        source: Arc<AtomicU64>,
        scale: f64,
    ) -> Counter {
        let c = Counter(source);
        self.add(name, Kind::Counter, labels, Cell::Counter(c.clone(), scale));
        c
    }

    pub fn gauge(&self, name: &str, labels: &[(&str, &str)]) -> Gauge {
        let g = Gauge::default();
        self.add(name, Kind::Gauge, labels, Cell::Gauge(g.clone()));
        g
    }

    pub fn histogram(&self, name: &str, labels: &[(&str, &str)]) -> Histogram {
        self.histogram_scaled(name, labels, 1.0)
    }

    /// A histogram whose bounds are the schema's times `scale`: a ladder
    /// the schema gives in multiples of a period the process fixes.
    pub fn histogram_scaled(&self, name: &str, labels: &[(&str, &str)], scale: f64) -> Histogram {
        let bounds: Vec<f64> = spec(name).buckets.iter().map(|b| b * scale).collect();
        let h = Histogram::new(&bounds);
        self.add(name, Kind::Histogram, labels, Cell::Histogram(h.clone()));
        h
    }

    /// Replaces the series of the gauge `name` whose label and value is
    /// `of` by one of value 1 with `labels`, `of` among them, or by none:
    /// no scrape sees both.
    pub fn info(&self, name: &str, of: (&str, &str), labels: Option<&[(&str, &str)]>) {
        let mut families = self.families.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = families.iter_mut().find(|f| f.name == name) {
            f.series
                .retain(|(l, _)| !l.iter().any(|(k, v)| (k.as_str(), v.as_str()) == of));
        }
        if let Some(labels) = labels {
            let one = Gauge::default();
            one.set(1.0);
            Self::add_to(&mut families, name, Kind::Gauge, labels, Cell::Gauge(one));
        }
    }

    /// A gauge of value 1 for each value of the closed label `label` of
    /// `name`, all but the one [`OneOf::set`] names at 0.
    pub fn one_of(&self, name: &str, labels: &[(&str, &str)], label: &str) -> OneOf {
        let values = closed(spec(name), label);
        let gauges = values
            .iter()
            .map(|v| {
                let mut l = labels.to_vec();
                l.push((label, v));
                (v.clone(), self.gauge(name, &l))
            })
            .collect();
        OneOf(gauges)
    }

    /// A series the function declares, as `<function>_<name>` with each
    /// hyphen of the function's name an underscore; outside the schema,
    /// with no labels. `None` for a name Prometheus refuses or one taken.
    pub fn function(&self, function: &str, name: &str, kind: Kind) -> Option<Function> {
        let full = format!("{}_{name}", function.replace('-', "_"));
        let cell = match kind {
            Kind::Counter => Cell::Counter(Counter::default(), 1.0),
            Kind::Gauge => Cell::Gauge(Gauge::default()),
            Kind::Histogram => Cell::Histogram(Histogram::new(&FUNCTION_BOUNDS)),
        };
        let handle = match &cell {
            Cell::Counter(c, _) => Function::Counter(c.clone()),
            Cell::Gauge(g) => Function::Gauge(g.clone()),
            Cell::Histogram(h) => Function::Histogram(h.clone()),
        };
        let mut families = self.families.lock().unwrap_or_else(|e| e.into_inner());
        if !valid_name(&full) || families.iter().any(|f| f.name == full) {
            return None;
        }
        families.push(Family {
            name: full,
            help: "declared by the function".into(),
            kind,
            series: vec![(Vec::new(), cell)],
        });
        Some(handle)
    }

    fn add(&self, name: &str, kind: Kind, labels: &[(&str, &str)], cell: Cell) {
        let mut families = self.families.lock().unwrap_or_else(|e| e.into_inner());
        Self::add_to(&mut families, name, kind, labels, cell);
    }

    fn add_to(
        families: &mut Vec<Family>,
        name: &str,
        kind: Kind,
        labels: &[(&str, &str)],
        cell: Cell,
    ) {
        let spec = spec(name);
        assert_eq!(spec.kind, kind, "{name} is a {}", spec.kind.name());
        let mut names: Vec<&str> = labels.iter().map(|(n, _)| *n).collect();
        names.sort_unstable();
        let mut declared: Vec<&str> = spec.labels.keys().map(String::as_str).collect();
        declared.sort_unstable();
        assert_eq!(names, declared, "{name}'s labels");
        for (label, value) in labels {
            match &spec.labels[*label] {
                serde_json::Value::Array(set) => assert!(
                    set.iter().any(|v| v == value),
                    "{name}: {label}={value:?} is not in its set"
                ),
                serde_json::Value::String(source) if source == "info" => {}
                _ => assert!(!value.is_empty(), "{name}: {label} is empty"),
            }
        }
        let labels = labels
            .iter()
            .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
            .collect();
        let at = match families.iter().position(|f| f.name == name) {
            Some(at) => at,
            None => {
                families.push(Family {
                    name: name.to_owned(),
                    help: spec.help.clone(),
                    kind,
                    series: Vec::new(),
                });
                families.len() - 1
            }
        };
        let family = &mut families[at];
        assert!(
            family.series.iter().all(|(l, _)| *l != labels),
            "{name}: a series registered twice"
        );
        family.series.push((labels, cell));
    }

    /// The Prometheus text exposition format, version 0.0.4.
    pub fn render(&self) -> String {
        let families = self.families.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = String::new();
        for f in families.iter() {
            let _ = writeln!(out, "# HELP {} {}", f.name, escape(&f.help, false));
            let _ = writeln!(out, "# TYPE {} {}", f.name, f.kind.name());
            for (labels, cell) in &f.series {
                match cell {
                    Cell::Counter(c, scale) => {
                        line(&mut out, &f.name, labels, None, c.get() as f64 * scale);
                    }
                    Cell::Gauge(g) => line(&mut out, &f.name, labels, None, g.get()),
                    Cell::Histogram(h) => {
                        let b = &h.0;
                        let mut total = 0;
                        let bucket = format!("{}_bucket", f.name);
                        for (i, count) in b.counts.iter().enumerate() {
                            total += count.load(Ordering::Relaxed);
                            let le = b.bounds.get(i).map_or("+Inf".into(), |v| number(*v));
                            line(&mut out, &bucket, labels, Some(&le), total as f64);
                        }
                        let sum = f64::from_bits(b.sum.load(Ordering::Relaxed));
                        line(&mut out, &format!("{}_sum", f.name), labels, None, sum);
                        let count = format!("{}_count", f.name);
                        line(&mut out, &count, labels, None, total as f64);
                    }
                }
            }
        }
        out
    }
}

/// A function's series.
#[derive(Clone, Debug)]
pub enum Function {
    Counter(Counter),
    Gauge(Gauge),
    Histogram(Histogram),
}

/// One gauge per value of a closed label, one of them 1.
#[derive(Clone, Debug)]
pub struct OneOf(Vec<(String, Gauge)>);

impl OneOf {
    /// Sets the gauge of `value` to 1 and every other to 0.
    pub fn set(&self, value: &str) {
        assert!(
            self.0.iter().any(|(v, _)| v == value),
            "{value:?} is not in the set"
        );
        for (v, g) in &self.0 {
            g.set(if v == value { 1.0 } else { 0.0 });
        }
    }

    /// The value whose gauge is 1.
    pub fn get(&self) -> Option<&str> {
        self.0
            .iter()
            .find(|(_, g)| g.get() == 1.0)
            .map(|(v, _)| v.as_str())
    }
}

/// The schema's series `name`.
pub fn spec(name: &str) -> &'static Spec {
    schema()
        .series
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("{name} is not in metrics-schema.json"))
}

/// The values of `spec`'s closed label `label`.
pub fn closed(spec: &Spec, label: &str) -> Vec<String> {
    match &spec.labels.get(label) {
        Some(serde_json::Value::Array(set)) => set
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        _ => panic!("{}: {label} is not a closed label", spec.name),
    }
}

/// A metric name Prometheus accepts.
pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == ':')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
}

fn line(out: &mut String, name: &str, labels: &[(String, String)], le: Option<&str>, v: f64) {
    out.push_str(name);
    if !labels.is_empty() || le.is_some() {
        out.push('{');
        let le = le.map(|le| ("le", le));
        let all = labels
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .chain(le);
        for (i, (n, v)) in all.enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{n}=\"{}\"", escape(v, true));
        }
        out.push('}');
    }
    let _ = writeln!(out, " {}", number(v));
}

/// A sample value: an integer without a fraction, `+Inf`, `-Inf` or
/// `NaN` as Prometheus spells them.
fn number(v: f64) -> String {
    match v {
        v if v.is_nan() => "NaN".into(),
        f64::INFINITY => "+Inf".into(),
        f64::NEG_INFINITY => "-Inf".into(),
        v => format!("{v}"),
    }
}

/// Escapes a backslash and a line feed, and in a label value a double
/// quote.
fn escape(s: &str, quote: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '"' if quote => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // A function's name is a DNS label, but Prometheus refuses a hyphen
    // in a series name: the hyphen becomes an underscore.
    #[test]
    fn a_hyphenated_function_exports_its_series() {
        let r = Registry::new();
        let Some(Function::Counter(c)) = r.function("frame-sync", "frames_total", Kind::Counter)
        else {
            panic!("frame-sync_frames_total did not register");
        };
        c.inc();
        assert!(
            r.render().contains("\nframe_sync_frames_total 1\n"),
            "{}",
            r.render()
        );
    }

    #[global_allocator]
    static ALLOC: mfdk_rt::gate::Counting = mfdk_rt::gate::Counting;

    #[test]
    fn the_schema_is_well_formed() {
        let s = schema();
        assert_eq!(s.format, "mfdk-metrics/v1");
        let mut names = std::collections::BTreeSet::new();
        for spec in &s.series {
            assert!(names.insert(&spec.name), "{} twice", spec.name);
            assert!(spec.name.starts_with("mfdk_"), "{}", spec.name);
            assert!(valid_name(&spec.name), "{}", spec.name);
            assert!(!spec.help.is_empty(), "{}", spec.name);
            assert!(matches!(spec.stability.as_str(), "stable" | "experimental"));
            match spec.kind {
                Kind::Counter => assert!(spec.name.ends_with("_total"), "{}", spec.name),
                Kind::Histogram => {
                    assert!(!spec.buckets.is_empty() && spec.buckets.len() <= MAX_BOUNDS);
                    assert!(spec.buckets.is_sorted(), "{}", spec.name);
                }
                Kind::Gauge => assert!(!spec.name.ends_with("_total"), "{}", spec.name),
            }
            if spec.kind != Kind::Histogram {
                assert!(spec.buckets.is_empty(), "{}", spec.name);
            }
            let unit = match spec.unit.as_str() {
                "" => None,
                u => Some(u),
            };
            if let Some(u) = unit {
                assert!(
                    spec.name.contains(&format!("_{u}")),
                    "{} lacks its unit {u}",
                    spec.name
                );
            }
            for p in &spec.profiles {
                assert!(
                    ["singleton", "lockstep", "2w", "witness"].contains(&p.as_str()),
                    "{}: {p}",
                    spec.name
                );
            }
            for (label, values) in &spec.labels {
                assert!(valid_name(label) && label != "le", "{}: {label}", spec.name);
                match values {
                    serde_json::Value::Array(set) => assert!(!set.is_empty()),
                    serde_json::Value::String(source) => {
                        assert!(s.label_sources.contains_key(source), "{source}");
                        if source == "info" {
                            assert!(spec.name.ends_with("_info"), "{}", spec.name);
                        }
                    }
                    v => panic!("{}: {label} is {v}", spec.name),
                }
            }
        }
    }

    #[test]
    fn a_registry_renders_the_text_format() {
        let r = Registry::new();
        let c = r.counter("mfdk_tick_total", &[("output", "out")]);
        c.add(3);
        let g = r.gauge("mfdk_clock_guard_seconds", &[]);
        g.set(0.006);
        let h = r.histogram("mfdk_input_lateness_ratio", &[("input", "in")]);
        h.observe(0.07);
        h.observe(9.0);
        let s = r.one_of("mfdk_replica_role", &[], "role");
        s.set("follower");
        let text = r.render();
        assert!(
            text.contains("# TYPE mfdk_tick_total counter\nmfdk_tick_total{output=\"out\"} 3\n")
        );
        assert!(text.contains("mfdk_clock_guard_seconds 0.006\n"));
        assert!(text.contains("mfdk_input_lateness_ratio_bucket{input=\"in\",le=\"0.05\"} 0\n"));
        assert!(text.contains("mfdk_input_lateness_ratio_bucket{input=\"in\",le=\"0.1\"} 1\n"));
        assert!(text.contains("mfdk_input_lateness_ratio_bucket{input=\"in\",le=\"+Inf\"} 2\n"));
        assert!(text.contains("mfdk_input_lateness_ratio_sum{input=\"in\"} 9.07\n"));
        assert!(text.contains("mfdk_input_lateness_ratio_count{input=\"in\"} 2\n"));
        assert!(text.contains("mfdk_replica_role{role=\"follower\"} 1\n"));
        assert!(text.contains("mfdk_replica_role{role=\"leader\"} 0\n"));
        assert_eq!(s.get(), Some("follower"));
    }

    // A port that reads another flow keeps one series, one that reads none
    // has none, and the other ports keep theirs.
    #[test]
    fn an_info_replaces_the_series_of_its_port() {
        let r = Registry::new();
        let reads = |input: &str, flow: Option<&str>| {
            let of = ("input", input);
            let labels = flow.map(|flow| [of, ("flow_id", flow), ("domain", "d")]);
            let labels = labels.as_ref().map(|l| l.as_slice());
            r.info("mfdk_input_info", of, labels);
            let page = r.render();
            let lines = page.lines().filter(|l| !l.starts_with('#'));
            lines.map(str::to_owned).collect::<Vec<_>>()
        };
        let line = |input: &str, flow: &str| {
            format!("mfdk_input_info{{input=\"{input}\",flow_id=\"{flow}\",domain=\"d\"}} 1")
        };
        reads("a", Some("one"));
        assert_eq!(
            reads("b", Some("one")),
            [line("a", "one"), line("b", "one")]
        );
        assert_eq!(
            reads("a", Some("two")),
            [line("b", "one"), line("a", "two")]
        );
        assert_eq!(reads("a", None), [line("b", "one")]);
    }

    #[test]
    fn a_counter_on_a_source_reads_it_scaled() {
        let r = Registry::new();
        let usec = Arc::new(AtomicU64::new(2_500_000));
        r.counter_on(
            "mfdk_process_cpu_throttled_seconds_total",
            &[],
            usec.clone(),
            1e-6,
        );
        usec.fetch_add(500_000, Ordering::Relaxed);
        assert!(
            r.render()
                .contains("mfdk_process_cpu_throttled_seconds_total 3\n")
        );
    }

    #[test]
    fn label_values_are_escaped() {
        let r = Registry::new();
        r.gauge(
            "mfdk_build_info",
            &[
                ("mfdk_version", "a\"b\\c\nd"),
                ("compute_version", "1"),
                ("compat_key", ""),
                ("domain_runtime", ""),
                ("libmxl_sha256", ""),
            ],
        );
        assert!(r.render().contains("mfdk_version=\"a\\\"b\\\\c\\nd\""));
    }

    #[test]
    #[should_panic(expected = "is not in metrics-schema.json")]
    fn a_series_outside_the_schema_is_refused() {
        Registry::new().counter("mfdk_nothing_total", &[]);
    }

    #[test]
    #[should_panic(expected = "labels")]
    fn other_labels_are_refused() {
        Registry::new().counter("mfdk_tick_total", &[("input", "x")]);
    }

    #[test]
    #[should_panic(expected = "is not in its set")]
    fn a_value_outside_a_closed_set_is_refused() {
        Registry::new().counter(
            "mfdk_output_ticks_total",
            &[("output", "o"), ("outcome", "lost")],
        );
    }

    #[test]
    #[should_panic(expected = "is a gauge")]
    fn another_type_is_refused() {
        Registry::new().counter("mfdk_replica_term", &[]);
    }

    #[test]
    fn a_function_series_joins_under_its_name() {
        let r = Registry::new();
        let Some(Function::Histogram(h)) = r.function("tc", "load", Kind::Histogram) else {
            panic!("a histogram");
        };
        h.observe(5.0);
        assert!(r.function("tc", "load", Kind::Counter).is_none(), "twice");
        assert!(
            r.function("tc", "X.y", Kind::Counter).is_none(),
            "not a name"
        );
        let text = r.render();
        assert!(text.contains("# HELP tc_load declared by the function\n"));
        assert!(text.contains("tc_load_bucket{le=\"4\"} 0\ntc_load_bucket{le=\"16\"} 1\n"));
        assert!(text.contains("tc_load_bucket{le=\"1073741824\"} 1\n"));
    }

    #[test]
    fn writes_neither_allocate_nor_lock() {
        let r = Registry::new();
        let c = r.counter("mfdk_tick_total", &[("output", "o")]);
        let g = r.gauge("mfdk_clock_guard_seconds", &[]);
        let h = r.histogram("mfdk_input_lateness_ratio", &[("input", "i")]);
        let ((), n) = mfdk_rt::gate::rt(|| {
            for i in 0..1000 {
                c.inc();
                g.set(f64::from(i));
                h.observe(f64::from(i) / 100.0);
            }
        });
        assert_eq!(n, 0);
        assert_eq!(c.get(), 1000);
        assert_eq!(h.count(), 1000);
    }
}
