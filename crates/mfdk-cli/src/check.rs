//! `mfdk check`: a function's checks in one run, each result named by
//! its step and, where it has one, its check id, and the report of them
//! all.
//!
//! ```text
//! skills       the project skills against the ones this mfdk ships
//! environment  the lock against the BOM's content pins and this mfdk's  MFDK-PIN-001
//!              commit; host findings that fail nothing
//! build        each declared triple's release build; clippy, with the   MFDK-LNT-001,
//!              compute crate's deny list; the binary's float math;     -003, -004
//!              describe without cfg
//! unit         cargo test on the host
//! golden       the dry run on the host's triple                          MFDK-DET-002,
//!                                                                        MFDK-GLD-001
//! keys         against the highest vX.Y.Z tag below HEAD                 MFDK-KEY-001..003
//! rt           a hard-rt `process`: the RT deny list over the library,  MFDK-LNT-002
//!              the no-allocation test, under RealtimeSanitizer too, and
//!              a soak timing it per tick, as findings
//! budget       the descriptor's computeUs against admission at every
//!              rate and the smallest and largest block
//! decisions    the descriptor's provisional marks                        MFDK-DEC-001
//! kind         on request: a scratch cluster and the native image
//! ```
//!
//! The other declared triple's unit and golden results are `skip` with
//! reason `ci`: only a native run of that arch, CI's other cell, runs
//! them; `mfdk check --merge` over both cells' reports checks that it
//! did.

mod kind;
mod rt;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};

use mfdk_describe::descriptor::command_step;
use mfdk_golden::{Platform, Row, Table, check as golden};
use serde_json::{Value, json};

use crate::bless::{self, Computed, Fail, Function, Golden};

/// The BOM this mfdk is built with: what a function's lock must hold.
const BOM: &str = include_str!("../../../bom/bom.yaml");

/// The skip reasons that never count against a required step.
const EXEMPT: [&str; 4] = ["ci", "no_previous", "emulation", "mfdk_ci"];

/// The lines of a command's output a result keeps.
const TAIL: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Skills,
    Environment,
    Build,
    Unit,
    Golden,
    Keys,
    Rt,
    Budget,
    Decisions,
    Kind,
}

impl Step {
    const ALL: [Step; 10] = [
        Step::Skills,
        Step::Environment,
        Step::Build,
        Step::Unit,
        Step::Golden,
        Step::Keys,
        Step::Rt,
        Step::Budget,
        Step::Decisions,
        Step::Kind,
    ];

    fn name(self) -> &'static str {
        match self {
            Step::Skills => "skills",
            Step::Environment => "environment",
            Step::Build => "build",
            Step::Unit => "unit",
            Step::Golden => "golden",
            Step::Keys => "keys",
            Step::Rt => "rt",
            Step::Budget => "budget",
            Step::Decisions => "decisions",
            Step::Kind => "kind",
        }
    }
}

/// The parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    require: Vec<Step>,
    kind: bool,
    builder: Option<String>,
    runtime: Option<String>,
    json: bool,
    base: Option<String>,
    /// The change is marked breaking, as a `!` in a pull request's title
    /// marks it for release-please.
    breaking: bool,
    manifest: PathBuf,
    /// The reports of each CI cell, to check against each other.
    merge: Vec<PathBuf>,
}

impl Options {
    pub fn parse(args: &[String]) -> Result<Options, String> {
        let mut options = Options {
            require: Vec::new(),
            kind: false,
            builder: None,
            runtime: None,
            json: false,
            base: None,
            breaking: false,
            manifest: "Cargo.toml".into(),
            merge: Vec::new(),
        };
        let mut merge = false;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || crate::option_value(arg, &mut args);
            match arg.as_str() {
                "--kind" => options.kind = true,
                "--builder" => options.builder = Some(value()?),
                "--runtime" => options.runtime = Some(value()?),
                "--require" => {
                    let name = value()?;
                    let step = Step::ALL.into_iter().find(|s| s.name() == name);
                    let names: Vec<_> = Step::ALL.iter().map(|s| s.name()).collect();
                    options.require.push(step.ok_or_else(|| {
                        format!("--require takes one of {}, not {name}", names.join(", "))
                    })?);
                }
                "--format" => match value()?.as_str() {
                    "json" => options.json = true,
                    other => return Err(format!("--format is json, not {other}")),
                },
                "--base" => options.base = Some(value()?),
                "--breaking" => options.breaking = true,
                "--manifest-path" => options.manifest = value()?.into(),
                "--merge" => merge = true,
                flag if flag.starts_with('-') => return Err(format!("unknown argument {flag}")),
                path if merge => options.merge.push(path.into()),
                other => return Err(format!("unknown argument {other}")),
            }
        }
        if merge && options.merge.len() < 2 {
            return Err("--merge takes the reports of two cells or more".into());
        }
        options.kind |= options.require.contains(&Step::Kind);
        if !options.kind && (options.builder.is_some() || options.runtime.is_some()) {
            return Err("--builder and --runtime need --kind or --require kind".into());
        }
        Ok(options)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Pass,
    Fail,
    Skip,
    Error,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Pass => "pass",
            Status::Fail => "fail",
            Status::Skip => "skip",
            Status::Error => "error",
        }
    }
}

/// One result: a step's, of a check id and a triple where it has them.
#[derive(Debug, Clone, PartialEq)]
struct Outcome {
    step: Step,
    id: Option<&'static str>,
    triple: Option<String>,
    status: Status,
    reason: String,
    expected: String,
    observed: String,
    evidence: Vec<String>,
}

impl Outcome {
    fn new(step: Step, id: Option<&'static str>, status: Status, reason: &str) -> Outcome {
        Outcome {
            step,
            id,
            triple: None,
            status,
            reason: reason.lines().next().unwrap_or_default().to_owned(),
            expected: String::new(),
            observed: String::new(),
            evidence: Vec::new(),
        }
    }

    fn on(mut self, triple: &str) -> Outcome {
        self.triple = Some(triple.to_owned());
        self
    }

    fn saw(mut self, expected: &str, observed: &str) -> Outcome {
        self.expected = expected.to_owned();
        self.observed = observed.to_owned();
        self
    }

    fn json(&self) -> Value {
        json!({
            "step": self.step.name(),
            "id": self.id,
            "triple": self.triple,
            "status": self.status.name(),
            "reason": self.reason,
            "expected": self.expected,
            "observed": self.observed,
            "evidence": self.evidence,
        })
    }
}

