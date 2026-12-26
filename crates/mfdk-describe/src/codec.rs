//! The canonical encoding of a value of the vocabulary: state, command
//! arguments and parameters.
//!
//! A value has one encoding. It is the RFC 8785 canonical JSON of the value
//! with members sorted, every struct field equal to its default left out
//! and set items in ascending order. A state written before a defaulted
//! field existed therefore encodes, and decodes, like a state that holds
//! the field's default.
//!
//! [`encode`] takes a value in any member and item order, with defaulted
//! fields present or absent. [`decode`] takes only canonical bytes and
//! returns the value with every field present.
//!
//! ```
//! use mfdk_describe::codec;
//! use mfdk_describe::vocab::{Field, IntKind, Type};
//! use serde_json::json;
//!
//! let state = Type::Struct {
//!     fields: vec![
//!         Field::new("gain", Type::int(IntKind::I32)).with_default(json!(0)),
//!         Field::new("mute", Type::Bool).with_default(json!(false)),
//!     ],
//! };
//! let bytes = codec::encode(&state, &json!({"mute": true, "gain": 0})).unwrap();
//! assert_eq!(bytes, br#"{"mute":true}"#);
//! assert_eq!(codec::decode(&state, &bytes).unwrap(), json!({"gain": 0, "mute": true}));
//! ```

use crate::jcs;
use crate::vocab::{MAX_SAFE_INTEGER, Type, VocabError};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt;

/// The bound on the length of a state's canonical encoding that a function
/// declares when it names none: 1 MiB. [`encode`] and [`decode`] do not
/// check it.
pub const DEFAULT_MAX_STATE_BYTES: u64 = 1 << 20;

/// A value that is not a value of its type, or bytes that are not its
/// canonical encoding.
#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    /// Where in the value, as a JSON Pointer (RFC 6901).
    pub at: String,
    pub kind: ErrorKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ErrorKind {
    /// A type that breaks the vocabulary's rules (`Type::validate`).
    InvalidType(Box<VocabError>),
    /// Bytes that are not JSON.
    Syntax(String),
    /// A JSON value of another JSON type than the one named.
    Expected(&'static str),
    /// An integer outside the type's range.
    OutOfRange,
    /// A string or list longer than the type's `max_len`.
    TooLong,
    /// A string that is not one of the enum's values.
    UnknownValue,
    /// A value outside the field's allowed set.
    NotAllowed,
    /// A string that does not match [`UUID_PATTERN`](crate::vocab::UUID_PATTERN).
    MalformedId,
    /// A member that the struct does not declare.
    UnknownField,
    /// A field without a default that the value lacks.
    MissingField,
    /// A set item given twice.
    Repeated,
    /// Bytes of a value that differ from its canonical encoding.
    NonCanonical,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            ErrorKind::InvalidType(e) => write!(f, "invalid type: {e}")?,
            ErrorKind::Syntax(e) => write!(f, "not JSON: {e}")?,
            ErrorKind::Expected(json_type) => write!(f, "expected {json_type}")?,
            ErrorKind::OutOfRange => f.write_str("integer out of range")?,
            ErrorKind::TooLong => f.write_str("longer than max_len")?,
            ErrorKind::UnknownValue => f.write_str("not a value of the enum")?,
            ErrorKind::NotAllowed => f.write_str("not in the allowed set")?,
            ErrorKind::MalformedId => f.write_str("not an IS-04 resource id")?,
            ErrorKind::UnknownField => f.write_str("unknown field")?,
            ErrorKind::MissingField => f.write_str("missing field without a default")?,
            ErrorKind::Repeated => f.write_str("set item repeated")?,
            ErrorKind::NonCanonical => f.write_str("not the canonical encoding")?,
        }
        if self.at.is_empty() {
            return Ok(());
        }
        write!(f, " at `{}`", self.at)
    }
}

impl std::error::Error for Error {}

