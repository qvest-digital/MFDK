//! The OpenAPI 3.1 document of the API, built from the descriptor.
//!
//! Each command of the component is one operation, `POST
//! /api/v1/commands/<name>` with `operationId` the name, whose request
//! body schema carries the command's closed argument schema and whose
//! `x-mfdk-*` extensions carry its declaration. The server checks every
//! request body against the schema of its operation in this document.

use mfdk_describe::vocab::from_vocabulary;
use serde_json::{Map, Value, json};

use crate::activation::{self, TIME_PATTERN};
use crate::problem::REGISTRY;

/// The record statuses.
pub const STATUSES: &[&str] = &[
    "scheduled",
    "applied",
    "unchanged",
    "failed",
    "cancelled",
    "expired",
    "voided",
];

/// How a [`Cursor`](crate::Cursor) is written.
pub(crate) const CURSOR_PATTERN: &str = "^[0-9a-f]{48}$";

/// How a node id is written: in decimal and as a string, since a JSON
/// reader that takes numbers as doubles rounds one above 2^53.
pub(crate) const NODE_PATTERN: &str = "^[0-9]{1,20}$";

/// The problems every read can answer with.
const READ: [&str; 2] = ["unauthenticated", "forbidden"];

/// The request body schema of a command whose descriptor entry is
/// `entry`, with the descriptor's named `types`.
pub fn request_schema(entry: &Value, types: &Map<String, Value>) -> Result<Value, String> {
    let args = from_vocabulary(&json!({"struct": entry["args"]}), types)?;
    let args = args.json_schema().map_err(|e| e.to_string())?;
    let declared = entry["timing"]["modes"].as_array().into_iter().flatten();
    let modes: Vec<&str> = declared
        .filter_map(|m| match m.as_str()? {
            "immediate" => Some("activate_immediate"),
            "absolute" => Some("activate_scheduled_absolute"),
            "relative" => Some("activate_scheduled_relative"),
            _ => None,
        })
        .collect();
    // A request without an activation is immediate.
    let mut required = vec!["args"];
    if !modes.contains(&"activate_immediate") {
        required.push("activation");
    }
    // A command declared `late: reject` is never stamped late.
    let late = match entry["timing"]["late"].as_str() {
        Some("reject") => json!(["reject"]),
        _ => json!(["earliest", "reject"]),
    };
    Ok(json!({
        "type": "object",
        "properties": {
            "args": args,
            "activation": activation::schema(&modes),
            "late": {"enum": late},
            "expires": {"type": "string", "pattern": TIME_PATTERN},
            "preempt": {"type": "boolean"},
        },
        "required": required,
        "additionalProperties": false,
    }))
}

/// The problem responses an operation answers with `codes`, by status.
fn problems(codes: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    for (code, status, _, _) in REGISTRY.iter().filter(|e| codes.contains(&e.0)) {
        let response = out.entry(status.to_string()).or_insert_with(|| {
            json!({
                "description": "",
                "content": {"application/problem+json": {"schema": {
                    "allOf": [{"$ref": "#/components/schemas/Problem"}],
                    "properties": {"code": {"enum": []}},
                }}},
            })
        });
        let schema = &mut response["content"]["application/problem+json"]["schema"];
        schema["properties"]["code"]["enum"]
            .as_array_mut()
            .expect("an enum")
            .push(json!(code));
        let description = response["description"].as_str().unwrap_or_default();
        let joined = if description.is_empty() {
            format!("`{code}`")
        } else {
            format!("{description}, `{code}`")
        };
        response["description"] = json!(joined);
    }
    out
}

fn record_response(description: &str) -> Value {
    json!({
        "description": description,
        "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Record"}}},
    })
}

fn json_response(description: &str) -> Value {
    json!({
        "description": description,
        "content": {"application/json": {"schema": {"type": "object"}}},
    })
}

/// The answer of `GET /api/v1/state`: the view, its cursor and the tick
/// boundary it was recorded at.
fn state(
    descriptor: &Value,
    component: &Value,
    types: &Map<String, Value>,
) -> Result<Value, String> {
    let read = |vocabulary: &Value, what: &str| {
        let ty = from_vocabulary(vocabulary, types).map_err(|e| format!("{what}: {e}"))?;
        ty.view_schema().map_err(|e| format!("{what}: {e}"))
    };
    let state = read(&component["state"]["type"], "state")?;
    let config: Map<String, Value> = (descriptor["parameters"].as_object().into_iter().flatten())
        .filter(|(_, p)| p["change"] != "roll")
        .map(|(name, p)| (name.clone(), p.clone()))
        .collect();
    let config = read(&json!({"struct": config}), "parameters")?;
    Ok(closed(json!({
        "cursor": {"type": "string", "pattern": CURSOR_PATTERN},
        "asOf": {"type": "string", "pattern": TIME_PATTERN},
        "view": closed(json!({
            "state": {"anyOf": [state, {"type": "null"}]},
            "config": config,
            "io": closed(json!({
                "inputs": {"type": "object", "additionalProperties": closed(json!({
                    "liveness": {"enum": ["live", "lost"]},
                    "fill": {"type": ["string", "null"]},
                }))},
                "outputs": {"type": "object", "additionalProperties": closed(json!({
                    "enabled": {"type": "boolean"},
                }))},
            })),
        })),
    })))
}

