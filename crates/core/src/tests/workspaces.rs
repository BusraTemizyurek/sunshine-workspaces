use std::sync::{Arc, Mutex};

use serde_json::json;
use ws_box::{fake_runtime, BoxRuntime, BoxSettings};

use super::*;
use crate::namespaces::ListQuery;
use crate::types::WorkspaceState;
use crate::types::{CreateWorkspace, Labels, UpdateWorkspace, WorkspaceListQuery};
use crate::ErrorKind;

const T0: &str = "2026-01-01T00:00:00Z";

fn setup() -> Core {
    core_with(&ManualClock::at(T0), vec![ns("team-a"), ns("team-b")], None)
}

fn labels(pairs: &[(&str, &str)]) -> Labels {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn ttl(t: &str) -> CreateWorkspace {
    CreateWorkspace {
        ttl: Some(t.into()),
        labels: None,
        instructions: None,
    }
}

fn with_labels(l: &[(&str, &str)]) -> CreateWorkspace {
    CreateWorkspace {
        ttl: None,
        labels: Some(labels(l)),
        instructions: None,
    }
}

fn list(limit: usize) -> WorkspaceListQuery {
    WorkspaceListQuery {
        limit,
        ..Default::default()
    }
}

#[tokio::test]
async fn create_ready_with_defaults() {
    let core = setup();
    let w = core
        .workspaces
        .create(&ctx(), "team-a", "gh:1:pr:42", Default::default())
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&w).unwrap(),
        json!({
            "key": "gh:1:pr:42",
            "state": "ready",
            "image": "img:1",
            "ttl": "P14D",
            "labels": {},
            "pendingMessages": 0.0,
            "createdAt": "2026-01-01T00:00:00.000Z",
            "lastActiveAt": "2026-01-01T00:00:00.000Z",
            "expiresAt": "2026-01-15T00:00:00.000Z",
        })
    );
}

#[tokio::test]
async fn create_computes_expires_at_from_ttl() {
    let w = setup()
        .workspaces
        .create(&ctx(), "team-a", "w", ttl("P1DT2H30M"))
        .await
        .unwrap();
    assert_eq!(w.expires_at, "2026-01-02T02:30:00.000Z");
}

#[tokio::test]
async fn create_uses_namespace_default_ttl() {
    let mut short = ns("short");
    short.default_ttl = "PT1H".into();
    let core = core_with(&ManualClock::at(T0), vec![short], None);
    let w = core
        .workspaces
        .create(&ctx(), "short", "w", Default::default())
        .await
        .unwrap();
    assert_eq!(
        (w.ttl.as_str(), w.expires_at.as_str()),
        ("PT1H", "2026-01-01T01:00:00.000Z")
    );
}

#[tokio::test]
async fn create_not_found_and_conflict() {
    let core = setup();
    let e = core
        .workspaces
        .create(&ctx(), "missing", "w", Default::default())
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::NotFound);
    core.workspaces
        .create(&ctx(), "team-a", "w", Default::default())
        .await
        .unwrap();
    let e = core
        .workspaces
        .create(&ctx(), "team-a", "w", Default::default())
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Conflict);
    assert!(core
        .workspaces
        .create(&ctx(), "team-b", "w", Default::default())
        .await
        .is_ok());
}

#[tokio::test]
async fn get_returns_or_not_found() {
    let core = setup();
    core.workspaces
        .create(&ctx(), "team-a", "w", Default::default())
        .await
        .unwrap();
    assert_eq!(
        core.workspaces
            .get(&ctx(), "team-a", "w")
            .await
            .unwrap()
            .key,
        "w"
    );
    assert!(core.workspaces.get(&ctx(), "team-a", "x").await.is_err());
    assert!(core.workspaces.get(&ctx(), "missing", "w").await.is_err());
}