/// Something worth acting on that fails no step, and who acts: `host`,
/// a change to the machine, or `review`, one for the pull request's
/// reviewer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Finding {
    step: Step,
    fix: &'static str,
    message: String,
}

#[derive(Debug, Default)]
struct Report {
    function: String,
    required: Vec<Step>,
    outcomes: Vec<Outcome>,
    findings: Vec<Finding>,
    /// The blocks whose soak measured above `computeUs`, in words, or empty.
    /// It stands in the soak's reason and in the last line.
    above: String,
}

impl Report {
    fn push(&mut self, outcome: Outcome) {
        self.outcomes.push(outcome);
    }

    fn find(&mut self, step: Step, fix: &'static str, message: String) {
        self.findings.push(Finding { step, fix, message });
    }

    /// 2 on any `error`, else 1 on any `fail` or a required step that has
    /// no result or skipped other than for an exempt reason, else 0.
    fn exit(&self) -> u8 {
        let any = |status| self.outcomes.iter().any(|o| o.status == status);
        let unmet = |step: &Step| {
            let mut of = self.outcomes.iter().filter(|o| o.step == *step).peekable();
            of.peek().is_none()
                || of.any(|o| o.status == Status::Skip && !EXEMPT.contains(&o.reason.as_str()))
        };
        let refused = self
            .outcomes
            .iter()
            .any(|o| o.step == Step::Skills && o.status == Status::Fail);
        if refused {
            3
        } else if any(Status::Error) {
            2
        } else if any(Status::Fail) || self.required.iter().any(unmet) {
            1
        } else {
            0
        }
    }

    fn json(&self) -> Value {
        json!({
            "format": "mfdk-check-report/v1",
            "function": self.function,
            "host": Platform::host().triple,
            "required": self.required.iter().map(|s| s.name()).collect::<Vec<_>>(),
            "exit": self.exit(),
            "results": self.outcomes.iter().map(Outcome::json).collect::<Vec<_>>(),
            "findings": self.findings.iter().map(|f| json!({
                "step": f.step.name(),
                "fix": f.fix,
                "message": f.message,
            })).collect::<Vec<_>>(),
        })
    }

    /// The exit code in words, with a soak above `computeUs`, which does
    /// not change it.
    fn verdict(&self) -> String {
        let exit = format!("exit {}", self.exit());
        if self.above.is_empty() {
            exit
        } else {
            format!("{exit}; finding: {}", self.above)
        }
    }

    fn print(&self) {
        for o in &self.outcomes {
            let mut line = format!("{:<5} {}", o.status.name(), o.step.name());
            for part in [o.id, o.triple.as_deref()].into_iter().flatten() {
                line += &format!(" {part}");
            }
            if !o.reason.is_empty() {
                line += &format!(": {}", o.reason);
            }
            println!("{line}");
            if o.status != Status::Pass && o.observed != o.reason {
                for l in o.observed.lines() {
                    println!("      {l}");
                }
            }
        }
        for f in &self.findings {
            println!("finding {} ({}): {}", f.step.name(), f.fix, f.message);
        }
    }
}

pub fn run(options: &Options) -> ExitCode {
    if !options.merge.is_empty() {
        return merge(&options.merge);
    }
    let result = Function::locate(&options.manifest).and_then(|function| {
        let report = check(&function, options);
        let path = function.target.join("mfdk/check/report.json");
        fs::create_dir_all(path.parent().expect("a directory"))?;
        let text = serde_json::to_string_pretty(&report.json())?;
        fs::write(&path, format!("{text}\n"))?;
        if options.json {
            println!("{text}");
        } else {
            report.print();
            println!("{}; report {}", report.verdict(), path.display());
        }
        Ok(report.exit())
    });
    match result {
        Ok(code) => ExitCode::from(code),
        Err(Fail(code, message)) => {
            eprintln!("{message}");
            ExitCode::from(code)
        }
    }
}

fn check(function: &Function, options: &Options) -> Report {
    let mut report = Report {
        function: function.package.clone(),
        required: options.require.clone(),
        ..Report::default()
    };
    let host = Platform::host().triple;
    let start = |step: Step| crate::started(step.name());
    start(Step::Skills);
    if !skills(function, &mut report) {
        return report;
    }
    start(Step::Environment);
    environment(function, &mut report);
    start(Step::Build);
    let triples = match function.triples() {
        Ok(triples) => triples,
        Err(Fail(_, message)) => {
            report.push(Outcome::new(Step::Build, None, Status::Error, &message));
            Vec::new()
        }
    };
    let built = build(function, &triples, &mut report);
    if built {
        start(Step::Unit);
        unit(function, &triples, &mut report);
        let rows = golden_step(function, options.base.as_deref(), &mut report);
        start(Step::Keys);
        keys(function, rows.as_deref(), options.breaking, &mut report);
    } else {
        let why = format!("{host} did not build");
        for step in [Step::Unit, Step::Golden, Step::Keys] {
            report.push(Outcome::new(step, None, Status::Skip, "build").saw("", &why));
        }
    }
    start(Step::Rt);
    rt::rt(function, built, &triples, &mut report);
    start(Step::Budget);
    rt::budget(function, &mut report);
    start(Step::Decisions);
    decisions(function, &mut report);
    if options.kind {
        start(Step::Kind);
    }
    kind::check(function, options, built, &triples, &mut report);
    report
}

/// Runs `command`: its output, or why it could not start.
fn output(command: &mut Command) -> Result<Output, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    command.output().map_err(|e| format!("{program}: {e}"))
}

/// The last [`TAIL`] lines of `bytes`.
fn tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(TAIL)..].join("\n")
}

/// The first error line of clippy's output `text`.
fn first_error(text: &str) -> &str {
    text.lines()
        .find(|l| l.starts_with("error"))
        .unwrap_or("clippy failed")
}

// --- environment ---

/// A package of a `Cargo.lock`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Package {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
}

/// The packages of the `Cargo.lock` text `lock`.
fn packages(lock: &str) -> Vec<Package> {
    let mut out: Vec<Package> = Vec::new();
    for line in lock.lines() {
        if line == "[[package]]" {
            out.push(Package::default());
            continue;
        }
        let (Some(p), Some((key, value))) = (out.last_mut(), line.split_once(" = ")) else {
            continue;
        };
        let value = value.trim_matches('"').to_owned();
        match key {
            "name" => p.name = value,
            "version" => p.version = value,
            "source" => p.source = Some(value),
            "checksum" => p.checksum = Some(value),
            _ => {}
        }
    }
    out
}

