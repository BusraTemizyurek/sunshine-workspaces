//! A small partitioned key-value store with optimistic concurrency.
//!
//! `batch` is atomic: every op applies or none do. All ops in one batch must
//! target the same partition.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use async_trait::async_trait;
pub use serde_json;
pub use serde_json::Value as Json;

mod contract;
pub mod js;
mod transcript;
mod transcript_contract;

pub use transcript::{
    check_lines, fill_page, memory_transcripts, MemoryTranscripts, TranscriptPage, TranscriptStore,
};

/// Settings owned by the in-memory backend.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemorySettings {}

impl MemorySettings {
    pub fn parse(value: &Json) -> Result<Self, String> {
        serde_json::from_value(value.clone()).map_err(|e| e.to_string())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub value: Json,
    pub etag: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub key: String,
    pub value: Json,
    pub etag: String,
}

/// `Put` without `etag` creates the row only if it is absent; with `etag` it
/// replaces the row only if its current etag matches. `Delete` without `etag`
/// removes the row if present; with `etag` it requires a match.
#[derive(Debug, Clone)]
pub enum Op {
    Put {
        partition: String,
        key: String,
        value: Json,
        etag: Option<String>,
    },
    Delete {
        partition: String,
        key: String,
        etag: Option<String>,
    },
}

impl Op {
    pub fn put(partition: &str, key: &str, value: Json, etag: Option<String>) -> Op {
        Op::Put {
            partition: partition.to_string(),
            key: key.to_string(),
            value,
            etag,
        }
    }
    pub fn delete(partition: &str, key: &str, etag: Option<String>) -> Op {
        Op::Delete {
            partition: partition.to_string(),
            key: key.to_string(),
            etag,
        }
    }
    pub fn partition(&self) -> &str {
        match self {
            Op::Put { partition, .. } | Op::Delete { partition, .. } => partition,
        }
    }
    pub fn key(&self) -> &str {
        match self {
            Op::Put { key, .. } | Op::Delete { key, .. } => key,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A precondition (absent row or etag) failed; nothing was written.
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Other(String),
}

impl StoreError {
    pub fn is_conflict(&self) -> bool {
        matches!(self, StoreError::Conflict(_))
    }
}

pub fn conflict(key: &str) -> StoreError {
    StoreError::Conflict(format!("Precondition failed for '{key}'"))
}

#[async_trait]
pub trait Backend: Send + Sync {
    async fn get(&self, partition: &str, key: &str) -> Result<Option<Entry>, StoreError>;
    /// Applies all ops atomically; fails with `Conflict` if any precondition fails.
    async fn batch(&self, ops: Vec<Op>) -> Result<(), StoreError>;
    /// Rows whose key starts with `prefix`, ordered by key.
    async fn list(&self, partition: &str, prefix: &str) -> Result<Vec<Row>, StoreError>;
}

/// The shared partition of `ops`, or `None` for an empty batch.
pub fn single_partition(ops: &[Op]) -> Result<Option<String>, StoreError> {
    let Some(first) = ops.first() else {
        return Ok(None);
    };
    let p = first.partition();
    if ops.iter().any(|op| op.partition() != p) {
        return Err(StoreError::Other(
            "A batch must target a single partition".into(),
        ));
    }
    Ok(Some(p.to_string()))
}

/// In-memory backend with monotonic etags.
#[derive(Default)]
pub struct MemoryStore {
    inner: Mutex<MemoryInner>,
}

#[derive(Default)]
struct MemoryInner {
    partitions: HashMap<String, BTreeMap<String, Entry>>,
    version: u64,
}

pub fn memory_store() -> MemoryStore {
    MemoryStore::default()
}

#[async_trait]
impl Backend for MemoryStore {
    async fn get(&self, partition: &str, key: &str) -> Result<Option<Entry>, StoreError> {
        let inner = self.inner.lock().unwrap();
        Ok(inner
            .partitions
            .get(partition)
            .and_then(|p| p.get(key))
            .cloned())
    }

    async fn batch(&self, ops: Vec<Op>) -> Result<(), StoreError> {
        let Some(partition) = single_partition(&ops)? else {
            return Ok(());
        };
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner
            .partitions
            .get(&partition)
            .cloned()
            .unwrap_or_default();
        let mut version = inner.version;
        for op in ops {
            match op {
                Op::Put {
                    key, value, etag, ..
                } => {
                    let current = next.get(&key);
                    let fails = match &etag {
                        None => current.is_some(),
                        Some(e) => current.map(|c| &c.etag) != Some(e),
                    };
                    if fails {
                        return Err(conflict(&key));
                    }
                    version += 1;
                    next.insert(
                        key,
                        Entry {
                            value,
                            etag: version.to_string(),
                        },
                    );
                }
                Op::Delete { key, etag, .. } => {
                    if let Some(e) = &etag {
                        if next.get(&key).map(|c| &c.etag) != Some(e) {
                            return Err(conflict(&key));
                        }
                    }
                    next.remove(&key);
                }
            }
        }
        inner.version = version;
        inner.partitions.insert(partition, next);
        Ok(())
    }

    async fn list(&self, partition: &str, prefix: &str) -> Result<Vec<Row>, StoreError> {
        let inner = self.inner.lock().unwrap();
        Ok(inner
            .partitions
            .get(partition)
            .map(|p| {
                p.range(prefix.to_string()..)
                    .take_while(|(k, _)| k.starts_with(prefix))
                    .map(|(k, e)| Row {
                        key: k.clone(),
                        value: e.value.clone(),
                        etag: e.etag.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    crate::store_contract_tests!(crate::memory_store());
}
