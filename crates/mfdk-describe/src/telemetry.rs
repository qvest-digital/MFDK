//! Telemetry topics: values of a fixed size `process` publishes each tick
//! and the view stream sends to the clients that ask for them. They are no
//! state: nothing replicates or keeps them.
//!
//! ```
//! use mfdk_describe::describe::Describe;
//! use mfdk_describe::telemetry::Topic;
//! use mfdk_describe::tick::Tick;
//!
//! /// The peak of each channel, in full scale.
//! const PEAK: Topic<[f32; 2]> = Topic::new("peak");
//!
//! fn describe(d: &mut Describe) {
//!     d.telemetry(PEAK).max_hz(50);
//! }
//!
//! fn process(t: &mut Tick<'_>) {
//!     t.telemetry(PEAK).publish(&[0.5, 0.25]);
//! }
//! ```

use std::borrow::Cow;
use std::marker::PhantomData;

use serde_json::{Map, Value, json};

macro_rules! scalars {
    ($($variant:ident $ty:ident $name:literal, $to:expr, $from:expr;)*) => {
        /// A fixed-size scalar a telemetry value is made of.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Scalar {
            $($variant,)*
        }

        impl Scalar {
            const ALL: &[Scalar] = &[$(Scalar::$variant,)*];

            fn name(self) -> &'static str {
                match self {
                    $(Scalar::$variant => $name,)*
                }
            }

            /// The JSON of the scalar whose word is `word`. A 64-bit integer
            /// is a decimal string: a browser rounds a number above 2^53.
            fn json(self, word: u64) -> Value {
                match self {
                    $(Scalar::$variant => json!($from(word)),)*
                }
            }
        }

        $(
            impl Item for $ty {
                const SCALAR: Scalar = Scalar::$variant;

                fn word(self) -> u64 {
                    $to(self)
                }
            }

            impl Telemetry for $ty {
                const TYPE: TelemetryType = TelemetryType::Scalar(Scalar::$variant);
                const WORDS: usize = 1;

                fn word(&self, _: usize) -> u64 {
                    Item::word(*self)
                }
            }
        )*
    };
}

scalars! {
    Bool bool "bool", u64::from, |w| w != 0;
    U8 u8 "u8", u64::from, |w| w as u8;
    U16 u16 "u16", u64::from, |w| w as u16;
    U32 u32 "u32", u64::from, |w| w as u32;
    U64 u64 "u64", |v| v, |w: u64| w.to_string();
    I8 i8 "i8", |v| v as u64, |w| w as i8;
    I16 i16 "i16", |v| v as u64, |w| w as i16;
    I32 i32 "i32", |v| v as u64, |w| w as i32;
    I64 i64 "i64", |v| v as u64, |w| (w as i64).to_string();
    F32 f32 "f32", |v| u64::from(f32::to_bits(v)), |w| f32::from_bits(w as u32);
    F64 f64 "f64", f64::to_bits, f64::from_bits;
}

impl Scalar {
    /// The JSON Schema of the scalar. A float that is not finite is
    /// `null`, since JSON has no number for it.
    fn schema(self) -> Value {
        match self {
            Scalar::Bool => json!({"type": "boolean"}),
            Scalar::F32 | Scalar::F64 => json!({"type": ["number", "null"]}),
            Scalar::U8 | Scalar::U16 | Scalar::U32 => json!({"type": "integer", "minimum": 0}),
            Scalar::I8 | Scalar::I16 | Scalar::I32 => json!({"type": "integer"}),
            Scalar::U64 => json!({"type": "string", "pattern": "^[0-9]{1,20}$"}),
            Scalar::I64 => json!({"type": "string", "pattern": "^-?[0-9]{1,19}$"}),
        }
    }
}

