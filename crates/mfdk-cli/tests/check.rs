//! `mfdk check` on a function crate of its own in a git repository: each
//! step's pass, and a failure, skip or error the step reports. The
//! crate's binary writes a fixed golden row, standing in for golden mode,
//! so no libmxl is needed; its descriptor declares the host's platform
//! alone, so only the host's toolchain builds it.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use mfdk_golden::{Key, Platform, Row, Table};
use serde_json::{Value, json};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn rows(hash: &str) -> String {
    let mut t = Table::default();
    let key = Key::new("s", Platform::host().triple, [1, 1, 1]);
    t.insert(Row::new(key, [("out", hash)], "0"));
    t.to_text()
}

/// Writes `path` under `dir`.
fn write(dir: &Path, path: &str, text: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// The binary's source: golden mode's interface, `--mfdk-golden
/// <scenario> <out>`, writing `hash` as the output's, and one test.
fn main_rs(hash: &str) -> String {
    format!(
        "fn main() {{\n    let out = std::env::args().nth(3).unwrap();\n    \
         std::fs::write(out, {:?}).unwrap();\n}}\n\n\
         #[test]\nfn runs() {{}}\n",
        rows(hash)
    )
}

/// A descriptor on the host's platform alone: a singleton, stateless
/// component with one 50p domain of `execution`, its keys replaced by
/// those of `with`.
fn descriptor(execution: &str, with: Value) -> String {
    let mut component = json!({
        "profile": {"values": ["singleton"], "witness": false, "default": "singleton"},
        "state": {"class": "stateless"},
        "domains": {"tick": {
            "rate": {"lit": [50, 1]}, "block": 1, "execution": execution,
            "depth": 1, "computeUs": 100,
        }},
        "outputs": [],
    });
    for (key, value) in with.as_object().unwrap() {
        component[key] = value.clone();
    }
    json!({"platforms": {"values": [Platform::host().name]}, "components": [component]}).to_string()
}

/// A function crate that passes every step, committed on `main`: like a
/// scaffold, it holds this mfdk's skills and a compute crate takes the
/// BOM's libm; an `mfdk` package by
/// path takes num-traits with std as MFDK's runtime does; and its blessed
/// row matches what its binary writes.
fn repository() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write(
        dir,
        "Cargo.toml",
        "[package]\nname = \"f\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
         [dependencies]\nmfdk = { path = \"mfdk\" }\ncompute = { path = \"compute\" }\n\n\
         [workspace]\nmembers = [\"compute\", \"mfdk\"]\n",
    );
    write(
        dir,
        "compute/Cargo.toml",
        "[package]\nname = \"compute\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
         [dependencies]\n\
         libm = { version = \"=0.2.16\", default-features = false, features = [\"force-soft-floats\"] }\n",
    );
    write(dir, "compute/src/lib.rs", "");
    write(
        dir,
        "mfdk/Cargo.toml",
        "[package]\nname = \"mfdk\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
         [dependencies]\nnum-traits = \"0.2\"\n",
    );
    write(dir, "mfdk/src/lib.rs", "");
    write(dir, "src/main.rs", &main_rs("computed"));
    write(dir, "src/lib.rs", "");
    write(dir, ".gitignore", "target/\n");
    write(
        dir,
        "mfdk.descriptor.json",
        &descriptor("soft-rt-pull", json!({})),
    );
    write(dir, "mfdk.lock.json", r#"{"commands": {"a": "sha256:1"}}"#);
    write(dir, "tests/golden/s.json", r#"{"range": [0, 1]}"#);
    write(dir, "tests/golden/s.rows.json", &rows("computed"));
    lock(dir);
    let synced = Command::new(env!("CARGO_BIN_EXE_mfdk"))
        .current_dir(dir)
        .args(["skills", "sync"])
        .status()
        .unwrap();
    assert!(synced.success());
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "f"]);
    tmp
}

fn lock(dir: &Path) {
    let status = Command::new("cargo")
        .args(["generate-lockfile", "--offline", "--manifest-path"])
        .arg(dir.join("Cargo.toml"))
        .status()
        .unwrap();
    assert!(status.success());
}

fn check(dir: &Path, args: &[&str]) -> (Output, Value) {
    let out = Command::new(env!("CARGO_BIN_EXE_mfdk"))
        .env("CARGO_TARGET_DIR", dir.join("target"))
        .env_remove("RUSTFLAGS")
        .args(["check", "--format", "json"])
        .args(["--manifest-path", &dir.join("Cargo.toml").to_string_lossy()])
        .args(args)
        .output()
        .unwrap();
    let report = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out, report)
}

/// The status and reason of the first result of `step` with `id`.
fn result<'a>(report: &'a Value, step: &str, id: Option<&str>) -> (&'a str, &'a str) {
    let found = report["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["step"] == step && r["id"].as_str() == id)
        .unwrap_or_else(|| panic!("no {step} {id:?} in {report:#}"));
    (
        found["status"].as_str().unwrap(),
        found["reason"].as_str().unwrap(),
    )
}

fn exit(out: &Output, code: i32) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

// Every step passes, keys skips before the first release, and the report
// on stdout is the one written under the target directory.
#[test]
fn a_function_that_meets_every_check_exits_0() {
    let tmp = repository();
    let dir = tmp.path();
    let (out, report) = check(dir, &[]);
    exit(&out, 0);
    // Each step is named as it starts, on stderr beside the report.
    let stderr = String::from_utf8_lossy(&out.stderr);
    let golden = format!("golden {}", Platform::host().triple);
    let steps: Vec<&str> = stderr
        .lines()
        .filter_map(|l| l.strip_prefix('[')?.split_once(" s] "))
        .map(|(seconds, step)| {
            seconds.parse::<u64>().unwrap();
            step
        })
        .collect();
    assert_eq!(
        steps,
        [
            "skills",
            "environment",
            "build",
            "unit",
            &golden,
            "keys",
            "rt",
            "budget",
            "decisions"
        ]
    );
    assert_eq!(report["function"], "f");
    for (step, id) in [
        ("skills", Some("MFDK-SKL-001")),
        ("environment", Some("MFDK-PIN-001")),
        ("build", None),
        ("build", Some("MFDK-LNT-001")),
        ("build", Some("MFDK-LNT-003")),
        ("build", Some("MFDK-LNT-004")),
        ("unit", None),
        ("golden", Some("MFDK-GLD-001")),
        ("decisions", Some("MFDK-DEC-001")),
    ] {
        assert_eq!(result(&report, step, id).0, "pass", "{step} {id:?}");
    }
    assert_eq!(
        result(&report, "keys", Some("MFDK-KEY-003")),
        ("skip", "first_release")
    );
    assert_eq!(result(&report, "kind", None), ("skip", "not_requested"));
    assert!(
        report["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["step"] == "kind" && r["observed"] == "run mfdk check --kind")
    );
    assert_eq!(
        result(&report, "budget", None),
        ("pass", "1 rate at blocks 1..=1")
    );
    assert_eq!(result(&report, "rt", None), ("skip", "not_hard_rt"));
    let written = fs::read(dir.join("target/mfdk/check/report.json")).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&written).unwrap(), report);

    // A required step that skips for any but an exempt reason exits 1,
    // rt on a domain it does not gate among them.
    for step in ["keys", "rt"] {
        let (out, _) = check(dir, &["--require", step]);
        exit(&out, 1);
    }
}

