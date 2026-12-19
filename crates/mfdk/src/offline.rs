//! Runs a function offline: its `reduce`, `derive` and `process` over a
//! range of indices of its clock domain, with synthesised inputs and
//! commands at indices. It opens no MXL domain, reads no clock and starts
//! no RT thread; the content code runs on threads under the tick threads'
//! denormal mode, as on a replica. The caller passes the index math:
//! golden mode libmxl's, the test harness the offline copy.
//!
//! ```text
//! for each tick k of the range, in order:
//!   commands at an index before the tick's end -> reduce, derive -> params
//!   synthesised inputs at k, zeroed outputs      -> process        -> outcome
//!   k, outcome and output bytes                  -> a digest per output
//! each command's index, name, effect and state   -> state hash
//! ```
//!
//! A perturbed run computes the same, each tick on a thread of its own:
//! the commands due, `derive` and `process` run there, after an
//! allocation whose size varies with the index, on inputs, outputs, state,
//! parameters and the function's own value placed anew, and every fourth
//! tick starts [`LATE`] late. A grain lies on a page boundary in a plain
//! run and off one in a perturbed run, so no perturbed tick reads or
//! writes a grain where a plain run did, whichever blocks the allocator
//! hands out. The offset steps by [`ALIGN`], the alignment the runtime
//! gives a grain, so the address bits below 64 move as well.

use std::collections::BTreeMap;
use std::ops::Range;
use std::thread;
use std::time::Duration;

use mfdk_describe::codec;
use mfdk_describe::declare::{AsValue, Commands, Vocabulary};
use mfdk_describe::describe::{Component, DATA_GRAIN_BYTES, Domain};
use mfdk_describe::descriptor::descriptor;
use mfdk_describe::envelope::{Envelope, EnvelopeWriter};
use mfdk_describe::reduce::{ApplyCtx, Effect, EntryPoints, Fault, apply};
use mfdk_describe::tick::{
    Entry, InputState, Inputs, Outcome, Outputs, Read, Samples, SamplesMut, Source, Tick,
};
use mfdk_rt::fpenv;
use mfdk_rt::host::Signal;
use mfdk_time::{IndexMath, Rate};
use serde_json::Value;
use xxhash_rust::xxh3::Xxh3;

/// How late a perturbed run starts every fourth tick.
pub(crate) const LATE: Duration = Duration::from_millis(1);

/// The boundary a plain run's grains start on.
const PAGE: usize = 4096;

/// The alignment the runtime guarantees a grain, whose output scratch and
/// held input copies are heap buffers of bytes. A perturbed run's grains
/// have this alignment and no more.
const ALIGN: usize = 16;

/// A synthesised input. A kind's output is fixed for good under its name;
/// a changed generator takes a new name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Synth {
    /// `index-stamp@1`: a data input's grain holds the tick's index as
    /// little-endian `u64`s, repeated over the grain; an event input's
    /// grain holds one event, the index's eight bytes.
    IndexStamp,
}

impl Synth {
    pub const fn name(self) -> &'static str {
        match self {
            Synth::IndexStamp => "index-stamp@1",
        }
    }

    /// The synth of the name `name`.
    pub fn named(name: &str) -> Option<Synth> {
        (name == Synth::IndexStamp.name()).then_some(Synth::IndexStamp)
    }

    fn fill(self, index: u64, events: bool, grain: &mut [u8]) {
        grain.fill(0);
        let stamp = index.to_le_bytes();
        if events {
            EnvelopeWriter::start(grain, 1, 8)
                .push(&stamp)
                .expect("an eight-byte event fits a data grain");
        } else {
            for chunk in grain.chunks_mut(8) {
                chunk.copy_from_slice(&stamp[..chunk.len()]);
            }
        }
    }
}