/// The BOM's content pins: name, version and checksum each.
fn content_pins(bom: &str) -> Vec<(String, String, String)> {
    let mut pins: Vec<(String, String, String)> = Vec::new();
    let block = bom
        .lines()
        .skip_while(|l| *l != "contentPins:")
        .skip(1)
        .take_while(|l| l.is_empty() || l.starts_with(' '));
    for line in block {
        if let Some(name) = line.strip_prefix("  ").and_then(|l| l.strip_suffix(':')) {
            if !name.starts_with(' ') {
                pins.push((name.to_owned(), String::new(), String::new()));
            }
        } else if let Some(pin) = pins.last_mut() {
            if let Some(v) = line.trim().strip_prefix("version: ") {
                pin.1 = v.to_owned();
            } else if let Some(c) = line.trim().strip_prefix("checksum: ") {
                pin.2 = c.to_owned();
            }
        }
    }
    pins
}

/// What breaks MFDK-PIN-001 in the `Cargo.lock` text `lock`: a content
/// pin of `bom` at another version or checksum, or beside another
/// version; no `mfdk` package; or `mfdk` by git at another commit than
/// `source_rev`, the one this mfdk is built from. A path dependency, a
/// checkout, pins no commit.
fn pin_failures(bom: &str, lock: &str, source_rev: Option<&str>) -> Vec<String> {
    let packages = packages(lock);
    let mut bad = Vec::new();
    for (name, version, checksum) in content_pins(bom) {
        let mut found: Vec<String> = packages
            .iter()
            .filter(|p| p.name == name)
            .map(|p| format!("{} {}", p.version, p.checksum.as_deref().unwrap_or("-")))
            .collect();
        found.sort();
        let want = format!("{version} {checksum}");
        if found != [want.clone()] {
            let absent = if found.is_empty() {
                ": depend on it also where nothing uses it, as the compute/Cargo.toml of mfdk new does"
            } else {
                ""
            };
            bad.push(format!(
                "the BOM pins {name} {want}, Cargo.lock holds [{}]{absent}",
                found.join(", ")
            ));
        }
    }
    let mfdk: Vec<&Package> = packages.iter().filter(|p| p.name == "mfdk").collect();
    if mfdk.is_empty() {
        bad.push("Cargo.lock holds no mfdk package".into());
    }
    for p in mfdk {
        let rev = p
            .source
            .as_deref()
            .and_then(|s| s.rsplit_once('#'))
            .map(|(_, r)| r);
        if let (Some(rev), Some(own)) = (rev, source_rev)
            && rev != own
        {
            bad.push(format!(
                "the function pins the MFDK at {rev}, this mfdk is built from {own}: \
                 run the builder image of {rev}"
            ));
        }
    }
    bad
}

/// The kernel's TAI offset: CLOCK_TAI less CLOCK_REALTIME, in whole
/// seconds.
fn tai_offset() -> i64 {
    let read = |clock| {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid, writable timespec for the call, and
        // both clocks exist on every Linux kernel MFDK runs on.
        unsafe { libc::clock_gettime(clock, &mut ts) };
        i128::from(ts.tv_sec) * 1_000_000_000 + i128::from(ts.tv_nsec)
    };
    let ns = read(libc::CLOCK_TAI) - read(libc::CLOCK_REALTIME);
    i64::try_from((ns + 500_000_000).div_euclid(1_000_000_000)).unwrap_or(i64::MAX)
}

fn environment(function: &Function, report: &mut Report) {
    let step = Step::Environment;
    let path = function.root.join("Cargo.lock");
    let outcome = match fs::read_to_string(&path) {
        Ok(lock) => match pin_failures(BOM, &lock, crate::new::SOURCE_REV) {
            bad if bad.is_empty() => Outcome::new(step, Some("MFDK-PIN-001"), Status::Pass, ""),
            bad => Outcome::new(step, Some("MFDK-PIN-001"), Status::Fail, &bad[0]).saw(
                "the BOM's content pins and this mfdk's commit",
                &bad.join("\n"),
            ),
        },
        Err(e) => Outcome::new(
            step,
            Some("MFDK-PIN-001"),
            Status::Error,
            &format!("{}: {e}", path.display()),
        ),
    };
    report.push(outcome);
    if !Path::new(mxl_sys::LIBMXL_PATH).exists() {
        let message = format!(
            "no domain runtime: golden mode loads {}",
            mxl_sys::LIBMXL_PATH
        );
        report.find(step, "host", message);
    }
    if tai_offset() == 0 {
        let message = "the kernel holds no TAI offset, so CLOCK_TAI equals CLOCK_REALTIME".into();
        report.find(step, "host", message);
    }
}

// --- build ---

/// Whether the toolchain cargo runs here has the standard library of
/// `triple`.
fn installed(triple: &str) -> Result<bool, String> {
    let out = output(Command::new("rustc").args(["--print", "sysroot"]))?;
    let sysroot = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    Ok(sysroot
        .join("lib/rustlib")
        .join(triple)
        .join("lib")
        .is_dir())
}

/// What the host builder's linker prints for the other arch, whose
/// domain runtime it does not hold.
const HOST_BUILDER: &str = "mfdk-builder: this builder holds the ";

/// The outcome of `triple`'s release build. The other arch's, which its
/// own CI cell builds natively, skips with reason `ci` where this machine
/// cannot build it: no target in the toolchain, or the host builder's
/// linker refusing it. The host's fails on any failure.
fn build_outcome(
    triple: &str,
    other: bool,
    installed: bool,
    build: impl FnOnce() -> Result<(), String>,
) -> Outcome {
    let step = Step::Build;
    let ci = |why: &str| {
        Outcome::new(step, None, Status::Skip, "ci").saw(
            "a release build",
            &format!("{why}; the {triple} cell of CI builds it natively"),
        )
    };
    if !installed && other {
        return ci(&format!("the toolchain here has no {triple} target"));
    }
    if !installed {
        return Outcome::new(
            step,
            None,
            Status::Error,
            &format!("the toolchain has no {triple} target"),
        );
    }
    match build() {
        Ok(()) => Outcome::new(step, None, Status::Pass, ""),
        Err(message) if other && message.contains(HOST_BUILDER) => {
            ci("this builder links the host's arch only")
        }
        Err(message) => {
            Outcome::new(step, None, Status::Fail, &message).saw("a release build", &message)
        }
    }
}

