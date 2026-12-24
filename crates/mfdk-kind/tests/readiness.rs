//! The handle over the StatefulSets the chart renders in each mode: the
//! readiness expression, as the library states it and as the chart ships
//! it in `chart/readiness.json`, holds exactly when a set has its
//! `ready-min` ready pods. Needs helm; the kind job runs it.

use std::path::Path;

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
    let dir = std::env::temp_dir().join(format!(
        "mfdk-kind-readiness-{}-{}-{function}",
        std::process::id(),
        mode.name()
    ));
    let library = repo().join("chart/mfdk-chart");
    let chart = release::chart(descriptor, "fn:test", &library, &dir).unwrap();
    let values = dir.join("values.json");
    std::fs::write(
        &values,
        release::values(&d, mode, "ns1", function).to_string(),
    )
    .unwrap();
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
