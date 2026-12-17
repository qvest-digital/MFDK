//! One clock domain's tick loop, which the hard-rt and the pull host run:
//! its inputs and outputs, the views a tick reads and writes, and the
//! commit or withhold of every tick.
//!
//! A tick runs once it is due and its params cover it. The heads of its
//! inputs are polled at that instant: an input whose head has not reached
//! the tick's index has failed for the tick, whatever arrives later. Each
//! input is read when `process` first asks for it, and every input it did
//! not ask for is read after it, so every input gates the tick. A failed
//! read hands `process` the input's declared fill.
//!
//! The computed tick waits in the pending queue for its commit: a
//! singleton's at its earliest commit, a replica's once its fence decides.
//! A tick the runtime withholds is committed as such at its last instant:
//! a replica's outputs INVALID or as zeros, a singleton's filled.

use std::cell::{Cell, UnsafeCell};
use std::collections::VecDeque;
use std::ops::Range;

use mfdk_describe::describe::{ENVELOPE_HEADER_BYTES, Fill};
use mfdk_describe::envelope::{Envelope, EnvelopeWriter};
use mfdk_describe::tick::{Inputs, Outcome, Outputs, Read, Samples, SamplesMut};
use mfdk_mxl::domain::{Domain, Error as DomainError};
use mfdk_mxl::flow::{Essence, FlowDef, Format};
use mfdk_mxl::read::{Failure, Reader, SampleView, input_range};
use mfdk_mxl::write::{GrainWriter, SampleWriter, WriteError};
use mfdk_time::{IndexMath, Rate};

use crate::params::Taker;
use crate::ring::{Consumer, Producer, ring};
use crate::schedule::{Profile, Schedule, Times};
use crate::token::{Holder, Token};

/// How often a tick waiting for its fence or its params polls them.
pub const POLL_NS: u64 = 500_000;

/// The reports a lane keeps for the control side before it drops one.
pub const REPORTS: usize = 1024;

/// Why a tick was withheld.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// Computed past its bound.
    Late,
    /// A read failed, and the fence did not let the tick commit through.
    Degraded,
    /// `process` returned `Suspect`.
    Suspect,
    /// The params did not cover the tick by its due time.
    Preparation,
    /// The fence did not pass the tick, or another writer was found.
    Fence,
}

/// What became of a tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    Committed,
    /// A singleton's tick committed past its bound: a deadline miss.
    Late,
    /// Committed INVALID by the function's own rule.
    Invalid,
    /// A singleton's tick the runtime wrote with each output's fill.
    Filled(Reason),
    /// A replica's tick committed INVALID, or as zeros for audio.
    Withheld(Reason),
}

/// What a lane reports to the control side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Report {
    Tick {
        tick: u64,
        fate: Fate,
    },
    /// A singleton beyond its catch-up budget resumed at tick `to`; the
    /// ticks from `from` were neither computed nor written.
    Gap {
        from: u64,
        to: u64,
    },
    /// Another writer moved output `output`'s head; the output stopped.
    Foreign {
        output: usize,
        tick: u64,
    },
    /// A write of output `output` failed.
    WriteFailed {
        output: usize,
        tick: u64,
    },
    /// Input `input` reads a flow the opener opened again.
    Reopen {
        input: usize,
    },
}

/// Why a lane stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// Asked to.
    Stopped,
    /// A replica beyond its catch-up budget: it resyncs or rejoins.
    Beyond { tick: u64, newest: u64 },
    /// `process` panicked.
    Fault { tick: u64 },
    /// The next tick has no instants on the timeline.
    Timeline,
}

/// A replicated tick waiting for its commit, as its fence sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held {
    pub tick: u64,
    pub times: Times,
    /// K, the compute allowance.
    pub allowance: u64,
    /// A digest of the inputs whose read failed; 0 when none did.
    pub digest: u64,
    /// False for `Suspect`: equal digests of nothing prove nothing.
    pub may_commit_through: bool,
}

/// The fence of a replicated profile: whether a computed tick commits.
pub trait Fence {
    /// `Some(true)` to commit, `Some(false)` to withhold, `None` while
    /// it waits. Asked again until it answers, never past the tick's last
    /// instant.
    fn decide(&mut self, held: &Held, now: u64) -> Option<bool>;
}

/// An input of the domain.
#[derive(Debug, Clone)]
pub struct InputSpec {
    /// The port name `process` reads it by.
    pub name: String,
    /// The flow id.
    pub flow: String,
    pub format: Format,
    /// A data input carrying event envelopes.
    pub events: bool,
    pub rate: Rate,
    /// The content offset, in input indices.
    pub offset: u64,
    pub fill: Fill,
    /// The channels of an audio input's fill.
    pub channels: usize,
}

/// An output of the domain.
#[derive(Debug, Clone)]
pub struct OutputSpec {
    /// The port name `process` writes it by.
    pub name: String,
    /// The definition of the member flow the replica writes.
    pub def: FlowDef,
    /// What a singleton writes for a tick it withholds.
    pub fill: Fill,
    /// An event output's capacity and longest event, in bytes.
    pub events: Option<(u16, u16)>,
}

/// Why a lane cannot be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// An output's flow cannot be written.
    Output(DomainError),
    /// A fill that needs the port's geometry, which this runtime does not
    /// render yet: black and constant.
    Fill { port: String, fill: Fill },
}

