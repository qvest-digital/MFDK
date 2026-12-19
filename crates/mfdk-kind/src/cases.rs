//! The cases of the kind step.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::cluster::{self, Cluster, Infra};
use crate::release::{self, Mode, Release};
use crate::report::{self, Outcome, Status};

/// What every case reaches: the cluster, the function's descriptor and
/// chart, and the directory results and evidence go to.
pub struct Run<'a> {
    pub cluster: &'a Cluster,
    pub descriptor: &'a Value,
    pub chart: &'a Path,
    pub out: &'a Path,
    pub workers: usize,
    /// Top-level values every booking sets over [`release::values`]'s,
    /// such as the MXL domain of a cluster that runs one.
    pub booking: &'a Value,
}

const KND_001: &str = "MFDK-KND-001";
const RED_009: &str = "MFDK-RED-009";

/// How long the nodes have to turn Ready, and a cold install its handle.
const READY_WITHIN: Duration = Duration::from_secs(300);

/// MFDK-KND-001 up to teardown: every node is Ready within
/// [`READY_WITHIN`], and the evidence of an empty namespace is written. [`torn_down`] completes it.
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
    if o.id != KND_001 || o.status != Status::Pass {
        return;
    }
    match cluster::exists(name) {
        Ok(false) => {}
        Ok(true) => {
            let expected = o.expected.clone();
            let evidence = std::mem::take(&mut o.evidence);
            *o = Outcome::fail(
                KND_001,
                expected,
                format!("{name} is listed after teardown"),
            );
            o.evidence = evidence;
        }
        Err(e) => *o = Outcome::error(KND_001, &e),
    }
}

/// MFDK-RED-009: a cold install in each mode the profile offers. The
/// handle turns ready by the class readiness expression. In a set, one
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
    for mode in modes {
        let namespace = format!("mfdk-red-009-{}", mode.name());
        let checked = install_cold(run, mode, &namespace);
        let observed = match checked {
            Ok(Ok(())) => continue,
            Ok(Err(why)) => format!("mode {}: {why}", mode.name()),
            Err(e) => {
                let mut o = Outcome::error(RED_009, &e);
                o.evidence = report::evidence(run.cluster, &namespace, &run.out.join(RED_009));
                return o;
            }
        };
        let mut o = Outcome::fail(RED_009, expected, observed);
        o.evidence = report::evidence(run.cluster, &namespace, &run.out.join(RED_009));
        return o;
    }
    Outcome::pass(RED_009, expected)
}

/// Installs the function cold in `mode` into `namespace` and waits up
/// to 300 s for its handle. `Ok(Err)` is the function's or its chart's
/// fault.
pub fn install_ready(
    run: &Run,
    mode: Mode,
    namespace: &str,
) -> Result<Result<Release, String>, Infra> {
    let mut values = release::values(run.descriptor, mode, namespace);
    if let (Some(values), Some(booking)) = (values.as_object_mut(), run.booking.as_object()) {
        values.extend(booking.clone());
    }
    let work = run.out.join("work");
    let rel = match Release::install(run.cluster, run.chart, "fn", namespace, &values, &work)? {
        Ok(rel) => rel,
        Err(why) => return Ok(Err(why)),
    };
    let start = Instant::now();
    loop {
        match rel.handle(run.cluster)? {
            Ok(()) => break,
            Err(why) if start.elapsed() >= READY_WITHIN => {
                return Ok(Err(format!("the handle not ready: {why}")));
            }
            Err(_) => thread::sleep(Duration::from_secs(2)),
        }
    }
    Ok(Ok(rel))
}

fn install_cold(run: &Run, mode: Mode, namespace: &str) -> Result<Result<(), String>, Infra> {
    let rel = match install_ready(run, mode, namespace)? {
        Ok(rel) => rel,
        Err(why) => return Ok(Err(why)),
    };
    if mode == Mode::Singleton {
        return Ok(Ok(()));
    }
    let sets = rel.sets(run.cluster)?;
    let members = members(run.cluster, &rel)?;
    let witnesses = match held(run.descriptor, mode, namespace, &sets, &members) {
        Ok(witnesses) => witnesses,
        Err(why) => return Ok(Err(why)),
    };
    for pod in witnesses {
        let status = match page(run.cluster, namespace, &pod, "status")? {
            Ok(status) => status,
            Err(why) => return Ok(Err(why)),
        };
        let t = &status["witness"]["timing"];
        let committed = ["wNs", "gNs", "dNs"]
            .iter()
            .all(|f| t[f].as_u64().is_some_and(|v| v > 0));
        if !committed {
            return Ok(Err(format!("{pod} holds no committed timing: {t}")));
        }
    }
    Ok(Ok(()))
}

/// Whether a set's StatefulSets and MxlFlowRedundancySets are the ones
/// `mode` books: one engine StatefulSet of the mode's N replicas, one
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn descriptor() -> Value {
        serde_json::from_str(include_str!(
            "../../../examples/timecode/mfdk.descriptor.json"
        ))
        .unwrap()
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

    // A release that renders the sets the mode books holds; one missing
    // a set, an engine, a member or the witness does not, so the case
    // cannot pass on an empty install.
    #[test]
    fn a_set_holds_only_with_every_count_the_mode_books() {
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
}
