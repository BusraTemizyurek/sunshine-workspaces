use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use futures::future::{BoxFuture, FutureExt, Shared};
use tokio::sync::Mutex;
use ws_box::{BoxRuntime, BoxSpec};

use crate::lifecycle::{expires_at, record_lifecycle, report_delete};
use crate::messages::{cancel_message, new_box_token};
use crate::store::{Store, Versioned, WorkspaceListOptions};
use crate::time::{iso, parse_f, Clock};
use crate::types::{
    CreateWorkspace, InitStatus, Labels, LifecycleKind, LifecycleTrigger, StoredWorkspace,
    UpdateWorkspace, Workspace, WorkspaceError, WorkspaceInit, WorkspaceList, WorkspaceListQuery,
    WorkspaceState,
};
use crate::{
    err, notify, CoreError, CoreResult, Ctx, Defs, ErrorKind, MessageFinished, Observer, RuntimeFor,
};

/// States the expiry sweep may terminate from; others are mid-transition and wait for the next pass.
const SWEEPABLE: [WorkspaceState; 3] = [
    WorkspaceState::Ready,
    WorkspaceState::Hibernated,
    WorkspaceState::Failed,
];
/// A terminate stuck this long (e.g. the box could not be destroyed) is retried.
const STUCK_TERMINATE_MS: f64 = 5.0 * 60_000.0;
/// Bounds one pass per namespace; the rest wait for the next pass.
const MAX_PER_PASS: usize = 1000;

type WorkspaceCursor = (bool, Reverse<String>, String);

fn workspace_order(w: &StoredWorkspace) -> WorkspaceCursor {
    (
        w.state == WorkspaceState::Terminated,
        Reverse(w.last_active_at.clone()),
        w.key.clone(),
    )
}

