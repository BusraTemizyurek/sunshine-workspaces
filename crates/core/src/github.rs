//! Mints short-lived GitHub App installation tokens per message and revokes
//! them when the message finishes. Revocation is best effort.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use base64::Engine;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use ws_store::js::stringify;

use crate::store::Store;
use crate::time::Clock;
use crate::types::{GithubToken, MessageStatus};
use crate::{err, CoreResult, Ctx, ErrorKind};

#[derive(Debug, Clone, PartialEq)]
pub enum Installation {
    Owner(String),
    Id(f64),
}

/// A GitHub App that mints git, `gh` and Copilot tokens for a namespace. `private_key` is the resolved PEM.
#[derive(Debug, Clone, PartialEq)]
pub struct GithubAppDef {
    pub app_id: f64,
    pub private_key: String,
    pub installation: Installation,
    /// Installation token permissions; `organization_copilot_requests: read` is added
    /// when `copilot` is set and the namespace runs the copilot agent.
    pub permissions: Option<IndexMap<String, String>>,
    /// Whether the token authenticates Copilot CLI too. Only org installations can
    /// carry Copilot requests; with `false` Copilot uses the shared COPILOT_GITHUB_TOKEN.
    pub copilot: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FetchRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FetchResponse {
    pub status: u16,
    pub body: String,
}

/// An HTTP client; injectable for tests. `Err` is a network failure.
pub type Fetch =
    Arc<dyn Fn(FetchRequest) -> BoxFuture<'static, Result<FetchResponse, String>> + Send + Sync>;

pub fn default_fetch() -> Fetch {
    let client = reqwest::Client::new();
    Arc::new(move |req: FetchRequest| {
        let client = client.clone();
        Box::pin(async move {
            let method =
                reqwest::Method::from_bytes(req.method.as_bytes()).map_err(|e| e.to_string())?;
            let mut b = client.request(method, &req.url);
            for (k, v) in &req.headers {
                b = b.header(k, v);
            }
            if let Some(body) = req.body {
                b = b.body(body);
            }
            let res = b.send().await.map_err(|e| e.to_string())?;
            let status = res.status().as_u16();
            let body = res.text().await.map_err(|e| e.to_string())?;
            Ok(FetchResponse { status, body })
        })
    })
}

const JWT_REUSE_MARGIN_S: i64 = 120;
const INSTALLATION_TTL_MS: i64 = 5 * 60_000;

fn b64url(v: &Value) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(stringify(v))
}

fn signing_key(pem: &str) -> Result<rsa::pkcs1v15::SigningKey<sha2::Sha256>, String> {
    use rsa::pkcs1::DecodeRsaPrivateKey;
    use rsa::pkcs8::DecodePrivateKey;
    let key = rsa::RsaPrivateKey::from_pkcs1_pem(pem)
        .or_else(|_| rsa::RsaPrivateKey::from_pkcs8_pem(pem))
        .map_err(|e| format!("invalid private key: {e}"))?;
    Ok(rsa::pkcs1v15::SigningKey::new(key))
}

/// An RS256 app JWT, backdated 60 s for clock drift and valid 9 minutes.
pub fn sign_app_jwt(app_id: f64, private_key: &str, now_s: i64) -> Result<(String, i64), String> {
    use rsa::signature::{SignatureEncoding, Signer};
    let exp = now_s + 540;
    let body = format!(
        "{}.{}",
        b64url(&json!({ "alg": "RS256", "typ": "JWT" })),
        b64url(&json!({ "iat": now_s - 60, "exp": exp, "iss": ws_store::js::num(app_id) })),
    );
    let sig = signing_key(private_key)?
        .try_sign(body.as_bytes())
        .map_err(|e| e.to_string())?;
    let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sig.to_bytes());
    Ok((format!("{body}.{sig}"), exp))
}

/// `encodeURIComponent`.
fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Default)]
struct State {
    jwts: HashMap<String, (String, i64)>,
    installations: HashMap<String, (f64, i64)>,
    /// Tokens handed out, by message id.
    issued: HashMap<String, Vec<String>>,
}

