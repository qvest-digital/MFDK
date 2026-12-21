//! YAML text of a JSON value. Strings are written double-quoted with JSON's
//! escapes, which YAML reads the same, so no string is read as another
//! type.

use serde_json::Value;
use std::fmt::Write;

/// The YAML block form of `value`, a map at the top.
pub fn to_string(value: &Value) -> String {
    let mut out = String::new();
    block(&mut out, value, 0, None);
    out
}

/// [`to_string`] with the `description` the JSON Schema `schema` gives a
/// key written as a comment above it.
pub fn documented(value: &Value, schema: &Value) -> String {
    let mut out = String::new();
    block(&mut out, value, 0, Some(schema));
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

fn block(out: &mut String, value: &Value, indent: usize, schema: Option<&Value>) {
    let pad = " ".repeat(indent);
    match value {
        Value::Object(o) => {
            for (k, v) in o {
                let schema = schema.and_then(|s| s["properties"].get(k));
                if let Some(text) = schema.and_then(|s| s["description"].as_str()) {
                    for line in text.lines() {
                        writeln!(out, "{pad}# {line}").unwrap();
                    }
                }
                if nested(v) {
                    writeln!(out, "{pad}{}:", key(k)).unwrap();
                    let inner = if v.is_array() { indent } else { indent + 2 };
                    block(out, v, inner, schema.filter(|_| v.is_object()));
                } else {
                    writeln!(out, "{pad}{}: {}", key(k), scalar(v)).unwrap();
                }
            }
        }
        Value::Array(a) => {
            for item in a {
                if nested(item) {
                    writeln!(out, "{pad}-").unwrap();
                    block(out, item, indent + 2, None);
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
    use super::{documented, to_string};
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

    // values.yaml is where a reader of the chart looks for a key's meaning.
    #[test]
    fn a_described_key_carries_its_description_as_a_comment() {
        let value = json!({"a": {"b": 1, "c": [{"d": 2}]}, "e": 3});
        let schema = json!({"properties": {
            "a": {"description": "A.", "properties": {
                "b": {"description": "B,\nover two lines."},
                "c": {"items": {"properties": {"d": {"description": "D."}}}},
            }},
        }});
        assert_eq!(
            documented(&value, &schema),
            "# A.\na:\n  # B,\n  # over two lines.\n  b: 1\n  c:\n  -\n    d: 2\ne: 3\n"
        );
    }
}
