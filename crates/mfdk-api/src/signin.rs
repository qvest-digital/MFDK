//! Browser sign-in, the function being its own backend: the browser
//! holds sealed cookies and no token, and every replica holding the
//! session keys serves each step.
//!
//! ```text
//! GET /auth/login?return=/p   login cookie: state, nonce, PKCE verifier, return
//!                             -> 302 the issuer's authorization endpoint
//! GET /auth/callback          state equal, code exchanged with the verifier,
//!                             ID token for the nonce, role of the access token
//!                             -> session cookie, 302 the return path
//! GET /auth/session           {sub, name, role, ends, renewBy}; past renewBy
//!                             the refresh token renews the session and role
//! POST /auth/logout           own origin only; session revoked on this
//!                             replica, cookie cleared
//!                             -> 302 the issuer's end-session endpoint
//! ```
//!
//! A request takes a session until its `renewBy`; a state change, and
//! the upgrade to a view stream, which carries commands and shows the
//! state, need the function's own origin. A bearer token, valid or not,
//! leaves the cookies unread.

use std::collections::BTreeMap;
use std::sync::Mutex;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::{Method, Response, Uri, header};
use mfdk_replica::entry::Principal;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};

use crate::issuer::{Issuer, bearer, now};
use crate::oidc::Invalid;
use crate::{Answer, Authenticator, HeaderMap, Problem, lock, not_allowed, problem};

pub const LOGIN_COOKIE: &str = "__Host-mfdk_login";
pub const SESSION_COOKIE: &str = "__Host-mfdk_session";

/// Seconds a sign-in at the issuer may take.
pub const LOGIN_TTL: u64 = 600;

/// Seconds a session lasts that cannot be renewed.
pub const SESSION_TTL: u64 = 8 * 3600;

/// Seconds a renewable session lasts when the issuer names no end.
pub const RENEW_TTL: u64 = 12 * 3600;

/// Seconds a session lasts at most from its sign-in.
pub const MAX_SESSION: u64 = 7 * 24 * 3600;

/// Seconds past its `renewBy` a session holds while the issuer cannot be
/// reached to renew it.
pub const RENEW_GRACE: u64 = 15 * 60;

/// How long before its ID token expires a session reports `renewBy`, so
/// a browser whose clock runs behind still renews in time, seconds.
pub const RENEW_LEEWAY: u64 = 60;

/// The largest session cookie; a larger one drops its refresh token and
/// cannot be renewed.
pub const MAX_COOKIE: usize = 3800;

/// The longest return path sign-in takes: its login cookie, which
/// carries it sealed, stays below the 4096 bytes a browser keeps.
pub const MAX_RETURN: usize = 2048;

/// The sessions signed out on a replica that it remembers.
pub const MAX_REVOKED: usize = 65_536;

/// What sign-in needs beside the issuer.
#[derive(Clone, Debug, Default)]
pub struct Session {
    /// The function's public origin, `https://<host>`.
    pub origin: String,
    /// The client secret.
    pub secret: String,
    /// The scopes asked for, separated by spaces.
    pub scopes: String,
    /// What cookies are sealed for: `<namespace>/<release>`.
    pub context: String,
}

/// The keys cookies are sealed with, by kid: the greatest kid seals, and
/// every key opens.
#[derive(Default)]
pub struct Keyring(BTreeMap<String, LessSafeKey>);

impl Keyring {
    /// A keyring of `keys`, each kid of ASCII letters, digits, `-` and `_`,
    /// each key at least 32 bytes.
    pub fn new(keys: impl IntoIterator<Item = (String, Vec<u8>)>) -> Result<Keyring, String> {
        let mut ring = BTreeMap::new();
        for (kid, key) in keys {
            let named = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
            if kid.is_empty() || !kid.bytes().all(named) {
                return Err(format!("session key {kid:?}: not a kid"));
            }
            if key.len() < 32 {
                return Err(format!("session key {kid}: shorter than 32 bytes"));
            }
            let aead = UnboundKey::new(&AES_256_GCM, digest(&SHA256, &key).as_ref())
                .map_err(|_| format!("session key {kid}: refused"))?;
            ring.insert(kid, LessSafeKey::new(aead));
        }
        Ok(Keyring(ring))
    }

