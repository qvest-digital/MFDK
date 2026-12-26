//! The command HTTP API of a replica: its routes, the checks a request
//! passes before it reaches the log, problem details, and the OpenAPI
//! document built from the descriptor.
//!
//! ```text
//! POST /api/v1/commands/<name>
//!   -> Idempotency-Key              400 malformed
//!   -> 64 unanswered on the conn?   429 too_many_in_flight
//!   -> body at most 64 KiB, JSON    413 too_large, 400 malformed
//!   -> an established identity      401 unauthenticated
//!   -> a declared command           404 not_found
//!   -> its role, then its schema    403 forbidden, 422 schema
//!   -> preempt with that role       403 forbidden
//!   -> Backend::submit -> record    202 scheduled, 200 applied or unchanged,
//!                                   422 refused_at_apply or expired
//!   -> wait=observed, not scheduled: Backend::observed
//!                                   200 on air, 202 not yet
//!                    -> problem     its status
//! ```
//!
//! [`Backend`] takes a checked request to the log and answers with its
//! record; [`serve`] answers HTTP/1.1 and HTTP/2 on a listener, and the
//! view [`stream`] on a WebSocket. An [`Authenticator`] says who sent
//! each request and answers the GETs under `/auth/`. The function's own
//! [`ui`], if it declares one, takes the paths left.

pub mod activation;
pub mod asyncapi;
pub mod issuer;
pub mod oidc;
pub mod openapi;
pub mod problem;
pub mod series;
pub mod signin;
pub mod stream;
pub mod telemetry;
pub mod token;
pub mod ui;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Body as _, Bytes, Incoming};
use hyper::{Request as HttpRequest, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use mfdk_describe::codec;
use mfdk_describe::describe::Ui;
use mfdk_describe::vocab::{Type, from_vocabulary};
use mfdk_replica::entry::{
    CommandDigest, CommandId, Late, MAX_ENVELOPE, Principal, Request, Requested, Via,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::{Instant, timeout};

pub use hyper::header::{self, HeaderMap};
pub use hyper::{Method, Uri};
pub use problem::Problem;

/// The most commands one connection may have unanswered.
pub const IN_FLIGHT: usize = 64;

/// The connections served at once, streams included; another is closed
/// unanswered.
pub const CONNECTIONS: usize = 256;

/// The most of [`CONNECTIONS`] that streams may hold, so that commands,
/// sign-in and reads still get one.
pub const STREAMS: usize = CONNECTIONS / 4 * 3;

/// The shortest time between two log lines about one full [`Limit`].
const FULL_EVERY: Duration = Duration::from_secs(10);

/// How long a connection may go without a request being served, and how
/// long a request may take to send its body.
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// How long a connection past [`TIMEOUT`] may take to close.
const CLOSE: Duration = Duration::from_secs(5);

/// The longest `Idempotency-Key`.
pub const MAX_KEY: usize = 256;

/// Locks `m`, also after a holder panicked: each write under these locks
/// leaves what they hold whole.
fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `id` as 32 lowercase hex digits.
pub fn id_string(id: CommandId) -> String {
    id.0.iter().map(|b| format!("{b:02x}")).collect()
}

/// 32 lowercase hex digits as an id.
pub fn parse_id(s: &str) -> Option<CommandId> {
    let s = s.as_bytes();
    if s.len() != 32 || !s.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut id = [0; 16];
    for (i, pair) in s.chunks(2).enumerate() {
        id[i] = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(CommandId(id))
}

/// Where a command is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Admitted, its apply point not yet passed.
    Scheduled,
    /// The reducer changed the state.
    Applied,
    /// The reducer left the state as it was.
    Unchanged,
    /// The reducer refused it.
    Failed,
    /// A cancel removed it.
    Cancelled,
    /// It would have applied after it expired.
    Expired,
    /// A decision voided it, for the record's reason.
    Voided,
}

impl Status {
    /// The status as records and queries write it.
    pub fn name(self) -> &'static str {
        openapi::STATUSES[self as usize]
    }
}

/// What the API answers about a command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub id: CommandId,
    pub name: String,
    pub status: Status,
    /// What the request asked for.
    pub requested: Requested,
    /// The apply point, once stamped, in TAI ns.
    pub apply_at: Option<u64>,
    /// How far past the requested instant the apply point lies, in ns.
    pub late_by: u64,
    pub restamps: u8,
    /// Why it failed or was voided.
    pub reason: Option<String>,
    /// The idempotency key it was sent under.
    pub idem: Option<String>,
    /// The log index of the entry that admitted it.
    pub revision: Option<u64>,
    /// The latest instant a cancel can still take it out, in TAI ns: an
    /// estimate, its apply point less the lead it was stamped with.
    pub cancellable_until: Option<u64>,
}

