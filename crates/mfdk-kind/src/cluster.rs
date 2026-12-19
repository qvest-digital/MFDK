//! The scratch kind cluster of a checkout: its name, the config a
//! descriptor needs, and the commands that bring it up, reach it and take
//! it down. Every command runs against the cluster's own kubeconfig, so
//! the user's is never touched.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// A failure outside the function under test: a tool missing or failing,
/// a cluster that does not come up. A case reports it as `error`, never
/// as `fail`.
#[derive(Debug, Clone, PartialEq)]
pub struct Infra(pub String);

impl fmt::Display for Infra {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Infra {}

/// Runs `program` with `args`, and returns its stdout once it exits 0.
pub fn run(program: &str, args: &[&str]) -> Result<String, Infra> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Infra(format!("{program}: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(Infra(format!(
            "{program} {}: {}: {}",
            args.join(" "),
            out.status,
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The cluster name of a checkout, from a hash of its canonical path: two
/// checkouts never share a cluster, and a rerun in one finds the leftover
/// of an interrupted run under the same name.
pub fn name(checkout: &Path) -> Result<String, Infra> {
    let path = checkout
        .canonicalize()
        .map_err(|e| Infra(format!("{}: {e}", checkout.display())))?;
    let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
    let hex: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("mfdk-{hex}"))
}

/// The voters of the largest set a descriptor's first component offers:
/// its default replica count at N, three at 2 + W, one for a singleton.
pub fn voters(descriptor: &Value) -> usize {
    let c = &descriptor["components"][0];
    let modes = c["profile"]["values"].as_array();
    let lockstep = modes.is_some_and(|m| m.iter().any(|v| v == "lockstep"));
    let n = if lockstep {
        c["replicas"]["default"].as_u64().unwrap_or(1) as usize
    } else {
        1
    };
    let w = if c["profile"]["witness"] == true {
        3
    } else {
        1
    };
    n.max(w)
}

/// The kind config: a control plane and a worker per voter, since the
/// chart places the voters of a set on distinct nodes.
pub fn config(name: &str, workers: usize) -> String {
    let mut out = format!(
        "kind: Cluster\napiVersion: kind.x-k8s.io/v1alpha4\nname: {name}\nnodes:\n  - role: control-plane\n"
    );
    for _ in 0..workers {
        out += "  - role: worker\n";
    }
    out
}

/// A kind cluster this run brought up. Dropped without [`Cluster::down`],
/// on a panic, an early return or a failed bring-up, it is deleted all
/// the same; the evidence already written stays. Its kubeconfig, which
/// holds a client key, is kept out of the evidence directory and removed
/// on drop.
pub struct Cluster {
    pub name: String,
    kubeconfig: PathBuf,
    down: bool,
}

impl Drop for Cluster {
    fn drop(&mut self) {
        if !self.down {
            let _ = run("kind", &["delete", "cluster", "--name", &self.name]);
        }
        let _ = std::fs::remove_file(&self.kubeconfig);
    }
}

impl Cluster {
    /// Brings `name` up from `config` on `node_image`, deleting a leftover
    /// of the same name first. Its config goes to `dir`, its kubeconfig to
    /// the temporary directory.
    pub fn up(name: &str, config: &str, node_image: &str, dir: &Path) -> Result<Cluster, Infra> {
        if exists(name)? {
            run("kind", &["delete", "cluster", "--name", name])?;
        }
        std::fs::create_dir_all(dir).map_err(|e| Infra(format!("{}: {e}", dir.display())))?;
        let file = dir.join("kind.yaml");
        std::fs::write(&file, config).map_err(|e| Infra(format!("{}: {e}", file.display())))?;
        let cluster = Cluster {
            name: name.to_owned(),
            kubeconfig: std::env::temp_dir().join(format!("{name}.kubeconfig")),
            down: false,
        };
        run(
            "kind",
            &[
                "create",
                "cluster",
                "--name",
                name,
                "--image",
                node_image,
                "--config",
                &file.to_string_lossy(),
                "--kubeconfig",
                &cluster.kubeconfig.to_string_lossy(),
                "--wait",
                "180s",
            ],
        )?;
        Ok(cluster)
    }

    /// Copies a local image onto every node.
    pub fn load(&self, image: &str) -> Result<(), Infra> {
        run(
            "kind",
            &["load", "docker-image", "--name", &self.name, image],
        )
        .map(drop)
    }

    /// Runs kubectl against the cluster.
    pub fn kubectl(&self, args: &[&str]) -> Result<String, Infra> {
        let kubeconfig = self.kubeconfig.to_string_lossy();
        run("kubectl", &[&["--kubeconfig", &kubeconfig], args].concat())
    }

    /// Runs helm against the cluster.
    pub fn helm(&self, args: &[&str]) -> Result<String, Infra> {
        let kubeconfig = self.kubeconfig.to_string_lossy();
        run("helm", &[&["--kubeconfig", &kubeconfig], args].concat())
    }

    /// The JSON kubectl prints for `args`, `-o json` appended.
    pub fn get(&self, args: &[&str]) -> Result<Value, Infra> {
        let out = self.kubectl(&[args, &["-o", "json"]].concat())?;
        serde_json::from_str(&out).map_err(|e| Infra(format!("kubectl {}: {e}", args.join(" "))))
    }

    /// Deletes the cluster, in up to three attempts 20 s apart: on a
    /// loaded host the container runtime can miss a kill for a while.
    pub fn down(mut self) -> Result<(), Infra> {
        self.down = true;
        let delete = || run("kind", &["delete", "cluster", "--name", &self.name]).map(drop);
        let mut tried = delete();
        for _ in 0..2 {
            if tried.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(20));
            tried = delete();
        }
        tried
    }
}

/// Whether kind has a cluster called `name`.
pub fn exists(name: &str) -> Result<bool, Infra> {
    Ok(run("kind", &["get", "clusters"])?
        .lines()
        .any(|l| l == name))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_checkout_has_one_name_and_another_checkout_another() {
        let a = std::env::temp_dir();
        let same = a.join(".");
        assert_eq!(name(&a).unwrap(), name(&same).unwrap());
        assert_eq!(name(&a).unwrap().len(), "mfdk-".len() + 8);
        let b = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert_ne!(name(&a).unwrap(), name(b).unwrap());
        assert!(name(Path::new("/no/such/checkout")).is_err());
    }

    #[test]
    fn a_profile_needs_a_node_per_voter_of_its_largest_set() {
        let d = |values: Value, witness: bool, n: u64| json!({"components": [{"profile": {"values": values, "witness": witness}, "replicas": {"default": n}}]});
        assert_eq!(voters(&d(json!(["singleton"]), false, 1)), 1);
        assert_eq!(voters(&d(json!(["singleton", "lockstep"]), false, 5)), 5);
        assert_eq!(voters(&d(json!(["singleton"]), true, 1)), 3);
        assert_eq!(voters(&d(json!(["singleton", "lockstep"]), true, 3)), 3);
        let c = config("mfdk-0011aabb", 3);
        assert_eq!(c.matches("role: worker").count(), 3);
        assert!(c.contains("name: mfdk-0011aabb\n"));
    }
}
