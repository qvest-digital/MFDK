//! `--mfdk-selfcheck`: the checks the image smoke runs on a function
//! binary in its image, in this order. Each is named by the word `/status`
//! or the descriptor uses for what it checks:
//!
//! | step | passes when |
//! |---|---|
//! | `cpuBaseline` | the CPU has every feature of the BOM's baseline |
//! | `domainRuntime` | libmxl and libmxl-monitoring load, the second with the snapshot layout of its bindings, and libmxl's sha256 and the key of its domain runtime are the in-image BOM's |
//! | `mfdkVersion` | the binary's MFDK version is the in-image BOM's |
//! | `lock` | the image's lock is the lock of the descriptor the binary builds |
//! | `capabilities` | the binary's permitted file capabilities hold those its `rt.mode` needs, and none but CAP_SYS_NICE and CAP_IPC_LOCK |
//! | `resolver` | `localhost` resolves |
//! | `livez` | the ops listener answers `/livez` with 200 |
//!
//! It exits 0, or 78 with `<step>: <why>`.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use mfdk_describe::describe::Component;
use mfdk_obs::build_info;
use mfdk_obs::health::Health;
use mfdk_obs::metrics::Registry;
use mfdk_obs::selfcheck::{self, Failed};
use mxl_sys::monitoring::LIBMXL_MONITORING_PATH;
use mxl_sys::{LIBMXL_PATH, Libmxl};
use serde_json::Value;

use crate::exit::Exit;
use crate::start;

/// The in-image BOM: `bom/bom.yaml` with the image's `arch`,
/// `mfdkVersion` and `domainRuntime` key.
pub const BOM: &str = "/opt/mfdk/share/mfdk/bom.json";

const CAP_IPC_LOCK: u32 = 14;
const CAP_SYS_NICE: u32 = 23;

/// Runs the steps in order and stops at the first that fails.
pub fn run<F: Component>() -> Exit {
    match steps::<F>() {
        Ok(()) => Exit::clean(),
        Err((step, why)) => Exit::refused(format!("{step}: {why}")),
    }
}

fn steps<F: Component>() -> Result<(), Failed> {
    let cpuinfo = fs::read_to_string("/proc/cpuinfo")
        .map_err(|e| ("cpuBaseline", format!("/proc/cpuinfo: {e}")))?;
    cpu_baseline(&cpuinfo)?;
    // SAFETY: the path holds the domain runtime's libmxl, whose
    // initialisers need nothing from the caller.
    let _libmxl =
        unsafe { Libmxl::new(LIBMXL_PATH) }.map_err(|e| ("domainRuntime", e.to_string()))?;
    monitoring(LIBMXL_MONITORING_PATH)?;
    let bom: Value = fs::read(BOM)
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        .map_err(|e| ("domainRuntime", format!("{BOM}: {e}")))?;
    in_bom(&bom, &build_info::libmxl(), mfdk_obs::VERSION)?;
    let (descriptor, bytes) = start::descriptor_bytes::<F>().map_err(|e| ("lock", e.message))?;
    let path = std::env::var_os("MFDK_LOCK").map_or_else(|| start::LOCK.into(), PathBuf::from);
    let lock = fs::read(&path).map_err(|e| ("lock", format!("{}: {e}", path.display())))?;
    start::locked::<F>(&path, &lock, &bytes).map_err(|e| ("lock", e.message))?;
    capabilities(exe_capabilities()?.as_deref(), &descriptor)?;
    selfcheck::resolver()?;
    selfcheck::livez(Arc::new(Health::default()).routes(Arc::new(Registry::new())))
}

/// `domainRuntime`: libmxl-monitoring at `path` serves this binary, which a
/// process with IS-12 on needs to start.
fn monitoring(path: &str) -> Result<(), Failed> {
    match crate::monitor::open(path) {
        Ok(_) => Ok(()),
        Err(e) => Err(("domainRuntime", e)),
    }
}

/// `cpuBaseline`: `cpuinfo`, the text of `/proc/cpuinfo`, shows every
/// feature of the BOM's baseline.
fn cpu_baseline(cpuinfo: &str) -> Result<(), Failed> {
    match mfdk_rt::preflight::missing(cpuinfo).as_slice() {
        [] => Ok(()),
        missing => Err((
            "cpuBaseline",
            format!("the CPU lacks {}", missing.join(", ")),
        )),
    }
}

