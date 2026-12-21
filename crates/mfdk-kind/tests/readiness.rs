//! The handle over the StatefulSets the chart renders in each mode: the
//! readiness expression, as the library states it and as the chart ships
//! it in `chart/readiness.json`, holds exactly when a set has its
//! `ready-min` ready pods; and the upgrades of the roll case roll both
//! sets. Needs helm; the kind job runs it.

use std::path::Path;

use mfdk_kind::cases;
use mfdk_kind::handle::ready;
use mfdk_kind::release::{self, Mode};
use serde::Deserialize;
use serde_json::{Value, json};

const MIN: &str = "mfdk.qvest-digital.com/ready-min";

fn repo() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

/// The StatefulSets `helm template` renders in `mode`.
fn sets(descriptor: &[u8], mode: Mode, function: bool) -> Vec<Value> {
    let d: Value = serde_json::from_slice(descriptor).unwrap();
    let values = release::values(&d, mode, "ns1", function);
    sets_with(descriptor, mode, function, values)
}

fn sets_with(descriptor: &[u8], mode: Mode, function: bool, configured: Value) -> Vec<Value> {
    let dir = std::env::temp_dir().join(format!(
        "mfdk-kind-readiness-{}-{:?}-{}-{function}",
        std::process::id(),
        std::thread::current().id(),
        mode.name()
    ));
    let library = repo().join("chart/mfdk-chart");
    let chart = release::chart(descriptor, "fn:test", &library, &dir).unwrap();
    let values = dir.join("values.json");
    std::fs::write(&values, configured.to_string()).unwrap();
    let args = [
        "template",
        "r",
        &chart.to_string_lossy(),
        "-n",
        "ns1",
        "-f",
        &values.to_string_lossy(),
    ];
    let rendered = mfdk_kind::cluster::run("helm", &args).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    serde_yaml_ng::Deserializer::from_str(&rendered)
        .filter_map(|doc| Option::<Value>::deserialize(doc).unwrap())
        .filter(|o| o["kind"] == "StatefulSet")
        .collect()
}

