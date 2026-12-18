//! Hibernate and resume: ready → hibernating → hibernated → resuming → ready.
//! Every transition is an etag CAS on the workspace record, so it is safe with
//! many service processes; the slow box call runs between two transitions.

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::Notify;
use tokio::task::JoinHandle;
use ws_box::BoxRuntime;

use crate::store::Store;
use crate::time::{iso, parse_f, Clock};
use crate::types::{
    LifecycleEvent, LifecycleKind, LifecycleTrigger, MessageStatus, StoredWorkspace, Workspace,
    WorkspaceError, WorkspaceState,
};
use crate::{
    duration_ms, err, new_id, notify, CoreError, CoreResult, Ctx, Defs, ErrorKind, Observer,
    RuntimeFor,
};

/// A memory snapshot holds the box token, so after resume it may only be
/// exchanged for a new one (once the host does, the captured token is dead).
/// Keeps the previous exchangeable hash too, in case an exchange's reply was lost.
fn rotate_on_resume(w: &mut StoredWorkspace) {
    if let Some(h) = w.token_hash.take() {
        w.rotate_hashes.retain(|x| *x != h);
        w.rotate_hashes.insert(0, h);
        w.rotate_hashes.truncate(2);
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LifecycleReport {
    pub hibernated: u64,
    pub resumed: u64,
    pub retried: u64,
}

pub(crate) fn expires_at(last_active_at: &str, ttl: &str) -> String {
    iso(parse_f(last_active_at) as i64 + duration_ms(ttl).unwrap_or(0))
}

/// Records activity now: bumps `lastActiveAt` (and `expiresAt`), changing the etag.
/// A no-op once the workspace is terminating or terminated.
pub(crate) async fn touch(
    store: &Store,
    now: &Clock,
    ns: &str,
    key: &str,
) -> CoreResult<Option<StoredWorkspace>> {
    touch_until(store, now, ns, key, false).await
}

/// Like [`touch`], but expires the workspace now, so the next expiry sweep ends
/// it. Any later activity takes that back, and the sweep skips a workspace with
/// unfinished messages.
pub(crate) async fn expire_now(
    store: &Store,
    now: &Clock,
    ns: &str,
    key: &str,
) -> CoreResult<Option<StoredWorkspace>> {
    touch_until(store, now, ns, key, true).await
}

async fn touch_until(
    store: &Store,
    now: &Clock,
    ns: &str,
    key: &str,
    expire: bool,
) -> CoreResult<Option<StoredWorkspace>> {
    loop {
        let Some(current) = store.get_workspace(ns, key).await? else {
            return Ok(None);
        };
        if current.value.state.is_ended() {
            return Ok(Some(current.value));
        }
        let at = iso(now());
        let mut next = current.value.clone();
        next.expires_at = if expire {
            at.clone()
        } else {
            expires_at(&at, &next.ttl)
        };
        next.last_active_at = at;
        if store.update_workspace(ns, &next, &current.etag).await? {
            return Ok(Some(next));
        }
    }
}

fn lifecycle_event(
    end: i64,
    kind: LifecycleKind,
    trigger: LifecycleTrigger,
    started_at: Option<&str>,
    error: Option<&str>,
) -> LifecycleEvent {
    let start = started_at.map(String::from).unwrap_or_else(|| iso(end));
    LifecycleEvent {
        id: new_id(end),
        kind,
        trigger,
        duration_ms: (end as f64 - parse_f(&start)).max(0.0),
        started_at: start,
        finished_at: iso(end),
        ok: error.is_none(),
        error: error.map(String::from),
    }
}

fn announce(observer: &Arc<dyn Observer>, ns: &str, key: &str, e: &LifecycleEvent) {
    notify(|| observer.lifecycle_recorded(ns, key, e));
}

/// Appends a finished box operation to the workspace's lifecycle log.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_lifecycle(
    store: &Store,
    now: &Clock,
    observer: &Arc<dyn Observer>,
    ns: &str,
    key: &str,
    kind: LifecycleKind,
    trigger: LifecycleTrigger,
    started_at: Option<&str>,
    error: Option<&str>,
) -> CoreResult<()> {
    let e = lifecycle_event(now(), kind, trigger, started_at, error);
    store.append_lifecycle(ns, key, &e).await?;
    announce(observer, ns, key, &e);
    Ok(())
}

/// Reports a box delete to the observer only: deleting a workspace also
/// deletes its lifecycle log, so there is nothing to append to.
pub(crate) fn report_delete(
    now: &Clock,
    observer: &Arc<dyn Observer>,
    ns: &str,
    key: &str,
    trigger: LifecycleTrigger,
    started_at: &str,
    error: Option<&str>,
) {
    let e = lifecycle_event(
        now(),
        LifecycleKind::Delete,
        trigger,
        Some(started_at),
        error,
    );
    announce(observer, ns, key, &e);
}

pub struct LifecycleDeps {
    pub store: Store,
    pub now: Clock,
    pub defs: Defs,
    pub runtime_for: RuntimeFor,
    pub stuck_after_ms: i64,
    pub observer: Arc<dyn Observer>,
}

struct Inner {
    d: LifecycleDeps,
    inflight: AtomicUsize,
    idle: Notify,
}

#[derive(Clone)]
pub struct Lifecycle(Arc<Inner>);

pub struct Started {
    pub workspace: StoredWorkspace,
    pub done: JoinHandle<()>,
}

fn internal(message: impl Into<String>) -> CoreError {
    CoreError {
        kind: ErrorKind::Internal,
        message: message.into(),
    }
}

impl Lifecycle {
    pub fn new(d: LifecycleDeps) -> Self {
        Lifecycle(Arc::new(Inner {
            d,
            inflight: AtomicUsize::new(0),
            idle: Notify::new(),
        }))
    }

    fn now_iso(&self) -> String {
        iso((self.0.d.now)())
    }

    fn track<F: Future<Output = ()> + Send + 'static>(&self, f: F) -> JoinHandle<()> {
        self.0.inflight.fetch_add(1, Ordering::SeqCst);
        let me = self.clone();
        tokio::spawn(async move {
            // A panic in `f` must still release the in-flight slot.
            struct Release(Lifecycle);
            impl Drop for Release {
                fn drop(&mut self) {
                    if self.0 .0.inflight.fetch_sub(1, Ordering::SeqCst) == 1 {
                        self.0 .0.idle.notify_waiters();
                    }
                }
            }
            let _release = Release(me);
            f.await;
        })
    }

    pub(crate) fn runtime_of(
        &self,
        ns: &str,
        w: &StoredWorkspace,
    ) -> CoreResult<Arc<dyn BoxRuntime>> {
        let settings = w
            .box_settings
            .clone()
            .or_else(|| self.0.d.defs.get(ns).map(|d| d.box_settings.clone()))
            .ok_or_else(|| internal(format!("No box settings for workspace '{}'", w.key)))?;
        (self.0.d.runtime_for)(&settings).map_err(internal)
    }

    fn can_hibernate(&self, ns: &str, w: &StoredWorkspace) -> CoreResult<bool> {
        Ok(self.runtime_of(ns, w)?.capabilities().snapshot != ws_box::Snapshot::None)
    }

    async fn messages_in(
        &self,
        ns: &str,
        key: &str,
        statuses: &[MessageStatus],
    ) -> CoreResult<bool> {
        Ok(self
            .0
            .d
            .store
            .list_messages(ns, key)
            .await?
            .iter()
            .any(|m| statuses.contains(&m.value.status)))
    }

    /// Applies `change` once `guard` holds on a fresh read; retries on etag conflicts.
    async fn transition<G, GF>(
        &self,
        ns: &str,
        key: &str,
        guard: G,
        change: impl Fn(StoredWorkspace) -> StoredWorkspace,
    ) -> CoreResult<Option<StoredWorkspace>>
    where
        G: Fn(StoredWorkspace) -> GF,
        GF: Future<Output = CoreResult<bool>>,
    {
        let store = &self.0.d.store;
        loop {
            let Some(current) = store.get_workspace(ns, key).await? else {
                return Ok(None);
            };
            if !guard(current.value.clone()).await? {
                return Ok(None);
            }
            let next = change(current.value);
            if store.update_workspace(ns, &next, &current.etag).await? {
                return Ok(Some(next));
            }
        }
    }

    fn enter(&self, state: WorkspaceState, mut w: StoredWorkspace) -> StoredWorkspace {
        w.error = None;
        w.state = state;
        w.state_since = Some(self.now_iso());
        w
    }

    fn fail(
        &self,
        state: WorkspaceState,
        title: &str,
        e: &str,
        mut w: StoredWorkspace,
    ) -> StoredWorkspace {
        w.state = state;
        w.state_since = Some(self.now_iso());
        w.error = Some(WorkspaceError {
            title: title.into(),
            detail: Some(e.into()),
        });
        w
    }

    /// Records a finished box operation that started when `w` entered its state.
    async fn record(
        &self,
        ns: &str,
        w: &StoredWorkspace,
        kind: LifecycleKind,
        trigger: LifecycleTrigger,
        error: Option<&str>,
    ) -> CoreResult<()> {
        record_lifecycle(
            &self.0.d.store,
            &self.0.d.now,
            &self.0.d.observer,
            ns,
            &w.key,
            kind,
            trigger,
            w.state_since.as_deref(),
            error,
        )
        .await
    }

    fn in_state(
        s: WorkspaceState,
    ) -> impl Fn(StoredWorkspace) -> std::future::Ready<CoreResult<bool>> {
        move |c| std::future::ready(Ok(c.state == s))
    }

    async fn finish_hibernate(
        &self,
        ns: String,
        w: StoredWorkspace,
        trigger: LifecycleTrigger,
    ) -> CoreResult<()> {
        let runtime = self.runtime_of(&ns, &w)?;
        let r = match runtime.hibernate(&w.box_ref).await {
            Ok(r) => r,
            Err(e) => {
                let failed = self
                    .transition(
                        &ns,
                        &w.key,
                        Self::in_state(WorkspaceState::Hibernating),
                        |c| self.fail(WorkspaceState::Ready, "Hibernate failed", &e, c),
                    )
                    .await?;
                if failed.is_some() {
                    self.record(&ns, &w, LifecycleKind::Hibernate, trigger, Some(&e))
                        .await?;
                }
                return Ok(());
            }
        };
        let done = self
            .transition(
                &ns,
                &w.key,
                Self::in_state(WorkspaceState::Hibernating),
                |c| {
                    let mut n = self.enter(WorkspaceState::Hibernated, c);
                    n.box_ref = r.clone();
                    n
                },
            )
            .await?;
        if done.is_none() {
            // Deleted meanwhile: don't leak the snapshot.
            let _ = runtime.destroy(&r).await;
            return Ok(());
        }
        self.record(&ns, &w, LifecycleKind::Hibernate, trigger, None)
            .await?;
        // A message that arrived while hibernating wakes it straight back up.
        if self
            .messages_in(&ns, &w.key, &[MessageStatus::Queued])
            .await?
        {
            self.start_resume(&ns, &w.key, LifecycleTrigger::Message)
                .await?;
        }
        Ok(())
    }

    async fn finish_resume(
        &self,
        ns: String,
        w: StoredWorkspace,
        trigger: LifecycleTrigger,
    ) -> CoreResult<()> {
        let runtime = self.runtime_of(&ns, &w)?;
        let memory = runtime.capabilities().snapshot == ws_box::Snapshot::Memory;
        let r = match runtime.resume(&w.box_ref).await {
            Ok(r) => r,
            Err(e) => {
                let failed = self
                    .transition(&ns, &w.key, Self::in_state(WorkspaceState::Resuming), |c| {
                        self.fail(WorkspaceState::Hibernated, "Resume failed", &e, c)
                    })
                    .await?;
                if failed.is_some() {
                    self.record(&ns, &w, LifecycleKind::Resume, trigger, Some(&e))
                        .await?;
                }
                return Ok(());
            }
        };
        let at = self.now_iso();
        let done = self
            .transition(&ns, &w.key, Self::in_state(WorkspaceState::Resuming), |c| {
                let mut n = self.enter(WorkspaceState::Ready, c);
                n.box_ref = r.clone();
                // Waking counts as activity, so the reaper doesn't hibernate it right away.
                n.last_active_at = at.clone();
                n.expires_at = expires_at(&at, &n.ttl);
                if memory {
                    rotate_on_resume(&mut n);
                }
                n
            })
            .await?;
        if done.is_none() {
            let _ = runtime.destroy(&r).await;
            return Ok(());
        }
        self.record(&ns, &w, LifecycleKind::Resume, trigger, None)
            .await
    }

    fn spawn_hibernate(
        &self,
        ns: &str,
        w: StoredWorkspace,
        trigger: LifecycleTrigger,
    ) -> JoinHandle<()> {
        let me = self.clone();
        let ns = ns.to_string();
        self.track(async move {
            if let Err(e) = me.finish_hibernate(ns, w, trigger).await {
                tracing::warn!(error = %e.message, "hibernate failed");
            }
        })
    }

    fn spawn_resume(
        &self,
        ns: &str,
        w: StoredWorkspace,
        trigger: LifecycleTrigger,
    ) -> JoinHandle<()> {
        let me = self.clone();
        let ns = ns.to_string();
        self.track(async move {
            if let Err(e) = Box::pin(me.finish_resume(ns, w, trigger)).await {
                tracing::warn!(error = %e.message, "resume failed");
            }
        })
    }

    /// ready → hibernating if no message is queued or running (and idle since `idle_before`).
    async fn start_hibernate(
        &self,
        ns: &str,
        key: &str,
        trigger: LifecycleTrigger,
        idle_before: Option<f64>,
    ) -> CoreResult<Option<Started>> {
        let w = self
            .transition(
                ns,
                key,
                |c| async move {
                    Ok(c.state == WorkspaceState::Ready
                        // The host couldn't wipe credentials: don't snapshot them.
                        && c.hibernate_hold.is_none()
                        // A snapshot mid-init would cut the command off.
                        && !c.init_active()
                        && idle_before.is_none_or(|b| parse_f(&c.last_active_at) <= b)
                        // Sending a message touches the record, so this check and the CAS are atomic.
                        && !self
                            .messages_in(ns, key, &[MessageStatus::Queued, MessageStatus::Running])
                            .await?)
                },
                |c| self.enter(WorkspaceState::Hibernating, c),
            )
            .await?;
        Ok(w.map(|w| Started {
            done: self.spawn_hibernate(ns, w.clone(), trigger),
            workspace: w,
        }))
    }

    /// hibernated → resuming.
    async fn start_resume(
        &self,
        ns: &str,
        key: &str,
        trigger: LifecycleTrigger,
    ) -> CoreResult<Option<Started>> {
        let w = self
            .transition(ns, key, Self::in_state(WorkspaceState::Hibernated), |c| {
                self.enter(WorkspaceState::Resuming, c)
            })
            .await?;
        Ok(w.map(|w| Started {
            done: self.spawn_resume(ns, w.clone(), trigger),
            workspace: w,
        }))
    }

    /// Restarts a transition whose owner died (stuck past `stuck_after_ms`).
    async fn retry_stuck(&self, ns: &str, w: &StoredWorkspace) -> CoreResult<bool> {
        let since = w.state_since.clone();
        let state = w.state;
        let again = self
            .transition(
                ns,
                &w.key,
                |c| std::future::ready(Ok(c.state == state && c.state_since == since)),
                |mut c| {
                    c.state_since = Some(self.now_iso());
                    c
                },
            )
            .await?;
        let Some(again) = again else {
            return Ok(false);
        };
        let h = if again.state == WorkspaceState::Hibernating {
            self.spawn_hibernate(ns, again, LifecycleTrigger::Retry)
        } else {
            self.spawn_resume(ns, again, LifecycleTrigger::Retry)
        };
        let _ = h.await;
        Ok(true)
    }

    fn idle_ms_of(&self, ns: &str) -> Option<i64> {
        let def = self.0.d.defs.get(ns)?;
        Some(match &def.idle_timeout {
            None => 0,
            Some(t) => duration_ms(t).unwrap_or(0),
        })
    }

    pub async fn hibernate(&self, _ctx: &Ctx, ns: &str, key: &str) -> CoreResult<Workspace> {
        let Some(current) = self.0.d.store.get_workspace(ns, key).await? else {
            return err(ErrorKind::NotFound, format!("Workspace '{key}' not found"));
        };
        let state = current.value.state;
        if matches!(
            state,
            WorkspaceState::Hibernating | WorkspaceState::Hibernated
        ) {
            return Ok(current.value.wire());
        }
        if state != WorkspaceState::Ready {
            return err(
                ErrorKind::Conflict,
                format!("Workspace '{key}' is {}", state.as_str()),
            );
        }
        if !self.can_hibernate(ns, &current.value)? {
            return err(
                ErrorKind::Conflict,
                format!("Workspace '{key}' runs on a box that can't hibernate"),
            );
        }
        if current.value.init_active() {
            return err(
                ErrorKind::Conflict,
                format!("Workspace '{key}' is still running its init command"),
            );
        }
        if let Some(reason) = &current.value.hibernate_hold {
            return err(
                ErrorKind::Conflict,
                format!("Workspace '{key}' can't hibernate: {reason}"),
            );
        }
        match self
            .start_hibernate(ns, key, LifecycleTrigger::Api, None)
            .await?
        {
            Some(s) => Ok(s.workspace.wire()),
            None => err(
                ErrorKind::Conflict,
                format!("Workspace '{key}' has a queued or running message"),
            ),
        }
    }

    pub async fn resume(&self, _ctx: &Ctx, ns: &str, key: &str) -> CoreResult<Workspace> {
        let Some(current) = self.0.d.store.get_workspace(ns, key).await? else {
            return err(ErrorKind::NotFound, format!("Workspace '{key}' not found"));
        };
        let state = current.value.state;
        if matches!(state, WorkspaceState::Resuming | WorkspaceState::Ready) {
            return Ok(current.value.wire());
        }
        if state != WorkspaceState::Hibernated {
            return err(
                ErrorKind::Conflict,
                format!("Workspace '{key}' is {}", state.as_str()),
            );
        }
        match self.start_resume(ns, key, LifecycleTrigger::Api).await? {
            Some(s) => Ok(s.workspace.wire()),
            None => err(
                ErrorKind::Conflict,
                format!("Workspace '{key}' changed state; retry"),
            ),
        }
    }

    /// A message was queued: resume the box in the background if it is hibernated.
    pub fn wake(&self, ns: &str, key: &str) {
        let me = self.clone();
        let (ns, key) = (ns.to_string(), key.to_string());
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        self.track(async move {
            let _ = me.start_resume(&ns, &key, LifecycleTrigger::Message).await;
        });
    }

    /// Resolves once every transition started so far has finished.
    pub async fn settle(&self) {
        loop {
            let notified = self.0.idle.notified();
            if self.0.inflight.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// One reaper pass: hibernates idle ready workspaces, resumes hibernated
    /// ones with queued messages and retries stuck transitions.
    pub async fn sweep(&self, _ctx: &Ctx, namespaces: &[String]) -> CoreResult<LifecycleReport> {
        let mut report = LifecycleReport::default();
        let at = (self.0.d.now)() as f64;
        let store = &self.0.d.store;
        for ns in namespaces {
            let Some(idle_ms) = self.idle_ms_of(ns) else {
                continue;
            };
            let idle_ms = idle_ms as f64;
            let mut after: Option<String> = None;
            loop {
                let page = store
                    .list_workspaces(
                        ns,
                        &crate::store::WorkspaceListOptions {
                            after: after.clone(),
                            limit: 100,
                            ..Default::default()
                        },
                    )
                    .await?;
                for w in &page {
                    if w.state == WorkspaceState::Ready
                        && idle_ms > 0.0
                        && parse_f(&w.last_active_at) + idle_ms <= at
                    {
                        if !self.can_hibernate(ns, w)? {
                            continue;
                        }
                        if let Some(s) = self
                            .start_hibernate(ns, &w.key, LifecycleTrigger::Idle, Some(at - idle_ms))
                            .await?
                        {
                            let _ = s.done.await;
                            report.hibernated += 1;
                        }
                    } else if w.state == WorkspaceState::Hibernated
                        && self
                            .messages_in(ns, &w.key, &[MessageStatus::Queued])
                            .await?
                    {
                        if let Some(s) = self
                            .start_resume(ns, &w.key, LifecycleTrigger::Message)
                            .await?
                        {
                            let _ = s.done.await;
                            report.resumed += 1;
                        }
                    } else if matches!(
                        w.state,
                        WorkspaceState::Hibernating | WorkspaceState::Resuming
                    ) && parse_f(w.state_since.as_deref().unwrap_or(&w.last_active_at))
                        + self.0.d.stuck_after_ms as f64
                        <= at
                        && self.retry_stuck(ns, w).await?
                    {
                        report.retried += 1;
                    }
                }
                after = page.last().map(|w| w.key.clone());
                if page.len() < 100 {
                    break;
                }
            }
        }
        Ok(report)
    }
}
