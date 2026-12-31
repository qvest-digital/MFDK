//! The tick interface: what a function's `process` reads and returns for
//! one tick of its clock domain.
//!
//! A host builds a [`Tick`] over its own inputs and outputs, through the
//! [`Inputs`] and [`Outputs`] traits, and calls the function's entry
//! point with it. A video or data port is a grain: an input's view is the
//! grain's bytes, an output's the bytes it commits. An audio port is a
//! block of samples per channel, and an event port the events of the
//! tick's envelope.
//!
//! ```
//! use mfdk_describe::describe::{Data, In, Out};
//! use mfdk_describe::envelope::{Envelope, EnvelopeWriter};
//! use mfdk_describe::tick::{InputState, Inputs, Outputs, Read, Samples, SamplesMut, Source, Tick};
//!
//! const SRC: In<Data> = In::new("src");
//! const DST: Out<Data> = Out::new("dst");
//!
//! struct Ins;
//! impl Inputs for Ins {
//!     fn grain(&self, _: &str) -> Read<&[u8]> {
//!         Read::Ready(b"in")
//!     }
//!     fn state(&self, _: &str) -> InputState {
//!         InputState::Live
//!     }
//!     fn source(&self, _: &str) -> Option<Source<'_>> {
//!         Some(Source { flow: "a-flow", offset: 2 })
//!     }
//!     fn samples(&self, _: &str) -> Read<&dyn Samples> {
//!         Read::Missing
//!     }
//!     fn events(&self, _: &str) -> Read<Envelope<'_>> {
//!         Read::Missing
//!     }
//! }
//! struct Outs([u8; 2]);
//! impl Outputs for Outs {
//!     fn grain(&mut self, _: &str) -> &mut [u8] {
//!         &mut self.0
//!     }
//!     fn samples(&mut self, _: &str) -> &mut dyn SamplesMut {
//!         unimplemented!("no audio output")
//!     }
//!     fn events(&mut self, _: &str) -> EnvelopeWriter<'_> {
//!         unimplemented!("no event output")
//!     }
//!     fn grains<'s>(&'s mut self, ports: &[&str], out: &mut [&'s mut [u8]]) {
//!         if let Some(first) = out.first_mut().filter(|_| ports == ["dst"]) {
//!             *first = &mut self.0;
//!         }
//!     }
//! }
//!
//! let mut outs = Outs([0; 2]);
//! let mut t = Tick::new(7..8, 140_000_000, &Ins, &mut outs);
//! let (ins, mut outs) = t.split();
//! assert_eq!(ins.input_state(SRC), InputState::Live);
//! assert_eq!(ins.source(SRC).map(|s| s.offset), Some(2));
//! if let Read::Ready(bytes) = ins.get(SRC) {
//!     outs.get_mut(DST).copy_from_slice(bytes);
//! }
//! assert_eq!(&outs.get_mut(DST)[..], b"in");
//! ```

use std::marker::PhantomData;
use std::ops::Range;

use crate::describe::{
    Audio, Data, Event, FamilyRef, Fill, In, InFamily, Kind as PortKind, Member, MetricKind, Out,
    OutFamily, PortRef, Video,
};
use crate::envelope::{Envelope, EnvelopeWriter};
use crate::family::Families;
use crate::telemetry::{Telemetry, TelemetryType, Topic};

/// How the read of one input settled for the tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Read<V> {
    /// The content at the input's index.
    Ready(V),
    /// The read failed; the view is the input's declared fill and the
    /// tick is degraded. Why it failed is not the step's to see.
    Filled(V),
    /// No view: the read failed and the input declares no fill, which
    /// degrades the tick, or the set took the input down or refused its
    /// flow ([`InputState`]) and it declares no fill.
    Missing,
}

/// An input's state for a tick: the set's decision in force at the tick's
/// index, alike on every replica, so content may depend on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputState {
    /// The input is read at the tick's index.
    Live,
    /// The set took the input down. It is not read: its declared fill is
    /// its content, read as [`Read::Ready`], or [`Read::Missing`] for fill
    /// none, and the tick is not degraded. Two fills degrade it: a black
    /// one before the set commits a flow for the input, whose read fails,
    /// and a repeat, since the replicas can hold other grains.
    Filled(Fill),
    /// The set refused the input's flow: the input reads as under
    /// [`InputState::Filled`].
    Absent,
    /// The instance has no such member: every read is [`Read::Missing`]
    /// and the tick is not degraded.
    Unbooked,
}