/// Why a function or a range cannot run offline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The function's declaration is refused.
    Describe(String),
    /// A component with other than one clock domain.
    Domains(usize),
    /// A port of a kind the harness does not run: audio and video.
    Unsupported { port: String, kind: String },
    /// A synth for a port the function does not declare as an input.
    UnknownInput(String),
    /// An empty range, one that does not start on a tick, or one whose
    /// times overflow.
    Range,
    /// A command at this index, at or after the range's end, where no tick
    /// would apply it.
    AfterRange(u64),
    /// A state type outside the vocabulary's rules.
    Codec(String),
    /// `reduce` panicked on the command at this index: a fault, which a
    /// replica does not apply.
    Fault(u64),
    /// The thread's denormal mode did not read back set, on a thread
    /// before its first call into the function or after a call: the
    /// content would not run as on a replica.
    FpMode(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Describe(e) => write!(f, "the declaration is refused: {e}"),
            Error::Domains(n) => write!(f, "{n} clock domains; the harness runs one"),
            Error::Unsupported { port, kind } => {
                write!(f, "port {port}: the harness does not run {kind} ports")
            }
            Error::UnknownInput(port) => write!(f, "no input named {port}"),
            Error::Range => f.write_str("the range is empty, starts off a tick or overflows"),
            Error::AfterRange(at) => {
                write!(f, "a command at {at}, at or after the range's end")
            }
            Error::Codec(e) => write!(f, "the state does not encode: {e}"),
            Error::Fault(at) => write!(f, "reduce faulted on the command at {at}"),
            Error::FpMode(when) => write!(f, "the denormal mode does not hold {when}"),
        }
    }
}

impl std::error::Error for Error {}

/// The hashes of a run: XXH3-128 per output and of the state, in hex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hashes {
    pub outputs: BTreeMap<String, String>,
    pub state: String,
}

/// What a run computed.
#[derive(Debug, Clone)]
pub struct Run {
    pub(crate) outcomes: BTreeMap<u64, Outcome>,
    pub(crate) grains: BTreeMap<(String, u64), Vec<u8>>,
    pub(crate) hashes: Hashes,
    /// Each output's tick digests, in index order from the range's start.
    pub(crate) ticks: BTreeMap<String, Vec<u128>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Keep each tick's outcome and output bytes.
    #[cfg_attr(not(feature = "harness"), allow(dead_code))]
    Keep,
    /// Digests and hashes only.
    Hash,
    /// Digests and hashes only, perturbed.
    Perturb,
}

/// The parameters, the commands at their indices and the synth of each
/// fed input of a run.
pub(crate) struct Scenario<F: Component> {
    pub(crate) config: F::Config,
    pub(crate) commands: Vec<(u64, F::Command)>,
    pub(crate) inputs: BTreeMap<String, Synth>,
}

impl<F: Component> Scenario<F> {
    pub(crate) fn new(config: F::Config) -> Self {
        Scenario {
            config,
            commands: Vec::new(),
            inputs: BTreeMap::new(),
        }
    }

    /// What a run reads from the declaration.
    pub(crate) fn setup(&self) -> Result<Setup, Error> {
        Setup::of::<F>(&self.config, &self.inputs)
    }
}

/// What a tick runs on: the state, the parameters derived from it and the
/// function's own value, each in an allocation of its own.
struct Live<F: Component> {
    state: Box<F::State>,
    params: Box<F::Params>,
    signal: Signal<F>,
    state_hash: Xxh3,
}

