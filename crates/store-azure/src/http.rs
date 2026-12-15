//! One HTTP client for Table and Blob storage: Shared Key or Entra ID auth,
//! timeouts, and bounded retries of throttling and transient failures.

use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use hmac::{Hmac, Mac};
use reqwest::{RequestBuilder, Response};
use sha2::Sha256;
use ws_azure::{backoff, retry_after, RetryPolicy, TokenCredential};

pub const STORAGE_SCOPE: &str = "https://storage.azure.com/.default";
const VERSION: &str = "2021-12-02";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How requests are authorized.
#[derive(Clone)]
pub enum Auth {
    /// Account name and key (connection strings, Azurite).
    SharedKey { account: String, key: Vec<u8> },
    /// Entra ID tokens for `https://storage.azure.com`.
    Token(Arc<dyn TokenCredential>),
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Auth::SharedKey { account, .. } => write!(f, "SharedKey({account})"),
            Auth::Token(_) => write!(f, "Token"),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Service {
    Table,
    Blob,
}

/// A request that failed without a response.
#[derive(Debug)]
pub struct Failure {
    pub message: String,
    /// The service may have applied it (timeout or broken connection after sending).
    pub maybe_applied: bool,
}

pub struct Http {
    client: reqwest::Client,
    auth: Auth,
    retry: RetryPolicy,
}

impl Http {
    pub fn new(auth: Auth) -> Self {
        Http {
            client: reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(REQUEST_TIMEOUT)
                .build()
                .unwrap_or_default(),
            auth,
            retry: RetryPolicy::default(),
        }
    }

    pub fn request(&self, method: reqwest::Method, url: &str) -> RequestBuilder {
        self.client.request(method, url)
    }

    /// Sends `make()`, retrying `429`, connect errors and, when `idempotent`,
    /// `5xx` and timeouts. Any other status is returned to the caller.
    pub async fn send(
        &self,
        service: Service,
        idempotent: bool,
        make: impl Fn() -> RequestBuilder,
    ) -> Result<Response, Failure> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let last = attempt >= self.retry.attempts;
            let req = self.sign(service, make()).await?;
            match self.client.execute(req).await {
                Ok(res) => {
                    let s = res.status().as_u16();
                    let retry = s == 429 || (idempotent && matches!(s, 500 | 502 | 503 | 504));
                    if !retry || last {
                        return Ok(res);
                    }
                    let hint = retry_after(res.headers());
                    tokio::time::sleep(backoff(&self.retry, attempt - 1, hint)).await;
                }
                Err(e) => {
                    let unsent = e.is_connect();
                    if last || !(unsent || (idempotent && e.is_timeout())) {
                        return Err(Failure {
                            message: e.to_string(),
                            maybe_applied: !unsent,
                        });
                    }
                    tokio::time::sleep(backoff(&self.retry, attempt - 1, None)).await;
                }
            }
        }
    }

    async fn sign(
        &self,
        service: Service,
        builder: RequestBuilder,
    ) -> Result<reqwest::Request, Failure> {
        let fail = |message: String| Failure {
            message,
            maybe_applied: false,
        };
        let date = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        let mut req = builder
            .header("x-ms-version", VERSION)
            .header("x-ms-date", &date)
            .build()
            .map_err(|e| fail(e.to_string()))?;
        let value = match &self.auth {
            Auth::Token(cred) => format!(
                "Bearer {}",
                cred.token(&[STORAGE_SCOPE]).await.map_err(fail)?
            ),
            Auth::SharedKey { account, key } => {
                let text = string_to_sign(service, account, &date, &req);
                let mut mac =
                    Hmac::<Sha256>::new_from_slice(key).map_err(|e| fail(e.to_string()))?;
                mac.update(text.as_bytes());
                let scheme = match service {
                    Service::Table => "SharedKeyLite",
                    Service::Blob => "SharedKey",
                };
                format!(
                    "{scheme} {account}:{}",
                    B64.encode(mac.finalize().into_bytes())
                )
            }
        };
        req.headers_mut().insert(
            reqwest::header::AUTHORIZATION,
            value
                .parse()
                .map_err(|_| fail("invalid authorization".into()))?,
        );
        Ok(req)
    }
}

/// The string to sign: Shared Key Lite for Table, Shared Key for Blob.
fn string_to_sign(service: Service, account: &str, date: &str, req: &reqwest::Request) -> String {
    let url = req.url();
    let path = format!("/{account}{}", url.path());
    match service {
        Service::Table => {
            let mut resource = path;
            if let Some((_, comp)) = url.query_pairs().find(|(k, _)| k == "comp") {
                resource.push_str(&format!("?comp={comp}"));
            }
            format!("{date}\n{resource}")
        }
        Service::Blob => {
            let mut params: Vec<(String, String)> = url
                .query_pairs()
                .map(|(k, v)| (k.to_ascii_lowercase(), v.into_owned()))
                .collect();
            params.sort();
            let mut resource = path;
            for (k, v) in params {
                resource.push_str(&format!("\n{k}:{v}"));
            }
            let header = |n: &str| {
                req.headers()
                    .get(n)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string()
            };
            let mut ms: Vec<(String, String)> = req
                .headers()
                .iter()
                .filter(|(n, _)| n.as_str().starts_with("x-ms-"))
                .map(|(n, v)| {
                    (
                        n.as_str().to_string(),
                        v.to_str().unwrap_or("").trim().to_string(),
                    )
                })
                .collect();
            ms.sort();
            let headers: String = ms.iter().map(|(n, v)| format!("{n}:{v}\n")).collect();
            let length = match header("content-length").as_str() {
                "0" => String::new(),
                l => l.to_string(),
            };
            format!(
                "{}\n{}\n{}\n{length}\n{}\n{}\n\n{}\n{}\n{}\n{}\n{}\n{headers}{resource}",
                req.method(),
                header("content-encoding"),
                header("content-language"),
                header("content-md5"),
                header("content-type"),
                header("if-modified-since"),
                header("if-match"),
                header("if-none-match"),
                header("if-unmodified-since"),
                header("range"),
            )
        }
    }
}

/// The response body for an error message.
pub async fn describe(res: Response) -> String {
    let status = res.status();
    let text = res.text().await.unwrap_or_default();
    format!("{status}: {}", text.chars().take(500).collect::<String>())
}
