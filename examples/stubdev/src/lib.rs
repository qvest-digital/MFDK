//! A function on a device behind the extension and device seams. The
//! extension `stubdev` provisions a stub device, contributes the staging
//! allocation hook, and says on stderr when each of its hooks runs. A second extension, `link`, provisions after it. `process` hands each tick to the device, which
//! faults on every `every`-th once `fault_every` sets it, and reports that
//! tick `Suspect`.
//!
//! `STUBDEV` sets what `stubdev`'s `provision` finds: unset or `present`,
//! `later` (exit 75), `never` (exit 78) or `slow`, which outlasts the
//! hook's deadline (exit 78). `STUBDEV_LINK` does the same for `link`.
//!
//! `mfdk.descriptor.json` beside this crate is what it declares.

use std::time::Duration;

use mfdk::ext::{Absent, Hooks, Registry, Staging, StagingAlloc};
use mfdk::{
    ApplyCtx, Component, Data, Describe, Device, Domain, Exec, Extension, Identity, Out, Outcome,
    Rate, Reject, Tick,
};

/// The output: each grain the tick's index, a `u64` little-endian.
pub const OUT: Out<Data> = Out::new("out");
/// The clock domain of the output.
pub const TICK: Domain = Domain::new("tick");

/// The stub device and the extension that provisions it.
pub struct StubDevice;

pub static DEVICE: StubDevice = StubDevice;

impl StubDevice {
    /// Runs tick `index` on the device: with `every` above 0, every
    /// `every`-th one faults.
    pub fn run(&self, index: u64, every: u32) -> Result<u64, &'static str> {
        if every > 0 && index % u64::from(every) == u64::from(every) - 1 {
            Err("stub device fault")
        } else {
            Ok(index)
        }
    }
}

/// Staging buffers from the heap, standing in for pinned host memory.
struct Host;

impl StagingAlloc for Host {
    fn alloc(&self, len: usize) -> Option<Staging> {
        eprintln!("stubdev: staging {len}");
        Some(Box::new(vec![0u8; len]))
    }
}

static HOST: Host = Host;

impl Hooks for StubDevice {
    fn configure(&self, _: &str) -> Result<(), String> {
        eprintln!("stubdev: configure");
        Ok(())
    }

    fn provision(&self) -> Result<(), Absent> {
        eprintln!("stubdev: provision");
        found("STUBDEV", "stub device")
    }

    fn contribute(&self, r: &mut Registry) {
        eprintln!("stubdev: contribute");
        r.staging(&HOST);
    }

    fn start(&self) -> Result<(), String> {
        eprintln!("stubdev: start");
        Ok(())
    }

    fn drain(&self, reason: &str, _: Duration) {
        eprintln!("stubdev: drain {reason}");
    }

    fn stop(&self) {
        eprintln!("stubdev: stop");
    }
}

/// What `provision` finds for the variable `var`.
fn found(var: &str, what: &str) -> Result<(), Absent> {
    match std::env::var(var).as_deref() {
        Ok("later") => Err(Absent::MayAppear(format!("the {what} is not up yet"))),
        Ok("never") => Err(Absent::Unmet(format!("no {what} on this node"))),
        Ok("slow") => {
            std::thread::sleep(Duration::from_secs(60));
            Ok(())
        }
        _ => Ok(()),
    }
}

/// A second extension, provisioned after the device.
pub struct Link;

pub static LINK: Link = Link;

impl Hooks for Link {
    fn provision(&self) -> Result<(), Absent> {
        found("STUBDEV_LINK", "stub link")
    }
}

#[derive(mfdk::Parameters, Clone, PartialEq, Debug)]
pub struct Config {}

#[derive(mfdk::Commands, Clone, PartialEq, Debug)]
pub enum Cmd {
    /// Make the device fault on every `every`-th tick; 0 for none.
    #[mfdk(name = "fault_every", keys = ["/every"])]
    FaultEvery { every: u32 },
}

#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct State {
    pub every: u32,
}

#[mfdk::function(name = "stubdev", compute_version = 1)]
#[derive(Default)]
pub struct StubDev;

impl Component for StubDev {
    type Config = Config;
    type Command = Cmd;
    type State = State;
    type Params = State;

    fn describe(d: &mut Describe) {
        d.domain(TICK)
            .rate(Rate::lit(50, 1))
            .execution(Exec::SoftRtPull)
            .depth(2)
            .compute_us(1000);
        d.output(OUT)
            .domain(TICK)
            .format("video/smpte291")
            .identity(Identity::L2);
        d.device(Device::new("example.com/stub", 1));
        d.extension(
            Extension::new("stubdev")
                .not_content_affecting()
                .hooks(&DEVICE),
        );
        d.extension(Extension::new("link").not_content_affecting().hooks(&LINK));
    }

    fn reduce(s: &mut State, cmd: &Cmd, _: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        match *cmd {
            Cmd::FaultEvery { every } => s.every = every,
        }
        Ok(())
    }

    fn derive(s: &State, _: &Config) -> State {
        *s
    }

    fn process(&mut self, t: &mut Tick<'_>, p: &State) -> Outcome {
        match DEVICE.run(t.index(), p.every) {
            Ok(value) => {
                let (_, mut outs) = t.split();
                outs.get_mut(OUT)[..8].copy_from_slice(&value.to_le_bytes());
                Outcome::Write
            }
            Err(reason) => Outcome::Suspect(reason),
        }
    }
}
