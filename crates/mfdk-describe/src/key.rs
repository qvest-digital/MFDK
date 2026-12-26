//! The digests a replica set compares: one per command, the compatibility
//! key, and the config hash.
//!
//! ```text
//!   descriptor --+-- each command entry, docs left out ------> command digest
//!                |
//!                +-- versions, maxBytes, signalMaxBytes,
//!                |   depths, content-
//!                |   affecting extensions, devices
//!                |   (the lock's key components) ----------+
//!   booking -----+-- `key` values -------------------------+--> compatibility key
//!   core, binary --- core versions, admission bounds,      |
//!                    target triple, CPU baseline, version  |
//!                    and digest of each content-affecting  |
//!                    extension ----------------------------+
//!   booking -------- `breaking` values, mode resolved from the
//!                    mode keys, family member names and the
//!                    `breaking` timing keys -----------------> config hash
//!   descriptor ----- rate, block and depth of a domain
//!                    with an output -------------------------^
//! ```

use crate::declare::Command;
use crate::describe::Mode;
use crate::descriptor::sha256;
use crate::family::Families;
use crate::jcs;
use crate::vocab::{Change, Docs, VocabError};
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
///     effect: Default::default(),
///     quantise: Default::default(),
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
/// the names of the content-affecting extensions and the device backends,
/// and an `unbounded` component's largest signal state.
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
///         "extensions": [],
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
    let extensions: Vec<&Value> = content_affecting(descriptor).collect();
    let mut key = json!({
        "computeVersion": descriptor["function"]["computeVersion"],
        "derivationVersion": component["state"]["version"],
        "stateMaxBytes": component["state"]["maxBytes"],
        "depths": depths,
        "extensions": extensions,
        "backends": backends,
    });
    if let Some(bytes) = component["state"].get("signalMaxBytes") {
        key["signalMaxBytes"] = bytes.clone();
    }
    key
}

/// The names of the extensions of `descriptor` that change content; one
/// that does not declare `contentAffecting` counts as one.
fn content_affecting(descriptor: &Value) -> impl Iterator<Item = &Value> {
    descriptor["extensions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["contentAffecting"] != false)
        .map(|e| &e["name"])
}

/// An extension as the binary links it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionPin {
    pub version: String,
    /// What `Cargo.lock` recorded for the package when the lock was
    /// written: a registry package's checksum, `sha256:<hex>`, or a git
    /// package's commit, `git:<commit>`. A path package and a C extension
    /// have none, and their version alone pins them. Start checks the
    /// version against the binary, not the digest.
    pub digest: Option<String>,
}

/// A content-affecting extension of the descriptor that
/// [`Core::extensions`] does not pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpinnedExtension(pub String);

impl std::fmt::Display for UnpinnedExtension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the content-affecting extension {} declares no version, so the lock pins none",
            self.0
        )
    }
}

impl std::error::Error for UnpinnedExtension {}

/// The core content version of this MFDK: the version of the entry
/// semantics and of the hashing and fingerprint rules, golden rows'
/// included. A release that changes one of them raises it.
pub const CONTENT_VERSION: u32 = 1;

