use std::sync::Arc;

use serde_json::json;

use super::*;
use crate::store::ExpiryRow;
use crate::types::{
    CreateWorkspace, LifecycleKind, LifecycleTrigger, MessageResult, WorkspaceListQuery,
    WorkspaceState,
};

const HOUR: i64 = 3_600_000;

struct Env {
    core: Core,
    store: Store,
    backend: Arc<ws_store::MemoryStore>,
    rt: Arc<Flaky>,
    rec: Arc<Recorder>,
    clock: ManualClock,
}

fn setup() -> Env {
    let clock = ManualClock::at("2026-01-01T00:00:00Z");
    let rt = Flaky::new();
    let rec = Arc::new(Recorder::default());
    let backend = Arc::new(ws_store::memory_store());
    let store = Store::new(backend.clone(), Arc::new(ws_store::memory_transcripts()));
    let mut n = ns("n");
    n.default_ttl = "PT1H".into();
    let core = create_core(CoreDeps {
        store: store.clone(),
        now: clock.clock(),
        namespaces: vec![n],
        runtime_for: Some(runtime_for(rt.clone())),
        observer: Some(rec.clone()),
        ..Default::default()
    });
    Env {
        core,
        store,
        backend,
        rt,
        rec,
        clock,
    }
}

fn row(key: &str, at: &str) -> ExpiryRow {
    ExpiryRow {
        key: key.into(),
        expires_at: at.into(),
    }
}

#[tokio::test]
async fn terminates_expired_and_keeps_rest() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "old", Default::default())
        .await
        .unwrap();
    e.core
        .workspaces
        .create(
            &ctx(),
            "n",
            "long",
            CreateWorkspace {
                ttl: Some("PT3H".into()),
                labels: None,
                instructions: None,
            },
        )
        .await
        .unwrap();
    e.clock.advance(HOUR);
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert_eq!(r.terminated.len(), 1);
    assert_eq!(
        (
            r.terminated[0].namespace.as_str(),
            r.terminated[0].key.as_str(),
            r.terminated[0].expires_at.as_str()
        ),
        ("n", "old", "2026-01-01T01:00:00.000Z")
    );
    assert_eq!((r.skipped, r.failed), (0, 0));
    assert_eq!(e.rt.destroyed.lock().unwrap().len(), 1);
    let old = e.core.workspaces.get(&ctx(), "n", "old").await.unwrap();
    assert_eq!(
        (old.state, old.expires_at.as_str()),
        (WorkspaceState::Terminated, "2026-01-31T01:00:00.000Z")
    );
    assert!(e.core.workspaces.get(&ctx(), "n", "long").await.is_ok());
    assert_eq!(e.store.count_workspaces("n").await.unwrap(), 2.0);
    let last = e.rec.events.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        (last.kind, last.trigger, last.ok),
        (LifecycleKind::Terminate, LifecycleTrigger::Expiry, true)
    );
}

#[tokio::test]
async fn retention_removes_terminated_record() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    e.core.messages.send(&ctx(), "n", "w", "hi").await.unwrap();
    e.core.workspaces.terminate(&ctx(), "n", "w").await.unwrap();
    e.clock.advance(29 * 24 * HOUR);
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert!(r.removed.is_empty());
    assert!(e.core.workspaces.get(&ctx(), "n", "w").await.is_ok());
    e.clock.advance(24 * HOUR);
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert_eq!((r.removed.len(), r.terminated.len()), (1, 0));
    assert!(e.core.workspaces.get(&ctx(), "n", "w").await.is_err());
    assert!(e.store.list_messages("n", "w").await.unwrap().is_empty());
    assert!(e.store.list_lifecycle("n", "w").await.unwrap().is_empty());
    assert_eq!(e.store.count_workspaces("n").await.unwrap(), 0.0);
    assert!(e
        .store
        .expired("n", "2028-01-01T00:00:00.000Z", 10)
        .await
        .unwrap()
        .is_empty());
    let last = e.rec.events.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        (last.kind, last.trigger),
        (LifecycleKind::Delete, LifecycleTrigger::Retention)
    );
}

