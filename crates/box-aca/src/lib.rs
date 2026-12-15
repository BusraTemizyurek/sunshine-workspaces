//! `BoxRuntime` on Azure Container Apps sandboxes, through the data-plane REST API.

mod rest;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use ws_box::{BoxCapabilities, BoxError, BoxRef, BoxRuntime, BoxSpec, Snapshot};

pub use rest::{endpoint_for_region, RestClient, API_VERSION, DATA_PLANE_SCOPE};
pub use ws_azure::{credential_for, RetryPolicy, TokenCredential};

/// Config settings for an Azure Container Apps sandbox box.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct AcaBoxSettings {
    #[serde(rename = "type")]
    pub kind: String,
    /// Disk image id in the sandbox group, or the `registry/repo@sha256:…` it was imported from.
    pub image: String,
    pub subscription: String,
    pub resource_group: String,
    /// Azure region of the sandbox group, e.g. "westus2".
    pub region: String,
    /// The one sandbox group this namespace's boxes run in (1:1; created outside the service).
    pub sandbox_group: String,
    #[serde(default = "default_cpu")]
    pub cpu: String,
    #[serde(default = "default_memory")]
    pub memory: String,
    /// The service's own managed identity client id, for calling the data plane; without it a
    /// default credential chain is used (e.g. `az login`). Not given to boxes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// Client id of a user-assigned managed identity attached to the sandbox group, given to
    /// boxes as `AZURE_CLIENT_ID` so `az login --identity` and Azure SDKs pick it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_identity_client_id: Option<String>,
    /// The box's main process, run after its env file is sourced. Defaults to the default image's CMD.
    #[serde(default = "default_command")]
    pub command: Vec<String>,
    /// Backstop: the platform deletes a sandbox this long after create, in seconds (default 30 days).
    #[serde(default = "default_auto_delete")]
    pub auto_delete_seconds: u64,
}

fn default_cpu() -> String {
    "1".into()
}
fn default_memory() -> String {
    "2Gi".into()
}
pub fn default_command() -> Vec<String> {
    vec!["/opt/workspaces/agent-host".into()]
}
fn default_auto_delete() -> u64 {
    30 * 24 * 3600
}

const SIZES: [(&str, &str); 3] = [("0.5", "1Gi"), ("1", "2Gi"), ("2", "4Gi")];

impl AcaBoxSettings {
    /// Validates settings as written in config, filling defaults.
    pub fn parse(v: &Value) -> Result<Self, String> {
        if let Some(n) = v.get("autoDeleteSeconds") {
            let ok = n.as_f64().is_some_and(|f| f > 0.0 && f.fract() == 0.0);
            if !ok {
                return Err("autoDeleteSeconds: must be a positive integer".into());
            }
        }
        let s: AcaBoxSettings = serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
        if s.kind != "aca-sandbox" {
            return Err("type: must be \"aca-sandbox\"".into());
        }
        for (name, val) in [
            ("image", &s.image),
            ("subscription", &s.subscription),
            ("resourceGroup", &s.resource_group),
            ("sandboxGroup", &s.sandbox_group),
        ] {
            if val.is_empty() {
                return Err(format!("{name}: must not be empty"));
            }
        }
        if s.region.is_empty()
            || !s
                .region
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        {
            return Err("region: must match /^[a-z0-9]+$/".into());
        }
        if s.client_id.as_deref() == Some("") {
            return Err("clientId: must not be empty".into());
        }
        if s.managed_identity_client_id.as_deref() == Some("") {
            return Err("managedIdentityClientId: must not be empty".into());
        }
        if s.command.is_empty() || s.command.iter().any(String::is_empty) {
            return Err("command: must be a non-empty list of non-empty strings".into());
        }
        if !SIZES.iter().any(|(c, _)| *c == s.cpu) || !SIZES.iter().any(|(_, m)| *m == s.memory) {
            return Err("cpu/memory: cpu must be 0.5, 1 or 2 and memory 1Gi, 2Gi or 4Gi".into());
        }
        if !SIZES.contains(&(s.cpu.as_str(), s.memory.as_str())) {
            return Err("memory: cpu/memory must be one of 0.5/1Gi, 1/2Gi or 2/4Gi".into());
        }
        Ok(s)
    }
}

