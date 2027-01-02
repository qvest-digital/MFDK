//! `mfdk new` as a caller runs it: what it refuses before writing
//! anything, and the scaffold it writes passing its own checks and
//! running as a pod runs it.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use mfdk_golden::Platform;

/// The MFDK checkout these tests build against.
fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The workspace's target directory, which the scaffold shares so it
/// builds the MFDK once.
fn target() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR"))
        .parent()
        .unwrap()
        .to_owned()
}

/// `mfdk` in `dir`, reading git's configuration from `gitconfig` alone.
fn mfdk(dir: &Path, gitconfig: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_mfdk"));
    c.current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", gitconfig)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("CARGO_TARGET_DIR", target())
        .env_remove("RUSTFLAGS");
    c
}

/// A git configuration with an identity, or with none. It trusts every
/// directory, as the checkout in a CI container belongs to another user.
fn gitconfig(dir: &Path, identity: bool) -> PathBuf {
    let path = dir.join("gitconfig");
    let safe = "[safe]\n\tdirectory = *\n";
    let text = if identity {
        format!("{safe}[user]\n\tname = test\n\temail = test@example.com\n")
    } else {
        safe.to_owned()
    };
    fs::write(&path, text).unwrap();
    path
}

fn new(dir: &Path, gitconfig: &Path, name: &str) -> Output {
    new_from(dir, gitconfig, name, "count")
}

fn new_from(dir: &Path, gitconfig: &Path, name: &str, template: &str) -> Output {
    mfdk(dir, gitconfig)
        .args(["new", name, "--template", template])
        .args(["--arch", "host", "--mfdk-path"])
        .arg(workspace())
        .output()
        .unwrap()
}

fn refused(out: &Output, code: i32, why: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(code), "{stderr}");
    assert!(stderr.contains(why), "{stderr}");
}

// The scaffold's one commit is the caller's, so without an identity
// nothing is written.
#[test]
fn a_caller_without_a_git_identity_is_refused_before_anything_is_written() {
    let tmp = tempfile::tempdir().unwrap();
    let config = gitconfig(tmp.path(), false);
    refused(&new(tmp.path(), &config, "demo"), 3, "user.name");
    assert!(!tmp.path().join("demo").exists());
}

#[test]
fn a_directory_that_is_not_empty_is_refused_and_left_as_it_was() {
    let tmp = tempfile::tempdir().unwrap();
    let config = gitconfig(tmp.path(), true);
    fs::create_dir(tmp.path().join("demo")).unwrap();
    fs::write(tmp.path().join("demo/notes"), "mine").unwrap();
    refused(
        &new(tmp.path(), &config, "demo"),
        3,
        "not an empty directory",
    );
    let left: Vec<_> = fs::read_dir(tmp.path().join("demo")).unwrap().collect();
    assert_eq!(left.len(), 1);
    assert_eq!(
        fs::read_to_string(tmp.path().join("demo/notes")).unwrap(),
        "mine"
    );
}

#[test]
fn a_name_that_is_no_dns_label_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let config = gitconfig(tmp.path(), true);
    refused(&new(tmp.path(), &config, "Demo"), 2, "no function name");
    assert!(!tmp.path().join("Demo").exists());
}

// The descriptor refuses such a name too, but only once the scaffold is
// written and built.
#[test]
fn a_name_the_runtime_takes_is_refused_before_anything_is_written() {
    let tmp = tempfile::tempdir().unwrap();
    let config = gitconfig(tmp.path(), true);
    for name in ["input", "mxl-demo"] {
        refused(&new(tmp.path(), &config, name), 2, "take this name");
        assert!(!tmp.path().join(name).exists());
    }
}

// The binary under test is built without MFDK_SOURCE_REV, so with no
// checkout it names no MFDK to pin, and says so before writing.
#[test]
fn a_binary_without_its_commit_needs_a_checkout() {
    assert!(
        option_env!("MFDK_SOURCE_REV").is_none(),
        "built with MFDK_SOURCE_REV"
    );
    let tmp = tempfile::tempdir().unwrap();
    let config = gitconfig(tmp.path(), true);
    let out = mfdk(tmp.path(), &config)
        .args(["new", "demo"])
        .output()
        .unwrap();
    refused(&out, 2, "--mfdk-path");
    assert!(!tmp.path().join("demo").exists());
}

