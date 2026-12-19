//! Family members in the harness: booked by name, counted in byte-wise
//! order, and read and written through their family's handle.
use mfdk::golden::{self, Error};
use mfdk::test::{Harness, Synth};
use mfdk::{
    ApplyCtx, Card, Component, Data, Describe, Domain, EntryPoints, Exec, Function, InFamily, Out,
    OutFamily, Outcome, Profile, Rate, Read, Reject, Tick,
};
use mfdk_describe::tick::Entry;

const INS: InFamily<Data> = InFamily::new("ins", "^in-[0-9]+$");
const OUTS: OutFamily<Data> = OutFamily::new("outs", "^out-[a-z]$");
const FIRST: Out<Data> = Out::new("first");
const D: Domain = Domain::new("d");

#[derive(mfdk::Parameters, Clone)]
pub struct Config {}

#[derive(mfdk::Commands, Clone)]
pub enum Cmd {
    #[mfdk(name = "set", keys = ["/on"], affects = [FIRST])]
    Set { on: bool },
}

#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct St {
    pub on: bool,
}

/// Writes the first byte of each input member, or 0xff for one no flow
/// feeds, to `first` at the member's place; fills output member `n` with
/// `n + 1`.
#[derive(Default)]
pub struct Picker;

impl Function for Picker {
    const NAME: &'static str = "members";
    const COMPUTE_VERSION: u32 = 1;
}

// `#[mfdk::function]` would add a test of a committed descriptor, which
// this crate has none of, so the entry points are spelled out.
impl Entry for Picker {
    fn mfdk_process(&mut self, t: &mut Tick<'_>, p: &St) -> Outcome {
        Component::process(self, t, p)
    }
}

impl EntryPoints for Picker {
    fn run_reduce(s: &mut St, cmd: &Cmd, ctx: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        <Picker as Component>::reduce(s, cmd, ctx)
    }

    fn run_derive(s: &St, cfg: &Config) -> St {
        <Picker as Component>::derive(s, cfg)
    }
}

impl Component for Picker {
    type Config = Config;
    type Command = Cmd;
    type State = St;
    type Params = St;

    fn describe(d: &mut Describe) {
        d.profile(Profile::singleton());
        d.domain(D)
            .rate(Rate::lit(50, 1))
            .execution(Exec::HardRt)
            .compute_us(1_000);
        d.input(INS)
            .formats(["video/smpte291"])
            .card(Card::range(1, 4));
        d.output(FIRST).domain(D).format("video/smpte291");
        d.output(OUTS).domain(D).format("video/smpte291");
    }

    fn reduce(s: &mut St, cmd: &Cmd, _: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        let Cmd::Set { on } = *cmd;
        s.on = on;
        Ok(())
    }

    fn derive(s: &St, _: &Config) -> St {
        *s
    }

    fn process(&mut self, t: &mut Tick<'_>, _: &St) -> Outcome {
        let (ins, mut outs) = t.split();
        let first = outs.get_mut(FIRST);
        for (n, byte) in first.iter_mut().enumerate().take(ins.len(INS)) {
            *byte = match ins.get(INS.at(n)) {
                Read::Ready(g) | Read::Filled(g) => g[0],
                Read::Missing => 0xff,
            };
        }
        for n in 0..outs.len(OUTS) {
            outs.get_mut(OUTS.at(n)).fill(n as u8 + 1);
        }
        Outcome::Write
    }
}

// Member 1 of `in-10`, `in-2` and `in-1` is `in-10`: byte-wise, not
// numeric and not as given.
#[test]
fn a_member_is_counted_in_the_byte_wise_order_of_the_booked_names() {
    let run = Harness::<Picker>::new()
        .members(INS, ["in-10", "in-2", "in-1"])
        .members(OUTS, ["out-b", "out-a"])
        .input(INS.at(1), Synth::IndexStamp)
        .run(0..3);
    assert_eq!(run.data(FIRST, 2)[..4], [0xff, 2, 0xff, 0]);
    assert_eq!(run.data(Out::new("out-a"), 2)[0], 1);
    assert_eq!(run.data(Out::new("out-b"), 2)[0], 2);
}

const SCENARIO: &[u8] = br#"{"range": [0, 3],
    "members": {"ins": ["in-10", "in-2", "in-1"], "outs": ["out-b", "out-a"]},
    "inputs": {"in-10": "index-stamp@1"}}"#;

// A scenario books members as the harness does, and its row holds each
// output member.
#[test]
fn a_scenario_books_its_members_by_family_name() {
    let row = golden::row::<Picker>("members", SCENARIO, &mfdk_time::Harness).unwrap();
    let run = Harness::<Picker>::new()
        .members(INS, ["in-10", "in-2", "in-1"])
        .members(OUTS, ["out-b", "out-a"])
        .input(INS.at(1), Synth::IndexStamp)
        .run(0..3);
    assert_eq!(row.outputs["first"], run.hashes().outputs["first"]);
    assert!(row.outputs.contains_key("out-a") && row.outputs.contains_key("out-b"));
}

// Members of a family the function does not declare, or a member count
// outside the family's cardinality, are refused.
#[test]
fn members_the_declaration_does_not_take_are_refused() {
    let refused = |scenario: &[u8]| match golden::row::<Picker>("m", scenario, &mfdk_time::Harness)
    {
        Err(Error::Scenario(m)) => m,
        other => panic!("{:?}", other.map(|r| r.key.scenario)),
    };
    assert_eq!(
        refused(br#"{"range": [0, 1], "members": {"ins": ["in-0"], "nope": []}}"#),
        "the declaration is refused: members of nope: not a family, or a name it does not take"
    );
    assert!(refused(br#"{"range": [0, 1]}"#).contains("outside its cardinality"));
}
