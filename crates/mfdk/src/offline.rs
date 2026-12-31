//! Runs a function offline: its `reduce`, `derive` and `process` over a
//! range of indices of its clock domain, with synthesised inputs and
//! commands at indices. It opens no MXL domain, reads no clock and starts
//! no RT thread; the content code runs on threads under the tick threads'
//! denormal mode, as on a replica. The caller passes the index math:
//! golden mode libmxl's, the test harness the offline copy.
//!
//! ```text
//! for each tick k of the range, in order:
//!   commands at an index up to k, not yet applied -> reduce, derive -> params
//!   synthesised inputs at k, zeroed outputs       -> process        -> outcome
//!   k, outcome and output bytes                   -> a digest per output
//! each command's tick, name, effect and state     -> state hash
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
use mfdk_describe::describe::{Component, DATA_GRAIN_BYTES, Domain, InputFlows, Plan};
use mfdk_describe::descriptor::descriptor;
use mfdk_describe::envelope::{Envelope, EnvelopeWriter};
use mfdk_describe::family::{Families, Members, resolve};
use mfdk_describe::reduce::{ApplyCtx, Effect, EntryPoints, Fault, apply};
use mfdk_describe::tick::{
    Entry, Frame, InputState, Inputs, Outcome, Outputs, Read, Samples, SamplesMut, Source, Tick,
};
use mfdk_mxl::flow::{
    Essence, FlowDef, Label, Scan, Unresolved, black_planes, check_scan, geometry,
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
    /// grain holds one event, the index's eight bytes. An audio input's
    /// sample `n` of channel `c` holds `(n * (c + 1) mod 65536) / 65536 -
    /// 0.5` as a 32-bit float; every 10-bit value on line `l` of a v210
    /// input's grain at index `k` is `(k + l) mod 1024`.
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

    fn fill(self, index: u64, layout: Layout, grain: &mut [u8]) {
        grain.fill(0);
        let stamp = index.to_le_bytes();
        match layout {
            Layout::Events => {
                EnvelopeWriter::start(grain, 1, 8)
                    .push(&stamp)
                    .expect("an eight-byte event fits a data grain");
            }
            Layout::Data => {
                for chunk in grain.chunks_mut(8) {
                    chunk.copy_from_slice(&stamp[..chunk.len()]);
                }
            }
            Layout::Audio { samples, .. } => {
                for (c, channel) in grain.chunks_mut(samples * 4).enumerate() {
                    for (n, sample) in (index..).zip(channel.chunks_mut(4)) {
                        let step = n.wrapping_mul(c as u64 + 1) % 65536;
                        let value = step as f32 / 65536.0 - 0.5;
                        sample.copy_from_slice(&value.to_le_bytes());
                    }
                }
            }
            Layout::Video { stride, .. } => {
                for (l, line) in (index..).zip(grain.chunks_mut(stride)) {
                    let v = (l % 1024) as u32;
                    let word = (v | v << 10 | v << 20).to_le_bytes();
                    for chunk in line.chunks_mut(4) {
                        chunk.copy_from_slice(&word);
                    }
                }
            }
        }
    }
}

/// How the harness lays out a port's grain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// A data grain.
    Data,
    /// A data grain that holds an event envelope.
    Events,
    /// One tick's `samples` of each channel, as 32-bit floats, one channel
    /// after the other.
    Audio { channels: usize, samples: usize },
    /// A v210 grain of `bytes`, `stride` bytes a line.
    Video {
        stride: usize,
        bytes: usize,
        frame: Frame,
    },
}

impl Layout {
    fn bytes(self) -> usize {
        match self {
            Layout::Data | Layout::Events => DATA_GRAIN_BYTES as usize,
            Layout::Audio { channels, samples } => channels * samples * 4,
            Layout::Video { bytes, .. } => bytes,
        }
    }

    fn frame(self) -> Option<Frame> {
        match self {
            Layout::Video { frame, .. } => Some(frame),
            _ => None,
        }
    }

