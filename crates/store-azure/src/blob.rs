//! `TranscriptStore` on Azure Blob Storage: one append blob per session
//! (`<ns>/<key>/<segment>.jsonl`, escaped names), rolled to a new segment
//! before Azure's 50,000-block limit. Each `append` is one Append Block
//! conditioned on the current length (`x-ms-blob-condition-appendpos`), so
//! concurrent appends never interleave and a retried append is never stored
//! twice. Line offsets are indexed in memory and caught up from the blob.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use reqwest::{Method, Response};
use ws_store::{check_lines, fill_page, StoreError, TranscriptPage, TranscriptStore};

use crate::http::{describe, Http, Service};
use crate::{encode_key, other};

/// Roll to a new segment well before Azure's 50,000 committed blocks.
const ROLL_BLOCKS: u64 = 40_000;
/// Azure's Append Block size limit.
const MAX_APPEND: usize = 4 * 1024 * 1024;
const MAX_TRIES: usize = 20;

pub struct AzureTranscripts {
    http: Arc<Http>,
    base: String,
    container: String,
    logs: Mutex<HashMap<(String, String), SharedLog>>,
}

type SharedLog = Arc<tokio::sync::Mutex<Log>>;

#[derive(Default)]
struct Log {
    segments: Vec<Segment>,
}

struct Segment {
    /// Byte offset of each line.
    starts: Vec<u64>,
    end: u64,
    blocks: u64,
    /// Detects a blob deleted and recreated behind this index.
    created: String,
}

impl Log {
    fn total(&self) -> u64 {
        self.segments.iter().map(|s| s.starts.len() as u64).sum()
    }
}

fn header(res: &Response, name: &str) -> Option<String> {
    res.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// Indexes the complete lines of `bytes`, which start at byte `at`.
fn index_lines(seg: &mut Segment, bytes: &[u8], at: u64) {
    let mut line_start = at;
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'\n' {
            seg.starts.push(line_start);
            line_start = at + i as u64 + 1;
        }
    }
    seg.end = line_start;
}

enum Fetched {
    Missing,
    /// The blob is shorter than requested or was replaced.
    Stale,
    Bytes {
        body: Vec<u8>,
        created: String,
        blocks: u64,
    },
}

impl AzureTranscripts {
    pub(crate) fn new(http: Arc<Http>, base: &str, container: &str) -> Self {
        AzureTranscripts {
            http,
            base: base.trim_end_matches('/').to_string(),
            container: container.to_string(),
            logs: Mutex::new(HashMap::new()),
        }
    }

    /// Creates the container if it does not exist.
    pub async fn ensure_container(&self) -> Result<(), StoreError> {
        let url = format!("{}/{}?restype=container", self.base, self.container);
        let res = self
            .http
            .send(Service::Blob, true, || {
                self.http
                    .request(Method::PUT, &url)
                    .header("content-length", "0")
            })
            .await
            .map_err(|f| other(f.message))?;
        match res.status().as_u16() {
            200..=299 | 409 => Ok(()),
            _ => Err(other(format!("create container: {}", describe(res).await))),
        }
    }

    fn prefix(namespace: &str, key: &str) -> String {
        format!("{}/{}/", encode_key(namespace), encode_key(key))
    }

    fn blob_url(&self, namespace: &str, key: &str, segment: usize) -> String {
        format!(
            "{}/{}/{}{segment:06}.jsonl",
            self.base,
            self.container,
            Self::prefix(namespace, key)
        )
    }

    fn log(&self, namespace: &str, key: &str) -> Arc<tokio::sync::Mutex<Log>> {
        self.logs
            .lock()
            .unwrap()
            .entry((namespace.to_string(), key.to_string()))
            .or_default()
            .clone()
    }

