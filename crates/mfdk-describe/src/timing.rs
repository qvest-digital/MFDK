//! The MFDK's parameter group `timing`, derived from a descriptor as the
//! mode keys `redundancy` are from its profile: the keys an instance sets
//! the timing of its ports with.
//!
//! ```text
//! timing                 where                      change    default
//!   raiseMs              a component with outputs   breaking  1
//!   aheadMs              a domain declaring ahead   breaking  0
//!   inputs.<entry>       each input or family
//!     offset             content offset, grains     breaking  offset.initial
//!     floorMs            margin floor, ms           roll      margin.floorMs, else none
//! ```
//!
//! A family takes one entry, named by the family, for every member. The
//! config hash takes the `breaking` keys, each only off its baseline
//! ([`hashed`]): each moves the write lateness or the earliest commit an
//! output publishes at its starting values.
//!
//! [`Latency`] derives a domain's command latency from its declaration,
//! which the descriptor test prints.

use mfdk_time::{COMMIT_NS, Rate, hold, starting_window};
use serde_json::{Map, Value};

use crate::codec;
use crate::declare::Rational;
use crate::vocab::{Field, IntKind, Type};

/// The group's name among an instance's parameters.
pub const GROUP: &str = "timing";

/// The raise allowance `raiseMs` an instance leaves out, in ms.
pub const RAISE_MS: u32 = 1;

/// The group of a descriptor's component, `None` for one without inputs,
/// outputs or a domain declaring `ahead`.
///
/// ```
/// use mfdk_describe::timing::group;
/// use serde_json::json;
///
/// let descriptor = json!({"components": [{
///     "domains": {"tick": {"ahead": {"maxMs": 40}}},
///     "inputs": [{"name": "in", "offset": {"initial": 2}, "margin": "auto"}],
///     "outputs": [{"name": "out"}],
/// }]});
/// let group = group(&descriptor).unwrap();
/// assert_eq!(
///     group.default,
///     Some(json!({
///         "raiseMs": 1,
///         "aheadMs": 0,
///         "inputs": {"in": {"offset": 2, "floorMs": null}},
///     }))
/// );
/// ```
pub fn group(descriptor: &Value) -> Option<Field> {
    let component = &descriptor["components"][0];
    let mut fields = Vec::new();
    if component["outputs"]
        .as_array()
        .is_some_and(|o| !o.is_empty())
    {
        fields.push(
            Field::new("raiseMs", Type::int(IntKind::U32))
                .with_default(RAISE_MS.into())
                .with_doc(
                    "The raise allowance Y in ms: how far a raise of the margin or the \
                     contact window may take an output's write lateness past its starting \
                     value, which its member flows publish as W_0 + Y. 0 allows no raise.",
                ),
        );
    }
    if let Some(max) = ahead_max_ms(descriptor) {
        let max = i64::try_from(max).unwrap_or(i64::MAX);
        fields.push(
            Field::new("aheadMs", Type::int_in(IntKind::U32, 0..=max))
                .with_default(0.into())
                .with_doc(
                    "How far ahead of the clock the domain writes, in ms, at most its \
                     declared ahead.maxMs. An immediate command takes effect this much \
                     later on the timeline.",
                ),
        );
    }
    let inputs: Vec<Field> = component["inputs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(input)
        .collect();
    if !inputs.is_empty() {
        fields.push(struct_field(
            "inputs",
            inputs,
            "Per declared input, by its name, or per family, by the family's name, \
             applying to every member of it.",
        ));
    }
    (!fields.is_empty())
        .then(|| struct_field(GROUP, fields, "The MFDK's timing keys of the instance."))
}

/// The keys of a declared input or family: its content offset and margin
/// floor, defaulting to the declared ones.
fn input(entry: &Value) -> Field {
    let floor = entry["margin"]["floorMs"]
        .as_u64()
        .map_or(Value::Null, Value::from);
    let fields = vec![
        Field::new("offset", Type::int(IntKind::U64))
            .with_default(entry["offset"]["initial"].as_u64().unwrap_or(0).into())
            .with_doc("The content offset in input grains, at least 0."),
        Field::new(
            "floorMs",
            Type::Option {
                item: Box::new(Type::int(IntKind::U32)),
            },
        )
        .with_default(floor)
        .with_doc("The margin floor in ms for a flow without a lateness tag; none: the default."),
    ];
    let name = entry["name"].as_str().unwrap_or_default();
    struct_field(name, fields, "")
}

/// A struct field defaulting to its fields' defaults.
fn struct_field(name: &str, fields: Vec<Field>, doc: &str) -> Field {
    let default: Map<String, Value> = fields
        .iter()
        .map(|f| (f.name.clone(), f.default.clone().unwrap_or(Value::Null)))
        .collect();
    let field = Field::new(name, Type::Struct { fields }).with_default(Value::Object(default));
    if doc.is_empty() {
        field
    } else {
        field.with_doc(doc)
    }
}

/// The declared `ahead.maxMs` of the component's domain, if any.
pub fn ahead_max_ms(descriptor: &Value) -> Option<u64> {
    let domains = descriptor["components"][0]["domains"].as_object()?;
    // A component has one clock domain: describe and the schema refuse
    // any other count.
    let [domain] = domains.values().collect::<Vec<_>>()[..] else {
        return None;
    };
    domain["ahead"]["maxMs"].as_u64()
}

/// The configured group, `null` where none is set, checked
/// against the group of `descriptor` and with every key present. A
/// descriptor without a group takes none: `null`.
pub fn resolve(descriptor: &Value, configured: &Value) -> Result<Value, codec::Error> {
    codec::resolve(group(descriptor).map(|g| g.ty), configured)
}

/// What the config hash takes of the resolved `timing`: each breaking key,
/// only where it differs from its baseline (`raiseMs` 1, `aheadMs` 0, each
/// offset 0), so timing configured at the baseline hashes as none. The
/// declared `ahead.maxMs` is left out: it only bounds `aheadMs`, the
/// write-ahead a process runs at, so a domain that newly declares `ahead`,
/// configured at 0, keeps its hash. An offset is compared with 0, not
/// with its declared default, so a changed declared offset moves the hash.
/// `None` when nothing differs.
pub fn hashed(timing: &Value) -> Option<Value> {
    let mut hashed = Map::new();
    if timing["raiseMs"]
        .as_u64()
        .is_some_and(|ms| ms != u64::from(RAISE_MS))
    {
        hashed.insert("raiseMs".into(), timing["raiseMs"].clone());
    }
    if timing["aheadMs"].as_u64().is_some_and(|ms| ms != 0) {
        hashed.insert("aheadMs".into(), timing["aheadMs"].clone());
    }
    let offsets: Map<String, Value> = timing["inputs"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, keys)| keys["offset"].as_u64().is_some_and(|d| d != 0))
        .map(|(name, keys)| (name.clone(), keys["offset"].clone()))
        .collect();
    if !offsets.is_empty() {
        hashed.insert("offsets".into(), offsets.into());
    }
    (!hashed.is_empty()).then_some(Value::Object(hashed))
}