impl<F> Scenario<F>
where
    F: Entry + EntryPoints + Default + Send,
    F::Config: Sync,
    F::Command: Sync,
    F::State: Clone + PartialEq + Send,
    F::Params: Send,
{
    /// Runs the ticks of `range` on the index math `math`; with the run,
    /// the function's own value after its last tick, which a caller holds
    /// to keep a later run's value off its address.
    pub(crate) fn run(
        &self,
        setup: &Setup,
        range: Range<u64>,
        mode: Mode,
        math: &(dyn IndexMath + Sync),
    ) -> Result<(Run, Signal<F>), Error> {
        thread::scope(|s| {
            s.spawn(|| {
                if !fpenv::set() {
                    return Err(Error::FpMode("on the harness thread"));
                }
                self.ticks(setup, range, mode, math)
            })
            .join()
            .expect("the harness thread does not panic")
        })
    }

    fn ticks(
        &self,
        setup: &Setup,
        range: Range<u64>,
        mode: Mode,
        math: &(dyn IndexMath + Sync),
    ) -> Result<(Run, Signal<F>), Error> {
        let block = setup.block;
        if range.is_empty() || !range.start.is_multiple_of(block) {
            return Err(Error::Range);
        }
        let mut commands: Vec<&(u64, F::Command)> = self.commands.iter().collect();
        commands.sort_by_key(|(at, _)| *at);
        if let Some((at, _)) = commands.last().filter(|(at, _)| *at >= range.end) {
            return Err(Error::AfterRange(*at));
        }
        let mut pending = commands.into_iter().peekable();

        let state = Box::new(F::State::default());
        let params = Box::new(F::run_derive(&state, &self.config));
        held("after derive")?;
        let mut state_hash = Xxh3::new();
        hash_state(&mut state_hash, None, &*state)?;
        let mut live = Live::<F> {
            state,
            params,
            signal: Signal::default(),
            state_hash,
        };
        let mut outs = Slots::new(&setup.outputs, 0);
        let mut run = Run {
            outcomes: BTreeMap::new(),
            grains: BTreeMap::new(),
            hashes: Hashes {
                outputs: BTreeMap::new(),
                state: String::new(),
            },
            ticks: setup
                .outputs
                .iter()
                .map(|o| (o.name.clone(), Vec::new()))
                .collect(),
        };

        let mut k = range.start;
        while k < range.end {
            let end = k.checked_add(block).ok_or(Error::Range)?;
            let due: Vec<&(u64, F::Command)> =
                std::iter::from_fn(|| pending.next_if(|(at, _)| *at < end)).collect();
            let digests = match mode {
                Mode::Perturb => {
                    let (moved, digests) = self.perturbed(live, setup, math, k..end, &due)?;
                    live = moved;
                    digests
                }
                Mode::Keep | Mode::Hash => {
                    let ins = Synthed::new(&setup.inputs, k, 0);
                    let outcome =
                        live.tick(self, setup, math, k..end, &due, false, &ins, &mut outs)?;
                    if mode == Mode::Keep {
                        run.outcomes.insert(k, outcome);
                        for (i, port) in setup.outputs.iter().enumerate() {
                            if let Some(bytes) = outs.written(i) {
                                run.grains
                                    .insert((port.name.clone(), k), bytes[..port.hashed].to_vec());
                            }
                        }
                    }
                    outs.digests(k, outcome, &setup.outputs)
                }
            };
            for (port, digest) in setup.outputs.iter().zip(digests) {
                run.ticks
                    .get_mut(&port.name)
                    .expect("a digest list per output")
                    .push(digest);
            }
            outs.reset();
            k = end;
        }
        for (name, digests) in &run.ticks {
            let mut h = Xxh3::new();
            for d in digests {
                h.update(&d.to_le_bytes());
            }
            run.hashes
                .outputs
                .insert(name.clone(), format!("{:032x}", h.digest128()));
        }
        run.hashes.state = format!("{:032x}", live.state_hash.digest128());
        Ok((run, live.signal))
    }
}

impl<F> Scenario<F>
where
    F: Entry + EntryPoints + Default + Send,
    F::Config: Sync,
    F::Command: Sync,
    F::State: Clone + PartialEq + Send,
    F::Params: Send,
{
    /// The tick over `range` on a thread of its own, every fourth one
    /// [`LATE`], on inputs, outputs, state, parameters and signal placed
    /// after an allocation whose size varies with the index, and grains
    /// off a page boundary by an offset that varies with it, so content
    /// that depends on a thread, a time or an address moves.
    fn perturbed(
        &self,
        live: Live<F>,
        setup: &Setup,
        math: &(dyn IndexMath + Sync),
        range: Range<u64>,
        due: &[&(u64, F::Command)],
    ) -> Result<(Live<F>, Vec<u128>), Error> {
        thread::scope(|s| {
            s.spawn(move || {
                if !fpenv::set() {
                    return Err(Error::FpMode("on a tick thread"));
                }
                let n = range.start / setup.block;
                if n % 4 == 3 {
                    thread::sleep(LATE);
                }
                let shift = vec![0u8; 1 + (n % 61) as usize * 64];
                // Each new allocation is made while the old one is held,
                // so it lands elsewhere.
                let mut live = Live {
                    state: Box::new(F::State::clone(&live.state)),
                    params: live.params,
                    signal: live.signal.moved(),
                    state_hash: live.state_hash,
                };
                // ALIGN to PAGE - ALIGN bytes, never a plain run's 0.
                let off = ALIGN * (1 + (n % (PAGE / ALIGN - 1) as u64) as usize);
                let ins = Synthed::new(&setup.inputs, range.start, off);
                let mut outs = Slots::new(&setup.outputs, off);
                let k = range.start;
                let outcome = live.tick(self, setup, math, range, due, true, &ins, &mut outs)?;
                drop(shift);
                let digests = outs.digests(k, outcome, &setup.outputs);
                Ok((live, digests))
            })
            .join()
            .expect("a tick thread does not panic")
        })
    }
}