#[derive(Clone, Copy)]
enum Got {
    Unread,
    Grain(&'static [u8]),
    Samples,
    Events(Envelope<'static>),
    Failed,
}

/// A fill view of an audio input: zeros on every channel.
struct Silence {
    zeros: Vec<u8>,
    channels: usize,
    bytes: Cell<usize>,
}

impl Samples for Silence {
    fn channels(&self) -> usize {
        self.channels
    }

    fn channel(&self, channel: usize) -> [&[u8]; 2] {
        assert!(channel < self.channels, "no channel {channel}");
        [&self.zeros[..self.bytes.get()], &[]]
    }
}

/// An input of a running lane.
pub(crate) struct Input<'d, 'l> {
    pub(crate) spec: InputSpec,
    pub(crate) reader: Option<Reader<'d, 'l>>,
    /// The inode of the reader's flow data file, which the opener compares.
    pub(crate) inode: u64,
    range: Range<u64>,
    arrived: bool,
    got: Cell<Got>,
    /// The view of an audio read, valid for the tick.
    samples: UnsafeCell<Option<SampleView<'static>>>,
    /// The last good grain of a discrete input with a repeat fill.
    held: UnsafeCell<Vec<u8>>,
    held_len: Cell<usize>,
    held_index: Cell<Option<u64>>,
    last_good: Cell<Option<u64>>,
    silence: Silence,
    /// An envelope of no events, an event input's empty fill.
    empty: [u8; ENVELOPE_HEADER_BYTES as usize],
    /// The head last seen to move, and when.
    pub(crate) watch: (u64, u64),
}

// SAFETY: the cells are touched only by the thread that runs the lane's
// ticks; the opener reaches an input only through rings.
unsafe impl Send for Input<'_, '_> {}

impl<'d, 'l> Input<'d, 'l> {
    fn new(spec: InputSpec, reader: Option<Reader<'d, 'l>>, slot: usize, block: usize) -> Self {
        let channels = spec.channels;
        let mut empty = [0; ENVELOPE_HEADER_BYTES as usize];
        EnvelopeWriter::start(&mut empty, 0, 0);
        Input {
            spec,
            reader,
            inode: 0,
            range: 0..0,
            arrived: false,
            got: Cell::new(Got::Unread),
            samples: UnsafeCell::new(None),
            held: UnsafeCell::new(vec![0; slot]),
            held_len: Cell::new(0),
            held_index: Cell::new(None),
            last_good: Cell::new(None),
            silence: Silence {
                zeros: vec![0; block * 4],
                channels,
                bytes: Cell::new(0),
            },
            empty,
            watch: (u64::MAX, 0),
        }
    }

    /// Clears the tick's views: before a new tick, and before the reader
    /// is swapped.
    pub(crate) fn clear(&mut self) {
        self.got.set(Got::Unread);
        *self.samples.get_mut() = None;
    }

    /// Reads the input for the tick once; later calls return the same.
    fn read(&self) -> Got {
        if !matches!(self.got.get(), Got::Unread) {
            return self.got.get();
        }
        let got = match (&self.reader, self.arrived) {
            (None, _) => Got::Failed,
            (Some(_), false) => Got::Failed,
            (Some(reader), true) if self.spec.format == Format::Audio => {
                match reader.samples(self.range.clone()) {
                    Ok(view) => {
                        // SAFETY: the view borrows this input's reader,
                        // which stays until `clear`, and so does the view;
                        // every reference handed out borrows `self`. No
                        // view of the tick is out yet: `got` was Unread.
                        unsafe {
                            *self.samples.get() = Some(std::mem::transmute::<
                                SampleView<'_>,
                                SampleView<'static>,
                            >(view))
                        };
                        Got::Samples
                    }
                    Err(_) => Got::Failed,
                }
            }
            (Some(reader), true) => match reader.grain(self.range.start) {
                // SAFETY: as for the samples: the bytes are the reader's
                // until `clear`, and references to them borrow `self`.
                Ok(view) => {
                    let bytes: &'static [u8] = unsafe { std::mem::transmute(view.payload) };
                    self.last_good.set(Some(self.range.start));
                    if self.spec.events {
                        match Envelope::read(bytes) {
                            Ok(envelope) => Got::Events(envelope),
                            Err(_) => Got::Failed,
                        }
                    } else {
                        Got::Grain(bytes)
                    }
                }
                Err(_) => Got::Failed,
            },
        };
        if matches!(got, Got::Failed) && self.spec.fill == Fill::Repeat {
            self.hold();
        }
        self.got.set(got);
        got
    }

    /// Copies the last good grain into the held slot, when it is not there
    /// yet and the ring still holds it.
    fn hold(&self) {
        let (Some(good), Some(reader)) = (self.last_good.get(), &self.reader) else {
            return;
        };
        if self.held_index.get() == Some(good) {
            return;
        }
        if let Ok(view) = reader.grain(good) {
            // SAFETY: no view of the held slot is out: this runs once per
            // tick, from `read` while `got` is Unread, and views of earlier
            // ticks ended with their tick's borrow of the lane.
            let held = unsafe { &mut *self.held.get() };
            let n = view.payload.len().min(held.len());
            held[..n].copy_from_slice(&view.payload[..n]);
            self.held_len.set(n);
            self.held_index.set(Some(good));
        }
    }

    fn held(&self) -> &[u8] {
        // SAFETY: the held slot is written only by `hold`, never while a
        // reference to it is out.
        let held = unsafe { &*self.held.get() };
        &held[..self.held_len.get()]
    }

    fn grain(&self) -> Read<&[u8]> {
        match self.read() {
            Got::Grain(bytes) => Read::Ready(bytes),
            Got::Failed => match self.spec.fill {
                Fill::Repeat => Read::Filled(self.held()),
                Fill::Empty => Read::Filled(&[]),
                _ => Read::Missing,
            },
            _ => Read::Missing,
        }
    }

    fn samples(&self) -> Read<&dyn Samples> {
        match self.read() {
            // SAFETY: written by `read` before `got` became Samples.
            Got::Samples => match unsafe { &*self.samples.get() } {
                Some(view) => Read::Ready(view),
                None => Read::Missing,
            },
            Got::Failed if self.spec.fill == Fill::Silence => Read::Filled(&self.silence),
            _ => Read::Missing,
        }
    }

    fn events(&self) -> Read<Envelope<'_>> {
        let empty = || Envelope::read(&self.empty).expect("an empty envelope");
        match self.read() {
            Got::Events(envelope) => Read::Ready(envelope),
            Got::Failed => match self.spec.fill {
                Fill::Repeat => {
                    Read::Filled(Envelope::read(self.held()).unwrap_or_else(|_| empty()))
                }
                Fill::Empty => Read::Filled(empty()),
                _ => Read::Missing,
            },
            _ => Read::Missing,
        }
    }

    fn failed(&self) -> bool {
        matches!(self.read(), Got::Failed)
    }
}

/// An audio block rendered off the flow's ring, copied in at commit.
pub(crate) struct Block {
    bytes: Vec<u8>,
    channels: usize,
}

impl Samples for Block {
    fn channels(&self) -> usize {
        self.channels
    }

