//! Golden mode: `<binary> --mfdk-golden <scenario> <out>` runs a scenario
//! and writes its golden row to `<out>`, a row table of one row. It is a
//! mode of the function's own binary, the build that ships, and runs on
//! libmxl's index math, loaded from [`LIBMXL_PATH`], as at run time.
//!
//! A scenario is a JSON file `tests/golden/<name>.json`:
//!
//! ```json
//! {
//!   "range": [0, 110],
//!   "config": {"grain_rate": {"numerator": 50, "denominator": 1}},
//!   "inputs": {"src": "index-stamp@1"},
//!   "commands": [{"at": 100, "jam": {"tc_frames": 180000}}]
//! }
//! ```
//!
//! `range` is the indices of the function's clock domain, `config` the
//! parameters over their defaults, `members` the port names of each
//! family, `inputs` a synth per input and
//! `commands` each command at an index within the range, its arguments in
//! the codec's encoding. Every key but `range` may be left out.
//!
//! ```text
//! plain run      range, one thread          -> the row
//! perturbed run  range, a thread per tick,  -> same hashes
//!                placed anew, some late
//! later start    second half of the range,  -> same tick digests and
//!                perturbed (stateless only)    state hash
//! ```
//!
//! Every call into the function runs under the tick threads' denormal
//! mode, read back on each thread before its first call and after every
//! call. A perturbed or later-start run that differs, or a mode that does
//! not hold, fails the run (MFDK-DET-002). Golden mode runs only in a
//! release build, the profile a function ships with.

use std::path::Path;
use std::process::ExitCode;

use mfdk_describe::codec;
use mfdk_describe::declare::Commands;
use mfdk_describe::describe::Component;
use mfdk_describe::jcs;
use mfdk_describe::key::CONTENT_VERSION;
use mfdk_describe::reduce::EntryPoints;
use mfdk_describe::tick::Entry;
use mfdk_golden::{Key, Platform, Row, Table};
use mfdk_time::{IndexMath, Mxl};
use mxl_sys::{LIBMXL_PATH, Libmxl};
use serde_json::Value;

use crate::offline::{self, Mode, Scenario, Synth};

/// Why golden mode wrote no row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The scenario cannot be read or run.
    Scenario(String),
    /// A perturbed or later-start run differs from the plain run, or the
    /// denormal mode did not hold: content that a replica would not
    /// reproduce.
    Determinism(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Scenario(e) => write!(f, "scenario: {e}"),
            Error::Determinism(e) => write!(f, "MFDK-DET-002 fail: {e}"),
        }
    }
}

impl std::error::Error for Error {}

/// The scenario and out paths of `<binary> --mfdk-golden <scenario> <out>`.
fn golden_args(args: &[String]) -> Option<(&str, &str)> {
    match args {
        [_, flag, scenario, out] if flag == "--mfdk-golden" => Some((scenario, out)),
        _ => None,
    }
}

/// Golden mode as a binary's `main`, given its arguments: exit 0 with the
/// row written, 1 for a determinism failure, 2 for any other error. A
/// debug build writes no row and exits 0, `skip profile`.
///
/// ```no_run
/// fn main() -> std::process::ExitCode {
///     mfdk::golden::main::<mfdk_example_timecode::TcGen>(std::env::args())
/// }
/// ```
pub fn main<F>(args: impl IntoIterator<Item = String>) -> ExitCode
where
    F: Entry + EntryPoints + Default + Send,
    F::Config: Sync,
    F::Command: Sync,
    F::State: Clone + PartialEq + Send,
    F::Params: Send,
{
    let args: Vec<String> = args.into_iter().collect();
    let Some((scenario, out)) = golden_args(&args) else {
        eprintln!("usage: --mfdk-golden <scenario> <out>");
        return ExitCode::from(2);
    };
    if cfg!(debug_assertions) {
        eprintln!("skip profile: golden mode runs from a release build only; no row written");
        return ExitCode::SUCCESS;
    }
    // SAFETY: the path holds the domain runtime's libmxl, whose
    // initialisers need nothing from the caller.
    let libmxl = match unsafe { Libmxl::new(LIBMXL_PATH) } {
        Ok(libmxl) => libmxl,
        Err(e) => {
            eprintln!("golden mode loads libmxl from {LIBMXL_PATH}: {e}");
            return ExitCode::from(2);
        }
    };
    let path = Path::new(scenario);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".json"))
        .unwrap_or_default();
    let result = std::fs::read(path)
        .map_err(|e| Error::Scenario(format!("{scenario}: {e}")))
        .and_then(|bytes| row::<F>(name, &bytes, &Mxl::new(&libmxl)));
    let row = match result {
        Ok(row) => row,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(match e {
                Error::Determinism(_) => 1,
                Error::Scenario(_) => 2,
            });
        }
    };
    let mut table = Table::default();
    table.insert(row);
    if let Err(e) = std::fs::write(out, table.to_text()) {
        eprintln!("{out}: {e}");
        return ExitCode::from(2);
    }
    ExitCode::SUCCESS
}