    /// The layout of an audio or video output, or of a video input, whose
    /// flow's essence is `essence`.
    fn of(essence: Essence, rate: Rate, block: u64) -> Option<Layout> {
        match essence {
            Essence::Audio { channels } => Some(Layout::Audio {
                channels: channels as usize,
                samples: block as usize,
            }),
            Essence::Video {
                ref media_type,
                width,
                height,
                scan,
                ..
            } if media_type == "video/v210" => {
                let (bytes, _) = black_planes(&flow(essence.clone(), rate))?;
                let lines = if scan == Scan::Progressive {
                    height
                } else {
                    height / 2
                };
                let stride = bytes / lines.max(1) as usize;
                let frame = Frame { width, height };
                Some(Layout::Video {
                    stride,
                    bytes,
                    frame,
                })
            }
            _ => None,
        }
    }
}

/// The definition of a flow of `essence` at `rate`.
fn flow(essence: Essence, rate: Rate) -> String {
    let def = FlowDef {
        id: String::new(),
        label: Label::default(),
        group_hint: String::new(),
        lateness: None,
        its_shift: Vec::new(),
        ordered_merge: false,
        rate,
        essence,
    };
    def.to_json()
}

/// Why a function or a range cannot run offline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The function's declaration is refused.
    Describe(String),
    /// A component with other than one clock domain.
    Domains(usize),
    /// A port of a kind or format the harness does not run: video other
    /// than `video/v210`, or a video input without a frame cap.
    Unsupported { port: String, kind: String },
    /// A synth for a port the function does not declare as an input.
    UnknownInput(String),
    /// An empty range, one that does not start on a tick, or one whose
    /// times overflow.
    Range,
    /// A command at this index, where no tick of the range starts at or
    /// after it to apply it.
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
                write!(
                    f,
                    "a command at {at}, after the start of the range's last tick"
                )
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
pub(crate) enum Mode<'a> {
    /// Keep each tick's outcome and output bytes.
    Keep,
    /// Digests, hashes and outcomes only.
    Hash,
    /// Digests and hashes only, perturbed. A video grain is lent with
    /// stale bytes on each tick these outcomes of the plain run commit;
    /// the bytes of another tick reach no flow.
    Perturb(&'a BTreeMap<u64, Outcome>),
}

/// The parameters, the commands at their indices and the synth of each
/// fed input of a run.
pub(crate) struct Scenario<F: Component> {
    pub(crate) config: F::Config,
    pub(crate) commands: Vec<(u64, F::Command)>,
    pub(crate) inputs: BTreeMap<String, Synth>,
    /// The member names configured for each family, by family name.
    pub(crate) members: BTreeMap<String, Vec<String>>,
}

impl<F: Component> Scenario<F> {
    pub(crate) fn new(config: F::Config) -> Self {
        Scenario {
            config,
            commands: Vec::new(),
            inputs: BTreeMap::new(),
            members: BTreeMap::new(),
        }
    }

