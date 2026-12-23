//! The OpenAPI and AsyncAPI documents of each example, against their
//! golden files under `tests/golden/` and against the JSON Schemas the
//! two projects publish: OpenAPI 3.1's 2022-10-07 release
//! (`oas-3.1.schema.json`) and AsyncAPI 3.0.0's, less what its `$comment`
//! names (`asyncapi-3.0.schema.json`).
//!
//! `MFDK_BLESS=1 cargo test` rewrites the golden files.

use std::path::{Path, PathBuf};

use mfdk_api::Api;
use serde_json::Value;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Each example's name and the API its descriptor gives.
fn apis() -> Vec<(String, Api)> {
    let mut out = Vec::new();
    for dir in std::fs::read_dir(root().join("examples")).unwrap() {
        let dir = dir.unwrap().path();
        let Ok(text) = std::fs::read_to_string(dir.join("mfdk.descriptor.json")) else {
            continue;
        };
        let descriptor: Value = serde_json::from_str(&text).unwrap();
        for component in descriptor["components"].as_array().unwrap() {
            let name = component["name"].as_str().unwrap();
            let api = Api::new(
                &descriptor,
                name,
                "sha256:00",
                std::sync::Arc::new(|_: &hyper::HeaderMap| None),
            )
            .unwrap();
            let example = dir.file_name().unwrap().to_string_lossy();
            out.push((format!("{example}-{name}"), api));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(!out.is_empty(), "no example descriptors");
    out
}

/// The examples' APIs, and one of a command without a description and of
/// telemetry topics.
fn checked() -> Vec<(String, Api)> {
    let text = std::fs::read_to_string(root().join("examples/timecode/mfdk.descriptor.json"));
    let mut descriptor: Value = serde_json::from_str(&text.unwrap()).unwrap();
    let jam = descriptor["components"][0]["commands"]["jam"].as_object_mut();
    jam.unwrap().remove("description");
    descriptor["telemetry"] = serde_json::json!({
        "frame": {"type": "u64", "maxHz": 1},
        "meters": {"type": {"struct": {"peak": "f32[2]", "rms": "f32[2]"}}, "maxHz": 50},
    });
    let api = Api::new(
        &descriptor,
        "tcgen",
        "sha256:00",
        std::sync::Arc::new(|_: &hyper::HeaderMap| None),
    )
    .unwrap();
    let mut out = apis();
    out.push(("undocumented".into(), api));
    out
}

#[test]
fn each_examples_document_is_valid_openapi_3_1() {
    let text = include_str!("oas-3.1.schema.json");
    let schema: Value = serde_json::from_str(text).unwrap();
    let validator = jsonschema::draft202012::new(&schema).unwrap();
    for (name, api) in checked() {
        let errors: Vec<String> = validator
            .iter_errors(api.openapi())
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{name}: {errors:#?}");
    }
}

// The document is valid AsyncAPI, and each of its references, which its
// schema does not follow, names something it holds.
#[test]
fn each_examples_stream_document_is_valid_asyncapi_3_0() {
    let text = include_str!("asyncapi-3.0.schema.json");
    let schema: Value = serde_json::from_str(text).unwrap();
    let validator = jsonschema::draft7::new(&schema).unwrap();
    for (name, api) in checked() {
        let document = api.asyncapi();
        let errors: Vec<String> = validator
            .iter_errors(document)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{name}: {errors:#?}");
        let text = document.to_string();
        let refs: Vec<&str> = (text.split(r##""$ref":"#"##).skip(1))
            .map(|r| r.split('"').next().unwrap())
            .collect();
        assert!(refs.len() > 20);
        for r in refs {
            assert!(document.pointer(r).is_some(), "{name}: {r}");
        }
        let mut broken = document.clone();
        broken["channels"]["stream"]["adress"] = "/".into();
        assert!(!validator.is_valid(&broken));
    }
}

// A node id is a 64-bit hash, which a browser rounds when it comes as a
// JSON number: no schema of a field that names nodes takes one.
#[test]
fn no_node_id_is_typed_as_a_number() {
    fn walk<'a>(v: &'a Value, found: &mut Vec<(&'a str, &'a Value)>) {
        for (name, schema) in v["properties"].as_object().into_iter().flatten() {
            if ["replica", "leader", "voters", "learners"].contains(&name.as_str()) {
                found.push((name, schema));
            }
        }
        match v {
            Value::Object(o) => o.values().for_each(|v| walk(v, found)),
            Value::Array(a) => a.iter().for_each(|v| walk(v, found)),
            _ => {}
        }
    }
    let id = u64::MAX;
    for (name, api) in checked() {
        let mut found = Vec::new();
        walk(&api.openapi()["paths"]["/api/v1/replicas"], &mut found);
        walk(&api.asyncapi()["components"]["messages"], &mut found);
        let mut names: Vec<&str> = found.iter().map(|(n, _)| *n).collect();
        names.sort();
        let want = [
            "leader", "leader", "learners", "replica", "replica", "replica", "voters",
        ];
        assert_eq!(names, want, "{name}");
        for (field, schema) in found {
            let schema = jsonschema::draft202012::new(schema).unwrap();
            for number in [serde_json::json!(id), serde_json::json!([id])] {
                assert!(!schema.is_valid(&number), "{name}: {field} takes {number}");
            }
        }
    }
}

#[test]
fn each_examples_document_matches_its_golden_file() {
    let bless = std::env::var_os("MFDK_BLESS").is_some_and(|v| v == "1");
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let mut stale = Vec::new();
    for (path, document) in apis().iter().flat_map(|(name, api)| {
        let at = |kind: &str| dir.join(format!("{name}.{kind}.json"));
        [
            (at("openapi"), api.openapi().clone()),
            (at("asyncapi"), api.asyncapi().clone()),
        ]
    }) {
        let text = serde_json::to_string_pretty(&document).unwrap() + "\n";
        if bless {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(&path, &text).unwrap();
        } else if std::fs::read_to_string(&path).ok().as_deref() != Some(&text) {
            stale.push(path.display().to_string());
        }
    }
    assert!(
        stale.is_empty(),
        "stale, rerun with MFDK_BLESS=1: {stale:?}"
    );
}