/// Where an input's content comes from: its flow id and content offset,
/// in input indices. Never which member flow or node served the bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Source<'a> {
    pub flow: &'a str,
    pub offset: u64,
}

/// What `process` returns for the outputs of its domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Valid content.
    Write,
    /// Invalid by the function's own rule, alike on every replica.
    Invalid,
    /// A failure only this replica sees, such as a device error: the tick
    /// is degraded and never committed through.
    Suspect(&'static str),
}

/// The samples of one input's block: per channel, 32-bit float samples
/// as bytes, in two fragments, the second empty unless the block wraps
/// around the flow's ring.
pub trait Samples {
    fn channels(&self) -> usize;
    /// Panics past [`Samples::channels`].
    fn channel(&self, channel: usize) -> [&[u8]; 2];
}

/// The samples of one output's block, as [`Samples`], to write.
pub trait SamplesMut {
    fn channels(&self) -> usize;
    /// Panics past [`SamplesMut::channels`].
    fn channel(&mut self, channel: usize) -> [&mut [u8]; 2];
}

/// The width and height of a video flow in pixels, as its definition states
/// them. A grain of an interlaced flow holds one field, half the lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
}

/// The inputs a host gives a tick, by port name.
pub trait Inputs {
    /// The grain of a video or data input.
    fn grain(&self, port: &str) -> Read<&[u8]>;
    /// The block of an audio input for the tick's range.
    fn samples(&self, port: &str) -> Read<&dyn Samples>;
    /// The envelope of an event input's grain.
    fn events(&self, port: &str) -> Read<Envelope<'_>>;
    /// The input's state for the tick; [`InputState::Live`] for a port the
    /// host does not know.
    fn state(&self, port: &str) -> InputState;
    /// The input's source; `None` for a port the host reads from no flow.
    fn source(&self, port: &str) -> Option<Source<'_>>;
    /// The frame of a video input's flow; `None` where the host knows none.
    fn frame(&self, _port: &str) -> Option<Frame> {
        None
    }
}

