//! The closed type vocabulary of commands, state and parameters, and its
//! two renderings: the vocabulary form the descriptor carries, and a
//! closed JSON Schema.
//!
//! A type outside this vocabulary has no rendering and no canonical
//! encoding. Floats are not in it, so content stays exact.
//!
//! ```
//! use mfdk_describe::vocab::{Docs, Field, IntKind, Type};
//! use serde_json::json;
//!
//! let ramp = Type::Struct {
//!     fields: vec![
//!         Field::new("to_q8", Type::int(IntKind::I32)).with_default(json!(0)),
//!         Field::new("len", Type::int_in(IntKind::U32, 0..=48_000)).with_default(json!(0)),
//!     ],
//! };
//! ramp.validate_state().unwrap();
//! assert_eq!(
//!     ramp.vocabulary(Docs::Omit).unwrap(),
//!     json!({"struct": {
//!         "to_q8": {"i32": {}, "default": 0},
//!         "len": {"u32": {"range": [0, 48000]}, "default": 0},
//!     }}),
//! );
//! ```

use crate::codec;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::ops::RangeInclusive;

/// The largest magnitude a value of the vocabulary's integers takes,
/// `2^53 - 1`. Every integer up to it is an exact IEEE 754 double, so it
/// has one canonical JSON form (RFC 8785) and reaches an ECMAScript client
/// unchanged.
pub const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

/// The top-level parameter name the MFDK keeps for its own keys
/// `redundancy.enabled` and `redundancy.witness`, which select the
/// redundancy mode of an instance.
pub const RESERVED_PARAMETER: &str = "redundancy";

/// The top-level parameter names the MFDK keeps for its own groups: the
/// mode keys and the timing keys ([`crate::timing`]).
pub const RESERVED_PARAMETERS: [&str; 3] = [
    RESERVED_PARAMETER,
    crate::timing::GROUP,
    crate::metrics::GROUP,
];

/// The form flow and source ids take: IS-04's resource id pattern, a
/// lowercase hyphenated UUID of version 1 to 5 and the RFC 4122 variant.
pub const UUID_PATTERN: &str =
    "^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$";

/// A fixed-width integer type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntKind {
    U8,
    U16,
    U32,
    /// Values `0..=MAX_SAFE_INTEGER`.
    U64,
    I8,
    I16,
    I32,
    /// Values `-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER`.
    I64,
}

impl IntKind {
    /// The name the vocabulary form uses.
    pub fn name(self) -> &'static str {
        match self {
            IntKind::U8 => "u8",
            IntKind::U16 => "u16",
            IntKind::U32 => "u32",
            IntKind::U64 => "u64",
            IntKind::I8 => "i8",
            IntKind::I16 => "i16",
            IntKind::I32 => "i32",
            IntKind::I64 => "i64",
        }
    }

    /// The values the kind holds.
    pub fn bounds(self) -> RangeInclusive<i64> {
        match self {
            IntKind::U8 => 0..=u8::MAX.into(),
            IntKind::U16 => 0..=u16::MAX.into(),
            IntKind::U32 => 0..=u32::MAX.into(),
            IntKind::U64 => 0..=MAX_SAFE_INTEGER,
            IntKind::I8 => i8::MIN.into()..=i8::MAX.into(),
            IntKind::I16 => i16::MIN.into()..=i16::MAX.into(),
            IntKind::I32 => i32::MIN.into()..=i32::MAX.into(),
            IntKind::I64 => -MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER,
        }
    }
}

/// A type of the vocabulary.
#[derive(Debug, Clone, PartialEq)]
pub enum Type {
    /// An integer, within `range` if one is given, else within the kind's
    /// bounds.
    Int {
        kind: IntKind,
        range: Option<RangeInclusive<i64>>,
    },
    Bool,
    /// A numerator and a denominator above zero, as written; `2/4` and
    /// `1/2` are different values.
    Rational,
    /// A media index, `0..=MAX_SAFE_INTEGER`.
    Idx,
    /// At most `max_len` Unicode code points.
    String {
        max_len: u32,
    },
    /// A flow id, of the form [`UUID_PATTERN`] describes.
    FlowId,
    /// A source id, of the form [`UUID_PATTERN`] describes.
    SourceId,
    /// One of `values`; an enum with fieldless variants.
    Enum {
        values: Vec<String>,
    },
    /// At most `max_len` items, in order.
    List {
        item: Box<Type>,
        max_len: u32,
    },
    /// Distinct items; integers, strings, ids or enum values.
    Set {
        item: Box<Type>,
    },
    /// Members named by a string, id or enum value.
    Map {
        key: Box<Type>,
        value: Box<Type>,
    },
    /// A value or none; not itself an option.
    Option {
        item: Box<Type>,
    },
    /// Named fields.
    Struct {
        fields: Vec<Field>,
    },
    /// A type under the name its declaration gives it, such as the Rust
    /// struct a state type nests. Its values, encoding and schema are those
    /// of `ty`; only a descriptor rendering ([`Type::vocabulary_refs`])
    /// writes it as `{"ref": name}`.
    Named {
        name: String,
        ty: Box<Type>,
    },
}

