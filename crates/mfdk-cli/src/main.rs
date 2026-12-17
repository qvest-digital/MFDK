//! The `mfdk` command line.
//!
//! Exit codes: 0 done, 1 a check failed, 2 an error, 3 refused.

use std::process::ExitCode;

mod bless;

const USAGE: &str = "usage: mfdk bless [--arch host|all] [--dry-run] [--prune] \
[--from-ci <dir>] [--base <ref>] [--manifest-path <Cargo.toml>]";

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
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
