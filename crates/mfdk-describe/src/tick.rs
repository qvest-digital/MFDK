//! The tick interface: what a function's `process` reads and returns for
//! one tick of its clock domain.
//!
//! A host builds a [`Tick`] over its own inputs and outputs, through the
//! [`Inputs`] and [`Outputs`] traits, and calls the function's entry
//! point with it. Video and data ports are grains: an input's view is the
//! grain's bytes, an output's the bytes it commits.
//!
//! ```
//! use mfdk_describe::describe::{Data, In, Out};
//! use mfdk_describe::tick::{Inputs, Outputs, Read, Tick};
//!
//! const SRC: In<Data> = In::new("src");
//! const DST: Out<Data> = Out::new("dst");
//!
//! struct Ins;
//! impl Inputs for Ins {
//!     fn grain(&self, _: &str) -> Read<&[u8]> {
//!         Read::Ready(b"in")
//!     }
//! }
//! struct Outs([u8; 2]);
//! impl Outputs for Outs {
//!     fn grain(&mut self, _: &str) -> &mut [u8] {
//!         &mut self.0
//!     }
//! }
//!
//! let mut outs = Outs([0; 2]);
//! let mut t = Tick::new(7..8, 140_000_000, &Ins, &mut outs);
//! let (ins, mut outs) = t.split();
//! if let Read::Ready(bytes) = ins.get(SRC) {
//!     outs.get_mut(DST).copy_from_slice(bytes);
//! }
//! assert_eq!(&outs.get_mut(DST)[..], b"in");
//! ```

use std::ops::Range;

use crate::describe::{Data, In, Out, PortRef, Video};

/// How the read of one input settled for the tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Read<V> {
    /// The content at the input's index.
    Ready(V),
    /// The read failed; the view is the input's declared fill and the
    /// tick is degraded. Why it failed is not the step's to see.
    Filled(V),
    /// The read failed and the input declares no fill; degraded.
    Missing,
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

/// The inputs a host gives a tick, by port name.
pub trait Inputs {
    /// The grain of a video or data input.
    fn grain(&self, port: &str) -> Read<&[u8]>;
}

/// The outputs a host gives a tick, by port name.
pub trait Outputs {
    /// The bytes of a video or data output's grain for the tick: the member
    /// grain in place, a staging buffer, or a scratch slot when the host
    /// already withholds the tick.
    fn grain(&mut self, port: &str) -> &mut [u8];
}

/// Port kinds whose ticks are whole grains.
pub trait Grains {}
impl Grains for Video {}
impl Grains for Data {}

/// One tick of a clock domain.
pub struct Tick<'a> {
    range: Range<u64>,
    time: u64,
    inputs: &'a dyn Inputs,
    outputs: &'a mut dyn Outputs,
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
        }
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
        (Ins(self.inputs), Outs(&mut *self.outputs))
    }
}

/// A tick's inputs.
pub struct Ins<'t>(&'t dyn Inputs);

impl<'t> Ins<'t> {
    pub fn get<K: Grains>(&self, port: In<K>) -> Read<&'t [u8]>
    where
        In<K>: PortRef,
    {
        self.0.grain(port.port().0)
    }
}

/// A tick's outputs.
pub struct Outs<'t>(&'t mut dyn Outputs);

impl Outs<'_> {
    pub fn get_mut<K: Grains>(&mut self, port: Out<K>) -> &mut [u8]
    where
        Out<K>: PortRef,
    {
        self.0.grain(port.port().0)
    }
}

/// The entry points `#[mfdk::function]` emits in the function's crate,
/// through which a host reaches the one compiled `process`.
#[doc(hidden)]
pub trait Entry: crate::describe::Component {
    fn mfdk_process(&mut self, t: &mut Tick<'_>, p: &Self::Params) -> Outcome;
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: In<Video> = In::new("a");
    const B: In<Video> = In::new("b");
    const X: Out<Data> = Out::new("x");

    struct Two;
    impl Inputs for Two {
        fn grain(&self, port: &str) -> Read<&[u8]> {
            match port {
                "a" => Read::Ready(b"a"),
                _ => Read::Filled(b"fill"),
            }
        }
    }
    #[derive(Default)]
    struct One(Vec<String>, [u8; 4]);
    impl Outputs for One {
        fn grain(&mut self, port: &str) -> &mut [u8] {
            self.0.push(port.into());
            &mut self.1
        }
    }

    #[test]
    fn a_tick_routes_each_port_to_the_host_by_name() {
        let mut outs = One::default();
        let mut t = Tick::new(48..96, 9, &Two, &mut outs);
        assert_eq!((t.index(), t.range(), t.time()), (48, 48..96, 9));
        let (ins, mut o) = t.split();
        assert_eq!(ins.get(A), Read::Ready(&b"a"[..]));
        assert_eq!(ins.get(B), Read::Filled(&b"fill"[..]));
        o.get_mut(X)[0] = 1;
        assert_eq!((outs.0, outs.1), (vec!["x".to_string()], [1, 0, 0, 0]));
    }
}
