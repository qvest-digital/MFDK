//! `values.yaml` and its closed schema, from the descriptor.
//!
//! The values under `mfdk` come from the descriptor and the schema pins
//! each to its generated value, but for the class's replica count and the
//! booking's io. Every other key is a booking or cluster value with its
//! default.

use crate::{CONTRACT, Error};
use mfdk_describe::describe::{Mode, Profile};
use mfdk_describe::vocab::{self, Type};
use mfdk_describe::{metrics, timing};
use serde_json::{Map, Value, json};

const MIB: u64 = 1 << 20;
/// The MFDK's own part of a snapshot, beside the function's state.
const MFDK_STATE: u64 = MIB;
/// The log's share of an engine's store.
const LOG_SHARE: u64 = 8 * MIB;
/// The history MXL keeps readable behind a flow's head, in ms.
const HISTORY_MS: u64 = 200;
/// The size of a data or event grain.
const DATA_GRAIN: u64 = 4096;
/// The contact window w, the default clock guard g and the writer jitter
/// `J_w`, in ms, of an L2 output's skew budget `2 (D + w + 2g + J_w)`.
const CONTACT_WINDOW_MS: f64 = 8.0;
const CLOCK_GUARD_MS: f64 = 6.0;
const WRITER_JITTER_MS: f64 = 0.2;
/// The hold D, in ms, for audio and at most for video.
const HOLD_MS: f64 = 10.0;

fn err(msg: impl Into<String>) -> Error {
    Error(msg.into())
}

/// The profile a descriptor's `profile` entry was declared with.
pub(crate) fn profile(entry: &Value) -> Result<Profile, Error> {
    let offered = |m: &str| {
        entry["values"]
            .as_array()
            .is_some_and(|v| v.iter().any(|x| x == m))
    };
    let witness = entry["witness"] == true;
    let base = match (offered("singleton"), offered("lockstep"), witness) {
        (true, false, false) => Profile::singleton(),
        (false, true, false) => Profile::lockstep(),
        (false, true, true) => Profile::lockstep().witness(),
        (true, true, false) => Profile::per_booking(Mode::Lockstep),
        (true, false, true) => Profile::per_booking(Mode::TwoPlusWitness),
        (true, true, true) => Profile::per_booking(Mode::Lockstep).witness(),
        _ => return Err(err(format!("profile {entry} offers no mode"))),
    };
    let default = match entry["default"].as_str() {
        Some("singleton") => Mode::Singleton,
        Some("lockstep") => Mode::Lockstep,
        Some("2w") => Mode::TwoPlusWitness,
        _ => return Err(err(format!("profile {entry} has no default mode"))),
    };
    Ok(base.default(default))
}

/// `a * b`, refused where it overflows: a descriptor's counts come from
/// the top of a declared range.
fn mul(what: &str, a: u64, b: u64) -> Result<u64, Error> {
    a.checked_mul(b)
        .ok_or_else(|| err(format!("{what} overflows 64 bits: {a} x {b}")))
}

fn mib(bytes: u64) -> u64 {
    bytes.div_ceil(MIB)
}

/// The largest value of a count of the descriptor: the literal, or the
/// top of the integer parameter's range, which a booking may set.
fn count(expr: &Value, parameters: &Value, types: &Map<String, Value>) -> Result<u64, Error> {
    let largest = match expr {
        Value::Number(n) => n.as_u64(),
        Value::Object(o) => match o.get("param").and_then(Value::as_str) {
            // A parameter entry is a field, read as a struct of one.
            Some(p) => {
                match vocab::from_vocabulary(&json!({"struct": {p: parameters[p]}}), types) {
                    Ok(Type::Struct { fields }) => match &fields[0].ty {
                        Type::Int { kind, range } => {
                            u64::try_from(*range.clone().unwrap_or_else(|| kind.bounds()).end())
                                .ok()
                        }
                        _ => None,
                    },
                    _ => None,
                }
            }
            None => None,
        },
        _ => None,
    };
    largest.ok_or_else(|| err(format!("{expr} is not a count")))
}