    fn channel(&self, channel: usize) -> [&[u8]; 2] {
        let n = self.bytes.len() / self.channels;
        [&self.bytes[channel * n..(channel + 1) * n], &[]]
    }
}

impl SamplesMut for Block {
    fn channels(&self) -> usize {
        self.channels
    }

    fn channel(&mut self, channel: usize) -> [&mut [u8]; 2] {
        let n = self.bytes.len() / self.channels;
        [&mut self.bytes[channel * n..(channel + 1) * n], &mut []]
    }
}

enum Writer<'d, 'l> {
    Grains(Box<GrainWriter<'d, 'l>>),
    Samples(Box<SampleWriter<'d, 'l>>, Vec<Block>),
}

/// An event output's capacity and longest event, in bytes.
type Events = Option<(u16, u16)>;

/// What the thread that holds an output's token uses.
pub(crate) struct Writing<'d, 'l> {
    writer: Writer<'d, 'l>,
    /// A reader of the output's own flow: its head, and the last good
    /// grain a repeat fill writes again.
    own: Reader<'d, 'l>,
    /// The head after this writer's last commit.
    seen: u64,
    pub(crate) foreign: bool,
    scratch: Vec<u8>,
    scratch_block: Block,
    last_valid: Option<u64>,
    /// The tick whose slot `process` opened.
    opened: Option<u64>,
}

/// An output of a running lane.
pub(crate) struct Output<'d, 'l> {
    pub(crate) name: String,
    pub(crate) fill: Fill,
    events: Events,
    pub(crate) token: Token,
    cell: UnsafeCell<Writing<'d, 'l>>,
}

// SAFETY: `cell` is used by one thread at a time: the hard-rt host's only
// thread, or in the pull host the holder of `token`, whose claim acquires
// and whose release releases the writer state.
unsafe impl Sync for Output<'_, '_> {}
// SAFETY: as for Sync; the libmxl writer and readers are Send.
unsafe impl Send for Output<'_, '_> {}

impl<'d, 'l> Output<'d, 'l> {
    /// The writer state.
    ///
    /// # Safety
    ///
    /// The caller is the one thread using the output: the hard-rt host, or
    /// in the pull host the holder of `token`.
    #[allow(clippy::mut_from_ref)]
    pub(crate) unsafe fn writing(&self) -> &mut Writing<'d, 'l> {
        // SAFETY: the caller's contract.
        unsafe { &mut *self.cell.get() }
    }
}

impl Writing<'_, '_> {
    /// Checks the head for another writer's commit; true when found now.
    pub(crate) fn check_foreign(&mut self) -> bool {
        if self.foreign {
            return false;
        }
        match self.own.head() {
            Ok(head) if head != self.seen => {
                self.foreign = true;
                true
            }
            _ => false,
        }
    }

    /// The grain `process` writes for tick `k`: in place, staged or scratch.
    fn grain(&mut self, k: u64, place: Place, events: Events) -> &mut [u8] {
        self.opened = Some(k);
        let Writer::Grains(w) = &mut self.writer else {
            return &mut [];
        };
        let bytes = match place {
            Place::Flow if !self.foreign => {
                if w.held() == Some(k) || w.begin(k).is_ok() {
                    w.payload()
                } else {
                    None
                }
            }
            Place::Staged if !self.foreign => Some(w.stage(k)),
            _ => None,
        };
        let bytes = match bytes {
            Some(bytes) => bytes,
            None => {
                self.scratch.fill(0);
                &mut self.scratch[..]
            }
        };
        if let Some((capacity, max)) = events {
            EnvelopeWriter::start(bytes, capacity, max);
        }
        bytes
    }

