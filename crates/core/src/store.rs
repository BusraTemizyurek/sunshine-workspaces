//! Persists workspaces in a key-value `Backend`. Writes return `false` when a
//! precondition fails: `create` when the record exists, `update`/`delete`
//! when the record changed since it was read.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use ws_store::{Backend, Op, StoreError, TranscriptStore};

use crate::aggregates::{
    from_json, is_finished, is_internal_key, to_json, Aggregates, StateCounts, OUTBOX_PREFIX,
    STATES_KEY,
};
use crate::types::{Labels, LifecycleEvent, Message, StoredWorkspace, WorkspaceState};

type R<T> = Result<T, StoreError>;

/// A record with the etag it was read at, for conditional writes.
#[derive(Debug, Clone, PartialEq)]
pub struct Versioned<T> {
    pub value: T,
    pub etag: String,
}

/// An entry of the per-namespace expiry index.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpiryRow {
    pub key: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Default)]
pub struct WorkspaceListOptions {
    pub after: Option<String>,
    pub limit: usize,
    pub state: Option<WorkspaceState>,
    pub prefix: Option<String>,
    pub labels: Labels,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRead {
    pub lines: Vec<String>,
    pub next_offset: f64,
    pub more: bool,
}

/// A chunk of a session log stored in the backend before transcripts had
/// their own store; read only by `migrate_session`.
#[derive(Deserialize)]
struct Chunk {
    lines: Vec<String>,
}

/// The expiry index lives in the workspace partition (batches are single
/// partition) under internal keys that sort by time.
const EXPIRY_PREFIX: &str = "~exp/";
const EXPIRY_DONE_KEY: &str = "~expiry-backfilled";
const SESSIONS_MIGRATED_KEY: &str = "~sessions-migrated";

fn expiry_key(expires_at: &str, key: &str) -> String {
    format!("{EXPIRY_PREFIX}{expires_at}/{key}")
}
fn workspaces_of(ns: &str) -> String {
    format!("workspaces/{ns}")
}
fn messages_of(ns: &str, key: &str) -> String {
    format!("messages/{ns}/{key}")
}
fn idempotency_row(key: &str) -> String {
    format!(
        "~idempotency/{}",
        hex::encode(Sha256::digest(key.as_bytes()))
    )
}
fn legacy_session_of(ns: &str, key: &str) -> String {
    format!("session/{ns}/{key}")
}
fn lifecycle_of(ns: &str, key: &str) -> String {
    format!("lifecycle/{ns}/{key}")
}

struct Step {
    ops: Vec<Op>,
    from: Option<WorkspaceState>,
    to: Option<WorkspaceState>,
}

#[derive(Clone)]
pub struct Store {
    backend: Arc<dyn Backend>,
    transcripts: Arc<dyn TranscriptStore>,
    pub aggregates: Aggregates,
}

impl Store {
    /// Stable ownership label for boxes created by services sharing this store.
    pub async fn box_owner(&self) -> R<String> {
        loop {
            if let Some(owner) = self.read::<String>("service", "box-owner").await? {
                return Ok(owner.value);
            }
            let (_, owner) = crate::messages::new_box_token();
            self.put("service", "box-owner", json!(owner), None).await?;
        }
    }

    pub fn new(backend: Arc<dyn Backend>, transcripts: Arc<dyn TranscriptStore>) -> Self {
        Store {
            aggregates: Aggregates::new(backend.clone()),
            backend,
            transcripts,
        }
    }

    /// Both stores in memory (tests, `WORKSPACES_STORE=memory`).
    pub fn memory() -> Self {
        Store::new(
            Arc::new(ws_store::memory_store()),
            Arc::new(ws_store::memory_transcripts()),
        )
    }

    pub fn backend(&self) -> &Arc<dyn Backend> {
        &self.backend
    }

