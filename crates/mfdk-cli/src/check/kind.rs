//! The kind step: the function's image built by its Dockerfile, a kind
//! cluster with a worker per voter and mxl-k8s on it, the library and
//! function charts served by a registry on the loopback, and the kind
//! runner's KND-001 against them, with a cold install of the function
//! on the node's MXL domain as its function part.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use mfdk_golden::Platform;
use mfdk_kind::cases::{self, Run};
use mfdk_kind::cluster::{self, Cluster, Infra, run};
use mfdk_kind::release::Mode;
use mfdk_kind::report;
use serde_json::{Value, json};

use super::{Options, Outcome, Report, Status, Step};
use crate::bless::Function;

/// The kind node image, as the kind runner's CI job pins it.
// renovate: datasource=docker depName=kindest/node
const NODE_IMAGE: &str =
    "kindest/node:v1.37.0@sha256:a1ed56cfb0e7b93589bdf97c8cd566405a265939e3620fc4f5de89adff580ae5";
/// The registry that serves the charts.
// renovate: datasource=docker depName=registry
const REGISTRY: &str =
    "registry:3.0.0@sha256:6c5666b861f3505b116bb9aa9b25175e71210414bd010d92035ff64018f9457e";
const MXL_K8S: &str = "oci://ghcr.io/qvest-digital/mxl-k8s/charts/mxl-k8s";
// renovate: datasource=docker depName=ghcr.io/qvest-digital/mxl-k8s/charts/mxl-k8s versioning=semver
const MXL_K8S_VERSION: &str = "1.1.0-rc.69";
const TOOLS: [&str; 4] = ["docker", "kind", "helm", "kubectl"];
const KND_001: &str = "MFDK-KND-001";
const SOFT_RT: &str = "hard-rt ran as soft-rt (rt.mode none)";
/// The domain directory mxl-k8s's agent and gateway keep on each node.
const DOMAIN: &str = "/run/mxl/domain";

/// The library chart this mfdk renders function charts for.
const LIBRARY: [(&str, &str); 6] = [
    (
        "Chart.yaml",
        include_str!("../../../../chart/mfdk-chart/Chart.yaml"),
    ),
    (
        "templates/_function.tpl",
        include_str!("../../../../chart/mfdk-chart/templates/_function.tpl"),
    ),
    (
        "templates/_gate.tpl",
        include_str!("../../../../chart/mfdk-chart/templates/_gate.tpl"),
    ),
    (
        "templates/_helpers.tpl",
        include_str!("../../../../chart/mfdk-chart/templates/_helpers.tpl"),
    ),
    (
        "templates/_optional.tpl",
        include_str!("../../../../chart/mfdk-chart/templates/_optional.tpl"),
    ),
    (
        "templates/_pod.tpl",
        include_str!("../../../../chart/mfdk-chart/templates/_pod.tpl"),
    ),
];