/// What a margin floor keeps past an arrival, in ns.
const ARRIVAL_NS: u64 = 2_000_000;
/// The skew budget of every output merged in order, in ns: the chart gives
/// it to the merge, and it leaves room for `D + w + 2g + J_w`, how far
/// apart two engines may commit one tick.
pub const SKEW_NS: u64 = 40_000_000;
/// How long the merge waits for a late member at that budget, half of it,
/// in ns. A margin floor behind the output counts it.
pub const ORDERED_NS: u64 = SKEW_NS / 2;

/// How long before it is due a singleton reduces a tick at the latest: one
/// tick at 50p for `reduce`, `derive` and a late wake-up. Nothing in it
/// waits for a disk.
pub const SINGLETON_LEAD_NS: u64 = 20_000_000;

/// The figures of a clock domain that its command latency follows from, at
/// one rate and block, in ns.
///
/// ```
/// use mfdk_describe::declare::Rational;
/// use mfdk_describe::timing::Latency;
///
/// // 50/1 video at the 10 ms bound of compute, reading a flow merged by
/// // first arrival: the lead c + w + 2g + M is 55.2 ms.
/// let video = Latency {
///     rate: Rational::new(50, 1),
///     block: 1,
///     depth: 1,
///     compute: 10_000_000,
///     guard: 6_000_000,
///     discrete: true,
/// };
/// let margin = video.upstream_margin(false);
/// assert_eq!(margin, 33_200_000);
/// assert_eq!(video.press_to_commit(margin, true), 85_200_000);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Latency {
    pub rate: Rational,
    pub block: u64,
    pub depth: u8,
    /// C: the declared compute at `block`.
    pub compute: u64,
    /// The clock guard g.
    pub guard: u64,
    /// The domain has a video, data or event output.
    pub discrete: bool,
}

impl Latency {
    /// `n` periods of the rate, rounded up.
    fn periods(&self, n: u64) -> u64 {
        let ns = u128::from(n) * 1_000_000_000 * u128::from(self.rate.denominator.unsigned_abs());
        let ns = ns.div_ceil(u128::from(self.rate.numerator.unsigned_abs()));
        u64::try_from(ns).unwrap_or(u64::MAX)
    }

