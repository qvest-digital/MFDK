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
//!   credit {topic, n}               ->
//!                                   <-  telemetry {topic, slot, t, value}  at its rate
//!   ping {t}                        ->
//!                                   <-  pong {t}
//!                                   <-  ping {t}                         every PING
//!   pong {t}                        ->
//! ```
//!
//! A telemetry topic is sent only against credit, which a snapshot sent
//! for a cursor the ring dropped takes back.
//!
//! A connection reads the replica's ring of view changes at its own pace:
//! one whose cursor the ring no longer holds takes a snapshot, and one
//! that takes longer than [`SEND`] to take a message is dropped. A client
//! that sends no `hello` within [`SEND`] is closed 4004, one whose ping
//! is still unanswered when the next is due 4002, and a message longer
//! than [`MAX_MESSAGE`] 1009. One past [`STREAMS`](crate::STREAMS) is
//! closed 1013 at once.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::FuturesUnordered;
use futures_util::{SinkExt, StreamExt};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Request as HttpRequest, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use mfdk_replica::entry::{CommandId, MAX_ENVELOPE, Principal, Via};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::OwnedSemaphorePermit;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error, Message};

use crate::activation::format_time;
use crate::telemetry::{self, Feed};
use crate::{
    Admission, Api, Audit, Backend, Cursor, IN_FLIGHT, Limit, MAX_KEY, Pending, Problem, Record,
    Status, VIEWER_ROLE, authorised, id_string, parse_id, problem, refused,
};
use mfdk_describe::codec;
use std::future::Future;
use std::pin::Pin;

/// The longest client message: a command request's largest body,
/// [`MAX_ENVELOPE`], with room for the members a stream `command` adds.
pub const MAX_MESSAGE: usize = MAX_ENVELOPE + 1024;

/// The stream protocol's version.
pub const VERSION: u64 = 1;

/// The topics every stream offers, beside `telemetry:<name>` for each
/// telemetry topic the function declares; it takes the first two when a `hello`
/// names none.
pub const TOPICS: [&str; 3] = ["view", "status", "pending"];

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
    /// The client took longer than [`SEND`] to take a message.
    Slow,
}

/// Whether `headers` ask for a WebSocket: an `Upgrade` naming the
/// `websocket` token, among others or not. The upgrade below and the
/// session's origin check both decide by it, so a request this upgrades
/// is never a plain read to that check.
pub(crate) fn websocket(headers: &header::HeaderMap) -> bool {
    has(headers, header::UPGRADE, "websocket")
}

/// Whether a `name` header of `headers` lists `token`, case aside.
fn has(headers: &header::HeaderMap, name: header::HeaderName, token: &str) -> bool {
    let values = headers.get_all(name);
    let mut tokens = values.iter().filter_map(|v| v.to_str().ok());
    tokens.any(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)))
}

