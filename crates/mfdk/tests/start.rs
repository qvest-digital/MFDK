//! The start checks of a singleton booking: each refuses the start with
//! exit 78 and names its cause, before anything is opened.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use mfdk::__private::mfdk_describe::descriptor::{lock, sha256};
use mfdk::__private::mfdk_describe::jcs;
use mfdk::{
    Component, Data, Describe, Domain, Function, Identity, In, InputFlows, Out, OutFamily, Plan,
    Profile, Rate, Refuse,
};
use mfdk_runtime::exit::{Exit, REFUSED};
use mfdk_runtime::start::{Booking, CONTRACT, MXL_DOMAIN, check, descriptor_bytes};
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
    #[mfdk(name = "nudge", keys = ["/at"], affects = [OUT])]
    Nudge { by: u8 },
}

#[derive(mfdk::State, Clone)]
#[mfdk(version = 1)]
pub struct St {
    pub at: u8,
}

/// A component over `Config` whose `describe` adds `more` to one data
/// output on a 50/1 domain, and whose `plan` refuses a booking with
/// `refuse` set.
macro_rules! component {
    ($name:ident, $more:expr) => {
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
            fn plan(config: &Config, _: &InputFlows) -> Result<Plan, Refuse> {
                if config.refuse {
                    Err(Refuse::new("refused"))
                } else {
                    Ok(Plan::default())
                }
            }
        }
    };
}

component!(Singleton, |_: &mut Describe| {});
component!(Lockstep, |d: &mut Describe| {
    d.profile(Profile::lockstep());
});
component!(WithInput, |d: &mut Describe| {
    d.input(In::<Data>::new("in")).formats(["video/smpte291"]);
});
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
        let lock = jcs::to_vec(&lock(&bytes).unwrap()).unwrap();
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
fn refused<F: Component>(checked: Result<Booking<F>, Exit>, why: &str) {
    let e = checked.err().expect("the start is refused");
    assert_eq!(e.code, REFUSED, "{}", e.message);
    assert!(e.message.contains(why), "{}", e.message);
}

// The singleton booking the chart renders passes: the mode keys left out,
// every parameter at its value, each output at the flow id io.json gives.
#[test]
fn a_singleton_booking_starts() {
    let mut pod = Pod::of::<Singleton>();
    let booking = pod.check::<Singleton>().unwrap();
    assert_eq!(booking.values, json!({"refuse": false}));
    assert_eq!(booking.outputs, [("out".to_owned(), "out-flow".to_owned())]);
    assert_eq!(booking.domain, Path::new(MXL_DOMAIN));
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
// run.
#[test]
fn a_profile_without_a_singleton_is_refused() {
    refused(Pod::of::<Lockstep>().check::<Lockstep>(), "mode 1");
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

// This runtime runs outputs only: a booked input and a booked output
// family are refused, though the component declares them.
#[test]
fn an_input_or_an_output_family_is_refused() {
    let why = "books an input or an output family";
    let mut pod = Pod::of::<WithInput>();
    pod.write(
        "io.json",
        json!([port("Output", "out"), port("Input", "in")]),
    );
    refused(pod.check::<WithInput>(), why);
    let mut pod = Pod::of::<WithFamily>();
    pod.write(
        "io.json",
        json!([port("Output", "out"), port("Output", "aux-0")]),
    );
    refused(pod.check::<WithFamily>(), why);
}

// plan judges the booking's config, and its refusal names its reason.
#[test]
fn a_booking_plan_refuses_is_refused() {
    let mut pod = Pod::of::<Singleton>();
    pod.write("parameters.json", json!({"refuse": true}));
    refused(
        pod.check::<Singleton>(),
        "plan refuses the booking: refused",
    );
}
