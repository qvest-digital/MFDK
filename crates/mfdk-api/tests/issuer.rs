//! Bearer tokens verified with the keys of a local issuer over TLS.

mod common;
mod metrics;

use common::{TestIssuer, pass};
use futures_util::FutureExt;
use hyper::{HeaderMap, Method, header};
use metrics::{checks, series};
use mfdk_api::Authenticator;
use mfdk_api::issuer::{IDLE, Issuer, KEEP, REFETCH, REFRESH, TIMEOUT, bearer};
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
    pass(REFETCH).await;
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

// A key set the issuer answers without a usable key leaves the keys
// held as they are.
#[tokio::test]
async fn a_key_set_without_a_usable_key_keeps_the_keys_held() {
    let ti = TestIssuer::start().await;
    let issuer = Issuer::new(ti.settings(), &ti.trust).unwrap();
    issuer.verify(&ti.token("k1")).await.unwrap();
    ti.empty();
    ti.rotate("k2");
    pass(REFETCH).await;
    let refused = issuer.verify(&ti.token("k2")).await;
    assert_eq!((refused, ti.fetches()), (Err(Invalid::UnknownKey), 2));
    issuer.verify(&ti.token("k1")).await.unwrap();
}

// Requests with a new key that find its fetch under way wait for it, so
// none is refused during a rotation.
#[tokio::test]
async fn requests_with_a_new_key_wait_for_the_one_fetch() {
    let ti = TestIssuer::start().await;
    let issuer = Issuer::new(ti.settings(), &ti.trust).unwrap();
    issuer.verify(&ti.token("k1")).await.unwrap();
    pass(REFETCH).await;
    ti.rotate("k2");
    ti.slow(std::time::Duration::from_millis(300));
    let token = ti.token("k2");
    let all = tokio::join!(
        issuer.verify(&token),
        issuer.verify(&token),
        issuer.verify(&token),
    );
    assert!(all.0.is_ok() && all.1.is_ok() && all.2.is_ok(), "{all:?}");
    assert_eq!(ti.fetches(), 2);
}

