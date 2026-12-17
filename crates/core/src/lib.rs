//! All service logic, transport-agnostic. Functions take a `Ctx` and return
//! a `CoreResult` with typed errors that transports map to HTTP.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use indexmap::IndexMap;
use rand::RngCore;
use ws_box::{fake_runtime, BoxRuntime, BoxSettings};
use ws_store::StoreError;

pub mod agent_token;
pub mod aggregates;
pub mod auth;
pub mod github;
pub mod jsutil;
pub mod latency;
pub mod lifecycle;
pub mod login;
pub mod messages;
pub mod metrics;
pub mod namespace_metrics;
pub mod namespaces;
pub mod reaper;
pub mod redact;
pub mod spans;
pub mod store;
pub mod time;
pub mod types;
pub mod usage;
pub mod workspaces;

pub use agent_token::Secret;
pub use github::{Fetch, FetchRequest, FetchResponse, GithubAppDef, Installation};
pub use namespaces::{AgentKind, NamespaceDef};
pub use reaper::{start_expiry_loop, start_reaper_loop, Loop};
pub use spans::{build_spans, EventSpan};
pub use store::Store;
pub use usage::SessionEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Conflict,
    NotFound,
    Unauthorized,
    Unavailable,
    /// A backend failure; the TypeScript service threw (HTTP 500).
    Internal,
}

impl ErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Conflict => "Conflict",
            Self::NotFound => "NotFound",
            Self::Unauthorized => "Unauthorized",
            Self::Unavailable => "Unavailable",
            Self::Internal => "Internal",
        }
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{kind:?}: {message}")]
pub struct CoreError {
    pub kind: ErrorKind,
    pub message: String,
}

pub type CoreResult<T> = Result<T, CoreError>;

pub fn err<T>(kind: ErrorKind, message: impl Into<String>) -> CoreResult<T> {
    Err(CoreError {
        kind,
        message: message.into(),
    })
}

impl From<StoreError> for CoreError {
    fn from(e: StoreError) -> Self {
        CoreError {
            kind: ErrorKind::Internal,
            message: e.to_string(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Ctx {
    pub request_id: String,
    /// The authenticated API caller, for audit only; `None` without auth or for internal calls.
    pub caller: Option<auth::Caller>,
}

impl Ctx {
    pub fn new(request_id: impl Into<String>) -> Self {
        Ctx {
            request_id: request_id.into(),
            caller: None,
        }
    }
}

static SEQ: AtomicU64 = AtomicU64::new(0);

/// Sortable id: creation time, a per-process counter, then random bits.
pub fn new_id(at_ms: i64) -> String {
    let seq = SEQ.fetch_add(1, Ordering::SeqCst) % 1_000_000;
    let mut b = [0u8; 4];
    rand::thread_rng().fill_bytes(&mut b);
    format!("{at_ms:015}-{seq:06}-{}", hex::encode(b))
}

/// Milliseconds in an ISO 8601 duration made of days and time parts.
pub fn duration_ms(duration: &str) -> Option<i64> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"^P(?:(\d+)D)?(?:T(?:(\d+)H)?(?:(\d+)M)?(?:(\d+)S)?)?$").unwrap()
    });
    let c = re.captures(duration)?;
    let n = |i: usize| -> f64 { c.get(i).map_or(0.0, |m| m.as_str().parse().unwrap_or(0.0)) };
    Some((((n(1) * 24.0 + n(2)) * 60.0 + n(3)) * 60_000.0 + n(4) * 1000.0) as i64)
}

/// Info passed to `Observer::message_finished`.
pub struct MessageFinished<'a> {
    pub namespace: &'a str,
    pub key: &'a str,
    pub message: &'a types::Message,
    pub events: &'a [SessionEvent],
}

/// Optional hooks called after a record is stored, e.g. to export telemetry.
/// They must not block; core ignores their panics.
pub trait Observer: Send + Sync {
    fn message_finished(&self, _info: &MessageFinished<'_>) {}
    fn lifecycle_recorded(&self, _namespace: &str, _key: &str, _event: &types::LifecycleEvent) {}
}

pub struct NoopObserver;
impl Observer for NoopObserver {}

/// Calls `f`, swallowing panics so telemetry can never break the service.
pub(crate) fn notify(f: impl FnOnce()) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
}

/// Returns the runtime for a box's settings.
pub type RuntimeFor =
    Arc<dyn Fn(&BoxSettings) -> Result<Arc<dyn BoxRuntime>, String> + Send + Sync>;

pub type Defs = Arc<IndexMap<String, NamespaceDef>>;

pub struct CoreDeps {
    pub store: Store,
    pub now: time::Clock,
    pub namespaces: Vec<NamespaceDef>,
    pub runtime_for: Option<RuntimeFor>,
    /// Extra env passed to every box, e.g. `WORKSPACES_URL`.
    pub box_env: std::collections::BTreeMap<String, String>,
    pub poll_interval_ms: Option<u64>,
    pub lost_after_ms: Option<i64>,
    pub stuck_after_ms: Option<i64>,
    /// How long a terminated workspace's record is kept; default 30 days.
    pub retention_ms: Option<i64>,
    pub observer: Option<Arc<dyn Observer>>,
    pub fetch: Option<Fetch>,
}