/// Boxes pull work from the service, so their `WORKSPACES_URL` must be HTTPS
/// (loopback is allowed for local tests). Returns an error message, if any.
pub fn check_service_url(url: &str) -> Option<String> {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return Some(format!("'{url}' is not a URL"));
    };
    let loopback = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if parsed.scheme() == "https" || loopback {
        None
    } else {
        Some(format!(
            "aca-sandbox boxes need an https service URL, got '{url}'"
        ))
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AcaSandbox {
    pub id: String,
    pub labels: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AcaSnapshot {
    pub id: String,
    pub labels: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AcaDiskImage {
    pub id: String,
    pub base: Option<String>,
    pub state: Option<String>,
}

/// An error from the sandbox API; `status` is the HTTP status, if any.
#[derive(Debug, Clone)]
pub struct AcaError {
    pub status: Option<u16>,
    pub message: String,
}

impl AcaError {
    pub fn msg(m: impl Into<String>) -> Self {
        AcaError {
            status: None,
            message: m.into(),
        }
    }
    pub fn not_found(m: impl Into<String>) -> Self {
        AcaError {
            status: Some(404),
            message: m.into(),
        }
    }
    fn is_not_found(&self) -> bool {
        self.status == Some(404)
    }
}

pub type AcaResult<T> = Result<T, AcaError>;

/// The sandbox-group operations this runtime uses. Long-running operations
/// (`create_sandbox`, `delete_*`, `create_snapshot`) resolve once done.
#[async_trait]
pub trait AcaClient: Send + Sync {
    /// `body` is the create-sandbox request as sent on the wire.
    async fn create_sandbox(&self, body: Value) -> AcaResult<AcaSandbox>;
    async fn delete_sandbox(&self, id: &str) -> AcaResult<()>;
    async fn list_sandboxes(&self, labels: &[(&str, &str)]) -> AcaResult<Vec<AcaSandbox>>;
    async fn create_snapshot(&self, sandbox_id: &str, name: &str) -> AcaResult<AcaSnapshot>;
    async fn get_snapshot(&self, id: &str) -> AcaResult<AcaSnapshot>;
    async fn list_snapshots(&self) -> AcaResult<Vec<AcaSnapshot>>;
    async fn delete_snapshot(&self, id: &str) -> AcaResult<()>;
    async fn list_disk_images(&self) -> AcaResult<Vec<AcaDiskImage>>;
    async fn write_file(
        &self,
        id: &str,
        path: &str,
        content: &str,
        mode: Option<&str>,
        create_dirs: bool,
    ) -> AcaResult<()>;
}

const PROJECT: &str = "workspaces";
const BOX_LABEL: &str = "workspaces-box";
const DISK: &str = "10Gi";
/// Written via the files API (as root, mode 600) and sourced by the entrypoint before the main process starts.
pub const ENV_FILE: &str = "/etc/workspaces/box.env";

fn entrypoint() -> Vec<String> {
    vec![
        "/bin/sh".into(),
        "-c".into(),
        format!(
            "while [ ! -f {ENV_FILE} ]; do sleep 0.2; done; chmod 600 {ENV_FILE}; set -a; . {ENV_FILE}; set +a; exec \"$@\""
        ),
        "box".into(),
    ]
}

/// `<ns>-<key>` made label- and name-safe, plus a hash so sanitized names can't collide.
pub fn box_id_of(namespace: &str, key: &str) -> String {
    let readable = sanitize(&format!("{namespace}-{key}").to_lowercase());
    let trimmed: String = readable.trim_matches('-').chars().take(40).collect();
    let trimmed = trimmed.trim_end_matches('-');
    let hash = hex::encode(Sha256::digest(format!("{namespace}/{key}").as_bytes()));
    let readable = if trimmed.is_empty() { "box" } else { trimmed };
    format!("{readable}-{}", &hash[..8])
}

/// JS `s.replace(/[^a-z0-9-]+/g, "-")`.
fn sanitize(s: &str) -> String {
    let mut out = String::new();
    let mut in_run = false;
    for c in s.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('-');
            in_run = true;
        }
    }
    out
}

fn to_base36(mut n: u64) -> String {
    if n == 0 {
        return "0".into();
    }
    let digits = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    while n > 0 {
        out.push(digits[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap()
}

/// `<box>-<base36 time><4 hex>`, at most 63 characters.
pub fn snapshot_name(box_id: &str, now_ms: u64) -> String {
    let rnd: [u8; 2] = rand::thread_rng().gen();
    let s = format!("{box_id}-{}{}", to_base36(now_ms), hex::encode(rnd));
    s.chars().take(63).collect()
}

struct Ref {
    kind: &'static str,
    box_id: String,
    id: String,
    /// Older snapshots kept until a newer one is published, then deleted.
    gc: Vec<String>,
}

const GC_PREFIX: &str = "gc=";

fn format_ref(kind: &str, box_id: &str, id: &str, gc: &[String]) -> BoxRef {
    if gc.is_empty() {
        format!("{kind}/{box_id}/{id}")
    } else {
        format!("{kind}/{box_id}/{id}/{GC_PREFIX}{}", gc.join(","))
    }
}

fn parse_ref(r: &str) -> Result<Ref, BoxError> {
    let mut parts = r.split('/');
    let kind = parts.next().unwrap_or_default();
    let box_id = parts.next().unwrap_or_default();
    let mut id: Vec<&str> = parts.collect();
    let gc = match id.last().and_then(|l| l.strip_prefix(GC_PREFIX)) {
        Some(list) if id.len() > 1 => {
            let gc = list
                .split(',')
                .filter(|g| !g.is_empty())
                .map(String::from)
                .collect();
            id.pop();
            gc
        }
        _ => vec![],
    };
    let kind = match kind {
        "sandbox" => "sandbox",
        "snapshot" => "snapshot",
        _ => return Err(format!("not an aca-sandbox ref: {r}")),
    };
    if box_id.is_empty() || id.is_empty() {
        return Err(format!("not an aca-sandbox ref: {r}"));
    }
    Ok(Ref {
        kind,
        box_id: box_id.into(),
        id: id.join("/"),
        gc,
    })
}

fn shell_quote(v: &str) -> String {
    format!("'{}'", v.replace('\'', "'\"'\"'"))
}

pub struct AcaRuntimeOptions {
    pub settings: AcaBoxSettings,
    pub client: Arc<dyn AcaClient>,
    /// Per long-running operation (default 120 s).
    pub timeout: Duration,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl AcaRuntimeOptions {
    pub fn new(settings: AcaBoxSettings, client: Arc<dyn AcaClient>) -> Self {
        AcaRuntimeOptions {
            settings,
            client,
            timeout: Duration::from_secs(120),
            now: Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64
            }),
        }
    }
}

pub struct AcaRuntime {
    settings: AcaBoxSettings,
    client: Arc<dyn AcaClient>,
    timeout: Duration,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
    disk_image: Mutex<Option<String>>,
}

/// The real runtime: REST client with a token from `clientId`'s managed identity or the default chain.
pub fn create_aca_runtime_from_settings(settings: AcaBoxSettings) -> AcaRuntime {
    let cred = credential_for(settings.client_id.clone());
    let client = RestClient::new(&settings, cred, Duration::from_millis(250));
    create_aca_runtime(AcaRuntimeOptions::new(settings, Arc::new(client)))
}

pub fn create_aca_runtime(o: AcaRuntimeOptions) -> AcaRuntime {
    AcaRuntime {
        settings: o.settings,
        client: o.client,
        timeout: o.timeout,
        now: o.now,
        disk_image: Mutex::new(None),
    }
}

fn s(e: AcaError) -> BoxError {
    e.message
}

impl AcaRuntime {
    async fn wait<T>(&self, f: impl std::future::Future<Output = AcaResult<T>>) -> AcaResult<T> {
        tokio::time::timeout(self.timeout, f)
            .await
            .unwrap_or_else(|_| Err(AcaError::msg("The operation was aborted due to timeout")))
    }

    async fn resolve_disk_image(&self) -> Result<String, BoxError> {
        let mut cached = self.disk_image.lock().await;
        if let Some(id) = cached.as_ref() {
            return Ok(id.clone());
        }
        let image = &self.settings.image;
        let id = if !image.contains("@sha256:") {
            image.clone()
        } else {
            self.client
                .list_disk_images()
                .await
                .map_err(s)?
                .into_iter()
                .find(|i| i.base.as_deref() == Some(image) && i.state.as_deref() == Some("Ready"))
                .map(|i| i.id)
                .ok_or_else(|| {
                    format!(
                        "no Ready disk image for {image} in {}",
                        self.settings.sandbox_group
                    )
                })?
        };
        *cached = Some(id.clone());
        Ok(id)
    }

    fn labels_of(box_id: &str) -> Value {
        json!({"project": PROJECT, BOX_LABEL: box_id})
    }

    fn owned(labels: &Map<String, Value>, box_id: &str) -> bool {
        labels.get("project").and_then(Value::as_str) == Some(PROJECT)
            && labels.get(BOX_LABEL).and_then(Value::as_str) == Some(box_id)
    }

    /// Every sandbox of one box; errors if one carries foreign labels.
    async fn sandboxes_of(&self, box_id: &str) -> Result<Vec<AcaSandbox>, BoxError> {
        let found = self
            .client
            .list_sandboxes(&[(BOX_LABEL, box_id)])
            .await
            .map_err(s)?;
        for sb in &found {
            if !Self::owned(&sb.labels, box_id) {
                return Err(format!(
                    "refusing to touch sandbox {}: labels are not ours",
                    sb.id
                ));
            }
        }
        Ok(found)
    }

    async fn delete_sandbox(&self, id: &str) -> Result<(), BoxError> {
        match self.wait(self.client.delete_sandbox(id)).await {
            Err(e) if !e.is_not_found() => Err(e.message),
            _ => Ok(()),
        }
    }

    async fn delete_snapshot(&self, id: &str) -> Result<(), BoxError> {
        match self.wait(self.client.delete_snapshot(id)).await {
            Err(e) if !e.is_not_found() => Err(e.message),
            _ => Ok(()),
        }
    }

    fn snapshot_belongs(snap: &AcaSnapshot, box_id: &str) -> bool {
        let name = snap
            .labels
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&snap.id);
        name.starts_with(&format!("{box_id}-"))
    }

    async fn start(&self, box_id: &str, sources_ref: Value) -> Result<AcaSandbox, BoxError> {
        let mut body = Map::new();
        let from_image = sources_ref.get("diskImage").is_some();
        body.insert("sourcesRef".into(), sources_ref);
        if from_image {
            body.insert(
                "resources".into(),
                json!({"cpu": self.settings.cpu, "memory": self.settings.memory, "disk": DISK}),
            );
        }
        body.insert(
            "lifecycle".into(),
            json!({"autoDeletePolicy": {"enabled": true, "deleteIntervalInSeconds": self.settings.auto_delete_seconds}}),
        );
        body.insert("labels".into(), Self::labels_of(box_id));
        if from_image {
            body.insert("entrypoint".into(), json!(entrypoint()));
            body.insert("cmd".into(), json!(self.settings.command));
        }
        let sandbox = self
            .wait(self.client.create_sandbox(Value::Object(body)))
            .await
            .map_err(s)?;
        // The box has no swap, so let tools reserve more virtual memory than exists.
        if let Err(e) = self
            .client
            .write_file(
                &sandbox.id,
                "/proc/sys/vm/overcommit_memory",
                "1",
                None,
                false,
            )
            .await
        {
            self.delete_sandbox(&sandbox.id).await?;
            return Err(e.message);
        }
        Ok(sandbox)
    }
}

#[async_trait]
impl BoxRuntime for AcaRuntime {
    fn capabilities(&self) -> BoxCapabilities {
        BoxCapabilities {
            snapshot: Snapshot::Memory,
        }
    }

    async fn create(&self, spec: BoxSpec) -> Result<BoxRef, BoxError> {
        if let Some(e) = spec
            .env
            .get("WORKSPACES_URL")
            .filter(|u| !u.is_empty())
            .and_then(|u| check_service_url(u))
        {
            return Err(e);
        }
        let box_id = box_id_of(&spec.namespace, &spec.key);
        let image = self.resolve_disk_image().await?;
        let sandbox = self
            .start(&box_id, json!({"diskImage": {"id": image}}))
            .await?;
        // Secrets go in a root-only file, never in the sandbox's readable `environment` or labels.
        let mut env = spec.env;
        if let Some(id) = &self.settings.managed_identity_client_id {
            env.insert("AZURE_CLIENT_ID".into(), id.clone());
        }
        let lines: String = env
            .iter()
            .map(|(k, v)| format!("{k}={}\n", shell_quote(v)))
            .collect();
        if let Err(e) = self
            .client
            .write_file(&sandbox.id, ENV_FILE, &lines, Some("0600"), true)
            .await
        {
            self.delete_sandbox(&sandbox.id).await?;
            return Err(e.message);
        }
        Ok(format_ref("sandbox", &box_id, &sandbox.id, &[]))
    }

    async fn hibernate(&self, r: &str) -> Result<BoxRef, BoxError> {
        let p = parse_ref(r)?;
        if p.kind == "snapshot" {
            return Ok(r.into());
        }
        let name = snapshot_name(&p.box_id, (self.now)());
        let snap = self
            .wait(self.client.create_snapshot(&p.id, &name))
            .await
            .map_err(s)?;
        self.delete_sandbox(&p.id).await?;
        // The new snapshot is published, so the ones this sandbox was resumed from are garbage now.
        let mut left = Vec::new();
        for old in p.gc {
            if old != snap.id && self.delete_snapshot(&old).await.is_err() {
                left.push(old);
            }
        }
        Ok(format_ref("snapshot", &p.box_id, &snap.id, &left))
    }

    async fn resume(&self, r: &str) -> Result<BoxRef, BoxError> {
        let p = parse_ref(r)?;
        if p.kind == "sandbox" {
            return Ok(r.into());
        }
        let snap = self.client.get_snapshot(&p.id).await.map_err(s)?;
        if !Self::snapshot_belongs(&snap, &p.box_id) {
            return Err(format!(
                "snapshot {} does not belong to box {}",
                p.id, p.box_id
            ));
        }
        // A retried resume may have left a sandbox behind; a hibernated box has none.
        for stray in self.sandboxes_of(&p.box_id).await? {
            self.delete_sandbox(&stray.id).await?;
        }
        let sandbox = self
            .start(&p.box_id, json!({"snapshot": {"id": p.id}}))
            .await?;
        // Kept until the next hibernate publishes a newer one, so a failure until then can't lose the workspace.
        let mut gc = p.gc;
        gc.push(p.id);
        Ok(format_ref("sandbox", &p.box_id, &sandbox.id, &gc))
    }

    async fn destroy(&self, r: &str) -> Result<(), BoxError> {
        let p = parse_ref(r)?;
        for sb in self.sandboxes_of(&p.box_id).await? {
            self.delete_sandbox(&sb.id).await?;
        }
        for snap in self.client.list_snapshots().await.map_err(s)? {
            if Self::snapshot_belongs(&snap, &p.box_id) {
                self.delete_snapshot(&snap.id).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
