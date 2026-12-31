//! The C harness: `include/mfdk_harness.h` over [`mfdk::test::Harness`],
//! built as `libmfdk_harness.a`. The archive also holds the C ABI of
//! `mfdk-c` and the pinned libm of `mfdk-libm`, so a C test links it
//! alone.

use std::ffi::{CStr, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};

use mfdk::test::{Harness, Run, Synth};
use mfdk::{Commands, Data, In, Out, Outcome, Vocabulary};
use mfdk_c::bindings::*;
use mfdk_c::function::{CCommand, CConfig, CFn};
use mfdk_c::{Buf, check_abi, decl, guard, hold, release};
use mfdk_describe::jcs;
// The archive defines the pinned libm's functions.
use mfdk_libm as _;

/// `mfdk_harness`.
pub struct CHarness(Harness<CFn>);

/// `mfdk_harness_result`: a run and the output names it was made with.
pub struct CRun {
    run: Run,
    outputs: Vec<&'static str>,
}

/// Puts `reason` into `error`, if there is one, and returns `status`.
///
/// # Safety
/// `error` is NULL or a buffer of the library's.
unsafe fn fail(error: *mut mfdk_buf, status: mfdk_status, reason: String) -> mfdk_status {
    // SAFETY: as the caller's.
    if let Some(buf) = unsafe { error.cast::<Buf>().as_mut() } {
        buf.0 = reason.into_bytes();
    }
    status
}

/// The text of a C string, NULL for `default`.
///
/// # Safety
/// `p` is NULL or NUL-terminated.
unsafe fn json(p: *const c_char, default: &str) -> Result<&str, String> {
    if p.is_null() {
        return Ok(default);
    }
    // SAFETY: as the caller's.
    unsafe { CStr::from_ptr(p) }
        .to_str()
        .map_err(|_| "the JSON is not UTF-8".into())
}

/// # Safety
/// See `mfdk_harness.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_harness_new(
    abi_major: u32,
    abi_minor: u32,
    func: *const mfdk_function,
    config_json: *const c_char,
    error: *mut mfdk_buf,
    out: *mut *mut CHarness,
) -> mfdk_status {
    if let Err(why) = check_abi(abi_major, abi_minor) {
        // SAFETY: NULL or a buffer, as the caller promises.
        return unsafe { fail(error, MFDK_ERR_ABI, why) };
    }
    // SAFETY: NULL or the caller's function table.
    let Some(table) = (unsafe { decl::read(func) }) else {
        return MFDK_ERR_ARG;
    };
    if out.is_null() {
        return MFDK_ERR_ARG;
    }
    guard(|| {
        if let Err((status, e)) = hold(table) {
            // SAFETY: the caller's buffer or NULL.
            return unsafe { fail(error, status, e) };
        }
        // SAFETY: NULL or the caller's string.
        let config = unsafe { json(config_json, "{}") }.and_then(|j| {
            let value: serde_json::Value = serde_json::from_str(j).map_err(|e| e.to_string())?;
            let canonical = jcs::to_vec(&value).map_err(|e| e.to_string())?;
            CConfig::decode(&canonical).map_err(|e| e.to_string())
        });
        match config {
            Ok(config) => {
                let h = Box::new(CHarness(Harness::with_config(config)));
                // SAFETY: out is not NULL and the caller's.
                unsafe { out.write(Box::into_raw(h)) };
                MFDK_OK as mfdk_status
            }
            Err(e) => {
                release();
                // SAFETY: the caller's buffer or NULL.
                unsafe { fail(error, MFDK_ERR_ARG, e) }
            }
        }
    })
}

/// # Safety
/// See `mfdk_harness.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_harness_free(h: *mut CHarness) {
    if !h.is_null() {
        // SAFETY: the harness came from mfdk_harness_new.
        drop(unsafe { Box::from_raw(h) });
        release();
    }
}

/// # Safety
/// See `mfdk_harness.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_harness_input(h: *mut CHarness, input: mfdk_port) -> mfdk_status {
    // SAFETY: NULL or a harness of the library's.
    let Some(h) = (unsafe { h.as_mut() }) else {
        return MFDK_ERR_ARG;
    };
    guard(|| {
        let Some(name) = decl::current().inputs.get(input as usize).copied() else {
            return MFDK_ERR_PORT;
        };
        let harness = std::mem::take(&mut h.0);
        h.0 = harness.input(In::<Data>::new(name), Synth::IndexStamp);
        MFDK_OK as mfdk_status
    })
}

