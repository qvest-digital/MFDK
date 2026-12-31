//! One clock domain's tick loop, which the hard-rt and the pull host run:
//! its inputs and outputs, the views a tick reads and writes, and the
//! commit or withhold of every tick.
//!
//! Every tick is computed, in index order. The heads of a tick's inputs
//! are polled when its thread wakes for it, at or after its due time: an
//! input whose head has not reached the tick's index then has failed for
//! the tick, whatever arrives later. Each input is read when `process`
//! first asks for it, and every input it did not ask for is read after it,
//! so every input gates the tick; the slices of a discrete grain are
//! judged at that read. A failed read hands `process` the input's
//! declared fill. A grain that went bad by the time every input was read,
//! after `process`, makes the tick suspect.
//!
//! An audio read of a replica also fails where the head does not vouch
//! for its samples: below the first head seen since the flow opened, or
//! since a tick was due above the head (`docs/concepts/mxl-io.md`).
//!
//! Each input also has the state the set committed for it, which the
//! reducer hands over with the params ([`crate::params::Change`]). An
//! input the set took down or whose flow it refused is not read: `process`
//! gets its declared fill as content, or `Missing` for fill none, and the
//! tick is not degraded, but for a repeat: replicas can hold other last
//! grains, or one that joined none, so a tick that repeats one is degraded
//! in every state, with the flow and the grain held in its digest.
//! Replicas that hold one grain thus commit it through together, and the
//! others withhold until the input is read again. A closed input holds
//! none anywhere, and its repeat degrades nothing. A black fill renders
//! the definition of the flow the set committed last for the input, never
//! of one this replica opened, which its peers may not have, and a silence
//! has the samples a tick of that flow holds, none before the set
//! committed one. Once the set committed a flow, a read of a flow with
//! another digest fails; a read without a reader fails as any failed read
//! does. A read that cannot hand over what its peers do fails apart from
//! other failed reads in the tick's digest, so the tick never commits
//! through with peers that read the set's flow: a read of another flow, a
//! repeat of one in any state, any read of a flow this replica cannot
//! judge, and a black fill with nothing to render. Such a read's repeat or
//! black fill is an empty grain on every replica.
//!
//! A change can also route an input to another flow ([`Route`]): from its
//! tick on the input reads that flow, with the reader the opener opened
//! ahead, or none until the flow is there. The change that names no flow
//! closes the input. An output the params disable ([`Enabled`]) writes
//! nothing of its ticks from there on, which are still computed.
//!
//! The computed tick waits in the pending queue for its commit: a
//! singleton's at its earliest commit, a replica's once its fence decides.
//! A tick the runtime withholds is committed as such at its last instant:
//! a replica's outputs INVALID or as zeros, a singleton's filled. Such a
//! tick is still computed, into scratch slots: a late one, and one whose
//! params did not cover it by its due time, once they do. A tick the
//! reducer halted is withheld and not computed.

use std::cell::{Cell, UnsafeCell};
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

use mfdk_describe::describe::{ENVELOPE_HEADER_BYTES, Fill};
use mfdk_describe::envelope::{Envelope, EnvelopeWriter};
use mfdk_describe::family::Families;
use mfdk_describe::tick::{
    Frame, InputState, Inputs, Outcome, Outputs, Read, Records, Samples, SamplesMut, Source,
};
use mfdk_mxl::ask::Asker;
use mfdk_mxl::domain::{Absent, Domain, Error as DomainError};
use mfdk_mxl::flow::{
    Essence, FlowDef, Format, Mismatch, black, black_planes, check_frame, digest, lateness,
    sample_rate,
};
use mfdk_mxl::read::{Failure, Reader, SampleView, input_range};
use mfdk_mxl::write::{GrainWriter, SampleWriter, WriteError};
use mfdk_time::{IndexMath, Rate};
use mxl_sys::mxlStatus;

use crate::clock::{Clock, ClockSteps, Watch};
use crate::params::{Change, Enabled, Flow, Route, Taker};
use crate::ring::{Consumer, Producer, ring};
use crate::schedule::{Profile, Schedule, Times};
use crate::start::Start;
use crate::token::Token;

/// How often a tick waiting for its fence or its params polls them.
pub const POLL_NS: u64 = 500_000;

/// The reports a lane keeps for the control side, per input and for its
/// outputs, before it drops one.
pub const REPORTS: usize = 1024;

/// The readers an input holds opened ahead.
/// shortcut: with three switches of one input within the second a singleton
/// reduces ahead, the middle one opens its flow at its tick; raise it if
/// such bursts are to lose no tick.
const AHEAD: usize = 2;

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
    /// The reducer halted processing at or before the tick
    /// ([`crate::params::Take::Halted`]), so it was not processed.
    Halted,
    /// The fence did not pass the tick, or another writer was found.
    Fence,
    /// `process` panicked.
    Fault,
    /// A replica's thread ran `process` without the denormal mode, or
    /// `process` left it changed.
    Fpenv,
    /// A replica's clock stepped, and it was not verified again before the
    /// tick's earliest commit.
    Clock,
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
        /// The digest of the inputs whose read failed or that repeat a
        /// grain; 0 when none did or the tick was not computed by then.
        digest: u64,
        /// The clock's reading once the tick's outputs were written, in
        /// ns: the commit instant of a committed tick.
        written: u64,
    },
    /// A singleton beyond its catch-up budget resumed at tick `to`; the
    /// ticks from `from` were not computed. The newest of them, as many as
    /// the pending queue takes, are written with each output's fill, and
    /// so is any the pull host's clock thread withheld.
    Gap { from: u64, to: u64 },
    /// Another process committed to output `output`'s member flow after
    /// the lane's first commit on it, found at tick `tick`: the output
    /// writes no more and the lane stops with [`Stop::Foreign`]. The ticks
    /// settled from `tick` on still report a fate, `Committed` included,
    /// though the output wrote none of them.
    Foreign { output: usize, tick: u64 },
    /// A write of output `output` failed with `status`.
    WriteFailed {
        output: usize,
        tick: u64,
        status: mxlStatus,
    },
    /// What tick `tick` found of input `input` at its indices `from..to`
    /// of `rate`. Every computed tick reports each input once, ahead of
    /// the tick's own report; one computed after it was withheld, and one
    /// not computed, reports none.
    Read {
        input: usize,
        tick: u64,
        from: u64,
        to: u64,
        rate: Rate,
        found: Found,
    },
    /// Input `input` reads a flow the opener opened again, for `reason`.
    Reopen { input: usize, reason: Reopened },
    /// Tick `tick` ran, for its commit: its wake read the clock `late` ns
    /// after the instant its inputs are due, and `process` was done `load`
    /// ns after that. It comes ahead of the tick's own report.
    Ran { tick: u64, late: u64, load: u64 },
    /// A singleton's margin rose to `margin` ns for input `input`, opened
    /// at its flow's rate ([`InputSpec::margin`]).
    Margin { input: usize, margin: u64 },
    /// Input `input` needs a singleton margin of `margin` ns, past its
    /// floor plus the raise allowance: the margin rose only to there, and
    /// the input fills while late (`margin_ceiling`).
    MarginCeiling { input: usize, margin: u64 },
}

/// Why an input asked the opener for a flow it then opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reopened {
    /// The input read no flow: none was there when it was opened.
    Absent,
    /// The flow's data file was replaced ([`Failure::FlowInvalid`]).
    Invalid,
    /// The flow's head did not move for the stall time, and its data file
    /// was replaced.
    Stalled,
}

/// What a tick found of an input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// The indices, read whole.
    Good,
    /// Not the indices: [`Failure::Late`] where the head had not reached
    /// them, [`Failure::Malformed`] also for an event grain whose envelope
    /// does not read.
    Failed(Failure),
    /// No flow: none is routed to the input, or none is open.
    NoFlow,
    /// The indices, of a flow the set refused, or that is not known here
    /// to be the one the set committed.
    Refused,
    /// The indices, which were not read as the set took the input down.
    Unread,
}

/// Why a lane stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// Asked to.
    Stopped,
    /// A replica beyond its catch-up budget: its process exits 75 to rejoin.
    Beyond { tick: u64, newest: u64 },
    /// `process` panicked.
    Fault { tick: u64 },
    /// The next tick has no instants on the timeline.
    Timeline,
    /// Another process committed to output `output`'s member flow, found
    /// at tick `tick`. The process ends with [`Lane::foreign_writer`],
    /// exit 73: nothing in it can end a second producer of the flow id.
    Foreign { output: usize, tick: u64 },
}

/// A replicated tick waiting for its commit, as its fence sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held {
    pub tick: u64,
    pub times: Times,
    /// K, the compute allowance.
    pub allowance: u64,
    /// A digest of the inputs whose read failed or that repeat a grain; 0
    /// when none did.
    pub digest: u64,
    /// False for `Suspect`: equal digests of nothing prove nothing.
    pub may_commit_through: bool,
    /// The end of the newest tick before this one that was `Suspect`, had
    /// an input whose read failed or that repeated a grain, or ran without
    /// the denormal mode, 0 before the first. One the runtime withheld,
    /// late or without its params, is never handed over, yet a state
    /// carried from tick to tick holds what it took: the fence then counts
    /// it as withheld by the replica.
    pub suspect: u64,
}

/// The fence of a replicated profile: whether a computed tick commits.
pub trait Fence {
    /// `Some(true)` to commit, `Some(false)` to withhold, `None` while
    /// it waits. Asked again until it answers, never past the tick's last
    /// instant.
    fn decide(&mut self, held: &Held, now: u64) -> Option<bool>;

    /// Hands over `held`, a tick past its earliest commit that waits
    /// behind an older one, so the fence can decide it before it is asked
    /// to [`Fence::decide`] it. Ticks are handed over in tick order, the
    /// one the lane asks to decide included, each until this returns true;
    /// false holds back every later tick. The default takes none, and the
    /// fence decides a tick once it is asked to.
    fn ask(&mut self, held: &Held) -> bool {
        let _ = held;
        false
    }

    /// Tells of `held`, a tick past its earliest commit that the reducer
    /// halted: the lane never computes it and withholds it on every output.
    /// In tick order with those of [`Fence::ask`], each once.
    fn halted(&mut self, held: &Held) {
        let _ = held;
    }

    /// Where the lane's scheduler hands over the steps of the replica's
    /// clock it detects ([`Watch`]); `None` for no detection.
    fn clock(&self) -> Option<Arc<ClockSteps>> {
        None
    }

    /// Whether a clock step fences a tick that commits no earlier than
    /// `earliest` ([`ClockSteps::fences`]): a tick the fence withholds is
    /// then withheld for the clock.
    fn clock_fenced(&self, _earliest: u64) -> bool {
        false
    }

    /// Output `output`'s content of tick `tick` as `process` computed it,
    /// shown before the lane withholds the tick as [`Reason::Fence`]: on
    /// this fence's answer, or with none by the tick's last instant. Never
    /// for a tick withheld for another reason, nor for an output `process`
    /// left unopened.
    fn withheld(&mut self, _tick: u64, _output: usize, _content: Content<'_>) {}
}

/// What `process` computed of one output of a tick.
#[derive(Debug, Clone, Copy)]
pub enum Content<'a> {
    /// A grain's payload.
    Grain(&'a [u8]),
    /// An audio tick's samples: each channel's in turn, as 32-bit floats
    /// in native byte order.
    Samples { bytes: &'a [u8], channels: usize },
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
    /// The rate the input is read at: the domain's. A continuous input is
    /// read at its flow's sample rate instead, which the lane takes from
    /// the flow each time it opens it ([`continuous_rate`]).
    pub rate: Rate,
    /// The content offset, in input indices.
    pub offset: u64,
    /// The declared margin floor, ns; `None` for two periods of the
    /// input's rate and at least 12 ms.
    pub floor: Option<u64>,
    /// What a failed read hands `process`. A repeat before the input's
    /// first good grain, and black before the set first committed a flow
    /// for it, are an empty grain; silence before then has no samples.
    pub fill: Fill,
    /// A constant fill's content, the bytes the function gives at set-up;
    /// empty for any other fill.
    pub constant: Vec<u8>,
    /// The channels of an audio input's fill, and of a flow it takes; 0 for
    /// any.
    pub channels: usize,
    /// The media types of a flow the input takes; empty for any.
    pub formats: Vec<String>,
    /// A video input's static frame cap, the largest width and height: a
    /// flow with a larger frame is not opened, and the input stays absent.
    pub frame: Option<(u32, u32)>,
}

impl InputSpec {
    /// Whether the input's caps, which its NMOS receiver announces, take a
    /// flow of the definition `def`: its frame, media type and channels.
    #[expect(clippy::disallowed_methods, reason = "a flow is judged off RT")]
    pub fn takes(&self, def: &str) -> Result<(), Mismatch> {
        if let Some(cap) = self.frame {
            check_frame(def, cap)?;
        }
        let def: serde_json::Value = serde_json::from_str(def).unwrap_or_default();
        let media = def["media_type"].as_str().unwrap_or_default();
        if !self.formats.is_empty() && !self.formats.iter().any(|f| f == media) {
            return Err(Mismatch {
                field: "media_type",
                expected: self.formats.join(" or "),
                found: media.into(),
            });
        }
        let channels = &def["channel_count"];
        if self.channels > 0 && channels.as_u64() != Some(self.channels as u64) {
            return Err(Mismatch {
                field: "channel_count",
                expected: self.channels.to_string(),
                found: channels.to_string(),
            });
        }
        Ok(())
    }

    /// The margin the input needs read at `rate`: its floor less its
    /// content offset, which its read already lies behind the tick by,
    /// both in periods of `rate`.
    pub fn margin(&self, rate: Rate) -> u64 {
        let period = |n: u64| {
            let ns = u128::from(n) * 1_000_000_000 * u128::from(rate.denominator().unsigned_abs());
            let per = u128::from(rate.numerator().unsigned_abs());
            u64::try_from(ns / per).unwrap_or(u64::MAX)
        };
        let floor = self.floor.unwrap_or_else(|| period(2).max(12_000_000));
        floor.saturating_sub(period(self.offset))
    }
}

/// The samples of `rate` a tick of `block` indices at `domain` holds at
/// least; a tick holds one more at most.
fn samples_a_tick(domain: Rate, block: u64, rate: Rate) -> u64 {
    let wide = |r: i64| u128::from(r.unsigned_abs());
    let n = u128::from(block) * wide(rate.numerator()) * wide(domain.denominator());
    let d = wide(rate.denominator()) * wide(domain.numerator());
    u64::try_from(n / d).unwrap_or(u64::MAX)
}

/// The zeros of a channel's silence: the most samples of `rate` a tick of
/// `block` indices at `domain` holds.
pub(crate) fn zeros((domain, block): (Rate, u64), rate: Rate) -> Vec<u8> {
    let most = samples_a_tick(domain, block, rate).saturating_add(1);
    let samples = usize::try_from(most).unwrap_or(usize::MAX);
    vec![0; samples.saturating_mul(SAMPLE_BYTES)]
}

/// The rate a continuous input reads the flow of definition `def` at: its
/// sample rate. A rate at which a tick of `block` indices at `domain` can
/// hold no sample is refused: such a tick has nothing to read.
#[expect(clippy::disallowed_macros, reason = "a flow is checked off RT")]
pub fn continuous_rate(def: &str, domain: Rate, block: u64) -> Result<Rate, Mismatch> {
    let fraction = |r: Rate| format!("{}/{}", r.numerator(), r.denominator());
    let rate = sample_rate(def).ok_or_else(|| Mismatch {
        field: "sample_rate",
        expected: "a rate".into(),
        found: "none".into(),
    })?;
    if samples_a_tick(domain, block, rate) == 0 {
        let least = Rate::new(
            domain.numerator(),
            domain.denominator().saturating_mul(block as i64),
        );
        return Err(Mismatch {
            field: "sample_rate",
            expected: format!("at least {}", least.map_or_else(String::new, fraction)),
            found: fraction(rate),
        });
    }
    Ok(rate)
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
    /// A constant fill's content, one grain of the output's flow; empty for
    /// any other fill.
    pub constant: Vec<u8>,
    /// An event output's capacity and longest event, in bytes.
    pub events: Option<(u16, u16)>,
}

/// Why a lane cannot be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// An output's flow cannot be written.
    Output(DomainError),
    /// A fill this runtime cannot render for the port: black on a port
    /// that is not video, or on an output whose black grain is not its
    /// flow's grain; constant on an audio or event port, without content
    /// on an input, or on an output whose grain is of another length.
    Fill { port: String, fill: Fill },
    /// A frame cap on an input that is not video, whose flows have no
    /// frame to check.
    Frame { port: String },
    /// A replicated profile without a fence, which could commit nothing.
    NoFence,
}

#[derive(Clone, Copy)]
enum Got {
    Unread,
    Grain(&'static [u8]),
    Samples,
    Events(Envelope<'static>),
    Failed,
    /// Failed apart from the set's other replicas: a read of another flow
    /// than the set's, a repeat of one whatever the input's state, any
    /// read of a flow this replica cannot judge, or a black fill with
    /// nothing to render. A repeat or black fill hands an empty grain and
    /// a silence no samples, whatever the replica holds.
    Alien,
    /// Not read: the set took the input down or refused its flow.
    Committed,
}

/// The flow an input reads, as the set committed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetFlow {
    /// None committed yet: the flow the input opened.
    Open,
    /// A flow of this digest only.
    Digest(u64),
    /// One this replica cannot judge: no read is the set's.
    Unjudged,
}

impl SetFlow {
    /// Whether a read of an input under this committed flow, in `state`
    /// with `fill`, fails apart from its peers' whatever the ring holds:
    /// this replica cannot judge the flow, or `own`, the digest of the
    /// flow read, is another and the input is live or repeats a grain of
    /// that flow. `None` reads no other flow: the read fails as its peers'
    /// failed reads do. The replay ends on such a tick ([`crate::replay`]).
    pub(crate) fn apart(self, own: Option<u64>, state: InputState, fill: Fill) -> bool {
        match (self, own) {
            (SetFlow::Unjudged, _) => true,
            (SetFlow::Digest(d), Some(own)) if d != own => {
                state == InputState::Live || fill == Fill::Repeat
            }
            _ => false,
        }
    }
}

/// A fill view of an audio input: zeros on every channel.
struct Silence {
    /// Room for the most samples of the committed flow a tick holds; empty
    /// before the set committed one.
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

/// From which sample on an audio flow's head vouches for the ring. A head
/// says how far a flow is written, not that every sample below it was: a
/// writer that skips samples leaves zeros there or, as the first writer on
/// a flow it found, an earlier turn of the ring, and libmxl reads both.
#[derive(Clone, Copy, Debug)]
struct Trust {
    /// No range that starts below reads; `u64::MAX` before a first head.
    from: u64,
    /// The head last seen.
    head: u64,
    /// A tick was due while the head was below its end.
    behind: bool,
}

impl Trust {
    /// A flow just opened, which none of its samples is trusted of yet.
    fn new() -> Self {
        Trust {
            from: u64::MAX,
            head: 0,
            behind: false,
        }
    }

