//! HTTP layer around `ws-core`: routing, request validation and error mapping.
//! No business logic lives here.

pub mod config;
pub mod login;
pub mod web;
pub mod zod;

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{MatchedPath, Path, RawQuery, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{delete, get, post, put, MethodRouter};
use axum::Router;
use serde::Serialize;
use serde_json::Value;
use ws_core::auth::{Authenticator, Caller};
use ws_core::{Core, CoreError, Ctx, ErrorKind};
use ws_telemetry::Telemetry;
use zod::{Issues, Query};

#[derive(Clone)]
pub struct AppState {
    pub core: Arc<Core>,
    pub telemetry: Telemetry,
    pub web: Option<web::Web>,
    /// Validates API bearer tokens; `None` is auth mode `none`.
    pub auth: Option<Authenticator>,
    /// Web UI sign-in; needs `auth`.
    pub login: Option<login::Login>,
}

impl AppState {
    pub fn new(core: Arc<Core>) -> Self {
        AppState {
            core,
            telemetry: Telemetry::disabled(),
            web: None,
            auth: None,
            login: None,
        }
    }

    /// Runs a core call in a `core.<group>.<fn>` span.
    async fn traced<T>(
        &self,
        name: &str,
        fut: impl std::future::Future<Output = Result<T, CoreError>>,
    ) -> Result<T, CoreError> {
        self.telemetry.trace_core(name, fut).await
    }
}

// ---- responses --------------------------------------------------------------

pub fn problem(status: u16, title: &str, detail: Option<&str>) -> Response {
    let mut body = serde_json::Map::new();
    body.insert("type".into(), "about:blank".into());
    body.insert("title".into(), title.into());
    body.insert("status".into(), status.into());
    if let Some(d) = detail.filter(|d| !d.is_empty()) {
        body.insert("detail".into(), d.into());
    }
    raw(
        status,
        "application/problem+json",
        ws_store::js::stringify(&Value::Object(body)),
    )
}

fn raw(status: u16, content_type: &'static str, body: String) -> Response {
    let mut res = Response::new(Body::from(body));
    *res.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    res.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    res
}

pub fn json<T: Serialize>(status: u16, value: &T) -> Response {
    match serde_json::to_value(value) {
        Ok(v) => raw(status, "application/json", ws_store::js::stringify(&v)),
        Err(_) => internal_error(),
    }
}

fn empty(status: u16) -> Response {
    let mut res = Response::new(Body::empty());
    *res.status_mut() = StatusCode::from_u16(status).unwrap();
    res
}

pub fn not_found() -> Response {
    raw(404, "text/plain; charset=UTF-8", "404 Not Found".into())
}

fn internal_error() -> Response {
    raw(
        500,
        "text/plain; charset=UTF-8",
        "Internal Server Error".into(),
    )
}

pub fn core_error(e: &CoreError) -> Response {
    let status = match e.kind {
        ErrorKind::Conflict => 409,
        ErrorKind::NotFound => 404,
        ErrorKind::Unauthorized => 401,
        ErrorKind::Unavailable => 503,
        ErrorKind::Internal => {
            ws_telemetry::log(ws_telemetry::Level::Error, &e.message, Default::default());
            return internal_error();
        }
    };
    problem(status, e.kind.as_str(), Some(&e.message))
}

fn invalid(detail: &str) -> Response {
    problem(400, "Invalid", Some(detail))
}

fn issues(i: Issues) -> Response {
    invalid(&i.message())
}

fn reply<T: Serialize>(status: u16, r: Result<T, CoreError>) -> Response {
    match r {
        Ok(v) => json(status, &v),
        Err(e) => core_error(&e),
    }
}

pub fn ctx_of(headers: &HeaderMap) -> Ctx {
    let id = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    Ctx::new(id)
}

/// The request's `Ctx`, with the caller the auth middleware put there.
pub struct ReqCtx(pub Ctx);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for ReqCtx {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        let mut ctx = ctx_of(&parts.headers);
        ctx.caller = parts.extensions.get::<Caller>().cloned();
        Ok(ReqCtx(ctx))
    }
}

/// The body as JSON; anything unparseable reads as `{}`.
fn body_json(body: &Bytes) -> Value {
    serde_json::from_slice(body).unwrap_or_else(|_| Value::Object(Default::default()))
}

// ---- public routes (`/api/v1`) ---------------------------------------------

type NsKey = Path<(String, String)>;

