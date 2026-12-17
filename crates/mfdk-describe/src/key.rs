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
//!   booking -------- `breaking` values, mode resolved from the
//!                    mode keys, family member names -----------> config hash
//! ```

use crate::declare::Command;
use crate::descriptor::sha256;
use crate::family::Families;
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
///
/// ```
/// use mfdk_describe::declare::Command;
/// use mfdk_describe::key::command_digest;
/// use mfdk_describe::vocab::{Field, IntKind, Type};
/// use serde_json::{Value, json};
///
/// let point = Type::Struct {
///     fields: vec![Field::new("x", Type::int(IntKind::U8)).with_default(json!(0))],
/// };
/// let nudge = |default: Value| Command {
///     name: "nudge".into(),
///     args: vec![Field::new("to", point.clone()).with_default(default)],
///     keys: vec!["/at".into()],
///     affects: None,
///     timing: Default::default(),
///     lock: Default::default(),
///     role: Default::default(),
///     ui: None,
///     doc: None,
/// };
/// let digest = command_digest(&nudge(json!({}))).unwrap();
/// // The default written out in full is the same default.
/// assert_eq!(command_digest(&nudge(json!({"x": 0}))).unwrap(), digest);
/// let documented = Command { doc: Some("Move the point.".into()), ..nudge(json!({})) };
/// assert_eq!(command_digest(&documented).unwrap(), digest);
/// assert_ne!(command_digest(&nudge(json!({"x": 1}))).unwrap(), digest);
/// ```
pub fn command_digest(command: &Command) -> Result<String, VocabError> {
    Ok(digest(&command.entry(Docs::Omit)?))
}

/// The components of the compatibility key a descriptor fixes: the
/// compute and derivation versions, the state bound, each domain's depth,
/// the extensions and the device backends.
///
/// ```
/// use mfdk_describe::key::key_components;
/// use serde_json::json;
///
/// let descriptor = json!({
///     "function": {"name": "gain", "computeVersion": 2},
///     "components": [{
///         "state": {"version": 1, "maxBytes": 64},
///         "domains": {"tick": {"depth": 1, "computeUs": 200}},
///     }],
/// });
/// assert_eq!(
///     key_components(&descriptor),
///     json!({
///         "computeVersion": 2,
///         "derivationVersion": 1,
///         "stateMaxBytes": 64,
///         "depths": {"tick": 1},
///         "extensions": null,
///         "backends": [],
///     })
/// );
/// ```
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
/// parameter object as the codec decodes it, by the change class
/// `descriptor` declares. An omitted parameter takes its default, so an
/// omitted and an explicit default hash alike.
fn of_class(descriptor: &Value, config: &Value, class: &str) -> Value {
    let Some(parameters) = descriptor["parameters"].as_object() else {
        return json!({});
    };
    let values: Map<String, Value> = parameters
        .iter()
        .filter(|(_, p)| p["change"] == class)
        .map(|(name, p)| {
            let value = config.get(name).unwrap_or(&p["default"]);
            (name.clone(), value.clone())
        })
        .collect();
    Value::Object(values)
}

/// The compatibility key of a replica: the descriptor's key components,
/// the booking's `key` values from `config`, and the core's and the
/// binary's facts. Replicas of equal keys run side by side as peers.
///
/// ```
/// use mfdk_describe::key::{Core, compatibility_key};
/// use serde_json::json;
///
/// let descriptor = json!({
///     "function": {"name": "gain", "computeVersion": 1},
///     "parameters": {
///         "gain": {"change": "key", "default": 0},
///         "label": {"change": "roll", "default": ""},
///     },
///     "components": [{"state": {"version": 1, "maxBytes": 64}, "domains": {"tick": {"depth": 1}}}],
/// });
/// let core = Core {
///     content_version: 1,
///     nmos_projection_version: 1,
///     admission_bounds: Default::default(),
///     target_triple: "x86_64-unknown-linux-gnu".into(),
///     cpu_baseline: "x86-64-v3".into(),
/// };
/// let key = compatibility_key(&descriptor, &json!({}), &core);
/// // An explicit default and a roll value keep the key.
/// let rolled = json!({"gain": 0, "label": "studio 2"});
/// assert_eq!(compatibility_key(&descriptor, &rolled, &core), key);
/// // A key value and the binary's target each move it.
/// assert_ne!(compatibility_key(&descriptor, &json!({"gain": 1}), &core), key);
/// let arm = Core { target_triple: "aarch64-unknown-linux-gnu".into(), ..core.clone() };
/// assert_ne!(compatibility_key(&descriptor, &json!({}), &arm), key);
/// ```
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

/// The mode a booking runs in, by its descriptor name: the booking's mode
/// keys `redundancy` resolved against the profile of `descriptor`'s
/// component. An omitted key takes the default mode's value, and
/// `witness` is ignored when `enabled` is false.
fn mode(descriptor: &Value, redundancy: &Value) -> &'static str {
    let profile = &descriptor["components"][0]["profile"];
    let offers = |m: &str| {
        profile["values"]
            .as_array()
            .is_some_and(|v| v.iter().any(|x| x == m))
    };
    let default = profile["default"].as_str().unwrap_or_default();
    let key = |name: &str, default: bool| {
        redundancy
            .get(name)
            .and_then(Value::as_bool)
            .unwrap_or(default)
    };
    let witness = profile["witness"] == true;
    let enabled = !offers("singleton") || key("enabled", default != "singleton");
    match (enabled, offers("lockstep"), witness) {
        (false, _, _) | (true, false, false) => "singleton",
        (true, true, false) => "lockstep",
        (true, false, true) => "2w",
        (true, true, true) if key("witness", default == "2w") => "2w",
        (true, true, true) => "lockstep",
    }
}

