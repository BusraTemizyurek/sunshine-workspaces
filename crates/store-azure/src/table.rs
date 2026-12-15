//! `Backend` on Azure Table Storage: one table, PartitionKey/RowKey from the
//! store's partition/key (escaped), the JSON value split across string
//! properties, and batches as entity group transactions.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use reqwest::{Method, StatusCode};
use serde_json::{json, Map, Value};
use ws_store::{conflict, single_partition, Backend, Entry, Json, Op, Row, StoreError};

use crate::http::{describe, Http, Service};
use crate::{decode_key, encode_key, other};

/// Azure caps a string property at 64 KiB (32K UTF-16 units).
const PART_UNITS: usize = 30_000;
/// Keeps an entity under Azure's 1 MiB.
const MAX_PARTS: usize = 15;
const MAX_BATCH_OPS: usize = 100;
/// Azure's 4 MiB batch payload limit, with room for the envelope.
const MAX_BATCH_BYTES: usize = 4_000_000;
/// Batches whose unconditional delete raced with another delete are retried.
const DELETE_RACE_RETRIES: usize = 5;
const JSON_META: &str = "application/json;odata=minimalmetadata";

pub struct AzureTables {
    http: Arc<Http>,
    base: String,
    table: String,
}

impl AzureTables {
    pub(crate) fn new(http: Arc<Http>, base: &str, table: &str) -> Self {
        AzureTables {
            http,
            base: base.trim_end_matches('/').to_string(),
            table: table.to_string(),
        }
    }

    /// Creates the table if it does not exist.
    pub async fn ensure_table(&self) -> Result<(), StoreError> {
        let url = format!("{}/Tables", self.base);
        let body = json!({ "TableName": self.table }).to_string();
        let res = self
            .http
            .send(Service::Table, true, || {
                self.http
                    .request(Method::POST, &url)
                    .header("content-type", "application/json")
                    .header("accept", "application/json;odata=nometadata")
                    .header("prefer", "return-no-content")
                    .body(body.clone())
            })
            .await
            .map_err(|f| other(f.message))?;
        match res.status().as_u16() {
            200..=299 | 409 => Ok(()),
            _ => Err(other(format!("create table: {}", describe(res).await))),
        }
    }

    fn entity_url(&self, pk: &str, rk: &str) -> String {
        format!(
            "{}/{}(PartitionKey='{pk}',RowKey='{rk}')",
            self.base, self.table
        )
    }
}

/// The JSON text split into string properties `v0`… with the count in `n`.
fn to_entity(pk: &str, rk: &str, value: &Json) -> Result<Map<String, Value>, StoreError> {
    let text = ws_store::js::stringify(value);
    let mut parts = vec![String::new()];
    let mut units = 0;
    for c in text.chars() {
        if units + c.len_utf16() > PART_UNITS {
            parts.push(String::new());
            units = 0;
        }
        units += c.len_utf16();
        parts.last_mut().unwrap().push(c);
    }
    if parts.len() > MAX_PARTS {
        return Err(other(format!(
            "Value for '{}' is too large for Azure Table Storage ({} UTF-16 units, max {})",
            decode_key(rk).unwrap_or_else(|_| rk.to_string()),
            ws_store::js::len16(&text),
            PART_UNITS * MAX_PARTS
        )));
    }
    let mut e = Map::new();
    e.insert("PartitionKey".into(), json!(pk));
    e.insert("RowKey".into(), json!(rk));
    e.insert("n".into(), json!(parts.len()));
    for (i, p) in parts.into_iter().enumerate() {
        e.insert(format!("v{i}"), json!(p));
    }
    Ok(e)
}

fn from_entity(e: &Value) -> Result<Json, StoreError> {
    let n = e["n"].as_u64().ok_or_else(|| other("entity without 'n'"))?;
    let mut text = String::new();
    for i in 0..n {
        text.push_str(
            e[format!("v{i}")]
                .as_str()
                .ok_or_else(|| other(format!("entity without 'v{i}'")))?,
        );
    }
    serde_json::from_str(&text).map_err(other)
}