/// The definitions of the named types a rendering refers to, by name.
pub type Refs = BTreeMap<String, Value>;

/// The change class of a parameter: what an instance needs to take a new
/// value of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// A rolling restart, replicas keeping their compatibility key.
    Roll,
    /// A roll to a new compatibility key.
    Key,
    /// A fresh instance.
    Breaking,
}

impl Change {
    /// The name the vocabulary form uses.
    pub fn name(self) -> &'static str {
        match self {
            Change::Roll => "roll",
            Change::Key => "key",
            Change::Breaking => "breaking",
        }
    }
}

/// A named field of a struct.
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub name: String,
    pub ty: Type,
    /// The value an absent field takes; a field without one is required.
    pub default: Option<Value>,
    /// The change class, on parameters.
    pub change: Option<Change>,
    /// The description; documentation only.
    pub doc: Option<String>,
    /// Left out of the view a client reads, on state fields.
    pub view_skip: bool,
    /// The allowed-rate set of a `Rational` parameter: the only values it
    /// takes, written as `rates` in the `rational` type object.
    pub rates: Option<Vec<Value>>,
    /// The default is one a template or a tool chose, not yet decided; on
    /// `breaking` parameters.
    pub provisional: bool,
}

/// Whether a rendering carries descriptions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Docs {
    Include,
    Omit,
}

/// A type outside the vocabulary's rules.
#[derive(Debug, Clone, PartialEq)]
pub struct VocabError {
    /// Where in the type, as a JSON Pointer over field names and the
    /// segments `item`, `key` and `value`.
    pub at: String,
    pub kind: VocabErrorKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum VocabErrorKind {
    /// A range not within the kind's bounds, or empty.
    Range,
    /// A `max_len` of zero.
    ZeroMaxLen,
    /// An enum without values, or with an empty or repeated one.
    EnumValues,
    /// A struct field with an empty or repeated name.
    FieldName,
    /// A map key that is not a string, an id or an enum.
    MapKey,
    /// A set item that is not an integer, a string, an id or an enum.
    SetItem,
    /// An option of an option.
    NestedOption,
    /// A default that is not a value of its field's type.
    Default(codec::Error),
    /// A state field without a default.
    MissingDefault,
    /// A parameter without a change class.
    MissingChange,
    /// A parameter set that is not a struct.
    NotAStruct,
    /// A parameter named one of [`RESERVED_PARAMETERS`].
    Reserved,
    /// An allowed-rate set on a type other than `Rational`, empty, with a
    /// repeated value or one outside the type, or without the default.
    Rates,
    /// A provisional mark on a field other than a `breaking` parameter.
    Provisional,
    /// One name given to two different types.
    RefConflict(String),
}

impl fmt::Display for VocabError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match &self.kind {
            VocabErrorKind::Range => "range outside the integer kind or empty".to_owned(),
            VocabErrorKind::ZeroMaxLen => "max_len of zero".to_owned(),
            VocabErrorKind::EnumValues => "enum values empty or repeated".to_owned(),
            VocabErrorKind::FieldName => "field name empty or repeated".to_owned(),
            VocabErrorKind::MapKey => "map key not a string, id or enum".to_owned(),
            VocabErrorKind::SetItem => "set item not an integer, string, id or enum".to_owned(),
            VocabErrorKind::NestedOption => "option of an option".to_owned(),
            VocabErrorKind::Default(e) => format!("default is not a value of the type: {e}"),
            VocabErrorKind::MissingDefault => "state field without a default".to_owned(),
            VocabErrorKind::MissingChange => "parameter without a change class".to_owned(),
            VocabErrorKind::NotAStruct => "parameter set is not a struct".to_owned(),
            VocabErrorKind::Provisional => {
                "a provisional mark on a field other than a breaking parameter".to_owned()
            }
            VocabErrorKind::Rates => {
                "rates on a type other than Rational, empty, repeated or without the default"
                    .to_owned()
            }
            VocabErrorKind::Reserved => format!(
                "parameter names `{}` are the MFDK's",
                RESERVED_PARAMETERS.join("`, `")
            ),
            VocabErrorKind::RefConflict(name) => {
                format!("type name `{name}` names two different types")
            }
        };
        f.write_str(&what)?;
        if self.at.is_empty() {
            return Ok(());
        }
        write!(f, " at `{}`", self.at)
    }
}

impl std::error::Error for VocabError {}

impl Field {
    /// A required field without change class or description.
    pub fn new(name: impl Into<String>, ty: Type) -> Self {
        Field {
            name: name.into(),
            ty,
            default: None,
            change: None,
            doc: None,
            view_skip: false,
            rates: None,
            provisional: false,
        }
    }

    pub fn with_default(mut self, value: Value) -> Self {
        self.default = Some(value);
        self
    }

    pub fn with_change(mut self, change: Change) -> Self {
        self.change = Some(change);
        self
    }

    pub fn with_doc(mut self, doc: impl Into<String>) -> Self {
        self.doc = Some(doc.into());
        self
    }

    pub fn with_view_skip(mut self) -> Self {
        self.view_skip = true;
        self
    }