    /// Takes the flow's `head` as a tick due whose samples end at `end`
    /// finds it. The first head, one that moved since a tick was due above
    /// it, and one that stepped back can each follow a gap, so the samples
    /// are trusted from there on.
    fn see(&mut self, head: u64, end: u64) {
        // 0 at the flow's creation, and libmxl's undefined index.
        if head == 0 || head == u64::MAX {
            return;
        }
        if self.from == u64::MAX || head < self.head || self.behind && head != self.head {
            self.from = head;
        }
        (self.head, self.behind) = (head, head < end);
    }
}

/// Until when the bytes of grain `index` can be its own in a ring of
/// `grains` whose producer commits a grain `earliest` ns after its end at
/// the earliest: the producer then reuses its slot. A copy of the flow can
/// keep the grain's header and take bytes of the later grain from there on.
fn good_until(math: &impl IndexMath, rate: Rate, index: u64, grains: u64, earliest: i64) -> u64 {
    math.time_of(rate, index.saturating_add(grains))
        .saturating_add_signed(earliest)
}

/// An input of a running lane.
pub(crate) struct Input<'d, 'l> {
    pub(crate) spec: InputSpec,
    reader: Option<Reader<'d, 'l>>,
    /// The inode of the reader's flow data file, which the opener compares.
    inode: u64,
    range: Range<u64>,
    arrived: Result<(), Failure>,
    /// What the tick found of the input, once `got` is read.
    found: Cell<Found>,
    got: Cell<Got>,
    /// Which samples of an audio input's flow a replica reads; `None` for a
    /// singleton, which has no peer to differ from.
    trust: Option<Trust>,
    /// The view of an audio read, valid for the tick.
    samples: UnsafeCell<Option<SampleView<'static>>>,
    /// The last good grain of a discrete input with a repeat fill, in a
    /// slot of the flow's grain size, the committed flow's black grain for
    /// a black fill, empty before the set committed one, or a constant
    /// fill's content.
    held: UnsafeCell<Vec<u8>>,
    held_len: Cell<usize>,
    held_index: Cell<Option<u64>>,
    last_good: Cell<Option<u64>>,
    /// The grain whose bytes in the ring the tick used.
    used: Cell<Option<u64>>,
    /// The earliest commit the reader's flow publishes, 0 without one.
    earliest: i64,
    silence: Silence,
    /// An envelope of no events, an event input's empty fill.
    empty: [u8; ENVELOPE_HEADER_BYTES as usize],
    /// The head last seen to move, and when.
    watch: (u64, u64),
    /// The set's state of the input for the tick.
    state: InputState,
    /// The digest of the definition of the flow the reader reads; `None`
    /// without a reader.
    own: Option<u64>,
    /// The flow the set committed.
    flow: SetFlow,
    /// The sample rate of an audio input's committed flow.
    committed_rate: Option<Rate>,
    /// The frame of a video input's committed flow.
    frame: Option<Frame>,
    /// A request to the opener is unanswered.
    asked: bool,
    /// No request goes to the opener before this instant.
    next_ask: u64,
    /// Why it asks, kept past the detach that comes before the flow opens.
    why: Reopened,
    /// The apply point of the route the input reads by ([`Route::at`]).
    at: u64,
    /// The readers opened ahead, each for the route from an apply point
    /// on, oldest first: one can be waiting for its tick while the next
    /// is announced, so [`AHEAD`] at most.
    ahead: VecDeque<(u64, Opened<'d, 'l>)>,
    /// A change at the tick being computed routed the input or gave it
    /// another sample rate, so its head is polled again.
    repoll: bool,
}

// SAFETY: the cells are touched only by the thread that runs the lane's
// ticks; the opener reaches an input only through rings.
unsafe impl Send for Input<'_, '_> {}

impl<'d, 'l> Input<'d, 'l> {
    /// An input without a reader yet, with the held slot `held`. A
    /// constant fill's content moves into the held slot, its only copy.
    fn new(mut spec: InputSpec, held: Vec<u8>) -> Self {
        let channels = spec.channels;
        let mut empty = [0; ENVELOPE_HEADER_BYTES as usize];
        EnvelopeWriter::start(&mut empty, 0, 0);
        let held = match spec.fill {
            Fill::Constant => std::mem::take(&mut spec.constant),
            _ => held,
        };
        let held_len = match spec.fill {
            Fill::Black | Fill::Constant => held.len(),
            _ => 0,
        };
        Input {
            spec,
            reader: None,
            inode: 0,
            range: 0..0,
            arrived: Err(Failure::Late),
            found: Cell::new(Found::NoFlow),
            got: Cell::new(Got::Unread),
            trust: None,
            samples: UnsafeCell::new(None),
            held: UnsafeCell::new(held),
            held_len: Cell::new(held_len),
            held_index: Cell::new(None),
            last_good: Cell::new(None),
            used: Cell::new(None),
            earliest: 0,
            silence: Silence {
                zeros: Vec::new(),
                channels,
                bytes: Cell::new(0),
            },
            empty,
            watch: (u64::MAX, 0),
            state: InputState::Live,
            own: None,
            flow: SetFlow::Open,
            committed_rate: None,
            frame: None,
            asked: false,
            next_ask: 0,
            why: Reopened::Absent,
            at: 0,
            ahead: VecDeque::with_capacity(AHEAD),
            repoll: false,
        }
    }

    /// The rate a tick's indices of the input are taken at: that of the
    /// committed flow, which sizes the silence alike on every replica, else
    /// of the flow this replica opened. An input that opened a flow of
    /// another rate than the committed one does not read it.
    fn rate(&self) -> Rate {
        self.committed_rate.unwrap_or(self.spec.rate)
    }

    fn prepare_view(&mut self, range: Range<u64>) {
        self.clear();
        self.range = range;
        let samples = (self.range.end - self.range.start) as usize;
        self.silence.bytes.set(
            samples
                .saturating_mul(SAMPLE_BYTES)
                .min(self.silence.zeros.len()),
        );
    }

    /// Clears the tick's views: before a new tick, and before the reader
    /// is swapped.
    pub(crate) fn clear(&mut self) {
        self.got.set(Got::Unread);
        self.used.set(None);
        *self.samples.get_mut() = None;
    }

    /// Takes the reader of a flow that was created again. A repeat fill's
    /// held grain is that flow's, which its peers do not hold, so it goes
    /// too, with the last good index: a repeat hands an empty grain until
    /// the input reads a grain again. Nothing holds a grain without a
    /// reader, so the next reader opens with none held.
    fn detach(&mut self) -> Option<Reader<'d, 'l>> {
        self.clear();
        self.inode = 0;
        self.own = None;
        if self.spec.fill == Fill::Repeat {
            self.held_len.set(0);
        }
        self.held_index.set(None);
        self.last_good.set(None);
        self.reader.take()
    }

    /// Takes the flow `opened` at `now`, read at its rate with the held
    /// slot its fill needs, and returns the slot that goes back.
    fn attach(&mut self, opened: Opened<'d, 'l>, now: u64) -> Vec<u8> {
        let Opened {
            reader,
            inode,
            held: slot,
            own,
            rate,
            earliest,
            ..
        } = opened;
        self.clear();
        self.reader = Some(reader);
        self.inode = inode;
        self.own = Some(own);
        self.spec.rate = rate;
        self.earliest = earliest;
        self.watch = (u64::MAX, now);
        self.take_slot(slot)
    }

    /// Takes the held slot of a flow just opened, and returns the slot
    /// that goes back.
    fn take_slot(&mut self, slot: Vec<u8>) -> Vec<u8> {
        let held = self.held.get_mut();
        if slot.len() > held.len() {
            self.held_len.set(0);
            self.held_index.set(None);
            std::mem::replace(held, slot)
        } else {
            slot
        }
    }

    /// Reads the input for the tick once; later calls return the same.
    fn read(&self) -> Got {
        if !matches!(self.got.get(), Got::Unread) {
            return self.got.get();
        }
        let apart = self.flow.apart(self.own, self.state, self.spec.fill);
        let mut failed = None;
        let got = match (&self.reader, self.arrived.is_ok()) {
            _ if apart => Got::Alien,
            _ if self.state != InputState::Live => Got::Committed,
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
                    Err(e) => {
                        failed = Some(e);
                        Got::Failed
                    }
                }
            }
            (Some(reader), true) => match reader.grain(self.range.start) {
                // SAFETY: as for the samples: the bytes are the reader's
                // until `clear`, and references to them borrow `self`.
                Ok(view) => {
                    let bytes: &'static [u8] = unsafe { std::mem::transmute(view.payload) };
                    let got = if self.spec.events {
                        match Envelope::read(bytes) {
                            Ok(envelope) => Got::Events(envelope),
                            Err(_) => {
                                let size = bytes.len() as u32;
                                failed = Some(Failure::Malformed { size });
                                Got::Failed
                            }
                        }
                    } else {
                        Got::Grain(bytes)
                    };
                    if !matches!(got, Got::Failed) {
                        self.last_good.set(Some(self.range.start));
                        self.used.set(Some(self.range.start));
                    }
                    got
                }
                Err(e) => {
                    failed = Some(e);
                    Got::Failed
                }
            },
        };
        self.found.set(found(
            self.reader.is_some(),
            self.arrived,
            apart,
            self.state,
            failed,
        ));
        // A black fill with no grain to render hands over other bytes than
        // the replicas that render one.
        let got = match got {
            Got::Failed | Got::Committed
                if self.spec.fill == Fill::Black && self.held_len.get() == 0 =>
            {
                Got::Alien
            }
            got => got,
        };
        if matches!(got, Got::Failed | Got::Committed) && self.spec.fill == Fill::Repeat {
            self.hold();
        }
        if matches!(got, Got::Alien) {
            self.silence.bytes.set(0);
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
            self.used.set(Some(good));
        }
    }

    /// Whether the grain the tick used went bad by `now`, which is read
    /// after its last use: its slot was written again, or could have been
    /// where the flow is a copy ([`good_until`]). It is then the input's
    /// failed read, and no later tick repeats it.
    fn outlived(&self, math: &impl IndexMath, now: u64) -> bool {
        let (Some(used), Some(reader)) = (self.used.get(), &self.reader) else {
            return false;
        };
        let grains = reader.depth() + 1;
        let failure = if now >= good_until(math, self.spec.rate, used, grains, self.earliest) {
            Failure::TooLate
        } else {
            // The header is read after the bytes the tick used.
            fence(Ordering::Acquire);
            match reader.grain(used) {
                Ok(_) => return false,
                Err(e) => e,
            }
        };
        self.found.set(Found::Failed(failure));
        if self.last_good.get() == Some(used) {
            self.last_good.set(None);
        }
        if self.held_index.get() == Some(used) {
            self.held_len.set(0);
            self.held_index.set(None);
        }
        true
    }

    /// Whether the input's fill is a grain it read itself, which the peers
    /// need not hold. A closed input holds none on any replica, and an
    /// audio input has no repeat.
    fn repeats(&self) -> bool {
        self.spec.fill == Fill::Repeat && self.spec.format.discrete() && !self.spec.flow.is_empty()
    }

    fn held(&self) -> &[u8] {
        // SAFETY: the held slot is written only by `hold`, never while a
        // reference to it is out.
        let held = unsafe { &*self.held.get() };
        &held[..self.held_len.get()]
    }

    fn grain(&self) -> Read<&[u8]> {
        let fill = |got| match self.spec.fill {
            // An alien read's peers hold other grains.
            Fill::Repeat | Fill::Black if matches!(got, Got::Alien) => Some(&[][..]),
            Fill::Repeat | Fill::Black | Fill::Constant => Some(self.held()),
            Fill::Empty => Some(&[][..]),
            _ => None,
        };
        match self.read() {
            Got::Grain(bytes) => Read::Ready(bytes),
            got @ (Got::Failed | Got::Alien) => fill(got).map_or(Read::Missing, Read::Filled),
            Got::Committed => fill(Got::Committed).map_or(Read::Missing, Read::Ready),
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
            Got::Failed | Got::Alien if self.spec.fill == Fill::Silence => {
                Read::Filled(&self.silence)
            }
            Got::Committed if self.spec.fill == Fill::Silence => Read::Ready(&self.silence),
            _ => Read::Missing,
        }
    }

    fn events(&self) -> Read<Envelope<'_>> {
        let empty = || Envelope::read(&self.empty).expect("an empty envelope");
        let fill = |got| match self.spec.fill {
            Fill::Repeat if matches!(got, Got::Alien) => Some(empty()),
            Fill::Repeat => Some(Envelope::read(self.held()).unwrap_or_else(|_| empty())),
            Fill::Empty => Some(empty()),
            _ => None,
        };
        match self.read() {
            Got::Events(envelope) => Read::Ready(envelope),
            got @ (Got::Failed | Got::Alien) => fill(got).map_or(Read::Missing, Read::Filled),
            Got::Committed => fill(Got::Committed).map_or(Read::Missing, Read::Ready),
            _ => Read::Missing,
        }
    }

    /// Takes the input's committed state and flow from `change`. A
    /// committed flow's fill replaces a black fill's held slot or the
    /// silence; a
    /// route replaces the flow id and takes the old flow's reader out.
    /// Returns what goes back: a grain no input renders, the reader and the
    /// flow id.
    fn take_change(&mut self, change: Change) -> [Option<Spent<'d, 'l>>; 3] {
        self.state = change.state;
        let (reader, flow) = match change.route {
            None => (None, None),
            Some(Route { at, flow }) => {
                (self.at, self.repoll, self.next_ask) = (at, true, 0);
                self.why = Reopened::Absent;
                let old = std::mem::replace(&mut self.spec.flow, flow.unwrap_or_default());
                (self.detach().map(Spent::Reader), Some(Spent::Flow(old)))
            }
        };
        let grain = match change.flow {
            None => Vec::new(),
            Some(Flow::Unjudged) => {
                (self.flow, self.committed_rate) = (SetFlow::Unjudged, None);
                self.frame = None;
                Vec::new()
            }
            Some(Flow::Judged {
                digest,
                rate,
                frame,
                fill,
            }) => {
                self.frame = frame.map(|(width, height)| Frame { width, height });
                self.repoll |= rate != self.committed_rate;
                (self.flow, self.committed_rate) = (SetFlow::Digest(digest), rate);
                match self.spec.fill {
                    Fill::Black => {
                        self.held_len.set(fill.len());
                        self.held_index.set(None);
                        std::mem::replace(self.held.get_mut(), fill)
                    }
                    Fill::Silence => std::mem::replace(&mut self.silence.zeros, fill),
                    _ => fill,
                }
            }
        };
        [
            (grain.capacity() > 0).then_some(Spent::Slot(grain)),
            reader,
            flow,
        ]
    }

    /// Reads the head of the input for the tick over `range` of the
    /// domain's rate `tick`, and prepares its view.
    fn poll(
        &mut self,
        math: &impl IndexMath,
        tick: Rate,
        range: Range<u64>,
    ) -> Option<Result<u64, Failure>> {
        let read_at = self.rate();
        let (discrete, offset) = (self.spec.format.discrete(), self.spec.offset);
        self.prepare_view(input_range(
            math,
            tick,
            range.clone(),
            read_at,
            discrete,
            offset,
        ));
        let need = if discrete {
            self.range.start
        } else {
            self.range.end
        };
        let head = self.reader.as_ref().map(|r| r.head());
        self.arrived = match head {
            Some(Ok(h)) if h != u64::MAX && h >= need => Ok(()),
            Some(Err(e)) => Err(e),
            _ => Err(Failure::Late),
        };
        if let (false, Some(Ok(h)), Some(trust)) = (discrete, head, &mut self.trust) {
            // At the flow's rate, which the committed one can differ from.
            let rate = self.spec.rate;
            trust.see(h, input_range(math, tick, range, rate, false, offset).end);
            let found = trust.from;
            if self.arrived.is_ok() && self.range.start < found {
                self.arrived = Err(Failure::Stale { found });
            }
        }
        head
    }

    #[cfg(test)]
    fn failed(&self) -> bool {
        matches!(self.read(), Got::Failed | Got::Alien)
    }
}

/// Takes the input changes in force at tick `k` from `params`, once they
/// cover it. A committed flow's black grain replaces a black fill's held
/// slot and its zeros the silence, and a route its flow id and reader; what they replace, a grain no
/// input renders, and what a change for an input the lane does not have
/// holds, go back to the opener.
fn take_changes<'d, 'l, P>(
    params: &mut Taker<P>,
    inputs: &mut [Input<'d, 'l>],
    links: &mut Links<'d, 'l>,
    k: u64,
) {
    while let Some(change) = params.change(k) {
        let spent = match inputs.get_mut(change.input) {
            Some(input) => input.take_change(change),
            None => {
                let grain = match change.flow {
                    Some(Flow::Judged { fill, .. }) => Some(Spent::Slot(fill)),
                    _ => None,
                };
                let flow = change.route.and_then(|r| r.flow).map(Spent::Flow);
                [grain, flow, None]
            }
        };
        for spent in spent.into_iter().flatten() {
            links.hand_back(spent);
        }
    }
}

/// What a tick found of an input `open` on a flow whose head reached the
/// tick's indices or, in `arrived`, why not: a flow `apart` from the set's
/// or that the set refused is refused, one of an input the set took down is
/// not read, and else its read failed with `failed` or was good.
fn found(
    open: bool,
    arrived: Result<(), Failure>,
    apart: bool,
    state: InputState,
    failed: Option<Failure>,
) -> Found {
    match (arrived, state) {
        _ if !open => Found::NoFlow,
        (Err(e), _) => Found::Failed(e),
        _ if apart => Found::Refused,
        (_, InputState::Absent) => Found::Refused,
        (_, InputState::Filled(_) | InputState::Unbooked) => Found::Unread,
        (_, InputState::Live) => failed.map_or(Found::Good, Found::Failed),
    }
}

