use std::collections::BTreeMap;
use std::sync::Arc;

use futures::future::{BoxFuture, FutureExt, Shared};
use tokio::sync::Mutex;
use ws_box::BoxSpec;

use crate::lifecycle::{expires_at, record_lifecycle, report_delete};
use crate::messages::new_box_token;
use crate::store::{Store, Versioned, WorkspaceListOptions};
use crate::time::{iso, parse_f, Clock};
use crate::types::{
    CreateWorkspace, InitStatus, Labels, LifecycleKind, LifecycleTrigger, MessageStatus,
    StoredWorkspace, UpdateWorkspace, Workspace, WorkspaceError, WorkspaceInit, WorkspaceList,
    WorkspaceListQuery, WorkspaceState,
};
use crate::{err, CoreError, CoreResult, Ctx, Defs, ErrorKind, Observer, RuntimeFor};

/// States the sweep may delete from; others are mid-transition and wait for the next pass.
const SWEEPABLE: [WorkspaceState; 3] = [
    WorkspaceState::Ready,
    WorkspaceState::Hibernated,
    WorkspaceState::Failed,
];
/// A delete stuck this long (e.g. the process died mid-delete) is picked up again.
const STUCK_DELETE_MS: f64 = 5.0 * 60_000.0;
/// Bounds one pass per namespace; the rest wait for the next pass.
const MAX_PER_PASS: usize = 1000;

/// One expired workspace the sweep deleted.
#[derive(Debug, Clone, PartialEq)]
pub struct ExpiredWorkspace {
    pub namespace: String,
    pub key: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExpirySweepReport {
    pub deleted: Vec<ExpiredWorkspace>,
    /// Expired but busy; retried next pass.
    pub skipped: u64,
    /// Expired, but the box could not be destroyed; retried next pass.
    pub failed: u64,
}

fn parse_labels(pairs: &[String]) -> Labels {
    pairs
        .iter()
        .map(|p| match p.find('=') {
            Some(i) => (p[..i].to_string(), p[i + 1..].to_string()),
            // JS: slice(0, -1) and slice(0) for a pair without `=`.
            None => {
                let mut cs = p.chars();
                cs.next_back();
                (cs.as_str().to_string(), p.clone())
            }
        })
        .collect()
}

pub struct WorkspacesDeps {
    pub store: Store,
    pub now: Clock,
    pub defs: Defs,
    pub runtime_for: RuntimeFor,
    pub box_env: BTreeMap<String, String>,
    pub observer: Arc<dyn Observer>,
}

type SweepFuture = Shared<BoxFuture<'static, Result<ExpirySweepReport, CoreError>>>;

struct Inner {
    d: WorkspacesDeps,
    sweeping: Mutex<Option<SweepFuture>>,
}

#[derive(Clone)]
pub struct Workspaces(Arc<Inner>);

enum Claim {
    Claimed(Box<StoredWorkspace>),
    Busy,
    Gone,
}

impl Workspaces {
    pub fn new(d: WorkspacesDeps) -> Self {
        Workspaces(Arc::new(Inner {
            d,
            sweeping: Mutex::new(None),
        }))
    }

    fn d(&self) -> &WorkspacesDeps {
        &self.0.d
    }

    fn now_iso(&self) -> String {
        iso((self.d().now)())
    }

    /// The delete path: destroys the box (and its snapshots), then the
    /// workspace's messages (applying their totals), session log, lifecycle
    /// log and record (updating the state counter and expiry index).
    async fn remove(
        &self,
        ns: &str,
        existing: &StoredWorkspace,
        trigger: LifecycleTrigger,
    ) -> CoreResult<()> {
        let d = self.d();
        let started_at = self.now_iso();
        let Some(settings) = existing
            .box_settings
            .clone()
            .or_else(|| d.defs.get(ns).map(|n| n.box_settings.clone()))
        else {
            return err(
                ErrorKind::Unavailable,
                format!("No box settings for workspace '{}'", existing.key),
            );
        };
        let destroyed = match (d.runtime_for)(&settings) {
            Ok(rt) => rt.destroy(&existing.box_ref).await,
            Err(e) => Err(e),
        };
        if let Err(e) = destroyed {
            report_delete(
                &d.now,
                &d.observer,
                ns,
                &existing.key,
                trigger,
                &started_at,
                Some(&e),
            );
            return err(
                ErrorKind::Unavailable,
                format!("Box could not be destroyed: {e}"),
            );
        }
        d.store.delete_messages(ns, &existing.key).await?;
        d.store.delete_session(ns, &existing.key).await?;
        d.store.delete_lifecycle(ns, &existing.key).await?;
        // The box is gone, so the record goes too, even if it changed meanwhile (e.g. a touch).
        loop {
            match d.store.get_workspace(ns, &existing.key).await? {
                None => break,
                Some(c) => {
                    if d.store.delete_workspace(ns, &existing.key, &c.etag).await? {
                        break;
                    }
                }
            }
        }
        report_delete(
            &d.now,
            &d.observer,
            ns,
            &existing.key,
            trigger,
            &started_at,
            None,
        );
        Ok(())
    }

