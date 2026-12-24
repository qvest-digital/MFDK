//! Bearer access tokens of an OpenID Connect issuer: their signature
//! against the issuer's keys (JWKS), their claims, and the role they
//! carry.
//!
//! ```text
//! header   alg asymmetric, no crit, typ JWT or at+jwt   else algorithm
//! key      by kid, else every key of the alg's type      else unknown_key
//!          no good answer with keys yet, or in an hour    else no_keys
//! claims   no nonce, typ not ID                          else not_access_token
//!          iss equal                                     else issuer
//!          exp, nbf within LEEWAY                        else expired, not_yet_valid
//!          azp the client or an allowed one              -> audience checked if set
//!          else aud holds the aggregator audience        -> no further check
//!          else                                          party
//! role     role claim -> role map, the most powerful
//!          else the default role
//! ```

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use mfdk_replica::entry::Principal;
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey, VerificationAlgorithm};
use serde_json::Value;

/// Seconds a token's `exp` and `nbf` may be off.
pub const LEEWAY: u64 = 60;

/// What a token is checked against.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    /// The `iss` every token carries.
    pub issuer: String,
    /// This function's client id.
    pub client_id: String,
    /// Further clients whose tokens are taken.
    pub allowed_clients: Vec<String>,
    /// The audience of the aggregators' tokens, taken from any client.
    pub aggregator_audience: Option<String>,
    /// An audience every other token's `aud` holds.
    pub audience: Option<String>,
    /// The claim holding the roles, a dotted path to a string or a list.
    pub role_claim: String,
    /// The role each value of the role claim maps to.
    pub role_map: BTreeMap<String, String>,
    /// The role of a token none of whose values maps to a ranked role.
    pub default_role: Option<String>,
}

/// Why a token is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invalid {
    Malformed,
    Algorithm,
    UnknownKey,
    /// The issuer gave no good answer with its keys yet, or none within the
    /// last hour.
    NoKeys,
    Signature,
    NotAccessToken,
    Issuer,
    Expired,
    NotYetValid,
    Party,
    Audience,
}

/// One verifying key of the issuer.
#[derive(Clone, Debug)]
struct Key {
    kid: Option<String>,
    alg: Option<String>,
    material: Material,
}

#[derive(Clone, Debug)]
enum Material {
    Rsa {
        n: Vec<u8>,
        e: Vec<u8>,
    },
    /// An uncompressed point, and the curve's name.
    Ec {
        crv: String,
        point: Vec<u8>,
    },
    Ed25519(Vec<u8>),
}

/// The issuer's verifying keys, from its JWKS document.
#[derive(Clone, Debug, Default)]
pub struct Keys(Vec<Key>);

impl Keys {
    /// Whether no key is held.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The signing keys of a JWKS document. Keys of other types, uses or
    /// algorithms are left out, and so are those whose length, RSA encoding
    /// or `alg` no signature verifies with. Whether a point lies on its
    /// curve is not checked.
    pub fn parse(jwks: &Value) -> Keys {
        let b64 = |v: &Value| v.as_str().and_then(|s| URL_SAFE_NO_PAD.decode(s).ok());
        let keys = jwks["keys"].as_array().into_iter().flatten();
        Keys(
            keys.filter(|k| k["use"].as_str().is_none_or(|u| u == "sig"))
                .filter_map(|k| {
                    let material = match (k["kty"].as_str()?, k["crv"].as_str()) {
                        ("RSA", _) => Material::Rsa {
                            n: b64(&k["n"])?,
                            e: b64(&k["e"])?,
                        },
                        ("EC", Some(crv @ ("P-256" | "P-384"))) => {
                            let mut point = vec![4];
                            point.extend(b64(&k["x"])?);
                            point.extend(b64(&k["y"])?);
                            Material::Ec {
                                crv: crv.to_owned(),
                                point,
                            }
                        }
                        ("OKP", Some("Ed25519")) => Material::Ed25519(b64(&k["x"])?),
                        _ => return None,
                    };
                    let whole = match &material {
                        // 2048 to 8192 bits, neither with a leading zero.
                        Material::Rsa { n, e } => {
                            (256..=1024).contains(&n.len())
                                && n[0] != 0
                                && e.first().is_some_and(|b| *b != 0)
                                && *e != [1]
                        }
                        Material::Ec { crv, point } => {
                            point.len() == if crv == "P-256" { 65 } else { 97 }
                        }
                        Material::Ed25519(x) => x.len() == 32,
                    };
                    let key = Key {
                        kid: k["kid"].as_str().map(str::to_owned),
                        alg: k["alg"].as_str().map(str::to_owned),
                        material,
                    };
                    let signs = |a: &&str| verifies(a, &key, b"", b"").is_some();
                    (whole && ALGORITHMS.iter().any(signs)).then_some(key)
                })
                .collect(),
        )
    }

