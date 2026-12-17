//! Properties of the canonical encoding and of canonical JSON over
//! generated types and values.

use mfdk_describe::vocab::{Field, IntKind, MAX_SAFE_INTEGER, Type};
use mfdk_describe::{codec, jcs};
use proptest::collection::{btree_set, vec};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::TestRunner;
use serde_json::{Map, Value, json};

/// Field names whose UTF-8 and UTF-16 orders differ.
const NAMES: [&str; 4] = ["a", "z", "\u{e000}", "\u{10000}"];

fn int_kind() -> impl Strategy<Value = IntKind> {
    prop::sample::select(vec![
        IntKind::U8,
        IntKind::U16,
        IntKind::U32,
        IntKind::U64,
        IntKind::I8,
        IntKind::I16,
        IntKind::I32,
        IntKind::I64,
    ])
}

/// Characters from the ASCII letters, the controls, the top of the basic
/// plane and beyond it.
fn text(max_len: usize) -> impl Strategy<Value = String> {
    let c = prop_oneof![
        proptest::char::range('a', 'z'),
        proptest::char::range('\u{0}', '\u{1f}'),
        proptest::char::range('\u{e000}', '\u{ffff}'),
        proptest::char::range('\u{10000}', '\u{10ffff}'),
    ];
    vec(c, 0..=max_len).prop_map(|cs| cs.into_iter().collect())
}

fn name_type() -> impl Strategy<Value = Type> {
    prop_oneof![
        (1u32..6).prop_map(|max_len| Type::String { max_len }),
        Just(Type::FlowId),
        Just(Type::SourceId),
        btree_set(text(3).prop_filter("non-empty", |s| !s.is_empty()), 1..4).prop_map(|values| {
            Type::Enum {
                values: values.into_iter().collect(),
            }
        }),
    ]
}

fn int_type() -> impl Strategy<Value = Type> {
    prop_oneof![
        int_kind().prop_map(Type::int),
        int_kind()
            .prop_flat_map(|k| (Just(k), k.bounds(), k.bounds()))
            .prop_map(|(k, a, b)| Type::int_in(k, a.min(b)..=a.max(b))),
        Just(Type::Idx),
    ]
}

fn leaf() -> impl Strategy<Value = Type> {
    prop_oneof![
        int_type(),
        Just(Type::Bool),
        Just(Type::Rational),
        name_type()
    ]
}

fn ty() -> impl Strategy<Value = Type> {
    leaf().prop_recursive(3, 32, 4, |inner| {
        prop_oneof![
            (inner.clone(), 1u32..4).prop_map(|(t, max_len)| Type::List {
                item: Box::new(t),
                max_len
            }),
            prop_oneof![int_type(), name_type()].prop_map(|t| Type::Set { item: Box::new(t) }),
            (name_type(), inner.clone()).prop_map(|(k, v)| Type::Map {
                key: Box::new(k),
                value: Box::new(v)
            }),
            inner
                .clone()
                .prop_filter("an option of an option", |t| !matches!(
                    t,
                    Type::Option { .. }
                ))
                .prop_map(|t| Type::Option { item: Box::new(t) }),
            struct_of(inner),
        ]
    })
}

/// A struct over generated field types, each field with or without a
/// default.
fn struct_of(field_type: impl Strategy<Value = Type>) -> impl Strategy<Value = Type> {
    vec(field_type, 0..=NAMES.len())
        .prop_flat_map(|types| {
            types
                .into_iter()
                .zip(NAMES)
                .map(|(t, name)| {
                    let default = prop_oneof![Just(None), value(&t).prop_map(Some)];
                    (Just(Field::new(name, t)), default)
                        .prop_map(|(f, d)| match d {
                            Some(d) => f.with_default(d),
                            None => f,
                        })
                        .boxed()
                })
                .collect::<Vec<_>>()
        })
        .prop_map(|fields| Type::Struct { fields })
}

/// A value of `ty`, members in any order, sets unsorted and defaulted
/// fields present or absent.
fn value(ty: &Type) -> BoxedStrategy<Value> {
    match ty {
        Type::Int { kind, range } => range
            .clone()
            .unwrap_or_else(|| kind.bounds())
            .prop_map(Value::from)
            .boxed(),
        Type::Idx => (0..=MAX_SAFE_INTEGER).prop_map(Value::from).boxed(),
        Type::Bool => any::<bool>().prop_map(Value::from).boxed(),
        Type::Rational => (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER, 1..=MAX_SAFE_INTEGER)
            .prop_map(|(n, d)| json!({"numerator": n, "denominator": d}))
            .boxed(),
        Type::String { max_len } => text(*max_len as usize).prop_map(Value::from).boxed(),
        Type::FlowId | Type::SourceId => (any::<[u8; 16]>(), 1..=5u8)
            .prop_map(|(mut b, version)| {
                b[6] = version << 4 | b[6] & 0x0f;
                b[8] = 0x80 | b[8] & 0x3f;
                let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
                let id = format!(
                    "{}-{}-{}-{}-{}",
                    &hex[..8],
                    &hex[8..12],
                    &hex[12..16],
                    &hex[16..20],
                    &hex[20..]
                );
                Value::from(id)
            })
            .boxed(),
        Type::Enum { values } => prop::sample::select(values.clone())
            .prop_map(Value::from)
            .boxed(),
        Type::List { item, max_len } => vec(value(item), 0..=*max_len as usize)
            .prop_map(Value::Array)
            .boxed(),
        Type::Set { item } => vec(value(item), 0..4)
            .prop_map(|items| {
                let mut distinct: Vec<Value> = Vec::new();
                for v in items {
                    if !distinct.contains(&v) {
                        distinct.push(v);
                    }
                }
                Value::Array(distinct)
            })
            .boxed(),
        Type::Map { key, value: v } => vec((value(key), value(v)), 0..4)
            .prop_map(|entries| {
                Value::Object(
                    entries
                        .into_iter()
                        .map(|(k, v)| (k.as_str().unwrap().to_owned(), v))
                        .collect(),
                )
            })
            .boxed(),
        Type::Named { ty, .. } => value(ty),
        Type::Option { item } => prop_oneof![Just(Value::Null), value(item)].boxed(),
        Type::Struct { fields } => fields
            .iter()
            .map(|f| {
                let name = f.name.clone();
                let present = value(&f.ty).prop_map(Some);
                let member = if f.default.is_some() {
                    prop_oneof![Just(None), present].boxed()
                } else {
                    present.boxed()
                };
                member.prop_map(move |v| v.map(|v| (name.clone(), v)))
            })
            .collect::<Vec<_>>()
            .prop_map(|members| Value::Object(members.into_iter().flatten().collect::<Map<_, _>>()))
            .boxed(),
    }
}

