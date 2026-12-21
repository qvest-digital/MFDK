//! Golden rows: the hashes a function's golden mode computes for one
//! scenario, keyed by what computed them, and the rules by which
//! `mfdk bless` compares and writes them.
//!
//! A row's [`Key`] is the core content version, the function's compute
//! version, its state version, the scenario and the target triple. The
//! rows of one scenario form one [`Table`], the file
//! `tests/golden/<scenario>.rows.json` beside the scenario: a JSON array
//! with one row per line in key order, each in canonical JSON, so a new
//! row is a one-line diff.
//!
//! ```
//! use mfdk_golden::{Key, Row, Table};
//!
//! let key = Key::new("jam", "x86_64-unknown-linux-gnu", [1, 1, 1]);
//! let row = Row::new(key, [("timecode", "1f")], "2e");
//! let mut table = Table::default();
//! table.insert(row.clone());
//! let text = table.to_text();
//! assert_eq!(Table::parse(text.as_bytes()).unwrap(), table);
//! assert_eq!(table.get(&row.key), Some(&row));
//! ```

use std::collections::BTreeMap;
use std::fmt;

use mfdk_describe::jcs;
use serde_json::{Value, json};

pub mod check;

/// The platforms the MFDK builds for, with the target triple of each.
pub const PLATFORMS: [Platform; 2] = [
    Platform {
        name: "linux/amd64",
        triple: "x86_64-unknown-linux-gnu",
    },
    Platform {
        name: "linux/arm64",
        triple: "aarch64-unknown-linux-gnu",
    },
];

/// A platform a function is built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Platform {
    /// As the descriptor's `platforms` names it.
    pub name: &'static str,
    pub triple: &'static str,
}

impl Platform {
    /// The platform of the descriptor name `name`.
    pub fn named(name: &str) -> Option<Platform> {
        PLATFORMS.into_iter().find(|p| p.name == name)
    }

    /// The platform of the target triple `triple`.
    pub fn of_triple(triple: &str) -> Option<Platform> {
        PLATFORMS.into_iter().find(|p| p.triple == triple)
    }

    /// The platform this code was compiled for.
    pub fn host() -> Platform {
        #[cfg(target_arch = "x86_64")]
        return PLATFORMS[0];
        #[cfg(target_arch = "aarch64")]
        return PLATFORMS[1];
    }
}

/// What a row was computed by and for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key {
    pub scenario: String,
    pub triple: String,
    /// The core content version: the MFDK's hashing and entry rules.
    pub content_version: u32,
    pub compute_version: u32,
    pub state_version: u32,
}

impl Key {
    /// The key of `scenario` on `triple` at the content, compute and state
    /// versions `versions`.
    pub fn new(scenario: &str, triple: &str, versions: [u32; 3]) -> Key {
        let [content_version, compute_version, state_version] = versions;
        Key {
            scenario: scenario.to_owned(),
            triple: triple.to_owned(),
            content_version,
            compute_version,
            state_version,
        }
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} on {} (content {}, compute {}, state {})",
            self.scenario,
            self.triple,
            self.content_version,
            self.compute_version,
            self.state_version
        )
    }
}

/// One golden row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub key: Key,
    /// Computed under emulation on a host of another arch. A row keeps
    /// the tag once a native run confirms it.
    pub emulated: bool,
    /// Digest of the native build inputs. Absent on older rows and under emulation.
    pub source: Option<String>,
    /// The hash of each output's ticks, by output name.
    pub outputs: BTreeMap<String, String>,
    /// The hash of the state after each command.
    pub state: String,
}

