//! The checks a process runs before RT set-up, each refusing the start
//! with exit 78 and a message that names the cause.
//!
//! ```text
//! MFDK_DESCRIPTOR_DIGEST  the digest of the descriptor this binary links
//! MFDK_CHART_CONTRACT     the MFDK version this binary is built with
//! lock                    the lock of the descriptor this binary links
//! MFDK_MODE               a mode the descriptor's profile offers
//! parameters.json         the booking's config, decoded to Config
//! io.json                 every literal port booked once, every member of
//!                         a family once, every port declared
//! plan                    the function takes the booking and its members,
//!                         and gives caps to the inputs that take them so
//! ```

use std::path::{Path, PathBuf};

use mfdk_describe::codec;
use mfdk_describe::declare::{AsValue, Vocabulary};
use mfdk_describe::describe::{Component, InputFlows, Plan, check_plan};
use mfdk_describe::descriptor::{check_lock, descriptor, sha256};
use mfdk_describe::family::{Members, resolve};
use mfdk_describe::jcs;
use serde_json::Value;

use crate::exit::Exit;

/// The MFDK version a chart passes as `MFDK_CHART_CONTRACT`.
pub const CONTRACT: &str = env!("CARGO_PKG_VERSION");
/// Where the chart mounts the booking's `parameters.json` and `io.json`;
/// `MFDK_CONFIG` names another directory.
pub const CONFIG_DIR: &str = "/etc/mfdk/config";
/// Where the chart mounts the MXL domain; `MFDK_MXL_DOMAIN` names another.
pub const MXL_DOMAIN: &str = "/run/mxl";
/// Where the image holds the function's lock; `MFDK_LOCK` names another
/// file.
pub const LOCK: &str = "/opt/mfdk/share/mfdk/lock.json";
/// The mode keys the chart adds to the booking's config.
const MODE_KEYS: [&str; 1] = ["redundancy"];

/// What a process runs, once its start checks passed.
#[derive(Debug)]
pub struct Booking<F: Component> {
    pub descriptor: Value,
    pub config: F::Config,
    /// The booking's config as JSON, every parameter at its value.
    pub values: Value,
    /// The booked inputs, in the descriptor's order, a family's members
    /// ordered byte-wise.
    pub inputs: Vec<Booked>,
    /// The booked outputs, ordered as the inputs.
    pub outputs: Vec<Booked>,
    /// What `plan` gave the booking: the caps of the inputs declared
    /// `caps_from_plan`.
    pub plan: Plan,
    pub domain: PathBuf,
}

/// A booked port: a literal port, or a member of a family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Booked {
    /// The port name: the literal one, or the member's.
    pub name: String,
    /// The flow id io.json gives it.
    pub id: String,
    /// Its entry among the descriptor's ports of its direction: the
    /// literal port, or the family.
    pub entry: usize,
}

/// The descriptor of `F` in its canonical bytes.
pub fn descriptor_bytes<F: Component>() -> Result<(Value, Vec<u8>), Exit> {
    let d = descriptor::<F>().map_err(|e| Exit::error(format!("describe: {e}")))?;
    let bytes = jcs::to_vec(&d).map_err(|e| Exit::error(format!("describe: {e}")))?;
    Ok((d, bytes))
}

