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

use std::marker::PhantomData;

use serde_json::{Value, json};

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

            /// The JSON of the scalar whose word is `word`.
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
    U64 u64 "u64", |v| v, |w| w;
    I8 i8 "i8", |v| v as u64, |w| w as i8;
    I16 i16 "i16", |v| v as u64, |w| w as i16;
    I32 i32 "i32", |v| v as u64, |w| w as i32;
    I64 i64 "i64", |v| v as u64, |w| w as i64;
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
            Scalar::U8 | Scalar::U16 | Scalar::U32 | Scalar::U64 => {
                json!({"type": "integer", "minimum": 0})
            }
            Scalar::I8 | Scalar::I16 | Scalar::I32 | Scalar::I64 => json!({"type": "integer"}),
        }
    }
}

/// A telemetry topic's value type: a scalar, or a fixed array of one,
/// written `f32` and `f32[2]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetryType {
    Scalar(Scalar),
    Array(Scalar, u32),
}

impl std::fmt::Display for TelemetryType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TelemetryType::Scalar(s) => f.write_str(s.name()),
            TelemetryType::Array(s, len) => write!(f, "{}[{len}]", s.name()),
        }
    }
}

impl TelemetryType {
    /// The type a descriptor writes as `s`.
    pub fn parse(s: &str) -> Option<TelemetryType> {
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

    /// The words a value takes, one per scalar.
    pub fn words(self) -> usize {
        match self {
            TelemetryType::Scalar(_) => 1,
            TelemetryType::Array(_, len) => len as usize,
        }
    }

    /// The JSON of the value whose words are `words`.
    pub fn json(self, words: &[u64]) -> Value {
        match self {
            TelemetryType::Scalar(s) => words.first().map_or(Value::Null, |w| s.json(*w)),
            TelemetryType::Array(s, _) => words.iter().map(|w| s.json(*w)).collect(),
        }
    }

    /// The JSON Schema of a value.
    pub fn schema(self) -> Value {
        match self {
            TelemetryType::Scalar(s) => s.schema(),
            TelemetryType::Array(s, len) => {
                json!({"type": "array", "items": s.schema(), "minItems": len, "maxItems": len})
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
/// `bool`, or a fixed array of one.
pub trait Telemetry: Copy {
    const TYPE: TelemetryType;
    /// The word of the value's scalar `i`.
    fn word(&self, i: usize) -> u64;
}

impl<T: Item, const N: usize> Telemetry for [T; N] {
    const TYPE: TelemetryType = TelemetryType::Array(T::SCALAR, N as u32);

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
        let name = T::TYPE.to_string();
        assert_eq!(TelemetryType::parse(&name), Some(T::TYPE));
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
        assert_eq!(sent(u64::MAX), ("u64".into(), json!(u64::MAX)));
        assert_eq!(sent([i8::MIN, -1]), ("i8[2]".into(), json!([-128, -1])));
        assert_eq!(sent(i16::MIN), ("i16".into(), json!(i16::MIN)));
        assert_eq!(sent(i32::MIN), ("i32".into(), json!(i32::MIN)));
        assert_eq!(sent(i64::MIN), ("i64".into(), json!(i64::MIN)));
        let floats = [0.5f32, -2.0, f32::NEG_INFINITY];
        assert_eq!(sent(floats), ("f32[3]".into(), json!([0.5, -2.0, null])));
        assert_eq!(sent(0.1f64), ("f64".into(), json!(0.1)));
    }

    #[test]
    fn a_type_no_descriptor_writes_is_none() {
        for s in ["", "f16", "f32[", "f32]", "f32[]", "f32[-1]", "[2]"] {
            assert_eq!(TelemetryType::parse(s), None, "{s}");
        }
    }
}
