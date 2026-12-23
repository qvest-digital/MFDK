//! The descriptor of a component and the check of its committed files.

use mfdk::__private::mfdk_describe::codec::Error;
use mfdk::__private::mfdk_describe::declare::{AsValue, Vocabulary};
use mfdk::__private::mfdk_describe::descriptor::{self, check, check_lock};
use mfdk::__private::mfdk_describe::vocab::{Field, IntKind, Type};
use mfdk::{
    Arch, Audio, Backend, Caps, Card, Component, Data, Describe, Device, Domain, Event, Exec, Expr,
    Extension, Fill, FlowDef, Function, Geometry, Identity, In, InFamily, InputFlows, Margin,
    MetricKind, Mode, Nmos, Out, OutFamily, Plan, Platform, Profile, Rate, Rational, Refuse, Role,
    State, StateClass, Topic, Ui, Video,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Command;

const OUT: Out<Data> = Out::new("out");
const TICK: Domain = Domain::new("tick");

#[derive(mfdk::Parameters, Clone)]
pub struct Config {
    #[mfdk(change = breaking, default = "50/1", rates = ["25/1", "50/1", "60000/1001"])]
    pub rate: Rational,
    #[mfdk(change = breaking, default = "50/1")]
    pub free_rate: Rational,
    #[mfdk(change = key, default = "a1", max_len = 16)]
    pub gpu_arch: String,
    #[mfdk(change = roll, default = "a1", max_len = 16)]
    pub label: String,
    #[mfdk(change = breaking, default = 48, range = 48..=1024)]
    pub block_samples: u16,
    #[mfdk(change = breaking, default = 48)]
    pub free_block: u16,
    #[mfdk(change = breaking, default = 8, range = 0..=8)]
    pub zero_block: u16,
    #[mfdk(change = breaking, default = 1024, range = 512..=1024)]
    pub long_block: u16,
    #[mfdk(change = key, default = 0)]
    pub level: u8,
    #[mfdk(change = breaking, default = 2, range = 1..=16, provisional)]
    pub channels: u16,
    #[mfdk(change = roll, default = false)]
    pub mute: bool,
    #[mfdk(change = key, default = 1, range = 1..=8)]
    pub lanes: u8,
    #[mfdk(change = key, default = "50/1", rates = ["25/1", "50/1"])]
    pub keyed_rate: Rational,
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
        component!($name, $state, $describe, |_: &Config, _: &InputFlows| Ok(
            Plan::default()
        ));
    };
    ($name:ident, $state:ty, $describe:expr, $plan:expr) => {
        #[derive(Default, mfdk::Snapshot)]
        pub struct $name;
        impl Function for $name {
            const NAME: &'static str = "fixture";
            const COMPUTE_VERSION: u32 = 1;
            fn mfdk_snapshot() -> bool {
                true
            }
        }
        impl Component for $name {
            type Config = Config;
            type Command = Cmd;
            type State = $state;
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
                ($describe)(d)
            }
            fn plan(config: &Config, flows: &InputFlows) -> Result<Plan, Refuse> {
                ($plan)(config, flows)
            }
        }
    };
}