impl Record {
    /// The record as the API answers it.
    pub fn json(&self) -> Value {
        let mut activation = activation::render(self.requested);
        activation["activation_time"] = json!(self.apply_at.map(activation::format_time));
        let mut record = json!({
            "id": id_string(self.id),
            "name": self.name,
            "status": self.status.name(),
            "activation": activation,
            "late_by": self.late_by,
            "restamps": self.restamps,
        });
        if let Some(reason) = &self.reason {
            record["reason"] = json!(reason);
        }
        if let Some(idem) = &self.idem {
            record["idem"] = json!(idem);
        }
        if let Some(revision) = self.revision {
            record["revision"] = json!(revision);
        }
        if let Some(t) = self.cancellable_until {
            record["cancellable_until"] = json!(activation::format_time(t));
        }
        record
    }
}

/// A position in the history of a replica's view, as `GET /state` answers
/// it and its `min_cursor` takes it; a client holds it as an opaque
/// string. A later view of the same history has a cursor that reaches it;
/// two equal cursors name equal views; a cursor of another history names
/// nothing in this one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    /// The history: the log's group epoch, new whenever a log starts
    /// fresh.
    pub epoch: u64,
    /// Where in it: the boundary the view last changed at, the apply
    /// point of a command, of a fault Void or of an input's liveness
    /// change.
    pub at: u64,
    /// The view's hash.
    pub hash: u64,
}

impl Cursor {
    /// The cursor `text` writes, if it is one.
    pub fn parse(text: &str) -> Option<Cursor> {
        let field = |i: usize| {
            let digits = text.get(16 * i..16 * (i + 1))?;
            digits
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                .then(|| u64::from_str_radix(digits, 16).ok())?
        };
        (text.len() == 48).then_some(())?;
        Some(Cursor {
            epoch: field(0)?,
            at: field(1)?,
            hash: field(2)?,
        })
    }
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:016x}{:016x}{:016x}", self.epoch, self.at, self.hash)
    }
}

/// One change of the view, as the stream sends it.
#[derive(Clone, Debug, PartialEq)]
pub struct Delta {
    /// The cursor of the view it made.
    pub cursor: Cursor,
    /// The RFC 6902 operations that turn the view before it into that view.
    pub ops: Vec<Value>,
    /// The commands whose apply point it is at.
    pub entries: Vec<CommandId>,
}

/// What the API serves from: the replica that received a request, which
/// takes a command to the log and reads the state, the records, the
/// clock and the set.
pub trait Backend: Send + Sync + 'static {
    /// Takes `request` to the log and answers with its record: at once
    /// when it is scheduled, or `respond_async` asks so, and once the
    /// reducer applied it otherwise.
    fn submit(
        &self,
        request: Request,
        respond_async: bool,
    ) -> impl Future<Output = Result<Record, Problem>> + Send;

    /// Follows the command of `record` until the output flow consumers
    /// read holds the tick that carries its effect: its record then, and
    /// `true`. `false` for one that was refused, or is still not on air
    /// 2 s later. Not called for one that is still scheduled, so a wait
    /// never lasts until an instant its sender chose.
    fn observed(&self, record: Record) -> impl Future<Output = (Record, bool)> + Send;

    /// Cancels command `id`, sent by `principal` under the idempotency
    /// key `key`, and answers with the target's record.
    fn cancel(
        &self,
        id: CommandId,
        principal: Principal,
        key: Option<String>,
    ) -> impl Future<Output = Result<Record, Problem>> + Send;

    /// The record of command `id`.
    fn record(&self, id: CommandId) -> Option<Record>;

    /// The records with `status`, of commands setting `key`.
    fn records(&self, status: Option<&str>, key: Option<&str>) -> Vec<Record>;

    /// The view and its cursor once the replica's view reached
    /// `min_cursor`: at once for a cursor of another history.
    fn state(
        &self,
        min_cursor: Option<Cursor>,
    ) -> impl Future<Output = Result<Value, Problem>> + Send;

    /// The view's changes after `cursor`, oldest first, if the replica
    /// holds it: the view it names is where the replica's changes start
    /// or one of them; `None` asks for a snapshot.
    fn since(&self, cursor: &Cursor) -> Option<Vec<Delta>>;

    /// Changes whenever the view changes or starts afresh.
    fn steps(&self) -> watch::Receiver<u64>;

    /// The fields of a stream's `welcome`: the replica and its clock.
    fn welcome(&self) -> Value;

    /// What admission holds once it took the log through its index, the
    /// pending commands if `pending`. Every change of the view their
    /// applies made is in [`Backend::since`] by then.
    fn admission(&self, pending: bool) -> Admission;

    /// Changes whenever admission takes a command or one is settled.
    fn admitted(&self) -> watch::Receiver<u64>;

    /// The fields of a stream's `status`. While `leaving` is `true` a
    /// stream closes 1001 and a new one 4005.
    fn status(&self) -> Value;

    /// The clock, the fence point, the stamping floor and the lead.
    fn time(&self) -> Value;

    /// The set and its leader, each node id in decimal as a string.
    fn replicas(&self) -> Value;
}