/// Answers a WebSocket upgrade of `/api/v1/ws` and serves the stream on
/// it; anything else is malformed. A refusal decided after the upgrade
/// is read completes it and closes with its code at once, which a
/// browser can read: 4003 without the viewer role, 1013 when `streams`
/// is full. The stream holds `permit`, its connection's, until it ends.
pub(crate) fn upgrade<B: Backend>(
    api: Arc<Api>,
    backend: Arc<B>,
    mut req: HttpRequest<Incoming>,
    permit: Arc<OwnedSemaphorePermit>,
    streams: Arc<Limit>,
) -> Response<Full<Bytes>> {
    let headers = req.headers();
    let upgrades = req.method() == Method::GET
        && websocket(headers)
        && has(headers, header::CONNECTION, "upgrade")
        && has(headers, header::SEC_WEBSOCKET_VERSION, "13");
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
        let _permit = permit;
        let Ok(upgraded) = on.await else {
            return;
        };
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let io = TokioIo::new(upgraded);
        let mut ws = WebSocketStream::from_raw_socket(io, Role::Server, Some(config)).await;
        let who = (method, headers);
        let end = match sender(&api, &who).await {
            Ok(_) => match streams.take() {
                Some(_stream) => {
                    let _open = api.streams.opened();
                    run(&mut ws, &api, &*backend, &who).await
                }
                None => End::Close(1013),
            },
            Err(end) => end,
        };
        if let End::Slow = end {
            api.streams.send.inc();
        }
        if let End::Close(code) = end {
            let frame = CloseFrame {
                code: CloseCode::from(code),
                reason: "".into(),
            };
            // Reading on until the client closes too keeps an unread
            // message from resetting the connection before it reads the
            // code.
            let _ = tokio::time::timeout(SEND, async {
                let _ = ws.close(Some(frame)).await;
                while let Some(Ok(_)) = ws.next().await {}
            })
            .await;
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
        Ok(Err(_)) => Err(End::Gone),
        Err(_) => Err(End::Slow),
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
    api: &Api,
    backend: &B,
    who: &Who,
) -> End {
    if leaving(&backend.status()) {
        return End::Close(4005);
    }
    match serve(ws, api, backend, who).await {
        Ok(never) => match never {},
        Err(end) => end,
    }
}

async fn serve<B: Backend, S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    api: &Api,
    backend: &B,
    who: &Who,
) -> Result<std::convert::Infallible, End> {
    let hello = tokio::time::timeout(SEND, receive(ws))
        .await
        .map_err(|_| End::Close(4004))??;
    let topics: Vec<&str> = match hello.get("topics") {
        None => TOPICS[..2].to_vec(),
        Some(t) => t
            .as_array()
            .and_then(|t| t.iter().map(Value::as_str).collect())
            .ok_or(End::Close(4004))?,
    };
    if hello["type"] != "hello" || hello["v"] != VERSION {
        return Err(End::Close(4004));
    }
    let asked: BTreeSet<&str> = topics.iter().copied().collect();
    let feeds = asked.into_iter().filter(|t| !TOPICS.contains(t));
    let feeds = feeds.map(|t| Feed::new(api, t).ok_or(End::Close(4004)));
    let feeds: Vec<Feed> = feeds.collect::<Result<_, _>>()?;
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
    let mut admitted = backend.admitted();
    admitted.borrow_and_update();
    let mut sent = Sent {
        at: None,
        enabled: BTreeMap::new(),
        pending: topics.contains(&"pending").then(BTreeMap::new),
        feeds,
    };
    if view {
        let resume = hello.get("resume").and_then(Value::as_str);
        start(ws, backend, api, resume.and_then(Cursor::parse), &mut sent).await?;
    }
    if sent.pending.is_some() {
        follow(ws, backend, api, &mut sent).await?;
    }
    let mut poll = tokio::time::interval(STATUS);
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING, PING);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let (mut pinged, mut unanswered) = (0u64, false);
    let mut calls = FuturesUnordered::new();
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
                    Some("credit") => {
                        let n = message["n"].as_u64().filter(|n| *n > 0);
                        let feed = sent.feeds.iter_mut().find(|f| message["topic"] == *f.topic);
                        let (feed, n) = feed.zip(n).ok_or(End::Close(4004))?;
                        feed.grant(n);
                    }
                    Some("command" | "cancel") if calls.len() >= IN_FLIGHT => {
                        let p = Problem::new("too_many_in_flight");
                        send(ws, json!({"type": "problem", "id": message["id"], "problem": p.body()})).await?;
                    }
                    Some("command" | "cancel") => match call(api, backend, &message, &sender(api, who).await?) {
                        Ok(call) => calls.push(call),
                        Err(p) => {
                            send(ws, json!({"type": "problem", "id": message["id"], "problem": p.body()})).await?;
                        }
                    },
                    _ => return Err(End::Close(4004)),
                }
            }
            Some((key, answer, audit)) = calls.next(), if !calls.is_empty() => {
                let snapshot = follow(ws, backend, api, &mut sent).await?;
                answered(ws, &sent, snapshot, key, answer, audit).await?;
            }
            changed = steps.changed(), if view => {
                changed.map_err(|_| End::Close(1001))?;
                follow(ws, backend, api, &mut sent).await?;
            }
            changed = admitted.changed(), if sent.pending.is_some() => {
                changed.map_err(|_| End::Close(1001))?;
                follow(ws, backend, api, &mut sent).await?;
            }
            _ = poll.tick() => {
                sender(api, who).await?;
                if view || sent.pending.is_some() {
                    follow(ws, backend, api, &mut sent).await?;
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
            Some((topic, last)) = telemetry::next(&mut sent.feeds) => {
                let message = json!({
                    "type": "telemetry", "topic": topic, "slot": api.slot,
                    "t": format_time(last.at), "value": last.value,
                });
                send(ws, message).await?;
            }
        }
    }
}

/// What a stream's client holds as the stream last sent it.
struct Sent {
    /// The view's cursor, once the view started.
    at: Option<Cursor>,
    enabled: BTreeMap<String, bool>,
    /// On the `pending` topic, the apply point of each pending command.
    pending: Option<BTreeMap<CommandId, u64>>,
    /// The telemetry topics it asked for.
    feeds: Vec<Feed>,
}