    /// What a run reads from the declaration.
    pub(crate) fn setup(&self) -> Result<Setup, Error> {
        Setup::of::<F>(&self.config, &self.inputs, &self.members)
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
        mode: Mode<'_>,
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
        mode: Mode<'_>,
        math: &(dyn IndexMath + Sync),
    ) -> Result<(Run, Signal<F>), Error> {
        let block = setup.block;
        if range.is_empty() || !range.start.is_multiple_of(block) {
            return Err(Error::Range);
        }
        // The leader stamps on the grid of ticks: an instant inside a block
        // applies at the next tick's start.
        let mut commands = Vec::new();
        for (at, cmd) in &self.commands {
            match at.checked_next_multiple_of(block) {
                Some(start) if start < range.end => commands.push((start, cmd)),
                _ => return Err(Error::AfterRange(*at)),
            }
        }
        commands.sort_by_key(|(at, _)| *at);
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
        let mut outs = Slots::new(&setup.outputs, 0, None);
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
            let due: Vec<(u64, &F::Command)> =
                std::iter::from_fn(|| pending.next_if(|(at, _)| *at <= k)).collect();
            let digests = match mode {
                Mode::Perturb(plain) => {
                    let stale = plain.get(&k) == Some(&Outcome::Write);
                    let (moved, digests) =
                        self.perturbed(live, setup, math, k..end, &due, stale)?;
                    live = moved;
                    digests
                }
                Mode::Keep | Mode::Hash => {
                    let ins = Synthed::new(&setup.inputs, k, 0, None);
                    let outcome =
                        live.tick(self, setup, math, k..end, &due, false, &ins, &mut outs)?;
                    run.outcomes.insert(k, outcome);
                    if mode == Mode::Keep {
                        for (i, port) in setup.outputs.iter().enumerate() {
                            if let Some(bytes) = outs.written(i) {
                                run.grains.insert((port.name.clone(), k), bytes.to_vec());
                            }
                        }
                    }
                    outs.digests(k, outcome)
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
        due: &[(u64, &F::Command)],
        stale: bool,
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
                // An input ring and an output ring wrap at points of their
                // own: the cuts differ on every tick of three samples or
                // more.
                let ins = Synthed::new(&setup.inputs, range.start, off, Some(n));
                let mut outs = Slots::new(&setup.outputs, off, Some(n + 1));
                if stale {
                    outs.stale = 1 + (n % 255) as u8;
                }
                let k = range.start;
                let outcome = live.tick(self, setup, math, range, due, true, &ins, &mut outs)?;
                drop(shift);
                let digests = outs.digests(k, outcome);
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
    #[expect(
        clippy::too_many_arguments,
        reason = "one tick's inputs, each from its own owner"
    )]
    fn tick(
        &mut self,
        scenario: &Scenario<F>,
        setup: &Setup,
        math: &(dyn IndexMath + Sync),
        range: Range<u64>,
        due: &[(u64, &F::Command)],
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
            #[expect(clippy::replace_box, reason = "the parameters are to lie elsewhere")]
            {
                self.params = Box::new(F::run_derive(&self.state, &scenario.config));
            }
            held("after derive")?;
        }
        let time = math.time_of(setup.rate, range.start);
        let mut t = Tick::new(range, time, ins, outs).with_members(&setup.members);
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
    /// The configured family members, which a tick's member handles name.
    members: Families,
}

struct OutPort {
    name: String,
    layout: Layout,
    /// An event output's capacity and longest event.
    events: Option<(u16, u16)>,
    /// The bytes of the grain lent and hashed: a data output's
    /// `maxBytes`, an audio or video output's whole grain.
    bytes: usize,
}

struct InPort {
    name: String,
    layout: Layout,
    synth: Option<Synth>,
}

impl Setup {
    fn of<F: Component>(
        config: &F::Config,
        synths: &BTreeMap<String, Synth>,
        given: &BTreeMap<String, Vec<String>>,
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

        let members = resolve_members(&descriptor, &values, given)?;
        let expand = |port: &Value, members: &Members| match port.get("namePattern") {
            None => vec![port["name"].as_str().unwrap_or_default().to_owned()],
            Some(_) => members
                .get(port["name"].as_str().unwrap_or_default())
                .cloned()
                .unwrap_or_default(),
        };
        // Only an audio or video input's layout reads planned caps.
        let media = component["inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|port| matches!(port["kind"].as_str(), Some("audio" | "video")));
        let planned = match media {
            true => F::plan(config, &InputFlows::new(members.clone())).map_err(|e| {
                Error::Describe(format!(
                    "plan refuses the scenario's parameters and members: {}",
                    e.reason
                ))
            })?,
            false => Plan::default(),
        };
        let unsupported = |port: &str, kind: &str| Error::Unsupported {
            port: port.to_owned(),
            kind: kind.to_owned(),
        };
        // An input's synthesised flow: a video input's at its frame cap,
        // which an output that follows it takes its geometry from.
        let mut inputs = Vec::new();
        let mut followed = BTreeMap::new();
        for (port, name) in component["inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|port| {
                expand(port, &members.inputs)
                    .into_iter()
                    .map(move |n| (port, n))
            })
        {
            let caps = planned.entry(&name).unwrap_or_else(|| port["caps"].clone());
            let count = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok());
            let layout = match port["kind"].as_str() {
                Some("data") => Layout::Data,
                Some("event") => Layout::Events,
                Some("audio") => Layout::Audio {
                    channels: count(&caps["channels"]).ok_or_else(|| {
                        Error::Describe(format!("input {name}: its caps hold no channel count"))
                    })? as usize,
                    samples: block as usize,
                },
                Some("video") => {
                    let v210 = caps["formats"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|f| f == "video/v210");
                    let frame = (
                        count(&caps["frame"]["width"]),
                        count(&caps["frame"]["height"]),
                    );
                    let (true, (Some(width), Some(height))) = (v210, frame) else {
                        return Err(unsupported(&name, "video without a v210 frame cap"));
                    };
                    let essence = Essence::Video {
                        media_type: "video/v210".into(),
                        width,
                        height,
                        scan: Scan::Progressive,
                        colorspace: "BT709".into(),
                        transfer: "SDR".into(),
                    };
                    let layout = Layout::of(essence.clone(), rate, block)
                        .ok_or_else(|| unsupported(&name, "video"))?;
                    followed.insert(name.clone(), (flow(essence, rate), (width, height)));
                    layout
                }
                kind => return Err(unsupported(&name, kind.unwrap_or_default())),
            };
            let synth = synths.get(&name).copied();
            inputs.push(InPort {
                name,
                layout,
                synth,
            });
        }
        let mut outputs = Vec::new();
        for (port, name) in component["outputs"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|port| {
                expand(port, &members.outputs)
                    .into_iter()
                    .map(move |n| (port, n))
            })
        {
            let n = |k: &str| port[k].as_u64().and_then(|v| u16::try_from(v).ok());
            let (layout, events) = match port["kind"].as_str() {
                Some("data") => (Layout::Data, None),
                Some("event") => (
                    Layout::Events,
                    Some((n("capacity").unwrap_or(0), n("maxEventBytes").unwrap_or(0))),
                ),
                Some(kind @ ("audio" | "video")) => {
                    let format = port["format"].as_str().unwrap_or_default();
                    let follows = port["geometry"]["follow"].as_str();
                    let input = follows
                        .and_then(|i| followed.get(i))
                        .map(|(def, cap): &(String, _)| (def.as_str(), *cap));
                    let essence =
                        geometry(&port["geometry"], format, &values, input).map_err(|e| {
                            Error::Describe(match e {
                                Unresolved::Config { field } => {
                                    format!("output {name}: geometry: no valid {field}")
                                }
                                Unresolved::Follow(m) => format!("output {name}: geometry: {m}"),
                            })
                        })?;
                    check_scan(&essence, rate)
                        .map_err(|m| Error::Describe(format!("output {name}: geometry: {m}")))?;
                    let layout = Layout::of(essence, rate, block)
                        .ok_or_else(|| unsupported(&name, &format!("{kind} {format}")))?;
                    (layout, None)
                }
                kind => return Err(unsupported(&name, kind.unwrap_or_default())),
            };
            let bytes = match layout {
                Layout::Data | Layout::Events => port["maxBytes"]
                    .as_u64()
                    .map_or(DATA_GRAIN_BYTES as usize, |b| b as usize),
                _ => layout.bytes(),
            };
            outputs.push(OutPort {
                name,
                layout,
                events,
                bytes,
            });
        }
        if let Some(unknown) = synths
            .keys()
            .find(|s| !inputs.iter().any(|i| &&i.name == s))
        {
            return Err(Error::UnknownInput(unknown.clone()));
        }
        let domain = Domain::new(domain_name(name));
        Ok(Setup {
            domain,
            rate,
            block,
            max_state,
            stateless,
            outputs,
            inputs,
            members,
        })
    }
}