/// What a replica's admission holds once it took the log through `log`.
#[derive(Clone, Debug, Default)]
pub struct Admission {
    /// The log index of the last entry taken.
    pub log: u64,
    /// Each command this build declares, and whether requests for it are
    /// admitted: an `EnableCommands` entry for its digest committed.
    pub enabled: BTreeMap<String, bool>,
    /// The client commands still to apply, by apply point, when asked
    /// for.
    pub pending: Vec<Pending>,
}

/// A client command admitted and still to apply.
#[derive(Clone, Debug)]
pub struct Pending {
    pub id: CommandId,
    pub name: String,
    /// Its arguments, encoded as the command's declared type encodes them.
    pub args: Vec<u8>,
    /// Its apply point, in TAI ns.
    pub apply_at: u64,
    /// The JSON Pointers it sets.
    pub keys: Vec<String>,
    pub record: Record,
}

/// A command as the API checks a request for it.
struct Declared {
    args: Type,
    digest: CommandDigest,
    schema: jsonschema::Validator,
    /// The late policy it declares, for a request that names none.
    late: Late,
    /// The role it is declared for.
    role: String,
}

/// The documents the API serves and the checks of each command, built
/// once from the descriptor.
pub struct Api {
    openapi: Value,
    asyncapi: Value,
    /// The answers of openapi.json, asyncapi.json and describe.
    documents: [Bytes; 3],
    commands: BTreeMap<String, Declared>,
    authenticate: Authenticate,
    ui: Option<ui::Site>,
    streams: series::Streams,
    counted: series::Commands,
    /// The highest rate of each telemetry topic the function declares.
    telemetry: BTreeMap<String, u64>,
    latest: telemetry::Latest,
    /// The slot a telemetry message names.
    slot: u32,
    /// Where audit records go.
    audit: fn(Value),
}

/// The 32 bytes of a `sha256:` digest of 64 lowercase hex digits.
pub fn digest(s: &str) -> Option<CommandDigest> {
    let hex = s.strip_prefix("sha256:")?;
    let id = parse_id(hex.get(..32)?)?;
    let rest = parse_id(hex.get(32..)?)?;
    let mut d = [0; 32];
    d[..16].copy_from_slice(&id.0);
    d[16..].copy_from_slice(&rest.0);
    Some(d)
}

