//! The view stream, `GET /api/v1/ws`: a WebSocket of JSON text messages,
//! each an object whose `type` names it.
//!
//! ```text
//! client                               replica
//!   hello {v: 1, resume?, topics?}  ->
//!                                   <-  welcome {v, replica, tai}
//!                                   <-  status {replica, leader, halted}     topic status
//!                                   <-  snapshot {cursor, view}              no cursor held
//!                                       | resume {from}, delta ...           a cursor held
//!                                       | behind {}, close 4002              one not reached
//!                                   <-  delta {cursor, applyAt, ops, entries}  each change
//!   ping {t}                        ->
//!                                   <-  pong {t}
//!                                   <-  ping {t}                         every PING
//!   pong {t}                        ->
//! ```
//!
//! A connection reads the replica's ring of view changes at its own pace:
//! one whose cursor the ring no longer holds takes a snapshot, and one
//! that takes longer than [`SEND`] to take a message is dropped. A client
//! that sends no `hello` within [`SEND`] is closed 4004, one whose ping
//! is still unanswered when the next is due 4002, and a message longer
//! than [`MAX_ENVELOPE`], the most a command request's body holds, 1009.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Request as HttpRequest, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use mfdk_replica::entry::MAX_ENVELOPE;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error, Message};

use crate::activation::format_time;
use crate::{Api, Backend, Cursor, Problem, VIEWER_ROLE, authorised, id_string, problem};

/// The stream protocol's version.
pub const VERSION: u64 = 1;

/// The topics a stream offers, and takes when a `hello` names none.
pub const TOPICS: [&str; 2] = ["view", "status"];

/// The longest a client may take to take one message.
pub const SEND: Duration = Duration::from_secs(5);

/// How often a stream pings its client.
pub const PING: Duration = SEND;

/// How often a stream reads the status: a stream of the `status` topic
/// sends it on a change, and every stream closes 1001 within this once
/// the replica leaves.
const STATUS: Duration = Duration::from_secs(1);

/// The stream ended: closed with a code, or gone without one.
enum End {
    Close(u16),
    Gone,
}

/// Answers a WebSocket upgrade of `/api/v1/ws` and serves the stream on
/// it; anything else is malformed. A refusal decided after the upgrade
/// is read completes it and closes with its code at once, which a
/// browser can read: 4003 without the viewer role.
pub(crate) fn upgrade<B: Backend>(
    api: Arc<Api>,
    backend: Arc<B>,
    mut req: HttpRequest<Incoming>,
) -> Response<Full<Bytes>> {
    let headers = req.headers();
    let has = |name: header::HeaderName, token: &str| {
        let values = headers.get_all(name);
        let mut tokens = values.iter().filter_map(|v| v.to_str().ok());
        tokens.any(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)))
    };
    let upgrades = req.method() == Method::GET
        && has(header::UPGRADE, "websocket")
        && has(header::CONNECTION, "upgrade")
        && has(header::SEC_WEBSOCKET_VERSION, "13");
    let accept = headers
        .get(header::SEC_WEBSOCKET_KEY)
        .filter(|_| upgrades)
        .map(|key| derive_accept_key(key.as_bytes()));
    let Some(accept) = accept else {
        return problem(&Problem::new("malformed").detail("a WebSocket upgrade"));
    };
    let (method, headers) = (req.method().clone(), headers.clone());
    let on = hyper::upgrade::on(&mut req);
    tokio::spawn(async move {
        let Ok(upgraded) = on.await else {
            return;
        };
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_ENVELOPE))
            .max_frame_size(Some(MAX_ENVELOPE));
        let io = TokioIo::new(upgraded);
        let mut ws = WebSocketStream::from_raw_socket(io, Role::Server, Some(config)).await;
        let principal = api.authenticate.principal(&method, &headers).await;
        let end = match authorised(principal, VIEWER_ROLE) {
            Ok(_) => run(&mut ws, &*backend).await,
            Err(_) => End::Close(4003),
        };
        if let End::Close(code) = end {
            let frame = CloseFrame {
                code: CloseCode::from(code),
                reason: "".into(),
            };
            let _ = tokio::time::timeout(SEND, ws.close(Some(frame))).await;
        }
    });
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let h = response.headers_mut();
    h.insert(
        header::UPGRADE,
        header::HeaderValue::from_static("websocket"),
    );
    h.insert(
        header::CONNECTION,
        header::HeaderValue::from_static("Upgrade"),
    );
    if let Ok(accept) = header::HeaderValue::from_str(&accept) {
        h.insert(header::SEC_WEBSOCKET_ACCEPT, accept);
    }
    response
}

async fn send<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    message: Value,
) -> Result<(), End> {
    match tokio::time::timeout(SEND, ws.send(Message::text(message.to_string()))).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(End::Gone),
    }
}

/// The next message, if the client sent one that is a JSON object.
async fn receive<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
) -> Result<Value, End> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str::<Value>(&text)
                    .ok()
                    .filter(Value::is_object)
                    .ok_or(End::Close(4004));
            }
            Some(Err(Error::Capacity(_))) => return Err(End::Close(1009)),
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Err(End::Gone),
            Some(Ok(_)) => {}
        }
    }
}

async fn run<B: Backend, S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    backend: &B,
) -> End {
    if leaving(&backend.status()) {
        return End::Close(4005);
    }
    match serve(ws, backend).await {
        Ok(never) => match never {},
        Err(end) => end,
    }
}

