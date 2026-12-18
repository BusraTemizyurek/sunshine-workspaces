use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine;
use futures::FutureExt;
use serde_json::{json, Value};

use super::*;
use crate::github::{sign_app_jwt, Fetch, FetchResponse, GithubAppDef, Installation};
use crate::types::MessageResult;
use crate::ErrorKind;

fn keys() -> &'static (String, rsa::RsaPublicKey) {
    static K: OnceLock<(String, rsa::RsaPublicKey)> = OnceLock::new();
    K.get_or_init(|| {
        use rsa::pkcs8::EncodePrivateKey;
        let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
        let pem = key
            .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
            .unwrap()
            .to_string();
        (pem, key.to_public_key())
    })
}

fn decode(part: &str) -> Value {
    serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(part)
            .unwrap(),
    )
    .unwrap()
}

#[derive(Debug, Clone)]
struct Call {
    method: String,
    path: String,
    auth: String,
    body: Option<Value>,
}

type Calls = Arc<Mutex<Vec<Call>>>;

/// A fake GitHub API: `routes` maps "METHOD /path" to a status and body.
fn fake_github(routes: Vec<(&str, u16, Option<Value>)>) -> (Fetch, Calls) {
    let routes: HashMap<String, (u16, Option<Value>)> = routes
        .into_iter()
        .map(|(k, s, b)| (k.to_string(), (s, b)))
        .collect();
    let calls: Calls = Default::default();
    let c = calls.clone();
    let fetch: Fetch = Arc::new(move |req| {
        let path = req
            .url
            .trim_start_matches("https://api.github.com")
            .to_string();
        let auth = req
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        c.lock().unwrap().push(Call {
            method: req.method.clone(),
            path: path.clone(),
            auth,
            body: req.body.as_ref().map(|b| serde_json::from_str(b).unwrap()),
        });
        let (status, body) = routes
            .get(&format!("{} {}", req.method, path))
            .cloned()
            .unwrap_or((404, None));
        async move {
            Ok(FetchResponse {
                status,
                body: body.map(|b| b.to_string()).unwrap_or_default(),
            })
        }
        .boxed()
    });
    (fetch, calls)
}

fn token_route() -> (&'static str, u16, Option<Value>) {
    (
        "POST /app/installations/7/access_tokens",
        201,
        Some(json!({ "token": "ghs_1", "expires_at": "2026-01-01T01:00:00Z" })),
    )
}

struct Env {
    core: Core,
    calls: Calls,
    id: String,
    clock: ManualClock,
}

async fn setup(routes: Vec<(&str, u16, Option<Value>)>, installation: Installation) -> Env {
    setup_agent(routes, installation, crate::AgentKind::Copilot, true).await
}

async fn setup_agent(
    routes: Vec<(&str, u16, Option<Value>)>,
    installation: Installation,
    agent: crate::AgentKind,
    copilot: bool,
) -> Env {
    let clock = ManualClock::at("2026-01-01T00:00:00Z");
    let (fetch, calls) = fake_github(routes);
    let mut n = NamespaceDef::new("n", ws_box::BoxSettings::new("fake", "img"));
    n.agent = agent;
    n.github_app = Some(GithubAppDef {
        app_id: 42.0,
        private_key: keys().0.clone(),
        installation,
        permissions: Some(
            [("contents".to_string(), "write".to_string())]
                .into_iter()
                .collect(),
        ),
        copilot,
    });
    let core = create_core(CoreDeps {
        now: clock.clock(),
        fetch: Some(fetch),
        namespaces: vec![
            n,
            NamespaceDef::new("plain", ws_box::BoxSettings::new("fake", "img")),
        ],
        ..Default::default()
    });
    core.workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    let id = core.messages.send(&ctx(), "n", "w", "hi").await.unwrap().id;
    core.messages.next(&ctx(), "n", "w", 0).await.unwrap();
    Env {
        core,
        calls,
        id,
        clock,
    }
}

#[test]
fn signs_rs256_jwt() {
    use rsa::signature::Verifier;
    let (pem, public) = keys();
    let (jwt, exp) = sign_app_jwt(42.0, pem, 1_000_000).unwrap();
    let parts: Vec<&str> = jwt.split('.').collect();
    assert_eq!(decode(parts[0]), json!({ "alg": "RS256", "typ": "JWT" }));
    assert_eq!(
        decode(parts[1]),
        json!({ "iat": 999_940, "exp": 1_000_540, "iss": 42 })
    );
    assert_eq!(exp, 1_000_540);
    let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[2])
        .unwrap();
    let vk = rsa::pkcs1v15::VerifyingKey::<sha2::Sha256>::new(public.clone());
    let sig = rsa::pkcs1v15::Signature::try_from(sig.as_slice()).unwrap();
    vk.verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig)
        .unwrap();
}

