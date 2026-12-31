//! [`CFn`]: the C function as a Rust one. Its types are the C structs in
//! aligned buffers, read and written through the field tables, so the
//! runtime, golden mode and the descriptor run it as they run a Rust
//! function.

use std::panic::resume_unwind;
use std::sync::Arc;

use mfdk::signal::{Reader, Undecodable, Writer};
use mfdk::{
    ApplyCtx, AsValue, Audio, Commands, Component, Data, Describe, EntryPoints, Envelope,
    EnvelopeError, EnvelopeWriter, Event, Function, In, InputFlows, Out, Outcome, Parameters, Plan,
    Port, Refuse, Reject, Snapshot, State, Tick, Video, Vocabulary,
};
use mfdk_describe::codec::Error;
use mfdk_describe::declare::Command;
use mfdk_describe::tick::{Entry, Frame, Ins, Outs, Samples, SamplesMut};
use mfdk_describe::vocab::Type;
use serde_json::Value;

use crate::Buf;
use crate::bindings::*;
use crate::decl::{self, CStruct, Decl};

/// Bytes aligned to 16, the alignment of `max_align_t` on the targets the
/// MFDK builds for, so any C struct may live in them.
#[derive(Clone)]
pub struct Bytes(Vec<Align16>);

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Align16([u8; 16]);

impl Bytes {
    fn zeroed(len: usize) -> Bytes {
        Bytes(vec![Align16([0; 16]); len.div_ceil(16).max(1)])
    }

    pub fn ptr(&self) -> *const u8 {
        self.0.as_ptr().cast()
    }

    pub fn mut_ptr(&mut self) -> *mut u8 {
        self.0.as_mut_ptr().cast()
    }

    /// The struct `s` describes, holding `value`.
    fn of(s: &CStruct, value: &Value) -> Result<Bytes, Error> {
        let mut bytes = Bytes::zeroed(s.size);
        // SAFETY: the buffer holds s.size bytes.
        unsafe { s.write(bytes.mut_ptr(), value)? };
        Ok(bytes)
    }

    fn value(&self, s: &CStruct) -> Value {
        // SAFETY: the buffer was made for s and holds s.size bytes.
        unsafe { s.read(self.ptr()) }
    }
}