// An issuer whose certificate chains to no trusted root is not reached.
#[tokio::test]
async fn an_issuer_outside_the_trust_is_not_reached() {
    let ti = TestIssuer::start().await;
    let issuer = Issuer::new(ti.settings(), b"").unwrap();
    let refused = issuer.verify(&ti.token("k1")).await;
    assert_eq!(refused, Err(Invalid::NoKeys));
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

// Each fetch of the keys counts by its outcome, one the interval holds
// back not at all, and the issuer is up as its last exchange went.
#[tokio::test]
async fn the_series_follow_the_exchanges_with_the_issuer() {
    let ti = TestIssuer::start().await;
    let r = mfdk_obs::metrics::Registry::new();
    let auth = mfdk_api::series::Auth::register(&r);
    let issuer = Issuer::new(ti.settings(), &ti.trust)
        .unwrap()
        .reporting(auth);
    let fetches = || {
        ["ok", "failed"].map(|o| {
            series(
                &r,
                &format!("mfdk_auth_jwks_refresh_total{{outcome=\"{o}\"}}"),
            )
        })
    };
    let up = || series(&r, "mfdk_auth_provider_up");
    assert!(up().is_nan());
    assert_eq!((fetches(), checks(&r, "bearer")), ([0.0, 0.0], (0.0, 0.0)));
    let get = |token: String| {
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        h
    };
    let ok = get(ti.token("k1"));
    assert!(issuer.principal(&Method::GET, &ok).await.is_some());
    assert_eq!((up(), fetches()), (1.0, [1.0, 0.0]));
    ti.rotate("k2");
    let rotated = get(ti.token("k2"));
    ti.down();
    assert!(issuer.principal(&Method::GET, &rotated).await.is_none());
    assert_eq!((up(), fetches()), (1.0, [1.0, 0.0]), "within the interval");
    pass(REFETCH).await;
    assert!(issuer.principal(&Method::GET, &rotated).await.is_none());
    assert_eq!((up(), fetches()), (0.0, [1.0, 1.0]));
    let none = issuer.principal(&Method::GET, &HeaderMap::new()).await;
    assert!(none.is_none());
    assert_eq!(checks(&r, "bearer"), (1.0, 2.0));
}

/// An issuer client and the registry it reports to.
struct Client {
    issuer: Issuer,
    r: mfdk_obs::metrics::Registry,
}

impl Client {
    /// A client that holds the keys of `ti`.
    async fn start(ti: &TestIssuer) -> Client {
        let r = mfdk_obs::metrics::Registry::new();
        let issuer = Issuer::new(ti.settings(), &ti.trust)
            .unwrap()
            .reporting(mfdk_api::series::Auth::register(&r));
        issuer.verify(&ti.token("k1")).await.unwrap();
        Client { issuer, r }
    }

    /// The good answers with the keys and the failed fetches so far.
    fn fetches(&self) -> (f64, f64) {
        let of = |o| {
            let name = format!("mfdk_auth_jwks_refresh_total{{outcome=\"{o}\"}}");
            series(&self.r, &name)
        };
        (of("ok"), of("failed"))
    }

    /// Returns once the fetches ended as `fetches` in all.
    async fn fetched(&self, fetches: (f64, f64)) {
        for _ in 0..1000 {
            if self.fetches() == fetches {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("{:?} fetches, not {fetches:?}", self.fetches());
    }

    async fn verify(&self, token: &str) -> Result<(), Invalid> {
        self.issuer.verify(token).await.map(|_| ())
    }
}

// Keys in use are fetched again: a key the issuer removed is refused from
// that answer on, the one that took its place verifies, and neither the
// request that found the keys old nor one after it waits for the issuer.
#[tokio::test]
async fn a_removed_key_is_refused_once_the_keys_are_fetched_again() {
    let ti = TestIssuer::start().await;
    let c = Client::start(&ti).await;
    let (k1, slow) = (ti.token("k1"), std::time::Duration::from_millis(500));
    ti.rotate("k2");
    ti.remove("k1");
    pass(REFRESH - REFETCH).await;
    c.verify(&k1).await.unwrap();
    pass(REFETCH).await;
    ti.slow(slow);
    let asked = std::time::Instant::now();
    c.verify(&k1).await.unwrap();
    c.verify(&k1).await.unwrap();
    assert!(asked.elapsed() < slow, "waited for the issuer");
    c.fetched((2.0, 0.0)).await;
    assert_eq!(c.verify(&k1).await, Err(Invalid::UnknownKey));
    c.verify(&ti.token("k2")).await.unwrap();
    assert_eq!(ti.fetches(), 2);
}

// Another key under the same id takes the first one's place with the first
// token it signed. Forged tokens cause no fetch within the interval.
#[tokio::test]
async fn a_key_replaced_under_its_id_is_replaced_here() {
    let ti = TestIssuer::start().await;
    let c = Client::start(&ti).await;
    let first = ti.token("k1");
    ti.remove("k1");
    ti.rotate("k1");
    let second = ti.token("k1");
    pass(REFETCH).await;
    c.verify(&second).await.unwrap();
    for _ in 0..20 {
        assert_eq!(c.verify(&first).await, Err(Invalid::Signature));
    }
    assert_eq!(ti.fetches(), 2);
}

// A client that hangs up does not end the fetch its token began: with a
// stranger doing so in each interval, a removed key is still refused and
// the new one taken.
#[tokio::test]
async fn a_fetch_outlives_the_request_that_began_it() {
    let ti = TestIssuer::start().await;
    let c = Client::start(&ti).await;
    let k1 = ti.token("k1");
    ti.unpublished("k3");
    let stranger = ti.token("k3");
    ti.rotate("k2");
    ti.remove("k1");
    ti.slow(std::time::Duration::from_millis(100));
    for good in [2.0, 3.0] {
        pass(REFETCH).await;
        // Polled once, then dropped.
        assert!(c.verify(&stranger).now_or_never().is_none());
        c.fetched((good, 0.0)).await;
        assert_eq!(c.verify(&k1).await, Err(Invalid::UnknownKey));
        c.verify(&ti.token("k2")).await.unwrap();
    }
    assert_eq!(ti.fetches(), 3);
}

// After a pause in which no request had the keys fetched, requests wait
// for one fetch, so none passes on a key removed meanwhile; a malformed
// token causes no more fetches than a good one.
#[tokio::test]
async fn requests_after_a_pause_wait_for_the_one_fetch() {
    assert_eq!(IDLE.as_secs(), 600);
    for age in [IDLE, KEEP - REFETCH] {
        let ti = TestIssuer::start().await;
        let c = Client::start(&ti).await;
        let k1 = ti.token("k1");
        ti.rotate("k2");
        ti.remove("k1");
        ti.slow(std::time::Duration::from_millis(300));
        pass(age).await;
        let all = futures_util::future::join_all((0..50).map(|i| match i % 2 {
            0 => c.verify(&k1),
            _ => c.verify("malformed"),
        }))
        .await;
        assert!(all.iter().all(Result::is_err), "{all:?}");
        assert_eq!(ti.fetches(), 2);
    }
}

// An issuer that does not answer holds up no request while the keys held
// are in use, and past their hour refuses all that wait for it together.
#[tokio::test]
async fn an_issuer_that_hangs_holds_requests_up_once() {
    let ti = TestIssuer::start().await;
    let c = Client::start(&ti).await;
    let token = ti.token("k1");
    ti.slow(TIMEOUT * 10);
    // The second time, IDLE passed since the last good answer, but not
    // since the last fetch.
    for failed in [1.0, 2.0] {
        pass(REFRESH).await;
        let asked = std::time::Instant::now();
        c.verify(&token).await.unwrap();
        assert!(asked.elapsed() < TIMEOUT, "waited for the issuer");
        c.fetched((1.0, failed)).await;
    }
    pass(KEEP).await;
    let asked = std::time::Instant::now();
    let all = futures_util::future::join_all((0..50).map(|_| c.verify(&token))).await;
    assert!(all.iter().all(|r| *r == Err(Invalid::NoKeys)), "{all:?}");
    assert!(asked.elapsed() < TIMEOUT * 2, "waited in turn");
}

// Through an outage, and while the answers hold no key, the keys held
// verify for KEEP after the last good answer, however often a fetch is
// tried; then every token is refused for want of keys, until the issuer
// answers again.
#[tokio::test]
async fn keys_verify_for_an_hour_after_the_last_good_answer() {
    assert_eq!(KEEP.as_secs(), 3600);
    let faults: [fn(&TestIssuer); 2] = [TestIssuer::down, TestIssuer::empty];
    for fault in faults {
        let ti = TestIssuer::start().await;
        let c = Client::start(&ti).await;
        let token = ti.token("k1");
        fault(&ti);
        pass(KEEP / 2).await;
        c.verify(&token).await.unwrap();
        c.fetched((1.0, 1.0)).await;
        c.verify(&token).await.unwrap();
        pass(KEEP / 2 - REFETCH).await;
        c.verify(&token).await.unwrap();
        c.fetched((1.0, 2.0)).await;
        pass(REFETCH).await;
        assert_eq!(c.verify(&token).await, Err(Invalid::NoKeys));
        assert_eq!(c.verify(&token).await, Err(Invalid::NoKeys));
        assert_eq!(c.fetches(), (1.0, 3.0));
        ti.up();
        pass(REFETCH).await;
        c.verify(&token).await.unwrap();
        assert_eq!(c.fetches(), (2.0, 3.0));
    }
}

// A good answer after an outage starts the hour anew.
#[tokio::test]
async fn a_recovered_issuer_starts_the_hour_anew() {
    let ti = TestIssuer::start().await;
    let c = Client::start(&ti).await;
    let token = ti.token("k1");
    ti.down();
    pass(KEEP / 2).await;
    c.verify(&token).await.unwrap();
    c.fetched((1.0, 1.0)).await;
    ti.up();
    pass(REFETCH).await;
    c.verify(&token).await.unwrap();
    c.fetched((2.0, 1.0)).await;
    ti.down();
    pass(KEEP - REFETCH).await;
    c.verify(&token).await.unwrap();
    c.fetched((2.0, 2.0)).await;
    pass(REFETCH * 2).await;
    assert_eq!(c.verify(&token).await, Err(Invalid::NoKeys));
}

// Many requests that find the keys old make one fetch, and so do many
// that find them past their hour, all of which it serves.
#[tokio::test]
async fn many_requests_at_once_make_one_fetch() {
    let ti = TestIssuer::start().await;
    let c = Client::start(&ti).await;
    let token = ti.token("k1");
    ti.slow(std::time::Duration::from_millis(300));
    for (age, fetches) in [(REFRESH, 2), (KEEP * 2, 3)] {
        pass(age).await;
        let all = futures_util::future::join_all((0..50).map(|_| c.verify(&token))).await;
        assert!(all.iter().all(Result::is_ok), "{all:?}");
        c.fetched((f64::from(fetches), 0.0)).await;
        assert_eq!(ti.fetches(), fetches as usize);
    }
}

// Keys the issuer moved to another URL are found through its discovery
// document, read again after the failed fetch.
#[tokio::test]
async fn keys_that_moved_are_found_again() {
    let ti = TestIssuer::start().await;
    let c = Client::start(&ti).await;
    let token = ti.token("k1");
    ti.move_keys();
    pass(REFRESH).await;
    c.verify(&token).await.unwrap();
    c.fetched((1.0, 1.0)).await;
    pass(REFETCH).await;
    c.verify(&token).await.unwrap();
    c.fetched((2.0, 1.0)).await;
}
