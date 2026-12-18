use std::sync::{Arc, Mutex, OnceLock};

use axum::{
    body::Bytes,
    extract::{OriginalUri, State},
    http::{HeaderMap, Method, StatusCode},
    response::IntoResponse,
    routing::any,
    Json, Router,
};
use hmac::{Hmac, Mac};
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use rand::rngs::OsRng;
use rsa::{
    pkcs8::{EncodePrivateKey, EncodePublicKey},
    RsaPrivateKey,
};
use serde_json::{json, Value};
use sha2::Sha256;
use ws_github::{
    branch_key, config::Config, router, verify_signature, Github, Integration, Workspaces,
};

fn pem() -> &'static str {
    static PEM: OnceLock<String> = OnceLock::new();
    PEM.get_or_init(|| {
        RsaPrivateKey::new(&mut OsRng, 2048)
            .unwrap()
            .to_pkcs8_pem(Default::default())
            .unwrap()
            .to_string()
    })
}

fn config(value: Value) -> Config {
    Config::parse(&value.to_string()).unwrap()
}

fn raw_config() -> Value {
    json!({
        "app": {"id": 123, "slug": "test-agent", "privateKey": {"env": "KEY"}, "webhookSecret": {"env": "SECRET"}},
        "repos": [{"repo": "acme/app", "namespace": "test"}]
    })
}

#[test]
fn configuration_defaults_partial_overrides_and_validation() {
    let mut raw = raw_config();
    // Deprecated start settings are accepted and ignored.
    raw["start"] = json!({"mention": false, "label": "work"});
    raw["repos"][0]["start"] = json!({"label": "ai"});
    assert!(config(raw.clone()).repo("ACME/APP").is_some());
    raw["instructions"] = json!("global");
    raw["repos"][0]["instructions"] = json!("mine");
    let cfg = config(raw.clone());
    let repo = cfg.repo("acme/app").unwrap();
    assert_eq!(repo.instructions(cfg.instructions.as_deref()), "mine");
    raw["repos"][0]
        .as_object_mut()
        .unwrap()
        .remove("instructions");
    let cfg = config(raw.clone());
    let repo = cfg.repo("acme/app").unwrap();
    assert_eq!(repo.instructions(cfg.instructions.as_deref()), "global");
    let cfg = config(raw_config());
    let repo = cfg.repo("acme/app").unwrap();
    assert_eq!(
        repo.instructions(cfg.instructions.as_deref()),
        "Use the playbook skill."
    );
    assert!(cfg
        .app
        .private_key
        .resolve(&|_| None)
        .unwrap_err()
        .to_string()
        .contains("KEY"));
    assert!(cfg.app.private_key.resolve(&|_| Some(" ".into())).is_err());
    assert_eq!(
        cfg.app
            .private_key
            .resolve(&|_| Some("key".into()))
            .unwrap(),
        "key"
    );
    for (pointer, value) in [
        ("/app/id", json!(0)),
        ("/app/slug", json!("bad slug")),
        ("/repos/0/repo", json!("../bad")),
        ("/repos/0/namespace", json!("UPPER")),
        ("/instructions", json!("x".repeat(100_001))),
    ] {
        let mut invalid = raw.clone();
        *invalid.pointer_mut(pointer).unwrap() = value;
        assert!(Config::parse(&invalid.to_string()).is_err(), "{pointer}");
    }
    let mut duplicate = raw.clone();
    duplicate["repos"]
        .as_array_mut()
        .unwrap()
        .push(json!({"repo":"ACME/APP","namespace":"other"}));
    assert!(Config::parse(&duplicate.to_string()).is_err());
    raw["unknown"] = json!(true);
    assert!(Config::parse(&raw.to_string()).is_err());
    assert!(Github::new("https://api.github.com", 1, "bad key").is_err());
    assert!(Workspaces::new("file:///work", None).is_err());
    assert!(Workspaces::new("https://token@example.com", None).is_err());
}