/// One workspace the sweep terminated or removed.
#[derive(Debug, Clone, PartialEq)]
pub struct ExpiredWorkspace {
    pub namespace: String,
    pub key: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExpirySweepReport {
    /// Past their TTL; box destroyed, record kept.
    pub terminated: Vec<ExpiredWorkspace>,
    /// Terminated and past retention; record, messages and logs deleted.
    pub removed: Vec<ExpiredWorkspace>,
    /// Expired but busy; retried next pass.
    pub skipped: u64,
    /// Expired, but the box could not be destroyed; retried next pass.
    pub failed: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub orphans_removed: u64,
    pub records_fixed: u64,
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
    pub retention_ms: i64,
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

    /// Startup only: callers must not serve requests or run background mutation
    /// until this completes. Runtime errors abort startup rather than imply absence.
    pub async fn reconcile(&self, ctx: &Ctx) -> CoreResult<ReconcileReport> {
        let d = self.d();
        let unavailable = |e| CoreError {
            kind: ErrorKind::Unavailable,
            message: format!("Box reconciliation failed: {e}"),
        };
        let mut report = ReconcileReport::default();
        for (ns, def) in d.defs.iter() {
            let mut records = Vec::new();
            let mut after = None;
            loop {
                let page = d
                    .store
                    .list_workspaces(
                        ns,
                        &WorkspaceListOptions {
                            after,
                            limit: 256,
                            ..Default::default()
                        },
                    )
                    .await?;
                after = page.last().map(|w| w.key.clone());
                let done = page.len() < 256;
                records.extend(page);
                if done {
                    break;
                }
            }
            // Inventory every runtime still referenced by this namespace, not
            // just its current config (settings may have changed since create).
            let mut runtimes: Vec<Arc<dyn BoxRuntime>> = Vec::new();
            for settings in std::iter::once(&def.box_settings)
                .chain(records.iter().filter_map(|w| w.box_settings.as_ref()))
            {
                let rt = (d.runtime_for)(settings).map_err(&unavailable)?;
                if !runtimes.iter().any(|r| Arc::ptr_eq(r, &rt)) {
                    runtimes.push(rt);
                }
            }
            let mut inventories = Vec::new();
            for rt in &runtimes {
                inventories.push(rt.list(ns).await.map_err(&unavailable)?);
            }
            let retained: HashSet<_> = records
                .iter()
                .map(|w| (w.key.clone(), w.box_ref.clone()))
                .collect();
            for w in records {
                if w.state == WorkspaceState::Terminating {
                    self.terminate(ctx, ns, &w.key).await?;
                    report.records_fixed += 1;
                    continue;
                }
                if matches!(w.state, WorkspaceState::Terminated | WorkspaceState::Failed) {
                    continue;
                }
                let rt = (d.runtime_for)(w.box_settings.as_ref().unwrap_or(&def.box_settings))
                    .map_err(&unavailable)?;
                let reason = if w.state == WorkspaceState::Creating {
                    // The original token/env may never have been persisted.
                    // Don't adopt a half-created box with unusable credentials.
                    if !w.box_ref.is_empty() {
                        rt.destroy(&w.box_ref).await.map_err(&unavailable)?;
                    }
                    Some("Workspace creation was interrupted by a service restart")
                } else if !w.box_ref.is_empty()
                    && rt.exists(&w.box_ref).await.map_err(&unavailable)? == Some(false)
                {
                    Some("Workspace box is missing")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    let Some(current) = d.store.get_workspace(ns, &w.key).await? else {
                        continue;
                    };
                    if current.value != w {
                        return err(
                            ErrorKind::Conflict,
                            "Workspace changed during reconciliation",
                        );
                    }
                    let mut next = w;
                    next.state = WorkspaceState::Failed;
                    next.state_since = Some(self.now_iso());
                    next.token_hash = None;
                    next.rotate_hashes.clear();
                    next.error = Some(WorkspaceError {
                        title: reason.into(),
                        detail: None,
                    });
                    if !d.store.update_workspace(ns, &next, &current.etag).await? {
                        return err(
                            ErrorKind::Conflict,
                            "Workspace changed during reconciliation",
                        );
                    }
                    report.records_fixed += 1;
                }
            }
            for (rt, inventory) in runtimes.iter().zip(inventories) {
                for b in inventory.unwrap_or_default() {
                    if b.namespace == *ns && !retained.contains(&(b.key, b.reference.clone())) {
                        // Different runtime settings can inventory the same
                        // provider (e.g. Docker networks on one socket).
                        if rt.exists(&b.reference).await.map_err(&unavailable)? == Some(false) {
                            continue;
                        }
                        rt.destroy(&b.reference).await.map_err(&unavailable)?;
                        report.orphans_removed += 1;
                    }
                }
            }
        }
        Ok(report)
    }

    /// Ends a claimed (`terminating`) workspace: cancels its queued and running
    /// messages, destroys the box (and its snapshots), then marks it
    /// `terminated`. The record, messages and logs are kept until retention ends.
    async fn teardown(
        &self,
        ns: &str,
        claimed: &StoredWorkspace,
        trigger: LifecycleTrigger,
    ) -> CoreResult<StoredWorkspace> {
        let d = self.d();
        let key = &claimed.key;
        let started_at = self.now_iso();
        for m in d.store.list_messages(ns, key).await? {
            if m.value.status.is_finished() {
                continue;
            }
            if let Some(c) = cancel_message(&d.store, &d.now, ns, key, &m.value.id).await? {
                let wire = c.wire();
                notify(|| {
                    d.observer.message_finished(&MessageFinished {
                        namespace: ns,
                        key,
                        message: &wire,
                        events: &[],
                    })
                });
            }
        }
        let destroyed = if claimed.box_ref.is_empty() {
            Ok(())
        } else {
            match claimed
                .box_settings
                .clone()
                .or_else(|| d.defs.get(ns).map(|n| n.box_settings.clone()))
            {
                None => Err(format!("No box settings for workspace '{key}'")),
                Some(settings) => match (d.runtime_for)(&settings) {
                    Ok(rt) => rt.destroy(&claimed.box_ref).await,
                    Err(e) => Err(e),
                },
            }
        };
        if let Err(e) = destroyed {
            record_lifecycle(
                &d.store,
                &d.now,
                &d.observer,
                ns,
                key,
                LifecycleKind::Terminate,
                trigger,
                Some(&started_at),
                Some(&e),
            )
            .await?;
            return err(
                ErrorKind::Unavailable,
                format!("Box could not be destroyed: {e}"),
            );
        }
        let done = loop {
            let Some(c) = d.store.get_workspace(ns, key).await? else {
                return err(ErrorKind::NotFound, format!("Workspace '{key}' not found"));
            };
            let now = (d.now)();
            let mut next = c.value.clone();
            next.state = WorkspaceState::Terminated;
            next.state_since = Some(iso(now));
            // While terminated, `expiresAt` is when the retention sweep removes the record.
            next.expires_at = iso(now + d.retention_ms);
            next.token_hash = None;
            next.rotate_hashes.clear();
            next.error = None;
            if d.store.update_workspace(ns, &next, &c.etag).await? {
                break next;
            }
        };
        record_lifecycle(
            &d.store,
            &d.now,
            &d.observer,
            ns,
            key,
            LifecycleKind::Terminate,
            trigger,
            Some(&started_at),
            None,
        )
        .await?;
        Ok(done)
    }

    /// Removes a terminated workspace for good: its messages (applying their
    /// totals), session log, lifecycle log and record (updating the state
    /// counter and expiry index). The only place records are deleted.
    async fn purge(&self, ns: &str, key: &str) -> CoreResult<()> {
        let d = self.d();
        let started_at = self.now_iso();
        d.store.delete_messages(ns, key).await?;
        d.store.delete_session(ns, key).await?;
        d.store.delete_lifecycle(ns, key).await?;
        loop {
            match d.store.get_workspace(ns, key).await? {
                None => break,
                Some(c) => {
                    if d.store.delete_workspace(ns, key, &c.etag).await? {
                        break;
                    }
                }
            }
        }
        report_delete(
            &d.now,
            &d.observer,
            ns,
            key,
            LifecycleTrigger::Retention,
            &started_at,
            None,
        );
        Ok(())
    }

    /// Claims a workspace for terminating by moving it to `terminating` (etag
    /// CAS) with `expiresAt` now, so a failed teardown is retried by the sweep.
    /// Unless `force`d (an API terminate), only idle, settled workspaces are claimed.
    async fn claim(
        &self,
        ns: &str,
        current: &Versioned<StoredWorkspace>,
        at: &str,
        force: bool,
    ) -> CoreResult<Claim> {
        let w = &current.value;
        if w.state == WorkspaceState::Terminated {
            return Ok(Claim::Gone);
        }
        if !force {
            let stuck = w.state == WorkspaceState::Terminating
                && parse_f(w.state_since.as_deref().unwrap_or(&w.last_active_at))
                    + STUCK_TERMINATE_MS
                    <= parse_f(at);
            if !(SWEEPABLE.contains(&w.state) || stuck) {
                return Ok(Claim::Busy);
            }
            let messages = self.d().store.list_messages(ns, &w.key).await?;
            if w.state != WorkspaceState::Terminating
                && messages.iter().any(|m| !m.value.status.is_finished())
            {
                return Ok(Claim::Busy);
            }
        }
        let mut claimed = w.clone();
        claimed.state = WorkspaceState::Terminating;
        claimed.state_since = Some(at.to_string());
        claimed.expires_at = at.to_string();
        // A concurrent write (a message, a touch, another sweeper) wins.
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
                let done = ExpiredWorkspace {
                    namespace: ns.clone(),
                    key: row.key.clone(),
                    expires_at: row.expires_at.clone(),
                };
                if current.value.state == WorkspaceState::Terminated {
                    self.purge(ns, &row.key).await?;
                    report.removed.push(done);
                    continue;
                }
                let trigger = if current.value.state == WorkspaceState::Terminating {
                    LifecycleTrigger::Retry
                } else {
                    LifecycleTrigger::Expiry
                };
                let claimed = match self.claim(ns, &current, &at, false).await? {
                    Claim::Gone => continue,
                    Claim::Busy => {
                        report.skipped += 1;
                        continue;
                    }
                    Claim::Claimed(c) => *c,
                };
                match self.teardown(ns, &claimed, trigger).await {
                    Ok(_) => report.terminated.push(done),
                    Err(e) if e.kind == ErrorKind::Internal => return Err(e),
                    // Stays `terminating`; retried once stuck.
                    Err(_) => report.failed += 1,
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
            instructions: input.instructions,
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
        let mut page = self
            .d()
            .store
            .list_workspaces(
                ns,
                &WorkspaceListOptions {
                    after: None,
                    limit: usize::MAX,
                    state: q.state,
                    prefix: q.prefix,
                    labels: parse_labels(&q.label),
                },
            )
            .await?;
        // Backend lists are key-ordered, so sort the whole filtered result
        // before applying the public page boundary.
        page.sort_by_cached_key(workspace_order);
        if let Some(cursor) = q.cursor {
            let after = serde_json::from_str::<WorkspaceCursor>(&cursor)
                .ok()
                // Accept key cursors issued before activity ordering.
                .or_else(|| page.iter().find(|w| w.key == cursor).map(workspace_order));
            page.retain(|w| after.as_ref().is_some_and(|a| workspace_order(w) > *a));
        }
        let more = page.len() > q.limit;
        page.truncate(q.limit);
        let next_cursor = page.last().filter(|_| more).map(|w| {
            serde_json::to_string(&workspace_order(w)).expect("workspace cursor is serializable")
        });
        let items: Vec<_> = page.iter().map(StoredWorkspace::summary).collect();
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
        if existing.value.state.is_ended() {
            return err(
                ErrorKind::Conflict,
                format!("Workspace '{key}' is terminated"),
            );
        }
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

    /// Terminates now: cancels the running turn and queued messages, destroys
    /// the box and its snapshots, and keeps the record as `terminated`.
    /// Terminating a terminated workspace returns it unchanged.
    pub async fn terminate(&self, _ctx: &Ctx, ns: &str, key: &str) -> CoreResult<Workspace> {
        loop {
            let Some(existing) = self.d().store.get_workspace(ns, key).await? else {
                return err(ErrorKind::NotFound, format!("Workspace '{key}' not found"));
            };
            let at = self.now_iso();
            match self.claim(ns, &existing, &at, true).await? {
                Claim::Gone => return Ok(existing.value.wire()),
                Claim::Busy => continue,
                Claim::Claimed(c) => {
                    return Ok(self.teardown(ns, &c, LifecycleTrigger::Api).await?.wire())
                }
            }
        }
    }

    /// Terminates workspaces whose `expiresAt` has passed and removes
    /// terminated ones past retention, oldest first, via the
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
