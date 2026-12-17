//! The Workspaces service. The only place that reads config and env and wires dependencies.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};
use ws_box::{fake_runtime, BoxRuntime, BoxSettings};
use ws_box_aca::{check_service_url, create_aca_runtime_from_settings, AcaBoxSettings};
use ws_box_docker::{
    create_docker_runtime, DockerBoxSettings, DockerRuntimeOptions, DEFAULT_SOCKET_PATH,
};
use ws_core::auth::{oidc_authenticator, Authenticator, OidcConfig};
use ws_core::github::default_fetch;
use ws_core::login::{session_key, LoginConfig};
use ws_core::{
    create_core, start_expiry_loop, start_reaper_loop, Core, CoreDeps, Ctx, NamespaceDef,
    RuntimeFor, Store,
};
use ws_server::config::{default_agent_token, no_secrets, parse_config, SecretRef};
use ws_server::login::Login;
use ws_server::{build_app, build_internal_app, AppState, Web};
use ws_store::{Backend, TranscriptStore};
use ws_telemetry::{log, start_telemetry, Level, Telemetry, TelemetryOptions};

#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// `Number(process.env.X ?? default)`, as the TypeScript service read numbers.
fn env_num(name: &str, default: f64) -> f64 {
    env(name).map_or(default, |v| ws_server::zod::js_number(&v))
}

fn info(msg: &str) {
    log(Level::Info, msg, Map::new());
}

fn fail(msg: &str) -> ! {
    log(Level::Error, msg, Map::new());
    std::process::exit(1);
}

fn read_secret(r: &SecretRef) -> Result<String, String> {
    match r {
        SecretRef::File(path) => std::fs::read_to_string(path).map_err(|e| e.to_string()),
        SecretRef::Env(name) => match env(name).filter(|v| !v.is_empty()) {
            // Env vars often carry PEMs with literal "\n".
            Some(v) => Ok(v.replace("\\n", "\n")),
            None => Err(format!("{name} is not set")),
        },
    }
}

fn load_namespaces() -> Result<Vec<NamespaceDef>, String> {
    let path = env("WORKSPACES_CONFIG").unwrap_or_else(|| "./workspaces.config.json".into());
    if !Path::new(&path).exists() {
        info(&format!(
            "no config at {path}; using a single 'default' namespace"
        ));
        let box_settings = if env("WORKSPACES_BOX").as_deref() == Some("fake") {
            json!({ "type": "fake" })
        } else {
            json!({ "type": "docker", "image": "workspaces/default:dev" })
        };
        return parse_config(
            &json!({ "namespaces": { "default": { "box": box_settings } } }),
            &no_secrets,
        );
    }
    let raw: Value = std::fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
        .map_err(|e| format!("Could not read workspaces config {path}: {e}"))?;
    parse_config(&raw, &read_secret)
}

/// One runtime per box type (and Docker socket or sandbox group), shared by every namespace using it.
fn runtimes(owner: String) -> RuntimeFor {
    let cache: Mutex<HashMap<String, Arc<dyn BoxRuntime>>> = Mutex::new(HashMap::new());
    Arc::new(move |b: &BoxSettings| {
        let value = serde_json::to_value(b).map_err(|e| e.to_string())?;
        let mut cache = cache.lock().unwrap();
        if b.kind == "aca-sandbox" {
            let settings = AcaBoxSettings::parse(&value)?;
            let id = serde_json::to_string(&settings).map_err(|e| e.to_string())?;
            let rt = cache
                .entry(id)
                .or_insert_with(|| Arc::new(create_aca_runtime_from_settings(settings)));
            return Ok(rt.clone());
        }
        let docker = if b.kind == "docker" {
            Some(DockerBoxSettings::parse(&value)?)
        } else {
            None
        };
        let socket_path = docker
            .as_ref()
            .and_then(|d| d.socket_path.clone())
            .unwrap_or_else(|| DEFAULT_SOCKET_PATH.into());
        let network = docker.and_then(|d| d.network);
        let id = format!(
            "{}:{socket_path}:{}",
            b.kind,
            network.as_deref().unwrap_or("")
        );
        if let Some(rt) = cache.get(&id) {
            return Ok(rt.clone());
        }
        let rt: Arc<dyn BoxRuntime> = match b.kind.as_str() {
            "docker" => Arc::new(create_docker_runtime(DockerRuntimeOptions {
                socket_path: Some(socket_path),
                network,
                owner: Some(owner.clone()),
            })),
            "fake" => Arc::new(fake_runtime()),
            other => return Err(format!("Unknown box type '{other}'")),
        };
        cache.insert(id, rt.clone());
        Ok(rt)
    })
}