#[test]
fn fixed_branch_segments_and_suffixes() {
    for (branch, expected) in [
        ("ws/gh/acme/app/issue/42", "gh:acme/app:issue:42"),
        ("ws/gh/acme/app/issue/42/2", "gh:acme/app:issue:42"),
        ("ws/jira/PROJ-123/extra/branch", "jira:PROJ-123"),
        ("ws/mcp/task-1/2", "mcp:task-1"),
    ] {
        assert_eq!(branch_key(branch).as_deref(), Some(expected));
    }
    for branch in [
        "main",
        "ws/other/id",
        "ws/gh/a/b/pr/1",
        "ws/gh/a/b/issue/0",
        "ws/gh/a/b/issue/no",
        "ws/gh/a//issue/1",
        "ws/jira/",
        "ws/mcp/a:b",
        "ws/gh/a/../issue/1",
        "ws/mcp/has spaces",
        "ws/mcp/emoji-😀",
        "ws/gh/a/b/issue/+1",
    ] {
        assert_eq!(branch_key(branch), None, "{branch}");
    }
    assert!(branch_key(&format!("ws/mcp/{}", "a".repeat(256))).is_none());
}

fn signature(body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(b"secret").unwrap();
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

#[test]
fn signature_authenticates_exact_raw_bytes() {
    let body = b"{ \"hello\": \"world\" }\n";
    let sig = signature(body);
    assert!(verify_signature(b"secret", &sig, body).is_ok());
    assert!(verify_signature(b"secret", &sig, b"{\"hello\":\"world\"}").is_err());
    assert!(verify_signature(b"wrong", &sig, body).is_err());
    for invalid in [
        "",
        "sha1=ab",
        "sha256=zz",
        &format!("sha256={}", "z".repeat(64)),
    ] {
        assert!(verify_signature(b"secret", invalid, body).is_err());
    }
}

#[derive(Clone, Debug)]
struct Call {
    method: Method,
    path: String,
    query: Option<String>,
    headers: HeaderMap,
    body: Value,
}

type Handler = dyn Fn(&Call) -> (StatusCode, Value) + Send + Sync;

struct Mock {
    calls: Mutex<Vec<Call>>,
    handler: Box<Handler>,
}

async fn mock(
    State(mock): State<Arc<Mock>>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let call = Call {
        method,
        path: uri.path().to_string(),
        query: uri.query().map(String::from),
        headers,
        body: if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        },
    };
    let response = (mock.handler)(&call);
    mock.calls.lock().unwrap().push(call);
    (response.0, Json(response.1))
}

struct Server {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn server(app: Router) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    assert!(reqwest::get(format!("{url}/health")).await.is_ok());
    Server { url, task }
}

async fn upstream(
    handler: impl Fn(&Call) -> (StatusCode, Value) + Send + Sync + 'static,
) -> (Server, Arc<Mock>) {
    let state = Arc::new(Mock {
        calls: Mutex::new(Vec::new()),
        handler: Box::new(handler),
    });
    let app = Router::new().fallback(any(mock)).with_state(state.clone());
    let server = server(app).await;
    state.calls.lock().unwrap().clear();
    (server, state)
}

fn integration(base: &str, cfg: Config) -> Integration {
    Integration {
        config: cfg,
        github: Github::new(base, 123, pem()).unwrap(),
        workspaces: Workspaces::new(base, Some("service-token".into())).unwrap(),
        webhook_secret: "secret".into(),
    }
}

fn issue(action: &str) -> Value {
    json!({"action":action,"repository":{"full_name":"acme/app"},"issue":{"number":42,"body":""},"label":{"name":"agent"}})
}

fn pr(action: &str, branch: &str, merged: bool) -> Value {
    json!({"action":action,"repository":{"full_name":"acme/app"},"pull_request":{"number":5,"head":{"ref":branch},"merged":merged}})
}

fn workspaces_success(call: &Call) -> (StatusCode, Value) {
    if call.method == Method::POST {
        (StatusCode::CREATED, json!({}))
    } else {
        (StatusCode::OK, json!({}))
    }
}