impl Api {
    /// The API of the component named `component` of `descriptor`, whose
    /// digest is `digest`, taking writes only from whom `authenticate`
    /// establishes.
    pub fn new(
        descriptor: &Value,
        component: &str,
        digest: &str,
        authenticate: Authenticate,
    ) -> Result<Api, String> {
        let c = descriptor["components"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|c| c["name"] == component)
            .ok_or_else(|| format!("no component {component}"))?;
        let (openapi, schemas) = openapi::document(descriptor, c)?;
        let topics = descriptor["telemetry"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let asyncapi = asyncapi::document(&openapi, &schemas, &topics)?;
        let types = descriptor["types"].as_object().cloned().unwrap_or_default();
        let mut commands = BTreeMap::new();
        for (name, entry) in c["commands"].as_object().into_iter().flatten() {
            let args = from_vocabulary(&json!({"struct": entry["args"]}), &types)?;
            let digest = entry["digest"]
                .as_str()
                .and_then(self::digest)
                .ok_or_else(|| format!("command {name} has no digest"))?;
            let schema = jsonschema::draft202012::new(&schemas[name])
                .map_err(|e| format!("command {name}: {e}"))?;
            let late = match entry["timing"]["late"].as_str() {
                Some("reject") => Late::Reject,
                _ => Late::Earliest,
            };
            let role = entry["role"].as_str().unwrap_or("operator").to_owned();
            commands.insert(
                name.clone(),
                Declared {
                    args,
                    digest,
                    schema,
                    late,
                    role,
                },
            );
        }
        let describe = openapi::describe(c, digest, &schemas, &topics);
        Ok(Api {
            documents: [&openapi, &asyncapi, &describe].map(|d| Bytes::from(d.to_string())),
            openapi,
            asyncapi,
            commands,
            authenticate,
            ui: None,
            streams: series::Streams::default(),
            counted: series::Commands::default(),
            telemetry: topics
                .iter()
                .filter_map(|(name, t)| Some((name.clone(), t["maxHz"].as_u64()?)))
                .collect(),
            latest: telemetry::Latest::new(),
            slot: 0,
            audit: |r| mfdk_obs::log::audit("command", r),
        })
    }

    /// Reports the view streams to `streams` and the commands it refuses
    /// to `commands`.
    pub fn reporting(mut self, streams: series::Streams, commands: series::Commands) -> Api {
        self.streams = streams;
        self.counted = commands;
        self
    }

    /// Sends the declared telemetry topics on the view streams from
    /// `latest`, as those of the engine of slot `slot`.
    pub fn publishing(mut self, slot: u32, latest: telemetry::Latest) -> Api {
        self.slot = slot;
        self.latest = latest;
        self
    }

    /// Serves the UI of `declared`, if any, at `/`. A directory that is
    /// missing or a UI without an `index.html` is an error.
    pub fn with_ui(mut self, declared: Option<(&Ui, Option<&str>)>) -> Result<Api, String> {
        self.ui = declared
            .map(|(ui, csp)| ui::Site::new(ui, csp))
            .transpose()?;
        Ok(self)
    }

    /// The OpenAPI document.
    pub fn openapi(&self) -> &Value {
        &self.openapi
    }

    /// The AsyncAPI document.
    pub fn asyncapi(&self) -> &Value {
        &self.asyncapi
    }

    /// The request for the command `name` with JSON `body`, under the
    /// idempotency key `key`, sent by `principal`: none is refused, and so
    /// is one without the command's declared role, or without `preempt`
    /// for a request that preempts.
    pub fn request(
        &self,
        name: &str,
        body: &[u8],
        key: Option<String>,
        principal: Option<Principal>,
    ) -> Result<Request, Problem> {
        let principal = principal.ok_or_else(|| Problem::new("unauthenticated"))?;
        let command = self
            .commands
            .get(name)
            .ok_or_else(|| Problem::new("not_found").detail(format!("no command {name}")))?;
        let principal = authorised(Some(principal), &command.role)?;
        let body: Value = serde_json::from_slice(body)
            .map_err(|e| Problem::new("malformed").detail(e.to_string()))?;
        let errors: Vec<Value> = command
            .schema
            .iter_errors(&body)
            .take(8)
            .map(|e| json!({"pointer": e.instance_path().to_string(), "message": e.to_string()}))
            .collect();
        if !errors.is_empty() {
            return Err(Problem::new("schema").with("errors", json!(errors)));
        }
        let schema = |detail: String| Problem::new("schema").detail(detail);
        let args =
            codec::encode(&command.args, &body["args"]).map_err(|e| schema(e.to_string()))?;
        let requested = activation::requested(body.get("activation")).map_err(schema)?;
        let expires = match body["expires"].as_str() {
            Some(t) => Some(
                activation::parse_time(t).ok_or_else(|| schema("expires is no instant".into()))?,
            ),
            None => None,
        };
        let preempt = body["preempt"].as_bool().unwrap_or(false);
        if preempt && !holds(&principal, PREEMPT_ROLE) {
            return Err(Problem::new("forbidden").detail("preempt needs the preempt role"));
        }
        Ok(Request {
            key,
            principal,
            name: name.to_owned(),
            digest: command.digest,
            args,
            requested,
            late: match body["late"].as_str() {
                Some("reject") => Late::Reject,
                Some(_) => Late::Earliest,
                None => command.late,
            },
            expires,
            preempt,
        })
    }

    async fn handle<B: Backend>(
        &self,
        backend: &B,
        in_flight: &AtomicUsize,
        req: HttpRequest<Incoming>,
    ) -> Response<Full<Bytes>> {
        let path = req.uri().path().to_owned();
        let query = req.uri().query().unwrap_or_default().to_owned();
        if path.starts_with("/auth/")
            && let Some(answer) = self
                .authenticate
                .sign_in(req.method(), req.uri(), req.headers())
        {
            return answer.await;
        }
        let Some(rest) = path.strip_prefix("/api/v1/") else {
            let Some(ui) = &self.ui else {
                return problem(&Problem::new("not_found"));
            };
            // A `+` is itself in a path, unlike in a query.
            let Some(path) = signin::unescape(&path.replace('+', "%2B")) else {
                return problem(&malformed("the path"));
            };
            let path = path.trim_start_matches('/');
            return match path.split('/').next() {
                Some("api" | "auth") => problem(&Problem::new("not_found")),
                _ => ui.answer(req.method(), path, req.headers()),
            };
        };
        let method = req.method().clone();
        let get = |allowed: bool, value: Value| match allowed {
            true => json_response(200, &value),
            false => not_allowed("GET"),
        };
        // Shared by every answer, so unread ones hold no copy.
        let document = |body: &Bytes| match method == Method::GET {
            true => response(200, "application/json", body.clone()),
            false => not_allowed("GET"),
        };
        let is_get = method == Method::GET;
        let mut viewer = None;
        if is_get {
            let principal = self.authenticate.principal(&method, req.headers()).await;
            match authorised(principal, VIEWER_ROLE) {
                Ok(p) => viewer = Some(p),
                Err(p) => return problem(&p),
            }
        }
        match rest {
            "openapi.json" => document(&self.documents[0]),
            "asyncapi.json" => document(&self.documents[1]),
            "describe" => document(&self.documents[2]),
            "time" => get(is_get, backend.time()),
            "replicas" => get(is_get, backend.replicas()),
            "state" if is_get => {
                let min_cursor = match param(&query, "min_cursor") {
                    Ok(None) => None,
                    Ok(Some(c)) => match Cursor::parse(&c) {
                        Some(c) => Some(c),
                        None => return problem(&malformed("min_cursor")),
                    },
                    Err(p) => return problem(&p),
                };
                match backend.state(min_cursor).await {
                    Ok(state) => json_response(200, &state),
                    Err(p) => problem(&p),
                }
            }
            "state" => not_allowed("GET"),
            "commands" if is_get => {
                let (status, key) = match (param(&query, "status"), param(&query, "key")) {
                    (Ok(status), Ok(key)) => (status, key),
                    (Err(p), _) | (_, Err(p)) => return problem(&p),
                };
                if status
                    .as_deref()
                    .is_some_and(|s| !openapi::STATUSES.contains(&s))
                {
                    return problem(&malformed("status"));
                }
                let records: Vec<Value> = backend
                    .records(status.as_deref(), key.as_deref())
                    .iter()
                    .map(Record::json)
                    .collect();
                json_response(200, &json!(records))
            }
            "commands" => not_allowed("GET"),
            _ => match rest.strip_prefix("commands/") {
                Some(target) => {
                    // A GET was checked above, and each check counts.
                    let principal = match viewer {
                        None => self.authenticate.principal(&method, req.headers()).await,
                        viewer => viewer,
                    };
                    self.command(backend, in_flight, req, target, principal)
                        .await
                }
                None => problem(&Problem::new("not_found")),
            },
        }
    }

    /// `GET /commands/{id}`, `POST /commands/{id}:cancel` or `POST
    /// /commands/{name}`; each POST past its role checks leaves an audit
    /// record, one refused 401 or 403 an `auth.refused` line.
    async fn command<B: Backend>(
        &self,
        backend: &B,
        in_flight: &AtomicUsize,
        req: HttpRequest<Incoming>,
        target: &str,
        principal: Option<Principal>,
    ) -> Response<Full<Bytes>> {
        let method = req.method().clone();
        let who = principal.clone();
        let mut audit = None;
        let response = self
            .answer(backend, in_flight, req, target, principal, &mut audit)
            .await;
        let status = response.status().as_u16();
        if let Some(audit) = audit {
            let body = response.body().clone().collect().await;
            let body = body.map(|b| b.to_bytes()).unwrap_or_default();
            let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
            audit.answered(status, &body);
        } else {
            refused(&method, target, who.as_ref(), status);
        }
        response
    }

    /// The submission of `name` with `body`, as [`Api::request`] checks
    /// it, and its audit record, begun once its role and preempt checks
    /// passed.
    fn submission(
        &self,
        name: &str,
        body: &[u8],
        key: Option<String>,
        principal: Option<Principal>,
    ) -> Result<(Request, Audit), Problem> {
        if body.len() > MAX_ENVELOPE {
            return Err(Problem::new("too_large"));
        }
        let request = self.request(name, body, key, principal)?;
        let audit = Audit::begin(name, &request.principal, self.audit);
        Ok((request, audit))
    }

    /// The sender of a cancel of `target`, once it holds the role a cancel
    /// needs, and the cancel's audit record.
    fn cancelling(
        &self,
        target: &str,
        principal: Option<Principal>,
    ) -> Result<(Principal, Audit), Problem> {
        let principal = authorised(principal, CANCEL_ROLE)?;
        let audit = Audit::begin(target, &principal, self.audit);
        Ok((principal, audit))
    }

    async fn answer<B: Backend>(
        &self,
        backend: &B,
        in_flight: &AtomicUsize,
        req: HttpRequest<Incoming>,
        target: &str,
        principal: Option<Principal>,
        audit: &mut Option<Audit>,
    ) -> Response<Full<Bytes>> {
        let method = req.method().clone();
        let wait = param(req.uri().query().unwrap_or_default(), "wait");
        let key = match req.headers().get("idempotency-key").map(|k| k.to_str()) {
            None => None,
            Some(Ok(k)) if !k.is_empty() && k.len() <= MAX_KEY => Some(k.to_owned()),
            Some(_) => {
                return problem(&Problem::new("malformed").detail("Idempotency-Key"));
            }
        };
        if let Some(id) = target.strip_suffix(":cancel") {
            if method != Method::POST {
                return not_allowed("POST");
            }
            let Some(id) = parse_id(id) else {
                return problem(&Problem::new("malformed").detail("no command id"));
            };
            let principal = match self.cancelling(target, principal) {
                Ok((principal, begun)) => {
                    *audit = Some(begun);
                    principal
                }
                Err(p) => return problem(&p),
            };
            let Some(_slot) = Slot::take(in_flight) else {
                return problem(&Problem::new("too_many_in_flight"));
            };
            return match backend.cancel(id, principal, key).await {
                Ok(record) => json_response(200, &record.json()),
                Err(p) => problem(&p),
            };
        }
        if method == Method::GET {
            return match parse_id(target).and_then(|id| backend.record(id)) {
                Some(record) => json_response(200, &record.json()),
                None => problem(&Problem::new("not_found")),
            };
        }
        if method != Method::POST {
            return not_allowed("GET, POST");
        }
        let problem = |p: &Problem| {
            self.counted.refused(target, p);
            problem(p)
        };
        let observe = match wait.as_ref().map(Option::as_deref) {
            Ok(None) => false,
            Ok(Some("observed")) => true,
            _ => return problem(&malformed("wait")),
        };
        let respond_async = req
            .headers()
            .get_all("prefer")
            .iter()
            .any(|p| p.to_str().is_ok_and(|p| p.contains("respond-async")));
        let Some(_slot) = Slot::take(in_flight) else {
            return problem(&Problem::new("too_many_in_flight"));
        };
        let body = Limited::new(req.into_body(), MAX_ENVELOPE).collect();
        let body = match timeout(TIMEOUT, body).await {
            Ok(Ok(body)) => body.to_bytes(),
            Ok(Err(e)) if e.downcast_ref::<LengthLimitError>().is_some() => {
                return problem(&Problem::new("too_large"));
            }
            Ok(Err(e)) => return problem(&Problem::new("malformed").detail(e.to_string())),
            Err(_) => return problem(&Problem::new("malformed").detail("the body took too long")),
        };
        let request = match self.submission(target, &body, key, principal) {
            Ok((request, begun)) => {
                *audit = Some(begun);
                request
            }
            Err(p) => return problem(&p),
        };
        let record = match backend.submit(request, respond_async).await {
            Ok(record) => record,
            Err(p) => return problem(&p),
        };
        let (record, observed) = match observe {
            true if record.status == Status::Scheduled => (record, Some(false)),
            true => {
                let (record, observed) = backend.observed(record).await;
                (record, Some(observed))
            }
            false => (record, None),
        };
        let mut body = record.json();
        if let Some(observed) = observed {
            body["observed"] = json!(observed);
        }
        // It was taken, so what became of it is counted where it applies.
        let refused = |code| {
            let mut p = Problem::new(code).with("record", body.clone());
            if let Some(reason) = &record.reason {
                p = p.detail(reason.clone());
            }
            self::problem(&p)
        };
        let status = match record.status {
            Status::Scheduled => 202,
            Status::Applied | Status::Unchanged if observed == Some(false) => 202,
            Status::Failed => return refused("refused_at_apply"),
            Status::Expired => return refused("expired"),
            _ => 200,
        };
        let mut response = json_response(status, &body);
        let location = format!("/api/v1/commands/{}", id_string(record.id));
        if let Ok(location) = header::HeaderValue::from_str(&location) {
            response.headers_mut().insert(header::LOCATION, location);
        }
        response
    }
}

/// The roles a command can be declared for, each holding those before it.
const ROLES: [&str; 3] = ["viewer", "operator", "admin"];

/// The role a cancel needs.
const CANCEL_ROLE: &str = "operator";

/// The role every read needs.
const VIEWER_ROLE: &str = "viewer";

/// The role a request that preempts a lock needs beside the command's.
const PREEMPT_ROLE: &str = "preempt";

/// Writes the [`refusal`] of a command request answered `status`, if it
/// is one.
fn refused(method: &Method, target: &str, principal: Option<&Principal>, status: u16) {
    if let Some(line) = refusal(method, target, principal, status) {
        mfdk_obs::log::log(
            mfdk_obs::log::events::AUTH_REFUSED,
            "a command request refused for its identity or role",
            line,
        );
    }
}

/// The `auth.refused` line of a command request answered `status`: a
/// request refused 401 or 403 for its identity or role leaves one, under
/// the event rate limit, and no audit record, so a client cannot flood
/// the audit log.
fn refusal(
    method: &Method,
    target: &str,
    principal: Option<&Principal>,
    status: u16,
) -> Option<Value> {
    if !matches!(status, 401 | 403) {
        return None;
    }
    let mut line = json!({"method": method.as_str(), "target": target, "status": status});
    if let Some(p) = principal {
        line["issuer"] = json!(p.iss);
        line["subject"] = json!(p.sub);
        line["roles"] = json!(p.roles);
    }
    Some(line)
}

/// The audit record of one command submission, written once: with its
/// answer, or with the outcome `abandoned` when the request ends first,
/// as when its client goes away. Its outcome is what the client was
/// answered, not whether the command committed.
pub struct Audit {
    record: Option<Value>,
    write: fn(Value),
}

impl Audit {
    /// Starts the record of a submission to `target` by `principal`,
    /// which `write` writes.
    pub fn begin(target: &str, principal: &Principal, write: fn(Value)) -> Audit {
        Audit {
            record: Some(json!({
                "target": target,
                "issuer": principal.iss,
                "subject": principal.sub,
                "client": principal.client_id,
                "roles": principal.roles,
            })),
            write,
        }
    }