/// The state backend and the transcript store, picked together by `WORKSPACES_STORE`.
async fn open_store() -> Result<Store, String> {
    let kind = env("WORKSPACES_STORE").unwrap_or_else(|| "sqlite".into());
    match kind.as_str() {
        "memory" => Ok(Store::memory()),
        "sqlite" => {
            let path = env("WORKSPACES_DB_PATH").unwrap_or_else(|| "./data/workspaces.db".into());
            let dir = Path::new(&path)
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            if path != ":memory:" {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            let backend: Arc<dyn Backend> =
                Arc::new(ws_store_sqlite::sqlite_store(&path).map_err(|e| e.to_string())?);
            let transcripts: Arc<dyn TranscriptStore> = if path == ":memory:" {
                Arc::new(ws_store::memory_transcripts())
            } else {
                Arc::new(ws_store_sqlite::file_transcripts(dir.join("transcripts")))
            };
            Ok(Store::new(backend, transcripts))
        }
        "azure" => {
            let table = env("WORKSPACES_AZURE_TABLE").unwrap_or_else(|| "workspaces".into());
            let container =
                env("WORKSPACES_AZURE_CONTAINER").unwrap_or_else(|| "transcripts".into());
            let cfg = match env("WORKSPACES_AZURE_STORAGE_CONNECTION_STRING") {
                Some(cs) => {
                    ws_store_azure::AzureConfig::from_connection_string(&cs, &table, &container)?
                }
                None => {
                    let url = env("WORKSPACES_AZURE_STORAGE_ACCOUNT_URL").ok_or(
                        "WORKSPACES_STORE=azure needs WORKSPACES_AZURE_STORAGE_ACCOUNT_URL or WORKSPACES_AZURE_STORAGE_CONNECTION_STRING",
                    )?;
                    let auth = ws_store_azure::Auth::Token(ws_azure::credential_for(env(
                        "WORKSPACES_AZURE_CLIENT_ID",
                    )));
                    ws_store_azure::AzureConfig::from_account_url(
                        &url,
                        env("WORKSPACES_AZURE_TABLE_URL"),
                        auth,
                        &table,
                        &container,
                    )?
                }
            };
            let (backend, transcripts) = ws_store_azure::open(&cfg)
                .await
                .map_err(|e| format!("Azure storage: {e}"))?;
            Ok(Store::new(Arc::new(backend), Arc::new(transcripts)))
        }
        other => Err(format!("Unknown WORKSPACES_STORE '{other}'")),
    }
}

/// `WORKSPACES_AUTH`: `none` (default) or `oidc`. See `docs/design/auth.md`.
fn authenticator(hostname: &str) -> Result<Option<Authenticator>, String> {
    match env("WORKSPACES_AUTH").as_deref().unwrap_or("none") {
        "none" => {
            let loopback = hostname == "localhost"
                || hostname
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback());
            if !loopback {
                log(
                    Level::Warn,
                    &format!(
                        "WORKSPACES_AUTH=none on non-loopback host {hostname}: the API is open to anyone who can reach it; set WORKSPACES_AUTH=oidc"
                    ),
                    Map::new(),
                );
            }
            Ok(None)
        }
        "oidc" => {
            let issuer = env("WORKSPACES_OIDC_ISSUER")
                .filter(|v| !v.is_empty())
                .ok_or("WORKSPACES_AUTH=oidc needs WORKSPACES_OIDC_ISSUER")?;
            let audiences: Vec<String> = env("WORKSPACES_OIDC_AUDIENCE")
                .unwrap_or_default()
                .split(',')
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty())
                .collect();
            if audiences.is_empty() {
                return Err("WORKSPACES_AUTH=oidc needs WORKSPACES_OIDC_AUDIENCE".into());
            }
            info(&format!("auth: oidc, issuer {issuer}"));
            Ok(Some(oidc_authenticator(
                OidcConfig::new(issuer, audiences),
                default_fetch(),
            )))
        }
        other => Err(format!(
            "Unknown WORKSPACES_AUTH '{other}'; use none or oidc"
        )),
    }
}