    fn block(&mut self, k: u64, place: Place) -> &mut Block {
        self.opened = Some(k);
        let ring = match &self.writer {
            Writer::Samples(_, blocks) if !self.foreign && place != Place::Scratch => {
                Some((k % blocks.len() as u64) as usize)
            }
            _ => None,
        };
        let block = match (ring, &mut self.writer) {
            (Some(i), Writer::Samples(_, blocks)) => &mut blocks[i],
            _ => &mut self.scratch_block,
        };
        block.bytes.fill(0);
        block
    }

    /// Commits tick `k` as `process` left it: valid content, or INVALID by
    /// the function's rule. An output `process` did not open is withheld.
    pub(crate) fn commit(
        &mut self,
        k: u64,
        range: Range<u64>,
        valid: bool,
    ) -> Result<(), WriteError> {
        if self.foreign {
            return Ok(());
        }
        let opened = self.opened == Some(k);
        let result = match &mut self.writer {
            Writer::Grains(w) if w.held() == Some(k) => w.finish(valid && opened),
            Writer::Grains(w) if opened && valid && w.staged() => w.commit_staged(k),
            Writer::Grains(w) => w.write_invalid(k),
            Writer::Samples(w, blocks) if opened && valid => {
                let n = blocks.len() as u64;
                w.write(range.clone(), &blocks[(k % n) as usize])
            }
            Writer::Samples(w, _) => w.write_zeros(range.clone()),
        };
        self.committed(k, range, result, valid && opened)
    }

    /// Withholds tick `k`: INVALID or zeros, or for a singleton its fill.
    pub(crate) fn withhold(
        &mut self,
        k: u64,
        range: Range<u64>,
        fill: Option<(Fill, Events)>,
    ) -> Result<(), WriteError> {
        if self.foreign {
            return Ok(());
        }
        let mut valid = false;
        let result = match (&mut self.writer, fill) {
            (Writer::Grains(w), Some((Fill::Repeat, _))) if self.last_valid.is_some() => {
                let last = self.last_valid.expect("matched");
                // Copied out first: grain k may reuse the last grain's slot.
                let copied = self.own.grain(last).map(|view| {
                    let n = self.scratch.len().min(view.payload.len());
                    self.scratch[..n].copy_from_slice(&view.payload[..n]);
                    n
                });
                match copied {
                    Ok(n) => {
                        valid = true;
                        open_held(w, k).and_then(|()| {
                            w.payload().expect("held open")[..n]
                                .copy_from_slice(&self.scratch[..n]);
                            w.finish(true)
                        })
                    }
                    Err(_) => invalid(w, k),
                }
            }
            (Writer::Grains(w), Some((Fill::Empty, events))) => {
                valid = true;
                open_held(w, k).and_then(|()| {
                    if let Some((capacity, max)) = events {
                        EnvelopeWriter::start(w.payload().expect("held open"), capacity, max);
                    }
                    w.finish(true)
                })
            }
            (Writer::Grains(w), _) => invalid(w, k),
            (Writer::Samples(w, _), _) => w.write_zeros(range.clone()),
        };
        self.committed(k, range, result, valid)
    }

    fn committed(
        &mut self,
        k: u64,
        range: Range<u64>,
        result: Result<(), WriteError>,
        valid: bool,
    ) -> Result<(), WriteError> {
        result?;
        match &self.writer {
            Writer::Grains(_) => {
                self.seen = k;
                if valid {
                    self.last_valid = Some(k);
                }
            }
            Writer::Samples(..) => self.seen = range.end,
        }
        Ok(())
    }
}

/// Grain `k` held open in `w`, opened now unless it already is.
fn open_held(w: &mut GrainWriter<'_, '_>, k: u64) -> Result<(), WriteError> {
    if w.held() == Some(k) {
        Ok(())
    } else {
        w.begin(k)
    }
}

fn invalid(w: &mut GrainWriter<'_, '_>, k: u64) -> Result<(), WriteError> {
    if w.held() == Some(k) {
        w.finish(false)
    } else {
        w.write_invalid(k)
    }
}

/// Where `process` writes an output's tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    /// The flow's grain, held open until the commit: depth 1.
    Flow,
    /// A staging buffer or hold-ring block, copied in at commit.
    Staged,
    /// Scratch: the runtime already withholds the tick.
    Scratch,
}

/// The views of one tick's inputs.
pub(crate) struct TickInputs<'a, 'd, 'l>(pub(crate) &'a [Input<'d, 'l>]);

impl TickInputs<'_, '_, '_> {
    fn find(&self, port: &str) -> Option<&Input<'_, '_>> {
        self.0.iter().find(|i| i.spec.name == port)
    }
}

impl Inputs for TickInputs<'_, '_, '_> {
    fn grain(&self, port: &str) -> Read<&[u8]> {
        self.find(port).map_or(Read::Missing, Input::grain)
    }

    fn samples(&self, port: &str) -> Read<&dyn Samples> {
        self.find(port).map_or(Read::Missing, Input::samples)
    }

    fn events(&self, port: &str) -> Read<Envelope<'_>> {
        self.find(port).map_or(Read::Missing, Input::events)
    }
}

