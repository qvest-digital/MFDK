//! Who may use the command API, from the environment.
//!
//! ```text
//! MFDK_AUTH_MODE  unset  every request refused
//!                 off    every request the admin's
//!                 token  a bearer equal to MFDK_API_TOKEN or
//!                        MFDK_API_TOKEN_PREVIOUS: the operator
//!                 oidc   bearer tokens of MFDK_OIDC_ISSUER; with
//!                        MFDK_PUBLIC_ORIGIN, browser sign-in as well;
//!                        with MFDK_API_TOKEN, that token as in token
//! ```

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use mfdk_api::issuer::Issuer;
use mfdk_api::oidc::Settings;
use mfdk_api::series::Auth;
use mfdk_api::signin::{Keyring, Session, SignIn};
use mfdk_api::token::{Beside, StaticToken};
use mfdk_api::{Authenticate, HeaderMap, Off};
use mfdk_obs::log::{self, events};
use serde_json::{Value, json};

/// How often the session keys are read again.
pub const RELOAD: Duration = Duration::from_secs(10);

/// The authenticator `var`, the environment, names, reporting to `series`.
pub fn authenticator(
    var: impl Fn(&str) -> Option<String>,
    series: &Auth,
) -> Result<Authenticate, String> {
    let var = |n: &str| var(n).filter(|v| !v.is_empty());
    let need = |n: &str| var(n).ok_or_else(|| format!("{n} is not set"));
    match var("MFDK_AUTH_MODE").as_deref() {
        None => Ok(Arc::new(|_: &HeaderMap| None)),
        Some("off") => {
            log::log(
                events::AUTH_OFF,
                "sign-in is off: every request is the admin's",
                Value::Null,
            );
            Ok(Arc::new(Off))
        }
        Some("token") => {
            let current = need("MFDK_API_TOKEN")?;
            let previous = var("MFDK_API_TOKEN_PREVIOUS").unwrap_or_default();
            Ok(Arc::new(
                StaticToken::new([&*current, &*previous]).reporting(series.clone()),
            ))
        }
        Some("oidc") => {
            let oidc = oidc(&var, series)?;
            let Some(current) = var("MFDK_API_TOKEN") else {
                return Ok(oidc);
            };
            let previous = var("MFDK_API_TOKEN_PREVIOUS").unwrap_or_default();
            let token = StaticToken::new([&*current, &*previous]).reporting(series.clone());
            Ok(Arc::new(Beside(token, oidc)))
        }
        Some(m) => Err(format!("MFDK_AUTH_MODE {m}: not oidc, token or off")),
    }
}

