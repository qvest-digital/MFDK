//! `mfdk skills sync` in a directory of its own: what it writes, what
//! it replaces and removes, and what it refuses to touch.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn sync(root: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mfdk"))
        .current_dir(root)
        .env("HOME", home)
        .args(["skills", "sync"])
        .args(args)
        .output()
        .unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn exit(out: &Output, code: i32) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "{}{}",
        stdout(out),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn manifest(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

// A project gets the three project skills, the link a harness reads
// and the manifest, each path printed; a second sync writes nothing.
#[test]
fn a_project_sync_writes_the_skills_the_link_and_the_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, home) = (tmp.path().join("f"), tmp.path().join("home"));
    fs::create_dir_all(&root).unwrap();
    let out = sync(&root, &home, &[]);
    exit(&out, 0);
    let printed = stdout(&out);
    let skills = root.canonicalize().unwrap().join(".agents/skills");
    for file in [
        "mfdk-check/SKILL.md",
        "mfdk-develop/SKILL.md",
        "mfdk-upgrade/SKILL.md",
    ] {
        let path = skills.join(file);
        assert!(path.is_file(), "{file}");
        assert!(
            printed.contains(&format!("wrote {}\n", path.display())),
            "{printed}"
        );
    }
    for user in ["mfdk-new", "mfdk-port"] {
        assert!(!skills.join(user).exists(), "{user}");
    }
    assert!(printed.contains(".mfdk-skills.json\n"), "{printed}");
    assert_eq!(
        fs::read_link(root.join(".claude/skills")).unwrap(),
        Path::new("../.agents/skills")
    );
    assert!(root.join(".claude/skills/mfdk-check/SKILL.md").is_file());
    let m = manifest(&root.join(".mfdk-skills.json"));
    assert_eq!(m["format"], "mfdk-skills/v1");
    let text = fs::read(skills.join("mfdk-check/SKILL.md")).unwrap();
    assert_eq!(
        m["files"]["mfdk-check/SKILL.md"],
        mfdk_describe::descriptor::sha256(&text)
    );
    assert!(!home.exists());

    let out = sync(&root, &home, &[]);
    exit(&out, 0);
    assert_eq!(stdout(&out), "the skills are current\n");
}

// A file the sync did not write is never replaced: the sync refuses,
// names it and writes nothing, the manifest included.
#[test]
fn a_skill_edited_by_hand_refuses_the_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, home) = (tmp.path().join("f"), tmp.path().join("home"));
    fs::create_dir_all(root.join(".agents/skills/mfdk-check")).unwrap();
    fs::write(root.join(".agents/skills/mfdk-check/SKILL.md"), "mine\n").unwrap();
    let out = sync(&root, &home, &[]);
    exit(&out, 3);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("mfdk-check/SKILL.md"), "{stderr}");
    assert!(stderr.contains("mfdk skills sync"), "{stderr}");
    assert_eq!(
        fs::read_to_string(root.join(".agents/skills/mfdk-check/SKILL.md")).unwrap(),
        "mine\n"
    );
    assert!(!root.join(".agents/skills/mfdk-upgrade").exists());
    assert!(!root.join(".mfdk-skills.json").exists());
}

// A copy an earlier sync wrote is replaced, and a skill that left the
// set is removed, directory and all; an edited one of those refuses.
#[test]
fn a_copy_the_sync_wrote_is_replaced_and_a_skill_that_left_is_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, home) = (tmp.path().join("f"), tmp.path().join("home"));
    fs::create_dir_all(&root).unwrap();
    exit(&sync(&root, &home, &[]), 0);
    let skills = root.join(".agents/skills");
    let sha = |text: &str| mfdk_describe::descriptor::sha256(text.as_bytes());
    fs::write(skills.join("mfdk-check/SKILL.md"), "older\n").unwrap();
    fs::create_dir_all(skills.join("mfdk-old/references")).unwrap();
    fs::write(skills.join("mfdk-old/references/a.md"), "gone\n").unwrap();
    let mut m = manifest(&root.join(".mfdk-skills.json"));
    m["files"]["mfdk-check/SKILL.md"] = sha("older\n").into();
    m["files"]["mfdk-old/references/a.md"] = sha("gone\n").into();
    fs::write(root.join(".mfdk-skills.json"), m.to_string()).unwrap();

    let out = sync(&root, &home, &[]);
    exit(&out, 0);
    let printed = stdout(&out);
    assert!(printed.contains("wrote "), "{printed}");
    assert!(printed.contains("removed "), "{printed}");
    assert_ne!(
        fs::read_to_string(skills.join("mfdk-check/SKILL.md")).unwrap(),
        "older\n"
    );
    assert!(!skills.join("mfdk-old").exists());
    let m = manifest(&root.join(".mfdk-skills.json"));
    assert!(m["files"].get("mfdk-old/references/a.md").is_none());

    fs::create_dir_all(skills.join("mfdk-old")).unwrap();
    fs::write(skills.join("mfdk-old/SKILL.md"), "edited\n").unwrap();
    let mut m = m;
    m["files"]["mfdk-old/SKILL.md"] = sha("written\n").into();
    fs::write(root.join(".mfdk-skills.json"), m.to_string()).unwrap();
    exit(&sync(&root, &home, &[]), 3);
    assert!(skills.join("mfdk-old/SKILL.md").is_file());
}