/// The slots of one tick's outputs.
pub(crate) struct TickOutputs<'a, 'd, 'l> {
    pub(crate) outputs: &'a [Output<'d, 'l>],
    pub(crate) tick: u64,
    pub(crate) place: Place,
    /// The pull host's step claims each output's token for the tick.
    pub(crate) claim: bool,
}

impl<'d, 'l> TickOutputs<'_, 'd, 'l> {
    fn open(&mut self, port: &str) -> Option<(&mut Writing<'d, 'l>, Place, Events)> {
        let output = self.outputs.iter().find(|o| o.name == port)?;
        let mut place = self.place;
        if self.claim {
            // SAFETY: a held token is the claim on the writer state; a
            // claim that fails leaves it to the clock thread, and this
            // thread uses only the scratch slot, which nothing else
            // touches while the step runs.
            let held = output.token.claim(self.tick, Holder::Step);
            if !held && !Self::holds(output, self.tick) {
                place = Place::Scratch;
            }
        }
        // SAFETY: the hard-rt host's one thread, or the token's holder.
        let writing = unsafe { output.writing() };
        Some((writing, place, output.events))
    }

    /// The step already holds the output's token for `tick`.
    fn holds(output: &Output<'_, '_>, tick: u64) -> bool {
        output.token.turn() == tick && !output.token.claim(tick, Holder::Clock) && {
            // The claim above failed: someone holds the tick. The step
            // opened it earlier in this tick only if `opened` says so.
            // SAFETY: read only; the step is the one writer of `opened`.
            unsafe { output.writing() }.opened == Some(tick)
        }
    }
}

impl Outputs for TickOutputs<'_, '_, '_> {
    fn grain(&mut self, port: &str) -> &mut [u8] {
        let tick = self.tick;
        match self.open(port) {
            Some((w, place, events)) => w.grain(tick, place, events),
            None => &mut [],
        }
    }

    fn samples(&mut self, port: &str) -> &mut dyn SamplesMut {
        let tick = self.tick;
        let (w, place, _) = self.open(port).expect("an audio output of the domain");
        w.block(tick, place)
    }

    fn events(&mut self, port: &str) -> EnvelopeWriter<'_> {
        let tick = self.tick;
        let (w, place, events) = self.open(port).expect("an event output of the domain");
        let (capacity, max) = events.unwrap_or((0, 0));
        let bytes = w.grain(tick, place, None);
        EnvelopeWriter::start(bytes, capacity, max)
    }
}

/// A computed tick waiting for its commit.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pending {
    pub(crate) tick: u64,
    pub(crate) times: Times,
    pub(crate) outcome: Outcome,
    /// Withheld by the runtime before or while it ran.
    pub(crate) withheld: Option<Reason>,
    pub(crate) digest: u64,
    pub(crate) done: u64,
}

/// What to do with a pending tick now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Commit(Fate),
    Withhold(Reason),
}

/// The links to the opener thread.
pub(crate) struct Links<'d, 'l> {
    pub(crate) requests: Producer<(usize, u64, bool)>,
    pub(crate) opened: Consumer<(usize, Option<Reader<'d, 'l>>, u64)>,
    pub(crate) returns: Producer<Reader<'d, 'l>>,
}

/// One clock domain: its schedule, params, inputs and outputs, and the
/// ticks computed and not yet committed.
pub struct Lane<'d, 'l, P, M> {
    pub(crate) schedule: Schedule<M>,
    pub(crate) depth: u8,
    pub(crate) params: Taker<P>,
    pub(crate) inputs: Vec<Input<'d, 'l>>,
    pub(crate) outputs: Vec<Output<'d, 'l>>,
    /// The next tick to compute.
    pub(crate) next: u64,
    pub(crate) pending: VecDeque<Pending>,
    pub(crate) fence: Option<Box<dyn Fence + Send>>,
    pub(crate) reports: Producer<Report>,
    /// Reports dropped because the ring was full.
    pub dropped: u64,
    pub(crate) links: Links<'d, 'l>,
    pub(crate) stall_ns: u64,
}

/// The lane's end of the opener thread.
pub struct OpenerEnd<'d, 'l> {
    pub(crate) domain: &'d Domain<'l>,
    pub(crate) flows: Vec<(String, Format)>,
    pub(crate) rate: Rate,
    pub(crate) requests: Consumer<(usize, u64, bool)>,
    pub(crate) opened: Producer<(usize, Option<Reader<'d, 'l>>, u64)>,
    pub(crate) returns: Consumer<Reader<'d, 'l>>,
}