    /// Marks the default as provisional.
    pub fn with_provisional(mut self) -> Self {
        self.provisional = true;
        self
    }

    /// Restricts a `Rational` field to `values`, which hold its default.
    pub fn with_rates(mut self, values: Vec<Value>) -> Self {
        self.rates = Some(values);
        self
    }

    /// The field's entry in the vocabulary form: its type's object with
    /// `default`, `change`, `view` and `description` beside the type name.
    pub fn vocabulary(&self, docs: Docs) -> Result<Value, VocabError> {
        self.validate().map_err(|e| e.within(&self.name))?;
        Ok(self.entry(docs, None))
    }

    fn entry(&self, docs: Docs, refs: Option<&mut Collected>) -> Value {
        let mut entry = object(self.ty.render_vocabulary(docs, refs));
        if let Some(default) = self.full_default() {
            entry.insert("default".to_owned(), default);
        }
        if let Some(change) = self.change {
            entry.insert("change".to_owned(), change.name().into());
        }
        if self.view_skip {
            entry.insert("view".to_owned(), "skip".into());
        }
        if let (Some(values), Some(Value::Object(rational))) =
            (&self.rates, entry.get_mut("rational"))
        {
            rational.insert("rates".to_owned(), values.clone().into());
        }
        if self.provisional {
            entry.insert("provisional".to_owned(), true.into());
        }
        if let (Docs::Include, Some(doc)) = (docs, &self.doc) {
            entry.insert("description".to_owned(), doc.as_str().into());
        }
        Value::Object(entry)
    }

    /// The default with every field of it present, the form both
    /// renderings write. Only called on a validated field.
    fn full_default(&self) -> Option<Value> {
        let default = self.default.as_ref()?;
        Some(codec::complete(&self.ty, default).expect("a validated default is a value"))
    }

    fn validate(&self) -> Result<(), VocabError> {
        self.ty.validate()?;
        if let Some(default) = &self.default {
            codec::complete(&self.ty, default)
                .map_err(|e| VocabError::here(VocabErrorKind::Default(e)))?;
        }
        if self.provisional && (self.change != Some(Change::Breaking) || self.default.is_none()) {
            return Err(VocabError::here(VocabErrorKind::Provisional));
        }
        if let Some(values) = &self.rates {
            let mut seen = std::collections::BTreeSet::new();
            let valid = self.ty == Type::Rational
                && !values.is_empty()
                && values
                    .iter()
                    .all(|v| codec::complete(&self.ty, v).is_ok() && seen.insert(v.to_string()))
                && self.default.as_ref().is_none_or(|d| values.contains(d));
            if !valid {
                return Err(VocabError::here(VocabErrorKind::Rates));
            }
        }
        Ok(())
    }
}

impl Type {
    /// An integer of `kind` over the kind's bounds.
    pub fn int(kind: IntKind) -> Self {
        Type::Int { kind, range: None }
    }

    /// An integer of `kind` within `range`.
    pub fn int_in(kind: IntKind, range: RangeInclusive<i64>) -> Self {
        Type::Int {
            kind,
            range: Some(range),
        }
    }

    /// The values an integer or index takes; `None` for other types.
    pub(crate) fn int_bounds(&self) -> Option<RangeInclusive<i64>> {
        match self {
            Type::Int { kind, range } => Some(range.clone().unwrap_or_else(|| kind.bounds())),
            Type::Idx => Some(0..=MAX_SAFE_INTEGER),
            _ => None,
        }
    }

    /// Checks the vocabulary's rules, the defaults included.
    pub fn validate(&self) -> Result<(), VocabError> {
        match self {
            Type::Int { kind, range } => {
                if let Some(r) = range {
                    let b = kind.bounds();
                    if r.is_empty() || r.start() < b.start() || r.end() > b.end() {
                        return Err(VocabError::here(VocabErrorKind::Range));
                    }
                }
            }
            Type::Bool | Type::Rational | Type::Idx | Type::FlowId | Type::SourceId => {}
            Type::String { max_len } => nonzero(*max_len)?,
            Type::Enum { values } => {
                let mut seen = std::collections::BTreeSet::new();
                if values.is_empty() || values.iter().any(|v| v.is_empty() || !seen.insert(v)) {
                    return Err(VocabError::here(VocabErrorKind::EnumValues));
                }
            }
            Type::List { item, max_len } => {
                nonzero(*max_len)?;
                item.validate().map_err(|e| e.within("item"))?;
            }
            Type::Set { item } => {
                if !(item.is_name() || matches!(**item, Type::Int { .. } | Type::Idx)) {
                    return Err(VocabError::here(VocabErrorKind::SetItem));
                }
                item.validate().map_err(|e| e.within("item"))?;
            }
            Type::Map { key, value } => {
                if !key.is_name() {
                    return Err(VocabError::here(VocabErrorKind::MapKey));
                }
                key.validate().map_err(|e| e.within("key"))?;
                value.validate().map_err(|e| e.within("value"))?;
            }
            Type::Option { item } => {
                if matches!(**item, Type::Option { .. }) {
                    return Err(VocabError::here(VocabErrorKind::NestedOption));
                }
                item.validate().map_err(|e| e.within("item"))?;
            }
            Type::Named { ty, .. } => ty.validate()?,
            Type::Struct { fields } => {
                let mut seen = std::collections::BTreeSet::new();
                for field in fields {
                    if field.name.is_empty() || !seen.insert(&field.name) {
                        return Err(VocabError::here(VocabErrorKind::FieldName).within(&field.name));
                    }
                    field.validate().map_err(|e| e.within(&field.name))?;
                }
            }
        }
        Ok(())
    }