impl<F> Live<F>
where
    F: Entry + EntryPoints,
    F::State: Clone + PartialEq,
{
    /// One tick: the commands `due`, `derive` when one applied or
    /// `rederive` asks for it, and `process`.
    #[allow(clippy::too_many_arguments)]
    fn tick(
        &mut self,
        scenario: &Scenario<F>,
        setup: &Setup,
        math: &(dyn IndexMath + Sync),
        range: Range<u64>,
        due: &[&(u64, F::Command)],
        rederive: bool,
        ins: &Synthed,
        outs: &mut Slots,
    ) -> Result<Outcome, Error> {
        let rates = [(setup.domain, setup.rate)];
        let mut changed = false;
        for (at, cmd) in due {
            let apply_at = math.time_of(setup.rate, *at);
            let ctx = ApplyCtx::new(&scenario.config, apply_at, None, &rates, math);
            let effect = match apply::<F>(&mut self.state, cmd, &ctx, setup.max_state) {
                Ok(effect) => effect,
                Err(Fault::Build(e)) => return Err(Error::Codec(e.to_string())),
                Err(Fault::Panicked) => return Err(Error::Fault(*at)),
            };
            held("after reduce")?;
            hash_state(
                &mut self.state_hash,
                Some((*at, cmd.name(), effect)),
                &*self.state,
            )?;
            changed |= effect == Effect::Applied;
        }
        if changed || rederive {
            // A new allocation, so a perturbed tick's parameters lie elsewhere.
            #[allow(clippy::replace_box)]
            {
                self.params = Box::new(F::run_derive(&self.state, &scenario.config));
            }
            held("after derive")?;
        }
        let time = math.time_of(setup.rate, range.start);
        let mut t = Tick::new(range, time, ins, outs);
        let outcome = self.signal.process(&mut t, &self.params);
        held("after process")?;
        Ok(outcome)
    }
}

/// Whether the calling thread still runs under the denormal mode.
fn held(when: &'static str) -> Result<(), Error> {
    if fpenv::is_set() {
        Ok(())
    } else {
        Err(Error::FpMode(when))
    }
}

/// Adds the state after a command, with the command's index, name and
/// effect, or the initial state for `None`.
fn hash_state<S: Vocabulary>(
    h: &mut Xxh3,
    command: Option<(u64, &str, Effect)>,
    state: &S,
) -> Result<(), Error> {
    match command {
        None => h.update(&[0]),
        Some((at, name, effect)) => {
            h.update(&[1]);
            h.update(&at.to_le_bytes());
            hash_str(h, name);
            match effect {
                Effect::Applied => h.update(&[1]),
                Effect::Unchanged => h.update(&[2]),
                Effect::Failed(code) => {
                    h.update(&[3]);
                    hash_str(h, code);
                }
            }
        }
    }
    let bytes = state.encode().map_err(|e| Error::Codec(e.to_string()))?;
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(&bytes);
    Ok(())
}

fn hash_str(h: &mut Xxh3, s: &str) {
    h.update(&(s.len() as u64).to_le_bytes());
    h.update(s.as_bytes());
}

/// One tick of one output: its index, the outcome, and the grain's bytes
/// up to `maxBytes` when `process` took it.
fn digest(k: u64, outcome: Outcome, written: Option<&[u8]>) -> u128 {
    let mut h = Xxh3::new();
    h.update(&k.to_le_bytes());
    match outcome {
        Outcome::Write => h.update(&[1]),
        Outcome::Invalid => h.update(&[2]),
        Outcome::Suspect(code) => {
            h.update(&[3]);
            hash_str(&mut h, code);
        }
    }
    match written {
        None => h.update(&[0]),
        Some(bytes) => {
            h.update(&[1]);
            h.update(bytes);
        }
    }
    h.digest128()
}