    /// Bytes of a segment from `from` (to `to`, inclusive, when given).
    async fn fetch(&self, url: &str, from: u64, to: Option<u64>) -> Result<Fetched, StoreError> {
        let range = match to {
            Some(to) => format!("bytes={from}-{to}"),
            None => format!("bytes={from}-"),
        };
        let res = self
            .http
            .send(Service::Blob, true, || {
                let r = self.http.request(Method::GET, url);
                if from == 0 && to.is_none() {
                    r
                } else {
                    r.header("x-ms-range", range.clone())
                }
            })
            .await
            .map_err(|f| other(f.message))?;
        match res.status().as_u16() {
            404 => Ok(Fetched::Missing),
            416 => Ok(Fetched::Stale),
            200 | 206 => {
                let created = header(&res, "x-ms-creation-time").unwrap_or_default();
                let blocks = header(&res, "x-ms-blob-committed-block-count")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let body = res.bytes().await.map_err(other)?.to_vec();
                Ok(Fetched::Bytes {
                    body,
                    created,
                    blocks,
                })
            }
            _ => Err(other(format!("read transcript: {}", describe(res).await))),
        }
    }

    /// Catches the index up with the blobs.
    async fn sync(&self, ns: &str, key: &str, log: &mut Log) -> Result<(), StoreError> {
        let mut resets = 0;
        loop {
            let i = log.segments.len();
            let fetched = match log.segments.last() {
                // Reads from the last indexed byte, a line break, to check the blob is the same.
                Some(seg) if seg.end > 0 => {
                    self.fetch(&self.blob_url(ns, key, i - 1), seg.end - 1, None)
                        .await?
                }
                Some(_) => self.fetch(&self.blob_url(ns, key, i - 1), 0, None).await?,
                None => self.fetch(&self.blob_url(ns, key, 0), 0, None).await?,
            };
            let stale = match (fetched, log.segments.last_mut()) {
                (Fetched::Missing, None) => return Ok(()),
                (
                    Fetched::Bytes {
                        body,
                        created,
                        blocks,
                    },
                    None,
                ) => {
                    let mut seg = Segment {
                        starts: vec![],
                        end: 0,
                        blocks,
                        created,
                    };
                    index_lines(&mut seg, &body, 0);
                    log.segments.push(seg);
                    false
                }
                (
                    Fetched::Bytes {
                        body,
                        created,
                        blocks,
                    },
                    Some(seg),
                ) => {
                    if created != seg.created || (seg.end > 0 && body.first() != Some(&b'\n')) {
                        true
                    } else {
                        let skip = usize::from(seg.end > 0);
                        let end = seg.end;
                        index_lines(seg, &body[skip..], end);
                        seg.blocks = blocks;
                        false
                    }
                }
                (_, Some(_)) => true,
                (Fetched::Stale, None) => true,
            };
            if stale {
                resets += 1;
                if resets > 3 {
                    return Err(other("transcript changed while reading it"));
                }
                log.segments.clear();
                continue;
            }
            let last = log.segments.last().unwrap();
            if last.blocks < ROLL_BLOCKS {
                return Ok(());
            }
            let next = log.segments.len();
            match self.fetch(&self.blob_url(ns, key, next), 0, None).await? {
                Fetched::Bytes {
                    body,
                    created,
                    blocks,
                } => {
                    let mut seg = Segment {
                        starts: vec![],
                        end: 0,
                        blocks,
                        created,
                    };
                    index_lines(&mut seg, &body, 0);
                    log.segments.push(seg);
                    // Continues the loop to check the segment after it.
                }
                _ => return Ok(()),
            }
        }
    }

    async fn create_segment(&self, ns: &str, key: &str, segment: usize) -> Result<(), StoreError> {
        let url = self.blob_url(ns, key, segment);
        let res = self
            .http
            .send(Service::Blob, true, || {
                self.http
                    .request(Method::PUT, &url)
                    .header("x-ms-blob-type", "AppendBlob")
                    .header("if-none-match", "*")
                    .header("content-length", "0")
            })
            .await
            .map_err(|f| other(f.message))?;
        match res.status().as_u16() {
            200..=299 | 409 | 412 => Ok(()),
            _ => Err(other(format!("create transcript: {}", describe(res).await))),
        }
    }