/// Builds every declared triple and lints; whether the host's triple
/// built.
fn build(function: &Function, triples: &[&str], report: &mut Report) -> bool {
    let step = Step::Build;
    let host = Platform::host().triple;
    let mut built = false;
    let flags = ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"]
        .into_iter()
        .find(|v| std::env::var_os(v).is_some());
    for triple in triples {
        let outcome = match (flags, installed(triple)) {
            (Some(var), _) => Outcome::new(
                step,
                None,
                Status::Error,
                &format!("{var} makes the build another than the release; unset it"),
            ),
            (_, Err(e)) => Outcome::new(step, None, Status::Error, &e),
            (None, Ok(has)) => build_outcome(triple, *triple != host, has, || {
                function
                    .build_runner(triple)
                    .map(drop)
                    .map_err(|Fail(_, message)| message)
            }),
        };
        built |= *triple == host && outcome.status == Status::Pass;
        report.push(outcome.on(triple));
    }

    let clippy = output(
        Command::new("cargo")
            .args(["clippy", "--workspace", "--all-targets", "--locked"])
            .arg("--manifest-path")
            .arg(&function.manifest)
            .args(["--", "-D", "warnings"]),
    );
    report.push(match clippy {
        Ok(out) if out.status.success() => {
            Outcome::new(step, Some("MFDK-LNT-001"), Status::Pass, "")
        }
        Ok(out) => {
            let text = tail(&out.stderr);
            let first = first_error(&text);
            Outcome::new(step, Some("MFDK-LNT-001"), Status::Fail, first).saw(
                "clippy -D warnings, the compute crate's deny list included",
                &text,
            )
        }
        Err(e) => Outcome::new(step, Some("MFDK-LNT-001"), Status::Error, &e),
    });

    // MFDK's runtime pulls num-traits with std; pruned, the graph still
    // prints every crate the function reaches with the features the
    // build unifies.
    for triple in triples {
        let tree = output(
            Command::new("cargo")
                .args(["tree", "--locked", "-e", "normal,no-proc-macro"])
                .args(["--prune", "mfdk"])
                .args(["--prefix", "none", "--format", "{p}|{f}"])
                .arg("--manifest-path")
                .arg(&function.manifest)
                .args(["-p", &function.package, "--target", triple]),
        );
        let outcome = match tree {
            Ok(out) if out.status.success() => {
                let found = mfdk_lint::float_math(&String::from_utf8_lossy(&out.stdout));
                lint(step, "MFDK-LNT-003", found)
            }
            Ok(out) => Outcome::new(
                step,
                Some("MFDK-LNT-003"),
                Status::Error,
                &tail(&out.stderr),
            ),
            Err(e) => Outcome::new(step, Some("MFDK-LNT-003"), Status::Error, &e),
        };
        report.push(outcome.on(triple));
    }

    let mut found = Vec::new();
    for path in sources(&function.dir, &function.target) {
        let text = fs::read_to_string(&path).unwrap_or_default();
        match mfdk_lint::describe(&text) {
            Ok(f) => found.extend(f.into_iter().map(|f| mfdk_lint::Finding {
                message: format!("{}: {}", path.display(), f.message),
                ..f
            })),
            Err(e) => found.push(mfdk_lint::Finding {
                id: "MFDK-LNT-004",
                message: format!("{}: {e}", path.display()),
            }),
        }
    }
    report.push(lint(step, "MFDK-LNT-004", found));
    built
}

fn lint(step: Step, id: &'static str, found: Vec<mfdk_lint::Finding>) -> Outcome {
    match found.first() {
        None => Outcome::new(step, Some(id), Status::Pass, ""),
        Some(first) => {
            let all: Vec<String> = found.iter().map(|f| f.message.clone()).collect();
            Outcome::new(step, Some(id), Status::Fail, &first.message).saw("", &all.join("\n"))
        }
    }
}

