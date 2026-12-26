//! Browser sign-in against a local issuer, across two replicas that hold
//! the same session keys.

mod common;
mod metrics;

use std::collections::BTreeMap;

use common::{SECRET, TestIssuer, pass};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{HeaderMap, Method, Response, Uri, header};
use metrics::{checks, series};
use mfdk_api::Authenticator;
use mfdk_api::issuer::{Issuer, KEEP, REFETCH};
use mfdk_api::signin::{
    Keyring, LOGIN_COOKIE, MAX_RETURN, RENEW_LEEWAY, SESSION_COOKIE, Session, SignIn,
};
use mfdk_api::token::{Beside, StaticToken};
use mfdk_replica::entry::Principal;
use serde_json::Value;

const ORIGIN: &str = "https://fn.test";

fn replica_for(ti: &TestIssuer, context: &str) -> SignIn {
    replica_with(ti, context, Default::default())
}

fn replica_with(ti: &TestIssuer, context: &str, auth: mfdk_api::series::Auth) -> SignIn {
    let issuer = Issuer::new(ti.settings(), &ti.trust)
        .unwrap()
        .reporting(auth);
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

async fn get(a: &impl Authenticator, path: &str, cookies: &[&str]) -> Response<Full<Bytes>> {
    let uri: Uri = path.parse().unwrap();
    let h = headers(cookies, &[]);
    a.sign_in(&Method::GET, &uri, &h).unwrap().await
}

async fn post(
    a: &impl Authenticator,
    path: &str,
    cookies: &[&str],
    extra: &[(&'static str, &str)],
) -> Response<Full<Bytes>> {
    let uri: Uri = path.parse().unwrap();
    let h = headers(cookies, extra);
    a.sign_in(&Method::POST, &uri, &h).unwrap().await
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
async fn start(ti: &TestIssuer, a: &impl Authenticator, back: &str) -> (String, String) {
    let login = get(a, &format!("/auth/login?return={back}"), &[]).await;
    assert_eq!(login.status(), 302);
    let cookie = set(&login)[LOGIN_COOKIE].0.clone();
    let callback = ti.authorize(&location(&login));
    let path = callback.strip_prefix(ORIGIN).unwrap().to_owned();
    (cookie, path)
}

/// Signs in at `a`: the session cookie, `name=value`.
async fn sign_in(ti: &TestIssuer, a: &impl Authenticator) -> String {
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

async fn who(a: &impl Authenticator, method: Method, h: HeaderMap) -> Option<Principal> {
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

// A key added beside the old one ends no session. A new value under the
// old name, with every other key gone, ends each session and sign-in
// sealed before.
#[tokio::test]
async fn a_replaced_session_key_ends_every_session() {
    let ti = TestIssuer::start().await;
    let a = replica(&ti);
    let session = sign_in(&ti, &a).await;
    let (login, callback) = start(&ti, &a, "/ui").await;
    let signed_in = || who(&a, Method::GET, headers(&[&session], &[]));
    let key = |kid: &str, byte| (kid.to_owned(), vec![byte; 32]);
    a.set_keys(Keyring::new([key("k1", 7), key("k2", 8)]).unwrap());
    assert!(signed_in().await.is_some());
    a.set_keys(Keyring::new([key("k1", 9)]).unwrap());
    assert!(signed_in().await.is_none());
    assert_ne!(get(&a, &callback, &[&login]).await.status(), 302);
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
    // A browser drops a tab or a line break inside a URL, so `/\t/host`
    // would reach `//host`; every byte below 0x21 and 0x7f is refused.
    let refused = (0..0x21u8)
        .chain([0x7f])
        .map(|b| format!("/%{b:02X}/evil.test"));
    let backs = [
        "//evil.test/x",
        "https://evil.test/",
        "/%5Cevil.test",
        "/%2F/evil.test",
        "/%09/evil.test",
        "/%0D%0A/evil.test",
    ];
    for back in backs.into_iter().map(str::to_owned).chain(refused) {
        let (login, callback) = start(&ti, &a, &back).await;
        let done = get(&a, &callback, &[&login]).await;
        assert_eq!(location(&done), "/", "{back}");
    }
    let (login, callback) = start(&ti, &a, "/ok/a-b_c.d~e").await;
    let done = get(&a, &callback, &[&login]).await;
    assert_eq!(location(&done), "/ok/a-b_c.d~e");
    // A browser drops a cookie over 4096 bytes, so the login cookie of the
    // longest path taken stays below it, and a longer path is not taken.
    let longest = format!("/{}", "a".repeat(MAX_RETURN - 1));
    let (login, callback) = start(&ti, &a, &longest).await;
    assert!(login.len() < 4000, "{}", login.len());
    let done = get(&a, &callback, &[&login]).await;
    assert_eq!(location(&done), longest);
    let (login, callback) = start(&ti, &a, &format!("{longest}a")).await;
    let done = get(&a, &callback, &[&login]).await;
    assert_eq!(location(&done), "/");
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

// The upgrade to a view stream is a GET, but the stream carries commands
// and shows the state, so by cookie it needs the own origin as a state
// change does; a plain read and a bearer token do not.
#[tokio::test]
async fn a_stream_upgrade_by_cookie_needs_the_own_origin() {
    let ti = TestIssuer::start().await;
    let a = replica(&ti);
    let session = sign_in(&ti, &a).await;
    let ws = [("upgrade", "websocket"), ("connection", "upgrade")];
    let upgrade = |extra: &[(&'static str, &str)]| {
        let h = headers(&[&session], &[&ws[..], extra].concat());
        who(&a, Method::GET, h)
    };
    assert!(upgrade(&[]).await.is_none());
    assert!(upgrade(&[("origin", "https://evil.test")]).await.is_none());
    assert!(upgrade(&[("sec-fetch-site", "cross-site")]).await.is_none());
    assert!(upgrade(&[("origin", ORIGIN)]).await.is_some());
    assert!(
        upgrade(&[("sec-fetch-site", "same-origin")])
            .await
            .is_some()
    );
    // Another token beside `websocket` still makes it an upgrade, as the
    // stream's handler reads it.
    let listed = [("upgrade", "websocket, foo"), ("connection", "upgrade")];
    let evil = [&listed[..], &[("origin", "https://evil.test")]].concat();
    assert!(
        who(&a, Method::GET, headers(&[&session], &evil))
            .await
            .is_none()
    );
    let read = headers(&[&session], &[("origin", "https://evil.test")]);
    assert!(who(&a, Method::GET, read).await.is_some());
    let token = format!("Bearer {}", ti.token("k1"));
    let bearer = [
        ("authorization", token.as_str()),
        ("origin", "https://evil.test"),
    ];
    assert!(
        who(&a, Method::GET, headers(&[], &[&ws[..], &bearer].concat()))
            .await
            .is_some()
    );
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
    // Only a POST of this origin signs out, so another site cannot.
    assert_eq!(get(&a, "/auth/logout", &[&session]).await.status(), 405);
    let elsewhere = [("origin", "https://evil.test")];
    let refused = post(&a, "/auth/logout", &[&session], &elsewhere).await;
    assert_eq!(refused.status(), 403);
    assert!(
        who(&a, Method::GET, headers(&[&session], &[]))
            .await
            .is_some()
    );
    let own = [("origin", ORIGIN)];
    let out = post(&a, "/auth/logout", &[&session], &own).await;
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

// Two tabs renew one session with the same refresh token. The issuer
// refuses the second, which must not clear the cookie the first renewed.
#[tokio::test]
async fn a_refused_renewal_keeps_a_session_that_has_not_expired() {
    let ti = TestIssuer::start().await;
    let a = replica(&ti);
    ti.set_lifetime(30);
    let session = sign_in(&ti, &a).await;
    let first = get(&a, "/auth/session", &[&session]).await;
    assert!(set(&first).contains_key(SESSION_COOKIE), "renewed");
    let second = get(&a, "/auth/session", &[&session]).await;
    assert_eq!(second.status(), 200);
    assert!(!set(&second).contains_key(SESSION_COOKIE));
    assert_eq!(body(second).await["sub"], "u1");
}

// A session reports renewBy a minute before its ID token expires and
// renews from then on, so a browser whose clock runs behind still
// renews before its requests are refused.
#[tokio::test]
async fn a_session_reports_renew_by_a_leeway_before_it_expires() {
    let ti = TestIssuer::start().await;
    let a = replica(&ti);
    ti.set_lifetime(300);
    let session = sign_in(&ti, &a).await;
    let r = get(&a, "/auth/session", &[&session]).await;
    assert!(!set(&r).contains_key(SESSION_COOKIE), "not renewed yet");
    let renew_by = body(r).await["renewBy"].as_u64().unwrap();
    let exp = common::now() + 300;
    assert!((exp - RENEW_LEEWAY - 5..=exp - RENEW_LEEWAY).contains(&renew_by));
    ti.set_lifetime(30);
    let short = sign_in(&ti, &a).await;
    let r = get(&a, "/auth/session", &[&short]).await;
    assert_eq!(r.status(), 200);
    assert!(
        set(&r).contains_key(SESSION_COOKIE),
        "renewed within the leeway"
    );
}

// While the issuer cannot be reached, a session past its ID token serves
// API requests too, once /auth/session took the grace.
#[tokio::test]
async fn an_issuer_outage_keeps_a_session_serving_for_the_grace() {
    let ti = TestIssuer::start().await;
    let exported = mfdk_obs::metrics::Registry::new();
    let a = replica_with(&ti, "ns/fn", mfdk_api::series::Auth::register(&exported));
    let grace = || series(&exported, "mfdk_auth_grace_requests_total");
    ti.set_lifetime(-30);
    let stale = sign_in(&ti, &a).await;
    ti.down();
    let r = get(&a, "/auth/session", &[&stale]).await;
    assert_eq!(r.status(), 200);
    let held = set(&r)[SESSION_COOKIE].0.clone();
    assert_eq!(series(&exported, "mfdk_auth_provider_up"), 0.0);
    assert_eq!((grace(), checks(&exported, "session")), (0.0, (0.0, 0.0)));
    assert!(
        who(&a, Method::GET, headers(&[&stale], &[]))
            .await
            .is_none()
    );
    assert_eq!(grace(), 0.0, "refused");
    let p = who(&a, Method::GET, headers(&[&held], &[])).await;
    assert_eq!(p.unwrap().sub, "u1");
    assert_eq!((grace(), checks(&exported, "session")), (1.0, (1.0, 1.0)));
}

// Without a good answer with the issuer's keys for an hour, a sign-in
// answers that the issuer cannot be reached, and a session past its ID
// token serves for the grace. Its refresh token, which serves once, is not
// spent: the session is renewed once the keys are back.
#[tokio::test]
async fn without_the_issuers_keys_no_token_is_spent() {
    let ti = TestIssuer::start().await;
    let a = replica(&ti);
    ti.set_lifetime(-30);
    let session = sign_in(&ti, &a).await;
    ti.empty();
    pass(KEEP * 2).await;
    let (login, callback) = start(&ti, &a, "/ui").await;
    let r = get(&a, &callback, &[&login]).await;
    assert_eq!((r.status().as_u16(), set(&r).len()), (503, 0));
    assert_eq!(body(r).await["code"], "issuer_unreachable");
    let r = get(&a, "/auth/session", &[&session]).await;
    assert_eq!(r.status(), 200);
    let held = set(&r)[SESSION_COOKIE].0.clone();
    let p = who(&a, Method::GET, headers(&[&held], &[])).await;
    assert!(p.is_some(), "the grace");
    ti.up();
    ti.set_lifetime(300);
    ti.set_roles(&["fn-viewer"]);
    pass(REFETCH).await;
    let r = get(&a, "/auth/session", &[&held]).await;
    assert_eq!((r.status().as_u16(), set(&r).len()), (200, 1));
    assert_eq!(body(r).await["role"], "viewer", "renewed");
}

// Sign-ins of strangers, who need no token, ask the issuer for its
// discovery document no more often than its keys are fetched: not at all
// while one is held, and once an interval before the first answer.
#[tokio::test]
async fn sign_ins_in_an_outage_do_not_ask_the_issuer_each() {
    let ti = TestIssuer::start().await;
    let (a, new) = (replica(&ti), replica(&ti));
    sign_in(&ti, &a).await;
    ti.down();
    pass(KEEP * 2).await;
    let token = format!("Bearer {}", ti.token("k1"));
    let bearer = headers(&[], &[("authorization", &token)]);
    assert!(who(&a, Method::GET, bearer).await.is_none());
    for (a, status, asked) in [(&a, 302, 0), (&new, 503, 1)] {
        let before = ti.docs();
        let logins = (0..50).map(|_| get(a, "/auth/login", &[]));
        for r in futures_util::future::join_all(logins).await {
            assert_eq!(r.status(), status);
        }
        assert_eq!(ti.docs() - before, asked);
    }
    ti.up();
    pass(REFETCH).await;
    assert_eq!(get(&new, "/auth/login", &[]).await.status(), 302);
}

// The instance token serves beside sign-in on one instance: its bearer,
// current or previous, is the operator, while a session or an issuer's
// token is its user's.
#[tokio::test]
async fn the_instance_token_serves_beside_sign_in() {
    let ti = TestIssuer::start().await;
    let r = mfdk_obs::metrics::Registry::new();
    let auth = mfdk_api::series::Auth::register(&r);
    let token = StaticToken::new(["machine", "rotated"]).reporting(auth.clone());
    let a = Beside(token, std::sync::Arc::new(replica_with(&ti, "ns/fn", auth)));
    let bearer = |t: String| headers(&[], &[("authorization", &format!("Bearer {t}"))]);
    for t in ["machine", "rotated"] {
        let p = who(&a, Method::POST, bearer(t.into())).await.unwrap();
        assert_eq!(
            (p.sub.as_str(), p.roles),
            ("static-token", vec!["operator".to_owned()])
        );
    }
    let p = who(&a, Method::POST, bearer(ti.token("k1"))).await.unwrap();
    assert_eq!(p.sub, "u1");
    let session = sign_in(&ti, &a).await;
    let p = who(&a, Method::GET, headers(&[&session], &[]))
        .await
        .unwrap();
    assert_eq!(p.sub, "u1");
    assert!(
        who(&a, Method::POST, bearer("other".into()))
            .await
            .is_none()
    );
    // Each credential counts once, under its own method.
    assert_eq!(checks(&r, "token"), (2.0, 1.0));
    let forged = who(&a, Method::POST, bearer("a.b.c".into())).await;
    assert!(forged.is_none());
    assert!(who(&a, Method::POST, HeaderMap::new()).await.is_none());
    assert_eq!(checks(&r, "token"), (2.0, 1.0));
    assert_eq!(checks(&r, "bearer"), (1.0, 1.0));
    assert_eq!(checks(&r, "session"), (1.0, 0.0));
}
