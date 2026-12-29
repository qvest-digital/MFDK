//! The preflight against this host's CPU, which CI's runners give at the
//! baseline or above.

// Tests run off RT; clippy.toml is for the library.
#![allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::disallowed_types
)]

use std::ffi::OsString;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use std::{fs, io, thread};

use mfdk_rt::preflight::{BASELINE, EXIT_CONFIG, REJOINS, REQUIRED, decide, read};

const PREFLIGHT: &str = env!("CARGO_BIN_EXE_mfdk-preflight");

// On a CPU at the baseline the program runs with its arguments, and the
// preflight ends with its exit status.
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

/// The preflight over a shell that runs `script` in `dir`, its
/// termination message going to `dir/log`. Each start adds a line to
/// `dir/starts`.
fn over(dir: &Path, script: &str) -> Command {
    fs::write(dir.join("log"), "").unwrap();
    let mut c = Command::new(PREFLIGHT);
    c.args(["/bin/sh", "-c", &format!("echo s >> starts; {script}")])
        .current_dir(dir)
        .env("MFDK_TERMINATION_LOG", dir.join("log"));
    c
}

fn starts(dir: &Path) -> usize {
    fs::read_to_string(dir.join("starts")).map_or(0, |s| s.lines().count())
}

fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "not within 20 s: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Sends `signal` to the preflight and gives its exit code.
fn ended_by(mut preflight: Child, signal: i32) -> Option<i32> {
    // SAFETY: kill reads its two integer arguments.
    assert_eq!(unsafe { libc::kill(preflight.id() as i32, signal) }, 0);
    let mut ended = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    while ended.is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
        ended = preflight.try_wait().unwrap();
    }
    if ended.is_none() {
        preflight.kill().unwrap();
        preflight.wait().unwrap();
    }
    ended.expect("it runs on 20 s after the signal").code()
}

const LEAVES: &str = "printf 'rejoin: diverged' > log; exit 75";

// An engine that left to rejoin runs again at once, on a message of its
// own: what it left behind is not the next run's.
#[test]
fn a_rejoin_starts_the_program_again() {
    let dir = tempfile::tempdir().unwrap();
    let script = format!("[ $(wc -l < starts) -gt 3 ] && exit 9; {LEAVES}");
    let out = over(dir.path(), &script).output().unwrap();
    assert_eq!(out.status.code(), Some(9), "{out:?}");
    assert_eq!(starts(dir.path()), 4);
    assert_eq!(fs::read_to_string(dir.path().join("log")).unwrap(), "");
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(said.matches("starts the engine again").count(), 3, "{said}");
}

// Every rejoin ending in another ends the container after the bound, with
// the message the kubelet shows.
#[test]
fn a_loop_of_rejoins_ends_the_container() {
    let dir = tempfile::tempdir().unwrap();
    // Without the bound it ends all the same.
    let script = format!("[ $(wc -l < starts) -gt 20 ] && exit 9; {LEAVES}");
    let out = over(dir.path(), &script).output().unwrap();
    assert_eq!(out.status.code(), Some(75), "{out:?}");
    assert_eq!(starts(dir.path()), 1 + REJOINS);
    let log = fs::read_to_string(dir.path().join("log")).unwrap();
    assert_eq!(log, "rejoin: diverged");
}

// Every other end is the container's: another code, an exit 75 for a
// domain or a device to come, one with no termination log, and a signal.
#[test]
fn any_other_end_is_passed_on() {
    let ends = [
        ("exit 0", 0),
        ("printf 'rejoin: x' > log; exit 1", 1),
        ("printf 'foreign_writer' > log; exit 73", 73),
        ("printf 'the MXL domain: rejoin: x' > log; exit 75", 75),
        ("rm log; exit 75", 75),
        ("kill -KILL $$", 128 + libc::SIGKILL),
    ];
    for (script, code) in ends {
        let dir = tempfile::tempdir().unwrap();
        let out = over(dir.path(), script).output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{script}: {out:?}");
        assert_eq!(starts(dir.path()), 1, "{script}");
    }
}

// A process the program left behind could still write its flow, so the
// container ends, which ends that one too.
#[test]
fn a_program_that_left_a_process_behind_is_not_started_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = over(dir.path(), &format!("sleep 60 & echo $! > left; {LEAVES}"));
    let status = c.stdout(Stdio::null()).stderr(Stdio::null()).status();
    let left = fs::read_to_string(dir.path().join("left")).unwrap();
    // SAFETY: kill reads its two integer arguments.
    unsafe { libc::kill(left.trim().parse().unwrap(), libc::SIGKILL) };
    assert_eq!(status.unwrap().code(), Some(75));
    assert_eq!(starts(dir.path()), 1);
}

// Each stop signal reaches the program, whose end is the preflight's.
#[test]
fn a_stop_signal_reaches_the_program() {
    for (name, signal) in [
        ("TERM", libc::SIGTERM),
        ("INT", libc::SIGINT),
        ("HUP", libc::SIGHUP),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let script = format!("trap 'exit 7' {name}; echo > up; while :; do sleep 0.01; done");
        let child = over(dir.path(), &script).spawn().unwrap();
        until("up", || dir.path().join("up").exists());
        assert_eq!(ended_by(child, signal), Some(7), "{name}");
    }
}

// Killed where no container ends both, the preflight takes the program with
// it.
#[test]
fn the_program_does_not_outlive_the_preflight() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = over(dir.path(), "echo $$ > pid; echo > up; exec sleep 60")
        .spawn()
        .unwrap();
    until("up", || dir.path().join("up").exists());
    let pid = fs::read_to_string(dir.path().join("pid")).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    // Empty once it ended, also while nobody reaped it.
    let cmdline = format!("/proc/{}/cmdline", pid.trim());
    until("the program's end", || {
        fs::read(&cmdline).map_or(true, |c| c.is_empty())
    });
}

// A stop during a rejoin ends the container: an engine told to stop that
// leaves to rejoin does not start again.
#[test]
fn a_stop_during_a_rejoin_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let leaves = "printf \"rejoin: diverged\" > log; exit 75";
    let script = format!("trap '{leaves}' TERM; echo > up; while :; do sleep 0.01; done");
    let child = over(dir.path(), &script).spawn().unwrap();
    until("up", || dir.path().join("up").exists());
    assert_eq!(ended_by(child, libc::SIGTERM), Some(75));
    assert_eq!(starts(dir.path()), 1);
}

// Wherever a stop falls in a run of rejoins, the preflight ends soon, and
// no run of the program is left.
#[test]
fn a_stop_between_two_starts_ends_the_last() {
    for wait in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        // The tenth start stays, so a stop that got lost shows as a hang.
        let script = format!("[ $(wc -l < starts) -gt 9 ] && exec sleep 60; {LEAVES}");
        let child = over(dir.path(), &script)
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        until("the second start", || starts(dir.path()) > 1);
        thread::sleep(Duration::from_millis(wait));
        let code = ended_by(child, libc::SIGTERM);
        assert!(
            [Some(75), Some(128 + libc::SIGTERM)].contains(&code),
            "{code:?}"
        );
        let last = starts(dir.path());
        thread::sleep(Duration::from_millis(20));
        assert_eq!(starts(dir.path()), last, "started after the end");
    }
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