impl Row {
    /// A native row of `key` with the output hashes `outputs` and the state
    /// hash `state`.
    pub fn new<'a>(
        key: Key,
        outputs: impl IntoIterator<Item = (&'a str, &'a str)>,
        state: &str,
    ) -> Row {
        Row {
            key,
            emulated: false,
            source: None,
            outputs: outputs
                .into_iter()
                .map(|(name, hash)| (name.to_owned(), hash.to_owned()))
                .collect(),
            state: state.to_owned(),
        }
    }

    /// Whether `other` holds the same hashes, whatever its tag.
    pub fn same_hashes(&self, other: &Row) -> bool {
        self.outputs == other.outputs && self.state == other.state
    }

    fn to_value(&self) -> Value {
        let mut value = json!({
            "scenario": self.key.scenario,
            "triple": self.key.triple,
            "contentVersion": self.key.content_version,
            "computeVersion": self.key.compute_version,
            "stateVersion": self.key.state_version,
            "emulated": self.emulated,
            "outputs": self.outputs,
            "state": self.state,
        });
        if let Some(source) = &self.source {
            value["source"] = source.as_str().into();
        }
        value
    }

    fn from_value(value: &Value) -> Result<Row, Error> {
        let row = value
            .as_object()
            .ok_or_else(|| Error::new("a row is an object"))?;
        const FIELDS: [&str; 9] = [
            "scenario",
            "triple",
            "contentVersion",
            "computeVersion",
            "stateVersion",
            "emulated",
            "outputs",
            "state",
            "source",
        ];
        if let Some(unknown) = row.keys().find(|k| !FIELDS.contains(&k.as_str())) {
            return Err(Error::new(format!("a row has no field {unknown}")));
        }
        let text = |name: &str| -> Result<String, Error> {
            row.get(name)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| Error::new(format!("a row's {name} is a string")))
        };
        let version = |name: &str| -> Result<u32, Error> {
            row.get(name)
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| Error::new(format!("a row's {name} is a u32")))
        };
        let outputs = row
            .get("outputs")
            .and_then(Value::as_object)
            .ok_or_else(|| Error::new("a row's outputs is an object"))?
            .iter()
            .map(|(name, hash)| match hash.as_str() {
                Some(hash) => Ok((name.clone(), hash.to_owned())),
                None => Err(Error::new(format!("the hash of output {name} is a string"))),
            })
            .collect::<Result<_, _>>()?;
        Ok(Row {
            source: row.get("source").map(|_| text("source")).transpose()?,
            key: Key {
                scenario: text("scenario")?,
                triple: text("triple")?,
                content_version: version("contentVersion")?,
                compute_version: version("computeVersion")?,
                state_version: version("stateVersion")?,
            },
            emulated: row
                .get("emulated")
                .and_then(Value::as_bool)
                .ok_or_else(|| Error::new("a row's emulated is a boolean"))?,
            outputs,
            state: text("state")?,
        })
    }
}

/// The rows of one scenario, by key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Table(BTreeMap<Key, Row>);

impl Table {
    /// The table in `text`, the format [`Table::to_text`] writes. Two rows
    /// of one key are refused.
    pub fn parse(text: &[u8]) -> Result<Table, Error> {
        let value = jcs::from_slice(text).map_err(Error::new)?;
        let rows = value
            .as_array()
            .ok_or_else(|| Error::new("a row table is an array"))?;
        let mut table = Table::default();
        for row in rows {
            let row = Row::from_value(row)?;
            if table.0.contains_key(&row.key) {
                return Err(Error::new(format!("two rows of {}", row.key)));
            }
            table.insert(row);
        }
        Ok(table)
    }

    /// The table as text: one row per line, in key order.
    pub fn to_text(&self) -> String {
        let rows: Vec<String> = self
            .0
            .values()
            .map(|row| jcs::to_string(&row.to_value()).expect("a row holds no inexact number"))
            .collect();
        if rows.is_empty() {
            "[]\n".to_owned()
        } else {
            format!("[\n{}\n]\n", rows.join(",\n"))
        }
    }

    pub fn get(&self, key: &Key) -> Option<&Row> {
        self.0.get(key)
    }

    /// Puts `row` in, in place of any row of its key.
    pub fn insert(&mut self, row: Row) {
        self.0.insert(row.key.clone(), row);
    }

