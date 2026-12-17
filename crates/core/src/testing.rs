//! Test helpers shared by the core tests.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ws_box::{
    fake_runtime, BoxCapabilities, BoxError, BoxRef, BoxRuntime, BoxSettings, BoxSpec, FakeRuntime,
    ManagedBox,
};

use crate::namespaces::NamespaceDef;
use crate::store::Store;
use crate::time::ManualClock;
use crate::types::{LifecycleEvent, Message};
use crate::{create_core, Core, CoreDeps, Ctx, MessageFinished, Observer, RuntimeFor};

#[path = "tests/expiry.rs"]
mod expiry_tests;
#[path = "tests/github.rs"]
mod github_tests;
#[path = "tests/init.rs"]
mod init_tests;
#[path = "tests/lifecycle.rs"]
mod lifecycle_tests;
#[path = "tests/messages.rs"]
mod messages_tests;
#[path = "tests/namespace_metrics.rs"]
mod namespace_metrics_tests;
#[path = "tests/reconcile.rs"]
mod reconcile_tests;
#[path = "tests/usage.rs"]
mod usage_tests;
#[path = "tests/workspaces.rs"]
mod workspaces_tests;

pub fn ctx() -> Ctx {
    Ctx {
        request_id: "test".into(),
        caller: None,
    }
}

pub fn ns(name: &str) -> NamespaceDef {
    NamespaceDef::new(name, BoxSettings::new("fake", "img:1"))
}

pub fn memory() -> Store {
    Store::memory()
}

pub fn runtime_for(rt: Arc<dyn BoxRuntime>) -> RuntimeFor {
    Arc::new(move |_| Ok(rt.clone()))
}

pub fn core_with(
    clock: &ManualClock,
    namespaces: Vec<NamespaceDef>,
    rt: Option<Arc<dyn BoxRuntime>>,
) -> Core {
    create_core(CoreDeps {
        now: clock.clock(),
        namespaces,
        runtime_for: rt.map(runtime_for),
        ..Default::default()
    })
}

/// A runtime whose calls fail on demand; otherwise delegates to a fake.
#[derive(Default)]
pub struct Flaky {
    pub inner: FakeRuntime,
    pub fail_create: Mutex<Option<String>>,
    pub fail_destroy: Mutex<Option<String>>,
    pub fail_hibernate: Mutex<Option<String>>,
    pub fail_resume: Mutex<Option<String>>,
    pub fail_list: Mutex<Option<String>>,
    pub fail_exists: Mutex<Option<String>>,
    pub unsupported_inventory: Mutex<bool>,
    pub calls: Mutex<Vec<String>>,
    pub destroyed: Mutex<Vec<String>>,
    /// Held for writing to make `destroy` wait.
    pub gate: tokio::sync::RwLock<()>,
}

impl Flaky {
    pub fn new() -> Arc<Self> {
        Arc::new(Flaky {
            inner: fake_runtime(),
            ..Default::default()
        })
    }
    fn check(&self, name: &str, f: &Mutex<Option<String>>) -> Result<(), BoxError> {
        self.calls.lock().unwrap().push(name.into());
        match f.lock().unwrap().clone() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

#[async_trait]
impl BoxRuntime for Flaky {
    fn capabilities(&self) -> BoxCapabilities {
        self.inner.capabilities()
    }
    async fn list(&self, ns: &str) -> Result<Option<Vec<ManagedBox>>, BoxError> {
        self.check("list", &self.fail_list)?;
        if *self.unsupported_inventory.lock().unwrap() {
            return Ok(None);
        }
        self.inner.list(ns).await
    }
    async fn exists(&self, r: &str) -> Result<Option<bool>, BoxError> {
        self.check("exists", &self.fail_exists)?;
        if *self.unsupported_inventory.lock().unwrap() {
            return Ok(None);
        }
        self.inner.exists(r).await
    }
    async fn create(&self, spec: BoxSpec) -> Result<BoxRef, BoxError> {
        self.check("create", &self.fail_create)?;
        self.inner.create(spec).await
    }
    async fn destroy(&self, r: &str) -> Result<(), BoxError> {
        let _open = self.gate.read().await;
        self.check("destroy", &self.fail_destroy)?;
        self.destroyed.lock().unwrap().push(r.into());
        self.inner.destroy(r).await
    }
    async fn hibernate(&self, r: &str) -> Result<BoxRef, BoxError> {
        self.check("hibernate", &self.fail_hibernate)?;
        self.inner.hibernate(r).await
    }
    async fn resume(&self, r: &str) -> Result<BoxRef, BoxError> {
        self.check("resume", &self.fail_resume)?;
        self.inner.resume(r).await
    }
}

/// Records lifecycle events and finished messages.
#[derive(Default)]
pub struct Recorder {
    pub events: Mutex<Vec<LifecycleEvent>>,
    pub finished: Mutex<Vec<(String, String, Message)>>,
}

impl Observer for Recorder {
    fn message_finished(&self, info: &MessageFinished<'_>) {
        self.finished.lock().unwrap().push((
            info.namespace.into(),
            info.key.into(),
            info.message.clone(),
        ));
    }
    fn lifecycle_recorded(&self, _ns: &str, _key: &str, e: &LifecycleEvent) {
        self.events.lock().unwrap().push(e.clone());
    }
}