/// # Safety
/// See `mfdk_harness.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_harness_command_at(
    h: *mut CHarness,
    index: u64,
    name: *const c_char,
    args_json: *const c_char,
    error: *mut mfdk_buf,
) -> mfdk_status {
    // SAFETY: NULL or a harness of the library's.
    let Some(h) = (unsafe { h.as_mut() }) else {
        return MFDK_ERR_ARG;
    };
    guard(|| {
        // SAFETY: NULL or the caller's strings.
        let parsed = unsafe { json(name, "").and_then(|n| Ok((n, json(args_json, "{}")?))) }
            .and_then(|(n, args)| {
                let args = serde_json::from_str(args).map_err(|e| e.to_string())?;
                CCommand::from_args(n, &args)
                    .ok_or_else(|| format!("no command {n}"))?
                    .map_err(|e| e.to_string())
            });
        match parsed {
            Ok(cmd) => {
                h.0.command_at(index, cmd);
                MFDK_OK as mfdk_status
            }
            // SAFETY: the caller's buffer or NULL.
            Err(e) => unsafe { fail(error, MFDK_ERR_ARG, e) },
        }
    })
}

/// # Safety
/// See `mfdk_harness.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_harness_run(
    h: *const CHarness,
    start: u64,
    end: u64,
    error: *mut mfdk_buf,
    out: *mut *mut CRun,
) -> mfdk_status {
    // SAFETY: NULL or a harness of the library's.
    let Some(h) = (unsafe { h.as_ref() }) else {
        return MFDK_ERR_ARG;
    };
    if out.is_null() || end < start {
        return MFDK_ERR_ARG;
    }
    match catch_unwind(AssertUnwindSafe(|| h.0.run(start..end))) {
        Ok(run) => {
            let outputs = decl::current().outputs.clone();
            let run = Box::new(CRun { run, outputs });
            // SAFETY: out is not NULL and the caller's.
            unsafe { out.write(Box::into_raw(run)) };
            MFDK_OK as mfdk_status
        }
        Err(panic) => {
            let reason = panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            // SAFETY: the caller's buffer or NULL.
            unsafe { fail(error, MFDK_ERR_PANIC, reason) }
        }
    }
}

/// # Safety
/// See `mfdk_harness.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_harness_result_free(run: *mut CRun) {
    if !run.is_null() {
        // SAFETY: the run came from mfdk_harness_run.
        drop(unsafe { Box::from_raw(run) });
    }
}

/// # Safety
/// See `mfdk_harness.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_harness_outcome(
    run: *const CRun,
    index: u64,
    out: *mut mfdk_outcome,
) -> mfdk_status {
    // SAFETY: NULL or a run of the library's.
    let (Some(run), false) = (unsafe { run.as_ref() }, out.is_null()) else {
        return MFDK_ERR_ARG;
    };
    let outcome = match run.run.outcome(index) {
        Some(Outcome::Write) => MFDK_WRITE,
        Some(Outcome::Invalid) => MFDK_INVALID,
        Some(Outcome::Suspect(_)) => MFDK_SUSPECT,
        None => return MFDK_MISSING as mfdk_status,
    };
    // SAFETY: out is not NULL and the caller's.
    unsafe { out.write(outcome) };
    MFDK_OK as mfdk_status
}

/// # Safety
/// See `mfdk_harness.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mfdk_harness_data(
    run: *const CRun,
    output: mfdk_port,
    index: u64,
    out: *mut mfdk_view,
) -> mfdk_status {
    // SAFETY: NULL or a run of the library's.
    let Some(run) = (unsafe { run.as_ref() }) else {
        return MFDK_ERR_ARG;
    };
    let Some(name) = run.outputs.get(output as usize).copied() else {
        return MFDK_ERR_PORT;
    };
    if run.run.outcome(index).is_none() {
        return MFDK_MISSING as mfdk_status;
    }
    let Ok(bytes) = catch_unwind(|| run.run.data(Out::<Data>::new(name), index)) else {
        return MFDK_MISSING as mfdk_status;
    };
    let view = mfdk_view {
        struct_size: 0,
        data: bytes.as_ptr(),
        len: bytes.len(),
        width: 0,
        height: 0,
    };
    // SAFETY: NULL or the caller's struct.
    if unsafe { decl::write(out, view) } {
        MFDK_OK as mfdk_status
    } else {
        MFDK_ERR_ARG
    }
}
