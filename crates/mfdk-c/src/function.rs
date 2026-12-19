//! [`CFn`]: the C function as a Rust one. Its types are the C structs in
//! aligned buffers, read and written through the field tables, so the
//! runtime, golden mode and the descriptor run it as they run a Rust
//! function.

use std::panic::resume_unwind;
use std::sync::Arc;

use mfdk::{
    ApplyCtx, AsValue, Commands, Component, Data, Describe, EntryPoints, Function, In, InputFlows,
    Out, Outcome, Parameters, Plan, Refuse, Reject, State, Tick, Vocabulary,
};
use mfdk_describe::codec::Error;
use mfdk_describe::declare::Command;
use mfdk_describe::tick::{Entry, Ins, Outs};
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
    /// Each output's grain once `process` asked for it, for this tick.
    slots: Vec<Option<(*mut u8, usize)>>,
}

// SAFETY: the slots are empty between ticks; the declaration's C pointers
// are the author's, used on the threads the header's tags name.
unsafe impl Send for CFn {}

impl Default for CFn {
    fn default() -> Self {
        let decl = decl::current();
        CFn {
            slots: vec![None; decl.outputs.len()],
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

    fn mfdk_compute_version() -> u32 {
        decl::current().compute_version
    }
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
        let process = self.decl.table.0.process.expect("a declared process");
        let (range, time) = (t.range(), t.time());
        let (ins, mut outs) = t.split();
        let mut tick = CTick {
            index: range.start,
            count: range.end - range.start,
            time,
            ins,
            outs: &mut outs,
            decl: &self.decl,
            slots: &mut self.slots,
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
        self.slots.fill(None);
        match outcome {
            MFDK_WRITE => Outcome::Write,
            MFDK_INVALID => Outcome::Invalid,
            _ => Outcome::Suspect("suspect"),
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
}

/// What `mfdk_tick` points at while `process` runs.
pub struct CTick<'a, 't> {
    pub index: u64,
    pub count: u64,
    pub time: u64,
    pub ins: Ins<'t>,
    pub outs: &'a mut Outs<'t>,
    pub decl: &'a Decl,
    pub slots: &'a mut [Option<(*mut u8, usize)>],
}

impl CTick<'_, '_> {
    /// The input `port`'s grain.
    pub fn input(&self, port: u32) -> Option<mfdk::Read<&[u8]>> {
        let name = *self.decl.inputs.get(port as usize)?;
        Some(self.ins.get(In::<Data>::new(name)))
    }

    /// The output `port`'s grain: borrowed from the host once per tick.
    pub fn output(&mut self, port: u32) -> Option<(*mut u8, usize)> {
        let name = *self.decl.outputs.get(port as usize)?;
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
}