/// The digest of the inputs whose read failed or that repeat a grain, in
/// any state: FNV-1a over their positions, each followed by a 1 if its read
/// failed apart, else for a repeat by the flow, the index and the length
/// of the grain held, so equal digests mean equal fills; 0 when there are
/// none. A data grain copied before its last slice is shorter than the
/// same one copied whole. Reads every input `process` did not.
fn failed_digest(inputs: &[Input<'_, '_>]) -> u64 {
    let mut digest = 0u64;
    for (i, input) in inputs.iter().enumerate() {
        let held;
        let fill = match input.read() {
            Got::Alien => [&[1][..], &[]],
            Got::Failed | Got::Committed if input.repeats() => {
                let index = input.held_index.get().unwrap_or(u64::MAX);
                held = [index, input.held_len.get() as u64].map(u64::to_le_bytes);
                [input.spec.flow.as_bytes(), held.as_flattened()]
            }
            Got::Failed => [&[][..], &[]],
            _ => continue,
        };
        let mut h = if digest == 0 {
            0xcbf2_9ce4_8422_2325
        } else {
            digest
        };
        for b in (i as u32)
            .to_le_bytes()
            .iter()
            .chain(fill.into_iter().flatten())
        {
            h = (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        digest = h;
    }
    digest
}

/// A flow an input opened, off RT, and what the input needs to read it.
pub(crate) struct Opened<'d, 'l> {
    /// Its reader, with its readable history mapped, so the tick thread's
    /// first reads of it take no page fault.
    reader: Reader<'d, 'l>,
    /// The inode of its data file.
    pub(crate) inode: u64,
    /// The held slot a repeat needs over it, room for one grain; nothing
    /// for any other fill.
    held: Vec<u8>,
    /// The digest of its definition.
    own: u64,
    /// The rate the input reads it at.
    rate: Rate,
    /// The margin the input needs at that rate; 0 for a flow with a lateness
    /// tag, whose floor the start and the flow's commit count.
    margin: u64,
    /// The earliest commit it publishes, 0 without one.
    earliest: i64,
    /// Seen from the open on, also while the flow waits for its tick.
    trust: Trust,
}

/// A reader on `spec`'s flow, off RT, for a domain at `rate` with ticks of
/// `block` indices, the rate the input reads the flow at, and the flow's
/// definition. A discrete input reads the flow at the domain's rate and a
/// continuous one at its own ([`continuous_rate`]); a flow of another
/// rate, one outside the input's caps ([`InputSpec::takes`]), or one a
/// black fill cannot render, is refused. No black grain is rendered.
#[expect(clippy::disallowed_methods, reason = "a reader is opened off RT")]
pub fn reader<'d, 'l>(
    domain: &'d Domain<'l>,
    spec: &InputSpec,
    rate: Rate,
    block: u64,
) -> Result<(Reader<'d, 'l>, Rate, String), Absent> {
    let def = domain.flow_def(&spec.flow).map_err(|e| match e {
        DomainError::Mxl { status, .. } if status == mxl_sys::MXL_ERR_FLOW_NOT_FOUND => {
            Absent::NotFound
        }
        DomainError::Mxl { call, status } => Absent::Mxl { call, status },
        _ => Absent::NotFound,
    })?;
    let at = if spec.format.discrete() {
        rate
    } else {
        continuous_rate(&def, rate, block).map_err(Absent::Mismatch)?
    };
    let reader = domain.reader(&spec.flow, spec.format, at)?;
    spec.takes(&def).map_err(Absent::Mismatch)?;
    if spec.fill == Fill::Black && black_planes(&def).is_none() {
        return Err(Absent::Mismatch(Mismatch {
            field: "media_type",
            expected: "video/v210 or video/v210a".into(),
            found: "another".into(),
        }));
    }
    Ok((reader, at, def))
}

/// Opens `spec`'s flow, whose data file has `inode`, off RT, for a domain
/// at `rate` with ticks of `block` indices, refusing what [`reader`]
/// refuses. The held slot is written once and locked, being allocated
/// after the memory lock; a lock refused is counted in `unlocked`.
#[expect(clippy::disallowed_methods, reason = "a reader is opened off RT")]
pub(crate) fn open<'d, 'l>(
    domain: &'d Domain<'l>,
    spec: &InputSpec,
    rate: Rate,
    block: u64,
    inode: u64,
    unlocked: &AtomicU64,
) -> Result<Opened<'d, 'l>, Absent> {
    let (reader, at, def) = reader(domain, spec, rate, block)?;
    let mut held = match spec.fill {
        Fill::Repeat if spec.format.discrete() => vec![0; reader.slot() as usize],
        _ => Vec::new(),
    };
    if !crate::setup::prefault_and_lock(&mut held) {
        unlocked.fetch_add(1, Ordering::Relaxed);
    }
    let mut trust = Trust::new();
    if let Ok(head) = reader.head() {
        trust.see(head, 0);
    }
    let page = crate::fault::page_size();
    reader.history(|bytes| {
        for i in (0..bytes.len()).step_by(page) {
            std::hint::black_box(bytes[i]);
        }
    });
    let late = lateness(&def);
    Ok(Opened {
        reader,
        inode,
        held,
        own: digest(&def),
        rate: at,
        margin: late.map_or_else(|| spec.margin(at), |_| 0),
        earliest: late.map_or(0, |(_, earliest)| earliest),
        trust,
    })
}

/// An audio block rendered off the flow's ring, copied in at commit.
pub(crate) struct Block {
    bytes: Vec<u8>,
    channels: usize,
    /// The tick `process` last opened the block for, or `u64::MAX`.
    tick: u64,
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
    Samples(Box<SampleWriter<'d, 'l>>),
}

/// An event output's capacity and longest event, in bytes.
type Events = Option<(u16, u16)>;

/// What the thread that holds an output's token uses.
pub(crate) struct Writing<'d, 'l> {
    writer: Writer<'d, 'l>,
    /// A reader of the output's own flow: its head, and the last good
    /// grain a repeat fill writes again.
    own: Reader<'d, 'l>,
    /// The last-committed-index guard: the head the newest own commit
    /// moves the flow to, the grain's index or the samples' exclusive end,
    /// set before libmxl commits. Unset until the first own commit, so the
    /// commits of a writer the output took over before it are not another
    /// writer's.
    guard: Option<u64>,
    /// The head the last successful own commit moved the flow to.
    done: Option<u64>,
    /// Another writer moved the head past the guard or behind `done`: this
    /// one writes no more.
    foreign: bool,
    /// Whether each tick is written.
    enabled: Enabled,
    /// The control side was told of the other writer.
    reported: bool,
    /// Where a write that cannot reach the flow lands, and where a repeat
    /// fill copies the last good grain out first.
    scratch: Vec<u8>,
    /// The grain a singleton's black or constant fill writes; empty for
    /// any other fill.
    template: Vec<u8>,
    last_valid: Option<u64>,
    /// Per staging slot, tick k's at `k % len`, the tick `process` last
    /// opened the grain for, or `u64::MAX`: the grain twin of
    /// [`Block::tick`]. One slot at depth 1.
    opened: Box<[u64]>,
}

/// An output of a running lane.
pub(crate) struct Output<'d, 'l> {
    pub(crate) name: String,
    pub(crate) fill: Fill,
    pub(crate) events: Events,
    pub(crate) token: Token,
    /// The last tick the pull host's clock thread failed to withhold in a
    /// lane with a video or data output, or `u64::MAX`; the step reports
    /// it.
    pub(crate) failed: AtomicU64,
    /// The status of that failure, stored before `failed`.
    pub(crate) failed_status: AtomicU32,
    /// The tick at which the pull host's clock thread found another
    /// writer, or `u64::MAX`; the step reports it.
    pub(crate) foreign: AtomicU64,
    /// The member flow id.
    flow: String,
    /// The frame of a video output's flow.
    frame: Option<Frame>,
    /// An audio output's hold ring: tick k's block is `k % len`.
    blocks: Box<[UnsafeCell<Block>]>,
    cell: UnsafeCell<Writing<'d, 'l>>,
}

// SAFETY: `cell` is used by one thread at a time: the hard-rt host's only
// thread, or in the pull host the holder of `token`, whose claim acquires
// and whose release releases the writer state. A block is used by one
// thread at a time, as `Output::block` states.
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
    #[expect(
        clippy::mut_from_ref,
        reason = "the caller is the one user, as Safety says"
    )]
    pub(crate) unsafe fn writing(&self) -> &mut Writing<'d, 'l> {
        // SAFETY: the caller's contract.
        unsafe { &mut *self.cell.get() }
    }

    /// Tick `k`'s block of an audio output's hold ring; `None` for another
    /// output.
    ///
    /// # Safety
    ///
    /// The caller is the one thread using the block: the thread computing
    /// tick k until the tick is committed or handed over, then the thread
    /// that commits it, holding the token. The pull host's step takes a
    /// block for tick k only once every output's token passed tick k - len,
    /// so the clock thread no longer reads it.
    #[expect(
        clippy::mut_from_ref,
        reason = "the caller is the one user, as Safety says"
    )]
    pub(crate) unsafe fn block(&self, k: u64) -> Option<&mut Block> {
        let n = self.blocks.len() as u64;
        // SAFETY: the caller's contract.
        (n > 0).then(|| unsafe { &mut *self.blocks[(k % n) as usize].get() })
    }

    /// The ticks the hold ring holds: 0 for a video or data output.
    pub(crate) fn ring(&self) -> u64 {
        self.blocks.len() as u64
    }
}

impl Writing<'_, '_> {
    /// Checks the head for another writer's commit, before every write and
    /// at every wake of the hard-rt host.
    pub(crate) fn check_foreign(&mut self) {
        if !self.foreign && moved_by_another(self.guard, self.done, self.own.head()) {
            self.foreign = true;
        }
    }

    /// Before the first own commit, tells the writer where the flow's head
    /// stands, so what lies between it and the first tick written does not
    /// read as content. The writer before may still commit up to then.
    fn follow_head(&mut self) {
        if self.done.is_none()
            && let Ok(head) = self.own.head()
        {
            match &mut self.writer {
                Writer::Grains(w) => w.written_to(head),
                Writer::Samples(w) => w.written_to(head),
            }
        }
    }

    /// Whether nothing of tick `k` is written: another writer took the
    /// flow, or the output is disabled.
    fn silent(&self, k: u64) -> bool {
        self.foreign || !self.enabled.at(k)
    }

    /// Sets the guard to the head the commit of tick `k` over `range`
    /// moves the flow to, before it is made.
    fn arm(&mut self, k: u64, range: &Range<u64>) {
        self.guard = Some(match self.writer {
            Writer::Grains(_) => k,
            Writer::Samples(..) => range.end,
        });
    }

    /// True once, when another writer was found.
    pub(crate) fn foreign_found(&mut self) -> bool {
        let found = self.foreign && !self.reported;
        self.reported = self.foreign;
        found
    }

    /// The grain `process` writes for tick `k`: staged or in place, or
    /// scratch when the flow cannot take it.
    fn grain(&mut self, k: u64, staged: bool) -> &mut [u8] {
        let silent = self.silent(k);
        if !silent {
            self.follow_head();
        }
        let n = self.opened.len() as u64;
        self.opened[(k % n) as usize] = k;
        let Writer::Grains(w) = &mut self.writer else {
            return &mut [];
        };
        let bytes = if silent {
            None
        } else if staged {
            Some(w.stage(k))
        } else if w.held() == Some(k) || w.begin(k).is_ok() {
            w.payload()
        } else {
            None
        };
        match bytes {
            Some(bytes) => bytes,
            None => {
                self.scratch.fill(0);
                &mut self.scratch[..]
            }
        }
    }

    /// Tick `k`'s grain as `process` left it, before it is committed:
    /// held open or staged. `None` when `process` did not open it, it went
    /// to scratch, or another writer took the flow.
    fn computed(&mut self, k: u64) -> Option<&[u8]> {
        let n = self.opened.len() as u64;
        if self.silent(k) || self.opened[(k % n) as usize] != k {
            return None;
        }
        let Writer::Grains(w) = &mut self.writer else {
            return None;
        };
        if w.held() == Some(k) {
            return w.payload().map(|p| &*p);
        }
        w.staged().then(|| w.staging(k))
    }

    /// Commits tick `k` as `process` left it, an audio output's from its
    /// `block`: valid content, or INVALID by the function's rule. An output
    /// `process` did not open is withheld.
    pub(crate) fn commit(
        &mut self,
        k: u64,
        range: Range<u64>,
        valid: bool,
        block: Option<&Block>,
    ) -> Result<(), WriteError> {
        self.check_foreign();
        if self.silent(k) {
            return Ok(());
        }
        self.follow_head();
        self.arm(k, &range);
        let n = self.opened.len() as u64;
        let opened = self.opened[(k % n) as usize] == k;
        let result = match &mut self.writer {
            Writer::Grains(w) if w.held() == Some(k) => w.finish(valid && opened),
            Writer::Grains(w) if opened && valid && w.staged() => w.commit_staged(k),
            Writer::Grains(w) => w.write_invalid(k),
            Writer::Samples(w) => match block.filter(|b| valid && b.tick == k) {
                Some(block) => w.write(range.clone(), block),
                None => w.write_zeros(range.clone()),
            },
        };
        let opened = opened || block.is_some_and(|b| b.tick == k);
        self.committed(k, result, valid && opened)
    }

    /// Withholds tick `k`: INVALID or zeros, or for a singleton its fill.
    pub(crate) fn withhold(
        &mut self,
        k: u64,
        range: Range<u64>,
        fill: Option<(Fill, Events)>,
    ) -> Result<(), WriteError> {
        self.check_foreign();
        if self.silent(k) {
            return Ok(());
        }
        self.follow_head();
        self.arm(k, &range);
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
            (Writer::Grains(w), Some((Fill::Black | Fill::Constant, _))) => {
                valid = true;
                open_held(w, k).and_then(|()| {
                    // The template is the writer's size: `output` checked.
                    w.payload()
                        .expect("held open")
                        .copy_from_slice(&self.template);
                    w.finish(true)
                })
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
            (Writer::Samples(w), _) => w.write_zeros(range.clone()),
        };
        self.committed(k, result, valid)
    }

    fn committed(
        &mut self,
        k: u64,
        result: Result<(), WriteError>,
        valid: bool,
    ) -> Result<(), WriteError> {
        result?;
        self.done = self.guard;
        if valid && matches!(self.writer, Writer::Grains(_)) {
            self.last_valid = Some(k);
        }
        Ok(())
    }
}

/// Whether another writer committed, from the head and the output's guard
/// and `done`, unset until its first own commit and its first successful
/// one. Own commits move the head up: the token passes in index order. A
/// head past the guard or behind `done` is therefore another writer's; one
/// between them is the head an own write that failed left.
fn moved_by_another(guard: Option<u64>, done: Option<u64>, head: Result<u64, Failure>) -> bool {
    head.is_ok_and(|head| {
        guard.is_some_and(|guard| head > guard) || done.is_some_and(|done| head < done)
    })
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

impl<'a, 'd, 'l> TickInputs<'a, 'd, 'l> {
    fn find(&self, port: &str) -> Option<&'a Input<'d, 'l>> {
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

    fn state(&self, port: &str) -> InputState {
        self.find(port).map_or(InputState::Live, |i| i.state)
    }

    fn source(&self, port: &str) -> Option<Source<'_>> {
        self.find(port).map(|i| Source {
            flow: &i.spec.flow,
            offset: i.spec.offset,
        })
    }

    fn frame(&self, port: &str) -> Option<Frame> {
        self.find(port)?.frame
    }
}

/// An output's slots for the ticks the runtime already withholds, which
/// the computing thread owns.
pub(crate) struct Scratch {
    grain: Vec<u8>,
    block: Block,
}

/// The slots of one tick's outputs.
pub(crate) struct TickOutputs<'a, 'd, 'l> {
    pub(crate) outputs: &'a [Output<'d, 'l>],
    pub(crate) scratch: &'a mut [Scratch],
    pub(crate) tick: u64,
    pub(crate) place: Place,
}

impl<'d, 'l> TickOutputs<'_, 'd, 'l> {
    fn find(&self, port: &str) -> Option<usize> {
        self.outputs.iter().position(|o| o.name == port)
    }

    /// Output `port`'s grain for the tick, with an envelope started in it
    /// for an event output.
    fn slot(&mut self, port: &str) -> Option<(&mut [u8], Events)> {
        let i = self.find(port)?;
        let output = &self.outputs[i];
        Some((
            lend(output, &mut self.scratch[i], self.tick, self.place),
            output.events,
        ))
    }
}

/// Output `output`'s grain for tick `tick` at `place`, with an envelope
/// started in it for an event output.
fn lend<'s>(
    output: &'s Output<'_, '_>,
    scratch: &'s mut Scratch,
    tick: u64,
    place: Place,
) -> &'s mut [u8] {
    let bytes = if place == Place::Scratch {
        let grain = &mut scratch.grain[..];
        grain.fill(0);
        grain
    } else {
        // SAFETY: the hard-rt host's one thread, or the pull host's step,
        // which holds every output's token for a tick it does not compute
        // into scratch; `&mut` on the tick's outputs lends each output's
        // writer state once at a time.
        unsafe { output.writing() }.grain(tick, place == Place::Staged)
    };
    if let Some((capacity, max)) = output.events {
        EnvelopeWriter::start(bytes, capacity, max);
    }
    bytes
}

