//! Browser sign-in against a local issuer, across two replicas that hold
//! the same session keys.

mod common;

use std::collections::BTreeMap;

use common::{SECRET, TestIssuer};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{HeaderMap, Method, Response, Uri, header};
use mfdk_api::Authenticator;
use mfdk_api::issuer::Issuer;
use mfdk_api::signin::{Keyring, LOGIN_COOKIE, SESSION_COOKIE, Session, SignIn};
use mfdk_replica::entry::Principal;
use serde_json::Value;

const ORIGIN: &str = "https://fn.test";

fn replica_for(ti: &TestIssuer, context: &str) -> SignIn {
    let issuer = Issuer::new(ti.settings(), &ti.trust).unwrap();
    let session = Session {
        origin: ORIGIN.into(),
        secret: SECRET.into(),
        scopes: "openid".into(),
        context: context.into(),
    };
    let keys = Keyring::new([("k1".to_owned(), vec![7; 32])]).unwrap();
    SignIn::new(issuer, session, keys)
}

fn replica(ti: &TestIssuer) -> SignIn {
    replica_for(ti, "ns/fn")
}

fn headers(cookies: &[&str], extra: &[(&'static str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    if !cookies.is_empty() {
        h.insert(header::COOKIE, cookies.join("; ").parse().unwrap());
    }
    for (k, v) in extra {
        h.insert(*k, v.parse().unwrap());
    }
    h
}

async fn get(a: &SignIn, path: &str, cookies: &[&str]) -> Response<Full<Bytes>> {
    let uri: Uri = path.parse().unwrap();
    a.sign_in(&uri, &headers(cookies, &[])).unwrap().await
}

/// The cookies a response sets: name -> (`name=value`, attributes).
fn set(r: &Response<Full<Bytes>>) -> BTreeMap<String, (String, String)> {
    r.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| {
            let v = v.to_str().unwrap();
            let (pair, attrs) = v.split_once(';').unwrap();
            let name = pair.split_once('=').unwrap().0.to_owned();
            (name, (pair.to_owned(), attrs.to_owned()))
        })
        .collect()
}

fn location(r: &Response<Full<Bytes>>) -> String {
    r.headers()[header::LOCATION].to_str().unwrap().to_owned()
}

