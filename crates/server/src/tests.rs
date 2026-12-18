use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use ws_box::{fake_runtime, BoxRuntime, BoxSettings, FakeRuntime};
use ws_core::{create_core, CoreDeps, NamespaceDef};

use super::*;

struct Res {
    status: u16,
    headers: HeaderMap,
    body: String,
}

impl Res {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
    token: Option<&str>,
) -> Res {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let body = body.map_or(Body::empty(), |b| Body::from(b.to_string()));
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = res.status().as_u16();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    Res {
        status,
        headers,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

async fn get(app: &Router, path: &str) -> Res {
    send(app, "GET", path, None, None).await
}

async fn post(app: &Router, path: &str, body: Option<Value>) -> Res {
    send(app, "POST", path, body, None).await
}

fn make() -> Router {
    let namespaces = ["team-a", "team-b"]
        .into_iter()
        .map(|name| {
            let mut d = NamespaceDef::new(name, BoxSettings::new("fake", "fake"));
            d.labels
                .insert("team".into(), name[name.len() - 1..].into());
            d
        })
        .collect();
    let core = create_core(CoreDeps {
        namespaces,
        ..Default::default()
    });
    build_app(AppState::new(Arc::new(core)), false)
}

/// Asserts every field in `expected` is in `actual`, recursively (`toMatchObject`).
fn matches(actual: &Value, expected: &Value) {
    match (actual, expected) {
        (Value::Object(a), Value::Object(e)) => {
            for (k, v) in e {
                matches(
                    a.get(k)
                        .unwrap_or_else(|| panic!("missing {k} in {actual}")),
                    v,
                );
            }
        }
        (Value::Array(a), Value::Array(e)) => {
            assert_eq!(a.len(), e.len(), "{actual}");
            a.iter().zip(e).for_each(|(a, e)| matches(a, e));
        }
        _ => assert_eq!(actual, expected),
    }
}

#[tokio::test]
async fn get_namespace_returns_the_declared_namespace() {
    let res = get(&make(), "/api/v1/namespaces/team-a").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.headers["content-type"], "application/json");
    assert_eq!(
        res.body,
        r#"{"name":"team-a","labels":{"team":"a"},"defaultTtl":"P14D","idleTimeout":"PT15M","box":{"type":"fake","image":"fake"},"githubApp":false,"workspaceCount":0}"#
    );
}

#[tokio::test]
async fn get_namespace_returns_404_when_undeclared() {
    let res = get(&make(), "/api/v1/namespaces/missing").await;
    assert_eq!(res.status, 404);
    assert_eq!(res.headers["content-type"], "application/problem+json");
    assert_eq!(
        res.body,
        r#"{"type":"about:blank","title":"NotFound","status":404,"detail":"Namespace 'missing' not found"}"#
    );
}

#[tokio::test]
async fn lists_namespaces_with_a_cursor() {
    let res = get(&make(), "/api/v1/namespaces?limit=1").await;
    matches(
        &res.json(),
        &json!({"items": [{"name": "team-a"}], "nextCursor": "team-a"}),
    );
}

#[tokio::test]
async fn returns_400_for_an_invalid_limit() {
    let res = get(&make(), "/api/v1/namespaces?limit=0").await;
    assert_eq!(res.status, 400);
    assert_eq!(
        res.json(),
        json!({"type": "about:blank", "title": "Invalid", "status": 400, "detail": "[\n  {\n    \"origin\": \"number\",\n    \"code\": \"too_small\",\n    \"minimum\": 1,\n    \"inclusive\": true,\n    \"path\": [\n      \"limit\"\n    ],\n    \"message\": \"Too small: expected number to be >=1\"\n  }\n]"})
    );
}

#[tokio::test]
async fn does_not_allow_creating_namespaces() {
    let res = post(&make(), "/api/v1/namespaces/new", None).await;
    assert_eq!(res.status, 404);
    assert_eq!(res.body, "404 Not Found");
}

#[tokio::test]
async fn creates_a_workspace() {
    let res = post(
        &make(),
        "/api/v1/namespaces/team-a/workspaces/gh:1:pr:42",
        Some(json!({"ttl": "P1D"})),
    )
    .await;
    assert_eq!(res.status, 201);
    matches(
        &res.json(),
        &json!({"key": "gh:1:pr:42", "state": "ready", "ttl": "P1D"}),
    );
}

#[tokio::test]
async fn create_returns_404_409_and_400() {
    let app = make();
    assert_eq!(
        post(&app, "/api/v1/namespaces/missing/workspaces/w", None)
            .await
            .status,
        404
    );
    post(&app, "/api/v1/namespaces/team-a/workspaces/w", None).await;
    assert_eq!(
        post(&app, "/api/v1/namespaces/team-a/workspaces/w", None)
            .await
            .status,
        409
    );
    let bad = post(
        &app,
        "/api/v1/namespaces/team-a/workspaces/x",
        Some(json!({"ttl": "14 days"})),
    )
    .await;
    assert_eq!(bad.status, 400);
    let bad_key = post(&app, "/api/v1/namespaces/team-a/workspaces/a%20b", None).await;
    assert_eq!(bad_key.json()["detail"], "Invalid workspace key");
}

#[tokio::test]
async fn gets_a_workspace_or_404() {
    let app = make();
    assert_eq!(
        get(&app, "/api/v1/namespaces/team-a/workspaces/w")
            .await
            .status,
        404
    );
    post(&app, "/api/v1/namespaces/team-a/workspaces/w", None).await;
    let res = get(&app, "/api/v1/namespaces/team-a/workspaces/w").await;
    assert_eq!(res.status, 200);
    matches(&res.json(), &json!({"key": "w", "state": "ready"}));
}

#[tokio::test]
async fn accepts_github_keys_and_deduplicates_message_deliveries() {
    let app = make();
    let workspace = "/api/v1/namespaces/team-a/workspaces/gh%3Aacme%2Fapp%3Aissue%3A42";
    let created = post(&app, workspace, Some(json!({}))).await;
    assert_eq!(created.status, 201, "{}", created.body);
    assert_eq!(created.json()["key"], "gh:acme/app:issue:42");
    let messages = format!("{workspace}/messages");
    let body = json!({"text": "webhook", "idempotencyKey": "delivery"});
    let first = post(&app, &messages, Some(body.clone())).await;
    let retry = post(&app, &messages, Some(body)).await;
    assert_eq!(first.status, 201);
    assert_eq!(retry.status, 201);
    assert_eq!(first.json(), retry.json());
    assert_eq!(
        get(&app, &messages).await.json()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let invalid = post(
        &app,
        &messages,
        Some(json!({"text": "event", "idempotencyKey": ""})),
    )
    .await;
    assert_eq!(invalid.status, 400);
}

#[tokio::test]
async fn lists_summaries_with_filters() {
    let app = make();
    post(
        &app,
        "/api/v1/namespaces/team-a/workspaces/a",
        Some(json!({"labels": {"env": "dev"}})),
    )
    .await;
    post(
        &app,
        "/api/v1/namespaces/team-a/workspaces/b",
        Some(json!({"labels": {"env": "prod"}})),
    )
    .await;
    let res = get(&app, "/api/v1/namespaces/team-a/workspaces?label=env%3Ddev").await;
    assert_eq!(res.status, 200);
    let body = res.json();
    assert_eq!(body.as_object().unwrap().len(), 1);
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    assert_eq!(body["items"][0]["key"], "a");
    assert!(body["items"][0].get("image").is_none());
    assert_eq!(
        get(&app, "/api/v1/namespaces/team-a/workspaces?limit=201")
            .await
            .status,
        400
    );
}

#[tokio::test]
async fn updates_a_workspace_or_404() {
    let app = make();
    assert_eq!(
        send(
            &app,
            "PUT",
            "/api/v1/namespaces/team-a/workspaces/w",
            Some(json!({})),
            None
        )
        .await
        .status,
        404
    );
    post(&app, "/api/v1/namespaces/team-a/workspaces/w", None).await;
    let res = send(
        &app,
        "PUT",
        "/api/v1/namespaces/team-a/workspaces/w",
        Some(json!({"ttl": "PT1H"})),
        None,
    )
    .await;
    assert_eq!(res.status, 200);
    matches(&res.json(), &json!({"ttl": "PT1H"}));
}

#[tokio::test]
async fn hibernate_returns_202_and_resume_404s_for_unknown_keys() {
    let app = make();
    post(
        &app,
        "/api/v1/namespaces/team-a/workspaces/w",
        Some(json!({})),
    )
    .await;
    let h = post(
        &app,
        "/api/v1/namespaces/team-a/workspaces/w/hibernate",
        None,
    )
    .await;
    assert_eq!(h.status, 202);
    matches(&h.json(), &json!({"state": "hibernating"}));
    assert_eq!(
        post(
            &app,
            "/api/v1/namespaces/team-a/workspaces/nope/resume",
            None
        )
        .await
        .status,
        404
    );
}

#[tokio::test]
async fn returns_workspace_metrics() {
    let app = make();
    post(
        &app,
        "/api/v1/namespaces/team-a/workspaces/w",
        Some(json!({})),
    )
    .await;
    let res = get(&app, "/api/v1/namespaces/team-a/workspaces/w/metrics").await;
    assert_eq!(res.status, 200);
    matches(
        &res.json(),
        &json!({"totals": {"messages": 0}, "lifecycle": {"state": "running", "create": {"count": 1}}}),
    );
    assert_eq!(
        get(&app, "/api/v1/namespaces/team-a/workspaces/nope/metrics")
            .await
            .status,
        404
    );
}

#[tokio::test]
async fn rolls_up_namespace_metrics() {
    let app = make();
    post(
        &app,
        "/api/v1/namespaces/team-a/workspaces/w",
        Some(json!({})),
    )
    .await;
    let res = get(&app, "/api/v1/namespaces/team-a/metrics?days=7").await;
    assert_eq!(res.status, 200);
    let body = res.json();
    matches(
        &body,
        &json!({"range": {"days": 7}, "workspaces": {"total": 1}, "totals": {"messages": 0}}),
    );
    assert_eq!(body["daily"].as_array().unwrap().len(), 7);
    let bad = get(&app, "/api/v1/namespaces/team-a/metrics?days=12").await;
    assert_eq!(bad.status, 400);
    assert_eq!(bad.json()["detail"], "days must be 7, 30 or 90");
    assert_eq!(
        get(&app, "/api/v1/namespaces/nope/metrics").await.status,
        404
    );
}

#[tokio::test]
async fn delete_terminates_then_conflicts() {
    let app = make();
    post(&app, "/api/v1/namespaces/team-a/workspaces/w", None).await;
    let res = send(
        &app,
        "DELETE",
        "/api/v1/namespaces/team-a/workspaces/w",
        None,
        None,
    )
    .await;
    assert_eq!(res.status, 200);
    matches(&res.json(), &json!({"key": "w", "state": "terminated"}));
    let msg = post(
        &app,
        "/api/v1/namespaces/team-a/workspaces/w/messages",
        Some(json!({"text": "late"})),
    )
    .await;
    assert_eq!(msg.status, 409);
    assert_eq!(msg.headers["content-type"], "application/problem+json");
    let again = post(&app, "/api/v1/namespaces/team-a/workspaces/w", None).await;
    assert_eq!(again.status, 409);
    assert_eq!(
        send(
            &app,
            "DELETE",
            "/api/v1/namespaces/team-a/workspaces/missing",
            None,
            None
        )
        .await
        .status,
        404
    );
}

#[tokio::test]
async fn unknown_api_paths_404_and_other_paths_serve_the_web_ui() {
    let app = make();
    let res = get(&app, "/api/v1/nope").await;
    assert_eq!((res.status, res.body.as_str()), (404, "404 Not Found"));
    assert_eq!(res.headers["content-type"], "text/plain; charset=UTF-8");
    // Without web assets, anything else is a 404 too.
    assert_eq!(get(&app, "/workspaces/x").await.status, 404);
}

#[tokio::test]
async fn serves_the_web_ui_from_a_directory_with_an_index_fallback() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join("web-test");
    std::fs::create_dir_all(dir.join("static")).unwrap();
    std::fs::write(dir.join("index.html"), "<html>ui</html>").unwrap();
    std::fs::write(dir.join("static/app.js"), "x()").unwrap();
    let core = create_core(CoreDeps::default());
    let mut state = AppState::new(Arc::new(core));
    state.web = Some(Web::Dir(dir));
    let app = build_app(state, true);
    let js = get(&app, "/static/app.js").await;
    assert_eq!((js.status, js.body.as_str()), (200, "x()"));
    assert_eq!(js.headers["content-type"], "text/javascript; charset=utf-8");
    let page = get(&app, "/namespaces/default").await;
    assert_eq!((page.status, page.body.as_str()), (200, "<html>ui</html>"));
    assert_eq!(page.headers["content-type"], "text/html; charset=utf-8");
    assert_eq!(get(&app, "/").await.body, "<html>ui</html>");
    assert_eq!(post(&app, "/namespaces/default", None).await.status, 404);
    assert_eq!(get(&app, "/internal/v1/nope").await.status, 404);
}

struct Setup {
    app: Router,
    internal: Router,
    tokens: BTreeMap<String, String>,
    envs: Vec<BTreeMap<String, String>>,
}

async fn setup() -> Setup {
    setup_with(None).await
}

async fn setup_with(init: Option<&str>) -> Setup {
    setup_ns(|ns| ns.init = init.map(String::from)).await
}

/// `setup` with the `default` namespace changed by `f`.
async fn setup_ns(f: impl FnOnce(&mut NamespaceDef)) -> Setup {
    let mut ns = NamespaceDef::new("default", BoxSettings::new("fake", "fake"));
    f(&mut ns);
    let fake = Arc::new(fake_runtime());
    let rt: Arc<dyn BoxRuntime> = fake.clone();
    let mut box_env = BTreeMap::new();
    box_env.insert("WORKSPACES_URL".to_string(), "http://svc".to_string());
    let core = Arc::new(create_core(CoreDeps {
        runtime_for: Some(Arc::new(move |_: &BoxSettings| Ok(rt.clone()))),
        poll_interval_ms: Some(5),
        box_env,
        namespaces: vec![ns],
        ..Default::default()
    }));
    let app = build_app(AppState::new(core.clone()), false);
    let internal = build_internal_app(AppState::new(core));
    post(&app, "/api/v1/namespaces/default/workspaces/w", None).await;
    post(&app, "/api/v1/namespaces/default/workspaces/other", None).await;
    let envs: Vec<_> = boxes(&fake).into_iter().map(|b| b.spec.env).collect();
    let tokens = envs
        .iter()
        .map(|e| {
            (
                e["WORKSPACES_WORKSPACE"].clone(),
                e["WORKSPACES_TOKEN"].clone(),
            )
        })
        .collect();
    Setup {
        app,
        internal,
        tokens,
        envs,
    }
}

fn boxes(fake: &FakeRuntime) -> Vec<ws_box::FakeBox> {
    fake.boxes().into_values().collect()
}

impl Setup {
    async fn agent(&self, method: &str, path: &str, body: Option<Value>) -> Res {
        let token = self.tokens["default/w"].clone();
        self.agent_as(method, path, body, &token).await
    }

    async fn agent_as(&self, method: &str, path: &str, body: Option<Value>, token: &str) -> Res {
        let url = format!("/internal/v1/namespaces/default/workspaces/w{path}");
        send(&self.internal, method, &url, body, Some(token)).await
    }
}

#[tokio::test]
async fn passes_the_box_its_env() {
    let s = setup().await;
    let env = s
        .envs
        .iter()
        .find(|e| e["WORKSPACES_WORKSPACE"] == "default/w")
        .unwrap();
    assert_eq!(env["WORKSPACES_URL"], "http://svc");
    assert!(env["WORKSPACES_TOKEN"].len() >= 20);
}

#[tokio::test]
async fn guards_github_token_with_the_box_token_and_404s_without_a_github_app() {
    let s = setup().await;
    let path = "/messages/m1/github-token";
    assert_eq!(s.agent_as("GET", path, None, "wrong").await.status, 401);
    let res = s.agent("GET", path, None).await;
    assert_eq!(res.status, 404);
    assert_eq!(res.headers["content-type"], "application/problem+json");
}

#[tokio::test]
async fn hands_the_agent_token_to_a_running_message_only() {
    let s = setup_ns(|ns| ns.agent_token = Some(ws_core::Secret("sk-test".into()))).await;
    assert_eq!(
        s.agent("GET", "/messages/m1/agent-token", None)
            .await
            .status,
        409
    );
    post(
        &s.app,
        "/api/v1/namespaces/default/workspaces/w/messages",
        Some(json!({"text": "one"})),
    )
    .await;
    let id = s.agent("GET", "/messages/next", None).await.json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let path = format!("/messages/{id}/agent-token");
    assert_eq!(s.agent_as("GET", &path, None, "wrong").await.status, 401);
    let res = s.agent("GET", &path, None).await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json(), json!({"token": "sk-test"}));
    assert_eq!(res.headers["cache-control"], "no-store");
    s.agent(
        "POST",
        &format!("/messages/{id}/result"),
        Some(json!({"answer": "hi"})),
    )
    .await;
    assert_eq!(s.agent("GET", &path, None).await.status, 409);
}