    /// Seals with the greatest kid, its digit runs compared as numbers,
    /// so `k10` follows `k9`.
    fn seal(&self, aad: &str, value: &Value) -> Option<String> {
        let (kid, key) = self.0.iter().max_by_key(|(kid, _)| ordinal(kid))?;
        let mut nonce = [0; NONCE_LEN];
        SystemRandom::new().fill(&mut nonce).ok()?;
        let mut data = value.to_string().into_bytes();
        let n = Nonce::assume_unique_for_key(nonce);
        key.seal_in_place_append_tag(n, Aad::from(aad), &mut data)
            .ok()?;
        let mut sealed = nonce.to_vec();
        sealed.extend(data);
        Some(format!("{kid}.{}", URL_SAFE_NO_PAD.encode(sealed)))
    }

    fn open(&self, aad: &str, cookie: &str) -> Option<Value> {
        let (kid, sealed) = cookie.split_once('.')?;
        let key = self.0.get(kid)?;
        let mut nonce = URL_SAFE_NO_PAD.decode(sealed).ok()?;
        if nonce.len() < NONCE_LEN {
            return None;
        }
        let mut data = nonce.split_off(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(&nonce).ok()?;
        let plain = key.open_in_place(nonce, Aad::from(aad), &mut data).ok()?;
        serde_json::from_slice(plain).ok()
    }
}

/// `kid` as runs of text and of digits, a digit run ordered by its value.
fn ordinal(kid: &str) -> Vec<(bool, usize, &str)> {
    let mut runs = Vec::new();
    let mut rest = kid;
    while let Some(c) = rest.chars().next() {
        let digits = c.is_ascii_digit();
        let end = rest
            .find(|c: char| c.is_ascii_digit() != digits)
            .unwrap_or(rest.len());
        let (run, tail) = rest.split_at(end);
        let run = if digits {
            run.trim_start_matches('0')
        } else {
            run
        };
        runs.push((digits, if digits { run.len() } else { 0 }, run));
        rest = tail;
    }
    runs
}

/// Whether `path`, decoded, is a path on this origin: one leading `/`
/// and only characters a browser keeps as they stand. A browser drops a
/// tab or a line break while it parses a URL, so `/\t/host` would reach
/// `//host`. A path longer than [`MAX_RETURN`] is none, since a browser
/// would drop the login cookie that carries it.
fn own_path(path: &str) -> bool {
    let kept = |b: u8| b.is_ascii_alphanumeric() || b"._~!$&'()*+,;=:@/%?#-".contains(&b);
    path.len() <= MAX_RETURN
        && path.starts_with('/')
        && !path.starts_with("//")
        && path.bytes().all(kept)
}

fn random() -> Option<String> {
    let mut bytes = [0; 32];
    SystemRandom::new().fill(&mut bytes).ok()?;
    Some(URL_SAFE_NO_PAD.encode(bytes))
}

/// Whether `a` and `b` are equal, in a time that depends on their length
/// only.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

/// `s` with every byte but the unreserved ones percent-encoded.
fn escape(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// `s` percent-decoded, with `+` as a space.
pub(crate) fn unescape(s: &str) -> Option<String> {
    let mut out = Vec::new();
    let mut bytes = s.bytes();
    let hex = |b: Option<u8>| char::from(b?).to_digit(16);
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'+' => b' ',
            b'%' => (hex(bytes.next())? << 4 | hex(bytes.next())?) as u8,
            b => b,
        });
    }
    String::from_utf8(out).ok()
}

fn query(uri: &Uri) -> BTreeMap<String, String> {
    let q = uri.query().unwrap_or_default();
    q.split('&')
        .filter_map(|p| p.split_once('='))
        .filter_map(|(k, v)| Some((unescape(k)?, unescape(v)?)))
        .collect()
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let all = headers.get_all(header::COOKIE).into_iter();
    all.filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(n, _)| *n == name)
        .map(|(_, v)| v)
}