/// The outputs a host gives a tick, by port name. Each is the member
/// grain or block in place, a staging buffer, or a scratch slot when the
/// host already withholds the tick.
pub trait Outputs {
    /// The bytes of a video or data output's grain: zeroed for data, for
    /// video what an earlier tick left there.
    fn grain(&mut self, port: &str) -> &mut [u8];
    /// The block of an audio output.
    fn samples(&mut self, port: &str) -> &mut dyn SamplesMut;
    /// An envelope started in an event output's zeroed grain, with the
    /// output's declared capacity and event length. Starting it again in
    /// the same tick empties it.
    fn events(&mut self, port: &str) -> EnvelopeWriter<'_>;
    /// The grains of the outputs `ports`, each as [`Outputs::grain`] gives
    /// it, all lent at once: into `out`, in the order of `ports`. A port
    /// the host does not know keeps the slice `out` holds.
    fn grains<'s>(&'s mut self, ports: &[&str], out: &mut [&'s mut [u8]]);
    /// The frame of a video output's flow; `None` where the host knows none.
    fn frame(&self, _port: &str) -> Option<Frame> {
        None
    }
}

/// Port kinds whose ticks are whole grains.
pub trait Grains {}
impl Grains for Video {}
impl Grains for Data {}

/// An output whose ticks are whole grains: a video or data port.
pub trait GrainPort: PortRef {}
impl<K: Grains> GrainPort for Out<K> where Out<K>: PortRef {}

/// Where a tick's metric writes, telemetry and log records go: the host's, which
/// takes each without allocating, locking or formatting. A name the
/// function did not declare is dropped.
pub trait Records {
    fn add(&self, metric: &str, n: u64);
    fn set(&self, metric: &str, v: f64);
    fn observe(&self, metric: &str, v: u64);
    /// A record of log event `event` at the tick whose first index is
    /// `index`, with up to five integer fields.
    fn log(&self, event: &str, index: u64, fields: &[u64]);
    /// The value of telemetry topic `topic` at the tick that starts at TAI
    /// `time`: of type `ty`, its words given by `word`.
    fn publish(&self, topic: &str, time: u64, ty: &TelemetryType, word: &dyn Fn(usize) -> u64);
}

/// The records of a host that keeps none.
struct NoRecords;

impl Records for NoRecords {
    fn add(&self, _: &str, _: u64) {}
    fn set(&self, _: &str, _: f64) {}
    fn observe(&self, _: &str, _: u64) {}
    fn log(&self, _: &str, _: u64, _: &[u64]) {}
    fn publish(&self, _: &str, _: u64, _: &TelemetryType, _: &dyn Fn(usize) -> u64) {}
}

/// A count that only rises.
pub enum Counter {}
/// A value that goes up and down.
pub enum Gauge {}
/// A distribution of integer values.
pub enum Histogram {}

/// A metric kind's type.
pub trait Kind {
    const KIND: MetricKind;
}

impl Kind for Counter {
    const KIND: MetricKind = MetricKind::Counter;
}
impl Kind for Gauge {
    const KIND: MetricKind = MetricKind::Gauge;
}
impl Kind for Histogram {
    const KIND: MetricKind = MetricKind::Histogram;
}

/// A metric the function declares in `describe` and writes from
/// `process`, typed by its kind.
///
/// ```
/// use mfdk_describe::tick::{Counter, Metric};
///
/// const FRAMES: Metric<Counter> = Metric::new("frames_total");
/// assert_eq!((FRAMES.name(), FRAMES.kind()), ("frames_total", mfdk_describe::describe::MetricKind::Counter));
/// ```
pub struct Metric<K> {
    name: &'static str,
    kind: PhantomData<K>,
}

impl<K> Clone for Metric<K> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<K> Copy for Metric<K> {}

impl<K: Kind> Metric<K> {
    pub const fn new(name: &'static str) -> Self {
        Metric {
            name,
            kind: PhantomData,
        }
    }

    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// What `Describe::metric` declares it as.
    pub const fn kind(&self) -> MetricKind {
        K::KIND
    }
}

/// A log event the function declares in `describe` and records from
/// `process`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogEvent(&'static str);

impl LogEvent {
    pub const fn new(name: &'static str) -> Self {
        LogEvent(name)
    }

    pub const fn name(&self) -> &'static str {
        self.0
    }
}

/// A write to one metric within a tick.
pub struct Write<'t, K> {
    records: &'t dyn Records,
    name: &'static str,
    kind: PhantomData<K>,
}

impl Write<'_, Counter> {
    pub fn inc(&self) {
        self.add(1);
    }

    pub fn add(&self, n: u64) {
        self.records.add(self.name, n);
    }
}

impl Write<'_, Gauge> {
    pub fn set(&self, v: f64) {
        self.records.set(self.name, v);
    }
}

impl Write<'_, Histogram> {
    pub fn observe(&self, v: u64) {
        self.records.observe(self.name, v);
    }
}

/// The write of one telemetry topic within a tick.
pub struct Publish<'t, T> {
    records: &'t dyn Records,
    time: u64,
    topic: Topic<T>,
}

impl<T: Telemetry> Publish<'_, T> {
    /// Publishes `value` as the topic's at the tick's start. Of several in
    /// one tick, a stream sends the last at most.
    pub fn publish(&self, value: &T) {
        let word = |i| value.word(i);
        self.records
            .publish(self.topic.name(), self.time, &T::TYPE, &word);
    }
}

/// An input a tick reads: a literal port, or a family member.
pub trait InputRef<K> {
    /// The port's name in the instance whose families are `members`;
    /// `None` for a member the instance does not have.
    fn name<'t>(&self, members: &'t Families) -> Option<&'t str>;
}

impl<K: PortKind> InputRef<K> for In<K> {
    fn name<'t>(&self, _: &'t Families) -> Option<&'t str> {
        Some(self.port().0)
    }
}

impl<K: PortKind> InputRef<K> for Member<InFamily<K>> {
    fn name<'t>(&self, members: &'t Families) -> Option<&'t str> {
        Member::name(self, members)
    }
}

/// An output a tick writes: a literal port, or a family member.
pub trait OutputRef<K> {
    /// The port's name in the instance whose families are `members`;
    /// `None` for a member the instance does not have.
    fn name<'t>(&self, members: &'t Families) -> Option<&'t str>;
}