#[tokio::test]
async fn claude_namespaces_get_tokens_without_copilot_access() {
    let e = setup_agent(
        vec![token_route()],
        Installation::Id(7.0),
        crate::AgentKind::Claude,
        true,
    )
    .await;
    let t = e.core.github.token(&ctx(), "n", "w", &e.id).await.unwrap();
    assert_eq!((t.token.as_str(), t.copilot), ("ghs_1", false));
    let calls = e.calls.lock().unwrap();
    assert_eq!(
        calls[0].body,
        Some(json!({ "permissions": { "contents": "write" } }))
    );
}

#[tokio::test]
async fn apps_without_copilot_get_tokens_without_copilot_access() {
    let e = setup_agent(
        vec![token_route()],
        Installation::Id(7.0),
        crate::AgentKind::Copilot,
        false,
    )
    .await;
    let t = e.core.github.token(&ctx(), "n", "w", &e.id).await.unwrap();
    assert!(!t.copilot);
    let calls = e.calls.lock().unwrap();
    assert_eq!(
        calls[0].body,
        Some(json!({ "permissions": { "contents": "write" } }))
    );
}

fn paths(calls: &Calls) -> Vec<String> {
    calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| format!("{} {}", c.method, c.path))
        .collect()
}

#[tokio::test]
async fn resolves_installation_by_owner_with_user_fallback() {
    let e = setup(
        vec![
            ("GET /users/me/installation", 200, Some(json!({ "id": 7 }))),
            token_route(),
        ],
        Installation::Owner("me".into()),
    )
    .await;
    let t = e.core.github.token(&ctx(), "n", "w", &e.id).await.unwrap();
    assert_eq!(
        (t.token.as_str(), t.expires_at.as_str()),
        ("ghs_1", "2026-01-01T01:00:00Z")
    );
    assert_eq!(
        paths(&e.calls),
        [
            "GET /orgs/me/installation",
            "GET /users/me/installation",
            "POST /app/installations/7/access_tokens"
        ]
    );
    let calls = e.calls.lock().unwrap();
    assert_eq!(
        calls[2].body,
        Some(
            json!({ "permissions": { "contents": "write", "organization_copilot_requests": "read" } })
        )
    );
    assert_eq!(
        decode(calls[0].auth[7..].split('.').nth(1).unwrap())["iss"],
        json!(42)
    );
}

#[tokio::test]
async fn caches_jwt_and_installation() {
    let e = setup(
        vec![
            ("GET /orgs/acme/installation", 200, Some(json!({ "id": 7 }))),
            token_route(),
        ],
        Installation::Owner("acme".into()),
    )
    .await;
    let gets = |c: &Calls| {
        c.lock()
            .unwrap()
            .iter()
            .filter(|c| c.method == "GET")
            .count()
    };
    let posts = |c: &Calls| {
        c.lock()
            .unwrap()
            .iter()
            .filter(|c| c.method == "POST")
            .map(|c| c.auth.clone())
            .collect::<Vec<_>>()
    };
    e.core.github.token(&ctx(), "n", "w", &e.id).await.unwrap();
    e.clock.advance(60_000);
    e.core.github.token(&ctx(), "n", "w", &e.id).await.unwrap();
    assert_eq!(gets(&e.calls), 1);
    let mints = posts(&e.calls);
    assert_eq!(mints[0], mints[1]);
    e.clock.advance(6 * 60_000);
    e.core.github.token(&ctx(), "n", "w", &e.id).await.unwrap();
    assert_ne!(posts(&e.calls).last().unwrap(), &mints[0]);
    assert_eq!(gets(&e.calls), 2);
}

