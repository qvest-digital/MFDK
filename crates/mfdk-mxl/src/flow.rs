//! Flow definitions an output's writer creates its flow from, and the
//! checks of a flow against what the runtime expects of it.

use std::fmt;

use mfdk_time::Rate;
use mxl_sys::{
    MXL_DATA_FORMAT_AUDIO, MXL_DATA_FORMAT_DATA, MXL_DATA_FORMAT_GRAIN_SIZE, MXL_DATA_FORMAT_VIDEO,
    mxlFlowConfigInfo,
};
use serde_json::{Value, json};
use xxhash_rust::xxh3::xxh3_64;

/// Video scan order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scan {
    Progressive,
    Tff,
    Bff,
}

/// What a flow carries, with its geometry resolved to values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Essence {
    /// `media_type` is `video/v210` or `video/v210a`. `colorspace` and
    /// `transfer` are IS-04's colorspace and transfer characteristic.
    Video {
        media_type: String,
        width: u32,
        height: u32,
        scan: Scan,
        colorspace: String,
        transfer: String,
    },
    /// 32-bit float samples.
    Audio { channels: u32 },
    /// `video/smpte291` grains. `max_bytes` is the declared length each
    /// grain commits; it is not part of the flow definition.
    Data { max_bytes: u32 },
}

/// The tags of an output's write lateness W, earliest commit E, content
/// shift per input, and whether its members are merged in order.
const LATENESS_TAGS: [&str; 4] = [
    "urn:x-mfdk:write-lateness-ns",
    "urn:x-mfdk:earliest-commit-ns",
    "urn:x-mfdk:its-shift",
    "urn:x-mfdk:ordered-merge",
];

/// The IS-04 group hint of a flow.
const GROUP_HINT_TAG: &str = "urn:x-nmos:tag:grouphint/v1.0";

/// The function and the output port that write the flow, `<function> <port>`.
const FUNCTION_TAG: &str = "urn:x-mfdk:function";

/// The text a flow definition holds as label and as description, alone from
/// a plain string, and the output that writes the flow.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Label {
    pub text: String,
    /// `<function> <port>`, written as a tag, by which a writer tells the
    /// flow of another output from its own, since the text is free.
    pub function: Option<String>,
}

impl From<String> for Label {
    fn from(text: String) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }
}

impl From<&str> for Label {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

/// The definition of a flow a writer creates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowDef {
    pub id: String,
    pub label: Label,
    /// The IS-04 group hint, `<group>:<role>`.
    pub group_hint: String,
    /// The output's write lateness W and earliest commit E, in
    /// nanoseconds after a grain's end, as tags for downstream margins.
    /// Either is negative for an output written ahead of the clock.
    pub lateness: Option<(i64, i64)>,
    /// Each input's content offset d, in that input's index units: the
    /// output at index i carries the input's content of index i - d.
    /// Tagged as `<port>=<d>` in byte-wise port order; no tag when empty.
    pub its_shift: Vec<(String, u64)>,
    /// Whether the flow readers open is merged from the output's members in
    /// member order, which may hold a grain back for the merge tolerance.
    pub ordered_merge: bool,
    /// The rate of the flow's indices: grains, fields for interlaced
    /// video, or samples a second.
    pub rate: Rate,
    pub essence: Essence,
}

impl FlowDef {
    /// The NMOS IS-04 flow document libmxl creates the flow from.
    ///
    /// ```
    /// use mfdk_mxl::flow::{Essence, FlowDef};
    /// use mfdk_time::Rate;
    /// let def = FlowDef {
    ///     id: "62f5ff9a-ea32-52b7-a860-675db9301c2d".into(),
    ///     label: "gain out".into(),
    ///     group_hint: "gain:out".into(),
    ///     lateness: Some((38_000_000, -10_000_000)),
    ///     its_shift: vec![("mics".into(), 480), ("cue".into(), 0)],
    ///     ordered_merge: true,
    ///     rate: Rate::new(48000, 1).unwrap(),
    ///     essence: Essence::Audio { channels: 2 },
    /// };
    /// let json = def.to_json();
    /// assert!(json.contains(r#""channel_count":2"#));
    /// assert!(json.contains(r#""urn:x-mfdk:write-lateness-ns":["38000000"]"#));
    /// assert!(json.contains(r#""urn:x-mfdk:earliest-commit-ns":["-10000000"]"#));
    /// assert!(json.contains(r#""urn:x-mfdk:its-shift":["cue=0","mics=480"]"#));
    /// assert!(json.contains(r#""urn:x-mfdk:ordered-merge":["true"]"#));
    /// ```
    ///
    /// The `grain_rate` of interlaced video is the frame rate, half of
    /// `rate`: libmxl doubles it to one field a grain.
    pub fn to_json(&self) -> String {
        let (n, d) = (self.rate.numerator(), self.rate.denominator());
        let (n, d) = match self.essence {
            Essence::Video { scan, .. } if scan != Scan::Progressive => (n / 2, d),
            _ => (n, d),
        };
        let rate = json!({"numerator": n, "denominator": d});
        let mut def = json!({
            "id": self.id,
            "label": self.label.text,
            "description": self.label.text,
            "tags": {GROUP_HINT_TAG: [self.group_hint]},
            "parents": [],
        });
        let tags = &mut def["tags"];
        if let Some(function) = &self.label.function {
            tags[FUNCTION_TAG] = json!([function]);
        }
        if let Some((write, earliest)) = self.lateness {
            for (tag, ns) in LATENESS_TAGS.into_iter().zip([write, earliest]) {
                tags[tag] = json!([ns.to_string()]);
            }
        }
        if !self.its_shift.is_empty() {
            let mut shifts: Vec<_> = self.its_shift.iter().collect();
            shifts.sort_unstable();
            let shifts: Vec<String> = shifts.iter().map(|(p, d)| format!("{p}={d}")).collect();
            tags[LATENESS_TAGS[2]] = json!(shifts);
        }
        tags[LATENESS_TAGS[3]] = json!([self.ordered_merge.to_string()]);
        let fields = match &self.essence {
            Essence::Video {
                media_type,
                width,
                height,
                scan,
                colorspace,
                transfer,
            } => {
                let component = |name: &str, width: u32| json!({"name": name, "width": width, "height": height, "bit_depth": 10});
                json!({
                    "format": "urn:x-nmos:format:video",
                    "media_type": media_type,
                    "grain_rate": rate,
                    "frame_width": width,
                    "frame_height": height,
                    "interlace_mode": match scan {
                        Scan::Progressive => "progressive",
                        Scan::Tff => "interlaced_tff",
                        Scan::Bff => "interlaced_bff",
                    },
                    "colorspace": colorspace,
                    "transfer_characteristic": transfer,
                    "components": [
                        component("Y", *width),
                        component("Cb", width / 2),
                        component("Cr", width / 2),
                    ],
                })
            }
            Essence::Audio { channels } => json!({
                "format": "urn:x-nmos:format:audio",
                "media_type": "audio/float32",
                "sample_rate": rate,
                "channel_count": channels,
                "bit_depth": 32,
            }),
            Essence::Data { .. } => json!({
                "format": "urn:x-nmos:format:data",
                "media_type": "video/smpte291",
                "grain_rate": rate,
            }),
        };
        if let (Value::Object(def), Value::Object(fields)) = (&mut def, fields) {
            def.extend(fields);
        }
        def.to_string()
    }
}