impl Outputs for TickOutputs<'_, '_, '_> {
    fn frame(&self, port: &str) -> Option<Frame> {
        self.outputs[self.find(port)?].frame
    }

    fn grain(&mut self, port: &str) -> &mut [u8] {
        match self.slot(port) {
            Some((bytes, _)) => bytes,
            None => &mut [],
        }
    }

    fn samples(&mut self, port: &str) -> &mut dyn SamplesMut {
        let i = self.find(port).expect("an audio output of the domain");
        let tick = self.tick;
        let block = match self.place {
            Place::Scratch => &mut self.scratch[i].block,
            // SAFETY: the computing thread holds tick `tick`'s block: the
            // hard-rt host's one thread, or the pull host's step, which
            // took the tick into the ring only once the ring passed it.
            _ => unsafe { self.outputs[i].block(tick) }.expect("an audio output"),
        };
        block.tick = tick;
        block.bytes.fill(0);
        block
    }

    fn events(&mut self, port: &str) -> EnvelopeWriter<'_> {
        let (bytes, events) = self.slot(port).expect("an event output of the domain");
        let (capacity, max) = events.unwrap_or((0, 0));
        EnvelopeWriter::start(bytes, capacity, max)
    }

    fn grains<'s>(&'s mut self, ports: &[&str], out: &mut [&'s mut [u8]]) {
        let (tick, place) = (self.tick, self.place);
        for (output, scratch) in self.outputs.iter().zip(self.scratch.iter_mut()) {
            if let Some(p) = ports.iter().position(|&port| port == output.name) {
                out[p] = lend(output, scratch, tick, place);
            }
        }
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
    /// [`Held::suspect`].
    pub(crate) suspect: u64,
}

/// What to do with a pending tick now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Commit(Fate),
    Withhold(Reason),
}

/// The opener's answer to a request for an input.
pub(crate) enum Answer<'d, 'l> {
    /// Nothing to do: the flow is absent, or it is the one the input reads.
    Unchanged,
    /// The flow was created again: the input's reader goes back first.
    Detach,
    /// The flow, opened.
    Opened(Opened<'d, 'l>),
}

/// What the tick thread hands the opener to release or free.
pub(crate) enum Spent<'d, 'l> {
    Reader(Reader<'d, 'l>),
    Slot(Vec<u8>),
    /// The id of a flow an input was routed away from.
    Flow(String),
    /// A flow opened that the input does not read.
    Opened(Opened<'d, 'l>),
}

/// The opener's answer to a request, or a flow it opened ahead: the input,
/// the apply point of the route it is for ([`Route::at`]), and the answer
/// or the flow, `None` to drop one opened before.
pub(crate) type Answered<'d, 'l> = (usize, u64, Answer<'d, 'l>);
pub(crate) type Ahead<'d, 'l> = (usize, u64, Option<Opened<'d, 'l>>);

/// A request to the opener.
#[derive(Clone, Copy)]
pub(crate) struct Request {
    pub(crate) input: usize,
    /// The apply point of the route the input reads by.
    pub(crate) at: u64,
    /// The inode of the data file it reads, 0 without a reader.
    pub(crate) inode: u64,
    pub(crate) held: bool,
}

/// The links to the opener thread: the requests, the answers, the flows
/// opened ahead, and what the tick thread hands back.
pub(crate) struct Links<'d, 'l> {
    pub(crate) requests: Producer<Request>,
    pub(crate) answers: Consumer<Answered<'d, 'l>>,
    pub(crate) aheads: Consumer<Ahead<'d, 'l>>,
    pub(crate) spent: Producer<Spent<'d, 'l>>,
    /// What was leaked because the spent ring was full.
    leaked: Arc<AtomicU64>,
}

impl<'d, 'l> Links<'d, 'l> {
    /// Hands `spent` back to the opener, or leaks it when the ring is full:
    /// it is never released or freed on the tick thread.
    fn hand_back(&mut self, spent: Spent<'d, 'l>) {
        if let Err(spent) = self.spent.push(spent) {
            std::mem::forget(spent);
            self.leaked.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// What a class-3 replay of the lane's ticks needs of the lane: its
/// inputs, the lane's outputs, and scratch slots of their sizes, which
/// the replay writes into and nothing reads. Made from the lane off RT
/// ([`Lane::replay`]) and kept on the replay thread.
pub struct ReplayLane<'d, 'l> {
    rate: Rate,
    block: u64,
    inputs: Vec<InputSpec>,
    outputs: Arc<[Output<'d, 'l>]>,
    members: Arc<Families>,
    scratch: Vec<Scratch>,
}

impl<'d, 'l> ReplayLane<'d, 'l> {
    /// The lane's inputs.
    pub fn inputs(&self) -> &[InputSpec] {
        &self.inputs
    }

    /// The history of one replay attempt ([`crate::replay::History`]):
    /// its inputs read by index from readers of `domain`, a libmxl
    /// instance of the replay's own on the lane's domain, since an
    /// instance holds one reader per flow and the lane's are the tick
    /// thread's. Each opens at its first read; every attempt starts with
    /// none held.
    pub fn history<'a, 'r>(&'a mut self, domain: &'r Domain<'l>) -> Replayed<'a, 'r, 'd, 'l> {
        let inputs = self
            .inputs
            .iter()
            .map(|spec| Input::new(spec.clone(), Vec::new()));
        Replayed {
            domain,
            members: self.members.clone(),
            rate: self.rate,
            block: self.block,
            unlocked: AtomicU64::new(0),
            inputs: ReplayInputs(inputs.collect()),
            outputs: TickOutputs {
                outputs: &self.outputs,
                scratch: &mut self.scratch,
                tick: 0,
                place: Place::Scratch,
            },
        }
    }
}

/// A replay attempt's inputs, viewed as [`TickInputs`] views the lane's.
struct ReplayInputs<'r, 'l>(Vec<Input<'r, 'l>>);

impl Inputs for ReplayInputs<'_, '_> {
    fn grain(&self, port: &str) -> Read<&[u8]> {
        TickInputs(&self.0)
            .find(port)
            .map_or(Read::Missing, Input::grain)
    }

    fn samples(&self, port: &str) -> Read<&dyn Samples> {
        TickInputs(&self.0)
            .find(port)
            .map_or(Read::Missing, Input::samples)
    }

    fn events(&self, port: &str) -> Read<Envelope<'_>> {
        TickInputs(&self.0)
            .find(port)
            .map_or(Read::Missing, Input::events)
    }

    fn state(&self, port: &str) -> InputState {
        TickInputs(&self.0).state(port)
    }

    fn source(&self, port: &str) -> Option<Source<'_>> {
        let input = TickInputs(&self.0).find(port)?;
        Some(Source {
            flow: &input.spec.flow,
            offset: input.spec.offset,
        })
    }

    fn frame(&self, port: &str) -> Option<Frame> {
        TickInputs(&self.0).frame(port)
    }
}

/// One replay attempt's history: see [`ReplayLane::history`].
pub struct Replayed<'a, 'r, 'd, 'l> {
    domain: &'r Domain<'l>,
    members: Arc<Families>,
    rate: Rate,
    block: u64,
    unlocked: AtomicU64,
    inputs: ReplayInputs<'r, 'l>,
    outputs: TickOutputs<'a, 'd, 'l>,
}

impl Replayed<'_, '_, '_, '_> {
    /// How long every input's history holds an index past the read
    /// `window` gives the input, in ns: the least readable depth of the
    /// rings ([`Reader::depth`]), each at the rate its input reads at, less
    /// the input's window; `u64::MAX` with no inputs. Opens each input's
    /// reader as its first read would; an input whose flow does not open
    /// is left out, as each of its reads fails at once.
    pub fn reach(&mut self, window: impl Fn(&InputSpec) -> u64) -> u64 {
        self.reach_by(|_, spec, ns| ns.map_or(u64::MAX, |ns| ns.saturating_sub(window(spec))))
    }

    /// The least usable span across the inputs, given each input's position,
    /// spec and readable span in nanoseconds when its ring opens.
    pub fn reach_by(&mut self, usable: impl Fn(usize, &InputSpec, Option<u64>) -> u64) -> u64 {
        let mut reach = u64::MAX;
        for input in 0..self.inputs.0.len() {
            self.open(input);
            let i = &self.inputs.0[input];
            let ns = i
                .reader
                .as_ref()
                .and_then(|r| mfdk_describe::timing::tick_ns(i.spec.rate, r.depth()));
            reach = reach.min(usable(input, &i.spec, ns));
        }
        reach
    }

    /// Opens `input`'s reader unless it holds one.
    fn open(&mut self, input: usize) {
        let (domain, rate, block) = (self.domain, self.rate, self.block);
        let i = &mut self.inputs.0[input];
        if i.reader.is_none()
            && let Ok(opened) = open(domain, &i.spec, rate, block, 0, &self.unlocked)
        {
            i.attach(opened, 0);
        }
    }
}

impl crate::replay::History for Replayed<'_, '_, '_, '_> {
    fn fill(&mut self, input: usize, range: Range<u64>) {
        self.inputs.0[input].prepare_view(range);
    }

    fn read(&mut self, input: usize, range: Range<u64>) -> Result<(), Failure> {
        self.open(input);
        let i = &mut self.inputs.0[input];
        self.outputs.tick = range.start;
        i.prepare_view(range.clone());
        // Without a reader the read fails at once, as on the tick thread,
        // and the input's fill stands in.
        let read = match &i.reader {
            None => Err(Failure::Late),
            Some(reader) if i.spec.format == Format::Audio => reader.samples(range).map(drop),
            Some(reader) => reader.grain(range.start).map(drop),
        };
        i.arrived = read;
        // Judged by `outlived` whether or not `process` asks for it.
        i.used
            .set((read.is_ok() && i.spec.format.discrete()).then_some(i.range.start));
        read
    }

    fn outlived(&self, math: &impl IndexMath, now: u64) -> bool {
        // As the tick thread, which reads what `process` left unread, and
        // nothing on a tick it did not process: a repeat is of the newest
        // grain of a processed tick.
        self.inputs.0.iter().any(|i| {
            i.read();
            i.outlived(math, now)
        })
    }

    fn rate(&mut self, input: usize) -> Rate {
        if self.inputs.0[input].state == InputState::Live {
            self.open(input);
        }
        self.inputs.0[input].rate()
    }

    fn digest(&self, input: usize) -> Option<u64> {
        self.inputs.0[input].own
    }

    fn views(&mut self) -> (&dyn Inputs, &mut dyn Outputs) {
        (&self.inputs, &mut self.outputs)
    }

    fn members(&self) -> Arc<Families> {
        self.members.clone()
    }

    fn change(&mut self, change: Change) {
        let i = change.input;
        if let Some(input) = self.inputs.0.get_mut(i) {
            input.take_change(change);
            if std::mem::take(&mut input.repoll) {
                // Its digest is known before the tick's reads.
                self.open(i);
            }
        }
    }
}

/// One clock domain: its schedule, params, inputs and outputs, and the
/// ticks computed and not yet committed.
pub struct Lane<'d, 'l, P, M> {
    pub(crate) schedule: Schedule<M>,
    pub(crate) depth: u8,
    pub(crate) params: Taker<P>,
    pub(crate) inputs: Vec<Input<'d, 'l>>,
    pub(crate) outputs: Arc<[Output<'d, 'l>]>,
    /// The instance's family members, which a tick's member handles name.
    pub(crate) members: Arc<Families>,
    /// Per output, the slots of the ticks the runtime already withholds.
    pub(crate) scratch: Vec<Scratch>,
    /// The next tick to compute.
    pub(crate) next: u64,
    /// The first tick, which the process moves until the step starts the
    /// lane.
    pub(crate) start: Arc<Start>,
    /// The first tick as the step last read it, which its tokens name.
    anchor: u64,
    pub(crate) pending: VecDeque<Pending>,
    /// The last pending tick [`ask`] passed.
    asked: Option<u64>,
    /// [`Held::suspect`], as of the last tick computed.
    pub(crate) suspect: u64,
    /// The most ticks pending: one while an output holds grains, the
    /// hold ring's blocks when every output is audio.
    gate: usize,
    /// Every output is audio: the pull host's clock thread commits them.
    pub(crate) audio: bool,
    /// [`Lane::overlong`].
    overlong: Option<(usize, u64)>,
    /// The pull host's step hands an audio lane's ticks to the clock
    /// thread on this ring.
    pub(crate) handed: Producer<Pending>,
    /// The clock thread's end of the hand-over, while no host runs.
    pub(crate) commits: Option<Commits>,
    /// The next tick, queued withheld because its params did not cover it
    /// at its due time, and computed once they do.
    pub(crate) unprepared: Option<u64>,
    pub(crate) fence: Option<Box<dyn Fence + Send>>,
    /// The step detector of the scheduler's wakes, where the fence takes
    /// the steps.
    pub(crate) watch: Option<Watch>,
    /// The lane's stop once an output found another writer.
    pub(crate) foreign: Option<Stop>,
    reports: Producer<Report>,
    dropped: Arc<AtomicU64>,
    links: Links<'d, 'l>,
    stall_ns: u64,
    /// The margin in force, which a pull host's clock thread follows.
    pub(crate) margin: Arc<AtomicU64>,
    /// The margin the last open of an audio input raised a singleton to,
    /// under which the params take it no more; 0 before. A pull host's clock
    /// thread times by it too.
    pub(crate) raised: Arc<AtomicU64>,
    /// Held slots and silences whose lock was refused.
    unlocked: Arc<AtomicU64>,
    /// Where `process` writes its metrics and log records.
    pub(crate) records: Option<Box<dyn Records + Send>>,
}

/// The pull host's clock thread's end of an audio lane's commits: the
/// ticks the step handed over, and the reports of what became of them.
pub(crate) struct Commits {
    pub(crate) handed: Consumer<Pending>,
    /// The ticks taken off `handed` and not reported yet, oldest first, so
    /// the fence is handed every one of them ([`ask`]).
    pub(crate) taken: VecDeque<Pending>,
    /// The last tick of `taken` [`ask`] passed.
    pub(crate) asked: Option<u64>,
    reports: Producer<Report>,
    dropped: Arc<AtomicU64>,
}

impl Commits {
    /// Takes the ticks handed over into `taken`, as many as it has room
    /// for without growing.
    pub(crate) fn take(&mut self) {
        while self.taken.len() < self.taken.capacity()
            && let Some(p) = self.handed.pop()
        {
            self.taken.push_back(p);
        }
    }

    pub(crate) fn report(&mut self, report: Report) {
        if self.reports.push(report).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// What a lane counts beside its reports.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    /// Reports dropped because the ring was full.
    pub dropped: u64,
    /// Held slots and silences of inputs opened after the memory lock
    /// whose own lock was refused.
    pub unlocked: u64,
    /// Readers and grain slots the lane leaked, never to be released or
    /// freed, because the ring back to the opener was full.
    pub leaked: u64,
}

/// The control side's end of a lane's reports.
pub struct Reports {
    ring: Consumer<Report>,
    /// What the pull host's clock thread reports of the ticks it commits.
    clock: Consumer<Report>,
    refused: Consumer<(usize, Absent)>,
    dropped: Arc<AtomicU64>,
    leaked: Arc<AtomicU64>,
    unlocked: Arc<AtomicU64>,
}

impl Reports {
    /// The next report: the lane's, then the pull host's clock thread's.
    pub fn pop(&mut self) -> Option<Report> {
        self.ring.pop().or_else(|| self.clock.pop())
    }

    /// An input whose flow the opener could not open, and why: once per
    /// input and cause, until the input opens a flow.
    pub fn refused(&mut self) -> Option<(usize, Absent)> {
        self.refused.pop()
    }

    /// What the lane counted so far.
    pub fn counts(&self) -> Counts {
        Counts {
            dropped: self.dropped.load(Ordering::Relaxed),
            unlocked: self.unlocked.load(Ordering::Relaxed),
            leaked: self.leaked.load(Ordering::Relaxed),
        }
    }
}

/// The lane's end of the opener thread.
pub struct OpenerEnd<'d, 'l> {
    pub(crate) domain: &'d Domain<'l>,
    pub(crate) inputs: Vec<InputSpec>,
    pub(crate) rate: Rate,
    pub(crate) block: u64,
    pub(crate) requests: Consumer<Request>,
    pub(crate) answers: Producer<Answered<'d, 'l>>,
    pub(crate) aheads: Producer<Ahead<'d, 'l>>,
    pub(crate) routes: Consumer<(usize, Route)>,
    pub(crate) spent: Consumer<Spent<'d, 'l>>,
    pub(crate) refused: Producer<(usize, Absent)>,
    pub(crate) unlocked: Arc<AtomicU64>,
    pub(crate) asker: Asker,
}

impl<'d, 'l, P, M: IndexMath> Lane<'d, 'l, P, M> {
    /// [`Lane::build`], then [`Lane::open_inputs`].
    #[expect(
        clippy::too_many_arguments,
        reason = "what a lane is built of, each from its own owner"
    )]
    pub fn new(
        domain: &'d Domain<'l>,
        schedule: Schedule<M>,
        depth: u8,
        first: u64,
        params: Taker<P>,
        inputs: Vec<InputSpec>,
        outputs: Vec<OutputSpec>,
        fence: Option<Box<dyn Fence + Send>>,
    ) -> Result<(Self, Reports, OpenerEnd<'d, 'l>), Error> {
        let built = Self::build(
            domain, schedule, depth, first, params, inputs, outputs, fence,
        );
        built.map(|(mut lane, reports, opener)| {
            lane.open_inputs(domain);
            (lane, reports, opener)
        })
    }

