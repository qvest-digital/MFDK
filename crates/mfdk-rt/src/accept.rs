//! What a replica makes of an input's committed flow, off RT, where the
//! committed `InputFlow` observation applies.
//!
//! The entry carries the digest of the definition most engines read, and
//! the definition itself only where the leader reads that flow too. A
//! replica judges the media of a definition of that digest, the entry's
//! or its own flow's, and so judges alike with every other: the frame cap
//! first, then the geometry of each output that follows the input, then
//! the function's `accept`. A flow any of them refuses leaves the input
//! `Absent`. A replica holding no definition of the digest cannot judge,
//! and none of its reads of the input is the set's ([`Flow::Unjudged`]).
//!
//! ```text
//! committed digest D, a definition of digest D?
//!   the entry's ----------------------+
//!   else its own flow's -------------+--> media -> frame cap -> followed
//!   neither -> Unjudged                   geometry -> accept
//!                                         any refusal: Absent
//! ```

use mfdk_describe::describe::{Fill, FlowDef, Refuse};
use mfdk_mxl::flow::{Essence, Mismatch, black, digest, frame_of, geometry, media, sample_rate};
use mfdk_time::Rate;
use serde_json::{Value, json};

use crate::lane::{InputSpec, zeros};
use crate::params::Flow;

/// Why an input does not take its committed flow: it reads `Absent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// A flow outside the input's caps.
    Caps(Mismatch),
    /// The flow would change the geometry of an output that follows the
    /// input, whose flow keeps the geometry it was created with.
    ShapeChangeBreaking,
    /// The function's `accept` refused the flow.
    Accept(Refuse),
}

impl Refusal {
    /// The reason status and the log report.
    pub fn reason(&self) -> &str {
        match self {
            Refusal::Caps(m) => m.field,
            Refusal::ShapeChangeBreaking => "shape_change_breaking",
            Refusal::Accept(r) => &r.reason,
        }
    }
}

/// A replica's judgement of an input's committed flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judged {
    /// The flow the lane takes with the input's change.
    pub flow: Flow,
    /// Why the input does not take the flow; `None` when it does, or the
    /// replica could not judge it.
    pub refused: Option<Refusal>,
}

/// Judges input `spec`'s committed flow of digest `committed`, whose
/// definition the entry carries as `carried`, on a replica whose own flow
/// of the input has the definition `own`. `tick` is the domain's rate and
/// the indices a tick holds, which size a silence. `followed` are the flows' video
/// essences of the outputs created following the input, and `accept` the
/// function's `accept` for the input and the instance's configuration. A
/// definition of another digest is not judged, and every check, `accept`
/// included, sees the definition's [`media`] alone: copies of one flow may
/// differ in their other fields.
pub fn judge(
    spec: &InputSpec,
    tick: (Rate, u64),
    committed: u64,
    carried: Option<&str>,
    own: Option<&str>,
    followed: &[Essence],
    accept: impl FnOnce(&FlowDef) -> Result<(), Refuse>,
) -> Judged {
    judge_prepared(
        spec,
        tick,
        committed,
        (carried, own),
        followed,
        None,
        accept,
    )
}

/// As [`judge`], of the definition the entry carries or the replica's own,
/// with the black grain of the flow where `prepared` holds it, which takes
/// long to render.
pub fn judge_prepared(
    spec: &InputSpec,
    tick: (Rate, u64),
    committed: u64,
    (carried, own): (Option<&str>, Option<&str>),
    followed: &[Essence],
    prepared: Option<Vec<u8>>,
    accept: impl FnOnce(&FlowDef) -> Result<(), Refuse>,
) -> Judged {
    let of_committed = |def: &&str| digest(def) == committed;
    let Some(def) = carried.filter(of_committed).or(own.filter(of_committed)) else {
        return Judged {
            flow: Flow::Unjudged,
            refused: None,
        };
    };
    let def = media(def);
    let rate = match spec.format.discrete() {
        true => None,
        false => sample_rate(&def),
    };
    let flow = Flow::Judged {
        digest: committed,
        rate,
        frame: frame_of(&def),
        fill: match (spec.fill, rate) {
            (Fill::Black, _) => prepared.or_else(|| black(&def)).unwrap_or_default(),
            (Fill::Silence, Some(rate)) => zeros(tick, rate),
            _ => Vec::new(),
        },
    };
    Judged {
        flow,
        refused: refusal(spec, &def, followed, accept),
    }
}