/// Web UI sign-in, on when `WORKSPACES_AUTH=oidc` and `WORKSPACES_OIDC_CLIENT_ID` is set.
fn login(auth: &Option<Authenticator>, port: u16) -> Result<Option<Login>, String> {
    let Some(client_id) = env("WORKSPACES_OIDC_CLIENT_ID").filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if auth.is_none() {
        return Err("WORKSPACES_OIDC_CLIENT_ID needs WORKSPACES_AUTH=oidc".into());
    }
    let public_url = env("WORKSPACES_PUBLIC_URL")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("http://localhost:{port}"))
        .trim_end_matches('/')
        .to_string();
    let secret = env("WORKSPACES_SESSION_KEY").filter(|v| !v.is_empty());
    if secret.is_none() {
        log(
            Level::Warn,
            "WORKSPACES_SESSION_KEY is not set: using a random key, so sign-ins end on restart and don't work across replicas",
            Map::new(),
        );
    }
    let mut scopes = "openid profile email".to_string();
    if let Some(extra) = env("WORKSPACES_OIDC_SCOPES").filter(|v| !v.is_empty()) {
        scopes = format!("{scopes} {extra}");
    }
    info(&format!(
        "web sign-in: redirect URI {public_url}/auth/callback"
    ));
    Ok(Some(Login {
        cfg: LoginConfig {
            client_id,
            client_secret: env("WORKSPACES_OIDC_CLIENT_SECRET").filter(|v| !v.is_empty()),
            redirect_uri: format!("{public_url}/auth/callback"),
            scopes,
        },
        key: Arc::new(session_key(secret.as_deref())),
        public_url,
    }))
}

fn web() -> Web {
    match env("WORKSPACES_WEB_ROOT") {
        Some(root) => Web::Dir(PathBuf::from(root)),
        None => Web::Embedded,
    }
}

async fn bind(host: &str, port: u16) -> tokio::net::TcpListener {
    match tokio::net::TcpListener::bind((host, port)).await {
        Ok(l) => l,
        Err(e) => fail(&format!("could not listen on {host}:{port}: {e}")),
    }
}

async fn shutdown_signal() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {},
        _ = tokio::signal::ctrl_c() => {},
    }
}

