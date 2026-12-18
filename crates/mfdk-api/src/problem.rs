//! Problem details (RFC 9457) and the one registry of their codes.
//!
//! Every error the API answers is a problem whose `type` is
//! `urn:mfdk:problem:<code>`, with the HTTP status, a stable `code`,
//! whether resending the same request may succeed (`retryable`), and the
//! fields the code needs.

use mfdk_replica::entry::CommandId;
use serde_json::{Map, Value, json};

use crate::activation::format_time;

/// Each code the API answers: its status, whether a resend may succeed,
/// and its title.
pub const REGISTRY: &[(&str, u16, bool, &str)] = &[
    ("malformed", 400, false, "The request is malformed"),
    ("not_found", 404, false, "No such command or record"),
    (
        "method_not_allowed",
        405,
        false,
        "The path takes another method",
    ),
    (
        "too_late",
        409,
        false,
        "The command applies before the cancel",
    ),
    (
        "command_unavailable",
        409,
        true,
        "The command is not enabled on every replica yet",
    ),
    (
        "too_large",
        413,
        false,
        "The request is larger than an envelope may be",
    ),
    (
        "schema",
        422,
        false,
        "The request does not match its schema",
    ),
    (
        "too_soon",
        422,
        false,
        "The requested instant is before the earliest",
    ),
    (
        "too_far_ahead",
        422,
        false,
        "The requested instant is too far ahead",
    ),
    (
        "expired",
        422,
        false,
        "The command would apply after it expires",
    ),
    (
        "idempotency_mismatch",
        422,
        false,
        "The key was used for another request",
    ),
    (
        "idempotency_expired",
        422,
        false,
        "The key is older than its retention",
    ),
    (
        "refused_at_apply",
        422,
        false,
        "The reducer refused the command",
    ),
    (
        "locked",
        423,
        false,
        "A scheduled command locks a key the command sets",
    ),
    (
        "schedule_full",
        429,
        true,
        "The schedule holds as many commands as it may",
    ),
    (
        "too_many_in_flight",
        429,
        true,
        "The connection has 64 commands unanswered",
    ),
    ("not_applied", 503, true, "No leader took the command"),
];

/// A problem the API answers with.
#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    /// A code of [`REGISTRY`].
    pub code: &'static str,
    /// What went wrong in this request.
    pub detail: Option<String>,
    /// The fields the code needs.
    pub fields: Map<String, Value>,
}

impl Problem {
    /// A problem with `code`, which must be in [`REGISTRY`].
    pub fn new(code: &'static str) -> Problem {
        debug_assert!(entry(code).is_some(), "unregistered code {code}");
        Problem {
            code,
            detail: None,
            fields: Map::new(),
        }
    }

    /// With `detail`.
    pub fn detail(mut self, detail: impl Into<String>) -> Problem {
        self.detail = Some(detail.into());
        self
    }

    /// With the field `name` set to `value`.
    pub fn with(mut self, name: &str, value: Value) -> Problem {
        self.fields.insert(name.into(), value);
        self
    }

    /// `too_soon`, naming the earliest instant in TAI ns.
    pub fn too_soon(earliest: u64) -> Problem {
        Problem::new("too_soon").with("earliest", json!(format_time(earliest)))
    }

    /// `locked` by the pending command `by`, applying at `at` in TAI ns.
    pub fn locked(by: CommandId, at: u64) -> Problem {
        Problem::new("locked")
            .with("pending", json!(crate::id_string(by)))
            .with("activation_time", json!(format_time(at)))
    }

    /// The HTTP status.
    pub fn status(&self) -> u16 {
        entry(self.code).map_or(500, |e| e.1)
    }

    /// Whether resending the same request may succeed.
    pub fn retryable(&self) -> bool {
        entry(self.code).is_some_and(|e| e.2)
    }

    /// The `application/problem+json` body.
    pub fn body(&self) -> Value {
        let (_, status, retryable, title) = entry(self.code).unwrap_or(("", 500, false, ""));
        let mut body = Map::new();
        body.insert(
            "type".into(),
            json!(format!("urn:mfdk:problem:{}", self.code)),
        );
        body.insert("title".into(), json!(title));
        body.insert("status".into(), json!(status));
        body.insert("code".into(), json!(self.code));
        body.insert("retryable".into(), json!(retryable));
        if let Some(detail) = &self.detail {
            body.insert("detail".into(), json!(detail));
        }
        body.extend(self.fields.clone());
        Value::Object(body)
    }
}

fn entry(code: &str) -> Option<(&'static str, u16, bool, &'static str)> {
    REGISTRY.iter().copied().find(|e| e.0 == code)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every code is registered once, with a 4xx or 5xx status.
    #[test]
    fn each_code_is_registered_once_with_an_error_status() {
        for (i, (code, status, _, title)) in REGISTRY.iter().enumerate() {
            assert!((400..600).contains(status), "{code}");
            assert!(!title.is_empty() && title.is_ascii(), "{code}");
            assert!(REGISTRY[i + 1..].iter().all(|e| e.0 != *code), "{code}");
        }
    }

    #[test]
    fn a_body_carries_type_code_status_retryable_and_its_fields() {
        let p = Problem::locked(CommandId([1; 16]), 5_000_000_007).detail("held");
        assert_eq!(p.status(), 423);
        assert_eq!(
            p.body(),
            json!({
                "type": "urn:mfdk:problem:locked",
                "title": "A scheduled command locks a key the command sets",
                "status": 423,
                "code": "locked",
                "retryable": false,
                "detail": "held",
                "pending": "01010101010101010101010101010101",
                "activation_time": "5:7",
            })
        );
        assert!(Problem::new("not_applied").retryable());
    }
}
