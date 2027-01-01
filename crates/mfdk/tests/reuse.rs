//! Golden mode under an allocator that serves a request from the block of
//! its size freed last, whatever else was allocated meanwhile, as
//! size-class allocators do. It serves the whole binary, so the binary
//! holds one test only.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;

use mfdk::golden::{self, Error};
use mfdk::{
    ApplyCtx, Component, Data, Describe, Domain, EntryPoints, Exec, Function, In, Out, Outcome,
    Profile, Rate, Read, Reject, Tick,
};
use mfdk_describe::tick::Entry;

/// The size classes, each `CLASS` bytes wider than the one before.
const CLASS: usize = 16;
const CLASSES: usize = 1024;

/// Each class's freed blocks, a list linked through their first word.
struct Freed([*mut u8; CLASSES]);

// SAFETY: the pointers are blocks no thread holds; the mutex serialises
// every access to them.
unsafe impl Send for Freed {}

static FREED: Mutex<Freed> = Mutex::new(Freed([std::ptr::null_mut(); CLASSES]));

/// The class of `layout` and the layout of its blocks, or `None` for a
/// layout the system allocator serves as asked.
fn class(layout: Layout) -> Option<(usize, Layout)> {
    let size = layout.size().max(1).next_multiple_of(CLASS);
    (layout.align() <= CLASS && size / CLASS < CLASSES)
        .then(|| (size / CLASS, Layout::from_size_align(size, CLASS).unwrap()))
}

struct Reusing;

// SAFETY: a block is the system allocator's, of its class's layout, and is
// either held by its caller or on its class's list, never both.
unsafe impl GlobalAlloc for Reusing {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let Some((i, block)) = class(layout) else {
            // SAFETY: the caller's contract for `alloc` is passed on as is.
            return unsafe { System.alloc(layout) };
        };
        let mut freed = FREED.lock().unwrap();
        let head = freed.0[i];
        if head.is_null() {
            drop(freed);
            // SAFETY: `block` is no smaller than `layout` and not zero-sized.
            return unsafe { System.alloc(block) };
        }
        // SAFETY: a freed block holds the next one of its class in its
        // first word, which its alignment of `CLASS` allows.
        freed.0[i] = unsafe { *head.cast::<*mut u8>() };
        head
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let Some((i, _)) = class(layout) else {
            // SAFETY: `ptr` came from `System` with `layout`.
            return unsafe { System.dealloc(ptr, layout) };
        };
        let mut freed = FREED.lock().unwrap();
        // SAFETY: the caller gives up `ptr`, a block of at least `CLASS`
        // bytes at that alignment.
        unsafe { *ptr.cast::<*mut u8>() = freed.0[i] };
        freed.0[i] = ptr;
    }
}

#[global_allocator]
static ALLOCATOR: Reusing = Reusing;

const SRC: In<Data> = In::new("src");
const DST: Out<Data> = Out::new("dst");

#[derive(mfdk::Parameters, Clone)]
pub struct Config {
    #[mfdk(change = key, default = 0)]
    pub add: u8,
}

#[derive(mfdk::Commands, Clone)]
pub enum Cmd {
    #[mfdk(name = "set", keys = ["/add"])]
    Set { add: u8 },
}

#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct St {
    pub add: u8,
}

/// Writes the address of its input grain.
#[derive(Default)]
pub struct Addresses;

impl Function for Addresses {
    const NAME: &'static str = "addresses";
    const COMPUTE_VERSION: u32 = 1;
}

impl Entry for Addresses {
    fn mfdk_process(&mut self, t: &mut Tick<'_>, p: &St) -> Outcome {
        Component::process(self, t, p)
    }
}

impl EntryPoints for Addresses {
    fn run_reduce(s: &mut St, cmd: &Cmd, ctx: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        Addresses::reduce(s, cmd, ctx)
    }

    fn run_derive(s: &St, cfg: &Config) -> St {
        Addresses::derive(s, cfg)
    }
}

impl Component for Addresses {
    type Config = Config;
    type Command = Cmd;
    type State = St;
    type Params = St;

    fn describe(d: &mut Describe) {
        d.profile(Profile::singleton());
        d.domain(Domain::new("d"))
            .rate(Rate::lit(50, 1))
            .execution(Exec::SoftRtPull)
            .compute_us(1_000);
        d.input(SRC).formats(["video/smpte291"]);
        d.output(DST)
            .domain(Domain::new("d"))
            .format("video/smpte291")
            .max_bytes(8);
    }

    fn reduce(s: &mut St, cmd: &Cmd, _: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        let Cmd::Set { add } = *cmd;
        s.add = add;
        Ok(())
    }

    fn derive(s: &St, _: &Config) -> St {
        *s
    }

    fn process(&mut self, t: &mut Tick<'_>, _: &St) -> Outcome {
        let (ins, mut outs) = t.split();
        let Read::Ready(src) = ins.get(SRC) else {
            return Outcome::Invalid;
        };
        let at = src.as_ptr() as u64;
        // Panics unless the grain is lent at its `max_bytes`.
        outs.get_mut(DST).copy_from_slice(&at.to_le_bytes());
        Outcome::Write
    }
}

// Each tick frees its input grain and the next asks for a block of the
// same size, which this allocator answers with the block freed last: the
// perturbed run gets the plain run's block, whatever it allocates before.
// Content that writes the grain's address still fails the replay.
#[test]
fn content_that_depends_on_an_address_fails_under_a_reusing_allocator() {
    let scenario = br#"{"range": [10, 20], "inputs": {"src": "index-stamp@1"}}"#;
    let err = golden::row::<Addresses>("s", scenario, &mfdk_time::Harness).unwrap_err();
    assert!(
        matches!(&err, Error::Determinism(m) if m.contains("perturbed")),
        "{err}"
    );
}
