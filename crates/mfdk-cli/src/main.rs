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
    let Some((verb, rest)) = args.split_first() else {
        return usage(USAGE);
    };
    match verb.as_str() {
        "bless" => run(bless::Options::parse(rest), bless::run),
        "check" => run(check::Options::parse(rest), check::run),
        "new" => run(new::Options::parse(rest), new::run),
        "skills" => run(skills::Options::parse(rest), skills::run),
        _ => usage(USAGE),
    }
}

fn run<O>(options: Result<O, String>, verb: fn(&O) -> ExitCode) -> ExitCode {
    match options {
        Ok(options) => verb(&options),
        Err(e) => usage(&format!("{e}\n{USAGE}")),
    }
}

fn usage(text: &str) -> ExitCode {
    eprintln!("{text}");
    ExitCode::from(2)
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
