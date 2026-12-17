//! One golden file per vocabulary type, holding both renderings, and a
//! check that each JSON Schema accepts and refuses what the codec accepts
//! and refuses, but for integral floats such as `1.0`, which the schema
//! admits and the codec refuses.
//!
//! `MFDK_BLESS=1 cargo test` rewrites the golden files.

use mfdk_describe::codec;
use mfdk_describe::describe::{Mode, Profile};
use mfdk_describe::vocab::{self, Change, Docs, Field, IntKind, MAX_SAFE_INTEGER, Type};
use serde_json::{Value, json};
use std::path::PathBuf;

struct Case {
    name: &'static str,
    ty: Type,
    valid: Vec<Value>,
    invalid: Vec<Value>,
}

const ID: &str = "01234567-89ab-4cde-8f01-23456789abcd";

fn cases() -> Vec<Case> {
    let max = MAX_SAFE_INTEGER;
    let int = |name, kind, valid: Vec<Value>, invalid: Vec<Value>| Case {
        name,
        ty: Type::int(kind),
        valid,
        invalid,
    };
    vec![
        int(
            "u8",
            IntKind::U8,
            vec![json!(0), json!(255)],
            vec![json!(-1), json!(256), json!("1")],
        ),
        Case {
            name: "u16",
            ty: Type::int_in(IntKind::U16, 1..=64),
            valid: vec![json!(1), json!(64)],
            invalid: vec![json!(0), json!(65)],
        },
        int(
            "u32",
            IntKind::U32,
            vec![json!(u32::MAX)],
            vec![json!(u64::from(u32::MAX) + 1)],
        ),
        int(
            "u64",
            IntKind::U64,
            vec![json!(0), json!(max)],
            vec![json!(max + 1), json!(-1)],
        ),
        int(
            "i8",
            IntKind::I8,
            vec![json!(-128), json!(127)],
            vec![json!(128)],
        ),
        int(
            "i16",
            IntKind::I16,
            vec![json!(i16::MIN), json!(i16::MAX)],
            vec![json!(i16::MAX as i32 + 1)],
        ),
        int(
            "i32",
            IntKind::I32,
            vec![json!(i32::MIN), json!(i32::MAX)],
            vec![json!(i32::MAX as i64 + 1)],
        ),
        int(
            "i64",
            IntKind::I64,
            vec![json!(-max), json!(max)],
            vec![json!(max + 1), json!(-max - 1)],
        ),
        Case {
            name: "bool",
            ty: Type::Bool,
            valid: vec![json!(true), json!(false)],
            invalid: vec![json!(0), json!(null)],
        },
        Case {
            name: "rational",
            ty: Type::Rational,
            valid: vec![
                json!({"numerator": 30000, "denominator": 1001}),
                json!({"numerator": -1, "denominator": 2}),
            ],
            invalid: vec![
                json!({"numerator": 1, "denominator": 0}),
                json!({"numerator": 1}),
                json!({"numerator": 1, "denominator": 1, "scale": 1}),
                json!([1, 2]),
            ],
        },
        Case {
            name: "idx",
            ty: Type::Idx,
            valid: vec![json!(0), json!(max)],
            invalid: vec![json!(-1), json!(max + 1)],
        },
        Case {
            name: "string",
            ty: Type::String { max_len: 4 },
            valid: vec![
                json!(""),
                json!("abcd"),
                json!("\u{e9}\u{e9}\u{e9}\u{1f600}"),
            ],
            invalid: vec![json!("abcde"), json!(1)],
        },
        Case {
            name: "flow-id",
            ty: Type::FlowId,
            valid: vec![json!(ID)],
            invalid: vec![
                json!(ID.to_uppercase()),
                json!("flow"),
                json!("01234567-89ab-0cde-8f01-23456789abcd"),
                json!("01234567-89ab-4cde-cf01-23456789abcd"),
            ],
        },
        Case {
            name: "source-id",
            ty: Type::SourceId,
            valid: vec![json!(ID)],
            invalid: vec![json!(ID.replace('-', "")), json!(null)],
        },
        Case {
            name: "enum",
            ty: Type::Enum {
                values: vec!["progressive".into(), "tff".into(), "bff".into()],
            },
            valid: vec![json!("tff")],
            invalid: vec![json!("TFF"), json!(0)],
        },
        Case {
            name: "list",
            ty: Type::List {
                item: Box::new(Type::int(IntKind::U8)),
                max_len: 3,
            },
            valid: vec![json!([]), json!([3, 1, 2])],
            invalid: vec![json!([1, 2, 3, 4]), json!([256]), json!({})],
        },
        Case {
            name: "set",
            ty: Type::Set {
                item: Box::new(Type::String { max_len: 8 }),
            },
            valid: vec![json!([]), json!(["b", "a"])],
            invalid: vec![json!(["a", "a"]), json!([1])],
        },
        Case {
            name: "map",
            ty: Type::Map {
                key: Box::new(Type::Enum {
                    values: vec!["left".into(), "right".into()],
                }),
                value: Box::new(Type::int(IntKind::U8)),
            },
            valid: vec![json!({}), json!({"right": 2, "left": 1})],
            invalid: vec![json!({"up": 1}), json!({"left": 256})],
        },
        Case {
            name: "option",
            ty: Type::Option {
                item: Box::new(Type::int(IntKind::U8)),
            },
            valid: vec![json!(null), json!(3)],
            invalid: vec![json!(256), json!("3")],
        },
        Case {
            name: "struct",
            ty: Type::Struct {
                fields: vec![
                    Field::new("ch", Type::int(IntKind::U16)).with_doc("Channel index."),
                    Field::new("gain", Type::int_in(IntKind::I32, -9600..=2400))
                        .with_default(json!(0))
                        .with_change(Change::Key)
                        .with_doc("Gain in 1/256 dB."),
                    Field::new("mute", Type::Bool).with_default(json!(false)),
                ],
            },
            valid: vec![
                json!({"ch": 1}),
                json!({"mute": true, "gain": -256, "ch": 1}),
            ],
            invalid: vec![
                json!({}),
                json!({"ch": 1, "pan": 0}),
                json!({"ch": 1, "gain": 2401}),
            ],
        },
    ]
}

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/goldens/vocabulary")
        .join(format!("{name}.json"))
}