#[test]
#[ignore = "runs helm"]
fn the_handle_holds_when_each_rendered_set_has_its_ready_minimum() {
    let shipped: Value = serde_json::from_str(
        &std::fs::read_to_string(repo().join("chart/readiness.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(shipped, mfdk_chart::readiness());
    let expressions = [mfdk_chart::READY, shipped["ready"].as_str().unwrap()];
    let descriptor = std::fs::read(repo().join("examples/timecode/mfdk.descriptor.json")).unwrap();
    let d: Value = serde_json::from_slice(&descriptor).unwrap();
    for mode in Mode::offered(&d) {
        let sets = sets(&descriptor, mode, false);
        let want = if mode == Mode::TwoPlusWitness { 2 } else { 1 };
        assert_eq!(sets.len(), want, "mode {}", mode.name());
        // The engine count the cold-install case requires is the one the
        // chart renders.
        let engines: Vec<_> = sets
            .iter()
            .filter(|s| !s["metadata"]["name"].as_str().unwrap().ends_with("-w"))
            .collect();
        assert_eq!(engines.len(), 1, "mode {}", mode.name());
        assert_eq!(
            engines[0]["spec"]["replicas"].as_u64(),
            Some(mode.engines(&d)),
            "mode {}",
            mode.name()
        );
        for mut set in sets {
            let replicas = set["spec"]["replicas"].as_i64().unwrap();
            let min: i64 = set["metadata"]["annotations"][MIN]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            assert!(
                (0..=replicas).contains(&min),
                "mode {}: {min} of {replicas}",
                mode.name()
            );
            for expr in expressions {
                set["status"] = json!({"replicas": replicas});
                assert_eq!(
                    ready(expr, &set),
                    Ok(min == 0),
                    "mode {}, no ready count",
                    mode.name()
                );
                for n in 0..=replicas {
                    set["status"]["readyReplicas"] = json!(n);
                    assert_eq!(
                        ready(expr, &set),
                        Ok(n >= min),
                        "mode {}, {n} of {min}",
                        mode.name()
                    );
                }
            }
        }
    }
}

#[test]
#[ignore = "runs helm"]
fn function_profiles_render_only_their_own_keys_and_engine_counts() {
    let mut d: Value =
        serde_json::from_str(include_str!("../../../examples/count/mfdk.descriptor.json")).unwrap();
    for choices in [
        vec!["singleton"],
        vec!["lockstep"],
        vec!["singleton", "lockstep"],
    ] {
        for witness in [false, true] {
            d["components"][0]["profile"] =
                json!({"values":choices,"default":choices[0],"persistent":false,"witness":witness});
            for mode in Mode::offered(&d) {
                let rendered = sets(&serde_json::to_vec(&d).unwrap(), mode, true);
                let mut engines = 0;
                let mut witnesses = 0;
                for set in rendered {
                    if set["metadata"]["name"].as_str().unwrap().ends_with("-w") {
                        witnesses += 1;
                        assert_eq!(set["spec"]["replicas"], 1);
                        continue;
                    }
                    engines += 1;
                    assert_eq!(
                        set["spec"]["replicas"],
                        mode.engines(&d),
                        "{choices:?} {witness} {mode:?}"
                    );
                    let pod = &set["spec"]["template"]["spec"];
                    let engine = &pod["containers"][0];
                    assert_eq!(engine["resources"]["requests"]["cpu"], "1");
                    assert!(engine["resources"]["limits"].get("cpu").is_none());
                    assert!(
                        engine["securityContext"]["capabilities"]
                            .get("add")
                            .is_none()
                    );
                    assert!(
                        pod["volumes"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|v| v["name"] == "mxl"
                                && v["hostPath"]
                                    == json!({"path":"/run/mxl/domain","type":"Directory"}))
                    );
                }
                assert_eq!(engines, 1);
                assert_eq!(witnesses, usize::from(mode == Mode::TwoPlusWitness));
            }
        }
    }
}

// The equal-key upgrades of MFDK-RED-002 roll both sets, each to another
// template than the one before, and keep the static configuration the
// compatibility key is computed from. The one that changes a `key`
// parameter changes that configuration and rolls the engines alone.
#[test]
#[ignore = "runs helm"]
fn a_restarting_upgrade_rolls_both_sets_on_one_configuration() {
    let descriptor = std::fs::read(repo().join("examples/timecode/mfdk.descriptor.json")).unwrap();
    let d: Value = serde_json::from_slice(&descriptor).unwrap();
    let mode = Mode::TwoPlusWitness;
    let configured = release::values(&d, mode, "ns1", true);
    let of = |values: Value| {
        let sets = sets_with(&descriptor, mode, true, values);
        assert_eq!(sets.len(), 2);
        let template =
            |s: &Value| s["metadata"]["annotations"]["mfdk.qvest-digital.com/template"].clone();
        let is_engine = |s: &&Value| s["spec"]["replicas"] == 2;
        let engine = sets.iter().find(is_engine).unwrap();
        let witness = sets.iter().find(|s| !is_engine(s)).unwrap();
        let config = &engine["spec"]["template"]["metadata"]["annotations"]["mfdk.qvest-digital.com/static-config"];
        assert!(config.is_string());
        ([template(engine), template(witness)], config.clone())
    };
    let rolled = cases::restarting(configured.clone(), cases::ROLLED_S);
    let mut keyed = rolled.clone();
    let (param, value) = cases::key_change(&d).unwrap();
    keyed["config"] = json!({ param: value });
    let refused = cases::restarting(keyed.clone(), cases::REFUSED_S);
    let [configured, rolled, keyed, refused] = [configured, rolled, keyed, refused].map(of);
    for (from, to) in [(&configured, &rolled), (&keyed, &refused)] {
        assert!((0..2).all(|i| from.0[i] != to.0[i]), "{from:?} {to:?}");
        assert_eq!(from.1, to.1);
    }
    assert_ne!(rolled.0[0], keyed.0[0]);
    assert_eq!(rolled.0[1], keyed.0[1]);
    assert_ne!(rolled.1, keyed.1);
}
