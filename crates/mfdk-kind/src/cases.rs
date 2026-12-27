//! The cases of the kind step.

mod control;
mod roll;
pub use roll::{REFUSED_S, ROLLED_S, key_change, red_002, restarting};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::cluster::{self, Cluster, Infra};
use crate::release::{self, Release};
use crate::report::{self, Outcome, Status};
pub use crate::selection::eligible;
use crate::selection::*;

/// What every case reaches: the cluster, the function's descriptor and
/// chart, and the directory results and evidence go to.
pub struct Run<'a> {
    pub cluster: &'a Cluster,
    pub descriptor: &'a Value,
    pub chart: &'a Path,
    /// The function's chart rendered from another build's descriptor.
    pub other: &'a Path,
    pub out: &'a Path,
    pub workers: usize,
    pub function: bool,
}

/// How long the nodes have to turn Ready, and a cold install its handle.
const READY_WITHIN: Duration = Duration::from_secs(300);

/// How long each engine of a set has to commit a tick.
const ADVANCE_WITHIN: Duration = Duration::from_secs(60);

/// How long a roll stopped at its first pod is watched not to go on.
const HOLD: Duration = Duration::from_secs(30);

/// MFDK-KND-001 up to teardown: every node is Ready within 300 s, and the
/// evidence of an empty namespace is written. [`torn_down`] completes it.
pub fn knd_001(run: &Run) -> Outcome {
    let want = run.workers + 1;
    let start = Instant::now();
    let (ready, items) = loop {
        let nodes = match run.cluster.get(&["get", "nodes"]) {
            Ok(n) => n,
            Err(e) => return Outcome::error(KND_001, &e),
        };
        let items = nodes["items"].as_array().cloned().unwrap_or_default();
        let ready = items.iter().filter(|n| condition(n, "Ready")).count();
        if (ready == want && items.len() == want) || start.elapsed() >= READY_WITHIN {
            break (ready, items);
        }
        thread::sleep(Duration::from_secs(2));
    };
    let expected = format!(
        "{want} nodes Ready, the evidence of an empty namespace written, no cluster after teardown"
    );
    if ready != want || items.len() != want {
        let observed = format!("{ready} of {} nodes Ready", items.len());
        let mut o = Outcome::fail(KND_001, expected, observed);
        let dir = run.out.join(KND_001);
        let file = dir.join("nodes.json");
        let text = serde_json::to_string_pretty(&items).expect("a JSON value");
        if std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(&file, text))
            .is_ok()
        {
            o.evidence.push(file.display().to_string());
        }
        return o;
    }
    let namespace = "mfdk-knd-001";
    if let Err(e) = run.cluster.kubectl(&["create", "namespace", namespace]) {
        return Outcome::error(KND_001, &e);
    }
    let files = report::evidence(run.cluster, namespace, &run.out.join(KND_001));
    let written = |f: &str| files.iter().any(|p| p.ends_with(f));
    let mut o = if written("pods.json") && written("events.json") && !written("missing.txt") {
        Outcome::pass(KND_001, expected)
    } else {
        Outcome::fail(KND_001, expected, format!("evidence written: {files:?}"))
    };
    o.evidence = files;
    o
}

/// Completes MFDK-KND-001 once the cluster called `name` was deleted:
/// kind no longer lists it.
pub fn torn_down(o: &mut Outcome, name: &str) {
    if o.id != KND_001 {
        return;
    }
    match cluster::exists(name) {
        Ok(false) => {}
        Ok(true) => {
            let message = format!("{name} is listed after teardown");
            if o.status == Status::Pass {
                o.status = Status::Fail;
                o.observed = message.clone();
            } else {
                o.observed.push_str(&format!("\n{message}"));
            }
            o.reason = message;
        }
        Err(e) => {
            let evidence = std::mem::take(&mut o.evidence);
            *o = Outcome::error(KND_001, &e);
            o.evidence = evidence;
        }
    }
}

/// MFDK-RED-009: a cold install in each mode the profile offers. The
/// handle turns ready. In a set, one
/// engine StatefulSet runs the mode's N engines, and each output has one
/// MxlFlowRedundancySet naming, slot by slot, the N member flow ids the
/// runtime derives. At 2 + W the witness holds a committed timing.
pub fn red_009(run: &Run) -> Outcome {
    let modes = Mode::offered(run.descriptor);
    let expected = format!(
        "in modes {:?}: the handle ready within {} s, N engines, each output's N member flows the runtime's, the witness's timing committed",
        modes.iter().map(|m| m.name()).collect::<Vec<_>>(),
        READY_WITHIN.as_secs()
    );
    let mut outcome = each(RED_009, &expected, modes, |mode| {
        installed(run, RED_009, &expected, mode, run.chart, |rel| {
            cold(run, mode, rel)
        })
    });
    if run.function && outcome.status == Status::Pass {
        outcome.observed.push_str(&format!(
            "; engine pods mount {} at /run/mxl",
            release::DOMAIN
        ));
    }
    if run.function
        && run.descriptor["components"][0]["domains"]
            .as_object()
            .into_iter()
            .flatten()
            .any(|(_, d)| d["execution"] == "hard-rt")
    {
        outcome.observed.push_str("\nSoft RT only (rt.mode=none), without real-time capabilities or the derived CPU request");
    }
    outcome
}

/// MFDK-RED-001: in each replicated mode the profile offers, an engine
/// pod is deleted. The other engines keep committing, the StatefulSet's
/// replacement turns Ready and commits again. Then the node of an engine
/// is drained, and the release is ready.
pub fn red_001(run: &Run) -> Outcome {
    let modes: Vec<Mode> = Mode::offered(run.descriptor)
        .into_iter()
        .filter(|m| *m != Mode::Singleton)
        .collect();
    let expected = format!(
        "in modes {:?}: with an engine deleted, then the node of one drained, the others keep committing, its replacement commits, the release ready",
        modes.iter().map(|m| m.name()).collect::<Vec<_>>()
    );
    if modes.is_empty() {
        return Outcome::fail(RED_001, expected, "the profile offers no replicated mode");
    }
    each(RED_001, &expected, modes, |mode| {
        installed_with(
            run,
            RED_001,
            &expected,
            (mode, run.chart),
            |v| v["auth"] = json!({"mode":"off"}),
            |rel| {
                let ns = &rel.namespace;
                if let Err(why) = ready(run, rel)? {
                    return Ok(Err(why));
                }
                let (engines, _) = pods(run.cluster, rel)?;
                if let Err(why) = settled(run.cluster, rel, &engines)? {
                    return Ok(Err(why));
                }
                let (victim, uid) = match control::failover(run.cluster, rel, &engines) {
                    Ok(result) => result,
                    Err(e) => return Ok(Err(format!("control stream failover: {e}"))),
                };
                let survivors: Vec<_> = engines.iter().filter(|p| **p != victim).cloned().collect();
                if let Err(why) = advancing(run.cluster, ns, &survivors)? {
                    return Ok(Err(format!("with {victim} deleted: {why}")));
                }
                if let Err(why) = replaced(run.cluster, ns, &victim, &uid)? {
                    return Ok(Err(why));
                }
                if let Err(why) = settled(run.cluster, rel, &engines)? {
                    return Ok(Err(format!("after {victim} came back: {why}")));
                }
                if let Err(why) = drained(run.cluster, rel, &engines)? {
                    return Ok(Err(why));
                }
                ready(run, rel)
            },
        )
    })
}

/// Runs `case` in each of `modes` up to the first it does not pass in. A
/// pass observed what the pass in each mode did.
fn each(
    id: &'static str,
    expected: &str,
    modes: Vec<Mode>,
    case: impl Fn(Mode) -> Outcome,
) -> Outcome {
    let mut passed = Outcome::pass(id, expected);
    for mode in modes {
        let o = case(mode);
        if o.status != Status::Pass {
            return o;
        }
        passed.observed += o.observed.strip_prefix(expected).unwrap_or_default();
    }
    passed
}