    /// With the field `name`, beside those every record has.
    pub fn with(mut self, name: &str, value: Value) -> Audit {
        if let Some(r) = &mut self.record {
            r[name] = value;
        }
        self
    }

    /// Writes the record, answered `status` with `body`: a record's status
    /// or a problem's code is its outcome.
    pub fn answered(mut self, status: u16, body: &Value) {
        if let Some(mut r) = self.record.take() {
            r["id"] = body["id"].clone();
            r["status"] = json!(status);
            r["outcome"] = json!(body["status"].as_str().or(body["code"].as_str()));
            (self.write)(r);
        }
    }
}

impl Drop for Audit {
    fn drop(&mut self) {
        if let Some(mut r) = self.record.take() {
            r["outcome"] = json!("abandoned");
            (self.write)(r);
        }
    }
}

/// What an [`Authenticator`] answers with, later.
pub type Answer<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Says who sent a request and serves sign-in.
pub trait Authenticator: Send + Sync + 'static {
    /// The sender of a request with `method` and `headers`, once its
    /// identity is established; `None` otherwise.
    fn principal<'a>(
        &'a self,
        method: &'a Method,
        headers: &'a header::HeaderMap,
    ) -> Answer<'a, Option<Principal>>;

    /// The answer to a request with `method` for `uri` under `/auth/`,
    /// or `None` where no sign-in is served.
    fn sign_in<'a>(
        &'a self,
        method: &'a Method,
        uri: &'a Uri,
        headers: &'a header::HeaderMap,
    ) -> Option<Answer<'a, Response<Full<Bytes>>>> {
        let _ = (method, uri, headers);
        None
    }

    /// Whether sign-in is off: every answer then carries
    /// [`AUTH_HEADER`] `off`.
    fn off(&self) -> bool {
        false
    }
}

