//! The run lock and the cleanup, with `kind` replaced by a script that
//! logs each call and keeps the cluster it made as a file. Its create
//! waits for a release file, then fails, as a create that loses to the
//! node image would.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const KIND: &str = r#"#!/bin/sh
echo "$*" >> "$KIND_LOG"
case "$1 $2" in
"get clusters") cat "$KIND_STATE" 2>/dev/null || true ;;
"delete cluster") rm -f "$KIND_STATE" ;;
"create cluster")
  echo "$4" > "$KIND_STATE"
  i=0
  while [ ! -e "$KIND_RELEASE" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done
  rm -f "$KIND_STATE"
  exit 1 ;;
esac
"#;

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(test: &str) -> Scratch {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["bin", "tmp", "checkout"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let kind = dir.join("bin/kind");
        std::fs::write(&kind, KIND).unwrap();
        std::fs::set_permissions(&kind, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            dir.join("descriptor.json"),
            r#"{"components": [{"profile": {"values": ["singleton"]}}]}"#,
        )
        .unwrap();
        Scratch { dir }
    }

    fn command(&self, out: &str) -> Command {
        let path = format!(
            "{}:{}",
            self.dir.join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let mut c = Command::new(env!("CARGO_BIN_EXE_mfdk-kind"));
        c.args(["--descriptor", &self.path("descriptor.json")])
            .args(["--node-image", "kindest/node:test"])
            .args(["--case", "MFDK-KND-001"])
            .args(["--checkout", &self.path("checkout")])
            .args(["--out", &self.path(out)])
            .env("PATH", path)
            .env("TMPDIR", self.dir.join("tmp"))
            .env("KIND_LOG", self.dir.join("kind.log"))
            .env("KIND_STATE", self.dir.join("cluster"))
            .env("KIND_RELEASE", self.dir.join("release"));
        c
    }

    fn path(&self, name: &str) -> String {
        self.dir.join(name).to_string_lossy().into_owned()
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("kind.log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn release(&self) {
        std::fs::write(self.dir.join("release"), "").unwrap();
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// Every run from one checkout shares the cluster name, and a run
/// deletes a cluster of its name as a leftover, so without the lock the
/// second run deletes the first one's live cluster. A different `--out`
/// changes nothing.
#[test]
fn a_second_run_is_refused_while_the_first_holds_the_lock() {
    let s = Scratch::new("second-run");
    let first = s.command("out-1").stdout(Stdio::piped()).spawn().unwrap();
    let start = Instant::now();
    while !s.calls().iter().any(|c| c.starts_with("create cluster")) {
        assert!(start.elapsed() < Duration::from_secs(30), "no create");
        std::thread::sleep(Duration::from_millis(50));
    }

    let second = s.command("out-2").output().unwrap();
    assert_eq!(second.status.code(), Some(2), "{}", stdout(&second));
    assert!(
        stdout(&second).contains("is in use by another run"),
        "{}",
        stdout(&second)
    );
    assert!(
        s.dir.join("cluster").exists(),
        "the first run's cluster is gone"
    );
    assert_eq!(s.calls().len(), 2, "{:?}", s.calls());

    s.release();
    let first = first.wait_with_output().unwrap();
    assert_eq!(first.status.code(), Some(2), "{}", stdout(&first));
    assert!(
        !s.calls().iter().any(|c| c.starts_with("delete")),
        "{:?}",
        s.calls()
    );
}

/// A create that fails may have lost the name to another holder, so
/// the run deletes no cluster it did not make. kind removes the nodes
/// of a create that fails itself.
#[test]
fn a_failed_create_deletes_nothing() {
    let s = Scratch::new("failed-create");
    s.release();
    let run = s.command("out").output().unwrap();
    assert_eq!(run.status.code(), Some(2), "{}", stdout(&run));
    assert!(
        stdout(&run).contains("kind create cluster"),
        "{}",
        stdout(&run)
    );
    let calls = s.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[0].starts_with("get clusters"), "{calls:?}");
    assert!(calls[1].starts_with("create cluster"), "{calls:?}");

    // The lock went with the run that held it.
    let again = s.command("out").output().unwrap();
    assert!(!stdout(&again).contains("in use"), "{}", stdout(&again));
    assert_eq!(s.calls().len(), 4, "{:?}", s.calls());
    assert!(
        !s.calls().iter().any(|c| c.starts_with("delete")),
        "{:?}",
        s.calls()
    );
}

// A node check that already failed still needs proof of teardown.
#[test]
fn failed_node_check_still_checks_that_kind_removed_the_cluster() {
    let s = Scratch::new("failed-nodes");
    let script = s.dir.join("bin/kind");
    std::fs::write(
        &script,
        r#"#!/bin/sh
echo "$*" >> "$KIND_LOG"
case "$1 $2" in
"create cluster") echo "$4" > "$KIND_STATE" ;;
"get clusters") cat "$KIND_STATE" 2>/dev/null || true ;;
esac
"#,
    )
    .unwrap();
    let kubectl = s.dir.join("bin/kubectl");
    std::fs::write(&kubectl, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(kubectl, std::fs::Permissions::from_mode(0o755)).unwrap();
    let run = s.command("out").output().unwrap();
    assert_eq!(run.status.code(), Some(2));
    assert!(s.calls().last().unwrap().starts_with("get clusters"));
    assert!(
        stdout(&run).contains("listed after teardown"),
        "{}",
        stdout(&run)
    );
}
