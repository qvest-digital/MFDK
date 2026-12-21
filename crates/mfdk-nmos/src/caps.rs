//! Receiver constraints after planning.
use serde_json::{Value, json};

const MEDIA: &str = "urn:x-nmos:cap:format:media_type";
const WIDTH: &str = "urn:x-nmos:cap:format:frame_width";
const HEIGHT: &str = "urn:x-nmos:cap:format:frame_height";
const CHANNELS: &str = "urn:x-nmos:cap:format:channel_count";

/// Resolved input caps restricted to declared formats.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Constraints {
    format: &'static str,
    formats: Vec<String>,
    frame: Option<(u32, u32)>,
    channels: Option<u32>,
}

fn positive(v: &Value) -> Option<u32> {
    u32::try_from(v.as_u64()?).ok().filter(|n| *n > 0)
}

impl Constraints {
    /// Resolve a descriptor input with its optional plan entry.
    pub fn resolve(input: &Value, planned: Option<&Value>) -> Option<Self> {
        let kind = input["kind"].as_str()?;
        let format = match kind {
            "video" => "urn:x-nmos:format:video",
            "audio" => "urn:x-nmos:format:audio",
            "data" | "event" => "urn:x-nmos:format:data",
            _ => return None,
        };
        let caps = if input["caps"] == "plan" {
            planned?
        } else {
            &input["caps"]
        };
        let formats = caps["formats"].as_array()?;
        let allowed = input["formats"].as_array()?;
        if allowed.iter().any(|f| {
            !f.as_str()
                .is_some_and(|s| mfdk_describe::describe::receiver_media_type(kind, s))
        }) || formats.is_empty()
            || formats.iter().any(|f| !allowed.contains(f))
        {
            return None;
        }
        let formats = formats
            .iter()
            .map(|f| f.as_str().map(str::to_owned))
            .collect::<Option<_>>()?;
        let frame = match caps.get("frame") {
            None => None,
            Some(f) if input["kind"] == "video" => {
                Some((positive(&f["width"])?, positive(&f["height"])?))
            }
            _ => return None,
        };
        let channels = match caps.get("channels") {
            None => None,
            Some(c) if input["kind"] == "audio" => Some(positive(c)?),
            _ => return None,
        };
        Some(Self {
            format,
            formats,
            frame,
            channels,
        })
    }

    /// The IS-04 format shared by the Receiver and matching Flows.
    pub fn format(&self) -> &'static str {
        self.format
    }

    /// The IS-04 Receiver caps.
    pub fn document(&self) -> Value {
        let mut set = json!({(MEDIA):{"enum":self.formats}});
        if let Some((w, h)) = self.frame {
            set[WIDTH] = json!({"maximum":w});
            set[HEIGHT] = json!({"maximum":h});
        }
        if let Some(n) = self.channels {
            set[CHANNELS] = json!({"enum":[n]});
        }
        json!({"media_types":self.formats,"constraint_sets":[set]})
    }

    /// Check the media fields of an MXL flow definition.
    ///
    /// ```
    /// use mfdk_nmos::caps::Constraints;
    /// use serde_json::json;
    /// let input = json!({"kind":"audio","formats":["audio/float32"],
    ///     "caps":{"formats":["audio/float32"],"channels":2}});
    /// let caps = Constraints::resolve(&input, None).unwrap();
    /// assert!(!caps.accepts(&json!({"format":caps.format(),"media_type":"audio/float32","channel_count":1})));
    /// ```
    pub fn accepts(&self, flow: &Value) -> bool {
        flow["format"] == self.format
            && self.formats.iter().any(|f| flow["media_type"] == *f)
            && self.frame.is_none_or(|(w, h)| {
                positive(&flow["frame_width"]).is_some_and(|x| x <= w)
                    && positive(&flow["frame_height"]).is_some_and(|y| y <= h)
            })
            && self
                .channels
                .is_none_or(|n| positive(&flow["channel_count"]) == Some(n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn formats_and_limits() {
        let mut input = json!({"kind":"video","formats":["video/v210","video/raw"],"caps":{"formats":["video/v210","video/raw"]}});
        let caps = Constraints::resolve(&input, None).unwrap();
        assert_eq!(caps.document()["media_types"], input["formats"]);
        assert_eq!(
            caps.document()["constraint_sets"][0][MEDIA]["enum"],
            input["formats"]
        );
        for bad in [
            json!({"formats":[]}),
            json!({"formats":["audio/float32"]}),
            json!({"formats":["video/raw"],"channels":2}),
            json!({"formats":["video/raw"],"frame":{"width":0,"height":10}}),
        ] {
            input["caps"] = bad;
            assert!(Constraints::resolve(&input, None).is_none());
        }
    }
}

/// Resolve a group hint by member name so family expansion order has no effect.
pub fn hint(port: &Value, member: &str) -> Option<String> {
    let group = port["group"].as_str().unwrap_or(member);
    let role = port["role"]
        .as_str()
        .unwrap_or(match port["kind"].as_str()? {
            "audio" => "Audio",
            "video" => "Video",
            "data" | "event" => "Data",
            _ => return None,
        });
    if [group, role]
        .into_iter()
        .any(|s| s.trim().is_empty() || s.contains(':'))
    {
        return None;
    }
    Some(format!("{group}:{role}"))
}

/// Receiver tags at the current margin.
pub(crate) fn receiver_tags(hint: &str, lateness_ns: i64, offset: u64) -> Value {
    json!({"urn:x-nmos:tag:grouphint/v1.0":[hint],
    "urn:x-mfdk:read-lateness-ns":[lateness_ns.to_string()],
    "urn:x-mfdk:read-offset":[offset.to_string()]})
}

#[cfg(test)]
mod groups {
    use super::*;
    #[test]
    fn member_names_and_roles() {
        let family = json!({"kind":"audio","namePattern":"mic-.*"});
        assert_eq!(hint(&family, "mic-2").unwrap(), "mic-2:Audio");
        assert_eq!(hint(&family, "mic-1").unwrap(), "mic-1:Audio");
        assert_eq!(
            hint(&json!({"kind":"video","group":"mix"}), "v").unwrap(),
            "mix:Video"
        );
        assert_eq!(hint(&json!({"kind":"event"}), "cue").unwrap(), "cue:Data");
        assert!(hint(&json!({"kind":"data","role":"a:b"}), "cue").is_none());
    }
    #[test]
    fn signed_read_lateness() {
        let tags = receiver_tags("mix:Audio", -38_000_000, 480);
        assert_eq!(tags["urn:x-mfdk:read-lateness-ns"], json!(["-38000000"]));
        assert_eq!(tags["urn:x-mfdk:read-offset"], json!(["480"]));
    }
}
