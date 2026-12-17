//! Flow definitions an output's writer creates its flow from, and the
//! checks of a flow against what the runtime expects of it.

use std::fmt;

use mfdk_time::Rate;
use mxl_sys::{
    MXL_DATA_FORMAT_AUDIO, MXL_DATA_FORMAT_DATA, MXL_DATA_FORMAT_GRAIN_SIZE, MXL_DATA_FORMAT_VIDEO,
    mxlFlowConfigInfo,
};
use serde_json::{Value, json};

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

/// The tags of an output's write lateness W and earliest commit E.
const LATENESS_TAGS: [&str; 2] = [
    "urn:x-mfdk:write-lateness-ns",
    "urn:x-mfdk:earliest-commit-ns",
];

/// The definition of a flow a writer creates. For interlaced video `rate`
/// is the frame rate; libmxl runs the flow at the field rate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowDef {
    pub id: String,
    pub label: String,
    /// The IS-04 group hint, `<group>:<role>`.
    pub group_hint: String,
    /// The output's write lateness W and earliest commit E, in
    /// nanoseconds after a grain's end, as tags for downstream margins.
    pub lateness: Option<(u64, u64)>,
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
    ///     lateness: Some((38_000_000, 10_000_000)),
    ///     rate: Rate::new(48000, 1).unwrap(),
    ///     essence: Essence::Audio { channels: 2 },
    /// };
    /// assert!(def.to_json().contains(r#""channel_count":2"#));
    /// assert!(def.to_json().contains(r#""urn:x-mfdk:write-lateness-ns":["38000000"]"#));
    /// ```
    pub fn to_json(&self) -> String {
        let rate =
            json!({"numerator": self.rate.numerator(), "denominator": self.rate.denominator()});
        let mut def = json!({
            "id": self.id,
            "label": self.label,
            "description": self.label,
            "tags": {"urn:x-nmos:tag:grouphint/v1.0": [self.group_hint]},
            "parents": [],
        });
        if let Some((write, earliest)) = self.lateness {
            let tags = &mut def["tags"];
            for (tag, ns) in LATENESS_TAGS.into_iter().zip([write, earliest]) {
                tags[tag] = json!([ns.to_string()]);
            }
        }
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

/// The top-level fields in which two flow documents differ, in name order.
/// A document that is not a JSON object differs in every field. The write
/// lateness tags are left out: they describe the output's timing, not the
/// flow, so a moved value is the same flow.
pub fn differing_fields(ours: &str, theirs: &str) -> Vec<String> {
    let parse = |s: &str| match serde_json::from_str(s) {
        Ok(Value::Object(mut map)) => {
            if let Some(Value::Object(tags)) = map.get_mut("tags") {
                for tag in LATENESS_TAGS {
                    tags.remove(tag);
                }
            }
            map
        }
        _ => serde_json::Map::new(),
    };
    let (ours, theirs) = (parse(ours), parse(theirs));
    let mut fields: Vec<String> = ours
        .keys()
        .chain(theirs.keys())
        .filter(|k| ours.get(*k) != theirs.get(*k))
        .cloned()
        .collect();
    fields.sort();
    fields.dedup();
    fields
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

/// Checks a flow's configuration against an input of `format` on a domain
/// running at `domain`. A discrete input is read one grain per tick, so its
/// grain rate, libmxl's field rate for interlaced video, is the domain's.
/// A continuous input of another rate is read through `range_of`.
pub fn check_input(
    config: &mxlFlowConfigInfo,
    format: Format,
    domain: Rate,
) -> Result<(), Mismatch> {
    if config.common.format != format.mxl() {
        return Err(Mismatch {
            field: "format",
            expected: format.mxl().to_string(),
            found: config.common.format.to_string(),
        });
    }
    let rate = config.common.grainRate;
    let same = Rate::new(rate.numerator, rate.denominator).is_some_and(|r| r.same_as(domain));
    if format.discrete() && !same {
        return Err(Mismatch {
            field: "grain_rate",
            expected: format!("{}/{}", domain.numerator(), domain.denominator()),
            found: format!("{}/{}", rate.numerator, rate.denominator),
        });
    }
    Ok(())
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
            rate,
            essence,
        };
        serde_json::from_str(&def.to_json()).unwrap()
    }

    #[test]
    fn a_video_geometry_becomes_the_flow_documents_video_fields() {
        // libmxl takes interlaced video at 25/1 or 30000/1001 only.
        let v = def(
            rate(30000, 1001),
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

    #[test]
    fn the_write_lateness_is_not_part_of_the_definition() {
        let flow = |lateness, group_hint: &str| {
            FlowDef {
                id: "62f5ff9a-ea32-52b7-a860-675db9301c2d".into(),
                label: "f out".into(),
                group_hint: group_hint.into(),
                lateness,
                rate: rate(50, 1),
                essence: Essence::Data { max_bytes: 64 },
            }
            .to_json()
        };
        let ours = flow(Some((48_000_000, 30_000_000)), "f:out");
        let measured = flow(Some((49_000_000, 31_000_000)), "f:out");
        assert!(differing_fields(&ours, &measured).is_empty());
        assert!(differing_fields(&ours, &flow(None, "f:out")).is_empty());
        assert_eq!(differing_fields(&ours, &flow(None, "g:out")), ["tags"]);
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

    #[test]
    fn a_continuous_input_may_run_at_another_rate() {
        let audio = config(MXL_DATA_FORMAT_AUDIO, 48000, 1);
        assert_eq!(check_input(&audio, Format::Audio, rate(50, 1)), Ok(()));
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
}