/// A field of a struct value: its name and its type.
pub type Field = (Cow<'static, str>, TelemetryType);

/// A telemetry topic's value type: a scalar, a fixed array of one, or a
/// struct of values, its fields in the order of their names. A descriptor
/// writes them as `"f32"`, `"f32[2]"` and `{"struct": {"peak": "f32[2]"}}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelemetryType {
    Scalar(Scalar),
    Array(Scalar, u32),
    Struct(Cow<'static, [Field]>),
}

impl TelemetryType {
    /// The type a descriptor writes as `declared`.
    pub fn parse(declared: &Value) -> Option<TelemetryType> {
        if let Some(fields) = declared["struct"].as_object() {
            let field = |(name, ty): (&String, &Value)| {
                Some((name.clone().into(), TelemetryType::parse(ty)?))
            };
            let fields = fields.iter().map(field).collect::<Option<Vec<_>>>()?;
            return Some(TelemetryType::Struct(fields.into()));
        }
        let s = declared.as_str()?;
        let (name, len) = match s.strip_suffix(']') {
            Some(array) => array.split_once('[').map(|(n, len)| (n, Some(len)))?,
            None => (s, None),
        };
        let scalar = *Scalar::ALL.iter().find(|s| s.name() == name)?;
        Some(match len {
            Some(len) => TelemetryType::Array(scalar, len.parse().ok()?),
            None => TelemetryType::Scalar(scalar),
        })
    }

    /// The type as a descriptor writes it.
    pub fn declared(&self) -> Value {
        match self {
            TelemetryType::Scalar(s) => s.name().into(),
            TelemetryType::Array(s, len) => format!("{}[{len}]", s.name()).into(),
            TelemetryType::Struct(fields) => {
                let fields = fields.iter().map(|(n, ty)| (n.to_string(), ty.declared()));
                json!({"struct": fields.collect::<Map<_, _>>()})
            }
        }
    }

    /// The words a value takes, one per scalar.
    pub fn words(&self) -> usize {
        match self {
            TelemetryType::Scalar(_) => 1,
            TelemetryType::Array(_, len) => *len as usize,
            TelemetryType::Struct(fields) => fields.iter().map(|(_, ty)| ty.words()).sum(),
        }
    }

    /// Whether the value, or a field of it, holds no scalar.
    pub(crate) fn empty(&self) -> bool {
        match self {
            TelemetryType::Struct(fields) => {
                fields.is_empty() || fields.iter().any(|(_, ty)| ty.empty())
            }
            _ => self.words() == 0,
        }
    }

    /// The JSON of the value whose words are `words`.
    pub fn json(&self, mut words: &[u64]) -> Value {
        match self {
            TelemetryType::Scalar(s) => words.first().map_or(Value::Null, |w| s.json(*w)),
            TelemetryType::Array(s, _) => words.iter().map(|w| s.json(*w)).collect(),
            TelemetryType::Struct(fields) => {
                let field = |(name, ty): &Field| {
                    let (own, rest) = words.split_at(ty.words().min(words.len()));
                    words = rest;
                    (name.to_string(), ty.json(own))
                };
                Value::Object(fields.iter().map(field).collect())
            }
        }
    }

    /// The JSON Schema of a value.
    pub fn schema(&self) -> Value {
        match self {
            TelemetryType::Scalar(s) => s.schema(),
            TelemetryType::Array(s, len) => {
                json!({"type": "array", "items": s.schema(), "minItems": len, "maxItems": len})
            }
            TelemetryType::Struct(fields) => {
                let names: Vec<_> = fields.iter().map(|(name, _)| name).collect();
                let schemas = fields.iter().map(|(n, ty)| (n.to_string(), ty.schema()));
                json!({
                    "type": "object",
                    "required": names,
                    "properties": schemas.collect::<Map<_, _>>(),
                    "additionalProperties": false,
                })
            }
        }
    }
}

/// A scalar of a [`Telemetry`] value.
pub trait Item: Copy {
    const SCALAR: Scalar;
    fn word(self) -> u64;
}

/// A value a topic carries: an integer of 8 to 64 bits, `f32`, `f64`,
/// `bool`, a fixed array of one, or a struct of these that derives it.
pub trait Telemetry: Copy {
    const TYPE: TelemetryType;
    /// [`TelemetryType::words`] of `TYPE`, known to the compiler.
    const WORDS: usize;
    /// The word of the value's scalar `i`.
    fn word(&self, i: usize) -> u64;
}

impl<T: Item, const N: usize> Telemetry for [T; N] {
    const TYPE: TelemetryType = TelemetryType::Array(T::SCALAR, N as u32);
    const WORDS: usize = N;

    fn word(&self, i: usize) -> u64 {
        self[i].word()
    }
}

/// A telemetry topic the function declares in `describe` and publishes
/// from `process`, typed by its value.
pub struct Topic<T> {
    name: &'static str,
    value: PhantomData<T>,
}

impl<T> Clone for Topic<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for Topic<T> {}

impl<T: Telemetry> Topic<T> {
    pub const fn new(name: &'static str) -> Self {
        Topic {
            name,
            value: PhantomData,
        }
    }

    pub const fn name(&self) -> &'static str {
        self.name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent<T: Telemetry>(value: T) -> (String, Value) {
        let words: Vec<u64> = (0..T::TYPE.words()).map(|i| value.word(i)).collect();
        let name = T::TYPE.declared();
        assert_eq!(TelemetryType::parse(&name), Some(T::TYPE));
        let name = name.as_str().unwrap().to_owned();
        let json = T::TYPE.json(&words);
        let schema = jsonschema::draft202012::new(&T::TYPE.schema()).unwrap();
        assert!(schema.is_valid(&json), "{name}: {json}");
        (name, json)
    }

    // Each scalar, its extremes among them, comes out of its word as it
    // went in, under the name the descriptor writes and valid by its
    // schema.
    #[test]
    fn a_value_reads_back_from_its_words() {
        assert_eq!(sent(true), ("bool".into(), json!(true)));
        assert_eq!(sent([u8::MAX, 0]), ("u8[2]".into(), json!([255, 0])));
        assert_eq!(sent(u16::MAX), ("u16".into(), json!(u16::MAX)));
        assert_eq!(sent(u32::MAX), ("u32".into(), json!(u32::MAX)));
        assert_eq!(
            sent(u64::MAX),
            ("u64".into(), json!("18446744073709551615"))
        );
        assert_eq!(sent([i8::MIN, -1]), ("i8[2]".into(), json!([-128, -1])));
        assert_eq!(sent(i16::MIN), ("i16".into(), json!(i16::MIN)));
        assert_eq!(sent(i32::MIN), ("i32".into(), json!(i32::MIN)));
        assert_eq!(
            sent(i64::MIN),
            ("i64".into(), json!("-9223372036854775808"))
        );
        let ends = [i64::MAX, -1];
        let text = json!(["9223372036854775807", "-1"]);
        assert_eq!(sent(ends), ("i64[2]".into(), text));
        let floats = [0.5f32, -2.0, f32::NEG_INFINITY];
        assert_eq!(sent(floats), ("f32[3]".into(), json!([0.5, -2.0, null])));
        assert_eq!(sent(0.1f64), ("f64".into(), json!(0.1)));
    }

    #[test]
    fn a_type_no_descriptor_writes_is_none() {
        for s in ["", "f16", "f32[", "f32]", "f32[]", "f32[-1]", "[2]"] {
            assert_eq!(TelemetryType::parse(&json!(s)), None, "{s}");
        }
        for v in [json!(1), json!({"struct": {"a": "f16"}})] {
            assert_eq!(TelemetryType::parse(&v), None, "{v}");
        }
    }
}
