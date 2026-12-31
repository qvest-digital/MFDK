//! The checks a process runs before RT set-up, each refusing the start
//! with exit 78 and a message that names the cause.
//!
//! ```text
//! MFDK_DESCRIPTOR_DIGEST  the digest of the descriptor this binary links
//! MFDK_CHART_CONTRACT     the MFDK version this binary is built with
//! lock                    the lock of the descriptor this binary links
//! MFDK_MODE               1, n or 2w, the mode parameters.json selects
//! MFDK_ENGINES            n: an odd count within the descriptor's
//!                         replicas; 2w: 2
//! MFDK_POD_NAME           n and 2w: <MFDK_STATEFULSET>-<slot>, the slot
//!                         below MFDK_ENGINES, whose member flows it writes
//! parameters.json         the instance's config, decoded to Config, and
//!                         the MFDK's groups redundancy and timing
//! io.json                 every literal port configured once, every member of
//!                         a family once, every port declared
//! plan                    the function takes the instance and its members,
//!                         and gives caps to the inputs that take them so
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use mfdk_describe::codec;
use mfdk_describe::declare::{AsValue, Vocabulary};
use mfdk_describe::describe::{
    Component, Describe, Extension, InputFlows, Mode, Plan, Ui, check_plan,
};
use mfdk_describe::descriptor::{check_lock, descriptor, sha256};
use mfdk_describe::family::{Families, Members, resolve};
use mfdk_describe::jcs;
use mfdk_describe::key::{
    CONTENT_VERSION, Core, ExtensionPin, NMOS_PROJECTION_VERSION, compatibility_key, config_hash,
    mode,
};
use mfdk_describe::vocab::RESERVED_PARAMETER;
use mfdk_describe::{metrics, timing};
use mfdk_replica::report::Versions;
use serde_json::Value;

use crate::exit::Exit;

/// The MFDK version a chart passes as `MFDK_CHART_CONTRACT`.
pub const CONTRACT: &str = env!("CARGO_PKG_VERSION");
/// Where the chart mounts the instance's `parameters.json` and `io.json`;
/// `MFDK_CONFIG` names another directory.
pub const CONFIG_DIR: &str = "/etc/mfdk/config";
/// Where the chart mounts the MXL domain; `MFDK_MXL_DOMAIN` names another.
pub const MXL_DOMAIN: &str = "/run/mxl";
/// Where the image holds the function's lock; `MFDK_LOCK` names another
/// file.
pub const LOCK: &str = "/opt/mfdk/share/mfdk/lock.json";

/// What a process runs, once its start checks passed.
#[derive(Debug)]
pub struct Booking<F: Component> {
    pub descriptor: Value,
    pub config: F::Config,
    /// The instance's config as JSON, every parameter at its value.
    pub values: Value,
    /// The instance's timing keys, every key at its value, `null` for a
    /// component that takes none ([`mfdk_describe::timing`]).
    pub timing: Value,
    /// Whether each input exports its commit lateness histogram
    /// ([`mfdk_describe::metrics`]).
    pub input_histogram: bool,
    /// The configured inputs, in the descriptor's order, a family's members
    /// ordered byte-wise.
    pub inputs: Vec<Booked>,
    /// The configured outputs, ordered as the inputs.
    pub outputs: Vec<Booked>,
    /// Each family's member names, ordered byte-wise.
    pub members: Families,
    /// What `plan` gave the instance: the caps of the inputs declared
    /// `caps_from_plan`.
    pub plan: Plan,
    pub domain: PathBuf,
    /// The replica of a lockstep or 2 + W instance; `None` for a singleton.
    pub replica: Option<Replica>,
    /// The instance's config hash, which binds a singleton's journal.
    pub config_hash: [u8; 32],
    /// The extension pins of the lock, by extension.
    pub pins: BTreeMap<String, ExtensionPin>,
}

