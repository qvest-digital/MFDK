//! The digests a replica set compares: one per command, the compatibility
//! key, and the config hash.
//!
//! ```text
//!   descriptor --+-- each command entry, docs left out ------> command digest
//!                |
//!                +-- versions, maxBytes, depths, extensions,
//!                |   devices (the lock's key components) --+
//!   booking -----+-- `key` values -------------------------+--> compatibility key
//!   core, binary --- core versions, admission bounds,      |
//!                    target triple, CPU baseline ----------+
//!   booking -------- `breaking` values, mode keys,
//!                    family member names ----------------------> config hash
//! ```

use crate::declare::Command;
use crate::descriptor::sha256;
use crate::jcs;
use crate::vocab::{Docs, VocabError};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

/// `sha256:` and the hex digest of the canonical JSON of `value`.
fn digest(value: &Value) -> String {
    sha256(&jcs::to_vec(value).expect("a vocabulary value holds exact numbers"))
}

/// The digest of a command: SHA-256 over the canonical JSON of its entry,
/// every default resolved and the description and `ui` hints left out, so
/// an omitted and an explicit default hash alike and a doc edit keeps it.
pub fn command_digest(command: &Command) -> Result<String, VocabError> {
    Ok(digest(&command.entry(Docs::Omit)?))
}

/// The components of the compatibility key a descriptor fixes: the
/// compute and derivation versions, the state bound, each domain's depth,
/// the extensions and the device backends.
pub fn key_components(descriptor: &Value) -> Value {
    let component = &descriptor["components"][0];
    let depths: Map<String, Value> = component["domains"]
        .as_object()
        .map(|domains| {
            domains
                .iter()
                .map(|(name, d)| (name.clone(), d["depth"].clone()))
                .collect()
        })
        .unwrap_or_default();
    let backends: Vec<Value> = component["devices"]
        .as_array()
        .map(|devices| devices.iter().map(|d| d["backend"].clone()).collect())
        .unwrap_or_default();
    json!({
        "computeVersion": descriptor["function"]["computeVersion"],
        "derivationVersion": component["state"]["version"],
        "stateMaxBytes": component["state"]["maxBytes"],
        "depths": depths,
        "extensions": descriptor["extensions"],
        "backends": backends,
    })
}

/// What the replica core and the binary add to the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Core {
    /// The version of the entry semantics, hashing and fingerprint rules.
    pub content_version: u32,
    /// The version of the NMOS projection.
    pub nmos_projection_version: u32,
    /// The admission bounds, such as dedup retention and caps, by name.
    pub admission_bounds: BTreeMap<String, u64>,
    pub target_triple: String,
    /// The CPU baseline the binary is built at: the descriptor's raised
    /// `cpuBaseline` for the target's arch where it declares one, else
    /// the fixed baseline of that arch.
    pub cpu_baseline: String,
}

/// The values of the parameters of `class` in `config`, the booking's
/// parameter object, by the change class `descriptor` declares.
fn of_class(descriptor: &Value, config: &Value, class: &str) -> Value {
    let Some(parameters) = descriptor["parameters"].as_object() else {
        return json!({});
    };
    let values: Map<String, Value> = parameters
        .iter()
        .filter(|(_, p)| p["change"] == class)
        .map(|(name, _)| (name.clone(), config[name].clone()))
        .collect();
    Value::Object(values)
}

/// The compatibility key of a replica: the descriptor's key components,
/// the booking's `key` values from `config`, and the core's and the
/// binary's facts. Replicas of equal keys run side by side as peers.
pub fn compatibility_key(descriptor: &Value, config: &Value, core: &Core) -> String {
    digest(&json!({
        "components": key_components(descriptor),
        "keyValues": of_class(descriptor, config, "key"),
        "contentVersion": core.content_version,
        "nmosProjectionVersion": core.nmos_projection_version,
        "admissionBounds": core.admission_bounds,
        "targetTriple": core.target_triple,
        "cpuBaseline": core.cpu_baseline,
    }))
}

