//! The function charts under `chart/fixtures/`, generated from the
//! declarations below and from the timecode example's descriptor. The
//! chart tests (helm-unittest, kubeconform) run on them, so each profile
//! shape, a hard-rt domain, a device and audio, video and L2 outputs have
//! a rendered chart.
//!
//! `MFDK_BLESS=1 cargo test` rewrites them.

use mfdk::{
    Audio, Backend, Component, Data, Describe, Device, Domain, Exec, Geometry, Identity, In, Mode,
    Nmos, Out, Platform, Profile, Rate, Video,
};
use mfdk_chart::{Options, render};
use mfdk_describe::descriptor::descriptor;
use mfdk_describe::jcs;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(mfdk::Parameters, Clone, PartialEq, Debug)]
pub struct Config {
    /// Gain in 1/256 dB.
    #[mfdk(change = key, default = 0)]
    pub gain: i32,
}

#[derive(mfdk::Commands, Clone, PartialEq, Debug)]
pub enum Cmd {
    /// Set the gain.
    #[mfdk(name = "set_gain", keys = ["/gain"])]
    SetGain { gain: i32 },
}

#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct State {
    pub gain: i32,
}

const TICK: Domain = Domain::new("tick");

// `Function` by hand: `#[mfdk::function]` adds a descriptor test that
// compares with files beside the crate, which these fixtures have none of.
macro_rules! fixture {
    ($m:ident::$ty:ident, $name:literal, |$d:ident| $body:block) => {
        mod $m {
            use super::*;

            pub struct $ty;

            impl mfdk::Function for $ty {
                const NAME: &'static str = $name;
                const COMPUTE_VERSION: u32 = 1;
            }

            impl Component for $ty {
                type Config = Config;
                type Command = Cmd;
                type State = State;

                fn describe($d: &mut Describe) $body
            }
        }
        use $m::$ty;
    };
}

fixture!(single::Single, "single", |d| {
    d.profile(Profile::singleton());
    d.domain(TICK).rate(Rate::lit(50, 1)).compute_us(1_000);
    d.output(Out::<Data>::new("status"))
        .domain(TICK)
        .format("video/smpte291")
        .identity(Identity::L3);
});

fixture!(gain::Gain, "gain", |d| {
    d.profile(Profile::lockstep()).replicas(3, 3..=5);
    d.domain(TICK)
        .rate(Rate::lit(48_000, 1))
        .block(48)
        .execution(Exec::HardRt)
        .compute_us(200);
    d.input(In::<Audio>::new("in")).formats(["audio/float32"]);
    d.output(Out::<Audio>::new("out"))
        .domain(TICK)
        .format("audio/float32")
        .identity(Identity::L3)
        .geometry(Geometry::audio(2.into()));
});

fixture!(choice::Choice, "choice", |d| {
    d.profile(Profile::per_booking(Mode::Lockstep));
    d.nmos(Nmos::on());
    d.domain(TICK).rate(Rate::lit(25, 1)).compute_us(1_000);
    d.output(Out::<Data>::new("score"))
        .domain(TICK)
        .format("video/smpte291")
        .identity(Identity::L2)
        .nmos_sender();
});

fixture!(detector::Detector, "detector", |d| {
    d.profile(Profile::per_booking(Mode::TwoPlusWitness).persistent());
    d.domain(TICK)
        .rate(Rate::lit(50, 1))
        .depth(2)
        .compute_us(1_000);
    d.output(Out::<Video>::new("boxes"))
        .domain(TICK)
        .format("video/v210")
        .identity(Identity::L2)
        .geometry(Geometry::video(1920.into(), 1080.into()));
    d.device(
        Device::new("example.com/accelerator", 1).backend(Backend::Accelerator {
            kind: "gpu".into(),
            arch: "gen9".into(),
        }),
    );
    d.platforms(&[Platform::LinuxAmd64], "the accelerator's driver");
});

fixture!(pair::Pair, "pair", |d| {
    d.profile(Profile::lockstep().witness().default(Mode::TwoPlusWitness));
    d.domain(TICK).rate(Rate::lit(50, 1)).compute_us(1_000);
    d.output(Out::<Video>::new("program"))
        .domain(TICK)
        .format("video/v210")
        .identity(Identity::L3)
        .geometry(Geometry::video(1280.into(), 720.into()));
});

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn descriptors() -> Vec<(&'static str, Vec<u8>)> {
    let bytes = |v: Value| jcs::to_vec(&v).unwrap();
    let timecode = std::fs::read(root().join("examples/timecode/mfdk.descriptor.json")).unwrap();
    vec![
        ("single", bytes(descriptor::<Single>().unwrap())),
        ("gain", bytes(descriptor::<Gain>().unwrap())),
        ("choice", bytes(descriptor::<Choice>().unwrap())),
        ("detector", bytes(descriptor::<Detector>().unwrap())),
        ("pair", bytes(descriptor::<Pair>().unwrap())),
        ("timecode", timecode),
    ]
}

fn options(name: &str) -> Options {
    Options {
        version: "1.0.0".into(),
        image: format!("ghcr.io/qvest-digital/mfdk-example-{name}:1.0.0"),
    }
}