/// `domainRuntime` and `mfdkVersion`: the in-image BOM names the sha256
/// of the mapped libmxl and the key of its domain runtime, `libmxl`, and
/// the binary's MFDK version.
fn in_bom(bom: &Value, libmxl: &(String, String), version: &str) -> Result<(), Failed> {
    let (sha256, key) = libmxl;
    if bom["libmxlSha256"].as_str() != Some(sha256) {
        let why = format!(
            "the mapped libmxl has sha256 {sha256:?}, the BOM names {}",
            bom["libmxlSha256"]
        );
        return Err(("domainRuntime", why));
    }
    if bom["domainRuntime"].as_str() != Some(key) {
        let why = format!(
            "the mapped libmxl is of {key:?}, the BOM names {}",
            bom["domainRuntime"]
        );
        return Err(("domainRuntime", why));
    }
    if bom["mfdkVersion"].as_str() != Some(version) {
        let why = format!(
            "the binary is {version}, the BOM names {}",
            bom["mfdkVersion"]
        );
        return Err(("mfdkVersion", why));
    }
    Ok(())
}

/// The `security.capability` attribute of the running binary, `None`
/// where it has none.
fn exe_capabilities() -> Result<Option<Vec<u8>>, Failed> {
    let mut buf = [0u8; 64];
    // SAFETY: both names are NUL-terminated and `buf` has `buf.len()`
    // writable bytes.
    let n = unsafe {
        libc::getxattr(
            c"/proc/self/exe".as_ptr(),
            c"security.capability".as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    match usize::try_from(n) {
        Ok(n) => Ok(Some(buf[..n].to_vec())),
        Err(_) => {
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::ENODATA | libc::ENOTSUP) => Ok(None),
                _ => Err(("capabilities", format!("/proc/self/exe: {e}"))),
            }
        }
    }
}

/// `capabilities`: the permitted set of `xattr`, a `vfs_cap_data`, holds
/// CAP_SYS_NICE and CAP_IPC_LOCK where the descriptor's `rt.mode` is
/// `capabilities`, and never another one. Under `none` the two may stay, as
/// nothing raises them there, so one Dockerfile serves every execution.
fn capabilities(xattr: Option<&[u8]>, descriptor: &Value) -> Result<(), Failed> {
    let mode = &descriptor["components"][0]["rt"]["mode"];
    let rt = 1 << CAP_IPC_LOCK | 1 << CAP_SYS_NICE;
    let needed = if mode == "capabilities" { rt } else { 0 };
    let permitted = match xattr {
        None => 0,
        Some(x) => permitted(x).ok_or_else(|| {
            let why = format!("security.capability is no vfs_cap_data: {x:02x?}");
            ("capabilities", why)
        })?,
    };
    if permitted & needed != needed || permitted & !rt != 0 {
        let why = format!(
            "the binary permits {}, rt.mode {mode} needs {}",
            names(permitted),
            names(needed)
        );
        return Err(("capabilities", why));
    }
    Ok(())
}

/// The permitted set of a `vfs_cap_data` of revision 1, 2 or 3.
fn permitted(x: &[u8]) -> Option<u64> {
    let word = |i: usize| Some(u32::from_le_bytes(x.get(i..i + 4)?.try_into().ok()?));
    let (low, high) = match (word(0)? >> 24, x.len()) {
        (1, 12) => (word(4)?, 0),
        (2, 20) | (3, 24) => (word(4)?, word(12)?),
        _ => return None,
    };
    Some(u64::from(high) << 32 | u64::from(low))
}

