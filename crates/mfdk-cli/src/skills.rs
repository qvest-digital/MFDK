//! `mfdk skills sync`: the skills this mfdk ships, written where an
//! agent harness loads them, with a manifest of the digest of each file
//! written.
//!
//! ```text
//! project   <root>/.agents/skills/<skill>/...   <root>/.mfdk-skills.json
//!           <root>/.claude/skills -> ../.agents/skills, when absent
//! --user    $HOME/.agents/skills/<skill>/...    $HOME/.agents/skills/.mfdk-skills.json
//! ```
//!
//! A file is replaced or removed only while it holds what the manifest
//! says the sync wrote; any other file in the way refuses the sync,
//! before anything is written.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use mfdk_describe::descriptor::sha256;
use serde_json::{Value, json};

use crate::bless::Fail;

/// The project skills, by path below the skills directory.
pub(crate) const PROJECT: [(&str, &str); 3] = [
    (
        "mfdk-check/SKILL.md",
        include_str!("../../../skills/mfdk-check/SKILL.md"),
    ),
    (
        "mfdk-develop/SKILL.md",
        include_str!("../../../skills/mfdk-develop/SKILL.md"),
    ),
    (
        "mfdk-upgrade/SKILL.md",
        include_str!("../../../skills/mfdk-upgrade/SKILL.md"),
    ),
];

/// The user skills: those that start with no function checkout, or with
/// one whose own skills are older.
const USER: [(&str, &str); 4] = [
    (
        "mfdk-new/SKILL.md",
        include_str!("../../../skills/mfdk-new/SKILL.md"),
    ),
    (
        "mfdk-port/SKILL.md",
        include_str!("../../../skills/mfdk-port/SKILL.md"),
    ),
    (
        "mfdk-port/references/audit.md",
        include_str!("../../../skills/mfdk-port/references/audit.md"),
    ),
    (
        "mfdk-upgrade/SKILL.md",
        include_str!("../../../skills/mfdk-upgrade/SKILL.md"),
    ),
];

const FORMAT: &str = "mfdk-skills/v1";

#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    user: bool,
}

impl Options {
    pub fn parse(args: &[String]) -> Result<Options, String> {
        let Some((verb, rest)) = args.split_first() else {
            return Err("skills takes sync".into());
        };
        if verb != "sync" {
            return Err(format!("skills takes sync, not {verb}"));
        }
        let mut options = Options { user: false };
        for arg in rest {
            match arg.as_str() {
                "--user" => options.user = true,
                other => return Err(format!("unknown argument {other}")),
            }
        }
        Ok(options)
    }
}

/// Where one scope's skills go.
pub(crate) struct Place {
    /// The project's root, which the skills directory must resolve
    /// inside; the user's skills directory may resolve anywhere.
    root: Option<PathBuf>,
    dir: PathBuf,
    manifest: PathBuf,
    /// The `.claude/skills` link a project gets.
    link: Option<PathBuf>,
    files: &'static [(&'static str, &'static str)],
}

impl Place {
    pub(crate) fn project(root: &Path) -> Place {
        Place {
            root: Some(root.to_owned()),
            dir: root.join(".agents/skills"),
            manifest: root.join(".mfdk-skills.json"),
            link: Some(root.join(".claude/skills")),
            files: &PROJECT,
        }
    }

    fn user(home: &Path) -> Place {
        let dir = home.join(".agents/skills");
        Place {
            root: None,
            manifest: dir.join(".mfdk-skills.json"),
            dir,
            link: None,
            files: &USER,
        }
    }
}

/// The digest of each shipped file, as the manifest holds it.
fn digests(files: &[(&str, &str)]) -> BTreeMap<String, String> {
    files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), sha256(text.as_bytes())))
        .collect()
}

