//! Web UI sign-in: OIDC authorization code + PKCE, and signed session values.
//! Transport-agnostic: callers carry `LoginState` and sessions in cookies.
//! See `docs/design/auth.md`.

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::auth::{Authenticator, Caller};
use crate::{err, CoreResult, Ctx, ErrorKind};

#[derive(Clone)]
pub struct LoginConfig {
    pub client_id: String,
    /// `None` for public clients (PKCE only).
    pub client_secret: Option<String>,
    /// `<public url>/auth/callback`, registered with the identity provider.
    pub redirect_uri: String,
    pub scopes: String,
}

/// What `/auth/callback` needs from `/auth/login`; kept by the caller (a signed cookie).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoginState {
    pub state: String,
    pub nonce: String,
    pub verifier: String,
    /// Where to go after sign-in; always a local path.
    pub return_to: String,
}

fn random() -> String {
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    B64.encode(b)
}

/// `path` if it is a local path (`/x`, not `//host` or `/\host`), else `/`.
pub fn local_path(path: &str) -> String {
    let ok = path.starts_with('/') && !path.starts_with("//") && !path.starts_with("/\\");
    if ok { path } else { "/" }.into()
}

pub fn form_encode(pairs: &[(&str, &str)]) -> String {
    let mut u = reqwest::Url::parse("http://x/").unwrap();
    u.query_pairs_mut().extend_pairs(pairs);
    u.query().unwrap_or_default().to_string()
}

#[derive(Deserialize)]
struct TokenResponse {
    id_token: Option<String>,
}

impl Authenticator {
    /// The issuer's authorize URL for a new sign-in, and the state to keep until the callback.
    pub async fn begin_login(
        &self,
        _ctx: &Ctx,
        cfg: &LoginConfig,
        return_to: &str,
    ) -> CoreResult<(String, LoginState)> {
        let d = self.discovery().await?;
        let Some(endpoint) = d.authorization_endpoint else {
            return err(
                ErrorKind::Unavailable,
                "OIDC discovery has no authorization_endpoint",
            );
        };
        let st = LoginState {
            state: random(),
            nonce: random(),
            verifier: random(),
            return_to: local_path(return_to),
        };
        let challenge = B64.encode(Sha256::digest(st.verifier.as_bytes()));
        let mut url = reqwest::Url::parse(&endpoint).map_err(|e| crate::CoreError {
            kind: ErrorKind::Unavailable,
            message: format!("authorization_endpoint: {e}"),
        })?;
        url.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("client_id", &cfg.client_id),
            ("redirect_uri", &cfg.redirect_uri),
            ("scope", &cfg.scopes),
            ("state", &st.state),
            ("nonce", &st.nonce),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ]);
        Ok((url.into(), st))
    }

    /// Redeems the callback's `code` and returns the signed-in caller from the ID token.
    pub async fn finish_login(
        &self,
        _ctx: &Ctx,
        cfg: &LoginConfig,
        kept: &LoginState,
        state: &str,
        code: &str,
    ) -> CoreResult<Caller> {
        if state != kept.state {
            return err(ErrorKind::Unauthorized, "Sign-in state mismatch");
        }
        let d = self.discovery().await?;
        let Some(endpoint) = d.token_endpoint else {
            return err(
                ErrorKind::Unavailable,
                "OIDC discovery has no token_endpoint",
            );
        };
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", cfg.redirect_uri.as_str()),
            ("client_id", cfg.client_id.as_str()),
            ("code_verifier", kept.verifier.as_str()),
        ];
        if let Some(secret) = &cfg.client_secret {
            form.push(("client_secret", secret));
        }
        let res: TokenResponse = self.post_form(&endpoint, &form).await?;
        let Some(id_token) = res.id_token else {
            return err(ErrorKind::Unauthorized, "Token response has no id_token");
        };
        self.verify(
            &id_token,
            std::slice::from_ref(&cfg.client_id),
            Some(&kept.nonce),
        )
        .await
    }

    /// Where to send the browser to also end the identity provider session, if it supports that.
    pub async fn logout_url(&self, cfg: &LoginConfig, post_logout: &str) -> Option<String> {
        let endpoint = self.discovery().await.ok()?.end_session_endpoint?;
        let mut url = reqwest::Url::parse(&endpoint).ok()?;
        url.query_pairs_mut().extend_pairs([
            ("client_id", cfg.client_id.as_str()),
            ("post_logout_redirect_uri", post_logout),
        ]);
        Some(url.into())
    }
}

#[derive(Serialize, Deserialize)]
struct Signed<T> {
    v: T,
    exp: i64,
}

fn mac(key: &[u8], data: &str) -> Hmac<Sha256> {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("any key length");
    m.update(data.as_bytes());
    m
}

/// `value` as a tamper-proof string (HMAC-SHA256, not encrypted) valid until `exp_ms`.
pub fn sign<T: Serialize>(key: &[u8], value: &T, exp_ms: i64) -> String {
    let body = B64.encode(
        serde_json::to_vec(&Signed {
            v: value,
            exp: exp_ms,
        })
        .unwrap(),
    );
    let tag = B64.encode(mac(key, &body).finalize().into_bytes());
    format!("{body}.{tag}")
}

/// The value `sign` produced, if the signature matches and it hasn't expired at `now_ms`.
pub fn unsign<T: DeserializeOwned>(key: &[u8], s: &str, now_ms: i64) -> Option<T> {
    let (body, tag) = s.split_once('.')?;
    mac(key, body).verify_slice(&B64.decode(tag).ok()?).ok()?;
    let signed: Signed<T> = serde_json::from_slice(&B64.decode(body).ok()?).ok()?;
    (signed.exp > now_ms).then_some(signed.v)
}

/// The HMAC key for signed values: SHA-256 of `secret`, or random (values die with the process).
pub fn session_key(secret: Option<&str>) -> Vec<u8> {
    match secret {
        Some(s) => Sha256::digest(s.as_bytes()).to_vec(),
        None => {
            let mut b = vec![0u8; 32];
            rand::thread_rng().fill_bytes(&mut b);
            b
        }
    }
}