/// Runs the kind cases on the host's arch, with `--kind` or `--require
/// kind`; the other arch's are its CI cell's.
pub(super) fn step(
    function: &Function,
    triples: &[&str],
    options: &Options,
    built: bool,
    report: &mut Report,
) {
    let host = Platform::host().triple;
    let skip = |reason: &str, observed: &str| {
        Outcome::new(Step::Kind, None, Status::Skip, reason).saw("", observed)
    };
    if !options.kind && !options.require.contains(&Step::Kind) {
        let how = "mfdk check --kind runs it: a kind cluster with mxl-k8s, \
                   and a cold install of the function in the first mode it offers";
        report.push(skip("opt_in", how));
        return;
    }
    for triple in triples.iter().filter(|t| **t != host) {
        report.push(Outcome::new(Step::Kind, Some(KND_001), Status::Skip, "ci").on(triple));
    }
    if !built {
        report.push(skip("build", &format!("{host} did not build")).on(host));
        return;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    if let Some(why) = missing_tool(&path) {
        report.push(skip("no_tool", &why).on(host));
        return;
    }
    match suite(function, options) {
        Ok(outcomes) => outcomes
            .into_iter()
            .for_each(|o| report.push(outcome(o).on(host))),
        Err(Infra(e)) => report.push(
            Outcome::new(Step::Kind, None, Status::Error, &e)
                .saw("", &e)
                .on(host),
        ),
    }
}

/// The first tool of [`TOOLS`] that no directory of `path` holds.
fn missing_tool(path: &std::ffi::OsStr) -> Option<String> {
    TOOLS
        .into_iter()
        .find(|tool| !std::env::split_paths(path).any(|dir| dir.join(tool).is_file()))
        .map(|tool| format!("no {tool} on PATH; the kind step runs {}", TOOLS.join(", ")))
}

/// The build arguments the flags set, and where the image's BUILDER and
/// RUNTIME come from: a flag, else the default of the Dockerfile's `ARG`,
/// which Docker pulls when it is absent.
fn bases(dockerfile: &str, options: &Options) -> (Vec<String>, String) {
    let mut args = Vec::new();
    let mut from = Vec::new();
    for (arg, flag, given) in [
        ("BUILDER", "--builder", &options.builder),
        ("RUNTIME", "--runtime", &options.runtime),
    ] {
        if let Some(image) = given {
            args.extend(["--build-arg".to_owned(), format!("{arg}={image}")]);
            from.push(format!("{arg} {image} from {flag}"));
            continue;
        }
        let prefix = format!("ARG {arg}=");
        from.push(
            match dockerfile
                .lines()
                .find_map(|line| line.trim().strip_prefix(&prefix))
            {
                Some(image) => format!("{arg} {} from the Dockerfile", image.trim()),
                None => format!("{arg} with no default in the Dockerfile"),
            },
        );
    }
    (args, from.join(", "))
}

fn outcome(o: report::Outcome) -> Outcome {
    let status = match o.status {
        report::Status::Pass => Status::Pass,
        report::Status::Fail => Status::Fail,
        report::Status::Skip => Status::Skip,
        report::Status::Error => Status::Error,
    };
    let mut out =
        Outcome::new(Step::Kind, Some(o.id), status, &o.reason).saw(&o.expected, &o.observed);
    out.evidence = o.evidence;
    out
}

fn io(path: &Path) -> impl Fn(std::io::Error) -> Infra + '_ {
    move |e| Infra(format!("{}: {e}", path.display()))
}

fn suite(function: &Function, options: &Options) -> Result<Vec<report::Outcome>, Infra> {
    let out = function.target.join("mfdk/check/kind");
    fs::create_dir_all(&out).map_err(io(&out))?;
    // Held until the run ends: under it, a cluster or registry of this
    // checkout's name is an interrupted run's, never a running one's.
    let path = out.join("lock");
    let lock = File::create(&path).map_err(io(&path))?;
    lock.try_lock().map_err(|_| {
        Infra(format!(
            "{}: another mfdk check runs kind here",
            path.display()
        ))
    })?;
    let name = cluster::name(&function.root)?;
    let path = function.dir.join("mfdk.descriptor.json");
    let bytes = fs::read(&path).map_err(io(&path))?;
    let descriptor: Value =
        serde_json::from_slice(&bytes).map_err(|e| Infra(format!("{}: {e}", path.display())))?;

    let path = function.root.join("Dockerfile");
    let (args, from) = bases(&fs::read_to_string(&path).map_err(io(&path))?, options);
    let image = format!("{name}/{}:check", function.package);
    let root = function.root.to_string_lossy();
    let build = ["buildx", "build", "--builder", "default", "--load"];
    let tag = ["--tag", &image, &root];
    let build: Vec<&str> = build
        .into_iter()
        .chain(args.iter().map(String::as_str))
        .chain(tag)
        .collect();
    run("docker", &build).map_err(|Infra(e)| Infra(format!("{e}; {from}")))?;
    let workers = cluster::voters(&descriptor);
    let cluster = Cluster::up(
        &name,
        &cluster::config(&name, workers),
        NODE_IMAGE,
        &out.join("cluster"),
    )?;
    cluster.load(&image)?;
    let registry = Registry::start(&format!("{name}-registry"))?;
    cluster.helm(&[
        "install",
        "mxl-k8s",
        MXL_K8S,
        "--version",
        MXL_K8S_VERSION,
        "--namespace",
        "mxl-system",
        "--create-namespace",
        "--wait",
        "--timeout",
        "300s",
    ])?;
    let chart = charts(&bytes, &image, &registry, &out.join("work"))?;
    let booking = booking(&descriptor);
    let ctx = |chart| Run {
        cluster: &cluster,
        descriptor: &descriptor,
        chart,
        out: &out,
        workers,
        booking: &booking,
    };
    let mut o = cases::knd_001(&ctx(Path::new("")));
    if o.status == report::Status::Pass {
        cold(&mut o, &ctx(&chart), &descriptor)?;
        if booking["rt"]["mode"] == "none" {
            note(&mut o, SOFT_RT);
        }
    }
    drop(registry);
    match cluster.down() {
        Ok(()) => cases::torn_down(&mut o, &name),
        Err(e) => o = report::Outcome::error(KND_001, &e),
    }
    append(&mut o.observed, &from);
    Ok(vec![o])
}

