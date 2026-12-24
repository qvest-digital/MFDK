//! A local OpenID Connect issuer over TLS: discovery, its keys, the
//! authorization endpoint of a user already signed in there, and the
//! token endpoint.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response, header};
use hyper_util::rt::TokioIo;
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

/// The client id and secret the issuer knows.
pub const CLIENT: &str = "mfdk";
pub const SECRET: &str = "client-secret";

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// What a code was issued for.
struct Grant {
    nonce: String,
    challenge: String,
    redirect: String,
}

#[derive(Default)]
struct State {
    url: String,
    /// The signing keys by kid, the newest last; the published ones are
    /// in the JWKS.
    keys: Mutex<Vec<(String, EcdsaKeyPair, bool)>>,
    fetches: AtomicUsize,
    /// The requests for the discovery document.
    docs: AtomicUsize,
    down: AtomicBool,
    /// The keys answer without a key.
    empty: AtomicBool,
    /// The keys moved from `/jwks` to `/moved`.
    moved: AtomicBool,
    /// How long the keys take to answer, ms.
    delay: AtomicU64,
    codes: Mutex<BTreeMap<String, Grant>>,
    refresh: Mutex<BTreeMap<String, u64>>,
    issued: AtomicUsize,
    /// The roles of the user signed in at the issuer.
    roles: Mutex<Vec<String>>,
    /// Seconds from issue to a token's exp.
    lifetime: AtomicI64,
}

/// Lets `d` pass on the clock the issuer client reads. The clock runs
/// while requests are under way: a paused one would skip to their timeout.
pub async fn pass(d: Duration) {
    tokio::time::pause();
    tokio::time::advance(d).await;
    tokio::time::resume();
}

pub struct TestIssuer {
    pub url: String,
    /// The PEM of the CA the issuer's certificate chains to.
    pub trust: Vec<u8>,
    state: Arc<State>,
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Decodes `%XX` and `+` of a form or query value.
pub fn unescape(s: &str) -> String {
    let mut out = Vec::new();
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        match b {
            b'+' => out.push(b' '),
            b'%' => {
                let hex: String = bytes.by_ref().take(2).map(char::from).collect();
                out.push(u8::from_str_radix(&hex, 16).unwrap());
            }
            b => out.push(b),
        }
    }
    String::from_utf8(out).unwrap()
}

/// The pairs of a query or form.
pub fn pairs(s: &str) -> BTreeMap<String, String> {
    s.split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (unescape(k), unescape(v)))
        .collect()
}

impl State {
    fn sign(&self, kid: &str, claims: &Value) -> String {
        let keys = self.keys.lock().unwrap();
        let (_, pair, _) = keys.iter().rev().find(|(k, _, _)| k == kid).unwrap();
        let header = json!({"alg": "ES256", "typ": "JWT", "kid": kid});
        let input = format!(
            "{}.{}",
            b64(header.to_string().as_bytes()),
            b64(claims.to_string().as_bytes())
        );
        let sig = pair.sign(&SystemRandom::new(), input.as_bytes()).unwrap();
        format!("{input}.{}", b64(sig.as_ref()))
    }

    fn newest(&self) -> String {
        let keys = self.keys.lock().unwrap();
        keys.iter().rev().find(|k| k.2).unwrap().0.clone()
    }

    fn claims(&self, typ: &str) -> Value {
        json!({
            "iss": self.url, "sub": "u1", "name": "User One", "azp": CLIENT,
            "exp": now().saturating_add_signed(self.lifetime.load(Ordering::Relaxed)), "typ": typ, "roles": *self.roles.lock().unwrap(),
        })
    }

    fn tokens(&self, nonce: Option<&str>) -> Value {
        let n = self.issued.fetch_add(1, Ordering::Relaxed);
        let refresh = format!("r{n}");
        self.refresh.lock().unwrap().insert(refresh.clone(), now());
        let kid = self.newest();
        let mut id = self.claims("ID");
        id["aud"] = json!(CLIENT);
        if let Some(nonce) = nonce {
            id["nonce"] = json!(nonce);
        }
        json!({
            "access_token": self.sign(&kid, &self.claims("Bearer")),
            "id_token": self.sign(&kid, &id),
            "refresh_token": refresh,
            "token_type": "Bearer",
            "expires_in": self.lifetime.load(Ordering::Relaxed).max(0),
            "refresh_expires_in": 1800,
        })
    }

