//! A static instance token for machine clients: a bearer equal to the
//! current token or to the previous one, during a rotation, is the
//! operator's.

use http_body_util::Full;
use hyper::body::Bytes;
use hyper::{Method, Response, Uri};
use mfdk_replica::entry::Principal;
use ring::digest::{SHA256, digest};

use crate::issuer::bearer;
use crate::series::Auth;
use crate::{Answer, Authenticate, Authenticator, HeaderMap};

/// The subject of a request the static token authenticated.
pub const SUBJECT: &str = "static-token";

/// The role the static token holds.
pub const ROLE: &str = "operator";

pub struct StaticToken(Vec<[u8; 32]>, Auth);

fn sha256(s: &str) -> [u8; 32] {
    let mut d = [0; 32];
    d.copy_from_slice(digest(&SHA256, s.as_bytes()).as_ref());
    d
}

impl StaticToken {
    /// Takes `tokens`; an empty one is left out.
    pub fn new<'a>(tokens: impl IntoIterator<Item = &'a str>) -> StaticToken {
        StaticToken(
            tokens
                .into_iter()
                .filter(|t| !t.is_empty())
                .map(sha256)
                .collect(),
            Auth::default(),
        )
    }

    /// Reports to `series`.
    pub fn reporting(mut self, series: Auth) -> StaticToken {
        self.1 = series;
        self
    }

    /// Whether `token` is one of the tokens, compared by digest in a time
    /// that does not depend on where they differ.
    pub fn holds(&self, token: &str) -> bool {
        let d = sha256(token);
        self.0.iter().fold(false, |found, t| {
            found | (t.iter().zip(&d).fold(0, |x, (a, b)| x | (a ^ b)) == 0)
        })
    }
}

impl Authenticator for StaticToken {
    fn principal<'a>(
        &'a self,
        _: &'a Method,
        headers: &'a HeaderMap,
    ) -> Answer<'a, Option<Principal>> {
        let held = bearer(headers).map(|t| self.holds(t));
        if let Some(held) = held {
            self.1.token.count(held);
        }
        let p = held.filter(|held| *held).map(|_| Principal {
            sub: SUBJECT.into(),
            roles: vec![ROLE.into()],
            ..Principal::default()
        });
        Box::pin(std::future::ready(p))
    }
}

/// The static token beside another authenticator: a bearer the token
/// holds is the operator's, and one that is no JWT is refused as a static
/// token; every other request, and sign-in, is the other's.
pub struct Beside(pub StaticToken, pub Authenticate);

impl Authenticator for Beside {
    fn principal<'a>(
        &'a self,
        method: &'a Method,
        headers: &'a HeaderMap,
    ) -> Answer<'a, Option<Principal>> {
        // A JWT in the compact form has two dots (RFC 7519, section 3).
        let jwt = |t: &str| t.matches('.').count() == 2;
        match bearer(headers).is_some_and(|t| self.0.holds(t) || !jwt(t)) {
            true => self.0.principal(method, headers),
            false => self.1.principal(method, headers),
        }
    }

    fn sign_in<'a>(
        &'a self,
        method: &'a Method,
        uri: &'a Uri,
        headers: &'a HeaderMap,
    ) -> Option<Answer<'a, Response<Full<Bytes>>>> {
        self.1.sign_in(method, uri, headers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::header;

    fn with(value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, value.parse().unwrap());
        h
    }

    // Both tokens of a rotation are taken, as the operator; nothing else
    // is, an empty token included.
    #[tokio::test]
    async fn the_current_and_previous_token_are_the_operator() {
        let t = StaticToken::new(["now-token", "", "old-token"]);
        for token in ["now-token", "old-token"] {
            let p = t
                .principal(&Method::POST, &with(&format!("Bearer {token}")))
                .await;
            assert_eq!(p.map(|p| p.roles), Some(vec!["operator".to_owned()]));
        }
        for value in ["Bearer other", "Bearer ", "Basic now-token"] {
            assert!(
                t.principal(&Method::POST, &with(value)).await.is_none(),
                "{value}"
            );
        }
        assert!(t.principal(&Method::GET, &HeaderMap::new()).await.is_none());
    }
}