fn set_cookie(name: &str, value: &str, max_age: u64) -> String {
    format!("{name}={value}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={max_age}")
}

fn with_cookies(mut response: Response<Full<Bytes>>, cookies: &[String]) -> Response<Full<Bytes>> {
    for c in cookies {
        if let Ok(v) = c.parse() {
            response.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    let no_store = header::HeaderValue::from_static("no-store");
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, no_store);
    response
}

fn redirect(location: &str, cookies: &[String]) -> Response<Full<Bytes>> {
    let response = Response::builder()
        .status(302)
        .header(header::LOCATION, location)
        .body(Full::default())
        .unwrap_or_default();
    with_cookies(response, cookies)
}

fn refused(detail: &str, cookies: &[String]) -> Response<Full<Bytes>> {
    with_cookies(
        problem(&Problem::new("unauthenticated").detail(detail)),
        cookies,
    )
}

const NO_KEYS: &str = "no answer with the issuer's keys yet, or none within an hour";

/// The answer to a sign-in or a renewal whose `token` is refused for `e`;
/// without the issuer's keys no cookie is cleared.
fn unverified(token: &str, e: Invalid, cookies: &[String]) -> Response<Full<Bytes>> {
    match e {
        Invalid::NoKeys => unreachable(NO_KEYS.into()),
        e => refused(&format!("{token}: {e:?}"), cookies),
    }
}

fn unreachable(detail: String) -> Response<Full<Bytes>> {
    problem(&Problem::new("issuer_unreachable").detail(detail))
}

/// How an exchange at the token endpoint failed.
enum Exchange {
    /// The issuer refused the grant.
    Refused(String),
    Unreachable(String),
}

/// Bearer tokens and browser sign-in.
pub struct SignIn {
    issuer: Issuer,
    session: Session,
    keys: Mutex<Keyring>,
    /// The sessions signed out here, until their end.
    revoked: Mutex<BTreeMap<String, u64>>,
}

impl SignIn {
    pub fn new(issuer: Issuer, session: Session, keys: Keyring) -> SignIn {
        SignIn {
            issuer,
            session,
            keys: Mutex::new(keys),
            revoked: Mutex::default(),
        }
    }

    /// Replaces the keys cookies are sealed with.
    pub fn set_keys(&self, keys: Keyring) {
        *lock(&self.keys) = keys;
    }

    fn aad(&self, what: &str) -> String {
        format!("mfdk-{what}:v1:{}", self.session.context)
    }

    fn redirect_uri(&self) -> String {
        format!("{}/auth/callback", self.session.origin)
    }

    fn clear(name: &str) -> String {
        set_cookie(name, "", 0)
    }

    /// The open, unrevoked, unended session `headers` carry.
    fn session_of(&self, headers: &HeaderMap) -> Option<Value> {
        let sealed = cookie(headers, SESSION_COOKIE)?;
        let s = self
            .keys
            .lock()
            .unwrap()
            .open(&self.aad("session"), sealed)?;
        let revoked = self
            .revoked
            .lock()
            .unwrap()
            .contains_key(s["sid"].as_str()?);
        (!revoked && now() < s["ends"].as_u64()?).then_some(s)
    }

    fn principal_of(&self, s: &Value) -> Principal {
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        Principal {
            iss: text(&s["iss"]),
            sub: text(&s["sub"]),
            client_id: self.issuer.settings().client_id.clone(),
            roles: s["roles"]
                .as_array()
                .into_iter()
                .flatten()
                .map(text)
                .collect(),
            ..Principal::default()
        }
    }

    /// The cookie of session `s`. A cookie larger than [`MAX_COOKIE`]
    /// drops the refresh token and lasts [`SESSION_TTL`] from now, within
    /// [`MAX_SESSION`] of sign-in, and in its grace no longer than that.
    fn seal_session(&self, s: &mut Value) -> Option<String> {
        let keys = lock(&self.keys);
        let aad = self.aad("session");
        let mut sealed = keys.seal(&aad, s)?;
        if sealed.len() > MAX_COOKIE {
            let ends = (now() + SESSION_TTL)
                .min(s["signed_in"].as_u64()? + MAX_SESSION)
                .min(s["grace_until"].as_u64().unwrap_or(u64::MAX));
            s["refresh"] = Value::Null;
            s["ends"] = json!(ends);
            s["inner_exp"] = json!(ends);
            sealed = keys.seal(&aad, s)?;
        }
        let max_age = s["ends"].as_u64()?.saturating_sub(now());
        Some(set_cookie(SESSION_COOKIE, &sealed, max_age))
    }

    /// The tokens the issuer answers `grant` with, as this client.
    async fn exchange(&self, grant: &[(&str, &str)]) -> Result<Value, Exchange> {
        let m = self
            .issuer
            .metadata()
            .await
            .map_err(Exchange::Unreachable)?;
        let url = m["token_endpoint"]
            .as_str()
            .ok_or_else(|| Exchange::Unreachable("no token_endpoint".into()))?;
        let client = [
            ("client_id", self.issuer.settings().client_id.as_str()),
            ("client_secret", self.session.secret.as_str()),
        ];
        let form: Vec<String> = client
            .iter()
            .chain(grant)
            .map(|(k, v)| format!("{k}={}", escape(v)))
            .collect();
        let call = self.issuer.call(Method::POST, url, Some(form.join("&")));
        match call.await {
            Ok((status, tokens)) if status.is_success() => Ok(tokens),
            Ok((status, e)) if status.is_client_error() => Err(Exchange::Refused(format!(
                "{status} {}",
                e["error"].as_str().unwrap_or_default()
            ))),
            Ok((status, _)) => Err(Exchange::Unreachable(format!("{url}: {status}"))),
            Err(e) => Err(Exchange::Unreachable(e)),
        }
    }

    /// When a session renewed at `now` with `tokens` ends.
    fn ends(tokens: &Value, signed_in: u64, now: u64) -> u64 {
        let renew = tokens["refresh_expires_in"].as_u64().unwrap_or(RENEW_TTL);
        (now + renew).min(signed_in + MAX_SESSION)
    }

    async fn login(&self, uri: &Uri) -> Response<Full<Bytes>> {
        let q = query(uri);
        let back = q
            .get("return")
            .filter(|r| own_path(r))
            .map_or("/", String::as_str);
        let m = match self.issuer.metadata().await {
            Ok(m) => m,
            Err(e) => return unreachable(e),
        };
        let Some(endpoint) = m["authorization_endpoint"].as_str() else {
            return unreachable("no authorization_endpoint".into());
        };
        let (Some(state), Some(nonce), Some(verifier)) = (random(), random(), random()) else {
            return problem(&Problem::new("internal").detail("no randomness"));
        };
        let login = json!({
            "state": state, "nonce": nonce, "verifier": verifier,
            "return": back, "exp": now() + LOGIN_TTL,
        });
        let Some(sealed) = lock(&self.keys).seal(&self.aad("login"), &login) else {
            return problem(&Problem::new("internal").detail("no session key"));
        };
        let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()));
        let sep = if endpoint.contains('?') { '&' } else { '?' };
        let location = format!(
            "{endpoint}{sep}response_type=code&client_id={}&redirect_uri={}&scope={}\
             &state={state}&nonce={nonce}&code_challenge={challenge}&code_challenge_method=S256",
            escape(&self.issuer.settings().client_id),
            escape(&self.redirect_uri()),
            escape(&self.session.scopes),
        );
        redirect(&location, &[set_cookie(LOGIN_COOKIE, &sealed, LOGIN_TTL)])
    }

    async fn callback(&self, uri: &Uri, headers: &HeaderMap) -> Response<Full<Bytes>> {
        let clear = [Self::clear(LOGIN_COOKIE)];
        let q = query(uri);
        let login = cookie(headers, LOGIN_COOKIE)
            .and_then(|c| lock(&self.keys).open(&self.aad("login"), c))
            .filter(|l| l["exp"].as_u64().is_some_and(|exp| now() <= exp));
        let Some(login) = login else {
            return refused("no sign-in in progress", &clear);
        };
        let field = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let state = q.get("state").map_or("", String::as_str);
        if !same(state, &field(&login["state"])) {
            return refused("the sign-in state does not match", &clear);
        }
        if let Some(e) = q.get("error") {
            return refused(&format!("the issuer refused the sign-in: {e}"), &clear);
        }
        let code = q.get("code").map_or("", String::as_str);
        let grant = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &self.redirect_uri()),
            ("code_verifier", &field(&login["verifier"])),
        ];
        let tokens = match self.exchange(&grant).await {
            Ok(t) => t,
            Err(Exchange::Refused(e)) => return refused(&e, &clear),
            Err(Exchange::Unreachable(e)) => return unreachable(e),
        };
        let id_token = tokens["id_token"].as_str().unwrap_or_default();
        let nonce = field(&login["nonce"]);
        let id = match self.issuer.verify_id(id_token, &nonce).await {
            Ok(id) => id,
            Err(e) => return unverified("the ID token", e, &clear),
        };
        let access = tokens["access_token"].as_str().unwrap_or_default();
        let p = match self.issuer.verify(access).await {
            Ok(p) => p,
            Err(e) => return unverified("the access token", e, &clear),
        };
        let now = now();
        let name = ["name", "preferred_username", "sub"]
            .iter()
            .find_map(|n| id[n].as_str())
            .unwrap_or_default();
        let (Some(sid), Some(inner_exp)) = (random(), id["exp"].as_u64()) else {
            return refused("the ID token has no exp", &clear);
        };
        let refresh = tokens["refresh_token"].as_str();
        let ends = match refresh {
            Some(_) => Self::ends(&tokens, now, now),
            None => now + SESSION_TTL,
        };
        let mut s = json!({
            "sid": sid, "iss": p.iss, "sub": p.sub, "name": name, "roles": p.roles,
            "inner_exp": if refresh.is_some() { inner_exp } else { ends },
            "signed_in": now, "renewed_at": now, "ends": ends, "refresh": refresh,
        });
        let Some(session) = self.seal_session(&mut s) else {
            return problem(&Problem::new("internal").detail("no session key"));
        };
        redirect(
            &field(&login["return"]),
            &[session, Self::clear(LOGIN_COOKIE)],
        )
    }

    async fn current(&self, headers: &HeaderMap) -> Response<Full<Bytes>> {
        let clear = [Self::clear(SESSION_COOKIE)];
        let Some(mut s) = self.session_of(headers) else {
            return refused("signed out", &clear);
        };
        let now = now();
        let inner_exp = s["inner_exp"].as_u64().unwrap_or_default();
        let renew_by = match s["refresh"].is_string() {
            true => inner_exp.saturating_sub(RENEW_LEEWAY),
            false => inner_exp,
        };
        let mut cookies = Vec::new();
        if now >= renew_by {
            let refresh = s["refresh"].as_str().unwrap_or_default().to_owned();
            let grant = [("grant_type", "refresh_token"), ("refresh_token", &refresh)];
            // The refresh token serves once: without keys to verify the
            // tokens it brings, it is kept.
            let renewed = match self.issuer.has_keys().await {
                true => self.exchange(&grant).await,
                false => Err(Exchange::Unreachable(NO_KEYS.into())),
            };
            match renewed {
                Ok(tokens) => {
                    let access = tokens["access_token"].as_str().unwrap_or_default();
                    let p = match self.issuer.verify(access).await {
                        Ok(p) => p,
                        Err(e) => return unverified("the renewed access token", e, &clear),
                    };
                    let signed_in = s["signed_in"].as_u64().unwrap_or(now);
                    let lifetime = tokens["expires_in"].as_u64().unwrap_or_default();
                    s["roles"] = json!(p.roles);
                    s["inner_exp"] = json!(now + lifetime);
                    s["grace_until"] = Value::Null;
                    s["renewed_at"] = json!(now);
                    s["ends"] = json!(Self::ends(&tokens, signed_in, now));
                    if let Some(r) = tokens["refresh_token"].as_str() {
                        s["refresh"] = json!(r);
                    }
                    let Some(c) = self.seal_session(&mut s) else {
                        return problem(&Problem::new("internal").detail("no session key"));
                    };
                    cookies.push(c);
                }
                // The issuer is down: the session serves on, API requests
                // included, until the grace ends, within the session's end.
                Err(Exchange::Unreachable(_)) if now < inner_exp + RENEW_GRACE => {
                    let ends = s["ends"].as_u64().unwrap_or_default();
                    s["grace_until"] = json!((inner_exp + RENEW_GRACE).min(ends));
                    let Some(c) = self.seal_session(&mut s) else {
                        return problem(&Problem::new("internal").detail("no session key"));
                    };
                    cookies.push(c);
                }
                // Another tab may have spent the refresh token and hold the
                // renewed cookie, which clearing would end too.
                Err(Exchange::Refused(_)) if now < inner_exp => {}
                Err(Exchange::Refused(e) | Exchange::Unreachable(e)) => {
                    return refused(&format!("the session was not renewed: {e}"), &clear);
                }
            }
        }
        let body = json!({
            "sub": s["sub"], "name": s["name"], "role": s["roles"][0],
            "ends": s["ends"], "renewBy": match s["inner_exp"].as_u64() {
                Some(exp) if s["refresh"].is_string() => exp.saturating_sub(RENEW_LEEWAY),
                _ => s["inner_exp"].as_u64().unwrap_or_default(),
            },
        });
        let response = Response::builder()
            .status(200)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap_or_default();
        with_cookies(response, &cookies)
    }

    async fn logout(&self, headers: &HeaderMap) -> Response<Full<Bytes>> {
        if !self.same_origin(headers) {
            return problem(&Problem::new("forbidden").detail("not from this origin"));
        }
        if let Some(s) = self.session_of(headers) {
            let mut revoked = lock(&self.revoked);
            let sid = s["sid"].as_str().unwrap_or_default().to_owned();
            revoked.insert(sid, s["ends"].as_u64().unwrap_or_default());
            if revoked.len() > MAX_REVOKED
                && let Some(first) = revoked.iter().min_by_key(|(_, ends)| **ends)
            {
                let first = first.0.clone();
                revoked.remove(&first);
            }
        }
        let back = format!("{}/", self.session.origin);
        let location = match self.issuer.metadata().await {
            Ok(m) => match m["end_session_endpoint"].as_str() {
                Some(end) => format!(
                    "{end}{}client_id={}&post_logout_redirect_uri={}",
                    if end.contains('?') { '&' } else { '?' },
                    escape(&self.issuer.settings().client_id),
                    escape(&back),
                ),
                None => back,
            },
            Err(_) => back,
        };
        redirect(&location, &[Self::clear(SESSION_COOKIE)])
    }

    /// The principal of the session `headers` carry, if it admits a
    /// request with `method`.
    fn by_session(&self, method: &Method, headers: &HeaderMap) -> Option<Principal> {
        let s = self.session_of(headers)?;
        let (now, expires) = (now(), s["inner_exp"].as_u64()?);
        let grace = s["grace_until"].as_u64().unwrap_or_default();
        if now >= expires.max(grace) {
            return None;
        }
        let safe = matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
            && !crate::stream::websocket(headers);
        if !safe && !self.same_origin(headers) {
            return None;
        }
        if now >= expires {
            self.issuer.series.grace.inc();
        }
        Some(self.principal_of(&s))
    }

    /// Whether a request carrying `headers` comes from the function's
    /// own origin.
    fn same_origin(&self, headers: &HeaderMap) -> bool {
        match headers.get(header::ORIGIN) {
            Some(origin) => origin == self.session.origin.as_str(),
            None => headers
                .get("sec-fetch-site")
                .is_some_and(|v| v == "same-origin"),
        }
    }
}