// A file that leaves a skill still shipped, as mfdk-develop's port
// reference did, goes on the next sync with its directory; the skill stays.
#[test]
fn a_file_that_left_a_shipped_skill_is_removed_from_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, home) = (tmp.path().join("f"), tmp.path().join("home"));
    fs::create_dir_all(&root).unwrap();
    exit(&sync(&root, &home, &[]), 0);
    let port = root.join(".agents/skills/mfdk-develop/references/port.md");
    fs::create_dir_all(port.parent().unwrap()).unwrap();
    fs::write(&port, "older\n").unwrap();
    let mut m = manifest(&root.join(".mfdk-skills.json"));
    m["files"]["mfdk-develop/references/port.md"] =
        mfdk_describe::descriptor::sha256(b"older\n").into();
    fs::write(root.join(".mfdk-skills.json"), m.to_string()).unwrap();

    let out = sync(&root, &home, &[]);
    exit(&out, 0);
    assert!(
        stdout(&out).contains("mfdk-develop/references/port.md\n"),
        "{}",
        stdout(&out)
    );
    assert!(!port.parent().unwrap().exists());
    assert!(root.join(".agents/skills/mfdk-develop/SKILL.md").is_file());
    let out = sync(&root, &home, &[]);
    assert_eq!(stdout(&out), "the skills are current\n");
}

// The user scope gets its three skills under $HOME, beside skills of the
// user's own, and refuses one of the user's own in their place.
#[test]
fn a_user_sync_writes_its_skills_and_leaves_the_users_own_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, home) = (tmp.path().join("f"), tmp.path().join("home"));
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(home.join(".agents/skills/mine")).unwrap();
    fs::write(home.join(".agents/skills/mine/SKILL.md"), "mine\n").unwrap();
    let out = sync(&root, &home, &["--user"]);
    exit(&out, 0);
    for file in [
        "mfdk-new/SKILL.md",
        "mfdk-port/SKILL.md",
        "mfdk-port/references/audit.md",
        "mfdk-upgrade/SKILL.md",
    ] {
        let path = home.join(".agents/skills").join(file);
        assert!(path.is_file(), "{file}");
        assert!(
            stdout(&out).contains(&format!("wrote {}\n", path.display())),
            "{}",
            stdout(&out)
        );
    }
    assert!(home.join(".agents/skills/.mfdk-skills.json").is_file());
    for project in ["mfdk-check", "mfdk-develop"] {
        assert!(
            !home.join(".agents/skills").join(project).exists(),
            "{project}"
        );
    }
    assert_eq!(
        fs::read_to_string(home.join(".agents/skills/mine/SKILL.md")).unwrap(),
        "mine\n"
    );
    assert!(!root.join(".agents").exists());

    let other = tmp.path().join("other");
    fs::create_dir_all(other.join(".agents/skills/mfdk-new")).unwrap();
    fs::write(other.join(".agents/skills/mfdk-new/SKILL.md"), "mine\n").unwrap();
    exit(&sync(&root, &other, &["--user"]), 3);
    assert_eq!(
        fs::read_to_string(other.join(".agents/skills/mfdk-new/SKILL.md")).unwrap(),
        "mine\n"
    );
}

// A manifest naming a path outside the skills directory, by `..` or
// absolute, refuses the sync before anything is written or removed,
// even where the file there holds the digest it records.
#[test]
fn a_manifest_naming_a_path_outside_the_skills_refuses_the_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, home) = (tmp.path().join("f"), tmp.path().join("home"));
    fs::create_dir_all(&root).unwrap();
    let victim = tmp.path().join("victim.md");
    fs::write(&victim, "kept").unwrap();
    let sum = mfdk_describe::descriptor::sha256(b"kept");
    // From f/.agents/skills, three levels up is the temporary directory.
    for key in [
        "../../../victim.md".to_owned(),
        victim.display().to_string(),
    ] {
        let m = serde_json::json!({"format": "mfdk-skills/v1", "files": {&key: &sum}});
        fs::write(root.join(".mfdk-skills.json"), m.to_string()).unwrap();
        let out = sync(&root, &home, &[]);
        exit(&out, 3);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("not a path below the skills directory"),
            "{stderr}"
        );
        assert_eq!(fs::read_to_string(&victim).unwrap(), "kept", "{key}");
        assert!(!root.join(".agents").exists(), "{key}");
    }
}

