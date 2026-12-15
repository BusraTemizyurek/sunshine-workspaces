//! Azure storage for Workspaces: `Backend` on Table Storage and
//! `TranscriptStore` on append blobs. Configuration is passed in; this crate
//! reads no environment.

mod blob;
mod http;
mod table;

use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use ws_store::StoreError;

pub use blob::AzureTranscripts;
pub use http::Auth;
pub use table::AzureTables;

const DEV_ACCOUNT: &str = "devstoreaccount1";
const DEV_KEY: &str =
    "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";

/// Where and how to reach the storage account.
#[derive(Debug, Clone)]
pub struct AzureConfig {
    pub blob_url: String,
    pub table_url: String,
    pub auth: Auth,
    pub table: String,
    pub container: String,
}

impl AzureConfig {
    /// Token auth against `account_url` (the blob endpoint); the table
    /// endpoint is derived from it unless given.
    pub fn from_account_url(
        account_url: &str,
        table_url: Option<String>,
        auth: Auth,
        table: &str,
        container: &str,
    ) -> Result<Self, String> {
        let blob_url = account_url.trim_end_matches('/').to_string();
        let table_url = match table_url {
            Some(t) => t.trim_end_matches('/').to_string(),
            None if blob_url.contains(".blob.") => blob_url.replacen(".blob.", ".table.", 1),
            None => return Err(format!("cannot derive the table endpoint from {blob_url}")),
        };
        Ok(AzureConfig {
            blob_url,
            table_url,
            auth,
            table: table.to_string(),
            container: container.to_string(),
        })
    }

    /// Parses an Azure Storage connection string (shared key or
    /// `UseDevelopmentStorage=true` for Azurite).
    pub fn from_connection_string(cs: &str, table: &str, container: &str) -> Result<Self, String> {
        let mut parts = std::collections::HashMap::new();
        for kv in cs.split(';').filter(|s| !s.trim().is_empty()) {
            let (k, v) = kv
                .split_once('=')
                .ok_or_else(|| format!("bad connection string part {kv:?}"))?;
            parts.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
        let get = |k: &str| parts.get(k).cloned();
        let dev = get("usedevelopmentstorage").is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let account = get("accountname").or(dev.then(|| DEV_ACCOUNT.to_string()));
        let account = account.ok_or("connection string has no AccountName")?;
        let key = get("accountkey").or(dev.then(|| DEV_KEY.to_string()));
        let key = key.ok_or("connection string has no AccountKey")?;
        let key = B64
            .decode(key)
            .map_err(|e| format!("bad AccountKey: {e}"))?;
        let proto = get("defaultendpointsprotocol").unwrap_or_else(|| "https".into());
        let suffix = get("endpointsuffix").unwrap_or_else(|| "core.windows.net".into());
        let endpoint = |name: &str, port: u16| {
            get(&format!("{name}endpoint")).unwrap_or_else(|| {
                if dev {
                    format!("http://127.0.0.1:{port}/{account}")
                } else {
                    format!("{proto}://{account}.{name}.{suffix}")
                }
            })
        };
        Ok(AzureConfig {
            blob_url: endpoint("blob", 10000).trim_end_matches('/').to_string(),
            table_url: endpoint("table", 10002).trim_end_matches('/').to_string(),
            auth: Auth::SharedKey { account, key },
            table: table.to_string(),
            container: container.to_string(),
        })
    }
}

/// Opens both stores, creating the table and container if needed.
pub async fn open(cfg: &AzureConfig) -> Result<(AzureTables, AzureTranscripts), StoreError> {
    let http = Arc::new(http::Http::new(cfg.auth.clone()));
    let tables = AzureTables::new(http.clone(), &cfg.table_url, &cfg.table);
    let transcripts = AzureTranscripts::new(http, &cfg.blob_url, &cfg.container);
    tables.ensure_table().await?;
    transcripts.ensure_container().await?;
    Ok((tables, transcripts))
}

pub(crate) fn other(e: impl ToString) -> StoreError {
    StoreError::Other(e.to_string())
}

fn safe(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'@')
}

/// Escapes a key for Table keys and blob names: bytes outside
/// `[A-Za-z0-9-_.:@]` become `!XX`. A prefix of a key encodes to a prefix of
/// its encoding, so prefix ranges keep working.
pub(crate) fn encode_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if safe(b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("!{b:02X}"));
        }
    }
    out
}

