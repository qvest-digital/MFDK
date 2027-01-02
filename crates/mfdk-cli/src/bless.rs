//! `mfdk bless`: computes a function's golden rows and writes them, or
//! with `--dry-run` compares them with the committed rows and names each
//! difference's class.
//!
//! The golden runner is the function's binary in golden mode, the release
//! build per target triple as it ships. The host's triple runs natively;
//! with `--arch all`, every other declared triple runs through the
//! kernel's binfmt_misc emulator for its arch, against the sysroot
//! `QEMU_LD_PREFIX` names, and its rows carry the `emulated` tag.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};

use mfdk_describe::descriptor::sha256;
use mfdk_golden::check::{self, Matrix};
use mfdk_golden::{Platform, Row, Table};
use serde_json::Value;

/// The parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Every declared triple, the others under emulation; else the host's.
    all: bool,
    dry_run: bool,
    prune: bool,
    from_ci: Option<PathBuf>,
    /// `--base`; else [`Function::base`] picks it.
    base: Option<String>,
    manifest: PathBuf,
}

impl Options {
    pub fn parse(args: &[String]) -> Result<Options, String> {
        let mut options = Options {
            all: true,
            dry_run: false,
            prune: false,
            from_ci: None,
            base: None,
            manifest: "Cargo.toml".into(),
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || crate::option_value(arg, &mut args);
            match arg.as_str() {
                "--arch" => options.all = crate::all_arches(&value()?)?,
                "--dry-run" => options.dry_run = true,
                "--prune" => options.prune = true,
                "--from-ci" => options.from_ci = Some(value()?.into()),
                "--base" => options.base = Some(value()?),
                "--manifest-path" => options.manifest = value()?.into(),
                other => return Err(format!("unknown argument {other}")),
            }
        }
        if options.dry_run && options.from_ci.is_some() {
            return Err("--from-ci writes rows; it takes no --dry-run".into());
        }
        if options.dry_run && options.prune {
            return Err("--prune removes rows; it takes no --dry-run".into());
        }
        Ok(options)
    }
}

/// A failure that ends the run, with its exit code.
#[derive(Debug)]
pub(crate) struct Fail(pub(crate) u8, pub(crate) String);

impl<E: std::fmt::Display> From<E> for Fail {
    fn from(e: E) -> Fail {
        Fail(2, e.to_string())
    }
}

pub fn run(options: &Options) -> ExitCode {
    match bless(options) {
        Ok(code) => ExitCode::from(code),
        Err(Fail(code, message)) => {
            eprintln!("{message}");
            ExitCode::from(code)
        }
    }
}