/// What a run reads from the declaration.
pub(crate) struct Setup {
    domain: Domain,
    rate: Rate,
    pub(crate) block: u64,
    max_state: usize,
    /// The state class is `stateless`: a joiner resumes at the next tick
    /// from a snapshot of the state alone.
    pub(crate) stateless: bool,
    outputs: Vec<OutPort>,
    inputs: Vec<InPort>,
}

struct OutPort {
    name: String,
    /// An event output's capacity and longest event.
    events: Option<(u16, u16)>,
    /// The bytes of the grain the hash covers: `maxBytes`.
    hashed: usize,
}

struct InPort {
    name: String,
    events: bool,
    synth: Option<Synth>,
}

impl Setup {
    fn of<F: Component>(
        config: &F::Config,
        synths: &BTreeMap<String, Synth>,
    ) -> Result<Setup, Error> {
        let descriptor = descriptor::<F>().map_err(|e| Error::Describe(e.to_string()))?;
        let component = &descriptor["components"][0];
        let domains = component["domains"].as_object().map_or(0, |d| d.len());
        let Some((name, domain)) = component["domains"]
            .as_object()
            .and_then(|d| d.iter().next())
            .filter(|_| domains == 1)
        else {
            return Err(Error::Domains(domains));
        };
        let values = config.to_value();
        let rate = match (&domain["rate"]["lit"], &domain["rate"]["param"]) {
            (Value::Array(lit), _) => (lit[0].as_i64(), lit[1].as_i64()),
            (_, Value::String(p)) => (
                values[p]["numerator"].as_i64(),
                values[p]["denominator"].as_i64(),
            ),
            _ => (None, None),
        };
        let rate = match rate {
            (Some(n), Some(d)) => Rate::new(n, d),
            _ => None,
        }
        .ok_or_else(|| Error::Describe(format!("domain {name} has no rate")))?;
        let block = match &domain["block"] {
            Value::Object(p) => values[p["param"].as_str().unwrap_or_default()].as_u64(),
            n => n.as_u64(),
        }
        .filter(|&b| b > 0)
        .ok_or_else(|| Error::Describe(format!("domain {name} has no block")))?;
        let max_state = component["state"]["maxBytes"]
            .as_u64()
            .and_then(|b| usize::try_from(b).ok())
            .ok_or_else(|| Error::Describe("the state has no maxBytes".into()))?;
        let stateless = component["state"]["class"] == "stateless";

        let kind = |port: &Value| -> Result<(String, bool), Error> {
            let name = port["name"].as_str().unwrap_or_default().to_owned();
            match port["kind"].as_str() {
                Some("data") => Ok((name, false)),
                Some("event") => Ok((name, true)),
                kind => Err(Error::Unsupported {
                    port: name,
                    kind: kind.unwrap_or_default().to_owned(),
                }),
            }
        };
        let mut outputs = Vec::new();
        for port in component["outputs"].as_array().into_iter().flatten() {
            let (name, events) = kind(port)?;
            let events = events.then(|| {
                let n = |k: &str| port[k].as_u64().and_then(|v| u16::try_from(v).ok());
                (n("capacity").unwrap_or(0), n("maxEventBytes").unwrap_or(0))
            });
            let hashed = port["maxBytes"]
                .as_u64()
                .map_or(DATA_GRAIN_BYTES as usize, |b| b as usize);
            outputs.push(OutPort {
                name,
                events,
                hashed,
            });
        }
        let mut inputs = Vec::new();
        for port in component["inputs"].as_array().into_iter().flatten() {
            let (name, events) = kind(port)?;
            let synth = synths.get(&name).copied();
            inputs.push(InPort {
                name,
                events,
                synth,
            });
        }
        if let Some(unknown) = synths
            .keys()
            .find(|s| !inputs.iter().any(|i| &&i.name == s))
        {
            return Err(Error::UnknownInput(unknown.clone()));
        }
        // The function's own handle for the domain compares by name; the
        // harness needs one name that lives as long.
        let domain = Domain::new(Box::leak(name.clone().into_boxed_str()));
        Ok(Setup {
            domain,
            rate,
            block,
            max_state,
            stateless,
            outputs,
            inputs,
        })
    }
}

