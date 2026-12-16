use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::oneshot;
use ws_box::{BoxCapabilities, BoxError, BoxRef, BoxSpec, Snapshot};

use super::*;
use crate::types::{LifecycleKind, LifecycleTrigger, MessageStatus, WorkspaceState};
use crate::ErrorKind;

struct Gated {
    inner: FakeRuntime,
    snapshot: Snapshot,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
    fail_resume: Mutex<bool>,
}

#[async_trait]
impl BoxRuntime for Gated {
    fn capabilities(&self) -> BoxCapabilities {
        BoxCapabilities {
            snapshot: self.snapshot,
        }
    }
    async fn create(&self, spec: BoxSpec) -> Result<BoxRef, BoxError> {
        self.inner.create(spec).await
    }
    async fn destroy(&self, r: &str) -> Result<(), BoxError> {
        self.inner.destroy(r).await
    }
    async fn hibernate(&self, r: &str) -> Result<BoxRef, BoxError> {
        let g = self.gate.lock().unwrap().take();
        if let Some(g) = g {
            let _ = g.await;
        }
        self.inner.hibernate(r).await
    }
    async fn resume(&self, r: &str) -> Result<BoxRef, BoxError> {
        if std::mem::take(&mut *self.fail_resume.lock().unwrap()) {
            return Err("boom".into());
        }
        self.inner.resume(r).await
    }
}

struct Env {
    core: Core,
    rt: Arc<Gated>,
    clock: ManualClock,
}

impl Env {
    async fn state(&self) -> WorkspaceState {
        self.core
            .workspaces
            .get(&ctx(), "n", "w")
            .await
            .unwrap()
            .state
    }
    fn hold(&self) -> oneshot::Sender<()> {
        let (tx, rx) = oneshot::channel();
        *self.rt.gate.lock().unwrap() = Some(rx);
        tx
    }
}

async fn setup_with(idle: Option<Option<&str>>, snapshot: Snapshot) -> Env {
    let clock = ManualClock::at("2026-01-01T00:00:00Z");
    let rt = Arc::new(Gated {
        inner: fake_runtime(),
        snapshot,
        gate: Mutex::new(None),
        fail_resume: Mutex::new(false),
    });
    let mut n = ns("n");
    if let Some(i) = idle {
        n.idle_timeout = i.map(String::from);
    }
    let core = core_with(&clock, vec![n], Some(rt.clone()));
    core.workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    Env { core, rt, clock }
}

async fn setup() -> Env {
    setup_with(None, Snapshot::Disk).await
}

#[tokio::test]
async fn hibernates_to_snapshot_and_resumes() {
    let e = setup().await;
    assert_eq!(e.rt.inner.boxes().len(), 1);
    assert_eq!(
        e.core
            .lifecycle
            .hibernate(&ctx(), "n", "w")
            .await
            .unwrap()
            .state,
        WorkspaceState::Hibernating
    );
    e.core.lifecycle.settle().await;
    assert_eq!(e.state().await, WorkspaceState::Hibernated);
    assert_eq!(
        (e.rt.inner.boxes().len(), e.rt.inner.snapshots().len()),
        (0, 1)
    );
    assert_eq!(
        e.core
            .lifecycle
            .resume(&ctx(), "n", "w")
            .await
            .unwrap()
            .state,
        WorkspaceState::Resuming
    );
    e.core.lifecycle.settle().await;
    assert_eq!(e.state().await, WorkspaceState::Ready);
    assert_eq!(e.rt.inner.boxes().len(), 1);
    let m = e.core.metrics.get(&ctx(), "n", "w").await.unwrap();
    let events: Vec<_> = m["lifecycle"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["kind"].as_str().unwrap().to_string(),
                e["trigger"].as_str().unwrap().to_string(),
                e["ok"].as_bool().unwrap(),
            )
        })
        .collect();
    let want = [
        (LifecycleKind::Create, LifecycleTrigger::Api),
        (LifecycleKind::Hibernate, LifecycleTrigger::Api),
        (LifecycleKind::Resume, LifecycleTrigger::Api),
    ]
    .map(|(k, t)| (k.as_str().to_string(), t.as_str().to_string(), true));
    assert_eq!(events, want);
    e.core.workspaces.terminate(&ctx(), "n", "w").await.unwrap();
    e.core.lifecycle.settle().await;
    assert_eq!(e.rt.inner.snapshots().len(), 0);
}

