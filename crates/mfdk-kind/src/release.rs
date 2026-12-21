//! A function release on the cluster: the chart rendered from the
//! descriptor, the claim values a booking of one mode writes, the Helm
//! install, and the handle read over the release's StatefulSets.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::cluster::{Cluster, Infra};
use crate::handle;

/// A mode a booking selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Singleton,
    Lockstep,
    TwoPlusWitness,
}

impl Mode {
    /// The modes a descriptor's first component offers.
    pub fn offered(descriptor: &Value) -> Vec<Mode> {
        let p = &descriptor["components"][0]["profile"];
        let has = |m: &str| {
            p["values"]
                .as_array()
                .is_some_and(|v| v.iter().any(|x| x == m))
        };
        let mut modes = Vec::new();
        if has("singleton") {
            modes.push(Mode::Singleton);
        }
        if has("lockstep") {
            modes.push(Mode::Lockstep);
        }
        if p["witness"] == true {
            modes.push(Mode::TwoPlusWitness);
        }
        modes
    }

    /// The engines a booking in this mode runs: the first component's
    /// default replica count at N, two at 2 + W.
    pub fn engines(self, descriptor: &Value) -> u64 {
        match self {
            Mode::Singleton => 1,
            Mode::Lockstep => descriptor["components"][0]["replicas"]["default"]
                .as_u64()
                .unwrap_or(1),
            Mode::TwoPlusWitness => 2,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::Singleton => "1",
            Mode::Lockstep => "n",
            Mode::TwoPlusWitness => "2w",
        }
    }
}

