//! The CPU baseline check that runs before any code built for the
//! baseline: `mfdk-preflight <program> [args...]` reads the CPU's
//! features as the kernel shows them in `/proc/cpuinfo`, and starts the
//! program when every feature of the BOM's baseline for this arch is
//! there. A missing one exits 78 with `cpu_baseline` and the features'
//! names, never an illegal instruction mid-tick.
//!
//! It stays the program's parent and ends as the program ends, but starts
//! an engine that left to rejoin its set again itself, up to [`REJOINS`]
//! times in [`WINDOW`]: the kubelet would hold the engine back for up to
//! five minutes, and the set runs short of it for as long.
//!
//! The preflight itself is built for its arch's generic baseline. The set
//! follows the architecture's definition of the baseline: the x86-64
//! psABI level, or the features the Arm architecture makes mandatory up to
//! the version. That is a superset of what a compiler emits for it. The
//! check reads the features user space can detect. On arm64 `lor`, `pan`,
//! `vh` and `ras` have no HWCAP; `bti`, `paca` and `pacg` need branch
//! protection, and `ssbs`, `sb` and `dit` are instructions written on
//! purpose, so a kernel that withholds their HWCAPs does not fail the
//! check.

// The preflight runs before the engine, and formats its refusal.
#![allow(clippy::disallowed_macros, clippy::disallowed_methods)]

use std::ffi::OsString;
use std::io;
use std::time::{Duration, Instant};

/// The BOM's baseline the set below is for.
#[cfg(target_arch = "x86_64")]
pub const BASELINE: &str = "x86-64-v3";
#[cfg(target_arch = "aarch64")]
pub const BASELINE: &str = "armv8.5-a";

/// Each feature of the baseline: rustc's name, and the kernel's
/// `/proc/cpuinfo` name where the check reads it.
#[cfg(target_arch = "x86_64")]
pub const REQUIRED: &[(&str, Option<&str>)] = &[
    ("fxsr", Some("fxsr")),
    ("sse", Some("sse")),
    ("sse2", Some("sse2")),
    ("cmpxchg16b", Some("cx16")),
    ("sahf", Some("lahf_lm")),
    ("popcnt", Some("popcnt")),
    ("sse3", Some("pni")),
    ("ssse3", Some("ssse3")),
    ("sse4.1", Some("sse4_1")),
    ("sse4.2", Some("sse4_2")),
    ("avx", Some("avx")),
    ("avx2", Some("avx2")),
    ("bmi1", Some("bmi1")),
    ("bmi2", Some("bmi2")),
    ("f16c", Some("f16c")),
    ("fma", Some("fma")),
    ("lzcnt", Some("abm")),
    ("movbe", Some("movbe")),
    ("xsave", Some("xsave")),
];
#[cfg(target_arch = "aarch64")]
pub const REQUIRED: &[(&str, Option<&str>)] = &[
    ("fp", Some("fp")),
    ("neon", Some("asimd")),
    ("crc", Some("crc32")),
    ("lse", Some("atomics")),
    ("rdm", Some("asimdrdm")),
    ("dpb", Some("dcpop")),
    ("rcpc", Some("lrcpc")),
    ("jsconv", Some("jscvt")),
    ("fcma", Some("fcma")),
    ("dotprod", Some("asimddp")),
    ("flagm", Some("flagm")),
    ("rcpc2", Some("ilrcpc")),
    ("dpb2", Some("dcpodp")),
    ("frintts", Some("frint")),
    ("lse2", Some("uscat")),
    ("flagm2", Some("flagm2")),
    ("lor", None),
    ("pan", None),
    ("vh", None),
    ("ras", None),
    ("bti", None),
    ("paca", None),
    ("pacg", None),
    ("ssbs", None),
    ("sb", None),
    ("dit", None),
];

/// The exit code for a CPU below the baseline, and a missing program.
pub const EXIT_CONFIG: i32 = 78;

/// The exit code of an engine that left to rejoin its set, which others
/// share: its termination message then starts with [`REJOIN`].
pub const EXIT_REJOIN: i32 = 75;
/// How the termination message of an engine that left to rejoin starts.
pub const REJOIN: &str = "rejoin: ";

/// The most times `mfdk-preflight` starts an engine again within
/// [`WINDOW`]; the next rejoin ends the container.
pub const REJOINS: usize = 10;
/// The kubelet forgets a container's back-off once it ran this long.
pub const WINDOW: Duration = Duration::from_secs(600);