async fn list_namespaces(State(s): State<AppState>, c: ReqCtx, RawQuery(q): RawQuery) -> Response {
    let query = match zod::list_query(&Query::parse(q.as_deref())) {
        Ok(q) => q,
        Err(i) => return issues(i),
    };
    reply(
        200,
        s.traced("core.namespaces.list", s.core.namespaces.list(&c.0, &query))
            .await,
    )
}

async fn get_namespace(State(s): State<AppState>, c: ReqCtx, Path(ns): Path<String>) -> Response {
    reply(
        200,
        s.traced("core.namespaces.get", s.core.namespaces.get(&c.0, &ns))
            .await,
    )
}

async fn namespace_metrics(
    State(s): State<AppState>,
    c: ReqCtx,
    Path(ns): Path<String>,
    RawQuery(q): RawQuery,
) -> Response {
    let Some(days) = zod::metrics_days(&Query::parse(q.as_deref())) else {
        return invalid("days must be 7, 30 or 90");
    };
    reply(
        200,
        s.traced(
            "core.metrics.namespace",
            s.core.metrics.namespace(&c.0, &ns, days),
        )
        .await,
    )
}

async fn create_workspace(
    State(s): State<AppState>,
    c: ReqCtx,
    Path((ns, key)): NsKey,
    body: Bytes,
) -> Response {
    if !zod::is_workspace_key(&key) {
        return invalid("Invalid workspace key");
    }
    let input = match zod::create_workspace_body(&body_json(&body)) {
        Ok(b) => b,
        Err(i) => return issues(i),
    };
    reply(
        201,
        s.traced(
            "core.workspaces.create",
            s.core.workspaces.create(&c.0, &ns, &key, input),
        )
        .await,
    )
}

async fn list_workspaces(
    State(s): State<AppState>,
    c: ReqCtx,
    Path(ns): Path<String>,
    RawQuery(q): RawQuery,
) -> Response {
    let query = match zod::workspace_list_query(&Query::parse(q.as_deref())) {
        Ok(q) => q,
        Err(i) => return issues(i),
    };
    reply(
        200,
        s.traced(
            "core.workspaces.list",
            s.core.workspaces.list(&c.0, &ns, query),
        )
        .await,
    )
}

async fn get_workspace(State(s): State<AppState>, c: ReqCtx, Path((ns, key)): NsKey) -> Response {
    reply(
        200,
        s.traced(
            "core.workspaces.get",
            s.core.workspaces.get(&c.0, &ns, &key),
        )
        .await,
    )
}

async fn update_workspace(
    State(s): State<AppState>,
    c: ReqCtx,
    Path((ns, key)): NsKey,
    body: Bytes,
) -> Response {
    let input = match zod::workspace_body(&body_json(&body)) {
        Ok(b) => b,
        Err(i) => return issues(i),
    };
    reply(
        200,
        s.traced(
            "core.workspaces.update",
            s.core.workspaces.update(&c.0, &ns, &key, input),
        )
        .await,
    )
}

async fn terminate_workspace(
    State(s): State<AppState>,
    c: ReqCtx,
    Path((ns, key)): NsKey,
) -> Response {
    reply(
        200,
        s.traced(
            "core.workspaces.terminate",
            s.core.workspaces.terminate(&c.0, &ns, &key),
        )
        .await,
    )
}

async fn workspace_metrics(
    State(s): State<AppState>,
    c: ReqCtx,
    Path((ns, key)): NsKey,
) -> Response {
    reply(
        200,
        s.traced("core.metrics.get", s.core.metrics.get(&c.0, &ns, &key))
            .await,
    )
}

async fn hibernate(State(s): State<AppState>, c: ReqCtx, Path((ns, key)): NsKey) -> Response {
    reply(
        202,
        s.traced(
            "core.lifecycle.hibernate",
            s.core.lifecycle.hibernate(&c.0, &ns, &key),
        )
        .await,
    )
}

async fn resume(State(s): State<AppState>, c: ReqCtx, Path((ns, key)): NsKey) -> Response {
    reply(
        202,
        s.traced(
            "core.lifecycle.resume",
            s.core.lifecycle.resume(&c.0, &ns, &key),
        )
        .await,
    )
}

async fn send_message(
    State(s): State<AppState>,
    c: ReqCtx,
    Path((ns, key)): NsKey,
    body: Bytes,
) -> Response {
    let (text, idempotency_key) = match zod::send_message(&body_json(&body)) {
        Ok(t) => t,
        Err(i) => return issues(i),
    };
    reply(
        201,
        s.traced(
            "core.messages.send",
            s.core
                .messages
                .send_idempotent(&c.0, &ns, &key, &text, idempotency_key.as_deref()),
        )
        .await,
    )
}

