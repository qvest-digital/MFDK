//! The start checks of a singleton instance: each refuses the start with
//! exit 78 and names its cause, before anything is opened.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use mfdk::__private::mfdk_describe::descriptor::{lock, pins, sha256};
use mfdk::__private::mfdk_describe::jcs;
use mfdk::__private::mfdk_describe::key::ExtensionPin;
use mfdk::{
    Audio, Caps, Component, Data, Describe, Domain, Extension, Function, Identity, In, InFamily,
    InputFlows, Mode, Out, OutFamily, Plan, Profile, Rate, Refuse, StateClass,
};
use mfdk_runtime::exit::{Exit, REFUSED};
use mfdk_runtime::start::{Booked, Booking, CONTRACT, MXL_DOMAIN, check, descriptor_bytes};
use serde_json::{Value, json};

const OUT: Out<Data> = Out::new("out");
const TICK: Domain = Domain::new("tick");

#[derive(mfdk::Parameters, Clone)]
pub struct Config {
    #[mfdk(change = roll, default = false)]
    pub refuse: bool,
}

#[derive(mfdk::Commands, Clone)]
pub enum Cmd {
    #[mfdk(name = "nudge", keys = ["/at"])]
    Nudge { by: u8 },
}

#[derive(mfdk::State, Clone)]
#[mfdk(version = 1)]
pub struct St {
    pub at: u8,
}

/// A component over `Config` whose `describe` adds `more` to one data
/// output on a 50/1 domain, and whose `plan` is `plan`, unless given one
/// that refuses an instance with `refuse` set.
macro_rules! component {
    ($name:ident, $more:expr) => {
        component!($name, $more, |config: &Config, _: &InputFlows| {
            if config.refuse {
                Err(Refuse::new("refused"))
            } else {
                Ok(Plan::default())
            }
        });
    };
    ($name:ident, $more:expr, $plan:expr) => {
        pub struct $name;
        impl Function for $name {
            const NAME: &'static str = "fixture";
            const COMPUTE_VERSION: u32 = 1;
        }
        impl Component for $name {
            type Config = Config;
            type Command = Cmd;
            type State = St;
            type Params = ();
            fn reduce(
                _: &mut Self::State,
                _: &Self::Command,
                _: &mfdk::ApplyCtx<'_, Self::Config>,
            ) -> Result<(), mfdk::Reject> {
                Ok(())
            }
            fn derive(_: &Self::State, _: &Self::Config) {}
            fn process(&mut self, _: &mut mfdk::Tick<'_>, _: &()) -> mfdk::Outcome {
                mfdk::Outcome::Write
            }
            fn describe(d: &mut Describe) {
                d.domain(TICK).rate(Rate::lit(50, 1)).compute_us(1_000);
                d.output(OUT)
                    .domain(TICK)
                    .format("video/smpte291")
                    .identity(Identity::L3);
                ($more)(d)
            }
            fn plan(config: &Config, flows: &InputFlows) -> Result<Plan, Refuse> {
                ($plan)(config, flows)
            }
        }
    };
}

component!(Singleton, |_: &mut Describe| {});
component!(Pinned, |d: &mut Describe| {
    d.extension(Extension::new("dsp").version("1.0.0"));
});
component!(Lockstep, |d: &mut Describe| {
    d.profile(Profile::lockstep());
});
component!(Ahead, |d: &mut Describe| {
    d.domain(TICK).ahead_ms(40);
    d.profile(Profile::per_booking(Mode::Lockstep));
});
component!(TwoW, |d: &mut Describe| {
    d.profile(Profile::per_booking(Mode::TwoPlusWitness));
});
component!(WithInput, |d: &mut Describe| {
    d.input(In::<Data>::new("in")).formats(["video/smpte291"]);
});
const MICS: InFamily<Audio> = InFamily::new("mics", "^mic-[0-9]$");
// Caps for the sweep's instances, which have no members, and none once a
// member is configured.
component!(
    PlannedByMembers,
    |d: &mut Describe| {
        d.input(MICS).formats(["audio/float32"]).caps_from_plan();
    },
    |_: &Config, flows: &InputFlows| {
        let caps = Caps::audio(["audio/float32"]).channels(2);
        Ok(if flows.members(MICS).is_empty() {
            Plan::default().caps(MICS, caps)
        } else {
            Plan::default()
        })
    }
);
component!(WithFamily, |d: &mut Describe| {
    d.output(OutFamily::<Data>::new("aux", "^aux-[0-9]$"))
        .domain(TICK)
        .format("video/smpte291")
        .identity(Identity::L3);
});