/// The config hash of a booking: its `breaking` values from `config`, the
/// mode its mode keys `redundancy` select, and the member names of each
/// family of either direction, in member order. A replica of another
/// config hash takes no snapshot of the set.
///
/// ```
/// use mfdk_describe::family::Families;
/// use mfdk_describe::key::config_hash;
/// use serde_json::json;
///
/// let descriptor = json!({
///     "parameters": {"channels": {"change": "breaking", "default": 2}},
///     "components": [{"profile": {
///         "values": ["singleton", "lockstep"], "witness": true, "default": "singleton",
///     }}],
/// });
/// let none = Families::default();
/// let singleton = config_hash(&descriptor, &json!({}), &json!({}), &none);
/// // `witness` is ignored when `enabled` is false.
/// let ignored = json!({"enabled": false, "witness": true});
/// assert_eq!(config_hash(&descriptor, &json!({"channels": 2}), &ignored, &none), singleton);
/// let lockstep = json!({"enabled": true});
/// assert_ne!(config_hash(&descriptor, &json!({}), &lockstep, &none), singleton);
/// ```
pub fn config_hash(
    descriptor: &Value,
    config: &Value,
    redundancy: &Value,
    families: &Families,
) -> String {
    digest(&json!({
        "breaking": of_class(descriptor, config, "breaking"),
        "mode": mode(descriptor, redundancy),
        "inputs": families.inputs,
        "outputs": families.outputs,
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
                "gain": {"change": "key", "default": 0},
                "channels": {"change": "breaking", "default": 2},
                "label": {"change": "roll", "default": "a"},
            },
            "extensions": [{"name": "ext", "contentAffecting": true}],
            "components": [{
                "profile": {"values": ["singleton", "lockstep"], "witness": true, "default": "singleton"},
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
        assert_eq!(
            compatibility_key(&descriptor(), &json!({}), &core()),
            key,
            "omitted"
        );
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
        let families = |input: &str, output: &str| Families {
            inputs: BTreeMap::from([("mics".to_owned(), vec![input.to_owned()])]),
            outputs: BTreeMap::from([("aux".to_owned(), vec![output.to_owned()])]),
        };
        let mics = families("mic-1", "aux-1");
        let mode = json!({"enabled": true});
        let config = json!({"gain": 0, "channels": 2, "label": "a"});
        let hash = config_hash(&descriptor(), &config, &mode, &mics);
        for other in [
            json!({"gain": 1, "channels": 2, "label": "a"}),
            json!({"gain": 0, "channels": 2, "label": "b"}),
        ] {
            assert_eq!(config_hash(&descriptor(), &other, &mode, &mics), hash);
        }
        let omitted = json!({"label": "b"});
        assert_eq!(config_hash(&descriptor(), &omitted, &mode, &mics), hash);
        let lockstep = json!({"enabled": true, "witness": false});
        assert_eq!(
            config_hash(&descriptor(), &config, &lockstep, &mics),
            hash,
            "an explicit default mode key"
        );
        let breaking = json!({"gain": 0, "channels": 4, "label": "a"});
        assert_ne!(config_hash(&descriptor(), &breaking, &mode, &mics), hash);
        let witnessed = json!({"enabled": true, "witness": true});
        assert_ne!(config_hash(&descriptor(), &config, &witnessed, &mics), hash);
        for members in [families("mic-2", "aux-1"), families("mic-1", "aux-2")] {
            assert_ne!(config_hash(&descriptor(), &config, &mode, &members), hash);
        }

        let singleton = config_hash(&descriptor(), &config, &json!({}), &mics);
        assert_ne!(singleton, hash);
        for alike in [
            json!({"enabled": false}),
            json!({"enabled": false, "witness": true}),
        ] {
            assert_eq!(
                config_hash(&descriptor(), &config, &alike, &mics),
                singleton,
                "{alike}"
            );
        }
    }

    #[test]
    fn mode_keys_resolve_against_the_profile() {
        let profile = |values: &[&str], witness: bool, default: &str| {
            json!({"components": [{"profile": {
                "values": values, "witness": witness, "default": default,
            }}]})
        };
        let all = profile(&["singleton", "lockstep"], true, "lockstep");
        for (keys, expected) in [
            (json!({}), "lockstep"),
            (json!({"enabled": false, "witness": true}), "singleton"),
            (json!({"witness": true}), "2w"),
        ] {
            assert_eq!(mode(&all, &keys), expected, "{keys}");
        }
        let pair = profile(&["lockstep"], true, "2w");
        assert_eq!(mode(&pair, &json!({})), "2w");
        assert_eq!(mode(&pair, &json!({"enabled": false})), "2w");
        assert_eq!(mode(&pair, &json!({"witness": false})), "lockstep");
        let witnessed = profile(&["singleton"], true, "singleton");
        assert_eq!(mode(&witnessed, &json!({"enabled": true})), "2w");
        assert_eq!(
            mode(&profile(&["lockstep"], false, "lockstep"), &json!({})),
            "lockstep"
        );
        assert_eq!(
            mode(
                &profile(&["singleton"], false, "singleton"),
                &json!({"enabled": true})
            ),
            "singleton"
        );
    }
}
