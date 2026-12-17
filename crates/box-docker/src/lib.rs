//! `BoxRuntime` on the local Docker Engine, over its unix socket.

use std::collections::BTreeMap;

use async_trait::async_trait;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::net::UnixStream;
use ws_box::{BoxCapabilities, BoxError, BoxRef, BoxRuntime, BoxSpec, ManagedBox, Snapshot};

pub const DEFAULT_SOCKET_PATH: &str = "/var/run/docker.sock";
const MANAGED: &str = "workspaces.managed";
const OWNER: &str = "workspaces.owner";

/// Config settings for a Docker box (strict: unknown fields are rejected).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DockerBoxSettings {
    #[serde(rename = "type")]
    pub kind: String,
    pub image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_path: Option<String>,
    /// Docker network mode, e.g. "host" when boxes can't reach the service over the bridge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
}

impl DockerBoxSettings {
    /// Validates settings as written in config.
    pub fn parse(v: &Value) -> Result<Self, String> {
        let s: DockerBoxSettings = serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
        if s.kind != "docker" {
            return Err("type must be \"docker\"".into());
        }
        for (name, val) in [
            ("image", Some(&s.image)),
            ("socketPath", s.socket_path.as_ref()),
            ("network", s.network.as_ref()),
        ] {
            if val.is_some_and(|v| v.is_empty()) {
                return Err(format!("{name} must not be empty"));
            }
        }
        Ok(s)
    }
}

#[derive(Debug, Clone, Default)]
pub struct DockerRuntimeOptions {
    pub socket_path: Option<String>,
    pub network: Option<String>,
    /// Stable service/store identity. Without one, orphan inventory is disabled.
    pub owner: Option<String>,
}

pub struct DockerRuntime {
    socket_path: String,
    network: Option<String>,
    owner: Option<String>,
}

pub fn create_docker_runtime(opts: DockerRuntimeOptions) -> DockerRuntime {
    DockerRuntime {
        socket_path: opts
            .socket_path
            .unwrap_or_else(|| DEFAULT_SOCKET_PATH.into()),
        network: opts.network,
        owner: opts.owner,
    }
}

/// Same escaping as JS `encodeURIComponent`.
fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

struct Response {
    status: u16,
    body: Vec<u8>,
}

struct Inspected {
    id: String,
    labels: Map<String, Value>,
}

