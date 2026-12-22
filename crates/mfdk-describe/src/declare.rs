//! The Rust side of the vocabulary: the types a declaration's fields take,
//! the traits that map a Rust type to a vocabulary [`Type`] and its values,
//! and the traits the derives of `mfdk-macros` implement.
//!
//! A field's Rust type gives its vocabulary type:
//!
//! | Rust | vocabulary |
//! |---|---|
//! | `u8` `u16` `u32` `u64` `i8` `i16` `i32` `i64` | the integer of that name |
//! | `bool` | `bool` |
//! | [`Rational`], [`Idx`], [`FlowId`], [`SourceId`] | `rational`, `idx`, `flowId`, `sourceId` |
//! | `String`, `Vec<T>` | `string`, `list`; bounded by the field's `max_len` |
//! | `BTreeSet<T>` | `set` of integers, indices, ids or enums, or of strings bounded by `max_len` |
//! | `BTreeMap<K, V>` | `map` keyed by ids or enums, or by strings bounded by `max_len` |
//! | `Option<T>` | `option`; `max_len` and `range` apply to `T` |
//! | a type with `#[derive(State)]` | `struct`, or `enum` for a fieldless enum |
//!
//! Every other type, floats and `HashMap` among them, has no vocabulary
//! type and no canonical encoding.

use crate::codec::{self, Error, ErrorKind};
use crate::vocab::{Docs, Field, IntKind, MAX_SAFE_INTEGER, Type, VocabError};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::marker::PhantomData;
use std::ops::RangeInclusive;
use std::str::FromStr;

#[doc(hidden)]
pub use serde_json;

/// A Rust type whose values are JSON values of a vocabulary type.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a type of the MFDK vocabulary",
    label = "not in the MFDK vocabulary",
    note = "integers are u8 to u64 and i8 to i64; floats, usize, isize, tuples and arrays are not in the vocabulary"
)]
pub trait AsValue: Sized {
    /// The value, with every field present.
    fn to_value(&self) -> Value;
    /// The Rust value of a JSON value with every field present, such as
    /// [`codec::decode`] returns.
    fn from_value(value: &Value) -> Result<Self, Error>;
}

/// A Rust type of the vocabulary that needs nothing from the field
/// declaring it.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a type of the MFDK vocabulary",
    label = "not in the MFDK vocabulary",
    note = "a String or a Vec needs the field's `max_len`; maps and sets are BTreeMap and BTreeSet; floats are not in the vocabulary"
)]
pub trait Vocabulary: AsValue {
    fn ty() -> Type;

    /// The canonical encoding of the value.
    fn encode(&self) -> Result<Vec<u8>, Error> {
        codec::encode(&Self::ty(), &self.to_value())
    }

    /// The value whose canonical encoding `bytes` are.
    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        Self::from_value(&codec::decode(&Self::ty(), bytes)?)
    }
}

/// A Rust type of the vocabulary whose length the field bounds with
/// `max_len`: a string or a list, or a set or map of strings.
#[diagnostic::on_unimplemented(
    message = "`max_len` does not bound a `{Self}`",
    note = "`max_len` bounds a String, a Vec, the strings of a BTreeSet or the keys of a BTreeMap, through an Option"
)]
pub trait Bounded: AsValue {
    fn ty_bounded(max_len: u32) -> Type;
}

/// An integer type the field narrows with `range`.
#[diagnostic::on_unimplemented(
    message = "`range` does not narrow a `{Self}`",
    note = "`range` narrows an integer type, through an Option"
)]
pub trait Ranged: Vocabulary {
    fn ty_in(range: RangeInclusive<i64>) -> Type;
}

/// A type whose values a set holds: an integer, an index, an id or an
/// enum, each with one order.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be the item of a set in the MFDK vocabulary",
    label = "not a set item",
    note = "a set holds integers, Idx, strings, ids or enums deriving State"
)]
pub trait SetItem: Vocabulary {}