    /// Checks the rules of a state type: the vocabulary's, and a default
    /// on every struct field at any depth, so a state written before a
    /// field existed decodes.
    pub fn validate_state(&self) -> Result<(), VocabError> {
        self.validate()?;
        self.every_field_defaulted()
    }

    fn every_field_defaulted(&self) -> Result<(), VocabError> {
        match self {
            Type::List { item, .. } | Type::Set { item } | Type::Option { item } => {
                item.every_field_defaulted().map_err(|e| e.within("item"))
            }
            Type::Map { value, .. } => value.every_field_defaulted().map_err(|e| e.within("value")),
            Type::Named { ty, .. } => ty.every_field_defaulted(),
            Type::Struct { fields } => fields.iter().try_for_each(|f| {
                if f.default.is_none() {
                    return Err(VocabError::here(VocabErrorKind::MissingDefault).within(&f.name));
                }
                f.ty.every_field_defaulted().map_err(|e| e.within(&f.name))
            }),
            _ => Ok(()),
        }
    }

    /// Checks the rules of a function's parameter set: the vocabulary's, a
    /// struct whose fields each carry a default and a change class, and no
    /// field named one of [`RESERVED_PARAMETERS`].
    pub fn validate_parameters(&self) -> Result<(), VocabError> {
        self.validate()?;
        let Type::Struct { fields } = self else {
            return Err(VocabError::here(VocabErrorKind::NotAStruct));
        };
        for f in fields {
            let kind = if RESERVED_PARAMETERS.contains(&f.name.as_str()) {
                VocabErrorKind::Reserved
            } else if f.default.is_none() {
                VocabErrorKind::MissingDefault
            } else if f.change.is_none() {
                VocabErrorKind::MissingChange
            } else {
                continue;
            };
            return Err(VocabError::here(kind).within(&f.name));
        }
        Ok(())
    }

    /// The vocabulary form: an object with the type's name as its one
    /// member, holding the type's attributes. A list, set or option holds
    /// its item type's form, a list `maxLen` beside it.
    pub fn vocabulary(&self, docs: Docs) -> Result<Value, VocabError> {
        self.validate()?;
        Ok(self.render_vocabulary(docs, None))
    }

    /// The vocabulary form with every [`Type::Named`] within written as
    /// `{"ref": name}` and its definition, its own form with the same rule,
    /// added to `refs`. A name already in `refs` for another definition is
    /// refused.
    pub fn vocabulary_refs(&self, docs: Docs, refs: &mut Refs) -> Result<Value, VocabError> {
        self.validate()?;
        let mut collected = Collected {
            defs: std::mem::take(refs),
            conflict: None,
        };
        let form = self.render_vocabulary(docs, Some(&mut collected));
        *refs = collected.defs;
        match collected.conflict {
            Some(name) => Err(VocabError::here(VocabErrorKind::RefConflict(name))),
            None => Ok(form),
        }
    }

    fn render_vocabulary(&self, docs: Docs, mut refs: Option<&mut Collected>) -> Value {
        let (name, attributes) = match self {
            Type::Named { name, ty } => return self.render_named(name, ty, docs, refs),
            Type::Int { kind, range } => {
                let range = range.as_ref().filter(|r| **r != kind.bounds());
                let attributes = match range {
                    Some(r) => json!({"range": [r.start(), r.end()]}),
                    None => json!({}),
                };
                (kind.name(), attributes)
            }
            Type::Bool => ("bool", json!({})),
            Type::Rational => ("rational", json!({})),
            Type::Idx => ("idx", json!({})),
            Type::String { max_len } => ("string", json!({"maxLen": max_len})),
            Type::FlowId => ("flowId", json!({})),
            Type::SourceId => ("sourceId", json!({})),
            Type::Enum { values } => ("enum", json!({"values": values})),
            Type::List { item, max_len } => {
                let mut attributes = object(item.render_vocabulary(docs, refs.as_deref_mut()));
                attributes.insert("maxLen".to_owned(), (*max_len).into());
                ("list", Value::Object(attributes))
            }
            Type::Set { item } => ("set", item.render_vocabulary(docs, refs.as_deref_mut())),
            Type::Map { key, value } => (
                "map",
                json!({"key": key.render_vocabulary(docs, refs.as_deref_mut()), "value": value.render_vocabulary(docs, refs.as_deref_mut())}),
            ),
            Type::Option { item } => ("option", item.render_vocabulary(docs, refs.as_deref_mut())),
            Type::Struct { fields } => (
                "struct",
                Value::Object(
                    fields
                        .iter()
                        .map(|f| (f.name.clone(), f.entry(docs, refs.as_deref_mut())))
                        .collect(),
                ),
            ),
        };
        json!({ name: attributes })
    }

