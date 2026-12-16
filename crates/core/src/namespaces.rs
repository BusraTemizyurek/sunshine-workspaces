use ws_box::BoxSettings;

use crate::agent_token::Secret;
use crate::github::GithubAppDef;
use crate::store::Store;
use crate::types::{Labels, Namespace, NamespaceBox, NamespaceList};
use crate::{err, CoreResult, Ctx, Defs, ErrorKind};

pub const DEFAULT_IDLE_TIMEOUT: &str = "PT15M";

/// A namespace as declared in config.
#[derive(Debug, Clone)]
pub struct NamespaceDef {
    pub name: String,
    pub labels: Labels,
    /// ISO 8601 duration; workspaces created without a ttl get this one.
    pub default_ttl: String,
    /// ISO 8601 duration a ready workspace may idle before it hibernates;
    /// `None` never. Config defaults it to `PT15M`.
    pub idle_timeout: Option<String>,
    pub box_settings: BoxSettings,
    /// How boxes authenticate git, `gh` and Copilot; without it they use the server's
    /// COPILOT_GITHUB_TOKEN.
    pub github_app: Option<GithubAppDef>,
    /// Shell command the agent host runs once in a new box, before the first message.
    pub init: Option<String>,
    /// The agent CLI the namespace's boxes run.
    pub agent: AgentKind,
    /// The agent's token (Claude Code's), handed to a box per running message;
    /// without it boxes use the server's CLAUDE_CODE_OAUTH_TOKEN.
    pub agent_token: Option<Secret>,
}

/// The agent CLI a box runs for each message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentKind {
    #[default]
    Copilot,
    Claude,
}

impl AgentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentKind::Copilot => "copilot",
            AgentKind::Claude => "claude",
        }
    }

    /// The box env that selects this agent. Empty for the default (Copilot), so
    /// boxes of namespaces without `agent` get the same env as before.
    pub fn box_env(self) -> Vec<(String, String)> {
        if self == AgentKind::default() {
            return vec![];
        }
        vec![("WORKSPACES_AGENT".into(), self.as_str().into())]
    }
}

impl NamespaceDef {
    pub fn new(name: &str, box_settings: BoxSettings) -> Self {
        NamespaceDef {
            name: name.into(),
            labels: Labels::new(),
            default_ttl: "P14D".into(),
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT.into()),
            box_settings,
            github_app: None,
            init: None,
            agent: AgentKind::default(),
            agent_token: None,
        }
    }
}

pub struct ListQuery {
    pub cursor: Option<String>,
    pub limit: usize,
}

#[derive(Clone)]
pub struct Namespaces {
    store: Store,
    defs: Defs,
}

impl Namespaces {
    pub fn new(store: Store, defs: Defs) -> Self {
        Namespaces { store, defs }
    }

    async fn view(&self, d: &NamespaceDef) -> CoreResult<Namespace> {
        Ok(Namespace {
            name: d.name.clone(),
            labels: d.labels.clone(),
            default_ttl: d.default_ttl.clone(),
            idle_timeout: d.idle_timeout.clone(),
            box_summary: NamespaceBox {
                kind: d.box_settings.kind.clone(),
                image: d.box_settings.image.clone(),
            },
            github_app: d.github_app.is_some(),
            init: d.init.clone(),
            workspace_count: self.store.count_workspaces(&d.name).await?,
        })
    }

    pub async fn get(&self, _ctx: &Ctx, name: &str) -> CoreResult<Namespace> {
        match self.defs.get(name) {
            Some(d) => self.view(d).await,
            None => err(ErrorKind::NotFound, format!("Namespace '{name}' not found")),
        }
    }

    pub async fn list(&self, _ctx: &Ctx, q: &ListQuery) -> CoreResult<NamespaceList> {
        let mut sorted: Vec<&NamespaceDef> = self.defs.values().collect();
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        let page: Vec<_> = sorted
            .into_iter()
            .filter(|d| {
                q.cursor
                    .as_ref()
                    .is_none_or(|c| d.name.as_str() > c.as_str())
            })
            .collect();
        let mut items = vec![];
        for d in page.iter().take(q.limit) {
            items.push(self.view(d).await?);
        }
        let next_cursor = match items.last() {
            Some(last) if page.len() > q.limit => Some(last.name.clone()),
            _ => None,
        };
        Ok(NamespaceList { items, next_cursor })
    }
}