/// A zeroed grain laid out as `layout`, `off` bytes past a [`PAGE`]
/// boundary, so its address modulo `PAGE` is `off` whatever block the
/// allocator hands out.
struct Grain {
    block: Vec<u8>,
    start: usize,
    layout: Layout,
    /// The bytes lent: the layout's, or fewer for a data output that
    /// declares its length.
    len: usize,
    /// The bytes of each audio channel lent as its first fragment, the
    /// rest as its second, as a ring that wraps lends them.
    split: usize,
}

impl Grain {
    /// `off` is below `PAGE`. With a `cut`, an audio grain of more than
    /// one sample lends each channel in two fragments, the first of
    /// `1 + cut % (samples - 1)` samples, so never empty, as a live read
    /// never lends an empty first one; without, it lends each whole.
    fn new(off: usize, layout: Layout, cut: Option<u64>) -> Grain {
        let block = vec![0; 2 * PAGE + layout.bytes()];
        let start = (PAGE - block.as_ptr() as usize % PAGE) % PAGE + off;
        let split = match (layout, cut) {
            (Layout::Audio { samples, .. }, Some(cut)) if samples > 1 => {
                4 * (1 + (cut % (samples as u64 - 1)) as usize)
            }
            (Layout::Audio { samples, .. }, _) => 4 * samples,
            _ => 0,
        };
        Grain {
            block,
            start,
            layout,
            len: layout.bytes(),
            split,
        }
    }