fn base(d: &mut Describe) {
    d.domain(TICK)
        .rate(Rate::param(Config::RATE))
        .compute_us(1_000);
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

component!(BlockWorker, St, |d: &mut Describe| {
    base(d);
    d.nmos(Nmos::on()).nmos_worker("sender-monitors");
});

#[test]
fn a_worker_named_as_a_block_is_refused() {
    let e = descriptor::descriptor::<BlockWorker>().unwrap_err();
    assert_eq!(e.at, "/nmos/workers");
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
    assert_eq!(e.at, "/components/0/state/type");
    assert!(e.reason.contains("Default::default()"), "{e}");
}

/// The largest signal state of the `unbounded` components here: 64 KiB,
/// a copy of 33 us.
const SIGNAL: u64 = 64 << 10;

/// An `unbounded` component of `profile` on a hard-rt domain at `rate`,
/// one grain per tick, computing `compute_us` per tick.
fn replay(d: &mut Describe, profile: Profile, rate: Rate, compute_us: u32) {
    base(d);
    d.state_class(StateClass::Unbounded)
        .signal_state_max_bytes(SIGNAL)
        .profile(profile);
    d.domain(TICK)
        .rate(rate)
        .execution(Exec::HardRt)
        .compute_us(compute_us);
}

const LOCKSTEP: Profile = Profile::per_booking(Mode::Lockstep);

// At 60000/1001 half a tick is 8341.7 us, below the 8.68 ms hold there.
component!(ReplayWithin, St, |d: &mut Describe| replay(
    d,
    Profile::lockstep().witness(),
    Rate::lit(60_000, 1001),
    8_341
));
component!(ReplayWitness, St, |d: &mut Describe| replay(
    d,
    Profile::per_booking(Mode::TwoPlusWitness),
    Rate::lit(60_000, 1001),
    8_342
));
component!(Replay5994Within, St, |d: &mut Describe| replay(
    d,
    LOCKSTEP,
    Rate::lit(60_000, 1001),
    8_341
));
component!(Replay5994Over, St, |d: &mut Describe| replay(
    d,
    LOCKSTEP,
    Rate::lit(60_000, 1001),
    8_342
));
component!(ReplayAtParameter, St, |d: &mut Describe| replay(
    d,
    LOCKSTEP,
    Rate::param(Config::FREE_RATE),
    1
));
// At 60000/1001, the fastest rate of the set, half a tick is 8341.7 us.
component!(ReplayAtRates, St, |d: &mut Describe| replay(
    d,
    LOCKSTEP,
    Rate::param(Config::RATE),
    8_342
));
// Above half a tick at 60000/1001, within the 8.68 ms hold there.
component!(ReplaySingleton, St, |d: &mut Describe| replay(
    d,
    Profile::singleton(),
    Rate::param(Config::RATE),
    8_500
));
component!(StatelessReplicated, St, |d: &mut Describe| {
    base(d);
    d.profile(Profile::lockstep());
    d.domain(TICK)
        .rate(Rate::lit(25, 1))
        .depth(2)
        .compute_us(20_001);
});

#[test]
fn an_unbounded_component_offering_redundancy_computes_within_half_a_tick() {
    let at = "/components/0/domains/tick/computeUs";
    for e in [
        descriptor::descriptor::<ReplayWitness>(),
        descriptor::descriptor::<Replay5994Over>(),
        descriptor::descriptor::<ReplayAtRates>(),
    ] {
        let e = e.unwrap_err();
        assert_eq!(e.at, at);
        assert!(e.reason.contains("half a tick"), "{e}");
    }
    descriptor::descriptor::<ReplayWithin>().unwrap();
    descriptor::descriptor::<Replay5994Within>().unwrap();
    descriptor::descriptor::<ReplaySingleton>().unwrap();
    descriptor::descriptor::<StatelessReplicated>().unwrap();
}

/// An `unbounded` component of `profile` at 25/1 with two ticks in flight.
fn deep(d: &mut Describe, profile: Profile) {
    replay(d, profile, Rate::lit(25, 1), 1_000);
    d.domain(TICK).depth(2);
}
component!(DeepLockstep, St, |d: &mut Describe| deep(d, LOCKSTEP));
component!(DeepWitness, St, |d: &mut Describe| deep(
    d,
    Profile::per_booking(Mode::TwoPlusWitness)
));
component!(DeepSingleton, St, |d: &mut Describe| deep(
    d,
    Profile::singleton()
));

// A donor copies once a tick settled and before the next one computes,
// and above depth 1 a tick settles at the earliest at the next one's due,
// so an unbounded component offering lockstep or 2 + W runs at depth 1. A
// singleton has no donor, and a stateless component copies nothing.
#[test]
fn an_unbounded_component_offering_redundancy_runs_at_depth_1() {
    for e in [
        descriptor::descriptor::<DeepLockstep>(),
        descriptor::descriptor::<DeepWitness>(),
    ] {
        let e = e.unwrap_err();
        assert_eq!(e.at, "/components/0/domains/tick/depth");
        assert!(e.reason.contains("runs at depth 1"), "{e}");
    }
    descriptor::descriptor::<DeepSingleton>().unwrap();
    descriptor::descriptor::<StatelessReplicated>().unwrap();
}

/// An `unbounded` 48 kHz component of `profile` with an audio output in
/// blocks of 16 samples, a tick of 333 us computing 100 us, with `signal`
/// bytes of signal state. The donor's copy has `tau - C`, 233_333 ns, of
/// slack: 466_666 bytes at 2 GB/s.
fn short_tick(d: &mut Describe, profile: Profile, signal: u64) {
    d.state_class(StateClass::Unbounded)
        .signal_state_max_bytes(signal)
        .profile(profile);
    d.domain(TICK)
        .rate(Rate::lit(48_000, 1))
        .block(16)
        .execution(Exec::HardRt)
        .compute_us(100);
    d.output(Out::<Audio>::new("mix"))
        .domain(TICK)
        .format("audio/float32")
        .identity(Identity::L3)
        .geometry(Geometry::audio(Expr::lit(2)));
}

/// An `unbounded` lockstep 48 kHz component without outputs in blocks of
/// 768 samples, a tick of 16 ms computing 4 ms, with `signal` bytes of
/// signal state. The lane gates a domain without outputs as video, so
/// the donor's copy has `tau - C - w`, 4 ms, of slack: 8_000_000 bytes.
fn no_outputs(d: &mut Describe, signal: u64) {
    d.state_class(StateClass::Unbounded)
        .signal_state_max_bytes(signal)
        .profile(LOCKSTEP);
    d.domain(TICK)
        .rate(Rate::lit(48_000, 1))
        .block(768)
        .execution(Exec::HardRt)
        .compute_us(4_000);
}

component!(NoOutputsCopyWithin, St, |d: &mut Describe| no_outputs(
    d, 8_000_000
));
component!(NoOutputsCopyOver, St, |d: &mut Describe| no_outputs(
    d, 8_000_001
));

// A hard-rt 48 kHz domain without outputs at depth 1 in blocks of 48
// samples, a tick of 1 ms computing 100 us: a meter that only reads.
component!(Meter, St, |d: &mut Describe| {
    d.domain(TICK)
        .rate(Rate::lit(48_000, 1))
        .block(48)
        .execution(Exec::HardRt)
        .compute_us(100);
});

// A domain without outputs holds no grain in place, so it runs at depth 1
// on a tick shorter than a discrete domain's 16 ms. Only a donor's copy
// of its signal state takes the discrete slack.
#[test]
fn a_domain_without_outputs_runs_at_depth_1_on_a_short_tick() {
    descriptor::descriptor::<Meter>().unwrap();
}

component!(CopyWithin, St, |d: &mut Describe| short_tick(
    d, LOCKSTEP, 466_666
));
component!(CopyOver, St, |d: &mut Describe| short_tick(
    d,
    LOCKSTEP,
    4 << 20
));
component!(CopyOverSingleton, St, |d: &mut Describe| short_tick(
    d,
    Profile::singleton(),
    4 << 20
));
component!(CopyAboveTheCeiling, St, |d: &mut Describe| short_tick(
    d,
    LOCKSTEP,
    (256 << 20) + 1
));
component!(SingletonAboveTheCeiling, St, |d: &mut Describe| short_tick(
    d,
    Profile::singleton(),
    1 << 30
));
/// An `unbounded` 48 kHz lockstep component in blocks of 512 to 1024
/// samples computing 9 ms at 1024, with `signal` bytes of signal state.
/// The donor's copy has 5.5 ms of slack at 512 and 4.33 ms at 1024, but
/// 2_406_250 ns at 864, an 18 ms tick: 4_812_500 bytes at 2 GB/s.
fn long_tick(d: &mut Describe, signal: u64) {
    d.state_class(StateClass::Unbounded)
        .signal_state_max_bytes(signal)
        .profile(LOCKSTEP);
    d.domain(TICK)
        .rate(Rate::lit(48_000, 1))
        .block(Expr::param(Config::LONG_BLOCK))
        .execution(Exec::HardRt)
        .compute_us(9_000);
    d.output(Out::<Audio>::new("mix"))
        .domain(TICK)
        .format("audio/float32")
        .identity(Identity::L3)
        .geometry(Geometry::audio(Expr::lit(2)));
}
component!(LongCopyWithin, St, |d: &mut Describe| long_tick(
    d, 4_812_500
));
component!(LongCopyOver, St, |d: &mut Describe| long_tick(d, 4_812_501));
component!(UnboundedUndeclared, St, |d: &mut Describe| {
    base(d);
    d.state_class(StateClass::Unbounded);
});
component!(StatelessDeclared, St, |d: &mut Describe| {
    base(d);
    d.signal_state_max_bytes(SIGNAL);
});

// A donor's tick thread copies its signal state once a tick settled and
// before the next one computes, so a redundant profile declares no more
// than the least slack lets it copy at 2 GB/s, and no more than 256 MiB.
// A singleton has no donor.
#[test]
fn the_largest_signal_state_fits_the_donors_copy() {
    let at = "/components/0/state/signalMaxBytes";
    let d = descriptor::descriptor::<CopyWithin>().unwrap();
    assert_eq!(d["components"][0]["state"]["signalMaxBytes"], 466_666);
    let e = descriptor::descriptor::<CopyOver>().unwrap_err();
    assert_eq!(e.at, at);
    assert!(e.reason.contains("slack of 233333 ns"), "{e}");
    let e = descriptor::descriptor::<CopyAboveTheCeiling>().unwrap_err();
    assert_eq!(e.at, at);
    assert!(e.reason.contains("256 MiB"), "{e}");
    descriptor::descriptor::<CopyOverSingleton>().unwrap();
    descriptor::descriptor::<SingletonAboveTheCeiling>().unwrap();
    // An audio tick settles by the next one's due or by its own withhold
    // instant, b + w after its due, so the slack is least between the
    // smallest and the largest block, where the tick is b + w long.
    descriptor::descriptor::<LongCopyWithin>().unwrap();
    let e = descriptor::descriptor::<LongCopyOver>().unwrap_err();
    assert_eq!(e.at, at);
    assert!(e.reason.contains("block 864"), "{e}");
    // The lane gates a domain without outputs as video: a donor's copy
    // there has the video slack, not the audio slack of 6 ms.
    descriptor::descriptor::<NoOutputsCopyWithin>().unwrap();
    let e = descriptor::descriptor::<NoOutputsCopyOver>().unwrap_err();
    assert_eq!(e.at, at);
    assert!(e.reason.contains("slack of 4000000 ns"), "{e}");
    for e in [
        descriptor::descriptor::<UnboundedUndeclared>(),
        descriptor::descriptor::<StatelessDeclared>(),
    ] {
        assert_eq!(e.unwrap_err().at, at);
    }
}

component!(StatelessAtParameter, St, |d: &mut Describe| {
    base(d);
    d.profile(LOCKSTEP);
    d.domain(TICK).rate(Rate::param(Config::FREE_RATE));
});
component!(StatelessAtRates, St, |d: &mut Describe| {
    base(d);
    d.profile(LOCKSTEP);
});
component!(SingletonAtParameter, St, |d: &mut Describe| {
    base(d);
    d.domain(TICK).rate(Rate::param(Config::FREE_RATE));
});

/// The chart sizes the output rings and the skew budget at the allowed
/// rates in every mode, so a singleton needs them too.
#[test]
fn a_rate_parameter_declares_its_rates_in_every_profile() {
    for e in [
        descriptor::descriptor::<ReplayAtParameter>(),
        descriptor::descriptor::<StatelessAtParameter>(),
        descriptor::descriptor::<SingletonAtParameter>(),
    ] {
        let e = e.unwrap_err();
        assert_eq!(e.at, "/components/0/domains/tick/rate");
        assert!(e.reason.contains("allowed rates with rates"), "{e}");
    }
    descriptor::descriptor::<StatelessAtRates>().unwrap();
    descriptor::descriptor::<Plain>().unwrap();
    let d = descriptor::descriptor::<Profiled<4>>().unwrap();
    assert_eq!(
        d["parameters"]["rate"]["rational"]["rates"],
        json!([
            {"numerator": 25, "denominator": 1},
            {"numerator": 50, "denominator": 1},
            {"numerator": 60000, "denominator": 1001},
        ])
    );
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
        .compute_us(1_000);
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

component!(FollowsFamily, St, |d: &mut Describe| {
    base(d);
    d.input(InFamily::<Video>::new("srcs", "^src-[0-9]$"))
        .formats(["video/v210"]);
    d.output(Out::<Video>::new("pgm"))
        .domain(TICK)
        .format("video/v210")
        .geometry(Geometry::follow(In::new("srcs")));
});

/// A component whose function has no name.
pub struct Nameless;
impl Function for Nameless {
    const NAME: &'static str = "";
    const COMPUTE_VERSION: u32 = 1;
}
impl Component for Nameless {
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
        base(d);
    }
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
        base(d);
        d.state_class(StateClass::Unbounded)
            .signal_state_max_bytes(SIGNAL);
    }
}

