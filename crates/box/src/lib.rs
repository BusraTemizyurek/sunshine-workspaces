//! The `BoxRuntime` interface and an in-memory fake. No I/O.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq)]
pub struct BoxSpec {
    pub namespace: String,
    pub key: String,
    pub image: String,
    /// Environment variables set in the box's main process.
    pub env: BTreeMap<String, String>,
}

/// Opaque, runtime-specific handle (e.g. a container id).
pub type BoxRef = String;

/// A managed live box or hibernated snapshot. Inventory must include both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedBox {
    pub reference: BoxRef,
    pub namespace: String,
    pub key: String,
}

/// What a runtime keeps across hibernate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Snapshot {
    /// Can't hibernate.
    None,
    /// Keeps the filesystem; processes restart on resume.
    Disk,
    /// Also keeps running processes.
    Memory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxCapabilities {
    pub snapshot: Snapshot,
}

/// Errors are plain messages; core wraps them in its own typed errors.
pub type BoxError = String;

#[async_trait]
pub trait BoxRuntime: Send + Sync {
    fn capabilities(&self) -> BoxCapabilities;
    /// Complete inventory in this service's ownership scope and namespace.
    /// `None` means unsupported, not an empty inventory.
    async fn list(&self, _namespace: &str) -> Result<Option<Vec<ManagedBox>>, BoxError> {
        Ok(None)
    }
    /// Checks either a live or hibernated ref. Only an authoritative absence
    /// returns `Some(false)`; unsupported checks return `None`, failures return Err.
    async fn exists(&self, _r: &str) -> Result<Option<bool>, BoxError> {
        Ok(None)
    }
    async fn create(&self, spec: BoxSpec) -> Result<BoxRef, BoxError>;
    /// Idempotent: destroying an unknown or already-destroyed ref succeeds.
    /// Also removes any snapshots the box left behind.
    async fn destroy(&self, r: &str) -> Result<(), BoxError>;
    /// Stops the box, keeping what `capabilities().snapshot` says. Returns the
    /// hibernated box's ref (may equal `r`). Not called when snapshot is `None`.
    async fn hibernate(&self, r: &str) -> Result<BoxRef, BoxError>;
    /// Starts a box from a hibernated ref and returns the running ref.
    async fn resume(&self, r: &str) -> Result<BoxRef, BoxError>;
}