/// The header naming that sign-in is off.
pub const AUTH_HEADER: &str = "mfdk-auth";

/// Sign-in off: every request is the admin's.
pub struct Off;

impl Authenticator for Off {
    fn principal<'a>(
        &'a self,
        _: &'a Method,
        _: &'a header::HeaderMap,
    ) -> Answer<'a, Option<Principal>> {
        Box::pin(std::future::ready(Some(Principal {
            sub: "anonymous".into(),
            roles: vec!["admin".into()],
            ..Principal::default()
        })))
    }

    fn off(&self) -> bool {
        true
    }
}

/// A function of the headers alone, which serves no sign-in.
impl<F> Authenticator for F
where
    F: Fn(&header::HeaderMap) -> Option<Principal> + Send + Sync + 'static,
{
    fn principal<'a>(
        &'a self,
        _: &'a Method,
        headers: &'a header::HeaderMap,
    ) -> Answer<'a, Option<Principal>> {
        Box::pin(std::future::ready(self(headers)))
    }
}

/// The [`Authenticator`] of an [`Api`].
pub type Authenticate = Arc<dyn Authenticator>;

/// Whether `principal` holds `role`, or a role that holds it.
fn holds(principal: &Principal, role: &str) -> bool {
    let rank = |r: &str| ROLES.iter().position(|x| *x == r);
    principal.roles.iter().any(|r| match (rank(r), rank(role)) {
        (Some(has), Some(needs)) => has >= needs,
        _ => r == role,
    })
}

