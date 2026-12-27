//! `mfdk-kind`: brings up the checkout's scratch kind cluster, runs the
//! kind cases, writes `report.json` and evidence under `--out`, and takes
//! the cluster down. Exits 0 when every case passes, 1 on a failure, 2 on
//! an infrastructure error.
//!
//! ```text
//! mfdk-kind --descriptor FILE --library DIR --node-image REF
//!     [--image REF] [--load REF]... [--crd FILE]... [--case ID]...
//!     [--function] [--checkout DIR] [--out DIR]
//! ```
//!
//! `--image` is the function's image, `--load` each image copied onto
//! the nodes, `--crd` each CustomResourceDefinition the chart's objects
//! need. `--function` selects applicable cases instead of the full suite.

use std::path::PathBuf;

use mfdk_kind::cases::{self, Run};
use mfdk_kind::cluster::{self, Cluster, Infra};
use mfdk_kind::release;
use mfdk_kind::report::{self, Outcome};
use serde_json::Value;

use mfdk_kind::selection::CASES;

// renovate: datasource=docker depName=ghcr.io/qvest-digital/mxl-k8s/charts/mxl-k8s versioning=semver
const DOMAIN_VERSION: &str = "1.1.0-rc.68";

/// A case that installs the function.
type Case = fn(&Run) -> Outcome;

/// The cases that install the function, in the order they run.
const INSTALLED: [(&str, Case); 9] = [
    ("MFDK-RED-009", cases::red_009),
    ("MFDK-CFG-004", cases::cfg_004),
    ("MFDK-RED-001", cases::red_001),
    ("MFDK-RED-007", cases::red_007),
    ("MFDK-CFG-003", cases::cfg_003),
    ("MFDK-CFG-005", cases::cfg_005),
    ("MFDK-NMS-001", cases::nms_001),
    ("MFDK-NMS-002", cases::nms_002),
    ("MFDK-RED-002", cases::red_002),
];

#[derive(Default)]
struct Args {
    function: bool,
    descriptor: Option<PathBuf>,
    library: Option<PathBuf>,
    node_image: Option<String>,
    image: Option<String>,
    load: Vec<String>,
    crd: Vec<String>,
    cases: Vec<String>,
    checkout: Option<PathBuf>,
    out: Option<PathBuf>,
}

fn args() -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        if flag == "--function" {
            a.function = true;
            continue;
        }
        let value = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--descriptor" => a.descriptor = Some(value.into()),
            "--library" => a.library = Some(value.into()),
            "--node-image" => a.node_image = Some(value),
            "--image" => a.image = Some(value),
            "--load" => a.load.push(value),
            "--crd" => a.crd.push(value),
            "--case" if CASES.contains(&value.as_str()) => a.cases.push(value),
            "--case" => return Err(format!("no case {value}; the cases are {CASES:?}")),
            "--checkout" => a.checkout = Some(value.into()),
            "--out" => a.out = Some(value.into()),
            _ => return Err(format!("unknown flag {flag}")),
        }
    }
    if a.function && !a.cases.is_empty() {
        return Err("--function selects its own cases".into());
    }
    if a.cases.is_empty() {
        a.cases = CASES.map(String::from).to_vec();
    }
    Ok(a)
}

fn main() {
    let mut a = match args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("mfdk-kind: {e}");
            std::process::exit(2);
        }
    };
    let checkout = a.checkout.clone().unwrap_or_else(|| ".".into());
    let out = a
        .out
        .clone()
        .unwrap_or_else(|| checkout.join("target/mfdk/kind"));
    let outcomes = match prepare(&a, &checkout) {
        Ok((name, descriptor, bytes)) => {
            if a.function {
                a.cases.retain(|id| cases::eligible(&descriptor, id));
            }
            run(&a, &name, &descriptor, &bytes, &out)
        }
        Err(e) => a.cases.iter().map(|c| Outcome::error(id(c), &e)).collect(),
    };
    for o in &outcomes {
        println!("{} {:?} {}", o.id, o.status, o.reason);
    }
    match report::write(&outcomes, &out) {
        Ok(file) => println!("report: {}", file.display()),
        Err(e) => {
            eprintln!("mfdk-kind: {}: {e}", out.display());
            std::process::exit(2);
        }
    }
    std::process::exit(report::exit_code(&outcomes));
}