    /// Whether `buf` is stored at `pos` (an append whose response was lost).
    async fn stored_at(
        &self,
        url: &str,
        pos: u64,
        buf: &[u8],
        created: &str,
    ) -> Result<bool, StoreError> {
        Ok(
            match self
                .fetch(url, pos, Some(pos + buf.len() as u64 - 1))
                .await?
            {
                Fetched::Bytes {
                    body, created: c, ..
                } => body == buf && c == created,
                _ => false,
            },
        )
    }
}

#[async_trait]
impl TranscriptStore for AzureTranscripts {
    async fn append(
        &self,
        namespace: &str,
        key: &str,
        lines: &[String],
    ) -> Result<u64, StoreError> {
        check_lines(lines)?;
        let log = self.log(namespace, key);
        let mut log = log.lock().await;
        self.sync(namespace, key, &mut log).await?;
        if lines.is_empty() {
            return Ok(log.total());
        }
        let mut buf = Vec::new();
        for l in lines {
            buf.extend_from_slice(l.as_bytes());
            buf.push(b'\n');
        }
        if buf.len() > MAX_APPEND {
            return Err(other(format!(
                "Transcript append of {} bytes exceeds Azure's 4 MiB block limit",
                buf.len()
            )));
        }
        // Attempts that may have been stored without us seeing the response;
        // one can still land late, so each is checked until the blob moves past it.
        let mut maybe: Vec<(usize, u64, String)> = vec![];
        for _ in 0..MAX_TRIES {
            let mut unsettled = vec![];
            for (seg, pos, created) in std::mem::take(&mut maybe) {
                let moved_past = log
                    .segments
                    .get(seg)
                    .is_some_and(|s| s.created == created && s.end > pos)
                    || log.segments.len() > seg + 1;
                if !moved_past {
                    unsettled.push((seg, pos, created));
                } else if self
                    .stored_at(&self.blob_url(namespace, key, seg), pos, &buf, &created)
                    .await?
                {
                    self.sync(namespace, key, &mut log).await?;
                    return Ok(log.total());
                }
            }
            maybe = unsettled;
            let needs_segment = match log.segments.last() {
                None => Some(0),
                Some(s) if s.blocks >= ROLL_BLOCKS => Some(log.segments.len()),
                Some(_) => None,
            };
            if let Some(n) = needs_segment {
                self.create_segment(namespace, key, n).await?;
                self.sync(namespace, key, &mut log).await?;
                continue;
            }
            let i = log.segments.len() - 1;
            let (pos, created) = {
                let s = &log.segments[i];
                (s.end, s.created.clone())
            };
            let url = format!("{}?comp=appendblock", self.blob_url(namespace, key, i));
            let res = self
                .http
                .send(Service::Blob, false, || {
                    self.http
                        .request(Method::PUT, &url)
                        .header("x-ms-blob-condition-appendpos", pos.to_string())
                        .header("content-length", buf.len().to_string())
                        .body(buf.clone())
                })
                .await;
            let res = match res {
                Ok(r) => r,
                Err(f) if f.maybe_applied => {
                    maybe.push((i, pos, created));
                    self.sync(namespace, key, &mut log).await?;
                    continue;
                }
                Err(f) => return Err(other(f.message)),
            };
            match res.status().as_u16() {
                201 => {
                    let blocks = header(&res, "x-ms-blob-committed-block-count")
                        .and_then(|v| v.parse().ok());
                    let seg = &mut log.segments[i];
                    index_lines(seg, &buf, pos);
                    if let Some(b) = blocks {
                        seg.blocks = b;
                    }
                    return Ok(log.total());
                }
                // Another append got there first, or the segment is full.
                409 | 412 => {
                    if res.status().as_u16() == 409 {
                        log.segments[i].blocks = ROLL_BLOCKS;
                    }
                    self.sync(namespace, key, &mut log).await?;
                }
                404 => {
                    log.segments.clear();
                    self.sync(namespace, key, &mut log).await?;
                }
                500..=599 => {
                    maybe.push((i, pos, created));
                    self.sync(namespace, key, &mut log).await?;
                }
                _ => return Err(other(format!("append transcript: {}", describe(res).await))),
            }
        }
        Err(other("transcript append kept conflicting"))
    }

