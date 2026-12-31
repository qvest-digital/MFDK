//! The offline harness, for a function's tests: its `reduce`, `derive`
//! and `process` over a range of indices, with synthesised inputs and
//! commands at indices, on the offline copy of libmxl's index math
//! (`mfdk_time::Harness`). The `harness` feature, which a test's
//! dev-dependency turns on, adds this module; a function's binary is
//! built without it, and `mfdk bless` refuses a binary built with the
//! offline copy. Golden mode runs the same calls on libmxl's index math.
//!
//! A test asserts on [`Run`]; it writes no golden row.

use std::ops::Range;

use mfdk_describe::declare::Vocabulary;
use mfdk_describe::describe::{Audio, Component, Data, FamilyRef, Out, PortRef, Video};
use mfdk_describe::family::{Families, Members};
use mfdk_describe::reduce::EntryPoints;
use mfdk_describe::tick::{Entry, InputRef, Outcome};

pub use crate::offline::{Error, Hashes, Run, Synth};
use crate::offline::{Mode, Scenario};

/// The harness of the function `F`.
///
/// ```
/// use mfdk::test::Harness;
/// use mfdk_example_timecode::{Cmd, TC, TcGen};
///
/// let mut h = Harness::<TcGen>::new();
/// h.command_at(100, Cmd::Jam { tc_frames: 180_000 });
/// let out = h.run(0..110);
/// let frames = u32::from_le_bytes(out.data(TC, 101)[..4].try_into().unwrap());
/// assert_eq!(frames, 180_001);
/// ```
pub struct Harness<F: Component>(Scenario<F>);

impl<F: Component> Default for Harness<F> {
    fn default() -> Self {
        let config = F::Config::decode(b"{}").expect("a parameter set decodes from its defaults");
        Harness::with_config(config)
    }
}

impl<F: Component> Harness<F> {
    /// The harness at the parameters' defaults.
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_config(config: F::Config) -> Self {
        Harness(Scenario::new(config))
    }

    /// Configures `names` as the members of `family`. Member `n` is the `n`-th
    /// of them in byte-wise order, as the runtime orders an instance's.
    pub fn members<'a>(
        mut self,
        family: impl FamilyRef,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let mut names: Vec<String> = names.into_iter().map(str::to_owned).collect();
        names.sort();
        self.0.members.insert(family.port().0.to_owned(), names);
        self
    }

    /// Feeds the input `port`, a literal input or a member configured by
    /// [`Harness::members`], from `synth`. An input with no synth reads
    /// `Missing` on every tick. Panics for a member not configured.
    pub fn input<K>(mut self, port: impl InputRef<K>, synth: Synth) -> Self {
        let members = Families {
            inputs: self.0.members.clone(),
            outputs: Members::new(),
        };
        let name = port
            .name(&members)
            .expect("a member configured by Harness::members");
        self.0.inputs.insert(name.to_owned(), synth);
        self
    }

    /// Applies `cmd` at `index`, or, where that lies inside a block, at the
    /// start of the next tick, as a running function does. Commands
    /// that move to the same tick apply in the order given.
    pub fn command_at(&mut self, index: u64, cmd: F::Command) -> &mut Self {
        self.0.commands.push((index, cmd));
        self
    }
}

impl<F> Harness<F>
where
    F: Entry + EntryPoints + Default + Send,
    F::Config: Sync,
    F::Command: Sync,
    F::State: Clone + PartialEq + Send,
    F::Params: Send,
{
    /// Runs the ticks of `range` and keeps what each wrote. Panics on an
    /// [`Error`].
    pub fn run(&self, range: Range<u64>) -> Run {
        self.0
            .setup()
            .and_then(|setup| self.0.run(&setup, range, Mode::Keep, &mfdk_time::Harness))
            .map(|(run, _)| run)
            .unwrap_or_else(|e| panic!("the harness cannot run: {e}"))
    }
}

impl Run {
    /// The outcome of the tick starting at `index`.
    pub fn outcome(&self, index: u64) -> Option<Outcome> {
        self.outcomes.get(&index).copied()
    }

    /// The bytes a data output's grain held after the tick at `index`, up to
    /// its `maxBytes`. Panics where `process` did not write it.
    pub fn data(&self, port: Out<Data>, index: u64) -> &[u8] {
        self.written(port.port().0, index)
    }

    /// The samples an audio output held after the tick at `index`, each
    /// channel's 32-bit floats one channel after the other. Panics where
    /// `process` did not write it.
    pub fn audio(&self, port: Out<Audio>, index: u64) -> &[u8] {
        self.written(port.port().0, index)
    }

    /// The v210 grain a video output held after the tick at `index`.
    /// Panics where `process` did not write it.
    pub fn video(&self, port: Out<Video>, index: u64) -> &[u8] {
        self.written(port.port().0, index)
    }

    fn written(&self, name: &str, index: u64) -> &[u8] {
        self.grains
            .get(&(name.to_owned(), index))
            .unwrap_or_else(|| panic!("no grain of {name} at {index}"))
    }

    pub fn hashes(&self) -> &Hashes {
        &self.hashes
    }
}