/// The golden row of the scenario `name` whose JSON text is `scenario`,
/// on the arch this code runs on, with the index math `math`: libmxl's in
/// golden mode.
///
/// ```
/// use mfdk::golden;
/// use mfdk_example_timecode::TcGen;
///
/// let jam = br#"{"range": [0, 110], "commands": [{"at": 100, "jam": {"tc_frames": 0}}]}"#;
/// let row = golden::row::<TcGen>("jam", jam, &mfdk_time::Harness).unwrap();
/// assert_eq!(row.key.scenario, "jam");
/// assert!(row.outputs.contains_key("timecode"));
/// ```
pub fn row<F>(name: &str, scenario: &[u8], math: &(dyn IndexMath + Sync)) -> Result<Row, Error>
where
    F: Entry + EntryPoints + Default + Send,
    F::Config: Sync,
    F::Command: Sync,
    F::State: Clone + PartialEq + Send,
    F::Params: Send,
{
    let bad = |e: String| Error::Scenario(e);
    if name.is_empty() || name.contains(['/', '.']) {
        return Err(bad(format!("{name:?} is no scenario name")));
    }
    let value = jcs::from_slice(scenario).map_err(bad)?;
    let s = value
        .as_object()
        .ok_or_else(|| bad("a scenario is an object".into()))?;
    const KEYS: [&str; 5] = ["range", "config", "members", "inputs", "commands"];
    if let Some(key) = s.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return Err(bad(format!("a scenario has no key {key}")));
    }
    let range = match s.get("range").and_then(Value::as_array).map(Vec::as_slice) {
        Some([start, end]) => match (start.as_u64(), end.as_u64()) {
            (Some(start), Some(end)) => start..end,
            _ => return Err(bad("range holds two indices".into())),
        },
        _ => return Err(bad("range is [start, end]".into())),
    };
    let config = s
        .get("config")
        .cloned()
        .unwrap_or_else(|| Value::Object(Default::default()));
    let config = offline::config_of::<F>(&config).map_err(|e| bad(format!("config: {e}")))?;
    let mut run = Scenario::<F>::new(config);
    let object = |key| part(s, key, "an object", Value::as_object);
    for (family, names) in object("members")?.into_iter().flatten() {
        let names = names
            .as_array()
            .and_then(|names| {
                let names = names.iter().map(|n| n.as_str().map(str::to_owned));
                names.collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| bad(format!("members of {family}: a list of port names")))?;
        run.members.insert(family.clone(), names);
    }
    for (port, synth) in object("inputs")?.into_iter().flatten() {
        let synth = synth
            .as_str()
            .and_then(Synth::named)
            .ok_or_else(|| bad(format!("input {port}: no synth {synth}")))?;
        run.inputs.insert(port.clone(), synth);
    }
    let commands = part(s, "commands", "a list", Value::as_array)?;
    for cmd in commands.into_iter().flatten() {
        run.commands.push(command::<F>(cmd).map_err(bad)?);
    }

    let fails = |e: offline::Error| match e {
        offline::Error::FpMode(_) => Error::Determinism(e.to_string()),
        e => bad(e.to_string()),
    };
    let setup = run.setup().map_err(fails)?;
    // The plain run's own value is held through the perturbed run, so no
    // perturbed tick's value lands at its address.
    let (plain, _held) = run
        .run(&setup, range.clone(), Mode::Hash, math)
        .map_err(fails)?;
    let (perturbed, _) = run
        .run(&setup, range.clone(), Mode::Perturb(&plain.outcomes), math)
        .map_err(fails)?;
    if perturbed.hashes != plain.hashes {
        return Err(Error::Determinism(format!(
            "{name}: the perturbed run's hashes differ: {:?} and {:?}",
            plain.hashes, perturbed.hashes
        )));
    }
    // A joiner of a stateless function starts at a later tick from the
    // state alone: so does this run, and each tick it shares with the
    // plain run must hash alike.
    let ticks = (range.end - range.start).div_ceil(setup.block);
    if setup.stateless && ticks > 1 {
        let skip = ticks / 2;
        let later = range.start + skip * setup.block;
        let (shifted, _) = run
            .run(
                &setup,
                later..range.end,
                Mode::Perturb(&plain.outcomes),
                math,
            )
            .map_err(fails)?;
        let differs = plain.ticks.iter().find_map(|(output, digests)| {
            let from = &digests[skip as usize..];
            let at = from
                .iter()
                .zip(&shifted.ticks[output])
                .position(|(a, b)| a != b)?;
            Some(format!("{output} at {}", later + at as u64 * setup.block))
        });
        if let Some(what) = differs.or_else(|| {
            (shifted.hashes.state != plain.hashes.state).then(|| "the state".to_owned())
        }) {
            return Err(Error::Determinism(format!(
                "{name}: the run from the later start {later} differs in {what}"
            )));
        }
    }
    let state_version = mfdk_describe::descriptor::descriptor::<F>()
        .ok()
        .and_then(|d| d["components"][0]["state"]["version"].as_u64())
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| bad("the state declares no version".into()))?;
    let key = Key::new(
        name,
        Platform::host().triple,
        [CONTENT_VERSION, F::mfdk_compute_version(), state_version],
    );
    let outputs = plain
        .hashes
        .outputs
        .iter()
        .map(|(n, h)| (n.as_str(), h.as_str()));
    Ok(Row::new(key, outputs, &plain.hashes.state))
}

