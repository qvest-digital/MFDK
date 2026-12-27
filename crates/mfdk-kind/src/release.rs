//! A function release on the cluster: the chart rendered from the
//! descriptor, the values for one mode, the Helm
//! install, and the handle read over the release's StatefulSets.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::cluster::{Cluster, Infra};

pub use crate::selection::Mode;

impl Mode {
    /// The engines in this mode: the first component's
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

/// The id an instance gives the output `port` in `namespace`: a version 4
/// shaped UUID from a hash of both, so a rerun configures the same ids.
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

pub const DOMAIN: &str = "/run/mxl/domain";

/// The ports a run configures for the declared `input`: its own name, or
/// for a family its least count of members, `<family>-00` and on.
fn input_ports(input: &Value) -> Vec<String> {
    let name = input["name"].as_str().unwrap_or_default();
    match input["cardinality"]["min"].as_u64() {
        Some(min) => (0..min).map(|k| format!("{name}-{k:02}")).collect(),
        None => vec![name.to_owned()],
    }
}

/// The values of one install: an entry in `mfdk.io` per output and input,
/// the inputs' on flows nobody writes, and the mode's keys.
/// Select only keys exposed by the profile. Function runs share the
/// agent's node directory and run without real-time capabilities.
pub fn values(descriptor: &Value, mode: Mode, namespace: &str, function: bool) -> Value {
    let entry = |direction: &str, port: &str, id: String| json!({"direction": direction, "port": port, "type": "MxlFlow", "id": id});
    let component = &descriptor["components"][0];
    let ports = |side: &str| component[side].as_array().into_iter().flatten();
    let outputs = ports("outputs")
        .filter_map(|o| o["name"].as_str())
        .map(|port| entry("Output", port, flow_id(namespace, port)));
    let inputs = ports("inputs").flat_map(input_ports).map(|port| {
        entry(
            "Input",
            &port,
            flow_id(namespace, &format!("inputs/{port}")),
        )
    });
    let io: Vec<Value> = outputs.chain(inputs).collect();
    let mut values = json!({"mfdk": {"io": io}});
    let modes = Mode::offered(descriptor);
    if modes == [Mode::Lockstep] {
        values["replicaCount"] = json!(mode.engines(descriptor));
    }
    if modes.len() > 1 && modes.contains(&Mode::Singleton) {
        values["redundancy"]["enabled"] = json!(mode != Mode::Singleton);
    }
    if modes.contains(&Mode::Lockstep) && modes.contains(&Mode::TwoPlusWitness) {
        values["redundancy"]["witness"] = json!(mode == Mode::TwoPlusWitness);
    }
    if function {
        values["rt"] = json!({"mode": "none"});
        values["mxl"] = json!({"volume":{"hostPath":{"path":DOMAIN,"type":"Directory"}}});
    } else {
        values["mxl"] = json!({"volume":{"emptyDir":{"medium":"Memory","sizeLimit":"64Mi"}}});
    }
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

    /// The handle: every StatefulSet of the release has its ready minimum.
    /// `Err` names the first set that has not.
    pub fn handle(&self, cluster: &Cluster) -> Result<Result<(), String>, Infra> {
        let sets = self.sets(cluster)?;
        if sets.is_empty() {
            return Ok(Err("the release has no StatefulSet".into()));
        }
        Ok(sets.iter().try_for_each(ready))
    }
}

/// Whether the StatefulSet `set` has the ready pods its annotation asks
/// for, as the expression of `chart/readiness.json` does; else why not.
fn ready(set: &Value) -> Result<(), String> {
    let name = set["metadata"]["name"].as_str().unwrap_or("?");
    let min = &set["metadata"]["annotations"]["mfdk.qvest-digital.com/ready-min"];
    let min: u64 = min
        .as_str()
        .and_then(|m| m.parse().ok())
        .ok_or_else(|| format!("{name}: ready-min is {min}"))?;
    let n = set["status"]["readyReplicas"].as_u64().unwrap_or(0);
    if n < min {
        return Err(format!("{name}: {n} of {min} pods are ready"));
    }
    Ok(())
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
    fn an_instance_writes_its_modes_keys_and_an_id_per_output() {
        let d = descriptor();
        let modes = Mode::offered(&d);
        assert_eq!(
            modes,
            [Mode::Singleton, Mode::Lockstep, Mode::TwoPlusWitness]
        );
        let v = values(&d, Mode::TwoPlusWitness, "red-009-2w", false);
        assert_eq!(v["redundancy"], json!({"enabled": true, "witness": true}));
        let io = v["mfdk"]["io"].as_array().unwrap();
        assert_eq!(io.len(), 1);
        assert_eq!(io[0]["port"], "timecode");
        assert_eq!(io[0]["id"], flow_id("red-009-2w", "timecode"));
        let single = values(&d, Mode::Singleton, "red-009-1", false);
        assert_eq!(
            single["redundancy"],
            json!({"enabled": false, "witness": false})
        );
        // An engine with IS-04 on refuses to start without a seed.
        let seeded =
            |d: &Value| values(d, Mode::Singleton, "ns", true)["nmos"]["clusterSeed"].clone();
        let mut on = d.clone();
        on["nmos"]["is04"] = json!(true);
        assert_eq!(seeded(&on), "kind");
        on["nmos"]["is04"] = json!(false);
        assert_eq!(seeded(&on), Value::Null);
    }

    // An engine refuses an input io.json does not configure, and an input
    // may bear an output's name, whose flow it must not read.
    #[test]
    fn an_instance_configures_each_input_on_a_flow_of_its_own() {
        let mut d = descriptor();
        d["components"][0]["inputs"] = json!([
            {"name": "timecode"},
            {"name": "mic", "namePattern": "^mic-[0-9]{2}$", "cardinality": {"min": 2, "max": 4}},
            {"name": "aux", "namePattern": "^aux-[0-9]{2}$", "cardinality": {"min": 0, "max": 4}},
        ]);
        let v = values(&d, Mode::Singleton, "ns", true);
        let io = v["mfdk"]["io"].as_array().unwrap();
        let ports: Vec<_> = io.iter().map(|e| (&e["direction"], &e["port"])).collect();
        assert_eq!(
            json!(ports),
            json!([
                ["Output", "timecode"],
                ["Input", "timecode"],
                ["Input", "mic-00"],
                ["Input", "mic-01"]
            ])
        );
        let ids: std::collections::BTreeSet<_> =
            io.iter().map(|e| e["id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), io.len(), "a flow configured twice");
    }

    #[test]
    fn a_set_is_ready_with_its_minimum_of_ready_pods() {
        let set = |status: Value, min: Value| {
            let annotations = json!({"mfdk.qvest-digital.com/ready-min": min});
            ready(&json!({"metadata": {"annotations": annotations}, "status": status})).is_ok()
        };
        assert!(set(json!({"readyReplicas": 2}), json!("2")));
        assert!(!set(json!({"readyReplicas": 1}), json!("2")));
        assert!(!set(json!({}), json!("1")), "no pod was ready yet");
        assert!(set(json!({}), json!("0")));
        assert!(!set(json!({"readyReplicas": 2}), Value::Null));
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