/// Every rate a booking can run the domain at, as (numerator,
/// denominator): the literal, or each of the rate parameter's allowed
/// rates. A rate parameter without them takes any rate, which no ring is
/// large enough for.
fn rates(domain: &Value, parameters: &Value) -> Result<Vec<(u64, u64)>, Error> {
    let r = &domain["rate"];
    let rate = |n: &Value, d: &Value| match (n.as_u64(), d.as_u64()) {
        (Some(n), Some(d)) if n > 0 && d > 0 => Ok((n, d)),
        _ => Err(err(format!("{r} is not a rate"))),
    };
    match r.get("param").and_then(Value::as_str) {
        None => Ok(vec![rate(&r["lit"][0], &r["lit"][1])?]),
        Some(p) => parameters[p]["rational"]["rates"]
            .as_array()
            .filter(|rates| !rates.is_empty())
            .ok_or_else(|| {
                err(format!(
                    "the rate parameter {p} declares no allowed rates, so the output rings \
                     and the skew budget have no rate to be sized at"
                ))
            })?
            .iter()
            .map(|v| rate(&v["numerator"], &v["denominator"]))
            .collect(),
    }
}

/// The bytes of an output's ring: the grains or samples of MXL's readable
/// history plus the one being written.
fn ring_bytes(
    out: &Value,
    component: &Value,
    parameters: &Value,
    types: &Map<String, Value>,
) -> Result<u64, Error> {
    let domain = &component["domains"][out["domain"].as_str().unwrap_or_default()];
    // The fastest rate holds the most grains or samples.
    let mut units = 0;
    for (n, d) in rates(domain, parameters)? {
        let history = mul("the history", HISTORY_MS, n)?.div_ceil(mul("the rate", 1000, d)?);
        units = units.max(history + 1);
    }
    let geometry = &out["geometry"];
    Ok(match out["kind"].as_str() {
        Some("audio") => mul(
            "the ring",
            mul(
                "the ring",
                units,
                count(&geometry["channels"], parameters, types)?,
            )?,
            4,
        )?,
        Some("video") => {
            let frame = match geometry["follow"].as_str() {
                Some(input) => {
                    let inputs = component["inputs"].as_array().into_iter().flatten();
                    let found = inputs.into_iter().find(|i| i["name"] == input);
                    match found.map(|i| &i["caps"]["frame"]) {
                        Some(frame) if frame.is_object() => frame.clone(),
                        _ => {
                            return Err(err(format!(
                                "the output {} follows the input {input}, whose caps give no \
                                 frame to size its ring by",
                                out["name"]
                            )));
                        }
                    }
                }
                None => geometry.clone(),
            };
            let width = count(&frame["width"], parameters, types)?;
            let height = count(&frame["height"], parameters, types)?;
            // A v210 line packs 48 pixels into 128 bytes; v210a adds a key
            // line of three 10-bit values a 32-bit word.
            let mut line = mul("a video line", width.div_ceil(48), 128)?;
            if out["format"] == "video/v210a" {
                line = line
                    .checked_add(mul("a key line", width.div_ceil(3), 4)?)
                    .ok_or_else(|| err("a video line overflows 64 bits"))?;
            }
            mul("the ring", mul("the ring", units, line)?, height)?
        }
        _ => mul("the ring", units, DATA_GRAIN)?,
    })
}

/// How the merged output of `out` chooses among members, and the skew
/// budget an L2 output needs beyond the default.
fn merge(
    out: &Value,
    component: &Value,
    parameters: &Value,
    guard_ms: f64,
    ring_bytes: u64,
) -> Result<Value, Error> {
    let kind = out["kind"].as_str().unwrap_or_default();
    let l3 = out["identity"] == "L3";
    let mut entry = json!({"name": out["name"], "ringBytes": ring_bytes});
    if let Some(pattern) = out["namePattern"].as_str() {
        entry["pattern"] = pattern.into();
    }
    if l3 && kind != "audio" {
        entry["preference"] = "FirstArrival".into();
        return Ok(entry);
    }
    entry["preference"] = "Ordered".into();
    if !l3 {
        let domain = &component["domains"][out["domain"].as_str().unwrap_or_default()];
        // The slowest rate holds a video grain longest.
        let mut hold: f64 = 0.0;
        for (n, d) in rates(domain, parameters)? {
            let tau_ms = 1000.0 * d as f64 / n as f64;
            hold = hold.max(if kind == "video" {
                HOLD_MS.min(tau_ms - CONTACT_WINDOW_MS)
            } else {
                HOLD_MS
            });
        }
        let budget = 2.0 * (hold + CONTACT_WINDOW_MS + 2.0 * guard_ms + WRITER_JITTER_MS);
        entry["skewBudget"] = format!("{:.1}ms", (budget * 10.0).ceil() / 10.0).into();
    }
    Ok(entry)
}