impl DockerRuntime {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Response, BoxError> {
        let stream = UnixStream::connect(&self.socket_path)
            .await
            .map_err(|e| format!("connect {}: {e}", self.socket_path))?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| e.to_string())?;
        tokio::spawn(conn);
        let mut req = hyper::Request::builder()
            .method(method)
            .uri(path)
            .header("host", "docker");
        let payload = match body {
            Some(b) => {
                let p = serde_json::to_vec(b).map_err(|e| e.to_string())?;
                req = req
                    .header("content-type", "application/json")
                    .header("content-length", p.len());
                p
            }
            None => Vec::new(),
        };
        let req = req
            .body(Full::new(Bytes::from(payload)))
            .map_err(|e| e.to_string())?;
        let res = sender.send_request(req).await.map_err(|e| e.to_string())?;
        let status = res.status().as_u16();
        let body = res
            .into_body()
            .collect()
            .await
            .map_err(|e| e.to_string())?
            .to_bytes()
            .to_vec();
        Ok(Response { status, body })
    }

    async fn json(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        allow404: bool,
    ) -> Result<Option<Value>, BoxError> {
        let res = self.call(method, path, body).await?;
        if res.status == 404 && allow404 {
            return Ok(None);
        }
        if res.status >= 400 {
            return Err(format!(
                "docker {method} {path}: {} {}",
                res.status,
                String::from_utf8_lossy(&res.body)
            ));
        }
        if res.body.is_empty() {
            return Ok(None);
        }
        serde_json::from_slice(&res.body)
            .map(Some)
            .map_err(|e| e.to_string())
    }

    async fn inspect(&self, path: String) -> Result<Option<Inspected>, BoxError> {
        Ok(self
            .json("GET", &path, None, true)
            .await?
            .map(|v| Inspected {
                id: v["Id"].as_str().unwrap_or_default().to_string(),
                labels: v["Config"]["Labels"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            }))
    }

    async fn inspect_container(&self, id: &str) -> Result<Option<Inspected>, BoxError> {
        self.inspect(format!("/containers/{}/json", enc(id))).await
    }

    async fn inspect_image(&self, name: &str) -> Result<bool, BoxError> {
        Ok(self
            .json("GET", &format!("/images/{}/json", enc(name)), None, true)
            .await?
            .is_some())
    }

    async fn remove_container(&self, id: &str) -> Result<(), BoxError> {
        let Some(info) = self.inspect_container(id).await? else {
            return Ok(());
        };
        if !is_managed(&info.labels) {
            return Err(format!("refusing to remove unmanaged container {id}"));
        }
        if self.owner.as_ref().is_some_and(|owner| {
            info.labels
                .get(OWNER)
                .and_then(Value::as_str)
                .is_some_and(|actual| actual != owner)
        }) {
            return Err(format!(
                "refusing to remove another service's container {id}"
            ));
        }
        self.json(
            "DELETE",
            &format!("/containers/{}?force=true&v=true", enc(&info.id)),
            None,
            true,
        )
        .await?;
        Ok(())
    }

    async fn ensure_image(&self, image: &str) -> Result<(), BoxError> {
        if self.inspect_image(image).await? {
            return Ok(());
        }
        let res = self
            .call(
                "POST",
                &format!("/images/create?fromImage={}", enc(image)),
                None,
            )
            .await?;
        if res.status >= 400 || !self.inspect_image(image).await? {
            return Err(format!(
                "pull {image} failed: {} {}",
                res.status,
                String::from_utf8_lossy(&res.body)
            ));
        }
        Ok(())
    }

    async fn run(
        &self,
        image: &str,
        env: Vec<String>,
        mut labels: Map<String, Value>,
    ) -> Result<BoxRef, BoxError> {
        let host_config = match self.network.as_deref() {
            Some("host") => json!({"NetworkMode": "host"}),
            Some(n) => {
                json!({"NetworkMode": n, "ExtraHosts": ["host.docker.internal:host-gateway"]})
            }
            None => json!({"ExtraHosts": ["host.docker.internal:host-gateway"]}),
        };
        labels.insert(MANAGED.into(), "true".into());
        if let Some(owner) = &self.owner {
            labels.insert(OWNER.into(), owner.clone().into());
        }
        // The image's own command runs; an open stdin keeps shell-only images (e.g. alpine) alive.
        let body = json!({"Image": image, "OpenStdin": true, "Env": env, "HostConfig": host_config, "Labels": labels});
        let created = self
            .json("POST", "/containers/create", Some(&body), false)
            .await?;
        let id = created
            .as_ref()
            .and_then(|c| c["Id"].as_str())
            .ok_or("container create returned no id")?
            .to_string();
        if let Err(e) = self
            .json("POST", &format!("/containers/{id}/start"), None, false)
            .await
        {
            let _ = self.remove_container(&id).await;
            return Err(e);
        }
        Ok(id)
    }
}

fn is_managed(labels: &Map<String, Value>) -> bool {
    labels.get(MANAGED).and_then(Value::as_str) == Some("true")
}

#[async_trait]
impl BoxRuntime for DockerRuntime {
    fn capabilities(&self) -> BoxCapabilities {
        BoxCapabilities {
            snapshot: Snapshot::Disk,
        }
    }