    /// Whether a key carries `kid`.
    pub fn holds(&self, kid: &str) -> bool {
        self.0.iter().any(|k| k.kid.as_deref() == Some(kid))
    }
}

/// The `kid` a token's header names, if any.
pub fn kid(token: &str) -> Option<String> {
    let header = decode(token.split('.').next()?)?;
    header["kid"].as_str().map(str::to_owned)
}

fn decode(part: &str) -> Option<Value> {
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).ok()?).ok()
}

/// The verification of `alg` with `key`, if the key's type serves it.
fn verifies(alg: &str, key: &Key, message: &[u8], sig: &[u8]) -> Option<bool> {
    if key.alg.as_deref().is_some_and(|a| a != alg) {
        return None;
    }
    let rsa: Option<&'static signature::RsaParameters> = match alg {
        "RS256" => Some(&signature::RSA_PKCS1_2048_8192_SHA256),
        "RS384" => Some(&signature::RSA_PKCS1_2048_8192_SHA384),
        "RS512" => Some(&signature::RSA_PKCS1_2048_8192_SHA512),
        "PS256" => Some(&signature::RSA_PSS_2048_8192_SHA256),
        "PS384" => Some(&signature::RSA_PSS_2048_8192_SHA384),
        "PS512" => Some(&signature::RSA_PSS_2048_8192_SHA512),
        _ => None,
    };
    let other = |a: &'static dyn VerificationAlgorithm, public: &[u8]| {
        UnparsedPublicKey::new(a, public)
            .verify(message, sig)
            .is_ok()
    };
    match (&key.material, rsa, alg) {
        (Material::Rsa { n, e }, Some(params), _) => Some(
            RsaPublicKeyComponents { n, e }
                .verify(params, message, sig)
                .is_ok(),
        ),
        (Material::Ec { crv, point }, None, "ES256") if crv == "P-256" => {
            Some(other(&signature::ECDSA_P256_SHA256_FIXED, point))
        }
        (Material::Ec { crv, point }, None, "ES384") if crv == "P-384" => {
            Some(other(&signature::ECDSA_P384_SHA384_FIXED, point))
        }
        (Material::Ed25519(x), None, "EdDSA" | "Ed25519") => Some(other(&signature::ED25519, x)),
        _ => None,
    }
}

const ALGORITHMS: [&str; 10] = [
    "RS256", "RS384", "RS512", "PS256", "PS384", "PS512", "ES256", "ES384", "EdDSA", "Ed25519",
];

/// The claims of `token` once its header, signature and timing hold, at
/// `now` in Unix seconds.
fn claims(keys: &Keys, token: &str, now: u64) -> Result<Value, Invalid> {
    let mut parts = token.split('.');
    let (Some(h), Some(c), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Invalid::Malformed);
    };
    let header = decode(h).ok_or(Invalid::Malformed)?;
    let claims = decode(c).ok_or(Invalid::Malformed)?;
    let sig = URL_SAFE_NO_PAD.decode(s).map_err(|_| Invalid::Malformed)?;
    let alg = header["alg"].as_str().unwrap_or_default();
    let typ = header["typ"].as_str().map(str::to_ascii_lowercase);
    if !ALGORITHMS.contains(&alg)
        || !header["crit"].is_null()
        || typ.is_some_and(|t| !["jwt", "at+jwt", "application/at+jwt"].contains(&t.as_str()))
    {
        return Err(Invalid::Algorithm);
    }
    let kid = header["kid"].as_str();
    let candidates = keys
        .0
        .iter()
        .filter(|k| kid.is_none() || k.kid.as_deref() == kid);
    let message = &token.as_bytes()[..h.len() + 1 + c.len()];
    let tried: Vec<bool> = candidates
        .filter_map(|k| verifies(alg, k, message, &sig))
        .collect();
    if tried.is_empty() {
        return Err(Invalid::UnknownKey);
    }
    if !tried.contains(&true) {
        return Err(Invalid::Signature);
    }
    let exp = claims["exp"].as_u64().ok_or(Invalid::Malformed)?;
    if now > exp.saturating_add(LEEWAY) {
        return Err(Invalid::Expired);
    }
    if claims["nbf"]
        .as_u64()
        .is_some_and(|nbf| now.saturating_add(LEEWAY) < nbf)
    {
        return Err(Invalid::NotYetValid);
    }
    Ok(claims)
}