/// The configured group of type `ty` with every key present: a missing key
/// at its default, `null` for a function that offers no group. A key the
/// group does not offer is refused.
pub(crate) fn resolve(ty: Option<Type>, configured: &Value) -> Result<Value, Error> {
    let none = Value::Object(Map::new());
    match (ty, configured) {
        (None, Value::Null) => Ok(Value::Null),
        (None, v) => encode(&Type::Struct { fields: Vec::new() }, v).map(|_| Value::Null),
        (Some(ty), v) => {
            let v = if v.is_null() { &none } else { v };
            decode(&ty, &encode(&ty, v)?)
        }
    }
}

/// The canonical encoding of `value` as a value of `ty`.
pub fn encode(ty: &Type, value: &Value) -> Result<Vec<u8>, Error> {
    valid(ty)?;
    let (_, canonical) = normalize(ty, value)?;
    Ok(jcs::to_vec(&canonical).expect("the vocabulary holds only exact integers"))
}

/// The value whose canonical encoding as a value of `ty` is `bytes`, with
/// every field present.
pub fn decode(ty: &Type, bytes: &[u8]) -> Result<Value, Error> {
    valid(ty)?;
    let parsed = jcs::from_slice(bytes).map_err(|e| Error::here(ErrorKind::Syntax(e)))?;
    let (full, canonical) = normalize(ty, &parsed)?;
    if jcs::to_vec(&canonical).expect("the vocabulary holds only exact integers") != bytes {
        return Err(Error::here(ErrorKind::NonCanonical));
    }
    Ok(full)
}

/// Takes the fields declared `view = skip` out of `value`, a value of
/// `ty` as [`decode`] returns it, at every depth: the state a client
/// reads.
pub fn view(ty: &Type, value: &mut Value) {
    match (ty, value) {
        (Type::Struct { fields }, Value::Object(members)) => {
            for f in fields {
                if f.view_skip {
                    members.remove(&f.name);
                } else if let Some(v) = members.get_mut(&f.name) {
                    view(&f.ty, v);
                }
            }
        }
        (Type::List { item, .. } | Type::Set { item }, Value::Array(items)) => {
            items.iter_mut().for_each(|v| view(item, v));
        }
        (Type::Map { value: ty, .. }, Value::Object(members)) => {
            members.values_mut().for_each(|v| view(ty, v));
        }
        (Type::Option { item: ty } | Type::Named { ty, .. }, v) => view(ty, v),
        _ => {}
    }
}

/// Refuses a type outside the vocabulary's rules, whose values have no
/// one encoding: an option of an option encodes `None` and `Some(None)`
/// alike.
fn valid(ty: &Type) -> Result<(), Error> {
    ty.validate()
        .map_err(|e| Error::here(ErrorKind::InvalidType(Box::new(e))))
}

/// `value` with every field present and set items in order. Only called
/// on a validated type.
pub(crate) fn complete(ty: &Type, value: &Value) -> Result<Value, Error> {
    normalize(ty, value).map(|(full, _)| full)
}

