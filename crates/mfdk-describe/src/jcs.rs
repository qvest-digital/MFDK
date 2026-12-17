//! Canonical JSON as RFC 8785, the JSON Canonicalization Scheme (JCS),
//! defines it.
//!
//! Object members are sorted by the UTF-16 code units of their names,
//! strings are escaped as ECMAScript's `JSON.stringify` escapes them, and
//! a number is written as ECMAScript writes the IEEE 754 double that holds
//! it. No whitespace is written.
//!
//! RFC 8785 serializes doubles only. An integer that no double holds
//! exactly, such as `2^53 + 1`, has no canonical form and is refused, never
//! rounded. [`from_slice`] refuses an integer token beyond 64 bits, which
//! serde_json would read as a rounded double.
//!
//! A double whose magnitude lies between `2^53` and `1e21` is written as an
//! integer token, the shortest that reads back as the same double. Read
//! back by serde_json, a token that fits a `u64` or an `i64` becomes that
//! integer, which the writer refuses unless a double holds it exactly. So
//! the writer's own output in that band is not always accepted back: the
//! `u64` `2^63` is written `9223372036854776000`, which no double holds.
//! Values that stay within `2^53` in magnitude, as every integer of the
//! vocabulary's JSON form does, do not meet this.
//!
//! ```
//! use mfdk_describe::jcs;
//! use serde_json::json;
//!
//! let bytes = jcs::to_vec(&json!({"b": [1e30, 4.5], "a": "\u{20ac}"})).unwrap();
//! assert_eq!(bytes, "{\"a\":\"\u{20ac}\",\"b\":[1e+30,4.5]}".as_bytes());
//! ```

use serde_json::{Number, Value};
use std::fmt::{self, Write};

/// An integer that no IEEE 754 double holds exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InexactInteger(pub String);

impl fmt::Display for InexactInteger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "integer {} has no exact IEEE 754 double form", self.0)
    }
}

impl std::error::Error for InexactInteger {}

/// Reads JSON text as serde_json does, but refuses an integer token that
/// neither a `u64` nor an `i64` holds rather than rounding it to a double.
pub fn from_slice(bytes: &[u8]) -> Result<Value, String> {
    let value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    match wide_integer(bytes) {
        Some(token) => Err(InexactInteger(token).to_string()),
        None => Ok(value),
    }
}

/// The first integer token of valid JSON text beyond 64 bits.
fn wide_integer(bytes: &[u8]) -> Option<String> {
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                while bytes
                    .get(i)
                    .is_some_and(|b| matches!(b, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'))
                {
                    i += 1;
                }
                let token = std::str::from_utf8(&bytes[start..i]).expect("ASCII");
                if !token.contains(['.', 'e', 'E'])
                    && token.parse::<u64>().is_err()
                    && token.parse::<i64>().is_err()
                {
                    return Some(token.to_owned());
                }
            }
            _ => i += 1,
        }
    }
    None
}

/// The canonical UTF-8 bytes of `value`.
pub fn to_vec(value: &Value) -> Result<Vec<u8>, InexactInteger> {
    to_string(value).map(String::into_bytes)
}

/// The canonical text of `value`.
pub fn to_string(value: &Value) -> Result<String, InexactInteger> {
    let mut out = String::new();
    write_value(&mut out, value)?;
    Ok(out)
}

/// The ECMAScript `Number::toString` of `x`, as RFC 8785 writes numbers;
/// `None` for NaN and the infinities, which JSON cannot hold.
///
/// ```
/// use mfdk_describe::jcs::number;
///
/// assert_eq!(number(1e21).as_deref(), Some("1e+21"));
/// assert_eq!(number(0.000001).as_deref(), Some("0.000001"));
/// assert_eq!(number(-0.0).as_deref(), Some("0"));
/// assert_eq!(number(f64::NAN), None);
/// ```
pub fn number(x: f64) -> Option<String> {
    x.is_finite()
        .then(|| ryu_js::Buffer::new().format_finite(x).to_owned())
}

