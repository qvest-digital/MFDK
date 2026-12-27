//! The API over a socket: routes, statuses, problem bodies, and the cap
//! on unanswered commands per HTTP/2 connection. A deadline only ends a
//! stuck test.

mod common;
mod metrics;

use metrics::{checks, series};

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Request as HttpRequest, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use mfdk_api::stream::{MAX_MESSAGE, PING};
use mfdk_api::telemetry::Published;
use mfdk_api::{
    Admission, Api, Backend, CONNECTIONS, Cursor, Delta, IN_FLIGHT, Pending, Problem, Record,
    STREAMS, Status, TIMEOUT, serve,
};
use mfdk_describe::describe::Ui;
use mfdk_replica::entry::{CommandId, MAX_ENVELOPE, Principal, Request, Requested};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite::Message;

const DESCRIPTOR: &str = include_str!("../../../examples/timecode/mfdk.descriptor.json");
const DEADLINE: Duration = Duration::from_secs(20);
const CURSOR: &str = "00000000000000070000000000000064000000000000abcd";

/// Schedules absolute requests, applies immediate ones, refuses `locked`
/// for `set_user_bits`, and holds a submit until `gate` gives a permit.
#[derive(Default)]
struct Fake {
    gate: Option<Arc<Semaphore>>,
    arrived: AtomicUsize,
    seen: Mutex<Vec<(Request, bool)>>,
    cursor: Mutex<Option<Option<Cursor>>>,
    /// The view's changes after [`CURSOR`], which [`Backend::since`]
    /// answers from, and the count of their pushes.
    deltas: Mutex<Vec<Delta>>,
    steps: tokio::sync::watch::Sender<u64>,
    cancel_keys: Mutex<Vec<Option<String>>>,
    leaving: AtomicBool,
    admission: Mutex<Admission>,
    admitted: tokio::sync::watch::Sender<u64>,
    /// Records of commands no longer pending, by id.
    settled: Mutex<Vec<Record>>,
    /// How a command submitted ended, in place of applied or scheduled.
    ended: Option<Status>,
    /// Whether a command waited for gets on air.
    on_air: bool,
}

/// The view of the timecode example at its defaults, before a command.
fn view() -> Value {
    json!({
        "state": {"at": 0, "mode": 0, "tc_frames": 0, "user_bits": 0},
        "config": {
            "drop_frame": false,
            "grain_rate": {"numerator": 50, "denominator": 1},
            "tai_utc_s": 37,
            "utc_offset_s": 0,
        },
        "io": {"inputs": {}, "outputs": {"timecode": {"enabled": true}}},
    })
}

/// The timecode example's descriptor with a telemetry topic declared.
fn descriptor() -> Value {
    let mut descriptor: Value = serde_json::from_str(DESCRIPTOR).unwrap();
    descriptor["telemetry"]["meters"] = json!({"type": "f32[2]", "maxHz": 50});
    descriptor
}

/// The messages `side`, `client` or `replica`, sends by the AsyncAPI
/// document the API serves for [`descriptor`].
fn messages(side: &str) -> jsonschema::Validator {
    let api = Api::new(&descriptor(), "tcgen", "sha256:00", Arc::new(mfdk_api::Off)).unwrap();
    let document = api.asyncapi();
    let all = document["components"]["messages"].as_object().unwrap();
    let of = all.iter().filter(|(k, _)| k.starts_with(side));
    let payloads: Vec<&Value> = of.map(|(_, m)| &m["payload"]).collect();
    assert!(payloads.len() > 4);
    let schema = json!({"oneOf": payloads, "components": document["components"]});
    jsonschema::draft7::new(&schema).unwrap()
}

/// Fails unless `message` is one the document lets `side` send.
fn documented(side: &str, message: &Value) {
    static REPLICA: std::sync::LazyLock<jsonschema::Validator> =
        std::sync::LazyLock::new(|| messages("replica"));
    static CLIENT: std::sync::LazyLock<jsonschema::Validator> =
        std::sync::LazyLock::new(|| messages("client"));
    let of = if side == "client" { &CLIENT } else { &REPLICA };
    assert!(of.is_valid(message), "{side}: undocumented {message}");
}

fn record(id: u8, name: &str, status: Status, requested: Requested) -> Record {
    Record {
        id: CommandId([id; 16]),
        name: name.into(),
        status,
        requested,
        apply_at: Some(7_000_000_001),
        late_by: 0,
        restamps: 0,
        reason: None,
        idem: Some("k".into()),
        revision: Some(9),
        cancellable_until: Some(6_000_000_000),
    }
}

impl Backend for Fake {
    async fn submit(&self, request: Request, respond_async: bool) -> Result<Record, Problem> {
        self.arrived.fetch_add(1, Ordering::AcqRel);
        if let Some(gate) = &self.gate {
            let _permit = gate.acquire().await.unwrap();
        }
        self.seen
            .lock()
            .unwrap()
            .push((request.clone(), respond_async));
        if request.name == "set_user_bits" {
            return Err(Problem::locked(CommandId([2; 16]), 9_000_000_000));
        }
        let status = match request.requested {
            Requested::Immediate => Status::Applied,
            _ => Status::Scheduled,
        };
        let status = self.ended.unwrap_or(status);
        Ok(record(1, &request.name, status, request.requested))
    }

    async fn observed(&self, record: Record) -> (Record, bool) {
        (record, self.on_air)
    }

    async fn cancel(
        &self,
        id: CommandId,
        _: Principal,
        key: Option<String>,
    ) -> Result<Record, Problem> {
        self.cancel_keys.lock().unwrap().push(key);
        if id == CommandId([1; 16]) {
            Ok(record(1, "jam", Status::Cancelled, Requested::Absolute(5)))
        } else {
            Err(Problem::new("too_late"))
        }
    }

    fn record(&self, id: CommandId) -> Option<Record> {
        if let Some(r) = self.settled.lock().unwrap().iter().find(|r| r.id == id) {
            return Some(r.clone());
        }
        (id == CommandId([1; 16]))
            .then(|| record(1, "jam", Status::Scheduled, Requested::Absolute(5)))
    }

    fn records(&self, status: Option<&str>, key: Option<&str>) -> Vec<Record> {
        let all = vec![record(1, "jam", Status::Scheduled, Requested::Absolute(5))];
        if status == Some("scheduled") && key == Some("/mode") {
            all
        } else {
            vec![]
        }
    }

    async fn state(&self, min_cursor: Option<Cursor>) -> Result<Value, Problem> {
        *self.cursor.lock().unwrap() = Some(min_cursor);
        if min_cursor.is_some_and(|c| c.at == u64::MAX) {
            return Err(Problem::new("not_applied"));
        }
        Ok(json!({"cursor": CURSOR, "asOf": "1:0", "view": view()}))
    }

    fn since(&self, cursor: &Cursor) -> Option<Vec<Delta>> {
        let deltas = self.deltas.lock().unwrap().clone();
        if *cursor == Cursor::parse(CURSOR).unwrap() {
            return Some(deltas);
        }
        let i = deltas.iter().position(|d| d.cursor == *cursor)?;
        Some(deltas[i + 1..].to_vec())
    }

    fn steps(&self) -> tokio::sync::watch::Receiver<u64> {
        self.steps.subscribe()
    }

    fn welcome(&self) -> Value {
        json!({"replica": "1", "tai": "1:0"})
    }

    fn admission(&self, pending: bool) -> Admission {
        let mut admission = self.admission.lock().unwrap().clone();
        if !pending {
            admission.pending.clear();
        }
        admission
    }

    fn admitted(&self) -> tokio::sync::watch::Receiver<u64> {
        self.admitted.subscribe()
    }

    fn status(&self) -> Value {
        let leaving = self.leaving.load(Ordering::Relaxed);
        json!({
            "replica": "1", "contact": "ok", "leader": true, "halted": false,
            "commands": "available", "leaving": leaving,
        })
    }

    fn time(&self) -> Value {
        json!({"tai": "1:0", "floor": "0:0"})
    }

    fn replicas(&self) -> Value {
        json!({
            "replica": "1", "leader": "1", "term": 1, "voters": ["1"],
            "learners": [], "applied": null,
        })
    }
}

async fn start(fake: Fake) -> (String, Arc<Fake>) {
    // Every request is the operator's: the identity is established below
    // the API.
    let operator = |_: &hyper::HeaderMap| {
        Some(Principal {
            roles: vec!["operator".into()],
            ..Principal::default()
        })
    };
    start_as(fake, Arc::new(operator)).await
}

async fn start_as(fake: Fake, authenticate: mfdk_api::Authenticate) -> (String, Arc<Fake>) {
    let api = Api::new(&descriptor(), "tcgen", "sha256:00", authenticate).unwrap();
    start_api(fake, api).await
}

async fn start_api(fake: Fake, api: Api) -> (String, Arc<Fake>) {
    let api = Arc::new(api);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let fake = Arc::new(fake);
    tokio::spawn(serve(listener, api, fake.clone()));
    (addr, fake)
}

struct Reply {
    status: StatusCode,
    headers: hyper::HeaderMap,
    body: Value,
}