/// Whether `aud`, a string or a list, holds `audience`.
fn holds_audience(aud: &Value, audience: &str) -> bool {
    match aud {
        Value::String(a) => a == audience,
        Value::Array(a) => a.iter().any(|a| a == audience),
        _ => false,
    }
}

/// The principal of a bearer `token`, verified with `keys` at `now` in
/// Unix seconds.
pub fn verify(
    settings: &Settings,
    keys: &Keys,
    token: &str,
    now: u64,
) -> Result<Principal, Invalid> {
    let claims = claims(keys, token, now)?;
    if !claims["nonce"].is_null() || claims["typ"] == "ID" {
        return Err(Invalid::NotAccessToken);
    }
    if claims["iss"] != settings.issuer.as_str() {
        return Err(Invalid::Issuer);
    }
    let azp = claims["azp"].as_str().unwrap_or_default();
    let client = !azp.is_empty()
        && (azp == settings.client_id || settings.allowed_clients.iter().any(|c| c == azp));
    let aggregator = settings
        .aggregator_audience
        .as_deref()
        .is_some_and(|a| holds_audience(&claims["aud"], a));
    if !client && !aggregator {
        return Err(Invalid::Party);
    }
    if client
        && let Some(audience) = &settings.audience
        && !holds_audience(&claims["aud"], audience)
    {
        return Err(Invalid::Audience);
    }
    let sub = claims["sub"].as_str().ok_or(Invalid::Malformed)?;
    Ok(Principal {
        iss: settings.issuer.clone(),
        sub: sub.to_owned(),
        client_id: azp.to_owned(),
        roles: roles(settings, &claims),
        ..Principal::default()
    })
}

/// The claims of an ID `token` issued to this client for `nonce`,
/// verified with `keys` at `now` in Unix seconds.
pub fn verify_id(
    settings: &Settings,
    keys: &Keys,
    token: &str,
    nonce: &str,
    now: u64,
) -> Result<Value, Invalid> {
    let claims = claims(keys, token, now)?;
    if claims["iss"] != settings.issuer.as_str() {
        return Err(Invalid::Issuer);
    }
    let azp = claims["azp"].as_str();
    if !holds_audience(&claims["aud"], &settings.client_id)
        || azp.is_some_and(|a| a != settings.client_id)
    {
        return Err(Invalid::Party);
    }
    if claims["nonce"] != nonce || claims["sub"].as_str().is_none() {
        return Err(Invalid::NotAccessToken);
    }
    Ok(claims)
}

/// The ranked roles, least powerful first.
const RANKED: [&str; 3] = ["viewer", "operator", "admin"];