// A donor copies an unbounded component's signal state to a joiner by
// `Snapshot`: a type that does not derive it would leave every joiner
// waiting for a core that never comes.
#[test]
fn an_unbounded_component_without_a_snapshot_is_refused() {
    let e = descriptor::descriptor::<Unsnapshotted>().unwrap_err();
    assert_eq!(e.at, "/components/0/state/class");
    assert!(e.reason.contains("mfdk::Snapshot"), "{e}");
    // The same declaration on a type that derives it.
    descriptor::descriptor::<CopyWithin>().unwrap();
}

component!(UnboundedPull, St, |d: &mut Describe| {
    base(d);
    d.state_class(StateClass::Unbounded)
        .signal_state_max_bytes(SIGNAL);
});
component!(UnboundedPullBlock, St, |d: &mut Describe| {
    base(d);
    d.state_class(StateClass::Unbounded)
        .signal_state_max_bytes(SIGNAL);
    d.domain(TICK)
        .rate(Rate::lit(48_000, 1))
        .block(Expr::param(Config::BLOCK_SAMPLES))
        .execution(Exec::SoftRtPull);
});
/// A redundant profile with an audio output at `identity`.
fn mixing(d: &mut Describe, identity: Identity) {
    base(d);
    d.profile(LOCKSTEP);
    d.output(Out::<Audio>::new("mix"))
        .domain(TICK)
        .format("audio/float32")
        .identity(identity)
        .geometry(Geometry::audio(Expr::lit(2)));
}
component!(RedundantAudioL2, St, |d: &mut Describe| mixing(
    d,
    Identity::L2
));
component!(RedundantAudioL3, St, |d: &mut Describe| mixing(
    d,
    Identity::L3
));
component!(SingletonAudioL2, St, |d: &mut Describe| {
    base(d);
    d.output(Out::<Audio>::new("mix"))
        .domain(TICK)
        .format("audio/float32")
        .identity(Identity::L2)
        .geometry(Geometry::audio(Expr::lit(2)));
});

#[test]
fn an_unbounded_component_has_no_pull_domain() {
    for e in [
        descriptor::descriptor::<UnboundedPull>(),
        descriptor::descriptor::<UnboundedPullBlock>(),
    ] {
        let e = e.unwrap_err();
        assert_eq!(e.at, "/components/0/domains/tick/execution");
        assert!(e.reason.contains("pull"), "{e}");
    }
    descriptor::descriptor::<Plain>().unwrap();
}

/// A data output at 100/1, a 10 ms tick, `depth` ticks in flight.
fn fast(d: &mut Describe, depth: u8) {
    base(d);
    d.domain(TICK)
        .rate(Rate::lit(100, 1))
        .depth(depth)
        .compute_us(1_000);
}
component!(FastInPlace, St, |d: &mut Describe| fast(d, 1));
component!(FastStaged, St, |d: &mut Describe| fast(d, 2));

#[test]
fn a_grain_held_in_place_needs_a_tick_of_two_contact_windows() {
    let e = descriptor::descriptor::<FastInPlace>().unwrap_err();
    assert_eq!(e.at, "/components/0/domains/tick/depth");
    assert!(e.reason.contains("16 ms"), "{e}");
    descriptor::descriptor::<FastStaged>().unwrap();
}

#[test]
fn a_redundant_audio_output_is_l3() {
    let e = descriptor::descriptor::<RedundantAudioL2>().unwrap_err();
    assert_eq!(e.at, "/components/0/outputs/1/identity");
    assert!(e.reason.contains("L3"), "{e}");
    descriptor::descriptor::<RedundantAudioL3>().unwrap();
    descriptor::descriptor::<SingletonAudioL2>().unwrap();
}

/// A device whose architecture is `arch`.
fn accelerated(d: &mut Describe, arch: Arch) {
    base(d);
    d.device(
        Device::new("example.com/accelerator", 1).backend(Backend::Accelerator {
            kind: "gpu".into(),
            arch,
        }),
    );
}
component!(ArchFromRoll, St, |d: &mut Describe| accelerated(
    d,
    Arch::param(Config::LABEL)
));
component!(ArchFromKey, St, |d: &mut Describe| accelerated(
    d,
    Arch::param(Config::GPU_ARCH)
));

#[test]
fn an_architecture_comes_from_a_parameter_in_the_key() {
    let e = descriptor::descriptor::<ArchFromRoll>().unwrap_err();
    assert_eq!(e.at, "/components/0/devices/0/backend/accelerator/arch");
    assert!(e.reason.contains("class key"), "{e}");
    let d = descriptor::descriptor::<ArchFromKey>().unwrap();
    assert_eq!(
        d["components"][0]["devices"][0]["backend"],
        json!({"accelerator": {"kind": "gpu", "arch": {"param": "gpu_arch"}}})
    );
}

