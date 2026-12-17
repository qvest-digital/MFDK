//! Loads the libmxl of a domain runtime built from `domain-runtime/`. The
//! test needs one, so it is ignored unless run with `--ignored` and
//! `MFDK_DOMAIN_RUNTIME` set to the runtime's prefix (`.../opt/mxl`).

use std::ffi::{CStr, CString};
use std::path::PathBuf;
use std::{env, fs, process};

use mxl_sys::{LIBMXL_COMMIT, LIBMXL_TAG, Libmxl, MXL_STATUS_OK, mxlVersionType};

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_domain_runtime_is_the_pinned_libmxl() {
    let prefix = PathBuf::from(
        env::var_os("MFDK_DOMAIN_RUNTIME").expect("MFDK_DOMAIN_RUNTIME names the runtime's prefix"),
    );

    // SAFETY: the path names libmxl, whose initialisers need nothing from
    // the caller.
    let libmxl = unsafe { Libmxl::new(prefix.join("lib/libmxl.so.1")) }.expect("libmxl loads");

    let mut version = mxlVersionType::default();
    // SAFETY: `version` is a valid, writable mxlVersionType.
    assert_eq!(unsafe { libmxl.mxlGetVersion(&mut version) }, MXL_STATUS_OK);
    let release = format!("v{}.{}.{}", version.major, version.minor, version.bugfix);
    assert_eq!(release, LIBMXL_TAG);
    // SAFETY: libmxl sets `full` to a NUL-terminated string it owns for its
    // lifetime.
    let full = unsafe { CStr::from_ptr(version.full) }.to_string_lossy();
    let commit = format!(" g{}", &LIBMXL_COMMIT[..12]);
    assert!(
        full.ends_with(&commit),
        "full version {full:?} is not of commit {LIBMXL_COMMIT}"
    );

    let domain = env::temp_dir().join(format!("mxl-sys-domain-{}", process::id()));
    fs::create_dir_all(&domain).unwrap();
    let path = CString::new(domain.to_str().unwrap()).unwrap();
    // SAFETY: both arguments are NUL-terminated strings that outlive the call.
    let instance = unsafe { libmxl.mxlCreateInstance(path.as_ptr(), c"".as_ptr()) };
    assert!(!instance.is_null(), "no instance on {}", domain.display());
    // SAFETY: `instance` came from mxlCreateInstance and is destroyed once.
    assert_eq!(
        unsafe { libmxl.mxlDestroyInstance(instance) },
        MXL_STATUS_OK
    );
    fs::remove_dir_all(&domain).unwrap();
}