#[tokio::test]
async fn list_pages_break_activity_ties_by_key() {
    let core = setup();
    for k in ["c", "a", "b"] {
        core.workspaces
            .create(&ctx(), "team-a", k, Default::default())
            .await
            .unwrap();
    }
    let first = core
        .workspaces
        .list(&ctx(), "team-a", list(2))
        .await
        .unwrap();
    assert_eq!(
        first
            .items
            .iter()
            .map(|w| w.key.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert!(first.next_cursor.is_some());
    let second = core
        .workspaces
        .list(
            &ctx(),
            "team-a",
            WorkspaceListQuery {
                cursor: first.next_cursor,
                limit: 2,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        second
            .items
            .iter()
            .map(|w| w.key.as_str())
            .collect::<Vec<_>>(),
        ["c"]
    );
    assert_eq!(second.next_cursor, None);
    let legacy = core
        .workspaces
        .list(
            &ctx(),
            "team-a",
            WorkspaceListQuery {
                cursor: Some("b".into()),
                ..list(2)
            },
        )
        .await
        .unwrap();
    assert_eq!(legacy, second);
}

#[tokio::test]
async fn list_orders_globally_before_paging_and_filtering() {
    use WorkspaceState::{Failed, Ready, Running, Terminated};

    let clock = ManualClock::at(T0);
    let core = core_with(&clock, vec![ns("team-a")], None);
    for (key, minute, state, env) in [
        ("gh:z", 0, Ready, "dev"),
        ("gh:running", 0, Running, "prod"),
        ("gh:a", 1, Ready, "prod"),
        ("gh:c", 2, Ready, "prod"),
        ("gh:b", 2, Ready, "dev"),
        ("gh:ended-old", 3, Terminated, "prod"),
        ("gh:ended-new", 4, Terminated, "dev"),
        ("other", 5, Ready, "prod"),
        ("gh:failed", 6, Failed, "prod"),
    ] {
        clock.set(T0);
        clock.advance(minute * 60_000);
        core.workspaces
            .create(&ctx(), "team-a", key, with_labels(&[("env", env)]))
            .await
            .unwrap();
        let mut stored = core
            .store
            .get_workspace("team-a", key)
            .await
            .unwrap()
            .unwrap();
        stored.value.state = state;
        assert!(core
            .store
            .update_workspace("team-a", &stored.value, &stored.etag)
            .await
            .unwrap());
    }

    for (mut query, expected) in [
        (
            list(2),
            vec![
                "gh:failed",
                "other",
                "gh:b",
                "gh:c",
                "gh:a",
                "gh:running",
                "gh:z",
                "gh:ended-new",
                "gh:ended-old",
            ],
        ),
        (
            WorkspaceListQuery {
                prefix: Some("gh:".into()),
                ..list(2)
            },
            vec![
                "gh:failed",
                "gh:b",
                "gh:c",
                "gh:a",
                "gh:running",
                "gh:z",
                "gh:ended-new",
                "gh:ended-old",
            ],
        ),
        (
            WorkspaceListQuery {
                state: Some(Ready),
                ..list(2)
            },
            vec!["other", "gh:b", "gh:c", "gh:a", "gh:z"],
        ),
        (
            WorkspaceListQuery {
                state: Some(Terminated),
                ..list(2)
            },
            vec!["gh:ended-new", "gh:ended-old"],
        ),
        (
            WorkspaceListQuery {
                label: vec!["env=prod".into()],
                ..list(2)
            },
            vec![
                "gh:failed",
                "other",
                "gh:c",
                "gh:a",
                "gh:running",
                "gh:ended-old",
            ],
        ),
        (
            WorkspaceListQuery {
                state: Some(Ready),
                prefix: Some("gh:".into()),
                label: vec!["env=prod".into()],
                ..list(2)
            },
            vec!["gh:c", "gh:a"],
        ),
    ] {
        let mut actual = Vec::new();
        loop {
            let page = core
                .workspaces
                .list(&ctx(), "team-a", query.clone())
                .await
                .unwrap();
            assert!(!page.items.is_empty());
            actual.extend(page.items.into_iter().map(|w| w.key));
            assert!(
                actual.len() <= expected.len(),
                "pagination must make progress"
            );
            query.cursor = page.next_cursor;
            if query.cursor.is_none() {
                break;
            }
        }
        assert_eq!(actual, expected);
    }
}

#[tokio::test]
async fn list_cursor_keeps_its_boundary_when_anchor_changes_or_disappears() {
    let clock = ManualClock::at(T0);
    let core = core_with(&clock, vec![ns("team-a")], None);
    for key in ["a", "b", "c"] {
        core.workspaces
            .create(&ctx(), "team-a", key, Default::default())
            .await
            .unwrap();
        clock.advance(60_000);
    }
    let first = core
        .workspaces
        .list(&ctx(), "team-a", list(1))
        .await
        .unwrap();
    assert_eq!(first.items[0].key, "c");
    core.workspaces
        .create(&ctx(), "team-a", "new", Default::default())
        .await
        .unwrap();
    let mut anchor = core
        .store
        .get_workspace("team-a", "c")
        .await
        .unwrap()
        .unwrap();
    clock.advance(60_000);
    anchor.value.last_active_at = crate::time::iso((clock.clock())());
    assert!(core
        .store
        .update_workspace("team-a", &anchor.value, &anchor.etag)
        .await
        .unwrap());
    let refreshed = core
        .workspaces
        .list(&ctx(), "team-a", list(4))
        .await
        .unwrap();
    assert_eq!(
        refreshed
            .items
            .iter()
            .map(|w| w.key.as_str())
            .collect::<Vec<_>>(),
        ["c", "new", "b", "a"]
    );
    let query = WorkspaceListQuery {
        cursor: first.next_cursor,
        ..list(2)
    };
    for remove in [false, true] {
        if remove {
            let anchor = core
                .store
                .get_workspace("team-a", "c")
                .await
                .unwrap()
                .unwrap();
            assert!(core
                .store
                .delete_workspace("team-a", "c", &anchor.etag)
                .await
                .unwrap());
        }
        let page = core
            .workspaces
            .list(&ctx(), "team-a", query.clone())
            .await
            .unwrap();
        assert_eq!(
            page.items
                .iter()
                .map(|w| w.key.as_str())
                .collect::<Vec<_>>(),
            ["b", "a"]
        );
        assert_eq!(page.next_cursor, None);
    }
}

#[tokio::test]
async fn list_filters_by_prefix_and_labels() {
    let core = setup();
    core.workspaces
        .create(
            &ctx(),
            "team-a",
            "gh:1",
            with_labels(&[("env", "dev"), ("team", "x")]),
        )
        .await
        .unwrap();
    core.workspaces
        .create(&ctx(), "team-a", "gh:2", with_labels(&[("env", "prod")]))
        .await
        .unwrap();
    core.workspaces
        .create(&ctx(), "team-a", "ado:1", with_labels(&[("env", "dev")]))
        .await
        .unwrap();
    let r = core
        .workspaces
        .list(
            &ctx(),
            "team-a",
            WorkspaceListQuery {
                prefix: Some("gh:".into()),
                label: vec!["env=dev".into()],
                limit: 50,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        r.items.iter().map(|w| w.key.as_str()).collect::<Vec<_>>(),
        ["gh:1"]
    );
}

#[tokio::test]
async fn list_only_own_namespace_and_not_found() {
    let core = setup();
    core.workspaces
        .create(&ctx(), "team-b", "w", Default::default())
        .await
        .unwrap();
    let r = core
        .workspaces
        .list(&ctx(), "team-a", list(50))
        .await
        .unwrap();
    assert_eq!(
        ws_store::js::stringify(&serde_json::to_value(&r).unwrap()),
        r#"{"items":[]}"#
    );
    let e = core
        .workspaces
        .list(&ctx(), "missing", list(50))
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::NotFound);
}

#[tokio::test]
async fn update_replaces_labels_and_ttl() {
    let core = setup();
    core.workspaces
        .create(&ctx(), "team-a", "w", with_labels(&[("a", "1")]))
        .await
        .unwrap();
    let w = core
        .workspaces
        .update(
            &ctx(),
            "team-a",
            "w",
            UpdateWorkspace {
                ttl: Some("P1D".into()),
                labels: Some(labels(&[("b", "2")])),
                instructions: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(w.ttl, "P1D");
    assert_eq!(w.labels, labels(&[("b", "2")]));
    assert_eq!(w.expires_at, "2026-01-02T00:00:00.000Z");
}

#[tokio::test]
async fn update_keeps_ttl_and_not_found() {
    let core = setup();
    core.workspaces
        .create(&ctx(), "team-a", "w", ttl("P3D"))
        .await
        .unwrap();
    let w = core
        .workspaces
        .update(&ctx(), "team-a", "w", Default::default())
        .await
        .unwrap();
    assert_eq!(w.ttl, "P3D");
    assert!(w.labels.is_empty());
    let e = core
        .workspaces
        .update(&ctx(), "team-a", "x", Default::default())
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::NotFound);
}

#[tokio::test]
async fn terminate_keeps_record_and_key() {
    let core = setup();
    core.workspaces
        .create(&ctx(), "team-a", "w", Default::default())
        .await
        .unwrap();
    let t = core
        .workspaces
        .terminate(&ctx(), "team-a", "w")
        .await
        .unwrap();
    assert_eq!(t.state, WorkspaceState::Terminated);
    let again = core
        .workspaces
        .terminate(&ctx(), "team-a", "w")
        .await
        .unwrap();
    assert_eq!(again, t);
    assert_eq!(core.workspaces.get(&ctx(), "team-a", "w").await.unwrap(), t);
    for e in [
        core.workspaces
            .create(&ctx(), "team-a", "w", Default::default())
            .await
            .unwrap_err(),
        core.workspaces
            .update(&ctx(), "team-a", "w", Default::default())
            .await
            .unwrap_err(),
        core.lifecycle
            .resume(&ctx(), "team-a", "w")
            .await
            .unwrap_err(),
    ] {
        assert_eq!(e.kind, ErrorKind::Conflict);
    }
    let e = core
        .workspaces
        .terminate(&ctx(), "team-a", "missing")
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::NotFound);
}

#[tokio::test]
async fn namespaces_list_with_counts() {
    let core = setup();
    core.workspaces
        .create(&ctx(), "team-a", "w", Default::default())
        .await
        .unwrap();
    let l = core
        .namespaces
        .list(
            &ctx(),
            &ListQuery {
                cursor: None,
                limit: 1,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        ws_store::js::stringify(&serde_json::to_value(&l).unwrap()),
        r#"{"items":[{"name":"team-a","labels":{},"defaultTtl":"P14D","idleTimeout":"PT15M","box":{"type":"fake","image":"img:1"},"githubApp":false,"workspaceCount":1}],"nextCursor":"team-a"}"#
    );
    assert!(core.namespaces.get(&ctx(), "missing").await.is_err());
}

#[tokio::test]
async fn box_created_on_create_destroyed_on_delete() {
    let rt = Arc::new(fake_runtime());
    let core = core_with(&ManualClock::at(T0), vec![ns("team-a")], Some(rt.clone()));
    core.workspaces
        .create(&ctx(), "team-a", "w", Default::default())
        .await
        .unwrap();
    let boxes = rt.boxes();
    let spec = &boxes.values().next().unwrap().spec;
    assert_eq!(
        (
            spec.namespace.as_str(),
            spec.key.as_str(),
            spec.image.as_str()
        ),
        ("team-a", "w", "img:1")
    );
    assert_eq!(
        spec.env.keys().collect::<Vec<_>>(),
        ["WORKSPACES_TOKEN", "WORKSPACES_WORKSPACE"]
    );
    assert_eq!(spec.env["WORKSPACES_WORKSPACE"], "team-a/w");
    let got =
        serde_json::to_value(core.workspaces.get(&ctx(), "team-a", "w").await.unwrap()).unwrap();
    assert!(got.get("boxRef").is_none() && got.get("tokenHash").is_none());
    core.workspaces
        .terminate(&ctx(), "team-a", "w")
        .await
        .unwrap();
    assert!(rt.boxes().is_empty());
}

#[tokio::test]
async fn box_env_selects_the_namespace_agent() {
    let rt = Arc::new(fake_runtime());
    let mut claude = ns("team-a");
    claude.agent = crate::AgentKind::Claude;
    let core = core_with(&ManualClock::at(T0), vec![claude], Some(rt.clone()));
    core.workspaces
        .create(&ctx(), "team-a", "w", Default::default())
        .await
        .unwrap();
    let boxes = rt.boxes();
    let env = &boxes.values().next().unwrap().spec.env;
    assert_eq!(env["WORKSPACES_AGENT"], "claude");
    assert!(!env.contains_key("WORKSPACES_AGENT_USER"));
}

#[tokio::test]
async fn box_failure_is_unavailable_and_persists_nothing() {
    let rt = Flaky::new();
    *rt.fail_create.lock().unwrap() = Some("docker down".into());
    let core = core_with(&ManualClock::at(T0), vec![ns("team-a")], Some(rt));
    let e = core
        .workspaces
        .create(&ctx(), "team-a", "w", Default::default())
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unavailable);
    assert!(core.workspaces.get(&ctx(), "team-a", "w").await.is_err());
}

#[tokio::test]
async fn destroys_with_settings_stored_at_creation() {
    let store = memory();
    let rt = Arc::new(fake_runtime());
    let before = create_core(CoreDeps {
        store: store.clone(),
        namespaces: vec![ns("team-a")],
        runtime_for: Some(runtime_for(rt.clone())),
        ..Default::default()
    });
    before
        .workspaces
        .create(&ctx(), "team-a", "w", Default::default())
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(vec![]));
    let (s, r) = (seen.clone(), rt.clone());
    let after = create_core(CoreDeps {
        store,
        namespaces: vec![NamespaceDef::new(
            "team-a",
            BoxSettings::new("other", "img:2"),
        )],
        runtime_for: Some(Arc::new(move |b: &BoxSettings| {
            s.lock().unwrap().push(b.clone());
            Ok(r.clone() as Arc<dyn BoxRuntime>)
        })),
        ..Default::default()
    });
    after
        .workspaces
        .terminate(&ctx(), "team-a", "w")
        .await
        .unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![BoxSettings::new("fake", "img:1")]
    );
    assert!(rt.boxes().is_empty());
}