    /// Claims an expired, idle workspace for deletion by moving it to `deleting` (etag CAS).
    async fn claim_expired(
        &self,
        ns: &str,
        current: &Versioned<StoredWorkspace>,
        at: &str,
    ) -> CoreResult<Claim> {
        let w = &current.value;
        if w.expires_at.as_str() > at {
            return Ok(Claim::Gone);
        }
        let stuck_delete = w.state == WorkspaceState::Deleting
            && parse_f(w.state_since.as_deref().unwrap_or(&w.last_active_at)) + STUCK_DELETE_MS
                <= parse_f(at);
        if !(SWEEPABLE.contains(&w.state) || stuck_delete) {
            return Ok(Claim::Busy);
        }
        let messages = self.d().store.list_messages(ns, &w.key).await?;
        if messages.iter().any(|m| {
            matches!(
                m.value.status,
                MessageStatus::Queued | MessageStatus::Running
            )
        }) {
            return Ok(Claim::Busy);
        }
        let mut claimed = w.clone();
        claimed.state = WorkspaceState::Deleting;
        claimed.state_since = Some(at.to_string());
        // A concurrent write (a message, a touch, another sweeper) wins; retried next pass.
        Ok(
            if self
                .d()
                .store
                .update_workspace(ns, &claimed, &current.etag)
                .await?
            {
                Claim::Claimed(Box::new(claimed))
            } else {
                Claim::Busy
            },
        )
    }

    async fn sweep(&self, namespaces: Vec<String>) -> CoreResult<ExpirySweepReport> {
        let store = &self.d().store;
        let mut report = ExpirySweepReport::default();
        let at = self.now_iso();
        for ns in &namespaces {
            // Only index rows already due are read; every one of them is acted on.
            for row in store.expired(ns, &at, MAX_PER_PASS).await? {
                let current = store.get_workspace(ns, &row.key).await?;
                let Some(current) = current.filter(|c| c.value.expires_at == row.expires_at) else {
                    store.drop_expiry(ns, &row).await?;
                    continue;
                };
                let claimed = match self.claim_expired(ns, &current, &at).await? {
                    Claim::Gone => continue,
                    Claim::Busy => {
                        report.skipped += 1;
                        continue;
                    }
                    Claim::Claimed(c) => *c,
                };
                let removed = self.remove(ns, &claimed, LifecycleTrigger::Expiry).await;
                let e = match removed {
                    Ok(()) => {
                        report.deleted.push(ExpiredWorkspace {
                            namespace: ns.clone(),
                            key: row.key.clone(),
                            expires_at: row.expires_at.clone(),
                        });
                        continue;
                    }
                    Err(e) if e.kind == ErrorKind::Internal => return Err(e),
                    Err(e) => e,
                };
                report.failed += 1;
                // Back to where it was, keeping the record, so the next pass retries.
                loop {
                    let Some(latest) = store.get_workspace(ns, &row.key).await? else {
                        break;
                    };
                    if latest.value.state != WorkspaceState::Deleting {
                        break;
                    }
                    let mut restored = latest.value.clone();
                    restored.state = if current.value.state == WorkspaceState::Deleting {
                        WorkspaceState::Ready
                    } else {
                        current.value.state
                    };
                    restored.state_since = Some(self.now_iso());
                    restored.error = Some(WorkspaceError {
                        title: "Expiry delete failed".into(),
                        detail: Some(e.message.clone()),
                    });
                    if store.update_workspace(ns, &restored, &latest.etag).await? {
                        break;
                    }
                }
            }
        }
        Ok(report)
    }

    pub async fn create(
        &self,
        _ctx: &Ctx,
        ns: &str,
        key: &str,
        input: CreateWorkspace,
    ) -> CoreResult<Workspace> {
        let d = self.d();
        let Some(def) = d.defs.get(ns) else {
            return err(ErrorKind::NotFound, format!("Namespace '{ns}' not found"));
        };
        if d.store.get_workspace(ns, key).await?.is_some() {
            return err(
                ErrorKind::Conflict,
                format!("Workspace '{key}' already exists"),
            );
        }
        let created_at = self.now_iso();
        let ttl = input.ttl.unwrap_or_else(|| def.default_ttl.clone());
        let settings = def.box_settings.clone();
        let (token, hash) = new_box_token();
        let mut env = d.box_env.clone();
        env.insert("WORKSPACES_TOKEN".into(), token);
        env.insert("WORKSPACES_WORKSPACE".into(), format!("{ns}/{key}"));
        env.extend(def.agent.box_env());
        let runtime = (d.runtime_for)(&settings).map_err(|e| CoreError {
            kind: ErrorKind::Unavailable,
            message: format!("Box could not be created: {e}"),
        })?;
        let box_ref = runtime
            .create(BoxSpec {
                namespace: ns.into(),
                key: key.into(),
                image: settings.image.clone(),
                env,
            })
            .await
            .map_err(|e| CoreError {
                kind: ErrorKind::Unavailable,
                message: format!("Box could not be created: {e}"),
            })?;
        let stored = StoredWorkspace {
            key: key.into(),
            state: WorkspaceState::Ready,
            image: settings.image.clone(),
            expires_at: expires_at(&created_at, &ttl),
            ttl,
            labels: input.labels.unwrap_or_default(),
            pending_messages: 0.0,
            created_at: created_at.clone(),
            last_active_at: created_at.clone(),
            box_ref: box_ref.clone(),
            box_settings: Some(settings),
            token_hash: Some(hash),
            rotate_hashes: vec![],
            hibernate_hold: None,
            state_since: None,
            error: None,
            init_command: def.init.clone(),
            init: def.init.as_ref().map(|_| WorkspaceInit {
                status: InitStatus::Pending,
                started_at: None,
                finished_at: None,
                error: None,
                log_tail: None,
            }),
        };
        if !d.store.create_workspace(ns, &stored).await? {
            let _ = runtime.destroy(&box_ref).await;
            return err(
                ErrorKind::Conflict,
                format!("Workspace '{key}' already exists"),
            );
        }
        record_lifecycle(
            &d.store,
            &d.now,
            &d.observer,
            ns,
            key,
            LifecycleKind::Create,
            LifecycleTrigger::Api,
            Some(&created_at),
            None,
        )
        .await?;
        Ok(stored.wire())
    }