/// A redundant instance's replica: its place in the set and what binds its
/// store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replica {
    /// Two engines and a witness, else lockstep.
    pub witness: bool,
    /// The engine count.
    pub engines: u32,
    /// The StatefulSet ordinal: the member flows it writes.
    pub slot: u32,
    /// The instance's config hash: its breaking values, mode and family
    /// members.
    pub config_hash: [u8; 32],
    /// The compatibility key it computes under, and the versions of it.
    pub key: [u8; 32],
    pub versions: Versions,
}

/// A configured port: a literal port, or a member of a family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Booked {
    /// The port name: the literal one, or the member's.
    pub name: String,
    /// The flow id io.json gives it.
    pub id: String,
    /// Its entry among the descriptor's ports of its direction: the
    /// literal port, or the family.
    pub entry: usize,
    /// What io.json sets of an output flow's texts.
    pub texts: Texts,
}

/// The texts of an output flow an instance may set; what it leaves out is
/// generated.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Texts {
    pub label: Option<String>,
    /// `<group>:<role>`.
    pub group_hint: Option<String>,
}

/// A port io.json configures: its name, its flow id and its flow's texts.
type Entry = (String, String, Texts);

/// Adds this instance's ports, in the order the config hash takes them, to
/// a refusal over that hash, which alone does not say that a release moved
/// one.
pub(crate) fn name_ports(mut exit: crate::Exit, ports: &str) -> crate::Exit {
    if exit.code == crate::exit::REFUSED && exit.message.contains("another config hash") {
        exit.message += &format!("; this instance's ports in order: {ports}");
    }
    exit
}

/// The names of `inputs` and `outputs`, in order.
pub(crate) fn port_names(inputs: &[Booked], outputs: &[Booked]) -> String {
    let names = |ports: &[Booked]| {
        let names: Vec<&str> = ports.iter().map(|p| p.name.as_str()).collect();
        names.join(", ")
    };
    format!("inputs [{}], outputs [{}]", names(inputs), names(outputs))
}

/// The extensions `F` registers in `describe`, in registration order.
pub fn extensions<F: Component>() -> Vec<Extension> {
    let mut d = Describe::default();
    F::describe(&mut d);
    d.extensions().to_vec()
}

/// The UI `F` declares in `describe`, with its policy.
pub fn ui<F: Component>() -> Option<(Ui, Option<String>)> {
    let mut d = Describe::default();
    F::describe(&mut d);
    let (ui, csp) = d.declared_ui()?;
    Some((ui.clone(), csp.map(str::to_owned)))
}

/// The descriptor of `F` in its canonical bytes.
pub fn descriptor_bytes<F: Component>() -> Result<(Value, Vec<u8>), Exit> {
    let d = descriptor::<F>().map_err(|e| Exit::error(format!("describe: {e}")))?;
    let bytes = jcs::to_vec(&d).map_err(|e| Exit::error(format!("describe: {e}")))?;
    Ok((d, bytes))
}

