//! The checks a process runs before RT set-up, each refusing the start
//! with exit 78 and a message that names the cause.
//!
//! ```text
//! MFDK_DESCRIPTOR_DIGEST  the digest of the descriptor this binary links
//! MFDK_CHART_CONTRACT     the MFDK version this binary is built with
//! lock                    the lock of the descriptor this binary links
//! MFDK_MODE               a mode the descriptor's profile offers
//! parameters.json         the booking's config, decoded to Config
//! io.json                 every output booked once, every port declared
//! plan                    the function takes the booking
//! ```

use std::path::{Path, PathBuf};

use mfdk_describe::codec;
use mfdk_describe::declare::{AsValue, Vocabulary};
use mfdk_describe::describe::{Component, InputFlows};
use mfdk_describe::descriptor::{check_lock, descriptor, sha256};
use mfdk_describe::family::resolve;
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
    /// Each declared output's name and the flow id the booking gives it,
    /// in the descriptor's order.
    pub outputs: Vec<(String, String)>,
    pub domain: PathBuf,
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
    let in_ports: Vec<&str> = ins.iter().map(String::as_str).collect();
    let out_ports: Vec<&str> = outs.iter().map(|(p, _)| p.as_str()).collect();
    let families = resolve(&descriptor, &values, &in_ports, &out_ports)
        .map_err(|e| Exit::refused(format!("io.json: {e}")))?;
    if !ins.is_empty() || !families.outputs.is_empty() {
        return Err(Exit::refused(
            "io.json books an input or an output family, which this runtime does not run yet",
        ));
    }
    let mut outputs = Vec::new();
    for port in component["outputs"].as_array().into_iter().flatten() {
        let name = port["name"].as_str().unwrap_or_default();
        let booked = outs.iter().filter(|(p, _)| p == name).collect::<Vec<_>>();
        let [(_, id)] = booked[..] else {
            return Err(Exit::refused(format!(
                "io.json books output {name} {} times, not once",
                booked.len()
            )));
        };
        outputs.push((name.to_owned(), id.clone()));
    }
    F::plan(&config, &InputFlows::new(families))
        .map_err(|r| Exit::refused(format!("plan refuses the booking: {}", r.reason)))?;
    Ok(Booking {
        descriptor,
        config,
        values,
        outputs,
        domain: path("MFDK_MXL_DOMAIN", MXL_DOMAIN),
    })
}

/// The input port names and the output ports with their flow ids of an
/// `io.json`: `[{"direction": "Input" | "Output", "port", "type":
/// "MxlFlow", "id"}]`.
#[allow(clippy::type_complexity)]
fn ports(io: &Value) -> Result<(Vec<String>, Vec<(String, String)>), Exit> {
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
            (Some(d), Some(port), Some(t), _) if d == "Input" && t == "MxlFlow" => ins.push(port),
            (Some(d), Some(port), Some(t), Some(id)) if d == "Output" && t == "MxlFlow" => {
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