    /// `{"ref": name}`, the definition added to `refs`; without `refs`, the
    /// form of `ty`.
    fn render_named(
        &self,
        name: &str,
        ty: &Type,
        docs: Docs,
        refs: Option<&mut Collected>,
    ) -> Value {
        let Some(refs) = refs else {
            return ty.render_vocabulary(docs, None);
        };
        let form = ty.render_vocabulary(docs, Some(refs));
        match refs.defs.get(name) {
            Some(known) if *known != form => refs.conflict = Some(name.to_owned()),
            _ => {
                refs.defs.insert(name.to_owned(), form);
            }
        }
        json!({"ref": name})
    }

    /// A JSON Schema of the type's values, closed: a struct admits only its
    /// fields. It uses only keywords JSON Schema draft-07 and 2020-12 share,
    /// and describes the values in the form the canonical encoding reads
    /// and writes, with one exception: `integer` admits a number with a
    /// zero fractional part, such as `1.0` or `1e2`, which the codec
    /// refuses. No keyword both drafts share excludes it.
    pub fn json_schema(&self) -> Result<Value, VocabError> {
        self.validate()?;
        Ok(self.render_schema())
    }

    /// The JSON Schema of a value of this type as a client reads it in the
    /// view: every field is there but those declared `view = skip`.
    pub fn view_schema(&self) -> Result<Value, VocabError> {
        self.validate()?;
        Ok(self.viewed().render_schema())
    }

    /// This type without its skipped fields and defaults.
    fn viewed(&self) -> Type {
        let of = |ty: &Type| Box::new(ty.viewed());
        match self {
            Type::Struct { fields } => {
                let read = fields.iter().filter(|f| !f.view_skip).map(|f| Field {
                    ty: f.ty.viewed(),
                    default: None,
                    ..f.clone()
                });
                Type::Struct {
                    fields: read.collect(),
                }
            }
            Type::List { item, max_len } => Type::List {
                item: of(item),
                max_len: *max_len,
            },
            Type::Set { item } => Type::Set { item: of(item) },
            Type::Map { key, value } => Type::Map {
                key: key.clone(),
                value: of(value),
            },
            Type::Option { item } => Type::Option { item: of(item) },
            Type::Named { name, ty } => Type::Named {
                name: name.clone(),
                ty: of(ty),
            },
            other => other.clone(),
        }
    }

    fn render_schema(&self) -> Value {
        match self {
            Type::Int { .. } | Type::Idx => {
                let b = self.int_bounds().expect("an integer type");
                json!({"type": "integer", "minimum": b.start(), "maximum": b.end()})
            }
            Type::Bool => json!({"type": "boolean"}),
            Type::Rational => json!({
                "type": "object",
                "properties": {
                    "numerator": {"type": "integer", "minimum": -MAX_SAFE_INTEGER, "maximum": MAX_SAFE_INTEGER},
                    "denominator": {"type": "integer", "minimum": 1, "maximum": MAX_SAFE_INTEGER},
                },
                "required": ["numerator", "denominator"],
                "additionalProperties": false,
            }),
            Type::String { max_len } => json!({"type": "string", "maxLength": max_len}),
            Type::FlowId | Type::SourceId => json!({"type": "string", "pattern": UUID_PATTERN}),
            Type::Enum { values } => json!({"type": "string", "enum": values}),
            Type::List { item, max_len } => {
                json!({"type": "array", "items": item.render_schema(), "maxItems": max_len})
            }
            Type::Set { item } => {
                json!({"type": "array", "items": item.render_schema(), "uniqueItems": true})
            }
            Type::Map { key, value } => json!({
                "type": "object",
                "propertyNames": key.render_schema(),
                "additionalProperties": value.render_schema(),
            }),
            Type::Option { item } => json!({"anyOf": [item.render_schema(), {"type": "null"}]}),
            Type::Named { ty, .. } => ty.render_schema(),
            Type::Struct { fields } => {
                let mut properties = Map::new();
                let mut required = Vec::new();
                for f in fields {
                    let mut schema = object(f.ty.render_schema());
                    match f.full_default() {
                        Some(default) => {
                            schema.insert("default".to_owned(), default);
                        }
                        None => required.push(Value::from(f.name.as_str())),
                    }
                    if let Some(doc) = &f.doc {
                        schema.insert("description".to_owned(), doc.as_str().into());
                    }
                    if let Some(values) = &f.rates {
                        schema.insert("enum".to_owned(), values.clone().into());
                    }
                    properties.insert(f.name.clone(), Value::Object(schema));
                }
                let mut schema = json!({
                    "type": "object",
                    "properties": properties,
                    "additionalProperties": false,
                });
                if !required.is_empty() {
                    schema["required"] = Value::Array(required);
                }
                schema
            }
        }
    }

    /// A string, id or enum: a type whose values are JSON strings.
    pub(crate) fn is_name(&self) -> bool {
        matches!(
            self,
            Type::String { .. } | Type::FlowId | Type::SourceId | Type::Enum { .. }
        )
    }
}