/// Sends what changed since `sent`: the view's deltas, or a snapshot
/// once the replica no longer holds the cursor, then each enable and, on
/// the `pending` topic, each pending command added, moved or gone. A
/// command that applied, left unchanged or was refused leaves with a
/// `command` event after the delta of its change, any other with a
/// `remove`.
async fn follow<B: Backend, S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    backend: &B,
    api: &Api,
    sent: &mut Sent,
) -> Result<bool, End> {
    let admission = backend.admission(sent.pending.is_some());
    if let Some(from) = sent.at {
        match backend.since(&from) {
            Some(deltas) => sent.at = Some(deltas_after(ws, from, deltas).await?),
            None => {
                api.streams.ring.inc();
                sent.feeds.iter_mut().for_each(Feed::reset);
                return snapshot(ws, backend, api, sent).await.map(|()| true);
            }
        }
        for (name, &on) in &admission.enabled {
            if sent.enabled.get(name) != Some(&on) {
                let log = admission.log;
                let event = json!({"type": "commands", "log": log, "name": name, "enabled": on});
                send(ws, event).await?;
            }
        }
        sent.enabled = admission.enabled;
    }
    let Some(held) = sent.pending.as_mut() else {
        return Ok(false);
    };
    let log = admission.log;
    let now: BTreeMap<CommandId, u64> = admission
        .pending
        .iter()
        .map(|p| (p.id, p.apply_at))
        .collect();
    let gone: Vec<CommandId> = held
        .keys()
        .filter(|id| !now.contains_key(id))
        .copied()
        .collect();
    for id in gone {
        let record = backend.record(id);
        let event = match &record {
            Some(r) if r.status == Status::Scheduled => continue,
            Some(r)
                if matches!(
                    r.status,
                    Status::Applied | Status::Unchanged | Status::Failed
                ) =>
            {
                let status = match r.status {
                    Status::Failed => "refused",
                    s => s.name(),
                };
                let mut event = json!({"type": "command", "id": id_string(id), "status": status, "record": r.json()});
                if let Some(at) = sent.at {
                    event["cursor"] = json!(at.to_string());
                }
                event
            }
            r => {
                let reason = r
                    .as_ref()
                    .map(|r| r.reason.clone().unwrap_or(r.status.name().into()));
                json!({"type": "pending", "log": log, "remove": {"id": id_string(id), "reason": reason}})
            }
        };
        held.remove(&id);
        send(ws, event).await?;
    }
    for p in &admission.pending {
        let change = match held.insert(p.id, p.apply_at) {
            None => json!({"add": item(api, p)}),
            Some(at) if at != p.apply_at => {
                let at = format_time(p.apply_at);
                json!({"change": {"id": id_string(p.id), "applyAt": at, "key": p.keys}})
            }
            Some(_) => continue,
        };
        let mut event = json!({"type": "pending", "log": log});
        event
            .as_object_mut()
            .expect("an object")
            .extend(change.as_object().cloned().expect("an object"));
        send(ws, event).await?;
    }
    Ok(false)
}

/// What a client's `command` or `cancel` was answered with: its client
/// key, the backend's answer, and the audit record to complete.
type Answer = (Value, Result<Record, Problem>, Audit);

/// The backend call a client's `command` or `cancel` asks for, sent by
/// `principal` under the client key `id`, once the API checked it as it
/// checks the REST request.
fn call<'a, B: Backend>(
    api: &Api,
    backend: &'a B,
    message: &Value,
    principal: &Principal,
) -> Result<Pin<Box<dyn Future<Output = Answer> + Send + 'a>>, Problem> {
    let malformed = |what: &str| Problem::new("malformed").detail(what.to_owned());
    let key = message["id"]
        .as_str()
        .filter(|k| !k.is_empty() && k.len() <= MAX_KEY);
    let key = key.ok_or_else(|| malformed("id"))?.to_owned();
    if message["type"] == "cancel" {
        let target = message["target"].as_str().and_then(parse_id);
        let target = target.ok_or_else(|| malformed("target"))?;
        let name = format!("{}:cancel", id_string(target));
        let (mut by, audit) = (api.cancelling(&name, Some(principal.clone())))
            .inspect_err(|p| refused(&Method::POST, &name, Some(principal), p.status()))?;
        by.via = Via::Ws;
        let answer = backend.cancel(target, by, Some(key.clone()));
        return Ok(Box::pin(async move { (json!(key), answer.await, audit) }));
    }
    let name = message["name"].as_str().ok_or_else(|| malformed("name"))?;
    let mut body = message.clone();
    for field in ["type", "id", "name"] {
        body.as_object_mut().map(|b| b.remove(field));
    }
    let body = serde_json::to_vec(&body).map_err(|e| malformed(&e.to_string()))?;
    let (mut request, audit) =
        (api.submission(name, &body, Some(key.clone()), Some(principal.clone()))).inspect_err(
            |p| {
                api.counted.refused(name, p);
                refused(&Method::POST, name, Some(principal), p.status());
            },
        )?;
    request.principal.via = Via::Ws;
    let (name, counted) = (name.to_owned(), api.counted.clone());
    let answer = backend.submit(request, false);
    Ok(Box::pin(async move {
        let answer = answer.await.inspect_err(|p| counted.refused(&name, p));
        (json!(key), answer, audit)
    }))
}

