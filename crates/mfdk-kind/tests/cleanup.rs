//! An install that fails leaves nothing behind, and an engine that
//! restarts beside a ready release fails no case. kind, helm and kubectl
//! are one script that logs each call; its `helm install` fails with the
//! message in `FAKE_INSTALL`, if there is one.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;

/// The calls of a run of `cases` whose function install fails with
/// `message`, unless that is empty, and the run's exit code.
fn install(case: &str, message: &str, cases: &[&str]) -> (Vec<String>, Option<i32>) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("cleanup")
        .join(case);
    let _ = std::fs::remove_dir_all(&dir);
    for d in ["bin", "tmp", "checkout", "library"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    // A file of the repository: one written here can still be open for writing
    // in a process another test starts, and running it then fails.
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake.sh");
    for tool in ["kind", "helm", "kubectl"] {
        std::os::unix::fs::symlink(&fake, dir.join("bin").join(tool)).unwrap();
    }
    let descriptor =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/gain/mfdk.descriptor.json");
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
        .args(cases)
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
    let (calls, code) = install(
        "failed",
        "Error: context deadline exceeded",
        &["--case", "MFDK-CFG-004"],
    );
    assert_eq!(code, Some(2), "{calls:?}");
    cleaned(&calls).unwrap();
}

#[test]
fn a_refused_install_is_cleaned_up() {
    let (calls, code) = install(
        "refused",
        "Error: StatefulSet.apps \"fn-tcgen\" is invalid: spec: Forbidden",
        &["--case", "MFDK-CFG-004"],
    );
    assert_eq!(code, Some(1), "{calls:?}");
    cleaned(&calls).unwrap();
}

#[test]
fn function_waits_for_the_plain_domain_before_installing_engines() {
    let (calls, code) = install(
        "domain",
        "Error: context deadline exceeded",
        &["--function"],
    );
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

// An engine that exits 75 to join again refuses connections for a moment,
// while the release is ready. The fake refuses the first look at one
// engine's `/status`; the case goes on to its failover step, which ends at
// the Service the fake does not have.
#[test]
fn an_engine_that_restarts_is_asked_again() {
    let (calls, code) = install("restart", "", &["--case", "MFDK-RED-001"]);
    assert_eq!(code, Some(1), "{calls:?}");
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cleanup/restart/out/report.json");
    let report: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let reason = report["results"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("control stream failover"), "{reason}");
}

// The witness case waits for that engine too, and its pass names the exit.
#[test]
fn a_pass_names_the_exit_of_an_engine_that_restarted() {
    let (calls, code) = install("witness", "", &["--case", "MFDK-RED-007"]);
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cleanup/witness/out/report.json");
    let report: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(code, Some(0), "{report} {calls:?}");
    let observed = report["results"][0]["observed"].as_str().unwrap();
    let exit = "; in mode 2w; fn-count-1 last exited 75: rejoin: diverged";
    assert!(observed.ends_with(exit), "{observed}");
}
