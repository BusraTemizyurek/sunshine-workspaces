use std::collections::BTreeMap;
use std::sync::Mutex as StdMutex;

use super::*;

fn settings() -> AcaBoxSettings {
    AcaBoxSettings::parse(&json!({
        "type": "aca-sandbox",
        "image": "myacr.azurecr.io/box@sha256:abc",
        "subscription": "sub",
        "resourceGroup": "rg",
        "region": "westus2",
        "sandboxGroup": "grp",
    }))
    .unwrap()
}

#[derive(Clone)]
struct FakeSandbox {
    sb: AcaSandbox,
    files: BTreeMap<String, String>,
    body: Value,
}

#[derive(Default)]
struct State {
    sandboxes: BTreeMap<String, FakeSandbox>,
    snapshots: BTreeMap<String, AcaSnapshot>,
    seq: u64,
    fail_create: bool,
}

#[derive(Default)]
struct Fake(StdMutex<State>);

fn nf() -> AcaError {
    AcaError::not_found("not found")
}

#[async_trait]
impl AcaClient for Fake {
    async fn create_sandbox(&self, body: Value) -> AcaResult<AcaSandbox> {
        let mut s = self.0.lock().unwrap();
        if s.fail_create {
            return Err(AcaError::msg("create failed"));
        }
        if let Some(id) = body
            .pointer("/sourcesRef/snapshot/id")
            .and_then(Value::as_str)
        {
            if !s.snapshots.contains_key(id) {
                return Err(nf());
            }
        }
        s.seq += 1;
        let id = format!("sbx-{}", s.seq);
        let sb = AcaSandbox {
            id: id.clone(),
            labels: body["labels"].as_object().cloned().unwrap_or_default(),
        };
        s.sandboxes.insert(
            id,
            FakeSandbox {
                sb: sb.clone(),
                files: Default::default(),
                body,
            },
        );
        Ok(sb)
    }
    async fn delete_sandbox(&self, id: &str) -> AcaResult<()> {
        self.0
            .lock()
            .unwrap()
            .sandboxes
            .remove(id)
            .map(|_| ())
            .ok_or_else(nf)
    }
    async fn list_sandboxes(&self, by: &[(&str, &str)]) -> AcaResult<Vec<AcaSandbox>> {
        let s = self.0.lock().unwrap();
        Ok(s.sandboxes
            .values()
            .filter(|f| {
                by.iter()
                    .all(|(k, v)| f.sb.labels.get(*k).and_then(Value::as_str) == Some(*v))
            })
            .map(|f| f.sb.clone())
            .collect())
    }
    async fn create_snapshot(&self, sandbox_id: &str, name: &str) -> AcaResult<AcaSnapshot> {
        let mut s = self.0.lock().unwrap();
        if !s.sandboxes.contains_key(sandbox_id) {
            return Err(nf());
        }
        s.seq += 1;
        let snap = AcaSnapshot {
            id: format!("snap-{}", s.seq),
            labels: json!({"name": name}).as_object().cloned().unwrap(),
        };
        s.snapshots.insert(snap.id.clone(), snap.clone());
        Ok(snap)
    }
    async fn get_snapshot(&self, id: &str) -> AcaResult<AcaSnapshot> {
        self.0
            .lock()
            .unwrap()
            .snapshots
            .get(id)
            .cloned()
            .ok_or_else(nf)
    }
    async fn list_snapshots(&self) -> AcaResult<Vec<AcaSnapshot>> {
        Ok(self.0.lock().unwrap().snapshots.values().cloned().collect())
    }
    async fn delete_snapshot(&self, id: &str) -> AcaResult<()> {
        self.0
            .lock()
            .unwrap()
            .snapshots
            .remove(id)
            .map(|_| ())
            .ok_or_else(nf)
    }
    async fn list_disk_images(&self) -> AcaResult<Vec<AcaDiskImage>> {
        let base = Some(settings().image);
        Ok(vec![
            AcaDiskImage {
                id: "img-old".into(),
                base: base.clone(),
                state: Some("Failed".into()),
            },
            AcaDiskImage {
                id: "img-1".into(),
                base,
                state: Some("Ready".into()),
            },
        ])
    }
    async fn write_file(
        &self,
        id: &str,
        path: &str,
        content: &str,
        _: Option<&str>,
        _: bool,
    ) -> AcaResult<()> {
        let mut s = self.0.lock().unwrap();
        s.sandboxes
            .get_mut(id)
            .ok_or_else(nf)?
            .files
            .insert(path.into(), content.into());
        Ok(())
    }
}

