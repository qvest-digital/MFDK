//! The resolution of an instance's port names against a descriptor's ports.
//!
//! ```text
//!   port name
//!     |
//!     +-- equals a literal port name of its direction? --> that port
//!     |
//!     +-- else the first family of its direction, in declaration order,
//!     |   whose name pattern matches the whole name ----> a member of it
//!     |
//!     +-- else -----------------------------------------> Unmatched
//!
//!   members of each family, ordered byte-wise
//!     --> an input family's member count within its cardinality
//! ```
//!
//! Patterns are matched byte-wise with the `regex` crate, Unicode classes
//! off. That syntax is close to RE2's but not equal to it; a port name of
//! ASCII letters, digits, `-`, `_` and `.` matches alike under both.

use regex::bytes::RegexBuilder;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;

/// The member names of each family, by family name, ordered byte-wise.
pub type Members = BTreeMap<String, Vec<String>>;

/// The families of an instance's ports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Families {
    pub inputs: Members,
    pub outputs: Members,
}

/// Why an instance's ports do not resolve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unresolved {
    /// A port no literal name and no family pattern of its direction takes.
    Unmatched { port: String },
    /// An input family whose member count lies outside its cardinality.
    Cardinality { family: String, members: usize },
    /// A family whose name pattern or cardinality the descriptor does not
    /// state in a form the describe step writes.
    Malformed { family: String },
}

impl fmt::Display for Unresolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unresolved::Unmatched { port } => {
                write!(f, "port {port:?} matches no port and no family")
            }
            Unresolved::Cardinality { family, members } => {
                write!(
                    f,
                    "family {family:?} has {members} members, outside its cardinality"
                )
            }
            Unresolved::Malformed { family } => {
                write!(
                    f,
                    "family {family:?} has no usable name pattern or cardinality"
                )
            }
        }
    }
}

impl std::error::Error for Unresolved {}

/// Resolves the instance's input and output port names against the ports of
/// `descriptor`'s component; `config` is the instance's parameter object,
/// which gives a cardinality bounded by a parameter its value, or the
/// parameter's default where the instance omits it.
///
/// ```
/// use mfdk_describe::family::{Unresolved, resolve};
/// use serde_json::json;
///
/// let descriptor = json!({
///     "parameters": {"max_mics": {"u16": {}, "default": 2, "change": "breaking"}},
///     "components": [{"inputs": [
///         {"name": "mic-00"},
///         {"name": "mics", "namePattern": "^mic-[0-9]{2}$",
///          "cardinality": {"min": 1, "max": {"param": "max_mics"}}},
///     ]}],
/// });
/// let got = resolve(&descriptor, &json!({}), &["mic-10", "mic-00", "mic-02"], &[]).unwrap();
/// assert_eq!(got.inputs["mics"], ["mic-02", "mic-10"]);
/// let three = ["mic-01", "mic-02", "mic-03"];
/// assert_eq!(
///     resolve(&descriptor, &json!({}), &three, &[]),
///     Err(Unresolved::Cardinality { family: "mics".into(), members: 3 }),
/// );
/// assert!(resolve(&descriptor, &json!({"max_mics": 3}), &three, &[]).is_ok());
/// ```
pub fn resolve(
    descriptor: &Value,
    config: &Value,
    inputs: &[&str],
    outputs: &[&str],
) -> Result<Families, Unresolved> {
    let component = &descriptor["components"][0];
    let families = Families {
        inputs: direction(&component["inputs"], inputs)?,
        outputs: direction(&component["outputs"], outputs)?,
    };
    for port in component["inputs"].as_array().into_iter().flatten() {
        let Some(card) = port.get("cardinality") else {
            continue;
        };
        let family = port["name"].as_str().unwrap_or_default().to_owned();
        let max = match &card["max"] {
            Value::Object(p) => p.get("param").and_then(Value::as_str).and_then(|n| {
                config
                    .get(n)
                    .unwrap_or(&descriptor["parameters"][n]["default"])
                    .as_u64()
            }),
            n => n.as_u64(),
        };
        let (Some(min), Some(max)) = (card["min"].as_u64(), max) else {
            return Err(Unresolved::Malformed { family });
        };
        let members = families.inputs.get(&family).map_or(0, Vec::len);
        if !(min..=max).contains(&(members as u64)) {
            return Err(Unresolved::Cardinality { family, members });
        }
    }
    Ok(families)
}