fn oidc(var: &dyn Fn(&str) -> Option<String>, series: &Auth) -> Result<Authenticate, String> {
    let need = |n: &str| var(n).ok_or_else(|| format!("{n} is not set"));
    let list = |n: &str| {
        let v = var(n).unwrap_or_default();
        v.split(',')
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let role_map: BTreeMap<String, String> = match var("MFDK_OIDC_ROLE_MAP") {
        Some(m) => serde_json::from_str(&m).map_err(|e| format!("MFDK_OIDC_ROLE_MAP: {e}"))?,
        None => BTreeMap::new(),
    };
    let settings = Settings {
        issuer: need("MFDK_OIDC_ISSUER")?,
        client_id: need("MFDK_OIDC_CLIENT_ID")?,
        allowed_clients: list("MFDK_OIDC_ALLOWED_CLIENTS"),
        aggregator_audience: var("MFDK_OIDC_AGGREGATOR_AUDIENCE"),
        audience: var("MFDK_OIDC_AUDIENCE"),
        role_claim: var("MFDK_OIDC_ROLE_CLAIM").unwrap_or_else(|| "roles".into()),
        role_map,
        default_role: var("MFDK_OIDC_DEFAULT_ROLE").filter(|r| r != "none"),
    };
    let trust = match var("MFDK_OIDC_TRUST") {
        Some(path) => std::fs::read(&path).map_err(|e| format!("MFDK_OIDC_TRUST {path}: {e}"))?,
        None => Vec::new(),
    };
    let issuer = Issuer::new(settings, &trust)?.reporting(series.clone());
    let Some(origin) = var("MFDK_PUBLIC_ORIGIN") else {
        return Ok(Arc::new(issuer));
    };
    let dir = need("MFDK_SESSION_KEYS")?;
    let session = Session {
        origin,
        secret: need("MFDK_OIDC_CLIENT_SECRET")?,
        scopes: var("MFDK_OIDC_SCOPES").unwrap_or_else(|| "openid".into()),
        context: format!(
            "{}/{}",
            var("MFDK_NAMESPACE").unwrap_or_default(),
            var("MFDK_STATEFULSET").unwrap_or_default()
        ),
    };
    let signin = Arc::new(SignIn::new(issuer, session, keyring(&dir)?));
    let reload = signin.clone();
    std::thread::Builder::new()
        .name("session-keys".into())
        .spawn(move || {
            loop {
                std::thread::sleep(RELOAD);
                if let Some(keys) = read_again(&dir) {
                    reload.set_keys(keys);
                }
            }
        })
        .map_err(|e| format!("session key thread: {e}"))?;
    Ok(signin)
}

/// The keyring of `dir`, or a log line that it could not be read.
fn read_again(dir: &str) -> Option<Keyring> {
    let failed = |e: &String| {
        log::log(
            events::AUTH_SESSION_KEYS_FAILED,
            "the session keys could not be read; the keys held stay",
            json!({ "error": e }),
        )
    };
    keyring(dir).inspect_err(failed).ok()
}

/// The keyring of directory `dir`: each file a key, named by its file
/// name; hidden entries are left out.
pub fn keyring(dir: &str) -> Result<Keyring, String> {
    let mut keys = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| format!("{dir}: {e}"))? {
        let path = entry.map_err(|e| format!("{dir}: {e}"))?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with('.') || !path.is_file() {
            continue;
        }
        let key = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        keys.push((name.into_owned(), key));
    }
    if keys.is_empty() {
        return Err(format!("{dir}: no session key"));
    }
    Keyring::new(keys)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::logged::logged;
    use mfdk_api::{Method, header};

    fn authenticator(var: impl Fn(&str) -> Option<String>) -> Result<Authenticate, String> {
        super::authenticator(var, &Auth::default())
    }

    // The static token of either mode reports its checks.
    #[test]
    fn the_static_token_reports_its_checks() {
        let token = [
            ("MFDK_AUTH_MODE", "token"),
            ("MFDK_API_TOKEN", "t1"),
            ("MFDK_OIDC_ISSUER", "https://issuer.test"),
            ("MFDK_OIDC_CLIENT_ID", "fn"),
        ];
        let mut oidc = token;
        oidc[0].1 = "oidc";
        for mode in [token, oidc] {
            let r = mfdk_obs::metrics::Registry::new();
            let a = super::authenticator(env(&mode), &Auth::register(&r)).unwrap();
            let refused = "mfdk_auth_requests_total{method=\"token\",outcome=\"refused\"}";
            assert!(r.render().contains(&format!("{refused} 0\n")));
            assert!(roles(&a, Some("Bearer t2")).is_none());
            assert!(roles(&a, None).is_none());
            assert!(r.render().contains(&format!("{refused} 1\n")), "{mode:?}");
        }
    }

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        |n| {
            pairs
                .iter()
                .find(|(k, _)| *k == n)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    fn roles(a: &Authenticate, authorization: Option<&str>) -> Option<Vec<String>> {
        let mut h = HeaderMap::new();
        if let Some(v) = authorization {
            h.insert(header::AUTHORIZATION, v.parse().unwrap());
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(a.principal(&Method::POST, &h)).map(|p| p.roles)
    }

    // Without a mode every request is refused; sign-in off makes every
    // request the admin's and says so; a static token makes its bearer
    // the operator, in oidc mode too.
    #[test]
    fn each_mode_admits_its_requests() {
        let none = authenticator(env(&[])).unwrap();
        assert_eq!(roles(&none, None), None);
        let off = authenticator(env(&[("MFDK_AUTH_MODE", "off")])).unwrap();
        assert_eq!(roles(&off, None), Some(vec!["admin".to_owned()]));
        let token = [("MFDK_AUTH_MODE", "token"), ("MFDK_API_TOKEN", "t1")];
        let token = authenticator(env(&token)).unwrap();
        assert_eq!(
            roles(&token, Some("Bearer t1")),
            Some(vec!["operator".to_owned()])
        );
        assert_eq!(roles(&token, Some("Bearer t2")), None);
        assert!(off.off() && !token.off() && !none.off());
        let oidc = [
            ("MFDK_AUTH_MODE", "oidc"),
            ("MFDK_OIDC_ISSUER", "https://issuer.test"),
            ("MFDK_OIDC_CLIENT_ID", "fn"),
            ("MFDK_API_TOKEN", "t1"),
            ("MFDK_API_TOKEN_PREVIOUS", "t0"),
        ];
        let issuer_only = authenticator(env(&oidc[..3])).unwrap();
        assert_eq!(roles(&issuer_only, Some("Bearer t1")), None);
        let oidc = authenticator(env(&oidc)).unwrap();
        for t in ["Bearer t1", "Bearer t0"] {
            assert_eq!(roles(&oidc, Some(t)), Some(vec!["operator".to_owned()]));
        }
    }

    // A mode missing what it needs refuses to start rather than admit
    // nobody, or everybody, silently.
    #[test]
    fn a_mode_without_its_settings_refuses_to_start() {
        let refused = |pairs: &[(&str, &str)]| authenticator(env(pairs)).err().unwrap();
        assert!(refused(&[("MFDK_AUTH_MODE", "on")]).contains("not oidc, token or off"));
        assert!(refused(&[("MFDK_AUTH_MODE", "token")]).contains("MFDK_API_TOKEN"));
        let oidc = ("MFDK_AUTH_MODE", "oidc");
        assert!(refused(&[oidc]).contains("MFDK_OIDC_ISSUER"));
        let issuer = ("MFDK_OIDC_ISSUER", "https://issuer.test");
        let client = ("MFDK_OIDC_CLIENT_ID", "fn");
        assert!(refused(&[oidc, issuer, client, ("MFDK_OIDC_ROLE_MAP", "[")]).contains("ROLE_MAP"));
        assert!(authenticator(env(&[oidc, issuer, client])).is_ok());
        let origin = ("MFDK_PUBLIC_ORIGIN", "https://fn.test");
        assert!(refused(&[oidc, issuer, client, origin]).contains("MFDK_SESSION_KEYS"));
    }

    // A reload that cannot read the session keys says so.
    #[test]
    fn a_reload_without_session_keys_is_logged() {
        if let Some(log) = logged("auth::tests::a_reload_without_session_keys_is_logged") {
            let records = log.of("auth.session_keys_failed");
            let error = records[0]["error"].as_str().unwrap();
            assert!(error.ends_with(": no session key"), "{error}");
            let msg = "the session keys could not be read; the keys held stay";
            assert_eq!(records[0], json!({"msg": msg, "error": error}));
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        assert!(read_again(dir.path().to_str().unwrap()).is_none());
    }

    // The session keys are the files of a mounted Secret; its hidden
    // entries are not keys.
    #[test]
    fn the_session_keys_are_the_visible_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        assert!(keyring(path).err().unwrap().contains("no session key"));
        std::fs::write(dir.path().join(".hidden"), "x").unwrap();
        std::fs::write(dir.path().join("k1"), [7; 32]).unwrap();
        assert!(keyring(path).is_ok());
        std::fs::write(dir.path().join("k2"), [7; 8]).unwrap();
        assert!(
            keyring(path)
                .err()
                .unwrap()
                .contains("shorter than 32 bytes")
        );
    }
}
