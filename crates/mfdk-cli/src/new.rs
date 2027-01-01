//! `mfdk new`: writes a function's repository from the templates of this
//! build, blesses its descriptor, its lock and its golden rows, and
//! commits it once as the caller.
//!
//! ```text
//! name, git identity, empty directory   refused before anything is written
//! templates -> <name>/                  the same bytes for the same name and pin
//! Cargo.lock                            the MFDK's own, settled by cargo
//! MFDK_BLESS=1 cargo test               the descriptor and the lock
//! git init, commit                      the base the golden rows bless against
//! mfdk bless --base HEAD                the rows, amended into that one commit
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use mfdk_describe::describe::function_name;

use crate::bless::{self, Fail, run_ok};

/// The commit of the MFDK this binary was built from, which a scaffold
/// depends on unless `--mfdk-path` names a checkout.
pub(crate) const SOURCE_REV: Option<&str> = option_env!("MFDK_SOURCE_REV");

/// This binary's MFDK version, whose builder and runtime images a
/// scaffold builds in and on.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Where a scaffold fetches the MFDK from.
const REPOSITORY: &str = "https://github.com/qvest-digital/MFDK";

/// The longest function name: a DNS label with room for the suffixes the
/// chart appends to the release name.
const MAX_NAME: usize = 40;

/// The files a scaffold starts from, by path in the repository: those of
/// the default template, `count`.
const TEMPLATES: &[(&str, &str)] = &[
    (
        ".github/release-please-config.json",
        include_str!("../templates/rust/.github/release-please-config.json"),
    ),
    (
        ".github/release-please-manifest.json",
        include_str!("../templates/rust/.github/release-please-manifest.json"),
    ),
    (
        ".github/workflows/ci.yml",
        include_str!("../templates/rust/.github/workflows/ci.yml"),
    ),
    (
        ".github/workflows/release-please.yml",
        include_str!("../templates/rust/.github/workflows/release-please.yml"),
    ),
    (
        ".github/workflows/release.yml",
        include_str!("../templates/rust/.github/workflows/release.yml"),
    ),
    (
        ".dockerignore",
        include_str!("../templates/rust/.dockerignore"),
    ),
    (".gitignore", include_str!("../templates/rust/.gitignore")),
    // `.in`: cargo reads every Cargo.toml of a git dependency's checkout.
    (
        "Cargo.toml",
        include_str!("../templates/rust/Cargo.toml.in"),
    ),
    ("Dockerfile", include_str!("../templates/rust/Dockerfile")),
    (
        "compute/Cargo.toml",
        include_str!("../templates/rust/compute/Cargo.toml.in"),
    ),
    // The compute crate's deny list is the MFDK's own.
    (
        "compute/clippy.toml",
        include_str!("../../mfdk-lint/compute/clippy.toml"),
    ),
    (
        "compute/src/lib.rs",
        include_str!("../templates/rust/compute/src/lib.rs"),
    ),
    (
        "renovate.json",
        include_str!("../templates/rust/renovate.json"),
    ),
    // The MFDK's toolchain, which its builder image carries.
    (
        "rust-toolchain.toml",
        include_str!("../../../rust-toolchain.toml"),
    ),
    ("src/lib.rs", include_str!("../templates/rust/src/lib.rs")),
    ("src/main.rs", include_str!("../templates/rust/src/main.rs")),
    (
        "tests/golden/count.json",
        include_str!("../templates/rust/tests/golden/count.json"),
    ),
    (
        "tests/no_alloc.rs",
        include_str!("../templates/rust/tests/no_alloc.rs"),
    ),
];

/// The files of [`TEMPLATES`] the template `source` has its own text of.
const SOURCE: &[(&str, &str)] = &[
    (
        "compute/src/lib.rs",
        include_str!("../templates/source/compute/src/lib.rs"),
    ),
    ("src/lib.rs", include_str!("../templates/source/src/lib.rs")),
    (
        "src/main.rs",
        include_str!("../templates/source/src/main.rs"),
    ),
    (
        "tests/golden/count.json",
        include_str!("../templates/source/tests/golden/count.json"),
    ),
    (
        "tests/no_alloc.rs",
        include_str!("../templates/source/tests/no_alloc.rs"),
    ),
];

/// What the `Cargo.toml` of a `source` scaffold ends with, so that an
/// upgrade knows its template. One without it is a `count`.
const SOURCE_RECORD: &str = "\n[package.metadata.mfdk]\ntemplate = \"source\"\n";

