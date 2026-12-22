use super::*;

const DESCRIPTOR: &str = include_str!("../../../examples/timecode/mfdk.descriptor.json");

fn api() -> Api {
    let descriptor: Value = serde_json::from_str(DESCRIPTOR).unwrap();
    Api::new(
        &descriptor,
        "tcgen",
        "sha256:00",
        std::sync::Arc::new(|_: &hyper::HeaderMap| None),
    )
    .unwrap()
}

/// A principal holding `roles`.
fn with(roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        roles: roles.iter().map(|r| r.to_string()).collect(),
        ..Principal::default()
    })
}

fn operator() -> Option<Principal> {
    with(&["operator"])
}

fn commands() -> Vec<(String, Value)> {
    let descriptor: Value = serde_json::from_str(DESCRIPTOR).unwrap();
    let commands = descriptor["components"][0]["commands"].as_object().unwrap();
    commands
        .iter()
        .map(|(n, e)| (n.clone(), e.clone()))
        .collect()
}

// One operation per command, named after it, carrying its declaration.
#[test]
fn the_document_has_one_operation_per_command_with_its_declaration() {
    let api = api();
    let doc = api.openapi();
    assert_eq!(doc["openapi"], "3.1.0");
    for (name, entry) in commands() {
        let op = &doc["paths"][format!("/api/v1/commands/{name}")]["post"];
        assert_eq!(op["operationId"], name);
        for (x, field) in [
            ("x-mfdk-digest", "digest"),
            ("x-mfdk-keys", "keys"),
            ("x-mfdk-effect", "effect"),
            ("x-mfdk-timing", "timing"),
            ("x-mfdk-lock", "lock"),
            ("x-mfdk-role", "role"),
        ] {
            assert_eq!(op[x], entry[field], "{name} {x}");
        }
        let codes = &op["responses"]["423"]["content"]["application/problem+json"]["schema"]["properties"]
            ["code"]["enum"];
        assert_eq!(codes, &json!(["locked"]));
        assert_eq!(
            op["responses"]["202"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/Record"
        );
    }
    for path in [
        "/api/v1/commands/{id}",
        "/api/v1/commands/{id}:cancel",
        "/api/v1/commands",
        "/api/v1/state",
        "/api/v1/time",
        "/api/v1/replicas",
        "/api/v1/describe",
        "/api/v1/openapi.json",
    ] {
        assert!(doc["paths"].get(path).is_some(), "{path}");
    }
}

// The request schema of an operation is the one the server checks: a
// body it refuses is refused by the served schema alike, and one it
// takes passes it.
#[test]
fn the_server_checks_a_request_with_the_schema_it_serves() {
    let api = api();
    let served = |name: &str| {
        let schema = &api.openapi()["paths"][format!("/api/v1/commands/{name}")]["post"]["requestBody"]
            ["content"]["application/json"]["schema"];
        jsonschema::draft202012::new(schema).unwrap()
    };
    let bodies = [
        (json!({"args": {"tc_frames": 7}}), true),
        (
            json!({"args": {"tc_frames": 7}, "late": "reject", "preempt": true}),
            true,
        ),
        (json!({"args": {"tc_frames": -1}}), false),
        (json!({"args": {"tc_frames": 4294967296_u64}}), false),
        (json!({"args": {}}), false),
        (json!({"args": {"tc_frames": 7, "x": 1}}), false),
        (json!({"args": {"tc_frames": 7}, "late": "never"}), false),
        (
            json!({"args": {"tc_frames": 7}, "activation": {"mode": "now"}}),
            false,
        ),
        (json!({"args": {"tc_frames": 7}, "expires": "soon"}), false),
        (json!({"tc_frames": 7}), false),
    ];
    let jam = served("jam");
    for (body, ok) in bodies {
        let bytes = body.to_string();
        let checked = api.request(
            "jam",
            bytes.as_bytes(),
            None,
            with(&["operator", "preempt"]),
        );
        assert_eq!(checked.is_ok(), ok, "{body}");
        assert_eq!(jam.is_valid(&body), ok, "{body}");
        if !ok {
            assert_eq!(checked.unwrap_err().code, "schema", "{body}");
        }
    }
}

// A checked request carries the command's digest, its arguments in the
// canonical encoding, and the activation, late policy, expiry and
// preempt the body asked for.
#[test]
fn a_request_carries_what_the_body_asks_for() {
    let api = api();
    let body = json!({
        "args": {"tc_frames": 90000},
        "activation": {"mode": "activate_scheduled_absolute", "requested_time": "100:5"},
        "late": "reject",
        "expires": "101:0",
        "preempt": true,
    });
    let r = api
        .request(
            "jam",
            body.to_string().as_bytes(),
            Some("k1".into()),
            with(&["operator", "preempt"]),
        )
        .unwrap();
    let entry = &commands().into_iter().find(|(n, _)| n == "jam").unwrap().1;
    assert_eq!(Some(r.digest), digest(entry["digest"].as_str().unwrap()));
    assert_eq!(r.key.as_deref(), Some("k1"));
    assert_eq!(r.principal.via, Via::Http);
    assert_eq!(r.requested, Requested::Absolute(100_000_000_005));
    assert_eq!(r.late, Late::Reject);
    assert_eq!(r.expires, Some(101_000_000_000));
    assert!(r.preempt);
    let args = &api.commands["jam"].args;
    assert_eq!(
        codec::decode(args, &r.args).unwrap(),
        json!({"tc_frames": 90000})
    );
    let plain = api
        .request("jam", br#"{"args": {"tc_frames": 1}}"#, None, operator())
        .unwrap();
    assert_eq!(
        (plain.requested, plain.late, plain.expires, plain.preempt),
        (Requested::Immediate, Late::Earliest, None, false)
    );
}

#[test]
fn an_unknown_command_or_a_body_that_is_no_json_is_refused() {
    let api = api();
    assert_eq!(
        api.request("nope", b"{}", None, operator())
            .unwrap_err()
            .code,
        "not_found"
    );
    assert_eq!(
        api.request("jam", b"{", None, operator()).unwrap_err().code,
        "malformed"
    );
    let scheduled =
        br#"{"args": {"tc_frames": 1}, "activation": {"mode": "activate_scheduled_absolute"}}"#;
    assert_eq!(
        api.request("jam", scheduled, None, operator())
            .unwrap_err()
            .code,
        "schema"
    );
}

#[test]
fn describe_carries_each_command_with_its_argument_schema() {
    let api = api();
    let describe: Value = serde_json::from_slice(&api.documents[2]).unwrap();
    assert_eq!(describe["api"], "mfdk-control/1");
    assert_eq!(describe["descriptor"], "sha256:00");
    for (name, entry) in commands() {
        let d = &describe["commands"][&name];
        assert_eq!(d["digest"], entry["digest"]);
        assert_eq!(d["schema"]["type"], "object", "{name}");
    }
}

#[test]
fn ids_and_query_parameters_read_as_written() {
    let id = CommandId([0xab; 16]);
    assert_eq!(parse_id(&id_string(id)), Some(id));
    assert_eq!(parse_id("AB"), None);
    assert_eq!(parse_id(&"AB".repeat(16)), None);
    assert_eq!(
        param("status=scheduled&key=%2Fprogram", "key"),
        Ok(Some("/program".into()))
    );
    assert_eq!(param("status=scheduled", "key"), Ok(None));
    assert_eq!(param("key=%2", "key"), Err(malformed("key")));
}

// The 65th unanswered command on a connection finds no slot; a slot
// answered frees one.
#[test]
fn a_connection_holds_at_most_64_unanswered_commands() {
    let in_flight = AtomicUsize::new(0);
    let slots: Vec<_> = (0..IN_FLIGHT)
        .map(|_| Slot::take(&in_flight).unwrap())
        .collect();
    assert!(Slot::take(&in_flight).is_none());
    assert_eq!(in_flight.load(Ordering::Acquire), IN_FLIGHT);
    drop(slots);
    assert!(Slot::take(&in_flight).is_some());
    assert_eq!(in_flight.load(Ordering::Acquire), 0);
}

// Only an established identity writes, holding the command's declared
// role or one above it; preempting a lock needs the preempt role as well.
#[test]
fn a_request_needs_an_identity_with_the_declared_role() {
    let api = api();
    let body = br#"{"args": {"tc_frames": 1}}"#;
    let code = |principal| api.request("jam", body, None, principal).unwrap_err().code;
    assert_eq!(code(None), "unauthenticated");
    assert_eq!(code(with(&["viewer"])), "forbidden");
    let admin = api.request("jam", body, None, with(&["admin"])).unwrap();
    assert_eq!(admin.principal.via, Via::Http);
    let preempt = br#"{"args": {"tc_frames": 1}, "preempt": true}"#;
    let refused = api.request("jam", preempt, None, operator()).unwrap_err();
    assert_eq!(refused.code, "forbidden");
    let both = with(&["operator", "preempt"]);
    assert!(api.request("jam", preempt, None, both).unwrap().preempt);
}

// The served schema offers only the modes a command declares, and a
// command declared `late: reject` is never stamped late, whether the
// request names a policy or not.
#[test]
fn a_request_is_held_to_the_declared_timing() {
    let mut descriptor: Value = serde_json::from_str(DESCRIPTOR).unwrap();
    let timing = &mut descriptor["components"][0]["commands"]["jam"]["timing"];
    timing["modes"] = json!(["absolute"]);
    timing["late"] = json!("reject");
    let api = Api::new(
        &descriptor,
        "tcgen",
        "sha256:00",
        std::sync::Arc::new(|_: &hyper::HeaderMap| None),
    )
    .unwrap();
    let request = |body: &str| api.request("jam", body.as_bytes(), None, operator());
    let code = |body: &str| request(body).unwrap_err().code;
    assert_eq!(code(r#"{"args": {"tc_frames": 1}}"#), "schema");
    let immediate = r#"{"args": {"tc_frames": 1}, "activation": {"mode": "activate_immediate"}}"#;
    assert_eq!(code(immediate), "schema");
    let absolute = r#"{"args": {"tc_frames": 1}, "activation": {"mode": "activate_scheduled_absolute", "requested_time": "9:0"}}"#;
    assert_eq!(request(absolute).unwrap().late, Late::Reject);
    let earliest = r#"{"args": {"tc_frames": 1}, "activation": {"mode": "activate_scheduled_absolute", "requested_time": "9:0"}, "late": "earliest"}"#;
    assert_eq!(code(earliest), "schema");
}

// A retryable problem says when to retry: a replica not serving yet at
// once, any other after a second.
#[test]
fn a_retryable_problem_says_when_to_retry() {
    let after = |code| {
        let r = crate::problem(&Problem::new(code));
        r.headers().get(hyper::header::RETRY_AFTER).cloned()
    };
    assert_eq!(after("not_serving").unwrap(), "0");
    assert_eq!(after("schedule_full").unwrap(), "1");
    assert_eq!(after("schema"), None);
}

// A cursor reads back as written, and nothing else reads as one: its
// string is 48 lowercase hex digits.
#[test]
fn a_cursor_reads_back_as_written_and_only_so() {
    let c = Cursor {
        epoch: u64::MAX,
        at: 1_798_761_600_000_000_000,
        hash: 0,
    };
    assert_eq!(Cursor::parse(&c.to_string()), Some(c));
    let text = c.to_string();
    for bad in [
        &text[1..],
        &format!("{text}0"),
        &text.to_uppercase(),
        &format!("+{}", &text[1..]),
        "",
    ] {
        assert_eq!(Cursor::parse(bad), None, "{bad}");
    }
}

static AUDITED: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());

/// The audit of a submission to `target`, written to [`AUDITED`].
fn audit(target: &str) -> Audit {
    let p = Principal {
        iss: "https://issuer.test".into(),
        sub: "u1".into(),
        client_id: "mfdk".into(),
        roles: vec!["operator".into()],
        ..Principal::default()
    };
    Audit::begin(target, &p, |r| AUDITED.lock().unwrap().push(r))
}

// An audit record names who sent a write and what it was answered; a
// request that ends before its answer, as when its client goes away, is
// recorded abandoned, once.
#[test]
fn an_audit_record_is_written_once_answered_or_abandoned() {
    let scheduled = json!({"id": "ab", "status": "scheduled"});
    audit("set").answered(202, &scheduled);
    let locked = json!({"code": "locked", "status": 423});
    audit("ab:cancel").answered(423, &locked);
    drop(audit("gone"));
    let object = audit("w").with("object", json!(["root"]));
    object.answered(405, &json!({"status": "refused"}));
    let written = std::mem::take(&mut *AUDITED.lock().unwrap());
    assert_eq!(
        written[0],
        json!({"target": "set", "id": "ab", "status": 202, "outcome": "scheduled",
               "issuer": "https://issuer.test", "subject": "u1", "client": "mfdk",
               "roles": ["operator"]})
    );
    assert_eq!(written[1]["outcome"], "locked");
    assert_eq!(
        (&written[2]["target"], &written[2]["outcome"]),
        (&json!("gone"), &json!("abandoned"))
    );
    assert_eq!(
        (&written[3]["object"], &written[3]["outcome"]),
        (&json!(["root"]), &json!("refused"))
    );
    assert_eq!(written.len(), 4);
}

// A submission or a cancel is audited only once its role and preempt
// checks passed. One refused 401 or 403 leaves an `auth.refused` line
// instead, under the event rate limit, so a client cannot flood the
// audit log.
#[test]
fn only_a_request_past_its_role_checks_is_audited() {
    static BEGUN: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());
    let mut api = api();
    api.audit = |r| BEGUN.lock().unwrap().push(r);
    let body = br#"{"args": {"tc_frames": 1}}"#;
    let preempt = br#"{"args": {"tc_frames": 1}, "preempt": true}"#;
    assert!(api.submission("jam", body, None, None).is_err());
    assert!(
        api.submission("jam", body, None, with(&["viewer"]))
            .is_err()
    );
    assert!(api.submission("jam", preempt, None, operator()).is_err());
    assert!(api.cancelling("ab:cancel", with(&["viewer"])).is_err());
    assert!(BEGUN.lock().unwrap().is_empty());
    let (_, audit) = api.submission("jam", body, None, operator()).unwrap();
    audit.answered(202, &json!({"status": "scheduled"}));
    drop(api.cancelling("ab:cancel", operator()).unwrap());
    let begun: Vec<_> = BEGUN
        .lock()
        .unwrap()
        .iter()
        .map(|r| (r["target"].clone(), r["outcome"].clone()))
        .collect();
    assert_eq!(
        begun,
        [
            (json!("jam"), json!("scheduled")),
            (json!("ab:cancel"), json!("abandoned"))
        ]
    );
    let viewer = Principal {
        sub: "u2".into(),
        roles: vec!["viewer".into()],
        ..Principal::default()
    };
    let unknown = json!({"method": "POST", "target": "jam", "status": 401});
    assert_eq!(refusal(&Method::POST, "jam", None, 401), Some(unknown));
    let line = refusal(&Method::POST, "jam", Some(&viewer), 403).unwrap();
    assert_eq!(
        (&line["subject"], &line["roles"]),
        (&json!("u2"), &json!(["viewer"]))
    );
    assert_eq!(refusal(&Method::POST, "jam", Some(&viewer), 422), None);
}

// A full limit logs its first refusal, then one every FULL_EVERY.
#[test]
fn a_full_limit_is_logged_once_an_interval() {
    let limit = Limit::new("streams", 0);
    let first = Instant::now();
    let due = [0, 1, 9, 10, 11, 20].map(|s| limit.due(first + Duration::from_secs(s)));
    assert_eq!(due, [true, false, false, true, false, true]);
}