impl<K: PortKind> OutputRef<K> for Out<K> {
    fn name<'t>(&self, _: &'t Families) -> Option<&'t str> {
        Some(self.port().0)
    }
}

impl<K: PortKind> OutputRef<K> for Member<OutFamily<K>> {
    fn name<'t>(&self, members: &'t Families) -> Option<&'t str> {
        Member::name(self, members)
    }
}

/// An instance without families.
static NO_MEMBERS: Families = Families {
    inputs: std::collections::BTreeMap::new(),
    outputs: std::collections::BTreeMap::new(),
};

/// One tick of a clock domain.
pub struct Tick<'a> {
    range: Range<u64>,
    time: u64,
    inputs: &'a dyn Inputs,
    outputs: &'a mut dyn Outputs,
    records: &'a dyn Records,
    members: &'a Families,
}

impl<'a> Tick<'a> {
    /// Tick over the indices `range` of its domain's rate, whose first
    /// index is at TAI `time`.
    pub fn new(
        range: Range<u64>,
        time: u64,
        inputs: &'a dyn Inputs,
        outputs: &'a mut dyn Outputs,
    ) -> Self {
        Tick {
            range,
            time,
            inputs,
            outputs,
            records: &NoRecords,
            members: &NO_MEMBERS,
        }
    }

    /// The tick with the instance's family members, each family's in the
    /// byte-wise order of their names, which [`Member`] handles count.
    pub fn with_members(mut self, members: &'a Families) -> Self {
        self.members = members;
        self
    }

    /// The tick with its metric writes, telemetry and log records going to
    /// `records`; without, they are dropped.
    pub fn with_records(self, records: &'a dyn Records) -> Self {
        Tick { records, ..self }
    }

    /// A write to the declared metric `m`.
    ///
    /// ```
    /// use mfdk_describe::tick::{Counter, Histogram, LogEvent, Metric, Tick};
    ///
    /// const FRAMES: Metric<Counter> = Metric::new("frames_total");
    /// const LOAD: Metric<Histogram> = Metric::new("load_us");
    /// const WRAPPED: LogEvent = LogEvent::new("wrapped");
    ///
    /// fn process(t: &mut Tick<'_>) {
    ///     t.metric(FRAMES).inc();
    ///     t.metric(LOAD).observe(120);
    ///     t.log(WRAPPED, &[1]);
    /// }
    /// ```
    pub fn metric<K>(&self, m: Metric<K>) -> Write<'_, K> {
        Write {
            records: self.records,
            name: m.name,
            kind: PhantomData,
        }
    }

    /// The write of the declared telemetry topic `topic`, as
    /// [`telemetry`](crate::telemetry) shows. It neither allocates nor
    /// waits.
    pub fn telemetry<T: Telemetry>(&self, topic: Topic<T>) -> Publish<'_, T> {
        Publish {
            records: self.records,
            time: self.time,
            topic,
        }
    }

    /// A record of the declared log event `e` with up to five integer
    /// fields, named in the declaration's order; those past five are
    /// dropped. The host formats it off the tick's thread, with the tick's
    /// index.
    pub fn log(&self, e: LogEvent, fields: &[u64]) {
        self.records.log(e.0, self.range.start, fields);
    }

    /// The first index of the tick's range.
    pub fn index(&self) -> u64 {
        self.range.start
    }

    /// The indices the tick covers: one grain, or a block of samples.
    pub fn range(&self) -> Range<u64> {
        self.range.clone()
    }

    /// The TAI nanoseconds of the tick's first index.
    pub fn time(&self) -> u64 {
        self.time
    }

    /// The inputs, shared, and the outputs, to write.
    pub fn split(&mut self) -> (Ins<'_>, Outs<'_>) {
        (
            Ins(self.inputs, self.members),
            Outs(&mut *self.outputs, self.members),
        )
    }
}

/// A tick's inputs.
pub struct Ins<'t>(&'t dyn Inputs, &'t Families);