/// The version of this MFDK's NMOS projection of a function. A release
/// that changes the projection raises it.
pub const NMOS_PROJECTION_VERSION: u32 = 1;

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
    /// The extensions the binary links, by name. The key takes those the
    /// descriptor marks content-affecting.
    pub extensions: BTreeMap<String, ExtensionPin>,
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
/// binary's facts, among them the version and digest of each
/// content-affecting extension. A content-affecting extension that
/// `core` does not pin is refused, naming it: its version and digest
/// would otherwise be missing from the key. Replicas of equal keys run
/// side by side as peers.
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
///     extensions: Default::default(),
/// };
/// let key = compatibility_key(&descriptor, &json!({}), &core).unwrap();
/// // An explicit default and a roll value keep the key.
/// let rolled = json!({"gain": 0, "label": "studio 2"});
/// assert_eq!(compatibility_key(&descriptor, &rolled, &core).unwrap(), key);
/// // A key value and the binary's target each move it.
/// assert_ne!(compatibility_key(&descriptor, &json!({"gain": 1}), &core).unwrap(), key);
/// let arm = Core { target_triple: "aarch64-unknown-linux-gnu".into(), ..core.clone() };
/// assert_ne!(compatibility_key(&descriptor, &json!({}), &arm).unwrap(), key);
/// ```
pub fn compatibility_key(
    descriptor: &Value,
    config: &Value,
    core: &Core,
) -> Result<String, UnpinnedExtension> {
    let pins = content_affecting(descriptor)
        .map(|name| {
            let name = name.as_str().unwrap_or_default();
            let pin = core
                .extensions
                .get(name)
                .ok_or_else(|| UnpinnedExtension(name.to_owned()))?;
            Ok(json!({"version": pin.version, "digest": pin.digest}))
        })
        .collect::<Result<Vec<Value>, UnpinnedExtension>>()?;
    Ok(digest(&json!({
        "components": key_components(descriptor),
        "extensionPins": pins,
        "keyValues": of_class(descriptor, config, "key"),
        "contentVersion": core.content_version,
        "nmosProjectionVersion": core.nmos_projection_version,
        "admissionBounds": core.admission_bounds,
        "targetTriple": core.target_triple,
        "cpuBaseline": core.cpu_baseline,
    })))
}

/// The mode a booking runs in: the booking's mode
/// keys `redundancy` resolved against the profile of `descriptor`'s
/// component. An omitted key takes the default mode's value, and
/// `witness` is ignored when `enabled` is false.
pub fn mode(descriptor: &Value, redundancy: &Value) -> Mode {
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
        (false, _, _) | (true, false, false) => Mode::Singleton,
        (true, true, false) => Mode::Lockstep,
        (true, false, true) => Mode::TwoPlusWitness,
        (true, true, true) if key("witness", default == "2w") => Mode::TwoPlusWitness,
        (true, true, true) => Mode::Lockstep,
    }
}

/// The config hash of a booking: its `breaking` values from `config`, the
/// mode its mode keys `redundancy` select, the names of the ports of
/// `descriptor` in order, the member names of each family of either
/// direction, in member order, and what of its resolved
/// timing keys `timing` the hash takes ([`crate::timing::hashed`]). A
/// replica of another config hash takes no snapshot of the set.
///
/// ```
/// use mfdk_describe::family::Families;
/// use mfdk_describe::key::config_hash;
/// use serde_json::{Value, json};
///
/// let descriptor = json!({
///     "parameters": {"channels": {"change": "breaking", "default": 2}},
///     "components": [{"profile": {
///         "values": ["singleton", "lockstep"], "witness": true, "default": "singleton",
///     }}],
/// });
/// let none = Families::default();
/// let hash = |config: &Value, redundancy: &Value| {
///     config_hash(&descriptor, config, redundancy, &Value::Null, &none)
/// };
/// let singleton = hash(&json!({}), &json!({}));
/// // `witness` is ignored when `enabled` is false.
/// let ignored = json!({"enabled": false, "witness": true});
/// assert_eq!(hash(&json!({"channels": 2}), &ignored), singleton);
/// assert_ne!(hash(&json!({}), &json!({"enabled": true})), singleton);
/// ```
pub fn config_hash(
    descriptor: &Value,
    config: &Value,
    redundancy: &Value,
    timing: &Value,
    families: &Families,
) -> String {
    // The log, the state and the reports name a port by its index, so
    // replicas that number their ports differently cannot share them. A
    // family stands at its place, its members being in name order.
    let names = |direction: &str| -> Vec<&Value> {
        let ports = descriptor["components"][0][direction].as_array();
        (ports.into_iter().flatten().map(|p| &p["name"])).collect()
    };
    let mut hashed = json!({
        "breaking": of_class(descriptor, config, "breaking"),
        "mode": mode(descriptor, redundancy).name(),
        "inputs": families.inputs,
        "outputs": families.outputs,
        "ports": {"inputs": names("inputs"), "outputs": names("outputs")},
    });
    if let Some(timing) = crate::timing::hashed(timing) {
        hashed["timing"] = timing;
    }
    hashed["domains"] = output_domains(descriptor);
    digest(&hashed)
}