/// A type whose values name the members of a map: a string, an id or an
/// enum.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot key a map in the MFDK vocabulary",
    label = "not a map key",
    note = "map keys are strings, ids or enums deriving State, since JSON object keys are strings"
)]
pub trait MapKey: AsValue {
    fn key(&self) -> String;
}

/// A function's parameter set, which `#[derive(Parameters)]` implements.
/// Its type is a struct whose fields each carry a default and a change
/// class.
pub trait Parameters: Vocabulary {}

/// A state type, or a struct or enum within one, which `#[derive(State)]`
/// implements. A struct's fields each carry a default.
pub trait State: Vocabulary {
    /// The derivation version `#[mfdk(version = N)]` gives a component's
    /// state type.
    const VERSION: Option<u32>;

    /// [`State::VERSION`], or the version of a declaration made at run
    /// time, such as a C function's.
    #[doc(hidden)]
    fn mfdk_version() -> Option<u32> {
        Self::VERSION
    }
}

/// A component's command enum, which `#[derive(Commands)]` implements.
pub trait Commands: Sized {
    /// The declaration of every command, in the enum's order.
    fn commands() -> Vec<Command>;
    /// The command's name.
    fn name(&self) -> &'static str;
    /// The command's arguments, every field present.
    fn args(&self) -> Value;
    /// The command named `name` with the arguments `args`; `None` for a
    /// name the enum does not declare. `args` is what [`codec::decode`]
    /// returns for the command's arguments: every field present, no other
    /// member, which this does not check again.
    fn from_args(name: &str, args: &Value) -> Option<Result<Self, Error>>;
}

/// The commands of a function that takes none, as `type Command =
/// mfdk::NoCommands;`. It has no value: it declares no command, and no
/// name decodes to one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoCommands {}

impl Commands for NoCommands {
    fn commands() -> Vec<Command> {
        Vec::new()
    }

    fn name(&self) -> &'static str {
        match *self {}
    }

    fn args(&self) -> Value {
        match *self {}
    }

    fn from_args(_: &str, _: &Value) -> Option<Result<Self, Error>> {
        None
    }
}

/// The function `#[mfdk::function]` names.
pub trait Function {
    /// The function's name, whatever the crate's.
    const NAME: &'static str;
    /// The version of its content computation.
    const COMPUTE_VERSION: u32;

    /// [`Function::NAME`], or the name of a declaration made at run time,
    /// such as a C function's.
    #[doc(hidden)]
    fn mfdk_name() -> &'static str {
        Self::NAME
    }

    /// [`Function::COMPUTE_VERSION`], or the version of a declaration made
    /// at run time.
    #[doc(hidden)]
    fn mfdk_compute_version() -> u32 {
        Self::COMPUTE_VERSION
    }

    /// Whether the function's type derives
    /// [`Snapshot`](crate::signal::Snapshot), as `#[mfdk::function]` finds
    /// out ([`crate::signal::probe`]): the signal state of an `unbounded`
    /// component is copied to a joiner by it.
    #[doc(hidden)]
    fn mfdk_snapshot() -> bool {
        false
    }
}

/// A top-level parameter, as the const `#[derive(Parameters)]` emits for
/// each field names it: `Config::CHANNELS` for the field `channels`.
pub struct Param<T> {
    name: &'static str,
    ty: PhantomData<fn() -> T>,
}

impl<T> Param<T> {
    #[doc(hidden)]
    pub const fn new(name: &'static str) -> Self {
        Param {
            name,
            ty: PhantomData,
        }
    }

    /// The field's name, the parameter's name in the descriptor.
    pub const fn name(&self) -> &'static str {
        self.name
    }
}

impl<T> Clone for Param<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Param<T> {}

impl<T> fmt::Debug for Param<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Param({})", self.name)
    }
}

/// A handle a command's `affects` names an output by.
pub trait OutputName {
    fn output_name(&self) -> &str;
}