#[tokio::test]
async fn every_issue_event_starts_and_forwards_payload_and_delivery_id() {
    let (api, state) = upstream(workspaces_success).await;
    let adapter = integration(&api.url, config(raw_config()));
    adapter
        .deliver("issues", "delivery-1", &issue("labeled"))
        .await
        .unwrap();
    let mut comment = issue("created");
    comment["comment"] = json!({"body":"Please fix this."});
    adapter
        .deliver("issue_comment", "delivery-2", &comment)
        .await
        .unwrap();
    let opened = issue("opened");
    adapter
        .deliver("issues", "delivery-3", &opened)
        .await
        .unwrap();
    let calls = state.calls.lock().unwrap();
    assert_eq!(calls.len(), 6);
    for (i, chunk) in calls.chunks(2).enumerate() {
        assert_eq!(chunk[0].method, Method::POST);
        assert_eq!(
            chunk[0].path,
            "/api/v1/namespaces/test/workspaces/gh:acme%2Fapp:issue:42"
        );
        assert_eq!(
            chunk[0].body,
            json!({"instructions": "Use the playbook skill."})
        );
        assert!(chunk[1].path.ends_with("/messages"));
        assert_eq!(
            chunk[1].body["idempotencyKey"],
            format!("delivery-{}", i + 1)
        );
        let text = chunk[1].body["text"].as_str().unwrap();
        assert!(text.contains("WORKSPACE_BRANCH"));
        assert!(text.contains("\"repository\":{\"full_name\":\"acme/app\"}"));
        assert_eq!(chunk[1].headers["authorization"], "Bearer service-token");
    }
}