/// The value with every field present, and the value as it is encoded.
fn normalize(ty: &Type, value: &Value) -> Result<(Value, Value), Error> {
    let scalar = |v: Value| Ok((v.clone(), v));
    match ty {
        Type::Int { .. } | Type::Idx => {
            let bounds = ty.int_bounds().expect("an integer type");
            scalar(integer(value, *bounds.start(), *bounds.end())?.into())
        }
        Type::Bool => match value {
            Value::Bool(b) => scalar((*b).into()),
            _ => Err(Error::here(ErrorKind::Expected("boolean"))),
        },
        Type::Rational => {
            let members = expect_object(value)?;
            if let Some(name) = members
                .keys()
                .find(|k| *k != "numerator" && *k != "denominator")
            {
                return Err(Error::here(ErrorKind::UnknownField).within(name));
            }
            let part = |name: &str, min: i64| {
                let v = members
                    .get(name)
                    .ok_or_else(|| Error::here(ErrorKind::MissingField).within(name))?;
                integer(v, min, MAX_SAFE_INTEGER).map_err(|e| e.within(name))
            };
            let numerator = part("numerator", -MAX_SAFE_INTEGER)?;
            let denominator = part("denominator", 1)?;
            scalar(serde_json::json!({"numerator": numerator, "denominator": denominator}))
        }
        Type::String { max_len } => {
            let s = expect_string(value)?;
            if s.chars().count() > *max_len as usize {
                return Err(Error::here(ErrorKind::TooLong));
            }
            scalar(value.clone())
        }
        Type::FlowId | Type::SourceId => {
            if !is_uuid(expect_string(value)?) {
                return Err(Error::here(ErrorKind::MalformedId));
            }
            scalar(value.clone())
        }
        Type::Enum { values } => {
            let s = expect_string(value)?;
            if !values.iter().any(|v| v == s) {
                return Err(Error::here(ErrorKind::UnknownValue));
            }
            scalar(value.clone())
        }
        Type::List { item, max_len } => {
            let items = expect_array(value)?;
            if items.len() > *max_len as usize {
                return Err(Error::here(ErrorKind::TooLong));
            }
            let (full, canonical) = items
                .iter()
                .enumerate()
                .map(|(i, v)| normalize(item, v).map_err(|e| e.within(&i.to_string())))
                .collect::<Result<(Vec<_>, Vec<_>), _>>()?;
            Ok((Value::Array(full), Value::Array(canonical)))
        }
        Type::Set { item } => {
            let mut items = expect_array(value)?
                .iter()
                .enumerate()
                .map(|(i, v)| complete(item, v).map_err(|e| e.within(&i.to_string())))
                .collect::<Result<Vec<_>, _>>()?;
            items.sort_by(set_order);
            if items.windows(2).any(|w| w[0] == w[1]) {
                return Err(Error::here(ErrorKind::Repeated));
            }
            scalar(Value::Array(items))
        }
        Type::Map {
            key,
            value: value_ty,
        } => {
            let mut full = Map::new();
            let mut canonical = Map::new();
            for (name, v) in expect_object(value)? {
                complete(key, &Value::String(name.clone())).map_err(|e| e.within(name))?;
                let (f, c) = normalize(value_ty, v).map_err(|e| e.within(name))?;
                full.insert(name.clone(), f);
                canonical.insert(name.clone(), c);
            }
            Ok((Value::Object(full), Value::Object(canonical)))
        }
        Type::Named { ty, .. } => normalize(ty, value),
        Type::Option { item } => match value {
            Value::Null => scalar(Value::Null),
            v => normalize(item, v),
        },
        Type::Struct { fields } => {
            let members = expect_object(value)?;
            if let Some(name) = members
                .keys()
                .find(|k| !fields.iter().any(|f| &f.name == *k))
            {
                return Err(Error::here(ErrorKind::UnknownField).within(name));
            }
            let mut full = Map::new();
            let mut canonical = Map::new();
            for field in fields {
                let default = match &field.default {
                    Some(d) => Some(complete(&field.ty, d).map_err(|e| e.within(&field.name))?),
                    None => None,
                };
                let (f, c) = match (members.get(&field.name), &default) {
                    (Some(v), _) => normalize(&field.ty, v).map_err(|e| e.within(&field.name))?,
                    (None, Some(d)) => (d.clone(), Value::Null),
                    (None, None) => {
                        return Err(Error::here(ErrorKind::MissingField).within(&field.name));
                    }
                };
                if field.rates.as_ref().is_some_and(|set| !set.contains(&f)) {
                    return Err(Error::here(ErrorKind::NotAllowed).within(&field.name));
                }
                if default.as_ref() != Some(&f) {
                    canonical.insert(field.name.clone(), c);
                }
                full.insert(field.name.clone(), f);
            }
            Ok((Value::Object(full), Value::Object(canonical)))
        }
    }
}

/// Integers ascending, strings by UTF-16 code units as RFC 8785 orders
/// member names.
fn set_order(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_i64().cmp(&y.as_i64()),
        (Value::String(x), Value::String(y)) => x.encode_utf16().cmp(y.encode_utf16()),
        _ => unreachable!("set items are integers or strings"),
    }
}

