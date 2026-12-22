//! The OpenID Connect issuer over HTTPS: its discovery document, fetched
//! once, and its keys, fetched on first use and again for a token signed
//! by a key not held; and the bearer [`Authenticator`] they make.
//!
//! ```text
//! bearer token -> verify with the keys held
//!   unknown key -> fetch the keys, unless fetched within REFETCH, or
//!                  wait for the fetch under way
//!               -> verify again; a failed fetch, or one without a usable
//!                  key, keeps the keys held
//! ```

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode, Uri, header};
use hyper_util::rt::TokioIo;
use mfdk_replica::entry::Principal;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::oidc::{self, Invalid, Keys, Settings};
use crate::series::Auth;
use crate::{Answer, Authenticator, HeaderMap};

/// The least time between two fetches of the keys.
pub const REFETCH: Duration = Duration::from_secs(10);

/// How long one exchange with the issuer may take.
pub const TIMEOUT: Duration = Duration::from_secs(5);

/// The largest document taken from the issuer.
const MAX_DOCUMENT: usize = 1 << 20;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// The issuer a function's tokens come from.
pub struct Issuer {
    settings: Settings,
    tls: TlsConnector,
    metadata: Mutex<Option<Value>>,
    keys: Mutex<Keys>,
    /// When the keys were last fetched; held across a fetch.
    fetched: tokio::sync::Mutex<Option<Instant>>,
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
            metadata: Mutex::default(),
            keys: Mutex::default(),
            fetched: tokio::sync::Mutex::default(),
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

    /// The issuer's discovery document, fetched once it names this
    /// issuer.
    pub async fn metadata(&self) -> Result<Value, String> {
        if let Some(m) = self.metadata.lock().unwrap().clone() {
            return Ok(m);
        }
        let issuer = self.settings.issuer.trim_end_matches('/');
        let url = format!("{issuer}/.well-known/openid-configuration");
        let (status, m) = self.call(Method::GET, &url, None).await?;
        if !status.is_success() || m["issuer"] != self.settings.issuer.as_str() {
            return Err(format!("{url}: {status}, issuer {}", m["issuer"]));
        }
        *self.metadata.lock().unwrap() = Some(m.clone());
        Ok(m)
    }

    /// Fetches the keys, unless they were fetched within [`REFETCH`]; a
    /// call that finds a fetch under way returns once it ends.
    async fn refresh(&self) -> Result<(), String> {
        let mut fetched = self.fetched.lock().await;
        if fetched.is_some_and(|t| t.elapsed() < REFETCH) {
            return Ok(());
        }
        *fetched = Some(Instant::now());
        let read = self.fetch_keys().await;
        match read {
            Ok(()) => self.series.refreshed.inc(),
            Err(_) => self.series.refresh_failed.inc(),
        }
        read
    }

    async fn fetch_keys(&self) -> Result<(), String> {
        let m = self.metadata().await?;
        let url = m["jwks_uri"].as_str().ok_or("no jwks_uri")?;
        let (status, jwks) = self.call(Method::GET, url, None).await?;
        if !status.is_success() {
            return Err(format!("{url}: {status}"));
        }
        let keys = Keys::parse(&jwks);
        if keys.is_empty() {
            return Err(format!("{url}: no usable key"));
        }
        *self.keys.lock().unwrap() = keys;
        Ok(())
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

    /// `check` with the keys held and the time now, again with the keys
    /// fetched if it names a key not held.
    async fn checked<T>(
        &self,
        check: impl Fn(&Keys, u64) -> Result<T, Invalid>,
    ) -> Result<T, Invalid> {
        let check = || check(&self.keys.lock().unwrap(), now());
        match check() {
            Err(Invalid::UnknownKey) => {
                if let Err(e) = self.refresh().await {
                    mfdk_obs::log::log(
                        mfdk_obs::log::events::AUTH_ISSUER_FAILED,
                        "the issuer's keys could not be fetched; the keys held stay",
                        serde_json::json!({ "error": e }),
                    );
                }
                check()
            }
            r => r,
        }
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