#[tokio::main]
async fn main() {
    // Off unless an OTLP endpoint is set; then exports traces and metrics over OTLP/HTTP.
    let telemetry = start_telemetry(TelemetryOptions {
        endpoint: env("OTEL_EXPORTER_OTLP_ENDPOINT"),
        service_name: Some(env("OTEL_SERVICE_NAME").unwrap_or_else(|| "workspaces".into())),
        // Set by CI from the release tag; local builds report the Cargo version.
        service_version: Some(
            option_env!("WORKSPACES_VERSION")
                .unwrap_or(env!("CARGO_PKG_VERSION"))
                .into(),
        ),
    })
    .unwrap_or_else(|e| {
        log(Level::Warn, &format!("telemetry disabled: {e}"), Map::new());
        Telemetry::disabled()
    });

    let port = env_num("WORKSPACES_PORT", 8080.0) as u16;
    let hostname = env("WORKSPACES_HOST").unwrap_or_else(|| "127.0.0.1".into());
    // Boxes call the internal API. Without WORKSPACES_INTERNAL_HOST it shares the public listener;
    // set it (e.g. to the docker0 address 172.17.0.1) when the public host isn't reachable from boxes.
    let internal_host = env("WORKSPACES_INTERNAL_HOST");
    let default_internal = if internal_host.is_some() {
        port as f64 + 1.0
    } else {
        port as f64
    };
    let internal_port = env_num("WORKSPACES_INTERNAL_PORT", default_internal) as u16;
    let internal_url = env("WORKSPACES_INTERNAL_URL")
        .unwrap_or_else(|| format!("http://host.docker.internal:{internal_port}"));

    let auth = authenticator(&hostname).unwrap_or_else(|e| fail(&e));
    let login = login(&auth, port).unwrap_or_else(|e| fail(&e));

    let mut box_env = BTreeMap::from([("WORKSPACES_URL".to_string(), internal_url.clone())]);
    // Temporary: Copilot CLI's auth comes straight from the server env. Claude's
    // token is handed out per message instead (below), so no box stores it.
    for name in ["COPILOT_GITHUB_TOKEN", "WORKSPACES_AGENT_CMD"] {
        if let Some(v) = env(name).filter(|v| !v.is_empty()) {
            box_env.insert(name.into(), v);
        }
    }

    let mut namespaces = load_namespaces().unwrap_or_else(|e| fail(&e));
    default_agent_token(
        &mut namespaces,
        env("CLAUDE_CODE_OAUTH_TOKEN").filter(|v| !v.trim().is_empty()),
    );
    if namespaces
        .iter()
        .any(|n| n.box_settings.kind == "aca-sandbox")
    {
        if let Some(e) = check_service_url(&internal_url) {
            fail(&format!(
                "{e}; set WORKSPACES_INTERNAL_URL to the service's public https URL"
            ));
        }
    }

    let store = open_store().await.unwrap_or_else(|e| fail(&e));
    let owner = store
        .box_owner()
        .await
        .unwrap_or_else(|e| fail(&e.to_string()));
    let core: Arc<Core> = Arc::new(create_core(CoreDeps {
        store,
        namespaces,
        runtime_for: Some(runtimes(owner)),
        box_env,
        lost_after_ms: Some(env_num("WORKSPACES_LOST_AFTER_MS", 120_000.0) as i64),
        retention_ms: Some(env_num("WORKSPACES_RETENTION_MS", 30.0 * 86_400_000.0) as i64),
        observer: telemetry.observer(),
        ..Default::default()
    }));

    let report = core
        .reconcile(&Ctx::new("startup-reconcile"))
        .await
        .unwrap_or_else(|e| fail(&e.message));
    log(
        Level::Info,
        "startup reconciliation complete",
        Map::from_iter([
            ("orphansRemoved".into(), report.orphans_removed.into()),
            ("recordsFixed".into(), report.records_fixed.into()),
        ]),
    );

    let backfill = Ctx::new("backfill");
    // Counts messages stored before namespace totals existed; a no-op once done.
    if let Err(e) = core.metrics.backfill(&backfill).await {
        fail(&e.message);
    }
    // Indexes workspaces stored before the expiry index existed; a no-op once done.
    if let Err(e) = core.workspaces.backfill_expiry(&backfill).await {
        fail(&e.message);
    }
    // Moves session logs out of the key-value store into the transcript store; a no-op once done.
    if let Err(e) = core.workspaces.migrate_sessions(&backfill).await {
        fail(&e.message);
    }

    let line: ws_core::reaper::Log = Arc::new(|l: String| info(&l));
    // Sweeps once now (e.g. messages lost while the service was down), then on an interval.
    let reaper = start_reaper_loop(
        core.reaper.clone(),
        Duration::from_millis(env_num("WORKSPACES_REAPER_INTERVAL_MS", 30_000.0) as u64),
        Some(line.clone()),
    );
    // Terminates workspaces past their expiresAt (and removes terminated ones past retention), once now and then on an interval.
    let expiry = start_expiry_loop(
        core.workspaces.clone(),
        Duration::from_millis(env_num("WORKSPACES_SWEEP_INTERVAL_MS", 60_000.0) as u64),
        Some(line),
    );

    let state = AppState {
        core: core.clone(),
        telemetry: telemetry.clone(),
        web: Some(web()),
        auth,
        login,
    };
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let serve = |l: tokio::net::TcpListener, app: axum::Router| {
        let mut rx = stop_rx.clone();
        tokio::spawn(async move {
            let _ = axum::serve(l, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.wait_for(|s| *s).await;
                })
                .await;
        })
    };

    let public = bind(&hostname, port).await;
    let addr = public.local_addr().unwrap();
    let mut attrs = Map::new();
    attrs.insert("otel".into(), telemetry.enabled.into());
    log(
        Level::Info,
        &format!(
            "workspaces listening on http://{}:{}",
            addr.ip(),
            addr.port()
        ),
        attrs,
    );
    let mut servers = vec![serve(
        public,
        build_app(state.clone(), internal_host.is_none()),
    )];
    if let Some(host) = internal_host {
        let l = bind(&host, internal_port).await;
        let a = l.local_addr().unwrap();
        info(&format!(
            "internal API listening on http://{}:{}",
            a.ip(),
            a.port()
        ));
        servers.push(serve(l, build_internal_app(state.clone())));
    }
    info(&format!("boxes reach the internal API at {internal_url}"));

    shutdown_signal().await;
    tokio::join!(reaper.stop(), expiry.stop());
    let t = telemetry.clone();
    let _ = tokio::task::spawn_blocking(move || t.shutdown()).await;
    let _ = stop_tx.send(true);
    // Long polls hold connections for up to 30s; give in-flight requests a moment, not more.
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        for s in servers {
            let _ = s.await;
        }
    })
    .await;
    std::process::exit(0);
}
