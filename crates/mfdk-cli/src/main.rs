//! The `mfdk` command line.
//!
//! Exit codes: 0 done, 1 a check failed, 2 an error, 3 refused.

use std::process::ExitCode;

mod bless;
mod check;
mod new;
mod skills;

const USAGE: &str = "usage: mfdk bless [--arch host|all] [--dry-run] [--prune] \
[--from-ci <dir>] [--base <ref>] [--manifest-path <Cargo.toml>]
       mfdk check [--kind] [--builder <image>] [--runtime <image>] [--require <step>]... [--format json] [--base <ref>] [--breaking] \
[--manifest-path <Cargo.toml>]
       mfdk check --merge <report.json> <report.json>...
       mfdk new <name> [--arch host|all] [--mfdk-path <checkout>]
       mfdk skills sync [--user]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.split_first() {
        Some((verb, rest)) if verb == "bless" => match bless::Options::parse(rest) {
            Ok(options) => bless::run(&options),
            Err(e) => {
                eprintln!("{e}\n{USAGE}");
                ExitCode::from(2)
            }
        },
        Some((verb, rest)) if verb == "check" => match check::Options::parse(rest) {
            Ok(options) => check::run(&options),
            Err(e) => {
                eprintln!("{e}\n{USAGE}");
                ExitCode::from(2)
            }
        },
        Some((verb, rest)) if verb == "new" => match new::Options::parse(rest) {
            Ok(options) => new::run(&options),
            Err(e) => {
                eprintln!("{e}\n{USAGE}");
                ExitCode::from(2)
            }
        },
        Some((verb, rest)) if verb == "skills" => match skills::Options::parse(rest) {
            Ok(options) => skills::run(&options),
            Err(e) => {
                eprintln!("{e}\n{USAGE}");
                ExitCode::from(2)
            }
        },
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn option_value(arg: &str, args: &mut std::slice::Iter<'_, String>) -> Result<String, String> {
    args.next()
        .cloned()
        .ok_or_else(|| format!("{arg} takes a value"))
}
fn all_arches(value: &str) -> Result<bool, String> {
    match value {
        "all" => Ok(true),
        "host" => Ok(false),
        other => Err(format!("--arch is host or all, not {other}")),
    }
}