    /// The contact window w a set starts with.
    fn window(&self) -> u64 {
        starting_window(self.periods(self.block), !self.discrete)
    }

    /// The compute allowance K, `(depth - 1) tau`.
    fn allowance(&self) -> u64 {
        self.periods(self.block.saturating_mul(u64::from(self.depth.max(1) - 1)))
    }

    /// The margin floor of an input at content offset 0 read from a
    /// replicated generator on another node, with this domain's rate,
    /// block and depth, a margin of 2 ms and the default raise allowance:
    /// `W_U + 2g + J_w + 2 ms`, plus [`ORDERED_NS`] for an `ordered` merge, where
    /// `W_U = Y + M_U + K + D + w`.
    pub fn upstream_margin(&self, ordered: bool) -> u64 {
        let window = self.window();
        let hold = hold(self.periods(self.block), window, !self.discrete);
        let raise = u64::from(RAISE_MS) * 1_000_000;
        let lateness = (raise + ARRIVAL_NS + hold + window).saturating_add(self.allowance());
        let tolerance = if ordered { ORDERED_NS } else { 0 };
        lateness.saturating_add(2 * self.guard + WRITE_JITTER_NS + ARRIVAL_NS + tolerance)
    }

    /// From the leader accepting an immediate command to the commit of the
    /// first tick carrying it, at margin `margin`: `L + tau + K + C`, L
    /// being `c + w + 2g + M`. A singleton has no w and no
    /// g, and reduces a tick [`SINGLETON_LEAD_NS`] before it is due at the
    /// latest, so `M + tau` counts at least that. Up to one tick of grid
    /// alignment, and the build lead of a command that has one, come on
    /// top.
    pub fn press_to_commit(&self, margin: u64, replicated: bool) -> u64 {
        let due = margin.saturating_add(self.periods(self.block));
        let due = match replicated {
            true => due.saturating_add(self.window() + 2 * self.guard),
            false => due.max(SINGLETON_LEAD_NS),
        };
        due.saturating_add(COMMIT_NS)
            .saturating_add(self.allowance())
            .saturating_add(self.compute)
    }
}

/// The derived press-to-commit of `domain` of `descriptor`, a line for
/// each rate and extreme block in `at` and each kind of mode the profile
/// offers. The margin is 0 without inputs, else the largest
/// [`Latency::upstream_margin`] less the input's content offset, counted
/// at the domain's rate: one figure for upstreams merged by first arrival
/// and one for ordered ones.
pub(crate) fn press_to_commit(
    descriptor: &Value,
    domain: &str,
    discrete: bool,
    at: impl Iterator<Item = (Rational, u64, u64)>,
) -> Vec<String> {
    let component = &descriptor["components"][0];
    let guard = guard(descriptor);
    let depth = component["domains"][domain]["depth"].as_u64().unwrap_or(1) as u8;
    let modes = component["profile"]["values"].as_array();
    let offers = |singleton: bool| {
        (modes.into_iter().flatten()).any(|mode| (mode == "singleton") == singleton)
    };
    let ms = |ns: u64| ns as f64 / 1e6;
    let mut lines = Vec::new();
    for (rate, block, compute) in at {
        let latency = Latency {
            rate,
            block,
            depth,
            compute,
            guard,
            discrete,
        };
        let offset = (component["inputs"].as_array().into_iter().flatten())
            .map(|input| input["offset"]["initial"].as_u64().unwrap_or(0))
            .min();
        let margin = |ordered: bool, offset: u64| {
            (latency.upstream_margin(ordered)).saturating_sub(latency.periods(offset))
        };
        for (mode, replicated) in [("singleton", false), ("replicated", true)] {
            if !offers(!replicated) {
                continue;
            }
            let figure = |margin| ms(latency.press_to_commit(margin, replicated));
            let figures = match offset {
                None => format!("{:.1} ms, no inputs", figure(0)),
                Some(offset) => {
                    let (first, ordered) = (margin(false, offset), margin(true, offset));
                    format!(
                        "{:.1} ms after a first-arrival upstream (margin {:.1} ms), \
                         {:.1} ms after an ordered one (margin {:.1} ms)",
                        figure(first),
                        ms(first),
                        figure(ordered),
                        ms(ordered),
                    )
                }
            };
            lines.push(format!(
                "press-to-commit of domain {domain} at {}/{}, block {block}, {mode}: {figures}",
                rate.numerator, rate.denominator,
            ));
        }
    }
    lines
}