/// Whether an engine that left to rejoin at `now` is started again, after
/// the `starts` before it; notes the start if so.
pub fn start_again(starts: &mut Vec<Instant>, now: Instant) -> bool {
    starts.retain(|s| now.duration_since(*s) < WINDOW);
    let may = starts.len() < REJOINS;
    if may {
        starts.push(now);
    }
    may
}

/// The compiler names of the required features `cpuinfo` lacks. Every CPU
/// of a host shows the same features, so the first one's line is read.
pub fn missing(cpuinfo: &str) -> Vec<&'static str> {
    let key = if cfg!(target_arch = "x86_64") {
        "flags"
    } else {
        "Features"
    };
    let line = cpuinfo
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            (k.trim() == key).then_some(v)
        })
        .unwrap_or("");
    let has: Vec<&str> = line.split_whitespace().collect();
    read()
        .filter(|(_, kernel)| !has.contains(kernel))
        .map(|(name, _)| name)
        .collect()
}

/// The features the check reads, with their `/proc/cpuinfo` names.
pub fn read() -> impl Iterator<Item = (&'static str, &'static str)> {
    REQUIRED
        .iter()
        .filter_map(|&(name, kernel)| Some((name, kernel?)))
}

/// What `mfdk-preflight` does, given its arguments after its own name and
/// the CPU's `/proc/cpuinfo`: run the program with its arguments, or exit
/// [`EXIT_CONFIG`] with the message.
pub fn decide(
    mut args: impl Iterator<Item = OsString>,
    cpuinfo: io::Result<String>,
) -> Result<(OsString, Vec<OsString>), String> {
    let program = args
        .next()
        .ok_or("usage: mfdk-preflight <program> [args...]")?;
    let cpuinfo = cpuinfo.map_err(|e| format!("cpu_baseline: /proc/cpuinfo: {e}"))?;
    let missing = missing(&cpuinfo);
    if !missing.is_empty() {
        return Err(format!(
            "cpu_baseline: the CPU lacks {} of {BASELINE}",
            missing.join(", ")
        ));
    }
    Ok((program, args.collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(features: &[&str]) -> String {
        let key = if cfg!(target_arch = "x86_64") {
            "flags"
        } else {
            "Features"
        };
        format!(
            "processor\t: 0\n{key}\t\t: {}\n\nprocessor\t: 1\n",
            features.join(" ")
        )
    }

    #[test]
    fn a_cpu_with_every_feature_passes() {
        let all: Vec<&str> = read().map(|(_, k)| k).collect();
        assert_eq!(missing(&line(&all)), Vec::<&str>::new());
    }

    #[test]
    fn each_missing_feature_is_named_once() {
        let all: Vec<&str> = read().map(|(_, k)| k).collect();
        for (i, (name, _)) in read().enumerate() {
            let mut some = all.clone();
            some.remove(i);
            assert_eq!(missing(&line(&some)), [name]);
        }
        assert_eq!(missing("").len(), read().count());
    }

    // A feature name that only starts like a required one does not count.
    #[test]
    fn names_match_whole() {
        let all: Vec<String> = read().map(|(_, k)| format!("{k}x")).collect();
        let all: Vec<&str> = all.iter().map(String::as_str).collect();
        assert_eq!(missing(&line(&all)).len(), read().count());
    }

    // A loop of rejoins uses the bound up, and rejoins farther apart than
    // the window spread over it never do.
    #[test]
    fn rejoins_are_bounded_within_the_window() {
        let t0 = Instant::now();
        let second = Duration::from_secs(1);
        let mut starts = Vec::new();
        for k in 0..REJOINS as u32 {
            assert!(start_again(&mut starts, t0 + k * second));
        }
        let last = t0 + WINDOW - second;
        assert!(!start_again(&mut starts, last));
        // The first start has left the window, the second has not.
        assert!(start_again(&mut starts, t0 + WINDOW));
        assert!(!start_again(&mut starts, t0 + WINDOW));

        let mut starts = Vec::new();
        let apart = WINDOW / REJOINS as u32;
        assert!((0..100).all(|k| start_again(&mut starts, t0 + k * apart)));
    }

    // The set is the one for the BOM's baseline: a baseline change in the
    // BOM fails here until the set follows.
    #[test]
    fn the_set_is_for_the_boms_baseline() {
        let bom = include_str!("../../../bom/bom.yaml");
        let arch = if cfg!(target_arch = "x86_64") {
            "amd64"
        } else {
            "arm64"
        };
        let line = bom
            .lines()
            .skip_while(|l| !l.starts_with("baselines:"))
            .find_map(|l| l.trim().strip_prefix(arch)?.strip_prefix(':'))
            .expect("the BOM names a baseline for this arch");
        assert_eq!(line.trim(), BASELINE);
    }
}