fn setup() -> (Arc<Fake>, AcaRuntime) {
    let fake = Arc::new(Fake::default());
    let rt = create_aca_runtime(AcaRuntimeOptions::new(settings(), fake.clone()));
    (fake, rt)
}

fn spec(key: &str) -> BoxSpec {
    BoxSpec {
        namespace: "ns".into(),
        key: key.into(),
        image: "ignored".into(),
        env: [
            (
                "WORKSPACES_URL".to_string(),
                "https://ws.example.com".to_string(),
            ),
            ("WORKSPACES_TOKEN".to_string(), "s3cr'et".to_string()),
        ]
        .into(),
    }
}

#[test]
fn accepts_only_supported_sizes() {
    let s = settings();
    assert_eq!((s.cpu.as_str(), s.memory.as_str()), ("1", "2Gi"));
    let base = serde_json::to_value(&s).unwrap();
    for (cpu, memory, ok) in [
        ("0.5", "1Gi", true),
        ("2", "4Gi", true),
        ("2", "2Gi", false),
        ("4", "8Gi", false),
    ] {
        let mut v = base.clone();
        v["cpu"] = cpu.into();
        v["memory"] = memory.into();
        assert_eq!(AcaBoxSettings::parse(&v).is_ok(), ok, "{cpu}/{memory}");
    }
    let mut v = base.clone();
    v["region"] = "West US".into();
    assert!(AcaBoxSettings::parse(&v).is_err());
    v = base;
    v["extra"] = 1.into();
    assert!(AcaBoxSettings::parse(&v).is_err());
}

#[test]
fn requires_explicit_group_location_and_rejects_legacy_pool() {
    let base = serde_json::to_value(settings()).unwrap();
    for field in ["subscription", "resourceGroup", "region", "sandboxGroup"] {
        let mut v = base.clone();
        v.as_object_mut().unwrap().remove(field);
        let error = AcaBoxSettings::parse(&v).unwrap_err();
        assert!(error.contains(field), "{field}: {error}");
    }
    for region in [
        "",
        "West US 2",
        "https://management.westus2.azuredevcompute.io",
    ] {
        let mut v = base.clone();
        v["region"] = region.into();
        let error = AcaBoxSettings::parse(&v).unwrap_err();
        assert!(error.contains("region"), "{region}: {error}");
    }
    let mut v = base;
    v["pool"] =
        "/subscriptions/sub/resourceGroups/rg/providers/Microsoft.App/sessionPools/old".into();
    let error = AcaBoxSettings::parse(&v).unwrap_err();
    assert!(error.contains("unknown field `pool`"), "{error}");
}

#[test]
fn check_service_url_requires_https_except_loopback() {
    assert_eq!(check_service_url("https://ws.example.com"), None);
    assert_eq!(check_service_url("http://127.0.0.1:8080"), None);
    assert!(check_service_url("http://ws.example.com")
        .unwrap()
        .contains("https"));
}

#[test]
fn makes_safe_names() {
    let b = box_id_of("team-a", &"a".repeat(100));
    let re = regex::Regex::new(r"^[a-z0-9-]+-[0-9a-f]{8}$").unwrap();
    assert!(re.is_match(&b), "{b}");
    assert_ne!(box_id_of("a", "b_c"), box_id_of("a", "b-c"));
    let ms = chrono::DateTime::parse_from_rfc3339("2026-12-08T00:00:00Z")
        .unwrap()
        .timestamp_millis() as u64;
    let name = snapshot_name(&b, ms);
    assert!(name.len() <= 63);
    let re = regex::Regex::new(&format!("^{b}-[0-9a-z]+[0-9a-f]{{4}}$")).unwrap();
    assert!(re.is_match(&name), "{name}");
}