    pub fn remove(&mut self, key: &Key) -> Option<Row> {
        self.0.remove(key)
    }

    pub fn rows(&self) -> impl Iterator<Item = &Row> {
        self.0.values()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// A row or a row table that cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(String);

impl Error {
    fn new(message: impl Into<String>) -> Error {
        Error(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    fn row_value(row: &Row) -> Map<String, Value> {
        match row.to_value() {
            Value::Object(map) => map,
            _ => unreachable!("a row is an object"),
        }
    }

    fn row(scenario: &str, triple: &str, compute: u32) -> Row {
        Row::new(
            Key::new(scenario, triple, [1, compute, 1]),
            [("out", "aa")],
            "bb",
        )
    }

    // Rows are written in key order whatever order they were inserted in,
    // so two blesses of the same rows write the same bytes.
    #[test]
    fn a_table_writes_its_rows_in_key_order() {
        let mut a = Table::default();
        a.insert(row("s", "x86_64-unknown-linux-gnu", 2));
        a.insert(row("s", "aarch64-unknown-linux-gnu", 1));
        a.insert(row("s", "x86_64-unknown-linux-gnu", 1));
        let mut b = Table::default();
        for r in a.rows().cloned().collect::<Vec<_>>().into_iter().rev() {
            b.insert(r);
        }
        assert_eq!(a.to_text(), b.to_text());
        let text = a.to_text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 5);
        assert!(lines[1].contains("aarch64"));
        assert!(lines[2].contains("\"computeVersion\":1") && lines[2].contains("x86_64"));
        assert!(lines[3].contains("\"computeVersion\":2"));
        assert_eq!(Table::parse(text.as_bytes()).unwrap(), a);
    }

    #[test]
    fn an_empty_table_is_an_empty_array() {
        assert_eq!(Table::default().to_text(), "[]\n");
        assert!(Table::parse(b"[]").unwrap().is_empty());
    }

    // Two rows of one key would leave a bless no row to compare with.
    #[test]
    fn a_table_refuses_two_rows_of_one_key() {
        let r = jcs::to_string(&row("s", "t", 1).to_value()).unwrap();
        let text = format!("[{r},{r}]");
        let err = Table::parse(text.as_bytes()).unwrap_err();
        assert!(err.to_string().starts_with("two rows of s on t"), "{err}");
    }

    #[test]
    fn a_row_with_an_unknown_or_missing_field_is_refused() {
        let mut value = row_value(&row("s", "t", 1));
        value.insert("extra".into(), json!(1));
        let err = Row::from_value(&Value::Object(value.clone())).unwrap_err();
        assert_eq!(err.to_string(), "a row has no field extra");
        value.remove("extra");
        value.remove("state");
        let err = Row::from_value(&Value::Object(value)).unwrap_err();
        assert_eq!(err.to_string(), "a row's state is a string");
    }

    #[test]
    fn a_version_beyond_u32_is_refused() {
        let mut value = row_value(&row("s", "t", 1));
        value.insert("computeVersion".into(), json!(1u64 << 32));
        let err = Row::from_value(&Value::Object(value)).unwrap_err();
        assert_eq!(err.to_string(), "a row's computeVersion is a u32");
    }

    #[test]
    fn the_tag_is_no_part_of_the_hashes() {
        let native = row("s", "t", 1);
        let emulated = Row {
            emulated: true,
            ..native.clone()
        };
        assert!(native.same_hashes(&emulated));
        assert_ne!(native, emulated);
    }

    #[test]
    fn platforms_map_to_triples_both_ways() {
        let arm = Platform::named("linux/arm64").unwrap();
        assert_eq!(arm.triple, "aarch64-unknown-linux-gnu");
        assert_eq!(Platform::of_triple(arm.triple), Some(arm));
        assert_eq!(Platform::named("linux/riscv64"), None);
        assert!(PLATFORMS.contains(&Platform::host()));
    }
}