/// The families of one direction: `ports` are the descriptor's entries,
/// `names` the instance's port names.
fn direction(ports: &Value, names: &[&str]) -> Result<Members, Unresolved> {
    let ports = ports.as_array().map(Vec::as_slice).unwrap_or_default();
    let mut literal = Vec::new();
    let mut patterns = Vec::new();
    let mut members = Members::new();
    for port in ports {
        let name = port["name"].as_str().unwrap_or_default();
        match port.get("namePattern") {
            None => literal.push(name),
            Some(p) => {
                let malformed = || Unresolved::Malformed {
                    family: name.to_owned(),
                };
                let regex = RegexBuilder::new(p.as_str().ok_or_else(malformed)?)
                    .unicode(false)
                    .build()
                    .map_err(|_| malformed())?;
                patterns.push((name, regex));
                members.insert(name.to_owned(), Vec::new());
            }
        }
    }
    for &port in names {
        if literal.contains(&port) {
            continue;
        }
        let (family, _) = patterns
            .iter()
            .find(|(_, r)| r.is_match(port.as_bytes()))
            .ok_or_else(|| Unresolved::Unmatched {
                port: port.to_owned(),
            })?;
        members
            .get_mut(*family)
            .expect("every family has an entry")
            .push(port.to_owned());
    }
    for list in members.values_mut() {
        list.sort();
    }
    Ok(members)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn descriptor() -> Value {
        json!({"parameters": {"max_mics": {"default": 2}}, "components": [{
            "inputs": [
                {"name": "mic-00"},
                {"name": "mics", "namePattern": "^mic-[0-9]{2}$",
                 "cardinality": {"min": 1, "max": {"param": "max_mics"}}},
                {"name": "lines", "namePattern": "^(mic|line)-[0-9]+$",
                 "cardinality": {"min": 0, "max": 4}},
            ],
            "outputs": [
                {"name": "pgm"},
                {"name": "aux", "namePattern": "^aux-[0-9]$"},
            ],
        }]})
    }

    fn members(entries: &[(&str, &[&str])]) -> Members {
        entries
            .iter()
            .map(|(f, m)| ((*f).to_owned(), m.iter().map(|n| (*n).to_owned()).collect()))
            .collect()
    }

    #[test]
    fn a_literal_name_wins_then_the_first_matching_family_in_order() {
        let config = json!({"max_mics": 3});
        let got = resolve(
            &descriptor(),
            &config,
            &["mic-10", "mic-00", "line-1", "mic-2", "mic-02"],
            &["aux-1", "pgm", "aux-0"],
        )
        .unwrap();
        assert_eq!(
            got.inputs,
            members(&[
                ("mics", &["mic-02", "mic-10"]),
                ("lines", &["line-1", "mic-2"])
            ])
        );
        assert_eq!(got.outputs, members(&[("aux", &["aux-0", "aux-1"])]));
    }

    #[test]
    fn members_are_ordered_byte_wise() {
        let d = json!({"components": [{"inputs": [
            {"name": "f", "namePattern": "^.+$", "cardinality": {"min": 0, "max": 9}},
        ]}]});
        let got = resolve(&d, &json!({}), &["b", "B", "a", "_"], &[]).unwrap();
        assert_eq!(got.inputs["f"], ["B", "_", "a", "b"]);
    }

    #[test]
    fn an_unmatched_port_and_a_count_outside_the_cardinality_are_refused() {
        let config = json!({"max_mics": 1});
        assert_eq!(
            resolve(&descriptor(), &config, &["mic-01", "tally"], &[]),
            Err(Unresolved::Unmatched {
                port: "tally".into()
            })
        );
        assert_eq!(
            resolve(&descriptor(), &config, &["mic-01"], &["aux-10"]),
            Err(Unresolved::Unmatched {
                port: "aux-10".into()
            })
        );
        assert_eq!(
            resolve(&descriptor(), &config, &["mic-01", "mic-02"], &[]),
            Err(Unresolved::Cardinality {
                family: "mics".into(),
                members: 2
            })
        );
        assert_eq!(
            resolve(&descriptor(), &config, &[], &[]),
            Err(Unresolved::Cardinality {
                family: "mics".into(),
                members: 0
            })
        );
        assert_eq!(
            resolve(
                &descriptor(),
                &json!({}),
                &["mic-01", "mic-02", "mic-03"],
                &[]
            ),
            Err(Unresolved::Cardinality {
                family: "mics".into(),
                members: 3
            }),
            "an omitted parameter bounds at its default"
        );
        resolve(&descriptor(), &json!({}), &["mic-01", "mic-02"], &[]).unwrap();
        let mut undeclared = descriptor();
        undeclared["parameters"] = json!({});
        assert_eq!(
            resolve(&undeclared, &json!({}), &["mic-01"], &[]),
            Err(Unresolved::Malformed {
                family: "mics".into()
            })
        );
    }
}