    /// Where the authorization endpoint sends the signed-in user for
    /// `query`.
    fn authorize(&self, query: &BTreeMap<String, String>) -> Option<String> {
        let ok = query.get("response_type").map(String::as_str) == Some("code")
            && query.get("client_id").map(String::as_str) == Some(CLIENT)
            && query.get("code_challenge_method").map(String::as_str) == Some("S256");
        if !ok {
            return None;
        }
        let code = format!("c{}", self.issued.fetch_add(1, Ordering::Relaxed));
        let grant = Grant {
            nonce: query.get("nonce")?.clone(),
            challenge: query.get("code_challenge")?.clone(),
            redirect: query.get("redirect_uri")?.clone(),
        };
        let location = format!(
            "{}?code={code}&state={}",
            grant.redirect,
            query.get("state")?
        );
        self.codes.lock().unwrap().insert(code, grant);
        Some(location)
    }

    async fn answer(&self, req: Request<Incoming>) -> Response<Full<Bytes>> {
        let json = |status: u16, v: Value| {
            Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(v.to_string())))
                .unwrap()
        };
        let query = pairs(req.uri().query().unwrap_or_default());
        let jwks = match self.moved.load(Ordering::Relaxed) {
            true => "/moved",
            false => "/jwks",
        };
        match req.uri().path() {
            "/.well-known/openid-configuration" => {
                self.docs.fetch_add(1, Ordering::Relaxed);
                if self.down.load(Ordering::Relaxed) {
                    return json(503, json!({}));
                }
                json(
                    200,
                    json!({
                        "issuer": self.url,
                        "jwks_uri": format!("{}{jwks}", self.url),
                        "authorization_endpoint": format!("{}/authorize", self.url),
                        "token_endpoint": format!("{}/token", self.url),
                        "end_session_endpoint": format!("{}/logout", self.url),
                    }),
                )
            }
            path if path == jwks => {
                self.fetches.fetch_add(1, Ordering::Relaxed);
                let delay = self.delay.load(Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(delay)).await;
                if self.down.load(Ordering::Relaxed) {
                    return json(503, json!({}));
                }
                if self.empty.load(Ordering::Relaxed) {
                    return json(200, json!({"keys": []}));
                }
                let keys = self.keys.lock().unwrap();
                let jwks: Vec<Value> = keys
                    .iter()
                    .filter(|k| k.2)
                    .map(|(kid, pair, _)| {
                        let p = pair.public_key().as_ref();
                        json!({"kty": "EC", "crv": "P-256", "kid": kid, "use": "sig",
                               "x": b64(&p[1..33]), "y": b64(&p[33..])})
                    })
                    .collect();
                json(200, json!({ "keys": jwks }))
            }
            "/authorize" => match self.authorize(&query) {
                Some(location) => Response::builder()
                    .status(302)
                    .header(header::LOCATION, location)
                    .body(Full::default())
                    .unwrap(),
                None => json(400, json!({"error": "invalid_request"})),
            },
            "/token" if self.down.load(Ordering::Relaxed) => json(503, json!({})),
            "/token" => {
                let body = req.into_body().collect().await.unwrap().to_bytes();
                let form = pairs(std::str::from_utf8(&body).unwrap());
                let field = |k: &str| form.get(k).map(String::as_str).unwrap_or_default();
                if field("client_id") != CLIENT || field("client_secret") != SECRET {
                    return json(401, json!({"error": "invalid_client"}));
                }
                match field("grant_type") {
                    "authorization_code" => {
                        let Some(g) = self.codes.lock().unwrap().remove(field("code")) else {
                            return json(400, json!({"error": "invalid_grant"}));
                        };
                        let digest = ring::digest::digest(
                            &ring::digest::SHA256,
                            field("code_verifier").as_bytes(),
                        );
                        if b64(digest.as_ref()) != g.challenge
                            || field("redirect_uri") != g.redirect
                        {
                            return json(400, json!({"error": "invalid_grant"}));
                        }
                        json(200, self.tokens(Some(&g.nonce)))
                    }
                    "refresh_token" => {
                        if self
                            .refresh
                            .lock()
                            .unwrap()
                            .remove(field("refresh_token"))
                            .is_none()
                        {
                            return json(400, json!({"error": "invalid_grant"}));
                        }
                        json(200, self.tokens(None))
                    }
                    _ => json(400, json!({"error": "unsupported_grant_type"})),
                }
            }
            _ => json(404, json!({})),
        }
    }
}

