//! The Helm chart of a function, generated from its descriptor.
//!
//! A function chart is six files. Its one template includes the library
//! chart `mfdk-chart`, which renders every object; `values.yaml` carries
//! what the library reads from the descriptor under `mfdk`, and the
//! booking's keys with their defaults; `values.schema.json` refuses a key
//! the chart does not read under any key it reads, and admits an unknown
//! top-level key, which the chart ignores. Every key the chart reads
//! carries a description in the schema, which `values.yaml` repeats as a
//! comment. [`write()`] writes the chart, as the `mfdk-render` binary
//! does.
//!
//! ```mermaid
//! flowchart LR
//!   d["mfdk.descriptor.json"] --> g["mfdk_chart::render"]
//!   g --> c["Chart.yaml<br/>(depends on mfdk-chart)"]
//!   g --> v["values.yaml<br/>(mfdk.*, mode keys, config)"]
//!   g --> s["values.schema.json"]
//!   g --> t["templates/function.yaml<br/>(include mfdk.function)"]
//!   g --> f["files/<br/>(MFDK's alert rules and dashboard)"]
//! ```

mod values;
mod yaml;

use mfdk_describe::descriptor::sha256;
use mfdk_describe::jcs;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::process::Command;

/// The library chart every function chart depends on.
pub const LIBRARY: &str = "mfdk-chart";
/// Where the library chart is published.
pub const LIBRARY_REPOSITORY: &str = "oci://ghcr.io/qvest-digital/charts";
/// The chart contract: the library chart version a function chart is
/// generated for, the MFDK version. The library refuses to render a
/// function chart generated for another, and passes it to every pod as
/// `MFDK_CHART_CONTRACT`.
pub const CONTRACT: &str = env!("CARGO_PKG_VERSION");

/// The alert rules the PrometheusRule of `monitoring.prometheusRule`
/// carries, the chart's `files/mfdk.rules.yaml`.
const RULES: &str = include_str!("../../../alerts/mfdk.rules.yaml");

/// The dashboard the ConfigMap of `monitoring.dashboard` carries, the
/// chart's `files/mfdk-function.json`.
const DASHBOARD: &str = include_str!("../../../dashboards/mfdk-function.json");
/// The StatefulSet annotation that holds how many ready pods the set needs.
pub const READY_MIN: &str = "mfdk.qvest-digital.com/ready-min";
/// The class readiness expression, true for a StatefulSet with at least
/// its `ready-min` ready pods. The annotation is read through `string()`:
/// an evaluator that binds the object as a dynamic value refuses `int()`
/// on it.
pub const READY: &str = "(has(status.readyReplicas) ? status.readyReplicas : 0) >= int(string(metadata.annotations['mfdk.qvest-digital.com/ready-min']))";

/// The readiness entry of a class document: the expression and the kind it
/// is evaluated on, every StatefulSet of the release.
pub fn readiness() -> Value {
    json!({"apiVersion": "apps/v1", "kind": "StatefulSet", "ready": READY})
}

/// What the descriptor does not hold.
#[derive(Debug, Clone)]
pub struct Options {
    /// The chart's own version.
    pub version: String,
    /// The function's image, `<repository>:<tag>` or `<repository>@<digest>`.
    pub image: String,
}

/// A function chart: file paths within the chart directory and their text.
#[derive(Debug, Clone, PartialEq)]
pub struct Chart {
    pub files: BTreeMap<&'static str, String>,
}

/// Why a descriptor has no chart.
#[derive(Debug, Clone, PartialEq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// The function chart of a descriptor's bytes.
pub fn render(descriptor: &[u8], options: &Options) -> Result<Chart, Error> {
    let d = jcs::from_slice(descriptor).map_err(Error)?;
    let digest = sha256(descriptor);
    let (values, schema) = values::render(&d, &digest, &options.image)?;
    let name = d["function"]["name"]
        .as_str()
        .ok_or_else(|| Error("the descriptor names no function".into()))?;
    let chart = json!({
        "apiVersion": "v2",
        "name": name,
        "description": format!("The function {name}, rendered by {LIBRARY}."),
        "type": "application",
        "version": options.version,
        "dependencies": [{"name": LIBRARY, "version": CONTRACT, "repository": LIBRARY_REPOSITORY}],
    });
    let header = "# Generated from mfdk.descriptor.json; do not edit.\n";
    let files = BTreeMap::from([
        ("Chart.yaml", format!("{header}{}", yaml::to_string(&chart))),
        (
            "values.yaml",
            format!("{header}{}", yaml::documented(&values, &schema)),
        ),
        (
            "values.schema.json",
            serde_json::to_string_pretty(&schema).expect("a JSON value") + "\n",
        ),
        (
            "templates/function.yaml",
            "{{- include \"mfdk.function\" . }}\n".to_owned(),
        ),
        ("files/mfdk.rules.yaml", RULES.to_owned()),
        ("files/mfdk-function.json", DASHBOARD.to_owned()),
    ]);
    Ok(Chart { files })
}

/// Writes the chart of a descriptor's bytes to `out`. With `library`, the
/// library chart in that directory is packaged into the chart's `charts/`
/// by `helm package`, so the chart installs without the library's
/// repository.
pub fn write(
    descriptor: &[u8],
    options: &Options,
    library: Option<&Path>,
    out: &Path,
) -> Result<(), Error> {
    let chart = render(descriptor, options)?;
    let file = |path: &Path, text: &str| {
        let parent = path.parent().expect("a file in a directory");
        std::fs::create_dir_all(parent)
            .and_then(|()| std::fs::write(path, text))
            .map_err(|e| Error(format!("{}: {e}", path.display())))
    };
    for (path, text) in &chart.files {
        file(&out.join(path), text)?;
    }
    if let Some(library) = library {
        let charts = out.join("charts");
        let packaged = Command::new("helm")
            .arg("package")
            .arg(library)
            .arg("-d")
            .arg(&charts)
            .output()
            .map_err(|e| Error(format!("helm: {e}")))?;
        if !packaged.status.success() {
            let stderr = String::from_utf8_lossy(&packaged.stderr);
            return Err(Error(format!(
                "helm package {}: {}",
                library.display(),
                stderr.trim()
            )));
        }
    }
    Ok(())
}

/// The values [`render`] writes into `values.yaml`.
pub fn values(descriptor: &[u8], image: &str) -> Result<Value, Error> {
    let d = jcs::from_slice(descriptor).map_err(Error)?;
    Ok(values::render(&d, &sha256(descriptor), image)?.0)
}