/// The schema of an object that holds every one of `properties` and no
/// other member.
pub(crate) fn closed(properties: Value) -> Value {
    let required: Vec<&String> = properties
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, _)| k)
        .collect();
    json!({
        "type": "object",
        "required": required,
        "properties": properties,
        "additionalProperties": false,
    })
}

fn idempotency_key() -> Value {
    json!({"name": "Idempotency-Key", "in": "header", "schema": {"type": "string", "maxLength": 256}})
}

/// The operation of the command `name` with descriptor entry `entry`.
fn command(name: &str, entry: &Value, schema: Value) -> Value {
    let mut responses = Map::new();
    responses.insert("200".into(), record_response("Applied or unchanged"));
    responses.insert(
        "202".into(),
        record_response("Scheduled, or not on air yet"),
    );
    responses.extend(problems(&[
        "malformed",
        "unauthenticated",
        "forbidden",
        "not_found",
        "command_unavailable",
        "too_large",
        "schema",
        "too_soon",
        "too_far_ahead",
        "expired",
        "idempotency_mismatch",
        "idempotency_expired",
        "refused_at_apply",
        "locked",
        "schedule_full",
        "too_many_in_flight",
        "not_applied",
    ]));
    let mut operation = json!({
        "operationId": name,
        "parameters": [
            idempotency_key(),
            {"name": "Prefer", "in": "header", "schema": {"const": "respond-async"}},
            {"name": "wait", "in": "query", "schema": {"const": "observed"}},
        ],
        "requestBody": {
            "required": true,
            "content": {"application/json": {"schema": schema}},
        },
        "responses": responses,
        "x-mfdk-digest": entry["digest"],
        "x-mfdk-keys": entry["keys"],
        "x-mfdk-effect": entry["effect"],
        "x-mfdk-timing": entry["timing"],
        "x-mfdk-lock": entry["lock"],
        "x-mfdk-role": entry["role"],
    });
    if let Some(description) = entry["description"].as_str() {
        operation["description"] = json!(description);
    }
    json!({"post": operation})
}