/// A zeroed grain `off` bytes past a [`PAGE`] boundary, so its address
/// modulo `PAGE` is `off` whatever block the allocator hands out.
struct Grain {
    block: Vec<u8>,
    start: usize,
}

impl Grain {
    /// `off` is below `PAGE`.
    fn new(off: usize) -> Grain {
        let block = vec![0; 2 * PAGE + DATA_GRAIN_BYTES as usize];
        let start = (PAGE - block.as_ptr() as usize % PAGE) % PAGE + off;
        Grain { block, start }
    }

    fn bytes(&self) -> &[u8] {
        &self.block[self.start..][..DATA_GRAIN_BYTES as usize]
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.block[self.start..][..DATA_GRAIN_BYTES as usize]
    }
}

/// The inputs of one tick, synthesised at its index.
struct Synthed {
    grains: Vec<(String, bool, Option<Grain>)>,
}

impl Synthed {
    /// Each grain `off` bytes past a page boundary.
    fn new(inputs: &[InPort], index: u64, off: usize) -> Synthed {
        let grains = inputs
            .iter()
            .map(|port| {
                let grain = port.synth.map(|synth| {
                    let mut grain = Grain::new(off);
                    synth.fill(index, port.events, grain.bytes_mut());
                    grain
                });
                (port.name.clone(), port.events, grain)
            })
            .collect();
        Synthed { grains }
    }

    fn find(&self, port: &str, events: bool) -> Option<&[u8]> {
        self.grains
            .iter()
            .find(|(name, e, _)| name == port && *e == events)
            .and_then(|(_, _, grain)| grain.as_ref().map(Grain::bytes))
    }
}

impl Inputs for Synthed {
    fn grain(&self, port: &str) -> Read<&[u8]> {
        self.find(port, false).map_or(Read::Missing, Read::Ready)
    }

    fn samples(&self, _: &str) -> Read<&dyn Samples> {
        Read::Missing
    }

    fn events(&self, port: &str) -> Read<Envelope<'_>> {
        match self.find(port, true).map(Envelope::read) {
            Some(Ok(envelope)) => Read::Ready(envelope),
            _ => Read::Missing,
        }
    }

    fn state(&self, _: &str) -> InputState {
        InputState::Live
    }

    /// A synthesised input reads no flow.
    fn source(&self, _: &str) -> Option<Source<'_>> {
        None
    }
}

/// The output grains of one tick, zeroed when `process` takes one.
struct Slots {
    names: Vec<String>,
    events: Vec<Option<(u16, u16)>>,
    grains: Vec<Grain>,
    taken: Vec<bool>,
}

impl Slots {
    /// Each grain `off` bytes past a page boundary.
    fn new(outputs: &[OutPort], off: usize) -> Slots {
        Slots {
            names: outputs.iter().map(|o| o.name.clone()).collect(),
            events: outputs.iter().map(|o| o.events).collect(),
            grains: outputs.iter().map(|_| Grain::new(off)).collect(),
            taken: vec![false; outputs.len()],
        }
    }

    fn take(&mut self, port: &str) -> Option<usize> {
        let i = self.names.iter().position(|n| n == port)?;
        self.taken[i] = true;
        self.grains[i].bytes_mut().fill(0);
        Some(i)
    }

    /// Output `i`'s grain, if `process` took it this tick.
    fn written(&self, i: usize) -> Option<&[u8]> {
        self.taken[i].then(|| self.grains[i].bytes())
    }

    /// Each output's digest of the tick at `k`.
    fn digests(&self, k: u64, outcome: Outcome, outputs: &[OutPort]) -> Vec<u128> {
        outputs
            .iter()
            .enumerate()
            .map(|(i, port)| digest(k, outcome, self.written(i).map(|b| &b[..port.hashed])))
            .collect()
    }

    fn reset(&mut self) {
        self.taken.fill(false);
    }
}