#[tokio::test]
async fn creates_from_ready_disk_image() {
    let (fake, rt) = setup();
    let r = rt.create(spec("Key_1")).await.unwrap();
    let s = fake
        .0
        .lock()
        .unwrap()
        .sandboxes
        .values()
        .next()
        .cloned()
        .unwrap();
    assert_eq!(
        r,
        format!("sandbox/{}/{}", box_id_of("ns", "Key_1"), s.sb.id)
    );
    assert_eq!(s.body["sourcesRef"], json!({"diskImage": {"id": "img-1"}}));
    assert_eq!(
        s.body["resources"],
        json!({"cpu": "1", "memory": "2Gi", "disk": "10Gi"})
    );
    assert_eq!(
        s.body["lifecycle"]["autoDeletePolicy"]["enabled"],
        json!(true)
    );
    assert_eq!(
        s.body["labels"],
        json!({"project": "workspaces", "workspaces-box": box_id_of("ns", "Key_1")})
    );
    assert_eq!(s.body["cmd"], json!(["/opt/workspaces/agent-host"]));
    assert!(!s.body.to_string().contains("s3cr"));
    assert_eq!(s.files["/proc/sys/vm/overcommit_memory"], "1");
    // BTreeMap env iterates sorted, so TOKEN precedes URL.
    assert_eq!(
        s.files[ENV_FILE],
        "WORKSPACES_TOKEN='s3cr'\"'\"'et'\nWORKSPACES_URL='https://ws.example.com'\n"
    );
}

#[test]
fn validates_managed_identity_client_id() {
    let mut v = serde_json::to_value(settings()).unwrap();
    assert!(v.get("managedIdentityClientId").is_none());
    v["managedIdentityClientId"] = "".into();
    assert!(AcaBoxSettings::parse(&v).is_err());
    v["managedIdentityClientId"] = "mi-id".into();
    let s = AcaBoxSettings::parse(&v).unwrap();
    assert_eq!(s.managed_identity_client_id.as_deref(), Some("mi-id"));
}

#[tokio::test]
async fn passes_azure_client_id_only_when_configured() {
    let (fake, rt) = setup();
    rt.create(spec("a")).await.unwrap();
    let mut settings = settings();
    settings.managed_identity_client_id = Some("mi-id".into());
    let fake2 = Arc::new(Fake::default());
    let rt2 = create_aca_runtime(AcaRuntimeOptions::new(settings, fake2.clone()));
    rt2.create(spec("a")).await.unwrap();
    let env_of =
        |f: &Fake| f.0.lock().unwrap().sandboxes.values().next().unwrap().files[ENV_FILE].clone();
    assert!(!env_of(&fake).contains("AZURE_CLIENT_ID"));
    let env = env_of(&fake2);
    assert!(env.starts_with("AZURE_CLIENT_ID='mi-id'\n"), "{env}");
    assert!(!fake2
        .0
        .lock()
        .unwrap()
        .sandboxes
        .values()
        .next()
        .unwrap()
        .body
        .to_string()
        .contains("mi-id"));
}

#[tokio::test]
async fn refuses_non_https_service_url() {
    let (fake, rt) = setup();
    let mut sp = spec("Key_1");
    sp.env = [(
        "WORKSPACES_URL".to_string(),
        "http://ws.example.com".to_string(),
    )]
    .into();
    assert!(rt.create(sp).await.unwrap_err().contains("https"));
    assert!(fake.0.lock().unwrap().sandboxes.is_empty());
}

