//! The OpenAPI document of each example, against its golden file under
//! `tests/golden/` and against the JSON Schema of OpenAPI 3.1 that the
//! OpenAPI Initiative publishes (`oas-3.1.schema.json`, its 2022-10-07
//! release).
//!
//! `MFDK_BLESS=1 cargo test` rewrites the golden files.

use std::path::{Path, PathBuf};

use mfdk_api::Api;
use serde_json::Value;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Each example's name and the document its descriptor serves.
fn documents() -> Vec<(String, Value)> {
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
            out.push((format!("{example}-{name}"), api.openapi().clone()));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(!out.is_empty(), "no example descriptors");
    out
}

/// The examples' documents, and one of a command without a description.
fn checked() -> Vec<(String, Value)> {
    let text = std::fs::read_to_string(root().join("examples/timecode/mfdk.descriptor.json"));
    let mut descriptor: Value = serde_json::from_str(&text.unwrap()).unwrap();
    let jam = descriptor["components"][0]["commands"]["jam"].as_object_mut();
    jam.unwrap().remove("description");
    let api = Api::new(
        &descriptor,
        "tcgen",
        "sha256:00",
        std::sync::Arc::new(|_: &hyper::HeaderMap| None),
    )
    .unwrap();
    let mut out = documents();
    out.push(("undocumented".into(), api.openapi().clone()));
    out
}

#[test]
fn each_examples_document_is_valid_openapi_3_1() {
    let text = include_str!("oas-3.1.schema.json");
    let schema: Value = serde_json::from_str(text).unwrap();
    let validator = jsonschema::draft202012::new(&schema).unwrap();
    for (name, document) in checked() {
        let errors: Vec<String> = validator
            .iter_errors(&document)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{name}: {errors:#?}");
    }
}

#[test]
fn each_examples_document_matches_its_golden_file() {
    let bless = std::env::var_os("MFDK_BLESS").is_some_and(|v| v == "1");
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let mut stale = Vec::new();
    for (name, document) in documents() {
        let path = dir.join(format!("{name}.openapi.json"));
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
