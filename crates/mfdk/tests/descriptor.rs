//! The descriptor of a component and the check of its committed files.

use mfdk::__private::mfdk_describe::codec::Error;
use mfdk::__private::mfdk_describe::declare::{AsValue, Vocabulary};
use mfdk::__private::mfdk_describe::descriptor::{self, check, check_lock};
use mfdk::__private::mfdk_describe::vocab::{Field, IntKind, Type};
use mfdk::{
    Component, Data, Describe, Domain, Exec, Function, Identity, Mode, Nmos, Out, Profile, Rate,
    Rational, State, StateClass,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Command;

const OUT: Out<Data> = Out::new("out");
const TICK: Domain = Domain::new("tick");

#[derive(mfdk::Parameters, Clone)]
pub struct Config {
    #[mfdk(change = breaking, default = "50/1")]
    pub rate: Rational,
}

#[derive(mfdk::Commands, Clone)]
pub enum Cmd {
    #[mfdk(name = "nudge", keys = ["/at"], affects = [OUT])]
    Nudge { by: u8 },
}

#[derive(mfdk::State, Clone, Copy)]
pub struct Point {
    pub x: u8,
}

#[derive(mfdk::State, Clone)]
#[mfdk(version = 1)]
pub struct St {
    pub at: Point,
    pub last: Option<Point>,
}

/// A component named `fixture` over `Config` and `Cmd`, with the state
/// type and `describe` a test gives.
macro_rules! component {
    ($name:ident, $state:ty, $describe:expr) => {
        pub struct $name;
        impl Function for $name {
            const NAME: &'static str = "fixture";
            const COMPUTE_VERSION: u32 = 1;
        }
        impl Component for $name {
            type Config = Config;
            type Command = Cmd;
            type State = $state;
            fn describe(d: &mut Describe) {
                ($describe)(d)
            }
        }
    };
}

fn base(d: &mut Describe) {
    d.domain(TICK).rate(Rate::param(Config::RATE)).compute_ms(1);
    d.output(OUT)
        .domain(TICK)
        .format("video/smpte291")
        .identity(Identity::L3);
}

component!(Plain, St, base);

#[test]
fn nested_structs_render_once_as_named_references() {
    let d = descriptor::descriptor::<Plain>().unwrap();
    let component = &d["components"][0];
    assert_eq!(
        component["state"]["type"],
        json!({"struct": {
            "at": {"ref": "Point", "default": {"x": 0}},
            "last": {"option": {"ref": "Point"}, "default": null},
        }})
    );
    assert_eq!(
        d["types"],
        json!({"Point": {"struct": {"x": {"u8": {}, "default": 0}}}})
    );
    assert_eq!(
        component["domains"]["tick"]["execution"], "soft-rt-pull",
        "a 20 ms tick at the rate parameter's default"
    );
    assert!(component.get("replicas").is_none());
}

mod other {
    #[derive(mfdk::State, Clone, Copy)]
    pub struct Point {
        pub y: u8,
    }
}

#[derive(mfdk::State, Clone)]
#[mfdk(version = 1)]
pub struct Clash {
    pub a: Point,
    pub b: other::Point,
}

component!(Clashing, Clash, base);

#[test]
fn one_name_for_two_types_is_refused() {
    let e = descriptor::descriptor::<Clashing>().unwrap_err();
    assert!(e.reason.contains("`Point`"), "{e}");
}

/// A state type whose declared default is 0 while `Default` gives 1, as a
/// hand-written vocabulary can drift from its type.
#[derive(Clone, Copy)]
pub struct Drifting(u8);

impl Default for Drifting {
    fn default() -> Self {
        Drifting(1)
    }
}

impl AsValue for Drifting {
    fn to_value(&self) -> Value {
        json!({"n": self.0})
    }

    fn from_value(value: &Value) -> Result<Self, Error> {
        Ok(Drifting(u8::from_value(&value["n"])?))
    }
}

impl Vocabulary for Drifting {
    fn ty() -> Type {
        let n = Field::new("n", Type::int(IntKind::U8)).with_default(json!(0));
        Type::Struct { fields: vec![n] }
    }
}

impl State for Drifting {
    const VERSION: Option<u32> = Some(1);
}

component!(Drifted, Drifting, base);

#[test]
fn a_state_whose_default_is_not_its_declared_default_is_refused() {
    let e = descriptor::descriptor::<Drifted>().unwrap_err();
    assert_eq!(e.at, "/component/state/type");
    assert!(e.reason.contains("Default::default()"), "{e}");
}

/// An `unbounded` component of `profile` on a hard-rt domain at `rate`,
/// one grain per tick, computing `compute_us` per tick.
fn replay(d: &mut Describe, profile: Profile, rate: Rate, compute_us: u32) {
    base(d);
    d.state_class(StateClass::Unbounded)
        .profile(Profile::per_booking(Mode::Lockstep));
    d.domain(TICK).compute_ms(11);
});
component!(ReplaySingleton, St, |d: &mut Describe| {
    base(d);
    d.state_class(StateClass::Unbounded);
    d.domain(TICK).compute_ms(11);
});
component!(StatelessReplicated, St, |d: &mut Describe| {
    base(d);
    d.profile(Profile::lockstep());
    d.domain(TICK).compute_ms(11);
});
component!(ReplayWithin, St, |d: &mut Describe| {
    base(d);
    d.state_class(StateClass::Unbounded)
        .profile(Profile::lockstep().witness());
    d.domain(TICK).compute_ms(10);
});