/// The write lateness W and earliest commit E a flow definition `def`
/// publishes, in nanoseconds after a grain's end, as [`FlowDef::lateness`]
/// writes them: an upstream output's W at its starting values plus its
/// raise allowance, and its starting E. `None` where either tag is absent
/// or does not hold one signed integer.
///
/// ```
/// use mfdk_mxl::flow::{Essence, FlowDef, lateness};
/// use mfdk_time::Rate;
/// let mut def = FlowDef {
///     id: "62f5ff9a-ea32-52b7-a860-675db9301c2d".into(),
///     label: "gain out".into(),
///     group_hint: "gain:out".into(),
///     lateness: Some((38_000_000, -10_000_000)),
///     its_shift: vec![],
///     ordered_merge: false,
///     rate: Rate::new(48000, 1).unwrap(),
///     essence: Essence::Audio { channels: 2 },
/// };
/// assert_eq!(lateness(&def.to_json()), Some((38_000_000, -10_000_000)));
/// def.lateness = None;
/// assert_eq!(lateness(&def.to_json()), None);
/// assert_eq!(lateness("not json"), None);
/// ```
pub fn lateness(def: &str) -> Option<(i64, i64)> {
    let def: Value = serde_json::from_str(def).ok()?;
    let tag = |name: &str| match def["tags"][name].as_array()?.as_slice() {
        [Value::String(ns)] => ns.parse::<i64>().ok(),
        _ => None,
    };
    Some((tag(LATENESS_TAGS[0])?, tag(LATENESS_TAGS[1])?))
}

/// Whether the flow of definition `def` may be merged in member order:
/// always, unless [`FlowDef::ordered_merge`] says it is not.
///
/// ```
/// use mfdk_mxl::flow::ordered_merge;
/// let def = |tag| format!(r#"{{"tags": {{"urn:x-mfdk:ordered-merge": {tag}}}}}"#);
/// assert!(!ordered_merge(&def(r#"["false"]"#)));
/// assert!(ordered_merge(&def(r#"["true"]"#)));
/// assert!(ordered_merge("{}"), "not a flow of the MFDK");
/// ```
pub fn ordered_merge(def: &str) -> bool {
    let first = |def: Value| def["tags"][LATENESS_TAGS[3]] == json!(["false"]);
    !serde_json::from_str(def).is_ok_and(first)
}

/// The top-level fields in which two flow documents differ, in name order.
/// A document that is not a JSON object differs in every field. The write
/// lateness, earliest commit, shift and merge tags are left out: they
/// describe the output's timing, not the flow, so a moved value is the
/// same flow. So are the label, the description and the group hint, which
/// an instance sets. What writes the flow is compared instead: its
/// function's tag, or the label of a definition without one, which an MFDK
/// that writes no tag generated alike.
pub fn differing_fields(ours: &str, theirs: &str) -> Vec<String> {
    let parse = |s: &str| match serde_json::from_str(s) {
        Ok(Value::Object(mut map)) => {
            let label = map.remove("label");
            map.remove("description");
            let mut tag = None;
            if let Some(Value::Object(tags)) = map.get_mut("tags") {
                for tag in LATENESS_TAGS.into_iter().chain([GROUP_HINT_TAG]) {
                    tags.remove(tag);
                }
                tag = tags.remove(FUNCTION_TAG).map(|tag| tag[0].clone());
            }
            (map, tag.is_some(), tag.or(label))
        }
        _ => (serde_json::Map::new(), false, None),
    };
    let ((ours, _, writer), (theirs, tagged, other)) = (parse(ours), parse(theirs));
    let mut fields: Vec<String> = ours
        .keys()
        .chain(theirs.keys())
        .filter(|k| ours.get(*k) != theirs.get(*k))
        .cloned()
        .collect();
    if writer != other {
        fields.push(if tagged { "tags" } else { "label" }.into());
    }
    fields.sort();
    fields.dedup();
    fields
}

/// The fields of an IS-04 flow document that describe its media. Copies of
/// one flow may differ in the others, such as the label or the lateness
/// tags of the output that wrote each.
const MEDIA_FIELDS: [&str; 13] = [
    "format",
    "media_type",
    "grain_rate",
    "sample_rate",
    "frame_width",
    "frame_height",
    "interlace_mode",
    "colorspace",
    "transfer_characteristic",
    "components",
    "channel_count",
    "bit_depth",
    "DID_SDID",
];

/// The media of the flow definition `def`: its format, media type, rate,
/// geometry and, for a data flow, the ancillary data it carries
/// (`DID_SDID`) alone, with the keys of every object in name order and no
/// whitespace. Two copies of one flow that differ only in other fields or
/// in layout have one media. Text that is not a JSON object is returned
/// as it is.
///
/// ```
/// use mfdk_mxl::flow::media;
///
/// let def = r#"{"label": "a", "frame_width": 1920,
///     "grain_rate": {"numerator": 50, "denominator": 1}}"#;
/// let media = media(def);
/// assert_eq!(media, r#"{"frame_width":1920,"grain_rate":{"denominator":1,"numerator":50}}"#);
/// ```
pub fn media(def: &str) -> String {
    let Ok(Value::Object(mut doc)) = serde_json::from_str(def) else {
        return def.to_owned();
    };
    let fields = MEDIA_FIELDS
        .iter()
        .filter_map(|&field| Some((field.to_owned(), doc.remove(field)?)))
        .collect();
    sorted(Value::Object(fields)).to_string()
}