pub(crate) fn bless(options: &Options) -> Result<u8, Fail> {
    let function = Function::locate(&options.manifest)?;
    let golden = function.dir.join("tests/golden");
    let inputs = {
        let (base, notice) = function.base(options.base.as_deref())?;
        if let Some(notice) = notice {
            println!("{notice}");
        }
        Golden::of(&function, &base)?
    };
    let Golden {
        triples,
        matrix,
        base,
        committed,
        ..
    } = &inputs;
    let host = Platform::host();

    if let Some(dir) = &options.from_ci {
        let dir = dir.canonicalize()?;
        if dir.starts_with(&function.root)
            && !(function.target.starts_with(&function.root)
                && function.target != function.root
                && dir.starts_with(&function.target))
        {
            return Err(Fail(
                2,
                format!(
                    "move the CI download outside the workspace or under the Cargo target directory ({})",
                    function.target.display()
                ),
            ));
        }
        let ci = read_ci_rows(&dir, &function.package)?;
        let mut rows = committed.clone();
        let (source, local) = function.source()?;
        let written = check::adopt(&ci, &source, host.triple, matrix, &mut rows, base)
            .map_err(|error| {
                let message = match error {
                    check::ImportError::Invalid(message) => message,
                    check::ImportError::SourceMismatch(key) => {
                        let mut message = format!("{key}: different CI source, check the revision and local edits");
                        if !local.is_empty() {
                            message.push_str("\nPossible local inputs (untracked or ignored):\n");
                            message.push_str(&local.join("\n"));
                            message.push_str("\nMove scratch files outside the workspace or under the Cargo target directory, or commit intended inputs and run CI on that revision.");
                        }
                        message
                    }
                };
                Fail(1, message)
            })?;
        let blessed = check::Blessed {
            written,
            removed: Vec::new(),
        };
        return finish(&golden, committed, rows, blessed, options.prune, matrix);
    }
    if options.all
        && triples.iter().any(|t| *t != host.triple)
        && std::env::var_os("QEMU_LD_PREFIX").is_none_or(|p| !Path::new(&p).is_dir())
    {
        return Err(Fail(
            2,
            "--arch all runs the other arch's binary under emulation, which needs \
             QEMU_LD_PREFIX naming the directory of a sysroot of that arch with its glibc and libstdc++ \
             and the domain runtime's libmxl under opt/mxl/lib; or run --arch host"
                .into(),
        ));
    }

    let Computed {
        native,
        emulated,
        unstable,
    } = compute(&function, &inputs, options.all)?;
    for message in &unstable {
        eprintln!("MFDK-DET-002 fail: {message}");
    }
    for key in check::notes(&emulated, committed, base) {
        println!(
            "note: {key}: the result under emulation differs from the native row, which stays"
        );
    }
    if options.dry_run {
        let findings = check::check(&native, &emulated, committed, base, matrix);
        for finding in &findings {
            eprintln!("MFDK-GLD-001 {finding}");
        }
        for key in check::pruned(committed, base, matrix) {
            println!("pruned: {key}: a merged row, removed by this branch");
        }
        let checked = native.len() + emulated.len();
        println!("{checked} rows computed, {} differences", findings.len());
        return Ok(u8::from(!unstable.is_empty() || !findings.is_empty()));
    }
    if !unstable.is_empty() {
        return Err(Fail(1, "no row written".into()));
    }
    let fresh: Vec<Row> = native.into_iter().chain(emulated).collect();
    let mut rows = committed.clone();
    let blessed = check::bless(&fresh, &mut rows, base).map_err(|r| Fail(3, r.to_string()))?;
    finish(&golden, committed, rows, blessed, options.prune, matrix)
}

/// A function's golden scenarios and declared triples, the matrix they
/// make, and its rows at the merge base with `base` and in the tree.
pub(crate) struct Golden {
    pub(crate) scenarios: Vec<String>,
    pub(crate) triples: Vec<&'static str>,
    pub(crate) matrix: Matrix,
    pub(crate) base: Table,
    pub(crate) committed: Table,
}

impl Golden {
    pub(crate) fn of(function: &Function, base: &str) -> Result<Golden, Fail> {
        let scenarios = function.scenarios()?;
        let triples = function.triples()?;
        let matrix = Matrix::new(scenarios.iter().map(String::as_str), &triples);
        Ok(Golden {
            base: function.base_rows(base)?,
            committed: read_rows(&function.dir.join("tests/golden"))?,
            scenarios,
            triples,
            matrix,
        })
    }
}

/// The rows golden mode computes now: the host's natively and, with
/// `all`, every other triple's under emulation; and, per scenario whose
/// run found content a replica would not reproduce, why.
pub(crate) struct Computed {
    pub(crate) native: Vec<Row>,
    pub(crate) emulated: Vec<Row>,
    pub(crate) unstable: Vec<String>,
}