/// The description of each key the chart reads that does not depend on
/// the descriptor, by its dotted path in the schema.
const DESCRIPTIONS: &[(&str, &str)] = &[
    ("global", "Helm's global values; the chart reads none."),
    (
        "mfdk-chart",
        "The library chart's values as a subchart; the chart reads none.",
    ),
    (
        "mfdk.secrets",
        "The Secrets that supply the function's declared secrets.",
    ),
    ("mfdk.component", "The component the chart runs."),
    (
        "mfdk.rollGate",
        "At lockstep and 2w, an upgrade that changes a running set's pods first\nruns the Job <release>-<component>-mfdk-gate as a pre-upgrade hook, and\nfails when the Job fails.",
    ),
    (
        "mfdk.rollGate.skipOnce",
        "The chart version whose upgrade renders no roll gate Job.",
    ),
    ("config", "The function's parameters."),
    ("image", "The engine image."),
    ("imagePullSecrets", "The engine pods' image pull secrets."),
    ("nodeSelector", "The engine pods' node selector."),
    ("tolerations", "The engine pods' tolerations."),
    ("affinity", "The engine pods' affinity."),
    (
        "runtimeClassName",
        "The engines' RuntimeClass; never the witness's.",
    ),
    ("rt", "The engines' real-time set-up."),
    (
        "rt.mode",
        "capabilities or none; capabilities only with a hard-rt domain.",
    ),
    ("rt.smt", "Whether hard-rt cores have an SMT sibling."),
    ("resources", "The engine's resources."),
    (
        "resources.cpu",
        "The CPU request without hard-rt capabilities; empty, 1.",
    ),
    (
        "resources.memoryBaseMiB",
        "The engine's memory beside its rings, heap, signal state and a replica's store, in MiB.",
    ),
    ("startup", "The engines' startup probe."),
    (
        "startup.maxSeconds",
        "How long the startup probe waits, in seconds.",
    ),
    ("identity", "The pods' user and group."),
    ("identity.uid", "The pods' user id."),
    ("identity.gid", "The pods' group id."),
    (
        "mxl",
        "The MXL domain: from the CSI driver, or a volume source.",
    ),
    (
        "mxl.domainName",
        "The MXL domain's name; an output on another domain is refused.",
    ),
    ("mxl.csi", "The MXL domain from the CSI driver."),
    (
        "mxl.csi.enabled",
        "Whether the CSI driver provides the MXL domain.",
    ),
    (
        "mxl.volume",
        "The volume source of the MXL domain without the CSI driver.",
    ),
    (
        "mxl.memoryFsTypes",
        "The file system types, as statfs gives them in f_type, that the engine\ncounts as holding the MXL domain in memory beside tmpfs, ramfs and\nhugetlbfs.",
    ),
    ("ingress", "An HTTPRoute to the api port."),
    ("ingress.httproute", "The HTTPRoute."),
    (
        "ingress.httproute.enabled",
        "Whether the chart renders the HTTPRoute.",
    ),
    (
        "ingress.httproute.parentRefs",
        "The HTTPRoute's parentRefs.",
    ),
    (
        "ingress.hostname",
        "The route host; empty, <release>-<namespace><hostnameSuffix>.<clusterDomain>.",
    ),
    (
        "ingress.hostnameSuffix",
        "The suffix of the route host's first label, without hostname.",
    ),
    (
        "ingress.clusterDomain",
        "The domain of the route host, without hostname.",
    ),
    (
        "networkPolicy",
        "A NetworkPolicy and the namespaces each port admits.",
    ),
    (
        "networkPolicy.enabled",
        "Whether the chart renders the NetworkPolicy.",
    ),
    (
        "networkPolicy.apiFrom",
        "The namespaces the api port admits.",
    ),
    (
        "networkPolicy.opsFrom",
        "The namespaces the ops port admits.",
    ),
    (
        "networkPolicy.nmosFrom",
        "The namespaces the nmos port admits.",
    ),
    ("monitoring", "Monitoring objects."),
    (
        "monitoring.serviceMonitor",
        "ServiceMonitors on the ops port.",
    ),
    (
        "monitoring.serviceMonitor.enabled",
        "Whether the chart renders the ServiceMonitors.",
    ),
    (
        "monitoring.serviceMonitor.labels",
        "The labels of each ServiceMonitor.",
    ),
    (
        "monitoring.prometheusRule",
        "A PrometheusRule with MFDK's alert rules, which cover the series of\nevery instance: enable it on one instance only.",
    ),
    (
        "monitoring.prometheusRule.enabled",
        "Whether the chart renders the PrometheusRule.",
    ),
    (
        "monitoring.prometheusRule.labels",
        "The labels of the PrometheusRule.",
    ),
    (
        "monitoring.dashboard",
        "A ConfigMap with MFDK's Grafana dashboard, which selects an instance\nby namespace and release: enable it on one instance only.",
    ),
    (
        "monitoring.dashboard.enabled",
        "Whether the chart renders the dashboard ConfigMap.",
    ),
    (
        "monitoring.dashboard.labels",
        "The labels of the ConfigMap, such as the one a Grafana sidecar\nselects dashboards by.",
    ),
    ("auth", "Who may use the command API."),
    ("auth.mode", "oidc, token or off; empty, nobody."),
    (
        "auth.token",
        "With oidc, the instance token is an operator beside the issuer's tokens.",
    ),
    ("oidc", "The issuer and clients auth.mode oidc trusts."),
    ("oidc.issuer", "The issuer."),
    ("oidc.clientId", "This function's client."),
    (
        "oidc.clientSecret",
        "The client's secret, for browser sign-in.",
    ),
    ("oidc.scopes", "The scopes asked for at sign-in."),
    ("oidc.roleClaim", "The claim the roles come from."),
    ("oidc.roleMap", "The role of each value of roleClaim."),
    ("oidc.defaultRole", "The role of a token without one."),
    ("oidc.allowedClients", "Further clients."),
    ("oidc.aggregatorAudience", "The aggregators' audience."),
    ("oidc.audience", "An audience every other token holds."),
    (
        "oidc.trustBundle",
        "PEM CA certificates trusted beside the public roots.",
    ),
    ("witness", "The witness of 2w."),
    ("witness.nodeSelector", "The witness pod's node selector."),
    ("witness.tolerations", "The witness pod's tolerations."),
    ("witness.identity", "The witness's user and group."),
    ("witness.identity.uid", "The witness's user id."),
    ("witness.identity.gid", "The witness's group id."),
    ("witness.startup", "The witness's startup probe."),
    (
        "witness.startup.maxSeconds",
        "How long the witness's startup probe waits, in seconds.",
    ),
    ("witness.liveness", "The witness's liveness probe."),
    (
        "witness.liveness.maxSeconds",
        "How long the witness may not answer its liveness probe, in seconds.",
    ),
    ("nmos", "NMOS IS-04 settings."),
    (
        "nmos.registry",
        "Passed to the engines as MFDK_NMOS_REGISTRY.",
    ),
    (
        "nmos.clusterSeed",
        "Passed to the engines as MFDK_NMOS_SEED.",
    ),
    ("timing", "The timing keys."),
    (
        "metrics",
        "What the runtime exports beyond its fixed series.",
    ),
];

