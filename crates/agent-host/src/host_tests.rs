use std::collections::VecDeque;
use std::sync::Mutex;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};

use super::*;

#[derive(Clone, Debug)]
struct Call {
    method: String,
    url: String,
    auth: Option<String>,
    body: String,
}

type Reply = Box<dyn Fn() -> Response + Send>;

fn ok(body: Value) -> Reply {
    Box::new(move || ([("content-type", "application/json")], body.to_string()).into_response())
}

fn status(code: u16, body: &'static str) -> Reply {
    Box::new(move || (StatusCode::from_u16(code).unwrap(), body).into_response())
}

struct Service {
    calls: Mutex<Vec<Call>>,
    script: Mutex<VecDeque<Reply>>,
    github_tokens: Mutex<VecDeque<String>>,
    agent_token: Option<fn() -> Response>,
}

impl Service {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
    fn body(&self, i: usize) -> Value {
        serde_json::from_str(&self.calls()[i].body).unwrap()
    }
    fn result(&self) -> Value {
        let c = self
            .calls()
            .into_iter()
            .find(|c| c.url.ends_with("/result"))
            .unwrap();
        serde_json::from_str(&c.body).unwrap()
    }
}

/// A fake Workspaces Service: replies from `script` in order, then 204.
async fn fake_service(
    script: Vec<Reply>,
    github_tokens: &[&str],
    agent_token: Option<fn() -> Response>,
) -> (Arc<Service>, String) {
    let svc = Arc::new(Service {
        calls: Mutex::new(vec![]),
        script: Mutex::new(script.into()),
        github_tokens: Mutex::new(github_tokens.iter().map(|s| s.to_string()).collect()),
        agent_token,
    });
    let state = svc.clone();
    let app = axum::Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
            let svc = state.clone();
            async move {
                let url = uri.to_string();
                // Token fetches are answered from `github_tokens` and not recorded.
                if url.ends_with("/github-token") {
                    let mut tokens = svc.github_tokens.lock().unwrap();
                    let token = if tokens.len() > 1 {
                        tokens.pop_front()
                    } else {
                        tokens.front().cloned()
                    };
                    return match token {
                        // `git:` marks a token without Copilot access.
                        Some(token) => match token.strip_prefix("git:") {
                            Some(t) => ok(json!({"token": t, "expiresAt": "2026-01-01T01:00:00Z", "copilot": false}))(),
                            None => ok(json!({"token": token, "expiresAt": "2026-01-01T01:00:00Z", "copilot": true}))(),
                        },
                        None => StatusCode::NOT_FOUND.into_response(),
                    };
                }
                // So is the agent token: 404 unless the test gives one.
                if url.ends_with("/agent-token") {
                    return match svc.agent_token {
                        Some(reply) => reply(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    };
                }
                svc.calls.lock().unwrap().push(Call {
                    method: method.to_string(),
                    auth: headers
                        .get("authorization")
                        .map(|v| v.to_str().unwrap().to_owned()),
                    body: String::from_utf8_lossy(&body).into_owned(),
                    url: url.clone(),
                });
                // Heartbeats are answered without consuming the script.
                let reply = if url.ends_with("/heartbeat") {
                    None
                } else {
                    svc.script.lock().unwrap().pop_front()
                };
                match reply {
                    Some(reply) => reply(),
                    None => StatusCode::NO_CONTENT.into_response(),
                }
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (svc, url)
}

fn message(id: &str, text: &str) -> Reply {
    ok(
        json!({"id": id, "text": text, "status": "running", "createdAt": "1970-01-01T00:00:00.000Z"}),
    )
}

fn message_with(id: &str, text: &str, instructions: &str) -> Reply {
    ok(
        json!({"id": id, "text": text, "status": "running", "createdAt": "1970-01-01T00:00:00.000Z", "instructions": instructions}),
    )
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp/agent-host")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

struct Setup {
    svc: Arc<Service>,
    host: AgentHost,
    home: PathBuf,
}

#[derive(Default)]
struct Extra {
    path: Option<PathBuf>,
    env: Vec<(&'static str, &'static str)>,
    github_tokens: Vec<&'static str>,
    credentials_dir: Option<PathBuf>,
    init_credentials_dir: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    agent: Agent,
    agent_user: Option<&'static str>,
    passwd_file: Option<PathBuf>,
    /// The reply to `GET …/agent-token`; 404 without one.
    agent_token: Option<fn() -> Response>,
    /// The box's own Claude token.
    claude_token: Option<&'static str>,
    workspace: Option<&'static str>,
}

async fn setup(name: &str, script: Vec<Reply>, agent_cmd: Option<&str>, extra: Extra) -> Setup {
    let (svc, url) = fake_service(script, &extra.github_tokens, extra.agent_token).await;
    let home = scratch(name);
    let mut opts = HostOptions::new(
        url,
        "tok".into(),
        extra.workspace.unwrap_or("ns/k1").into(),
        home.clone(),
        home.clone(),
    );
    opts.agent_cmd = agent_cmd.map(str::to_owned);
    opts.wait_seconds = 1;
    opts.heartbeat = Duration::from_millis(50);
    opts.token_refresh = Duration::from_millis(100);
    opts.log = Arc::new(|_| {});
    opts.credentials_dir = extra.credentials_dir;
    opts.init_credentials_dir = extra
        .init_credentials_dir
        .unwrap_or_else(|| home.with_file_name(format!("{name}-init-credentials")));
    if extra.state_dir.is_some() {
        opts.state_dir = extra.state_dir;
    }
    opts.agent = extra.agent;
    opts.agent_user = extra.agent_user.map(str::to_owned);
    opts.claude_token = extra.claude_token.map(str::to_owned);
    if let Some(p) = extra.passwd_file {
        opts.passwd_file = p;
    }
    // Tests opt into the shared token; the runner's own must not leak in.
    opts.base_env.retain(|(k, _)| k != "COPILOT_GITHUB_TOKEN");
    for (k, v) in extra.env {
        opts.base_env.retain(|(name, _)| name != k);
        opts.base_env.push((k.into(), v.into()));
    }
    if let Some(p) = extra.path {
        for (k, v) in opts.base_env.iter_mut() {
            if k == "PATH" {
                *v = format!("{}:{v}", p.display());
            }
        }
    }
    Setup {
        svc,
        host: AgentHost::new(opts),
        home,
    }
}

#[tokio::test]
async fn claims_a_message_runs_the_agent_and_posts_its_stdout() {
    let s = setup(
        "claims",
        vec![message("m1", "hello"), ok(json!({}))],
        Some(r#"echo "answer: $1""#),
        Extra::default(),
    )
    .await;
    assert!(s.host.step().await);
    let calls = s.svc.calls();
    assert_eq!(calls[0].method, "GET");
    assert_eq!(
        calls[0].url,
        "/internal/v1/namespaces/ns/workspaces/k1/messages/next?wait=1"
    );
    assert_eq!(calls[0].auth.as_deref(), Some("Bearer tok"));
    assert_eq!(calls[1].method, "POST");
    assert_eq!(
        calls[1].url,
        "/internal/v1/namespaces/ns/workspaces/k1/messages/m1/result"
    );
    assert_eq!(s.svc.body(1), json!({"answer": "answer: hello\n"}));
}

#[tokio::test]
async fn preserves_repo_keys_and_exposes_the_workspace_branch() {
    let s = setup(
        "workspace-branch",
        vec![message("m1", "hello"), ok(json!({}))],
        Some(r#"printf '%s' "$WORKSPACE_BRANCH""#),
        Extra {
            workspace: Some("ns/gh:acme/app:issue:42"),
            ..Default::default()
        },
    )
    .await;
    assert!(s.host.step().await);
    assert_eq!(
        s.svc.calls()[0].url,
        "/internal/v1/namespaces/ns/workspaces/gh%3Aacme%2Fapp%3Aissue%3A42/messages/next?wait=1"
    );
    assert_eq!(s.svc.result(), json!({"answer": "ws/gh/acme/app/issue/42"}));
}

#[tokio::test]
async fn waits_for_background_tasks_up_to_the_workspace_ttl() {
    let cmd = r#"printf '%s' "$COPILOT_TASK_WAIT_TIMEOUT_SECONDS""#;
    let with_ttl = ok(
        json!({"id": "m1", "text": "hi", "status": "running", "createdAt": "1970-01-01T00:00:00.000Z", "ttlSeconds": 86400}),
    );
    let s = setup(
        "task-wait",
        vec![with_ttl, ok(json!({}))],
        Some(cmd),
        Extra::default(),
    )
    .await;
    assert!(s.host.step().await);
    assert_eq!(s.svc.result(), json!({"answer": "86400"}));

    let s = setup(
        "task-wait-default",
        vec![message("m1", "hi"), ok(json!({}))],
        Some(cmd),
        Extra::default(),
    )
    .await;
    assert!(s.host.step().await);
    assert_eq!(s.svc.result(), json!({"answer": "1209600"}));
}

#[tokio::test]
async fn ends_the_turn_and_leaves_background_processes_running() {
    let s = setup(
        "leftovers",
        vec![message("m1", "hello"), ok(json!({}))],
        Some(r#"sleep 30 & echo $! > bg.pid; echo done"#),
        Extra::default(),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(10), s.host.step())
        .await
        .expect("the turn ends without waiting for its background processes");
    assert_eq!(s.svc.result(), json!({"answer": "done\n"}));
    let pid = std::fs::read_to_string(s.home.join("bg.pid")).unwrap();
    let pid: i32 = pid.trim().parse().unwrap();
    // SAFETY: signal 0 only checks the process exists; then stop it.
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        0,
        "background process survives the turn"
    );
    unsafe { libc::kill(pid, libc::SIGKILL) };
}

#[tokio::test]
async fn reports_a_non_zero_exit_as_an_error_with_the_stderr_tail() {
    let s = setup(
        "exit",
        vec![message("m1", "x"), ok(json!({}))],
        Some("echo boom >&2; exit 3"),
        Extra::default(),
    )
    .await;
    s.host.step().await;
    assert_eq!(s.svc.body(1), json!({"error": "exit 3: boom\n"}));
}

#[tokio::test]
async fn returns_false_when_no_message_arrives() {
    let s = setup("none", vec![], Some("true"), Extra::default()).await;
    assert!(!s.host.step().await);
}

#[tokio::test]
async fn retries_after_a_server_error() {
    let s = setup(
        "retry",
        vec![status(503, ""), message("m1", "again"), ok(json!({}))],
        Some(r#"echo "$1""#),
        Extra::default(),
    )
    .await;
    assert!(s.host.step().await);
    let methods: Vec<_> = s.svc.calls().into_iter().map(|c| c.method).collect();
    assert_eq!(methods, ["GET", "GET", "POST"]);
}

#[tokio::test]
async fn ships_new_complete_session_log_lines_by_byte_offset() {
    let write = concat!(
        r#"d="$COPILOT_HOME/session-state/$WORKSPACES_SESSION_ID"; mkdir -p "$d"; "#,
        r#"printf '{"type":"user.message","id":"%s"}\n{"partial":' "$1" >> "$d/events.jsonl""#
    );
    let s = setup(
        "ship",
        vec![
            message("m1", "a"),
            ok(json!({})),
            ok(json!({})),
            message("m2", "b"),
            ok(json!({})),
            ok(json!({})),
        ],
        Some(write),
        Extra::default(),
    )
    .await;
    s.host.step().await;
    s.host.step().await;
    let events: Vec<Value> = s
        .svc
        .calls()
        .into_iter()
        .filter(|c| c.url.ends_with("/events"))
        .map(|c| serde_json::from_str(&c.body).unwrap())
        .collect();
    assert_eq!(
        events,
        [
            json!({"offset": 0, "lines": [r#"{"type":"user.message","id":"a"}"#]}),
            json!({"offset": 33, "lines": [r#"{"partial":{"type":"user.message","id":"b"}"#]}),
        ]
    );
    assert_eq!(
        std::fs::read_to_string(s.home.join(".ws/events-offset")).unwrap(),
        "77"
    );
}

#[tokio::test]
async fn starts_the_copilot_session_on_the_first_turn_and_resumes_it_later() {
    // A stand-in `copilot` that prints its arguments.
    let bin = scratch("copilot-bin");
    std::fs::write(bin.join("copilot"), "#!/bin/sh\necho \"$@\"\n").unwrap();
    std::fs::set_permissions(
        bin.join("copilot"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let s = setup(
        "session",
        vec![
            message_with("m1", "one", "rules"),
            ok(json!({})),
            message_with("m2", "two", "rules"),
            ok(json!({})),
            message_with("m3", "three", "rules"),
            ok(json!({})),
        ],
        None,
        Extra {
            path: Some(bin),
            ..Default::default()
        },
    )
    .await;
    s.host.step().await;
    s.host.step().await;
    let id = session_id_for("ns/k1");
    assert_eq!(
        s.svc.body(1)["answer"],
        format!("-p rules\n\none --allow-all --no-ask-user --no-auto-update --silent --session-id {id}\n")
    );
    assert_eq!(
        s.svc.body(3)["answer"],
        format!("-p two --allow-all --no-ask-user --no-auto-update --silent --resume={id}\n")
    );
    let marker = s.home.join("workspaces-session-started");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), id);
    // A lost session starts over, with the instructions again.
    std::fs::remove_file(&marker).unwrap();
    s.host.step().await;
    assert_eq!(
        s.svc.body(5)["answer"],
        format!("-p rules\n\nthree --allow-all --no-ask-user --no-auto-update --silent --session-id {id}\n")
    );
}

#[tokio::test]
async fn fails_a_turn_re_delivered_after_a_restart_instead_of_running_it_again() {
    let s = setup(
        "restart",
        vec![
            message("m1", "one"),
            ok(json!({})),
            message("m2", "two"),
            ok(json!({})),
        ],
        Some(r#"touch "ran-$1"; echo "$1""#),
        Extra::default(),
    )
    .await;
    std::fs::create_dir(s.home.join(".ws")).unwrap();
    std::fs::write(s.home.join(".ws/current.json"), r#"{"messageId":"m1"}"#).unwrap();
    s.host.step().await;
    assert!(!s.home.join("ran-one").exists());
    assert_eq!(
        s.svc.calls()[1].url,
        "/internal/v1/namespaces/ns/workspaces/k1/messages/m1/result"
    );
    assert_eq!(s.svc.body(1), json!({"error": RESTARTED_ERROR}));
    assert!(!s.home.join(".ws/current.json").exists());

    // The loop carries on with the next message as usual.
    s.host.step().await;
    assert!(s.home.join("ran-two").exists());
    assert!(!s.home.join(".ws/current.json").exists());
}

#[tokio::test]
async fn marks_the_turn_in_progress_and_heartbeats_while_it_runs() {
    let s = setup(
        "heartbeat",
        vec![message("m1", "x"), ok(json!({}))],
        Some("cat .ws/current.json > seen; sleep 0.3; echo ok"),
        Extra::default(),
    )
    .await;
    s.host.step().await;
    let seen: Value =
        serde_json::from_str(&std::fs::read_to_string(s.home.join("seen")).unwrap()).unwrap();
    assert_eq!(seen, json!({"messageId": "m1"}));
    assert!(s
        .svc
        .calls()
        .iter()
        .any(|c| c.url.ends_with("/messages/m1/heartbeat")));
}

#[tokio::test]
async fn retries_the_result_until_the_service_is_back() {
    let s = setup(
        "result-retry",
        vec![
            message("m1", "x"),
            status(503, ""),
            status(502, ""),
            ok(json!({})),
        ],
        Some("echo ok"),
        Extra::default(),
    )
    .await;
    s.host.step().await;
    assert_eq!(
        s.svc
            .calls()
            .iter()
            .filter(|c| c.url.ends_with("/result"))
            .count(),
        3
    );
}

#[tokio::test]
async fn drops_a_result_the_service_refuses_with_409() {
    let s = setup(
        "conflict",
        vec![message("m1", "x"), status(409, "lost")],
        Some("echo ok"),
        Extra::default(),
    )
    .await;
    assert!(s.host.step().await);
    assert_eq!(
        s.svc
            .calls()
            .iter()
            .filter(|c| c.url.ends_with("/result"))
            .count(),
        1
    );
    assert!(!s.home.join(".ws/current.json").exists());
}

#[tokio::test]
async fn hands_the_agent_github_app_credentials_via_files_refreshes_and_removes_them() {
    let cmd = [
        r#"echo "env=[$COPILOT_GITHUB_TOKEN$GH_TOKEN$GITHUB_TOKEN]""#,
        r#"echo "askpass=$("$CAPI_OAUTH_TOKEN_ASKPASS")""#,
        r#"test "$GITHUB_ASKPASS" = "$CAPI_OAUTH_TOKEN_ASKPASS" && echo same"#,
        r#"dir=$(dirname "$GITHUB_ASKPASS")"#,
        r#"stat -c "%a" "$dir" "$dir/token" "$dir/askpass""#,
        r#"printf "protocol=https\nhost=github.com\n\n" | git credential fill"#,
        "sleep 0.4",
        r#"echo "refreshed=$("$GITHUB_ASKPASS")""#,
        r#"echo "dir=$dir""#,
    ]
    .join("; ");
    let s = setup(
        "github-app",
        vec![message("m1", "hi"), ok(json!({}))],
        Some(&cmd),
        Extra {
            env: vec![("COPILOT_GITHUB_TOKEN", "leaked")],
            github_tokens: vec!["ghs_one", "ghs_two"],
            ..Default::default()
        },
    )
    .await;
    assert!(s.host.step().await);
    let result = s.svc.result();
    let answer = result["answer"].as_str().unwrap();
    assert!(answer.contains("env=[]"), "{answer}");
    assert!(answer.contains("askpass=ghs_one"), "{answer}");
    assert!(answer.contains("same"), "{answer}");
    assert!(answer.contains("700\n600\n700"), "{answer}");
    assert!(
        answer.contains("username=x-access-token\npassword=ghs_one"),
        "{answer}"
    );
    assert!(answer.contains("refreshed=ghs_two"), "{answer}");
    let dir = answer.lines().find_map(|l| l.strip_prefix("dir=")).unwrap();
    assert!(dir.starts_with(s.home.to_str().unwrap()));
    assert!(!Path::new(dir).exists());
}

#[tokio::test]
async fn keeps_the_shared_token_for_copilot_only_when_the_app_token_has_no_copilot_access() {
    let bin = fake_cli("git-only-gh-bin", "gh", r#"echo "gh GH_TOKEN=$GH_TOKEN""#);
    let cmd = [
        r#"echo "copilot=[$COPILOT_GITHUB_TOKEN] env=[$GH_TOKEN$GITHUB_TOKEN]""#,
        r#"echo "askpass=[$CAPI_OAUTH_TOKEN_ASKPASS$GITHUB_ASKPASS]""#,
        "gh auth status",
        r#"printf "protocol=https\nhost=github.com\n\n" | git credential fill"#,
    ]
    .join("; ");
    let s = setup(
        "git-only-app",
        vec![message("m1", "hi"), ok(json!({}))],
        Some(&cmd),
        Extra {
            env: vec![("COPILOT_GITHUB_TOKEN", "pat"), ("GH_TOKEN", "pat")],
            github_tokens: vec!["git:ghs_one"],
            path: Some(bin),
            ..Default::default()
        },
    )
    .await;
    assert!(s.host.step().await);
    let result = s.svc.result();
    let answer = result["answer"].as_str().unwrap();
    assert!(answer.contains("copilot=[pat] env=[]"), "{answer}");
    assert!(answer.contains("askpass=[]"), "{answer}");
    assert!(answer.contains("gh GH_TOKEN=ghs_one"), "{answer}");
    assert!(
        answer.contains("username=x-access-token\npassword=ghs_one"),
        "{answer}"
    );
}

#[tokio::test]
async fn hands_the_shared_token_to_gh_and_git_when_the_namespace_has_no_github_app() {
    let bin = fake_cli("shared-gh-bin", "gh", r#"echo "gh GH_TOKEN=$GH_TOKEN""#);
    let cmd = [
        r#"echo "env=[$COPILOT_GITHUB_TOKEN$GH_TOKEN$GITHUB_TOKEN]""#,
        r#"echo "askpass=$("$CAPI_OAUTH_TOKEN_ASKPASS")""#,
        "gh auth status",
        r#"printf "protocol=https\nhost=github.com\n\n" | git credential fill"#,
        r#"echo "dir=$(dirname "$GITHUB_ASKPASS")""#,
    ]
    .join("; ");
    let s = setup(
        "shared-token",
        vec![message("m1", "hi"), ok(json!({}))],
        Some(&cmd),
        Extra {
            env: vec![("COPILOT_GITHUB_TOKEN", "pat")],
            path: Some(bin),
            ..Default::default()
        },
    )
    .await;
    assert!(s.host.step().await);
    let result = s.svc.result();
    let answer = result["answer"].as_str().unwrap();
    assert!(answer.contains("env=[]"), "{answer}");
    assert!(answer.contains("askpass=pat"), "{answer}");
    assert!(answer.contains("gh GH_TOKEN=pat"), "{answer}");
    assert!(
        answer.contains("username=x-access-token\npassword=pat"),
        "{answer}"
    );
    let dir = answer.lines().find_map(|l| l.strip_prefix("dir=")).unwrap();
    assert!(!Path::new(dir).exists());
}

#[tokio::test]
async fn runs_without_credentials_when_there_is_neither_an_app_nor_a_shared_token() {
    let s = setup(
        "no-token",
        vec![message("m1", "hi"), ok(json!({}))],
        Some(r#"echo "[$GITHUB_ASKPASS]""#),
        Extra::default(),
    )
    .await;
    s.host.step().await;
    assert_eq!(s.svc.result(), json!({"answer": "[]\n"}));
}

#[test]
fn derives_a_stable_v5_shaped_session_id() {
    let id = session_id_for("ns/k1");
    assert_eq!(id, "2624dd3d-4f11-57aa-91bf-ac9c39eb8fcb");
    assert_eq!(id.len(), 36);
    assert_eq!(&id[14..15], "5");
    assert!("89ab".contains(&id[19..20]));
    assert_eq!(encode("a b/ü"), "a%20b%2F%C3%BC");
    assert_eq!(tail("abcdef", 3), "def");
    assert_eq!(parse_offset("x"), 0);
    assert_eq!(parse_offset("77"), 77);
}

#[tokio::test]
async fn exchanges_a_rotated_box_token_and_retries() {
    let s = setup(
        "rotate",
        vec![
            status(401, "Invalid box token"),
            ok(json!({"token": "tok2"})),
            message("m1", "x"),
            ok(json!({})),
        ],
        Some("echo ok"),
        Extra::default(),
    )
    .await;
    assert!(s.host.step().await);
    let calls = s.svc.calls();
    let seen: Vec<_> = calls
        .iter()
        .map(|c| {
            (
                c.url.rsplit('/').next().unwrap(),
                c.auth.as_deref().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("next?wait=1", "Bearer tok"),
            ("token", "Bearer tok"),
            ("next?wait=1", "Bearer tok2"),
            ("result", "Bearer tok2"),
        ]
    );
}

#[tokio::test]
async fn holds_hibernate_before_reporting_when_credentials_cannot_be_wiped() {
    let home = scratch("wipe-fails-root");
    // A file where the credentials dir should be: removing it as a dir fails.
    let creds = home.join("creds");
    std::fs::write(&creds, "x").unwrap();
    let s = setup(
        "wipe-fails",
        vec![message("m1", "x"), ok(json!({})), ok(json!({}))],
        Some("echo ok"),
        Extra {
            credentials_dir: Some(creds),
            ..Default::default()
        },
    )
    .await;
    assert!(s.host.step().await);
    let calls = s.svc.calls();
    assert_eq!(calls[1].method, "PUT");
    assert!(calls[1].url.ends_with("/hibernate-hold"));
    assert!(s.svc.body(1)["reason"]
        .as_str()
        .unwrap()
        .contains("could not wipe credentials"));
    assert!(calls[2].url.ends_with("/result"));
}

fn init_claim(command: &str) -> Reply {
    ok(json!({"status": "running", "command": command}))
}

fn bare_repo(dir: &Path) -> String {
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let sh = |c: &str| {
        let ok = std::process::Command::new("sh")
            .args(["-c", c])
            .current_dir(dir)
            .status()
            .unwrap()
            .success();
        assert!(ok, "{c}");
    };
    sh("cd src && git init -q && echo hi > AGENTS.md && git add . && git -c user.name=t -c user.email=t@t commit -qm init && git clone -q --bare . ../repo.git");
    format!("file://{}/repo.git", dir.display())
}

#[tokio::test]
async fn runs_the_init_command_once_in_the_work_dir_and_streams_its_output() {
    let repos = scratch("init-repos");
    let url = bare_repo(&repos);
    let cmd = format!("git clone -q {url} . && echo cloned && cat AGENTS.md");
    let s = setup(
        "init",
        vec![init_claim(&cmd), ok(json!({})), ok(json!({}))],
        None,
        Extra::default(),
    )
    .await;
    s.host.init().await;
    assert!(s.home.join("AGENTS.md").exists());
    let calls = s.svc.calls();
    assert!(calls[0].url.ends_with("/k1/init"));
    let output: String = calls
        .iter()
        .filter(|c| c.url.ends_with("/init/output"))
        .map(|c| {
            serde_json::from_str::<Value>(&c.body).unwrap()["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(output, "cloned\nhi\n");
    let result = calls
        .iter()
        .find(|c| c.url.ends_with("/init/result"))
        .unwrap();
    assert_eq!(result.body, "{}");
    // A restart doesn't run it again: the local marker re-posts the result.
    let n = calls.len();
    s.host.init().await;
    let calls = s.svc.calls();
    assert_eq!(calls.len(), n + 1);
    assert!(calls[n].url.ends_with("/init/result"));
}

#[tokio::test]
async fn reports_a_failed_init_with_its_log_tail() {
    let s = setup(
        "init-fail",
        vec![
            init_claim("echo oops >&2; exit 3"),
            ok(json!({})),
            ok(json!({})),
        ],
        None,
        Extra::default(),
    )
    .await;
    s.host.init().await;
    let c = s
        .svc
        .calls()
        .into_iter()
        .find(|c| c.url.ends_with("/init/result"))
        .unwrap();
    let body: Value = serde_json::from_str(&c.body).unwrap();
    assert_eq!(body, json!({"error": "exit 3", "logTail": "oops\n"}));
}

#[tokio::test]
async fn fails_an_init_lost_in_a_restart_instead_of_running_it_again() {
    // Already running: the service holds the command back.
    let s = setup(
        "init-lost",
        vec![ok(json!({"status": "running"})), ok(json!({}))],
        None,
        Extra::default(),
    )
    .await;
    s.host.init().await;
    assert_eq!(s.svc.result(), json!({"error": INIT_RESTARTED_ERROR}));
}

#[tokio::test]
async fn skips_init_when_the_service_says_it_finished_or_there_is_none() {
    let s = setup(
        "init-none",
        vec![ok(json!({"status": "done"}))],
        None,
        Extra::default(),
    )
    .await;
    s.host.init().await;
    s.host.init().await;
    // First: claim says done. Second: local marker has no result, asks again (204).
    assert_eq!(s.svc.calls().len(), 2);
}

#[tokio::test]
async fn hands_init_github_credentials_and_wipes_them_after() {
    let creds = scratch("init-creds-dir").join("init");
    let s = setup(
        "init-creds",
        vec![
            init_claim("printf 'protocol=https\nhost=github.com\n\n' | git credential fill > seen"),
            ok(json!({})),
            ok(json!({})),
        ],
        None,
        Extra {
            github_tokens: vec!["ghs_init"],
            init_credentials_dir: Some(creds.clone()),
            ..Extra::default()
        },
    )
    .await;
    s.host.init().await;
    // The work dir only holds what the command wrote (and the host's state after).
    let mut entries: Vec<_> = std::fs::read_dir(&s.home)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    entries.sort();
    assert_eq!(entries, [".ws", "seen"]);
    assert!(std::fs::read_to_string(s.home.join("seen"))
        .unwrap()
        .contains("password=ghs_init"));
    assert!(!creds.exists());
    assert_eq!(s.svc.result(), json!({}));
}

#[tokio::test]
async fn hands_init_the_shared_token_when_the_namespace_has_no_github_app() {
    let creds = scratch("init-shared-dir").join("init");
    let s = setup(
        "init-shared",
        vec![
            init_claim("printf 'protocol=https\nhost=github.com\n\n' | git credential fill > seen; echo \"[$COPILOT_GITHUB_TOKEN]\" >> seen"),
            ok(json!({})),
            ok(json!({})),
        ],
        None,
        Extra {
            env: vec![("COPILOT_GITHUB_TOKEN", "pat")],
            init_credentials_dir: Some(creds.clone()),
            ..Extra::default()
        },
    )
    .await;
    s.host.init().await;
    let seen = std::fs::read_to_string(s.home.join("seen")).unwrap();
    assert!(seen.contains("password=pat\n[]"), "{seen}");
    assert!(!creds.exists());
    assert_eq!(s.svc.result(), json!({}));
}

/// A stand-in agent CLI named `name` that runs `script`.
fn fake_cli(dir: &str, name: &str, script: &str) -> PathBuf {
    let bin = scratch(dir);
    std::fs::write(bin.join(name), format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(
        bin.join(name),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    bin
}

#[tokio::test]
async fn starts_the_claude_session_on_the_first_turn_and_resumes_it_later() {
    // Prints its arguments and env, and saves the session log the way Claude Code does.
    let bin = fake_cli(
        "claude-bin",
        "claude",
        r#"echo "$@ config=$CLAUDE_CONFIG_DIR"
mkdir -p "$CLAUDE_CONFIG_DIR/projects/-work"
for a; do last=$a; done
echo '{"type":"user"}' >> "$CLAUDE_CONFIG_DIR/projects/-work/$last.jsonl""#,
    );
    let s = setup(
        "claude-session",
        // Each turn posts its events, then its result.
        vec![
            message_with("m1", "one", "rules"),
            ok(json!({})),
            ok(json!({})),
            message_with("m2", "two", "rules"),
            ok(json!({})),
            ok(json!({})),
        ],
        None,
        Extra {
            path: Some(bin),
            agent: Agent::Claude,
            ..Default::default()
        },
    )
    .await;
    s.host.step().await;
    s.host.step().await;
    let id = session_id_for("ns/k1");
    let config = s.home.join(".claude");
    let answers: Vec<Value> = s
        .svc
        .calls()
        .iter()
        .filter(|c| c.url.ends_with("/result"))
        .map(|c| serde_json::from_str::<Value>(&c.body).unwrap()["answer"].clone())
        .collect();
    assert_eq!(
        answers,
        [
            format!(
                "-p rules\n\none --dangerously-skip-permissions --session-id {id} config={}\n",
                config.display()
            ),
            format!(
                "-p two --dangerously-skip-permissions --resume {id} config={}\n",
                config.display()
            ),
        ]
    );
    // Claude's session log is shipped like Copilot's.
    let events: Vec<Value> = s
        .svc
        .calls()
        .iter()
        .filter(|c| c.url.ends_with("/events"))
        .map(|c| serde_json::from_str(&c.body).unwrap())
        .collect();
    assert_eq!(events[0]["lines"], json!([r#"{"type":"user"}"#]));
}

#[tokio::test]
async fn resumes_a_claude_session_the_cli_saved_even_if_its_first_turn_failed() {
    let bin = fake_cli("claude-failed-bin", "claude", "echo \"$@\"");
    let s = setup(
        "claude-failed",
        vec![message("m1", "one"), ok(json!({}))],
        None,
        Extra {
            path: Some(bin),
            agent: Agent::Claude,
            ..Default::default()
        },
    )
    .await;
    let id = session_id_for("ns/k1");
    let dir = s.home.join(".claude/projects/-work");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{id}.jsonl")), "").unwrap();
    s.host.step().await;
    assert_eq!(
        s.svc.result()["answer"],
        format!("-p one --dangerously-skip-permissions --resume {id}\n")
    );
}

#[tokio::test]
async fn reports_stdout_when_a_failing_agent_prints_nothing_on_stderr() {
    let bin = fake_cli("claude-login-bin", "claude", "echo 'Not logged in'; exit 1");
    let s = setup(
        "claude-login",
        vec![message("m1", "one"), ok(json!({}))],
        None,
        Extra {
            path: Some(bin),
            agent: Agent::Claude,
            ..Default::default()
        },
    )
    .await;
    s.host.step().await;
    assert_eq!(s.svc.result()["error"], "exit 1: Not logged in\n");
}

#[tokio::test]
async fn fails_the_turn_when_the_agent_user_does_not_exist() {
    let passwd = scratch("passwd").join("passwd");
    std::fs::write(&passwd, "root:x:0:0:root:/root:/bin/sh\n").unwrap();
    let s = setup(
        "no-user",
        vec![message("m1", "one"), ok(json!({}))],
        Some("echo ran"),
        Extra {
            agent_user: Some(AGENT_USER),
            passwd_file: Some(passwd),
            ..Default::default()
        },
    )
    .await;
    s.host.step().await;
    assert_eq!(
        s.svc.result()["error"],
        "exit 1: agent user 'agent' does not exist in the box"
    );
}

#[test]
fn looks_up_a_user_in_passwd() {
    let passwd = "root:x:0:0:root:/root:/bin/sh\nnode:x:1000:1000::/home/node:/bin/bash\n";
    assert_eq!(
        lookup_user(passwd, "node"),
        Some(RunAs {
            name: "node".into(),
            uid: 1000,
            gid: 1000,
            home: "/home/node".into()
        })
    );
    assert_eq!(lookup_user(passwd, "nobody"), None);
}

#[test]
fn parses_the_agent_name() {
    assert_eq!(Agent::parse(""), Some(Agent::Copilot));
    assert_eq!(Agent::parse("copilot"), Some(Agent::Copilot));
    assert_eq!(Agent::parse("claude"), Some(Agent::Claude));
    assert_eq!(Agent::parse("codex"), None);
}

#[tokio::test]
async fn ships_only_the_claude_records_the_transcript_and_usage_need() {
    let bin = fake_cli(
        "claude-filter-bin",
        "claude",
        r#"f="$CLAUDE_CONFIG_DIR/projects/-work/$(echo "$@" | sed 's/.* //').jsonl"
mkdir -p "$(dirname "$f")"
printf '%s\n' '{"type":"api-request-blob","content":"system prompt"}' '{"type":"user","uuid":"u1"}' '{"type":"attachment"}' '{"type":"assistant","uuid":"a1"}' '{"type":"cost-state","totalCostUSD":0.02}' 'not json' >> "$f"
echo ok"#,
    );
    let s = setup(
        "claude-filter",
        vec![message("m1", "one"), ok(json!({})), ok(json!({}))],
        None,
        Extra {
            path: Some(bin),
            agent: Agent::Claude,
            ..Default::default()
        },
    )
    .await;
    s.host.step().await;
    let events: Vec<Value> = s
        .svc
        .calls()
        .iter()
        .filter(|c| c.url.ends_with("/events"))
        .map(|c| serde_json::from_str(&c.body).unwrap())
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0]["lines"],
        json!([
            r#"{"type":"user","uuid":"u1"}"#,
            r#"{"type":"assistant","uuid":"a1"}"#,
            r#"{"type":"cost-state","totalCostUSD":0.02}"#
        ])
    );
}

/// A fake `claude` that answers with what it got: whether its env holds the
/// token, the descriptor it was told to read, and what that descriptor holds.
fn token_probe(name: &str) -> PathBuf {
    fake_cli(
        name,
        "claude",
        r#"fd="${CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR:-none}"
got=""
[ "$fd" = 3 ] && got="$(cat <&3)"
echo "env=$(env | grep -c '^CLAUDE_CODE_OAUTH_TOKEN=') fd=$fd token=$got""#,
    )
}

async fn claude_turn(name: &str, extra: Extra) -> Value {
    let s = setup(
        name,
        vec![message("m1", "one"), ok(json!({}))],
        None,
        Extra {
            path: Some(token_probe(&format!("{name}-bin"))),
            agent: Agent::Claude,
            ..extra
        },
    )
    .await;
    s.host.step().await;
    s.svc.body(s.svc.calls().len() - 1)
}

#[tokio::test]
async fn passes_the_namespace_claude_token_on_a_pipe_not_in_the_env() {
    let body = claude_turn(
        "claude-ns-token",
        Extra {
            agent_token: Some(|| ok(json!({"token": "ns-token"}))()),
            claude_token: Some("box-token"),
            // Even if the env somehow has one, the agent doesn't get it.
            env: vec![("CLAUDE_CODE_OAUTH_TOKEN", "leaked")],
            ..Default::default()
        },
    )
    .await;
    assert_eq!(body, json!({"answer": "env=0 fd=3 token=ns-token\n"}));
}

#[tokio::test]
async fn falls_back_to_the_box_claude_token_without_a_namespace_one() {
    let body = claude_turn(
        "claude-box-token",
        Extra {
            claude_token: Some("box-token"),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(body, json!({"answer": "env=0 fd=3 token=box-token\n"}));
}

#[tokio::test]
async fn runs_claude_without_a_token_descriptor_when_there_is_no_token() {
    let body = claude_turn("claude-no-token", Extra::default()).await;
    assert_eq!(body, json!({"answer": "env=0 fd=none token=\n"}));
}

#[tokio::test]
async fn fails_the_turn_when_the_agent_token_cannot_be_fetched() {
    let body = claude_turn(
        "claude-token-error",
        Extra {
            agent_token: Some(|| StatusCode::CONFLICT.into_response()),
            claude_token: Some("box-token"),
            ..Default::default()
        },
    )
    .await;
    let error = body["error"].as_str().unwrap();
    assert!(error.starts_with("exit 1: agent-token"), "{error}");
}

#[test]
fn keeps_the_claude_token_out_of_the_inherited_env() {
    let opts = HostOptions::new(
        "http://x".into(),
        "tok".into(),
        "ns/k".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp"),
    );
    assert!(opts.base_env.iter().all(|(k, _)| k != CLAUDE_TOKEN_ENV));
}

#[tokio::test]
async fn runs_init_as_the_agent_user_with_its_home() {
    // SAFETY: plain syscalls.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let dir = scratch("init-user-passwd");
    let passwd = dir.join("passwd");
    std::fs::write(
        &passwd,
        format!(
            "agent:x:{uid}:{gid}::{}:/bin/sh\n",
            dir.join("home").display()
        ),
    )
    .unwrap();
    let s = setup(
        "init-user",
        vec![
            init_claim("echo \"$(id -u) $HOME $USER $LOGNAME\"; touch x"),
            ok(json!({})),
            ok(json!({})),
        ],
        None,
        Extra {
            agent_user: Some(AGENT_USER),
            passwd_file: Some(passwd),
            ..Default::default()
        },
    )
    .await;
    s.host.init().await;
    let output: String = s
        .svc
        .calls()
        .iter()
        .filter(|c| c.url.ends_with("/init/output"))
        .map(|c| {
            serde_json::from_str::<Value>(&c.body).unwrap()["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(
        output,
        format!("{uid} {} agent agent\n", dir.join("home").display())
    );
    assert!(s.home.join("x").exists());
    assert_eq!(s.svc.result(), json!({}));
}

#[tokio::test]
async fn fails_init_when_the_agent_user_does_not_exist() {
    let passwd = scratch("init-no-user-passwd").join("passwd");
    std::fs::write(&passwd, "root:x:0:0:root:/root:/bin/sh\n").unwrap();
    let s = setup(
        "init-no-user",
        vec![init_claim("touch x"), ok(json!({}))],
        None,
        Extra {
            agent_user: Some(AGENT_USER),
            passwd_file: Some(passwd),
            ..Default::default()
        },
    )
    .await;
    s.host.init().await;
    assert!(!s.home.join("x").exists());
    assert_eq!(
        s.svc.result(),
        json!({"error": "agent user 'agent' does not exist in the box"})
    );
}

#[tokio::test]
async fn keeps_its_state_out_of_the_work_dir() {
    let state = scratch("state-out-state");
    let s = setup(
        "state-out",
        vec![
            init_claim("touch mine"),
            ok(json!({})),
            message("m1", "one"),
            ok(json!({})),
        ],
        Some("echo ok"),
        Extra {
            state_dir: Some(state.clone()),
            ..Default::default()
        },
    )
    .await;
    s.host.init().await;
    s.host.step().await;
    let last = s.svc.calls().last().unwrap().clone();
    assert!(last.url.ends_with("/m1/result"));
    assert_eq!(last.body, json!({"answer": "ok\n"}).to_string());
    assert!(state.join("init.json").exists());
    assert!(!s.home.join(".ws").exists());
    assert!(s.home.join("mine").exists());
}

#[tokio::test]
async fn reports_done_only_for_the_turn_whose_agent_created_the_done_file() {
    let s = setup(
        "done-file",
        vec![
            message("done-1", "end"),
            ok(json!({})),
            message("done-2", "go on"),
            ok(json!({})),
        ],
        Some(r#"[ "$1" = end ] && touch "$WORKSPACE_DONE_FILE"; echo ok"#),
        Extra::default(),
    )
    .await;
    assert!(s.host.step().await);
    assert!(s.host.step().await);
    let results: Vec<Value> = s
        .svc
        .calls()
        .iter()
        .filter(|c| c.url.ends_with("/result"))
        .map(|c| serde_json::from_str(&c.body).unwrap())
        .collect();
    let _ = std::fs::remove_file(std::env::temp_dir().join("workspace-done-done-1"));
    assert_eq!(
        results,
        [
            json!({"answer": "ok\n", "done": true}),
            json!({"answer": "ok\n"}),
        ]
    );
}

#[tokio::test]
async fn a_failed_turn_never_ends_the_workspace() {
    let s = setup(
        "done-failed",
        vec![message("done-3", "x"), ok(json!({}))],
        Some(r#"touch "$WORKSPACE_DONE_FILE"; exit 3"#),
        Extra::default(),
    )
    .await;
    assert!(s.host.step().await);
    let _ = std::fs::remove_file(std::env::temp_dir().join("workspace-done-done-3"));
    assert!(s.svc.result().get("done").is_none());
}