#[test]
fn an_unbounded_component_offering_redundancy_computes_within_half_a_tick() {
    let e = descriptor::descriptor::<Replay>().unwrap_err();
    assert_eq!(e.at, "/component/domains/tick/computeMs");
    descriptor::descriptor::<ReplaySingleton>().unwrap();
    descriptor::descriptor::<StatelessReplicated>().unwrap();
}

#[test]
fn an_unbounded_component_offering_redundancy_takes_a_literal_rate() {
    let e = descriptor::descriptor::<ReplayAtParameter>().unwrap_err();
    assert_eq!(e.at, "/components/0/domains/tick/rate");
}

component!(NmosOff, St, |d: &mut Describe| {
    base(d);
    d.output(Out::<Data>::new("b"))
        .domain(TICK)
        .format("video/smpte291")
        .nmos_sender();
});
component!(TwoDomains, St, |d: &mut Describe| {
    base(d);
    d.domain(Domain::new("other"))
        .rate(Rate::lit(25, 1))
        .compute_ms(1);
});
component!(Undeclared, St, |d: &mut Describe| {
    base(d);
    d.output(Out::<Data>::new("b"))
        .domain(Domain::new("x"))
        .format("video/smpte291");
});
component!(BadReference, St, |d: &mut Describe| {
    base(d);
    d.reference(Out::<Data>::new("missing"));
});
component!(HardRt, St, |d: &mut Describe| {
    base(d);
    d.domain(TICK).execution(Exec::HardRt);
    d.nmos(Nmos::on());
});
component!(NoDomain, St, |d: &mut Describe| {
    d.output(OUT).format("video/smpte291");
});
component!(Twice, St, |d: &mut Describe| {
    base(d);
    d.output(OUT).domain(TICK).format("video/smpte291");
});
component!(FollowsNothing, St, |d: &mut Describe| {
    base(d);
    d.output(Out::<Video>::new("pgm"))
        .domain(TICK)
        .format("video/v210")
        .geometry(Geometry::follow(In::new("src")));
});

#[test]
fn the_descriptor_refuses_what_no_booking_can_run() {
    for (e, at) in [
        (descriptor::descriptor::<NmosOff>(), "/nmos"),
        (descriptor::descriptor::<TwoDomains>(), "/component/domains"),
        (
            descriptor::descriptor::<Undeclared>(),
            "/component/outputs/1",
        ),
        (
            descriptor::descriptor::<BadReference>(),
            "/referenceEssence",
        ),
        (
            descriptor::descriptor::<NoDomain>(),
            "/components/0/domains",
        ),
        (
            descriptor::descriptor::<Twice>(),
            "/components/0/outputs/1/name",
        ),
        (
            descriptor::descriptor::<FollowsNothing>(),
            "/components/0/outputs/1/geometry/follow",
        ),
    ] {
        assert_eq!(e.unwrap_err().at, at);
    }
    let d = descriptor::descriptor::<HardRt>().unwrap();
    assert_eq!(d["components"][0]["rt"]["mode"], "capabilities");
}

fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_missing_or_stale_descriptor_fails_and_bless_rewrites_it() {
    let dir = scratch("descriptor-check");
    let e = check::<Plain>(&dir, false).unwrap_err();
    assert!(e.contains("MFDK_BLESS=1"), "{e}");
    check::<Plain>(&dir, true).unwrap();
    check::<Plain>(&dir, false).unwrap();

    let path = dir.join(descriptor::DESCRIPTOR_FILE);
    let text = std::fs::read_to_string(&path).unwrap();
    let stale = text.replace("\"computeVersion\":1", "\"computeVersion\":2");
    std::fs::write(&path, stale).unwrap();
    let e = check::<Plain>(&dir, false).unwrap_err();
    assert!(e.contains("~ /function/computeVersion: 2 -> 1"), "{e}");
    check::<Plain>(&dir, true).unwrap();

    std::fs::write(dir.join(descriptor::LOCK_FILE), "{}").unwrap();
    let e = check::<Plain>(&dir, false).unwrap_err();
    assert!(e.contains("mfdk.lock.json is stale"), "{e}");
}

#[test]
fn a_lock_matches_only_its_descriptor() {
    let dir = scratch("lock-check");
    check::<Plain>(&dir, true).unwrap();
    let bytes = std::fs::read(dir.join(descriptor::DESCRIPTOR_FILE)).unwrap();
    let lock = std::fs::read(dir.join(descriptor::LOCK_FILE)).unwrap();
    check_lock(&lock, &bytes).unwrap();
    let mut other = bytes.clone();
    other.push(b' ');
    assert!(check_lock(&lock, &other).is_err());
    assert_eq!(
        descriptor::sha256(b""),
        "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn entries_differ_by_pointer() {
    let old = json!({"a": {"b": 1, "c": [1]}, "gone": true});
    let new = json!({"a": {"b": 2, "c": [1], "d/e": 0}});
    assert_eq!(
        descriptor::diff(&old, &new),
        ["~ /a/b: 1 -> 2", "+ /a/d~1e: 0", "- /gone: true"]
    );
}