/// Settings for one kind of box, as written in config: a `type`, an `image`
/// and runtime-specific fields (kept as JSON, in config order).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoxSettings {
    #[serde(rename = "type")]
    pub kind: String,
    pub image: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl BoxSettings {
    pub fn new(kind: &str, image: &str) -> Self {
        BoxSettings {
            kind: kind.into(),
            image: image.into(),
            extra: Default::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct FakeBox {
    pub spec: BoxSpec,
    pub files: HashMap<String, String>,
}

/// In-memory runtime for tests and dev. Each box has a file map, snapshotted on hibernate.
#[derive(Default)]
pub struct FakeRuntime {
    state: Mutex<FakeState>,
}

#[derive(Default)]
struct FakeState {
    boxes: HashMap<BoxRef, FakeBox>,
    snapshots: HashMap<BoxRef, FakeBox>,
    seq: u64,
}

pub fn fake_runtime() -> FakeRuntime {
    FakeRuntime::default()
}

impl FakeRuntime {
    pub fn boxes(&self) -> HashMap<BoxRef, FakeBox> {
        self.state.lock().unwrap().boxes.clone()
    }
    pub fn snapshots(&self) -> HashMap<BoxRef, FakeBox> {
        self.state.lock().unwrap().snapshots.clone()
    }
    /// Test-only: reads a running box's file. Errors for an unknown ref.
    pub fn file(&self, r: &str, path: &str) -> Result<Option<String>, BoxError> {
        let s = self.state.lock().unwrap();
        let b = s.boxes.get(r).ok_or_else(|| format!("no box: {r}"))?;
        Ok(b.files.get(path).cloned())
    }
    /// Test-only: writes a running box's file. Errors for an unknown ref.
    pub fn set_file(&self, r: &str, path: &str, data: &str) -> Result<(), BoxError> {
        let mut s = self.state.lock().unwrap();
        let b = s.boxes.get_mut(r).ok_or_else(|| format!("no box: {r}"))?;
        b.files.insert(path.into(), data.into());
        Ok(())
    }
}

#[async_trait]
impl BoxRuntime for FakeRuntime {
    fn capabilities(&self) -> BoxCapabilities {
        BoxCapabilities {
            snapshot: Snapshot::Disk,
        }
    }
    async fn list(&self, namespace: &str) -> Result<Option<Vec<ManagedBox>>, BoxError> {
        let s = self.state.lock().unwrap();
        Ok(Some(
            s.boxes
                .iter()
                .chain(s.snapshots.iter())
                .filter(|(_, b)| b.spec.namespace == namespace)
                .map(|(r, b)| ManagedBox {
                    reference: r.clone(),
                    namespace: b.spec.namespace.clone(),
                    key: b.spec.key.clone(),
                })
                .collect(),
        ))
    }
    async fn exists(&self, r: &str) -> Result<Option<bool>, BoxError> {
        let s = self.state.lock().unwrap();
        Ok(Some(s.boxes.contains_key(r) || s.snapshots.contains_key(r)))
    }
    async fn create(&self, spec: BoxSpec) -> Result<BoxRef, BoxError> {
        let mut s = self.state.lock().unwrap();
        s.seq += 1;
        let r = format!("fake-{}", s.seq);
        s.boxes.insert(
            r.clone(),
            FakeBox {
                spec,
                files: HashMap::new(),
            },
        );
        Ok(r)
    }
    async fn destroy(&self, r: &str) -> Result<(), BoxError> {
        let mut s = self.state.lock().unwrap();
        s.boxes.remove(r);
        s.snapshots.remove(r);
        Ok(())
    }
    async fn hibernate(&self, r: &str) -> Result<BoxRef, BoxError> {
        let mut s = self.state.lock().unwrap();
        let b = s.boxes.remove(r).ok_or_else(|| format!("no box: {r}"))?;
        s.seq += 1;
        let snap = format!("fake-snap-{}", s.seq);
        s.snapshots.insert(snap.clone(), b);
        Ok(snap)
    }
    async fn resume(&self, r: &str) -> Result<BoxRef, BoxError> {
        let mut s = self.state.lock().unwrap();
        let b = s
            .snapshots
            .remove(r)
            .ok_or_else(|| format!("no snapshot: {r}"))?;
        s.seq += 1;
        let next = format!("fake-{}", s.seq);
        s.boxes.insert(next.clone(), b);
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> BoxSpec {
        BoxSpec {
            namespace: "ns".into(),
            key: "k".into(),
            image: "alpine:3".into(),
            env: Default::default(),
        }
    }

    #[tokio::test]
    async fn keeps_files_per_box_and_drops_them_on_destroy() {
        let rt = fake_runtime();
        let r = rt.create(spec()).await.unwrap();
        let other = rt.create(spec()).await.unwrap();
        rt.set_file(&r, "/a", "data").unwrap();
        assert_eq!(rt.file(&r, "/a").unwrap().as_deref(), Some("data"));
        assert_eq!(rt.file(&other, "/a").unwrap(), None);
        rt.destroy(&r).await.unwrap();
        assert!(rt.file(&r, "/a").is_err());
    }

    #[tokio::test]
    async fn destroy_is_idempotent() {
        let rt = fake_runtime();
        let r = rt.create(spec()).await.unwrap();
        rt.destroy(&r).await.unwrap();
        rt.destroy(&r).await.unwrap();
        rt.destroy("never-existed").await.unwrap();
        assert!(rt.boxes().is_empty());
    }

    #[tokio::test]
    async fn keeps_files_across_a_cycle_and_destroys_snapshots() {
        let rt = fake_runtime();
        let r = rt.create(spec()).await.unwrap();
        rt.set_file(&r, "/f", "kept").unwrap();
        let snap = rt.hibernate(&r).await.unwrap();
        assert!(!rt.boxes().contains_key(&r));
        let next = rt.resume(&snap).await.unwrap();
        assert_eq!(rt.file(&next, "/f").unwrap().as_deref(), Some("kept"));
        let again = rt.hibernate(&next).await.unwrap();
        rt.destroy(&again).await.unwrap();
        assert_eq!(rt.snapshots().len() + rt.boxes().len(), 0);
    }
}
