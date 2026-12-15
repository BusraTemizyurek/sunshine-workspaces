//! Hands a namespace's agent token (Claude Code's) to its boxes, for a running
//! message only. The box host passes it to the CLI on a pipe and never stores it.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use serde::Serialize;

use crate::store::Store;
use crate::types::MessageStatus;
use crate::{err, CoreResult, Ctx, ErrorKind};

/// A secret from config. `Debug` never shows it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(pub String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

#[derive(Serialize)]
pub struct AgentToken {
    pub token: String,
}

struct Inner {
    store: Store,
    /// By namespace.
    tokens: HashMap<String, Secret>,
}

#[derive(Clone)]
pub struct AgentTokens(Arc<Inner>);

impl AgentTokens {
    pub fn new(store: Store, tokens: HashMap<String, Secret>) -> Self {
        AgentTokens(Arc::new(Inner { store, tokens }))
    }

    /// The agent token of `ns`, for its running message `message_id`.
    pub async fn token(
        &self,
        _ctx: &Ctx,
        ns: &str,
        key: &str,
        message_id: &str,
    ) -> CoreResult<AgentToken> {
        let Some(secret) = self.0.tokens.get(ns) else {
            return err(
                ErrorKind::NotFound,
                format!("Namespace '{ns}' has no agent token configured"),
            );
        };
        let m = self.0.store.get_message(ns, key, message_id).await?;
        if m.map(|m| m.value.status) != Some(MessageStatus::Running) {
            return err(
                ErrorKind::Conflict,
                format!("Message '{message_id}' is not running"),
            );
        }
        Ok(AgentToken {
            token: secret.0.clone(),
        })
    }
}