#[test]
fn renderings_match_the_golden_files() {
    let bless = std::env::var_os("MFDK_BLESS").is_some_and(|v| v == "1");
    let mut stale = Vec::new();
    for case in cases() {
        let rendered = json!({
            "vocabulary": case.ty.vocabulary(Docs::Include).unwrap(),
            "jsonSchema": case.ty.json_schema().unwrap(),
        });
        let text = serde_json::to_string_pretty(&rendered).unwrap() + "\n";
        let path = golden_path(case.name);
        if bless {
            std::fs::write(&path, &text).unwrap();
        } else if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
            stale.push(format!("{}:\n{text}", path.display()));
        }
    }
    assert!(
        stale.is_empty(),
        "stale golden files, rewrite with MFDK_BLESS=1:\n{}",
        stale.join("\n")
    );
}

/// Validators for draft-07 and 2020-12, after checking the schema against
/// each draft's meta-schema.
fn validators(schema: &Value) -> [jsonschema::Validator; 2] {
    assert!(jsonschema::draft7::meta::is_valid(schema), "{schema}");
    assert!(jsonschema::draft202012::meta::is_valid(schema), "{schema}");
    [
        jsonschema::draft7::new(schema).unwrap(),
        jsonschema::draft202012::new(schema).unwrap(),
    ]
}

#[test]
fn schemas_accept_and_refuse_what_the_codec_does_but_integral_floats() {
    for case in cases() {
        let schema = case.ty.json_schema().unwrap();
        for validator in validators(&schema) {
            for value in &case.valid {
                let bytes = codec::encode(&case.ty, value).unwrap();
                let canonical: Value = serde_json::from_slice(&bytes).unwrap();
                let full = codec::decode(&case.ty, &bytes).unwrap();
                for form in [value, &canonical, &full] {
                    assert!(validator.is_valid(form), "{}: {form}", case.name);
                }
            }
            for value in &case.invalid {
                assert!(
                    codec::encode(&case.ty, value).is_err(),
                    "{}: {value}",
                    case.name
                );
                assert!(!validator.is_valid(value), "{}: {value}", case.name);
            }
        }
    }
}