/// Sends the `ack` or `problem` of a client's call, and completes its
/// audit record with the status REST would have answered. An ack of a
/// command the `snapshot` just sent already holds is not sent.
async fn answered<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    sent: &Sent,
    snapshot: bool,
    key: Value,
    answer: Result<Record, Problem>,
    audit: Audit,
) -> Result<(), End> {
    let record = match answer {
        Ok(record) => record,
        Err(p) => {
            let message = json!({"type": "problem", "id": key, "problem": p.body()});
            audit.answered(p.status(), &p.body());
            return send(ws, message).await;
        }
    };
    let status = match record.status {
        Status::Scheduled => 202,
        Status::Failed => Problem::new("refused_at_apply").status(),
        Status::Expired => Problem::new("expired").status(),
        _ => 200,
    };
    audit.answered(status, &record.json());
    let done = matches!(record.status, Status::Applied | Status::Unchanged);
    let at = sent.at.filter(|_| done);
    if snapshot && at.zip(record.apply_at).is_some_and(|(at, a)| a <= at.at) {
        return Ok(());
    }
    let mut ack = json!({"type": "ack", "id": key, "record": record.json()});
    if let Some(at) = at {
        ack["cursor"] = json!(at.to_string());
    }
    send(ws, ack).await
}

/// A pending command as a `snapshot`, `resume` or `pending` event
/// carries it.
fn item(api: &Api, p: &Pending) -> Value {
    let declared = api.commands.get(&p.name);
    let args = declared.and_then(|d| codec::decode(&d.args, &p.args).ok());
    json!({
        "id": id_string(p.id),
        "name": p.name,
        "args": args,
        "applyAt": format_time(p.apply_at),
        "key": p.keys,
        "record": p.record.json(),
    })
}

/// The method and headers of a stream's upgrade, which say who sends it.
type Who = (Method, header::HeaderMap);

/// The sender of a stream as its credentials say now, or the close 4003
/// once they no longer carry the viewer role: missing, expired or
/// signed out.
async fn sender(api: &Api, (method, headers): &Who) -> Result<Principal, End> {
    let principal = api.authenticate.principal(method, headers).await;
    let mut principal = authorised(principal, VIEWER_ROLE).map_err(|_| End::Close(4003))?;
    principal.via = Via::Ws;
    Ok(principal)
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
    api: &Api,
    resume: Option<Cursor>,
    sent: &mut Sent,
) -> Result<(), End> {
    if let Some(from) = resume {
        match backend.state(Some(from)).await {
            Err(p) if p.code() == "not_applied" => {
                send(ws, json!({"type": "behind"})).await?;
                return Err(End::Close(4002));
            }
            Err(_) => return Err(End::Close(4005)),
            Ok(_) => {}
        }
        let admission = backend.admission(sent.pending.is_some());
        if let Some(deltas) = backend.since(&from) {
            let mut resume = json!({"type": "resume", "from": from.to_string()});
            hold(api, &mut resume, admission, sent);
            api.streams.resumed.inc();
            send(ws, resume).await?;
            sent.at = Some(deltas_after(ws, from, deltas).await?);
            return Ok(());
        }
        api.streams.ring.inc();
    }
    snapshot(ws, backend, api, sent).await
}

/// Puts the enabled commands and, on the `pending` topic, the pending
/// ones into `message`, a `snapshot` or `resume`, as the client holds
/// them from then on.
fn hold(api: &Api, message: &mut Value, admission: Admission, sent: &mut Sent) {
    let each = admission.enabled.iter();
    let each = each.map(|(name, &on)| (name.clone(), json!({"enabled": on})));
    message["commands"] = Value::Object(each.collect());
    sent.enabled = admission.enabled;
    if let Some(held) = sent.pending.as_mut() {
        message["pending"] = Value::Array(admission.pending.iter().map(|p| item(api, p)).collect());
        *held = admission
            .pending
            .iter()
            .map(|p| (p.id, p.apply_at))
            .collect();
    }
}

/// Sends a snapshot. The admission is read first, so the view holds
/// every command no longer pending in it.
async fn snapshot<B: Backend, S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    backend: &B,
    api: &Api,
    sent: &mut Sent,
) -> Result<(), End> {
    let admission = backend.admission(sent.pending.is_some());
    let mut state = backend.state(None).await.map_err(|_| End::Close(4005))?;
    let cursor = state["cursor"].as_str().and_then(Cursor::parse);
    let cursor = cursor.ok_or(End::Close(4005))?;
    hold(api, &mut state, admission, sent);
    send(ws, typed("snapshot", state)).await?;
    sent.at = Some(cursor);
    Ok(())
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