/// `principal`, sent over HTTP, if there is one and it holds `role`.
fn authorised(principal: Option<Principal>, role: &str) -> Result<Principal, Problem> {
    let mut principal = principal.ok_or_else(|| Problem::new("unauthenticated"))?;
    if !holds(&principal, role) {
        return Err(Problem::new("forbidden").detail(format!("{role} needed")));
    }
    principal.via = Via::Http;
    Ok(principal)
}

/// One unanswered command on a connection, released when dropped.
struct Slot<'a>(&'a AtomicUsize);

impl<'a> Slot<'a> {
    fn take(in_flight: &'a AtomicUsize) -> Option<Slot<'a>> {
        let taken = in_flight.fetch_add(1, Ordering::AcqRel);
        let slot = Slot(in_flight);
        (taken < IN_FLIGHT).then_some(slot)
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn malformed(detail: &str) -> Problem {
    Problem::new("malformed").detail(detail)
}

/// The value of the query parameter `name`, percent-decoded, if the query
/// has it; one that does not decode is malformed.
fn param(query: &str, name: &str) -> Result<Option<String>, Problem> {
    let mut pairs = query.split('&').filter_map(|p| p.split_once('='));
    pairs
        .find(|(k, _)| *k == name)
        .map(|(_, v)| signin::unescape(v).ok_or_else(|| malformed(name)))
        .transpose()
}

fn json_response(status: u16, body: &Value) -> Response<Full<Bytes>> {
    respond(status, "application/json", body)
}

pub(crate) fn problem(p: &Problem) -> Response<Full<Bytes>> {
    let mut response = respond(p.status(), "application/problem+json", &p.body());
    if p.retryable() {
        // A replica not serving yet may serve on the next attempt.
        let after = if p.code() == "not_serving" { "0" } else { "1" };
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, header::HeaderValue::from_static(after));
    }
    response
}

pub(crate) fn not_allowed(allow: &'static str) -> Response<Full<Bytes>> {
    let mut response = problem(&Problem::new("method_not_allowed"));
    response
        .headers_mut()
        .insert(header::ALLOW, header::HeaderValue::from_static(allow));
    response
}

fn respond(status: u16, content_type: &'static str, body: &Value) -> Response<Full<Bytes>> {
    response(status, content_type, body.to_string().into())
}

/// Leaves out the body of an answer to HEAD and keeps its length: hyper
/// drops it on HTTP/1.1 alone, and an HTTP/2 client resets the stream.
fn headers_only(response: &mut Response<Full<Bytes>>) {
    let length = response.body().size_hint().exact().unwrap_or(0);
    if length > 0 {
        (response.headers_mut()).insert(header::CONTENT_LENGTH, length.into());
        *response.body_mut() = Full::default();
    }
}

fn response(status: u16, content_type: &'static str, body: Bytes) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(body));
    *response.status_mut() = hyper::StatusCode::from_u16(status).unwrap_or_default();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(content_type),
    );
    response
}

/// How many of `what` are served at once.
pub(crate) struct Limit {
    what: &'static str,
    max: usize,
    free: Arc<Semaphore>,
    /// When it was last logged as full.
    logged: Mutex<Option<Instant>>,
}

impl Limit {
    fn new(what: &'static str, max: usize) -> Limit {
        Limit {
            what,
            max,
            free: Arc::new(Semaphore::new(max)),
            logged: Mutex::new(None),
        }
    }