/// The manifest's digests; none for a missing manifest. A path that
/// is not relative and below the skills directory refuses with exit 3:
/// a sync would remove the file it names.
fn written(manifest: &Path) -> Result<BTreeMap<String, String>, Fail> {
    // A link, dangling or not, would be read as the manifest and
    // written through, outside the skills.
    if is_link(manifest) {
        return Err(Fail(
            3,
            format!(
                "refused: {} is a symbolic link; mfdk skills sync writes and removes \
                 nothing while it is",
                manifest.display()
            ),
        ));
    }
    let bytes = match fs::read(manifest) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        other => other?,
    };
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|e| Fail(2, format!("{}: {e}", manifest.display())))?;
    let malformed = || Fail(2, format!("{}: no {FORMAT} manifest", manifest.display()));
    let entries = value["files"]
        .as_object()
        .filter(|_| value["format"] == FORMAT)
        .ok_or_else(malformed)?;
    let mut files = BTreeMap::new();
    for (path, sum) in entries {
        let sum = sum
            .as_str()
            .filter(|s| is_digest(s))
            .ok_or_else(malformed)?;
        files.insert(path.clone(), sum.to_owned());
    }
    // Only the spelling the sync writes: an alias such as `a//b` of a
    // shipped path would read as a file that left the set, and be removed.
    let below = |path: &str| {
        path.split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
    };
    if let Some(path) = files.keys().find(|p| !below(p)) {
        return Err(Fail(
            3,
            format!(
                "refused: {} names {path:?}, which is not a path below the skills \
                 directory; mfdk skills sync writes and removes nothing for it",
                manifest.display()
            ),
        ));
    }
    Ok(files)
}

/// Refuses a project whose skills directory resolves outside it.
fn contained(place: &Place) -> Result<(), Fail> {
    match &place.root {
        Some(root) if !inside(root, &place.dir) => Err(Fail(
            3,
            format!(
                "refused: {} does not resolve to a directory inside {}; mfdk skills \
                 sync writes and removes nothing for it",
                place.dir.display(),
                root.display()
            ),
        )),
        _ => Ok(()),
    }
}

/// Whether `dir`, or the deepest of its directories that exists, resolves
/// inside `root`: a committed link there would reach out of the project.
fn inside(root: &Path, dir: &Path) -> bool {
    let Some(at) = dir.ancestors().find(|a| fs::symlink_metadata(a).is_ok()) else {
        return false;
    };
    match (root.canonicalize(), at.canonicalize()) {
        (Ok(root), Ok(at)) => at.starts_with(root),
        _ => false,
    }
}

fn is_digest(sum: &str) -> bool {
    sum.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// The first of `target` and its directories below `dir` that is a
/// symbolic link: a write or removal there would reach past the skills.
fn linked(dir: &Path, target: &Path) -> Option<PathBuf> {
    target
        .ancestors()
        .take_while(|a| a.starts_with(dir) && *a != dir)
        .find(|a| is_link(a))
        .map(Path::to_path_buf)
}

/// The digest of the file at `path`, `None` if there is none.
fn digest(path: &Path) -> Result<Option<String>, Fail> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(sha256(&bytes))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Fail(2, format!("{}: {e}", path.display()))),
    }
}

/// The paths at `place` that differ from the shipped skills, the
/// manifest included; none when the skills are current.
pub(crate) fn stale(place: &Place) -> Result<Vec<PathBuf>, Fail> {
    contained(place)?;
    let want = digests(place.files);
    let mut off = Vec::new();
    for (path, sum) in &want {
        let target = place.dir.join(path);
        if digest(&target)?.as_ref() != Some(sum) {
            off.push(target);
        }
    }
    let had = written(&place.manifest)?;
    for path in had.keys().filter(|p| !want.contains_key(*p)) {
        let target = place.dir.join(path);
        if digest(&target)?.is_some() {
            off.push(target);
        }
    }
    if had != want {
        off.push(place.manifest.clone());
    }
    Ok(off)
}