// The decisions step skips while a mark remains, which only a required
// step counts.
#[test]
fn a_provisional_mark_fails_only_where_decisions_are_required() {
    let tmp = repository();
    let dir = tmp.path();
    let profile = json!({"values": ["singleton"], "default": "singleton", "provisional": true});
    write(
        dir,
        "mfdk.descriptor.json",
        &descriptor("soft-rt-pull", json!({"profile": profile})),
    );
    git(dir, &["commit", "-qam", "provisional"]);
    let (out, report) = check(dir, &[]);
    exit(&out, 0);
    assert_eq!(
        result(&report, "decisions", Some("MFDK-DEC-001")),
        ("skip", "provisional")
    );
    let (out, _) = check(dir, &["--require", "decisions"]);
    exit(&out, 1);
}

/// A harness whose no-allocation test passes or fails, and whose soak
/// writes three ticks, 1, 2 and 3 us, at each block it is given.
fn harness(allocates: bool) -> String {
    format!(
        "#[test]\nfn process_allocates_nothing() {{\n    assert!(!std::hint::black_box({allocates}), \"an allocation\");\n}}\n\n\
         #[test]\n#[ignore]\nfn soak() {{\n    \
         let blocks = std::env::var(\"MFDK_SOAK_BLOCKS\").unwrap();\n    \
         let lines: Vec<String> = blocks.split(',').map(|b| format!(\"{{b}} 1000 2000 3000\")).collect();\n    \
         std::fs::write(std::env::var(\"MFDK_SOAK\").unwrap(), lines.join(\"\\n\")).unwrap();\n}}\n"
    )
}