/// libmxl's history duration where a domain's options set none, in ns.
pub const DEFAULT_HISTORY_NS: u64 = 200_000_000;
/// The clock guard g a descriptor declares by default, in ns.
pub const GUARD_NS: u64 = 6_000_000;
/// The writer jitter `J_w`, in ns.
pub const WRITE_JITTER_NS: u64 = 200_000;
/// The least wall-clock time the catch-up budget covers, in ns.
const CATCH_UP_FLOOR_NS: u64 = 10_000_000;

/// The clock guard g the descriptor declares, in ns, [`GUARD_NS`] where it
/// declares none.
pub fn guard(descriptor: &Value) -> u64 {
    descriptor["clock"]["guardMs"]
        .as_u64()
        .map_or(GUARD_NS, |ms| ms * 1_000_000)
}

/// The timing of the reference reader whose fit test bounds how far ahead
/// a domain may write, in ns.
#[derive(Debug, Clone, Copy)]
pub struct Reader {
    /// The tick period.
    pub tau: u64,
    /// The contact window w.
    pub w: u64,
    /// The clock guard g.
    pub g: u64,
    /// The writer jitter `J_w`.
    pub jitter: u64,
    /// The catch-up budget.
    pub catch_up: u64,
    /// The domain is continuous, audio.
    pub continuous: bool,
}

/// The most a domain may write ahead of the clock on an output whose
/// readable history is `history` ns: what the fit test of `reader` leaves,
/// `H - max(2 tau, 12 ms) - D - catch-up - x - 50 ms`, at least 0, with D
/// its [`hold`] and x `2g + jitter`.
pub fn ring_bound(history: u64, reader: Reader) -> u64 {
    history.saturating_sub(reader.need())
}

impl Reader {
    /// The readable history the reader takes.
    fn need(&self) -> u64 {
        const MS: u64 = 1_000_000;
        let d = hold(self.tau, self.w, self.continuous);
        let x = self.g.saturating_mul(2).saturating_add(self.jitter);
        [d, self.catch_up, x, 50 * MS]
            .into_iter()
            .fold(self.tau.saturating_mul(2).max(12 * MS), u64::saturating_add)
    }
}

/// How many ticks a domain at `rate` with `block` indices per tick may run
/// behind before it is beyond its catch-up budget: two for a continuous
/// domain, audio, one for a discrete one, video and data, and either as
/// many as cover 10 ms where that is more. `None` on overflow.
pub fn catch_up_budget(rate: Rate, block: u64, continuous: bool) -> Option<u64> {
    let ticks = CATCH_UP_FLOOR_NS.div_ceil(tick_ns(rate, block)?);
    Some(ticks.max(if continuous { 2 } else { 1 }))
}

/// The period of a tick of `block` indices at `rate`, rounded up to a whole
/// nanosecond.
pub fn tick_ns(rate: Rate, block: u64) -> Option<u64> {
    let n = u128::from(rate.numerator().unsigned_abs());
    let ns = u128::from(block)
        .checked_mul(1_000_000_000)?
        .checked_mul(u128::from(rate.denominator().unsigned_abs()))?;
    u64::try_from(ns.div_ceil(n)).ok()
}

/// `<seconds>:<nanoseconds>` since the TAI epoch, or a duration, as ns, if
/// it is one and fits.
pub fn parse_time(s: &str) -> Option<u64> {
    let (secs, nanos) = s.split_once(':')?;
    let digits =
        |p: &str, most| (1..=most).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit());
    // The log and the state keep the text: no more digits than a value has.
    if !digits(secs, 20) || !digits(nanos, 9) {
        return None;
    }
    let nanos: u64 = nanos.parse().ok().filter(|n| *n < 1_000_000_000)?;
    secs.parse::<u64>()
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(nanos)
}

/// The history the flows of a domain need at one rate and block.
///
/// ```
/// use mfdk_describe::declare::Rational;
/// use mfdk_describe::timing::{DEFAULT_HISTORY_NS, GUARD_NS, History};
///
/// // 25/1 video: libmxl's 200 ms are too short for a reader, and written
/// // 40 ms ahead a flow needs 7 grains.
/// let video = History::new(Rational::new(25, 1), 1, false, true, GUARD_NS).unwrap();
/// assert_eq!(video.ahead(DEFAULT_HISTORY_NS), 0);
/// assert_eq!(video.duration(0), 240_000_000);
/// assert_eq!(video.duration(40_000_000), 280_000_000);
/// ```
#[derive(Debug, Clone, Copy)]
pub struct History {
    rate: Rate,
    grains: bool,
    /// The readable history a reference reader takes, in ns.
    need: u64,
}

