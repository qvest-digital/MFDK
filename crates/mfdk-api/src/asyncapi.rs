//! The AsyncAPI 3.0 document of the view [`stream`](crate::stream), built
//! from the descriptor: one channel, a message for each `type` a client
//! or a replica sends, and the `ws` binding of its upgrade.

use mfdk_describe::telemetry::TelemetryType;
use serde_json::{Map, Value, json};

use crate::activation::TIME_PATTERN;
use crate::openapi::{CURSOR_PATTERN, NODE_PATTERN, closed};
use crate::stream::{TOPICS, VERSION};
use crate::telemetry::PREFIX;
use crate::{IN_FLIGHT, MAX_KEY};

/// The schema `closed` with the members `optional` it may hold too.
fn with(mut closed: Value, optional: Value) -> Value {
    for (name, schema) in optional.as_object().into_iter().flatten() {
        closed["properties"][name] = schema.clone();
    }
    closed
}

/// The message `kind` with the members `fields` and maybe `optional`.
fn message(kind: &str, mut fields: Value, optional: Value) -> Value {
    fields["type"] = json!({"const": kind});
    with(closed(fields), optional)
}

/// The document for a component whose OpenAPI document is `openapi`, with
/// the request body schema of each of its commands and the declaration of
/// each of its telemetry topics.
pub fn document(
    openapi: &Value,
    commands: &Map<String, Value>,
    telemetry: &Map<String, Value>,
) -> Result<Value, String> {
    let topics = telemetry.keys().map(|name| format!("{PREFIX}{name}"));
    let topics: Vec<String> = topics.collect();
    let offered = TOPICS.into_iter().chain(topics.iter().map(String::as_str));
    let offered: Vec<&str> = offered.collect();
    let schema = |name: &str| json!({"$ref": format!("#/components/schemas/{name}")});
    let text = json!({"type": "string"});
    let count = json!({"type": "integer", "minimum": 0});
    let id = json!({"type": "string", "pattern": "^[0-9a-f]{32}$"});
    let key = json!({"type": "string", "minLength": 1, "maxLength": MAX_KEY});
    let cursor = json!({"type": "string", "pattern": CURSOR_PATTERN});
    let time = json!({"type": "string", "pattern": TIME_PATTERN});
    let node = json!({"type": "string", "pattern": NODE_PATTERN});
    let pointers = json!({"type": "array", "items": text});
    let pending = closed(json!({
        "id": id, "name": text, "args": {}, "applyAt": time, "key": pointers,
        "record": schema("Record"),
    }));
    let enabled = json!({
        "type": "object",
        "additionalProperties": closed(json!({"enabled": {"type": "boolean"}})),
    });
    let held = json!({"pending": {"type": "array", "items": pending}});
    let mut snapshot = openapi["components"]["schemas"]["State"]["properties"].clone();
    snapshot["commands"] = enabled.clone();
    let mut client = vec![
        (
            "hello",
            "The first message; topics is view and status when absent",
            message(
                "hello",
                json!({"v": {"const": VERSION}}),
                json!({
                    "resume": {"type": "string"},
                    "topics": {"type": "array", "items": {"enum": offered}},
                }),
            ),
        ),
        (
            "cancel",
            "Cancels the command target",
            message("cancel", json!({"id": key, "target": id}), json!({})),
        ),
        (
            "ping",
            "Answered by a pong of the same t",
            message("ping", json!({"t": {}}), json!({})),
        ),
        (
            "pong",
            "Answers the replica's ping of the same t",
            message("pong", json!({"t": count}), json!({})),
        ),
    ];
    if !commands.is_empty() {
        let each = commands.iter().map(|(name, body)| {
            let mut command = body.clone();
            command["title"] = json!(name);
            for (member, schema) in [
                ("type", json!({"const": "command"})),
                ("id", key.clone()),
                ("name", json!({"const": name})),
            ] {
                command["properties"][member] = schema;
                let required = command["required"].as_array_mut();
                required.expect("a request body's list").push(json!(member));
            }
            command
        });
        client.push((
            "command",
            "A command request under the client key id",
            json!({"oneOf": each.collect::<Vec<_>>()}),
        ));
    }
    if !topics.is_empty() {
        client.push((
            "credit",
            "Asks for n more messages of a telemetry topic",
            message(
                "credit",
                json!({"topic": {"enum": topics}, "n": {"type": "integer", "minimum": 1}}),
                json!({}),
            ),
        ));
    }
    let change = closed(json!({"id": id, "applyAt": time, "key": pointers}));
    let remove = closed(json!({"id": id, "reason": {"type": ["string", "null"]}}));
    let mut pendings = message(
        "pending",
        json!({"log": count}),
        json!({"add": pending, "change": change, "remove": remove}),
    );
    pendings["oneOf"] = json!([
        {"required": ["add"]}, {"required": ["change"]}, {"required": ["remove"]},
    ]);
    let operation = json!({
        "type": "object",
        "required": ["op", "path"],
        "properties": {
            "op": {"enum": ["add", "remove", "replace"]},
            "path": text,
            "value": {},
        },
        "additionalProperties": false,
    });
    let mut replica = vec![
        (
            "welcome",
            "Answers hello",
            message(
                "welcome",
                json!({"v": {"const": VERSION}, "replica": node, "tai": time}),
                json!({}),
            ),
        ),
        (
            "status",
            "Topic status: the replica, after welcome and on each change",
            message(
                "status",
                json!({
                    "replica": node,
                    "contact": {"enum": ["ok", "lost"]},
                    "leader": {"type": "boolean"},
                    "halted": {"type": "boolean"},
                    "commands": {"enum": ["available", "unavailable"]},
                    "leaving": {"type": "boolean"},
                }),
                json!({"reason": {"const": "no_leader"}}),
            ),
        ),
        (
            "snapshot",
            "Topic view: the whole view, when no held cursor was resumed",
            message("snapshot", snapshot, held.clone()),
        ),
        (
            "resume",
            "Topic view: the deltas after the cursor from follow",
            message("resume", json!({"from": cursor, "commands": enabled}), held),
        ),
        (
            "behind",
            "The view did not reach the resume cursor; closed 4002",
            message("behind", json!({}), json!({})),
        ),
        (
            "delta",
            "Topic view: the RFC 6902 operations that make the next view",
            message(
                "delta",
                json!({
                    "cursor": cursor, "applyAt": time,
                    "ops": {"type": "array", "items": operation},
                    "entries": {"type": "array", "items": id},
                }),
                json!({}),
            ),
        ),
        (
            "commands",
            "Topic view: a command enabled or not from the log index log",
            message(
                "commands",
                json!({"log": count, "name": text, "enabled": {"type": "boolean"}}),
                json!({}),
            ),
        ),
        (
            "pending",
            "Topic pending: a command admitted, restamped or gone",
            pendings,
        ),
        (
            "command",
            "Topic pending: a command that applied or was refused",
            message(
                "command",
                json!({
                    "id": id,
                    "status": {"enum": ["applied", "unchanged", "refused"]},
                    "record": schema("Record"),
                }),
                json!({"cursor": cursor}),
            ),
        ),
        (
            "ack",
            "The record of the command or cancel sent under id",
            message(
                "ack",
                json!({"id": key, "record": schema("Record")}),
                json!({"cursor": cursor}),
            ),
        ),
        (
            "problem",
            "The refusal of the command or cancel sent under id",
            message(
                "problem",
                json!({"id": {}, "problem": schema("Problem")}),
                json!({}),
            ),
        ),
        (
            "ping",
            "Every 5 s; closed 4002 when the next is due unanswered",
            message("ping", json!({"t": count}), json!({})),
        ),
        (
            "pong",
            "Answers the client's ping of the same t",
            message("pong", json!({"t": {}}), json!({})),
        ),
    ];
    if !topics.is_empty() {
        let each = telemetry.iter().zip(&topics).map(|((name, decl), topic)| {
            let ty = TelemetryType::parse(&decl["type"]);
            let ty = ty.ok_or_else(|| format!("telemetry {name} has no type"))?;
            Ok(message(
                "telemetry",
                json!({"topic": {"const": topic}, "slot": count, "t": time, "value": ty.schema()}),
                json!({}),
            ))
        });
        let each = each.collect::<Result<Vec<_>, String>>()?;
        replica.push((
            "telemetry",
            "Topic telemetry: the newest value, at most at its rate and one per credit",
            json!({"oneOf": each}),
        ));
    }
    let (mut messages, mut channel) = (Map::new(), Map::new());
    let mut add = |side: &str, each: Vec<(&str, &str, Value)>| -> Vec<Value> {
        let refs = each.into_iter().map(|(name, summary, payload)| {
            let key = format!("{side}.{name}");
            let message = json!({"name": name, "summary": summary, "payload": payload});
            messages.insert(key.clone(), message);
            channel.insert(
                key.clone(),
                json!({"$ref": format!("#/components/messages/{key}")}),
            );
            json!({"$ref": format!("#/channels/stream/messages/{key}")})
        });
        refs.collect()
    };
    let (receive, send) = (add("client", client), add("replica", replica));
    let mut schemas = openapi["components"]["schemas"].clone();
    schemas.as_object_mut().map(|s| s.remove("State"));
    let channel_ref = json!({"$ref": "#/channels/stream"});
    Ok(json!({
        "asyncapi": "3.0.0",
        "info": openapi["info"],
        "defaultContentType": "application/json",
        "channels": {"stream": {
            "address": "/api/v1/ws",
            "description": format!(
                "The view stream, a WebSocket of JSON text messages. A client sends hello \
                 first, and holds at most {IN_FLIGHT} commands and cancels unanswered."
            ),
            "messages": channel,
            "bindings": {"ws": {"method": "GET", "bindingVersion": "0.1.0"}},
        }},
        "operations": {
            "receive": {"action": "receive", "channel": channel_ref, "messages": receive},
            "send": {"action": "send", "channel": channel_ref, "messages": send},
        },
        "components": {"messages": messages, "schemas": schemas},
    }))
}