async fn serve<B: Backend, S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    backend: &B,
) -> Result<std::convert::Infallible, End> {
    let hello = tokio::time::timeout(SEND, receive(ws))
        .await
        .map_err(|_| End::Close(4004))??;
    let topics: Vec<&str> = match hello.get("topics") {
        None => TOPICS.to_vec(),
        Some(t) => t
            .as_array()
            .and_then(|t| t.iter().map(Value::as_str).collect())
            .ok_or(End::Close(4004))?,
    };
    if hello["type"] != "hello"
        || hello["v"] != VERSION
        || topics.iter().any(|t| !TOPICS.contains(t))
    {
        return Err(End::Close(4004));
    }
    let mut welcome = backend.welcome();
    welcome["type"] = json!("welcome");
    welcome["v"] = json!(VERSION);
    send(ws, welcome).await?;
    let mut status = None;
    if topics.contains(&"status") {
        let now = backend.status();
        send(ws, typed("status", now.clone())).await?;
        status = Some(now);
    }
    let view = topics.contains(&"view");
    let mut steps = backend.steps();
    steps.borrow_and_update();
    let mut at = None;
    // The enabled commands as this stream last sent them.
    let mut enabled = BTreeMap::new();
    if view {
        let resume = hello.get("resume").and_then(Value::as_str);
        let from = resume.and_then(Cursor::parse);
        at = Some(start(ws, backend, from, &mut enabled).await?);
    }
    let mut poll = tokio::time::interval(STATUS);
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING, PING);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let (mut pinged, mut unanswered) = (0u64, false);
    loop {
        // A message the client sent is read before a ping falls due.
        tokio::select! {
            biased;
            message = receive(ws) => {
                let message = message?;
                match message["type"].as_str() {
                    Some("ping") => send(ws, json!({"type": "pong", "t": message["t"]})).await?,
                    Some("pong") if message["t"] == pinged => unanswered = false,
                    Some("pong") => {}
                    _ => return Err(End::Close(4004)),
                }
            }
            changed = steps.changed(), if view => {
                changed.map_err(|_| End::Close(1001))?;
                let from = at.expect("a cursor once the view started");
                at = Some(match backend.since(&from) {
                    Some(deltas) => deltas_after(ws, from, deltas).await?,
                    None => snapshot(ws, backend, &mut enabled).await?,
                });
            }
            _ = poll.tick() => {
                if view {
                    let admission = backend.admission();
                    for (name, &on) in &admission.enabled {
                        if enabled.get(name) != Some(&on) {
                            let log = admission.log;
                            let event = json!({"type": "commands", "log": log, "name": name, "enabled": on});
                            send(ws, event).await?;
                        }
                    }
                    enabled = admission.enabled;
                }
                let now = backend.status();
                if status.is_some() && status.as_ref() != Some(&now) {
                    send(ws, typed("status", now.clone())).await?;
                    status = Some(now.clone());
                }
                if leaving(&now) {
                    return Err(End::Close(1001));
                }
            }
            _ = ping.tick() => {
                if unanswered {
                    return Err(End::Close(4002));
                }
                pinged += 1;
                unanswered = true;
                send(ws, json!({"type": "ping", "t": pinged})).await?;
            }
        }
    }
}

/// Whether a replica's `status` says it leaves.
fn leaving(status: &Value) -> bool {
    status["leaving"] == true
}

/// `value`, an object, as the message `kind`.
fn typed(kind: &str, mut value: Value) -> Value {
    value["type"] = json!(kind);
    value
}

/// The first view message: `resume` and the deltas after a cursor the
/// replica holds, or a snapshot. A cursor of this history the replica's
/// view does not reach within the wait is `behind`, closed 4002.
async fn start<B: Backend, S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    backend: &B,
    resume: Option<Cursor>,
    enabled: &mut BTreeMap<String, bool>,
) -> Result<Cursor, End> {
    if let Some(from) = resume {
        match backend.state(Some(from)).await {
            Err(p) if p.code() == "not_applied" => {
                send(ws, json!({"type": "behind"})).await?;
                return Err(End::Close(4002));
            }
            Err(_) => return Err(End::Close(4005)),
            Ok(_) => {}
        }
        if let Some(deltas) = backend.since(&from) {
            let admission = backend.admission();
            let commands = commands(&admission.enabled);
            let resume = json!({"type": "resume", "from": from.to_string(), "commands": commands});
            send(ws, resume).await?;
            *enabled = admission.enabled;
            return deltas_after(ws, from, deltas).await;
        }
    }
    snapshot(ws, backend, enabled).await
}

/// The enabled commands as a `snapshot` or `resume` carries them.
fn commands(enabled: &BTreeMap<String, bool>) -> Value {
    let each = enabled
        .iter()
        .map(|(name, &on)| (name.clone(), json!({"enabled": on})));
    Value::Object(each.collect())
}

async fn snapshot<B: Backend, S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    backend: &B,
    enabled: &mut BTreeMap<String, bool>,
) -> Result<Cursor, End> {
    let mut state = backend.state(None).await.map_err(|_| End::Close(4005))?;
    let cursor = state["cursor"].as_str().and_then(Cursor::parse);
    let cursor = cursor.ok_or(End::Close(4005))?;
    let admission = backend.admission();
    state["commands"] = commands(&admission.enabled);
    send(ws, typed("snapshot", state)).await?;
    *enabled = admission.enabled;
    Ok(cursor)
}

/// Sends each of `deltas` that changes the view, and answers the cursor
/// of the last.
async fn deltas_after<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    from: Cursor,
    deltas: Vec<crate::Delta>,
) -> Result<Cursor, End> {
    let mut at = from;
    for d in deltas {
        at = d.cursor;
        if d.ops.is_empty() {
            continue;
        }
        let entries: Vec<String> = d.entries.into_iter().map(id_string).collect();
        let message = json!({
            "type": "delta",
            "cursor": d.cursor.to_string(),
            "applyAt": format_time(d.cursor.at),
            "ops": d.ops,
            "entries": entries,
        });
        send(ws, message).await?;
    }
    Ok(at)
}
