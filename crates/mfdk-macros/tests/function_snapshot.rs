//! `#[mfdk::function]` reaches the function's state as a `Snapshot` when
//! its type derives one, and says whether it does.

use mfdk::__private::mfdk_describe::tick::Entry;
use mfdk::signal::{copy, restore};
use mfdk::{Component, Data, Describe, Domain, Function, Identity, Out, Rate};

const OUT: Out<Data> = Out::new("out");
const TICK: Domain = Domain::new("tick");

#[derive(mfdk::Parameters, Clone)]
pub struct Config {
    #[mfdk(change = roll, default = false)]
    pub on: bool,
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

macro_rules! component {
    ($name:ident) => {
        impl Component for $name {
            type Config = Config;
            type Command = Cmd;
            type State = St;
            type Params = ();
            fn reduce(
                _: &mut St,
                _: &Cmd,
                _: &mfdk::ApplyCtx<'_, Config>,
            ) -> Result<(), mfdk::Reject> {
                Ok(())
            }
            fn derive(_: &St, _: &Config) {}
            fn process(&mut self, _: &mut mfdk::Tick<'_>, _: &()) -> mfdk::Outcome {
                mfdk::Outcome::Write
            }
            fn describe(d: &mut Describe) {
                d.domain(TICK).rate(Rate::lit(50, 1)).compute_us(1_000);
                d.output(OUT)
                    .domain(TICK)
                    .format("video/smpte291")
                    .identity(Identity::L3);
            }
        }
    };
}

#[mfdk::function(name = "kept", compute_version = 1)]
#[derive(Default, mfdk::Snapshot)]
pub struct Kept {
    pub z: [f32; 2],
}
component!(Kept);

#[mfdk::function(name = "plain", compute_version = 1)]
#[derive(Default)]
pub struct Plain {
    pub z: [f32; 2],
}
component!(Plain);

fn main() {
    let mut kept = Kept { z: [0.5, 2.0] };
    let state = kept.mfdk_signal().expect("Kept derives Snapshot");
    let mut buf = [0u8; 64];
    let len = copy(state, &mut buf).unwrap();
    let mut back = Kept::default();
    restore(&mut back, &buf[..len]).unwrap();
    assert_eq!(back.z, [0.5, 2.0]);
    assert!(Kept::mfdk_snapshot());
    assert!(Plain::default().mfdk_signal().is_none());
    assert!(!Plain::mfdk_snapshot());
}