/// Sets the description of the key at the dotted `path`, where the schema
/// has that key.
fn describe(schema: &mut Map<String, Value>, path: &str, text: &str) {
    let mut at = schema;
    let mut keys = path.split('.').peekable();
    while let Some(k) = keys.next() {
        let Some(node) = at.get_mut(k).and_then(Value::as_object_mut) else {
            return;
        };
        if keys.peek().is_none() {
            node.insert("description".into(), text.into());
            return;
        }
        let Some(inner) = node.get_mut("properties").and_then(Value::as_object_mut) else {
            return;
        };
        at = inner;
    }
}

/// The values that select `mode` under the profile's mode keys: `enabled`
/// off for a singleton, `witness` on for 2w. A singleton ignores `witness`.
fn mode_keys(group: &Map<String, Value>, mode: Mode) -> String {
    let mut keys = Vec::new();
    if group.contains_key("enabled") {
        keys.push(format!("enabled: {}", mode != Mode::Singleton));
    }
    if group.contains_key("witness") && mode != Mode::Singleton {
        keys.push(format!("witness: {}", mode == Mode::TwoPlusWitness));
    }
    keys.join(", ")
}

fn counted(counts: &[u64]) -> String {
    counts
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn closed(properties: Map<String, Value>) -> Value {
    let required: Vec<&String> = properties.keys().collect();
    json!({"type": "object", "additionalProperties": false, "required": required, "properties": properties})
}

fn object(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(o) => o,
        _ => unreachable!("an object literal"),
    }
}