/// A git checkout whose mfdk crate does not parse: `mfdk new` pins it,
/// writes the scaffold, and fails at the first cargo step.
fn broken_checkout(dir: &Path, config: &Path) -> PathBuf {
    checkout(dir, config, &[("crates/mfdk/Cargo.toml", "not a manifest")])
}

/// A git checkout in `dir` of `files`, by path and text.
fn checkout(dir: &Path, config: &Path, files: &[(&str, &str)]) -> PathBuf {
    let checkout = dir.join("checkout");
    for (path, text) in files {
        let path = checkout.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    for args in [
        &["init", "-q"][..],
        &["add", "-A"],
        &["commit", "-q", "-m", "a checkout"],
    ] {
        let out = Command::new("git")
            .arg("-C")
            .arg(&checkout)
            .env("GIT_CONFIG_GLOBAL", config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    checkout
}

fn new_on(dir: &Path, config: &Path, checkout: &Path) -> Output {
    mfdk(dir, config)
        .args(["new", "demo", "--mfdk-path"])
        .arg(checkout)
        .output()
        .unwrap()
}

// A step that fails once files are written removes the directory it
// created, so a rerun fails the same way rather than on a directory left
// behind.
#[test]
fn a_failed_step_removes_the_directory_it_created() {
    let tmp = tempfile::tempdir().unwrap();
    let config = gitconfig(tmp.path(), true);
    let checkout = broken_checkout(tmp.path(), &config);
    for _ in 0..2 {
        refused(&new_on(tmp.path(), &config, &checkout), 2, "Cargo.toml");
        assert!(!tmp.path().join("demo").exists());
    }
}

// An empty directory that was there before, or a symlink to one, is
// emptied and kept: its mode stays, and the symlink stays a symlink.
#[test]
fn a_failed_step_empties_a_directory_that_was_there_and_keeps_it() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = tempfile::tempdir().unwrap();
    let config = gitconfig(tmp.path(), true);
    let checkout = broken_checkout(tmp.path(), &config);
    let demo = tmp.path().join("demo");
    fs::create_dir(&demo).unwrap();
    fs::set_permissions(&demo, fs::Permissions::from_mode(0o750)).unwrap();
    refused(&new_on(tmp.path(), &config, &checkout), 2, "Cargo.toml");
    let mode = fs::symlink_metadata(&demo).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o750);
    assert_eq!(fs::read_dir(&demo).unwrap().count(), 0);

    fs::remove_dir(&demo).unwrap();
    let real = tmp.path().join("real");
    fs::create_dir(&real).unwrap();
    symlink(&real, &demo).unwrap();
    refused(&new_on(tmp.path(), &config, &checkout), 2, "Cargo.toml");
    assert!(
        fs::symlink_metadata(&demo)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_dir(&real).unwrap().count(), 0);
}

// A removal the cleanup cannot make is said, with its path and error. A
// checkout's mfdk crate stands in for the failing step: its build script
// makes the directory holding the scaffold read-only, then fails, so the
// scaffold cannot be removed from it. Root removes it anyway, so the test
// runs only as another user.
#[test]
fn a_removal_the_cleanup_cannot_make_is_said() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    struct Writable(PathBuf);
    impl Drop for Writable {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    if fs::metadata(tmp.path()).unwrap().uid() == 0 {
        eprintln!("skipped: root removes entries from a read-only directory");
        return;
    }
    let config = gitconfig(tmp.path(), true);
    let build = r#"use std::os::unix::fs::PermissionsExt;
fn main() {
    let dir = std::env::var("MFDK_TEST_READ_ONLY").unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    panic!("a step that fails");
}
"#;
    let manifest = "[package]\nname = \"mfdk\"\nversion = \"0.0.0\"\nedition = \"2024\"\n";
    let checkout = checkout(
        tmp.path(),
        &config,
        &[
            ("crates/mfdk/Cargo.toml", manifest),
            ("crates/mfdk/build.rs", build),
            ("crates/mfdk/src/lib.rs", ""),
        ],
    );
    let parent = tmp.path().join("parent");
    fs::create_dir(&parent).unwrap();
    let _writable = Writable(parent.clone());
    let out = mfdk(&parent, &config)
        .env("MFDK_TEST_READ_ONLY", &parent)
        .args(["new", "demo", "--mfdk-path"])
        .arg(&checkout)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    let said = format!("{}: not removed: ", parent.join("demo").display());
    let line = stderr.lines().find(|l| l.starts_with(&said));
    assert!(
        line.is_some_and(|l| l.contains("Permission denied")),
        "{stderr}"
    );
}

fn ok(command: &mut Command) {
    let out = command.output().unwrap();
    assert!(
        out.status.success(),
        "{command:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

// A fresh scaffold is one commit as the caller with nothing left over,
// its skills current in a clone, passes fmt, clippy, its tests and the
// golden dry run unedited, and its hard-rt binary, started as a
// singleton, turns ready and exits 0 on SIGTERM.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl, the RT capabilities and ACTIONLINT"]
fn a_scaffold_passes_its_checks_and_runs_as_a_singleton() {
    let tmp = tempfile::tempdir().unwrap();
    let config = gitconfig(tmp.path(), true);
    let out = new(tmp.path(), &config, "demo");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dir = tmp.path().join("demo");

    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert_eq!(git(&["rev-list", "--count", "HEAD"]).trim(), "1");
    assert_eq!(
        git(&["log", "-1", "--format=%an <%ae>"]).trim(),
        "test <test@example.com>"
    );
    assert_eq!(git(&["status", "--porcelain"]), "");

    // That commit holds the project skills, their link and the manifest,
    // so a clone holds them as this mfdk ships them.
    let tracked = git(&["ls-files"]);
    for path in [
        ".agents/skills/mfdk-check/SKILL.md",
        ".claude/skills",
        ".mfdk-skills.json",
    ] {
        assert!(tracked.lines().any(|l| l == path), "{path}: {tracked}");
    }
    let clone = tmp.path().join("clone");
    ok(Command::new("git")
        .args(["clone", "-q"])
        .arg(&dir)
        .arg(&clone));
    let out = mfdk(&clone, &config)
        .args(["skills", "sync"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "the skills are current\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Moved after mfdk new built it, as when it is mounted at another
    // path, the scaffold's descriptor test reads the directory it runs
    // in: cargo reuses the build, so a path fixed at compile time would
    // name the old directory.
    let moved = tmp.path().join("moved");
    fs::rename(&dir, &moved).unwrap();
    let out = Command::new("cargo")
        .current_dir(&moved)
        .env("CARGO_TARGET_DIR", target())
        .env_remove("RUSTFLAGS")
        .args([
            "test",
            "--locked",
            "--lib",
            "--",
            "mfdk_descriptor_is_current",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "the moved scaffold's descriptor test: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    fs::rename(&moved, &dir).unwrap();

    passes_its_checks_and_runs(&dir, &config, None);
}

// A fresh source passes the same checks unedited, and its pull binary
// turns ready and exits 0 on SIGTERM.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl and ACTIONLINT"]
fn a_source_scaffold_passes_its_checks_and_runs_as_a_singleton() {
    let tmp = tempfile::tempdir().unwrap();
    let config = gitconfig(tmp.path(), true);
    let out = new_from(tmp.path(), &config, "demo-source", "source");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dir = tmp.path().join("demo-source");
    passes_its_checks_and_runs(&dir, &config, Some("not_hard_rt"));
}

/// Runs what the CI of the scaffold in `dir` runs, and its binary. A check
/// may also skip for the reason `skip`.
fn passes_its_checks_and_runs(dir: &Path, config: &Path, skip: Option<&str>) {
    let name = dir.file_name().unwrap().to_str().unwrap();
    let cargo = |args: &[&str]| {
        let mut c = Command::new("cargo");
        c.current_dir(dir)
            .env("CARGO_TARGET_DIR", target())
            .env_remove("RUSTFLAGS")
            .args(args);
        c
    };
    // The commands the scaffold's CI runs, run here, and its workflow
    // checked by actionlint, with actionlint's own checks. Every result
    // passes, or skips for a reason a fresh scaffold has.
    let actionlint = std::env::var_os("ACTIONLINT").expect("ACTIONLINT names actionlint");
    ok(Command::new(actionlint).current_dir(dir).args([
        "-shellcheck=",
        "-pyflakes=",
        ".github/workflows/ci.yml",
        ".github/workflows/release-please.yml",
        ".github/workflows/release.yml",
    ]));
    ok(&mut cargo(&["fmt", "--check"]));
    // A plain cargo test runs the compute crate's tests too.
    let out = cargo(&["test", "--locked"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains(&format!("/{}_compute-", name.replace('-', "_"))),
        "{stderr}"
    );
    let out = mfdk(dir, config)
        .args(["check", "--format", "json"])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!("{e}: {}", String::from_utf8_lossy(&out.stderr));
    });
    let other = mfdk_golden::PLATFORMS
        .iter()
        .find(|p| **p != Platform::host())
        .unwrap()
        .triple;
    for r in report["results"].as_array().unwrap() {
        let fine = matches!(
            (r["status"].as_str(), r["reason"].as_str()),
            (Some("pass"), _)
                | (
                    Some("skip"),
                    Some("ci" | "first_release" | "provisional" | "no_toolchain" | "not_requested")
                )
        );
        assert!(fine || skip.is_some_and(|s| r["reason"] == s), "{r:#}");
    }
    // Off the builder the other arch's build skips with reason ci, so a
    // first run where everything else passes exits 0.
    let build = report["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["step"] == "build" && r["id"].is_null() && r["triple"] == other)
        .unwrap();
    assert!(
        build["status"] == "pass" || build["reason"] == "ci",
        "{build:#}"
    );
    assert_eq!(
        (out.status.code(), &report["exit"]),
        (Some(0), &serde_json::json!(0)),
        "{report:#}"
    );
    // So does the golden dry run, with no --base: the scaffold has no
    // remote, and its rows are the local main's.
    ok(mfdk(dir, config).args(["bless", "--dry-run", "--arch", "host"]));

    run_singleton(dir);
}

/// The rt results of `mfdk check` in `dir` on the host, each status and
/// reason, and the rt findings.
fn rt_check(dir: &Path, config: &Path) -> (Vec<(String, String)>, Vec<String>) {
    let out = mfdk(dir, config)
        .args(["check", "--format", "json"])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!("{e}: {}", String::from_utf8_lossy(&out.stderr));
    });
    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_owned();
    let results = report["results"].as_array().unwrap().iter();
    let rt = results
        .filter(|r| r["step"] == "rt" && r["triple"] == Platform::host().triple)
        .map(|r| (text(&r["status"]), text(&r["reason"])))
        .collect();
    let findings = report["findings"].as_array().unwrap().iter();
    let found = findings
        .filter(|f| f["step"] == "rt")
        .map(|f| text(&f["message"]))
        .collect();
    (rt, found)
}

// A fresh scaffold passes every probe of the rt step, RealtimeSanitizer
// on the pinned nightly among them, and its soak times `process`; an
// allocation in `process` fails the no-allocation test and
// RealtimeSanitizer both.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl and the nightly RealtimeSanitizer builds on"]
fn a_scaffolds_rt_probes_run_and_fail_an_allocation_in_process() {
    let tmp = tempfile::tempdir().unwrap();
    let config = gitconfig(tmp.path(), true);
    let out = new(tmp.path(), &config, "demo");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dir = tmp.path().join("demo");
    let pair = |s: &str, r: &str| (s.to_owned(), r.to_owned());
    let (rt, found) = rt_check(&dir, &config);
    assert_eq!(rt.len(), 4, "{rt:?}");
    assert_eq!(
        rt[..3],
        [
            pair("pass", ""),
            pair("pass", "the no-allocation test"),
            pair("pass", "the no-allocation test under RealtimeSanitizer"),
        ]
    );
    // A stalled host adds a finding to the soak's reason.
    assert!(
        rt[3].0 == "pass" && rt[3].1.starts_with("the soak"),
        "{rt:?}"
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with("process at block 1 over 100000 ticks: p50 "),
        "{found:?}"
    );

    let lib = dir.join("src/lib.rs");
    let source = fs::read_to_string(&lib).unwrap();
    let allocating = source.replace(
        "self.ticks += 1;",
        "self.ticks += std::hint::black_box(vec![1u64])[0];",
    );
    assert_ne!(source, allocating);
    fs::write(&lib, allocating).unwrap();
    let (rt, _) = rt_check(&dir, &config);
    assert_eq!(
        rt[1..3],
        [
            pair("fail", "the no-allocation test failed"),
            pair(
                "fail",
                "the no-allocation test under RealtimeSanitizer failed"
            ),
        ]
    );
}

fn run_singleton(dir: &Path) {
    let name = dir.file_name().unwrap().to_str().unwrap();
    let bin = target()
        .join(Platform::host().triple)
        .join("release")
        .join(name);
    let instance = PathBuf::from(format!("/dev/shm/mfdk-cli-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&instance);
    fs::create_dir_all(instance.join("config")).unwrap();
    fs::create_dir_all(instance.join("mxl")).unwrap();
    fs::write(
        instance.join("config/parameters.json"),
        r#"{"redundancy":{"enabled":false,"witness":false}}"#,
    )
    .unwrap();
    let flow = "5fbd0c3e-34c8-4a8b-8b1a-6f3a5a0e2c11";
    fs::write(
        instance.join("config/io.json"),
        format!(r#"[{{"direction":"Output","port":"count","type":"MxlFlow","id":"{flow}"}}]"#),
    )
    .unwrap();
    let descriptor = fs::read(dir.join("mfdk.descriptor.json")).unwrap();
    let mut child = Command::new(&bin)
        .env_clear()
        .env(
            "MFDK_DESCRIPTOR_DIGEST",
            mfdk_describe::descriptor::sha256(&descriptor),
        )
        .env("MFDK_CHART_CONTRACT", env!("CARGO_PKG_VERSION"))
        .env("MFDK_MODE", "1")
        .env("MFDK_LOCK", dir.join("mfdk.lock.json"))
        .env("MFDK_CONFIG", instance.join("config"))
        .env("MFDK_MXL_DOMAIN", instance.join("mxl"))
        .env("MFDK_STORE", instance.join("store"))
        .env("MFDK_OPS_LISTEN", "127.0.0.1:0")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    // Each line is a JSON log record; readiness is the readiness event
    // that says ready. A deadline ends the wait however much it says.
    let ready = |line: &str| {
        serde_json::from_str::<serde_json::Value>(line)
            .is_ok_and(|r| r["event"] == "readiness" && r["ready"] == true)
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let mut said = Vec::new();
    while let Ok(line) =
        rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
    {
        let done = ready(&line);
        said.push(line);
        if done {
            break;
        }
    }
    assert!(
        said.last().is_some_and(|l| ready(l)),
        "never ready:\n{}",
        said.join("\n")
    );
    assert!(
        instance
            .join("mxl")
            .join(format!("{flow}.mxl-flow"))
            .is_dir()
    );
    ok(Command::new("kill").args(["-TERM", &child.id().to_string()]));
    let mut code = None;
    for _ in 0..600 {
        if let Some(status) = child.try_wait().unwrap() {
            code = status.code();
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if code.is_none() {
        let _ = child.kill();
    }
    let _ = fs::remove_dir_all(&instance);
    assert_eq!(code, Some(0), "a SIGTERM ends it clean");
}

#[test]
fn the_scaffold_rechecks_breaking_changes_on_title_edits() {
    let ci = include_str!("../templates/rust/.github/workflows/ci.yml");
    assert!(ci.contains("  pull_request:\n    types: [opened, synchronize, reopened, edited]\n"));
}

/// The scaffold CI's `breaking` step, the lines of its `run` block.
fn breaking_step() -> String {
    let ci = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("templates/rust/.github/workflows/ci.yml"),
    )
    .unwrap();
    let step = &ci[ci.find("- id: breaking").expect("a breaking step")..];
    let run = &step[step.find("run: |\n").unwrap() + "run: |\n".len()..];
    run.lines()
        .take_while(|l| l.starts_with("          ") || l.is_empty())
        .take_while(|l| !l.is_empty())
        .map(|l| format!("{}\n", &l[10..]))
        .collect()
}

// The CI marks a change breaking for a `!` in the title or in a subject
// since the last v* tag, and not for one before it.
#[test]
fn the_scaffold_ci_marks_a_change_breaking_by_its_title_or_its_subjects() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, config) = (tmp.path().join("repo"), tmp.path().join("gitconfig"));
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", &config)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    let commit = |subject: &str| git(&["commit", "-q", "--allow-empty", "-m", subject]);
    let flag = |title: &str| {
        let output = tmp.path().join("output");
        fs::write(&output, "").unwrap();
        let out = Command::new("bash")
            .args(["-c", &breaking_step()])
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", &config)
            .env("GITHUB_WORKSPACE", &repo)
            .env("GITHUB_OUTPUT", &output)
            .env("TITLE", title)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        fs::read_to_string(&output).unwrap()
    };
    git(&["init", "-q"]);
    commit("feat!: drop a command of the first release");
    git(&["tag", "v1.0.0"]);
    commit("fix: a fix");
    assert_eq!(flag("feat: a feature"), "");
    assert_eq!(flag("feat(api)!: drop hold"), "flag=--breaking\n");
    commit("feat(api)!: drop hold");
    assert_eq!(flag("fix: another fix"), "flag=--breaking\n");
}
