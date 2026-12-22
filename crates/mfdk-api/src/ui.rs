//! The function's own web UI at `/`: the files built into the binary, or
//! those of a directory.
//!
//! ```text
//! GET /<path>  /api, /auth and below       never the UI's
//!              a file of the bundle        200, its content type
//!              none, named like an asset   404
//!              none otherwise, and /       200, index.html
//! ```
//!
//! The files are served to everybody: a page has to load before its user
//! can sign in, and what it shows comes from the API.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::{Method, Response, header};
use mfdk_describe::describe::Ui;

use crate::{HeaderMap, Problem, not_allowed, problem};

/// The Content-Security-Policy of a UI that declares none: everything
/// from the page's own origin, the API and its view stream included, and
/// no page of another origin around it.
pub const CSP: &str = "default-src 'self'; frame-ancestors 'self'; base-uri 'self'";

/// The most bytes the files of a [`Ui::Dir`] hold together: they stay in
/// the process's memory.
pub const MAX_DIR: u64 = 32 << 20;

const INDEX: &str = "index.html";

/// A UI and its policy. The files are read once, and every answer shares
/// their bytes, so a client that takes none of them holds no copy.
pub(crate) struct Site {
    files: BTreeMap<String, File>,
    csp: header::HeaderValue,
}

struct File {
    body: Bytes,
    /// Its `ETag`, quoted.
    tag: String,
}

impl Site {
    /// The site of `ui`, which holds an `index.html`, under `csp` or
    /// [`CSP`].
    pub(crate) fn new(ui: &Ui, csp: Option<&str>) -> Result<Site, String> {
        let csp = header::HeaderValue::from_str(csp.unwrap_or(CSP))
            .map_err(|_| "ui: the csp is no header value".to_owned())?;
        let files: BTreeMap<String, File> = match ui {
            Ui::Embedded(files) => files
                .iter()
                .map(|(name, body)| ((*name).to_owned(), File::new(Bytes::from_static(body))))
                .collect(),
            Ui::Dir(dir) => load(dir).map_err(|e| format!("ui: {dir}: {e}"))?,
        };
        if !files.contains_key(INDEX) {
            return Err(format!("ui: no {INDEX}"));
        }
        Ok(Site { files, csp })
    }

