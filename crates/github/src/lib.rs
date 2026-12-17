mod client;
pub mod config;
mod routing;

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;

pub use client::{Github, Workspaces};
pub use routing::branch_key;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Config(String),
    Invalid(&'static str),
    Unauthorized,
    TooLarge,
    Upstream(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(detail) | Self::Upstream(detail) => f.write_str(detail),
            Self::Invalid(detail) => f.write_str(detail),
            Self::Unauthorized => f.write_str("invalid webhook signature"),
            Self::TooLarge => f.write_str("webhook exceeds Workspaces message text limit"),
        }
    }
}

impl std::error::Error for Error {}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Config(_) | Self::Upstream(_) => {
                eprintln!("GitHub integration: {self}");
                StatusCode::BAD_GATEWAY
            }
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        };
        (status, status.canonical_reason().unwrap_or("error")).into_response()
    }
}

pub struct Integration {
    pub config: config::Config,
    pub github: Github,
    pub workspaces: Workspaces,
    pub webhook_secret: String,
}

pub fn router(integration: Integration) -> Router {
    Router::new()
        .route("/health", get(|| async { StatusCode::OK }))
        .route("/webhook", post(webhook))
        .layer(DefaultBodyLimit::max(128 * 1024))
        .with_state(Arc::new(integration))
}

pub fn verify_signature(secret: &[u8], signature: &str, body: &[u8]) -> Result<()> {
    let signature = signature
        .strip_prefix("sha256=")
        .filter(|s| s.len() == 64)
        .and_then(|s| hex::decode(s).ok())
        .ok_or(Error::Unauthorized)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).map_err(|_| Error::Unauthorized)?;
    mac.update(body);
    mac.verify_slice(&signature)
        .map_err(|_| Error::Unauthorized)
}

fn header<'a>(headers: &'a HeaderMap, name: &'static str) -> Result<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.trim().is_empty())
        .ok_or(Error::Invalid("missing or invalid webhook header"))?;
    if values.next().is_some() {
        return Err(Error::Invalid("duplicate webhook header"));
    }
    Ok(value)
}

async fn webhook(
    State(integration): State<Arc<Integration>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode> {
    let signature = header(&headers, "x-hub-signature-256").map_err(|_| Error::Unauthorized)?;
    verify_signature(integration.webhook_secret.as_bytes(), signature, &body)?;
    let delivery = header(&headers, "x-github-delivery")?;
    if delivery.len() > 256 || !delivery.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(Error::Invalid("invalid webhook delivery id"));
    }
    let event = header(&headers, "x-github-event")?;
    let payload: Value =
        serde_json::from_slice(&body).map_err(|_| Error::Invalid("invalid webhook JSON"))?;
    integration.deliver(event, delivery, &payload).await?;
    Ok(StatusCode::NO_CONTENT)
}

impl Integration {
    pub async fn deliver(&self, event: &str, delivery: &str, payload: &Value) -> Result<()> {
        let Some(name) = payload
            .pointer("/repository/full_name")
            .and_then(Value::as_str)
        else {
            return Ok(());
        };
        let Some(repo) = self.config.repo(name) else {
            return Ok(());
        };
        let bot = format!("{}[bot]", self.config.app.slug);
        if payload
            .pointer("/sender/login")
            .and_then(Value::as_str)
            .is_some_and(|login| login.eq_ignore_ascii_case(&bot))
        {
            return Ok(());
        }
        let routes = routing::routes(self, repo, event, payload).await?;
        if routes.is_empty() {
            return Ok(());
        }
        let text = if routes.iter().any(|route| !route.terminate) {
            let text = format!(
                "GitHub event: {event}.{}\nRepository: {name}\nWork on and push $WORKSPACE_BRANCH (or a branch suffixed with /<suffix>); use that head branch when opening PRs so later events return to this workspace.\n\n{}",
                payload.get("action").and_then(Value::as_str).unwrap_or(""),
                serde_json::to_string(payload).map_err(|_| Error::Invalid("invalid event payload"))?
            );
            if text.encode_utf16().count() > 100_000 {
                return Err(Error::TooLarge);
            }
            text
        } else {
            String::new()
        };
        for route in routes {
            if route.terminate {
                self.workspaces
                    .terminate(&repo.namespace, &route.key)
                    .await?;
            } else {
                self.workspaces
                    .deliver(
                        &repo.namespace,
                        &route.key,
                        route
                            .start
                            .then(|| repo.instructions(self.config.instructions.as_deref())),
                        delivery,
                        &text,
                    )
                    .await?;
            }
        }
        Ok(())
    }
}
