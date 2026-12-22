//! `include_ui!`: the files of a built UI as a table in the binary.

use std::path::{Path, PathBuf};

use proc_macro2::TokenStream;
use quote::quote;
use syn::{Error, LitStr, Result};

pub fn include(dir: &LitStr) -> Result<TokenStream> {
    let name = dir.value();
    let fail = |what: String| Error::new(dir.span(), format!("include_ui!: {what}"));
    let crate_dir = std::env::var_os("CARGO_MANIFEST_DIR").map_or_else(PathBuf::new, PathBuf::from);
    let at = |e: std::io::Error| fail(format!("{name}: {e}"));
    let root = crate_dir.join(&name).canonicalize().map_err(at)?;
    let mut files = Vec::new();
    walk(&root, &root, &mut files).map_err(|e| fail(format!("{name}: {e}")))?;
    files.sort();
    if !files.iter().any(|(path, _)| path == "index.html") {
        return Err(fail(format!("{name}: no index.html")));
    }
    let entries = files
        .iter()
        .map(|(path, file)| quote!((#path, ::core::include_bytes!(#file) as &'static [u8])));
    Ok(quote!({
        const FILES: &[(&str, &[u8])] = &[#(#entries),*];
        FILES
    }))
}

/// The files below `dir` by their `/`-separated path from `root`, each
/// with where it is. Names with a leading dot are left out, but
/// `.well-known`.
fn walk(
    root: &Path,
    dir: &Path,
    files: &mut Vec<(String, String)>,
) -> std::result::Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let below = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') && name != ".well-known" {
            continue;
        }
        let real = path.canonicalize().map_err(|e| format!("{below}: {e}"))?;
        if path.is_symlink() && (real.is_dir() || !real.starts_with(root)) {
            return Err(format!("{below} is a symlink to a directory or out of it"));
        }
        if real.is_dir() {
            walk(root, &path, files)?;
            continue;
        }
        let real = real.to_str().filter(|_| path.to_str().is_some());
        let real = real.ok_or_else(|| format!("{below} is not UTF-8"))?;
        files.push((below, real.to_owned()));
    }
    Ok(())
}