/// KND-001's function part: a cold install of the function in the first
/// mode it offers turns its handle ready.
fn cold(o: &mut report::Outcome, run: &Run, descriptor: &Value) -> Result<(), Infra> {
    let Some(mode) = Mode::offered(descriptor).into_iter().next() else {
        let why = "the descriptor offers no mode";
        *o = report::Outcome::fail(KND_001, "a mode to install the function in", why);
        return Ok(());
    };
    let namespace = format!("fn-{}", mode.name());
    let expected = format!(
        "{}; the function, installed from the registry in mode {} on the node's MXL \
         domain by host path {DOMAIN}, turns its handle ready",
        o.expected,
        mode.name()
    );
    match cases::install_ready(run, mode, &namespace)? {
        Ok(_) => *o = report::Outcome::pass(KND_001, expected),
        Err(why) => {
            *o = report::Outcome::fail(KND_001, expected, why);
            o.evidence = report::evidence(run.cluster, &namespace, &run.out.join(KND_001));
        }
    }
    Ok(())
}

/// Adds `what` to a pass's reason, or to what anything else observed.
fn note(o: &mut report::Outcome, what: &str) {
    let pass = o.status == report::Status::Pass;
    append(if pass { &mut o.reason } else { &mut o.observed }, what);
}

fn append(field: &mut String, what: &str) {
    if !field.is_empty() {
        field.push_str("; ");
    }
    field.push_str(what);
}

/// The values every booking sets on this cluster: the node's domain,
/// which mxl-k8s's agent and gateway share, by host path, and no hard-rt
/// capabilities, which a kind node does not grant.
fn booking(descriptor: &Value) -> Value {
    let hard_rt = descriptor["components"][0]["domains"]
        .as_object()
        .is_some_and(|d| d.values().any(|v| v["execution"] == "hard-rt"));
    let mut booking =
        json!({"mxl": {"volume": {"hostPath": {"path": DOMAIN, "type": "Directory"}}}});
    if hard_rt {
        booking["rt"] = json!({"mode": "none"});
    }
    booking
}

/// A registry container this run started, removed when dropped.
struct Registry {
    name: String,
    port: u16,
}

impl Registry {
    fn start(name: &str) -> Result<Registry, Infra> {
        // Under the lock, a container of this name is an interrupted run's.
        if run("docker", &["container", "inspect", name]).is_ok() {
            run("docker", &["rm", "--force", name])?;
        }
        run(
            "docker",
            &[
                "run",
                "--detach",
                "--name",
                name,
                "--publish",
                "127.0.0.1::5000",
                REGISTRY,
            ],
        )?;
        let mut registry = Registry {
            name: name.into(),
            port: 0,
        };
        let mapped = run("docker", &["port", name, "5000/tcp"])?;
        registry.port = mapped
            .lines()
            .next()
            .and_then(|line| line.rsplit(':').next())
            .and_then(|port| port.trim().parse().ok())
            .ok_or_else(|| Infra(format!("docker port {name}: {mapped}")))?;
        let start = Instant::now();
        while !answers(registry.port) {
            if start.elapsed() > Duration::from_secs(30) {
                return Err(Infra(format!(
                    "{name} does not answer on 127.0.0.1:{}",
                    registry.port
                )));
            }
            thread::sleep(Duration::from_millis(200));
        }
        Ok(registry)
    }