impl<'t> Ins<'t> {
    pub fn get<K: Grains>(&self, port: impl InputRef<K>) -> Read<&'t [u8]> {
        port.name(self.1)
            .map_or(Read::Missing, |name| self.0.grain(name))
    }

    pub fn samples(&self, port: impl InputRef<Audio>) -> Read<&'t dyn Samples> {
        port.name(self.1)
            .map_or(Read::Missing, |name| self.0.samples(name))
    }

    pub fn events(&self, port: impl InputRef<Event>) -> Read<Envelope<'t>> {
        port.name(self.1)
            .map_or(Read::Missing, |name| self.0.events(name))
    }

    /// The input's state for the tick.
    pub fn input_state<K>(&self, port: impl InputRef<K>) -> InputState {
        port.name(self.1)
            .map_or(InputState::Unbooked, |name| self.0.state(name))
    }

    /// The flow and content offset the input reads.
    pub fn source<K>(&self, port: impl InputRef<K>) -> Option<Source<'t>> {
        self.0.source(port.name(self.1)?)
    }

    /// The frame of the flow committed for a video input, also a refused
    /// one; `None` before one is committed and for a member the instance
    /// does not have. A fill can be empty or of another size, and is
    /// [`Read::Ready`] for an input that is down or refused: check the
    /// grain's length, however it is read, before indexing by the frame.
    pub fn frame(&self, port: impl InputRef<Video>) -> Option<Frame> {
        self.0.frame(port.name(self.1)?)
    }

    /// The members the instance gives `family`.
    pub fn len<K: PortKind>(&self, family: InFamily<K>) -> usize {
        family.members(self.1).map_or(0, Vec::len)
    }
}

/// A tick's outputs.
pub struct Outs<'t>(&'t mut dyn Outputs, &'t Families);

impl Outs<'_> {
    /// The grain of a video or data output; empty for a member the
    /// instance does not have, as [`Member`] lists.
    /// A data grain is zeroed. A video grain holds what an earlier tick
    /// left there, which differs between replicas: write every byte of it.
    pub fn get_mut<K: Grains>(&mut self, port: impl OutputRef<K>) -> &mut [u8] {
        match port.name(self.1) {
            Some(name) => self.0.grain(name),
            None => &mut [],
        }
    }

    /// The frame of a video output's flow; `None` for a member the
    /// instance does not have.
    pub fn frame(&self, port: impl OutputRef<Video>) -> Option<Frame> {
        self.0.frame(port.name(self.1)?)
    }

    /// The grains of several video or data outputs at once, in the order
    /// of `ports`, each as [`Outs::get_mut`] gives it. Panics when `ports`
    /// names an output twice.
    ///
    /// ```
    /// # use mfdk_describe::describe::{Data, Out, Video};
    /// # use mfdk_describe::tick::Outs;
    /// const PICTURE: Out<Video> = Out::new("picture");
    /// const ANC: Out<Data> = Out::new("anc");
    /// fn write(outs: &mut Outs<'_>) {
    ///     let [picture, anc] = outs.get_disjoint_mut([&PICTURE, &ANC]);
    ///     picture.fill(0x10);
    ///     anc.fill(0);
    /// }
    /// ```
    pub fn get_disjoint_mut<const N: usize>(
        &mut self,
        ports: [&dyn GrainPort; N],
    ) -> [&mut [u8]; N] {
        let names = ports.map(|p| p.port().0);
        for (i, name) in names.iter().enumerate() {
            assert!(!names[..i].contains(name), "output {name} is named twice");
        }
        let mut out = std::array::from_fn(|_| <&mut [u8]>::default());
        self.0.grains(&names, &mut out);
        out
    }

    /// The block of an audio output; one without channels for a member
    /// the instance does not have, as [`Member`] lists.
    pub fn samples(&mut self, port: impl OutputRef<Audio>) -> &mut dyn SamplesMut {
        match port.name(self.1) {
            Some(name) => self.0.samples(name),
            // Zero-sized, so the box allocates nothing.
            None => Box::leak(Box::new(NoSamples)),
        }
    }

    /// The envelope of an event output; one that refuses every event as
    /// full for a member the instance does not have, as [`Member`] lists.
    pub fn events(&mut self, port: impl OutputRef<Event>) -> EnvelopeWriter<'_> {
        match port.name(self.1) {
            Some(name) => self.0.events(name),
            None => EnvelopeWriter::none(),
        }
    }

    /// The members the instance gives `family`.
    pub fn len<K: PortKind>(&self, family: OutFamily<K>) -> usize {
        family.members(self.1).map_or(0, Vec::len)
    }
}

/// The block of an audio output the instance does not have.
struct NoSamples;