// A hard-rt domain runs the RT deny list over the library, the harness,
// under RealtimeSanitizer where the pinned nightly is installed, and the
// soak at the default and the smallest block, whose times are findings
// against computeUs scaled to each block. A failing harness or a denied
// call fails the step; a missing harness skips it.
#[test]
fn a_hard_rt_function_runs_the_rt_gates() {
    let tmp = repository();
    let dir = tmp.path();
    let domain = json!({"tick": {
        "rate": {"lit": [48000, 1]}, "block": {"param": "block"}, "execution": "hard-rt",
        "depth": 1, "computeUs": 8,
    }});
    let mut d: Value =
        serde_json::from_str(&descriptor("hard-rt", json!({"domains": domain}))).unwrap();
    d["parameters"] = json!({"block": {"default": 4, "u32": {"range": [2, 8]}}});
    // Both platforms: without a harness, only the lint leaves the other
    // cell a ci skip to meet, which --merge would otherwise fail.
    let mut both = d.clone();
    both["platforms"]["values"] = json!(mfdk_golden::PLATFORMS.map(|p| p.name));
    write(dir, "mfdk.descriptor.json", &both.to_string());
    git(dir, &["commit", "-qam", "hard-rt"]);
    let (_, report) = check(dir, &[]);
    let on = |triple: &str| -> Vec<(&Value, &Value, &Value)> {
        let results = report["results"].as_array().unwrap().iter();
        results
            .filter(|r| r["step"] == "rt" && r["triple"] == triple)
            .map(|r| (&r["id"], &r["status"], &r["reason"]))
            .collect()
    };
    assert_eq!(
        on(Platform::host().triple),
        [
            (&json!("MFDK-LNT-002"), &json!("pass"), &json!("")),
            (&Value::Null, &json!("skip"), &json!("no_harness")),
        ]
    );
    let other = mfdk_golden::PLATFORMS
        .iter()
        .find(|p| **p != Platform::host())
        .unwrap()
        .triple;
    assert_eq!(
        on(other),
        [(&json!("MFDK-LNT-002"), &json!("skip"), &json!("ci"))]
    );
    write(dir, "mfdk.descriptor.json", &d.to_string());
    git(dir, &["commit", "-qam", "host"]);

    write(dir, "tests/no_alloc.rs", &harness(false));
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "harness"]);
    let (out, report) = check(dir, &[]);
    exit(&out, 0);
    let rt: Vec<(&str, &str)> = report["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["step"] == "rt" && r["id"].is_null())
        .map(|r| (r["status"].as_str().unwrap(), r["reason"].as_str().unwrap()))
        .collect();
    assert_eq!(rt[0], ("pass", "the no-allocation test"));
    assert!(
        [
            ("pass", "the no-allocation test under RealtimeSanitizer"),
            ("skip", "no_toolchain")
        ]
        .contains(&rt[1]),
        "{rt:?}"
    );
    // The reason alone says that block 2 is over, and the step passes.
    let over = "p99.99 above computeUs at block 2";
    let soak = format!("the soak; finding: {over}");
    assert_eq!(rt[2], ("pass", soak.as_str()));
    let findings: Vec<&str> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["step"] == "rt" && f["fix"] == "review")
        .map(|f| f["message"].as_str().unwrap())
        .collect();
    assert_eq!(
        findings,
        [
            "process at block 4 over 3 ticks: p50 2000 ns, p99.99 3000 ns, against \
             computeUs scaled to the block, 4000 ns",
            "process at block 2 over 3 ticks: p50 2000 ns, p99.99 3000 ns, against \
             computeUs scaled to the block, 2000 ns, above it; \
             a tick that waited for a CPU counts the wait, so measure again on an idle host",
        ]
    );

    write(dir, "tests/no_alloc.rs", &harness(true));
    write(
        dir,
        "src/lib.rs",
        "pub fn wait() {\n    std::thread::sleep(std::time::Duration::ZERO);\n}\n",
    );
    git(dir, &["commit", "-qam", "allocates and sleeps"]);
    let (out, report) = check(dir, &[]);
    exit(&out, 1);
    let (status, reason) = result(&report, "rt", Some("MFDK-LNT-002"));
    assert_eq!(status, "fail");
    assert!(
        reason.contains("std::thread::sleep"),
        "{reason}\n{report:#}"
    );
    assert_eq!(
        result(&report, "rt", None),
        ("fail", "the no-allocation test failed")
    );
}