struct Inner {
    store: Store,
    apps: HashMap<String, GithubAppDef>,
    /// Namespaces whose tokens get Copilot access (copilot agent and `app.copilot`).
    copilot: HashSet<String>,
    fetch: Fetch,
    now: Clock,
    api_url: String,
    state: Mutex<State>,
}

#[derive(Clone)]
pub struct Github(Arc<Inner>);

enum Lookup {
    Id(f64),
    Failed(String),
    Missing,
}

impl Github {
    pub fn new(
        store: Store,
        apps: HashMap<String, GithubAppDef>,
        copilot: HashSet<String>,
        fetch: Fetch,
        now: Clock,
        api_url: String,
    ) -> Self {
        Github(Arc::new(Inner {
            store,
            apps,
            copilot,
            fetch,
            now,
            api_url,
            state: Mutex::new(State::default()),
        }))
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        auth: &str,
        body: Option<String>,
    ) -> Result<FetchResponse, String> {
        let mut headers = vec![
            ("accept".into(), "application/vnd.github+json".into()),
            ("authorization".into(), format!("Bearer {auth}")),
            ("user-agent".into(), "workspaces".into()),
            ("x-github-api-version".into(), "2022-11-28".into()),
        ];
        if body.as_deref().is_some_and(|b| !b.is_empty()) {
            headers.push(("content-type".into(), "application/json".into()));
        }
        (self.0.fetch)(FetchRequest {
            method: method.into(),
            url: format!("{}{path}", self.0.api_url),
            headers,
            body,
        })
        .await
    }

    fn jwt_for(&self, ns: &str, app: &GithubAppDef) -> Result<String, String> {
        let now_s = ((self.0.now)() as f64 / 1000.0).floor() as i64;
        let mut st = self.0.state.lock().unwrap();
        if let Some((jwt, exp)) = st.jwts.get(ns) {
            if exp - JWT_REUSE_MARGIN_S > now_s {
                return Ok(jwt.clone());
            }
        }
        let (jwt, exp) = sign_app_jwt(app.app_id, &app.private_key, now_s)?;
        st.jwts.insert(ns.into(), (jwt.clone(), exp));
        Ok(jwt)
    }

    async fn installation_id(&self, jwt: &str, app: &GithubAppDef) -> Result<Lookup, String> {
        let owner = match &app.installation {
            Installation::Id(id) => return Ok(Lookup::Id(*id)),
            Installation::Owner(o) => o,
        };
        let cache_key = format!("{}:{owner}", app.app_id);
        if let Some((id, until)) = self.0.state.lock().unwrap().installations.get(&cache_key) {
            if *until > (self.0.now)() {
                return Ok(Lookup::Id(*id));
            }
        }
        for kind in ["orgs", "users"] {
            let res = self
                .call(
                    "GET",
                    &format!("/{kind}/{}/installation", encode_uri_component(owner)),
                    jwt,
                    None,
                )
                .await?;
            if res.status == 404 {
                continue;
            }
            if !(200..300).contains(&res.status) {
                return Ok(Lookup::Failed(format!(
                    "installation lookup: {}",
                    res.status
                )));
            }
            let v: Value = serde_json::from_str(&res.body).map_err(|e| e.to_string())?;
            let id = v
                .get("id")
                .and_then(Value::as_f64)
                .ok_or("installation lookup: no id")?;
            self.0
                .state
                .lock()
                .unwrap()
                .installations
                .insert(cache_key, (id, (self.0.now)() + INSTALLATION_TTL_MS));
            return Ok(Lookup::Id(id));
        }
        Ok(Lookup::Missing)
    }

