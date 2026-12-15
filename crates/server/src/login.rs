//! Web UI sign-in routes (`/auth/*`) and the session cookie. The OIDC flow
//! itself is in `ws_core::login`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use ws_core::auth::Caller;
use ws_core::login::{sign, unsign, LoginConfig, LoginState};

use crate::{core_error, ctx_of, problem, AppState};

const SESSION: &str = "ws_session";
const LOGIN: &str = "ws_login";
const SESSION_TTL_S: i64 = 12 * 3600;
const LOGIN_TTL_S: i64 = 600;

/// Web UI sign-in settings; present when `WORKSPACES_OIDC_CLIENT_ID` is set.
#[derive(Clone)]
pub struct Login {
    pub cfg: LoginConfig,
    /// HMAC key for the session and sign-in cookies.
    pub key: Arc<Vec<u8>>,
    /// The service's browser-facing URL, without a trailing slash.
    pub public_url: String,
}

impl Login {
    fn secure(&self) -> bool {
        self.public_url.starts_with("https://")
    }

    fn cookie(&self, name: &str, value: &str, path: &str, max_age: i64) -> HeaderValue {
        let secure = if self.secure() { "; Secure" } else { "" };
        HeaderValue::from_str(&format!(
            "{name}={value}; Path={path}; Max-Age={max_age}; HttpOnly; SameSite=Lax{secure}"
        ))
        .unwrap()
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn read_cookie<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
}

/// The caller of a valid session cookie.
pub fn session_caller(login: &Login, h: &HeaderMap) -> Option<Caller> {
    unsign(&login.key, read_cookie(h, SESSION)?, now_ms())
}

fn redirect(to: &str) -> Response {
    let mut res = Response::new(axum::body::Body::empty());
    *res.status_mut() = StatusCode::FOUND;
    if let Ok(v) = HeaderValue::from_str(to) {
        res.headers_mut().insert(header::LOCATION, v);
    }
    res
}

fn not_enabled() -> Response {
    problem(404, "NotFound", Some("Sign-in is not configured"))
}

async fn login(
    State(s): State<AppState>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (Some(auth), Some(l)) = (&s.auth, &s.login) else {
        return not_enabled();
    };
    let return_to = q.get("returnTo").map_or("/", String::as_str);
    match auth.begin_login(&ctx_of(&h), &l.cfg, return_to).await {
        Ok((url, st)) => {
            let value = sign(&l.key, &st, now_ms() + LOGIN_TTL_S * 1000);
            let mut res = redirect(&url);
            res.headers_mut().append(
                header::SET_COOKIE,
                l.cookie(LOGIN, &value, "/auth", LOGIN_TTL_S),
            );
            res
        }
        Err(e) => core_error(&e),
    }
}

async fn callback(
    State(s): State<AppState>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (Some(auth), Some(l)) = (&s.auth, &s.login) else {
        return not_enabled();
    };
    if let Some(e) = q.get("error") {
        let detail = q.get("error_description").unwrap_or(e);
        return problem(401, "Unauthorized", Some(detail));
    }
    let (Some(code), Some(state)) = (q.get("code"), q.get("state")) else {
        return problem(400, "Invalid", Some("Missing code or state"));
    };
    let Some(kept) = read_cookie(&h, LOGIN).and_then(|c| unsign::<LoginState>(&l.key, c, now_ms()))
    else {
        return problem(401, "Unauthorized", Some("Sign-in expired; try again"));
    };
    match auth
        .finish_login(&ctx_of(&h), &l.cfg, &kept, state, code)
        .await
    {
        Ok(caller) => {
            let session = sign(&l.key, &caller, now_ms() + SESSION_TTL_S * 1000);
            let mut res = redirect(&kept.return_to);
            let hs = res.headers_mut();
            hs.append(header::SET_COOKIE, l.cookie(LOGIN, "", "/auth", 0));
            hs.append(
                header::SET_COOKIE,
                l.cookie(SESSION, &session, "/", SESSION_TTL_S),
            );
            res
        }
        Err(e) => core_error(&e),
    }
}

async fn logout(State(s): State<AppState>) -> Response {
    let (Some(auth), Some(l)) = (&s.auth, &s.login) else {
        return not_enabled();
    };
    let home = format!("{}/", l.public_url);
    let to = auth.logout_url(&l.cfg, &home).await.unwrap_or(home);
    let mut res = redirect(&to);
    res.headers_mut()
        .append(header::SET_COOKIE, l.cookie(SESSION, "", "/", 0));
    res
}

pub fn login_routes() -> Router<AppState> {
    Router::new()
        .route("/auth/login", get(login))
        .route("/auth/callback", get(callback))
        .route("/auth/logout", get(logout))
}
