//! The sandbox-group data-plane REST API, mirroring `@azure/containerapps-sandbox`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Method;
use serde_json::{Map, Value};

use ws_azure::{backoff, retry_after, RetryPolicy};

use crate::{
    AcaBoxSettings, AcaClient, AcaDiskImage, AcaError, AcaResult, AcaSandbox, AcaSnapshot,
    TokenCredential,
};

pub const DATA_PLANE_SCOPE: &str = "https://dynamicsessions.io/.default";
pub const API_VERSION: &str = "2026-02-01-preview";

pub fn endpoint_for_region(region: &str) -> String {
    format!("https://management.{region}.azuredevcompute.io")
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Per HTTP request; long-running operations are polled, so none waits long.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

pub struct RestClient {
    http: reqwest::Client,
    base: String,
    credential: Arc<dyn TokenCredential>,
    poll_interval: Duration,
    retry: RetryPolicy,
}

/// How a failed try may be retried.
enum Failure {
    /// Never reached the service (connect error), so any request can be resent.
    Unsent,
    /// Throttled: the service rejected it without acting on it.
    Throttled(Option<Duration>),
    /// 5xx or a timeout: it may have been applied, so only idempotent requests are resent.
    Maybe(Option<Duration>),
    Final,
}

fn labels(v: &Value) -> Map<String, Value> {
    v.get("labels")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn id(v: &Value) -> String {
    v.get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn sandbox(v: &Value) -> AcaSandbox {
    AcaSandbox {
        id: id(v),
        labels: labels(v),
    }
}

fn snapshot(v: &Value) -> AcaSnapshot {
    AcaSnapshot {
        id: id(v),
        labels: labels(v),
    }
}

enum Body {
    None,
    Json(Value),
    Bytes(Vec<u8>),
}

impl RestClient {
    pub fn new(
        settings: &AcaBoxSettings,
        credential: Arc<dyn TokenCredential>,
        poll_interval: Duration,
    ) -> Self {
        let base = format!(
            "{}/subscriptions/{}/resourceGroups/{}/sandboxGroups/{}",
            endpoint_for_region(&settings.region),
            settings.subscription,
            settings.resource_group,
            settings.sandbox_group
        );
        Self::with_base(base, credential, poll_interval, RetryPolicy::default())
    }

    /// A client for the sandbox group at `base` (tests point it at a local server).
    pub fn with_base(
        base: String,
        credential: Arc<dyn TokenCredential>,
        poll_interval: Duration,
        retry: RetryPolicy,
    ) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap_or_default();
        RestClient {
            http,
            base,
            credential,
            poll_interval,
            retry,
        }
    }

    /// Sends with bounded retries. Creates (PUT `/sandboxes`, POST snapshot) aren't
    /// idempotent, so they are only resent when the service can't have acted on them.
    async fn send(
        &self,
        method: Method,
        url: &str,
        query: &[(&str, String)],
        body: Body,
        ok: &[u16],
    ) -> AcaResult<Value> {
        let idempotent = method != Method::POST
            && !(method == Method::PUT
                && url.split('?').next().unwrap_or(url).ends_with("/sandboxes"));
        let mut attempt = 0;
        loop {
            let (res, failure) = self.send_once(method.clone(), url, query, &body, ok).await;
            let wait = match failure {
                Failure::Unsent => Some(None),
                Failure::Throttled(h) => Some(h),
                Failure::Maybe(h) if idempotent => Some(h),
                _ => None,
            };
            attempt += 1;
            match (res, wait) {
                (Err(_), Some(hint)) if attempt < self.retry.attempts => {
                    tokio::time::sleep(backoff(&self.retry, attempt - 1, hint)).await;
                }
                (res, _) => return res,
            }
        }
    }

    async fn send_once(
        &self,
        method: Method,
        url: &str,
        query: &[(&str, String)],
        body: &Body,
        ok: &[u16],
    ) -> (AcaResult<Value>, Failure) {
        let token = match self.credential.token(&[DATA_PLANE_SCOPE]).await {
            Ok(t) => t,
            Err(e) => return (Err(AcaError::msg(e)), Failure::Final),
        };
        let mut req = self
            .http
            .request(method.clone(), url)
            .bearer_auth(token)
            .header("accept", "application/json");
        if !url.contains("api-version=") {
            req = req.query(&[("api-version", API_VERSION)]);
        }
        req = req.query(query);
        req = match body {
            Body::None => req,
            Body::Json(v) => req.json(v),
            Body::Bytes(b) => req
                .header("content-type", "application/octet-stream")
                .body(b.clone()),
        };
        let res = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                let f = if e.is_connect() {
                    Failure::Unsent
                } else if e.is_timeout() {
                    Failure::Maybe(None)
                } else {
                    Failure::Final
                };
                return (Err(AcaError::msg(format!("{method} {url}: {e}"))), f);
            }
        };
        let status = res.status().as_u16();
        let hint = retry_after(res.headers());
        let text = res.text().await.unwrap_or_default();
        if !ok.contains(&status) {
            let failure = match status {
                429 => Failure::Throttled(hint),
                500 | 502 | 503 | 504 => Failure::Maybe(hint),
                _ => Failure::Final,
            };
            let detail = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| {
                    v.pointer("/error/message")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or(text);
            return (
                Err(AcaError {
                    status: Some(status),
                    message: format!("{method} {url}: {status} {detail}"),
                }),
                failure,
            );
        }
        (
            Ok(serde_json::from_str(&text).unwrap_or(Value::Null)),
            Failure::Final,
        )
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn get(&self, path: &str) -> AcaResult<Value> {
        self.send(Method::GET, &self.url(path), &[], Body::None, &[200])
            .await
    }

    /// Follows `nextLink`s and collects every `value` item.
    async fn list(&self, path: &str, query: &[(&str, String)]) -> AcaResult<Vec<Value>> {
        let mut out = Vec::new();
        let mut page = self
            .send(Method::GET, &self.url(path), query, Body::None, &[200])
            .await?;
        loop {
            let items = match &page {
                Value::Array(a) => a.clone(),
                v => v
                    .get("value")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            };
            out.extend(items);
            match page.get("nextLink").and_then(Value::as_str) {
                Some(next) if !next.is_empty() => {
                    page = self
                        .send(Method::GET, next, &[], Body::None, &[200])
                        .await?;
                }
                _ => return Ok(out),
            }
        }
    }

    /// Polls `get` until `done` says so; 404s mean "not visible yet".
    async fn poll<T>(
        &self,
        path: &str,
        done: impl Fn(&Value) -> AcaResult<Option<T>>,
    ) -> AcaResult<T> {
        loop {
            match self.get(path).await {
                Ok(v) => {
                    if let Some(t) = done(&v)? {
                        return Ok(t);
                    }
                }
                Err(e) if e.status == Some(404) => {}
                Err(e) => return Err(e),
            }
            tokio::time::sleep(self.poll_interval).await;
        }
    }

    async fn delete_and_wait(&self, path: &str) -> AcaResult<()> {
        self.send(
            Method::DELETE,
            &self.url(path),
            &[],
            Body::None,
            &[200, 202, 204],
        )
        .await?;
        loop {
            match self.get(path).await {
                Err(e) if e.status == Some(404) => return Ok(()),
                Err(e) => return Err(e),
                Ok(_) => tokio::time::sleep(self.poll_interval).await,
            }
        }
    }
}

fn state_check(v: &Value, what: &str) -> AcaResult<Option<AcaSandbox>> {
    let st = v
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_lowercase();
    match st.as_str() {
        "running" => Ok(Some(sandbox(v))),
        "failed" | "deleting" => Err(AcaError::msg(format!(
            "{what} entered terminal state '{st}'"
        ))),
        _ => Ok(None),
    }
}

#[async_trait]
impl AcaClient for RestClient {
    async fn create_sandbox(&self, body: Value) -> AcaResult<AcaSandbox> {
        let initial = self
            .send(
                Method::PUT,
                &self.url("/sandboxes"),
                &[],
                Body::Json(body),
                &[200, 201],
            )
            .await?;
        if let Some(s) = state_check(&initial, "Sandbox")? {
            return Ok(s);
        }
        let path = format!("/sandboxes/{}", id(&initial));
        self.poll(&path, |v| state_check(v, "Sandbox")).await
    }

    async fn delete_sandbox(&self, id: &str) -> AcaResult<()> {
        self.delete_and_wait(&format!("/sandboxes/{id}")).await
    }

    async fn list_sandboxes(&self, by: &[(&str, &str)]) -> AcaResult<Vec<AcaSandbox>> {
        let mut q = Vec::new();
        if !by.is_empty() {
            q.push((
                "labels",
                by.iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(","),
            ));
        }
        Ok(self
            .list("/sandboxes", &q)
            .await?
            .iter()
            .map(sandbox)
            .collect())
    }

    async fn create_snapshot(&self, sandbox_id: &str, name: &str) -> AcaResult<AcaSnapshot> {
        let body = serde_json::json!({"labels": {"name": name}});
        let initial = self
            .send(
                Method::POST,
                &self.url(&format!("/sandboxes/{sandbox_id}/snapshot")),
                &[],
                Body::Json(body),
                &[200, 201],
            )
            .await?;
        let path = format!("/snapshots/{}", id(&initial));
        self.poll(&path, |v| Ok(Some(snapshot(v)))).await
    }

    async fn get_snapshot(&self, id: &str) -> AcaResult<AcaSnapshot> {
        Ok(snapshot(&self.get(&format!("/snapshots/{id}")).await?))
    }

    async fn list_snapshots(&self) -> AcaResult<Vec<AcaSnapshot>> {
        Ok(self
            .list("/snapshots", &[])
            .await?
            .iter()
            .map(snapshot)
            .collect())
    }

    async fn delete_snapshot(&self, id: &str) -> AcaResult<()> {
        self.delete_and_wait(&format!("/snapshots/{id}")).await
    }

    async fn list_disk_images(&self) -> AcaResult<Vec<AcaDiskImage>> {
        Ok(self
            .list("/diskimages", &[])
            .await?
            .iter()
            .map(|v| AcaDiskImage {
                id: id(v),
                base: v
                    .pointer("/image/base")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                state: v
                    .pointer("/status/state")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
            .collect())
    }

    async fn write_file(
        &self,
        id: &str,
        path: &str,
        content: &str,
        mode: Option<&str>,
        create_dirs: bool,
    ) -> AcaResult<()> {
        let mut q = vec![
            ("path", path.to_string()),
            ("createDirs", create_dirs.to_string()),
        ];
        if let Some(m) = mode {
            q.push(("mode", m.to_string()));
        }
        self.send(
            Method::PUT,
            &self.url(&format!("/sandboxes/{id}/files")),
            &q,
            Body::Bytes(content.as_bytes().to_vec()),
            &[200, 201, 204],
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use axum::http::{Method as M, StatusCode};
    use axum::response::IntoResponse;

    use super::*;

    struct Static;

    #[async_trait]
    impl TokenCredential for Static {
        async fn token(&self, _: &[&str]) -> Result<String, String> {
            Ok("t".into())
        }
    }

    /// Serves `statuses` in order (then 200 `[]`), counting requests.
    async fn serve(statuses: Vec<(u16, Option<&'static str>)>) -> (RestClient, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let app = axum::Router::new().fallback(move |_: M| {
            let n = h.fetch_add(1, Ordering::SeqCst);
            let (status, after) = statuses.get(n).copied().unwrap_or((200, None));
            async move {
                let mut res = (StatusCode::from_u16(status).unwrap(), "[]").into_response();
                if let Some(a) = after {
                    res.headers_mut().insert("retry-after", a.parse().unwrap());
                }
                res
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let retry = RetryPolicy {
            attempts: 3,
            base: Duration::from_millis(1),
            max: Duration::from_millis(5),
        };
        let client = RestClient::with_base(base, Arc::new(Static), Duration::from_millis(1), retry);
        (client, hits)
    }

    #[tokio::test]
    async fn retries_a_throttled_request_after_retry_after() {
        let (client, hits) = serve(vec![(429, Some("1"))]).await;
        let start = Instant::now();
        assert!(client.list_snapshots().await.unwrap().is_empty());
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(start.elapsed() >= Duration::from_secs(1));
    }

    #[tokio::test]
    async fn gives_up_after_bounded_attempts() {
        let (client, hits) = serve(vec![(503, None); 5]).await;
        let e = client.list_snapshots().await.unwrap_err();
        assert_eq!((e.status, hits.load(Ordering::SeqCst)), (Some(503), 3));
    }

    #[tokio::test]
    async fn does_not_resend_a_create_after_a_5xx() {
        let (client, hits) = serve(vec![(500, None)]).await;
        assert!(client.create_sandbox(serde_json::json!({})).await.is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}