fn id(case: &str) -> &'static str {
    CASES
        .into_iter()
        .find(|c| *c == case)
        .expect("a known case")
}

/// The cluster name and the descriptor, parsed and as bytes.
fn prepare(a: &Args, checkout: &std::path::Path) -> Result<(String, Value, Vec<u8>), Infra> {
    let file = a
        .descriptor
        .as_ref()
        .ok_or_else(|| Infra("--descriptor is required".into()))?;
    let bytes = std::fs::read(file).map_err(|e| Infra(format!("{}: {e}", file.display())))?;
    let descriptor =
        serde_json::from_slice(&bytes).map_err(|e| Infra(format!("{}: {e}", file.display())))?;
    if release::Mode::offered(&descriptor).is_empty() {
        return Err(Infra("descriptor offers no mode".into()));
    }
    Ok((cluster::name(checkout)?, descriptor, bytes))
}

fn run(
    a: &Args,
    name: &str,
    descriptor: &Value,
    bytes: &[u8],
    out: &std::path::Path,
) -> Vec<Outcome> {
    let wanted = |c: &str| a.cases.iter().any(|w| w == c);
    let all_error = |e: &Infra| {
        a.cases
            .iter()
            .map(|c| Outcome::error(id(c), e))
            .collect::<Vec<_>>()
    };
    let Some(node_image) = &a.node_image else {
        return all_error(&Infra("--node-image is required".into()));
    };
    let workers = cluster::voters(descriptor);
    let config = cluster::config(name, workers);
    let cluster = match Cluster::up(name, &config, node_image, &out.join("cluster")) {
        Ok(c) => c,
        Err(e) => return all_error(&e),
    };
    let charts = INSTALLED
        .iter()
        .any(|(c, _)| wanted(c))
        .then(|| setup(a, &cluster, bytes, out));
    let mut outcomes = Vec::new();
    let ctx = |chart, other| Run {
        cluster: &cluster,
        descriptor,
        chart,
        other,
        out,
        workers,
        function: a.function,
    };
    if wanted("MFDK-KND-001") {
        let none = std::path::Path::new("");
        outcomes.push(cases::knd_001(&ctx(none, none)));
    }
    if let Some(charts) = &charts {
        for (id, case) in INSTALLED.iter().filter(|(c, _)| wanted(c)) {
            outcomes.push(match charts {
                Ok((chart, other)) => case(&ctx(chart, other)),
                Err(e) => Outcome::error(id, e),
            });
        }
    }
    // Teardown is MFDK-KND-001's to check; it fails no other case.
    match cluster.down() {
        Ok(()) => outcomes.iter_mut().for_each(|o| cases::torn_down(o, name)),
        Err(e) => {
            eprintln!("mfdk-kind: {e}");
            let node_check = |o: &&mut Outcome| o.id == "MFDK-KND-001";
            for o in outcomes.iter_mut().filter(node_check) {
                let evidence = std::mem::take(&mut o.evidence);
                *o = Outcome::error(o.id, &e);
                o.evidence = evidence;
            }
        }
    }
    outcomes
}

/// Loads the images, applies the CRDs and writes the function's chart,
/// and its chart from another build's descriptor.
fn setup(
    a: &Args,
    cluster: &Cluster,
    bytes: &[u8],
    out: &std::path::Path,
) -> Result<(PathBuf, PathBuf), Infra> {
    let image = a
        .image
        .as_ref()
        .ok_or_else(|| Infra("--image is required".into()))?;
    let library = a
        .library
        .as_ref()
        .ok_or_else(|| Infra("--library is required".into()))?;
    for image in &a.load {
        cluster.load(image)?;
    }
    if a.function {
        cluster.helm(&[
            "install",
            "mxl",
            "oci://ghcr.io/qvest-digital/mxl-k8s/charts/mxl-k8s",
            "--version",
            DOMAIN_VERSION,
            "--namespace",
            "mxl-system",
            "--create-namespace",
            "--set",
            "agent.csi.enabled=false",
            "--wait",
        ])?;
    }
    for crd in &a.crd {
        cluster.kubectl(&["apply", "--server-side", "-f", crd])?;
    }
    let other = cases::other_build(bytes)
        .ok_or_else(|| Infra("the descriptor has no description to change".into()))?;
    Ok((
        release::chart(bytes, image, library, &out.join("work"))?,
        release::chart(&other, image, library, &out.join("work/other"))?,
    ))
}