/// The document for the component `component` of `descriptor`, and the
/// request body schema of each command, by name, as the document holds
/// it.
pub fn document(
    descriptor: &Value,
    component: &Value,
) -> Result<(Value, Map<String, Value>), String> {
    let types = descriptor["types"].as_object().cloned().unwrap_or_default();
    let id = || json!({"name": "id", "in": "path", "required": true, "schema": {"type": "string", "pattern": "^[0-9a-f]{32}$"}});
    let mut paths = Map::new();
    let mut schemas = Map::new();
    for (name, entry) in component["commands"].as_object().into_iter().flatten() {
        let schema = request_schema(entry, &types).map_err(|e| format!("command {name}: {e}"))?;
        schemas.insert(name.clone(), schema.clone());
        paths.insert(
            format!("/api/v1/commands/{name}"),
            command(name, entry, schema),
        );
    }
    let read = |description: &str, codes: &[&str]| {
        let mut responses = Map::new();
        responses.insert("200".into(), json_response(description));
        responses.extend(problems(&[&READ, codes].concat()));
        json!({"get": {"responses": responses}})
    };
    let mut record = Map::new();
    record.insert("200".into(), record_response("The record"));
    record.extend(problems(&[&READ[..], &["malformed", "not_found"]].concat()));
    paths.insert(
        "/api/v1/commands/{id}".into(),
        json!({"get": {"parameters": [id()], "responses": record}}),
    );
    let mut cancel = Map::new();
    cancel.insert(
        "200".into(),
        record_response("The cancelled command's record"),
    );
    cancel.extend(problems(&[
        "malformed",
        "unauthenticated",
        "forbidden",
        "too_late",
        "idempotency_mismatch",
        "idempotency_expired",
        "too_many_in_flight",
        "not_applied",
    ]));
    paths.insert(
        "/api/v1/commands/{id}:cancel".into(),
        json!({"post": {"parameters": [id(), idempotency_key()], "responses": cancel}}),
    );
    let mut records = problems(&[&READ[..], &["malformed"]].concat());
    records.insert(
        "200".into(),
        json!({
            "description": "The records",
            "content": {"application/json": {"schema": {
                "type": "array",
                "items": {"$ref": "#/components/schemas/Record"},
            }}},
        }),
    );
    paths.insert(
        "/api/v1/commands".into(),
        json!({"get": {
            "parameters": [
                {"name": "status", "in": "query", "schema": {"enum": STATUSES}},
                {"name": "key", "in": "query", "schema": {"type": "string"}},
            ],
            "responses": records,
        }}),
    );
    let mut state = read(
        "The view, and the cursor it reflects",
        &["malformed", "not_applied"],
    );
    state["get"]["parameters"] = json!([
        {"name": "min_cursor", "in": "query", "schema": {"type": "string", "pattern": CURSOR_PATTERN}},
    ]);
    state["get"]["responses"]["200"]["content"]["application/json"]["schema"] =
        json!({"$ref": "#/components/schemas/State"});
    paths.insert("/api/v1/state".into(), state);
    let instant = json!({"type": "string", "pattern": TIME_PATTERN});
    let mut time = read("The clock and the floor", &[]);
    time["get"]["responses"]["200"]["content"]["application/json"]["schema"] =
        closed(json!({"tai": instant, "floor": instant}));
    paths.insert("/api/v1/time".into(), time);
    let node = json!({"type": "string", "pattern": NODE_PATTERN});
    let nodes = json!({"type": "array", "items": node});
    let mut replicas = read("The set and its leader", &[]);
    replicas["get"]["responses"]["200"]["content"]["application/json"]["schema"] = closed(json!({
        "replica": node,
        "leader": {"type": ["string", "null"], "pattern": NODE_PATTERN},
        "term": {"type": "integer", "minimum": 0},
        "voters": nodes,
        "learners": nodes,
        "applied": {"type": ["integer", "null"], "minimum": 0},
    }));
    paths.insert("/api/v1/replicas".into(), replicas);
    let mut described = read("The commands and the telemetry topics", &[]);
    let mut entry = closed(json!({
        "args": {"type": "object"},
        "schema": {"type": "object"},
        "digest": {"type": "string"},
        "keys": {"type": "array", "items": {"type": "string"}},
        "effect": {"enum": ["set", "step"]},
        "timing": closed(json!({
            "modes": {"type": "array", "items": {"enum": ["immediate", "absolute", "relative"]}},
            "maxAheadMs": {"type": "integer", "minimum": 0},
            "late": {"enum": ["earliest", "reject"]},
        })),
        "lock": {"enum": ["none", "scheduled"]},
        "role": {"enum": ["viewer", "operator", "admin"]},
    }));
    entry["properties"]["description"] = json!({"type": "string"});
    entry["properties"]["ui"] = json!({"type": "object"});
    described["get"]["responses"]["200"]["content"]["application/json"]["schema"] = closed(json!({
        "api": {"const": "mfdk-control/1"},
        "descriptor": {"type": "string"},
        "commands": {"type": "object", "additionalProperties": entry},
        "telemetry": {"type": "object", "additionalProperties": closed(json!({
            "type": {}, "maxHz": {"type": "integer", "minimum": 1},
        }))},
    }));
    paths.insert("/api/v1/describe".into(), described);
    paths.insert("/api/v1/openapi.json".into(), read("This document", &[]));
    paths.insert(
        "/api/v1/asyncapi.json".into(),
        read("The AsyncAPI document of the view stream", &[]),
    );
    let document = json!({
        "openapi": "3.1.0",
        "info": {
            "title": descriptor["function"]["name"],
            "version": "1",
        },
        "paths": paths,
        "components": {"schemas": {
            "State": self::state(descriptor, component, &types)?,
            "Problem": {
                "type": "object",
                "properties": {
                    "type": {"type": "string"},
                    "title": {"type": "string"},
                    "status": {"type": "integer"},
                    "code": {"type": "string"},
                    "retryable": {"type": "boolean"},
                    "detail": {"type": "string"},
                },
                "required": ["type", "title", "status", "code", "retryable"],
            },
            "Record": {
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "name": {"type": "string"},
                    "status": {"enum": STATUSES},
                    "activation": {
                        "type": "object",
                        "properties": {
                            "mode": {"type": "string"},
                            "requested_time": {"type": ["string", "null"]},
                            "activation_time": {"type": ["string", "null"]},
                        },
                    },
                    "late_by": {"type": "integer"},
                    "restamps": {"type": "integer"},
                    "reason": {"type": "string"},
                    "idem": {"type": "string"},
                    "revision": {"type": "integer"},
                    "cancellable_until": {"type": "string", "pattern": TIME_PATTERN},
                    "observed": {"type": "boolean"},
                },
                "required": ["id", "name", "status", "activation"],
            },
        }},
    });
    Ok((document, schemas))
}

/// The `describe` document: the API version, the descriptor digest
/// `digest`, each command's entry with its argument schema, and the
/// telemetry topics.
pub fn describe(
    component: &Value,
    digest: &str,
    schemas: &Map<String, Value>,
    telemetry: &Map<String, Value>,
) -> Value {
    let commands: Map<String, Value> = component["commands"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, entry)| {
            let mut entry = entry.clone();
            entry["schema"] = schemas[name]["properties"]["args"].clone();
            (name.clone(), entry)
        })
        .collect();
    json!({
        "api": "mfdk-control/1", "descriptor": digest, "commands": commands,
        "telemetry": telemetry,
    })
}
