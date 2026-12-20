//! Compares a function's descriptor with the one of its previous release.
//!
//! ```text
//! mfdk-compare --descriptor FILE --version VERSION --previous FILE --previous-version VERSION
//! ```
//!
//! Prints `change: <class>`, the highest change class the step reaches
//! (`mfdk_describe::key::release_change`), and a line `dropped command:
//! <name>` per command of the previous release the descriptor no longer
//! declares. A dropped command needs a major version: a higher major
//! version, or below 1.0.0 a higher minor version. Exits 0, 1 when a
//! descriptor cannot be read or a command is dropped without a major
//! version, and 2 on a usage error.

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
    let (Some(new), Some(old)) = (release(version), release(previous_version)) else {
        return usage("a version is MAJOR.MINOR.PATCH");
    };
    let (new_descriptor, old_descriptor) = match (read(descriptor), read(previous)) {
        (Ok(n), Ok(o)) => (n, o),
        (Err(e), _) | (_, Err(e)) => return failed(&e),
    };
    println!(
        "change: {}",
        mfdk_describe::key::release_change(&old_descriptor, &new_descriptor).name()
    );
    let commands = |d: &Value| -> Vec<String> {
        let commands = d["components"][0]["commands"].as_object();
        commands
            .into_iter()
            .flatten()
            .map(|(n, _)| n.clone())
            .collect()
    };
    let kept = commands(&new_descriptor);
    let dropped: Vec<String> = commands(&old_descriptor)
        .into_iter()
        .filter(|c| !kept.contains(c))
        .collect();
    for c in &dropped {
        println!("dropped command: {c}");
    }
    // Below 1.0.0 a minor version is a major one, as for MFDK itself.
    let major = new.0 > old.0 || (old.0 == 0 && new.0 == 0 && new.1 > old.1);
    if !dropped.is_empty() && !major {
        return failed(&format!(
            "{version} drops a command of {previous_version} without a major version"
        ));
    }
    ExitCode::SUCCESS
}

/// The major and minor version of `MAJOR.MINOR.PATCH`, with an optional
/// pre-release or build suffix.
fn release(version: &str) -> Option<(u64, u64)> {
    let core = version.split(['-', '+']).next()?;
    let parts: Vec<u64> = core
        .split('.')
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    match parts[..] {
        [major, minor, _] => Some((major, minor)),
        _ => None,
    }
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