#[tokio::test]
async fn installation_cache_is_shared_by_app_and_owner_not_owner_alone() {
    let (first_fetch, first_calls) = fake_github(vec![
        ("GET /orgs/acme/installation", 200, Some(json!({ "id": 7 }))),
        token_route(),
    ]);
    let (second_fetch, second_calls) = fake_github(vec![
        ("GET /orgs/acme/installation", 200, Some(json!({ "id": 8 }))),
        (
            "POST /app/installations/8/access_tokens",
            201,
            Some(json!({ "token": "ghs_2", "expires_at": "2026-01-01T01:00:00Z" })),
        ),
    ]);
    let fetch: Fetch = Arc::new(move |req| {
        let auth = &req
            .headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .unwrap()
            .1;
        match decode(auth[7..].split('.').nth(1).unwrap())["iss"]
            .as_u64()
            .unwrap()
        {
            42 => first_fetch(req),
            43 => second_fetch(req),
            app_id => panic!("unexpected app id: {app_id}"),
        }
    });
    let namespaces = [("first", 42.0), ("second", 43.0), ("shared", 42.0)];
    let core = create_core(CoreDeps {
        fetch: Some(fetch),
        namespaces: namespaces
            .iter()
            .map(|(name, app_id)| {
                let mut n = NamespaceDef::new(name, ws_box::BoxSettings::new("fake", "img"));
                n.github_app = Some(GithubAppDef {
                    app_id: *app_id,
                    private_key: keys().0.clone(),
                    installation: Installation::Owner("acme".into()),
                    permissions: None,
                    copilot: false,
                });
                n
            })
            .collect(),
        ..Default::default()
    });
    for (name, app_id) in namespaces {
        core.workspaces
            .create(&ctx(), name, "w", Default::default())
            .await
            .unwrap();
        let id = core
            .messages
            .send(&ctx(), name, "w", "hi")
            .await
            .unwrap()
            .id;
        core.messages.next(&ctx(), name, "w", 0).await.unwrap();
        for _ in 0..2 {
            let token = core.github.token(&ctx(), name, "w", &id).await.unwrap();
            assert_eq!(token.token, if app_id == 42.0 { "ghs_1" } else { "ghs_2" });
        }
    }
    assert_eq!(
        paths(&first_calls),
        [
            "GET /orgs/acme/installation",
            "POST /app/installations/7/access_tokens",
            "POST /app/installations/7/access_tokens",
            "POST /app/installations/7/access_tokens",
            "POST /app/installations/7/access_tokens",
        ]
    );
    assert_eq!(
        paths(&second_calls),
        [
            "GET /orgs/acme/installation",
            "POST /app/installations/8/access_tokens",
            "POST /app/installations/8/access_tokens",
        ]
    );
}

#[tokio::test]
async fn does_not_cache_missing_installation() {
    let e = setup(vec![], Installation::Owner("ghost".into())).await;
    assert!(e.core.github.token(&ctx(), "n", "w", &e.id).await.is_err());
    assert!(e.core.github.token(&ctx(), "n", "w", &e.id).await.is_err());
    assert_eq!(e.calls.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn not_found_without_app_conflict_when_not_running() {
    let e = setup(vec![], Installation::Id(7.0)).await;
    assert_eq!(
        e.core
            .github
            .token(&ctx(), "plain", "w", "m")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        e.core
            .github
            .token(&ctx(), "n", "w", "nope")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
}

#[tokio::test]
async fn revokes_tokens_when_message_finishes() {
    let e = setup(
        vec![token_route(), ("DELETE /installation/token", 204, None)],
        Installation::Id(7.0),
    )
    .await;
    e.core.github.token(&ctx(), "n", "w", &e.id).await.unwrap();
    e.core
        .messages
        .complete(
            &ctx(),
            "n",
            "w",
            &e.id,
            &MessageResult::Answer {
                answer: "ok".into(),
                done: false,
            },
        )
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let last = e.calls.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        (last.method.as_str(), last.path.as_str(), last.auth.as_str()),
        ("DELETE", "/installation/token", "Bearer ghs_1")
    );
}

#[tokio::test]
async fn init_tokens_need_a_running_init_and_are_revoked_when_it_finishes() {
    let clock = ManualClock::at("2026-01-01T00:00:00Z");
    let (fetch, calls) = fake_github(vec![
        token_route(),
        ("DELETE /installation/token", 204, None),
    ]);
    let mut n = NamespaceDef::new("n", ws_box::BoxSettings::new("fake", "img"));
    n.init = Some("true".into());
    n.github_app = Some(GithubAppDef {
        app_id: 42.0,
        private_key: keys().0.clone(),
        installation: Installation::Id(7.0),
        permissions: None,
        copilot: true,
    });
    let core = create_core(CoreDeps {
        now: clock.clock(),
        fetch: Some(fetch),
        namespaces: vec![n],
        ..Default::default()
    });
    core.workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    let pending = core.github.init_token(&ctx(), "n", "w").await.unwrap_err();
    assert_eq!(pending.kind, ErrorKind::Conflict);
    core.messages.init_claim(&ctx(), "n", "w").await.unwrap();
    let t = core.github.init_token(&ctx(), "n", "w").await.unwrap();
    assert_eq!(t.token, "ghs_1");
    core.messages
        .init_result(&ctx(), "n", "w", None, None)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let last = calls.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        (last.method.as_str(), last.auth.as_str()),
        ("DELETE", "Bearer ghs_1")
    );
    let done = core.github.init_token(&ctx(), "n", "w").await.unwrap_err();
    assert_eq!(done.kind, ErrorKind::Conflict);
}