impl Default for CoreDeps {
    fn default() -> Self {
        CoreDeps {
            store: Store::memory(),
            now: time::system_clock(),
            namespaces: vec![NamespaceDef::new(
                "default",
                BoxSettings::new("fake", "fake"),
            )],
            runtime_for: None,
            box_env: Default::default(),
            poll_interval_ms: None,
            lost_after_ms: None,
            stuck_after_ms: None,
            retention_ms: None,
            observer: None,
            fetch: None,
        }
    }
}

pub struct Core {
    pub namespaces: namespaces::Namespaces,
    pub workspaces: workspaces::Workspaces,
    pub messages: messages::Messages,
    pub github: github::Github,
    pub agent_tokens: agent_token::AgentTokens,
    pub metrics: metrics::Metrics,
    pub lifecycle: lifecycle::Lifecycle,
    pub reaper: reaper::Reaper,
    pub store: Store,
}

impl Core {
    /// Reconcile configured namespaces before serving or starting background loops.
    pub async fn reconcile(&self, ctx: &Ctx) -> CoreResult<workspaces::ReconcileReport> {
        self.workspaces.reconcile(ctx).await
    }
}

/// Revokes a message's GitHub tokens once it finishes, however it finished.
struct Releasing {
    github: github::Github,
    outer: Option<Arc<dyn Observer>>,
}

impl Observer for Releasing {
    fn message_finished(&self, info: &MessageFinished<'_>) {
        let github = self.github.clone();
        let id = info.message.id.clone();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move { github.release(&id).await });
        }
        if let Some(o) = &self.outer {
            o.message_finished(info);
        }
    }
    fn lifecycle_recorded(&self, namespace: &str, key: &str, event: &types::LifecycleEvent) {
        if let Some(o) = &self.outer {
            o.lifecycle_recorded(namespace, key, event);
        }
    }
}

pub fn create_core(deps: CoreDeps) -> Core {
    let defs: Defs = Arc::new(
        deps.namespaces
            .into_iter()
            .map(|n| (n.name.clone(), n))
            .collect(),
    );
    let apps = defs
        .values()
        .filter_map(|n| n.github_app.clone().map(|a| (n.name.clone(), a)))
        .collect();
    let copilot = defs
        .values()
        .filter(|n| {
            n.agent == AgentKind::Copilot && n.github_app.as_ref().is_some_and(|a| a.copilot)
        })
        .map(|n| n.name.clone())
        .collect();
    let github = github::Github::new(
        deps.store.clone(),
        apps,
        copilot,
        deps.fetch.unwrap_or_else(github::default_fetch),
        deps.now.clone(),
        "https://api.github.com".into(),
    );
    let agent_tokens = agent_token::AgentTokens::new(
        deps.store.clone(),
        defs.values()
            .filter_map(|n| n.agent_token.clone().map(|t| (n.name.clone(), t)))
            .collect(),
    );
    let observer: Arc<dyn Observer> = Arc::new(Releasing {
        github: github.clone(),
        outer: deps.observer,
    });
    let runtime_for = deps.runtime_for.unwrap_or_else(|| {
        let fake: Arc<dyn BoxRuntime> = Arc::new(fake_runtime());
        Arc::new(move |_| Ok(fake.clone()))
    });
    let lifecycle = lifecycle::Lifecycle::new(lifecycle::LifecycleDeps {
        store: deps.store.clone(),
        now: deps.now.clone(),
        defs: defs.clone(),
        runtime_for: runtime_for.clone(),
        stuck_after_ms: deps.stuck_after_ms.unwrap_or(5 * 60_000),
        observer: observer.clone(),
    });
    let wake = lifecycle.clone();
    let release = github.clone();
    let messages = messages::Messages::new(messages::MessagesDeps {
        store: deps.store.clone(),
        now: deps.now.clone(),
        poll_interval_ms: deps.poll_interval_ms.unwrap_or(250),
        lost_after_ms: deps.lost_after_ms.unwrap_or(120_000),
        on_queued: Some(Arc::new(move |ns: &str, key: &str| wake.wake(ns, key))),
        on_init_finished: Some(Arc::new(move |ns: &str, key: &str| {
            let (github, id) = (release.clone(), github::init_token_id(ns, key));
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move { github.release(&id).await });
            }
        })),
        observer: observer.clone(),
    });
    Core {
        namespaces: namespaces::Namespaces::new(deps.store.clone(), defs.clone()),
        workspaces: workspaces::Workspaces::new(workspaces::WorkspacesDeps {
            store: deps.store.clone(),
            now: deps.now.clone(),
            defs: defs.clone(),
            runtime_for,
            box_env: deps.box_env,
            retention_ms: deps.retention_ms.unwrap_or(30 * 24 * 3_600_000),
            observer,
        }),
        reaper: reaper::Reaper::new(messages.clone(), lifecycle.clone(), defs.clone()),
        messages,
        github,
        agent_tokens,
        metrics: metrics::Metrics::new(deps.store.clone(), deps.now, defs),
        lifecycle,
        store: deps.store,
    }
}

#[cfg(test)]
pub(crate) mod testing;
