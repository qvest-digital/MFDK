//! The preflight against this host's CPU, which CI's runners give at the
//! baseline or above.

// Tests run off RT; clippy.toml is for the library.
#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::disallowed_types
)]

use std::ffi::OsString;
use std::process::Command;
use std::{fs, io};

use mfdk_rt::preflight::{BASELINE, EXIT_CONFIG, REQUIRED, decide, read};

const PREFLIGHT: &str = env!("CARGO_BIN_EXE_mfdk-preflight");

// On a CPU at the baseline the program runs in the preflight's place,
// with its arguments and its exit status.
#[test]
fn the_program_runs_on_a_cpu_at_the_baseline() {
    let out = Command::new(PREFLIGHT)
        .args(["/bin/sh", "-c", "echo \"$0 $1\"; exit 3", "a", "b"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "a b\n");
}

fn args(args: &[&str]) -> impl Iterator<Item = OsString> {
    args.iter()
        .map(OsString::from)
        .collect::<Vec<_>>()
        .into_iter()
}

// This host's features pass the program and its arguments on; with one
// required feature masked the preflight refuses, naming that feature.
#[test]
fn a_masked_feature_is_refused() {
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap();
    assert_eq!(
        decide(args(&["/bin/true", "-x"]), Ok(cpuinfo.clone())),
        Ok(("/bin/true".into(), vec!["-x".into()]))
    );
    for (name, kernel) in read() {
        let masked: String = cpuinfo
            .lines()
            .map(|l| match l.split_once(':') {
                Some((k, v)) if matches!(k.trim(), "flags" | "Features") => {
                    let kept: Vec<&str> = v.split_whitespace().filter(|f| *f != kernel).collect();
                    format!("{k}: {}\n", kept.join(" "))
                }
                _ => format!("{l}\n"),
            })
            .collect();
        assert_eq!(
            decide(args(&["/bin/true"]), Ok(masked)),
            Err(format!("cpu_baseline: the CPU lacks {name} of {BASELINE}"))
        );
    }
}

// Without a program, or without a readable cpuinfo, the preflight refuses
// and says which.
#[test]
fn no_program_and_no_cpuinfo_are_refused() {
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap();
    assert_eq!(
        decide(args(&[]), Ok(cpuinfo)),
        Err("usage: mfdk-preflight <program> [args...]".into())
    );
    let unreadable = io::Error::from(io::ErrorKind::PermissionDenied);
    assert!(
        decide(args(&["/bin/true"]), Err(unreadable))
            .is_err_and(|why| why.starts_with("cpu_baseline: /proc/cpuinfo: "))
    );
}

#[test]
fn no_program_and_a_missing_one_exit_78() {
    let out = Command::new(PREFLIGHT).output().unwrap();
    assert_eq!(out.status.code(), Some(EXIT_CONFIG));
    let out = Command::new(PREFLIGHT)
        .arg("/nonexistent")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(EXIT_CONFIG));
    assert!(String::from_utf8_lossy(&out.stderr).contains("/nonexistent"));
}

// Every target feature rustc enables for the baseline is in the set, so a
// toolchain that starts emitting a new one fails here until the set
// follows.
#[test]
fn the_set_holds_what_rustc_enables_for_the_baseline() {
    let flag = if cfg!(target_arch = "x86_64") {
        format!("target-cpu={BASELINE}")
    } else {
        // armv8.5-a is not a CPU name for rustc but a feature, +v8.5a.
        format!(
            "target-feature=+v{}a",
            BASELINE.trim_start_matches("armv").trim_end_matches("-a")
        )
    };
    let rustc = std::env::var_os("RUSTC").unwrap_or("rustc".into());
    let out = Command::new(rustc)
        .args(["--print", "cfg", "-C", &flag])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let cfg = String::from_utf8(out.stdout).unwrap();
    let enabled: Vec<&str> = cfg
        .lines()
        .filter_map(|l| l.strip_prefix("target_feature=\"")?.strip_suffix('"'))
        .collect();
    assert!(enabled.len() > 5, "{cfg}");
    let outside: Vec<&&str> = enabled
        .iter()
        .filter(|f| !REQUIRED.iter().any(|(name, _)| name == *f))
        .collect();
    assert!(
        outside.is_empty(),
        "{flag} enables {outside:?}, not in the set"
    );
}
