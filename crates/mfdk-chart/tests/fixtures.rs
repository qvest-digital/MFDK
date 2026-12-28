//! The function charts under `chart/fixtures/`, generated from the
//! declarations below and from the timecode example's descriptor. The
//! chart tests (helm-unittest, kubeconform) run on them, so each profile
//! shape, a hard-rt domain, a device and audio, video and L2 outputs have
//! a rendered chart.
//!
//! `MFDK_BLESS=1 cargo test` rewrites them.

use mfdk::{
    Arch, Audio, Backend, Caps, Component, Data, Describe, Device, Domain, Exec, Expr, Geometry,
    Identity, In, Mode, Nmos, Out, OutFamily, Platform, Profile, Rate, StateClass, Video,
};
use mfdk_chart::{CONTRACT, Options, render};
use mfdk_describe::declare::Rational;
use mfdk_describe::descriptor::descriptor;
use mfdk_describe::jcs;
use mfdk_describe::timing::Latency;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(mfdk::Parameters, Clone, PartialEq, Debug)]
pub struct Config {
    /// Gain in 1/256 dB.
    #[mfdk(change = key, default = 0)]
    pub gain: i32,
    /// Audio channels.
    #[mfdk(change = breaking, default = 2, range = 1..=16)]
    pub channels: u16,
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
const SOURCE: In<Video> = In::new("source");

// `Function` by hand: `#[mfdk::function]` adds a descriptor test that
// compares with files beside the crate, which these fixtures have none of.
macro_rules! fixture {
    ($m:ident::$ty:ident, $name:literal, |$d:ident| $body:block) => {
        mod $m {
            use super::*;

            #[derive(Default, mfdk::Snapshot)]
            pub struct $ty;

            impl mfdk::Function for $ty {
                const NAME: &'static str = $name;
                const COMPUTE_VERSION: u32 = 1;
                fn mfdk_snapshot() -> bool {
                    true
                }
            }

            impl Component for $ty {
                type Config = Config;
                type Command = Cmd;
                type State = State;
                type Params = ();

                fn describe($d: &mut Describe) $body

                fn reduce(
                    _: &mut Self::State,
                    _: &Self::Command,
                    _: &mfdk::ApplyCtx<'_, Self::Config>,
                ) -> Result<(), mfdk::Reject> {
                    Ok(())
                }

                fn derive(_: &Self::State, _: &Self::Config) {}
                fn process(&mut self, _: &mut mfdk::Tick<'_>, _: &()) -> mfdk::Outcome { mfdk::Outcome::Write }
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

fixture!(trio::Trio, "trio", |d| {
    d.profile(Profile::lockstep()).replicas(3, 3..=5);
    d.state_class(StateClass::Unbounded)
        .signal_state_max_bytes(1 << 20);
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
        .geometry(Geometry::audio(Expr::param(Config::CHANNELS)));
});

fixture!(choice::Choice, "choice", |d| {
    d.profile(Profile::per_booking(Mode::Lockstep));
    d.state_class(StateClass::Unbounded)
        .signal_state_max_bytes(1 << 20);
    d.nmos(Nmos::on());
    d.domain(TICK)
        .rate(Rate::lit(25, 1))
        .execution(Exec::HardRt)
        .compute_us(1_000);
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
            arch: Arch::lit("gen9"),
        }),
    );
    d.platforms(&[Platform::LinuxAmd64], "the accelerator's driver");
    d.secret("license", &["key"]);
});

fixture!(pair::Pair, "pair", |d| {
    d.profile(Profile::lockstep().witness().default(Mode::TwoPlusWitness));
    d.domain(TICK).rate(Rate::lit(50, 1)).compute_us(1_000);
    d.output(Out::<Video>::new("program"))
        .domain(TICK)
        .format("video/v210")
        .identity(Identity::L3)
        .geometry(Geometry::video(1280.into(), 720.into()));
    d.input(SOURCE)
        .formats(["video/v210"])
        .caps(Caps::video(["video/v210"]).frame(1920, 1080));
    d.output(OutFamily::<Video>::new("aux", "^aux-[0-9]$"))
        .domain(TICK)
        .format("video/v210")
        .identity(Identity::L3)
        .geometry(Geometry::follow(SOURCE));
});

#[test]
fn a_ring_without_a_size_bound_is_refused() {
    // describe refuses a follow without a frame cap; a descriptor written
    // by another tool can still hold one.
    let mut d = descriptor::<Pair>().unwrap();
    let caps = &mut d["components"][0]["inputs"][0]["caps"];
    caps.as_object_mut().unwrap().remove("frame").unwrap();
    let e = render(&jcs::to_vec(&d).unwrap(), &options("pair")).expect_err("refused");
    assert_eq!(
        e.to_string(),
        "the output \"aux\" follows the input source, whose caps give no frame to size its ring by"
    );
}

// A v210a grain carries a key plane after the v210 one: at 1920 pixels a
// key line of 640 words, 2560 bytes, beside the 5120 of the fill line.
#[test]
fn a_v210a_ring_holds_the_key_plane() {
    let mut d = descriptor::<Detector>().unwrap();
    d["components"][0]["outputs"][0]["format"] = json!("video/v210a");
    let values = mfdk_chart::values(&jcs::to_vec(&d).unwrap(), &options("detector").image).unwrap();
    // 11 grains of 1080 lines of 7680 bytes.
    assert_eq!(values["mfdk"]["outputs"][0]["ringBytes"], json!(91_238_400));
}

#[test]
fn a_ring_past_64_bits_is_refused() {
    let mut d = descriptor::<Detector>().unwrap();
    // 4e9 x 4e9 pixels, the range of a u32 side, is 4.3e19 bytes.
    d["components"][0]["outputs"][0]["geometry"]["width"] = json!(4_000_000_000_u64);
    d["components"][0]["outputs"][0]["geometry"]["height"] = json!(4_000_000_000_u64);
    let e = render(&jcs::to_vec(&d).unwrap(), &options("detector")).expect_err("refused");
    assert!(e.to_string().contains("overflows 64 bits"), "{e}");
}

#[test]
fn rings_hold_at_every_allowed_rate() {
    let rate = |n: u64| json!({"numerator": n, "denominator": 1});
    let mut d = descriptor::<Detector>().unwrap();
    d["parameters"]["frame_rate"] = json!({
        "rational": {"rates": [rate(50), rate(60)]},
        "default": rate(60),
        "change": "breaking",
    });
    d["components"][0]["domains"]["tick"]["rate"] = json!({"param": "frame_rate"});
    let image = options("detector").image;
    let values = mfdk_chart::values(&jcs::to_vec(&d).unwrap(), &image).unwrap();
    // 13 grains of 1080p v210 at 60/1.
    assert_eq!(
        values["mfdk"]["outputs"][0],
        json!({"name": "boxes", "ringBytes": 71_884_800, "preference": "Ordered", "skewBudget": "40ms"})
    );
    d["parameters"]["frame_rate"]["rational"] = json!({});
    let e = mfdk_chart::values(&jcs::to_vec(&d).unwrap(), &image).expect_err("refused");
    assert_eq!(
        e.to_string(),
        "the rate parameter frame_rate declares no allowed rates, so the output rings have no \
         rate to be sized at"
    );
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn descriptors() -> Vec<(&'static str, Vec<u8>)> {
    let bytes = |v: Value| jcs::to_vec(&v).unwrap();
    let timecode = std::fs::read(root().join("examples/timecode/mfdk.descriptor.json")).unwrap();
    vec![
        ("single", bytes(descriptor::<Single>().unwrap())),
        ("trio", bytes(descriptor::<Trio>().unwrap())),
        ("choice", bytes(descriptor::<Choice>().unwrap())),
        ("detector", bytes(descriptor::<Detector>().unwrap())),
        ("pair", bytes(descriptor::<Pair>().unwrap())),
        ("timecode", timecode),
    ]
}

// A chart refuses the image of a function with another descriptor.
#[test]
fn a_fixture_named_as_an_example_is_its_chart() {
    for (name, d) in descriptors() {
        let example = root().join(format!("examples/{name}/mfdk.descriptor.json"));
        if example.exists() {
            assert!(std::fs::read(example).unwrap() == d, "{name}");
        }
    }
}

/// The library chart in this repository is version 0.0.0 between
/// releases, so the fixtures are generated against that contract whatever
/// the crate's version.
fn pinned(text: String) -> String {
    text.replace(&format!("\"{CONTRACT}\""), "\"0.0.0\"")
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
    let mut files = Vec::new();
    for (name, d) in descriptors() {
        let dir = root().join("chart/fixtures").join(name);
        for (path, text) in render(&d, &options(name)).unwrap().files {
            files.push((dir.join(path), pinned(text)));
        }
    }
    for (file, text) in files {
        {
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
        ("trio", vec![]),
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
        // A platform sets top-level keys of its own on every chart it
        // installs; below a key the chart reads, an unknown key is refused.
        let mut platform = values.clone();
        platform["replicas"] = json!(3);
        assert!(v.is_valid(&platform), "{name}: a top-level key refused");
        for key in ["redundancy", "witness", "nmos"] {
            if values.get(key).is_none() {
                let mut offered = values.clone();
                offered[key] = json!({});
                assert!(!v.is_valid(&offered), "{name}: {key} accepted");
            }
        }
        let mut mfdk = values["mfdk"].clone();
        mfdk["unknown"] = json!(1);
        refused("/mfdk", mfdk);
        let mut gate = values["mfdk"]["rollGate"].clone();
        gate["unknown"] = json!(1);
        refused("/mfdk/rollGate", gate);
        let mut rt = values["rt"].clone();
        rt["unknown"] = json!(1);
        refused("/rt", rt);
        refused("/mfdk/descriptorDigest", json!("sha256:00"));
        refused("/mfdk/chartContract", json!("0.0.1"));
        refused("/replicaCount", json!(2));
        // The runtime refuses an entry of another type or without a port.
        let entry = json!({"direction": "Input", "port": "in", "type": "MxlFlow", "id": "f"});
        let mut configured = values.clone();
        configured["mfdk"]["io"] = json!([entry]);
        assert!(v.is_valid(&configured), "{name}: a flow refused");
        let mut stream = entry.clone();
        stream["type"] = json!("Stream");
        refused("/mfdk/io", json!([stream]));
        let mut unnamed = entry;
        unnamed.as_object_mut().unwrap().remove("port");
        refused("/mfdk/io", json!([unnamed]));
        let mut config = values["config"].clone();
        config["unknown"] = json!(1);
        refused("/config", config);
    }
}

#[test]
fn replica_counts_follow_the_profile() {
    for (name, schema, _) in charts() {
        let counts = &schema["properties"]["replicaCount"]["enum"];
        let n = &schema["properties"]["mfdk"]["properties"]["component"]["properties"]["replicas"];
        match name {
            "trio" => {
                assert_eq!(*counts, json!([0, 1, 3, 5]));
                assert_eq!(n["enum"], json!([3, 5]));
            }
            "single" | "detector" => {
                assert_eq!(*counts, json!([0, 1]));
                assert!(n.is_null(), "{name}");
            }
            _ => {
                assert_eq!(*counts, json!([0, 1, 3, 5, 7]), "{name}");
                assert_eq!(n["enum"], json!([3, 5, 7]), "{name}");
            }
        }
    }
}

// The merge waits half the skew budget for the member it prefers, and a
// reader's margin has to cover all of that wait.
#[test]
fn a_reader_counts_the_whole_wait_of_an_ordered_merge() {
    let reader = Latency {
        rate: Rational::new(50, 1),
        block: 1,
        depth: 1,
        compute: 0,
        guard: 6_000_000,
        discrete: true,
    };
    let counted = reader.upstream_margin(true) - reader.upstream_margin(false);
    let mut ordered = vec![];
    for (name, _, values) in charts() {
        for out in values["mfdk"]["outputs"].as_array().unwrap() {
            if out["preference"] == "Ordered" {
                // The platform's own default is 40 ms.
                let budget = out["skewBudget"].as_str().unwrap_or("40ms");
                let ms: f64 = budget.strip_suffix("ms").unwrap().parse().unwrap();
                assert_eq!((ms / 2.0 * 1e6) as u64, counted, "{name}");
                ordered.push(name);
            }
        }
    }
    assert_eq!(ordered, ["trio", "choice", "detector"]);
}

#[test]
fn derived_figures_follow_the_descriptor() {
    let all = charts();
    let get = |name: &str| all.iter().find(|c| c.0 == name).unwrap().2["mfdk"].clone();
    // 1 MiB of state: a 12 MiB store bound, twice that as the volume.
    assert_eq!(
        get("single")["memory"],
        json!({"heapMiB": 10, "storeMiB": 24})
    );
    // 11 grains of 1080p v210, 5120 bytes a line.
    assert_eq!(
        get("detector")["outputs"],
        json!([{"name": "boxes", "ringBytes": 60_825_600, "preference": "Ordered", "skewBudget": "40ms"}])
    );
    // A family following a 1080p input takes the input's largest frame.
    assert_eq!(
        get("pair")["outputs"][1],
        json!({"name": "aux", "ringBytes": 60_825_600, "pattern": "^aux-[0-9]$", "preference": "FirstArrival"})
    );
    assert_eq!(get("detector")["arch"], json!("amd64"));
    assert_eq!(
        get("detector")["devices"],
        json!([{"resource": "example.com/accelerator", "count": 1}])
    );
    assert_eq!(
        get("pair")["outputs"][0]["preference"],
        json!("FirstArrival")
    );
    // 9601 samples of 16 channels, the top of the channel parameter's
    // range rather than its default of 2.
    assert_eq!(
        get("trio")["outputs"][0],
        json!({"name": "out", "ringBytes": 614_464, "preference": "Ordered", "skewBudget": "40ms"})
    );
    assert_eq!(
        get("trio")["component"],
        json!({"name": "trio", "replicas": 3})
    );
    assert_eq!(get("detector")["component"], json!({"name": "detector"}));
    assert_eq!(get("trio")["hardRtDomains"], json!(1));
    assert_eq!(get("choice")["outputs"][0]["skewBudget"], json!("40ms"));
    // 13 data grains at 60/1, the fastest allowed rate, not 11 at the
    // default of 50/1.
    assert_eq!(get("timecode")["outputs"][0]["ringBytes"], json!(53_248));
    assert!(get("timecode").get("arch").is_none());
}

// The chart is all a team reads to configure an instance, so every key it
// reads says what it does, in the schema and as a comment in values.yaml.
// The parameters' descriptions are the function's own.
#[test]
fn every_key_the_chart_reads_is_described() {
    fn walk(schema: &Value, path: &str, missing: &mut Vec<String>) {
        for (k, v) in schema["properties"].as_object().into_iter().flatten() {
            let at = if path.is_empty() {
                k.clone()
            } else {
                format!("{path}.{k}")
            };
            if v.is_boolean() || v.get("const").is_some() || path == "config" {
                continue;
            }
            if v["description"].as_str().is_none_or(str::is_empty) {
                missing.push(at.clone());
            }
            walk(v, &at, missing);
        }
    }
    for (name, d) in descriptors() {
        let chart = render(&d, &options(name)).unwrap();
        let schema: Value = serde_json::from_str(&chart.files["values.schema.json"]).unwrap();
        let mut missing = Vec::new();
        walk(&schema, "", &mut missing);
        assert!(missing.is_empty(), "{name}: {missing:?}");
        let values = &chart.files["values.yaml"];
        assert!(
            values.contains("# The engine image.\nimage: "),
            "{name}: {values}"
        );
    }
}