/// The required state of a row before the batch.
#[derive(Debug, Clone, PartialEq)]
enum Pre {
    Absent,
    Match(String),
}

/// One row's ops folded into a single operation on its state before the batch.
#[derive(Debug, Clone, PartialEq)]
enum Net {
    Insert(Json),
    Replace(Json, String),
    Upsert(Json),
    Delete(String),
    /// Unconditional delete, or create-then-delete (must be absent): decided after a read.
    DeleteAny {
        must_be_absent: bool,
    },
}

/// Folds each key's ops in order; `Err(key)` when they contradict each other.
fn fold(ops: Vec<Op>) -> Result<BTreeMap<String, Net>, String> {
    #[derive(Clone)]
    enum Cur {
        Initial,
        Present(Json),
        Gone,
    }
    let mut rows: BTreeMap<String, (Option<Pre>, Cur)> = BTreeMap::new();
    let mut order = vec![];
    for op in ops {
        let key = op.key().to_string();
        if !rows.contains_key(&key) {
            order.push(key.clone());
        }
        let (pre, cur) = rows.entry(key.clone()).or_insert((None, Cur::Initial));
        match (op, cur.clone()) {
            (
                Op::Put {
                    value, etag: None, ..
                },
                Cur::Initial,
            ) => {
                *pre = Some(Pre::Absent);
                *cur = Cur::Present(value);
            }
            (
                Op::Put {
                    value, etag: None, ..
                },
                Cur::Gone,
            ) => *cur = Cur::Present(value),
            (
                Op::Put {
                    value,
                    etag: Some(e),
                    ..
                },
                Cur::Initial,
            ) => {
                *pre = Some(Pre::Match(e));
                *cur = Cur::Present(value);
            }
            (Op::Delete { etag: None, .. }, _) => *cur = Cur::Gone,
            (Op::Delete { etag: Some(e), .. }, Cur::Initial) => {
                *pre = Some(Pre::Match(e));
                *cur = Cur::Gone;
            }
            _ => return Err(key),
        }
    }
    let mut out = BTreeMap::new();
    for key in order {
        let (pre, cur) = rows.remove(&key).unwrap();
        let net = match (pre, cur) {
            (Some(Pre::Absent), Cur::Present(v)) => Net::Insert(v),
            (Some(Pre::Match(e)), Cur::Present(v)) => Net::Replace(v, e),
            (None, Cur::Present(v)) => Net::Upsert(v),
            (Some(Pre::Match(e)), Cur::Gone) => Net::Delete(e),
            (Some(Pre::Absent), Cur::Gone) => Net::DeleteAny {
                must_be_absent: true,
            },
            (None, _) | (_, Cur::Initial) => Net::DeleteAny {
                must_be_absent: false,
            },
        };
        out.insert(key, net);
    }
    Ok(out)
}

/// The first HTTP status inside a `$batch` response body.
fn batch_status(body: &str) -> Option<u16> {
    body.lines()
        .filter_map(|l| l.strip_prefix("HTTP/1.1 "))
        .filter_map(|l| l.get(..3)?.parse().ok())
        .find(|s: &u16| *s >= 300)
}

impl AzureTables {
    async fn read_etag(&self, pk: &str, rk: &str) -> Result<Option<Entry>, StoreError> {
        let url = self.entity_url(pk, rk);
        let res = self
            .http
            .send(Service::Table, true, || {
                self.http
                    .request(Method::GET, &url)
                    .header("accept", JSON_META)
            })
            .await
            .map_err(|f| other(f.message))?;
        if res.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !res.status().is_success() {
            return Err(other(format!("get: {}", describe(res).await)));
        }
        let etag = res
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let v: Value = res.json().await.map_err(other)?;
        let etag = etag
            .or_else(|| v["odata.etag"].as_str().map(str::to_string))
            .ok_or_else(|| other("entity without etag"))?;
        Ok(Some(Entry {
            value: from_entity(&v)?,
            etag,
        }))
    }