impl<'d, 'l, P, M: IndexMath> Lane<'d, 'l, P, M> {
    /// A lane on `domain` from tick `first`, with the readers of its inputs
    /// opened where their flows exist and the member flows of its outputs
    /// created. A replicated profile needs a `fence`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        domain: &'d Domain<'l>,
        schedule: Schedule<M>,
        depth: u8,
        first: u64,
        params: Taker<P>,
        inputs: Vec<InputSpec>,
        outputs: Vec<OutputSpec>,
        fence: Option<Box<dyn Fence + Send>>,
    ) -> Result<(Self, Consumer<Report>, OpenerEnd<'d, 'l>), Error> {
        let rate = schedule.rate();
        let tick_ns = schedule.tick_ns();
        // Ticks from due to last instant, and one being computed.
        let span = schedule
            .times(first)
            .map_or(0, |t| (t.withhold - t.due) / tick_ns.max(1));
        let capacity = span as usize + 2;
        for (port, fill) in inputs
            .iter()
            .map(|i| (&i.name, i.fill))
            .chain(outputs.iter().map(|o| (&o.name, o.fill)))
        {
            if matches!(fill, Fill::Black | Fill::Constant) {
                return Err(Error::Fill {
                    port: port.clone(),
                    fill,
                });
            }
        }
        let tick = schedule.range(first).map_or(1, |r| r.end - r.start);
        let lanes_inputs = inputs
            .into_iter()
            .map(|spec| {
                let reader = domain.reader(&spec.flow, spec.format, rate).ok();
                let inode = reader
                    .as_ref()
                    .map_or(0, |_| data_inode(domain, &spec.flow));
                // The most samples of the input's rate within one tick.
                let block = schedule
                    .math()
                    .range_of(rate, 0..tick, spec.rate)
                    .end
                    .saturating_add(1) as usize;
                let slot = reader.as_ref().map_or(0, |r| r.slot() as usize);
                let mut input = Input::new(spec, reader, slot.max(DATA_SLOT), block);
                input.inode = inode;
                input
            })
            .collect::<Vec<_>>();
        let mut lane_outputs = Vec::with_capacity(outputs.len());
        for spec in outputs {
            lane_outputs.push(output(domain, spec, depth, capacity, tick, first)?);
        }
        let (reports, reports_rx) = ring(REPORTS);
        let (requests, requests_rx) = ring(lanes_inputs.len().max(1));
        let (opened_tx, opened) = ring(lanes_inputs.len().max(1));
        let (returns, returns_rx) = ring(lanes_inputs.len().max(1));
        let opener = OpenerEnd {
            domain,
            flows: lanes_inputs
                .iter()
                .map(|i| (i.spec.flow.clone(), i.spec.format))
                .collect(),
            rate,
            requests: requests_rx,
            opened: opened_tx,
            returns: returns_rx,
        };
        let lane = Lane {
            stall_ns: (50 * tick_ns).max(2_000_000_000),
            schedule,
            depth,
            params,
            inputs: lanes_inputs,
            outputs: lane_outputs,
            next: first,
            pending: VecDeque::with_capacity(capacity),
            fence,
            reports,
            dropped: 0,
            links: Links {
                requests,
                opened,
                returns,
            },
        };
        Ok((lane, reports_rx, opener))
    }

    pub(crate) fn report(&mut self, report: Report) {
        if self.reports.push(report).is_err() {
            self.dropped += 1;
        }
    }

    /// Where `process` writes a tick the runtime does not yet withhold.
    pub(crate) fn place(&self) -> Place {
        if self.depth == 1 {
            Place::Flow
        } else {
            Place::Staged
        }
    }

    /// Between two ticks, hands the opener the reader of an input whose
    /// flow was created again, which libmxl must release before it opens
    /// the new flow, and takes the readers the opener opened.
    pub(crate) fn swap_readers(&mut self) {
        while let Some((i, reader, inode)) = self.links.opened.pop() {
            let input = &mut self.inputs[i];
            input.clear();
            input.watch = (u64::MAX, 0);
            match reader {
                Some(reader) => {
                    input.reader = Some(reader);
                    input.inode = inode;
                    if self.reports.push(Report::Reopen { input: i }).is_err() {
                        self.dropped += 1;
                    }
                }
                None => {
                    input.inode = 0;
                    if let Some(old) = input.reader.take() {
                        // The opener releases it: never on this thread.
                        if let Err(old) = self.links.returns.push(old) {
                            std::mem::forget(old);
                        }
                    }
                }
            }
        }
    }

    /// Polls each input's head at tick `k`'s due time, and each output's
    /// head for another writer. A head that has not moved for the stall
    /// time, or an input without a reader, is sent to the opener.
    pub(crate) fn prepare(&mut self, k: u64, now: u64) {
        let math = self.schedule.math();
        let rate = self.schedule.rate();
        let Some(range) = self.schedule.range(k) else {
            return;
        };
        for (i, input) in self.inputs.iter_mut().enumerate() {
            input.clear();
            let spec = &input.spec;
            input.range = input_range(
                math,
                rate,
                range.clone(),
                spec.rate,
                spec.format.discrete(),
                spec.offset,
            );
            let need = if spec.format.discrete() {
                input.range.start
            } else {
                input.range.end
            };
            input.silence.bytes.set(
                ((input.range.end - input.range.start) as usize * 4).min(input.silence.zeros.len()),
            );
            let head = input.reader.as_ref().map(|r| r.head());
            input.arrived = matches!(head, Some(Ok(h)) if h != u64::MAX && h >= need);
            let stalled = match head {
                None => true,
                Some(Err(Failure::FlowInvalid)) => true,
                Some(Ok(h)) if h != input.watch.0 => {
                    input.watch = (h, now);
                    false
                }
                _ => now.saturating_sub(input.watch.1) >= self.stall_ns,
            };
            if stalled && input.watch.1 != now {
                // Asked again only after another stall time.
                input.watch.1 = now;
                let _ = self
                    .links
                    .requests
                    .push((i, input.inode, input.reader.is_some()));
            }
        }
    }

    /// The digest of the inputs whose read failed: FNV-1a over their
    /// positions, 0 when none did. Reads every input `process` did not.
    pub(crate) fn digest(&self) -> u64 {
        let mut digest = 0u64;
        for (i, input) in self.inputs.iter().enumerate() {
            if input.failed() {
                let mut h = if digest == 0 {
                    0xcbf2_9ce4_8422_2325
                } else {
                    digest
                };
                for b in (i as u32).to_le_bytes() {
                    h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
                }
                digest = h;
            }
        }
        digest
    }

    /// What to do with pending tick `p` at `now`, or `None` to wait.
    pub(crate) fn verdict(&mut self, p: &Pending, now: u64) -> Option<Verdict> {
        let profile = self.schedule.profile();
        let allowance = self.schedule.allowance();
        let fence = self.fence.as_deref_mut().map(|f| f as &mut dyn Fence);
        verdict(profile, allowance, fence, p, now)
    }

    /// Commits or withholds pending tick `p` on every output as `verdict`
    /// says, through the writer state `writing` gives for each output.
    pub(crate) fn apply(
        &mut self,
        p: &Pending,
        verdict: &Verdict,
        mut writing: impl for<'a> FnMut(&'a Output<'d, 'l>) -> Option<&'a mut Writing<'d, 'l>>,
    ) -> Fate {
        let range = self
            .schedule
            .range(p.tick)
            .expect("a computed tick has a range");
        let singleton = self.schedule.profile() == Profile::Singleton;
        let mut failed = None;
        for (i, output) in self.outputs.iter().enumerate() {
            let Some(w) = writing(output) else { continue };
            let result = match verdict {
                Verdict::Commit(fate) => w.commit(p.tick, range.clone(), *fate != Fate::Invalid),
                Verdict::Withhold(_) => {
                    let fill = singleton.then_some((output.fill, output.events));
                    w.withhold(p.tick, range.clone(), fill)
                }
            };
            if result.is_err() {
                failed = Some(i);
            }
        }
        if let Some(output) = failed {
            self.report(Report::WriteFailed {
                output,
                tick: p.tick,
            });
        }
        match verdict {
            Verdict::Commit(fate) => *fate,
            Verdict::Withhold(reason) if singleton => Fate::Filled(*reason),
            Verdict::Withhold(reason) => Fate::Withheld(*reason),
        }
    }

    /// The next instant a pending tick needs this thread, if any.
    pub(crate) fn pending_wake(&self, now: u64) -> Option<u64> {
        let p = self.pending.front()?;
        Some(if p.withheld.is_some() {
            p.times.withhold
        } else if now < p.times.earliest {
            p.times.earliest
        } else {
            now.saturating_add(POLL_NS).min(p.times.withhold)
        })
    }
}