#[tokio::test]
async fn extends_expiry_on_activity() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    e.clock.advance(HOUR / 2);
    e.core.messages.send(&ctx(), "n", "w", "hi").await.unwrap();
    let m = e
        .core
        .messages
        .next(&ctx(), "n", "w", 0)
        .await
        .unwrap()
        .unwrap();
    e.core
        .messages
        .complete(
            &ctx(),
            "n",
            "w",
            &m.id,
            &MessageResult::Answer {
                answer: "ok".into(),
                done: false,
            },
        )
        .await
        .unwrap();
    e.clock.advance(HOUR / 2);
    assert!(e
        .core
        .workspaces
        .sweep_expired(&ctx())
        .await
        .unwrap()
        .terminated
        .is_empty());
    e.clock.advance(HOUR / 2);
    assert_eq!(
        e.core
            .workspaces
            .sweep_expired(&ctx())
            .await
            .unwrap()
            .terminated
            .len(),
        1
    );
}

#[tokio::test]
async fn skips_busy_workspace() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    e.core.messages.send(&ctx(), "n", "w", "hi").await.unwrap();
    e.clock.advance(2 * HOUR);
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert!(r.terminated.is_empty());
    assert_eq!(r.skipped, 1);
    e.core.messages.next(&ctx(), "n", "w", 0).await.unwrap();
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert!(r.terminated.is_empty());
    assert_eq!(r.skipped, 1);
    assert!(e.core.workspaces.get(&ctx(), "n", "w").await.is_ok());
}

#[tokio::test]
async fn overlapping_calls_share_one_pass() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    e.clock.advance(HOUR);
    let hold = e.rt.gate.write().await;
    let (c1, c2) = (e.core.workspaces.clone(), e.core.workspaces.clone());
    let first = tokio::spawn(async move { c1.sweep_expired(&ctx()).await });
    tokio::task::yield_now().await;
    let second = tokio::spawn(async move { c2.sweep_expired(&ctx()).await });
    tokio::task::yield_now().await;
    drop(hold);
    let (a, b) = (
        first.await.unwrap().unwrap(),
        second.await.unwrap().unwrap(),
    );
    assert_eq!(a, b);
    assert_eq!(e.rt.destroyed.lock().unwrap().len(), 1);
    assert!(e
        .core
        .workspaces
        .sweep_expired(&ctx())
        .await
        .unwrap()
        .terminated
        .is_empty());
}

#[tokio::test]
async fn keeps_record_when_destroy_fails_and_retries() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    e.clock.advance(HOUR);
    *e.rt.fail_destroy.lock().unwrap() = Some("boom".into());
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert!(r.terminated.is_empty());
    assert_eq!(r.failed, 1);
    assert_eq!(
        e.core.workspaces.get(&ctx(), "n", "w").await.unwrap().state,
        WorkspaceState::Terminating
    );
    let last = e.rec.events.lock().unwrap().last().cloned().unwrap();
    assert_eq!((last.kind, last.ok), (LifecycleKind::Terminate, false));
    *e.rt.fail_destroy.lock().unwrap() = None;
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert_eq!((r.terminated.len(), r.skipped), (0, 1));
    e.clock.advance(5 * 60_000);
    assert_eq!(
        e.core
            .workspaces
            .sweep_expired(&ctx())
            .await
            .unwrap()
            .terminated
            .len(),
        1
    );
}