    fn bytes(&self) -> &[u8] {
        &self.block[self.start..][..self.len]
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.block[self.start..][..self.len]
    }

    /// The grain as `process` is lent it, `taken` whether it took it
    /// before in this tick: at the first take video is filled with `stale`
    /// and data zeroed, and a later one finds what the earlier wrote. The
    /// lane zeroes an audio block at every take.
    fn lend(&mut self, taken: &mut bool, stale: u8) -> &mut [u8] {
        let again = std::mem::replace(taken, true);
        let layout = self.layout;
        let bytes = self.bytes_mut();
        match layout {
            Layout::Audio { .. } => bytes.fill(0),
            _ if again => {}
            Layout::Video { .. } => bytes.fill(stale),
            Layout::Data | Layout::Events => bytes.fill(0),
        }
        bytes
    }

    /// An audio grain's channel count and bytes a channel; none for
    /// another.
    fn channels(&self) -> (usize, usize) {
        match self.layout {
            Layout::Audio { channels, samples } => (channels, samples * 4),
            _ => (0, 0),
        }
    }
}

impl Samples for Grain {
    fn channels(&self) -> usize {
        Grain::channels(self).0
    }

    fn channel(&self, channel: usize) -> [&[u8]; 2] {
        let (channels, bytes) = Grain::channels(self);
        assert!(channel < channels, "channel {channel} of {channels}");
        let (a, b) = self.bytes()[channel * bytes..][..bytes].split_at(self.split);
        [a, b]
    }
}

impl SamplesMut for Grain {
    fn channels(&self) -> usize {
        Grain::channels(self).0
    }

    fn channel(&mut self, channel: usize) -> [&mut [u8]; 2] {
        let (channels, bytes) = Grain::channels(self);
        assert!(channel < channels, "channel {channel} of {channels}");
        let split = self.split;
        let (a, b) = self.bytes_mut()[channel * bytes..][..bytes].split_at_mut(split);
        [a, b]
    }
}

/// The inputs of one tick, synthesised at its index.
struct Synthed {
    grains: Vec<(String, Option<Grain>)>,
}

impl Synthed {
    /// Each grain `off` bytes past a page boundary, cut as
    /// [`Grain::new`] cuts it.
    fn new(inputs: &[InPort], index: u64, off: usize, cut: Option<u64>) -> Synthed {
        let grains = inputs
            .iter()
            .map(|port| {
                let grain = port.synth.map(|synth| {
                    let mut grain = Grain::new(off, port.layout, cut);
                    synth.fill(index, port.layout, grain.bytes_mut());
                    grain
                });
                (port.name.clone(), grain)
            })
            .collect();
        Synthed { grains }
    }

    /// The grain of input `port`, if it is laid out as `kind` accepts.
    fn find(&self, port: &str, kind: fn(Layout) -> bool) -> Option<&Grain> {
        self.grains
            .iter()
            .find(|(name, grain)| name == port && grain.as_ref().is_some_and(|g| kind(g.layout)))
            .and_then(|(_, grain)| grain.as_ref())
    }
}