/// What to do with pending tick `p` at `now`, or `None` to wait.
pub(crate) fn verdict(
    profile: Profile,
    allowance: u64,
    fence: Option<&mut dyn Fence>,
    p: &Pending,
    now: u64,
) -> Option<Verdict> {
    let t = &p.times;
    if let Some(reason) = p.withheld {
        return (now >= t.withhold).then_some(Verdict::Withhold(reason));
    }
    if now < t.earliest {
        return None;
    }
    match profile {
        Profile::Singleton => Some(match p.outcome {
            Outcome::Suspect(_) => Verdict::Withhold(Reason::Suspect),
            Outcome::Invalid => Verdict::Commit(Fate::Invalid),
            Outcome::Write if p.done <= t.bound => Verdict::Commit(Fate::Committed),
            Outcome::Write if p.done <= t.withhold => Verdict::Commit(Fate::Late),
            Outcome::Write => Verdict::Withhold(Reason::Late),
        }),
        Profile::Replicated => {
            if p.done > t.bound {
                return (now >= t.withhold).then_some(Verdict::Withhold(Reason::Late));
            }
            let suspect = matches!(p.outcome, Outcome::Suspect(_));
            let held = Held {
                tick: p.tick,
                times: *t,
                allowance,
                digest: p.digest,
                may_commit_through: !suspect,
            };
            let decision = match fence {
                Some(fence) => fence.decide(&held, now),
                None => Some(false),
            };
            let withhold = || {
                Verdict::Withhold(match (suspect, p.digest) {
                    (true, _) => Reason::Suspect,
                    (false, 0) => Reason::Fence,
                    _ => Reason::Degraded,
                })
            };
            match decision {
                Some(true) if p.outcome == Outcome::Invalid => Some(Verdict::Commit(Fate::Invalid)),
                Some(true) => Some(Verdict::Commit(Fate::Committed)),
                Some(false) => Some(withhold()),
                None if now >= t.withhold => Some(withhold()),
                None => None,
            }
        }
    }
}

/// The payload bytes of a data grain slot, libmxl's for data flows.
const DATA_SLOT: usize = 4096;

/// The inode of flow `id`'s directory on `domain`, 0 when there is none:
/// a flow deleted and created again has another.
pub(crate) fn data_inode(domain: &Domain<'_>, id: &str) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(domain.flow_path(id)).map_or(0, |m| m.ino())
}