#[tokio::test]
async fn expiry_index_follows_writes() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    assert_eq!(
        e.store
            .expired("n", "2026-01-01T01:00:00.000Z", 10)
            .await
            .unwrap(),
        vec![row("w", "2026-01-01T01:00:00.000Z")]
    );
    e.clock.advance(HOUR / 2);
    e.core.messages.send(&ctx(), "n", "w", "hi").await.unwrap();
    assert!(e
        .store
        .expired("n", "2026-01-01T01:00:00.000Z", 10)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        e.store
            .expired("n", "2026-01-01T02:00:00.000Z", 10)
            .await
            .unwrap(),
        vec![row("w", "2026-01-01T01:30:00.000Z")]
    );
    e.core.workspaces.terminate(&ctx(), "n", "w").await.unwrap();
    assert_eq!(
        e.store
            .expired("n", "2027-01-01T00:00:00.000Z", 10)
            .await
            .unwrap(),
        vec![row("w", "2026-01-31T00:30:00.000Z")]
    );
    let l = e
        .core
        .workspaces
        .list(
            &ctx(),
            "n",
            WorkspaceListQuery {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(l.items.len(), 1);
}

#[tokio::test]
async fn expiry_index_backfilled_once() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    let r = row("w", "2026-01-01T01:00:00.000Z");
    e.store.drop_expiry("n", &r).await.unwrap();
    assert!(e
        .store
        .expired("n", "2027-01-01T00:00:00.000Z", 10)
        .await
        .unwrap()
        .is_empty());
    e.store.backfill_expiry("n").await.unwrap();
    e.store.backfill_expiry("n").await.unwrap();
    assert_eq!(
        e.store
            .expired("n", "2027-01-01T00:00:00.000Z", 10)
            .await
            .unwrap(),
        vec![r]
    );
}

#[tokio::test]
async fn sweep_drops_stale_rows() {
    use ws_store::{Backend, Op};
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    e.backend
        .batch(vec![Op::put(
            "workspaces/n",
            "~exp/2026-01-01T00:30:00.000Z/w",
            json!({ "key": "w", "expiresAt": "2026-01-01T00:30:00.000Z" }),
            None,
        )])
        .await
        .unwrap();
    e.clock.advance(HOUR * 3 / 4);
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert_eq!((r.terminated.len(), r.skipped, r.failed), (0, 0, 0));
    assert!(e.core.workspaces.get(&ctx(), "n", "w").await.is_ok());
    assert_eq!(
        e.store
            .expired("n", "2027-01-01T00:00:00.000Z", 10)
            .await
            .unwrap(),
        vec![row("w", "2026-01-01T01:00:00.000Z")]
    );
}

async fn finish(e: &Env, done: bool) -> String {
    let m = e
        .core
        .messages
        .next(&ctx(), "n", "w", 0)
        .await
        .unwrap()
        .unwrap();
    let result = MessageResult::Answer {
        answer: "ok".into(),
        done,
    };
    e.core
        .messages
        .complete(&ctx(), "n", "w", &m.id, &result)
        .await
        .unwrap();
    m.id
}

async fn swept(e: &Env) -> usize {
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    r.terminated.len()
}

#[tokio::test]
async fn ends_a_workspace_its_agent_is_done_with_and_keeps_the_answer() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    e.core.messages.send(&ctx(), "n", "w", "hi").await.unwrap();
    let id = finish(&e, true).await;
    assert_eq!(swept(&e).await, 1);
    let w = e.core.workspaces.get(&ctx(), "n", "w").await.unwrap();
    assert_eq!(w.state, WorkspaceState::Terminated);
    let list = e.core.messages.list(&ctx(), "n", "w").await.unwrap();
    let m = list.items.iter().find(|m| m.id == id).unwrap();
    assert_eq!(m.answer.as_deref(), Some("ok"));
}

#[tokio::test]
async fn a_message_queued_meanwhile_keeps_a_done_workspace() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    for text in ["merged", "wait, one more thing"] {
        e.core.messages.send(&ctx(), "n", "w", text).await.unwrap();
    }
    finish(&e, true).await;
    assert_eq!(swept(&e).await, 0);
    // The next turn didn't ask again, so the workspace is back on its TTL.
    finish(&e, false).await;
    assert_eq!(swept(&e).await, 0);
    e.clock.advance(HOUR);
    assert_eq!(swept(&e).await, 1);
}