/// What the chart and the image hand a process of `F`: its environment
/// and its files.
struct Pod {
    env: BTreeMap<&'static str, String>,
    files: BTreeMap<PathBuf, Vec<u8>>,
}

impl Pod {
    fn of<F: Component>() -> Pod {
        let (_, bytes) = descriptor_bytes::<F>().unwrap();
        let extensions = mfdk_runtime::start::extensions::<F>();
        let pins = pins(&extensions, Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
        let lock = jcs::to_vec(&lock(&bytes, &pins).unwrap()).unwrap();
        let mut pod = Pod {
            env: BTreeMap::from([
                ("MFDK_DESCRIPTOR_DIGEST", sha256(&bytes)),
                ("MFDK_CHART_CONTRACT", CONTRACT.to_owned()),
                ("MFDK_MODE", "1".to_owned()),
                ("MFDK_CONFIG", "/config".to_owned()),
                ("MFDK_LOCK", "/lock.json".to_owned()),
            ]),
            files: BTreeMap::from([(PathBuf::from("/lock.json"), lock)]),
        };
        pod.write(
            "parameters.json",
            json!({"redundancy": {"enabled": false, "witness": false}}),
        );
        pod.write("io.json", json!([port("Output", "out")]));
        pod
    }

    fn write(&mut self, name: &str, json: Value) {
        let path = Path::new("/config").join(name);
        self.files.insert(path, json.to_string().into_bytes());
    }

    fn check<F: Component>(&self) -> Result<Booking<F>, Exit> {
        check::<F>(
            |name| self.env.get(name).cloned(),
            |path| {
                self.files
                    .get(path)
                    .cloned()
                    .ok_or_else(|| io::ErrorKind::NotFound.into())
            },
        )
    }
}

/// An `io.json` entry of an MXL port.
fn port(direction: &str, name: &str) -> Value {
    json!({"direction": direction, "port": name, "type": "MxlFlow", "id": format!("{name}-flow")})
}

/// The start was refused with exit 78, for a cause naming `why`.
// A content-affecting extension the lock pins at the version the binary
// links starts, and the instance carries its pin; a lock that pins it at
// another version, or not at all, or pins one the binary links no
// version of, is refused before anything runs.
#[test]
fn a_lock_pins_the_extension_version_the_binary_links() {
    let mut pod = Pod::of::<Pinned>();
    let instance = pod.check::<Pinned>().unwrap();
    assert_eq!(instance.pins["dsp"].version, "1.0.0");
    let (_, bytes) = descriptor_bytes::<Pinned>().unwrap();
    let at = |version: &str| {
        let pin = ExtensionPin {
            version: version.into(),
            digest: None,
        };
        let pins = BTreeMap::from([("dsp".to_owned(), pin)]);
        jcs::to_vec(&lock(&bytes, &pins).unwrap()).unwrap()
    };
    for stale in [
        at("0.9.0"),
        jcs::to_vec(&lock(&bytes, &BTreeMap::new()).unwrap()).unwrap(),
    ] {
        pod.files.insert(PathBuf::from("/lock.json"), stale);
        refused(
            pod.check::<Pinned>(),
            "extension dsp is not pinned at 1.0.0, the version this binary links",
        );
    }
    let pin = ExtensionPin {
        version: "1.0.0".into(),
        digest: None,
    };
    let extra = BTreeMap::from([("dsp".to_owned(), pin.clone()), ("other".to_owned(), pin)]);
    let extra = jcs::to_vec(&lock(&bytes, &extra).unwrap()).unwrap();
    pod.files.insert(PathBuf::from("/lock.json"), extra);
    refused(
        pod.check::<Pinned>(),
        "pins extension other, which this binary links no version of",
    );
}

fn refused<F: Component>(checked: Result<Booking<F>, Exit>, why: &str) {
    let e = checked.err().expect("the start is refused");
    assert_eq!(e.code, REFUSED, "{}", e.message);
    assert!(e.message.contains(why), "{}", e.message);
}

/// An unbounded component whose type does not derive `Snapshot`.
pub struct Unsnapshotted;
impl Function for Unsnapshotted {
    const NAME: &'static str = "fixture";
    const COMPUTE_VERSION: u32 = 1;
}
impl Component for Unsnapshotted {
    type Config = Config;
    type Command = Cmd;
    type State = St;
    type Params = ();
    fn reduce(
        _: &mut Self::State,
        _: &Self::Command,
        _: &mfdk::ApplyCtx<'_, Self::Config>,
    ) -> Result<(), mfdk::Reject> {
        Ok(())
    }
    fn derive(_: &Self::State, _: &Self::Config) {}
    fn process(&mut self, _: &mut mfdk::Tick<'_>, _: &()) -> mfdk::Outcome {
        mfdk::Outcome::Write
    }
    fn describe(d: &mut Describe) {
        d.domain(TICK).rate(Rate::lit(50, 1)).compute_us(1_000);
        d.output(OUT)
            .domain(TICK)
            .format("video/smpte291")
            .identity(Identity::L3);
        d.state_class(StateClass::Unbounded)
            .signal_state_max_bytes(1 << 10);
    }
}

// A binary whose descriptor describe refuses, here an unbounded component
// that does not derive `Snapshot`, matches no chart: its start is refused
// before anything else is read.
#[test]
fn a_descriptor_describe_refuses_is_refused_at_start() {
    let pod = Pod::of::<Singleton>();
    refused(pod.check::<Unsnapshotted>(), "mfdk::Snapshot");
}

// The singleton instance the chart renders passes: the mode keys left out,
// every parameter at its value, each output at the flow id io.json gives.
#[test]
fn a_singleton_instance_starts() {
    let mut pod = Pod::of::<Singleton>();
    let instance = pod.check::<Singleton>().unwrap();
    assert_eq!(instance.values, json!({"refuse": false}));
    let out = Booked {
        name: "out".into(),
        id: "out-flow".into(),
        entry: 0,
        texts: Default::default(),
    };
    assert_eq!(instance.outputs, [out]);
    assert_eq!(instance.domain, Path::new(MXL_DOMAIN));
    pod.env.insert("MFDK_MXL_DOMAIN", "/elsewhere".to_owned());
    assert_eq!(
        pod.check::<Singleton>().unwrap().domain,
        Path::new("/elsewhere")
    );
}

// A chart that passes no digest or no mode is not one this binary was
// rendered for.
#[test]
fn an_unset_digest_or_mode_is_refused() {
    for name in ["MFDK_DESCRIPTOR_DIGEST", "MFDK_MODE"] {
        let mut pod = Pod::of::<Singleton>();
        pod.env.remove(name);
        refused(pod.check::<Singleton>(), &format!("{name} is not set"));
    }
}

// Mode 1 is a singleton, which a profile offering lockstep only does not
// run: its parameters select lockstep whatever the mode keys say.
#[test]
fn a_profile_without_a_singleton_is_refused() {
    refused(
        Pod::of::<Lockstep>().check::<Lockstep>(),
        "MFDK_MODE 1: parameters.json selects lockstep, MFDK_MODE n",
    );
}

impl Pod {
    /// The pod of engine `slot` of a set of `engines` in mode `mode`.
    fn engine(mut self, mode: &str, engines: u32, slot: &str) -> Pod {
        self.env.insert("MFDK_MODE", mode.to_owned());
        self.env.insert("MFDK_ENGINES", engines.to_string());
        self.env
            .insert("MFDK_STATEFULSET", "rel-fixture".to_owned());
        self.env
            .insert("MFDK_POD_NAME", format!("rel-fixture-{slot}"));
        let redundancy = json!({"enabled": true, "witness": mode == "2w"});
        self.write("parameters.json", json!({ "redundancy": redundancy }));
        self
    }
}

// A lockstep engine runs as the slot its pod name gives, within the set
// size the profile allows, its store bound to the instance's config hash.
#[test]
fn a_lockstep_engine_starts_as_its_slot() {
    let pod = Pod::of::<Lockstep>().engine("n", 3, "2");
    let r = pod.check::<Lockstep>().unwrap().replica.unwrap();
    assert_eq!((r.witness, r.engines, r.slot), (false, 3, 2));
    let again = pod.check::<Lockstep>().unwrap().replica.unwrap();
    assert_eq!(r.config_hash, again.config_hash);
    assert_ne!(r.config_hash, [0; 32]);
    let two_w = Pod::of::<TwoW>().engine("2w", 2, "1");
    let r = two_w.check::<TwoW>().unwrap().replica.unwrap();
    assert_eq!((r.witness, r.engines, r.slot), (true, 2, 1));
}

// The timing keys are the MFDK's: a breaking one binds the store as a
// breaking parameter does, and one the function does not offer refuses
// the start.
#[test]
fn the_timing_keys_enter_the_config_hash_and_only_offered_ones_start() {
    let base = Pod::of::<Lockstep>().engine("n", 3, "0");
    let hash = base
        .check::<Lockstep>()
        .unwrap()
        .replica
        .unwrap()
        .config_hash;
    let configured = |timing: serde_json::Value| {
        let mut pod = Pod::of::<Lockstep>().engine("n", 3, "0");
        let redundancy = json!({"enabled": true, "witness": false});
        pod.write(
            "parameters.json",
            json!({"redundancy": redundancy, "timing": timing}),
        );
        pod.check::<Lockstep>()
    };
    let raised = configured(json!({"raiseMs": 2})).unwrap();
    assert_eq!(raised.timing["raiseMs"], 2);
    assert_ne!(raised.replica.unwrap().config_hash, hash);
    let default = configured(json!({"raiseMs": 1})).unwrap();
    assert_eq!(default.replica.unwrap().config_hash, hash);
    refused(configured(json!({"aheadMs": 5})), "parameters.json: timing");
}

// A set writes no earlier than the clock in this version: an engine
// configured to write ahead is refused by the start check, before it
// starts its control plane, reaches a peer or reads the bootstrap marker,
// while a singleton takes the write-ahead and an engine at the clock
// starts.
#[test]
fn an_engine_configured_to_write_ahead_is_refused_before_its_set() {
    let engine = |ahead: u64| {
        let mut pod = Pod::of::<Ahead>().engine("n", 3, "1");
        let redundancy = json!({"enabled": true, "witness": false});
        let timing = json!({"aheadMs": ahead});
        pod.write(
            "parameters.json",
            json!({"redundancy": redundancy, "timing": timing}),
        );
        pod.check::<Ahead>()
    };
    let why = "a replicated set writes no earlier than the clock in this version";
    refused(engine(20), why);
    assert!(engine(0).unwrap().replica.is_some());
    let mut singleton = Pod::of::<Ahead>();
    let redundancy = json!({"enabled": false, "witness": false});
    singleton.write(
        "parameters.json",
        json!({"redundancy": redundancy, "timing": {"aheadMs": 20}}),
    );
    let started = singleton.check::<Ahead>().unwrap();
    assert_eq!(started.timing["aheadMs"], 20);
    assert!(started.replica.is_none());
}

// The input lateness histogram is off unless the parameters turn it on,
// a key only a function with inputs takes.
#[test]
fn the_input_lateness_histogram_is_off_unless_configured() {
    let configured = |metrics: serde_json::Value| {
        let mut pod = Pod::of::<WithInput>();
        pod.write(
            "io.json",
            json!([port("Output", "out"), port("Input", "in")]),
        );
        pod.write("parameters.json", json!({"metrics": metrics}));
        pod.check::<WithInput>()
    };
    let off = configured(serde_json::Value::Null).unwrap();
    assert!(!off.input_histogram);
    let on = configured(json!({"inputLatenessHistogram": true})).unwrap();
    assert!(on.input_histogram);
    refused(
        configured(json!({"other": true})),
        "parameters.json: metrics",
    );
    let mut pod = Pod::of::<Lockstep>().engine("n", 3, "0");
    pod.write(
        "parameters.json",
        json!({"redundancy": {"enabled": true, "witness": false}, "metrics": {"inputLatenessHistogram": true}}),
    );
    refused(pod.check::<Lockstep>(), "parameters.json: metrics");
}

// The mode is the one the instance's parameters select: a chart that
// passes another never starts.
#[test]
fn a_mode_other_than_the_parameters_select_is_refused() {
    let pod = Pod::of::<Lockstep>().engine("2w", 2, "0");
    refused(
        pod.check::<Lockstep>(),
        "MFDK_MODE 2w: parameters.json selects lockstep",
    );
    let mut pod = Pod::of::<TwoW>().engine("2w", 2, "0");
    pod.write("parameters.json", json!({"redundancy": {"enabled": false}}));
    refused(
        pod.check::<TwoW>(),
        "parameters.json selects singleton, MFDK_MODE 1",
    );
}

// Lockstep runs an odd count within the descriptor's replicas, 2 + W two
// engines; any other engine StatefulSet size is refused.
#[test]
fn a_set_size_the_profile_does_not_allow_is_refused() {
    for n in [1, 4, 9] {
        let pod = Pod::of::<Lockstep>().engine("n", n, "0");
        refused(
            pod.check::<Lockstep>(),
            "lockstep runs an odd count from 3 to 7",
        );
    }
    let pod = Pod::of::<TwoW>().engine("2w", 3, "0");
    refused(pod.check::<TwoW>(), "MFDK_ENGINES 3: 2 + W runs 2 engines");
}

// A pod that is not a slot of the set has no member flows the instance
// gives: past the engine count, or of another StatefulSet.
#[test]
fn a_slot_outside_the_set_is_refused() {
    let pod = Pod::of::<Lockstep>().engine("n", 3, "3");
    refused(
        pod.check::<Lockstep>(),
        "not a slot of the 3 engines of rel-fixture, so the instance gives it no member flows",
    );
    let mut pod = Pod::of::<Lockstep>().engine("n", 3, "0");
    pod.env.insert("MFDK_POD_NAME", "other-0".to_owned());
    refused(pod.check::<Lockstep>(), "MFDK_POD_NAME other-0");
}

// io.json is a list of MXL ports.
#[test]
fn an_io_json_of_other_ports_is_refused() {
    let mut pod = Pod::of::<Singleton>();
    pod.write("io.json", json!({"out": "out-flow"}));
    refused(pod.check::<Singleton>(), "io.json is not a list");
    let mut other = port("Output", "out");
    other["type"] = json!("Other");
    pod.write("io.json", json!([other]));
    refused(pod.check::<Singleton>(), "is not an MXL port");
}

// The texts io.json sets of an output flow reach the instance, each alone;
// an input takes none, and an empty one is refused rather than generated.
#[test]
fn an_output_takes_the_texts_io_json_sets() {
    let mut pod = Pod::of::<Singleton>();
    let mut out = port("Output", "out");
    out["label"] = json!("Studio 1");
    out["groupHint"] = json!("studio:Data");
    pod.write("io.json", json!([out]));
    let texts = &pod.check::<Singleton>().unwrap().outputs[0].texts;
    assert_eq!(texts.label.as_deref(), Some("Studio 1"));
    assert_eq!(texts.group_hint.as_deref(), Some("studio:Data"));
    for text in [json!(" "), json!(1)] {
        out["label"] = text;
        pod.write("io.json", json!([out]));
        refused(pod.check::<Singleton>(), "io.json: label of entry");
    }
    let mut input = port("Input", "in");
    input["label"] = json!("Studio 1");
    pod.write("io.json", json!([port("Output", "out"), input]));
    refused(pod.check::<Singleton>(), "io.json: label of entry");
}

// An input and the members of an output family are configured at the flow
// ids io.json gives them, in the descriptor's order, members byte-wise; a
// literal input left out or configured twice is refused.
#[test]
fn inputs_and_family_members_are_configured_once() {
    let configured = |name: &str, entry| Booked {
        name: name.into(),
        id: format!("{name}-flow"),
        entry,
        texts: Default::default(),
    };
    let mut pod = Pod::of::<WithInput>();
    refused(
        pod.check::<WithInput>(),
        "io.json configures input in 0 times, not once",
    );
    pod.write(
        "io.json",
        json!([port("Output", "out"), port("Input", "in")]),
    );
    let b = pod.check::<WithInput>().unwrap();
    assert_eq!(b.inputs, [configured("in", 0)]);
    let twice = json!([
        port("Output", "out"),
        port("Input", "in"),
        port("Input", "in")
    ]);
    pod.write("io.json", twice);
    refused(
        pod.check::<WithInput>(),
        "io.json configures input in 2 times, not once",
    );
    let mut pod = Pod::of::<WithFamily>();
    let members = json!([
        port("Output", "aux-1"),
        port("Output", "out"),
        port("Output", "aux-0")
    ]);
    pod.write("io.json", members);
    let b = pod.check::<WithFamily>().unwrap();
    assert_eq!(
        b.outputs,
        [
            configured("out", 0),
            configured("aux-0", 1),
            configured("aux-1", 1)
        ]
    );
    assert!(b.inputs.is_empty());
}

// The sweep checks only plans of instances without members. An instance's
// own plan that leaves an input declared caps_from_plan without caps is
// refused, rather than reading the input uncapped.
#[test]
fn a_plan_without_planned_caps_is_refused() {
    let mut pod = Pod::of::<PlannedByMembers>();
    pod.write(
        "io.json",
        json!([port("Output", "out"), port("Input", "mic-0")]),
    );
    refused(
        pod.check::<PlannedByMembers>(),
        "invalid input capabilities: plan gives this input no caps at `/components/0/inputs/0/caps`",
    );
}

// plan judges the instance's config, and its refusal names its reason.
#[test]
fn a_configuration_plan_refuses_is_refused() {
    let mut pod = Pod::of::<Singleton>();
    pod.write("parameters.json", json!({"refuse": true}));
    refused(
        pod.check::<Singleton>(),
        "plan refuses the configuration: refused",
    );
}