macro_rules! c_struct {
    ($(#[$doc:meta])* $name:ident, $decl:ident) => {
        $(#[$doc])*
        #[derive(Clone)]
        pub struct $name(pub Bytes);

        impl AsValue for $name {
            fn to_value(&self) -> Value {
                self.0.value(&decl::current().$decl)
            }

            fn from_value(value: &Value) -> Result<Self, Error> {
                Bytes::of(&decl::current().$decl, value).map($name)
            }
        }

        impl Vocabulary for $name {
            fn ty() -> Type {
                decl::current().$decl.ty()
            }
        }

        // Members, not bytes: padding is not part of the value.
        impl PartialEq for $name {
            fn eq(&self, other: &Self) -> bool {
                self.to_value() == other.to_value()
            }
        }
    };
}

c_struct!(
    /// The parameters, the C struct of `mfdk_d_parameters`.
    CConfig,
    config
);
c_struct!(
    /// The state, the C struct of `mfdk_d_state`.
    CState,
    state
);

impl Parameters for CConfig {}

impl State for CState {
    const VERSION: Option<u32> = None;

    fn mfdk_version() -> Option<u32> {
        Some(decl::current().state_version)
    }
}

impl Default for CState {
    /// Every field's default, as the codec decodes `{}`.
    fn default() -> Self {
        CState::decode(b"{}").expect("the state's defaults decode")
    }
}

/// What `derive` writes, `params_size` bytes.
pub struct CParams(pub Bytes);

/// A command: its index in the declaration and the C struct of its
/// arguments.
pub struct CCommand {
    index: usize,
    args: Bytes,
}

impl Commands for CCommand {
    fn commands() -> Vec<Command> {
        decl::current()
            .commands
            .iter()
            .map(|c| c.decl.clone())
            .collect()
    }

    fn name(&self) -> &'static str {
        decl::intern(&decl::current().commands[self.index].decl.name)
    }

    fn args(&self) -> Value {
        self.args.value(&decl::current().commands[self.index].args)
    }

    fn from_args(name: &str, args: &Value) -> Option<Result<Self, Error>> {
        let decl = decl::current();
        let index = decl.commands.iter().position(|c| c.decl.name == name)?;
        Some(Bytes::of(&decl.commands[index].args, args).map(|args| CCommand { index, args }))
    }
}

/// The C function: its signal state is the declaration and the output
/// slots one tick holds.
pub struct CFn {
    decl: Arc<Decl>,
    /// The signal state of `mfdk_d_signal_state`.
    signal: Signal,
    /// Each output's grain, block or envelope once `process` asked for
    /// it, for this tick.
    slots: Vec<Option<(*mut u8, usize)>>,
    blocks: Vec<Option<*mut (dyn SamplesMut + 'static)>>,
    writers: Vec<Option<EnvelopeWriter<'static>>>,
}

/// The signal state's bytes, copied raw: the header says they hold no
/// pointers.
pub struct Signal(Vec<u8>);

impl Snapshot for Signal {
    fn copy(&self, out: &mut Writer<'_>) {
        out.put(&self.0);
    }

    fn restore(&mut self, input: &mut Reader<'_>) -> Result<(), Undecodable> {
        let bytes = input.take(self.0.len())?;
        self.0.copy_from_slice(bytes);
        Ok(())
    }

    fn blank() -> Self {
        Signal(Vec::new())
    }
}

// SAFETY: the slots are empty between ticks; the declaration's C pointers
// are the author's, used on the threads the header's tags name.
unsafe impl Send for CFn {}

impl Default for CFn {
    fn default() -> Self {
        let decl = decl::current();
        let n = decl.outputs.len();
        CFn {
            signal: Signal(vec![0; decl.signal]),
            slots: vec![None; n],
            blocks: vec![None; n],
            writers: (0..n).map(|_| None).collect(),
            decl,
        }
    }
}

impl Function for CFn {
    const NAME: &'static str = "";
    const COMPUTE_VERSION: u32 = 0;

    fn mfdk_name() -> &'static str {
        decl::current().name
    }

    /// The signal state is copied to a joiner as its raw bytes.
    fn mfdk_snapshot() -> bool {
        true
    }

    fn mfdk_compute_version() -> u32 {
        decl::current().compute_version
    }
}

/// The width and height C is told of `frame`: 0 without one.
fn size(frame: Option<Frame>) -> (u32, u32) {
    frame.map_or((0, 0), |f| (f.width, f.height))
}

/// A fault of the C code: unwinds to the core's catch of reduce and
/// derive, which records it as a fault and applies nothing.
fn fault(what: &'static str) -> ! {
    resume_unwind(Box::new(what))
}

impl Component for CFn {
    type Config = CConfig;
    type Command = CCommand;
    type State = CState;
    type Params = CParams;

    fn describe(d: &mut Describe) {
        *d = decl::current().describe.clone();
    }

    fn plan(config: &CConfig, _: &InputFlows) -> Result<Plan, Refuse> {
        let decl = decl::current();
        let Some(plan) = decl.table.0.plan else {
            return Ok(Plan::default());
        };
        let mut reason = Buf::default();
        // SAFETY: the C plan takes its user pointer, the configuration's
        // struct and a buffer, all valid for the call.
        let status = unsafe {
            plan(
                decl::user(&decl),
                config.0.ptr().cast(),
                (&raw mut reason).cast::<mfdk_buf>(),
            )
        };
        if status == MFDK_OK as mfdk_status {
            return Ok(Plan::default());
        }
        Err(Refuse::new(String::from_utf8_lossy(&reason.0)))
    }

    fn constant(port: Port<'_>, config: &CConfig) -> Vec<u8> {
        let decl = decl::current();
        let (names, name, output) = match port {
            Port::Input(name) => (&decl.inputs, name, false),
            Port::Output(name) => (&decl.outputs, name, true),
        };
        let index = names.iter().position(|n| *n == name);
        let (Some(constant), Some(index)) = (decl.table.0.constant, index) else {
            return Vec::new();
        };
        let mut content = Buf::default();
        // SAFETY: the C constant takes its user pointer, a port, the
        // configuration's struct and a buffer, all valid for the call.
        let status = unsafe {
            constant(
                decl::user(&decl),
                index as mfdk_port,
                output,
                config.0.ptr().cast(),
                (&raw mut content).cast::<mfdk_buf>(),
            )
        };
        if status != MFDK_OK as mfdk_status {
            let side = if output { "output" } else { "input" };
            crate::refused("constant", &format!("{side} {name}: status {status}"));
            // The lane refuses a constant fill without content.
            return Vec::new();
        }
        content.0
    }

    fn reduce(s: &mut CState, cmd: &CCommand, ctx: &ApplyCtx<'_, CConfig>) -> Result<(), Reject> {
        let decl = decl::current();
        let reduce = decl.table.0.reduce.expect("a declared reduce");
        let mut reason = Buf::default();
        // SAFETY: the C reduce takes its user pointer, the state's struct,
        // the apply context, the arguments' struct and a buffer, each valid
        // for the call; the context is the one mfdk_apply_* casts back.
        let result = unsafe {
            reduce(
                decl::user(&decl),
                s.0.mut_ptr().cast(),
                (ctx as *const ApplyCtx<'_, CConfig>).cast::<mfdk_apply_ctx>(),
                decl.commands[cmd.index].type_id,
                cmd.args.ptr().cast(),
                (&raw mut reason).cast::<mfdk_buf>(),
            )
        };
        match result {
            MFDK_FN_OK => Ok(()),
            MFDK_FN_REJECT => Err(Reject::new(decl::intern(&String::from_utf8_lossy(
                &reason.0,
            )))),
            _ => fault("reduce returned MFDK_FN_FAULT"),
        }
    }

    fn derive(s: &CState, cfg: &CConfig) -> CParams {
        let decl = decl::current();
        let derive = decl.table.0.derive.expect("a declared derive");
        let mut params = Bytes::zeroed(decl.table.0.params_size);
        // SAFETY: the C derive takes its user pointer, the state's and the
        // configuration's structs and params_size writable bytes.
        let status = unsafe {
            derive(
                decl::user(&decl),
                s.0.ptr().cast(),
                cfg.0.ptr().cast(),
                params.mut_ptr().cast(),
            )
        };
        if status != MFDK_OK as mfdk_status {
            fault("derive returned an error");
        }
        CParams(params)
    }

    fn process(&mut self, t: &mut Tick<'_>, p: &CParams) -> Outcome {
        let table = &self.decl.table.0;
        let process = table
            .process_pull
            .or(table.process)
            .expect("a declared process");
        let (range, time) = (t.range(), t.time());
        let (ins, mut outs) = t.split();
        let mut tick = CTick {
            index: range.start,
            count: range.end - range.start,
            time,
            ins,
            outs: &mut outs,
            decl: &self.decl,
            signal: self.signal.0.as_mut_ptr(),
            suspect: None,
            slots: &mut self.slots,
            blocks: &mut self.blocks,
            writers: &mut self.writers,
        };
        // SAFETY: the C process takes its user pointer, the tick, which
        // the mfdk_tick_* calls cast back while it lives, and the params.
        let outcome = unsafe {
            process(
                decl::user(&self.decl),
                (&raw mut tick).cast::<mfdk_tick>(),
                p.0.ptr().cast(),
            )
        };
        let suspect = tick.suspect;
        self.slots.fill(None);
        self.blocks.fill(None);
        // An event output process wrote nothing to still carries an
        // envelope: starting one writes it.
        for (i, writer) in self.writers.iter_mut().enumerate() {
            if writer.take().is_none() && self.decl.output_kinds[i] == MFDK_KIND_EVENT {
                outs.events(Out::<Event>::new(self.decl.outputs[i]));
            }
        }
        match outcome {
            MFDK_WRITE => Outcome::Write,
            MFDK_INVALID => Outcome::Invalid,
            _ => Outcome::Suspect(suspect.unwrap_or("suspect")),
        }
    }
}

impl EntryPoints for CFn {
    fn run_reduce(
        s: &mut CState,
        cmd: &CCommand,
        ctx: &ApplyCtx<'_, CConfig>,
    ) -> Result<(), Reject> {
        <CFn as Component>::reduce(s, cmd, ctx)
    }

    fn run_derive(s: &CState, cfg: &CConfig) -> CParams {
        <CFn as Component>::derive(s, cfg)
    }
}

impl Entry for CFn {
    fn mfdk_process(&mut self, t: &mut Tick<'_>, p: &CParams) -> Outcome {
        <CFn as Component>::process(self, t, p)
    }

    fn mfdk_signal(&mut self) -> Option<&mut dyn Snapshot> {
        Some(&mut self.signal)
    }
}

/// What `mfdk_tick` points at while `process` runs.
pub struct CTick<'a, 't> {
    pub index: u64,
    pub count: u64,
    pub time: u64,
    pub ins: Ins<'t>,
    pub outs: &'a mut Outs<'t>,
    pub decl: &'a Decl,
    pub signal: *mut u8,
    /// The reason `mfdk_tick_suspect` gave.
    pub suspect: Option<&'static str>,
    pub slots: &'a mut [Option<(*mut u8, usize)>],
    pub blocks: &'a mut [Option<*mut (dyn SamplesMut + 'static)>],
    pub writers: &'a mut [Option<EnvelopeWriter<'static>>],
}