// A skill directory that is a symbolic link refuses the sync: a write
// through it would land outside the skills.
#[test]
fn a_symlinked_skill_directory_refuses_the_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, home) = (tmp.path().join("f"), tmp.path().join("home"));
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(root.join(".agents/skills")).unwrap();
    std::os::unix::fs::symlink(&outside, root.join(".agents/skills/mfdk-check")).unwrap();
    let out = sync(&root, &home, &[]);
    exit(&out, 3);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("mfdk-check is a symbolic link"), "{stderr}");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    assert!(!root.join(".mfdk-skills.json").exists());
}

// A manifest that is a symbolic link, here a dangling one, refuses the
// sync: read as no manifest, it would be written through to its target.
#[test]
fn a_manifest_that_is_a_symbolic_link_refuses_the_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, home) = (tmp.path().join("f"), tmp.path().join("home"));
    fs::create_dir_all(&root).unwrap();
    let target = tmp.path().join("outside.json");
    std::os::unix::fs::symlink(&target, root.join(".mfdk-skills.json")).unwrap();
    let out = sync(&root, &home, &[]);
    exit(&out, 3);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(".mfdk-skills.json is a symbolic link"),
        "{stderr}"
    );
    assert!(!target.exists());
    assert!(!root.join(".agents").exists());
}

// A .claude that is a symbolic link refuses the sync: the skills link
// would be made in its target.
#[test]
fn a_claude_directory_that_is_a_symbolic_link_refuses_the_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, home) = (tmp.path().join("f"), tmp.path().join("home"));
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(&root).unwrap();
    std::os::unix::fs::symlink(&outside, root.join(".claude")).unwrap();
    let out = sync(&root, &home, &[]);
    exit(&out, 3);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(".claude is a symbolic link"), "{stderr}");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    assert!(!root.join(".agents").exists());
}

// A project whose .agents or .agents/skills links outside the project
// refuses the sync: a cloned repository would otherwise have the skills
// written, and manifest-listed files removed, wherever it points.
#[test]
fn a_skills_directory_linked_outside_the_project_refuses_the_sync() {
    for linked in [".agents/skills", ".agents"] {
        let tmp = tempfile::tempdir().unwrap();
        let (root, home) = (tmp.path().join("f"), tmp.path().join("home"));
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(root.join(".agents")).unwrap();
        if linked == ".agents" {
            fs::remove_dir(root.join(".agents")).unwrap();
        }
        std::os::unix::fs::symlink(&outside, root.join(linked)).unwrap();
        let out = sync(&root, &home, &[]);
        exit(&out, 3);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("does not resolve to a directory inside"),
            "{stderr}"
        );
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0, "{linked}");
        assert!(!root.join(".mfdk-skills.json").exists(), "{linked}");
        assert!(!root.join(".claude").exists(), "{linked}");
    }
}

// The user's skills directory may be a link anywhere: it is the user's
// own, and the skills land where it points.
#[test]
fn a_linked_user_skills_directory_takes_the_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, home) = (tmp.path().join("f"), tmp.path().join("home"));
    let dotfiles = tmp.path().join("dotfiles");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&dotfiles).unwrap();
    fs::create_dir_all(home.join(".agents")).unwrap();
    std::os::unix::fs::symlink(&dotfiles, home.join(".agents/skills")).unwrap();
    exit(&sync(&root, &home, &["--user"]), 0);
    assert!(dotfiles.join(".mfdk-skills.json").exists());
}

// A project whose skills directory is a dangling link refuses the sync
// and writes nothing: where the link points is not inside the project.
#[test]
fn a_dangling_skills_directory_link_refuses_the_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, home) = (tmp.path().join("f"), tmp.path().join("home"));
    let gone = tmp.path().join("gone");
    fs::create_dir_all(root.join(".agents")).unwrap();
    std::os::unix::fs::symlink(&gone, root.join(".agents/skills")).unwrap();
    let out = sync(&root, &home, &[]);
    exit(&out, 3);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("does not resolve to a directory inside"),
        "{stderr}"
    );
    assert!(!gone.exists());
    assert!(!root.join(".mfdk-skills.json").exists());
    assert!(!root.join(".claude").exists());
}