    fn repository(&self) -> String {
        format!("oci://127.0.0.1:{}/charts", self.port)
    }
}

/// Whether a registry on `port` answers its API's base route with 200:
/// the published port accepts connections before the registry listens.
/// The reply's version is the request's, 1.0.
fn answers(port: u16) -> bool {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let mut reply = [0u8; 12];
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .is_ok()
        && stream.write_all(b"GET /v2/ HTTP/1.0\r\n\r\n").is_ok()
        && stream.read_exact(&mut reply).is_ok()
        && reply.starts_with(b"HTTP/1.")
        && reply[8..] == *b" 200"
}

impl Drop for Registry {
    fn drop(&mut self) {
        if let Err(e) = run("docker", &["rm", "--force", &self.name]) {
            eprintln!("mfdk check: {e}");
        }
    }
}

/// The function chart as the registry serves it: the library chart is
/// pushed and pulled into the rendered chart, which is pushed and pulled
/// back for the install.
fn charts(
    descriptor: &[u8],
    image: &str,
    registry: &Registry,
    dir: &Path,
) -> Result<PathBuf, Infra> {
    if dir.exists() {
        fs::remove_dir_all(dir).map_err(io(dir))?;
    }
    let repository = registry.repository();
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let write = |at: &Path, files: &mut dyn Iterator<Item = (&str, &str)>| {
        for (file, text) in files {
            let path = at.join(file);
            fs::create_dir_all(path.parent().expect("a file in a chart")).map_err(io(&path))?;
            fs::write(&path, text).map_err(io(&path))?;
        }
        Ok::<(), Infra>(())
    };
    // The one archive helm writes into an empty `into`.
    let archive = |into: &Path| -> Result<PathBuf, Infra> {
        let mut found = fs::read_dir(into)
            .map_err(io(into))?
            .filter_map(|e| e.ok().map(|e| e.path()));
        found
            .next()
            .ok_or_else(|| Infra(format!("{}: no chart archive", into.display())))
    };
    let push = |chart: &Path, version: &str, into: &Path| -> Result<PathBuf, Infra> {
        run(
            "helm",
            &[
                "package",
                &s(chart),
                "--version",
                version,
                "--destination",
                &s(into),
            ],
        )?;
        let tgz = archive(into)?;
        run("helm", &["push", &s(&tgz), &repository, "--plain-http"])?;
        Ok(tgz)
    };
    let pull = |name: &str, version: &str, into: &Path| {
        let reference = format!("{repository}/{name}");
        run(
            "helm",
            &[
                "pull",
                &reference,
                "--version",
                version,
                "--plain-http",
                "--destination",
                &s(into),
            ],
        )
    };

    let library = dir.join("library/mfdk-chart");
    write(&library, &mut LIBRARY.into_iter())?;
    push(&library, mfdk_chart::CONTRACT, &dir.join("pushed/library"))?;

    let options = mfdk_chart::Options {
        version: "0.0.0".into(),
        image: image.into(),
    };
    let rendered = mfdk_chart::render(descriptor, &options).map_err(|e| Infra(e.to_string()))?;
    let chart = dir.join("chart");
    write(
        &chart,
        &mut rendered.files.iter().map(|(f, t)| (*f, t.as_str())),
    )?;
    let charts = chart.join("charts");
    fs::create_dir_all(&charts).map_err(io(&charts))?;
    pull(mfdk_chart::LIBRARY, mfdk_chart::CONTRACT, &charts)?;
    let tgz = push(&chart, "0.0.0", &dir.join("pushed/function"))?;
    let stem = tgz
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = stem.strip_suffix("-0.0.0.tgz").unwrap_or(&stem);
    let pulled = dir.join("pulled");
    fs::create_dir_all(&pulled).map_err(io(&pulled))?;
    pull(name, "0.0.0", &pulled)?;
    archive(&pulled)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every file of the library chart is embedded: a template left out
    // would install a chart that fails to render.
    #[test]
    fn the_embedded_library_is_the_whole_library_chart() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../chart/mfdk-chart");
        let mut files = Vec::new();
        let mut stack = vec![dir.clone()];
        while let Some(at) = stack.pop() {
            for entry in fs::read_dir(&at).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    files.push(
                        path.strip_prefix(&dir)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
        }
        files.sort();
        let embedded: Vec<&str> = LIBRARY.iter().map(|(f, _)| *f).collect();
        assert_eq!(files, embedded);
        for (file, text) in LIBRARY {
            assert_eq!(fs::read_to_string(dir.join(file)).unwrap(), text, "{file}");
        }
    }

    // A flag sets its base as a build argument; a base no flag names is
    // the Dockerfile's, built as it stands, and the observed text says
    // which is which.
    #[test]
    fn a_base_comes_from_its_flag_else_from_the_dockerfile() {
        let dockerfile = "# syntax\nARG BUILDER=ghcr.io/o/mfdk-builder:abc\n  ARG RUNTIME=ghcr.io/o/mfdk-runtime:abc \nFROM ${BUILDER}\n";
        let options = |args: &[&str]| {
            Options::parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>()).unwrap()
        };
        let (args, from) = bases(dockerfile, &options(&["--runtime", "mfdk-runtime:ci"]));
        assert_eq!(args, ["--build-arg", "RUNTIME=mfdk-runtime:ci"]);
        assert_eq!(
            from,
            "BUILDER ghcr.io/o/mfdk-builder:abc from the Dockerfile, \
             RUNTIME mfdk-runtime:ci from --runtime"
        );
        let (args, from) = bases("FROM ${BUILDER}\n", &options(&[]));
        assert!(args.is_empty());
        assert_eq!(
            from,
            "BUILDER with no default in the Dockerfile, RUNTIME with no default in the Dockerfile"
        );
    }

    // The skip names the first tool the PATH lacks.
    #[test]
    fn a_missing_tool_is_named() {
        let dir = std::env::temp_dir().join(format!("mfdk-kind-tools-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let none = std::ffi::OsString::new();
        assert!(
            missing_tool(&none)
                .unwrap()
                .starts_with("no docker on PATH")
        );
        for tool in ["docker", "kind", "helm"] {
            fs::write(dir.join(tool), "").unwrap();
        }
        let path = std::env::join_paths([&dir]).unwrap();
        assert!(
            missing_tool(&path)
                .unwrap()
                .starts_with("no kubectl on PATH")
        );
        fs::write(dir.join("kubectl"), "").unwrap();
        assert_eq!(missing_tool(&path), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    // The registry answers an HTTP/1.0 request in HTTP/1.0; any 200
    // counts, anything else does not.
    #[test]
    fn a_registry_answers_with_a_200_of_either_version() {
        let serve = |reply: &'static [u8]| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 21];
                stream.read_exact(&mut request).unwrap();
                stream.write_all(reply).unwrap();
            });
            port
        };
        assert!(answers(serve(b"HTTP/1.0 200 OK\r\n\r\n")));
        assert!(answers(serve(b"HTTP/1.1 200 OK\r\n\r\n")));
        assert!(!answers(serve(b"HTTP/1.0 404 Not Found\r\n\r\n")));
    }

    // A booking takes the node's domain by host path, and a hard-rt
    // descriptor runs with rt.mode none, which a kind node allows.
    #[test]
    fn a_booking_takes_the_nodes_domain_and_drops_hard_rt() {
        let soft = json!({"components": [{"domains": {"d": {"execution": "soft-rt"}}}]});
        let hard = json!({"components": [{"domains": {"d": {"execution": "hard-rt"}}}]});
        let mxl = json!({"volume": {"hostPath": {"path": "/run/mxl/domain", "type": "Directory"}}});
        assert_eq!(booking(&soft), json!({"mxl": mxl}));
        assert_eq!(booking(&hard), json!({"mxl": mxl, "rt": {"mode": "none"}}));
    }

    // A pass carries the note in its reason; anything else in what it
    // observed, after what is there.
    #[test]
    fn a_note_goes_to_a_pass_reason_or_to_what_was_observed() {
        let mut pass = report::Outcome::pass(KND_001, "ready");
        note(&mut pass, SOFT_RT);
        assert_eq!(pass.reason, SOFT_RT);
        let mut fail = report::Outcome::fail(KND_001, "ready", "not ready");
        note(&mut fail, SOFT_RT);
        assert_eq!(fail.observed, format!("not ready; {SOFT_RT}"));
    }
}
