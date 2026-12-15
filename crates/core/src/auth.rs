//! API caller authentication: validates OIDC bearer tokens against the issuer's JWKS.
//! Authentication only; a valid token is allowed. See `docs/design/auth.md`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::github::{Fetch, FetchRequest};
use crate::login::form_encode;
use crate::{err, CoreResult, Ctx, ErrorKind};

/// Who called the API, from the token's claims. For audit and display only.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Caller {
    pub sub: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OidcConfig {
    /// Must equal the tokens' `iss`; discovery is `<issuer>/.well-known/openid-configuration`.
    pub issuer: String,
    /// Accepted `aud` values; a token needs one of them.
    pub audiences: Vec<String>,
    /// Clock skew allowed on `exp` and `nbf`.
    pub leeway: Duration,
    /// Minimum time between JWKS refetches triggered by an unknown `kid`.
    pub refetch_after: Duration,
}

impl OidcConfig {
    pub fn new(issuer: impl Into<String>, audiences: Vec<String>) -> Self {
        OidcConfig {
            issuer: issuer.into(),
            audiences,
            leeway: Duration::from_secs(60),
            refetch_after: Duration::from_secs(30),
        }
    }
}

/// The issuer's endpoints, from `/.well-known/openid-configuration`.
#[derive(Debug, Clone, Deserialize)]
pub struct Discovery {
    pub jwks_uri: String,
    #[serde(default)]
    pub authorization_endpoint: Option<String>,
    #[serde(default)]
    pub token_endpoint: Option<String>,
    #[serde(default)]
    pub end_session_endpoint: Option<String>,
}

#[derive(Default)]
struct Keys {
    discovery: Option<Discovery>,
    keys: HashMap<String, (DecodingKey, Option<Algorithm>)>,
    fetched_at: Option<Instant>,
}

/// Validates bearer tokens. Cheap to clone; clones share the key cache.
#[derive(Clone)]
pub struct Authenticator {
    cfg: Arc<OidcConfig>,
    fetch: Fetch,
    keys: Arc<Mutex<Keys>>,
}

const ALGORITHMS: [Algorithm; 7] = [
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
];

pub fn oidc_authenticator(cfg: OidcConfig, fetch: Fetch) -> Authenticator {
    Authenticator {
        cfg: Arc::new(cfg),
        fetch,
        keys: Arc::new(Mutex::new(Keys::default())),
    }
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    oid: Option<String>,
    name: Option<String>,
    nonce: Option<String>,
}

fn unauthorized<T>(message: impl Into<String>) -> CoreResult<T> {
    err(ErrorKind::Unauthorized, message)
}

impl Authenticator {
    /// The caller behind `token` (the bearer credential, without `Bearer `).
    pub async fn authenticate(&self, _ctx: &Ctx, token: Option<&str>) -> CoreResult<Caller> {
        let Some(token) = token.filter(|t| !t.is_empty()) else {
            return unauthorized("Missing bearer token");
        };
        let audiences = self.cfg.audiences.clone();
        self.verify(token, &audiences, None).await
    }

    /// Checks a JWT from the issuer for one of `audiences` (and `nonce`, for ID tokens).
    pub(crate) async fn verify(
        &self,
        token: &str,
        audiences: &[String],
        nonce: Option<&str>,
    ) -> CoreResult<Caller> {
        let Ok(header) = decode_header(token) else {
            return unauthorized("Malformed token");
        };
        if !ALGORITHMS.contains(&header.alg) {
            return unauthorized("Unsupported token algorithm");
        }
        let (key, alg) = self.key_for(header.kid.as_deref()).await?;
        if alg.is_some_and(|a| a != header.alg) {
            return unauthorized("Token algorithm does not match its key");
        }
        let mut v = Validation::new(header.alg);
        v.set_issuer(&[&self.cfg.issuer]);
        v.set_audience(audiences);
        v.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        v.validate_nbf = true;
        v.leeway = self.cfg.leeway.as_secs();
        match decode::<Claims>(token, &key, &v) {
            Ok(d) if nonce.is_some() && d.claims.nonce.as_deref() != nonce => {
                unauthorized("Invalid token: nonce mismatch")
            }
            Ok(d) => Ok(Caller {
                sub: d.claims.sub,
                oid: d.claims.oid,
                name: d.claims.name,
            }),
            Err(e) => unauthorized(format!("Invalid token: {e}")),
        }
    }