/// The values and their schema.
pub(crate) fn render(d: &Value, digest: &str, image: &str) -> Result<(Value, Value), Error> {
    let component = &d["components"][0];
    let parameters = &d["parameters"];
    let p = profile(&component["profile"])?;
    let modes = p.modes();
    let lockstep = modes.contains(&Mode::Lockstep);
    let witness = modes.contains(&Mode::TwoPlusWitness);
    let nmos = d["nmos"]["is04"] == true;
    let domains = component["domains"].as_object().into_iter().flatten();
    let hard_rt = domains
        .into_iter()
        .filter(|(_, v)| v["execution"] == "hard-rt")
        .count();
    let guard_ms = d["clock"]["guardMs"].as_f64().unwrap_or(CLOCK_GUARD_MS);

    let max_bytes = component["state"]["maxBytes"]
        .as_u64()
        .ok_or_else(|| err("the component declares no state bound"))?;
    let store_bound = max_bytes
        .checked_add(MFDK_STATE)
        .and_then(|b| b.checked_mul(2))
        .and_then(|b| b.checked_add(LOG_SHARE))
        .ok_or_else(|| {
            err(format!(
                "the state bound {max_bytes} overflows the store bound"
            ))
        })?;
    let types = d["types"].as_object().cloned().unwrap_or_default();
    let mut outputs = Vec::new();
    for out in component["outputs"].as_array().into_iter().flatten() {
        let ring = ring_bytes(out, component, parameters, &types)?;
        outputs.push(merge(out, component, parameters, guard_ms, ring)?);
    }
    let devices: Vec<Value> = component["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|dev| json!({"resource": dev["resource"], "count": dev["count"]}))
        .collect();

    // Pinned to the descriptor: the schema refuses another value.
    let mut fixed = object(json!({
        "chartContract": CONTRACT,
        "descriptorDigest": digest,
        "function": d["function"]["name"],
        "profile": {
            "singleton": modes.contains(&Mode::Singleton),
            "lockstep": lockstep,
            "witness": witness,
            "persistent": component["profile"]["persistent"],
        },
        "hardRtDomains": hard_rt,
        "nmos": nmos,
        "outputs": outputs,
        "devices": devices,
        "memory": {
            "heapMiB": mib(LOG_SHARE + max_bytes + MFDK_STATE),
            "storeMiB": mib(mul("the store", 2, store_bound)?),
        },
    }));
    // An engine of a redundant booking holds the live signal state, a core
    // in transfer and the replay's copy; a singleton holds the live one.
    if let Some(signal) = component["state"]["signalMaxBytes"].as_u64() {
        fixed["memory"]["signalMiB"] = mib(signal).into();
    }
    if let [only] = d["platforms"]["values"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let arch = only.as_str().and_then(|p| p.strip_prefix("linux/"));
        fixed.insert("arch".into(), arch.into());
    }
    let mut mfdk_schema: Map<String, Value> = fixed
        .iter()
        .map(|(k, v)| (k.clone(), json!({"const": v})))
        .collect();
    let mut mfdk = fixed;
    let mut component_values = object(json!({"name": component["name"]}));
    let mut component_schema = object(json!({"name": {"const": component["name"]}}));

    let io_item = closed(object(json!({
        "direction": {"enum": ["Input", "Output"]},
        "port": {"type": "string"},
        "type": {"enum": ["MxlFlow", "Stream"]},
        "id": {"type": "string"},
    })));
    let mut io_item = io_item;
    io_item["required"] = json!(["direction", "type", "id"]);
    io_item["properties"]["domain"] = json!({"type": "string"});
    io_item["properties"]["mediaType"] = json!({"type": "string"});
    mfdk.insert("io".into(), json!([]));
    mfdk_schema.insert("io".into(), json!({"type": "array", "items": io_item}));
    // The Secret each declared secret is read from; the render refuses
    // one left empty.
    let secrets: Map<String, Value> = (d["secrets"].as_array().into_iter().flatten())
        .filter_map(|s| s["name"].as_str())
        .map(|name| (name.to_owned(), json!("")))
        .collect();
    if !secrets.is_empty() {
        let names = secrets.keys().map(|name| {
            (
                name.clone(),
                json!({
                    "type": "string",
                    "description": format!("The name of the Secret that supplies {name}. Required.")
                }),
            )
        });
        mfdk_schema.insert("secrets".into(), closed(names.collect()));
        mfdk.insert("secrets".into(), secrets.into());
    }
    // The chart version whose upgrade renders no roll gate Job.
    mfdk.insert("rollGate".into(), json!({"skipOnce": ""}));
    mfdk_schema.insert(
        "rollGate".into(),
        closed(object(json!({"skipOnce": {"type": "string"}}))),
    );

    let mut replica_counts = vec![json!(0), json!(1)];
    let mut counts = Vec::new();
    if lockstep {
        let r = &component["replicas"];
        let (lo, hi) = (
            r["min"].as_u64().unwrap_or(3),
            r["max"].as_u64().unwrap_or(7),
        );
        let n: Vec<u64> = [3, 5, 7]
            .into_iter()
            .filter(|n| (lo..=hi).contains(n))
            .collect();
        component_values.insert("replicas".into(), r["default"].clone());
        component_schema.insert("replicas".into(), json!({"enum": n}));
        if modes == [Mode::Lockstep] {
            replica_counts.extend(n.iter().copied().map(Value::from));
        }
        counts = n;
    }
    mfdk.insert("component".into(), Value::Object(component_values));
    mfdk_schema.insert("component".into(), closed(component_schema));

    let params = vocab::from_vocabulary(&json!({"struct": parameters}), &types)
        .map_err(|e| err(format!("parameters: {e}")))?;
    let config_schema = params
        .json_schema()
        .map_err(|e| err(format!("parameters: {e}")))?;
    let mut values = defaults(mfdk, parameters, image, &component["rt"]["mode"]);
    let string_map = json!({"type": "object", "additionalProperties": {"type": "string"}});
    let list = json!({"type": "array"});
    let names = json!({"type": "array", "items": {"type": "string"}});
    let identity = closed(object(json!({
        "uid": {"type": "integer", "minimum": 1},
        "gid": {"type": "integer", "minimum": 1},
    })));
    let mut schema = object(json!({
        "global": {"type": "object"},
        "mfdk-chart": {"type": "object"},
        "mfdk": closed(mfdk_schema),
        "config": config_schema,
        "replicaCount": {"enum": replica_counts},
        "image": {"type": "string", "minLength": 1},
        "imagePullSecrets": {"type": "array", "items": closed(object(json!({"name": {"type": "string"}})))},
        "nodeSelector": string_map,
        "tolerations": list,
        "affinity": {"type": "object"},
        "runtimeClassName": {"type": "string"},
        "rt": closed(object(json!({
            "mode": {"enum": if hard_rt > 0 { json!(["capabilities", "none"]) } else { json!(["none"]) }},
            "smt": {"type": "boolean"},
        }))),
        "resources": closed(object(json!({
            "cpu": {"type": "string"},
            "memoryBaseMiB": {"type": "integer", "minimum": 1},
        }))),
        "startup": closed(object(json!({"maxSeconds": {"type": "integer", "minimum": 2}}))),
        "identity": identity.clone(),
        "mxl": closed(object(json!({
            "domainName": {"type": "string"},
            "csi": closed(object(json!({"enabled": {"type": "boolean"}}))),
            "volume": {"type": "object"},
            "memoryFsTypes": {
                "type": "array",
                "items": {"type": "integer", "minimum": 1, "maximum": 4_294_967_295u64},
            },
        }))),
        "ingress": closed(object(json!({
            "httproute": closed(object(json!({"enabled": {"type": "boolean"}, "parentRefs": list}))),
            "hostname": {"type": "string"},
            "hostnameSuffix": {"type": "string"},
            "clusterDomain": {"type": "string"},
        }))),
        "networkPolicy": closed(object(json!({
            "enabled": {"type": "boolean"},
            "apiFrom": names,
            "opsFrom": names,
        }))),
        "monitoring": closed(object(json!({
            "serviceMonitor": closed(object(json!({"enabled": {"type": "boolean"}, "labels": string_map}))),
            "prometheusRule": closed(object(json!({"enabled": {"type": "boolean"}, "labels": string_map}))),
            "dashboard": closed(object(json!({"enabled": {"type": "boolean"}, "labels": string_map}))),
        }))),
        "auth": closed(object(json!({
            "mode": {"enum": ["", "oidc", "token", "off"]},
            "token": {"type": "boolean"},
        }))),
        "oidc": closed(object(json!({
            "issuer": {"type": "string"},
            "clientId": {"type": "string"},
            "clientSecret": {"type": "string"},
            "scopes": {"type": "string"},
            "roleClaim": {"type": "string"},
            "roleMap": string_map,
            "defaultRole": {"type": "string"},
            "allowedClients": names,
            "aggregatorAudience": {"type": "string"},
            "audience": {"type": "string"},
            "trustBundle": {"type": "string"},
        }))),
    }));
    // Helm adds `global` only when it is set.
    let mut required: Vec<String> = schema.keys().cloned().collect();
    required.retain(|k| k != "global" && k != crate::LIBRARY);

    if let Some(group) = p.redundancy() {
        values.insert(
            vocab::RESERVED_PARAMETER.into(),
            group.default.clone().expect("a default"),
        );
        let s = group.ty.json_schema().map_err(|e| err(e.to_string()))?;
        schema.insert(vocab::RESERVED_PARAMETER.into(), s);
        required.push(vocab::RESERVED_PARAMETER.into());
    }
    if let Some(group) = timing::group(d) {
        values.insert(
            timing::GROUP.into(),
            group.default.clone().expect("a default"),
        );
        let s = group.ty.json_schema().map_err(|e| err(e.to_string()))?;
        schema.insert(timing::GROUP.into(), s);
        required.push(timing::GROUP.into());
    }
    if let Some(group) = metrics::group(d) {
        values.insert(
            metrics::GROUP.into(),
            group.default.clone().expect("a default"),
        );
        let s = group.ty.json_schema().map_err(|e| err(e.to_string()))?;
        schema.insert(metrics::GROUP.into(), s);
        required.push(metrics::GROUP.into());
    }
    if witness {
        values.insert(
            "witness".into(),
            json!({
                "nodeSelector": {},
                "tolerations": [],
                "identity": {"uid": 65532, "gid": 65532},
                "startup": {"maxSeconds": 60},
                "liveness": {"maxSeconds": 30},
            }),
        );
        schema.insert(
            "witness".into(),
            closed(object(
                json!({
                    "nodeSelector": string_map,
                    "tolerations": list,
                    "identity": identity.clone(),
                    "startup": closed(object(json!({"maxSeconds": {"type": "integer", "minimum": 2}}))),
                    "liveness": closed(object(json!({"maxSeconds": {"type": "integer", "minimum": 10}}))),
                }),
            )),
        );
        required.push("witness".into());
    }
    if nmos {
        values.insert("nmos".into(), json!({"registry": "", "clusterSeed": ""}));
        schema.insert(
            "nmos".into(),
            closed(object(
                json!({"registry": {"type": "string"}, "clusterSeed": {"type": "string"}}),
            )),
        );
        required.push("nmos".into());
        values["networkPolicy"]["nmosFrom"] = json!([]);
        schema["networkPolicy"]["properties"]["nmosFrom"] = names;
        schema["networkPolicy"]["required"]
            .as_array_mut()
            .expect("required")
            .push("nmosFrom".into());
    }
    required.sort();
    // An MFDK key the profile does not offer is refused; any other key the
    // platform sets for its own charts is admitted and ignored.
    for key in [
        vocab::RESERVED_PARAMETER,
        timing::GROUP,
        metrics::GROUP,
        "witness",
        "nmos",
    ] {
        schema.entry(key).or_insert(Value::Bool(false));
    }
    let exceptions = if schema["mfdk"]["properties"].get("secrets").is_some() {
        "component.replicas, io, rollGate and secrets"
    } else {
        "component.replicas, io and rollGate"
    };
    describe(
        &mut schema,
        "mfdk",
        &format!(
            "What the library reads from the descriptor. The schema pins every key to\nits generated value but {exceptions}."
        ),
    );
    describe_properties(&mut schema, &p, &modes, &counts);
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "required": required,
        "properties": schema,
    });
    Ok((Value::Object(values), schema))
}