/// `value` with the keys of every object in it in name order, also where
/// serde_json's map keeps the order of the document.
fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().map(|(k, v)| (k, sorted(v))).collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(entries.into_iter().collect())
        }
        Value::Array(values) => Value::Array(values.into_iter().map(sorted).collect()),
        value => value,
    }
}

/// The digest of the flow definition `def` that every replica computes
/// alike: XXH3-64 of its [`media`], so copies of one flow that differ only
/// in other fields, such as their tags, or in layout have one digest.
///
/// ```
/// use mfdk_mxl::flow::digest;
///
/// let def = r#"{"frame_width": 1920, "frame_height": 1080}"#;
/// assert_eq!(digest(def), digest(r#"{"frame_height":1080,"frame_width":1920}"#));
/// assert_ne!(digest(def), digest(r#"{"frame_width": 1280, "frame_height": 1080}"#));
/// let tagged = r#"{"frame_width": 1920, "frame_height": 1080, "label": "b",
///     "tags": {"urn:x-mfdk:write-lateness-ns": ["38000000"]}}"#;
/// assert_eq!(digest(def), digest(tagged));
/// ```
pub fn digest(def: &str) -> u64 {
    xxh3_64(media(def).as_bytes())
}

/// The payload bytes of each grain slot of a discrete flow, as libmxl sizes
/// the slots at creation: [`MXL_DATA_FORMAT_GRAIN_SIZE`] for data, and for
/// video the line length of every plane, `sliceSizes`, times the lines of a
/// frame, or of a field for interlaced video, from the flow definition
/// `def`. `None` for audio, or a video definition without a height.
pub(crate) fn grain_size(config: &mxlFlowConfigInfo, def: &str) -> Option<u32> {
    match config.common.format {
        MXL_DATA_FORMAT_DATA => Some(MXL_DATA_FORMAT_GRAIN_SIZE),
        MXL_DATA_FORMAT_VIDEO => {
            let def: Value = serde_json::from_str(def).ok()?;
            let height = def["frame_height"].as_f64()? as u64;
            let interlaced = def["interlace_mode"]
                .as_str()
                .is_some_and(|mode| mode.starts_with("interlaced"));
            let lines = if interlaced { height / 2 } else { height };
            // SAFETY: both variants of the union are plain integers, so any
            // bytes are a valid value; a video flow's hold the discrete one.
            let planes = unsafe { config.__bindgen_anon_1.discrete }.sliceSizes;
            let line: u64 = planes.iter().map(|&size| u64::from(size)).sum();
            u32::try_from(line.checked_mul(lines)?).ok()
        }
        _ => None,
    }
}

/// The kind of flow an input reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Video,
    Audio,
    /// Data grains, event envelopes included.
    Data,
}

impl Format {
    fn mxl(self) -> u32 {
        match self {
            Format::Video => MXL_DATA_FORMAT_VIDEO,
            Format::Audio => MXL_DATA_FORMAT_AUDIO,
            Format::Data => MXL_DATA_FORMAT_DATA,
        }
    }

    /// A discrete flow is read one grain per tick.
    pub fn discrete(self) -> bool {
        self != Format::Audio
    }
}

/// An input flow that cannot serve its port: the input is
/// `Absent(Mismatch)` until a committed flow fits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    pub field: &'static str,
    pub expected: String,
    pub found: String,
}

impl fmt::Display for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} is {}, expected {}",
            self.field, self.found, self.expected
        )
    }
}

/// Checks a flow's configuration against an input of `format` read at
/// `rate`. A discrete input is read one grain per tick, so its grain rate,
/// libmxl's field rate for interlaced video, is the domain's; a continuous
/// input is read at its own sample rate through `range_of`, and its
/// indices and fill are sized for that rate.
pub fn check_input(config: &mxlFlowConfigInfo, format: Format, rate: Rate) -> Result<(), Mismatch> {
    if config.common.format != format.mxl() {
        return Err(Mismatch {
            field: "format",
            expected: format.mxl().to_string(),
            found: config.common.format.to_string(),
        });
    }
    let found = config.common.grainRate;
    if !Rate::new(found.numerator, found.denominator).is_some_and(|r| r.same_as(rate)) {
        return Err(Mismatch {
            field: "grain_rate",
            expected: format!("{}/{}", rate.numerator(), rate.denominator()),
            found: format!("{}/{}", found.numerator, found.denominator),
        });
    }
    Ok(())
}

/// Checks that an output of `essence` can be written at `rate`: libmxl
/// takes interlaced video of an even height only, at 25 or 30000/1001
/// frames a second, so at twice that in fields.
///
/// ```
/// use mfdk_mxl::flow::{Essence, Scan, check_scan};
/// use mfdk_time::Rate;
/// let tall = |scan, height| Essence::Video {
///     media_type: "video/v210".into(), width: 1920, height, scan,
///     colorspace: "BT709".into(), transfer: "SDR".into(),
/// };
/// let video = |scan| tall(scan, 1080);
/// let rate = |n, d| Rate::new(n, d).unwrap();
/// assert!(check_scan(&video(Scan::Tff), rate(50, 1)).is_ok());
/// let odd = check_scan(&tall(Scan::Tff, 1081), rate(50, 1)).unwrap_err();
/// assert_eq!(odd.field, "frame_height");
/// assert!(check_scan(&video(Scan::Bff), rate(60000, 1001)).is_ok());
/// let frames = check_scan(&video(Scan::Tff), rate(25, 1)).unwrap_err();
/// assert_eq!((frames.field, frames.found.as_str()), ("grain_rate", "25/1"));
/// assert!(check_scan(&video(Scan::Progressive), rate(25, 1)).is_ok());
/// ```
pub fn check_scan(essence: &Essence, rate: Rate) -> Result<(), Mismatch> {
    let fields = [(50, 1), (60_000, 1001)];
    let takes = |(n, d)| Rate::new(n, d).is_some_and(|r| r.same_as(rate));
    match essence {
        Essence::Video { scan, height, .. } if *scan != Scan::Progressive => {
            if height % 2 != 0 {
                return Err(Mismatch {
                    field: "frame_height",
                    expected: "even for interlaced video".into(),
                    found: height.to_string(),
                });
            }
            if fields.into_iter().any(takes) {
                return Ok(());
            }
            Err(Mismatch {
                field: "grain_rate",
                expected: "50/1 or 60000/1001 fields a second".into(),
                found: format!("{}/{}", rate.numerator(), rate.denominator()),
            })
        }
        _ => Ok(()),
    }
}