impl TestIssuer {
    /// An issuer on a loopback port with one published key, `k1`, whose
    /// signed-in user holds `fn-operator`.
    pub async fn start() -> TestIssuer {
        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
        let key = KeyPair::generate().unwrap();
        let leaf = CertificateParams::new(vec!["127.0.0.1".to_string()])
            .unwrap()
            .signed_by(&key, &ca)
            .unwrap();
        let der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
        #[allow(deprecated)]
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![leaf.der().clone()], der)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let state = Arc::new(State {
            url: url.clone(),
            roles: Mutex::new(vec!["fn-operator".into()]),
            lifetime: AtomicI64::new(300),
            ..State::default()
        });
        let issuer = TestIssuer {
            url,
            trust: ca.pem().into_bytes(),
            state: state.clone(),
        };
        issuer.rotate("k1");
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let (acceptor, state) = (acceptor.clone(), state.clone());
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let service = hyper::service::service_fn(move |req| {
                        let state = state.clone();
                        async move { Ok::<_, Infallible>(state.answer(req).await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(tls), service)
                        .await;
                });
            }
        });
        issuer
    }

    fn add(&self, kid: &str, published: bool) {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let mut keys = self.state.keys.lock().unwrap();
        keys.push((kid.to_owned(), pair, published));
    }

    /// Publishes a new key `kid`, which signs from now on.
    pub fn rotate(&self, kid: &str) {
        self.add(kid, true);
    }

    /// A key `kid` that signs but is not published.
    pub fn unpublished(&self, kid: &str) {
        self.add(kid, false);
    }

    /// Takes key `kid` out of the published ones; it still signs.
    pub fn remove(&self, kid: &str) {
        let mut keys = self.state.keys.lock().unwrap();
        (keys.iter_mut().filter(|k| k.0 == kid)).for_each(|k| k.2 = false);
    }

    /// An access token of the signed-in user, signed with `kid`.
    pub fn token(&self, kid: &str) -> String {
        self.state.sign(kid, &self.state.claims("Bearer"))
    }

    /// `claims` signed with `kid`.
    pub fn sign(&self, kid: &str, claims: &Value) -> String {
        self.state.sign(kid, claims)
    }

    /// The fetches of the keys so far.
    pub fn fetches(&self) -> usize {
        self.state.fetches.load(Ordering::Relaxed)
    }

    /// The requests for the discovery document so far.
    pub fn docs(&self) -> usize {
        self.state.docs.load(Ordering::Relaxed)
    }

    /// From now on, the discovery document, the keys and the token endpoint
    /// answer 503.
    pub fn down(&self) {
        self.state.down.store(true, Ordering::Relaxed);
    }

    /// From now on, the keys answer 200 with no key.
    pub fn empty(&self) {
        self.state.empty.store(true, Ordering::Relaxed);
    }

    /// Ends [`TestIssuer::down`] and [`TestIssuer::empty`].
    pub fn up(&self) {
        self.state.down.store(false, Ordering::Relaxed);
        self.state.empty.store(false, Ordering::Relaxed);
    }

    /// From now on, the discovery document names another URL of the keys,
    /// and the one before answers 404.
    pub fn move_keys(&self) {
        self.state.moved.store(true, Ordering::Relaxed);
    }

    /// From now on, the keys answer after `delay`.
    pub fn slow(&self, delay: Duration) {
        self.state
            .delay
            .store(delay.as_millis() as u64, Ordering::Relaxed);
    }

    /// Where the authorization endpoint at `url` sends the signed-in user.
    pub fn authorize(&self, url: &str) -> String {
        let (_, query) = url.split_once('?').unwrap();
        self.state.authorize(&pairs(query)).unwrap()
    }

    /// Seconds from issue to the exp of the tokens issued from now on.
    pub fn set_lifetime(&self, seconds: i64) {
        self.state.lifetime.store(seconds, Ordering::Relaxed);
    }

    /// The roles of the user signed in at the issuer, from now on.
    pub fn set_roles(&self, roles: &[&str]) {
        *self.state.roles.lock().unwrap() = roles.iter().map(|r| (*r).to_owned()).collect();
    }

    /// Settings for this issuer as client [`CLIENT`], mapping `fn-<role>`.
    pub fn settings(&self) -> mfdk_api::oidc::Settings {
        mfdk_api::oidc::Settings {
            issuer: self.url.clone(),
            client_id: CLIENT.into(),
            role_claim: "roles".into(),
            role_map: ["viewer", "operator", "admin"]
                .map(|r| (format!("fn-{r}"), r.to_owned()))
                .into(),
            ..Default::default()
        }
    }
}
