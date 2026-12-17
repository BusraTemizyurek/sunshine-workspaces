use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use reqwest::{Client, Method, StatusCode, Url};
use serde_json::{json, Value};

use crate::{Error, Result};

fn client() -> Result<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| Error::Config("failed to build HTTP client".into()))
}

fn base_url(base: &str) -> Result<Url> {
    let mut url = Url::parse(base).map_err(|_| Error::Config("invalid API URL".into()))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::Config(
            "API URL must be an HTTP(S) base URL without credentials/query/fragment".into(),
        ));
    }
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url)
}

fn endpoint(base: &Url, segments: &[&str]) -> Url {
    let mut url = base.clone();
    url.path_segments_mut()
        .expect("validated HTTP URL")
        .pop_if_empty()
        .extend(segments);
    url
}

async fn send(request: reqwest::RequestBuilder, operation: &str) -> Result<reqwest::Response> {
    request
        .send()
        .await
        .map_err(|_| Error::Upstream(format!("{operation}: network request failed")))
}

fn unexpected(operation: &str, status: StatusCode) -> Error {
    Error::Upstream(format!("{operation}: unexpected HTTP {status}"))
}

pub struct Workspaces {
    client: Client,
    base: Url,
    token: Option<String>,
}

impl Workspaces {
    pub fn new(base: &str, token: Option<String>) -> Result<Self> {
        if token.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return Err(Error::Config(
                "WORKSPACES_API_TOKEN must not be empty".into(),
            ));
        }
        Ok(Self {
            client: client()?,
            base: base_url(base)?,
            token,
        })
    }

    fn request(
        &self,
        method: Method,
        namespace: &str,
        key: &str,
        message: bool,
    ) -> reqwest::RequestBuilder {
        let mut segments = vec!["api", "v1", "namespaces", namespace, "workspaces", key];
        if message {
            segments.push("messages");
        }
        let request = self.client.request(method, endpoint(&self.base, &segments));
        match &self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    pub async fn deliver(
        &self,
        namespace: &str,
        key: &str,
        start: Option<&str>,
        delivery: &str,
        text: &str,
    ) -> Result<()> {
        if let Some(instructions) = start {
            let response = send(
                self.request(Method::POST, namespace, key, false)
                    .json(&json!({"instructions": instructions})),
                "create workspace",
            )
            .await?;
            if !matches!(
                response.status(),
                StatusCode::CREATED | StatusCode::CONFLICT
            ) {
                return Err(unexpected("create workspace", response.status()));
            }
        }
        let response = send(
            self.request(Method::POST, namespace, key, true)
                .json(&json!({"text": text, "idempotencyKey": delivery})),
            "post message",
        )
        .await?;
        match response.status() {
            StatusCode::OK | StatusCode::CREATED | StatusCode::CONFLICT => Ok(()),
            StatusCode::NOT_FOUND if start.is_none() => Ok(()),
            status => Err(unexpected("post message", status)),
        }
    }

    pub async fn terminate(&self, namespace: &str, key: &str) -> Result<()> {
        let response = send(
            self.request(Method::DELETE, namespace, key, false),
            "terminate workspace",
        )
        .await?;
        match response.status() {
            StatusCode::OK | StatusCode::NOT_FOUND | StatusCode::CONFLICT => Ok(()),
            status => Err(unexpected("terminate workspace", status)),
        }
    }
}

pub struct Github {
    client: Client,
    base: Url,
    app_id: u64,
    key: EncodingKey,
}

impl Github {
    pub fn new(base: &str, app_id: u64, pem: &str) -> Result<Self> {
        Ok(Self {
            client: client()?,
            base: base_url(base)?,
            app_id,
            key: EncodingKey::from_rsa_pem(pem.as_bytes())
                .map_err(|_| Error::Config("app.privateKey must be an RSA PEM".into()))?,
        })
    }

    fn jwt(&self) -> Result<String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Config("system clock predates UNIX epoch".into()))?
            .as_secs();
        encode(
            &Header::new(Algorithm::RS256),
            &json!({"iss": self.app_id.to_string(), "iat": now.saturating_sub(60), "exp": now + 540}),
            &self.key,
        )
        .map_err(|_| Error::Config("could not sign GitHub App JWT".into()))
    }

    async fn call(
        &self,
        method: Method,
        segments: &[&str],
        token: &str,
        query: &[(&str, String)],
    ) -> Result<Value> {
        let response = send(
            self.client
                .request(method, endpoint(&self.base, segments))
                .bearer_auth(token)
                .header("Accept", "application/vnd.github+json")
                .header("User-Agent", "workspaces-github")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .query(query),
            "GitHub API",
        )
        .await?;
        if !response.status().is_success() {
            return Err(unexpected("GitHub API", response.status()));
        }
        response
            .json()
            .await
            .map_err(|_| Error::Upstream("GitHub API: invalid JSON response".into()))
    }

    pub async fn token(&self, repo: &str) -> Result<String> {
        let (owner, name) = repo
            .split_once('/')
            .ok_or(Error::Invalid("invalid repository"))?;
        let jwt = self.jwt()?;
        let installation = self
            .call(
                Method::GET,
                &["repos", owner, name, "installation"],
                &jwt,
                &[],
            )
            .await?;
        let id = installation
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| Error::Upstream("GitHub installation response has no id".into()))?;
        let token = self
            .call(
                Method::POST,
                &["app", "installations", &id.to_string(), "access_tokens"],
                &jwt,
                &[],
            )
            .await?;
        token
            .get("token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .ok_or_else(|| Error::Upstream("GitHub installation response has no token".into()))
    }

    pub async fn head_ref(&self, repo: &str, number: u64, token: &str) -> Result<String> {
        let (owner, name) = repo
            .split_once('/')
            .ok_or(Error::Invalid("invalid repository"))?;
        let pr = self
            .call(
                Method::GET,
                &["repos", owner, name, "pulls", &number.to_string()],
                token,
                &[],
            )
            .await?;
        pr.pointer("/head/ref")
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| Error::Upstream("GitHub pull response has no head.ref".into()))
    }

    pub async fn associated_prs(&self, repo: &str, sha: &str, token: &str) -> Result<Vec<u64>> {
        let (owner, name) = repo
            .split_once('/')
            .ok_or(Error::Invalid("invalid repository"))?;
        let mut numbers = Vec::new();
        let mut page = 1u64;
        loop {
            let response = self
                .call(
                    Method::GET,
                    &["repos", owner, name, "commits", sha, "pulls"],
                    token,
                    &[("per_page", "100".into()), ("page", page.to_string())],
                )
                .await?;
            let prs = response.as_array().ok_or_else(|| {
                Error::Upstream("GitHub associated PRs response is not an array".into())
            })?;
            for pr in prs {
                numbers.push(
                    pr.get("number")
                        .and_then(Value::as_u64)
                        .filter(|n| *n > 0)
                        .ok_or_else(|| {
                            Error::Upstream("GitHub associated PR response has no number".into())
                        })?,
                );
            }
            if prs.len() < 100 {
                break;
            }
            page += 1;
        }
        Ok(numbers)
    }
}
