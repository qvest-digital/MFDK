//! `mfdk-preflight <program> [args...]`: runs the program once the CPU
//! has every feature of the BOM's baseline, else exits 78, and starts an
//! engine that left to rejoin its set again (`mfdk_rt::preflight`).

// The preflight runs beside the engine, never on its threads.
#![allow(clippy::disallowed_macros, clippy::disallowed_methods)]

use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus, exit};
use std::time::Instant;
use std::{env, fs, io, mem, ptr};

use mfdk_rt::preflight::{EXIT_CONFIG, EXIT_REJOIN, REJOIN, REJOINS, decide, start_again};

fn main() {
    let why = match decide(env::args_os().skip(1), fs::read_to_string("/proc/cpuinfo")) {
        Ok((program, args)) => match run(Command::new(&program).args(args)) {
            Ok(code) => exit(code),
            Err(err) => format!("mfdk-preflight: {}: {err}", program.to_string_lossy()),
        },
        Err(why) => why,
    };
    eprintln!("{why}");
    exit(EXIT_CONFIG);
}

/// Runs `command`, again after each rejoin [`start_again`] allows, and
/// gives the code its last run ended with: 128 and the signal's number for
/// one a signal ended, as a container's own exit code has it.
fn run(command: &mut Command) -> io::Result<i32> {
    // SAFETY: a sigset_t is plain data, and every call gets valid sets.
    let (taken, inherited) = unsafe {
        let mut taken: libc::sigset_t = mem::zeroed();
        let mut inherited: libc::sigset_t = mem::zeroed();
        libc::sigemptyset(&mut taken);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGCHLD] {
            libc::sigaddset(&mut taken, s);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &taken, &mut inherited);
        // A process the program leaves behind becomes this one's child also
        // where this is not process 1, so `reap` sees it.
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1);
        (taken, inherited)
    };
    // The program starts with the mask this process got. Outside a
    // container it ends with this process, unless it has file capabilities.
    // SAFETY: prctl and sigprocmask are async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            libc::sigprocmask(libc::SIG_SETMASK, &inherited, ptr::null_mut());
            Ok(())
        });
    }
    let log = env::var_os("MFDK_TERMINATION_LOG").unwrap_or("/dev/termination-log".into());
    let mut starts = Vec::new();
    let mut stopping = false;
    let mut program = command.spawn()?.id() as i32;
    loop {
        // SAFETY: `taken` is a valid set; no siginfo is asked for.
        match unsafe { libc::sigwaitinfo(&taken, ptr::null_mut()) } {
            libc::SIGCHLD => {}
            // A stop that arrived with the program's end comes first, as
            // the lower signal number does.
            signal if signal > 0 => {
                stopping = true;
                // SAFETY: the program is not reaped yet, so its id is its own.
                unsafe { libc::kill(program, signal) };
                continue;
            }
            _ => continue,
        }
        let (ended, others) = reap(program);
        let Some(status) = ended else { continue };
        // A process the program left behind could still write.
        if !stopping
            && !others
            && status.code() == Some(EXIT_REJOIN)
            && fs::read_to_string(&log).is_ok_and(|m| m.starts_with(REJOIN))
            && start_again(&mut starts, Instant::now())
            // The message is not the next run's.
            && fs::write(&log, "").is_ok()
        {
            eprintln!(
                "mfdk-preflight: starts the engine again to rejoin, {} of at most {REJOINS} in 10 min",
                starts.len()
            );
            program = command.spawn()?.id() as i32;
            continue;
        }
        return Ok(status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or_default()));
    }
}

/// Reaps every child that ended: how `program` did, if it is among them,
/// and whether another child still runs.
fn reap(program: i32) -> (Option<ExitStatus>, bool) {
    let mut ended = None;
    loop {
        let mut status = 0;
        // SAFETY: `status` is valid for the call.
        match unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) } {
            0 => return (ended, true),
            -1 => return (ended, false),
            pid if pid == program => ended = Some(ExitStatus::from_raw(status)),
            _ => {}
        }
    }
}
