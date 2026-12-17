//! `mfdk-preflight <program> [args...]`: execs the program once the CPU
//! has every feature of the BOM's baseline, else exits 78
//! (`mfdk_rt::preflight`).

// The preflight runs before the engine, and formats its refusal.
#![allow(clippy::disallowed_macros, clippy::disallowed_methods)]

use std::os::unix::process::CommandExt;
use std::process::{Command, exit};
use std::{env, fs};

use mfdk_rt::preflight::{EXIT_CONFIG, decide};

fn main() {
    let why = match decide(env::args_os().skip(1), fs::read_to_string("/proc/cpuinfo")) {
        Ok((program, args)) => {
            let err = Command::new(&program).args(args).exec();
            format!("mfdk-preflight: {}: {err}", program.to_string_lossy())
        }
        Err(why) => why,
    };
    eprintln!("{why}");
    exit(EXIT_CONFIG);
}