/// One channel of a block, as raw parts.
pub type Parts = [(*mut u8, usize); 2];

impl CTick<'_, '_> {
    /// The name of input `port` if it is of one of `kinds`.
    fn input_of(&self, port: u32, kinds: &[mfdk_kind]) -> Option<&'static str> {
        let i = port as usize;
        kinds
            .contains(self.decl.input_kinds.get(i)?)
            .then(|| self.decl.inputs[i])
    }

    /// The name of output `port` if it is of `kind`.
    fn output_of(&self, port: u32, kinds: &[mfdk_kind]) -> Option<&'static str> {
        let i = port as usize;
        kinds
            .contains(self.decl.output_kinds.get(i)?)
            .then(|| self.decl.outputs[i])
    }

    /// The input `port`'s grain.
    pub fn input(&self, port: u32) -> Option<mfdk::Read<&[u8]>> {
        let name = self.input_of(port, &[MFDK_KIND_VIDEO, MFDK_KIND_DATA])?;
        Some(self.ins.get(In::<Data>::new(name)))
    }

    /// The width and height of input `port`'s flow, 0 for a data input and
    /// where the host knows none.
    pub fn input_frame(&self, port: u32) -> (u32, u32) {
        let name = self.input_of(port, &[MFDK_KIND_VIDEO]);
        size(name.and_then(|name| self.ins.frame(In::<Video>::new(name))))
    }

    /// As [`Self::input_frame`], of output `port`.
    pub fn output_frame(&self, port: u32) -> (u32, u32) {
        let name = self.output_of(port, &[MFDK_KIND_VIDEO]);
        size(name.and_then(|name| self.outs.frame(Out::<Video>::new(name))))
    }

    /// The output `port`'s grain: borrowed from the host once per tick.
    pub fn output(&mut self, port: u32) -> Option<(*mut u8, usize)> {
        let name = self.output_of(port, &[MFDK_KIND_VIDEO, MFDK_KIND_DATA])?;
        let slot = self.slots.get_mut(port as usize)?;
        if slot.is_none() {
            let grain = self.outs.get_mut(Out::<Data>::new(name));
            *slot = Some((grain.as_mut_ptr(), grain.len()));
        }
        *slot
    }

    pub fn input_state(&self, port: u32) -> Option<mfdk::InputState> {
        let name = *self.decl.inputs.get(port as usize)?;
        Some(self.ins.input_state(In::<Data>::new(name)))
    }

    pub fn source(&self, port: u32) -> Option<Option<mfdk::Source<'_>>> {
        let name = *self.decl.inputs.get(port as usize)?;
        Some(self.ins.source(In::<Data>::new(name)))
    }

    /// A channel of an audio input's block and the port's channels;
    /// `Err(MFDK_ERR_ARG)` past them.
    pub fn input_samples(&self, port: u32, channel: u32) -> Option<mfdk::Read<(u32, Parts)>> {
        let name = self.input_of(port, &[MFDK_KIND_AUDIO])?;
        let part = |s: &dyn Samples| {
            let channels = s.channels() as u32;
            if channel >= channels {
                return (channels, [(std::ptr::null_mut(), 0); 2]);
            }
            let [a, b] = s.channel(channel as usize);
            (
                channels,
                [
                    (a.as_ptr().cast_mut(), a.len()),
                    (b.as_ptr().cast_mut(), b.len()),
                ],
            )
        };
        Some(match self.ins.samples(In::<Audio>::new(name)) {
            mfdk::Read::Ready(s) => mfdk::Read::Ready(part(s)),
            mfdk::Read::Filled(s) => mfdk::Read::Filled(part(s)),
            mfdk::Read::Missing => mfdk::Read::Missing,
        })
    }

    /// A channel of an audio output's block and the port's channels: the
    /// block is borrowed from the host once per tick.
    pub fn output_samples(&mut self, port: u32, channel: u32) -> Option<(u32, Parts)> {
        let name = self.output_of(port, &[MFDK_KIND_AUDIO])?;
        let slot = &mut self.blocks[port as usize];
        let block: *mut (dyn SamplesMut + '_) = match slot {
            Some(b) => *b,
            None => {
                let b: *mut (dyn SamplesMut + '_) = self.outs.samples(Out::<Audio>::new(name));
                // SAFETY: only the lifetime changes; the slot is cleared
                // before the tick, and with it the block, ends.
                let b = unsafe {
                    std::mem::transmute::<*mut (dyn SamplesMut + '_), *mut (dyn SamplesMut + 'static)>(
                        b,
                    )
                };
                *slot = Some(b);
                b
            }
        };
        // SAFETY: the block lives until the tick ends, and no other
        // reference to it exists while this one does.
        let block = unsafe { &mut *block };
        let channels = block.channels() as u32;
        if channel >= channels {
            return Some((channels, [(std::ptr::null_mut(), 0); 2]));
        }
        let [a, b] = block.channel(channel as usize);
        Some((
            channels,
            [(a.as_mut_ptr(), a.len()), (b.as_mut_ptr(), b.len())],
        ))
    }

    /// An event input's envelope.
    pub fn input_events(&self, port: u32) -> Option<mfdk::Read<Envelope<'_>>> {
        let name = self.input_of(port, &[MFDK_KIND_EVENT])?;
        Some(self.ins.events(In::<Event>::new(name)))
    }

    /// Appends `event` to an event output's envelope, started once per
    /// tick.
    pub fn push_event(&mut self, port: u32, event: &[u8]) -> Option<Result<(), EnvelopeError>> {
        let name = self.output_of(port, &[MFDK_KIND_EVENT])?;
        let writer = &mut self.writers[port as usize];
        if writer.is_none() {
            let w = self.outs.events(Out::<Event>::new(name));
            // SAFETY: only the lifetime changes; process clears the writer
            // before the tick, and with it the grain, ends.
            *writer = Some(unsafe {
                std::mem::transmute::<EnvelopeWriter<'_>, EnvelopeWriter<'static>>(w)
            });
        }
        writer.as_mut().map(|w| w.push(event))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mfdk::signal::{copy, restore};

    // A replica joining an unbounded function takes the donor's signal
    // state: every byte, into a state of the declared size, and a state of
    // another size is refused rather than cut or padded.
    #[test]
    fn the_signal_state_hands_over_its_bytes() {
        let donor = Signal((0..=255u8).collect());
        let mut buf = [0u8; 300];
        let n = copy(&donor, &mut buf).unwrap();
        assert_eq!(n, 256);
        let mut joiner = Signal(vec![0; 256]);
        restore(&mut joiner, &buf[..n]).unwrap();
        assert_eq!(joiner.0, donor.0);
        assert!(restore(&mut Signal(vec![0; 255]), &buf[..n]).is_err());
        assert!(restore(&mut Signal(vec![0; 257]), &buf[..n]).is_err());
    }
}
