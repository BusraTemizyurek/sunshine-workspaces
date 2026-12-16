//! Periodic housekeeping. Every task is safe to run from many processes at once (etag CAS).

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::lifecycle::Lifecycle;
use crate::messages::Messages;
use crate::workspaces::Workspaces;
use crate::{Ctx, Defs};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub lost: u64,
    pub hibernated: u64,
    pub resumed: u64,
    pub retried: u64,
}

#[derive(Clone)]
pub struct Reaper {
    messages: Messages,
    lifecycle: Lifecycle,
    defs: Defs,
}

impl Reaper {
    pub fn new(messages: Messages, lifecycle: Lifecycle, defs: Defs) -> Self {
        Self {
            messages,
            lifecycle,
            defs,
        }
    }

    fn names(&self) -> Vec<String> {
        self.defs.keys().cloned().collect()
    }

    pub async fn sweep_lost_messages(&self, ctx: &Ctx) -> crate::CoreResult<u64> {
        self.messages.sweep_lost(ctx, &self.names()).await
    }

    /// One pass of every task.
    pub async fn sweep(&self, ctx: &Ctx) -> SweepReport {
        let lost = self.sweep_lost_messages(ctx).await.unwrap_or(0);
        let boxes = self
            .lifecycle
            .sweep(ctx, &self.names())
            .await
            .unwrap_or_default();
        SweepReport {
            lost,
            hibernated: boxes.hibernated,
            resumed: boxes.resumed,
            retried: boxes.retried,
        }
    }
}

pub type Log = Arc<dyn Fn(String) + Send + Sync>;

/// Handle of a background loop. `stop` resolves once a run in flight has finished.
pub struct Loop {
    stop: watch::Sender<bool>,
    handle: JoinHandle<()>,
}

impl Loop {
    pub async fn stop(self) {
        let _ = self.stop.send(true);
        let _ = self.handle.await;
    }
}

/// Runs `task` now and then `interval` after each run finishes, so runs never overlap.
fn start_loop<F, Fut>(name: &'static str, interval: Duration, log: Option<Log>, task: F) -> Loop
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (tx, mut rx) = watch::channel(false);
    let handle = tokio::spawn(async move {
        loop {
            if let Err(e) = tokio::spawn(task()).await {
                if let Some(log) = &log {
                    log(format!("{name}: sweep failed: {e}"));
                }
            }
            if *rx.borrow() {
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(interval) => {}
                _ = rx.changed() => return,
            }
        }
    });
    Loop { stop: tx, handle }
}

/// Runs `reaper.sweep` now and then every `interval` until stopped.
pub fn start_reaper_loop(reaper: Reaper, interval: Duration, log: Option<Log>) -> Loop {
    let l = log.clone();
    start_loop("reaper", interval, log, move || {
        let reaper = reaper.clone();
        let log = l.clone();
        async move {
            let r = reaper
                .sweep(&Ctx {
                    request_id: "reaper".into(),
                    caller: None,
                })
                .await;
            if r.lost + r.hibernated + r.resumed + r.retried > 0 {
                if let Some(log) = log {
                    log(format!(
                        "reaper: lost {} message(s); hibernated {}, resumed {}, retried {} workspace(s)",
                        r.lost, r.hibernated, r.resumed, r.retried
                    ));
                }
            }
        }
    })
}

/// Terminates expired workspaces (and removes terminated ones past retention) now and then every `interval` until stopped.
pub fn start_expiry_loop(workspaces: Workspaces, interval: Duration, log: Option<Log>) -> Loop {
    let l = log.clone();
    start_loop("expiry", interval, log, move || {
        let workspaces = workspaces.clone();
        let log = l.clone();
        async move {
            let Ok(r) = workspaces
                .sweep_expired(&Ctx {
                    request_id: "expiry".into(),
                    caller: None,
                })
                .await
            else {
                return;
            };
            let Some(log) = log else { return };
            for d in &r.terminated {
                log(format!(
                    "expiry: terminated workspace {}/{} (expired {})",
                    d.namespace, d.key, d.expires_at
                ));
            }
            for d in &r.removed {
                log(format!(
                    "retention: removed workspace {}/{} (terminated, kept until {})",
                    d.namespace, d.key, d.expires_at
                ));
            }
            if r.skipped > 0 || r.failed > 0 {
                log(format!(
                    "expiry: {} expired workspace(s) busy, {} failed to terminate; retrying next pass",
                    r.skipped, r.failed
                ));
            }
        }
    })
}
