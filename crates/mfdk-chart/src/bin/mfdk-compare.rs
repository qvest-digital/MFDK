//! Compares a function's descriptor with the one of its previous release.
//!
//! ```text
//! mfdk-compare --descriptor FILE --version VERSION --previous FILE --previous-version VERSION
//! ```
//!
//! Prints `change: <class>`, the highest change class the step reaches
//! (`mfdk_describe::key::release_change`), and a line per command of the
//! previous release the descriptor changed or dropped. Such a command
//! needs a major version (`mfdk_describe::descriptor::command_step`): a
//! higher major version, or below 1.0.0 a higher minor version. Exits 0,
//! 1 when a descriptor cannot be read or a command changed or dropped
//! without a major version, and 2 on a usage error.

use mfdk_describe::descriptor::{command_digests, command_step};
use serde_json::Value;
use std::collections::BTreeMap;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut a = BTreeMap::new();
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let Some(value) = it.next() else {
            return usage(&format!("{flag} needs a value"));
        };
        match flag.as_str() {
            "--descriptor" | "--version" | "--previous" | "--previous-version" => {
                a.insert(flag, value);
            }
            _ => return usage(&format!("unknown flag {flag}")),
        }
    }
    let flags = [
        "--descriptor",
        "--version",
        "--previous",
        "--previous-version",
    ];
    let [
        Some(descriptor),
        Some(version),
        Some(previous),
        Some(previous_version),
    ] = flags.map(|f| a.get(f))
    else {
        return usage("--descriptor, --version, --previous and --previous-version are required");
    };
    let (new, old) = match (read(descriptor), read(previous)) {
        (Ok(n), Ok(o)) => (n, o),
        (Err(e), _) | (_, Err(e)) => return failed(&e),
    };
    let Some(step) = command_step(
        &command_digests(&old),
        previous_version,
        &command_digests(&new),
        version,
    ) else {
        return usage("a version is MAJOR.MINOR.PATCH");
    };
    println!(
        "change: {}",
        mfdk_describe::key::release_change(&old, &new).name()
    );
    for change in &step.changes {
        println!("{change}");
    }
    if step.refused() {
        return failed(&format!(
            "{version}: {} since {previous_version} without a major version",
            step.changes[0]
        ));
    }
    ExitCode::SUCCESS
}

fn read(path: &str) -> Result<Value, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{path}: {e}"))
}

fn usage(e: &str) -> ExitCode {
    eprintln!("mfdk-compare: {e}");
    eprintln!(
        "usage: mfdk-compare --descriptor FILE --version VERSION --previous FILE --previous-version VERSION"
    );
    ExitCode::from(2)
}

fn failed(e: &str) -> ExitCode {
    eprintln!("mfdk-compare: {e}");
    ExitCode::from(1)
}