/// Runs the start checks of an instance. `var` reads the environment and
/// `read` a file.
pub fn check<F: Component>(
    var: impl Fn(&str) -> Option<String>,
    read: impl Fn(&Path) -> std::io::Result<Vec<u8>>,
) -> Result<Booking<F>, Exit> {
    let need = |name: &str| var(name).ok_or_else(|| Exit::refused(format!("{name} is not set")));
    // A descriptor this binary cannot build matches no chart's digest.
    let (descriptor, bytes) = descriptor_bytes::<F>().map_err(|e| Exit::refused(e.message))?;
    let digest = sha256(&bytes);
    let chart = need("MFDK_DESCRIPTOR_DIGEST")?;
    if chart != digest {
        return Err(Exit::refused(format!(
            "this binary's descriptor is {digest}, the chart's MFDK_DESCRIPTOR_DIGEST {chart}"
        )));
    }
    let contract = need("MFDK_CHART_CONTRACT")?;
    if contract != CONTRACT {
        return Err(Exit::refused(format!(
            "MFDK_CHART_CONTRACT {contract}, this binary is MFDK {CONTRACT}"
        )));
    }
    let path = |name: &str, default: &str| PathBuf::from(var(name).unwrap_or(default.into()));
    let file = |p: &Path| read(p).map_err(|e| Exit::refused(format!("{}: {e}", p.display())));
    let lock = path("MFDK_LOCK", LOCK);
    let pins = locked::<F>(&lock, &file(&lock)?, &bytes)?;
    let component = &descriptor["components"][0];
    let mode_var = need("MFDK_MODE")?;
    let config_dir = path("MFDK_CONFIG", CONFIG_DIR);
    let json = |name: &str| -> Result<Value, Exit> {
        let p = config_dir.join(name);
        serde_json::from_slice(&file(&p)?)
            .map_err(|e| Exit::refused(format!("{}: {e}", p.display())))
    };
    let mut values = json("parameters.json")?;
    let mut group = |name: &str| match &mut values {
        Value::Object(map) => map.remove(name).unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let redundancy = group(RESERVED_PARAMETER);
    let timing = timing::resolve(&descriptor, &group(timing::GROUP))
        .map_err(|e| Exit::refused(format!("parameters.json: {}: {e}", timing::GROUP)))?;
    let input_histogram = metrics::resolve(&descriptor, &group(metrics::GROUP))
        .map_err(|e| Exit::refused(format!("parameters.json: {}: {e}", metrics::GROUP)))?["inputLatenessHistogram"]
        == true;
    let selected = mode(&descriptor, &redundancy);
    let named = match selected {
        Mode::Singleton => "1",
        Mode::Lockstep => "n",
        Mode::TwoPlusWitness => "2w",
    };
    if mode_var != named {
        return Err(Exit::refused(format!(
            "MFDK_MODE {mode_var}: parameters.json selects {}, MFDK_MODE {named}",
            selected.name()
        )));
    }
    let config = codec::encode(&F::Config::ty(), &values)
        .map_err(|e| e.to_string())
        .and_then(|b| F::Config::decode(&b).map_err(|e| e.to_string()))
        .map_err(|e| Exit::refused(format!("parameters.json: {e}")))?;
    // Every parameter the instance leaves out at its default.
    let values = config.to_value();
    let (ins, outs) = ports(&json("io.json")?)?;
    let in_ports: Vec<&str> = ins.iter().map(|(p, ..)| p.as_str()).collect();
    let out_ports: Vec<&str> = outs.iter().map(|(p, ..)| p.as_str()).collect();
    let families = resolve(&descriptor, &values, &in_ports, &out_ports)
        .map_err(|e| Exit::refused(format!("io.json: {e}")))?;
    let inputs = configured_ports("input", &component["inputs"], &ins, &families.inputs)?;
    let outputs = configured_ports("output", &component["outputs"], &outs, &families.outputs)?;
    let hash = config_hash(&descriptor, &values, &redundancy, &timing, &families);
    let replica = match selected {
        Mode::Singleton => None,
        _ if timing["aheadMs"].as_u64().is_some_and(|ms| ms > 0) => {
            return Err(Exit::refused(
                "timing.aheadMs: a replicated set writes no earlier than the clock in this version",
            ));
        }
        _ => Some(replica(
            &var,
            &descriptor,
            selected == Mode::TwoPlusWitness,
            &hash,
            identity(&descriptor, &values, &pins)?,
        )?),
    };
    let plan = F::plan(&config, &InputFlows::new(families.clone()))
        .map_err(|r| Exit::refused(format!("plan refuses the configuration: {}", r.reason)))?;
    check_plan::<F>(&plan)
        .map_err(|e| Exit::refused(format!("invalid input capabilities: {e}")))?;
    Ok(Booking {
        descriptor,
        config,
        values,
        timing,
        input_histogram,
        inputs,
        outputs,
        members: families,
        plan,
        domain: path("MFDK_MXL_DOMAIN", MXL_DOMAIN),
        replica,
        config_hash: mfdk_api::digest(&hash).expect("config_hash renders a sha256 digest"),
        pins,
    })
}

/// The extension pins of `lock`, the bytes of the lock at `path`. Refuses,
/// exit 78, a lock that is not the lock of the descriptor whose bytes are
/// `bytes`, that does not pin an extension at the version the binary
/// links, or that pins one it links no version of.
pub fn locked<F: Component>(
    path: &Path,
    lock: &[u8],
    bytes: &[u8],
) -> Result<BTreeMap<String, ExtensionPin>, Exit> {
    let pins = check_lock(lock, bytes).map_err(|_| {
        Exit::refused(format!(
            "{} is not the lock of this binary's descriptor",
            path.display()
        ))
    })?;
    let linked = extensions::<F>();
    for e in &linked {
        let (Some(version), pin) = (e.version_of(), pins.get(e.name())) else {
            continue;
        };
        if pin.map(|p| p.version.as_str()) != Some(version) {
            return Err(Exit::refused(format!(
                "{}: extension {} is not pinned at {version}, the version this binary links",
                path.display(),
                e.name()
            )));
        }
    }
    let versioned = |name: &String| {
        linked
            .iter()
            .any(|e| e.name() == name && e.version_of().is_some())
    };
    if let Some(name) = pins.keys().find(|name| !versioned(name)) {
        return Err(Exit::refused(format!(
            "{}: pins extension {name}, which this binary links no version of",
            path.display()
        )));
    }
    Ok(pins)
}

/// The replica of a redundant instance: the engine count `MFDK_ENGINES`
/// the profile of `descriptor` allows, two with a `witness`, and the slot
/// `MFDK_POD_NAME` names, `<MFDK_STATEFULSET>-<slot>`, below it, so the
/// instance gives the member flows it writes. `hash` is the config hash.
fn replica(
    var: impl Fn(&str) -> Option<String>,
    descriptor: &Value,
    witness: bool,
    hash: &str,
    (key, versions): ([u8; 32], Versions),
) -> Result<Replica, Exit> {
    let need = |name: &str| var(name).ok_or_else(|| Exit::refused(format!("{name} is not set")));
    let engines = need("MFDK_ENGINES")?;
    let replicas = &descriptor["components"][0]["replicas"];
    let range = |k: &str| replicas[k].as_u64().unwrap_or(0);
    let engines = engines
        .parse::<u32>()
        .ok()
        .filter(|&n| match witness {
            true => n == 2,
            false => n % 2 == 1 && (range("min")..=range("max")).contains(&u64::from(n)),
        })
        .ok_or_else(|| {
            Exit::refused(format!(
                "MFDK_ENGINES {engines}: {} engines",
                match witness {
                    true => "2 + W runs 2".to_owned(),
                    false => format!(
                        "lockstep runs an odd count from {} to {}",
                        range("min"),
                        range("max")
                    ),
                }
            ))
        })?;
    let (pod, set) = (need("MFDK_POD_NAME")?, need("MFDK_STATEFULSET")?);
    let slot = pod
        .strip_prefix(&set)
        .and_then(|s| s.strip_prefix('-'))
        .and_then(|k| k.parse::<u32>().ok())
        .filter(|&k| k < engines)
        .ok_or_else(|| {
            Exit::refused(format!(
                "MFDK_POD_NAME {pod}: not a slot of the {engines} engines of {set}, \
                 so the instance gives it no member flows"
            ))
        })?;
    Ok(Replica {
        witness,
        engines,
        slot,
        config_hash: mfdk_api::digest(hash).expect("config_hash renders a sha256 digest"),
        key,
        versions,
    })
}

/// The compatibility key an engine of `descriptor` computes under at the
/// instance's `values`, and its versions: the core's, the function's
/// compute version and the state's derivation version. The CPU baseline
/// is the descriptor's raised one for the binary's arch, else the arch's.
/// `pins` are the lock's extension pins; a content-affecting extension
/// the lock does not pin is refused, exit 78.
pub fn identity(
    descriptor: &Value,
    values: &Value,
    pins: &BTreeMap<String, ExtensionPin>,
) -> Result<([u8; 32], Versions), Exit> {
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "amd64"
    };
    let core = Core {
        content_version: CONTENT_VERSION,
        nmos_projection_version: NMOS_PROJECTION_VERSION,
        admission_bounds: mfdk_replica::admission::bounds(),
        target_triple: env!("MFDK_TARGET").into(),
        cpu_baseline: descriptor["cpuBaseline"][arch]["baseline"]
            .as_str()
            .unwrap_or(mfdk_rt::preflight::BASELINE)
            .into(),
        extensions: pins.clone(),
    };
    let key = compatibility_key(descriptor, values, &core)
        .map_err(|e| Exit::refused(format!("compatibility key: {e}")))?;
    let version = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok()).unwrap_or(0);
    let versions = Versions {
        content: CONTENT_VERSION,
        compute: version(&descriptor["function"]["computeVersion"]),
        derivation: version(&descriptor["components"][0]["state"]["version"]),
    };
    let key = mfdk_api::digest(&key).expect("compatibility_key renders a sha256 digest");
    Ok((key, versions))
}

