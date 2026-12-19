//! Bearer tokens verified with the keys of a local issuer over TLS.

mod common;

use common::TestIssuer;
use hyper::{HeaderMap, Method, header};
use mfdk_api::Authenticator;
use mfdk_api::issuer::{Issuer, REFETCH, bearer};
use mfdk_api::oidc::Invalid;

// The keys are fetched once, on first use, and then serve every token.
#[tokio::test]
async fn a_token_verifies_with_the_keys_fetched_on_first_use() {
    let ti = TestIssuer::start().await;
    let issuer = Issuer::new(ti.settings(), &ti.trust).unwrap();
    assert_eq!(ti.fetches(), 0);
    let p = issuer.verify(&ti.token("k1")).await.unwrap();
    assert_eq!(
        (p.sub.as_str(), p.roles),
        ("u1", vec!["operator".to_owned()])
    );
    issuer.verify(&ti.token("k1")).await.unwrap();
    assert_eq!(ti.fetches(), 1);
}

// A new key the issuer publishes is fetched for its first token once
// the interval since the last fetch passed; within it, and for a key
// the issuer never published, nothing is fetched.
#[tokio::test]
async fn a_rotated_key_is_fetched_once_the_interval_passed() {
    let ti = TestIssuer::start().await;
    let issuer = Issuer::new(ti.settings(), &ti.trust).unwrap();
    issuer.verify(&ti.token("k1")).await.unwrap();
    ti.rotate("k2");
    let early = issuer.verify(&ti.token("k2")).await;
    assert_eq!((early, ti.fetches()), (Err(Invalid::UnknownKey), 1));
    tokio::time::sleep(REFETCH).await;
    issuer.verify(&ti.token("k2")).await.unwrap();
    assert_eq!(ti.fetches(), 2);
    ti.unpublished("k3");
    let refused = issuer.verify(&ti.token("k3")).await;
    assert_eq!((refused, ti.fetches()), (Err(Invalid::UnknownKey), 2));
    issuer.verify(&ti.token("k1")).await.unwrap();
}

// While the issuer cannot be reached, the keys held keep verifying.
#[tokio::test]
async fn held_keys_verify_while_the_keys_cannot_be_fetched() {
    let ti = TestIssuer::start().await;
    let issuer = Issuer::new(ti.settings(), &ti.trust).unwrap();
    issuer.verify(&ti.token("k1")).await.unwrap();
    ti.down();
    issuer.verify(&ti.token("k1")).await.unwrap();
}

// An issuer whose certificate chains to no trusted root is not reached.
#[tokio::test]
async fn an_issuer_outside_the_trust_is_not_reached() {
    let ti = TestIssuer::start().await;
    let issuer = Issuer::new(ti.settings(), b"").unwrap();
    let refused = issuer.verify(&ti.token("k1")).await;
    assert_eq!(refused, Err(Invalid::UnknownKey));
    assert_eq!(ti.fetches(), 0);
}

// Only an `Authorization: Bearer` header carries a token.
#[tokio::test]
async fn the_authenticator_reads_a_bearer_header_only() {
    let ti = TestIssuer::start().await;
    let issuer = Issuer::new(ti.settings(), &ti.trust).unwrap();
    let with = |value: String| {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, value.parse().unwrap());
        h
    };
    let token = ti.token("k1");
    let ok = with(format!("bearer {token}"));
    assert_eq!(bearer(&ok), Some(token.as_str()));
    assert!(issuer.principal(&Method::GET, &ok).await.is_some());
    let basic = with(format!("Basic {token}"));
    assert!(issuer.principal(&Method::GET, &basic).await.is_none());
    assert!(
        issuer
            .principal(&Method::GET, &HeaderMap::new())
            .await
            .is_none()
    );
    let forged = with(format!("Bearer {token}x"));
    assert!(issuer.principal(&Method::GET, &forged).await.is_none());
}