/// Checks the grain rate the definition `def` of a discrete flow gives, the
/// field rate for interlaced video as libmxl runs the flow, against the
/// domain's `rate`, as [`check_input`] does once the flow is open. A
/// definition without one passes.
///
/// ```
/// use mfdk_mxl::flow::check_grain_rate;
/// use mfdk_time::Rate;
/// let def = r#"{"grain_rate": {"numerator": 25},
///     "interlace_mode": "interlaced_tff"}"#;
/// assert!(check_grain_rate(def, Rate::new(50, 1).unwrap()).is_ok());
/// assert!(check_grain_rate(def, Rate::new(25, 1).unwrap()).is_err());
/// ```
pub fn check_grain_rate(def: &str, rate: Rate) -> Result<(), Mismatch> {
    let def: Value = serde_json::from_str(def).unwrap_or_default();
    let Some(frames) = def["grain_rate"]["numerator"].as_i64() else {
        return Ok(());
    };
    let per = def["grain_rate"]
        .get("denominator")
        .map_or(Some(1), Value::as_i64);
    let mode = def["interlace_mode"].as_str().unwrap_or_default();
    let grains = frames.saturating_mul(1 + i64::from(mode.starts_with("interlaced")));
    let found = per.and_then(|d| Rate::new(grains, d));
    if found.is_some_and(|r| r.same_as(rate)) {
        return Ok(());
    }
    Err(Mismatch {
        field: "grain_rate",
        expected: format!("{}/{}", rate.numerator(), rate.denominator()),
        found: format!("{grains}/{}", per.unwrap_or_default()),
    })
}

/// The sample rate of the audio flow whose definition is `def`, IS-04's
/// `sample_rate`, whose denominator defaults to 1.
///
/// ```
/// use mfdk_mxl::flow::sample_rate;
/// use mfdk_time::Rate;
/// let def = r#"{"format": "urn:x-nmos:format:audio",
///     "sample_rate": {"numerator": 48000}}"#;
/// assert_eq!(sample_rate(def), Rate::new(48000, 1));
/// assert_eq!(sample_rate(r#"{"grain_rate": {"numerator": 50}}"#), None);
/// ```
pub fn sample_rate(def: &str) -> Option<Rate> {
    let def: Value = serde_json::from_str(def).ok()?;
    let rate = &def["sample_rate"];
    Rate::new(
        rate["numerator"].as_i64()?,
        rate.get("denominator").map_or(Some(1), Value::as_i64)?,
    )
}

/// Why an output's geometry does not resolve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unresolved {
    /// The geometry entry, or the instance's `config` for a parameter,
    /// gives no valid value for `field`: a configuration error no flow
    /// fixes.
    Config { field: &'static str },
    /// The followed input has no committed flow definition, or one that
    /// cannot give the output its geometry.
    Follow(Mismatch),
}

/// An output's flow essence from the `geometry` entry of its descriptor:
/// each dimension a literal or a `{"param": name}` the instance's `config`
/// object gives, or `{"follow": input}`, the geometry of `followed`, the
/// committed flow definition of that input with the input's static frame
/// cap. `media_type` is the output's declared format. The rate is never
/// followed. A followed frame above the cap, which the output's ring
/// cannot hold, does not resolve; a followed definition without a
/// transfer characteristic is SDR, as in IS-04.
///
/// ```
/// use mfdk_mxl::flow::{Essence, Scan, Unresolved, geometry};
/// use serde_json::json;
///
/// let entry = json!({"width": {"param": "width"}, "height": 720,
///     "interlace": "progressive", "colorspace": "BT709", "transfer": "SDR"});
/// let video = geometry(&entry, "video/v210", &json!({"width": 1280}), None).unwrap();
/// assert!(matches!(video, Essence::Video { width: 1280, height: 720, scan: Scan::Progressive, .. }));
/// let unset = geometry(&entry, "video/v210", &json!({}), None);
/// assert_eq!(unset, Err(Unresolved::Config { field: "width" }));
/// let followed = r#"{"frame_width": 1920, "frame_height": 1080,
///     "interlace_mode": "interlaced_tff", "colorspace": "BT2020",
///     "transfer_characteristic": "HLG"}"#;
/// let follow = |f| geometry(&json!({"follow": "src"}), "video/v210", &json!({}), f);
/// let fits = follow(Some((followed, (1920, 1080))));
/// assert!(matches!(fits, Ok(Essence::Video { width: 1920, scan: Scan::Tff, .. })));
/// assert!(matches!(follow(Some((followed, (1280, 720)))), Err(Unresolved::Follow(_))));
/// assert!(matches!(follow(None), Err(Unresolved::Follow(_))));
/// ```
pub fn geometry(
    entry: &Value,
    media_type: &str,
    config: &Value,
    followed: Option<(&str, (u32, u32))>,
) -> Result<Essence, Unresolved> {
    let count = |field: &'static str| {
        let value = match &entry[field] {
            Value::Object(param) => param
                .get("param")
                .and_then(Value::as_str)
                .and_then(|name| config.get(name)),
            value => Some(value),
        };
        value
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(Unresolved::Config { field })
    };
    if entry.get("channels").is_some() {
        return Ok(Essence::Audio {
            channels: count("channels")?,
        });
    }
    if entry.get("follow").is_some() {
        return follow(media_type, followed).map_err(Unresolved::Follow);
    }
    let text = |field: &'static str| {
        entry[field]
            .as_str()
            .map(str::to_owned)
            .ok_or(Unresolved::Config { field })
    };
    let scan = match entry["interlace"].as_str() {
        Some("progressive") => Scan::Progressive,
        Some("tff") => Scan::Tff,
        Some("bff") => Scan::Bff,
        _ => return Err(Unresolved::Config { field: "interlace" }),
    };
    Ok(Essence::Video {
        media_type: media_type.into(),
        width: count("width")?,
        height: count("height")?,
        scan,
        colorspace: text("colorspace")?,
        transfer: text("transfer")?,
    })
}