/// One HTTP/1.1 request on a connection of its own.
async fn call(addr: &str, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Reply {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(conn);
    let mut req = HttpRequest::builder()
        .method(method)
        .uri(path)
        .header("host", "api");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = req.body(Full::new(Bytes::from(body.to_owned()))).unwrap();
    let res = tokio::time::timeout(DEADLINE, send.send_request(req))
        .await
        .unwrap()
        .unwrap();
    let (parts, body) = res.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

// A command that waits for the output is answered 200 once it is on air
// and 202 while it is not, and the answer says which; any other value of
// `wait` is malformed, and a request without it waits for no output.
#[tokio::test]
async fn a_command_says_whether_the_output_it_waited_for_holds_it() {
    let args = r#"{"args": {"tc_frames": 1}}"#;
    for (on_air, status) in [(true, StatusCode::OK), (false, StatusCode::ACCEPTED)] {
        let fake = Fake {
            on_air,
            ..Fake::default()
        };
        let (addr, fake) = start(fake).await;
        let path = "/api/v1/commands/jam?wait=observed";
        let r = call(&addr, "POST", path, &[], args).await;
        assert_eq!((r.status, &r.body["observed"]), (status, &json!(on_air)));
        assert_eq!(r.body["status"], "applied");
        // One still scheduled is answered without a wait.
        let r = call(&addr, "POST", path, &[], SCHEDULED).await;
        assert_eq!(
            (r.status, &r.body["observed"]),
            (StatusCode::ACCEPTED, &json!(false))
        );
        let r = call(&addr, "POST", "/api/v1/commands/jam", &[], args).await;
        assert_eq!((r.status, r.body.get("observed")), (StatusCode::OK, None));
        let path = "/api/v1/commands/jam?wait=applied";
        let r = call(&addr, "POST", path, &[], args).await;
        assert_eq!(
            (r.status, &r.body["code"]),
            (StatusCode::BAD_REQUEST, &json!("malformed"))
        );
        assert_eq!(fake.seen.lock().unwrap().len(), 3, "one was never sent on");
    }
}

const SCHEDULED: &str = r#"{"args": {"tc_frames": 1}, "activation": {"mode": "activate_scheduled_relative", "requested_time": "1:0"}}"#;

#[tokio::test]
async fn a_command_is_answered_by_its_record_or_its_problem() {
    let (addr, fake) = start(Fake::default()).await;
    let r = call(
        &addr,
        "POST",
        "/api/v1/commands/jam",
        &[("idempotency-key", "k"), ("prefer", "respond-async")],
        SCHEDULED,
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    assert_eq!(
        r.headers["location"],
        "/api/v1/commands/01010101010101010101010101010101"
    );
    assert_eq!(r.body["status"], "scheduled");
    assert_eq!(r.body["activation"]["activation_time"], "7:1");
    assert_eq!(r.body["activation"]["mode"], "activate_scheduled_relative");
    let (sent, respond_async) = fake.seen.lock().unwrap()[0].clone();
    assert_eq!(
        (sent.key.as_deref(), sent.requested, respond_async),
        (Some("k"), Requested::Relative(1_000_000_000), true)
    );

    let r = call(
        &addr,
        "POST",
        "/api/v1/commands/jam",
        &[],
        r#"{"args": {"tc_frames": 1}}"#,
    )
    .await;
    assert_eq!(
        (r.status, &r.body["status"]),
        (StatusCode::OK, &json!("applied"))
    );

    let r = call(
        &addr,
        "POST",
        "/api/v1/commands/set_user_bits",
        &[],
        r#"{"args": {"bits": 1}}"#,
    )
    .await;
    assert_eq!(r.status, StatusCode::LOCKED);
    assert_eq!(r.headers["content-type"], "application/problem+json");
    assert_eq!(r.body["code"], "locked");
    assert_eq!(r.body["pending"], "02020202020202020202020202020202");
    assert_eq!(r.body["activation_time"], "9:0");

    let r = call(
        &addr,
        "POST",
        "/api/v1/commands/jam",
        &[],
        r#"{"args": {"tc_frames": "x"}}"#,
    )
    .await;
    assert_eq!(
        (r.status, &r.body["code"]),
        (StatusCode::UNPROCESSABLE_ENTITY, &json!("schema"))
    );
    assert_eq!(r.body["errors"][0]["pointer"], "/args/tc_frames");

    let r = call(&addr, "POST", "/api/v1/commands/nope", &[], "{}").await;
    assert_eq!(
        (r.status, &r.body["code"]),
        (StatusCode::NOT_FOUND, &json!("not_found"))
    );

    let big = format!(
        r#"{{"args": {{"tc_frames": 1}}, "pad": "{}"}}"#,
        "x".repeat(64 << 10)
    );
    let r = call(&addr, "POST", "/api/v1/commands/jam", &[], &big).await;
    assert_eq!(
        (r.status, &r.body["code"]),
        (StatusCode::PAYLOAD_TOO_LARGE, &json!("too_large"))
    );

    let long = "k".repeat(257);
    let r = call(
        &addr,
        "POST",
        "/api/v1/commands/jam",
        &[("idempotency-key", &long)],
        SCHEDULED,
    )
    .await;
    assert_eq!(
        (r.status, &r.body["code"]),
        (StatusCode::BAD_REQUEST, &json!("malformed"))
    );
    assert_eq!(
        fake.seen.lock().unwrap().len(),
        3,
        "refused before the backend"
    );
}

#[tokio::test]
async fn records_cancels_and_reads_have_their_routes() {
    let (addr, fake) = start(Fake::default()).await;
    let one = "/api/v1/commands/01010101010101010101010101010101";
    let r = call(&addr, "GET", one, &[], "").await;
    assert_eq!((r.status, &r.body["name"]), (StatusCode::OK, &json!("jam")));
    let (idem, revision) = (&r.body["idem"], &r.body["revision"]);
    assert_eq!((idem, revision), (&json!("k"), &json!(9)));
    assert_eq!(r.body["cancellable_until"], "6:0");
    let r = call(
        &addr,
        "GET",
        "/api/v1/commands/02020202020202020202020202020202",
        &[],
        "",
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let keyed = [("idempotency-key", "c1")];
    let r = call(&addr, "POST", &format!("{one}:cancel"), &keyed, "").await;
    assert_eq!(
        (r.status, &r.body["status"]),
        (StatusCode::OK, &json!("cancelled"))
    );
    // The cancel's key reaches the backend, which dedups the cancel by it.
    let keys = fake.cancel_keys.lock().unwrap().clone();
    assert_eq!(keys, [Some("c1".to_owned())]);
    let r = call(
        &addr,
        "POST",
        "/api/v1/commands/02020202020202020202020202020202:cancel",
        &[],
        "",
    )
    .await;
    assert_eq!(
        (r.status, &r.body["code"]),
        (StatusCode::CONFLICT, &json!("too_late"))
    );
    let r = call(
        &addr,
        "GET",
        "/api/v1/commands?status=scheduled&key=%2Fmode",
        &[],
        "",
    )
    .await;
    assert_eq!(r.body.as_array().map(Vec::len), Some(1));
    // The cursor a view answers with is the one a later read waits for.
    let r = call(&addr, "GET", "/api/v1/state", &[], "").await;
    let cursor = r.body["cursor"].as_str().unwrap().to_owned();
    let path = format!("/api/v1/state?min_cursor={cursor}");
    let r = call(&addr, "GET", &path, &[], "").await;
    assert_eq!(r.status, StatusCode::OK);
    let taken = Cursor {
        epoch: 7,
        at: 100,
        hash: 0xabcd,
    };
    assert_eq!(*fake.cursor.lock().unwrap(), Some(Some(taken)));
    for bad in ["3", "x", &CURSOR.to_uppercase(), &format!("{CURSOR}0")] {
        let path = format!("/api/v1/state?min_cursor={bad}");
        let r = call(&addr, "GET", &path, &[], "").await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    // A value that does not decode is refused, not taken as absent, and a
    // status no record has is, not answered with an empty list.
    for query in [
        "commands?status=pending",
        "commands?status=",
        "state?min_cursor=%+1",
        "commands?status=%zz",
        "commands?status=scheduled&key=%2",
    ] {
        let r = call(&addr, "GET", &format!("/api/v1/{query}"), &[], "").await;
        assert_eq!(
            (r.status, &r.body["code"]),
            (StatusCode::BAD_REQUEST, &json!("malformed")),
            "{query}"
        );
    }
    let document = call(&addr, "GET", "/api/v1/openapi.json", &[], "")
        .await
        .body;
    for (path, field) in [
        ("/api/v1/time", "tai"),
        ("/api/v1/replicas", "leader"),
        ("/api/v1/describe", "commands"),
        ("/api/v1/openapi.json", "paths"),
        ("/api/v1/asyncapi.json", "channels"),
    ] {
        let r = call(&addr, "GET", path, &[], "").await;
        assert!(
            r.status == StatusCode::OK && r.body.get(field).is_some(),
            "{path}"
        );
        // The document gives each answer its shape: it takes this one and
        // none that lacks the field.
        let schema = &document["paths"][path]["get"]["responses"]["200"]["content"]["application/json"]
            ["schema"];
        let schema = jsonschema::draft202012::new(schema).unwrap();
        assert!(schema.is_valid(&r.body), "{path}: {}", r.body);
        let mut without = r.body.clone();
        without.as_object_mut().unwrap().remove(field);
        let is_document = path.ends_with(".json");
        assert_eq!(schema.is_valid(&without), is_document, "{path}");
    }
    let r = call(&addr, "DELETE", "/api/v1/time", &[], "").await;
    assert_eq!(
        (r.status, &r.headers["allow"]),
        (StatusCode::METHOD_NOT_ALLOWED, &"GET".parse().unwrap())
    );
    let r = call(&addr, "GET", "/elsewhere", &[], "").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

fn post(
    send: &mut hyper::client::conn::http2::SendRequest<Full<Bytes>>,
) -> impl Future<Output = hyper::Result<hyper::Response<hyper::body::Incoming>>> + use<> {
    let req = HttpRequest::post("http://api/api/v1/commands/jam")
        .body(Full::new(Bytes::from(SCHEDULED)))
        .unwrap();
    send.send_request(req)
}

// 64 commands held unanswered on one HTTP/2 connection: the 65th is
// refused at once as retryable, and once they are answered the
// connection takes commands again.
#[tokio::test]
async fn the_65th_unanswered_command_on_a_connection_is_refused() {
    let gate = Arc::new(Semaphore::new(0));
    let (addr, fake) = start(Fake {
        gate: Some(gate.clone()),
        ..Fake::default()
    })
    .await;
    let stream = TcpStream::connect(&addr).await.unwrap();
    let (send, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .unwrap();
    tokio::spawn(conn);
    let mut held = Vec::new();
    for _ in 0..IN_FLIGHT {
        let mut send = send.clone();
        held.push(tokio::spawn(async move {
            post(&mut send).await.unwrap().status()
        }));
    }
    // The 65th goes once all 64 wait in the backend.
    tokio::time::timeout(DEADLINE, async {
        while fake.arrived.load(Ordering::Acquire) < IN_FLIGHT {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let res = tokio::time::timeout(DEADLINE, post(&mut send.clone()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(res.headers()["retry-after"], "1");
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        (&body["code"], &body["retryable"]),
        (&json!("too_many_in_flight"), &json!(true))
    );
    gate.add_permits(IN_FLIGHT + 1);
    for h in held {
        let status = tokio::time::timeout(DEADLINE, h).await.unwrap().unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    let res = post(&mut send.clone()).await.unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
}

// Without an established identity, a command, a cancel and a read are
// refused 401 before they reach the backend; a read needs `viewer`.
#[tokio::test]
async fn a_write_without_an_identity_is_refused() {
    let (addr, _) = start_as(Fake::default(), Arc::new(|_: &hyper::HeaderMap| None)).await;
    let body = r#"{"args": {"tc_frames": 1}}"#;
    let r = call(&addr, "POST", "/api/v1/commands/jam", &[], body).await;
    assert_eq!(
        (r.status, &r.body["code"]),
        (StatusCode::UNAUTHORIZED, &json!("unauthenticated"))
    );
    let one = "/api/v1/commands/01010101010101010101010101010101";
    let r = call(&addr, "POST", &format!("{one}:cancel"), &[], "").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    for path in [
        one,
        "/api/v1/state",
        "/api/v1/commands",
        "/api/v1/openapi.json",
    ] {
        let r = call(&addr, "GET", path, &[], "").await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let nobody = |_: &hyper::HeaderMap| Some(Principal::default());
    let (addr, _) = start_as(Fake::default(), Arc::new(nobody)).await;
    let r = call(&addr, "GET", one, &[], "").await;
    assert_eq!(
        (r.status, &r.body["code"]),
        (StatusCode::FORBIDDEN, &json!("forbidden"))
    );
}

// A client that hangs up while its token waits for the issuer's keys does
// not end their fetch: the next request finds them.
#[tokio::test]
async fn a_client_that_hangs_up_does_not_end_the_fetch_of_the_keys() {
    use tokio::io::AsyncWriteExt;
    let ti = common::TestIssuer::start().await;
    let issuer = mfdk_api::issuer::Issuer::new(ti.settings(), &ti.trust).unwrap();
    let (addr, _) = start_as(Fake::default(), Arc::new(issuer)).await;
    ti.slow(Duration::from_millis(500));
    let bearer = format!("Bearer {}", ti.token("k1"));
    let mut gone = TcpStream::connect(&addr).await.unwrap();
    let get = format!("GET /api/v1/state HTTP/1.1\r\nhost: a\r\nauthorization: {bearer}\r\n\r\n");
    gone.write_all(get.as_bytes()).await.unwrap();
    let asked = async {
        while ti.fetches() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(DEADLINE, asked).await.unwrap();
    drop(gone);
    let auth = [("authorization", bearer.as_str())];
    let r = call(&addr, "GET", "/api/v1/state", &auth, "").await;
    assert_eq!((r.status, ti.fetches()), (StatusCode::OK, 1));
}

// With sign-in off every answer says so, a problem included; with it on,
// none does.
#[tokio::test]
async fn every_answer_names_sign_in_off() {
    let (addr, _) = start_as(Fake::default(), Arc::new(mfdk_api::Off)).await;
    for (method, path) in [
        ("GET", "/api/v1/state"),
        ("GET", "/api/v1/nope"),
        ("GET", "/x"),
    ] {
        let r = call(&addr, method, path, &[], "").await;
        assert_eq!(r.headers[mfdk_api::AUTH_HEADER], "off", "{path}");
    }
    let (addr, _) = start(Fake::default()).await;
    let r = call(&addr, "GET", "/api/v1/state", &[], "").await;
    assert!(r.headers.get(mfdk_api::AUTH_HEADER).is_none());
}

/// Whether the server closes `tcp`, sent `bytes`, without an answer.
async fn closes(mut tcp: TcpStream, bytes: &[u8]) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tcp.write_all(bytes).await.unwrap();
    let mut got = Vec::new();
    // Longer than TIMEOUT and the close after it, on the paused clock.
    let end = tokio::time::timeout(3 * TIMEOUT, tcp.read_to_end(&mut got));
    end.await.is_ok() && !got.starts_with(b"HTTP/1.1 2")
}

// A client that sends no whole request holds its connection for a
// bounded time, whichever part it stops at.
#[tokio::test(start_paused = true)]
async fn a_connection_without_a_request_is_closed() {
    let (addr, _) = start(Fake::default()).await;
    let preface = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0";
    for sent in [&b""[..], b"GET /api/v1/time HTTP/1.1\r\nhost:", preface] {
        let tcp = TcpStream::connect(&addr).await.unwrap();
        let text = String::from_utf8_lossy(sent).into_owned();
        assert!(closes(tcp, sent).await, "{text:?}");
    }
    let stream = TcpStream::connect(&addr).await.unwrap();
    let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    let conn = tokio::spawn(conn);
    let get = HttpRequest::get("/api/v1/time")
        .header("host", "api")
        .body(Full::<Bytes>::default())
        .unwrap();
    let response = send.send_request(get).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body().collect().await.unwrap();
    let closed = tokio::time::timeout(3 * TIMEOUT, conn).await;
    assert!(closed.is_ok(), "idle after an answer");
}

// A body that stops arriving is refused rather than waited for.
#[tokio::test(start_paused = true)]
async fn a_body_that_stops_is_malformed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (addr, _) = start(Fake::default()).await;
    let mut tcp = TcpStream::connect(&addr).await.unwrap();
    let head = b"POST /api/v1/commands/jam HTTP/1.1\r\nhost: api\r\ncontent-length: 9\r\n\r\n{";
    tcp.write_all(head).await.unwrap();
    let mut got = [0; 12];
    let read = tokio::time::timeout(3 * TIMEOUT, tcp.read_exact(&mut got));
    read.await.expect("an answer").unwrap();
    assert_eq!(&got, b"HTTP/1.1 400");
}

/// Until dropped, the paused clock moves only by `advance`: it does not
/// move on its own while a blocking task runs.
fn still() -> std::sync::mpsc::Sender<()> {
    let (hold, held) = std::sync::mpsc::channel();
    tokio::task::spawn_blocking(move || held.recv());
    hold
}

// The idle limit is for connections that serve no request: one that
// waits longer than it for its command is answered.
#[tokio::test(start_paused = true)]
async fn a_waiting_request_outlives_the_idle_limit() {
    let _still = still();
    let gate = Arc::new(Semaphore::new(0));
    let (addr, fake) = start(Fake {
        gate: Some(gate.clone()),
        ..Fake::default()
    })
    .await;
    let tcp = TcpStream::connect(&addr).await.unwrap();
    let (mut send, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tcp))
            .await
            .unwrap();
    tokio::spawn(conn);
    let answer = tokio::spawn(post(&mut send));
    while fake.arrived.load(Ordering::Acquire) == 0 {
        tokio::task::yield_now().await;
    }
    for _ in 0..3 {
        tokio::time::advance(TIMEOUT).await;
        tokio::task::yield_now().await;
    }
    gate.add_permits(1);
    let status = answer.await.unwrap().unwrap().status();
    assert_eq!(status, StatusCode::ACCEPTED);
}

// A stream outlives the idle limit of the connection it was upgraded
// from, as long as its client answers its pings.
#[tokio::test(start_paused = true)]
async fn a_stream_outlives_the_idle_limit() {
    let _still = still();
    let (addr, _) = start(Fake::default()).await;
    let hello = json!({"type": "hello", "v": 1, "topics": ["status"]});
    let mut ws = stream(&addr, hello).await;
    assert_eq!(next(&mut ws).await["type"], "welcome");
    assert_eq!(next(&mut ws).await["type"], "status");
    for t in 1..=3 * TIMEOUT.as_secs() / PING.as_secs() {
        tokio::time::advance(PING).await;
        // Its answer to a ping says the pong before it was read.
        let ping = json!({"type": "ping", "t": t});
        assert_eq!(received(&mut ws).await["type"], "ping");
        let pong = json!({"type": "pong", "t": t});
        for m in [pong, ping] {
            ws.send(Message::text(m.to_string())).await.unwrap();
        }
        let got = next(&mut ws).await;
        assert_eq!(got, json!({"type": "pong", "t": t}));
    }
}

// The cap counts streams beside plain connections; a connection past it
// is closed unanswered, and one that ends makes room.
#[tokio::test]
async fn a_connection_past_the_cap_is_closed() {
    let (addr, _) = start(Fake::default()).await;
    let hello = json!({"type": "hello", "v": 1, "topics": ["status"]});
    let mut ws = stream(&addr, hello).await;
    assert_eq!(next(&mut ws).await["type"], "welcome");
    let mut held = Vec::new();
    for _ in 1..CONNECTIONS {
        held.push(TcpStream::connect(&addr).await.unwrap());
    }
    let refused = TcpStream::connect(&addr).await.unwrap();
    let mut byte = [0];
    let read = tokio::time::timeout(DEADLINE, refused.readable()).await;
    read.expect("closed").unwrap();
    assert_eq!(refused.try_read(&mut byte).unwrap(), 0);
    held.pop();
    let request = b"GET /api/v1/time HTTP/1.1\r\nhost: api\r\nconnection: close\r\n\r\n";
    tokio::time::timeout(DEADLINE, async {
        // The server releases the ended connection in its own time.
        while closes(TcpStream::connect(&addr).await.unwrap(), request).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("room for another");
}

// Streams leave room for other requests: one past their share closes
// 1013 while a read and a command are answered, and one that ends makes
// room.
#[tokio::test]
async fn a_stream_past_the_share_of_streams_closes_1013() {
    let (addr, _) = start(Fake::default()).await;
    let hello = json!({"type": "hello", "v": 1, "topics": ["status"]});
    let mut held = Vec::new();
    for _ in 0..STREAMS {
        let mut ws = stream(&addr, hello.clone()).await;
        assert_eq!(received(&mut ws).await["type"], "welcome");
        held.push(ws);
    }
    let mut refused = upgraded(&addr).await;
    assert_eq!(received(&mut refused).await, json!({"close": 1013}));
    let r = call(&addr, "GET", "/api/v1/state", &[], "").await;
    assert_eq!(r.status, StatusCode::OK);
    let r = call(&addr, "POST", "/api/v1/commands/jam", &[], SCHEDULED).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    held.pop();
    tokio::time::timeout(DEADLINE, async {
        // The server notices the ended stream in its own time. A refused
        // one may be closed before it takes the hello.
        loop {
            let mut ws = upgraded(&addr).await;
            let _ = ws.send(Message::text(hello.to_string())).await;
            if let Some(Ok(Message::Text(_))) = ws.next().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("room for another");
}

type Ws = tokio_tungstenite::WebSocketStream<TcpStream>;

/// A stream on a connection of its own, before its `hello`.
async fn upgraded(addr: &str) -> Ws {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (ws, _) = tokio_tungstenite::client_async(format!("ws://{addr}/api/v1/ws"), tcp)
        .await
        .unwrap();
    ws
}

/// A stream on a connection of its own, past its `hello`.
async fn stream(addr: &str, hello: Value) -> Ws {
    let mut ws = upgraded(addr).await;
    ws.send(Message::text(hello.to_string())).await.unwrap();
    ws
}

/// The next message but a ping, which it answers, or the close code as
/// `{"close": code}`.
async fn next(ws: &mut Ws) -> Value {
    loop {
        let message = received(ws).await;
        if message["type"] != "ping" {
            return message;
        }
        let pong = json!({"type": "pong", "t": message["t"]});
        ws.send(Message::text(pong.to_string())).await.unwrap();
    }
}

/// The next message, or the close code as `{"close": code}`.
async fn received(ws: &mut Ws) -> Value {
    loop {
        let message = tokio::time::timeout(DEADLINE, ws.next()).await.unwrap();
        match message {
            Some(Ok(Message::Text(t))) => {
                let message = serde_json::from_str(&t).unwrap();
                documented("replica", &message);
                return message;
            }
            Some(Ok(Message::Close(frame))) => {
                let code = frame.map(|f| u16::from(f.code));
                return json!({"close": code});
            }
            Some(Ok(_)) => {}
            other => panic!("the stream ended: {other:?}"),
        }
    }
}

// The document takes the client messages the stream takes, and none it
// closes or answers malformed: an unknown command, a second version, a
// topic not offered, a call without its key.
#[test]
fn the_document_describes_what_a_client_sends() {
    let id = "01".repeat(16);
    for message in [
        json!({"type": "hello", "v": 1}),
        json!({"type": "hello", "v": 1, "resume": CURSOR, "topics": ["view", "pending"]}),
        json!({"type": "command", "id": "k", "name": "jam", "args": {"tc_frames": 1}}),
        json!({"type": "command", "id": "k", "name": "time_of_day", "args": {}, "late": "reject"}),
        json!({"type": "cancel", "id": "k", "target": id}),
        json!({"type": "ping", "t": "any"}),
        json!({"type": "pong", "t": 3}),
        json!({"type": "hello", "v": 1, "topics": ["telemetry:meters"]}),
        json!({"type": "credit", "topic": "telemetry:meters", "n": 8}),
    ] {
        documented("client", &message);
    }
    let client = messages("client");
    for message in [
        json!({"type": "hello", "v": 2}),
        json!({"type": "hello", "v": 1, "topics": ["other"]}),
        json!({"type": "command", "id": "k", "name": "other", "args": {}}),
        json!({"type": "command", "id": "k", "name": "jam", "args": {}}),
        json!({"type": "command", "name": "jam", "args": {"tc_frames": 1}}),
        json!({"type": "cancel", "id": "", "target": id}),
        json!({"type": "credit", "topic": "telemetry:other", "n": 1}),
        json!({"type": "credit", "topic": "telemetry:meters", "n": 0}),
        json!({"type": "other"}),
    ] {
        assert!(!client.is_valid(&message), "{message}");
    }
}

/// How much this process grows, in bytes, while one HTTP/2 connection
/// leaves the answers of 200 requests for `path` unread.
async fn growth(addr: &str, path: &str) -> u64 {
    use hyper_util::rt::TokioExecutor;
    let resident = || {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find(|l| l.starts_with("VmRSS:")).unwrap();
        line.split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u64>()
            .unwrap()
            * 1024
    };
    let stream = TcpStream::connect(addr).await.unwrap();
    // The client's own windows stay small beside what is measured.
    let (mut send, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .initial_stream_window_size(65_535)
        .initial_connection_window_size(65_535)
        .handshake::<_, Full<Bytes>>(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(conn);
    let before = resident();
    let mut unread = vec![];
    for _ in 0..200 {
        let uri = format!("http://{addr}{path}");
        let req = HttpRequest::get(uri).body(Full::default()).unwrap();
        let answer = send.send_request(req).await.unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        unread.push(answer);
    }
    let grown = resident().saturating_sub(before);
    println!("{path}: {grown} bytes");
    grown
}

// An answer to HEAD is the headers of the GET alone, a refusal's too: an
// HTTP/2 client resets a stream that sends a body.
#[tokio::test]
async fn head_over_http_2_answers_the_length_without_a_body() {
    let addr = with_ui(Ui::embedded(&[("index.html", b"the page")]), None).await;
    let stream = TcpStream::connect(&addr).await.unwrap();
    let executor = hyper_util::rt::TokioExecutor::new();
    let (mut send, conn) = hyper::client::conn::http2::handshake(executor, TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(conn);
    for (path, status, length) in [("/", 200, Some("8")), ("/none.js", 404, None)] {
        let req = HttpRequest::head(format!("http://{addr}{path}"));
        let req = req.body(Full::<Bytes>::default()).unwrap();
        let answer = send.send_request(req).await.unwrap();
        assert_eq!(answer.status().as_u16(), status, "{path}");
        let given = answer.headers()["content-length"].to_str().unwrap();
        assert!(length.is_none_or(|l| l == given), "{path}: {given}");
        let body = answer.into_body().collect().await.unwrap().to_bytes();
        assert!(body.is_empty(), "{path}");
    }
}

// A client that has not signed in takes none of what it asked for: the
// answers share the file's bytes, whose copies would be 400 MiB here.
#[tokio::test]
async fn unread_answers_of_a_ui_hold_no_copy_of_the_file() {
    static SCRIPT: [u8; 2 << 20] = [b' '; 2 << 20];
    static FILES: [(&str, &[u8]); 2] = [("index.html", b""), ("app.js", &SCRIPT)];
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("index.html"), "").unwrap();
    std::fs::write(dir.path().join("app.js"), &SCRIPT[..]).unwrap();
    for ui in [Ui::dir(dir.path().to_str().unwrap()), Ui::embedded(&FILES)] {
        let addr = with_ui(ui, None).await;
        assert!(growth(&addr, "/app.js").await < 100 << 20);
    }
    let (addr, _) = start(Fake::default()).await;
    assert!(growth(&addr, "/api/v1/asyncapi.json").await < 100 << 20);
}

/// The timecode example's API with `ui` on a listener of its own.
async fn with_ui(ui: Ui, csp: Option<&str>) -> String {
    let descriptor: Value = serde_json::from_str(DESCRIPTOR).unwrap();
    // Nobody is established: the page loads before its user signs in.
    let nobody = Arc::new(|_: &hyper::HeaderMap| None);
    let api = Api::new(&descriptor, "tcgen", "sha256:00", nobody).unwrap();
    let api = api.with_ui(Some((&ui, csp))).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(serve(listener, Arc::new(api), Arc::new(Fake::default())));
    addr
}

fn header<'a>(r: &'a Reply, name: &str) -> &'a str {
    r.headers.get(name).map_or("", |v| v.to_str().unwrap())
}

// The UI takes every path but the API's and the sign-in's: its files with
// their type, the page for a path that names none, and nothing for an
// asset it does not hold. Only a hashed name is cached for good; the page
// is revalidated by its tag.
#[tokio::test]
async fn a_ui_is_served_beside_the_api() {
    let ui = Ui::embedded(&[
        ("index.html", b"\"page\""),
        ("assets/app-B4xRk2Qz.js", b"\"script\""),
        ("a b+c.json", b"\"data\""),
    ]);
    let addr = with_ui(ui, None).await;
    let html = "text/html; charset=utf-8";
    let script = "text/javascript; charset=utf-8";
    let forever = "public, max-age=31536000, immutable";
    for (path, body, kind, cache) in [
        ("/", "page", html, "no-cache"),
        ("/index.html?v=1", "page", html, "no-cache"),
        ("/inputs/3", "page", html, "no-cache"),
        ("/apiary", "page", html, "no-cache"),
        ("/assets/app-B4xRk2Qz.js", "script", script, forever),
        ("/a%20b+c.json", "data", "application/json", "no-cache"),
    ] {
        let r = call(&addr, "GET", path, &[], "").await;
        assert_eq!(
            (r.status, &r.body),
            (StatusCode::OK, &json!(body)),
            "{path}"
        );
        assert_eq!(header(&r, "content-type"), kind, "{path}");
        assert_eq!(header(&r, "cache-control"), cache, "{path}");
        assert_eq!(header(&r, "content-security-policy"), mfdk_api::ui::CSP);
        assert_eq!(header(&r, "x-content-type-options"), "nosniff");
    }
    for (path, status) in [
        ("/assets/app-00000000.js", 404),
        ("/api", 404),
        ("/api/v2/state", 404),
        ("/auth", 404),
        ("/auth/login", 404),
        ("/%61pi/v1/state", 404),
        ("/api%2fv1/state", 404),
        ("//api/v1/state", 404),
        ("/%61uth/login", 404),
        ("/api/v1/state", 401),
        ("/%zz", 400),
    ] {
        let r = call(&addr, "GET", path, &[], "").await;
        assert_eq!(r.status.as_u16(), status, "{path}");
        assert!(r.body["code"].is_string(), "{path}");
    }
    let r = call(&addr, "POST", "/", &[], "").await;
    assert_eq!((r.status.as_u16(), header(&r, "allow")), (405, "GET, HEAD"));
    let r = call(&addr, "HEAD", "/", &[], "").await;
    assert_eq!(
        (r.status.as_u16(), header(&r, "content-length")),
        (200, "6")
    );
    // A proxy that compresses marks the tag weak.
    let known = format!("\"other\", W/{}", header(&r, "etag"));
    let r = call(&addr, "GET", "/", &[("if-none-match", &known)], "").await;
    assert_eq!((r.status.as_u16(), &r.body), (304, &Value::Null));
    assert_eq!(header(&r, "content-security-policy"), mfdk_api::ui::CSP);
}

// A directory serves what is below it and nothing else, by whatever way a
// path leaves it, and a symlink within it, as a mounted volume has. The
// declared policy replaces the default.
#[tokio::test]
async fn a_ui_directory_serves_nothing_outside_it() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("ui");
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let write = |path: &str, body: &str| std::fs::write(tmp.path().join(path), body).unwrap();
    write("secret.txt", "\"secret\"");
    write("ui/data/index.html", "\"page\"");
    write("ui/data/a.txt", "\"a\"");
    let link = |to: &str, from: &str| std::os::unix::fs::symlink(to, dir.join(from)).unwrap();
    link("data/index.html", "index.html");
    link("../secret.txt", "out.txt");
    link("..", "up");
    // As a mounted volume links them, and a link back up, which ends.
    link("data", "linked");
    link("../data", "data/again");
    write("ui/.env", "\"secret\"");
    let ui = || Ui::dir(dir.to_str().unwrap());
    let addr = with_ui(ui(), Some("default-src 'none'")).await;
    let r = call(&addr, "GET", "/", &[], "").await;
    assert_eq!(r.body, "page");
    assert_eq!(header(&r, "content-security-policy"), "default-src 'none'");
    assert_eq!(call(&addr, "GET", "/data/a.txt", &[], "").await.body, "a");
    assert_eq!(call(&addr, "GET", "/linked/a.txt", &[], "").await.body, "a");
    assert_eq!(call(&addr, "GET", "/.env", &[], "").await.body, "page");
    let absolute = format!("/{}/secret.txt", tmp.path().display());
    for path in [
        "/../secret.txt",
        "/data/../../secret.txt",
        "/%2e%2e/secret.txt",
        "/..%2fsecret.txt",
        "/out.txt",
        "/up/secret.txt",
        &absolute,
        "/a%00.txt",
    ] {
        let r = call(&addr, "GET", path, &[], "").await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}");
    }
    // Read at start, so a file gone since is still served.
    std::fs::remove_file(dir.join("index.html")).unwrap();
    assert_eq!(call(&addr, "GET", "/", &[], "").await.body, "page");
    let descriptor: Value = serde_json::from_str(DESCRIPTOR).unwrap();
    let start = |ui: &Ui, csp| {
        let api = Api::new(&descriptor, "tcgen", "sha256:00", Arc::new(mfdk_api::Off)).unwrap();
        api.with_ui(Some((ui, csp))).err().unwrap()
    };
    assert_eq!(start(&ui(), None), "ui: no index.html");
    assert!(start(&Ui::dir("/no/ui"), None).starts_with("ui: /no/ui: No such file"));
    let big = std::fs::File::create(dir.join("big.bin")).unwrap();
    big.set_len(mfdk_api::ui::MAX_DIR).unwrap();
    let refused = start(&ui(), None);
    assert!(
        refused.ends_with("bytes, above the limit of 33554432"),
        "{refused}"
    );
    let page = Ui::embedded(&[("index.html", b"")]);
    assert_eq!(start(&page, Some("a\nb")), "ui: the csp is no header value");
}

fn delta(at: u64, ops: Value) -> Delta {
    Delta {
        cursor: Cursor {
            epoch: 7,
            at,
            hash: at,
        },
        ops: serde_json::from_value(ops).unwrap(),
        entries: vec![CommandId([1; 16])],
    }
}

// A stream opens with its welcome and status and a snapshot of the view,
// then sends each change of the view as a delta under its cursor; a
// change that leaves the view as it was sends nothing. A ping is
// answered by a pong.
#[tokio::test]
async fn a_stream_sends_a_snapshot_then_each_change() {
    let (addr, fake) = start(Fake::default()).await;
    let mut ws = stream(&addr, json!({"type": "hello", "v": 1})).await;
    assert_eq!(
        next(&mut ws).await,
        json!({"type": "welcome", "v": 1, "replica": "1", "tai": "1:0"})
    );
    assert_eq!(next(&mut ws).await["type"], "status");
    assert_eq!(
        next(&mut ws).await,
        json!({"type": "snapshot", "cursor": CURSOR, "asOf": "1:0", "view": view(), "commands": {}})
    );
    let op = json!([{"op": "replace", "path": "/state/v", "value": 2}]);
    *fake.deltas.lock().unwrap() = vec![delta(101, json!([])), delta(102, op.clone())];
    fake.steps.send_modify(|s| *s += 1);
    let d = next(&mut ws).await;
    assert_eq!(d["type"], "delta");
    assert_eq!(d["cursor"], delta(102, json!([])).cursor.to_string());
    assert_eq!((&d["applyAt"], &d["ops"]), (&json!("0:102"), &op));
    assert_eq!(
        d["entries"],
        json!([mfdk_api::id_string(CommandId([1; 16]))])
    );
    ws.send(Message::text(r#"{"type": "ping", "t": 5}"#))
        .await
        .unwrap();
    assert_eq!(next(&mut ws).await, json!({"type": "pong", "t": 5}));
}

// A hello naming a cursor the replica holds is answered by `resume` and
// the changes after it; any other cursor takes a snapshot, and one the
// replica's view does not reach is `behind`, closed 4002. A stream of the
// view topic alone gets no status.
#[tokio::test]
async fn a_stream_resumes_from_a_cursor_the_replica_holds() {
    let (addr, fake) = start(Fake::default()).await;
    let op = json!([{"op": "add", "path": "/state/w", "value": 1}]);
    *fake.deltas.lock().unwrap() = vec![delta(101, op.clone())];
    let hello =
        |resume: String| json!({"type": "hello", "v": 1, "topics": ["view"], "resume": resume});
    let mut ws = stream(&addr, hello(CURSOR.into())).await;
    assert_eq!(next(&mut ws).await["type"], "welcome");
    assert_eq!(
        next(&mut ws).await,
        json!({"type": "resume", "from": CURSOR, "commands": {}})
    );
    assert_eq!(next(&mut ws).await["ops"], op);
    let other = Cursor {
        at: 5,
        ..Cursor::parse(CURSOR).unwrap()
    };
    let mut ws = stream(&addr, hello(other.to_string())).await;
    assert_eq!(next(&mut ws).await["type"], "welcome");
    assert_eq!(next(&mut ws).await["type"], "snapshot");
    let ahead = Cursor {
        at: u64::MAX,
        ..other
    };
    let mut ws = stream(&addr, hello(ahead.to_string())).await;
    assert_eq!(next(&mut ws).await["type"], "welcome");
    assert_eq!(next(&mut ws).await, json!({"type": "behind"}));
    assert_eq!(next(&mut ws).await, json!({"close": 4002}));
}

// The commands this build declares come with the view, each saying
// whether it is enabled, so a UI disables a control the set does not
// admit yet; an enable that commits later is a `commands` event naming
// the log index admission took it at.
#[tokio::test]
async fn a_stream_says_which_commands_are_enabled() {
    let (addr, fake) = start(Fake::default()).await;
    let held = |log, on| Admission {
        log,
        enabled: [("jam".to_string(), true), ("set_user_bits".to_string(), on)].into(),
        ..Default::default()
    };
    *fake.admission.lock().unwrap() = held(3, false);
    *fake.deltas.lock().unwrap() = vec![delta(101, json!([]))];
    let hello = json!({"type": "hello", "v": 1, "topics": ["view"]});
    let mut ws = stream(&addr, hello.clone()).await;
    assert_eq!(next(&mut ws).await["type"], "welcome");
    let snapshot = next(&mut ws).await;
    let commands = json!({"jam": {"enabled": true}, "set_user_bits": {"enabled": false}});
    assert_eq!(snapshot["commands"], commands, "{snapshot}");
    let mut resumed = hello.clone();
    resumed["resume"] = json!(CURSOR);
    let mut again = stream(&addr, resumed).await;
    assert_eq!(next(&mut again).await["type"], "welcome");
    assert_eq!(next(&mut again).await["commands"], commands);
    *fake.admission.lock().unwrap() = held(4, true);
    let enabled = json!({"type": "commands", "log": 4, "name": "set_user_bits", "enabled": true});
    assert_eq!(next(&mut ws).await, enabled);
    assert_eq!(next(&mut again).await, enabled);
}

// On the pending topic the view comes with the commands still to apply,
// and each one admitted, moved or gone follows as admission takes it:
// one that applied leaves with a `command` event at the view's cursor,
// one cancelled with a `remove` naming why.
#[tokio::test]
async fn a_stream_follows_the_pending_commands() {
    use mfdk_describe::{codec, vocab::from_vocabulary};
    let (addr, fake) = start(Fake::default()).await;
    let pending = |id: u8, name: &str, apply_at, args: Value| {
        let ty = json!({"struct": {"tc_frames": {"u32": {}}}});
        let ty = from_vocabulary(&ty, &serde_json::Map::new()).unwrap();
        Pending {
            id: CommandId([id; 16]),
            name: name.into(),
            args: codec::encode(&ty, &args).unwrap(),
            apply_at,
            keys: vec!["/mode".into()],
            record: record(id, name, Status::Scheduled, Requested::Absolute(apply_at)),
        }
    };
    let hold = |log, held: Vec<Pending>| {
        *fake.admission.lock().unwrap() = Admission {
            log,
            pending: held,
            ..Default::default()
        };
        fake.admitted.send_modify(|n| *n += 1);
    };
    let frames = json!({"tc_frames": 5});
    hold(3, vec![pending(1, "jam", 7_000_000_001, frames.clone())]);
    let hello = json!({"type": "hello", "v": 1, "topics": ["view", "pending"]});
    let mut ws = stream(&addr, hello).await;
    assert_eq!(next(&mut ws).await["type"], "welcome");
    let snapshot = next(&mut ws).await;
    let id = "01".repeat(16);
    let item = &snapshot["pending"][0];
    assert_eq!(
        (
            &item["id"],
            &item["name"],
            &item["args"],
            &item["applyAt"],
            &item["key"]
        ),
        (
            &json!(id),
            &json!("jam"),
            &frames,
            &json!("7:1"),
            &json!(["/mode"])
        ),
        "{snapshot}"
    );
    assert_eq!(item["record"]["status"], "scheduled");
    hold(4, vec![pending(1, "jam", 8_000_000_000, frames.clone())]);
    let moved = json!({"id": id, "applyAt": "8:0", "key": ["/mode"]});
    assert_eq!(
        next(&mut ws).await,
        json!({"type": "pending", "log": 4, "change": moved})
    );
    let more = json!({"tc_frames": 6});
    hold(
        5,
        vec![
            pending(1, "jam", 8_000_000_000, frames.clone()),
            pending(2, "jam", 9_000_000_000, more.clone()),
        ],
    );
    let added = next(&mut ws).await;
    assert_eq!(
        (&added["log"], &added["add"]["args"]),
        (&json!(5), &more),
        "{added}"
    );
    let applied = record(
        1,
        "jam",
        Status::Applied,
        Requested::Absolute(8_000_000_000),
    );
    let mut cancelled = record(
        2,
        "jam",
        Status::Cancelled,
        Requested::Absolute(9_000_000_000),
    );
    cancelled.reason = Some("cancelled".into());
    *fake.settled.lock().unwrap() = vec![applied.clone(), cancelled];
    hold(6, Vec::new());
    assert_eq!(
        next(&mut ws).await,
        json!({"type": "command", "cursor": CURSOR, "id": id, "status": "applied", "record": applied.json()})
    );
    let gone = json!({"id": "02".repeat(16), "reason": "cancelled"});
    assert_eq!(
        next(&mut ws).await,
        json!({"type": "pending", "log": 6, "remove": gone})
    );
}

// A command or cancel sent on the stream is checked and answered as
// over REST, under the client key it names: an `ack` with the record,
// carrying the view's cursor once applied, or a `problem`.
#[tokio::test]
async fn a_stream_takes_commands_and_answers_each() {
    use mfdk_replica::entry::Via;
    let (addr, fake) = start(Fake::default()).await;
    let mut ws = stream(&addr, json!({"type": "hello", "v": 1, "topics": ["view"]})).await;
    assert_eq!(next(&mut ws).await["type"], "welcome");
    assert_eq!(next(&mut ws).await["type"], "snapshot");
    let send = async |ws: &mut Ws, m: Value| ws.send(Message::text(m.to_string())).await.unwrap();
    let jam = json!({"type": "command", "id": "k1", "name": "jam", "args": {"tc_frames": 1}});
    send(&mut ws, jam).await;
    let applied = record(1, "jam", Status::Applied, Requested::Immediate);
    let ack = json!({"type": "ack", "id": "k1", "record": applied.json(), "cursor": CURSOR});
    assert_eq!(next(&mut ws).await, ack);
    let (request, _) = fake.seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        (request.principal.via, request.key.as_deref()),
        (Via::Ws, Some("k1"))
    );
    let bits = json!({"type": "command", "id": "k2", "name": "set_user_bits", "args": {"bits": 1}});
    send(&mut ws, bits).await;
    let locked = Problem::locked(CommandId([2; 16]), 9_000_000_000).body();
    assert_eq!(
        next(&mut ws).await,
        json!({"type": "problem", "id": "k2", "problem": locked})
    );
    let target = "01".repeat(16);
    send(
        &mut ws,
        json!({"type": "cancel", "id": "k3", "target": target}),
    )
    .await;
    let cancelled = record(1, "jam", Status::Cancelled, Requested::Absolute(5));
    assert_eq!(
        next(&mut ws).await,
        json!({"type": "ack", "id": "k3", "record": cancelled.json()})
    );
    assert_eq!(
        fake.cancel_keys.lock().unwrap().last(),
        Some(&Some("k3".into()))
    );
    for (m, code) in [
        (
            json!({"type": "command", "name": "jam", "args": {}}),
            "malformed",
        ),
        (
            json!({"type": "command", "id": "k4", "name": "nope", "args": {}}),
            "not_found",
        ),
    ] {
        send(&mut ws, m).await;
        assert_eq!(next(&mut ws).await["problem"]["code"], code);
    }
}

// A command or cancel on the stream needs the role its REST request
// needs, not only the viewer role the stream does; and a stream whose
// credentials no longer carry the viewer role, a token past its expiry
// or a session ended, closes 4003 at its next call or status read.
#[tokio::test]
async fn a_stream_checks_its_sender_for_each_command_and_while_open() {
    let viewer = |_: &hyper::HeaderMap| {
        Some(Principal {
            roles: vec!["viewer".into()],
            ..Principal::default()
        })
    };
    let (addr, fake) = start_as(Fake::default(), Arc::new(viewer)).await;
    let mut ws = stream(&addr, json!({"type": "hello", "v": 1, "topics": []})).await;
    assert_eq!(next(&mut ws).await["type"], "welcome");
    let jam = json!({"type": "command", "id": "k1", "name": "jam", "args": {"tc_frames": 1}});
    let cancel = json!({"type": "cancel", "id": "k2", "target": "01".repeat(16)});
    for m in [jam.clone(), cancel] {
        ws.send(Message::text(m.to_string())).await.unwrap();
        let refused = next(&mut ws).await;
        assert_eq!(
            (&refused["type"], &refused["problem"]["status"]),
            (&json!("problem"), &json!(403)),
            "{refused}"
        );
    }
    assert!(fake.seen.lock().unwrap().is_empty());
    assert!(fake.cancel_keys.lock().unwrap().is_empty());
    let valid = Arc::new(AtomicBool::new(true));
    let held = valid.clone();
    let expiring = move |_: &hyper::HeaderMap| {
        held.load(Ordering::Relaxed).then(|| Principal {
            roles: vec!["operator".into()],
            ..Principal::default()
        })
    };
    let (addr, _) = start_as(Fake::default(), Arc::new(expiring)).await;
    let hello = json!({"type": "hello", "v": 1, "topics": []});
    let (mut idle, mut sending) = (
        stream(&addr, hello.clone()).await,
        stream(&addr, hello).await,
    );
    assert_eq!(next(&mut idle).await["type"], "welcome");
    assert_eq!(next(&mut sending).await["type"], "welcome");
    valid.store(false, Ordering::Relaxed);
    sending.send(Message::text(jam.to_string())).await.unwrap();
    assert_eq!(next(&mut sending).await, json!({"close": 4003}));
    assert_eq!(next(&mut idle).await, json!({"close": 4003}));
}

// A command or cancel refused for its role leaves the `auth.refused` line
// on the stream that it leaves over REST. Run in a process of its own,
// whose standard output holds the records.
#[tokio::test]
async fn a_refused_command_leaves_a_line_on_either_route() {
    const CHILD: &str = "MFDK_AUTH_REFUSED_CHILD";
    let target = "01".repeat(16);
    if std::env::var_os(CHILD).is_some() {
        let viewer = |_: &hyper::HeaderMap| {
            Some(Principal {
                sub: "u2".into(),
                roles: vec!["viewer".into()],
                ..Principal::default()
            })
        };
        let (addr, _) = start_as(Fake::default(), Arc::new(viewer)).await;
        let body = "{\"args\": {\"tc_frames\": 1}}";
        call(&addr, "POST", "/api/v1/commands/jam", &[], body).await;
        let path = format!("/api/v1/commands/{target}:cancel");
        call(&addr, "POST", &path, &[], "").await;
        let mut ws = stream(&addr, json!({"type": "hello", "v": 1, "topics": []})).await;
        assert_eq!(next(&mut ws).await["type"], "welcome");
        let args = json!({"tc_frames": 1});
        for m in [
            json!({"type": "command", "id": "k1", "name": "jam", "args": args}),
            json!({"type": "cancel", "id": "k2", "target": target}),
        ] {
            ws.send(Message::text(m.to_string())).await.unwrap();
            assert_eq!(next(&mut ws).await["type"], "problem");
        }
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_refused_command_leaves_a_line_on_either_route"])
        .arg("--nocapture")
        .env(CHILD, "1")
        .output()
        .unwrap();
    let out = String::from_utf8(out.stdout).unwrap();
    let records = out.lines().filter_map(|l| l.find('{').map(|at| &l[at..]));
    let records = records.filter_map(|l| serde_json::from_str::<Value>(l).ok());
    let lines: Vec<_> = records
        .filter(|r| r["event"] == "auth.refused")
        .map(|r| json!([r["method"], r["target"], r["status"], r["subject"]]))
        .collect();
    let command = json!(["POST", "jam", 403, "u2"]);
    let cancel = json!(["POST", format!("{target}:cancel"), 403, "u2"]);
    assert_eq!(
        lines,
        [command.clone(), cancel.clone(), command, cancel],
        "{out}"
    );
}

// A stream opened by session cookie serves only the function's own
// origin: another site's page, which the browser sends the cookie from
// too, is closed 4003 before it reads or sends anything, as is an
// upgrade that names no origin, as REST treats a state change.
#[tokio::test]
async fn a_cookie_stream_serves_only_the_own_origin() {
    use hyper::header;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    const ORIGIN: &str = "https://fn.test";
    let (signin, session) = signed_in(ORIGIN).await;
    let (addr, fake) = start_as(Fake::default(), signin.clone()).await;
    let open = async |extra: &[(&'static str, &str)]| {
        let tcp = TcpStream::connect(&addr).await.unwrap();
        let mut req = format!("ws://{addr}/api/v1/ws")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert(header::COOKIE, session.parse().unwrap());
        for (k, v) in extra {
            req.headers_mut().insert(*k, v.parse().unwrap());
        }
        tokio_tungstenite::client_async(req, tcp).await.unwrap().0
    };
    for refused in [&[("origin", "https://evil.test")][..], &[]] {
        let mut ws = open(refused).await;
        assert_eq!(next(&mut ws).await, json!({"close": 4003}), "{refused:?}");
    }
    let hello = json!({"type": "hello", "v": 1, "topics": []});
    let jam = json!({"type": "command", "id": "k1", "name": "jam", "args": {"tc_frames": 1}});
    for own in [("origin", ORIGIN), ("sec-fetch-site", "same-origin")] {
        let mut ws = open(&[own]).await;
        for m in [&hello, &jam] {
            ws.send(Message::text(m.to_string())).await.unwrap();
        }
        assert_eq!(next(&mut ws).await["type"], "welcome");
        let ack = next(&mut ws).await;
        assert_eq!(ack["type"], "ack", "{own:?}: {ack}");
    }
    assert_eq!(fake.seen.lock().unwrap().len(), 2);
}

// A stream command's body is held to the size REST holds a body to:
// 64 KiB is taken, a byte more is refused 413, though the message
// around it fits the stream's cap.
#[tokio::test]
async fn a_stream_command_body_is_capped_as_rest_caps_one() {
    let (addr, _) = start(Fake::default()).await;
    let mut ws = stream(&addr, json!({"type": "hello", "v": 1, "topics": []})).await;
    assert_eq!(next(&mut ws).await["type"], "welcome");
    for (extra, refused) in [(0, false), (1, true)] {
        let mut body = json!({"args": {"tc_frames": 1}, "pad": ""});
        let pad = MAX_ENVELOPE - body.to_string().len() + extra;
        body["pad"] = json!("x".repeat(pad));
        assert_eq!(body.to_string().len(), MAX_ENVELOPE + extra);
        let mut m = body;
        (m["type"], m["id"], m["name"]) =
            (json!("command"), json!(format!("k{extra}")), json!("jam"));
        ws.send(Message::text(m.to_string())).await.unwrap();
        let answer = next(&mut ws).await;
        assert_eq!(answer["problem"]["status"] == 413, refused, "{answer}");
    }
}

// A connection holds at most `IN_FLIGHT` commands unanswered; the next
// is refused at once, and the held ones are each answered once they are.
#[tokio::test]
async fn a_stream_refuses_a_command_past_the_unanswered_bound() {
    let gate = Arc::new(Semaphore::new(0));
    let fake = Fake {
        gate: Some(gate.clone()),
        ..Fake::default()
    };
    let (addr, _) = start(fake).await;
    let mut ws = stream(&addr, json!({"type": "hello", "v": 1, "topics": []})).await;
    assert_eq!(next(&mut ws).await["type"], "welcome");
    for k in 0..=IN_FLIGHT {
        let m = json!({"type": "command", "id": format!("c{k}"), "name": "jam", "args": {"tc_frames": 1}});
        ws.send(Message::text(m.to_string())).await.unwrap();
    }
    let refused = next(&mut ws).await;
    assert_eq!(
        (&refused["id"], &refused["problem"]["code"]),
        (
            &json!(format!("c{IN_FLIGHT}")),
            &json!("too_many_in_flight")
        )
    );
    gate.add_permits(IN_FLIGHT);
    for _ in 0..IN_FLIGHT {
        assert_eq!(next(&mut ws).await["type"], "ack");
    }
}

// A stream sends a declared telemetry topic's newest value, the one from
// before it opened first, once per credit and never without. A cursor the
// replica no longer holds takes the credit back with its snapshot. A
// credit for a topic the hello did not name, or of none, closes 4004.
#[tokio::test]
async fn a_stream_sends_telemetry_against_credit() {
    // `next` answers pings for as long as nothing else comes.
    let soon = async |ws: &mut Ws| {
        let message = tokio::time::timeout(DEADLINE, next(ws)).await;
        message.expect("a message")
    };
    let published = |at, value| Some(Published { at, value });
    let (tx, rx) = tokio::sync::watch::channel(published(1, json!([0.5, null])));
    let operator = |_: &hyper::HeaderMap| {
        Some(Principal {
            roles: vec!["operator".into()],
            ..Principal::default()
        })
    };
    let api = Api::new(&descriptor(), "tcgen", "sha256:00", Arc::new(operator)).unwrap();
    let api = api.publishing(2, [("meters".to_owned(), rx)].into());
    let (addr, fake) = start_api(Fake::default(), api).await;
    let topic = "telemetry:meters";
    let hello = json!({"type": "hello", "v": 1, "topics": ["view", topic, topic]});
    let mut ws = stream(&addr, hello).await;
    assert_eq!(soon(&mut ws).await["type"], "welcome");
    assert_eq!(soon(&mut ws).await["type"], "snapshot");
    let credit = |topic: &str, n: u64| {
        Message::text(json!({"type": "credit", "topic": topic, "n": n}).to_string())
    };
    let sent = |t: &str, value: Value| json!({"type": "telemetry", "topic": topic, "slot": 2, "t": t, "value": value});
    // A pong is the next message, so nothing came without credit.
    let quiet = async |ws: &mut Ws| {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let ping = json!({"type": "ping", "t": "quiet"});
        ws.send(Message::text(ping.to_string())).await.unwrap();
        assert_eq!(soon(ws).await, json!({"type": "pong", "t": "quiet"}));
    };
    quiet(&mut ws).await;
    ws.send(credit(topic, 2)).await.unwrap();
    assert_eq!(soon(&mut ws).await, sent("0:1", json!([0.5, null])));
    tx.send(published(2, json!([1.0, 2.0]))).unwrap();
    assert_eq!(soon(&mut ws).await, sent("0:2", json!([1.0, 2.0])));
    tx.send(published(3, json!([3.0, 3.0]))).unwrap();
    quiet(&mut ws).await;
    ws.send(credit(topic, 3)).await.unwrap();
    assert_eq!(soon(&mut ws).await, sent("0:3", json!([3.0, 3.0])));
    // The view moves to a change the ring then drops.
    let mut moved = Cursor::parse(CURSOR).unwrap();
    moved.at += 1;
    let ops = vec![json!({"op": "replace", "path": "/state/mode", "value": 1})];
    let delta = Delta {
        cursor: moved,
        ops,
        entries: vec![],
    };
    fake.deltas.lock().unwrap().push(delta);
    fake.steps.send_modify(|s| *s += 1);
    assert_eq!(soon(&mut ws).await["type"], "delta");
    fake.deltas.lock().unwrap().clear();
    fake.steps.send_modify(|s| *s += 1);
    assert_eq!(soon(&mut ws).await["type"], "snapshot");
    tx.send(published(4, json!([4.0, 4.0]))).unwrap();
    quiet(&mut ws).await;
    ws.send(credit(topic, 1)).await.unwrap();
    assert_eq!(soon(&mut ws).await, sent("0:4", json!([4.0, 4.0])));
    for (topic, n) in [("telemetry:other", 1), (topic, 0)] {
        let hello = json!({"type": "hello", "v": 1, "topics": ["telemetry:meters"]});
        let mut ws = stream(&addr, hello).await;
        assert_eq!(soon(&mut ws).await["type"], "welcome");
        ws.send(credit(topic, n)).await.unwrap();
        assert_eq!(soon(&mut ws).await, json!({"close": 4004}));
    }
}

// A hello of another version, or naming a topic not offered, closes
// 4004; an upgrade without the viewer role completes and closes 4003 at
// once, which a browser can read where a refused handshake is only 1006,
// and a request that is no upgrade is malformed.
#[tokio::test]
async fn a_stream_refused_closes_with_its_code() {
    let (addr, _) = start(Fake::default()).await;
    for hello in [
        json!({"type": "hello", "v": 2}),
        json!({"type": "hello", "v": 1, "topics": ["telemetry:level"]}),
    ] {
        let mut ws = stream(&addr, hello).await;
        assert_eq!(next(&mut ws).await, json!({"close": 4004}));
    }
    let r = call(&addr, "GET", "/api/v1/ws", &[], "").await;
    assert_eq!(
        (r.status, &r.body["code"]),
        (StatusCode::BAD_REQUEST, &json!("malformed"))
    );
    let nobody = |_: &hyper::HeaderMap| None;
    let (addr, _) = start_as(Fake::default(), Arc::new(nobody)).await;
    let mut ws = upgraded(&addr).await;
    assert_eq!(received(&mut ws).await, json!({"close": 4003}));
}

// A replica that leaves says so on the status topic and closes every
// stream 1001, so a client moves to another replica at once; an upgrade
// it reads from then on completes and closes 4005, not serving.
#[tokio::test]
async fn a_leaving_replica_closes_its_streams() {
    let (addr, fake) = start(Fake::default()).await;
    let hello = json!({"type": "hello", "v": 1, "topics": ["status"]});
    let mut status = stream(&addr, hello.clone()).await;
    let mut quiet = stream(&addr, json!({"type": "hello", "v": 1, "topics": []})).await;
    assert_eq!(next(&mut status).await["type"], "welcome");
    assert_eq!(next(&mut status).await["leaving"], false);
    assert_eq!(next(&mut quiet).await["type"], "welcome");
    fake.leaving.store(true, Ordering::Relaxed);
    let left = next(&mut status).await;
    assert_eq!(
        (&left["type"], &left["leaving"]),
        (&json!("status"), &json!(true))
    );
    assert_eq!(next(&mut status).await, json!({"close": 1001}));
    assert_eq!(next(&mut quiet).await, json!({"close": 1001}));
    let mut late = stream(&addr, hello).await;
    assert_eq!(received(&mut late).await, json!({"close": 4005}));
}

// A stream holds nothing for a client that does not take part: one that
// sends no hello within the send bound closes 4004, one that leaves the
// replica's ping unanswered until the next 4002, and a message longer
// than any a client sends 1009.
#[tokio::test]
async fn a_stream_closes_on_a_client_that_does_not_take_part() {
    let (addr, _) = start(Fake::default()).await;
    let silent = json!({"type": "hello", "v": 1, "topics": []});
    let idle = async {
        let mut ws = upgraded(&addr).await;
        assert_eq!(received(&mut ws).await, json!({"close": 4004}));
    };
    let deaf = async {
        let mut ws = stream(&addr, silent.clone()).await;
        assert_eq!(received(&mut ws).await["type"], "welcome");
        assert_eq!(received(&mut ws).await, json!({"type": "ping", "t": 1}));
        assert_eq!(received(&mut ws).await, json!({"close": 4002}));
    };
    let answering = async {
        let mut ws = stream(&addr, silent.clone()).await;
        assert_eq!(received(&mut ws).await["type"], "welcome");
        for t in 1..=2 {
            assert_eq!(received(&mut ws).await, json!({"type": "ping", "t": t}));
            let pong = json!({"type": "pong", "t": t}).to_string();
            ws.send(Message::text(pong)).await.unwrap();
        }
    };
    // A hello padded to the cap, and to one byte more.
    let padded = |extra| {
        let mut hello = json!({"type": "hello", "v": 1, "topics": [], "pad": ""});
        let pad = MAX_MESSAGE - hello.to_string().len() + extra;
        hello["pad"] = json!("x".repeat(pad));
        assert_eq!(hello.to_string().len(), MAX_MESSAGE + extra);
        hello
    };
    let largest = async {
        let mut ws = stream(&addr, padded(0)).await;
        assert_eq!(received(&mut ws).await["type"], "welcome");
    };
    let oversize = async {
        let mut ws = stream(&addr, padded(1)).await;
        assert_eq!(received(&mut ws).await, json!({"close": 1009}));
    };
    // A command whose body is the largest REST takes is answered, not
    // closed: the stream's members fit beside it.
    let command = async {
        let mut ws = stream(&addr, json!({"type": "hello", "v": 1, "topics": []})).await;
        assert_eq!(received(&mut ws).await["type"], "welcome");
        let head = r#"{"args":{"tc_frames":1}"#;
        let body = format!("{head}{}}}", " ".repeat(MAX_ENVELOPE - head.len() - 1));
        assert_eq!(body.len(), MAX_ENVELOPE);
        let m = format!(
            r#"{{"type":"command","id":"k1","name":"jam",{}"#,
            &body[1..]
        );
        ws.send(Message::text(m)).await.unwrap();
        assert_eq!(received(&mut ws).await["type"], "ack");
    };
    tokio::join!(idle, deaf, answering, largest, oversize, command);
}

async fn signed_in(origin: &str) -> (mfdk_api::Authenticate, String) {
    use hyper::{Method, header};
    use mfdk_api::Authenticator;
    use mfdk_api::issuer::Issuer;
    use mfdk_api::signin::{Keyring, LOGIN_COOKIE, SESSION_COOKIE, Session, SignIn};
    let ti = common::TestIssuer::start().await;
    let session = Session {
        origin: origin.into(),
        secret: common::SECRET.into(),
        scopes: "openid".into(),
        context: "ns/fn".into(),
    };
    let keys = Keyring::new([("k1".to_owned(), vec![7; 32])]).unwrap();
    let issuer = Issuer::new(ti.settings(), &ti.trust).unwrap();
    let signin = Arc::new(SignIn::new(issuer, session, keys));
    let get = async |path: &str, cookie: Option<String>| {
        let mut h = hyper::HeaderMap::new();
        if let Some(c) = cookie {
            h.insert(header::COOKIE, c.parse().unwrap());
        }
        let uri = path.parse().unwrap();
        signin.sign_in(&Method::GET, &uri, &h).unwrap().await
    };
    let cookie = |r: &hyper::Response<_>, name: &str| -> String {
        let set = r.headers().get_all(header::SET_COOKIE).iter();
        let mut pairs = set.map(|v| v.to_str().unwrap().split(';').next().unwrap().to_owned());
        pairs.find(|c| c.starts_with(&format!("{name}="))).unwrap()
    };
    let login = get("/auth/login?return=/ui", None).await;
    let callback = ti.authorize(login.headers()[header::LOCATION].to_str().unwrap());
    let path = callback.strip_prefix(origin).unwrap();
    let done = get(path, Some(cookie(&login, LOGIN_COOKIE))).await;
    let session = cookie(&done, SESSION_COOKIE);
    (signin, session)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "runs Node and headless Chromium"]
async fn browser_control_stream() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    let mut node = Command::new("node")
        .arg("../../clients/browser/browser.cjs")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut origin = String::new();
    BufReader::new(node.stdout.take().unwrap())
        .read_line(&mut origin)
        .unwrap();
    let (auth, cookie) = signed_in(origin.trim()).await;
    let mut addresses = vec![];
    let mut replicas = vec![];
    for version in 1..=2 {
        let mut descriptor: Value = serde_json::from_str(DESCRIPTOR).unwrap();
        descriptor["components"][0]["commands"]["jam"]["ui"] = json!({"maxRateHz":version});
        let api = Api::new(
            &descriptor,
            "tcgen",
            &format!("sha256:0{version}"),
            auth.clone(),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        addresses.push(listener.local_addr().unwrap().port());
        let fake = Arc::new(Fake::default());
        fake.admission
            .lock()
            .unwrap()
            .enabled
            .insert("jam".into(), true);
        tokio::spawn(serve(listener, Arc::new(api), fake.clone()));
        replicas.push(fake);
    }
    writeln!(
        node.stdin.take().unwrap(),
        "{}",
        json!({"ports":addresses,"cookie":cookie,"csp":mfdk_api::ui::CSP})
    )
    .unwrap();
    assert!(node.wait().unwrap().success());
    assert_eq!(replicas[0].arrived.load(Ordering::Acquire), 1);
    assert_eq!(replicas[1].arrived.load(Ordering::Acquire), 1);
}

// A request's credential counts once, whichever route answers it.
#[tokio::test]
async fn each_request_counts_its_credential_once() {
    let r = mfdk_obs::metrics::Registry::new();
    let token =
        mfdk_api::token::StaticToken::new(["held"]).reporting(mfdk_api::series::Auth::register(&r));
    let (addr, _fake) = start_as(Fake::default(), Arc::new(token)).await;
    let one = "/api/v1/commands/01010101010101010101010101010101";
    let cancel = format!("{one}:cancel");
    let mut sent = 0.0;
    for (method, path) in [("GET", "/api/v1/state"), ("GET", one), ("POST", &cancel)] {
        for bearer in ["Bearer held", "Bearer other"] {
            call(&addr, method, path, &[("authorization", bearer)], "").await;
        }
        sent += 1.0;
        assert_eq!(checks(&r, "token"), (sent, sent), "{method} {path}");
    }
}

// The streams open now, those resumed, and those reset: once for a
// cursor the replica no longer holds, at the start and while it serves,
// and once for a client that stops reading.
#[tokio::test]
async fn the_series_follow_the_streams() {
    let r = mfdk_obs::metrics::Registry::new();
    let viewer = |_: &hyper::HeaderMap| {
        Some(Principal {
            roles: vec!["viewer".into()],
            ..Principal::default()
        })
    };
    let descriptor: Value = serde_json::from_str(DESCRIPTOR).unwrap();
    let api = Api::new(&descriptor, "tcgen", "sha256:00", Arc::new(viewer)).unwrap();
    let api = api.reporting(mfdk_api::series::Streams::register(&r), Default::default());
    let (addr, fake) = start_api(Fake::default(), api).await;
    let read = || {
        let reset = |c| series(&r, &format!("mfdk_ui_stream_resets_total{{cause=\"{c}\"}}"));
        let resumed = series(&r, "mfdk_ui_resumes_total");
        (
            series(&r, "mfdk_ui_connections"),
            resumed,
            reset("ring"),
            reset("send"),
        )
    };
    assert_eq!(read(), (0.0, 0.0, 0.0, 0.0));
    let hello =
        |resume: String| json!({"type": "hello", "v": 1, "topics": ["view"], "resume": resume});
    let mut resumed = stream(&addr, hello(CURSOR.into())).await;
    assert_eq!(next(&mut resumed).await["type"], "welcome");
    assert_eq!(next(&mut resumed).await["type"], "resume");
    assert_eq!(read(), (1.0, 1.0, 0.0, 0.0));
    let step = |deltas| {
        *fake.deltas.lock().unwrap() = deltas;
        fake.steps.send_modify(|s| *s += 1);
    };
    let op = json!([{"op": "add", "path": "/state/w", "value": 1}]);
    step(vec![delta(101, op)]);
    assert_eq!(next(&mut resumed).await["type"], "delta");
    step(vec![]);
    assert_eq!(next(&mut resumed).await["type"], "snapshot");
    assert_eq!(read(), (1.0, 1.0, 1.0, 0.0));
    let gone = Cursor {
        at: 5,
        ..Cursor::parse(CURSOR).unwrap()
    };
    let mut reset = stream(&addr, hello(gone.to_string())).await;
    assert_eq!(next(&mut reset).await["type"], "welcome");
    assert_eq!(next(&mut reset).await["type"], "snapshot");
    assert_eq!(read(), (2.0, 1.0, 2.0, 0.0));
    drop((resumed, reset));
    let mut deaf = stream(&addr, hello(CURSOR.into())).await;
    assert_eq!(next(&mut deaf).await["type"], "welcome");
    assert_eq!(next(&mut deaf).await["type"], "resume");
    // More than the socket buffers hold, which the client never reads.
    let large = json!([{"op": "add", "path": "/state/w", "value": "x".repeat(32 << 20)}]);
    step(vec![delta(101, large)]);
    let dropped = async {
        while read() != (0.0, 2.0, 2.0, 1.0) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let ended = tokio::time::timeout(2 * mfdk_api::stream::SEND, dropped).await;
    assert!(ended.is_ok(), "{:?}", read());
    drop(deaf);
}

// What the API refuses counts for its command, over REST and the stream
// alike; what it hands to the backend it leaves to it.
#[tokio::test]
async fn a_refused_command_counts_on_either_route() {
    let r = mfdk_obs::metrics::Registry::new();
    let operator = |h: &hyper::HeaderMap| {
        (!h.contains_key("x-nobody")).then(|| Principal {
            roles: vec!["operator".into(), "viewer".into()],
            ..Principal::default()
        })
    };
    let descriptor: Value = serde_json::from_str(DESCRIPTOR).unwrap();
    let api = Api::new(&descriptor, "tcgen", "sha256:00", Arc::new(operator)).unwrap();
    let commands = mfdk_api::series::Commands::register(&r, &["jam", "set_user_bits"]);
    let api = api.reporting(mfdk_api::series::Streams::default(), commands);
    let (addr, _fake) = start_api(Fake::default(), api).await;
    let count = |command: &str, outcome: &str| {
        let labels = format!("{{command=\"{command}\",outcome=\"{outcome}\"}}");
        series(&r, &format!("mfdk_command_total{labels}"))
    };
    let read = || {
        (
            count("jam", "rejected_auth"),
            count("jam", "rejected_invalid"),
            count("set_user_bits", "rejected_invalid"),
            count("jam", "applied"),
        )
    };
    let (jam, bits) = ("/api/v1/commands/jam", "/api/v1/commands/set_user_bits");
    let good = "{\"args\": {\"tc_frames\": 1}}";
    assert_eq!(call(&addr, "POST", jam, &[], good).await.status, 200);
    assert_eq!(read(), (0.0, 0.0, 0.0, 0.0));
    call(&addr, "POST", jam, &[("x-nobody", "")], good).await;
    assert_eq!(read(), (1.0, 0.0, 0.0, 0.0));
    call(&addr, "POST", jam, &[], "{\"args\": {}}").await;
    assert_eq!(read(), (1.0, 1.0, 0.0, 0.0));
    call(&addr, "POST", bits, &[], "{\"args\": {\"bits\": 1}}").await;
    assert_eq!(read(), (1.0, 1.0, 1.0, 0.0));
    let mut ws = stream(&addr, json!({"type": "hello", "v": 1, "topics": ["view"]})).await;
    assert_eq!(next(&mut ws).await["type"], "welcome");
    assert_eq!(next(&mut ws).await["type"], "snapshot");
    for (name, args, counted) in [
        ("jam", json!({"tc_frames": 1}), (1.0, 1.0, 1.0, 0.0)),
        ("jam", json!({}), (1.0, 2.0, 1.0, 0.0)),
        ("set_user_bits", json!({"bits": 1}), (1.0, 2.0, 2.0, 0.0)),
    ] {
        let m = json!({"type": "command", "id": "k", "name": name, "args": args});
        ws.send(Message::text(m.to_string())).await.unwrap();
        next(&mut ws).await;
        assert_eq!(read(), counted, "{m}");
    }
}

// A command that was taken counts where it applies, so its refusal there
// counts nothing here, over REST and the stream alike.
#[tokio::test]
async fn a_command_refused_at_its_apply_counts_nothing_at_the_api() {
    let descriptor: Value = serde_json::from_str(DESCRIPTOR).unwrap();
    let operator = |_: &hyper::HeaderMap| {
        Some(Principal {
            roles: vec!["operator".into(), "viewer".into()],
            ..Principal::default()
        })
    };
    for (ended, code) in [
        (Status::Failed, "refused_at_apply"),
        (Status::Expired, "expired"),
    ] {
        let r = mfdk_obs::metrics::Registry::new();
        let api = Api::new(&descriptor, "tcgen", "sha256:00", Arc::new(operator)).unwrap();
        let commands = mfdk_api::series::Commands::register(&r, &["jam"]);
        let api = api.reporting(mfdk_api::series::Streams::default(), commands);
        let fake = Fake {
            ended: Some(ended),
            ..Fake::default()
        };
        let (addr, _fake) = start_api(fake, api).await;
        let args = json!({"tc_frames": 1});
        let body = json!({"args": args}).to_string();
        let answer = call(&addr, "POST", "/api/v1/commands/jam", &[], &body).await;
        assert_eq!(answer.body["code"], code);
        let mut ws = stream(&addr, json!({"type": "hello", "v": 1, "topics": ["view"]})).await;
        assert_eq!(next(&mut ws).await["type"], "welcome");
        assert_eq!(next(&mut ws).await["type"], "snapshot");
        let m = json!({"type": "command", "id": "k", "name": "jam", "args": args});
        ws.send(Message::text(m.to_string())).await.unwrap();
        next(&mut ws).await;
        let page = r.render();
        let mut total = page
            .lines()
            .filter(|l| l.starts_with("mfdk_command_total{"));
        assert!(total.all(|l| l.ends_with(" 0")), "{page}");
    }
}