/// The parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    name: String,
    /// The template `source`; else `count`.
    source: bool,
    /// Golden rows for every declared triple, the others under emulation;
    /// else the host's.
    all: bool,
    /// A checkout of the MFDK the scaffold depends on by path.
    mfdk_path: Option<PathBuf>,
}

impl Options {
    pub fn parse(args: &[String]) -> Result<Options, String> {
        let mut name = None;
        let mut source = false;
        let mut all = true;
        let mut mfdk_path = None;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || crate::option_value(arg, &mut args);
            match arg.as_str() {
                "--template" => {
                    source = match value()?.as_str() {
                        "count" => false,
                        "source" => true,
                        other => {
                            return Err(format!("--template is count or source, not {other}"));
                        }
                    }
                }
                "--arch" => all = crate::all_arches(&value()?)?,
                "--mfdk-path" => mfdk_path = Some(value()?.into()),
                flag if flag.starts_with('-') => return Err(format!("unknown argument {flag}")),
                _ if name.is_some() => return Err(format!("a second name {arg}")),
                _ => name = Some(arg.clone()),
            }
        }
        let name = name.ok_or("mfdk new takes the function's name")?;
        valid(&name)?;
        Ok(Options {
            name,
            source,
            all,
            mfdk_path,
        })
    }
}

/// A function name is a DNS label of at most [`MAX_NAME`] characters
/// that starts with a letter, as the chart takes it, and none the
/// runtime's own series and log events take.
fn valid(name: &str) -> Result<(), String> {
    let label = name.len() <= MAX_NAME
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !label {
        return Err(format!(
            "{name:?} is no function name: a-z, 0-9 and -, at most {MAX_NAME} characters, \
             starting with a letter and not ending in -"
        ));
    }
    function_name(name).map_err(|e| e.to_string())
}

/// The MFDK a scaffold depends on: the inline table of its `Cargo.toml`,
/// the commit, and the version, which names the MFDK's images.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    pub dependency: String,
    pub rev: String,
    pub version: String,
}

/// The pin of `options`: its `--mfdk-path` checkout, else `source_rev`,
/// the commit this binary was built from.
fn pin(options: &Options, source_rev: Option<&str>) -> Result<Pin, Fail> {
    if let Some(dir) = &options.mfdk_path {
        let dir = fs::canonicalize(dir).map_err(|e| Fail(2, format!("{}: {e}", dir.display())))?;
        let krate = dir.join("crates/mfdk");
        if !krate.join("Cargo.toml").is_file() {
            return Err(Fail(2, format!("{}: no MFDK checkout", dir.display())));
        }
        let head = run_ok(
            Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["rev-parse", "HEAD"]),
        )?;
        return Ok(Pin {
            dependency: format!("path = {:?}", krate.to_string_lossy()),
            rev: String::from_utf8_lossy(&head.stdout).trim().to_owned(),
            version: VERSION.into(),
        });
    }
    match source_rev {
        Some(rev) => Ok(Pin {
            dependency: format!("git = {REPOSITORY:?}, rev = {rev:?}"),
            rev: rev.into(),
            version: VERSION.into(),
        }),
        None => Err(Fail(
            2,
            "this mfdk was built without MFDK_SOURCE_REV, so it names no MFDK commit; \
             pass --mfdk-path <checkout>"
                .into(),
        )),
    }
}

/// The scaffold's files for `name` on the MFDK at `pin`, by path, of the
/// template `source` or else `count`.
pub fn render(name: &str, pin: &Pin, source: bool) -> Vec<(&'static str, String)> {
    let krate = name.replace('-', "_");
    TEMPLATES
        .iter()
        .map(|(path, text)| {
            let own = SOURCE.iter().find(|(p, _)| source && p == path);
            let mut text = own
                .map_or(*text, |(_, text)| text)
                .replace("{{name}}", name)
                .replace("{{crate}}", &krate)
                .replace("{{mfdk}}", &pin.dependency)
                .replace("{{rev}}", &pin.rev)
                .replace("{{version}}", &pin.version);
            if source && *path == "Cargo.toml" {
                text += SOURCE_RECORD;
            }
            (*path, text)
        })
        .collect()
}

pub fn run(options: &Options) -> ExitCode {
    match new(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Fail(code, message)) => {
            eprintln!("{message}");
            ExitCode::from(code)
        }
    }
}

