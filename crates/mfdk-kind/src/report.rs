//! Case results and the evidence a case leaves before teardown.
//!
//! Each result carries a status, a one-line reason, what was expected
//! and observed, and the evidence files. A problem of
//! the cluster or a tool is `error`, never `fail`, so a broken cluster
//! changes no code.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::cluster::{Cluster, Infra};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    Skip,
    Error,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Pass => "pass",
            Status::Fail => "fail",
            Status::Skip => "skip",
            Status::Error => "error",
        }
    }
}

/// The result of one case.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub id: &'static str,
    pub status: Status,
    pub reason: String,
    pub expected: String,
    pub observed: String,
    pub evidence: Vec<String>,
}

impl Outcome {
    pub fn pass(id: &'static str, expected: impl Into<String>) -> Outcome {
        let expected = expected.into();
        Outcome {
            id,
            status: Status::Pass,
            reason: String::new(),
            observed: expected.clone(),
            expected,
            evidence: Vec::new(),
        }
    }

    /// A case the function declares nothing for.
    pub fn skip(id: &'static str, expected: impl Into<String>) -> Outcome {
        Outcome {
            id,
            status: Status::Skip,
            reason: "the function declares nothing this case checks".into(),
            expected: expected.into(),
            observed: String::new(),
            evidence: Vec::new(),
        }
    }

    pub fn fail(
        id: &'static str,
        expected: impl Into<String>,
        observed: impl Into<String>,
    ) -> Outcome {
        let observed = observed.into();
        Outcome {
            id,
            status: Status::Fail,
            reason: observed.lines().next().unwrap_or_default().to_owned(),
            expected: expected.into(),
            observed,
            evidence: Vec::new(),
        }
    }

    pub fn error(id: &'static str, infra: &Infra) -> Outcome {
        Outcome {
            id,
            status: Status::Error,
            reason: infra.0.lines().next().unwrap_or_default().to_owned(),
            expected: String::new(),
            observed: infra.0.clone(),
            evidence: Vec::new(),
        }
    }

    fn json(&self) -> Value {
        json!({
            "id": self.id,
            "status": self.status.name(),
            "reason": self.reason,
            "expected": self.expected,
            "observed": self.observed,
            "evidence": self.evidence,
        })
    }
}

/// The report of a run, written to `report.json` in `dir`.
pub fn write(outcomes: &[Outcome], dir: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let file = dir.join("report.json");
    let results: Vec<Value> = outcomes.iter().map(Outcome::json).collect();
    let text = serde_json::to_string_pretty(&json!({"results": results}))?;
    std::fs::write(&file, text + "\n")?;
    Ok(file)
}

/// The exit code of a run: 2 on any `error`, else 1 on any `fail`, else 0.
pub fn exit_code(outcomes: &[Outcome]) -> i32 {
    if outcomes.iter().any(|o| o.status == Status::Error) {
        2
    } else if outcomes.iter().any(|o| o.status == Status::Fail) {
        1
    } else {
        0
    }
}

/// Writes the evidence of `namespace` to `dir`: its pods and events, and
/// each pod's log, `/status` and `/replicas`, read through the API
/// server's pod proxy since the images have no shell. Returns the files
/// written; a part that cannot be read is left out, and why is in
/// `missing.txt`.
pub fn evidence(cluster: &Cluster, namespace: &str, dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut missing = String::new();
    let mut save = |name: String, got: Result<String, Infra>| match got {
        Ok(text) => {
            let path = dir.join(&name);
            match std::fs::write(&path, text) {
                Ok(()) => files.push(path.display().to_string()),
                Err(e) => missing += &format!("{name}: {e}\n"),
            }
        }
        Err(e) => missing += &format!("{name}: {e}\n"),
    };
    if let Err(e) = std::fs::create_dir_all(dir) {
        return vec![format!("{}: {e}", dir.display())];
    }
    let n = ["-n", namespace];
    save(
        "pods.json".into(),
        cluster.kubectl(&["get", "pods", n[0], n[1], "-o", "json"]),
    );
    save(
        "events.json".into(),
        cluster.kubectl(&["get", "events", n[0], n[1], "-o", "json"]),
    );
    let pods = cluster
        .get(&["get", "pods", "-n", namespace])
        .map(|l| l["items"].as_array().cloned().unwrap_or_default())
        .unwrap_or_default();
    for pod in pods.iter().filter_map(|p| p["metadata"]["name"].as_str()) {
        let logs = cluster.kubectl(&["logs", "-n", namespace, pod, "--all-containers"]);
        save(format!("{pod}.log"), logs);
        for page in ["status", "replicas"] {
            let path = format!("/api/v1/namespaces/{namespace}/pods/{pod}:9090/proxy/{page}");
            save(
                format!("{pod}.{page}.json"),
                cluster.kubectl(&["get", "--raw", &path]),
            );
        }
    }
    if !missing.is_empty() {
        let path = dir.join("missing.txt");
        if std::fs::write(&path, missing).is_ok() {
            files.push(path.display().to_string());
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_infrastructure_error_outranks_a_failure() {
        let pass = Outcome::pass("MFDK-KND-001", "up");
        let fail = Outcome::fail("MFDK-RED-009", "ready", "tcgen is not ready\nmore");
        let error = Outcome::error("MFDK-RED-009", &Infra("kind: not found".into()));
        assert_eq!(exit_code(std::slice::from_ref(&pass)), 0);
        assert_eq!(exit_code(&[pass.clone(), fail.clone()]), 1);
        assert_eq!(exit_code(&[fail.clone(), error.clone()]), 2);
        assert_eq!(fail.reason, "tcgen is not ready");
        assert_eq!(error.status, Status::Error);
    }

    #[test]
    fn the_report_names_each_status() {
        let dir = std::env::temp_dir().join(format!("mfdk-kind-report-{}", std::process::id()));
        let outcomes = [
            Outcome::pass("MFDK-KND-001", "up"),
            Outcome::error("MFDK-RED-009", &Infra("helm: exit 1".into())),
            Outcome::skip("MFDK-CFG-005", "ready"),
        ];
        let file = write(&outcomes, &dir).unwrap();
        let report: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
        assert_eq!(report["results"][0]["status"], "pass");
        assert_eq!(report["results"][1]["status"], "error");
        assert_eq!(report["results"][2]["status"], "skip");
        assert_eq!(report["results"][1]["reason"], "helm: exit 1");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