/// Writes the shipped skills at `place` and returns a line per path
/// written or removed. A file the manifest does not record as written
/// refuses the sync with exit 3, and nothing is written.
pub(crate) fn sync(place: &Place) -> Result<Vec<String>, Fail> {
    contained(place)?;
    let want = digests(place.files);
    let had = written(&place.manifest)?;
    let mut writes = Vec::new();
    let mut removals = Vec::new();
    let mut refused = Vec::new();
    for (path, text) in place.files {
        let target = place.dir.join(path);
        match digest(&target)? {
            Some(sum) if sum == want[*path] => {}
            Some(sum) if had.get(*path) != Some(&sum) => refused.push(target),
            _ => writes.push((target, *text)),
        }
    }
    for (path, sum) in had.iter().filter(|(p, _)| !want.contains_key(*p)) {
        let target = place.dir.join(path);
        match digest(&target)? {
            None => {}
            Some(found) if &found == sum => removals.push(target),
            Some(_) => refused.push(target),
        }
    }
    let mut links: Vec<PathBuf> = writes
        .iter()
        .map(|(target, _)| target)
        .chain(&removals)
        .filter_map(|target| linked(&place.dir, target))
        .collect();
    // The directory the project's link is to be made in: a link, or a
    // file, which would fail the sync after the skills are written.
    let parent = place
        .link
        .as_ref()
        .filter(|link| fs::symlink_metadata(link).is_err())
        .and_then(|link| link.parent());
    links.extend(parent.filter(|p| is_link(p)).map(Path::to_path_buf));
    refused.extend(
        parent
            .filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
            .map(Path::to_path_buf),
    );
    links.sort();
    links.dedup();
    if !links.is_empty() {
        let list: Vec<String> = links.iter().map(|p| p.display().to_string()).collect();
        return Err(Fail(
            3,
            format!(
                "refused: {} is a symbolic link, which mfdk skills sync writes \
                 nothing through; replace it with a directory and run mfdk skills \
                 sync again",
                list.join(", ")
            ),
        ));
    }
    if !refused.is_empty() {
        let list: Vec<String> = refused.iter().map(|p| p.display().to_string()).collect();
        return Err(Fail(
            3,
            format!(
                "refused: mfdk skills sync did not write {}; move it away and run \
                 mfdk skills sync again",
                list.join(", ")
            ),
        ));
    }

    let mut done = Vec::new();
    for (target, text) in writes {
        fs::create_dir_all(target.parent().expect("a skill directory"))?;
        fs::write(&target, text)?;
        done.push(format!("wrote {}", target.display()));
    }
    for target in removals {
        fs::remove_file(&target)?;
        done.push(format!("removed {}", target.display()));
        // The directories the file leaves empty, up to the skills
        // directory.
        let mut dir = target.parent();
        while let Some(d) = dir.filter(|d| d.starts_with(&place.dir) && *d != place.dir) {
            if fs::remove_dir(d).is_err() {
                break;
            }
            dir = d.parent();
        }
    }
    if let Some(link) = &place.link
        && fs::symlink_metadata(link).is_err()
    {
        fs::create_dir_all(link.parent().expect("a .claude directory"))?;
        std::os::unix::fs::symlink("../.agents/skills", link)?;
        done.push(format!("linked {} -> ../.agents/skills", link.display()));
    }
    if had != want {
        let manifest = json!({"format": FORMAT, "files": want});
        fs::create_dir_all(place.manifest.parent().expect("a directory"))?;
        fs::write(
            &place.manifest,
            format!("{}\n", serde_json::to_string_pretty(&manifest)?),
        )?;
        done.push(format!("wrote {}", place.manifest.display()));
    }
    Ok(done)
}

