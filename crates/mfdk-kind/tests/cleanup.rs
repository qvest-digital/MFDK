//! An install that fails leaves nothing behind, with kind, helm
//! and kubectl replaced by one script that logs each call. Its
//! `helm install` fails with the message in `FAKE_INSTALL`.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const FAKE: &str = r#"#!/bin/sh
tool=$(basename "$0")
echo "$tool $*" >> "$FAKE_LOG"
case "$tool $*" in
*" get nodes "*) exit 1 ;;
*" install mxl "*) exit 0 ;;
*" install "*) echo "$FAKE_INSTALL" >&2; exit 1 ;;
"kubectl "*" get "*) echo '{"items": []}' ;;
esac
exit 0
"#;

/// The calls of a run whose function install fails with
/// `message`, and the run's exit code.
fn failed_install(case: &str, message: &str, function: bool) -> (Vec<String>, Option<i32>) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("cleanup")
        .join(case);
    let _ = std::fs::remove_dir_all(&dir);
    for d in ["bin", "tmp", "checkout", "library"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let fake = dir.join("bin/fake");
    std::fs::write(&fake, FAKE).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    for tool in ["kind", "helm", "kubectl"] {
        std::os::unix::fs::symlink(&fake, dir.join("bin").join(tool)).unwrap();
    }
    let descriptor =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/count/mfdk.descriptor.json");
    let path = format!(
        "{}:{}",
        dir.join("bin").display(),
        std::env::var("PATH").unwrap()
    );
    let at = |d: &str| dir.join(d).to_string_lossy().into_owned();
    let run = Command::new(env!("CARGO_BIN_EXE_mfdk-kind"))
        .args(["--descriptor", &descriptor.to_string_lossy()])
        .args(["--library", &at("library")])
        .args(["--node-image", "kindest/node:test"])
        .args(["--image", "fn:test"])
        .args(if function {
            &["--function"][..]
        } else {
            &["--case", "MFDK-CFG-004"][..]
        })
        .args(["--checkout", &at("checkout")])
        .args(["--out", &at("out")])
        .env("PATH", path)
        .env("TMPDIR", dir.join("tmp"))
        .env("FAKE_LOG", dir.join("calls.log"))
        .env("FAKE_INSTALL", message)
        .output()
        .unwrap();
    let calls = std::fs::read_to_string(dir.join("calls.log")).unwrap_or_default();
    (calls.lines().map(String::from).collect(), run.status.code())
}

/// Whether a call after the failed install removes the release, its
/// pods and its namespace, each tolerating that it does not exist.
fn cleaned(calls: &[String]) -> Result<(), String> {
    let ns = "mfdk-cfg-004-1";
    let install = calls
        .iter()
        .position(|c| c.contains(" install fn "))
        .ok_or("no helm install")?;
    let after = &calls[install..];
    for (tool, want) in [
        (
            "helm",
            format!("uninstall fn --namespace {ns} --ignore-not-found"),
        ),
        (
            "kubectl",
            format!("delete pods --all -n {ns} --grace-period=0 --force --ignore-not-found"),
        ),
        (
            "kubectl",
            format!("delete namespace {ns} --wait=false --ignore-not-found"),
        ),
    ] {
        if !after
            .iter()
            .any(|c| c.starts_with(tool) && c.ends_with(&want))
        {
            return Err(format!(
                "no `{tool} ... {want}` after the install in {calls:?}"
            ));
        }
    }
    Ok(())
}

// A helm install can fail after it created some of the release's
// objects, and those pods would hold node CPU the next case needs.
#[test]
fn a_failed_install_is_cleaned_up() {
    let (calls, code) = failed_install("failed", "Error: context deadline exceeded", false);
    assert_eq!(code, Some(2), "{calls:?}");
    cleaned(&calls).unwrap();
}

#[test]
fn a_refused_install_is_cleaned_up() {
    let (calls, code) = failed_install(
        "refused",
        "Error: StatefulSet.apps \"fn-tcgen\" is invalid: spec: Forbidden",
        false,
    );
    assert_eq!(code, Some(1), "{calls:?}");
    cleaned(&calls).unwrap();
}

#[test]
fn function_waits_for_the_plain_domain_before_installing_engines() {
    let (calls, code) = failed_install("domain", "Error: context deadline exceeded", true);
    assert_eq!(code, Some(2));
    let installs: Vec<_> = calls.iter().filter(|c| c.contains(" install ")).collect();
    assert!(
        installs[0].contains(" install mxl oci://")
            && installs[0].contains("/charts/mxl-k8s --version ")
    );
    assert!(installs[0].ends_with("--set agent.csi.enabled=false --wait"));
    assert!(installs[1].contains(" install fn "));
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cleanup/domain/out/report.json");
    let report: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let cold = report["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "MFDK-RED-009")
        .unwrap();
    assert_eq!(cold["status"], "error");
    assert!(cold["observed"].as_str().unwrap().contains("Soft RT only"));
}