/// The id a booking gives the output `port` in `namespace`: a version 4
/// shaped UUID from a hash of both, so a rerun books the same ids.
pub fn flow_id(namespace: &str, port: &str) -> String {
    let mut h = Sha256::digest(format!("{namespace}/{port}"));
    h[6] = (h[6] & 0x0f) | 0x40;
    h[8] = (h[8] & 0x3f) | 0x80;
    let hex: String = h[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// The claim values of a booking in `mode` in `namespace`: only the keys
/// the class schema renders, the mode's own and the booked output ids,
/// with an in-memory MXL domain per pod in place of the platform's.
pub fn values(descriptor: &Value, mode: Mode, namespace: &str) -> Value {
    let io: Vec<Value> = descriptor["components"][0]["outputs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o["name"].as_str())
        .map(|port| {
            json!({"direction": "Output", "port": port, "type": "MxlFlow", "id": flow_id(namespace, port)})
        })
        .collect();
    let mut values = json!({
        "redundancy": {
            "enabled": mode != Mode::Singleton,
            "witness": mode == Mode::TwoPlusWitness,
        },
        "mxl": {"volume": {"emptyDir": {"medium": "Memory", "sizeLimit": "64Mi"}}},
        "mfdk": {"io": io},
    });
    // With IS-04 on, an engine needs the seed its NMOS ids derive from.
    if descriptor["nmos"]["is04"] == true {
        values["nmos"] = json!({"registry": "", "clusterSeed": "kind"});
    }
    values
}

/// Writes the function chart of `descriptor` to `dir`, with the library
/// chart at `library` packaged into its `charts/`, as `mfdk-render` does,
/// and returns its path.
pub fn chart(descriptor: &[u8], image: &str, library: &Path, dir: &Path) -> Result<PathBuf, Infra> {
    let options = mfdk_chart::Options {
        version: "0.0.0".into(),
        image: image.into(),
    };
    let chart = dir.join("chart");
    mfdk_chart::write(descriptor, &options, Some(library), &chart)
        .map_err(|e| Infra(e.to_string()))?;
    Ok(chart)
}

/// A release installed into a namespace of its own.
pub struct Release {
    pub name: String,
    pub namespace: String,
}

impl Release {
    /// Installs `chart` as `name` into `namespace` with `values`, without
    /// waiting: the handle says when it is ready. `Ok(Err)` is the chart's
    /// fault: it does not render, or the API server refuses an object of
    /// it as invalid or by an admission webhook.
    pub fn install(
        cluster: &Cluster,
        chart: &Path,
        name: &str,
        namespace: &str,
        values: &Value,
        dir: &Path,
    ) -> Result<Result<Release, String>, Infra> {
        std::fs::create_dir_all(dir).map_err(|e| Infra(format!("{}: {e}", dir.display())))?;
        let file = dir.join(format!("{namespace}.values.json"));
        let text = serde_json::to_string_pretty(values).expect("a JSON value");
        std::fs::write(&file, text).map_err(|e| Infra(format!("{}: {e}", file.display())))?;
        let (chart, file) = (chart.to_string_lossy(), file.to_string_lossy());
        let args = |verb| {
            [
                verb,
                name,
                &chart,
                "--namespace",
                namespace,
                "--values",
                &file,
            ]
        };
        if let Err(e) = crate::cluster::run("helm", &args("template")) {
            return Ok(Err(format!("the chart does not render: {e}")));
        }
        match cluster.helm(&[&args("install")[..], &["--create-namespace"]].concat()) {
            Ok(_) => Ok(Ok(Release {
                name: name.into(),
                namespace: namespace.into(),
            })),
            Err(e) if refused(&e.0) => Ok(Err(format!("the API server refuses the chart: {e}"))),
            Err(e) => Err(e),
        }
    }

    /// Upgrades the release to `chart` with `values`, without waiting.
    /// `Ok(Err)` is the chart's fault, as for [`Release::install`].
    pub fn upgrade(
        &self,
        cluster: &Cluster,
        chart: &Path,
        values: &Value,
        dir: &Path,
    ) -> Result<Result<(), String>, Infra> {
        let file = dir.join(format!("{}.upgrade.json", self.namespace));
        let text = serde_json::to_string_pretty(values).expect("a JSON value");
        std::fs::write(&file, text).map_err(|e| Infra(format!("{}: {e}", file.display())))?;
        let (chart, file) = (chart.to_string_lossy(), file.to_string_lossy());
        let args = [
            "upgrade",
            &self.name,
            &chart,
            "--namespace",
            &self.namespace,
            "--values",
            &file,
        ];
        match cluster.helm(&args) {
            Ok(_) => Ok(Ok(())),
            Err(e) if refused(&e.0) => Ok(Err(format!("the API server refuses the upgrade: {e}"))),
            Err(e) => Err(e),
        }
    }

    /// Removes the release and its namespace, whichever of them exists.
    /// Its pods go at once rather than after their grace period, so the
    /// next install finds the nodes' CPU free.
    pub fn uninstall(&self, cluster: &Cluster) -> Result<(), Infra> {
        let ns = self.namespace.as_str();
        let gone = "--ignore-not-found";
        cluster.helm(&["uninstall", &self.name, "--namespace", ns, gone])?;
        let pods = [
            "delete",
            "pods",
            "--all",
            "-n",
            ns,
            "--grace-period=0",
            "--force",
            gone,
        ];
        cluster.kubectl(&pods)?;
        cluster.kubectl(&["delete", "namespace", ns, "--wait=false", gone])?;
        Ok(())
    }

    /// The release's StatefulSets.
    pub fn sets(&self, cluster: &Cluster) -> Result<Vec<Value>, Infra> {
        let selector = format!("app.kubernetes.io/instance={}", self.name);
        let list = cluster.get(&[
            "get",
            "statefulsets",
            "-n",
            &self.namespace,
            "-l",
            &selector,
        ])?;
        Ok(list["items"].as_array().cloned().unwrap_or_default())
    }

    /// The handle: the class readiness expression over every StatefulSet
    /// of the release. `Err` names the first set it does not hold for, or
    /// why it has no value there.
    pub fn handle(&self, cluster: &Cluster) -> Result<Result<(), String>, Infra> {
        let sets = self.sets(cluster)?;
        if sets.is_empty() {
            return Ok(Err("the release has no StatefulSet".into()));
        }
        let expr = mfdk_chart::READY;
        for set in &sets {
            let name = set["metadata"]["name"].as_str().unwrap_or("?");
            match handle::ready(expr, set) {
                Ok(true) => {}
                Ok(false) => return Ok(Err(format!("{name} is not ready"))),
                Err(e) => return Ok(Err(format!("{name}: {e}"))),
            }
        }
        Ok(Ok(()))
    }
}

/// Whether a helm error is the API server refusing an object: a
/// validation failure ("is invalid") or an admission webhook's denial.
fn refused(error: &str) -> bool {
    error.contains(" is invalid: ") || error.contains("denied the request")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor() -> Value {
        let text = include_str!("../../../examples/timecode/mfdk.descriptor.json");
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn a_booking_writes_its_modes_keys_and_an_id_per_output() {
        let d = descriptor();
        let modes = Mode::offered(&d);
        assert_eq!(
            modes,
            [Mode::Singleton, Mode::Lockstep, Mode::TwoPlusWitness]
        );
        let v = values(&d, Mode::TwoPlusWitness, "red-009-2w");
        assert_eq!(v["redundancy"], json!({"enabled": true, "witness": true}));
        let io = v["mfdk"]["io"].as_array().unwrap();
        assert_eq!(io.len(), 1);
        assert_eq!(io[0]["port"], "timecode");
        assert_eq!(io[0]["id"], flow_id("red-009-2w", "timecode"));
        let single = values(&d, Mode::Singleton, "red-009-1");
        assert_eq!(
            single["redundancy"],
            json!({"enabled": false, "witness": false})
        );
        // An engine with IS-04 on refuses to start without a seed.
        let seeded = |d: &Value| values(d, Mode::Singleton, "ns")["nmos"]["clusterSeed"].clone();
        let mut on = d.clone();
        on["nmos"]["is04"] = json!(true);
        assert_eq!(seeded(&on), "kind");
        on["nmos"]["is04"] = json!(false);
        assert_eq!(seeded(&on), Value::Null);
    }

    #[test]
    fn a_flow_id_is_a_version_4_uuid_stable_per_namespace_and_port() {
        let id = flow_id("ns", "timecode");
        assert_eq!(id, flow_id("ns", "timecode"));
        assert_ne!(id, flow_id("ns2", "timecode"));
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
        assert!(parts[2].starts_with('4'));
        assert!(matches!(parts[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'));
    }

    #[test]
    fn an_api_refusal_is_the_charts_and_anything_else_is_not() {
        assert!(refused(
            r#"Error: INSTALLATION FAILED: MxlFlowRedundancySet.mxl.io "a" is invalid: spec.members: Required value"#
        ));
        assert!(refused(
            r#"Error: admission webhook "v.example" denied the request: no"#
        ));
        assert!(!refused(
            "Error: INSTALLATION FAILED: Kubernetes cluster unreachable"
        ));
    }

    #[test]
    fn a_mode_runs_its_engines() {
        let d = descriptor();
        assert_eq!(Mode::Singleton.engines(&d), 1);
        assert_eq!(Mode::Lockstep.engines(&d), 3);
        assert_eq!(Mode::TwoPlusWitness.engines(&d), 2);
    }
}