    /// A lane on `domain` from tick `first`, with the member flows of its
    /// outputs created and none of its inputs opened yet. A replicated
    /// profile needs a `fence`.
    #[expect(
        clippy::too_many_arguments,
        reason = "what a lane is built of, each from its own owner"
    )]
    pub fn build(
        domain: &'d Domain<'l>,
        schedule: Schedule<M>,
        depth: u8,
        first: u64,
        mut params: Taker<P>,
        inputs: Vec<InputSpec>,
        outputs: Vec<OutputSpec>,
        fence: Option<Box<dyn Fence + Send>>,
    ) -> Result<(Self, Reports, OpenerEnd<'d, 'l>), Error> {
        if schedule.profile() == Profile::Replicated && fence.is_none() {
            return Err(Error::NoFence);
        }
        let rate = schedule.rate();
        let tick_ns = schedule.tick_ns();
        let capacity = pending_capacity(&schedule, first);
        validate_ports(&inputs, &outputs)?;
        let tick = schedule.range(first).map_or(1, |r| r.end - r.start);
        let lanes_inputs = inputs
            .into_iter()
            .map(|spec| Input::new(spec, Vec::new()))
            .collect::<Vec<_>>();
        let audio = !outputs.is_empty()
            && outputs
                .iter()
                .all(|o| matches!(o.def.essence, Essence::Audio { .. }));
        let mut lane_outputs = Vec::with_capacity(outputs.len());
        let mut scratch = Vec::with_capacity(outputs.len());
        let mut overlong = None;
        let enabled = params.outputs(outputs.len());
        for (i, (spec, enabled)) in outputs.into_iter().zip(enabled).enumerate() {
            let shape = (depth, capacity, tick, first);
            let (output, slots, longest) = output(domain, spec, enabled, shape)?;
            if let Some(longest) = longest.filter(|&l| tick > l) {
                overlong = overlong.or(Some((i, longest)));
            }
            lane_outputs.push(output);
            scratch.push(slots);
        }
        let (reports, ring_rx) = ring(REPORTS * (2 + lanes_inputs.len()));
        let (clock_reports, clock_rx) = ring(REPORTS);
        let (handed, handed_rx) = ring(capacity);
        let dropped = Arc::new(AtomicU64::new(0));
        let leaked = Arc::new(AtomicU64::new(0));
        let n = lanes_inputs.len().max(1);
        let (requests, requests_rx) = ring(n);
        let (answers_tx, answers) = ring(n);
        // One announcement hands back and opens at once.
        let (aheads_tx, aheads) = ring(2 * n);
        let routes = params.routes.take().unwrap_or_else(|| ring(1).1);
        // Between two turns of the opener an input hands back at most a
        // reader, a held slot and a silence per answer, two flows opened
        // ahead, and per change a held slot, a reader and a flow id, and
        // the two slots its next reader replaces.
        let (spent, spent_rx) = ring(12 * n);
        let (refused, refused_rx) = ring(n);
        let unlocked = params.unlocked.clone();
        let opener = OpenerEnd {
            domain,
            inputs: lanes_inputs.iter().map(|i| i.spec.clone()).collect(),
            rate,
            block: tick,
            requests: requests_rx,
            answers: answers_tx,
            aheads: aheads_tx,
            routes,
            spent: spent_rx,
            refused,
            unlocked: unlocked.clone(),
            asker: Asker::default(),
        };
        let lane = Lane {
            stall_ns: tick_ns.saturating_mul(50).max(2_000_000_000),
            margin: Arc::new(AtomicU64::new(schedule.timing().margin)),
            raised: Arc::default(),
            unlocked: unlocked.clone(),
            schedule,
            depth,
            params,
            inputs: lanes_inputs,
            outputs: lane_outputs.into(),
            members: Arc::default(),
            scratch,
            next: first,
            start: Arc::new(Start::new(first)),
            anchor: first,
            pending: VecDeque::with_capacity(capacity),
            asked: None,
            suspect: 0,
            gate: if audio { capacity } else { 1 },
            audio,
            overlong,
            handed,
            commits: Some(Commits {
                handed: handed_rx,
                taken: VecDeque::with_capacity(capacity),
                asked: None,
                reports: clock_reports,
                dropped: dropped.clone(),
            }),
            unprepared: None,
            watch: fence
                .as_ref()
                .and_then(|f| f.clock())
                .map(|c| Watch::new(tick_ns, c)),
            fence,
            foreign: None,
            records: None,
            reports,
            dropped: dropped.clone(),
            links: Links {
                requests,
                answers,
                aheads,
                spent,
                leaked: leaked.clone(),
            },
        };
        Ok((
            lane,
            Reports {
                ring: ring_rx,
                clock: clock_rx,
                refused: refused_rx,
                dropped,
                leaked,
                unlocked,
            },
            opener,
        ))
    }

    /// The earliest tick at or after `first` that avoids rewriting committed
    /// data. Each grain index must exceed its flow's head. Each sample block
    /// must start at or beyond its flow's head, the exclusive end of the
    /// last write.
    pub fn past_heads(&mut self, first: u64) -> u64 {
        let block = self.schedule.block();
        let outputs = Arc::get_mut(&mut self.outputs).expect("a lane that has not run");
        outputs.iter_mut().fold(first, |first, output| {
            let w = output.cell.get_mut();
            match (&w.writer, w.own.head()) {
                (Writer::Grains(_), Ok(head)) => first.max(head.saturating_add(1)),
                (Writer::Samples(_), Ok(head)) => first.max(head.div_ceil(block)),
                (_, Err(_)) => first,
            }
        })
    }

    /// Moves the first tick of a lane that has not run to `first`, so a
    /// lane built for one start tick starts at another.
    pub fn start_at(&mut self, first: u64) {
        let outputs = Arc::get_mut(&mut self.outputs).expect("a lane that has not run");
        for output in outputs {
            output.token = Token::new(first);
        }
        self.next = first;
        self.start = Arc::new(Start::new(first));
        self.anchor = first;
    }

    /// The lane's first tick, which the process moves while the lane runs
    /// on its threads, until the step starts it ([`Start`]).
    pub fn start(&self) -> Arc<Start> {
        Arc::clone(&self.start)
    }

    /// Whether the step runs `tick`, due: any tick once the lane started,
    /// and its first tick unless the process moved it since. A moved lane
    /// starts over at the tick it was moved to.
    #[cfg_attr(mfdk_rtsan, sanitize(realtime = "nonblocking"))]
    pub(crate) fn begins(&mut self, tick: u64) -> bool {
        if self.start.started() || self.start.begin(self.anchor, tick) {
            return true;
        }
        let first = self.start.first();
        for output in self.outputs.iter() {
            output.token.reset(first);
        }
        (self.next, self.anchor) = (first, first);
        false
    }

    /// Opens the reader of each input whose flow exists, off RT, with its
    /// readable history mapped and its held slot written (`open`), as
    /// the opener opens a flow that appears later. The process runs it
    /// after the memory lock, which then holds none of the input flows'
    /// mappings: a lock would count an upstream's ring into this process's
    /// locked memory.
    pub fn open_inputs(&mut self, domain: &'d Domain<'l>) {
        let (rate, block) = (self.schedule.rate(), self.block());
        for i in 0..self.inputs.len() {
            let spec = &self.inputs[i].spec;
            let inode = data_inode(domain, &spec.flow);
            if let Ok(opened) = open(domain, spec, rate, block, inode, &self.unlocked) {
                self.attach(i, opened, 0);
            }
        }
    }

    /// The lane with the instance's family members, each family's in the
    /// byte-wise order of their names; a lane built without has none.
    pub fn with_members(mut self, members: Families) -> Self {
        self.members = Arc::new(members);
        self
    }

    /// What a class-3 replay of the lane's ticks needs of the lane. Made
    /// off RT, before the tick thread takes the lane.
    pub fn replay(&self) -> ReplayLane<'d, 'l> {
        let scratch = self.scratch.iter().map(|s| Scratch {
            grain: vec![0; s.grain.len()],
            block: Block {
                bytes: vec![0; s.block.bytes.len()],
                channels: s.block.channels,
                tick: u64::MAX,
            },
        });
        ReplayLane {
            rate: self.schedule.rate(),
            block: self.block(),
            inputs: self
                .inputs
                .iter()
                .map(|i| {
                    let mut spec = i.spec.clone();
                    if spec.fill == Fill::Constant {
                        spec.constant = i.held().to_vec();
                    }
                    spec
                })
                .collect(),
            outputs: self.outputs.clone(),
            members: self.members.clone(),
            scratch: scratch.collect(),
        }
    }

    /// The indices of a tick.
    fn block(&self) -> u64 {
        self.schedule
            .range(self.next)
            .map_or(1, |r| r.end - r.start)
    }

    /// Takes the flow input `i` opened at `now` and hands back what it
    /// replaces. A continuous input whose flow has no lateness tag raises a
    /// singleton's margin to the one it needs at the flow's rate, up to the
    /// schedule's ceiling, which the ticks from the next on are due by; a
    /// discrete input's rate, the domain's, was known when the schedule was
    /// made.
    fn attach(&mut self, i: usize, opened: Opened<'d, 'l>, now: u64) {
        let need = opened.margin;
        let continuous = !self.inputs[i].spec.format.discrete();
        let replicated = self.schedule.profile() == Profile::Replicated;
        self.inputs[i].trust = replicated.then_some(opened.trust);
        let spent = self.inputs[i].attach(opened, now);
        if spent.capacity() > 0 {
            self.links.hand_back(Spent::Slot(spent));
        }
        let singleton = continuous && self.schedule.profile() == Profile::Singleton;
        if singleton && need > self.schedule.margin_ceiling() {
            self.report(Report::MarginCeiling {
                input: i,
                margin: need,
            });
        }
        let need = need.min(self.schedule.margin_ceiling());
        if singleton
            && need > self.schedule.timing().margin
            && self.schedule.set_margin(need).is_ok()
        {
            self.raised.store(need, Ordering::Release);
            self.margin.store(need, Ordering::Release);
            self.report(Report::Margin {
                input: i,
                margin: need,
            });
        }
    }

    /// Hands `process` `records` for its metric writes and log records,
    /// which [`Tick::metric`](mfdk_describe::tick::Tick::metric) and
    /// [`Tick::log`](mfdk_describe::tick::Tick::log) reach on the tick
    /// thread.
    pub fn records(&mut self, records: Box<dyn Records + Send>) {
        self.records = Some(records);
    }

    /// The margin in force, which every raise and every change the params
    /// carry moves, read off RT without the [`Report::Margin`] a full ring
    /// drops.
    pub fn margin_in_force(&self) -> Arc<AtomicU64> {
        self.margin.clone()
    }

    /// Takes the margin the params carry for the next tick, once they
    /// cover it, so that tick and every later one is due at it: a
    /// replicated set's M, from the tick its timing entry applies to. An M
    /// the timeline cannot hold (`Overflow`) leaves the lane at the M
    /// before. An open of an audio input on a flow without a lateness tag
    /// raises a singleton's beside the params, which then lower it no
    /// further than there.
    pub(crate) fn follow_margin(&mut self) {
        if let Some(m) = self.params.margin(self.next) {
            self.set_margin(m.max(self.raised.load(Ordering::Acquire)));
        }
    }

    /// Sets the margin for a lane whose first tick moved or whose
    /// params carry a new margin. Overflow leaves the old margin in force.
    pub fn set_margin(&mut self, m: u64) {
        if m != self.schedule.timing().margin && self.schedule.set_margin(m).is_ok() {
            self.margin.store(m, Ordering::Release);
        }
    }

    /// Watches the clock for steps at each wake of the lane's scheduler and
    /// counts them in `steps`, where the fence hands over none: a
    /// singleton's. A replica's fence gives its own ([`Fence::clock`]).
    pub fn watch(&mut self, steps: Arc<ClockSteps>) {
        if self.watch.is_none() {
            self.watch = Some(Watch::new(self.schedule.tick_ns(), steps));
        }
    }

    /// The first audio output whose tick is longer than libmxl writes at
    /// once, half its flow's ring, and that longest write: every write of
    /// it fails.
    pub fn overlong(&self) -> Option<(usize, u64)> {
        self.overlong
    }

    /// Each output's readable history in indices of its flow, as a reader
    /// reaches it ([`Reader::depth`]) in the ring the flow was created or
    /// opened with, which its writer holds from then on. Off RT, before a
    /// host runs the lane.
    pub fn depths(&mut self) -> Vec<u64> {
        self.outputs
            .iter()
            .map(|output| {
                // SAFETY: no thread runs the lane yet: `&mut self` is an
                // exclusive borrow, and the outputs are shared with no
                // other thread before a host runs.
                match &unsafe { output.writing() }.writer {
                    Writer::Grains(w) => w.depth(),
                    Writer::Samples(w) => w.depth(),
                }
            })
            .collect()
    }

    /// Writes every page of the lane's own slots and fills once, off RT,
    /// before the memory lock, so their first use on the tick thread takes
    /// no page fault: each input's constant, each output's scratch slots,
    /// fill grain and audio hold ring, and the slots of the ticks the
    /// runtime withholds. `open` writes the held slot of an input it
    /// opens, and maps its readable history.
    pub fn prefault(&mut self) {
        use crate::setup::prefault;
        for input in &mut self.inputs {
            prefault(input.held.get_mut());
        }
        for output in self.outputs.iter() {
            // SAFETY: no thread runs the lane yet: `&mut self` is its only
            // handle, and the outputs are shared with no other thread
            // before a host runs.
            let w = unsafe { output.writing() };
            prefault(&mut w.scratch);
            prefault(&mut w.template);
            for block in &output.blocks {
                // SAFETY: as above.
                prefault(&mut unsafe { &mut *block.get() }.bytes);
            }
        }
        for slots in &mut self.scratch {
            prefault(&mut slots.grain);
            prefault(&mut slots.block.bytes);
        }
    }

    pub(crate) fn report(&mut self, report: Report) {
        if self.reports.push(report).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Reports another writer of output `output`'s flow, found at tick
    /// `tick`, and stops the lane: the first one found is its stop.
    pub(crate) fn found_foreign(&mut self, output: usize, tick: u64) {
        self.report(Report::Foreign { output, tick });
        self.foreign.get_or_insert(Stop::Foreign { output, tick });
    }

    /// The lane's [`Stop::Foreign`] once an output found another writer,
    /// a find of the pull host's clock thread that no commit passed on yet
    /// included: the process reads it when the step's body has returned.
    pub fn found(&mut self) -> Option<Stop> {
        for output in 0..self.outputs.len() {
            let tick = self.outputs[output]
                .foreign
                .swap(u64::MAX, Ordering::Relaxed);
            if tick != u64::MAX {
                self.found_foreign(output, tick);
            }
        }
        self.foreign
    }

    /// The error the process ends with once the lane stopped with
    /// [`Stop::Foreign`] for output `output`:
    /// [`DomainError::ForeignWriter`] naming its member flow, exit 73.
    pub fn foreign_writer(&self, output: usize) -> DomainError {
        DomainError::ForeignWriter {
            flow: self.outputs[output].flow.clone(),
        }
    }

    /// Takes the input states and flows in force at tick `k`, once its
    /// params cover it. An input routed there takes the reader opened ahead
    /// for the route. Its head is polled again, as [`Lane::prepare`] polled
    /// the flow before, and so is that of one whose committed flow has
    /// another sample rate, whose silence is of that rate from this tick on.
    pub(crate) fn commit_inputs(&mut self, k: u64) {
        take_changes(&mut self.params, &mut self.inputs, &mut self.links, k);
        for i in 0..self.inputs.len() {
            let input = &mut self.inputs[i];
            if !std::mem::take(&mut input.repoll) {
                continue;
            }
            while input.ahead.front().is_some_and(|(at, _)| *at < input.at) {
                let stale = input.ahead.pop_front().map(|(_, o)| Spent::Opened(o));
                stale.into_iter().for_each(|s| self.links.hand_back(s));
            }
            if input.ahead.front().is_some_and(|(at, _)| *at == input.at)
                && let Some((_, opened)) = input.ahead.pop_front()
            {
                self.attach(i, opened, 0);
            }
            if let Some(range) = self.schedule.range(k) {
                let (math, rate) = (self.schedule.math(), self.schedule.rate());
                self.inputs[i].poll(math, rate, range);
            }
        }
    }

    pub(crate) fn with_tick<R>(
        &mut self,
        tick: u64,
        range: Range<u64>,
        start: u64,
        place: Place,
        run: impl FnOnce(&mut mfdk_describe::tick::Tick<'_>, &P) -> R,
    ) -> R {
        self.commit_inputs(tick);
        let crate::params::Take::Params(params) = self.params.take(tick) else {
            unreachable!("params covering the tick");
        };
        let inputs = TickInputs(&self.inputs);
        let mut outputs = TickOutputs {
            outputs: &self.outputs,
            scratch: &mut self.scratch,
            tick,
            place,
        };
        let mut t = mfdk_describe::tick::Tick::new(range, start, &inputs, &mut outputs)
            .with_members(&self.members);
        if let Some(records) = self.records.as_deref() {
            t = t.with_records(records);
        }
        run(&mut t, params)
    }

    /// Where `process` writes a tick the runtime does not yet withhold.
    pub(crate) fn place(&self) -> Place {
        if self.depth == 1 {
            Place::Flow
        } else {
            Place::Staged
        }
    }

    /// Queues the newest ticks of the gap `from..to` withheld, as many as
    /// the gate leaves room for, so each output's fill covers them in
    /// order after the ticks already pending.
    pub(crate) fn fill_gap(&mut self, from: u64, to: u64, now: u64) {
        let room = self.gate.saturating_sub(self.pending.len()) as u64;
        for tick in from.max(to.saturating_sub(room))..to {
            let Some(times) = self.schedule.times(tick) else {
                continue;
            };
            self.pending.push_back(Pending {
                tick,
                times,
                outcome: Outcome::Invalid,
                withheld: Some(Reason::Late),
                digest: 0,
                done: now,
                suspect: self.suspect,
            });
        }
    }

    /// No more ticks are computed until the oldest pending one commits.
    pub(crate) fn full(&self) -> bool {
        self.pending.len() >= self.gate
    }

    /// Between two ticks, takes the opener's answers: hands back the
    /// reader of an input whose flow was created again, which libmxl must
    /// release before it opens the new flow, and swaps in the readers the
    /// opener opened. Nothing is released on this thread: what it replaces
    /// goes back to the opener. A flow opened ahead waits for its route's
    /// tick, or is read at once when that tick has passed.
    pub(crate) fn swap_readers(&mut self, now: u64) {
        while let Some((i, at, answer)) = self.links.answers.pop() {
            let input = &mut self.inputs[i];
            input.asked = false;
            if at != input.at {
                // The input was routed since it asked.
                input.next_ask = now;
                if let Answer::Opened(o) = answer {
                    self.links.hand_back(Spent::Opened(o));
                }
                continue;
            }
            input.next_ask = now.saturating_add(self.stall_ns);
            let spent = match answer {
                Answer::Unchanged => [None, None, None],
                Answer::Detach => {
                    // Asked again at once: the opener takes that request,
                    // then releases the reader before it opens the flow.
                    input.next_ask = now;
                    [input.detach().map(Spent::Reader), None, None]
                }
                Answer::Opened(o) if input.reader.is_some() => [Some(Spent::Opened(o)), None, None],
                Answer::Opened(o) => {
                    self.attach(i, o, now);
                    let why = &mut self.inputs[i].why;
                    let reason = std::mem::replace(why, Reopened::Absent);
                    self.report(Report::Reopen { input: i, reason });
                    continue;
                }
            };
            for spent in spent.into_iter().flatten() {
                self.links.hand_back(spent);
            }
        }
        while let Some((i, at, opened)) = self.links.aheads.pop() {
            let input = &mut self.inputs[i];
            // The newest announcement stands: what was opened for this
            // route or a later one, since cancelled, goes back.
            while input.ahead.back().is_some_and(|(a, _)| *a >= at) || input.ahead.len() == AHEAD {
                let old = input.ahead.pop_back().map(|(_, o)| Spent::Opened(o));
                old.into_iter().for_each(|s| self.links.hand_back(s));
            }
            match opened {
                Some(o) if at > input.at => input.ahead.push_back((at, o)),
                Some(o) if at == input.at && input.reader.is_none() => self.attach(i, o, now),
                Some(o) => self.links.hand_back(Spent::Opened(o)),
                None => {}
            }
        }
    }

    /// Polls each input's head at the wake for tick `k`, and that of each
    /// audio flow opened ahead, so a gap in it before its tick is seen. An
    /// input without a reader, or whose head has not moved for the stall
    /// time, is sent to the opener, one request at a time. After a detach
    /// the next request follows at once; after any other answer, a stall
    /// time later.
    pub(crate) fn prepare(&mut self, k: u64, now: u64) {
        let math = self.schedule.math();
        let rate = self.schedule.rate();
        let Some(range) = self.schedule.range(k) else {
            return;
        };
        for (i, input) in self.inputs.iter_mut().enumerate() {
            let head = input.poll(math, rate, range.clone());
            if !input.spec.format.discrete() {
                let offset = input.spec.offset;
                for (_, o) in &mut input.ahead {
                    let end = input_range(math, rate, range.clone(), o.rate, false, offset).end;
                    if let Ok(head) = o.reader.head() {
                        o.trust.see(head, end);
                    }
                }
            }
            let stalled = match head {
                None | Some(Err(Failure::FlowInvalid)) => true,
                Some(Ok(h)) if h != input.watch.0 => {
                    input.watch = (h, now);
                    false
                }
                _ => now.saturating_sub(input.watch.1) >= self.stall_ns,
            };
            if stalled
                && !input.spec.flow.is_empty()
                && !input.asked
                && now >= input.next_ask
                && self
                    .links
                    .requests
                    .push(Request {
                        input: i,
                        at: input.at,
                        inode: input.inode,
                        held: input.reader.is_some(),
                    })
                    .is_ok()
            {
                input.asked = true;
                match head {
                    None => {}
                    Some(Err(Failure::FlowInvalid)) => input.why = Reopened::Invalid,
                    Some(_) => input.why = Reopened::Stalled,
                }
            }
        }
    }

    /// Reports that tick `tick` ran from the reading `woke` to `done`
    /// ([`Report::Ran`]).
    pub(crate) fn ran(&mut self, tick: u64, times: &Times, woke: u64, done: u64) {
        let late = woke.saturating_sub(times.due);
        let load = done.saturating_sub(woke);
        self.report(Report::Ran { tick, late, load });
    }

    /// The digest of the inputs whose read failed or that repeat a grain at
    /// computed tick `tick` ([`failed_digest`]), and its `outcome`, suspect
    /// if a grain it used went bad by now ([`Input::outlived`]). `mode`:
    /// `process` ran in the denormal mode. Every tick `process` ran for
    /// passes here, whatever withholds it, so the next one handed to the
    /// fence tells of one a state can be wrong from ([`Held::suspect`]).
    pub(crate) fn outlived(
        &mut self,
        tick: u64,
        mut outcome: Outcome,
        mode: bool,
        clock: &impl Clock,
    ) -> (u64, Outcome) {
        let digest = failed_digest(&self.inputs);
        let (math, now) = (self.schedule.math(), clock.now());
        for input in &self.inputs {
            if input.outlived(math, now) {
                outcome = Outcome::Suspect("an input's grain was written over");
            }
        }
        if digest != 0 || !mode || matches!(outcome, Outcome::Suspect(_)) {
            self.suspect = self.schedule.times(tick).map_or(self.suspect, |t| t.end);
        }
        (digest, outcome)
    }

    /// [`Lane::outlived`]; reports what the tick found of each input.
    pub(crate) fn digest(
        &mut self,
        tick: u64,
        outcome: Outcome,
        mode: bool,
        clock: &impl Clock,
    ) -> (u64, Outcome) {
        let (digest, outcome) = self.outlived(tick, outcome, mode, clock);
        for i in 0..self.inputs.len() {
            let input = &self.inputs[i];
            self.report(Report::Read {
                input: i,
                tick,
                from: input.range.start,
                to: input.range.end,
                rate: input.rate(),
                found: input.found.get(),
            });
        }
        (digest, outcome)
    }

    /// Whether a clock step fences a tick whose earliest commit is
    /// `earliest` ([`Fence::clock_fenced`]).
    pub(crate) fn clock_fenced(&self, earliest: u64) -> bool {
        self.fence
            .as_deref()
            .is_some_and(|f| f.clock_fenced(earliest))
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
        mut writing: impl for<'a> FnMut(&'a Output<'d, 'l>) -> &'a mut Writing<'d, 'l>,
    ) -> Fate {
        let range = self
            .schedule
            .range(p.tick)
            .expect("a computed tick has a range");
        let singleton = self.schedule.profile() == Profile::Singleton;
        let outputs = Arc::clone(&self.outputs);
        for (i, output) in outputs.iter().enumerate() {
            let w = writing(output);
            let fence = self.fence.as_deref_mut().map(|f| f as &mut dyn Fence);
            show_withheld(fence, i, output, w, p.tick, verdict);
            let result = write(output, w, p.tick, range.clone(), verdict, singleton);
            if let Err(e) = result {
                self.report(Report::WriteFailed {
                    output: i,
                    tick: p.tick,
                    status: e.status(),
                });
            }
            if w.foreign_found() {
                self.found_foreign(i, p.tick);
            }
        }
        fate(verdict, singleton)
    }

    /// Hands the pending ticks to the fence ([`ask`]).
    pub(crate) fn ask(&mut self, now: u64) {
        if let Some(fence) = self.fence.as_deref_mut() {
            let allowance = self.schedule.allowance();
            ask(allowance, fence, &self.pending, &mut self.asked, now);
        }
    }

    /// The next instant a pending tick needs this thread, if any.
    pub(crate) fn pending_wake(&self, now: u64) -> Option<u64> {
        self.pending.front().map(|p| wake(p, now))
    }
}