fn typed_value() -> impl Strategy<Value = (Type, Value)> {
    ty().prop_flat_map(|t| (Just(t.clone()), value(&t)))
}

/// Whether canonical JSON writes the finite double `x` as an integer
/// within `-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER` or as no integer at all.
/// ECMAScript writes a double below 1e21 without an exponent, and every
/// double beyond 2^53 is integral. Some of those integer tokens (the ones
/// serde_json reads as a 64-bit integer) come back as an integer no double
/// holds exactly, which the writer refuses. The band is excluded whole.
fn written_in_safe_range(x: f64) -> bool {
    x.abs() <= MAX_SAFE_INTEGER as f64 || x.abs() >= 1e21
}

fn double() -> impl Strategy<Value = f64> {
    any::<f64>().prop_filter("finite, written in the safe range", |x| {
        x.is_finite() && written_in_safe_range(*x)
    })
}

fn json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).prop_map(Value::from),
        double().prop_map(Value::from),
        text(6).prop_map(Value::from),
    ];
    leaf.prop_recursive(3, 32, 4, |inner| {
        prop_oneof![
            vec(inner.clone(), 0..4).prop_map(Value::Array),
            vec((text(4), inner), 0..4).prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

proptest! {
    #[test]
    fn decoding_and_encoding_round_trip((ty, v) in typed_value()) {
        ty.validate().unwrap();
        let bytes = codec::encode(&ty, &v).unwrap();
        let full = codec::decode(&ty, &bytes).unwrap();
        // Every field present and sets in order encode to the same bytes.
        prop_assert_eq!(&codec::encode(&ty, &full).unwrap(), &bytes);
        prop_assert_eq!(codec::decode(&ty, &codec::encode(&ty, &full).unwrap()).unwrap(), full);
        // The bytes are RFC 8785 canonical JSON.
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        prop_assert_eq!(jcs::to_vec(&parsed).unwrap(), bytes);
    }

    #[test]
    fn an_old_state_reads_with_a_new_defaulted_field(
        (old, v) in struct_of(ty()).prop_flat_map(|t| (Just(t.clone()), value(&t))),
        (added, default) in typed_value(),
    ) {
        let mut new = old.clone();
        let Type::Struct { fields } = &mut new else { unreachable!() };
        fields.push(Field::new("added", added.clone()).with_default(default.clone()));
        new.validate().unwrap();

        let bytes = codec::encode(&old, &v).unwrap();
        let read = codec::decode(&new, &bytes).unwrap();
        let full_default = codec::decode(&added, &codec::encode(&added, &default).unwrap()).unwrap();
        prop_assert_eq!(&read["added"], &full_default);
        prop_assert_eq!(codec::encode(&new, &read).unwrap(), bytes);
    }

    #[test]
    fn canonical_json_is_idempotent(v in json_value()) {
        let text = jcs::to_vec(&v).unwrap();
        let parsed: Value = serde_json::from_slice(&text).unwrap();
        prop_assert_eq!(jcs::to_vec(&parsed).unwrap(), text);
    }

    #[test]
    fn number_text_reads_back_as_the_same_double(x in any::<f64>().prop_filter("finite", |x| x.is_finite())) {
        let text = jcs::number(x).unwrap();
        prop_assert_eq!(text.parse::<f64>().unwrap(), if x == 0.0 { 0.0 } else { x });
    }
}

/// Every double `json_value` generates is written as text that reads back
/// and writes again unchanged. 1.3186146114979715e17 is written as an
/// integer that no double holds, which the writer refuses once read back.
#[test]
fn the_generator_writes_only_doubles_whose_text_reads_back() {
    let rereads = |x: f64| {
        let text = jcs::to_vec(&json!(x)).unwrap();
        let parsed: Value = serde_json::from_slice(&text).unwrap();
        jcs::to_vec(&parsed).as_ref() == Ok(&text)
    };
    assert!(!rereads(1.3186146114979715e17));
    let mut runner = TestRunner::deterministic();
    for _ in 0..100_000 {
        let x = double().new_tree(&mut runner).unwrap().current();
        assert!(rereads(x), "{x:e}");
    }
}