/// Drains the node of the first of `engines` as node maintenance does. The
/// others keep committing, and while it is away the disruption budget
/// refuses the eviction of the second. With the node back in service the
/// engine turns Ready and every engine commits.
fn drained(
    cluster: &Cluster,
    rel: &Release,
    engines: &[String],
) -> Result<Result<(), String>, Infra> {
    let ns = &rel.namespace;
    let pod = |name: &str| cluster.get(&["get", "pod", name, "-n", ns]);
    let node = |pod: &Value| {
        pod["spec"]["nodeName"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    let [away, next, ..] = engines else {
        return Ok(Err(format!("{} engines, not a set", engines.len())));
    };
    let leaving = pod(away)?;
    let (at, other) = (node(&leaving), node(&pod(next)?));
    let drain = |node: &str, more: &[&str]| {
        let args = [
            "drain",
            node,
            "--ignore-daemonsets",
            "--delete-emptydir-data",
        ];
        cluster.kubectl(&[&args, more].concat())
    };
    let away_checked = || {
        drain(&at, &["--timeout=120s"])?;
        if let Err(why) = advancing(cluster, ns, &engines[1..])? {
            return Ok(Err(format!("with the node of {away} drained: {why}")));
        }
        // Refused, kubectl asks again until its timeout.
        Ok(match drain(&other, &["--dry-run=server", "--timeout=1s"]) {
            Err(e) if e.0.contains("disruption budget") => Ok(()),
            Err(e) => return Err(e),
            Ok(_) => Err(format!("{next} could be evicted while {away} was away")),
        })
    };
    let checked = away_checked();
    // The later cases need the node, whatever was found.
    cluster.kubectl(&["uncordon", &at])?;
    if let Err(why) = checked? {
        return Ok(Err(why));
    }
    let uid = leaving["metadata"]["uid"].as_str().unwrap_or_default();
    if let Err(why) = replaced(cluster, ns, away, uid)? {
        return Ok(Err(why));
    }
    Ok(settled(cluster, rel, engines)?.map(drop))
}

/// MFDK-RED-007: at 2 + W the witness pod is deleted. Both engines keep
/// committing, the replacement turns Ready with a committed timing, and
/// the release is ready.
pub fn red_007(run: &Run) -> Outcome {
    let expected = "at 2w: with the witness deleted both engines keep committing, its replacement holds a committed timing, the release ready";
    if !Mode::offered(run.descriptor).contains(&Mode::TwoPlusWitness) {
        return Outcome::fail(RED_007, expected, "the profile offers no 2w");
    }
    installed(
        run,
        RED_007,
        expected,
        Mode::TwoPlusWitness,
        run.chart,
        |rel| {
            let ns = &rel.namespace;
            if let Err(why) = ready(run, rel)? {
                return Ok(Err(why));
            }
            let (engines, witnesses) = pods(run.cluster, rel)?;
            let [witness] = &witnesses[..] else {
                return Ok(Err(format!("{} witness pods, not one", witnesses.len())));
            };
            if let Err(why) = settled(run.cluster, rel, &engines)? {
                return Ok(Err(why));
            }
            let uid = delete(run.cluster, ns, witness)?;
            if let Err(why) = advancing(run.cluster, ns, &engines)? {
                return Ok(Err(format!("with {witness} deleted: {why}")));
            }
            if let Err(why) = replaced(run.cluster, ns, witness, &uid)? {
                return Ok(Err(why));
            }
            if let Err(why) = timed(run.cluster, ns, witness)? {
                return Ok(Err(why));
            }
            ready(run, rel)
        },
    )
}

/// MFDK-CFG-003: an upgrade that changes a `breaking` parameter of a
/// running set stops at the first pod it rolls: that engine exits 78,
/// the others stay on the old revision and keep committing, and the
/// release stays ready.
pub fn cfg_003(run: &Run) -> Outcome {
    let offered = Mode::offered(run.descriptor);
    let mode = [Mode::Lockstep, Mode::TwoPlusWitness]
        .into_iter()
        .find(|m| offered.contains(m));
    let change = breaking_change(run.descriptor);
    let expected = "an upgrade changing a breaking parameter: the first rolled engine exits 78, the others stay on the old revision and keep committing, the release ready";
    let (Some(mode), Some((param, value))) = (mode, change) else {
        return Outcome::fail(
            CFG_003,
            expected,
            "the profile offers no replicated mode, or the component no breaking parameter",
        );
    };
    installed(run, CFG_003, expected, mode, run.chart, |rel| {
        let ns = &rel.namespace;
        if let Err(why) = ready(run, rel)? {
            return Ok(Err(why));
        }
        let (mut engines, _) = pods(run.cluster, rel)?;
        if engines.is_empty() {
            return Ok(Err("the release runs no engine".into()));
        }
        // The roll is to replace one engine of a settled set, which the
        // others then refuse: every engine commits and is available first.
        // A roll started while the engines were Ready for less than the
        // StatefulSet's minReadySeconds replaced every engine at once.
        let engine = match settled(run.cluster, rel, &engines)? {
            Ok(set) => set,
            Err(why) => return Ok(Err(why)),
        };
        let old = engine["status"]["currentRevision"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let mut values = release::values(run.descriptor, mode, ns, run.function);
        values["config"] = json!({ param.as_str(): value });
        if let Err(why) = rel.upgrade(run.cluster, run.chart, &values, &run.out.join("work"))? {
            return Ok(Err(why));
        }
        let start = Instant::now();
        let first = loop {
            if let Some(i) = first_rolled(&engines, &old, |pod| {
                run.cluster.get(&["get", "pod", pod, "-n", ns])
            })? {
                break engines.remove(i);
            }
            if start.elapsed() >= READY_WITHIN {
                return Ok(Err("the upgrade replaced no engine".into()));
            }
            thread::sleep(Duration::from_secs(2));
        };
        let rest = engines.as_slice();
        loop {
            // The roll deletes and recreates it, so it may be missing a while.
            match run.cluster.get(&["get", "pod", &first, "-n", ns]) {
                Ok(pod) if exited(&pod, 78) && revision(&pod) != old => break,
                Err(e) if !e.0.contains("NotFound") => return Err(e),
                _ => {}
            }
            for other in rest {
                if moved(run.cluster.get(&["get", "pod", other, "-n", ns]), &old)? {
                    return Ok(Err(format!(
                        "the upgrade replaced {other} as well as {first}"
                    )));
                }
            }
            if start.elapsed() >= READY_WITHIN {
                return Ok(Err(format!(
                    "{first} did not exit 78 on the new revision within {} s",
                    READY_WITHIN.as_secs()
                )));
            }
            thread::sleep(Duration::from_secs(2));
        }
        thread::sleep(HOLD);
        for pod in rest {
            if moved(run.cluster.get(&["get", "pod", pod, "-n", ns]), &old)? {
                return Ok(Err(format!("the roll went on past {first} to {pod}")));
            }
        }
        if let Err(why) = advancing(run.cluster, ns, rest)? {
            return Ok(Err(format!("with {first} refused: {why}")));
        }
        ready(run, rel)
    })
}

/// MFDK-CFG-004: the function's image under a chart rendered from
/// another build's descriptor. The engine exits 78 and the release does
/// not turn ready.
pub fn cfg_004(run: &Run) -> Outcome {
    let expected = "under another build's chart: the engine exits 78, the release not ready";
    let mode = Mode::offered(run.descriptor)[0];
    installed(run, CFG_004, expected, mode, run.other, |rel| {
        let (engines, _) = pods(run.cluster, rel)?;
        let Some(engine) = engines.first() else {
            return Ok(Err("the release runs no engine".into()));
        };
        let start = Instant::now();
        loop {
            match run
                .cluster
                .get(&["get", "pod", engine, "-n", &rel.namespace])
            {
                Ok(pod) if exited(&pod, 78) => break,
                Ok(_) => {}
                Err(e) if e.0.contains("NotFound") => {}
                Err(e) => return Err(e),
            }
            if start.elapsed() >= READY_WITHIN {
                return Ok(Err(format!(
                    "{engine} did not exit 78 within {} s",
                    READY_WITHIN.as_secs()
                )));
            }
            thread::sleep(Duration::from_secs(2));
        }
        Ok(match rel.handle(run.cluster)? {
            Ok(()) => Err("the release is ready".into()),
            Err(_) => Ok(()),
        })
    })
}

/// Runs `check` on a release of `chart` installed in `mode` in a namespace
/// of its own, keeps the namespace's evidence unless it passes, names the
/// last exits of its pods in what a pass observed, and removes the release
/// and the namespace, also after an install that failed or was refused, so
/// the next install finds the nodes free.
fn installed(
    run: &Run,
    id: &'static str,
    expected: &str,
    mode: Mode,
    chart: &Path,
    check: impl FnOnce(&Release) -> Result<Result<(), String>, Infra>,
) -> Outcome {
    installed_with(run, id, expected, (mode, chart), |_| {}, check)
}

/// As [`installed`], with the release's values changed by `values`.
fn installed_with(
    run: &Run,
    id: &'static str,
    expected: &str,
    (mode, chart): (Mode, &Path),
    values: impl FnOnce(&mut Value),
    check: impl FnOnce(&Release) -> Result<Result<(), String>, Infra>,
) -> Outcome {
    let namespace = format!("{}-{}", id.to_lowercase(), mode.name());
    let mut values_of = release::values(run.descriptor, mode, &namespace, run.function);
    values(&mut values_of);
    let values = values_of;
    let work = run.out.join("work");
    let checked = match Release::install(run.cluster, chart, "fn", &namespace, &values, &work) {
        Ok(Ok(rel)) => check(&rel),
        Ok(Err(why)) => Ok(Err(why)),
        Err(e) => Err(e),
    };
    let mut o = match checked {
        Ok(Ok(())) => match pod_list(run.cluster, &namespace) {
            Ok(pods) => {
                let mut o = Outcome::pass(id, expected);
                let exits = exits(&pods);
                if !exits.is_empty() {
                    o.observed += &format!("; in mode {}{exits}", mode.name());
                }
                o
            }
            Err(e) => Outcome::error(id, &e),
        },
        Ok(Err(why)) => Outcome::fail(id, expected, format!("mode {}: {why}", mode.name())),
        Err(e) => Outcome::error(id, &e),
    };
    if o.status != Status::Pass {
        o.evidence = report::evidence(run.cluster, &namespace, &run.out.join(id));
    }
    let rel = Release {
        name: "fn".into(),
        namespace,
    };
    if let Err(e) = rel.uninstall(run.cluster)
        && o.status == Status::Pass
    {
        o = Outcome::error(id, &e);
    }
    o
}

/// MFDK-CFG-005: a singleton configured to write 20 ms ahead of the
/// clock, `timing.aheadMs` in the chart's values, turns ready and exports
/// the write-ahead in force, 0.02 s. A function that offers no singleton,
/// or whose domain declares no write-ahead of 20 ms, is skipped.
pub fn cfg_005(run: &Run) -> Outcome {
    let expected = "a singleton with timing.aheadMs 20: the release ready, mfdk_output_write_ahead_seconds 0.02";
    if !writes_ahead(run.descriptor) {
        return Outcome::skip(CFG_005, expected);
    }
    let ahead = |v: &mut Value| v["timing"] = json!({"aheadMs": 20});
    let chart = (Mode::Singleton, run.chart);
    installed_with(run, CFG_005, expected, chart, ahead, |rel| {
        if let Err(why) = ready(run, rel)? {
            return Ok(Err(why));
        }
        let (engines, _) = pods(run.cluster, rel)?;
        let Some(engine) = engines.first() else {
            return Ok(Err("the release runs no engine".into()));
        };
        let ns = &rel.namespace;
        let path = format!("/api/v1/namespaces/{ns}/pods/{engine}:9090/proxy/metrics");
        let metrics = match run.cluster.kubectl(&["get", "--raw", &path]) {
            Ok(text) => text,
            Err(e) => {
                run.cluster.get(&["get", "pod", engine, "-n", ns])?;
                return Ok(Err(format!("{engine} does not serve /metrics: {e}")));
            }
        };
        let series = "mfdk_output_write_ahead_seconds 0.02";
        Ok(match metrics.lines().any(|l| l == series) {
            true => Ok(()),
            false => Err(format!("{engine} exports no `{series}`")),
        })
    })
}

fn check_mounts(pods: &Value, engines: u64) -> Result<(), String> {
    let items = pods["items"].as_array().ok_or("missing engine pods")?;
    if items.len() as u64 != engines {
        return Err(format!("found {} of {engines} engine pods", items.len()));
    }
    for pod in items {
        let spec = &pod["spec"];
        let volume = spec["volumes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|v| v["name"] == "mxl");
        let mount = spec["containers"][0]["volumeMounts"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|v| v["name"] == "mxl");
        if !volume.is_some_and(|v| v["hostPath"]["path"] == release::DOMAIN)
            || !mount.is_some_and(|v| {
                v["mountPath"] == "/run/mxl"
                    && v["readOnly"] != true
                    && v.get("subPath").is_none()
                    && v.get("subPathExpr").is_none()
            })
        {
            return Err(format!(
                "{}: expected {} at /run/mxl, got {volume:?}, {mount:?}",
                name(pod),
                release::DOMAIN
            ));
        }
    }
    Ok(())
}

/// A cold install's checks once the release is ready: the sets the mode
/// runs, and at 2 + W the witness's committed timing.
fn cold(run: &Run, mode: Mode, rel: &Release) -> Result<Result<(), String>, Infra> {
    if let Err(why) = ready(run, rel)? {
        return Ok(Err(why));
    }
    if run.function {
        let pods = run.cluster.get(&[
            "get",
            "pods",
            "-n",
            &rel.namespace,
            "-l",
            "mfdk.qvest-digital.com/role=engine",
        ])?;
        if let Err(why) = check_mounts(&pods, mode.engines(run.descriptor)) {
            return Ok(Err(why));
        }
    }
    if mode == Mode::Singleton {
        return Ok(Ok(()));
    }
    let sets = rel.sets(run.cluster)?;
    let members = members(run.cluster, rel)?;
    let witnesses = match held(run.descriptor, mode, &rel.namespace, &sets, &members) {
        Ok(witnesses) => witnesses,
        Err(why) => return Ok(Err(why)),
    };
    for pod in witnesses {
        if let Err(why) = timed(run.cluster, &rel.namespace, &pod)? {
            return Ok(Err(why));
        }
    }
    Ok(Ok(()))
}

/// Waits up to [`READY_WITHIN`] for the release to turn ready.
fn ready(run: &Run, rel: &Release) -> Result<Result<(), String>, Infra> {
    let look = || {
        let ready = rel.handle(run.cluster)?;
        Ok(ready.map_err(|why| format!("the handle not ready: {why}")))
    };
    wait(READY_WITHIN, look, || pod_list(run.cluster, &rel.namespace))
}

/// Asks `look` every 2 s until it says Ok. Past `limit` it fails with the
/// last answer and the [`exits`] of `pods`.
fn wait<T>(
    limit: Duration,
    mut look: impl FnMut() -> Result<Result<T, String>, Infra>,
    pods: impl FnOnce() -> Result<Value, Infra>,
) -> Result<Result<T, String>, Infra> {
    let start = Instant::now();
    loop {
        match look()? {
            Err(why) if start.elapsed() >= limit => return Ok(Err(why + &exits(&pods()?))),
            Err(_) => thread::sleep(Duration::from_secs(2)),
            done => return Ok(done),
        }
    }
}

/// The NMOS registry MFDK-NMS-001 runs in the cluster; CI's process
/// tests register with the same image, read from the same file.
const REGISTRY: &str = include_str!("../nmos-registry").trim_ascii();

/// MFDK-NMS-001: with IS-04 on, in the first replicated mode the profile
/// offers, a ready release names a registry that then starts in its
/// namespace. Within 60 s of the registry turning available it holds one
/// Node, whose API endpoint is an engine pod's address, where the Node API
/// answers with that Node. Within 60 s of that pod's deletion, the
/// registry never having answered that it lacks the Node, the Node names
/// the address of another engine pod that ran before the deletion and
/// still runs, and the Node API answers there. A function with IS-04 off
/// or no replicated mode is skipped.
pub fn nms_001(run: &Run) -> Outcome {
    const POLL: Duration = Duration::from_secs(2);
    let expected = "one Node at a registry in the cluster naming an engine pod whose Node API answers, kept through that pod's deletion and moved to a surviving engine";
    let replicated = Mode::offered(run.descriptor)
        .into_iter()
        .find(|m| *m != Mode::Singleton);
    let Some(mode) = replicated.filter(|_| run.descriptor["nmos"]["is04"] == true) else {
        return Outcome::skip(NMS_001, expected);
    };
    let at = format!(
        "http://nmos-registry.{}-{}:8010",
        NMS_001.to_lowercase(),
        mode.name()
    );
    let registry = |v: &mut Value| v["nmos"]["registry"] = json!(at);
    installed_with(run, NMS_001, expected, (mode, run.chart), registry, |rel| {
        let ns = &rel.namespace;
        if let Err(why) = ready(run, rel)? {
            return Ok(Err(why));
        }
        let image = format!("--image={REGISTRY}");
        run.cluster.kubectl(&[
            "-n",
            ns,
            "create",
            "deployment",
            "nmos-registry",
            &image,
            "--port=8010",
        ])?;
        run.cluster.kubectl(&[
            "-n",
            ns,
            "expose",
            "deployment",
            "nmos-registry",
            "--port=8010",
        ])?;
        let available = [
            "-n",
            ns,
            "wait",
            "--for=condition=Available",
            "deployment/nmos-registry",
            "--timeout=300s",
        ];
        run.cluster.kubectl(&available)?;
        let registered_by = Instant::now() + ADVANCE_WITHIN;
        let svc = run
            .cluster
            .get(&["-n", ns, "get", "service", "nmos-registry"])?;
        let query = format!(
            "http://{}:8010/x-nmos/query/v1.3/nodes",
            svc["spec"]["clusterIP"].as_str().unwrap_or_default()
        );
        let get = |url: &str| request(run.cluster, "GET", url, "");
        // The Node API at `ip` answers with the Node `id`.
        let answers =
            |ip: &str, id: &str| match get(&format!("http://{ip}:8081/x-nmos/node/v1.3/self")) {
                Ok((200, n)) if n["id"] == id => Ok(()),
                other => Err(format!("the Node API at {ip} answered {other:?}")),
            };
        // The engines' pods as they run.
        let running = || engine_pods(run.cluster, rel);
        let host = |n: &Value| {
            let host = n["api"]["endpoints"][0]["host"].as_str();
            host.unwrap_or_default().to_owned()
        };
        let mut next = Instant::now();
        let (id, registrar) = loop {
            let nodes = get(&query);
            let engines = running()?;
            let found = match &nodes {
                Ok((200, Value::Array(n))) => engine_node(n, &engines),
                _ => None,
            };
            let look = match (&nodes, &found) {
                (_, Some(_)) => Look::Found,
                (Err(_), _) => Look::Missed,
                _ => Look::NotYet,
            };
            // The Node API check counts towards the deadline too.
            if let Some((id, p)) = &found
                && let Err(why) = answers(&p.2, id)
            {
                return Ok(Err(why));
            }
            let context = || format!("the registry answered {nodes:?}, engines {engines:?}");
            match verdict(look, Instant::now(), registered_by, false) {
                Some(Verdict::Pass) => break found.unwrap_or_default(),
                Some(Verdict::Fail(why)) => return Ok(Err(format!("{why}: {}", context()))),
                Some(Verdict::Inconclusive(why)) => {
                    return Err(Infra(format!("{why}: {}", context())));
                }
                None => {}
            }
            next += POLL;
            thread::sleep(next.saturating_duration_since(Instant::now()));
        };
        let survivors: Vec<_> = running()?
            .into_iter()
            .filter(|p| p.0 != registrar.0)
            .collect();
        delete(run.cluster, ns, &registrar.0)?;
        let moved_by = Instant::now() + ADVANCE_WITHIN;
        let (mut next, mut missed) = (Instant::now(), false);
        loop {
            let answer = get(&format!("{query}/{id}"));
            let still = running()?;
            let at = match &answer {
                Ok((200, n)) => Some(host(n)),
                _ => None,
            };
            let look = match &answer {
                Ok((200, _))
                    if survivors
                        .iter()
                        .any(|p| Some(&p.2) == at.as_ref() && still.contains(p)) =>
                {
                    Look::Found
                }
                Ok((200, _)) => Look::NotYet,
                Ok(_) => Look::Gone,
                Err(_) => Look::Missed,
            };
            let context = || {
                format!(
                    "with {} deleted the registry answered {answer:?} for the Node, survivors {survivors:?}",
                    registrar.0
                )
            };
            if let (Look::Found, Some(at)) = (look, &at)
                && let Err(why) = answers(at, &id)
            {
                return Ok(Err(why));
            }
            match verdict(look, Instant::now(), moved_by, missed) {
                Some(Verdict::Pass) => return Ok(Ok(())),
                Some(Verdict::Fail(why)) => return Ok(Err(format!("{why}: {}", context()))),
                Some(Verdict::Inconclusive(why)) => {
                    return Err(Infra(format!("{why}: {}", context())));
                }
                None => {}
            }
            missed |= look == Look::Missed;
            next += POLL;
            thread::sleep(next.saturating_duration_since(Instant::now()));
        }
    })
}

/// MFDK-NMS-002: with IS-05 on and a sender, in the first replicated mode
/// the profile offers, a sender is switched off through one engine at a
/// time ahead, and that engine's pod is deleted. Its replacement is Ready
/// before that time, and every engine then names the same pending
/// activation. After it every engine shows the sender off since the same
/// instant and withholds its writes, each with the same sender and flow
/// ids. The pod is deleted again and its replacement turns Ready with the
/// sender off. Switched on again, the release is ready. A function without an
/// IS-05 sender or a replicated mode is skipped.
pub fn nms_002(run: &Run) -> Outcome {
    // Past the replacement of a pod: its start, join and readiness.
    const AHEAD: Duration = Duration::from_secs(180);
    let expected = "a sender switched off at one instant on every engine, the engine that took the request replaced before it, under one sender and flow id, and on again";
    let mode = Mode::offered(run.descriptor)
        .into_iter()
        .find(|m| *m != Mode::Singleton);
    let Some(mode) = mode.filter(|_| connects(run.descriptor)) else {
        return Outcome::skip(NMS_002, expected);
    };
    installed(run, NMS_002, expected, mode, run.chart, |rel| {
        let ns = &rel.namespace;
        if let Err(why) = ready(run, rel)? {
            return Ok(Err(why));
        }
        // One read of every engine: the first sender and its connection.
        let look = |what: &str,
                    ok: &dyn Fn(&Value) -> bool|
         -> Result<Result<Vec<Value>, String>, Infra> {
            let by = Instant::now() + ADVANCE_WITHIN;
            loop {
                let mut seen = Vec::new();
                for (pod, _, ip) in engine_pods(run.cluster, rel)? {
                    seen.push(match connection(run.cluster, &ip) {
                        Ok(c) => c,
                        Err(why) => json!({"pod": pod, "unread": why}),
                    });
                }
                if !seen.is_empty() && seen.iter().all(|c| ok(c) && *c == seen[0]) {
                    return Ok(Ok(seen));
                }
                if Instant::now() >= by {
                    return Ok(Err(format!("{what}, not on every engine alike: {seen:?}")));
                }
                thread::sleep(Duration::from_secs(2));
            }
        };
        let on = |c: &Value| c["active"]["master_enable"] == true;
        let before = match look("a sender switched on", &on)? {
            Ok(seen) => seen[0].clone(),
            Err(why) => return Ok(Err(why)),
        };
        let patch = |ip: &str, body: Value| {
            let id = before["sender"].as_str().unwrap_or_default();
            let url = format!("http://{ip}:8081/x-nmos/connection/v1.2/single/senders/{id}/staged");
            request(run.cluster, "PATCH", &url, &body.to_string())
        };
        let engines = engine_pods(run.cluster, rel)?;
        let Some((pod, _, ip)) = engines.first() else {
            return Ok(Err("the release runs no engine".into()));
        };
        let later = json!({
            "mode": "activate_scheduled_relative",
            "requested_time": format!("{}:0", AHEAD.as_secs()),
        });
        let sent = Instant::now();
        let at = match patch(ip, json!({"master_enable": false, "activation": later})) {
            Ok((202, doc)) => doc["activation"]["activation_time"].clone(),
            other => return Ok(Err(format!("{pod} answered the PATCH {other:?}"))),
        };
        let uid = delete(run.cluster, ns, pod)?;
        if let Err(why) = replaced(run.cluster, ns, pod, &uid)? {
            return Ok(Err(why));
        }
        let pending = |c: &Value| on(c) && c["staged"]["activation"]["activation_time"] == at;
        if let Err(why) = look(&format!("switched on and off at {at}"), &pending)? {
            return if sent.elapsed() < AHEAD {
                Ok(Err(why))
            } else {
                Err(Infra(format!(
                    "{pod} replaced only past the activation: {why}"
                )))
            };
        }
        thread::sleep(AHEAD.saturating_sub(sent.elapsed()));
        let off = |c: &Value| {
            c["active"]["master_enable"] == false
                && c["active"]["activation"]["activation_time"] == at
                && c["flow"] == before["flow"]
                && c["subscribed"] == false
        };
        if let Err(why) = look(&format!("switched off at {at}"), &off)? {
            return Ok(Err(why));
        }
        let mut last = Value::Null;
        for (pod, _, ip) in engine_pods(run.cluster, rel)? {
            match page(run.cluster, ns, &pod, "delivering")? {
                Ok(p)
                    if p["outputs"]
                        .as_array()
                        .is_some_and(|o| o.iter().any(|o| o["disabled"] == true)) => {}
                other => return Ok(Err(format!("{pod} delivers {other:?}"))),
            }
            last = json!(ip);
        }
        // With no output written, a pod started again still turns Ready.
        let uid = delete(run.cluster, ns, pod)?;
        if let Err(why) = replaced(run.cluster, ns, pod, &uid)? {
            return Ok(Err(format!("while switched off: {why}")));
        }
        if let Err(why) = look(&format!("still off since {at}"), &off)? {
            return Ok(Err(why));
        }
        let now = json!({"master_enable": true, "activation": {"mode": "activate_immediate"}});
        match patch(last.as_str().unwrap_or_default(), now) {
            Ok((200, _)) => {}
            other => return Ok(Err(format!("switching it on answered {other:?}"))),
        }
        let again = |c: &Value| on(c) && c["subscribed"] == true && c["flow"] == before["flow"];
        if let Err(why) = look("switched on again", &again)? {
            return Ok(Err(why));
        }
        ready(run, rel)
    })
}

/// The [`first_sender`] of the engine at `ip`, from its NMOS listener.
fn connection(cluster: &Cluster, ip: &str) -> Result<Value, String> {
    first_sender(|path| {
        let url = format!("http://{ip}:8081/x-nmos/{path}");
        match request(cluster, "GET", &url, "")? {
            (200, body) => Ok(body),
            other => Err(format!("{url} answered {other:?}")),
        }
    })
}

/// The first sender an engine serves through `get`: its id, flow id and
/// subscription, and its staged and active connection. Err while it serves
/// none: a set's engines do so until their log names a registrar.
fn first_sender(get: impl Fn(&str) -> Result<Value, String>) -> Result<Value, String> {
    let senders = get("node/v1.3/senders/")?;
    let sender = &senders[0];
    let id = sender["id"].as_str().ok_or("no sender")?;
    let single = format!("connection/v1.2/single/senders/{id}");
    Ok(json!({
        "sender": id,
        "flow": sender["flow_id"],
        "subscribed": sender["subscription"]["active"],
        "staged": get(&format!("{single}/staged"))?,
        "active": get(&format!("{single}/active"))?,
    }))
}

/// The status and body of a request from a node; Err when none came.
fn request(cluster: &Cluster, method: &str, url: &str, body: &str) -> Result<(u16, Value), String> {
    let node = format!("{}-control-plane", cluster.name);
    let mut args = vec!["exec", &node, "curl", "-sS", "--max-time", "5"];
    args.extend(["-w", "\n%{http_code}", "-X", method]);
    if !body.is_empty() {
        args.extend(["-H", "Content-Type: application/json", "-d", body]);
    }
    args.push(url);
    let out = cluster::run("docker", &args).map_err(|Infra(why)| format!("{url}: {why}"))?;
    let (body, code) = out.trim_end().rsplit_once('\n').unwrap_or(("", out.trim()));
    Ok((
        code.parse().unwrap_or(0),
        serde_json::from_str(body).unwrap_or_default(),
    ))
}

/// The release's engine pods as they run: name, uid and address.
fn engine_pods(cluster: &Cluster, rel: &Release) -> Result<Vec<EnginePod>, Infra> {
    let (engines, _) = pods(cluster, rel)?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let all = cluster.get(&["-n", &rel.namespace, "get", "pods"])?;
    let all = all["items"].as_array().into_iter().flatten();
    let engine = all.filter(|p| engines.contains(&name(p)));
    Ok(engine
        .map(|p| {
            (
                name(p),
                text(&p["metadata"]["uid"]),
                text(&p["status"]["podIP"]),
            )
        })
        .collect())
}

/// Whether the witness `pod` holds a committed timing.
fn timed(cluster: &Cluster, namespace: &str, pod: &str) -> Result<Result<(), String>, Infra> {
    let status = match page(cluster, namespace, pod, "status")? {
        Ok(status) => status,
        Err(why) => return Ok(Err(why)),
    };
    let t = &status["witness"]["timing"];
    let committed = ["wNs", "gNs", "dNs"]
        .iter()
        .all(|f| t[f].as_u64().is_some_and(|v| v > 0));
    Ok(if committed {
        Ok(())
    } else {
        Err(format!("{pod} holds no committed timing: {t}"))
    })
}

/// The release's engine StatefulSet.
fn engine_set(cluster: &Cluster, rel: &Release) -> Result<Value, Infra> {
    rel.sets(cluster)?
        .into_iter()
        .find(|s| !name(s).ends_with("-w"))
        .ok_or_else(|| Infra(format!("{} has no engine StatefulSet", rel.name)))
}

/// The pods of the release's engine StatefulSet and of its witness
/// StatefulSet, by ordinal.
fn pods(cluster: &Cluster, rel: &Release) -> Result<(Vec<String>, Vec<String>), Infra> {
    let (mut engines, mut witnesses) = (Vec::new(), Vec::new());
    for set in rel.sets(cluster)? {
        let n = set["spec"]["replicas"].as_u64().unwrap_or(0);
        let pods = (0..n).map(|k| format!("{}-{k}", name(&set)));
        if name(&set).ends_with("-w") {
            witnesses.extend(pods);
        } else {
            engines.extend(pods);
        }
    }
    Ok((engines, witnesses))
}

fn name(object: &Value) -> String {
    object["metadata"]["name"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// Waits up to [`ADVANCE_WITHIN`] until every output of each of `pods`
/// has committed ticks past the ones its `/status` shows first.
fn advancing(
    cluster: &Cluster,
    namespace: &str,
    pods: &[String],
) -> Result<Result<(), String>, Infra> {
    let mut first = Vec::new();
    for pod in pods {
        match page(cluster, namespace, pod, "status")? {
            Ok(status) => first.push(status),
            Err(why) => return Ok(Err(why)),
        }
    }
    let start = Instant::now();
    loop {
        thread::sleep(Duration::from_secs(2));
        let mut lagging = None;
        for (pod, before) in pods.iter().zip(&first) {
            let why = match page(cluster, namespace, pod, "status")? {
                Ok(now) => behind(before, &now),
                Err(why) => Some(why),
            };
            if let Some(why) = why {
                lagging = Some(format!("{pod}: {why}"));
                break;
            }
        }
        match lagging {
            None => return Ok(Ok(())),
            Some(why) if start.elapsed() >= ADVANCE_WITHIN => return Ok(Err(why)),
            Some(_) => {}
        }
    }
}

/// Why `now`, a `/status`, has not committed past `before` or does not
/// commit now: [`idle`], or an output whose member is not committing.
fn behind(before: &Value, now: &Value) -> Option<String> {
    let mut outputs = now["outputs"].as_array().into_iter().flatten();
    let not = outputs.find(|o| o["member"] != "committing");
    not.map(|o| format!("{}'s member is {}", o["name"], o["member"]))
        .or_else(|| idle(before, now))
}

/// Why no tick was committed from `before` to `now`: an output without
/// ticks past its earlier count. A status with no output has committed
/// nothing.
fn idle(before: &Value, now: &Value) -> Option<String> {
    let outputs = now["outputs"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if outputs.is_empty() {
        return Some("no output".into());
    }
    let ticks = |status: &Value, port: &str| {
        status["outputs"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|o| o["name"] == port)
            .and_then(|o| o["ticks"].as_u64())
    };
    for o in outputs {
        let port = o["name"].as_str().unwrap_or_default();
        let (was, is) = (
            ticks(before, port).unwrap_or(0),
            ticks(now, port).unwrap_or(0),
        );
        if is <= was {
            return Some(format!("{port} has {is} ticks, {was} before"));
        }
    }
    None
}

/// Deletes `pod` without waiting, and returns its uid.
fn delete(cluster: &Cluster, namespace: &str, pod: &str) -> Result<String, Infra> {
    let uid = cluster.get(&["get", "pod", pod, "-n", namespace])?["metadata"]["uid"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    cluster.kubectl(&["delete", "pod", pod, "-n", namespace, "--wait=false"])?;
    Ok(uid)
}

/// Waits up to [`READY_WITHIN`] until every engine is available and
/// commits, and returns the engine StatefulSet. An engine can exit 75 to
/// join again beside a ready release, and availability can lag that
/// restart, so one attempt establishes both.
fn settled(
    cluster: &Cluster,
    rel: &Release,
    engines: &[String],
) -> Result<Result<Value, String>, Infra> {
    let look = || {
        let set = engine_set(cluster, rel)?;
        let why = if set["status"]["availableReplicas"].as_u64() == Some(engines.len() as u64) {
            match advancing(cluster, &rel.namespace, engines)? {
                Ok(()) => return Ok(Ok(set)),
                Err(why) => why,
            }
        } else {
            "not every engine available".into()
        };
        Ok(Err(format!("the set did not settle: {why}")))
    };
    wait(READY_WITHIN, look, || pod_list(cluster, &rel.namespace))
}

/// Waits up to [`READY_WITHIN`] until `pod` is a Ready pod other than
/// the one with `uid`: the StatefulSet's replacement.
fn replaced(
    cluster: &Cluster,
    namespace: &str,
    pod: &str,
    uid: &str,
) -> Result<Result<(), String>, Infra> {
    let start = Instant::now();
    loop {
        match cluster.get(&["get", "pod", pod, "-n", namespace]) {
            Ok(p) if p["metadata"]["uid"] != uid && condition(&p, "Ready") => return Ok(Ok(())),
            Ok(_) => {}
            Err(e) if e.0.contains("NotFound") => {}
            Err(e) => return Err(e),
        }
        if start.elapsed() >= READY_WITHIN {
            return Ok(Err(format!(
                "{pod} not replaced by a Ready pod within {} s",
                READY_WITHIN.as_secs()
            )));
        }
        thread::sleep(Duration::from_secs(2));
    }
}

fn pod_list(cluster: &Cluster, namespace: &str) -> Result<Value, Infra> {
    cluster.get(&["get", "pods", "-n", namespace])
}

/// How each of `pods` that restarted or stopped last exited, to end a
/// message with.
fn exits(pods: &Value) -> String {
    let pods = pods["items"].as_array().into_iter().flatten();
    pods.filter_map(last_exit).collect()
}

/// `; POD last exited CODE: MESSAGE`, from the termination message, or
/// Kubernetes' reason where the process left none. None where no container
/// of `pod` has exited.
fn last_exit(pod: &Value) -> Option<String> {
    let containers = pod["status"]["containerStatuses"].as_array()?;
    let t = containers
        .iter()
        .flat_map(|c| [&c["state"], &c["lastState"]])
        .map(|s| &s["terminated"])
        .find(|t| t.is_object())?;
    let why = match t["message"].as_str() {
        Some(message) => format!(": {}", message.trim().replace('\n', " ")),
        None => format!(" without a message, reason {}", t["reason"]),
    };
    Some(format!(
        "; {} last exited {}{why}",
        name(pod),
        t["exitCode"]
    ))
}

/// Whether a container of `pod` exited with `code`, now or before its
/// last restart.
fn exited(pod: &Value, code: i64) -> bool {
    pod["status"]["containerStatuses"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|c| {
            ["state", "lastState"]
                .iter()
                .any(|s| c[s]["terminated"]["exitCode"].as_i64() == Some(code))
        })
}

fn first_rolled(
    engines: &[String],
    old: &str,
    mut get: impl FnMut(&str) -> Result<Value, Infra>,
) -> Result<Option<usize>, Infra> {
    // A Parallel roll replaces unavailable pods before available ones,
    // even when a lower ordinal lost readiness after the gate passed.
    for (i, pod) in engines.iter().enumerate() {
        if moved(get(pod), old)? {
            return Ok(Some(i));
        }
    }
    Ok(None)
}

/// Whether a pod read as `got` has left revision `old`: replaced, or gone
/// while the roll replaces it.
fn moved(got: Result<Value, Infra>, old: &str) -> Result<bool, Infra> {
    match got {
        Ok(pod) => Ok(revision(&pod) != old),
        Err(e) if e.0.contains("NotFound") => Ok(true),
        Err(e) => Err(e),
    }
}

fn revision(pod: &Value) -> String {
    pod["metadata"]["labels"]["controller-revision-hash"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// The descriptor of another build: `bytes` with the first description
/// changed, so its digest differs and every key stays as it was.
pub fn other_build(bytes: &[u8]) -> Option<Vec<u8>> {
    let key = b"\"description\":\"";
    let at = bytes.windows(key.len()).position(|w| w == key)? + key.len();
    Some([&bytes[..at], b"another build: ", &bytes[at..]].concat())
}

/// Whether a set's StatefulSets and MxlFlowRedundancySets are the ones
/// `mode` calls for: one engine StatefulSet of the mode's N replicas, one
/// MxlFlowRedundancySet per output naming the N member flow ids the
/// runtime derives in slot order, and at 2 + W one witness StatefulSet
/// with a pod. Every count is required, so an install that renders no
/// set, no engines or no members fails rather than passing unchecked.
/// Returns the witness pods.
fn held(
    descriptor: &Value,
    mode: Mode,
    namespace: &str,
    sets: &[Value],
    members: &[(String, Vec<String>)],
) -> Result<Vec<String>, String> {
    let n = mode.engines(descriptor);
    let replicas = |s: &Value| s["spec"]["replicas"].as_u64().unwrap_or(0);
    let named = |s: &Value| {
        s["metadata"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    let (witnesses, engines): (Vec<_>, Vec<_>) =
        sets.iter().partition(|s| named(s).ends_with("-w"));
    let [engine] = engines[..] else {
        return Err(format!("{} engine StatefulSets, not one", engines.len()));
    };
    if replicas(engine) != n {
        return Err(format!("{} engines, not {n}", replicas(engine)));
    }
    let outputs = ports(descriptor);
    let mut found: Vec<&str> = members.iter().map(|(port, _)| port.as_str()).collect();
    found.sort_unstable();
    if found != outputs.iter().map(String::as_str).collect::<Vec<_>>() {
        return Err(format!(
            "MxlFlowRedundancySets for {found:?}, the outputs are {outputs:?}"
        ));
    }
    for (port, flows) in members {
        let output = release::flow_id(namespace, port);
        let want: Vec<String> = (0..n as u32)
            .map(|k| mfdk_mxl::member_flow_id(&output, k))
            .collect();
        if *flows != want {
            return Err(format!(
                "the set of {port} names {flows:?}, the engines write {want:?}"
            ));
        }
    }
    if mode != Mode::TwoPlusWitness {
        return Ok(Vec::new());
    }
    let [witness] = witnesses[..] else {
        return Err(format!("{} witness StatefulSets, not one", witnesses.len()));
    };
    if replicas(witness) == 0 {
        return Err("the witness StatefulSet runs no pod".into());
    }
    Ok((0..replicas(witness))
        .map(|k| format!("{}-{k}", named(witness)))
        .collect())
}

/// The output ports of the descriptor's first component, sorted.
fn ports(descriptor: &Value) -> Vec<String> {
    let mut ports: Vec<String> = descriptor["components"][0]["outputs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o["name"].as_str().map(str::to_owned))
        .collect();
    ports.sort_unstable();
    ports
}

/// Each output's member flow ids by slot, from the release's
/// MxlFlowRedundancySets. They are cluster-scoped, and the chart names
/// each `<namespace>.<release>.<port>`.
fn members(cluster: &Cluster, rel: &Release) -> Result<Vec<(String, Vec<String>)>, Infra> {
    let list = cluster.get(&["get", "mxlflowredundancysets"])?;
    Ok(owned(&list, &format!("{}.{}.", rel.namespace, rel.name)))
}

/// The sets of `list` whose name starts with `prefix`, by the port the
/// rest of the name gives.
fn owned(list: &Value, prefix: &str) -> Vec<(String, Vec<String>)> {
    list["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|set| {
            let port = set["metadata"]["name"].as_str()?.strip_prefix(prefix)?;
            let flows = set["spec"]["members"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m["flowID"].as_str().map(str::to_owned))
                .collect();
            Some((port.to_owned(), flows))
        })
        .collect()
}

/// A page of a pod's ops listener, through the API server's pod proxy.
/// `Ok(Err)` is the function's fault: the API server reaches the pod,
/// but its listener does not serve the page as JSON.
fn page(
    cluster: &Cluster,
    namespace: &str,
    pod: &str,
    page: &str,
) -> Result<Result<Value, String>, Infra> {
    let path = format!("/api/v1/namespaces/{namespace}/pods/{pod}:9090/proxy/{page}");
    let text = match cluster.kubectl(&["get", "--raw", &path]) {
        Ok(text) => text,
        Err(e) => {
            cluster.get(&["get", "pod", pod, "-n", namespace])?;
            return Ok(Err(format!("{pod} does not serve /{page}: {e}")));
        }
    };
    Ok(serde_json::from_str(&text).map_err(|e| format!("{pod} /{page} is not JSON: {e}")))
}

/// Whether the object's `status.conditions` has `kind` True.
fn condition(object: &Value, kind: &str) -> bool {
    object["status"]["conditions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|c| c["type"] == kind && c["status"] == "True")
}

/// One look at the registry while a case waits for the Node to arrive
/// where it should.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Look {
    /// The Node, where it should be.
    Found,
    /// The Node, not yet where it should be.
    NotYet,
    /// The registry answered that it holds no such Node.
    Gone,
    /// No answer.
    Missed,
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Pass,
    Fail(&'static str),
    Inconclusive(&'static str),
}

type EnginePod = (String, String, String);

// The registry can advertise its own Node alongside the release's.
fn engine_node(nodes: &[Value], engines: &[EnginePod]) -> Option<(String, EnginePod)> {
    let mut found = nodes.iter().filter_map(|n| {
        let ip = n["api"]["endpoints"][0]["host"].as_str()?;
        let pod = engines.iter().find(|p| !ip.is_empty() && p.2 == ip)?;
        Some((n["id"].as_str()?.to_owned(), pod.clone()))
    });
    let one = found.next()?;
    found.next().is_none().then_some(one)
}

/// The verdict on a wait whose latest look is `look`, completed at
/// `done`, for the deadline `by`, `missed` saying whether an earlier look
/// went unanswered, so that the Node may have been absent unseen; `None`
/// to look again.
fn verdict(look: Look, done: Instant, by: Instant, missed: bool) -> Option<Verdict> {
    match look {
        Look::Gone => Some(Verdict::Fail("the registry held no such Node")),
        Look::Found if done > by => Some(Verdict::Fail("the Node arrived after 60 s")),
        Look::Found if missed => Some(Verdict::Inconclusive("a look went unanswered")),
        Look::Found => Some(Verdict::Pass),
        _ if done < by => None,
        Look::NotYet => Some(Verdict::Fail("the Node did not arrive within 60 s")),
        Look::Missed => Some(Verdict::Inconclusive("no answer within 60 s")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_one_node_may_name_an_engine() {
        let pod = ("engine".into(), "uid".into(), "10.0.0.1".into());
        let engines = std::slice::from_ref(&pod);
        let node = |id, ip| json!({"id":id,"api":{"endpoints":[{"host":ip}]}});
        let mut nodes = vec![node("registry", "10.0.0.2"), node("instance", "10.0.0.1")];
        assert_eq!(
            engine_node(&nodes, engines),
            Some(("instance".into(), pod.clone()))
        );
        nodes.push(node("duplicate", "10.0.0.1"));
        assert_eq!(engine_node(&nodes, engines), None);
    }

    // A look counts by when it completed: a Node found after the
    // deadline fails however early the look began, one found after an
    // unanswered look proves no continuity, and a registry that never
    // answered proves nothing either way.
    #[test]
    fn a_registry_wait_judges_each_look_by_its_completion() {
        let by = Instant::now();
        let (early, late) = (by - Duration::from_secs(1), by + Duration::from_millis(1));
        assert_eq!(verdict(Look::Found, early, by, false), Some(Verdict::Pass));
        assert!(matches!(
            verdict(Look::Found, late, by, false),
            Some(Verdict::Fail(_))
        ));
        assert!(matches!(
            verdict(Look::Found, early, by, true),
            Some(Verdict::Inconclusive(_))
        ));
        assert!(matches!(
            verdict(Look::Gone, early, by, false),
            Some(Verdict::Fail(_))
        ));
        assert_eq!(verdict(Look::NotYet, early, by, false), None);
        assert_eq!(verdict(Look::Missed, early, by, false), None);
        assert!(matches!(
            verdict(Look::NotYet, by, by, false),
            Some(Verdict::Fail(_))
        ));
        assert!(matches!(
            verdict(Look::Missed, by, by, false),
            Some(Verdict::Inconclusive(_))
        ));
    }

    fn descriptor() -> Value {
        serde_json::from_str(include_str!(
            "../../../examples/timecode/mfdk.descriptor.json"
        ))
        .unwrap()
    }

    #[test]
    fn every_engine_must_mount_the_shared_node_directory() {
        let pod = json!({"spec":{"volumes":[{"name":"mxl","hostPath":{"path":"/run/mxl/domain"}}],"containers":[{"volumeMounts":[{"name":"mxl","mountPath":"/run/mxl"}]}]}});
        let mut list = json!({"items":[pod,pod]});
        assert!(check_mounts(&list, 2).is_ok());
        assert!(check_mounts(&list, 3).is_err());
        list["items"][1]["spec"]["volumes"][0] = json!({"name":"mxl","emptyDir":{}});
        assert!(check_mounts(&list, 2).is_err());
        list["items"] = json!([pod]);
        list["items"][0]["spec"]["containers"][0]["volumeMounts"][0]["mountPath"] =
            json!("/elsewhere");
        assert!(check_mounts(&list, 1).is_err());
    }

    #[test]
    fn function_cases_follow_the_offered_modes_and_parameters() {
        let mut d = descriptor();
        let ids = CASES;
        let selected = |d: &Value| {
            ids.into_iter()
                .filter(|id| eligible(d, id))
                .collect::<Vec<_>>()
        };
        assert_eq!(selected(&d), ids[..9]);
        assert_eq!(ids[9..], [RED_002]);
        d["parameters"] = json!({});
        d["components"][0]["profile"] = json!({"values":["lockstep"]});
        assert_eq!(
            selected(&d),
            [KND_001, RED_009, CFG_004, RED_001, NMS_001, NMS_002]
        );
        d["nmos"]["is05"] = json!(false);
        assert_eq!(selected(&d), [KND_001, RED_009, CFG_004, RED_001, NMS_001]);
        d["nmos"]["is04"] = json!(false);
        assert_eq!(selected(&d), [KND_001, RED_009, CFG_004, RED_001]);
        d["nmos"]["is04"] = json!(true);
        d["components"][0]["profile"] = json!({"values":["singleton"]});
        assert_eq!(selected(&d), [KND_001, RED_009, CFG_004, CFG_005]);
    }

    // The timecode example declares a write-ahead of up to 40 ms and
    // offers a singleton, so MFDK-CFG-005 installs it; without the
    // declaration, or below 20 ms, it does not.
    #[test]
    fn the_write_ahead_case_installs_a_function_declaring_one() {
        let timecode = descriptor();
        assert!(writes_ahead(&timecode));
        for ahead in [json!(null), json!({"maxMs": 19})] {
            let mut d = timecode.clone();
            d["components"][0]["domains"]["tc"]["ahead"] = ahead;
            assert!(!writes_ahead(&d));
        }
    }

    fn set(name: &str, replicas: u64) -> Value {
        json!({"metadata": {"name": name}, "spec": {"replicas": replicas}})
    }

    fn members(n: u32) -> Vec<(String, Vec<String>)> {
        let output = release::flow_id("ns", "timecode");
        let flows = (0..n)
            .map(|k| mfdk_mxl::member_flow_id(&output, k))
            .collect();
        vec![("timecode".into(), flows)]
    }

    // A release that renders the sets the mode calls for holds; one missing
    // a set, an engine, a member or the witness does not, so the case
    // cannot pass on an empty install.
    #[test]
    fn a_set_holds_only_with_every_count_of_the_mode() {
        let d = descriptor();
        let (lockstep, witness) = (Mode::Lockstep, Mode::TwoPlusWitness);
        assert_eq!(
            held(&d, lockstep, "ns", &[set("fn", 3)], &members(3)),
            Ok(vec![])
        );
        let both = [set("fn", 2), set("fn-w", 1)];
        assert_eq!(
            held(&d, witness, "ns", &both, &members(2)),
            Ok(vec!["fn-w-0".into()])
        );
        for (mode, sets, members) in [
            (lockstep, vec![], members(3)),
            (lockstep, vec![set("fn", 3)], vec![]),
            (lockstep, vec![set("fn", 2)], members(3)),
            (lockstep, vec![set("fn", 3)], members(2)),
            (lockstep, vec![set("fn", 3), set("fn2", 3)], members(3)),
            (
                lockstep,
                vec![set("fn", 3)],
                [members(3), members(3)].concat(),
            ),
            (
                lockstep,
                vec![set("fn", 3)],
                vec![("other".into(), members(3)[0].1.clone())],
            ),
            (witness, vec![set("fn", 2)], members(2)),
            (witness, vec![set("fn", 2), set("fn-w", 0)], members(2)),
        ] {
            assert!(
                held(&d, mode, "ns", &sets, &members).is_err(),
                "{sets:?} {members:?}"
            );
        }
        let swapped = vec![(
            "timecode".into(),
            members(2)[0].1.iter().rev().cloned().collect(),
        )];
        assert!(held(&d, witness, "ns", &both, &swapped).is_err());
    }

    // The sets are cluster-scoped: another release's set, in another
    // namespace or of another name, is not this release's.
    #[test]
    fn only_the_releases_own_sets_are_its_members() {
        let item = |name: &str, flow: &str| json!({"metadata": {"name": name}, "spec": {"members": [{"flowID": flow}]}});
        let list = json!({"items": [item("a.fn.timecode", "1"), item("b.fn.timecode", "2"), item("a.fn2.timecode", "3")]});
        assert_eq!(
            owned(&list, "a.fn."),
            vec![("timecode".to_owned(), vec!["1".to_owned()])]
        );
    }

    #[test]
    fn a_node_is_ready_only_by_a_true_ready_condition() {
        let node =
            |status: &str| json!({"status": {"conditions": [{"type": "Ready", "status": status}]}});
        assert!(condition(&node("True"), "Ready"));
        assert!(!condition(&node("False"), "Ready"));
        assert!(!condition(&json!({}), "Ready"));
    }

    fn status(outputs: Value) -> Value {
        json!({ "outputs": outputs })
    }

    // An engine commits when every output has ticks past its earlier
    // count with its member committing; a stalled, withheld or empty
    // status has not.
    #[test]
    fn an_engine_commits_only_with_every_output_past_its_count() {
        let out = |ticks: u64, member: &str| json!({"name": "timecode", "ticks": ticks, "member": member});
        let before = status(json!([out(10, "committing")]));
        assert_eq!(
            behind(&before, &status(json!([out(11, "committing")]))),
            None
        );
        assert!(behind(&before, &status(json!([out(10, "committing")]))).is_some());
        assert!(behind(&before, &status(json!([out(12, "withheld")]))).is_some());
        assert!(behind(&before, &status(json!([]))).is_some());
        assert!(behind(&before, &json!({})).is_some());
        let two = |a: u64, b: u64| {
            status(
                json!([out(a, "committing"), {"name": "ltc", "ticks": b, "member": "committing"}]),
            )
        };
        assert!(behind(&two(1, 1), &two(2, 1)).is_some());
        assert_eq!(behind(&two(1, 1), &two(2, 2)), None);
    }

    #[test]
    fn the_first_replacement_can_be_a_lower_ordinal() {
        let engines = ["a", "b", "c"].map(String::from);
        let rolled = |changed: &str| {
            first_rolled(&engines, "old", |pod| {
                let rev = if pod == changed { "new" } else { "old" };
                Ok(json!({"metadata": {"labels": {"controller-revision-hash": rev}}}))
            })
        };
        assert_eq!(rolled(""), Ok(None));
        assert_eq!(rolled("c"), Ok(Some(2)));
        assert_eq!(rolled("b"), Ok(Some(1)));
    }

    #[test]
    fn a_missing_pod_has_left_the_old_revision() {
        let pod = |rev: &str| json!({"metadata": {"labels": {"controller-revision-hash": rev}}});
        let missing = || {
            Err(Infra(
                "Error from server (NotFound): pods \"fn-tcgen-0\" not found".into(),
            ))
        };
        assert_eq!(moved(Ok(pod("a")), "a"), Ok(false));
        assert_eq!(moved(Ok(pod("b")), "a"), Ok(true));
        assert_eq!(moved(missing(), "a"), Ok(true));
        let down = Infra("connection refused".into());
        assert_eq!(moved(Err(down.clone()), "a"), Err(down));
    }

    #[test]
    fn a_wait_that_fails_names_the_last_exit_of_a_pod() {
        let pod =
            |status| json!({"metadata":{"name":"f-1"},"status":{"containerStatuses":[status]}});
        let gone =
            json!({"terminated":{"exitCode":75,"reason":"Error","message":"rejoin: diverged\n"}});
        let want = Some("; f-1 last exited 75: rejoin: diverged".to_owned());
        let running = json!({"running":{}});
        assert_eq!(last_exit(&pod(json!({"state":gone,"lastState":{}}))), want);
        assert_eq!(
            last_exit(&pod(json!({"state":running,"lastState":gone}))),
            want
        );
        assert_eq!(
            last_exit(&pod(json!({"state":running,"lastState":{}}))),
            None
        );
        assert_eq!(last_exit(&json!({"metadata":{"name":"f-1"}})), None);
        let silent = json!({"terminated":{"exitCode":128,"reason":"StartError"}});
        assert_eq!(
            last_exit(&pod(json!({"state":silent,"lastState":gone}))).unwrap(),
            r#"; f-1 last exited 128 without a message, reason "StartError""#
        );
    }

    #[test]
    fn a_wait_ends_at_its_limit_with_the_exits() {
        let mut looks = 0;
        let look = || {
            looks += 1;
            assert_eq!(looks, 1, "asked again past the limit");
            Ok(Err::<(), _>("not ready".into()))
        };
        let pods = json!({"items":[{"metadata":{"name":"f-1"},"status":{"containerStatuses":[
            {"lastState":{"terminated":{"exitCode":1,"message":"late"}}}]}}]});
        assert_eq!(
            wait(Duration::ZERO, look, || Ok(pods)),
            Ok(Err("not ready; f-1 last exited 1: late".into()))
        );
    }

    #[test]
    fn a_pass_in_every_mode_observed_what_each_did() {
        let modes = vec![Mode::Lockstep, Mode::TwoPlusWitness];
        let passed = |mode: Mode| {
            let mut o = Outcome::pass(RED_001, "all commit");
            o.observed += &format!("; in mode {}", mode.name());
            o
        };
        let o = each(RED_001, "all commit", modes.clone(), passed);
        assert_eq!(o.status, Status::Pass);
        assert_eq!(o.observed, "all commit; in mode n; in mode 2w");
        let failed = |mode: Mode| Outcome::fail(RED_001, "all commit", mode.name());
        let first = failed(Mode::Lockstep);
        assert_eq!(each(RED_001, "all commit", modes, failed), first);
    }

    #[test]
    fn an_exit_code_counts_now_or_before_the_last_restart() {
        let pod = |state: &str, code: i64| json!({"status": {"containerStatuses": [{state: {"terminated": {"exitCode": code}}}]}});
        assert!(exited(&pod("state", 78), 78));
        assert!(exited(&pod("lastState", 78), 78));
        assert!(!exited(&pod("lastState", 1), 78));
        assert!(!exited(
            &json!({"status": {"containerStatuses": [{"state": {"running": {}}}]}}),
            78
        ));
        assert!(!exited(&json!({}), 78));
    }

    // A rational parameter changes to another allowed rate first, since
    // a flag may be valid only at some rates; a flag is the fallback.
    #[test]
    fn a_breaking_change_takes_another_allowed_value() {
        let (name, value) = breaking_change(&descriptor()).unwrap();
        assert_eq!(name, "grain_rate");
        assert_eq!(value, json!({"denominator": 1, "numerator": 25}));
        let flag = json!({"parameters": {"a": {"change": "key", "bool": {}, "default": false}, "b": {"change": "breaking", "bool": {}, "default": false}}});
        assert_eq!(breaking_change(&flag), Some(("b".into(), json!(true))));
        let none = json!({"parameters": {"a": {"change": "key", "i32": {}, "default": 0}}});
        assert_eq!(breaking_change(&none), None);
    }

    // Another build's descriptor configures the same values under another
    // digest, so only the runtime's digest check can refuse it.
    #[test]
    fn another_builds_descriptor_configures_the_same_values_under_another_digest() {
        use sha2::Digest;
        let bytes = include_bytes!("../../../examples/timecode/mfdk.descriptor.json");
        let other = other_build(bytes).unwrap();
        let hex = |b: &[u8]| format!("{:x}", sha2::Sha256::digest(b));
        let options = mfdk_chart::Options {
            version: "0.0.0".into(),
            image: "x".into(),
        };
        let a = &mfdk_chart::render(bytes, &options).unwrap().files["values.yaml"];
        let b = &mfdk_chart::render(&other, &options).unwrap().files["values.yaml"];
        assert_eq!(a.lines().count(), b.lines().count());
        let changed: Vec<_> = a.lines().zip(b.lines()).filter(|(x, y)| x != y).collect();
        assert!(!changed.is_empty());
        for (x, y) in changed {
            assert!(
                x.contains(&hex(bytes)) && y.contains(&hex(&other)),
                "{x} / {y}"
            );
        }
        assert_eq!(other_build(b"{}"), None);
    }

    // A set turns ready before its log names a registrar and serves no
    // sender until then: a read to repeat, not a panic.
    #[test]
    fn an_engine_serving_no_sender_yet_is_read_again() {
        assert_eq!(first_sender(|_| Ok(json!([]))), Err("no sender".into()));
        let served = |path: &str| {
            Ok(match path {
                "node/v1.3/senders/" => {
                    json!([{"id": "s", "flow_id": "f", "subscription": {"active": true}}])
                }
                other => json!(other),
            })
        };
        let seen = first_sender(served).unwrap();
        assert_eq!((&seen["sender"], &seen["flow"]), (&json!("s"), &json!("f")));
        assert_eq!(seen["active"], "connection/v1.2/single/senders/s/active");
    }
}