impl History {
    /// For a domain at `rate` and `block` with clock guard `guard`:
    /// `audio` where it has an audio output, `grains` where it has a video
    /// or data output. `None` for a rate or block off the timeline.
    pub fn new(
        rate: Rational,
        block: u64,
        audio: bool,
        grains: bool,
        guard: u64,
    ) -> Option<History> {
        let rate = Rate::new(rate.numerator, rate.denominator)?;
        let tau = tick_ns(rate, block)?;
        let catch_up = catch_up_budget(rate, block, audio)?.checked_mul(tau)?;
        let reader = Reader {
            tau,
            w: starting_window(tau, audio),
            g: guard,
            jitter: WRITE_JITTER_NS,
            catch_up,
            continuous: audio,
        };
        let need = reader.need();
        Some(History { rate, grains, need })
    }

    /// The most the domain may write ahead, in ns, where the MXL domain
    /// keeps `duration` ns. libmxl rounds a ring down to whole indices; of
    /// a ring of grains all but one are readable, of samples it allocates
    /// twice the duration and half are.
    pub fn ahead(&self, duration: u64) -> u64 {
        let (n, d) = self.terms();
        let count = u128::from(duration) * n / (1_000_000_000 * d);
        let readable = count.saturating_sub(u128::from(self.grains));
        let ns = u64::try_from(readable * 1_000_000_000 * d / n).unwrap_or(u64::MAX);
        ns.saturating_sub(self.need)
    }

    /// The least history duration of the MXL domain, in ns, at which the
    /// domain may write `ahead` ns ahead of the clock.
    pub fn duration(&self, ahead: u64) -> u64 {
        let (n, d) = self.terms();
        let readable = u128::from(self.need) + u128::from(ahead);
        let count = (readable * n).div_ceil(1_000_000_000 * d) + u128::from(self.grains);
        u64::try_from((count * 1_000_000_000 * d).div_ceil(n)).unwrap_or(u64::MAX)
    }