// A redundant unbounded component computing above half its tick fails the
// budget step in the start-time check's words; a singleton computing as
// much is not held to the half tick.
#[test]
fn a_compute_that_admission_refuses_fails_the_budget() {
    let tmp = repository();
    let dir = tmp.path();
    let redundant = |values: Value| {
        json!({
            "profile": {"values": values, "witness": false, "default": "singleton"},
            "state": {"class": "unbounded", "signalMaxBytes": 64},
            "domains": {"tick": {
                "rate": {"lit": [48000, 1]}, "block": 48, "execution": "soft-rt-pull",
                "depth": 1, "computeUs": 600,
            }},
            "outputs": [{"name": "out", "domain": "tick", "kind": "audio"}],
        })
    };
    let at = |values: Value| descriptor("soft-rt-pull", redundant(values));
    write(
        dir,
        "mfdk.descriptor.json",
        &at(json!(["singleton", "lockstep"])),
    );
    git(dir, &["commit", "-qam", "lockstep"]);
    let (out, report) = check(dir, &[]);
    exit(&out, 1);
    let (status, reason) = result(&report, "budget", None);
    assert_eq!(status, "fail");
    assert_eq!(
        reason,
        "compute_exceeds_half_tick: 600 us at block 48 exceeds half the tick at block 48 \
         and rate 48000/1"
    );
    write(dir, "mfdk.descriptor.json", &at(json!(["singleton"])));
    git(dir, &["commit", "-qam", "singleton"]);
    let (out, report) = check(dir, &[]);
    exit(&out, 0);
    assert_eq!(
        result(&report, "budget", None),
        ("pass", "1 rate at blocks 48..=48")
    );
    // The history the output needs is a finding of the passing step.
    let findings: Vec<&Value> = (report["findings"].as_array().unwrap().iter())
        .filter(|f| f["step"] == "budget")
        .collect();
    assert_eq!(
        findings,
        [&json!({
            "step": "budget",
            "fix": "review",
            "message": "at rate 48000/1 and block 48 a reader of the outputs has its full margin from an MXL history (urn:x-mxl:option:history_duration/v1.0) of 95 ms",
        })]
    );
}

