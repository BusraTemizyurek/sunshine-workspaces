use super::*;
use crate::types::{StoredWorkspace, WorkspaceState};
use crate::workspaces::ReconcileReport;
use crate::ErrorKind;
use ws_box::BoxSpec;

const T0: &str = "2026-01-01T00:00:00Z";

fn setup(rt: Arc<dyn BoxRuntime>) -> Core {
    core_with(&ManualClock::at(T0), vec![ns("test")], Some(rt))
}

async fn create(core: &Core, key: &str) -> StoredWorkspace {
    core.workspaces
        .create(&ctx(), "test", key, Default::default())
        .await
        .unwrap();
    core.store
        .get_workspace("test", key)
        .await
        .unwrap()
        .unwrap()
        .value
}

async fn state(core: &Core, key: &str, state: WorkspaceState, empty_ref: bool) {
    let c = core
        .store
        .get_workspace("test", key)
        .await
        .unwrap()
        .unwrap();
    let mut w = c.value;
    w.state = state;
    if empty_ref {
        w.box_ref.clear();
    }
    assert!(core
        .store
        .update_workspace("test", &w, &c.etag)
        .await
        .unwrap());
}

async fn orphan(rt: &dyn BoxRuntime, namespace: &str, key: &str) -> String {
    rt.create(BoxSpec {
        namespace: namespace.into(),
        key: key.into(),
        image: "img:1".into(),
        env: Default::default(),
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn removes_orphans_but_keeps_live_boxes_snapshots_and_other_namespaces() {
    let rt = Arc::new(fake_runtime());
    let core = setup(rt.clone());
    let ready = create(&core, "ready").await;
    create(&core, "sleeping").await;
    core.lifecycle
        .hibernate(&ctx(), "test", "sleeping")
        .await
        .unwrap();
    core.lifecycle.settle().await;
    let outside = orphan(rt.as_ref(), "not-configured", "outside").await;
    let lost = orphan(rt.as_ref(), "test", "orphan").await;
    let lost_snapshot = rt.hibernate(&lost).await.unwrap();
    let duplicate = orphan(rt.as_ref(), "test", "ready").await;
    let report = core.reconcile(&ctx()).await.unwrap();
    assert_eq!(
        report,
        ReconcileReport {
            orphans_removed: 2,
            records_fixed: 0
        }
    );
    assert_eq!(rt.exists(&ready.box_ref).await.unwrap(), Some(true));
    assert_eq!(rt.exists(&outside).await.unwrap(), Some(true));
    assert_eq!(rt.exists(&lost_snapshot).await.unwrap(), Some(false));
    assert_eq!(rt.exists(&duplicate).await.unwrap(), Some(false));
    assert_eq!(
        core.workspaces
            .get(&ctx(), "test", "sleeping")
            .await
            .unwrap()
            .state,
        WorkspaceState::Hibernated
    );
    assert_eq!(
        core.reconcile(&ctx()).await.unwrap(),
        ReconcileReport::default()
    );
}

#[tokio::test]
async fn missing_live_and_snapshot_refs_fail_without_confusing_snapshot_with_missing_box() {
    let rt = Arc::new(fake_runtime());
    let core = setup(rt.clone());
    let ready = create(&core, "ready").await;
    create(&core, "sleeping").await;
    core.lifecycle
        .hibernate(&ctx(), "test", "sleeping")
        .await
        .unwrap();
    core.lifecycle.settle().await;
    let sleeping = core
        .store
        .get_workspace("test", "sleeping")
        .await
        .unwrap()
        .unwrap()
        .value;
    rt.destroy(&ready.box_ref).await.unwrap();
    rt.destroy(&sleeping.box_ref).await.unwrap();
    assert_eq!(core.reconcile(&ctx()).await.unwrap().records_fixed, 2);
    for key in ["ready", "sleeping"] {
        let w = core
            .store
            .get_workspace("test", key)
            .await
            .unwrap()
            .unwrap()
            .value;
        assert_eq!(w.state, WorkspaceState::Failed);
        assert_eq!(w.error.unwrap().title, "Workspace box is missing");
        assert!(w.token_hash.is_none());
    }
    assert_eq!(
        core.reconcile(&ctx()).await.unwrap(),
        ReconcileReport::default()
    );
}

#[tokio::test]
async fn interrupted_creates_fail_and_clean_boxes_even_before_ref_or_record_persistence() {
    let rt = Arc::new(fake_runtime());
    let core = setup(rt.clone());
    create(&core, "with-ref").await;
    create(&core, "before-ref").await;
    state(&core, "with-ref", WorkspaceState::Creating, false).await;
    state(&core, "before-ref", WorkspaceState::Creating, true).await;
    orphan(rt.as_ref(), "test", "before-record").await;
    let report = core.reconcile(&ctx()).await.unwrap();
    assert_eq!(
        report,
        ReconcileReport {
            orphans_removed: 2,
            records_fixed: 2
        }
    );
    assert!(rt.boxes().is_empty());
    for key in ["with-ref", "before-ref"] {
        assert_eq!(
            core.workspaces
                .get(&ctx(), "test", key)
                .await
                .unwrap()
                .state,
            WorkspaceState::Failed
        );
    }
}

#[tokio::test]
async fn interrupted_deletion_finishes_before_or_after_runtime_destroy_and_cancels_messages() {
    let rt = Arc::new(fake_runtime());
    let core = setup(rt.clone());
    for key in ["before-destroy", "after-destroy", "without-ref"] {
        let w = create(&core, key).await;
        core.messages
            .send(&ctx(), "test", key, Default::default())
            .await
            .unwrap();
        if key != "before-destroy" {
            rt.destroy(&w.box_ref).await.unwrap();
        }
        state(
            &core,
            key,
            WorkspaceState::Terminating,
            key == "without-ref",
        )
        .await;
    }
    assert_eq!(core.reconcile(&ctx()).await.unwrap().records_fixed, 3);
    assert!(rt.boxes().is_empty());
    for key in ["before-destroy", "after-destroy", "without-ref"] {
        assert_eq!(
            core.workspaces
                .get(&ctx(), "test", key)
                .await
                .unwrap()
                .state,
            WorkspaceState::Terminated
        );
        assert!(core
            .store
            .list_messages("test", key)
            .await
            .unwrap()
            .iter()
            .all(|m| m.value.status == crate::types::MessageStatus::Cancelled));
    }
}

#[tokio::test]
async fn transient_inventory_or_lookup_errors_do_not_fail_records_or_remove_boxes() {
    let rt = Flaky::new();
    let core = setup(rt.clone());
    create(&core, "ready").await;
    let lost = orphan(rt.as_ref(), "test", "orphan").await;
    *rt.fail_list.lock().unwrap() = Some("engine unavailable".into());
    assert_eq!(
        core.reconcile(&ctx()).await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    *rt.fail_list.lock().unwrap() = None;
    *rt.fail_exists.lock().unwrap() = Some("timeout".into());
    assert_eq!(
        core.reconcile(&ctx()).await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    assert_eq!(
        core.workspaces
            .get(&ctx(), "test", "ready")
            .await
            .unwrap()
            .state,
        WorkspaceState::Ready
    );
    assert!(rt.inner.boxes().contains_key(&lost));
}

#[tokio::test]
async fn unsupported_inventory_skips_cleanup_and_unknown_existence_preserves_records() {
    let rt = Flaky::new();
    let core = setup(rt.clone());
    let w = create(&core, "ready").await;
    rt.destroy(&w.box_ref).await.unwrap();
    let lost = orphan(rt.as_ref(), "test", "orphan").await;
    *rt.unsupported_inventory.lock().unwrap() = true;
    assert_eq!(
        core.reconcile(&ctx()).await.unwrap(),
        ReconcileReport::default()
    );
    assert!(rt.inner.boxes().contains_key(&lost));
}

#[tokio::test]
async fn failed_destroy_aborts_and_retries_interrupted_deletion_on_next_startup() {
    let rt = Flaky::new();
    let core = setup(rt.clone());
    let w = create(&core, "deleting").await;
    state(&core, "deleting", WorkspaceState::Terminating, false).await;
    *rt.fail_destroy.lock().unwrap() = Some("engine unavailable".into());
    assert_eq!(
        core.reconcile(&ctx()).await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    assert_eq!(
        core.workspaces
            .get(&ctx(), "test", "deleting")
            .await
            .unwrap()
            .state,
        WorkspaceState::Terminating
    );
    assert!(rt.inner.boxes().contains_key(&w.box_ref));
    *rt.fail_destroy.lock().unwrap() = None;
    assert_eq!(core.reconcile(&ctx()).await.unwrap().records_fixed, 1);
    assert!(rt.inner.boxes().is_empty());
}

#[tokio::test]
async fn scans_every_workspace_page_and_uses_stored_runtime_settings() {
    let old = Arc::new(fake_runtime());
    let new = Arc::new(fake_runtime());
    let core = create_core(CoreDeps {
        namespaces: vec![ns("test")],
        runtime_for: Some({
            let (old, new) = (old.clone(), new.clone());
            Arc::new(move |settings| {
                Ok(if settings.image == "old" {
                    old.clone()
                } else {
                    new.clone()
                })
            })
        }),
        ..Default::default()
    });
    let template = create(&core, "template").await;
    for i in 0..270 {
        let mut w = template.clone();
        w.key = format!("w-{i:03}");
        w.box_settings = Some(BoxSettings::new("fake", "old"));
        w.box_ref = orphan(old.as_ref(), "test", &w.key).await;
        assert!(core.store.create_workspace("test", &w).await.unwrap());
    }
    let last = core
        .store
        .get_workspace("test", "w-269")
        .await
        .unwrap()
        .unwrap()
        .value;
    old.destroy(&last.box_ref).await.unwrap();
    let lost = orphan(old.as_ref(), "test", "orphan-on-old-runtime").await;
    let report = core.reconcile(&ctx()).await.unwrap();
    assert_eq!(
        report,
        ReconcileReport {
            orphans_removed: 1,
            records_fixed: 1
        }
    );
    assert_eq!(old.boxes().len(), 269);
    assert_eq!(old.exists(&lost).await.unwrap(), Some(false));
}

#[tokio::test]
async fn owner_is_persistent_and_isolated_between_stores() {
    let store = memory();
    let other_handle = store.clone();
    let (a, b) = tokio::join!(store.box_owner(), other_handle.box_owner());
    assert_eq!(a.unwrap(), b.unwrap());
    assert_ne!(
        store.box_owner().await.unwrap(),
        memory().box_owner().await.unwrap()
    );
}