/// Runs the start checks of a singleton booking. `var` reads the
/// environment and `read` a file.
pub fn check<F: Component>(
    var: impl Fn(&str) -> Option<String>,
    read: impl Fn(&Path) -> std::io::Result<Vec<u8>>,
) -> Result<Booking<F>, Exit> {
    let need = |name: &str| var(name).ok_or_else(|| Exit::refused(format!("{name} is not set")));
    let (descriptor, bytes) = descriptor_bytes::<F>()?;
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
    if check_lock(&file(&lock)?, &bytes).is_err() {
        return Err(Exit::refused(format!(
            "{} is not the lock of this binary's descriptor",
            lock.display()
        )));
    }
    let component = &descriptor["components"][0];
    let mode = need("MFDK_MODE")?;
    let offered = component["profile"]["values"]
        .as_array()
        .is_some_and(|v| v.iter().any(|p| p == "singleton"));
    if mode != "1" || !offered {
        return Err(Exit::refused(format!(
            "mode {mode}: this runtime runs the singleton profile only, \
             and only where the descriptor offers it"
        )));
    }
    let config_dir = path("MFDK_CONFIG", CONFIG_DIR);
    let json = |name: &str| -> Result<Value, Exit> {
        let p = config_dir.join(name);
        serde_json::from_slice(&file(&p)?)
            .map_err(|e| Exit::refused(format!("{}: {e}", p.display())))
    };
    let mut values = json("parameters.json")?;
    if let Value::Object(map) = &mut values {
        MODE_KEYS.iter().for_each(|k| drop(map.remove(*k)));
    }
    let config = codec::encode(&F::Config::ty(), &values)
        .map_err(|e| e.to_string())
        .and_then(|b| F::Config::decode(&b).map_err(|e| e.to_string()))
        .map_err(|e| Exit::refused(format!("parameters.json: {e}")))?;
    // Every parameter the booking leaves out at its default.
    let values = config.to_value();
    let (ins, outs) = ports(&json("io.json")?)?;
    let in_ports: Vec<&str> = ins.iter().map(|(p, _)| p.as_str()).collect();
    let out_ports: Vec<&str> = outs.iter().map(|(p, _)| p.as_str()).collect();
    let families = resolve(&descriptor, &values, &in_ports, &out_ports)
        .map_err(|e| Exit::refused(format!("io.json: {e}")))?;
    let inputs = booked("input", &component["inputs"], &ins, &families.inputs)?;
    let outputs = booked("output", &component["outputs"], &outs, &families.outputs)?;
    let plan = F::plan(&config, &InputFlows::new(families))
        .map_err(|r| Exit::refused(format!("plan refuses the booking: {}", r.reason)))?;
    check_plan::<F>(&plan).map_err(|e| Exit::refused(format!("the booking's plan: {e}")))?;
    Ok(Booking {
        descriptor,
        config,
        values,
        inputs,
        outputs,
        plan,
        domain: path("MFDK_MXL_DOMAIN", MXL_DOMAIN),
    })
}

/// The booked ports of one direction, from `declared`, the descriptor's
/// ports of it, and the `booked` names and flow ids of io.json, which
/// `members` resolved into families: each literal port booked once, each
/// member once.
fn booked(
    direction: &str,
    declared: &Value,
    booked: &[(String, String)],
    members: &Members,
) -> Result<Vec<Booked>, Exit> {
    let once = |name: &str| {
        let ids: Vec<&String> = booked
            .iter()
            .filter(|(p, _)| p == name)
            .map(|(_, id)| id)
            .collect();
        match ids[..] {
            [id] => Ok(id.clone()),
            _ => Err(Exit::refused(format!(
                "io.json books {direction} {name} {} times, not once",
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
            ports.push(Booked {
                id: once(&name)?,
                name,
                entry,
            });
        }
    }
    Ok(ports)
}

/// The input and the output ports with their flow ids of an `io.json`:
/// `[{"direction": "Input" | "Output", "port", "type": "MxlFlow", "id"}]`.
#[allow(clippy::type_complexity)]
fn ports(io: &Value) -> Result<(Vec<(String, String)>, Vec<(String, String)>), Exit> {
    let Some(entries) = io.as_array() else {
        return Err(Exit::refused("io.json is not a list"));
    };
    let (mut ins, mut outs) = (Vec::new(), Vec::new());
    for entry in entries {
        let field = |k: &str| entry[k].as_str().map(str::to_owned);
        match (
            field("direction"),
            field("port"),
            field("type"),
            field("id"),
        ) {
            (Some(d), Some(port), Some(t), Some(id)) if t == "MxlFlow" && d == "Input" => {
                ins.push((port, id))
            }
            (Some(d), Some(port), Some(t), Some(id)) if t == "MxlFlow" && d == "Output" => {
                outs.push((port, id))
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