/// The named types a rendering has met, and the first name met with two
/// definitions.
struct Collected {
    defs: Refs,
    conflict: Option<String>,
}

impl VocabError {
    fn here(kind: VocabErrorKind) -> Self {
        VocabError {
            at: String::new(),
            kind,
        }
    }

    fn within(mut self, segment: &str) -> Self {
        self.at = format!("/{}{}", codec::escape_pointer(segment), self.at);
        self
    }
}

fn nonzero(max_len: u32) -> Result<(), VocabError> {
    if max_len == 0 {
        return Err(VocabError::here(VocabErrorKind::ZeroMaxLen));
    }
    Ok(())
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => unreachable!("every rendering of a type is an object"),
    }
}

/// Reads a vocabulary form back into a [`Type`], the way a tool reads the
/// descriptor. `types` holds the definitions `{"ref": name}` refers to: the
/// descriptor's `types`. A referenced type reads as [`Type::Named`], and
/// a field entry's `default`, `change`, `view` and `description` are kept.
pub fn from_vocabulary(form: &Value, types: &Map<String, Value>) -> Result<Type, String> {
    let Some((name, attributes)) = form
        .as_object()
        .filter(|o| o.len() == 1)
        .and_then(|o| o.iter().next())
    else {
        return Err(format!("{form} is not a type form"));
    };
    let item = |v: &Value| from_vocabulary(v, types).map(Box::new);
    let max_len = |a: &Value| -> Result<u32, String> {
        a["maxLen"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| format!("{form} has no maxLen"))
    };
    let kinds = [
        IntKind::U8,
        IntKind::U16,
        IntKind::U32,
        IntKind::U64,
        IntKind::I8,
        IntKind::I16,
        IntKind::I32,
        IntKind::I64,
    ];
    if let Some(kind) = kinds.into_iter().find(|k| k.name() == name) {
        let range = match attributes.get("range") {
            None => None,
            Some(r) => match (r[0].as_i64(), r[1].as_i64()) {
                (Some(lo), Some(hi)) => Some(lo..=hi),
                _ => return Err(format!("{form} has a malformed range")),
            },
        };
        return Ok(Type::Int { kind, range });
    }
    Ok(match name.as_str() {
        "bool" => Type::Bool,
        "rational" => Type::Rational,
        "idx" => Type::Idx,
        "flowId" => Type::FlowId,
        "sourceId" => Type::SourceId,
        "string" => Type::String {
            max_len: max_len(attributes)?,
        },
        "enum" => Type::Enum {
            values: attributes["values"]
                .as_array()
                .and_then(|v| v.iter().map(|s| s.as_str().map(str::to_owned)).collect())
                .ok_or_else(|| format!("{form} has no values"))?,
        },
        "list" => {
            let mut inner = attributes.as_object().cloned().unwrap_or_default();
            inner.remove("maxLen");
            Type::List {
                item: item(&Value::Object(inner))?,
                max_len: max_len(attributes)?,
            }
        }
        "set" => Type::Set {
            item: item(attributes)?,
        },
        "option" => Type::Option {
            item: item(attributes)?,
        },
        "map" => Type::Map {
            key: item(&attributes["key"])?,
            value: item(&attributes["value"])?,
        },
        "ref" => {
            let name = attributes
                .as_str()
                .ok_or_else(|| format!("{form} names no type"))?;
            let definition = types
                .get(name)
                .ok_or_else(|| format!("type {name} is not defined"))?;
            Type::Named {
                name: name.to_owned(),
                ty: item(definition)?,
            }
        }
        "struct" => {
            let entries = attributes
                .as_object()
                .ok_or_else(|| format!("{form} has no fields"))?;
            let fields = entries
                .iter()
                .map(|(name, entry)| field_from_vocabulary(name, entry, types))
                .collect::<Result<_, _>>()?;
            Type::Struct { fields }
        }
        other => return Err(format!("{other} is not a type of the vocabulary")),
    })
}

