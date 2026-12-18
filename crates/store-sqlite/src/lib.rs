//! `Backend` on SQLite: one `kv` table, JSON text values, random UUID etags.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rusqlite::{params, Connection, OptionalExtension};
mod transcripts;
pub use transcripts::{file_transcripts, FileTranscripts};

use ws_store::{conflict, single_partition, Backend, Entry, Json, Op, Row, StoreError};

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqliteSettings {
    #[serde(default = "default_path")]
    pub path: String,
}

fn default_path() -> String {
    "./data/workspaces.db".into()
}

impl SqliteSettings {
    pub fn parse(value: &Json) -> Result<Self, String> {
        let settings: Self = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
        if settings.path.trim().is_empty() || settings.path.contains('\0') {
            return Err("path must be a non-empty SQLite path without NUL characters".into());
        }
        Ok(settings)
    }
}

pub struct SqliteStore {
    db: Arc<Mutex<Connection>>,
}

fn other(e: impl std::fmt::Display) -> StoreError {
    StoreError::Other(e.to_string())
}

/// Opens (or creates) the store at `path`, or `":memory:"`.
pub fn sqlite_store(path: &str) -> Result<SqliteStore, StoreError> {
    let db = Connection::open(path).map_err(other)?;
    db.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE IF NOT EXISTS kv (
           partition TEXT NOT NULL,
           key TEXT NOT NULL,
           value TEXT NOT NULL,
           etag TEXT NOT NULL,
           PRIMARY KEY (partition, key)
         ) WITHOUT ROWID;",
    )
    .map_err(other)?;
    Ok(SqliteStore {
        db: Arc::new(Mutex::new(db)),
    })
}

fn parse(value: String) -> Result<Json, StoreError> {
    serde_json::from_str(&value).map_err(other)
}

fn new_etag() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn apply(db: &mut Connection, ops: &[Op]) -> Result<(), StoreError> {
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(other)?;
    for op in ops {
        match op {
            Op::Put {
                partition,
                key,
                value,
                etag,
            } => {
                let text = ws_store::js::stringify(value);
                match etag {
                    None => {
                        let exists: Option<i64> = tx
                            .query_row(
                                "SELECT 1 FROM kv WHERE partition = ? AND key = ?",
                                params![partition, key],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(other)?;
                        if exists.is_some() {
                            return Err(conflict(key));
                        }
                        tx.execute(
                            "INSERT INTO kv (partition, key, value, etag) VALUES (?, ?, ?, ?)",
                            params![partition, key, text, new_etag()],
                        )
                        .map_err(other)?;
                    }
                    Some(etag) => {
                        let n = tx
                            .execute(
                                "UPDATE kv SET value = ?, etag = ? WHERE partition = ? AND key = ? AND etag = ?",
                                params![text, new_etag(), partition, key, etag],
                            )
                            .map_err(other)?;
                        if n == 0 {
                            return Err(conflict(key));
                        }
                    }
                }
            }
            Op::Delete {
                partition,
                key,
                etag,
            } => match etag {
                None => {
                    tx.execute(
                        "DELETE FROM kv WHERE partition = ? AND key = ?",
                        params![partition, key],
                    )
                    .map_err(other)?;
                }
                Some(etag) => {
                    let n = tx
                        .execute(
                            "DELETE FROM kv WHERE partition = ? AND key = ? AND etag = ?",
                            params![partition, key, etag],
                        )
                        .map_err(other)?;
                    if n == 0 {
                        return Err(conflict(key));
                    }
                }
            },
        }
    }
    // Dropping the transaction without commit rolls back.
    tx.commit().map_err(other)
}

impl SqliteStore {
    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || f(&mut db.lock().unwrap()))
            .await
            .map_err(other)?
    }
}

#[async_trait]
impl Backend for SqliteStore {
    async fn get(&self, partition: &str, key: &str) -> Result<Option<Entry>, StoreError> {
        let (p, k) = (partition.to_string(), key.to_string());
        let row: Option<(String, String)> = self
            .run(move |db| {
                db.prepare_cached("SELECT value, etag FROM kv WHERE partition = ? AND key = ?")
                    .and_then(|mut s| {
                        s.query_row(params![p, k], |r| Ok((r.get(0)?, r.get(1)?)))
                            .optional()
                    })
                    .map_err(other)
            })
            .await?;
        row.map(|(value, etag)| {
            Ok(Entry {
                value: parse(value)?,
                etag,
            })
        })
        .transpose()
    }

    async fn batch(&self, ops: Vec<Op>) -> Result<(), StoreError> {
        if single_partition(&ops)?.is_none() {
            return Ok(());
        }
        self.run(move |db| apply(db, &ops)).await
    }

    async fn list(&self, partition: &str, prefix: &str) -> Result<Vec<Row>, StoreError> {
        let (p, pre) = (partition.to_string(), prefix.to_string());
        let rows: Vec<(String, String, String)> = self
            .run(move |db| {
                let mut s = db
                    .prepare_cached(
                        "SELECT key, value, etag FROM kv WHERE partition = ? AND substr(key, 1, ?) = ? ORDER BY key",
                    )
                    .map_err(other)?;
                let n = pre.chars().count() as i64;
                let rows = s
                    .query_map(params![p, n, pre], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .map_err(other)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(other)?;
                Ok(rows)
            })
            .await?;
        rows.into_iter()
            .map(|(key, value, etag)| {
                Ok(Row {
                    key,
                    value: parse(value)?,
                    etag,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    ws_store::store_contract_tests!(crate::sqlite_store(":memory:").unwrap());

    mod file {
        fn fresh() -> crate::SqliteStore {
            let dir = std::env::current_dir().unwrap().join("target-test-db");
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("{}.db", uuid::Uuid::new_v4()));
            crate::sqlite_store(path.to_str().unwrap()).unwrap()
        }
        ws_store::store_contract_tests!(fresh());
    }

    #[tokio::test]
    async fn persists_across_reopen() {
        let dir = std::env::current_dir().unwrap().join("target-test-db");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{}.db", uuid::Uuid::new_v4()));
        let path = path.to_str().unwrap();
        {
            let s = crate::sqlite_store(path).unwrap();
            s.batch(vec![Op::put("p", "k", json!({"a": 1}), None)])
                .await
                .unwrap();
        }
        let s = crate::sqlite_store(path).unwrap();
        assert_eq!(
            s.get("p", "k").await.unwrap().unwrap().value,
            json!({"a": 1})
        );
        let _ = std::fs::remove_file(path);
    }
}