/// The part `key` of the scenario `s`, which must be `what`; `None` when it is
/// left out.
fn part<'s, T>(
    s: &'s serde_json::Map<String, Value>,
    key: &str,
    what: &str,
    read: impl Fn(&'s Value) -> Option<T>,
) -> Result<Option<T>, Error> {
    let part = |v| read(v).ok_or_else(|| Error::Scenario(format!("{key} must be {what}")));
    s.get(key).map(part).transpose()
}

/// A command of the scenario: `{"at": <index>, "<name>": {<args>}}`.
fn command<F: Component>(value: &Value) -> Result<(u64, F::Command), String> {
    let entry = value.as_object().ok_or("a command is an object")?;
    let at = entry
        .get("at")
        .and_then(Value::as_u64)
        .ok_or("a command has an index at")?;
    let mut named = entry.iter().filter(|(k, _)| *k != "at");
    let (Some((name, args)), None) = (named.next(), named.next()) else {
        return Err("a command names one command beside at".into());
    };
    let decl = F::Command::commands()
        .into_iter()
        .find(|c| &c.name == name)
        .ok_or_else(|| format!("no command {name}"))?;
    let ty = decl.args_type();
    let full = codec::encode(&ty, args)
        .and_then(|bytes| codec::decode(&ty, &bytes))
        .map_err(|e| format!("command {name}: {e}"))?;
    let cmd = F::Command::from_args(name, &full)
        .ok_or_else(|| format!("no command {name}"))?
        .map_err(|e| format!("command {name}: {e}"))?;
    Ok((at, cmd))
}

#[cfg(test)]
mod tests {
    use super::golden_args;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn golden_mode_takes_the_flag_a_scenario_and_an_out_path() {
        let plain = args(&["bin", "--mfdk-golden", "s.json", "out"]);
        assert_eq!(golden_args(&plain), Some(("s.json", "out")));
        let wrong = args(&["bin", "--golden", "s.json", "out"]);
        assert_eq!(golden_args(&wrong), None);
        assert_eq!(
            golden_args(&args(&["bin", "--mfdk-golden", "s.json"])),
            None
        );
    }
}
