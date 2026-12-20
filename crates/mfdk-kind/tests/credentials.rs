//! The CI step that keeps credentials out of the uploaded evidence, run
//! as the workflow runs it over evidence with one planted file.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;

fn step() -> String {
    let ci = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/ci.yml");
    let text = std::fs::read_to_string(ci).unwrap();
    let workflow: serde_yaml_ng::Value = serde_yaml_ng::from_str(&text).unwrap();
    let jobs = workflow["jobs"].as_mapping().unwrap();
    jobs.values()
        .flat_map(|job| job["steps"].as_sequence().into_iter().flatten())
        .find(|s| s["id"].as_str() == Some("credentials"))
        .and_then(|s| s["run"].as_str())
        .expect("a step with the id credentials")
        .to_owned()
}

/// The step's exit code over evidence that holds the chart's own values
/// and, unless `file` is empty, `text` at `file`.
fn check(case: &str, file: &str, text: &str) -> Option<i32> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("credentials")
        .join(case);
    let _ = std::fs::remove_dir_all(&dir);
    let evidence = dir.join("target/mfdk/kind");
    std::fs::create_dir_all(evidence.join("work/chart")).unwrap();
    std::fs::write(
        evidence.join("work/chart/values.yaml"),
        "auth:\n  mode: \"\"\n  token: false\n",
    )
    .unwrap();
    if !file.is_empty() {
        let at = evidence.join(file);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, text).unwrap();
    }
    Command::new("bash")
        .args(["-e", "-c", &step()])
        .current_dir(&dir)
        .output()
        .unwrap()
        .status
        .code()
}

#[test]
fn the_evidence_is_refused_with_a_credential_in_it() {
    const TOKEN: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6IkFCQyJ9";
    let token = format!("    token: {TOKEN}");
    let quoted = format!("token: \"{TOKEN}\"");
    let cases = [
        ("clean", "", "", 0),
        ("kubeconfig", "cluster/kubeconfig", "", 1),
        (
            "client-key",
            "ns/pod.log",
            "    client-key-data: LS0tLS1CRUdJTg==",
            1,
        ),
        ("pem", "ns/pod.log", "-----BEGIN EC PRIVATE KEY-----", 1),
        ("token", "ns/pod.log", &token, 1),
        ("quoted-token", "work/values.yaml", &quoted, 1),
    ];
    for (case, file, text, code) in cases {
        assert_eq!(check(case, file, text), Some(code), "{case}");
    }
}

#[test]
fn a_run_without_evidence_passes() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("credentials/none");
    std::fs::create_dir_all(&dir).unwrap();
    let out = Command::new("bash")
        .args(["-e", "-c", &step()])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
}