fn output<'d, 'l>(
    domain: &'d Domain<'l>,
    spec: OutputSpec,
    depth: u8,
    capacity: usize,
    tick: u64,
    first: u64,
) -> Result<Output<'d, 'l>, Error> {
    let format = match spec.def.essence {
        Essence::Video { .. } => Format::Video,
        Essence::Audio { .. } => Format::Audio,
        Essence::Data { .. } => Format::Data,
    };
    let writer = match spec.def.essence {
        Essence::Audio { channels } => {
            let w = domain.sample_writer(&spec.def).map_err(Error::Output)?;
            let channels = channels as usize;
            let bytes = channels * tick as usize * 4;
            let blocks = (0..capacity)
                .map(|_| Block {
                    bytes: vec![0; bytes],
                    channels,
                })
                .collect();
            Writer::Samples(Box::new(w), blocks)
        }
        _ => {
            let mut w = domain.grain_writer(&spec.def).map_err(Error::Output)?;
            if depth > 1 {
                w.stage_depth(capacity);
            }
            Writer::Grains(Box::new(w))
        }
    };
    let own = domain
        .reader(&spec.def.id, format, spec.def.rate)
        .map_err(|_| {
            Error::Output(DomainError::Mxl {
                call: "mxlCreateFlowReader",
                status: mxl_sys::MXL_ERR_FLOW_NOT_FOUND,
            })
        })?;
    let seen = own.head().unwrap_or(u64::MAX);
    let (scratch, channels) = match &writer {
        Writer::Grains(w) => (vec![0; w.size() as usize], 1),
        Writer::Samples(_, blocks) => (Vec::new(), blocks[0].channels),
    };
    Ok(Output {
        name: spec.name,
        fill: spec.fill,
        events: spec.events,
        token: Token::new(first),
        cell: UnsafeCell::new(Writing {
            writer,
            own,
            seen,
            foreign: false,
            scratch,
            scratch_block: Block {
                bytes: vec![0; channels * tick as usize * 4],
                channels,
            },
            last_valid: None,
            opened: None,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Times = Times {
        start: 1000,
        end: 1020,
        due: 1030,
        earliest: 1040,
        bound: 1050,
        withhold: 1060,
    };

    fn pending(outcome: Outcome, done: u64, digest: u64) -> Pending {
        Pending {
            tick: 7,
            times: T,
            outcome,
            withheld: None,
            digest,
            done,
        }
    }

    fn singleton(p: &Pending, now: u64) -> Option<Verdict> {
        verdict(Profile::Singleton, 0, None, p, now)
    }

    struct Answer(Option<bool>);

    impl Fence for Answer {
        fn decide(&mut self, held: &Held, _: u64) -> Option<bool> {
            assert_eq!(held.tick, 7);
            self.0
        }
    }

    fn replicated(answer: Option<bool>, p: &Pending, now: u64) -> Option<Verdict> {
        verdict(Profile::Replicated, 0, Some(&mut Answer(answer)), p, now)
    }

    // A singleton commits no earlier than its earliest commit, and a tick
    // computed past its bound commits as a deadline miss until its last
    // instant, then is filled.
    #[test]
    fn a_singleton_commits_by_when_it_was_done() {
        let on_time = pending(Outcome::Write, T.bound, 0);
        assert_eq!(singleton(&on_time, T.earliest - 1), None);
        assert_eq!(
            singleton(&on_time, T.earliest),
            Some(Verdict::Commit(Fate::Committed))
        );
        let late = pending(Outcome::Write, T.bound + 1, 0);
        assert_eq!(
            singleton(&late, T.earliest),
            Some(Verdict::Commit(Fate::Late))
        );
        let over = pending(Outcome::Write, T.withhold + 1, 0);
        assert_eq!(
            singleton(&over, T.earliest),
            Some(Verdict::Withhold(Reason::Late))
        );
        let suspect = pending(Outcome::Suspect("x"), T.due, 0);
        assert_eq!(
            singleton(&suspect, T.earliest),
            Some(Verdict::Withhold(Reason::Suspect))
        );
    }

    // A tick the runtime withheld waits for its last instant, so readers
    // see it no earlier than a computed one.
    #[test]
    fn a_withheld_tick_is_written_at_its_last_instant() {
        let mut p = pending(Outcome::Invalid, T.due, 0);
        p.withheld = Some(Reason::Preparation);
        assert_eq!(singleton(&p, T.withhold - 1), None);
        assert_eq!(
            singleton(&p, T.withhold),
            Some(Verdict::Withhold(Reason::Preparation))
        );
    }

    // A replica commits only on its fence's word; without one by the last
    // instant it withholds, as degraded when a read failed.
    #[test]
    fn a_replica_commits_only_through_its_fence() {
        let p = pending(Outcome::Write, T.bound, 0);
        assert_eq!(
            replicated(Some(true), &p, T.earliest),
            Some(Verdict::Commit(Fate::Committed))
        );
        assert_eq!(replicated(None, &p, T.withhold - 1), None);
        assert_eq!(
            replicated(None, &p, T.withhold),
            Some(Verdict::Withhold(Reason::Fence))
        );
        let degraded = pending(Outcome::Write, T.bound, 9);
        assert_eq!(
            replicated(Some(false), &degraded, T.earliest),
            Some(Verdict::Withhold(Reason::Degraded))
        );
        let late = pending(Outcome::Write, T.bound + 1, 0);
        assert_eq!(replicated(Some(true), &late, T.earliest), None);
        assert_eq!(
            replicated(Some(true), &late, T.withhold),
            Some(Verdict::Withhold(Reason::Late))
        );
        assert_eq!(
            verdict(Profile::Replicated, 0, None, &p, T.earliest),
            Some(Verdict::Withhold(Reason::Fence))
        );
    }
}