pub(crate) fn compute(function: &Function, inputs: &Golden, all: bool) -> Result<Computed, Fail> {
    let host = Platform::host();
    let mut computed = Computed {
        native: Vec::new(),
        emulated: Vec::new(),
        unstable: Vec::new(),
    };
    let (source, _) = function.source()?;
    for triple in &inputs.triples {
        let platform = Platform::of_triple(triple).expect("a declared platform's triple");
        let emulate = platform != host;
        if emulate && !all {
            continue;
        }
        crate::started(&format!("golden {triple}"));
        let runner = function.build_runner(triple)?;
        for scenario in &inputs.scenarios {
            match function.golden(&runner, platform, emulate, scenario, &source)? {
                Ok(mut row) if emulate => {
                    row.emulated = true;
                    computed.emulated.push(row);
                }
                Ok(row) => {
                    if check::determinism_fault(&row, &inputs.committed, &inputs.base) {
                        computed.unstable.push(format!(
                            "determinism_fault: {}: native results differ for the same source",
                            row.key
                        ));
                    }
                    computed.native.push(row);
                }
                Err(message) => computed
                    .unstable
                    .push(format!("{scenario} on {triple}: {message}")),
            }
        }
    }
    Ok(computed)
}

/// Prunes on request, writes each scenario's table that changed and lists
/// what was written.
fn finish(
    golden: &Path,
    committed: &Table,
    mut rows: Table,
    blessed: check::Blessed,
    prune: bool,
    matrix: &Matrix,
) -> Result<u8, Fail> {
    let removed = if prune {
        check::prune(&mut rows, matrix)
    } else {
        Vec::new()
    };
    let scenarios: BTreeSet<&str> = committed
        .rows()
        .chain(rows.rows())
        .map(|r| r.key.scenario.as_str())
        .collect();
    for scenario in scenarios {
        let of = |t: &Table| {
            let mut table = Table::default();
            for row in t.rows().filter(|r| r.key.scenario == scenario) {
                table.insert(row.clone());
            }
            table
        };
        let (before, after) = (of(committed), of(&rows));
        let path = golden.join(format!("{scenario}.rows.json"));
        if after.is_empty() {
            if path.exists() {
                fs::remove_file(&path)?;
            }
        } else if after != before {
            fs::write(&path, after.to_text())?;
        }
    }
    for key in blessed.written {
        println!("wrote: {key}");
    }
    for key in blessed.removed {
        println!("removed: {key}: at versions the build no longer computes");
    }
    for key in removed {
        println!("pruned: {key}");
    }
    Ok(0)
}

/// Every row of the tables in `dir`, one table per scenario.
fn read_rows(dir: &Path) -> Result<Table, Fail> {
    let mut all = Table::default();
    for path in files(dir, ".rows.json")? {
        let table = Table::parse(&fs::read(&path)?)
            .map_err(|e| Fail(2, format!("{}: {e}", path.display())))?;
        let stem = name(&path, ".rows.json");
        for row in table.rows() {
            if row.key.scenario != stem {
                return Err(Fail(2, format!("{}: a row of {}", path.display(), row.key)));
            }
            all.insert(row.clone());
        }
    }
    Ok(all)
}

/// CI's rows of `package` in `dir/<package>/`, or in `dir/*/<package>/`
/// as `gh run download` lays out one artifact per directory.
fn read_ci_rows(dir: &Path, package: &str) -> Result<Vec<Row>, Fail> {
    let mut rows: Vec<Row> = read_rows(&dir.join(package))?.rows().cloned().collect();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            rows.extend(read_rows(&path.join(package))?.rows().cloned());
        }
    }
    Ok(rows)
}