impl SamplesMut for NoSamples {
    fn channels(&self) -> usize {
        0
    }

    fn channel(&mut self, channel: usize) -> [&mut [u8]; 2] {
        panic!("channel {channel} of none")
    }
}

/// The entry points `#[mfdk::function]` emits in the function's crate,
/// through which a host reaches the one compiled `process`.
#[doc(hidden)]
pub trait Entry: crate::describe::Component {
    fn mfdk_process(&mut self, t: &mut Tick<'_>, p: &Self::Params) -> Outcome;

    /// The signal state as a [`Snapshot`](crate::signal::Snapshot), when
    /// the function's type derives it: a class-3 donor copies it, and a
    /// joiner restores the core over it.
    fn mfdk_signal(&mut self) -> Option<&mut dyn crate::signal::Snapshot> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::EnvelopeError;

    const A: In<Video> = In::new("a");
    const B: In<Video> = In::new("b");
    const X: Out<Data> = Out::new("x");

    const MIC: In<Audio> = In::new("mic");
    const TALLY: In<Event> = In::new("tally");
    const MIX: Out<Audio> = Out::new("mix");
    const CUES: Out<Event> = Out::new("cues");

    /// One channel of two samples, wrapped after the first.
    struct Wrapped([u8; 8]);
    impl Samples for Wrapped {
        fn channels(&self) -> usize {
            1
        }
        fn channel(&self, _: usize) -> [&[u8]; 2] {
            [&self.0[..4], &self.0[4..]]
        }
    }
    struct Block([u8; 8]);
    impl SamplesMut for Block {
        fn channels(&self) -> usize {
            1
        }
        fn channel(&mut self, _: usize) -> [&mut [u8]; 2] {
            let (a, b) = self.0.split_at_mut(4);
            [a, b]
        }
    }

    struct Two {
        mic: Wrapped,
        tally: [u8; 16],
    }
    impl Inputs for Two {
        fn grain(&self, port: &str) -> Read<&[u8]> {
            match port {
                "a" => Read::Ready(b"a"),
                _ => Read::Filled(b"fill"),
            }
        }
        fn samples(&self, port: &str) -> Read<&dyn Samples> {
            assert_eq!(port, "mic");
            Read::Ready(&self.mic)
        }
        fn events(&self, port: &str) -> Read<Envelope<'_>> {
            assert_eq!(port, "tally");
            Read::Filled(Envelope::read(&self.tally).unwrap())
        }
        fn state(&self, port: &str) -> InputState {
            match port {
                "b" => InputState::Filled(Fill::Black),
                _ => InputState::Live,
            }
        }
        fn source(&self, port: &str) -> Option<Source<'_>> {
            (port == "a").then_some(Source {
                flow: "flow-a",
                offset: 3,
            })
        }
    }
    struct One(Vec<String>, [u8; 4], Block, [u8; 16]);
    impl Default for One {
        fn default() -> Self {
            One(Vec::new(), [0; 4], Block([0; 8]), [0; 16])
        }
    }
    impl Outputs for One {
        fn grain(&mut self, port: &str) -> &mut [u8] {
            self.0.push(port.into());
            &mut self.1
        }
        fn samples(&mut self, port: &str) -> &mut dyn SamplesMut {
            self.0.push(port.into());
            &mut self.2
        }
        fn events(&mut self, port: &str) -> EnvelopeWriter<'_> {
            self.0.push(port.into());
            EnvelopeWriter::start(&mut self.3, 1, 4)
        }
        fn grains<'s>(&'s mut self, ports: &[&str], out: &mut [&'s mut [u8]]) {
            self.0.extend(ports.iter().map(|p| p.to_string()));
            let (a, b) = self.1.split_at_mut(2);
            for (slot, grain) in out.iter_mut().zip([a, b]) {
                *slot = grain;
            }
        }
    }

    fn two() -> Two {
        let mut tally = [0; 16];
        EnvelopeWriter::start(&mut tally, 1, 4)
            .push(b"cam")
            .unwrap();
        Two {
            mic: Wrapped(*b"abcdefgh"),
            tally,
        }
    }

    #[test]
    fn a_tick_routes_each_port_to_the_host_by_name() {
        let mut outs = One::default();
        let two = two();
        let mut t = Tick::new(48..96, 9, &two, &mut outs);
        assert_eq!((t.index(), t.range(), t.time()), (48, 48..96, 9));
        let (ins, mut o) = t.split();
        assert_eq!(ins.get(A), Read::Ready(&b"a"[..]));
        assert_eq!(ins.get(B), Read::Filled(&b"fill"[..]));
        assert_eq!(ins.input_state(A), InputState::Live);
        assert_eq!(ins.input_state(B), InputState::Filled(Fill::Black));
        let source = Source {
            flow: "flow-a",
            offset: 3,
        };
        assert_eq!((ins.source(A), ins.source(B)), (Some(source), None));
        o.get_mut(X)[0] = 1;
        assert_eq!((outs.0, outs.1), (vec!["x".to_string()], [1, 0, 0, 0]));
    }

    // Member n of a family is the port of the n-th name the instance gives
    // it; a member past the last reads `Missing` in state `Unbooked` and
    // writes nowhere, and the host is never asked for it.
    #[test]
    fn a_family_member_routes_to_the_host_by_its_configured_name() {
        const INS: InFamily<Video> = InFamily::new("ins", "^[a-z]$");
        const OUTS: OutFamily<Data> = OutFamily::new("outs", "^[a-z]$");
        const NONE: InFamily<Video> = InFamily::new("none", "^n$");
        let names = |n: &[&str]| n.iter().map(|n| n.to_string()).collect();
        let members = Families {
            inputs: [("ins".to_string(), names(&["a", "b"]))].into(),
            outputs: [("outs".to_string(), names(&["x", "y"]))].into(),
        };
        let mut outs = One::default();
        let two = two();
        let mut t = Tick::new(0..1, 0, &two, &mut outs).with_members(&members);
        let (ins, mut o) = t.split();
        assert_eq!((ins.len(INS), ins.len(NONE), o.len(OUTS)), (2, 0, 2));
        assert_eq!(ins.get(INS.at(0)), Read::Ready(&b"a"[..]));
        assert_eq!(ins.get(INS.at(1)), Read::Filled(&b"fill"[..]));
        assert_eq!(ins.get(INS.at(2)), Read::Missing);
        assert_eq!(ins.input_state(INS.at(1)), InputState::Filled(Fill::Black));
        assert_eq!(ins.input_state(INS.at(2)), InputState::Unbooked);
        assert_eq!(ins.source(INS.at(0)).map(|s| s.flow), Some("flow-a"));
        assert_eq!(ins.source(INS.at(2)), None);
        o.get_mut(OUTS.at(1))[0] = 1;
        assert!(o.get_mut(OUTS.at(2)).is_empty());
        assert_eq!((outs.0, outs.1), (vec!["y".to_string()], [1, 0, 0, 0]));
    }

    // Audio and event outputs past a family's length give a block without
    // channels and a writer that takes no event, so a function that writes
    // past them goes on without panicking, and the host is never asked.
    #[test]
    fn audio_and_event_members_past_the_last_write_nowhere() {
        const SPEAKERS: OutFamily<Audio> = OutFamily::new("speakers", "^s$");
        const TALLIES: OutFamily<Event> = OutFamily::new("tallies", "^t$");
        let mut outs = One::default();
        let two = two();
        let mut t = Tick::new(0..2, 0, &two, &mut outs);
        let (_, mut o) = t.split();
        assert_eq!(o.samples(SPEAKERS.at(0)).channels(), 0);
        let full = o.events(TALLIES.at(0)).push(b"cam 1");
        assert!(matches!(full, Err(EnvelopeError::Full)), "{full:?}");
        assert!(outs.0.is_empty(), "{:?}", outs.0);
    }

    // A tick built without members has none: every member reads Missing.
    #[test]
    fn a_tick_without_members_has_none() {
        const INS: InFamily<Video> = InFamily::new("ins", "^[a-z]$");
        let mut outs = One::default();
        let two = two();
        let mut t = Tick::new(0..1, 0, &two, &mut outs);
        let (ins, _) = t.split();
        assert_eq!((ins.len(INS), ins.get(INS.at(0))), (0, Read::Missing));
    }

    // Several outputs are held at once, each the host's slot of its port,
    // and an output named twice is refused before the host lends any.
    #[test]
    fn outputs_are_lent_at_once_and_each_once() {
        const Y: Out<Video> = Out::new("y");
        let mut outs = One::default();
        let two = two();
        let mut t = Tick::new(0..1, 0, &two, &mut outs);
        let (_, mut o) = t.split();
        let [x, y] = o.get_disjoint_mut([&X, &Y]);
        x.fill(1);
        y.fill(2);
        let twice = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            o.get_disjoint_mut([&X, &X]);
        }));
        assert!(twice.is_err());
        assert_eq!(
            (outs.0, outs.1),
            (vec!["x".into(), "y".into()], [1, 1, 2, 2])
        );
    }

    // Audio and event ports reach the host's blocks and envelopes by name.
    #[test]
    fn audio_and_event_ports_route_by_name() {
        let mut outs = One::default();
        let two = two();
        let mut t = Tick::new(0..2, 0, &two, &mut outs);
        let (ins, mut o) = t.split();
        let Read::Ready(mic) = ins.samples(MIC) else {
            panic!("the mic is ready")
        };
        assert_eq!(
            (mic.channels(), mic.channel(0)),
            (1, [&b"abcd"[..], b"efgh"])
        );
        let Read::Filled(tally) = ins.events(TALLY) else {
            panic!("the tally is filled")
        };
        assert_eq!(tally.events().collect::<Vec<_>>(), [b"cam"]);
        let [a, b] = o.samples(MIX).channel(0);
        a.copy_from_slice(b"1234");
        b.copy_from_slice(b"5678");
        o.events(CUES).push(b"go").unwrap();
        assert_eq!(outs.0, ["mix", "cues"]);
        assert_eq!(&outs.2.0, b"12345678");
        let cues: Vec<&[u8]> = Envelope::read(&outs.3).unwrap().events().collect();
        assert_eq!(cues, [b"go"]);
    }

    // The tick hands the function's writes and records to its host's
    // records, by the declared names, and a tick built without any drops
    // them.
    #[test]
    fn metric_writes_telemetry_and_log_records_reach_the_host() {
        use std::cell::RefCell;
        #[derive(Default)]
        struct Kept(RefCell<Vec<String>>);
        impl Records for Kept {
            fn add(&self, m: &str, n: u64) {
                self.0.borrow_mut().push(format!("add {m} {n}"));
            }
            fn set(&self, m: &str, v: f64) {
                self.0.borrow_mut().push(format!("set {m} {v}"));
            }
            fn observe(&self, m: &str, v: u64) {
                self.0.borrow_mut().push(format!("observe {m} {v}"));
            }
            fn log(&self, e: &str, i: u64, f: &[u64]) {
                self.0.borrow_mut().push(format!("log {e} {i} {f:?}"));
            }
            fn publish(&self, t: &str, at: u64, ty: &TelemetryType, word: &dyn Fn(usize) -> u64) {
                let words: Vec<u64> = (0..ty.words()).map(word).collect();
                let value = ty.json(&words);
                self.0
                    .borrow_mut()
                    .push(format!("publish {t} {at} {value}"));
            }
        }
        const N: Metric<Counter> = Metric::new("n_total");
        const LEVEL: Metric<Gauge> = Metric::new("level");
        const SPREAD: Metric<Histogram> = Metric::new("spread");
        const WRAP: LogEvent = LogEvent::new("wrap");
        const PAIR: Topic<[i8; 2]> = Topic::new("pair");
        let kept = Kept::default();
        let mut outs = One::default();
        let ins = two();
        let t = Tick::new(3..4, 7, &ins, &mut outs).with_records(&kept);
        t.metric(N).inc();
        t.metric(N).add(2);
        t.metric(LEVEL).set(0.5);
        t.metric(SPREAD).observe(9);
        t.log(WRAP, &[5, 1]);
        t.telemetry(PAIR).publish(&[-1, 2]);
        assert_eq!(
            *kept.0.borrow(),
            [
                "add n_total 1",
                "add n_total 2",
                "set level 0.5",
                "observe spread 9",
                "log wrap 3 [5, 1]",
                "publish pair 7 [-1,2]"
            ]
        );
        assert_eq!(SPREAD.kind(), MetricKind::Histogram);
        let mut outs = One::default();
        let t = Tick::new(3..4, 0, &ins, &mut outs);
        t.metric(N).inc();
        t.log(WRAP, &[]);
        t.telemetry(PAIR).publish(&[0, 0]);
    }
}