async fn body(r: Response<Full<Bytes>>) -> Value {
    serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

/// The login cookie and where the issuer sends the browser back to, as a
/// path of this origin.
async fn start(ti: &TestIssuer, a: &SignIn, back: &str) -> (String, String) {
    let login = get(a, &format!("/auth/login?return={back}"), &[]).await;
    assert_eq!(login.status(), 302);
    let cookie = set(&login)[LOGIN_COOKIE].0.clone();
    let callback = ti.authorize(&location(&login));
    let path = callback.strip_prefix(ORIGIN).unwrap().to_owned();
    (cookie, path)
}

/// Signs in at `a`: the session cookie, `name=value`.
async fn sign_in(ti: &TestIssuer, a: &SignIn) -> String {
    let (login, callback) = start(ti, a, "/ui").await;
    let done = get(a, &callback, &[&login]).await;
    assert_eq!(
        (done.status().as_u16(), location(&done)),
        (302, "/ui".into())
    );
    let cookies = set(&done);
    assert!(cookies[LOGIN_COOKIE].1.contains("Max-Age=0"));
    cookies[SESSION_COOKIE].0.clone()
}

async fn who(a: &SignIn, method: Method, h: HeaderMap) -> Option<Principal> {
    a.principal(&method, &h).await
}

// The login and session cookies are host-only, secure, unreadable by
// script and sent on a top-level navigation from elsewhere.
#[tokio::test]
async fn a_session_signed_in_on_one_replica_serves_on_another() {
    let ti = TestIssuer::start().await;
    let (a, b) = (replica(&ti), replica(&ti));
    let login = get(&a, "/auth/login", &[]).await;
    let attrs = &set(&login)[LOGIN_COOKIE].1;
    for attr in [
        "Path=/",
        "Secure",
        "HttpOnly",
        "SameSite=Lax",
        "Max-Age=600",
    ] {
        assert!(attrs.contains(attr), "{attr} in {attrs}");
    }
    let to = location(&login);
    assert!(to.starts_with(&format!("{}/authorize?response_type=code", ti.url)));
    assert!(to.contains("code_challenge_method=S256"));
    assert!(to.contains("redirect_uri=https%3A%2F%2Ffn.test%2Fauth%2Fcallback"));

    let session = sign_in(&ti, &a).await;
    let p = who(&b, Method::GET, headers(&[&session], &[]))
        .await
        .unwrap();
    assert_eq!(
        (p.sub.as_str(), p.roles),
        ("u1", vec!["operator".to_owned()])
    );
    let current = get(&b, "/auth/session", &[&session]).await;
    assert_eq!(current.status(), 200);
    let current = body(current).await;
    assert_eq!(
        (&current["sub"], &current["role"]),
        (&"u1".into(), &"operator".into())
    );
    assert!(current["renewBy"].as_u64() < current["ends"].as_u64());
}

// A callback without its login cookie, with another state, or with a
// login cookie sealed for another function signs nobody in.
#[tokio::test]
async fn a_callback_needs_its_own_state_and_login_cookie() {
    let ti = TestIssuer::start().await;
    let a = replica(&ti);
    let (login, callback) = start(&ti, &a, "/").await;
    let other_state = callback.replace("state=", "state=x");
    for (path, cookies) in [(&callback, vec![]), (&other_state, vec![login.as_str()])] {
        let r = get(&a, path, &cookies).await;
        assert_eq!(r.status(), 401, "{path}");
        assert!(!set(&r).contains_key(SESSION_COOKIE));
    }
    let elsewhere = replica_for(&ti, "ns/other");
    let r = get(&elsewhere, &callback, &[&login]).await;
    assert_eq!(r.status(), 401);
    let r = get(&a, &callback, &[&login]).await;
    assert_eq!(r.status(), 302);
}

// A return path leads back to this origin only.
#[tokio::test]
async fn the_return_path_stays_on_this_origin() {
    let ti = TestIssuer::start().await;
    let a = replica(&ti);
    for back in [
        "//evil.test/x",
        "https://evil.test/",
        "/%5Cevil.test",
        "/ok",
    ] {
        let (login, callback) = start(&ti, &a, back).await;
        let done = get(&a, &callback, &[&login]).await;
        let want = if back == "/ok" { "/ok" } else { "/" };
        assert_eq!(location(&done), want, "{back}");
    }
}

// A state change by cookie comes from the function's own origin; any
// other site's request carries the cookie but changes nothing.
#[tokio::test]
async fn a_state_change_by_cookie_needs_the_own_origin() {
    let ti = TestIssuer::start().await;
    let a = replica(&ti);
    let session = sign_in(&ti, &a).await;
    let post = |extra: &[(&'static str, &str)]| who(&a, Method::POST, headers(&[&session], extra));
    assert!(post(&[]).await.is_none());
    assert!(post(&[("origin", "https://evil.test")]).await.is_none());
    assert!(post(&[("sec-fetch-site", "cross-site")]).await.is_none());
    assert!(post(&[("origin", ORIGIN)]).await.is_some());
    assert!(post(&[("sec-fetch-site", "same-origin")]).await.is_some());
}

// A bearer token alone authenticates: an invalid one is not saved by a
// valid cookie.
#[tokio::test]
async fn a_bearer_leaves_the_cookies_unread() {
    let ti = TestIssuer::start().await;
    let a = replica(&ti);
    let session = sign_in(&ti, &a).await;
    let forged = [("authorization", "Bearer x.y.z")];
    assert!(
        who(&a, Method::GET, headers(&[&session], &forged))
            .await
            .is_none()
    );
    let token = format!("Bearer {}", ti.token("k1"));
    let valid = [("authorization", token.as_str())];
    assert!(who(&a, Method::GET, headers(&[], &valid)).await.is_some());
}

// Signing out revokes the session on the replica that answered and sends
// the browser to the issuer's end of session.
#[tokio::test]
async fn sign_out_revokes_the_session_here_and_ends_it_at_the_issuer() {
    let ti = TestIssuer::start().await;
    let (a, b) = (replica(&ti), replica(&ti));
    let session = sign_in(&ti, &a).await;
    let out = get(&a, "/auth/logout", &[&session]).await;
    assert_eq!(out.status(), 302);
    let to = format!(
        "{}/logout?client_id=mfdk&post_logout_redirect_uri=https%3A%2F%2Ffn.test%2F",
        ti.url
    );
    assert_eq!(location(&out), to);
    assert!(set(&out)[SESSION_COOKIE].1.contains("Max-Age=0"));
    assert!(
        who(&a, Method::GET, headers(&[&session], &[]))
            .await
            .is_none()
    );
    assert_eq!(get(&a, "/auth/session", &[&session]).await.status(), 401);
    assert!(
        who(&b, Method::GET, headers(&[&session], &[]))
            .await
            .is_some()
    );
}

// Past its renewBy a session serves no request until it is renewed, which
// takes the role the issuer holds now; a refresh token renews once.
#[tokio::test]
async fn a_session_past_renew_by_is_renewed_with_the_role_held_now() {
    let ti = TestIssuer::start().await;
    let a = replica(&ti);
    ti.set_lifetime(-30);
    let stale = sign_in(&ti, &a).await;
    assert!(
        who(&a, Method::GET, headers(&[&stale], &[]))
            .await
            .is_none()
    );
    ti.set_lifetime(300);
    ti.set_roles(&["fn-admin"]);
    let renewed = get(&a, "/auth/session", &[&stale]).await;
    assert_eq!(renewed.status(), 200);
    let session = set(&renewed)[SESSION_COOKIE].0.clone();
    assert_eq!(body(renewed).await["role"], "admin");
    let p = who(&a, Method::GET, headers(&[&session], &[]))
        .await
        .unwrap();
    assert_eq!(p.roles, ["admin"]);
    let again = get(&a, "/auth/session", &[&stale]).await;
    assert_eq!(again.status(), 401);
    assert!(set(&again)[SESSION_COOKIE].1.contains("Max-Age=0"));
}