// Against the release tag: an output at the released key that changed,
// and a released command whose entry changed, each fail. The golden step
// names the same output change as an unintended change.
#[test]
fn a_change_since_the_release_fails_the_keys_and_a_major_version_passes_the_commands() {
    let tmp = repository();
    let dir = tmp.path();
    git(dir, &["tag", "v0.1.0"]);
    git(dir, &["checkout", "-q", "-b", "work"]);
    write(dir, "src/main.rs", &main_rs("other"));
    write(dir, "mfdk.lock.json", r#"{"commands": {"a": "sha256:2"}}"#);
    git(dir, &["commit", "-qam", "change"]);
    let (out, report) = check(dir, &[]);
    exit(&out, 1);
    let (status, reason) = result(&report, "keys", Some("MFDK-KEY-001"));
    assert_eq!(status, "fail");
    assert!(
        reason.contains("against v0.1.0 without a version bump"),
        "{reason}"
    );
    assert_eq!(result(&report, "keys", Some("MFDK-KEY-002")).0, "pass");
    assert_eq!(
        result(&report, "keys", Some("MFDK-KEY-003")),
        (
            "fail",
            "the command a changed against v0.1.0 without a major version: 0.0.0 over 0.1.0"
        )
    );
    let (status, reason) = result(&report, "golden", Some("MFDK-GLD-001"));
    assert_eq!(status, "fail");
    assert!(reason.starts_with("unintended change"), "{reason}");

    // A change marked breaking passes the commands at the same version.
    let (_, report) = check(dir, &["--breaking"]);
    assert_eq!(
        result(&report, "keys", Some("MFDK-KEY-003")),
        ("pass", "against v0.1.0, marked breaking")
    );

    // Below 1.0.0 a minor version is a major one.
    let manifest = fs::read_to_string(dir.join("Cargo.toml")).unwrap();
    write(
        dir,
        "Cargo.toml",
        &manifest.replacen("version = \"0.0.0\"", "version = \"0.2.0\"", 1),
    );
    let lock = fs::read_to_string(dir.join("Cargo.lock")).unwrap();
    let bumped = lock.replace(
        "name = \"f\"\nversion = \"0.0.0\"",
        "name = \"f\"\nversion = \"0.2.0\"",
    );
    assert_ne!(bumped, lock, "Cargo.lock holds the package f");
    write(dir, "Cargo.lock", &bumped);
    git(dir, &["commit", "-qam", "major"]);
    let (_, report) = check(dir, &[]);
    assert_eq!(
        result(&report, "keys", Some("MFDK-KEY-003")),
        ("pass", "against v0.1.0")
    );
    // An output changed at a released key fails at any version.
    assert_eq!(result(&report, "keys", Some("MFDK-KEY-001")).0, "fail");
}

// The merged rows are those at the merge base with --base, else
// origin/HEAD, else origin/main, else the local main, a review finding
// naming a fallback; with none of them there is no base, and the error
// names --base HEAD. Main holds a row the branch's binary no longer
// computes, so each base shows in the golden step's outcome.
#[test]
fn the_base_is_the_given_ref_else_origin_head_else_origin_main_else_main() {
    let tmp = repository();
    let dir = tmp.path();
    git(dir, &["checkout", "-q", "-b", "work"]);
    write(dir, "src/main.rs", &main_rs("changed"));
    write(dir, "tests/golden/s.rows.json", &rows("changed"));
    git(dir, &["commit", "-q", "-am", "changed"]);
    let notice = |report: &Value, which: &str| {
        report["findings"].as_array().unwrap().iter().any(|f| {
            f["step"] == "golden"
                && f["fix"] == "review"
                && f["message"].as_str().unwrap().contains(which)
        })
    };
    let golden = |report: &Value| result(report, "golden", Some("MFDK-GLD-001")).0.to_owned();

    git(dir, &["update-ref", "refs/remotes/origin/work", "work"]);
    git(
        dir,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/work",
        ],
    );
    git(dir, &["update-ref", "refs/remotes/origin/main", "main"]);
    let (out, report) = check(dir, &[]);
    exit(&out, 0);
    assert!(!notice(&report, "no origin/HEAD"), "{report:#}");
    let (out, report) = check(dir, &["--base", "main"]);
    exit(&out, 1);
    assert_eq!(golden(&report), "fail");

    git(
        dir,
        &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"],
    );
    git(dir, &["branch", "-f", "main", "work"]);
    let (out, report) = check(dir, &[]);
    exit(&out, 1);
    assert_eq!(golden(&report), "fail");
    assert!(notice(&report, "origin/main's"), "{report:#}");

    git(dir, &["update-ref", "-d", "refs/remotes/origin/main"]);
    let (out, report) = check(dir, &[]);
    exit(&out, 0);
    assert!(notice(&report, "the local main's"), "{report:#}");

    git(dir, &["branch", "-D", "main"]);
    let (out, report) = check(dir, &[]);
    exit(&out, 2);
    let (status, reason) = result(&report, "golden", Some("MFDK-GLD-001"));
    assert_eq!(status, "error");
    assert!(
        reason.contains("no_baseline") && reason.contains("--base HEAD"),
        "{reason}"
    );
}

// A shallow clone holds no tag to compare with: an error, never a pass
// or a failure.
#[test]
fn a_shallow_clone_has_no_baseline_for_the_keys() {
    let tmp = repository();
    let clone = tmp.path().join("clone");
    let url = format!("file://{}", tmp.path().display());
    let out = Command::new("git")
        .args(["clone", "-q", "--depth", "1", &url])
        .arg(&clone)
        .output()
        .unwrap();
    assert!(out.status.success());
    let (out, report) = check(&clone, &[]);
    exit(&out, 2);
    assert_eq!(
        result(&report, "keys", Some("MFDK-KEY-001")),
        ("error", "no_baseline")
    );
}

// A lint finding fails its id: a clippy warning, a describe that
// branches on the target in a file the build never compiles, and a
// num-traits in the compute crate, which takes the std that mfdk's
// enables.
#[test]
fn lint_findings_fail_the_build_step() {
    let tmp = repository();
    let dir = tmp.path();
    let main = main_rs("computed").replace("fn runs() {}", "fn runs() {\n    let x = 1;\n}");
    write(dir, "src/main.rs", &main);
    write(
        dir,
        "src/unused.rs",
        "impl Component for F {\n    fn describe(d: &mut Describe) {\n        \
         if cfg!(target_arch = \"x86_64\") {}\n    }\n}\n",
    );
    let manifest = fs::read_to_string(dir.join("compute/Cargo.toml")).unwrap();
    let manifest = manifest.replace(
        "[dependencies]\n",
        "[dependencies]\nnum-traits = { version = \"0.2\", default-features = false }\n",
    );
    write(dir, "compute/Cargo.toml", &manifest);
    lock(dir);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "lint"]);
    let (out, report) = check(dir, &[]);
    exit(&out, 1);
    assert_eq!(result(&report, "build", Some("MFDK-LNT-001")).0, "fail");
    let (status, reason) = result(&report, "build", Some("MFDK-LNT-004"));
    assert_eq!(status, "fail");
    assert!(reason.contains("unused.rs"), "{reason}");
    let (status, reason) = result(&report, "build", Some("MFDK-LNT-003"));
    assert_eq!(status, "fail");
    assert!(reason.starts_with("num-traits"), "{reason}");
}

