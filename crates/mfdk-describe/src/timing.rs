//! The MFDK's booking group `timing`, derived from a descriptor as the
//! mode keys `redundancy` are from its profile: the keys a booking sets
//! the timing of its ports with.
//!
//! ```text
//! timing                 where                      change    default
//!   raiseMs              a component with outputs   breaking  1
//!   aheadMs              a domain declaring ahead   breaking  0
//!   inputs.<entry>       each input or family
//!     offset             content offset, grains     breaking  offset.initial
//!     floorMs            margin floor, ms           roll      margin.floorMs, else none
//! ```
//!
//! A family takes one entry, named by the family, for every member. The
//! config hash takes the `breaking` keys, each only off its baseline
//! ([`hashed`]): each moves the write lateness or the earliest commit an
//! output publishes at its starting values.

use serde_json::{Map, Value, json};

use crate::codec;
use crate::vocab::{Field, IntKind, Type};

/// The group's name among a booking's parameters.
pub const GROUP: &str = "timing";

/// The raise allowance `raiseMs` a booking leaves out, in ms.
pub const RAISE_MS: u32 = 1;

/// The group of a descriptor's component, `None` for one without inputs,
/// outputs or a domain declaring `ahead`.
///
/// ```
/// use mfdk_describe::timing::group;
/// use serde_json::json;
///
/// let descriptor = json!({"components": [{
///     "domains": {"tick": {"ahead": {"maxMs": 40}}},
///     "inputs": [{"name": "in", "offset": {"initial": 2}, "margin": "auto"}],
///     "outputs": [{"name": "out"}],
/// }]});
/// let group = group(&descriptor).unwrap();
/// assert_eq!(
///     group.default,
///     Some(json!({
///         "raiseMs": 1,
///         "aheadMs": 0,
///         "inputs": {"in": {"offset": 2, "floorMs": null}},
///     }))
/// );
/// ```
pub fn group(descriptor: &Value) -> Option<Field> {
    let component = &descriptor["components"][0];
    let mut fields = Vec::new();
    if component["outputs"]
        .as_array()
        .is_some_and(|o| !o.is_empty())
    {
        fields.push(
            Field::new("raiseMs", Type::int(IntKind::U32))
                .with_default(RAISE_MS.into())
                .with_doc(
                    "The raise allowance Y in ms: how far a raise of the margin or the \
                     contact window may take an output's write lateness past its starting \
                     value, which its member flows publish as W_0 + Y. 0 allows no raise.",
                ),
        );
    }
    if let Some(max) = ahead_max_ms(descriptor) {
        let max = i64::try_from(max).unwrap_or(i64::MAX);
        fields.push(
            Field::new("aheadMs", Type::int_in(IntKind::U32, 0..=max))
                .with_default(0.into())
                .with_doc(
                    "How far ahead of the clock the domain writes, in ms, at most its \
                     declared ahead.maxMs. An immediate command takes effect this much \
                     later on the timeline.",
                ),
        );
    }
    let inputs: Vec<Field> = component["inputs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(input)
        .collect();
    if !inputs.is_empty() {
        fields.push(struct_field(
            "inputs",
            inputs,
            "Per declared input, by its name, or per family, by the family's name, \
             applying to every member of it.",
        ));
    }
    (!fields.is_empty())
        .then(|| struct_field(GROUP, fields, "The MFDK's timing keys of the booking."))
}

/// The keys of a declared input or family: its content offset and margin
/// floor, defaulting to the declared ones.
fn input(entry: &Value) -> Field {
    let floor = entry["margin"]["floorMs"]
        .as_u64()
        .map_or(Value::Null, Value::from);
    let fields = vec![
        Field::new("offset", Type::int(IntKind::U64))
            .with_default(entry["offset"]["initial"].as_u64().unwrap_or(0).into())
            .with_doc("The content offset in input grains, at least 0."),
        Field::new(
            "floorMs",
            Type::Option {
                item: Box::new(Type::int(IntKind::U32)),
            },
        )
        .with_default(floor)
        .with_doc("The margin floor in ms; none takes it from the input's flow."),
    ];
    let name = entry["name"].as_str().unwrap_or_default();
    struct_field(name, fields, "")
}

/// A struct field defaulting to its fields' defaults.
fn struct_field(name: &str, fields: Vec<Field>, doc: &str) -> Field {
    let default: Map<String, Value> = fields
        .iter()
        .map(|f| (f.name.clone(), f.default.clone().unwrap_or(Value::Null)))
        .collect();
    let field = Field::new(name, Type::Struct { fields }).with_default(Value::Object(default));
    if doc.is_empty() {
        field
    } else {
        field.with_doc(doc)
    }
}

/// The declared `ahead.maxMs` of the component's domain, if any.
pub fn ahead_max_ms(descriptor: &Value) -> Option<u64> {
    let domains = descriptor["components"][0]["domains"].as_object()?;
    // A component has one clock domain: describe and the schema refuse
    // any other count.
    let [domain] = domains.values().collect::<Vec<_>>()[..] else {
        return None;
    };
    domain["ahead"]["maxMs"].as_u64()
}

/// The booking's group `booked`, `null` where it sets none, checked
/// against the group of `descriptor` and with every key present. A
/// descriptor without a group takes none: `null`.
pub fn resolve(descriptor: &Value, booked: &Value) -> Result<Value, codec::Error> {
    let Some(group) = group(descriptor) else {
        return match booked {
            Value::Null => Ok(Value::Null),
            _ => codec::encode(&Type::Struct { fields: Vec::new() }, booked).map(|_| Value::Null),
        };
    };
    let booked = match booked {
        Value::Null => json!({}),
        v => v.clone(),
    };
    let bytes = codec::encode(&group.ty, &booked)?;
    codec::decode(&group.ty, &bytes)
}

/// What the config hash takes of the resolved `timing`: each breaking key,
/// only where it differs from its baseline (`raiseMs` 1, `aheadMs` 0, each
/// offset 0), so timing configured at the baseline hashes as none. The
/// declared `ahead.maxMs` is left out: it only bounds `aheadMs`, the
/// write-ahead a process runs at, so a domain that newly declares `ahead`,
/// configured at 0, keeps its hash. An offset is compared with 0, not
/// with its declared default, so a changed declared offset moves the hash.
/// `None` when nothing differs.
pub fn hashed(timing: &Value) -> Option<Value> {
    let mut hashed = Map::new();
    if timing["raiseMs"]
        .as_u64()
        .is_some_and(|ms| ms != u64::from(RAISE_MS))
    {
        hashed.insert("raiseMs".into(), timing["raiseMs"].clone());
    }
    if timing["aheadMs"].as_u64().is_some_and(|ms| ms != 0) {
        hashed.insert("aheadMs".into(), timing["aheadMs"].clone());
    }
    let offsets: Map<String, Value> = timing["inputs"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, keys)| keys["offset"].as_u64().is_some_and(|d| d != 0))
        .map(|(name, keys)| (name.clone(), keys["offset"].clone()))
        .collect();
    if !offsets.is_empty() {
        hashed.insert("offsets".into(), offsets.into());
    }
    (!hashed.is_empty()).then_some(Value::Object(hashed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(outputs: bool, ahead: bool) -> Value {
        let mut d = json!({"components": [{
            "domains": {"tick": {"depth": 1}},
            "inputs": [
                {"name": "a", "offset": {"initial": 0}, "margin": "auto"},
                {"name": "mics", "namePattern": "^mic-[0-9]$",
                 "offset": {"initial": 3}, "margin": {"floorMs": 20}},
            ],
            "outputs": [],
        }]});
        if outputs {
            d["components"][0]["outputs"] = json!([{"name": "out"}]);
        }
        if ahead {
            d["components"][0]["domains"]["tick"]["ahead"] = json!({"maxMs": 40});
        }
        d
    }

    fn keys(d: &Value) -> Vec<String> {
        let Some(Field {
            ty: Type::Struct { fields },
            ..
        }) = group(d)
        else {
            return Vec::new();
        };
        fields.into_iter().map(|f| f.name).collect()
    }

    // raiseMs only where an output publishes a write lateness, aheadMs only
    // where the domain may write ahead.
    #[test]
    fn a_key_is_offered_only_where_the_component_has_what_it_sets() {
        assert_eq!(keys(&descriptor(false, false)), ["inputs"]);
        assert_eq!(keys(&descriptor(true, false)), ["raiseMs", "inputs"]);
        assert_eq!(
            keys(&descriptor(true, true)),
            ["raiseMs", "aheadMs", "inputs"]
        );
        // aheadMs within the declared maximum of 40 ms only.
        let ahead = descriptor(true, true);
        assert!(resolve(&ahead, &json!({"aheadMs": 40})).is_ok());
        assert!(resolve(&ahead, &json!({"aheadMs": 41})).is_err());
        let none = json!({"components": [{"domains": {"tick": {}}, "inputs": [], "outputs": []}]});
        assert_eq!(group(&none), None);
    }

    // A family's members take its one entry; each default is the declared
    // value.
    #[test]
    fn each_input_entry_defaults_to_its_declared_offset_and_floor() {
        let resolved = resolve(&descriptor(true, false), &Value::Null).unwrap();
        assert_eq!(
            resolved,
            json!({
                "raiseMs": 1,
                "inputs": {
                    "a": {"offset": 0, "floorMs": null},
                    "mics": {"offset": 3, "floorMs": 20},
                },
            })
        );
    }

    #[test]
    fn a_booked_key_replaces_its_default_and_others_stay() {
        let booked = json!({"raiseMs": 0, "inputs": {"mics": {"floorMs": null}}});
        let resolved = resolve(&descriptor(true, false), &booked).unwrap();
        assert_eq!(resolved["raiseMs"], 0);
        assert_eq!(
            resolved["inputs"]["mics"],
            json!({"offset": 3, "floorMs": null})
        );
        assert_eq!(
            resolved["inputs"]["a"],
            json!({"offset": 0, "floorMs": null})
        );
    }

    // A key the component does not offer, a negative offset and a port that
    // is no declared entry are refused, so a booking cannot set what nothing
    // reads.
    #[test]
    fn a_key_outside_the_group_or_its_types_is_refused() {
        let d = descriptor(true, false);
        assert!(resolve(&d, &json!({"aheadMs": 10})).is_err());
        assert!(resolve(&d, &json!({"inputs": {"a": {"offset": -1}}})).is_err());
        assert!(resolve(&d, &json!({"inputs": {"mic-1": {"offset": 1}}})).is_err());
        let none = json!({"components": [{"domains": {"tick": {}}, "inputs": [], "outputs": []}]});
        assert_eq!(resolve(&none, &json!({})), Ok(Value::Null));
        assert!(resolve(&none, &json!({"raiseMs": 1})).is_err());
    }

    // The breaking keys enter the hash; the roll key floorMs and the
    // declared maximum do not. A domain that newly declares ahead, or
    // declares another maximum, configured at 0 keeps its hash: at 0
    // nothing writes ahead.
    #[test]
    fn the_hash_takes_the_breaking_keys_only() {
        let d = descriptor(true, true);
        let base = resolve(&d, &Value::Null).unwrap();
        let hashed = |configured: Value| hashed(&resolve(&d, &configured).unwrap());
        assert_eq!(
            hashed(json!({"inputs": {"a": {"floorMs": 9}}})),
            super::hashed(&base)
        );
        for configured in [
            json!({"raiseMs": 2}),
            json!({"aheadMs": 5}),
            json!({"inputs": {"mics": {"offset": 4}}}),
        ] {
            assert_ne!(
                hashed(configured.clone()),
                super::hashed(&base),
                "{configured}"
            );
        }
        let mut wider = d.clone();
        wider["components"][0]["domains"]["tick"]["ahead"]["maxMs"] = json!(41);
        assert_eq!(
            super::hashed(&resolve(&wider, &Value::Null).unwrap()),
            super::hashed(&base)
        );
        let behind = descriptor(true, false);
        let at_clock = resolve(&behind, &Value::Null).unwrap();
        assert_eq!(super::hashed(&at_clock), super::hashed(&base));
    }

    // Timing at the baseline, raiseMs 1, aheadMs 0 and every offset 0,
    // with or without a declared maximum, hashes nothing, as an instance
    // configured before the timing keys did; any one key off it hashes. An
    // offset is compared with 0, so a declared offset of 3 hashes, and
    // configuring it back to 0 hashes nothing.
    #[test]
    fn only_a_key_off_its_baseline_is_hashed() {
        let mut d = descriptor(true, false);
        d["components"][0]["inputs"][1]["offset"]["initial"] = json!(0);
        let hashed = |d: &Value, configured: Value| hashed(&resolve(d, &configured).unwrap());
        assert_eq!(hashed(&d, Value::Null), None);
        assert_eq!(
            hashed(&d, json!({"raiseMs": 2})),
            Some(json!({"raiseMs": 2}))
        );
        let shifted = json!({"inputs": {"a": {"offset": 2}}});
        assert_eq!(hashed(&d, shifted), Some(json!({"offsets": {"a": 2}})));
        let declared = descriptor(true, false);
        assert_eq!(
            hashed(&declared, Value::Null),
            Some(json!({"offsets": {"mics": 3}}))
        );
        assert_eq!(
            hashed(&declared, json!({"inputs": {"mics": {"offset": 0}}})),
            None
        );
        let ahead = descriptor(true, true);
        assert_eq!(
            hashed(&ahead, json!({"inputs": {"mics": {"offset": 0}}})),
            None
        );
        assert_eq!(hashed(&json!({}), Value::Null), None);
    }
}