    /// One try of a folded batch: `Ok(false)` when an unconditional delete raced.
    async fn try_batch(&self, pk: &str, rows: &BTreeMap<String, Net>) -> Result<bool, StoreError> {
        let mut parts: Vec<(String, String, Option<String>, Option<String>)> = vec![];
        let mut has_delete_any = false;
        for (key, net) in rows {
            // Etags this backend never issued cannot match (Azure rejects them as malformed).
            if let Net::Replace(_, e) | Net::Delete(e) = net {
                if !e.starts_with("W/\"") {
                    return Err(conflict(key));
                }
            }
            let rk = encode_key(key);
            let entity = |v: &Json| to_entity(pk, &rk, v).map(|e| Value::Object(e).to_string());
            let table = format!("{}/{}", self.base, self.table);
            let row = self.entity_url(pk, &rk);
            match net {
                Net::Insert(v) => parts.push(("POST".into(), table, None, Some(entity(v)?))),
                Net::Replace(v, e) => {
                    parts.push(("PUT".into(), row, Some(e.clone()), Some(entity(v)?)))
                }
                Net::Upsert(v) => parts.push(("PUT".into(), row, None, Some(entity(v)?))),
                Net::Delete(e) => parts.push(("DELETE".into(), row, Some(e.clone()), None)),
                Net::DeleteAny { must_be_absent } => {
                    if self.read_etag(pk, &rk).await?.is_some() {
                        if *must_be_absent {
                            return Err(conflict(key));
                        }
                        has_delete_any = true;
                        parts.push(("DELETE".into(), row, Some("*".into()), None));
                    }
                }
            }
        }
        if parts.is_empty() {
            return Ok(true);
        }
        let batch = format!("batch_{}", uuid::Uuid::new_v4());
        let change = format!("changeset_{}", uuid::Uuid::new_v4());
        let mut body =
            format!("--{batch}\r\nContent-Type: multipart/mixed; boundary={change}\r\n\r\n");
        for (i, (method, url, if_match, entity)) in parts.iter().enumerate() {
            body.push_str(&format!(
                "--{change}\r\nContent-Type: application/http\r\nContent-Transfer-Encoding: binary\r\n\r\n\
                 {method} {url} HTTP/1.1\r\nContent-ID: {}\r\nAccept: {JSON_META}\r\nDataServiceVersion: 3.0\r\nPrefer: return-no-content\r\n",
                i + 1
            ));
            if let Some(e) = if_match {
                body.push_str(&format!("If-Match: {e}\r\n"));
            }
            match entity {
                Some(json) => body.push_str(&format!(
                    "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{json}\r\n",
                    json.len()
                )),
                None => body.push_str("\r\n"),
            }
        }
        body.push_str(&format!("--{change}--\r\n--{batch}--\r\n"));
        if body.len() > MAX_BATCH_BYTES {
            return Err(other(format!(
                "Batch of {} bytes exceeds Azure Table Storage's 4 MiB limit",
                body.len()
            )));
        }
        let url = format!("{}/$batch", self.base);
        let res = self
            .http
            .send(Service::Table, false, || {
                self.http
                    .request(Method::POST, &url)
                    .header("content-type", format!("multipart/mixed; boundary={batch}"))
                    .header("accept", JSON_META)
                    .header("dataserviceversion", "3.0")
                    .header("maxdataserviceversion", "3.0;NetFx")
                    .body(body.clone())
            })
            .await
            .map_err(|f| other(f.message))?;
        if !res.status().is_success() {
            return Err(other(format!("batch: {}", describe(res).await)));
        }
        let text = res.text().await.map_err(other)?;
        match batch_status(&text) {
            None => Ok(true),
            Some(409 | 412) => Err(conflict(rows.keys().next().map_or("", |k| k))),
            Some(404) if has_delete_any => Ok(false),
            Some(404) => Err(conflict(rows.keys().next().map_or("", |k| k))),
            Some(s) => Err(other(format!(
                "batch failed with {s}: {}",
                text.chars().take(500).collect::<String>()
            ))),
        }
    }
}

#[async_trait]
impl Backend for AzureTables {
    async fn get(&self, partition: &str, key: &str) -> Result<Option<Entry>, StoreError> {
        self.read_etag(&encode_key(partition), &encode_key(key))
            .await
    }