/// The Rust sources under `dir`, outside `target` and hidden directories,
/// in path order.
fn sources(dir: &Path, target: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(d) = dirs.pop() {
        for entry in fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            let hidden = entry.file_name().to_string_lossy().starts_with('.');
            if path.is_dir() && !hidden && path != target && !path.ends_with("target") {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

// --- unit ---

/// The tests that ran, passed or failed, by libtest's `test result` lines
/// in `stdout`.
fn tests_run(stdout: &str) -> u64 {
    let mut n = 0;
    for line in stdout.lines() {
        let Some(counts) = line.split_once("test result: ").map(|(_, c)| c) else {
            continue;
        };
        for part in counts.split(';') {
            let mut words = part.split_whitespace().rev();
            let (Some(kind), Some(count)) = (words.next(), words.next()) else {
                continue;
            };
            if kind == "passed" || kind == "failed" {
                n += count.parse::<u64>().unwrap_or(0);
            }
        }
    }
    n
}

fn unit(function: &Function, triples: &[&str], report: &mut Report) {
    let step = Step::Unit;
    let host = Platform::host().triple;
    let test = output(
        Command::new("cargo")
            .args(["test", "--workspace", "--locked", "--manifest-path"])
            .arg(&function.manifest),
    );
    let outcome = match test {
        Err(e) => Outcome::new(step, None, Status::Error, &e),
        Ok(out) => {
            let ran = tests_run(&String::from_utf8_lossy(&out.stdout));
            if !out.status.success() {
                let text = format!("{}\n{}", tail(&out.stdout), tail(&out.stderr));
                Outcome::new(step, None, Status::Fail, "cargo test failed")
                    .saw("every test passes", &text)
            } else if ran == 0 {
                Outcome::new(step, None, Status::Fail, "cargo test ran no test")
            } else {
                Outcome::new(step, None, Status::Pass, &format!("{ran} tests"))
            }
        }
    };
    report.push(outcome.on(host));
    for triple in triples.iter().filter(|t| **t != host) {
        report.push(Outcome::new(step, None, Status::Skip, "ci").on(triple));
    }
}

// --- golden ---

/// The dry run on the host's triple; the native rows it computed.
fn golden_step(function: &Function, base: Option<&str>, report: &mut Report) -> Option<Vec<Row>> {
    let step = Step::Golden;
    let id = Some("MFDK-GLD-001");
    let host = Platform::host().triple;
    let computed = function.base(base).and_then(|(base, notice)| {
        if let Some(message) = notice {
            report.findings.push(Finding {
                step,
                fix: "review",
                message,
            });
        }
        let g = Golden::of(function, &base)?;
        let rows = bless::compute(function, &g, false)?;
        Ok((g, rows))
    });
    let (g, rows) = match computed {
        Ok(found) => found,
        Err(Fail(_, message)) => {
            report.push(Outcome::new(step, id, Status::Error, &message).on(host));
            return None;
        }
    };
    let Computed {
        native, unstable, ..
    } = rows;
    for triple in g.triples.iter().filter(|t| **t != host) {
        report.push(Outcome::new(step, id, Status::Skip, "ci").on(triple));
    }
    if !g.triples.contains(&host) {
        report.push(Outcome::new(step, id, Status::Skip, "not_declared").on(host));
        return Some(native);
    }
    if g.scenarios.is_empty() {
        let outcome = Outcome::new(step, id, Status::Fail, "no golden scenario in tests/golden");
        report.push(outcome.on(host));
        return Some(native);
    }
    for message in &unstable {
        let outcome = Outcome::new(step, Some("MFDK-DET-002"), Status::Fail, message);
        report.push(outcome.on(host));
    }
    let findings = golden::check(&native, &[], &g.committed, &g.base, &g.matrix);
    for finding in &findings {
        let outcome = Outcome::new(step, id, Status::Fail, &finding.to_string());
        report.push(outcome.on(host));
    }
    for key in golden::pruned(&g.committed, &g.base, &g.matrix) {
        let message = format!("{key}: a merged row, removed by this branch");
        report.find(step, "review", message);
    }
    if unstable.is_empty() && findings.is_empty() {
        let rows = format!("{} rows", native.len());
        report.push(Outcome::new(step, id, Status::Pass, &rows).on(host));
    }
    Some(native)
}

// --- keys ---

/// `vX.Y.Z` as numbers.
fn release_version(tag: &str) -> Option<[u64; 3]> {
    let mut parts = tag.strip_prefix('v')?.split('.');
    let mut version = [0; 3];
    for v in &mut version {
        *v = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then_some(version)
}

/// The highest `vX.Y.Z` tag of `merged`, the tags reachable from HEAD,
/// that is not one of `at_head`, those pointing at HEAD.
fn last_release(merged: &str, at_head: &str) -> Option<String> {
    let head: BTreeSet<&str> = at_head.lines().collect();
    merged
        .lines()
        .filter(|t| !head.contains(t))
        .filter_map(|t| Some((release_version(t)?, t)))
        .max()
        .map(|(_, t)| t.to_owned())
}

/// MFDK-KEY-001 and -002: the native rows whose key the release's rows
/// hold with other output hashes, and those with the same outputs and
/// another state hash.
fn content_changes(native: &[Row], released: &Table) -> (Vec<String>, Vec<String>) {
    let (mut outputs, mut state) = (Vec::new(), Vec::new());
    for row in native {
        match released.get(&row.key) {
            Some(r) if r.outputs != row.outputs => outputs.push(row.key.to_string()),
            Some(r) if r.state != row.state => state.push(row.key.to_string()),
            _ => {}
        }
    }
    (outputs, state)
}

fn keys(function: &Function, native: Option<&[Row]>, breaking: bool, report: &mut Report) {
    let step = Step::Keys;
    let ids = ["MFDK-KEY-001", "MFDK-KEY-002", "MFDK-KEY-003"];
    let all = |report: &mut Report, status, reason: &str, observed: &str| {
        for id in ids {
            report.push(Outcome::new(step, Some(id), status, reason).saw("", observed));
        }
    };
    let git = |args: &[&str]| {
        bless::run_ok(Command::new("git").arg("-C").arg(&function.dir).args(args))
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    };
    let tag = match git(&["rev-parse", "--is-shallow-repository"]) {
        Err(Fail(_, e)) => return all(report, Status::Error, "no_baseline", &e),
        Ok(shallow) if shallow == "true" => {
            let why = "a shallow clone: fetch the whole history to compare with the last release";
            return all(report, Status::Error, "no_baseline", why);
        }
        Ok(_) => {
            let merged = git(&["tag", "--merged", "HEAD", "--list", "v*"]);
            let at_head = git(&["tag", "--points-at", "HEAD"]);
            match (merged, at_head) {
                (Ok(m), Ok(h)) => last_release(&m, &h),
                (Err(Fail(_, e)), _) | (_, Err(Fail(_, e))) => {
                    return all(report, Status::Error, "no_baseline", &e);
                }
            }
        }
    };
    let Some(tag) = tag else {
        return all(
            report,
            Status::Skip,
            "first_release",
            "no vX.Y.Z tag below HEAD",
        );
    };

    let released = git(&["show", &format!("{tag}:./mfdk.lock.json")])
        .map_err(|Fail(_, e)| e)
        .and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string()));
    let now = fs::read(function.dir.join("mfdk.lock.json"))
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|e| e.to_string()));
    let at = format!("against {tag}");
    match native {
        None => {
            for id in &ids[..2] {
                report.push(Outcome::new(step, Some(*id), Status::Skip, "golden"));
            }
        }
        Some(native) => match function.base_rows(&tag) {
            Err(Fail(_, e)) => {
                for id in &ids[..2] {
                    report.push(Outcome::new(step, Some(*id), Status::Error, &e));
                }
            }
            Ok(rows) => {
                let (outputs, state) = content_changes(native, &rows);
                let changed = |id, keys: Vec<String>, what: &str| match keys.first() {
                    None => Outcome::new(step, Some(id), Status::Pass, &at),
                    Some(first) => Outcome::new(
                        step,
                        Some(id),
                        Status::Fail,
                        &format!("{first}: {what} changed {at} without a version bump"),
                    )
                    .saw(&format!("the rows of {tag}"), &keys.join("\n")),
                };
                report.push(changed(ids[0], outputs, "the output"));
                report.push(changed(ids[1], state, "the state"));
            }
        },
    }
    // MFDK-KEY-003: a released command changed or dropped needs a major
    // version of the package, by the rule of a release's mfdk-compare,
    // or a change marked breaking, which release-please bumps to one.
    let tagged = tag.trim_start_matches('v');
    report.push(match (released, now) {
        (Ok(released), Ok(now)) => {
            let step_of = command_step(
                &released["commands"],
                tagged,
                &now["commands"],
                &function.version,
            );
            match step_of {
                None => Outcome::new(
                    step,
                    Some(ids[2]),
                    Status::Error,
                    &format!(
                        "the package version {} is no MAJOR.MINOR.PATCH",
                        function.version
                    ),
                ),
                Some(s) if !s.refused() => Outcome::new(step, Some(ids[2]), Status::Pass, &at),
                Some(_) if breaking => Outcome::new(
                    step,
                    Some(ids[2]),
                    Status::Pass,
                    &format!("{at}, marked breaking"),
                ),
                Some(s) => Outcome::new(
                    step,
                    Some(ids[2]),
                    Status::Fail,
                    &format!(
                        "{} {at} without a major version: {} over {tagged}",
                        s.changes[0], function.version
                    ),
                )
                .saw(
                    "each command of the release unchanged, or a major version",
                    &s.changes.join("\n"),
                ),
            }
        }
        (Err(e), _) | (_, Err(e)) => Outcome::new(step, Some(ids[2]), Status::Error, &e),
    });
}

