//! The activation object of a request, and TAI instants as strings.
//!
//! An instant is written as IS-05 writes one, `<seconds>:<nanoseconds>`
//! since the TAI epoch. A request asks for its apply point with an IS-05
//! activation object:
//!
//! | `mode` | `requested_time` | Apply point |
//! | --- | --- | --- |
//! | `activate_immediate` | none | the earliest the set can make, after the immediate commands before it |
//! | `activate_scheduled_absolute` | an instant | that instant |
//! | `activate_scheduled_relative` | a duration | that long after receipt |

pub use mfdk_describe::timing::parse_time;
use mfdk_replica::entry::Requested;
use serde_json::{Value, json};

/// The schema of an instant or a duration string.
pub const TIME_PATTERN: &str = "^[0-9]+:[0-9]+$";

/// The schema of the activation object, offering the activation modes
/// `modes`.
pub fn schema(modes: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": {
            "mode": {"enum": modes},
            "requested_time": {"type": ["string", "null"], "pattern": TIME_PATTERN},
        },
        "required": ["mode"],
        "additionalProperties": false,
    })
}

/// `ns` as `<seconds>:<nanoseconds>`.
pub fn format_time(ns: u64) -> String {
    format!("{}:{}", ns / 1_000_000_000, ns % 1_000_000_000)
}

/// When an activation object, valid against [`schema`], asks to apply;
/// no object asks for the earliest. A scheduled mode without a time
/// string that parses is an error.
pub fn requested(activation: Option<&Value>) -> Result<Requested, String> {
    let Some(a) = activation else {
        return Ok(Requested::Immediate);
    };
    let time = || {
        a["requested_time"]
            .as_str()
            .and_then(parse_time)
            .ok_or_else(|| "requested_time is no instant".to_string())
    };
    match a["mode"].as_str() {
        Some("activate_immediate") => Ok(Requested::Immediate),
        Some("activate_scheduled_absolute") => Ok(Requested::Absolute(time()?)),
        Some("activate_scheduled_relative") => Ok(Requested::Relative(time()?)),
        _ => Err("mode is no activation mode".into()),
    }
}

/// The activation object of a request, as a record carries it.
pub fn render(requested: Requested) -> Value {
    match requested {
        Requested::Immediate => json!({"mode": "activate_immediate", "requested_time": null}),
        Requested::Absolute(t) => {
            json!({"mode": "activate_scheduled_absolute", "requested_time": format_time(t)})
        }
        Requested::Relative(t) => {
            json!({"mode": "activate_scheduled_relative", "requested_time": format_time(t)})
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_instant_reads_and_writes_as_seconds_and_nanoseconds() {
        assert_eq!(parse_time("5:7"), Some(5_000_000_007));
        assert_eq!(format_time(5_000_000_007), "5:7");
        assert_eq!(parse_time("0:999999999"), Some(999_999_999));
        for bad in [
            "5",
            "5:",
            ":7",
            "5:1000000000",
            "-1:0",
            "5:+7",
            "99999999999:0",
            "5:0000000007",
        ] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
    }

    // Each mode maps to its request; a relative one stays relative, the
    // receiving replica converting it at receipt.
    #[test]
    fn each_mode_asks_for_its_apply_point() {
        let of = |v: Value| requested(Some(&v));
        assert_eq!(requested(None), Ok(Requested::Immediate));
        assert_eq!(
            of(json!({"mode": "activate_immediate"})),
            Ok(Requested::Immediate)
        );
        assert_eq!(
            of(json!({"mode": "activate_scheduled_absolute", "requested_time": "10:5"})),
            Ok(Requested::Absolute(10_000_000_005))
        );
        assert_eq!(
            of(json!({"mode": "activate_scheduled_relative", "requested_time": "0:20000000"})),
            Ok(Requested::Relative(20_000_000))
        );
        assert!(of(json!({"mode": "activate_scheduled_absolute"})).is_err());
        for r in [
            Requested::Immediate,
            Requested::Absolute(3),
            Requested::Relative(4),
        ] {
            assert_eq!(requested(Some(&render(r))), Ok(r));
        }
    }
}