impl Inputs for Synthed {
    fn grain(&self, port: &str) -> Read<&[u8]> {
        let grains = |l| matches!(l, Layout::Data | Layout::Video { .. });
        self.find(port, grains)
            .map_or(Read::Missing, |g| Read::Ready(g.bytes()))
    }

    fn samples(&self, port: &str) -> Read<&dyn Samples> {
        let audio = |l| matches!(l, Layout::Audio { .. });
        self.find(port, audio)
            .map_or(Read::Missing, |g| Read::Ready(g as &dyn Samples))
    }

    fn events(&self, port: &str) -> Read<Envelope<'_>> {
        let events = |l| l == Layout::Events;
        match self.find(port, events).map(|g| Envelope::read(g.bytes())) {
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

    fn frame(&self, port: &str) -> Option<Frame> {
        self.find(port, |l| l.frame().is_some())?.layout.frame()
    }
}

/// The output grains of one tick, as [`Grain::lend`] fills them.
struct Slots {
    names: Vec<String>,
    events: Vec<Option<(u16, u16)>>,
    grains: Vec<Grain>,
    taken: Vec<bool>,
    /// The byte a video grain holds until `process` writes it, as a
    /// replica's holds what an earlier tick left there.
    stale: u8,
}

impl Slots {
    /// Each grain `off` bytes past a page boundary, cut as
    /// [`Grain::new`] cuts it.
    fn new(outputs: &[OutPort], off: usize, cut: Option<u64>) -> Slots {
        Slots {
            names: outputs.iter().map(|o| o.name.clone()).collect(),
            events: outputs.iter().map(|o| o.events).collect(),
            grains: outputs
                .iter()
                .map(|o| Grain {
                    len: o.bytes,
                    ..Grain::new(off, o.layout, cut)
                })
                .collect(),
            taken: vec![false; outputs.len()],
            stale: 0,
        }
    }

    fn take(&mut self, port: &str) -> Option<usize> {
        let i = self.names.iter().position(|n| n == port)?;
        self.grains[i].lend(&mut self.taken[i], self.stale);
        Some(i)
    }

    /// Output `i`'s grain, if `process` took it this tick.
    fn written(&self, i: usize) -> Option<&[u8]> {
        self.taken[i].then(|| self.grains[i].bytes())
    }

    /// Each output's digest of the tick at `k`.
    fn digests(&self, k: u64, outcome: Outcome) -> Vec<u128> {
        (0..self.grains.len())
            .map(|i| digest(k, outcome, self.written(i)))
            .collect()
    }

    fn reset(&mut self) {
        self.taken.fill(false);
    }
}

impl Outputs for Slots {
    fn frame(&self, port: &str) -> Option<Frame> {
        let i = self.names.iter().position(|name| name == port)?;
        self.grains[i].layout.frame()
    }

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
        let i = self.take(port).expect("an audio output of the domain");
        &mut self.grains[i]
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
            let bytes = grain.lend(taken, self.stale);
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

fn resolve_members(
    descriptor: &Value,
    values: &Value,
    given: &BTreeMap<String, Vec<String>>,
) -> Result<Families, Error> {
    // Resolve literal ports and the supplied members of each family.
    let component = &descriptor["components"][0];
    let mut names_by_side: [Vec<&str>; 2] = Default::default();
    for (side, ports) in names_by_side.iter_mut().zip(["inputs", "outputs"]) {
        for port in component[ports].as_array().into_iter().flatten() {
            let name = port["name"].as_str().unwrap_or_default();
            match port.get("namePattern") {
                None => side.push(name),
                Some(_) => side.extend(given.get(name).into_iter().flatten().map(String::as_str)),
            }
        }
    }
    let members = resolve(descriptor, values, &names_by_side[0], &names_by_side[1])
        .map_err(|e| Error::Describe(format!("members: {e}")))?;
    for (family, names) in given {
        let got = members.inputs.get(family).or(members.outputs.get(family));
        if !got.is_some_and(|got| names.iter().all(|n| got.contains(n))) {
            return Err(Error::Describe(format!(
                "members of {family}: not a family, or a name it does not take"
            )));
        }
    }
    Ok(members)
}

fn domain_name(name: &str) -> &'static str {
    // Domain needs a static name. Reuse it across harness runs.
    static NAMES: std::sync::Mutex<std::collections::BTreeSet<&'static str>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut names = NAMES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(&known) = names.get(name) {
        return known;
    }
    let kept: &'static str = Box::leak(name.to_owned().into_boxed_str());
    names.insert(kept);
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_runs_share_the_domain_name() {
        let a = domain_name("video");
        let b = domain_name(&String::from("video"));
        assert!(std::ptr::eq(a, b));
        assert_eq!(domain_name("audio"), "audio");
    }