/// The video essence a followed geometry takes from `followed`, the
/// committed flow definition and the frame cap [`geometry`] is given.
fn follow(media_type: &str, followed: Option<(&str, (u32, u32))>) -> Result<Essence, Mismatch> {
    let mismatch = |field: &'static str, expected: &str, found: String| Mismatch {
        field,
        expected: expected.into(),
        found,
    };
    let (def, cap) =
        followed.ok_or_else(|| mismatch("follow", "a committed flow definition", "none".into()))?;
    let def: Value = serde_json::from_str(def).unwrap_or(Value::Null);
    let (width, height) = within(&def, cap)?;
    let scan = match def.get("interlace_mode").map(Value::as_str) {
        None | Some(Some("progressive")) => Scan::Progressive,
        Some(Some("interlaced_tff")) => Scan::Tff,
        Some(Some("interlaced_bff")) => Scan::Bff,
        Some(_) => {
            let found = def["interlace_mode"].to_string();
            return Err(mismatch("interlace_mode", "libmxl's scan", found));
        }
    };
    let text = |key: &'static str, absent: Option<&str>| match def.get(key) {
        None => absent
            .map(str::to_owned)
            .ok_or_else(|| mismatch(key, "a string", "none".into())),
        Some(value) => value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| mismatch(key, "a string", value.to_string())),
    };
    Ok(Essence::Video {
        media_type: media_type.into(),
        width,
        height,
        scan,
        colorspace: text("colorspace", None)?,
        transfer: text("transfer_characteristic", Some("SDR"))?,
    })
}

/// The frame width and height of the flow definition `def`; `None` where
/// it states none.
pub fn frame_of(def: &str) -> Option<(u32, u32)> {
    frame(&serde_json::from_str(def).ok()?)
}

/// The frame width and height of a video flow definition, read as libmxl
/// reads them: numbers, truncated to whole pixels.
fn frame(def: &Value) -> Option<(u32, u32)> {
    let dim = |key| def[key].as_f64().map(|n| n as u32);
    Some((dim("frame_width")?, dim("frame_height")?))
}

/// The frame of a video flow definition `def`, refused when it has none
/// or one above `cap`.
fn within(def: &Value, cap: (u32, u32)) -> Result<(u32, u32), Mismatch> {
    let Some((width, height)) = frame(def) else {
        return Err(Mismatch {
            field: "frame_width",
            expected: format!("at most {}x{}", cap.0, cap.1),
            found: "no frame".into(),
        });
    };
    for (field, found, max) in [
        ("frame_width", width, cap.0),
        ("frame_height", height, cap.1),
    ] {
        if found > max {
            return Err(Mismatch {
                field,
                expected: format!("at most {max}"),
                found: found.to_string(),
            });
        }
    }
    Ok((width, height))
}

/// Checks a video input's flow definition `def` against the input's static
/// frame cap, a maximum of width and height: a larger frame cannot serve
/// the input, nor fit the ring of an output that follows it.
///
/// ```
/// use mfdk_mxl::flow::check_frame;
///
/// let def = r#"{"frame_width": 1920, "frame_height": 1080}"#;
/// assert!(check_frame(def, (1920, 1080)).is_ok());
/// assert_eq!(check_frame(def, (1280, 1080)).unwrap_err().field, "frame_width");
/// assert_eq!(check_frame(def, (1920, 720)).unwrap_err().field, "frame_height");
/// ```
pub fn check_frame(def: &str, cap: (u32, u32)) -> Result<(), Mismatch> {
    within(&serde_json::from_str(def).unwrap_or(Value::Null), cap).map(drop)
}

/// One v210 group of six black pixels, Y 64 and Cb and Cr 512, as the four
/// little-endian words that pack its twelve 10-bit values three a word.
const V210_BLACK: [u32; 4] = [0x2001_0200, 0x0408_0040, 0x2001_0200, 0x0408_0040];

/// Three 10-bit key values at 1023 in one little-endian word.
const KEY_OPAQUE: u32 = 0x3fff_ffff;

/// A black grain of the video flow definition `def`: every line of the
/// v210 fill plane black, and for `video/v210a` every line of the key plane
/// after it at 1023. Lines are libmxl's: `(width + 47) / 48 * 128` bytes of
/// fill and `(width + 2) / 3 * 4` of key, one per frame line, or per field
/// line for interlaced video. `None` for a definition that is not v210 or
/// v210a.
///
/// ```
/// use mfdk_mxl::flow::black;
///
/// let def = r#"{"media_type": "video/v210", "frame_width": 48, "frame_height": 2,
///     "interlace_mode": "progressive"}"#;
/// let grain = black(def).unwrap();
/// assert_eq!(grain.len(), 2 * 128);
/// // Cb, Y and Cr of the first pixel, 10 bits each from the low end.
/// let word = u32::from_le_bytes(grain[..4].try_into().unwrap());
/// assert_eq!([word & 0x3ff, word >> 10 & 0x3ff, word >> 20], [512, 64, 512]);
/// ```
pub fn black(def: &str) -> Option<Vec<u8>> {
    let (fill, key) = black_planes(def)?;
    let mut grain = Vec::with_capacity(fill + key);
    for word in V210_BLACK.iter().cycle().take(fill / 4) {
        grain.extend_from_slice(&word.to_le_bytes());
    }
    for _ in 0..key / 4 {
        grain.extend_from_slice(&KEY_OPAQUE.to_le_bytes());
    }
    Some(grain)
}