fn integer(value: &Value, min: i64, max: i64) -> Result<i64, Error> {
    let Value::Number(n) = value else {
        return Err(Error::here(ErrorKind::Expected("integer")));
    };
    match (n.as_i64(), n.as_u64()) {
        (Some(i), _) if (min..=max).contains(&i) => Ok(i),
        (Some(_), _) | (None, Some(_)) => Err(Error::here(ErrorKind::OutOfRange)),
        (None, None) => Err(Error::here(ErrorKind::Expected("integer"))),
    }
}

fn expect_string(value: &Value) -> Result<&str, Error> {
    value
        .as_str()
        .ok_or_else(|| Error::here(ErrorKind::Expected("string")))
}

fn expect_array(value: &Value) -> Result<&Vec<Value>, Error> {
    value
        .as_array()
        .ok_or_else(|| Error::here(ErrorKind::Expected("array")))
}

fn expect_object(value: &Value) -> Result<&Map<String, Value>, Error> {
    value
        .as_object()
        .ok_or_else(|| Error::here(ErrorKind::Expected("object")))
}

/// Whether `s` matches [`UUID_PATTERN`](crate::vocab::UUID_PATTERN).
pub(crate) fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            14 => matches!(b, b'1'..=b'5'),
            19 => matches!(b, b'8' | b'9' | b'a' | b'b'),
            _ => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
        })
}

/// A JSON Pointer reference token (RFC 6901): `~` as `~0`, `/` as `~1`.
pub fn escape_pointer(segment: &str) -> Cow<'_, str> {
    if segment.contains(['~', '/']) {
        Cow::Owned(segment.replace('~', "~0").replace('/', "~1"))
    } else {
        Cow::Borrowed(segment)
    }
}

impl Error {
    pub(crate) fn here(kind: ErrorKind) -> Self {
        Error {
            at: String::new(),
            kind,
        }
    }