fn write_value(out: &mut String, value: &Value) -> Result<(), InexactInteger> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&number_token(n)?),
        Value::String(s) => write_string(out, s),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(out, item)?;
            }
            out.push(']');
        }
        Value::Object(members) => {
            let mut members: Vec<_> = members.iter().collect();
            members.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
            out.push('{');
            for (i, (name, member)) in members.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(out, name);
                out.push(':');
                write_value(out, member)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn number_token(n: &Number) -> Result<String, InexactInteger> {
    let inexact = || InexactInteger(n.to_string());
    let (magnitude, negative) = match (n.as_u64(), n.as_i64()) {
        (Some(u), _) => (u, false),
        (None, Some(i)) => (i.unsigned_abs(), true),
        // A float: serde_json holds only finite ones.
        _ => return n.as_f64().and_then(number).ok_or_else(inexact),
    };
    // A double holds an integer exactly when its odd part fits the 53-bit
    // significand.
    if magnitude != 0 && magnitude >> magnitude.trailing_zeros() >= 1 << 53 {
        return Err(inexact());
    }
    let x = magnitude as f64;
    number(if negative { -x } else { x }).ok_or_else(inexact)
}

fn write_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if c < '\u{20}' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn integer_tokens_beyond_64_bits_are_refused_not_rounded() {
        let wide = br#"{"a":"18446744073709551617","b":[18446744073709551617]}"#;
        let rounded: Value = serde_json::from_slice(wide).unwrap();
        assert_eq!(rounded["b"][0], 18446744073709551616.0);
        assert_eq!(
            from_slice(wide),
            Err("integer 18446744073709551617 has no exact IEEE 754 double form".to_owned())
        );
        assert_eq!(
            from_slice(br#"[-9223372036854775809]"#).unwrap_err(),
            "integer -9223372036854775809 has no exact IEEE 754 double form"
        );
        for fits in [
            &br#"{"\"1e99\\":[18446744073709551615,-9223372036854775808,-0,1e300]}"#[..],
            br#"[1.8446744073709552e19,18446744073709551617.0]"#,
        ] {
            assert_eq!(
                from_slice(fits).unwrap(),
                serde_json::from_slice::<Value>(fits).unwrap()
            );
        }
    }

    #[test]
    fn escapes_controls_quotes_and_backslashes_only() {
        let s = "\u{0}\u{8}\t\n\u{b}\u{c}\r\u{1f} \"\\/\u{7f}\u{2028}";
        assert_eq!(
            to_string(&json!(s)).unwrap(),
            "\"\\u0000\\b\\t\\n\\u000b\\f\\r\\u001f \\\"\\\\/\u{7f}\u{2028}\""
        );
    }

    #[test]
    fn sorts_members_by_utf16_code_units_not_utf8_bytes() {
        // U+10000 is the surrogate pair D800 DC00, below U+E000 in UTF-16,
        // above it in UTF-8.
        let v = json!({"\u{e000}": 1, "\u{10000}": 2, "z": 3});
        assert_eq!(
            to_string(&v).unwrap(),
            "{\"z\":3,\"\u{10000}\":2,\"\u{e000}\":1}"
        );
    }

    #[test]
    fn sorts_nested_objects_and_keeps_array_order() {
        let v = json!([{"b": 1, "a": {"d": 1, "c": 2}}, 3, 1]);
        assert_eq!(
            to_string(&v).unwrap(),
            "[{\"a\":{\"c\":2,\"d\":1},\"b\":1},3,1]"
        );
    }

    #[test]
    fn writes_integers_a_double_holds_and_refuses_the_rest() {
        let max_safe = (1u64 << 53) - 1;
        assert_eq!(to_string(&json!(max_safe)).unwrap(), "9007199254740991");
        assert_eq!(to_string(&json!(1u64 << 53)).unwrap(), "9007199254740992");
        assert_eq!(
            to_string(&json!(-(1i64 << 53))).unwrap(),
            "-9007199254740992"
        );
        assert!(to_string(&json!((1u64 << 53) + 1)).is_err());
        assert!(to_string(&json!(-(1i64 << 53) - 1)).is_err());
        assert!(to_string(&json!(u64::MAX)).is_err());
        // -2^63 is a power of two, so a double holds it; ECMAScript writes
        // its shortest digits.
        assert_eq!(to_string(&json!(i64::MIN)).unwrap(), "-9223372036854776000");
        assert_eq!(
            to_string(&json!(1u64 << 63)).unwrap(),
            "9223372036854776000"
        );
    }

    #[test]
    fn writes_fixed_notation_between_1e_minus_7_and_1e21() {
        assert_eq!(number(1e20).as_deref(), Some("100000000000000000000"));
        assert_eq!(number(1e-7).as_deref(), Some("1e-7"));
        assert_eq!(number(1.5e-7).as_deref(), Some("1.5e-7"));
        assert_eq!(number(123.456).as_deref(), Some("123.456"));
        assert_eq!(number(-2.5e25).as_deref(), Some("-2.5e+25"));
    }
}