fn refusal(
    spec: &InputSpec,
    def: &str,
    followed: &[Essence],
    accept: impl FnOnce(&FlowDef) -> Result<(), Refuse>,
) -> Option<Refusal> {
    if let Err(m) = spec.takes(def) {
        return Some(Refusal::Caps(m));
    }
    let cap = spec.frame.unwrap_or((u32::MAX, u32::MAX));
    let entry = json!({ "follow": spec.name });
    let changes = |e: &Essence| match e {
        Essence::Video { media_type, .. } => {
            geometry(&entry, media_type, &Value::Null, Some((def, cap))).as_ref() != Ok(e)
        }
        _ => false,
    };
    if followed.iter().any(changes) {
        return Some(Refusal::ShapeChangeBreaking);
    }
    let parsed = FlowDef(serde_json::from_str(def).unwrap_or(Value::Null));
    accept(&parsed).err().map(Refusal::Accept)
}

#[cfg(test)]
mod tests {
    use mfdk_mxl::flow::{Format, Scan};
    use mfdk_time::Rate;

    use super::*;

    fn spec(fill: Fill, frame: Option<(u32, u32)>) -> InputSpec {
        InputSpec {
            name: "in".into(),
            flow: "flow".into(),
            format: Format::Video,
            events: false,
            rate: Rate::new(50, 1).unwrap(),
            offset: 0,
            floor: None,
            fill,
            constant: vec![],
            channels: 0,
            formats: vec![],
            frame,
        }
    }

    fn def(width: u32) -> String {
        json!({"media_type": "video/v210", "frame_width": width, "frame_height": 2,
            "interlace_mode": "progressive", "colorspace": "BT709"})
        .to_string()
    }

    fn video(width: u32) -> Essence {
        Essence::Video {
            media_type: "video/v210".into(),
            width,
            height: 2,
            scan: Scan::Progressive,
            colorspace: "BT709".into(),
            transfer: "SDR".into(),
        }
    }

    /// A tick of one frame at the domain's 50 Hz.
    fn tick() -> (Rate, u64) {
        (Rate::new(50, 1).unwrap(), 1)
    }

    fn takes(_: &FlowDef) -> Result<(), Refuse> {
        Ok(())
    }

    // What an input's receiver announces it takes is what the lane takes:
    // another media type or channel count is refused by its field.
    #[test]
    fn a_flow_outside_the_announced_caps_is_refused() {
        let reason = |spec: &InputSpec, d: &str| {
            let judged = judge(spec, tick(), digest(d), Some(d), None, &[], takes);
            judged.refused.map(|r| r.reason().to_owned())
        };
        let mut video = spec(Fill::None, None);
        video.formats = vec!["video/v210a".into()];
        assert_eq!(reason(&video, &def(48)).as_deref(), Some("media_type"));
        video.formats.push("video/v210".into());
        assert_eq!(reason(&video, &def(48)), None);
        let mut audio = spec(Fill::None, None);
        (audio.format, audio.channels) = (Format::Audio, 2);
        let of = |n: u32| json!({"media_type": "audio/float32", "channel_count": n}).to_string();
        assert_eq!(reason(&audio, &of(1)).as_deref(), Some("channel_count"));
        assert_eq!(reason(&audio, &of(2)), None);
    }

    // The definition judged is the entry's, or else the replica's own
    // flow's, whichever has the committed digest. A replica holding
    // neither cannot judge.
    #[test]
    fn a_replica_judges_the_definition_of_the_committed_digest() {
        let (d48, d96) = (def(48), def(96));
        let black = |d: &str| Flow::Judged {
            digest: digest(&d48),
            rate: None,
            frame: Some((48, 2)),
            fill: mfdk_mxl::flow::black(d).unwrap(),
        };
        let s = spec(Fill::Black, None);
        let judged = |carried, own| judge(&s, tick(), digest(&d48), carried, own, &[], takes).flow;
        assert_eq!(judged(Some(&d48), None), black(&d48));
        assert_eq!(judged(Some(&d48), Some(&d96)), black(&d48));
        assert_eq!(judged(None, Some(&d48)), black(&d48));
        assert_eq!(judged(Some(&d96), Some(&d48)), black(&d48));
        assert_eq!(judged(Some(&d96), None), Flow::Unjudged);
        assert_eq!(judged(None, Some(&d96)), Flow::Unjudged);
        assert_eq!(judged(None, None), Flow::Unjudged);
        let d = digest(&d48);
        let constant = judge(
            &spec(Fill::Empty, None),
            tick(),
            d,
            Some(&d48),
            None,
            &[],
            takes,
        );
        let empty = Flow::Judged {
            digest: d,
            rate: None,
            frame: Some((48, 2)),
            fill: vec![],
        };
        assert_eq!(
            constant,
            Judged {
                flow: empty,
                refused: None
            }
        );
    }