impl Authenticator for SignIn {
    fn principal<'a>(
        &'a self,
        method: &'a Method,
        headers: &'a HeaderMap,
    ) -> Answer<'a, Option<Principal>> {
        Box::pin(async move {
            if bearer(headers).is_some() {
                return self.issuer.principal(method, headers).await;
            }
            cookie(headers, SESSION_COOKIE)?;
            let p = self.by_session(method, headers);
            self.issuer.series.session.count(p.is_some());
            p
        })
    }

    fn sign_in<'a>(
        &'a self,
        method: &'a Method,
        uri: &'a Uri,
        headers: &'a HeaderMap,
    ) -> Option<Answer<'a, Response<Full<Bytes>>>> {
        let get = *method == Method::GET;
        let answer: Answer<'a, Response<Full<Bytes>>> = match uri.path() {
            "/auth/login" if get => Box::pin(self.login(uri)),
            "/auth/callback" if get => Box::pin(self.callback(uri, headers)),
            "/auth/session" if get => Box::pin(self.current(headers)),
            "/auth/logout" if *method == Method::POST => Box::pin(self.logout(headers)),
            "/auth/logout" => Box::pin(std::future::ready(not_allowed("POST"))),
            "/auth/login" | "/auth/callback" | "/auth/session" => {
                Box::pin(std::future::ready(not_allowed("GET")))
            }
            _ => return None,
        };
        Some(answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyring(kids: &[&str]) -> Keyring {
        Keyring::new(
            kids.iter()
                .map(|k| ((*k).to_owned(), k.repeat(32).into_bytes())),
        )
        .unwrap()
    }

    // The newest key seals; an older one still opens what it sealed, and
    // a cookie opens only for what it was sealed for.
    #[test]
    fn a_cookie_opens_with_its_key_for_its_context() {
        let old = keyring(&["a"]);
        let sealed = old.seal("ctx", &json!({"x": 1})).unwrap();
        assert!(sealed.starts_with("a."));
        let both = keyring(&["a", "b"]);
        assert_eq!(both.open("ctx", &sealed), Some(json!({"x": 1})));
        assert!(both.seal("ctx", &json!(1)).unwrap().starts_with("b."));
        assert_eq!(both.open("other", &sealed), None);
        assert_eq!(keyring(&["b"]).open("ctx", &sealed), None);
        let mut forged = sealed.clone();
        forged.push('A');
        assert_eq!(both.open("ctx", &forged), None);
    }

    // Digit runs order as numbers, so a tenth key follows a ninth.
    #[test]
    fn the_newest_kid_seals_by_its_number() {
        let ring = keyring(&["k9", "k10", "k2"]);
        assert!(ring.seal("ctx", &json!(1)).unwrap().starts_with("k10."));
        let ring = keyring(&["key-009", "key-10a", "key-10"]);
        assert!(ring.seal("ctx", &json!(1)).unwrap().starts_with("key-10a."));
    }

    /// A replica whose issuer refuses every connection.
    fn cut_off() -> SignIn {
        let settings = crate::oidc::Settings {
            issuer: "https://127.0.0.1:1".into(),
            ..Default::default()
        };
        let issuer = Issuer::new(settings, b"").unwrap();
        SignIn::new(issuer, Session::default(), keyring(&["k"]))
    }

    // A request that panics under a lock does not end sign-in for every
    // later one.
    #[test]
    fn a_panic_under_a_lock_leaves_sign_in_running() {
        let a = std::sync::Arc::new(cut_off());
        let held = a.clone();
        let panicked = std::thread::spawn(move || {
            let _keys = held.keys.lock().unwrap();
            panic!("under the lock");
        });
        assert!(panicked.join().is_err());
        a.set_keys(keyring(&["n"]));
        let sealed = lock(&a.keys).seal("ctx", &json!(1)).unwrap();
        assert!(sealed.starts_with("n."));
    }

    // The grace ends RENEW_GRACE after the ID token's expiry, or with the
    // session if that is earlier, however often it is taken, and also for a
    // cookie it makes too large to keep its refresh token.
    #[tokio::test]
    async fn the_grace_ends_a_fixed_time_after_the_expiry() {
        let a = cut_off();
        let aad = a.aad("session");
        let sealed = |s: &Value| a.keys.lock().unwrap().seal(&aad, s).unwrap();
        let expired = now() - 600;
        let full = expired + RENEW_GRACE;
        let session = |name: usize, ends: u64| {
            json!({
                "sid": "s", "name": "n".repeat(name), "refresh": "r", "roles": [],
                "inner_exp": expired, "signed_in": expired, "ends": ends,
            })
        };
        let later = now() + SESSION_TTL;
        let largest = (0..MAX_COOKIE)
            .rfind(|n| sealed(&session(*n, later)).len() <= MAX_COOKIE)
            .unwrap();
        for (name, ends, grace, renewable) in [
            (1, later, full, true),
            (largest, later, full, false),
            (largest, full - 60, full - 60, false),
        ] {
            let grace = json!(grace);
            let mut cookie = format!("{SESSION_COOKIE}={}", sealed(&session(name, ends)));
            for _ in 0..2 {
                let headers = HeaderMap::from_iter([(header::COOKIE, cookie.parse().unwrap())]);
                let r = a.current(&headers).await;
                assert_eq!(r.status(), 200);
                let Some(set) = r.headers().get(header::SET_COOKIE) else {
                    break;
                };
                cookie = set.to_str().unwrap().split(';').next().unwrap().to_owned();
            }
            let headers = HeaderMap::from_iter([(header::COOKIE, cookie.parse().unwrap())]);
            let s = a.session_of(&headers).unwrap();
            assert_eq!(s["grace_until"], grace);
            assert_eq!(s["refresh"].is_string(), renewable);
            if !renewable {
                assert_eq!((&s["ends"], &s["inner_exp"]), (&grace, &grace));
            }
        }
    }

    // A cookie too large for a browser drops the refresh token and lasts
    // SESSION_TTL from now, even long after sign-in, but at most to
    // MAX_SESSION after it.
    #[test]
    fn an_oversized_cookie_lasts_from_now() {
        let a = cut_off();
        let now = now();
        let mut s = json!({
            "signed_in": now - 9 * 3600, "ends": now + 3600, "inner_exp": now + 300,
            "refresh": "r".repeat(MAX_COOKIE),
        });
        let cookie = a.seal_session(&mut s).unwrap();
        assert!(s["refresh"].is_null());
        assert!(s["ends"].as_u64().unwrap() >= now + SESSION_TTL);
        assert!(!cookie.contains("Max-Age=0;") && !cookie.ends_with("Max-Age=0"));
        s["signed_in"] = json!(now + 60 - MAX_SESSION);
        s["refresh"] = json!("r".repeat(MAX_COOKIE));
        a.seal_session(&mut s).unwrap();
        assert_eq!(s["ends"], now + 60);
    }

    #[test]
    fn a_keyring_refuses_short_keys_and_odd_kids() {
        assert!(Keyring::new([("k".to_owned(), vec![0; 31])]).is_err());
        assert!(Keyring::new([("k.1".to_owned(), vec![0; 32])]).is_err());
        assert!(Keyring::new([("k-1_a".to_owned(), vec![0; 32])]).is_ok());
    }

    #[test]
    fn query_values_round_trip_through_escape() {
        let v = "https://h/auth/callback?a=b c&d";
        let uri: Uri = format!("/x?v={}&w=1", escape(v)).parse().unwrap();
        let q = query(&uri);
        assert_eq!((q["v"].as_str(), q["w"].as_str()), (v, "1"));
        for bad in ["%+1", "%-1", "%1", "%", "%zz"] {
            assert_eq!(unescape(bad), None, "{bad}");
        }
        assert!(same("abc", "abc") && !same("abc", "abd") && !same("abc", "ab"));
    }
}
