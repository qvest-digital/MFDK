//! `mfdk bless` against a git repository of its own, whose default branch
//! holds merged rows: what it adopts from CI, what it prunes, that it
//! needs a merge base, what a dry run exits with, and that it refuses a
//! runner built with the offline index math. The function crate's binary
//! writes a fixed row, standing in for golden mode.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use mfdk_golden::{Key, Platform, Row, Table};

/// A platform other than the host's: the arch a host blesses under
/// emulation or takes from CI.
fn other() -> Platform {
    *mfdk_golden::PLATFORMS
        .iter()
        .find(|p| **p != Platform::host())
        .unwrap()
}

fn row(triple: &str, compute: u32, hash: &str) -> Row {
    Row::new(Key::new("s", triple, [1, compute, 1]), [("out", hash)], "0")
}

fn table(rows: &[Row]) -> String {
    let mut t = Table::default();
    for r in rows {
        t.insert(r.clone());
    }
    t.to_text()
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn bless(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mfdk"))
        .env("CARGO_TARGET_DIR", dir.join("target"))
        .env_remove("RUSTFLAGS")
        .arg("bless")
        .args(["--manifest-path", &dir.join("Cargo.toml").to_string_lossy()])
        .args(args)
        .output()
        .unwrap()
}

/// Writes the crate's `Cargo.lock`, which a `--locked` build needs.
fn lockfile(dir: &Path) {
    let status = Command::new("cargo")
        .args(["generate-lockfile", "--offline", "--manifest-path"])
        .arg(dir.join("Cargo.toml"))
        .status()
        .unwrap();
    assert!(status.success());
}

/// The binary's source: golden mode's interface, `--mfdk-golden
/// <scenario> <out>`, writing the host's row with `hash` as the output's.
fn main_rs(hash: &str) -> String {
    let rows = table(&[row(Platform::host().triple, 1, hash)]);
    format!(
        "fn main() {{\n    let out = std::env::args().nth(3).unwrap();\n    \
         std::fs::write(out, {rows:?}).unwrap();\n}}\n"
    )
}

/// A function crate whose default branch `main` holds one merged row of
/// the other arch, checked out on a branch of its own.
fn repository() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let golden = dir.join("tests/golden");
    fs::create_dir_all(&golden).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"f\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
         [[bin]]\nname = \"f\"\npath = \"main.rs\"\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(dir.join("main.rs"), main_rs("computed")).unwrap();
    fs::write(dir.join(".gitignore"), "target/\n").unwrap();
    fs::write(
        dir.join("mfdk.descriptor.json"),
        r#"{"platforms": {"values": ["linux/amd64", "linux/arm64"]}}"#,
    )
    .unwrap();
    fs::write(golden.join("s.json"), r#"{"range": [0, 1]}"#).unwrap();
    fs::write(
        golden.join("s.rows.json"),
        table(&[row(other().triple, 1, "merged")]),
    )
    .unwrap();
    lockfile(dir);
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "rows"]);
    git(dir, &["checkout", "-q", "-b", "work"]);
    tmp
}

