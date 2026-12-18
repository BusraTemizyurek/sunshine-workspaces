//! Wire and stored records. Field order follows the order the TypeScript
//! service wrote keys in, so JSON output is byte-compatible.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use ws_box::BoxSettings;

pub type Labels = IndexMap<String, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceState {
    Creating,
    Ready,
    Running,
    Hibernating,
    Hibernated,
    Resuming,
    #[serde(alias = "deleting")]
    Terminating,
    Failed,
    Terminated,
}

impl WorkspaceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Creating => "creating",
            Self::Ready => "ready",
            Self::Running => "running",
            Self::Hibernating => "hibernating",
            Self::Hibernated => "hibernated",
            Self::Resuming => "resuming",
            Self::Terminating => "terminating",
            Self::Failed => "failed",
            Self::Terminated => "terminated",
        }
    }
    /// Terminating or terminated: takes no messages and keeps its `expiresAt`.
    pub fn is_ended(self) -> bool {
        matches!(self, Self::Terminating | Self::Terminated)
    }
    pub fn parse(s: &str) -> Option<Self> {
        serde_json::from_value(serde_json::Value::String(s.into())).ok()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceError {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InitStatus {
    Pending,
    Running,
    Done,
    Failed,
}

/// The namespace's `init` command for one workspace; runs once, when its box is first created.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceInit {
    pub status: InitStatus,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
    /// The end of the command's output, kept when it fails.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub log_tail: Option<String>,
}

/// What the agent host gets from `GET init`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitClaim {
    pub status: InitStatus,
    /// Only on the claim that moved it to running: a host that sees `running`
    /// without it restarted mid-init and must not run it again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Workspace {
    pub key: String,
    pub state: WorkspaceState,
    pub image: String,
    pub ttl: String,
    pub labels: Labels,
    pub pending_messages: f64,
    pub created_at: String,
    pub last_active_at: String,
    pub expires_at: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<WorkspaceError>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub init: Option<WorkspaceInit>,
    /// Sent to the agent ahead of the first message of each new agent session.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub instructions: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSummary {
    pub key: String,
    pub state: WorkspaceState,
    pub labels: Labels,
    pub pending_messages: f64,
    pub created_at: String,
    pub last_active_at: String,
    pub expires_at: String,
}

/// The stored record: the wire `Workspace` plus fields never sent to clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredWorkspace {
    pub key: String,
    pub state: WorkspaceState,
    pub image: String,
    pub ttl: String,
    pub labels: Labels,
    pub pending_messages: f64,
    pub created_at: String,
    pub last_active_at: String,
    pub expires_at: String,
    pub box_ref: String,
    /// Box settings resolved at creation; missing on old records.
    #[serde(rename = "box", skip_serializing_if = "Option::is_none", default)]
    pub box_settings: Option<BoxSettings>,
    /// sha256 (hex) of the box token.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub token_hash: Option<String>,
    /// Hashes of earlier box tokens that may still be exchanged for a new one
    /// (`POST …/token`). Set on resume from a memory snapshot, so a token
    /// captured in the snapshot only works once; cleared once the new token is used.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub rotate_hashes: Vec<String>,
    /// Why the agent host asked not to snapshot the box (e.g. it couldn't wipe
    /// credentials). Hibernate is refused while set.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub hibernate_hold: Option<String>,
    /// When `state` last changed.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub state_since: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<WorkspaceError>,
    /// The namespace's `init` command when the workspace was created.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub init_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub init: Option<WorkspaceInit>,
    /// Set at creation; immutable.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub instructions: Option<String>,
}