    fn terms(&self) -> (u128, u128) {
        let term = |v: i64| u128::from(v.unsigned_abs());
        (term(self.rate.numerator()), term(self.rate.denominator()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn descriptor(outputs: bool, ahead: bool) -> Value {
        let mut d = json!({"components": [{
            "domains": {"tick": {"depth": 1}},
            "inputs": [
                {"name": "a", "offset": {"initial": 0}, "margin": "auto"},
                {"name": "mics", "namePattern": "^mic-[0-9]$",
                 "offset": {"initial": 3}, "margin": {"floorMs": 20}},
            ],
            "outputs": [],
        }]});
        if outputs {
            d["components"][0]["outputs"] = json!([{"name": "out"}]);
        }
        if ahead {
            d["components"][0]["domains"]["tick"]["ahead"] = json!({"maxMs": 40});
        }
        d
    }

    fn keys(d: &Value) -> Vec<String> {
        let Some(Field {
            ty: Type::Struct { fields },
            ..
        }) = group(d)
        else {
            return Vec::new();
        };
        fields.into_iter().map(|f| f.name).collect()
    }

    // raiseMs only where an output publishes a write lateness, aheadMs only
    // where the domain may write ahead.
    #[test]
    fn a_key_is_offered_only_where_the_component_has_what_it_sets() {
        assert_eq!(keys(&descriptor(false, false)), ["inputs"]);
        assert_eq!(keys(&descriptor(true, false)), ["raiseMs", "inputs"]);
        assert_eq!(
            keys(&descriptor(true, true)),
            ["raiseMs", "aheadMs", "inputs"]
        );
        // aheadMs within the declared maximum of 40 ms only.
        let ahead = descriptor(true, true);
        assert!(resolve(&ahead, &json!({"aheadMs": 40})).is_ok());
        assert!(resolve(&ahead, &json!({"aheadMs": 41})).is_err());
        let none = json!({"components": [{"domains": {"tick": {}}, "inputs": [], "outputs": []}]});
        assert_eq!(group(&none), None);
    }

    // A family's members take its one entry; each default is the declared
    // value.
    #[test]
    fn each_input_entry_defaults_to_its_declared_offset_and_floor() {
        let resolved = resolve(&descriptor(true, false), &Value::Null).unwrap();
        assert_eq!(
            resolved,
            json!({
                "raiseMs": 1,
                "inputs": {
                    "a": {"offset": 0, "floorMs": null},
                    "mics": {"offset": 3, "floorMs": 20},
                },
            })
        );
    }

    #[test]
    fn a_configured_key_replaces_its_default_and_others_stay() {
        let configured = json!({"raiseMs": 0, "inputs": {"mics": {"floorMs": null}}});
        let resolved = resolve(&descriptor(true, false), &configured).unwrap();
        assert_eq!(resolved["raiseMs"], 0);
        assert_eq!(
            resolved["inputs"]["mics"],
            json!({"offset": 3, "floorMs": null})
        );
        assert_eq!(
            resolved["inputs"]["a"],
            json!({"offset": 0, "floorMs": null})
        );
    }

    // A key the component does not offer, a negative offset and a port that
    // is no declared entry are refused, so an instance cannot set what nothing
    // reads.
    #[test]
    fn a_key_outside_the_group_or_its_types_is_refused() {
        let d = descriptor(true, false);
        assert!(resolve(&d, &json!({"aheadMs": 10})).is_err());
        assert!(resolve(&d, &json!({"inputs": {"a": {"offset": -1}}})).is_err());
        assert!(resolve(&d, &json!({"inputs": {"mic-1": {"offset": 1}}})).is_err());
        let none = json!({"components": [{"domains": {"tick": {}}, "inputs": [], "outputs": []}]});
        assert_eq!(resolve(&none, &json!({})), Ok(Value::Null));
        assert!(resolve(&none, &json!({"raiseMs": 1})).is_err());
    }

    // The breaking keys enter the hash; the roll key floorMs and the
    // declared maximum do not. A domain that newly declares ahead, or
    // declares another maximum, configured at 0 keeps its hash: at 0
    // nothing writes ahead.
    #[test]
    fn the_hash_takes_the_breaking_keys_only() {
        let d = descriptor(true, true);
        let base = resolve(&d, &Value::Null).unwrap();
        let hashed = |configured: Value| hashed(&resolve(&d, &configured).unwrap());
        assert_eq!(
            hashed(json!({"inputs": {"a": {"floorMs": 9}}})),
            super::hashed(&base)
        );
        for configured in [
            json!({"raiseMs": 2}),
            json!({"aheadMs": 5}),
            json!({"inputs": {"mics": {"offset": 4}}}),
        ] {
            assert_ne!(
                hashed(configured.clone()),
                super::hashed(&base),
                "{configured}"
            );
        }
        let mut wider = d.clone();
        wider["components"][0]["domains"]["tick"]["ahead"]["maxMs"] = json!(41);
        assert_eq!(
            super::hashed(&resolve(&wider, &Value::Null).unwrap()),
            super::hashed(&base)
        );
        let behind = descriptor(true, false);
        let at_clock = resolve(&behind, &Value::Null).unwrap();
        assert_eq!(super::hashed(&at_clock), super::hashed(&base));
    }

    // Timing at the baseline, raiseMs 1, aheadMs 0 and every offset 0,
    // with or without a declared maximum, hashes nothing, as an instance
    // configured before the timing keys did; any one key off it hashes. An
    // offset is compared with 0, so a declared offset of 3 hashes, and
    // configuring it back to 0 hashes nothing.
    #[test]
    fn only_a_key_off_its_baseline_is_hashed() {
        let mut d = descriptor(true, false);
        d["components"][0]["inputs"][1]["offset"]["initial"] = json!(0);
        let hashed = |d: &Value, configured: Value| hashed(&resolve(d, &configured).unwrap());
        assert_eq!(hashed(&d, Value::Null), None);
        assert_eq!(
            hashed(&d, json!({"raiseMs": 2})),
            Some(json!({"raiseMs": 2}))
        );
        let shifted = json!({"inputs": {"a": {"offset": 2}}});
        assert_eq!(hashed(&d, shifted), Some(json!({"offsets": {"a": 2}})));
        let declared = descriptor(true, false);
        assert_eq!(
            hashed(&declared, Value::Null),
            Some(json!({"offsets": {"mics": 3}}))
        );
        assert_eq!(
            hashed(&declared, json!({"inputs": {"mics": {"offset": 0}}})),
            None
        );
        let ahead = descriptor(true, true);
        assert_eq!(
            hashed(&ahead, json!({"inputs": {"mics": {"offset": 0}}})),
            None
        );
        assert_eq!(hashed(&json!({}), Value::Null), None);
    }

    // The latency from a press to the first commit carrying it, reading a
    // generator's output merged by first arrival or in order, at the
    // compute bound of depth 1. The lead is the same at every rate, and a
    // tighter clock guard shortens the margin as well as the lead.
    #[test]
    fn press_to_commit_follows_the_rate_the_merge_and_the_guard() {
        const MS: u64 = 1_000_000;
        let video = |n, d, compute, guard| Latency {
            rate: Rational::new(n, d),
            block: 1,
            depth: 1,
            compute,
            guard: guard * MS,
            discrete: true,
        };
        let audio = |block, compute, guard| Latency {
            rate: Rational::new(48_000, 1),
            block,
            discrete: false,
            ..video(1, 1, compute, guard)
        };
        // Tenths of a ms: margin and press-to-commit, first arrival then
        // ordered.
        let cases = [
            (video(25, 1, 10 * MS, 6), [332, 1052], [532, 1252]),
            (video(50, 1, 10 * MS, 6), [332, 852], [532, 1052]),
            (video(60_000, 1001, 10_000_000, 6), [332, 819], [532, 1019]),
            (video(120, 1, 300_000, 2), [175, 402], [375, 602]),
            (video(25, 1, 10 * MS, 1), [232, 852], [432, 1052]),
            (video(50, 1, 10 * MS, 1), [232, 652], [432, 852]),
            (video(60_000, 1001, 10_000_000, 1), [232, 619], [432, 819]),
            (audio(48, MS, 6), [332, 572], [532, 772]),
            (audio(256, 5_333_333, 6), [332, 659], [532, 859]),
            (audio(48, MS, 1), [232, 372], [432, 572]),
            (audio(256, 5_333_333, 1), [232, 459], [432, 659]),
        ];
        for (latency, first, ordered) in cases {
            for (is_ordered, figures) in [(false, first), (true, ordered)] {
                let margin = latency.upstream_margin(is_ordered);
                let got = [margin, latency.press_to_commit(margin, true)];
                assert_eq!(
                    got.map(|ns| (ns + 50_000) / 100_000),
                    figures,
                    "{latency:?}"
                );
            }
        }
        // Depth 2 adds a tick of allowance here and one to the upstream's.
        let deep = Latency {
            depth: 2,
            ..video(50, 1, 10 * MS, 6)
        };
        assert_eq!(deep.upstream_margin(false), 53_200_000);
        assert_eq!(deep.press_to_commit(33_200_000, true), 105_200_000);
        // A singleton waits for no peer: its lead is 37.2 ms.
        let alone = video(50, 1, 10 * MS, 6);
        assert_eq!(alone.press_to_commit(33_200_000, false), 67_200_000);
        // It reduces a tick 20 ms before it is due, also one of 1 ms.
        let short = audio(48, MS, 6);
        assert_eq!(short.press_to_commit(0, false), 25 * MS);
        assert_eq!(short.press_to_commit(33_200_000, false), 39_200_000);
        assert_eq!(alone.press_to_commit(0, false), 34 * MS);
    }

    // A line for each kind of mode the profile offers; the margin is that
    // of the input with the least content offset, and none without inputs.
    #[test]
    fn the_report_takes_the_modes_the_guard_and_the_inputs_declared() {
        let report = |guard: Value, modes: Value, inputs: Value| {
            let d = json!({"clock": guard, "components": [{
                "profile": {"values": modes},
                "domains": {"tick": {"depth": 1}},
                "inputs": inputs,
            }]});
            let at = [(Rational::new(50, 1), 1, 10_000_000)];
            press_to_commit(&d, "tick", true, at.into_iter())
        };
        let line = |mode, figures| {
            format!("press-to-commit of domain tick at 50/1, block 1, {mode}: {figures}")
        };
        let offset = |d: u64| json!({"offset": {"initial": d}});
        let both = json!(["singleton", "lockstep"]);
        assert_eq!(
            report(Value::Null, both, json!([offset(1), offset(0)])),
            [
                line(
                    "singleton",
                    "67.2 ms after a first-arrival upstream (margin 33.2 ms), \
                     87.2 ms after an ordered one (margin 53.2 ms)"
                ),
                line(
                    "replicated",
                    "85.2 ms after a first-arrival upstream (margin 33.2 ms), \
                     105.2 ms after an ordered one (margin 53.2 ms)"
                ),
            ]
        );
        assert_eq!(
            report(json!({"guardMs": 1}), json!(["2w"]), json!([offset(1)])),
            [line(
                "replicated",
                "45.2 ms after a first-arrival upstream (margin 3.2 ms), \
                     65.2 ms after an ordered one (margin 23.2 ms)"
            )]
        );
        assert_eq!(
            report(Value::Null, json!(["singleton"]), json!([])),
            [line("singleton", "34.0 ms, no inputs")]
        );
    }

    const MS: u64 = 1_000_000;

    fn video(numerator: i64, denominator: i64, guard: u64) -> History {
        History::new(Rational::new(numerator, denominator), 1, false, true, guard).unwrap()
    }

    // On libmxl's 200 ms, 50p may write 47.8 ms ahead with the default
    // guard and 57.8 ms with a 1 ms one; 25p and 29.97p not at all, and 30p
    // 4.4 ms with the 1 ms one only.
    // The fractional rates lose the part of a grain libmxl rounds away.
    #[test]
    fn the_default_history_bounds_the_write_ahead_of_each_rate() {
        let us = |h: History, duration| h.ahead(duration) / 1000;
        for guard in [6 * MS, MS] {
            for (n, d) in [(25, 1), (30000, 1001)] {
                assert_eq!(video(n, d, guard).ahead(DEFAULT_HISTORY_NS), 0, "{n}/{d}");
            }
        }
        assert_eq!(video(30, 1, 6 * MS).ahead(DEFAULT_HISTORY_NS), 0);
        assert_eq!(us(video(30, 1, MS), DEFAULT_HISTORY_NS), 4_466);
        assert_eq!(us(video(50, 1, 6 * MS), DEFAULT_HISTORY_NS), 47_800);
        assert_eq!(us(video(50, 1, MS), DEFAULT_HISTORY_NS), 57_800);
        // 11 grains at 59.94p, 10 readable, 166.8 ms, of which a reader
        // takes 122.25.
        assert_eq!(us(video(60000, 1001, 6 * MS), DEFAULT_HISTORY_NS), 44_583);
        // 24 grains at 120p, 23 readable, 191.6 ms, of which a reader takes
        // two ticks of 8.3 ms, a hold of 2.3 ms, two ticks of catch-up,
        // 12.2 and 50 ms.
        assert_eq!(us(video(120, 1, 6 * MS), DEFAULT_HISTORY_NS), 93_799);
        // 280 ms serves the rates below 50p.
        assert_eq!(us(video(25, 1, 6 * MS), 280 * MS), 47_800);
        assert_eq!(us(video(25, 1, MS), 280 * MS), 57_800);
        assert_eq!(us(video(30000, 1001, 6 * MS), 280 * MS), 61_266);
        assert_eq!(us(video(30000, 1001, MS), 280 * MS), 71_266);
        assert_eq!(us(video(30, 1, 6 * MS), 280 * MS), 61_133);
        assert_eq!(us(video(30, 1, MS), 280 * MS), 71_133);
    }

    // Audio's bound follows from its block: 1 ms blocks take 94.2 ms of
    // the 200 ms, 10 ms of them the hold, which a tick shorter than the
    // contact window does not shorten, and blocks of 1024 samples two
    // ticks of 21.3 ms twice.
    #[test]
    fn an_audio_bound_follows_the_block() {
        let audio =
            |block| History::new(Rational::new(48000, 1), block, true, false, 6 * MS).unwrap();
        assert_eq!(audio(48).ahead(DEFAULT_HISTORY_NS), 105_800_000);
        assert_eq!(audio(1024).ahead(DEFAULT_HISTORY_NS) / 1000, 42_466);
        // 94.2 ms are 4521.6 samples: 4522.
        assert_eq!(audio(48).duration(0), 94_208_334);
    }

    // The duration a rate is told holds the write-ahead it was asked for,
    // and one nanosecond less does not: it is the least one.
    #[test]
    fn the_needed_duration_is_the_least_that_holds_the_write_ahead() {
        let at = |x: u64| video(25, 1, 6 * MS).duration(x);
        assert_eq!((at(0), at(47_800_000)), (240 * MS, 280 * MS));
        assert_eq!(video(25, 1, MS).duration(57_800_000), 280 * MS);
        assert_eq!(at(47_800_001), 320 * MS);
        let rates = [
            (24000, 1001, 1),
            (25, 1, 1),
            (30000, 1001, 1),
            (50, 1, 1),
            (60000, 1001, 1),
            (48000, 1, 48),
            (48000, 1, 1024),
            (44100, 1, 441),
        ];
        for (n, d, block) in rates {
            for grains in [true, false] {
                let h = History::new(Rational::new(n, d), block, !grains, grains, 6 * MS).unwrap();
                for x in [1, 20 * MS, 47_800_000, 300 * MS] {
                    let least = h.duration(x);
                    assert!(h.ahead(least) >= x, "{n}/{d} at {block}, {x}");
                    assert!(h.ahead(least - 1) < x, "{n}/{d} at {block}, {x}");
                }
            }
        }
    }
}