    // A silence fill takes the committed definition's sample rate, and
    // zeros for the longest tick at it: 1601 or 1602 samples of 48 kHz at
    // 30000/1001, one more than the least.
    #[test]
    fn a_silence_is_sized_by_the_committed_definition() {
        let def = json!({"format": "urn:x-nmos:format:audio", "channel_count": 2,
            "sample_rate": {"numerator": 48_000}})
        .to_string();
        let audio = InputSpec {
            format: Format::Audio,
            channels: 2,
            ..spec(Fill::Silence, None)
        };
        let tick = (Rate::new(30_000, 1001).unwrap(), 1);
        let judged = judge(&audio, tick, digest(&def), Some(&def), None, &[], takes);
        let want = Flow::Judged {
            digest: digest(&def),
            rate: Rate::new(48_000, 1),
            frame: None,
            fill: vec![0; 1602 * 4],
        };
        assert_eq!(judged.flow, want);
    }

    // The frame cap refuses first, then a change of a followed output's
    // geometry, then the function's accept, which sees the definition.
    #[test]
    fn a_flow_is_refused_by_its_cap_a_followed_geometry_or_accept() {
        let d96 = def(96);
        let refused = |frame, followed: &[Essence], accept: fn(&FlowDef) -> Result<(), Refuse>| {
            judge(
                &spec(Fill::None, frame),
                tick(),
                digest(&d96),
                Some(&d96),
                None,
                followed,
                accept,
            )
            .refused
        };
        let odd = |f: &FlowDef| match f.0["frame_width"].as_u64() {
            Some(96) => Err(Refuse::new("width_96")),
            _ => Ok(()),
        };
        assert_eq!(refused(None, &[], takes), None);
        assert_eq!(refused(None, &[video(96)], takes), None);
        assert_eq!(
            refused(None, &[video(48)], takes),
            Some(Refusal::ShapeChangeBreaking)
        );
        assert_eq!(
            refused(None, &[], odd),
            Some(Refusal::Accept(Refuse::new("width_96")))
        );
        let capped = refused(Some((48, 2)), &[video(48)], odd).unwrap();
        assert_eq!(capped.reason(), "frame_width");
        let shape = refused(None, &[video(96), video(48)], odd).unwrap();
        assert_eq!(shape.reason(), "shape_change_breaking");
    }

    // The frame a tick reports is that of a refused flow too.
    #[test]
    fn a_refused_flow_keeps_its_frame() {
        let d = def(96);
        let spec = spec(Fill::None, Some((48, 2)));
        let judged = judge(&spec, tick(), digest(&d), Some(&d), None, &[], takes);
        assert!(judged.refused.is_some());
        let Flow::Judged { frame, .. } = judged.flow else {
            panic!("not judged");
        };
        assert_eq!(frame, Some((96, 2)));
    }

    // Two copies of one flow differ in the label and the lateness tags of
    // the output that wrote each. Replicas that each judge their own copy
    // judge one media: one digest, one black and one verdict, also from an
    // `accept` that would read a tag.
    #[test]
    fn copies_that_differ_only_in_tags_are_judged_alike() {
        let copy = |ns: &str| {
            let mut d: Value = serde_json::from_str(&def(48)).unwrap();
            d["label"] = json!(format!("written {ns}"));
            d["tags"] = json!({ "urn:x-mfdk:write-lateness-ns": [ns] });
            d.to_string()
        };
        let (a, b) = (copy("38000000"), copy("40000000"));
        assert_eq!(digest(&a), digest(&b));
        let late = |f: &FlowDef| match f.0["tags"]["urn:x-mfdk:write-lateness-ns"][0].as_str() {
            Some("40000000") => Err(Refuse::new("late")),
            _ => Ok(()),
        };
        let judged = |own: &str| {
            judge(
                &spec(Fill::Black, None),
                tick(),
                digest(&a),
                None,
                Some(own),
                &[],
                late,
            )
        };
        assert_eq!(judged(&a), judged(&b));
        assert_eq!(judged(&b).refused, None);
        assert_eq!(judged(&b).flow, judged(&def(48)).flow);
    }
}