    async fn mint(
        &self,
        ns: &str,
        app: &GithubAppDef,
        message_id: &str,
    ) -> Result<CoreResult<GithubToken>, String> {
        let jwt = self.jwt_for(ns, app)?;
        let id = match self.installation_id(&jwt, app).await? {
            Lookup::Missing => {
                return Ok(err(
                    ErrorKind::Unavailable,
                    "GitHub App is not installed for the configured owner",
                ))
            }
            Lookup::Failed(m) => return Ok(err(ErrorKind::Unavailable, format!("GitHub {m}"))),
            Lookup::Id(id) => id,
        };
        let mut permissions = Map::new();
        for (k, v) in app.permissions.iter().flatten() {
            permissions.insert(k.clone(), json!(v));
        }
        let copilot = self.0.copilot.contains(ns);
        if copilot {
            permissions.insert("organization_copilot_requests".into(), json!("read"));
        }
        let body = stringify(&json!({ "permissions": permissions }));
        let res = self
            .call(
                "POST",
                &format!(
                    "/app/installations/{}/access_tokens",
                    ws_store::js::number(id)
                ),
                &jwt,
                Some(body),
            )
            .await?;
        if !(200..300).contains(&res.status) {
            return Ok(err(
                ErrorKind::Unavailable,
                format!("GitHub token mint: {}", res.status),
            ));
        }
        let raw: Value = serde_json::from_str(&res.body).map_err(|e| e.to_string())?;
        let (Some(token), Some(expires_at)) = (
            raw.get("token")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
            raw.get("expires_at")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
        ) else {
            return Err("invalid token response".into());
        };
        self.0
            .state
            .lock()
            .unwrap()
            .issued
            .entry(message_id.into())
            .or_default()
            .push(token.into());
        Ok(Ok(GithubToken {
            token: token.into(),
            expires_at: expires_at.into(),
            copilot,
        }))
    }

    /// A fresh installation token for a running message of `ns`.
    pub async fn token(
        &self,
        _ctx: &Ctx,
        ns: &str,
        key: &str,
        message_id: &str,
    ) -> CoreResult<GithubToken> {
        let Some(app) = self.0.apps.get(ns) else {
            return err(
                ErrorKind::NotFound,
                format!("Namespace '{ns}' has no GitHub App configured"),
            );
        };
        let m = self.0.store.get_message(ns, key, message_id).await?;
        if m.map(|m| m.value.status) != Some(MessageStatus::Running) {
            return err(
                ErrorKind::Conflict,
                format!("Message '{message_id}' is not running"),
            );
        }
        match self.mint(ns, app, message_id).await {
            Ok(r) => r,
            Err(e) => err(ErrorKind::Unavailable, format!("GitHub: {e}")),
        }
    }

    /// A fresh installation token for a workspace's running init command.
    pub async fn init_token(&self, _ctx: &Ctx, ns: &str, key: &str) -> CoreResult<GithubToken> {
        let Some(app) = self.0.apps.get(ns) else {
            return err(
                ErrorKind::NotFound,
                format!("Namespace '{ns}' has no GitHub App configured"),
            );
        };
        let w = self.0.store.get_workspace(ns, key).await?;
        let status = w.and_then(|w| w.value.init.map(|i| i.status));
        if status != Some(crate::types::InitStatus::Running) {
            return err(
                ErrorKind::Conflict,
                format!("Init of '{key}' is not running"),
            );
        }
        match self.mint(ns, app, &init_token_id(ns, key)).await {
            Ok(r) => r,
            Err(e) => err(ErrorKind::Unavailable, format!("GitHub: {e}")),
        }
    }

    /// Revokes every token issued for `message_id`. Never fails.
    pub async fn release(&self, message_id: &str) {
        let tokens = self
            .0
            .state
            .lock()
            .unwrap()
            .issued
            .remove(message_id)
            .unwrap_or_default();
        let revokes = tokens.iter().map(|t| async move {
            matches!(
                self.call("DELETE", "/installation/token", t, None).await,
                Ok(FetchResponse {
                    status: 204 | 401,
                    ..
                })
            )
        });
        futures::future::join_all(revokes).await;
    }
}

/// Tokens minted for a workspace's init are tracked under this id (message ids never start with `init:`).
pub fn init_token_id(ns: &str, key: &str) -> String {
    format!("init:{ns}/{key}")
}