fn describe_properties(
    schema: &mut Map<String, Value>,
    p: &Profile,
    modes: &[Mode],
    counts: &[u64],
) {
    for (path, text) in DESCRIPTIONS {
        describe(schema, path, text);
    }
    for (side, what) in [("inputs", "input"), ("outputs", "output")] {
        let names: Vec<String> = schema
            .get(timing::GROUP)
            .and_then(|t| t["properties"][side]["properties"].as_object())
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        for name in names {
            let text = format!("The declared {what} or family {name}.");
            describe(schema, &format!("{}.{side}.{name}", timing::GROUP), &text);
        }
    }
    if let Some(group) = p.redundancy() {
        let group = group.default.unwrap_or_default();
        let group = group.as_object().cloned().unwrap_or_default();
        let each: Vec<String> = modes
            .iter()
            .map(|&m| format!("{}: {}", m.name(), mode_keys(&group, m)))
            .collect();
        let text = format!(
            "Selects the mode, {} by default:\n{}",
            p.default_mode().name(),
            each.join("\n")
        );
        describe(schema, vocab::RESERVED_PARAMETER, &text);
    }
    let parked = "0 parks the instance, 1 runs it";
    let text = if modes == [Mode::Lockstep] {
        format!(
            "0 parks the instance, mfdk.component.replicas ({}) runs that many\nengines, and 1 runs one engine of them.",
            counted(counts)
        )
    } else {
        format!("{parked}.")
    };
    describe(schema, "replicaCount", &text);
    describe(
        schema,
        "mfdk.component.replicas",
        &format!("The engine count of lockstep: {}.", counted(counts)),
    );
    describe(
        schema,
        "mfdk.io",
        "Binds the declared ports to flows: per port its direction, Input or\nOutput, its name as port, its type, MxlFlow or Stream, and the flow id,\nwith an optional domain and mediaType.",
    );
}