async fn list_messages(State(s): State<AppState>, c: ReqCtx, Path((ns, key)): NsKey) -> Response {
    reply(
        200,
        s.traced("core.messages.list", s.core.messages.list(&c.0, &ns, &key))
            .await,
    )
}

async fn session(
    State(s): State<AppState>,
    c: ReqCtx,
    Path((ns, key)): NsKey,
    RawQuery(q): RawQuery,
) -> Response {
    let offset = match zod::session_query(&Query::parse(q.as_deref())) {
        Ok(o) => o,
        Err(i) => return issues(i),
    };
    reply(
        200,
        s.traced(
            "core.messages.session",
            s.core.messages.session(&c.0, &ns, &key, offset),
        )
        .await,
    )
}

/// The OpenAPI 3.1 document for the public API, generated from `@workspaces/contract`.
pub const OPENAPI: &str = include_str!("../../../packages/contract/openapi.json");

/// Scalar's API reference, a pinned version from its CDN, pointed at the spec.
const DOCS_HTML: &str = r#"<!doctype html>
<html>
  <head>
    <title>Workspaces API</title>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
  </head>
  <body>
    <script id="api-reference" data-url="/api/v1/openapi.json"></script>
    <script src="https://cdn.jsdelivr.net/npm/@scalar/api-reference@1.88.1"></script>
  </body>
</html>
"#;

/// The signed-in caller; `null` with auth mode `none`.
async fn me(c: ReqCtx) -> Response {
    json(200, &serde_json::json!({ "user": c.0.caller }))
}

/// The public API routes, one entry per method and path, as `openapi.json` describes them.
fn public_route_table() -> Vec<(Method, String, MethodRouter<AppState>)> {
    let ns = "/api/v1/namespaces/{ns}";
    let ws = "/api/v1/namespaces/{ns}/workspaces/{key}";
    vec![
        (
            Method::GET,
            "/api/v1/namespaces".into(),
            get(list_namespaces),
        ),
        (Method::GET, ns.into(), get(get_namespace)),
        (Method::GET, format!("{ns}/metrics"), get(namespace_metrics)),
        (
            Method::GET,
            format!("{ns}/workspaces"),
            get(list_workspaces),
        ),
        (Method::POST, ws.into(), post(create_workspace)),
        (Method::GET, ws.into(), get(get_workspace)),
        (Method::PUT, ws.into(), put(update_workspace)),
        (Method::DELETE, ws.into(), delete(terminate_workspace)),
        (Method::GET, format!("{ws}/metrics"), get(workspace_metrics)),
        (Method::POST, format!("{ws}/hibernate"), post(hibernate)),
        (Method::POST, format!("{ws}/resume"), post(resume)),
        (Method::POST, format!("{ws}/messages"), post(send_message)),
        (Method::GET, format!("{ws}/messages"), get(list_messages)),
        (Method::GET, format!("{ws}/session"), get(session)),
        (Method::GET, "/api/v1/me".into(), get(me)),
    ]
}

/// The public API, under `/api/v1`, plus its OpenAPI document and docs page.
pub fn public_routes() -> Router<AppState> {
    let router = Router::new()
        .route(
            "/api/v1/openapi.json",
            get(|| async { raw(200, "application/json", OPENAPI.into()) }),
        )
        .route(
            "/api/v1/docs",
            get(|| async { raw(200, "text/html; charset=UTF-8", DOCS_HTML.into()) }),
        );
    public_route_table()
        .into_iter()
        .fold(router, |r, (_, path, handler)| r.route(&path, handler))
}

// ---- internal routes (`/internal/v1`) --------------------------------------

const INTERNAL_PREFIX: &str = "/internal/v1/namespaces/";

fn bearer(h: &HeaderMap) -> Option<&str> {
    h.get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .strip_prefix("Bearer ")
}

/// Checks the box token; every agent host call needs it.
async fn authorize(s: &AppState, h: &HeaderMap, ns: &str, key: &str) -> Result<(), Response> {
    let token = bearer(h);
    s.traced(
        "core.messages.authorize",
        s.core.messages.authorize(&ctx_of(h), ns, key, token),
    )
    .await
    .map_err(|e| core_error(&e))
}