#[test]
fn the_descriptor_refuses_what_no_booking_can_run() {
    for (e, at) in [
        (descriptor::descriptor::<NmosOff>(), "/nmos"),
        (
            descriptor::descriptor::<TwoDomains>(),
            "/components/0/domains",
        ),
        (
            descriptor::descriptor::<Undeclared>(),
            "/components/0/outputs/1",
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
        (
            descriptor::descriptor::<FollowsFamily>(),
            "/components/0/outputs/1/geometry/follow",
        ),
        (descriptor::descriptor::<Nameless>(), "/function/name"),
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
    assert!(descriptor::lock(b"{", &Default::default()).is_err());
    assert!(check_lock(&lock, b"{").is_err());
    assert_eq!(
        descriptor::sha256(b""),
        "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

const MICS: In<Audio> = In::new("mics");

/// An input whose caps `plan` computes, beside the base ports.
fn planned(d: &mut Describe) {
    base(d);
    d.input(MICS).formats(["audio/float32"]).caps_from_plan();
}
fn caps(channels: u16) -> Result<Plan, Refuse> {
    Ok(Plan::default().caps(
        MICS,
        Caps::audio(["audio/float32"]).channels(channels.into()),
    ))
}
component!(
    PlanFromBreaking,
    St,
    planned,
    |c: &Config, _: &InputFlows| caps(c.channels)
);
component!(PlanFromKey, St, planned, |c: &Config, _: &InputFlows| caps(
    c.lanes.into()
));
component!(
    PlanFromRoll,
    St,
    planned,
    |c: &Config, _: &InputFlows| caps(if c.mute { 1 } else { 2 })
);
component!(
    PlanFromRefusedRoll,
    St,
    planned,
    |c: &Config, _: &InputFlows| if c.mute {
        Err(Refuse::new("muted"))
    } else {
        caps(2)
    }
);
component!(
    PlanRefusingEveryDefault,
    St,
    planned,
    |_: &Config, _: &InputFlows| Err(Refuse::new("never"))
);
component!(PlanWithoutCaps, St, planned);
// The default booking gets caps, the sampled level 255 none.
component!(
    PlanDroppingCaps,
    St,
    planned,
    |c: &Config, _: &InputFlows| if c.level == u8::MAX {
        Ok(Plan::default())
    } else {
        caps(2)
    }
);
component!(
    PlanForUndeclaredInput,
    St,
    base,
    |_: &Config, _: &InputFlows| caps(2)
);
component!(
    PlanForStaticInput,
    St,
    |d: &mut Describe| {
        base(d);
        d.input(MICS).formats(["audio/float32"]);
    },
    |_: &Config, _: &InputFlows| caps(2)
);
static PLANS: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(1);
component!(PlanImpure, St, planned, |_: &Config, _: &InputFlows| caps(
    PLANS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
));
static REFUSALS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
// Refuses every other call, so one booking is planned once and refused once.
component!(
    PlanRefusingAlternately,
    St,
    planned,
    |_: &Config, _: &InputFlows| {
        if REFUSALS.fetch_xor(true, std::sync::atomic::Ordering::Relaxed) {
            Err(Refuse::new("again"))
        } else {
            caps(2)
        }
    }
);

#[test]
fn a_roll_parameter_leaves_the_plan_unchanged() {
    descriptor::descriptor::<PlanFromBreaking>().unwrap();
    descriptor::descriptor::<PlanFromKey>().unwrap();
    descriptor::descriptor::<PlanFromRefusedRoll>().unwrap();
    let e = descriptor::descriptor::<PlanFromRoll>().unwrap_err();
    assert_eq!(e.at, "/parameters/mute/change");
}

#[test]
fn plan_is_pure_and_gives_caps_to_exactly_the_planned_inputs() {
    for e in [
        descriptor::descriptor::<PlanImpure>(),
        descriptor::descriptor::<PlanRefusingAlternately>(),
    ] {
        let e = e.unwrap_err();
        assert!(e.reason.contains("twice differently"), "{e}");
    }
    let e = descriptor::descriptor::<PlanWithoutCaps>().unwrap_err();
    assert_eq!(e.at, "/components/0/inputs/0/caps");
    let e = descriptor::descriptor::<PlanDroppingCaps>().unwrap_err();
    assert_eq!(e.at, "/components/0/inputs/0/caps");
    assert!(e.reason.contains("level = 255"), "{e}");
    let e = descriptor::descriptor::<PlanForStaticInput>().unwrap_err();
    assert_eq!(e.at, "/components/0/inputs/0/caps");
    assert!(e.reason.contains("statically"), "{e}");
    let e = descriptor::descriptor::<PlanForUndeclaredInput>().unwrap_err();
    assert_eq!(e.at, "/components/0/inputs");
}

#[test]
fn plan_refuses_a_booking_and_the_sweep_needs_the_default_one() {
    let e = descriptor::descriptor::<PlanRefusingEveryDefault>().unwrap_err();
    assert_eq!(e.at, "/parameters");
    assert!(e.reason.contains("every default"), "{e}");
}

const LINES: InFamily<Audio> = InFamily::new("lines", "^line-[0-9]$");
// One channel per member of the line family, which the sweep plans with
// none.
component!(
    PlanFromMembers,
    St,
    |d: &mut Describe| {
        base(d);
        d.input(LINES)
            .formats(["audio/float32"])
            .caps_from_plan()
            .card(Card::range(0, 8));
    },
    |_: &Config, flows: &InputFlows| Ok(Plan::default().caps(
        LINES,
        Caps::audio(["audio/float32"]).channels(flows.members(LINES).len().max(1) as u32)
    ))
);

/// The booking of every default of `d`.
fn defaults(d: &Value) -> Config {
    use mfdk::__private::mfdk_describe::declare::AsValue;
    let defaults = d["parameters"].as_object().unwrap().iter();
    let defaults = defaults.map(|(name, p)| (name.clone(), p["default"].clone()));
    Config::from_value(&Value::Object(defaults.collect())).unwrap()
}

#[test]
fn plan_reads_the_family_members_of_the_claim() {
    use mfdk::__private::mfdk_describe::family::resolve;
    let d = descriptor::descriptor::<PlanFromMembers>().unwrap();
    let config = defaults(&d);
    let families = resolve(&d, &json!({}), &["line-1", "line-0", "line-2"], &[]).unwrap();
    let three = Plan::default().caps(LINES, Caps::audio(["audio/float32"]).channels(3));
    assert_eq!(
        PlanFromMembers::plan(&config, &InputFlows::new(families)),
        Ok(three)
    );
}

/// Takes a video flow of an even frame width only.
pub struct EvenWidths;
impl Function for EvenWidths {
    const NAME: &'static str = "fixture";
    const COMPUTE_VERSION: u32 = 1;
}
impl Component for EvenWidths {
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
        base(d);
    }
    fn accept(_: &str, flow: &FlowDef, _: &Config) -> Result<(), Refuse> {
        match flow.0["frame_width"].as_u64() {
            Some(w) if w % 2 == 0 => Ok(()),
            _ => Err(Refuse::new("odd_frame_width")),
        }
    }
}

#[test]
fn accept_judges_one_committed_flow_of_one_input() {
    let config = defaults(&descriptor::descriptor::<Plain>().unwrap());
    let flow = |width: u32| FlowDef(json!({"media_type": "video/v210", "frame_width": width}));
    EvenWidths::accept("src", &flow(1920), &config).unwrap();
    assert_eq!(
        EvenWidths::accept("src", &flow(1919), &config),
        Err(Refuse::new("odd_frame_width"))
    );
    Plain::accept("src", &flow(1919), &config).unwrap();
}

#[test]
fn a_booking_takes_only_an_allowed_rate() {
    use mfdk::__private::mfdk_describe::codec;
    let ty = <Config as mfdk::Vocabulary>::ty();
    let at = |n: i64, d: i64| format!(r#"{{"rate":{{"denominator":{d},"numerator":{n}}}}}"#);
    codec::decode(&ty, at(60000, 1001).as_bytes()).unwrap();
    let e = codec::decode(&ty, at(30, 1).as_bytes()).unwrap_err();
    assert_eq!(
        (e.kind, e.at.as_str()),
        (codec::ErrorKind::NotAllowed, "/rate")
    );
}

component!(BlockFromKey, St, |d: &mut Describe| {
    base(d);
    d.domain(TICK).block(Expr::param(Config::LANES));
});

component!(RateFromKey, St, |d: &mut Describe| {
    base(d);
    d.domain(TICK).rate(Rate::param(Config::KEYED_RATE));
});
component!(GeometryFromKey, St, |d: &mut Describe| {
    base(d);
    d.output(Out::<Audio>::new("mix"))
        .domain(TICK)
        .format("audio/float32")
        .geometry(Geometry::audio(Expr::param(Config::LANES)));
});
component!(CardinalityFromKey, St, |d: &mut Describe| {
    base(d);
    d.input(InFamily::<Audio>::new("mics", "^mic-[0-9]+$"))
        .formats(["audio/float32"])
        .card(Card::param(Config::LANES));
});

#[test]
fn a_parameter_that_sizes_a_port_is_breaking() {
    for (e, at) in [
        (descriptor::descriptor::<BlockFromKey>(), "lanes"),
        (descriptor::descriptor::<RateFromKey>(), "keyed_rate"),
        (descriptor::descriptor::<GeometryFromKey>(), "lanes"),
        (descriptor::descriptor::<CardinalityFromKey>(), "lanes"),
    ] {
        assert_eq!(e.unwrap_err().at, format!("/parameters/{at}/change"));
    }
}

#[derive(mfdk::Commands, Clone)]
pub enum Explicit {
    #[mfdk(
        name = "nudge",
        keys = ["/at"],
        affects = [OUT],
        role = operator,
        lock = none,
        timing(modes = [immediate, absolute, relative], max_ahead_ms = 300_000, late = earliest)
    )]
    Nudge { by: u8 },
}

#[test]
fn an_omitted_and_an_explicit_default_give_one_command_digest() {
    use mfdk::__private::mfdk_describe::key::command_digest;
    use mfdk::Commands;
    let digest = |commands: Vec<_>| command_digest(&commands[0]).unwrap();
    assert_eq!(digest(Explicit::commands()), digest(Cmd::commands()));
}

#[test]
fn every_provisional_mark_is_listed_by_pointer() {
    let full = descriptor::descriptor::<Full>().unwrap();
    let mut marks = descriptor::provisional(&full);
    marks.sort();
    assert_eq!(
        marks,
        [
            "/components/0/outputs/1/geometry",
            "/components/0/profile",
            "/parameters/channels",
        ]
    );
    assert_eq!(full["parameters"]["channels"]["provisional"], true);
    assert!(descriptor::provisional(&json!({"a": {"provisional": false}})).is_empty());
    let in_a_default = json!({"parameters": {"p": {"default": {"provisional": true}}}});
    assert!(descriptor::provisional(&in_a_default).is_empty());
}

#[test]
fn the_lock_holds_each_command_digest_and_the_key_components() {
    let d = descriptor::descriptor::<Plain>().unwrap();
    let digest = &d["components"][0]["commands"]["nudge"]["digest"];
    assert!(digest.as_str().unwrap().starts_with("sha256:"), "{digest}");
    let bytes = mfdk::__private::mfdk_describe::jcs::to_vec(&d).unwrap();
    let lock = descriptor::lock(&bytes, &Default::default()).unwrap();
    assert_eq!(lock["commands"], json!({"nudge": digest}));
    assert_eq!(lock["key"]["computeVersion"], 1);
    assert_eq!(lock["key"]["depths"], json!({"tick": 1}));
}

#[test]
fn entries_differ_by_pointer() {
    let old = json!({"a": {"b": 1, "c": [1, 2], "l": [1]}, "gone": true});
    let new = json!({"a": {"b": 2, "c": [1, 3], "d/e": 0, "l": [1, 2]}});
    assert_eq!(
        descriptor::diff(&old, &new),
        [
            "~ /a/b: 1 -> 2",
            "~ /a/c/1: 2 -> 3",
            "+ /a/d~1e: 0",
            "~ /a/l: [1] -> [1,2]",
            "- /gone: true"
        ]
    );
}

#[derive(Clone, Copy, mfdk::Telemetry)]
struct Meters {
    peak: [f32; 16],
    rms: [f32; 16],
}

component!(
    Full,
    St,
    |d: &mut Describe| {
        base(d);
        d.domain(TICK)
            .rate(Rate::lit(50, 1))
            .execution(Exec::HardRt)
            .params_pool_max_bytes(1 << 20)
            .ahead_ms(40);
        d.profile(
            Profile::per_booking(Mode::Lockstep)
                .witness()
                .persistent()
                .provisional(),
        )
        .replicas(5, 3..=7)
        .state_class(StateClass::Unbounded)
        .state_max_bytes(4096)
        .signal_state_max_bytes(SIGNAL);
        d.input(In::<Video>::new("src"))
            .formats(["video/v210"])
            .caps(Caps::video(["video/v210"]).frame(1920, 1080))
            .margin(Margin::FloorMs(4))
            .fill(Fill::Repeat)
            .nmos_receiver();
        d.input(InFamily::<Audio>::new("mics", "^mic-[0-9]+$"))
            .formats(["audio/float32"])
            .caps_from_plan()
            .card(Card::param(Config::CHANNELS));
        d.output(Out::<Video>::new("pgm"))
            .domain(TICK)
            .format("video/v210")
            .identity(Identity::L3)
            .geometry(Geometry::follow(In::new("src")).provisional());
        d.output(Out::<Audio>::new("mix"))
            .domain(TICK)
            .format("audio/float32")
            .identity(Identity::L3)
            .geometry(Geometry::audio(Expr::param(Config::CHANNELS)))
            .fill_options(&[Fill::Silence, Fill::None], Fill::Silence);
        d.output(Out::<Event>::new("tally"))
            .domain(TICK)
            .format("video/smpte291")
            .capacity(8, 64);
        d.output(OutFamily::<Video>::new("aux", "^aux-[0-9]$"))
            .domain(TICK)
            .format("video/v210")
            .geometry(
                Geometry::video(Expr::lit(1920), Expr::lit(1080)).colorimetry("BT2020", "PQ"),
            );
        d.telemetry(Topic::<[f32; 2]>::new("level"));
        d.telemetry(Topic::<Meters>::new("meters"));
        d.nmos(Nmos::on())
            .roles(&[Role::Operator])
            .secret("license", &["key"])
            .metric("frames", MetricKind::Counter)
            .log_event("jam", &["frames"])
            .targets(40, 200)
            .ui(
                Ui::embedded(mfdk::include_ui!("tests/web")),
                Some("default-src 'self'"),
            )
            .platforms(&[Platform::LinuxAmd64], "one build")
            .cpu_baseline(Platform::LinuxAmd64, "x86-64-v4", "wide vectors")
            .device(
                Device::new("example.com/accelerator", 1).backend(Backend::Accelerator {
                    kind: "gpu".into(),
                    arch: Arch::param(Config::GPU_ARCH),
                }),
            )
            .device(
                Device::new("example.com/fpga", 1).backend(Backend::Bitstream {
                    digest: "sha256:00".into(),
                }),
            )
            .extension(Extension::new("ext"))
            .clock_guard_ms(2)
            .rt_require_fifo()
            .rt_strict()
            .reference(Out::<Video>::new("pgm"));
    },
    |c: &Config, _: &InputFlows| Ok(Plan::default().caps(
        InFamily::<Audio>::new("mics", "^mic-[0-9]+$"),
        Caps::audio(["audio/float32"]).channels(c.channels.into())
    ))
);

fn schema(name: &str) -> jsonschema::Validator {
    let path = format!("{}/../../schemas/{name}", env!("CARGO_MANIFEST_DIR"));
    let schema: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(jsonschema::draft202012::meta::is_valid(&schema));
    jsonschema::draft202012::new(&schema).unwrap()
}

fn examples() -> Vec<PathBuf> {
    let root = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples"));
    let mut dirs: Vec<_> = std::fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.join(descriptor::DESCRIPTOR_FILE).exists())
        .collect();
    dirs.sort();
    assert!(!dirs.is_empty(), "no example has a descriptor");
    dirs
}

fn read(path: PathBuf) -> Value {
    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
}

/// Every profile a function can declare, each with the modes the
/// descriptor writes for it.
const PROFILES: [(Profile, &str); 9] = [
    (Profile::singleton(), r#"[["singleton"], false]"#),
    (Profile::lockstep(), r#"[["lockstep"], false]"#),
    (Profile::lockstep().witness(), r#"[["lockstep"], true]"#),
    (
        Profile::lockstep().witness().default(Mode::TwoPlusWitness),
        r#"[["lockstep"], true]"#,
    ),
    (LOCKSTEP, r#"[["singleton", "lockstep"], false]"#),
    (
        LOCKSTEP.default(Mode::Lockstep),
        r#"[["singleton", "lockstep"], false]"#,
    ),
    (
        Profile::per_booking(Mode::TwoPlusWitness),
        r#"[["singleton"], true]"#,
    ),
    (
        Profile::per_booking(Mode::TwoPlusWitness).default(Mode::TwoPlusWitness),
        r#"[["singleton"], true]"#,
    ),
    (
        LOCKSTEP.witness().persistent(),
        r#"[["singleton", "lockstep"], true]"#,
    ),
];

/// [`Plain`] with the profile `PROFILES[I]`.
pub struct Profiled<const I: usize>;
impl<const I: usize> Function for Profiled<I> {
    const NAME: &'static str = "fixture";
    const COMPUTE_VERSION: u32 = 1;
}
impl<const I: usize> Component for Profiled<I> {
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
        base(d);
        d.profile(PROFILES[I].0.clone());
    }
}

/// The descriptors of every fixture the builder accepts and of every
/// profile.
fn generated() -> Vec<Value> {
    let profiled = [
        descriptor::descriptor::<Profiled<0>>(),
        descriptor::descriptor::<Profiled<1>>(),
        descriptor::descriptor::<Profiled<2>>(),
        descriptor::descriptor::<Profiled<3>>(),
        descriptor::descriptor::<Profiled<4>>(),
        descriptor::descriptor::<Profiled<5>>(),
        descriptor::descriptor::<Profiled<6>>(),
        descriptor::descriptor::<Profiled<7>>(),
        descriptor::descriptor::<Profiled<8>>(),
    ];
    assert_eq!(profiled.len(), PROFILES.len());
    let fixtures = [
        descriptor::descriptor::<Full>(),
        descriptor::descriptor::<Plain>(),
        descriptor::descriptor::<HardRt>(),
        descriptor::descriptor::<MixerWithin>(),
        descriptor::descriptor::<ReplayWithin>(),
        descriptor::descriptor::<Replay5994Within>(),
        descriptor::descriptor::<ReplaySingleton>(),
        descriptor::descriptor::<StatelessReplicated>(),
    ];
    profiled
        .into_iter()
        .chain(fixtures)
        .map(Result::unwrap)
        .collect()
}

#[test]
fn every_profile_writes_its_modes() {
    for (i, d) in generated().iter().take(PROFILES.len()).enumerate() {
        let profile = &d["components"][0]["profile"];
        let modes = json!([profile["values"], profile["witness"]]);
        let expected: Value = serde_json::from_str(PROFILES[i].1).unwrap();
        assert_eq!(modes, expected, "{:?}", PROFILES[i].0);
        let lockstep = profile["values"]
            .as_array()
            .unwrap()
            .contains(&json!("lockstep"));
        assert_eq!(d["components"][0].get("replicas").is_some(), lockstep);
    }
}

#[test]
fn the_schemas_accept_every_descriptor_and_lock_the_builder_writes() {
    let (descriptors, locks) = (
        schema("mfdk-descriptor-v1.schema.json"),
        schema("mfdk-lock-v1.schema.json"),
    );
    for d in generated() {
        let errors: Vec<_> = descriptors.iter_errors(&d).map(|e| e.to_string()).collect();
        assert!(errors.is_empty(), "{errors:#?}\n{d}");
        let bytes = mfdk::__private::mfdk_describe::jcs::to_vec(&d).unwrap();
        assert!(locks.is_valid(&descriptor::lock(&bytes, &Default::default()).unwrap()));
    }
    let full = descriptor::descriptor::<Full>().unwrap();
    let component = &full["components"][0];
    assert_eq!(component["domains"]["tick"]["ahead"], json!({"maxMs": 40}));
    assert_eq!(
        component["inputs"][1]["cardinality"],
        json!({"min": 1, "max": {"param": "channels"}})
    );
    assert_eq!(
        component["outputs"][4]["geometry"]["colorspace"],
        json!("BT2020")
    );
    assert_eq!(component["outputs"][4]["namePattern"], "^aux-[0-9]$");
    assert!(
        component["outputs"][4].get("verify").is_none(),
        "no identity"
    );
    assert_eq!(component["outputs"][1]["verify"], "sampled");
    assert_eq!(
        component["rt"],
        json!({"mode": "capabilities", "require": "fifo", "strict": true})
    );
    assert_eq!(
        component["devices"][1]["backend"],
        json!({"bitstream": {"digest": "sha256:00"}})
    );
    assert_eq!(
        component["domains"]["tick"]["paramsPool"],
        json!({"maxBytes": 1048576})
    );
    assert_eq!(
        full["telemetry"],
        json!({
            "level": {"type": "f32[2]", "maxHz": 25},
            "meters": {"type": {"struct": {"peak": "f32[16]", "rms": "f32[16]"}}, "maxHz": 25},
        })
    );
    for dir in examples() {
        let d = read(dir.join(descriptor::DESCRIPTOR_FILE));
        assert!(descriptors.is_valid(&d), "{}", dir.display());
        assert!(
            locks.is_valid(&read(dir.join(descriptor::LOCK_FILE))),
            "{}",
            dir.display()
        );
    }
}

component!(AheadOfNothing, St, |d: &mut Describe| {
    base(d);
    d.domain(TICK).rate(Rate::lit(50, 1)).ahead_ms(0);
});

// A maximum of 0 would offer a key that can set nothing.
#[test]
fn a_domain_ahead_by_at_most_nothing_is_refused() {
    let e = descriptor::descriptor::<AheadOfNothing>().unwrap_err();
    assert_eq!(e.at, "/components/0/domains/tick/ahead/maxMs", "{e}");
}

#[derive(Clone, Copy, mfdk::Telemetry)]
struct NoFields {}

component!(EmptyTopic, St, |d: &mut Describe| {
    base(d);
    d.domain(TICK).rate(Rate::lit(50, 1));
    d.telemetry(Topic::<NoFields>::new("t"));
});

#[derive(Clone, Copy, mfdk::Telemetry)]
struct NoItems {
    level: f32,
    none: [f32; 0],
}

component!(HollowTopic, St, |d: &mut Describe| {
    base(d);
    d.domain(TICK).rate(Rate::lit(50, 1));
    d.telemetry(Topic::<NoItems>::new("t"));
});

// The descriptor's schema holds no struct without fields and no array of
// no items, within a struct either.
#[test]
fn a_telemetry_struct_with_nothing_in_it_is_refused() {
    for e in [
        descriptor::descriptor::<EmptyTopic>().unwrap_err(),
        descriptor::descriptor::<HollowTopic>().unwrap_err(),
    ] {
        assert_eq!(e.at, "/telemetry/t/type", "{e}");
    }
}

#[test]
fn the_descriptor_schema_refuses_what_the_builder_refuses() {
    let descriptors = schema("mfdk-descriptor-v1.schema.json");
    let full = descriptor::descriptor::<Full>().unwrap();
    for (pointer, value) in [
        ("/format", json!("mfdk-descriptor/v2")),
        (
            "/parameters/redundancy",
            json!({"bool": {}, "default": true, "change": "breaking"}),
        ),
        (
            "/parameters/timing",
            json!({"bool": {}, "default": true, "change": "breaking"}),
        ),
        ("/components/0/domains/tick/ahead", json!({"maxMs": 0})),
        ("/components/0/domains/tick/ahead", json!({})),
        ("/components/0/replicas/default", json!(4)),
        ("/components/0/profile/default", json!("witness")),
        ("/components/0/domains/other", json!({})),
        ("/components/0/domains/tick/depth", json!(4)),
        ("/components/0/state/signalMaxBytes", json!(0)),
        ("/components/0/state/signalMaxBytes", Value::Null),
        ("/components/0/state/class", json!("stateless")),
        ("/components/0/outputs/0/maxBytes", json!(4097)),
        ("/components/0/outputs/0/geometry", json!({"channels": 1})),
        ("/components/0/outputs/1/verify", Value::Null),
        ("/components/0/outputs/1/identity", json!("L2")),
        ("/components/0/outputs/4/verify", json!("sampled")),
        ("/components/0/outputs/4/geometry/width", json!(0)),
        ("/telemetry/level/type", json!("f16")),
        ("/telemetry/level/type", json!("f32[0]")),
        ("/telemetry/level/type", json!({"struct": {}})),
        ("/telemetry/meters/type/struct/peak", json!("f32[0]")),
        ("/telemetry/level/maxHz", json!(61)),
        ("/telemetry/", json!({"type": "f32", "maxHz": 25})),
        ("/ui/dir", json!("/srv/ui")),
        ("/components/0/outputs/2/geometry", Value::Null),
        ("/components/0/outputs/3/capacity", Value::Null),
        ("/components/0/inputs/1/cardinality", Value::Null),
        ("/components/0/state/type/struct/at/u8", json!({})),
        ("/logEvents/0/fields", json!(["a", "b", "c", "d", "e", "f"])),
        ("/metrics/0/name", json!("frames-total")),
        ("/logEvents/0/name", json!("Wrapped")),
        ("/logEvents/0/fields", json!(["a", "a"])),
        ("/logEvents/0/fields", json!(["index"])),
        ("/seriesBudget", json!(-1)),
        ("/unknown", json!(true)),
    ] {
        let mut d = full.clone();
        let (parent, name) = pointer.rsplit_once('/').unwrap();
        let object = d.pointer_mut(parent).unwrap().as_object_mut().unwrap();
        if value.is_null() {
            assert!(object.remove(name).is_some(), "{pointer}");
        } else {
            object.insert(name.to_owned(), value);
        }
        assert!(!descriptors.is_valid(&d), "{pointer}");
    }
    // A component has one clock domain, so at most one declares ahead and
    // the timing key aheadMs has one maximum: a second domain declaring
    // ahead is refused as any second domain is.
    let mut two = full.clone();
    let tick = two["components"][0]["domains"]["tick"].clone();
    assert_eq!(tick["ahead"], json!({"maxMs": 40}));
    two["components"][0]["domains"]["other"] = tick;
    assert!(!descriptors.is_valid(&two));
    // A descriptor written by hand meets the function names describe
    // reserves, and only those.
    use mfdk::__private::mfdk_describe::describe::RESERVED_FUNCTION_NAMES;
    let named = |name: &str| {
        let mut d = full.clone();
        d["function"]["name"] = json!(name);
        descriptors.is_valid(&d)
    };
    // The schema's pattern is the list, the metric namespaces also before
    // a hyphen, and nothing else.
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/mfdk-descriptor-v1.schema.json"
    ))
    .unwrap();
    let text: Value = serde_json::from_str(&text).unwrap();
    let (namespaces, subsystems) = RESERVED_FUNCTION_NAMES.split_at(3);
    let pattern = format!(
        "^(({})(-.*)?|{})$",
        namespaces.join("|"),
        subsystems.join("|")
    );
    assert_eq!(
        text["properties"]["function"]["properties"]["name"]["not"]["pattern"],
        pattern
    );
    for name in RESERVED_FUNCTION_NAMES {
        assert!(!named(name), "{name}");
    }
    // A function name is a DNS label.
    for name in ["build_info", "Tc", "-tc", "tc-", &"a".repeat(64)] {
        assert!(!named(name), "{name}");
    }
    for name in ["mfdk-sync", "mxl-gen", "otlp-x"] {
        assert!(!named(name), "{name}");
    }
    for name in ["tcgen", "frame-sync", "mfdkx", "replicas", "exit-gate"] {
        assert!(named(name), "{name}");
    }
    let lock = schema("mfdk-lock-v1.schema.json");
    assert!(!lock.is_valid(&json!({"format": "mfdk-lock/v1", "descriptor": "sha256:00"})));
    let bytes = mfdk::__private::mfdk_describe::jcs::to_vec(&full).unwrap();
    let mut valid = descriptor::lock(&bytes, &Default::default()).unwrap();
    assert!(lock.is_valid(&valid));
    // The extension pins: a registry package's checksum, or none.
    let pin = |digest: Option<String>| mfdk::__private::mfdk_describe::key::ExtensionPin {
        version: "1.0.0".into(),
        digest,
    };
    let pins = std::collections::BTreeMap::from([
        (
            "dsp".to_owned(),
            pin(Some(format!("sha256:{}", "ab".repeat(32)))),
        ),
        ("probe".to_owned(), pin(None)),
        ("tap".to_owned(), pin(Some("git:c0ffee11".into()))),
    ]);
    let pinned = descriptor::lock(&bytes, &pins).unwrap();
    assert!(lock.is_valid(&pinned), "{pinned}");
    let unversioned = json!({"version": "", "digest": null});
    let mut bad = pinned.clone();
    bad["extensions"]["probe"] = unversioned;
    assert!(!lock.is_valid(&bad));
    valid["commands"]["nudge"] = json!("sha256:00");
    assert!(!lock.is_valid(&valid));
}

static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

component!(Impure, St, |d: &mut Describe| {
    base(d);
    let calls = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    d.domain(TICK).compute_us(1_000 + calls);
});

#[test]
fn a_describe_that_declares_differently_on_a_second_call_is_refused() {
    let dir = scratch("impure");
    let e = check::<Impure>(&dir, true).unwrap_err();
    assert!(e.contains("declared differently"), "{e}");
    assert!(
        e.ends_with("\n~ /components/0/domains/tick/computeUs: 1000 -> 1001"),
        "{e}"
    );
    assert!(!dir.join(descriptor::DESCRIPTOR_FILE).exists());
}

const LEVEL: u8 = 16;

#[derive(mfdk::State, Clone)]
#[mfdk(version = 1)]
pub struct Level {
    #[mfdk(default = LEVEL, range = 0..=15)]
    pub level: u8,
}

component!(OutOfRange, Level, base);

#[derive(mfdk::Commands, Clone)]
pub enum OutOfRangeCmd {
    #[mfdk(name = "set_level", keys = ["/level"])]
    SetLevel {
        #[mfdk(default = LEVEL, range = 0..=15)]
        level: u8,
    },
}

#[derive(mfdk::Commands, Clone)]
pub enum KeylessCmd {
    #[mfdk(name = "poke", keys = [])]
    Poke {},
}

/// [`Plain`] with the commands `C`.
pub struct Commanded<C>(std::marker::PhantomData<C>);
impl<C> Function for Commanded<C> {
    const NAME: &'static str = "fixture";
    const COMPUTE_VERSION: u32 = 1;
}
impl<C: mfdk::Commands> Component for Commanded<C> {
    type Config = Config;
    type Command = C;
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
        base(d);
    }
}

#[test]
fn a_default_written_as_an_expression_outside_its_range_is_refused() {
    let e = descriptor::descriptor::<OutOfRange>().unwrap_err();
    assert_eq!(e.at, "/components/0/state/type/struct/level");
    assert!(e.reason.contains("default"), "{e}");
    let e = descriptor::descriptor::<Commanded<OutOfRangeCmd>>().unwrap_err();
    assert_eq!(e.at, "/components/0/commands/set_level/args/level");
    assert!(e.reason.contains("default"), "{e}");
}

#[test]
fn a_command_names_a_key() {
    let e = descriptor::descriptor::<Commanded<KeylessCmd>>().unwrap_err();
    assert_eq!(e.at, "/components/0/commands/poke/keys");
}

/// A mixer at 48 kHz accepting blocks of 48 to 1024 samples, whose
/// compute is declared at 1024: a tick of 21.3 ms.
fn mixer(d: &mut Describe, compute_us: u32) {
    d.state_class(StateClass::Unbounded)
        .signal_state_max_bytes(SIGNAL)
        .profile(Profile::per_booking(Mode::Lockstep).witness());
    d.domain(TICK)
        .rate(Rate::lit(48_000, 1))
        .block(Expr::param(Config::BLOCK_SAMPLES))
        .compute_us(compute_us);
    d.output(Out::<Audio>::new("mix"))
        .domain(TICK)
        .format("audio/float32")
        .identity(Identity::L3)
        .geometry(Geometry::audio(Expr::lit(2)));
}

// The latency bound of a depth-1 audio domain is the 10 ms hold, below
// half the 21.3 ms tick at 1024 samples.
component!(MixerWithin, St, |d: &mut Describe| mixer(d, 10_000));
component!(MixerOver, St, |d: &mut Describe| mixer(d, 10_001));

#[test]
fn compute_is_checked_at_the_largest_block_and_holds_scaled_at_every_smaller_one() {
    let d = descriptor::descriptor::<MixerWithin>().unwrap();
    let domain = &d["components"][0]["domains"]["tick"];
    assert_eq!(domain["block"], json!({"param": "block_samples"}));
    assert_eq!(
        domain["execution"], "hard-rt",
        "a 1 ms tick at the default block"
    );
    let e = descriptor::descriptor::<MixerOver>().unwrap_err();
    assert_eq!(e.at, "/components/0/domains/tick/computeUs");
    assert!(e.reason.contains("block 1024"), "{e}");
}

component!(BlockNotAnInteger, St, |d: &mut Describe| {
    base(d);
    d.domain(TICK).block(Expr::param(Config::RATE));
});
component!(BlockFromZero, St, |d: &mut Describe| {
    base(d);
    d.domain(TICK).block(Expr::param(Config::LEVEL));
});
component!(BlockRangeFromZero, St, |d: &mut Describe| {
    base(d);
    d.domain(TICK).block(Expr::param(Config::ZERO_BLOCK));
});
component!(BlockZero, St, |d: &mut Describe| {
    base(d);
    d.domain(TICK).block(0);
});

#[test]
fn a_block_is_at_least_one_and_a_parameter_block_an_integer() {
    for e in [
        descriptor::descriptor::<BlockNotAnInteger>(),
        descriptor::descriptor::<BlockFromZero>(),
        descriptor::descriptor::<BlockZero>(),
    ] {
        assert_eq!(e.unwrap_err().at, "/components/0/domains/tick/block");
    }
}

component!(FreeBlock, St, |d: &mut Describe| {
    base(d);
    d.domain(TICK).block(Expr::param(Config::FREE_BLOCK));
});
component!(RedundantFreeBlock, St, |d: &mut Describe| {
    base(d);
    d.profile(LOCKSTEP);
    d.domain(TICK).block(Expr::param(Config::FREE_BLOCK));
});

/// `computeUs` is declared at the largest block, so a block without a
/// range would scale it from the integer type's maximum to about zero.
#[test]
fn a_block_parameter_declares_a_range_in_every_profile() {
    for e in [
        descriptor::descriptor::<RedundantFreeBlock>(),
        descriptor::descriptor::<FreeBlock>(),
    ] {
        let e = e.unwrap_err();
        assert_eq!(e.at, "/components/0/domains/tick/block");
        assert!(e.reason.contains("declares a range"), "{e}");
    }
}

/// A declared range that starts at 0 admits a block of 0.
#[test]
fn a_block_range_starting_at_zero_is_refused() {
    let e = descriptor::descriptor::<BlockRangeFromZero>().unwrap_err();
    assert_eq!(e.at, "/components/0/domains/tick/block");
    assert!(e.reason.contains("at least 1"), "{e}");
}

/// Runs `assert_current` on [`Plain`] in the directory `MFDK_BLESS_DIR`
/// names. Only `bless_comes_from_the_environment` sets it, in a child it
/// runs this test in; elsewhere there is nothing to check.
#[test]
fn assert_current_in_the_bless_dir() {
    if let Some(dir) = std::env::var_os("MFDK_BLESS_DIR") {
        descriptor::assert_current::<Plain>(dir.to_str().unwrap());
    }
}

/// `MFDK_BLESS=1` in the environment rewrites the files, and no other
/// value does. A run that passes prints the press-to-commit figures. Each
/// run is a child process, so no other test sees the variable.
#[test]
fn bless_comes_from_the_environment() {
    let dir = scratch("bless-env");
    let run = |bless: Option<&str>| {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["assert_current_in_the_bless_dir", "--exact", "--nocapture"])
            .env("MFDK_BLESS_DIR", &dir);
        match bless {
            Some(value) => child.env("MFDK_BLESS", value),
            None => child.env_remove("MFDK_BLESS"),
        };
        let out = child.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        (out.status.success(), text)
    };
    let file = dir.join(descriptor::DESCRIPTOR_FILE);
    for bless in [None, Some("0"), Some("true")] {
        let (ok, text) = run(bless);
        assert!(!ok && text.contains("MFDK_BLESS=1"), "{bless:?}: {text}");
        assert!(!file.exists(), "{bless:?}");
    }
    let (ok, text) = run(Some("1"));
    assert!(ok, "{text}");
    assert!(file.exists() && dir.join(descriptor::LOCK_FILE).exists());
    let (ok, text) = run(None);
    assert!(ok, "{text}");
    let figures = descriptor::press_to_commit::<Plain>().unwrap();
    assert!(!figures.is_empty());
    for line in figures {
        assert!(text.contains(&line), "no {line} in:\n{text}");
    }
}

// The table holds every file of the directory by its path below it, but
// the dot files, such as the `.env` a build leaves beside them.
#[test]
fn include_ui_embeds_the_directorys_files() {
    let files = mfdk::include_ui!("tests/web");
    let names: Vec<&str> = files.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, ["assets/app-B4xRk2Qz.js", "index.html"]);
    assert_eq!(files[1].1, include_bytes!("web/index.html"));
}