    pub(crate) fn within(mut self, segment: &str) -> Self {
        self.at = format!("/{}{}", escape_pointer(segment), self.at);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A field skipped from the view goes at every depth: in the state, in
    // a struct a list holds, and under an option and a name; the rest is
    // as decode returns it.
    #[test]
    fn the_view_leaves_out_every_skipped_field() {
        let inner = Type::Named {
            name: "Ramp".into(),
            ty: Box::new(Type::Struct {
                fields: vec![
                    Field::new("to", Type::Bool).with_default(json!(false)),
                    Field::new("secret", Type::Bool)
                        .with_default(json!(false))
                        .with_view_skip(),
                ],
            }),
        };
        let ty = Type::Struct {
            fields: vec![
                Field::new(
                    "ramps",
                    Type::List {
                        item: Box::new(inner.clone()),
                        max_len: 4,
                    },
                )
                .with_default(json!([])),
                Field::new(
                    "last",
                    Type::Option {
                        item: Box::new(inner),
                    },
                )
                .with_default(Value::Null),
                Field::new("internal", Type::Bool)
                    .with_default(json!(false))
                    .with_view_skip(),
            ],
        };
        let bytes = br#"{"last":{"secret":true},"ramps":[{"to":true}]}"#;
        let mut v = decode(&ty, bytes).unwrap();
        view(&ty, &mut v);
        assert_eq!(v, json!({"last": {"to": false}, "ramps": [{"to": true}]}));
    }
    use crate::vocab::{Field, IntKind};
    use serde_json::json;

    fn err(ty: &Type, value: Value) -> Error {
        encode(ty, &value).unwrap_err()
    }

    fn list_of(item: Type) -> Type {
        Type::List {
            item: Box::new(item),
            max_len: 4,
        }
    }

    #[test]
    fn a_field_takes_only_a_value_of_its_allowed_set() {
        let rate = |n: i64| json!({"numerator": n, "denominator": 1});
        let ty = Type::Struct {
            fields: vec![
                Field::new("rate", Type::Rational)
                    .with_default(rate(50))
                    .with_rates(vec![rate(25), rate(50)]),
            ],
        };
        encode(&ty, &json!({"rate": rate(25)})).unwrap();
        encode(&ty, &json!({})).unwrap();
        let e = err(&ty, json!({"rate": rate(30)}));
        assert_eq!((e.kind, e.at.as_str()), (ErrorKind::NotAllowed, "/rate"));
    }

    #[test]
    fn integers_hold_their_range_and_refuse_floats() {
        let ty = Type::int_in(IntKind::U16, 1..=64);
        assert_eq!(encode(&ty, &json!(64)).unwrap(), b"64");
        assert_eq!(err(&ty, json!(0)).kind, ErrorKind::OutOfRange);
        assert_eq!(err(&ty, json!(65)).kind, ErrorKind::OutOfRange);
        assert_eq!(err(&ty, json!(1.0)).kind, ErrorKind::Expected("integer"));
        assert_eq!(err(&ty, json!("1")).kind, ErrorKind::Expected("integer"));
    }

    #[test]
    fn sixty_four_bit_integers_stop_at_the_largest_safe_integer() {
        let max = MAX_SAFE_INTEGER;
        for ty in [Type::int(IntKind::U64), Type::Idx] {
            assert_eq!(encode(&ty, &json!(max)).unwrap(), b"9007199254740991");
            assert_eq!(err(&ty, json!(max + 1)).kind, ErrorKind::OutOfRange);
            assert_eq!(err(&ty, json!(u64::MAX)).kind, ErrorKind::OutOfRange);
            assert_eq!(err(&ty, json!(-1)).kind, ErrorKind::OutOfRange);
            // 2^64 reads as no JSON the codec accepts, not as a rounded double.
            let wide = decode(&ty, b"18446744073709551616").unwrap_err();
            assert!(matches!(wide.kind, ErrorKind::Syntax(_)), "{wide}");
        }
        let ty = Type::int(IntKind::I64);
        assert_eq!(encode(&ty, &json!(-max)).unwrap(), b"-9007199254740991");
        assert_eq!(err(&ty, json!(-max - 1)).kind, ErrorKind::OutOfRange);
        assert_eq!(err(&ty, json!(i64::MIN)).kind, ErrorKind::OutOfRange);
    }

    #[test]
    fn rationals_keep_their_terms_and_need_a_positive_denominator() {
        let half = json!({"numerator": 2, "denominator": 4});
        assert_eq!(
            encode(&Type::Rational, &half).unwrap(),
            br#"{"denominator":4,"numerator":2}"#
        );
        let zero = json!({"numerator": 1, "denominator": 0});
        let e = err(&Type::Rational, zero);
        assert_eq!(
            (e.kind, e.at.as_str()),
            (ErrorKind::OutOfRange, "/denominator")
        );
        let missing = err(&Type::Rational, json!({"numerator": 1}));
        assert_eq!(missing.kind, ErrorKind::MissingField);
        let extra = json!({"numerator": 1, "denominator": 1, "d": 1});
        assert_eq!(err(&Type::Rational, extra).kind, ErrorKind::UnknownField);
    }

    #[test]
    fn strings_count_code_points() {
        let ty = Type::String { max_len: 2 };
        assert!(encode(&ty, &json!("\u{e9}\u{1f600}")).is_ok());
        assert_eq!(err(&ty, json!("abc")).kind, ErrorKind::TooLong);
    }

    #[test]
    fn ids_are_lowercase_hyphenated_uuids() {
        let id = "01234567-89ab-4cde-8f01-23456789abcd";
        assert!(encode(&Type::FlowId, &json!(id)).is_ok());
        let upper = id.to_uppercase();
        assert_eq!(
            err(&Type::SourceId, json!(upper)).kind,
            ErrorKind::MalformedId
        );
        let bare = id.replace('-', "");
        assert_eq!(err(&Type::FlowId, json!(bare)).kind, ErrorKind::MalformedId);
    }

    #[test]
    fn ids_take_versions_1_to_5_and_the_rfc_4122_variant() {
        for version in ['1', '5'] {
            for variant in ['8', '9', 'a', 'b'] {
                let id = format!("01234567-89ab-{version}cde-{variant}f01-23456789abcd");
                assert!(encode(&Type::FlowId, &json!(id)).is_ok(), "{id}");
            }
        }
        for id in [
            "01234567-89ab-0cde-8f01-23456789abcd",
            "01234567-89ab-6cde-8f01-23456789abcd",
            "01234567-89ab-4cde-7f01-23456789abcd",
            "01234567-89ab-4cde-cf01-23456789abcd",
            "00000000-0000-0000-0000-000000000000",
        ] {
            assert_eq!(
                err(&Type::SourceId, json!(id)).kind,
                ErrorKind::MalformedId,
                "{id}"
            );
        }
    }

    #[test]
    fn enums_take_only_their_values() {
        let ty = Type::Enum {
            values: vec!["tff".into(), "bff".into()],
        };
        assert_eq!(encode(&ty, &json!("bff")).unwrap(), br#""bff""#);
        assert_eq!(err(&ty, json!("progressive")).kind, ErrorKind::UnknownValue);
    }

    #[test]
    fn lists_keep_order_and_bound_their_length() {
        let ty = list_of(Type::int(IntKind::U8));
        assert_eq!(encode(&ty, &json!([3, 1, 2])).unwrap(), b"[3,1,2]");
        let e = err(&ty, json!([1, 2, 3, 4, 5]));
        assert_eq!(e.kind, ErrorKind::TooLong);
        let e = err(&ty, json!([1, 256]));
        assert_eq!((e.kind, e.at.as_str()), (ErrorKind::OutOfRange, "/1"));
    }

    #[test]
    fn sets_sort_and_refuse_repeats() {
        let ints = Type::Set {
            item: Box::new(Type::int(IntKind::I32)),
        };
        assert_eq!(encode(&ints, &json!([10, -1, 2])).unwrap(), b"[-1,2,10]");
        assert_eq!(err(&ints, json!([1, 1])).kind, ErrorKind::Repeated);
        let names = Type::Set {
            item: Box::new(Type::String { max_len: 4 }),
        };
        // U+10000 sorts before U+E000 in UTF-16 code units.
        let bytes = encode(&names, &json!(["\u{e000}", "\u{10000}", "b"])).unwrap();
        assert_eq!(bytes, "[\"b\",\"\u{10000}\",\"\u{e000}\"]".as_bytes());
    }

    #[test]
    fn maps_check_their_keys() {
        let ty = Type::Map {
            key: Box::new(Type::FlowId),
            value: Box::new(Type::Bool),
        };
        let e = err(&ty, json!({"not-an-id": true}));
        assert_eq!(
            (e.kind, e.at.as_str()),
            (ErrorKind::MalformedId, "/not-an-id")
        );
    }

    #[test]
    fn an_option_with_a_present_default_encodes_none_as_null() {
        let ty = Type::Struct {
            fields: vec![
                Field::new(
                    "limit",
                    Type::Option {
                        item: Box::new(Type::int(IntKind::U8)),
                    },
                )
                .with_default(json!(3)),
            ],
        };
        assert_eq!(encode(&ty, &json!({"limit": 3})).unwrap(), b"{}");
        assert_eq!(
            encode(&ty, &json!({"limit": null})).unwrap(),
            br#"{"limit":null}"#
        );
        assert_eq!(decode(&ty, b"{}").unwrap(), json!({"limit": 3}));
        assert_eq!(
            decode(&ty, br#"{"limit":null}"#).unwrap(),
            json!({"limit": null})
        );
    }

    #[test]
    fn structs_omit_defaults_at_every_depth_and_refuse_unknown_fields() {
        let ramp = Type::Struct {
            fields: vec![
                Field::new("to", Type::int(IntKind::I32)).with_default(json!(0)),
                Field::new("len", Type::int(IntKind::U32)).with_default(json!(0)),
            ],
        };
        let state = Type::Struct {
            fields: vec![
                Field::new("gain", list_of(ramp.clone())).with_default(json!([])),
                Field::new("ramp", ramp).with_default(json!({})),
            ],
        };
        let value = json!({"gain": [{"to": 0, "len": 0}, {"to": 5, "len": 0}], "ramp": {"len": 0}});
        assert_eq!(
            encode(&state, &value).unwrap(),
            br#"{"gain":[{},{"to":5}]}"#
        );
        let e = err(&state, json!({"ramp": {"from": 1}}));
        assert_eq!(
            (e.kind, e.at.as_str()),
            (ErrorKind::UnknownField, "/ramp/from")
        );
    }

    #[test]
    fn a_field_without_a_default_is_required() {
        let ty = Type::Struct {
            fields: vec![Field::new("ch", Type::int(IntKind::U16))],
        };
        assert_eq!(err(&ty, json!({})).kind, ErrorKind::MissingField);
        assert_eq!(encode(&ty, &json!({"ch": 0})).unwrap(), br#"{"ch":0}"#);
    }

    #[test]
    fn decode_refuses_every_encoding_but_the_canonical_one() {
        let ty = Type::Struct {
            fields: vec![
                Field::new("a", Type::int(IntKind::U8)).with_default(json!(0)),
                Field::new("b", Type::Bool).with_default(json!(false)),
            ],
        };
        assert_eq!(
            decode(&ty, br#"{"a":1,"b":true}"#).unwrap(),
            json!({"a": 1, "b": true})
        );
        for bytes in [
            &br#"{"b":true,"a":1}"#[..],
            br#"{"a":1, "b":true}"#,
            br#"{"a":1,"b":true} "#,
            br#"{"a":0,"b":true}"#,
            br#"{"a":2,"a":1,"b":true}"#,
        ] {
            assert_eq!(
                decode(&ty, bytes).unwrap_err().kind,
                ErrorKind::NonCanonical
            );
        }
        assert!(matches!(
            decode(&ty, b"{").unwrap_err().kind,
            ErrorKind::Syntax(_)
        ));
    }

    #[test]
    fn refuses_a_type_outside_the_vocabulary() {
        let set_of_bools = Type::Set {
            item: Box::new(Type::Bool),
        };
        let beyond_safe = Type::int_in(IntKind::U64, 0..=i64::MAX);
        let option_of_option = Type::Option {
            item: Box::new(Type::Option {
                item: Box::new(Type::Bool),
            }),
        };
        for (ty, value) in [
            (set_of_bools, json!([true, false])),
            (beyond_safe, json!((1u64 << 60) + 1)),
            (option_of_option, json!(null)),
        ] {
            let e = encode(&ty, &value).unwrap_err();
            assert!(matches!(e.kind, ErrorKind::InvalidType(_)), "{e}");
            let e = decode(&ty, b"null").unwrap_err();
            assert!(matches!(e.kind, ErrorKind::InvalidType(_)), "{e}");
        }
    }

    #[test]
    fn an_invalid_type_names_only_the_pointers_it_has() {
        let ty = Type::Struct {
            fields: vec![Field::new("x", Type::int_in(IntKind::U8, 0..=1)).with_default(json!(5))],
        };
        assert_eq!(
            encode(&ty, &json!({})).unwrap_err().to_string(),
            "invalid type: default is not a value of the type: integer out of range at `/x`"
        );
    }

    #[test]
    fn the_default_state_bound_is_one_mebibyte() {
        assert_eq!(DEFAULT_MAX_STATE_BYTES, 1_048_576);
    }

    #[test]
    fn pointers_escape_tilde_and_slash() {
        let ty = Type::Map {
            key: Box::new(Type::String { max_len: 8 }),
            value: Box::new(Type::Bool),
        };
        assert_eq!(err(&ty, json!({"a/b~c": 1})).at, "/a~1b~0c");
    }
}