/// `(ns, key)` when `path` is under `/internal/v1/namespaces/:ns/workspaces/:key/`.
fn internal_workspace(path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix(INTERNAL_PREFIX)?;
    let mut parts = rest.splitn(4, '/');
    let ns = parts.next().filter(|s| !s.is_empty())?;
    (parts.next()? == "workspaces").then_some(())?;
    let key = parts.next().filter(|s| !s.is_empty())?;
    parts.next()?;
    Some((web::decode_param(ns), web::decode_param(key)))
}

type NsKeyId = Path<(String, String, String)>;

async fn next_message(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((ns, key)): NsKey,
    RawQuery(q): RawQuery,
) -> Response {
    if let Err(r) = authorize(&s, &h, &ns, &key).await {
        return r;
    }
    let wait = match zod::next_message_query(&Query::parse(q.as_deref())) {
        Ok(w) => w,
        Err(i) => return issues(i),
    };
    let wait_ms = (wait * 1000.0) as u64;
    match s
        .traced(
            "core.messages.next",
            s.core.messages.next(&ctx_of(&h), &ns, &key, wait_ms),
        )
        .await
    {
        Ok(Some(m)) => json(200, &m),
        Ok(None) => empty(204),
        Err(e) => core_error(&e),
    }
}

async fn append_events(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((ns, key)): NsKey,
    body: Bytes,
) -> Response {
    if let Err(r) = authorize(&s, &h, &ns, &key).await {
        return r;
    }
    let lines = match zod::session_events(&body_json(&body)) {
        Ok(l) => l,
        Err(i) => return issues(i),
    };
    reply(
        200,
        s.traced(
            "core.messages.appendEvents",
            s.core
                .messages
                .append_events(&ctx_of(&h), &ns, &key, &lines),
        )
        .await,
    )
}

async fn heartbeat(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((ns, key, id)): NsKeyId,
) -> Response {
    if let Err(r) = authorize(&s, &h, &ns, &key).await {
        return r;
    }
    match s
        .traced(
            "core.messages.heartbeat",
            s.core.messages.heartbeat(&ctx_of(&h), &ns, &key, &id),
        )
        .await
    {
        Ok(_) => empty(204),
        Err(e) => core_error(&e),
    }
}

