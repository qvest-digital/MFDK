//! A static instance token for machine clients: a bearer equal to the
//! current token or to the previous one, during a rotation, is the
//! operator's.

use hyper::Method;
use mfdk_replica::entry::Principal;
use ring::digest::{SHA256, digest};

use crate::issuer::bearer;
use crate::{Answer, Authenticator, HeaderMap};

/// The subject of a request the static token authenticated.
pub const SUBJECT: &str = "static-token";

/// The role the static token holds.
pub const ROLE: &str = "operator";

pub struct StaticToken(Vec<[u8; 32]>);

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
        )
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
        let p = bearer(headers)
            .filter(|t| self.holds(t))
            .map(|_| Principal {
                sub: SUBJECT.into(),
                roles: vec![ROLE.into()],
                ..Principal::default()
            });
        Box::pin(std::future::ready(p))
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