#[tokio::test]
async fn unsupported_unknown_repo_and_own_bot_events_are_ignored() {
    let (api, state) = upstream(workspaces_success).await;
    let adapter = integration(&api.url, config(raw_config()));
    let mut unknown_repo = issue("labeled");
    unknown_repo["repository"]["full_name"] = json!("other/repo");
    let mut own = issue("created");
    own["sender"] = json!({"login":"Test-Agent[bot]"});
    for (event, payload) in [
        ("issues", issue("unlabeled")),
        ("issues", issue("edited")),
        ("pull_request", pr("edited", "ws/mcp/task", false)),
        (
            "workflow_run",
            json!({"action":"completed","repository":{"full_name":"acme/app"},"workflow_run":{"conclusion":"success"}}),
        ),
        ("issues", unknown_repo),
        ("issue_comment", own),
    ] {
        adapter.deliver(event, "ignored", &payload).await.unwrap();
    }
    assert!(state.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn closing_events_tell_the_workspace_and_never_create_or_terminate_it() {
    let (api, state) = upstream(workspaces_success).await;
    let adapter = integration(&api.url, config(raw_config()));
    let suffixed = "ws/gh/acme/app/issue/42/2";
    for (event, payload, key, how) in [
        (
            "pull_request",
            pr("closed", suffixed, true),
            "gh:acme%2Fapp:issue:42",
            "Pull request #5 was merged",
        ),
        (
            "pull_request",
            pr("closed", "ws/jira/PROJ-123", false),
            "jira:PROJ-123",
            "Pull request #5 was closed without merging",
        ),
        (
            "pull_request",
            pr("closed", "feature", true),
            "gh:acme%2Fapp:pr:5",
            "Pull request #5 was merged",
        ),
        (
            "issues",
            issue("closed"),
            "gh:acme%2Fapp:issue:42",
            "Issue #42 was closed",
        ),
    ] {
        state.calls.lock().unwrap().clear();
        adapter.deliver(event, "id", &payload).await.unwrap();
        let calls = state.calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "{how}");
        assert_eq!(calls[0].method, Method::POST);
        assert!(calls[0].path.ends_with(&format!("/{key}/messages")));
        let text = calls[0].body["text"].as_str().unwrap();
        assert!(text.contains(how), "{text}");
        assert!(text.contains("touch \"$WORKSPACE_DONE_FILE\""));
    }
}

#[tokio::test]
async fn closing_events_for_a_missing_workspace_are_dropped() {
    let (api, _) = upstream(|_| (StatusCode::NOT_FOUND, json!({}))).await;
    let adapter = integration(&api.url, config(raw_config()));
    adapter
        .deliver("pull_request", "id", &pr("closed", "feature", true))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_pr_merged_by_the_apps_own_auto_merge_still_reaches_the_workspace() {
    let (api, state) = upstream(workspaces_success).await;
    let adapter = integration(&api.url, config(raw_config()));
    let mut merged = pr("closed", "ws/gh/acme/app/issue/42", true);
    merged["sender"] = json!({"login":"test-agent[bot]"});
    adapter
        .deliver("pull_request", "id", &merged)
        .await
        .unwrap();
    assert_eq!(state.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn pr_events_start_all_sources() {
    let (api, state) = upstream(workspaces_success).await;
    let adapter = integration(&api.url, config(raw_config()));
    for (event, action, branch) in [
        ("pull_request", "opened", "ws/gh/acme/app/issue/42/2"),
        ("pull_request", "synchronize", "ws/jira/PROJ-123"),
        ("pull_request", "opened", "feature"),
        ("pull_request_review", "submitted", "ws/mcp/item/2"),
        ("pull_request_review_comment", "created", "ws/mcp/item"),
    ] {
        adapter
            .deliver(event, "id", &pr(action, branch, false))
            .await
            .unwrap();
    }
    let calls = state.calls.lock().unwrap();
    assert_eq!(calls.len(), 10);
    assert!(calls.iter().all(|c| c.method == Method::POST));
}

#[tokio::test]
async fn closing_events_do_not_apply_message_text_size_limit() {
    let (api, state) = upstream(workspaces_success).await;
    let adapter = integration(&api.url, config(raw_config()));
    let mut closed = issue("closed");
    closed["issue"]["body"] = json!("a".repeat(100_000));
    adapter
        .deliver("issues", "closed-id", &closed)
        .await
        .unwrap();
    let mut merged = pr("closed", "ws/gh/acme/app/issue/42", true);
    merged["pull_request"]["body"] = json!("a".repeat(100_000));
    adapter
        .deliver("pull_request", "merged-id", &merged)
        .await
        .unwrap();
    assert_eq!(state.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn terminated_conflicts_are_dropped_but_upstream_errors_are_not() {
    let (api, state) = upstream(|_| (StatusCode::CONFLICT, json!({}))).await;
    let adapter = integration(&api.url, config(raw_config()));
    adapter
        .deliver("issues", "id", &issue("labeled"))
        .await
        .unwrap();
    assert_eq!(state.calls.lock().unwrap().len(), 2);
    let (api, _) = upstream(|_| (StatusCode::SERVICE_UNAVAILABLE, json!({}))).await;
    let adapter = integration(&api.url, config(raw_config()));
    assert!(adapter
        .deliver("issues", "id", &issue("labeled"))
        .await
        .is_err());
    assert!(adapter
        .deliver("issues", "id", &issue("closed"))
        .await
        .is_err());
}

fn github_success(call: &Call) -> (StatusCode, Value) {
    match call.path.as_str() {
        "/repos/acme/app/installation" => {
            let jwt = call.headers["authorization"]
                .to_str()
                .unwrap()
                .strip_prefix("Bearer ")
                .unwrap();
            use rsa::pkcs8::DecodePrivateKey;
            let key = RsaPrivateKey::from_pkcs8_pem(pem())
                .unwrap()
                .to_public_key()
                .to_public_key_pem(Default::default())
                .unwrap();
            let mut validation = Validation::new(Algorithm::RS256);
            validation.set_issuer(&["123"]);
            let claims = decode::<Value>(
                jwt,
                &DecodingKey::from_rsa_pem(key.as_bytes()).unwrap(),
                &validation,
            )
            .unwrap()
            .claims;
            assert!(claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap() <= 600);
            (StatusCode::OK, json!({"id":456}))
        }
        "/app/installations/456/access_tokens" => {
            assert_eq!(call.method, Method::POST);
            (StatusCode::CREATED, json!({"token":"installation-token"}))
        }
        "/repos/acme/app/pulls/7" => {
            assert_eq!(call.headers["authorization"], "Bearer installation-token");
            (
                StatusCode::OK,
                json!({"head":{"ref":"ws/gh/acme/app/issue/42/2"}}),
            )
        }
        "/repos/acme/app/pulls/8" => (StatusCode::OK, json!({"head":{"ref":"ws/jira/PROJ-9"}})),
        "/repos/acme/app/pulls/9" => (
            StatusCode::OK,
            json!({"head":{"ref":"ws/gh/acme/app/issue/42/3"}}),
        ),
        "/repos/acme/app/pulls/10" => (StatusCode::OK, json!({"head":{"ref":"main"}})),
        "/repos/acme/app/commits/abc123/pulls" => {
            assert_eq!(call.query.as_deref(), Some("per_page=100&page=1"));
            (
                StatusCode::OK,
                json!([{"number":7},{"number":8},{"number":9},{"number":10}]),
            )
        }
        _ => workspaces_success(call),
    }
}

#[tokio::test]
async fn pr_comment_looks_up_head_using_app_and_installation_auth() {
    let (api, state) = upstream(github_success).await;
    let adapter = integration(&api.url, config(raw_config()));
    let mut comment = issue("created");
    comment["issue"]["number"] = json!(7);
    comment["issue"]["pull_request"] = json!({});
    adapter
        .deliver("issue_comment", "pr-comment", &comment)
        .await
        .unwrap();
    let calls = state.calls.lock().unwrap();
    assert_eq!(calls.len(), 5);
    assert_eq!(calls[2].headers["x-github-api-version"], "2022-11-28");
    assert!(calls[4].path.ends_with("gh:acme%2Fapp:issue:42/messages"));
    assert_eq!(calls[4].body["idempotencyKey"], "pr-comment");
}

#[tokio::test]
async fn workflow_failures_route_all_prs_deduplicate_workspaces_and_resolve_missing_associations() {
    let (api, state) = upstream(github_success).await;
    let adapter = integration(&api.url, config(raw_config()));
    for pull_requests in [
        json!([{"number":7},{"number":8},{"number":9},{"number":10}]),
        json!([]),
    ] {
        state.calls.lock().unwrap().clear();
        let payload = json!({"action":"completed","repository":{"full_name":"acme/app"},"workflow_run":{"conclusion":"failure","head_sha":"abc123","pull_requests":pull_requests}});
        adapter
            .deliver("workflow_run", "workflow-id", &payload)
            .await
            .unwrap();
        let calls = state.calls.lock().unwrap();
        let messages: Vec<_> = calls
            .iter()
            .filter(|c| c.path.ends_with("/messages"))
            .collect();
        assert_eq!(messages.len(), 3);
        assert!(messages
            .iter()
            .any(|c| c.path.contains("gh:acme%2Fapp:pr:10")));
        assert!(messages
            .iter()
            .any(|c| c.path.contains("gh:acme%2Fapp:issue:42")));
        assert!(messages.iter().any(|c| c.path.contains("jira:PROJ-9")));
        assert!(messages
            .iter()
            .all(|c| c.body["idempotencyKey"] == "workflow-id"));
    }
}

#[tokio::test]
async fn failed_github_lookups_are_not_acknowledged_or_forwarded() {
    let (api, state) = upstream(|_| {
        (
            StatusCode::FORBIDDEN,
            json!({"message":"secret error detail"}),
        )
    })
    .await;
    let adapter = integration(&api.url, config(raw_config()));
    let mut comment = issue("created");
    comment["issue"]["pull_request"] = json!({});
    let error = adapter
        .deliver("issue_comment", "id", &comment)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("403"));
    assert!(!error.to_string().contains("secret error detail"));
    assert_eq!(state.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn non_workspace_pr_comments_start_the_pr_workspace() {
    let (api, state) = upstream(github_success).await;
    let adapter = integration(&api.url, config(raw_config()));
    let mut comment = issue("created");
    comment["issue"]["number"] = json!(10);
    comment["issue"]["pull_request"] = json!({});
    adapter
        .deliver("issue_comment", "id", &comment)
        .await
        .unwrap();
    let calls = state.calls.lock().unwrap();
    assert_eq!(calls.len(), 5);
    assert_eq!(calls[3].method, Method::POST);
    assert!(calls[3].path.ends_with("/gh:acme%2Fapp:pr:10"));
    assert!(calls[4].path.ends_with("/gh:acme%2Fapp:pr:10/messages"));
}

#[tokio::test]
async fn workflow_fallback_follows_associated_pr_pagination() {
    let (api, state) = upstream(|call| {
        if call.path == "/repos/acme/app/commits/abc123/pulls" {
            return match call.query.as_deref() {
                Some("per_page=100&page=1") => {
                    (StatusCode::OK, json!(vec![json!({"number":7}); 100]))
                }
                Some("per_page=100&page=2") => (StatusCode::OK, json!([{"number":8}])),
                _ => panic!("unexpected pagination query"),
            };
        }
        github_success(call)
    })
    .await;
    let adapter = integration(&api.url, config(raw_config()));
    let payload = json!({"action":"completed","repository":{"full_name":"acme/app"},"workflow_run":{"conclusion":"failure","head_sha":"abc123","pull_requests":[]}});
    adapter
        .deliver("workflow_run", "id", &payload)
        .await
        .unwrap();
    let calls = state.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.path.ends_with("/messages"))
            .count(),
        2
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.path == "/repos/acme/app/pulls/7")
            .count(),
        1
    );
}

#[tokio::test]
async fn webhook_endpoint_rejects_bad_headers_signatures_and_json_before_forwarding() {
    let (api, state) = upstream(workspaces_success).await;
    let app = server(router(integration(&api.url, config(raw_config())))).await;
    let client = reqwest::Client::new();
    let url = format!("{}/webhook", app.url);
    let body = serde_json::to_vec(&issue("labeled")).unwrap();
    let request = || {
        client
            .post(&url)
            .body(body.clone())
            .header("x-github-event", "issues")
            .header("x-github-delivery", "id")
    };
    assert_eq!(
        request().send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request()
            .header("x-hub-signature-256", "sha256=bad")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .post(&url)
            .body(body.clone())
            .header("x-hub-signature-256", signature(&body))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(state.calls.lock().unwrap().is_empty());
    assert_eq!(
        request()
            .header("x-hub-signature-256", signature(&body))
            .header("x-github-delivery", "another-id")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .post(&url)
            .body(body.clone())
            .header("x-hub-signature-256", signature(&body))
            .header("x-github-event", "issues")
            .header("x-github-delivery", "a".repeat(257))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        request()
            .header("x-hub-signature-256", signature(&body))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(state.calls.lock().unwrap().len(), 2);
    assert_eq!(
        client
            .post(&url)
            .body("{")
            .header("x-hub-signature-256", signature(b"{"))
            .header("x-github-event", "issues")
            .header("x-github-delivery", "bad-json")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn oversized_messages_fail_before_upstream_delivery_and_errors_reach_webhook_caller() {
    let (api, state) = upstream(|_| (StatusCode::SERVICE_UNAVAILABLE, json!({}))).await;
    let app = server(router(integration(&api.url, config(raw_config())))).await;
    let client = reqwest::Client::new();
    let mut oversized = issue("labeled");
    oversized["issue"]["body"] = json!("a".repeat(100_000));
    let body = serde_json::to_vec(&oversized).unwrap();
    let response = client
        .post(format!("{}/webhook", app.url))
        .body(body.clone())
        .header("x-hub-signature-256", signature(&body))
        .header("x-github-event", "issues")
        .header("x-github-delivery", "id")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(state.calls.lock().unwrap().is_empty());
    let body = serde_json::to_vec(&issue("labeled")).unwrap();
    let response = client
        .post(format!("{}/webhook", app.url))
        .body(body.clone())
        .header("x-hub-signature-256", signature(&body))
        .header("x-github-event", "issues")
        .header("x-github-delivery", "id")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}