    async fn batch(&self, ops: Vec<Op>) -> Result<(), StoreError> {
        let Some(partition) = single_partition(&ops)? else {
            return Ok(());
        };
        let rows = fold(ops).map_err(|k| conflict(&k))?;
        if rows.len() > MAX_BATCH_OPS {
            return Err(other(format!(
                "Batch of {} rows exceeds Azure Table Storage's limit of {MAX_BATCH_OPS}",
                rows.len()
            )));
        }
        let pk = encode_key(&partition);
        for _ in 0..DELETE_RACE_RETRIES {
            if self.try_batch(&pk, &rows).await? {
                return Ok(());
            }
        }
        Err(other("batch kept racing with concurrent deletes"))
    }

    async fn list(&self, partition: &str, prefix: &str) -> Result<Vec<Row>, StoreError> {
        let pk = encode_key(partition);
        let mut filter = format!("PartitionKey eq '{pk}'");
        if !prefix.is_empty() {
            let lo = encode_key(prefix);
            let mut hi = lo.clone().into_bytes();
            // Encoded keys are ASCII below '{', so this stays printable ASCII.
            *hi.last_mut().unwrap() += 1;
            let hi = String::from_utf8(hi).map_err(other)?;
            filter.push_str(&format!(" and RowKey ge '{lo}' and RowKey lt '{hi}'"));
        }
        let url = format!("{}/{}()", self.base, self.table);
        let mut rows = vec![];
        let mut next: Option<(String, String)> = None;
        loop {
            let mut query = vec![("$filter", filter.clone())];
            if let Some((p, r)) = &next {
                query.push(("NextPartitionKey", p.clone()));
                query.push(("NextRowKey", r.clone()));
            }
            let res = self
                .http
                .send(Service::Table, true, || {
                    self.http
                        .request(Method::GET, &url)
                        .query(&query)
                        .header("accept", JSON_META)
                })
                .await
                .map_err(|f| other(f.message))?;
            if !res.status().is_success() {
                return Err(other(format!("list: {}", describe(res).await)));
            }
            let h = |n: &str| {
                res.headers()
                    .get(n)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
            };
            next = h("x-ms-continuation-nextpartitionkey")
                .map(|p| (p, h("x-ms-continuation-nextrowkey").unwrap_or_default()));
            let v: Value = res.json().await.map_err(other)?;
            for e in v["value"].as_array().into_iter().flatten() {
                let rk = e["RowKey"]
                    .as_str()
                    .ok_or_else(|| other("row without RowKey"))?;
                rows.push(Row {
                    key: decode_key(rk)?,
                    value: from_entity(e)?,
                    etag: e["odata.etag"]
                        .as_str()
                        .ok_or_else(|| other("row without etag"))?
                        .to_string(),
                });
            }
            if next.is_none() {
                break;
            }
        }
        rows.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_large_values_across_properties() {
        let big = json!({ "s": "é".repeat(70_000) });
        let e = to_entity("p", "k", &big).unwrap();
        assert_eq!(e["n"], json!(3));
        assert_eq!(from_entity(&Value::Object(e)).unwrap(), big);
        let huge = json!("x".repeat(PART_UNITS * MAX_PARTS + 1));
        assert!(to_entity("p", "k", &huge).is_err());
    }

    #[test]
    fn folds_ops_on_the_same_row() {
        let put = |k: &str, e: Option<&str>| Op::put("p", k, json!(1), e.map(String::from));
        let del = |k: &str, e: Option<&str>| Op::delete("p", k, e.map(String::from));
        let rows = fold(vec![put("a", None), del("b", None), put("b", Some("x"))]);
        assert_eq!(rows, Err("b".to_string()));
        let rows = fold(vec![del("a", None), put("a", None), put("b", Some("e"))]).unwrap();
        assert_eq!(rows["a"], Net::Upsert(json!(1)));
        assert_eq!(rows["b"], Net::Replace(json!(1), "e".into()));
        let rows = fold(vec![put("a", None), del("a", None)]).unwrap();
        assert_eq!(
            rows["a"],
            Net::DeleteAny {
                must_be_absent: true
            }
        );
    }
}
