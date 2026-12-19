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
#[doc(hidden)]
pub mod function;

use std::ffi::c_char;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mfdk::{ApplyCtx, Domain, InputState, Read};
use mfdk_describe::descriptor::descriptor;
use mfdk_describe::jcs;
use mfdk_obs::log::{events, log};

use crate::bindings::*;
use crate::decl::Decl;
use crate::function::{CConfig, CFn, CTick};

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

/// Declares `table`, checks it as the descriptor does, and leaves it in
/// force.
fn declare(table: mfdk_function) -> Result<Vec<u8>, String> {
    let decl = Arc::new(decl::declare(table)?);
    decl::set_current(Some(decl));
    let bytes = descriptor_bytes();
    if bytes.is_err() {
        decl::set_current(None);
    }
    bytes
}

/// Declares `table` as the process's one function, for the runtime or
/// another caller such as the C harness, until [`release`], and returns
/// its descriptor bytes.
#[doc(hidden)]
pub fn hold(table: mfdk_function) -> Result<Vec<u8>, (mfdk_status, String)> {
    if RUNTIME.swap(true, Ordering::AcqRel) {
        return Err((MFDK_ERR_STATE, "a runtime exists".into()));
    }
    declare(table).map_err(|e| {
        RUNTIME.store(false, Ordering::Release);
        (MFDK_ERR_DESCRIBE, e)
    })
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
    guard(|| {
        if RUNTIME.swap(true, Ordering::AcqRel) {
            return MFDK_ERR_STATE;
        }
        let result = declare(table);
        decl::set_current(None);
        RUNTIME.store(false, Ordering::Release);
        match result {
            Ok(bytes) => {
                out.0 = bytes;
                OK
            }
            Err(e) => {
                out.0 = e.into_bytes();
                MFDK_ERR_DESCRIBE
            }
        }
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

/// Whether the process runs golden mode or prints the descriptor, which
/// both entry points do for a function of any execution class.
fn offline() -> bool {
    matches!(
        std::env::args().nth(1).as_deref(),
        Some("--mfdk-golden" | "--mfdk-describe")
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

/// Refuses a domain whose execution class is not `class`, which the entry
/// point `call` runs.
fn hosts(rt: &Runtime, class: &str, call: &str) -> Result<(), mfdk_status> {
    match rt.domains.iter().find(|(_, c)| c != class) {
        Some((name, c)) if !offline() => {
            refused(
                call,
                &format!("domain {name} is {c}, and {call} runs {class} only"),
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
    if c.abi_major != MFDK_ABI_MAJOR || c.abi_minor > MFDK_ABI_MINOR {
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
        let view = mfdk_view {
            struct_size: 0,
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
        let slot = mfdk_slot {
            struct_size: 0,
            data,
            len,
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
        let fill = |f: mfdk::Fill| match f {
            mfdk::Fill::None => MFDK_FILL_NONE,
            mfdk::Fill::Repeat => MFDK_FILL_REPEAT,
            mfdk::Fill::Black => MFDK_FILL_BLACK,
            mfdk::Fill::Empty => MFDK_FILL_EMPTY,
            mfdk::Fill::Silence | mfdk::Fill::Constant => MFDK_FILL_DEFAULT,
        };
        let (state, fill) = match state {
            InputState::Live => (MFDK_INPUT_LIVE, MFDK_FILL_DEFAULT),
            InputState::Filled(f) => (MFDK_INPUT_FILLED, fill(f)),
            InputState::Absent => (MFDK_INPUT_ABSENT, MFDK_FILL_DEFAULT),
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
mod tests {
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
    }

    /// The declaration is the process's: one test holds it at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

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
            assert_eq!(rows[0]["state"], rust.state.as_str(), "{name}");
            assert_eq!(
                rows[0]["outputs"]["timecode"],
                rust.outputs["timecode"].as_str(),
                "{name}"
            );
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
}