impl Outputs for Slots {
    fn grain(&mut self, port: &str) -> &mut [u8] {
        match self.take(port) {
            Some(i) => {
                if let Some((capacity, max)) = self.events[i] {
                    EnvelopeWriter::start(self.grains[i].bytes_mut(), capacity, max);
                }
                self.grains[i].bytes_mut()
            }
            None => &mut [],
        }
    }

    fn samples(&mut self, port: &str) -> &mut dyn SamplesMut {
        unreachable!("the harness refuses audio ports, such as {port}")
    }

    fn events(&mut self, port: &str) -> EnvelopeWriter<'_> {
        let i = self.take(port).expect("an event output of the domain");
        let (capacity, max) = self.events[i].unwrap_or((0, 0));
        EnvelopeWriter::start(self.grains[i].bytes_mut(), capacity, max)
    }

    fn grains<'s>(&'s mut self, ports: &[&str], out: &mut [&'s mut [u8]]) {
        let slots = self.names.iter().zip(&self.events).zip(&mut self.taken);
        for (((name, events), taken), grain) in slots.zip(&mut self.grains) {
            let Some(p) = ports.iter().position(|port| port == name) else {
                continue;
            };
            *taken = true;
            let bytes = grain.bytes_mut();
            bytes.fill(0);
            if let Some((capacity, max)) = *events {
                EnvelopeWriter::start(bytes, capacity, max);
            }
            out[p] = bytes;
        }
    }
}

/// The canonical value of the parameter set `value`, every parameter not
/// in it at its default.
pub(crate) fn config_of<F: Component>(value: &Value) -> Result<F::Config, String> {
    let bytes = codec::encode(&F::Config::ty(), value).map_err(|e| e.to_string())?;
    F::Config::decode(&bytes).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // The golden harness lends several outputs at once: each is that
    // output's zeroed grain, counted as taken, an event output's with its
    // envelope started; an output not named stays untaken.
    #[test]
    fn the_harness_lends_outputs_at_once() {
        let port = |name: &str, events| OutPort {
            name: name.into(),
            events,
            hashed: 4,
        };
        let outputs = [port("a", None), port("b", None), port("cues", Some((2, 4)))];
        let mut slots = Slots::new(&outputs, 0);
        slots.grains[1].bytes_mut().fill(9);
        let mut out: [&mut [u8]; 2] = Default::default();
        slots.grains(&["cues", "b"], &mut out);
        let [cues, b] = out;
        assert_eq!(Envelope::read(cues).unwrap().events().count(), 0);
        assert!(b.iter().all(|&x| x == 0));
        b[0] = 7;
        assert_eq!(slots.taken, [false, true, true]);
        assert_eq!(slots.written(1).map(|g| g[0]), Some(7));
    }
    use xxhash_rust::xxh3::xxh3_128;

    fn grain(synth: Synth, index: u64, events: bool) -> Vec<u8> {
        let mut grain = vec![0xa5; DATA_GRAIN_BYTES as usize];
        synth.fill(index, events, &mut grain);
        grain
    }

    // A synth's bytes are fixed under its name: these hashes change only
    // with a new name.
    #[test]
    fn index_stamp_grains_are_pinned_in_both_forms() {
        let data = grain(Synth::IndexStamp, 5, false);
        assert!(data.chunks(8).all(|c| c == 5u64.to_le_bytes()));
        let late = (1 << 40) + 3;
        let events = grain(Synth::IndexStamp, late, true);
        let envelope = Envelope::read(&events).unwrap();
        assert_eq!(
            envelope.events().collect::<Vec<_>>(),
            [&late.to_le_bytes()[..]]
        );
        let grains = [
            data,
            grain(Synth::IndexStamp, late, false),
            grain(Synth::IndexStamp, 5, true),
            events,
        ];
        assert_eq!(
            grains.map(|g| xxh3_128(&g)),
            [
                0x8121_6e21_9db7_fc86_f8d2_90ee_35d2_39b5,
                0xeb18_3216_993f_6dde_bdb8_bb56_04d4_800a,
                0xf6da_14c1_19df_9133_f44c_2ad9_a1c6_69e7,
                0x19b0_b7f2_aeac_2031_015c_eb33_2e75_7fa2,
            ]
        );
    }
}
