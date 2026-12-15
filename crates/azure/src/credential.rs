//! Azure AD tokens: managed identity, or a default chain like `DefaultAzureCredential`
//! (environment client secret → workload identity → managed identity → Azure CLI).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Mutex;

#[async_trait]
pub trait TokenCredential: Send + Sync {
    async fn token(&self, scopes: &[&str]) -> Result<String, String>;
}

struct Token {
    value: String,
    expires: Instant,
}

/// One source of tokens; returns the token and its lifetime in seconds.
#[derive(Clone)]
enum Source {
    ClientSecret {
        tenant: String,
        client: String,
        secret: String,
    },
    Workload {
        tenant: String,
        client: String,
        file: String,
    },
    ManagedIdentity {
        client: Option<String>,
    },
    AzureCli,
}

struct Cached {
    sources: Vec<Source>,
    http: reqwest::Client,
    /// Per scope.
    cache: Mutex<HashMap<String, Token>>,
}

/// `clientId` selects a user-assigned managed identity; without it, the default chain.
pub fn credential_for(client_id: Option<String>) -> Arc<dyn TokenCredential> {
    let sources = match client_id {
        Some(c) => vec![Source::ManagedIdentity { client: Some(c) }],
        None => default_chain(),
    };
    Arc::new(Cached {
        sources,
        http: reqwest::Client::new(),
        cache: Mutex::new(HashMap::new()),
    })
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn default_chain() -> Vec<Source> {
    let mut out = Vec::new();
    let (tenant, client) = (env("AZURE_TENANT_ID"), env("AZURE_CLIENT_ID"));
    if let (Some(t), Some(c), Some(s)) = (&tenant, &client, env("AZURE_CLIENT_SECRET")) {
        out.push(Source::ClientSecret {
            tenant: t.clone(),
            client: c.clone(),
            secret: s,
        });
    }
    if let (Some(t), Some(c), Some(f)) = (&tenant, &client, env("AZURE_FEDERATED_TOKEN_FILE")) {
        out.push(Source::Workload {
            tenant: t.clone(),
            client: c.clone(),
            file: f,
        });
    }
    out.push(Source::ManagedIdentity {
        client: client.clone(),
    });
    out.push(Source::AzureCli);
    out
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn lifetime(v: &Value) -> u64 {
    let n = |k: &str| {
        v.get(k).and_then(|x| {
            x.as_u64()
                .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
        })
    };
    if let Some(s) = n("expires_in") {
        return s;
    }
    if let Some(at) = n("expires_on") {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        return at.saturating_sub(now);
    }
    300
}

impl Cached {
    async fn aad(&self, tenant: &str, body: String) -> Result<(String, u64), String> {
        let host = env("AZURE_AUTHORITY_HOST")
            .unwrap_or_else(|| "https://login.microsoftonline.com".into());
        let url = format!("{}/{tenant}/oauth2/v2.0/token", host.trim_end_matches('/'));
        let res = self
            .http
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        parse(res).await
    }

    async fn fetch(&self, src: &Source, scope: &str) -> Result<(String, u64), String> {
        match src {
            Source::ClientSecret {
                tenant,
                client,
                secret,
            } => {
                let body = form(&[
                    ("grant_type", "client_credentials"),
                    ("client_id", client),
                    ("client_secret", secret),
                    ("scope", scope),
                ]);
                self.aad(tenant, body).await
            }
            Source::Workload {
                tenant,
                client,
                file,
            } => {
                let assertion =
                    std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
                let body = form(&[
                    ("grant_type", "client_credentials"),
                    ("client_id", client),
                    (
                        "client_assertion_type",
                        "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
                    ),
                    ("client_assertion", assertion.trim()),
                    ("scope", scope),
                ]);
                self.aad(tenant, body).await
            }
            Source::ManagedIdentity { client } => {
                let resource = scope.trim_end_matches("/.default");
                let mut q = vec![("resource", resource.to_string())];
                if let Some(c) = client {
                    q.push(("client_id", c.clone()));
                }
                let req = match (env("IDENTITY_ENDPOINT"), env("IDENTITY_HEADER")) {
                    (Some(ep), Some(h)) => self
                        .http
                        .get(ep)
                        .query(&[("api-version", "2019-08-01")])
                        .header("X-IDENTITY-HEADER", h),
                    _ => self
                        .http
                        .get("http://169.254.169.254/metadata/identity/oauth2/token")
                        .query(&[("api-version", "2018-02-01")])
                        .header("Metadata", "true")
                        .timeout(Duration::from_secs(3)),
                };
                parse(
                    req.query(&q)
                        .send()
                        .await
                        .map_err(|e| format!("managed identity: {e}"))?,
                )
                .await
            }
            Source::AzureCli => {
                let out = tokio::process::Command::new("az")
                    .args([
                        "account",
                        "get-access-token",
                        "--scope",
                        scope,
                        "-o",
                        "json",
                    ])
                    .output()
                    .await
                    .map_err(|e| format!("az: {e}"))?;
                if !out.status.success() {
                    return Err(format!(
                        "az: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
                let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
                let token = v["accessToken"]
                    .as_str()
                    .ok_or("az: no accessToken")?
                    .to_string();
                Ok((token, lifetime(&v)))
            }
        }
    }
}

async fn parse(res: reqwest::Response) -> Result<(String, u64), String> {
    let status = res.status();
    let v: Value = res.json().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("token request failed: {status} {v}"));
    }
    let token = v["access_token"]
        .as_str()
        .ok_or("no access_token")?
        .to_string();
    Ok((token, lifetime(&v)))
}

#[async_trait]
impl TokenCredential for Cached {
    async fn token(&self, scopes: &[&str]) -> Result<String, String> {
        let scope = *scopes.first().ok_or("no token scope")?;
        let mut cache = self.cache.lock().await;
        if let Some(t) = cache.get(scope).filter(|t| t.expires > Instant::now()) {
            return Ok(t.value.clone());
        }
        let mut errors = Vec::new();
        for src in &self.sources {
            match self.fetch(src, scope).await {
                Ok((value, secs)) => {
                    let expires =
                        Instant::now() + Duration::from_secs(secs.saturating_sub(300).max(30));
                    cache.insert(
                        scope.to_string(),
                        Token {
                            value: value.clone(),
                            expires,
                        },
                    );
                    return Ok(value);
                }
                Err(e) => errors.push(e),
            }
        }
        Err(format!("no Azure credential worked: {}", errors.join("; ")))
    }
}
