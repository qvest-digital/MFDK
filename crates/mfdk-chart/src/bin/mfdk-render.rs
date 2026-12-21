//! Renders a function's chart from its descriptor.
//!
//! ```text
//! mfdk-render --descriptor FILE --image REF --version VERSION --out DIR [--library DIR]
//! ```
//!
//! Writes the chart to `DIR`. Exits 0 when it is written, 1 when the
//! descriptor cannot be read or has no chart, a file cannot be written or
//! `helm package` fails, and 2 on a usage error.

use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Default)]
struct Args {
    descriptor: Option<PathBuf>,
    image: Option<String>,
    version: Option<String>,
    out: Option<PathBuf>,
    library: Option<PathBuf>,
}

fn args() -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let value = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--descriptor" => a.descriptor = Some(value.into()),
            "--image" => a.image = Some(value),
            "--version" => a.version = Some(value),
            "--out" => a.out = Some(value.into()),
            "--library" => a.library = Some(value.into()),
            _ => return Err(format!("unknown flag {flag}")),
        }
    }
    Ok(a)
}

fn main() -> ExitCode {
    let a = match args() {
        Ok(a) => a,
        Err(e) => return usage(&e),
    };
    let (Some(descriptor), Some(image), Some(version), Some(out)) =
        (a.descriptor, a.image, a.version, a.out)
    else {
        return usage("--descriptor, --image, --version and --out are required");
    };
    let bytes = match std::fs::read(&descriptor) {
        Ok(b) => b,
        Err(e) => return failed(&format!("{}: {e}", descriptor.display())),
    };
    let options = mfdk_chart::Options { version, image };
    match mfdk_chart::write(&bytes, &options, a.library.as_deref(), &out) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => failed(&e.0),
    }
}

fn usage(e: &str) -> ExitCode {
    eprintln!("mfdk-render: {e}");
    eprintln!(
        "usage: mfdk-render --descriptor FILE --image REF --version VERSION --out DIR [--library DIR]"
    );
    ExitCode::from(2)
}

fn failed(e: &str) -> ExitCode {
    eprintln!("mfdk-render: {e}");
    ExitCode::from(1)
}