fn defaults(
    mfdk: Map<String, Value>,
    parameters: &Value,
    image: &str,
    rt_mode: &Value,
) -> Map<String, Value> {
    let config: Map<String, Value> = parameters
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), v["default"].clone()))
        .collect();

    object(json!({
        "mfdk": mfdk,
        "config": config,
        "replicaCount": 1,
        "image": image,
        "imagePullSecrets": [],
        "nodeSelector": {},
        "tolerations": [],
        "affinity": {},
        "runtimeClassName": "",
        "rt": {"mode": rt_mode, "smt": true},
        "resources": {"cpu": "", "memoryBaseMiB": 256},
        "startup": {"maxSeconds": 60},
        "identity": {"uid": 65532, "gid": 65532},
        "mxl": {"domainName": "", "csi": {"enabled": false}, "volume": {}, "memoryFsTypes": []},
        "ingress": {
            "httproute": {"enabled": false, "parentRefs": []},
            "hostname": "",
            "hostnameSuffix": "",
            "clusterDomain": "",
        },
        "networkPolicy": {"enabled": false, "apiFrom": [], "opsFrom": []},
        "monitoring": {
            "serviceMonitor": {"enabled": false, "labels": {}},
            "prometheusRule": {"enabled": false, "labels": {}},
            "dashboard": {"enabled": false, "labels": {}},
        },
        "auth": {"mode": "", "token": false},
        "oidc": {
            "issuer": "",
            "clientId": "",
            "clientSecret": "",
            "scopes": "openid",
            "roleClaim": "roles",
            "roleMap": {},
            "defaultRole": "none",
            "allowedClients": [],
            "aggregatorAudience": "",
            "audience": "",
            "trustBundle": "",
        },
    }))
}