    async fn attempt(&self, ops: Vec<Op>) -> R<bool> {
        match self.backend.batch(ops).await {
            Ok(()) => Ok(true),
            Err(e) if e.is_conflict() => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn read<T: for<'de> Deserialize<'de>>(
        &self,
        p: &str,
        k: &str,
    ) -> R<Option<Versioned<T>>> {
        match self.backend.get(p, k).await? {
            Some(e) => Ok(Some(Versioned {
                value: from_json(e.value)?,
                etag: e.etag,
            })),
            None => Ok(None),
        }
    }

    async fn put(&self, p: &str, k: &str, v: Value, etag: Option<String>) -> R<bool> {
        self.attempt(vec![Op::put(p, k, v, etag)]).await
    }

    async fn clear(&self, p: &str) -> R<()> {
        let ops = self
            .backend
            .list(p, "")
            .await?
            .into_iter()
            .map(|r| Op::delete(p, &r.key, None))
            .collect();
        self.backend.batch(ops).await
    }

    async fn scan<T: for<'de> Deserialize<'de>>(
        &self,
        p: &str,
        after: Option<&str>,
        prefix: Option<&str>,
    ) -> R<Vec<T>> {
        let mut out = vec![];
        for row in self.backend.list(p, prefix.unwrap_or("")).await? {
            if !is_internal_key(&row.key) && after.is_none_or(|a| row.key.as_str() > a) {
                out.push(from_json(row.value)?);
            }
        }
        Ok(out)
    }

    async fn count_states(&self, ns: &str) -> R<StateCounts> {
        let mut counts = StateCounts::new();
        for w in self
            .scan::<StoredWorkspace>(&workspaces_of(ns), None, None)
            .await?
        {
            *counts.entry(w.state).or_insert(0.0) += 1.0;
        }
        Ok(counts)
    }

    /// The state counter, created from a scan the first time it is needed.
    async fn states_row(&self, ns: &str) -> R<Versioned<StateCounts>> {
        loop {
            if let Some(row) = self.read(&workspaces_of(ns), STATES_KEY).await? {
                return Ok(row);
            }
            let counts = self.count_states(ns).await?;
            self.put(&workspaces_of(ns), STATES_KEY, to_json(&counts), None)
                .await?;
        }
    }

    /// Writes a workspace and its state counter in one batch. `plan` checks
    /// the workspace precondition (returning `None` when it fails) and says
    /// how the state changes; a conflict on the counter alone is retried.
    async fn write_workspace<F, Fut>(&self, ns: &str, plan: F) -> R<bool>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = R<Option<Step>>>,
    {
        loop {
            let counter = self.states_row(ns).await?;
            let Some(mut step) = plan().await? else {
                return Ok(false);
            };
            if step.from != step.to {
                let mut next = counter.value.clone();
                if let Some(f) = step.from {
                    let e = next.entry(f).or_insert(0.0);
                    *e = (*e - 1.0).max(0.0);
                }
                if let Some(t) = step.to {
                    *next.entry(t).or_insert(0.0) += 1.0;
                }
                step.ops.push(Op::put(
                    &workspaces_of(ns),
                    STATES_KEY,
                    to_json(&next),
                    Some(counter.etag),
                ));
            }
            if self.attempt(step.ops).await? {
                return Ok(true);
            }
        }
    }

    /// Writes a message. When it becomes finished, an outbox row is written in
    /// the same batch, then applied to the namespace's totals.
    async fn write_message(
        &self,
        ns: &str,
        key: &str,
        m: &Message,
        etag: Option<String>,
        idempotency_key: Option<&str>,
    ) -> R<bool> {
        let partition = messages_of(ns, key);
        let mut was_finished = false;
        if let Some(etag) = &etag {
            let current = self.read::<Message>(&partition, &m.id).await?;
            match current {
                Some(c) if &c.etag == etag => was_finished = is_finished(&c.value),
                _ => return Ok(false),
            }
        }
        let mut ops = vec![Op::put(&partition, &m.id, to_json(m), etag)];
        if let Some(key) = idempotency_key {
            ops.push(Op::put(
                &partition,
                &idempotency_row(key),
                json!(m.id),
                None,
            ));
        }
        let finishing = !was_finished && is_finished(m);
        if finishing {
            ops.push(Op::put(
                &partition,
                &format!("{OUTBOX_PREFIX}{}", m.id),
                to_json(m),
                None,
            ));
        }
        if !self.attempt(ops).await? {
            return Ok(false);
        }
        if finishing {
            self.aggregates.drain(ns, key, &partition).await?;
        }
        Ok(true)
    }

    /// Ops that move a workspace's index row from `before` to `after`.
    async fn index_ops(
        &self,
        ns: &str,
        before: Option<&StoredWorkspace>,
        after: Option<&StoredWorkspace>,
    ) -> R<Vec<Op>> {
        if before.map(|w| &w.expires_at) == after.map(|w| &w.expires_at) {
            return Ok(vec![]);
        }
        let partition = workspaces_of(ns);
        let mut ops = vec![];
        if let Some(b) = before {
            ops.push(Op::delete(
                &partition,
                &expiry_key(&b.expires_at, &b.key),
                None,
            ));
        }
        if let Some(a) = after {
            let key = expiry_key(&a.expires_at, &a.key);
            // The row may already exist (backfill); overwrite it under its etag.
            let existing = self.backend.get(&partition, &key).await?;
            ops.push(Op::put(
                &partition,
                &key,
                to_json(&ExpiryRow {
                    key: a.key.clone(),
                    expires_at: a.expires_at.clone(),
                }),
                existing.map(|e| e.etag),
            ));
        }
        Ok(ops)
    }

    // ---- workspaces ----

    pub async fn get_workspace(
        &self,
        ns: &str,
        key: &str,
    ) -> R<Option<Versioned<StoredWorkspace>>> {
        self.read(&workspaces_of(ns), key).await
    }

    pub async fn create_workspace(&self, ns: &str, w: &StoredWorkspace) -> R<bool> {
        self.write_workspace(ns, || async {
            if self
                .backend
                .get(&workspaces_of(ns), &w.key)
                .await?
                .is_some()
            {
                return Ok(None);
            }
            let mut ops = vec![Op::put(&workspaces_of(ns), &w.key, to_json(w), None)];
            ops.extend(self.index_ops(ns, None, Some(w)).await?);
            Ok(Some(Step {
                ops,
                from: None,
                to: Some(w.state),
            }))
        })
        .await
    }

    pub async fn update_workspace(&self, ns: &str, w: &StoredWorkspace, etag: &str) -> R<bool> {
        self.write_workspace(ns, || async {
            let current = self
                .read::<StoredWorkspace>(&workspaces_of(ns), &w.key)
                .await?;
            let Some(current) = current.filter(|c| c.etag == etag) else {
                return Ok(None);
            };
            let mut ops = vec![Op::put(
                &workspaces_of(ns),
                &w.key,
                to_json(w),
                Some(etag.to_string()),
            )];
            ops.extend(self.index_ops(ns, Some(&current.value), Some(w)).await?);
            Ok(Some(Step {
                ops,
                from: Some(current.value.state),
                to: Some(w.state),
            }))
        })
        .await
    }

    pub async fn delete_workspace(&self, ns: &str, key: &str, etag: &str) -> R<bool> {
        self.write_workspace(ns, || async {
            let current = self
                .read::<StoredWorkspace>(&workspaces_of(ns), key)
                .await?;
            let Some(current) = current.filter(|c| c.etag == etag) else {
                return Ok(None);
            };
            let mut ops = vec![Op::delete(&workspaces_of(ns), key, Some(etag.to_string()))];
            ops.extend(self.index_ops(ns, Some(&current.value), None).await?);
            Ok(Some(Step {
                ops,
                from: Some(current.value.state),
                to: None,
            }))
        })
        .await
    }

    pub async fn count_workspaces(&self, ns: &str) -> R<f64> {
        Ok(self.states(ns).await?.values().sum())
    }

    /// Index rows of workspaces whose `expiresAt` is at or before `at`, oldest
    /// first. Rows may be stale; callers re-read the record.
    pub async fn expired(&self, ns: &str, at: &str, limit: usize) -> R<Vec<ExpiryRow>> {
        let mut rows = vec![];
        for row in self.backend.list(&workspaces_of(ns), EXPIRY_PREFIX).await? {
            let v: ExpiryRow = from_json(row.value)?;
            if rows.len() >= limit || v.expires_at.as_str() > at {
                break;
            }
            rows.push(v);
        }
        Ok(rows)
    }

    /// Removes one index row, e.g. a stale one.
    pub async fn drop_expiry(&self, ns: &str, row: &ExpiryRow) -> R<()> {
        self.backend
            .batch(vec![Op::delete(
                &workspaces_of(ns),
                &expiry_key(&row.expires_at, &row.key),
                None,
            )])
            .await
    }

    /// Indexes workspaces written before the expiry index existed; a no-op once done.
    pub async fn backfill_expiry(&self, ns: &str) -> R<()> {
        let partition = workspaces_of(ns);
        if self
            .backend
            .get(&partition, EXPIRY_DONE_KEY)
            .await?
            .is_some()
        {
            return Ok(());
        }
        for w in self.scan::<StoredWorkspace>(&partition, None, None).await? {
            let key = expiry_key(&w.expires_at, &w.key);
            let existing = self.backend.get(&partition, &key).await?;
            self.attempt(vec![Op::put(
                &partition,
                &key,
                to_json(&ExpiryRow {
                    key: w.key.clone(),
                    expires_at: w.expires_at.clone(),
                }),
                existing.map(|e| e.etag),
            )])
            .await?;
        }
        self.put(&partition, EXPIRY_DONE_KEY, json!(true), None)
            .await?;
        Ok(())
    }

    /// Runs `migrate_session` for every workspace of `ns` once, then marks
    /// the namespace done.
    pub async fn migrate_sessions(&self, ns: &str) -> R<()> {
        let partition = workspaces_of(ns);
        if self
            .backend
            .get(&partition, SESSIONS_MIGRATED_KEY)
            .await?
            .is_some()
        {
            return Ok(());
        }
        for w in self.scan::<StoredWorkspace>(&partition, None, None).await? {
            self.migrate_session(ns, &w.key).await?;
        }
        self.put(&partition, SESSIONS_MIGRATED_KEY, json!(true), None)
            .await?;
        Ok(())
    }

    /// Workspaces sorted by key, starting after `after`, matching every filter.
    pub async fn list_workspaces(
        &self,
        ns: &str,
        o: &WorkspaceListOptions,
    ) -> R<Vec<StoredWorkspace>> {
        let mut items = vec![];
        for w in self
            .scan::<StoredWorkspace>(&workspaces_of(ns), o.after.as_deref(), o.prefix.as_deref())
            .await?
        {
            if items.len() >= o.limit {
                break;
            }
            if o.state.is_none_or(|s| w.state == s)
                && o.labels.iter().all(|(k, v)| w.labels.get(k) == Some(v))
            {
                items.push(w);
            }
        }
        Ok(items)
    }

    // ---- messages ----

    pub async fn create_message(&self, ns: &str, key: &str, m: &Message) -> R<bool> {
        self.write_message(ns, key, m, None, None).await
    }

    pub async fn create_idempotent_message(
        &self,
        ns: &str,
        key: &str,
        m: &Message,
        idempotency_key: Option<&str>,
    ) -> R<bool> {
        self.write_message(ns, key, m, None, idempotency_key).await
    }

    pub async fn get_idempotent_message(
        &self,
        ns: &str,
        key: &str,
        idempotency_key: &str,
    ) -> R<Option<Message>> {
        let Some(row) = self
            .read::<String>(&messages_of(ns, key), &idempotency_row(idempotency_key))
            .await?
        else {
            return Ok(None);
        };
        Ok(self
            .get_message(ns, key, &row.value)
            .await?
            .map(|m| m.value))
    }

    pub async fn update_message(&self, ns: &str, key: &str, m: &Message, etag: &str) -> R<bool> {
        self.write_message(ns, key, m, Some(etag.to_string()), None)
            .await
    }

    pub async fn get_message(
        &self,
        ns: &str,
        key: &str,
        id: &str,
    ) -> R<Option<Versioned<Message>>> {
        self.read(&messages_of(ns, key), id).await
    }

    /// All messages of a workspace, oldest first, with their etags.
    pub async fn list_messages(&self, ns: &str, key: &str) -> R<Vec<Versioned<Message>>> {
        let mut items = vec![];
        for row in self.backend.list(&messages_of(ns, key), "").await? {
            if is_internal_key(&row.key) {
                continue;
            }
            items.push(Versioned {
                value: from_json(row.value)?,
                etag: row.etag,
            });
        }
        Ok(items)
    }

    pub async fn delete_messages(&self, ns: &str, key: &str) -> R<()> {
        self.aggregates
            .drain(ns, key, &messages_of(ns, key))
            .await?;
        self.clear(&messages_of(ns, key)).await
    }

    // ---- aggregates ----

    /// Workspace count per state, from a counter kept with every workspace write.
    pub async fn states(&self, ns: &str) -> R<StateCounts> {
        Ok(self.states_row(ns).await?.value)
    }

    /// Applies any finished messages of a workspace not yet counted.
    pub async fn backfill_workspace(&self, ns: &str, key: &str) -> R<()> {
        let partition = messages_of(ns, key);
        self.aggregates.drain(ns, key, &partition).await?;
        for row in self.backend.list(&partition, "").await? {
            if is_internal_key(&row.key) {
                continue;
            }
            let m: Message = from_json(row.value)?;
            if is_finished(&m) {
                self.aggregates.apply(ns, key, &m).await?;
            }
        }
        Ok(())
    }

    // ---- session ----

    pub async fn append_session(&self, ns: &str, key: &str, lines: &[String]) -> R<()> {
        self.transcripts.append(ns, key, lines).await?;
        Ok(())
    }

    /// Lines from `offset`; stops before exceeding `max_bytes` (UTF-16 units),
    /// but always returns at least one line when any remain.
    pub async fn read_session(
        &self,
        ns: &str,
        key: &str,
        offset: f64,
        max_bytes: f64,
    ) -> R<SessionRead> {
        let page = self
            .transcripts
            .read(ns, key, offset.max(0.0) as u64, max_bytes.max(0.0) as u64)
            .await?;
        Ok(SessionRead {
            lines: page.lines,
            next_offset: page.next_offset as f64,
            more: page.more,
        })
    }

    /// Number of lines in the log.
    pub async fn count_session(&self, ns: &str, key: &str) -> R<f64> {
        Ok(self.transcripts.count(ns, key).await? as f64)
    }

    pub async fn delete_session(&self, ns: &str, key: &str) -> R<()> {
        self.transcripts.delete(ns, key).await?;
        // A log not yet moved by `migrate_session` (see there).
        self.clear(&legacy_session_of(ns, key)).await
    }

    /// Moves a session log stored in the backend (partition
    /// `session/<ns>/<key>`, before transcripts had their own store) to the
    /// transcript store, then removes it from the backend. Idempotent: a log
    /// already in the transcript store is not appended again.
    pub async fn migrate_session(&self, ns: &str, key: &str) -> R<bool> {
        let partition = legacy_session_of(ns, key);
        let rows = self.backend.list(&partition, "").await?;
        if rows.is_empty() {
            return Ok(false);
        }
        if self.transcripts.count(ns, key).await? == 0 {
            let mut lines = vec![];
            for row in rows.into_iter().filter(|r| r.key.starts_with('c')) {
                let chunk: Chunk = from_json(row.value)?;
                lines.extend(chunk.lines);
            }
            self.transcripts.append(ns, key, &lines).await?;
        }
        self.clear(&partition).await?;
        Ok(true)
    }

    // ---- lifecycle ----

    pub async fn append_lifecycle(&self, ns: &str, key: &str, e: &LifecycleEvent) -> R<()> {
        self.put(&lifecycle_of(ns, key), &e.id, to_json(e), None)
            .await?;
        Ok(())
    }

    /// Oldest first.
    pub async fn list_lifecycle(&self, ns: &str, key: &str) -> R<Vec<LifecycleEvent>> {
        self.scan(&lifecycle_of(ns, key), None, None).await
    }

    pub async fn delete_lifecycle(&self, ns: &str, key: &str) -> R<()> {
        self.clear(&lifecycle_of(ns, key)).await
    }
}
