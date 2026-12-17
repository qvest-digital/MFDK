//! YAML text of a JSON value. Strings are written double-quoted with JSON's
//! escapes, which YAML reads the same, so no string is read as another
//! type.

use serde_json::Value;
use std::fmt::Write;

/// The YAML block form of `value`, a map at the top.
pub fn to_string(value: &Value) -> String {
    let mut out = String::new();
    block(&mut out, value, 0);
    out
}

fn scalar(value: &Value) -> String {
    match value {
        Value::Object(o) if o.is_empty() => "{}".to_owned(),
        Value::Array(a) if a.is_empty() => "[]".to_owned(),
        other => other.to_string(),
    }
}

fn nested(value: &Value) -> bool {
    match value {
        Value::Object(o) => !o.is_empty(),
        Value::Array(a) => !a.is_empty(),
        _ => false,
    }
}

fn key(k: &str) -> String {
    let bare = !k.is_empty()
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && k.starts_with(|c: char| c.is_ascii_alphabetic());
    if bare {
        k.to_owned()
    } else {
        Value::from(k).to_string()
    }
}

fn block(out: &mut String, value: &Value, indent: usize) {
    let pad = " ".repeat(indent);
    match value {
        Value::Object(o) => {
            for (k, v) in o {
                if nested(v) {
                    writeln!(out, "{pad}{}:", key(k)).unwrap();
                    let inner = if v.is_array() { indent } else { indent + 2 };
                    block(out, v, inner);
                } else {
                    writeln!(out, "{pad}{}: {}", key(k), scalar(v)).unwrap();
                }
            }
        }
        Value::Array(a) => {
            for item in a {
                if nested(item) {
                    writeln!(out, "{pad}-").unwrap();
                    block(out, item, indent + 2);
                } else {
                    writeln!(out, "{pad}- {}", scalar(item)).unwrap();
                }
            }
        }
        other => writeln!(out, "{pad}{}", scalar(other)).unwrap(),
    }
}

#[cfg(test)]
mod tests {
    use super::to_string;
    use serde_json::json;

    #[test]
    fn strings_stay_strings_and_nesting_is_by_indent() {
        let value = json!({
            "a": "true", "b": true, "c": 1, "d": {}, "e": [],
            "f": {"g": ["x", {"h": null}]}, "i.j": "k: l",
        });
        assert_eq!(
            to_string(&value),
            "a: \"true\"\nb: true\nc: 1\nd: {}\ne: []\nf:\n  g:\n  - \"x\"\n  -\n    h: null\n\"i.j\": \"k: l\"\n"
        );
    }
}