fn new(options: &Options) -> Result<(), Fail> {
    for key in ["user.name", "user.email"] {
        let set = Command::new("git")
            .args(["config", "--get", key])
            .output()
            .is_ok_and(|out| out.status.success());
        if !set {
            return Err(Fail(
                3,
                format!("mfdk new commits as the caller, and git config {key} is unset"),
            ));
        }
    }
    let dir = std::env::current_dir()?.join(&options.name);
    if dir.exists() && fs::read_dir(&dir).map_or(true, |mut d| d.next().is_some()) {
        return Err(Fail(
            3,
            format!("{} exists and is not an empty directory", dir.display()),
        ));
    }
    let pin = pin(options, SOURCE_REV)?;
    let existed = dir.exists();
    // A failed step leaves the directory as it was, so a rerun can write
    // it: one `mfdk new` created goes, one that was there, empty, a
    // symlink to one included, is emptied and kept.
    scaffold(options, &dir, &pin).inspect_err(|_| {
        // A removal that fails is said, so a rerun refused for what is
        // left names why.
        let removed = |path: &Path, r: std::io::Result<()>| {
            if let Err(e) = r {
                eprintln!("{}: not removed: {e}", path.display());
            }
        };
        if !existed {
            removed(&dir, fs::remove_dir_all(&dir));
            return;
        }
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            removed(
                &path,
                match entry.file_type() {
                    Ok(t) if t.is_dir() => fs::remove_dir_all(&path),
                    _ => fs::remove_file(&path),
                },
            );
        }
    })?;
    println!(
        "{}: {} on the MFDK at {}",
        dir.display(),
        options.name,
        pin.rev
    );
    Ok(())
}