/// The files in `dir` whose names end in `suffix`, in name order.
fn files(dir: &Path, suffix: &str) -> Result<Vec<PathBuf>, Fail> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_file() && path.to_string_lossy().ends_with(suffix) {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

fn name(path: &Path, suffix: &str) -> String {
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    file.strip_suffix(suffix).unwrap_or(&file).to_owned()
}

/// The function crate a bless works on.
pub(crate) struct Function {
    pub(crate) manifest: PathBuf,
    pub(crate) dir: PathBuf,
    /// The workspace's root, where its `Cargo.lock` is.
    pub(crate) root: PathBuf,
    pub(crate) package: String,
    /// The package's version, which a release tags.
    pub(crate) version: String,
    bin: String,
    pub(crate) target: PathBuf,
}

impl Function {
    pub(crate) fn locate(manifest: &Path) -> Result<Function, Fail> {
        let manifest = manifest.canonicalize()?;
        let out = run_ok(
            Command::new("cargo")
                .args([
                    "metadata",
                    "--format-version",
                    "1",
                    "--no-deps",
                    "--manifest-path",
                ])
                .arg(&manifest),
        )?;
        let metadata: Value = serde_json::from_slice(&out.stdout)?;
        let package = metadata["packages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| p["manifest_path"].as_str() == manifest.to_str())
            .ok_or_else(|| Fail(2, format!("{}: no package", manifest.display())))?;
        let name = package["name"].as_str().unwrap_or_default().to_owned();
        let version = package["version"].as_str().unwrap_or_default().to_owned();
        let mut bins = package["targets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| {
                t["kind"]
                    .as_array()
                    .is_some_and(|k| k.iter().any(|k| k == "bin"))
            })
            .filter_map(|t| t["name"].as_str());
        // The one `cargo run` takes, where the crate has several.
        let bin = package["default_run"]
            .as_str()
            .or_else(|| bins.next())
            .ok_or_else(|| {
                Fail(
                    2,
                    format!("{}: no binary to run golden mode", manifest.display()),
                )
            })?
            .to_owned();
        let path = |key: &str| {
            metadata[key]
                .as_str()
                .map(PathBuf::from)
                .ok_or_else(|| Fail(2, format!("cargo metadata names no {key}")))
        };
        let (target, root) = (path("target_directory")?, path("workspace_root")?);
        let dir = manifest
            .parent()
            .expect("a manifest's directory")
            .to_owned();
        Ok(Function {
            manifest,
            dir,
            root,
            package: name,
            version,
            bin,
            target,
        })
    }

    /// Hash working bytes, including new files, in workspace-relative order.
    /// Per-file hashes keep the input bounded even with large fixtures.
    fn source(&self) -> Result<(String, Vec<String>), Fail> {
        let mut local = Vec::new();
        let mut git = Command::new("git");
        git.arg("-C").arg(&self.root).args([
            "ls-files",
            "-t",
            "-z",
            "--cached",
            "--others",
            "--eol",
            "--exclude=__pycache__/",
            "--exclude=/.claude/worktrees/",
        ]);
        // Avoid reading build artifacts while Git inspects line endings.
        if let Ok(target) = self.target.strip_prefix(&self.root)
            && !target.as_os_str().is_empty()
        {
            git.arg("--")
                .arg(format!(":(exclude,literal){}", target.display()));
        }
        let listing = run_ok(&mut git)?;
        let names = std::str::from_utf8(&listing.stdout)?;
        let mut files = std::collections::BTreeMap::new();
        for entry in names.split_terminator('\0') {
            let (info, name) = entry
                .split_once('\t')
                .ok_or("missing git file attributes")?;
            let path = Path::new(name);
            let full = self.root.join(path);
            let generated = path.parent().is_some_and(|p| p.ends_with("tests/golden"))
                && name.ends_with(".rows.json");
            if generated || !full.try_exists()? {
                continue;
            }
            if info.starts_with("? ") {
                if matches!(name, ".cargo/config" | ".cargo/config.toml") {
                    continue;
                }
                local.push(format!("{name:?}"));
            }
            if full.is_dir() {
                if full.is_symlink() {
                    files.insert(
                        name,
                        sha256(fs::read_link(full)?.as_os_str().as_encoded_bytes()),
                    );
                    continue;
                }
                return Err(Fail(2, format!("cannot identify source directory {name}")));
            }
            let bytes = fs::read(full)?;
            // Git reports explicit text and binary attributes separately
            // from its guess about the bytes in the working copy.
            let attr = info
                .split_once("attr/")
                .ok_or("missing git text attribute")?
                .1
                .trim();
            let text = match attr {
                "" => path.extension().is_some_and(|ext| ext == "rs"),
                "text" | "text eol=lf" | "text eol=crlf" => true,
                _ => false,
            };
            let hash = if text
                && let Ok(value) = std::str::from_utf8(&bytes)
                && !value.contains('\0')
            {
                sha256(value.replace("\r\n", "\n").as_bytes())
            } else {
                sha256(&bytes)
            };
            files.insert(name, hash);
        }
        Ok((sha256(&serde_json::to_vec(&files)?), local))
    }

    /// The scenario names in `tests/golden/`.
    pub(crate) fn scenarios(&self) -> Result<Vec<String>, Fail> {
        Ok(files(&self.dir.join("tests/golden"), ".json")?
            .iter()
            .filter(|p| !p.to_string_lossy().ends_with(".rows.json"))
            .map(|p| name(p, ".json"))
            .collect())
    }

    /// The triples of the platforms the descriptor declares.
    pub(crate) fn triples(&self) -> Result<Vec<&'static str>, Fail> {
        let path = self.dir.join("mfdk.descriptor.json");
        let descriptor: Value = serde_json::from_slice(&fs::read(&path)?)?;
        let mut triples = Vec::new();
        for name in descriptor["platforms"]["values"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let name = name.as_str().unwrap_or_default();
            let platform = Platform::named(name)
                .ok_or_else(|| Fail(2, format!("{}: no platform {name}", path.display())))?;
            triples.push(platform.triple);
        }
        Ok(triples)
    }

    /// The ref whose merge base with HEAD holds the merged rows: `given`,
    /// else `origin/HEAD`, else, where the remote names no default
    /// branch, `origin/main` and then the local `main`, with the line that
    /// says so.
    pub(crate) fn base(&self, given: Option<&str>) -> Result<(String, Option<String>), Fail> {
        if let Some(base) = given {
            return Ok((base.to_owned(), None));
        }
        let has = |name: &str| {
            Command::new("git")
                .arg("-C")
                .arg(&self.dir)
                .args(["rev-parse", "--verify", "--quiet", name])
                .output()
                .is_ok_and(|out| out.status.success())
        };
        if has("refs/remotes/origin/HEAD") {
            Ok(("origin/HEAD".into(), None))
        } else if has("refs/remotes/origin/main") {
            let notice = "no origin/HEAD, so the merged rows are origin/main's";
            Ok(("origin/main".into(), Some(notice.into())))
        } else if has("refs/heads/main") {
            let notice = "no origin/HEAD, so the merged rows are the local main's";
            Ok(("main".into(), Some(notice.into())))
        } else {
            Err(Fail(
                2,
                "error no_baseline: no --base, and none of origin/HEAD, origin/main and a \
                 local main; --base HEAD takes this branch's own commit"
                    .into(),
            ))
        }
    }

    /// Every row at the merge base of HEAD and `base`, which a shallow or
    /// unrelated history does not have: `no_baseline`.
    pub(crate) fn base_rows(&self, base: &str) -> Result<Table, Fail> {
        let git = |args: &[&str]| run_ok(Command::new("git").arg("-C").arg(&self.dir).args(args));
        let merge_base = git(&["merge-base", "HEAD", base]).map_err(|Fail(_, e)| {
            Fail(
                2,
                format!("error no_baseline: no merge base with {base}: {e}"),
            )
        })?;
        let merge_base = String::from_utf8_lossy(&merge_base.stdout)
            .trim()
            .to_owned();
        let listed = git(&[
            "ls-tree",
            "-z",
            "--name-only",
            "--full-name",
            &merge_base,
            "tests/golden/",
        ])?;
        let mut all = Table::default();
        for path in std::str::from_utf8(&listed.stdout)?.split_terminator('\0') {
            if !path.ends_with(".rows.json") {
                continue;
            }
            let text = git(&["show", &format!("{merge_base}:{path}")])?;
            let table = Table::parse(&text.stdout)
                .map_err(|e| Fail(2, format!("{path} at {base}: {e}")))?;
            for row in table.rows() {
                all.insert(row.clone());
            }
        }
        Ok(all)
    }

    /// Builds the golden runner for `triple`: the function's binary as
    /// its release build, with no flags of its own. A build that compiles
    /// the offline index math, which only tests may enable, is refused.
    pub(crate) fn build_runner(&self, triple: &str) -> Result<PathBuf, Fail> {
        for var in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"] {
            if std::env::var_os(var).is_some() {
                return Err(Fail(
                    2,
                    format!("{var} makes the runner another build than the release; unset it"),
                ));
            }
        }
        let out = run_ok(
            Command::new("cargo")
                .args(["build", "--release", "--locked", "--manifest-path"])
                .arg(&self.manifest)
                .args(["--bin", &self.bin, "--target", triple])
                .arg("--message-format=json-render-diagnostics"),
        )
        .map_err(|Fail(_, e)| {
            Fail(
                2,
                format!("building the golden runner for {triple} failed: {e}"),
            )
        })?;
        if let Some(unit) = offline_math(&out.stdout) {
            return Err(Fail(
                2,
                format!(
                    "the release build of {} compiles the offline index math ({unit} with the \
                     feature harness), which only a test's dev-dependency may enable",
                    self.bin
                ),
            ));
        }
        Ok(self.target.join(triple).join("release").join(&self.bin))
    }

    /// Runs `scenario` in golden mode: its row, or the runner's message
    /// when it found content a replica would not reproduce.
    fn golden(
        &self,
        runner: &Path,
        platform: Platform,
        emulate: bool,
        scenario: &str,
        source: &str,
    ) -> Result<Result<Row, String>, Fail> {
        let dir = if emulate { "golden-emulated" } else { "golden" };
        let out_dir = self
            .target
            .join("mfdk")
            .join(dir)
            .join(platform.triple)
            .join(&self.package);
        fs::create_dir_all(&out_dir)?;
        let out = out_dir.join(format!("{scenario}.rows.json"));
        // A runner that leaves no output must not give an old artifact a new source.
        if out.try_exists()? {
            fs::remove_file(&out)?;
        }
        // binfmt_misc hands another arch's runner to its emulator with the
        // arguments and the environment unchanged: QEMU_CPU selects a
        // qemu-user's CPU model, QEMU_LD_PREFIX its sysroot.
        let mut command = Command::new(runner);
        if emulate {
            command.env("QEMU_CPU", "max");
        }
        let scenario_path = self
            .dir
            .join("tests/golden")
            .join(format!("{scenario}.json"));
        let result = command
            .arg("--mfdk-golden")
            .arg(&scenario_path)
            .arg(&out)
            .output()
            .map_err(|e| {
                let hint = if emulate {
                    format!("; {} needs a binfmt_misc emulator", platform.triple)
                } else {
                    String::new()
                };
                Fail(2, format!("{}: {e}{hint}", runner.display()))
            })?;
        let stderr = String::from_utf8_lossy(&result.stderr).trim().to_owned();
        match result.status.code() {
            Some(0) => {}
            Some(1) => return Ok(Err(stderr)),
            _ => return Err(Fail(2, format!("golden mode on {scenario}: {stderr}"))),
        }
        let table = Table::parse(&fs::read(&out)?)?;
        match table.rows().next().cloned() {
            Some(mut row) if row.key.triple == platform.triple && row.key.scenario == scenario => {
                if !emulate {
                    row.source = Some(source.into());
                    let mut artifact = Table::default();
                    artifact.insert(row.clone());
                    fs::write(out, artifact.to_text())?;
                }
                Ok(Ok(row))
            }
            _ => Err(Fail(
                2,
                format!("{}: no row of {}", out.display(), platform.triple),
            )),
        }
    }
}