#[tokio::test]
async fn agent_token_404s_without_one() {
    let s = setup().await;
    let res = s.agent("GET", "/messages/m1/agent-token", None).await;
    assert_eq!(res.status, 404);
}

#[tokio::test]
async fn queues_claims_and_completes_messages_in_order() {
    let s = setup().await;
    let first = post(
        &s.app,
        "/api/v1/namespaces/default/workspaces/w/messages",
        Some(json!({"text": "one"})),
    )
    .await;
    assert_eq!(first.status, 201);
    matches(&first.json(), &json!({"text": "one", "status": "queued"}));
    post(
        &s.app,
        "/api/v1/namespaces/default/workspaces/w/messages",
        Some(json!({"text": "two"})),
    )
    .await;

    let claimed = s.agent("GET", "/messages/next", None).await.json();
    matches(&claimed, &json!({"text": "one", "status": "running"}));
    let id = claimed["id"].as_str().unwrap().to_string();
    // A restarted host gets the running message again.
    matches(
        &s.agent("GET", "/messages/next", None).await.json(),
        &json!({"id": id}),
    );
    for bad in [
        json!({"answer": "hi", "done": "yes"}),
        json!({"error": "x", "done": true}),
    ] {
        let r = s
            .agent("POST", &format!("/messages/{id}/result"), Some(bad))
            .await;
        assert_eq!(r.status, 400);
    }
    let done = s
        .agent(
            "POST",
            &format!("/messages/{id}/result"),
            Some(json!({"answer": "hi", "done": false})),
        )
        .await;
    assert_eq!(done.status, 200);
    let again = s
        .agent(
            "POST",
            &format!("/messages/{id}/result"),
            Some(json!({"answer": "again"})),
        )
        .await;
    assert_eq!(again.status, 409);

    let second = s.agent("GET", "/messages/next", None).await.json();
    let id2 = second["id"].as_str().unwrap();
    s.agent(
        "POST",
        &format!("/messages/{id2}/result"),
        Some(json!({"error": "boom"})),
    )
    .await;

    let list = get(&s.app, "/api/v1/namespaces/default/workspaces/w/messages")
        .await
        .json();
    let items = list["items"].as_array().unwrap();
    let statuses: Vec<_> = items
        .iter()
        .map(|m| m["status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, ["done", "failed"]);
    matches(&items[0], &json!({"text": "one", "answer": "hi"}));
    matches(&items[1], &json!({"text": "two", "error": "boom"}));
}

#[tokio::test]
async fn runs_the_init_command_before_messages() {
    let s = setup_with(Some("git clone file:///r .")).await;
    let ns = get(&s.app, "/api/v1/namespaces/default").await.json();
    assert_eq!(ns["init"], "git clone file:///r .");
    let ws = "/api/v1/namespaces/default/workspaces/w";
    matches(
        &get(&s.app, ws).await.json(),
        &json!({"init": {"status": "pending"}}),
    );
    post(
        &s.app,
        &format!("{ws}/messages"),
        Some(json!({"text": "hi"})),
    )
    .await;
    assert_eq!(s.agent("GET", "/messages/next", None).await.status, 204);

    let claim = s.agent("GET", "/init", None).await;
    assert_eq!(claim.status, 200);
    assert_eq!(
        claim.json(),
        json!({"status": "running", "command": "git clone file:///r ."})
    );
    assert_eq!(s.agent("GET", "/init/github-token", None).await.status, 404);
    let out = s
        .agent("POST", "/init/output", Some(json!({"text": "Cloning\n"})))
        .await;
    assert_eq!(out.status, 204);
    assert_eq!(
        s.agent("POST", "/init/result", Some(json!({"error": ""})))
            .await
            .status,
        400
    );
    let done = s.agent("POST", "/init/result", Some(json!({}))).await;
    assert_eq!(done.status, 200);
    matches(&done.json(), &json!({"init": {"status": "done"}}));
    matches(
        &s.agent("GET", "/messages/next", None).await.json(),
        &json!({"text": "hi", "status": "running"}),
    );
    let lines = get(&s.app, &format!("{ws}/session")).await.json()["lines"].clone();
    let types: Vec<String> = lines
        .as_array()
        .unwrap()
        .iter()
        .map(|l| serde_json::from_str::<Value>(l.as_str().unwrap()).unwrap()["type"].to_string())
        .collect();
    assert_eq!(
        types,
        [
            "\"workspaces.init\"",
            "\"workspaces.init.output\"",
            "\"workspaces.turn\""
        ]
    );
}

#[tokio::test]
async fn a_failed_init_fails_messages() {
    let s = setup_with(Some("false")).await;
    let ws = "/api/v1/namespaces/default/workspaces/w";
    s.agent("GET", "/init", None).await;
    let res = s
        .agent(
            "POST",
            "/init/result",
            Some(json!({"error": "exit 1", "logTail": "boom"})),
        )
        .await;
    matches(
        &res.json(),
        &json!({"init": {"status": "failed", "error": "exit 1", "logTail": "boom"}}),
    );
    let m = post(
        &s.app,
        &format!("{ws}/messages"),
        Some(json!({"text": "hi"})),
    )
    .await;
    matches(
        &m.json(),
        &json!({"status": "failed", "error": "init failed: exit 1"}),
    );
    // Without init the claim is a 204.
    let plain = setup().await;
    assert_eq!(plain.agent("GET", "/init", None).await.status, 204);
}

#[tokio::test]
async fn returns_204_when_nothing_arrives_before_the_wait_ends() {
    let s = setup().await;
    let res = s.agent("GET", "/messages/next?wait=0", None).await;
    assert_eq!(res.status, 204);
    assert_eq!(
        s.agent("GET", "/messages/next?wait=31", None).await.status,
        400
    );
}

#[tokio::test]
async fn rejects_a_missing_token_or_another_workspaces_token() {
    let s = setup().await;
    assert_eq!(
        s.agent_as("GET", "/messages/next", None, "nope")
            .await
            .status,
        401
    );
    let other = s.tokens["default/other"].clone();
    assert_eq!(
        s.agent_as("GET", "/messages/next", None, &other)
            .await
            .status,
        401
    );
    // Unknown paths under a workspace are guarded too.
    assert_eq!(s.agent_as("GET", "/nope", None, "nope").await.status, 401);
    assert_eq!(s.agent("GET", "/nope", None).await.status, 404);
}

#[tokio::test]
async fn validates_agent_bodies() {
    let s = setup().await;
    let res = s
        .agent("POST", "/events", Some(json!({"offset": 0, "lines": [1]})))
        .await;
    assert_eq!(res.status, 400);
    let ok = s
        .agent(
            "POST",
            "/events",
            Some(json!({"offset": 0, "lines": [r#"{"type":"user.message","data":{}}"#]})),
        )
        .await;
    assert_eq!((ok.status, ok.body.as_str()), (200, r#"{"accepted":1}"#));
    let bad = s
        .agent(
            "POST",
            "/messages/x/result",
            Some(json!({"answer": "a", "extra": 1})),
        )
        .await;
    assert_eq!(bad.status, 400);
}

#[tokio::test]
async fn keeps_messages_after_terminate() {
    let s = setup().await;
    post(
        &s.app,
        "/api/v1/namespaces/default/workspaces/w/messages",
        Some(json!({"text": "one"})),
    )
    .await;
    send(
        &s.app,
        "DELETE",
        "/api/v1/namespaces/default/workspaces/w",
        None,
        None,
    )
    .await;
    let list = get(&s.app, "/api/v1/namespaces/default/workspaces/w/messages")
        .await
        .json();
    matches(
        &list["items"][0],
        &json!({"text": "one", "status": "cancelled"}),
    );
}

#[test]
fn openapi_describes_exactly_the_public_routes() {
    let spec: Value = serde_json::from_str(OPENAPI).unwrap();
    let mut documented = std::collections::BTreeSet::new();
    for (path, ops) in spec["paths"].as_object().unwrap() {
        for method in ops.as_object().unwrap().keys() {
            documented.insert(format!("{} {path}", method.to_uppercase()));
        }
    }
    let routed: std::collections::BTreeSet<String> = public_route_table()
        .into_iter()
        .map(|(m, p, _)| format!("{m} {p}"))
        .collect();
    assert_eq!(routed, documented);
}

#[tokio::test]
async fn serves_the_openapi_document_and_docs() {
    let app = make();
    let res = get(&app, "/api/v1/openapi.json").await;
    assert_eq!(res.status, 200);
    assert_eq!(res.headers["content-type"], "application/json");
    assert_eq!(res.json()["openapi"], "3.1.0");
    let docs = get(&app, "/api/v1/docs").await;
    assert_eq!(docs.status, 200);
    assert!(docs.body.contains("/api/v1/openapi.json"));
    assert!(docs.body.contains("@scalar/api-reference@"));
}

// ---- API bearer auth (`WORKSPACES_AUTH=oidc`) -------------------------------

mod oidc {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::OnceLock;

    use base64::Engine;
    use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
    use rsa::pkcs1::EncodeRsaPrivateKey;
    use rsa::traits::PublicKeyParts;
    use rsa::RsaPrivateKey;
    use ws_core::auth::{oidc_authenticator, OidcConfig};
    use ws_core::github::default_fetch;

    use super::*;

    const AUD: &str = "api://workspaces";
    const CLIENT: &str = "web-client";

    fn keys() -> &'static [RsaPrivateKey; 2] {
        static K: OnceLock<[RsaPrivateKey; 2]> = OnceLock::new();
        K.get_or_init(|| {
            let mut rng = rand::thread_rng();
            [
                RsaPrivateKey::new(&mut rng, 2048).unwrap(),
                RsaPrivateKey::new(&mut rng, 2048).unwrap(),
            ]
        })
    }

    fn b64(b: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
    }

    /// A fake issuer serving discovery and a JWKS with key 0 as `k1`; counts JWKS fetches.
    async fn issuer() -> (String, Arc<AtomicUsize>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let k = &keys()[0];
        let jwks = json!({ "keys": [{
            "kty": "RSA", "kid": "k1", "alg": "RS256", "use": "sig",
            "n": b64(&k.n().to_bytes_be()), "e": b64(&k.e().to_bytes_be()),
        }]});
        let disco = json!({
            "issuer": base, "jwks_uri": format!("{base}/keys"),
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "end_session_endpoint": format!("{base}/logout"),
        });
        let h = hits.clone();
        let iss = base.clone();
        let app =
            Router::new()
                .route(
                    "/token",
                    axum::routing::post(
                        move |axum::Form(f): axum::Form<
                            std::collections::HashMap<String, String>,
                        >| async move {
                            // The test passes the nonce as the code.
                            if f.get("client_secret").map(String::as_str) != Some("shh")
                                || f.get("code_verifier").is_none_or(|v| v.len() < 43)
                            {
                                return Err(StatusCode::BAD_REQUEST);
                            }
                            let mut c = claims(&iss);
                            c["aud"] = CLIENT.into();
                            c["nonce"] = f["code"].clone().into();
                            Ok(axum::Json(json!({ "id_token": token(0, "k1", c) })))
                        },
                    ),
                )
                .route(
                    "/.well-known/openid-configuration",
                    axum::routing::get(move || async move { axum::Json(disco) }),
                )
                .route(
                    "/keys",
                    axum::routing::get(move || {
                        h.fetch_add(1, Ordering::SeqCst);
                        async move { axum::Json(jwks) }
                    }),
                );
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (base, hits)
    }

    fn token(key: usize, kid: &str, claims: Value) -> String {
        let pem = keys()[key].to_pkcs1_pem(Default::default()).unwrap();
        let mut h = Header::new(Algorithm::RS256);
        h.kid = Some(kid.into());
        encode(
            &h,
            &claims,
            &EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap(),
        )
        .unwrap()
    }

    fn claims(iss: &str) -> Value {
        let now = chrono_now();
        json!({ "iss": iss, "aud": AUD, "sub": "user-1", "oid": "oid-1", "name": "Ada",
                "iat": now, "nbf": now, "exp": now + 600 })
    }

    fn chrono_now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    async fn app() -> (Router, String, Arc<AtomicUsize>) {
        let (iss, hits) = issuer().await;
        let mut cfg = OidcConfig::new(iss.clone(), vec![AUD.into()]);
        cfg.refetch_after = std::time::Duration::ZERO;
        let core = create_core(CoreDeps {
            namespaces: vec![NamespaceDef::new(
                "team-a",
                BoxSettings::new("fake", "fake"),
            )],
            ..Default::default()
        });
        let mut state = AppState::new(Arc::new(core));
        state.auth = Some(oidc_authenticator(cfg, default_fetch()));
        (build_app(state, true), iss, hits)
    }

    async fn call(app: &Router, token: Option<&str>) -> Res {
        send(app, "GET", "/api/v1/namespaces/team-a", None, token).await
    }

    fn assert_401(r: &Res) {
        assert_eq!(r.status, 401, "{}", r.body);
        assert_eq!(r.headers["www-authenticate"], "Bearer");
        assert_eq!(r.headers["content-type"], "application/problem+json");
    }

    #[tokio::test]
    async fn accepts_a_valid_token_and_caches_the_keys() {
        let (app, iss, hits) = app().await;
        let t = token(0, "k1", claims(&iss));
        assert_eq!(call(&app, Some(&t)).await.status, 200);
        assert_eq!(call(&app, Some(&t)).await.status, 200);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn refetches_the_jwks_for_an_unknown_kid() {
        let (app, iss, hits) = app().await;
        assert_401(&call(&app, Some(&token(0, "k2", claims(&iss)))).await);
        assert_401(&call(&app, Some(&token(0, "k2", claims(&iss)))).await);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn rejects_missing_and_invalid_tokens() {
        let (app, iss, _) = app().await;
        assert_401(&call(&app, None).await);
        assert_401(&call(&app, Some("not-a-jwt")).await);
        let mut wrong_aud = claims(&iss);
        wrong_aud["aud"] = "someone-else".into();
        let mut wrong_iss = claims(&iss);
        wrong_iss["iss"] = "https://evil.example".into();
        let mut expired = claims(&iss);
        expired["exp"] = (chrono_now() - 3600).into();
        let mut early = claims(&iss);
        early["nbf"] = (chrono_now() + 3600).into();
        for c in [wrong_aud, wrong_iss, expired, early] {
            assert_401(&call(&app, Some(&token(0, "k1", c))).await);
        }
        // Signed by another key under the trusted kid.
        assert_401(&call(&app, Some(&token(1, "k1", claims(&iss)))).await);
    }

    #[tokio::test]
    async fn leaves_internal_routes_docs_and_the_web_ui_open() {
        let (app, _, _) = app().await;
        let r = send(
            &app,
            "GET",
            "/internal/v1/namespaces/team-a/workspaces/w/messages/next",
            None,
            Some("box"),
        )
        .await;
        // Box-token auth decides, not OIDC.
        assert_eq!(r.json()["detail"], "Invalid box token");
        assert!(r.headers.get("www-authenticate").is_none());
        assert_eq!(get(&app, "/api/v1/openapi.json").await.status, 200);
        assert_ne!(get(&app, "/").await.status, 401);
    }

    #[tokio::test]
    async fn puts_the_caller_in_ctx() {
        let (iss, _) = issuer().await;
        let auth = oidc_authenticator(
            OidcConfig::new(iss.clone(), vec![AUD.into()]),
            default_fetch(),
        );
        let caller = auth
            .authenticate(&Ctx::new("t"), Some(&token(0, "k1", claims(&iss))))
            .await
            .unwrap();
        assert_eq!(
            (
                caller.sub.as_str(),
                caller.oid.as_deref(),
                caller.name.as_deref()
            ),
            ("user-1", Some("oid-1"), Some("Ada"))
        );
    }

    // ---- web UI sign-in ----

    use ws_core::login::{session_key, LoginConfig};

    async fn login_app() -> (Router, String) {
        let (iss, _) = issuer().await;
        let core = create_core(CoreDeps {
            namespaces: vec![NamespaceDef::new(
                "team-a",
                BoxSettings::new("fake", "fake"),
            )],
            ..Default::default()
        });
        let mut state = AppState::new(Arc::new(core));
        state.auth = Some(oidc_authenticator(
            OidcConfig::new(iss.clone(), vec![AUD.into()]),
            default_fetch(),
        ));
        state.login = Some(crate::login::Login {
            cfg: LoginConfig {
                client_id: CLIENT.into(),
                client_secret: Some("shh".into()),
                redirect_uri: "https://ws.example/auth/callback".into(),
                scopes: "openid profile email".into(),
            },
            key: Arc::new(session_key(Some("test-key"))),
            public_url: "https://ws.example".into(),
        });
        (build_app(state, true), iss)
    }

    fn cookies(r: &Res) -> Vec<String> {
        r.headers
            .get_all("set-cookie")
            .iter()
            .map(|v| v.to_str().unwrap().to_string())
            .collect()
    }

    /// `name=value` from a response's Set-Cookie headers.
    fn cookie(r: &Res, name: &str) -> String {
        cookies(r)
            .into_iter()
            .find(|c| c.starts_with(&format!("{name}=")))
            .unwrap_or_else(|| panic!("no {name} cookie"))
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }

    fn param(url: &str, name: &str) -> String {
        reqwest::Url::parse(url)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == name)
            .unwrap()
            .1
            .into_owned()
    }

    async fn with_cookie(app: &Router, method: &str, path: &str, cookie: &str, csrf: bool) -> Res {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("cookie", cookie);
        if csrf {
            req = req.header("x-requested-with", "fetch");
        }
        let res = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status().as_u16();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        Res {
            status,
            headers,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    /// Runs `/auth/login` and `/auth/callback`; returns the callback response.
    async fn sign_in(app: &Router, return_to: &str) -> Res {
        let r = get(app, &format!("/auth/login?returnTo={return_to}")).await;
        let authorize = r.headers["location"].to_str().unwrap().to_string();
        let login = cookie(&r, "ws_login");
        let (state, nonce) = (param(&authorize, "state"), param(&authorize, "nonce"));
        with_cookie(
            app,
            "GET",
            &format!("/auth/callback?code={nonce}&state={state}"),
            &login,
            false,
        )
        .await
    }

    #[tokio::test]
    async fn login_redirects_to_the_issuer_with_pkce_state_and_nonce() {
        let (app, iss) = login_app().await;
        let r = get(&app, "/auth/login?returnTo=/namespaces").await;
        assert_eq!(r.status, 302);
        let to = r.headers["location"].to_str().unwrap();
        assert!(to.starts_with(&format!("{iss}/authorize?")), "{to}");
        assert_eq!(param(to, "response_type"), "code");
        assert_eq!(param(to, "client_id"), CLIENT);
        assert_eq!(
            param(to, "redirect_uri"),
            "https://ws.example/auth/callback"
        );
        assert_eq!(param(to, "code_challenge_method"), "S256");
        assert_eq!(param(to, "scope"), "openid profile email");
        assert!(!param(to, "state").is_empty() && !param(to, "nonce").is_empty());
        let set = cookies(&r).join("\n");
        assert!(set.contains("HttpOnly") && set.contains("Secure") && set.contains("SameSite=Lax"));
    }

    #[tokio::test]
    async fn callback_sets_a_session_that_authenticates_the_api() {
        let (app, _) = login_app().await;
        let r = sign_in(&app, "/namespaces").await;
        assert_eq!(r.status, 302, "{}", r.body);
        assert_eq!(r.headers["location"], "/namespaces");
        let session = cookie(&r, "ws_session");
        assert!(cookies(&r).iter().any(|c| c.starts_with("ws_login=;")));
        let me = with_cookie(&app, "GET", "/api/v1/me", &session, false).await;
        assert_eq!(me.status, 200);
        assert_eq!(me.json()["user"]["name"], "Ada");
        // No session, or a tampered one, is still 401.
        assert_eq!(get(&app, "/api/v1/me").await.status, 401);
        let forged = with_cookie(&app, "GET", "/api/v1/me", &format!("{session}x"), false).await;
        assert_eq!(forged.status, 401);
    }

    #[tokio::test]
    async fn cookie_sessions_need_a_csrf_header_on_writes() {
        let (app, _) = login_app().await;
        let session = cookie(&sign_in(&app, "/").await, "ws_session");
        let path = "/api/v1/namespaces/team-a/workspaces/w/hibernate";
        let r = with_cookie(&app, "POST", path, &session, false).await;
        assert_eq!(r.status, 403, "{}", r.body);
        let r = with_cookie(&app, "POST", path, &session, true).await;
        assert_eq!(r.status, 404, "{}", r.body);
    }

    #[tokio::test]
    async fn callback_rejects_a_wrong_state_or_missing_login_cookie() {
        let (app, _) = login_app().await;
        let r = get(&app, "/auth/login").await;
        let login = cookie(&r, "ws_login");
        let nonce = param(r.headers["location"].to_str().unwrap(), "nonce");
        let wrong = with_cookie(
            &app,
            "GET",
            &format!("/auth/callback?code={nonce}&state=nope"),
            &login,
            false,
        )
        .await;
        assert_eq!(wrong.status, 401);
        let no_cookie = get(&app, &format!("/auth/callback?code={nonce}&state=x")).await;
        assert_eq!(no_cookie.status, 401);
    }

    #[tokio::test]
    async fn uses_pkce_and_only_redirects_to_local_paths() {
        let (app, _) = login_app().await;
        let r = get(&app, "/auth/login").await;
        // The login cookie is signed, not encrypted: its verifier must hash to the challenge.
        let body = cookie(&r, "ws_login")["ws_login=".len()..]
            .split('.')
            .next()
            .unwrap()
            .to_string();
        let kept: Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(body)
                .unwrap(),
        )
        .unwrap();
        use sha2::Digest;
        let challenge = b64(&sha2::Sha256::digest(
            kept["v"]["verifier"].as_str().unwrap(),
        ));
        assert_eq!(
            param(r.headers["location"].to_str().unwrap(), "code_challenge"),
            challenge
        );
        let r = sign_in(&app, "//evil.example").await;
        assert_eq!(r.headers["location"], "/");
    }

    #[tokio::test]
    async fn logout_clears_the_session_and_ends_the_issuer_session() {
        let (app, iss) = login_app().await;
        let r = get(&app, "/auth/logout").await;
        assert_eq!(r.status, 302);
        let to = r.headers["location"].to_str().unwrap();
        assert!(to.starts_with(&format!("{iss}/logout?")), "{to}");
        assert_eq!(param(to, "post_logout_redirect_uri"), "https://ws.example/");
        assert!(cookies(&r)
            .iter()
            .any(|c| c.starts_with("ws_session=;") && c.contains("Max-Age=0")));
    }
}