// --- decisions ---

/// The project skills against the ones this mfdk ships: off them, the
/// check refuses before any other step, naming the pin and `mfdk skills
/// sync`: a sync by the mfdk of another commit writes that one's skills.
fn skills(function: &Function, report: &mut Report) -> bool {
    let (step, id) = (Step::Skills, Some("MFDK-SKL-001"));
    let outcome = match crate::skills::stale(&crate::skills::Place::project(&function.dir)) {
        Ok(off) if off.is_empty() => Outcome::new(step, id, Status::Pass, ""),
        Ok(off) => {
            let list: Vec<String> = off.iter().map(|p| p.display().to_string()).collect();
            let built = crate::new::SOURCE_REV.map(|rev| format!(", built from {rev}"));
            let reason = format!(
                "the skills are not this mfdk's{}: if Cargo.toml pins another MFDK commit \
                 than this mfdk is built from, run that commit's mfdk, else mfdk skills sync",
                built.unwrap_or_default()
            );
            Outcome::new(step, id, Status::Fail, &reason)
                .saw("the skills this mfdk ships", &list.join("\n"))
        }
        Err(Fail(_, message)) => Outcome::new(step, id, Status::Error, &message),
    };
    let current = outcome.status == Status::Pass;
    report.push(outcome);
    current
}

fn decisions(function: &Function, report: &mut Report) {
    let step = Step::Decisions;
    let id = Some("MFDK-DEC-001");
    let path = function.dir.join("mfdk.descriptor.json");
    let descriptor = fs::read(&path)
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|e| e.to_string()));
    report.push(match descriptor {
        Err(e) => Outcome::new(step, id, Status::Error, &format!("{}: {e}", path.display())),
        Ok(d) => match mfdk_describe::descriptor::provisional(&d).as_slice() {
            [] => Outcome::new(step, id, Status::Pass, ""),
            marked => Outcome::new(step, id, Status::Skip, "provisional")
                .saw("no provisional mark", &marked.join("\n")),
        },
    });
}

// --- merge ---

/// The results that `reports` skipped with reason `ci` and no other
/// report passed: same step, check id and triple.
fn unmet_ci(reports: &[Value]) -> Vec<String> {
    let results = |r: &Value| r["results"].as_array().cloned().unwrap_or_default();
    let same = |a: &Value, b: &Value| ["step", "id", "triple"].iter().all(|k| a[k] == b[k]);
    let mut unmet = Vec::new();
    for (i, report) in reports.iter().enumerate() {
        for skipped in results(report)
            .iter()
            .filter(|r| r["status"] == "skip" && r["reason"] == "ci")
        {
            let passed = reports.iter().enumerate().any(|(j, other)| {
                j != i
                    && results(other)
                        .iter()
                        .any(|r| r["status"] == "pass" && same(r, skipped))
            });
            if !passed {
                let name = |k: &str| skipped[k].as_str().unwrap_or("-").to_owned();
                unmet.push(format!(
                    "{} {} {}: skipped as ci on {}, and no other report passes it",
                    name("step"),
                    name("id"),
                    name("triple"),
                    report["host"].as_str().unwrap_or("-")
                ));
            }
        }
    }
    unmet
}

