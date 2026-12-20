//! `mfdk-compare` against the previous release's descriptor.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn descriptor(commands: &[&str], gain_default: i64) -> Value {
    let commands: serde_json::Map<String, Value> = commands
        .iter()
        .map(|c| (c.to_string(), json!({"digest": format!("sha256:{c}")})))
        .collect();
    json!({
        "function": {"name": "gain", "computeVersion": 1},
        "parameters": {"gain": {"change": "key", "default": gain_default}},
        "components": [{
            "profile": {"values": ["singleton"], "default": "singleton"},
            "commands": commands,
        }],
    })
}

fn file(test: &str, name: &str, value: &Value) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("compare")
        .join(test);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, value.to_string()).unwrap();
    path
}

fn compare(test: &str, old: &Value, previous: &str, new: &Value, version: &str) -> Output {
    let old = file(test, "previous.json", old);
    let new = file(test, "descriptor.json", new);
    Command::new(env!("CARGO_BIN_EXE_mfdk-compare"))
        .args(["--descriptor", new.to_str().unwrap(), "--version", version])
        .args([
            "--previous",
            old.to_str().unwrap(),
            "--previous-version",
            previous,
        ])
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn it_prints_the_change_class_of_the_step() {
    let old = descriptor(&["reset"], 0);
    let o = compare("roll", &old, "1.2.0", &old, "1.2.1");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(stdout(&o), "change: roll\n");
    let o = compare("key", &old, "1.2.0", &descriptor(&["reset"], 1), "1.3.0");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(stdout(&o), "change: key\n");
}

#[test]
fn a_new_command_needs_no_major_version() {
    let o = compare(
        "added",
        &descriptor(&["reset"], 0),
        "1.2.0",
        &descriptor(&["reset", "hold"], 0),
        "1.2.1",
    );
    assert_eq!(o.status.code(), Some(0), "{}", stdout(&o));
}

#[test]
fn a_dropped_command_needs_a_major_version() {
    let old = descriptor(&["hold", "reset"], 0);
    let new = descriptor(&["reset"], 0);
    let refused = compare("minor", &old, "1.2.0", &new, "1.3.0");
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(
        stdout(&refused),
        "change: roll\nthe command hold was removed\n"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("1.3.0: the command hold was removed since 1.2.0 without a major version"),
        "{stderr}"
    );
    assert_eq!(
        compare("major", &old, "1.2.0", &new, "2.0.0").status.code(),
        Some(0)
    );
}

#[test]
fn below_one_a_minor_version_is_a_major_one() {
    let old = descriptor(&["hold", "reset"], 0);
    let new = descriptor(&["reset"], 0);
    assert_eq!(
        compare("zero-minor", &old, "0.3.1", &new, "0.4.0")
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        compare("zero-patch", &old, "0.3.1", &new, "0.3.2")
            .status
            .code(),
        Some(1)
    );
    assert_eq!(
        compare("zero-pre", &old, "0.3.1", &new, "0.4.0-rc.1")
            .status
            .code(),
        Some(0)
    );
}

#[test]
fn it_refuses_a_version_that_is_no_release() {
    let old = descriptor(&[], 0);
    assert_eq!(
        compare("usage", &old, "1.2", &old, "1.3.0").status.code(),
        Some(2)
    );
}

#[test]
fn a_changed_command_needs_a_major_version() {
    let old = descriptor(&["reset"], 0);
    let mut new = old.clone();
    new["components"][0]["commands"]["reset"]["digest"] = json!("sha256:other");
    let refused = compare("changed", &old, "1.2.0", &new, "1.3.0");
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(
        stdout(&refused),
        "change: roll\nthe command reset changed\n"
    );
    let major = compare("changed-major", &old, "1.2.0", &new, "2.0.0");
    assert_eq!(major.status.code(), Some(0));
}
