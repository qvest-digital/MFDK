//! `mfdk-render`, run as a function repository's release runs it.

use mfdk_chart::{Options, render};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn descriptor() -> PathBuf {
    root().join("examples/timecode/mfdk.descriptor.json")
}

/// A fresh output directory for `test`.
fn out(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("render")
        .join(test);
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mfdk-render"))
        .args(args)
        .output()
        .unwrap()
}

fn render_to(out: &Path, library: Option<&Path>) -> Output {
    let d = descriptor();
    let mut args = vec![
        "--descriptor",
        d.to_str().unwrap(),
        "--image",
        "example.org/tcgen:1.2.3",
        "--version",
        "1.2.3",
        "--out",
        out.to_str().unwrap(),
    ];
    if let Some(library) = library {
        args.extend(["--library", library.to_str().unwrap()]);
    }
    run(&args)
}

// The chart is published from these files alone, so they must be exactly
// what the library renders for the same options.
#[test]
fn it_writes_the_chart_of_the_descriptor() {
    let out = out("files");
    let o = render_to(&out, None);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let bytes = std::fs::read(descriptor()).unwrap();
    let options = Options {
        version: "1.2.3".into(),
        image: "example.org/tcgen:1.2.3".into(),
    };
    for (path, text) in render(&bytes, &options).unwrap().files {
        let written = std::fs::read_to_string(out.join(path)).unwrap();
        assert_eq!(written, text, "{path}");
    }
    let chart = std::fs::read_to_string(out.join("Chart.yaml")).unwrap();
    assert!(chart.contains("version: \"1.2.3\"\n"), "{chart}");
    // Without --library the chart resolves the library from its repository.
    assert!(!out.join("charts").exists());
}

#[test]
fn a_missing_flag_is_a_usage_error() {
    let o = run(&["--descriptor", "x.json", "--image", "i", "--version", "1"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("--out"));
    let o = run(&["--frobnicate", "1"]);
    assert_eq!(o.status.code(), Some(2));
}

#[test]
fn a_descriptor_it_cannot_read_or_render_fails() {
    let out = out("fails");
    let missing = out.join("missing.json");
    let o = run(&[
        "--descriptor",
        missing.to_str().unwrap(),
        "--image",
        "i",
        "--version",
        "1",
        "--out",
        out.to_str().unwrap(),
    ]);
    assert_eq!(o.status.code(), Some(1));
    std::fs::create_dir_all(&out).unwrap();
    let bad = out.join("bad.json");
    std::fs::write(&bad, b"{}").unwrap();
    let o = run(&[
        "--descriptor",
        bad.to_str().unwrap(),
        "--image",
        "i",
        "--version",
        "1",
        "--out",
        out.to_str().unwrap(),
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(!out.join("Chart.yaml").exists());
}

// With --library the chart carries the library and renders offline. The
// copy's version stands in for the checkout's 0.0.0 in a released
// mfdk-render: the library refuses a chart generated for another version.
#[test]
#[ignore = "needs helm; the kind job runs it"]
fn with_the_library_the_chart_renders_offline() {
    let out = out("library");
    let library = out.join("mfdk-chart");
    std::fs::create_dir_all(&out).unwrap();
    let copied = Command::new("cp")
        .arg("-r")
        .arg(root().join("chart/mfdk-chart"))
        .arg(&library)
        .status()
        .unwrap();
    assert!(copied.success());
    let meta = library.join("Chart.yaml");
    let text = std::fs::read_to_string(&meta).unwrap();
    let other = text.replace("version: 0.0.0", "version: 0.0.1");
    assert_ne!(other, text);
    std::fs::write(&meta, other).unwrap();
    let out = out.join("chart");
    let o = render_to(&out, Some(&library));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let packaged: Vec<_> = std::fs::read_dir(out.join("charts")).unwrap().collect();
    assert_eq!(packaged.len(), 1, "{packaged:?}");
    let t = Command::new("helm")
        .args(["template", "tc"])
        .arg(&out)
        .args(["--set-json", r#"mxl.volume={"emptyDir":{}}"#])
        .output()
        .unwrap();
    assert!(t.status.success(), "{}", String::from_utf8_lossy(&t.stderr));
    let manifests = String::from_utf8(t.stdout).unwrap();
    assert!(manifests.contains("kind: StatefulSet"), "{manifests}");
    assert!(
        manifests.contains("image: example.org/tcgen:1.2.3"),
        "{manifests}"
    );
}