    /// The answer for the decoded `path`, without its leading slash.
    pub(crate) fn answer(
        &self,
        method: &Method,
        path: &str,
        headers: &HeaderMap,
    ) -> Response<Full<Bytes>> {
        if method != Method::GET && method != Method::HEAD {
            return not_allowed("GET, HEAD");
        }
        let (name, file) = match self.files.get(path) {
            Some(file) => (path, file),
            // A missing asset answered with the page would run as a script
            // or a style, so only a path that names none gets it.
            None if kind(path).is_some_and(|k| k != HTML) => {
                return problem(&Problem::new("not_found"));
            }
            None => (INDEX, &self.files[INDEX]),
        };
        // A proxy that compresses an answer marks its tag weak.
        let known = (headers.get_all(header::IF_NONE_MATCH).iter())
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(str::trim)
            .any(|t| t == "*" || t.strip_prefix("W/").unwrap_or(t) == file.tag);
        let mut response = Response::default();
        if known {
            *response.status_mut() = hyper::StatusCode::NOT_MODIFIED;
        } else {
            *response.body_mut() = Full::new(file.body.clone());
        }
        let cache = if hashed(name) {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
        let fixed = header::HeaderValue::from_static;
        let h = response.headers_mut();
        let content_type = kind(name).unwrap_or("application/octet-stream");
        h.insert(header::CONTENT_TYPE, fixed(content_type));
        h.insert(header::CACHE_CONTROL, fixed(cache));
        h.insert(header::ETAG, file.tag.parse().expect("base64 in quotes"));
        h.insert(header::CONTENT_SECURITY_POLICY, self.csp.clone());
        h.insert(header::X_CONTENT_TYPE_OPTIONS, fixed("nosniff"));
        response
    }
}

impl File {
    fn new(body: Bytes) -> File {
        let digest = ring::digest::digest(&ring::digest::SHA256, &body);
        let tag = format!("\"{}\"", URL_SAFE_NO_PAD.encode(digest));
        File { body, tag }
    }
}

/// The files of the directory `dir` by their path below it.
fn load(dir: &str) -> Result<BTreeMap<String, File>, String> {
    let root = Path::new(dir).canonicalize().map_err(|e| e.to_string())?;
    let mut found = Vec::new();
    walk(&root, "", &mut vec![root.clone()], &mut found)?;
    let total: u64 = found.iter().map(|(_, _, size)| size).sum();
    if total > MAX_DIR {
        return Err(format!("{total} bytes, above the limit of {MAX_DIR}"));
    }
    let read = |(name, path, _): (String, PathBuf, u64)| {
        let body = std::fs::read(path).map_err(|e| format!("{name}: {e}"))?;
        Ok((name, File::new(body.into())))
    };
    found.into_iter().map(read).collect()
}

/// Finds each file below the last directory of `above`, the resolved ones
/// from `root` down, whose path from there is `below`: its path, where it
/// is and its size. Left out are names with a leading dot, such as `.env`
/// or the `..data` of a mounted volume, but `.well-known`, and symlinks
/// that leave `root` or lead back into a directory of `above`.
fn walk(
    root: &Path,
    below: &str,
    above: &mut Vec<PathBuf>,
    found: &mut Vec<(String, PathBuf, u64)>,
) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{below}: {e}");
    let dir = above.last().expect("the root");
    for entry in std::fs::read_dir(dir).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let name = entry.file_name();
        let name = name.to_str().ok_or(format!("{name:?} is not UTF-8"))?;
        if name.starts_with('.') && name != ".well-known" {
            continue;
        }
        let name = format!("{below}{name}");
        let at = |e: std::io::Error| format!("{name}: {e}");
        let path = entry.path().canonicalize().map_err(at)?;
        if !path.starts_with(root) || above.contains(&path) {
            continue;
        }
        let meta = path.metadata().map_err(at)?;
        if meta.is_dir() {
            above.push(path);
            walk(root, &format!("{name}/"), above, found)?;
            above.pop();
        } else if meta.is_file() {
            found.push((name, path, meta.len()));
        }
    }
    Ok(())
}

const HTML: &str = "text/html; charset=utf-8";

/// The content type of a file named `path`, by its extension.
fn kind(path: &str) -> Option<&'static str> {
    let (_, extension) = path.rsplit('/').next()?.rsplit_once('.')?;
    Some(match extension {
        "html" => HTML,
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        _ => return None,
    })
}

/// Whether a bundler wrote a hash of the content into the name of `path`,
/// so its content never changes: past the last `-` or `.` before the
/// extension, 8 letters and digits with an upper-case letter and a digit,
/// as Vite and esbuild write, or 16 lower-case hex digits or more. A hash
/// it takes for a word is only revalidated.
fn hashed(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or_default();
    let Some((stem, _)) = name.rsplit_once('.') else {
        return false;
    };
    let Some((_, token)) = stem.rsplit_once(['-', '.']) else {
        return false;
    };
    let has = |of: fn(&u8) -> bool| token.bytes().any(|b| of(&b));
    let all = |of: fn(&u8) -> bool| token.bytes().all(|b| of(&b));
    let short = token.len() == 8 && all(u8::is_ascii_alphanumeric) && has(u8::is_ascii_uppercase);
    let long = token.len() >= 16 && all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (short || long) && has(u8::is_ascii_digit)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Only a name that carries a hash is cached for good; a word or a
    // version there could name other content tomorrow.
    #[test]
    fn a_hashed_name_is_told_from_a_word() {
        for name in [
            "assets/index-B4xRk2Qz.js",
            "chunk-5GQ7XMNA.js",
            "main.0123456789abcdef0123.css",
        ] {
            assert!(hashed(name), "{name}");
        }
        for name in [
            "index.html",
            "assets/my-overlay2.js",
            "my-MyWidget.js",
            "app-20261222.js",
            "photo-IMG_2024.png",
            "B4xRk2Qz.js",
            "jquery-3.7.1.js",
            "a-B4xRk2Qz/logo.svg",
        ] {
            assert!(!hashed(name), "{name}");
        }
    }
}