impl StoredWorkspace {
    /// Whether the init command has yet to finish.
    pub fn init_active(&self) -> bool {
        matches!(
            self.init.as_ref().map(|i| i.status),
            Some(InitStatus::Pending | InitStatus::Running)
        )
    }
    pub fn wire(&self) -> Workspace {
        Workspace {
            key: self.key.clone(),
            state: self.state,
            image: self.image.clone(),
            ttl: self.ttl.clone(),
            labels: self.labels.clone(),
            pending_messages: self.pending_messages,
            created_at: self.created_at.clone(),
            last_active_at: self.last_active_at.clone(),
            expires_at: self.expires_at.clone(),
            error: self.error.clone(),
            init: self.init.clone(),
            instructions: self.instructions.clone(),
        }
    }
    pub fn summary(&self) -> WorkspaceSummary {
        WorkspaceSummary {
            key: self.key.clone(),
            state: self.state,
            labels: self.labels.clone(),
            pending_messages: self.pending_messages,
            created_at: self.created_at.clone(),
            last_active_at: self.last_active_at.clone(),
            expires_at: self.expires_at.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageStatus {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl MessageStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenCounts {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub reasoning: f64,
}

impl TokenCounts {
    pub fn add(&self, b: &TokenCounts) -> TokenCounts {
        TokenCounts {
            input: self.input + b.input,
            output: self.output + b.output,
            cache_read: self.cache_read + b.cache_read,
            cache_write: self.cache_write + b.cache_write,
            reasoning: self.reasoning + b.reasoning,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Latency {
    pub count: f64,
    pub sum_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
    pub buckets: Vec<f64>,
    pub p50_ms: f64,
    pub p95_ms: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsage {
    pub model: String,
    pub calls: f64,
    pub tokens: TokenCounts,
    pub nano_aiu: f64,
    pub latency: Latency,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolUsage {
    pub tool: String,
    pub calls: f64,
    pub failures: f64,
    pub latency: Latency,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmUsage {
    pub calls: f64,
    pub user_calls: f64,
    pub agent_calls: f64,
    pub latency: Latency,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageUsage {
    pub aic: f64,
    pub nano_aiu: f64,
    pub premium_requests: f64,
    pub tokens: TokenCounts,
    pub llm: LlmUsage,
    pub models: Vec<ModelUsage>,
    pub tools: Vec<ToolUsage>,
    pub tool_calls: f64,
    pub tool_failures: f64,
    pub subagents: f64,
    pub errors: f64,
    pub aborted: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub copilot_version: Option<String>,
    /// Claude Code: this message's API-equivalent cost in USD (not what a
    /// subscription bills).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub cost_usd: Option<f64>,
    /// Claude Code: the session's running cost total at the end of this message,
    /// which `cost_usd` is the increase of.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub session_cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub claude_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageTimings {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub queue_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub run_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub wall_ms: Option<f64>,
}

/// The stored message; `wire` drops `session_offset`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub id: String,
    pub text: String,
    pub status: MessageStatus,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub heartbeat_at: Option<String>,
    /// Session-log line count when claimed; internal.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub session_offset: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub answer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub timings: Option<MessageTimings>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub usage: Option<MessageUsage>,
    /// The workspace's instructions; only on the agent host's `messages/next`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub instructions: Option<String>,
    /// The workspace's idle TTL in seconds; only on the agent host's `messages/next`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ttl_seconds: Option<i64>,
}

impl Message {
    pub fn wire(&self) -> Message {
        Message {
            session_offset: None,
            ..self.clone()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageResult {
    Answer {
        answer: String,
        /// The agent is finished with the workspace: end it once nothing is queued.
        #[serde(default)]
        done: bool,
    },
    Error {
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GithubToken {
    pub token: String,
    pub expires_at: String,
    /// The token authenticates Copilot CLI; otherwise it is for git and `gh` only.
    pub copilot: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPage {
    pub lines: Vec<String>,
    pub next_offset: f64,
    pub more: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LifecycleKind {
    Create,
    Hibernate,
    Resume,
    Terminate,
    Delete,
}

impl LifecycleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Hibernate => "hibernate",
            Self::Resume => "resume",
            Self::Terminate => "terminate",
            Self::Delete => "delete",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LifecycleTrigger {
    Api,
    Idle,
    Message,
    Retry,
    Expiry,
    Retention,
}

impl LifecycleTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Idle => "idle",
            Self::Message => "message",
            Self::Retry => "retry",
            Self::Expiry => "expiry",
            Self::Retention => "retention",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleEvent {
    pub id: String,
    pub kind: LifecycleKind,
    pub trigger: LifecycleTrigger,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: f64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NamespaceBox {
    #[serde(rename = "type")]
    pub kind: String,
    pub image: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Namespace {
    pub name: String,
    pub labels: Labels,
    pub default_ttl: String,
    pub idle_timeout: Option<String>,
    #[serde(rename = "box")]
    pub box_summary: NamespaceBox,
    pub github_app: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub init: Option<String>,
    pub workspace_count: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NamespaceList {
    pub items: Vec<Namespace>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceList {
    pub items: Vec<WorkspaceSummary>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageList {
    pub items: Vec<Message>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CreateWorkspace {
    pub ttl: Option<String>,
    pub labels: Option<Labels>,
    /// Create only; ignored on update.
    pub instructions: Option<String>,
}

pub type UpdateWorkspace = CreateWorkspace;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkspaceListQuery {
    pub state: Option<WorkspaceState>,
    pub prefix: Option<String>,
    pub label: Vec<String>,
    pub cursor: Option<String>,
    pub limit: usize,
}