/// The roles the role claim of `claims` maps to: the most powerful ranked
/// one, else the default role, and every unranked one.
pub fn roles(settings: &Settings, claims: &Value) -> Vec<String> {
    let at = settings
        .role_claim
        .split('.')
        .try_fold(claims, |v, name| v.get(name));
    let values: Vec<&str> = match at {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let mapped: Vec<&String> = values
        .iter()
        .filter_map(|v| settings.role_map.get(*v))
        .collect();
    let rank = |r: &str| RANKED.iter().position(|x| *x == r);
    let top = mapped
        .iter()
        .filter_map(|r| rank(r).map(|n| (n, *r)))
        .max()
        .map(|(_, r)| r.clone())
        .or_else(|| settings.default_role.clone());
    let mut roles: Vec<String> = top.into_iter().collect();
    for r in mapped {
        if rank(r).is_none() && !roles.contains(r) {
            roles.push(r.clone());
        }
    }
    roles
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair};
    use serde_json::json;

    const NOW: u64 = 1_800_000_000;

    fn settings() -> Settings {
        Settings {
            issuer: "https://issuer.test".into(),
            client_id: "mfdk".into(),
            role_claim: "roles".into(),
            role_map: [
                ("fn-viewer", "viewer"),
                ("fn-operator", "operator"),
                ("fn-admin", "admin"),
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .into(),
            ..Settings::default()
        }
    }

    fn b64(v: &Value) -> String {
        URL_SAFE_NO_PAD.encode(v.to_string())
    }

    /// An ES256 signer and the JWKS of its public key, as `kid`.
    fn es256(kid: &str) -> (EcdsaKeyPair, Value) {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let point = pair.public_key().as_ref();
        let jwk = json!({
            "kty": "EC", "crv": "P-256", "kid": kid, "use": "sig",
            "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
            "y": URL_SAFE_NO_PAD.encode(&point[33..]),
        });
        (pair, json!({"keys": [jwk]}))
    }

    fn sign(pair: &EcdsaKeyPair, header: &Value, claims: &Value) -> String {
        let input = format!("{}.{}", b64(header), b64(claims));
        let sig = pair.sign(&SystemRandom::new(), input.as_bytes()).unwrap();
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref()))
    }

    fn access() -> Value {
        json!({
            "iss": "https://issuer.test", "sub": "u1", "azp": "mfdk",
            "exp": NOW + 300, "typ": "Bearer", "roles": ["fn-operator"],
        })
    }

    fn header() -> Value {
        json!({"alg": "ES256", "typ": "JWT", "kid": "k1"})
    }

    // A token the issuer signed, of this client, in time, verifies and
    // carries the role its claim maps to.
    #[test]
    fn a_valid_token_names_its_subject_and_role() {
        let (pair, jwks) = es256("k1");
        let token = sign(&pair, &header(), &access());
        let p = verify(&settings(), &Keys::parse(&jwks), &token, NOW).unwrap();
        assert_eq!(
            (p.iss.as_str(), p.sub.as_str()),
            ("https://issuer.test", "u1")
        );
        assert_eq!(
            (p.client_id.as_str(), p.roles),
            ("mfdk", vec!["operator".to_owned()])
        );
    }

    // RS256 is what issuers sign with by default; the fixture holds a
    // token and the public key only.
    #[test]
    fn an_rs256_token_verifies() {
        let fixture: Value = serde_json::from_str(include_str!("../tests/rs256.json")).unwrap();
        let keys = Keys::parse(&fixture["jwks"]);
        let token = fixture["token"].as_str().unwrap();
        let p = verify(&settings(), &keys, token, NOW).unwrap();
        assert_eq!(p.roles, ["operator"]);
        let mut forged = token.to_owned();
        forged.replace_range(forged.len() - 4.., "AAAA");
        assert_eq!(
            verify(&settings(), &keys, &forged, NOW),
            Err(Invalid::Signature)
        );
    }

    #[test]
    fn an_ed25519_token_verifies() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let x = URL_SAFE_NO_PAD.encode(pair.public_key().as_ref());
        let jwks = json!({"keys": [{"kty": "OKP", "crv": "Ed25519", "kid": "e", "x": x}]});
        let input = format!(
            "{}.{}",
            b64(&json!({"alg": "EdDSA", "kid": "e"})),
            b64(&access())
        );
        let sig = URL_SAFE_NO_PAD.encode(pair.sign(input.as_bytes()).as_ref());
        let token = format!("{input}.{sig}");
        assert!(verify(&settings(), &Keys::parse(&jwks), &token, NOW).is_ok());
    }

    /// A change to a token's header and claims.
    type Change = dyn Fn(&mut Value, &mut Value);

    // Each check refuses a token that fails it and only that one.
    #[test]
    fn each_check_refuses_its_token() {
        let (pair, jwks) = es256("k1");
        let keys = Keys::parse(&jwks);
        let s = settings();
        let with = |f: &Change| {
            let (mut h, mut c) = (header(), access());
            f(&mut h, &mut c);
            verify(&s, &keys, &sign(&pair, &h, &c), NOW)
        };
        let cases: [(&str, &Change, Invalid); 13] = [
            (
                "hmac",
                &|h, _| h["alg"] = json!("HS256"),
                Invalid::Algorithm,
            ),
            ("none", &|h, _| h["alg"] = json!("none"), Invalid::Algorithm),
            (
                "crit",
                &|h, _| h["crit"] = json!(["exp"]),
                Invalid::Algorithm,
            ),
            (
                "id typ header",
                &|h, _| h["typ"] = json!("id+jwt"),
                Invalid::Algorithm,
            ),
            (
                "other kid",
                &|h, _| h["kid"] = json!("k2"),
                Invalid::UnknownKey,
            ),
            (
                "nonce",
                &|_, c| c["nonce"] = json!("n"),
                Invalid::NotAccessToken,
            ),
            (
                "id token",
                &|_, c| c["typ"] = json!("ID"),
                Invalid::NotAccessToken,
            ),
            (
                "issuer",
                &|_, c| c["iss"] = json!("https://other.test"),
                Invalid::Issuer,
            ),
            (
                "expired",
                &|_, c| c["exp"] = json!(NOW - LEEWAY - 1),
                Invalid::Expired,
            ),
            (
                "not yet",
                &|_, c| c["nbf"] = json!(NOW + LEEWAY + 1),
                Invalid::NotYetValid,
            ),
            ("no azp", &|_, c| c["azp"] = Value::Null, Invalid::Party),
            (
                "other azp",
                &|_, c| c["azp"] = json!("other"),
                Invalid::Party,
            ),
            ("no exp", &|_, c| c["exp"] = Value::Null, Invalid::Malformed),
        ];
        for (name, f, invalid) in cases {
            assert_eq!(with(f).err(), Some(invalid), "{name}");
        }
        assert!(with(&|_, c| c["exp"] = json!(NOW - LEEWAY)).is_ok());
        assert!(with(&|_, c| c["nbf"] = json!(NOW + LEEWAY)).is_ok());
        assert!(with(&|h, _| h["typ"] = json!("at+jwt")).is_ok());
        let (other, _) = es256("k1");
        let token = sign(&other, &header(), &access());
        assert_eq!(verify(&s, &keys, &token, NOW), Err(Invalid::Signature));
        assert_eq!(verify(&s, &keys, "a.b", NOW), Err(Invalid::Malformed));
    }

    // An allowed client's token is taken, and the audience is checked
    // only once it is set.
    #[test]
    fn a_party_and_an_audience_admit_their_tokens() {
        let (pair, jwks) = es256("k1");
        let keys = Keys::parse(&jwks);
        let mut c = access();
        c["azp"] = json!("bridge");
        let token = sign(&pair, &header(), &c);
        let mut s = settings();
        assert_eq!(verify(&s, &keys, &token, NOW), Err(Invalid::Party));
        s.allowed_clients = vec!["bridge".into()];
        assert!(verify(&s, &keys, &token, NOW).is_ok());
        s.audience = Some("fn".into());
        assert_eq!(verify(&s, &keys, &token, NOW), Err(Invalid::Audience));
        c["aud"] = json!(["account", "fn"]);
        assert!(verify(&s, &keys, &sign(&pair, &header(), &c), NOW).is_ok());
    }

    // An aggregator's token comes from a client no function names; its
    // audience admits it, as the user's.
    #[test]
    fn the_aggregator_audience_admits_any_client() {
        let (pair, jwks) = es256("k1");
        let keys = Keys::parse(&jwks);
        let mut c = access();
        c["azp"] = json!("aggregator-7");
        c["aud"] = json!(["account", "mfdk-aggregators"]);
        let token = sign(&pair, &header(), &c);
        let mut s = settings();
        assert_eq!(verify(&s, &keys, &token, NOW), Err(Invalid::Party));
        s.aggregator_audience = Some("mfdk-aggregators".into());
        s.audience = Some("fn".into());
        let p = verify(&s, &keys, &token, NOW).unwrap();
        assert_eq!(
            (p.sub.as_str(), p.client_id.as_str()),
            ("u1", "aggregator-7")
        );
    }

    // The most powerful mapped role wins; without one the default role
    // applies; an unranked role is kept beside it.
    #[test]
    fn the_role_is_the_most_powerful_mapped_one() {
        let mut s = settings();
        s.role_claim = "organization.acme.realm_access.roles".into();
        s.role_map.insert("fn-preempt".into(), "preempt".into());
        let at =
            |roles: Value| json!({"organization": {"acme": {"realm_access": {"roles": roles}}}});
        let both = at(json!(["fn-viewer", "fn-admin", "fn-operator", "x"]));
        assert_eq!(roles(&s, &both), ["admin"]);
        assert_eq!(roles(&s, &at(json!("fn-viewer"))), ["viewer"]);
        assert_eq!(roles(&s, &at(json!(["x"]))), Vec::<String>::new());
        assert_eq!(roles(&s, &json!({})), Vec::<String>::new());
        let preempt = at(json!(["fn-preempt", "fn-operator"]));
        assert_eq!(roles(&s, &preempt), ["operator", "preempt"]);
        s.default_role = Some("viewer".into());
        assert_eq!(roles(&s, &at(json!(["x"]))), ["viewer"]);
        assert_eq!(roles(&s, &at(json!(["fn-preempt"]))), ["viewer", "preempt"]);
    }

    // An ID token proves a sign-in to this client for this nonce only.
    #[test]
    fn an_id_token_is_checked_for_its_client_and_nonce() {
        let (pair, jwks) = es256("k1");
        let keys = Keys::parse(&jwks);
        let mut c = access();
        c["typ"] = json!("ID");
        c["aud"] = json!("mfdk");
        c["nonce"] = json!("n1");
        let s = settings();
        let token = sign(&pair, &header(), &c);
        assert_eq!(
            verify_id(&s, &keys, &token, "n1", NOW).unwrap()["sub"],
            "u1"
        );
        assert_eq!(
            verify_id(&s, &keys, &token, "n2", NOW),
            Err(Invalid::NotAccessToken)
        );
        assert_eq!(verify(&s, &keys, &token, NOW), Err(Invalid::NotAccessToken));
        c["aud"] = json!("other");
        let token = sign(&pair, &header(), &c);
        assert_eq!(verify_id(&s, &keys, &token, "n1", NOW), Err(Invalid::Party));
    }

    // A key no token verifies with is not held: an answer of such keys alone
    // would take the place of good ones. The good key after it is held.
    #[test]
    fn keys_that_verify_no_token_are_left_out() {
        let bytes = |n: usize| URL_SAFE_NO_PAD.encode(vec![0xff; n]);
        let (n, x32, x48) = (bytes(256), bytes(32), bytes(48));
        let ok = json!({"kty": "EC", "crv": "P-256", "x": x32, "y": x32});
        let held = |k: &Value| Keys::parse(&json!({ "keys": [k, ok] })).0.len();
        for good in [
            json!({"kty": "RSA", "n": n, "e": "AQAB"}),
            json!({"kty": "RSA", "n": bytes(1024), "e": "Aw"}),
            json!({"kty": "RSA", "alg": "PS256", "use": "sig", "n": n, "e": "AQAB"}),
            json!({"kty": "EC", "crv": "P-256", "x": x32, "y": x32}),
            json!({"kty": "EC", "crv": "P-384", "x": x48, "y": x48}),
            json!({"kty": "OKP", "crv": "Ed25519", "x": x32}),
        ] {
            assert_eq!(held(&good), 2, "{good}");
        }
        for bad in [
            json!({"kty": "RSA", "use": "enc", "n": n, "e": "AQAB"}),
            json!({"kty": "RSA", "alg": "RSA-OAEP", "n": n, "e": "AQAB"}),
            json!({"kty": "RSA", "n": bytes(255), "e": "AQAB"}),
            json!({"kty": "RSA", "n": bytes(1025), "e": "AQAB"}),
            json!({"kty": "RSA", "n": URL_SAFE_NO_PAD.encode([0; 256]), "e": "AQAB"}),
            json!({"kty": "RSA", "n": n, "e": ""}),
            json!({"kty": "RSA", "n": n, "e": "AQ"}),
            json!({"kty": "RSA", "n": n, "e": "AAEAAQ"}),
            json!({"kty": "RSA", "alg": "ES256", "n": n, "e": "AQAB"}),
            json!({"kty": "EC", "crv": "P-256", "alg": "RS256", "x": x32, "y": x32}),
            json!({"kty": "EC", "crv": "P-256", "alg": "ES384", "x": x32, "y": x32}),
            json!({"kty": "oct", "k": x32}),
            json!({"kty": "EC", "crv": "P-521", "x": bytes(66), "y": bytes(66)}),
            json!({"kty": "EC", "crv": "P-256", "x": "", "y": ""}),
            json!({"kty": "EC", "crv": "P-384", "x": x32, "y": x32}),
            json!({"kty": "OKP", "crv": "Ed25519", "x": "AA"}),
        ] {
            assert_eq!(held(&bad), 1, "{bad}");
        }
    }
}