    /// The issuer's discovery document, fetched once.
    pub async fn discovery(&self) -> CoreResult<Discovery> {
        let mut keys = self.keys.lock().await;
        self.discover(&mut keys).await
    }

    async fn discover(&self, keys: &mut Keys) -> CoreResult<Discovery> {
        if let Some(d) = &keys.discovery {
            return Ok(d.clone());
        }
        let url = format!(
            "{}/.well-known/openid-configuration",
            self.cfg.issuer.trim_end_matches('/')
        );
        let d: Discovery = self.get_json(&url).await?;
        keys.discovery = Some(d.clone());
        Ok(d)
    }

    /// The signing key for `kid`, refetching the JWKS when the kid is unknown
    /// (key rotation), at most once per `refetch_after`.
    async fn key_for(&self, kid: Option<&str>) -> CoreResult<(DecodingKey, Option<Algorithm>)> {
        let mut keys = self.keys.lock().await;
        if let Some(k) = pick(&keys, kid) {
            return Ok(k);
        }
        let stale = keys
            .fetched_at
            .is_none_or(|t| t.elapsed() >= self.cfg.refetch_after);
        if stale {
            self.refresh(&mut keys).await?;
            if let Some(k) = pick(&keys, kid) {
                return Ok(k);
            }
        }
        unauthorized("Unknown token signing key")
    }

    async fn refresh(&self, keys: &mut Keys) -> CoreResult<()> {
        let jwks_uri = self.discover(keys).await?.jwks_uri;
        let set: JwkSet = self.get_json(&jwks_uri).await?;
        keys.keys = set
            .keys
            .iter()
            .filter_map(|jwk| {
                let key = DecodingKey::from_jwk(jwk).ok()?;
                let alg = jwk
                    .common
                    .key_algorithm
                    .and_then(|a| a.to_string().parse::<Algorithm>().ok());
                Some((jwk.common.key_id.clone().unwrap_or_default(), (key, alg)))
            })
            .collect();
        keys.fetched_at = Some(Instant::now());
        Ok(())
    }

    pub(crate) async fn post_form<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        form: &[(&str, &str)],
    ) -> CoreResult<T> {
        let body = form_encode(form);
        match (self.fetch)(FetchRequest {
            method: "POST".into(),
            url: url.into(),
            headers: vec![
                (
                    "content-type".into(),
                    "application/x-www-form-urlencoded".into(),
                ),
                ("accept".into(), "application/json".into()),
            ],
            body: Some(body),
        })
        .await
        {
            Ok(r) if r.status == 200 => serde_json::from_str(&r.body)
                .or_else(|e| unauthorized(format!("Token response: {e}"))),
            Ok(r) => unauthorized(format!("Token endpoint: HTTP {}", r.status)),
            Err(e) => err(ErrorKind::Unavailable, format!("Token endpoint: {e}")),
        }
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> CoreResult<T> {
        let res = (self.fetch)(FetchRequest {
            method: "GET".into(),
            url: url.into(),
            headers: vec![("accept".into(), "application/json".into())],
            body: None,
        })
        .await;
        let unavailable = |m: String| err(ErrorKind::Unavailable, format!("OIDC {url}: {m}"));
        match res {
            Ok(r) if r.status == 200 => {
                serde_json::from_str(&r.body).or_else(|e| unavailable(e.to_string()))
            }
            Ok(r) => unavailable(format!("HTTP {}", r.status)),
            Err(e) => unavailable(e),
        }
    }
}

/// The key with `kid`, or the only key when the token names none.
fn pick(keys: &Keys, kid: Option<&str>) -> Option<(DecodingKey, Option<Algorithm>)> {
    match kid {
        Some(kid) => keys.keys.get(kid).cloned(),
        None if keys.keys.len() == 1 => keys.keys.values().next().cloned(),
        None => None,
    }
}