/// A command's declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    pub name: String,
    pub args: Vec<Field>,
    /// JSON Pointers into the state naming every path the command writes.
    pub keys: Vec<String>,
    /// The outputs the command affects; `None` for every output.
    pub affects: Option<Vec<String>>,
    pub effect: Effect,
    pub quantise: Quantise,
    pub timing: Timing,
    pub lock: Lock,
    pub role: Role,
    /// Hints for a generic control panel; documentation only.
    pub ui: Option<Ui>,
    /// The description; documentation only.
    pub doc: Option<String>,
}

/// The most a command's `max_ahead_ms` may be, 24 h.
pub const MAX_AHEAD_MS: u64 = 24 * 60 * 60 * 1000;

/// Whether `s` is a JSON Pointer (RFC 6901) with no `{..}` placeholder
/// token.
pub fn literal_pointer(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    let Some(rest) = s.strip_prefix('/') else {
        return false;
    };
    rest.split('/').all(|token| {
        let escapes_ok = token
            .match_indices('~')
            .all(|(i, _)| matches!(token.as_bytes().get(i + 1), Some(b'0' | b'1')));
        let placeholder = token.starts_with('{') && token.ends_with('}');
        escapes_ok && !placeholder
    })
}

/// Whether `s` names a command: lower-case letters, digits and
/// underscores, starting with a letter.
pub fn command_name(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// When a command may apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timing {
    pub modes: Vec<ApplyMode>,
    /// How far ahead of now an apply point may lie, 1 to
    /// [`MAX_AHEAD_MS`].
    pub max_ahead_ms: u64,
    /// What a request for an instant already past gets.
    pub late: Late,
}

