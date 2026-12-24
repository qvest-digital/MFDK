//! The OpenID Connect issuer over HTTPS: its keys, fetched on first use,
//! again while they are used and for a token the keys held do not verify;
//! its discovery document, fetched with them the first time and after a
//! failed fetch; and the bearer [`Authenticator`] they make.
//!
//! ```text
//! bearer token -> verify with the keys held, none once the last good
//!                 answer is older than KEEP
//!   unknown key, wrong signature, or no fetch ended within IDLE
//!               -> fetch the keys, or wait for the fetch under way
//!               -> verify again
//!   otherwise, the answer older than REFRESH
//!               -> fetch the keys in the background
//! fetch        -> at most one in REFETCH, to its end even when the
//!                 request that began it is gone
//!   good answer -> its keys replace all keys held
//!   failed, or without a usable key
//!               -> the keys held stay, until KEEP
//! ```

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode, Uri, header};
use hyper_util::rt::TokioIo;
use mfdk_obs::log::{self, Event, events};
use mfdk_replica::entry::Principal;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::OwnedMutexGuard;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::oidc::{self, Invalid, Keys, Settings};
use crate::series::Auth;
use crate::{Answer, Authenticator, HeaderMap};

/// The least time between two fetches of the keys.
pub const REFETCH: Duration = Duration::from_secs(10);

/// The age of the last good answer from which a use of the keys fetches
/// them again.
pub const REFRESH: Duration = Duration::from_secs(5 * 60);

/// The time since the last fetch ended from which a use of the keys waits
/// for the next one: no request had them fetched meanwhile, so a key may
/// have been removed long ago.
pub const IDLE: Duration = Duration::from_secs(10 * 60);

/// How long the keys verify after the last good answer.
pub const KEEP: Duration = Duration::from_secs(3600);

/// How long one exchange with the issuer may take.
pub const TIMEOUT: Duration = Duration::from_secs(5);

/// The largest document taken from the issuer.
const MAX_DOCUMENT: usize = 1 << 20;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// The keys of the last good answer, and how the fetches go since.
#[derive(Default)]
struct Held {
    keys: Keys,
    /// When the last good answer came.
    answered: Option<Instant>,
    /// When the last fetch ended, well or not.
    ended: Option<Instant>,
    /// The event last logged, unless the last fetch went well.
    logged: Option<Event>,
}

impl Held {
    /// Whether the keys still verify.
    fn good(&self) -> bool {
        self.answered.is_some_and(|t| t.elapsed() <= KEEP)
    }

    /// Takes the outcome of a fetch: the event to log and what it says,
    /// if the state changed.
    fn take(&mut self, read: Result<Keys, String>) -> Option<(Event, &'static str, Value)> {
        self.ended = Some(Instant::now());
        let (event, msg, fields) = match read {
            Ok(keys) => {
                self.keys = keys;
                self.answered = Some(Instant::now());
                self.logged.take()?;
                return Some((
                    events::AUTH_ISSUER_RECOVERED,
                    "the issuer's keys are fetched again",
                    Value::Null,
                ));
            }
            Err(e) if self.good() => (
                events::AUTH_ISSUER_FAILED,
                "the issuer's keys could not be fetched; the keys held verify for \
                 an hour after the last good answer",
                json!({ "error": e }),
            ),
            Err(e) => (
                events::AUTH_NO_KEYS,
                "the issuer gave no good answer with its keys yet, or none within \
                 an hour; every token of it is refused",
                json!({ "error": e }),
            ),
        };
        (self.logged.replace(event) != Some(event)).then_some((event, msg, fields))
    }
}

/// The issuer a function's tokens come from; a clone shares its keys.
#[derive(Clone)]
pub struct Issuer {
    settings: Settings,
    tls: TlsConnector,
    metadata: Arc<Mutex<Option<Value>>>,
    held: Arc<Mutex<Held>>,
    /// When a fetch of the keys last began; held across a fetch.
    fetched: Arc<tokio::sync::Mutex<Option<Instant>>>,
    pub(crate) series: Auth,
}