    /// Room for one more until dropped; `None`, and a log line, when full.
    pub(crate) fn take(&self) -> Option<OwnedSemaphorePermit> {
        let permit = self.free.clone().try_acquire_owned().ok();
        if permit.is_none() && self.due(Instant::now()) {
            mfdk_obs::log::log(
                mfdk_obs::log::events::COMMAND_API_FULL,
                "the command API refuses more until one ends",
                json!({"limit": self.what, "max": self.max}),
            );
        }
        permit
    }

    /// Whether a refusal at `now` is logged: the first, then one every
    /// [`FULL_EVERY`].
    fn due(&self, now: Instant) -> bool {
        let mut logged = self.logged.lock().unwrap_or_else(|e| e.into_inner());
        let due = logged.is_none_or(|at| now.duration_since(at) >= FULL_EVERY);
        if due {
            *logged = Some(now);
        }
        due
    }
}

/// A request being served, counted until dropped.
struct Serving(Arc<watch::Sender<usize>>);

impl Serving {
    fn begin(serving: &Arc<watch::Sender<usize>>) -> Serving {
        serving.send_modify(|n| *n += 1);
        Serving(serving.clone())
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

/// Returns once no request was served for [`TIMEOUT`].
async fn idle(mut serving: watch::Receiver<usize>) {
    loop {
        let none = *serving.borrow_and_update() == 0;
        let change = serving.changed();
        if !none {
            let _ = change.await;
        } else if timeout(TIMEOUT, change).await.is_err() {
            return;
        }
    }
}

/// Answers the API on every connection `listener` accepts, HTTP/1.1 or
/// HTTP/2, up to [`CONNECTIONS`] at once, [`STREAMS`] of them streams. A
/// failed accept, such as one out of file descriptors, is logged and
/// retried after [`BACKOFF`]. A connection that serves no request for
/// [`TIMEOUT`] is closed; one upgraded to a stream is kept by the
/// stream's own pings instead.
///
/// [`BACKOFF`]: mfdk_obs::ops::BACKOFF
pub async fn serve<B: Backend>(
    listener: TcpListener,
    api: Arc<Api>,
    backend: Arc<B>,
) -> std::io::Result<()> {
    let connections = Limit::new("connections", CONNECTIONS);
    let streams = Arc::new(Limit::new("streams", STREAMS));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                mfdk_obs::log::log(
                    mfdk_obs::log::events::COMMAND_API_ACCEPT_FAILED,
                    &format!("command API: accept: {e}"),
                    Value::Null,
                );
                tokio::time::sleep(mfdk_obs::ops::BACKOFF).await;
                continue;
            }
        };
        let Some(permit) = connections.take() else {
            continue;
        };
        let permit = Arc::new(permit);
        let (api, backend, streams) = (api.clone(), backend.clone(), streams.clone());
        let in_flight = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            let serving = Arc::new(watch::channel(0).0);
            let idle = idle(serving.subscribe());
            let service = hyper::service::service_fn(move |req: HttpRequest<Incoming>| {
                let (api, backend, in_flight) = (api.clone(), backend.clone(), in_flight.clone());
                let (permit, streams) = (permit.clone(), streams.clone());
                let served = Serving::begin(&serving);
                async move {
                    let _served = served;
                    let head = req.method() == Method::HEAD;
                    let mut response = if req.uri().path() == "/api/v1/ws" {
                        stream::upgrade(api.clone(), backend, req, permit, streams)
                    } else {
                        api.handle(&*backend, &in_flight, req).await
                    };
                    if head {
                        headers_only(&mut response);
                    }
                    if api.authenticate.off() {
                        let off = header::HeaderValue::from_static("off");
                        response.headers_mut().insert(AUTH_HEADER, off);
                    }
                    Ok::<_, Infallible>(response)
                }
            });
            let builder = auto::Builder::new(TokioExecutor::new());
            let connection = builder.serve_connection_with_upgrades(TokioIo::new(stream), service);
            tokio::pin!(connection);
            tokio::select! {
                _ = connection.as_mut() => return,
                () = idle => connection.as_mut().graceful_shutdown(),
            }
            let _ = timeout(CLOSE, connection).await;
        });
    }
}

#[cfg(test)]
mod tests;