// A function that does not build reports why, and the steps that need
// the build skip.
#[test]
fn a_build_that_fails_skips_the_steps_that_need_it() {
    let tmp = repository();
    let dir = tmp.path();
    write(dir, "src/main.rs", "fn main() { let _: u8 = \"no\"; }\n");
    git(dir, &["commit", "-qam", "broken"]);
    let (out, report) = check(dir, &[]);
    exit(&out, 1);
    assert_eq!(result(&report, "build", None).0, "fail");
    for step in ["unit", "golden", "keys"] {
        assert_eq!(result(&report, step, None), ("skip", "build"), "{step}");
    }
}

// Skills off this mfdk's refuse the check before any other step, and
// the report names the file, the pin to compare first and `mfdk skills
// sync`.
#[test]
fn skills_edited_by_hand_refuse_the_check() {
    let tmp = repository();
    let dir = tmp.path();
    fs::write(dir.join(".agents/skills/mfdk-check/SKILL.md"), "mine\n").unwrap();
    let (out, report) = check(dir, &[]);
    exit(&out, 3);
    let results = report["results"].as_array().unwrap();
    assert_eq!(results.len(), 1, "{report:#}");
    let (status, reason) = result(&report, "skills", Some("MFDK-SKL-001"));
    assert_eq!(status, "fail");
    let pin = reason.find("Cargo.toml").expect(reason);
    assert!(reason.find("mfdk skills sync") > Some(pin), "{reason}");
    assert!(
        results[0]["observed"]
            .as_str()
            .unwrap()
            .contains("mfdk-check/SKILL.md"),
        "{report:#}"
    );
}

// Skills an older mfdk synced refuse the check until mfdk skills sync
// writes this mfdk's, after which the check passes: an upgrade's path.
#[test]
fn skills_an_older_mfdk_synced_refuse_the_check_until_a_sync() {
    let tmp = repository();
    let dir = tmp.path();
    let older = "older\n";
    fs::write(dir.join(".agents/skills/mfdk-check/SKILL.md"), older).unwrap();
    let path = dir.join(".mfdk-skills.json");
    let mut m: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    m["files"]["mfdk-check/SKILL.md"] = mfdk_describe::descriptor::sha256(older.as_bytes()).into();
    fs::write(&path, m.to_string()).unwrap();
    let (out, report) = check(dir, &[]);
    exit(&out, 3);
    assert_eq!(result(&report, "skills", Some("MFDK-SKL-001")).0, "fail");

    let out = Command::new(env!("CARGO_BIN_EXE_mfdk"))
        .current_dir(dir)
        .args(["skills", "sync"])
        .output()
        .unwrap();
    exit(&out, 0);
    let printed = String::from_utf8_lossy(&out.stdout);
    assert!(printed.contains("mfdk-check/SKILL.md\n"), "{printed}");
    assert!(printed.contains(".mfdk-skills.json\n"), "{printed}");
    let (out, report) = check(dir, &[]);
    exit(&out, 0);
    assert_eq!(result(&report, "skills", Some("MFDK-SKL-001")).0, "pass");
}

// A skills manifest that is no mfdk-skills/v1 manifest, or that names a
// path outside the skills directory, is an error of the skills step, and
// no other step runs.
#[test]
fn an_invalid_skills_manifest_is_an_error() {
    let tmp = repository();
    let dir = tmp.path();
    let sum = format!("sha256:{}", "0".repeat(64));
    let outside = serde_json::json!({"format": "mfdk-skills/v1", "files": {"../x.md": sum}});
    for (manifest, said) in [
        (outside.to_string(), "not a path below the skills directory"),
        (
            r#"{"format": "other"}"#.to_owned(),
            "no mfdk-skills/v1 manifest",
        ),
        ("not json".to_owned(), ".mfdk-skills.json: expected"),
    ] {
        fs::write(dir.join(".mfdk-skills.json"), manifest).unwrap();
        let (out, report) = check(dir, &[]);
        exit(&out, 2);
        assert_eq!(report["results"].as_array().unwrap().len(), 1, "{report:#}");
        let (status, reason) = result(&report, "skills", Some("MFDK-SKL-001"));
        assert_eq!(status, "error");
        assert!(reason.contains(said), "{reason}");
    }
}