fn names(set: u64) -> String {
    let names: Vec<String> = (0..64)
        .filter(|bit| set & 1 << bit != 0)
        .map(|bit| match bit {
            CAP_IPC_LOCK => "cap_ipc_lock".to_owned(),
            CAP_SYS_NICE => "cap_sys_nice".to_owned(),
            other => format!("capability {other}"),
        })
        .collect();
    if names.is_empty() {
        "none".into()
    } else {
        names.join(" and ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // A CPU that shows every feature of the baseline passes; one that
    // shows none fails, naming what it lacks.
    #[test]
    fn the_cpu_baseline_names_what_is_missing() {
        let key = if cfg!(target_arch = "x86_64") {
            "flags"
        } else {
            "Features"
        };
        let all: Vec<&str> = mfdk_rt::preflight::read().map(|(_, k)| k).collect();
        assert_eq!(cpu_baseline(&format!("{key}\t: {}", all.join(" "))), Ok(()));
        let (step, why) = cpu_baseline(&format!("{key}\t:")).unwrap_err();
        assert_eq!(step, "cpuBaseline");
        let first = mfdk_rt::preflight::read().next().unwrap().0;
        assert!(why.contains(first), "{why}");
    }

    // The BOM names the mapped libmxl, its key and the binary's version;
    // a replaced libmxl, another key or another version fails the step
    // that names it.
    #[test]
    fn a_missing_monitoring_library_is_the_domain_runtimes_fault() {
        let (step, why) = monitoring("/nonexistent/lib.so").unwrap_err();
        assert_eq!(step, "domainRuntime");
        assert!(
            why.starts_with("libmxl-monitoring at /nonexistent/lib.so"),
            "{why}"
        );
    }

    #[test]
    fn the_bom_names_the_mapped_libmxl_and_the_version() {
        let bom = json!({"libmxlSha256": "ab", "domainRuntime": "dr-1", "mfdkVersion": "0.1.0"});
        let libmxl = |sha: &str, key: &str| (sha.to_owned(), key.to_owned());
        assert_eq!(in_bom(&bom, &libmxl("ab", "dr-1"), "0.1.0"), Ok(()));
        let (step, why) = in_bom(&bom, &libmxl("cd", "dr-1"), "0.1.0").unwrap_err();
        assert_eq!(step, "domainRuntime");
        assert!(why.contains("sha256"), "{why}");
        let (step, why) = in_bom(&bom, &libmxl("ab", "dr-2"), "0.1.0").unwrap_err();
        assert_eq!(step, "domainRuntime");
        assert!(why.contains("dr-2"), "{why}");
        let step = in_bom(&bom, &libmxl("ab", "dr-1"), "0.2.0").unwrap_err().0;
        assert_eq!(step, "mfdkVersion");
        let step = in_bom(&json!({}), &Default::default(), "0.1.0")
            .unwrap_err()
            .0;
        assert_eq!(step, "domainRuntime");
    }

    fn cap_data(revision: u32, low: u32, high: u32) -> Vec<u8> {
        let mut x = (revision << 24 | 1).to_le_bytes().to_vec();
        x.extend(low.to_le_bytes());
        x.extend(0u32.to_le_bytes());
        if revision > 1 {
            x.extend(high.to_le_bytes());
            x.extend(0u32.to_le_bytes());
        }
        if revision == 3 {
            x.extend(0u32.to_le_bytes());
        }
        x
    }

    // A binary under rt.mode capabilities permits exactly CAP_SYS_NICE and
    // CAP_IPC_LOCK. One under none may permit them, as the scaffold's
    // Dockerfile sets them for every execution. Any other capability, a
    // missing attribute where one is needed or one no vfs_cap_data fails.
    #[test]
    fn the_file_capabilities_are_those_rt_mode_needs() {
        let mode = |m: &str| json!({"components": [{"rt": {"mode": m}}]});
        let both = 1 << CAP_IPC_LOCK | 1 << CAP_SYS_NICE;
        for revision in [1, 2, 3] {
            let x = cap_data(revision, both, 0);
            assert_eq!(capabilities(Some(&x), &mode("capabilities")), Ok(()));
            assert_eq!(capabilities(Some(&x), &mode("none")), Ok(()));
        }
        assert_eq!(capabilities(None, &mode("none")), Ok(()));
        let why = capabilities(None, &mode("capabilities")).unwrap_err().1;
        assert!(why.contains("permits none"), "{why}");
        let nice = cap_data(2, 1 << CAP_SYS_NICE, 0);
        assert!(capabilities(Some(&nice), &mode("capabilities")).is_err());
        let wide = cap_data(2, both, 1);
        for m in ["capabilities", "none"] {
            let (step, why) = capabilities(Some(&wide), &mode(m)).unwrap_err();
            assert_eq!(step, "capabilities");
            assert!(why.contains("capability 32"), "{why}");
        }
        assert!(capabilities(Some(&[2, 0, 0]), &mode("none")).is_err());
    }
}
