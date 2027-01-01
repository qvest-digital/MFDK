//! The `mfdk` command line.
//!
//! Exit codes: 0 done, 1 a check failed, 2 an error, 3 refused.

use std::process::ExitCode;
use std::sync::OnceLock;
use std::time::Instant;

mod bless;
mod check;
mod new;
mod skills;

const USAGE: &str = "usage: mfdk bless [--arch host|all] [--dry-run] [--prune] \
[--from-ci <dir>] [--base <ref>] [--manifest-path <Cargo.toml>]
       mfdk check [--kind] [--builder <image>] [--runtime <image>] [--require <step>]... [--format json] [--base <ref>] [--breaking] \
[--manifest-path <Cargo.toml>]
       mfdk check --merge <report.json> <report.json>...
       mfdk new <name> [--template count|source] [--arch host|all] [--mfdk-path <checkout>]
       mfdk skills sync [--user]
       mfdk --version
       mfdk --help";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let Some((verb, rest)) = args.split_first() else {
        return usage(USAGE);
    };
    match verb.as_str() {
        "bless" => run(bless::Options::parse(rest), bless::run),
        "check" => run(check::Options::parse(rest), check::run),
        "new" => run(new::Options::parse(rest), new::run),
        "--version" | "-V" if rest.is_empty() => {
            let rev = new::SOURCE_REV.unwrap_or("source revision unknown");
            println!("mfdk {} ({rev})", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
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

/// Says on stderr that `what` starts, after the seconds since the first
/// such line.
fn started(what: &str) {
    static FIRST: OnceLock<Instant> = OnceLock::new();
    let seconds = FIRST.get_or_init(Instant::now).elapsed().as_secs();
    eprintln!("[{seconds} s] {what}");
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