impl Issuer {
    /// The issuer `settings` names, reached over TLS trusting the public
    /// roots and the certificates of the PEM `trust`.
    pub fn new(settings: Settings, trust: &[u8]) -> Result<Issuer, String> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        for c in CertificateDer::pem_slice_iter(trust) {
            roots.add(c.map_err(err)?).map_err(err)?;
        }
        // As the replica's peers: ring builds with a C compiler alone.
        #[allow(deprecated)]
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(err)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Issuer {
            settings,
            tls: TlsConnector::from(Arc::new(config)),
            metadata: Arc::default(),
            held: Arc::default(),
            fetched: Arc::default(),
            series: Auth::default(),
        })
    }

    /// Reports to `series`.
    pub fn reporting(mut self, series: Auth) -> Issuer {
        self.series = series;
        self
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The issuer's discovery document held; without one, it is fetched
    /// with the keys, so no request has it fetched more often than them.
    pub async fn metadata(&self) -> Result<Value, String> {
        let held = || self.metadata.lock().unwrap().clone();
        if held().is_none() {
            self.refresh().await;
        }
        held().ok_or_else(|| "no discovery document of the issuer yet".into())
    }

    /// Fetches the discovery document, held once it names this issuer.
    async fn discover(&self) -> Result<Value, String> {
        let issuer = self.settings.issuer.trim_end_matches('/');
        let url = format!("{issuer}/.well-known/openid-configuration");
        let (status, m) = self.call(Method::GET, &url, None).await?;
        if !status.is_success() || m["issuer"] != self.settings.issuer.as_str() {
            return Err(format!("{url}: {status}, issuer {}", m["issuer"]));
        }
        *self.metadata.lock().unwrap() = Some(m.clone());
        Ok(m)
    }

    /// Fetches the keys, unless a fetch began within [`REFETCH`]; a call
    /// that finds a fetch under way returns once it ends.
    async fn refresh(&self) {
        let fetched = self.fetched.clone().lock_owned().await;
        if due(&fetched) {
            // In a task: a client that hangs up drops this future, and the
            // fetch it began would end without keys, its interval spent.
            let issuer = self.clone();
            let _ = tokio::spawn(async move { issuer.fetch(fetched).await }).await;
        }
    }

    /// As [`Issuer::refresh`], in the background.
    fn refresh_behind(&self) {
        if let Ok(fetched) = self.fetched.clone().try_lock_owned()
            && due(&fetched)
        {
            let issuer = self.clone();
            tokio::spawn(async move { issuer.fetch(fetched).await });
        }
    }

    async fn fetch(&self, mut fetched: OwnedMutexGuard<Option<Instant>>) {
        *fetched = Some(Instant::now());
        let read = self.fetch_keys().await;
        match read {
            Ok(_) => self.series.refreshed.inc(),
            Err(_) => self.series.refresh_failed.inc(),
        }
        let change = self.held.lock().unwrap().take(read);
        if let Some((event, msg, fields)) = change {
            log::log(event, msg, fields);
        }
    }

    async fn fetch_keys(&self) -> Result<Keys, String> {
        // After a failed fetch it is read again: the keys may have moved.
        let failed = self.held.lock().unwrap().logged.is_some();
        let held = self.metadata.lock().unwrap().clone().filter(|_| !failed);
        let m = match held {
            Some(m) => m,
            None => self.discover().await?,
        };
        let url = m["jwks_uri"].as_str().ok_or("no jwks_uri")?;
        let (status, jwks) = self.call(Method::GET, url, None).await?;
        if !status.is_success() {
            return Err(format!("{url}: {status}"));
        }
        let keys = Keys::parse(&jwks);
        if keys.is_empty() {
            return Err(format!("{url}: no usable key"));
        }
        Ok(keys)
    }

    /// The principal of the bearer `token`, now.
    pub async fn verify(&self, token: &str) -> Result<Principal, Invalid> {
        self.checked(|keys, now| oidc::verify(&self.settings, keys, token, now))
            .await
    }

    /// The claims of the ID `token` issued for `nonce`, now.
    pub async fn verify_id(&self, token: &str, nonce: &str) -> Result<Value, Invalid> {
        self.checked(|keys, now| oidc::verify_id(&self.settings, keys, token, nonce, now))
            .await
    }

    /// Whether keys are held that verify, fetched if none are.
    pub(crate) async fn has_keys(&self) -> bool {
        let any = |keys: &Keys, _| (!keys.is_empty()).then_some(()).ok_or(Invalid::UnknownKey);
        self.checked(any).await.is_ok()
    }

    /// `check` with the keys held and the time now, again with the keys
    /// fetched if those held do not verify the token or no fetch ended
    /// within [`IDLE`].
    async fn checked<T>(
        &self,
        check: impl Fn(&Keys, u64) -> Result<T, Invalid>,
    ) -> Result<T, Invalid> {
        let check = || {
            let held = self.held.lock().unwrap();
            if held.good() {
                return check(&held.keys, now());
            }
            check(&Keys::default(), now()).map_err(|e| match e {
                Invalid::UnknownKey => Invalid::NoKeys,
                e => e,
            })
        };
        let r = check();
        let since = |t: Option<Instant>| t.map(|t| t.elapsed());
        let (answered, ended) = {
            let held = self.held.lock().unwrap();
            (since(held.answered), since(held.ended))
        };
        // A key replaced under its id fails the signature.
        let unverified = matches!(
            r,
            Err(Invalid::UnknownKey | Invalid::NoKeys | Invalid::Signature)
        );
        if unverified || ended.is_some_and(|t| t >= IDLE) {
            self.refresh().await;
            return check();
        }
        if answered.is_some_and(|t| t >= REFRESH) {
            self.refresh_behind();
        }
        r
    }

    /// One exchange with the issuer at `url`, an https URL; `form` is sent
    /// URL-encoded. Its status and JSON document.
    pub async fn call(
        &self,
        method: Method,
        url: &str,
        form: Option<String>,
    ) -> Result<(StatusCode, Value), String> {
        let uri: Uri = url.parse().map_err(err)?;
        let (Some("https"), Some(host)) = (uri.scheme_str(), uri.host()) else {
            return Err(format!("{url}: not an https URL"));
        };
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned();
        let port = uri.port_u16().unwrap_or(443);
        let path = uri.path_and_query().map_or("/", |p| p.as_str()).to_owned();
        let authority = uri.authority().map(|a| a.to_string()).unwrap_or_default();
        let exchange = async {
            let tcp = TcpStream::connect((host.as_str(), port))
                .await
                .map_err(err)?;
            let name = ServerName::try_from(host.clone()).map_err(err)?;
            let tls = self.tls.connect(name, tcp).await.map_err(err)?;
            let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
                .await
                .map_err(err)?;
            tokio::spawn(conn);
            let mut req = Request::builder()
                .method(method)
                .uri(path)
                .header(header::HOST, authority)
                .header(header::ACCEPT, "application/json");
            if form.is_some() {
                req = req.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            }
            let req = req
                .body(Full::new(Bytes::from(form.unwrap_or_default())))
                .map_err(err)?;
            let res = send.send_request(req).await.map_err(err)?;
            let status = res.status();
            let body = Limited::new(res.into_body(), MAX_DOCUMENT)
                .collect()
                .await
                .map_err(err)?
                .to_bytes();
            Ok((status, serde_json::from_slice(&body).map_err(err)?))
        };
        let answer = tokio::time::timeout(TIMEOUT, exchange)
            .await
            .unwrap_or_else(|_| Err(format!("{url}: no answer within {TIMEOUT:?}")));
        let up = matches!(&answer, Ok((status, _)) if !status.is_server_error());
        self.series.provider_up.set(f64::from(u8::from(up)));
        answer
    }
}

