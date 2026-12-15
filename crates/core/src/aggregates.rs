//! Running totals of a namespace's finished messages, kept in partition
//! `nsmetrics/<namespace>` so the namespace metrics route never reads messages:
//!
//! - `day/<YYYY-MM-DD>`: a `DayBucket` per UTC day (of the message's `createdAt`).
//! - `wd/<YYYY-MM-DD>/<key>`: a `WorkspaceDay` per workspace and day.
//! - `errors`: the latest failed messages.
//! - `done/<key>/<id>`: marks a message as counted, so each counts exactly once.
//! - `meta`: written once the namespace's existing messages are backfilled.
//!
//! Backend batches are single-partition, so a message finishing writes an
//! outbox row (`~out/<id>`) in the same batch as the message, then applies it
//! here and deletes it. Outbox rows left by a crash are applied on the next
//! backfill or workspace delete.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::json;
use ws_store::js::slice16;
use ws_store::{Backend, Op, StoreError};

use crate::jsutil::locale_cmp;
use crate::time::parse_f;
use crate::types::{
    Message, MessageStatus, MessageUsage, ModelUsage, TokenCounts, ToolUsage, WorkspaceState,
};
use crate::usage::{merge_models, merge_tools};

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DayBucket {
    pub messages: f64,
    pub done: f64,
    pub failed: f64,
    pub metered: f64,
    pub nano_aiu: f64,
    pub premium_requests: f64,
    pub tokens: TokenCounts,
    pub llm_calls: f64,
    pub tool_calls: f64,
    pub tool_failures: f64,
    pub errors: f64,
    pub active_ms: f64,
    /// Claude Code: the sum of `costUsd`, over `costed` messages.
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub costed: f64,
    /// Merged by name, not capped.
    pub models: Vec<ModelUsage>,
    pub tools: Vec<ToolUsage>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceDay {
    pub messages: f64,
    pub failed: f64,
    pub metered: f64,
    pub nano_aiu: f64,
    pub tokens: f64,
    /// Claude Code: the sum of `costUsd`, over `costed` messages.
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub costed: f64,
    pub last_message_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentError {
    pub key: String,
    pub message_id: String,
    pub at: String,
    pub created_at: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
struct Errors {
    items: Vec<RecentError>,
}

/// Workspace count per state, in the order states were first counted.
pub type StateCounts = indexmap::IndexMap<WorkspaceState, f64>;

const MAX_ERRORS: usize = 20;
pub const STATES_KEY: &str = "~states";
pub const OUTBOX_PREFIX: &str = "~out/";

/// Keys of internal rows in workspace and message partitions start with this.
pub fn is_internal_key(key: &str) -> bool {
    key.starts_with('~')
}

pub fn is_finished(m: &Message) -> bool {
    m.status.is_finished()
}

fn metrics_of(namespace: &str) -> String {
    format!("nsmetrics/{namespace}")
}

pub(crate) fn to_json<T: Serialize>(v: &T) -> serde_json::Value {
    serde_json::to_value(v).expect("serializable")
}

pub(crate) fn from_json<T: for<'de> Deserialize<'de>>(
    v: serde_json::Value,
) -> Result<T, StoreError> {
    serde_json::from_value(v).map_err(|e| StoreError::Other(format!("bad record: {e}")))
}

fn cost_of(u: Option<&MessageUsage>) -> f64 {
    u.and_then(|u| u.cost_usd).unwrap_or(0.0)
}

fn costed(u: Option<&MessageUsage>) -> f64 {
    if u.is_some_and(|u| u.cost_usd.is_some()) {
        1.0
    } else {
        0.0
    }
}

fn add_to_day(d: DayBucket, m: &Message) -> DayBucket {
    let u = m.usage.as_ref();
    let active = match (&m.started_at, &m.finished_at) {
        (Some(s), Some(f)) => (parse_f(f) - parse_f(s)).max(0.0),
        _ => 0.0,
    };
    DayBucket {
        messages: d.messages + 1.0,
        done: d.done
            + if m.status == MessageStatus::Done {
                1.0
            } else {
                0.0
            },
        failed: d.failed
            + if m.status == MessageStatus::Failed {
                1.0
            } else {
                0.0
            },
        metered: d.metered + if u.is_some() { 1.0 } else { 0.0 },
        nano_aiu: d.nano_aiu + u.map_or(0.0, |u| u.nano_aiu),
        premium_requests: d.premium_requests + u.map_or(0.0, |u| u.premium_requests),
        tokens: u.map_or(d.tokens.clone(), |u| d.tokens.add(&u.tokens)),
        llm_calls: d.llm_calls + u.map_or(0.0, |u| u.llm.calls),
        tool_calls: d.tool_calls + u.map_or(0.0, |u| u.tool_calls),
        tool_failures: d.tool_failures + u.map_or(0.0, |u| u.tool_failures),
        errors: d.errors + u.map_or(0.0, |u| u.errors),
        active_ms: d.active_ms + if active.is_nan() { 0.0 } else { active },
        cost_usd: d.cost_usd + cost_of(u),
        costed: d.costed + costed(u),
        models: match u {
            Some(u) => merge_models([d.models, u.models.clone()].concat(), usize::MAX),
            None => d.models,
        },
        tools: match u {
            Some(u) => merge_tools([d.tools, u.tools.clone()].concat(), usize::MAX),
            None => d.tools,
        },
    }
}

fn add_to_workspace_day(w: Option<WorkspaceDay>, m: &Message) -> WorkspaceDay {
    let w = w.unwrap_or_default();
    let u = m.usage.as_ref();
    WorkspaceDay {
        messages: w.messages + 1.0,
        failed: w.failed
            + if m.status == MessageStatus::Failed {
                1.0
            } else {
                0.0
            },
        metered: w.metered + if u.is_some() { 1.0 } else { 0.0 },
        nano_aiu: w.nano_aiu + u.map_or(0.0, |u| u.nano_aiu),
        tokens: w.tokens + u.map_or(0.0, |u| u.tokens.input + u.tokens.output),
        cost_usd: w.cost_usd + cost_of(u),
        costed: w.costed + costed(u),
        last_message_at: if w.last_message_at > m.created_at {
            w.last_message_at
        } else {
            m.created_at.clone()
        },
    }
}

/// A workspace-day row with its key and date.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyedWorkspaceDay {
    pub day: WorkspaceDay,
    pub key: String,
    pub date: String,
}

pub struct AggregateRead {
    pub days: Vec<Option<DayBucket>>,
    pub workspace_days: Vec<KeyedWorkspaceDay>,
    pub errors: Vec<RecentError>,
}

#[derive(Clone)]
pub struct Aggregates {
    backend: Arc<dyn Backend>,
}

impl Aggregates {
    pub fn new(backend: Arc<dyn Backend>) -> Self {
        Aggregates { backend }
    }

    async fn get<T: for<'de> Deserialize<'de>>(
        &self,
        partition: &str,
        key: &str,
    ) -> Result<Option<(T, String)>, StoreError> {
        match self.backend.get(partition, key).await? {
            Some(e) => Ok(Some((from_json(e.value)?, e.etag))),
            None => Ok(None),
        }
    }

    /// Adds a finished message to its namespace's totals, at most once.
    pub async fn apply(&self, namespace: &str, key: &str, m: &Message) -> Result<(), StoreError> {
        let partition = metrics_of(namespace);
        let marker = format!("done/{key}/{}", m.id);
        let date = slice16(&m.created_at, 10).to_string();
        loop {
            if self.backend.get(&partition, &marker).await?.is_some() {
                return Ok(());
            }
            let day = self
                .get::<DayBucket>(&partition, &format!("day/{date}"))
                .await?;
            let wd = self
                .get::<WorkspaceDay>(&partition, &format!("wd/{date}/{key}"))
                .await?;
            let errors = self.get::<Errors>(&partition, "errors").await?;
            let (day_v, day_e) = day.map_or((DayBucket::default(), None), |(v, e)| (v, Some(e)));
            let (wd_v, wd_e) = wd.map_or((None, None), |(v, e)| (Some(v), Some(e)));
            let mut ops = vec![
                Op::put(&partition, &marker, json!(true), None),
                Op::put(
                    &partition,
                    &format!("day/{date}"),
                    to_json(&add_to_day(day_v, m)),
                    day_e,
                ),
                Op::put(
                    &partition,
                    &format!("wd/{date}/{key}"),
                    to_json(&add_to_workspace_day(wd_v, m)),
                    wd_e,
                ),
            ];
            if m.status == MessageStatus::Failed {
                let (errs, etag) = errors.map_or((Errors::default(), None), |(v, e)| (v, Some(e)));
                let mut items = errs.items;
                items.push(RecentError {
                    key: key.into(),
                    message_id: m.id.clone(),
                    at: m
                        .finished_at
                        .clone()
                        .unwrap_or_else(|| m.created_at.clone()),
                    created_at: m.created_at.clone(),
                    error: slice16(m.error.as_deref().unwrap_or("failed"), 300).to_string(),
                });
                items.sort_by(|a, b| locale_cmp(&b.at, &a.at));
                items.truncate(MAX_ERRORS);
                ops.push(Op::put(
                    &partition,
                    "errors",
                    to_json(&Errors { items }),
                    etag,
                ));
            }
            match self.backend.batch(ops).await {
                Ok(()) => return Ok(()),
                Err(e) if e.is_conflict() => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Applies and removes every outbox row of a workspace's message partition.
    pub async fn drain(
        &self,
        namespace: &str,
        key: &str,
        partition: &str,
    ) -> Result<(), StoreError> {
        for row in self.backend.list(partition, OUTBOX_PREFIX).await? {
            let m: Message = from_json(row.value)?;
            self.apply(namespace, key, &m).await?;
            match self
                .backend
                .batch(vec![Op::delete(partition, &row.key, Some(row.etag))])
                .await
            {
                Err(e) if !e.is_conflict() => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }

    /// Whether the namespace's existing messages were backfilled.
    pub async fn backfilled(&self, namespace: &str) -> Result<bool, StoreError> {
        Ok(self
            .backend
            .get(&metrics_of(namespace), "meta")
            .await?
            .is_some())
    }

    pub async fn mark_backfilled(&self, namespace: &str, at: &str) -> Result<(), StoreError> {
        match self
            .backend
            .batch(vec![Op::put(
                &metrics_of(namespace),
                "meta",
                json!({ "backfilledAt": at }),
                None,
            )])
            .await
        {
            Err(e) if !e.is_conflict() => Err(e),
            _ => Ok(()),
        }
    }

    /// Day buckets and workspace-days for `dates`, plus the recent errors.
    pub async fn read(
        &self,
        namespace: &str,
        dates: &[String],
    ) -> Result<AggregateRead, StoreError> {
        let partition = metrics_of(namespace);
        let mut days = vec![];
        for date in dates {
            days.push(
                self.get::<DayBucket>(&partition, &format!("day/{date}"))
                    .await?
                    .map(|(v, _)| v),
            );
        }
        let mut workspace_days = vec![];
        for date in dates {
            let prefix = format!("wd/{date}/");
            for row in self.backend.list(&partition, &prefix).await? {
                workspace_days.push(KeyedWorkspaceDay {
                    day: from_json(row.value)?,
                    key: row.key[prefix.len()..].to_string(),
                    date: date.clone(),
                });
            }
        }
        let errors = self
            .get::<Errors>(&partition, "errors")
            .await?
            .map(|(v, _)| v.items)
            .unwrap_or_default();
        Ok(AggregateRead {
            days,
            workspace_days,
            errors,
        })
    }
}