    pub async fn get(&self, _ctx: &Ctx, ns: &str, key: &str) -> CoreResult<Workspace> {
        match self.d().store.get_workspace(ns, key).await? {
            Some(w) => Ok(w.value.wire()),
            None => err(ErrorKind::NotFound, format!("Workspace '{key}' not found")),
        }
    }

    pub async fn list(
        &self,
        _ctx: &Ctx,
        ns: &str,
        q: WorkspaceListQuery,
    ) -> CoreResult<WorkspaceList> {
        if !self.d().defs.contains_key(ns) {
            return err(ErrorKind::NotFound, format!("Namespace '{ns}' not found"));
        }
        let page = self
            .d()
            .store
            .list_workspaces(
                ns,
                &WorkspaceListOptions {
                    after: q.cursor,
                    limit: q.limit + 1,
                    state: q.state,
                    prefix: q.prefix,
                    labels: parse_labels(&q.label),
                },
            )
            .await?;
        let items: Vec<_> = page
            .iter()
            .take(q.limit)
            .map(StoredWorkspace::summary)
            .collect();
        let next_cursor = match items.last() {
            Some(last) if page.len() > q.limit => Some(last.key.clone()),
            _ => None,
        };
        Ok(WorkspaceList { items, next_cursor })
    }

    pub async fn update(
        &self,
        _ctx: &Ctx,
        ns: &str,
        key: &str,
        input: UpdateWorkspace,
    ) -> CoreResult<Workspace> {
        let store = &self.d().store;
        let Some(existing) = store.get_workspace(ns, key).await? else {
            return err(ErrorKind::NotFound, format!("Workspace '{key}' not found"));
        };
        let mut w = existing.value.clone();
        w.ttl = input.ttl.unwrap_or(w.ttl);
        w.labels = input.labels.unwrap_or_default();
        w.expires_at = expires_at(&w.last_active_at, &w.ttl);
        if !store.update_workspace(ns, &w, &existing.etag).await? {
            return err(
                ErrorKind::Conflict,
                format!("Workspace '{key}' was modified concurrently"),
            );
        }
        Ok(w.wire())
    }

    pub async fn delete(&self, _ctx: &Ctx, ns: &str, key: &str) -> CoreResult<()> {
        let Some(existing) = self.d().store.get_workspace(ns, key).await? else {
            return err(ErrorKind::NotFound, format!("Workspace '{key}' not found"));
        };
        self.remove(ns, &existing.value, LifecycleTrigger::Api)
            .await
    }

    /// Deletes workspaces whose `expiresAt` has passed, oldest first, via the
    /// expiry index. Busy workspaces are skipped and retried next pass. Calls
    /// made while a sweep is in flight share it.
    pub async fn sweep_expired(&self, _ctx: &Ctx) -> CoreResult<ExpirySweepReport> {
        let fut = {
            let mut guard = self.0.sweeping.lock().await;
            match guard.as_ref() {
                Some(f) => f.clone(),
                None => {
                    let me = self.clone();
                    let namespaces: Vec<String> = self.d().defs.keys().cloned().collect();
                    let f = async move {
                        let r = me.sweep(namespaces).await;
                        *me.0.sweeping.lock().await = None;
                        r
                    }
                    .boxed()
                    .shared();
                    *guard = Some(f.clone());
                    f
                }
            }
        };
        fut.await
    }

    /// Indexes workspaces stored before the expiry index existed; idempotent.
    pub async fn backfill_expiry(&self, _ctx: &Ctx) -> CoreResult<()> {
        for ns in self.d().defs.keys() {
            self.d().store.backfill_expiry(ns).await?;
        }
        Ok(())
    }

    /// Moves session logs stored in the backend to the transcript store; idempotent.
    pub async fn migrate_sessions(&self, _ctx: &Ctx) -> CoreResult<()> {
        for ns in self.d().defs.keys() {
            self.d().store.migrate_sessions(ns).await?;
        }
        Ok(())
    }
}