/// JSON Schema's `integer` matches any number with a zero fractional
/// part, and no keyword draft-07 and 2020-12 share tells `1.0` from `1`.
#[test]
fn integer_schemas_admit_integral_floats_that_the_codec_refuses() {
    for ty in [Type::int(IntKind::U8), Type::Idx, Type::Rational] {
        let schema = ty.json_schema().unwrap();
        for float in [json!(1.0), json!(1e2)] {
            let value = match ty {
                Type::Rational => json!({"numerator": float, "denominator": 1}),
                _ => float,
            };
            for validator in validators(&schema) {
                assert!(validator.is_valid(&value), "{value}");
            }
            let e = codec::encode(&ty, &value).unwrap_err();
            assert_eq!(e.kind, codec::ErrorKind::Expected("integer"), "{value}");
        }
    }
}

#[test]
fn mfdk_mode_keys_join_a_closed_parameter_set() {
    let author = Field::new("channels", Type::int_in(IntKind::U16, 1..=64))
        .with_default(json!(16))
        .with_change(Change::Breaking);
    let mut parameters = Type::Struct {
        fields: vec![author],
    };
    parameters.validate_parameters().unwrap();

    let Type::Struct { fields } = &mut parameters else {
        unreachable!()
    };
    let profile = Profile::per_booking(Mode::Lockstep)
        .witness()
        .default(Mode::Lockstep);
    fields.push(profile.redundancy().unwrap());
    parameters.validate().unwrap();

    let vocabulary = parameters.vocabulary(Docs::Omit).unwrap();
    let group = &vocabulary["struct"]["redundancy"];
    assert_eq!(group["default"], json!({"enabled": true, "witness": false}));
    assert_eq!(group["struct"]["enabled"]["change"], json!("breaking"));
    assert_eq!(group["struct"]["witness"]["change"], json!("breaking"));

    let [draft7, _] = validators(&parameters.json_schema().unwrap());
    assert!(draft7.is_valid(&json!({"channels": 2, "redundancy": {"enabled": false}})));
    assert!(!draft7.is_valid(&json!({"redundancy": {"enabled": true, "mode": "n"}})));
    assert!(!draft7.is_valid(&json!({"redundant": true})));

    let defaults = json!({"channels": 16, "redundancy": {"enabled": true, "witness": false}});
    assert_eq!(codec::encode(&parameters, &defaults).unwrap(), b"{}");
    let witness = json!({"redundancy": {"witness": true}});
    assert_eq!(
        codec::encode(&parameters, &witness).unwrap(),
        br#"{"redundancy":{"witness":true}}"#
    );
}

#[test]
fn the_vocabulary_form_reads_back_into_its_type() {
    let none = serde_json::Map::new();
    for case in cases() {
        let form = case.ty.vocabulary(Docs::Include).unwrap();
        let read = vocab::from_vocabulary(&form, &none).unwrap();
        assert_eq!(read, case.ty, "{}", case.name);
    }
    let types = json!({"Pair": {"struct": {"a": {"u8": {}, "default": 1}}}});
    let types = types.as_object().unwrap();
    let named =
        vocab::from_vocabulary(&json!({"list": {"ref": "Pair", "maxLen": 2}}), types).unwrap();
    assert_eq!(named.json_schema().unwrap()["maxItems"], json!(2));
    // A field's allowed rates and provisional mark read back too, so a
    // tool's schema keeps the rates as its enum.
    let rate = |n: i64| json!({"numerator": n, "denominator": 1});
    let parameters = Type::Struct {
        fields: vec![
            Field::new("channels", Type::int(IntKind::U16))
                .with_default(json!(2))
                .with_change(Change::Breaking)
                .with_provisional(),
            Field::new("rate", Type::Rational)
                .with_default(rate(50))
                .with_change(Change::Breaking)
                .with_rates(vec![rate(25), rate(50)]),
        ],
    };
    let read =
        vocab::from_vocabulary(&parameters.vocabulary(Docs::Include).unwrap(), &none).unwrap();
    assert_eq!(read, parameters);
    assert_eq!(
        read.json_schema().unwrap()["properties"]["rate"]["enum"],
        json!([rate(25), rate(50)])
    );
    for bad in [
        json!({"u8": {}, "bool": {}}),
        json!({"float": {}}),
        json!({"ref": "Missing"}),
        json!({"string": {}}),
        json!({"struct": {"a": {"bool": {}, "change": "often"}}}),
    ] {
        assert!(vocab::from_vocabulary(&bad, types).is_err(), "{bad}");
    }
}