/// The next instant pending tick `p` needs its thread.
pub(crate) fn wake(p: &Pending, now: u64) -> u64 {
    if p.withheld.is_some() {
        p.times.withhold
    } else if now < p.times.earliest {
        p.times.earliest
    } else {
        now.saturating_add(POLL_NS).min(p.times.withhold)
    }
}

/// Writes tick `k` over `range` on `output`, whose writer state is `w`,
/// as `verdict` says: committed, or withheld with a singleton's fill.
pub(crate) fn write(
    output: &Output<'_, '_>,
    w: &mut Writing<'_, '_>,
    k: u64,
    range: Range<u64>,
    verdict: &Verdict,
    singleton: bool,
) -> Result<(), WriteError> {
    match verdict {
        Verdict::Commit(fate) => {
            // SAFETY: the committing thread holds tick k's block.
            let block = unsafe { output.block(k) };
            w.commit(k, range, *fate != Fate::Invalid, block.map(|b| &*b))
        }
        Verdict::Withhold(_) => {
            w.withhold(k, range, singleton.then_some((output.fill, output.events)))
        }
    }
}

/// Shows `fence` output `i`'s content of tick `k`, which `verdict`
/// withholds on the fence's answer, before it is written
/// ([`Fence::withheld`]). `w` is the output's writer state.
pub(crate) fn show_withheld(
    fence: Option<&mut dyn Fence>,
    i: usize,
    output: &Output<'_, '_>,
    w: &mut Writing<'_, '_>,
    k: u64,
    verdict: &Verdict,
) {
    let (Some(fence), Verdict::Withhold(Reason::Fence)) = (fence, verdict) else {
        return;
    };
    // SAFETY: the committing thread holds tick k's block.
    match unsafe { output.block(k) } {
        Some(b) if b.tick == k && !w.silent(k) => {
            let content = Content::Samples {
                bytes: &b.bytes,
                channels: b.channels,
            };
            fence.withheld(k, i, content);
        }
        Some(_) => {}
        None => {
            if let Some(grain) = w.computed(k) {
                fence.withheld(k, i, Content::Grain(grain));
            }
        }
    }
}

/// What a tick written as `verdict` says became.
pub(crate) fn fate(verdict: &Verdict, singleton: bool) -> Fate {
    match verdict {
        Verdict::Commit(fate) => *fate,
        Verdict::Withhold(reason) if singleton => Fate::Filled(*reason),
        Verdict::Withhold(reason) => Fate::Withheld(*reason),
    }
}

/// `reason` for a withheld tick of a replica, or [`Reason::Clock`] when
/// `fenced`, a clock step fences the tick ([`Fence::clock_fenced`]): a
/// tick withheld late, by the fence or degraded is then withheld for the
/// clock. A forward step makes the ticks it jumps late.
pub(crate) fn clocked(reason: Reason, fenced: bool) -> Reason {
    match reason {
        Reason::Late | Reason::Fence | Reason::Degraded if fenced => Reason::Clock,
        reason => reason,
    }
}

/// What to do with pending tick `p` at `now`, or `None` to wait.
pub(crate) fn verdict(
    profile: Profile,
    allowance: u64,
    mut fence: Option<&mut dyn Fence>,
    p: &Pending,
    now: u64,
) -> Option<Verdict> {
    let t = &p.times;
    let fenced = |fence: &Option<&mut dyn Fence>| {
        fence.as_deref().is_some_and(|f| f.clock_fenced(t.earliest))
    };
    if let Some(reason) = p.withheld {
        let reason = clocked(reason, fenced(&fence));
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
                let reason = clocked(Reason::Late, fenced(&fence));
                return (now >= t.withhold).then_some(Verdict::Withhold(reason));
            }
            let suspect = matches!(p.outcome, Outcome::Suspect(_));
            let decision = match fence.as_deref_mut() {
                Some(fence) => fence.decide(&held(p, allowance), now),
                None => Some(false),
            };
            // Read after the decision: an answer given before a step
            // counted since is not written.
            let clock = fenced(&fence);
            let withhold = || {
                Verdict::Withhold(match (suspect, p.digest) {
                    (true, _) => Reason::Suspect,
                    (false, 0) => clocked(Reason::Fence, clock),
                    _ => clocked(Reason::Degraded, clock),
                })
            };
            match decision {
                Some(true) if suspect || clock => Some(withhold()),
                Some(true) if p.outcome == Outcome::Invalid => Some(Verdict::Commit(Fate::Invalid)),
                Some(true) => Some(Verdict::Commit(Fate::Committed)),
                Some(false) => Some(withhold()),
                None if now >= t.withhold => Some(withhold()),
                None => None,
            }
        }
    }
}

/// Pending tick `p` as a replica's fence sees it, at allowance K.
fn held(p: &Pending, allowance: u64) -> Held {
    Held {
        tick: p.tick,
        times: p.times,
        allowance,
        digest: p.digest,
        may_commit_through: !matches!(p.outcome, Outcome::Suspect(_)),
        suspect: p.suspect,
    }
}

/// Hands `fence` every tick of `pending`, oldest first, that it decides
/// once [`verdict`] asks it: one computed by its bound and not withheld by
/// the runtime, once past its earliest commit. It tells `fence` of each the
/// reducer halted ([`Fence::halted`]). A fence that decides every
/// tick handed over thus keeps up with ticks shorter than its own turn,
/// where one asked only for the oldest tick would decide one a turn.
/// `asked` is the last tick passed, handed over or not, and the walk
/// starts after it, so each tick is looked at once.
pub(crate) fn ask(
    allowance: u64,
    fence: &mut dyn Fence,
    pending: &VecDeque<Pending>,
    asked: &mut Option<u64>,
    now: u64,
) {
    let from = pending.partition_point(|p| asked.is_some_and(|a| p.tick <= a));
    for p in pending.range(from..) {
        if now < p.times.earliest {
            return;
        }
        if p.withheld == Some(Reason::Halted) {
            fence.halted(&held(p, allowance));
        } else if p.withheld.is_none() && p.done <= p.times.bound && !fence.ask(&held(p, allowance))
        {
            return;
        }
        *asked = Some(p.tick);
    }
}

/// The bytes of an audio sample, 32-bit float.
const SAMPLE_BYTES: usize = 4;

/// [`Domain::data_inode`] of flow `id` on `domain`.
pub fn data_inode(domain: &Domain<'_>, id: &str) -> u64 {
    domain.data_inode(id)
}

/// The output `spec` describes, with its member flow created, and its
/// scratch slots.
#[expect(clippy::disallowed_methods, reason = "an output is built off RT")]
fn output<'d, 'l>(
    domain: &'d Domain<'l>,
    spec: OutputSpec,
    enabled: Enabled,
    (depth, capacity, tick, first): (u8, usize, u64, u64),
) -> Result<(Output<'d, 'l>, Scratch, Option<u64>), Error> {
    let format = match spec.def.essence {
        Essence::Video { .. } => Format::Video,
        Essence::Audio { .. } => Format::Audio,
        Essence::Data { .. } => Format::Data,
    };
    let block = |channels: usize| Block {
        bytes: vec![
            0;
            channels
                .saturating_mul(tick as usize)
                .saturating_mul(SAMPLE_BYTES)
        ],
        channels,
        tick: u64::MAX,
    };
    let mut longest = None;
    let (writer, channels) = match spec.def.essence {
        Essence::Audio { channels } => {
            let w = domain.sample_writer(&spec.def).map_err(Error::Output)?;
            longest = Some(w.longest());
            (Writer::Samples(Box::new(w)), channels as usize)
        }
        _ => {
            let mut w = domain.grain_writer(&spec.def).map_err(Error::Output)?;
            if depth > 1 {
                // One tick pending at a time: one staging grain.
                w.stage_depth(1).map_err(Error::Output)?;
            }
            (Writer::Grains(Box::new(w)), 0)
        }
    };
    let blocks = (0..capacity)
        .filter(|_| format == Format::Audio)
        .map(|_| UnsafeCell::new(block(channels)))
        .collect();
    let own = domain
        .reader(&spec.def.id, format, spec.def.rate)
        .map_err(|_| {
            Error::Output(DomainError::Mxl {
                call: "mxlCreateFlowReader",
                status: mxl_sys::MXL_ERR_FLOW_NOT_FOUND,
            })
        })?;
    let grain = match &writer {
        Writer::Grains(w) => w.size() as usize,
        Writer::Samples(_) => 0,
    };
    let template = match spec.fill {
        Fill::Black => black(&spec.def.to_json()),
        Fill::Constant => Some(spec.constant),
        _ => Some(Vec::new()),
    };
    let template = template
        .filter(|t| t.len() == grain || !matches!(spec.fill, Fill::Black | Fill::Constant))
        .ok_or_else(|| Error::Fill {
            port: spec.name.clone(),
            fill: spec.fill,
        })?;
    let output = Output {
        name: spec.name,
        fill: spec.fill,
        events: spec.events,
        token: Token::new(first),
        failed: AtomicU64::new(u64::MAX),
        failed_status: AtomicU32::new(0),
        foreign: AtomicU64::new(u64::MAX),
        frame: match spec.def.essence {
            Essence::Video { width, height, .. } => Some(Frame { width, height }),
            _ => None,
        },
        flow: spec.def.id,
        blocks,
        cell: UnsafeCell::new(Writing {
            writer,
            own,
            guard: None,
            done: None,
            foreign: false,
            enabled,
            reported: false,
            scratch: vec![0; grain],
            template,
            last_valid: None,
            opened: vec![u64::MAX; usize::from(depth).max(1)].into(),
        }),
    };
    let scratch = Scratch {
        grain: vec![0; grain],
        block: block(channels),
    };
    Ok((output, scratch, longest))
}

