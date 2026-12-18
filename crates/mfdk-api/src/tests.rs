use super::*;

const DESCRIPTOR: &str = include_str!("../../../examples/timecode/mfdk.descriptor.json");

fn api() -> Api {
    let descriptor: Value = serde_json::from_str(DESCRIPTOR).unwrap();
    Api::new(&descriptor, "tcgen", "sha256:00").unwrap()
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
        let checked = api.request("jam", bytes.as_bytes(), None);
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
        .request("jam", body.to_string().as_bytes(), Some("k1".into()))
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
        .request("jam", br#"{"args": {"tc_frames": 1}}"#, None)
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
        api.request("nope", b"{}", None).unwrap_err().code,
        "not_found"
    );
    assert_eq!(
        api.request("jam", b"{", None).unwrap_err().code,
        "malformed"
    );
    let scheduled =
        br#"{"args": {"tc_frames": 1}, "activation": {"mode": "activate_scheduled_absolute"}}"#;
    assert_eq!(
        api.request("jam", scheduled, None).unwrap_err().code,
        "schema"
    );
}

#[test]
fn describe_carries_each_command_with_its_argument_schema() {
    let api = api();
    assert_eq!(api.describe["api"], "mfdk-control/1");
    assert_eq!(api.describe["descriptor"], "sha256:00");
    for (name, entry) in commands() {
        let d = &api.describe["commands"][&name];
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
        param("status=scheduled&key=%2Fprogram", "key").as_deref(),
        Some("/program")
    );
    assert_eq!(param("status=scheduled", "key"), None);
    assert_eq!(param("key=%2", "key"), None);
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