fn field_from_vocabulary(
    name: &str,
    entry: &Value,
    types: &Map<String, Value>,
) -> Result<Field, String> {
    let mut form = entry.as_object().cloned().unwrap_or_default();
    let default = form.remove("default");
    let change = match form.remove("change").as_ref().and_then(Value::as_str) {
        None => None,
        Some("roll") => Some(Change::Roll),
        Some("key") => Some(Change::Key),
        Some("breaking") => Some(Change::Breaking),
        Some(other) => return Err(format!("{name}: {other} is not a change class")),
    };
    let view_skip = form.remove("view").is_some();
    let provisional = form.remove("provisional") == Some(Value::Bool(true));
    let doc = form
        .remove("description")
        .and_then(|d| d.as_str().map(str::to_owned));
    let rates = match form.get_mut("rational").and_then(Value::as_object_mut) {
        Some(rational) => match rational.remove("rates") {
            None => None,
            Some(Value::Array(values)) => Some(values),
            Some(_) => return Err(format!("{name}: rates is not a list")),
        },
        None => None,
    };
    Ok(Field {
        name: name.to_owned(),
        ty: from_vocabulary(&Value::Object(form), types).map_err(|e| format!("{name}: {e}"))?,
        default,
        change,
        doc,
        view_skip,
        rates,
        provisional,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(ty: &Type) -> VocabErrorKind {
        ty.validate().unwrap_err().kind
    }

    #[test]
    fn refuses_ranges_outside_the_kind_or_empty() {
        assert_eq!(
            kind(&Type::int_in(IntKind::U8, 0..=256)),
            VocabErrorKind::Range
        );
        assert_eq!(
            kind(&Type::int_in(IntKind::U16, -1..=1)),
            VocabErrorKind::Range
        );
        #[expect(
            clippy::reversed_empty_ranges,
            reason = "the range is empty on purpose"
        )]
        let empty = Type::int_in(IntKind::I32, 2..=1);
        assert_eq!(kind(&empty), VocabErrorKind::Range);
        let beyond = Type::int_in(IntKind::U64, 0..=MAX_SAFE_INTEGER + 1);
        assert_eq!(kind(&beyond), VocabErrorKind::Range);
        assert!(Type::int_in(IntKind::I8, -128..=127).validate().is_ok());
    }

    #[test]
    fn refuses_zero_max_len() {
        assert_eq!(
            kind(&Type::String { max_len: 0 }),
            VocabErrorKind::ZeroMaxLen
        );
        let list = Type::List {
            item: Box::new(Type::Bool),
            max_len: 0,
        };
        assert_eq!(kind(&list), VocabErrorKind::ZeroMaxLen);
    }

    #[test]
    fn refuses_empty_or_repeated_enum_values() {
        for values in [vec![], vec!["a", "a"], vec![""]] {
            let ty = Type::Enum {
                values: values.into_iter().map(String::from).collect(),
            };
            assert_eq!(kind(&ty), VocabErrorKind::EnumValues);
        }
    }

    #[test]
    fn refuses_repeated_field_names_with_their_path() {
        let ty = Type::Struct {
            fields: vec![Field::new(
                "outer",
                Type::Struct {
                    fields: vec![Field::new("a", Type::Bool), Field::new("a", Type::Bool)],
                },
            )],
        };
        let err = ty.validate().unwrap_err();
        assert_eq!(err.kind, VocabErrorKind::FieldName);
        assert_eq!(err.at, "/outer/a");
    }

    #[test]
    fn refuses_map_keys_and_set_items_without_an_order() {
        let map = Type::Map {
            key: Box::new(Type::int(IntKind::U8)),
            value: Box::new(Type::Bool),
        };
        assert_eq!(kind(&map), VocabErrorKind::MapKey);
        let set = Type::Set {
            item: Box::new(Type::Rational),
        };
        assert_eq!(kind(&set), VocabErrorKind::SetItem);
        let set = Type::Set {
            item: Box::new(Type::int(IntKind::I64)),
        };
        assert!(set.validate().is_ok());
    }

    #[test]
    fn refuses_an_option_of_an_option() {
        let inner = Type::Option {
            item: Box::new(Type::Bool),
        };
        assert_eq!(
            kind(&Type::Option {
                item: Box::new(inner)
            }),
            VocabErrorKind::NestedOption
        );
    }

    #[test]
    fn refuses_a_default_outside_the_type() {
        let ty = Type::Struct {
            fields: vec![Field::new("n", Type::int(IntKind::U8)).with_default(json!(300))],
        };
        let err = ty.validate().unwrap_err();
        assert!(matches!(err.kind, VocabErrorKind::Default(_)));
        assert_eq!(err.at, "/n");
    }

    #[test]
    fn state_needs_a_default_on_every_field_at_any_depth() {
        let inner = Type::Struct {
            fields: vec![Field::new("x", Type::Bool)],
        };
        let ty = Type::Struct {
            fields: vec![
                Field::new(
                    "items",
                    Type::List {
                        item: Box::new(inner),
                        max_len: 4,
                    },
                )
                .with_default(json!([])),
            ],
        };
        ty.validate().unwrap();
        let err = ty.validate_state().unwrap_err();
        assert_eq!(err.kind, VocabErrorKind::MissingDefault);
        assert_eq!(err.at, "/items/item/x");
    }

    #[test]
    fn parameters_need_default_and_change_and_leave_the_reserved_name() {
        let field = || Field::new("gain", Type::int(IntKind::I32));
        let set = |f: Field| Type::Struct { fields: vec![f] };
        assert_eq!(
            set(field()).validate_parameters().unwrap_err().kind,
            VocabErrorKind::MissingDefault
        );
        assert_eq!(
            set(field().with_default(json!(0)))
                .validate_parameters()
                .unwrap_err()
                .kind,
            VocabErrorKind::MissingChange
        );
        set(field().with_default(json!(0)).with_change(Change::Key))
            .validate_parameters()
            .unwrap();
        for name in RESERVED_PARAMETERS {
            assert_eq!(
                set(Field::new(name, Type::Bool)
                    .with_default(json!(false))
                    .with_change(Change::Breaking))
                .validate_parameters()
                .unwrap_err()
                .kind,
                VocabErrorKind::Reserved,
                "{name}"
            );
        }
        assert_eq!(
            Type::Bool.validate_parameters().unwrap_err().kind,
            VocabErrorKind::NotAStruct
        );
    }

    #[test]
    fn a_full_range_renders_as_no_range() {
        let explicit = Type::int_in(IntKind::U16, 0..=65535);
        assert_eq!(
            explicit.vocabulary(Docs::Omit).unwrap(),
            Type::int(IntKind::U16).vocabulary(Docs::Omit).unwrap()
        );
    }

    #[test]
    fn descriptions_render_only_when_included() {
        let ty = Type::Struct {
            fields: vec![
                Field::new("description", Type::Bool)
                    .with_default(json!(false))
                    .with_doc("A field named like the documentation key."),
            ],
        };
        assert_eq!(
            ty.vocabulary(Docs::Omit).unwrap(),
            json!({"struct": {"description": {"bool": {}, "default": false}}})
        );
        assert_eq!(
            ty.vocabulary(Docs::Include).unwrap()["struct"]["description"]["description"],
            json!("A field named like the documentation key.")
        );
    }

    #[test]
    fn a_field_left_out_of_the_view_says_so() {
        let ty = Type::Struct {
            fields: vec![
                Field::new("cache", Type::Bool)
                    .with_default(json!(false))
                    .with_view_skip(),
            ],
        };
        assert_eq!(
            ty.vocabulary(Docs::Omit).unwrap(),
            json!({"struct": {"cache": {"bool": {}, "default": false, "view": "skip"}}})
        );
    }

    // The view holds every field but the skipped ones, at every depth, so
    // its schema requires what the type's own schema defaults.
    #[test]
    fn the_view_schema_requires_every_field_it_holds() {
        let inner = Type::Struct {
            fields: vec![
                Field::new("gain", Type::Bool).with_default(json!(false)),
                Field::new("cache", Type::Bool)
                    .with_default(json!(false))
                    .with_view_skip(),
            ],
        };
        let ty = Type::Struct {
            fields: vec![Field::new("bus", inner).with_default(json!({}))],
        };
        assert!(ty.json_schema().unwrap().get("required").is_none());
        let gain = json!({"type": "boolean"});
        let bus = json!({
            "type": "object", "properties": {"gain": gain},
            "additionalProperties": false, "required": ["gain"],
        });
        assert_eq!(
            ty.view_schema().unwrap(),
            json!({
                "type": "object", "properties": {"bus": bus},
                "additionalProperties": false, "required": ["bus"],
            })
        );
    }

    #[test]
    fn defaults_render_with_every_field_present() {
        let inner = Type::Struct {
            fields: vec![
                Field::new("a", Type::Bool).with_default(json!(true)),
                Field::new("b", Type::int(IntKind::U8)).with_default(json!(7)),
            ],
        };
        let field = Field::new("inner", inner).with_default(json!({}));
        assert_eq!(
            field.vocabulary(Docs::Omit).unwrap()["default"],
            json!({"a": true, "b": 7})
        );
    }

    #[test]
    fn an_allowed_set_is_a_rational_parameters_and_holds_its_default() {
        let rate = |v: &str| {
            let (n, d) = v.split_once('/').unwrap();
            json!({"numerator": n.parse::<i64>().unwrap(), "denominator": d.parse::<i64>().unwrap()})
        };
        let field = |default: &str, set: &[&str]| {
            Field::new("rate", Type::Rational)
                .with_default(rate(default))
                .with_change(Change::Breaking)
                .with_rates(set.iter().map(|v| rate(v)).collect())
        };
        let ok = field("50/1", &["25/1", "50/1"]);
        assert_eq!(
            ok.vocabulary(Docs::Omit).unwrap()["rational"]["rates"],
            json!([rate("25/1"), rate("50/1")])
        );
        let schema = Type::Struct { fields: vec![ok] }.json_schema().unwrap();
        assert_eq!(
            schema["properties"]["rate"]["enum"],
            json!([rate("25/1"), rate("50/1")])
        );
        for bad in [
            field("50/1", &["25/1"]),
            field("50/1", &[]),
            field("50/1", &["50/1", "50/1"]),
            field("50/1", &["50/1", "1/0"]),
            Field::new("n", Type::int(IntKind::U8))
                .with_default(json!(1))
                .with_rates(vec![json!(1)]),
        ] {
            let e = bad.vocabulary(Docs::Omit).unwrap_err();
            assert_eq!(e.kind, VocabErrorKind::Rates, "{e}");
        }
    }

    #[test]
    fn a_provisional_mark_is_a_breaking_defaults() {
        let field = |change| {
            Field::new("n", Type::int(IntKind::U8))
                .with_default(json!(1))
                .with_change(change)
                .with_provisional()
        };
        let entry = field(Change::Breaking).vocabulary(Docs::Omit).unwrap();
        assert_eq!(entry["provisional"], true);
        for change in [Change::Roll, Change::Key] {
            let e = field(change).vocabulary(Docs::Omit).unwrap_err();
            assert_eq!(e.kind, VocabErrorKind::Provisional, "{e}");
        }
    }
}