// A skills directory that resolves outside the function is an error of
// the skills step, as mfdk skills sync refuses it, and no other step
// runs, even with the skills there current.
#[test]
fn a_skills_directory_linked_outside_is_an_error() {
    let tmp = repository();
    let dir = tmp.path();
    let outside = tempfile::tempdir().unwrap();
    let skills = outside.path().join("skills");
    fs::rename(dir.join(".agents/skills"), &skills).unwrap();
    std::os::unix::fs::symlink(&skills, dir.join(".agents/skills")).unwrap();
    let (out, report) = check(dir, &[]);
    exit(&out, 2);
    assert_eq!(report["results"].as_array().unwrap().len(), 1, "{report:#}");
    let (status, reason) = result(&report, "skills", Some("MFDK-SKL-001"));
    assert_eq!(status, "error");
    assert!(
        reason.contains("does not resolve to a directory inside"),
        "{reason}"
    );
}

#[test]
fn a_manifest_without_a_package_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "Cargo.toml", "[workspace]\n");
    let (out, _) = check(tmp.path(), &[]);
    exit(&out, 2);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.ends_with("Cargo.toml: no package\n"), "{stderr}");
}

// The CI final job: each cell's `ci` skip stands only on the other cell's
// pass of the same result.
#[test]
fn merge_meets_each_ci_skip_with_the_other_cells_pass() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b) = ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu");
    let cell = |host: &str, other: &str, status: &str| {
        let r = |triple: &str, status: &str, reason: &str| {
            format!(
                r#"{{"step": "unit", "id": null, "triple": "{triple}", "status": "{status}", "reason": "{reason}"}}"#
            )
        };
        let path = tmp.path().join(format!("{host}-{status}.json"));
        let results = [r(host, status, ""), r(other, "skip", "ci")].join(",");
        fs::write(
            &path,
            format!(
                r#"{{"format": "mfdk-check-report/v1", "host": "{host}", "exit": 0, "results": [{results}]}}"#
            ),
        )
        .unwrap();
        path
    };
    let merge = |x: &Path, y: &Path| {
        Command::new(env!("CARGO_BIN_EXE_mfdk"))
            .args(["check", "--merge"])
            .args([x, y])
            .output()
            .unwrap()
    };
    exit(&merge(&cell(a, b, "pass"), &cell(b, a, "pass")), 0);
    let out = merge(&cell(a, b, "pass"), &cell(b, a, "fail"));
    exit(&out, 1);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("unit - {b}: skipped as ci on {a}")),
        "{stdout}"
    );
}

#[test]
fn merge_preserves_a_skills_refusal_and_rejects_unknown_exit_codes() {
    let tmp = repository();
    let dir = tmp.path();
    fs::write(dir.join(".agents/skills/mfdk-check/SKILL.md"), "edited\n").unwrap();
    let (_, mut report) = check(dir, &[]);
    assert_eq!(report["exit"], 3);
    let path = dir.join("report.json");
    let other = dir.join("other.json");
    fs::write(
        &other,
        r#"{"format":"mfdk-check-report/v1","exit":0,"results":[]}"#,
    )
    .unwrap();
    let merge = |report: &Value| {
        fs::write(&path, report.to_string()).unwrap();
        Command::new(env!("CARGO_BIN_EXE_mfdk"))
            .args(["check", "--merge"])
            .args([&path, &other])
            .output()
            .unwrap()
    };
    let out = merge(&report);
    exit(&out, 3);
    assert!(String::from_utf8_lossy(&out.stdout).contains("report.json: exit 3"));
    report["exit"] = 4.into();
    exit(&merge(&report), 2);
}