/// The rate, block and depth, as declared, of each domain with an output.
/// Replicas of two rates or blocks put the switch from one compatibility
/// key to the other at different times, so both could commit a tick, and a
/// depth moves the write lateness and earliest commit the outputs publish.
/// A domain without an output has neither.
fn output_domains(descriptor: &Value) -> Value {
    let component = &descriptor["components"][0];
    let outputs = component["outputs"].as_array();
    let has_output = |name: &str| outputs.is_some_and(|o| o.iter().any(|o| o["domain"] == name));
    let domains: Map<String, Value> = (component["domains"].as_object().into_iter().flatten())
        .filter(|(name, _)| has_output(name))
        .map(|(name, d)| {
            let entry = json!({"rate": d["rate"], "block": d["block"], "depth": d["depth"]});
            (name.clone(), entry)
        })
        .collect();
    domains.into()
}

/// The highest change class the step from descriptor `old` to `new`
/// reaches at the default values: `breaking` when the config hash of the
/// defaults in the default mode differs, `key` when the key components
/// or the `key` values of the defaults differ, else `roll`. An
/// instance's own values, the members of its families and the extension
/// pins of the lock are not compared.
///
/// ```
/// use mfdk_describe::key::release_change;
/// use mfdk_describe::vocab::Change;
/// use serde_json::json;
///
/// let v1 = json!({
///     "function": {"name": "gain", "computeVersion": 1},
///     "parameters": {
///         "gain": {"change": "key", "default": 0},
///         "label": {"change": "roll", "default": ""},
///     },
///     "components": [{"profile": {"values": ["singleton"], "default": "singleton"}}],
/// });
/// let mut v2 = v1.clone();
/// v2["parameters"]["label"]["default"] = json!("studio");
/// assert_eq!(release_change(&v1, &v2), Change::Roll);
/// v2["parameters"]["gain"]["default"] = json!(1);
/// assert_eq!(release_change(&v1, &v2), Change::Key);
/// v2["parameters"]["channels"] = json!({"change": "breaking", "default": 2});
/// assert_eq!(release_change(&v1, &v2), Change::Breaking);
/// ```
pub fn release_change(old: &Value, new: &Value) -> Change {
    let none = Families::default();
    let defaults = json!({});
    let hash = |d: &Value| config_hash(d, &defaults, &defaults, &Value::Null, &none);
    let key = |d: &Value| (key_components(d), of_class(d, &defaults, "key"));
    if hash(old) != hash(new) {
        Change::Breaking
    } else if key(old) != key(new) {
        Change::Key
    } else {
        Change::Roll
    }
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
            effect: Default::default(),
            quantise: Default::default(),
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
        let mut step = command();
        step.effect = crate::declare::Effect::Step;
        for changed in [admin, later, ahead, step] {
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
            "extensions": [
                {"name": "ext", "contentAffecting": true},
                {"name": "meter", "contentAffecting": false},
            ],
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
            extensions: BTreeMap::from([
                ("ext".to_owned(), pin("1.0.0", "sha256:e0")),
                ("meter".to_owned(), pin("1.0.0", "sha256:m0")),
            ]),
        }
    }

    fn pin(version: &str, digest: &str) -> ExtensionPin {
        ExtensionPin {
            version: version.into(),
            digest: Some(digest.into()),
        }
    }

    #[test]
    fn the_key_moves_with_each_component_and_not_with_a_command_or_a_roll_value() {
        let config = json!({"gain": 0, "channels": 2, "label": "a"});
        let key = compatibility_key(&descriptor(), &config, &core()).unwrap();
        let mut same = descriptor();
        same["components"][0]["commands"]["set_gain"]["digest"] = "sha256:01".into();
        assert_eq!(
            compatibility_key(&descriptor(), &json!({}), &core()).unwrap(),
            key,
            "omitted"
        );
        assert_eq!(
            compatibility_key(&same, &config, &core()).unwrap(),
            key,
            "command"
        );
        let roll = json!({"gain": 0, "channels": 2, "label": "b"});
        assert_eq!(
            compatibility_key(&descriptor(), &roll, &core()).unwrap(),
            key,
            "roll"
        );
        let breaking = json!({"gain": 0, "channels": 4, "label": "a"});
        assert_eq!(
            compatibility_key(&descriptor(), &breaking, &core()).unwrap(),
            key,
            "breaking"
        );

        let edits: [fn(&mut Value); 8] = [
            |d| d["function"]["computeVersion"] = 2.into(),
            |d| d["components"][0]["state"]["version"] = 2.into(),
            |d| d["components"][0]["state"]["maxBytes"] = 2048.into(),
            |d| d["components"][0]["state"]["signalMaxBytes"] = 4096.into(),
            |d| d["components"][0]["domains"]["audio"]["depth"] = 2.into(),
            |d| d["extensions"][0]["contentAffecting"] = false.into(),
            |d| d["extensions"][1]["contentAffecting"] = true.into(),
            |d| {
                d["extensions"][1]
                    .as_object_mut()
                    .unwrap()
                    .remove("contentAffecting");
            },
        ];
        for edit in edits {
            let mut d = descriptor();
            edit(&mut d);
            assert_ne!(compatibility_key(&d, &config, &core()).unwrap(), key, "{d}");
        }
        let mut d = descriptor();
        d["components"][0]["devices"][0]["backend"]["accelerator"]["arch"] = "a2".into();
        assert_ne!(
            compatibility_key(&d, &config, &core()).unwrap(),
            key,
            "arch"
        );
        let value = json!({"gain": 1, "channels": 2, "label": "a"});
        assert_ne!(
            compatibility_key(&descriptor(), &value, &core()).unwrap(),
            key,
            "key value"
        );
        let cores: [fn(&mut Core); 7] = [
            |c| c.content_version = 2,
            |c| c.nmos_projection_version = 2,
            |c| {
                c.admission_bounds.insert("dedup_keys".into(), 1);
            },
            |c| c.target_triple = "aarch64-unknown-linux-gnu".into(),
            |c| c.cpu_baseline = "x86-64-v4".into(),
            |c| {
                c.extensions.insert("ext".into(), pin("1.0.1", "sha256:e0"));
            },
            |c| {
                c.extensions.insert("ext".into(), pin("1.0.0", "sha256:e1"));
            },
        ];
        for edit in cores {
            let mut c = core();
            edit(&mut c);
            assert_ne!(
                compatibility_key(&descriptor(), &config, &c).unwrap(),
                key,
                "{c:?}"
            );
        }
    }

    /// Replicas that differ only in an extension that changes no content
    /// still peer.
    #[test]
    fn an_extension_that_changes_no_content_stays_out_of_the_key() {
        let key = compatibility_key(&descriptor(), &json!({}), &core()).unwrap();
        let mut c = core();
        c.extensions
            .insert("meter".into(), pin("2.0.0", "sha256:m1"));
        assert_eq!(
            compatibility_key(&descriptor(), &json!({}), &c).unwrap(),
            key
        );
        c.extensions.remove("meter");
        assert_eq!(
            compatibility_key(&descriptor(), &json!({}), &c).unwrap(),
            key
        );
        let mut d = descriptor();
        d["extensions"].as_array_mut().unwrap().pop();
        assert_eq!(compatibility_key(&d, &json!({}), &core()).unwrap(), key);
        assert_eq!(key_components(&d), key_components(&descriptor()));
        assert_eq!(key_components(&d)["extensions"], json!(["ext"]));
    }

    /// A content-affecting extension without a pin would enter the key as
    /// nothing, so two binaries linking different versions would peer.
    #[test]
    fn a_content_affecting_extension_without_a_pin_is_refused() {
        let mut c = core();
        c.extensions.remove("ext");
        let e = compatibility_key(&descriptor(), &json!({}), &c).unwrap_err();
        assert_eq!(e, UnpinnedExtension("ext".into()));
        assert!(e.to_string().contains("ext"), "{e}");
    }

    // A timing key at its baseline and an omitted one configure the same
    // instance, so writing one out leaves a set's store bound to its hash.
    #[test]
    fn a_timing_key_at_its_baseline_hashes_as_an_omitted_one() {
        let families = Families {
            inputs: BTreeMap::from([("mics".to_owned(), vec!["mic-1".to_owned()])]),
            outputs: BTreeMap::from([("aux".to_owned(), vec!["aux-1".to_owned()])]),
        };
        let enabled = json!({"enabled": true});
        let config = json!({"gain": 0, "channels": 2, "label": "a"});
        let hash =
            |timing: &Value| config_hash(&descriptor(), &config, &enabled, timing, &families);
        let omitted = hash(&Value::Null);
        for timing in [
            json!({"raiseMs": 1}),
            json!({"raiseMs": 1, "aheadMs": 0, "inputs": {"a": {"offset": 0, "floorMs": 9}}}),
        ] {
            assert_eq!(hash(&timing), omitted, "{timing}");
        }
    }

    // Two releases whose literal rate or block differs switch keys at
    // different times, so a roll between them could give a tick two
    // contents. A deeper domain publishes a later write lateness and
    // earliest commit. A domain without an output does neither.
    #[test]
    fn the_rate_block_and_depth_of_a_domain_with_an_output_make_a_release_breaking() {
        let release = |rate: Value, block: Value, depth: u8, output: bool| {
            let mut d = descriptor();
            // A roll to another block comes with another compute version.
            d["function"]["computeVersion"] = block.clone();
            d["components"][0]["domains"]["audio"] =
                json!({"rate": rate, "block": block, "depth": depth});
            if output {
                d["components"][0]["outputs"] = json!([{"name": "out", "domain": "audio"}]);
            }
            d
        };
        let hz = |n: u32| json!({"lit": [n, 1]});
        for (rate, block, depth) in [
            (hz(48_000), 48, 1),
            (hz(96_000), 960, 1),
            (json!({"param": "rate"}), 960, 1),
            (hz(48_000), 960, 2),
        ] {
            let step = |output| {
                release_change(
                    &release(hz(48_000), json!(960), 1, output),
                    &release(rate.clone(), json!(block), depth, output),
                )
            };
            assert_eq!(step(true), Change::Breaking, "{rate} {block} {depth}");
            assert_ne!(step(false), Change::Breaking, "{rate} {block} {depth}");
        }
    }

    // Replicated entries and reports name a port by its index: a release
    // that moves, adds, drops or renames one shares nothing with a set of
    // the one before. An unchanged release keeps its hash whatever order
    // the values are written in.
    #[test]
    fn the_ports_in_order_enter_the_config_hash() {
        let release = |inputs: &[&str], outputs: &[&str]| {
            let ports = |names: &[&str]| -> Vec<Value> {
                names.iter().map(|n| json!({"name": n})).collect()
            };
            let mut d = descriptor();
            d["components"][0]["inputs"] = ports(inputs).into();
            d["components"][0]["outputs"] = ports(outputs).into();
            d
        };
        let hash = |d: &Value, config: &str| {
            let config = serde_json::from_str(config).unwrap();
            config_hash(d, &config, &json!({}), &Value::Null, &Families::default())
        };
        let old = release(&["a", "b"], &["x", "y"]);
        let values = r#"{"channels": 2, "gain": 0}"#;
        let same = release(&["a", "b"], &["x", "y"]);
        assert_eq!(
            hash(&old, values),
            hash(&same, r#"{"gain": 0, "channels": 2}"#)
        );
        for (inputs, outputs) in [
            (&["b", "a"][..], &["x", "y"][..]),
            (&["a", "b"], &["y", "x"]),
            (&["a", "b", "c"], &["x", "y"]),
            (&["a"], &["x", "y"]),
            (&["a", "c"], &["x", "y"]),
        ] {
            let new = release(inputs, outputs);
            assert_ne!(
                hash(&new, values),
                hash(&old, values),
                "{inputs:?} {outputs:?}"
            );
            assert_eq!(release_change(&old, &new), Change::Breaking);
        }
    }

    #[test]
    fn the_config_hash_covers_breaking_values_modes_members_and_timing() {
        let families = |input: &str, output: &str| Families {
            inputs: BTreeMap::from([("mics".to_owned(), vec![input.to_owned()])]),
            outputs: BTreeMap::from([("aux".to_owned(), vec![output.to_owned()])]),
        };
        let mics = families("mic-1", "aux-1");
        let mode = json!({"enabled": true});
        let config = json!({"gain": 0, "channels": 2, "label": "a"});
        let timing = json!({"raiseMs": 1});
        let hash = config_hash(&descriptor(), &config, &mode, &timing, &mics);
        for other in [
            json!({"gain": 1, "channels": 2, "label": "a"}),
            json!({"gain": 0, "channels": 2, "label": "b"}),
        ] {
            assert_eq!(
                config_hash(&descriptor(), &other, &mode, &timing, &mics),
                hash
            );
        }
        let omitted = json!({"label": "b"});
        assert_eq!(
            config_hash(&descriptor(), &omitted, &mode, &timing, &mics),
            hash
        );
        let lockstep = json!({"enabled": true, "witness": false});
        assert_eq!(
            config_hash(&descriptor(), &config, &lockstep, &timing, &mics),
            hash,
            "an explicit default mode key"
        );
        let breaking = json!({"gain": 0, "channels": 4, "label": "a"});
        assert_ne!(
            config_hash(&descriptor(), &breaking, &mode, &timing, &mics),
            hash
        );
        let witnessed = json!({"enabled": true, "witness": true});
        assert_ne!(
            config_hash(&descriptor(), &config, &witnessed, &timing, &mics),
            hash
        );
        let raised = json!({"raiseMs": 2});
        assert_ne!(
            config_hash(&descriptor(), &config, &mode, &raised, &mics),
            hash
        );
        for members in [families("mic-2", "aux-1"), families("mic-1", "aux-2")] {
            assert_ne!(
                config_hash(&descriptor(), &config, &mode, &timing, &members),
                hash
            );
        }

        let singleton = config_hash(&descriptor(), &config, &json!({}), &timing, &mics);
        assert_ne!(singleton, hash);
        for alike in [
            json!({"enabled": false}),
            json!({"enabled": false, "witness": true}),
        ] {
            assert_eq!(
                config_hash(&descriptor(), &config, &alike, &timing, &mics),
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
            assert_eq!(mode(&all, &keys).name(), expected, "{keys}");
        }
        let pair = profile(&["lockstep"], true, "2w");
        assert_eq!(mode(&pair, &json!({})).name(), "2w");
        assert_eq!(mode(&pair, &json!({"enabled": false})).name(), "2w");
        assert_eq!(mode(&pair, &json!({"witness": false})).name(), "lockstep");
        let witnessed = profile(&["singleton"], true, "singleton");
        assert_eq!(mode(&witnessed, &json!({"enabled": true})).name(), "2w");
        assert_eq!(
            mode(&profile(&["lockstep"], false, "lockstep"), &json!({})).name(),
            "lockstep"
        );
        assert_eq!(
            mode(
                &profile(&["singleton"], false, "singleton"),
                &json!({"enabled": true})
            )
            .name(),
            "singleton"
        );
    }
}