/// Writes, blesses and commits the scaffold in `dir`.
fn scaffold(options: &Options, dir: &Path, pin: &Pin) -> Result<(), Fail> {
    for (path, text) in render(&options.name, pin, options.source) {
        let path = dir.join(path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, text)?;
    }
    let manifest = dir.join("Cargo.toml");
    // The versions the MFDK builds and tests with; cargo drops what the
    // scaffold does not use and adds the scaffold's own packages.
    fs::write(dir.join("Cargo.lock"), include_str!("../../../Cargo.lock"))?;
    run_ok(
        Command::new("cargo")
            .args(["metadata", "--format-version", "1", "--manifest-path"])
            .arg(&manifest),
    )?;
    run_ok(
        Command::new("cargo")
            .env("MFDK_BLESS", "1")
            .args(["test", "--locked", "--manifest-path"])
            .arg(&manifest)
            .args(["--lib", "--", "mfdk_descriptor_is_current"]),
    )?;

    crate::skills::sync(&crate::skills::Place::project(dir))?;

    let git = |args: &[&str]| run_ok(Command::new("git").arg("-C").arg(dir).args(args));
    git(&["init", "-q", "-b", "main"])?;
    git(&["add", "-A"])?;
    let message = format!("chore: scaffold {} with mfdk new", options.name);
    git(&["commit", "-q", "-m", &message])?;
    let arch = if options.all { "all" } else { "host" };
    let bless = bless::Options::parse(&[
        "--arch".into(),
        arch.into(),
        "--base".into(),
        "HEAD".into(),
        "--manifest-path".into(),
        manifest.to_string_lossy().into_owned(),
    ])
    .map_err(|e| Fail(2, e))?;
    match bless::bless(&bless)? {
        0 => {}
        code => return Err(Fail(code, "the golden rows were not written".into())),
    }
    git(&["add", "-A"])?;
    git(&["commit", "-q", "--amend", "--no-edit"])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLACEHOLDERS: [&str; 5] = [
        "{{name}}",
        "{{crate}}",
        "{{mfdk}}",
        "{{rev}}",
        "{{version}}",
    ];

    fn pin() -> Pin {
        Pin {
            dependency: r#"git = "https://github.com/qvest-digital/MFDK", rev = "0123456789abcdef0123456789abcdef01234567""#.into(),
            rev: "0123456789abcdef0123456789abcdef01234567".into(),
            version: "0.0.0".into(),
        }
    }

    fn listing(files: &[(&str, String)]) -> String {
        files
            .iter()
            .map(|(path, text)| format!("==> {path} <==\n{text}"))
            .collect()
    }

    // Cargo reads every Cargo.toml in the checkout of a git dependency and
    // prints an error for one with placeholders, in each function's build.
    #[test]
    fn no_template_is_a_manifest_cargo_reads() {
        let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("templates")];
        let mut files = 0;
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                assert!(!path.ends_with("Cargo.toml"), "{}", path.display());
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    files += 1;
                }
            }
        }
        assert!(files > 0);
    }

    // The scaffold of one name and pin, file by file, as committed beside
    // the crate: a template change shows in review as this file's diff.
    // `MFDK_BLESS=1 cargo test` rewrites it.
    #[test]
    fn the_scaffold_is_the_committed_one() {
        committed("new-demo.txt", &render("demo-fn", &pin(), false));
    }

    // Of the source, only what differs from the scaffold above.
    #[test]
    fn the_source_scaffold_differs_as_committed() {
        let count = render("demo-fn", &pin(), false);
        let mut files = render("demo-fn", &pin(), true);
        files.retain(|file| !count.contains(file));
        committed("new-demo-source.txt", &files);
    }

    fn committed(fixture: &str, files: &[(&str, String)]) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(fixture);
        let rendered = listing(files);
        if std::env::var_os("MFDK_BLESS").is_some_and(|v| v == "1") {
            fs::write(&path, &rendered).unwrap();
        }
        let committed = fs::read_to_string(&path).unwrap_or_default();
        assert!(
            committed == rendered,
            "{} is stale; MFDK_BLESS=1 cargo test rewrites it",
            path.display()
        );
    }

    /// The scaffold `demo` rendered in `tmp`, pinning a stub `mfdk` crate
    /// whose `lib.rs` is `lib` by path.
    fn path_pinned_scaffold(tmp: &Path, lib: &str) -> PathBuf {
        let krate = tmp.join("mfdk/crates/mfdk");
        fs::create_dir_all(krate.join("src")).unwrap();
        fs::write(
            krate.join("Cargo.toml"),
            "[package]\nname = \"mfdk\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(krate.join("src/lib.rs"), lib).unwrap();
        let pin = Pin {
            dependency: format!("path = {:?}", krate.to_string_lossy()),
            rev: "0".repeat(40),
            version: "0.0.0".into(),
        };
        let dir = tmp.join("demo");
        for (path, text) in render("demo", &pin, false) {
            let path = dir.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        dir
    }

    // The scaffold's CI checks the format of its own workspace: `cargo fmt
    // --all` also takes local path dependencies, so it would flag or
    // rewrite the MFDK checkout of a path pin.
    #[test]
    fn the_ci_format_check_leaves_a_path_pinned_mfdk_checkout_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = path_pinned_scaffold(tmp.path(), "pub   fn unformatted( ) {}\n");
        let ci = fs::read_to_string(dir.join(".github/workflows/ci.yml")).unwrap();
        let fmt = ci
            .lines()
            .map(str::trim)
            .find(|l| l.starts_with("cargo fmt"))
            .unwrap();
        let out = Command::new("sh")
            .args(["-c", fmt])
            .current_dir(&dir)
            .env("CARGO_NET_OFFLINE", "true")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{fmt}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // A plain `cargo test` or `cargo build` in the scaffold takes the
    // compute crate, not only the function crate.
    #[test]
    fn the_scaffolds_default_members_are_every_member() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = path_pinned_scaffold(tmp.path(), "");
        let out = run_ok(
            Command::new("cargo")
                .args([
                    "metadata",
                    "--format-version",
                    "1",
                    "--no-deps",
                    "--offline",
                ])
                .current_dir(&dir),
        )
        .unwrap_or_else(|Fail(_, e)| panic!("{e}"));
        let metadata: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let ids = |key: &str| {
            let mut ids: Vec<String> = metadata[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| id.as_str().unwrap().to_owned())
                .collect();
            ids.sort();
            ids
        };
        assert_eq!(ids("workspace_default_members"), ids("workspace_members"));
        assert_eq!(ids("workspace_members").len(), 2);
    }

    #[test]
    fn the_same_name_and_pin_render_the_same_bytes_with_nothing_left_to_fill() {
        for (source, function) in [(false, "demo_fn::Counter"), (true, "demo_fn::Generator")] {
            let files = render("demo-fn", &pin(), source);
            assert_eq!(files, render("demo-fn", &pin(), source));
            for (path, text) in &files {
                for placeholder in PLACEHOLDERS {
                    assert!(!text.contains(placeholder), "{path} keeps {placeholder}");
                }
            }
            let main = &files.iter().find(|(p, _)| *p == "src/main.rs").unwrap().1;
            assert!(main.contains(function), "{main}");
        }
    }

    #[test]
    fn release_updates_keep_both_commit_pins_and_their_version_hints() {
        let mut pin = pin();
        pin.version = "1.2.3".into();
        let files = render("demo", &pin, false);
        let text = |path: &str| &files.iter().find(|(p, _)| *p == path).unwrap().1;
        let config: serde_json::Value = serde_json::from_str(text("renovate.json")).unwrap();
        assert_eq!(
            config["extends"].as_array().unwrap().last().unwrap(),
            "github>qvest-digital/MFDK:mfdk"
        );
        assert!(text("Cargo.toml").contains(&format!("rev = {:?} }} # v1.2.3", pin.rev)));
        assert!(
            text(".github/workflows/release.yml")
                .contains(&format!("function-release.yml@{} # v1.2.3", pin.rev))
        );
    }

    // A binary built with MFDK_SOURCE_REV pins the MFDK by git at that
    // commit, which the scaffold's Cargo.toml takes; one built without it
    // needs a checkout.
    #[test]
    fn the_commit_built_in_pins_the_mfdk_by_git_and_none_needs_a_checkout() {
        let options = Options::parse(&["demo".to_owned()]).unwrap();
        let rev = "89abcdef0123456789abcdef0123456789abcdef";
        let Ok(pin) = super::pin(&options, Some(rev)) else {
            panic!("a pin by the commit built in");
        };
        let files = render("demo", &pin, false);
        let text = |path: &str| &files.iter().find(|(p, _)| *p == path).unwrap().1;
        assert!(
            text("Cargo.toml").contains(&format!(
                "mfdk = {{ git = \"https://github.com/qvest-digital/MFDK\", rev = \"{rev}\" }}"
            )),
            "{}",
            text("Cargo.toml")
        );
        assert!(
            text(".github/workflows/release.yml").contains(&format!("function-release.yml@{rev}"))
        );
        let Err(Fail(code, message)) = super::pin(&options, None) else {
            panic!("a pin without a commit or a checkout");
        };
        assert_eq!(code, 2);
        assert!(message.contains("--mfdk-path"), "{message}");
    }

    // The MFDK publishes images at its release tags only, so the scaffold's
    // CI and Dockerfile name the builder and runtime of this binary's
    // version, never its commit.
    #[test]
    fn the_images_are_the_version_of_the_mfdk_that_scaffolds() {
        let options = Options::parse(&["demo".to_owned()]).unwrap();
        let rev = "89abcdef0123456789abcdef0123456789abcdef";
        let Ok(pin) = super::pin(&options, Some(rev)) else {
            panic!("a pin by the commit built in");
        };
        assert_eq!(pin.version, env!("CARGO_PKG_VERSION"));
        let files = render("demo", &pin, false);
        let text = |path: &str| &files.iter().find(|(p, _)| *p == path).unwrap().1;
        let v = env!("CARGO_PKG_VERSION");
        assert!(
            text(".github/workflows/ci.yml")
                .contains(&format!("'ghcr.io/qvest-digital/mfdk-builder:{v}'")),
            "{}",
            text(".github/workflows/ci.yml")
        );
        for image in ["mfdk-builder", "mfdk-runtime"] {
            assert!(
                text("Dockerfile").contains(&format!("=ghcr.io/qvest-digital/{image}:{v}\n")),
                "{}",
                text("Dockerfile")
            );
        }
        for (path, text) in &files {
            assert!(
                !text.contains(rev)
                    || matches!(*path, "Cargo.toml" | ".github/workflows/release.yml"),
                "{path} names the commit"
            );
        }
    }

    #[test]
    fn a_name_is_a_dns_label_starting_with_a_letter() {
        for name in ["a", "count", "my-fn2", &"a".repeat(MAX_NAME)] {
            assert_eq!(valid(name), Ok(()), "{name}");
        }
        for name in [
            "",
            "A",
            "1a",
            "-a",
            "a-",
            "a_b",
            "a.b",
            "a b",
            &"a".repeat(MAX_NAME + 1),
            // Names the runtime takes.
            "input",
            "mxl-demo",
        ] {
            assert!(valid(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn the_command_line_takes_one_name_and_the_arch() {
        let parse =
            |args: &[&str]| Options::parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        let o = parse(&["demo", "--arch", "host", "--mfdk-path", "/m"]).unwrap();
        assert_eq!((o.name.as_str(), o.all), ("demo", false));
        assert_eq!(o.mfdk_path, Some(PathBuf::from("/m")));
        assert!(parse(&["demo"]).unwrap().all);
        let source = |args: &[&str]| parse(args).map(|o| o.source);
        assert_eq!(source(&["demo"]), Ok(false));
        assert_eq!(source(&["demo", "--template", "count"]), Ok(false));
        assert_eq!(source(&["demo", "--template", "source"]), Ok(true));
        assert!(source(&["demo", "--template", "gain"]).is_err());
        assert!(source(&["demo", "--template"]).is_err());
        assert!(parse(&[]).is_err());
        assert!(parse(&["a", "b"]).is_err());
        assert!(parse(&["demo", "--lang", "rust"]).is_err());
        assert!(parse(&["demo", "--arch", "x86"]).is_err());
        assert!(parse(&["Demo"]).is_err());
    }
}