#[tokio::test]
async fn refuses_hibernate_when_queued_and_resume_ready_is_noop() {
    let e = setup().await;
    assert_eq!(
        e.core
            .lifecycle
            .resume(&ctx(), "n", "w")
            .await
            .unwrap()
            .state,
        WorkspaceState::Ready
    );
    e.core.messages.send(&ctx(), "n", "w", "hi").await.unwrap();
    assert_eq!(
        e.core
            .lifecycle
            .hibernate(&ctx(), "n", "w")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
}

#[tokio::test]
async fn wakes_on_message() {
    let e = setup().await;
    e.core.lifecycle.hibernate(&ctx(), "n", "w").await.unwrap();
    e.core.lifecycle.settle().await;
    let m = e.core.messages.send(&ctx(), "n", "w", "hi").await.unwrap();
    assert_eq!(m.status, MessageStatus::Queued);
    e.core.lifecycle.settle().await;
    assert_eq!(e.state().await, WorkspaceState::Ready);
}

#[tokio::test]
async fn resumes_after_hibernate_when_message_arrived_mid_hibernate() {
    let e = setup().await;
    let release = e.hold();
    e.core.lifecycle.hibernate(&ctx(), "n", "w").await.unwrap();
    assert_eq!(e.state().await, WorkspaceState::Hibernating);
    e.core.messages.send(&ctx(), "n", "w", "hi").await.unwrap();
    release.send(()).unwrap();
    e.core.lifecycle.settle().await;
    assert_eq!(e.state().await, WorkspaceState::Ready);
    let l = e.core.messages.list(&ctx(), "n", "w").await.unwrap();
    assert_eq!(l.items[0].status, MessageStatus::Queued);
}

#[tokio::test]
async fn hibernates_idle_after_timeout() {
    let e = setup_with(Some(Some("PT10M")), Snapshot::Disk).await;
    e.clock.advance(9 * 60_000);
    e.core.reaper.sweep(&ctx()).await;
    assert_eq!(e.state().await, WorkspaceState::Ready);
    e.clock.advance(2 * 60_000);
    assert_eq!(e.core.reaper.sweep(&ctx()).await.hibernated, 1);
    assert_eq!(e.state().await, WorkspaceState::Hibernated);
}

#[tokio::test]
async fn no_hibernate_when_busy_or_disabled() {
    let busy = setup().await;
    busy.core
        .messages
        .send(&ctx(), "n", "w", "hi")
        .await
        .unwrap();
    busy.clock.advance(60 * 60_000);
    busy.core.reaper.sweep(&ctx()).await;
    assert_eq!(busy.state().await, WorkspaceState::Ready);

    let never = setup_with(Some(None), Snapshot::Disk).await;
    never.clock.advance(24 * 60 * 60_000);
    never.core.reaper.sweep(&ctx()).await;
    assert_eq!(never.state().await, WorkspaceState::Ready);
}

#[tokio::test]
async fn never_hibernates_without_snapshot() {
    let e = setup_with(Some(Some("PT10M")), Snapshot::None).await;
    assert_eq!(
        e.core
            .lifecycle
            .hibernate(&ctx(), "n", "w")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    e.clock.advance(60 * 60_000);
    e.core.reaper.sweep(&ctx()).await;
    assert_eq!(e.state().await, WorkspaceState::Ready);
}

#[tokio::test]
async fn sweep_resumes_hibernated_with_queued_messages() {
    let e = setup().await;
    e.core.lifecycle.hibernate(&ctx(), "n", "w").await.unwrap();
    e.core.lifecycle.settle().await;
    *e.rt.fail_resume.lock().unwrap() = true;
    e.core.messages.send(&ctx(), "n", "w", "hi").await.unwrap();
    e.core.lifecycle.settle().await;
    assert_eq!(e.state().await, WorkspaceState::Hibernated);
    assert_eq!(e.core.reaper.sweep(&ctx()).await.resumed, 1);
    assert_eq!(e.state().await, WorkspaceState::Ready);
}

#[tokio::test]
async fn retries_stuck_transition() {
    let e = setup().await;
    let release = e.hold();
    e.core.lifecycle.hibernate(&ctx(), "n", "w").await.unwrap();
    e.clock.advance(4 * 60_000);
    assert_eq!(e.core.reaper.sweep(&ctx()).await.retried, 0);
    e.clock.advance(2 * 60_000);
    assert_eq!(e.core.reaper.sweep(&ctx()).await.retried, 1);
    assert_eq!(e.state().await, WorkspaceState::Hibernated);
    release.send(()).unwrap();
    e.core.lifecycle.settle().await;
    assert_eq!(e.state().await, WorkspaceState::Hibernated);
}

fn box_token(e: &Env) -> String {
    let boxes = e.rt.inner.boxes();
    boxes.values().next().unwrap().spec.env["WORKSPACES_TOKEN"].clone()
}

async fn cycle(e: &Env) {
    e.core.lifecycle.hibernate(&ctx(), "n", "w").await.unwrap();
    e.core.lifecycle.settle().await;
    e.core.lifecycle.resume(&ctx(), "n", "w").await.unwrap();
    e.core.lifecycle.settle().await;
    assert_eq!(e.state().await, WorkspaceState::Ready);
}

#[tokio::test]
async fn rotates_the_box_token_on_memory_resume() {
    let e = setup_with(None, Snapshot::Memory).await;
    let old = box_token(&e);
    let m = &e.core.messages;
    m.authorize(&ctx(), "n", "w", Some(&old)).await.unwrap();
    cycle(&e).await;
    // The snapshot's token no longer authorizes; it can be exchanged once the host asks.
    let denied = m.authorize(&ctx(), "n", "w", Some(&old)).await;
    assert_eq!(denied.unwrap_err().kind, ErrorKind::Unauthorized);
    let fresh = m.rotate_token(&ctx(), "n", "w", Some(&old)).await.unwrap();
    assert_ne!(fresh, old);
    m.authorize(&ctx(), "n", "w", Some(&fresh)).await.unwrap();
    // Once the new token is used, the captured one is useless.
    let again = m.rotate_token(&ctx(), "n", "w", Some(&old)).await;
    assert_eq!(again.unwrap_err().kind, ErrorKind::Unauthorized);
    let stale = m.rotate_token(&ctx(), "n", "w", Some(&fresh)).await;
    assert_eq!(stale.unwrap_err().kind, ErrorKind::Unauthorized);
    // The next resume rotates the current token.
    cycle(&e).await;
    let next = m
        .rotate_token(&ctx(), "n", "w", Some(&fresh))
        .await
        .unwrap();
    m.authorize(&ctx(), "n", "w", Some(&next)).await.unwrap();
}

#[tokio::test]
async fn keeps_the_box_token_on_disk_resume() {
    let e = setup().await;
    let token = box_token(&e);
    cycle(&e).await;
    let m = &e.core.messages;
    m.authorize(&ctx(), "n", "w", Some(&token)).await.unwrap();
    let r = m.rotate_token(&ctx(), "n", "w", Some(&token)).await;
    assert_eq!(r.unwrap_err().kind, ErrorKind::Unauthorized);
}

#[tokio::test]
async fn a_hibernate_hold_prevents_the_snapshot() {
    let e = setup_with(Some(Some("PT10M")), Snapshot::Memory).await;
    let m = &e.core.messages;
    m.hold_hibernate(&ctx(), "n", "w", Some("credentials not wiped".into()))
        .await
        .unwrap();
    let r = e.core.lifecycle.hibernate(&ctx(), "n", "w").await;
    assert!(r.unwrap_err().message.contains("credentials not wiped"));
    e.clock.advance(11 * 60_000);
    let report = e.core.lifecycle.sweep(&ctx(), &["n".into()]).await.unwrap();
    e.core.lifecycle.settle().await;
    assert_eq!(report.hibernated, 0);
    assert_eq!(e.state().await, WorkspaceState::Ready);
    assert!(e.rt.inner.snapshots().is_empty());
    m.hold_hibernate(&ctx(), "n", "w", None).await.unwrap();
    e.core.lifecycle.hibernate(&ctx(), "n", "w").await.unwrap();
    e.core.lifecycle.settle().await;
    assert_eq!(e.rt.inner.snapshots().len(), 1);
}