fn pending_capacity(schedule: &Schedule<impl IndexMath>, first: u64) -> usize {
    // Ticks from due to last instant, and one being computed.
    let span = schedule.times(first).map_or(0, |t| {
        t.withhold.saturating_sub(t.due) / schedule.tick_ns().max(1)
    });
    usize::try_from(span)
        .unwrap_or(usize::MAX)
        .saturating_add(2)
}
fn validate_ports(inputs: &[InputSpec], outputs: &[OutputSpec]) -> Result<(), Error> {
    let video = |o: &OutputSpec| matches!(o.def.essence, Essence::Video { .. });
    let grains =
        |o: &OutputSpec| o.events.is_none() && !matches!(o.def.essence, Essence::Audio { .. });
    for (port, fill, video, grains, content) in inputs
        .iter()
        .map(|i| {
            let grains = !i.events && i.format.discrete();
            let content = !i.constant.is_empty();
            (&i.name, i.fill, i.format == Format::Video, grains, content)
        })
        .chain(
            outputs
                .iter()
                .map(|o| (&o.name, o.fill, video(o), grains(o), true)),
        )
    {
        let constant = fill == Fill::Constant && !(grains && content);
        if constant || (fill == Fill::Black && !video) {
            return Err(Error::Fill {
                port: port.clone(),
                fill,
            });
        }
    }
    if let Some(i) = inputs
        .iter()
        .find(|i| i.frame.is_some() && i.format != Format::Video)
    {
        return Err(Error::Frame {
            port: i.name.clone(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use mfdk_time::Harness;

    use super::*;

    // An operator reads each count under a name of its own.
    #[test]
    fn a_lanes_counts_keep_their_names() {
        let count = |n| Arc::new(AtomicU64::new(n));
        let reports = Reports {
            ring: ring(1).1,
            clock: ring(1).1,
            refused: ring(1).1,
            dropped: count(1),
            leaked: count(2),
            unlocked: count(3),
        };
        let counts = Counts {
            dropped: 1,
            leaked: 2,
            unlocked: 3,
        };
        assert_eq!(reports.counts(), counts);
    }

    /// What the ticks of an audio input at 48 kHz and `tick` a second find
    /// when each is due and the head stands at `head` of the tick's number
    /// and range: true where the range reads. The flow was opened at the
    /// head `opened`, which is given the range of tick 0.
    fn trusted(
        tick: Rate,
        opened: impl Fn(Range<u64>) -> u64,
        head: impl Fn(u64, Range<u64>) -> u64,
    ) -> Vec<bool> {
        let range = |i| {
            let k = 30_000_000_000 + i;
            let khz48 = Rate::new(48_000, 1).unwrap();
            input_range(&Harness, tick, k..k + 1, khz48, false, 0)
        };
        let mut trust = Trust::new();
        trust.see(opened(range(0)), 0);
        (0..10)
            .map(|i| {
                let (r, head) = (range(i), head(i, range(i)));
                trust.see(head, r.end);
                head >= r.end && r.start >= trust.from
            })
            .collect()
    }

    /// Ticks of 20 ms, and of 1001/60000 s, 800 or 801 samples each.
    fn audio_ticks() -> [Rate; 2] {
        [(50, 1), (60_000, 1001)].map(|(n, d)| Rate::new(n, d).unwrap())
    }

    /// `true` for ten ticks but those in `failed`.
    fn but(failed: impl IntoIterator<Item = usize>) -> Vec<bool> {
        let mut ticks = vec![true; 10];
        failed.into_iter().for_each(|i| ticks[i] = false);
        ticks
    }

    // A producer that commits every grain at its earliest commit reuses the
    // slot of grain `k` no sooner than its limit, and a reader has the ring
    // less one grain from the end of `k` until then, at every rate.
    #[test]
    fn a_grain_is_good_until_its_slot_can_be_written_again() {
        for (n, d) in [(25, 1), (50, 1), (60_000, 1001)] {
            let rate = Rate::new(n, d).unwrap();
            let (k, ring) = (1_000_000_000, 10);
            for earliest in [-10_000_000, 0, 30_000_000] {
                let until = good_until(&Harness, rate, k, ring, earliest);
                let end = Harness.time_of(rate, k + 1).saturating_add_signed(earliest);
                let periods = 9 * 1_000_000_000 * d as u64 / n as u64;
                assert!((until - end).abs_diff(periods) <= 1, "{n}/{d} {earliest}");
            }
        }
    }

    // A source whose head is past each tick's end when the tick is due
    // fails no read of a tick that starts at or after the head the flow was
    // opened at. One opened during tick 0 fails that tick, and one first
    // written when tick 0 is due, 100 samples past its end, that tick and
    // the next, which starts below that head.
    #[test]
    fn a_healthy_source_reads_from_the_head_it_was_opened_at() {
        for tick in audio_ticks() {
            let healthy = |_, r: Range<u64>| r.end + 100;
            assert_eq!(trusted(tick, |r| r.start, healthy), but([]));
            assert_eq!(trusted(tick, |r| r.start + 1, healthy), but([0]));
            assert_eq!(trusted(tick, |_| 0, healthy), but([0, 1]));
            assert_eq!(trusted(tick, |_| u64::MAX, healthy), but([0, 1]));
        }
    }

    // A head below a tick's end when the tick is due is a gap once it
    // moves, whether or not the samples arrived after all: the ticks that
    // start below the first head seen then fail. A source late by less
    // than the margin never is below.
    #[test]
    fn samples_below_the_first_head_after_a_late_one_are_not_trusted() {
        for tick in audio_ticks() {
            // Tick 3 finds the head one sample short, tick 4 finds it 100
            // samples past its end again.
            let late = |i, r: Range<u64>| if i == 3 { r.end - 1 } else { r.end + 100 };
            assert_eq!(trusted(tick, |r| r.start, late), but([3, 4, 5]));
            // 34 ms past each tick's end, as of a source at its lateness:
            // the ticks until one starts at or after the new head fail.
            let late = |i, r: Range<u64>| if i == 3 { r.end - 1 } else { r.end + 34 * 48 };
            let failed = if tick.denominator() == 1 {
                3..=6
            } else {
                3..=7
            };
            assert_eq!(trusted(tick, |r| r.start, late), but(failed));
            // Exactly at each tick's end, as with no margin to spare.
            let late = |i, r: Range<u64>| if i == 3 { r.end - 1 } else { r.end };
            assert_eq!(trusted(tick, |r| r.start, late), but([3, 4]));
            // The head stands still for three ticks, then moves twice
            // before it is past a tick's end.
            let stood = |i, r: Range<u64>| match i {
                3..=5 => 1,
                6 | 7 => r.end - 1,
                _ => r.end,
            };
            assert_eq!(trusted(tick, |r| r.start, stood), but(3..=8));
        }
    }

    // A head that steps back is another writer's, which wrote nothing
    // below it, though it is past the tick's end.
    #[test]
    fn samples_below_a_head_that_stepped_back_are_not_trusted() {
        for tick in audio_ticks() {
            let back = |i, r: Range<u64>| if i < 3 { r.end + 5000 } else { r.end + 100 };
            assert_eq!(trusted(tick, |r| r.start, back), but([3, 4]));
        }
    }

    fn audio(numerator: u32, denominator: u32) -> String {
        format!(
            r#"{{"format": "urn:x-nmos:format:audio",
                "sample_rate": {{"numerator": {numerator}, "denominator": {denominator}}}}}"#
        )
    }

    // A continuous input reads its flow at the flow's own sample rate,
    // whatever the domain's: 48 kHz on a 50/1 domain, 44.1 kHz on a 48 kHz
    // one. A rate at which a tick can hold no sample is refused, as is a
    // definition without one.
    #[test]
    fn a_continuous_input_reads_at_its_flows_rate() {
        let rate = |n, d| Rate::new(n, d).unwrap();
        let fifty = rate(50, 1);
        assert_eq!(
            continuous_rate(&audio(48000, 1), fifty, 1),
            Ok(rate(48000, 1))
        );
        assert_eq!(samples_a_tick(fifty, 1, rate(48000, 1)), 960);
        assert_eq!(
            continuous_rate(&audio(44100, 1), rate(48000, 1), 256),
            Ok(rate(44100, 1))
        );
        assert_eq!(continuous_rate(&audio(50, 1), fifty, 1), Ok(fifty));
        let slow = continuous_rate(&audio(25, 1), fifty, 1).unwrap_err();
        assert_eq!(
            (slow.field, slow.expected.as_str(), slow.found.as_str()),
            ("sample_rate", "at least 50/1", "25/1")
        );
        let blocks = continuous_rate(&audio(100, 1), rate(48000, 1), 256).unwrap_err();
        assert_eq!(blocks.expected, "at least 48000/256");
        let none = continuous_rate(r#"{"grain_rate": {"numerator": 50}}"#, fifty, 1);
        assert_eq!(none.unwrap_err().field, "sample_rate");
    }

    // An input needs its floor less its offset, both in its own periods:
    // the declared floor, or two periods and at least 12 ms.
    #[test]
    fn an_input_needs_its_floor_past_its_offset_at_its_rate() {
        let spec = |floor, offset| InputSpec {
            name: "in".into(),
            flow: String::new(),
            format: Format::Audio,
            events: false,
            rate: Rate::new(50, 1).unwrap(),
            offset,
            floor,
            fill: Fill::Silence,
            constant: vec![],
            channels: 2,
            formats: vec![],
            frame: None,
        };
        let (fifty, khz48) = (Rate::new(50, 1).unwrap(), Rate::new(48000, 1).unwrap());
        assert_eq!(spec(None, 0).margin(fifty), 40_000_000);
        assert_eq!(spec(None, 0).margin(khz48), 12_000_000);
        // 12 ms less 480 samples at 48 kHz, 10 ms.
        assert_eq!(spec(None, 480).margin(khz48), 2_000_000);
        assert_eq!(spec(Some(50_000_000), 2).margin(fifty), 10_000_000);
        assert_eq!(spec(Some(5_000_000), 1).margin(fifty), 0);
    }

    // Before the output's first own commit no head is another writer's,
    // so the commits of a writer it took over pass. From it on, a head past
    // the guard is, and from the first successful own commit on, a head
    // behind it too, such as a grain still in flight from a writer that
    // should be gone. A head from the last successful own commit up to the
    // guard is the output's own, the newer writes failed.
    #[test]
    fn a_head_past_the_guard_or_behind_the_last_own_commit_is_another_writers() {
        assert!(!moved_by_another(None, None, Ok(0)));
        assert!(!moved_by_another(None, None, Ok(u64::MAX - 1)));
        // The first own commit, of 7, failed.
        assert!(!moved_by_another(Some(7), None, Ok(3)));
        assert!(moved_by_another(Some(7), None, Ok(8)));
        // The commit of 5 succeeded, those of 6 and 7 failed.
        assert!(moved_by_another(Some(7), Some(5), Ok(4)));
        assert!(!moved_by_another(Some(7), Some(5), Ok(5)));
        assert!(!moved_by_another(Some(7), Some(5), Ok(6)));
        assert!(!moved_by_another(Some(7), Some(5), Ok(7)));
        assert!(moved_by_another(Some(7), Some(5), Ok(8)));
        assert!(!moved_by_another(Some(7), Some(7), Err(Failure::TooLate)));
    }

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
            suspect: 0,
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

    /// Withholds every tick, fenced by a clock step from `from` on.
    struct Stepped(u64);

    impl Fence for Stepped {
        fn decide(&mut self, _: &Held, _: u64) -> Option<bool> {
            Some(false)
        }

        fn clock_fenced(&self, earliest: u64) -> bool {
            earliest >= self.0
        }
    }

    // A tick the fence withholds while a clock step fences it is withheld
    // for the clock, the fate withheld(clock), degraded or not; a suspect
    // one stays suspect.
    #[test]
    fn a_tick_fenced_by_a_clock_step_is_withheld_for_the_clock() {
        let reason = |from: u64, outcome: Outcome, digest: u64| {
            let p = pending(outcome, T.due, digest);
            let fence: &mut dyn Fence = &mut Stepped(from);
            verdict(Profile::Replicated, 0, Some(fence), &p, T.earliest)
        };
        let withheld = |r| Some(Verdict::Withhold(r));
        assert_eq!(
            reason(T.earliest, Outcome::Write, 0),
            withheld(Reason::Clock)
        );
        assert_eq!(
            reason(T.earliest, Outcome::Write, 9),
            withheld(Reason::Clock)
        );
        assert_eq!(
            reason(T.earliest + 1, Outcome::Write, 0),
            withheld(Reason::Fence)
        );
        assert_eq!(
            reason(T.earliest + 1, Outcome::Write, 9),
            withheld(Reason::Degraded)
        );
        assert_eq!(
            reason(T.earliest, Outcome::Suspect("x"), 0),
            withheld(Reason::Suspect)
        );
    }

    // A forward step makes the ticks it jumps late: a replica's tick past
    // its bound that a step fences is withheld for the clock, and so is one
    // queued withheld late. One withheld for another reason keeps it.
    #[test]
    fn a_late_tick_a_clock_step_fences_is_withheld_for_the_clock() {
        let reason = |from: u64, queued: Option<Reason>| {
            let p = Pending {
                withheld: queued,
                ..pending(Outcome::Write, T.bound + 1, 9)
            };
            let fence: &mut dyn Fence = &mut Stepped(from);
            verdict(Profile::Replicated, 0, Some(fence), &p, T.withhold)
        };
        let withheld = |r| Some(Verdict::Withhold(r));
        assert_eq!(reason(T.earliest, None), withheld(Reason::Clock));
        let late = Some(Reason::Late);
        assert_eq!(reason(T.earliest, late), withheld(Reason::Clock));
        let fpenv = Some(Reason::Fpenv);
        assert_eq!(reason(T.earliest, fpenv), withheld(Reason::Fpenv));
        assert_eq!(reason(T.earliest + 1, None), withheld(Reason::Late));
    }

    /// Answers every tick committed, and fences by `steps`.
    struct Answered(Arc<ClockSteps>);

    impl Fence for Answered {
        fn decide(&mut self, _: &Held, _: u64) -> Option<bool> {
            Some(true)
        }

        fn clock_fenced(&self, earliest: u64) -> bool {
            self.0.fences(earliest)
        }
    }

    // A commit the decider answered before it took a step is not written
    // once the scheduler counted the step: the tick is withheld for the
    // clock until the release, and commits again once released before its
    // earliest commit.
    #[test]
    fn a_commit_answered_before_a_counted_step_is_withheld() {
        let steps = Arc::new(ClockSteps::new(6_000_000));
        let p = pending(Outcome::Write, T.due, 9);
        let decided = || {
            let fence: &mut dyn Fence = &mut Answered(steps.clone());
            verdict(Profile::Replicated, 0, Some(fence), &p, T.earliest)
        };
        let committed = Some(Verdict::Commit(Fate::Committed));
        assert_eq!(decided(), committed);
        steps.step(T.due);
        assert_eq!(decided(), Some(Verdict::Withhold(Reason::Clock)));
        steps.release(steps.count(), T.earliest);
        assert_eq!(decided(), committed);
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

    /// Takes the ticks handed over, as long as it has room.
    struct Asked(Vec<u64>, usize, Vec<u64>);

    impl Fence for Asked {
        fn halted(&mut self, held: &Held) {
            self.2.push(held.tick);
        }

        fn decide(&mut self, _: &Held, _: u64) -> Option<bool> {
            None
        }

        fn ask(&mut self, held: &Held) -> bool {
            let room = self.0.len() < self.1;
            if room {
                self.0.push(held.tick);
            }
            room
        }
    }

    // The fence is handed every pending tick past its earliest commit,
    // oldest first, but those it never decides: one computed past its
    // bound, and one the runtime withheld. Of one the reducer halted it is
    // told, once. A tick it did not take holds back every later one, so it
    // takes them in tick order.
    #[test]
    fn the_fence_is_handed_every_tick_it_decides_in_order() {
        let queued = |tick, done, withheld| Pending {
            tick,
            withheld,
            ..pending(Outcome::Write, done, 0)
        };
        let later = Times {
            earliest: T.earliest + 1,
            ..T
        };
        let mut queue = VecDeque::from([
            queued(1, T.due, None),
            queued(2, T.bound + 1, None),
            queued(3, T.due, Some(Reason::Halted)),
            queued(4, T.due, None),
            queued(5, T.due, None),
            Pending {
                times: later,
                ..queued(6, T.due, None)
            },
        ]);
        let handed = |room, queue: &VecDeque<Pending>, asked: &mut Option<u64>| {
            let mut fence = Asked(Vec::new(), room, Vec::new());
            ask(0, &mut fence, queue, asked, T.earliest);
            (fence.0, fence.2)
        };
        let none = Vec::<u64>::new;
        assert_eq!(handed(9, &queue, &mut None), (vec![1, 4, 5], vec![3]));
        // A tick the fence takes none of stays to be handed over next.
        let mut asked = None;
        assert_eq!(handed(1, &queue, &mut asked), (vec![1], vec![3]));
        assert_eq!(asked, Some(3));
        // Each tick is handed over once, and one past the last follows.
        assert_eq!(handed(9, &queue, &mut asked), (vec![4, 5], none()));
        queue.pop_front();
        queue[4].times = T;
        assert_eq!(handed(9, &queue, &mut asked), (vec![6], none()));
        assert_eq!(handed(9, &queue, &mut asked), (none(), none()));
    }

    // A suspect tick fails only this replica, so it never commits through,
    // whatever the fence answers.
    #[test]
    fn a_suspect_tick_never_commits_through() {
        let p = pending(Outcome::Suspect("device"), T.bound, 0);
        assert_eq!(
            replicated(Some(true), &p, T.earliest),
            Some(Verdict::Withhold(Reason::Suspect))
        );
    }

    /// An input without a reader, as before its flow first opens, in the
    /// state `state` gives for its fill, with the held slot `open` gives a
    /// flow's black or repeat, and the silence it gives for 4 samples.
    fn committed(
        format: Format,
        events: bool,
        fill: Fill,
        held: Vec<u8>,
        state: fn(Fill) -> InputState,
    ) -> Input<'static, 'static> {
        let spec = InputSpec {
            name: "in".into(),
            flow: "flow".into(),
            format,
            events,
            rate: Rate::new(50, 1).unwrap(),
            offset: 0,
            floor: None,
            fill,
            constant: if fill == Fill::Constant {
                vec![0xc5; 8]
            } else {
                vec![]
            },
            channels: 2,
            formats: vec![],
            frame: None,
        };
        let mut input = Input::new(spec, held);
        input.state = state(fill);
        input.silence.zeros = vec![0; 16];
        input.silence.bytes.set(16);
        input
    }

    // Each way an input fails its tick has an outcome of its own, and the
    // reason why its head fell short outranks the set's view of it: nothing
    // was there to refuse or to leave unread.
    #[test]
    fn a_tick_says_what_it_found_of_an_input() {
        use InputState::{Absent, Live, Unbooked};
        let down = InputState::Filled(Fill::Black);
        let (late, gone) = (Err(Failure::Late), Err(Failure::FlowInvalid));
        let cases = [
            ((true, Ok(()), false, Live, None), Found::Good),
            ((false, late, false, Live, None), Found::NoFlow),
            ((false, late, true, Absent, None), Found::NoFlow),
            ((true, late, true, Live, None), Found::Failed(Failure::Late)),
            (
                (true, gone, false, down, None),
                Found::Failed(Failure::FlowInvalid),
            ),
            ((true, Ok(()), true, Live, None), Found::Refused),
            ((true, Ok(()), false, Absent, None), Found::Refused),
            ((true, Ok(()), false, down, None), Found::Unread),
            ((true, Ok(()), false, Unbooked, None), Found::Unread),
        ];
        for ((open, arrived, apart, state, failed), want) in cases {
            assert_eq!(found(open, arrived, apart, state, failed), want);
        }
        for e in [
            Failure::HeadBackwards,
            Failure::TooLate,
            Failure::Stale { found: 3 },
            Failure::Invalid,
            Failure::Partial { valid: 1, total: 2 },
            Failure::Malformed { size: 7 },
            Failure::BadRange { start: 2, end: 2 },
            Failure::Mxl(mxl_sys::MXL_ERR_PERMISSION_DENIED),
        ] {
            assert_eq!(found(true, Ok(()), false, Live, Some(e)), Found::Failed(e));
        }
        // Without a reader the input itself says so once it is read.
        let input = committed(Format::Video, false, Fill::None, vec![], |_| Live);
        input.read();
        assert_eq!(input.found.get(), Found::NoFlow);
    }

    // An input the set took down or refused is not read: its fill is its
    // content, handed over as Ready, and the read does not fail, so it adds
    // nothing to the tick's digest, but for a repeat, whose grain it adds
    // (`a_repeat_is_in_the_digest_with_the_grain_it_holds`). Fill none has
    // no content and reads Missing, not degraded. Black on a replica that
    // never opened the flow cannot render its peers' picture: that read
    // fails and degrades.
    #[test]
    fn a_committed_state_hands_the_fill_as_content() {
        let video = |fill, held, state| committed(Format::Video, false, fill, held, state);
        let black = vec![0x10; 8];
        let states: [fn(Fill) -> InputState; 2] = [InputState::Filled, |_| InputState::Absent];
        for state in states {
            let input = video(Fill::Constant, vec![], state);
            assert_eq!(input.grain(), Read::Ready(&[0xc5; 8][..]));
            assert!(!input.failed());
            let opened = video(Fill::Black, black.clone(), state);
            assert_eq!(opened.grain(), Read::Ready(&black[..]));
            assert!(!opened.failed());
            let unopened = video(Fill::Black, vec![], state);
            assert_eq!(unopened.grain(), Read::Filled(&[][..]));
            assert!(unopened.failed());
            let first = video(Fill::Repeat, vec![0; 8], state);
            assert_eq!(first.grain(), Read::Ready(&[][..]));
            let mut repeat = video(Fill::Repeat, vec![0; 8], state);
            repeat.held.get_mut().fill(0x22);
            repeat.held_len.set(8);
            assert_eq!(repeat.grain(), Read::Ready(&[0x22; 8][..]));
            assert!(!repeat.failed());
            let empty = video(Fill::Empty, vec![], state);
            assert_eq!(empty.grain(), Read::Ready(&[][..]));
            assert!(!empty.failed());
            let none = video(Fill::None, vec![], state);
            assert_eq!(none.grain(), Read::Missing);
            assert!(!none.failed());

            let events = committed(Format::Data, true, Fill::Empty, vec![], state);
            assert!(matches!(events.events(), Read::Ready(e) if e.is_empty()));
            assert!(!events.failed());
            let events = committed(Format::Data, true, Fill::None, vec![], state);
            assert!(matches!(events.events(), Read::Missing));
            assert!(!events.failed());

            let silence = committed(Format::Audio, false, Fill::Silence, vec![], state);
            let Read::Ready(view) = silence.samples() else {
                panic!("silence is Ready");
            };
            assert_eq!(view.channels(), 2);
            assert_eq!(view.channel(1), [&[0; 16][..], &[][..]]);
            assert!(!silence.failed());
            let audio = committed(Format::Audio, false, Fill::None, vec![], state);
            assert!(matches!(audio.samples(), Read::Missing));
            assert!(!audio.failed());
        }
        // The same input left live fails its read: the fill is handed over
        // as Filled and the tick is degraded.
        let live = video(Fill::Constant, vec![], |_| InputState::Live);
        assert_eq!(live.grain(), Read::Filled(&[0xc5; 8][..]));
        assert!(live.failed());
    }

    // Once the set committed a flow, a read of a flow of another digest is
    // not the set's, nor is a repeat of one in any state, nor any read of a
    // flow this replica cannot judge, whatever its state, nor a black fill
    // with nothing to render. Each fails apart in the digest and hands an
    // empty grain for a repeat or black fill, so equal digests mean equal
    // fills. An own digest without a reader stands in for a reader of a
    // flow of that digest.
    #[test]
    fn a_read_that_is_not_the_sets_fails_apart() {
        let input = |fill, state: fn(Fill) -> InputState, own, flow| {
            let held = if fill == Fill::Empty {
                vec![]
            } else {
                vec![0; 8]
            };
            let mut input = committed(Format::Video, false, fill, held, state);
            input.held.get_mut().fill(0x22);
            input.own = own;
            input.flow = flow;
            input
        };
        let (live, absent) = (|_| InputState::Live, |_| InputState::Absent);
        let digest = |i: Input<'_, '_>| failed_digest(std::slice::from_ref(&i));
        let plain = digest(input(Fill::Empty, live, None, SetFlow::Open));
        assert_ne!(plain, 0);
        let foreign = input(Fill::Empty, live, Some(7), SetFlow::Digest(8));
        assert_eq!(foreign.grain(), Read::Filled(&[][..]));
        let apart = digest(foreign);
        assert_ne!(apart, plain);
        let black = input(Fill::Black, live, Some(7), SetFlow::Digest(8));
        assert_eq!(black.grain(), Read::Filled(&[][..]));
        assert_eq!(digest(black), apart);
        let repeat = input(Fill::Repeat, absent, Some(7), SetFlow::Digest(8));
        repeat.held_len.set(8);
        assert_eq!(repeat.grain(), Read::Filled(&[][..]));
        assert_eq!(digest(repeat), apart);
        let unjudged = input(Fill::Black, absent, Some(8), SetFlow::Unjudged);
        assert_eq!(unjudged.grain(), Read::Filled(&[][..]));
        assert_eq!(digest(unjudged), apart);
        let unrendered = committed(Format::Video, false, Fill::Black, vec![], live);
        assert_eq!(unrendered.grain(), Read::Filled(&[][..]));
        assert_eq!(digest(unrendered), apart);
        // Refused, its committed flow judged: not read, not failed.
        let refused = input(Fill::Black, absent, Some(7), SetFlow::Digest(8));
        assert_eq!(refused.grain(), Read::Ready(&[0x22; 8][..]));
        assert_eq!(digest(refused), 0);
    }

    // Replicas that repeat other grains hand `process` other pictures, so
    // their digests differ, whether the read failed or the set took the
    // input down: by the grain's index, by its flow, by the length
    // of a data grain one copied before its last slice, and where one holds
    // none. A repeat of one grain is one digest. A closed input and an audio
    // one, which repeats nothing, read alike everywhere and add none.
    #[test]
    fn a_repeat_is_in_the_digest_with_the_grain_it_holds() {
        let states: [fn(Fill) -> InputState; 3] = [
            |_| InputState::Live,
            InputState::Filled,
            |_| InputState::Absent,
        ];
        let digest = |format, state, flow: &str, held: Option<(u64, usize)>| {
            let mut input = committed(format, false, Fill::Repeat, vec![0x22; 8], state);
            input.spec.flow = flow.into();
            input.held_len.set(held.map_or(0, |(_, len)| len));
            input.held_index.set(held.map(|(index, _)| index));
            failed_digest(std::slice::from_ref(&input))
        };
        for state in states {
            let data = |flow, held| digest(Format::Data, state, flow, held);
            let all = [
                0,
                data("a", None),
                data("a", Some((9, 8))),
                data("a", Some((10, 8))),
                data("a", Some((10, 4))),
                data("b", Some((10, 8))),
            ];
            let distinct = std::collections::BTreeSet::from(all);
            assert_eq!(distinct.len(), all.len(), "{all:x?}");
            assert_eq!(data("a", Some((10, 8))), all[3]);
        }
        assert_eq!(digest(Format::Video, InputState::Filled, "", None), 0);
        assert_eq!(digest(Format::Audio, InputState::Filled, "a", None), 0);
    }

    // An activation routes the input to a flow that stops at once: one
    // replica read a grain of it, and one opened it too late and holds none.
    // The route drops the grain of the flow before, so the late one hands
    // over an empty grain and not that one, and their digests differ. An
    // activation that names no flow leaves every replica without a grain:
    // the closed input's fill adds nothing to the digest.
    #[test]
    fn a_route_drops_the_grain_a_repeat_holds() {
        let routed = |flow: Option<&str>, state, read: Option<u64>| {
            let live = |_| InputState::Live;
            let mut input = committed(Format::Video, false, Fill::Repeat, vec![0x22; 8], live);
            input.spec.flow = "a".into();
            input.held_len.set(8);
            input.held_index.set(Some(10));
            input.take_change(Change {
                from: 1,
                input: 0,
                state,
                flow: None,
                route: Some(Route {
                    at: 9,
                    flow: flow.map(Into::into),
                }),
            });
            if read.is_some() {
                input.held_len.set(8);
                input.held_index.set(read);
            }
            let len = match input.grain() {
                Read::Ready(g) | Read::Filled(g) => g.len(),
                Read::Missing => panic!("a repeat has a grain"),
            };
            (len, failed_digest(std::slice::from_ref(&input)))
        };
        let filled = InputState::Filled(Fill::Repeat);
        for state in [InputState::Live, filled] {
            let (len, late) = routed(Some("b"), state, None);
            assert_eq!(len, 0);
            let (len, read) = routed(Some("b"), state, Some(10));
            assert_eq!(len, 8);
            assert!(late != 0 && read != 0 && late != read);
        }
        assert_eq!(routed(None, filled, None), (0, 0));
    }

    // A replica without a reader under a committed flow, before its flow
    // opens or once the opener detached it, reads no other flow: its read
    // fails as its peers' failed reads do, with the committed flow's black,
    // and adds the plain failure to the digest, so it commits through with
    // them.
    #[test]
    fn a_read_without_a_reader_fails_as_its_peers_do() {
        let input = |flow| {
            let live = |_| InputState::Live;
            let mut input = committed(Format::Video, false, Fill::Black, vec![0x10; 8], live);
            input.flow = flow;
            input
        };
        let plain = failed_digest(std::slice::from_ref(&input(SetFlow::Open)));
        assert_ne!(plain, 0);
        let detached = input(SetFlow::Digest(8));
        assert_eq!(detached.grain(), Read::Filled(&[0x10; 8][..]));
        assert_eq!(failed_digest(std::slice::from_ref(&detached)), plain);
    }

    // Two activations in quick succession, the first to a flow only one
    // replica found: it opened that flow and the other only the next one.
    // The set committed neither, so both hand over the same empty grain
    // where the read fails, and not the black grain of the flow each opened.
    #[test]
    fn a_black_fill_renders_no_flow_only_this_replica_opened() {
        let after = |before: Option<u8>, after: Option<u8>| {
            let live = |_| InputState::Live;
            let mut input = committed(Format::Video, false, Fill::Black, vec![], live);
            if let Some(b) = before {
                input.take_slot(vec![b; 8]);
            }
            input.take_change(Change {
                from: 1,
                input: 0,
                state: InputState::Live,
                flow: None,
                route: Some(Route {
                    at: 9,
                    flow: Some("c".into()),
                }),
            });
            if let Some(b) = after {
                input.take_slot(vec![b; 16]);
            }
            assert_eq!(input.grain(), Read::Filled(&[][..]));
            failed_digest(std::slice::from_ref(&input))
        };
        assert_eq!(after(Some(0x10), None), after(None, Some(0x20)));
    }

    // Two replicas hand `process` one silence under one digest, whether
    // each opened a flow of the input, of whichever rate, or none, as one
    // that started while the input was closed. It has the samples of the
    // committed flow, and none before the set committed one, or where the
    // read fails apart.
    #[test]
    fn a_silence_has_the_length_of_the_committed_flow() {
        let hz = |n| Rate::new(n, 1).unwrap();
        let samples = |opened: Option<i64>, flow: Option<Flow>, state| {
            let mut input = committed(Format::Audio, false, Fill::Silence, vec![], |_| {
                InputState::Live
            });
            input.silence.zeros = vec![];
            input.spec.rate = opened.map_or(hz(50), hz);
            input.own = opened.map(|n| n as u64);
            input.take_change(Change {
                from: 1,
                input: 0,
                state,
                flow,
                route: None,
            });
            input.poll(&mfdk_time::Harness, hz(50), 100..101);
            let samples = match input.samples() {
                Read::Ready(v) | Read::Filled(v) => v.channel(1)[0].len() / SAMPLE_BYTES,
                Read::Missing => panic!("a silence has a view"),
            };
            (samples, failed_digest(std::slice::from_ref(&input)))
        };
        let judged = |n: i64| {
            Some(Flow::Judged {
                digest: n as u64,
                rate: Some(hz(n)),
                frame: None,
                fill: zeros((hz(50), 1), hz(n)),
            })
        };
        let (live, filled) = (InputState::Live, InputState::Filled(Fill::Silence));
        for opened in [None, Some(48_000), Some(96_000)] {
            assert_eq!(samples(opened, judged(48_000), filled), (960, 0));
            assert_eq!(samples(opened, None, filled), (0, 0));
            assert_eq!(samples(opened, None, live).0, 0);
            assert_eq!(samples(opened, Some(Flow::Unjudged), filled).0, 0);
        }
        let failed = samples(None, judged(48_000), live);
        assert_eq!(failed.0, 960);
        assert_eq!(samples(Some(48_000), judged(48_000), live), failed);
        let apart = samples(Some(96_000), judged(48_000), live);
        assert_eq!(apart.0, 0);
        assert_ne!(apart.1, failed.1);
        assert_eq!(samples(None, Some(Flow::Unjudged), live), apart);
    }

    // A repeat fill's held grain is a grain of the flow the input read.
    // Once the opener detached that flow, the peers hold the set's flow's
    // grain, so the detach forgets the held one: the read fails as theirs
    // do, with an empty grain, also on every tick after. A black or a
    // constant fill keeps what it holds.
    #[test]
    fn a_detach_forgets_the_held_repeat_grain() {
        let live = |_| InputState::Live;
        let mut repeat = committed(Format::Video, false, Fill::Repeat, vec![0x22; 8], live);
        repeat.flow = SetFlow::Digest(8);
        repeat.own = Some(8);
        repeat.held_len.set(8);
        repeat.held_index.set(Some(3));
        repeat.last_good.set(Some(3));
        assert_eq!(repeat.grain(), Read::Filled(&[0x22; 8][..]));
        assert!(repeat.detach().is_none());
        for _ in 0..2 {
            assert_eq!(repeat.grain(), Read::Filled(&[][..]));
            repeat.clear();
        }
        assert_eq!(
            (repeat.held_index.get(), repeat.last_good.get()),
            (None, None)
        );
        let mut black = committed(Format::Video, false, Fill::Black, vec![0x10; 8], live);
        black.detach();
        assert_eq!(black.grain(), Read::Filled(&[0x10; 8][..]));
        let mut constant = committed(Format::Video, false, Fill::Constant, vec![], live);
        constant.detach();
        assert_eq!(constant.grain(), Read::Filled(&[0xc5; 8][..]));
    }

    // The tick thread takes each input's change without allocating or
    // freeing. A committed black replaces a black fill's held slot; the
    // slot it replaces, and the grain of a change for an input the lane
    // does not have, go back to the opener, or are leaked and counted when
    // that ring is full.
    #[test]
    fn taking_input_changes_frees_nothing() {
        let live = |_| InputState::Live;
        let mut inputs = [
            committed(Format::Video, false, Fill::Black, vec![0x10; 8], live),
            committed(Format::Video, false, Fill::Empty, vec![], live),
        ];
        let (mut feeder, mut taker) = crate::params::feed::<()>();
        let judged = |fill| {
            Some(Flow::Judged {
                digest: 5,
                rate: None,
                frame: None,
                fill,
            })
        };
        for (from, input, flow) in [
            (1, 0, judged(vec![0x20; 16])),
            (1, 1, judged(vec![])),
            (1, 2, judged(vec![0x30; 32])),
            (2, 1, Some(Flow::Unjudged)),
            (2, 2, judged(vec![0x40; 64])),
        ] {
            let change = crate::params::Change {
                from,
                input,
                state: InputState::Absent,
                flow,
                route: None,
            };
            assert!(feeder.change(change).is_ok());
        }
        feeder.cover(3);
        let (spent, mut back) = ring(2);
        let leaked = Arc::new(AtomicU64::new(0));
        let mut links = Links {
            requests: ring(1).0,
            answers: ring(1).1,
            aheads: ring(1).1,
            spent,
            leaked: leaked.clone(),
        };
        let ((), n) = crate::gate::rt(|| {
            for k in 0..3 {
                take_changes(&mut taker, &mut inputs, &mut links, k);
            }
        });
        assert_eq!(n, 0);
        assert_eq!(inputs[0].held(), &[0x20; 16]);
        assert!(inputs[0].flow == SetFlow::Digest(5));
        assert!(inputs[1].flow == SetFlow::Unjudged);
        assert!(inputs.iter().all(|i| i.state == InputState::Absent));
        let back: Vec<usize> = std::iter::from_fn(|| back.pop())
            .map(|spent| match spent {
                Spent::Slot(slot) => slot.len(),
                _ => panic!("only grains were handed back"),
            })
            .collect();
        assert_eq!(back, [8, 32]);
        assert_eq!(leaked.load(Ordering::Relaxed), 1);
    }

    // An input reads its route's flow id from the route's tick on, not
    // before, and a route without a flow closes it. The tick thread frees
    // no flow id: the one replaced goes back, and so does the one routed to
    // an input the lane does not have.
    #[test]
    fn a_route_replaces_the_flow_at_its_tick_and_frees_nothing() {
        let live = |_| InputState::Live;
        let mut inputs = [committed(
            Format::Video,
            false,
            Fill::Repeat,
            vec![7; 8],
            live,
        )];
        inputs[0].spec.flow = "a".into();
        let (mut feeder, mut taker) = crate::params::feed::<()>();
        for (from, input, at, flow) in [
            (2, 0, 100, Some("b".to_owned())),
            (2, 1, 100, Some("c".to_owned())),
            (4, 0, 200, None),
        ] {
            let change = crate::params::Change {
                from,
                input,
                state: InputState::Live,
                flow: None,
                route: Some(Route { at, flow }),
            };
            assert!(feeder.change(change).is_ok());
        }
        feeder.cover(5);
        let (spent, mut back) = ring(4);
        let leaked = Arc::new(AtomicU64::new(0));
        let mut links = Links {
            requests: ring(1).0,
            answers: ring(1).1,
            aheads: ring(1).1,
            spent,
            leaked: leaked.clone(),
        };
        for (k, flow, at) in [(1, "a", 0), (2, "b", 100), (3, "b", 100), (4, "", 200)] {
            let ((), n) = crate::gate::rt(|| {
                take_changes(&mut taker, &mut inputs, &mut links, k);
            });
            assert_eq!(n, 0);
            assert_eq!((inputs[0].spec.flow.as_str(), inputs[0].at), (flow, at));
        }
        // The repeat holds no grain of the flow left.
        assert!(inputs[0].held().is_empty());
        let back: Vec<String> = std::iter::from_fn(|| back.pop())
            .map(|spent| match spent {
                Spent::Flow(flow) => flow,
                _ => panic!("only flow ids were handed back"),
            })
            .collect();
        assert_eq!(back, ["a", "c", "b"]);
        assert_eq!(leaked.load(Ordering::Relaxed), 0);
    }
}