pub fn run(options: &Options) -> ExitCode {
    let place = if options.user {
        std::env::var_os("HOME")
            .map(|home| Place::user(Path::new(&home)))
            .ok_or_else(|| Fail(2, "HOME is not set".into()))
    } else {
        std::env::current_dir()
            .map(|root| Place::project(&root))
            .map_err(Fail::from)
    };
    match place.and_then(|place| sync(&place)) {
        Ok(done) if done.is_empty() => {
            println!("the skills are current");
            ExitCode::SUCCESS
        }
        Ok(done) => {
            for line in done {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(Fail(code, message)) => {
            eprintln!("{message}");
            ExitCode::from(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn options_take_sync_and_the_user_scope() {
        assert_eq!(
            Options::parse(&args(&["sync"])),
            Ok(Options { user: false })
        );
        assert_eq!(
            Options::parse(&args(&["sync", "--user"])),
            Ok(Options { user: true })
        );
        assert!(Options::parse(&args(&[])).is_err());
        assert!(Options::parse(&args(&["list"])).is_err());
        assert!(Options::parse(&args(&["sync", "--force"])).is_err());
    }

    /// Every `mfdk` command a skill names: from its code blocks, which an
    /// agent runs, and from its inline code, which names them; each
    /// `<placeholder>` filled.
    fn commands() -> Vec<(String, bool, Vec<String>)> {
        let mut found = Vec::new();
        for (path, text) in PROJECT.iter().chain(&USER) {
            let mut block = false;
            for line in text.lines() {
                if line.trim_start().starts_with("```") {
                    block = !block;
                    continue;
                }
                let spans: Vec<&str> = if block {
                    vec![line.trim()]
                } else {
                    line.split('`').skip(1).step_by(2).collect()
                };
                for span in spans.into_iter().filter(|s| s.starts_with("mfdk ")) {
                    let words = span
                        .split_whitespace()
                        .skip(1)
                        .map(|w| match w {
                            "<name>" => "demo".to_owned(),
                            "<step>" => "decisions".to_owned(),
                            w if w.starts_with('<') && w.ends_with('>') => "x".to_owned(),
                            w => w.to_owned(),
                        })
                        .collect();
                    found.push(((*path).to_owned(), block, words));
                }
            }
        }
        found
    }

    /// The first flag of `words` that no usage line of `verb` names.
    fn unknown_flag(verb: &str, words: &[String]) -> Option<String> {
        let named: Vec<&str> = crate::USAGE
            .lines()
            .filter(|line| line.contains(&format!("mfdk {verb} ")))
            .flat_map(|line| line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')))
            .filter(|word| word.starts_with("--"))
            .collect();
        words
            .iter()
            .find(|w| w.starts_with("--") && !named.contains(&w.as_str()))
            .cloned()
    }

    #[test]
    fn a_flag_is_known_only_whole_and_only_to_its_verb() {
        let words = |w: &[&str]| args(w);
        assert_eq!(unknown_flag("check", &words(&["--breaking"])), None);
        assert_eq!(unknown_flag("check", &words(&["--merge", "x"])), None);
        assert_eq!(unknown_flag("skills", &words(&["sync", "--user"])), None);
        assert_eq!(
            unknown_flag("check", &words(&["--bas"])),
            Some("--bas".into())
        );
        assert_eq!(
            unknown_flag("check", &words(&["--user"])),
            Some("--user".into())
        );
        assert_eq!(
            unknown_flag("new", &words(&["--prune"])),
            Some("--prune".into())
        );
    }

    // A skill that names a verb or a flag this mfdk lacks fails here: a
    // command to run through the parser its verb runs, a command named in
    // the text against its verb's usage.
    #[test]
    fn every_command_a_skill_names_parses() {
        let commands = commands();
        for verb in ["new", "check", "bless", "skills"] {
            assert!(
                commands.iter().any(|(_, block, w)| *block && w[0] == verb),
                "no skill runs mfdk {verb}"
            );
        }
        for (path, block, words) in &commands {
            let (verb, rest) = words.split_first().expect("a verb");
            let parsed = match verb.as_str() {
                _ if !*block => {
                    unknown_flag(verb, rest).map_or(Ok(()), |w| Err(format!("no flag {w}")))
                }
                "new" => crate::new::Options::parse(rest).map(drop),
                "check" => crate::check::Options::parse(rest).map(drop),
                "bless" => crate::bless::Options::parse(rest).map(drop),
                "skills" => Options::parse(rest).map(drop),
                other => Err(format!("no verb {other}")),
            };
            let known = ["new", "check", "bless", "skills"].contains(&verb.as_str());
            assert!(known, "{path}: mfdk {}", words.join(" "));
            assert_eq!(parsed, Ok(()), "{path}: mfdk {}", words.join(" "));
        }
    }

    #[test]
    fn every_skill_has_a_name_and_a_description_that_fit_the_spec() {
        for (path, text) in PROJECT.iter().chain(&USER) {
            let Some((dir, "SKILL.md")) = path.split_once('/') else {
                continue;
            };
            let front = text
                .strip_prefix("---\n")
                .and_then(|t| t.split_once("\n---\n"))
                .map(|(f, _)| f)
                .unwrap_or_else(|| panic!("{path}: no frontmatter"));
            // As a harness reads it: YAML.
            let meta: BTreeMap<String, String> =
                serde_yaml_ng::from_str(front).unwrap_or_else(|e| panic!("{path}: {e}"));
            assert_eq!(meta["name"], dir, "{path}");
            let description = &meta["description"];
            assert!(description.len() <= 1024, "{path}");
            assert!(description.contains("Use when"), "{path}");
            assert!(text.is_ascii(), "{path}");
        }
    }

    fn synced() -> (tempfile::TempDir, Place) {
        let tmp = tempfile::tempdir().unwrap();
        let place = Place::project(tmp.path());
        sync(&place).unwrap_or_else(|Fail(_, m)| panic!("{m}"));
        (tmp, place)
    }

    fn manifest(place: &Place, files: Value) {
        let m = json!({"format": FORMAT, "files": files});
        fs::write(&place.manifest, m.to_string()).unwrap();
    }

    // A key spelling a shipped file another way, `a//b` or `a/./b`, names
    // that file: read as one that left the set, it would be removed.
    #[test]
    fn a_manifest_key_spelled_another_way_refuses_the_sync() {
        let (_tmp, place) = synced();
        let sum = digests(&PROJECT)["mfdk-check/SKILL.md"].clone();
        for alias in ["mfdk-check//SKILL.md", "mfdk-check/./SKILL.md"] {
            manifest(&place, json!({alias: &sum}));
            let Err(Fail(code, _)) = sync(&place) else {
                panic!("{alias} synced");
            };
            assert_eq!(code, 3, "{alias}");
            assert!(place.dir.join("mfdk-check/SKILL.md").is_file(), "{alias}");
        }
    }

    // Entries that are not path-to-digest strings are no manifest: an
    // error, exit 2, with nothing written, never read as no entries.
    #[test]
    fn a_manifest_whose_entries_are_not_digests_is_an_error() {
        let (_tmp, place) = synced();
        let sum = digests(&PROJECT)["mfdk-check/SKILL.md"].clone();
        for files in [
            json!([]),
            json!({"mfdk-check/SKILL.md": false}),
            json!({"mfdk-check/SKILL.md": "sha256:00"}),
            json!({"mfdk-check/SKILL.md": &sum, "../bad": false}),
        ] {
            manifest(&place, files.clone());
            let before = fs::read(&place.manifest).unwrap();
            let Err(Fail(code, _)) = sync(&place) else {
                panic!("{files} synced");
            };
            assert_eq!(code, 2, "{files}");
            assert!(matches!(stale(&place), Err(Fail(2, _))), "{files}");
            assert_eq!(fs::read(&place.manifest).unwrap(), before, "{files}");
        }
    }

    // A file at .claude refuses the sync before the skills are written:
    // making the link in it would fail after them.
    #[test]
    fn a_file_where_the_link_directory_goes_refuses_the_sync() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(".claude"), "mine\n").unwrap();
        let place = Place::project(tmp.path());
        let Err(Fail(code, message)) = sync(&place) else {
            panic!("synced");
        };
        assert_eq!(code, 3, "{message}");
        assert!(message.contains(".claude"), "{message}");
        assert!(!tmp.path().join(".agents").exists());
        assert!(!place.manifest.exists());
        assert_eq!(
            fs::read_to_string(tmp.path().join(".claude")).unwrap(),
            "mine\n"
        );
    }

    // A project reached through a symbolic link, as a checkout under a
    // linked directory is, still syncs: both sides compare resolved.
    #[test]
    fn a_project_under_a_symlinked_path_still_syncs() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir_all(real.join("f")).unwrap();
        std::os::unix::fs::symlink(&real, tmp.path().join("link")).unwrap();
        let root = tmp.path().join("link/f");
        let done = sync(&Place::project(&root)).unwrap_or_else(|Fail(_, m)| panic!("{m}"));
        assert!(!done.is_empty());
        assert!(real.join("f/.agents/skills/mfdk-check/SKILL.md").is_file());
        let off = stale(&Place::project(&root)).unwrap_or_else(|Fail(_, m)| panic!("{m}"));
        assert!(off.is_empty(), "{off:?}");
    }
}