/// The configured ports of one direction, from `declared`, the descriptor's
/// ports of it, and the port names and flow ids of io.json, which
/// `members` resolved into families: each literal port configured once, each
/// member once.
fn configured_ports(
    direction: &str,
    declared: &Value,
    configured: &[Entry],
    members: &Members,
) -> Result<Vec<Booked>, Exit> {
    let once = |name: &str| {
        let ids: Vec<&Entry> = configured.iter().filter(|(p, ..)| p == name).collect();
        match ids[..] {
            [(_, id, texts)] => Ok((id.clone(), texts.clone())),
            _ => Err(Exit::refused(format!(
                "io.json configures {direction} {name} {} times, not once",
                ids.len()
            ))),
        }
    };
    let mut ports = Vec::new();
    for (entry, port) in declared.as_array().into_iter().flatten().enumerate() {
        let name = port["name"].as_str().unwrap_or_default();
        let names = match port.get("namePattern") {
            None => vec![name.to_owned()],
            Some(_) => members.get(name).cloned().unwrap_or_default(),
        };
        for name in names {
            let (id, texts) = once(&name)?;
            ports.push(Booked {
                name,
                id,
                entry,
                texts,
            });
        }
    }
    Ok(ports)
}

/// The input and the output ports with their flow ids of an `io.json`:
/// `[{"direction": "Input" | "Output", "port", "type": "MxlFlow", "id"}]`,
/// an output with an optional `label` and `groupHint`.
fn ports(io: &Value) -> Result<(Vec<Entry>, Vec<Entry>), Exit> {
    let Some(entries) = io.as_array() else {
        return Err(Exit::refused("io.json is not a list"));
    };
    let (mut ins, mut outs) = (Vec::new(), Vec::new());
    for entry in entries {
        let field = |k: &str| entry[k].as_str().map(str::to_owned);
        let texts = Texts {
            label: field("label"),
            group_hint: field("groupHint"),
        };
        for key in ["label", "groupHint"] {
            let text = entry[key].as_str().is_some_and(|t| !t.trim().is_empty());
            if !entry[key].is_null() && (entry["direction"] != "Output" || !text) {
                return Err(Exit::refused(format!(
                    "io.json: {key} of entry {entry} is a text of an output, not empty"
                )));
            }
        }
        match (
            field("direction"),
            field("port"),
            field("type"),
            field("id"),
        ) {
            (Some(d), Some(port), Some(t), Some(id)) if t == "MxlFlow" && d == "Input" => {
                ins.push((port, id, texts))
            }
            (Some(d), Some(port), Some(t), Some(id)) if t == "MxlFlow" && d == "Output" => {
                outs.push((port, id, texts))
            }
            _ => {
                return Err(Exit::refused(format!(
                    "io.json: entry {entry} is not an MXL port"
                )));
            }
        }
    }
    Ok((ins, outs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // A release that swaps two literal inputs would read the entries of
    // each for the other: what the release before bound is refused, and the
    // reason names the ports in this release's order.
    #[test]
    fn a_release_that_swaps_two_inputs_is_refused_by_name() {
        let release = |inputs: [&str; 2]| {
            let ports = inputs.map(|name| json!({"name": name}));
            let descriptor = json!({"components": [{"inputs": ports}]});
            let ids = ["main", "aux"].map(|p| (p.to_owned(), format!("id-{p}"), Texts::default()));
            let (none, no) = (Families::default(), json!({}));
            let configured =
                configured_ports("input", &ports.to_vec().into(), &ids, &none.inputs).unwrap();
            let hash = config_hash(&descriptor, &no, &no, &Value::Null, &none);
            let hash = mfdk_api::digest(&hash).unwrap();
            (hash, port_names(&configured, &[]))
        };
        let dir = tempfile::tempdir().unwrap();
        let bind = |(hash, ports): (_, String)| {
            crate::single::bind(dir.path(), &hash).map_err(|e| name_ports(e, &ports))
        };
        bind(release(["main", "aux"])).unwrap();
        bind(release(["main", "aux"])).unwrap();
        let e = bind(release(["aux", "main"])).unwrap_err();
        assert_eq!(e.code, crate::exit::REFUSED);
        let ports = "ports in order: inputs [aux, main], outputs []";
        assert!(e.message.ends_with(ports), "{}", e.message);
    }

    // An engine computes under the key of its descriptor, its instance's key
    // values and this core, and reports the versions it is built under. A
    // key value moves the key and a roll value keeps it. A content-affecting
    // extension enters the key by its pin, so another version or another
    // commit at one version moves it, and one the lock does not pin is
    // refused. A content-neutral extension's pin leaves the key alone.
    #[test]
    fn an_engine_computes_under_its_compatibility_key() {
        let descriptor = json!({
            "function": {"name": "gain", "computeVersion": 2},
            "parameters": {
                "gain": {"change": "key", "default": 0},
                "label": {"change": "roll", "default": ""},
            },
            "components": [{"state": {"version": 3, "maxBytes": 64}}],
        });
        let none = BTreeMap::new();
        let (key, versions) = identity(&descriptor, &json!({}), &none).unwrap();
        assert_eq!(
            versions,
            Versions {
                content: CONTENT_VERSION,
                compute: 2,
                derivation: 3,
            }
        );
        assert_ne!(key, [0; 32]);
        let rolled = identity(&descriptor, &json!({"label": "studio"}), &none).unwrap();
        assert_eq!(rolled.0, key);
        let keyed = identity(&descriptor, &json!({"gain": 1}), &none).unwrap();
        assert_ne!(keyed.0, key);
        let mut extended = descriptor.clone();
        extended["extensions"] = json!([{"name": "dsp"}]);
        let e = identity(&extended, &json!({}), &none).unwrap_err();
        assert_eq!(e.code, crate::exit::REFUSED);
        let pin = |version: &str, digest: Option<&str>| ExtensionPin {
            version: version.into(),
            digest: digest.map(str::to_owned),
        };
        let pinned = |version: &str, digest: Option<&str>| {
            let pins = BTreeMap::from([("dsp".to_owned(), pin(version, digest))]);
            identity(&extended, &json!({}), &pins).unwrap().0
        };
        assert_ne!(pinned("1.0.0", None), key);
        assert_ne!(pinned("1.0.1", None), pinned("1.0.0", None));
        assert_ne!(
            pinned("1.0.0", Some("git:c0ffee11")),
            pinned("1.0.0", Some("git:c0ffee22"))
        );
        let mut probed = extended.clone();
        probed["extensions"] =
            json!([{"name": "dsp"}, {"name": "probe", "contentAffecting": false}]);
        let with_probe = |probe: &str| {
            let pins = BTreeMap::from([
                ("dsp".to_owned(), pin("1.0.0", None)),
                ("probe".to_owned(), pin(probe, None)),
            ]);
            identity(&probed, &json!({}), &pins).unwrap().0
        };
        assert_eq!(with_probe("1"), with_probe("2"));
    }
}