    // As the hard-rt lane lends them: the second take of a video or data
    // grain in a tick finds what the first wrote, that of an audio block
    // finds zeros, and the next tick's first take is filled anew.
    #[test]
    fn a_second_take_in_a_tick_keeps_a_grain_and_zeroes_a_block() {
        let video = Layout::Video {
            stride: 4,
            bytes: 16,
            frame: Frame {
                width: 1,
                height: 4,
            },
        };
        let audio = Layout::Audio {
            channels: 1,
            samples: 4,
        };
        let outputs = [("video", video), ("data", Layout::Data), ("audio", audio)];
        let outputs = outputs.map(|(name, layout)| OutPort {
            name: name.into(),
            layout,
            events: None,
            bytes: layout.bytes(),
        });
        let mut outs = Slots::new(&outputs, 0, None);
        outs.stale = 9;
        for _ in 0..2 {
            outs.reset();
            for port in ["video", "data"] {
                outs.grain(port)[0] = 1;
            }
            outs.samples("audio").channel(0)[0][0] = 1;
            assert_eq!(outs.grain("video")[..2], [1, 9]);
            assert_eq!(outs.grain("data")[..2], [1, 0]);
            assert_eq!(outs.samples("audio").channel(0)[0][..2], [0, 0]);
        }
    }

    // A cut lends each channel in two fragments, neither empty, as a live
    // read that wraps lends them; no cut, or one sample, lends it whole.
    #[test]
    fn a_cut_lends_two_fragments_neither_empty() {
        let audio = Layout::Audio {
            channels: 2,
            samples: 48,
        };
        for cut in 0..100 {
            let grain = Grain::new(0, audio, Some(cut));
            let [a, b] = Samples::channel(&grain, 1);
            assert!(!a.is_empty() && !b.is_empty(), "cut {cut}");
            assert_eq!(a.len() + b.len(), 48 * 4);
        }
        let whole = Grain::new(0, audio, None);
        assert!(Samples::channel(&whole, 0)[1].is_empty());
        let one = Layout::Audio {
            channels: 1,
            samples: 1,
        };
        assert!(Samples::channel(&Grain::new(0, one, Some(5)), 0)[1].is_empty());
    }

    // The golden harness lends several outputs at once: each is that
    // output's zeroed grain, counted as taken, an event output's with its
    // envelope started; an output not named stays untaken.
    #[test]
    fn the_harness_lends_outputs_at_once() {
        let port = |name: &str, layout, events| OutPort {
            name: name.into(),
            layout,
            events,
            bytes: 38,
        };
        let outputs = [
            port("a", Layout::Data, None),
            port("b", Layout::Data, None),
            port("cues", Layout::Events, Some((2, 4))),
        ];
        let mut slots = Slots::new(&outputs, 0, None);
        slots.grains[1].bytes_mut().fill(9);
        let mut out: [&mut [u8]; 2] = Default::default();
        slots.grains(&["cues", "b"], &mut out);
        let [cues, b] = out;
        assert_eq!(Envelope::read(cues).unwrap().events().count(), 0);
        // As many bytes as the output declares, as the runtime lends: code
        // that writes past them fails here, not on air.
        assert_eq!(b, [0; 38]);
        b[0] = 7;
        assert_eq!(slots.taken, [false, true, true]);
        assert_eq!(slots.written(1).map(|g| g[0]), Some(7));
    }
    use xxhash_rust::xxh3::xxh3_128;