impl Default for Timing {
    /// Every mode, 300 s ahead, and the earliest safe instant when late.
    fn default() -> Self {
        Timing {
            modes: vec![
                ApplyMode::Immediate,
                ApplyMode::Absolute,
                ApplyMode::Relative,
            ],
            max_ahead_ms: 300_000,
            late: Late::Earliest,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ApplyMode {
    Immediate,
    Absolute,
    Relative,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Late {
    #[default]
    Earliest,
    Reject,
}

/// The grid a command's apply point is quantised to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quantise {
    /// The start of a tick of the reference essence, the first at or
    /// after the instant asked for.
    #[default]
    Tick,
}

/// What a command does to the values under its keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Effect {
    /// It sets them to values its arguments give: applying it twice
    /// leaves what applying it once does. A late command restamped past a
    /// later `set` on an overlapping key would revert it, so the late one
    /// is voided `superseded` instead.
    #[default]
    Set,
    /// It changes them by a step, so the order and the count of the
    /// commands applied matter. It voids no late command.
    Step,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Lock {
    #[default]
    None,
    /// A scheduled command locks what it sets until it applies.
    Scheduled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Role {
    Viewer,
    #[default]
    Operator,
    Admin,
}

impl Role {
    /// The name the descriptor writes.
    pub fn name(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Operator => "operator",
            Role::Admin => "admin",
        }
    }
}

/// Hints for a generic control panel.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Ui {
    pub label: Option<String>,
    pub unit: Option<String>,
    pub group: Option<String>,
    pub order: Option<u32>,
    /// A control a client moves continuously, such as a fader.
    pub continuous: bool,
    /// How often a client sends the command; 50 for a continuous one
    /// unless given.
    pub max_rate_hz: Option<u32>,
}

impl Command {
    /// The arguments as one struct type, the type their values are encoded
    /// and checked against.
    pub fn args_type(&self) -> Type {
        Type::Struct {
            fields: self.args.clone(),
        }
    }

    /// The command's entry in the vocabulary form: `args`, `keys`,
    /// `effect`, `quantise`, `timing`, `lock` and `role` with their defaults written, `affects`
    /// when declared, and with [`Docs::Include`] `ui` and `description`.
    /// Keys, outputs and modes are written in order, each once, so an
    /// entry does not depend on the order they were declared in.
    pub fn entry(&self, docs: Docs) -> Result<Value, VocabError> {
        let Value::Object(mut args) = self.args_type().vocabulary(docs)? else {
            unreachable!("a struct renders as an object")
        };
        let mut entry = Map::new();
        entry.insert("args".to_owned(), args.remove("struct").expect("a struct"));
        entry.insert("keys".to_owned(), json!(ordered(&self.keys)));
        if let Some(affects) = &self.affects {
            entry.insert("affects".to_owned(), json!(ordered(affects)));
        }
        let effect = match self.effect {
            Effect::Set => "set",
            Effect::Step => "step",
        };
        entry.insert("effect".to_owned(), effect.into());
        let Quantise::Tick = self.quantise;
        entry.insert("quantise".to_owned(), json!({"mode": "tick"}));
        let mut modes = self.timing.modes.clone();
        modes.sort();
        modes.dedup();
        let modes: Vec<_> = modes
            .iter()
            .map(|m| match m {
                ApplyMode::Immediate => "immediate",
                ApplyMode::Absolute => "absolute",
                ApplyMode::Relative => "relative",
            })
            .collect();
        let late = match self.timing.late {
            Late::Earliest => "earliest",
            Late::Reject => "reject",
        };
        entry.insert(
            "timing".to_owned(),
            json!({"modes": modes, "maxAheadMs": self.timing.max_ahead_ms, "late": late}),
        );
        let lock = match self.lock {
            Lock::None => "none",
            Lock::Scheduled => "scheduled",
        };
        entry.insert("lock".to_owned(), lock.into());
        entry.insert("role".to_owned(), self.role.name().into());
        if docs == Docs::Include {
            if let Some(ui) = &self.ui {
                entry.insert("ui".to_owned(), ui.render());
            }
            if let Some(doc) = &self.doc {
                entry.insert("description".to_owned(), doc.as_str().into());
            }
        }
        Ok(Value::Object(entry))
    }
}

impl Ui {
    fn render(&self) -> Value {
        let mut ui = Map::new();
        for (name, value) in [
            ("label", &self.label),
            ("unit", &self.unit),
            ("group", &self.group),
        ] {
            if let Some(v) = value {
                ui.insert(name.to_owned(), v.as_str().into());
            }
        }
        if let Some(order) = self.order {
            ui.insert("order".to_owned(), order.into());
        }
        ui.insert("continuous".to_owned(), self.continuous.into());
        let rate = self.max_rate_hz.or(self.continuous.then_some(50));
        if let Some(rate) = rate {
            ui.insert("maxRateHz".to_owned(), rate.into());
        }
        Value::Object(ui)
    }
}

fn ordered(items: &[String]) -> Vec<&str> {
    let mut items: Vec<&str> = items.iter().map(String::as_str).collect();
    items.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    items.dedup();
    items
}

/// A media index, `0..=MAX_SAFE_INTEGER`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Idx(pub u64);

/// A rational number as written: `2/4` and `1/2` are different values.
/// Its denominator is at least 1 and both terms at most `MAX_SAFE_INTEGER`
/// in magnitude; [`Vocabulary::encode`] refuses other values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rational {
    pub numerator: i64,
    pub denominator: i64,
}

impl Rational {
    pub const fn new(numerator: i64, denominator: i64) -> Self {
        Rational {
            numerator,
            denominator,
        }
    }
}

impl Default for Rational {
    /// `0/1`.
    fn default() -> Self {
        Rational::new(0, 1)
    }
}

/// An id of the form [`UUID_PATTERN`](crate::vocab::UUID_PATTERN)
/// describes, parsed from and written as that text.
macro_rules! id_type {
    ($(#[$doc:meta])* $name:ident, $ty:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name([u8; 16]);

        impl FromStr for $name {
            type Err = Error;

            fn from_str(s: &str) -> Result<Self, Error> {
                if !codec::is_uuid(s) {
                    return Err(Error::here(ErrorKind::MalformedId));
                }
                let hex: Vec<u8> = s.bytes().filter(|b| *b != b'-').collect();
                let mut bytes = [0; 16];
                for (byte, pair) in bytes.iter_mut().zip(hex.chunks(2)) {
                    let pair = std::str::from_utf8(pair).expect("hex digits");
                    *byte = u8::from_str_radix(pair, 16).expect("hex digits");
                }
                Ok($name(bytes))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                for (i, byte) in self.0.iter().enumerate() {
                    if matches!(i, 4 | 6 | 8 | 10) {
                        f.write_str("-")?;
                    }
                    write!(f, "{byte:02x}")?;
                }
                Ok(())
            }
        }

        impl AsValue for $name {
            fn to_value(&self) -> Value {
                self.to_string().into()
            }

            fn from_value(value: &Value) -> Result<Self, Error> {
                string(value)?.parse()
            }
        }

        impl Vocabulary for $name {
            fn ty() -> Type {
                $ty
            }
        }

        impl SetItem for $name {}

        impl MapKey for $name {
            fn key(&self) -> String {
                self.to_string()
            }
        }

        impl DefaultValue<$name> for &str {
            fn default_value(self) -> Value {
                self.into()
            }
        }
    };
}

id_type!(
    /// A flow id.
    FlowId,
    Type::FlowId
);
id_type!(
    /// A source id.
    SourceId,
    Type::SourceId
);

macro_rules! integer {
    ($($rust:ty => $kind:ident),*) => {$(
        impl AsValue for $rust {
            fn to_value(&self) -> Value {
                (*self).into()
            }

            fn from_value(value: &Value) -> Result<Self, Error> {
                let Value::Number(n) = value else {
                    return Err(Error::here(ErrorKind::Expected("integer")));
                };
                n.as_i64()
                    .map(i128::from)
                    .or_else(|| n.as_u64().map(i128::from))
                    .ok_or_else(|| Error::here(ErrorKind::Expected("integer")))?
                    .try_into()
                    .map_err(|_| Error::here(ErrorKind::OutOfRange))
            }
        }

        impl Vocabulary for $rust {
            fn ty() -> Type {
                Type::int(IntKind::$kind)
            }
        }

        impl Ranged for $rust {
            fn ty_in(range: RangeInclusive<i64>) -> Type {
                Type::int_in(IntKind::$kind, range)
            }
        }

        impl SetItem for $rust {}
    )*};
}

integer!(u8 => U8, u16 => U16, u32 => U32, u64 => U64, i8 => I8, i16 => I16, i32 => I32, i64 => I64);

impl AsValue for bool {
    fn to_value(&self) -> Value {
        (*self).into()
    }

    fn from_value(value: &Value) -> Result<Self, Error> {
        value
            .as_bool()
            .ok_or_else(|| Error::here(ErrorKind::Expected("boolean")))
    }
}

impl Vocabulary for bool {
    fn ty() -> Type {
        Type::Bool
    }
}

impl AsValue for Idx {
    fn to_value(&self) -> Value {
        self.0.into()
    }

    fn from_value(value: &Value) -> Result<Self, Error> {
        let i = u64::from_value(value)?;
        if i > MAX_SAFE_INTEGER as u64 {
            return Err(Error::here(ErrorKind::OutOfRange));
        }
        Ok(Idx(i))
    }
}

impl Vocabulary for Idx {
    fn ty() -> Type {
        Type::Idx
    }
}

impl SetItem for Idx {}

impl AsValue for Rational {
    fn to_value(&self) -> Value {
        json!({"numerator": self.numerator, "denominator": self.denominator})
    }

    fn from_value(value: &Value) -> Result<Self, Error> {
        let members = object(value)?;
        Ok(Rational {
            numerator: field(members, "numerator")?,
            denominator: field(members, "denominator")?,
        })
    }
}

impl Vocabulary for Rational {
    fn ty() -> Type {
        Type::Rational
    }
}

impl AsValue for String {
    fn to_value(&self) -> Value {
        self.as_str().into()
    }

    fn from_value(value: &Value) -> Result<Self, Error> {
        string(value).map(str::to_owned)
    }
}

impl Bounded for String {
    fn ty_bounded(max_len: u32) -> Type {
        Type::String { max_len }
    }
}

impl MapKey for String {
    fn key(&self) -> String {
        self.clone()
    }
}

impl<T: AsValue> AsValue for Vec<T> {
    fn to_value(&self) -> Value {
        self.iter().map(T::to_value).collect()
    }

    fn from_value(value: &Value) -> Result<Self, Error> {
        array(value)?
            .iter()
            .enumerate()
            .map(|(i, v)| T::from_value(v).map_err(|e| e.within(&i.to_string())))
            .collect()
    }
}

impl<T: Vocabulary> Bounded for Vec<T> {
    fn ty_bounded(max_len: u32) -> Type {
        Type::List {
            item: Box::new(T::ty()),
            max_len,
        }
    }
}

impl<T: AsValue + Ord> AsValue for BTreeSet<T> {
    fn to_value(&self) -> Value {
        self.iter().map(T::to_value).collect()
    }

    fn from_value(value: &Value) -> Result<Self, Error> {
        array(value)?
            .iter()
            .enumerate()
            .map(|(i, v)| T::from_value(v).map_err(|e| e.within(&i.to_string())))
            .collect()
    }
}

impl<T: SetItem + Ord> Vocabulary for BTreeSet<T> {
    fn ty() -> Type {
        Type::Set {
            item: Box::new(T::ty()),
        }
    }
}

impl Bounded for BTreeSet<String> {
    fn ty_bounded(max_len: u32) -> Type {
        Type::Set {
            item: Box::new(String::ty_bounded(max_len)),
        }
    }
}

impl<K: MapKey + Ord, V: AsValue> AsValue for BTreeMap<K, V> {
    fn to_value(&self) -> Value {
        Value::Object(self.iter().map(|(k, v)| (k.key(), v.to_value())).collect())
    }

    fn from_value(value: &Value) -> Result<Self, Error> {
        object(value)?
            .iter()
            .map(|(name, v)| {
                let at = |e: Error| e.within(name);
                let key = K::from_value(&Value::String(name.clone())).map_err(at)?;
                Ok((key, V::from_value(v).map_err(at)?))
            })
            .collect()
    }
}

impl<K: MapKey + Vocabulary + Ord, V: Vocabulary> Vocabulary for BTreeMap<K, V> {
    fn ty() -> Type {
        Type::Map {
            key: Box::new(K::ty()),
            value: Box::new(V::ty()),
        }
    }
}

impl<V: Vocabulary> Bounded for BTreeMap<String, V> {
    fn ty_bounded(max_len: u32) -> Type {
        Type::Map {
            key: Box::new(String::ty_bounded(max_len)),
            value: Box::new(V::ty()),
        }
    }
}

impl<T: AsValue> AsValue for Option<T> {
    fn to_value(&self) -> Value {
        self.as_ref().map_or(Value::Null, T::to_value)
    }

    fn from_value(value: &Value) -> Result<Self, Error> {
        match value {
            Value::Null => Ok(None),
            v => T::from_value(v).map(Some),
        }
    }
}

impl<T: Vocabulary> Vocabulary for Option<T> {
    fn ty() -> Type {
        Type::Option {
            item: Box::new(T::ty()),
        }
    }
}

impl<T: Bounded> Bounded for Option<T> {
    fn ty_bounded(max_len: u32) -> Type {
        Type::Option {
            item: Box::new(T::ty_bounded(max_len)),
        }
    }
}

impl<T: Ranged> Ranged for Option<T> {
    fn ty_in(range: RangeInclusive<i64>) -> Type {
        Type::Option {
            item: Box::new(T::ty_in(range)),
        }
    }
}

/// A field default as `#[mfdk(default = ..)]` writes it: a value of the
/// field's type, or text for a string, an id or a rational (`"50/1"`).
#[doc(hidden)]
pub trait DefaultValue<T> {
    fn default_value(self) -> Value;
}

impl<T: AsValue> DefaultValue<T> for T {
    fn default_value(self) -> Value {
        self.to_value()
    }
}

impl DefaultValue<String> for &str {
    fn default_value(self) -> Value {
        self.into()
    }
}

impl DefaultValue<Idx> for u64 {
    fn default_value(self) -> Value {
        self.into()
    }
}

impl DefaultValue<Rational> for &str {
    /// `"n/d"`; other text stays a string, which validation refuses as a
    /// rational.
    fn default_value(self) -> Value {
        let parsed = self
            .split_once('/')
            .and_then(|(n, d)| Some(Rational::new(n.parse().ok()?, d.parse().ok()?)));
        parsed.map_or_else(|| self.into(), |r| r.to_value())
    }
}

#[doc(hidden)]
pub fn default_value<T, L: DefaultValue<T>>(literal: L) -> Value {
    literal.default_value()
}

/// The default of a state field without `#[mfdk(default = ..)]`.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "the state field type `{Self}` has no default",
    label = "no default",
    note = "give the field `#[mfdk(default = ..)]`, or implement `Default` for `{Self}`"
)]
pub trait FieldDefault: Sized {
    fn field_default() -> Self;
}