#[test]
fn fixture_charts_are_current() {
    let bless = std::env::var_os("MFDK_BLESS").is_some_and(|v| v == "1");
    let mut stale = Vec::new();
    for (name, d) in descriptors() {
        let dir = root().join("chart/fixtures").join(name);
        for (path, text) in render(&d, &options(name)).unwrap().files {
            let file = dir.join(path);
            if bless {
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(&file, &text).unwrap();
            } else if std::fs::read_to_string(&file).ok().as_deref() != Some(text.as_str()) {
                stale.push(file.display().to_string());
            }
        }
    }
    assert!(
        stale.is_empty(),
        "stale, rewrite with MFDK_BLESS=1: {stale:?}"
    );
}

/// The schema of each chart's values, and the values it validates.
fn charts() -> Vec<(&'static str, Value, Value)> {
    descriptors()
        .into_iter()
        .map(|(name, d)| {
            let chart = render(&d, &options(name)).unwrap();
            let schema: Value = serde_json::from_str(&chart.files["values.schema.json"]).unwrap();
            let values = mfdk_chart::values(&d, &options(name).image).unwrap();
            (name, schema, values)
        })
        .collect()
}

#[test]
fn only_the_keys_that_tell_offered_modes_apart_are_rendered() {
    let keys = |schema: &Value| -> Vec<String> {
        schema["properties"]["redundancy"]["properties"]
            .as_object()
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default()
    };
    let expected = [
        ("single", vec![]),
        ("gain", vec![]),
        ("choice", vec!["enabled"]),
        ("detector", vec!["enabled"]),
        ("pair", vec!["witness"]),
        ("timecode", vec!["enabled", "witness"]),
    ];
    for ((name, schema, values), (want_name, want)) in charts().iter().zip(expected) {
        assert_eq!(*name, want_name);
        assert_eq!(keys(schema), want, "{name}");
        assert_eq!(
            values.get("redundancy").is_some(),
            !want.is_empty(),
            "{name}"
        );
    }
    let defaults: Vec<Value> = charts()
        .into_iter()
        .map(|(_, _, v)| v["redundancy"].clone())
        .collect();
    assert_eq!(defaults[3], json!({"enabled": false}));
    assert_eq!(defaults[4], json!({"witness": true}));
    assert_eq!(defaults[5], json!({"enabled": false, "witness": false}));
}

#[test]
fn the_schema_is_closed_and_pins_the_descriptor() {
    for (name, schema, values) in charts() {
        let v = jsonschema::draft7::new(&schema).unwrap();
        assert!(
            v.is_valid(&values),
            "{name}: {:?}",
            v.iter_errors(&values).next()
        );
        let refused = |path: &str, value: Value| {
            let mut bad = values.clone();
            *bad.pointer_mut(path)
                .unwrap_or_else(|| panic!("{name}: {path}")) = value;
            assert!(!v.is_valid(&bad), "{name}: {path} accepted");
        };
        let mut unknown = values.clone();
        unknown["replicas"] = json!(3);
        assert!(!v.is_valid(&unknown), "{name}: an unknown key accepted");
        refused("/mfdk/descriptorDigest", json!("sha256:00"));
        refused("/mfdk/chartContract", json!("0.0.1"));
        refused("/replicaCount", json!(2));
        let mut config = values["config"].clone();
        config["unknown"] = json!(1);
        refused("/config", config);
    }
}

#[test]
fn replica_counts_follow_the_profile() {
    for (name, schema, _) in charts() {
        let counts = &schema["properties"]["replicaCount"]["enum"];
        let n = &schema["properties"]["mfdk"]["properties"]["replicas"];
        match name {
            "gain" => {
                assert_eq!(*counts, json!([0, 1, 3, 5]));
                assert_eq!(n["enum"], json!([3, 5]));
            }
            "single" | "detector" => {
                assert_eq!(*counts, json!([0, 1]));
                assert!(n.is_null(), "{name}");
            }
            _ => {
                assert_eq!(*counts, json!([0, 1]), "{name}");
                assert_eq!(n["enum"], json!([3, 5, 7]), "{name}");
            }
        }
    }
}

#[test]
fn derived_figures_follow_the_descriptor() {
    let all = charts();
    let get = |name: &str| all.iter().find(|c| c.0 == name).unwrap().2["mfdk"].clone();
    // 1 MiB of state: a 12 MiB store bound, twice that as the volume.
    assert_eq!(
        get("single")["memory"],
        json!({"ringsMiB": 1, "heapMiB": 10, "storeMiB": 24})
    );
    // 11 grains of 1080p v210 (5120 bytes a line) plus a tenth.
    assert_eq!(get("detector")["memory"]["ringsMiB"], json!(64));
    assert_eq!(
        get("detector")["outputs"],
        json!([{"name": "boxes", "preference": "Ordered", "skewBudget": "60.4ms"}])
    );
    assert_eq!(get("detector")["arch"], json!("amd64"));
    assert_eq!(
        get("detector")["devices"],
        json!([{"resource": "example.com/accelerator", "count": 1, "arch": "gen9"}])
    );
    assert_eq!(
        get("pair")["outputs"][0]["preference"],
        json!("FirstArrival")
    );
    assert_eq!(
        get("gain")["outputs"][0],
        json!({"name": "out", "preference": "Ordered"})
    );
    assert_eq!(get("gain")["hardRtDomains"], json!(1));
    assert_eq!(get("choice")["outputs"][0]["skewBudget"], json!("60.4ms"));
    assert!(get("timecode").get("arch").is_none());
}