/// The config hash of a booking: its `breaking` values from `config`, its
/// mode keys `redundancy`, and the member names of each family, by family
/// name, in member order. A replica of another config hash takes no
/// snapshot of the set.
pub fn config_hash(
    descriptor: &Value,
    config: &Value,
    redundancy: &Value,
    members: &BTreeMap<String, Vec<String>>,
) -> String {
    digest(&json!({
        "breaking": of_class(descriptor, config, "breaking"),
        "redundancy": redundancy,
        "members": members,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::declare::{Role, Timing, Ui};
    use crate::vocab::{Field, IntKind, Type};

    fn command() -> Command {
        Command {
            name: "set_gain".into(),
            args: vec![Field::new("db", Type::int(IntKind::I32)).with_default(json!(0))],
            keys: vec!["/gain".into()],
            affects: None,
            timing: Timing::default(),
            lock: Default::default(),
            role: Role::Operator,
            ui: None,
            doc: None,
        }
    }

    #[test]
    fn a_command_digest_covers_the_declaration_and_not_its_docs() {
        let plain = command_digest(&command()).unwrap();
        let mut documented = command();
        documented.doc = Some("Set the gain.".into());
        documented.args[0].doc = Some("In dB.".into());
        documented.ui = Some(Ui {
            label: Some("Gain".into()),
            ..Ui::default()
        });
        assert_eq!(command_digest(&documented).unwrap(), plain);
        let mut reordered = command();
        reordered.keys = vec!["/gain".into(), "/gain".into()];
        reordered.timing.modes.reverse();
        assert_eq!(
            command_digest(&reordered).unwrap(),
            plain,
            "keys and modes in order"
        );
        let mut admin = command();
        admin.role = Role::Admin;
        let mut later = command();
        later.args[0].default = Some(json!(1));
        let mut ahead = command();
        ahead.timing.max_ahead_ms = 1;
        for changed in [admin, later, ahead] {
            assert_ne!(command_digest(&changed).unwrap(), plain);
        }
    }

    fn descriptor() -> Value {
        json!({
            "function": {"name": "f", "computeVersion": 1},
            "parameters": {
                "gain": {"change": "key"},
                "channels": {"change": "breaking"},
                "label": {"change": "roll"},
            },
            "extensions": [{"name": "ext", "contentAffecting": true}],
            "components": [{
                "state": {"version": 1, "maxBytes": 1024},
                "domains": {"audio": {"depth": 1}},
                "devices": [{"backend": {"accelerator": {"kind": "gpu", "arch": "a1"}}}],
                "commands": {"set_gain": {"digest": "sha256:00"}},
            }],
        })
    }

    fn core() -> Core {
        Core {
            content_version: 1,
            nmos_projection_version: 1,
            admission_bounds: BTreeMap::from([("dedup_keys".to_owned(), 100_000)]),
            target_triple: "x86_64-unknown-linux-gnu".into(),
            cpu_baseline: "x86-64-v3".into(),
        }
    }

    #[test]
    fn the_key_moves_with_each_component_and_not_with_a_command_or_a_roll_value() {
        let config = json!({"gain": 0, "channels": 2, "label": "a"});
        let key = compatibility_key(&descriptor(), &config, &core());
        let mut same = descriptor();
        same["components"][0]["commands"]["set_gain"]["digest"] = "sha256:01".into();
        assert_eq!(compatibility_key(&same, &config, &core()), key, "command");
        let roll = json!({"gain": 0, "channels": 2, "label": "b"});
        assert_eq!(
            compatibility_key(&descriptor(), &roll, &core()),
            key,
            "roll"
        );
        let breaking = json!({"gain": 0, "channels": 4, "label": "a"});
        assert_eq!(
            compatibility_key(&descriptor(), &breaking, &core()),
            key,
            "breaking"
        );

        let edits: [fn(&mut Value); 5] = [
            |d| d["function"]["computeVersion"] = 2.into(),
            |d| d["components"][0]["state"]["version"] = 2.into(),
            |d| d["components"][0]["state"]["maxBytes"] = 2048.into(),
            |d| d["components"][0]["domains"]["audio"]["depth"] = 2.into(),
            |d| d["extensions"][0]["contentAffecting"] = false.into(),
        ];
        for edit in edits {
            let mut d = descriptor();
            edit(&mut d);
            assert_ne!(compatibility_key(&d, &config, &core()), key, "{d}");
        }
        let mut d = descriptor();
        d["components"][0]["devices"][0]["backend"]["accelerator"]["arch"] = "a2".into();
        assert_ne!(compatibility_key(&d, &config, &core()), key, "arch");
        let value = json!({"gain": 1, "channels": 2, "label": "a"});
        assert_ne!(
            compatibility_key(&descriptor(), &value, &core()),
            key,
            "key value"
        );
        let cores: [fn(&mut Core); 5] = [
            |c| c.content_version = 2,
            |c| c.nmos_projection_version = 2,
            |c| {
                c.admission_bounds.insert("dedup_keys".into(), 1);
            },
            |c| c.target_triple = "aarch64-unknown-linux-gnu".into(),
            |c| c.cpu_baseline = "x86-64-v4".into(),
        ];
        for edit in cores {
            let mut c = core();
            edit(&mut c);
            assert_ne!(compatibility_key(&descriptor(), &config, &c), key, "{c:?}");
        }
    }

    #[test]
    fn the_config_hash_covers_breaking_values_modes_and_members() {
        let members = |names: &[&str]| {
            BTreeMap::from([(
                "mics".to_owned(),
                names.iter().map(|n| (*n).to_owned()).collect(),
            )])
        };
        let mode = json!({"enabled": true});
        let config = json!({"gain": 0, "channels": 2, "label": "a"});
        let hash = config_hash(&descriptor(), &config, &mode, &members(&["mic-1"]));
        for other in [
            json!({"gain": 1, "channels": 2, "label": "a"}),
            json!({"gain": 0, "channels": 2, "label": "b"}),
        ] {
            assert_eq!(
                config_hash(&descriptor(), &other, &mode, &members(&["mic-1"])),
                hash
            );
        }
        let breaking = json!({"gain": 0, "channels": 4, "label": "a"});
        assert_ne!(
            config_hash(&descriptor(), &breaking, &mode, &members(&["mic-1"])),
            hash
        );
        let singleton = json!({"enabled": false});
        assert_ne!(
            config_hash(&descriptor(), &config, &singleton, &members(&["mic-1"])),
            hash
        );
        assert_ne!(
            config_hash(&descriptor(), &config, &mode, &members(&["mic-2"])),
            hash
        );
    }
}