pub(crate) fn decode_key(s: &str) -> Result<String, StoreError> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'!' {
            let hex = s
                .get(i + 1..i + 3)
                .ok_or_else(|| other(format!("bad key {s:?}")))?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| other(format!("bad key {s:?}")))?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip() {
        for k in [
            "",
            "a",
            "ns/ws~1",
            "it's #1? \\x/y",
            "ünï",
            "!21",
            "a.b:c-d_e@f",
        ] {
            let e = encode_key(k);
            assert!(e.bytes().all(|b| safe(b) || b == b'!'), "{e}");
            assert_eq!(decode_key(&e).unwrap(), k);
        }
        assert!(encode_key("ab/c").starts_with(&encode_key("ab/")));
    }

    #[test]
    fn parses_connection_strings() {
        let c =
            AzureConfig::from_connection_string("UseDevelopmentStorage=true", "t", "c").unwrap();
        assert_eq!(c.blob_url, "http://127.0.0.1:10000/devstoreaccount1");
        assert_eq!(c.table_url, "http://127.0.0.1:10002/devstoreaccount1");
        let c = AzureConfig::from_connection_string(
            "DefaultEndpointsProtocol=https;AccountName=acct;AccountKey=a2V5;EndpointSuffix=core.windows.net",
            "t",
            "c",
        )
        .unwrap();
        assert_eq!(c.blob_url, "https://acct.blob.core.windows.net");
        assert_eq!(c.table_url, "https://acct.table.core.windows.net");
        assert!(AzureConfig::from_connection_string("AccountName=x", "t", "c").is_err());
        let c = AzureConfig::from_account_url(
            "https://acct.blob.core.windows.net/",
            None,
            Auth::SharedKey {
                account: "a".into(),
                key: vec![],
            },
            "t",
            "c",
        )
        .unwrap();
        assert_eq!(c.table_url, "https://acct.table.core.windows.net");
    }
}

/// Contract suites against a real account, when
/// `WORKSPACES_TEST_AZURE_CONNECTION_STRING` is set (e.g. Azurite).
#[cfg(test)]
mod azurite {
    use super::*;

    async fn fresh() -> Option<(AzureTables, AzureTranscripts)> {
        let cs = std::env::var("WORKSPACES_TEST_AZURE_CONNECTION_STRING").ok()?;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let cfg =
            AzureConfig::from_connection_string(&cs, &format!("t{id}"), &format!("c{id}")).unwrap();
        Some(open(&cfg).await.unwrap())
    }

    mod tables {
        use super::*;
        ws_store::store_contract_tests!(match fresh().await {
            Some(s) => s.0,
            None => return,
        });
    }

    mod transcripts {
        use super::*;
        ws_store::transcript_contract_tests!(match fresh().await {
            Some(s) => s.1,
            None => return,
        });
    }

    #[tokio::test]
    async fn stores_large_values_and_awkward_keys() {
        use ws_store::{Backend, Op};
        let Some((t, _)) = fresh().await else { return };
        let big = serde_json::json!("x".repeat(200_000));
        let key = "it's #1? \\a/b~";
        t.batch(vec![Op::put("ns/p", key, big.clone(), None)])
            .await
            .unwrap();
        assert_eq!(t.get("ns/p", key).await.unwrap().unwrap().value, big);
        let rows = t.list("ns/p", "it's").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, key);
    }

    #[tokio::test]
    async fn two_instances_append_to_one_log() {
        use ws_store::TranscriptStore;
        let Ok(cs) = std::env::var("WORKSPACES_TEST_AZURE_CONNECTION_STRING") else {
            return;
        };
        let id = uuid::Uuid::new_v4().simple().to_string();
        let cfg =
            AzureConfig::from_connection_string(&cs, &format!("t{id}"), &format!("c{id}")).unwrap();
        let (_, a) = open(&cfg).await.unwrap();
        let (_, b) = open(&cfg).await.unwrap();
        a.append("n", "w", &["1".into()]).await.unwrap();
        b.append("n", "w", &["2".into()]).await.unwrap();
        assert_eq!(a.append("n", "w", &["3".into()]).await.unwrap(), 3);
        let page = b.read("n", "w", 0, 1000).await.unwrap();
        assert_eq!(page.lines, ["1", "2", "3"]);
        b.delete("n", "w").await.unwrap();
        assert_eq!(a.count("n", "w").await.unwrap(), 0);
        assert_eq!(a.append("n", "w", &["4".into()]).await.unwrap(), 1);
    }
}
