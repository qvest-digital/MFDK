//! The C ABI: `include/mfdk.h`, built as `libmfdk.so`. A C function's
//! declaration and callbacks become [`function::CFn`], which the Rust
//! runtime, golden mode and the descriptor run as they run a Rust
//! function; nothing here re-implements them.
//!
//! Every entry point catches a panic and returns `MFDK_ERR_PANIC`, and
//! only `mfdk_*` symbols are exported.

/// `mfdk.h` as bindgen reads it, which `bindings.sh` regenerates.
#[allow(
    dead_code,
    non_camel_case_types,
    non_upper_case_globals,
    clippy::all,
    unsafe_op_in_unsafe_fn
)]
#[doc(hidden)]
pub mod bindings {
    include!("bindings.rs");
}
#[doc(hidden)]
pub mod decl;
pub mod ext;
#[doc(hidden)]
pub mod function;

use std::ffi::{CStr, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mfdk::{ApplyCtx, Domain, InputState, Read, Signal, Stop};
use mfdk_describe::descriptor::descriptor;
use mfdk_describe::jcs;
use mfdk_obs::log::{events, log};
use mfdk_rt::clock::Clock;
use mfdk_rt::lane::Fate;
use mfdk_rt::pull::{PullTick, Puller};
use mfdk_time::IndexMath;

use crate::bindings::*;
use crate::decl::Decl;
use crate::function::{CConfig, CFn, CParams, CTick};

/// Runs `f`, turning a panic into `MFDK_ERR_PANIC`.
pub fn guard(f: impl FnOnce() -> mfdk_status) -> mfdk_status {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(MFDK_ERR_PANIC)
}

const OK: mfdk_status = MFDK_OK as mfdk_status;

// ---- buffers -------------------------------------------------------------

/// `mfdk_buf`: bytes the library owns.
#[derive(Default)]
pub struct Buf(pub Vec<u8>);

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_buf_new() -> *mut mfdk_buf {
    Box::into_raw(Box::<Buf>::default()).cast()
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_buf_free(buf: *mut mfdk_buf) {
    if !buf.is_null() {
        // SAFETY: the buffer came from mfdk_buf_new.
        drop(unsafe { Box::from_raw(buf.cast::<Buf>()) });
    }
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_buf_data(buf: *const mfdk_buf, len: *mut usize) -> *const u8 {
    // SAFETY: NULL or a buffer of the library's.
    let Some(buf) = (unsafe { buf.cast::<Buf>().as_ref() }) else {
        return std::ptr::null();
    };
    if !len.is_null() {
        // SAFETY: the caller's size_t.
        unsafe { len.write(buf.0.len()) };
    }
    buf.0.as_ptr()
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_buf_set(
    buf: *mut mfdk_buf,
    text: *const c_char,
    len: usize,
) -> mfdk_status {
    // SAFETY: NULL or a buffer of the library's.
    let Some(buf) = (unsafe { buf.cast::<Buf>().as_mut() }) else {
        return MFDK_ERR_ARG;
    };
    if text.is_null() && len != 0 {
        return MFDK_ERR_ARG;
    }
    guard(|| {
        buf.0.clear();
        if len != 0 {
            // SAFETY: the caller passes len bytes at text.
            buf.0
                .extend_from_slice(unsafe { std::slice::from_raw_parts(text.cast(), len) });
        }
        OK
    })
}

// ---- describe ------------------------------------------------------------

/// Whether a runtime holds the declaration.
static RUNTIME: AtomicBool = AtomicBool::new(false);

/// The canonical descriptor bytes of the declaration in force.
fn descriptor_bytes() -> Result<Vec<u8>, String> {
    let d = descriptor::<CFn>().map_err(|e| e.to_string())?;
    jcs::to_vec(&d).map_err(|e| e.to_string())
}

/// Declares `table` and checks it as the descriptor does.
fn declare(table: mfdk_function) -> Result<Vec<u8>, String> {
    decl::set_current(Some(Arc::new(decl::declare(table)?)));
    descriptor_bytes()
}

/// Declares `table` as the process's one function, for the runtime or
/// another caller such as the C harness, until [`release`], and returns
/// its descriptor bytes.
#[doc(hidden)]
pub fn hold(table: mfdk_function) -> Result<Vec<u8>, (mfdk_status, String)> {
    held(|| declare(table))
}

/// What `declare` returns, the process's one function held unless it
/// refuses or panics.
fn held(
    declare: impl FnOnce() -> Result<Vec<u8>, String>,
) -> Result<Vec<u8>, (mfdk_status, String)> {
    struct Undo;
    impl Drop for Undo {
        fn drop(&mut self) {
            release();
        }
    }
    if RUNTIME.swap(true, Ordering::AcqRel) {
        return Err((MFDK_ERR_STATE, "a runtime exists".into()));
    }
    let undo = Undo;
    let bytes = declare().map_err(|e| (MFDK_ERR_DESCRIBE, e))?;
    std::mem::forget(undo);
    Ok(bytes)
}

/// Ends what [`hold`] began.
#[doc(hidden)]
pub fn release() {
    decl::set_current(None);
    RUNTIME.store(false, Ordering::Release);
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_describe_json(
    func: *const mfdk_function,
    out: *mut mfdk_buf,
) -> mfdk_status {
    // SAFETY: NULL or a buffer of the library's.
    let Some(out) = (unsafe { out.cast::<Buf>().as_mut() }) else {
        return MFDK_ERR_ARG;
    };
    // SAFETY: NULL or the caller's function table.
    let Some(table) = (unsafe { decl::read(func) }) else {
        return MFDK_ERR_ARG;
    };
    guard(|| match hold(table) {
        Ok(bytes) => {
            release();
            out.0 = bytes;
            OK
        }
        Err((MFDK_ERR_DESCRIBE, e)) => {
            out.0 = e.into_bytes();
            MFDK_ERR_DESCRIBE
        }
        Err((status, _)) => status,
    })
}

// ---- the apply context -----------------------------------------------------

/// The context reduce received.
///
/// # Safety
/// `ctx` is the context the library passed to reduce, during the call.
unsafe fn apply_ctx<'a>(ctx: *const mfdk_apply_ctx) -> Option<&'a ApplyCtx<'a, CConfig>> {
    // SAFETY: as the caller's.
    unsafe { ctx.cast::<ApplyCtx<'a, CConfig>>().as_ref() }
}

/// The declared domain named `name`.
///
/// # Safety
/// `name` is NULL or a NUL-terminated string.
unsafe fn domain(decl: &Decl, name: *const c_char) -> Option<Domain> {
    if name.is_null() {
        return None;
    }
    // SAFETY: as the caller's.
    let name = unsafe { std::ffi::CStr::from_ptr(name) }.to_bytes();
    let found = decl.domains.iter().find(|d| d.as_bytes() == name)?;
    Some(Domain::new(found))
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_apply_config(ctx: *const mfdk_apply_ctx) -> *const std::ffi::c_void {
    // SAFETY: the context reduce received.
    match unsafe { apply_ctx(ctx) } {
        Some(ctx) => ctx.config().0.ptr().cast(),
        None => std::ptr::null(),
    }
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_apply_index(
    ctx: *const mfdk_apply_ctx,
    name: *const c_char,
    index: *mut u64,
) -> mfdk_status {
    guard(|| {
        // SAFETY: the context reduce received, and the caller's string.
        let (Some(ctx), Some(d)) = (unsafe { apply_ctx(ctx) }, unsafe {
            domain(&decl::current(), name)
        }) else {
            return MFDK_ERR_ARG;
        };
        if index.is_null() {
            return MFDK_ERR_ARG;
        }
        // SAFETY: the caller's uint64_t.
        unsafe { index.write(ctx.index(d)) };
        OK
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_apply_samples(
    ctx: *const mfdk_apply_ctx,
    name: *const c_char,
    ms: u64,
    count: *mut u64,
) -> mfdk_status {
    guard(|| {
        // SAFETY: the context reduce received, and the caller's string.
        let (Some(ctx), Some(d)) = (unsafe { apply_ctx(ctx) }, unsafe {
            domain(&decl::current(), name)
        }) else {
            return MFDK_ERR_ARG;
        };
        if count.is_null() {
            return MFDK_ERR_ARG;
        }
        // SAFETY: the caller's uint64_t.
        unsafe { count.write(ctx.samples(d, ms)) };
        OK
    })
}

// ---- the runtime -----------------------------------------------------------

/// `mfdk_runtime`.
pub struct Runtime {
    ran: bool,
    /// Each domain's name and execution class, as the descriptor has them.
    domains: Vec<(String, String)>,
}

/// The domains of the descriptor `bytes`, with their execution classes.
fn domains(bytes: &[u8]) -> Vec<(String, String)> {
    let descriptor: serde_json::Value = serde_json::from_slice(bytes).unwrap_or_default();
    descriptor["components"][0]["domains"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, d)| {
            (
                name.clone(),
                d["execution"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

/// Whether the process runs golden mode, prints the descriptor, runs the
/// roll gate or its self-check, which both entry points do for a function
/// of any execution class.
fn offline() -> bool {
    matches!(
        std::env::args().nth(1).as_deref(),
        Some("--mfdk-golden" | "--mfdk-describe" | "--mfdk-gate" | "--mfdk-selfcheck")
    )
}

/// Logs the reason the C ABI call `call` refused.
fn refused(call: &str, reason: &str) {
    log(
        events::C_ABI_REFUSED,
        reason,
        serde_json::json!({"call": call, "reason": reason}),
    );
}

/// Refuses a function whose structs are laid out as this library does not
/// read them.
pub fn check_abi(major: u32, minor: u32) -> Result<(), String> {
    if major == MFDK_ABI_MAJOR && (MFDK_ABI_MINOR_MIN..=MFDK_ABI_MINOR).contains(&minor) {
        return Ok(());
    }
    Err(format!(
        "the function is built at ABI {major}.{minor}, and the library takes \
         {MFDK_ABI_MAJOR}.{MFDK_ABI_MINOR_MIN} to {MFDK_ABI_MAJOR}.{MFDK_ABI_MINOR}: \
         rebuild against this mfdk.h"
    ))
}

/// Refuses a domain whose execution class is not `class`, which the entry
/// point `call` runs.
fn hosts(rt: &Runtime, class: &str, call: &str) -> Result<(), mfdk_status> {
    match rt.domains.iter().find(|(_, c)| c != class) {
        Some((name, c)) if !offline() => {
            // A control domain never gets here: create refuses it.
            let host = if c == "hard-rt" {
                "mfdk_runtime_run"
            } else {
                "mfdk_runtime_run_pull"
            };
            refused(
                call,
                &format!("domain {name} is {c}, which {host} runs, not {call}"),
            );
            Err(MFDK_ERR_STATE)
        }
        _ => Ok(()),
    }
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_get_version(out: *mut mfdk_version) -> mfdk_status {
    let v = mfdk_version {
        struct_size: 0,
        abi_major: MFDK_ABI_MAJOR,
        abi_minor: MFDK_ABI_MINOR,
        version: concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast(),
    };
    // SAFETY: NULL or the caller's struct.
    if unsafe { decl::write(out, v) } {
        OK
    } else {
        MFDK_ERR_ARG
    }
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_runtime_create(
    config: *const mfdk_runtime_config,
    out: *mut *mut mfdk_runtime,
) -> mfdk_status {
    // SAFETY: NULL or the caller's struct.
    let Some(c) = (unsafe { decl::read(config) }) else {
        return MFDK_ERR_ARG;
    };
    if out.is_null() {
        return MFDK_ERR_ARG;
    }
    if let Err(why) = check_abi(c.abi_major, c.abi_minor) {
        refused("mfdk_runtime_create", &why);
        return MFDK_ERR_ABI;
    }
    // SAFETY: NULL or the caller's function table, which outlives the
    // runtime.
    let Some(table) = (unsafe { decl::read(c.function) }) else {
        return MFDK_ERR_ARG;
    };
    guard(|| {
        let domains = match hold(table) {
            Ok(bytes) => domains(&bytes),
            Err((status, e)) => {
                refused("mfdk_runtime_create", &e);
                return status;
            }
        };
        if let Some((name, _)) = domains.iter().find(|(_, c)| c == "control") {
            let control = format!("domain {name} is control, which no runtime call runs");
            refused("mfdk_runtime_create", &control);
            release();
            return MFDK_ERR_DESCRIBE;
        }
        take_signals();
        let rt = Runtime {
            ran: false,
            domains,
        };
        // SAFETY: out is not NULL and the caller's.
        unsafe { out.write(Box::into_raw(Box::new(rt)).cast()) };
        OK
    })
}

/// Blocks the signals the runtime takes, on this thread and every thread
/// it starts, so a stop requested before `mfdk_runtime_run` waits for it.
/// Ignores SIGPIPE, unless the program set an action for it, as a Rust
/// program starts: a write to a connection a peer closed then fails with
/// EPIPE instead of ending the process.
fn take_signals() {
    // SAFETY: `set` is initialised by sigemptyset and `pipe` by sigaction
    // before any other call reads them; pthread_sigmask copies `set`.
    unsafe {
        let mut set = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, s);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        let mut pipe = std::mem::zeroed::<libc::sigaction>();
        if libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut pipe) == 0
            && pipe.sa_sigaction == libc::SIG_DFL
        {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
    }
}

/// The code an exit code carries: every code the runtime ends with is
/// one byte.
fn code(exit: ExitCode) -> i32 {
    (0..=u8::MAX)
        .find(|c| ExitCode::from(*c) == exit)
        .map_or(1, i32::from)
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_runtime_run(
    rt: *mut mfdk_runtime,
    exit_code: *mut i32,
) -> mfdk_status {
    // SAFETY: NULL or a runtime of the library's.
    let Some(rt) = (unsafe { rt.cast::<Runtime>().as_mut() }) else {
        return MFDK_ERR_ARG;
    };
    if exit_code.is_null() {
        return MFDK_ERR_ARG;
    }
    if rt.ran {
        return MFDK_ERR_STATE;
    }
    if let Err(status) = hosts(rt, "hard-rt", "mfdk_runtime_run") {
        return status;
    }
    rt.ran = true;
    guard(|| {
        let exit = code(mfdk::run::<CFn>());
        // SAFETY: the caller's int32_t.
        unsafe { exit_code.write(exit) };
        OK
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_runtime_request_stop(rt: *mut mfdk_runtime) -> mfdk_status {
    if rt.is_null() {
        return MFDK_ERR_ARG;
    }
    // SAFETY: kill is async-signal-safe; the runtime takes SIGTERM as its
    // stop, and it is blocked since mfdk_runtime_create.
    unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
    OK
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_runtime_destroy(rt: *mut mfdk_runtime) {
    if rt.is_null() {
        return;
    }
    // SAFETY: the runtime came from mfdk_runtime_create.
    drop(unsafe { Box::from_raw(rt.cast::<Runtime>()) });
    release();
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_secret(
    name: *const c_char,
    key: *const c_char,
    buf: *mut u8,
    cap: usize,
    len: *mut usize,
) -> mfdk_status {
    if name.is_null() || key.is_null() || len.is_null() || (buf.is_null() && cap != 0) {
        return MFDK_ERR_ARG;
    }
    guard(|| {
        // SAFETY: the caller's NUL-terminated strings.
        let (name, key) = unsafe { (CStr::from_ptr(name), CStr::from_ptr(key)) };
        let (Ok(name), Ok(key)) = (name.to_str(), key.to_str()) else {
            return MFDK_ERR_ARG;
        };
        let Some(secret) = mfdk::secret(name, key) else {
            return MFDK_MISSING as mfdk_status;
        };
        let value = secret.expose();
        // SAFETY: the caller's size_t.
        unsafe { len.write(value.len()) };
        if cap < value.len() {
            return MFDK_ERR_SHORT;
        }
        if !value.is_empty() {
            // SAFETY: the caller passes cap bytes at buf, which value fits
            // in, so buf is not NULL, and they are not the library's.
            unsafe { std::ptr::copy_nonoverlapping(value.as_ptr(), buf, value.len()) };
        }
        OK
    })
}

// ---- ticks -----------------------------------------------------------------

/// The tick process received.
///
/// # Safety
/// `t` is the tick the library passed to process, during the call.
unsafe fn tick<'a>(t: *const mfdk_tick) -> Option<&'a mut CTick<'a, 'a>> {
    // SAFETY: as the caller's; the tick is the process call's, which no
    // other thread sees.
    unsafe { t.cast::<CTick<'a, 'a>>().cast_mut().as_mut() }
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_tick_get_info(
    t: *const mfdk_tick,
    out: *mut mfdk_tick_info,
) -> mfdk_status {
    // SAFETY: the tick process received.
    let Some(t) = (unsafe { tick(t) }) else {
        return MFDK_ERR_ARG;
    };
    let info = mfdk_tick_info {
        struct_size: 0,
        index: t.index,
        count: t.count,
        tai_ns: t.time,
    };
    // SAFETY: NULL or the caller's struct.
    if unsafe { decl::write(out, info) } {
        OK
    } else {
        MFDK_ERR_ARG
    }
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_tick_input(
    t: *mut mfdk_tick,
    input: mfdk_port,
    out: *mut mfdk_view,
) -> mfdk_status {
    guard(|| {
        // SAFETY: the tick process received.
        let Some(t) = (unsafe { tick(t) }) else {
            return MFDK_ERR_ARG;
        };
        let Some(read) = t.input(input) else {
            return MFDK_ERR_PORT;
        };
        let (bytes, status) = match read {
            Read::Ready(b) => (b, OK),
            Read::Filled(b) => (b, MFDK_FILLED as mfdk_status),
            Read::Missing => (&[][..], MFDK_MISSING as mfdk_status),
        };
        let (width, height) = t.input_frame(input);
        let view = mfdk_view {
            struct_size: 0,
            width,
            height,
            data: if bytes.is_empty() {
                std::ptr::null()
            } else {
                bytes.as_ptr()
            },
            len: bytes.len(),
        };
        // SAFETY: NULL or the caller's struct.
        if unsafe { decl::write(out, view) } {
            status
        } else {
            MFDK_ERR_ARG
        }
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_tick_output(
    t: *mut mfdk_tick,
    output: mfdk_port,
    out: *mut mfdk_slot,
) -> mfdk_status {
    guard(|| {
        // SAFETY: the tick process received.
        let Some(t) = (unsafe { tick(t) }) else {
            return MFDK_ERR_ARG;
        };
        let Some((data, len)) = t.output(output) else {
            return MFDK_ERR_PORT;
        };
        let (width, height) = t.output_frame(output);
        let slot = mfdk_slot {
            struct_size: 0,
            data,
            len,
            width,
            height,
        };
        // SAFETY: NULL or the caller's struct.
        if unsafe { decl::write(out, slot) } {
            OK
        } else {
            MFDK_ERR_ARG
        }
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_tick_input_state(
    t: *mut mfdk_tick,
    input: mfdk_port,
    out: *mut mfdk_input_state,
) -> mfdk_status {
    guard(|| {
        // SAFETY: the tick process received.
        let Some(t) = (unsafe { tick(t) }) else {
            return MFDK_ERR_ARG;
        };
        let Some(state) = t.input_state(input) else {
            return MFDK_ERR_PORT;
        };
        let (state, fill) = match state {
            InputState::Live => (MFDK_INPUT_LIVE, MFDK_FILL_DEFAULT),
            InputState::Filled(f) => (MFDK_INPUT_FILLED, decl::fill_code(f)),
            InputState::Absent => (MFDK_INPUT_ABSENT, MFDK_FILL_DEFAULT),
            // C cannot reach a family member, the only input an instance
            // can lack.
            InputState::Unbooked => (MFDK_INPUT_ABSENT, MFDK_FILL_DEFAULT),
        };
        let value = mfdk_input_state {
            struct_size: 0,
            state,
            fill,
        };
        // SAFETY: NULL or the caller's struct.
        if unsafe { decl::write(out, value) } {
            OK
        } else {
            MFDK_ERR_ARG
        }
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_tick_input_source(
    t: *mut mfdk_tick,
    input: mfdk_port,
    out: *mut mfdk_source,
) -> mfdk_status {
    guard(|| {
        // SAFETY: the tick process received.
        let Some(t) = (unsafe { tick(t) }) else {
            return MFDK_ERR_ARG;
        };
        let Some(source) = t.source(input) else {
            return MFDK_ERR_PORT;
        };
        let (value, status) = match source {
            Some(s) => (
                mfdk_source {
                    struct_size: 0,
                    flow: s.flow.as_ptr().cast(),
                    flow_len: s.flow.len(),
                    offset: s.offset,
                },
                OK,
            ),
            None => (
                mfdk_source {
                    struct_size: 0,
                    flow: std::ptr::null(),
                    flow_len: 0,
                    offset: 0,
                },
                MFDK_MISSING as mfdk_status,
            ),
        };
        // SAFETY: NULL or the caller's struct.
        if unsafe { decl::write(out, value) } {
            status
        } else {
            MFDK_ERR_ARG
        }
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_tick_input_samples(
    t: *mut mfdk_tick,
    input: mfdk_port,
    channel: u32,
    out: *mut mfdk_samples,
) -> mfdk_status {
    guard(|| {
        // SAFETY: the tick process received.
        let Some(t) = (unsafe { tick(t) }) else {
            return MFDK_ERR_ARG;
        };
        let Some(read) = t.input_samples(input, channel) else {
            return MFDK_ERR_PORT;
        };
        let ((channels, [a, b]), status) = match read {
            Read::Ready(v) => (v, OK),
            Read::Filled(v) => (v, MFDK_FILLED as mfdk_status),
            Read::Missing => (
                (0, [(std::ptr::null_mut(), 0); 2]),
                MFDK_MISSING as mfdk_status,
            ),
        };
        if status != MFDK_MISSING as mfdk_status && channel >= channels {
            return MFDK_ERR_ARG;
        }
        let value = mfdk_samples {
            struct_size: 0,
            channels,
            data0: a.0,
            len0: a.1,
            data1: b.0,
            len1: b.1,
        };
        // SAFETY: NULL or the caller's struct.
        if unsafe { decl::write(out, value) } {
            status
        } else {
            MFDK_ERR_ARG
        }
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_tick_output_samples(
    t: *mut mfdk_tick,
    output: mfdk_port,
    channel: u32,
    out: *mut mfdk_samples_mut,
) -> mfdk_status {
    guard(|| {
        // SAFETY: the tick process received.
        let Some(t) = (unsafe { tick(t) }) else {
            return MFDK_ERR_ARG;
        };
        let Some((channels, [a, b])) = t.output_samples(output, channel) else {
            return MFDK_ERR_PORT;
        };
        if channel >= channels {
            return MFDK_ERR_ARG;
        }
        let value = mfdk_samples_mut {
            struct_size: 0,
            channels,
            data0: a.0,
            len0: a.1,
            data1: b.0,
            len1: b.1,
        };
        // SAFETY: NULL or the caller's struct.
        if unsafe { decl::write(out, value) } {
            OK
        } else {
            MFDK_ERR_ARG
        }
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_tick_input_events(
    t: *mut mfdk_tick,
    input: mfdk_port,
    count: *mut u32,
) -> mfdk_status {
    guard(|| {
        // SAFETY: the tick process received.
        let Some(t) = (unsafe { tick(t) }) else {
            return MFDK_ERR_ARG;
        };
        if count.is_null() {
            return MFDK_ERR_ARG;
        }
        let Some(read) = t.input_events(input) else {
            return MFDK_ERR_PORT;
        };
        let (n, status) = match read {
            Read::Ready(e) => (e.len(), OK),
            Read::Filled(e) => (e.len(), MFDK_FILLED as mfdk_status),
            Read::Missing => (0, MFDK_MISSING as mfdk_status),
        };
        // SAFETY: the caller's uint32_t.
        unsafe { count.write(n as u32) };
        status
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_tick_input_event(
    t: *mut mfdk_tick,
    input: mfdk_port,
    index: u32,
    out: *mut mfdk_view,
) -> mfdk_status {
    guard(|| {
        // SAFETY: the tick process received.
        let Some(t) = (unsafe { tick(t) }) else {
            return MFDK_ERR_ARG;
        };
        let Some(read) = t.input_events(input) else {
            return MFDK_ERR_PORT;
        };
        let (Read::Ready(e) | Read::Filled(e)) = read else {
            return MFDK_MISSING as mfdk_status;
        };
        let Some(event) = e.events().nth(index as usize) else {
            return MFDK_ERR_ARG;
        };
        let view = mfdk_view {
            struct_size: 0,
            data: event.as_ptr(),
            len: event.len(),
            width: 0,
            height: 0,
        };
        // SAFETY: NULL or the caller's struct.
        if unsafe { decl::write(out, view) } {
            OK
        } else {
            MFDK_ERR_ARG
        }
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_tick_output_event(
    t: *mut mfdk_tick,
    output: mfdk_port,
    data: *const u8,
    len: usize,
) -> mfdk_status {
    guard(|| {
        // SAFETY: the tick process received.
        let Some(t) = (unsafe { tick(t) }) else {
            return MFDK_ERR_ARG;
        };
        if data.is_null() && len != 0 {
            return MFDK_ERR_ARG;
        }
        let event = if len == 0 {
            &[][..]
        } else {
            // SAFETY: the caller passes len bytes at data.
            unsafe { std::slice::from_raw_parts(data, len) }
        };
        match t.push_event(output, event) {
            None => MFDK_ERR_PORT,
            Some(Ok(())) => OK,
            Some(Err(_)) => MFDK_ERR_EVENT,
        }
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_tick_signal(t: *mut mfdk_tick) -> *mut std::ffi::c_void {
    // SAFETY: the tick process received.
    match unsafe { tick(t) } {
        Some(t) if t.decl.signal != 0 => t.signal.cast(),
        _ => std::ptr::null_mut(),
    }
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_tick_suspect(
    t: *mut mfdk_tick,
    reason: *const c_char,
) -> mfdk_status {
    // SAFETY: the tick process received.
    let Some(t) = (unsafe { tick(t) }) else {
        return MFDK_ERR_ARG;
    };
    if reason.is_null() {
        return MFDK_ERR_ARG;
    }
    // SAFETY: the caller passes a NUL-terminated string of static storage
    // duration, so the reference lives as long as the process.
    let reason: &'static CStr = unsafe { CStr::from_ptr(reason) };
    match reason.to_str() {
        Ok(r) => {
            t.suspect = Some(r);
            OK
        }
        Err(_) => MFDK_ERR_ARG,
    }
}

// ---- the pull host -------------------------------------------------------

/// What the `mfdk_pull_*` calls do, over a puller of any index math and
/// clock.
trait PullOps {
    fn next(&mut self) -> Result<(u64, bool), Stop>;
    fn run(&mut self) -> Option<Result<(), Stop>>;
    fn commit(&mut self) -> Option<Option<Fate>>;
    fn withhold(&mut self) -> Option<bool>;
    fn stop(&mut self, stop: Stop);
}

struct PullCtx<'p, 'a: 'p, 'd, 'l, M: IndexMath, C: Clock> {
    pull: *mut Puller<'a, 'd, 'l, CParams, M, C>,
    signal: &'p mut Signal<CFn>,
    /// The tick handed out, and whether process ran over it.
    tick: Option<(PullTick<'p, 'd, 'l, CParams, M, C>, bool)>,
    /// The last tick handed out.
    last: u64,
    stop: Option<Stop>,
}

impl<'p, 'a: 'p, M: IndexMath + Copy + Send + Sync, C: Clock> PullOps
    for PullCtx<'p, 'a, '_, '_, M, C>
{
    fn next(&mut self) -> Result<(u64, bool), Stop> {
        // The tick before is committed as it is dropped.
        self.tick = None;
        // SAFETY: the puller outlives the body, and no tick borrows it now.
        let pull: &'p mut Puller<'a, '_, '_, CParams, M, C> = unsafe { &mut *self.pull };
        let tick = pull.next_tick()?;
        let info = (tick.index(), tick.is_late());
        self.last = tick.index();
        self.tick = Some((tick, false));
        Ok(info)
    }

    fn run(&mut self) -> Option<Result<(), Stop>> {
        let (tick, ran) = self.tick.as_mut()?;
        *ran = true;
        let signal = &mut *self.signal;
        Some(tick.run(|t, p| signal.process(t, p)))
    }

    fn commit(&mut self) -> Option<Option<Fate>> {
        self.tick.take().map(|(tick, _)| tick.commit())
    }

    fn withhold(&mut self) -> Option<bool> {
        match self.tick.as_ref()? {
            (_, true) => Some(false),
            (_, false) => {
                // Unrun, it is the clock thread's to withhold.
                self.tick = None;
                Some(true)
            }
        }
    }

    fn stop(&mut self, stop: Stop) {
        self.stop.get_or_insert(stop);
    }
}

/// Runs the C loop `body` over a puller: the pull host's body for a C
/// function, which also the lane tests drive.
///
/// # Safety
/// `body` is the C function's loop, and `user` what it takes.
#[doc(hidden)]
pub unsafe fn pull_body<M, C>(
    pull: &mut Puller<'_, '_, '_, CParams, M, C>,
    signal: &mut Signal<CFn>,
    body: mfdk_pull_body,
    user: *mut std::ffi::c_void,
) -> Result<(), Stop>
where
    M: IndexMath + Copy + Send + Sync,
    C: Clock,
{
    let Some(body) = body else {
        return Ok(());
    };
    let mut ctx = PullCtx {
        pull,
        signal,
        tick: None,
        last: 0,
        stop: None,
    };
    let mut ops: &mut dyn PullOps = &mut ctx;
    // SAFETY: body takes its user pointer and the handle, which the
    // mfdk_pull_* calls cast back while body runs.
    let status = unsafe { body(user, (&raw mut ops).cast::<mfdk_pull>()) };
    // The tick still handed out commits as it drops.
    ctx.tick = None;
    match ctx.stop {
        Some(stop) => Err(stop),
        None if status != MFDK_OK as mfdk_status => Err(Stop::Fault { tick: ctx.last }),
        None => Ok(()),
    }
}

/// The handle body received.
///
/// # Safety
/// `p` is the handle the library passed to body, while body runs.
unsafe fn pull<'x>(p: *mut mfdk_pull) -> Option<&'x mut dyn PullOps> {
    // SAFETY: as the caller's: p points to the body's `&mut dyn PullOps`.
    unsafe { p.cast::<&'x mut dyn PullOps>().as_mut() }.map(|ops| &mut **ops)
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_pull_next(
    p: *mut mfdk_pull,
    out: *mut mfdk_pull_info,
) -> mfdk_status {
    guard(|| {
        // SAFETY: the handle body received.
        let Some(p) = (unsafe { pull(p) }) else {
            return MFDK_ERR_ARG;
        };
        // Checked before a tick is taken.
        // SAFETY: NULL or the caller's struct.
        if unsafe { decl::read(out) }.is_none() {
            return MFDK_ERR_ARG;
        }
        match p.next() {
            Ok((index, late)) => {
                let info = mfdk_pull_info {
                    struct_size: 0,
                    index,
                    late,
                };
                // SAFETY: the caller's struct, checked above.
                unsafe { decl::write(out, info) };
                OK
            }
            Err(stop) => {
                p.stop(stop);
                MFDK_STOPPED as mfdk_status
            }
        }
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_pull_run(p: *mut mfdk_pull) -> mfdk_status {
    guard(|| {
        // SAFETY: the handle body received.
        let Some(p) = (unsafe { pull(p) }) else {
            return MFDK_ERR_ARG;
        };
        match p.run() {
            None => MFDK_ERR_STATE,
            Some(Ok(())) => OK,
            Some(Err(stop)) => {
                p.stop(stop);
                MFDK_STOPPED as mfdk_status
            }
        }
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_pull_commit(p: *mut mfdk_pull, out: *mut mfdk_fate) -> mfdk_status {
    guard(|| {
        // SAFETY: the handle body received.
        let Some(p) = (unsafe { pull(p) }) else {
            return MFDK_ERR_ARG;
        };
        let Some(fate) = p.commit() else {
            return MFDK_ERR_STATE;
        };
        let fate = match fate {
            None => MFDK_FATE_PENDING,
            Some(Fate::Committed) => MFDK_FATE_COMMITTED,
            Some(Fate::Late) => MFDK_FATE_LATE,
            Some(Fate::Invalid) => MFDK_FATE_INVALID,
            Some(Fate::Filled(_)) => MFDK_FATE_FILLED,
            Some(Fate::Withheld(_)) => MFDK_FATE_WITHHELD,
        };
        if !out.is_null() {
            // SAFETY: the caller's mfdk_fate.
            unsafe { out.write(fate) };
        }
        OK
    })
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_pull_withhold(p: *mut mfdk_pull) -> mfdk_status {
    guard(|| {
        // SAFETY: the handle body received.
        let Some(p) = (unsafe { pull(p) }) else {
            return MFDK_ERR_ARG;
        };
        match p.withhold() {
            None | Some(false) => MFDK_ERR_STATE,
            Some(true) => OK,
        }
    })
}

/// The user pointer, sent to the pull thread with body.
struct User(*mut std::ffi::c_void);

// SAFETY: the header says body runs on the pull thread with it; the
// author's code keeps to that.
unsafe impl Send for User {}

impl User {
    fn get(&self) -> *mut std::ffi::c_void {
        self.0
    }
}

/// # Safety
/// See `mfdk.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_runtime_run_pull(
    rt: *mut mfdk_runtime,
    body: mfdk_pull_body,
    user: *mut std::ffi::c_void,
    exit_code: *mut i32,
) -> mfdk_status {
    // SAFETY: NULL or a runtime of the library's.
    let Some(rt) = (unsafe { rt.cast::<Runtime>().as_mut() }) else {
        return MFDK_ERR_ARG;
    };
    if exit_code.is_null() || body.is_none() {
        return MFDK_ERR_ARG;
    }
    if rt.ran {
        return MFDK_ERR_STATE;
    }
    if let Err(status) = hosts(rt, "soft-rt-pull", "mfdk_runtime_run_pull") {
        return status;
    }
    rt.ran = true;
    let user = User(user);
    guard(move || {
        let exit = code(mfdk::run_pull::<CFn, _>(move |pull, signal| {
            // SAFETY: the caller's loop and user pointer.
            unsafe { pull_body(pull, signal, body, user.get()) }
        }));
        // SAFETY: the caller's int32_t.
        unsafe { exit_code.write(exit) };
        OK
    })
}

/// Each function of the header is defined here with the type the header
/// declares: bindgen's declaration from `mfdk.h` and the definition here
/// coerce to one function pointer type, or this does not compile.
#[allow(dead_code)]
fn signatures_match_the_header() {
    macro_rules! same {
        ($($f:ident),* $(,)?) => {{$(
            let _ = [bindings::$f, $f];
        )*}};
    }
    use decl::*;
    // Every function bindgen found in the header, as build.rs lists them.
    include!(concat!(env!("OUT_DIR"), "/signatures.rs"));
}

#[cfg(test)]
#[path = "../../mfdk-obs/tests/common/logged.rs"]
mod logged;

#[cfg(test)]
mod tests {
    use super::logged::logged;
    use super::*;

    use std::sync::Mutex;

    use mfdk::golden;
    use mfdk::test::{Harness, Synth};
    use mfdk::{Commands, Data, In, Out};
    use mfdk_example_timecode::TcGen;

    #[link(name = "mfdk_c_fixture", kind = "static")]
    unsafe extern "C" {
        static tcgen: mfdk_function;
        static fx_copy: mfdk_function;
        static fx_events: mfdk_function;
        static fx_dev: mfdk_function;
        static mut fx_dev_log: [c_char; 256];
        static mut fx_dev_mode: i32;
        static fx_dev_allocs: i32;
        static fx_dev_releases: i32;
        static fx_dev_bad_ext: mfdk_status;
        static fx_pin: mfdk_function;
        static mut fx_pin_version: *const c_char;
        static mut fx_pin_neutral: i32;
        static mut fx_pin_old: i32;
    }

    /// The declaration is the process's: one test holds it at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    // A content-affecting C extension is pinned by the version it declares:
    // the lock records it, the key carries it, so a new version moves the
    // key, and one that declares no version is refused at start. A minor-3
    // table ends before the version, so whatever follows it in memory is
    // not read: content-neutral it starts unpinned, content-affecting it is
    // refused.
    #[test]
    fn a_c_extension_is_pinned_by_its_version() {
        use mfdk_describe::descriptor::{check_lock, lock, pins};
        let key_at = |version: Option<&'static CStr>, neutral: bool, old: bool| {
            // SAFETY: the fixture's describe reads them while the test, one
            // at a time, declares the table.
            unsafe {
                (&raw mut fx_pin_version).write(version.map_or(std::ptr::null(), CStr::as_ptr));
                (&raw mut fx_pin_neutral).write(neutral.into());
                (&raw mut fx_pin_old).write(old.into());
            };
            // SAFETY: the fixture's table is a static the C code initialises.
            declared(unsafe { fx_pin }, || {
                let bytes = descriptor_bytes().unwrap();
                let extensions = ::mfdk_runtime::start::extensions::<CFn>();
                let pins = pins(&extensions, std::path::Path::new(".")).unwrap();
                let locked = jcs::to_vec(&lock(&bytes, &pins).unwrap()).unwrap();
                assert_eq!(check_lock(&locked, &bytes).unwrap(), pins);
                let descriptor: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                let key =
                    ::mfdk_runtime::start::identity(&descriptor, &serde_json::json!({}), &pins);
                key.map(|(key, _)| (key, pins))
            })
        };
        let (first, pins) = key_at(Some(c"1.0.0"), false, false).unwrap();
        assert_eq!(pins["pinned"].version, "1.0.0");
        assert_eq!(pins["pinned"].digest, None);
        let (next, _) = key_at(Some(c"1.0.1"), false, false).unwrap();
        assert_ne!(next, first);
        let (_, pins) = key_at(Some(c"1.0.0"), true, true).unwrap();
        assert!(pins.is_empty(), "{pins:?}");
        for old in [false, true] {
            let Err(e) = key_at(old.then_some(c"1.0.0"), false, old) else {
                panic!("an unversioned content-affecting extension started");
            };
            assert_eq!(e.code, 78);
            assert!(
                e.message.contains("pinned declares no version"),
                "{}",
                e.message
            );
        }
    }

    /// Runs `f` with `table` declared.
    fn declared<R>(table: mfdk_function, f: impl FnOnce() -> R) -> R {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        declare(table).expect("the fixture declares");
        let r = f();
        decl::set_current(None);
        r
    }

    // The C generator, run through C reduce, derive and process and the
    // C struct codec, computes the Rust generator's golden rows, and
    // those are the committed ones.
    #[test]
    fn the_c_timecode_generator_computes_the_rust_rows() {
        let golden = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/timecode/tests/golden"
        );
        for name in ["jam-at-100", "time-of-day-5994"] {
            let scenario = std::fs::read(format!("{golden}/{name}.json")).unwrap();
            let rust = golden::row::<TcGen>(name, &scenario, &mfdk_time::Harness).unwrap();
            // SAFETY: the fixture's table is a static the C code initialises.
            let table = unsafe { tcgen };
            let c = declared(table, || {
                golden::row::<CFn>(name, &scenario, &mfdk_time::Harness)
            });
            assert_eq!(c.unwrap(), rust, "{name}");
            let rows = std::fs::read(format!("{golden}/{name}.rows.json")).unwrap();
            let rows: serde_json::Value = serde_json::from_slice(&rows).unwrap();
            let row =
                rows.as_array().unwrap().iter().find(|row| {
                    row["computeVersion"] == <TcGen as mfdk::Function>::COMPUTE_VERSION
                });
            let row = row.expect("a row at the compute version");
            assert_eq!(row["state"], rust.state.as_str(), "{name}");
            assert_eq!(
                row["outputs"]["timecode"],
                rust.outputs["timecode"].as_str(),
                "{name}"
            );
        }
    }

    // The C generator writes the Rust generator's labels at each counting:
    // around a present-day midnight, the minutes after it and the next
    // midnight, which falls inside a pair at 59.94, and around a jam's wrap.
    #[test]
    fn the_c_timecode_generator_labels_as_the_rust_one() {
        // 2027-01-01 00:00 UTC, 37 s behind TAI.
        const MIDNIGHT: u64 = 1_798_761_600 + 37;
        // SAFETY: the fixture's table is a static the C code initialises.
        let table = unsafe { tcgen };
        for (n, d) in [(25, 1), (30_000, 1_001), (50, 1), (60_000, 1_001)] {
            for drop_frame in [false, true] {
                for s in [0, 60, 600, 86_400] {
                    let at = ((MIDNIGHT + s) * n).div_ceil(d);
                    let scenario = serde_json::json!({
                        "range": [at - 8, at + 16],
                        "config": {
                            "grain_rate": {"numerator": n, "denominator": d},
                            "drop_frame": drop_frame,
                        },
                        "commands": [{"at": at + 8, "jam": {"tc_frames": 60 * n.div_ceil(d) - 4}}],
                    });
                    let scenario = scenario.to_string();
                    let rust = golden::row::<TcGen>("t", scenario.as_bytes(), &mfdk_time::Harness);
                    let c = declared(table, || {
                        golden::row::<CFn>("t", scenario.as_bytes(), &mfdk_time::Harness)
                    });
                    assert_eq!(c.unwrap(), rust.unwrap(), "{scenario}");
                }
            }
        }
    }

    // The input calls and the apply context reach the core: the C function
    // copies its index-stamp input, reads it live, and records the apply
    // point of its command.
    #[test]
    fn the_input_and_apply_calls_reach_the_core() {
        // SAFETY: the fixture's table is a static the C code initialises.
        let table = unsafe { fx_copy };
        let run = declared(table, || {
            let mut h = Harness::<CFn>::new().input(In::<Data>::new("in"), Synth::IndexStamp);
            let mark = function::CCommand::from_args("mark", &serde_json::json!({}));
            h.command_at(3, mark.unwrap().unwrap());
            h.run(0..8)
        });
        let i32_at = |g: &[u8], at: usize| i32::from_le_bytes(g[at..at + 4].try_into().unwrap());
        let u64_at = |g: &[u8], at: usize| u64::from_le_bytes(g[at..at + 8].try_into().unwrap());
        for i in 0..8 {
            let g = run.data(Out::<Data>::new("out"), i);
            assert_eq!(u64_at(g, 0), i, "tick {i}");
            assert_eq!(i32_at(g, 8), OK, "tick {i}");
            // A synthesised input has no flow, so no source.
            assert_eq!(i32_at(g, 12), MFDK_MISSING as mfdk_status, "tick {i}");
            assert_eq!(i32_at(g, 16), OK, "tick {i}");
            assert_eq!(i32_at(g, 20), MFDK_INPUT_LIVE as i32, "tick {i}");
            // The command applies at 3, where 100 ms hold five ticks of
            // 50/1.
            let marked = if i < 3 { (0, 0) } else { (3, 5) };
            assert_eq!((u64_at(g, 24), u64_at(g, 32)), marked, "tick {i}");
        }
    }

    // A panic while a function is declared leaves none held: the next one
    // declares.
    #[test]
    fn a_panic_while_declaring_leaves_no_function_held() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let panicked = guard(|| {
            let _ = held(|| panic!("a declaration that panics"));
            OK
        });
        assert_eq!(panicked, MFDK_ERR_PANIC);
        // SAFETY: the fixture's table is a static the C code initialises.
        let next = hold(unsafe { fx_events });
        release();
        assert!(next.is_ok(), "{next:?}");
    }

    #[test]
    fn exit_codes_pass_through() {
        for c in [0, 1, 70, 73, 75, 78] {
            assert_eq!(code(ExitCode::from(c)), i32::from(c));
        }
    }

    #[test]
    fn a_short_struct_reads_zero_beyond_its_size() {
        let mut v = mfdk_version {
            struct_size: std::mem::offset_of!(mfdk_version, abi_minor) as u32,
            abi_major: 3,
            abi_minor: 4,
            version: std::ptr::null(),
        };
        // SAFETY: v is a whole mfdk_version.
        let read = unsafe { decl::read(&raw const v) }.unwrap();
        assert_eq!((read.abi_major, read.abi_minor), (3, 0));
        v.struct_size = 2;
        // SAFETY: as above.
        assert!(unsafe { decl::read(&raw const v) }.is_none());
    }

    // The pull host refuses a hard-rt function before its body runs, as
    // mfdk_runtime_run refuses a soft-rt-pull one.
    #[test]
    fn run_pull_refuses_a_hard_rt_domain() {
        if let Some(log) = logged("tests::run_pull_refuses_a_hard_rt_domain") {
            let reason =
                "domain d is hard-rt, which mfdk_runtime_run runs, not mfdk_runtime_run_pull";
            let refused = serde_json::json!({
                "msg": reason, "call": "mfdk_runtime_run_pull", "reason": reason,
            });
            assert_eq!(log.of("c_abi.refused"), [refused]);
            return;
        }
        unsafe extern "C" fn body(_: *mut std::ffi::c_void, _: *mut mfdk_pull) -> mfdk_status {
            panic!("the body of a refused run");
        }
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let config = mfdk_runtime_config {
            struct_size: size_of::<mfdk_runtime_config>() as u32,
            abi_major: MFDK_ABI_MAJOR,
            abi_minor: MFDK_ABI_MINOR,
            function: &raw const fx_events,
        };
        let mut rt = std::ptr::null_mut();
        let mut code = 0;
        // SAFETY: the config and the out pointers are live locals, and
        // the runtime is destroyed before they go.
        unsafe {
            assert_eq!(mfdk_runtime_create(&config, &mut rt), OK);
            let status = mfdk_runtime_run_pull(rt, Some(body), std::ptr::null_mut(), &mut code);
            mfdk_runtime_destroy(rt);
            assert_eq!(status, MFDK_ERR_STATE);
        }
    }

    // A C extension runs as the runtime runs a Rust one: its hooks in
    // order around the ticks, its absent device as exit 75 or 78 and its
    // staging hook as the buffers' source. The device and the extension reach the descriptor,
    // and a table built against another ABI major is refused.
    #[test]
    fn a_c_extension_and_device_reach_the_runtime() {
        use ::mfdk_runtime::ext::{DEADLINES, start};
        // SAFETY: the fixture's log, which only its hooks and this test
        // touch, one at a time.
        let log = || {
            unsafe { CStr::from_ptr((&raw const fx_dev_log).cast()) }
                .to_str()
                .unwrap()
                .to_owned()
        };
        // SAFETY: as above.
        let clear = || unsafe { (&raw mut fx_dev_log).cast::<c_char>().write(0) };
        // SAFETY: the fixture's table is a static the C code initialises.
        let table = unsafe { fx_dev };
        declared(table, || {
            let descriptor: serde_json::Value =
                serde_json::from_slice(&descriptor_bytes().unwrap()).unwrap();
            assert_eq!(
                descriptor["components"][0]["devices"],
                serde_json::json!([{"backend": {"bitstream": {"digest": "sha256:00"}},
                    "count": 1, "resource": "example.com/fpga"}])
            );
            assert_eq!(
                descriptor["extensions"],
                serde_json::json!([{"contentAffecting": false, "name": "cext"}])
            );
            // SAFETY: a status the fixture's describe wrote.
            assert_eq!(unsafe { fx_dev_bad_ext }, MFDK_ERR_ABI);

            let extensions = ::mfdk_runtime::start::extensions::<CFn>();
            for (mode, code, why) in [(1, 75, "not up yet"), (2, 78, "no such device")] {
                clear();
                // SAFETY: as for the log.
                unsafe { (&raw mut fx_dev_mode).write(mode) };
                let Err(exit) = start(&extensions, &DEADLINES) else {
                    panic!("mode {mode} started");
                };
                assert_eq!(exit.code, code, "{}", exit.message);
                assert_eq!(exit.message, format!("extension cext: provision: {why}"));
                assert_eq!(log(), "configure;provision;");
            }
            clear();
            // SAFETY: as for the log.
            unsafe { (&raw mut fx_dev_mode).write(0) };
            let mut started = start(&extensions, &DEADLINES).unwrap();
            assert_eq!(log(), "configure;provision;contribute;start;");
            started.drain("signal", std::time::Duration::from_secs(1));
            started.stop().unwrap();
            assert_eq!(log(), "configure;provision;contribute;start;drain;stop;");

            let mut r = mfdk::ext::Registry::default();
            extensions[0].hooks_of().unwrap().contribute(&mut r);
            let mut bufs = mfdk_mxl::write::staging_buffers(r.staging_alloc(), 2, 64).unwrap();
            bufs[0][63] = 1;
            assert!(bufs.iter().all(|b| b.len() == 64));
            // SAFETY: counters only the fixture's hook writes, on this
            // thread.
            let counts = || unsafe { (fx_dev_allocs, fx_dev_releases) };
            assert_eq!(counts(), (2, 0));
            drop(bufs);
            assert_eq!(counts(), (2, 2));
        });
    }
}
