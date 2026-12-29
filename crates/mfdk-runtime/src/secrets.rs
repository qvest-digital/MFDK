//! The secrets a function declares, read from files: key `k` of secret
//! `s` from `MFDK_SECRETS/s/k`, at the start and every [`RELOAD`] after.
//! A read that fails keeps the value in use, counts in
//! `mfdk_secret_reload_failures_total` and logs once as it starts failing.

use mfdk_obs::log::{self, events};
use mfdk_obs::metrics::{Counter, Gauge, Registry};
use serde_json::{Map, Value, json};
use std::path::Path;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

/// How often the declared secrets are read again.
pub const RELOAD: Duration = Duration::from_secs(10);

/// The value of a secret's key. It has no `Debug`, `Display` or
/// `Serialize`, so it reaches no log or page; it is zeroed when dropped
/// and compared in constant time for equal lengths.
#[derive(Clone)]
pub struct Secret(Zeroizing<Vec<u8>>);

impl Secret {
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl PartialEq for Secret {
    fn eq(&self, other: &Secret) -> bool {
        self.0.ct_eq(&other.0).into()
    }
}

impl Eq for Secret {}

/// The value of key `key` of the declared secret `name`, as last read:
/// `None` for one not declared or not read yet. Locks and allocates.
pub fn secret(name: &str, key: &str) -> Option<Secret> {
    crate::obs::get()?.secrets.get(name, key)
}

/// Each declared secret's keys, the values last read and their series.
pub struct Secrets(Vec<Declared>);

struct Declared {
    name: String,
    keys: Vec<String>,
    /// When the values were read, in seconds since the Unix epoch, and
    /// the values, one per key.
    read: RwLock<Option<(f64, Vec<Secret>)>>,
    failures: Counter,
    loaded: Gauge,
    /// Whether the last read failed.
    failing: AtomicBool,
}

impl Secrets {
    /// The secrets `descriptor` declares, their series in `r`.
    pub fn new(descriptor: &Value, r: &Registry) -> Secrets {
        let declared = descriptor["secrets"].as_array().into_iter().flatten();
        Secrets(
            declared
                .map(|s| {
                    let name = s["name"].as_str().unwrap_or_default().to_owned();
                    let label = [("secret", name.as_str())];
                    Declared {
                        keys: (s["keys"].as_array().into_iter().flatten())
                            .filter_map(|k| k.as_str().map(str::to_owned))
                            .collect(),
                        read: RwLock::new(None),
                        failures: r.counter("mfdk_secret_reload_failures_total", &label),
                        loaded: r.gauge("mfdk_secret_loaded_timestamp_seconds", &label),
                        failing: AtomicBool::new(false),
                        name,
                    }
                })
                .collect(),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Reads every key of each secret from `dir`. A secret with a key
    /// that cannot be read keeps the values it holds.
    pub fn reload(&self, dir: &Path) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        for d in &self.0 {
            // A Secret volume swaps its `..data` link to a new directory in
            // one step, so every key read under the link's target is of one
            // version.
            let under = dir.join(&d.name);
            let under = std::fs::canonicalize(under.join("..data")).unwrap_or(under);
            let read: Result<Vec<Secret>, (&str, std::io::Error)> = (d.keys.iter())
                .map(|k| std::fs::read(under.join(k)).map_err(|e| (k.as_str(), e)))
                .map(|v| v.map(|v| Secret(Zeroizing::new(v))))
                .collect();
            match read {
                Ok(values) => {
                    *d.read.write().unwrap_or_else(|e| e.into_inner()) = Some((now, values));
                    d.loaded.set(now);
                    d.failing.store(false, Ordering::Relaxed);
                }
                Err((key, e)) => {
                    d.failures.inc();
                    if !d.failing.swap(true, Ordering::Relaxed) {
                        let kind = e.kind().to_string();
                        log::log(
                            events::FUNCTION_SECRET_UNREAD,
                            &format!("key {key} of secret {} fails to read: {kind}", d.name),
                            json!({"secret": d.name, "key": key, "error": kind}),
                        );
                    }
                }
            }
        }
    }

    fn get(&self, name: &str, key: &str) -> Option<Secret> {
        let d = self.0.iter().find(|d| d.name == name)?;
        let at = d.keys.iter().position(|k| k == key)?;
        let read = d.read.read().unwrap_or_else(|e| e.into_inner());
        read.as_ref().map(|(_, values)| values[at].clone())
    }

    /// When each secret's values in use were read, for `/status`.
    pub fn status(&self) -> Value {
        let at = |d: &Declared| {
            let read = d.read.read().unwrap_or_else(|e| e.into_inner());
            read.as_ref().map(|(at, _)| *at)
        };
        let m: Map<String, Value> = (self.0.iter())
            .map(|d| (d.name.clone(), json!({"loadedAt": at(d)})))
            .collect();
        m.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::logged::logged;

    fn secrets(r: &Registry) -> Secrets {
        let d = json!({"secrets": [{"name": "license", "keys": ["key", "id"]}]});
        Secrets::new(&d, r)
    }

    fn write(dir: &Path, key: &str, value: &str) {
        std::fs::create_dir_all(dir.join("license")).unwrap();
        std::fs::write(dir.join("license").join(key), value).unwrap();
    }

    // A rotated file is read at the next reload; a reload that fails
    // keeps the value in use, counts, and leaves its time alone.
    #[test]
    fn a_reload_takes_a_rotated_value_and_a_failed_one_keeps_it() {
        if let Some(log) =
            logged("secrets::tests::a_reload_takes_a_rotated_value_and_a_failed_one_keeps_it")
        {
            let unread = ["key", "id"].map(|key| {
                let msg = format!("key {key} of secret license fails to read: entity not found");
                json!({"msg": msg, "secret": "license", "key": key, "error": "entity not found"})
            });
            assert_eq!(log.of("function.secret_unread"), unread);
            return;
        }
        let r = Registry::new();
        let s = secrets(&r);
        let dir = tempfile::tempdir().unwrap();
        assert!(s.get("license", "key").is_none());
        s.reload(dir.path());
        assert!(s.get("license", "key").is_none());
        assert_eq!(s.status(), json!({"license": {"loadedAt": null}}));
        write(dir.path(), "key", "one");
        write(dir.path(), "id", "7");
        s.reload(dir.path());
        assert_eq!(s.get("license", "key").unwrap().expose(), b"one");
        write(dir.path(), "key", "two");
        s.reload(dir.path());
        assert_eq!(s.get("license", "key").unwrap().expose(), b"two");
        let loaded = s.status();
        std::fs::remove_file(dir.path().join("license/id")).unwrap();
        s.reload(dir.path());
        assert_eq!(s.get("license", "key").unwrap().expose(), b"two");
        assert_eq!(s.status(), loaded);
        let at = loaded["license"]["loadedAt"].as_f64().unwrap();
        let text = r.render();
        assert!(text.contains("mfdk_secret_reload_failures_total{secret=\"license\"} 2\n"));
        let gauge = format!("mfdk_secret_loaded_timestamp_seconds{{secret=\"license\"}} {at}");
        assert!(text.contains(&gauge), "{text}");
        assert!(!text.contains("two"));
        assert!(s.get("license", "other").is_none());
        assert!(s.get("other", "key").is_none());
        assert!(s.0[0].failing.load(Ordering::Relaxed));
        write(dir.path(), "id", "7");
        s.reload(dir.path());
        assert!(!s.0[0].failing.load(Ordering::Relaxed));
    }

    // In a Secret volume each key links through `..data`, which the
    // kubelet swaps to a new directory in one step. Every key is read
    // under the directory `..data` names, so the keys are of one version
    // even when a swap falls between two reads.
    #[test]
    fn the_keys_of_a_secret_volume_are_read_under_one_version() {
        let r = Registry::new();
        let s = secrets(&r);
        let dir = tempfile::tempdir().unwrap();
        let license = dir.path().join("license");
        std::fs::create_dir_all(license.join("..v1")).unwrap();
        for key in ["key", "id"] {
            std::fs::write(license.join("..v1").join(key), "v1").unwrap();
            // What a key's own link would show after a swap.
            std::fs::write(license.join(key), "v2").unwrap();
        }
        std::os::unix::fs::symlink("..v1", license.join("..data")).unwrap();
        s.reload(dir.path());
        assert_eq!(s.get("license", "key").unwrap().expose(), b"v1");
        assert_eq!(s.get("license", "id").unwrap().expose(), b"v1");
    }

    #[test]
    fn secrets_compare_by_their_bytes() {
        let a = Secret(Zeroizing::new(b"one".to_vec()));
        assert!(a == Secret(Zeroizing::new(b"one".to_vec())));
        assert!(a != Secret(Zeroizing::new(b"two".to_vec())));
        assert!(a != Secret(Zeroizing::new(b"on".to_vec())));
    }
}