#[cfg(unix)]
#[test]
fn kind_builds_the_native_image_and_keeps_case_evidence_and_exit_status() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = repository();
    let dir = tmp.path();
    let descriptor = |witness: bool| {
        let file = dir.join("mfdk.descriptor.json");
        let mut d: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        d["components"][0]["profile"] = json!({"values": ["singleton"], "witness": witness});
        fs::write(file, d.to_string()).unwrap();
    };
    descriptor(false);
    write(
        dir,
        "Dockerfile",
        "ARG BUILDER=build:1\nARG RUNTIME=run:2\n",
    );
    write(
        dir,
        "target/bin/docker",
        r#"#!/bin/sh
echo "$*" >> "$CALLS"
case "$*" in
  "image rm "*) if [ "$REMOVE" = fail ]; then echo "image in use" >&2; exit 1; fi ;;
  "image inspect build:1"|"pull build:1") exit 1 ;;
esac
"#,
    );
    write(
        dir,
        "target/bin/mfdk-kind",
        r#"#!/bin/sh
set -eu
echo "$*" >> "$CALLS"
while [ "$1" != --out ]; do shift; done
cat > "$2/report.json" <<EOF
{"results":[
{"id":"MFDK-KND-001","status":"pass","expected":"ready","observed":"ready","reason":"","evidence":["pods.json","events.json"]},
{"id":"MFDK-RED-009","status":"$STATUS","expected":"ready","observed":"timeout","reason":"timeout","evidence":["engine.log"]},
{"id":"MFDK-CFG-004","status":"pass","expected":"78","observed":"78","reason":"","evidence":[]}]}
EOF
exit "$CODE"
"#,
    );
    for name in ["docker", "mfdk-kind"] {
        fs::set_permissions(
            dir.join("target/bin").join(name),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    let calls = dir.join("target/calls");
    let run = |args: &[&str], status: &str, code: i32, remove: &str, expected: i32| {
        let out = Command::new(env!("CARGO_BIN_EXE_mfdk"))
            .env("CARGO_TARGET_DIR", dir.join("target"))
            .env_remove("RUSTFLAGS")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    dir.join("target/bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env("MFDK_LIBRARY", "library")
            .env("STATUS", status)
            .env("REMOVE", remove)
            .env("CODE", code.to_string())
            .env("CALLS", &calls)
            .current_dir(dir)
            .args(["check", "--format", "json"])
            .args(args)
            .output()
            .unwrap();
        exit(&out, expected);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(" s] kind\n"), "{stderr}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let report = run(&["--require", "kind"], "skip", 1, "ok", 1);
    assert_eq!(result(&report, "kind", None), ("skip", "no_image"));
    for (flag, status, code) in [
        (vec!["--kind"], "fail", 1),
        (vec!["--require", "kind"], "error", 2),
    ] {
        let report = run(
            &[flag.as_slice(), &["--builder", "override:3"]].concat(),
            status,
            code,
            "ok",
            code,
        );
        let rows = report["results"].as_array().unwrap();
        let row = rows.iter().find(|r| r["id"] == "MFDK-RED-009").unwrap();
        assert_eq!(row["status"], status);
        assert_eq!(row["evidence"][0], "engine.log");
        assert_eq!(row["triple"], Platform::host().triple);
        assert!(rows.iter().any(|r| {
            r["id"] == "MFDK-KND-001"
                && r["observed"]
                    .as_str()
                    .unwrap()
                    .contains("runtime run:2 (dockerfile)")
        }));
    }
    let required = ["--require", "kind", "--builder", "override:3"];
    for (status, code) in [("pass", 0), ("fail", 1)] {
        let report = run(&required, status, code, "fail", 2);
        let (error, why) = result(&report, "kind", None);
        assert_eq!(error, "error");
        assert!(why.contains("docker image rm mfdk-check-f:") && why.contains("image in use"));
        let case = report["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "MFDK-RED-009")
            .unwrap();
        assert_eq!(case["status"], status);
        assert_eq!(case["evidence"][0], "engine.log");
    }
    descriptor(true);
    let report = run(&required, "pass", 0, "ok", 2);
    assert!(result(&report, "kind", None).1.contains("RED-001"));
    let calls = fs::read_to_string(calls).unwrap();
    assert!(calls.contains("pull build:1"));
    assert!(calls.contains(
        "build --build-arg BUILDER=override:3 --build-arg RUNTIME=run:2 --tag mfdk-check-f:"
    ));
    let args = calls
        .lines()
        .find(|l| l.starts_with("--function "))
        .unwrap();
    assert!(args.contains(&format!("--checkout {} --descriptor {}/mfdk.descriptor.json --library library --node-image kindest/node:", dir.display(),dir.display())));
    assert!(!args.contains("--crd"));
    let image = args
        .split("--image ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    assert!(args.contains(&format!(
        "--load {image} --out {}/target/mfdk/check/kind",
        dir.display()
    )));
}