/// The package of a unit that cargo's JSON messages `stdout` report built
/// with `mfdk-time`'s feature `harness`, the offline index math.
fn offline_math(stdout: &[u8]) -> Option<String> {
    String::from_utf8_lossy(stdout).lines().find_map(|line| {
        let message: Value = serde_json::from_str(line).ok()?;
        let unit = message["reason"] == "compiler-artifact"
            && message["target"]["name"] == "mfdk_time"
            && message["features"]
                .as_array()
                .is_some_and(|f| f.iter().any(|f| f == "harness"));
        unit.then(|| {
            message["package_id"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
    })
}

/// Runs `command` and returns its output, or its error output.
pub(crate) fn run_ok(command: &mut Command) -> Result<Output, Fail> {
    let program = command.get_program().to_string_lossy().into_owned();
    let out = command
        .output()
        .map_err(|e| Fail(2, format!("{program}: {e}")))?;
    if out.status.success() {
        Ok(out)
    } else {
        Err(Fail(
            2,
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> (tempfile::TempDir, Function) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_owned();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        let function = Function {
            manifest: root.join("Cargo.toml"),
            dir: root.clone(),
            target: root.join("custom-build"),
            root,
            package: "demo".into(),
            version: "1".into(),
            bin: "demo".into(),
        };
        (tmp, function)
    }

    fn put(root: &Path, name: &str, bytes: &[u8]) {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    // cargo lists a test's fixture among the binaries, here first.
    #[test]
    fn the_default_binary_runs_golden_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = b"[package]\nname = \"demo\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
            default-run = \"demo\"\n\n[[bin]]\nname = \"a-fixture\"\npath = \"main.rs\"\n\n\
            [[bin]]\nname = \"demo\"\npath = \"main.rs\"\n\n[workspace]\n";
        put(tmp.path(), "Cargo.toml", manifest);
        put(tmp.path(), "main.rs", b"fn main() {}\n");
        let f = Function::locate(&tmp.path().join("Cargo.toml")).unwrap();
        assert_eq!(f.bin, "demo");
    }

    // git quotes a non-ASCII path unless it separates names by NUL.
    #[test]
    fn base_rows_are_read_under_a_non_ascii_name() {
        let (_tmp, f) = workspace();
        let mut table = Table::default();
        let key = mfdk_golden::Key::new("s", Platform::host().triple, [1, 1, 1]);
        table.insert(mfdk_golden::Row::new(key, [("out", "h")], "0"));
        let name = "tests/golden/\u{fc}.rows.json";
        put(&f.root, name, table.to_text().as_bytes());
        for args in [&["add", "."][..], &["commit", "-q", "-m", "rows"]] {
            let mut git = Command::new("git");
            git.arg("-C").arg(&f.root);
            git.args(["-c", "user.name=t", "-c", "user.email=t@example.com"]);
            run_ok(git.args(args)).unwrap();
        }
        assert_eq!(f.base_rows("HEAD").unwrap().rows().count(), 1);
    }

    #[test]
    fn source_accounts_for_an_untracked_build_input() {
        let (_tmp, f) = workspace();
        put(&f.root, ".gitignore", b"rules/\n");
        let before = f.source().unwrap().0;
        put(&f.root, "rules/generator.in", b"override");
        assert_ne!(before, f.source().unwrap().0);
    }

    #[test]
    fn source_keeps_opaque_utf8_bytes() {
        let (_tmp, f) = workspace();
        put(&f.root, "assets/lut.dat", b"a\r\nb");
        run_ok(
            Command::new("git")
                .arg("-C")
                .arg(&f.root)
                .args(["add", "assets/lut.dat"]),
        )
        .unwrap();
        let before = f.source().unwrap().0;
        put(&f.root, "assets/lut.dat", b"a\nb");
        assert_ne!(before, f.source().unwrap().0);
    }

    #[test]
    fn source_respects_explicit_binary_and_text_attributes() {
        let (_tmp, f) = workspace();
        put(&f.root, ".gitattributes", b"*.rs binary\n*.in text\n");
        put(&f.root, "src/data.rs", b"a\r\nb");
        put(&f.root, "rules/input.in", b"a\r\nb");
        let before = f.source().unwrap().0;
        put(&f.root, "rules/input.in", b"a\nb");
        assert_eq!(before, f.source().unwrap().0);
        put(&f.root, "src/data.rs", b"a\nb");
        assert_ne!(before, f.source().unwrap().0);
    }

    #[test]
    fn source_is_portable_across_checkouts() {
        for text in [b"fn main() {}\n".as_slice(), b"fn main() {}\r\n"] {
            let (_tmp, f) = workspace();
            put(&f.root, "src/main.rs", text);
            put(&f.root, "assets/lut.bin", b"\0\r\n");
            put(
                &f.root,
                ".cargo/config.toml",
                b"[build]\ntarget-dir='custom-build'",
            );
            put(&f.target, "scratch.rs", b"local");
            put(&f.target, "src/generated.rs", b"build");
            put(&f.root, "tests/golden/demo.rows.json", b"generated");
            assert_eq!(
                f.source().unwrap().0,
                "sha256:20bd35c7da3439b934ecd1483135348e0afb06587da0e990f8fbfccd3cb4ea48"
            );
        }
    }

    #[test]
    fn source_tracks_working_inputs_and_preserves_binary_bytes() {
        let (_tmp, f) = workspace();
        let inputs = [
            "assets/lut.bin",
            "assets/data.rows.json",
            "build.rs",
            "Cargo.lock",
            "rust-toolchain.toml",
            "tests/golden/demo.json",
            "fixtures/sample.raw",
            "rules/generator.in",
            "text/message.txt",
        ];
        put(&f.root, "tests/golden/demo.rows.json", b"generated");
        for name in inputs {
            put(&f.root, name, b"first");
        }
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&f.root)
                .args(["add", "-A"])
                .status()
                .unwrap()
                .success()
        );
        let original = f.source().unwrap().0;
        for name in inputs {
            put(&f.root, name, b"second");
            assert_ne!(f.source().unwrap().0, original, "{name}");
            put(&f.root, name, b"first");
        }
        put(&f.root, "assets/lut.bin", b"a\r\nb");
        let binary = f.source().unwrap().0;
        put(&f.root, "assets/lut.bin", b"a\nb");
        assert_ne!(f.source().unwrap().0, binary);
        put(&f.root, "assets/lut.bin", b"first");
        put(&f.root, "tests/golden/demo.rows.json", b"updated");
        assert_eq!(f.source().unwrap().0, original);
    }

    fn parse(args: &[&str]) -> Result<Options, String> {
        Options::parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn options_default_to_every_arch_and_the_remote_default_branch() {
        let o = parse(&[]).unwrap();
        assert!(o.all && !o.dry_run && !o.prune && o.from_ci.is_none());
        assert_eq!(
            (o.base.as_deref(), o.manifest.as_path()),
            (None, Path::new("Cargo.toml"))
        );
        let o = parse(&["--arch", "host", "--dry-run", "--base", "origin/main"]).unwrap();
        assert!(!o.all && o.dry_run);
        assert_eq!(o.base.as_deref(), Some("origin/main"));
    }

    #[test]
    fn options_refuse_what_they_do_not_know() {
        assert_eq!(
            parse(&["--arch", "arm"]).unwrap_err(),
            "--arch is host or all, not arm"
        );
        assert_eq!(parse(&["--base"]).unwrap_err(), "--base takes a value");
        assert_eq!(parse(&["--force"]).unwrap_err(), "unknown argument --force");
        assert!(parse(&["--from-ci", "d", "--dry-run"]).is_err());
        assert_eq!(
            parse(&["--dry-run", "--prune"]).unwrap_err(),
            "--prune removes rows; it takes no --dry-run"
        );
    }
}