    async fn read(
        &self,
        namespace: &str,
        key: &str,
        offset: u64,
        max_units: u64,
    ) -> Result<TranscriptPage, StoreError> {
        let log = self.log(namespace, key);
        let mut log = log.lock().await;
        self.sync(namespace, key, &mut log).await?;
        let total = log.total();
        let mut first = offset;
        let found = log.segments.iter().enumerate().find_map(|(i, s)| {
            let n = s.starts.len() as u64;
            if first < n {
                Some(i)
            } else {
                first -= n;
                None
            }
        });
        let Some(i) = found else {
            return Ok(fill_page([], offset, total, max_units));
        };
        let seg = &log.segments[i];
        let j = first as usize;
        let line_end = |m: usize| seg.starts.get(m + 1).copied().unwrap_or(seg.end);
        // A UTF-16 unit takes at most 3 UTF-8 bytes, so the page fits in this.
        let limit = seg.starts[j] + max_units.saturating_mul(3).max(1);
        let mut m = j;
        while m + 1 < seg.starts.len() && line_end(m + 1) <= limit {
            m += 1;
        }
        let (from, to) = (seg.starts[j], line_end(m));
        let url = self.blob_url(namespace, key, i);
        let created = seg.created.clone();
        let body = match self.fetch(&url, from, Some(to - 1)).await? {
            Fetched::Bytes {
                body, created: c, ..
            } if c == created && body.len() as u64 == to - from => body,
            _ => return Err(other("transcript changed while reading it")),
        };
        let text = String::from_utf8(body).map_err(other)?;
        let lines = text.split_terminator('\n').map(str::to_string);
        Ok(fill_page(lines, offset, total, max_units))
    }

    async fn count(&self, namespace: &str, key: &str) -> Result<u64, StoreError> {
        let log = self.log(namespace, key);
        let mut log = log.lock().await;
        self.sync(namespace, key, &mut log).await?;
        Ok(log.total())
    }

    async fn delete(&self, namespace: &str, key: &str) -> Result<(), StoreError> {
        let log = self.log(namespace, key);
        let mut log = log.lock().await;
        let prefix = Self::prefix(namespace, key);
        let list = format!("{}/{}", self.base, self.container);
        let mut marker = String::new();
        loop {
            let res = self
                .http
                .send(Service::Blob, true, || {
                    let mut q = vec![
                        ("restype", "container".to_string()),
                        ("comp", "list".to_string()),
                        ("prefix", prefix.clone()),
                    ];
                    if !marker.is_empty() {
                        q.push(("marker", marker.clone()));
                    }
                    self.http.request(Method::GET, &list).query(&q)
                })
                .await
                .map_err(|f| other(f.message))?;
            if !res.status().is_success() {
                return Err(other(format!("list transcripts: {}", describe(res).await)));
            }
            let xml = res.text().await.map_err(other)?;
            for name in tags(&xml, "Name") {
                let url = format!("{}/{}/{name}", self.base, self.container);
                let res = self
                    .http
                    .send(Service::Blob, true, || {
                        self.http.request(Method::DELETE, &url)
                    })
                    .await
                    .map_err(|f| other(f.message))?;
                if !res.status().is_success() && res.status().as_u16() != 404 {
                    return Err(other(format!("delete transcript: {}", describe(res).await)));
                }
            }
            marker = tags(&xml, "NextMarker")
                .into_iter()
                .next()
                .unwrap_or_default();
            if marker.is_empty() {
                break;
            }
        }
        log.segments.clear();
        Ok(())
    }
}

/// Text of each `<tag>…</tag>` (blob names here are escaped, so no XML entities).
fn tags(xml: &str, tag: &str) -> Vec<String> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = vec![];
    let mut rest = xml;
    while let Some(a) = rest.find(&open) {
        rest = &rest[a + open.len()..];
        let Some(b) = rest.find(&close) else { break };
        out.push(rest[..b].to_string());
        rest = &rest[b + close.len()..];
    }
    out
}
