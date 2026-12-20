//! The `metrics` parameter group: what the runtime exports beyond its
//! fixed series. Every key is `roll`: it enters neither digest.
//!
//! ```text
//!   key                       offered to                change  default
//!   inputLatenessHistogram    a component with inputs   roll    false
//! ```

use crate::codec;
use crate::vocab::{Field, Type};
use serde_json::{Value, json};

/// The group's name in an instance's parameters.
pub const GROUP: &str = "metrics";

/// The group of a descriptor's component, `None` for one without inputs.
///
/// ```
/// use mfdk_describe::metrics::group;
/// use serde_json::json;
///
/// let with = json!({"components": [{"inputs": [{"name": "in"}]}]});
/// assert_eq!(group(&with).unwrap().default, Some(json!({"inputLatenessHistogram": false})));
/// assert!(group(&json!({"components": [{"inputs": []}]})).is_none());
/// ```
pub fn group(descriptor: &Value) -> Option<Field> {
    let inputs = descriptor["components"][0]["inputs"].as_array()?;
    if inputs.is_empty() {
        return None;
    }
    let histogram = Field::new("inputLatenessHistogram", Type::Bool)
        .with_default(false.into())
        .with_doc(
            "Whether each input exports mfdk_input_commit_lateness_seconds, a histogram of \
             19 series, beside its least lateness per window.",
        );
    let fields = vec![histogram];
    Some(
        Field::new(GROUP, Type::Struct { fields })
            .with_default(json!({"inputLatenessHistogram": false})),
    )
}

/// The configured group with every key at its value: `configured`
/// decoded by the group's type, a missing key at its default, `null` for
/// a component that takes none. A key the group does not offer is
/// refused.
pub fn resolve(descriptor: &Value, configured: &Value) -> Result<Value, codec::Error> {
    let Some(group) = group(descriptor) else {
        return match configured {
            Value::Null => Ok(Value::Null),
            _ => {
                codec::encode(&Type::Struct { fields: Vec::new() }, configured).map(|_| Value::Null)
            }
        };
    };
    let configured = match configured {
        Value::Null => json!({}),
        v => v.clone(),
    };
    let bytes = codec::encode(&group.ty, &configured)?;
    codec::decode(&group.ty, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor() -> Value {
        json!({"components": [{"inputs": [{"name": "in"}]}]})
    }

    #[test]
    fn the_histogram_is_off_unless_configured() {
        let d = descriptor();
        assert_eq!(
            resolve(&d, &Value::Null).unwrap(),
            json!({"inputLatenessHistogram": false})
        );
        let on = json!({"inputLatenessHistogram": true});
        assert_eq!(resolve(&d, &on).unwrap(), on);
        assert!(resolve(&d, &json!({"other": true})).is_err());
        let none = json!({"components": [{"inputs": []}]});
        assert_eq!(resolve(&none, &Value::Null).unwrap(), Value::Null);
        assert!(resolve(&none, &on).is_err());
    }
}