fn merge(paths: &[PathBuf]) -> ExitCode {
    let mut reports = Vec::new();
    let mut code = 0;
    for path in paths {
        let report = fs::read(path)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|e| e.to_string()));
        match report {
            Ok(r) if r["format"] == "mfdk-check-report/v1" => {
                let exit = match r["exit"].as_u64() {
                    Some(code @ 0..=3) => code as u8,
                    _ => 2,
                };
                if exit != 0 {
                    println!("{}: exit {exit}", path.display());
                }
                code = code.max(exit);
                reports.push(r);
            }
            Ok(_) => {
                eprintln!("{}: not an mfdk-check-report/v1", path.display());
                return ExitCode::from(2);
            }
            Err(e) => {
                eprintln!("{}: {e}", path.display());
                return ExitCode::from(2);
            }
        }
    }
    let unmet = unmet_ci(&reports);
    for line in &unmet {
        println!("{line}");
    }
    if !unmet.is_empty() {
        code = code.max(1);
    }
    println!("{} reports, {} ci skips unmet", reports.len(), unmet.len());
    ExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mfdk_golden::Key;

    fn parse(args: &[&str]) -> Result<Options, String> {
        Options::parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    fn outcome(step: Step, status: Status, reason: &str) -> Outcome {
        Outcome::new(step, None, status, reason)
    }

    #[test]
    fn breaking_marks_the_change() {
        assert!(!parse(&[]).unwrap().breaking);
        assert!(parse(&["--breaking"]).unwrap().breaking);
    }

    fn report(required: &[Step], outcomes: &[Outcome]) -> Report {
        Report {
            required: required.to_vec(),
            outcomes: outcomes.to_vec(),
            ..Report::default()
        }
    }

    #[test]
    fn options_take_required_steps_the_format_and_reports_to_merge() {
        let o = parse(&[]).unwrap();
        assert!(o.require.is_empty() && !o.json && o.merge.is_empty());
        assert_eq!(o.base, None);
        let o = parse(&[
            "--require",
            "keys",
            "--require",
            "decisions",
            "--format",
            "json",
        ]);
        let o = o.unwrap();
        assert_eq!(o.require, [Step::Keys, Step::Decisions]);
        assert!(o.json);
        let o = parse(&["--merge", "a.json", "b.json"]).unwrap();
        assert_eq!(o.merge, [PathBuf::from("a.json"), PathBuf::from("b.json")]);
        assert_eq!(
            parse(&["--require", "lint"]).unwrap_err(),
            "--require takes one of skills, environment, build, unit, golden, keys, rt, budget, \
             decisions, kind, not lint"
        );
        assert_eq!(parse(&["--require", "kind"]).unwrap().require, [Step::Kind]);
        assert!(parse(&["--format", "yaml"]).is_err());
        assert!(parse(&["--merge", "a.json"]).is_err());
        assert!(parse(&["a.json"]).is_err());
        assert!(parse(&["--arch", "host"]).is_err());
    }

    // Exit 2 outranks 1, so an agent changes no code for a broken
    // environment; a required step needs a result, and a skip counts
    // against it unless its reason is exempt.
    #[test]
    fn the_exit_code_weighs_errors_failures_and_required_skips() {
        let pass = outcome(Step::Unit, Status::Pass, "");
        let fail = outcome(Step::Build, Status::Fail, "x");
        let error = outcome(Step::Golden, Status::Error, "x");
        assert_eq!(report(&[], std::slice::from_ref(&pass)).exit(), 0);
        assert_eq!(report(&[], &[pass.clone(), fail.clone()]).exit(), 1);
        assert_eq!(report(&[], &[fail, error.clone()]).exit(), 2);
        // Skills off this mfdk's refuse the check.
        let off = outcome(Step::Skills, Status::Fail, "x");
        assert_eq!(report(&[], &[off, error]).exit(), 3);

        let ci = outcome(Step::Unit, Status::Skip, "ci");
        let provisional = outcome(Step::Decisions, Status::Skip, "provisional");
        assert_eq!(report(&[Step::Unit], &[pass.clone(), ci]).exit(), 0);
        assert_eq!(report(&[], std::slice::from_ref(&provisional)).exit(), 0);
        assert_eq!(report(&[Step::Decisions], &[provisional]).exit(), 1);
        assert_eq!(report(&[Step::Keys], &[pass]).exit(), 1);
        let unavailable = outcome(Step::Kind, Status::Skip, "no_image");
        assert_eq!(report(&[Step::Kind], &[unavailable]).exit(), 1);
        for reason in EXEMPT {
            let skip = outcome(Step::Keys, Status::Skip, reason);
            assert_eq!(report(&[Step::Keys], &[skip]).exit(), 0, "{reason}");
        }
    }

    // Whoever reads only the last line sees a soak above computeUs, which
    // still leaves the exit at 0.
    #[test]
    fn the_last_line_names_a_soak_above_compute() {
        let mut r = report(&[], &[outcome(Step::Rt, Status::Pass, "")]);
        assert_eq!(r.verdict(), "exit 0");
        r.above = "p99.99 above computeUs at block 2".into();
        assert_eq!(
            r.verdict(),
            "exit 0; finding: p99.99 above computeUs at block 2"
        );
    }

    #[test]
    fn the_report_validates_against_its_schema() {
        let schema: Value = serde_json::from_str(include_str!(
            "../../../schemas/mfdk-check-report-v1.schema.json"
        ))
        .unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let mut r = report(
            &[Step::Decisions],
            &[
                Outcome::new(Step::Environment, Some("MFDK-PIN-001"), Status::Pass, ""),
                outcome(Step::Unit, Status::Skip, "ci").on("aarch64-unknown-linux-gnu"),
                outcome(Step::Build, Status::Fail, "a\nb").saw("x", "y"),
            ],
        );
        r.function = "demo".into();
        r.find(Step::Golden, "review", "pruned".into());
        let value = r.json();
        assert!(validator.is_valid(&value), "{value:#}");
        assert_eq!(value["exit"], 1);
        assert_eq!(value["results"][2]["reason"], "a");
        let mut bad = value.clone();
        bad["results"][0]["status"] = "waived?".into();
        assert!(!validator.is_valid(&bad));
    }

    const LOCK: &str = r#"version = 4

[[package]]
name = "libm"
version = "0.2.16"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "b6d2cec3eae94f9f509c767b45932f1ada8350c4bdb85af2fcab4a3c14807981"

[[package]]
name = "mfdk"
version = "0.0.0"
source = "git+https://github.com/qvest-digital/MFDK?rev=0123abc#0123abc"
dependencies = [
 "libm",
]
"#;

    #[test]
    fn the_boms_content_pins_are_read_and_the_mfdk_lock_holds_them() {
        let pins = content_pins(BOM);
        assert_eq!(pins.len(), 1, "{pins:?}");
        assert_eq!(pins[0].0, "libm");
        assert_eq!(pins[0].1, "0.2.16");
        assert_eq!(pins[0].2.len(), 64);
        // The MFDK's own lock holds what it pins, as a scaffold's does,
        // whose lock starts from it, and its mfdk is a path package.
        let own = include_str!("../../../Cargo.lock");
        assert!(pin_failures(BOM, own, Some("4567def")).is_empty());
        let none = own.replace("name = \"mfdk\"\n", "name = \"other\"\n");
        assert_eq!(
            pin_failures(BOM, &none, None),
            ["Cargo.lock holds no mfdk package"]
        );
    }

    #[test]
    fn a_lock_off_the_pins_or_on_another_mfdk_commit_fails() {
        assert!(pin_failures(BOM, LOCK, Some("0123abc")).is_empty());
        assert!(pin_failures(BOM, LOCK, None).is_empty());
        let other = pin_failures(BOM, LOCK, Some("4567def"));
        assert_eq!(other.len(), 1);
        assert!(other[0].contains("pins the MFDK at 0123abc"), "{other:?}");

        let moved = LOCK.replace("0.2.16", "0.2.15");
        assert!(pin_failures(BOM, &moved, None)[0].contains("Cargo.lock holds [0.2.15 "));
        let twice = format!("{LOCK}\n[[package]]\nname = \"libm\"\nversion = \"0.2.11\"\n");
        assert_eq!(pin_failures(BOM, &twice, None).len(), 1);
        let unused = LOCK.replace("name = \"libm\"", "name = \"other\"");
        assert!(pin_failures(BOM, &unused, None)[0].contains("also where nothing uses it"));
        let path = LOCK.replace(
            "source = \"git+https://github.com/qvest-digital/MFDK?rev=0123abc#0123abc\"\n",
            "",
        );
        assert!(pin_failures(BOM, &path, Some("4567def")).is_empty());
    }

    #[test]
    fn the_test_count_sums_every_test_result_line() {
        let out = "running 2 tests\n\
            test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\n\
            test result: FAILED. 3 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n\
            test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
        assert_eq!(tests_run(out), 6);
        assert_eq!(tests_run("running 0 tests\n"), 0);
    }

    #[test]
    fn the_last_release_is_the_highest_version_tag_not_at_head() {
        let merged = "v0.2.0\nv0.10.0\nv0.9.1\nvx\nv1.0.0-rc.1\nrelease-2\n";
        assert_eq!(last_release(merged, ""), Some("v0.10.0".into()));
        assert_eq!(last_release(merged, "v0.10.0\n"), Some("v0.9.1".into()));
        assert_eq!(last_release("vx\n", ""), None);
        assert_eq!(last_release("", ""), None);
    }

    #[test]
    fn rows_at_a_released_key_with_other_hashes_break_the_key() {
        let key = |compute| Key::new("s", "x86_64-unknown-linux-gnu", [1, compute, 1]);
        let mut released = Table::default();
        released.insert(Row::new(key(1), [("out", "a")], "s"));
        let same = Row::new(key(1), [("out", "a")], "s");
        let output = Row::new(key(1), [("out", "b")], "s");
        let state = Row::new(key(1), [("out", "a")], "t");
        let bumped = Row::new(key(2), [("out", "b")], "t");
        assert_eq!(
            content_changes(&[same, bumped], &released),
            (vec![], vec![])
        );
        let (o, s) = content_changes(&[output], &released);
        assert_eq!((o.len(), s.len()), (1, 0));
        let (o, s) = content_changes(&[state], &released);
        assert_eq!((o.len(), s.len()), (0, 1));
    }

    fn cell(host: &str, results: Value) -> Value {
        json!({"format": "mfdk-check-report/v1", "host": host, "exit": 0, "results": results})
    }

    // A cell's `ci` skip stands only on the other cell's pass of the same
    // step, id and triple.
    #[test]
    fn a_ci_skip_is_met_only_by_the_other_cells_pass() {
        let (x86, arm) = ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu");
        let r = |status: &str, reason: &str, triple: &str| json!({"step": "unit", "id": null, "triple": triple, "status": status, "reason": reason});
        let a = cell(x86, json!([r("pass", "", x86), r("skip", "ci", arm)]));
        let b = cell(arm, json!([r("pass", "", arm), r("skip", "ci", x86)]));
        assert!(unmet_ci(&[a.clone(), b]).is_empty());
        let b = cell(arm, json!([r("fail", "", arm), r("skip", "ci", x86)]));
        assert_eq!(unmet_ci(&[a.clone(), b]).len(), 1);
        assert_eq!(unmet_ci(std::slice::from_ref(&a)).len(), 1);

        // The other arch's build, skipped where it cannot be built, needs
        // its own cell's build to pass.
        let build = |status: &str, reason: &str, triple: &str| json!({"step": "build", "id": null, "triple": triple, "status": status, "reason": reason});
        let a = cell(
            x86,
            json!([build("pass", "", x86), build("skip", "ci", arm)]),
        );
        let b = cell(
            arm,
            json!([build("fail", "x", arm), build("pass", "", x86)]),
        );
        assert_eq!(unmet_ci(&[a.clone(), b]).len(), 1);
        let b = cell(arm, json!([build("pass", "", arm), build("pass", "", x86)]));
        assert!(unmet_ci(&[a, b]).is_empty());
    }

    // Where the other arch cannot be built here, its build skips with
    // reason ci, naming the cell that builds it; the host's fails.
    #[test]
    fn the_other_archs_build_skips_as_ci_where_it_cannot_be_built_here() {
        let t = "aarch64-unknown-linux-gnu";
        let unreachable = || -> Result<(), String> { panic!("built without its target") };
        let o = build_outcome(t, true, false, unreachable);
        assert_eq!((o.status, o.reason.as_str()), (Status::Skip, "ci"));
        assert!(
            o.observed.contains("no aarch64-unknown-linux-gnu target"),
            "{}",
            o.observed
        );
        assert!(
            o.observed.contains("cell of CI builds it"),
            "{}",
            o.observed
        );

        let refused = "error: linking with `aarch64-unknown-linux-gnu-clang` failed\n\
                       mfdk-builder: this builder holds the x86_64 domain runtime only; \
                       a build for aarch64 needs the builder of images/build.sh builder";
        let o = build_outcome(t, true, true, || Err(refused.into()));
        assert_eq!((o.status, o.reason.as_str()), (Status::Skip, "ci"));
        assert!(o.observed.contains("host's arch only"), "{}", o.observed);

        // Any other failure, and every failure of the host's own build,
        // fails.
        let o = build_outcome(t, true, true, || Err("error[E0308]".into()));
        assert_eq!(o.status, Status::Fail);
        let o = build_outcome(t, false, true, || Err(refused.into()));
        assert_eq!(o.status, Status::Fail);
        let o = build_outcome(t, false, false, unreachable);
        assert_eq!(o.status, Status::Error);
        assert_eq!(build_outcome(t, true, true, || Ok(())).status, Status::Pass);
    }

    #[test]
    fn a_lint_names_the_first_error() {
        let text = "warning: x\nerror: unused variable: `x`\nerror: could not compile\n";
        assert_eq!(first_error(text), "error: unused variable: `x`");
        assert_eq!(first_error("warning: x\n"), "clippy failed");
    }

    // The host builder's linker for the other arch prints the line
    // build_outcome tells it by.
    #[test]
    fn the_host_builders_refusal_is_the_line_the_check_matches() {
        let dockerfile = include_str!("../../../images/Dockerfile");
        assert!(dockerfile.contains(HOST_BUILDER), "{HOST_BUILDER:?}");
    }

    #[test]
    fn sources_leave_out_the_target_and_hidden_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for path in [
            "src/lib.rs",
            "compute/src/lib.rs",
            "target/x.rs",
            ".git/y.rs",
            "README.md",
        ] {
            let path = dir.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let found = sources(dir, &dir.join("target"));
        assert_eq!(
            found,
            [dir.join("compute/src/lib.rs"), dir.join("src/lib.rs")]
        );
    }
}