fn native_artifact(dir: &Path) -> Row {
    let out = bless(dir, &["--dry-run", "--arch", "host", "--base", "main"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Each triple is named.
    let started = format!("[0 s] golden {}\n", Platform::host().triple);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.starts_with(&started), "{stderr}");
    let path = dir
        .join("target/mfdk/golden")
        .join(Platform::host().triple)
        .join("f/s.rows.json");
    let rows = Table::parse(&fs::read(path).unwrap()).unwrap();
    let row = rows.rows().next().unwrap().clone();
    assert!(row.source.as_deref().unwrap().starts_with("sha256:"));
    row
}

#[test]
fn a_native_fault_blocks_dry_run_and_reblessing() {
    let tmp = repository();
    let dir = tmp.path();
    let mut held = native_artifact(dir);
    held.state = "changed".into();
    let path = dir.join("tests/golden/s.rows.json");
    let before = table(&[held, row(other().triple, 1, "merged")]);
    fs::write(&path, &before).unwrap();
    for args in [vec!["--arch", "host"], vec!["--arch", "host", "--dry-run"]] {
        let out = bless(dir, &args);
        let message = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{message}");
        assert!(message.contains("determinism_fault"), "{message}");
        assert!(!message.contains("missed bless"));
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
    }
}

#[test]
fn ci_rejects_a_mixed_batch_before_writing_and_checks_working_bytes() {
    let tmp = repository();
    let dir = tmp.path();
    let ci = dir.join("target/ci/f");
    fs::create_dir_all(&ci).unwrap();
    let source = native_artifact(repository().path()).source;
    let foreign = |version, hash| Row {
        source: source.clone(),
        ..row(other().triple, version, hash)
    };
    let path = dir.join("tests/golden/s.rows.json");
    let before = table(&[row(other().triple, 1, "merged"), foreign(3, "held")]);
    fs::write(&path, &before).unwrap();
    let artifact = ci.join("s.rows.json");
    fs::write(
        &artifact,
        table(&[foreign(2, "new"), foreign(3, "different")]),
    )
    .unwrap();
    let run = || {
        bless(
            dir,
            &[
                "--from-ci",
                &dir.join("target/ci").to_string_lossy(),
                "--base",
                "main",
            ],
        )
    };
    let out = run();
    assert!(String::from_utf8_lossy(&out.stderr).contains("determinism_fault"));
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    fs::write(&artifact, table(&[row(other().triple, 2, "legacy")])).unwrap();
    assert!(String::from_utf8_lossy(&run().stderr).contains("missing CI source"));
    fs::write(&artifact, table(&[foreign(2, "new")])).unwrap();
    fs::write(dir.join("main.rs"), "fn main() {}").unwrap();
    let out = run();
    assert!(String::from_utf8_lossy(&out.stderr).contains("different CI source"));
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
}

#[test]
fn downloads_must_leave_the_native_source_unchanged() {
    let tmp = repository();
    let dir = tmp.path();
    let before = native_artifact(dir);
    let mut foreign = row(other().triple, 2, "ci");
    foreign.source = before.source.clone();
    let download = dir.join("ci");
    for package in ["f", "sibling"] {
        let path = download.join("golden-rows-arm").join(package);
        fs::create_dir_all(&path).unwrap();
        fs::write(
            path.join("s.rows.json"),
            table(std::slice::from_ref(&foreign)),
        )
        .unwrap();
    }
    let import = |path: &Path| {
        bless(
            dir,
            &["--from-ci", &path.to_string_lossy(), "--base", "main"],
        )
    };
    let refused = import(&download);
    assert!(String::from_utf8_lossy(&refused.stderr).contains("outside the workspace"));
    let supported = dir.join("target/ci");
    fs::rename(download, &supported).unwrap();
    let out = import(&supported);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(native_artifact(dir), before);
}

#[test]
fn an_ignored_local_input_is_named_and_the_same_import_can_be_retried() {
    let tmp = repository();
    let dir = tmp.path();
    fs::write(dir.join(".gitignore"), "target/\nscratch.log\n").unwrap();
    let mut foreign = row(other().triple, 2, "ci");
    foreign.source = native_artifact(dir).source;
    let download = tempfile::tempdir().unwrap();
    let package = download.path().join("f");
    fs::create_dir(&package).unwrap();
    fs::write(package.join("s.rows.json"), table(&[foreign])).unwrap();
    let import = || {
        bless(
            dir,
            &[
                "--from-ci",
                &download.path().to_string_lossy(),
                "--base",
                "main",
            ],
        )
    };
    let path = dir.join("tests/golden/s.rows.json");
    let before = fs::read(&path).unwrap();
    let scratch = dir.join("scratch.log");
    fs::write(&scratch, "local").unwrap();
    let out = import();
    let message = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        message.contains("scratch.log") && message.contains("commit"),
        "{message}"
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    fs::rename(scratch, dir.join("target/scratch.log")).unwrap();
    assert!(import().status.success());
    assert_ne!(fs::read(path).unwrap(), before);
}

// CI's rows fill in what the host cannot bless natively, a new version's
// row here, and leave the merged row and the host's own alone.
#[test]
fn from_ci_adopts_the_other_arch_rows_this_branch_lacks() {
    let tmp = repository();
    let dir = tmp.path();
    let ci = dir.join("target/ci/golden-rows/f");
    fs::create_dir_all(&ci).unwrap();
    let source = native_artifact(dir).source;
    let new = Row {
        source: source.clone(),
        ..row(other().triple, 2, "ci")
    };
    let ci_rows = [
        Row {
            source: source.clone(),
            ..row(other().triple, 1, "differs")
        },
        new.clone(),
        Row {
            source,
            ..row(Platform::host().triple, 2, "host")
        },
    ];
    fs::write(ci.join("s.rows.json"), table(&ci_rows)).unwrap();

    let out = bless(
        dir,
        &[
            "--from-ci",
            &dir.join("target/ci").to_string_lossy(),
            "--base",
            "main",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("wrote: {}\n", new.key)
    );
    let rows = fs::read_to_string(dir.join("tests/golden/s.rows.json")).unwrap();
    assert_eq!(rows, table(&[row(other().triple, 1, "merged"), new]));
}

// A scenario removed from the tree takes its rows, merged ones included,
// only with --prune.
#[test]
fn prune_removes_the_rows_of_a_removed_scenario() {
    let tmp = repository();
    let dir = tmp.path();
    let empty = dir.join("target/empty");
    fs::create_dir_all(&empty).unwrap();
    fs::remove_file(dir.join("tests/golden/s.json")).unwrap();
    let from_ci = ["--from-ci", &empty.to_string_lossy(), "--base", "main"].map(String::from);

    let out = bless(dir, &from_ci.each_ref().map(String::as_str));
    assert!(out.status.success());
    assert!(dir.join("tests/golden/s.rows.json").exists());

    let mut args = from_ci.to_vec();
    args.push("--prune".into());
    let out = bless(dir, &args.iter().map(String::as_str).collect::<Vec<_>>());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("pruned: s on "));
    assert!(!dir.join("tests/golden/s.rows.json").exists());
}

#[test]
fn a_bless_without_a_merge_base_is_an_error() {
    let tmp = repository();
    let dir = tmp.path();
    let out = bless(
        dir,
        &["--from-ci", &dir.to_string_lossy(), "--base", "origin/main"],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no_baseline"));
}

#[test]
fn an_unknown_verb_is_a_usage_error() {
    let out = Command::new(env!("CARGO_BIN_EXE_mfdk"))
        .arg("blss")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("usage: mfdk bless"));
}

// `--version` names the MFDK version and the commit built from, and `--help`
// prints the usage on stdout, after a verb too; both exit 0.
#[test]
fn the_version_and_the_help_are_no_usage_errors() {
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_mfdk"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let rev = option_env!("MFDK_SOURCE_REV").unwrap_or("source revision unknown");
    let version = format!("mfdk {} ({rev})\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(run(&["--version"]), version);
    for args in [&["--help"][..], &["new", "--help"]] {
        assert!(run(args).starts_with("usage: mfdk bless"), "{args:?}");
    }
}

// CI's gate rests on the dry run's exit code: 1 on any finding.
#[test]
fn a_dry_run_with_a_finding_exits_1_and_writes_nothing() {
    let tmp = repository();
    let dir = tmp.path();
    let before = fs::read_to_string(dir.join("tests/golden/s.rows.json")).unwrap();
    // No --base and no remote: the local main's rows, which a line says.
    let out = bless(dir, &["--dry-run", "--arch", "host"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("MFDK-GLD-001 missed bless: s on"),
        "{stderr}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("the local main's"), "{stdout}");
    assert_eq!(
        fs::read_to_string(dir.join("tests/golden/s.rows.json")).unwrap(),
        before
    );
    // The bless writes the row, and the dry run then passes.
    assert!(
        bless(dir, &["--arch", "host", "--base", "main"])
            .status
            .success()
    );
    let out = bless(dir, &["--dry-run", "--arch", "host", "--base", "main"]);
    assert_eq!(out.status.code(), Some(0));
}

// The merged rows are those at the merge base with --base, else
// origin/HEAD, else origin/main, else the local main, a line naming a
// fallback. The branch's binary no longer computes the host row its
// parent holds, so each base shows in the dry run's exit code.
#[test]
fn the_base_is_the_given_ref_else_origin_head_else_origin_main_else_main() {
    let tmp = repository();
    let dir = tmp.path();
    let rows = |hash: &str| {
        table(&[
            row(other().triple, 1, "merged"),
            row(Platform::host().triple, 1, hash),
        ])
    };
    fs::write(dir.join("tests/golden/s.rows.json"), rows("computed")).unwrap();
    git(dir, &["commit", "-q", "-am", "host row"]);
    fs::write(dir.join("main.rs"), main_rs("changed")).unwrap();
    fs::write(dir.join("tests/golden/s.rows.json"), rows("changed")).unwrap();
    git(dir, &["commit", "-q", "-am", "changed"]);
    let dry = |args: &[&str]| {
        let out = bless(dir, &[&["--dry-run", "--arch", "host"], args].concat());
        let said = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (out.status.code(), said(&out.stdout), said(&out.stderr))
    };

    git(dir, &["update-ref", "refs/remotes/origin/work", "work"]);
    git(
        dir,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/work",
        ],
    );
    git(dir, &["update-ref", "refs/remotes/origin/main", "work~1"]);
    git(dir, &["branch", "-f", "main", "work~1"]);
    let (code, stdout, stderr) = dry(&[]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(!stdout.contains("no origin/HEAD"), "{stdout}");
    let (code, _, stderr) = dry(&["--base", "main"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("unintended change"), "{stderr}");

    git(
        dir,
        &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"],
    );
    git(dir, &["branch", "-f", "main", "work"]);
    let (code, stdout, stderr) = dry(&[]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("origin/main's"), "{stdout}");

    git(dir, &["update-ref", "-d", "refs/remotes/origin/main"]);
    let (code, stdout, stderr) = dry(&[]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains("the local main's"), "{stdout}");

    git(dir, &["branch", "-D", "main"]);
    let (code, _, stderr) = dry(&[]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("no_baseline"), "{stderr}");
}

// The offline index math is for tests only: a release build that turns
// it on is not the binary that ships golden mode.
#[test]
fn a_runner_built_with_the_offline_index_math_is_refused() {
    let tmp = repository();
    let dir = tmp.path();
    let time = dir.join("mfdk-time");
    fs::create_dir_all(&time).unwrap();
    fs::write(
        time.join("Cargo.toml"),
        "[package]\nname = \"mfdk-time\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
         [lib]\npath = \"lib.rs\"\n\n[features]\nharness = []\n",
    )
    .unwrap();
    fs::write(time.join("lib.rs"), "").unwrap();
    let manifest = dir.join("Cargo.toml");
    let text = fs::read_to_string(&manifest).unwrap().replace(
        "[workspace]",
        "[dependencies]\nmfdk-time = { path = \"mfdk-time\", features = [\"harness\"] }\n\n[workspace]",
    );
    fs::write(&manifest, text).unwrap();
    lockfile(dir);
    let out = bless(dir, &["--dry-run", "--arch", "host", "--base", "main"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("compiles the offline index math"),
        "{stderr}"
    );
}

// Emulation without a sysroot is refused before anything compiles,
// whether QEMU_LD_PREFIX is unset or names no directory, as in a
// builder for one arch.
#[test]
fn emulation_without_a_sysroot_is_an_error() {
    let tmp = repository();
    let dir = tmp.path();
    for prefix in [None, Some(dir.join("no-sysroot"))] {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mfdk"));
        match &prefix {
            Some(p) => c.env("QEMU_LD_PREFIX", p),
            None => c.env_remove("QEMU_LD_PREFIX"),
        };
        let out = c
            .args(["bless", "--dry-run", "--base", "main", "--manifest-path"])
            .arg(dir.join("Cargo.toml"))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{prefix:?}: {stderr}");
        assert!(stderr.contains("QEMU_LD_PREFIX"), "{prefix:?}: {stderr}");
    }
}