    fn grain(synth: Synth, index: u64, layout: Layout) -> Vec<u8> {
        let mut grain = vec![0xa5; layout.bytes()];
        synth.fill(index, layout, &mut grain);
        grain
    }

    // The same name's audio and v210 forms hold the values its doc
    // states, and their hashes change only with a new name.
    #[test]
    fn index_stamp_samples_and_lines_are_pinned() {
        let audio = Layout::Audio {
            channels: 2,
            samples: 4,
        };
        let samples = grain(Synth::IndexStamp, 65_534, audio);
        let floats: Vec<f32> = samples
            .chunks(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        let at = |step: f32| step / 65536.0 - 0.5;
        assert_eq!(floats[..4], [at(65534.0), at(65535.0), at(0.0), at(1.0)]);
        assert_eq!(floats[4..], [at(65532.0), at(65534.0), at(0.0), at(2.0)]);
        let video = Layout::Video {
            stride: 128,
            bytes: 2 * 128,
            frame: Frame {
                width: 48,
                height: 2,
            },
        };
        let lines = grain(Synth::IndexStamp, 1023, video);
        let word = |b: &[u8]| u32::from_le_bytes(b.try_into().unwrap());
        let top = 1023 | 1023 << 10 | 1023 << 20;
        assert!(lines[..128].chunks(4).all(|w| word(w) == top));
        assert!(lines[128..].chunks(4).all(|w| word(w) == 0));
        assert_eq!(
            [xxh3_128(&samples), xxh3_128(&lines)],
            [
                0x7993_fb81_43cb_9e35_d812_65d8_fcea_2039,
                0xbfb7_d13c_5f7d_37fa_0850_ed71_2595_2061,
            ]
        );
    }

    // An audio output is lent zeroed, one channel after the other, and an
    // audio input reads back the channels it was synthesised with.
    #[test]
    fn audio_grains_are_read_and_written_by_channel() {
        let audio = Layout::Audio {
            channels: 3,
            samples: 2,
        };
        let outputs = [OutPort {
            name: "out".into(),
            layout: audio,
            events: None,
            bytes: audio.bytes(),
        }];
        let mut slots = Slots::new(&outputs, 0, None);
        slots.grains[0].bytes_mut().fill(9);
        let samples = Outputs::samples(&mut slots, "out");
        assert_eq!(SamplesMut::channels(samples), 3);
        let [first, rest] = SamplesMut::channel(samples, 1);
        assert_eq!((first.len(), rest.len()), (8, 0));
        assert!(first.iter().all(|&b| b == 0));
        first.fill(1);
        let written = slots.written(0).unwrap();
        assert_eq!(written.iter().filter(|&&b| b == 1).count(), 8);
        assert_eq!(written[8..16], [1; 8]);

        let inputs = [InPort {
            name: "in".into(),
            layout: audio,
            synth: Some(Synth::IndexStamp),
        }];
        let synthed = Synthed::new(&inputs, 4, 0, None);
        let Read::Ready(read) = Inputs::samples(&synthed, "in") else {
            panic!("an audio input reads its synth");
        };
        let mut stamped = vec![0; audio.bytes()];
        Synth::IndexStamp.fill(4, audio, &mut stamped);
        assert_eq!(read.channel(2), [&stamped[16..], &[][..]]);
        assert!(matches!(Inputs::grain(&synthed, "in"), Read::Missing));
    }

    // A synth's bytes are fixed under its name: these hashes change only
    // with a new name.
    #[test]
    fn index_stamp_grains_are_pinned_in_both_forms() {
        let data = grain(Synth::IndexStamp, 5, Layout::Data);
        assert!(data.chunks(8).all(|c| c == 5u64.to_le_bytes()));
        let late = (1 << 40) + 3;
        let events = grain(Synth::IndexStamp, late, Layout::Events);
        let envelope = Envelope::read(&events).unwrap();
        assert_eq!(
            envelope.events().collect::<Vec<_>>(),
            [&late.to_le_bytes()[..]]
        );
        let grains = [
            data,
            grain(Synth::IndexStamp, late, Layout::Data),
            grain(Synth::IndexStamp, 5, Layout::Events),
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
