//! The API over a socket: routes, statuses, problem bodies, and the cap
//! on unanswered commands per HTTP/2 connection. A deadline only ends a
//! stuck test.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Request as HttpRequest, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use mfdk_api::{Api, Backend, Cursor, IN_FLIGHT, Problem, Record, Status, serve};
use mfdk_replica::entry::{CommandId, Principal, Request, Requested};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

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
    cancel_keys: Mutex<Vec<Option<String>>>,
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
        Ok(record(1, &request.name, status, request.requested))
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
        Ok(json!({"cursor": CURSOR, "view": {}}))
    }

    fn time(&self) -> Value {
        json!({"tai": "1:0"})
    }

    fn replicas(&self) -> Value {
        json!({"leader": 1})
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
    let descriptor: Value = serde_json::from_str(DESCRIPTOR).unwrap();
    let api = Arc::new(Api::new(&descriptor, "tcgen", "sha256:00", authenticate).unwrap());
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
    for (path, field) in [
        ("/api/v1/time", "tai"),
        ("/api/v1/replicas", "leader"),
        ("/api/v1/describe", "commands"),
        ("/api/v1/openapi.json", "paths"),
    ] {
        let r = call(&addr, "GET", path, &[], "").await;
        assert!(
            r.status == StatusCode::OK && r.body.get(field).is_some(),
            "{path}"
        );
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