/// The bytes of the fill plane and of the key plane of the grain [`black`]
/// renders of `def`, without rendering it; `None` where it renders none.
///
/// ```
/// use mfdk_mxl::flow::black_planes;
///
/// let def = r#"{"media_type": "video/v210a", "frame_width": 48, "frame_height": 2,
///     "interlace_mode": "progressive"}"#;
/// assert_eq!(black_planes(def), Some((2 * 128, 2 * 64)));
/// ```
pub fn black_planes(def: &str) -> Option<(usize, usize)> {
    let def: Value = serde_json::from_str(def).ok()?;
    let key = match def["media_type"].as_str()? {
        "video/v210" => false,
        "video/v210a" => true,
        _ => return None,
    };
    let (width, height) = frame(&def)?;
    let interlaced = def["interlace_mode"]
        .as_str()
        .is_some_and(|mode| mode.starts_with("interlaced"));
    let lines = if interlaced { height / 2 } else { height } as usize;
    let fill = (width as usize).checked_add(47)? / 48 * 128;
    let alpha = if key {
        (width as usize).checked_add(2)? / 3 * 4
    } else {
        0
    };
    let (fill, key) = (fill.checked_mul(lines)?, alpha.checked_mul(lines)?);
    fill.checked_add(key).map(|_| (fill, key))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate(n: i64, d: i64) -> Rate {
        Rate::new(n, d).unwrap()
    }

    fn def(rate: Rate, essence: Essence) -> Value {
        let def = FlowDef {
            id: "62f5ff9a-ea32-52b7-a860-675db9301c2d".into(),
            label: "f out".into(),
            group_hint: "f:out".into(),
            lateness: None,
            its_shift: Vec::new(),
            ordered_merge: false,
            rate,
            essence,
        };
        serde_json::from_str(&def.to_json()).unwrap()
    }

    #[test]
    fn a_video_geometry_becomes_the_flow_documents_video_fields() {
        // The rate is the field rate, the document's grain rate the frame
        // rate, which libmxl takes at 25/1 or 30000/1001 only.
        let v = def(
            rate(60000, 1001),
            Essence::Video {
                media_type: "video/v210".into(),
                width: 1280,
                height: 720,
                scan: Scan::Tff,
                colorspace: "BT2020".into(),
                transfer: "PQ".into(),
            },
        );
        assert_eq!(v["format"], "urn:x-nmos:format:video");
        assert_eq!(v["media_type"], "video/v210");
        assert_eq!(
            v["grain_rate"],
            json!({"numerator": 30000, "denominator": 1001})
        );
        assert_eq!(
            (v["frame_width"].clone(), v["frame_height"].clone()),
            (json!(1280), json!(720))
        );
        assert_eq!(v["interlace_mode"], "interlaced_tff");
        assert_eq!(v["colorspace"], "BT2020");
        assert_eq!(v["transfer_characteristic"], "PQ");
        assert_eq!(
            v["components"][1],
            json!({"name": "Cb", "width": 640, "height": 720, "bit_depth": 10})
        );
        assert_eq!(v["tags"]["urn:x-nmos:tag:grouphint/v1.0"], json!(["f:out"]));
        assert_eq!(v["label"], "f out");
    }

    #[test]
    fn an_audio_geometry_sets_the_channel_count_and_sample_rate() {
        let a = def(rate(48000, 1), Essence::Audio { channels: 8 });
        assert_eq!(a["format"], "urn:x-nmos:format:audio");
        assert_eq!(a["media_type"], "audio/float32");
        assert_eq!(a["channel_count"], 8);
        assert_eq!(a["bit_depth"], 32);
        assert!(a.get("grain_rate").is_none());
        assert_eq!(a["sample_rate"]["numerator"], 48000);
    }

    #[test]
    fn a_data_flow_has_no_geometry_and_no_declared_length() {
        let d = def(rate(50, 1), Essence::Data { max_bytes: 777 });
        assert_eq!(d["format"], "urn:x-nmos:format:data");
        assert_eq!(d["media_type"], "video/smpte291");
        assert!(d.get("frame_width").is_none());
        assert!(!d.to_string().contains("777"));
    }

    #[test]
    fn differing_fields_are_named_once_in_order() {
        let a = r#"{"id":"x","frame_width":1920,"label":"a"}"#;
        let b = r#"{"id":"x","frame_width":1280,"interlace_mode":"progressive","label":"a"}"#;
        assert_eq!(differing_fields(a, b), ["frame_width", "interlace_mode"]);
        assert!(differing_fields(a, a).is_empty());
        assert_eq!(differing_fields(a, "[]"), ["frame_width", "id", "label"]);
    }

    // The write lateness, earliest commit, shift and merge tags describe
    // the output's timing: a flow whose timing moved is the same flow.
    #[test]
    fn the_timing_tags_are_not_part_of_the_definition() {
        let flow = |lateness, shift: u64, group_hint: &str| {
            FlowDef {
                id: "62f5ff9a-ea32-52b7-a860-675db9301c2d".into(),
                label: "f out".into(),
                group_hint: group_hint.into(),
                lateness,
                its_shift: vec![("in".into(), shift)],
                ordered_merge: false,
                rate: rate(50, 1),
                essence: Essence::Data { max_bytes: 64 },
            }
            .to_json()
        };
        let ours = flow(Some((48_000_000, 30_000_000)), 0, "f:out");
        let measured = flow(Some((49_000_000, -1_000_000)), 2, "f:out");
        assert!(differing_fields(&ours, &measured).is_empty());
        assert!(differing_fields(&ours, &flow(None, 0, "f:out")).is_empty());
        let mut merged: Value = serde_json::from_str(&ours).unwrap();
        merged["tags"]["urn:x-mfdk:ordered-merge"] = json!(["true"]);
        let merged = merged.to_string();
        assert!(ordered_merge(&merged));
        assert!(differing_fields(&ours, &merged).is_empty());
        assert!(differing_fields(&ours, &flow(None, 0, "g:out")).is_empty());
    }

    // A flow whose texts another release or instance setting gave is the
    // same flow, so a writer takes it over. One of another function or port
    // is not, though its media are equal. A flow without the tag is the same
    // where its label is the one older releases generated, and not where
    // another product wrote it.
    #[test]
    fn texts_are_no_difference_but_another_function_is() {
        let flow = |text: &str, function: Option<&str>| {
            FlowDef {
                id: "f".into(),
                label: Label {
                    text: text.into(),
                    function: function.map(str::to_owned),
                },
                group_hint: format!("{text}:Data"),
                lateness: None,
                its_shift: Vec::new(),
                ordered_merge: false,
                rate: rate(50, 1),
                essence: Essence::Data { max_bytes: 64 },
            }
            .to_json()
        };
        let ours = flow("a", Some("one out"));
        let v: Value = serde_json::from_str(&ours).unwrap();
        assert_eq!((&v["label"], &v["description"]), (&json!("a"), &json!("a")));
        assert_eq!(v["tags"]["urn:x-mfdk:function"], json!(["one out"]));
        let renamed = flow("b", Some("one out"));
        assert!(differing_fields(&ours, &renamed).is_empty());
        for other in ["two out", "one aux"] {
            assert_eq!(differing_fields(&ours, &flow("a", Some(other))), ["tags"]);
        }
        let older = flow("one out", None);
        assert!(differing_fields(&ours, &older).is_empty());
        assert!(differing_fields(&older, &ours).is_empty());
        for foreign in ["Other product", "one aux", "a"] {
            assert_eq!(differing_fields(&ours, &flow(foreign, None)), ["label"]);
        }
    }

    // Copies of one flow carry the label, group hint and lateness tags of
    // the output that wrote each: they have one media and one digest. A
    // copy of another geometry does not.
    #[test]
    fn copies_of_one_flow_have_one_digest() {
        let video = |width| Essence::Video {
            media_type: "video/v210".into(),
            width,
            height: 1080,
            scan: Scan::Progressive,
            colorspace: "BT709".into(),
            transfer: "SDR".into(),
        };
        let copy = |label: &str, lateness, width| {
            FlowDef {
                id: "62f5ff9a-ea32-52b7-a860-675db9301c2d".into(),
                label: label.into(),
                group_hint: format!("{label}:out"),
                lateness,
                its_shift: Vec::new(),
                ordered_merge: false,
                rate: rate(50, 1),
                essence: video(width),
            }
            .to_json()
        };
        let a = copy("a", Some((48_000_000, 30_000_000)), 1920);
        let b = copy("b", Some((49_000_000, 31_000_000)), 1920);
        assert_ne!(a, b);
        assert_eq!(media(&a), media(&b));
        assert_eq!(digest(&a), digest(&b));
        assert_eq!(digest(&a), digest(&copy("a", None, 1920)));
        assert_ne!(digest(&a), digest(&copy("a", None, 1280)));
        let m: Value = serde_json::from_str(&media(&a)).unwrap();
        assert_eq!(m["components"][0]["name"], "Y");
        assert!(m.get("tags").is_none() && m.get("label").is_none());
    }

    // A data flow's DID_SDID names the ancillary data it carries, which
    // `accept` may decide on: data flows that differ only there are two
    // media with two digests.
    #[test]
    fn the_ancillary_data_a_flow_carries_is_media() {
        let anc = |did: &str| {
            format!(
                r#"{{"format": "urn:x-nmos:format:data", "media_type": "video/smpte291",
                "grain_rate": {{"numerator": 50, "denominator": 1}},
                "DID_SDID": [{{"DID": "{did}", "SDID": "0x01"}}]}}"#
            )
        };
        let (a, b) = (anc("0x41"), anc("0x45"));
        assert_ne!(digest(&a), digest(&b));
        let m: Value = serde_json::from_str(&media(&a)).unwrap();
        assert_eq!(m["DID_SDID"][0]["DID"], "0x41");
    }

    fn config(format: u32, n: i64, d: i64) -> mxlFlowConfigInfo {
        let mut c = mxlFlowConfigInfo::default();
        c.common.format = format;
        c.common.grainRate = mxl_sys::mxlRational {
            numerator: n,
            denominator: d,
        };
        c
    }

    fn video_config(planes: [u32; 4]) -> mxlFlowConfigInfo {
        let mut c = config(MXL_DATA_FORMAT_VIDEO, 50, 1);
        c.__bindgen_anon_1.discrete = mxl_sys::mxlDiscreteFlowConfigInfo {
            sliceSizes: planes,
            ..Default::default()
        };
        c
    }

    #[test]
    fn a_grain_slot_holds_every_planes_lines_of_a_frame_or_field() {
        // v210 at 64 x 4: four lines of 256 bytes.
        let v = r#"{"frame_height":4,"interlace_mode":"progressive"}"#;
        assert_eq!(grain_size(&video_config([256, 0, 0, 0]), v), Some(1024));
        // v210a at 1920 x 1080 interlaced: 540 lines of fill and key.
        let v = r#"{"frame_height":1080,"interlace_mode":"interlaced_tff"}"#;
        assert_eq!(
            grain_size(&video_config([5120, 2560, 0, 0]), v),
            Some(540 * 7680)
        );
        assert_eq!(grain_size(&video_config([256, 0, 0, 0]), "{}"), None);
        // A height whose lines overflow the size in 64 bits has none.
        let v = r#"{"frame_height":72057594037927936,"interlace_mode":"progressive"}"#;
        assert_eq!(grain_size(&video_config([256, 0, 0, 0]), v), None);
        let data = config(MXL_DATA_FORMAT_DATA, 50, 1);
        assert_eq!(grain_size(&data, "{}"), Some(4096));
        let audio = config(MXL_DATA_FORMAT_AUDIO, 48000, 1);
        assert_eq!(grain_size(&audio, "{}"), None);
    }

    #[test]
    fn a_discrete_input_runs_at_the_domains_rate() {
        let v50 = config(MXL_DATA_FORMAT_VIDEO, 50, 1);
        assert_eq!(check_input(&v50, Format::Video, rate(100, 2)), Ok(()));
        let e = check_input(&v50, Format::Video, rate(25, 1)).unwrap_err();
        assert_eq!(e.field, "grain_rate");
        assert_eq!((e.expected.as_str(), e.found.as_str()), ("25/1", "50/1"));
        let data = config(MXL_DATA_FORMAT_DATA, 25, 1);
        assert_eq!(
            check_input(&data, Format::Data, rate(48000, 1))
                .unwrap_err()
                .field,
            "grain_rate"
        );
    }

    // A continuous input is read at its own sample rate: a flow at another
    // one, read there, would ask for indices the ring does not hold.
    #[test]
    fn a_continuous_input_runs_at_its_own_rate() {
        let audio = config(MXL_DATA_FORMAT_AUDIO, 48000, 1);
        assert_eq!(check_input(&audio, Format::Audio, rate(48000, 1)), Ok(()));
        for other in [rate(50, 1), rate(44100, 1)] {
            let e = check_input(&audio, Format::Audio, other).unwrap_err();
            assert_eq!(e.field, "grain_rate");
            assert_eq!(e.found, "48000/1");
        }
    }

    #[test]
    fn a_flow_of_another_format_is_a_mismatch() {
        let audio = config(MXL_DATA_FORMAT_AUDIO, 48000, 1);
        assert_eq!(
            check_input(&audio, Format::Data, rate(48000, 1))
                .unwrap_err()
                .field,
            "format"
        );
    }

    /// The 10-bit values of v210 words, three a little-endian word from
    /// its low bits, the top two bits clear.
    fn ten_bit(bytes: &[u8]) -> Vec<u32> {
        bytes
            .chunks(4)
            .flat_map(|w| {
                let w = u32::from_le_bytes(w.try_into().unwrap());
                assert_eq!(w >> 30, 0, "{w:#x}");
                [w & 0x3ff, w >> 10 & 0x3ff, w >> 20 & 0x3ff]
            })
            .collect()
    }

    // 1920 pixels are 40 groups of 48, 5120 bytes of fill a line; the key
    // line holds 640 words. Interlaced, a grain holds one field's lines.
    // A group of six pixels carries Cb Y Cr Y Cb Y Cr Y Cb Y Cr Y; black
    // is Y 64 and Cb and Cr 512 in the narrow range, the only one a flow
    // definition states.
    #[test]
    fn a_black_v210a_grain_is_black_fill_then_an_opaque_key() {
        let def = |media: &str, scan: &str| {
            json!({"media_type": media, "frame_width": 1920, "frame_height": 1080,
                "interlace_mode": scan})
            .to_string()
        };
        let grain = black(&def("video/v210a", "interlaced_bff")).unwrap();
        let (fill, key) = grain.split_at(5120 * 540);
        assert_eq!(key.len(), 2560 * 540);
        assert!(ten_bit(key).iter().all(|&v| v == 1023));
        assert_eq!(ten_bit(&fill[..16]), [512u32, 64].repeat(6));
        assert!(fill.chunks(16).all(|g| g == &fill[..16]));
        assert_eq!(
            black(&def("video/v210", "progressive")).unwrap().len(),
            5120 * 1080
        );
        assert_eq!(black(&def("video/smpte291", "progressive")), None);
        assert_eq!(
            black_planes(&def("video/v210a", "interlaced_bff")),
            Some((fill.len(), key.len()))
        );
        assert_eq!(black_planes(&def("video/smpte291", "progressive")), None);
    }

    #[test]
    fn a_geometry_resolves_its_parameters_and_refuses_what_it_lacks() {
        let config = json!({"channels": 16, "huge": 1u64 << 40});
        let channels = |c: Value| geometry(&json!({"channels": c}), "", &config, None);
        assert_eq!(
            channels(json!({"param": "channels"})),
            Ok(Essence::Audio { channels: 16 })
        );
        assert_eq!(channels(json!(2)), Ok(Essence::Audio { channels: 2 }));
        for absent in [json!({"param": "huge"}), json!({"param": "none"})] {
            assert_eq!(
                channels(absent),
                Err(Unresolved::Config { field: "channels" })
            );
        }
        let literal = |interlace: Value| {
            let entry = json!({"width": 1280, "height": 720, "interlace": interlace,
                "colorspace": "BT709", "transfer": "SDR"});
            geometry(&entry, "video/v210", &config, None)
        };
        let bff = literal(json!("bff"));
        assert!(matches!(
            bff,
            Ok(Essence::Video {
                scan: Scan::Bff,
                ..
            })
        ));
        for other in [json!("interlaced_tff"), Value::Null] {
            assert_eq!(
                literal(other),
                Err(Unresolved::Config { field: "interlace" })
            );
        }
    }

    // IS-04 requires a video flow definition's frame and colorspace, and
    // defaults a transfer characteristic it leaves out to SDR and an
    // interlace mode to progressive; libmxl's own definitions leave both
    // out. libmxl reads the frame as a number, so 1280.0 is 1280 wide.
    #[test]
    fn a_followed_geometry_takes_the_flows_frame_scan_and_colorimetry() {
        let follow = |def: Value, cap| {
            let def = def.to_string();
            geometry(
                &json!({"follow": "src"}),
                "video/v210a",
                &json!({}),
                Some((&def, cap)),
            )
        };
        let video = |width, scan, transfer: &str| Essence::Video {
            media_type: "video/v210a".into(),
            width,
            height: 720,
            scan,
            colorspace: "BT709".into(),
            transfer: transfer.into(),
        };
        let def = json!({"frame_width": 1280, "frame_height": 720, "colorspace": "BT709"});
        assert_eq!(
            follow(def.clone(), (1920, 1080)),
            Ok(video(1280, Scan::Progressive, "SDR"))
        );
        let full = json!({"frame_width": 1280.0, "frame_height": 720,
            "interlace_mode": "interlaced_bff", "colorspace": "BT709",
            "transfer_characteristic": "PQ"});
        assert_eq!(follow(full, (1280, 720)), Ok(video(1280, Scan::Bff, "PQ")));
        let refused = |def: Value, cap| match follow(def, cap) {
            Err(Unresolved::Follow(m)) => m.field,
            other => panic!("{other:?}"),
        };
        let with = |key: &str, value: Value| {
            let mut def = def.clone();
            def[key] = value;
            def
        };
        assert_eq!(refused(def.clone(), (1280, 576)), "frame_height");
        let bare = json!({"frame_width": 1280, "frame_height": 720});
        assert_eq!(refused(bare, (1920, 1080)), "colorspace");
        for (key, value) in [
            ("interlace_mode", json!("interlaced_psf")),
            ("transfer_characteristic", json!(7)),
        ] {
            assert_eq!(refused(with(key, value), (1920, 1080)), key);
        }
        let none = geometry(&json!({"follow": "src"}), "video/v210", &json!({}), None);
        assert!(matches!(
            none,
            Err(Unresolved::Follow(Mismatch {
                field: "follow",
                ..
            }))
        ));
    }
}