impl<T: Default> FieldDefault for T {
    fn field_default() -> Self {
        T::default()
    }
}

#[doc(hidden)]
pub fn output_name(output: &impl OutputName) -> String {
    output.output_name().to_owned()
}

#[doc(hidden)]
pub fn object(value: &Value) -> Result<&Map<String, Value>, Error> {
    value
        .as_object()
        .ok_or_else(|| Error::here(ErrorKind::Expected("object")))
}

/// The member `name` of a struct's value.
#[doc(hidden)]
pub fn field<T: AsValue>(members: &Map<String, Value>, name: &str) -> Result<T, Error> {
    let value = members
        .get(name)
        .ok_or_else(|| Error::here(ErrorKind::MissingField).within(name))?;
    T::from_value(value).map_err(|e| e.within(name))
}

#[doc(hidden)]
pub fn string(value: &Value) -> Result<&str, Error> {
    value
        .as_str()
        .ok_or_else(|| Error::here(ErrorKind::Expected("string")))
}

#[doc(hidden)]
pub fn unknown_value() -> Error {
    Error::here(ErrorKind::UnknownValue)
}

fn array(value: &Value) -> Result<&Vec<Value>, Error> {
    value
        .as_array()
        .ok_or_else(|| Error::here(ErrorKind::Expected("array")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointers_are_literal_rfc_6901() {
        for ok in ["", "/gain", "/a~1b/c~0", "/strips/0"] {
            assert!(literal_pointer(ok), "{ok}");
        }
        for bad in ["gain", "/a~2", "/a~", "/gain/{ch}"] {
            assert!(!literal_pointer(bad), "{bad}");
        }
    }

    #[test]
    fn command_names_follow_their_rule() {
        assert!(command_name("set_gain") && command_name("tbar2"));
        assert!(!command_name("SetGain") && !command_name("_x") && !command_name("a-b"));
    }

    // A function without commands declares none and decodes no name.
    #[test]
    fn no_commands_declares_none_and_decodes_none() {
        assert!(NoCommands::commands().is_empty());
        assert!(NoCommands::from_args("set_gain", &json!({})).is_none());
    }

    #[test]
    fn ids_read_and_write_their_text() {
        let text = "01234567-89ab-4cde-8f01-23456789abcd";
        let id: FlowId = text.parse().unwrap();
        assert_eq!(id.to_string(), text);
        assert_eq!(FlowId::from_value(&json!(text)).unwrap(), id);
        let e = SourceId::from_value(&json!("01234567-89ab-0cde-8f01-23456789abcd"));
        assert_eq!(e.unwrap_err().kind, ErrorKind::MalformedId);
    }

    #[test]
    fn integers_refuse_values_outside_their_rust_type() {
        assert_eq!(u8::from_value(&json!(255)).unwrap(), 255);
        let e = u8::from_value(&json!(256)).unwrap_err();
        assert_eq!(e.kind, ErrorKind::OutOfRange);
        assert_eq!(
            i8::from_value(&json!(-129)).unwrap_err().kind,
            ErrorKind::OutOfRange
        );
        let e = u32::from_value(&json!(1.0)).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Expected("integer"));
        let e = Idx::from_value(&json!(MAX_SAFE_INTEGER + 1)).unwrap_err();
        assert_eq!(e.kind, ErrorKind::OutOfRange);
    }

    #[test]
    fn sixty_four_bit_values_beyond_the_safe_range_do_not_encode() {
        let e = (1u64 << 60).encode().unwrap_err();
        assert_eq!(e.kind, ErrorKind::OutOfRange);
        let e = i64::MIN.encode().unwrap_err();
        assert_eq!(e.kind, ErrorKind::OutOfRange);
        let e = Idx(MAX_SAFE_INTEGER as u64 + 1).encode().unwrap_err();
        assert_eq!(e.kind, ErrorKind::OutOfRange);
        assert_eq!(Idx(7).encode().unwrap(), b"7");
    }

    #[test]
    fn containers_round_trip_through_the_codec() {
        let ids: BTreeMap<FlowId, Vec<Option<u8>>> = [(
            "01234567-89ab-4cde-8f01-23456789abcd".parse().unwrap(),
            vec![Some(1), None],
        )]
        .into();
        let ty = BTreeMap::<FlowId, Option<u8>>::ty();
        assert!(matches!(ty, Type::Map { .. }));
        let value = ids.to_value();
        assert_eq!(BTreeMap::from_value(&value).unwrap(), ids);
        let set: BTreeSet<i32> = [3, -1].into();
        assert_eq!(set.encode().unwrap(), b"[-1,3]");
        assert_eq!(BTreeSet::<i32>::decode(b"[-1,3]").unwrap(), set);
    }

    #[test]
    fn a_rational_default_reads_numerator_and_denominator() {
        assert_eq!(
            default_value::<Rational, _>("50/1"),
            json!({"numerator": 50, "denominator": 1})
        );
        assert_eq!(default_value::<Rational, _>("fifty"), json!("fifty"));
        assert_eq!(default_value::<u16, _>(16), json!(16));
        assert_eq!(default_value::<Idx, _>(0), json!(0));
    }

    #[test]
    fn a_command_entry_writes_its_defaults_and_orders_its_sets() {
        let command = Command {
            name: "cut".into(),
            args: vec![],
            keys: vec!["/program".into(), "/preview".into(), "/program".into()],
            affects: Some(vec!["pgm".into(), "aux".into()]),
            effect: Effect::default(),
            quantise: Quantise::default(),
            timing: Timing {
                modes: vec![ApplyMode::Relative, ApplyMode::Immediate],
                ..Timing::default()
            },
            lock: Lock::None,
            role: Role::Operator,
            ui: Some(Ui {
                continuous: true,
                ..Ui::default()
            }),
            doc: Some("Cut.".into()),
        };
        assert_eq!(
            command.entry(Docs::Omit).unwrap(),
            json!({
                "args": {},
                "keys": ["/preview", "/program"],
                "affects": ["aux", "pgm"],
                "effect": "set",
                "quantise": {"mode": "tick"},
                "timing": {"modes": ["immediate", "relative"], "maxAheadMs": 300000, "late": "earliest"},
                "lock": "none",
                "role": "operator",
            })
        );
        let docs = command.entry(Docs::Include).unwrap();
        assert_eq!(docs["ui"], json!({"continuous": true, "maxRateHz": 50}));
        assert_eq!(docs["description"], json!("Cut."));
    }
}