async fn github_token(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((ns, key, id)): NsKeyId,
) -> Response {
    if let Err(r) = authorize(&s, &h, &ns, &key).await {
        return r;
    }
    match s
        .traced(
            "core.github.token",
            s.core.github.token(&ctx_of(&h), &ns, &key, &id),
        )
        .await
    {
        Ok(t) => {
            let mut res = json(200, &t);
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
        Err(e) => core_error(&e),
    }
}

/// The namespace's agent token for a running message; 404 without one.
async fn agent_token(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((ns, key, id)): NsKeyId,
) -> Response {
    if let Err(r) = authorize(&s, &h, &ns, &key).await {
        return r;
    }
    match s
        .traced(
            "core.agentTokens.token",
            s.core.agent_tokens.token(&ctx_of(&h), &ns, &key, &id),
        )
        .await
    {
        Ok(t) => {
            let mut res = json(200, &t);
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
        Err(e) => core_error(&e),
    }
}

async fn complete(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((ns, key, id)): NsKeyId,
    body: Bytes,
) -> Response {
    if let Err(r) = authorize(&s, &h, &ns, &key).await {
        return r;
    }
    let result = match zod::message_result(&body_json(&body)) {
        Ok(r) => r,
        Err(i) => return issues(i),
    };
    reply(
        200,
        s.traced(
            "core.messages.complete",
            s.core
                .messages
                .complete(&ctx_of(&h), &ns, &key, &id, &result),
        )
        .await,
    )
}

/// The workspace's init command, claimed as running if it was pending; `204` without one.
async fn init_claim(State(s): State<AppState>, h: HeaderMap, Path((ns, key)): NsKey) -> Response {
    if let Err(r) = authorize(&s, &h, &ns, &key).await {
        return r;
    }
    match s
        .traced(
            "core.messages.initClaim",
            s.core.messages.init_claim(&ctx_of(&h), &ns, &key),
        )
        .await
    {
        Ok(Some(c)) => json(200, &c),
        Ok(None) => empty(204),
        Err(e) => core_error(&e),
    }
}

async fn init_output(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((ns, key)): NsKey,
    body: Bytes,
) -> Response {
    if let Err(r) = authorize(&s, &h, &ns, &key).await {
        return r;
    }
    let text = match zod::init_output(&body_json(&body)) {
        Ok(t) => t,
        Err(i) => return issues(i),
    };
    match s
        .traced(
            "core.messages.initOutput",
            s.core.messages.init_output(&ctx_of(&h), &ns, &key, &text),
        )
        .await
    {
        Ok(()) => empty(204),
        Err(e) => core_error(&e),
    }
}

async fn init_result(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((ns, key)): NsKey,
    body: Bytes,
) -> Response {
    if let Err(r) = authorize(&s, &h, &ns, &key).await {
        return r;
    }
    let (error, log_tail) = match zod::init_result(&body_json(&body)) {
        Ok(r) => r,
        Err(i) => return issues(i),
    };
    reply(
        200,
        s.traced(
            "core.messages.initResult",
            s.core
                .messages
                .init_result(&ctx_of(&h), &ns, &key, error, log_tail),
        )
        .await,
    )
}

async fn init_github_token(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((ns, key)): NsKey,
) -> Response {
    if let Err(r) = authorize(&s, &h, &ns, &key).await {
        return r;
    }
    match s
        .traced(
            "core.github.initToken",
            s.core.github.init_token(&ctx_of(&h), &ns, &key),
        )
        .await
    {
        Ok(t) => {
            let mut res = json(200, &t);
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
        Err(e) => core_error(&e),
    }
}

/// Exchanges a box token from before a memory-snapshot resume for a new one.
async fn rotate_token(State(s): State<AppState>, h: HeaderMap, Path((ns, key)): NsKey) -> Response {
    match s
        .traced(
            "core.messages.rotateToken",
            s.core
                .messages
                .rotate_token(&ctx_of(&h), &ns, &key, bearer(&h)),
        )
        .await
    {
        Ok(token) => {
            let mut res = json(200, &serde_json::json!({ "token": token }));
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
        Err(e) => core_error(&e),
    }
}

async fn set_hibernate_hold(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((ns, key)): NsKey,
    body: Bytes,
) -> Response {
    if let Err(r) = authorize(&s, &h, &ns, &key).await {
        return r;
    }
    let reason = match zod::hibernate_hold(&body_json(&body)) {
        Ok(r) => r,
        Err(i) => return issues(i),
    };
    hold(&s, &h, &ns, &key, Some(reason)).await
}

async fn clear_hibernate_hold(
    State(s): State<AppState>,
    h: HeaderMap,
    Path((ns, key)): NsKey,
) -> Response {
    if let Err(r) = authorize(&s, &h, &ns, &key).await {
        return r;
    }
    hold(&s, &h, &ns, &key, None).await
}

async fn hold(
    s: &AppState,
    h: &HeaderMap,
    ns: &str,
    key: &str,
    reason: Option<String>,
) -> Response {
    match s
        .traced(
            "core.messages.holdHibernate",
            s.core.messages.hold_hibernate(&ctx_of(h), ns, key, reason),
        )
        .await
    {
        Ok(()) => empty(204),
        Err(e) => core_error(&e),
    }
}

/// The agent host API, under `/internal/v1`.
pub fn internal_routes() -> Router<AppState> {
    let ws = "/internal/v1/namespaces/{ns}/workspaces/{key}";
    Router::new()
        .route(&format!("{ws}/messages/next"), get(next_message))
        .route(&format!("{ws}/events"), post(append_events))
        .route(&format!("{ws}/messages/{{id}}/heartbeat"), post(heartbeat))
        .route(
            &format!("{ws}/messages/{{id}}/github-token"),
            get(github_token),
        )
        .route(
            &format!("{ws}/messages/{{id}}/agent-token"),
            get(agent_token),
        )
        .route(&format!("{ws}/messages/{{id}}/result"), post(complete))
        .route(&format!("{ws}/token"), post(rotate_token))
        .route(&format!("{ws}/init"), get(init_claim))
        .route(&format!("{ws}/init/output"), post(init_output))
        .route(&format!("{ws}/init/result"), post(init_result))
        .route(&format!("{ws}/init/github-token"), get(init_github_token))
        .route(
            &format!("{ws}/hibernate-hold"),
            put(set_hibernate_hold).delete(clear_hibernate_hold),
        )
}

// ---- assembly ---------------------------------------------------------------

/// Unmatched requests: the box token still guards internal workspace paths,
/// API paths 404, and everything else is the web UI.
async fn fallback(
    State(s): State<AppState>,
    internal: axum::Extension<Internal>,
    req: Request,
) -> Response {
    let path = req.uri().path().to_string();
    if internal.0 .0 {
        if let Some((ns, key)) = internal_workspace(&path) {
            if let Err(r) = authorize(&s, req.headers(), &ns, &key).await {
                return r;
            }
        }
    }
    if path.starts_with("/api/") || path.starts_with("/internal/") {
        return not_found();
    }
    match &s.web {
        Some(w) => w.serve(req.method(), &path),
        None => not_found(),
    }
}

#[derive(Clone, Copy)]
struct Internal(bool);

/// Traces `/api/*` and `/internal/*` requests as server spans.
async fn trace(State(s): State<AppState>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if !(path.starts_with("/api/") || path.starts_with("/internal/")) || !s.telemetry.enabled {
        return next.run(req).await;
    }
    let method = req.method().to_string();
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| hono_route(m.as_str()))
        .unwrap_or_else(|| path.clone());
    let mut out = None;
    let slot = &mut out;
    s.telemetry
        .trace_request(&method, &path, &route, async move {
            let res = next.run(req).await;
            let status = res.status().as_u16();
            *slot = Some(res);
            status
        })
        .await;
    out.unwrap_or_else(internal_error)
}

/// Requires a valid bearer token on the public API when auth is on. The
/// OpenAPI document and docs page, the web UI and `/internal` stay open.
async fn authenticate(State(s): State<AppState>, mut req: Request, next: Next) -> Response {
    let Some(auth) = &s.auth else {
        return next.run(req).await;
    };
    let path = req.uri().path().to_string();
    if !path.starts_with("/api/") || path == "/api/v1/openapi.json" || path == "/api/v1/docs" {
        return next.run(req).await;
    }
    let session = match (&s.login, bearer(req.headers())) {
        (Some(l), None) => login::session_caller(l, req.headers()),
        _ => None,
    };
    if let Some(caller) = session {
        // Cross-site forms can't set custom headers, so this blocks CSRF on cookie sessions.
        if !is_get(req.method()) && !req.headers().contains_key("x-requested-with") {
            return problem(
                403,
                "Forbidden",
                Some("Cookie-authenticated requests need an X-Requested-With header"),
            );
        }
        req.extensions_mut().insert(caller);
        return next.run(req).await;
    }
    let ctx = ctx_of(req.headers());
    match s
        .traced(
            "core.auth.authenticate",
            auth.authenticate(&ctx, bearer(req.headers())),
        )
        .await
    {
        Ok(caller) => {
            req.extensions_mut().insert(caller);
            next.run(req).await
        }
        Err(e) => {
            let mut res = core_error(&e);
            if e.kind == ErrorKind::Unauthorized {
                res.headers_mut()
                    .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            }
            res
        }
    }
}

/// `/a/{b}` as Hono writes routes: `/a/:b`.
fn hono_route(axum: &str) -> String {
    let re = regex::Regex::new(r"\{([^}]+)\}").unwrap();
    re.replace_all(axum, ":$1").into_owned()
}

/// The public listener: the public API, the internal API when it shares the
/// listener, and the web UI.
pub fn build_app(state: AppState, with_internal: bool) -> Router {
    let mut router = public_routes().merge(login::login_routes());
    if with_internal {
        router = router.merge(internal_routes());
    }
    finish(router, state, with_internal)
}

/// The internal listener, when boxes reach the service on another address.
pub fn build_internal_app(mut state: AppState) -> Router {
    state.web = None;
    finish(internal_routes(), state, true)
}

fn finish(router: Router<AppState>, state: AppState, internal: bool) -> Router {
    router
        .fallback(fallback)
        .method_not_allowed_fallback(fallback)
        .layer(middleware::from_fn_with_state(state.clone(), authenticate))
        .layer(middleware::from_fn_with_state(state.clone(), trace))
        .layer(axum::Extension(Internal(internal)))
        .layer(middleware::map_response(default_content_type))
        .with_state(state)
}

/// Like `@hono/node-server`, every response without a content type gets `text/plain`.
async fn default_content_type(mut res: Response) -> Response {
    res.headers_mut()
        .entry(axum::http::header::CONTENT_TYPE)
        .or_insert(axum::http::HeaderValue::from_static(
            "text/plain; charset=UTF-8",
        ));
    res
}

/// Normalizes a method for the web fallback.
pub fn is_get(m: &Method) -> bool {
    m == Method::GET || m == Method::HEAD
}

#[cfg(test)]
mod tests;

pub use web::Web;
