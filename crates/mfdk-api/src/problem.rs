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
    (
        "unauthenticated",
        401,
        false,
        "The request carries no valid identity",
    ),
    (
        "forbidden",
        403,
        false,
        "The identity lacks the role the request needs",
    ),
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
    ("check", 422, false, "The command's check refused it"),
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
    ("internal", 500, false, "The server failed"),
    ("not_applied", 503, true, "No leader took the command"),
    ("not_serving", 503, true, "This replica serves no stream"),
    ("not_commitable", 503, true, "This replica takes no writes"),
    (
        "issuer_unreachable",
        503,
        true,
        "The identity provider cannot be reached",
    ),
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
    /// A problem with `code`; a code not in [`REGISTRY`] answers
    /// `internal`, naming it.
    pub fn new(code: &'static str) -> Problem {
        let (code, detail) = match registered(code) {
            Some(_) => (code, None),
            None => ("internal", Some(format!("unregistered problem {code}"))),
        };
        Problem {
            code,
            detail,
            fields: Map::new(),
        }
    }

    /// With `detail`; an `internal` keeps the detail it has before it.
    pub fn detail(mut self, detail: impl Into<String>) -> Problem {
        let detail = detail.into();
        self.detail = Some(match self.detail.take() {
            Some(before) if self.code == "internal" => format!("{before}: {detail}"),
            _ => detail,
        });
        self
    }

    /// The registered code.
    pub fn code(&self) -> &'static str {
        self.code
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
        entry(self.code).1
    }

    /// Whether resending the same request may succeed.
    pub fn retryable(&self) -> bool {
        entry(self.code).2
    }

    /// The `application/problem+json` body.
    pub fn body(&self) -> Value {
        let (code, status, retryable, title) = entry(self.code);
        let mut body = Map::new();
        body.insert("type".into(), json!(format!("urn:mfdk:problem:{code}")));
        body.insert("title".into(), json!(title));
        body.insert("status".into(), json!(status));
        body.insert("code".into(), json!(code));
        body.insert("retryable".into(), json!(retryable));
        if let Some(detail) = &self.detail {
            body.insert("detail".into(), json!(detail));
        }
        body.extend(self.fields.clone());
        Value::Object(body)
    }
}

fn registered(code: &str) -> Option<(&'static str, u16, bool, &'static str)> {
    REGISTRY.iter().copied().find(|e| e.0 == code)
}

/// The entry of `code`, or of `internal` when the code is not registered.
fn entry(code: &str) -> (&'static str, u16, bool, &'static str) {
    registered(code)
        .or_else(|| registered("internal"))
        .expect("internal is registered")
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

    // A code the registry lacks never panics and never answers an empty
    // 500: it is the registered `internal`, naming the code.
    #[test]
    fn an_unregistered_code_answers_internal() {
        let p = Problem::new("no_such_code");
        assert_eq!((p.code, p.status()), ("internal", 500));
        let body = p.body();
        assert_eq!(body["type"], "urn:mfdk:problem:internal");
        assert_eq!(body["title"], "The server failed");
        assert_eq!(body["detail"], "unregistered problem no_such_code");
        let detailed = Problem::new("no_such_code").detail("at submit").body();
        let both = "unregistered problem no_such_code: at submit";
        assert_eq!(detailed["detail"], both);
        let raw = Problem {
            code: "no_such_code",
            detail: None,
            fields: Map::new(),
        };
        assert_eq!(
            (raw.status(), raw.body()["code"].clone()),
            (500, json!("internal"))
        );
    }
}