#[tokio::test]
async fn keeps_the_snapshot_until_the_next_hibernate_publishes_one() {
    let (fake, rt) = setup();
    let r = rt.create(spec("Key_1")).await.unwrap();
    let snap = rt.hibernate(&r).await.unwrap();
    assert!(snap.starts_with("snapshot/"));
    let first = snap.rsplit('/').next().unwrap().to_string();
    {
        let s = fake.0.lock().unwrap();
        assert_eq!((s.sandboxes.len(), s.snapshots.len()), (0, 1));
    }
    assert_eq!(rt.hibernate(&snap).await.unwrap(), snap);
    let next = rt.resume(&snap).await.unwrap();
    assert!(next.starts_with("sandbox/"));
    assert!(next.ends_with(&format!("/gc={first}")));
    assert_eq!(rt.resume(&next).await.unwrap(), next);
    {
        let s = fake.0.lock().unwrap();
        let sb = s.sandboxes.values().next().unwrap();
        assert!(sb.body["sourcesRef"]["snapshot"].is_object());
        assert_eq!(sb.files["/proc/sys/vm/overcommit_memory"], "1");
        // Still there: a failure before the next hibernate must not lose the workspace.
        assert!(s.snapshots.contains_key(&first));
    }
    let again = rt.hibernate(&next).await.unwrap();
    assert!(!again.contains("gc="));
    let s = fake.0.lock().unwrap();
    assert_eq!(s.snapshots.len(), 1);
    assert!(!s.snapshots.contains_key(&first));
}

#[tokio::test]
async fn a_failed_resume_keeps_the_snapshot() {
    let (fake, rt) = setup();
    let snap = rt
        .hibernate(&rt.create(spec("Key_1")).await.unwrap())
        .await
        .unwrap();
    fake.0.lock().unwrap().fail_create = true;
    assert!(rt.resume(&snap).await.is_err());
    fake.0.lock().unwrap().fail_create = false;
    assert_eq!(fake.0.lock().unwrap().snapshots.len(), 1);
    assert!(rt.resume(&snap).await.unwrap().starts_with("sandbox/"));
}

#[tokio::test]
async fn refuses_another_boxes_snapshot() {
    let (_, rt) = setup();
    let mine = rt
        .hibernate(&rt.create(spec("Key_1")).await.unwrap())
        .await
        .unwrap();
    let theirs = rt
        .hibernate(&rt.create(spec("other")).await.unwrap())
        .await
        .unwrap();
    let forged = format!(
        "{}/{}",
        &mine[..mine.rfind('/').unwrap()],
        theirs.rsplit('/').next().unwrap()
    );
    assert!(rt
        .resume(&forged)
        .await
        .unwrap_err()
        .contains("does not belong"));
}

#[tokio::test]
async fn destroys_and_is_idempotent() {
    let (fake, rt) = setup();
    let snap = rt
        .hibernate(&rt.create(spec("Key_1")).await.unwrap())
        .await
        .unwrap();
    let other = rt.create(spec("other")).await.unwrap();
    let running = rt.resume(&snap).await.unwrap();
    rt.hibernate(&running).await.unwrap();
    let id = fake
        .0
        .lock()
        .unwrap()
        .snapshots
        .keys()
        .next()
        .cloned()
        .unwrap();
    let again = rt
        .resume(&format!("snapshot/{}/{id}", box_id_of("ns", "Key_1")))
        .await
        .unwrap();
    rt.destroy(&again).await.unwrap();
    rt.destroy(&again).await.unwrap();
    rt.destroy(&snap).await.unwrap();
    let s = fake.0.lock().unwrap();
    assert_eq!(
        s.sandboxes.keys().cloned().collect::<Vec<_>>(),
        vec![other.rsplit('/').next().unwrap().to_string()]
    );
    assert!(s.snapshots.is_empty());
}

#[tokio::test]
async fn refuses_foreign_labels() {
    let (fake, rt) = setup();
    let r = rt.create(spec("Key_1")).await.unwrap();
    for sb in fake.0.lock().unwrap().sandboxes.values_mut() {
        sb.sb.labels.insert("project".into(), "someone-else".into());
    }
    assert!(rt.destroy(&r).await.unwrap_err().contains("not ours"));
    assert_eq!(fake.0.lock().unwrap().sandboxes.len(), 1);
}