/// Whether the last fetch, begun at `fetched`, lets another begin.
fn due(fetched: &Option<Instant>) -> bool {
    fetched.is_none_or(|t| t.elapsed() >= REFETCH)
}

/// The time in Unix seconds.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The token of an `Authorization: Bearer` header.
pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// Bearer tokens only.
impl Authenticator for Issuer {
    fn principal<'a>(
        &'a self,
        _: &'a Method,
        headers: &'a HeaderMap,
    ) -> Answer<'a, Option<Principal>> {
        Box::pin(async move {
            let p = self.verify(bearer(headers)?).await.ok();
            self.series.bearer.count(p.is_some());
            p
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each change between good, failing and refusing is logged once, and
    // a first good answer is no change.
    #[tokio::test(start_paused = true)]
    async fn a_change_of_state_is_logged_once() {
        let mut held = Held::default();
        let mut take = |ok: bool| {
            let read = ok.then(Keys::default).ok_or_else(|| "down".to_owned());
            held.take(read).map(|(event, ..)| event.id)
        };
        assert_eq!((take(true), take(true)), (None, None));
        assert_eq!(
            (take(false), take(false)),
            (Some("auth.issuer_failed"), None)
        );
        tokio::time::advance(KEEP).await;
        assert_eq!(take(false), None, "the keys verify for all of KEEP");
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!((take(false), take(false)), (Some("auth.no_keys"), None));
        assert_eq!(
            (take(true), take(true)),
            (Some("auth.issuer_recovered"), None)
        );
        assert_eq!(take(false), Some("auth.issuer_failed"));
        assert_eq!(
            Held::default().take(Err("down".into())).map(|c| c.0.id),
            Some("auth.no_keys"),
            "never answered"
        );
    }
}