    async fn list(&self, namespace: &str) -> Result<Option<Vec<ManagedBox>>, BoxError> {
        let Some(owner) = &self.owner else {
            return Ok(None);
        };
        let filters = json!({"label": [
            format!("{MANAGED}=true"),
            format!("{OWNER}={owner}"),
            format!("workspaces.namespace={namespace}")
        ]});
        let response = self
            .json(
                "GET",
                &format!(
                    "/containers/json?all=true&filters={}",
                    enc(&filters.to_string())
                ),
                None,
                false,
            )
            .await?;
        let rows = response
            .as_ref()
            .and_then(Value::as_array)
            .ok_or("docker inventory returned no array")?;
        let mut boxes = Vec::new();
        for row in rows {
            let labels = row["Labels"].as_object().ok_or("container has no labels")?;
            // Verify scope again even though the engine applies the filters.
            if !is_managed(labels)
                || labels.get(OWNER).and_then(Value::as_str) != Some(owner)
                || labels.get("workspaces.namespace").and_then(Value::as_str) != Some(namespace)
            {
                continue;
            }
            boxes.push(ManagedBox {
                reference: row["Id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("container has no id")?
                    .into(),
                namespace: namespace.into(),
                key: labels
                    .get("workspaces.key")
                    .and_then(Value::as_str)
                    .ok_or("managed container has no workspace key")?
                    .into(),
            });
        }
        Ok(Some(boxes))
    }

    async fn exists(&self, r: &str) -> Result<Option<bool>, BoxError> {
        Ok(Some(self.inspect_container(r).await?.is_some()))
    }

    async fn create(&self, spec: BoxSpec) -> Result<BoxRef, BoxError> {
        self.ensure_image(&spec.image).await?;
        let env: BTreeMap<_, _> = spec.env;
        let env = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let mut labels = Map::new();
        labels.insert("workspaces.namespace".into(), spec.namespace.into());
        labels.insert("workspaces.key".into(), spec.key.into());
        self.run(&spec.image, env, labels).await
    }

    async fn destroy(&self, r: &str) -> Result<(), BoxError> {
        self.remove_container(r).await
    }

    async fn hibernate(&self, r: &str) -> Result<BoxRef, BoxError> {
        let info = self
            .inspect_container(r)
            .await?
            .ok_or_else(|| format!("no container {r}"))?;
        if !is_managed(&info.labels) {
            return Err(format!("refusing to hibernate unmanaged container {r}"));
        }
        // Stopping lets the agent host and its agent flush and exit; the container and its filesystem stay.
        self.json(
            "POST",
            &format!("/containers/{}/stop?t=10", enc(&info.id)),
            None,
            false,
        )
        .await?;
        Ok(info.id)
    }

    async fn resume(&self, r: &str) -> Result<BoxRef, BoxError> {
        let info = match self.inspect_container(r).await? {
            Some(i) if is_managed(&i.labels) => i,
            _ => return Err(format!("no container {r}")),
        };
        // Reruns the image's command, i.e. the agent host. 304 (already running) is fine.
        self.json(
            "POST",
            &format!("/containers/{}/start", enc(&info.id)),
            None,
            false,
        )
        .await?;
        Ok(info.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn mock_response(
        status: u16,
        body: Value,
    ) -> (DockerRuntime, tokio::task::JoinHandle<String>, String) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        std::fs::create_dir_all("target").unwrap();
        let socket = format!(
            "target/docker-{}-{}.sock",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut buf = [0; 1024];
                let n = stream.read(&mut buf).await.unwrap();
                assert_ne!(n, 0);
                request.extend_from_slice(&buf[..n]);
                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let body = body.to_string();
            stream.write_all(format!(
                "HTTP/1.1 {status} Response\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()).as_bytes()).await.unwrap();
            String::from_utf8(request).unwrap()
        });
        (
            create_docker_runtime(DockerRuntimeOptions {
                socket_path: Some(socket.clone()),
                owner: Some("service-a".into()),
                ..Default::default()
            }),
            task,
            socket,
        )
    }

    #[tokio::test]
    async fn inventory_requests_all_containers_with_managed_owner_and_namespace_filters() {
        let labels = json!({
            "workspaces.managed":"true", "workspaces.owner":"service-a",
            "workspaces.namespace":"team", "workspaces.key":"key"
        });
        let mut foreign = labels.clone();
        foreign[OWNER] = "service-b".into();
        let mut unmanaged = labels.clone();
        unmanaged[MANAGED] = "false".into();
        let mut other_ns = labels.clone();
        other_ns["workspaces.namespace"] = "elsewhere".into();
        let (rt, task, socket) = mock_response(
            200,
            json!([
                {"Id":"stopped-or-running", "Labels":labels},
                {"Id":"foreign", "Labels":foreign},
                {"Id":"unmanaged", "Labels":unmanaged},
                {"Id":"other-namespace", "Labels":other_ns}
            ]),
        )
        .await;
        let inventory = rt.list("team").await.unwrap().unwrap();
        let request = task.await.unwrap();
        std::fs::remove_file(socket).unwrap();
        assert_eq!(
            inventory,
            vec![ManagedBox {
                reference: "stopped-or-running".into(),
                namespace: "team".into(),
                key: "key".into()
            }]
        );
        let filters = json!({"label":[
            "workspaces.managed=true", "workspaces.owner=service-a", "workspaces.namespace=team"
        ]});
        assert!(request.starts_with(&format!(
            "GET /containers/json?all=true&filters={} HTTP/1.1",
            enc(&filters.to_string())
        )));
        assert_eq!(
            create_docker_runtime(Default::default())
                .list("team")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn only_inspect_404_is_authoritative_absence() {
        for (status, expected) in [(200, Some(true)), (404, Some(false)), (500, None)] {
            let (rt, task, socket) = mock_response(status, json!({})).await;
            let result = rt.exists("box-ref").await;
            task.await.unwrap();
            std::fs::remove_file(socket).unwrap();
            match expected {
                Some(exists) => assert_eq!(result.unwrap(), Some(exists)),
                None => assert!(result.is_err()),
            }
        }
    }

    #[tokio::test]
    async fn destroy_rejects_unmanaged_and_other_owner_refs_before_removal() {
        for labels in [
            json!({"workspaces.owner":"service-a"}),
            json!({"workspaces.managed":"true","workspaces.owner":"service-b"}),
        ] {
            let (rt, task, socket) =
                mock_response(200, json!({"Id":"fixture","Config":{"Labels":labels}})).await;
            assert!(rt
                .destroy("fixture")
                .await
                .unwrap_err()
                .contains("refusing to remove"));
            assert!(task
                .await
                .unwrap()
                .starts_with("GET /containers/fixture/json "));
            std::fs::remove_file(socket).unwrap();
        }
    }

    #[tokio::test]
    async fn reconcile_only_removes_owned_orphans_and_never_touches_unmanaged_containers() {
        if !enabled() {
            return;
        }
        let store = ws_core::Store::memory();
        let rt = Arc::new(create_docker_runtime(DockerRuntimeOptions {
            owner: Some(store.box_owner().await.unwrap()),
            ..Default::default()
        }));
        // A new random owner scopes the entire pass to fixtures from this test.
        let core = ws_core::create_core(ws_core::CoreDeps {
            store,
            namespaces: vec![ws_core::NamespaceDef::new(
                "reconcile-test",
                ws_box::BoxSettings::new("docker", "alpine:3"),
            )],
            runtime_for: Some({
                let rt = rt.clone();
                Arc::new(move |_| Ok(rt.clone()))
            }),
            ..Default::default()
        });
        let ctx = ws_core::Ctx::new("docker-test");
        core.workspaces
            .create(&ctx, "reconcile-test", "kept", Default::default())
            .await
            .unwrap();
        let kept = core
            .store
            .get_workspace("reconcile-test", "kept")
            .await
            .unwrap()
            .unwrap()
            .value
            .box_ref;
        let mut orphan_spec = spec("orphan");
        orphan_spec.namespace = "reconcile-test".into();
        let lost = rt.create(orphan_spec.clone()).await.unwrap();
        orphan_spec.namespace = "outside-config".into();
        let outside = rt.create(orphan_spec.clone()).await.unwrap();
        orphan_spec.namespace = "reconcile-test".into();
        let foreign_rt = create_docker_runtime(DockerRuntimeOptions {
            owner: Some(format!("{}-other", rt.owner.as_ref().unwrap())),
            ..Default::default()
        });
        let foreign = foreign_rt.create(orphan_spec).await.unwrap();
        // Same owner and namespace, but no managed=true: it must never be touched.
        let unmanaged = rt
            .json(
                "POST",
                "/containers/create",
                Some(&json!({
                    "Image":"alpine:3", "Labels":{
                        "workspaces.owner":rt.owner, "workspaces.namespace":"reconcile-test",
                        "workspaces.key":"unmanaged"
                    }
                })),
                false,
            )
            .await
            .unwrap()
            .unwrap()["Id"]
            .as_str()
            .unwrap()
            .to_string();
        let report = core.reconcile(&ctx).await;
        let mut present = Vec::new();
        for id in [&kept, &lost, &outside, &foreign, &unmanaged] {
            present.push(rt.inspect_container(id).await.unwrap().is_some());
        }
        let refused = rt.destroy(&unmanaged).await.is_err();
        // Cleanup is by exact fixture ids, never an unscoped host sweep.
        for id in [&kept, &lost, &outside, &foreign, &unmanaged] {
            rt.json(
                "DELETE",
                &format!("/containers/{id}?force=true&v=true"),
                None,
                true,
            )
            .await
            .unwrap();
        }
        assert_eq!(report.unwrap().orphans_removed, 1);
        assert_eq!(present, vec![true, false, true, true, true]);
        assert!(refused);
    }

    #[test]
    fn encodes_like_js() {
        assert_eq!(enc("a/b:c d"), "a%2Fb%3Ac%20d");
        assert_eq!(enc("alpine:3"), "alpine%3A3");
    }

    #[test]
    fn settings_are_strict() {
        assert!(DockerBoxSettings::parse(&json!({"type":"docker","image":"x"})).is_ok());
        assert!(DockerBoxSettings::parse(&json!({"type":"docker","image":"x","bogus":1})).is_err());
        assert!(DockerBoxSettings::parse(&json!({"type":"docker","image":""})).is_err());
    }

    fn enabled() -> bool {
        std::env::var("WORKSPACES_DOCKER_TESTS").as_deref() == Ok("1")
    }

    /// Test-only inspection of a container; the runtime itself never execs into a box.
    async fn exec(rt: &DockerRuntime, id: &str, cmd: &[&str]) -> String {
        let r = rt
            .json(
                "POST",
                &format!("/containers/{id}/exec"),
                Some(&json!({"Cmd": cmd, "AttachStdout": true})),
                false,
            )
            .await
            .unwrap()
            .unwrap();
        let exec_id = r["Id"].as_str().unwrap().to_string();
        let res = rt
            .call(
                "POST",
                &format!("/exec/{exec_id}/start"),
                Some(&json!({"Detach": false})),
            )
            .await
            .unwrap();
        // Strip docker's multiplexed stream headers (8 bytes per frame).
        let mut out = Vec::new();
        let mut b = &res.body[..];
        while b.len() >= 8 {
            let n = u32::from_be_bytes([b[4], b[5], b[6], b[7]]) as usize;
            out.extend_from_slice(&b[8..8 + n]);
            b = &b[8 + n..];
        }
        String::from_utf8_lossy(&out).trim().to_string()
    }

    fn spec(key: &str) -> BoxSpec {
        BoxSpec {
            namespace: "test".into(),
            key: key.into(),
            image: "alpine:3".into(),
            env: [("FOO".to_string(), "bar".to_string())].into(),
        }
    }

    #[tokio::test]
    async fn creates_and_destroys() {
        if !enabled() {
            return;
        }
        let rt = create_docker_runtime(Default::default());
        let id = rt.create(spec("rs-create")).await.unwrap();
        assert_eq!(exec(&rt, &id, &["sh", "-c", "echo $FOO"]).await, "bar");
        rt.destroy(&id).await.unwrap();
        assert!(rt.inspect_container(&id).await.unwrap().is_none());
        rt.destroy(&id).await.unwrap();
    }

    #[tokio::test]
    async fn hibernate_resume_keeps_files() {
        if !enabled() {
            return;
        }
        let rt = create_docker_runtime(Default::default());
        let id = rt.create(spec("rs-hib")).await.unwrap();
        exec(&rt, &id, &["sh", "-c", "echo hi > /f"]).await;
        let h = rt.hibernate(&id).await.unwrap();
        let r = rt.resume(&h).await.unwrap();
        assert_eq!(exec(&rt, &r, &["cat", "/f"]).await, "hi");
        assert_eq!(exec(&rt, &r, &["sh", "-c", "echo $FOO"]).await, "bar");
        rt.destroy(&r).await.unwrap();
    }
}
