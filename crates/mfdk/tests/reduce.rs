//! What `apply` records for a reducer's result.

use mfdk::{
    ApplyCtx, Component, Data, Describe, Effect, EntryPoints, Fault, Function, Out, Reject, apply,
    derive,
};
use mfdk_time::Harness;

const OUT: Out<Data> = Out::new("out");

#[derive(mfdk::Parameters, Clone)]
pub struct Config {
    #[mfdk(change = key, default = 0)]
    pub level: u8,
}

#[derive(mfdk::Commands, Clone)]
pub enum Cmd {
    #[mfdk(name = "label", keys = ["/label"], affects = [OUT])]
    Label {
        #[mfdk(max_len = 64)]
        text: String,
    },
    #[mfdk(name = "add", keys = ["/count"], affects = [OUT])]
    Add { by: u32 },
    #[mfdk(name = "late", keys = ["/late_ns"], affects = [OUT])]
    Late {},
    #[mfdk(name = "boom", keys = ["/count"], affects = [OUT])]
    Boom {},
}

#[derive(mfdk::State, Clone, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct St {
    #[mfdk(max_len = 4)]
    pub label: String,
    pub count: u64,
    pub late_ns: u64,
}

pub struct Fixture;

impl Function for Fixture {
    const NAME: &'static str = "fixture";
    const COMPUTE_VERSION: u32 = 1;
}

impl Component for Fixture {
    type Config = Config;
    type Command = Cmd;
    type State = St;
    type Params = ();

    fn describe(_: &mut Describe) {}

    fn reduce(s: &mut St, cmd: &Cmd, ctx: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        match cmd {
            Cmd::Label { text } => s.label.clone_from(text),
            Cmd::Add { by } => s.count += u64::from(*by),
            Cmd::Late {} => {
                let asked = ctx.requested_at().ok_or(Reject::new("immediate"))?;
                s.late_ns = ctx.apply_at() - asked;
            }
            Cmd::Boom {} => {
                s.count += 1;
                panic!("boom");
            }
        }
        Ok(())
    }

    fn derive(s: &St, _: &Config) {
        assert_ne!(s.count, 13, "derive faults on 13");
    }
    fn process(&mut self, _: &mut mfdk::Tick<'_>, _: &()) -> mfdk::Outcome {
        mfdk::Outcome::Write
    }
}

// What `#[mfdk::function]` emits, written out: this fixture has no
// descriptor for the macro's descriptor test to read. The timecode
// example applies its commands through the emitted impl.
impl EntryPoints for Fixture {
    fn run_reduce(s: &mut St, cmd: &Cmd, ctx: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        Fixture::reduce(s, cmd, ctx)
    }

    fn run_derive(s: &St, cfg: &Config) {
        Fixture::derive(s, cfg)
    }
}

const AT: u64 = 1_000;

fn try_run(s: &mut St, cmd: Cmd, requested_at: Option<u64>) -> Result<Effect, Fault> {
    let cfg = Config { level: 0 };
    let ctx = ApplyCtx::new(&cfg, AT, requested_at, &[], &Harness);
    apply::<Fixture>(s, &cmd, &ctx, 1 << 20)
}

fn run(s: &mut St, cmd: Cmd, requested_at: Option<u64>) -> Effect {
    try_run(s, cmd, requested_at).unwrap()
}

// A result the state type cannot hold comes from ordinary input, so it is
// a failed command recorded alike on every replica, not a fault.
#[test]
fn a_result_outside_the_state_type_fails_with_the_state_kept() {
    let mut s = St::default();
    let long = Cmd::Label {
        text: "lower third".into(),
    };
    assert_eq!(run(&mut s, long, None), Effect::Failed("state_invalid"));
    assert_eq!(s, St::default());

    s.count = (1 << 53) - 2;
    assert_eq!(run(&mut s, Cmd::Add { by: 1 }, None), Effect::Applied);
    let full = s.clone();
    let past = run(&mut s, Cmd::Add { by: 1 }, None);
    assert_eq!(past, Effect::Failed("state_invalid"), "past 2^53 - 1");
    assert_eq!(s, full);
}

#[test]
fn reduce_reads_the_apply_point_and_the_requested_instant() {
    let mut s = St::default();
    assert_eq!(run(&mut s, Cmd::Late {}, Some(AT - 600)), Effect::Applied);
    assert_eq!(s.late_ns, 600);
    assert_eq!(run(&mut s, Cmd::Late {}, None), Effect::Failed("immediate"));
}

// A panic is no result to record: `reduce` ran on a copy, so the state the
// replica halts with is the one before the command.
#[test]
fn a_panic_in_reduce_is_a_fault_with_the_state_kept() {
    let mut s = St::default();
    assert_eq!(run(&mut s, Cmd::Add { by: 2 }, None), Effect::Applied);
    let before = s.clone();
    assert_eq!(try_run(&mut s, Cmd::Boom {}, None), Err(Fault::Panicked));
    assert_eq!(s, before);
    assert_eq!(run(&mut s, Cmd::Add { by: 1 }, None), Effect::Applied);
}

#[test]
fn a_panic_in_derive_is_a_fault() {
    let cfg = Config { level: 0 };
    let mut s = St::default();
    assert_eq!(derive::<Fixture>(&s, &cfg), Ok(()));
    s.count = 13;
    assert_eq!(derive::<Fixture>(&s, &cfg), Err(Fault::Panicked));
}
